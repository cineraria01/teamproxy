# 감사 tp-fix-tui — 5456fe100b4aae9a50d0272d108c010c2bb3ef49 (1차, 읽기 전용)

감사자: Opus 5.5 (claude-opus-5-5) · 범위 `git diff origin/main...5456fe1` (CLAUDE.md, src/tui.js, test/tui.test.js)

판정: **높음 0 · 중간 1 · 낮음 1**

## 돌려 본 것
- `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test test/tui.test.js` → tests 50 · pass 50 · fail 0
- `npx eslint src/tui.js test/tui.test.js` → 오류 없음
- 고치기 전 실패 확인: `git archive origin/main`을 임시 폴더(`/var/folders/.../tmp.AOpsGe1e6M`)에 풀고 새 test/tui.test.js만 넣어 실행 → pass 32 · **fail 18**(새 시험 18건이 옛 코드에서 모두 실패)
- origin/main이 이 가지보다 8커밋 앞서 있지만 바뀐 파일은 claude-recovery·cmux·wrapper 쪽뿐이다. 이 diff가 쓰는 `planOAuthImport`·`applyAccountAction`·`isUsableView`·`findAccountByIdentity`·`updateAccountTokens`는 손대지 않았다(겹침 없음).

## 지적

### [중간] 일반 화면에 붙여넣거나 Alt+키를 누르면 글자마다 단축키로 실행된다: `q`로 프록시가 꺼지고 `e`·`s`가 설정에 저장된다
- 위치: `src/tui.js:351-353` (`_onData`가 덩어리를 쪼개 모든 모드에서 `_onKey`를 차례로 부름)
- 무엇이 틀렸나: 쪼개기는 입력 칸(`input` 모드) 때문에 넣은 것이다. 그런데 `normal`·`select`·`order`·`add` 모드에도 적용된다. 전에는 두 글자 이상 덩어리를 통째로 무시했다(`d.length === 1`). 이제는 잘못 붙여넣은 글이나 Alt+q(`\x1bq` → esc 다음 `q`)가 한 글자씩 단축키로 실행된다.
  - `q`: `stop()` + `onQuit`. `src/index.js:1836`이 `teamcodex:shutdown`을 보내 supervisor까지 내리므로, 그 기계의 모든 세션이 끊긴다.
  - `e`: 계정 켜기·끄기가 디스크에 저장된다.
  - `s`: 맨 앞 순번이 디스크에 저장된다.
  - `R`: 다시 읽기를 한다.
  - 입력 칸 안에서도 문제가 있다. 붙여넣은 글의 줄바꿈 뒤에 남은 글자는 `enter`로 입력이 제출된 뒤 일반 모드로 흘러간다.
- 근거 (재현 스크립트, 계정 a0·a1, normal 모드에서 `tui._onData('see the queue')`):
  - 이 커밋: `{"quit":1,"enabled":[false,true],"prio":[0,null],"saves":["batchPatch","patch","patch","patch","patch","patch"]}`
  - origin/main의 tui.js: `{"quit":0,"enabled":[true,true],"prio":[null,null],"saves":[]}`
- 고치는 방향:
  - 덩어리 쪼개기는 `input` 모드에만 적용한다. 그 밖의 모드에서는 화살표 CSI만 여럿 받고(`\x1b[B\x1b[B` 시험 유지), 글자가 둘 이상 섞인 덩어리는 전처럼 무시한다.
  - 입력 칸에서 `enter`로 제출한 뒤 남은 덩어리는 버린다.
  - 시험 두 개를 더한다. normal 모드에서 `_onData('see the queue')` 뒤 `onQuit`이 불리지 않고 저장도 0건이어야 한다. input 모드에서 `_onData('sk-x\rq')` 뒤 `onQuit`이 0번이어야 한다.

### [낮음] AGENTS.md에 옛 `s` switch 문장이 남아 있다
- 위치: `AGENTS.md:80` (`` `s` switch ``)
- 무엇이 틀렸나: CLAUDE.md는 `s` front로 고쳤다. AGENTS.md는 그전부터 낡은 사본이라(11-23 비교기 문단도 없다) 이 레인 「파일:」 밖이다. 다만 이제 `s`의 뜻이 정반대로 적혀 있다.
- 고치는 방향: AGENTS.md를 CLAUDE.md와 맞출지는 문서 정리 때 지휘가 정한다. 착지를 막지 않는다.

