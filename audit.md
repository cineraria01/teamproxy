# 감사 atp8ikh-fm7hpb — tp-footer-switch @ f799d5420a1d763cf48105209a616934822268ab (chw-wsl, 읽기 전용)

- 범위: `git diff origin/main...f799d54` (기준 58c7e49 = origin/main, 커밋 5개, 31파일 +4987/−2571)
- 모델·effort: claude-opus-5-5 · high
- 판정: **높음 0 · 중간 2 · 낮음 5**

## 돌려 본 것 (작업 트리는 건드리지 않음)

| 무엇 | 결과 |
|---|---|
| `node --test` hud-footer·hud-render·hud-statusline·update·win32-update·remote·priority-order-truth | 94개: 통과 91 · 실패 0 · 건너뜀 3 (건너뜀 3개는 원래부터 macOS 전용인 update 시험) |
| `npm run test:hud` (실행기 수명 Python, `statusline/test_install.sh`, fable-routing) | 모두 통과 (23 s) |
| `npx eslint@10.15.0 .` | 0 |
| 골든이 진짜 옛 출력인지 | 1ad88f6의 `capture.py`를 **origin/main의 파이썬 코드**로 임시 폴더에서 다시 돌림 → `16 scenarios, 92 golden renders`. golden.json·scenarios.json 둘 다 저장소 사본과 바이트까지 같음 |
| 새 시험이 고치기 전 코드에서 실패하는지 | f799d54 사본에 origin/main `src/update.js`만 넣고 돌림 → 「an install still on the Python status line …」 ✖ (기대대로 실패). footer·render 시험은 origin/main에 모듈이 없어 당연히 실패함 |
| 상태 줄 그리기 시간 (가짜 상태 서버, 계정 6개, 래퍼 포함) | 60 · 55 · 55 · 57 · 73 ms, 캐시 적중 53 ms (설계 실측: 설치본 전체 136 ms) |

재현용으로 띄운 가짜 서버는 기록해 둔 pid로 끝냈다(`kill -0` → 「srv gone」). 남은 프로세스는 없다.

---

## 지적

### [중간] 1. 옛 파이썬 설치에서 문서대로 `curl … uninstall.sh | bash`를 하면 settings.json이 지워진 파일을 가리킨 채로 남음 (회귀)
- 위치: `statusline/uninstall.sh:13-31`(렌더러를 못 읽으면 「left as-is」로 넘어감), `:91-98`(그래도 `.py` 둘을 지움)
- 무엇이 틀렸나: 새 uninstall.sh는 「우리 상태 줄인가」를 `teamclaude-render.mjs`(설치본) 또는 체크아웃의 `../src/hud/render.js`로 판단한다. 아직 파이썬 판인 기계에는 `teamclaude-render.mjs`가 없다. 또 README가 안내하는 `curl -fsSL …/statusline/uninstall.sh | bash`(`statusline/README.md:163`, `:329`)는 체크아웃이 아니다. 그래서 settings.json은 그대로 두는데, 아래 `rm -f`는 그대로 돌아 `statusline-wrapper.py`·`statusline-teamclaude.py`를 지운다. 결과적으로 Claude Code의 `statusLine.command`가 없는 파일을 가리킨다. origin/main의 uninstall.sh는 같은 상황에서 statusLine을 지우고 백업을 남겼다.
- 근거(재현, 임시 HOME):
  ```
  # 새 uninstall.sh (bash < statusline/uninstall.sh)
  statusLine left as-is: the TeamClaude renderer (teamclaude-render.mjs) is missing
  Removed TeamClaude status line files from …/home/.claude
  settings.json → "statusLine": {"type":"command","command":"…/.claude/statusline-wrapper.py",…}   ← 파일은 지워짐
  ls → settings.json 하나만 남음

  # 같은 상황에서 origin/main의 uninstall.sh
  statusLine removed in …/settings.json (backup: …/settings.json.bak-20261129-080535-793325)
  settings.json → {"theme": "dark"}
  ```
  `statusline/test_install.sh`의 uninstall 시험은 모두 체크아웃에서 돌리거나 Node 설치를 대상으로 해서 이 경우를 덮지 않는다.
- 고치는 방향: 렌더러를 못 읽으면 파일도 지우지 않고 0이 아닌 코드로 끝낸다(「무엇을 하라」 한 줄과 함께). 또는 uninstall.sh 안에 Python·Node 두 쌍의 파일 이름을 비교하는 최소 규칙을 두어 렌더러 없이도 판단한다. 시험: 옛 파이썬 설치(렌더러 없음)에 체크아웃 밖에서 `bash < uninstall.sh`를 돌린 뒤, statusLine이 지워졌거나 파일이 남아 있는지 본다.

