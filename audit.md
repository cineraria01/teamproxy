# 감사 atp8o7r-idwsb0 — tp-rm-cmux @ 908e8b3d6a04de04ccff1ad4033c8f98102dd20c (chw-wsl, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 4**. 착지해도 된다(착지 rebase 때 아래 낮음 3의 충돌 두 곳을 양쪽 살려 풀고 게이트 sha를 다시 계산할 것).

모델·effort: Opus 5.5 (claude-opus-5-5) · high

## 범위
`git diff origin/main...908e8b3` — 커밋 3개(cb0375a·29663c2·908e8b3), 18파일, +288 / −2067.
원 지시문 `~/.local/share/hc-fill/runs/tp-rm-cmux-run.md`의 「지울 것」 1~5와 합격 기준에 대조했다.

## 돌린 것 (작업 트리 무변경)
| 명령 | 결과 |
|---|---|
| `node --test` codex-resume·codex-session·legacy-config-keys·claude-recovery·config·codex-run·codex·run-env·run-recovery·model-recovery-gate·lifecycle-supervisor (감독 환경 변수 뺌) | **236 통과 / 0 실패** |
| `cd test && python3 -m unittest test_model_recovery_gate` | **Ran 3, OK** (갱신된 CONFIG_SHA256 맞음) |
| `npm run lint` (eslint@10.15.0) | 오류 0 |
| 합격 grep `git grep -n -i cmux -- src test scripts statusline package.json eslint.config.js config.example.json ':!scripts/codex_502_watchdog.py' ':!test/test_codex_502_watchdog*.py'` | **0줄** |
| `package.json` `files`·`eslint.config.js`에 지운 파일 이름 | 없음 |
| 임시 설정으로 `TEAMCLAUDE_CONFIG=<tmp> node src/index.js codex resume` | `[TeamCodex] 세션 ID가 필요합니다 — teamcodex resume <ID>` · **exit=1** |
| 새 시험을 origin/main 사본(`git archive`)에 넣어 돌림 | codex-resume: 「ID 없는 resume 거절」·「ID 없는 run 크래시는 재개 안 함」 **2개 실패**(옛 코드가 가짜 cmux를 부름) — 고치기 전 실패 확인. legacy-config-keys 2개는 옛 코드에서도 통과(낮음 1) |

## 동작 대조 (CMUX_SURFACE_ID가 없을 때 = 모든 기계의 현재 길)
- `codex resume`(ID 없음): 옛 — `cmux surface resume get` 실행 실패 → 「Cannot read the current cmux surface. Pass SESSION_ID explicitly.」 exit 1. 새 — 같은 exit 1, 문구만 지시대로. `--`·`-c …`·`--last`도 같은 거절, cmux·codex 모두 안 불림(시험이 단언). 확인함.
- `codex resume <ID>`: 옛·새 모두 `isCodexSessionId` 검사 → `resume <ID>` 그대로. 확인함.
- 크래시 뒤 재개(`runCommand`): 옛 — cmux 없으면 `baselineTrusted=true`, `currentCodexRecoverySession`은 `resume <ID>`이고 영수증이 같을 때만 그 ID, 아니면 `CMUX_SURFACE_ID` 없어 null. 새 `currentCodexRecoverySession(initialArgs, receipt)`은 `isCodexSessionId(receipt) && args[0]==='resume' && args[1]===receipt` — 같은 결과(args[1]===receipt이고 receipt가 UUID면 args[1]도 UUID). 기한 검사(`Date.now() < recoveryDeadline`)도 남음. 확인함.
- 감독의 구조기 생성·멈춤 3자리 제거, `sessionRescuer` 변수 제거 — 남은 참조 없음(grep 0, lint 통과).
- `claude-recovery.js`의 재개 인자 규칙은 남기고 주석의 cmux·`claimSessionOnce`(지운 파일의 함수) 언급만 고침. 확인함.

## 지적

### 낮음 1 — `test/legacy-config-keys.test.js:47-99`: `true` 경우의 「가짜 cmux가 안 불림」 단언이 옛 코드도 통과
- 근거: origin/main 사본에서 두 경우 모두 ✔. 옛 구조기는 `~/.cmuxterm/claude-hook-sessions.json`(임시 HOME에 없음)을 먼저 읽어 cmux를 부르기 전에 끝났다(`git show origin/main:src/cmux-session-rescue.js` 265줄 `defaultCmuxRescuePaths`).
- 영향: 지시문이 요구한 「그 칸이 든 설정으로 서버가 평소대로 뜨고 설정이 안 바뀜」은 제대로 덮는다. 다만 tabLog 단언은 판별력이 없다.
- 고치는 방향(나중에): 굳이 하려면 임시 HOME에 그 store 파일을 두면 판별력이 생기지만, 기능이 없어진 지금은 필요 없음.

