# 감사 atp9qcm-udm972 — tp-pool-statusline @ 115e057f1ddb0fb7e0d5605b50f4bedd4eb4f5ad (chw-wsl, 읽기 전용)

판정: **높음 0 · 중간 2 · 낮음 6**

범위: `git diff origin/main...115e057` (15파일, +1436/−16). 원 지시문 `tp-pool-statusline-run.md`, 자체 점검 `tp-pool-statusline.precheck.md`를 먼저 읽고 바뀐 파일 전체와 호출부(`src/index.js` codex·agy·grok·cursor run, `src/codex.js buildCodexProxyArgs`, `src/update.js nodeOnPath`, `src/hud/render.js shellWords/fetchStatus`, `launcher.py herdr_footer`)를 대조했다.

## 돌린 것 (작업 트리 무수정)

- `node --test test/pool-statusline.test.js test/hud-render.test.js test/agy-cli.test.js test/codex-resume.test.js test/cursor-cli.test.js test/run-recovery.test.js test/grok-cli.test.js` → **75 통과 · 실패 0**
- `npm run lint` → OK · `npm run test:hud` → 전부 PASS, `test_install.sh: ok`
- 저장소 전체 검증은 규칙대로 돌리지 않음.
- 옛 코드 실패 확인: `git show origin/main:src/hud/pool-statusline.js` 없음 → 새 시험 파일은 옛 코드에서 import부터 실패. `test_lifecycle.py`의 바뀐 기대(`"1"`)는 옛 launcher(`if mode == "claude":`)에서는 `None`이라 실패하는 꼴.
- 탐침(`mktemp -d` 안 스크립트): `fitPool` 4풀 × 계정 1·2·6·13·30 × 폭 5·12·25·40·63·80·121 × 줄 1·2·3·5 × lead 유무 = 1344가지, 줄 수·폭 넘침 **0**. 계정 0개도 예외 없음. MCP 이상한 입력 10가지(빈 줄·`null`·`[]`·`params:null`·스냅샷이 문자열·`id:null`·`toString`·`__proto__`) → `resources/read`는 늘 결과, 오류는 메서드가 없거나 모르는 것에만 -32601.

## 지적

