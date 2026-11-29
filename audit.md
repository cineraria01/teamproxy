# 감사 atp9wm0-f3cikg — tp-test-orphan-servers @ 872422840c287aacf8297e5d99973c5f05ba19bf (chw-wsl, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 3**

범위: `git diff origin/main...8724228` — `test/helpers/orphan-guard.js`(새 파일), `test/orphan-guard.test.js`(새 파일), `package.json` `scripts.test`에 `--import ./test/helpers/orphan-guard.js`, NODE_OPTIONS를 통째로 덮던 4곳을 덧붙이기로 바꿈(app-json:50, codex-resume:256, server-supervisor:1151·1178), CLAUDE.md 명령 절.

## 지적

### 낮음 1 — 지시 3(mini-m6-3·4의 남은 서버 정리)이 안 됐다. 지휘가 맥에서 해야 한다
- 자리: 원 지시문 「할 것」 3, 자체 점검 「못 한 것」.
- 무엇: 코드 수정은 이미 떠 있는 고아 서버를 치우지 못한다. 그 서버들에는 `TEAMPROXY_TEST_OWNERS`가 없어 지킴이가 실리지 않았다. 지시문 3도 이 레인에서는 이루어지지 않았다.
- 근거: 이 기계에서 `hc machine ls` → `{"machines":[]}`(감사에서 다시 돌려 확인함). 레인이 적은 「닿을 길이 없다」는 사실이다. 레인은 숨기지 않고 보고했다.
- 고치는 방향: 착지를 막을 결함은 아니다. 지휘가 맥에서 `hc exec --on mini-m6-3|mini-m6-4`로 지시문의 조건에 맞는 pid를 뽑아 정확한 pid로 끝내고, 끝낸 뒤 0개인 것을 보인다. 조건은 셋이다: 경로가 `teamproxy.spec-wt/` 또는 `.hctmp.noindex/…/tp-update-` 아래, 경과 1시간 이상, `lsof -nP -iTCP:3456-3460 -sTCP:LISTEN`에 없음.

### 낮음 2 — CI(`.github/workflows/tests.yml:48`)는 지킴이 없이 돈다
- 무엇: CI는 `node --test --test-concurrency=1 test/*.test.js`로 돌고 `--import`를 붙이지 않는다. 그래서 지킴이가 시험 전체에 실렸을 때의 부작용(모든 자식에 `NODE_OPTIONS`에 `--import`가 붙음, 감시 타이머)은 CI에서 한 번도 돌지 않는다. `test/orphan-guard.test.js`만은 package.json의 깃발을 읽어 자기 실행기에 붙이므로 CI에서도 지킴이를 시험한다.
- 근거: `grep -n test .github/workflows/tests.yml` → 48행 `run: node --test --test-concurrency=1 test/*.test.js`.
- 고치는 방향: GitHub 실행기는 일회용이라 고아 걱정은 없다. 그래도 로컬과 같은 조건으로 돌리려면 48행에 `--import ./test/helpers/orphan-guard.js`를 넣는다(지금 지시문 범위 밖이라 나중에).

### 낮음 3 — 원인 가정(병합기 미리 검증 취소)은 확인되지 않았다
- 무엇: 지시문은 「추정 — 확인할 것」이라고 했다. 자체 점검의 「병합기·hc-lane 취소 방식은 문서대로」는 `hc --skill` 한 줄만 근거로 삼았다. 병합기가 미리 검증을 어떻게 끝내는지(프로세스 묶음 SIGKILL인지, 셸 pid만 죽이는지)는 읽지 않았다.
- 근거: 이 기계에는 `hc-merger`가 Go 바이너리로만 있고 herdr-tools 소스·문서는 없다(`~/.local/share/herdr-tools`에는 `private-patterns.txt`만 있음). 감사도 확인하지 못했다.
- 영향: 고침은 취소 방식과 상관없이 두 모양을 다 덮는다(시험 파일만 죽음, 묶음 전체 SIGKILL). 남는 틈은 하나다. 실행기가 살아 있고 걸린 시험 파일도 살아 있으면(셸·npm만 죽고 실행기는 끝없이 걸림) 서버도 그만큼 산다. 지킴이는 소유자가 살아 있는 동안 아무것도 하지 않는다. 이 틈은 이번 사고 모양(부모 1 고아)과는 다르다.
- 고치는 방향: 지휘가 herdr-tools 레인에서 미리 검증 취소가 실행기까지 끝내는지 한 줄로 확인한다.

## 확인한 것

- **새 시험이 고치기 전 코드에서 실패함**: `git archive origin/main`을 임시 폴더에 풀고, 새 `test/orphan-guard.test.js`만 넣어 돌렸다. 두 시험 모두 실패했다.
  `✖ a test file process killed alone … AssertionError: still running: 1300624 1300649 1300625 1300650`
  `✖ the whole run killed (its process group) … still running: 1300778 1300807`
  돌린 뒤 남은 pid는 없었다(시험의 `t.after`가 끝냄, `pgrep`으로 확인).
