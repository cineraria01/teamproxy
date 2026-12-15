# 감사 atq3e2v-i3gsxj — tp-relay-model-shortcuts @ 3d15d5a6bf598e63ae000727ca7c54e11cfb03b8 (2차, 읽기 전용)

- 감사자: Claude Opus 5.5. 원 작업 트리(`/Users/cineraria/src/teamproxy.wt/tp-relay-model-shortcuts`, HEAD = 3d15d5a 확인)는 읽기만 했다. 시험·뮤테이션·재현은 `git archive 3d15d5a`로 푼 임시 사본과 임시 HOME에서만 돌렸고, 띄운 상주 프로세스는 없다.
- 범위: 앞 차수 지적 10건의 고침(`git diff 2f1c19b..3d15d5a`, 6파일 +820/−159)을 먼저 봤고, 전체 범위는 `origin/main...3d15d5a`(14파일 +3402/−205)다. 1차에서 확인한 곳은 짧게 다시 봤다.

## 판정 요약
높음 0 · 중간 1 · 낮음 3.
- 1차 지적 10건 가운데 9건은 고쳐졌고, 시험이 고침을 지킨다(뮤테이션으로 확인).
- 남은 것: 지적 4번 고침 가운데 core의 「플러그인 작업 잠금」(다른 프로세스끼리 직렬화하고, 잠금 안에서 설치 여부를 다시 확인)을 덮는 시험이 없다. 세 곳의 잠금을 모두 지워도 core 시험이 전부 통과한다. 자체 점검은 이 잠금을 검증하는 시험이라며 이름을 들었지만, 그 이름의 시험은 없다.

## 돌린 것 (근거)
- `cargo test -p teamproxy-core --lib gemini_mcp` → 98 통과 / 0 실패
- `cargo test -p teamproxy-cli --test gemini_mcp` → 37 통과 / 0 실패
- `cargo test -p teamproxy-gui -- gemini relay tray scan` → 31 통과 / 0 실패
- `cargo clippy -p teamproxy-core -p teamproxy-cli -p teamproxy-gui --all-targets -- -D warnings` → 통과(`block v0.1.6` future-incompat 경고만 있다. 이전부터 있던 것)
- 하드 제약(2f1c19b..3d15d5a): 새 `#[cfg(target_os|unix|windows)]` 0건, `sleep`·`Duration::from_*` 추가 0건, Cargo.toml·Cargo.lock·스크립트 변경 0건
- 뮤테이션(임시 사본, 하나씩 되돌린 뒤 원상 복구 확인):

  | 되돌린 것 | 결과 |
  |---|---|
  | M1 `update_session_effort_with`를 `enabled: true`로 | `update_session_effort_preserves…` 실패 ✔ (1차 지적 1) |
  | M2 TickRefresh에서 `relay_default_sync_task` 빼기 | `tray_gemini_relay_toggle_syncs…` 실패 ✔ (1차 지적 3) |
  | M3 `begin_scan`의 `relay_action.is_some()` 검사 빼기 | `accounts_scan_refreshes_relay…` 실패 ✔ (1차 지적 4, GUI) |
  | M4 `apply_relay_default_sync`의 세대 비교 빼기 | `tray_gemini_relay_toggle_syncs…` 실패 ✔ (1차 지적 9) |
  | M5 트레이 복원을 `selected_pool` 직접 대입으로 되돌리기 | `tray_gemini_relay_toggle_syncs…` 실패 ✔ (1차 지적 2) |
  | M7 `install_with_models`·`refresh_if_installed_with`·`uninstall_with`의 `acquire_plugin_op_lock` 셋 모두 빼기 | **core relay 시험 18개 모두 통과 ✘** (아래 지적 1) |

