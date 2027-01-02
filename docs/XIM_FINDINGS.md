# X11 / XWayland XIM Engineering Findings (`frontend-xim` / `libX11` / Flatpak Steam)

> Empirical investigation & wire-level verification of `frontend-xim` (`my-ime-xim`, `XMODIFIERS=@im=my-ime`, `sync=true`) on X11 (LXQt / Openbox) and XWayland against Flatpak Steam (`com.valvesoftware.Steam` / `steamrt3c`), compared with `fcitx5` (`xcb-imdkit`) and `kime` (`reference/kime/src/frontends/xim`).

---

## 1. Executive Summary

| Symptom | Affected Upstream IMEs | Root Cause | Verdict / Status in `my-ime` |
|---|---|---|---|
| **Rapid typing in Flatpak Steam leaks occasional raw ASCII letters** (e.g. `가나` → `kㄱ나` / `k간`, `ㅁㄴㅇ` → `ㅁdㄴ` / `ㅁsㅇ`) | `my-ime-xim`, `fcitx5` (live-confirmed identical leaks: `k간`, `kㄱ나`, `sadsadsadds`), `kime-xim` | **Client-side `libX11 < 1.8.8` single-boolean `MARK_FABLICATED(ic)` race** inside SteamRT's bundled `libX11.so.6.4.0` (lacks the upstream `libX11 1.8.8` `fabricated_serial` patch in `imDefLkup.c`). A real `KeyPress` arriving within ~0–1ms of an `XPutBackEvent` steals `IS_FABLICATED(ic)` and bypasses XIM as raw ASCII. | **Expected XIM / client-runtime limitation**, not a `frontend-xim` bug. Live capture confirmed **0 `WARN`/`ERROR`**, **0 preedit state anomalies** across 148 commits, and **209/209 `SyncReply`** completions in 0–3ms. |

---

## 2. Binary Evidence: Host `libX11` vs SteamRT Bundled `libX11`

Upstream `libX11 1.8.8` replaced the legacy single-boolean `MARK_FABLICATED(ic)` flag in `modules/im/ximcp/imDefLkup.c` and `imDefFlt.c` with per-event serial tracking (`fabricated_serial`, `_XimIsFabricatedSerial`, `_XimUnfabricateSerial`) specifically to fix rapid-typing key drops/leaks.

Direct inspection of shared libraries on the test host confirmed why Flatpak Steam reproduces the race identically on both X11 and Wayland (XWayland) regardless of IME server:

- **Host `/usr/lib64/libX11.so.6` (`>= 1.8.8`):** Contains `imDefLkup.c` and `%s,%d: The application disposed a key event with %ld serial.` → **has** the `fabricated_serial` fix.
- **Flatpak Steam `steamrt3c` `libX11.so.6.4.0` (`< 1.8.8`):** Lacks those strings → still runs the legacy single-boolean `MARK_FABLICATED(ic)` implementation.

---

## 3. Wire-Level Root Cause (1:1 `MY_IME_DEBUG=1` Trace Correlation)

In live Flatpak Steam captures (`MY_IME_DEBUG=1`), **every single leaked English character** (`k`, `d`, `s`, `s`, `s`) correlated 1:1 to the millisecond with one of two `MARK_FABLICATED(ic)` race patterns:

### Pattern A: Async `KeyRelease` Forward Bounce (`가나` → `kㄱ나` / `간`, `ㅁㄴㅇ` → `ㅁdㄴ`)
1. `my-ime-xim` filters `KeyPressMask | KeyReleaseMask` and forwards unhandled `KeyRelease` back asynchronously (`ForwardEvent(type=3, flag=0x0)`).
2. `libX11` (`_XimForwardEventRecv`) sets `MARK_FABLICATED(ic)` and calls `XPutBackEvent(dpy, &release_ev)`.
3. When the user presses the next key (e.g. `k` or `d`) within ~0–1ms:
   - The real `KeyPress(k)` enters `XFilterEvent` first, sees `IS_FABLICATED(ic) == true`, clears the boolean flag, and **bypasses XIM directly into Steam as raw ASCII `'k'`** (before the active Hangul preedit `ㄱ` commits → `kㄱ나`).
   - The re-injected `KeyRelease(r)` then enters `XFilterEvent` with `IS_FABLICATED(ic) == false` and **bounces back to `my-ime-xim` a second time** at the same timestamp, followed ~50–70ms later by an unmatched `KeyRelease(k)`.