### 중간 1 — 영구 설치 명령에 `process.execPath`(판 번호가 박힌 node 경로)를 적는다
- 자리: `src/hud/pool-statusline.js:343` (`installStatusLine`의 `node = process.execPath`), `src/index.js:3300` 근처 `installPoolStatusLine`(node를 넘기지 않아 기본값)
- 무엇이: grok `config.toml`·cursor `cli-config.json`은 세션이 아니라 **영구** 설정인데, 그 안에 지금 node의 실제 경로를 적는다. 이 저장소에는 바로 이 문제 때문에 만든 규칙이 이미 있다 — `src/update.js:544` `nodeOnPath()` 「`node` on PATH (stable across Node upgrades, like install.sh's `command -v node`)」, `statusline/install.sh:25` `command -v node`. 「있는 것 먼저」 위반.
- 근거(재현): 이 기계에서 설치하니 `command = "/home/ciner/.local/opt/node-v26.13.0-linux-x64/bin/node …/pool-statusline.js --pool grok …"`. PATH의 node는 `/home/ciner/.local/bin/node`(판이 바뀌어도 그대로인 링크). 맥 Homebrew에서는 `process.execPath`가 `/opt/homebrew/Cellar/node/<판>/bin/node`로 풀리고, `brew upgrade`+정리 뒤 그 경로가 사라진다. 그러면 `teamgrok run`을 다시 칠 때까지(그때 `updated`로 고쳐짐) 맨 `grok`은 상태 줄 실행 실패를 바로 오류로 보이고, cursor-agent는 옛 출력에 멈춘다. 운영 장면 ①(이미 깔린 판 위 node 업그레이드)을 시험이 덮지 않는다(시험은 전부 `node: '/n/node'`).
- 고치는 방향: grok·cursor 설치에는 `nodeOnPath()`(update.js의 것을 render.js 쪽으로 옮겨 함께 쓰거나 같은 함수 재사용)를 쓴다. 세션 한정인 codex `-c`·agy `--settings`는 `process.execPath` 그대로 둬도 된다. 「PATH에 node가 있으면 그 경로가 적힌다」 시험 하나.

### 중간 2 — 영구 설치된 상태 줄이 풀을 쓰지 않는 맨 `grok`·`cursor-agent` 실행에도 풀 계정 표를 그린다
- 자리: `src/hud/pool-statusline.js:439-458` `commandText` (풀 사용 여부를 보지 않음), 설치 `:343`
- 무엇이: 설치는 사용자 설정 파일에 들어가므로 이후의 **모든** grok·cursor-agent 세션(teamgrok/teamcursor를 거치지 않은 맨 실행 포함)이 이 명령을 부른다. 명령은 `TEAMCLAUDE_HUD`만 보고 프록시가 살아 있으면 표를 그린다. 그래서 xAI·Cursor에 직접 붙은 세션 아래에 TeamGrok/TeamCursor 계정 표와 `>` 「지금 계정」 표시가 떠, 그 세션이 풀을 쓰는 것처럼 보인다(틀린 정보). 지시문은 「하단 줄 아래 실행에서도 설치(명령 스스로 표를 뺌)」만 다뤘고 맨 실행은 다루지 않았다 — 가정인데 시험이 덮지 않음.
- 근거: `grep -n "GROK_CLI_CHAT_PROXY_BASE_URL\|CURSOR_API_ENDPOINT" src/hud/pool-statusline.js` → 0건. `<풀> run`이 자식에게 주는 표식은 이미 있다: grok `GROK_CLI_CHAT_PROXY_BASE_URL=http://127.0.0.1:<port>/v1`(`buildGrokRunEnv`), cursor `CURSOR_API_ENDPOINT=http://localhost:<port>`(`buildCursorRunEnv`). 상태 줄 명령은 CLI 환경을 물려받는다(cursor `spawn(…,{env:process.env})` — 자체 점검의 번들 읽기, grok 문서는 `BASH_ENV`·`ENV`·`XAI_API_KEY`·`GROK_AUTH_PATH`만 지움).
- 고치는 방향: 명령 방식에서 그 변수가 이 풀 설정의 포트를 가리킬 때만 우리 표를 붙이고, 아니면 원래 명령 출력만 낸다(지금 `TEAMCLAUDE_HUD`와 같은 자리). 시험: 변수 없음 → 표 없음·원래 명령은 나옴, 다른 포트 → 표 없음.

### 낮음 1 — 심볼릭 링크로 둔 사용자 설정을 일반 파일로 바꿔 버린다
- 자리: `src/hud/pool-statusline.js:325-334` `writeAtomic`, `:381`
- 재현: `grok/config.toml → dot/config.toml` 링크로 두고 설치 → `install installed still symlink? false dotfile changed? false`. 점 파일 관리(stow 등)로 묶인 설정이 링크에서 떨어지고 원본에는 반영되지 않는다.
- 방향: 쓰기 전에 `realpathSync(file)`로 실제 파일을 찾아 그 폴더에서 임시 파일 + 이름 바꾸기(백업도 실제 파일 기준).

### 낮음 2 — 건너뜀 알림이 「한 줄」이 아니라 실행마다 찍힌다
- 자리: `src/hud/pool-statusline.js:346·359-360` — `skip`이 상태 파일 확인(`:364`)보다 먼저라, grok 절에 모르는 키가 있거나 `~/.grok`이 없거나 cursor 파일이 아직 없으면 대화형 `<풀> run`마다 같은 줄이 stderr로 나온다(사용자가 지운 뒤 자기 절을 새로 쓴 경우도). 화면은 CLI가 곧 덮지만 시끄럽다. 방향: 건너뜀 까닭을 상태 파일에 적어 같은 까닭이면 다시 알리지 않는다.

### 낮음 3 — 동시에 cursor-agent가 같은 파일을 다시 쓰면 「사용자가 지움」으로 잘못 굳는다
- 자리: `src/hud/pool-statusline.js:364-365`. 다른 터미널의 cursor-agent가 우리 이름 바꾸기 전에 읽고 뒤에 쓰면 우리 줄이 사라지고, 다음 실행은 `removed-by-user`로 다시 넣지 않는다. 기록 먼저 쓰고 설정 쓰기 전에 죽은 경우도 같은 결과(주석에 의도로 적힘). 드물어 낮음 — 상태 파일에 「사용자가 지움」을 확인한 시각·내용을 따로 두는 식으로 구분할 수 있다.

### 낮음 4 — Codex 남은 문맥 칸 이름이 추정이고, 시험이 실제에 없는 칸으로 통과한다
- 자리: `src/hud/pool-statusline.js:475-484` `contextLeft`, `:491` 추론 칸. 자체 점검이 밝힌 대로 실제 0.172.0 스냅샷은 `usage.context = {}`(첫 턴 전), `reasoning_effort` 없음. 시험의 `percent_remaining`·`reasoning_effort`는 만든 이름이라 「표시된다」는 확신을 준다. 실패 모양은 빈칸이라 해는 없음. 방향: 착지 뒤 맥 실측(턴 뒤 스냅샷)으로 칸 이름을 확정하고, 시험 고정물에 「추정 칸」이라고 적는다.

### 낮음 5 — `defaultYolo` 설명 주석이 새 함수 위로 밀려났다
- 자리: `src/index.js:3269-3274`. 「Every pool runs its agent CLI without approval prompts … Returns what to put first.」 세 줄이 이제 `poolStatusLineScript()` 바로 위에 붙어 있고 `defaultYolo`(:3307)에는 주석이 없다. 방향: 새 함수 셋을 그 주석 위로 옮긴다.

### 낮음 6 — 문서 한 문장이 동작보다 넓다
- 자리: `docs/install/HUD.md` 「Codex 제공자는 어떤 입력에도 오류를 돌려주지 않습니다」. 실제는 모르는 메서드(그리고 `method` 없는 요청)에 -32601을 준다(탐침 `{"id":1}` → -32601). CLAUDE.md·파일 머리 주석은 「-32601 말고는」으로 맞게 적혀 있다. 방향: HUD.md도 같은 말로.

## 운영 장면 넷

- ① 이미 쌓인 상태: grok 기존 절(`command` 줄만 교체)·모르는 키(손대지 않음)·다른 꼴(손대지 않음), cursor 기존 `statusLine`(command만 교체)·파일 없음(미룸) — 시험 `grok install: …`, `cursor install: …`로 **확인함**. 이미 깔린 뒤 node 업그레이드 → **지적(중간 1)**. 심볼릭 링크 설정 → **지적(낮음 1)**. 맨 CLI 실행에 남는 설치 → **지적(중간 2)**.
- ② 두 번째 실행: `present`(다시 안 씀)·지운 뒤 `removed-by-user`(다시 안 넣음)·node 경로 바뀜 `updated` — 시험과 코드(:364-373)로 **확인함**. 건너뜀 알림 반복 → **지적(낮음 2)**.
- ③ 순서 반대: 기록을 설정보다 먼저 씀, 설정 쓰기 실패 시 기록 되돌림(:383) **확인함**. cursor-agent의 동시 다시 쓰기 → **지적(낮음 3)**. Herdr 하단 줄 아래(launcher가 `TEAMCLAUDE_HUD=1`)에서는 codex 제공자·agy `--settings` 안 붙고 grok·cursor 명령이 표를 뺌 — `test_lifecycle.py`·`teamcodex run`/`teamagy run` 시험으로 **확인함**.
- ④ 외부 가정: codex 0.172.0 MCP 대화·판 확인은 실제 바이너리로 잰 기록(자체 점검: initialize 2·tools/list 2·read 16, `codex-cli 0.172.0`)이 근거 — **확인함**. cursor 명령 나누기(string-argv)·설정 폴더 순서는 번들 코드 읽기가 근거 — **확인함**. grok·agy 동작(5줄·`COLUMNS`·`refresh_interval`·`--settings` 병합)은 지휘 맥 실측표뿐이고 이 기계에서 재지 않음 — 착지 뒤 맥 실측 몫(지시문이 허용). Codex 스냅샷의 문맥·추론 칸 → **지적(낮음 4)**. 상태 줄 제공자로 붙인 MCP 서버의 `statusline` 도구가 모델 도구 목록에도 보이는지는 이 기계에서 확인하지 못함(부르면 URI 글만 돌려줘 해는 없음) — 지적 아님, 맥 실측 때 함께 보면 좋음.

## 자체 점검 대조
- 자체 점검 파일 있음. 적힌 호출자(`buildCodexProxyArgs` 호출 한 곳, agy/grok/cursor run 자리, 가짜 codex의 `--version` 처리 두 곳, cursor 시험 `CURSOR_CONFIG_DIR` 제거 + `HOME`·`XDG_CONFIG_HOME` 임시 폴더)는 사실과 맞다. grok/cursor CLI 시험은 `HOME`·`XDG_CONFIG_HOME`을 임시로 두어 실제 사용자 설정에 쓰지 않음도 확인.
- 빠진 것: node 경로 규칙(`nodeOnPath`)이 「이웃」 표에 없음(중간 1), 맨 CLI 실행 장면이 운영 장면에 없음(중간 2).

## 지시문 대조
- 새 설정 키·스위치 없음, 런타임 의존성 0, Node 내장 모듈만, `launcher.py`는 지정한 한 조건만 바뀜, Windows는 `poolStatusLine=false`로 꺼짐, `.skip`·`.only`·TODO 없음(`grep` 0건) — 확인함.
- 개인 값: diff에 기계 이름·계정·토큰 없음(문서 예시 이름은 `lt-N`).
- 남긴 프로세스 없음(이 감사는 배경 프로세스를 띄우지 않았다).