- 실제 바이너리 재현(임시 HOME·XDG, `TEAMAGY_AGY_BIN` 없는 경로):
  ```
  relay on conv1 --model m-carbon --effort low → enabled:true
  relay off conv1                              → enabled:false
  relay effort conv1 high                      → "…high로 바꿨습니다 (…) (중계는 꺼져 있음 — /gemini-web으로 켜기)"
  relay-hook {conv1, "안녕"}                    → {}          (1차에는 강제 중계)
  relay effort conv2 deep --json (기본값 없음) → enabled:false (1차에는 true)
  relay-hook {conv1, "/gemini-web-effort turbo"} → 문맥 끝에 "| effort_error=잘못된 요청: 알 수 없는 effort 값…]"
  gemini-relay-default.json = "{broken" 에서 relay default off → ok:false "…올바른 JSON이 아닙니다", 파일은 "{broken" 그대로
  ```

## 1차 지적별 확인
| # | 1차 등급 | 상태 | 근거 |
|---|---|---|---|
| 1 effort가 끈 대화를 켬 | 중간 | 고쳐짐 | `relay.rs:308` `enabled: base.enabled`, 잠금 하나 안에서 읽고 고쳐 씀. 위 재현과 M1 |
| 2 트레이 복원이 SelectPool 정리를 건너뜀 | 중간 | 고쳐짐 | `state.rs:2675` `self.update(Message::SelectPool(Agy))`와 `reveal_window_task`를 함께 실행. 시험이 BYOK 가림·원격 입력 3종·detail·reading을 단언한다. M5 |
| 3 틱 읽기를 시험이 덮지 못함 | 중간 | 고쳐짐 | `relay_default_sync_in_flight`로 시험이 틱 읽기를 직접 본다. M2 |
| 4 scan과 중계 설치/해제의 경합 | 중간 | GUI 쪽은 고쳐짐, core 잠금은 시험 없음 | GUI는 `begin_scan`↔`begin_relay_action`을 서로 거절하고 버튼도 끈다(M3). core 잠금은 아래 지적 1 |
| 5 파서 함수를 제품 경로에서 안 씀 | 낮음 | 연결됨(일부) | 훅이 `parsed_effort=`·`effort_error=`를 넣는다. 다만 SKILL 문서가 이 값을 거의 쓰지 않는다(아래 지적 4) |
| 6 영어 이름 없는 레지스트리 | 낮음 | 고쳐짐 | CLI `needs_rescan_for_english_names`·안내, GUI 토스트·카드 꼬리말 |
| 7 GUI scan 뒤 갱신 실패를 조용히 버림 | 낮음 | 고쳐짐 | `relay_warning`이 `scrub_gemini_error`를 거쳐 오류 토스트로 나간다. 시험 있음 |
| 8 모델 id 문자 제한 | 낮음 | 고쳐짐 | `is_safe_model_id`(`[A-Za-z0-9_-]`, 128자 이하)를 통과하지 못하면 바로가기를 만들지 않는다. 이 맥의 실제 id 4개(16자리 hex)는 모두 통과한다 |
| 9 세대 번호 없음 | 낮음 | 고쳐짐 | `relay_default_gen`. M4 |
| 10 기본값 읽기 실패 시 비워 씀 | 낮음 | 고쳐짐 | `set_default_enabled_with`가 잠금 하나 안에서 읽고 고쳐 쓰며, 깨진 JSON이면 Err. CLI·GUI·트레이가 모두 이 함수를 쓴다. 위 재현 |

## 지적

### 1. [중간] core 플러그인 작업 잠금(다른 프로세스끼리 직렬화, 잠금 안에서 재확인)을 덮는 시험이 없음
- 위치:
  - `crates/teamproxy-core/src/gemini_mcp/relay.rs:1648–1653` (`refresh_if_installed_with`: 잠금을 잡은 뒤 설치 여부를 다시 확인)
  - `:1609` (`install_with_models`), `:1662` (`uninstall_with`)
