# 감사 atp8epm-91w62p — tp-fix-statusline-install @ 3668838d6b8acd376406b21f2a9d7631757a7222

- 범위: `git diff origin/main...3668838` (커밋 abbabac, 3668838 — 9개 파일, +231/−33). 원 지시문 `tp-fix-statusline-install-run.md`의 「고칠 것」 6항목과 지휘 결정을 대조했다.
- 모델·effort: claude-opus-5-5 · 읽기 전용(코드·커밋·push 없음).
- 판정: **높음 0 · 중간 0 · 낮음 1**

## 항목별 대조 (지시문 「고칠 것」)

| 항목 | 결과 | 근거 |
|---|---|---|
| [높음] 래퍼 자기 재귀 | 고쳐짐. 지휘 결정대로 (1)·(2) 둘 다 했다 | (1) `statusline-wrapper.py:15-17`: `TEAMCLAUDE_STATUSLINE_WRAPPED`가 있으면 바로 끝나고, 이전 명령에만 그 표식을 넣는다(`:50`). (2) install.sh·wrapper·uninstall.sh 셋 다 `shlex.split(cmd)[0]` → `expanduser` → `realpath`로 비교한다. 이미 잘못 저장된 설정(이전 = 우리 래퍼)은 다음 설치 때 `None`으로 고친다(install.sh `elif … is_ours(saved…)`). 제거 스크립트도 그런 값을 되돌리지 않고 statusLine을 지운다 |
| [중간] 명령 따옴표 | 고쳐짐 | `"command": shlex.quote(wrapper_path)`. 보통 경로는 `shlex.quote`를 거쳐도 글자가 같아서, 이미 깔린 기계에서는 settings.json이 다시 쓰이지 않는다 |
| [중간] 설정 키 보존 | 고쳐짐 | 있는 dict를 읽어 `previousStatusLine`만 바꾸고, 바뀐 것이 있을 때만 쓴다 |
| [낮음] 고정 이름 `.bak` | 고쳐짐 | settings·rc·uninstall 모두 `.bak-<YYYYmmdd-HHMMSS-ffffff>`. settings는 내용이 바뀔 때만 백업하고 쓴다 |
| [낮음] 선택기 `$HOME` 끼워 넣기 | 고쳐짐 | `sys.argv[2]`로 넘긴다 |
| [낮음] install.py 「Installed:」 | 고쳐짐 | 지시문은 `install_proxy`가 결과를 돌려주게 하자고 했다. 레인은 그 대신 같은 `shutil.which("teamcodex")`를 앞에서 한 번 본다. 같은 프로세스·같은 PATH에서 같은 조건을 보니 결과가 같고, diff가 더 작아 받아들일 만하다 |
| autoupdate 주석 | 고쳐짐 | 「Off by default; opt in with autoUpdate true」 |
| statusline-teamclaude.py 손대지 않기 | 지켜짐 | diff에 없다 |

## 돌려 본 시험

- `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE npm run test:hud` (3668838 작업 트리) → **rc=0**. 끝 줄은 `install-fable-routing: ok`, 2분 16초.
- 새 시험이 고치기 전 코드에서 실패하는지 확인했다. `git archive 3668838`로 만든 사본에서 파일 하나만 `git show origin/main:<파일>`로 되돌려 돌렸다. 작업 트리는 건드리지 않았다.
  - 전부 옛 코드 → L72 `test ! -e …/settings.json.bak`에서 실패(rc=1)
  - 옛 `statusline-wrapper.py`만 → L377 `test 6 -eq 1`에서 실패. 이전 명령이 5단계까지 재귀했다
  - 옛 `uninstall.sh`만 → L388 `assert "statusLine" not in settings`에서 실패
  - 옛 `teamclaude-selector.sh`만 → `TeamClaude account number not found: 2`가 나오고 rc=2
  - 옛 `install.sh`만, 백업 검사를 빼고 → L289 `/bin/sh: syntax error: unexpected end of file`. 따옴표 시험도 빼고 다시 돌리면 L316 `AssertionError: {"previousStatusLine": {"type": "command", …`. 링크 재설치 시험이 옛 코드에서 실패한다
  - 옛 `scripts/install.py` → `test/hud/test_install.py`가 rc=1
