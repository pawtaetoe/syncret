mod common;

use common::{Device, admin, eventually, pair_of};
use syncret_core::{Hash, NodeKey, Version};
use syncret_net::fake::FakeNet;
use syncret_net::wire::{ItemHeads, SYNC_ALPN, SyncRequest, SyncResponse};
use syncret_net::{Error, Transport, sync};

#[tokio::test]
async fn two_nodes_with_different_histories_converge() {
    let net = FakeNet::new();
    let (pc, pc_host, laptop, laptop_host) = pair_of(&net).await;
    let a1 = pc.edit("file:a", &[]);
    let a2 = pc.edit("file:a", &[&a1]);
    pc.edit("file:a", &[&a2]);
    pc.edit("file:b", &[]);
    let c1 = laptop.edit("file:c", &[]);
    laptop.edit("file:c", &[&c1]);
    pc_host.pull(laptop.node.id()).await.unwrap();
    laptop_host.pull(pc.node.id()).await.unwrap();
    assert_eq!(pc.all_heads(), laptop.all_heads());
    assert_eq!(pc.all_heads().len(), 4);
    // concurrent edits of one item stay as two heads on both
    let head = pc.node.heads("file:a").unwrap().remove(0);
    pc.edit("file:a", &[&head]);
    laptop.edit("file:a", &[&head]);
    pc_host.pull(laptop.node.id()).await.unwrap();
    laptop_host.pull(pc.node.id()).await.unwrap();
    assert_eq!(pc.all_heads(), laptop.all_heads());
    assert_eq!(pc.node.heads("file:a").unwrap().len(), 2);
}

#[tokio::test]
async fn a_long_history_reaches_a_node_that_knows_nothing() {
    let net = FakeNet::new();
    let (pc, _pc_host, laptop, laptop_host) = pair_of(&net).await;
    let mut last = pc.edit("file:long", &[]);
    for _ in 0..600 {
        last = pc.edit("file:long", &[&last]);
    }
    let pulled = laptop_host.pull(pc.node.id()).await.unwrap();
    assert_eq!(pulled.stored.len(), 601);
    assert_eq!(pulled.refused, 0);
    assert_eq!(pc.all_heads(), laptop.all_heads());
    // a second pull finds nothing new
    assert!(
        laptop_host
            .pull(pc.node.id())
            .await
            .unwrap()
            .stored
            .is_empty()
    );
}

#[tokio::test]
async fn a_node_outside_the_vault_is_refused() {
    let net = FakeNet::new();
    let (pc, pc_host) = admin(&net);
    pc.edit("file:secret", &[]);
    // a stranger with its own vault
    let (stranger, stranger_host) = admin(&net);
    assert!(matches!(
        stranger_host.pull(pc.node.id()).await,
        Err(Error::Refused(_))
    ));
    // and asking by hand with the right vault id gets nothing either
    let mut stream = stranger
        .transport
        .open(pc.node.id(), SYNC_ALPN)
        .await
        .unwrap();
    let vault = pc_host.vault().id();
    stream.send(&SyncRequest::Heads { vault }).await.unwrap();
    assert!(matches!(
        stream.recv::<SyncResponse>().await,
        Ok(SyncResponse::Refused(_))
    ));
    assert!(stranger.node.heads("file:secret").unwrap().is_empty());
}

#[tokio::test]
async fn versions_from_outsiders_or_revoked_devices_are_not_stored() {
    let net = FakeNet::new();
    let (pc, pc_host, laptop, _laptop_host) = pair_of(&net).await;
    let phone = Device::new(&net);
    phone.join(&pc.ticket(false), "phone").await.unwrap();
    let before = phone.edit("file:p", &[]);
    pc_host.revoke(&phone.node.id()).unwrap();
    // later by the wall clock, as clocks in one millisecond order by counter
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let after = phone.edit("file:p", &[&before]);
    // the laptop holds them without checks, as a buggy member might
    let outsider = NodeKey::generate().unwrap();
    let hlc = syncret_core::Timestamp {
        wall_ms: 1,
        counter: 0,
        node: outsider.id(),
    };
    let foreign = Version::new(&outsider, "file:q", vec![], Hash([4; 32]), hlc, vec![]);
    for v in [&before, &after, &foreign] {
        laptop.node.insert(v).unwrap();
    }
    let pulled = pc_host.pull(laptop.node.id()).await.unwrap();
    assert_eq!(pulled.refused, 2);
    assert!(pc_host.has_version(&before.id()));
    assert!(!pc_host.has_version(&after.id()));
    assert!(!pc_host.has_version(&foreign.id()));
    // the revoked phone itself is no longer answered
    let phone_host = syncret_net::Host::new(
        phone.node.clone(),
        phone.transport.clone(),
        common::config(),
    )
    .unwrap();
    assert!(phone_host.pull(pc.node.id()).await.is_err());
}

#[tokio::test]
async fn a_bad_signature_from_a_member_is_refused() {
    let net = FakeNet::new();
    let (pc, pc_host, laptop, _) = pair_of(&net).await;
    // a laptop that answers with a tampered version instead of its host
    let rogue = Device::new(&net);
    rogue.join(&pc.ticket(false), "rogue").await.unwrap();
    let good = rogue.edit("file:r", &[]);
    let mut bad = good.clone();
    bad.content = Hash([9; 32]);
    let transport = rogue.transport.clone();
    tokio::spawn(async move {
        while let Some(incoming) = transport.accept().await {
            let mut stream = incoming.stream;
            let bad = bad.clone();
            tokio::spawn(async move {
                while let Ok(request) = stream.recv::<SyncRequest>().await {
                    let reply = match request {
                        SyncRequest::Heads { .. } => SyncResponse::Heads(vec![ItemHeads {
                            item: "file:r".into(),
                            heads: vec![bad.id()],
                        }]),
                        SyncRequest::Versions { .. } => SyncResponse::Versions(vec![bad.encode()]),
                        SyncRequest::Announce { .. } => SyncResponse::Ok,
                    };
                    stream.send(&reply).await.unwrap();
                }
            });
        }
    });
    let pulled = pc_host.pull(rogue.node.id()).await.unwrap();
    assert_eq!(pulled.refused, 1);
    assert!(pc.node.heads("file:r").unwrap().is_empty());
    let _ = laptop;
}

#[tokio::test]
async fn an_announce_makes_the_peer_pull() {
    let net = FakeNet::new();
    let (pc, pc_host, laptop, _laptop_host) = pair_of(&net).await;
    let v = pc.edit("file:new", &[]);
    let heads = vec![ItemHeads {
        item: "file:new".into(),
        heads: vec![v.id()],
    }];
    sync::announce(&pc_host, laptop.node.id(), heads)
        .await
        .unwrap();
    eventually(|| laptop.node.meta().get(&v.id()).unwrap().is_some()).await;
}
