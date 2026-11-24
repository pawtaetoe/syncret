use async_trait::async_trait;
use serde::Serialize;
use serde::de::DeserializeOwned;
use syncret_core::NodeId;

use crate::{Error, wire};

// how a node reaches others, iroh in real runs and a fake network in tests
#[async_trait]
pub trait Transport: Send + Sync + 'static {
    fn id(&self) -> NodeId;

    // a new stream to peer for one protocol
    async fn open(&self, peer: NodeId, alpn: &'static [u8]) -> Result<Stream, Error>;

    // the next stream another node opened, none once the transport is closed
    async fn accept(&self) -> Option<Incoming>;

    // addresses where others can reach this node, for tickets
    fn addrs(&self) -> Vec<String> {
        Vec::new()
    }

    // addresses learned for peer, as from a ticket
    fn remember(&self, _peer: NodeId, _addrs: &[String]) {}
}

// a stream another node opened, with the protocol it asked for
pub struct Incoming {
    pub alpn: Vec<u8>,
    pub stream: Stream,
}

// the sending half of a stream of frames
#[async_trait]
pub trait SendFrames: Send {
    async fn send(&mut self, frame: Vec<u8>) -> Result<(), Error>;
    async fn finish(&mut self) -> Result<(), Error>;
}

// the receiving half, none when the other side finished
#[async_trait]
pub trait RecvFrames: Send {
    async fn recv(&mut self) -> Result<Option<Vec<u8>>, Error>;
}

// a two way stream of messages with an authenticated remote node
pub struct Stream {
    remote: NodeId,
    send: Box<dyn SendFrames>,
    recv: Box<dyn RecvFrames>,
}

impl Stream {
    pub fn new(remote: NodeId, send: Box<dyn SendFrames>, recv: Box<dyn RecvFrames>) -> Self {
        Self { remote, send, recv }
    }

    pub fn remote(&self) -> NodeId {
        self.remote
    }

    pub async fn send<T: Serialize>(&mut self, message: &T) -> Result<(), Error> {
        self.send.send(wire::encode(message)?).await
    }

    // the next message, closed when the other side finished
    pub async fn recv<T: DeserializeOwned>(&mut self) -> Result<T, Error> {
        match self.recv.recv().await? {
            Some(frame) => wire::decode(&frame),
            None => Err(Error::Closed),
        }
    }

    pub async fn finish(&mut self) -> Result<(), Error> {
        self.send.finish().await
    }
}
