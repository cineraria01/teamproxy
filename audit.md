# 감사 atq3mf4-1n228s — tp-gemini-scan-setup @ 1ddaa9487aae4a1626d16a09a36358ffa1e0faa5 (1차, 읽기 전용)

감사자: Claude Opus 5.5 (claude-opus-5-5), pro-m5max 읽기 사본(`/Users/cineraria/.hctmp.noindex/PUpBPN/rc`, HEAD 1ddaa94).
범위: `git diff origin/main...1ddaa94` — `crates/teamproxy-gui/src/{backend.rs,state.rs,views/gemini_mcp.rs}`, `README.md`, `CLAUDE.md` (5파일 +1447/−143, 커밋 1개).

## 판정 요약
높음 0 · 중간 0 · 낮음 3. 착지 가능. 낮음 1번은 지시문 문구끼리 엇갈린 자리라 지휘가 한 번 보고 정하면 된다.

## 돌려 본 것 (작업 트리 무변경)
- `cargo test -p teamproxy-gui --bin teamproxy-gui -- gemini` → **28 passed, 0 failed** (새 `gemini_scan_setup_*` 7건, `scan_line_reflects_setup_outcomes_and_card_shows_auto_setup_note`, `running_actions_disable_their_buttons`, `relay_states_and_button_enablement` 포함).
- `cargo test ... -- accounts_scan` → **2 passed** (`accounts_scan_prevents_overlap_and_updates_accounts_and_ego_installed`, `accounts_scan_updates_registration_relay_and_single_line_toast`).
- 변이 시험(사본에서만, 끝나고 원복·`git status` 깨끗 확인): `backend.rs:5428` `if cur_relay.installed && cur_relay.enabled` → `if cur_relay.installed`로 바꾸면 `gemini_scan_setup_reinstalls_after_user_unregistered_and_uninstalled`가 **FAILED**(backend.rs:8626). 「설치됐지만 꺼진 중계 → 설치(활성화)」 분기를 시험이 실제로 잡는다.
- 새 시험이 origin/main에서 실패하는지: 새 시험이 부르는 `run_gemini_scan_setup_with`·`format_gemini_scan_summary`·`GeminiScanSetupOutcome`가 origin/main에 없어 컴파일 단계에서 실패(자명) — 그래서 위 변이 시험으로 대신 확인했다.
- 원래 폴더 `/Users/cineraria/src/teamproxy.wt/tp-gemini-scan-setup`: `git status` 깨끗, HEAD 1ddaa94 그대로. 띄운 프로세스 없음(cargo test는 포그라운드로 끝남).

## 자체 점검(precheck) 대조
- 파일 있음. 적힌 시험 이름 9개 장면 모두 실제로 존재하고 통과함을 확인.
- (이웃) `begin_scan`/`begin_action`/`begin_relay_action`/`apply_status`/`card_model` 같이 고침 — diff와 일치. `dashboard.rs` 시그니처 불변 확인.
- (바깥 가정) `agy plugin list --json` 실제 출력(최상위 배열, `name`·`enabled`·`skills`) ↔ `FakeAgyRunner` 일치 주장 — `relay.rs::parse_plugin_list_json`이 쓰는 칸과 맞는다.
- 빠진 것: precheck 5번이 「Antigravity 꺼짐 → 중계 미시도」를 실패 장면으로 적었는데, 원 지시문 2번은 「꺼짐 → 등록 또는 다시 등록」이다. 이 해석 차이를 지휘 갈림길로 올리지 않았다(아래 낮음 1).

