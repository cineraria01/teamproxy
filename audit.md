# 감사 atpsppq-7tkdem — teamproxy-audit-cli-platform-gui @ 35289572554a34a108e30bf00094d88d9ba3b097 (2차)

- 범위: 앞 차수 본 커밋 `a1fb588` → `3528957` 고침 diff(11개 파일, +1629/−441)를 먼저 봤다. 그다음 `origin/main...3528957` 전체에서 고침이 건드린 호출자를 봤다.
- 원 지시문 항목 1~15와 앞 보고서 `audit-atpsogl-xd6eek.md`(높음 1·중간 6·낮음 31)를 대조했다.
- 읽기 전용 감사다. 작업 트리·브랜치는 바꾸지 않았다. 실행은 버리는 사본과 `mktemp -d` 폴더에서만 했다.
- **판정: 높음 0 · 중간 1 · 낮음 4.** 앞 차수 높음 1건과 중간 6건은 모두 고쳐졌다. 새 중간 1건은 M2를 고친 `restart` 경로에서 나왔다. Cursor 풀에 옛 라벨 두 개(teambuild·teamcursor)가 있으면 두 서비스를 함께 띄워 크래시 루프를 다시 만든다.

## 돌린 검증 (숫자)
- 사본 HEAD에서 `cargo test -p teamproxy-platform -p teamproxy-cli -p teamproxy-gui -p teamproxy-core -p xtask`를 돌렸다. 모두 통과, 실패 0.
  - cli 단위 25, cli 통합 15
  - core 135, core_contracts 14
  - gui 43, platform 40, xtask 10
- `cargo clippy -p teamproxy-platform --target aarch64-apple-darwin -- -D warnings`: 경고 0. 리눅스 시험은 macos.rs를 컴파일하지 않아서 따로 돌렸다.
- **새 시험이 옛 코드에서 실패하는지** 확인했다(`git archive a1fb588` 사본에 새 시험만 넣음).
  - `alias_with_its_own_pool_prefix_resolves_to_that_pool_and_command`: 실패(H1 재현).
  - `codex_import_never_revokes_the_replaced_refresh_token`: 실패. 대역이 `POST /oauth/revoke token=old-rt`를 받았다(M1 재현).
  - 두 시험 모두 진짜 버그를 잡는다.
- 하드 제약
  - 스크립트 파일 0줄
  - platform 밖 OS cfg 0줄
  - 이번 차수에서 Cargo.toml·Cargo.lock 변경 0줄
- 저장소 전체 검증(herdr-verify.sh)은 규칙대로 돌리지 않았다. 띄운 프로세스는 cargo뿐이고, 모두 끝났다.

## 자체 점검(precheck) 대조
- 지적마다 적은 「고친 자리·그 시험」은 사실이다. 시험 이름이 모두 있고, 모두 통과한다.
- 사실과 다른 것: 「GUI: stop·restart를 CLI와 같게 바꿨다」. stop은 같다. restart 규칙은 둘이 다르다(아래 L2).
- 빠진 것
  - 옛 라벨이 두 개인 Cursor 풀에서 restart를 보지 않았다(아래 M1).
  - install 되돌림 뒤에 자기 plist가 남는 경우를 보지 않았다(L1).
  - macOS 실측을 하지 않았다는 사실은 스스로 밝혔다(L3).

## 앞 차수 지적 처리 결과
| 앞 지적 | 결과 | 근거 |
|---|---|---|
| H1 별칭 argv0 + 풀 접두어 | **고침** | `resolve_multicall`이 별칭과 같은 풀의 접두어만 벗긴다(`commands.rs:139-162`). 데몬·서비스 program은 `canonical_current_exe()`를 쓴다. 왕복 시험이 별칭 7개 × 풀 6개 × (데몬, 서비스)를 덮는다. 하위 명령 이름과 겹치는 접두어는 없다(dispatch 표로 확인). 옛 판 서비스 정의(`teamclaude anthropic server`)도 다시 해석된다. |
| M1 import가 Codex refresh 토큰 폐기 | **고침** | 폐기는 `login`·`reauth`만 한다(`revoke_replaced_login_token`). GUI import에도 폐기가 없다. GUI 브라우저 로그인만 폐기하는데, 이는 옛 동작과 같다. |
| M2 stop·restart가 레거시를 영구 은퇴 | **고침**(새 결함 M1이 생김) | stop은 bootout만 한다. plist 이동은 install에서만 한다(`git grep retire_legacy_services` → CLI install, GUI install 두 곳). |
| M3 GUI Agy import 회귀·규칙 불일치 | **고침** | core `providers/enrich.rs` 공용 함수를 CLI와 GUI가 함께 쓴다. 클라이언트는 만료 5분 안일 때만 찾는다. 만료 단위(ms)는 Cursor(`jwt_exp_ms`), Grok(`token_expiry_ms`), Agy(RFC3339 → ms)에서 모두 ms인 것을 확인했다. |
| M4 중계 모드 생존 판단 | **고침** | `probe_local_server` = 검증된 `.server.json` 또는 TCP 포트. 시험이 502를 내는 중계를 「실행 중」으로 본다. |
| M5 GUI 치명 항목 시험 | **고침** | BYOK enabled 세 상태, 로그인 스트림 abort와 임시 폴더 정리, 레거시 stop·restart·install 판단, SIGHUP 조건, 상태 파일 없는 포트를 시험한다. |
| M6 macOS 계획 시험 | **고침**(실측은 남음, L3) | `LaunchctlStep` 계획 함수를 순수 시험한다. macos.rs는 실행만 한다. |
| 낮음 5·6·7·10·11·16·21·24·26·29 | 고침 | 10(되돌림)은 일부만 고쳤다(L1). |
| 그 밖의 낮음 22건 | 미해결 | 레인이 「남은 것」에 밝혔다. L4로 묶는다. |

