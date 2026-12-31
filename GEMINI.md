# `my-ime` Project & GNOME Wayland Engineering Guide (`GEMINI.md`)

## 1. Architecture & Strict Module Boundaries
See [ARCHITECTURE.md](ARCHITECTURE.md) for the full layout and IPC schema.
- **Thin Client ↔ Central Daemon ↔ Output Receiver:**
  - `crates/engine` & `crates/daemon`: Single source of truth for Hangul composition, mode sync, toggle keys, and cross-frontend input policy. Do **not** add compositor/toolkit workarounds here.
  - `crates/frontend-ibus-engine`: **GNOME Wayland native `ibus-daemon` engine adapter** (`org.freedesktop.IBus.Factory` + `Engine`). All GNOME Shell (`inputMethod.js`) / Mutter (`zwp_text_input_v3`) workarounds live strictly here.
  - `crates/frontend-ibus`: Standalone IBus D-Bus server for non-GNOME DEs (KDE/wlroots/Flatpak). **Never** leak GNOME-only workarounds (`ForwardKeyEvent` repeat forwarding, post-`ProcessKeyEvent` deferred preedit) into `frontend-ibus`.
- **Safety & Code Rules:**
  - Zero `unwrap()`/`expect()` in daemon or frontend runtime paths (a panic breaks keyboard input).
  - Never modify `./reference/kime` (read-only reference), `/usr`, or `/etc`.
  - Run single-crate checks during iteration (`cargo check -q -p <crate>`, `cargo test -q -p <crate>`) and full workspace verification (`cargo clippy --workspace --all-targets`, `cargo test -q --workspace`) at completion.

---

## 2. GNOME Wayland (`frontend-ibus-engine`) Core Invariants — DO NOT REGRESS

All four behaviors below were proven via live GNOME Shell 51 (`inputMethod.js`), `ibus-daemon` D-Bus wire traces, and `WAYLAND_DEBUG=1` (`zwp_text_input_v3`) captures across Chromium, Electron (Antigravity), and Flatpak Zen (Firefox).

### 2.1 Identical Preedit Repeat (`ㄱ` + `ㄱ`) on Chromium / Electron
- **Root Cause:** On GNOME Wayland, Mutter coalesces all `CommitText` + `UpdatePreeditText` signals sent inside a single `ProcessKeyEvent` into **one** `zwp_text_input_v3.done()` (`preedit(nil) + commit("ㄱ") + preedit("ㄱ") + done`). Chromium/Electron (`ZwpTextInputWrapperV3`) drops the second identical `"ㄱ"` until `Space` is pressed (even `fcitx5` and `ibus-hangul` suffer from this on GNOME).
- **Verified Fix (`crates/frontend-ibus-engine/src/ibus_types.rs`, `engine.rs`):**
  - Only when `commit.is_some()` **and** `prev_preedit == Some(new_preedit)` (`!new_preedit.is_empty()`):
    1. Emit `[Commit(text), UpdatePreedit("", 0, false, IBUS_ENGINE_PREEDIT_CLEAR)]` synchronously before `ProcessKeyEvent` returns → Mutter flushes **`done #1`** (commits first `"ㄱ"`, clears client preedit).
    2. Defer the new identical `UpdatePreedit(text, char_len, true, IBUS_ENGINE_PREEDIT_COMMIT)` until after `ProcessKeyEvent` returns.
    3. Flush the deferred preedit immediately on the client's **`SetSurroundingText`** or **`SetCursorLocation`** ack (~1–4ms, event-driven) → Mutter flushes **`done #2`** (renders second `"ㄱ"` immediately).
    4. Keep a bounded **16ms (1-frame)** async tokio fallback (`DEFERRED_PREEDIT_FALLBACK`) for clients that do not emit cursor/surrounding updates (e.g. `caps=0x9` terminals).
- **Do NOT:**
  - Do **not** cancel `deferred_preedit` on benign `KeyRelease` (`commit == None && preedit == None`).
  - Do **not** replace this with `org.freedesktop.DBus.Peer.Ping` (it only syncs `engine ↔ ibus-daemon`, not `ibus-daemon ↔ gnome-shell/Mutter`).
  - On `Reset` (still focused) while `deferred_preedit` is pending, commit it explicitly because `ibus-daemon` does not yet cache it for `client_commit_preedit`.

