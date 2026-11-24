use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use syncret_core::{Hash, Item, NodeId, Version};
use syncret_engine::{Node, Outcome};
use tokio::sync::{Notify, broadcast};

use crate::blob::{self, Fetching};
use crate::peers::{Config, PeerStatus};
use crate::sync::{self, Pulled};
use crate::transport::{Incoming, Transport};
use crate::vault::{self, MEMBERS, Vault};
use crate::wire::{BLOB_ALPN, BlobResponse, ItemHeads, PAIR_ALPN, SYNC_ALPN, SyncResponse};
use crate::{Error, now_ms, pair};

// one node on the network, answering other nodes for its vault
pub struct Host {
    node: Arc<Node>,
    transport: Arc<dyn Transport>,
    vault: Mutex<Vault>,
    config: Config,
    // peers being pulled from, true when another pull was asked for meanwhile
    pulls: Mutex<HashMap<NodeId, bool>>,
    fetching: Fetching,
    // new heads to push to every connected peer
    changes: broadcast::Sender<Vec<ItemHeads>>,
    status: Mutex<HashMap<NodeId, PeerStatus>>,
    wakes: Mutex<HashMap<NodeId, Arc<Notify>>>,
    items: Mutex<Vec<Item>>,
    merges: Mutex<Vec<String>>,
}

impl Host {
    // a host for a node that already belongs to a vault
    pub fn new(
        node: Arc<Node>,
        transport: Arc<dyn Transport>,
        config: Config,
    ) -> Result<Arc<Self>, Error> {
        let vault = vault::load(&node.meta())?
            .ok_or_else(|| Error::Refused("run init or join first".into()))?;
        Ok(Arc::new(Self {
            node,
            transport,
            vault: Mutex::new(vault),
            config,
            pulls: Mutex::new(HashMap::new()),
            fetching: Fetching::default(),
            changes: broadcast::channel(256).0,
            status: Mutex::new(HashMap::new()),
            wakes: Mutex::new(HashMap::new()),
            items: Mutex::new(Vec::new()),
            merges: Mutex::new(Vec::new()),
        }))
    }

    pub fn node(&self) -> &Arc<Node> {
        &self.node
    }

    pub fn transport(&self) -> &Arc<dyn Transport> {
        &self.transport
    }

    pub fn timeout(&self) -> Duration {
        self.config.timeout
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    // pushes new heads of items to every connected peer
    pub fn changed(&self, heads: Vec<ItemHeads>) {
        let _ = self.changes.send(heads);
    }

    pub(crate) fn changes(&self) -> broadcast::Receiver<Vec<ItemHeads>> {
        self.changes.subscribe()
    }

    pub(crate) fn wake_for(&self, peer: NodeId) -> Arc<Notify> {
        self.wakes
            .lock()
            .expect("wakes lock")
            .entry(peer)
            .or_default()
            .clone()
    }

    pub fn status(&self) -> HashMap<NodeId, PeerStatus> {
        self.status.lock().expect("status lock").clone()
    }

    pub(crate) fn set_status(&self, peer: NodeId, edit: impl FnOnce(&mut PeerStatus)) {
        edit(
            self.status
                .lock()
                .expect("status lock")
                .entry(peer)
                .or_default(),
        );
    }

    // a full exchange with peer, taking what it has and telling it what this node has
    pub async fn sync_with(&self, peer: NodeId) -> Result<(), Error> {
        self.receive_from(peer).await?;
        sync::announce(self, peer, sync::all_heads(self)?).await
    }

    // pulls from peer, fetches the blobs heads need, brings disks up to date and passes news on
    pub async fn receive_from(&self, peer: NodeId) -> Result<(), Error> {
        let pulled = self.pull(peer).await?;
        self.fetch_missing(peer).await?;
        self.reconcile().await?;
        let mut items: Vec<String> = pulled.stored.iter().map(|v| v.item.clone()).collect();
        items.sort();
        items.dedup();
        if !items.is_empty() {
            self.changed(self.heads_of(&items)?);
        }
        Ok(())
    }

    // fetches from peer the blobs any head lacks, failing only when the link fails
    pub async fn fetch_missing(&self, peer: NodeId) -> Result<(), Error> {
        let items = self.node.meta().items()?;
        for item in items.iter().filter(|i| *i != MEMBERS) {
            for head in self.node.heads(item)? {
                if self.has_blobs(&head) {
                    continue;
                }
                match blob::fetch_for(self, peer, &head).await {
                    Ok(()) => {}
                    Err(
                        e @ (Error::Timeout | Error::Closed | Error::Unreachable | Error::Io(_)),
                    ) => {
                        return Err(e);
                    }
                    // the peer lacks it or sent junk, another peer may have it
                    Err(_) => {}
                }
            }
        }
        Ok(())
    }

    pub fn has_blobs(&self, version: &Version) -> bool {
        self.node.has_blobs(version)
    }

    // the items this device syncs, from its recipes
    pub fn set_items(&self, items: Vec<Item>) {
        *self.items.lock().expect("items lock") = items;
    }

    pub fn items(&self) -> Vec<Item> {
        self.items.lock().expect("items lock").clone()
    }

    // items left with several heads after the last reconcile
    pub fn needs_merge(&self) -> Vec<String> {
        self.merges.lock().expect("merges lock").clone()
    }

    // brings the disk of every item to its head, pushing any local change found on the way
    pub async fn reconcile(&self) -> Result<(), Error> {
        let mut captured = Vec::new();
        let mut merges = Vec::new();
        for item in self.items() {
            match self.node.reconcile(&item).await? {
                Outcome::Captured(_) => {
                    captured.push(item.id.clone());
                    if self.node.heads(&item.id)?.len() > 1 {
                        merges.push(item.id.clone());
                    }
                }
                Outcome::NeedsMerge(_) => merges.push(item.id.clone()),
                Outcome::Unchanged | Outcome::Applied(_) | Outcome::MissingBlobs => {}
            }
        }
        *self.merges.lock().expect("merges lock") = merges;
        if !captured.is_empty() {
            self.changed(self.heads_of(&captured)?);
        }
        Ok(())
    }

    // the current heads of items
    pub fn heads_of(&self, items: &[String]) -> Result<Vec<ItemHeads>, Error> {
        items
            .iter()
            .map(|item| {
                let heads = self.node.heads(item)?.iter().map(Version::id).collect();
                Ok(ItemHeads {
                    item: item.clone(),
                    heads,
                })
            })
            .collect()
    }

    pub(crate) fn fetching(&self) -> &Fetching {
        &self.fetching
    }

    pub fn vault(&self) -> MutexGuard<'_, Vault> {
        self.vault.lock().expect("vault lock")
    }