---

## 중간

### M1. `restart`가 같은 풀의 옛 plist를 모두 enable·bootstrap한다 → Cursor 풀(teambuild + teamcursor)이 한 포트에서 KeepAlive 두 개로 크래시 루프
- 자리
  - `crates/teamproxy-platform/src/lib.rs:521` `plan_restart_legacy`
  - 판단 쪽: `crates/teamproxy-cli/src/commands.rs:875` `legacy_owns_server`(plist만 있어도 주인으로 본다)
  - 이 동작을 정답으로 박은 시험: `lib.rs:1370-1386`
- 무엇이 틀렸나
  - `plan_restart_legacy`는 로드된 잡은 `kickstart -k`로 다시 띄운다. 여기까지는 맞다. 그런데 **로드되지 않은 plist는 모두** `enable` → `bootstrap` → `kickstart`한다.
  - Cursor 풀의 옛 라벨은 `com.hyeongsu.teambuild`와 `com.hyeongsu.teamcursor` 두 개다(`legacy_service_labels`, `lib.rs:90`). 이름을 바꾸며 teamcursor plist를 남겨 두고 내려 둔 기계가 있다고 하자.
    - `teambuild restart`: 로드된 teambuild를 kickstart한다. 내려 있던 teamcursor도 enable·bootstrap해 함께 띄운다.
    - `teambuild stop` 뒤 `restart`: 둘 다 bootstrap한다.
    - 그러면 두 잡이 포트 3460을 두고 다툰다. 진 쪽이 KeepAlive로 10초마다 EADDRINUSE를 내며 다시 뜬다. 이는 지시문 2가 「절대 재발하지 않게」라고 한 바로 그 장면이다.
  - `launchctl enable`은 로그인을 넘어 유지된다. 그래서 다음 로그인부터도 두 잡이 함께 떠 같은 루프가 이어진다.
  - 다른 풀도 영향이 있다. 사용자가 일부러 `launchctl disable`·unload해 둔 옛 plist를 `restart` 한 번이 다시 켠다.
  - GUI도 같은 플랫폼 함수를 부른다(`backend.rs:2341`).
- 근거
  - 시험 `plan_restart_legacy_kickstarts_loaded_and_bootstraps_stopped_ones`가 teambuild(로드)와 teamcursor(미로드)를 넣고 `Kickstart teambuild -k` + `Enable/Bootstrap/Kickstart teamcursor`를 기대값으로 단언한다. 두 잡을 함께 띄우는 것이 시험이 정한 동작이다.
  - 운영 장면 ①: 이 fleet은 teamcursor를 teambuild로 바꾼 이력이 있다(CLAUDE.md 「`teambuild` (`teamcursor`)」, `teamcursor.json` legacy fallback). 남은 plist가 있을 수 있다.
- 고치는 방향
  - 풀마다 서버는 하나다.
    - 로드된 옛 잡이 있으면 그 잡만 `kickstart -k`한다.
    - 로드된 잡이 없을 때만 **하나**를 bootstrap한다. 고르는 순서는 stop이 내린 잡, 그다음 라벨 순서(teambuild)다.
  - 로드된 적 없는 plist에는 `enable`하지 않는다.
  - CLI `legacy_owns_server`도 같은 「하나」 규칙을 따른다.
  - 시험: 라벨 두 개(로드+미로드, 둘 다 미로드), disable돼 있던 plist.

