use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use syncret_core::{Hash, NodeId, Version};
use syncret_store::BlobStore;
use tokio::time::timeout;

use crate::Error;
use crate::host::Host;
use crate::transport::Stream;
use crate::vault::MEMBERS;
use crate::wire::{BLOB_ALPN, BlobRequest, BlobResponse, CHUNK};

// largest blob a node accepts from a peer
const MAX_BLOB: u64 = 4 << 30;

// one fetch per blob at a time, so two never append to the same partial file
#[derive(Default)]
pub(crate) struct Fetching(Mutex<HashMap<Hash, Arc<tokio::sync::Mutex<()>>>>);

impl Fetching {
    fn lock_for(&self, hash: Hash) -> Arc<tokio::sync::Mutex<()>> {
        self.0
            .lock()
            .expect("fetching lock")
            .entry(hash)
            .or_default()
            .clone()
    }
}

// answers blob requests from a member until it finishes the stream
pub(crate) async fn answer(host: &Host, stream: &mut Stream) -> Result<(), Error> {
    loop {
        let request = match timeout(host.timeout(), stream.recv::<BlobRequest>()).await {
            Err(_) => return Err(Error::Timeout),
            Ok(Err(Error::Closed)) => return Ok(()),
            Ok(request) => request?,
        };
        let BlobRequest::Get { hash, offset } = request;
        // a damaged copy reads as missing, never sent on
        let Ok(bytes) = host.node().blobs().get(&hash) else {
            stream.send(&BlobResponse::Missing).await?;
            continue;
        };
        stream
            .send(&BlobResponse::Start {
                size: bytes.len() as u64,
            })
            .await?;
        let from = (offset as usize).min(bytes.len());
        for chunk in bytes[from..].chunks(CHUNK) {
            stream.send(&BlobResponse::Chunk(chunk.to_vec())).await?;
        }
        stream.send(&BlobResponse::End).await?;
    }
}

fn partial(host: &Host, hash: &Hash) -> PathBuf {
    host.node().data().join("partial").join(hash.to_string())
}

// fetches hash from peer into the blob store, resuming a partial download
pub async fn fetch(host: &Host, peer: NodeId, hash: Hash) -> Result<(), Error> {
    let lock = host.fetching().lock_for(hash);
    let _one = lock.lock().await;
    if host.node().blobs().get(&hash).is_ok() {
        return Ok(());
    }
    let path = partial(host, &hash);
    std::fs::create_dir_all(path.parent().expect("partial folder"))?;
    let wait = host.timeout();
    let mut stream = timeout(wait, host.transport().open(peer, BLOB_ALPN))
        .await
        .map_err(|_| Error::Timeout)??;
    let mut offset = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let size = loop {
        let size = start(&mut stream, wait, hash, offset).await?;
        if offset <= size {
            break size;
        }
        // a partial longer than the blob is junk, start over
        std::fs::remove_file(&path)?;
        offset = 0;
        drain(&mut stream, wait).await?;
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    loop {
        match timeout(wait, stream.recv::<BlobResponse>())
            .await
            .map_err(|_| Error::Timeout)??
        {
            BlobResponse::Chunk(bytes) => {
                offset += bytes.len() as u64;
                if offset > size {
                    drop(file);
                    std::fs::remove_file(&path)?;
                    return Err(Error::Refused("blob longer than announced".into()));
                }
                file.write_all(&bytes)?;
            }
            BlobResponse::End => break,
            _ => return Err(Error::Refused("unexpected blob answer".into())),
        }
    }
    let _ = stream.finish().await;
    file.sync_all()?;
    drop(file);
    let bytes = std::fs::read(&path)?;
    std::fs::remove_file(&path)?;
    if Hash::of(&bytes) != hash {
        return Err(Error::Store(syncret_store::Error::Corrupt(hash)));
    }
    host.node().blobs().put(&bytes)?;
    Ok(())
}

// asks for hash from offset and returns its size
async fn start(
    stream: &mut Stream,
    wait: std::time::Duration,
    hash: Hash,
    offset: u64,
) -> Result<u64, Error> {
    stream.send(&BlobRequest::Get { hash, offset }).await?;
    match timeout(wait, stream.recv::<BlobResponse>())
        .await
        .map_err(|_| Error::Timeout)??
    {
        BlobResponse::Start { size } if size <= MAX_BLOB => Ok(size),
        BlobResponse::Start { .. } => Err(Error::Refused("blob too large".into())),
        BlobResponse::Missing => Err(Error::Store(syncret_store::Error::Missing(hash))),
        BlobResponse::Refused(why) => Err(Error::Refused(why)),
        _ => Err(Error::Refused("unexpected blob answer".into())),
    }
}

// skips the rest of an answer before asking again
async fn drain(stream: &mut Stream, wait: std::time::Duration) -> Result<(), Error> {
    loop {
        match timeout(wait, stream.recv::<BlobResponse>())
            .await
            .map_err(|_| Error::Timeout)??
        {
            BlobResponse::End => return Ok(()),
            BlobResponse::Chunk(_) => {}
            _ => return Err(Error::Refused("unexpected blob answer".into())),
        }
    }
}

// fetches every blob version needs, its content first and then what that points to
pub async fn fetch_for(host: &Host, peer: NodeId, version: &Version) -> Result<(), Error> {
    if version.item == MEMBERS {
        return Ok(());
    }
    let kind_id = version.item.split(':').next().unwrap_or_default();
    let kind = syncret_engine::kind(kind_id)?;
    fetch(host, peer, version.content).await?;
    let content = host.node().blobs().get(&version.content)?;
    for hash in kind.references(&content)? {
        fetch(host, peer, hash).await?;
    }
    Ok(())
}
