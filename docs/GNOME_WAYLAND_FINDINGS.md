# GNOME Wayland IME Engineering Findings (`mutter-51` / `gnome-shell-51` / `zwp_text_input_v3`)

> Empirical investigation & fixes for Korean Hangul input (`frontend-ibus-engine`) across Chromium, Electron (Antigravity), and Flatpak Zen (Firefox) on GNOME 51 Wayland (`mutter-51.2`, `gnome-shell-51.2`, `ibus-1.5.35`, `ibus-hangul-1.5.5`).

---

## 1. Executive Summary

| Symptom | Affected Upstream IMEs | Root Cause | Verified Solution in `my-ime` |
|---|---|---|---|
| **1. `ㄱㄱ` shows only `ㄱ` until `Space` is pressed** (Chromium / Electron) | `fcitx5`, `ibus-hangul`, `my-ime` (pre-fix) | Mutter coalesces `Commit("ㄱ") + UpdatePreedit("ㄱ")` inside one `ProcessKeyEvent` into **1** `zwp_text_input_v3.done()`; Chromium/Electron (`ZwpTextInputWrapperV3`) drops the identical 2nd `"ㄱ"` | Defer identical `UpdatePreedit` past `ProcessKeyEvent` return; flush on client `SetSurroundingText`/`SetCursorLocation` ack (**1–4ms**, 16ms fallback) → splits into **2 `done()`** frames |
| **2. Address/search bar flicker on `ㄱㄴㄷ` & `Space`** (Flatpak Zen / Firefox) | `my-ime` (debug / unbatched), occasionally `ibus-hangul`; **not** `fcitx5` | Slow per-signal `.await` serialization (~220µs), pre-commit clear, or trailing `HidePreeditText` during `ProcessKeyEvent` splits Mutter's output into multiple `done()` frames | Pre-marshal `zbus::Message` batch under a single `EngineInner` lock (release build: **13–20µs** gap) + `CommitText` before `UpdatePreeditText("", 0, false, 0)` without trailing `HidePreeditText` → **1 atomic `done()`** |
| **3. Holding `BackSpace` on `"ㅌㅌㅌㅌㅌ가"` stalls after `ㅏ → ㄱ`** | `fcitx5`, `my-ime` (pre-fix) | Once `ProcessKeyEvent` transitions `handled: true → false` mid-hold, Mutter drops remaining compositor-driven repeat ticks instead of forwarding via `wl_keyboard` | `ConsumedRepeatTracker` detects `handled: true → false` repeat ticks and emits balanced `ForwardKeyEvent(PRESS)` + `ForwardKeyEvent(RELEASE)` (raw evdev keycode + `IBUS_FORWARD_MASK` loop guard) |

---

## 2. How GNOME Shell 51 & Mutter Bridge IBus to Wayland Clients

Extracted from `/usr/lib64/gnome-shell/libshell-51.so` (`/org/gnome/shell/misc/inputMethod.js`):

1. GNOME Shell creates an IBus input context with `set_client_commit_preedit(true)` and connects to `commit-text`, `update-preedit-text-with-mode`, `hide-preedit-text`, and `forward-key-event`.
2. Capabilities advertised to IBus engines:
   - `caps=0x9` (`PREEDIT_TEXT | FOCUS`) when no surrounding text is available.
   - `caps=0x29` (`PREEDIT_TEXT | FOCUS | SURROUNDING_TEXT`) for Wayland `zwp_text_input_v3` clients (Chromium, Electron, Flatpak Zen).
3. Key events are dispatched asynchronously via `process_key_event_async(keyval, keycode - 8, state)` and finalized in `this.notify_key_event(event, retval)`.
4. `forward-key-event` handler (`_onForwardKeyEvent`) converts IBus evdev keycodes back to XKB keycodes by adding **`+ 8`** itself (`this.forward_key(keyval, keycode + 8, ...)`).
5. Mutter's `zwp_text_input_v3` backend batches `commit_string` + `preedit_string` calls occurring within the same main-loop turn into a single `zwp_text_input_v3.done(serial)` transaction.

---

## 3. Finding 1: Identical Preedit Repeat (`ㄱ` + `ㄱ`) Drop in Chromium / Electron