## 낮음

### L1. install 되돌림이 자기 plist를 남긴다 → 옛 서비스가 돌아온 뒤 다음 로그인에 두 잡이 함께 뜬다
- 자리: `crates/teamproxy-platform/src/macos.rs:259-279`
- 무엇이 틀렸나
  - `WritePlist`(자기 `com.teamproxy.*`)와 `Enable`이 끝난 뒤 `Bootstrap`이 실패할 수 있다(macOS의 흔한 `Bootstrap failed: 5`). 그러면 undo가 옛 plist를 되돌리고 bootstrap한다. 그런데 새 plist는 `~/Library/LaunchAgents`에 enable된 채 남는다.
    - 다음 로그인 때 launchd가 둘 다 올리고, 한쪽이 EADDRINUSE로 루프를 돈다.
    - 앞 차수 코드(되돌림 없음)에서는 이 실패 경로가 새 서비스 하나만 남겨 충돌이 없었다. 되돌림이 실패 경로를 오히려 나쁘게 만든다.
  - 은퇴 단계 자체가 중간에 실패해도 undo를 하지 않는다. 예: 두 번째 옛 잡의 `MovePlist`가 실패하거나, bootout 뒤 `WaitExit`가 시한을 넘는 경우다(`run_steps(&retire.steps)?`, `macos.rs:259`).
- 고치는 방향
  - undo 앞에 자기 잡 bootout과 자기 plist 삭제를 둔다.
  - 은퇴 단계가 실패하면 그때까지 실행한 단계만큼 undo한다.
  - 계획 시험에 이 둘을 넣는다.

### L2. restart 규칙이 CLI와 GUI에서 서로 다르다 (precheck의 「CLI와 같게」는 사실과 다름)
- 자리: `crates/teamproxy-cli/src/commands.rs:902` `plan_restart`, `crates/teamproxy-gui/src/backend.rs:2287` `plan_restart`
- 무엇이 다른가
  - 정의 파일만 있는(로드되지 않은) 옛 서비스
    - CLI: `Legacy`(bootstrap)
    - GUI: `StopStart`(데몬)
    - 그래서 같은 「stop → restart」인데 CLI는 옛 서비스를, GUI는 비영속 데몬을 띄운다.
  - `.server.json`에 옛 서비스가 아닌 다른 pid가 검증돼 있는 경우(옛 서비스는 EADDRINUSE로 쉬고 있음)
    - GUI: pid를 비교해 `StopStart`
    - CLI: 늘 `Legacy`로 kickstart만 한다. 포트를 쥔 데몬이 그대로 남아, 재시작 「성공」인데 실제로는 바뀐 게 없다.
- 무엇이 문제인가: 같은 판단(중지·재시작·소유)이 두 크레이트에 따로 있다. 이번이 이 규칙을 두 번째 고친 차수다(1차 M2 → 2차 재작성). 레인도 「공용 크레이트로 모으기」를 후속으로 제안했다.
- 고치는 방향: 「일하는 원칙」 4에 따라 덧대지 않는다. 계획 함수를 공용 자리(예: teamproxy-core나 platform의 순수 모듈) 하나로 모으는 구조 정리를 지휘가 판단한다.

### L3. macOS launchctl 실측을 하지 않았다
- 자리: `crates/teamproxy-platform/src/macos.rs` `run_step`
- 무엇이 빠졌나: 계획 순서는 순수 시험으로 덮인다. 실제 `launchctl` 동작은 이 리눅스 기계에서 돌릴 수 없어 가정으로 남았다(운영 장면 ④). 가정한 동작은 셋이다.
  - `kickstart -k`가 로드된 잡을 다시 띄운다.
  - 모르는 잡을 `bootout`하면 성공으로 본다.
  - `enable` 뒤 `bootstrap`이 disable된 plist를 올린다.
- 앞 차수 M6은 「맥 워커에서 한 번 실측」을 요구했다. 레인은 「hc 원격 등록이 없어 닿지 않았다」고 밝혔다.
- 고치는 방향: 착지 전이나 직후에 맥 워커(mini-m6-*)에서 계획 3종(start·stop/restart legacy·install+undo)을 임시 라벨로 한 번 돌려 본다.

### L4. 앞 차수 낮음 중 22건이 그대로 남았다
- 해당 번호: 1·2·3·4·8·9·12·13·14·15·17·18·19·20·22·23·25·27·28·30·31(앞 보고서 `audit-atpsogl-xd6eek.md` 「낮음」). 25는 일부만 남았다.
- 레인 판단은 「기존 결함이거나 서버 API·후속 구조 정리 몫」이고, 착지를 막지 않는다.
- 다만 17(`"team"` 부분 문자열 신원 조건)과 18(낡은 `.server.json` pid 재사용 시 stop 영구 실패)은 L2의 구조 정리 때 함께 다루기를 권한다.

