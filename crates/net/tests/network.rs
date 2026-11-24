// the phase 2 cases of the network fault matrix, on the fake transport
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Device, admin, config, eventually, file_item, tree, vault_of, write};
use syncret_core::{Hash, Version};
use syncret_net::fake::FakeNet;
use syncret_net::wire::{
    BlobRequest, BlobResponse, CHUNK, ItemHeads, SYNC_ALPN, SyncRequest, SyncResponse,
};
use syncret_net::{Error, Host, Transport, blob, peers};

// a member whose transport takes streams and never answers
fn mute(device: &Device) {
    let transport = device.transport.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Some(incoming) = transport.accept().await {
            held.push(incoming);
        }
    });
}

// a member answering sync and blob requests with what answer gives
fn rogue(device: &Device, heads: Vec<ItemHeads>, versions: Vec<Vec<u8>>, blob: Vec<u8>) {
    let transport = device.transport.clone();
    tokio::spawn(async move {
        while let Some(incoming) = transport.accept().await {
            let (heads, versions, blob) = (heads.clone(), versions.clone(), blob.clone());
            let mut stream = incoming.stream;
            if incoming.alpn == SYNC_ALPN {
                tokio::spawn(async move {
                    while let Ok(request) = stream.recv::<SyncRequest>().await {
                        let reply = match request {
                            SyncRequest::Heads { .. } => SyncResponse::Heads(heads.clone()),
                            SyncRequest::Versions { .. } => {
                                SyncResponse::Versions(versions.clone())
                            }
                            SyncRequest::Announce { .. } => SyncResponse::Ok,
                        };
                        if stream.send(&reply).await.is_err() {
                            return;
                        }
                    }
                });
            } else {
                tokio::spawn(async move {
                    while let Ok(BlobRequest::Get { .. }) = stream.recv::<BlobRequest>().await {
                        let _ = stream
                            .send(&BlobResponse::Start {
                                size: blob.len() as u64,
                            })
                            .await;
                        let _ = stream.send(&BlobResponse::Chunk(blob.clone())).await;
                        let _ = stream.send(&BlobResponse::End).await;
                    }
                });
            }
        }
    });
}

fn push(device: &Device, host: &Host, item: &str) -> Version {
    device.edit_and_push(host, item)
}

// timeouts

#[tokio::test]
async fn a_peer_that_never_answers_is_dropped_and_retried_without_blocking_others() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 3).await;
    let (pc, laptop, silent) = (&devices[0], &devices[1], &devices[2]);
    mute(silent);
    let pc_host = pc.run();
    laptop.run();
    let start = tokio::time::Instant::now();
    let version = push(pc, &pc_host, "file:a");
    eventually(|| laptop.has(&version)).await;
    assert!(start.elapsed() < Duration::from_millis(1500));
    eventually(|| {
        pc_host
            .status()
            .get(&silent.node.id())
            .is_some_and(|s| s.failures >= 2)
    })
    .await;
    assert!(!pc_host.status()[&silent.node.id()].connected);
}

#[tokio::test]
async fn a_slow_peer_is_dropped_then_syncs_once_it_answers_in_time() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 2).await;
    let (pc, laptop) = (&devices[0], &devices[1]);
    net.set_latency(pc.node.id(), laptop.node.id(), Duration::from_secs(1));
    let pc_host = pc.run();
    let laptop_host = laptop.run();
    let version = push(pc, &pc_host, "file:slow");
    eventually(|| {
        laptop_host
            .status()
            .get(&pc.node.id())
            .is_some_and(|s| s.failures >= 1)
    })
    .await;
    assert!(!laptop.has(&version));
    net.set_latency(pc.node.id(), laptop.node.id(), Duration::from_millis(20));
    eventually(|| laptop.has(&version)).await;
}

// disconnection

// a pc with three file items and a laptop that syncs by hand
async fn sync_fixture(net: &FakeNet) -> (Vec<Device>, Arc<Host>, Vec<syncret_core::Item>) {
    let devices = vault_of(net, 2).await;
    let (pc, laptop) = (&devices[0], &devices[1]);
    pc.serve();
    let laptop_host = laptop.serve();
    let mut laptop_items = Vec::new();
    for name in ["a", "b", "c"] {
        let item = file_item(pc, name);
        write(&item, "one.txt", name.as_bytes());
        write(&item, "two.bin", &vec![name.as_bytes()[0]; 3000]);
        pc.node.capture(&item).await.unwrap().unwrap();
        laptop_items.push(file_item(laptop, name));
    }
    laptop_host.set_items(laptop_items.clone());
    (devices, laptop_host, laptop_items)
}

