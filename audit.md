# 감사 atq3d3n-5tl0y4 — tp-relay-model-shortcuts @ 2f1c19b3745817ca41a66eb79957020630fb2839 (1차, 읽기 전용)

- 감사자: Claude Opus 5.5 (지휘 effort 기본) + GUI 부분 서브에이전트 Opus 5.5 high. 원 작업 트리는 읽기만 했고, 시험·뮤테이션은 `git archive 2f1c19b`로 푼 임시 사본에서만 돌렸다. 띄운 프로세스는 남기지 않았다.
- 범위: `git diff origin/main...2f1c19b` (14파일 +2693/−157). 원 지시문 + 지휘 추가 지시(트레이 「Gemini 웹 중계」 CheckMenuItem, 사용자 결정 「메뉴 막대에도 추가」 — 레인 화면 `hc read t1cnv`에서 확인. 트레이 변경은 범위 위반이 아니다).

## 판정 요약
높음 0 · 중간 4 · 낮음 6. 핵심 기능(실측 모델 → 영어 이름 바로가기, 강도, scan 뒤 갱신·삭제, status 표시, 트레이 토글)은 대부분 맞다. 하지만 `/gemini-web-effort`가 끈 대화를 다시 켜는 동작 결함, 트레이 복원 경로의 풀 전환 불변식 누락, 지시문이 요구한 「외부 변경 반영」 시험의 빈틈, scan 뒤 재설치와 중계 설치/해제의 경합이 남았다. 이 넷을 고친 뒤 착지해야 한다.

## 돌린 것 (근거)
- `cargo test -p teamproxy-core gemini_mcp` → 97 통과 / 0 실패
- `cargo test -p teamproxy-cli --test gemini_mcp` → 37 통과 / 0 실패
- `cargo test -p teamproxy-gui -- gemini relay tray` → 29 통과 / 0 실패 (서브에이전트)
- `cargo clippy -p teamproxy-core -p teamproxy-cli --all-targets -- -D warnings` → 통과
- 하드 제약: 새 `#[cfg(target_os|unix|windows)]` 0, Cargo.toml·Cargo.lock 변경 0, 스크립트 파일 0, 새 고정 sleep·`Duration::from_*` 0
- 뮤테이션(임시 사본):

  | 바꾼 것 | 결과 |
  |---|---|
  | M1 `prune_stale_model_skills` 호출 제거 | `refresh_if_installed_updates_model_skills_prunes_stale…` 실패 ✔ |
  | M2 훅 판별을 옛 `/gemini-web`·`-off`만으로 | `handle_pre_invocation_recognizes_model_shortcut…` 실패 ✔ |
  | M3 scan의 `hl=en` 2차 조회 끄기 | `scan_reads_english_model_titles_via_en_locale…` 실패 ✔ |
  | G1 GUI TickRefresh의 `gemini_relay_read_default` 제거 | **29개 모두 통과 ✘** (지적 3) |
  | G2 `GeminiRelayDefaultSynced`의 바쁨 검사 제거 | 트레이 시험 실패 ✔ |
  | G3 scan 결과의 `self.relay = Some(st)` 제거 | scan 시험 실패 ✔ |

- 옛 코드 실패 확인: 새 시험은 새 함수(`build_model_shortcuts`·`refresh_if_installed_with`·`update_session_effort_with`)를 불러서 origin/main에서는 컴파일되지 않는다. 그래서 대신 위 뮤테이션으로 「고침을 되돌리면 실패하는지」를 확인했다.

## 자체 점검(precheck) 대조
- 대체로 사실이다. 실기 `agy plugin list --json`에 `skills` 배열이 실제로 있다(아래 ④에서 이 감사도 확인).
- 빠진 것 1: 「강도 인자 파싱」 근거로 든 `parse_shortcut_command_args`·`parse_effort_command_args` 시험은 제품 경로에서 아무도 부르지 않는 함수를 시험한다(지적 5).
- 빠진 것 2: `/gemini-web-effort`가 `enabled:true`를 강제하는 부작용을 적지 않았다(지적 1).
- 빠진 것 3: 「2초 외부 변경 동기화」 시험이 실제 틱 읽기를 덮는다고 적었으나 덮지 못한다(지적 3).

