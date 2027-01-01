//! C-ABI FFI wrapper around `client-sdk::InputClient` for GTK/Qt toolkit modules.
//!
//! All exported `extern "C"` functions catch Rust panics at the FFI boundary and
//! degrade gracefully (Fail-Open) on NULL pointers, panics, or daemon failures.

#![deny(unsafe_op_in_unsafe_fn)]

use std::ffi::{c_char, CStr, CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::ptr;

use client_sdk::InputClient;
use protocol::{KeyResponse, Modifiers, ProtocolKind};

/// Frontend protocol identifier matching `include/my_ime_client.h`.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MyImeProtocol {
    Wayland = 0,
    Gtk = 1,
    Qt = 2,
    Xim = 3,
    Ibus = 4,
    Test = 5,
}

pub const MY_IME_PROTOCOL_WAYLAND: u32 = MyImeProtocol::Wayland as u32;
pub const MY_IME_PROTOCOL_GTK: u32 = MyImeProtocol::Gtk as u32;
pub const MY_IME_PROTOCOL_QT: u32 = MyImeProtocol::Qt as u32;
pub const MY_IME_PROTOCOL_XIM: u32 = MyImeProtocol::Xim as u32;
pub const MY_IME_PROTOCOL_IBUS: u32 = MyImeProtocol::Ibus as u32;
pub const MY_IME_PROTOCOL_TEST: u32 = MyImeProtocol::Test as u32;

/// Modifier bitmask constants synchronized 1:1 with `protocol::Modifiers`.
pub const MY_IME_MOD_SHIFT: u32 = 1 << 0;
pub const MY_IME_MOD_CTRL: u32 = 1 << 1;
pub const MY_IME_MOD_ALT: u32 = 1 << 2;
pub const MY_IME_MOD_SUPER: u32 = 1 << 3;
pub const MY_IME_MOD_CAPS_LOCK: u32 = 1 << 4;
pub const MY_IME_MOD_ALT_GR: u32 = 1 << 5;
pub const MY_IME_MOD_LEVEL5: u32 = 1 << 6;

/// Opaque client handle owning a synchronous `client_sdk::InputClient`.
pub struct MyImeClient {
    inner: InputClient,
}

/// Atomic key/flush response returned across the C ABI.
///
/// Non-NULL `commit` and `preedit` strings are UTF-8, NUL-terminated, and owned
/// by the caller; release them with [`my_ime_key_response_free`].
#[repr(C)]
#[derive(Debug)]
pub struct MyImeKeyResponse {
    pub handled: bool,
    pub commit: *mut c_char,
    pub preedit: *mut c_char,
}

impl MyImeKeyResponse {
    pub const fn fail_open() -> Self {
        Self {
            handled: false,
            commit: ptr::null_mut(),
            preedit: ptr::null_mut(),
        }
    }

    fn from_key_response(resp: KeyResponse) -> Self {
        Self {
            handled: resp.handled,
            commit: resp.commit.map_or(ptr::null_mut(), string_to_c_ptr),
            preedit: resp.preedit.map_or(ptr::null_mut(), string_to_c_ptr),
        }
    }
}

fn protocol_from_u32(protocol: u32) -> Option<ProtocolKind> {
    match protocol {
        MY_IME_PROTOCOL_WAYLAND => Some(ProtocolKind::Wayland),
        MY_IME_PROTOCOL_GTK => Some(ProtocolKind::Gtk),
        MY_IME_PROTOCOL_QT => Some(ProtocolKind::Qt),
        MY_IME_PROTOCOL_XIM => Some(ProtocolKind::Xim),
        MY_IME_PROTOCOL_IBUS => Some(ProtocolKind::Ibus),
        MY_IME_PROTOCOL_TEST => Some(ProtocolKind::Test),
        _ => None,
    }
}

fn string_to_c_ptr(text: String) -> *mut c_char {
    match CString::new(text) {
        Ok(cstr) => cstr.into_raw(),
        Err(nul_err) => {
            // Strip any interior NUL bytes so CString creation never panics across FFI.
            let sanitized: Vec<u8> = nul_err
                .into_vec()
                .into_iter()
                .filter(|&b| b != 0)
                .collect();
            match CString::new(sanitized) {
                Ok(cstr) => cstr.into_raw(),
                Err(_) => ptr::null_mut(),
            }
        }
    }
}

