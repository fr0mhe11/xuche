# Chromium / Electron X11 IME Composition Underline Findings

> Empirical root-cause isolation of misplaced / lagging Korean Hangul preedit underlines in Chromium (`Helium 0.23.4.1 / Chromium 159.0.8154.112`) and Electron (Antigravity / VS Code-based) on Linux X11 (LXQt / Openbox).

---

## 1. Executive Summary

- **Observed Symptom:**
  - While typing rapid Korean consonants/syllables (`ㄲㄲㅁㄴㅇ...`, `ㅁㅇㅁㄴㅇ...`) in Chromium web views (Discord Slate.js `contenteditable`, plain `contenteditable`, plain `<textarea>`) and Electron (Antigravity):
    1. The composition underline occasionally **sticks at an earlier character** (e.g., index `0` `ㄲ` in Discord while text continues to `ㄲㄲㅁㄴㅇㄴㅁㅇㄴㅁㅇㄴㅇ|`, or 1 character behind at `ㄴ` in Antigravity while caret is at `ㅇ|`).
    2. During fast typing, the underline briefly **flashes/jumps 1 character backward for ~1 frame** across all input modes.
  - In **Chromium's address bar (Omnibox — Browser Process native Aura Views `Textfield`)**, the issue **never occurs**.
- **Verdict:** **Upstream Chromium Blink Renderer bug** (`InputMethodController` / `DocumentMarker::kComposition` paint invalidation & Browser↔Renderer Mojo IPC frame boundary), **not** an IME (`my-ime`), IBus, D-Bus, or GPU driver bug.
- **Implication for `my-ime` & Other IMEs:** Because the issue reproduces identically with zero DOM/selection anomalies even when bypassing IBus/D-Bus entirely via synchronous native GTK3 (`GTK_IM_MODULE=my-ime`), any standard Korean IME emitting normal `commit` + `preedit` transitions into Chromium on Linux X11 (`fcitx5`, `ibus-hangul`, `my-ime`, and `kime` except where GTK3 `gdk_event_put` timing differs) hits the same Blink renderer path. *(Note: `fcitx5` and `kime` binaries were not executed side-by-side in this session; conclusion is derived from proving 100% clean DOM/protocol output across 3 independent `my-ime` paths.)*

---

## 2. Test Environment

- **Display / WM / DE:** X11 (`DISPLAY=:0`), Openbox, LXQt
- **Session Env:**
  ```env
  XMODIFIERS=@im=my-ime
  IBUS_USE_PORTAL=1
  GTK_IM_MODULE=ibus
  QT_IM_MODULE=ibus
  QT_IM_MODULES=ibus
  ```
- **Apps Tested:**
  - `Helium 0.23.4.1 (Chromium 159.0.8154.112)` (verified via `/proc/<pid>/maps` to load GTK3 `libgtk-3.so`)
  - Antigravity (VS Code / Electron)
  - Discord Web (Chromium / Slate.js `contenteditable`)
- **IBus / GTK Runtime:** `IBus 1.5.35`, `/usr/lib64/gtk-3.0/3.0.0/immodules/im-ibus.so`, and local `frontends/gtk/build/gtk3/im-my-ime.so`

---

## 3. Controlled A/B Isolation Matrix

Each Chromium test instance was launched with an isolated `--user-data-dir`, `--no-first-run`, and `--enable-logging=stderr` against a diagnostic page logging every `keydown`, `compositionstart`, `compositionupdate`, `compositionend`, `beforeinput`, `input`, and `Selection` range alongside `dbus-monitor --session "interface='org.freedesktop.IBus.InputContext'"`.

| Test Case | IM Path / Protocol | Preedit Signal Order | GPU | Captured DOM Events | DOM / Selection Anomalies | Visual Underline Bug |
|---|---|---|---|---:|---:|---|
| **1. `ibus-async`** (baseline) | `im-ibus.so` (async D-Bus) → `my-ime-ibus` | `CommitText` → `UpdatePreeditTextWithMode` | On | 690 | **0** | Reproduces (`contenteditable`) + 1-frame backward jump |
| **2. `ibus-sync`** | `im-ibus.so` (`IBUS_ENABLE_SYNC_MODE=1`, `PostProcessKeyEvent`) → `my-ime-ibus` | `CommitText` → `UpdatePreeditTextWithMode` | On | 1,926 | **0** | 1-frame backward jump on fast typing |
| **3. `gtk-native`** | `frontends/gtk` (`im-my-ime.so`, **0% IBus / 0% D-Bus**, synchronous) | `preedit-end` → `commit` → `preedit-start` → `preedit-changed` | On | 941 | **0** | Reproduces in **both `contenteditable` and plain `<textarea>`** |
| **4. `ibus-async --disable-gpu`** | Same as #1 | Same as #1 | Off | 1,146 | **0** | Reproduces unchanged |
| **5. `gtk-native --disable-gpu`** | Same as #3 | Same as #3 | Off | 462 | **0** | Reproduces unchanged |
| **6. Chromium Omnibox** | Same as #1 (Browser Process Views `Textfield`) | Same as #1 | On | — | — | **Does not reproduce** |

