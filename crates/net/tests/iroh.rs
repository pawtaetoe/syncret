// the protocols over real iroh on this machine, relays off
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::config;
use syncret_engine::Node;
use syncret_net::iroh::{IrohTransport, Options};
use syncret_net::pair::{self, TICKET_TTL};
use syncret_net::{Host, Transport, now_ms, peers, vault};

const WAIT: Duration = Duration::from_secs(20);

fn free_port() -> u16 {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn local(port: Option<u16>, mdns: bool) -> Options {
    Options {
        relays: false,
        port,
        mdns,
    }
}

struct Real {
    _dir: tempfile::TempDir,
    node: Arc<Node>,
}

impl Real {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let node = Arc::new(Node::open(&dir.path().join("data")).unwrap());
        Self { _dir: dir, node }
    }

    // a running host on a fresh endpoint
    async fn run(&self, options: &Options) -> (Arc<IrohTransport>, Arc<Host>) {
        let transport = IrohTransport::bind(self.node.clone(), options)
            .await
            .unwrap();
        let mut slow = config();
        slow.timeout = Duration::from_secs(5);
        let host = Host::new(self.node.clone(), transport.clone(), slow).unwrap();
        tokio::spawn(host.clone().serve());
        tokio::spawn(peers::run(host.clone()));
        (transport, host)
    }

    fn edit(&self, item: &str) -> syncret_core::Version {
        let parents = self
            .node
            .heads(item)
            .unwrap()
            .iter()
            .map(|v| v.id())
            .collect();
        let content = syncret_core::Hash::of(&self.node.tick().wall_ms.to_le_bytes());
        let version = self.node.sign(item, parents, content, vec![]);
        self.node.insert(&version).unwrap();
        version
    }

    fn has(&self, v: &syncret_core::Version) -> bool {
        self.node.meta().get(&v.id()).unwrap().is_some()
    }
}

