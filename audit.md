# 감사 atp9qyp-5ixlgi — tp-pool-statusline @ 595d603a74223a376e60fb2e5e33c4fae8657ca4 (chw-wsl, 읽기 전용, 2차)

판정: **높음 0 · 중간 0 · 낮음 3**

범위: `git diff origin/main...595d603`, 앞 차수 이후 `git diff 115e057..595d603` (7파일, +166/−44). 앞 보고서 `audit-atp9qcm-udm972.md`, 자체 점검 `tp-pool-statusline.precheck.md`(덧붙인 「감사 atp9qcm-udm972 고침」 절 포함), 원 지시문 `tp-pool-statusline-run.md`를 읽고 바뀐 함수와 호출부(`installStatusLine` ← `src/index.js:3298`, `throughPool` ← `commandText:471`·`main:623`, `nodeOnPath` ← `update.js:559`·`pool-statusline.js:344`, `buildGrokRunEnv`/`buildCursorRunEnv` ← `src/index.js:5057·5211`, `proxyTarget`)를 대조했다.

## 돌린 것 (작업 트리 무수정)

- `node --test test/pool-statusline.test.js test/hud-render.test.js test/hud-statusline.test.js test/agy-cli.test.js test/codex-resume.test.js test/cursor-cli.test.js test/run-recovery.test.js test/grok-cli.test.js test/update*.test.js test/docs-consistency.test.js` (TEAMCLAUDE_SESSION_SUPERVISED·HUD·TMUX 뺌) → **138 통과 · 실패 0**
- `npm run lint` → 종료 0 · `npm run test:hud` → 전부 PASS, `test_install.sh: ok`, 종료 0
- 저장소 전체 검증은 규칙대로 돌리지 않음.
- **고치기 전 코드에서 새 시험 실패 확인**: `git archive 115e057`을 `mktemp -d`에 풀고 새 `test/pool-statusline.test.js`만 넣어 돌림 → 통과 21·**실패 4** — 정확히 새 시험 넷(맨 실행에 표 없음, PATH의 node, 링크 유지, 알림 한 번). 나머지 기존 시험은 `via()` 표식을 줘도 옛 코드에서 통과(옛 코드는 표식을 안 봄).
- `throughPool` 탐침(임시 폴더): `127.0.0.1`·`[::1]`·`LOCALHOST`·설정 파일 깨짐/없음(기본 포트 3459) → 참, agy·codex → 늘 참. 다른 포트·원격 주소·`not a url`·빈 값 → 거짓(시험이 덮음).

## 앞 지적 고침 확인

| 앞 지적 | 확인 |
|---|---|
| 중간 1 영구 설치에 `process.execPath` | 고쳐짐. `nodeOnPath(env)`를 `render.js`로 옮겨 `update.js`·설치가 함께 씀(`update.js:559`는 `nodeOnPath()` = 기본 `process.env`, 동작 그대로 — update 시험 통과). codex `-c`·agy `--settings`는 세션 한정이라 `process.execPath` 유지 — 지적한 방향대로. `render.js`는 `~/.claude/teamclaude-render.mjs`로 복사되는 파일이지만 새 import도 내장 모듈(`fs`·`path`)뿐. |
| 중간 2 맨 grok·cursor-agent에도 표 | 고쳐짐. `throughPool`이 `<풀> run`이 넣는 주소(`buildGrokRunEnv`의 `http://127.0.0.1:<port>/v1`, `buildCursorRunEnv`의 `http://localhost:<port>`)의 호스트가 로컬이고 포트가 이 풀 설정 포트일 때만 상태를 읽음. `commandText`·`main` 두 자리 같은 판정. `<풀> env`로 넣은 주소(`index.js:3155·3161`)도 같은 꼴이라 참 — 맞는 동작. |
| 낮음 1 링크 설정 | 고쳐짐(`realpathSync` 대상에 읽기·백업·쓰기, 링크 유지 시험). |
| 낮음 2 알림 반복 | 고쳐짐(기록 `notice`). 설치되면 기록이 `notice` 없이 새로 써져 다음 다른 까닭은 다시 알림. `{notice}`만 있는 기록은 `state.file`이 없어 이후 설치의 `previous` 판정(`edit.current`)에 영향 없음, 명령 방식도 `previous` 없음으로 읽음 — 코드로 확인. |
| 낮음 3 동시 다시 쓰기 | 고치지 않음, 자체 점검에 까닭 적힘 → 아래 낮음 1로 이어 둠. |
| 낮음 4 추정 칸 | 시험 고정물에 「GUESSED fields」 주석 — 확인. |
| 낮음 5 `defaultYolo` 주석 | `src/index.js` 주석이 `defaultYolo` 바로 위로 — 확인. |
| 낮음 6 HUD.md 문장 | 「모르는 메서드(-32601) 말고는」으로 맞춤, CLAUDE.md도 `throughPool`·`nodeOnPath`·링크·`notice` 반영 — `docs-consistency` 통과. |

## 지적

