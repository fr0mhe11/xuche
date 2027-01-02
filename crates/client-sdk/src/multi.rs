//! Single-socket multiplexed `MultiContextClient` with 50ms Fail-Open and lazy reconnect.

use std::collections::HashMap;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use protocol::paths::{default_socket_dir, input_socket_path};
use protocol::{
    read_ndjson, write_ndjson, ContextId, InputRequest, InputResponse, KeyResponse, Modifiers,
    ProtocolKind,
};

use crate::{ClientError, DEFAULT_IO_TIMEOUT};

struct SharedConnection {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl SharedConnection {
    fn connect(socket_dir: &Path, timeout: Duration) -> Result<Self, ClientError> {
        let path = input_socket_path(socket_dir);
        let writer = UnixStream::connect(&path)?;
        writer.set_read_timeout(Some(timeout))?;
        writer.set_write_timeout(Some(timeout))?;
        let reader_stream = writer.try_clone()?;
        Ok(Self {
            reader: BufReader::new(reader_stream),
            writer,
        })
    }

    fn roundtrip(&mut self, request: &InputRequest) -> Result<InputResponse, ClientError> {
        write_ndjson(&mut self.writer, request)?;
        match read_ndjson::<_, InputResponse>(&mut self.reader)? {
            Some(resp) => Ok(resp),
            None => Err(ClientError::Disconnected),
        }
    }
}

#[derive(Debug, Default)]
struct SlotState {
    daemon_id: Option<ContextId>,
    focused: bool,
    pending_preedit_clear: bool,
}

/// Thin-client IPC handle multiplexing multiple logical input contexts (`slot: u64`)
/// over a single `input.sock` Unix domain socket (`O(1)` FDs and 1 daemon task).
///
/// Contexts are allocated lazily on first `focus_in` / `key_event` and cleaned up
/// via [`destroy_slot`](Self::destroy_slot). Enforces the same 50ms Fail-Open timeout
/// and transparent reconnect stale-preedit clearing invariants as [`crate::InputClient`].
pub struct MultiContextClient {
    socket_dir: PathBuf,
    protocol: ProtocolKind,
    timeout: Duration,
    conn: Option<SharedConnection>,
    slots: HashMap<u64, SlotState>,
}

impl MultiContextClient {
    pub fn new(protocol: ProtocolKind) -> Self {
        Self::with_socket_dir(default_socket_dir(), protocol)
    }