/// Creates a new `MyImeClient` using the default daemon socket directory.
///
/// Returns `NULL` if `protocol` is unknown or if an internal panic occurs.
#[no_mangle]
pub extern "C" fn my_ime_client_new(protocol: u32) -> *mut MyImeClient {
    catch_unwind(AssertUnwindSafe(|| {
        let Some(kind) = protocol_from_u32(protocol) else {
            return ptr::null_mut();
        };
        Box::into_raw(Box::new(MyImeClient {
            inner: InputClient::new(kind),
        }))
    }))
    .unwrap_or(ptr::null_mut())
}

/// Creates a new `MyImeClient` targeting an explicit daemon `socket_dir`
/// (primarily for isolated tests).
///
/// Returns `NULL` if `protocol` is unknown, `socket_dir` is `NULL` or empty,
/// or if an internal panic occurs.
///
/// # Safety
/// If `socket_dir` is non-NULL, it must point to a valid NUL-terminated C string
/// readable for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn my_ime_client_new_with_socket_dir(
    protocol: u32,
    socket_dir: *const c_char,
) -> *mut MyImeClient {
    catch_unwind(AssertUnwindSafe(|| {
        if socket_dir.is_null() {
            return ptr::null_mut();
        }
        let Some(kind) = protocol_from_u32(protocol) else {
            return ptr::null_mut();
        };
        // SAFETY: Caller guarantees `socket_dir` is a valid NUL-terminated C string
        // when non-NULL; we verified non-NULL above.
        let bytes = unsafe { CStr::from_ptr(socket_dir) }.to_bytes();
        if bytes.is_empty() {
            return ptr::null_mut();
        }
        let path = PathBuf::from(OsStr::from_bytes(bytes));
        Box::into_raw(Box::new(MyImeClient {
            inner: InputClient::with_socket_dir(path, kind),
        }))
    }))
    .unwrap_or(ptr::null_mut())
}

/// Frees a `MyImeClient` created by [`my_ime_client_new`] or
/// [`my_ime_client_new_with_socket_dir`]. Passing `NULL` is a safe no-op.
///
/// # Safety
/// If `client` is non-NULL, it must be a live pointer previously returned by
/// `my_ime_client_new*` and must not be freed more than once or used afterwards.
#[no_mangle]
pub unsafe extern "C" fn my_ime_client_free(client: *mut MyImeClient) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if client.is_null() {
            return;
        }
        // SAFETY: Caller guarantees `client` was allocated via `Box::into_raw`
        // in `my_ime_client_new*` and has not been freed yet.
        let boxed = unsafe { Box::from_raw(client) };
        drop(boxed);
    }));
}

/// Returns `true` if `client` currently holds an active connection to the daemon.
/// Returns `false` on `NULL`, disconnect, or panic.
///
/// # Safety
/// If `client` is non-NULL, it must point to a valid, live `MyImeClient` with
/// no concurrent mutable access for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn my_ime_client_is_connected(client: *const MyImeClient) -> bool {
    catch_unwind(AssertUnwindSafe(|| {
        if client.is_null() {
            return false;
        }
        // SAFETY: Caller guarantees `client` is a valid, live `MyImeClient` pointer
        // with no concurrent mutable access for this call.
        let handle = unsafe { &*client };
        handle.inner.is_connected()
    }))
    .unwrap_or(false)
}

/// Notifies the daemon that the input context gained focus. `NULL` is a no-op.
///
/// # Safety
/// If `client` is non-NULL, it must point to a valid, exclusively accessed `MyImeClient`.
#[no_mangle]
pub unsafe extern "C" fn my_ime_client_focus_in(client: *mut MyImeClient) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if client.is_null() {
            return;
        }
        // SAFETY: Caller guarantees `client` is a valid, live `MyImeClient` pointer
        // with exclusive access for this call.
        let handle = unsafe { &mut *client };
        let _ = handle.inner.focus_in();
    }));
}

/// Notifies the daemon that the input context lost focus and returns any flushed
/// commit/preedit update. Returns Fail-Open on `NULL`, disconnect, or panic.
///
/// # Safety
/// If `client` is non-NULL, it must point to a valid, exclusively accessed `MyImeClient`.
#[no_mangle]
pub unsafe extern "C" fn my_ime_client_focus_out(client: *mut MyImeClient) -> MyImeKeyResponse {
    catch_unwind(AssertUnwindSafe(|| {
        if client.is_null() {
            return MyImeKeyResponse::fail_open();
        }
        // SAFETY: Caller guarantees `client` is a valid, live `MyImeClient` pointer
        // with exclusive access for this call.
        let handle = unsafe { &mut *client };
        MyImeKeyResponse::from_key_response(handle.inner.focus_out())
    }))
    .unwrap_or_else(|_| MyImeKeyResponse::fail_open())
}