### 낮음 2 — `test/codex-resume.test.js:16`, `test/legacy-config-keys.test.js:14`: `['c','mux'].join('')`로 이름을 쪼개 합격 grep을 피함
- 시험이 옛 설정 칸·가짜 명령 이름을 꼭 적어야 해서 생긴 것이라 동작상 문제는 없다. 다만 「grep 0줄」 기준이 시험 두 파일에 대해선 형식적이다. 주석으로 까닭이 적혀 있어 그대로 둬도 된다.

### 낮음 3 — ③ 순서: main이 앞서 나가 착지 rebase에 충돌 2곳 (시뮬레이션 `git merge-tree --write-tree origin/main 908e8b3`)
- 이 레인 커밋(09:45) 뒤 tp-fix-cross-leftovers가 09:50에 착지(`e8e1dcb`), `src/config.js`·`src/index.js`·`CLAUDE.md`·`test/test_model_recovery_gate.py`를 바꿨다. 지시문 위반은 아님(완료 보고 때는 아직 착지 전).
- 충돌: `CLAUDE.md` 102줄 근처(agy 「Stickiness」 줄은 main 쪽 수정, 「Not offered」 줄은 이 레인의 cmux 삭제 — 둘 다 살림), `test/test_model_recovery_gate.py` `CONFIG_SHA256`(양쪽이 같은 줄을 바꿈). src/config.js·src/index.js는 자동 병합됨.
- 고치는 방향: sha는 어느 한쪽을 고르지 말고 rebase 뒤 `sha256sum src/config.js`로 다시 적는다. 착지 검증이 게이트를 돌리니 틀리면 거기서 잡힌다.

### 낮음 4 — 지운 파일을 가리키는 문서 줄이 남음 (지시문상 tp-fix-docs 몫, 이 레인 범위 밖)
- `docs/runbooks/ambiguous-dispatch-502.md:102` `node --test … test/cmux-session-rescue.test.js`(지운 시험), `docs/evidence/2026-09-08-ci-owner-execution.json:25-27,48`·`docs/plans/2026-09-08-ci-test-workflow.md:117`(지운 파일의 sha), `docs/README.md:38`의 cmux 언급. 그 밖에 cmux 언급이 남은 문서 11개(docs/plans·specs·runbooks·reference). 코드·CI가 이 파일들을 읽지 않음을 확인(`git grep ci-owner-execution -- src test scripts .github` 0줄). tp-fix-docs에 넘기면 된다.

## 운영 상태 점검
- ① 이미 쌓인 상태: 기계 설정의 `cmuxSessionRescue: false`·`cmuxSessionRescueIntervalMs` → 조용히 지나가고 설정 파일도 그대로(시험 legacy-config-keys, 출력에 `cmux|SessionRescue|unknown|ignored` 없음 단언). 옛 구조기가 남겼을 수 있는 claim 파일·`~/.cmuxterm`은 새 코드가 읽지도 쓰지도 않음(아홉 대 모두 꺼져 있었다는 지휘 근거). `update`는 src를 통째로 바꿔 지운 파일이 설치본에 남지 않음 — 확인함(코드 읽음).
- ② 두 번째 실행: 상태를 남기지 않는 삭제·거절이라 해당 없음. 크래시 재개는 여전히 영수증 한 번 소비(`consumeCodexRecoveryReceipt`) — 바뀌지 않음.
- ③ 순서 반대: 위 낮음 3.
- ④ 외부 서비스 가정: 새로 가정한 외부 동작 없음(cmux CLI 호출을 없앴을 뿐). Codex CLI의 `resume <ID>` 인자 꼴은 바뀌지 않음.

## 지시문 대조
- 「작업 중 발견해 함께 고침」 범위 밖 수정: 없음.
- 게이트·502 감시기 파일은 지우지 않고 sha만 갱신 — 지시대로.
- 새 기능·스위치·설정 키 없음.

정리: 띄운 프로세스 없음(시험은 모두 끝남, `pgrep` 확인). 임시 폴더는 지우지 않음(`/home/ciner/.hctmp.noindex/0bGRJr/` 아래).
