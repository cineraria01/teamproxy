# 감사 보고 — `tp-node26-only` (`6b41d42ac8a075578787677414b3b91b022fa750`)

- 감사 대상: `origin/main...6b41d42ac8a075578787677414b3b91b022fa750` (1차, 읽기 전용)
- 작업 트리: `/Users/cineraria/src/teamproxy.wt/tp-node26-only`
- 자체 점검: `~/.local/share/hc-fill/reports/tp-node26-only.precheck.md` 확인함 (HEAD 일치, 호출자·이웃·운영 장면·바깥 가정 모두 사실과 부합)
- 판정: **높음 0 · 중간 0 · 낮음 0** (지적 없음)

## 확인한 내용

### 1. 원 지시문 범위·완료 조건 대조
- **서버 시작 거절 (`src/config.js`, `src/index.js`)**:
  - `MIN_NODE_MAJOR = 26`, `parseNodeMajor`, `runtimeNodeVersion`, `nodeVersionError`를 `src/config.js`에 추가. 테스트 전용 주입(`TEAMPROXY_NODE_VERSION`)은 `src/platform.js`의 `TEAMPROXY_APP_PLATFORM`과 동일하게 `NODE_TEST_CONTEXT` 하에서만 적용되고 운영 실행에서는 무시됨을 확인.
  - `src/index.js`의 `assertSupportedServerNode()`가 `serverCommand()` 최상단(`loadOrCreateConfig()` 이전)에서 실행되어 `server`, 무인자 기본 실행, `--log-to`, 다섯 풀(`teamclaude`/`codex`/`agy`/`grok`/`cursor`), 감독 및 워커(`TEAMCLAUDE_SUPERVISED_WORKER=1`) 모두를 Node < 26에서 차단하고 한 줄 영/한 안내(현재 판·필요 판·설치/래퍼 안내)를 stderr에 출력 후 종료 코드 1로 끝냄.
  - `restartCommand()`에서도 `exitThroughService('restart')` 직후·`stopRunningServer()` 이전에 `assertSupportedServerNode()`를 호출해, 무감독 재시작 시 구형 Node 때문에 기존 정상 서버를 먼저 종료하지 않음.
  - `status`, `status --json`, `accounts`, `accounts --json`, `help`, `--version` 등 클라이언트 명령은 차단하지 않음.
- **`package.json` 및 CI**:
  - `package.json`의 `engines.node`가 `>=26`으로 갱신됨.
  - `.github/workflows/tests.yml`의 Ubuntu 매트릭스와 Windows 잡 모두 Node 26으로 정렬됨.
- **설치기 (`scripts/install_teamcodex.py`, `scripts/install-win.mjs`)**:
  - `scripts/install_teamcodex.py` (`scripts/install.py`가 호출): 기존 설치기 구조를 유지하면서 `npm install` 및 래퍼 작성 이전에 `check_node_version(shutil.which('node'))`로 `node -v`를 검증하고, 26 미만·비정상 출력·실패 시 동일한 영/한 한 줄 안내로 `SystemExit` 종료.
  - `scripts/install-win.mjs`: `parseArgs(argv)` 직후 `nodeVersionError(runtimeNodeVersion(env))`로 검증해, 래퍼·설정·작업 스케줄러·상태줄을 건드리기 전에 `--dry-run` 포함 거절(`--help`는 유지).
- **문서 (`docs/install/`, `README.md`, `CONTRIBUTING.md`, `CLAUDE.md`)**:
  - `docs/install/INSTALL-ALL.md`, `INSTALL-WINDOWS.md`, `SETUP.md`, `APP-INSTALL.md` 등에 「Node 26 필요」 및 시작 거절 조건을 일관되게 반영했고, `test/docs-consistency.test.js`도 26 하한으로 갱신됨.
- **금지 사항 준수**:
  - `configureHttp1FetchDispatcher` 미수정 확인.
  - 커밋 제목 머리 `tp-node26-only:` 준수 확인.

### 2. 검증 실행 결과
- **원본(`origin/main`) 실패 재현**: `git archive origin/main` 임시 복사본에 `test/node-version-guard.test.js`를 넣어 실행.
  - 그대로 실행 시 `src/config.js`의 `MIN_NODE_MAJOR` 부재로 실패.
  - 단위 import를 제외한 행동 시험 4건(`server subcommand`, `package.json`, `scripts/install-win.mjs`, `scripts/install.py`) 실행 시 4/4 모두 기대한 대로 실패(구형 Node에서 서버가 거절되지 않고 진행, `engines.node`가 `>=20.19.0`, 두 설치기가 Node 24.19.0에서 정상 설치 진행).
