# 감사 atpg6i9-4bh0sn — tp-cursor-rename-teambuild @ 747028e8637fdd9f1f797382d8688eee3a1a4543

판정: **높음 1 · 중간 1 · 낮음 2**

범위: `git diff origin/main...747028e` (37파일, +1002/−204), 원 지시문 `tp-cursor-rename-teambuild-run.md`, 지휘 덧말 `coord-notes.md`(맨 `agent` 추가 — 지시대로 들어갔고 시험·주석·CLAUDE.md 한 줄 있음), 자체 점검 `tp-cursor-rename-teambuild.precheck.md`.

## 지적

### [높음] 옮기기 전 기계에서 `teamcursor`(대화형)·`cursor-agent`·`cursor`·`agent`가 「Requires teambuild on PATH」로 죽는다 — 지시문 「틈」 위반
- 파일: `src/hud/launcher.py:27`(MODES `"cursor": ("teambuild", …)`), `:49`(`config_path` → `~/.config/teambuild.json`), `:246-248`(`shutil.which(command)` 없으면 `sys.exit`)
- 무엇이 틀렸나: 옛 손 설치 래퍼 `~/.local/bin/teamcursor`(이 기계 실물)는 인자가 없거나 플래그만 있으면 `exec python3 "$PKG/src/hud/launcher.py" --cursor "$@"`를 부른다. 첫 갱신으로 `$PKG`가 새 코드가 되면, 옮기기 스크립트를 돌리기 전까지 launcher가 PATH에서 `teambuild`를 찾다가 없어서 끝난다. 셀렉터의 `cursor`·`cursor-agent`·`agent` 함수도 결국 `command teamcursor`로 이 길을 탄다. 그래서 Cursor 풀의 대화형 실행이 통째로 막힌다. `--pool cursor` 하단 줄에 넘기는 `--config`도 없는 `teambuild.json`을 가리킨다(footer가 「config missing」을 그린다).
- 근거(재현, 가짜 HOME·PATH에 옛 이름 래퍼 대역만 둠):
  ```
  $ HOME=$T PATH=$T/bin:/usr/bin:/bin python3 src/hud/launcher.py --cursor -p hi      # 747028e
  Requires teambuild on PATH          exit=1
  $ … python3 <origin/main 사본>/src/hud/launcher.py --cursor -p hi                   # origin/main
  old-wrapper run -- -p hi            exit=0
  ```
  셀렉터 시험(`test_install.sh` old-name-bin)은 대역 `teamcursor`가 바로 줄을 찍어서 이 길을 덮지 못한다. `test/hud/test_lifecycle.py`에도 옛 이름만 있는 기계의 경우가 없다.
- 고치는 방향: launcher도 셀렉터·`poolConfigPath`와 같은 규칙을 쓴다. 명령은 `teambuild`가 PATH에 없으면 `teamcursor`로, 설정은 `teambuild.json`이 없고 `teamcursor.json`만 있으면 그쪽으로. Python이라 `OLD_POOL_NAMES`를 import할 수 없으니, 그 대응 한 줄을 launcher에 두고 출처를 주석으로 적는다. 시험은 `test_lifecycle.py`에 둔다. PATH에 `teamcursor`만 있고 설정이 `teamcursor.json`만 있을 때 `--cursor -p` 줄이 `teamcursor run -- -p …`로 exec되는지, 하단 줄 `--config`가 `teamcursor.json`인지 본다.

### [중간] 옮기기 스크립트가 「설치본 갱신 → 옮기기」 순서를 강제하지 않는다 — 거꾸로 돌리면 옛 코드가 새 이름 감독을 못 알아본다
- 파일: `scripts/rename-cursor-pool.mjs` `inspect()`(53-122줄). 문서 `docs/install/INSTALL-ALL.md:199-201`도 순서를 말하지 않는다.
- 무엇이 틀렸나: 스크립트는 저장소 체크아웃(`../src/platform.js`, 새 코드)으로 돌지만, 옮긴 뒤 감독이 부르는 것은 래퍼의 `$PKG`(설치본)다. 설치본이 아직 옛 코드인 기계에서 먼저 옮기면 어떻게 되나. 옛 `supervisorOf('teamcursor', ~/.config/teambuild.json)`은 기본 경로 `teamcursor.json`과 다르다고 보고 `null`을 낸다(origin/main 판 `platform.js` 109-111줄, 이 diff가 지운 줄). 그러면 `teambuild restart`·`stop`·`run` 자동 시작은 감독 밖 경로를 탄다. 2026-11-28 3,778번 재시작과 같은 꼴(launchd 밖 서버, hc-server 재시작 반복)이다. 옛 updater도 `teamcursor.json`을 못 찾는다. 스크립트 8단계 확인은 새 코드의 `supervisorOf`로 보므로 통과해 버려 아무도 알아채지 못한다.
- 근거: 옛 `supervisorOf`의 `defaults.includes(configPath)` 판정(diff의 − 줄). 같은 「옛 판으로 before the move」 시험 4개를 옛 `platform.js`로 돌리면 4개 모두 실패한다(아래 확인 4). 거꾸로 된 순서를 덮는 시험은 없다.
- 고치는 방향: `inspect()`에서 래퍼의 `PKG`(또는 살아 있는 서버의 entry 뿌리)의 `src/config.js`에 `OLD_POOL_NAMES`가 있는지 읽기로 확인한다. 없으면 「먼저 `teamcursor update`」로 멈춘다(종료 1, 바꾼 것 0). 시험 하나를 더한다: 가짜 PKG에 옛 config.js → 멈춤. 문서 §1-5에 「갱신 먼저」 한 줄을 넣는다.

