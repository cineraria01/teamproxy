# 감사 atp8pd3-xhaj4o — tp-fix-process-identity @chw-wsl, 93add265b3fe407bd1052c152f2e4c00c3069fc5 (1차, 읽기 전용)

- 감사자: Opus 5.5 high, chw-wsl. 범위: `git diff origin/main...93add26` (기준 7738e8a, 커밋 3a90f01·93add26, 7개 파일 +295/−63).
- 판정: **높음 0 · 중간 0 · 낮음 1**
- origin/main(71b9d06, tp-rm-cmux가 index.js를 고침)과 `git merge-tree` 결과 충돌 없음.

## 지적

### [낮음] 리눅스·맥이 아닌 POSIX, 또는 boot_id를 못 읽는 리눅스에서는 신원이 늘 null이라 stop·restart(감독 밖 길)가 늘 거절된다
- 위치: `src/platform.js:37-42` (`platform !== 'darwin'`이면 모두 `/proc` 갈래)
- 무엇이: FreeBSD 등(`/proc` 없음)이나 `/proc/sys/kernel/random/boot_id`를 못 읽는 샌드박스에서 `processStartToken`은 null을 돌려준다. 그러면 `readProcessIdentity`가 null → 서버가 `lifecycle.supervisor: null`을 기록 → `verifyLifecycleState`가 늘 `unverified-lifecycle`가 된다. 고치기 전에는 `ps lstart`로 그런 기계에서도 됐다.
- 근거: 코드 판독. 저장소 문서·`package.json`에 FreeBSD 지원 표기가 없고(`git grep freebsd` 0건), 운영 기계(맥·리눅스·WSL)는 모두 `/proc`과 boot_id가 있다(chw-wsl `cat /proc/sys/kernel/random/boot_id` 됨). 막히는 쪽으로 실패한다(엉뚱한 pid에 신호를 보내지는 않는다).
- 고치는 방향(나중에): 필요해지면 리눅스만 `/proc`을 쓰고 그 밖은 `psStartTime`으로 두거나, 지원 플랫폼을 문서에 적는다. 지금 착지를 막을 일은 아니다.

## 확인한 것 (지적 없음)

1. **원 지시문 결정 1~7 대조**
   - 시작 토큰 하나: `processStartToken`(platform.js). 리눅스는 마지막 `)` 뒤를 나눠 20번째 값(=22번째 칸 starttime)과 boot_id를 묶는다. 맥은 C 로케일 `ps lstart`. 공통 코드에 `process.platform` 갈래를 새로 넣지 않았다(갈래는 platform.js 안). `TEAMPROXY_APP_PLATFORM` 대신 실제 커널을 따르는 까닭(리눅스에서 darwin 감독을 흉내 내는 시험이 움직이는 lstart를 읽지 않게)이 주석에 있고 타당하다. Windows는 `hasProcessTools`가 false라 `readProcessIdentity`가 바로 null을 돌려준다. 동작은 그대로이고, win32 시험이 통과한다.
   - ppid를 신원에서 뺌: `sameProcessIdentity` = pid + command + startedAt. ppid는 `isExpectedServerIdentity`(워커는 `ppid === supervisorPid`, 감독은 `ppid > 0`)에만 남았다. `parentExited` 특례 두 겹은 **통째로 지워졌다**(덧대기 없음).
   - 같은 함수를 쓰는가: `waitForExit`, `stopRunningServer`의 세 군데 마지막 확인(2496·2511·2517줄), `verifyWorkerIdentity`(SIGHUP)가 모두 `sameProcessIdentity` + `readProcessIdentity`를 쓴다. `waitForExit`에 넘기는 `found.identity`는 **지금 읽은** 신원(토큰)이라, 옛 lstart 상태 파일이어도 기다리는 동안 시계 계단에 흔들리지 않는다.
   - 신원이 약해지는가: 아니다. ppid는 같은 pid를 재사용한 다른 프로세스를 가르는 데 쓰이지 않았다(그 일은 시작 토큰이 한다). 상태 응답의 `lifecycle.id` 대조와 `lsof` 소유자 확인은 그대로다. `ps`(ppid·command)와 `/proc`(토큰)을 따로 읽는 사이에 pid가 재사용되면 토큰이 기록과 달라 막히는 쪽으로 실패한다.
   - 옮겨 가기: 기록이 lstart 꼴이고 지금 값이 lstart 꼴이 아니면(=리눅스) `psStartTime`으로 한 번 견준다. 맥은 둘 다 lstart라 같으면 바로 통과하고, 다르면 거절한다. 옛 서버의 워커 교체 때도 옛 감독 코드가 lstart를 다시 적으므로 같은 길로 간다.
   - CLAUDE.md 「Server lifecycle」은 바뀐 문장만 더했다(내용 맞음). `INSTALL-ALL.md` 약 105줄은 tp-fix-docs 지시문 32줄에 넘겨져 있다.
