# 감사 atp8jhf-nj9amv — tp-fix-lifecycle @ 5c48089c6c187ecd6b7094817e23884210f381c7 (2차)

- 범위: `git diff origin/main...5c48089`(커밋 11개). 2차 집중 범위는 `git diff 3649858..5c48089`(커밋 3개: e1a6cb2·b6bee69·5c48089, 6파일 +168/−35)다.
- 읽은 것: 원 지시문 `~/.local/share/hc-fill/runs/tp-fix-lifecycle-run.md`(끝까지), 앞 보고서 `audit-atp8im6-og195j.md`, `src/platform.js` 전체, `src/index.js`의 감독 릴레이(1240~1340)·`ensureProxyRunning`·`waitForClaudeProxyRecovery`·`stopRunningServer`·`exitThroughService`, `src/sse.js` `SseFramer`(push·releaseForwarded·dispose).
- 감사자: Opus 5.5 (claude-opus-5-5), 읽기 전용. 작업 트리는 바꾸지 않았다. 재현은 `mktemp -d` 사본에서만 했다.
- 판정: **높음 0 · 중간 0 · 낮음 3**

## 돌려 본 것

- 바뀐 범위 시험: `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE -u HC_TERMINAL_ID node --test test/lifecycle-supervisor.test.js test/update.test.js test/server-supervisor.test.js test/server-shutdown.test.js test/run-env.test.js test/sse.test.js test/cursor-openai.test.js` → **tests 149 · pass 149 · fail 0**.
- lint: `npx eslint src/index.js src/platform.js src/update.js test/lifecycle-supervisor.test.js test/update.test.js` → rc=0.
- 옛 코드 실패 확인: `git archive 3649858` 사본에 새 `test/lifecycle-supervisor.test.js`를 넣고 2차에서 새로 생긴 시험 4개만 돌렸다. 결과는 **pass 0 · fail 4**였다.
  - `restart with launchd loaded and a server outside it on the port …`
  - `a live hc terminal whose process is not the server on the port: restart stops that server …`
  - `systemd: a server beside the unit is stopped by stop and replaced by the unit's on restart`
  - `a Codex stream through the supervisor that ends with a data-only response.completed leaves no recovery receipt`
- Node 동작 확인(④): 정상으로 끝난 keep-alive 응답의 `'close'` 시점에 `res.destroyed=true`, `writableEnded=true`였다(Node v26.13.0). 그래서 추적기 `dispose()` 뒤에 `!res.destroyed` 가드가 추가 예약을 막는다.
- 재현이 띄운 프로세스: `pgrep -fl tmp.X3zKJqxNAm` 결과 없음.

## 앞 지적 처리 확인

| 앞 지적 | 결과 | 근거 |
|---|---|---|
| 중간 1: 감독이 있는데 squatter가 있으면 `restart`가 전경에서 서버를 돌림 | **고침** | `unixLifecycle`이 `owns`=false이면 `stopOutside()`(= 검증·quiesce가 있는 `stopRunningServer`)로 squatter만 끈다. 그 뒤 `oldPid=null`이므로 launchd는 `cmd=null`이 되어 감독이 띄우기를 기다리고, systemd는 `systemctl --user start`를 부른다. 시험 220이 「감독 서버가 포트를 쥐고 restart 명령 pid는 포트 주인이 아님, `hc kill` 없음」으로 바뀌었다. README 문장도 맞췄다. |
| 중간 2: systemd `owns`가 언제나 true | **고침** | `systemctl --user show -p MainPID --value <풀>` 아래(`descendsFrom`)만 단위의 서버로 본다. 가짜 systemctl은 자기가 띄운 pid(`FAKE_LOG.main`)만 멈춘다. 그래서 진짜 systemd처럼 「단위 옆 서버는 건드리지 않음」을 흉내 낸다. 새 시험이 stop·restart 둘 다 덮는다. |
| 중간 3: 감독 codex 추적기 — 시험 없음, data만 있는 끝 이벤트를 놓침 | **고침** | 지휘 결정대로 프레임 모드 `SseFramer`에 `reserveBytes`/`releaseBytes`를 감독 `activeBufferedRequestBytes` 예산으로 넘겼다. `push` 뒤 `releaseForwarded`를 부르고, `res` close 때 `dispose`한다. 재시도 때는 앞 추적기를 `dispose`한다. 시험은 끝까지 받은 스트림이 404(영수증 없음), 잘린 스트림이 200이다. 예약 장부를 손으로 따라가 봤다(아래 「확인함」). |
| 낮음 4: hc 없이 launchd가 서버를 바로 돌리는 구성 | 고치지 않음 | 아래 낮음 1로 남긴다. |
| 낮음 5: 연결 복구의 자동 시작이 시한을 넘김 | **고침** | `maxWaitMs`의 기본값을 `null`로 바꿨다(감독 있음 120 s, 없음 15 s). 숫자를 넘기면 상한으로 쓰고 늘리지 않는다. 복구는 `deadline - now`를 넘긴다. agy·grok·cursor `run`은 `null`을 넘긴다. |
| 낮음 6: `lsof` 없을 때 거절 | 고치지 않음 | 아래 낮음 2로 남긴다. |
| 참고: worker 배너의 `teamcodex run/env` 고정 문구 | **고침**(5c48089) | Claude 풀 갈래만 `${cliName(config)}`로 바꿨다. |

