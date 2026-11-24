use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use syncret_core::Hash;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::Error;

// no frame may be larger, so a peer cannot make a node allocate without bound
pub const MAX_FRAME: usize = 1 << 20;

// blob bytes per chunk frame, well under the frame limit
pub const CHUNK: usize = 256 << 10;

// most version ids asked for in one request
pub const MAX_IDS: usize = 256;

pub const SYNC_ALPN: &[u8] = b"syncret/sync/1";
pub const BLOB_ALPN: &[u8] = b"syncret/blob/1";
pub const PAIR_ALPN: &[u8] = b"syncret/pair/1";

// the heads of one item
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemHeads {
    pub item: String,
    pub heads: Vec<Hash>,
}

// requests on syncret/sync/1, several in turn on one stream
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncRequest {
    Heads { vault: Hash },
    // want and their ancestors, stopping at ancestors of have
    Versions { want: Vec<Hash>, have: Vec<Hash> },
    Announce { vault: Hash, heads: Vec<ItemHeads> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncResponse {
    Heads(Vec<ItemHeads>),
    // encoded versions, children before parents, cut short at the frame limit
    Versions(Vec<Vec<u8>>),
    Ok,
    Refused(String),
}

// requests on syncret/blob/1
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlobRequest {
    Get { hash: Hash, offset: u64 },
}

// a blob answer is Start, then chunks, then End
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlobResponse {
    Start { size: u64 },
    Chunk(Vec<u8>),
    End,
    Missing,
    Refused(String),
}

// the one request on syncret/pair/1
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairRequest {
    pub vault: Hash,
    pub secret: [u8; 32],
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairResponse {
    // the membership history, parents first
    Welcome { versions: Vec<Vec<u8>> },
    Refused(String),
}

// one message as frame bytes, refused when over the limit
pub fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, Error> {
    let bytes = postcard::to_stdvec(message)?;
    if bytes.len() > MAX_FRAME {
        return Err(Error::TooLarge(bytes.len()));
    }
    Ok(bytes)
}

// one message from frame bytes, the whole frame must be used
pub fn decode<T: DeserializeOwned>(frame: &[u8]) -> Result<T, Error> {
    if frame.len() > MAX_FRAME {
        return Err(Error::TooLarge(frame.len()));
    }
    let (message, rest) = postcard::take_from_bytes(frame)?;
    if !rest.is_empty() {
        return Err(Error::Decode(postcard::Error::DeserializeBadEncoding));
    }
    Ok(message)
}

// writes a frame as a four byte length then the bytes
pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, frame: &[u8]) -> Result<(), Error> {
    if frame.len() > MAX_FRAME {
        return Err(Error::TooLarge(frame.len()));
    }
    w.write_all(&(frame.len() as u32).to_be_bytes()).await?;
    w.write_all(frame).await?;
    Ok(())
}

// the next frame, none when the stream ended cleanly between frames
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Vec<u8>>, Error> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < len.len() {
        let n = r.read(&mut len[got..]).await?;
        if n == 0 {
            return if got == 0 {
                Ok(None)
            } else {
                Err(Error::Truncated)
            };
        }
        got += n;
    }
    let len = u32::from_be_bytes(len) as usize;
    // checked before allocating
    if len > MAX_FRAME {
        return Err(Error::TooLarge(len));
    }
    let mut frame = vec![0u8; len];
    r.read_exact(&mut frame).await.map_err(|e| match e.kind() {
        std::io::ErrorKind::UnexpectedEof => Error::Truncated,
        _ => Error::Io(e),
    })?;
    Ok(Some(frame))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn hash() -> impl Strategy<Value = Hash> {
        any::<[u8; 32]>().prop_map(Hash)
    }

    fn bytes() -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(any::<u8>(), 0..300)
    }

    fn item_heads() -> impl Strategy<Value = ItemHeads> {
        (".{0,40}", proptest::collection::vec(hash(), 0..4))
            .prop_map(|(item, heads)| ItemHeads { item, heads })
    }

    fn sync_request() -> impl Strategy<Value = SyncRequest> {
        prop_oneof![
            hash().prop_map(|vault| SyncRequest::Heads { vault }),
            (
                proptest::collection::vec(hash(), 0..10),
                proptest::collection::vec(hash(), 0..10)
            )
                .prop_map(|(want, have)| SyncRequest::Versions { want, have }),
            (hash(), proptest::collection::vec(item_heads(), 0..5))
                .prop_map(|(vault, heads)| SyncRequest::Announce { vault, heads }),
        ]
    }

    fn sync_response() -> impl Strategy<Value = SyncResponse> {
        prop_oneof![
            proptest::collection::vec(item_heads(), 0..5).prop_map(SyncResponse::Heads),
            proptest::collection::vec(bytes(), 0..5).prop_map(SyncResponse::Versions),
            Just(SyncResponse::Ok),
            ".{0,40}".prop_map(SyncResponse::Refused),
        ]
    }

    fn blob_response() -> impl Strategy<Value = BlobResponse> {
        prop_oneof![
            any::<u64>().prop_map(|size| BlobResponse::Start { size }),
            bytes().prop_map(BlobResponse::Chunk),
            Just(BlobResponse::End),
            Just(BlobResponse::Missing),
            ".{0,40}".prop_map(BlobResponse::Refused),
        ]
    }

    fn pair_response() -> impl Strategy<Value = PairResponse> {
        prop_oneof![
            proptest::collection::vec(bytes(), 0..5)
                .prop_map(|versions| PairResponse::Welcome { versions }),
            ".{0,40}".prop_map(PairResponse::Refused),
        ]
    }

    fn round_trips<T>(message: T) -> Result<(), TestCaseError>
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        prop_assert_eq!(decode::<T>(&encode(&message).unwrap()).unwrap(), message);
        Ok(())
    }

    proptest! {
        #[test]
        fn every_message_round_trips(
            sync in sync_request(),
            sync_back in sync_response(),
            hash in hash(),
            offset in any::<u64>(),
            blob_back in blob_response(),
            secret in any::<[u8; 32]>(),
            name in ".{0,40}",
            pair_back in pair_response(),
        ) {
            round_trips(sync)?;
            round_trips(sync_back)?;
            round_trips(BlobRequest::Get { hash, offset })?;
            round_trips(blob_back)?;
            round_trips(PairRequest { vault: hash, secret, name })?;
            round_trips(pair_back)?;
        }

        #[test]
        fn garbage_is_an_error_never_a_panic(junk in proptest::collection::vec(any::<u8>(), 0..2000)) {
            let _ = decode::<SyncRequest>(&junk);
            let _ = decode::<SyncResponse>(&junk);
            let _ = decode::<BlobResponse>(&junk);
            let _ = decode::<PairRequest>(&junk);
            let _ = decode::<PairResponse>(&junk);
        }
    }

    #[test]
    fn trailing_bytes_are_refused() {
        let mut frame = encode(&SyncResponse::Ok).unwrap();
        frame.push(0);
        assert!(decode::<SyncResponse>(&frame).is_err());
    }

    #[test]
    fn a_message_over_the_limit_is_not_encoded() {
        let big = BlobResponse::Chunk(vec![7; MAX_FRAME]);
        assert!(matches!(encode(&big), Err(Error::TooLarge(_))));
    }

    #[test]
    fn a_huge_length_in_a_seq_does_not_allocate_it() {
        // a varint saying four billion versions, then nothing
        let frame = [1u8, 0xff, 0xff, 0xff, 0xff, 0x0f];
        assert!(decode::<SyncResponse>(&frame).is_err());
    }

    #[tokio::test]
    async fn frames_round_trip_over_a_byte_stream() {
        let (mut a, mut b) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            write_frame(&mut a, b"one").await.unwrap();
            write_frame(&mut a, b"").await.unwrap();
            write_frame(&mut a, &[9; 1000]).await.unwrap();
        });
        assert_eq!(read_frame(&mut b).await.unwrap().unwrap(), b"one");
        assert_eq!(read_frame(&mut b).await.unwrap().unwrap(), b"");
        assert_eq!(read_frame(&mut b).await.unwrap().unwrap(), vec![9; 1000]);
        writer.await.unwrap();
        assert!(read_frame(&mut b).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_length_over_the_limit_is_refused_before_reading() {
        let header = ((MAX_FRAME + 1) as u32).to_be_bytes();
        let mut r = &header[..];
        assert!(matches!(read_frame(&mut r).await, Err(Error::TooLarge(_))));
    }

    #[tokio::test]
    async fn a_cut_frame_is_truncated() {
        let mut half_header = &[0u8, 0][..];
        assert!(matches!(
            read_frame(&mut half_header).await,
            Err(Error::Truncated)
        ));
        let mut short_body = &[0u8, 0, 0, 5, 1, 2][..];
        assert!(matches!(
            read_frame(&mut short_body).await,
            Err(Error::Truncated)
        ));
    }
}
