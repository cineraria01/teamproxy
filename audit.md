# 감사 보고서 — tp-usage-1213 (차수 `atpzege-wfsm83`, 2차)

- **대상 커밋**: `e5c98671be9990fa9fa88807995be0961456f970` (1차 `8d6bc45` 이후 2커밋 `c78f734`·`e5c9867`, 7파일 +872/-44; 전체 `origin/main..HEAD` 8커밋 10파일 +3391/-456)
- **작업 트리**: `/Users/hyeongsukim/src/teamproxy.wt/tp-usage-1213` (읽기 전용 확인, 무수정)
- **판정 요약**: **높음 0 · 중간 0 · 낮음 1**

---

## 1. 1차 지적 해소 및 지휘 지시 이행 확인

### 1-1. 앞 차수(`audit-atpzd3s-ojvmw0`) 지적 4건 — 커밋 `c78f734`
1. **[중간] `UsageSource::Live`인데 집계된 계정이 0개일 때 초록색 `실시간` 표시** → **해소 확인**
   - `views/usage.rs:588` `source_label`: `UsageSource::Live | UsageSource::Saved if !u.has_data() => "미확인 · 사용량 값 없음"` 추가(`accounts_total == 0` → `"계정 없음"` 분기 다음).
   - `views/dashboard.rs:530` `usage_source_colors`: `_ if !u.has_data() => (p.card_elevated, p.text_muted)` 추가(빈 풀·전 계정 무효 모두 중립색).
   - 회귀 테스트: `views::usage::tests::source_label_says_no_accounts_only_when_the_account_list_is_known`, `views::dashboard::tests::usage_source_colors_separate_live_saved_and_unknown` 통과.
2. **[중간] 토큰 미보고 풀 비교 행 요약 줄 `입력 0 · 출력 0` 노출** → **해소 확인**
   - `views/usage.rs:169-184` 순수 헬퍼 `pool_row_detail` 분리, `tokens_unreported_total(u.requests, u.total_tokens())`일 때 `"토큰 미보고"` 출력.
   - 회귀 테스트: `views::usage::tests::pool_row_detail_never_prints_zero_tokens_for_unreported_pools` 통과.
3. **[낮음] `summarize_usage`의 `last_used` 문자열 사전순 비교** → **해소 확인**
   - `backend.rs:1612-1621` `later_iso`로 `chrono::DateTime::parse_from_rfc3339` 시각 비교 후 파싱 실패 시에만 문자열 폴백(`all_pool_usage`는 `last_used` 미보유, 호출처 `summarize_usage` 1곳).
   - 회귀 테스트: `backend::tests::usage_summary_latest_last_used_compares_instants_not_text` 통과.
4. **[낮음] 원격 오프라인 빈 풀 대시보드 계정 영역 문구 어긋남** → **해소 확인**
   - `views/dashboard.rs:282-293` `d.accounts.is_empty() && is_remote_client && !d.running`일 때 `usage::empty_accounts_message(Some(UsageSource::RemoteOffline))` 표시.

### 1-2. 지휘 추가 지시(`coord-notes.md` 11:07:40Z · 11:12:10Z · 11:18:18Z) — 커밋 `e5c9867`
- **원인 일치 확인**: 로컬 레지스트리 원문 `iced_widget-0.14.2/src/text_input.rs:718-735`(입력창 밖 누름 즉시 포커스 해제)·`:1290-1308`(포커스 없으면 `Commit` 무시), `button.rs:297`(`shell.is_event_captured()` 시 클릭 무시), `winit-0.30.13/src/platform_impl/macos/view.rs:337-352`(`unmarkText`에서 `discardMarkedText`)와 `precheck.md` 분석이 정확히 일치함.
- **구현 확인**:
  - `views/ime_input.rs`: `ImeInput` 래퍼가 `Widget`의 11개 메서드(`tag`, `state`, `children`, `diff`, `size`, `layout`, `operate`, `update`, `mouse_interaction`, `draw`, `overlay`; `TextInput`은 `size_hint` 미오버라이드)를 모두 위임하고, 포커스 상태에서 입력창 밖 좌클릭/터치·Enter 직전에 기억한 `Preedit`을 별도 `local = Shell::new(&mut messages)`로 자식 `TextInput`의 `Commit` 경로에 전달함.
  - `capture_event()` 전파 차단: `local`의 메시지·redraw(`request_redraw_at`은 `min` 병합 확인)·layout/widget invalidation만 바깥 `shell`로 옮기고 `capture`는 옮기지 않아, 실제 `rename_editor` 행(`[입력, 저장, 취소]`)에서 press/release **한 번**으로 `[Draft("신디홀릭"), Commit { draft: Some("신디홀릭") }]` 순서가 보장됨.
  - 중복 커밋 방지: `Composing.1`로 Enter 직후 IME가 뒤따라 보내는 동일 `Commit`(사이에 `Preedit("")` 포함)만 1회 삼키고, 새 `Preedit` 시작 시 즉시 해제함.
  - `Cargo.toml`: `iced` 기존 패키지에 `"advanced"` 기능만 추가, `Cargo.lock` 무변경, 새 외부 의존성 0.
  - `#[cfg(debug_assertions)]` 분리: `ime_input::headless`, `ime_input::tests`, `state::tests::ime_rename`에만 적용되어 release 테스트 빌드가 성공하고 일반 제품·기존 시험 143개가 가려지지 않음.
  - 실제 임시 설정 파일 저장·다시 읽기 분리 검증: `backend::tests::rename_saves_a_hangul_name_to_the_config_file_and_reads_it_back`이 `unique_temp_dir` 임시 `teamclaude.json`에 저장 후 `load_config`로 다시 읽어 `"신디홀릭"`과 계정 id 유지를 확인(`~/.config` 무접촉).

