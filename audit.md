# 감사 보고서 — tp-ime-finish (차수 `atpzfdr-xhqqbv`, 1차)

- **대상 커밋**: `6462f015d6c22445b2d1845124f2b641fce370d2` (기준 `origin/main` = `e5c98671be9990fa9fa88807995be0961456f970`, 1파일 `crates/teamproxy-gui/src/views/ime_input.rs` +48/-11)
- **작업 트리**: `/Users/cineraria/src/teamproxy.wt/tp-ime-finish` (읽기 전용 확인, 무수정)
- **판정 요약**: **높음 0 · 중간 0 · 낮음 0**

---

## 1. 원 지시문·자체 점검·범위 대조 확인

- **자체 점검 파일**: `~/.local/share/hc-fill/reports/tp-ime-finish.precheck.md`(HEAD `6462f015d6c22445b2d1845124f2b641fce370d2` 일치) 및 `/tmp/tp-ime-finish-result.md` 확인.
- **호출자 대조 (`git grep`)**:
  - `ime_input(` 호출처는 `crates/teamproxy-gui/src/views/dashboard.rs:673`(`rename_editor`) 1곳(및 `ime_input.rs:373` 테스트)뿐이며 공개 시그니처 변경 없음.
  - `headless::Ui` 사용처는 `crates/teamproxy-gui/src/state.rs:5078`(`ime_rename` 테스트 모듈)뿐이며 기존 메서드 무변경, `shown_preedit`만 `#[cfg(all(test, debug_assertions))]` 아래에 추가됨.
- **원 지시문 범위·완료 조건 준수**:
  - `crates/teamproxy-gui/src/views/ime_input.rs` 단일 파일만 수정, 새 의존성(`Cargo.toml`/`Cargo.lock`)·불필요한 구조·타 입력창 확장 없음.
  - 기존 임시 `local` `Shell`을 그대로 사용해 자식 `TextInput`에 `Preedit(String::new(), None)`을 `Commit(content.clone())`보다 먼저 전달함(`ime_input.rs:125-139`).
  - `local` 셸로 전달되므로 `capture_event()`가 바깥 `shell`로 새지 않아 저장 버튼 한 번 클릭이 유지되며, `ImeInput` 자신의 `Composing.1`(Enter 뒤늦은 중복 커밋 방지) 판정에도 간섭하지 않음.
  - 저장 버튼 클릭 후 중복/무효 이름으로 거절되어 `state.rs:2190-2200`이 `operation::focus`로 재포커스하는 경우에도, 클릭 직전 `ends_editing` 경로에서 `Preedit("", None)`이 이미 `state.preedit`를 비워 놓아 잔상 오버레이가 재출현하지 않음.

---

## 2. 검증·실패 재현·하드 제약 확인

- **변경 범위 시험·검사 재실행** (버리는 사본에서 수행):
  - `cargo test -p teamproxy-gui --bin teamproxy-gui`: **152 passed, 0 failed** (`views::ime_input::tests::*` 5건, `state::tests::ime_rename::*` 4건, `backend::tests::rename_saves_a_hangul_name_to_the_config_file_and_reads_it_back` 포함)
  - `cargo clippy -p teamproxy-gui --all-targets -- -D warnings`: **경고 0, 통과**
  - `cargo test -p teamproxy-testkit` (`timing_lint` 포함): **10 passed, 0 failed**
  - `cargo check --release --tests -p teamproxy-gui`: **오류·경고 없이 통과** (`#[cfg(all(test, debug_assertions))]` 게이트 정상)
  - `cargo check -p teamproxy-gui --target x86_64-pc-windows-msvc` · `--target x86_64-unknown-linux-gnu`: **둘 다 통과**
