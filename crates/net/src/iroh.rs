use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use iroh::endpoint::{Connection, RecvStream, RelayMode, SendStream, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey, TransportAddr};
use iroh_mdns_address_lookup::MdnsAddressLookup;
use syncret_core::NodeId;
use syncret_engine::Node;
use tokio::sync::mpsc;

use crate::Error;
use crate::transport::{Incoming, RecvFrames, SendFrames, Stream, Transport};
use crate::wire::{self, BLOB_ALPN, PAIR_ALPN, SYNC_ALPN};

// longest wait for a stream on a connection already open
const STREAM_OPEN: std::time::Duration = std::time::Duration::from_secs(2);

// how the node reaches others over iroh
#[derive(Clone, Debug)]
pub struct Options {
    // relays and address lookup run by n0, for peers outside the lan
    pub relays: bool,
    // a fixed udp port, so remembered addresses survive a restart
    pub port: Option<u16>,
    // finding peers on the lan by multicast dns
    pub mdns: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            relays: true,
            port: None,
            mdns: true,
        }
    }
}

// the transport over iroh, with lan discovery and remembered peer addresses
pub struct IrohTransport {
    endpoint: Endpoint,
    node: Arc<Node>,
    incoming: tokio::sync::Mutex<mpsc::UnboundedReceiver<Incoming>>,
    conns: Mutex<HashMap<(NodeId, &'static [u8]), Connection>>,
    hints: Mutex<HashMap<NodeId, BTreeSet<TransportAddr>>>,
    streams: mpsc::UnboundedSender<Incoming>,
}

fn endpoint_id(node: &NodeId) -> Result<EndpointId, Error> {
    EndpointId::from_bytes(&node.0).map_err(|_| Error::Unreachable)
}

fn node_id(id: &EndpointId) -> NodeId {
    NodeId(*id.as_bytes())
}

// an address as ticket text, ip:port or relay:url
fn addr_text(addr: &TransportAddr) -> Option<String> {
    match addr {
        TransportAddr::Ip(ip) => Some(ip.to_string()),
        TransportAddr::Relay(url) => Some(format!("relay:{url}")),
        _ => None,
    }
}

fn parse_addr(text: &str) -> Option<TransportAddr> {
    match text.strip_prefix("relay:") {
        Some(url) => RelayUrl::from_str(url).ok().map(TransportAddr::Relay),
        None => SocketAddr::from_str(text).ok().map(TransportAddr::Ip),
    }
}

fn setting(peer: &NodeId) -> String {
    let hex: String = peer.0.iter().map(|b| format!("{b:02x}")).collect();
    format!("addrs:{hex}")
}

impl IrohTransport {
    // binds an endpoint with the key of the node and starts accepting
    pub async fn bind(node: Arc<Node>, options: &Options) -> Result<Arc<Self>, Error> {
        let builder = if options.relays {
            Endpoint::builder(presets::N0)
        } else {
            Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
        };
        let mut builder = builder
            .secret_key(SecretKey::from_bytes(&node.key().to_bytes()))
            .alpns(vec![
                SYNC_ALPN.to_vec(),
                BLOB_ALPN.to_vec(),
                PAIR_ALPN.to_vec(),
            ]);
        if options.mdns {
            builder = builder.address_lookup(MdnsAddressLookup::builder());
        }
        if let Some(port) = options.port {
            builder = builder
                .bind_addr(SocketAddr::from(([0, 0, 0, 0], port)))
                .map_err(|e| Error::Refused(format!("bad port: {e}")))?;
        }
        let endpoint = builder
            .bind()
            .await
            .map_err(|e| Error::Refused(format!("cannot start networking: {e}")))?;
        let (tx, rx) = mpsc::unbounded_channel();
        let transport = Arc::new(Self {
            endpoint,
            node,
            incoming: tokio::sync::Mutex::new(rx),
            conns: Mutex::new(HashMap::new()),
            hints: Mutex::new(HashMap::new()),
            streams: tx,
        });
        tokio::spawn(accept_loop(transport.clone()));
        Ok(transport)
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub async fn close(&self) {
        self.endpoint.close().await;
    }

    // keeps the addresses a peer is reachable at, for the next start
    async fn save_addrs(&self, peer: NodeId) {
        let Ok(id) = endpoint_id(&peer) else { return };
        let Some(info) = self.endpoint.remote_info(id).await else {
            return;
        };
        let addrs: Vec<String> = info.addrs().filter_map(|a| addr_text(a.addr())).collect();
        if addrs.is_empty() {
            return;
        }
        if let Ok(bytes) = postcard::to_stdvec(&addrs) {
            let _ = self.node.meta().set_setting(&setting(&peer), &bytes);
        }
    }

    // hints from tickets and from the store
    fn addr_for(&self, peer: NodeId) -> Result<EndpointAddr, Error> {
        let mut addrs = self
            .hints
            .lock()
            .expect("hints lock")
            .get(&peer)
            .cloned()
            .unwrap_or_default();
        if let Ok(Some(bytes)) = self.node.meta().setting(&setting(&peer))
            && let Ok(saved) = postcard::from_bytes::<Vec<String>>(&bytes)
        {
            addrs.extend(saved.iter().filter_map(|t| parse_addr(t)));
        }
        Ok(EndpointAddr::from_parts(endpoint_id(&peer)?, addrs))
    }

    // drops a cached connection unless a newer one replaced it
    fn forget(&self, peer: NodeId, alpn: &'static [u8], dead: &Connection) {
        let mut conns = self.conns.lock().expect("conns lock");
        if conns
            .get(&(peer, alpn))
            .is_some_and(|c| c.stable_id() == dead.stable_id())
        {
            conns.remove(&(peer, alpn));
        }
    }

    // the newest connection with a peer serves both directions
    fn keep(&self, peer: NodeId, alpn: &[u8], conn: &Connection) {
        let Some(alpn) = [SYNC_ALPN, BLOB_ALPN, PAIR_ALPN]
            .into_iter()
            .find(|a| *a == alpn)
        else {
            return;
        };
        self.conns
            .lock()
            .expect("conns lock")
            .insert((peer, alpn), conn.clone());
    }

    async fn connection(&self, peer: NodeId, alpn: &'static [u8]) -> Result<Connection, Error> {
        if let Some(conn) = self.conns.lock().expect("conns lock").get(&(peer, alpn))
            && conn.close_reason().is_none()
        {
            return Ok(conn.clone());
        }
        let conn = self
            .endpoint
            .connect(self.addr_for(peer)?, alpn)
            .await
            .map_err(|_| Error::Unreachable)?;
        self.conns
            .lock()
            .expect("conns lock")
            .insert((peer, alpn), conn.clone());
        let streams = self.streams.clone();
        tokio::spawn({
            let conn = conn.clone();
            async move { listen(&streams, conn).await }
        });
        self.save_addrs(peer).await;
        Ok(conn)
    }
}

// takes every incoming connection and listens on it
async fn accept_loop(transport: Arc<IrohTransport>) {
    while let Some(incoming) = transport.endpoint.accept().await {
        let transport = transport.clone();
        tokio::spawn(async move {
            let Ok(conn) = incoming.await else { return };
            let remote = node_id(&conn.remote_id());
            transport.keep(remote, conn.alpn(), &conn);
            transport.save_addrs(remote).await;
            listen(&transport.streams, conn).await;
        });
    }
}

// hands each stream the remote opens on conn to accept, whichever side dialled
async fn listen(streams: &mpsc::UnboundedSender<Incoming>, conn: Connection) {
    let remote = node_id(&conn.remote_id());
    let alpn = conn.alpn().to_vec();
    while let Ok((send, recv)) = conn.accept_bi().await {
        let stream = Stream::new(remote, Box::new(IrohSend(send)), Box::new(IrohRecv(recv)));
        let incoming = Incoming {
            alpn: alpn.clone(),
            stream,
        };
        if streams.send(incoming).is_err() {
            return;
        }
    }
}

#[async_trait]
impl Transport for IrohTransport {
    fn id(&self) -> NodeId {
        node_id(&self.endpoint.id())
    }