- 무엇이 틀렸나: 1차 지적 4의 「CLI `accounts scan` + GUI 해제」 경로(다른 프로세스, 순서가 반대인 경우 — 감사 규칙 ③)를 막는 것은 이 잠금뿐이다. 그런데 세 잠금을 모두 지워도(뮤테이션 M7) core relay 시험 18개가 다 통과한다.
  - 지금 있는 시험(`refresh_if_installed_updates_model_skills_prunes_stale_and_leaves_outside_untouched`의 끝부분)은 「해제가 끝난 **뒤에** refresh」만 본다. 이 경우는 잠금 앞의 빠른 확인이 이미 걸러 내므로, 잠금도 잠금 안의 재확인도 시험되지 않는다.
  - 자체 점검이 근거로 든 `refresh_after_uninstall_never_reinstalls_and_plugin_lock_serializes_ops`는 저장소에 없는 이름이다(`git grep` 0건).
- 코드만 읽으면 순서는 맞다(빠른 확인 → 잠금 → 재확인 → 스테이징·설치, 해제도 같은 잠금). 다만 감사 규칙대로, 시험이 덮지 않는 가정이라 중간이다.
- 고치는 방향: 테스트에서 `acquire_plugin_op_lock(cfg)`를 먼저 잡고, 다른 스레드에서 `refresh_if_installed_with`를 시작한다. 가짜 runner가 「설치됨」을 돌려주는 동안 시작해야 한다. 그다음 `list_override`를 「미설치」로 바꾸고 잠금을 푼다. refresh가 `Ok(None)`을 돌려주고 `pdir`를 다시 만들지 않는지 확인한다. 기다림은 testkit `wait_until`/`HANG_GUARD`로 한다.

### 2. [낮음] 자체 점검(precheck)의 시험 이름 두 개가 실제와 다름
- `refresh_after_uninstall_never_reinstalls_and_plugin_lock_serializes_ops`: 이런 시험은 없다. 내용은 `refresh_if_installed_updates_model_skills_prunes_stale…` 끝에 붙어 있고, 직렬화는 시험하지 않는다.
- `set_default_enabled_preserves_fields_and_refuses_corrupt_json`: 실제 이름은 `…_refuses_malformed_json`(`relay.rs:3652`)이다.
- 그 밖에 적힌 것(지적별 고친 자리, 전체 검증 1,110건 통과 주장)은 이 감사가 바뀐 범위에서 다시 돌린 결과와 어긋나지 않는다. 전체 검증은 다시 돌리지 않았다.

### 3. [낮음] 플러그인 잠금 대기 10초가 잠금을 쥔 작업 길이보다 짧을 수 있음
- 위치: `relay.rs:53` (`LOCK_TIMEOUT` 10초), `:44` (`DEFAULT_AGY_TIMEOUT` 15초)
- 무엇이 틀렸나: 설치·갱신은 잠금을 쥔 채 `agy plugin validate`와 `install`(+enable)을 돌린다. 각각 최대 15초다. 그래서 겹친 쪽(예: scan 갱신 중 CLI `relay uninstall`)은 기다리지 못하고 「중계 플러그인 작업 잠금을 열지 못해 중단했습니다」로 실패할 수 있다.
- 데이터는 깨지지 않는다. 오류가 보이고, 다시 하면 된다.
- 고치는 방향: 플러그인 잠금만 `DEFAULT_AGY_TIMEOUT × 단계 수`보다 길게 기다리게 하거나, 오류 문구에 「다른 중계 작업이 진행 중 — 잠시 뒤 다시」를 넣는다.

