# 감사 atp8j9r-dkdubi — tp-footer-switch @ d83a15a80e21633ff8f51060cc11df490fb319e9 (chw-wsl, 읽기 전용, 2차)

- 범위: `git diff origin/main...d83a15a`(기준 58c7e49 = 지금 origin/main, 커밋 6개). 이번 차수의 새 변경은 `git diff f799d54..d83a15a`(9파일, +115/−23).
- 앞 차수: atp8ikh-fm7hpb (f799d54, 높음 0·중간 2·낮음 5). 지휘 지시 파일은 없다.
- 모델·effort: claude-opus-5-5 · high
- 판정: **높음 0 · 중간 0 · 낮음 4** (앞 차수에서 넘어온 낮음 2건 + 새 낮음 2건)

## 돌려 본 것 (작업 트리는 건드리지 않음, `git status` 깨끗, HEAD = d83a15a)

| 무엇 | 결과 |
|---|---|
| `node --test` hud-footer·hud-render·hud-statusline·update·win32-update·remote | 79개: 통과 76 · 실패 0 · 건너뜀 3(앞 차수와 같은 macOS 전용 update 시험) |
| `npm run test:hud` (test_lifecycle 등 Python, `test_install.sh`, fable-routing) | 모두 통과 |
| `npx eslint@10.15.0 .` | 오류 0 |
| 새 시험이 고치기 전 코드에서 실패하는지 | `git archive f799d54` 사본에 d83a15a의 시험 넷만 넣고 돌림. 결과: node 시험 4개 ✖(키 해석, `--pin` Fable, 부모 사라짐 `[0,'parent']`, 래퍼 렌더러 없음). `test_install.sh` ✖ `failed: JSON.stringify(j) === JSON.stringify({ theme: "dark" })`, 옛 코드는 statusLine이 `…/py-home/.claude/statusline-wrapper.py`를 가리킨 채로 남음. `test_lifecycle.py` ✖ `assert closes == [{"pane": "p-foot"}]`, 옛 코드는 pane.close를 보내지 않음. **새 시험 모두 고치기 전 코드에서 실패함** |
| 상태 줄 래퍼 한 번 그리는 시간 (늦게 읽기로 바뀐 뒤, 프록시 없음) | 63 · 58 · 62 · 59 · 69 ms. 앞 차수 55–73 ms와 같은 수준 |
| rebase 필요 여부 | `merge-base origin/main d83a15a` = origin/main 끝(58c7e49). 그 뒤로 main에 들어온 것이 없다 |

재현에 쓴 임시 폴더는 `mktemp -d`로 만들었고 지우지 않았다. 띄운 프로세스는 모두 `timeout`으로 감쌌다. 끝난 뒤 `pgrep`으로 확인했고 남은 것은 없다.

## 앞 차수 지적 — 고쳐졌는지

| 앞 지적 | 결과 | 근거 |
|---|---|---|
| [중간] 1. 렌더러가 없는 옛 파이썬 설치에 `curl … uninstall.sh \| bash`를 하면 settings.json이 지운 `.py`를 가리킨 채 남음 | **고쳐짐** | `statusline/uninstall.sh:29-42`: 렌더러를 못 읽으면 최소 규칙(첫 낱말, 또는 `node` 다음 낱말을 우리 파일 넷의 실제 경로와 비교)으로 판단한다. `test_install.sh:396-416`이 체크아웃 밖 `bash < uninstall.sh`로 두 경우를 본다. 옛 설치는 statusLine이 지워지고 `.py`도 지워진다. 남의 명령은 그대로 둔다. 둘 다 통과하고, 옛 코드에서는 실패함. 남은 빈틈은 아래 낮음 8 |
| [중간] 2. 실행기가 SIGKILL로 죽으면 창은 Herdr가 닫는다는 가정 | **고쳐짐** | `src/hud/footer.js:457-471`: 부모가 사라지면(`why === 'parent'`, 1초 감시와 tick 둘 다) pane 파일에서 id를 읽고, 파일을 지우고, `herdr-app do pane.close {"pane": id}`를 보낸 뒤(3초 제한, 실패는 무시) 끝난다. 인자 꼴은 실행기(`launcher.py:100`)가 운영에서 쓰는 것과 같다. `test_lifecycle.py` SIGKILL 칸(codex·grok)이 `closes == [{"pane":"p-foot"}]`와 pane 파일이 사라지는지 본다. 남은 것은 아래 낮음 9(실제 Herdr에서 재지 못함) |
| [낮음] 3. `--pin`이 Fable 자동 경로에서도 고정함 | **고쳐짐** | `footer.js:121-123`: `--pin`을 `TEAMCLAUDE_STATUSLINE_INDEX`로 바꿔 `pinnedNumber` 한 규칙을 지난다. 시험 「claude N's pin …」이 fable-reset이면 `> 1. a`, 아니면 `> 2. b`를 본다 |
| [낮음] 4. SGR 마우스 등 CSI가 숫자 키가 됨 | **고쳐짐** | `footer.js:49` `/^\x1b(\[[0-?]*[ -/]*[@-~]\|O.)/`. 시험에 SGR 마우스 누름·뗌, 붙여넣기 표식, DA 응답, SS3 F1을 넣었고 결과는 `['x']`만 남는다. 화살표는 앞 줄(`:45`)이 먼저 잡으므로 회귀가 없다 |
| [낮음] 5. 렌더러를 못 읽으면 보존한 상태 줄까지 사라짐 | **고쳐짐** | `statusline-wrapper.mjs:11-25·52-63`: 우리 모듈을 `try { await import }`로 늦게 읽는다. 실패하면 보존한 명령만 돈다(재진입은 WRAPPED 표식이 막는다). 시험: 렌더러를 지운 뒤 `ORCA\n` |
| [낮음] 6. statusLine에 절대 node 경로 | 그대로(낮음, 아래 6) | — |
| [낮음] 7. 범위 밖 `src/remote.js` 표시 없음 | 그대로(낮음, 아래 7) | — |