## 지적

### 1. [중간] `/gemini-web-effort`(relay effort)가 끈 대화를 다시 켜고, 기본값이 꺼져 있어도 중계를 켠다
- 위치: `crates/teamproxy-core/src/gemini_mcp/relay.rs:239`·`:261` (`update_session_effort_with`가 `enabled: true` 고정)
- 무엇이 틀렸나: 지시문은 「강도만 바꾸는 `/gemini-web-effort`(지금 대화의 계정·모델은 유지)」를 요구했다. 그런데 이 함수는 이전 상태의 `enabled`를 버리고 항상 켠다.
  - 사용자가 `/gemini-web-off`로 끈 대화에서 강도를 바꾸면 중계가 조용히 다시 켜진다.
  - 대화 상태가 없고 「항상 중계」가 꺼져 있거나 없을 때도 이 대화가 중계로 켜진다.
  - CLI 출력은 「추론 강도를 X로 바꿨습니다」뿐이라 켜졌다는 사실을 알리지 않는다.
- 재현(임시 HOME·XDG, 실제 환경 무변경):
  ```
  relay on conv1 --model m-carbon --effort low → enabled:true
  relay off conv1                              → enabled:false
  relay effort conv1 high                      → {"effort":"high","enabled":true,"model":"m-carbon"}
  relay-hook {"conversationId":"conv1",…,"lastUserInput":"안녕"} → "[TeamProxy Gemini 중계 켜짐 | … effort=high]" 강제 중계
  relay effort conv2 deep (상태·기본값 없음)   → {"effort":"deep","enabled":true}
  ```
- 시험 누락: `update_session_effort_preserves_model_and_account_or_seeds_from_default`와 CLI 시험 모두 켜진 상태에서만 확인한다.
- 고치는 방향: 기존 상태가 있으면 `enabled`를 보존한다. 상태가 없으면 기본값의 `enabled`를 물려받는다(기본값이 없거나 꺼져 있으면 `enabled:false`로 강도만 저장). 이 경우 출력에 「중계는 꺼져 있음 — `/gemini-web`으로 켜기」를 알린다. 시험에 off→effort·기본값 off→effort 두 장면을 더한다. 「강도 바꾸면 켜기」가 의도였다면 출력·SKILL.md에 켜짐을 명시하고 지휘 확인을 받는다.

### 2. [중간] 숨김 상태 트레이 토글이 대시보드를 꺼낼 때 풀 전환 정리를 건너뜀
- 위치: `crates/teamproxy-gui/src/state.rs:2610` (`TrayGeminiRelayToggleFinished`의 `self.selected_pool = PoolKind::Agy;` 직접 대입)
- 무엇이 틀렸나: `Message::SelectPool`(state.rs:2385–2405)이 지키는 정리가 모두 빠진다. 코드 주석이 직접 적은 불변식 「Remote URL/token typed for one pool must never be submitted for another」도 깨진다. 빠지는 정리는 다음과 같다.
  - `show_byok_key`/`show_remote_token` 끄기
  - `remote_client_url_input`·`remote_client_token_input`·`remote_allow_login_input` 비우기
  - `detail`을 Agy 캐시로 바꾸기
  - `gemini_mcp_read_task()`
- 결과:
  - 앞 풀에서 펼쳐 둔 BYOK 키가 Agy 화면에서 가림 없이 보인다.
  - 다른 풀용으로 입력한 원격 토큰이 Agy 화면에 남는다.
  - `detail`이 앞 풀 것으로 남는다.
- 시험은 `selected_pool`·`nav_tab`만 확인한다.
- 고치는 방향: `self.update(Message::SelectPool(PoolKind::Agy))`의 Task와 창 복원 Task를 `Task::batch`로 함께 돌린다. 시험에 `show_byok_key == false`와 원격 입력 비움을 더한다.

