# wlroots / `labwc` Wayland IME Engineering Findings (`zwp_input_method_v2` → `zwp_text_input_v3`)

> Empirical investigation & fixes for Korean Hangul input (`frontend-wayland` v2) on LXQt / `labwc 0.20.3` (`wlroots-0.20.2`) across Firefox, Chromium / Helium, Electron (Antigravity), GNOME Text Editor (GTK4), FeatherPad (Qt6), KWrite (Qt6), Konsole, QTerminal, GNOME Console (`kgx`), and Flatpak Ptyxis.

---

## 1. Executive Summary

| Symptom | Affected Clients | Root Cause | Status / Solution |
|---|---|---|---|
| **1. Preedit caret placed *before* composing syllable (`ㄱㄴ\|ㄷ`)** | Firefox (GTK3), FeatherPad (Qt6) | `set_preedit_string(text, 0, byte_len)` set `cursor_begin = 0`, which GTK3 (`g_utf8_strlen(..., cursor_begin)`) and Qt6 `QWaylandTextInputv3` render as caret before the preedit | **Fixed (`1c743dd`):** Send `(byte_len, byte_len)` for non-empty preedit so caret sits *after* the syllable (`ㄱㄴㄷ\|`) |
| **2. Identical preedit repeat (`ㄱㄱ` / `ㅋㅋ`) drops 2nd jamo until `Space`** | Chromium / Helium, Electron | Same `ZwpTextInputWrapperV3::OnDone()` dedup bug as GNOME Wayland when `commit_string` + identical `set_preedit_string` arrive in one `done()` | **Fixed (`1c743dd`):** `plan_v2_response` commits `commit_string` only (omitting `set_preedit_string` so preedit resets to `NULL`) and defers the identical `set_preedit_string` until client `Event::Done` ack (~0–1ms) with 16ms fallback |
| **3. Selecting text (`1234`) + typing `ㅁ` yields `ㅁ1234` instead of replacing** | GNOME Text Editor (GTK4) | `zwp_input_method_v2::set_preedit_string` `text` is non-nullable; sending `""` gave GTK4 `gtkimcontextwayland.c` a non-`NULL` empty string, suppressing `"preedit-end"` (`!current_preedit.text`) so subsequent `"preedit-start"` never fired | **Fixed (`91d1291`):** Omit `set_preedit_string` on `Clear`, `TextChangeCause::Other`, and Fail-Open clears so `commit(serial)` resets pending preedit to `NULL` |
| **4. `RepeatInfo` log spam** | All apps on `labwc` | `labwc` re-emits identical `RepeatInfo(25/s, 600ms)` repeatedly | **Fixed (`1c743dd`):** Deduplicate `[INFO] v2: RepeatInfo` log when `(rate, delay)` is unchanged |
| **5. Uncommitted syllable lost / ghosted on clicking another window** | Firefox (`ㄱㄴㄷ` → `ㄱㄴ`), FeatherPad (`ㄱㄴㄷ` → return → `ㄱ` = `ㄱㄴㄱ`, `ㄷ` = `ㄱㄴㄸ`), Flatpak Ptyxis (`ㅂㅈㄷ` → `ㅂㅈ`), Konsole | `zwp_text_input_v3` lacks v1's preedit commit fallback; `labwc` sends `leave` without committing preedit, GTK3/GTK4 discard on `leave`, Qt6 `QWaylandTextInputv3` leaves it uncommitted until overwritten (Chromium commits its own preedit on `leave`) | **Protocol/Toolkit limit:** Use native `GTK_IM_MODULE=my-ime` + `QT_IM_MODULE=my-ime` + `QT_IM_MODULES=my-ime` (host apps) or `frontend-ibus` (Flatpak) |
| **6. Preedit placed before committed syllable on simultaneous commit+preedit** | KWrite (`KTextEditor`) | Upstream KDE KTextEditor Bug 525233 (fixed upstream in MR !999) | **Upstream limit on `v2`:** Avoided when using `QT_IM_MODULE=my-ime` `QT_IM_MODULES=my-ime` (separate commit/preedit events) |
| **7. Mouse selection inside chat box mid-composition (`ㅂㅈㄷ` → select → `ㅁ` = `ㄷㅁ`)** | Antigravity (Electron / Chromium) | `zwp_input_method_v2` has no explicit `reset` event; Electron/Chromium sent zero Wayland events during the 2.6s mouse drag/selection (`+404618ms` → `+407211ms`) | **Protocol/Client limit:** Same behavior in `fcitx5` and `kime` under pure `v2` |

---

## 2. Verified Fixes (`crates/frontend-wayland`)

Commits on `master` (merged fast-forward from `fix/wayland-v2`):
- `1c743dd` — `fix(wayland-v2): fix preedit cursor, split identical preedit repeat, and handle text_change_cause`
- `91d1291` — `fix(wayland-v2): omit set_preedit_string on clear so GTK4 emits preedit-end`
- `10cbaac` — `fix(gtk): use GTK_PATH for local GTK4 IM module staging and update parity docs`

### 2.1 Preedit Cursor Placement (`(byte_len, byte_len)`)
- `v2.rs` now passes `(text.len() as i32, text.len() as i32)` for `V2PreeditOp::Set(text)` instead of `(0, text.len())`.
- Verified live on Firefox and FeatherPad: `ㄱㄴㄷ|` renders with the caret after `ㄷ`.

