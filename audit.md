# 감사 atp8xpz-gzfpz8 — tp-test-load-flakes @chw-wsl, 2c78bbd9967814749af96418f19e968368296b88 (1차, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 3**

감사 모델·effort: claude-opus-5-5 · high. 범위: `git diff origin/main...2c78bbd` (66개 파일, +881/−574; 제품 src/config.js·src/index.js, CLAUDE.md 한 문장, eslint globals `performance`, 시험 58개 파일 + 도우미 4개).

## 돌려 본 것 (작업 트리 무변경)

| 명령 | 결과 |
|---|---|
| 바뀐 시험 58개 파일 `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test <58개>` | tests 1031 · pass 1031 · fail 0 · skipped 0 · 44.4초 |
| `npm run lint` (eslint@10.15.0) | 오류 0 |
| 옛 제품 코드 확인: `git archive 2c78bbd` 사본에 `origin/main`의 src/config.js·src/index.js를 덮고 `test/config.test.js test/server-supervisor.test.js` | pass 60 · **fail 5** — 새 시험 5개가 옛 코드에서 모두 실패: 「atomicConfigUpdate retries when another writer removes the lock queue during its mkdir」, 「a stop refusal names the check that failed …」, 「slow lookup steps no longer spend the lifecycle-id probe …」, 「a wall-clock step during the lookup changes nothing …」, 「a lifecycle-id probe with no answer in its own budget is refused …」 |
| Node 재귀 mkdir 경계 확인(끊긴 심볼릭 링크 아래) | `ENOTDIR` — ENOENT가 아니라 새 재시도 고리에 갇히지 않음 |
| 부하 재현(동시 3벌) | 감사 규칙(부하 재현 금지)대로 안 돌림. 레인 측정 숫자는 자체 점검 표를 그대로 인용 |

재현용 프로세스: 띄운 것은 모두 foreground `timeout` 안에서 끝남. 마지막에 `pgrep`으로 남은 pid 없음 확인.

## 지적

### 낮음 1 · src/config.js:156-169 — 대기열 mkdir/claim 재시도 고리에 마감 확인이 없다
- 무엇: `acquireConfigLockQueue`의 `while (true)`는 `ENOENT`이면 쉼 없이 다시 돈다. 같은 함수 아래 고리는 `deadline`(120초)을 보는데 이 고리만 안 본다. mkdir을 try 안으로 옮기면서 이 고리가 받는 ENOENT 원천이 하나 늘었다.
- 근거: 일상 경로에서 영구 ENOENT는 확인되지 않음 — 끊긴 심볼릭 링크는 `ENOTDIR`로 던짐(위 표). 그래서 높음·중간이 아니다. 다만 다른 쓰는 쪽이 계속 rmdir하는 병적인 경우엔 await I/O만으로 돌며 마감 없이 이어질 수 있다.
- 고칠 방향: 고리 끝에 `if (Date.now() >= deadline) throw new Error('Timed out waiting for config lock recovery queue')`(아래 고리와 같은 문구) 한 줄. 새 스위치 없음.

### 낮음 2 · 자체 점검 「측정」 — 최종에 남은 흔들림 3건의 원인 가르기(시험/제품)가 없다
- 무엇: 합격 기준은 「동시 3벌×5회 실패 0, 안 되면 건별로 적는다」와 「건마다 가린 결과(시험/제품)와 증거」. 최종 3/15 실패를 건별로 적었고 덮지 않은 것은 맞다. 그러나 `hud-statusline:206 「undefined !== '1'」`·`install-doc-resume-guard:32 모듈 로더 throw`는 원인을 가르지 않았다. `server-listen-error:74`만 「포트 경합 계열」로 적었다.
- 근거: `test/server-listen-error.test.js:74-77` 「a post-listen public socket error …」은 `listen(holder)` → `close(holder)` → 그 포트를 설정에 쓰는 꼴(닫은 뒤 빈 포트를 다른 파일이 가져갈 수 있음)이다. 저장소에 이미 있는 `serveOnFreePort`(test/helpers/ports.js)가 막는 꼴인데, 지시문 2의 「같은 꼴은 한 번에 옮긴다」에서 빠졌다.
- 고칠 방향: 이 레인이나 후속에서 server-listen-error 74를 `serveOnFreePort` 꼴로 옮기고, 나머지 두 건은 한 번 더 나면 가른다(지금 막을 일은 아님).

### 낮음 3 · CLAUDE.md:255 / src/index.js:2386-2389 — 「one lookup ≤ 2T + 2 s」 상한이 ps를 빼고 적혔다
- 무엇: 코드 주석은 「… + ps + …」로 ps를 더하지만, CLAUDE.md 문장은 `≤ 2T + 2 s`라고만 한다. `readProcessIdentityDetail`의 `spawnSync('ps', …)`에는 timeout이 없어서(옛 코드부터 그대로) 엄밀한 상한은 아니다.
- 고칠 방향: 문장을 「≈ 2T + 2 s plus ps」로 맞추거나, ps에 lsof와 같은 `timeout: 1000`을 주고 문장을 그대로 둔다(후자는 동작 변경이라 판단 필요 — 낮음).

