# 감사 atp9v60-vi9t4c — tp-claude-statusline-everywhere @ 53183236da0ba5271cc49e699a273fce4f8c121b (1차, 읽기 전용)

감사자: Opus 5.5 · effort high · chw-wsl. 범위 `git diff origin/main...5318323` (12파일 +481/−26).

## 판정: 높음 0 · 중간 2 · 낮음 3

## 돌린 것
- `node --test test/hud-statusline.test.js test/install-win.test.js test/win32-update.test.js test/hud-render.test.js` → tests 50, pass 50, fail 0.
- `npm run lint` → 종료 0. `npm run test:hud` → 종료 0 (`test_install.sh: ok`).
- 새 시험을 옛 코드에서 돌림(`git archive origin/main`을 임시 폴더에 풀고 새 시험 파일 셋만 넣음): 실패 6 — `remote target …`, `remote pool: no local proxy …`, `remote pool: read before a running local pool …`, `wrapper: the preserved status line runs through the platform shell …`, `test/install-win.test.js`(옛 update.js에 `STATUSLINE_ASSETS` export 없음), `the status line scripts/install-win.mjs puts in place …`. 새 시험이 새 동작을 실제로 잡는다.
- 저장소 전체 검증은 지시대로 돌리지 않음. 띄운 상주 프로세스 없음.

## 지적

### 1. 중간 — Windows 기본 Git(autocrlf=true) 클론에서 install-win이 CRLF 사본을 깔고, `update`는 그것을 「손으로 고친 파일」로 보아 영영 맞추지 않는다
- 자리: `scripts/install-win.mjs:188-197`(`readFileSync(join(root, from))` — 작업 트리 파일을 복사), `:198-202`(installed-sha 기록), 비교 쪽 `src/update.js:586-595` `syncStatusline`(`git cat-file blob <commit>:<path>`와 바이트 비교, 다르면 `history.has(blobId(have))`).
- 무엇이 틀렸나: `.gitattributes`는 `*.cmd`만 `eol=crlf`로 정한다. Git for Windows 설치기 기본값은 「Checkout Windows-style, commit Unix-style」(`core.autocrlf=true`)이라 클론의 `.mjs`·`.js`가 CRLF로 풀린다. install-win은 그 작업 트리 바이트를 복사하는데, `syncStatusline`은 커밋 blob(LF)과 비교하고 CRLF 바이트의 blob id는 역사에 없으니 다섯 파일 모두 `local`(손으로 고침)로 분류한다. 그래서 합격 기준 4(「Windows 업데이트가 위 파일을 새 판으로 맞춘다」)가 실제 Windows 기본 설정에서는 성립하지 않는다. 업데이트할 때마다 「손으로 고친 파일은 그대로 둠」 안내가 나오고 상태 줄은 설치한 판에 고정된다. install-win은 사본이 그 커밋 blob과 다른데도 `teamclaude-statusline-installed-sha`에 HEAD를 적는다(update.js가 「손으로 고친 것이 남아 있으면 적지 않는다」고 지키는 표식과 뜻이 어긋난다). 순서를 뒤집어 update(LF로 맞춤) 다음에 install-win을 다시 돌려도 CRLF와 비교하게 되어 `.bak-install-*`를 만들고 다시 CRLF로 덮는다.
- 근거(재현, 이 기계): `git clone -c core.autocrlf=true <이 작업 트리> clone && git checkout 5318323` → `file statusline/statusline-wrapper.mjs` = `with CRLF line terminators`. 그 클론으로 `installClaudeStatusLine({root: clone, dir})`을 실행한 뒤 같은 클론·같은 커밋으로 `syncStatusline`을 돌리면:
  ```
  sync say: 상태줄: 손으로 고친 파일은 그대로 둠 — ~/claude/teamclaude-render.mjs, ~/claude/statusline-teamclaude.mjs, ~/claude/statusline-wrapper.mjs, ~/claude/teamclaude-selector.sh, ~/claude/statusline-autoupdate.sh
  {"result":"up_to_date","dir":"~/claude","files":[],"local":["teamclaude-render.mjs", … 5개]}
  ```
  시험(`test/win32-update.test.js` 새 시험)은 LF 클론만 써서 이 경우를 덮지 않는다. chw2372 클론의 실제 autocrlf 값은 재지 못했다(가정: Git for Windows 기본값).
- 고치는 방향: install-win이 작업 트리가 아니라 `syncStatusline`과 같은 출처, 곧 `git cat-file blob HEAD:<path>`의 바이트를 복사한다. 그러면 installed-sha 표식도 사실과 맞는다. 다른 방법은 `.gitattributes`에 `statusline/* src/hud/render.js text eol=lf`를 넣는 것인데, 이미 CRLF로 풀린 클론에는 다시 checkout하기 전까지 효과가 없으니 앞의 방법이 맞다. 시험은 `core.autocrlf=true`로 만든 클론에서 install → sync가 `updated`/`up_to_date`이고 `local`이 없음을 단언한다.

