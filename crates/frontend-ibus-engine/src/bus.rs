//! IBus private D-Bus address discovery and connection setup.
//!
//! `ibus-daemon` hosts its own private D-Bus server (not the standard desktop
//! session bus). Resolution order:
//! 1. `MY_IME_IBUS_ADDRESS`
//! 2. `IBUS_ADDRESS`
//! 3. `~/.config/ibus/bus/*` matched by `/etc/machine-id` + `WAYLAND_DISPLAY`/`DISPLAY`,
//!    falling back to the most recently modified bus file.

use std::env;
use std::fmt;
use std::fs;
use std::future::Future;
use std::io;
use std::num::NonZeroU32;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::SystemTime;

use tokio::net::UnixStream;
use tokio::sync::Mutex as AsyncMutex;
use zbus::address::transport::UnixSocket;
use zbus::address::{Address, Transport};
use zbus::connection::socket::{BoxedSplit, Socket, WriteHalf};
use zbus::connection::Builder;
use zbus::fdo::ConnectionCredentials;
use zbus::{Connection, Message};

const ENV_MY_IME_IBUS_ADDRESS: &str = "MY_IME_IBUS_ADDRESS";
const ENV_IBUS_ADDRESS: &str = "IBUS_ADDRESS";
const MACHINE_ID_PATHS: [&str; 2] = ["/etc/machine-id", "/var/lib/dbus/machine-id"];

#[derive(Debug)]
pub enum BusError {
    AddressNotFound(String),
    Connect(zbus::Error),
}

impl fmt::Display for BusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AddressNotFound(msg) => write!(f, "IBus private D-Bus address not found: {msg}"),
            Self::Connect(err) => write!(f, "failed to connect to IBus private D-Bus: {err}"),
        }
    }
}

impl std::error::Error for BusError {}

#[derive(Debug)]
struct StagedPrefix {
    serial: NonZeroU32,
    bytes: Vec<u8>,
}

type StagedSlot = Arc<StdMutex<Option<StagedPrefix>>>;

/// Controls atomic multi-message socket batching on the `ibus-daemon` Unix stream.
///
/// `send_batch` stages the leading serialized D-Bus wire frames tagged with the
/// final message's D-Bus serial number, then issues a SINGLE `conn.send(last)`
/// call. `BatchingWriteHalf::send_message` matches that exact serial under `zbus`'s
/// `socket_write` mutex and flushes `[leading..., last]` in ONE `sendmsg` syscall
/// with a 0µs inter-signal gap. Any unrelated concurrent write has a different
/// serial and passes straight through without absorbing or splitting the batch.
#[derive(Clone, Debug, Default)]
pub struct WriteBatcher {
    enabled: Arc<AtomicBool>,
    batch_lock: Arc<AsyncMutex<()>>,
    staged: StagedSlot,
}

/// RAII guard that discards staged prefix bytes if `conn.send(last)` errors or
/// is cancelled before `BatchingWriteHalf` consumes them.
struct StageGuard {
    staged: StagedSlot,
    serial: NonZeroU32,
}

impl Drop for StageGuard {
    fn drop(&mut self) {
        let mut guard = self.staged.lock().unwrap_or_else(|err| err.into_inner());
        if guard.as_ref().is_some_and(|p| p.serial == self.serial) {
            *guard = None;
        }
    }
}

impl WriteBatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn enable(&self) {
        self.enabled.store(true, Ordering::Release);
    }

    fn stage_prefix(&self, serial: NonZeroU32, bytes: Vec<u8>) -> StageGuard {
        let mut guard = self.staged.lock().unwrap_or_else(|err| err.into_inner());
        *guard = Some(StagedPrefix { serial, bytes });
        StageGuard {
            staged: Arc::clone(&self.staged),
            serial,
        }
    }

    /// Sends `messages` over `conn`, coalescing 2+ FD-free messages into ONE
    /// `sendmsg` syscall whenever `BatchingWriteHalf` is attached.
    pub async fn send_batch(&self, conn: &Connection, messages: &[Message]) -> zbus::Result<()> {
        let Some((last, leading)) = messages.split_last() else {
            return Ok(());
        };
        if leading.is_empty() {
            return conn.send(last).await;
        }

        let can_batch = self.is_enabled() && messages.iter().all(|m| m.data().fds().is_empty());
        if !can_batch {
            for msg in messages {
                conn.send(msg).await?;
            }
            return Ok(());
        }

        let _batch_guard = self.batch_lock.lock().await;
        let prefix_len: usize = leading.iter().map(|m| m.data().bytes().len()).sum();
        let mut prefix = Vec::with_capacity(prefix_len);
        for msg in leading {
            prefix.extend_from_slice(msg.data().bytes());
        }
        let _stage_guard = self.stage_prefix(last.primary_header().serial_num(), prefix);
        conn.send(last).await
    }
}