### Pattern B: `Commit(sync=true)` + `detail=0` Placeholder Bounce (`ㅁㄴㅇ` → `ㅁsㅇ`)
1. On syllable commit, `my-ime-xim` sends `XIM_COMMIT(sync=true)` (matching `fcitx5` synchronous commit ordering).
2. `libX11` (`_XimCommitRecv`) sets `MARK_FABLICATED(ic)` and calls `XPutBackEvent(dpy, KeyPress{detail=0})` so the client retrieves the committed UTF-8 text via `Xutf8LookupString`.
3. Because `synchronous_event_mask = 0`, if the next real `KeyPress(s)` enters `XFilterEvent` within ~1ms before `detail=0` is dequeued:
   - `KeyPress(s)` consumes `IS_FABLICATED(ic)` and **bypasses XIM directly into Steam as raw ASCII `'s'`**.
   - The synthetic `KeyPress(detail=0)` then enters `XFilterEvent` with `IS_FABLICATED(ic) == false` and **bounces back to `my-ime-xim`**, where `is_synthetic_xim_placeholder()` bypasses it cleanly without flushing active composition, followed ~30–50ms later by an unmatched `KeyRelease(s)`.

---

## 4. Comparison: `my-ime-xim` vs `fcitx5` vs `kime-xim`

| Dimension | `my-ime-xim` (`crates/frontend-xim`) | `fcitx5` (`xcb-imdkit`) | `kime-xim` (`reference/kime/src/frontends/xim`) |
|---|---|---|---|
| `filter_events` | `KeyPressMask \| KeyReleaseMask` (`3`) (`handler.rs`) | `KeyPressMask \| KeyReleaseMask` (`3`) | `EVENT_MASK = 3` (`handler.rs:239`), ignores `KeyRelease` and bounces it back (`handler.rs:353-355`) |
| `synchronous_event_mask` (client→server) | `0` (`handler.rs:354`, avoids client `XFilterEvent` deadlocks) | `0` (avoids client deadlocks) | `0` (`handler.rs:328`) |
| Server→client `XIM_SYNC_REPLY` queue | **Yes** (`IcSyncMachine` FIFO queue + fail-open timeout, `session.rs`) | **Yes** (`xcb_im_set_use_sync_mode`) | **No** (`xim` 0.5 async sends; clears preedit *before* `commit`, `handler.rs:229-234`) |
| `detail=0` placeholder defense | **Yes** (`is_synthetic_xim_placeholder` bypasses without daemon flush, `handler.rs:259`) | **Yes** | **No** (logs `Unknown hardware keycode: 0`) |
| SteamRT (`libX11 < 1.8.8`) rapid-typing leak | Occurs (client `MARK_FABLICATED` race) | **Identical** (live-confirmed `k간`, `kㄱ나`, `sadsadsadds`) | Occurs (+ async commit/preedit ordering vulnerability) |

---

## 5. Engineering Guardrails & Mitigation Notes

- **Do NOT set `synchronous_event_mask = KeyPressMask` globally without broad legacy-client testing:** `fcitx5`, `kime`, and `my-ime-xim` intentionally keep client→server forwarding asynchronous (`synchronous_event_mask = 0`) because buggy X11 clients deadlock inside `XFilterEvent` when client-side sync is armed alongside server-driven `XIM_COMMIT(sync=true)` barriers.
- **Do NOT remove `is_synthetic_xim_placeholder` (`detail == 0`) bypass in `crates/frontend-xim/src/handler.rs`:** When Pattern B occurs on `libX11 < 1.8.8`, forwarding `detail == 0` to `daemon` would corrupt/flush active Hangul composition.
- **Optional future mitigation (partial):** Making `KeyReleaseMask` opt-in (only included in `filter_events` when a release-triggered hotkey such as `toggle_modifier_on_release` is enabled) would eliminate Pattern A (`KeyRelease` bounces) on `libX11 < 1.8.8`, roughly halving the leak window in SteamRT—though Pattern B (`XIM_COMMIT` `detail=0`) remains inherent until SteamRT ships `libX11 >= 1.8.8` or uses native GTK/IBus IM modules.

### Live Verification Recipe (`MY_IME_DEBUG=1`)
```bash
# Run release XIM frontend with wire-level debug trace
MY_IME_DEBUG=1 MY_IME_LOG=/tmp/my-ime-xim-debug.log \
  ./target/release/my-ime-xim

# Launch Flatpak Steam (uses XIM via XMODIFIERS=@im=my-ime)
flatpak run com.valvesoftware.Steam
```
What healthy traces look like:
- `CreateIC style=InputStyle(PREEDIT_CALLBACKS | STATUS_CALLBACKS) callbacks=true locale=ko`
- Zero `[WARN]` / `[ERROR]` entries
- Paired `PreeditStart` → `PreeditDraw(first, len, caret)` → `PreeditDone` with matching lengths
- `Commit(bytes=..., sync=true)` / `ForwardEvent(..., SYNCHRONOUS)` answered by `SyncReply` within 0–3ms
- If SteamRT's `libX11 < 1.8.8` race triggers during rapid typing, look for `detail=0 (synthetic XIM placeholder) -> bypassed` or a same-millisecond duplicate `KeyRelease` followed by an unmatched `KeyRelease` of the leaked ASCII key.