## 원 지시문 대조
| 지시문 항목 | 결과 |
|---|---|
| 1 ready 0이면 등록·설치 안 함 | 확인함 — `backend.rs:5637` 조기 반환, `gemini_scan_setup_skips_all_steps_when_zero_ready_accounts` (단, 낮음 2) |
| 2 같은 등록 함수 재사용, 남의 항목·깨진 JSON·심볼릭 링크 거절 | 확인함 — `write_gemini_registration`/`read_gemini_registration` 그대로(새 등록 경로 없음), conflict·broken·symlink 시험이 파일 바이트 불변 검증. 「꺼짐」만 낮음 1 |
| 3 중계: 미설치 → `gemini_relay::install`, 설치됨 → `refresh_if_installed`, agy 없음 → 건너뜀 안내 | 확인함 — 설치됐지만 꺼진 플러그인은 install(활성화)로 감(사용자 결정 「빠진 것은 늘 채움」과 맞음, CLAUDE.md에 명시) |
| 4 앞 단계 실패 시 뒤 단계 안 함, 한 줄 결과, `scrub_gemini_error` | 확인함 — MCP 실패 시 `relay_status_fn`조차 0회(시험이 `relay_touched == 0` 검증), 오류 글 스크럽 시험(경로·`sk-ant-…` 비노출) |
| 5 상호 거절 유지 + 새 단계도 그 안에서 | 확인함 — `begin_scan`이 `action.is_some()`도 거절, `begin_action`이 스캔 중 거절, 카드 버튼(`register/unregister/relay_install/relay_uninstall/scan_enabled`) 비활성, 새 단계는 스캔 Task 안(spawn_blocking)에서 돈다. core 플러그인 잠금은 `install_with_models`/`refresh_if_installed_with` 안에서 그대로 잡힘 |
| 6 카드 안내 한 줄, README·CLAUDE.md | 확인함 — `SCAN_AUTO_SETUP_NOTE`, 좁은 폭 레이아웃 시험 통과, 문서 갱신 |
| 「항상 중계」 절대 미변경 | 확인함 — 새 코드에 `relay_default`/`set_default_enabled*` 호출 0, 시험이 파일 미생성·바이트 보존 검증 |
| CLI `accounts scan` 미변경 | 확인함 — CLI 파일 diff 없음 |
| 하드 제약(순수 Rust, OS 분기, 외부 네트워크·고정 sleep 금지) | 확인함 — 새 시험은 임시 폴더 + `FakeAgyRunner`, sleep·네트워크 없음, `#[cfg]` 추가 없음 |

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: 이미 등록·설치된 사용자 → `AlreadyConfigured`+`Refreshed`(mcp_config 바이트 불변, enable 0회 — 멱등 시험). 일부러 해제해 둔 사용자 → 다음 스캔에서 다시 등록·설치되고 결과 줄에 「등록함·설치함」(사용자 결정대로, 시험 있음). Antigravity에서 MCP를 꺼 둔 사용자 → 매 스캔마다 「MCP 등록 실패: 등록됨 — Antigravity에서 꺼 둠…」 오류 토스트 + 중계 미설치(낮음 1). CLI 미설치 GUI 사용자 → 매 스캔 「MCP 등록 실패: TeamProxy CLI를 찾지 못했습니다…」(앞 단계 실패 규칙대로, 시험 있음).
- ② 두 번째 실행: 확인함 — `gemini_scan_setup_idempotent_when_already_configured_only_refreshes_commands`(install 0회·enable 추가 0회·파일 불변).
- ③ 순서 반대: 상태 읽기 진행 중 스캔 → `begin_scan`이 읽기를 무효화하고 `apply_status`는 스캔 중 registration/relay/accounts를 덮지 않음(diff state.rs:648~). 등록·중계 작업 중 스캔 / 스캔 중 등록·중계 → 양쪽 거절(시험 있음). CLI가 바깥에서 동시에 `relay uninstall`을 돌리면 `relay_status_fn`(잠금 밖) 뒤 install이 다시 설치할 수 있으나 「빠진 것은 늘 채움」 결정과 같은 결과라 지적 안 함. 늦게 온 스캔 결과는 `relay_action`/`action`이 돌 때 relay·registration을 덮지 않음(시험 있음).
- ④ 외부 도구 가정: `agy plugin list --json` 꼴은 레인이 실제 출력으로 대조(precheck). `agy plugin install`을 이미 설치된 플러그인에 다시 부르는 것은 기존 `refresh_if_installed_with`가 이미 의존하는 동작이라 새 가정 아님. `status()`가 5초(`STATUS_AGY_TIMEOUT`) 안에 못 끝나는 경우는 낮음 3.

## 지적

