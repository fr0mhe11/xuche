# Modular Korean IME Architecture (`xuche`)

## 1. Core Philosophy & Operational Principles
- **Thin Client Frontends (1 Protocol = 1 Independent Module):** Protocol frontends MUST stay as thin as possible—ZERO Hangul, mode, toggle-key, or input-policy logic, and ZERO duplicated policy heuristics across modules.
  - **What belongs in a frontend (protocol/toolkit boundary ONLY):**
    1. Event translation (evdev/XKB keycode, keysym, modifiers, cursor rect, password/PIN `content_type` bypass).
    2. Applying atomic `commit`/`preedit` responses and protocol-specific Fail-Open preedit clearing (e.g., Wayland v1/v2 `preedit_string`, IBus `HidePreedit`, GTK signals, Qt `QInputMethodEvent`, XIM sync queues).
    3. Normalizing toolkit/protocol artifacts that distort the physical key stream (e.g., dropping synthetic auto-repeat `KeyRelease` in Qt6 `isAutoRepeat()` and X11 identical-timestamp `Release+Press` pairs in XIM) so `engine` sees clean physical Press/Repeat/Release semantics.
  - **Module independence:** Keep each protocol/DE target decoupled (`frontend-ibus` for non-GNOME standalone IBus vs `frontend-ibus-engine` for GNOME's native `ibus-daemon`) rather than coupling distinct protocol lifecycles to share minor wire boilerplate.
- **Central Daemon & Engine (`daemon` + `engine`):** Single source of truth owning `ContextManager`, pure-Rust `HangulEngine` instances, configuration, IPC servers, and **all cross-frontend input policies** (Hangul composition, `Global`/`PerContext` mode sync, `toggle_modifier_on_release`, and held toggle-key repeat suppression).
  - **Placement Rule:** If a rule or fix applies across 2+ frontends, implement it once in `engine`, `daemon`, or `client-sdk`—NEVER copy-paste policy logic into each frontend.
  - **Single-Threaded Runtime & Future Dictionaries:** `xuche-daemon` runs on a single-threaded Tokio event loop (`flavor = "current_thread"`) to avoid cross-thread wakeup jitter and idle worker stacks. Never run heavy blocking disk parsing or network/ML work directly on the event loop; when adding Hanja/Emoji/symbol dictionaries later, pre-compile them into static Rust tables via `build.rs` (matching `kime`) or use read-only `mmap` so lookups stay microsecond-scale and non-blocking.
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
  - `crates/config`: TOML config schema & loader (toggle keys, Hangul/Latin layouts, `Global` vs `PerContext` mode).
  - `crates/engine`: Pure, deterministic Hangul automaton (zero OS/socket deps; Dubeolsik + additional layouts).
  - `crates/daemon`: Central async server (`tokio` `current_thread`) owning `ContextManager`, `input.sock`, and `events.sock`.
  - `crates/client-sdk`: Pure `std` synchronous client library (zero async runtime; 50ms Fail-Open timeout, lazy auto-reconnect, output subscriber).
  - `crates/client-sdk-ffi`: Pure `std` C-ABI shared library (`libxuche_client.so` + `include/xuche_client.h`, `catch_unwind`-safe).
  - `crates/cli`: Unified management CLI (`xuche`) for daemon lifecycle, config hot-reload, diagnostics, and watching.
  - `crates/output-cli`: Pure `std` terminal event monitor.
  - `crates/frontend-wayland`: Wayland thin client (`zwp_input_method_v1` KDE KWin + `zwp_input_method_v2` + `zwp_virtual_keyboard_v1` wlroots).
  - `crates/frontend-ibus`: Standalone IBus D-Bus server (`org.freedesktop.portal.IBus` + `org.freedesktop.IBus`) for X11 DEs, KDE/wlroots, XWayland, and Flatpak environments without `ibus-daemon`.
  - `crates/frontend-xim`: Pure sync X11/XWayland XIM 1.0 server (`xim` + `x11rb`) with per-IC `XIM_SYNC_REPLY` flow control.
  - `crates/frontend-ibus-engine`: Official IBus Engine adapter (`org.freedesktop.IBus.Factory` + `Engine`) running under GNOME's native `ibus-daemon` (avoids GNOME split-brain).
- **Decoupled Toolkit Plugins (`frontends/` — outside Cargo workspace to avoid GTK/Qt header & ABI coupling):**
  - `frontends/gtk`: Thin C GTK3 (`im-xuche.so`) & GTK4 (`libim-xuche.so`) IM modules linking `libxuche_client.so` (`GTK_IM_MODULE=xuche`; see `frontends/gtk/test-local.sh`).
  - `frontends/qt`: Thin C++ Qt6 `QPlatformInputContext` plugin linking `libxuche_client.so` (`QT_IM_MODULE=xuche`, `QT_IM_MODULES=xuche`; see `frontends/qt/test-local.sh`).
- **Companion Apps & Engineering Docs (`apps/`, `docs/`):**
  - `apps/settings`: GTK4/Libadwaita GUI settings app (`xuche-settings`) with live config hot-reload (standalone Python/PyGObject app outside Cargo workspace to avoid GTK4/Libadwaita Rust build coupling).
  - `docs/`: `SESSION_AND_PACKAGING.md` (routing policy, init-agnostic contract, Flake/PPA/OBS layout), `PARITY_AUDIT.md` (6×6 frontend parity matrix), `INTERACTION_AUDIT.md`, `GNOME_WAYLAND_FINDINGS.md`, `WAYLAND_V2_FINDINGS.md`, `CHROMIUM_X11_FINDINGS.md`, `XIM_FINDINGS.md`.

## 3. IPC & Protocol Contract (`crates/protocol`)
- **Two Separate Unix Domain Sockets** (under `$XDG_RUNTIME_DIR/xuche/`, mode `0700`, owner-only to prevent keystroke eavesdropping):
  1. `input.sock`: Synchronous Request-Response for protocol frontends (target `< 0.5ms`, strict ordering).
  2. `events.sock`: Non-blocking Fire-and-Forget Pub/Sub broadcast for Output Receivers. Slow/dead subscribers MUST NEVER block typing.
- **Framing:** NDJSON wrapped behind `protocol::codec` helpers.
- **Core Types:**
  - `ProtocolKind`: `Wayland | Gtk | Qt | Xim | Ibus` (shared by `frontend-ibus` & `frontend-ibus-engine`) `| Test`
  - `InputMode`: `Latin | Hangul`
  - `Modifiers` (bitflags): `SHIFT | CTRL | ALT | SUPER | CAPS_LOCK | ALT_GR | LEVEL5`
  - `InputRequest`: `CreateContext`, `DestroyContext`, `FocusIn`, `FocusOut`, `Reset`, `KeyEvent`, `SetCursorRect`, plus control-plane `Status`, `ReloadConfig`, `Shutdown`
  - `KeyResponse` (atomic): `{ handled: bool, commit: Option<String>, preedit: Option<String> }`
  - `OutputEvent`: `ModeChanged`, `PreeditChanged`, `CandidatesChanged`, `CursorRectChanged`, `FocusChanged`

## 4. Non-Negotiable Engine & Resilience Rules
- **Fail-Open:** Disconnected or `>50ms` timeout on `input.sock` MUST immediately return `KeyResponse::bypass()` (`handled: false`) and lazily reconnect. On transparent reconnect, `client-sdk` injects `preedit: Some("")` if the daemon response has `preedit: None` to prevent ghost underlines; each frontend also clears stale preedit using its protocol's native mechanism on disconnect.
- **Shortcut & Non-Hangul Keys:**
  - Key release (`pressed: false`): bypass (`handled: false`), except completing a solo modifier release toggle (`toggle_modifier_on_release`, still returning `handled: false` for Press/Release symmetry).
  - Configured toggle keys (`Hangul`, `Alt_R`, `Shift+Space`): flush preedit, toggle `InputMode`, return `handled: true`. `engine` tracks held non-modifier toggle keys (`held_toggle_key`) so repeated `Press` events while held return `handled: true` without oscillating mode until physical `Release` (or another key/`Reset`/`FocusOut`).
  - Modifier shortcuts (`CTRL`/`ALT`/`SUPER`, excluding toggle keys): flush `commit` + `preedit("")`, ALWAYS return `handled: false` (Bypass).
  - Non-composable keys while composing (`Return`, `Space`, `Tab`, `Escape`, arrows, punctuation): flush `commit` + `preedit("")`, return `handled: false`.
  - `BackSpace` in Hangul mode: jamo-by-jamo decomposition (`handled: true`); empty preedit -> `handled: false`.
- **Multi-Context Isolation:** Preedit is strictly per-`ContextId`. `InputMode` supports `Global` or `PerContext`.
- **FocusOut / Reset & Sensitive Fields:** `Reset` clears active preedit; `FocusOut` flushes/clears per-context composition without leaking into the next window. Password/PIN fields are bypassed directly in the frontend (with `Reset` if previously composing) without forwarding keystrokes to `daemon`.

## 5. Frontend Routing & Session Environment Variables
See [docs/SESSION_AND_PACKAGING.md](docs/SESSION_AND_PACKAGING.md) for the full routing matrix, init-system-agnostic contract (`0%` `libsystemd`), and Flake/PPA/OBS installation paths. Frontends are split by wire protocol/broker lifecycle, **not** X11 vs XWayland (both share `frontend-xim` and `frontend-ibus`):
- **KDE / wlroots Wayland Default (`fcitx5`-style — recommended):**
  - `XMODIFIERS=@im=xuche` *(optional Qt6 fallback: `QT_IM_MODULES="wayland;xuche;ibus"`)*. Leave `GTK_IM_MODULE` and `QT_IM_MODULE` unset so native Wayland apps use compositor `text-input` via `frontend-wayland` (`scripts/xuche-kde.desktop` on KWin `v1`, `zwp_input_method_v2` on wlroots), XWayland/legacy X11 apps use `frontend-xim`, and Flatpak apps use `frontend-ibus` (`org.freedesktop.portal.IBus`).
- **Wayland Power-User Opt-In / X11 Default (`kime`-style direct `.so`):**
  - `XMODIFIERS=@im=xuche`, `GTK_IM_MODULE=xuche`, `QT_IM_MODULE=xuche`, `QT_IM_MODULES=xuche`
  - Default on **X11** sessions and intentionally supported as an opt-in on **Wayland** for users who prefer direct `frontends/gtk` + `frontends/qt` (`libxuche_client.so` → `input.sock`) over compositor `text-input`. Also run `frontend-ibus` alongside native plugins for sandboxed Flatpak apps. For uninstalled local builds, see `frontends/{gtk,qt}/test-local.sh`.
- **GNOME Wayland (`frontend-ibus-engine`):**
  - Runs under GNOME's native `ibus-daemon` (`ibus engine xuche`); do not set `GTK_IM_MODULE`/`QT_IM_MODULE` globally.

## 6. Milestones
- **M0 (Brain) ✅:** `protocol` + `config` + `engine`
- **M1 (Heart & Nerves) ✅:** `daemon` + `client-sdk` + `output-cli`
- **M2 (Wayland) ✅:** `frontend-wayland` (KWin v1 + wlroots v2)
- **M3 (IBus Server) ✅:** `frontend-ibus` (0 lines changed in `daemon`/`engine`)
- **M4 (Full Protocol Coverage & Parity) ✅:**
  - **M4.1 ✅:** `frontend-xim` (X11/XWayland XIM 1.0 + `XIM_SYNC_REPLY` flow control)
  - **M4.2 ✅:** `client-sdk-ffi` (C-ABI `libxuche_client.so` + `xuche_client.h`)
  - **M4.3a ✅:** `frontends/gtk` (GTK3 + GTK4 C thin modules, `GTK_IM_MODULE=xuche`)
  - **M4.3b ✅:** `frontends/qt` (Qt6 C++ thin module, `QT_IM_MODULE=xuche` / `QT_IM_MODULES=xuche`)
  - **M4.4 ✅:** `frontend-ibus-engine` (GNOME official `ibus-daemon` Engine adapter)
  - **M4.5 ✅:** 6×6 Protocol Parity Audit (`docs/PARITY_AUDIT.md`), `crates/cli` (`xuche`), `apps/settings` (`xuche-settings`)
- **M5 (Next — QoL & Output Receivers):** Wayland `input_popup_surface` HUD & candidate window, GNOME popup/kimpanel, X11 popup, tray icon, packaging/install targets for native GTK/Qt plugins, optional lightweight launcher/D-Bus activation.
