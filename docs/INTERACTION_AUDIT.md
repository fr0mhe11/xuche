# Cross-Feature & Lifecycle Interaction Audit (`my-ime`)

- **Scope:** 6 frontends (`frontend-wayland`, `frontend-ibus`, `frontend-ibus-engine`, `frontend-xim`, `frontends/gtk`, `frontends/qt`) + `crates/engine` + `crates/daemon` + `crates/client-sdk` + `crates/client-sdk-ffi`
- **Method:** Read-only static trace across 5 interaction patterns (Side-Effect Clashes, Early-Return Skipped State Updates, Press↔Release Asymmetry, Multi-Frontend & Reconnect Races, Engine Boundary Cases). Zero speculative findings; every item below has verified `file:line` proof.

---

## 1. 확인된 실제 버그 (High / Medium / Low)

### High (3건)

#### [H1] `frontend-ibus` — `FocusOut`이 영구 D-Bus 프로퍼티 `ContentType`을 `0`으로 초기화해 비밀번호 우회 영구 해제
- **패턴:** 1 (이벤트 연쇄 부작용 — `FocusOut` ↔ `ContentType`)
- **근거:** `crates/frontend-ibus/src/context.rs:247` (`self.state.content_purpose.store(0, Ordering::Relaxed);`)
- **재현 시퀀스:**
  1. GTK3 `im-ibus.so`는 위젯(`GtkEntry`)마다 독립 `/org/freedesktop/IBus/InputContext_<N>`을 생성하고, `input-purpose=PASSWORD(5)` 설정 시점에 1회 `ContentType=(5, 0)` 프로퍼티를 기록함(`FocusIn`마다 재전송하지 않음).
  2. 비밀번호창에 첫 포커스(`FocusIn`) → `content_purpose == 5`로 정상 Bypass.
  3. 다른 창으로 Alt-Tab 이탈 → `FocusOut` 호출 시 `context.rs:247`이 `content_purpose`를 `0`으로 덮어씀.
  4. 동일 비밀번호창으로 복귀(`FocusIn`) → GTK3는 프로퍼티 미변경으로 `SetContentType`을 재전송하지 않음.
- **증상:** 한 번이라도 포커스를 잃고 돌아온 GTK3 비밀번호창에서 비밀번호 우회가 영구 해제되어 한글이 조합됨. *(참고: `frontend-ibus-engine`은 전 위젯 공유 싱글톤 엔진이라 `ibus-daemon`이 `FocusIn`마다 `SetContentType`을 재전송하므로 안전.)*
- **최소 수정안:** `crates/frontend-ibus/src/context.rs:247`의 `self.state.content_purpose.store(0, Ordering::Relaxed);` 제거 (`IBus.InputContext`의 영구 D-Bus 프로퍼티 규약 준수; Qt 공유 컨텍스트는 위젯 전환 시 `SetContentType(0, 0)`을 명시 전송함).

#### [H2] `frontend-wayland` (v1) — `Deactivate` 없는 연속 `Activate` 시 `client.focus_out()` 누락으로 이전 위젯 preedit 누수
- **패턴:** 1·2 (이벤트 연쇄 / 조기 정리 누락 — `Activate` 직행 전환)
- **근거:** `crates/frontend-wayland/src/v1.rs:58-72` (`if let Some(prev) = self.context.take() { prev.destroy(); }` 직후 `client.focus_in()` 호출; `crates/daemon/src/context.rs:113-128`의 `focus_in`은 `eng.composition`을 비우지 않음).
- **재현 시퀀스:**
  1. KWin v1 위젯 A에서 `"한"` 조합 중(`self.context = Some(ctx_A)`, 데몬 `composition = "한"`).
  2. KWin이 `Deactivate` 없이 바로 `Activate { id: ctx_B }` 전송(두 텍스트 입력 서피스 간 직접 전환).
  3. `v1.on_activate`가 `ctx_A`를 파괴하고 `self.last_preedit.clear()` 후 `client.focus_out()` 없이 `client.focus_in()`만 호출.
  4. 위젯 B에서 `'k'`(`ㅏ`) 입력 → 데몬이 위젯 A의 잔여 `"한"`에 도깨비불 수행.
- **증상:** 위젯 A의 미완료 음절이 위젯 B에 `"하"` 커밋 + `"나"` preedit으로 누수됨. *(참고: `v2.rs:84, 173-179`는 `should_deactivate = currently_active && (saw_deactivate || saw_activate)`로 `focus_out()`을 선행 호출함.)*
- **최소 수정안:** `crates/frontend-wayland/src/v1.rs:65-67`의 `if let Some(prev) = self.context.take()` 내부에서 `let _ = client.focus_out();` 선행 호출.