fn converged(devices: &[Device], laptop_items: &[syncret_core::Item]) -> bool {
    devices[0].all_heads() == devices[1].all_heads()
        && laptop_items.iter().all(|item| {
            let name = item.id.trim_start_matches("file:");
            tree(item.path.as_ref().unwrap()) == tree(&devices[0].dir.path().join(name))
        })
}

#[tokio::test]
async fn a_cut_at_any_step_of_a_sync_converges_on_the_next_connection() {
    // how many frames a clean sync takes
    let net = FakeNet::new();
    let (devices, laptop_host, items) = sync_fixture(&net).await;
    // pairing already sent a few frames on the link
    let before = net.frames(devices[0].node.id(), devices[1].node.id());
    laptop_host
        .receive_from(devices[0].node.id())
        .await
        .unwrap();
    assert!(converged(&devices, &items));
    let total = net.frames(devices[0].node.id(), devices[1].node.id()) - before;
    assert!(total > 10);
    // the heads exchange, the version fetch and every blob transfer, cut in turn
    for cut in 0..total {
        let net = FakeNet::new();
        let (devices, laptop_host, items) = sync_fixture(&net).await;
        net.drop_after(devices[0].node.id(), devices[1].node.id(), cut);
        let first = laptop_host.receive_from(devices[0].node.id()).await;
        assert!(first.is_err(), "cut at {cut} went unnoticed");
        laptop_host.sync_with(devices[0].node.id()).await.unwrap();
        assert!(
            converged(&devices, &items),
            "cut at frame {cut} did not converge"
        );
    }
}

#[tokio::test]
async fn a_blob_cut_mid_transfer_resumes_from_its_offset() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 2).await;
    let (pc, laptop) = (&devices[0], &devices[1]);
    pc.serve();
    let laptop_host = laptop.serve();
    let bytes: Vec<u8> = (0..CHUNK * 10).map(|i| (i % 249) as u8).collect();
    let hash = syncret_store::BlobStore::put(pc.node.blobs(), &bytes).unwrap();
    let link = (pc.node.id(), laptop.node.id());
    // request, start and five chunks, then the link drops
    net.drop_after(link.0, link.1, 7);
    assert!(blob::fetch(&laptop_host, pc.node.id(), hash).await.is_err());
    let before = net.frames(link.0, link.1);
    blob::fetch(&laptop_host, pc.node.id(), hash).await.unwrap();
    let resumed = net.frames(link.0, link.1) - before;
    // a fresh fetch is a request, a start, ten chunks and an end
    assert!(resumed < 13, "sent {resumed} frames, as if from the start");
    assert_eq!(
        syncret_store::BlobStore::get(laptop.node.blobs(), &hash).unwrap(),
        bytes
    );
}

// offline

#[tokio::test]
async fn an_offline_node_catches_up_from_whichever_peer_is_up() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 3).await;
    let (pc, laptop, phone) = (&devices[0], &devices[1], &devices[2]);
    let hosts: Vec<_> = devices.iter().map(|d| d.run()).collect();
    net.partition(vec![
        vec![pc.node.id(), laptop.node.id()],
        vec![phone.node.id()],
    ]);
    let mut last = pc.edit("file:many", &[]);
    for _ in 0..200 {
        last = pc.edit("file:many", &[&last]);
    }
    hosts[0].changed(hosts[0].heads_of(&["file:many".into()]).unwrap());
    eventually(|| laptop.has(&last)).await;
    // the pc goes away, the phone returns and only the laptop is there
    net.cut(pc.node.id(), phone.node.id());
    net.heal_partition();
    eventually(|| phone.has(&last)).await;
    assert_eq!(phone.version_count("file:many"), 201);
}

#[tokio::test]
async fn edits_made_offline_reach_the_others_on_return() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 2).await;
    let (pc, laptop) = (&devices[0], &devices[1]);
    pc.run();
    let laptop_host = laptop.run();
    net.partition(vec![vec![pc.node.id()], vec![laptop.node.id()]]);
    let mut last = None;
    for _ in 0..20 {
        last = Some(push(laptop, &laptop_host, "file:away"));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!pc.has(last.as_ref().unwrap()));
    net.heal_partition();
    eventually(|| pc.has(last.as_ref().unwrap())).await;
    assert_eq!(pc.version_count("file:away"), 20);
}