## 원 지시문 항목별 확인
- [높음] 저장 실패로 worker가 죽는 길: 고침을 확인했다. `_save()`가 `e`·삭제·API 키 추가를 감싼다(`tui.js:714-717`). 시험 3건을 확인했고, 옛 코드에서 실패한다.
- [중간] 붙여넣기: 입력 칸은 고쳐졌다(`sk-abc`, 그림 문자, `DELETE a1` 시험). 대신 위 중간 지적을 새로 열었다.
- [중간] footer 밀림: 진행 중 요청을 `room`까지만 보이고 `+N more`로 줄이며, `lines.length`를 `H - footerH`로 자른다. 20개·24줄 시험에서 안내줄과 삭제 입력 칸이 모두 보인다.
- [중간] 순서 저장이 남의 순번을 덮는 길: 「두 번째 수정」이라 구조로 고쳤는지 봤다. 메모리 전체가 아니라 바뀐 계정만 `_pendingPriority`에 모아 patch한다(덧대기 아님). 저장에 실패하면 pending에 남긴다. 시험 `[0, 0, 1]`을 확인했다(디스크의 X:0 유지).
- [낮음] 여러 줄 로그: `_addLog`에서 `\r\n\t`를 공백으로 바꾼다. 시험으로 정확히 H줄인지 확인했다.
- [낮음] 한글 이름 열: `rpad(truncate())`로 바꿨다. 시험으로 막대 열이 같은지 확인했다.
- [낮음] 삭제 대상이 사라짐: select 모드에서 취소하고 로그를 남긴다. 이 로그가 render 안에서 찍히므로 `_rendering` 재진입 방지가 실제로 필요해졌다. CLAUDE.md 문장도 맞다.
- [개선] start·stop 두 번: `if (this.running) return` / `if (!this.running) return`. 시험으로 console 복원과 처리기·타이머 1개를 확인했다.
- [낮음] 다시 가져오기의 구독 정지 깃발: `updateAccountTokens(amAcct, …, false)`가 live 깃발을 지운다. `persistedAccount`가 `subscriptionDisabled: live값`(undefined)을 실어 upsert 병합에서 디스크 사본도 빠진다. live는 anthropic 계정에만 이 깃발을 실으므로(`account-manager.js:160,176`) 다른 풀의 upsert에는 영향이 없다.
- [중간] 프로필 실패 가져오기: TUI가 CLI와 같은 `planOAuthImport`(config.js:772)를 쓴다. uuid → 같은 refresh/access 토큰 → 이름 순으로 맞추고, `previous.accountUuid`를 옮긴다. 시험(503 프로필)으로 중복이 없고 U1이 유지되는지 확인했다.
- [개선] 신원 도우미 사본: tui.js 안의 사본을 지우고 config.js의 `findAccountByIdentity`·`findConfigAccount`로 바꿨다(`_doRemove`·`_doToggleEnabled`·`_applyRanking`·`_doImport`·`_doMoveToFront`).
- [개선] `'exhausted'`: tui.js의 `case`를 지웠다. account-manager·index.js 쪽은 다른 레인 몫이다.
- `s` = 맨 앞으로: `applyAccountAction(…{top:true}…)`로 CLI `priority top`과 같은 계산을 쓰고, `setPriority`로 바꾼 뒤 저장한다. 쓸 수 없는 계정(`isUsableView` false)이면 바꾸지 않고 안내를 한 줄 남긴다. 도움말 줄과 CLAUDE.md를 맞췄다. 시험 2건을 확인했다.
- 범위: 바뀐 파일은 CLAUDE.md·src/tui.js·test/tui.test.js뿐이다. 범위 밖 수정은 없다.

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: 확인함. `_pendingPriority`는 빈 채로 시작해서, 첫 순서 저장은 바뀐 계정만 쓴다. 디스크에 이미 있는 다른 계정의 순번은 그대로 남는다. 옛 설정의 `subscriptionDisabled: true`는 다시 가져오기를 할 때만 지워진다.
- ② 두 번째 실행: 확인함. `start`·`stop`이 멱등이다(시험). 저장에 실패하면 pending에 남아 다음 순서 변경 때 다시 쓴다. 단, 순서를 다시 바꾸지 않으면 다시 쓰지 않는다. 이것은 의도이고 주석에 적혀 있다.
- ③ 순서가 반대일 때: 확인함. 토글 patch와 순서 batchPatch는 각자 `saveConfig`(디스크를 다시 읽고 잠금)를 거쳐 서로 덮지 않는다. CLI `priority`는 SIGHUP으로 live에 반영된다(`index.js:4094`). 그 사이 아주 짧은 틈에 `s`를 누르면, live 값 기준으로 「맨 앞」을 계산한다.
- ④ 외부 서비스 가정: 해당 없음. 프로필 엔드포인트는 시험에서 가짜로 대신했다. 판정은 CLI와 같은 함수를 쓴다.

## 정리
- 재현 스크립트는 `timeout 30 node …`로 돌렸고 끝났다. 남은 pid는 없다(`pgrep -fl /Users/cineraria/src/teamproxy.wt/tp-fix-tui/` 결과 없음). 임시 폴더는 규칙대로 남겼다.
