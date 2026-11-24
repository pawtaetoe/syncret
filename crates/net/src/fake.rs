use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use syncret_core::NodeId;
use tokio::sync::{mpsc, watch};

use crate::Error;
use crate::transport::{Incoming, RecvFrames, SendFrames, Stream, Transport};

// an in memory network whose links can be slowed, stalled, cut and partitioned
#[derive(Clone, Default)]
pub struct FakeNet {
    state: Arc<Mutex<NetState>>,
}

#[derive(Default)]
struct NetState {
    nodes: HashMap<NodeId, mpsc::UnboundedSender<Incoming>>,
    links: HashMap<(NodeId, NodeId), Arc<Link>>,
    groups: Option<Vec<Vec<NodeId>>>,
}

// faults on the link between two nodes
struct Link {
    latency: Mutex<Duration>,
    stalled: Mutex<bool>,
    down: Mutex<bool>,
    // frames left before the link drops its streams once, none for no limit
    budget: Mutex<Option<usize>>,
    // frames sent across the link so far
    sent: Mutex<usize>,
    // bumped on a cut so streams opened before it fail
    epoch: watch::Sender<u64>,
}

impl Link {
    fn new() -> Self {
        Self {
            latency: Mutex::new(Duration::ZERO),
            stalled: Mutex::new(false),
            down: Mutex::new(false),
            budget: Mutex::new(None),
            sent: Mutex::new(0),
            epoch: watch::Sender::new(0),
        }
    }

    fn break_streams(&self) {
        self.epoch.send_modify(|e| *e += 1);
    }
}

impl NetState {
    fn link(&mut self, a: NodeId, b: NodeId) -> Arc<Link> {
        let key = if a < b { (a, b) } else { (b, a) };
        self.links
            .entry(key)
            .or_insert_with(|| Arc::new(Link::new()))
            .clone()
    }

    fn same_side(&self, a: NodeId, b: NodeId) -> bool {
        match &self.groups {
            None => true,
            Some(groups) => groups.iter().any(|g| g.contains(&a) && g.contains(&b)),
        }
    }
}

impl FakeNet {
    pub fn new() -> Self {
        Self::default()
    }

    // a transport for node id, replacing any earlier one so a restart can rejoin
    pub fn join(&self, id: NodeId) -> FakeTransport {
        let (tx, rx) = mpsc::unbounded_channel();
        self.state.lock().unwrap().nodes.insert(id, tx);
        FakeTransport {
            net: self.clone(),
            id,
            incoming: tokio::sync::Mutex::new(rx),
        }
    }

    // takes a node off the network, its open streams fail
    pub fn leave(&self, id: NodeId) {
        let mut state = self.state.lock().unwrap();
        state.nodes.remove(&id);
        for ((a, b), link) in &state.links {
            if *a == id || *b == id {
                link.break_streams();
            }
        }
    }

    pub fn set_latency(&self, a: NodeId, b: NodeId, latency: Duration) {
        *self
            .state
            .lock()
            .unwrap()
            .link(a, b)
            .latency
            .lock()
            .unwrap() = latency;
    }

    // frames across a stalled link vanish while streams stay open
    pub fn set_stalled(&self, a: NodeId, b: NodeId, stalled: bool) {
        *self
            .state
            .lock()
            .unwrap()
            .link(a, b)
            .stalled
            .lock()
            .unwrap() = stalled;
    }

    // fails open streams on the link and refuses new ones until healed
    pub fn cut(&self, a: NodeId, b: NodeId) {
        let link = self.state.lock().unwrap().link(a, b);
        *link.down.lock().unwrap() = true;
        link.break_streams();
    }

    // drops streams on the link once after frames more frames, new streams still open
    pub fn drop_after(&self, a: NodeId, b: NodeId, frames: usize) {
        *self.state.lock().unwrap().link(a, b).budget.lock().unwrap() = Some(frames);
    }

    // frames sent across the link so far
    pub fn frames(&self, a: NodeId, b: NodeId) -> usize {
        *self.state.lock().unwrap().link(a, b).sent.lock().unwrap()
    }

    pub fn heal(&self, a: NodeId, b: NodeId) {
        *self.state.lock().unwrap().link(a, b).down.lock().unwrap() = false;
    }

    // only nodes in the same group can talk, streams across groups fail
    pub fn partition(&self, groups: Vec<Vec<NodeId>>) {
        let mut state = self.state.lock().unwrap();
        state.groups = Some(groups);
        let crossing: Vec<_> = state
            .links
            .iter()
            .filter(|((a, b), _)| !state.same_side(*a, *b))
            .map(|(_, link)| link.clone())
            .collect();
        for link in crossing {
            link.break_streams();
        }
    }

    pub fn heal_partition(&self) {
        self.state.lock().unwrap().groups = None;
    }
}

