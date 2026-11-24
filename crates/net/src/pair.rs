use std::sync::Mutex;
use std::time::Duration;

use syncret_core::{Hash, NodeId, Version};
use syncret_engine::Node;
use syncret_store::Meta;

use crate::Error;
use crate::ticket::Ticket;
use crate::transport::{Stream, Transport};
use crate::vault::{self, MEMBERS, Vault};
use crate::wire::{PAIR_ALPN, PairRequest, PairResponse};

// how long a ticket works
pub const TICKET_TTL: Duration = Duration::from_secs(600);

// longest device name
const MAX_NAME: usize = 64;

fn refused(why: &str) -> Error {
    Error::Refused(why.into())
}

// a new one time ticket from admin me, kept in the store by its secret hash
pub fn issue(
    meta: &mut Meta,
    me: NodeId,
    addrs: Vec<String>,
    admin: bool,
    now_ms: u64,
    ttl: Duration,
) -> Result<Ticket, Error> {
    let vault = vault::load(meta)?.ok_or_else(|| refused("this device is not in a vault"))?;
    if !vault.members().is_admin(&me) {
        return Err(refused("only an admin can add devices"));
    }
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|_| syncret_core::Error::Random)?;
    let expires_ms = now_ms.saturating_add(ttl.as_millis() as u64);
    meta.add_ticket(&Hash::of(&secret), expires_ms, admin)?;
    Ok(Ticket {
        vault: vault.id(),
        admin: me,
        addrs,
        secret,
        expires_ms,
    })
}

// the admin side of syncret/pair/1, one request on stream
pub async fn answer(
    node: &Node,
    vault: &Mutex<Vault>,
    stream: &mut Stream,
    now_ms: u64,
) -> Result<(), Error> {
    let request: PairRequest = stream.recv().await?;
    let reply = match welcome(node, vault, stream.remote(), &request, now_ms) {
        Ok(versions) => PairResponse::Welcome { versions },
        Err(e) => PairResponse::Refused(e.to_string()),
    };
    stream.send(&reply).await?;
    stream.finish().await
}

// signs remote in when the ticket holds and returns the membership history
fn welcome(
    node: &Node,
    vault: &Mutex<Vault>,
    remote: NodeId,
    request: &PairRequest,
    now_ms: u64,
) -> Result<Vec<Vec<u8>>, Error> {
    let mut vault = vault.lock().expect("vault lock");
    if request.vault != vault.id() {
        return Err(refused("the ticket is for another vault"));
    }
    if !vault.members().is_admin(&node.id()) {
        return Err(refused("this device is not an admin"));
    }
    if request.name.trim().is_empty() || request.name.len() > MAX_NAME {
        return Err(refused("a device name of 1 to 64 bytes is needed"));
    }
    if vault
        .members()
        .get(&remote)
        .is_some_and(|m| m.revoked.is_some())
    {
        return Err(refused("this device was removed from the vault"));
    }
    // the secret hash is the lookup key, so no secret is compared byte by byte
    let admin = node
        .meta()
        .use_ticket(&Hash::of(&request.secret), now_ms)?
        .ok_or_else(|| refused("the ticket is expired, used or wrong"))?;
    if vault.members().get(&remote).is_none() {
        let mut members = vault.members().clone();
        members.add(remote, request.name.trim(), admin);
        let meta = members.encode();
        let parents = node.heads(MEMBERS)?.iter().map(Version::id).collect();
        let version = node.sign(MEMBERS, parents, Hash::of(&meta), meta);
        vault::store(node, &mut vault, &version)?;
    }
    Ok(vault::history(&node.meta())?
        .iter()
        .map(Version::encode)
        .collect())
}

// the new device side, redeeming ticket with the admin and storing the vault it sends
pub async fn join(
    node: &Node,
    transport: &dyn Transport,
    ticket: &Ticket,
    name: &str,
    timeout: Duration,
    now_ms: u64,
) -> Result<Vault, Error> {
    if vault::load(&node.meta())?.is_some() {
        return Err(refused("this device is already in a vault"));
    }
    if ticket.expires_ms <= now_ms {
        return Err(refused("the ticket has expired, ask for a new one"));
    }
    transport.remember(ticket.admin, &ticket.addrs);
    let request = PairRequest {
        vault: ticket.vault,
        secret: ticket.secret,
        name: name.to_owned(),
    };
    let reply = tokio::time::timeout(timeout, async {
        // lan discovery may need a moment to see the admin
        let mut stream = loop {
            match transport.open(ticket.admin, PAIR_ALPN).await {
                Ok(stream) => break stream,
                Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
            }
        };
        stream.send(&request).await?;
        stream.recv::<PairResponse>().await
    })
    .await
    .map_err(|_| Error::Timeout)??;
    let versions = match reply {
        PairResponse::Welcome { versions } => versions,
        PairResponse::Refused(why) => return Err(Error::Refused(why)),
    };
    let versions = versions
        .iter()
        .map(|bytes| Version::decode(bytes))
        .collect::<Result<Vec<_>, _>>()?;
    // the history must start at the vault of the ticket with every change by an admin
    let vault = Vault::load(ticket.vault, versions.clone())?;
    if !vault.members().active().any(|m| m.node == node.id()) {
        return Err(refused("the admin did not add this device"));
    }
    for version in vault::parents_first(versions)? {
        node.insert(&version)?;
    }
    vault::save_id(node, vault.id())?;
    Ok(vault)
}