### Observed Behavior
- Typing `ㄱ` then `ㄱ` in Chromium or Electron (Antigravity) displayed only `ㄱ` until `Space` was pressed, at which point `ㄱㄱ ` suddenly appeared.
- Live testing confirmed **`fcitx5` and `ibus-hangul` both suffer from the exact same bug on GNOME 51 Wayland**.

### Wire-Level Root Cause
When an IBus engine sends `CommitText("ㄱ")` and `UpdatePreeditText("ㄱ", 1, true, 1)` inside the same `ProcessKeyEvent` (fast enough for Mutter to coalesce), Mutter emits **one** `zwp_text_input_v3.done()`:

```text
zwp_text_input_v3#63.preedit_string(nil, 0, 0)
zwp_text_input_v3#63.commit_string("ㄱ")
zwp_text_input_v3#63.preedit_string("ㄱ", 3, 3)
zwp_text_input_v3#63.done(3)
```

Because `preedit_string("ㄱ")` overwrites `preedit_string(nil)` inside the same double-buffered batch and equals the previous preedit string (`"ㄱ"`), Chromium/Electron's `ZwpTextInputWrapperV3::OnDone()` drops the identical new preedit.

### What Did **Not** Work (Important Negative Findings)
1. **Reordering signals inside `ProcessKeyEvent`** (`UpdatePreedit("", 0, false, 1)` + `HidePreedit` before `CommitText`, or `ibus-hangul`'s `UpdatePreedit("", 0, false, 0)` before `CommitText`):
   - Failed in release builds (15µs batch) because Mutter still coalesced all 4 signals into 1 `done()`.
   - Only appeared to work accidentally in early debug builds because unbatched debug `.await` serialization (~250µs per signal, ~1ms total) happened to cross a Mutter main-loop boundary.
2. **D-Bus `org.freedesktop.DBus.Peer.Ping` barrier (`FlushBarrier`)**:
   - Measured `dt=316–452µs`, still failed. `Peer.Ping` only synchronizes `engine ↔ ibus-daemon`, not `ibus-daemon ↔ gnome-shell/Mutter`.

### Verified Fix (Event-Driven `done()` Split)
Scope strictly to `commit.is_some() && prev_preedit == Some(new_preedit)` (`!new_preedit.is_empty()`):

1. Inside `ProcessKeyEvent`, emit only `[Commit(text), UpdatePreedit("", 0, false, IBUS_ENGINE_PREEDIT_CLEAR)]` and return `Ok(true)`.
   - Mutter immediately flushes **`done #1`** (`preedit_string(nil) + commit_string("ㄱ") + done`).
   - Chromium/Electron commits `"ㄱ"`, clears its preedit to `""`, and sends `set_surrounding_text` / `set_cursor_rectangle` + `commit()` back to Mutter.
2. Store the pre-serialized `UpdatePreedit(text, char_len, true, IBUS_ENGINE_PREEDIT_COMMIT)` as `DeferredPreedit` with a monotonic generation counter.
3. Flush it immediately on the engine's **`SetSurroundingText`** or **`SetCursorLocation`** callback:
   - Measured live in `MY_IME_DEBUG=1` traces: **`SetSurroundingText` fires in 1–4ms** (even during 30ms key-hold repeats, flushing every single tick cleanly).
   - Mutter flushes **`done #2`** (`preedit_string("ㄱ", 3, 3) + done`) against a clean empty preedit → Chromium/Electron renders `ㄱㄱ` immediately.
4. Keep a bounded **16ms (1-frame)** async tokio fallback (`DEFERRED_PREEDIT_FALLBACK`) for clients that do not emit surrounding/cursor updates (e.g. `caps=0x9` terminals).
5. **Lifecycle edge cases handled:**
   - Benign `KeyRelease` (`commit == None && preedit == None`) does **not** cancel `deferred_preedit`.
   - Rapid subsequent `KeyPress` (e.g. `ㄱ` + `ㄱ` + `ㅏ` within <3ms) cancels stale `deferred_preedit` while keeping `last_preedit = None`, so the daemon's `"가"` renders cleanly.
   - `Reset` (still focused) while `deferred_preedit` is pending explicitly emits `Commit(deferred.text)` since `ibus-daemon` has not cached it yet.

---

## 4. Finding 2: Flatpak Zen (Firefox) Search Bar Flicker

### Comparative Wire Measurements (`dbus-monitor` + `WAYLAND_DEBUG=1`)

| IME | `ㄱ → ㄴ` Inter-Signal Gap | `Space` Flush Inter-Signal Gap | `HidePreeditText` in `ProcessKeyEvent`? | Zen URL Bar Flicker |
|---|---|---|---|---|
| `fcitx5` | **26µs** (`Commit → UpdatePreedit`) | **17µs** (`Commit → UpdatePreedit("", false, 0)`) | No | None |
| `ibus-hangul` | **12µs** (`UpdatePreedit("") → Commit → UpdatePreedit`) | **205µs** (`Commit → UpdatePreedit("", false, 0)`) | No | Occasional on `Space` |
| `my-ime` (debug, per-signal `.await`) | **219µs** | **288µs** (+ extra `HidePreeditText`) | Yes | Noticeable vanish/reflow |
| **`my-ime` (release, pre-marshaled batch)** | **13–20µs** | **14µs** | No | **None** |

### Verified Fix
1. Consolidate per-engine mutable state (`client`, `last_preedit`, `consumed_repeat`, `deferred_preedit`) under a single `AsyncMutex<EngineInner>` for strict FIFO ordering.
2. Pre-serialize all `zbus::Message` wire frames (`build_action_messages`) **before** calling `conn.send(...)` on the first signal.
3. For normal syllable transitions (`ㄱ → ㄴ`) and flushes (`Space`/`BackSpace`), send `CommitText` first, then `UpdatePreeditText` (clear uses `mode = IBUS_ENGINE_PREEDIT_CLEAR (0)`, **no** trailing `HidePreeditText` during `ProcessKeyEvent`).
4. Keep `HidePreeditText` strictly for lifecycle silent resets (`Reset`, `FocusOut`, `Disable`) and fail-open clears.
5. Always benchmark and run the **release** binary (`target/release/my-ime-ibus-engine`).

---

## 5. Finding 3: BackSpace Hold Repeat Stall (`"ㅌㅌㅌㅌㅌ가"`)

### Root Cause
When `"ㅌㅌㅌㅌㅌ가"` (`가` composing) is active and `BackSpace` is held:
1. Initial `BackSpace` press (`+0ms`) decomposes `가 → ㄱ` (`handled=true`).
2. Because the initial physical press was consumed by the IME, Mutter does not start client-side `wl_keyboard` repeat; instead Mutter drives compositor-side repeat ticks into `ProcessKeyEvent` (`+500ms` delay, `30ms` interval).
3. Tick 1 (`+500ms`) decomposes `ㄱ → ""` (`handled=true`).
4. Tick 2 (`+530ms`) sees empty preedit and returns `handled=false`, but Mutter drops those unhandled repeat ticks instead of delivering `BackSpace` to the client → deletion stalls after `ㅏ → ㄱ`.

### Verified Fix
- `ConsumedRepeatTracker` records `(keycode, keyval)` whenever a `Press` returns `handled=true` and clears it on `Release`, another key, or focus/reset.
- When a repeat `Press` of the tracked key transitions to `handled=false`, the engine emits a balanced `ForwardKeyEvent(PRESS)` + `ForwardKeyEvent(RELEASE)` pair with:
  - Raw evdev `keycode` unchanged (because GNOME Shell `_onForwardKeyEvent` adds `+ 8`).
  - `IBUS_FORWARD_MASK (1 << 25)` set in `state` (and guarded at `ProcessKeyEvent` entry to prevent feedback loops).
  - Returns `Ok(true)` so Mutter does not leak an unmatched press or leave a stuck key.

---

## 6. Architecture & Additional Findings

- **GNOME isolation:** All three GNOME/Mutter workarounds live strictly inside `crates/frontend-ibus-engine`. `crates/frontend-ibus` (non-GNOME standalone IBus server) only received safe `last_preedit` tracking and `MY_IME_DEBUG` tracing; `crates/engine` and `crates/daemon` required **zero changes**.
- **Layout field (`"default"`):** Setting `IBusEngineDesc` layout to `"default"` (matching `ibus-hangul`) avoids harmless XWayland `setxkbmap` warnings when activating `my-ime` on Wayland.
- **Opt-in tracing (`MY_IME_DEBUG=1`):** Zero-overhead tracing (`MY_IME_LOG=stderr` or file path) with monotonic `+ms` timestamps, microsecond `dt`, action/deferred summaries, and automatic redaction for `PASSWORD(5)`/`PIN(6)` fields.
