# 감사 atq2zws-xmqb3m — tp-gemini-multi @ 783da6f07b019e9d486d7819f4f038f031514b25 (2차, 읽기 전용)

- 감사자: Claude Opus 5.5 (`claude-opus-5-5`, effort high). 서브에이전트 없이 직접 읽었다.
- 범위: 앞 차수 이후 고침 `git diff 6b58bcb7..783da6f0`(15개 파일, +1679/−195)을 모두 읽었다. 바뀐 함수를 부르는 곳(`scan_accounts`·`merge_scan_at`·`ask_with_account_detailed`·`WebFailure::with_context`·`Jobs::finish`·`SystemAgyRunner`·`find_agy_bin`·GUI `begin_scan`·`invalidate_pending_read`·`apply_status`·`card_model`)도 함께 읽었다. 앞 보고서, 원 지시문, 자체 점검도 읽었다.
- 판정: **높음 0 · 중간 0 · 낮음 3**. 앞 차수의 높음 1·중간 6과 지휘 J1은 모두 고쳐졌다. 착지해도 된다.

## 돌린 검증 (작업 트리를 바꾸지 않음, 버리는 사본 + 별도 `CARGO_TARGET_DIR`)
- `cargo test -p teamproxy-core -p teamproxy-cli -p teamproxy-gui`: 모두 통과했다.
  - core 388개, cli 54·35·33·14·3개, gui 180개, 실패 0.
- `cargo test -p teamproxy-testkit`(`timing_lint` 포함): 통과했다.
- 하드 제약
  - JS·TS·PY·SH·CMD 파일: 0개.
  - `Cargo.toml` 변경: 없다(새 의존성 0).
  - 새 `cfg(target_os|unix|windows)`: 0개.
  - 새로 넣은 `#[cfg(test)]` 시험 주입(`busy_on_profile`)은 OS 분기가 아니라서 제약에 걸리지 않는다.
- 고치기 전 코드에서 새 시험이 실패하는지 확인했다.
  - 방법: 사본에서 H1 보존 분기(`accounts.rs:533`)만 끈 채로 시험을 돌렸다.
  - 결과: `merge_scan_preserves_identity_mode_and_models_on_failed_profiles`, `merge_scan_at_preserves_concurrent_edits_under_lock`, `scan_failure_preserves_sha_and_still_catches_account_change_and_blocks_empty_sha`가 **FAILED**였다. 원복한 뒤에는 통과한다.
  - origin/main에서는 새 API가 없어 시험이 컴파일되지 않으므로 앞 차수 커밋을 기준으로 삼았다.
- 남은 프로세스: 없다(`pgrep` 확인).

## 앞 차수 지적 대조
| 지적 | 결과 | 근거 |
|---|---|---|
| H1 스캔 실패가 sha·모델을 지움 / Busy가 전 계정 덮음 / 빈 sha 전송 | 고쳐짐 | 아래 H1 확인 내용 참조 |
| M1 스캔이 시작 때 읽은 등록부로 덮어씀 | 고쳐짐 | 아래 M1 확인 내용 참조 |
| M2 MCP 오류에 등록부 경로 노출 | 고쳐짐 | 아래 M2 확인 내용 참조 |
| M3 `~/.config` 링크면 MCP 전체 실패 | 고쳐짐 | 아래 M3 확인 내용 참조 |
| M4 agy 시간 제한 없음 | 고쳐짐 | 아래 M4 확인 내용 참조 |
| M5 실패 결과에 mode·계정 없음 | 고쳐짐 | 아래 M5 확인 내용 참조 |
| M6 일시 fetch 오류로 agent가 chat으로 등록됨 | 고쳐짐 | 아래 M6 확인 내용 참조 |
| J1 첫 스캔 순서 | 고쳐짐 | 아래 J1 확인 내용 참조 |

**H1**
- `merge_scan`은 Ready가 아닌 프로필의 기존 이메일 가림·sha·모델과 미검증 mode를 보존한다.
- `is_scan_abort_error`는 `Busy`가 나면 저장 없이 스캔을 멈춘다.
- `visit_mode`·`list_models_for`·`prepare_turn_for_account`는 빈 sha 계정을 EGO 실행 전에 거부한다.
- 이 거부는 `NeedsUser`라 자동 선택에서는 다음 계정으로 넘어간다(`is_pre_send_failover_error`).

**M1**
- `merge_scan_at`이 잠금 아래에서 다시 읽고, 병합하고, `write_unlocked`로 쓴다.
- GUI `begin_scan`은 `account_busy`일 때 거부한다.
- 가짜 EGO가 스캔 도중 실제로 등록부를 바꾸는 시험이 있다(`scan_preserves_edits_made_while_scan_is_in_flight`).

