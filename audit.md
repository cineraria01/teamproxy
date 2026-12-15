# 감사 atq2ygp-nd56uk — tp-gemini-multi @ 6b58bcb7c0e538560cc58d4e6a005b0f8387e6a8 (1차, 읽기 전용)

- 감사자: Claude Opus 5.5 (`claude-opus-5-5`). 영역별 읽기 전용 서브에이전트 3개(opus, effort high)를 썼다: ① core 계정·EGO·web ② 중계(relay) ③ CLI MCP·GUI. 높음·중간 지적은 감사자가 코드를 다시 읽어 확인했다.
- 범위: `git diff origin/main...6b58bcb`(21개 파일, +7266/−252). 원 지시문 `tp-gemini-multi-run.md`과 자체 점검 `tp-gemini-multi.precheck.md`을 읽었다.
- 판정: **높음 1 · 중간 6 · 낮음 22** — 착지 전에 높음·중간을 고쳐야 한다.

## 돌린 검증 (작업 트리를 바꾸지 않음, 별도 `CARGO_TARGET_DIR`)
- `cargo test -p teamproxy-core -p teamproxy-cli`: 모두 통과(core 375, cli 54·35·31·14, fake_agy_cli 2, 실패 0).
- `cargo test -p teamproxy-gui`: 178개 통과.
- `cargo clippy --workspace --all-targets -- -D warnings`: 통과.
- 하드 제약: platform 크레이트 밖에 새 `cfg(target_os|unix|windows)` 0개, JS·TS·PY·SH·CMD 파일 0개, 새 의존성 0개(`[[test]] harness=false` 추가뿐), 새 고정 sleep 0개.
- 고치기 전 코드에서 실패하는지: 새 시험은 새 API(`accounts`·`relay`·`ask_with_account`·`TurnSpec.mode`)를 쓰므로 origin/main에서는 컴파일되지 않는다. 실패 재현은 할 필요가 없다.
- 실제 `agy plugin list --json`(읽기 조회): `[]`, 0.18초.
- 알릴 일: 중계 서브에이전트가 도움말을 보려고 실제 `agy plugin uninstall --help`를 한 번 실행했다. agy가 `--help`를 이름으로 받아 "Uninstalled plugin --help"를 출력했으나, 실행 전후 `plugin list`가 모두 `[]`라 지워진 것은 없다. 덕분에 실제 agy가 없는 이름을 uninstall해도 성공으로 끝난다는 것이 확인됐다.

## 자체 점검 대조
- 적힌 시험 이름은 모두 있고 통과한다. 바깥 가정(EGO·agy 실기 조회) 기록도 있다.
- 빠진 것: 스캔이 다른 실행과 겹치는 장면(Busy)과 스캔 도중 등록부 편집 장면(아래 높음·중간 1)을 다루지 않았다.

## 지적

### 높음
**H1. 스캔이 실패한 프로필의 이메일 sha·모델을 지워, 전송 전 "로그인 계정 바뀜" 검사가 꺼진다**
- 위치: `crates/teamproxy-core/src/gemini_mcp/web.rs:744-826`(`make_failed`가 `email_sha256=""`·`masked_email=""`·`models=[]`로 만든다), `accounts.rs:522-534`(`merge_scan`이 기존 기록을 통째로 바꾸고 enabled·순서만 남긴다), `web.rs:387`(`expected_email_sha256.filter(|s| !s.is_empty())` — 빈 sha면 검사를 건너뛴다).
- 선택 경로(`web.rs:500-525`, `677-`)는 상태(status)와 상관없이 켜진 계정을 모두 후보로 삼는다. 그래서 sha가 빈 계정도 검사 없이 턴을 보낸다.
- 장면 ①: 로그아웃 상태에서 스캔한다 → sha가 지워진다 → 그 프로필에 다른 구글 계정으로 로그인한다 → 자동 선택이 다른 계정으로 턴을 보낸다. 지시문 A.3 "전송 직전 로그인 계정(sha) 재확인, 다르면 실패로 닫음"에 어긋난다.
- 장면 ②(순서 반대): MCP 작업이 EGO를 쥔 동안 사용자가 「EGO에서 계정 찾기」를 누른다. 프로필마다 `Busy`가 나고, `classify_scan_error`(`web.rs:247`)가 이를 Error로 기록한다(`Disabled`·`EgoUnavailable`만 스캔을 멈춘다, `web.rs:782-785`). 결과적으로 **모든 계정**의 sha·이메일·모델이 지워진 채 저장되고, 보호 장치가 조용히 모두 꺼진다.
- 고치는 방향:
  1. 실패한 프로필은 기존 기록의 `masked_email`·`email_sha256`·`models`·`mode`를 그대로 두고 상태만 바꾼다.
  2. `Busy`가 나면 스캔 전체를 멈추고 저장하지 않는다.
  3. 등록부 sha가 빈 계정은 보내지 않는다(「다시 찾기 필요」).
  4. 두 장면을 재현하는 시험을 더한다.

