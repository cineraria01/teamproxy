# 감사 atpg78m-xh8b79 — tp-cursor-rename-teambuild @ fdfda482d911a1c9b7837372bb60b4f742d3ee1d (2차)

판정: **높음 0 · 중간 0 · 낮음 2** (둘 다 1차에서 넘어온 운영 확인 항목, 코드 고침 없음)

범위: `git diff origin/main...fdfda48`, 2차 고침 `git diff 747028e..fdfda48`(6파일 +62/−4), 앞 보고서 `audit-atpg6i9-4bh0sn.md`, 지휘 덧말 `coord-notes.md`, 자체 점검 `tp-cursor-rename-teambuild.precheck.md`. 감사 기계는 mini-m6-1이다.

## 앞 지적의 처리

### [1차 높음] launcher.py가 옮기기 전 기계에서 「Requires teambuild on PATH」 → **고쳐짐**
- `src/hud/launcher.py:47` `OLD_NAMES = {"teambuild": "teamcursor"}`를 둔다. `:52-59` `config_path`는 `teambuild.json`이 없고 `teamcursor.json`만 있으면 옛 것을 쓴다. `:256` `proxy = which(command) or which(OLD_NAMES…)`.
- 시험 `test/hud/test_lifecycle.py:381-402`이 두 가지를 본다. PATH에 `teamcursor`만 있을 때 `--cursor -p hi` → `["old","run","--","-p","hi"]`. config_path는 세 상태(없음 / 옛 것만 / 둘 다)를 보고, grok에는 영향이 없다.
- 고치기 전 판으로 확인: fdfda48 사본에서 launcher.py만 747028e 판으로 바꾸면 이 시험이 `JSONDecodeError`로 실패한다(stdout이 비고 「Requires teambuild」로 끝남). 고친 판은 통과한다.
- 새로 연 길: 옮긴 뒤에는 `teambuild`가 PATH에 있으니 첫 `which`가 잡는다. 별칭 `teamcursor`는 `exec teambuild`다. launcher의 다른 `which`(herdr-app·hc·node)와는 상관없다. hc 터미널 재실행 길도 같은 launcher를 다시 타므로 같은 규칙이 적용된다. 회귀 없음.

### [1차 중간] 옮기기 스크립트가 「갱신 먼저」를 강제하지 않음 → **고쳐짐**
- `scripts/rename-cursor-pool.mjs:68-74`: 래퍼의 `PKG=`를 읽는다(`$HOME`·`${HOME}`·`\$HOME` 머리를 풀어 읽음). `<PKG>/src/config.js`에 `OLD_POOL_NAMES`가 없으면 「먼저 teamcursor update --all」로 멈춘다(종료 1). 문서 `INSTALL-ALL.md:202`와 CLAUDE.md에도 한 줄씩 들어갔다.
- 시험 `test/rename-cursor-pool.test.js:310-322`은 네 가지를 본다. 옛 config.js면 종료 1과 정해진 문구가 나온다. HOME 스냅숏이 그대로다. 감독 명령은 0개다. `--dry-run`도 1로 끝난다.
- 고치기 전 판으로 확인: 747028e 판 스크립트로 돌리면 이 시험만 **실패**하고 나머지 5개는 통과한다.
- 실제 래퍼 꼴 대조: mini-m6-1·mini-m6-2·mini-m4의 실제 `~/.local/bin/teamcursor` 4번째 줄은 `PKG=/Users/<user>/.local/share/teamcursor-global/lib/node_modules/teamcodex`(절대 경로)다. 문서 꼴(`PKG=\$HOME/…`, 따옴표 없는 heredoc이라 파일에는 `PKG=$HOME/…`)도 정규식이 푼다. mini-m6-2·mini-m4 설치본의 config.js에는 `OLD_POOL_NAMES`가 0개다. 지금 그 기계에서 돌리면 의도대로 멈춘다.
- 검사 순서: 이 검사는 「이미 옮김」(옛 설정 없음)과 앱 모드 판정 **뒤**에 있다. 그래서 두 번째 실행(옮긴 뒤 래퍼는 `exec …/teambuild`라 PKG 줄이 없다)이 이 검사에 걸리지 않는다. 시험 「second run is a no-op」도 통과한다.

