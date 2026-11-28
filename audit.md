# 감사 atp8im6-og195j — tp-fix-lifecycle @ 3649858e2d1b15fbe2f111013af80484064d6b5a

- 범위: `git diff origin/main...3649858` (커밋 8개, 8파일 +816/−92). 원 지시문 `~/.local/share/hc-fill/runs/tp-fix-lifecycle-run.md` 끝까지 읽음.
- 감사자: Opus 5.5 (claude-opus-5-5), 읽기 전용. 작업 트리는 바꾸지 않았다(`git status` 깨끗). 재현은 `mktemp -d` 사본에서만 했다.
- 판정: **높음 0 · 중간 3 · 낮음 3**

## 돌려 본 것

- 바뀐 범위 시험: `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE -u HC_TERMINAL_ID node --test test/lifecycle-supervisor.test.js test/update.test.js test/server-supervisor.test.js test/server-shutdown.test.js test/run-env.test.js test/cursor-openai.test.js` → **tests 138 · pass 138 · fail 0**.
- lint: `npx eslint src/index.js src/platform.js src/update.js src/cursor-openai.js test/lifecycle-supervisor.test.js test/update.test.js` → rc=0.
- 옛 코드(origin/main 사본 + 새 시험 파일)에서 새 시험 4개가 실제로 실패함을 확인: `restart under launchd + hc terminal …`, `run during the launchd gap …`, `SIGHUP to the supervisor …`, `an unknown option is refused …` → **pass 0 · fail 4**.
- 실제 기계(mini-m6-2)에서 `supervisorOf`를 읽기만 하는 호출로 확인: `teamclaude` → `launchd com.cineraria.teamclaude`, running true, restart `hc kill teamclaude-proxy`, `owns(729)`=true(포트 3456 주인 pid 729 = hc 터미널 `pid`·`foreground.pid`), `owns(1)`·`owns(자기)`=false. 기본이 아닌 설정 경로 → null.
- 재현이 띄운 프로세스: 끝난 뒤 `pgrep -fl <임시 폴더>` 결과 없음.

## 지적

### [중간] 1. 감독이 있는 맥에 이미 감독 밖 서버(squatter)가 있으면 `restart`가 여전히 친 터미널에서 서버를 돌린다 — 사고 상태를 고치지 못하고 그대로 잇는다
- 파일:줄: `src/platform.js` `unixLifecycle`의 `if (oldPid && !s.owns(oldPid)) return null;` → `src/index.js` `restartCommand`(2559~)가 `stopRunningServer()` 뒤 `serverCommand()`.
- 무엇이 틀렸나: launchd 작업이 실려 있고(라벨 있음) 포트는 감독 밖 서버가 쥔 상태 = 11-28 사고 상태 그대로다. 여기서 `teamclaude restart`는 squatter를 멈춘 뒤 **호출한 터미널 전경에서 새 서버**를 띄운다. squatter가 바뀌기만 하고 launchd 헛돌기는 계속된다. 지시문 「restart: 감독이 있으면 감독으로 다시 띄운다(호출한 터미널에서 서버를 돌리지 않는다)」와 README의 새 문장(「감독이 없는 기계(손으로 띄운 서버)만 그 자리에서 다시 띄운다」)에 어긋난다. 새 시험 `a live hc terminal whose process is not the server on the port …`(lifecycle-supervisor.test.js:220)은 이 동작을 오히려 「restarted in place」로 고정한다.
- 깔리는 순간(①): 지금 squatter가 있는 기계에서 `update`는 `restartMethod`가 `owns(p.pid)`에 막혀 `no_restart_method` → 「--no-restart로 파일만 바꾼 뒤 손으로 다시 띄우세요」라고 안내한다. 사람이 그 말대로 `restart`를 치면 이 결함으로 다시 squatter가 된다.
- 근거(재현, 3649858 사본에 시험 하나 더함 — launchd 작업은 쉬는 중 `FAKE_LAUNCHD_PID=-`, 손으로 띄운 서버가 포트를 쥠):
  ```
  # restart cmd pid=19750 status=null port owner=19750 log=""
  ```
  restart 명령 자신(pid 19750)이 포트 주인이 됐다. 12초 시한에 SIGKILL될 때까지 전경에서 돌았다(`status=null`). 감독 호출(`hc kill`)은 없었다.
