# M4.5 Protocol Parity Audit (`my-ime` vs `fcitx5` / `kime`)

- **Scope:** 6 frontends (`frontend-wayland`, `frontend-ibus`, `frontend-ibus-engine`, `frontend-xim`, `frontends/gtk`, `frontends/qt`) + `crates/engine` / `crates/config`
- **Legend:** `✅` Parity met · `⚠️` Partial / edge-case bug · `❌` Missing or high-impact bug

---

## 1. 6×6 Protocol Parity Matrix

| Frontend | 1. Key Repeat | 2. Commit → Preedit 순서 | 3. 비밀번호/비입력창 방어 | 4. Reset / FocusOut Flush | 5. Preedit 오프셋 & 빈 문자열 잔상 | 6. 모디파이어 & 한/영 토글 |
|---|---|---|---|---|---|---|
| **`frontend-wayland`** (`v1` + `v2`) | **⚠️** `RepeatController` + `poll` 구현 (`repeat.rs:64-156`, `main.rs:479-481,559-561,581-639`). 단 ① `bypassed` 반복 중 `Deactivate`/`Reset`/다른키 시 `Released` 미송신 → `virtual_keyboard_v1` 키 끼임 위험 (`main.rs:244,399-407,429-431,513-516`), ② `KeyState::Repeated(2)`가 delay 리셋 + `raw_state=2` 전달 (`main.rs:198,226,232,240`) | **✅** v1: `commit_string` 선행 → `preedit_*` 후행 (`v1.rs:107-136`). v2: double-buffered `set_preedit_string` + `commit_string` + 단일 `commit(serial)` (`v2.rs:144-199`) | **❌** `zwp_input_method_context_v1::Event::ContentType` (`main.rs:418-438`) 및 `zwp_input_method_v2::Event::ContentType` (`main.rs:501-527`) 미처리 — `Password(8)`/`Pin(9)` 필드에서 한글 조합 발생 | **⚠️** v1 `on_deactivate`가 `ctx.commit_string` 재전송 (`v1.rs:62-68`) — `preedit_string(serial, text, text)`가 이미 commit 폴백 문자열을 전달(`v1.rs:118`)하므로 **이중 커밋 위험** (`kime` `state.rs:927-935`는 미전송). v2 `on_done`은 스펙대로 폐기 (`v2.rs:97-118`) | **✅** v1/v2 모두 UTF-8 바이트 길이(`text.len()`) 정확 (`v1.rs:115-118`, `v2.rs:167-168`). `Some("")` 정리 및 `None` 무전송(v2 bare `commit` 차단, `v2.rs:149-156`). *(미세: Fail-Open 시 `last_preedit` 잔상)* | **⚠️** XKB `SHIFT/CTRL/ALT/LOGO/CAPS` + `+8` 분리 정확 (`xkb.rs:12-17,101-125,138-151`). 엔진의 `Alt_R` Press 즉시 토글 충돌 상속 |
| **`frontend-ibus`** (Standalone D-Bus) | **✅** 클라이언트/컴포지터 주도 반복 (`context.rs:109-145`). *(참고: `Shift+Space` OS 자동반복 시 토글 진동)* | **✅** `CommitText` 선행 → `UpdatePreeditText(WithMode)` / `HidePreeditText` 후행, `ProcessKeyEvent` 반환 전 동기 송신 (`ibus_types.rs:133-155`, `context.rs:64-103,142-144`) | **❌** `SetContentType` 메서드 (`context.rs:241-242`)와 `ContentType` 프로퍼티 (`context.rs:258-259`) 모두 빈 스텁 — `PASSWORD(5)`/`PIN(6)` 미차단 (`context.rs:109-145`) | **❌** `UpdatePreeditTextWithMode`에 `IBUS_PREEDIT_COMMIT(1)` 전송 (`context.rs:84-90`)하면서 `focus_out`/`reset`이 `CommitText`를 재방출 (`context.rs:163-205`) → **GTK3 `im-ibus` 포커스 이탈/클릭 시 이중 커밋(`한한`)** | **⚠️** 유니코드 문자 수(`chars().count()`) 정확 (`ibus_types.rs:103,148`), `None` 무전송. 단 `Some("")` 시 `HidePreeditText`만 송신하고 빈 `UpdatePreeditText(WithMode)("", 0, false)` 미송신 → Qt/GTK IBus 클라이언트 버퍼 잔상 위험 (`context.rs:95-97`) | **⚠️** `SHIFT/LOCK/CTRL/MOD1/SUPER\|MOD4/RELEASE` 정확 (`ibus_types.rs:27-46`), `keycode`는 libibus evdev 규약 일치 (`context.rs:124`). 엔진 `Alt_R` 충돌 상속 |
| **`frontend-ibus-engine`** (GNOME `ibus-daemon`) | **✅** `ibus-daemon`/컴포지터 주도 반복 (`engine.rs:119-160`). *(참고: `Shift+Space` OS 반복 토글 진동)* | **✅** `CommitText` 선행 → 4인자 `UpdatePreeditText(vubu)` / `HidePreeditText` 후행 (`ibus_types.rs:208-227`, `engine.rs:64-99,157-159`) | **✅** `SetContentType`으로 `PASSWORD(5)`/`PIN(6)` 즉시 bypass 및 `FocusOut`/`Disable` 시 초기화 (`ibus_types.rs:30-42`, `engine.rs:124-127,183-184,209,234-237`). *(미세: 조합 중 목적 전환 시 active preedit flush 없음)* | **⚠️** `IBUS_ENGINE_PREEDIT_CLEAR(0)` 사용 (`ibus_types.rs:23`) + `FocusOut`/`Reset`에서 `CommitText` 방출 (`engine.rs:178-206`) → GNOME Shell/`ibus-daemon`에서 `FocusOut` 커밋 유실 또는 마우스 클릭 시 새 커서 위치 오삽입 위험 (`ibus-hangul` 표준은 `COMMIT(1)` + 무음 reset) | **⚠️** 유니코드 문자 수(`chars().count()`) 정확 (`ibus_types.rs:124,220`), `None` 무전송. 단 `Some("")` 시 `HidePreeditText`만 송신하고 `UpdatePreeditText("", 0, false, mode)` 미송신 → `BusInputContext` 내부 버퍼 잔상 위험 (`engine.rs:93-95`) | **⚠️** `parse_ibus_state` 5종 모디파이어 + `RELEASE` 정확 (`ibus_types.rs:47-66`). 엔진 `Alt_R` 충돌 상속 |
| **`frontend-xim`** (X11/XWayland) | **✅** X11 서버 주도 반복 (`handler.rs:312-322`) | **✅** 기존 preedit clear(`Draw("")`+`Done`) → `Commit(sync=true)` → `XIM_SYNC_REPLY` 대기 → 신규 `PreeditStart`+`Draw` (`session.rs:185-204`) | **✅ (N/A)** XIM 1.0 스펙에 ContentType/Purpose 속성 없음 (클라이언트 측 XIC 우회 책임) | **✅** `ResetIC`: wire preedit clear + `XIM_RESET_IC_REPLY` 단일 반환(이중 커밋 없음, `handler.rs:246-265`). `UnsetFocus`: 비동기 flush + Fail-Open 잔상 정리 (`handler.rs:273-297`) | **✅** 유니코드 문자 수(`chars().count()`) 정확 (`keymap.rs:344-354`). `PreeditTracker`가 wire 상태 정확 추적, `Some("")` 정상 clear, `None` 무전송, Fail-Open 강제 clear (`handler.rs:185-189`) | **⚠️** 동적 `GetModifierMapping` + XKB 그룹 + `keycode - 8` + 비동기 `KeyRelease` 정확 (`keymap.rs:29-31,52-131`, `session.rs:212-219`). 엔진 `Alt_R` 충돌 상속 |
| **`frontends/gtk`** (GTK3 + GTK4) | **✅** GTK/GDK 주도 반복 (`gtk3.c:10-37`, `gtk4.c:12-40`) | **✅** 기존 preedit clear → `"commit"` → 신규 preedit, `g_object_ref` 보호 (`common.h:84-112`) | **❌** GTK3/GTK4 모두 `GtkIMContext`의 `"input-purpose"` (`GTK_INPUT_PURPOSE_PASSWORD` / `PIN`) 미검사 (`gtk3.c:10-37`, `gtk4.c:12-40`) — 비밀번호 입력창에서 한글 조합 발생 | **⚠️** 정상 `focus_out`/`reset`은 깔끔 (`common.h:146-161`). 단 ① `"commit"` 핸들러 내 재진입 `reset()` 발생 시 stale `preedit_copy`가 유령 preedit 부활 (`common.h:94-103`), ② 데몬 단절(Fail-Open) 시 밑줄 preedit 잔상 영구 고착 (`common.h:84-106`) | **✅** `cursor_pos = g_utf8_strlen`(유니코드 문자 수) + Pango `end_index = strlen`(UTF-8 바이트) 정확 (`common.h:186-215`). `preedit_visible`로 `Some("")` 정상 종료 및 `None` 무전송 (`common.h:60-76`) | **⚠️** **GTK3에서 `GDK_MOD4_MASK` 누락** (`common.h:45-47`이 `GDK_SUPER_MASK`만 확인 → X11 `Super+<키>` 우회 실패 가능). `hardware_keycode - 8` 일치 (`common.h:22-25`). 엔진 `Alt_R` 충돌 상속 |
| **`frontends/qt`** (Qt6) | **✅** Qt/컴포지터 주도 반복 (`input_context.cpp:194-227`). *(참고: `isAutoRepeat()` 미검사로 `Shift+Space` 반복 시 토글 진동)* | **✅** `commitEvent` 선행 → 별도 `preeditEvent` 후행 (KDE Bug 525233 회피, `input_context.cpp:114-141`) | **⚠️** `ImhHiddenText` 검사 있으나 (`input_context.cpp:76`): ① `cachedAccepted \|\| ImEnabled`가 `ImEnabled == false`(read-only/비입력 위젯)를 차단 못함 (`input_context.cpp:79`), ② `objectAcceptsInputMethod` 전에 `setFocusObject` → `focus_in` 호출 (`input_context.cpp:211-217`), ③ `ImhSensitiveData` 단독 차단 시 QtWebEngine 시크릿 탭 한글 입력 차단 위험 | **⚠️** ① 이전 포커스 위젯 파괴 시 `QPointer`가 null 되어 `my_ime_client_focus_out` 미호출 → **데몬 잔여 preedit이 다음 위젯으로 누수** (`input_context.cpp:234-240`), ② `reset()`이 `focus_object_`보다 `QGuiApplication::focusObject()` 우선 (`input_context.cpp:150-154`), ③ Fail-Open 단절 시 preedit 잔상 (`input_context.cpp:101-104`) | **✅** `QString::length()`(UTF-16 코드 유닛, Qt `QInputMethodEvent::Attribute` 규약 일치, `input_context.cpp:47-66`). `Some("")` 정상 clear, `None` 무전송 (`input_context.cpp:101-141`). *(미세: `hasCommit && !hasPreedit` 시 `current_preedit_` 방어 초기화 권장)* | **⚠️** `Shift/Ctrl/Alt/Meta(Super)/CapsLock(1<<1)` 및 `nativeScanCode - 8` 대체로 일치 (`input_context.cpp:19-44,221-225`). 단 `nativeVirtualKey() == 0` 폴백 부재, `isAutoRepeat()` 미가드, 엔진 `Alt_R` 충돌 상속 |

