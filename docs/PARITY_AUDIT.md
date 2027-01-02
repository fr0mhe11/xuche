# M4.5 Protocol Parity Audit (`my-ime` vs `fcitx5` / `kime`)

- **Scope:** 6 frontends (`frontend-wayland`, `frontend-ibus`, `frontend-ibus-engine`, `frontend-xim`, `frontends/gtk`, `frontends/qt`) + `crates/engine` / `crates/config`
- **Legend:** `✅` Parity met · `⚠️` Partial / edge-case bug · `❌` Missing or high-impact bug
- **Status:** **Batch 1 (P0) ✅** · **Batch 2 (P1) ✅** · **Batch 3 (P2) ✅** *(M4.5 완료)*

---

## 1. 6×6 Protocol Parity Matrix

| Frontend | 1. Key Repeat | 2. Commit → Preedit 순서 | 3. 비밀번호/비입력창 방어 | 4. Reset / FocusOut Flush | 5. Preedit 오프셋 & 빈 문자열 잔상 | 6. 모디파이어 & 한/영 토글 |
|---|---|---|---|---|---|---|
| **`frontend-wayland`** (`v1` + `v2`) | **✅** `RepeatController` + `poll` 구현 (`repeat.rs`, `main.rs`). *(P0)* `bypassed` 반복 취소 시 합성 `KeyState::Released` 송신, `KeyState::Repeated(2)` 정규화 및 delay 유지 | **✅** v1: `commit_string` → `preedit_*` (`v1.rs`). v2: `commit_string` + `set_preedit_string(len, len)` 단일 `commit(serial)`; 동일 preedit 반복(`ㄱ+ㄱ`)만 `Done` ack(16ms 폴백)으로 2-`done()` 분할 (`v2.rs`) | **✅** *(P0)* v1/v2 `ContentType` (`Password=8`, `Pin=9`, `HiddenText=0x40`) 즉시 bypass, `Deactivate` 시 자동 초기화 (`v1.rs`, `v2.rs`, `main.rs`) | **✅** *(P0)* v1 `on_deactivate` 중복 `commit_string` 제거 (`preedit_string` 폴백 사용, `kime` 일치). v2 `on_done` + `TextChangeCause::Other` 조합 리셋 (`v2.rs`) | **✅** UTF-8 바이트 길이(`text.len()`), v2 끝 커서 `(len, len)`, clear 시 `set_preedit_string` 생략으로 `NULL` 전달(GTK4 `preedit-end` / 선택 영역 교체 보장), `None` 무전송(bare `commit` 차단). *(P1)* `!client.is_connected()` Fail-Open 시 `clear_stale_preedit()` | **✅** XKB `SHIFT/CTRL/ALT/LOGO/CAPS` + `+8` 분리 (`xkb.rs`). *(P2)* opt-in `toggle_modifier_on_release`(`handled: false` 대칭 유지) + `ISO_Level3_Shift` |
| **`frontend-ibus`** (Standalone D-Bus) | **✅** 클라이언트/컴포지터 주도 반복 (`context.rs`) | **✅** `CommitText` → (동일 preedit 캐시 무효화 시에만 빈 `UpdatePreedit`) → 신규 `UpdatePreeditText(WithMode)` / `HidePreeditText`, `ProcessKeyEvent` 반환 전 동기 송신 (`ibus_types.rs`, `context.rs`) | **✅** *(P0)* `SetContentType` 메서드 및 `ContentType` 프로퍼티 구현, `IBusInputPurpose::Password(8)`/`Pin(9)` 즉시 bypass (`context.rs`, `ibus_types.rs`) | **✅** *(P0)* `ClientCommitPreedit=true` 시 `focus_out`/`reset`에서 중복 `CommitText` 억제 (`plan_flush_signals`) | **✅** 유니코드 문자 수(`chars().count()`), `None` 무전송. *(P1)* `last_preedit` 추적 후 `Some("")` 시 빈 `UpdatePreeditText(WithMode)("", 0, false)` → `HidePreeditText` 순 송신 (미표시 시 생략) | **✅** `SHIFT/LOCK/CTRL/MOD1/SUPER\|MOD4/RELEASE` 및 evdev `keycode` (`ibus_types.rs`). *(P2)* `toggle_modifier_on_release` + `ISO_Level3_Shift` |
| **`frontend-ibus-engine`** (GNOME `ibus-daemon`) | **✅** `ibus-daemon`/컴포지터 주도 반복 + `ConsumedRepeatTracker`로 `handled: true→false` 전환 반복 틱을 `ForwardKeyEvent(PRESS+RELEASE)`로 전달 (`ibus_types.rs`, `engine.rs`) | **✅** 사전 직렬화(batch pre-marshal) 후 `CommitText` → 신규 4인자 `UpdatePreeditText(vubu)` 연속 송신(단일 `done()` 무플리커); 동일 preedit 반복(`ㄱ+ㄱ`)만 `CommitText + UpdatePreedit("", 0, false, 0)` 후 새 `UpdatePreedit`을 `ProcessKeyEvent` 반환 뒤 `SetSurroundingText`/`SetCursorLocation` ack(미수신 앱 16ms 폴백)에서 송신해 Chromium 단일 `done()` 드롭 방지 (`ibus_types.rs`, `engine.rs`) | **✅** `ContentType` 프로퍼티 / `SetContentType` `IBusInputPurpose::Password(8)`/`Pin(9)` 즉시 bypass, `FocusOut`/`Disable` 시 리셋, *(P0)* 조합 중 전환 시 `silent_reset` (`engine.rs`, `ibus_types.rs`) | **✅** *(P0)* `IBUS_ENGINE_PREEDIT_COMMIT(1)` + `FocusOut`/`Reset`/`Disable` 무음 리셋 (`plan_silent_reset_actions`, `ibus-hangul` 표준) | **✅** 유니코드 문자 수(`chars().count()`), `None` 무전송. *(P1)* `ProcessKeyEvent` 중 `Some("")`는 `fcitx5`/`ibus-hangul` 일치 단일 `UpdatePreeditText("", 0, false, 0)` 송신, `Reset`/`FocusOut`에만 `HidePreeditText` 병행 | **✅** `parse_ibus_state` 5종 모디파이어 + `RELEASE` (`ibus_types.rs`). *(P2)* `toggle_modifier_on_release` + `ISO_Level3_Shift` |
| **`frontend-xim`** (X11/XWayland) | **✅** X11 서버 주도 반복 (`handler.rs`) | **✅** 기존 preedit clear → `Commit(sync=true)` → `XIM_SYNC_REPLY` → 신규 `PreeditStart`+`Draw` (`session.rs`) | **✅ (N/A)** XIM 1.0 스펙상 ContentType 속성 없음 (클라이언트 책임) | **✅** `ResetIC` 단일 `XIM_RESET_IC_REPLY`, `UnsetFocus` 비동기 flush + Fail-Open 잔상 정리 (`handler.rs`) | **✅** 유니코드 문자 수(`chars().count()`), `PreeditTracker` + Fail-Open 강제 clear (`keymap.rs`, `handler.rs`) | **✅** 동적 `GetModifierMapping` + XKB 그룹 + `keycode - 8` + 비동기 `KeyRelease` (`keymap.rs`, `session.rs`). *(P2)* `toggle_modifier_on_release` + `ISO_Level3_Shift` |
| **`frontends/gtk`** (GTK3 + GTK4) | **✅** GTK/GDK 주도 반복 (`gtk3.c`, `gtk4.c`) | **✅** 기존 preedit clear → `"commit"` → 신규 preedit, `g_object_ref` 보호 (`common.h`) | **✅** *(P0)* `"input-purpose"` `PASSWORD`/`PIN` 감지 시 preedit reset 후 `self->fallback` 위임(없으면 `FALSE` 반환) (`common.h`, `gtk3.c`, `gtk4.c`) | **✅** *(P1)* `reset_generation`으로 `"commit"` 중 재진입 `reset()` 시 stale `preedit_copy` 복원 차단, `!my_ime_client_is_connected()` Fail-Open 시 잔여 preedit 강제 clear (`common.h`) | **✅** `cursor_pos = g_utf8_strlen` + Pango `end_index = strlen`, `preedit_visible` 추적 (`common.h`) | **✅** *(P1)* GTK3 `GDK_SUPER_MASK \| GDK_MOD4_MASK` 동시 확인 (`common.h`), `hardware_keycode - 8` 일치. *(P2)* `toggle_modifier_on_release` + `ISO_Level3_Shift` |
| **`frontends/qt`** (Qt6) | **✅** Qt/컴포지터 주도 반복 (`input_context.cpp`). *(P2)* 토글 키 직후 `isAutoRepeat()` 억제(`Key_Backspace` 및 일반/방향키 반복 제외, Release/다른키/FocusOut/Reset 시 초기화) | **✅** `commitEvent` 선행 → 별도 `preeditEvent` 후행 (KDE Bug 525233 회피, `input_context.cpp`) | **✅** *(P0)* `Qt::ImhHiddenText` 및 유효한 `ImEnabled == false`만 차단 (`ImhSensitiveData` 허용), 비입력/비밀번호 위젯 `focus_in` 억제 (`input_context.cpp`) | **✅** *(P0/P1)* `has_focus_object_`로 파괴 위젯 `focus_out` 누수 차단, `reset()`은 `focus_object_` 우선, `!my_ime_client_is_connected()` Fail-Open 시 잔여 preedit 강제 clear (`input_context.cpp`) | **✅** `QString::length()`(UTF-16, Qt 규약 일치), `Some("")` clear, `None` 무전송. *(P2)* `hasCommit && !hasPreedit` 시 `current_preedit_.clear()` 방어 정리 | **✅** `Shift/Ctrl/Alt/Meta/CapsLock(1<<1)` 및 `nativeScanCode - 8`. *(P2)* `nativeVirtualKey()==0` 폴백(`Return/BackSpace/Tab/Escape/Space/Hangul`/ASCII), `toggle_modifier_on_release` + `ISO_Level3_Shift` |