## 확인함 (지적 없음)

- **자체 점검의 사실 여부**: 이웃(`withConfigLock` 호출자, `waitUntil` 사본 0줄, `stopChild` 후보 13곳)을 확인했다. `git grep "^async function (waitFor|waitUntil|…)" -- test` 결과 0줄. 「새 시험이 고치기 전 실패」는 위 표 5/5로 확인. 「스냅숏 전용 update 2건 = git archive 사본에 포크 이력이 없어서」라는 설명은 update 시험이 git 이력을 읽는 구조와 맞는다. 단독 시간 47.95→44.7초 주장은 이번 실행(바뀐 58파일 44.4초)과도 맞는다.
- **src/index.js 범위**: 레인 「파일:」에 없다. 그러나 사건 기록(03:21·03:34 「중간」 보고: 원인·A/B 방향·결정 요청)과 커밋 6cd1e31·afd73a3 제목의 「지휘 추가 결정 1·2」를 근거로 지휘가 허락한 범위로 본다(지휘 원문 파일은 이 기계에 없음). 신호 규칙(lsof 주인·시작 토큰·명령·인증된 status의 lifecycle id가 모두 맞아야 함)이 그대로인지 읽어서 확인했다. `identityMismatch`는 `sameProcessIdentity`가 참일 때만 null이고, 판정은 늘 `sameProcessIdentity`·`isExpectedServerIdentity`·`idProbe.ok && lsofOwnerPid > 0`이 한다. 설명 문구는 판정에 쓰이지 않는다. 키·lifecycle id는 거절 문구에 나오지 않는다(`describeLifecycleRefusal`).
- **호출자**: `findRunningServer`를 부르는 곳 18곳은 모두 기본 `maxProbeWaitMs`를 쓴다. 바뀐 것은 최악 시간(≈T+2초 → ≈2T+2초)뿐이고, 반환 꼴에는 `detail`만 더해졌다. `exitWithUnverifiedServerHint`·`exitThroughService`·restart 경로는 `detail`이 없어도 `'reason not recorded'`로 떨어진다. 옛 문구 「lifecycle identity could not be verified」·「lifecycle identity unverified」는 앞부분이 그대로라, 그 문구에 기대는 시험(server-supervisor 854·922·1044)과 docs/install/SETUP.md:123·scripts/install-app.mjs:139 설명이 깨지지 않는다.
- **시험 도우미**: `wait.js`(단조 30초 한도, 시험 23개 파일), `clock.js` freezeDate(Date만 모의 — `wait.js`의 `timers/promises` delay와 충돌 없음), `request-end.js`(스트림 로그만 완료 사건으로 씀 — flushRequestLog 길은 옮기지 않은 까닭이 맞음), `ports.js`의 파일 끝 `after` 정리(이중 close는 콜백만 받고 무해). `test-ports` 새 시험이 「실패한 시험이 남긴 서버 → 파일이 끝남」을 하위 프로세스로 확인한다.
- **벽시계 하한**(2c78bbd): 하한은 제품이 벽시계로 재는 대기에만 `wallElapsedMs`로 걸고, 「잠들지 않았다」 상한은 단조 시계로 잰다. 제품의 시각 원천과 맞다.
- **운영 장면**
  - ① 깔리는 순간 쌓인 상태: 옛 판으로 이미 떠 있는 서버를 새 CLI가 stop/restart해도 확인 규약(상태 파일·`/teamclaude/status` lifecycle id)은 같고 시간만 바뀐다. lifecycle 기록이 없는 옛 상태 파일은 전처럼 거절되고 까닭이 붙는다. 확인함(근거: 「a state file from a server before the start token …」·「a stop refusal names …」 통과).
  - ② 두 번째 실행: 거절은 상태 파일·서버를 바꾸지 않아서, 고친 뒤 다시 stop하면 멈춘다(같은 시험이 마지막에 원래 상태 파일로 stop 성공까지 확인). 확인함.
  - ③ 순서 반대: 대기열을 떠나는 쪽의 rmdir이 들어오는 쪽의 mkdir 전·중·claim 쓰기 사이 어디에 끼든 다시 시도한다. 새 시험이 mkdir 중간을 결정적으로 만든다. claim 쓰기 사이는 옛 경로. 확인함.
  - ④ 외부 동작 가정: Node 재귀 mkdir의 ENOENT(레인 실측 4초 2540회 + 이번 ENOTDIR 경계 확인), `performance.now()` 단조(Node 문서), WSL 벽시계 계단(레인 실측 +2.9초/약 32초), `mock.timers` Date 단독(레인 임시 시험). 시험 한 번이 아닌 실측·문서 근거. 확인함.
- **작업 중 발견해 함께 고침**: 927b4d0(tp-test-port-race 감사 낮음 1·2)은 시험·설명 파일이고 커밋 제목에 표시가 있다. config.js 수정은 「파일:」 안이다.
- **하드 제약**: 런타임 의존성 추가 없음. 새 전역 `performance`는 eslint globals에 더함.
