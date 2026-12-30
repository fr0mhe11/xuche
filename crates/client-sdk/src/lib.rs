//! Pure-`std` thin-client SDK for `my-ime` frontends and output receivers.

pub mod input;
pub mod output;

pub use input::{InputClient, DEFAULT_IO_TIMEOUT};
pub use output::OutputSubscriber;

use protocol::ProtocolError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol framing error: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("daemon disconnected")]
    Disconnected,
    #[error("unexpected daemon response: {0}")]
    UnexpectedResponse(String),
}