// ordering and duplicates

#[tokio::test]
async fn the_same_versions_from_two_peers_at_once_are_stored_once() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 3).await;
    let (pc, laptop, phone) = (&devices[0], &devices[1], &devices[2]);
    pc.serve();
    let laptop_host = laptop.serve();
    let phone_host = phone.serve();
    let mut last = pc.edit("file:twice", &[]);
    for _ in 0..49 {
        last = pc.edit("file:twice", &[&last]);
    }
    laptop_host.pull(pc.node.id()).await.unwrap();
    let (a, b) = tokio::join!(
        phone_host.pull(pc.node.id()),
        phone_host.pull(laptop.node.id())
    );
    let stored = a.unwrap().stored.len() + b.unwrap().stored.len();
    assert!(stored >= 50);
    assert_eq!(phone.version_count("file:twice"), 50);
    assert_eq!(phone.all_heads(), pc.all_heads());
}

#[tokio::test]
async fn versions_out_of_order_or_with_unknown_parents_are_handled() {
    let net = FakeNet::new();
    let (pc, pc_host) = admin(&net);
    let laptop = Device::new(&net);
    laptop.join(&pc.ticket(false), "laptop").await.unwrap();
    let laptop_host = laptop.serve();
    let odd = Device::new(&net);
    odd.join(&pc.ticket(false), "odd").await.unwrap();
    let v1 = odd.edit("file:chain", &[]);
    let v2 = odd.edit("file:chain", &[&v1]);
    let v3 = odd.edit("file:chain", &[&v2]);
    for v in [&v1, &v2, &v3] {
        laptop.node.insert(v).unwrap();
    }
    // the odd member sends the newest first and leaves out the middle one
    let heads = vec![ItemHeads {
        item: "file:chain".into(),
        heads: vec![v3.id()],
    }];
    rogue(
        &odd,
        heads,
        vec![v3.encode(), v1.encode(), v3.encode()],
        vec![],
    );
    let pulled = pc_host.pull(odd.node.id()).await.unwrap();
    assert!(pc.has(&v1));
    assert!(!pc.has(&v3));
    assert_eq!(pulled.refused, 1);
    // an honest peer fills the gap
    pc_host.pull(laptop.node.id()).await.unwrap();
    assert!(pc.has(&v2) && pc.has(&v3));
    assert_eq!(pc.version_count("file:chain"), 3);
    let _ = laptop_host;
}

#[tokio::test]
async fn delayed_and_repeated_pushes_converge() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 3).await;
    let ids: Vec<_> = devices.iter().map(|d| d.node.id()).collect();
    net.set_latency(ids[0], ids[1], Duration::from_millis(30));
    net.set_latency(ids[1], ids[2], Duration::from_millis(70));
    net.set_latency(ids[0], ids[2], Duration::from_millis(5));
    let hosts: Vec<_> = devices.iter().map(|d| d.run()).collect();
    for round in 0..5 {
        for (i, device) in devices.iter().enumerate() {
            let item = format!("file:d{i}");
            push(device, &hosts[i], &item);
            // the same news again
            hosts[i].changed(hosts[i].heads_of(&[item]).unwrap());
        }
        let _ = round;
    }
    eventually(|| {
        devices
            .iter()
            .all(|d| d.all_heads() == devices[0].all_heads())
    })
    .await;
    for device in &devices {
        for i in 0..3 {
            assert_eq!(device.version_count(&format!("file:d{i}")), 5);
        }
    }
}

// bad peers