---

## 2. `crates/engine` & `crates/config` 공통 감사 결과

| 항목 | 상태 | 근거 (`file:line`) | 실전 동작 |
|---|---|---|---|
| **CapsLock 정규화** | **✅** | `crates/engine/src/dubeolsik.rs:34-47` | `CAPS_LOCK` 단독 활성 시 대문자 keysym을 소문자 자모로 정상 정규화 (`SHIFT` 동시 입력 시 쌍자음/이중모음 유지) |
| **단축키/비조합 키 flush+bypass** | **✅** | `crates/engine/src/lib.rs:124-160` | 단독 모디파이어 press는 preedit 유지, `CTRL/ALT/SUPER` 단축키 및 Enter/Space/화살표는 항상 flush + `handled: false` |
| **`Alt_R` 모디파이어 단독 Release 토글 (opt-in)** | **✅** *(P2)* | `crates/config/src/lib.rs:235`, `crates/engine/src/lib.rs:85-120` | 기본 `toggle_modifier_on_release = false`(기존 Press 즉시 토글 100% 호환); `true` 설정 시 모디파이어 토글 Press는 bypass + 동일 키 OS 반복 유지, 다른 키/`Reset`/`FocusOut` 시 취소, 단독 Release 시 flush+토글 및 `handled: false` 반환(Wayland/X11 press/release 대칭) |
| **`ISO_Level3_Shift`(AltGr) 지원** | **✅** *(P2)* | `crates/protocol/src/keysym.rs:25,48`, `crates/config/src/lib.rs:73-135` | `ISO_Level3_Shift` (`altgr` 별칭) 파싱·포맷·`self_modifier_for_keysym` 지원 완료 |