## 지적

### [낮음] 6. (앞 차수에서 넘어옴) statusLine 명령에 버전이 붙은 node 절대 경로가 박힐 수 있음
- 위치: `statusline/install.sh`(`command -v node`), `src/update.js` `nodeOnPath`
- 이번 커밋에서 바뀌지 않았다. 앞 보고서의 고치는 방향 그대로다. 12대에서 문제가 없으면 기록만 해 둔다.

### [낮음] 7. (앞 차수에서 넘어옴) 범위 밖 `src/remote.js`가 `src/hud/render.js`를 import함, 「작업 중 발견해 함께 고침」 표시 없음
- 위치: `src/remote.js:9`·`:118-119`
- 이번 커밋에서 바뀌지 않았다. 완료 보고에 범위 밖 수정으로 적는 것과, 3단계 때 의존 방향을 정하는 것으로 충분하다.

### [낮음] 8. uninstall.sh 대체 규칙이 「우리 상태 줄」 규칙의 두 번째 사본이고, 따옴표가 이어 붙은 낱말을 못 읽음
- 위치: `statusline/uninstall.sh:36-41`. 대조: `src/hud/render.js:628-651`(`commandScript` → `shellWords`, `realPath`는 없는 파일도 실제 폴더 + 이름으로 풂)
- 무엇이 틀렸나:
  - 대체 규칙은 `/'([^']*)'|"([^"]*)"|(\S+)/g`로 낱말을 자른다. 옛 설치기는 명령을 `shlex.quote(wrapper_path)`로 썼다. 그래서 경로에 `'`가 있으면 명령이 `'…it'"'"'s/.claude/statusline-wrapper.py'`처럼 여러 조각으로 이어 붙는데, 대체 규칙은 그 첫 조각만 경로로 본다. 결과는 「not ours; leaving it as-is」이고, 아래 `rm -f`는 `.py`를 지운다. 곧 1차 중간 1과 같은 결과가 이 좁은 경우에 남는다.
  - 규칙이 render.js와 uninstall.sh 두 곳에 생겨 「규칙 한 벌」에서 벗어난다. 없는 파일을 푸는 방식도 서로 다르다.
- 근거(재현, 대체 규칙만 떼어 같은 입력으로 돌림):
  ```
  "lain/.claude" shlex: true  node mjs: true      ← 보통 경로
  " ace/.claude" shlex: true  node mjs: true      ← 빈칸 든 경로
  "it's/.claude" shlex: false  node mjs: false    ← ' 든 경로: 우리 것을 못 알아봄
  ```
  저장소의 `test_install.sh`도 `WEIRD_HOME="$TEST_DIR/a b'\"c"`를 쓴다. 그래서 이런 HOME은 저장소가 다루는 경우로 본다. 다만 옛 파이썬 설치를 그런 HOME에서 curl로 지우는 일은 드물어 낮음이다.
- 고치는 방향: 셋 중 하나.
  - 대체 규칙에서 낱말을 붙은 조각까지 합쳐 읽는다(셸 낱말 규칙: 빈칸이 나올 때까지 따옴표 조각을 이어 붙임).
  - 렌더러가 없을 때 install.sh처럼 `REPO_RAW`에서 `src/hud/render.js`를 받아 같은 규칙을 쓴다.
  - 판단하지 못하면 `.py`를 지우지 않는다.
  - 시험: `'`가 든 `CLAUDE_DIR`로 test_install.sh의 새 칸을 한 번 더 돈다.