- 고치는 방향: 감독이 있는데(`supervisorOf` ≠ null) 포트 주인이 감독 것이 아니면, 검증된 `stopRunningServer()`로 squatter만 멈춘다. 그다음 `serverCommand()` 대신 `ensureProxyRunning`의 감독 기다림(`serviceStart` 갈래)으로 끝낸다. 시험 220의 기대도 「감독이 띄운 서버가 포트를 쥐고 restart 명령은 끝난다」로 바꾼다.

### [중간] 2. Linux systemd의 `owns`가 언제나 true — 감독 밖 서버가 있으면 `stop`·`restart`가 그것을 못 멈추고 실패한다(전에는 멈췄다)
- 파일:줄: `src/platform.js` `supervisorOf`의 systemd 갈래 `owns: () => true`.
- 무엇이 틀렸나: 진짜 systemd의 `systemctl --user stop|restart <풀>`은 그 단위의 cgroup만 건드린다. 손으로 띄웠거나 옛 `run` 자동 시작이 남긴 서버를 감독 것으로 잘못 보면 다음처럼 된다.
  - `stop`: 단위만 멈춘다. 15초 뒤 「뒤에도 서버가 응답합니다」로 종료 1이고, squatter는 그대로다. origin/main에서는 검증된 SIGTERM으로 멈췄으니 **회귀**다.
  - `restart`: 단위를 다시 띄우지만 squatter가 포트를 쥐고 있어 새 pid가 안 나온다. 120초 기다린 뒤 실패한다.
  - 시험이 이것을 못 잡은 까닭: 가짜 systemctl(`supervise.js`)이 상태 파일의 pid를 아무것이나 죽인다. 진짜 systemd 동작이 아니다.
  - 깔리는 순간(①): lucy·hanulchoi(사용자 systemd)에 옛 자동 시작이 남긴 서버가 있으면, 깔린 뒤 첫 `stop`이 이렇게 된다.
- 근거(재현, 3649858 사본 — systemctl을 「단위만 건드림」으로 바꾼 가짜, 손으로 띄운 서버):
  ```
  # stop status=1 stderr="[teamclaude] systemctl --user stop teamclaude 뒤에도 서버가 응답합니다\n" squatter alive=true log="systemctl --user stop teamclaude\n"
  ```
- 고치는 방향: `systemctl --user show -p MainPID --value <풀>`로 받은 MainPID에서 `descendsFrom(pid, mainPid)`를 본다(맥의 `owns`와 같은 꼴). 그러면 1번 수정과 같은 길(squatter는 검증된 신호로 멈추고 감독을 기다림)을 탄다. 가짜 systemctl은 자기가 띄운 pid만 멈추게 고친다.

### [중간] 3. 감독의 codex 끝 이벤트 추적기 변경(3649858)에 시험이 없고, data만 있는 끝 이벤트를 더는 알아보지 못한다
- 파일:줄: `src/index.js:1274-1276`(`Object.assign(new SseFramer(), { passthrough: true })`), `src/sse.js` `_scanRaw`.
- 무엇이 틀렸나:
  - 커밋은 `src/index.js` 한 파일, 5줄뿐이다. 지시문 「고치기 전 실패하는 시험 먼저(항목마다)」를 어겼다.
  - passthrough 모드의 raw 스캔은 `event:` 줄과 `[DONE]`만 본다. 프레임 모드가 알아보던 data만 있는 `{"type":"response.completed"}`(`test/sse.test.js:55`가 일부러 끝으로 고정한 꼴)를 놓친다.
  - 그러면 끝까지 받은 스트림에도 `storeCodexRecoveryReceipt`가 남는다(30초짜리 영수증).
  - Codex 백엔드는 지금 `event:` 줄을 보내므로 실사용 영향은 작다고 본다. 다만 이것은 외부 동작 가정(④)이고 시험이 덮지 않는다.