#### [H3] `client-sdk` — 데몬 재시작 자동 재연결 성공 시 전 프론트엔드에 잔여 preedit 소실이 통지되지 않아 유령 밑줄 고착
- **패턴:** 4 (재연결 경합 — `client-sdk` + 6개 프론트엔드 전원)
- **근거:** `crates/client-sdk/src/input.rs:129-140, 197-236` (`request_with_reconnect`가 재연결 성공 후 `is_connected() == true` + `KeyResponse::bypass()` 반환) ↔ 6개 프론트엔드의 `!is_connected()` 판별 (`frontend-wayland/src/main.rs:248`, `frontend-xim/src/handler.rs:185`, `frontend-ibus/src/context.rs:197`, `frontend-ibus-engine/src/engine.rs:175`, `frontends/gtk/common.h:118`, `frontends/qt/input_context.cpp:159`).
- **재현 시퀀스:**
  1. 임의의 프론트엔드에서 `"한"` 조합 중(로컬 `last_preedit = "한"` / `preedit_visible = true` / `current_preedit_ = "한"`).
  2. 키 입력 사이에 `my-ime-daemon` 재시작(신규 데몬은 기본 `InputMode::Latin`, 빈 컨텍스트로 기동).
  3. 사용자가 `'a'`·`Shift_L`·`BackSpace` 등 입력 → `request_with_reconnect`의 1차 시도 실패 → `had_existing_conn == true`이므로 즉시 새 데몬에 재연결해 새 `ContextId` 발급 및 `KeyEvent` 재전송 → `KeyResponse::bypass()`(`preedit: None`) 수신.
  4. 프론트엔드는 `is_connected() == true`와 `preedit == None`을 보고 로컬 preedit을 지우지 않음.
- **증상:** 데몬 재시작 후 새 영문 입력이 들어가는데도 이전 `"한"` 밑줄 잔상이 `FocusOut`/`Reset` 전까지 화면에 고착됨.
- **최소 수정안:** `InputClient::request_with_reconnect`가 재연결 발생 여부(`reconnected: bool`)를 함께 반환하도록 하고, `InputClient::key_event`에서 `reconnected && resp.preedit.is_none()`이면 `resp.preedit = Some(String::new())`를 주입(6개 프론트엔드 수정 0줄로 일괄 정리).

---

### Medium (4건)

#### [M1] `daemon` — `ModeScope::Global` 다중 프론트엔드 모드 동기화 시 활성 preedit 무음 유실 및 브로드캐스트 누락
- **패턴:** 4 (다중 프론트엔드 상태 경합)
- **근거:** `crates/daemon/src/context.rs:118-120` (`focus_in`), `206-208` (`key_event`)의 `let _ = eng.set_mode(self.global_mode);`.
- **재현 시퀀스:**
  1. `ModeScope::Global` 환경에서 Wayland(`ctx 1`, 한글 모드)로 `"한"` 조합 중.
  2. `ctx 1`의 `FocusOut`보다 먼저 XIM/Qt6(`ctx 2`)에서 한/영 토글 → `global_mode = Latin`.
  3. `ctx 1`에 `KeyEvent('a')` 도달 → `context.rs:207`이 `let _ = eng.set_mode(Latin);`으로 `"한"`을 flush하고 반환값(`KeyResponse`)을 폐기 → 이어서 `Latin` 모드로 `'a'` 처리 후 `KeyResponse::bypass()` 반환.
- **증상:** `"한"` 커밋 유실 + `ctx 1`에 `"한"` 유령 밑줄 잔존 + `events.sock`에 `PreeditChanged("")` 미송신.
- **최소 수정안:** `key_event`에서 `eng.set_mode(self.global_mode)`의 반환 `commit`/`preedit`을 `key_resp`와 병합하고 `PreeditChanged("")` 발행; `focus_in`에서도 `sync_flush.preedit.is_some()`이면 `PreeditChanged("")` 발행.

#### [M2] `client-sdk` — `InputResponse::Error` 재시도 실패 시 깨진 `self.conn` 미정리
- **패턴:** 2·4 (조기 리턴 누락 / 재연결 오류 처리)
- **근거:** `crates/client-sdk/src/input.rs:210-218` (`return conn.roundtrip(&req);` — `228-232`와 달리 `Err` 시 `self.conn = None` 미수행).
- **재현 시퀀스:**
  1. 기존 연결이 `InputResponse::Error` 수신 → `self.conn = None` → `ensure_connected()`로 새 소켓 연결(`self.conn = Some(...)`).
  2. 직후 재전송 `conn.roundtrip(&req)`에서 `TimedOut`/`BrokenPipe` 발생 → `self.conn`이 `Some(깨진 소켓)`인 채로 `Err` 반환.