- **수정본(`6b41d42`) 시험 및 Lint**:
  - `node -v` → `v26.13.0`
  - `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test --import ./test/helpers/orphan-guard.js test/node-version-guard.test.js test/docs-consistency.test.js test/config.test.js` → 전부 통과 (`test/node-version-guard.test.js` 10/10, `test/docs-consistency.test.js` 10/10, `test/config.test.js` 34/34).
  - `env -i PATH="$PATH" HOME="$HOME" TMPDIR="$TMPDIR" node --test --import ./test/helpers/orphan-guard.js test/install-win.test.js` → 18/18 통과 (참고: 첫 실행에서 현재 agy 세션의 `TEAMAGY_AGY_BIN` 상속으로 `install-win.test.js:94` 1건이 걸렸으나 `env -i`에서 18/18 통과 확인).
  - `python3 test/hud/test_install.py` → 통과 (`PASS: pinned proxy install, separate wrapper, spaces`).
  - `npx --yes eslint@10.15.0 src/config.js src/index.js scripts/install-win.mjs test/node-version-guard.test.js test/docs-consistency.test.js` → 오류·경고 0.

### 3. 깔리는 순간의 운영 상태 점검
- ① **이미 쌓여 있는 상태에 처음 돌 때 — 확인함(근거)**:
  - 무감독 `restart`는 `stopRunningServer()` 전에 Node 버전을 검사해 기존 정상 서버를 끄지 않음(`src/index.js:2696-2698`, `test/node-version-guard.test.js`).
  - `server` 거절은 `loadOrCreateConfig()` 이전이라 설정·상태 파일을 새로 만들거나 덮지 않음(`src/index.js:439-449`, `test/node-version-guard.test.js`).
  - `scripts/install.py`는 PATH에 기존 `teamcodex`가 있으면 기존 래퍼를 보존(`scripts/install_teamcodex.py:88-91`, `test/hud/test_install.py`).
  - 구형 Node 기계에 `<pool> update`가 적용되더라도 새 서버가 즉시 exit 1로 거절되어 `restartAndVerify` 실패 → `restoreFiles` 자동 복구 경로(`src/update.js:215-246`)로 안전하게 되돌아감.
- ② **같은 길이 두 번째 돌 때 — 확인함(근거)**:
  - `scripts/install.py`·`scripts/install-win.mjs` 모두 Node < 26 거절 시 래퍼·설정·작업·npm 설치본을 남기지 않으므로, Node 26 설치 후 재실행이 깨끗하게 성공함(`test/node-version-guard.test.js`에서 `r24` → `rBroken` → `r26` 동일 prefix 연속 실행 검증, `install-win.mjs` 부작용 없음 단언).
- ③ **순서가 반대일 때(감독·워커·클라이언트 엇갈림) — 확인함(근거)**:
  - 감독이 구형 Node로 반복 기동해도 stderr 한 줄 오류 후 즉시 exit 1이므로 `teamproxy-hc-server`의 스핀 백오프 및 마지막 5줄 로그 수집과 맞물리며, 워커(`TEAMCLAUDE_SUPERVISED_WORKER=1`)만 구형 Node로 기동돼도 `serverCommand()` 첫 줄에서 동일하게 거절됨(`test/node-version-guard.test.js`).
  - 클라이언트 명령(`status`/`accounts`) 및 이미 떠 있는 Node 26 서버에 붙는 경로는 구형 Node에서도 차단하지 않음(`src/index.js:352,360,2475`, `test/node-version-guard.test.js`).
- ④ **외부 도구·서비스 실제 동작 가정 — 확인함(근거)**:
  - 실제 `node -v` 출력(`v26.13.0`)과 `process.versions.node`(`"26.13.0"`)을 이 기계에서 직접 확인했으며, `parseNodeMajor`/`parse_node_major`가 `v` 접두·semver·프리릴리스(`-`) 및 비정상 문자열 fail-closed를 정확히 처리함.
  - `.github/workflows/tests.yml`의 `actions/setup-node@v4` `node-version: '26'`은 현재 실제 운영 판(`v26.13.0`)과 일치.

```hc-findings
```
