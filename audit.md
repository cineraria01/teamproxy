# 감사 atpjfj7-sxna0b — tp-remote-client-pools @ fc88f1e6fc7f013e1ca48e8f7e45e7037b97f4f6 (1차, 읽기 전용)

판정: 높음 0 · 중간 2 · 낮음 2

## 돌려 본 것
- 바뀐 범위 시험: `node --test --import ./test/helpers/orphan-guard.js test/remote-client-pools.test.js test/remote-client.test.js test/remote.test.js test/priority-order-truth.test.js` → tests 74 / pass 73 / fail 0 / skipped 1(Windows 전용 `teamclaude.cmd` 시험).
- `python3 test/hud/test_lifecycle.py` → 모두 PASS(codex·agy·grok 클라이언트 모드 하단 줄 생략 포함).
- `npx eslint@10.15.0 src/index.js src/remote-client.js test/remote-client-pools.test.js` → 통과.
- 새 시험이 옛 코드에서 실패하는지: `git archive origin/main`으로 꺼낸 임시 사본에 새 시험 파일을 넣어 돌림. 그대로는 `startRemoteRelay` 가져오기 실패로 파일 전체 실패, 가져오기를 빼고 돌리면 13개 시험 **모두 실패**(pass 0 / fail 13). 시험이 새 동작을 실제로 잡는다.
- 재현: 클라이언트 모드 codex 설정(`provider: codex`, `client` 있음)에서 `node src/index.js codex server` → 「teamcodex server: 이 기계는 원격 풀 클라이언트…라 여기서 할 수 없습니다」, **exit=1**.
- 이 기계의 상주 서버(읽기만): `launchctl list` → `com.cineraria.teamclaude|teamcodex|teamagy|teamgrok|teambuild`, teamcodex plist는 `KeepAlive => true`, `ProgramArguments = teamproxy-hc-server teamcodex`.
- 띄운 재현 프로세스는 모두 `timeout`으로 감쌌고 끝난 뒤 남은 것 없음을 `pgrep`으로 확인(남은 node는 이 기계의 설치된 풀 서버와 레인 자신의 세션뿐).

## 자체 점검(precheck) 대조
- 적힌 호출자 목록(`formatRemoteStatus`·`clientCommand`·`remoteUseCommand`·`badSavedToken`·`remoteCommand`의 `cli.replace` 한 곳·`remote_client()` 한 곳)은 코드와 맞다.
- 「`scripts/install-win.mjs:370`은 claude만 클라이언트로 봐 재시작 반복 가능 → 지휘에 보고」는 사실이다(아래 중간 2). 다만 한 줄 수정이고 이 레인이 연 길이라 「작업 중 찾은 버그」 규칙상 같은 레인에서 고칠 크기다.
- 빠진 것: macOS·Linux 상주 감독(launchd KeepAlive·systemd)도 같은 재시작 반복에 걸린다는 점(아래 중간 1).

## 지적

### 중간 1 — 상주 감독이 있는 기계에서 클라이언트 모드를 켜면 `server` 거절로 끝없이 다시 뜬다
- 자리: `src/remote-client.js:453`(`remoteUseCommand`, 로컬 계정만 보고 로컬 서버·감독은 안 봄), 문서 `docs/install/INSTALL-ALL.md` §9-4 새 단락.
- 무엇이: 이 기능의 대상은 「모든 워커 기계」인데, 그 기계들은 풀 다섯 개를 launchd(KeepAlive)·systemd·Windows 작업으로 상주시킨다(이 기계에서 확인). 계정을 다 지우고 `teamcodex remote use`를 하면 지금 도는 서버는 그대로 살다가, 다음 재시작·재부팅 때 `teamcodex server`가 클라이언트 모드라 거절되고 **exit 1**(재현함) → launchd가 KeepAlive로 10초마다 다시 띄움을 끝없이 반복한다. 클라이언트 모드에서는 `teamcodex stop`·`restart`·`update`도 거절·원격 reload로 바뀌어 CLI로는 상주 서버를 끌 길도 없다. 문서에도 「먼저 상주 서버를 내려라」가 없다.
- 근거: 위 재현(exit=1), `launchctl list`·plist(KeepAlive true). Claude 풀에도 같은 구멍이 있었지만(옛 동작), 이번 확장으로 상주 서버가 있는 기계가 주 대상이 됐다. 이 장면을 덮는 시험 없음.
- 고치는 방향: `remote use`(켜기)에서 그 풀의 감독(`src/platform.js` `supervisorOf`)이나 도는 서버(`findRunningServer`)가 있으면 저장하지 않고 거절하며 내리는 한 줄(`launchctl bootout gui/$UID/<label>` · `systemctl --user disable --now <pool>` · `schtasks /Change /Disable`)을 보여 준다. §9-4에 그 단계를 적고, 시험 하나(감독 있음 → 거절·저장 안 함).

### 중간 2 — Windows 설치기가 codex·agy·grok 클라이언트 설정에도 서버 작업을 건다
- 자리: `scripts/install-win.mjs:370` (`const client = pool === 'claude' && !remote && existing?.client;`)
- 무엇이: 이 레인 전에는 codex·agy·grok 설정에 `client`가 있을 수 없었다. 이제 생기므로, 그 설정이 있는 Windows PC에서 설치기를 다시 돌리면 `team<pool>` 예약 작업을 만들고, 그 작업의 `server`는 클라이언트 모드라 exit 1 → RestartOnFailure 1분 × 9999 반복.
- 근거: 코드(370·402행 — claude만 「서버·작업을 만들지 않았습니다」 분기), 위 `server` exit 1 재현. precheck도 같은 내용을 적었으나 고치지 않았다.
- 고치는 방향: `CLIENT_POOLS`(src/remote-client.js)를 가져와 `const client = CLIENT_POOLS[pool] && !remote && existing?.client;`, 403행 안내의 `teamclaude`를 그 풀의 cli로. `test/install-win.test.js`에 codex 클라이언트 설정 → 작업 안 만듦 시험 하나.