/// Resets the input context composition state and returns any flushed commit/preedit
/// update. Returns Fail-Open on `NULL`, disconnect, or panic.
///
/// # Safety
/// If `client` is non-NULL, it must point to a valid, exclusively accessed `MyImeClient`.
#[no_mangle]
pub unsafe extern "C" fn my_ime_client_reset(client: *mut MyImeClient) -> MyImeKeyResponse {
    catch_unwind(AssertUnwindSafe(|| {
        if client.is_null() {
            return MyImeKeyResponse::fail_open();
        }
        // SAFETY: Caller guarantees `client` is a valid, live `MyImeClient` pointer
        // with exclusive access for this call.
        let handle = unsafe { &mut *client };
        MyImeKeyResponse::from_key_response(handle.inner.reset())
    }))
    .unwrap_or_else(|_| MyImeKeyResponse::fail_open())
}

/// Forwards a key event to the daemon and returns the atomic composition response.
/// Returns Fail-Open (`handled: false, commit: NULL, preedit: NULL`) on `NULL`,
/// disconnect, timeout, or panic.
///
/// # Safety
/// If `client` is non-NULL, it must point to a valid, exclusively accessed `MyImeClient`.
#[no_mangle]
pub unsafe extern "C" fn my_ime_client_key_event(
    client: *mut MyImeClient,
    keycode: u32,
    keysym: u32,
    modifiers: u32,
    pressed: bool,
) -> MyImeKeyResponse {
    catch_unwind(AssertUnwindSafe(|| {
        if client.is_null() {
            return MyImeKeyResponse::fail_open();
        }
        // SAFETY: Caller guarantees `client` is a valid, live `MyImeClient` pointer
        // with exclusive access for this call.
        let handle = unsafe { &mut *client };
        let mods = Modifiers::from_bits_truncate(modifiers);
        let resp = handle.inner.key_event(keycode, keysym, mods, pressed);
        MyImeKeyResponse::from_key_response(resp)
    }))
    .unwrap_or_else(|_| MyImeKeyResponse::fail_open())
}

/// Updates the cursor rectangle reported to the daemon. `NULL` is a no-op.
///
/// # Safety
/// If `client` is non-NULL, it must point to a valid, exclusively accessed `MyImeClient`.
#[no_mangle]
pub unsafe extern "C" fn my_ime_client_set_cursor_rect(
    client: *mut MyImeClient,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if client.is_null() {
            return;
        }
        // SAFETY: Caller guarantees `client` is a valid, live `MyImeClient` pointer
        // with exclusive access for this call.
        let handle = unsafe { &mut *client };
        let _ = handle.inner.set_cursor_rect(x, y, w, h);
    }));
}

