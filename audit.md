# 감사 atp8nsp-s1wymo — tp-fix-cross-leftovers @ e8e1dcb55e4f32e03923c3f105252a0510b81650 (2차, 읽기 전용)

감사자: claude-opus-5-5 (worker, high), 기계 chw-wsl. 원 지시문 `tp-fix-cross-leftovers-run.md`와 앞 보고서 `audit-atp8mrc-abmkl8.md`(높음 0·중간 1·낮음 2)를 끝까지 읽고 대조했다.

**판정: 높음 0 · 중간 0 · 낮음 0**

## 범위
- `git diff 62465936..e8e1dcb` 16파일은 대부분 레인이 origin/main(4ac72e5, tp-fix-remote-win 착지분)에 rebase하면서 들어온 main 변경이다. `git range-diff`로 보니 레인 커밋 11개는 rebase 전후 모두 `=`(내용 같음)이다. 그래서 충돌을 풀다가 잃은 것은 없다.
- 레인이 새로 더한 커밋은 둘이다.
  - 129faf3: 앞 감사의 중간 1·낮음 2·3 고침
  - e8e1dcb: config 시험이 고정 포트로 보내던 상태 탐침을 시험이 쥔 포트로 바꿈
- 바뀐 src 파일(`src/index.js`, `src/tui.js`)은 모두 지시문 「파일:」 안에 있다. 범위 밖 수정은 없다.

## 앞 지적이 고쳐졌는지
- **[중간] 1. 감독이 시작을 거절한 줄이 events.log에 없음 → 고쳐짐.**
  - `src/index.js:426-430`: tee와 `exit` 처리기를 `loadOrCreateConfig()` 바로 뒤로 올렸다. 이제 `assertSafeProxyConfig` 거절(`process.exit(1)`)과 중복 서버 거절(`exitCode = 1; return`)이 모두 tee 뒤에 일어난다.
  - 시험 두 개를 더했다(`test/event-log.test.js`):
    - 이미 떠 있는 포트에 두 번째 `server` → `already running`과 `Supervisor exit 1`이 남음
    - 안전하지 않은 설정 → `requires a non-empty proxy.apiKey`와 `Supervisor exit 1`이 남음
  - 옛 코드에서 실패하는지: 임시 사본(`git archive e8e1dcb`)에 129faf3의 src 변경만 거꾸로 되돌려 돌렸다. 두 시험 모두 `not ok`이고, `The input did not match … A server is already running` 메시지가 나왔다.
  - 두 번째 `server`가 중복 검사를 지나쳐도 시험이 멈추지 않는다. EADDRINUSE가 나면 `handleServerListenError`가 `process.exit(1)`로 끝낸다(`src/index.js:5429-5444`).
- **[낮음] 2. TUI가 스스로 쓰는 줄 → 고쳐짐.**
  - `src/tui.js:359`: `_addLog(msg, { file = true })`가 `eventLog`를 부른다. index.js에서 이것은 `workerEvent('[TUI] …')`이고, `redactLogLine`을 거쳐 0600 파일에 회전하며 쓰인다.
  - console 경로(`tui.js:317-318`)와 요청별 줄(`tui.js:356`)은 `{ file: false }`라 두 번 들어가지 않는다. `index.js:2062-2063`이 `tui.start()` 바로 다음 줄에서 다시 감싸므로 그 사이에 빠지는 줄도 없다.
  - `_addLog` 호출 자리 34곳을 모두 보았다. 둘째 인자를 넘기는 곳은 위 세 곳뿐이다.
  - `eventLog` 안에서 console을 부르지 않으므로 재귀도 없다.
  - 시험 `tui.test.js` 1건은 옛 코드에서 `not ok`이다.
- **[낮음] 3. 시작 priority 배선 시험 → 고쳐짐.**
  - 실제 grok 서버 시험에서 b(priority 0)를 쓸 때 `/teamclaude/status`의 `currentAccount`가 `b`인지 본다.
  - 사본에서 `accountManager.applyStartupPriority();`(index.js:1822) 한 줄만 지우고 돌렸다. `not ok 7 … start-up priority: b (priority 0) serves first, not account 0`으로 실패했다. 이제 배선이 빠지면 시험이 잡는다.