### 2.2 Zero Flicker in Firefox / Flatpak Zen Address Bar (`ㄱㄴㄷ`, `Space`)
- **Root Cause:** Emitting `UpdatePreedit("")`/`HidePreeditText` *before* `CommitText`, emitting an extra `HidePreeditText` on `ProcessKeyEvent` flushes, or slow per-signal `.await` serialization (~220µs in debug builds) splits Mutter's output into multiple `zwp_text_input_v3.done()` frames, causing Zen's URL bar to blank/reflow for a frame.
- **Verified Fix (`crates/frontend-ibus-engine/src/bus.rs`, `ibus_types.rs`, `engine.rs`):**
  - Run on `#[tokio::main(flavor = "current_thread")]` with `#[interface(..., spawn = false)]` and a single `AsyncMutex<EngineInner>` (strict D-Bus wire FIFO ordering, zero task-spawn reordering or `spawn_blocking` thread-hop jitter).
  - Pre-serialize all D-Bus `zbus::Message` wire frames (`build_action_messages`) and coalesce multi-signal batches into **1 single `sendmsg` syscall** via serial-tagged `WriteBatcher` (`BatchingWriteHalf`) so `CommitText → UpdatePreeditText` hit `ibus-daemon` in one `recv()` (0µs gap) and coalesce into **1 atomic `done()`**.
  - Expose `ActiveSurroundingText` (`true`), `FocusId` (`false`), and `RequireSurroundingText` (on `Enable`) so `ibus-daemon` always forwards `SetSurroundingText` (flushing deferred identical preedits in 1–4ms instead of hitting the 16ms 1-frame `FallbackTimer`).
  - For distinct transitions (`ㄱ → ㄴ`) and flushes (`Space`/`BackSpace`), send `CommitText` first, then `UpdatePreeditText` (for clear: `text=""`, `visible=false`, `mode=IBUS_ENGINE_PREEDIT_CLEAR (0)`, **no** trailing `HidePreeditText` during `ProcessKeyEvent`).
  - Keep `HidePreeditText` only on lifecycle silent resets (`Reset`/`FocusOut`/`Disable`) and fail-open clears.
  - **Important:** Always run the **release** binary (`target/release/my-ime-ibus-engine`) when evaluating flicker; debug builds inflate per-signal latency.