---

## 2. 자체 점검·하드 제약·시험 재실행 확인

- **자체 점검 파일**: `~/.local/share/hc-fill/reports/tp-usage-1213.precheck.md` 및 `/tmp/tp-usage-1213-result.md` 확인 — 호출자 목록(`rename_editor`, `ime_input`, `rename_account_in_config`, `account_rename`, `later_iso`, `pool_row_detail`, `usage_source_colors`, `empty_accounts_message`)을 `git grep`으로 대조해 일치함.
- **하드 제약 확인**:
  - 레거시 스크립트(`.js/.mjs/.ts/.py/.sh/.cmd`, `.claude/herdr-verify.sh` 제외): **0건**
  - C-crypto/OpenSSL 의존성(`cargo tree -p teamproxy-gui -p teamproxy-server | grep -iE "openssl|native-tls|aws-lc|ring"`): **없음**
  - OS `#[cfg(target_os|unix|windows)]` 추가(2차 diff): **없음**
  - `Cargo.lock` 변경: **없음**
- **변경 범위 시험·검사 재실행** (버리는 사본에서 수행):
  - `cargo test -p teamproxy-gui --bin teamproxy-gui`: **152 passed, 0 failed** (헤드리스 IME 시험 9건 + 임시 설정 파일 저장·다시 읽기 1건 + 1차 지적 회귀 시험 2건 포함)
  - `cargo test -p teamproxy-server --lib remote::tests`: **14 passed, 0 failed**
  - `cargo test -p teamproxy-testkit` (`timing_lint` 포함): **10 passed, 0 failed**
  - `cargo clippy -p teamproxy-gui -p teamproxy-server --all-targets -- -D warnings`: **경고 0, 통과**
  - `cargo test --release -p teamproxy-gui --no-run` 및 `rename_saves_a_hangul_name_to_the_config_file_and_reads_it_back` 실행: **통과** (143개 비헤드리스 시험 컴파일·유지)
  - `cargo check -p teamproxy-gui --target x86_64-pc-windows-msvc` · `--target x86_64-unknown-linux-gnu`: **둘 다 통과**
- **수정 전 코드 실패 재현** (`mktemp -d` 임시 사본에서 `source_label`의 `!u.has_data()` 분기와 `dashboard.rs`의 `ime_input(...)` 래핑을 제거하고 실행):
  - `source_label_says_no_accounts_only_when_the_account_list_is_known`: 실패 (`left: "실시간"`, `right: "미확인 · 사용량 값 없음"`)
  - `save_click_while_the_last_hangul_syllable_is_composing_saves_the_whole_name`: 실패 (`left: [Commit { draft: Some("신디홀") }]`)
  - `enter_while_composing_saves_the_whole_name`: 실패 (`left: [Commit { draft: Some("신디홀") }]`)

---

## 3. 깔리는 순간의 운영 상태 점검 (4항목)