### 낮음 1 — 터미널 Ctrl-C가 자식에게 두 번 간다
- 자리: `src/index.js:3613` (`spawnForwardingSignals`)
- 무엇이: 터미널의 Ctrl-C는 전경 프로세스 묶음 전체(부모 node와 자식 CLI)에 SIGINT를 보낸다. 부모가 받은 SIGINT를 다시 `child.kill('SIGINT')`로 넘기니 자식은 두 번 받는다. 대화형 TUI(raw 모드)는 상관없지만, `codex exec`·`agy -p` 같은 비대화형에서 「두 번째 SIGINT = 즉시 종료」로 다루는 CLI는 정리 없이 끝날 수 있다.
- 고치는 방향: SIGINT는 부모에서 아무것도 안 하는 처리기로 삼키기만 하고(자식은 터미널에서 직접 받음), SIGTERM·SIGHUP만 넘긴다.

### 낮음 2 — `teamclaude codex …`(Claude 설정 고정 경로)가 이제 Claude 원격 주소로 codex 중계를 연다
- 자리: `src/index.js:288` (`CURRENT_POOL`이 env로 codex인데 `clientOf(onDisk)`는 teamclaude.json의 Claude `client`)
- 무엇이: 옛 판은 `!isCodexMode(onDisk)`라 이 경로에서 클라이언트 모드를 안 탔다. 지금은 Claude 클라이언트 설정이 있는 기계에서 `teamclaude codex run`이 Codex 요청을 Claude 풀(:8456)로 보낸다. CLAUDE.md가 쓰지 말라고 한 경로라 낮음.
- 고치는 방향: `REMOTE_CLIENT`를 설정의 provider(없으면 anthropic)가 `CLIENT_POOLS[CURRENT_POOL].provider`와 같을 때만 켠다.

## 운영 상태 네 가지
- ① 이미 쌓인 상태: **지적(중간 1·2)** — 상주 감독이 있는 기계. 로컬 계정이 남은 설정은 `remote use`가 거절(시험 `… local accounts refused`)함을 확인함.
- ② 두 번째 실행: 확인함 — 중계는 실행마다 임의 포트로 새로 열고 자식이 끝나면 닫는다(시험이 포트 닫힘을 접속 거부로 확인). `remote use` 두 번은 같은 칸 덮어쓰기, `--off`는 `client`만 지우고 `provider`는 남김(시험).
- ③ 순서 반대: 확인함 — 풀 기계가 `remote on` 전이면 `remote use`의 확인 호출이 403으로 저장 안 함(기존 `failureLine`), `--no-check`로 먼저 저장했으면 `run` 때 403이 중계를 그대로 통과해 CLI 오류로 보인다(토큰 없이).
- ④ 바깥 가정: 확인함 — 풀 기계 감독은 serve 요청의 토큰을 `presentedKeys`(x-api-key 포함)로 보고 지운 뒤 worker로 넘긴다(`src/remote.js:84` `remoteVerdict`, `src/index.js:686-689`, 기존 시험 `remote requests reach the upstream without the token…`이 x-api-key로 덮음 — 풀 종류와 무관한 코드). Codex는 `supports_websockets = false`라 Upgrade가 없어 중계에 upgrade 처리가 없어도 된다. 실제 CLI가 그 환경변수·`-c`를 읽는다는 것은 precheck가 실제 바이너리 문자열로 봤다. 실제 tailscale serve·실제 원격 풀을 거친 실측은 레인도 감사도 하지 않음.

## 확인했고 문제없던 것
- 토큰: 중계 오류 본문은 `e.code`만, 자식 env는 `buildAgyRunEnv`/`buildGrokRunEnv`/codex 복사본에 토큰 없음, argv에는 루프백 주소만(시험이 env·argv·stdout·stderr를 검사).
- 중계: hop-by-hop·`Connection` 나열 헤더·클라이언트 `authorization`/`x-api-key` 제거, `host`를 원격으로, 리다이렉트 안 따름(http.request), 시간 제한 없음(`requestTimeout = 0`), 클라이언트가 끊으면 `up.destroy()`, `//` 대상 400.
- `remoteCommand`의 `cli.replace` → `currentPoolKey`: teamclaude·teamcodex·teamagy·teamgrok·teamcursor(옛 이름)는 같은 결과, teambuild만 'build' → 'cursor'로 고쳐짐(시험 `:8460, never :undefined`).
- Claude 9칸 표·기존 `test/remote-client.test.js` 21개 그대로 통과(하위 호환).
- 로컬 codex run과 같은 인자 순서(`[yolo, --no-daemon, -c …, 사용자 인자]`)와 `assertSafeCodexArgs` 선검사.

```hc-findings
중간	src/remote-client.js:453	상주 감독(launchd KeepAlive·systemd·작업) 있는 기계에서 클라이언트 모드를 켜면 server 거절(exit 1)로 끝없이 재시작 — 거절·안내·시험 없음
중간	scripts/install-win.mjs:370	Windows 설치기가 codex·agy·grok 클라이언트 설정에도 서버 작업을 걸어 1분마다 재시작 반복
낮음	src/index.js:3613	spawnForwardingSignals가 터미널 SIGINT를 다시 넘겨 자식이 Ctrl-C를 두 번 받음
낮음	src/index.js:288	teamclaude codex 경로가 Claude 원격 client로 codex 중계를 엶(provider 대조 없음)
```