### 낮음 1 — (앞 낮음 3 이어 받음) cursor-agent가 같은 파일을 동시에 다시 쓰면 「사용자가 지움」으로 굳는다
- 자리: `src/hud/pool-statusline.js:374-376`. 레인이 「드묾, 실패 모양이 안전 쪽(다시 안 넣음)」으로 남김. 동의 — 표가 안 나올 뿐 데이터 손실 없음. 나중에 고쳐도 됨.

### 낮음 2 — `nodeOnPath`가 PATH의 상대 항목을 만나면 상대 경로를 영구 설정에 적는다
- 자리: `src/hud/render.js:776-783`. `PATH`에 `bin` 같은 상대 항목이 있고 그 아래 `node`가 있으면 `join('bin','node')` = `bin/node`가 grok `config.toml`·cursor `cli-config.json`에 그대로 적혀, CLI가 다른 cwd에서 부르면 실행 실패(grok은 오류 표시, cursor는 옛 출력 유지). `.`이면 `node`가 되어 PATH 검색으로 풀리므로 문제없음. `update.js`에서 옮겨온 기존 규칙이라 새 회귀는 아니고 매우 드묾.
- 방향: `isAbsolute(folder)`인 항목만 보기(한 줄) + 시험 하나.

### 낮음 3 — grok 상태 줄 명령이 `GROK_CLI_CHAT_PROXY_BASE_URL`을 물려받는다는 가정은 문서 근거뿐
- 자리: `src/hud/pool-statusline.js:418-435` `throughPool`. 이 기계에 grok이 없어 실측 못 함. 근거는 grok 문서의 「지우는 변수 목록(`BASH_ENV`·`ENV`·`XAI_API_KEY`·`GROK_AUTH_PATH`)」과 지휘 실측표의 「`TEAMCLAUDE_HUD` 전달: 됨」(같은 상속 경로). cursor는 번들의 `spawn(…,{env:process.env})`로 확인됨. 틀려도 해는 없고(teamgrok 아래 표가 안 나옴) 지시문이 맥 실측을 착지 뒤 지휘 몫으로 정했으므로 낮음.
- 방향: 착지 뒤 맥 실측 항목에 「`teamgrok run` 아래 표 보임 / 맨 `grok` 아래 원래 줄만」 두 장면을 넣는다(cursor도 같은 두 장면).

## 운영 장면 넷

- ① 이미 쌓인 상태: 115e057은 착지 전이라 그 판으로 깔린 설치는 없음(레인은 사용자 설정을 안 씀, 시험은 임시 HOME). 앞 차수 `.statusline.json`에 `notice`가 없는 기록 → `state?.notice !== why`라 한 번 알리고 적음 — **확인함(코드)**. 링크 설정·node 업그레이드 → 시험으로 **확인함**.
- ② 두 번째 실행: 같은 까닭 건너뜀은 알림 0줄(시험 `said once`), 설치 뒤 `present`, 고친 뒤 `installed`·`previous` 유지 — **확인함(시험)**. 실행 환경마다 PATH의 node가 달라 `updated`가 번갈아 일어나면 백업이 그때마다 하나씩 쌓일 수 있으나, wrapper가 PATH의 `node`로 도는 한 같은 node가 찍혀 현실적이지 않음 — 지적 아님.
- ③ 순서 반대: 서버가 설정과 다른 포트로 떠 있으면(`running.port` ≠ 설정 포트) `throughPool` 거짓 → 표 없음. 그 경우 `loadPoolStatus`도 설정 포트를 읽어 원래부터 표가 없었으므로 회귀 아님 — **확인함(코드 `index.js:5057·5211`, `render.js proxyTarget`)**. 쓰기 실패 시 기록 되돌린 뒤 `notice` 적기 순서 — 코드로 **확인함**. Herdr 아래(`TEAMCLAUDE_HUD`) → 표 없음은 그대로.
- ④ 외부 가정: cursor 상태 줄 환경 상속 = 번들 읽기 **확인함**. grok 상속 → **지적(낮음 3)**. cursor OpenAI 레인(`CURSOR_API_ENDPOINT=http://localhost:<port>/teamcursor-lane`)은 `throughPool` 참이지만 레인 HOME·`CURSOR_CONFIG_DIR`가 따로라 우리 명령이 설치되지 않고 `-p` 실행 — 영향 없음 **확인함**.

## 자체 점검 대조
- 파일 있음, HEAD 595d603 절 덧붙임. 적힌 호출자(`nodeOnPath` — `update.js:559`·`pool-statusline.js:344`, `installStatusLine` — `index.js:3298`, `throughPool` — `:471`·`:623`)는 `git grep`과 일치. 낮음 3을 고치지 않은 까닭도 적힘. 빠진 것 없음(낮음 2는 옮겨온 규칙이라 「이웃」에 들어갈 일은 아님).

## 지시문 대조
- 새 설정 키·스위치 없음, 런타임 의존성 0, 내장 모듈만, `launcher.py` 이번 차수 무변경, `.skip`·`.only`·TODO 0건.
- 개인 값: diff에 기계 이름·계정·토큰 없음.
- 남긴 프로세스 없음(`pgrep -fl 'tp-pool-statusline/'` 0건, 이 감사는 배경 프로세스를 띄우지 않음). 임시 폴더는 규칙대로 지우지 않음.