**M2**
- accounts·relay의 모든 오류 문구에서 `display()`를 없앴다. 남은 `display()`는 시험 코드와 v2.0.29부터 있던 install 상태 출력뿐이다.
- `serve_errors_with_broken_or_symlinked_accounts_registry_never_leak_path`가 통과한다.

**M3**
- `read`는 링크 검사보다 먼저 NotFound를 보고 `Ok(None)`을 돌려준다.
- 링크 검사는 파일과 바로 위 `teamproxy` 폴더까지만 한다(`CHECKED_PARENTS = 1`).
- 링크된 설정 폴더 시험이 있다.

**M4**
- `SystemAgyRunner`가 spawn하고, 출력 상한을 둔 스레드 두 개가 출력을 읽는다.
- 기한을 넘기면 그 자식만 `kill`하고 `wait`한다.
- 기한: 상태 조회는 5초, 설치·해제는 15초다.
- `TEAMAGY_AGY_BIN`이 설정돼 있으면 PATH로 넘어가지 않는다(L11도 해결됨).

**M5**
- `TurnError`가 mode·계정을 싣는다.
- 작업 결과는 `mode`·`account` 키를 늘 둔다(모를 때는 null).
- 보낸 뒤 실패와 `needs_approval`을 다루는 시험이 있다.

**M6**
- 스크립트가 `/agent` fetch에서 예외가 나면 `/app`으로 우회하지 않고 `fetchFailed`를 돌려준다.
- 금지 목록 단언 `ORIGIN + "/app"`을 더했다.
- `classify_scan_error`의 로그인 판정을 「로그인이 필요」로 좁혔다.

**J1**
- 새로 발견한 계정은 (agent 먼저, 기본 프로필 먼저, `profiles()` 순서)로 놓는다.
- 기존 계정의 순서·켜짐은 그대로 둔다. 시험이 있다.

앞 차수 낮음 가운데 L11·L13·L18·L19는 고쳐졌다. L22는 README 안내만 더해 일부 고쳐졌다. 나머지 낮음(L1~10·12·14~17·20·21)은 그대로이고 장부에 이미 있으므로 아래 목록에 다시 적지 않는다.

## 자체 점검 대조
- 적힌 고친 자리와 시험 이름은 모두 있고 통과한다. 호출자 재확인도 맞다.
- 빠진 것이 하나 있다. `stale_status_read_never_overwrites_newer_scan_edit_or_relay_result`는 계정·중계 값이 옛 값으로 덮이지 않는지만 본다. 버려진 읽기 때문에 **등록 상태가 영영 안 채워지는 장면**은 보지 않는다(아래 낮음 1).

## 지적 (모두 낮음)

**낮음 1. GUI: 첫 상태 읽기 도중 스캔·계정 편집·중계 작업을 누르면 등록·중계 줄이 비고 「등록」·「중계 설치」 버튼이 꺼진 채 남는다** — `crates/teamproxy-gui/src/state.rs:679`(`invalidate_pending_read`), `2361`·`2406`·`2429`(완료 처리에 다시 읽기가 없음)
- 무엇이 틀렸나
  - L18을 고치면서 진행 중인 읽기 결과를 **통째로** 버리게 됐다(`seq` 증가). 그런데 스캔·편집·중계가 끝난 뒤 새로 읽지 않는다.
  - Antigravity 화면에 들어가자마자(읽기에 이제 `agy plugin list`가 최대 5초 걸린다) 「EGO에서 계정 찾기」를 누르면 그렇게 된다. `registration`·`relay`가 `None`으로 남는다.
  - 그 결과 `register_enabled`·`relay_install_enabled`가 false다. 사용자가 「등록 새로고침」을 누르거나 화면을 다시 고를 때까지 그대로다.
  - 6b58bcb에서는 이 읽기가 등록·중계를 채웠으므로 이번 고침이 새로 연 회귀다. 데이터 손상은 없고 새로고침 버튼으로 풀린다.
- 근거: 버리는 사본에 탐침 시험을 넣어 돌렸다(원복함). 순서는 SelectPool(Agy) → GeminiAccountsScan → ScanFinished → 첫 읽기 결과 도착이었다. 출력: `AUDIT registration=None relay=None reading=false register_enabled=false relay_install_enabled=false`
- 고치는 방향: 다음 둘 중 하나로 고친다. 「등록 상태가 채워진다」를 단언하는 시험을 더한다.
  - `apply_scan`·`apply_account_edit`·`apply_relay_action`가 읽기를 버렸다면 끝난 뒤 `gemini_mcp_read_task()`를 한 번 다시 띄운다.
  - 또는 읽기를 통째로 버리지 않고 `apply_status`에서 계정·중계 칸만 건너뛴다. 이미 `account_busy`·`Scanning`·`relay_action`으로 건너뛰는 구조가 있다.

