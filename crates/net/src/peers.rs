use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use syncret_core::NodeId;
use tokio::sync::broadcast::error::RecvError;

use crate::host::Host;
use crate::{now_ms, sync};

// how a node talks to its peers
#[derive(Clone, Debug)]
pub struct Config {
    // longest wait for any one request
    pub timeout: Duration,
    // first and longest wait before retrying a peer that failed
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    // a full sync with each peer at least this often
    pub resync: Duration,
    // how often an idle peer is checked, so a dropped link is noticed
    pub keepalive: Duration,
    // how often the member list is checked for new peers
    pub members_poll: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            backoff_min: Duration::from_millis(500),
            backoff_max: Duration::from_secs(60),
            resync: Duration::from_secs(300),
            keepalive: Duration::from_secs(30),
            members_poll: Duration::from_secs(2),
        }
    }
}

// what this node knows about one peer, for status and tests
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PeerStatus {
    pub connected: bool,
    pub failures: u32,
    pub backoff: Duration,
    pub last_sync_ms: Option<u64>,
    pub last_error: Option<String>,
}

// keeps one loop per member until the host's transport closes
pub async fn run(host: Arc<Host>) {
    let mut running: HashSet<NodeId> = HashSet::new();
    loop {
        let members: Vec<NodeId> = host
            .vault()
            .members()
            .active()
            .map(|m| m.node)
            .filter(|n| *n != host.node().id())
            .collect();
        for peer in members {
            if running.insert(peer) {
                tokio::spawn(peer_loop(host.clone(), peer));
            }
        }
        tokio::time::sleep(host.config().members_poll).await;
    }
}

// syncs with peer, then pushes local changes to it, retrying with backoff on failure
async fn peer_loop(host: Arc<Host>, peer: NodeId) {
    let mut changes = host.changes();
    let wake = host.wake_for(peer);
    let config = host.config().clone();
    let mut backoff = config.backoff_min;
    while host.is_member(&peer) {
        match host.sync_with(peer).await {
            Ok(()) => {
                if !host.status().get(&peer).is_some_and(|s| s.connected) {
                    tracing::info!(peer = ?peer, "synced with peer");
                }
                backoff = config.backoff_min;
                host.set_status(peer, |s| {
                    s.connected = true;
                    s.failures = 0;
                    s.backoff = Duration::ZERO;
                    s.last_sync_ms = Some(now_ms());
                    s.last_error = None;
                });
                // connected, push each local change until the next full sync
                let resync = tokio::time::sleep(config.resync);
                tokio::pin!(resync);
                let mut keepalive = tokio::time::interval(config.keepalive);
                keepalive.tick().await;
                loop {
                    tokio::select! {
                        _ = keepalive.tick() => {
                            if let Err(e) = sync::ping(&host, peer).await {
                                host.set_status(peer, |s| {
                                    s.connected = false;
                                    s.last_error = Some(e.to_string());
                                });
                                break;
                            }
                        }
                        change = changes.recv() => match change {
                            Ok(heads) => {
                                if let Err(e) = sync::announce(&host, peer, heads).await {
                                    host.set_status(peer, |s| {
                                        s.connected = false;
                                        s.last_error = Some(e.to_string());
                                    });
                                    break;
                                }
                            }
                            Err(RecvError::Lagged(_)) => break,
                            Err(RecvError::Closed) => return,
                        },
                        _ = &mut resync => break,
                    }
                }
            }
            Err(e) => {
                tracing::debug!(peer = ?peer, error = %e, "peer not reachable");
                host.set_status(peer, |s| {
                    s.connected = false;
                    s.failures += 1;
                    s.backoff = backoff;
                    s.last_error = Some(e.to_string());
                });
                // the peer reaching us ends the wait early
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = wake.notified() => {}
                }
                backoff = (backoff * 2).min(config.backoff_max);
            }
        }
    }
}
