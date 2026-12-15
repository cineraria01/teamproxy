# 감사 tp-relay-default @ 97cdb054029bfa9c79dbd2d238378ffaefa03300 (1차, 읽기 전용)

감사자 모델: claude-opus-5-5. 범위: `origin/main...97cdb05` (11파일, +1605/−167). 판정: **높음 0 · 중간 0 · 낮음 4**. 착지해도 된다.

## 돌린 것
- 읽기 사본(97cdb05)에서 `cargo test -p teamproxy-core -p teamproxy-cli -p teamproxy-gui`를 별도 CARGO_TARGET_DIR로 돌렸다. 모두 통과했다(core 390, gui 184, cli 54·35·34·14 등, 실패 0).
- 새 시험 8개를 이름으로 따로 돌렸다. 모두 ok:
  `handle_pre_invocation_full_priority_matrix_with_global_default`, `default_state_is_private_outside_session_dir_refuses_symlinks_and_never_collides`, `cli_relay_default_on_off_status_and_hook_priority`, `cli_relay_default_with_installed_plugin_and_reinstall_refresh`, `gemini_relay_default_read_is_read_only_and_fail_open`, `gemini_relay_default_toggle_preserves_options_and_refuses_symlinks_without_path_leak`, `relay_default_toggle_transitions_toasts_and_error_handling`, `relay_default_button_states_and_hint_branches`.
- `cargo clippy -p teamproxy-core -p teamproxy-cli -p teamproxy-gui --all-targets -- -D warnings`: 통과했다. 경고 0이고, 원래 있던 block v0.1.6 future-incompat 안내만 나온다.
- 새 시험이 origin/main에서 실패하는지 봤다. 옛 코드에는 새 함수(`relay_default_path`·`write_default_state` 등)가 없어 컴파일부터 실패한다. 그래서 옛 코드에서 실패한다는 사실은 따로 돌리지 않아도 분명하다.
- diff를 `git diff | grep`으로 훑었다. 새 `cfg(`·고정 sleep·새 의존성은 없다. 시험은 HOME·XDG·`TEAMAGY_AGY_BIN`을 임시 경로로 돌린다. 실제 `~/.config`·`~/.gemini`·`agy`는 건드리지 않는다.
- 실제 `agy plugin list --json`을 읽기 조회로 한 번 돌렸다. 최상위 배열이고 `name/enabled/version/skills/agents/hooks` 칸이 있다. 자체 점검의 바깥 가정 기술과 맞는다.

## 원 지시문 대조
1. 기본값 파일 `<cfg>/teamproxy/gemini-relay-default.json`은 `RelaySessionState`를 재사용한다. 공통 `write_state_file`로 0600 원자 쓰기·잠금·링크 거부를 대화별 파일과 함께 쓴다. 파일이 없거나 깨졌거나 링크면 꺼짐으로 본다. 충족한다(`relay.rs` `read_default_state_or_off`, 시험 있음).
2. 훅 우선순위는 가드(invocationNum≠0·parent·root 불일치) → 대화 파일(켜짐·꺼짐 모두 이김) → 기본값 → `{}` 순서다. 깨진 대화 파일은 `{}`이고, 기본값으로 켜진 주입 문구에는 `| source=default`가 붙는다. 충족한다. 12칸 행렬 시험, 가드 4종, 슬래시 문맥 시험이 있다.
   훅이 읽는 파일과 CLI가 쓰는 파일이 같은지 확인했다. 훅 진입점 `cmd_relay_hook`은 `default_relay_state_dir()`를 넘기고, `handle_pre_invocation`은 그 부모 폴더에서 기본값을 찾는다. CLI `default on`은 `default_config_dir()` 아래에 쓴다. 둘은 같은 파일이다.