### 2. 중간 — 래퍼가 원래 상태 줄을 Windows에서 cmd.exe로 돌리지만, Claude Code는 Windows에서 상태 줄 명령을 Git Bash로 돌린다
- 자리: `statusline/statusline-wrapper.mjs:55-59`(`spawnSync(command, { shell: true, … })` → Windows에서는 `%ComSpec%`(cmd.exe) `/d /s /c`), 이 명령을 넣는 쪽은 `scripts/install-win.mjs:208-211`(기존 `statusLine`을 `previousStatusLine`으로 옮김).
- 무엇이 틀렸나: 설치된 Claude Code 2.1.332 번들의 /statusline 설정 에이전트 지시문에 이 문구가 있다: 「Do not use backslashes: the command is executed through Git Bash, which consumes unquoted backslashes as escape characters」(같은 지시문이 `~` 축약과 슬래시 경로를 권한다). 곧 사용자가 이미 걸어 둔 Windows 상태 줄은 bash 문법이다. install-win이 그 명령을 `previousStatusLine`으로 옮긴 뒤로는 래퍼가 cmd.exe로 돌리므로, `~/.claude/…`(cmd는 `~`를 풀지 않음), `$HOME`·`$VAR`, 홑따옴표, `bash x.sh`·`./x.sh` 꼴은 깨진다. 래퍼는 stderr를 버리므로(`stdio: [..., 'ignore']`) 사용자 상태 줄이 소리 없이 사라진다. chw2372의 지금 상태 줄(OMC HUD `"C:\…\node.exe" "C:/…/omc-hud.mjs"`)은 큰따옴표 두 낱말이라 cmd와 bash 모두에서 돌므로 지휘의 실측 대상에서는 드러나지 않는다. 자체 점검의 「Windows cmd.exe 실행은 Node 문서 동작」은 Node 쪽 사실일 뿐이고, Claude Code가 어느 셸을 쓰는지(④ 외부 동작)는 확인하지 않았다. 시험도 없다.
- 근거: `strings ~/.local/share/claude/versions/2.1.332`에서 위 문구를 찾음(오프셋 14925756·33484830). Node `shell: true`는 win32에서 `process.env.ComSpec || 'cmd.exe'`를 쓴다.
- 고치는 방향(지휘 판단): (a) Windows에서는 Claude Code와 같은 Git Bash로 돌린다. Node `shell` 옵션에 bash.exe 경로 문자열을 주면 `-c`로 부르니 경로만 찾으면 된다(Claude Code가 쓰는 `CLAUDE_CODE_GIT_BASH_PATH`, 아니면 git.exe 옆 `..\bin\bash.exe`. 어느 환경 변수가 상태 줄 프로세스까지 오는지는 chw2372에서 실측 필요). 래퍼가 `~/.claude`에 따로 복사되는 단독 파일이라 「Windows 코드는 win32 파일에」 규칙과 부딪치니, 그 셸 경로 결정은 install-win이 `teamclaude-statusline-config.json`에 적고 래퍼는 그 값만 읽게 하면 공통 코드에 플랫폼 분기가 생기지 않는다. (b) 최소안은 install-win이 옮기는 명령이 cmd에서 안전한 꼴(큰따옴표 낱말, `~`·`$`·홑따옴표 없음)이 아니면 옮기지 않고 「주의」를 내는 것. 어느 쪽이든 「옮긴 명령이 원래 셸과 같은 뜻으로 돈다」를 시험으로 덮는다.

### 3. 낮음 — 원격이 답하지 않으면 매 새로 그리기마다 최대 3초를 다시 쓰고, 실패는 캐시하지 않는다
- 자리: `src/hud/render.js:1020-1023`(`loadClaudeStatus`), `:870`(`AbortSignal.timeout(3000)`).
- 원격 주소가 멈춰 있으면(연결은 되고 답이 없음) 새로 그릴 때마다 원격 3초를 기다린 뒤 로컬로 넘어간다(로컬 3초, `teamclaude status --json` 5초 상한). 성공만 캐시하므로 30초 주기와 사건마다 반복된다. 또 `ANTHROPIC_BASE_URL`이 우리 풀이 아닌 제3자 게이트웨이(키와 함께)인 설치에서는 매번 그 출처로 `GET /teamproxy/status`(키 포함)를 보낸다. Claude Code가 이미 같은 출처로 같은 키를 보내므로 새로 드러나는 것은 없지만, 404 요청이 계속 쌓인다.
- 방향: 원격 실패도 짧게(예: 캐시 TTL만큼) 기억하는 음성 캐시. 나중에 해도 된다.