### 2.2 Identical Preedit Repeat Split (`plan_v2_response` + `DeferredPreedit`)
- Triggered only when `commit.is_some()` **and** `!last_preedit.is_empty() && last_preedit == new_p`.
- Transaction 1: `commit_string(commit)` + `commit(serial)` (omitting `set_preedit_string` clears client preedit to `NULL`).
- Transaction 2: `set_preedit_string(text, byte_len, byte_len)` + `commit(serial)` flushed on the next `v2::Event::Done` (measured 0–1ms) or after `DEFERRED_PREEDIT_FALLBACK` (16ms, for clients that delay `surrounding_text` acks such as Chromium URL bar).
- Distinct transitions (`ㄱ → ㄴ`) stay in a single atomic `commit(serial)`.
- Benign `KeyRelease` / lone modifiers do **not** cancel an in-flight deferred preedit or emit a bare `commit`.

### 2.3 `NULL` Preedit Reset for GTK4 (`preedit-end`)
- Under `zwp_input_method_v2`, `set_preedit_string`'s `text` parameter is non-nullable, so sending `("", 0, 0)` passes a non-`NULL` empty string to GTK4 `gtkimcontextwayland.c`.
- Because GTK4 checks `if (state_change && !context->current_preedit.text)` before emitting `"preedit-end"`, passing `""` leaves the widget stuck in preedit mode, causing `Ctrl+A` → `ㅁ` on `"1234"` to produce `"ㅁ1234"` instead of replacing the selection.
- Omitting `set_preedit_string` on `Clear`, `TextChangeCause::Other`, and Fail-Open `clear_stale_preedit` resets pending preedit to `NULL` on `commit(serial)` and restores `"preedit-end"`.
- Verified live on GNOME Text Editor (`1234` → `Ctrl+A` → `ㅁ` → `ㅁ`) and Helium (Chromium).

### 2.4 `TextChangeCause::Other` & `SurroundingText`
- When a client emits `TextChangeCause::Other` while composing (e.g., cursor move inside the same field without `deactivate`), `V2State::on_done` calls `client.reset()`, clears `last_preedit`, and commits an omitted-preedit `commit(serial)`.
- Redacted debug logging (`[REDACTED]`) is enforced whenever `sensitive_content == true`.

### 2.5 Opt-in Debug Tracing (`MY_IME_DEBUG=1`)
- Added `log_debug!` in `crates/frontend-wayland/src/log.rs` with `+ms` monotonic timestamps.
- Logs `key:`, `v2: done`, `v2: apply`, `v2: DeferredPreedit`, `v2: surrounding_text`, `v2: text_change_cause`, and `v2: content_type` (redacting sensitive fields).

---

## 3. Recommended Session Routing on `labwc` / wlroots

For full parity (focus-out commit on GTK/Qt + KWrite compatibility), combine `frontend-wayland` (`v2`) with native toolkit plugins:

```bash
export XMODIFIERS=@im=my-ime
export GTK_IM_MODULE=my-ime
export QT_IM_MODULE=my-ime
export QT_IM_MODULES=my-ime
```

For uninstalled local builds, note that **GTK4 uses `GTK_PATH`** (`<root>/4.0.0/immodules/libim-my-ime.so`), not `GIO_EXTRA_MODULES`:
- `./frontends/gtk/test-local.sh --gtk3 <app>` (generates `/tmp/my-ime-gtk3.immodules` and sets `GTK_IM_MODULE_FILE`)
- `./frontends/gtk/test-local.sh --gtk4 <app>` (stages `/tmp/my-ime-gtk4-path/4.0.0/immodules/` and sets `GTK_PATH`)
- `./frontends/qt/test-local.sh <app>` (sets `QT_PLUGIN_PATH`, `QT_IM_MODULE=my-ime`, `QT_IM_MODULES=my-ime`)

Sandboxed Flatpak apps (e.g. `app.devsuite.Ptyxis`) cannot load host `.so` IM modules; they use `v2` (or `frontend-ibus` via `org.freedesktop.portal.IBus`).

---

## 4. Live Verification Matrix (`labwc 0.20.3` / `wlroots-0.20.2`)

| App | Path | Result |
|---|---|---|
| **Firefox** | `v2` | `ㄱㄴㄷ|` caret ✅, `ㄱㄱ` ✅; focus-out loses last composing jamo (`ㄱㄴ`) due to GTK3 `leave` |
| **Firefox** | `GTK_IM_MODULE=my-ime` (GTK3) | All ✅ including focus-out commit |
| **GNOME Text Editor** | `v2` | `1234` → `Ctrl+A` → `ㅁ` replaces cleanly ✅ |
| **FeatherPad** | `v2` | `ㄱㄴㄷ|` caret ✅; focus-out leaves uncommitted jamo (Qt6 `QWaylandTextInputv3`) |
| **FeatherPad** | `QT_IM_MODULE=my-ime QT_IM_MODULES=my-ime` | All ✅ including focus-out commit |
| **KWrite** | `v2` | Upstream KTextEditor Bug 525233 (preedit shifts before commit) |
| **KWrite** | `QT_IM_MODULE=my-ime QT_IM_MODULES=my-ime` | All ✅ |
| **Chromium / Helium** | `v2` | `ㅋㅋ` ✅, BackSpace hold repeat ✅, `Ctrl+A` replace ✅ |
| **Konsole / QTerminal** | `QT_IM_MODULE=my-ime QT_IM_MODULES=my-ime` | All ✅ |
| **GNOME Console (`kgx`)** | `GTK_PATH=... GTK_IM_MODULE=my-ime` (GTK4) | All ✅ |
| **Ptyxis (Flatpak)** | `v2` | Typing ✅; focus-out loses last composing jamo (GTK4+VTE `leave`) |
| **Antigravity (Electron)** | `v2` | Typing/`ㅋㅋ` ✅; mouse selection mid-composition does not emit any Wayland event (upstream client/v2 limit) |
