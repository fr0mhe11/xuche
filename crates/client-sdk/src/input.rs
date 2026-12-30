//! Synchronous `InputClient` with 50ms timeout Fail-Open and lazy auto-reconnect.

use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use protocol::paths::{default_socket_dir, input_socket_path};
use protocol::{
    read_ndjson, write_ndjson, ContextId, InputRequest, InputResponse, KeyResponse, Modifiers,
    ProtocolKind,
};

use crate::ClientError;

/// Default read/write timeout enforced for Fail-Open behavior (`ARCHITECTURE.md` §4).
pub const DEFAULT_IO_TIMEOUT: Duration = Duration::from_millis(50);

struct Connection {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    context_id: ContextId,
}

impl Connection {
    fn roundtrip(&mut self, request: &InputRequest) -> Result<InputResponse, ClientError> {
        write_ndjson(&mut self.writer, request)?;
        match read_ndjson::<_, InputResponse>(&mut self.reader)? {
            Some(resp) => Ok(resp),
            None => Err(ClientError::Disconnected),
        }
    }
}

/// Thin-client IPC handle for frontends (`wayland`, `gtk`, `qt`, `xim`, tests).
///
/// Built purely on `std::os::unix::net::UnixStream` (no async runtime) so it can
/// be embedded in C-ABI toolkit modules without pulling in a runtime.
pub struct InputClient {
    socket_dir: PathBuf,
    protocol: ProtocolKind,
    timeout: Duration,
    focused: bool,
    conn: Option<Connection>,
}

impl InputClient {
    pub fn new(protocol: ProtocolKind) -> Self {
        Self::with_socket_dir(default_socket_dir(), protocol)
    }

    pub fn with_socket_dir(socket_dir: impl Into<PathBuf>, protocol: ProtocolKind) -> Self {
        Self {
            socket_dir: socket_dir.into(),
            protocol,
            timeout: DEFAULT_IO_TIMEOUT,
            focused: false,
            conn: None,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn is_connected(&self) -> bool {
        self.conn.is_some()
    }

    pub fn context_id(&self) -> Option<ContextId> {
        self.conn.as_ref().map(|c| c.context_id)
    }

    /// Explicitly establishes a connection and creates a context.
    pub fn connect(&mut self) -> Result<ContextId, ClientError> {
        let conn = self.ensure_connected()?;
        Ok(conn.context_id)
    }

    pub fn focus_in(&mut self) -> bool {
        self.focused = true;
        matches!(
            self.request_with_reconnect(|id| InputRequest::FocusIn { id }),
            Ok(InputResponse::Ok)
        )
    }

    pub fn focus_out(&mut self) -> KeyResponse {
        self.focused = false;
        if self.conn.is_none() {
            return KeyResponse::bypass();
        }
        match self.request_once(|id| InputRequest::FocusOut { id }) {
            Ok(InputResponse::Key(resp)) => resp,
            _ => KeyResponse::bypass(),
        }
    }

    pub fn reset(&mut self) -> KeyResponse {
        if self.conn.is_none() {
            return KeyResponse::bypass();
        }
        match self.request_once(|id| InputRequest::Reset { id }) {
            Ok(InputResponse::Key(resp)) => resp,
            _ => KeyResponse::bypass(),
        }
    }

    pub fn set_cursor_rect(&mut self, x: i32, y: i32, w: i32, h: i32) -> bool {
        matches!(
            self.request_with_reconnect(|id| InputRequest::SetCursorRect { id, x, y, w, h }),
            Ok(InputResponse::Ok)
        )
    }

    /// Sends a key event to the daemon.
    ///
    /// **Fail-Open:** Never panics. If the daemon is unreachable, disconnects,
    /// or exceeds the 50ms timeout, drops the broken socket and returns
    /// `KeyResponse::bypass()` immediately so typing never locks up.
    pub fn key_event(
        &mut self,
        keycode: u32,
        keysym: u32,
        modifiers: Modifiers,
        pressed: bool,
    ) -> KeyResponse {
        match self.request_with_reconnect(|id| InputRequest::KeyEvent {
            id,
            keycode,
            keysym,
            modifiers,
            pressed,
        }) {
            Ok(InputResponse::Key(resp)) => resp,
            _ => KeyResponse::bypass(),
        }
    }

    fn establish_connection(&self) -> Result<Connection, ClientError> {
        let path = input_socket_path(&self.socket_dir);
        let writer = UnixStream::connect(&path)?;
        writer.set_read_timeout(Some(self.timeout))?;
        writer.set_write_timeout(Some(self.timeout))?;
        let reader_stream = writer.try_clone()?;

        let mut conn = Connection {
            reader: BufReader::new(reader_stream),
            writer,
            context_id: 0,
        };

        match conn.roundtrip(&InputRequest::CreateContext {
            protocol: self.protocol,
        })? {
            InputResponse::ContextCreated { id } => {
                conn.context_id = id;
            }
            other => {
                return Err(ClientError::UnexpectedResponse(format!("{other:?}")));
            }
        }

        if self.focused {
            let _ = conn.roundtrip(&InputRequest::FocusIn {
                id: conn.context_id,
            })?;
        }

        Ok(conn)
    }

    fn ensure_connected(&mut self) -> Result<&mut Connection, ClientError> {
        if self.conn.is_none() {
            let conn = self.establish_connection()?;
            self.conn = Some(conn);
        }
        self.conn.as_mut().ok_or(ClientError::Disconnected)
    }

    fn request_once<F>(&mut self, build_req: F) -> Result<InputResponse, ClientError>
    where
        F: Fn(ContextId) -> InputRequest,
    {
        let conn = self.conn.as_mut().ok_or(ClientError::Disconnected)?;
        let req = build_req(conn.context_id);
        match conn.roundtrip(&req) {
            Ok(resp) => Ok(resp),
            Err(err) => {
                self.conn = None;
                Err(err)
            }
        }
    }

    fn request_with_reconnect<F>(&mut self, build_req: F) -> Result<InputResponse, ClientError>
    where
        F: Fn(ContextId) -> InputRequest,
    {
        let had_existing_conn = self.conn.is_some();

        let first_attempt = {
            let conn = self.ensure_connected()?;
            let req = build_req(conn.context_id);
            conn.roundtrip(&req)
        };

        match first_attempt {
            Ok(InputResponse::Error { .. }) => {
                // Context may be invalid after a daemon restart; drop and try once to recover.
                self.conn = None;
                if had_existing_conn {
                    let conn = self.ensure_connected()?;
                    let req = build_req(conn.context_id);
                    return conn.roundtrip(&req);
                }
                Err(ClientError::Disconnected)
            }
            Ok(resp) => Ok(resp),
            Err(err) => {
                self.conn = None;
                // If an existing connection broke (e.g. daemon restarted between keystrokes),
                // attempt one immediate lazy reconnect; if daemon is still down, connect fails
                // immediately with ENOENT/ECONNREFUSED and we Fail-Open.
                if had_existing_conn {
                    if let Ok(conn) = self.ensure_connected() {
                        let req = build_req(conn.context_id);
                        return match conn.roundtrip(&req) {
                            Ok(resp) => Ok(resp),
                            Err(retry_err) => {
                                self.conn = None;
                                Err(retry_err)
                            }
                        };
                    }
                }
                Err(err)
            }
        }
    }
}

impl Drop for InputClient {
    fn drop(&mut self) {
        if let Some(mut conn) = self.conn.take() {
            let _ = conn.roundtrip(&InputRequest::DestroyContext {
                id: conn.context_id,
            });
        }
    }
}