3. CLI에 `relay default on|off|status [--account|--model|--effort] [--json]`이 있다. `relay status`에도 기본값 줄과 칸이 나온다. 플러그인이 없을 때 `default on`은 저장하고 안내만 하며 자동 설치는 하지 않는다. 충족하고, 시험이 있다.
4. GUI에는 「항상 중계」 버튼이 하나 있다. seq 무효화를 재사용하고, 상태 읽기는 파일만 읽는다. 충족한다.
5. 스킬 문구 두 줄이 들어갔고, 다시 설치하면 새 문구로 바뀐다. 충족한다(`fake_agy_cli` 재설치 시험).
6. README·CLAUDE.md에 한 줄씩 들어갔다. 충족한다. 버전·태그는 바꾸지 않았다.

## 운영 장면
- ① 깔리는 순간 (확인함): 이미 설치된 v2.0.30 플러그인의 hooks.json은 실행 파일 경로를 가리킨다. 그래서 새 판 훅이 바로 돈다. 기본값 파일이 없으면 꺼짐이므로 v2.0.30과 똑같이 동작한다. 이미 있는 대화별 파일은 계속 이긴다. 옛 스킬 문구는 `relay install`을 다시 할 때까지 그대로지만, 문구만 다르고 동작에는 상관없다. 재설치 시험으로 확인했다.
- ② 두 번째 (확인함): `default on`을 반복하면 덮어쓴다. 플래그 없이 다시 켜면 계정·모델이 비워진다(`relay on`과 같은 규칙). GUI 토글과 `default off`는 계정·모델을 보존한다. backend·CLI 시험으로 확인했다.
- ③ 순서 반대 (확인함): 설치 전에 `default on`을 하면 저장하고 안내한다(시험). 기본값이 켜진 채 `relay uninstall`을 하면 훅이 불리지 않아 아무 일도 없고, GUI는 설치 필요 안내를 보인다(시험).
- ④ 외부 가정 (확인함): Antigravity 훅 입력 칸(conversationId·invocationNum·parentConversationId)은 v2.0.30 가정 그대로다. 이번 diff가 새로 기대는 칸은 없다. `agy plugin list --json` 형식은 위 실측으로 확인했다.

## 지적 (모두 낮음)

### 낮음 1: 설치는 됐는데 「설치되지 않아」라고 안내함
- 자리: `crates/teamproxy-gui/src/views/gemini_mcp.rs:306` (`relay_hint`의 `(false, true)` 분기), `crates/teamproxy-gui/src/state.rs`의 `GeminiRelayDefaultFinished` 토스트.
- 무엇이 틀렸나: 기본값이 켜져 있고 플러그인이 아직 동작하지 않는 경우는 모두 `RELAY_DEFAULT_NEEDS_INSTALL_HINT`(「중계 플러그인이 설치되지 않아 … 「중계 설치」를 누르세요」) 하나로 처리된다. 플러그인이 설치됐지만 꺼진 경우(`installed=true, enabled=false`)에도 이 문구가 나와 사실과 다르다. agy가 없으면 「중계 설치」 버튼이 꺼진다(`relay_install_enabled = relay_idle && relay_agy && …`, 312줄). 이때도 같은 문구가 나와서, 사용자가 따를 수 없는 안내가 된다.
- 근거: 시험 `relay_default_button_states_and_hint_branches`가 설치·꺼짐 상태에서 이 문구를 기대값으로 고정해 두었다. 판단 기준도 다르다. CLI는 `installed && enabled`로, GUI는 `agy_available && installed && enabled`로 본다.
- 고치는 방향: 「중계 플러그인이 켜져 있지 않아 아직 동작하지 않습니다」처럼 상태에 매이지 않는 문구로 바꾼다. 아니면 설치 안 됨·꺼짐·agy 없음을 나눠 안내한다.