- **수정 전 코드(`origin/main`) 실패 재현** (`mktemp -d` 임시 사본에서 `ime_input.rs:125-139`만 `origin/main`의 `Commit` 단독 전송으로 되돌려 실행):
  - `views::ime_input::tests::enter_before_the_ime_commit_never_inserts_the_syllable_twice` **실패 확인**:
    `assertion left == right failed: the committed syllable is not drawn again over the still-open field` (`left: Some("릭")`, `right: None`).
- **하드 제약 확인 (`CLAUDE.md`)**:
  - 레거시 스크립트(`.js/.mjs/.ts/.py/.sh/.cmd`, `.claude/herdr-verify.sh` 제외): **0건**
  - C-crypto/OpenSSL 의존성(`cargo tree -p teamproxy-gui | grep -iE "openssl|native-tls|aws-lc|ring"`): **없음**
  - OS 분기(`#[cfg(target_os|unix|windows)]`): diff 내 **0건**

---

## 3. 깔리는 순간의 운영 상태 점검 (4항목)

- **① 깔리는 순간 이미 쌓여 있는 상태(기존 계정 목록·설정 파일·편집 중인 입력창)**: **확인함(근거)** — 새 파일·설정·상태 포맷을 추가하지 않으며 런타임 위젯 트리의 `TextInput::State.preedit`만 합성 `Commit` 직전에 빈 문자열로 정리함(`ime_input.rs:125-139`, `rename_saves_a_hangul_name_to_the_config_file_and_reads_it_back` 통과).
- **② 같은 길이 두 번째 돌 때(중복 이름 거절로 에디터 유지 뒤 재입력·재조합·재제출)**: **확인함(근거)** — 1차 Enter에서 `state.preedit`가 비워지고 `Composing.1`이 뒤늦은 IME `Preedit("")`+`Commit("릭")`을 1회만 삼킨 뒤 해제되므로, 이어지는 새 조합(`Preedit("릭") → Preedit("") → Commit("릭")`)이 정상 입력됨(`enter_before_the_ime_commit_never_inserts_the_syllable_twice` 496-506줄).
- **③ 이벤트 순서가 반대일 때(Enter 먼저·IME `Preedit("")`+`Commit` 나중 / IME가 `Preedit("")` 없이 다음 프레임 `RedrawRequested` 먼저 도착 / 저장 클릭 후 중복 거절로 재포커스)**: **확인함(근거)** — 어느 순서에서도 합성 `Commit` 전에 `Preedit("", None)`이 자식 `TextInput`에 적용되므로 다음 프레임 `RedrawRequested`의 `shown_preedit`이 `None`이며 중복 삽입·저장 클릭 capture 누수도 없음(`enter_before_the_ime_commit_never_inserts_the_syllable_twice`, `save_click_while_the_last_hangul_syllable_is_composing_saves_the_whole_name`, `nothing_is_added_when_no_composition_is_pending`).
- **④ 외부/라이브러리 동작 가정(`iced_widget 0.14.2` · `iced_winit 0.14.1` · `iced_core 0.14.0`)**: **확인함(근거)** — 로컬 cargo 레지스트리 원문 직접 대조:
  - `iced_widget-0.14.2/src/text_input.rs:1277-1311`: `Commit`은 `state.preedit`를 수정하지 않고, `Preedit("", None)`이 `state.preedit`를 빈 문자열로 덮어 `request_redraw()`를 호출함.
  - `iced_widget-0.14.2/src/text_input.rs:440, 587-597, 1330-1359`: `RedrawRequested`가 `state.preedit`를 `shell.request_input_method`로 보고하며 `draw`도 `preedit.content.is_empty()`를 빈 상태로 취급함.
  - `iced_winit-0.14.1/src/window.rs:212-245`: `preedit.content.is_empty()`일 때 `self.preedit = None`으로 오버레이를 그리지 않으며, `headless::Ui::shown_preedit`이 동일한 판정 기준을 사용함.
  - 실제 macOS 한국어 입력기 물리 입력은 레인 규칙상 제외되며 지휘 맥 최종 확인 몫으로 명시됨.

```hc-findings
```
