// everything that can go wrong talking to another node
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("bad message: {0}")]
    Decode(#[from] postcard::Error),
    #[error("frame of {0} bytes is over the limit")]
    TooLarge(usize),
    #[error("the stream ended inside a frame")]
    Truncated,
    #[error("the stream closed")]
    Closed,
    #[error("no answer in time")]
    Timeout,
    #[error("cannot reach the node")]
    Unreachable,
    #[error("refused: {0}")]
    Refused(String),
    #[error(transparent)]
    Core(#[from] syncret_core::Error),
    #[error(transparent)]
    Store(#[from] syncret_store::Error),
}
