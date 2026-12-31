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
    pending_preedit_clear: bool,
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
            pending_preedit_clear: false,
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
        match self.request_with_reconnect(|id| InputRequest::FocusIn { id }) {
            Ok((InputResponse::Ok, reconnected)) => {
                if reconnected {
                    self.pending_preedit_clear = true;
                }
                true
            }
            _ => false,
        }
    }

    pub fn focus_out(&mut self) -> KeyResponse {
        self.focused = false;
        let pending_clear = std::mem::take(&mut self.pending_preedit_clear);
        if self.conn.is_none() {
            return KeyResponse::bypass();
        }
        match self.request_once(|id| InputRequest::FocusOut { id }) {
            Ok(InputResponse::Key(mut resp)) => {
                if pending_clear && resp.preedit.is_none() {
                    resp.preedit = Some(String::new());
                }
                resp
            }
            _ => KeyResponse::bypass(),
        }
    }

    pub fn reset(&mut self) -> KeyResponse {
        let pending_clear = std::mem::take(&mut self.pending_preedit_clear);
        if self.conn.is_none() {
            return KeyResponse::bypass();
        }
        match self.request_once(|id| InputRequest::Reset { id }) {
            Ok(InputResponse::Key(mut resp)) => {
                if pending_clear && resp.preedit.is_none() {
                    resp.preedit = Some(String::new());
                }
                resp
            }
            _ => KeyResponse::bypass(),
        }
    }

    pub fn set_cursor_rect(&mut self, x: i32, y: i32, w: i32, h: i32) -> bool {
        match self.request_with_reconnect(|id| InputRequest::SetCursorRect { id, x, y, w, h }) {
            Ok((InputResponse::Ok, reconnected)) => {
                if reconnected {
                    self.pending_preedit_clear = true;
                }
                true
            }
            _ => false,
        }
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
            Ok((InputResponse::Key(mut resp), reconnected)) => {
                let needs_clear = reconnected || std::mem::take(&mut self.pending_preedit_clear);
                // After a transparent reconnect to a fresh daemon, any prior composition on the
                // old daemon is gone; inject an explicit empty preedit so frontends clear stale
                // underlines without needing reconnect-specific logic.
                if needs_clear && resp.preedit.is_none() {
                    resp.preedit = Some(String::new());
                }
                resp
            }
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

    fn request_with_reconnect<F>(&mut self, build_req: F) -> Result<(InputResponse, bool), ClientError>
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
                    return match conn.roundtrip(&req) {
                        Ok(resp) => Ok((resp, true)),
                        Err(retry_err) => {
                            self.conn = None;
                            Err(retry_err)
                        }
                    };
                }
                Err(ClientError::Disconnected)
            }
            Ok(resp) => Ok((resp, false)),
            Err(err) => {
                self.conn = None;
                // If an existing connection broke (e.g. daemon restarted between keystrokes),
                // attempt one immediate lazy reconnect; if daemon is still down, connect fails
                // immediately with ENOENT/ECONNREFUSED and we Fail-Open.
                if had_existing_conn {
                    if let Ok(conn) = self.ensure_connected() {
                        let req = build_req(conn.context_id);
                        return match conn.roundtrip(&req) {
                            Ok(resp) => Ok((resp, true)),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "my-ime-sdk-{name}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn read_req(reader: &mut BufReader<UnixStream>) -> Option<InputRequest> {
        read_ndjson::<_, InputRequest>(reader).expect("read request")
    }

    #[test]
    fn cold_start_does_not_inject_empty_preedit() {
        let dir = TempDir::new("cold-start");
        let listener = UnixListener::bind(input_socket_path(&dir.path)).expect("bind");

        let server = thread::spawn(move || {
            let (mut writer, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(writer.try_clone().expect("clone"));

            assert!(matches!(
                read_req(&mut reader),
                Some(InputRequest::CreateContext { .. })
            ));
            write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 1 }).expect("write");

            assert!(matches!(
                read_req(&mut reader),
                Some(InputRequest::KeyEvent { id: 1, .. })
            ));
            write_ndjson(&mut writer, &InputResponse::Key(KeyResponse::bypass())).expect("write");

            let _ = read_req(&mut reader);
        });

        let mut client = InputClient::with_socket_dir(&dir.path, ProtocolKind::Test);
        let resp = client.key_event(0, b'a' as u32, Modifiers::empty(), true);
        assert!(client.is_connected());
        assert_eq!(resp, KeyResponse::bypass());
        drop(client);
        server.join().expect("server thread");
    }

    #[test]
    fn reconnect_after_disconnect_injects_empty_preedit() {
        let dir = TempDir::new("h3-reconnect");
        let listener = UnixListener::bind(input_socket_path(&dir.path)).expect("bind");

        let server = thread::spawn(move || {
            // Connection #1: return active preedit, then disconnect to simulate daemon restart.
            {
                let (mut writer, _) = listener.accept().expect("accept 1");
                let mut reader = BufReader::new(writer.try_clone().expect("clone"));

                assert!(matches!(
                    read_req(&mut reader),
                    Some(InputRequest::CreateContext { .. })
                ));
                write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 1 })
                    .expect("write");

                assert!(matches!(
                    read_req(&mut reader),
                    Some(InputRequest::KeyEvent { id: 1, .. })
                ));
                write_ndjson(
                    &mut writer,
                    &InputResponse::Key(KeyResponse {
                        handled: true,
                        commit: None,
                        preedit: Some("한".into()),
                    }),
                )
                .expect("write");
            }

            // Connection #2: fresh daemon starts in Latin and bypasses the retried key event.
            let (mut writer, _) = listener.accept().expect("accept 2");
            let mut reader = BufReader::new(writer.try_clone().expect("clone"));

            assert!(matches!(
                read_req(&mut reader),
                Some(InputRequest::CreateContext { .. })
            ));
            write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 2 }).expect("write");

            assert!(matches!(
                read_req(&mut reader),
                Some(InputRequest::KeyEvent { id: 2, .. })
            ));
            write_ndjson(&mut writer, &InputResponse::Key(KeyResponse::bypass())).expect("write");

            let _ = read_req(&mut reader);
        });

        let mut client = InputClient::with_socket_dir(&dir.path, ProtocolKind::Test);
        let first = client.key_event(0, b'r' as u32, Modifiers::empty(), true);
        assert_eq!(first.preedit.as_deref(), Some("한"));
        assert!(client.is_connected());

        // Next key event hits broken conn #1, transparently reconnects on conn #2,
        // and injects preedit: Some("") so frontends clear the stale underline.
        let second = client.key_event(0, b'a' as u32, Modifiers::empty(), true);
        assert!(client.is_connected());
        assert_eq!(client.context_id(), Some(2));
        assert_eq!(
            second,
            KeyResponse {
                handled: false,
                commit: None,
                preedit: Some(String::new()),
            }
        );

        drop(client);
        server.join().expect("server thread");
    }

    #[test]
    fn reconnect_on_cursor_rect_propagates_empty_preedit_to_reset() {
        let dir = TempDir::new("h3-cursor-reset");
        let listener = UnixListener::bind(input_socket_path(&dir.path)).expect("bind");

        let server = thread::spawn(move || {
            // Connection #1 connects then drops.
            {
                let (mut writer, _) = listener.accept().expect("accept 1");
                let mut reader = BufReader::new(writer.try_clone().expect("clone"));
                assert!(matches!(
                    read_req(&mut reader),
                    Some(InputRequest::CreateContext { .. })
                ));
                write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 1 })
                    .expect("write");
            }

            // Connection #2 handles SetCursorRect retry + subsequent Reset.
            let (mut writer, _) = listener.accept().expect("accept 2");
            let mut reader = BufReader::new(writer.try_clone().expect("clone"));

            assert!(matches!(
                read_req(&mut reader),
                Some(InputRequest::CreateContext { .. })
            ));
            write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 2 }).expect("write");

            assert!(matches!(
                read_req(&mut reader),
                Some(InputRequest::SetCursorRect { id: 2, .. })
            ));
            write_ndjson(&mut writer, &InputResponse::Ok).expect("write");

            assert!(matches!(
                read_req(&mut reader),
                Some(InputRequest::Reset { id: 2 })
            ));
            write_ndjson(&mut writer, &InputResponse::Key(KeyResponse::bypass())).expect("write");

            let _ = read_req(&mut reader);
        });

        let mut client = InputClient::with_socket_dir(&dir.path, ProtocolKind::Test);
        assert_eq!(client.connect().expect("connect"), 1);

        // Reconnect happens inside set_cursor_rect, then reset() injects preedit: Some("").
        assert!(client.set_cursor_rect(10, 20, 1, 16));
        assert!(client.is_connected());
        assert_eq!(
            client.reset(),
            KeyResponse {
                handled: false,
                commit: None,
                preedit: Some(String::new()),
            }
        );

        drop(client);
        server.join().expect("server thread");
    }

    #[test]
    fn error_retry_roundtrip_failure_clears_connection() {
        let dir = TempDir::new("m2-error-retry");
        let listener = UnixListener::bind(input_socket_path(&dir.path)).expect("bind");

        let server = thread::spawn(move || {
            // Connection #1 replies InputResponse::Error to KeyEvent.
            {
                let (mut writer, _) = listener.accept().expect("accept 1");
                let mut reader = BufReader::new(writer.try_clone().expect("clone"));

                assert!(matches!(
                    read_req(&mut reader),
                    Some(InputRequest::CreateContext { .. })
                ));
                write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 1 })
                    .expect("write");

                assert!(matches!(
                    read_req(&mut reader),
                    Some(InputRequest::KeyEvent { id: 1, .. })
                ));
                write_ndjson(
                    &mut writer,
                    &InputResponse::Error {
                        message: "unknown context id: 1".into(),
                    },
                )
                .expect("write");
            }

            // Connection #2 completes CreateContext, then closes before replying to retried KeyEvent.
            {
                let (mut writer, _) = listener.accept().expect("accept 2");
                let mut reader = BufReader::new(writer.try_clone().expect("clone"));

                assert!(matches!(
                    read_req(&mut reader),
                    Some(InputRequest::CreateContext { .. })
                ));
                write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 2 })
                    .expect("write");

                let _ = read_req(&mut reader);
                // Drop socket without sending a response -> client retry roundtrip gets EOF.
            }
        });

        let mut client = InputClient::with_socket_dir(&dir.path, ProtocolKind::Test);
        assert_eq!(client.connect().expect("connect"), 1);

        let resp = client.key_event(0, b'a' as u32, Modifiers::empty(), true);
        assert_eq!(resp, KeyResponse::bypass());
        assert!(
            !client.is_connected(),
            "broken retry connection must be dropped so is_connected() is false"
        );

        server.join().expect("server thread");
    }
}