/// Frees the heap-allocated `commit` and `preedit` C strings inside `resp` and
/// resets both pointers to `NULL`. Safe to call with `NULL` or multiple times.
///
/// # Safety
/// If `resp` is non-NULL, it must point to a valid `MyImeKeyResponse` whose non-NULL
/// string fields were produced by this library and have not been freed externally.
#[no_mangle]
pub unsafe extern "C" fn my_ime_key_response_free(resp: *mut MyImeKeyResponse) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if resp.is_null() {
            return;
        }
        // SAFETY: Caller guarantees `resp` points to a valid `MyImeKeyResponse`
        // with exclusive access for this call.
        let resp = unsafe { &mut *resp };
        if !resp.commit.is_null() {
            // SAFETY: `resp.commit` was created via `CString::into_raw` in `string_to_c_ptr`
            // and is nulled immediately below to prevent double-free.
            let _ = unsafe { CString::from_raw(resp.commit) };
            resp.commit = ptr::null_mut();
        }
        if !resp.preedit.is_null() {
            // SAFETY: `resp.preedit` was created via `CString::into_raw` in `string_to_c_ptr`
            // and is nulled immediately below to prevent double-free.
            let _ = unsafe { CString::from_raw(resp.preedit) };
            resp.preedit = ptr::null_mut();
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_constants_match_protocol_modifiers_exactly() {
        assert_eq!(MY_IME_MOD_SHIFT, Modifiers::SHIFT.bits());
        assert_eq!(MY_IME_MOD_CTRL, Modifiers::CTRL.bits());
        assert_eq!(MY_IME_MOD_ALT, Modifiers::ALT.bits());
        assert_eq!(MY_IME_MOD_SUPER, Modifiers::SUPER.bits());
        assert_eq!(MY_IME_MOD_CAPS_LOCK, Modifiers::CAPS_LOCK.bits());
        assert_eq!(MY_IME_MOD_ALT_GR, Modifiers::ALT_GR.bits());
        assert_eq!(MY_IME_MOD_LEVEL5, Modifiers::LEVEL5.bits());
        assert_eq!(
            MY_IME_MOD_SHIFT
                | MY_IME_MOD_CTRL
                | MY_IME_MOD_ALT
                | MY_IME_MOD_SUPER
                | MY_IME_MOD_CAPS_LOCK
                | MY_IME_MOD_ALT_GR
                | MY_IME_MOD_LEVEL5,
            Modifiers::all().bits()
        );
    }

    #[test]
    fn protocol_constants_map_all_variants_and_reject_invalid() {
        assert_eq!(
            protocol_from_u32(MY_IME_PROTOCOL_WAYLAND),
            Some(ProtocolKind::Wayland)
        );
        assert_eq!(
            protocol_from_u32(MY_IME_PROTOCOL_GTK),
            Some(ProtocolKind::Gtk)
        );
        assert_eq!(
            protocol_from_u32(MY_IME_PROTOCOL_QT),
            Some(ProtocolKind::Qt)
        );
        assert_eq!(
            protocol_from_u32(MY_IME_PROTOCOL_XIM),
            Some(ProtocolKind::Xim)
        );
        assert_eq!(
            protocol_from_u32(MY_IME_PROTOCOL_IBUS),
            Some(ProtocolKind::Ibus)
        );
        assert_eq!(
            protocol_from_u32(MY_IME_PROTOCOL_TEST),
            Some(ProtocolKind::Test)
        );
        assert_eq!(protocol_from_u32(99), None);
    }

    #[test]
    fn string_to_c_ptr_sanitizes_interior_nul_without_panicking() {
        let ptr = string_to_c_ptr("가\0나".to_string());
        assert!(!ptr.is_null());
        // SAFETY: `ptr` was just allocated by `string_to_c_ptr` via `CString::into_raw`.
        let recovered = unsafe { CString::from_raw(ptr) };
        assert_eq!(recovered.to_str().ok(), Some("가나"));
    }

    #[test]
    fn is_connected_tracks_null_disconnected_connected_and_fail_open() {
        use std::io::BufReader;
        use std::os::unix::net::UnixListener;
        use std::time::{SystemTime, UNIX_EPOCH};

        use protocol::{read_ndjson, write_ndjson, InputRequest, InputResponse};

        // 1. NULL pointer returns false safely.
        assert!(!unsafe { my_ime_client_is_connected(ptr::null()) });

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "my-ime-ffi-conn-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp socket dir");
        let dir_cstr = CString::new(dir.as_os_str().as_bytes()).expect("dir cstr");

        // 2. Fresh client with no daemon listening is disconnected.
        let client = unsafe {
            my_ime_client_new_with_socket_dir(MY_IME_PROTOCOL_GTK, dir_cstr.as_ptr())
        };
        assert!(!client.is_null());
        assert!(!unsafe { my_ime_client_is_connected(client) });

        // 3. Spin up a minimal mock daemon answering CreateContext + FocusIn, then dropping on KeyEvent.
        let sock_path = dir.join("input.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind mock input.sock");
        let sock_path_for_server = sock_path.clone();
        let server = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                drop(listener);
                let _ = std::fs::remove_file(&sock_path_for_server);
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut writer = stream;
                while let Ok(Some(req)) = read_ndjson::<_, InputRequest>(&mut reader) {
                    match req {
                        InputRequest::CreateContext { .. } => {
                            let _ = write_ndjson(&mut writer, &InputResponse::ContextCreated { id: 1 });
                        }
                        InputRequest::FocusIn { .. } => {
                            let _ = write_ndjson(&mut writer, &InputResponse::Ok);
                        }
                        InputRequest::KeyEvent { .. } => {
                            // Drop connection without replying to simulate daemon crash.
                            break;
                        }
                        _ => {}
                    }
                }
            }
        });

        unsafe { my_ime_client_focus_in(client) };
        assert!(unsafe { my_ime_client_is_connected(client) });

        // 4. Next key_event hits EOF -> Fail-Open and marks disconnected.
        let mut resp = unsafe { my_ime_client_key_event(client, 19, b'r' as u32, 0, true) };
        assert!(!resp.handled);
        assert!(resp.commit.is_null());
        assert!(resp.preedit.is_null());
        unsafe { my_ime_key_response_free(&mut resp) };
        assert!(!unsafe { my_ime_client_is_connected(client) });

        unsafe { my_ime_client_free(client) };
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
