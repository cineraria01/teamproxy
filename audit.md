# 감사 atp8ma6-nnk7m5 — tp-fix-remote-win @ d1cbcd6174c311da6a58e64d3eddc2edbeca2455 (chw-wsl, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 2**

범위: `git diff origin/main...d1cbcd6`의 커밋 7개(053909e 준비 시험 → 540614c serve 위조 → 27137cd 링크 → 5e24a65 --json → 8f8c9a3 name·409 → 5905bee schtasks /End → d1cbcd6 .cmd 종료 코드), 파일 12개.
모델·effort: Opus 5.5 · 지시문이 정한 값.

## 돌린 것
- 대상 시험: `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test test/remote.test.js test/remote-client.test.js test/win32.test.js test/install-win.test.js test/win32-update.test.js`
  → tests 59 · pass 58 · fail 0 · skipped 1(`teamclaude.cmd on Windows …` cmd.exe 전용)
- lint: `npx --yes eslint@10.15.0` 바뀐 소스·시험 10개 → 오류 0
- 새 시험이 고치기 전 코드에서 실패하는지: `git archive origin/main`을 `mktemp -d`(…/tmp.9nd11qHgJ4)에 풀고 HEAD의 시험 네 파일만 넣어 돌림 → **10개 실패**(serve 위조, 클라이언트 --json, name·409(클라이언트·HUD), 링크 ~/.claude.json, taskLifecycle /End 실패, quiesce release, teamclaude.cmd 정규식, install-win 래퍼 줄). 새 시험 모두 옛 코드에서 실제로 잡는다.
- 저장소 전체 검증은 돌리지 않음(환경 규칙). 띄운 상주 프로세스 없음(`pgrep -fl '/home/ciner/src/teamproxy.wt/tp-fix-remote-win/'` → 내 셸만).

## 지적

### [낮음] 클라이언트 모드 `--json`은 겉봉투만 로컬 계약과 같고 내용 필드는 다르다
- 위치: src/remote-client.js:183-184(status·accounts), 194-195(reload·restart), CLAUDE.md의 「as for a local pool」 문장
- 무엇이: docs/install/APP-INSTALL.md:93-100의 계약은 계정 항목이 `type`·`plan`·`usable`·`fiveHour`/`sevenDay`(`{usedPct,resetsAt}`)·`quotaUpdatedAt`…이고 `status --json`에 `port`·`pid`·`currentAccount`·`usableCount`·`totalCount`·`switchThreshold`가 있다(src/index.js:2951-2966, src/app-json.js:33-70 `accountViews`). 클라이언트 모드는 `/teamproxy/status`의 원소(`session`·`weekly`·`fable`·`state`·`tag`, src/remote.js:136-155)를 그대로 싣고 위 status 필드가 없다. 또 원격에 못 닿으면 `{ok:false,error:'remote_error'}`(로컬은 서버가 없어도 `running:false`로 ok), `restart --json`은 로컬이 exit 2(「has no --json output」, src/index.js:298-300)인데 여기서는 `{ok:true,…}` exit 0.
- 근거: 코드 대조. 앱이 클라이언트 모드 기계에서 `--json`을 실제로 부르는지는 원 감사도 「미확인」 — 그래서 낮음. 지휘 지시의 고치는 안(`{ok:true, running:true, remote, accounts}`)은 그대로 지켰다.
- 고치는 방향: 앱이 쓰게 되면 원격 원소를 `accountViews`와 같은 이름으로 옮기는 변환 하나(`fiveHour` ← `session` 등)와 status 필드 채움, `restart --json`은 로컬처럼 거절. 그 전까지는 CLAUDE.md 문장을 「envelope as for a local pool; account items are the remote surface's」로 좁히면 충분.

### [낮음] 이미 깔린 Windows 래퍼는 이 고침을 받지 못한다(재설치 전까지 종료 코드 0)
- 위치: scripts/install-win.mjs:59(`team<풀>.cmd`), :76(`-server.cmd`) — 설치기가 **만드는** 파일
- 무엇이: `scripts/win32/teamclaude.cmd`는 저장소 파일이라 `update`(git merge)로 바로 바뀌지만, `%USERPROFILE%\.local\bin\team<풀>.cmd`와 `%LOCALAPPDATA%\teamproxy\team<풀>-server.cmd`는 설치기만 쓴다. `src/win32-update.js`는 이 둘을 다시 만들지 않는다(`grep wrapperCmd\|serverCmd src/` → 0건). 그래서 이미 깐 Windows 기계는 `scripts/install-win.mjs`를 다시 돌릴 때까지 `team<풀>` 실패를 0으로 읽는다(점검 ①: 깔리는 순간의 기존 상태). 문서(docs/install/INSTALL-WINDOWS.md)·보고에 재설치 안내가 없다.
- 고치는 방향: INSTALL-WINDOWS.md에 「2026-11-29 이전 설치는 install-win.mjs 한 번 더」 한 줄, 또는 지휘 판단으로 win32-update가 표식 있는 래퍼를 다시 쓰게(이 레인 범위 밖일 수 있음).

## 확인함 (지적 없음)

