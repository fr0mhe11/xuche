# GNOME Wayland IME Engineering Findings (`mutter-51` / `gnome-shell-51` / `zwp_text_input_v3`)

> Empirical investigation & fixes for Korean Hangul input (`frontend-ibus-engine`) across Chromium, Electron (Antigravity), and Flatpak Zen (Firefox) on GNOME 51 Wayland (`mutter-51.2`, `gnome-shell-51.2`, `ibus-1.5.35`, `ibus-hangul-1.5.5`).

---

## 1. Executive Summary

| Symptom | Affected Upstream IMEs | Root Cause | Verified Solution in `xuche` |
|---|---|---|---|
| **1. `ㄱㄱ` shows only `ㄱ` until `Space` is pressed** (Chromium / Electron) | `fcitx5`, `ibus-hangul`, `xuche` (pre-fix) | Mutter coalesces `Commit("ㄱ") + UpdatePreedit("ㄱ")` inside one `ProcessKeyEvent` into **1** `zwp_text_input_v3.done()`; Chromium/Electron (`ZwpTextInputWrapperV3`) drops the identical 2nd `"ㄱ"` | Defer identical `UpdatePreedit` past `ProcessKeyEvent` return; flush on client `SetSurroundingText`/`SetCursorLocation` ack (**1–4ms**, 16ms fallback) → splits into **2 `done()`** frames |
| **2. Address/search bar flicker on `ㄱㄴㄷ`, `ㄱㄱ`, & `Space`** (Flatpak Zen / Firefox) | `xuche` (debug / unbatched), occasionally `ibus-hangul`; **not** `fcitx5` | Four compounding causes: (a) 2 separate `sendmsg` syscalls (`p50=46µs, max=289µs`) racing Mutter's `done_idle_cb` (`G_PRIORITY_DEFAULT_IDLE=200`), (b) `zbus` default `spawn = true` reordering lifecycle/key calls, (c) `spawn_blocking` thread-hop jitter (`p50=131µs, max=3.77ms`), (d) missing `ActiveSurroundingText` property causing 100% of `ㄱㄱ` deferred preedits to hit the 16ms `FallbackTimer` | Serial-tagged `WriteBatcher` (`BatchingWriteHalf`, 1 `sendmsg`, 0µs gap) + `#[interface(spawn = false)]` FIFO dispatch + direct `InputClient` on `current_thread` (no `spawn_blocking`) + `ActiveSurroundingText = true` / `RequireSurroundingText` + `CommitText` before `UpdatePreeditText("", 0, false, 0)` without trailing `HidePreeditText` |
| **3. Holding `BackSpace` on `"ㅌㅌㅌㅌㅌ가"` stalls after `ㅏ → ㄱ`** | `fcitx5`, `xuche` (pre-fix) | Once `ProcessKeyEvent` transitions `handled: true → false` mid-hold, Mutter drops remaining compositor-driven repeat ticks instead of forwarding via `wl_keyboard` | `ConsumedRepeatTracker` detects `handled: true → false` repeat ticks and emits balanced `ForwardKeyEvent(PRESS)` + `ForwardKeyEvent(RELEASE)` (raw evdev keycode + `IBUS_FORWARD_MASK` loop guard) |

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
   - Measured live in `XUCHE_DEBUG=1` traces: **`SetSurroundingText` fires in 1–4ms** (even during 30ms key-hold repeats, flushing every single tick cleanly).
   - Mutter flushes **`done #2`** (`preedit_string("ㄱ", 3, 3) + done`) against a clean empty preedit → Chromium/Electron renders `ㄱㄱ` immediately.
4. Keep a bounded **16ms (1-frame)** async tokio fallback (`DEFERRED_PREEDIT_FALLBACK`) for clients that do not emit surrounding/cursor updates (e.g. `caps=0x9` terminals).
5. **Lifecycle edge cases handled:**
   - Benign `KeyRelease` (`commit == None && preedit == None`) does **not** cancel `deferred_preedit`.
   - Rapid subsequent `KeyPress` (e.g. `ㄱ` + `ㄱ` + `ㅏ` within <3ms) cancels stale `deferred_preedit` while keeping `last_preedit = None`, so the daemon's `"가"` renders cleanly.
   - `Reset` (still focused) while `deferred_preedit` is pending explicitly emits `Commit(deferred.text)` since `ibus-daemon` has not cached it yet.