## 지적

### [낮음] Linux(systemd) 실제 단위·래퍼를 못 봄 (1차에서 넘어옴)
- `scripts/rename-cursor-pool.mjs` systemd 갈래와 이번 PKG 검사. 이 기계의 hc 목록에 chw-wsl·hyeongsu-wsl·lucy·hanulchoi가 없다(`unknown machine`). 그래서 Linux 래퍼의 `PKG=` 꼴을 실물로 대조하지 못했다. 문서 꼴은 정규식이 푼다. 꼴이 다르면 「PKG 못 찾음」 또는 「옛 코드」로 **바꾸지 않고 멈추는** 쪽(fail-closed)이라 해는 없다.
- 고치는 방향(퍼뜨릴 때): Linux 기계마다 갱신 → `--dry-run`을 먼저 돌려 본다. 코드 고침은 필요 없다.

### [낮음] 셀비 쪽 대조를 이 기계에서 다시 볼 수 없음 (1차에서 넘어옴)
- `scripts/install-app.mjs` 별칭 `teamcursor`(표식 포함). 셀비 `internal/teamproxy`가 이 기계에 없다. 퍼뜨리기 전 셀비 기계에서 앱 재설치 뒤 프록시 점검 화면을 한 번 본다.

## 확인한 것
1. 시험(작업 트리 무변경, `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE`)
   - rename-cursor-pool·lifecycle-supervisor·update·cursor-cli·app-installer 5파일: **102/102 통과**
   - `python3 test/hud/test_lifecycle.py` 통과
   - `sh statusline/test_install.sh` 종료 0
   - `npm run lint` 종료 0(출력 없음)
2. 새 시험 둘 다 고치기 전 코드(747028e 판 파일을 넣은 `git archive` 사본)에서 실패한다. 위에 적은 대로다.
3. 자체 점검 대조: 「고친 자리·시험·고치기 전 판 실패·실제 기계 dry-run이 이제 종료 1」 진술이 코드·재현과 맞다. 빠진 것은 없다.
4. 지휘 덧말(맨 `agent`): 1차에서 확인했다. 2차 diff는 셀렉터를 건드리지 않는다. test_install.sh도 통과한다.
5. diff에 `.skip`·`.only`·TODO 추가 0줄.
6. 운영 장면
   - ① 쌓인 상태: 옛 래퍼·옛 설정만 있는 기계에서 launcher는 옛 래퍼와 옛 설정으로 대체한다(시험). 스크립트는 설치본이 옛 코드면 멈추고, 새 코드면 1차에서 확인한 길을 탄다.
   - ② 두 번째 실행: 「이미 옮김」이 PKG 검사보다 앞이다(코드와 시험).
   - ③ 순서 반대(옮기기 먼저): 이제 막힌다(시험). 갱신 먼저면 통과한다(시험의 makeWorld).
   - ④ 외부 가정: 실제 래퍼 PKG 줄은 macOS 세 대에서 읽었다. 문서 heredoc 꼴은 읽기로 확인했다. Linux 실물은 못 봤다(낮음).
7. 띄운 프로세스: 시험 실행기뿐이고 모두 끝났다. `pgrep` 결과 남은 것은 운영 중인 teamcodex 서버(pid 27173)뿐이고 이 감사와는 무관하다. 임시 폴더는 `mktemp -d`.

## 퍼뜨릴 때 지휘가 알 것
- 기계마다 **`teamcursor update --all` → `rename-cursor-pool.mjs --dry-run` → 실행** 순서다. 갱신 전에는 스크립트가 스스로 멈춘다. 갱신과 옮기기 사이에도 launcher 대체 덕에 대화형 실행이 된다.