#[tokio::test]
async fn bad_peers_are_refused_without_disturbing_a_good_one() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 3).await;
    let (pc, laptop, bad) = (&devices[0], &devices[1], &devices[2]);
    // the bad member offers a tampered version and junk for every blob
    let real = bad.edit("file:conf", &[]);
    let mut tampered = real.clone();
    tampered.meta = b"changed after signing".to_vec();
    let heads = vec![ItemHeads {
        item: "file:conf".into(),
        heads: vec![tampered.id()],
    }];
    rogue(bad, heads, vec![tampered.encode()], b"junk".to_vec());
    let pc_item = file_item(pc, "conf");
    let laptop_item = file_item(laptop, "conf");
    let pc_host = pc.run();
    let laptop_host = laptop.run();
    pc_host.set_items(vec![pc_item.clone()]);
    write(&laptop_item, "settings.json", b"{\"good\": true}");
    laptop.node.capture(&laptop_item).await.unwrap().unwrap();
    laptop_host.changed(
        laptop_host
            .heads_of(std::slice::from_ref(&laptop_item.id))
            .unwrap(),
    );
    eventually(|| tree(pc_item.path.as_ref().unwrap()) == tree(laptop_item.path.as_ref().unwrap()))
        .await;
    assert!(!pc.has(&tampered));
    // a corrupt blob from the bad member is never stored
    let wanted = Hash::of(b"what the pc wanted");
    assert!(blob::fetch(&pc_host, bad.node.id(), wanted).await.is_err());
    assert!(!syncret_store::BlobStore::has(pc.node.blobs(), &wanted));
    // a stranger is refused and a removed device stops being answered
    let (_stranger, stranger_host) = admin(&net);
    assert!(matches!(
        stranger_host.pull(pc.node.id()).await,
        Err(Error::Refused(_))
    ));
    pc_host.revoke(&bad.node.id()).unwrap();
    let bad_host = Host::new(bad.node.clone(), bad.transport.clone(), config()).unwrap();
    assert!(bad_host.pull(pc.node.id()).await.is_err());
    // and the good peer still syncs
    let later = push(laptop, &laptop_host, "file:later");
    eventually(|| pc.has(&later)).await;
}

// restarts

#[test]
fn a_node_killed_during_sync_restarts_and_converges() {
    let net = FakeNet::new();
    let main = tokio::runtime::Runtime::new().unwrap();
    let laptop_dir = tempfile::tempdir().unwrap();
    let data = laptop_dir.path().join("data");
    // many items, each a manifest and a file to fetch one after another
    let (pc, pc_host, ticket, wanted) = main.block_on(async {
        let (pc, host) = admin(&net);
        let mut wanted = Vec::new();
        for i in 0..80 {
            let item = file_item(&pc, &format!("i{i}"));
            write(&item, "f.txt", format!("content {i}").as_bytes());
            wanted.push(pc.node.capture(&item).await.unwrap().unwrap());
        }
        tokio::spawn(peers::run(host.clone()));
        let ticket = pc.ticket(true);
        (pc, host, ticket, wanted)
    });
    let fetched = |data: &std::path::Path| {
        let blobs = syncret_store::FsBlobs::open(data).unwrap();
        wanted
            .iter()
            .filter(|v| syncret_store::BlobStore::has(&blobs, &v.content))
            .count()
    };
    // the laptop runs on a runtime of its own, so stopping it kills every task at once
    let first = tokio::runtime::Runtime::new().unwrap();
    let laptop_id = first.block_on(async {
        let node = Arc::new(syncret_engine::Node::open(&data).unwrap());
        let transport = Arc::new(net.join(node.id()));
        let now = syncret_net::now_ms();
        syncret_net::pair::join(
            &node,
            transport.as_ref(),
            &ticket,
            "laptop",
            common::TIMEOUT,
            now,
        )
        .await
        .unwrap();
        net.set_latency(pc.node.id(), node.id(), Duration::from_millis(4));
        let host = Host::new(node.clone(), transport, config()).unwrap();
        tokio::spawn(host.clone().serve());
        tokio::spawn(peers::run(host));
        node.id()
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while fetched(&data) < 5 {
        assert!(
            std::time::Instant::now() < deadline,
            "the sync never started"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    first.shutdown_timeout(Duration::from_secs(5));
    net.leave(laptop_id);
    let partial = fetched(&data);
    assert!(partial < wanted.len(), "the sync finished before the kill");
    let second = tokio::runtime::Runtime::new().unwrap();
    second.block_on(async {
        let node = Arc::new(syncret_engine::Node::open(&data).unwrap());
        let transport = Arc::new(net.join(node.id()));
        net.set_latency(pc.node.id(), node.id(), Duration::ZERO);
        let host = Host::new(node.clone(), transport, config()).unwrap();
        tokio::spawn(host.clone().serve());
        tokio::spawn(peers::run(host.clone()));
        eventually(|| wanted.iter().all(|v| node.has_blobs(v))).await;
        assert_eq!(
            node.heads("file:i0").unwrap(),
            pc.node.heads("file:i0").unwrap()
        );
    });
    let _ = pc_host;
}