---

## 2. `crates/engine` & `crates/config` 공통 감사 결과

| 항목 | 상태 | 근거 (`file:line`) | 실전 영향 |
|---|---|---|---|
| **CapsLock 정규화** | **✅** | `crates/engine/src/dubeolsik.rs:34-47` | `CAPS_LOCK` 단독 활성 시 대문자 keysym을 소문자 자모로 정상 정규화 (`SHIFT` 동시 입력 시 쌍자음/이중모음 유지) |
| **단축키/비조합 키 flush+bypass** | **✅** | `crates/engine/src/lib.rs:96-135` | 단독 모디파이어 press는 preedit 유지, `CTRL/ALT/SUPER` 단축키 및 Enter/Space/화살표는 항상 flush + `handled: false` |
| **`Alt_R` 단축키 충돌 (Press 즉시 토글)** | **⚠️** | `crates/engine/src/lib.rs:78-94`, `crates/config/src/lib.rs:58-77,235-241` | `Alt_R`이 기본 토글 키이며 `pressed == true`에서 즉시 소비·토글 → `Alt_R+Tab`/`Alt_R+F4`/`Alt_R+Left` 입력 시 원치 않는 한/영 전환 및 preedit flush 발생. 또한 `pressed == false`를 무조건 bypass(`lib.rs:79`)해 release 기반 모디파이어 단독 토글(`fcitx5` 방식) 불가 |
| **`ISO_Level3_Shift`(AltGr) 미지원** | **⚠️** | `crates/protocol/src/keysym.rs:48`, `crates/config/src/lib.rs:79-109` | 일부 KR/EU XKB 레이아웃에서 오른쪽 Alt가 `ISO_Level3_Shift(0xfe03)`로 보고되나 설정 파서에 키 이름 미등록 |
| **토글 키 자동반복 진동** | **⚠️** | `crates/engine/src/lib.rs:84-93` | `Shift+Space`를 길게 누를 때 OS/툴킷 자동반복이 들어오면(GTK/Qt/IBus/XIM) 한/영 상태가 연속 토글됨 (Wayland만 `should_repeat_response`로 방어) |