- **고친 뒤 통과**: 지킴이를 켜고 돌렸다(`node --test --import ./test/helpers/orphan-guard.js`). 대상은 orphan-guard, app-json, codex-resume, server-supervisor, update, lifecycle-supervisor, server-listen-error, server-proxy-connection이다. 결과는 `tests 126 · pass 126 · fail 0`(49 s)이고, 끝난 뒤 `pgrep -af "(index|teamclaude)\.js server"`는 0개였다.
- **엔진 하한 Node 20.19.0**(`npm exec --offline --package=node@20.19.0`): `test/orphan-guard.test.js`가 pass 2 / fail 0이다. 이 시험 안의 실행기도 `process.execPath`라서 20.19가 `--import`를 시험 파일 프로세스로 넘기고 `NODE_TEST_CONTEXT`를 세우는 것까지 확인된다. 현재 판(v26.13.0)도 위 126개로 확인했다.
- **lint**: 바뀐 다섯 파일에 `npx eslint@10.15.0`를 돌려 exit 0이었다.
- **지킴이가 닿는 자리(이웃)**:
  - `run`의 자동 시작(`src/index.js:2470` `daemonEnv = { ...process.env }`, detached)은 env를 물려받으므로 실린다.
  - `update.test.js:82`(env 생략 = 물려받음)와 `:232`(`...process.env`), `lifecycle-supervisor.test.js:44`(env 생략)도 실린다.
  - `env: {` 가운데 `process.env`를 펼치지 않는 시험 자리를 `grep`으로 모두 봤다. 대부분은 순수 함수 인자(`resolve*Bin`, `readCursorLocalLogin`)다. `app-installer.test.js:71`은 가짜 launchd라 서버를 띄우지 않고, `reauth`의 `anthropicEnv`는 `{ ...process.env }`다. 지킴이 없이 서버를 띄우는 자리는 없었다.
  - cursor 레인 env 허용 목록은 `NODE_OPTIONS`를 빼므로 그 자식(cursor-agent)에는 지킴이가 없다. 그래도 일꾼이 SIGTERM·exit 때 SIGKILL로 끝내므로 문제없다.
- **제품 불변**: `git grep -n "NODE_OPTIONS\|TEAMPROXY_TEST_OWNERS" -- src` 0건.
- **NODE_OPTIONS 덧붙이기 4곳**: 같은 꼴을 쓰던 기존 3곳(server-listen-error:120, server-proxy-connection:142, server-supervisor:1935)과 같다. `cursor-openai.test.js:208·221`은 허용 목록 단위 시험이라 그대로 둬도 맞다.
- **지킴이 논리**: 시험 파일 프로세스에서는 두 번째 갈래(`NODE_TEST_CONTEXT`)만 타고 타이머를 두지 않는다. 자손은 첫 번째 갈래를 타고 소유자(실행기·시험 파일)를 1 s마다 본다. 소유자가 사라지면 자기에게 SIGTERM을 보내고, 10 s 뒤 SIGKILL을 보낸다(unref라 정상 종료를 막지 않음). `--import=file://…`는 URL이라 공백 경로도 `%20`으로 안전하다. 중첩 자식은 OWNERS가 이미 있어 다시 덧붙이지 않는다(중복 `--import` 없음).

## 운영 상태 넷
- ① 이미 쌓인 상태 — **지적(낮음 1)**: 이미 떠 있는 고아 서버는 지킴이가 없으니 그대로다. 손 정리가 필요하다. 그 밖에 상태 파일·손잡이는 없다. 실행마다 env로만 소유자를 정한다.
- ② 두 번째 실행 — 확인함: 남기는 파일·터미널이 없다. 실행마다 `TEAMPROXY_TEST_OWNERS`를 새로 정한다(시험 파일 프로세스에서 덮어씀). 시험 안에서 새 실행기를 띄우는 자리(orphan-guard.test)는 그 변수를 지운다. 셸에 그 변수가 남아 있는 경우만 옛 pid를 볼 수 있는데, 아무 도구도 그 변수를 내보내지 않는다.
- ③ 순서 반대(바퀴·병합기·보고) — 해당 없음: 시험 쪽만 바꿨다. 착지 순서와 상관없다.
- ④ 외부 동작 가정 — 확인함: 「`node --test --import`가 시험 파일 프로세스에 `--import`를 넘기고 `NODE_TEST_CONTEXT`를 세운다」를 Node 20.19.0과 26.13.0의 실제 실행기로 돌려 확인했다(대역 없음). 「병합기 취소 방식」은 확인하지 못했다(낮음 3).

## 정리
- 감사가 띄운 프로세스: 시험 실행(timeout으로 감쌈)과 그 안의 서버뿐이다. 끝난 뒤 `pgrep -af "(index|teamclaude)\.js server|tp-orphan-"`는 0개였다. 작업 트리·브랜치는 건드리지 않았다(임시 폴더는 `mktemp -d`).