---

## 3. 수정 배치 이력 (P0 / P1 / P2)

### Batch 1 (P0) — 완료 ✅
1. **비밀번호/PIN 필드 즉시 Bypass:** `frontends/gtk`, `crates/frontend-ibus`, `crates/frontend-wayland` (v1/v2 `Deactivate` 시 초기화 포함), `frontends/qt` (`ImhHiddenText` + 유효 `ImEnabled == false` 중심).
2. **FocusOut / Reset 이중 커밋 및 유실·누수 차단:** `crates/frontend-ibus` (`ClientCommitPreedit` 중복 커밋 억제), `crates/frontend-wayland` (v1 `on_deactivate` 중복 커밋 제거), `crates/frontend-ibus-engine` (`IBUS_ENGINE_PREEDIT_COMMIT(1)` + 무음 리셋), `frontends/qt` (파괴 위젯 `focus_out` + `reset()` 타겟 우선순위).
3. **Wayland Key Repeat 키 끼임(`virtual_keyboard_v1`) 방지:** `bypassed` 반복 취소 시 합성 `KeyState::Released` 송신 + `KeyState::Repeated(2)` 정규화.

### Batch 2 (P1) — 완료 ✅
4. **IBus / IBus-Engine 빈 Preedit(`Some("")`) 버퍼 잔상 방지:** 컨텍스트/엔진별 `preedit_visible: Arc<AtomicBool>` 추적, `Some("")`이고 기존 표시 중일 때만 빈 `UpdatePreeditText(WithMode)("", 0, false, ...)` → `HidePreeditText` 순 송신 (미표시 시 생략).
5. **GTK3 `GDK_MOD4_MASK` Super 매핑 누락 & GTK 재진입 방어:** `GDK_SUPER_MASK | GDK_MOD4_MASK` 동시 확인 + `reset_generation` 카운터로 `"commit"` 중 재진입 `reset()` 시 stale `preedit_copy` 차단.
6. **GTK / Qt / Wayland Fail-Open 단절 시 유령 Preedit 정리:** `client-sdk-ffi`에 `my_ime_client_is_connected()` 노출, 실제 데몬 단절(`!is_connected()`)일 때만 로컬 잔여 preedit 강제 clear (단독 Shift/Ctrl bypass 유지).

