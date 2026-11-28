# 감사 atp8fo2-cm85r7 — tp-fix-wrapper-recovery @chw-wsl, e9813c0f733a52de27e24e808f498496badd18e6

- 범위: `git diff origin/main...e9813c0` (커밋 7개, 9파일 +664 −127). 원 지시문 `tp-fix-wrapper-recovery-run.md`, 레인 보고 `tp-fix-wrapper-recovery-report.md`, 바뀐 파일 전체와 호출하는 곳(`src/index.js` run 경로 3490–3560, `defaultYolo`, `cmux-process-guard.js` `selectorMatches`)을 읽었다.
- 모델·effort: Opus 5.5 (claude-opus-5-5), high. 읽기 전용(코드·커밋·push 없음).
- 판정: **높음 0 · 중간 1 · 낮음 4**

## 돌린 것

| 명령 | 결과 |
|---|---|
| `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test test/claude-recovery.test.js test/claude-wrapper.test.js test/cmux-session-rescue.test.js test/run-recovery.test.js` (e9813c0) | tests 201 · pass 201 · fail 0 |
| 같은 시험 파일을 `git archive origin/main src` 사본에 붙여 실행(작업 트리 안 건드림) | pass 158 · fail 21. 새 시험 19건이 옛 코드에서 실패: 권한(`a rescue reopens … without raising its permissions`), 인자 규칙(`carry every original option …`, `unknown Claude option …`, `ambiguous … selectors`), 래퍼 링크(재설치·제거 2건), 옛 판 신뢰, 감시 잠금 2건, 전체 훑기 백오프 등. 나머지 실패는 따옴표·프롬프트 자리를 바꾼 기존 단언 |
| `npx --yes eslint@10.15.0 <바뀐 src 5 + test 4>` | exit 0 |
| 아래 지적 1의 재현(임시 폴더에서 시험 파일 사본 + 시험 1건 추가) | 새 코드 `rescued: 0`, 옛 코드 `rescued: 1` |

시험이 남긴 내 프로세스: run-recovery 시험이 `index.js server` 1쌍(pid 162382·162398, 설정 `~/.hctmp.noindex/MXiwwE/teamclaude-run-recovery-port-move-*`)을 남겨 그 pid로만 끝냈다(레인 보고가 적은 알려진 환경 문제와 같다). 다른 세션 것(neHIOP·pkMqCT 아래 설정)은 건드리지 않았다.

## 지적

### 1. [중간] cmux 구조가 실행 인자에 세션 선택자가 없는 세션(그냥 `claude`로 띄운 세션)을 조용히 구조하지 않게 됨
- 위치: `src/cmux-session-guards.js:212-213` (`if (!carried || selector.sessionId !== sessionId) return null;`), `src/cmux-session-rescue.js:181` (`if (!command) continue;`)
- 무엇이 틀렸나: `buildResumeCommand`가 `claudeLaunchPlan(launchArgv.slice(1))`의 선택자가 **정확히 그 세션 ID일 때만** 명령을 만든다. 그런데 프로세스 가드 `selectorMatches`(`src/cmux-process-guard.js:108-127`)는 일부러 두 경우를 다 받는다. 실제 명령(`ps`)이 `<exe> --session-id <ID>`로 시작하기만 하면, `launchArgv`(`CMUX_AGENT_LAUNCH_ARGV_B64`)에 선택자가 없어도 통과한다(`argvHasSelector`가 거짓이고 세션 ID를 담은 인자가 없을 때). 1ae572d 때부터 받던 꼴이다. 이 꼴은 cmux가 `--session-id`를 끼워 넣고, 실행 인자 기록에는 사용자가 친 `claude …`만 남는 경우다. 이 경우 지금은 `selector.kind === 'new'`이고 `sessionId === null`이라 `null !== <ID>`가 되어 구조가 사라진다. 로그도 한 줄 남지 않는다.
- 근거(재현): 시험 파일 사본에 `processInfo(fx, { launchArgv: [exe, '--model', 'claude-opus-5-5'] })`(명령은 기본값 `<exe> --session-id <ID>`)로 시험 1건을 더해 돌렸다.
  - e9813c0: `AUDIT result {"scanned":1,"candidates":1,"rescued":0,"failed":0} (no command)` → 실패
  - origin/main: `rescued: 1`, 명령 `… run -- --resume '<ID>' continue`
  - 직접 호출: `buildResumeCommand({…, launchArgv: ['/c/claude']})` → `null`, `['/c/claude','--model','x']` → `null`