- **증상:** `is_connected()`가 거짓 `true`를 반환해 Fail-Open 유령 preedit 정리가 누락되고, 다음 호출에서 반파된 NDJSON 스트림을 재사용할 위험.
- **최소 수정안:** `crates/client-sdk/src/input.rs:216`에서 `Err` 시 `self.conn = None;` 후 에러 반환 (`228-232`와 통일).

#### [M3] `frontends/qt` — `commitEvent` 도중 재진입 `reset()` 발생 시 불필요한 빈 `preeditEvent` 추가 송신
- **패턴:** 1 (이벤트 연쇄 부작용 — 재진입 `reset()`)
- **근거:** `frontends/qt/input_context.cpp:187-199` (`if (!guard.isNull())` 조건에 `!current_preedit_.isEmpty()` 검사 누락).
- **재현 시퀀스:**
  1. 도깨비불(`"간"` + `'k'` → `commit="가", preedit="나"`): `178`행에서 `current_preedit_ = "나"` 저장 후 `191`행에서 `commitEvent("가")` 송신.
  2. 위젯(`QCompleter` / `textChanged` 슬롯)이 동기적으로 `inputMethod()->reset()` 재진입 호출 → `"나"` 커밋 및 `current_preedit_ = ""` 정리.
  3. 외부 `applyResponse`가 `193`행으로 복귀 → `guard`가 유효하므로 비어 있는 `current_preedit_`로 중복 빈 `QInputMethodEvent` 송신.
- **증상:** 이미 리셋된 위젯에 불필요한 빈 `QInputMethodEvent`가 1회 추가 전달됨.
- **최소 수정안:** `frontends/qt/input_context.cpp:193`을 `if (!guard.isNull() && !current_preedit_.isEmpty())`로 가드.

#### [M4] `frontends/gtk` 비밀번호 `FocusIn` 전파 & `frontends/qt` 실행 중 `ImHints`/`ImEnabled` 전환 미감지
- **패턴:** 1·2 (비밀번호 라이프사이클 일관성)
- **근거:**
  - `frontends/gtk/common.h:174-179`: `my_ime_gtk_common_focus_in`이 `my_ime_gtk_is_sensitive_purpose` 확인 없이 `my_ime_client_focus_in` 호출.
  - `frontends/qt/input_context.cpp:238-241`: `MyImeInputContext::update`가 `!queries.testFlag(Qt::ImCursorRectangle)`이면 조기 리턴해 `ImHints`/`ImEnabled` 동적 변경(예: 비밀번호 보기/숨기기 토글, `setReadOnly(true)`)을 즉시 반영하지 못함.
- **증상:** GTK 비밀번호창 포커스 시 `events.sock`에 `FocusChanged(true)` 발행(HUD가 비밀번호창에서 활성 표시); Qt에서 조합 중 비밀번호/읽기전용 전환 시 다음 키 입력 전까지 밑줄 잔존.
- **최소 수정안:** `common.h:175`에서 `!my_ime_gtk_is_sensitive_purpose(GTK_IM_CONTEXT(self))`일 때만 `my_ime_client_focus_in` 호출; `input_context.cpp:238`에서 `queries.intersects(Qt::ImEnabled | Qt::ImHints)`이고 `has_focus_object_`일 때 `!objectAcceptsInputMethod`이면 즉시 `setFocusObject(nullptr)` 호출.

---

### Low (3건)

- **[L1] `crates/client-sdk/src/input.rs:81-86, 165-169`:** 신규 `InputClient`의 첫 `focus_in()` 시 `self.focused = true` 선설정으로 인해 `establish_connection()`(`165`행)과 `request_with_reconnect`(`204`행)에서 `FocusIn`이 2회 중복 송신됨(`events.sock` 중복 브로드캐스트).
- **[L2] `crates/frontend-wayland/src/main.rs:213, 294-319`:** `wl_keyboard` v10 컴포지터가 `KeyState::Repeated(2)`를 보내는 경우 `self.repeat`를 취소하지 않아 컴포지터 반복과 `RepeatController`가 2중 발화할 잠재 위험 *(현재 v1/v2 grab 인터페이스는 v1 고정이므로 실전 발생 확률 낮음)*.
- **[L3] `crates/daemon/src/context.rs:113-128`:** 이전 포커스 컨텍스트(`ctx 1`)가 `FocusOut` 없이 사라진 상태에서 `ctx 2`가 `FocusIn`을 보낼 때 `PreeditChanged("")`를 발행하지 않아 외부 HUD에 구 preedit이 남을 수 있음.

---

## 2. 이상 없음 (Safe) 확인 영역