### Batch 3 (P2) — 완료 ✅
7. **`Alt_R` 모디파이어 단독 토글 (opt-in `toggle_modifier_on_release`) & `ISO_Level3_Shift` 지원:** `crates/config` 파싱/설정 및 `crates/engine` `pending_release_toggle` 상태 머신(동일 키 반복 유지, 다른 키/`Reset`/`FocusOut` 취소, 단독 Release 시 `handled: false` 대칭 반환) + 단위 테스트.
8. **Qt 방어 보강:** `frontends/qt/input_context.cpp` — `hasCommit && !hasPreedit` 시 `current_preedit_.clear()`, `nativeVirtualKey() == 0` 폴백, 토글 응답 직후 동일 키 `isAutoRepeat()` 억제(`Qt::Key_Backspace` 및 일반/방향키 반복 제외).

---

## 4. 입력창 ContentType / InputPurpose 레퍼런스 (프로토콜별 매핑)

> 매직 넘버 오기입으로 브라우저 주소창(`URL=5`)·이메일(`EMAIL=6`)·터미널(`TERMINAL=10`)·시크릿창(`PRIVATE=0x800`) 등이 비밀번호창으로 오인되지 않도록 프로토콜별 공식 값을 단일 기준으로 유지합니다.

### 4.1 `IBusInputPurpose` (`ibustypes.h` / `IBusInputPurpose` Rust enum)

| 값 | 심볼 | 대표 입력창 예시 | IME 처리 |
|---:|---|---|---|
| `0` | `FREE_FORM` | 일반 텍스트 입력창 | 조합 활성 |
| `1` | `ALPHA` | 영문/문자 필드 | 조합 활성 |
| `2` | `DIGITS` | 숫자 전용 | 조합 활성 |
| `3` | `NUMBER` | 숫자(부호/소수점) | 조합 활성 |
| `4` | `PHONE` | 전화번호 | 조합 활성 |
| `5` | `URL` | **브라우저 주소창/검색창 (Chromium omnibox 등)** | **조합 활성 (우회 금지)** |
| `6` | `EMAIL` | 이메일 입력창 | **조합 활성 (우회 금지)** |
| `7` | `NAME` | 이름 입력창 | 조합 활성 |
| **`8`** | **`PASSWORD`** | **비밀번호 입력창** | **즉시 Bypass + silent reset** |
| **`9`** | **`PIN`** | **PIN 입력창** | **즉시 Bypass + silent reset** |
| `10` | `TERMINAL` | 터미널 에뮬레이터 | **조합 활성 (우회 금지)** |
| `11` | `DATE` | 날짜 | 조합 활성 |
| `12` | `TIME` | 시간 | 조합 활성 |
| `13` | `DATETIME` | 날짜+시간 | 조합 활성 |

### 4.2 프로토콜별 Hint / 우회 기준 비교

| 프로토콜 | 반드시 Bypass (비밀번호/숨김) | 절대 Bypass 금지 (오탐 주의) |
|---|---|---|
| **IBus** (`ibustypes.h`) | `purpose`: `PASSWORD (8)`, `PIN (9)` (`hints`: `HIDDEN_TEXT = 0x1000`) | `URL (5)`, `EMAIL (6)`, `TERMINAL (10)`, `hints`: `UPPERCASE_SENTENCES (0x40)`, `PRIVATE (0x800)` (시크릿 창 주소창) |
| **Wayland** (`text-input v1/v2/v3`) | `purpose`: `Password (8)`, `Pin (9)`, `hint`: `HiddenText (0x40)` | `Url (5)`, `Email (6)`, `Terminal`, `hint`: `SensitiveData` (시크릿/프라이빗 탭) |
| **GTK3 / GTK4** | `GTK_INPUT_PURPOSE_PASSWORD`, `GTK_INPUT_PURPOSE_PIN` | `GTK_INPUT_PURPOSE_URL`, `GTK_INPUT_PURPOSE_EMAIL`, `GTK_INPUT_PURPOSE_TERMINAL` |
| **Qt6** | `Qt::ImhHiddenText`, 유효한 `ImEnabled == false` | `Qt::ImhSensitiveData` (검색/시크릿/URL 창에서 설정됨) |

> **주의:** `0x40` 비트는 Wayland `ContentHint`에서는 `HiddenText`이지만, **IBus `IBusInputHints`에서는 `UPPERCASE_SENTENCES`**(일반 입력창에서도 빈번하게 전달됨)이므로 두 비트마스크를 혼용하면 안 됩니다.