Total verified DOM events across all 5 Renderer runs: **5,165 events, 0 protocol/DOM/selection anomalies**.

---

## 4. Wire & DOM Evidence

### 4.1 IBus Protocol Boundary Check (`frontend-ibus` & `frontends/gtk`)
- Neither IBus (`UpdatePreeditTextWithMode`) nor GTK (`get_preedit_string`) carries any document-absolute offset; underline attributes are strictly relative to the active 1-character preedit string:
  - `frontend-ibus` (`crates/frontend-ibus/src/ibus_types.rs`): `IBusAttribute(UNDERLINE=1, SINGLE=1, start=0, end=text.chars().count())` (`0..1`).
  - `frontends/gtk` (`frontends/gtk/common.h`): `PangoAttribute(PANGO_UNDERLINE_SINGLE, start=0, end=strlen(text))` (`0..3` UTF-8 bytes) and `cursor_pos = g_utf8_strlen(text)` (`1`).
- Captured D-Bus traffic confirmed valid wire sequences (`944 ProcessKeyEvent`, `120 CommitText`, `226 UpdatePreeditTextWithMode`, `29 HidePreeditText`).

### 4.2 Blink DOM Event Sequence (Identical Across `ibus-async`, `ibus-sync`, `gtk-native`)
Every syllable transition (e.g., `ㄴ` → `ㅇ` on `KeyD`) arrived at Blink in textbook order with exact selection ranges:

```text
keydown            key="Process" code=KeyD composing=true   | sel=36..36 text="...ㄴ"
compositionupdate  data="ㄴ"                                 | sel=35..36 text="...ㄴ"
beforeinput        insertCompositionText data="ㄴ"           | sel=35..36 text="...ㄴ"
input              insertCompositionText data="ㄴ"           | sel=36..36 text="...ㄴ"
compositionend     data="ㄴ"                                 | sel=36..36 text="...ㄴ"
compositionstart   data=""                                   | sel=36..36 text="...ㄴ"
compositionupdate  data="ㅇ"                                 | sel=36..36 text="...ㄴ"
beforeinput        insertCompositionText data="ㅇ"           | sel=36..36 text="...ㄴ"
input              insertCompositionText data="ㅇ"           | sel=37..37 text="...ㄴㅇ"
```

---

## 5. Eliminated Hypotheses & Root Cause

1. **Ruled out `frontend-ibus` / `im-ibus.so` / session D-Bus:** Reproduces identically in `gtk-native` (`im-my-ime.so`), which removes IBus and D-Bus completely and emits synchronous `preedit-end` before `commit`.
2. **Ruled out async IBus signal races:** Reproduces in both `IBUS_ENABLE_SYNC_MODE=1` and synchronous `gtk-native`.
3. **Ruled out web-editor-only (Slate.js/Lexical) causes:** Reproduces in a bare `<textarea>` with zero framework JS, though rich-text `contenteditable` editors (Discord/Antigravity) make stale markers stick longer when DOM reconciliation runs mid-composition.
4. **Ruled out GPU / Mesa / NVIDIA driver rasterization:** Reproduces unchanged under `--disable-gpu` (software rasterization/compositing).
5. **Isolated root cause:** Occurs **only** in Chromium's **Blink Renderer Process** (never in the Browser Process Omnibox `ui::Textfield`), even when DOM `composition*` and `Selection` states are 100% consistent — pointing directly to Blink's **`DocumentMarker::kComposition` paint invalidation / text fragment decoration caching** across rapid `ImeCommitText` → `ImeSetComposition` transitions.

---

## 6. Action Policy for `my-ime`

- **Do NOT add Chromium/Blink workarounds** in `crates/engine`, `crates/daemon`, `crates/frontend-ibus`, or `frontends/gtk` for this symptom (it is purely renderer-side painting inside Blink).
- *(Unrelated hygiene note observed during audit)*: `crates/frontend-ibus` still uses multi-threaded `#[tokio::main]` with default `zbus` `#[interface]` (`spawn = true`), whereas `crates/frontend-ibus-engine` uses `current_thread` + `spawn = false`. Harmonizing `frontend-ibus` to `spawn = false` is a separate optional cleanliness improvement and is **not** related to this Blink underline bug.