**낮음 2. 첫 스캔에서 실패한 새 프로필이 mode `agent`로 기록되고, J1 정렬에서 chat 계정보다 앞에 놓인다** — `crates/teamproxy-core/src/gemini_mcp/web.rs:885`·`904`(`make_failed(AccountMode::Agent, …)`), `accounts.rs` `merge_scan` 정렬
- 무엇이 틀렸나
  - 로그아웃이나 일시 오류로 확인하지 못한 새 프로필은 방식을 모른다. 그런데도 목록·`gemini_status`에 `mode: agent`로 보이고, 순서도 정상 chat 계정보다 앞선다.
  - 전송은 빈 sha 차단(H1 고침)으로 막히고 자동 선택은 다음 계정으로 넘어간다. 다시 스캔하면 실제 mode로 바뀐다. 그래서 실제 피해는 표시와 순서뿐이다.
  - 다만 다시 스캔해도 순서는 보존되므로, 그 프로필이 chat으로 판명돼도 다른 chat 계정보다 앞에 남는다.
- 고치는 방향: 확인하지 못한 새 계정은 정렬 끝으로 보낸다(정렬 키에 `email_sha256.is_empty()`를 둔다). 표시는 「방식 미확인」으로 한다.

**낮음 3. agy 기한 초과 때 손자 프로세스가 출력 파이프를 쥐고 있으면 `kill_and_reap`의 스레드 join이 기다려 기한이 보장되지 않는다** — `crates/teamproxy-core/src/gemini_mcp/relay.rs:414`
- 무엇이 틀렸나
  - `child.kill()`은 직계 자식만 끝낸다. 그 뒤 stdout·stderr 읽기 스레드를 `join`하는데, 손자가 파이프를 닫을 때까지 돌아오지 않는다.
  - Windows에서 agy가 `.cmd` 심(cmd.exe → 실제 실행 파일)이거나 래퍼가 하위 프로세스를 띄우면 M4의 멈춤이 다시 날 수 있다.
- 근거
  - 이 맥의 실제 agy(`~/.local/bin/agy`)는 Mach-O 단일 실행 파일이라 해당하지 않는다(`file -L` 확인).
  - 시험 대역도 단일 Rust 바이너리다. Windows 장면은 추정이다.
- 고치는 방향: 기한 초과 때는 읽기 스레드를 join하지 않고 놓아 둔다(detach). 또는 자식의 끝남만 기다리고, 출력은 기한 안에 모인 만큼만 쓴다.

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태
  - 확인함: 등록부가 없으면 기존 방식 그대로다(M3 시험·`missing_registry_keeps_legacy_mode…`).
  - 확인함: 앞 판으로 만든 등록부에 sha가 빈 계정이 있으면 보내지 않고 「이메일 미확인」으로 다음 계정으로 넘어간다. 이때 상태 기록은 하지 않는다(`pre_send_health`가 None).
  - 이 판(6b58bcb)은 착지한 적이 없어 실사용 등록부는 없다.
- ② 두 번째 실행
  - 확인함: 다시 스캔하면 실패한 프로필의 sha·모델이 보존되고, 성공하면 새 값으로 바뀐다(`merge_scan_preserves…`). 켜짐·순서도 유지된다(J1 시험).
- ③ 순서가 반대일 때
  - 확인함: MCP 작업 도중 스캔하면 Busy로 멈추고 저장하지 않는다(`scan_aborts_without_saving_when_ego_is_busy`, 실제 run lock을 쥔 시험).
  - 확인함: 스캔 도중 편집해도 잠금 아래 다시 읽어 보존한다(가짜 EGO가 스캔 중 실제 파일을 바꾸는 시험).
  - 지적: GUI에서 첫 읽기와 스캔·편집·중계의 순서가 반대이면 등록 줄이 빈다(낮음 1).
- ④ 외부 서비스 가정
  - 확인함: 실제 agy는 Mach-O 단일 실행 파일이라 기한 초과 때 직계 자식만 끝내도 충분하다(macOS). Windows `.cmd` 심은 미검증이다(낮음 3).
  - 확인함: EGO `/agent`→`/app` 리다이렉트 판정은 이제 실제 페이지 URL(`isAppPath(pathOf(cur))`)로만 한다. 레인이 실기 스캔으로 Profile 1 agent, Profile 4·5 chat을 확인했다고 자체 점검에 적었다. 감사자는 EGO를 실행하지 않았다.

```hc-findings
낮음	crates/teamproxy-gui/src/state.rs:679	첫 상태 읽기 중 스캔·편집·중계를 누르면 등록·중계 줄이 비고 버튼이 꺼진 채 남음(다시 읽기 없음)
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:885	첫 스캔에 실패한 새 프로필이 mode agent로 기록되고 chat 계정보다 앞에 놓임
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:414	agy 기한 초과 때 손자가 파이프를 쥐면 읽기 스레드 join이 기다려 기한이 보장되지 않음
```