---

## 3. 체감 영향 순 수정 우선순위 (P0 / P1 / P2)

### P0 — 즉시 수정 (비밀번호 한글 노출 · 글자 중복/유실 · 키 끼임)
1. **비밀번호/PIN 필드 즉시 Bypass (3개 프론트엔드 누락 + Qt 결함):**
   - `frontends/gtk` (`common.h`, `gtk3.c`, `gtk4.c`): `gtk_im_context`의 `"input-purpose"` 조회 → `GTK_INPUT_PURPOSE_PASSWORD` / `GTK_INPUT_PURPOSE_PIN`이면 preedit flush 후 데몬 호출 없이 즉시 `self->fallback` (`GtkIMContextSimple`)으로 위임.
   - `crates/frontend-ibus` (`context.rs`, `ibus_types.rs`): `SetContentType` 메서드 및 `ContentType` 프로퍼티에서 `purpose` 저장(`PASSWORD=5`, `PIN=6`), `ProcessKeyEvent` 즉시 `Ok(false)` 반환, `FocusOut` 시 리셋.
   - `crates/frontend-wayland` (`main.rs`, `v1.rs`, `v2.rs`): v1 `ZwpInputMethodContextV1::Event::ContentType` 및 v2 `ZwpInputMethodV2::Event::ContentType`(double-buffered, `Done` 적용)에서 `Password(8)` / `Pin(9)` / `HiddenText(0x40)` 시 즉시 bypass.
   - `frontends/qt` (`input_context.cpp:68-80,211-219`): `query.value(Qt::ImEnabled).isValid()`일 때 실제 `ImEnabled` 결과를 우선 적용(read-only/비입력 위젯 차단), `objectAcceptsInputMethod` 통과 후에만 `focus_in` 전송, `ImhSensitiveData` 단독 차단 완화 검토(`ImhHiddenText` 중심).
