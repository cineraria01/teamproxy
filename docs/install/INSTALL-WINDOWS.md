# Windows 설치 — teamclaude · teamcodex · teamagy · teamgrok · teambuild

맥·리눅스의 [INSTALL-ALL.md](INSTALL-ALL.md)와 같은 결과(풀마다 래퍼 명령 + 로그온 때 뜨는 서버 + 설정)를 Windows에 한 명령으로 만든다.
Windows 코드는 따로 된 파일에만 있다(2026-11-18 사용자 「맥이랑 윈도우 코드 섞이면 안된다」): 설치기 `scripts/install-win.mjs`,
풀 진입점 `src/teamproxy-win32.js`, Windows 동작 `src/win32.js`(래퍼 규칙·teamcodex 가드·작업 스케줄러 stop/restart·작업 사용자·agy.exe 찾기·agy 상태 줄),
Windows `update` `src/win32-update.js`. 공통 코드는 `src/platform.js` 한 곳에서 고른다. 맥·리눅스의 sh 래퍼·`install.py`·
launchd·systemd는 이 파일들을 쓰지 않는다. 셀비 앱 모드(앱이 서버를 띄움)는 [APP-INSTALL.md](APP-INSTALL.md#windows)로 따로다.

## 0. 전제

- Windows 10/11, 관리자 권한은 보통 필요 없다. 작업 만들기가 「액세스가 거부되었습니다」로 막히면, **같은 사용자**가 관리자 그룹일 때만
  「관리자로 실행」한 PowerShell에서 설치기를 한 번 다시 돌린다(다른 관리자 계정으로 돌리면 래퍼·설정·작업이 그 계정 프로필에 깔린다).
- **Node 26 필요**(`package.json`의 `engines: ">=26"`, 26 미만은 설치기·프록시 서버가 시작 단계에서 거절)와 **Git**(`winget install Git.Git`)이 PATH에. 설치기를 돌린 그 `node.exe`의 경로가
  래퍼·서버에 박힌다 — Node를 다른 곳으로 옮기면 설치기를 다시 돌린다.
- 쓸 CLI는 먼저 깔고 한 번 로그인해 둔다: Claude Code 네이티브(`irm https://claude.ai/install.ps1 | iex` → `%USERPROFILE%\.local\bin\claude.exe`),
  Codex(`npm i -g @openai/codex` — teamproxy가 `%APPDATA%\npm`과 node 옆의 `@openai\codex-win32-<arch>\…\codex.exe`를 찾는다),
  agy(`irm https://antigravity.google/cli/install.ps1 | iex` → `%LOCALAPPDATA%\agy\bin\agy.exe` — teamagy가 `TEAMAGY_AGY_BIN`(`\` 경로 그대로),
  그 자리, PATH의 `agy.exe` 순으로 찾는다. PATH에 넣기 전에 뜬 작업 서버도 그 자리에서 찾는다)·grok(`%USERPROFILE%\.grok\bin\grok.exe`)·cursor-agent는
  쓸 때만. 없으면 설치기가 「주의」로 알려 준다.
- **PowerShell 5.1 주의**: BOM 없는 UTF-8 `.ps1`은 ANSI(CP949)로 읽혀 한국어가 깨진다. 이 설치는 `.ps1`을 쓰지 않는다.
  아래 명령은 창에 그대로 붙여 넣고, 스크립트로 저장할 거면 「UTF-8 with BOM」으로 저장한다. 설치기가 쓰는 `.cmd`는 cmd가
  OEM 코드 페이지로 읽어 ASCII만 넣는다(경로는 `%USERPROFILE%`·`%LOCALAPPDATA%`로 적어 한글 사용자 이름도 괜찮다. 그 밖의 경로에
  ASCII 밖 글자나 `%`·`"`가 있으면 설치기가 멈추고 알려 준다).

## 1. 설치

```powershell
git clone https://github.com/cineraria01/teamproxy.git "$env:USERPROFILE\src\teamproxy"
node "$env:USERPROFILE\src\teamproxy\scripts\install-win.mjs" --dry-run        # 무엇을 만들고 바꿀지만 본다
node "$env:USERPROFILE\src\teamproxy\scripts\install-win.mjs"                  # 기본 묶음: teamclaude + teamcodex
node "$env:USERPROFILE\src\teamproxy\scripts\install-win.mjs" --pools all      # 다섯 풀 (또는 --pools claude,codex,agy)
```

설치본은 **그 git 클론 자체**다(권장 자리 `%USERPROFILE%\src\teamproxy`. 다른 자리에서 돌리면 그 클론이 설치본이 된다). 풀마다 생기는 것:

| 무엇 | 자리 | 내용 |
|---|---|---|
| 래퍼 | `%USERPROFILE%\.local\bin\team<풀>.cmd` | CRLF·ASCII. `TEAMCLAUDE_CONFIG`를 그 풀 설정으로 고정하고 `node <클론>\src\teamproxy-win32.js <풀> %*` |
| 서버 | `%LOCALAPPDATA%\teamproxy\team<풀>-server.cmd` | `node <클론>\src\index.js [<풀>] server`, 로그 `%LOCALAPPDATA%\teamproxy\logs\team<풀>.log`(10 MB 넘으면 `.log.1` 하나로 돌림) |
| 창 없이 | `%LOCALAPPDATA%\teamproxy\team<풀>-server.vbs` | `wscript`가 위 `.cmd`를 숨긴 창으로 띄우고 끝날 때까지 기다린다 |
| 작업 | 작업 스케줄러 `team<풀>` | 로그온 트리거, InteractiveToken(그 사용자 `<컴퓨터 또는 도메인>\<USERNAME>` — 앞쪽은 `whoami`가 주는 것, 대소문자만 다르면 환경 변수 철자. ssh로 돌려도 된다: OpenSSH가 `USERDOMAIN`을 `WORKGROUP`으로 주어도 쓰지 않는다), 실패 시 1분마다 다시(9999번), 겹치면 새것 무시(IgnoreNew), 실행 시간 제한 없음. 만든 XML은 `%LOCALAPPDATA%\teamproxy\team<풀>.task.xml` |
| 설정 | `%USERPROFILE%\.config\team<풀>.json` | **없을 때만** 만든다: `proxy.host` `127.0.0.1`(이 PC 밖에 안 열림), `allowNoAccounts`(계정 넣기 전에도 서버가 떠 있음). 있던 설정·계정은 손대지 않는다(host가 루프백이 아니면 「주의」만) |

설치기는 서버가 안 떠 있는 풀의 작업을 바로 한 번 띄운다(`--no-start`면 안 띄움 — 다음 로그온 때 뜬다). 이미 그 포트에서 서버가
응답하면(손 설치·전 작업) 그대로 둔다 — 그 서버가 작업 밖(콘솔 창 등)에서 뜬 것이면 그 창에서 끈 뒤 `schtasks /Run /TN team<풀>`
(§5). 작업 `team<풀>`이 있으면 `team<풀>`(run)이 서버를 자동으로 띄울 때도 그 작업으로 띄운다(작업 밖 서버가 생기지 않게).
설정이 원격 풀 모드(`client`)인 teamclaude는 래퍼만 바꾸고 서버·작업을 만들지 않는다. 읽을 수 없는 설정(깨진 JSON·BOM)은 아무것도
바꾸지 않고 멈춘다. PATH에서 다른 `team<풀>`(예: 옛 npm 전역 `%APPDATA%\npm\teamcodex.cmd`)이 먼저 잡히면 「주의」로 알린다.
작업의 「실패 시 다시」 9999번을 이 Windows가 받지 않으면 255번으로 만들고 알린다.

teamclaude를 깔면(로컬·원격 풀 모두) **Claude Code 상태 줄의 계정 표**도 깐다 — 맥·리눅스 `statusline/install.sh`와 같은 규칙·같은
파일 이름이라 `update`가 새 판으로 맞춘다: `%USERPROFILE%\.claude`(또는 `CLAUDE_DIR`)에 `statusline-wrapper.mjs`·
`statusline-teamclaude.mjs`·`teamclaude-render.mjs` 등을 클론의 커밋 내용 그대로(`core.autocrlf=true`의 CRLF 작업 트리가 아니라)
복사하고, `settings.json`의 `statusLine`을 `"C:/Program Files/nodejs/node.exe" "C:/Users/<나>/.claude/statusline-wrapper.mjs"`(슬래시
경로 — Claude Code가 상태 줄을 돌리는 Git Bash와 cmd가 같이 읽는 꼴)로 건다. 원래 상태 줄(예: OMC HUD)은
`teamclaude-statusline-config.json`의 `previousStatusLine`에 남아 우리 표보다 먼저 나오고, Claude Code처럼 Git Bash로 돈다
(`CLAUDE_CODE_GIT_BASH_PATH`, 없으면 `git.exe` 옆 `..\bin\bash.exe`를 `previousStatusLineShell`에 적음 — 못 찾으면 cmd로 돌고 「주의」).
바뀐 `settings.json`은
`settings.json.bak-<시각>`으로 백업한다. 다시 돌리면 그대로다. 깨진 `settings.json`은 건드리지 않고 「주의」만 낸다.
상태 줄은 Claude Code가 실제로 보내는 풀을 읽는다: `ANTHROPIC_BASE_URL`이 다른 기계 주소면(원격 풀 모드 `teamclaude` 실행) 그 풀의
`/teamproxy/status`, 아니면 이 PC의 로컬 풀.
`%USERPROFILE%\.local\bin`이 PATH에 없으면 넣는 명령을 알려 준다(Claude Code 네이티브 설치가 보통 넣어 둔다).

### 1-1. 래퍼 규칙 (맥 sh 래퍼와 같은 뜻)

- 인자 없음·`-`로 시작 → 그 CLI 실행(`run --`): `teamclaude`, `teamcodex --yolo`, `teamclaude -p "…"`.
- `--` 뒤 → CLI 하위 명령: `teamclaude -- mcp list`, `teamcodex -- exec "…"`.
- 그 밖의 말·`-h`·`--help` → 프록시 명령: `teamcodex status`, `teamagy login`, `teamclaude accounts`.
- teamcodex: `exec` 뒤의 `-c`·`--config`는 프록시 설정을 지워 401로 끝나므로 실행하지 않고 종료 2(맥 래퍼와 같은 가드).
  `-c`는 `exec` 앞에 둔다: `teamcodex -- -c model_reasoning_effort=high exec …`.
- 맥과 다른 점: 하단 줄(Herdr)·`--effort xhigh` 기본값·중복 재개 가드가 없다. Ctrl+C 뒤 cmd가 「일괄 작업을 끝내시겠습니까(Y/N)?」를 물을 수 있다.

## 2. 계정 넣기와 확인

계정은 맥과 같은 명령이다([INSTALL-ALL §2](INSTALL-ALL.md#2-계정-로그인)). 다른 기계의 설정 파일(토큰)을 복사해 오지 않는다.

```powershell
teamclaude status            # 서버·계정 표
teamcodex login --name codex-1
Get-Content "$env:LOCALAPPDATA\teamproxy\logs\teamcodex.log" -Tail 50
```

## 3. 다시 띄우기·끄기·갱신

- `team<풀> restart` = 요청 0과 drain을 최대 15초 기다린 뒤(넘기면 「진행 중 요청 N개가 끊깁니다」) 작업 `team<풀>`을 끝내고
  (`schtasks /End`, 강제 종료 — 맥의 SIGTERM과 달리 서버의 종료 처리가 돌지 않아 1분마다 쓰는 quota 기록의 마지막 1분이 빠질 수
  있다) 포트가 비면 다시 띄워 응답할 때까지(최대 120초) 기다린다. `team<풀> stop` = 끝내기만(다음 로그온·`restart`·
  `schtasks /Run /TN team<풀>` 때 다시 뜬다).
  `/End`는 작업의 첫 프로세스(wscript)만 끝낸다 — 그 아래 cmd(`team<풀>-server.cmd`)와 node 서버는 살아서 포트를 계속 쥘 수 있다
  (2026-12-03 실측). 그래서 `/End` 뒤 3초 안에 포트가 비지 않으면 그 포트를 듣는 pid를 PowerShell(`Get-NetTCPConnection`·
  `Win32_Process`)로 읽어, 그것이 이 클론의 `src\index.js <풀 접두> server`를 돌리는 node.exe이고 부모가 `team<풀>-server.cmd`를
  돌리는 cmd.exe일 때만 그 cmd pid를 `taskkill /PID <pid> /T /F`로 끝낸다. 그렇게 확인되지 않는 서버(예: 작업 밖에서 손으로 띄운 것,
  다른 클론의 것)는 끄지 않고 무엇이 어긋났는지와 손 절차를 알린 뒤 종료 1.
  작업이 없는 기계(앱 모드·옛 손 설치)는 전처럼 안내만 한다([INSTALL-ALL §9-5](INSTALL-ALL.md#9-5-windows--teamclaudecmd와-windows에서만-다른-것)).
- `team<풀> update` — 어느 풀에서 불러도 같다(클론 하나를 다섯 풀이 같이 쓴다. `--all`도 같은 뜻. 원격 풀 모드의
  teamclaude도 이 클론을 당긴다. 다시 띄울 작업이 없으면 「다시 띄울 풀: 없음」 — §4):
  1. 클론이 깨끗하고(추적 파일 수정 없음) `main`에 있어야 한다. 아니면 아무것도 바꾸지 않고 멈춘다(`local_changes`·`not_on_branch`).
  2. `git fetch` 뒤 `origin/main`이 같으면 「이미 최신」(단 `--no-restart` 뒤 옛 코드로 도는 서버는 다시 띄운다). 갈라졌으면 멈춘다(`diverged`).
  3. 작업이 있고 서버가 떠 있는 풀마다 요청 0과 drain을 기다린다(맥 `update`와 같은 순서, `--wait` 기본 600초). 넘기면 아무것도 바꾸지 않는다.
  4. `git merge --ff-only`로 클론을 옮기고, 풀마다 작업으로 다시 띄운 뒤 `status --json` ok·running, 계정 목록 같음,
     모델 목록 200(갱신 전에도 200이던 풀만)을 본다.
  5. 하나라도 실패하면 `git reset --keep <전 커밋>`으로 되돌리고 이미 다시 띄운 풀을 옛 코드로 다시 띄운다(`restored`, 종료 1).
  옵션: `--dry-run`, `--no-restart`, `--ref <브랜치>`, `--wait <초>`, `--json`(사람용 줄은 stderr, stdout 끝 줄에 결과 JSON).
  Ctrl+C로 중간에 끊으면 클론은 끊긴 자리에 남는다 — `update`를 다시 돌리거나 위 「되돌리기」 줄의 명령을 쓴다.
- 설치기 자체가 바뀌었을 때(새 풀·래퍼 모양)는 `update` 뒤 설치기를 다시 돌린다. 같은 내용이면 아무것도 바꾸지 않는다.

## 4. 원격 풀 모드 (이 PC에 Claude 계정 없이)

다른 기계의 Claude 풀을 쓰는 PC는 teamclaude를 로컬 풀 대신 원격 풀로 설치한다([INSTALL-ALL §9-4](INSTALL-ALL.md#9-4-다른-기계의-풀-쓰기--클라이언트-모드-teamclaude-remote-use-맥리눅스windows)):

```powershell
# 토큰 파일은 ASCII/UTF-8로 (메모장 기본값 그대로. PowerShell이면 Set-Content -Encoding ascii)
node "$env:USERPROFILE\src\teamproxy\scripts\install-win.mjs" --remote https://<풀 기계>.<tailnet>.ts.net:8456 --token-file "$env:USERPROFILE\token.txt"
Remove-Item "$env:USERPROFILE\token.txt"
```

teamclaude 래퍼만 만들고 작업·서버는 만들지 않은 채 `teamclaude remote use <주소>`로 연결한다(토큰은 화면·명령줄에 안 나온다.
`--token-file`이 없으면 붙여 넣기를 묻는다. 연결 전에 저장만 하려면 `--no-check`). `--pools codex,…`를 같이 주면 그 풀들은 로컬로 깐다.
손으로 만든 로컬 teamclaude 작업이 남아 있으면 지우는 명령을 알려 준다. 끄기: `teamclaude remote use --off`.

갱신: `teamclaude update`(`--dry-run`·`--ref`·`--json` 포함)가 이 클론을 당긴다. 다시 띄울 로컬 풀이 없으면 「다시 띄울 풀: 없음」으로
끝나고, 원격 풀 서버는 건드리지 않는다. 맥 클라이언트도 `teamclaude update`로 된다 — 거기는 클론이 아니라 설치본이라, 클론만
당겨서는 반영되지 않는다. 로컬 풀(`--pools codex` 등)도 깔았으면 `teamcodex update`가 같은 클론을 갱신한다.

## 5. 손 설치를 넘겨받기

같은 이름(래퍼 `team<풀>.cmd`, `team<풀>-server.cmd/.vbs`, 작업 `team<풀>`)이 이미 있으면 중복을 만들지 않고 그 자리를 넘겨받는다:
내용이 다른 파일은 `<파일>.bak-install-<YYYYMMDD-HHMMSS>`로 남긴 뒤 쓰고, 작업은 기존 XML을
`%LOCALAPPDATA%\teamproxy\team<풀>.task.bak-install-<…>.xml`(UTF-16, `schtasks /Create /XML`로 그대로 되살림)로 남긴 뒤 바꾼다.
설정 파일은 그대로다. 돌고 있는 서버는 끄지 않는다 — 새 작업으로 옮기려면:
- 그 서버를 손 설치 **작업**이 띄웠으면(같은 이름 작업) `team<풀> restart`가 그 작업을 끝내고 새 작업으로 띄운다.
- 콘솔 창·다른 방법으로 띄웠으면 그 창에서 끄거나(`Ctrl+C`), `tasklist /FI "IMAGENAME eq node.exe"`·`netstat -ano | findstr :<포트>`로
  pid를 확인해 `taskkill /PID <pid> /T /F` 한 뒤 `schtasks /Run /TN team<풀>`. (`restart`는 작업이 띄운 것으로 확인되지 않는 서버를 끄지 않고 이 안내를 낸다.)
옛 손 설치의 한 줄 shim(`@call …\scripts\win32\teamclaude.cmd`)도 같은 이름이라 바뀐다.

## 6. 되돌리기·지우기

```powershell
# 한 풀 지우기 (계정이 든 설정 %USERPROFILE%\.config\team<풀>.json은 남긴다)
schtasks /End /TN teamcodex; schtasks /Delete /TN teamcodex /F
Remove-Item "$env:USERPROFILE\.local\bin\teamcodex.cmd", "$env:LOCALAPPDATA\teamproxy\teamcodex-*"
# 넘겨받기 전으로: 백업 파일 이름을 되돌리고, 작업은 백업 XML로 다시 만든다
schtasks /Create /TN teamcodex /XML "$env:LOCALAPPDATA\teamproxy\teamcodex.task.bak-install-<…>.xml" /F
# 코드만 전 판으로: git -C "$env:USERPROFILE\src\teamproxy" reset --keep <커밋>; teamcodex restart
```

## 7. 시험

`test/install-win.test.js`(설치기: 래퍼·서버·작업 XML·작업 사용자·설정·넘겨받기·시작·원격 모드·Claude 상태 줄), `test/win32.test.js`(진입점·teamcodex 가드·작업으로
stop/restart·작업 사용자·agy.exe 찾기), `test/agy.test.js`(agy.exe 찾기 — Windows에서도 고르기를 거쳐), `test/win32-update.test.js`(git 클론 갱신·되돌리기·설치기가 깐 상태 줄 맞추기), `test/codex.test.js`(npm 전역 codex.exe). 어느 OS에서나 돈다:
`TEAMPROXY_APP_PLATFORM=win32`와 가짜 schtasks(`test/helpers/fake-schtasks.mjs`, `TEAMPROXY_WIN_SCHTASKS`)·가짜 whoami 출력(`TEAMPROXY_WIN_WHOAMI`,
빈 값 = 답 없음)은 `node --test` 안에서만 먹는다. 실제 작업 스케줄러·실제 풀은 건드리지 않는다. CI `windows-latest`에서도 같은 시험이 돈다.