### 낮음 1 — Antigravity에서 꺼 둔 MCP 항목을 다시 켜지 않고 「등록 실패」로 멈춤 (지시문 문구와 엇갈림)
- 파일: `crates/teamproxy-gui/src/backend.rs:5369` (`run_gemini_scan_setup_with`의 `Ok(Some(after))` 비활성 분기)
- 무엇: 원 지시문 2번은 「없음·**꺼짐**·다른 실행 파일 → 등록 또는 다시 등록」인데, core `registration::register`는 `disabled`를 Antigravity가 둔 대로 유지하므로(registration.rs 주석 「`disabled` stays as Antigravity set it」) 꺼진 항목은 그대로 꺼진 채 `Failed("등록됨 — Antigravity에서 꺼 둠…")`가 되고 중계도 건너뛴다. 결과 줄이 「MCP 등록 실패: 등록됨 — …」로 앞뒤가 맞지 않는다. 경로가 옛것이면서 꺼진 경우(`current:false, disabled:true`)는 파일의 command를 실제로 고쳐 쓰고도 「실패」로 보고한다.
- 근거: 시험 `gemini_scan_setup_stops_before_relay_on_mcp_conflict_broken_json_symlink_or_disabled` 4번 장면이 이 동작을 명시적으로 고정(`disabled_line.contains("MCP 등록 실패:") && …"Antigravity에서 꺼 둠"`).
- 판단: 「같은 함수 재사용·새 등록 경로 금지」(카드 「등록」 버튼도 꺼짐 상태에선 비활성)와 지시문 2번 문구가 서로 엇갈려 레인이 안전한 쪽을 고른 것이라 결함으로 막지는 않는다. 다만 레인이 이 해석을 갈림길로 보고하지 않았다.
- 고치는 방향: 지휘가 정한다 — (가) 지금처럼 두되 문구를 「MCP가 Antigravity에서 꺼져 있음 — Antigravity MCP 설정에서 켜세요」로 바꿔 「실패」 대신 안내로, (나) 사용자 결정 「빠진 것은 늘 채움」을 꺼짐까지 넓혀 core에 `disabled` 해제 경로를 더함(새 쓰기 경로라 지휘 승인 필요).

### 낮음 2 — 정상 계정 0개 스캔에서 설치된 중계의 모델 명령 갱신까지 빠짐 (예전 동작 회귀)
- 파일: `crates/teamproxy-gui/src/backend.rs:5637`
- 무엇: 예전 GUI 스캔은 결과와 무관하게 `refresh_if_installed`로 설치된 플러그인의 `/gemini-web-<모델>` 명령을 새 등록부 기준으로 갱신(가지치기)했다. 이제 `ready == 0`이면 갱신도 건너뛴다. 실패·로그인 필요 계정은 스캔이 `models: Vec::new()`로 저장하므로(web.rs `scan_accounts`의 `make_failed`) 모두 로그인이 풀리면 GUI 스캔 뒤에도 옛 바로가기가 남는다. CLI `accounts scan`은 여전히 갱신해 GUI·CLI가 다르게 동작한다. README 4번은 「카드의 「EGO에서 계정 찾기」 뒤 … 모델 명령 목록도 자동 갱신」이라 적혀 있다.
- 근거: `gemini_scan_setup_skips_all_steps_when_zero_ready_accounts`가 refresh 0회를 고정. 지시문 1번 「여기서 멈추고 **지금처럼** 안내(등록·설치 안 함)」는 갱신까지 막으라는 뜻으로 읽기 어렵다.
- 고치는 방향: `ready == 0`일 때도 등록·설치 없이 `refresh_if_installed`만 돌리고(예전과 같음) 시험 기대를 바꾼다.

### 낮음 3 — 중계 상태 조회가 실패·시간 초과하면 이미 설치된 플러그인을 다시 설치하고 「중계 설치함」으로 표시
- 파일: `crates/teamproxy-gui/src/backend.rs:5416`
- 무엇: `gemini_relay::status()`는 `agy plugin list`가 실패하거나 5초(`STATUS_AGY_TIMEOUT`)를 넘기면 `installed:false`를 돌려준다. 그러면 설치·활성 상태인 플러그인도 install 경로(stage·validate·install·enable)로 가고 결과 줄이 「중계 설치함」이 된다. 동작 자체는 안전(설치는 core 잠금 안, 같은 자리 재설치)하지만 결과 줄이 사실과 다르고, 사용자가 Antigravity에서 꺼 둔 플러그인도 켜진다(이건 사용자 결정 범위).
- 근거: relay.rs `status_with`의 `Err`/`!output.success` 분기가 `installed:false`로 반환. 시험 없음.
- 고치는 방향: `relay_status_fn` 결과의 `detail`이 조회 실패일 때는 install하지 말고 `RefreshFailed`/조회 실패 안내로 끝내거나, install 성공 뒤 「이미 설치돼 있었음」을 구분해 표시.

```hc-findings
낮음	crates/teamproxy-gui/src/backend.rs:5369	Antigravity에서 꺼 둔 MCP 항목을 다시 켜지 않고 「MCP 등록 실패」로 멈춤 — 지시문 2번 「꺼짐 → 다시 등록」과 엇갈림(지휘 판단)
낮음	crates/teamproxy-gui/src/backend.rs:5637	정상 계정 0개 스캔에서 설치된 중계의 모델 명령 갱신도 빠짐 — 예전 GUI·현재 CLI와 다르게 옛 바로가기 남음
낮음	crates/teamproxy-gui/src/backend.rs:5416	중계 상태 조회 실패·5초 초과 시 설치된 플러그인을 재설치하고 「중계 설치함」으로 잘못 표시
```
