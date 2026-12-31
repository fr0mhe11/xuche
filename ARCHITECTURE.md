# Modular Korean IME Architecture (`my-ime`)

## 1. Core Philosophy & Operational Principles
- **Thin Client Frontends (1 Protocol = 1 Module):** Protocol frontends contain ZERO Hangul logic. They only translate OS/toolkit events to IPC requests and apply atomic `commit`/`preedit` responses via `client-sdk` (Rust) or `client-sdk-ffi` (C/C++).
- **Central Daemon (`daemon`):** Single source of truth owning `ContextManager`, pure-Rust Hangul engine instances, configuration, and IPC servers.
- **Modular Output Receivers (`output-*`):** Decoupled UI/QoL subscribers consuming `events.sock`:
  - Wayland cursor popups: `input_popup_surface` sharing the `frontend-wayland` connection.
  - GNOME / X11 cursor popups: native IBus lookup/aux text (via `frontend-ibus-engine`), `output-gnome-kimpanel`, or `output-x11-popup`.
  - Common QoL: `output-cli`, `output-tray`, Waybar, etc.
  - Clipboard history (if added later): strictly an independent external/QoL module—NEVER inside `daemon` or `engine`.
- **3 Operational Principles:**
  1. **Additive + Legacy Preservation:** New protocol versions add new thin modules without breaking legacy modules or modifying `daemon`/`engine`.
  2. **On-Demand Footprint:** GTK/Qt plugins load per-app (0MB idle); IBus activates via D-Bus or GNOME `ibus-daemon`; session frontends run only for the active display protocol.
  3. **Init-Agnostic:** Pure POSIX + Unix Domain Sockets (`0%` `libsystemd` dependency).
- **Reference Codebase:** `./reference/kime` is READ-ONLY reference for Hangul rules and toolkit/protocol quirks.

## 2. Repository Layout & Dependency DAG
No circular dependencies allowed:
- **Rust Cargo Workspace (`crates/`):**
  - `crates/protocol`: IPC message schemas, XKB keysym/evdev keycode types, `Modifiers` bitflags, socket path helpers.
  - `crates/config`: TOML config schema & loader (toggle keys, layout, `Global` vs `PerContext` mode).
  - `crates/engine`: Pure, deterministic Hangul automaton (zero OS/socket deps).
  - `crates/daemon`: Central async server (`tokio`) owning `ContextManager`, `input.sock`, and `events.sock`.
  - `crates/client-sdk`: Pure `std` synchronous client library (zero async runtime; 50ms Fail-Open timeout, lazy auto-reconnect, output subscriber).
  - `crates/client-sdk-ffi`: Pure `std` C-ABI shared library (`libmy_ime_client.so` + `include/my_ime_client.h`, `catch_unwind`-safe).
  - `crates/output-cli`: Pure `std` terminal event monitor.
  - `crates/frontend-wayland`: Wayland thin client (`zwp_input_method_v1` KDE KWin + `zwp_input_method_v2` + `zwp_virtual_keyboard_v1` wlroots).
  - `crates/frontend-ibus`: Standalone IBus D-Bus server (`org.freedesktop.portal.IBus` + `org.freedesktop.IBus`) for KDE/wlroots/Flatpak environments without `ibus-daemon`.
  - `crates/frontend-xim`: Pure sync X11/XWayland XIM server (`xim` + `x11rb`).
  - `crates/frontend-ibus-engine` *(M4.4)*: Official IBus Engine plugin (`org.freedesktop.IBus.Factory` + `Engine`) running cleanly under GNOME's native `ibus-daemon` (avoids GNOME split-brain).
- **Decoupled Toolkit Plugins (`frontends/` — outside Cargo workspace to avoid GTK/Qt header & ABI coupling):**
  - `frontends/gtk` *(M4.3a)*: Thin C GTK3 (`im-my-ime.so`) & GTK4 (`libim-my-ime.so`) IM modules linking `libmy_ime_client.so`.
  - `frontends/qt` *(M4.3b)*: Thin C++ Qt6 (optional Qt5) `QPlatformInputContext` plugin linking `libmy_ime_client.so`.

## 3. IPC & Protocol Contract (`crates/protocol`)
- **Two Separate Unix Domain Sockets** (under `$XDG_RUNTIME_DIR/my-ime/`):
  1. `input.sock`: Synchronous Request-Response for protocol frontends (target `< 0.5ms`, strict ordering).
  2. `events.sock`: Non-blocking Fire-and-Forget Pub/Sub broadcast for Output Receivers. Slow/dead subscribers MUST NEVER block typing.
- **Framing:** NDJSON wrapped behind `protocol::codec` helpers.
- **Core Types:**
  - `ProtocolKind`: `Wayland | Gtk | Qt | Xim | Ibus | Test`
  - `InputMode`: `Latin | Hangul`
  - `Modifiers` (bitflags): `SHIFT | CTRL | ALT | SUPER | CAPS_LOCK`
  - `InputRequest`: `CreateContext`, `DestroyContext`, `FocusIn`, `FocusOut`, `Reset`, `KeyEvent`, `SetCursorRect`
  - `KeyResponse` (atomic): `{ handled: bool, commit: Option<String>, preedit: Option<String> }`
  - `OutputEvent`: `ModeChanged`, `PreeditChanged`, `CandidatesChanged`, `CursorRectChanged`, `FocusChanged`

## 4. Non-Negotiable Engine & Resilience Rules
- **Fail-Open:** Disconnected or `>50ms` timeout on `input.sock` MUST immediately return `KeyResponse::bypass()` (`handled: false`) and lazily reconnect.
- **Shortcut & Non-Hangul Keys:**
  - Key release (`pressed: false`): bypass (`handled: false`).
  - Configured toggle keys (`Hangul`, `Alt_R`, `Shift+Space`): flush preedit, toggle `InputMode`, return `handled: true`.
  - Modifier shortcuts (`CTRL`/`ALT`/`SUPER`, excluding toggle keys): flush `commit` + `preedit("")`, ALWAYS return `handled: false` (Bypass).
  - Non-composable keys while composing (`Return`, `Space`, `Tab`, `Escape`, arrows, punctuation): flush `commit` + `preedit("")`, return `handled: false`.
  - `BackSpace` in Hangul mode: jamo-by-jamo decomposition (`handled: true`); empty preedit -> `handled: false`.
- **Multi-Context Isolation:** Preedit is strictly per-`ContextId`. `InputMode` supports `Global` or `PerContext`.

## 5. Milestones
- **M0 (Brain) ✅:** `protocol` + `config` + `engine`
- **M1 (Heart & Nerves) ✅:** `daemon` + `client-sdk` + `output-cli`
- **M2 (Wayland) ✅:** `frontend-wayland` (KWin v1 + wlroots v2)
- **M3 (IBus Server) ✅:** `frontend-ibus` (0 lines changed in `daemon`/`engine`)
- **M4 (Full Protocol Skeleton):**
  - **M4.1 ✅:** `frontend-xim` (X11/XWayland)
  - **M4.2 ✅:** `client-sdk-ffi` (C-ABI `libmy_ime_client.so` + `my_ime_client.h`)
  - **M4.3a (Next):** `frontends/gtk` (GTK3 + GTK4 C thin modules)
  - **M4.3b:** `frontends/qt` (Qt6 C++ thin module)
  - **M4.4:** `frontend-ibus-engine` (GNOME official IBus Engine adapter)
- **M5 (QoL & Output Receivers):** Wayland `input_popup_surface` HUD & candidate window, GNOME popup/kimpanel, X11 popup, tray icon, optional lightweight launcher/D-Bus activation.