### 낮음 2: 읽을 수 없는 기본값 파일을 상태 화면에서 그냥 「꺼짐」으로 보임
- 자리: `crates/teamproxy-core/src/gemini_mcp/relay.rs:197` `read_default_state_or_off`와 이를 부르는 곳(CLI `cmd_relay_default_status`·`relay status`, GUI `gemini_mcp_status`, `spawn_blocking` 실패 때 쓰는 대체 경로 `backend.rs:5256`).
- 무엇이 틀렸나: 기본값 파일이 깨진 JSON이거나 심볼릭 링크면 훅에서는 꺼짐으로 보는 것이 맞다(지시문대로다). 그런데 상태 화면도 아무 표시 없이 「꺼짐」만 보인다. 그래서 사용자가 「켰는데 왜 꺼짐?」일 때 원인을 찾을 단서가 없다. GUI에서는 링크 파일일 때 켜기를 눌러야 그제야 오류 토스트가 뜬다.
- 고치는 방향: 상태 경로에서만 `read_default_state`의 Err을 「기본값 파일을 읽지 못함(꺼짐으로 처리)」 한 줄로 보인다.

### 낮음 3: 「모든 대화」에 headless agy(hc-peer·자동 실행)도 들어간다는 안내가 없음
- 자리: `crates/teamproxy-core/src/gemini_mcp/relay.rs:1022` (대화 파일이 없으면 기본값을 따르는 곳), README 「항상 중계」 문단, GUI `RELAY_DEFAULT_ON_HINT`.
- 무엇이 빠졌나: 기본값이 켜지면 parent 없는 최상위 agy 대화가 모두 Gemini 웹으로 넘어간다. 사람이 연 대화뿐 아니라 `agy -p`나 `hc-peer peer_ask agy` 같은 자동 실행도 넘어간다. EGO 실행은 기계 전체 잠금(`gemini-ego.lock`)이 걸려 한 번에 하나만 돈다. 그래서 agy 세션 여럿이 동시에 돌면 바쁨 오류를 받을 수 있다. 사용자가 정한 「모든 대화」와 맞으니 결함은 아니다. 다만 이 맥에서 agy를 동료 에이전트로 쓰는 운영과 부딪힐 수 있는데, 문서와 안내에 그 말이 없다.
- 고치는 방향: README와 GUI 안내에 「자동 실행 agy도 포함되며 동시 실행은 하나씩 처리됨」 한 줄을 넣는다. 지휘가 실기 확인할 때 hc-peer agy 사용과 겹치는지도 본다(선택).

### 낮음 4: 같은 정보를 `bool`과 `RelaySource` 두 꼴로 들고 다님
- 자리: `crates/teamproxy-core/src/gemini_mcp/relay.rs:905` (`RelaySource`), `format_relay_context(…, from_default: bool)`, `format_relay_instruction(…, source: RelaySource)`.
- 무엇이 틀렸나: `from_default: bool`을 계산한 뒤 다시 `RelaySource`로 바꿔 넘긴다. 동작에는 문제가 없고, 군더더기다.
- 고치는 방향: bool 하나로 통일한다.

## 자체 점검 파일
`~/.local/share/hc-fill/reports/tp-relay-default.precheck.md`가 있다. 이웃(호출자) 기술은 `git grep`으로 맞춰 봤고 사실과 맞다. `handle_pre_invocation`을 부르는 곳은 `cmd_relay_hook`과 core 시험뿐이고, `GeminiMcpStatusVm`을 만드는 자리도 모두 갱신됐다. 적힌 시험 이름은 모두 실제로 있고 통과한다. 「1,095 passed」 총수는 확인하지 못했다. 감사에서 workspace 전체를 돌리지 않았기 때문이다(바뀐 크레이트 3개는 통과).

```hc-findings
낮음	crates/teamproxy-gui/src/views/gemini_mcp.rs:306	설치됐지만 꺼진 플러그인·agy 없음에도 「설치되지 않아」 안내를 보임
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:197	깨진·링크 기본값 파일을 상태 표시에서 아무 표시 없이 꺼짐으로 보임
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:1022	항상 중계가 headless agy(hc-peer 등)까지 중계한다는 안내가 없음
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:905	from_default bool과 RelaySource enum이 같은 정보를 중복 표현
```