### [낮음] Linux(systemd) 경로는 실제 단위를 읽지 못한 채 대역으로만 시험됨
- 파일: `scripts/rename-cursor-pool.mjs` 106-110·176-184·212-219줄
- 내용: 지시문은 lucy·hanulchoi 단위를 `hc file read --on lucy`로 읽으라고 했다. 이 기계의 hc 기계 목록에는 lucy·hanulchoi가 없다(감사에서도 `unknown machine "lucy"` 재현). 레인은 설치 기록(`autostart-linux.sh`)으로 갈음했다. chw-wsl·hyeongsu-wsl도 실물 대조가 없다.
- 고치는 방향(퍼뜨릴 때): Linux 기계마다 `--dry-run`을 먼저 돌려 단위 경로·`ExecStart`·래퍼 바꿈을 눈으로 본다. 코드 고침은 필요 없다.

### [낮음] 셀비 쪽 확인을 이 감사 기계에서 다시 볼 수 없음
- 파일: `scripts/install-app.mjs:35-39, 298-306`
- 내용: 별칭 `teamcursor`의 둘째 줄에 표식이 있고, 앱 갱신 때 plist가 바뀌므로 bootout→bootstrap되며, 제거 때 둘 다 지운다(app-installer 시험 통과). 다만 셀비 `internal/teamproxy`(guard.go·teamproxy.go)가 이 기계에 없어서 「앞 3줄 표식·Cmd teamcursor·3460」 대조는 레인 진술에만 기댄다. 퍼뜨리기 전 셀비 기계에서 앱 재설치 뒤 셀비 프록시 점검 화면을 한 번 본다.

## 확인한 것
1. 시험(작업 트리 무변경, `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE`):
   - 바뀐 범위 10파일(rename-cursor-pool, lifecycle-supervisor, update, cursor-cli, app-installer, hud-render, pool-statusline, cursor-openai, server-cursor, install-win) → **205/205 통과**
   - `npm run lint` 종료 0
   - `sh statusline/test_install.sh` 종료 0
   - `npm run test:hud` 통과
2. 지시문의 제품 이름 grep: 37줄이 나왔지만 모두 같은 줄의 `teamcursor`/`TeamCursor`만 바뀌고 `cursor-agent`·`CURSOR_API_ENDPOINT` 등은 그대로 남은 줄이다. 제품 이름 자체가 바뀐 줄은 0이다. 내부 식별자(provider `cursor`, 3460, `/teamcursor-lane`, `x-teamcursor-*`, `TEAMCURSOR_CURSOR_BIN`, `teamcursor-global`)도 diff에서 그대로다.
3. 남은 `teamcursor` 참조(`git grep`, src·scripts·statusline): 의도한 자리뿐이다(OLD_POOL_NAMES, 앱 별칭, 옮기기 스크립트, 셀렉터 대체).
4. 새 「틈」 시험이 옛 코드에서 실패하는지: 747028e 사본의 `src/platform.js`만 origin/main 판으로 바꿔 돌렸다. `cursor pool before the move` 4개가 **4개 모두 실패**했다(고침이 시험을 실제로 덮음).
5. 운영 장면:
   - ① 쌓인 상태: 옛 감독(launchd `com.cineraria.teamcursor`, hc `teamcursor-proxy`, `teamcursor.json`)은 새 코드의 `supervisorOf`·`poolConfigPath`·update 찾기가 알아본다(시험 통과). **launcher는 알아보지 못한다(높음).** 앱 모드 기존 설치는 isOurs로 충돌 검사를 건너뛰고, 래퍼·별칭·plist를 다시 쓰고 다시 등록한다(코드 읽음).
   - ② 두 번째 실행: 옮기기 스크립트를 두 번 돌리면 「이미 옮김」이다(시험). 앱 별칭은 같은 글이면 건너뛴다.
   - ③ 순서 반대: 옮기기를 갱신보다 먼저 하면 막지 않는다(**중간**). 옛 설정과 새 설정이 둘 다 있으면 멈춘다(코드).
   - ④ 외부 가정: `launchctl print`가 없는 라벨에 0이 아닌 값을 내는 것은 실물 동작이다. 실제 plist의 `Label`·`ProgramArguments`(`teamproxy-hc-server teamcursor`)·`StandardOutPath`(`~/.local/state/teamcursor/server.log`)와 실제 래퍼의 `TEAMCLAUDE_CONFIG`·`PKG=…teamcursor-global`을 읽어 보니 `renamed()`가 올바로 바꾼다(`teamcursor-global`은 남김). `teamproxy-hc-server`는 `$HOME/.local/bin/$POOL`·`$POOL-proxy`를 쓰므로 새 이름으로 맞게 뜬다. systemd는 실물을 못 봄(낮음).
6. 범위 밖 수정 `test_install.sh` bash 재실행: 커밋 본문에 「작업 중 발견해 함께 고침」이 있다. 실패 근거는 POSIX 모드에서 0으로 끝나던 것이다.
7. 재현용 임시 폴더는 `mktemp -d`로 만들었고, 띄운 프로세스는 모두 끝났다(`pgrep` 확인, codegraph 감시기만 남음).

## 퍼뜨릴 때 지휘가 알 것
- 기계마다 순서는 **갱신(옛 updater) → launcher 고침이 들어간 판인지 확인 → `rename-cursor-pool.mjs --dry-run` → 실행**이다. 위 높음이 고쳐지기 전에는 갱신과 옮기기 사이에 Cursor 대화형 실행이 막힌다.
- Linux(lucy·hanulchoi·WSL 둘)는 `--dry-run` 출력을 먼저 본다.