### 4. 낮음 — 같은 uid의 두 세션이 서로 다른 풀을 보면 캐시가 섞인다
- 자리: `statusCachePath`(`src/hud/render.js:985`)는 출처와 상관없이 한 파일이다. 원격 env 세션과 로컬 풀 세션이 한 기계·한 사용자에서 함께 돌면(예: mini-m6-3·4에서 settings env를 원격으로 두고, 다른 터미널은 `CLAUDE_CONFIG_DIR`로 로컬을 씀) 최대 TTL(15초) 동안 다른 풀의 표를 보인다. 지금 운영 구성(chw-wsl·chw2372는 원격만)에서는 생기지 않는다.
- 방향: 캐시 내용에 출처(원격 origin 또는 `local`)를 적고, 읽을 때 지금 출처와 다르면 버린다.

### 5. 낮음 — 원격 시험은 루프백이 아닌 IPv4 주소가 있는 기계에서만 돈다
- 자리: `test/hud-statusline.test.js` `outsideAddress()` — 그런 주소가 없으면 `assert.fail`. 네트워크를 끈 샌드박스나 컨테이너(`--network none`)에서는 시험 셋이 실패한다. GitHub Actions와 열두 대에서는 문제없다.
- 방향: `remoteStatusUrl`을 우회하는 시험 전용 길을 두거나, 주소가 없으면 `t.skip(…)`과 사유를 남긴다.

## 확인한 것 (지적 없음)
- 원격 읽기 `remoteStatusUrl`·`fetchRemoteStatus`: 루프백 판정(127/8·localhost·`.localhost`·`[::1]`·`[::]`·`0.0.0.0`·IPv4-mapped)이 맞다. `user:pass@` URL을 거부한다. 키는 출력 가능한 ASCII만 받는다. `redirect: 'error'`, 본문까지 한 기한, 1 MiB 넘으면 루프를 빠져 본문을 취소한다. `fromRemote` 다음 `validStatus`를 거친다. 키가 캐시에 남지 않는다(시험 단언 있음). `src/remote-client.js` `remoteCall`과 같은 방식이다.
- 순서(캐시 → 원격 → 로컬 → `status --json`): 원격을 먼저 읽는 근거(빈 로컬 풀이 떠 있는 기계)가 타당하다. env가 없거나 루프백이면 원격 길을 타지 않아 기존 9대의 동작이 그대로다(골든 시험 `test/hud-render.test.js` 통과, `remote pool: read before …` 시험의 끝 갈래).
- 래퍼 POSIX: `shell: true` = `/bin/sh -c <command>`로 이전 호출과 같다. stdin·`TEAMCLAUDE_STATUSLINE_WRAPPED` 전달, 원래 명령이 종료 3이어도 출력이 나오는 것을 시험이 단언한다.
- install-win 상태 줄 규칙이 install.sh와 같다: `previousStatusLine` 보존·우리 것은 저장 안 함·`refreshInterval: 30`·`settings.json.bak-<시각>`·깨진 JSON은 건드리지 않음. BOM은 첫 실행에서 벗겨지고 두 번째 실행부터 「그대로」다. `statusLineCmd`가 `% $ \` "`를 거부하고, `node`는 같은 파일의 `.cmd` 래퍼처럼 `process.execPath`를 쓴다(일관됨). Windows 명령 `"C:\Program Files\…\node.exe" "C:/…"`를 `shellWords`·`isOurStatusLine`이 두 낱말로 읽는다(시험 있음).
- `STATUSLINE_ASSETS` export: 목록은 그대로고 사용처는 update.js·install-win·시험 둘이다.
- 운영 장면:
  ① 이미 있는 상태 — chw2372의 OMC HUD 상태 줄은 보존되어 먼저 나온다(시험). chw-wsl은 `statusLine` 없음·손 래퍼 `teamclaude`(풀 명령은 종료 2와 stderr)라서, install.sh가 `status --json` 실패 → `accounts` 출력이 「No accounts configured.」가 아님 → SERVER_DOWN=1로 계속 설치한다(래퍼·install.sh를 읽어 확인. 「프록시를 시작하라」 안내가 잘못 나오지만 설치는 된다). 확인함.
  ② 두 번째 실행 — install-win을 다시 돌리면 「그대로」(시험). 단 autocrlf 클론에서는 지적 1.
  ③ 순서 반대 — update 다음 install-win, install-win 다음 update: 지적 1(CRLF 때문에 서로 다른 바이트를 번갈아 씀).
  ④ 외부 가정 — Claude Code가 settings env를 상태 줄 명령에 넘긴다: 레인 실측(2.1.332, `KEYLEN=43`)을 받아들임. 원격 `/teamproxy/status` 응답 모양: 레인 실측(맥 풀, 칸 일치). Claude Code의 Windows 상태 줄 셸 = Git Bash: 지적 2. Git for Windows의 autocrlf 기본값: 지적 1(chw2372 실제 값은 미측정).
- 자체 점검 파일: 적힌 시험 이름·통과 수가 사실이다(바뀐 범위를 다시 돌려 일치). 빠진 것은 지적 1·2의 외부 사실 확인이다.
