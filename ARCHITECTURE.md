# Modular Korean IME Architecture (`my-ime`)

## 1. Core Philosophy
- **Thin Client Frontends (1 Protocol = 1 Module):** Protocol frontends (`wayland`, `gtk`, `qt`, `xim`) contain ZERO Hangul logic. They only translate OS/toolkit events to IPC requests and apply returned `commit`/`preedit` actions.
- **Central Daemon (`daemon`):** Single source of truth owning `ContextManager`, Hangul engine instances, configuration, and IPC servers.
- **Modular Output Receivers (`output-*`):** Decoupled UI/QoL subscribers consuming daemon state broadcasts:
  - Wayland cursor popups: rendered via `input_popup_surface` inside/sharing the `frontend-wayland` connection.
  - GNOME / X11 cursor popups: separate `output-gnome-kimpanel` (D-Bus) or `output-x11-popup` modules.
  - Common QoL: `output-cli`, `output-tray`, Waybar, etc.
  - Clipboard history (if added later): strictly an independent external/QoL module—NEVER inside `daemon` or `engine`.
- **Reference Codebase:** `./reference/kime` is READ-ONLY reference for Hangul 2-bulsik rules and Wayland/toolkit quirks.

## 2. Workspace Layout & Dependency DAG
No circular dependencies allowed:
- `crates/protocol`: Pure IPC message schemas, XKB keysym/evdev keycode types, `Modifiers` bitflags. Minimal deps (`serde`, `serde_json`, `bitflags`).
- `crates/config`: TOML config schema & loader (toggle keys, Hangul layout, `Global` vs `PerContext` mode). Depends on `protocol`.
- `crates/engine`: Pure, deterministic Hangul automaton (zero OS/socket deps, 100% unit-testable). Depends on `protocol`, `config`.
- `crates/daemon`: Central server owning `ContextManager` + two Unix sockets. Depends on `protocol`, `config`, `engine`.
- `crates/client-sdk`: Shared thin-client library (socket framing, 50ms timeout Fail-Open, lazy auto-reconnect, output subscriber; later exposes `extern "C"` C-ABI for GTK/Qt). Depends on `protocol`.
- `crates/output-cli`: Terminal subscriber for debugging & integration testing. Depends on `client-sdk`.
- `crates/frontend-wayland`: First real protocol module (`zwp_input_method_v1` for KDE KWin, `zwp_input_method_v2` for wlroots/Hyprland/Sway). Depends on `client-sdk`.

## 3. IPC & Protocol Contract (`crates/protocol`)
- **Two Separate Unix Domain Sockets** (under `$XDG_RUNTIME_DIR/my-ime/`):
  1. `input.sock`: Synchronous Request-Response for protocol frontends (target latency `< 0.5ms`, strict ordering).
  2. `events.sock`: Non-blocking Fire-and-Forget Pub/Sub broadcast for Output Receivers. Slow or dead subscribers MUST NEVER block typing.
- **Framing:** NDJSON (newline-delimited JSON) wrapped behind `protocol` encode/decode helpers so transport format can be swapped later without touching callers.
- **Core Types:**
  - `ProtocolKind`: `Wayland | Gtk | Qt | Xim | Test`
  - `InputMode`: `Latin | Hangul`
  - `Modifiers` (bitflags): `SHIFT | CTRL | ALT | SUPER | CAPS_LOCK`
  - `InputRequest`:
    - `CreateContext { protocol: ProtocolKind }` -> `InputResponse::ContextCreated { id: u64 }`
    - `DestroyContext { id: u64 }` -> `InputResponse::Ok`
    - `FocusIn { id: u64 }` -> `InputResponse::Ok`
    - `FocusOut { id: u64 }` -> `InputResponse::Key(KeyResponse)` (flushes active preedit)
    - `Reset { id: u64 }` -> `InputResponse::Key(KeyResponse)` (flushes active preedit)
    - `KeyEvent { id: u64, keycode: u32, keysym: u32, modifiers: Modifiers, pressed: bool }` -> `InputResponse::Key(KeyResponse)`
    - `SetCursorRect { id: u64, x: i32, y: i32, w: i32, h: i32 }` -> `InputResponse::Ok`
  - `KeyResponse` (atomic—supports simultaneous commit + new preedit, e.g., `간` + `ㅏ` -> `commit: Some("가"), preedit: Some("나")`):
    - `handled: bool` (`false` = Bypass key to app)
    - `commit: Option<String>`
    - `preedit: Option<String>` (`Some("")` = clear preedit, `None` = unchanged)
  - `OutputEvent`:
    - `ModeChanged { mode: InputMode }`
    - `PreeditChanged { text: String }`
    - `CandidatesChanged { items: Vec<String>, selected: usize, visible: bool }`
    - `CursorRectChanged { x: i32, y: i32, w: i32, h: i32 }`
    - `FocusChanged { active: bool }`

## 4. Non-Negotiable Engine & Resilience Rules
- **Fail-Open (Client SDK):** If `input.sock` is disconnected or exceeds `50ms` timeout, frontends MUST immediately return `KeyResponse::bypass()` (`handled: false`) so raw English input never locks up, and lazily reconnect in the background.
- **Shortcut & Non-Hangul Key Handling:**
  - Key releases (`pressed: false`): bypass (`handled: false`).
  - Configured toggle keys (default: `Hangul` keysym `0xff31`, `Alt_R` `0xffea`, or `Shift+Space`): flush any active preedit (`commit` + clear `preedit`), toggle `InputMode`, return `handled: true`.
  - Modifier shortcuts (`CTRL`, `ALT`, `SUPER`, excluding configured toggle keys—e.g. `Ctrl+C`, `Ctrl+V`, `Ctrl+A`): if preedit is non-empty, flush `commit = Some(preedit)` + `preedit = Some("")`, and ALWAYS return `handled: false` (Bypass).
  - Non-composable keys while preedit is non-empty (`Return`, `Space`, `Tab`, `Escape`, arrows, punctuation): flush `commit` + clear `preedit`, return `handled: false` (Bypass).
  - `BackSpace` in Hangul mode: if preedit is non-empty, decompose jamo-by-jamo (`닭` -> `달` -> `다` -> `ㄷ` -> `""`) with `handled: true`; if preedit is empty, return `handled: false` (Bypass).
- **Multi-Context Isolation:** Preedit buffer is strictly per-`ContextId`. `InputMode` supports `Global` (default) or `PerContext` via config.

## 5. Skeleton-First Milestones (NO QoL until M3 passes)
- **M0 (Brain):** `protocol` + `config` + `engine` with 30+ unit tests (2-bulsik, 도깨비불, 겹받침, jamo backspace, toggle, shortcut commit+bypass).
- **M1 (Heart & Nerves):** `daemon` + `client-sdk` + `output-cli` with multi-context tests, FocusOut flush, Fail-Open + auto-reconnect tests, `< 1ms` round-trip check.
- **M2 (First Real Frontend):** `frontend-wayland` (typing only, no popups yet) verified in real apps.
- **M3 (Modularity Proof):** Add 2nd frontend (`frontend-xim` or `frontend-gtk`) with ZERO changes to `daemon`.
- **M4 (QoL Layer):** Wayland `input_popup_surface` macOS-style HUD, candidate window, GNOME `kimpanel`, tray icon.