2. **새 시험이 옛 코드에서 실패하는가**: `git archive 7738e8a` 사본(`/tmp/audit-xhaj4o-old-bJpA`)에 새 `server-supervisor.test.js`를 얹었다. 옛 platform.js에 없는 import 한 줄만 사본에서 바꿨다.
   - `stop accepts … (ppid is not identity)` → ✖ `Refusing to signal pid 2065101: lifecycle identity could not be verified.`
   - `Linux: stop verifies the server although ps lstart moves with every clock step` → ✖ `Refusing to signal pid 2065149 …`
   - `a state file … (ps lstart form) …` → 옛 코드에서는 ✔ (옛 코드는 원래 lstart로 견주니 당연하다). 대신 **새 코드에서 옮겨 가기 갈래를 뺀 변이 사본**(`/tmp/audit-xhaj4o-mut-Q4Ks`)에서 ✖ `Refusing to signal pid 2065405 …`이 나왔다. 그래서 이 시험이 옮겨 가기 갈래를 실제로 지킨다.
3. **새 코드 시험 결과** (모두 `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test …`)
   - process-identity·process-identity-locale·server-supervisor: 34/34 통과. 로케일 시험은 건너뛰지 않고 실제로 돌았다.
   - win32·win32-update·update·run-recovery: 64/64 통과.
   - lifecycle-supervisor(옛 `parentExited` 사례 포함)·install-doc-resume-guard: 28/28 통과.
   - server-state-ownership·remote-client: 20 통과·1 건너뜀(Windows 전용)·실패 0.
   - eslint@10.15.0 (바뀐 src·test 6개 파일): 통과.
4. **합격 기준 재측정(chw-wsl, 운영 꼴 서버)**: HEAD 사본(`/tmp/audit-xhaj4o-acc-No93`), 임시 설정, 임시 포트 39861. 서버 pid 2066706.
   - 60초 사이에 `ps lstart`가 `10:31:32 → 10:31:37`로 바뀌었다(시계 계단이 실제로 일어남).
   - 60초 뒤 `stop`: `Stopped TeamClaude server (pid 2066706, port 39861).` exit 0, 서버 종료 확인.
5. **범위 밖 수정(93add26)**: `test/run-recovery.test.js`는 「파일:」 목록 밖이다. 다만 이 레인의 결함(거절된 stop)이 시험 서버를 남기던 자리라 직접 이어져 있고, 별도 커밋에 고치기 전·후 확인이 적혀 있다. 레인 보고에도 따로 적혀 있다. 다른 레인(tp-fix-test-cleanup 등)의 파일과 겹치지 않고, origin/main과 충돌도 없다. 이 시험은 stop이 성공한 뒤 워커 pid를 `kill -0`으로 본다. 감독은 `requestShutdown`→워커 exit→`finish`의 순서로 워커가 끝난 뒤에야 끝나므로, 이 확인이 흔들릴 경합은 없다(src/index.js 1624-1650).
6. **깔리는 순간의 운영 상태**
   - ① 이미 쌓인 상태: 옛 서버의 lstart 꼴 상태 파일 → 옮겨 가기 갈래로 첫 stop·restart가 받아들여진다(시험 있음). 다만 리눅스에서 옛 서버가 적은 lstart는 그사이 시계 계단이 났으면 맞지 않아, 고치기 전과 똑같이 거절된다. 회귀가 아니고, 그 서버를 한 번 바꾸면(감독 아래 restart는 이 비교를 타지 않음) 사라진다 — 확인함(코드 판독).
   - ② 두 번째 실행: 새 서버는 토큰을 적으니 이어지는 stop·restart는 토큰끼리 견준다. 서로 다른 시계 계단 아래 60초 뒤 stop 성공(위 4) — 확인함.
   - ③ 순서가 반대일 때: `update`가 src를 바꾼 뒤 감독(systemd·hc kill)으로 재시작하고, `readServer`는 `startedAt`·신원을 읽지 않는다(update.js:321-333). 되돌림도 감독 경로다. 같은 기계에 판이 다른 설치 둘이 같은 설정을 다루면 옛 판 CLI가 새 토큰 상태 파일을 거절한다. 이것은 막히는 쪽이고 그 설치를 올리면 사라지니 지적하지 않는다 — 확인함.
   - ④ 외부 동작 가정: `/proc/<pid>/stat` 22번째 칸 = 부팅 뒤 starttime(proc(5)), 마지막 `)` 뒤를 나누는 방식(명령 이름에 공백·괄호가 있어도 됨, 가짜 /proc 시험 있음), boot_id는 부팅마다 바뀜(커널 문서), procps lstart가 실시간 시계로 계산됨(조사 보고 증거 2와 이번 위 4의 실측). 맥 lstart가 커널에 적힌 fork 시각이라 계단에 흔들리지 않는다는 것은 **유력·미확인**이다. 레인도 그렇게 적었고 맥 병합 검증이 돈다.
7. 정리: 띄운 서버(pid 2066706)는 stop으로 끝났고, 감사 사본의 시험 서버는 시험 finally가 정리했다. `pgrep -fl audit-xhaj4o`에는 자기 셸만 남았다. 임시 폴더는 지침대로 지우지 않았다.