1. **serve 위조 403**(src/index.js:724-741): 전제 「serve는 루프백에서 건다」는 `serveArgs`(src/remote.js:205-209, `http://127.0.0.1:<port>`)로 확인. 루프백 세 꼴(`127.0.0.1`·`::1`·`::ffff:127.0.0.1`) 모두 그대로 통과(시험 마지막 단언). `x-forwarded-for`만 달고 직접 온 비루프백 요청도 403 — 옛 코드에서도 `remoteVerdict`가 원격 꺼짐/로그인 없음으로 403이었으므로 apiKey로 붙던 LAN 클라이언트의 회귀는 없음. 판정은 `admitServeRequest`보다 앞, 설정에 아무것도 안 씀(시험이 설정 무변화 단언). cursor h2c는 sniffer가 비루프백을 끊는 기존 길 그대로.
2. **name·409 보내는 쪽**: 서버 계약은 이미 origin/main 끝(884b0f9, tp-fix-server-forward)에 착지 — `body.name !== account.name`이면 `409 {error:'account_changed', n, name}`(server.js 2164-2166). 클라이언트(`remoteCall` 409 분기)와 HUD(`act`)가 읽는 키가 정확히 같다. 보내는 `name`은 `/teamproxy/status`의 `a.name`(= `getStatus` 이름, 가림 없음)이라 정상 요청이 409로 막힐 일 없음. 옛 서버는 enable/disable 본문을 읽기만 하고 `name`을 무시(origin/main server.js 2153-2160) — 점검 ③(서버보다 먼저 착지) 안전. reload의 409 `quota_reload_unavailable`은 `error`가 객체라 `account_changed` 분기와 섞이지 않음. HUD 글은 `textContent`라 원격 이름이 HTML로 해석되지 않음.
3. **`--json`**: `--json` 위치 무관(필터), 사람용 글은 stderr(`say`), 거절 명령(`remove --json` 등)은 `{ok:false,error:'remote_client'}` + 안내는 stderr, exit 1. 클라이언트 갈래가 `machineCommand`보다 먼저인 순서는 그대로 두고 안에서 처리 — 같은 효과. `app-json.js emit` 대신 `out(JSON.stringify())`(둘 다 한 줄 JSON) — 「있는 것 먼저」 위반으로 볼 만큼은 아님.
4. **링크인 ~/.claude.json**: `realpath` 뒤 대상 폴더에 임시 파일·rename, 모드는 대상의 것. 두 번째 실행(점검 ②)은 `changed:false`. 끊긴 링크(ENOENT)는 옛 동작(링크 자리에 새 파일) — 드문 경우라 지적하지 않음.
5. **schtasks /End 실패**: `quiesce`가 `ok`일 때만 `release()`를 주고, `ok:false`면 이미 drain을 풀고 돌아오므로 `quiet.release?.()`가 두 경우 모두 맞다. 호출부 platform.js:168(`serviceLifecycle = win32.taskLifecycle`)·win32-update.js:74는 `quiesce`를 update.js 것 그대로 넘겨 `release`가 살아 있음. spawn 실패(status null)도 「실패(종료 null)」로 바로 돌아옴.
6. **.cmd 종료 코드**: 세 곳 모두 한 줄 꼴 `& call exit /b %%ERRORLEVEL%%`(`git grep "exit /b"`에 옛 꼴 0건). `.gitattributes`의 `*.cmd text eol=crlf`로 체크아웃 시 CRLF. Windows 실행은 이 기계에서 못 봄 — 지휘 실측 표(cmd.exe 10.0.26300, 3 유지)와 CI Windows 잡이 근거. `-server.cmd`의 `>> "%LOG%" 2>&1`은 node 쪽에만 붙어 그대로.
7. **점검 ④ 외부 동작**: `-server.cmd`가 이제 node의 종료 코드를 vbs(`WScript.Quit shell.Run(…, True)`)를 거쳐 작업 결과로 넘긴다. Task Scheduler의 RestartOnFailure가 0 아닌 종료 코드에 반응하는지는 실측 안 함 — 반응하지 않으면 바뀌는 것은 「마지막 실행 결과」 표시뿐이고, 반응하면 설치기가 그 설정을 둔 목적(죽은 서버 다시 띄우기)대로 도는 것이라 어느 쪽도 결함은 아니다. 코드에 작업 결과 값을 읽는 곳은 없음.
8. 범위: 바뀐 파일은 지시문 「파일:」+ 추가 지시 1의 `scripts/win32/teamclaude.cmd`·설치기, 그리고 `src/update.js`(`quiesce`가 `release` 반환, 3줄) — 원 감사의 고치는 안(「update.js drain 내보내 재사용」)이 허락한 범위. CLAUDE.md는 바뀐 문장만 고침.

## 참고(착지 때)
- `git merge-tree HEAD 884b0f9`(지금 origin/main 끝, 이 작업 트리엔 아직 fetch 안 됨) → **CLAUDE.md 충돌** 1건(test/remote.test.js는 자동 병합). 착지 rebase에서 양쪽 문장을 살려 풀어야 한다.
