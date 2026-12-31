//! End-to-end FFI integration tests covering NULL safety, Fail-Open without a daemon,
//! live Hangul composition (`가`, `간`, `가나`), FocusOut/Reset flush, and response cleanup.

use std::ffi::{CStr, CString};
use std::fs;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};

use config::Config;
use my_ime_client::{
    my_ime_client_focus_in, my_ime_client_focus_out, my_ime_client_free, my_ime_client_key_event,
    my_ime_client_new, my_ime_client_new_with_socket_dir, my_ime_client_reset,
    my_ime_client_set_cursor_rect, my_ime_key_response_free, MyImeKeyResponse, MY_IME_MOD_SHIFT,
    MY_IME_PROTOCOL_GTK, MY_IME_PROTOCOL_TEST,
};
use protocol::keysym;

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);

fn temp_socket_dir(label: &str) -> PathBuf {
    let id = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "my-ime-ffi-test-{}-{}-{}",
        std::process::id(),
        id,
        label
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp socket dir");
    dir
}

fn c_ptr_to_opt_str(p: *mut std::ffi::c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: `p` is a non-NULL UTF-8 C string returned by `my_ime_client_*`
    // and remains valid until `my_ime_key_response_free`.
    let s = unsafe { CStr::from_ptr(p) }
        .to_str()
        .expect("valid UTF-8 from FFI")
        .to_string();
    Some(s)
}

#[test]
fn null_pointers_and_invalid_args_are_safe_fail_open() {
    // Invalid protocol and NULL/empty socket_dir return NULL.
    assert!(my_ime_client_new(999).is_null());
    // SAFETY: Passing NULL and empty C string is explicitly supported by the FFI contract.
    unsafe {
        assert!(my_ime_client_new_with_socket_dir(MY_IME_PROTOCOL_GTK, ptr::null()).is_null());
        let empty = CString::new("").expect("empty cstr");
        assert!(my_ime_client_new_with_socket_dir(MY_IME_PROTOCOL_GTK, empty.as_ptr()).is_null());

        my_ime_client_free(ptr::null_mut());
        my_ime_client_focus_in(ptr::null_mut());
        my_ime_client_set_cursor_rect(ptr::null_mut(), 10, 20, 1, 16);
        my_ime_key_response_free(ptr::null_mut());

        let mut r1 = my_ime_client_key_event(ptr::null_mut(), 0, b'r' as u32, 0, true);
        assert!(!r1.handled);
        assert!(r1.commit.is_null());
        assert!(r1.preedit.is_null());
        my_ime_key_response_free(&mut r1);

        let mut r2 = my_ime_client_focus_out(ptr::null_mut());
        assert!(!r2.handled);
        assert!(r2.commit.is_null());
        assert!(r2.preedit.is_null());
        my_ime_key_response_free(&mut r2);

        let mut r3 = my_ime_client_reset(ptr::null_mut());
        assert!(!r3.handled);
        assert!(r3.commit.is_null());
        assert!(r3.preedit.is_null());
        my_ime_key_response_free(&mut r3);
    }
}

