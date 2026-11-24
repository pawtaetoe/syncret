mod common;

use std::time::Duration;

use common::{eventually, vault_of};
use syncret_net::fake::FakeNet;

#[tokio::test]
async fn a_stalled_peer_does_not_hold_up_the_others() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 3).await;
    let (pc, laptop, phone) = (&devices[0], &devices[1], &devices[2]);
    net.set_stalled(pc.node.id(), phone.node.id(), true);
    net.set_stalled(laptop.node.id(), phone.node.id(), true);
    let pc_host = pc.run();
    laptop.run();
    let start = tokio::time::Instant::now();
    let version = pc.edit_and_push(&pc_host, "file:a");
    eventually(|| laptop.has(&version)).await;
    // well inside a few request timeouts
    assert!(start.elapsed() < Duration::from_secs(2));
    eventually(|| {
        pc_host
            .status()
            .get(&phone.node.id())
            .is_some_and(|s| s.failures > 0)
    })
    .await;
}

#[tokio::test]
async fn a_dropped_peer_is_retried_with_growing_backoff_and_catches_up() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 2).await;
    let (pc, laptop) = (&devices[0], &devices[1]);
    let pc_host = pc.run();
    let laptop_host = laptop.run();
    eventually(|| {
        pc_host
            .status()
            .get(&laptop.node.id())
            .is_some_and(|s| s.connected)
    })
    .await;
    net.cut(pc.node.id(), laptop.node.id());
    let version = laptop.edit_and_push(&laptop_host, "file:offline");
    // record the waits between retries as they grow
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let cap = Duration::from_millis(400);
    while seen.last() != Some(&cap) && tokio::time::Instant::now() < deadline {
        if let Some(status) = pc_host.status().get(&laptop.node.id())
            && status.failures > 0
            && seen.last() != Some(&status.backoff)
        {
            seen.push(status.backoff);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        seen.windows(2).all(|w| w[0] < w[1]),
        "backoff did not grow: {seen:?}"
    );
    assert_eq!(seen.last(), Some(&cap));
    assert!(seen.len() >= 3, "too few retries seen: {seen:?}");
    net.heal(pc.node.id(), laptop.node.id());
    eventually(|| pc.has(&version)).await;
    eventually(|| {
        pc_host
            .status()
            .get(&laptop.node.id())
            .is_some_and(|s| s.connected && s.failures == 0)
    })
    .await;
}

#[tokio::test]
async fn local_versions_reach_every_peer_without_a_resync() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 3).await;
    let hosts: Vec<_> = devices.iter().map(|d| d.run()).collect();
    for host in &hosts {
        eventually(|| host.status().values().filter(|s| s.connected).count() == 2).await;
    }
    let version = devices[1].edit_and_push(&hosts[1], "file:pushed");
    let start = tokio::time::Instant::now();
    for device in &devices {
        eventually(|| device.has(&version)).await;
    }
    // the resync is an hour away, so this came by push
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn edits_reach_a_peer_through_another_when_the_direct_link_is_down() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 3).await;
    let (pc, laptop, phone) = (&devices[0], &devices[1], &devices[2]);
    net.cut(pc.node.id(), phone.node.id());
    let pc_host = pc.run();
    laptop.run();
    phone.run();
    let version = pc.edit_and_push(&pc_host, "file:relay");
    eventually(|| phone.has(&version)).await;
}

#[tokio::test]
async fn two_devices_pair_and_converge_on_versions_and_blobs() {
    let net = FakeNet::new();
    let (pc, _) = common::admin(&net);
    let item = common::file_item(&pc, "conf");
    common::write(&item, "settings.json", b"{\"theme\": \"dark\"}");
    common::write(&item, "keys/map.json", &vec![7u8; 600_000]);
    let version = pc.node.capture(&item).await.unwrap().unwrap();
    let laptop = common::Device::new(&net);
    laptop.join(&pc.ticket(true), "laptop").await.unwrap();
    let pc_host = pc.run();
    let laptop_host = laptop.run();
    eventually(|| laptop.has(&version) && laptop_host.has_blobs(&version)).await;
    // and back the other way
    let edit = laptop.edit_and_push(&laptop_host, "file:from-laptop");
    eventually(|| pc.has(&edit)).await;
    assert_eq!(pc.all_heads(), laptop.all_heads());
    assert!(pc_host.is_member(&laptop.node.id()));
}