#[derive(Debug)]
struct BatchingWriteHalf<W> {
    inner: W,
    staged: StagedSlot,
    buf: Vec<u8>,
}

impl<W: WriteHalf> BatchingWriteHalf<W> {
    fn new(inner: W, batcher: &WriteBatcher) -> Self {
        batcher.enable();
        Self {
            inner,
            staged: Arc::clone(&batcher.staged),
            buf: Vec::with_capacity(1024),
        }
    }

    fn take_staged_for(&self, serial: NonZeroU32) -> Option<Vec<u8>> {
        let mut guard = self.staged.lock().unwrap_or_else(|err| err.into_inner());
        if guard.as_ref().is_some_and(|p| p.serial == serial) {
            guard.take().map(|p| p.bytes)
        } else {
            None
        }
    }

    async fn flush_buf(&mut self) -> zbus::Result<()> {
        let mut pos = 0;
        while pos < self.buf.len() {
            match self.inner.sendmsg(&self.buf[pos..], &[]).await {
                Ok(0) => {
                    self.buf.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write batched D-Bus signals",
                    )
                    .into());
                }
                Ok(n) => pos += n,
                Err(err) => {
                    self.buf.clear();
                    return Err(err.into());
                }
            }
        }
        self.buf.clear();
        Ok(())
    }
}

impl<W: WriteHalf> WriteHalf for BatchingWriteHalf<W> {
    fn send_message<'life0, 'life1, 'async_trait>(
        &'life0 mut self,
        msg: &'life1 Message,
    ) -> Pin<Box<dyn Future<Output = zbus::Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let data = msg.data();
            if data.fds().is_empty() {
                if let Some(prefix) = self.take_staged_for(msg.primary_header().serial_num()) {
                    self.buf.clear();
                    self.buf.extend_from_slice(&prefix);
                    self.buf.extend_from_slice(data.bytes());
                    return self.flush_buf().await;
                }
            }
            self.inner.send_message(msg).await
        })
    }

    fn sendmsg<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 mut self,
        buffer: &'life1 [u8],
        fds: &'life2 [BorrowedFd<'life3>],
    ) -> Pin<Box<dyn Future<Output = io::Result<usize>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.sendmsg(buffer, fds)
    }

    fn close<'life0, 'async_trait>(
        &'life0 mut self,
    ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.close()
    }

    fn can_pass_unix_fd(&self) -> bool {
        self.inner.can_pass_unix_fd()
    }

    fn peer_credentials<'life0, 'async_trait>(
        &'life0 mut self,
    ) -> Pin<Box<dyn Future<Output = io::Result<ConnectionCredentials>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.peer_credentials()
    }
}

async fn connect_unix_transport(addr: &Address) -> Option<io::Result<UnixStream>> {
    let Transport::Unix(unix) = addr.transport() else {
        return None;
    };
    match unix.path() {
        UnixSocket::File(path) => Some(UnixStream::connect(path).await),
        #[cfg(target_os = "linux")]
        UnixSocket::Abstract(name) => {
            use std::os::linux::net::SocketAddrExt;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::net::{SocketAddr, UnixStream as StdUnixStream};

            let res = SocketAddr::from_abstract_name(name.as_bytes()).and_then(|sock_addr| {
                let std_stream = StdUnixStream::connect_addr(&sock_addr)?;
                std_stream.set_nonblocking(true)?;
                UnixStream::from_std(std_stream)
            });
            Some(res)
        }
        _ => None,
    }
}