#[test]
fn disconnected_daemon_returns_fail_open_without_panicking() {
    let dir = temp_socket_dir("no-daemon");
    let c_dir = CString::new(dir.to_string_lossy().as_bytes()).expect("cstr socket dir");

    // SAFETY: `c_dir` is a valid NUL-terminated string; returned handle is freed below.
    unsafe {
        let client = my_ime_client_new_with_socket_dir(MY_IME_PROTOCOL_TEST, c_dir.as_ptr());
        assert!(!client.is_null());

        my_ime_client_focus_in(client);
        my_ime_client_set_cursor_rect(client, 100, 200, 2, 18);

        let mut resp = my_ime_client_key_event(client, 19, b'r' as u32, 0, true);
        assert!(!resp.handled);
        assert!(resp.commit.is_null());
        assert!(resp.preedit.is_null());
        my_ime_key_response_free(&mut resp);

        let mut out = my_ime_client_focus_out(client);
        assert!(!out.handled);
        assert!(out.commit.is_null());
        assert!(out.preedit.is_null());
        my_ime_key_response_free(&mut out);

        my_ime_client_free(client);
    }

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_daemon_hangul_composition_flush_and_response_free() {
    let dir = temp_socket_dir("live-daemon");
    let running = daemon::start_server(&dir, Config::default()).expect("start temp daemon");
    let c_dir = CString::new(dir.to_string_lossy().as_bytes()).expect("cstr socket dir");

    let join = tokio::task::spawn_blocking(move || {
        // SAFETY: All FFI pointers originate from `my_ime_client_*` and are freed cleanly.
        unsafe {
            let client = my_ime_client_new_with_socket_dir(MY_IME_PROTOCOL_GTK, c_dir.as_ptr());
            assert!(!client.is_null());

            my_ime_client_focus_in(client);
            my_ime_client_set_cursor_rect(client, 40, 80, 1, 20);

            // Toggle to Hangul via Shift+Space.
            let mut toggle =
                my_ime_client_key_event(client, 57, keysym::SPACE, MY_IME_MOD_SHIFT, true);
            assert!(toggle.handled);
            my_ime_key_response_free(&mut toggle);

            // Type "r" -> preedit "ㄱ".
            let mut r1 = my_ime_client_key_event(client, 19, b'r' as u32, 0, true);
            assert!(r1.handled);
            assert_eq!(c_ptr_to_opt_str(r1.commit), None);
            assert_eq!(c_ptr_to_opt_str(r1.preedit).as_deref(), Some("ㄱ"));
            my_ime_key_response_free(&mut r1);
            assert!(r1.commit.is_null());
            assert!(r1.preedit.is_null());
            // Calling free a second time on already-NULLed response is safe.
            my_ime_key_response_free(&mut r1);

            // Type "k" -> preedit "가".
            let mut r2 = my_ime_client_key_event(client, 37, b'k' as u32, 0, true);
            assert!(r2.handled);
            assert_eq!(c_ptr_to_opt_str(r2.commit), None);
            assert_eq!(c_ptr_to_opt_str(r2.preedit).as_deref(), Some("가"));
            my_ime_key_response_free(&mut r2);

            // Type "s" -> preedit "간".
            let mut r3 = my_ime_client_key_event(client, 31, b's' as u32, 0, true);
            assert!(r3.handled);
            assert_eq!(c_ptr_to_opt_str(r3.commit), None);
            assert_eq!(c_ptr_to_opt_str(r3.preedit).as_deref(), Some("간"));
            my_ime_key_response_free(&mut r3);

            // Type "k" (도깨비불) -> commit "가", preedit "나".
            let mut r4 = my_ime_client_key_event(client, 37, b'k' as u32, 0, true);
            assert!(r4.handled);
            assert_eq!(c_ptr_to_opt_str(r4.commit).as_deref(), Some("가"));
            assert_eq!(c_ptr_to_opt_str(r4.preedit).as_deref(), Some("나"));
            my_ime_key_response_free(&mut r4);
            assert!(r4.commit.is_null());
            assert!(r4.preedit.is_null());

            // FocusOut flushes "나" and clears preedit "".
            let mut out: MyImeKeyResponse = my_ime_client_focus_out(client);
            assert_eq!(c_ptr_to_opt_str(out.commit).as_deref(), Some("나"));
            assert_eq!(c_ptr_to_opt_str(out.preedit).as_deref(), Some(""));
            my_ime_key_response_free(&mut out);
            assert!(out.commit.is_null());
            assert!(out.preedit.is_null());

            // FocusIn + type "g" ("ㅎ") + "k" ("하"), then Reset flushes "하".
            my_ime_client_focus_in(client);
            let mut r5 = my_ime_client_key_event(client, 34, b'g' as u32, 0, true);
            assert!(r5.handled);
            my_ime_key_response_free(&mut r5);

            let mut r6 = my_ime_client_key_event(client, 37, b'k' as u32, 0, true);
            assert!(r6.handled);
            assert_eq!(c_ptr_to_opt_str(r6.preedit).as_deref(), Some("하"));
            my_ime_key_response_free(&mut r6);

            let mut reset = my_ime_client_reset(client);
            assert_eq!(c_ptr_to_opt_str(reset.commit).as_deref(), Some("하"));
            assert_eq!(c_ptr_to_opt_str(reset.preedit).as_deref(), Some(""));
            my_ime_key_response_free(&mut reset);
            assert!(reset.commit.is_null());
            assert!(reset.preedit.is_null());

            my_ime_client_free(client);
        }
    });

    join.await.expect("FFI blocking test task panicked");
    running.shutdown().await;
    let _ = fs::remove_dir_all(&dir);
}