### Trade-offs & Sunset (Removal) Criteria
- **Why it applies globally across GNOME Wayland apps:** IBus engines do not receive client `app_id` / window class, and some terminals (e.g., Flatpak terminals) report `purpose=0` (`FREE_FORM`) rather than `purpose=10` (`TERMINAL`), so `DeferredPreedit` cannot reliably gate on client identity.
- **Observed trade-off:**
  - **Firefox / GTK3+ (already fixed upstream):** Emit `SetSurroundingText` ack in **1–4ms**, so standard two-`done()` delivery passes cleanly with zero breakage or visible stall.
  - **Terminals without `SURROUNDING_TEXT` (`caps=0x9`):** Flush on `SetCursorLocation` (~7ms) or `DEFERRED_PREEDIT_FALLBACK` (16ms), which can produce a brief 7–16ms block-cursor flicker specifically on consecutive identical jamo (`ㄱㄱ`, `ㅇㅇ`) — an intentional trade-off to keep Chromium/Electron `ㄱㄱ` functional until upstream fixes `ZwpTextInputWrapperV3`.
- **Sunset / removal criteria:** Once upstream Chromium/Electron fixes `ZwpTextInputWrapperV3::OnDone()` to honor an identical `preedit_string` after `commit_string` within a single `done()` (matching Firefox/GTK) and that fix ships across mainstream Electron apps, remove `deferred_preedit` / `DeferredPreedit` / `DEFERRED_PREEDIT_FALLBACK` strictly inside `crates/frontend-ibus-engine` (`ibus_types.rs` and `engine.rs`) — zero changes needed in `engine`, `daemon`, or other frontends.

---

## 4. Finding 2: Flatpak Zen (Firefox) Search Bar Flicker

### Comparative Wire Measurements (`dbus-monitor` + `WAYLAND_DEBUG=1`)

| IME | `ㄱ → ㄴ` Inter-Signal Gap | `Space` Flush Inter-Signal Gap | `HidePreeditText` in `ProcessKeyEvent`? | Zen URL Bar Flicker |
|---|---|---|---|---|
| `fcitx5` | **26µs** (`Commit → UpdatePreedit`) | **17µs** (`Commit → UpdatePreedit("", false, 0)`) | No | None |
| `ibus-hangul` | **12µs** (`UpdatePreedit("") → Commit → UpdatePreedit`) | **205µs** (`Commit → UpdatePreedit("", false, 0)`) | No | Occasional on `Space` |
| `xuche` (debug, per-signal `.await`) | **219µs** | **288µs** (+ extra `HidePreeditText`) | Yes | Noticeable vanish/reflow |
| `xuche` (release, pre-marshaled, 2 `sendmsg`) | **46µs p50** (12–289µs tail) | **14–45µs** | No | Very occasional on load / `ㄱㄱ` 17ms fallback |
| **`xuche` (release, `WriteBatcher` 1 `sendmsg` + `spawn=false` + direct IPC + `ActiveSurroundingText`)** | **0µs** (1 atomic `sendmsg`) | **0µs** (1 atomic `sendmsg`) | No | **Minimal (bounded only by upstream `ibus-daemon` 2nd-hop GDBus relay)** |

### Deep Root-Cause Analysis of Residual Occasional Flicker
Disassembly of `/usr/lib64/libmutter-51.so.0` and `/usr/bin/ibus-daemon` plus live `XUCHE_DEBUG=1` session logs (23,918 lines) revealed **four** engine-side causes and **one** upstream architectural ceiling:

1. **Two-`sendmsg` split racing Mutter's `done_idle_cb` (`G_PRIORITY_DEFAULT_IDLE = 200`):**
   - Mutter 51 coalesces `commit` + `set_preedit_text` via `done_idle_cb` (priority `200`), while `gnome-shell` dispatches incoming GDBus signals at priority `0`.
   - Separate `conn.send(CommitText).await` + `conn.send(UpdatePreeditText).await` calls produced a **46µs p50 / 152µs p90 / 289µs max** wire gap (`/tmp/ibus-wire-stage2.log`), allowing `done_idle_cb` to fire between them under load.
   - **Fix (`bus.rs`):** `BatchingWriteHalf` + serial-tagged `WriteBatcher::send_batch` coalesces `[CommitText, UpdatePreeditText]` (and `ForwardKeyEvent` pairs) into **ONE single `sendmsg` syscall** (0µs gap) with zero risk of concurrent message interleaving or buffer leaks.