- 근거:
  ```
  framed sawTerminal true | passthrough sawTerminal false
  ```
  (`event: response.created …\n\ndata: {"type":"response.completed","response":{}}\n\n`을 두 모드에 넣은 결과)
- 고치는 방향: 지휘 결정대로 aux 예약·해제(`reserveBytes`/`releaseBytes`)를 넘긴 일반 SseFramer를 쓴다. 아니면 raw 스캔에 data만 있는 `"type":"response.(completed|failed|incomplete)"` 꼴을 더한다. 둘 중 무엇이든 시험 한 개를 단다(감독 경유 codex 스트림이 data만 있는 끝으로 끝나면 영수증이 없음).

### [낮음] 4. hc 없이 launchd가 서버를 바로 돌리는 구성은 `restart`가 여전히 감독과 경주한다
- 파일:줄: `src/platform.js` `supervisorOf` 맥 갈래(`owns`가 hc 터미널만 봄).
- 무엇이 틀렸나:
  - 문서에 있는 구성: `docs/install/INSTALL-ALL.md:308`(hc 없는 맥), `docs/install/SETUP.md:147`, `docs/install/APP-INSTALL.md:18`(`kr.selvi.teamproxy.<풀>`).
  - 이 구성에서 `serviceStart`는 라벨을 보고 기다린다(맞다). 그런데 `restart`는 `owns`가 false라 전경 `serverCommand()`로 가서 launchd KeepAlive와 포트를 다툰다.
  - `~/.claude/docs/proxies.md`·`machines.md` 기록상 12대는 모두 `teamproxy-hc-server`라 지금 걸리는 기계는 없다. 그래서 낮음이다.
- 고치는 방향: `launchctl list`의 작업 pid가 포트 주인(또는 그 조상)이면 `owns`를 true로 본다. 재시작은 `launchctl kickstart -k gui/<uid>/<라벨>`로 한다.

### [낮음] 5. 연결 복구 안의 자동 시작이 복구 시한을 최대 120초 넘길 수 있다
- 파일:줄: `src/index.js` `ensureProxyRunning`의 `maxWaitMs = Math.max(maxWaitMs, RESTART_TIMEOUT_MS)`. `waitForClaudeProxyRecovery`가 `deadline - now`를 넘기는데, 감독이 있으면 그 값보다 커진다.
- 고치는 방향: 복구에서 부를 때는 `Math.min(…, deadline - now)`로 자른다.

### [낮음] 6. `lsof`가 없을 때 `stop`·`restart`가 거절되는 지적(원 지시문 [낮음])은 코드에 손대지 않았다
- 커밋 8개에 해당 변경이 없다. systemd 갈래가 생겨 리눅스는 이 길을 덜 타므로 「고치지 않음」도 타당하다. 다만 레인 보고 파일이 이 기계에 없어 근거를 적었는지 확인하지 못했다(지휘가 레인 보고에서 확인).

## 확인함 (지적 없음)