/// Discovers the `ibus-daemon` private D-Bus address and opens a `zbus::Connection`
/// backed by `BatchingWriteHalf` when connecting over a Unix domain socket.
pub async fn connect_ibus_daemon() -> Result<(Connection, WriteBatcher, String), BusError> {
    let addr = discover_ibus_address()?;
    let batcher = WriteBatcher::new();

    if let Ok(parsed) = addr.parse::<Address>() {
        if let Some(stream_res) = connect_unix_transport(&parsed).await {
            let stream = stream_res
                .map_err(|err| BusError::Connect(zbus::Error::InputOutput(Arc::new(err))))?;
            let (read, write) = stream.split().take();
            let batched = BoxedSplit::new(
                Box::new(read),
                Box::new(BatchingWriteHalf::new(write, &batcher)),
            );
            let conn = Builder::socket(batched)
                .build()
                .await
                .map_err(BusError::Connect)?;
            return Ok((conn, batcher, addr));
        }
    }

    let conn = Builder::address(addr.as_str())
        .map_err(BusError::Connect)?
        .build()
        .await
        .map_err(BusError::Connect)?;
    Ok((conn, batcher, addr))
}

/// Resolves the private IBus D-Bus address from the current process environment and filesystem.
pub fn discover_ibus_address() -> Result<String, BusError> {
    let my_ime_addr = env::var(ENV_MY_IME_IBUS_ADDRESS).ok();
    let ibus_addr = env::var(ENV_IBUS_ADDRESS).ok();
    let bus_dir = default_ibus_bus_dir();
    let machine_id = read_machine_id();
    let wayland_display = env::var("WAYLAND_DISPLAY").ok();
    let x_display = env::var("DISPLAY").ok();

    resolve_ibus_address(
        my_ime_addr.as_deref(),
        ibus_addr.as_deref(),
        bus_dir.as_deref(),
        machine_id.as_deref(),
        wayland_display.as_deref(),
        x_display.as_deref(),
    )
}

fn default_ibus_bus_dir() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("ibus").join("bus"));
        }
    }
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".config").join("ibus").join("bus"))
}