### 2.3 BackSpace Hold Repeat During Hangul Composition (`"ㅌㅌㅌㅌㅌ가"`)
- **Root Cause:** When the initial `BackSpace` press returns `handled=true` (decomposing `가 → ㄱ → ""`), Mutter drives compositor-side repeats into `ProcessKeyEvent`, but drops subsequent repeat ticks once `ProcessKeyEvent` transitions to `handled=false` instead of delivering them via `wl_keyboard`.
- **Verified Fix (`crates/frontend-ibus-engine/src/ibus_types.rs`, `engine.rs`):**
  - `ConsumedRepeatTracker` tracks the currently held IME-consumed key (`(keycode, keyval)`).
  - When a repeat `Press` of that key transitions `handled: true → false`, emit a balanced `ForwardKeyEvent(PRESS)` + `ForwardKeyEvent(RELEASE)` pair with `IBUS_FORWARD_MASK (1 << 25)` and return `Ok(true)` (prevents stuck-key repeat).
  - Pass the **raw evdev `keycode`** unchanged to `ForwardKeyEvent` (GNOME Shell's `_onForwardKeyEvent` adds `+ 8` itself).
  - Guard `ProcessKeyEvent` entry with `if state & IBUS_FORWARD_MASK != 0 { return Ok(false); }` to prevent feedback loops.

### 2.4 IBus Wire Contract & Focus Hygiene
- `UpdatePreeditText` MUST use exact 4-argument D-Bus signature `vubu` (`(IBusText, cursor_pos: u32, visible: bool, mode: u32)`), where `cursor_pos` is Unicode char count (`chars().count()`), **not** UTF-8 byte length.
- `ForwardKeyEvent` MUST use exact 3-argument signature `uuu`.
- `Destroy` MUST live on `org.freedesktop.IBus.Service`, not `org.freedesktop.IBus.Engine`.
- `IBusEngineDesc` layout field MUST be `"default"` (matches `ibus-hangul` and avoids XWayland `setxkbmap` warnings on Wayland).
- `ContentType` (D-Bus write-only property `(uu)` used by `ibus-daemon`) and `SetContentType`: always use the full `IBusInputPurpose` enum (`0=FREE_FORM, 5=URL, 6=EMAIL, 8=PASSWORD, 9=PIN, 10=TERMINAL`) — **only** `PASSWORD (8)` and `PIN (9)` MUST silent-reset and bypass IME (with redacted debug logs). Never bypass `URL (5)` (browser omnibox), `EMAIL (6)`, `TERMINAL (10)`, `PRIVATE (0x800)`, or IBus `0x40` (`UPPERCASE_SENTENCES`, distinct from Wayland `HiddenText = 0x40`). See [docs/PARITY_AUDIT.md](docs/PARITY_AUDIT.md) Section 4 for the full cross-protocol table.

---

## 3. Debugging & Verification Workflow

### Opt-in Debug Tracing (`MY_IME_DEBUG=1`)
Both `frontend-ibus-engine` and `frontend-ibus` support zero-overhead opt-in trace logging (enabled when `MY_IME_DEBUG` is `1`, `true`, `yes`, or `debug`):
```bash
# Build release engine (matches production latency)
cargo build --release -p daemon -p frontend-ibus-engine

# Run standalone engine with stderr or file trace logging
MY_IME_DEBUG=1 MY_IME_LOG=stderr ./target/release/my-ime-ibus-engine
# or: MY_IME_DEBUG=1 MY_IME_LOG=/tmp/my-ime-engine.log ./target/release/my-ime-ibus-engine

# Activate on GNOME ibus-daemon (ignore harmless XWayland setxkbmap warning; verify with `ibus engine`)
ibus engine my-ime || true
ibus engine
```
What to look for in traces:
- Normal syllable (`ㄱ → ㄴ`): `actions=[Commit("ㄱ"), UpdatePreedit { text: "ㄴ", cursor_pos: 1, visible: true, mode: 1 }] deferred=None`
- Identical repeat (`ㄱ + ㄱ`): `actions=[Commit("ㄱ"), UpdatePreedit { text: "", cursor_pos: 0, visible: false, mode: 0 }] deferred=Some("ㄱ")` followed 1–4ms later by `DeferredPreedit (SetSurroundingText): text="ㄱ" visible=false->true`
- BackSpace hold past empty preedit: `-> forwarded repeat (PRESS+RELEASE)`

### Protocol Wire Captures (When Diagnosing Regressions)
- **IBus private D-Bus wire:**
  ```bash
  dbus-monitor --address "$(ibus address)" "interface='org.freedesktop.IBus.Engine'"
  ```
- **Wayland `zwp_text_input_v3` (isolated Flatpak Zen profile):**
  ```bash
  WAYLAND_DEBUG=1 flatpak run --filesystem=/tmp app.zen_browser.zen \
    --no-remote --profile /tmp/zen-ime-test 2>&1 | grep --line-buffered -E "text_input|wl_keyboard"
  ```

### Standard Verification Commands
```bash
cargo clippy --workspace --all-targets
cargo test -q --workspace
cargo build --release -q -p daemon -p frontend-ibus-engine
```
### Manual Smoke Matrix (GNOME Wayland)
1. **Chromium / Electron (Antigravity):** `ㄱㄱ` displays `ㄱㄱ` immediately without pressing `Space`; `"ㅌㅌㅌㅌㅌ가"` + hold `BackSpace` deletes `ㅏ → ㄱ → ㅌㅌㅌㅌㅌ` smoothly without stalling.
2. **Flatpak Zen (Firefox) URL/search bar:** `ㄱㄴㄷ...`, `ㄱㄱ`, and `Space`/commit render with zero vanish/reflow flicker; `"ㅌㅌㅌㅌㅌ가"` + hold `BackSpace` deletes smoothly.
3. **Password fields:** Typing into password/PIN inputs bypasses Hangul composition cleanly and logs no plaintext.