- 운영 사실 ④: cmux가 `CMUX_AGENT_LAUNCH_ARGV_B64`에 끼워 넣은 `--session-id`를 담는지는 저장소·문서 어디에도 근거가 없다(`grep -rn CMUX_AGENT_LAUNCH docs src`는 가드 한 곳뿐). 레인 시험도 모두 선택자가 든 `launchArgv`만 쓴다. 가정인데 시험이 덮지 않으므로 중간이다. 지금 이 맥 설정에 `cmuxSessionRescue`가 없어 꺼져 있다는 점은 레인 지시문에 적혀 있다.
- 고치는 방향: `selector.kind === 'ambiguous'`이거나 다른 ID를 가리키는 `exact`일 때만 `null`로 둔다. `new`(선택자 없음)는 가드가 이미 실제 명령의 선택자를 확인했으니 `final.sessionId`로 재개한다. 시험에 `launchArgv: [exe]`와 `[exe, '--model', …]` 두 꼴을 더한다(모델이 이어지고 권한 플래그가 없는지까지). 구조하지 않는 길(`!command`)에는 왜 건너뛰었는지 로그 한 줄을 남기는 것도 권한다(아래 낮음 4).

### 2. [낮음] `-p` 실행의 「프롬프트 없이 다시 열기」 길은 헤드리스에서 쓸모가 없음
- 위치: `src/claude-recovery.js:734`(suppress), `:891`, `:970` (`resumeArgs()`) — 이제 `carried`에 `-p`가 남는다.
- 무엇: ambiguous_dispatch·ambiguous_connection·timeout 뒤 재개는 「UI만 다시 열고 프롬프트를 다시 보내지 않는다」는 뜻이다. 그런데 `-p`가 이어지면 `claude --resume <ID> -p …`가 프롬프트 없이 뜬다. Claude는 표준 입력이 TTY이거나 비어 있으면 「Input must be provided …」로 곧 끝나고(미확인, Claude 동작 기억에 기댐), 닫히지 않는 파이프면 기다린다. 대화형으로 바뀌지는 않으니 지휘 결정의 핵심은 지켰다.
- 고치는 방향: `-p`/`--print`가 `carried`에 있으면 프롬프트 없는 재개 대신 그 실패 결과를 그대로 돌려준다(재개하지 않는 쪽).

### 3. [낮음] `--output-format json` 헤드리스 재개는 출력에 JSON 문서가 둘 붙음
- 위치: `src/claude-recovery.js` `claudeLaunchPlan`(-p·`--output-format` 이음). 레인 보고 「가정/결정」 첫 줄에 적혀 있다.
- 무엇: `-p`는 API 오류 때 오류 결과를 찍고 스스로 끝나는 일이 있다. 그 뒤 재개분이 이어 붙으면 `> out.json`이 JSON 두 개가 되어 `JSON.parse`가 깨진다. 원 감사가 걱정한 「출력 형식이 깨짐」이 다른 꼴로 남는다. 레인이 판단을 적었고 되돌릴 수 있어 낮음으로 두되, 지휘가 정할 일로 넘긴다(json 단일 문서 형식이면 재개하지 않는 안).

### 4. [낮음] 감시 잠금의 넘겨받기 경합·pid 재사용, 구조 생략에 로그 없음
- `src/claude-recovery.js:606-628` `watchSessionAlone`: 두 실행기가 같은 죽은 pid 잠금을 함께 보면, A가 지우고 새로 쓴 잠금을 B의 `unlink`가 지운 뒤 B도 잡는다. 그러면 둘 다 감시한다. 창은 몇 ms라 실제로는 드물다. 터미널이 닫혀(SIGHUP) `finally`가 돌지 않으면 잠금이 남는다. 그 pid가 다른 프로세스에 재사용되면 그 세션은 그 프로세스가 끝날 때까지 자동 재개 없이 돈다(로그 한 줄은 남는다).
  - 고치는 방향: 넘겨받기는 `rename`으로 죽은 잠금을 옮긴 뒤 쓰거나, 토큰에 프로세스 시작 시각을 함께 적어 견준다.
- `src/cmux-session-rescue.js:181`: 이을 수 없는 세션(`!command`)을 아무 기록 없이 건너뛴다. 자동 재개 쪽은 같은 경우 로그 한 줄을 남긴다(`Automatic resume is off for this launch …`). 지적 1처럼 조용히 꺼지는 것을 운영에서 알아채기 어렵다.

## 확인함 (지적 없음)