### 중간
**M1. 스캔이 시작할 때 읽은 등록부로 몇 분 뒤 덮어써, 그사이 바뀐 것을 잃는다** — `web.rs:728`(잠금 없이 읽음) → 프로필 탐색 → `web.rs:897-900`(`AccountsRegistry::write`, 잠금은 `accounts.rs:424` 쓰기 순간뿐).
- 스캔 도중 CLI `accounts disable`·`priority`나 MCP 작업의 `record_health_at`이 되돌아간다. 사용자가 끈 계정이 다시 켜져 그 계정으로 전송될 수 있다.
- GUI `begin_scan`(`state.rs:675`)은 진행 중인 계정 편집(`account_busy`)을 확인하지 않는다.
- 고치는 방향: 탐색 결과를 모은 뒤 잠금 아래에서 다시 읽고 `merge_scan` → `write_unlocked` 순서로 쓴다. 「스캔 도중 끈 계정이 유지된다」 시험을 더한다.

**M2. MCP 오류에 등록부 저장 경로 원문이 나간다 (A.6 위반)**
- `accounts.rs:335,370,384,393-409`: 모든 읽기·쓰기 오류에 `path.display()`가 들어간다.
- `web.rs:336-341`: `load_registry`가 이를 `NeedsUser(e.to_string())`로 바꾼다.
- `crates/teamproxy-cli/src/gemini_mcp.rs:56-58`: `failure()`가 그 글을 그대로 MCP `gemini_models`·`gemini_task_start` 오류로 보낸다.
- CLI accounts(`redact_accounts_path`)와 GUI(`scrub_gemini_error`)는 경로를 가리는데 MCP만 빠졌다. 이를 덮는 시험도 없다.
- 확인: 깨진 JSON이나 심볼릭 링크 등록부로 `gemini_models`를 부르면 절대 경로가 나온다(코드 경로로 확인함, 실행 재현은 하지 않음).
- 고치는 방향: core의 오류 글을 경로 없는 문구로 바꾼다(`RUN_LOCK_FAILED`처럼). serve와 깨진 등록부로 `assert_no_account_leaks` 시험을 더한다.

**M3. `~/.config`(설정 폴더)가 심볼릭 링크인 사용자는 등록부가 없어도 MCP 전체가 실패한다 (v2.0.29 회귀, A.5 위반)** — `accounts.rs:24`(`CHECKED_PARENTS = 2`), `accounts.rs:376-378`.
- `read()`는 파일이 없는지(NotFound) 보기 전에 `refuse_symlinks`부터 돌린다. 이 검사는 `teamproxy`와 그 위의 설정 폴더까지 본다.
- 실패하면 `load_registry()?`(`web.rs:456`, `634`)가 기존 단일 계정 방식으로 넘어가지 않고 오류로 끝난다. dotfile 관리 도구로 `~/.config`를 링크해 쓰는 사용자는 v2.0.29에서는 되던 MCP가 깨진다.
- 이 맥의 `~/.config`는 실제 폴더라 실기에서는 드러나지 않았다.
- 고치는 방향: 파일이 없으면 링크 검사 전에 `Ok(None)`을 돌려준다. 또는 파일과 `teamproxy` 폴더만 검사한다. 시험을 더한다.

