//! Pure IPC message schemas, keysym constants, and NDJSON framing helpers.

pub mod codec;
pub mod keycode;
pub mod keysym;
pub mod paths;

use bitflags::bitflags;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use codec::{decode_ndjson, encode_ndjson, read_ndjson, write_ndjson};

/// Unique identifier for an input context owned by the central daemon.
pub type ContextId = u64;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("JSON serialization/deserialization failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error during framing: {0}")]
    Io(#[from] std::io::Error),
    #[error("received empty NDJSON frame")]
    EmptyFrame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolKind {
    Wayland,
    Ibus,
    Gtk,
    Qt,
    Xim,
    Test,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputMode {
    #[default]
    Latin,
    Hangul,
}

impl InputMode {
    pub const fn toggle(self) -> Self {
        match self {
            Self::Latin => Self::Hangul,
            Self::Hangul => Self::Latin,
        }
    }
}

bitflags! {
    /// Active keyboard modifiers accompanying a key event.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct Modifiers: u32 {
        const SHIFT     = 1 << 0;
        const CTRL      = 1 << 1;
        const ALT       = 1 << 2;
        const SUPER     = 1 << 3;
        const CAPS_LOCK = 1 << 4;
        const ALT_GR    = 1 << 5;
        const LEVEL5    = 1 << 6;
    }
}

impl Modifiers {
    /// Returns true if any shortcut or alternate-level modifier (`CTRL`, `ALT`,
    /// `SUPER`, `ALT_GR`, or `LEVEL5`) is held.
    pub const fn has_shortcut(self) -> bool {
        self.intersects(
            Self::CTRL
                .union(Self::ALT)
                .union(Self::SUPER)
                .union(Self::ALT_GR)
                .union(Self::LEVEL5),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputRequest {
    CreateContext {
        protocol: ProtocolKind,
    },
    DestroyContext {
        id: ContextId,
    },
    FocusIn {
        id: ContextId,
    },
    FocusOut {
        id: ContextId,
    },
    Reset {
        id: ContextId,
    },
    KeyEvent {
        id: ContextId,
        keycode: u32,
        keysym: u32,
        modifiers: Modifiers,
        pressed: bool,
    },
    SetCursorRect {
        id: ContextId,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    },
    /// Control-plane query returning live daemon PID, layout, mode, and context count.
    Status,
    /// Control-plane request to hot-reload `config.toml` across all active contexts.
    ReloadConfig,
    /// Control-plane request asking the daemon to perform a graceful shutdown.
    Shutdown,
}

/// Atomic response for a key/flush operation, supporting simultaneous commit
/// and new preedit (e.g., 도깨비불: `간` + `ㅏ` -> `commit: Some("가"), preedit: Some("나")`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyResponse {
    /// `false` means the frontend must forward/bypass the key to the application.
    pub handled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// `Some("")` clears the preedit; `None` leaves it unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preedit: Option<String>,
}

impl KeyResponse {
    pub const fn bypass() -> Self {
        Self {
            handled: false,
            commit: None,
            preedit: None,
        }
    }

    pub const fn handled() -> Self {
        Self {
            handled: true,
            commit: None,
            preedit: None,
        }
    }

    pub fn flush_and_bypass(committed: String) -> Self {
        Self {
            handled: false,
            commit: Some(committed),
            preedit: Some(String::new()),
        }
    }

    pub fn flush_and_handle(committed: String) -> Self {
        Self {
            handled: true,
            commit: Some(committed),
            preedit: Some(String::new()),
        }
    }

    pub fn commit_only(committed: String) -> Self {
        Self {
            handled: true,
            commit: Some(committed),
            preedit: None,
        }
    }
}

/// Snapshot of the running daemon's live state returned by `InputRequest::Status`
/// and `InputRequest::ReloadConfig`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    pub layout: String,
    pub mode: InputMode,
    pub mode_scope: String,
    pub flexible_compose_order: bool,
    #[serde(default)]
    pub compose_choseong_ssang: bool,
    pub active_contexts: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputResponse {
    Ok,
    ContextCreated { id: ContextId },
    Key(KeyResponse),
    Status(DaemonStatus),
    Error { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputEvent {
    ModeChanged {
        mode: InputMode,
    },
    PreeditChanged {
        text: String,
    },
    CandidatesChanged {
        items: Vec<String>,
        selected: usize,
        visible: bool,
    },
    CursorRectChanged {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    },
    FocusChanged {
        active: bool,
    },
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn ndjson_roundtrip_input_request_key_event() {
        let req = InputRequest::KeyEvent {
            id: 42,
            keycode: 38,
            keysym: b'k' as u32,
            modifiers: Modifiers::SHIFT | Modifiers::CTRL,
            pressed: true,
        };
        let encoded = encode_ndjson(&req).expect("encode");
        assert!(encoded.ends_with('\n'));
        assert_eq!(encoded.matches('\n').count(), 1);
        let decoded: InputRequest = decode_ndjson(&encoded).expect("decode");
        assert_eq!(decoded, req);
    }

    #[test]
    fn ndjson_roundtrip_key_response_and_output_event() {
        let resp = InputResponse::Key(KeyResponse {
            handled: true,
            commit: Some("가".to_string()),
            preedit: Some("나".to_string()),
        });
        let encoded = encode_ndjson(&resp).expect("encode");
        let decoded: InputResponse = decode_ndjson(&encoded).expect("decode");
        assert_eq!(decoded, resp);

        let evt = OutputEvent::CandidatesChanged {
            items: vec!["漢字".to_string(), "韓字".to_string()],
            selected: 0,
            visible: true,
        };
        let encoded_evt = encode_ndjson(&evt).expect("encode");
        let decoded_evt: OutputEvent = decode_ndjson(&encoded_evt).expect("decode");
        assert_eq!(decoded_evt, evt);
    }

    #[test]
    fn ndjson_stream_read_write_and_eof() {
        let mut buf = Vec::new();
        let req1 = InputRequest::CreateContext {
            protocol: ProtocolKind::Wayland,
        };
        let req2 = InputRequest::FocusOut { id: 1 };
        write_ndjson(&mut buf, &req1).expect("write 1");
        write_ndjson(&mut buf, &req2).expect("write 2");

        let mut cursor = Cursor::new(buf);
        assert_eq!(
            read_ndjson::<_, InputRequest>(&mut cursor).expect("read 1"),
            Some(req1)
        );
        assert_eq!(
            read_ndjson::<_, InputRequest>(&mut cursor).expect("read 2"),
            Some(req2)
        );
        assert_eq!(
            read_ndjson::<_, InputRequest>(&mut cursor).expect("eof"),
            None
        );
    }

    #[test]
    fn ndjson_rejects_empty_frame() {
        let err = decode_ndjson::<InputRequest>("   \n").unwrap_err();
        assert!(matches!(
            err,
            ProtocolError::Json(_) | ProtocolError::EmptyFrame
        ));
        let err_empty = decode_ndjson::<InputRequest>("\r\n").unwrap_err();
        assert!(matches!(err_empty, ProtocolError::EmptyFrame));
    }

    #[test]
    fn modifiers_shortcut_detection() {
        assert!(!Modifiers::empty().has_shortcut());
        assert!(!Modifiers::SHIFT.has_shortcut());
        assert!(!Modifiers::CAPS_LOCK.has_shortcut());
        assert!(Modifiers::CTRL.has_shortcut());
        assert!(Modifiers::ALT.has_shortcut());
        assert!(Modifiers::SUPER.has_shortcut());
        assert!(Modifiers::ALT_GR.has_shortcut());
        assert!(Modifiers::LEVEL5.has_shortcut());
        assert!((Modifiers::SHIFT | Modifiers::CTRL).has_shortcut());
        assert!((Modifiers::SHIFT | Modifiers::ALT_GR).has_shortcut());
    }

    #[test]
    fn keysym_is_modifier_covers_level3_level5_and_mode_switch() {
        assert!(keysym::is_modifier(keysym::ISO_LEVEL3_SHIFT));
        assert!(keysym::is_modifier(keysym::ISO_LEVEL3_LATCH));
        assert!(keysym::is_modifier(keysym::ISO_LEVEL3_LOCK));
        assert!(keysym::is_modifier(keysym::ISO_LEVEL5_SHIFT));
        assert!(keysym::is_modifier(keysym::ISO_LEVEL5_LATCH));
        assert!(keysym::is_modifier(keysym::ISO_LEVEL5_LOCK));
        assert!(keysym::is_modifier(keysym::MODE_SWITCH));
        assert!(!keysym::is_modifier(keysym::SPACE));
        assert!(!keysym::is_modifier(b'a' as u32));
    }
}