2. **FocusOut / Reset 이중 커밋 및 유실·누수 차단:**
   - `crates/frontend-ibus` (`context.rs:84-90,163-205`): `client_commit_preedit == true`일 때 `IBUS_PREEDIT_COMMIT(1)`로 클라이언트가 이미 커밋하므로 `focus_out`/`reset`에서 중복 `CommitText` 송신 금지(데몬 리셋 + preedit hide만 수행).
   - `crates/frontend-wayland` (`v1.rs:62-68`): `v1` `on_deactivate`에서 중복 `ctx.commit_string` 제거 (`preedit_string`의 `commit` 인자 활용, `kime` `state.rs:927-935` 일치).
   - `crates/frontend-ibus-engine` (`ibus_types.rs:23`, `engine.rs:178-206`): `IBUS_ENGINE_PREEDIT_COMMIT(1)` 전환 및 `FocusOut`/`Reset` 시 무음 리셋 검토(`ibus-hangul` 표준 — GNOME Shell 유실/오삽입 방지).
   - `frontends/qt` (`input_context.cpp:150-154,234-240`): 이전 위젯 파괴로 `focus_object_`가 null이 된 경우에도 `my_ime_client_focus_out(client_)` 호출해 데몬 preedit 누수 차단; `reset()` 대상 우선순위를 `focus_object_` → `QGuiApplication::focusObject()`로 수정.
