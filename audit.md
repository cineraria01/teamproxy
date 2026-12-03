# 감사 tp-win-task-stop-tree @hyeongsu-wsl — 659942ef671e5cc583e3fdff5109ae789df46fda (1차, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 3** — 착지해도 된다. 다만 낮음 2(옛 판 배포 함정)는 지휘가 chw2372 실기 확인 전에 꼭 알아야 한다.

## 본 것
- 원 지시문 `tp-win-task-stop-tree-run.md`, 자체 점검 `tp-win-task-stop-tree.precheck.md`, diff 6파일(`src/win32.js`·`src/win32-update.js`·`src/index.js`·`test/win32.test.js`·`docs/install/INSTALL-WINDOWS.md`·`CLAUDE.md`)과 부르는 곳: `src/platform.js` `serviceLifecycle`/`unixLifecycle`(`port`는 구조 분해로 무시 — 맥·리눅스 불변), `src/index.js` `exitThroughService`(isUp과 같은 `config.proxy.port`), `src/win32-update.js` `taskPools`/`liveOps`(`p.port` = liveStatus가 보는 값), `scripts/install-win.mjs` `serverCmd`/`serverVbs`(vbs → `cmd.exe /d /s /c ""…\team<풀>-server.cmd""` → `"<node>" "<root>\src\index.js" <접두> server`, 설치기 ROOT와 win32.js `SELF_ROOT`는 같은 클론).
- 완료 조건 대조: `/End`가 wscript만 끝내 남은 서버를 확인된 cmd pid만 `taskkill /T /F`로 끄고 `/Run` — 시험 있음. 확인 안 되는 10가지 경우는 끄지 않고 알림, 옛 틀린 문구(「이 작업이 띄운 서버가 아닙니다」) 없음 — 시험 있음. 머리 주석·INSTALL-WINDOWS.md·CLAUDE.md의 틀린 가정 고침 — 확인. Windows 코드는 `src/win32.js`에만 — 확인.
- 보안: PowerShell 스크립트에 들어가는 값은 정수로 검사한 `port`뿐(`-EncodedCommand`), taskkill은 인자 배열 — 주입 길 없음.

## 돌린 것
- 이 커밋: `node --test --import ./test/helpers/orphan-guard.js test/win32.test.js test/win32-update.test.js test/monotonic-waits.test.js test/install-win.test.js` → tests 43, pass 43, fail 0.
- 옛 코드에서 실패 확인: origin/main의 `src/win32.js`를 임시 사본에 꺼내(가져오기 오류를 피하려고 `parseWinProcesses`·`taskServer` 빈 내보내기만 덧붙임) `test/win32.test.js` → pass 8, **fail 4** (새 시험 넷 — `/End leaves the task's cmd + node …`, `a server it cannot verify …`, `taskServer …`, `parseWinProcesses …`). 핵심 시험이 옛 코드에서 실제로 실패한다.
- `npx eslint@10.15.0` 바뀐 넷 파일 → 출력 없음, 종료 0.
- 실제 도구(이 PC = hyeongsu Windows, WSL에서):
  - `winProcesses(135)`를 실제 `powershell.exe`로 돌림 → `{"listen":[1824],"n":26,…}`, 원소 칸 `pid/ppid/name/cmd`가 실제 출력에 있음(대역과 같은 모양).
  - `schtasks /End`를 **실행 중이 아닌**(준비) 작업에 → 「성공: … 중단했습니다」, 종료 0. 없는 작업 → 오류. (아래 ①의 근거. 실행 중이 아닌 작업이라 아무것도 끝나지 않음.)

## 운영 장면
- ① 깔리는 순간 쌓인 상태 — 확인함: 옛 `restart`가 실패하고 남긴 상태(작업은 준비, wscript 없음, cmd+node가 포트를 쥠)에서 새 `restart`는 `isUp` → `/End`(실행 중 아닌 작업도 종료 0, 위 실측) → 3초 뒤 프로세스 조회 → 부모 cmd가 살아 있으니 확인됨 → `taskkill` → `/Run`. 시험 `fakeRun({endWorks:false})`가 같은 흐름. 단 **이 판을 `update`로 들여오는 길**은 낮음 2.
- ② 두 번째 — 확인함: 매번 그 자리의 스냅숏으로 pid를 다시 찾는다(저장된 pid 없음). 끈 뒤 `/Run`이 새 사슬을 띄우니 다음 `restart`는 같은 길.
- ③ 순서 반대 — 해당 없음(병합기·1분 바퀴와 엮이지 않음). 끄기 실패나 확인 실패 때는 `/Run`을 하지 않는다(시험이 calls로 확인).
- ④ 바깥 가정 — `/End`가 wscript만 끝냄·`taskkill /T`가 cmd 사슬을 끝냄은 레인이 chw2372에서 설치기와 같은 사슬로 재현(자체 점검). PowerShell 조회 모양과 `/End`의 종료 코드는 이 감사가 이 PC에서 실측(위).