async fn join(laptop: &Real, transport: &IrohTransport, ticket: &syncret_net::Ticket) {
    pair::join(&laptop.node, transport, ticket, "laptop", WAIT, now_ms())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn two_nodes_pair_and_sync_over_iroh_with_ticket_addresses() {
    let pc = Real::new();
    vault::init(&pc.node, "pc").unwrap();
    let (pc_transport, pc_host) = pc.run(&local(None, false)).await;
    let addrs = pc_transport.addrs();
    assert!(!addrs.is_empty(), "no local addresses for the ticket");
    let ticket = pair::issue(
        &mut pc.node.meta(),
        pc.node.id(),
        addrs,
        true,
        now_ms(),
        TICKET_TTL,
    )
    .unwrap();
    let laptop = Real::new();
    let laptop_transport = IrohTransport::bind(laptop.node.clone(), &local(None, false))
        .await
        .unwrap();
    join(&laptop, &laptop_transport, &ticket).await;
    let laptop_host = Host::new(laptop.node.clone(), laptop_transport.clone(), config()).unwrap();
    tokio::spawn(laptop_host.clone().serve());
    tokio::spawn(peers::run(laptop_host.clone()));
    let version = pc.edit("file:over-iroh");
    pc_host.changed(pc_host.heads_of(&["file:over-iroh".into()]).unwrap());
    eventually_long(|| laptop.has(&version)).await;
    let back = laptop.edit("file:back");
    laptop_host.changed(laptop_host.heads_of(&["file:back".into()]).unwrap());
    eventually_long(|| pc.has(&back)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn with_relays_off_and_no_addresses_mdns_finds_the_admin() {
    let pc = Real::new();
    vault::init(&pc.node, "pc").unwrap();
    let (_pc_transport, _pc_host) = pc.run(&local(None, true)).await;
    let ticket = pair::issue(
        &mut pc.node.meta(),
        pc.node.id(),
        vec![],
        false,
        now_ms(),
        TICKET_TTL,
    )
    .unwrap();
    let laptop = Real::new();
    let laptop_transport = IrohTransport::bind(laptop.node.clone(), &local(None, true))
        .await
        .unwrap();
    join(&laptop, &laptop_transport, &ticket).await;
    assert!(
        vault::load(&laptop.node.meta())
            .unwrap()
            .unwrap()
            .members()
            .get(&laptop.node.id())
            .is_some()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn after_a_restart_peers_reconnect_from_remembered_addresses() {
    let pc = Real::new();
    vault::init(&pc.node, "pc").unwrap();
    let port = free_port();
    let (pc_transport, pc_host) = pc.run(&local(Some(port), false)).await;
    let ticket = pair::issue(
        &mut pc.node.meta(),
        pc.node.id(),
        pc_transport.addrs(),
        true,
        now_ms(),
        TICKET_TTL,
    )
    .unwrap();
    let laptop = Real::new();
    {
        let first = IrohTransport::bind(laptop.node.clone(), &local(None, false))
            .await
            .unwrap();
        join(&laptop, &first, &ticket).await;
        first.close().await;
    }
    // a new endpoint knows nothing but what the store remembered, and mdns is off
    let (_laptop_transport, laptop_host) = laptop.run(&local(None, false)).await;
    let version = pc.edit("file:after-restart");
    pc_host.changed(pc_host.heads_of(&["file:after-restart".into()]).unwrap());
    eventually_long(|| laptop.has(&version)).await;
    let _ = laptop_host;
}

async fn eventually_long(mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !check() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition never held"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transfer_cut_by_a_dropped_endpoint_resumes_on_the_next_one() {
    let pc = Real::new();
    vault::init(&pc.node, "pc").unwrap();
    let (pc_transport, _pc_host) = pc.run(&local(None, false)).await;
    let bytes: Vec<u8> = (0..48 << 20).map(|i: usize| (i % 253) as u8).collect();
    let hash = syncret_store::BlobStore::put(pc.node.blobs(), &bytes).unwrap();
    let ticket = pair::issue(
        &mut pc.node.meta(),
        pc.node.id(),
        pc_transport.addrs(),
        true,
        now_ms(),
        TICKET_TTL,
    )
    .unwrap();
    let laptop = Real::new();
    let partial = laptop.node.data().join("partial").join(hash.to_string());
    let size = || std::fs::metadata(&partial).map(|m| m.len()).unwrap_or(0);
    {
        let first = IrohTransport::bind(laptop.node.clone(), &local(None, false))
            .await
            .unwrap();
        join(&laptop, &first, &ticket).await;
        let host = Host::new(laptop.node.clone(), first.clone(), config()).unwrap();
        let peer = pc.node.id();
        let fetching =
            tokio::spawn(async move { syncret_net::blob::fetch(&host, peer, hash).await });
        eventually_long(|| size() > 0).await;
        // the laptop drops off the network part way through
        first.close().await;
        assert!(fetching.await.unwrap().is_err());
    }
    let kept = size();
    assert!(kept > 0 && kept < bytes.len() as u64, "kept {kept}");
    let (_second, host) = laptop.run(&local(None, false)).await;
    syncret_net::blob::fetch(&host, pc.node.id(), hash)
        .await
        .unwrap();
    assert_eq!(
        syncret_store::BlobStore::get(laptop.node.blobs(), &hash)
            .unwrap()
            .len(),
        bytes.len()
    );
    assert_eq!(size(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_offline_over_iroh_catches_up_on_return() {
    let pc = Real::new();
    vault::init(&pc.node, "pc").unwrap();
    let port = free_port();
    let (pc_transport, pc_host) = pc.run(&local(Some(port), false)).await;
    let ticket = pair::issue(
        &mut pc.node.meta(),
        pc.node.id(),
        pc_transport.addrs(),
        true,
        now_ms(),
        TICKET_TTL,
    )
    .unwrap();
    let laptop = Real::new();
    let first = IrohTransport::bind(laptop.node.clone(), &local(None, false))
        .await
        .unwrap();
    join(&laptop, &first, &ticket).await;
    first.close().await;
    // edits on both sides while the laptop is away
    let mut last = pc.edit("file:away");
    for _ in 0..50 {
        last = pc.edit("file:away");
    }
    pc_host.changed(pc_host.heads_of(&["file:away".into()]).unwrap());
    let offline = laptop.edit("file:laptop-offline");
    let (_laptop_transport, _laptop_host) = laptop.run(&local(None, false)).await;
    eventually_long(|| laptop.has(&last) && pc.has(&offline)).await;
}