### [중간] 2. 「실행기가 SIGKILL로 죽으면 창은 Herdr가 닫는다」는 가정인데 근거도 시험도 없음 (고아 결함의 절반이 그 가정에 걸림)
- 위치: `src/hud/footer.js:177-185`·`:474-479`(부모가 없으면 `process.exit`만 함), `docs/install/HUD.md:124-126`(「창은 Herdr가 닫습니다」), `src/hud/launcher.py:153-158`(pane 파일은 `close()`에서만 지움)
- 무엇이 틀렸나: 원 지시문이 없애라고 한 결함은 「빈 CLI 창 아래에 하단 줄 창이 계속 남는다. 반복하면 쌓인다」이다. 새 코드는 하단 줄 **프로세스**가 끝나는 것까지만 보장한다. 창이 사라지는지는 「`pane.split` argv 프로그램이 끝나면 Herdr가 그 pane을 닫는다」는 바깥 동작에 맡긴다.
  - 저장소에는 그것을 잰 기록이 없다. 시험(`test_lifecycle.py`, `hud-footer.test.js`)은 가짜 `herdr-app`만 쓴다.
  - 정상 경로에서 실행기는 지금도 `pane.close`를 직접 부른다. `~/.claude/docs/herdr.md`에는 「종료 되었는데 닫아지지 않은 세션」을 hc-sweep으로 치우는 절도 있다. 어느 쪽도 자동으로 닫힌다는 근거가 되지 않는다.
  - SIGKILL 경로에서는 `$TMPDIR/teamproxy-footer-*.pane` 파일도 남는다(작음).
- 근거: 코드와 문서를 읽어 확인함. 이 기계(chw-wsl)에는 Herdr 창이 없어 실제로 재지 못했다. 지시문 「깔리는 순간의 운영 상태」 ④의 「가정인데 시험이 덮지 않음」 → 중간.
- 고치는 방향: 하단 줄은 자기 pane id를 이미 안다(`--pane-file`에서 읽어 둠). 부모가 사라진 것을 보면 끝나기 전에 `herdr-app do pane.close {"pane": <자기 id>}`를 한 번 보내고(시간 제한, 실패는 무시), pane 파일도 지운다. 그러면 Herdr의 자동 닫기 여부와 상관이 없어진다. 시험: 가짜 `herdr-app`으로 「부모 SIGKILL → 하단 줄이 자기 pane에 pane.close를 보내고 pane 파일이 사라짐」을 본다. 자동 닫기를 믿기로 한다면, 맥 Herdr에서 잰 결과를 HUD.md에 날짜와 함께 적는다.

### [낮음] 3. `--pin`이 Fable 자동 경로(`routingPolicy: "fable-reset"`)에서도 `>`를 고정 계정에 붙임 (상태 줄과 어긋남)
- 위치: `src/hud/footer.js:119` `pinned: pin ?? pinnedNumber(env, state.data)`. 대조: `src/hud/render.js:521-526` `pinnedNumber`(fable-reset이면 고정을 버림), 옛 `statusline-teamclaude.py:667-668`
- 근거(재현): 같은 상태(`routingPolicy: fable-reset`, 지금 계정 `a`)에서 상태 줄 쪽 `pinnedNumber({TEAMCLAUDE_STATUSLINE_INDEX:"2"})`는 `> 1. a`인데, `createFooter({pin:2})`는 `> 2. b`다. 실행기가 이번에 새로 `--pin`을 넘기기 시작해서 생긴 어긋남이다(전에는 하단 줄이 코어 환경을 받아 고정이 없었음).
- 고치는 방향: `pinned: state.data?.routingPolicy === 'fable-reset' ? null : (pin ?? pinnedNumber(env, state.data))`처럼 같은 규칙을 한 곳에서 쓴다(`pinnedNumber`가 명시적 값도 받게 하는 것도 방법). 시험 한 칸을 더한다.