    pub fn with_socket_dir(socket_dir: impl Into<PathBuf>, protocol: ProtocolKind) -> Self {
        Self {
            socket_dir: socket_dir.into(),
            protocol,
            timeout: DEFAULT_IO_TIMEOUT,
            conn: None,
            slots: HashMap::new(),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn is_connected(&self) -> bool {
        self.conn.is_some()
    }

    pub fn context_id(&self, slot: u64) -> Option<ContextId> {
        self.slots.get(&slot).and_then(|s| s.daemon_id)
    }

    pub fn allocated_context_count(&self) -> usize {
        self.slots
            .values()
            .filter(|s| s.daemon_id.is_some())
            .count()
    }

    pub fn focus_in(&mut self, slot: u64) -> bool {
        self.slots.entry(slot).or_default().focused = true;
        match self.request_with_reconnect(slot, false, |id| InputRequest::FocusIn { id }) {
            Ok((InputResponse::Ok, reconnected)) => {
                if reconnected {
                    if let Some(entry) = self.slots.get_mut(&slot) {
                        entry.pending_preedit_clear = true;
                    }
                }
                true
            }
            _ => false,
        }
    }

    pub fn focus_out(&mut self, slot: u64) -> KeyResponse {
        let Some(entry) = self.slots.get_mut(&slot) else {
            return KeyResponse::bypass();
        };
        entry.focused = false;
        let pending_clear = std::mem::take(&mut entry.pending_preedit_clear);
        if self.conn.is_none() || entry.daemon_id.is_none() {
            return KeyResponse::bypass();
        }
        match self.request_once(slot, |id| InputRequest::FocusOut { id }) {
            Ok(InputResponse::Key(mut resp)) => {
                if pending_clear && resp.preedit.is_none() {
                    resp.preedit = Some(String::new());
                }
                resp
            }
            _ => KeyResponse::bypass(),
        }
    }

    pub fn reset(&mut self, slot: u64) -> KeyResponse {
        let Some(entry) = self.slots.get_mut(&slot) else {
            return KeyResponse::bypass();
        };
        let pending_clear = std::mem::take(&mut entry.pending_preedit_clear);
        if self.conn.is_none() || entry.daemon_id.is_none() {
            return KeyResponse::bypass();
        }
        match self.request_once(slot, |id| InputRequest::Reset { id }) {
            Ok(InputResponse::Key(mut resp)) => {
                if pending_clear && resp.preedit.is_none() {
                    resp.preedit = Some(String::new());
                }
                resp
            }
            _ => KeyResponse::bypass(),
        }
    }

    pub fn key_event(
        &mut self,
        slot: u64,
        keycode: u32,
        keysym: u32,
        modifiers: Modifiers,
        pressed: bool,
    ) -> KeyResponse {
        match self.request_with_reconnect(slot, true, |id| InputRequest::KeyEvent {
            id,
            keycode,
            keysym,
            modifiers,
            pressed,
        }) {
            Ok((InputResponse::Key(mut resp), reconnected)) => {
                let pending = self
                    .slots
                    .get_mut(&slot)
                    .map(|s| std::mem::take(&mut s.pending_preedit_clear))
                    .unwrap_or(false);
                if (reconnected || pending) && resp.preedit.is_none() {
                    resp.preedit = Some(String::new());
                }
                resp
            }
            _ => KeyResponse::bypass(),
        }
    }

    /// Removes `slot` and destroys its daemon `ContextId` if one was allocated.
    /// No-op (zero IPC) if the slot was never allocated or the socket is disconnected.
    pub fn destroy_slot(&mut self, slot: u64) {
        let Some(entry) = self.slots.remove(&slot) else {
            return;
        };
        let Some(id) = entry.daemon_id else {
            return;
        };
        if let Some(conn) = self.conn.as_mut() {
            if conn
                .roundtrip(&InputRequest::DestroyContext { id })
                .is_err()
            {
                self.invalidate_connection();
            }
        }
    }

    fn invalidate_connection(&mut self) {
        self.conn = None;
        // All cached daemon ContextIds belonged to the dropped connection/daemon process.
        for entry in self.slots.values_mut() {
            entry.daemon_id = None;
        }
    }

    fn ensure_slot_context(
        &mut self,
        slot: u64,
        replay_focus: bool,
    ) -> Result<ContextId, ClientError> {
        if self.conn.is_none() {
            let conn = SharedConnection::connect(&self.socket_dir, self.timeout)?;
            self.conn = Some(conn);
        }

        if let Some(id) = self.slots.get(&slot).and_then(|s| s.daemon_id) {
            return Ok(id);
        }

        let Some(conn) = self.conn.as_mut() else {
            return Err(ClientError::Disconnected);
        };

        let created_id = match conn.roundtrip(&InputRequest::CreateContext {
            protocol: self.protocol,
        }) {
            Ok(InputResponse::ContextCreated { id }) => id,
            Ok(other) => {
                self.invalidate_connection();
                return Err(ClientError::UnexpectedResponse(format!("{other:?}")));
            }
            Err(err) => {
                self.invalidate_connection();
                return Err(err);
            }
        };

        let was_focused = self.slots.get(&slot).is_some_and(|s| s.focused);
        if replay_focus && was_focused {
            if let Some(conn) = self.conn.as_mut() {
                if let Err(err) = conn.roundtrip(&InputRequest::FocusIn { id: created_id }) {
                    self.invalidate_connection();
                    return Err(err);
                }
            }
        }

        self.slots.entry(slot).or_default().daemon_id = Some(created_id);
        Ok(created_id)
    }

    fn request_once<F>(&mut self, slot: u64, build_req: F) -> Result<InputResponse, ClientError>
    where
        F: Fn(ContextId) -> InputRequest,
    {
        let id = self
            .slots
            .get(&slot)
            .and_then(|s| s.daemon_id)
            .ok_or(ClientError::Disconnected)?;
        let conn = self.conn.as_mut().ok_or(ClientError::Disconnected)?;
        let req = build_req(id);
        match conn.roundtrip(&req) {
            Ok(resp) => Ok(resp),
            Err(err) => {
                self.invalidate_connection();
                Err(err)
            }
        }
    }

    fn attempt_slot_request<F>(
        &mut self,
        slot: u64,
        replay_focus_on_create: bool,
        build_req: &F,
    ) -> Result<InputResponse, ClientError>
    where
        F: Fn(ContextId) -> InputRequest,
    {
        let id = self.ensure_slot_context(slot, replay_focus_on_create)?;
        let req = build_req(id);
        let conn = self.conn.as_mut().ok_or(ClientError::Disconnected)?;
        match conn.roundtrip(&req) {
            Ok(resp) => Ok(resp),
            Err(err) => {
                self.invalidate_connection();
                Err(err)
            }
        }
    }

    fn request_with_reconnect<F>(
        &mut self,
        slot: u64,
        replay_focus_on_create: bool,
        build_req: F,
    ) -> Result<(InputResponse, bool), ClientError>
    where
        F: Fn(ContextId) -> InputRequest,
    {
        let had_existing_conn = self.conn.is_some();

        match self.attempt_slot_request(slot, replay_focus_on_create, &build_req) {
            Ok(InputResponse::Error { .. }) => {
                self.invalidate_connection();
                if had_existing_conn {
                    return self
                        .attempt_slot_request(slot, replay_focus_on_create, &build_req)
                        .map(|resp| (resp, true));
                }
                Err(ClientError::Disconnected)
            }
            Ok(resp) => Ok((resp, false)),
            Err(err) => {
                if had_existing_conn {
                    if let Ok(resp) =
                        self.attempt_slot_request(slot, replay_focus_on_create, &build_req)
                    {
                        return Ok((resp, true));
                    }
                }
                Err(err)
            }
        }
    }
}

impl Drop for MultiContextClient {
    fn drop(&mut self) {
        if let Some(mut conn) = self.conn.take() {
            for entry in self.slots.values() {
                if let Some(id) = entry.daemon_id {
                    if conn
                        .roundtrip(&InputRequest::DestroyContext { id })
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "xuche-sdk-multi-{name}-{}-{id}",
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
    fn multiplexes_multiple_slots_over_single_socket_and_cleans_up_lazily() {
        let dir = TempDir::new("single-sock");
        let listener = UnixListener::bind(input_socket_path(&dir.path)).expect("bind");
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);

        let server = thread::spawn(move || {
            let (mut writer, _) = listener.accept().expect("accept");
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(writer.try_clone().expect("clone"));

            // Slot 1: CreateContext(1) + FocusIn(1)
            assert!(matches!(
                read_req(&mut reader),
                Some(InputRequest::CreateContext {
                    protocol: ProtocolKind::Wayland
                })
            ));
            write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 1 }).expect("write");
            assert_eq!(read_req(&mut reader), Some(InputRequest::FocusIn { id: 1 }));
            write_ndjson(&mut writer, &InputResponse::Ok).expect("write");

            // Slot 2: reuses the SAME socket -> CreateContext(2) + FocusIn(2)
            assert!(matches!(
                read_req(&mut reader),
                Some(InputRequest::CreateContext {
                    protocol: ProtocolKind::Wayland
                })
            ));
            write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 2 }).expect("write");
            assert_eq!(read_req(&mut reader), Some(InputRequest::FocusIn { id: 2 }));
            write_ndjson(&mut writer, &InputResponse::Ok).expect("write");

            // KeyEvent on slot 2 -> id: 2
            assert!(matches!(
                read_req(&mut reader),
                Some(InputRequest::KeyEvent { id: 2, .. })
            ));
            write_ndjson(&mut writer, &InputResponse::Key(KeyResponse::handled())).expect("write");

            // destroy_slot(2) -> DestroyContext(2)
            assert_eq!(
                read_req(&mut reader),
                Some(InputRequest::DestroyContext { id: 2 })
            );
            write_ndjson(&mut writer, &InputResponse::Ok).expect("write");

            // Drop destroys remaining slot 1 -> DestroyContext(1)
            assert_eq!(
                read_req(&mut reader),
                Some(InputRequest::DestroyContext { id: 1 })
            );
            write_ndjson(&mut writer, &InputResponse::Ok).expect("write");
            assert_eq!(read_req(&mut reader), None);
        });

        let mut client = MultiContextClient::with_socket_dir(&dir.path, ProtocolKind::Wayland);
        assert!(!client.is_connected());
        // Destroying an unallocated slot performs 0 IPC and does not connect.
        client.destroy_slot(99);
        assert!(!client.is_connected());

        assert!(client.focus_in(1));
        assert!(client.focus_in(2));
        assert_eq!(client.context_id(1), Some(1));
        assert_eq!(client.context_id(2), Some(2));
        assert_eq!(client.allocated_context_count(), 2);

        let resp = client.key_event(2, 0, b'r' as u32, Modifiers::empty(), true);
        assert_eq!(resp, KeyResponse::handled());

        client.destroy_slot(2);
        assert_eq!(client.context_id(2), None);
        assert_eq!(client.allocated_context_count(), 1);

        drop(client);
        server.join().expect("server thread");
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "all slots must multiplex over exactly one Unix socket"
        );
    }