// one node's view of the fake network
pub struct FakeTransport {
    net: FakeNet,
    id: NodeId,
    incoming: tokio::sync::Mutex<mpsc::UnboundedReceiver<Incoming>>,
}

#[async_trait]
impl Transport for FakeTransport {
    fn id(&self) -> NodeId {
        self.id
    }

    async fn open(&self, peer: NodeId, alpn: &'static [u8]) -> Result<Stream, Error> {
        let mut state = self.net.state.lock().unwrap();
        let link = state.link(self.id, peer);
        if *link.down.lock().unwrap() || !state.same_side(self.id, peer) {
            return Err(Error::Unreachable);
        }
        let to_peer = state.nodes.get(&peer).ok_or(Error::Unreachable)?;
        let (ours, theirs) = pair(&link, self.id, peer);
        to_peer
            .send(Incoming {
                alpn: alpn.to_vec(),
                stream: theirs,
            })
            .map_err(|_| Error::Unreachable)?;
        Ok(ours)
    }

    async fn accept(&self) -> Option<Incoming> {
        self.incoming.lock().await.recv().await
    }
}

// both ends of a new stream between a and b over link
fn pair(link: &Arc<Link>, a: NodeId, b: NodeId) -> (Stream, Stream) {
    let epoch = *link.epoch.borrow();
    let (a_tx, b_rx) = mpsc::unbounded_channel();
    let (b_tx, a_rx) = mpsc::unbounded_channel();
    let half = |tx, rx| {
        (
            Box::new(FakeSend {
                link: link.clone(),
                epoch,
                tx: Some(tx),
            }) as Box<dyn SendFrames>,
            Box::new(FakeRecv {
                epoch,
                cuts: link.epoch.subscribe(),
                rx,
            }) as Box<dyn RecvFrames>,
        )
    };
    let (a_send, a_recv) = half(a_tx, a_rx);
    let (b_send, b_recv) = half(b_tx, b_rx);
    (
        Stream::new(b, a_send, a_recv),
        Stream::new(a, b_send, b_recv),
    )
}

struct FakeSend {
    link: Arc<Link>,
    epoch: u64,
    tx: Option<mpsc::UnboundedSender<Vec<u8>>>,
}

impl FakeSend {
    fn cut(&self) -> bool {
        *self.link.epoch.borrow() != self.epoch
    }
}

#[async_trait]
impl SendFrames for FakeSend {
    async fn send(&mut self, frame: Vec<u8>) -> Result<(), Error> {
        let latency = *self.link.latency.lock().unwrap();
        if !latency.is_zero() {
            tokio::time::sleep(latency).await;
        }
        if self.cut() {
            return Err(Error::Closed);
        }
        {
            let mut budget = self.link.budget.lock().unwrap();
            if let Some(left) = budget.as_mut() {
                if *left == 0 {
                    *budget = None;
                    drop(budget);
                    self.link.break_streams();
                    return Err(Error::Closed);
                }
                *left -= 1;
            }
        }
        if *self.link.stalled.lock().unwrap() {
            return Ok(());
        }
        *self.link.sent.lock().unwrap() += 1;
        let tx = self.tx.as_ref().ok_or(Error::Closed)?;
        // the receiver may have gone, like a reset stream
        tx.send(frame).map_err(|_| Error::Closed)
    }

    async fn finish(&mut self) -> Result<(), Error> {
        if self.cut() {
            return Err(Error::Closed);
        }
        if !*self.link.stalled.lock().unwrap() {
            self.tx = None;
        }
        Ok(())
    }
}

struct FakeRecv {
    epoch: u64,
    cuts: watch::Receiver<u64>,
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
}