- **`crates/engine` (`jamo.rs:112-254`, `automaton.rs:51-162`, `dubeolsik.rs:34-92`, `lib.rs:58-165`):** 7개 이중모음(`ㅘ/ㅙ/ㅚ/ㅝ/ㅞ/ㅟ/ㅢ`)·11개 겹받침(`ㄳ..ㅄ`) 조합/도깨비불/백스페이스 역분해, `CapsLock+Shift` 정규화, `toggle_modifier_on_release`의 동일 키 반복 유지·다른 키/`Reset`/`FocusOut` 취소·`handled: false` 대칭 반환 모두 결함 없음.
- **`crates/frontend-xim` (`main.rs:144-147`, `handler.rs:148-307`, `session.rs:180-277`):** `MappingNotify`·`SetIcValues`가 동기화 큐/preedit 상태를 오염시키지 않으며, `KeyRelease` 비동기 우회 및 `Alt_R` Release 토글 시 `PreeditDone → Commit(sync) → Forward(Release)` 순서 정상.
- **`crates/frontend-ibus-engine` (`engine.rs:100-286`, `ibus_types.rs:208-269`):** 싱글톤 엔진 규약에 맞게 `FocusOut`/`Disable` 시 `content_purpose` 초기화 및 무음 리셋(`IBUS_ENGINE_PREEDIT_COMMIT`), Fail-Open 시 `plan_fail_open_clear` 정상.
- **`crates/frontend-wayland` (`main.rs:212-380, 451-476, 556-561`, `v2.rs:173-198`, `repeat.rs`):** `v1::Event::Reset`과 `v2` 활성 유지 `Done` 모두 `RepeatController`를 끊지 않으며, `WlSeat::Capabilities` 핫플러그/중복 방어, `is_sensitive()` 데몬 미호출 + bypassed 반복, `v2` 비활성 중 `Modifiers` 동기화 정상.
- **FFI 메모리 수명 (`frontends/gtk/common.h:104`, `frontends/qt/input_context.cpp:156, 205, 366`, `crates/client-sdk-ffi/src/lib.rs`):** 모든 조기 리턴·정상·파괴 위젯 경로에서 `my_ime_key_response_free` 누락 0건, 패닉 `catch_unwind` 및 NULL 안전.

---

## 3. 최소 수정 배치 결과 (High + Medium 7건 + 실전 Wayland 토글 반복 억제 완료)

1. **Batch A — IPC/Daemon/Client-SDK 상태 일관성 (`H3`, `M1`, `M2`) — ✅ 완료:**
   - `crates/client-sdk/src/input.rs`: 단절 후 재연결(`had_existing_conn`) 시 `key_event`/`focus_out`/`reset`의 `preedit: None` → `Some("")` 주입(`H3`, 냉시동 제외), `InputResponse::Error` 재시도 실패 시 `self.conn = None` 정리(`M2`) + 단위/통합 테스트.
   - `crates/daemon/src/context.rs`: `ModeScope::Global` 동기화 시 `eng.set_mode()` flush 결과 병합(`commit` 연결, `preedit.or`) 및 `PreeditChanged("")` 브로드캐스트(`M1`) + 단위/통합 테스트.
2. **Batch B — 프론트엔드 라이프사이클 경계 (`H1`, `H2`, `M3`, `M4`) + Wayland 토글 반복 억제 — ✅ 완료:**
   - `crates/frontend-ibus/src/context.rs`: `FocusOut`의 `content_purpose.store(0)` 제거(`H1`) + 단위 테스트.
   - `crates/frontend-wayland/src/v1.rs`: `on_activate`에서 이전 `context` 교체 시 `prev.destroy()` 직전 `client.focus_out()` 선행 호출(`H2`) + 단위 테스트.
   - `crates/engine/src/lib.rs`: `held_toggle_key` 단일 진실 공급원으로 6개 프론트엔드 전원의 `Shift+Space` 등 길게 누름 토글 반복 억제(BackSpace·한글 연타 비억제, `Shift` 선해제 방어) + 단위 테스트.
   - `crates/frontend-wayland/src/main.rs`, `frontends/qt/input_context.{hpp,cpp}`, `crates/frontend-xim/src/{session,handler,main}.rs`: 프론트엔드 중복 토글 휴리스틱 제거 + Qt6(`!pressed && isAutoRepeat()`)·XIM(동일 타임스탬프 X11 합성 `Release+Press`)의 가짜 `KeyRelease` 정규화만 유지.
   - `frontends/qt/input_context.cpp`: `applyResponse` 재진입 `reset()` 가드(`M3`) + `update()`의 `ImEnabled | ImHints` 동적 전환 즉시 반영(`M4`).
   - `frontends/gtk/common.h`: `focus_in`에서 비밀번호/PIN 시 `my_ime_client_focus_in` 생략(`M4`).
3. **검증:** `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, `cargo build --release --workspace`, `make -B -C frontends/gtk`, `cmake --build frontends/qt/build` 전부 통과.
