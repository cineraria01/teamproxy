# 감사 atp8mrc-abmkl8 — tp-fix-cross-leftovers @ 62465936d6d7c9f56be97c54e3fc549f50d75b05 (1차, 읽기 전용)

감사자: claude-opus-5-5 (worker, high). 범위: `git diff origin/main...62465936` (커밋 11개, 20파일 +928/−74). 원 지시문 `tp-fix-cross-leftovers-run.md`와 레인 보고 `tp-fix-cross-leftovers-report.md`를 끝까지 읽고 대조했다.

**판정: 높음 0 · 중간 1 · 낮음 2**

## 지적

### [중간] 1. 감독이 시작을 거절한 줄(「A server is already running」, 안전하지 않은 설정)이 events.log에 남지 않음 — 이 로그를 만든 사고(3,778번 헛돈 재시작)의 출력이 그대로 빠짐
- 위치: `src/index.js:439-453` (62465936 기준). `teeConsoleToEventLog('supervisor')`가 `assertSafeProxyConfig`(428)·`findRunningServer` 중복 검사(439-448) **뒤**(450)에 있다.
- 무엇이 틀렸나: 지시문 「서버 활동 로그를 파일로」가 잃은 증거로 꼽은 것이 「헛돈 3,778번 각각의 출력」이다. 그 사고(2026-11-28, 감독 밖 서버가 포트를 잡아 launchd의 `server`가 계속 거절·재시작)에서 매번 찍히는 줄이 바로 이 중복 거절 줄인데, tee를 걸기 전에 찍고 `exitCode = 1`로 끝나서 파일에 한 줄도 남지 않는다. 설정 키 없음 거절(`assertSafeProxyConfig` → `process.exit(1)`)도 같다.
- 근거(재현): 임시 grok 설정·임시 포트로 서버 하나를 띄우고 같은 설정으로 `grok server`를 한 번 더 실행.
  ```
  second exit 1
  [teamgrok] A server is already running on port 36669 (pid 1353498).
  --- events.log lines with 'already running':
  0
  ```
  (띄운 감독 pid 1353498은 SIGTERM으로 끝냄 — 로그 끝 `Supervisor exit 0`, `Worker exit 0` 확인. 남은 프로세스 없음.)
- 고치는 방향: `superviseServerCommand`에서 `loadOrCreateConfig()` 바로 뒤로 tee(와 `exit` 처리기)를 올린다. 거절 줄과 `Supervisor exit 1`이 남는다. 시험: `test/event-log.test.js`에 「포트가 잡힌 상태의 두 번째 `server` → events.log에 `already running`과 `exit 1`」. 헛돌 때 줄 수가 늘지만 5 MiB 회전으로 묶인다(3,778회 × 거절 4줄 ≈ 1.5 MB).

### [낮음] 2. TUI가 직접 `_addLog`로 쓰는 줄은 events.log에 안 감
- 위치: `src/tui.js:356` `_addLog` (직접 부르는 곳 34곳 — 키로 한 disable/enable/priority/삭제, 재인증 결과, R 결과 줄 등).
- 내용: tee는 `console.*`만 감싼다. TUI 모드에서 운영자가 키로 바꾼 것(누가 언제 계정을 껐나)은 파일에 남지 않는다. 헤드리스의 CLI 변경은 서버 쪽 console 줄로 남으니 TUI 모드만의 빈칸이다. 레인 보고 「가정/결정」에 요청별 줄을 뺀 것은 적었지만 이 줄들은 적지 않았다. R의 못 잰 계정은 `refreshQuotaAll`이 console 줄로도 찍어 파일에 남는다.
- 고치는 방향: 나중에 — `_addLog`가 config.js의 append를 함께 부르거나, 보고에 「TUI 자체 줄은 기록 안 함」을 결정으로 적는다.

### [낮음] 3. 시작 priority 배선(`src/index.js:1810` `accountManager.applyStartupPriority()`)을 실제 서버로 지나는 시험이 없음
- 내용: 메서드 자체는 `test/priority-order-truth.test.js` 두 시험이 덮고(옛 코드에서 실패 확인), 레인이 임시 grok 서버로 손 확인(`currentAccount: a → b`)을 적었다. 호출 한 줄이 빠지거나 스냅샷 복원보다 앞으로 옮겨져도 시험은 통과한다.
- 고치는 방향: 나중에 — 기존 grok 서버 시험 하네스에 「priority 0인 b → `/teamclaude/status` currentAccount b」 한 단언.

## 돌려 본 것
- 바뀐 시험 9개 파일(account-manager·agy-account-manager·config·event-log·oauth-refresh·priority-order-truth·reauth·status-cli·tui)을 **외부 연결 기록·거절 프록시**(`NODE_USE_ENV_PROXY=1 HTTPS_PROXY=…`, NO_PROXY=루프백) 아래 실행: `# tests 202 / pass 202 / fail 0`, **바깥 연결 0건**.
- 영향 묶음 server-supervisor·server-grok·server-agy·server-cursor·model-recovery-gate·quota-freshness·supervisor-midstream·agy*·grok*: `# tests 183 / pass 183 / fail 0`.
- `npm run lint` 종료 0. `python3 test/hud/test_login.py` PASS 2줄. `python3 test/test_model_recovery_gate.py` 통과(해시 두 줄 맞음).
- **옛 코드에서 새 시험이 실패하는지**: `git archive origin/main`을 임시 폴더에 풀고 새 시험 파일만 넣어 실행 — agy-account-manager 2건, priority-order-truth 3건, account-manager 1건, event-log 파일 전체, oauth-refresh 1건(설정 토큰 주소), status-cli 1건, tui 1건, config 3건 실패. hud device-auth 시험은 옛 실행기에서 `the launcher called itself back: ['wrapper login --device-auth' ×6]`로 실패. 모두 고친 코드에서 통과.
- 전체 검증(`.claude/herdr-verify.sh`)은 규칙대로 돌리지 않음.