- **감독 찾기 한 곳으로**: `restartMethod`·`launchdLabel`이 `src/platform.js` `supervisorOf`로 옮겨졌다. `update.js`·`index.js`(`exitThroughService`·`ensureProxyRunning`)가 모두 그것을 쓴다. 새 설정 키·스위치는 없다.
- **순환 import**: `platform.js` ↔ `update.js`. `updateCommand`는 함수 선언(호이스팅)이고 `RESTART_TIMEOUT_MS`는 호출 때만 읽혀 평가 순서 문제가 없다. 시험 138건이 통과했다.
- **라벨 무늬**: `com.hyeongsu.`·`com.local.`·`com.cineraria.<풀>`·mini-m1 `com.teamclaude.server`(+`teamproxy-hc-server teamclaude` 프로세스)를 시험이 덮는다(test:210).
- **`stop` under launchd**: 거절하고 `launchctl bootout gui/<uid>/<라벨>`을 안내한다. 서버는 그대로 둔다(test:237).
- **SIGHUP 감독 정리 종료**(test:353). **TUI 모드 SIGTERM**: `tui.stop()`과 스냅샷(test:384). `exit` 처리기의 `tui.stop()`으로 예외 종료 때도 화면을 복원한다. `cursor-openai.js` 주석만 맞췄다(동작은 `listenerCount===1`로 이미 맞음).
- **quiesce**: 맨 `stop`/`restart`(`stopRunningServer`)와 감독 경유(`unixLifecycle`) 둘 다 먼저 비운다. 드레인은 15초 임대라 실패 경로에서도 스스로 풀린다(`deploymentDrainLeaseMs`).
- **update 재시작 확인**: 새 서버가 감독 것이 아니면 실패로 본다(`p.method.owns(fresh.pid)`, update.test.js 두 시험).
- **감독 신원(ppid)**: 부모가 죽고 subreaper로 넘어간 경우도 같은 서버로 본다(test:407).
- **CLI**: `--version`·`-v`, 모르는 옵션은 종료 1이고 서버를 띄우지 않는다. `server|stop|restart|env --json`은 종료 2다. 저장소 안에서 그 꼴로 부르는 곳은 없다(grep). 맥 sh 래퍼와 win32 `wrapperArgs`는 플래그로 시작하면 `run`/launcher로 보내므로 래퍼 사용자는 영향이 없다.
- **안내 문구**: 계정 0개 안내가 풀 이름을 쓴다. 빈 `proxy.apiKey`는 스택 대신 한 줄과 고치는 법을 찍는다. 짧은 API 키는 1/3까지만 보인다. 중첩 실행 문구가 상속된 표식을 원인으로 밝힌다(지시문이 허용한 최소 수정).
- **요청 대상 검증**: 감독 listener 맨 앞에서 `isOriginFormTarget`(server.js에서 내보낸 한 벌)으로 400을 준다. `apiCommand`도 같은 함수를 쓴다. `OPTIONS *`·`GET *x/` 뒤에도 계정이 active인 것을 test:481이 덮는다.
- **문서**: CLAUDE.md는 해당 문장만, README는 restart 두 곳만 고쳤다(단 README 새 문장은 지적 1과 어긋남).

## 운영 상태 넷

- ① 깔리는 순간 이미 쌓인 상태: **지적**(1·2). squatter가 있는 기계에서 macOS `restart`는 squatter를 잇고, Linux `stop`·`restart`는 실패한다. 낡은 상태 파일·끝난 hc 터미널은 `owns`가 매번 `hc get`으로 새로 읽어 문제없음(확인함, 실제 기계 호출).
- ② 같은 길 두 번째: 확인함. `restart`를 거듭해도 매번 새 hc 터미널 pid를 다시 읽어 `owns`가 맞고, 1분 바퀴처럼 상태를 쥐는 곳이 없다.
- ③ 순서가 반대(감독보다 `run`이 먼저): 확인함. launchd 쉬는 중의 `run`은 기다리기만 한다(test:249). systemd 쉬는 중은 `systemctl --user start` 뒤 기다린다(test:265). update에서 감독 밖 서버가 먼저 뜨면 실패로 본다(update.test.js).
- ④ 외부 동작 가정: hc JSON의 `state`·`pid`·`foreground.pid`는 이 기계의 실제 `hc get teamclaude-proxy --json`으로 확인했다. `launchctl list`의 `-` pid는 macOS 표준 꼴이다. systemd stop/restart가 자기 cgroup만 건드린다는 점을 코드가 가정하지 않아 생긴 것이 지적 2다. Codex 백엔드가 `event:` 줄을 보낸다는 가정은 시험이 덮지 않는다(지적 3).

## 범위 밖 수정

- `src/cursor-openai.js`: 주석만 고쳤다(TUI SIGTERM 수정으로 틀린 말이 된 문장). 지시문 「TUI SIGTERM … cursor-openai.js 가정도 함께 고쳐야 함」에 따른 것이라 범위 안이다.
- 참고(이 레인 범위 밖): worker 시작 배너의 `teamcodex run`·`teamcodex env`는 Claude 풀에서도 고정 문구로 남아 있다(재현 출력에 보임). 앞부터 있던 것이다.