## 지적

### 낮음 1 — 확인 못 해 남긴 서버가 drain(503) 상태로 남음 · `src/win32.js:272`
- 무엇: `/End` 거절 때는 `quiet.release?.()`로 drain을 푸는데, 「확인하지 못해 끄지 않았습니다」로 서버를 그대로 두고 나가는 길(그리고 taskkill 뒤에도 응답하는 길)은 풀지 않는다.
- 근거: drain 임대 기본 15초(`src/index.js:502-504` `deploymentDrainLeaseMs`). 옛 코드는 여기서 `stopMs` 15초를 기다린 뒤 나가서 임대가 이미 거의 끝나 있었다. 새 코드는 `endMs` 3초와 PowerShell 조회 뒤 바로 나가므로, 살아 있는 서버가 남은 약 10초 동안 `overloaded_error`(503)를 낸다. Claude Code는 다시 시도하니 피해는 짧다.
- 고칠 방향: 서버를 그대로 두고 나가는 두 길에서 `await quiet.release?.()`를 먼저 부른다. 시험은 `quiesce`에서 `release` 호출 여부를 본다.

### 낮음 2 — 증상 있는 PC는 이 판을 `update`로 들여오지 못함(옛 판 배포 함정) · `src/win32-update.js:74`
- 무엇: `team<풀> update`는 이미 메모리에 올라온 **옛** `taskLifecycle`로 restart한다. chw2372처럼 `/End`가 wscript만 끝내는 PC에서는 그 restart가 옛 문구로 실패한다 → `reset --keep`으로 옛 커밋으로 되돌림 → 되돌린 뒤의 restart도 실패한다(`restore_failed`). 결과: 클론은 옛 커밋이고, 서버는 wscript 없이 고아로 옛 코드를 계속 돈다. 새 코드는 들어오지 않는다.
- 근거: `updateClone`의 실패 → `reset --keep` → `ops.restart` 흐름(같은 파일 165-176줄), `/End`가 준비 상태 작업에도 종료 0(위 실측). 자체 점검의 「옛 판」 줄도 같은 사실을 적었다.
- 고칠 방향(코드가 아니라 이번 한 번의 절차): 증상 있는 PC는 `team<풀> update --no-restart`로 클론만 옮기고, 그다음 `team<풀> restart`(새 코드)를 한다. 지휘가 chw2372에서 확인할 때 이 순서로 한다. 원하면 INSTALL-WINDOWS.md §3에 한 줄을 적는다.

### 낮음 3 — `winProcesses` 자체의 시험 없음 · `src/win32.js:193`
- 무엇: 포트 검사(정수·1–65535가 아니면 null), `powershell.exe` 인자(`-NoProfile -NonInteractive -EncodedCommand`), 종료 코드가 0이 아니면 null인 경우를 `run`을 주입해 보는 시험이 없다. `taskLifecycle` 시험은 `processes`를 통째로 바꿔 끼워 이 함수를 지나치지 않는다.
- 근거: `grep winProcesses test/` → 0건. 이 감사가 실제 조회를 한 번 돌려 모양은 맞는다.
- 고칠 방향: 가짜 `run`으로 위 세 경우를 보는 시험 하나를 더한다.

```hc-findings
낮음	src/win32.js:272	확인 못 해 남긴 서버의 drain을 풀지 않아 약 10초 503
낮음	src/win32-update.js:74	증상 PC는 옛 taskLifecycle 탓에 update가 되돌려 새 판이 못 들어옴(--no-restart 뒤 restart로)
낮음	src/win32.js:193	winProcesses(포트 검사·인자·실패 종료)의 단위 시험 없음
```