    #[test]
    fn reconnect_invalidates_all_slots_replays_focus_and_injects_empty_preedit() {
        let dir = TempDir::new("reconnect");
        let listener = UnixListener::bind(input_socket_path(&dir.path)).expect("bind");

        let server = thread::spawn(move || {
            // Connection #1: create slot 1 (id=10) and slot 2 (id=20), then drop to simulate daemon restart.
            {
                let (mut writer, _) = listener.accept().expect("accept 1");
                let mut reader = BufReader::new(writer.try_clone().expect("clone"));

                assert!(matches!(
                    read_req(&mut reader),
                    Some(InputRequest::CreateContext { .. })
                ));
                write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 10 })
                    .expect("write");
                assert_eq!(
                    read_req(&mut reader),
                    Some(InputRequest::FocusIn { id: 10 })
                );
                write_ndjson(&mut writer, &InputResponse::Ok).expect("write");

                assert!(matches!(
                    read_req(&mut reader),
                    Some(InputRequest::CreateContext { .. })
                ));
                write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 20 })
                    .expect("write");
                assert_eq!(
                    read_req(&mut reader),
                    Some(InputRequest::FocusIn { id: 20 })
                );
                write_ndjson(&mut writer, &InputResponse::Ok).expect("write");
            }

            // Connection #2: slot 2 reconnects lazily, replays FocusIn(1), and retries KeyEvent(1).
            let (mut writer, _) = listener.accept().expect("accept 2");
            let mut reader = BufReader::new(writer.try_clone().expect("clone"));

