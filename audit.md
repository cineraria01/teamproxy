# 감사 tp-fix-tui — 952d644cedb46defa6fbb7483b6f3f063bedf8cf (2차, 읽기 전용)

감사자: Opus 5.5 (claude-opus-5-5) · 범위 `git diff origin/main...952d644` (CLAUDE.md, src/tui.js, test/tui.test.js), 증분 `5456fe1..952d644` (src/tui.js +11/−3, test/tui.test.js +23)

판정: **높음 0 · 중간 0 · 낮음 1**

## 돌려 본 것
- `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test test/tui.test.js` → tests 52 · pass 52 · fail 0
- `npx eslint src/tui.js test/tui.test.js` → 오류 없음
- 고치기 전 실패 확인: `git archive 952d644`를 임시 폴더(`/var/folders/z_/cz9948ss3sbdv5blx9p24nlw0000gn/T/tmp.my3K0yA7Qz`)에 풀고 `src/tui.js`만 앞 차수(5456fe1) 판으로 바꿔 실행 → pass 50 · **fail 2**. 실패한 것은 새 시험 2건(「a paste or Alt+key outside the input line…」, 「input line: what follows Enter…」)이다.
- origin/main은 8커밋 앞서 있다. 바뀐 파일은 cmux·run-recovery 쪽뿐이고, `git merge-tree --write-tree origin/main 952d644`는 충돌 없이 끝난다.

## 앞 차수 지적 처리
### [중간 → 고침 확인] 일반 화면에 붙여넣기·Alt+키가 단축키로 실행됨
- `src/tui.js:354-363`: `input` 모드가 아니면, 키가 둘 이상이고 그 가운데 CSI가 아닌 것이 섞인 덩어리는 통째로 버린다. 화살표 연속(`\x1b[B\x1b[B`)은 그대로 받는다. 기존 시험이 통과한다.
- `input` 모드에서는 Enter·Esc로 입력 칸을 벗어나면 덩어리의 남은 부분을 버린다(`typing && this.mode !== 'input'`).
- 새 길을 열었는지 확인함:
  - 입력 칸을 여는 곳은 둘뿐이다. 삭제 확인(`:460`)과 API 키(`:510`)다. 두 콜백 모두 다시 입력 칸을 열지 않는다. 그래서 제출 뒤 남은 붙여넣기가 다음 입력 칸으로 흘러가는 길이 없다.
  - 한 키씩 들어오는 입력(덩어리 길이 1: `q`, `e`, Esc, Enter, Ctrl+C)은 앞과 같이 처리된다.
  - 일반 모드 덩어리 안의 Ctrl+C도 버린다. origin/main(`d.length===1` 이전 꼴)도 정확히 `'\x03'`일 때만 받았으므로 동작은 같다.
  - 입력 칸에 붙여넣은 글에 `\x03`이 들어 있으면 종료된다. 터미널이 붙여넣기에 제어 문자를 그대로 싣는 일은 드물다. 그래서 지적하지 않는다.
  - bracketed paste(`?2004`)는 켜지 않는다(`grep 2004` 0건).
- 시험 두 개가 앞 보고서가 제안한 그대로 들어갔다. normal 모드 `'see the queue'`와 `'\x1bq'` → quit 0, 저장 0. input 모드 `'sk-x\rq'` → 값 `sk-x`, quit 0.

### [낮음 → 그대로] AGENTS.md:80에 옛 `` `s` switch `` 문장이 남음
- 이 레인 「파일:」 밖이고, 앞 차수도 「착지를 막지 않는다」로 넘겼다. 아래 지적으로 다시 적는다.

## 지적
### [낮음] AGENTS.md:80에 `s` switch가 남아 있다(앞 차수에서 넘어옴)
- 위치: `AGENTS.md:80`
- 무엇이 틀렸나: CLAUDE.md는 `s` front(맨 앞으로, 저장)로 고쳤다. AGENTS.md에는 그 반대 뜻이 남아 있다.
- 근거: `grep -n '`s` switch' AGENTS.md` → 80행
- 고치는 방향: 문서 정리 레인에서 AGENTS.md를 CLAUDE.md에 맞춘다. 착지를 막지 않는다.

## 원 지시문 항목별 확인 (앞 차수에서 확인한 것은 짧게)
- 앞 차수 보고서의 항목별 확인(저장 실패 감싸기, footer 자르기, 바뀐 계정만 저장, 여러 줄 로그, 한글 이름 열, 삭제 대상 사라짐 취소, start/stop 멱등, 다시 가져오기 깃발, planOAuthImport, 신원 도우미, 'exhausted', `s` = 맨 앞)은 이번 증분이 건드리지 않았다. 그 판정을 유지한다. 52개 시험이 모두 통과한다.
- 범위: 바뀐 파일은 CLAUDE.md·src/tui.js·test/tui.test.js뿐이다.

## 깔리는 순간의 운영 상태 (이번 증분)
- ① 이미 쌓인 상태: 해당 없음. 입력 처리는 상태를 남기지 않는다.
- ② 두 번째 실행: 확인함. 덩어리마다 독립으로 판정하고, 남은 붙여넣기는 버리므로 다음 덩어리에 넘어가지 않는다.
- ③ 순서가 반대일 때: 확인함. 화살표 덩어리 안에서 mode가 바뀌는 길이 없다. 화살표는 normal·select·order에서 커서나 순서만 움직이고 입력 칸을 열지 않는다.
- ④ 외부 서비스 가정: 해당 없음.

## 정리
- 상주 프로세스는 띄우지 않았다. 시험은 `timeout 300`으로 감싸 돌렸고 끝났다. 임시 폴더는 규칙대로 남겼다.