- **① 깔리는 순간 이미 쌓여 있는 상태(구 로컬 서버·기존 `.quota.json`·원격 오프라인·`usage: null/{}`·기존 계정 이름 인라인 편집 열기)**: **확인함(근거)** — 1차에서 지적된 `Live/Saved` 무효 카운터(`accounts_reported == 0`)와 토큰 미보고 풀 요약 줄, 원격 오프라인 빈 풀 문구가 모두 수정·테스트됨(`source_label_says_no_accounts_only_when_the_account_list_is_known`, `usage_source_colors_separate_live_saved_and_unknown`, `pool_row_detail_never_prints_zero_tokens_for_unreported_pools`). 이름 변경 시작 시 `StartRenameAccount`의 `focus + select_all` 직후 조합 중인 글자가 기존 이름을 정확히 교체함(`composition_lands_at_the_cursor_or_replaces_the_selection`).
- **② 같은 길이 두 번째 돌 때(2초 주기 `TickRefresh` 중 한글 조합 유지·재편집·연속 조합/커밋)**: **확인함(근거)** — `ImeInput::tag`/`diff`가 트리 상태를 유지하고 `prune_stale_rename_edit`가 편집 중 계정이 살아있으면 `rename_edit`을 보존함. Enter 직후 동일 글자 중복 커밋만 1회 차단하고 다음 새 조합은 정상 입력됨(`enter_before_the_ime_commit_never_inserts_the_syllable_twice`, `escape_or_a_click_inside_the_field_commits_nothing`).
- **③ 이벤트·갱신 순서가 반대일 때(Enter 먼저·IME Commit 나중, 저장 클릭 후 늦은 Preedit("")+Commit, 풀 전환 중 조합, 느린 스냅샷 역전)**: **확인함(근거)** — `save_click_while_the_last_hangul_syllable_is_composing_saves_the_whole_name`, `enter_before_the_ime_commit_never_inserts_the_syllable_twice`, `switching_pool_while_composing_closes_the_editor_without_saving`, `repeated_refreshes_and_pool_switches_never_inflate_totals`가 모두 순서 역전 시나리오를 검증함.
- **④ 외부/플랫폼 동작 가정(`iced_widget 0.14.2` · `iced_winit 0.14.1` · `winit 0.30.13` macOS IME)**: **확인함(근거, 아래 낮음 #1 참고)** — 로컬 cargo 레지스트리의 `text_input.rs`, `button.rs`, `shell.rs`, `iced_winit/window.rs`, `winit/macos/view.rs` 원문을 직접 대조함. 실제 macOS 한국어 입력기 수동 입력은 물리 입력 금지 규칙상 이 레인에서 수행할 수 없으며 결과 보고에 지휘 맥 확인 몫으로 명시됨.

---

## 4. 지적 상세

### [낮음] 합성 `Commit` 시 자식 `TextInput`의 `preedit`을 비우지 않아 Enter 거절 후 오버레이 잔존 가능
- **위치**: `crates/teamproxy-gui/src/views/ime_input.rs:118-147`
- **무엇이 틀렸나**:
  - `ImeInput::update`가 조합 중인 글자를 `Event::InputMethod(Commit(content))`로 자식 `TextInput`에 먼저 밀어 넣을 때, `iced_widget-0.14.2/src/text_input.rs:1290-1311`의 `Commit` 분기는 `self.value`에만 텍스트를 삽입하고 `state.preedit`는 지우지 않는다.
  - 저장 버튼 클릭(포커스 해제 → `InputMethod::Disabled`)이나 유효한 이름 Enter(에디터 닫힘)에서는 문제가 없으나, **중복·무효 이름이라 Enter 제출이 거절되어 에디터가 포커스를 유지한 채 남아 있고** 플랫폼 IME가 뒤이어 `Preedit("")`를 보내지 않는 경우(또는 도착 전 1프레임)에는 `text_input.rs:440` → `iced_winit/window.rs:224-238`이 이전 `state.preedit`를 커서 위에 한 번 더 그릴 수 있다.
- **근거**: `iced_widget-0.14.2/src/text_input.rs:1277-1311`에서 `state.preedit`를 비우는 경로는 `Closed` 또는 `Preedit("", _)`뿐이며 `Commit`은 `state.preedit`를 수정하지 않음.
- **고치는 방향**: `ime_input.rs:123-133`에서 합성 `Commit`을 보낼 때 같은 `local` `Shell`로 `Event::InputMethod(input_method::Event::Preedit(String::new(), None))`도 함께 자식 `TextInput`에 전달하면, 어떤 IME 이벤트 순서에서도 잔존 preedit 오버레이를 원천 방지할 수 있다.

```hc-findings
낮음	crates/teamproxy-gui/src/views/ime_input.rs:118	합성 Commit 시 자식 TextInput의 preedit을 비우지 않아 Enter 거절 후 오버레이 잔존 가능
```