---

## 운영 상태 점검 (①~④)
- ① 이미 쌓인 상태
  - 확인함: 옛 판이 별칭으로 등록한 서비스 정의(`<exe=teamclaude> anthropic server …`)는 새 바이너리에서 같은 풀·`server`로 해석된다(`daemon_and_service_children_round_trip_through_any_argv0`, 옛 코드에서 실패 확인).
  - 확인함: `com.hyeongsu.team*` 서비스가 있는 맥에서 stop은 bootout만 한다. plist가 남으므로 로그인 때 돌아온다(`plan_stop_legacy_only_boots_out_and_never_moves_plists`).
  - **지적 M1**: 남은 teamcursor plist는 restart 때 teambuild와 함께 뜬다.
- ② 두 번째 실행
  - 확인함: stop을 두 번 하면 두 번째는 로드된 잡이 없어 아무것도 하지 않는다. uninstall을 두 번 해도 3-OS 모두 멱등이다(`service_uninstall`을 읽어 확인). 미설치면 `action:"removed"`, ok:true다.
  - install을 두 번 하면 옛 잡이 이미 은퇴해 계획이 비고, 백업 이름도 겹치지 않는다(앞 차수 확인).
- ③ 순서 반대
  - **지적 L2**: stop 뒤 restart에서 CLI는 옛 서비스로, GUI는 데몬으로 돌아온다.
  - 확인함: 늦게 온 옛 스냅샷과 닫힌 모달 결과는 무시된다(앞 차수 시험이 그대로 통과).
  - 확인함: GUI `server_start`가 포트는 열려 있고 상태 파일은 없는 경우를 「이미 실행」(풀 응답)과 「다른 프로세스」(오류)로 나눈다. 중계 서버를 두 번 띄우지 않는다.
- ④ 외부 동작 가정
  - **지적 L3**: launchctl의 실제 동작을 실측하지 않았다.
  - 확인함: Codex 폐기 엔드포인트는 루프백 대역으로만 시험한다. 외부 요청 0건이다. enrich 시험은 네트워크 호출 전에 끝나는 경로(Cursor 만료, 아무것도 안 하는 풀)만 돈다.

## 확인했고 문제없던 주요 항목
- `pool_prefix`가 받는 이름(claude·anthropic·codex·agy·grok·cursor·build·gateway·gw·별칭 7개)은 dispatch 명령 이름과 하나도 겹치지 않는다.
- `canonical_current_exe` 적용 자리는 데몬(`commands.rs:721`)과 install(`:4089`, 링크 대상과 서비스 program)이다. 남은 `current_exe()`(GUI 찾기 `:4358`, GUI 자기 경로)는 이번 일과 상관없다. 리눅스는 원래 `/proc/self/exe`라 동작이 같다.
- `codex_refresh_to_revoke`: 다른 풀, 빈 값, 같은 토큰이면 폐기하지 않는다.
- GUI `verify_reauth_identity`: 대상에 UUID가 있으면 UUID만 비교한다. CLI 규칙과 같다.
- `uninstall_service_failures`: `action:"error"`만 실패로 센다. 미설치는 3-OS 모두 Ok다.
- 앞 차수 낮음 16: `Get-ScheduledTask -TaskPath '\'`가 들어갔고 시험이 있다.

```hc-findings
중간	crates/teamproxy-platform/src/lib.rs:521	restart가 같은 풀의 미로드 옛 plist까지 enable·bootstrap해 teambuild+teamcursor 두 KeepAlive가 한 포트에서 크래시 루프
낮음	crates/teamproxy-platform/src/macos.rs:263	install 되돌림이 자기 plist를 남겨 다음 로그인에 옛·새 잡이 함께 뜸, 은퇴 단계 실패 시 undo 없음
낮음	crates/teamproxy-gui/src/backend.rs:2287	restart 판단 규칙이 CLI(commands.rs:902)와 GUI에서 달라 stop→restart 결과가 다름(구조 통합 필요)
낮음	crates/teamproxy-platform/src/macos.rs:127	launchctl 계획 실행의 macOS 실측 미실시(kickstart -k·bootout·enable→bootstrap 가정)
낮음	-	앞 차수 낮음 22건 미해결(1·2·3·4·8·9·12·13·14·15·17~20·22·23·25·27·28·30·31)
```
