# 감사 atp8g9f-3lo7ew — tp-fix-wrapper-recovery @chw-wsl, d9ffc68df987736d02e5bb39e3bfec10c76b8b40 (2차)

- 범위: `git diff origin/main...d9ffc68` (커밋 8개). 2차라 먼저 앞 보고서 `audit-atp8fo2-cm85r7.md`와 `git diff e9813c0..d9ffc68`(3파일 +52 −4)을 보았고, 1차에서 확인한 곳은 짧게 다시 보았다. 지휘 지시 파일은 없다.
- 읽은 것: 원 지시문, `src/cmux-session-guards.js` `buildResumeCommand`, `src/cmux-session-rescue.js` 구조 흐름 전체(80–215), `src/claude-recovery.js` `claudeLaunchPlan`/`claudeResumeArgs`, `src/cmux-process-guard.js` `selectorMatches`/`exactSelectorInArgv`.
- 모델·effort: Opus 5.5 (claude-opus-5-5), high. 읽기 전용이다(코드·커밋·push 없음).
- 판정: **높음 0 · 중간 0 · 낮음 4**

## 앞 지적의 처리

| 앞 지적 | 이번 커밋 | 확인 |
|---|---|---|
| 1 [중간] 실행 인자에 선택자가 없는 cmux 세션을 조용히 구조하지 않음 | 고침 | `buildResumeCommand`가 이제 `ambiguous`일 때와, `exact`인데 다른 ID일 때만 `null`이다. `new`(선택자 없음)는 `final.sessionId`로 재개한다. `selectorMatches`가 이미 실제 명령 `<exe> --session-id|--resume <ID>`를 확인했으므로 안전하다. 시험은 `launchArgv: [exe]`와 `[exe, --model, --effort]` 두 꼴을 다룬다. 권한 플래그 `--permission-mode default`, 모델 이음(빈 꼴은 `launchModel`)까지 단언한다. |
| 2 [낮음] `-p` 실행의 프롬프트 없는 재개 | 그대로 | 낮음으로 남긴다(아래 1). |
| 3 [낮음] `--output-format json` 재개 시 JSON 두 개 | 그대로 | 지휘가 정할 일. 낮음으로 남긴다(아래 2). |
| 4 [낮음] 감시 잠금 넘겨받기 경합 · 구조 생략에 로그 없음 | 로그는 고침, 잠금은 그대로 | 이을 수 없는 세션에 로그를 한 줄 남긴다. `attempted`로 감독자 실행당 한 번만 남는다. 시험은 두 바퀴를 돌려 로그 1줄과 구조 0건을 단언한다. 잠금 경합은 낮음으로 남긴다(아래 3). |

## 돌린 것

| 명령 | 결과 |
|---|---|
| `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test test/claude-recovery.test.js test/claude-wrapper.test.js test/cmux-session-rescue.test.js test/run-recovery.test.js` (d9ffc68, 작업 트리 깨끗함) | tests 203 · pass 203 · fail 0 |
| `git archive e9813c0` 사본(`~/.hctmp.noindex/xwXvxA/tmp.6SSTJmYnwt`)에 새 `test/cmux-session-rescue.test.js`를 붙여 실행 | pass 33 · fail 2. 실패한 것은 새 시험 2건 「a session whose launch argv names no session … is still rescued」와 「… not rescued, once, with a log line」이다. 고치기 전 코드에서 실제로 실패한다. |
| `npx --yes eslint@10.15.0 src/cmux-session-guards.js src/cmux-session-rescue.js test/cmux-session-rescue.test.js` | exit 0 |

내가 남긴 프로세스: run-recovery 시험이 `index.js server` 1쌍을 남겼다(pid 189553·189565, 설정 `~/.hctmp.noindex/xwXvxA/teamclaude-run-recovery-port-move-mDeI8M`). 1차 보고와 같은 알려진 환경 문제다. 그 pid로만 끝냈고 끝난 것을 확인했다. 다른 세션의 서버(tp-fix-entry-gates, neHIOP, dbMPuQ)는 건드리지 않았다.

## 지적

### 1. [낮음] `-p` 실행의 「프롬프트 없이 다시 열기」 길은 헤드리스에서 쓸모가 없다 (1차 2와 같음, 그대로)
- 위치: `src/claude-recovery.js`의 `resumeArgs()` 쓰는 곳. ambiguous_dispatch·ambiguous_connection·timeout 뒤의 재개다.
- 무엇: `carried`에 `-p`가 남으면 `claude --resume <ID> -p …`가 프롬프트 없이 뜬다. 대화형으로 바뀌지는 않으니 지휘 결정의 핵심은 지켰다.
- 고치는 방향: `-p`/`--print`가 `carried`에 있으면 프롬프트 없는 재개 대신 실패 결과를 그대로 돌려준다.