### 3. [중간] 지시된 「외부(CLI) 변경이 2초 갱신에 트레이 ✓로 따라감」 시험이 실제 읽기를 덮지 못함
- 위치: `crates/teamproxy-gui/src/state.rs:6557–6565` (`tray_gemini_relay_toggle_syncs_card_external_updates_and_shows_missing_plugin_notice` 3번 장면)
- 무엇이 틀렸나: 시험은 `TickRefresh` 뒤에 `refresh_in_flight`·`seq` 불변만 본다. 그다음 `GeminiRelayDefaultSynced`는 손으로 넣는다. 그래서 TickRefresh(state.rs:2356–2363)에서 기본값 읽기 Task를 통째로 지워도 GUI 시험 29개가 모두 통과한다(뮤테이션 G1). 이 장면은 지휘 추가 지시 ⑤에 명시된 시험이다.
- 고치는 방향: 틱이 읽기를 낼지 정하는 판단을 작은 순수 함수로 빼서 확인한다(숨김이고 바쁘지 않으면 true, 바쁘면 false). 또는 TickRefresh가 낸 Task에 읽기가 들어 있는지 확인한다.

### 4. [중간] scan 끝의 플러그인 재설치와 카드 「중계 설치/해제」가 서로 막히지 않음 — 해제한 플러그인이 되살아날 수 있음
- 위치:
  - `crates/teamproxy-gui/src/views/gemini_mcp.rs:277` (`relay_idle = ui.relay_action.is_none()`, 스캔 중인지 보지 않음)
  - `crates/teamproxy-gui/src/state.rs:695`·`:761` (`begin_scan`과 `begin_relay_action`이 서로를 보지 않음)
  - `crates/teamproxy-gui/src/state.rs:724` (scan 결과가 `relay_action` 진행 중에도 `self.relay`를 덮음)
  - core `relay.rs` `refresh_if_installed_with`→`stage_validate_and_install` (잠금 없음)
- 무엇이 틀렸나: EGO 스캔은 수십 초 걸리고, 그동안 「중계 해제」 버튼이 켜져 있다. 스캔 끝의 갱신이 `plugin list`로 「설치됨」을 읽은 뒤 해제가 끝나면, 갱신이 `plugin install`로 플러그인을 다시 깐다.
  - CLI `accounts scan`과 GUI 해제를 함께 돌려도 같은 경로가 있다.
  - 감사 규칙 ③(순서 반대)에 해당하는 가정인데 시험이 덮지 않는다. 재현은 하지 않았다(코드 경로로 확인).
- 고치는 방향:
  - GUI에서는 스캔 중에 설치/해제를 끄고 `begin_relay_action`을 거절한다. 중계 작업 중에는 `begin_scan`을 거절한다. scan 결과로 `relay`를 넣을 때도 `relay_action.is_none()`을 확인한다(기존 `apply_status`와 같은 규칙).
  - core에서는 설치/갱신/해제를 `<config dir>/teamproxy/locks/` 아래 OS 잠금 하나로 묶는 것도 방법이다.

### 5. [낮음] `parse_shortcut_command_args`·`parse_effort_command_args`(+ `ShortcutCommandArgs`·`EffortCommandArgs` 공개)는 제품 경로에서 쓰이지 않음
- 위치: `crates/teamproxy-core/src/gemini_mcp/relay.rs:346` 근처, `mod.rs:38`
- 근거: `git grep`으로 보면 relay.rs 시험과 `mod.rs` re-export 말고는 호출자가 0이다.
- 실제 인자 해석은 SKILL.md를 읽은 Antigravity 모델이 하고, 값 검증은 CLI `relay on --effort`(`Effort::parse`)와 `relay effort`(`parse_strict`)가 한다. precheck가 이 시험을 「강도 인자 파싱」의 근거로 들었지만 실제 경로를 증명하지 않는다.
- 고치는 방향: 지우거나, 실제로 쓰는 자리(예: 훅이 `/gemini-web-<model> <강도>`를 미리 검증해 문맥에 넣기)에 연결한다.

