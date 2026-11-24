mod common;

use common::{eventually, file_item, tree, vault_of, write};
use syncret_engine::Outcome;
use syncret_net::fake::FakeNet;
use syncret_store::BlobStore;

#[tokio::test]
async fn an_edit_on_one_node_appears_byte_for_byte_on_the_other() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 2).await;
    let (pc, laptop) = (&devices[0], &devices[1]);
    let pc_item = file_item(pc, "conf");
    let laptop_item = file_item(laptop, "conf");
    let pc_host = pc.run();
    let laptop_host = laptop.run();
    pc_host.set_items(vec![pc_item.clone()]);
    laptop_host.set_items(vec![laptop_item.clone()]);
    write(&pc_item, "settings.json", b"{\"font\": 14}");
    write(&pc_item, "nested/deep/file.bin", &[0, 1, 2, 255]);
    pc.node.capture(&pc_item).await.unwrap().unwrap();
    pc_host.changed(pc_host.heads_of(std::slice::from_ref(&pc_item.id)).unwrap());
    let src = pc_item.path.clone().unwrap();
    let dst = laptop_item.path.clone().unwrap();
    eventually(|| tree(&dst) == tree(&src)).await;
    // a second edit replaces and removes files too
    std::fs::remove_file(src.join("nested/deep/file.bin")).unwrap();
    write(&pc_item, "settings.json", b"{\"font\": 16}");
    pc.node.capture(&pc_item).await.unwrap().unwrap();
    pc_host.changed(pc_host.heads_of(std::slice::from_ref(&pc_item.id)).unwrap());
    eventually(|| tree(&dst) == tree(&src)).await;
}

#[tokio::test]
async fn a_local_edit_made_before_the_arrival_is_captured_not_lost() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 2).await;
    let (pc, laptop) = (&devices[0], &devices[1]);
    let pc_item = file_item(pc, "conf");
    let laptop_item = file_item(laptop, "conf");
    let pc_host = pc.serve();
    let laptop_host = laptop.serve();
    laptop_host.set_items(vec![laptop_item.clone()]);
    write(&pc_item, "a.txt", b"one");
    pc.node.capture(&pc_item).await.unwrap().unwrap();
    laptop_host.sync_with(pc.node.id()).await.unwrap();
    assert_eq!(
        tree(laptop_item.path.as_ref().unwrap()),
        tree(pc_item.path.as_ref().unwrap())
    );
    // both sides edit, the laptop edit not yet captured
    write(&pc_item, "a.txt", b"pc edit");
    pc.node.capture(&pc_item).await.unwrap().unwrap();
    write(&laptop_item, "a.txt", b"laptop edit");
    laptop_host.sync_with(pc.node.id()).await.unwrap();
    assert_eq!(
        std::fs::read(laptop_item.path.as_ref().unwrap().join("a.txt")).unwrap(),
        b"laptop edit"
    );
    assert_eq!(laptop.node.heads(&laptop_item.id).unwrap().len(), 2);
    assert_eq!(laptop_host.needs_merge(), vec![laptop_item.id.clone()]);
    // the pc learns of the fork too
    pc_host.sync_with(laptop.node.id()).await.unwrap();
    assert_eq!(pc.node.heads(&pc_item.id).unwrap().len(), 2);
}

#[tokio::test]
async fn an_apply_waits_until_every_blob_is_stored() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 2).await;
    let (pc, laptop) = (&devices[0], &devices[1]);
    let pc_item = file_item(pc, "conf");
    let laptop_item = file_item(laptop, "conf");
    pc.serve();
    let laptop_host = laptop.serve();
    laptop_host.set_items(vec![laptop_item.clone()]);
    write(&pc_item, "big.bin", b"payload that goes missing");
    let version = pc.node.capture(&pc_item).await.unwrap().unwrap();
    // the pc loses the file blob, so the laptop can fetch only the manifest
    let lost = syncret_core::Hash::of(b"payload that goes missing");
    let blob = pc
        .node
        .data()
        .join("blobs")
        .join(&lost.to_string()[..2])
        .join(&lost.to_string()[2..]);
    std::fs::remove_file(&blob).unwrap();
    laptop_host.sync_with(pc.node.id()).await.unwrap();
    assert!(laptop.has(&version));
    assert!(!laptop.node.has_blobs(&version));
    assert!(!laptop_item.path.as_ref().unwrap().exists());
    assert_eq!(
        laptop.node.reconcile(&laptop_item).await.unwrap(),
        Outcome::MissingBlobs
    );
    // once the blob is back the next sync applies it
    pc.node.blobs().put(b"payload that goes missing").unwrap();
    laptop_host.sync_with(pc.node.id()).await.unwrap();
    assert_eq!(
        tree(laptop_item.path.as_ref().unwrap()),
        tree(pc_item.path.as_ref().unwrap())
    );
}

#[tokio::test]
async fn a_fresh_device_receives_an_item_without_forking_it() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 2).await;
    let (pc, laptop) = (&devices[0], &devices[1]);
    let pc_item = file_item(pc, "conf");
    let laptop_item = file_item(laptop, "conf");
    pc.serve();
    let laptop_host = laptop.serve();
    laptop_host.set_items(vec![laptop_item.clone()]);
    write(&pc_item, "x", b"x");
    pc.node.capture(&pc_item).await.unwrap().unwrap();
    laptop_host.sync_with(pc.node.id()).await.unwrap();
    assert_eq!(laptop.node.heads(&laptop_item.id).unwrap().len(), 1);
    assert!(laptop_host.needs_merge().is_empty());
}
