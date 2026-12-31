//! Stateless control-plane IPC helpers (`status`, `reload`, `shutdown`) over `input.sock`.

use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use protocol::paths::input_socket_path;
use protocol::{read_ndjson, write_ndjson, DaemonStatus, InputRequest, InputResponse};

use crate::ClientError;

/// Default timeout for CLI control requests (`status`, `reload`, `shutdown`).
pub const DEFAULT_CONTROL_TIMEOUT: Duration = Duration::from_millis(500);

fn send_control_request(
    socket_dir: &Path,
    request: &InputRequest,
    timeout: Duration,
) -> Result<InputResponse, ClientError> {
    let path = input_socket_path(socket_dir);
    let mut stream = UnixStream::connect(&path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    write_ndjson(&mut stream, request)?;
    let mut reader = BufReader::new(stream);
    match read_ndjson::<_, InputResponse>(&mut reader)? {
        Some(resp) => Ok(resp),
        None => Err(ClientError::Disconnected),
    }
}

/// Queries live daemon status from `socket_dir/input.sock`.
pub fn query_status(socket_dir: &Path) -> Result<DaemonStatus, ClientError> {
    query_status_with_timeout(socket_dir, DEFAULT_CONTROL_TIMEOUT)
}

pub fn query_status_with_timeout(
    socket_dir: &Path,
    timeout: Duration,
) -> Result<DaemonStatus, ClientError> {
    match send_control_request(socket_dir, &InputRequest::Status, timeout)? {
        InputResponse::Status(status) => Ok(status),
        InputResponse::Error { message } => Err(ClientError::UnexpectedResponse(message)),
        other => Err(ClientError::UnexpectedResponse(format!("{other:?}"))),
    }
}

/// Requests the running daemon to hot-reload its `config.toml` and returns updated status.
pub fn reload_config(socket_dir: &Path) -> Result<DaemonStatus, ClientError> {
    match send_control_request(
        socket_dir,
        &InputRequest::ReloadConfig,
        DEFAULT_CONTROL_TIMEOUT,
    )? {
        InputResponse::Status(status) => Ok(status),
        InputResponse::Error { message } => Err(ClientError::UnexpectedResponse(message)),
        other => Err(ClientError::UnexpectedResponse(format!("{other:?}"))),
    }
}

/// Requests the running daemon to perform a graceful shutdown.
pub fn request_shutdown(socket_dir: &Path) -> Result<(), ClientError> {
    match send_control_request(socket_dir, &InputRequest::Shutdown, DEFAULT_CONTROL_TIMEOUT)? {
        InputResponse::Ok => Ok(()),
        InputResponse::Error { message } => Err(ClientError::UnexpectedResponse(message)),
        other => Err(ClientError::UnexpectedResponse(format!("{other:?}"))),
    }
}
