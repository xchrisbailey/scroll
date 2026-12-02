use scroll_core::HarnessKind;

#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    #[error("harness {harness:?} is unavailable: {reason}")]
    Unavailable {
        harness: HarnessKind,
        reason: String,
    },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config error: {0}")]
    Config(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("unsupported operation: {0}")]
    Unsupported(String),
}

pub type HarnessResult<T> = Result<T, HarnessError>;