**M4. `agy` 실행에 시간 제한이 없어, GUI 카드가 영구히 「읽는 중」에 멈출 수 있다** — `relay.rs:373-395`(`SystemAgyRunner::run`의 `cmd.output()`), `teamproxy-gui/src/backend.rs:5212`(상태 읽기마다 `gemini_relay::status()` → `agy plugin list`), `state.rs:602`(`begin_read`가 `reading`을 쥔 채 다음 읽기를 막는다).
- 이전에는 카드 읽기가 파일 읽기뿐이었다. 지금은 Agy 풀을 고를 때마다 외부 프로세스를 띄운다.
- agy가 멈추면 등록·계정 줄도 함께 갱신되지 않는다. CLI `relay status|install|uninstall`도 함께 멈춘다.
- 저장소에는 이미 `cli_tools.rs`의 `VERSION_PROBE_TIMEOUT` 같은 관례가 있다.
- 실측: 실제 agy는 0.18초로 빠르다. 멈추는 장면은 추정이다.
- 고치는 방향: 기한을 두고 기다리다 넘으면 그 pid만 종료한다. 또는 중계 상태 읽기를 등록·계정 읽기와 나눈다. 「멈춘 가짜 agy → 기한 안에 오류」 시험을 더한다.

**M5. 작업 결과에 `mode`·계정이 완료됐을 때만 있다 (A.4 「늘 적는다」 미충족)**
- `crates/teamproxy-cli/src/gemini_mcp/jobs.rs:236`: `if let Some(m) = j.mode`일 때만 들어간다.
- `backend.rs`의 `WebFailure`: 계정·방식 칸이 없다.
- 특히 보낸 뒤 실패(upstream·형식 오류·`action_required`)에서는 어느 계정·방식으로 턴을 이미 보냈는지 MCP에서 알 수 없다. 사용자는 어느 브라우저 프로필에서 확인할지 모른다. core도 실패 오류에 계정을 싣지 않는다(`web.rs:581-599`).
- 고치는 방향: 실패 경로에 `mode`·`AccountRef`를 싣는다. 모를 때는 `"mode": null`로라도 키를 늘 둔다. 보낸 뒤 실패에 계정이 남는지 시험한다.

**M6. 스캔 중 일시적인 fetch 오류가 에이전트 계정을 「일반 채팅(chat)」으로 등록한다**
- `ego_script.rs:214-235`: 페이지가 `/agent`에 머문 채 `page.fetch("/agent")`가 일반 오류(`kind: "error"`)로 실패하면 `/app`으로 이동해 `landedPath: "/app"`을 돌려준다.
- `web.rs:829-833`: `landed_path == CHAT_PATH`면 `Chat`으로 정하고, `merge_scan`이 기존 mode를 덮는다.
- 결과가 `mode: "chat"`으로 표시되니 몰래 바꾸는 것은 아니다. 하지만 다시 스캔할 때까지 그 계정의 턴은 일반 채팅으로 나간다. 지시문 A.4 「에이전트 계정에서 일반 채팅으로 대신하는 일은 없다」에 어긋난다.
- 고치는 방향: 이동한 뒤 페이지 URL이 실제로 `/app`일 때와 에이전트 깃발이 꺼진 때만 chat으로 본다. `/agent` fetch 실패는 `fetchFailed`로 돌려 실패로 기록하고, 기존 mode를 유지한다.