fn read_machine_id() -> Option<String> {
    for path in MACHINE_ID_PATHS {
        if let Ok(content) = fs::read_to_string(path) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Pure resolver separated for deterministic unit testing without mutating global env vars.
pub fn resolve_ibus_address(
    my_ime_addr: Option<&str>,
    ibus_addr: Option<&str>,
    bus_dir: Option<&Path>,
    machine_id: Option<&str>,
    wayland_display: Option<&str>,
    x_display: Option<&str>,
) -> Result<String, BusError> {
    if let Some(addr) = non_empty_trimmed(my_ime_addr) {
        return Ok(addr.to_string());
    }
    if let Some(addr) = non_empty_trimmed(ibus_addr) {
        return Ok(addr.to_string());
    }

    let dir = bus_dir.ok_or_else(|| {
        BusError::AddressNotFound(
            "neither MY_IME_IBUS_ADDRESS, IBUS_ADDRESS, nor HOME is set".into(),
        )
    })?;

    discover_from_bus_dir(dir, machine_id, wayland_display, x_display)
}

/// Parses `IBUS_ADDRESS=...` from the contents of an `~/.config/ibus/bus/*` file.
pub fn parse_bus_file_contents(contents: &str) -> Option<String> {
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let stripped = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        if let Some(value) = stripped.strip_prefix("IBUS_ADDRESS=") {
            let trimmed = value.trim();
            let unquoted = strip_matching_quotes(trimmed).trim();
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

fn strip_matching_quotes(s: &str) -> &str {
    if s.len() >= 2 {
        let bytes = s.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'\'' && last == b'\'') || (first == b'"' && last == b'"') {
            return &s[1..s.len() - 1];
        }
    }
    s
}

fn non_empty_trimmed(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}

/// Converts an X11 `DISPLAY` (e.g. `:0.0`, `localhost:10.0`) into libibus's `(host, display_num)`.
fn parse_x_display(display: &str) -> Option<(String, String)> {
    let trimmed = display.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (raw_host, rest) = trimmed.rsplit_once(':')?;
    let host = if raw_host.is_empty() {
        "unix".to_string()
    } else {
        raw_host.to_string()
    };
    let num = rest.split('.').next()?.trim();
    if num.is_empty() {
        return None;
    }
    Some((host, num.to_string()))
}

fn build_candidate_filenames(
    machine_id: Option<&str>,
    wayland_display: Option<&str>,
    x_display: Option<&str>,
) -> Vec<String> {
    let Some(mid) = non_empty_trimmed(machine_id) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();

    // libibus writes `<machine-id>-unix-<WAYLAND_DISPLAY>` on Wayland sessions.
    if let Some(wl) = non_empty_trimmed(wayland_display) {
        candidates.push(format!("{mid}-unix-{wl}"));
        candidates.push(format!("{mid}-{wl}"));
    }

    // libibus writes `<machine-id>-<host>-<display_num>` (host defaults to "unix") on X11.
    if let Some(disp) = non_empty_trimmed(x_display) {
        if let Some((host, num)) = parse_x_display(disp) {
            let name = format!("{mid}-{host}-{num}");
            if !candidates.contains(&name) {
                candidates.push(name);
            }
        }
    }

    candidates
}

fn read_bus_file_address(path: &Path) -> Option<String> {
    let contents = fs::read_to_string(path).ok()?;
    parse_bus_file_contents(&contents)
}

fn discover_from_bus_dir(
    dir: &Path,
    machine_id: Option<&str>,
    wayland_display: Option<&str>,
    x_display: Option<&str>,
) -> Result<String, BusError> {
    // 1. Exact machine-id + display match.
    for filename in build_candidate_filenames(machine_id, wayland_display, x_display) {
        let candidate = dir.join(&filename);
        if candidate.is_file() {
            if let Some(addr) = read_bus_file_address(&candidate) {
                return Ok(addr);
            }
        }
    }

    // 2. Fallback: scan directory entries and pick the most recently modified valid bus file
    //    (preferring entries matching machine_id if present).
    let entries = fs::read_dir(dir).map_err(|err| {
        BusError::AddressNotFound(format!("cannot read {}: {err}", dir.display()))
    })?;

    let mid_prefix = non_empty_trimmed(machine_id).map(|m| format!("{m}-"));
    let mut files: Vec<(bool, SystemTime, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let matches_machine = mid_prefix.as_ref().is_some_and(|prefix| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(prefix))
        });
        files.push((matches_machine, mtime, path));
    }

    // Prefer machine-id match first, then newest mtime, then deterministic path order.
    files.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
    });

    for (_, _, path) in files {
        if let Some(addr) = read_bus_file_address(&path) {
            return Ok(addr);
        }
    }

    Err(BusError::AddressNotFound(format!(
        "no valid IBUS_ADDRESS found under {}",
        dir.display()
    )))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn make_temp_dir(label: &str) -> PathBuf {
        let unique = format!(
            "my-ime-ibus-engine-test-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let dir = env::temp_dir().join(unique);
        fs::create_dir_all(&dir).expect("create temp bus dir");
        dir
    }

    #[test]
    fn parse_bus_file_extracts_address_and_ignores_comments() {
        let sample = "\
# This file is created by ibus-daemon, please do not modify it.
IBUS_ADDRESS=unix:path=/home/user/.cache/ibus/dbus-abc123,guid=deadbeef
IBUS_DAEMON_PID=4242
";
        assert_eq!(
            parse_bus_file_contents(sample).as_deref(),
            Some("unix:path=/home/user/.cache/ibus/dbus-abc123,guid=deadbeef")
        );

        let quoted = "export IBUS_ADDRESS='unix:abstract=/tmp/dbus-quoted,guid=1234'\n";
        assert_eq!(
            parse_bus_file_contents(quoted).as_deref(),
            Some("unix:abstract=/tmp/dbus-quoted,guid=1234")
        );

        let empty = "# comment only\nIBUS_DAEMON_PID=100\n";
        assert_eq!(parse_bus_file_contents(empty), None);
    }

    #[test]
    fn env_priority_prefers_my_ime_then_ibus_then_bus_dir() {
        let dir = make_temp_dir("priority");
        fs::write(
            dir.join("machine123-unix-wayland-0"),
            "IBUS_ADDRESS=unix:path=/from/file\n",
        )
        .expect("write file");

        assert_eq!(
            resolve_ibus_address(
                Some("unix:path=/from/my-ime"),
                Some("unix:path=/from/ibus"),
                Some(&dir),
                Some("machine123"),
                Some("wayland-0"),
                Some(":0"),
            )
            .expect("priority 1"),
            "unix:path=/from/my-ime"
        );

        assert_eq!(
            resolve_ibus_address(
                Some("   "),
                Some("unix:path=/from/ibus"),
                Some(&dir),
                Some("machine123"),
                Some("wayland-0"),
                Some(":0"),
            )
            .expect("priority 2"),
            "unix:path=/from/ibus"
        );

        assert_eq!(
            resolve_ibus_address(
                None,
                None,
                Some(&dir),
                Some("machine123"),
                Some("wayland-0"),
                Some(":0"),
            )
            .expect("priority 3"),
            "unix:path=/from/file"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bus_dir_matches_wayland_and_x11_and_falls_back_to_latest() {
        let dir = make_temp_dir("match");
        let x11_file = dir.join("mid001-unix-0");
        let wl_file = dir.join("mid001-unix-wayland-1");
        let other_file = dir.join("other-unix-9");

        fs::write(&x11_file, "IBUS_ADDRESS=unix:path=/x11\n").expect("write x11");
        fs::write(&wl_file, "IBUS_ADDRESS=unix:path=/wayland\n").expect("write wl");
        fs::write(&other_file, "IBUS_ADDRESS=unix:path=/other\n").expect("write other");

        // Exact Wayland match wins over X11 when WAYLAND_DISPLAY is present.
        assert_eq!(
            resolve_ibus_address(
                None,
                None,
                Some(&dir),
                Some("mid001"),
                Some("wayland-1"),
                Some(":0.0"),
            )
            .expect("wayland match"),
            "unix:path=/wayland"
        );

        // Exact X11 match parses `:0.0` -> `unix-0`.
        assert_eq!(
            resolve_ibus_address(None, None, Some(&dir), Some("mid001"), None, Some(":0.0"))
                .expect("x11 match"),
            "unix:path=/x11"
        );

        // Fallback when display does not match: pick most recently modified file.
        let older_time = SystemTime::now() - Duration::from_secs(60);
        let newest_time = SystemTime::now();
        let older_file = dir.join("zzz-old");
        let newer_file = dir.join("aaa-new");
        fs::write(&older_file, "IBUS_ADDRESS=unix:path=/older\n").expect("write older");
        fs::write(&newer_file, "IBUS_ADDRESS=unix:path=/newer\n").expect("write newer");
        let _ = fs::File::open(&older_file).and_then(|f| f.set_modified(older_time));
        let _ = fs::File::open(&x11_file).and_then(|f| f.set_modified(older_time));
        let _ = fs::File::open(&wl_file).and_then(|f| f.set_modified(older_time));
        let _ = fs::File::open(&other_file).and_then(|f| f.set_modified(older_time));
        let _ = fs::File::open(&newer_file).and_then(|f| f.set_modified(newest_time));

        assert_eq!(
            resolve_ibus_address(
                None,
                None,
                Some(&dir),
                Some("unknown-mid"),
                Some("wayland-99"),
                Some(":99"),
            )
            .expect("latest fallback"),
            "unix:path=/newer"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[derive(Debug, Default)]
    struct MockWriteHalf {
        writes: Vec<Vec<u8>>,
    }

    impl WriteHalf for MockWriteHalf {
        fn sendmsg<'life0, 'life1, 'life2, 'life3, 'async_trait>(
            &'life0 mut self,
            buffer: &'life1 [u8],
            _fds: &'life2 [BorrowedFd<'life3>],
        ) -> Pin<Box<dyn Future<Output = io::Result<usize>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            'life3: 'async_trait,
            Self: 'async_trait,
        {
            let chunk = buffer.to_vec();
            let len = chunk.len();
            self.writes.push(chunk);
            Box::pin(async move { Ok(len) })
        }

        fn close<'life0, 'async_trait>(
            &'life0 mut self,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn batching_write_half_coalesces_staged_batch_and_isolates_unrelated_writes() {
        let batcher = WriteBatcher::new();
        assert!(!batcher.is_enabled());
        let mut writer = BatchingWriteHalf::new(MockWriteHalf::default(), &batcher);
        assert!(batcher.is_enabled());

        let msg1 = Message::signal(
            "/org/freedesktop/IBus/Engine/1",
            "org.freedesktop.IBus.Engine",
            "CommitText",
        )
        .expect("builder")
        .build(&("ㄱ",))
        .expect("msg1");
        let msg2 = Message::signal(
            "/org/freedesktop/IBus/Engine/1",
            "org.freedesktop.IBus.Engine",
            "UpdatePreeditText",
        )
        .expect("builder")
        .build(&("ㄴ", 1u32, true, 1u32))
        .expect("msg2");
        let unrelated = Message::signal(
            "/org/freedesktop/IBus/Engine/1",
            "org.freedesktop.IBus.Engine",
            "HidePreeditText",
        )
        .expect("builder")
        .build(&())
        .expect("unrelated");

        // Unstaged single message passes straight through in 1 write.
        writer.send_message(&msg1).await.expect("send single");
        assert_eq!(writer.inner.writes.len(), 1);
        assert_eq!(writer.inner.writes[0].as_slice(), msg1.data().bytes());

        // Staged 2-message batch: an intervening unrelated message passes through
        // untouched without absorbing or splitting the staged prefix; then msg2
        // flushes [msg1, msg2] together in ONE single sendmsg syscall.
        writer.inner.writes.clear();
        {
            let _guard = batcher.stage_prefix(
                msg2.primary_header().serial_num(),
                msg1.data().bytes().to_vec(),
            );
            writer
                .send_message(&unrelated)
                .await
                .expect("unrelated passes through");
            assert_eq!(writer.inner.writes.len(), 1);
            assert_eq!(writer.inner.writes[0].as_slice(), unrelated.data().bytes());

            writer.send_message(&msg2).await.expect("flush batch");
        }
        assert_eq!(writer.inner.writes.len(), 2);

        let mut expected = Vec::new();
        expected.extend_from_slice(msg1.data().bytes());
        expected.extend_from_slice(msg2.data().bytes());
        assert_eq!(writer.inner.writes[1], expected);

        // Dropping StageGuard without sending cleans up staged bytes so nothing leaks.
        writer.inner.writes.clear();
        {
            let _guard = batcher.stage_prefix(
                msg2.primary_header().serial_num(),
                msg1.data().bytes().to_vec(),
            );
        }
        writer
            .send_message(&msg2)
            .await
            .expect("send after aborted stage");
        assert_eq!(writer.inner.writes.len(), 1);
        assert_eq!(writer.inner.writes[0].as_slice(), msg2.data().bytes());
    }

    #[derive(Debug)]
    struct ChunkedMockWriteHalf {
        max_chunk: usize,
        fail_after: Option<usize>,
        writes: Vec<Vec<u8>>,
    }

    impl WriteHalf for ChunkedMockWriteHalf {
        fn sendmsg<'life0, 'life1, 'life2, 'life3, 'async_trait>(
            &'life0 mut self,
            buffer: &'life1 [u8],
            _fds: &'life2 [BorrowedFd<'life3>],
        ) -> Pin<Box<dyn Future<Output = io::Result<usize>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            'life3: 'async_trait,
            Self: 'async_trait,
        {
            if let Some(limit) = self.fail_after {
                if self.writes.len() >= limit {
                    return Box::pin(async {
                        Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
                    });
                }
            }
            let n = buffer.len().min(self.max_chunk);
            self.writes.push(buffer[..n].to_vec());
            Box::pin(async move { Ok(n) })
        }

        fn close<'life0, 'async_trait>(
            &'life0 mut self,
        ) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn batching_write_half_handles_partial_writes_and_clears_buf_on_error() {
        let batcher = WriteBatcher::new();
        let mut writer = BatchingWriteHalf::new(
            ChunkedMockWriteHalf {
                max_chunk: 32,
                fail_after: None,
                writes: Vec::new(),
            },
            &batcher,
        );

        let msg1 = Message::signal(
            "/org/freedesktop/IBus/Engine/1",
            "org.freedesktop.IBus.Engine",
            "CommitText",
        )
        .expect("builder")
        .build(&("가",))
        .expect("msg1");
        let msg2 = Message::signal(
            "/org/freedesktop/IBus/Engine/1",
            "org.freedesktop.IBus.Engine",
            "UpdatePreeditText",
        )
        .expect("builder")
        .build(&("나", 1u32, true, 1u32))
        .expect("msg2");

        {
            let _guard = batcher.stage_prefix(
                msg2.primary_header().serial_num(),
                msg1.data().bytes().to_vec(),
            );
            writer.send_message(&msg2).await.expect("chunked flush");
        }
        let mut combined = Vec::new();
        for chunk in &writer.inner.writes {
            combined.extend_from_slice(chunk);
        }
        let mut expected = Vec::new();
        expected.extend_from_slice(msg1.data().bytes());
        expected.extend_from_slice(msg2.data().bytes());
        assert_eq!(combined, expected);
        assert!(writer.buf.is_empty());

        // Error mid-flush clears internal buffer so no stale bytes remain.
        writer.inner.fail_after = Some(writer.inner.writes.len() + 1);
        {
            let _guard = batcher.stage_prefix(
                msg2.primary_header().serial_num(),
                msg1.data().bytes().to_vec(),
            );
            assert!(writer.send_message(&msg2).await.is_err());
        }
        assert!(writer.buf.is_empty());
    }
}