## 항목별 확인
- agy 클라이언트 없음(4): `refreshAgyAccessToken`이 `invalidClient`를 달고, `_refreshAgy`가 원래 값(`cached`, undefined 포함)과 비교해 재해석을 탄다. `upsertAgyAccount`의 재시도는 client가 있을 때만 들어가 새 표시와 엉키지 않음. `agyOAuthRecover(null)`은 바이너리 탐침으로 간다. TUI R·liveSync가 한 벌 `syncPoolFromDisk`. 확인함.
- 시작 priority(9): 동점(같은 값·둘 다 없음)에는 `_selectBest`가 동점 순환으로 다른 계정을 골라도 `_priority(best) >= _priority(current)`로 안 옮김을 코드로 확인. 지휘 조건(「priority가 실제로 다를 때만」) 충족.
- 표시 전용 값(15): `_orderQuota`는 `_weeklyResetTime`·`_sessionResetTime`·`_sessionUtilization` 셋에서만 쓰이고 `_isNearQuota`·`_recoverSoonest`·화면 막대는 quota를 직접 읽어 표시는 그대로. `selectionOrder`·TUI `_displayList` 일치 시험 있음.
- 대기 상한(3): 업스트림 쪽은 main의 `UPSTREAM_WAIT_CAP_MS`(server.js:102, 3806, 1096)로 이미 막힘. 남은 스냅샷 복원 길을 `importQuotaState`가 7일로 자름. getStatus의 `toISOString` 자리(account-manager.js:2556)가 받는 값이 이 둘뿐임을 확인.
- API 키 교체: `updateAccountTokens`가 apikey면 `expiresAt`·저장을 건너뛰고 격리 회복 + `_drainWaiters`. 옛 동작(모든 error → active)과 같고 codex `subscription-ended` 예외만 더해짐(apikey엔 해당 없음).
- 토큰 주소 훅: `git grep`으로 `refreshAccessToken`·`refreshCodexAccessToken`·`revokeCodexRefreshToken` 호출 자리 전수 — 매니저 2, CLI 4, revoke 4(index.js)·TUI 1, 모두 설정 값을 넘김. 빠진 자리 없음.
- h2 감독 시험(16): 레인 판단대로 `test/cursor-cli.test.js:353-420`이 이미 [::1]·`x-teamcodex-active-requests`·겹친 drain ack·drain 중 `unavailable`을 실제 감독으로 본다. 「고치지 않음」 타당.
- 주석(18)·새 설정 127.0.0.1·reload 못 잰 계정: diff와 시험 확인함. 옛 서버(unmeasured 없음) 문구는 기존 tui 시험이 덮음.
- 범위: 바뀐 src 파일이 모두 지시문 「파일:」 안. 범위 밖 수정 없음. 「작업 중 발견해 함께 고침」 두 건(스냅샷 거대 대기값, `agyOAuth` undefined 비교)에 실패 시험 있음.

## 깔리는 순간의 운영 상태
- 활동 로그 ① 이미 쌓인 상태: 처음 돌 때 파일이 없으면 0600으로 새로 만든다(시험 확인). 기존 `~/.config/team*.json`은 손대지 않음. — **지적 1**: 지금 운영의 「감독 밖 서버가 포트를 잡은」 상태에서 도는 감독의 거절 줄은 남지 않는다.
- 활동 로그 ② 두 번째 실행: 덧붙여 쓰고 5 MiB에서 `.1`로 한 판 회전(덮어씀). 감독·워커 두 프로세스가 같은 파일에 쓰지만 `appendFileSync`가 매번 경로로 열고 회전 전 실제 크기를 다시 재서, 남의 회전 뒤에도 옛 fd에 쓰지 않음. 넘침은 덜 쓰는 쪽(감독)의 바이트만큼. 확인함(코드).
- 활동 로그 ③ 순서: 워커 stdio는 inherit(index.js:1364)라 감독이 워커 줄을 다시 찍지 않음 → 중복 없음. TUI는 `tui.start()` 뒤 한 번 더 감쌈, `stop()`이 되돌린 함수도 감싸짐(시험). 확인함.
- 시작 priority ① 복원된 스냅샷: 기계마다 TUI에서 순번을 매긴 agy/grok/cursor 풀은 이번 판 첫 재시작에서 #1 계정으로 한 번 옮겨진다(쓸 수 있을 때만). 지휘 결정의 의도대로. 확인함.
- 스냅샷 상한 ①: 상한 전 판이 저장한 거대값이 첫 시작에 7일로 잘림(시험). 확인함.
- 새 설정 127.0.0.1 ①: 이미 있는 설정은 그대로(시험: host 없는 설정에 `disable` 뒤에도 host 없음). 확인함.
- device-auth ④ 외부 CLI 가정(「Codex device auth는 입력을 읽지 않는다」): 근거는 시험 한 번이 아니라 기존 코드 — 앱용 `loginCodexMachine`(src/codex.js:265)이 이미 device-auth를 `stdio: ['ignore', …]`로 돌려 쓰고 있다. 이 기계엔 codex가 없어 실제 CLI로는 못 돌림. 확인함(코드 근거).
- 토큰 주소 ④: 운영 설정엔 새 키가 없어 기본 주소 그대로(`|| undefined` → 기본값). 확인함.

## 정리
- 띄운 프로세스: 기록 프록시 2회(pid 1254064 외, 각각 `kill <pid>`), 재현 서버 감독 1353498(워커 1353544) — 모두 끝남 확인. 작업 트리·브랜치·stash 손대지 않음. 임시 폴더는 지우지 않음.