## 지적

### [낮음] 1. hc 없이 launchd가 서버를 바로 돌리는 맥에서는 `restart`가 그 서버를 squatter로 보고 끈 뒤 launchd를 기다린다
- 파일:줄: `src/platform.js:83-104`(`supervisorOf` 맥 갈래의 `owns`는 hc 터미널만 본다), `src/platform.js:124-138`.
- 무엇이 틀렸나: 1차 낮음 4는 「전경에서 serverCommand와 경주」였다. 2차 수정 뒤에는 이렇게 된다.
  - launchd가 직접 돌리는 서버는 `owns`가 false다. 그래서 `stopOutside`가 그 서버를 끈다.
  - 그 뒤 launchd KeepAlive가 다시 띄운다. 결과적으로는 재시작이 되고, 전경 서버도 생기지 않는다.
  - 다만 끄는 데 쓰는 신호가 감독 명령이 아니라 직접 SIGTERM이고, 출력이 「launchd … 밖에서 돌던 서버를 껐습니다」라고 잘못 말한다.
- 근거: 코드 경로. 문서에 이 구성이 있다(`docs/install/INSTALL-ALL.md:308`, `docs/install/APP-INSTALL.md:18`). 그러나 12대 기록상 모두 `teamproxy-hc-server`라 지금 걸리는 기계는 없다.
- 고치는 방향: `launchctl list`의 작업 pid가 포트 주인이거나 그 조상이면 `owns`를 true로 보고, `launchctl kickstart -k gui/<uid>/<라벨>`로 다시 띄운다.

### [낮음] 2. `lsof`가 없으면 `stop`·`restart`가 거절된다(원 지시문 [낮음]) — 손대지 않았다
- 파일:줄: `src/index.js` `stopRunningServer`의 `lifecycleVerified` 갈래. 이제는 `exitThroughService`의 `stopOutside`도 같은 이유로 실패 문구를 돌려준다.
- 근거: 커밋 11개에 해당 변경이 없다. systemd 갈래가 생겨 리눅스는 이 길을 덜 탄다. 다만 단위 옆 서버를 끄는 길은 여전히 `lsof`에 기댄다. 안전 쪽 실패(신호를 보내지 않음)라 낮음이다. 레인 보고 파일이 이 기계에 없어 「고치지 않음」의 근거를 적었는지는 확인하지 못했다.

### [낮음] 3. 감독 예산이 꽉 차면 codex 추적기가 프레임을 버려 끝까지 받은 스트림에도 영수증이 남을 수 있다
- 파일:줄: `src/index.js:1276-1296`(추적기 예약 함수), `src/sse.js:162-168`(남은 부분 예약에 실패하면 `pending`과 `out`을 스캔하지 않고 `null`).
- 무엇이 틀렸나: `reserveBytes`가 거절되면 `push`는 `null`을 돌려준다. 그 청크(남은 부분을 예약하지 못한 경우는 이미 끝난 프레임 `out`까지)가 `_scanFrames`에 닿지 않는다. 거기에 `response.completed`가 있으면 `sawTerminal`이 false로 남아 30초 영수증이 저장된다. 응답 바이트 자체에는 영향이 없다(추적기는 따로 돌고, 감독은 `chunk`를 그대로 보낸다).
- 근거: 코드 경로만 확인했다. 감독 예산이 꽉 찬 상태는 새 요청도 503으로 거절되는 과부하 상태라 드물다.
- 고치는 방향: 예약에 실패하면 추적기를 raw 스캔(`passthrough`, 예약 없이)으로 내려 끝 이벤트 판정만은 잇게 한다. 또는 그대로 두고 주석으로 한계를 적는다.

## 확인함 (지적 없음)

