// the vault, pairing and the sync and blob protocols
pub mod blob;
mod error;
pub mod fake;
mod host;
pub mod iroh;
pub mod pair;
pub mod peers;
pub mod run;
pub mod sync;
pub mod ticket;
mod transport;
pub mod vault;
pub mod wire;

pub use error::Error;
pub use host::Host;
pub use peers::{Config, PeerStatus};
pub use ticket::Ticket;
pub use transport::{Incoming, RecvFrames, SendFrames, Stream, Transport};

// wall clock milliseconds, for ticket expiry only
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