    async fn open(&self, peer: NodeId, alpn: &'static [u8]) -> Result<Stream, Error> {
        let conn = self.connection(peer, alpn).await?;
        // a stream opens at once on a live connection, so a slow one means it died
        let opened = tokio::time::timeout(STREAM_OPEN, conn.open_bi()).await;
        let (send, recv) = match opened {
            Ok(Ok(pair)) => pair,
            _ => {
                self.forget(peer, alpn, &conn);
                let conn = self.connection(peer, alpn).await?;
                tokio::time::timeout(STREAM_OPEN, conn.open_bi())
                    .await
                    .map_err(|_| Error::Unreachable)?
                    .map_err(|_| Error::Unreachable)?
            }
        };
        Ok(Stream::new(
            peer,
            Box::new(IrohSend(send)),
            Box::new(IrohRecv(recv)),
        ))
    }

    async fn accept(&self) -> Option<Incoming> {
        self.incoming.lock().await.recv().await
    }

    fn addrs(&self) -> Vec<String> {
        self.endpoint
            .addr()
            .addrs
            .iter()
            .filter_map(addr_text)
            .collect()
    }

    fn remember(&self, peer: NodeId, addrs: &[String]) {
        self.hints
            .lock()
            .expect("hints lock")
            .entry(peer)
            .or_default()
            .extend(addrs.iter().filter_map(|t| parse_addr(t)));
    }
}

struct IrohSend(SendStream);

#[async_trait]
impl SendFrames for IrohSend {
    async fn send(&mut self, frame: Vec<u8>) -> Result<(), Error> {
        wire::write_frame(&mut self.0, &frame)
            .await
            .map_err(|e| match e {
                Error::Io(_) => Error::Closed,
                other => other,
            })
    }

    async fn finish(&mut self) -> Result<(), Error> {
        self.0.finish().map_err(|_| Error::Closed)
    }
}

struct IrohRecv(RecvStream);

#[async_trait]
impl RecvFrames for IrohRecv {
    async fn recv(&mut self) -> Result<Option<Vec<u8>>, Error> {
        wire::read_frame(&mut self.0).await.map_err(|e| match e {
            Error::Io(_) => Error::Closed,
            other => other,
        })
    }
}