### [낮음] 9. 하단 줄이 「자기 pane」을 닫는 것이 실제 Herdr에서 되는지는 재지 못함(가짜 `herdr-app`만 덮음)
- 위치: `src/hud/footer.js:466-468`, `docs/install/HUD.md:125-127`
- 무엇이 틀렸나: 실행기는 늘 **다른** pane(하단 줄)을 닫는다. 이번 고침은 하단 줄이 자기가 도는 pane에 `pane.close`를 보내는 첫 사용이다. Herdr가 이것을 받아 pane을 닫는지, 닫으면서 같은 프로세스 그룹의 `herdr-app` 자식을 먼저 끊어도 요청이 처리되는지는 시험이 가짜 `herdr-app`으로만 본다. 이 기계(chw-wsl)에는 `herdr-app`이 없어 실제로 재지 못했다.
- 실패해도 되돌아가는 곳이 1차 이전 동작이다(프로세스는 1초 안에 끝나고, pane 파일도 지운다). 그래서 회귀는 없고 낮음이다.
- 고치는 방향: 지휘가 배포 뒤 맥 Herdr에서 한 번 확인한다. 하단 줄이 붙은 상태에서 실행기 pid를 `kill -9` → 3초 안에 하단 줄 pane이 `herdr-app ls`에서 사라지는지 본다. 결과(날짜)를 HUD.md 그 문단에 한 줄 적는다.

## 확인함 (지적 없음)

- **새 길이 연 다른 길**:
  - 부모가 사라졌을 때 닫는 길은 `why === 'parent'`일 때만 돈다. 신호로 끝날 때(SIGTERM·SIGHUP·SIGINT, 실행기가 정상적으로 pane.close를 먼저 보냈을 때)는 `finish(0)`이라 다시 닫지 않는다. 그래서 정상 종료에서 pane.close가 두 번 나가지 않는다.
  - pane 파일은 닫기 **전에** 지운다. 그래서 Herdr가 pane을 닫으며 하단 줄을 바로 죽여도 파일은 남지 않는다.
  - Herdr 밖(pane 파일 없음, id 없음)에서는 아무것도 보내지 않는다.
- **래퍼 늦게 읽기**: 우리 모듈이 없으면 `ours?.render.isOurStatusLine`이 undefined이고, 보존한 명령을 그대로 돈다. 보존한 명령이 우리 래퍼로 되돌아와도 `WRAPPED` 표식이 바깥 한 번만 찍게 막는다(같은 시험의 앞 칸이 통과). `statusLine` 자체가 던져도 `try`로 받아 보존한 줄은 찍힌다. 그리기 시간은 위 표대로 달라지지 않았다.
- **CSI 정규식**: 매개변수 0x30–0x3F, 중간 0x20–0x2F, 끝 0x40–0x7E를 쓴다. ECMA-48 CSI 문법과 같다. `\x1bO.`(SS3)도 한 덩어리로 버린다. 다만 Esc 바로 뒤에 Shift+O를 같은 조각으로 치면 그 키도 함께 버려진다. 하단 줄 키에 `O`가 없어 영향이 없다.
- **문서**: CLAUDE.md 「Footers and status lines」의 footer.js 줄과 HUD.md 수명 문단이 새 동작(자기 pane 닫기, pane 파일 지우기, Herdr 자동 닫기에 기대지 않음)으로 고쳐졌다.
- **운영 상태 넷 (이번 차수의 새 동작)**:
  - ① **깔리는 순간 쌓인 상태**: 이 레인은 아직 착지 전이다. 그래서 새 하단 줄이 이미 떠 있는 기계는 없다. 앞 차수가 확인한 옛 파이썬 하단 줄·상태 줄의 이행 경로는 이번 커밋이 바꾸지 않았다. 옛 파이썬 설치에서 curl로 uninstall하는 길은 이제 statusLine을 지운다(시험 통과). 남은 빈틈은 낮음 8.
  - ② **두 번째 실행**: pane 파일은 실행마다 `mkstemp`로 새 이름이고, 하단 줄이 끝날 때 지운다. 그래서 옛 id를 다음 실행이 읽지 않는다. uninstall을 두 번 돌리면 두 번째는 settings에 우리 명령이 없어 「not ours」로 지나간다. `rm -f`는 없는 파일에 오류를 내지 않는다.
  - ③ **순서가 반대일 때**: 실행기의 정상 `pane.close`와 하단 줄의 부모 감시가 엇갈릴 수 있다. 실행기가 먼저 닫으면 하단 줄은 신호로 끝난다(`finish(0)`, 닫기 없음). 실행기가 닫지 못하고 죽으면 하단 줄이 닫는다. 실행기가 하단 줄의 pane id를 쓰기 전에 죽으면 파일이 비어 id가 없고, 하단 줄은 프로세스만 끝낸다. 그 pane은 남을 수 있지만, 그 틈은 split 응답과 파일 쓰기 사이의 밀리초 단위다.
  - ④ **바깥 동작 가정**: `herdr-app do pane.close {"pane": id}` 인자 꼴의 근거는 실행기가 운영에서 쓰는 같은 호출(`launcher.py:100`)이다. 자기 pane 닫기를 실제로 재지는 못했다(낮음 9).
- **범위·규칙**: 이번 커밋이 고친 파일은 모두 지시문 「파일:」 안이거나 그 시험·문서(CLAUDE.md는 지시문이 고치라 한 절)다. 스위치·환경 변수를 새로 두지 않았다. 의존성 0을 지켰다(`node:child_process`·`node:fs` 내장만 더함). 새 전역 없이 lint를 통과한다. 같은 문제를 두 번째 고친 것은 없다. 앞 지적을 처음 고친 것이다.