2. **`zbus` default `spawn = true` out-of-order dispatch:**
   - Live traces caught `FocusIn` overtaking `FocusOut`/`Reset` (`zbus` spawned a separate Tokio task per D-Bus method call, racing on `EngineInner`'s mutex).
   - **Fix (`engine.rs`, `factory.rs`):** `#[interface(..., spawn = false)]` on all IBus interfaces enforces strict D-Bus wire FIFO ordering and eliminates per-call task spawn jitter.
3. **`spawn_blocking` OS thread-pool jitter (`p50=131µs, max=3.77ms`):**
   - Every `ProcessKeyEvent` (Press + Release) and `SetCursorLocation` hopped to a Tokio blocking thread and back via eventfd, causing up to **3.77ms** stalls.
   - **Fix (`engine.rs`, `main.rs`):** Single-threaded `#[tokio::main(flavor = "current_thread")]` calling `InputClient` directly (retaining its 50ms Fail-Open timeout) + `last_cursor_rect` deduplication.
4. **Missing `ActiveSurroundingText` & `ContentType` D-Bus properties:**
   - `/usr/bin/ibus-daemon` queries `Properties.Get("org.freedesktop.IBus.Engine", "ActiveSurroundingText")` (expects `b`) at `CreateEngine` time and delivers content type via `Properties.Set("ContentType", (uu))` (never calling `SetContentType`).
   - Without `ActiveSurroundingText = true`, `SetSurroundingText` fired **0 times** across 7 consecutive restarts, forcing **100% (295/295)** of identical preedit repeats (`ㄱㄱ`, `ㄴㄴ`, `ㅋㅋ`, etc.) to wait for the **16ms (17ms actual) `FallbackTimer`** — a full 60Hz frame of vanished preedit in Zen.
   - **Fix (`engine.rs`):** Expose `ActiveSurroundingText -> true`, `FocusId -> false`, `RequireSurroundingText` signal on `Enable`, and write-only `ContentType: (u32, u32)` property alongside `SetContentType`.
5. **Upstream `ibus-daemon` 2nd-hop architectural ceiling (empirically proven in Stage 3 `WAYLAND_DEBUG=1`):**
   - Even with 0µs engine → `ibus-daemon` gap (`batching=true`, `spawn=false`, direct IPC), `ibus-daemon` relays `CommitText` and `UpdatePreeditTextWithMode` to `gnome-shell` via two separate `g_dbus_connection_emit_signal()` calls on GLib's `GDBusWorker` thread.
   - **Stage 3 Live Proof (`/tmp/zen-wayland-stage3.log`, 2,963 lines, `"ㄱㄴ "` × ~52 repetitions = 107 `commit_string` transactions):**
     - **97 / 107 (90.7%)**: Coalesced into 1 atomic `done()` (`['pre(nil)', 'commit', 'pre', 'done']`) → zero flicker.
     - **10 / 107 (9.3% — matching the observed ~1-in-10 irregular flicker)**: Mutter's `done_idle_cb` fired **after `CommitText` but before `UpdatePreeditTextWithMode` arrived** from `ibus-daemon`'s 2nd hop (3× on `ㄱ → ㄴ`, 7× on `ㄴ + Space`).
     - Because `focus->preedit_text` in Mutter still held the **old** syllable during `done #1`, Mutter re-echoed the stale preedit in `done #1`, causing Zen to momentarily render **`"ㄱㄱ"`** or **`"ㄴㄴ"`** for ~2.8–5.8ms until Zen returned to `wl_display_dispatch()` and read `done #2` (same serial):
       ```text
       # ㄱ → ㄴ split (L141–L153, serial 11):
       [3867509.642] preedit_string(nil, 0, 0)
       [3867509.662] commit_string("ㄱ")
       [3867509.757] preedit_string("ㄱ", 3, 3)   # stale preedit echo -> Zen draws "ㄱㄱ"
       [3867509.761] done(11)                     # done #1
       [3867512.283]  -> commit()                 # Zen finishes processing done #1 (+2.52ms)
       [3867513.346] preedit_string("ㄴ", 3, 3)   # queued right after done #1, read +3.59ms later
       [3867513.349] done(11)                     # done #2 (same serial!) -> snaps to "ㄱㄴ"

       # ㄴ + Space split (L428–L442, serial 37):
       [3870346.571] preedit_string(nil, 0, 0)
       [3870346.579] commit_string("ㄴ")
       [3870346.581] preedit_string("ㄴ", 3, 3)   # stale preedit echo -> Zen draws "ㄴㄴ"
       [3870346.584] done(37)                     # done #1
       [3870348.827]  -> commit()                 # Zen finishes processing done #1 (+2.24ms)
       [3870350.431] preedit_string(nil, 0, 0)    # read +3.86ms later -> extra "ㄴ" vanishes
       [3870350.443] done(37)                     # done #2 (same serial!)
       [3870352.772] wl_keyboard.key(57, 1)       # Space press (52x Space median: +2.10ms)
       ```
     - **Definitive diagnosis:** This 9.3% split is **100% caused by `ibus-daemon`'s 2-signal `g_dbus_connection_emit_signal()` relay racing Mutter's `done_idle_cb`** (NOT Zen VSync, NOT `xuche-daemon`, and NOT `xuche-ibus-engine`'s `sendmsg` gap, which is already 0µs).
     - Eliminating that final ~9% floor is impossible inside an `ibus-daemon` engine plugin (even C `ibus-hangul` hits it); it can only be removed by bypassing `ibus-daemon` (e.g., direct `org.freedesktop.IBus` portal + `WriteBatcher`, or upstream GNOME Shell adopting `EffectivePostProcessKeyEvent` / `zwp_input_method_v2`).

### Verified Fix
1. Consolidate per-engine mutable state (`client`, `last_preedit`, `consumed_repeat`, `deferred_preedit`, `last_cursor_rect`) under a single `AsyncMutex<EngineInner>` on `#[tokio::main(flavor = "current_thread")]` with `#[interface(..., spawn = false)]` for strict D-Bus wire FIFO ordering.
2. Pre-serialize all `zbus::Message` wire frames (`build_action_messages`) and flush multi-signal batches in **ONE `sendmsg` syscall** via serial-tagged `WriteBatcher` (`BatchingWriteHalf`).
3. Call `InputClient` directly without `spawn_blocking` thread hops and deduplicate unchanged `SetCursorLocation` rectangles.
4. Expose `ActiveSurroundingText` (`true`), `FocusId` (`false`), `RequireSurroundingText` (emitted on `Enable`), and `ContentType` (`(uu)` write-only property) matching `/usr/bin/ibus-daemon`.
5. For normal syllable transitions (`ㄱ → ㄴ`) and flushes (`Space`/`BackSpace`), send `CommitText` first, then `UpdatePreeditText` (clear uses `mode = IBUS_ENGINE_PREEDIT_CLEAR (0)`, **no** trailing `HidePreeditText` during `ProcessKeyEvent`).
6. Keep `HidePreeditText` strictly for lifecycle silent resets (`Reset`, `FocusOut`, `Disable`) and fail-open clears.
7. Always benchmark and run the **release** binary (`target/release/xuche-ibus-engine`).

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

- **GNOME isolation:** All three GNOME/Mutter workarounds live strictly inside `crates/frontend-ibus-engine`. `crates/frontend-ibus` (non-GNOME standalone IBus server) only received safe `last_preedit` tracking and `XUCHE_DEBUG` tracing; `crates/engine` and `crates/daemon` required **zero changes**.
- **Layout field (`"default"`):** Setting `IBusEngineDesc` layout to `"default"` (matching `ibus-hangul`) avoids harmless XWayland `setxkbmap` warnings when activating `xuche` on Wayland.
- **Opt-in tracing (`XUCHE_DEBUG=1`):** Zero-overhead tracing (`XUCHE_LOG=stderr` or file path) with monotonic `+ms` timestamps, microsecond `dt`, action/deferred summaries, and automatic redaction for `PASSWORD(8)`/`PIN(9)` fields.

---

## 7. Finding 4: Per-Application Mode Scope & Qt6 Wayland Preedit Ghost (Deferred Roadmap)

### 7.1 Why `mode_scope = "per_context"` Does Not Isolate Windows on GNOME Wayland
- `inputMethod.js` creates **one single `IBus.InputContext` (`'gnome-shell'`)** shared across every Wayland `zwp_text_input_v3` client (GTK4, Qt6 `wayland`, Chromium, Electron, Firefox/Zen, Flatpak).
- `ibus-daemon` routes all of them through one `/org/freedesktop/IBus/Engine/1` → one `InputClient` (`ContextId`) in `xuche-daemon`, so toggling Hangul/Latin in one window changes it for all Wayland windows.
- Even enabling `FocusId = true` (`FocusInId`/`FocusOutId`) only separates direct-IBus / XWayland clients (`GTK_IM_MODULE=ibus` / `QT_IM_MODULE=ibus`), not native Wayland `zwp_text_input_v3` apps. (Similarly, `frontend-wayland` via `zwp_input_method_v1`/`v2` receives no app/window ID from the Wayland protocol itself.)
- **Current recommendation:** Keep `mode_scope = "global"` on GNOME Wayland (note: GNOME's built-in `org.gnome.desktop.input-sources per-window` switches GNOME input sources, which does not apply when `xuche` handles both English and Hangul internally as a single source). `xuche-settings` locks `Mode Scope` to `Global` on GNOME Wayland.

### 7.2 Upstream `zwp_text_input_v3` Focus-Out Preedit Behavior (Firefox & Qt6)
- **Observed Symptoms (under default Wayland `zwp_text_input_v3`):**
  - **Firefox (GTK3):** Typing `ㄱㄴㄷ` and clicking/focusing another window discards the uncommitted `ㄷ` (`ㄱㄴㄷ` → `ㄱㄴ`).
  - **Qt6 (`QWaylandTextInputv3` — FeatherPad, Kate, KWrite):** Leaving a window mid-composition leaves the preedit uncommitted/underlined; returning and typing Latin appends next to the underlined glyph, or typing Hangul (`ㄱㄴㄷ` → focus out → return → `ㅂ`) overwrites the uncommitted syllable (`ㄱㄴㅂ`).
- **Root Cause:** GNOME Shell's `vfunc_focus_out()` sets `this._currentFocus = null` before calling IBus `Reset`/`FocusOut`, so no IBus engine can deliver post-leave signals over `zwp_text_input_v3`; GTK3 discards preedit on `leave` and Qt6 `QWaylandTextInputv3` fails to commit/clear its preedit area. Wire comparison against `/tmp/ibus-wire-hangul.log` confirmed `xuche-ibus-engine` emits the same IBus signals as `ibus-hangul` (`UpdatePreeditText(..., mode=1)` + silent `Reset`/`FocusOut`).
- **Observed Behavior with Direct IBus Toolkit Modules:**
  - Running `GTK_IM_MODULE=ibus firefox` or `QT_IM_MODULE=ibus QT_IM_MODULES=ibus <qt6-app>` (FeatherPad, Kate, KWrite) routes through `im-ibus` / `QIBusPlatformInputContext` → GNOME `ibus-daemon` → `xuche-ibus-engine`, where client-side `client_commit_preedit` commits the composing syllable on focus-out (`ㄱㄴㄷ` preserved).
  - Running `./frontends/qt/test-local.sh featherpad` (`QT_IM_MODULE=xuche QT_IM_MODULES=xuche`) also commits on focus-out, but bypasses GNOME's `ibus-daemon`.
- **Policy:** Do **not** add per-app workarounds. Leave Wayland `text-input` (env vars unset) as the recommended GNOME Wayland default; direct `=ibus` toolkit env vars are treated as an optional, non-recommended workaround (`[OK - warn]` in `xuche check`; see [SESSION_AND_PACKAGING.md](SESSION_AND_PACKAGING.md) and [INSTALL_AND_SETUP.md](INSTALL_AND_SETUP.md)).

### 7.3 Deferred Future Work: True Per-Application Mode via Optional Compositor Bridge
- **GNOME Wayland:** Build a minimal optional GNOME Shell Extension listening to `global.display`'s `notify::focus-window` and sending the focused window's `wm_class` / window ID to `xuche-daemon` over IPC (plus daemon `ActiveAppChanged` / app-scoped mode tracking). Works uniformly across GTK4, Qt6, Chromium, Electron, and Flatpak without setting `GTK_IM_MODULE`/`QT_IM_MODULE` env vars.
- **Trade-off to keep in mind:** GNOME Shell extensions require `metadata.json` version bumps every 6 months per GNOME release (the same maintenance burden behind `kimpanel`), so this should remain strictly optional with graceful fallback to `Global` mode.
- **Non-GNOME Wayland (`frontend-wayland`):** Same daemon-side app-focus IPC can later accept focused `app_id` from compositor-specific bridges (Hyprland IPC, Sway IPC, KWin script).