#[async_trait]
impl RecvFrames for FakeRecv {
    async fn recv(&mut self) -> Result<Option<Vec<u8>>, Error> {
        loop {
            // frames that arrived before a cut can still be read
            if let Ok(frame) = self.rx.try_recv() {
                return Ok(Some(frame));
            }
            if *self.cuts.borrow_and_update() != self.epoch {
                return Err(Error::Closed);
            }
            tokio::select! {
                frame = self.rx.recv() => return Ok(frame),
                changed = self.cuts.changed() => {
                    if changed.is_err() {
                        return Err(Error::Closed);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::{Instant, timeout};

    use super::*;

    const ALPN: &[u8] = b"test/1";

    fn node(seed: u8) -> NodeId {
        NodeId([seed; 32])
    }

    async fn ping(from: &FakeTransport, to: &FakeTransport) -> Result<(), Error> {
        let mut out = from.open(to.id(), ALPN).await?;
        out.send(&1u32).await?;
        let mut incoming = to.accept().await.unwrap();
        assert_eq!(incoming.alpn, ALPN);
        assert_eq!(incoming.stream.recv::<u32>().await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn two_nodes_exchange_messages_and_see_each_other() {
        let net = FakeNet::new();
        let a = net.join(node(1));
        let b = net.join(node(2));
        let mut out = a.open(b.id(), ALPN).await.unwrap();
        assert_eq!(out.remote(), b.id());
        out.send(&"hi".to_string()).await.unwrap();
        out.finish().await.unwrap();
        let mut back = b.accept().await.unwrap().stream;
        assert_eq!(back.remote(), a.id());
        assert_eq!(back.recv::<String>().await.unwrap(), "hi");
        assert!(matches!(back.recv::<String>().await, Err(Error::Closed)));
        back.send(&7u8).await.unwrap();
        assert_eq!(out.recv::<u8>().await.unwrap(), 7);
    }

    #[tokio::test]
    async fn an_unknown_node_is_unreachable() {
        let net = FakeNet::new();
        let a = net.join(node(1));
        assert!(matches!(
            a.open(node(9), ALPN).await,
            Err(Error::Unreachable)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn delayed_frames_arrive_late() {
        let net = FakeNet::new();
        let a = net.join(node(1));
        let b = net.join(node(2));
        net.set_latency(a.id(), b.id(), Duration::from_millis(300));
        let start = Instant::now();
        ping(&a, &b).await.unwrap();
        assert!(start.elapsed() >= Duration::from_millis(300));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_link_keeps_streams_open_but_delivers_nothing() {
        let net = FakeNet::new();
        let a = net.join(node(1));
        let b = net.join(node(2));
        net.set_stalled(a.id(), b.id(), true);
        let mut out = a.open(b.id(), ALPN).await.unwrap();
        out.send(&1u32).await.unwrap();
        let mut incoming = b.accept().await.unwrap().stream;
        assert!(
            timeout(Duration::from_secs(5), incoming.recv::<u32>())
                .await
                .is_err()
        );
        net.set_stalled(a.id(), b.id(), false);
        ping(&a, &b).await.unwrap();
    }

    #[tokio::test]
    async fn a_cut_fails_open_streams_and_new_ones_until_healed() {
        let net = FakeNet::new();
        let a = net.join(node(1));
        let b = net.join(node(2));
        let mut out = a.open(b.id(), ALPN).await.unwrap();
        let mut incoming = b.accept().await.unwrap().stream;
        net.cut(a.id(), b.id());
        assert!(matches!(incoming.recv::<u32>().await, Err(Error::Closed)));
        assert!(out.send(&1u32).await.is_err());
        assert!(matches!(out.recv::<u32>().await, Err(Error::Closed)));
        assert!(matches!(
            a.open(b.id(), ALPN).await,
            Err(Error::Unreachable)
        ));
        net.heal(a.id(), b.id());
        ping(&a, &b).await.unwrap();
        // streams from before the cut stay dead after the heal
        assert!(out.send(&1u32).await.is_err());
    }

    #[tokio::test]
    async fn a_frame_budget_drops_streams_once_then_new_ones_work() {
        let net = FakeNet::new();
        let a = net.join(node(1));
        let b = net.join(node(2));
        net.drop_after(a.id(), b.id(), 2);
        let mut out = a.open(b.id(), ALPN).await.unwrap();
        let _old = b.accept().await.unwrap();
        out.send(&1u32).await.unwrap();
        out.send(&2u32).await.unwrap();
        assert!(out.send(&3u32).await.is_err());
        assert_eq!(net.frames(a.id(), b.id()), 2);
        ping(&a, &b).await.unwrap();
    }

    #[tokio::test]
    async fn a_partition_blocks_only_across_it_and_heals() {
        let net = FakeNet::new();
        let a = net.join(node(1));
        let b = net.join(node(2));
        let c = net.join(node(3));
        let mut across = a.open(c.id(), ALPN).await.unwrap();
        let _ = c.accept().await.unwrap();
        net.partition(vec![vec![a.id(), b.id()], vec![c.id()]]);
        ping(&a, &b).await.unwrap();
        assert!(matches!(
            a.open(c.id(), ALPN).await,
            Err(Error::Unreachable)
        ));
        assert!(matches!(across.recv::<u32>().await, Err(Error::Closed)));
        net.heal_partition();
        ping(&a, &c).await.unwrap();
    }

    #[tokio::test]
    async fn a_node_that_leaves_fails_its_streams_and_can_rejoin() {
        let net = FakeNet::new();
        let a = net.join(node(1));
        let b = net.join(node(2));
        let mut out = a.open(b.id(), ALPN).await.unwrap();
        net.leave(b.id());
        assert!(matches!(out.recv::<u32>().await, Err(Error::Closed)));
        assert!(matches!(
            a.open(b.id(), ALPN).await,
            Err(Error::Unreachable)
        ));
        let b = net.join(node(2));
        ping(&a, &b).await.unwrap();
    }
}
