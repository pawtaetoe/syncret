mod common;

use std::time::Duration;

use common::{NOTES, eventually, tree, vault_of};
use syncret_net::fake::FakeNet;
use syncret_net::run::RECIPES;

fn put(path: &std::path::Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_is_captured_quickly_and_a_burst_makes_one_version() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 1).await;
    let pc = &devices[0];
    pc.write_recipes(NOTES);
    put(&pc.home().join("notes/a.txt"), b"start");
    pc.start();
    eventually(|| pc.version_count("file:notes") == 1).await;
    let start = tokio::time::Instant::now();
    for i in 0..20 {
        put(
            &pc.home().join("notes/a.txt"),
            format!("draft {i}").as_bytes(),
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    eventually(|| pc.version_count("file:notes") == 2).await;
    assert!(start.elapsed() < Duration::from_millis(1500));
    // nothing more arrives once the burst settled
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(pc.version_count("file:notes"), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_made_while_stopped_are_captured_on_start() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 1).await;
    let pc = &devices[0];
    pc.write_recipes(NOTES);
    put(
        &pc.home().join("notes/offline.txt"),
        b"written while stopped",
    );
    assert_eq!(pc.version_count("file:notes"), 0);
    pc.start();
    eventually(|| pc.version_count("file:notes") == 1).await;
    assert_eq!(pc.version_count(RECIPES), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recipe_added_on_one_device_becomes_an_item_on_the_other() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 2).await;
    let (pc, laptop) = (&devices[0], &devices[1]);
    pc.write_recipes("");
    let pc_host = pc.start();
    let laptop_host = laptop.start();
    eventually(|| laptop.settings().recipes.exists()).await;
    pc.write_recipes(NOTES);
    eventually(|| laptop_host.items().iter().any(|i| i.id == "file:notes")).await;
    put(&pc.home().join("notes/todo.txt"), b"buy milk");
    eventually(|| tree(&laptop.home().join("notes")) == tree(&pc.home().join("notes"))).await;
    assert!(pc_host.items().iter().any(|i| i.id == "file:notes"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recipes_file_created_after_start_is_picked_up() {
    let net = FakeNet::new();
    let devices = vault_of(&net, 1).await;
    let pc = &devices[0];
    std::fs::create_dir_all(pc.home()).unwrap();
    put(&pc.home().join("notes/a.txt"), b"already here");
    let host = pc.start();
    tokio::time::sleep(Duration::from_millis(200)).await;
    pc.write_recipes(NOTES);
    eventually(|| host.items().iter().any(|i| i.id == "file:notes")).await;
    eventually(|| pc.version_count("file:notes") == 1).await;
}