### 2. [낮음] `--output-format json` 헤드리스 재개는 출력에 JSON 문서가 둘 붙는다 (1차 3과 같음, 그대로)
- 레인 보고 「가정/결정」에 적혀 있다. json 단일 문서 형식이면 재개하지 않을지는 지휘가 정한다.

### 3. [낮음] 감시 잠금 넘겨받기 경합 · pid 재사용 (1차 4 앞부분, 그대로)
- 위치: `src/claude-recovery.js` `watchSessionAlone`
- 무엇: 두 실행기가 같은 죽은 pid 잠금을 함께 보면 둘 다 잡을 수 있다. 창은 몇 ms다. SIGHUP으로 `finally`가 돌지 않으면 잠금이 남고, 그 pid가 재사용되면 자동 재개가 꺼진다(로그 한 줄은 남는다).
- 고치는 방향: 넘겨받을 때 `rename`을 쓰거나, 토큰에 프로세스 시작 시각을 함께 적어 견준다.

### 4. [낮음] 「이을 수 없음」 건너뜀이 프로세스가 아니라 세션 ID 단위로 감독자 실행 내내 남는다 (새로 연 길)
- 위치: `src/cmux-session-rescue.js:182-186` (`attempted.add(key)`, `key = session.sessionId`), 주석 「The launch does not change for this process」
- 무엇: `attempted`의 열쇠는 세션 ID라 주석의 「이 프로세스」와 맞지 않는다. 몇 단계가 이어지면 그 세션은 이 감독자가 다시 뜰 때까지 구조 대상에서 빠진다.
  1. 모르는 옵션으로 띄운 세션이 막혀 한 번 건너뛰어진다.
  2. 사용자가 같은 cmux 표면에서 `claude --resume <ID>`(이을 수 있는 꼴)로 손으로 이어 간다.
  3. 같은 세션이 다시 막힌다.
- 근거: 코드로만 확인했다(재현 없음). 구조는 claim이 디스크에 영구히 남는 한 번짜리 동작이고, 그런 순서도 드물어 낮음이다. 같은 감독자 실행 안에서 로그가 되풀이되지 않게 하려는 의도는 맞다.
- 고치는 방향: 열쇠를 `${sessionId}:${pid}`(또는 `first.processIdentity`)로 두고 로그 한 줄만 막는다. 아니면 주석을 「이 감독자 실행 동안 이 세션은」으로 고친다.

## 운영 상태 ①–④ (이번 커밋의 새 동작)
- ① 깔리는 순간 이미 막혀 있는 cmux 세션: 확인함. 선택자 없는 꼴은 이제 첫 바퀴에 구조 대상이 된다(origin/main과 같은 동작으로 돌아감). 이을 수 없는 꼴은 첫 바퀴에 로그 한 줄을 남기고 건너뛴다. 이 맥은 `cmuxSessionRescue`가 꺼져 있다(원 지시문).
- ② 두 번째 바퀴: 확인함. 같은 감독자 안에서는 `attempted`로 로그가 되풀이되지 않는다(시험이 두 바퀴를 돈다). 감독자가 다시 뜨면 한 번 더 남는다(메모리 집합). 구조 claim은 전처럼 디스크에 남는다.
- ③ 1분 바퀴·병합기·레인 보고 순서: 해당 없음. 얽히는 새 동작이 없다.
- ④ cmux `CMUX_AGENT_LAUNCH_ARGV_B64` 꼴: 1차 지적의 가정 문제는 풀렸다. 선택자가 있는 꼴과 없는 꼴을 둘 다 받고 시험이 둘 다 덮는다. `selectorMatches`가 실제 `ps` 명령의 선택자를 확인하므로 어느 꼴이 실제인지에 기대지 않는다.

## 범위·규칙
- 이번 커밋이 고친 파일은 「파일:」 안의 `src/cmux-session-guards.js`·`src/cmux-session-rescue.js`와 그 시험뿐이다. `src/index.js`는 고치지 않았다. 새 의존성·새 전역도 없다.
- 커밋 제목 머리 `tp-fix-wrapper-recovery:`를 지켰다. 실패하는 시험을 먼저 두었다(옛 코드에서 2건 실패 확인).
- 땜질 여부: 선택자 규칙의 조건 하나를 고친 것이고, 1차가 권한 방향 그대로다. 새 스위치나 예외 목록을 덧대지 않았다.