### 낮음
1. 전송 직전 sha 재확인은 페이지를 불러올 때 한 번뿐이다(`web.rs:537`). 모델·XSRF·턴은 따로 실행된다. 실행마다 profileId를 확인하므로 위험은 작다.
2. 자동 선택일 때 `AgentUnavailable`도 다음 계정으로 넘긴다(`web.rs:180-192`). 그래서 에이전트 계정이 막히면 chat 계정으로 넘어간다. 결과에 mode가 적히지만 호출자가 이를 막을 수단이 없다.
3. `close_space`(`ego.rs:353`)를 제품 코드에서 부르지 않는다. EGO 기본 프로필이 바뀌면 옛 「TeamProxy Gemini」 공간 때문에 계속 프로필 불일치로 실패한다(문구로 안내는 함). 사용자에게 넘겼다 되가져온 공간이 다른 프로필이면 돌려주지 않는다(`ego_script.rs:97-103`).
4. 막는(blocking) `acquire_config_lock`을 async 안에서 최대 10초 기다린다(`accounts.rs:424`, `web.rs:348`·`899`).
5. 계정 선택자가 프로필 id를 목록 번호보다 먼저 맞춘다(`accounts.rs:437-455`). 「Profile 1」과 「1」이 헷갈릴 수 있으니 도움말에 적는다.
6. 한 번 기록된 429·로그인 필요 상태는 뒤에 성공해도 「정상」으로 돌아가지 않는다(`web.rs:343-350`).
7. 중계 설치 도중 실패하면 정리하지 않는다(`relay.rs:548-589`). 검증 실패 때 스테이징 파일이 남고, enable이 실패해도 install은 남는다.
8. 설치한 뒤 실제 `agy plugin list --json` 항목 모양(`name`/`id`)과 `flash_lite` strict 통과를 실측하지 않았다(`relay.rs:459-520`). 모양이 다르면 「설치되지 않음」으로 잘못 보인다. 지휘 실기 확인 때 볼 것.
9. 훅 명령 경로에서 `"`와 제어 문자만 거부한다(`relay.rs:161-169`). sh의 큰따옴표 안 `$`·백틱·`\`, cmd의 `%`는 해석된다.
10. Windows에서 훅 문자열 `"<exe>" agy …`는 PowerShell이 실행하면 깨진다(추정, `relay.rs:172-175`·`312`). Antigravity가 Windows에서 쓰는 셸은 미검증이다.
11. `find_agy_bin`은 `TEAMAGY_AGY_BIN`이 없는 파일을 가리키면 PATH로 넘어간다(`relay.rs:400-406`). `cli_tools`의 「덮어쓰기는 다른 사본으로 넘어가지 않는다」 규칙과 다르다.
12. agy가 없으면 uninstall이 바로 끝나서 우리 스테이징 폴더를 남긴다(`relay.rs:698-704`).
13. 경로 노출(CLI·relay): `relay install|uninstall|on|off`의 오류와 `relay status`의 detail에 플러그인·agy 경로 원문이 나온다(`crates/teamproxy-cli/src/gemini_mcp.rs:429,454,498,515`, `relay.rs:123,150,156,180`). `redact_accounts_path`는 등록부 경로의 조상만 가리고 잠금 경로는 남긴다(`gemini_mcp.rs:166-179`).
14. 대화 키를 소문자로 바꿔 대소문자만 다른 키가 같은 파일이 된다. Windows 예약 이름(`con`·`nul`)이 통과하고, 대화별 상태 파일을 정리하지 않는다(`relay.rs:61-75`).
15. 오류 판정 문자열이 넓다: 출력에 "model"이 있으면 flash로 다시 시도하고, "not found"가 있으면 설치 안 됨으로 본다(`relay.rs:439-457`).
16. `gemini_status`가 깨진 등록부를 「등록부 없음」으로 보인다(`crates/teamproxy-cli/src/gemini_mcp.rs:76-82`). 그런데 실제 작업은 실패한다.
17. `account` 인자는 문자열만 받는데 설명은 「목록 번호」다(`rpc.rs:150`). 정수 `2`는 거절된다.
18. GUI에서 편집·스캔·중계 작업이 `seq`를 올리지 않는다. 그래서 먼저 시작한 상태 읽기가 늦게 오면 화면이 옛 값으로 돌아간다. 파일은 망가지지 않는다(`state.rs:611`).
19. 문서가 실제 동작과 어긋난다.
    - README에 "TeamProxy는 쿠키·세션·이메일 원문을 읽거나 저장하지 않습니다"라고 적혀 있다(`README.md:144`). 실제로는 이메일 원문을 읽어 가림·해시를 만든다.
    - README에 `relay on|off`가 없다. `commands.rs` 도움말이 `<계정>`·`<n>` 인자를 보이지 않는다.
20. 시험 빈틈: 등록부 없는 기존 방식 시험이 스크립트 입력 `spaceName == "TeamProxy Gemini"`·`profileId == null`을 단언하지 않는다(`web.rs:1185-1205`). 가짜 EGO는 JS를 실행하지 않아 새 스크립트 분기는 동작 시험이 없다. 해당 분기는 ownership·`finish`·`/app` 우회다.
21. `accounts scan` CLI 배선 시험이 없다(EGO가 없을 때 `ego_unavailable`·종료 1). 모든 프로필이 실패해도 종료 0인데, 이것이 의도인지 문서에 없다(`crates/teamproxy-cli/src/gemini_mcp.rs`).
22. 훅 명령은 설치할 때의 실행 파일 절대 경로에 묶인다. 앱을 지우거나 경로가 바뀌면 PreInvocation이 매 턴 실패한다(Antigravity 처리 미확인). README에 「지우기 전 `relay uninstall`」 안내가 없고, `relay status`가 훅 경로의 파일이 있는지 보이지 않는다(`relay.rs:312`).

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태
  - 확인함: 등록부가 없으면 기존 공간 이름 `TeamProxy Gemini`, `profileId: null`, `/agent`로 동작한다(`web.rs:460-466`).
  - 지적: 설정 폴더가 링크인 사용자는 회귀한다(M3). 옛 공간이 다른 기본 프로필에 묶여 있는 경우(낮음 3).
- ② 두 번째 실행
  - 확인함: 재스캔해도 순서·켜짐을 보존한다(`accounts::tests::resolve_set_enabled_set_priority_and_merge_scan`). 대화별 상태 파일은 원자적으로 덮는다.
  - 지적: 실제 agy로 재설치(install 두 번)는 실측하지 않았다(낮음 8). 스캔 실패가 sha를 지운다(H1).
- ③ 순서가 반대일 때
  - 지적: MCP 작업 중 스캔(H1 장면 ②), 스캔 중 편집(M1).
  - 확인함: 보낸 뒤 실패는 재전송 0이다(`post_send_failures_never_retry_or_fail_over`). 전역 EGO 잠금과 RunGate는 scan·listProfiles에도 걸린다(`ego.rs` `run()`).
- ④ 외부 서비스 가정
  - 확인함: EGO `profiles()`·`listTaskSpaces()`·`/agent`→`/app` 이동은 레인이 실기로 조회했다(자체 점검에 기록). `agy plugin list --json` → `[]`, 0.18초는 감사자가 실측했다.
  - 미검증: 설치한 뒤 list 항목 모양(낮음 8), Windows 훅 셸(낮음 10).

## 문제없음으로 확인한 것
- 보낸 뒤 재전송·다른 계정으로 넘기기 0: 넘기기 루프는 `prepare_turn_for_account`(전송 전)에만 있다.
- 스크립트 실행마다 `listTaskSpaces`로 profileId·ownership을 확인한다. 사용자 소유 공간은 쓰지도 닫지도 않는다.
- EGO 스크립트 경계: 입력은 base64 JSON 한 자리로만 들어가 주입 경로가 없다. `cdp`·`evaluate`·cookie·Storage 금지를 유지하고, 허용 경로는 `/agent`·`/app`과 그 RPC뿐이다.
- 등록부: 0600 원자 쓰기, 잠금을 쓴다. 깨진 JSON·중복·빈 id는 건드리지 않는다. 이메일 원문·쿠키·토큰은 저장하지 않는다. 공개 뷰에 sha가 없다.
- 도구 5개의 이름·스키마 호환, `account`는 선택 인자이고 검증된다. 한 번에 한 작업만 받고, 등록 게이트를 매 호출·매 EGO 실행 전에 확인한다.
- relay-hook: 꺼짐·하위 대화·`invocationNum≠0`·깨진 입력이면 `{}`이고 종료 0이며, stdout은 JSON 한 줄이다. 대화 키를 정화하고(`..`·`/` → 해시) 상태 파일은 0600이다. uninstall은 우리 플러그인 한 이름과 고정 스테이징 경로만 지운다.
- GUI: EGO는 버튼으로만 실행한다. 2초 주기 갱신에는 Gemini 읽기가 없고, 중복 클릭을 막는다.
- 시험 격리: PATH·HOME·EGO·agy·등록부를 모두 임시로 둔다. 가짜 agy는 Rust 시험 바이너리다.

```hc-findings
높음	crates/teamproxy-core/src/gemini_mcp/web.rs:744	스캔 실패가 이메일 sha·모델을 지워 전송 전 로그인 바뀜 검사가 꺼짐(Busy 스캔이면 전 계정)
중간	crates/teamproxy-core/src/gemini_mcp/web.rs:728	스캔이 시작 때 읽은 등록부로 덮어써 그사이 켜기·끄기·순서 변경을 잃음
중간	crates/teamproxy-cli/src/gemini_mcp.rs:56	MCP 오류에 등록부 저장 경로 원문 노출(A.6)
중간	crates/teamproxy-core/src/gemini_mcp/accounts.rs:377	설정 폴더가 링크면 등록부 없이도 MCP 전체 실패(v2.0.29 회귀)
중간	crates/teamproxy-core/src/gemini_mcp/relay.rs:383	agy 실행에 시간 제한이 없어 GUI 카드·CLI가 멈출 수 있음
중간	crates/teamproxy-cli/src/gemini_mcp/jobs.rs:236	실패한 작업 결과에 mode·계정이 없음(보낸 뒤 실패 계정 불명)
중간	crates/teamproxy-core/src/gemini_mcp/ego_script.rs:219	스캔 중 일시 fetch 오류가 에이전트 계정을 chat으로 등록
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:537	sha 재확인이 페이지를 불러올 때 한 번뿐
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:180	자동 선택이 AgentUnavailable에서 chat 계정으로 넘어감(막을 수단 없음)
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:353	close_space 미사용 — 기본 프로필이 바뀌면 옛 공간 불일치가 계속됨
낮음	crates/teamproxy-core/src/gemini_mcp/accounts.rs:424	async 안에서 막는 설정 잠금을 최대 10초 기다림
낮음	crates/teamproxy-core/src/gemini_mcp/accounts.rs:437	계정 선택자가 프로필 id와 목록 번호를 헷갈릴 수 있음
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:343	기록된 429·로그인 필요 상태가 성공 뒤에도 정상으로 안 돌아옴
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:548	중계 설치 도중 실패 시 정리 없음
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:459	설치 뒤 실제 agy plugin list 항목 모양 미실측
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:161	훅 경로의 셸 특수 문자($·백틱·%) 미거부
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:172	Windows 훅 셸(PowerShell) 미검증
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:400	TEAMAGY_AGY_BIN이 없는 파일이면 PATH로 넘어감
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:698	agy가 없으면 uninstall이 스테이징 폴더를 남김
낮음	crates/teamproxy-cli/src/gemini_mcp.rs:429	CLI relay 오류·detail에 경로 원문 노출
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:61	대화 키 소문자 충돌·Windows 예약 이름·상태 파일 정리 없음
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:439	agy 오류 판정 문자열이 넓음(model·not found)
낮음	crates/teamproxy-cli/src/gemini_mcp.rs:76	gemini_status가 깨진 등록부를 등록부 없음으로 표시
낮음	crates/teamproxy-cli/src/gemini_mcp/rpc.rs:150	account 인자가 정수 목록 번호를 거절
낮음	crates/teamproxy-gui/src/state.rs:611	GUI에서 늦게 온 상태 읽기가 화면을 옛 값으로 되돌림
낮음	README.md:144	README의 이메일 원문 문구·relay on/off·도움말 인자 어긋남
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1185	기존 방식 시험이 공간 이름·profileId null 미단언, 스크립트 분기 동작 시험 없음
낮음	crates/teamproxy-cli/src/gemini_mcp.rs:297	accounts scan CLI 배선 시험 없음·전부 실패해도 종료 0
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:312	훅이 설치 때 실행 파일 경로에 묶임(지우면 매 턴 실패, 안내 없음)
```