- **예약 장부**: `SseFramer.push`를 경우마다 따라갔다.
  - 빈 `pending` + 경계가 있는 청크(C, 남은 부분 R): `reserved=C+R`, `forwarded=C`. `releaseForwarded(C−R)`가 C를 풀어 `reserved=R`이 된다.
  - 다음 청크: `combined`를 잡고 앞 몫을 푼 뒤 같은 꼴이다.
  - 4 MiB 넘는 프레임의 passthrough 전환: `forwarded = out.length = reserved`라 0으로 돌아간다.
  - 예약 실패 갈래는 모두 `null`을 돌려주므로 `releaseForwarded`가 불리지 않는다. 그래서 `reservation underflow` 예외(감독의 data 처리기 안에서 던지면 잡히지 않음)가 나는 길을 찾지 못했다.
  - `dispose`는 두 번 불려도 안전하다(재시도 때와 close 때 각각 한 번).
- **squatter 수정이 새로 연 길**:
  - launchd `stop` + squatter: squatter를 끄고 「launchd가 곧 자기 서버를 띄웁니다. 끄려면 …」을 출력한 뒤 종료 0이다. squatter가 없을 때는 앞과 같이 거절(종료 1)한다.
  - systemd `stop` + squatter: squatter를 끈 뒤 `systemctl --user stop`을 부르고 서버가 내려가기를 기다린다.
  - `stopOutside`가 실패하면(검증 불가·EPERM) 그 문구를 돌려주고 감독 명령을 부르지 않는다.
  - `stopRunningServer`는 `serviceLifecycle`을 다시 부르지 않으므로 되부름이 없다.
- **update와의 일관성**: systemd `owns`가 바뀌어 단위 옆 서버가 있는 리눅스의 `update`는 이제 맥처럼 `no_restart_method`로 안내한다(전에는 120 s 뒤 실패). `restartAndVerify`의 `owns(fresh.pid)`는 MainPID를 그때그때 새로 읽는다.
- **`ensureProxyRunning` 호출부 5곳**: `grep -n 'ensureProxyRunning(' src/*.js`로 모두 봤다. Claude `run`은 기본값, 복구는 숫자, agy·grok·cursor는 `null`을 넘긴다. 감독이 없을 때의 동작은 전과 같다(15 s, 복구는 `deadline − now`).
- **문서**: CLAUDE.md는 「Server lifecycle」의 해당 문장과 platform 줄(MainPID)만, README는 restart 단락의 한 문장만 고쳤다.

## 운영 상태 넷

- ① 깔리는 순간 이미 쌓인 상태: 확인함. 11-28 사고 상태(launchd 작업은 실려 있고 squatter가 포트를 쥠)에서 `restart`는 squatter만 끄고 launchd 서버를 기다린다. 시험 두 개가 덮는다. 리눅스에 옛 자동 시작이 남긴 서버도 MainPID 판정으로 「단위 옆」으로 잡힌다(시험이 덮음). 낡은 상태 파일은 `findRunningServer`가 정리하고, `owns`는 매번 `hc get`·`systemctl show`로 새로 읽는다.
- ② 같은 길 두 번째: 확인함. squatter를 끈 뒤의 두 번째 `restart`는 `owns`=true 갈래(감독 명령)를 탄다. 상태를 쥐는 곳이 없다.
- ③ 순서가 반대: 확인함. launchd가 먼저 다시 띄우려 하면 squatter 때문에 rc=1로 끝나고 10초 뒤 다시 시도한다. squatter가 꺼진 다음 시도가 이긴다(`startMs` 120 s 안). 감독보다 `run`이 먼저면 기다리기만 한다(1차에서 확인한 시험 249·265).
- ④ 외부 동작 가정:
  - `systemctl show -p MainPID --value`는 실행 중이 아닌 단위에 `0`을 돌려준다. 이것은 systemd의 표준 동작이고, 코드도 `main > 1`로 막는다. 리눅스 기계(lucy·hanulchoi)의 실제 단위 ExecStart 꼴은 이 기계에서 닿지 않아 보지 못했다. 래퍼 셸이 있어도 `descendsFrom`(8 hop)이 덮는다.
  - `res.destroyed` close 뒤 true는 Node 26에서 실측했다.
  - Codex 백엔드가 data만 있는 끝 이벤트를 보낼 경우는 이제 시험이 덮는다.

## 범위 밖 수정

- 2차 커밋 셋은 지시문 「파일:」(src/index.js·src/platform.js·README.md)과 그 시험, CLAUDE.md 해당 문장만 고쳤다. 범위 밖 수정은 없다.