    // whether node is in the vault and not removed
    pub fn is_member(&self, node: &NodeId) -> bool {
        self.vault().members().active().any(|m| m.node == *node)
    }

    pub fn has_version(&self, id: &Hash) -> bool {
        self.node.meta().get(id).ok().flatten().is_some()
    }

    // stores a version from another node after the vault checks, true when new
    pub fn store(&self, version: &Version) -> Result<bool, Error> {
        let mut vault = self.vault();
        if version.item == MEMBERS {
            return vault::store(&self.node, &mut vault, version);
        }
        version.verify()?;
        vault.check_author(version)?;
        self.node.insert(version).map_err(Error::from)
    }

    // removes node from the vault, its versions from now on are refused
    pub fn revoke(&self, node: &NodeId) -> Result<(), Error> {
        let mut vault = self.vault();
        if !vault.members().is_admin(&self.node.id()) {
            return Err(Error::Refused("only an admin can remove devices".into()));
        }
        if vault.members().get(node).is_none() {
            return Err(Error::Refused("no such member".into()));
        }
        let hlc = self.node.tick();
        let mut members = vault.members().clone();
        members.revoke(node, hlc);
        let meta = members.encode();
        let parents = self.node.heads(MEMBERS)?.iter().map(Version::id).collect();
        let version = self
            .node
            .sign_at(hlc, MEMBERS, parents, Hash::of(&meta), meta);
        vault::store(&self.node, &mut vault, &version)?;
        Ok(())
    }

    pub async fn pull(&self, peer: NodeId) -> Result<Pulled, Error> {
        sync::pull(self, peer).await
    }

    // pulls from peer in the background, once more if asked again meanwhile
    pub(crate) fn pull_soon(self: Arc<Self>, peer: NodeId) {
        {
            let mut pulls = self.pulls.lock().expect("pulls lock");
            if let Some(again) = pulls.get_mut(&peer) {
                *again = true;
                return;
            }
            pulls.insert(peer, false);
        }
        tokio::spawn(async move {
            loop {
                let _ = self.receive_from(peer).await;
                let mut pulls = self.pulls.lock().expect("pulls lock");
                if pulls.get(&peer) == Some(&true) {
                    pulls.insert(peer, false);
                } else {
                    pulls.remove(&peer);
                    break;
                }
            }
        });
    }

    // answers incoming streams until the transport closes
    pub async fn serve(self: Arc<Self>) {
        while let Some(incoming) = self.transport.accept().await {
            let host = self.clone();
            tokio::spawn(async move {
                let _ = host.handle(incoming).await;
            });
        }
    }

    async fn handle(self: &Arc<Self>, incoming: Incoming) -> Result<(), Error> {
        let Incoming { alpn, mut stream } = incoming;
        if alpn == PAIR_ALPN {
            let answer = pair::answer(&self.node, &self.vault, &mut stream, now_ms());
            return tokio::time::timeout(self.config.timeout, answer)
                .await
                .map_err(|_| Error::Timeout)?;
        }
        // only members get anything else
        if !self.is_member(&stream.remote()) {
            let why = "not a member".to_string();
            let _ = match alpn.as_slice() {
                BLOB_ALPN => stream.send(&BlobResponse::Refused(why.clone())).await,
                _ => stream.send(&SyncResponse::Refused(why.clone())).await,
            };
            return Err(Error::Refused(why));
        }
        // a peer reaching us is back, so a loop waiting to retry it goes now
        self.wake_for(stream.remote()).notify_one();
        match alpn.as_slice() {
            SYNC_ALPN => sync::answer(self, &mut stream).await,
            BLOB_ALPN => blob::answer(self, &mut stream).await,
            _ => Err(Error::Refused("unknown protocol".into())),
        }
    }
}