### 6. [낮음] 이미 쌓인 계정 파일(영어 이름 없음)로 `relay install`하면 사용자 지정 이름 대신 등급 이름이 생김
- 위치: `crates/teamproxy-core/src/gemini_mcp/relay.rs:632` (`english_slug`가 없으면 `tier_slug`)
- 운영 사실: 이 맥의 `~/.config/teamproxy/gemini-web-accounts.json`(12-15 19:35)은 세 계정 모두 `englishTitle`이 없다. 따라서 새 판에서 재스캔 없이 「중계 설치」하면 `/gemini-web-auto`·`-hydrogen`·`-neon`·**`-ultra`**가 생긴다. 사용자가 지정한 `/gemini-web-carbon`은 다음 scan에서야 생기고, 그때 `-ultra`는 지워진다(모델은 id로 저장되므로 상태는 깨지지 않는다).
- 고치는 방향: install 출력·카드에 「영어 이름이 없는 모델은 등급 이름 — 계정 스캔 뒤 바뀜」을 안내한다. 또는 `englishTitle` 없는 레지스트리로 install할 때 스캔을 권한다.

### 7. [낮음] GUI 「EGO에서 계정 찾기」 뒤 바로가기 갱신 실패를 조용히 버림
- 위치: `crates/teamproxy-gui/src/backend.rs:5311–5329` (`refresh_if_installed(...).ok().flatten()`)
- 무엇이 틀렸나: 검증 실패·설치 실패·agy 시간 초과가 「갱신 없음」과 똑같이 보인다. CLI는 「안내: … 갱신에 실패했습니다」를 내므로 GUI와 어긋난다.
- 참고: 설치된 플러그인의 명령 목록은 `agy plugin list`의 `skills`에서 읽는다. 그래서 스테이징만 바뀌고 설치가 실패해도 카드의 목록은 실제 설치본을 따른다. 이 감사가 실기 출력에서 `skills` 칸을 확인했다.
- 고치는 방향: `Done`에 `relay_error`를 실어 토스트에 붙인다(`scrub_gemini_error`를 거친다).

### 8. [낮음] 웹 응답의 모델 id·표시 이름이 에이전트가 실행할 명령 줄 SKILL.md에 거의 그대로 들어감
- 위치: `crates/teamproxy-core/src/gemini_mcp/relay.rs:938` (`sanitize_model_id_arg`는 따옴표·백틱·제어 문자만 뺌) / 표시 이름은 줄바꿈만 정리
- 무엇이 틀렸나: `--model "{model_id}"`는 큰따옴표 안이라 `$(...)`가 셸에서 풀린다. 출처는 Google 응답(`parse_model_items`, 문자 제한 없음)이라 실제 위험은 낮다. 실측 id는 16자리 hex다.
- 고치는 방향: 바로가기 생성 때 id를 `[A-Za-z0-9_-]`로 제한하고, 벗어나면 그 모델 명령을 만들지 않는다. 표시 이름도 길이를 제한한다.

### 9. [낮음] 2초 기본값 읽기 결과가 쓰기 결과보다 늦게 오면 ✓가 한 틱 동안 옛 값으로 돌아감
- 위치: `crates/teamproxy-gui/src/state.rs:2595–2600` (`GeminiRelayDefaultSynced`에 세대 번호 없음)
- 무엇이 틀렸나: 쓰기 전에 출발한 읽기가 쓰기 결과 반영 뒤에 도착하면, 그때는 바쁘지 않으므로 바쁨 검사에 막히지 않고 옛 값으로 덮는다. 다음 틱에 저절로 바로잡힌다(추측, 재현 안 함).
- 고치는 방향: 편집마다 올리는 세대 번호를 읽기에 싣고, 다르면 버린다.

### 10. [낮음] (변경 전부터 있음, 트레이로 닿는 곳이 넓어짐) 기본값 읽기 실패 시 다른 칸을 비운 채 씀
- 위치: `crates/teamproxy-gui/src/backend.rs:5223`·`:5230` (`set_gemini_relay_default_enabled_at`의 `unwrap_or_default()`)
- 무엇이 틀렸나: 이전 값을 잠금 밖에서 읽고, I/O·JSON 오류면 account/model/effort를 비워 쓴다.
- 고치는 방향: 읽기가 Err이면 쓰지 말고 오류를 돌려준다. 또는 읽기·수정·쓰기를 core의 한 잠금 안으로 옮긴다.

## 운영 장면 (①~④)
- **① 깔리는 순간 쌓인 상태**
  - 옛 레지스트리(englishTitle 없음): `#[serde(default)]`로 읽힌다(시험 있음). 다만 이름은 지적 6.
  - 이미 설치된 2.0.32 플러그인(바로가기 없음): 자동 업데이트로는 갱신되지 않는다. `relay install`이나 scan 때만 생긴다. README에 적혀 있다 — 확인함.
  - 상태 파일이 꺼진 대화: 지적 1.