- `npm test`와 `npm run lint`는 돌리지 않았다. diff에 JS 파일이 없다.
- 재현용으로 띄운 프로세스는 남지 않았다(`pgrep` 결과 0). 시험 안의 상태 서버는 `kill`·`wait`·`trap`으로 정리된다.

## 운영 상태 (①~④)

- ① 깔리는 순간 이미 쌓여 있는 상태 — **확인함**.
  - 재귀 설정이 이미 든 기계: `src/update.js:548`의 `STATUSLINE_ASSETS`에 `statusline-wrapper.py`가 들어 있다. 그래서 `<풀> update`만 돌아도 새 래퍼가 깔리고, 표식과 realpath 비교가 사슬을 바로 끊는다. 설정 값은 다음 install.sh(자동 갱신 포함) 때 `None`으로 고쳐진다. 시험 L338~346이 이 길을 덮는다.
  - 옛 `settings.json.bak`: 지우지도 덮지도 않는다.
  - 옛 날 경로 명령: realpath 비교가 우리 것으로 알아본다.
- ② 두 번째 실행 — **확인함**. 같은 HOME에 두 번 설치해도 settings 백업은 1개이고 그 안은 사용자 원본이다(시험 L71~78). 두 번째 제거는 「not ours」로 끝난다.
- ③ 순서가 반대일 때 — 해당 없음. 병합기·바퀴·보고 순서에 기대는 새 동작이 없다.
- ④ 외부 동작 가정 — **확인함(근거)**. 「Claude Code는 statusLine.command를 셸로 돌린다」는 가정이 있다. 저장소 래퍼가 이전 명령을 `/bin/sh`로 돌리는 것과 같은 계약이다. 특수 문자가 없는 경로는 `shlex.quote`를 거쳐도 글자가 같아서, 이 가정이 틀려도 보통 설치는 이전과 똑같이 돈다. 빈칸·따옴표 경로는 원래부터 셸이 아니면 동작하지 않았다. Claude Code 본체로 띄워 보지는 않았다.

## 지적

### [낮음] 깨진 `teamclaude-statusline-config.json`을 백업 없이 덮음
- 위치: `statusline/install.sh` 설정 읽기(`except (OSError, ValueError): config = {}`)와 그 아래 `elif "previousStatusLine" not in config …` → 쓰기
- 무엇이 틀렸나: 옛 코드는 settings의 statusLine이 우리 것이고 설정 파일이 있으면 그 파일을 쓰지 않았다(`elif os.path.exists(config_path): config = None`). 새 코드는 JSON이 깨졌거나 dict가 아니면 `{}`로 보고 `{"previousStatusLine": null}`로 덮는다. 손으로 고치다 쉼표 하나가 깨진 파일이면, 그 안의 이전 상태 줄과 `autoUpdate`가 백업 없이 사라진다.
- 근거: 코드를 읽어 확인했다. settings.json은 깨진 JSON이면 `sys.exit`로 멈추는데, 설정 파일은 그냥 덮는다. 둘의 처리가 다르다.
- 고치는 방향: 설정 파일이 `ValueError`로 깨졌거나 dict가 아니면 settings.json처럼 멈춘다. 아니면 덮기 전에 `.bak-<시각>`으로 남긴다. 래퍼는 깨진 파일을 `{}`로 읽으니, 지금 당장 상태 줄이 깨지지는 않는다.

## 참고 (지적 아님)
- `$HOME/.claude/statusline-wrapper.py`처럼 환경 변수로 적힌 명령은 `is_ours`가 알아보지 못한다(`expandvars`가 없음). 이런 명령은 「이전 상태 줄」로 저장될 수 있다. 다만 래퍼의 표식이 마지막 막이 되어, 안에서 다시 불린 래퍼는 아무것도 찍지 않고 끝난다. 프로세스는 늘지 않고 상태 줄도 한 번만 나온다.