### 4. [낮음] 훅이 넣는 `parsed_effort=`·`effort_error=`를 SKILL 문서가 거의 쓰지 않음(1차 지적 5의 연결이 실질적으로는 안내용)
- 위치: `relay.rs:1054–1055` (`render_skill_model_md`가 강도를 스스로 다시 해석하라고 함), `:1017` (effort 스킬은 `effort_error`만 언급하고 `parsed_effort`는 언급하지 않음)
- 무엇이 틀렸나: 파서는 이제 훅 경로에서 불린다. 하지만 모델 바로가기 스킬은 문맥의 `parsed_effort`·`effort_error`를 읽으라고 하지 않고 2단계에서 직접 해석한다. 결국 실제 강도는 여전히 모델의 해석과 CLI의 `parse_strict` 검증이 정한다.
- 결과가 틀리지는 않는다. 해석 규칙이 서로 같고 CLI가 최종 검증하기 때문이다.
- 고치는 방향: 두 SKILL에 「문맥에 `parsed_effort`가 있으면 그 값을 `--effort`로 쓰고, `effort_error`가 있으면 안내하고 멈춘다」를 적는다.

## 운영 장면 (①~④)
- **① 깔리는 순간 이미 쌓인 상태**
  - 이 맥의 레지스트리(12-15 19:35)는 모델 4개 모두 `englishTitle`이 없다. 그래서 install 때 `needs_rescan_for_english_names: true`와 안내가 나온다. 확인함: `has_models_missing_english_title` 시험, 그리고 실제 레지스트리를 읽어 본 결과(`자동 모드`·`카본`은 영어 slug를 만들 수 없음).
  - 이 맥의 실제 모델 id 4개(`1d44b34b…` 등 16자리 hex)는 새 id 제한을 통과한다. 그래서 바로가기가 사라지지 않는다. 확인함.
  - 기존 `gemini-relay-default.json`(`enabled`만 있는 파일)은 새 잠금 경로에서 그대로 읽힌다. 확인함: 재현과 시험.
  - 지금 설치된 플러그인(12-16 00:10, `/Applications/TeamProxy.app` 바이너리)에는 `gemini-web`·`gemini-web-off` 스킬만 있다. 새 판을 낸 뒤 `relay install` 또는 계정 scan을 해야 바로가기와 `/gemini-web-effort`가 생긴다. README에 적혀 있다. 지적은 아니고, 지휘에 참고로 알린다.
- **② 두 번째 실행**: refresh를 다시 돌리면 사라진 모델 폴더만 지우고, 그 밖은 그대로다. 잠금 파일도 매번 풀린다. 확인함: 시험이 `…plugin.lock.lock`이 남지 않는지 단언한다. 1차의 M1 뮤테이션도 이 경로를 잡았다.
- **③ 순서가 반대일 때**
  - GUI 안에서 scan과 중계 설치/해제가 겹치는 경우: 서로 거절하고 버튼도 꺼진다. 확인함(M3).
  - 다른 프로세스가 겹치는 경우(CLI scan + GUI 해제): **지적 1**(잠금은 맞지만 시험이 없다).
  - 늦게 도착한 기본값 읽기는 세대 번호로 버린다. 확인함(M4).
- **④ 외부 동작 가정**: `agy plugin list --json`의 `skills` 칸은 1차에서 실기로 확인했다. 이번 고침은 agy 호출 형태를 바꾸지 않았다. 지금 설치본도 `skills/` 폴더 구조가 같다. 잠금은 우리 쪽 파일 잠금만 쓰고, 외부 서비스의 동작을 새로 가정하지 않는다.

```hc-findings
중간	crates/teamproxy-core/src/gemini_mcp/relay.rs:1649	core 플러그인 작업 잠금(교차 프로세스 직렬화·잠금 안 재확인)을 덮는 시험 없음 — 세 잠금 제거 뮤테이션 통과
낮음	-	precheck가 든 시험 이름 2개가 실제와 다름(plugin_lock_serializes_ops 없음, corrupt_json→malformed_json)
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:53	플러그인 잠금 대기 10초 < 잠금 쥔 agy validate/install(각 15초) — 겹치면 대기 대신 실패
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:1055	훅의 parsed_effort/effort_error를 모델 바로가기·effort SKILL이 거의 쓰지 않음(안내용 연결)
```