            assert!(matches!(
                read_req(&mut reader),
                Some(InputRequest::CreateContext { .. })
            ));
            write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 1 }).expect("write");
            assert_eq!(read_req(&mut reader), Some(InputRequest::FocusIn { id: 1 }));
            write_ndjson(&mut writer, &InputResponse::Ok).expect("write");
            assert!(matches!(
                read_req(&mut reader),
                Some(InputRequest::KeyEvent { id: 1, .. })
            ));
            write_ndjson(&mut writer, &InputResponse::Key(KeyResponse::bypass())).expect("write");

            let _ = read_req(&mut reader);
        });

        let mut client = MultiContextClient::with_socket_dir(&dir.path, ProtocolKind::Wayland);
        assert!(client.focus_in(1));
        assert!(client.focus_in(2));
        assert_eq!(client.context_id(1), Some(10));
        assert_eq!(client.context_id(2), Some(20));

        // Next key_event on slot 2 hits closed conn #1 -> reconnects on conn #2.
        let resp = client.key_event(2, 0, b'a' as u32, Modifiers::empty(), true);
        assert!(client.is_connected());
        assert_eq!(
            client.context_id(1),
            None,
            "inactive slot 1 must have its stale daemon ContextId invalidated"
        );
        assert_eq!(client.context_id(2), Some(1));
        assert_eq!(
            resp,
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
    fn fail_open_when_daemon_unreachable() {
        let dir = TempDir::new("fail-open");
        let mut client = MultiContextClient::with_socket_dir(&dir.path, ProtocolKind::Wayland);
        assert!(!client.focus_in(1));
        assert_eq!(
            client.key_event(1, 0, b'a' as u32, Modifiers::empty(), true),
            KeyResponse::bypass()
        );
        assert!(!client.is_connected());
        assert_eq!(client.focus_out(1), KeyResponse::bypass());
        assert_eq!(client.reset(1), KeyResponse::bypass());
        client.destroy_slot(1);
    }
}
