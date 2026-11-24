use std::collections::{HashSet, VecDeque};

use syncret_core::{Hash, NodeId, Version};
use tokio::time::timeout;

use crate::Error;
use crate::host::Host;
use crate::transport::Stream;
use crate::vault::{self, MEMBERS};
use crate::wire::{ItemHeads, MAX_FRAME, MAX_IDS, SYNC_ALPN, SyncRequest, SyncResponse};

// most versions fetched in one pull, so a peer cannot feed a node forever
const MAX_PULL: usize = 1_000_000;

// room left in a frame for the list around the versions
const FRAME_SLACK: usize = 1024;

// what a pull stored and how many versions it refused
#[derive(Debug, Default)]
pub struct Pulled {
    pub stored: Vec<Version>,
    pub refused: usize,
}

// answers sync requests from a member until it finishes the stream
pub(crate) async fn answer(host: &std::sync::Arc<Host>, stream: &mut Stream) -> Result<(), Error> {
    loop {
        let request = match timeout(host.timeout(), stream.recv::<SyncRequest>()).await {
            Err(_) => return Err(Error::Timeout),
            Ok(Err(Error::Closed)) => return Ok(()),
            Ok(request) => request?,
        };
        let vault = host.vault().id();
        let reply = match request {
            SyncRequest::Heads { vault: theirs } if theirs == vault => {
                SyncResponse::Heads(all_heads(host)?)
            }
            SyncRequest::Versions { want, have }
                if want.len() <= MAX_IDS && have.len() <= MAX_IDS =>
            {
                SyncResponse::Versions(between(host, &want, &have)?)
            }
            SyncRequest::Announce { vault: theirs, .. } if theirs == vault => {
                host.clone().pull_soon(stream.remote());
                SyncResponse::Ok
            }
            _ => SyncResponse::Refused("not for this vault or too large".into()),
        };
        stream.send(&reply).await?;
    }
}

// the heads of every item this node holds
pub(crate) fn all_heads(host: &Host) -> Result<Vec<ItemHeads>, Error> {
    let meta = host.node().meta();
    meta.items()?
        .into_iter()
        .map(|item| {
            let heads = meta.heads(&item)?.iter().map(Version::id).collect();
            Ok(ItemHeads { item, heads })
        })
        .collect()
}

// want and their ancestors not reachable from have, newest first, within one frame
fn between(host: &Host, want: &[Hash], have: &[Hash]) -> Result<Vec<Vec<u8>>, Error> {
    let meta = host.node().meta();
    let mut known = HashSet::new();
    for id in have {
        if meta.get(id)?.is_some() {
            known.extend(meta.ancestors(id)?);
        }
    }
    let mut queue: VecDeque<Hash> = want.iter().copied().collect();
    let mut seen: HashSet<Hash> = HashSet::new();
    let mut out = Vec::new();
    let mut size = 0;
    while let Some(id) = queue.pop_front() {
        if known.contains(&id) || !seen.insert(id) {
            continue;
        }
        let Some(version) = meta.get(&id)? else {
            continue;
        };
        let bytes = version.encode();
        // postcard spends a few bytes on each length
        size += bytes.len() + 8;
        if size > MAX_FRAME - FRAME_SLACK {
            break;
        }
        queue.extend(version.parents.iter().copied());
        out.push(bytes);
    }
    Ok(out)
}

