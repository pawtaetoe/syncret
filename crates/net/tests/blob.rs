mod common;

use std::time::Duration;

use common::{Device, blob_count, file_item, pair_of, write};
use syncret_core::Hash;
use syncret_net::fake::FakeNet;
use syncret_net::wire::{BlobRequest, BlobResponse, CHUNK};
use syncret_net::{Error, Transport, blob};
use syncret_store::BlobStore;

fn big(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

fn partial_len(device: &Device, hash: &Hash) -> u64 {
    std::fs::metadata(device.node.data().join("partial").join(hash.to_string()))
        .map(|m| m.len())
        .unwrap_or(0)
}

#[tokio::test]
async fn a_cut_fetch_resumes_from_its_offset() {
    let net = FakeNet::new();
    let (pc, _pc_host, laptop, laptop_host) = pair_of(&net).await;
    let bytes = big(CHUNK * 12 + 77);
    let hash = pc.node.blobs().put(&bytes).unwrap();
    // slow frames so the cut lands part way through
    net.set_latency(pc.node.id(), laptop.node.id(), Duration::from_millis(15));
    let fetching = {
        let host = laptop_host.clone();
        let peer = pc.node.id();
        tokio::spawn(async move { blob::fetch(&host, peer, hash).await })
    };
    common::eventually(|| partial_len(&laptop, &hash) >= (CHUNK * 4) as u64).await;
    net.cut(pc.node.id(), laptop.node.id());
    assert!(fetching.await.unwrap().is_err());
    let kept = partial_len(&laptop, &hash);
    assert!(kept > 0 && kept < bytes.len() as u64);
    assert!(!laptop.node.blobs().has(&hash));
    net.heal(pc.node.id(), laptop.node.id());
    net.set_latency(pc.node.id(), laptop.node.id(), Duration::ZERO);
    blob::fetch(&laptop_host, pc.node.id(), hash).await.unwrap();
    assert_eq!(laptop.node.blobs().get(&hash).unwrap(), bytes);
    assert_eq!(partial_len(&laptop, &hash), 0);
}

#[tokio::test]
async fn the_resumed_request_starts_at_the_partial_length() {
    let net = FakeNet::new();
    let (pc, _pc_host, laptop, laptop_host) = pair_of(&net).await;
    let rogue = member_without_host(&net, &pc).await;
    let bytes = big(CHUNK * 3);
    let hash = Hash::of(&bytes);
    let half = &bytes[..CHUNK + 5];
    let folder = laptop.node.data().join("partial");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(hash.to_string()), half).unwrap();
    // a member answering by hand records the offset asked for
    let (asked_tx, mut asked) = tokio::sync::mpsc::unbounded_channel();
    serve_by_hand(&rogue, move |offset| {
        asked_tx.send(offset).unwrap();
        bytes.clone()
    });
    blob::fetch(&laptop_host, rogue.node.id(), hash)
        .await
        .unwrap();
    assert_eq!(asked.recv().await.unwrap(), (CHUNK + 5) as u64);
    assert_eq!(laptop.node.blobs().get(&hash).unwrap().len(), CHUNK * 3);
}

#[tokio::test]
async fn a_blob_that_does_not_match_its_hash_is_discarded() {
    let net = FakeNet::new();
    let (pc, _pc_host, laptop, laptop_host) = pair_of(&net).await;
    let rogue = member_without_host(&net, &pc).await;
    let wanted = Hash::of(b"the real bytes");
    serve_by_hand(&rogue, |_| b"some other bytes".to_vec());
    let result = blob::fetch(&laptop_host, rogue.node.id(), wanted).await;
    assert!(matches!(
        result,
        Err(Error::Store(syncret_store::Error::Corrupt(_)))
    ));
    assert!(!laptop.node.blobs().has(&wanted));
    assert_eq!(partial_len(&laptop, &wanted), 0);
}

#[tokio::test]
async fn a_version_fetches_exactly_the_blobs_it_needs() {
    let net = FakeNet::new();
    let (pc, _pc_host, laptop, laptop_host) = pair_of(&net).await;
    let item = file_item(&pc, "conf");
    write(&item, "a.txt", b"alpha");
    write(&item, "sub/b.txt", b"beta");
    write(&item, "sub/c.txt", b"alpha");
    let version = pc.node.capture(&item).await.unwrap().unwrap();
    pc.node.blobs().put(b"unrelated").unwrap();
    laptop_host.pull(pc.node.id()).await.unwrap();
    let before = blob_count(&laptop);
    blob::fetch_for(&laptop_host, pc.node.id(), &version)
        .await
        .unwrap();
    // the manifest and two distinct files
    assert_eq!(blob_count(&laptop) - before, 3);
    assert!(!laptop.node.blobs().has(&Hash::of(b"unrelated")));
    // asking again fetches nothing
    blob::fetch_for(&laptop_host, pc.node.id(), &version)
        .await
        .unwrap();
    assert_eq!(blob_count(&laptop) - before, 3);
}

#[tokio::test]
async fn a_missing_blob_is_reported() {
    let net = FakeNet::new();
    let (pc, _pc_host, _laptop, laptop_host) = pair_of(&net).await;
    let result = blob::fetch(&laptop_host, pc.node.id(), Hash([1; 32])).await;
    assert!(matches!(
        result,
        Err(Error::Store(syncret_store::Error::Missing(_)))
    ));
}

// a member that runs no host, so a test can answer for it
async fn member_without_host(net: &FakeNet, admin: &Device) -> Device {
    let device = Device::new(net);
    device.join(&admin.ticket(false), "rogue").await.unwrap();
    device
}

// answers blob requests on device instead of its host, with bytes from answer
fn serve_by_hand(device: &Device, answer: impl Fn(u64) -> Vec<u8> + Send + Sync + 'static) {
    let transport = device.transport.clone();
    let answer = std::sync::Arc::new(answer);
    tokio::spawn(async move {
        while let Some(incoming) = transport.accept().await {
            let answer = answer.clone();
            let mut stream = incoming.stream;
            tokio::spawn(async move {
                while let Ok(BlobRequest::Get { offset, .. }) = stream.recv::<BlobRequest>().await {
                    let bytes = answer(offset);
                    stream
                        .send(&BlobResponse::Start {
                            size: bytes.len() as u64,
                        })
                        .await
                        .unwrap();
                    for chunk in bytes[offset as usize..].chunks(CHUNK) {
                        stream
                            .send(&BlobResponse::Chunk(chunk.to_vec()))
                            .await
                            .unwrap();
                    }
                    stream.send(&BlobResponse::End).await.unwrap();
                }
            });
        }
    });
}