3. **Wayland Key Repeat 키 끼임(`virtual_keyboard_v1`) 방지:**
   - `crates/frontend-wayland` (`repeat.rs`, `main.rs:244,399-407,429-431,513-516`): `active.bypassed == true` 상태에서 `cancel()` 호출 시(Deactivate/Reset/다른 키 입력) 반드시 합성 `KeyState::Released`를 1회 송신; `raw_state == 2` (`KeyState::Repeated`)는 `KeyState::Pressed(1)`로 정규화하고 기존 repeat 타이머 delay를 재시작하지 않도록 수정.

### P1 — 단축키/잔상 안정화 (실사용 불편 해소)
4. **IBus / IBus-Engine 빈 Preedit(`Some("")`) 버퍼 잔상 방지:**
   - `crates/frontend-ibus` (`context.rs:95-97`, `ibus_types.rs:142-151`) 및 `crates/frontend-ibus-engine` (`engine.rs:93-95`, `ibus_types.rs:215-225`): 컨텍스트별 `preedit_visible: AtomicBool` 추적 후, `Some("")`일 때 `preedit_visible == true`인 경우에만 빈 `UpdatePreeditText(WithMode)("", 0, false, ...)` → `HidePreeditText` 순으로 송신해 클라이언트 내부 버퍼를 완전 비움.
5. **GTK3 `GDK_MOD4_MASK` Super 매핑 누락 & GTK 재진입 방어:**
   - `frontends/gtk/common.h:45-47`: `#if !GTK_CHECK_VERSION(4, 0, 0)` 분기에서 `GDK_SUPER_MASK | GDK_MOD4_MASK` 동시 확인.
   - `frontends/gtk/common.h:94-103`: `commit_generation` 카운터 도입으로 `"commit"` 시그널 중 재진입 `reset()` 발생 시 stale `preedit_copy` 복원 차단.
6. **GTK / Qt / Wayland Fail-Open 단절 시 유령 Preedit 정리:**
   - 데몬 연결 끊김(Fail-Open) 응답 수신 시 로컬 `preedit_visible`/`current_preedit_`/`last_preedit`가 비어 있지 않으면 강제 clear (`frontend-xim` `handler.rs:185` 패턴 통일).

### P2 — 엣지 케이스 고도화 (`Alt_R` 단축키 공존 · 보조 호환성)
7. **`Alt_R` 모디파이어 단독 토글 (Release-on-solo 옵션) & `ISO_Level3_Shift` 지원:**
   - `crates/engine` + `crates/config`: 모디파이어 토글 키(`Alt_R` 등)를 Press에서 bypass하고 다른 키 미입력 상태로 Release될 때 토글하는 옵션(`toggle_modifier_on_release`, Wayland `virtual_keyboard_v1` press/release 대칭 유지 필수 — Release도 `handled: false` 반환) 설계 및 `ISO_Level3_Shift` 키 이름 파싱 추가.
8. **Qt 방어 보강 (`nativeVirtualKey() == 0` / `isAutoRepeat()` / `hasCommit && !hasPreedit`):**
   - `frontends/qt/input_context.cpp`: `nativeVirtualKey() == 0`일 때 기본 `Qt::Key`→XKB 매핑 폴백, `hasCommit && !hasPreedit` 시 `current_preedit_.clear()`, 자동반복 토글 키 진동 방어 검토.