// fetches from peer every version this node lacks and stores those that pass the checks
pub async fn pull(host: &Host, peer: NodeId) -> Result<Pulled, Error> {
    let wait = host.timeout();
    let mut stream = timeout(wait, host.transport().open(peer, SYNC_ALPN))
        .await
        .map_err(|_| Error::Timeout)??;
    let vault = host.vault().id();
    let theirs = match ask(&mut stream, wait, &SyncRequest::Heads { vault }).await? {
        SyncResponse::Heads(heads) => heads,
        other => return Err(unexpected(other)),
    };
    let mut fetched: Vec<Version> = Vec::new();
    let mut have_fetched: HashSet<Hash> = HashSet::new();
    let mut want: Vec<Hash> = theirs
        .iter()
        .flat_map(|h| h.heads.iter().copied())
        .filter(|id| !host.has_version(id))
        .collect();
    while !want.is_empty() && fetched.len() < MAX_PULL {
        want.truncate(MAX_IDS);
        let have = own_heads(host, &theirs);
        let batch = match ask(
            &mut stream,
            wait,
            &SyncRequest::Versions {
                want: want.clone(),
                have,
            },
        )
        .await?
        {
            SyncResponse::Versions(batch) => batch,
            other => return Err(unexpected(other)),
        };
        let mut progress = false;
        for bytes in batch {
            let Ok(version) = Version::decode(&bytes) else {
                continue;
            };
            if have_fetched.insert(version.id()) {
                progress = true;
                fetched.push(version);
            }
        }
        if !progress {
            break;
        }
        want = fetched
            .iter()
            .flat_map(|v| v.parents.iter().copied())
            .filter(|p| !have_fetched.contains(p) && !host.has_version(p))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
    }
    let _ = stream.finish().await;
    Ok(store_all(host, fetched))
}

// this node's heads of the items peer listed, bounded to one request
fn own_heads(host: &Host, theirs: &[ItemHeads]) -> Vec<Hash> {
    let meta = host.node().meta();
    theirs
        .iter()
        .flat_map(|h| meta.heads(&h.item).unwrap_or_default())
        .map(|v| v.id())
        .take(MAX_IDS)
        .collect()
}

// stores membership first, then the rest, each after its parents
fn store_all(host: &Host, fetched: Vec<Version>) -> Pulled {
    let (members, rest): (Vec<_>, Vec<_>) = fetched.into_iter().partition(|v| v.item == MEMBERS);
    let mut pulled = Pulled::default();
    for group in [members, rest] {
        let Ok(ordered) = vault::parents_first(group) else {
            continue;
        };
        for version in ordered {
            match host.store(&version) {
                Ok(true) => pulled.stored.push(version),
                Ok(false) => {}
                Err(_) => pulled.refused += 1,
            }
        }
    }
    pulled
}

// a cheap request showing peer still answers
pub async fn ping(host: &Host, peer: NodeId) -> Result<(), Error> {
    let wait = host.timeout();
    let mut stream = timeout(wait, host.transport().open(peer, SYNC_ALPN))
        .await
        .map_err(|_| Error::Timeout)??;
    let vault = host.vault().id();
    match ask(&mut stream, wait, &SyncRequest::Heads { vault }).await? {
        SyncResponse::Heads(_) => {
            let _ = stream.finish().await;
            Ok(())
        }
        other => Err(unexpected(other)),
    }
}

// tells peer about new heads so it pulls them
pub async fn announce(host: &Host, peer: NodeId, heads: Vec<ItemHeads>) -> Result<(), Error> {
    let wait = host.timeout();
    let mut stream = timeout(wait, host.transport().open(peer, SYNC_ALPN))
        .await
        .map_err(|_| Error::Timeout)??;
    let vault = host.vault().id();
    match ask(&mut stream, wait, &SyncRequest::Announce { vault, heads }).await? {
        SyncResponse::Ok => {
            let _ = stream.finish().await;
            Ok(())
        }
        other => Err(unexpected(other)),
    }
}

async fn ask(
    stream: &mut Stream,
    wait: std::time::Duration,
    request: &SyncRequest,
) -> Result<SyncResponse, Error> {
    timeout(wait, async {
        stream.send(request).await?;
        stream.recv::<SyncResponse>().await
    })
    .await
    .map_err(|_| Error::Timeout)?
}

fn unexpected(reply: SyncResponse) -> Error {
    match reply {
        SyncResponse::Refused(why) => Error::Refused(why),
        _ => Error::Refused("unexpected answer".into()),
    }
}
