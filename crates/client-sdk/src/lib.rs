//! Pure-`std` thin-client SDK for `xuche` frontends and output receivers.

pub mod control;
pub mod input;
pub mod multi;
pub mod output;

pub use control::{
    query_status, query_status_with_timeout, reload_config, request_shutdown,
    DEFAULT_CONTROL_TIMEOUT,
};
pub use input::{InputClient, DEFAULT_IO_TIMEOUT};
pub use multi::MultiContextClient;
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