### [낮음] 4. 키 해석이 `<`·`?`·`>` 매개변수가 붙은 CSI(SGR 마우스 보고 등)를 숫자 키로 풀어 명령을 보냄
- 위치: `src/hud/footer.js:47` `/^\x1b\[[0-9;]*[~A-Za-z]/`
- 근거(재현): `parseKeys("\x1b[<0;12;3M")` → `["esc","[","<","0",";","1","2",";","3","M"]`. 데이터 처리기가 키를 차례로 기다리며 돌기 때문에, 이런 열 하나가 들어오면 `1`·`2`·`3` 계정에 차례로 「맨 앞으로」 POST가 나간다. 하단 줄은 마우스 보고를 켜지 않으므로, 보통 터미널이라면 이런 열이 오지 않는다. 다만 Herdr가 마우스를 어떻게 넘기는지는 설계에서도 「미확인」으로 남겼다.
- 고치는 방향: CSI 전체 문법 `/^\x1b\[[0-?]*[ -/]*[@-~]/`(매개변수 바이트 0x30–0x3F)로 한 덩어리를 통째로 버린다. 시험에 SGR 마우스와 붙여넣기 표식을 더한다.

### [낮음] 5. Node 래퍼가 우리 상태 줄을 같은 프로세스에서 돌려, 렌더러를 못 읽으면 보존한 상태 줄까지 함께 사라짐
- 위치: `statusline/statusline-wrapper.mjs:49`(정적 import), `statusline/statusline-teamclaude.mjs:17`(최상위 `await import`)
- 무엇이 틀렸나: 옛 파이썬 래퍼는 우리 상태 줄을 자식 프로세스로 돌리고 stderr를 버렸다. 그래서 그쪽이 깨져도 사용자가 원래 쓰던 상태 줄은 찍혔다. 지금은 `teamclaude-render.mjs`가 없거나, 손으로 고쳐 `syncStatusline`이 `local`로 남긴 옛 판이라 export가 모자라면 래퍼 전체가 import 단계에서 죽는다. 그러면 아무것도 찍히지 않는다.
- 고치는 방향: 래퍼에서 `statusline-teamclaude.mjs`를 `try { await import(...) }`로 늦게 읽는다. 실패하면 보존한 상태 줄만 찍는다.

### [낮음] 6. statusLine 명령에 절대 node 경로를 박음: 버전 붙은 경로(nvm 등)에서는 node 판을 지우면 상태 줄이 끊김
- 위치: `statusline/install.sh:25`·`:131`(`command -v node`를 그대로 씀), `src/update.js` `nodeOnPath`(PATH에 없으면 `process.execPath`로, Homebrew Cellar처럼 판이 붙은 경로가 될 수 있음)
- 근거: 이 기계에서는 `/home/ciner/.local/bin/node`가 안정된 링크라 문제가 없다. nvm 사용자라면 `~/.nvm/versions/node/v22.x/bin/node`가 기록된다. 옛 파이썬 판은 shebang(`#!/usr/bin/env python3`)이라 이 문제가 없었다.
- 고치는 방향: 래퍼는 이미 `#!/usr/bin/env node`에 실행 권한이 있다. 명령을 래퍼 경로만으로 두거나, 기록한 경로에 판 번호가 보이면 경고 한 줄을 낸다. 지금 12대에서 문제가 없다면 기록만 해 둔다.

### [낮음] 7. 지시문 「파일:」 밖인 `src/remote.js`를 고쳤는데 표시가 없음, 서버 본체가 `src/hud/render.js`에 기대게 됨
- 위치: `src/remote.js:9`·`:118-119`(`accountState`를 `./hud/render.js`에서 가져와 다시 내보냄)
- 무엇이 틀렸나: 규칙을 한 벌로 합친 것은 맞다(「있는 것 먼저」). 그러나 범위 밖 파일이고 커밋에 「작업 중 발견해 함께 고침」 표시가 없다. 이제 프록시 서버(`index.js` → `remote.js`)가 상태 줄용으로 `~/.claude`에 복사되는 모듈을 import한다. 그래서 render.js를 고치면 서버도 깨질 수 있다. 다만 `git archive … src`, 앱 번들(`src/` 전체), Windows 클론이 모두 `src/hud/`를 담는 것은 확인했다.
- 고치는 방향: 보고에 범위 밖 수정으로 적는다. 의존 방향이 마음에 걸리면 `accountState`를 render.js와 remote.js가 함께 쓰는 작은 모듈로 옮기는 것은 3단계 때 정한다.

---

## 확인함 (지적 없음)