- e8e1dcb(시험만 바꿈): `disable`이 끝에 보내는 상태 탐침이 다른 시험의 고정 포트(45999)로 가지 않게, 시험이 직접 쥔 포트로 보낸다. 리스너는 `finally`에서 닫는다. 확인함.
- CLAUDE.md의 Server lifecycle 문장 하나(거절된 시작, `[TUI] …`, 요청별 줄 제외)가 코드와 맞다.

## 돌려 본 것
- 바뀐 범위의 시험: event-log·tui·config·priority-order-truth·remote·remote-client·win32·install-win·status-cli
  - 결과: `# tests 175 / pass 174 / fail 0 / skipped 1`
  - 건너뛴 1건은 main에서 온 `teamclaude.cmd on Windows … # SKIP cmd.exe only`다.
- 영향 묶음: server-supervisor·model-recovery-gate·agy-account-manager·account-manager·oauth-refresh·reauth·server-grok·server-agy·server-cursor·cursor-cli·quota-freshness·supervisor-midstream·update
  - 결과: `# tests 239 / pass 239 / fail 0 / skipped 0`
  - 레인 변경과 main의 remote-win 변경을 합친 상태에서 돌렸다.
- `npm run test:hud`: `PASS: device-auth login goes launcher → proxy once, no loop` 외 모두 ok.
- `npm run lint`: 종료 0.
- `python3 test/test_model_recovery_gate.py`: 통과(해시 일치).
- 전체 검증(`.claude/herdr-verify.sh`)은 규칙에 따라 돌리지 않았다.

## 깔리는 순간의 운영 상태 (이번 차수의 새 동작)
- 거절 줄 기록
  - ① 이미 쌓인 상태: 지금 운영처럼 감독 밖 서버가 포트를 잡고 있으면, launchd가 띄운 `server`가 거절할 때마다 거절 4줄과 `Supervisor exit 1`을 덧붙인다. 그 서버도 같은 파일에 쓰지만, 회전은 실제 크기를 다시 재고 판단한다(`config.js:392-398`). 확인함(코드와 시험).
  - ② 두 번째 실행: 헛도는 재시작마다 위 다섯 줄이 쌓인다. 5 MiB에서 `.1` 한 판으로 회전하니 3,778회(약 1.5 MB)도 한도 안이다. 확인함(코드).
  - ③ 순서: tee는 config를 읽은 직후, 거절보다 먼저 걸린다. `exit` 처리기도 그 전에 등록되므로 `process.exit(1)` 경로와 `exitCode` 경로 모두 종료 줄을 남긴다. 확인함(시험 두 개).
  - ④ 외부 서비스 가정: 없음.
- TUI 자체 줄
  - ① 처음 돌 때: 파일이 없으면 0600으로 만든다(기존 시험).
  - ② 두 번째: `stop()`이 되돌리는 console은 1708에서 감싼 함수다. 다시 감싸지 않고(`EVENT_LOG_TEE` 표시) 중복도 없다. 확인함(코드).
  - 참고(지적 아님): TUI import가 찍는 `Detected Claude <tier>: <email>` 줄이 이제 파일에도 들어간다. 다만 같은 폴더의 설정 파일(0600)이 이미 이메일과 토큰을 담고 있고, 지시문이 막으라고 한 것은 자격증명뿐이다.
  - R 결과는 서버 console 줄과 `[TUI]` 줄로 두 번 남을 수 있다. 출처가 달라 해가 없다.
- 시작 priority 시험 ③·④: 해당 없음(시험만 더함).

## 정리
- 내가 띄운 것은 `node --test` 실행과 임시 사본 `/home/ciner/.hctmp.noindex/VRVWi4/tmp.Q3l7kEQiI7`의 시험뿐이다. 모두 스스로 끝났고, `pgrep -fl tmp.Q3l7kEQiI7`로 남은 것이 없음을 확인했다. 임시 폴더는 지우지 않았다.
- 참고: 이 기계에 `node …/src/index.js server`가 5쌍 남아 있다(pid 151813·165640·241116·313294·316177 등, 07:13~08:13 시작, `/home/ciner/.hctmp.noindex/{neHIOP,dbMPuQ,OknjNb,ZkHplX}/…`). 이 감사보다 1~3시간 먼저 다른 세션이 띄운 것이라 손대지 않았다. 지휘가 주인을 확인해 정리하면 좋겠다.
- 작업 트리·브랜치·stash는 건드리지 않았다.