- **[높음] 권한**: `buildResumeCommand`가 `run -- '--permission-mode' 'default' …`를 만든다. `defaultYolo`(`src/index.js:3122-3141`)는 `--permission-mode`가 있으면 아무것도 붙이지 않는다. 시험이 실제 `index.js run`과 가짜 Claude로 받은 인자를 보고, 옛 코드에서 실패한다. `default`를 Claude 2.1.332가 받는다는 것은 레인이 실제 바이너리로 확인했다(보고에 출력 있음).
- **인자 규칙 한 벌**: `claudeLaunchPlan`/`claudeResumeArgs`를 자동 재개와 cmux 구조가 같이 쓴다(구조 수정, 땜질 아님). 직접 확인한 것:
  - `-p --output-format json 작업` → carried `-p --output-format json`, 프롬프트 빠짐
  - `--resume <ID> --fork-session` → ambiguous
  - `--permission-mode plan --model m` → carried `--model m`
  - `--add-dir /x /y hello`는 가변 옵션이 `hello`까지 먹는다. Claude 자신의 파싱과 같다.
  - 모르는 옵션 뒤에 값처럼 보이는 인자가 오면 재개하지 않는다(로그 있음).
  - 짧은 묶음 `-pc`는 모르는 옵션으로 이어진다. 옛 코드도 같았고 드물어 지적하지 않음.
  - 원래 실행의 `--dangerously-skip-permissions`(`defaultYolo`가 넣은 것)는 재개에서 빠진다. origin/main도 모델·추론만 이었으니 동작 변화가 아니고, 「재개는 권한을 올리지 않는다」와 맞다.
- **래퍼 링크 되돌림** (`releaseRelinkedWrapper`):
  - 원래 래퍼가 링크였고 지금 자리도 링크일 때만 내린다. 단계마다 다시 해도 되어 끊겨도 다음 실행이 마무리한다(vendor 복원은 백업이 없으면 `originalMatchesPath`로 수렴).
  - vendor 심을 손으로 고쳤으면 `verifyManagedTarget`이 막는다. 일반 파일로 덮은 경우는 여전히 거부한다(시험 있음).
  - ① 깔리는 순간 이미 링크로 덮인 기계: 다음 install/uninstall이 정리한다. 이게 고침의 목적이다.
- **옛 판 신뢰** (`sameClaudeInstall`): 세 실행 파일이 서로 같고, 신뢰 경로와 같은 폴더의 SemVer 이름이면 믿는다. 다른 폴더나 판 이름이 아닌 파일은 거부한다(시험 있음). `cmux-process-guard.js` → `claude-wrapper.js` 가져오기는 되돌아오는 고리가 없다.
- **전체 훑기 백오프**:
  - cwd 자리를 먼저 `stat`하고, 없을 때만 1초→30초로 늘려 훑는다. 끝날 때 훑기는 늘 한다.
  - 전사 파일이 다른 자리(`--worktree`·긴 경로)에 있으면 첫 실패를 늦게(최대 30초) 알아챌 수 있다. 첫 메시지 전에는 잡을 실패가 없어 지적하지 않음.
- **죽은 코드**: `findLatestSession`, `hasUnresolvedLoginExpired`, `&& sessionId` 8곳을 지웠다. 호출이 남지 않았다(린트 통과, `grep` 0). 로그 문구는 실제 영구 claim과 맞다.
- **운영 상태 ①–④**
  - ① 감시 잠금 폴더 `~/.claude/projects.teamclaude-recovery-locks`는 깔릴 때 없다. 처음 만든다.
  - ① 옛 판으로 돌던 막힌 cmux 세션은 기능이 켜지면 첫 바퀴에 구조 대상이 된다. 같은 판 세션과 같은 규칙이고, 이 맥은 `cmuxSessionRescue`가 꺼져 있다.
  - ② 두 번째 실행: 잠금은 `finally`에서 풀리고, 죽은 pid 잠금은 넘겨받는다(시험 있음, 경합은 낮음 4). 구조 claim은 전처럼 디스크에 남는다.
  - ③ 1분 바퀴·병합기·레인 보고 순서와 얽히는 새 동작은 없다.
  - ④ `--permission-mode default`는 실제 Claude로 확인했다. 옵션표는 2.1.332 `--help` 기준이고, 모르는 옵션이면 재개하지 않는 쪽으로 닫힌다. 업데이터가 래퍼를 링크로 덮는지는 미확인이지만 고침이 보수적이다. cmux `launchArgv` 꼴은 근거가 없다 → 지적 1.
- **범위·규칙**:
  - 고친 파일은 지시문 「파일:」 5개와 그 시험뿐이다. `src/index.js`는 고치지 않았다.
  - 「작업 중 발견해 함께 고침」 둘(`--from-pr` 선택자, 프롬프트 자리)은 보고에 따로 적혀 있고 시험이 있다.
  - 커밋 제목 머리와 경로 지정 커밋을 지켰다. 새 의존성·새 전역은 없다(`randomUUID`는 이미 가져옴).
  - 문서 공백은 지휘 결정대로 적기만 했다.