- **합격 기준 1~8**: 시험 이름 「기준 N」으로 모두 있다. 1·2는 실제 `node src/index.js server`와 가짜 업스트림을 쓰고, `Connection moved from "lt-1" to "lt-5"` 로그와 재평가 뒤에도 lt-5인 것을 본다. 3은 POST 0건과 설정 파일이 그대로인지 본다. 4는 설정에서 `priority`가 지워지고 `#` 배지가 사라지는지, 5는 키 없는 POST 401·하단 줄 POST 200·화면에 키/토큰/ESC가 없는지, 6·7·8도 있다. 모두 통과.
- **함께 없애야 할 결함**: 고아(부모 pid 1초 감시, 프로세스는 끝남. 창은 지적 2 참고), 높이 고정(하단 줄이 TIOCGWINSZ로 스스로 맞춤, 늘고 주는 것과 4회 상한을 시험함, 실행기의 보정 루프와 「키우기만」 예외를 지움), 지난 `rateLimitedUntil` 안 보임, 이름 ASCII, 이상한 상태 응답은 `TC down`, 캐시 0600과 자기 uid만 믿음, `CLAUDE_CONFIG_DIR` 넘김, 비 Codex `--` 하위 명령, 정렬 대체 규칙 삭제(order 없으면 받은 차례), 낡은 모델 주석 정리. 각각 시험이 있고 통과한다.
- **2초마다 프로세스 새로 띄우기**: Claude 하단 줄은 `fetchStatus`와 `claudeRows`를 같은 프로세스에서 돈다. Claude 표를 그리는 코드는 `render.js` 한 벌이다.
- **보안**: `localRequest`는 `127.0.0.1`과 `agent:false`를 쓴다. `http.request`는 리다이렉트를 따라가지 않고 환경 프록시를 읽지 않는다. 키는 헤더로만 보내고, Origin을 보내지 않아 교차 출처 검사에 걸리지 않는다. 서버 API는 새로 만들지 않았다. 하단 줄은 설정 파일을 쓰지 않는다(프로필 캐시만 0600 임시 파일 + rename).
- **번호 n**: 서버의 `/teamproxy/accounts/<n>`은 `accountManager.accounts[n-1]`이고, `/teamclaude/status` 배열과 같은 순서다(`src/server.js:2063`). 키를 누른 순간 다시 읽고, 이름으로 찾고, 본문에 `name`을 넣는다. 409 `account_changed`(문자열·객체 두 꼴)와 옛 서버(name 무시)를 둘 다 시험한다.
- ① **깔리는 순간 쌓인 상태**: 옛 설치본에서 `update`를 하면 옛 코드의 syncStatusline이 돈다. 이때 `.py` 둘은 대상 커밋에 없어 「skipped」로 그대로 두고, selector·autoupdate만 새 판(node 사용)이 되며, sha 표식은 쓰지 않는다. `syncStatusline`은 「이미 최신」이어도 매번 돌기 때문에(`src/update.js:116`) 다음 update가 새 코드로 설정을 바꾼다. 확인함. 이미 떠 있는 파이썬 하단 줄은 메모리에 올라간 채 계속 돈다. 다만 Claude 하단 줄은 `~/.claude/statusline-teamclaude.py`를 부르므로, 다음 동기화가 그 파일을 지우면 그 세션의 하단 줄이 오류 줄로 바뀐다. 새로 띄우면 풀리고, 설계 8절이 받아들인 범위라 지적하지 않는다.
- ② **두 번째 실행**: update는 첫 동기화에서 설정을 바꾸고, 두 번째에 포크가 아는 바이트의 `.py`만 지운다. 손으로 고친 `.py`나 남의 명령은 그대로 둔다(시험 2개, 통과). install.sh는 이미 Node였을 때만 `.py`를 지운다(test_install.sh 통과). pane 파일은 `mkstemp`로 실행마다 새 이름이다.
- ③ **순서가 반대일 때**: tp-fix-server-forward(409 계약)가 먼저 착지하든 나중에 착지하든 하단 줄은 동작한다(두 경우 모두 시험함). tp-fix-test-infra의 `herdr-verify.sh`(lint + npm test + test:hud)는 rebase로 받았고, README를 거기에 맞췄다.
- ④ **바깥 동작 가정**: Herdr가 argv를 끝낸 pane을 닫는다는 것 → 지적 2. 자동 갱신은 `curl …/statusline/install.sh | bash`로 돈다. 이때 `SRC_DIR=/dev`라 새 `REPO_RAW`(저장소 뿌리)에서 `src/hud/render.js`를 받는다. 코드로 확인함.
- **스위치 금지**: 옛 파이썬으로 돌아가는 설정이나 환경 변수가 없다. **의존성 0**: Node 내장만 쓴다. `package.json`은 `test:hud` 줄만 바뀌었다.
- **작업 중 발견해 함께 고침**: `test_install.sh`의 `.hushlogin`(Ubuntu sudo 안내문). 343075c 커밋 글에 표시가 있다.