- **② 두 번째 실행**: refresh가 사라진 모델 폴더를 지우고, 우리 폴더 밖은 바꾸지 않으며, 비활성화를 보존한다. `refresh_if_installed_updates_model_skills_prunes_stale…`와 뮤테이션 M1로 확인함. 실기 `agy plugin install` 재설치 때 `(replaced existing installation)`과 `enabled:false` 보존은 레인이 임시 HOME에서 확인했다고 적었다(이 감사는 재실행하지 않음).
- **③ 순서 반대**
  - 플러그인 설치 전 scan이면 갱신하지 않고(`Ok(None)`), 뒤의 install이 레지스트리를 읽는다 — 확인함(`install_with`가 `default_accounts_path`를 읽음).
  - scan과 해제·설치가 겹치는 경우: 지적 4.
- **④ 외부 동작 가정**
  - `agy plugin list --json`의 `skills` 칸: 이 감사가 실제 agy로 읽기 조회해 `skills: ['gemini-web','gemini-web-auto','gemini-web-carbon','gemini-web-effort','gemini-web-hydrogen','gemini-web-neon','gemini-web-off']`를 확인했다.
  - `hl=en` 모델 목록: 레인 실측(영어 이름 Auto/4 Hydrogen/Neon/Carbon)만 근거다. EGO 고정 스크립트(`ego_script.rs`)는 바뀌지 않았다 — 허용 요청 목록을 넓히지 않음을 확인함.

## 운영 참고 (이 커밋의 지적 아님, 지휘에 알림)
- 이 맥에 실제 설치된 `~/.gemini/config/plugins/teamproxy-gemini-relay`(12-15 23:48:52, 레인 완료 보고 뒤)의 `hooks.json`과 SKILL.md가 `/private/tmp/claude-501/s/648833516556/scratchpad/tp233/bin/teamproxy`(2.0.32 표기)를 가리킨다. 다른 세션의 미리 보기 설치로 보인다.
- 그 임시 폴더가 지워지면 훅·바로가기 명령이 깨진다. 정식 판 배포 뒤 앱 바이너리로 `relay install`을 다시 해야 한다.

```hc-findings
중간	crates/teamproxy-core/src/gemini_mcp/relay.rs:261	/gemini-web-effort(relay effort)가 끈 대화·기본값 off에서도 enabled:true로 중계를 켬
중간	crates/teamproxy-gui/src/state.rs:2610	숨김 트레이 토글 복원이 selected_pool 직접 대입으로 SelectPool 정리(BYOK 가림·원격 입력 비움·detail) 건너뜀
중간	crates/teamproxy-gui/src/state.rs:6557	외부 변경 2초 동기화 시험이 TickRefresh 기본값 읽기를 덮지 못함(읽기 제거 뮤테이션 통과)
중간	crates/teamproxy-gui/src/views/gemini_mcp.rs:277	scan 끝 플러그인 재설치와 중계 설치/해제 상호 배제 없음 — 해제한 플러그인 재설치 가능
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:346	parse_shortcut_command_args·parse_effort_command_args가 제품 경로에서 안 쓰이는 공개 함수(시험만)
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:632	englishTitle 없는 기존 레지스트리로 install 시 /gemini-web-carbon 대신 /gemini-web-ultra 생성
낮음	crates/teamproxy-gui/src/backend.rs:5311	GUI scan 뒤 바로가기 갱신 실패를 조용히 버림(CLI는 안내)
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:938	웹 모델 id가 문자 제한 없이 SKILL.md 실행 명령 템플릿에 들어감($() 미차단)
낮음	crates/teamproxy-gui/src/state.rs:2595	GeminiRelayDefaultSynced에 세대 번호 없어 늦은 읽기가 ✓를 한 틱 되돌림
낮음	crates/teamproxy-gui/src/backend.rs:5230	기본값 읽기 실패 시 unwrap_or_default로 account/model/effort 비워 씀(기존 결함, 트레이로 확대)
```
