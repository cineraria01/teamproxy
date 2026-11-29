# 감사 atp9s5y-yyy3q1 — tp-grok-statusline-type @chw-wsl, 33623cd102555132322ef5fcaa4dced2ec7bcaf3

판정: **높음 0 · 중간 0 · 낮음 2** (착지해도 됨)
감사 모델: Opus 5.5 (claude-opus-5-5), effort high. 읽기 전용(작업 트리 수정·커밋 없음, `git status` 깨끗).

## 확인한 것
- 범위: 커밋 1개(33623cd). 바뀐 파일은 지시문이 정한 5개(src/hud/pool-statusline.js, src/hud/render.js, test/pool-statusline.test.js, docs/install/HUD.md, CLAUDE.md)뿐이다.
- 바뀐 범위 시험: `node --test test/pool-statusline.test.js` → **26/26 통과**. `npx eslint@10.15.0 src/hud test/pool-statusline.test.js` → 오류 없음.
- 고치기 전 코드에서 실패하는지: origin/main을 `git archive`로 임시 폴더(`mktemp -d`)에 풀고 새 시험 파일만 넣어 돌렸다 → **5건 실패, 21건 통과**(grok install 기본, 새 절, 옛 설치 `type` 보충, node on PATH 상대 항목, 링크 파일). 고친 뒤에는 모두 통과한다. 자체 점검은 「4건」이라고 적었지만 링크 파일 시험의 기대값도 바뀌었으니 실제로는 5건이다. 사실 관계에는 문제가 없다.
- 자체 점검 파일에 적힌 내용은 사실이다. 이웃: `grokEdit`를 부르는 곳은 `installStatusLine` 하나뿐이다. `installStatusLine`을 부르는 곳은 src/index.js `<pool> run`이고 반환 모양은 그대로다. `nodeOnPath`는 `installStatusLine` 기본값과 src/update.js:559 `syncStatusline` 두 곳에서 쓰는데, 두 곳 모두 영구 설정에 적으므로 절대 경로 규칙이 맞다. cursor는 `addsType`이 없어서(undefined) `inPlace` 판정이 예전과 같다.
- 지시문 1(type 줄):
  - 새 절에는 `type = "command"`가 들어간다.
  - 옛 설치(우리 command가 있고 type이 없음)는 `updated`가 되고 그 한 줄만 붙는다. 나머지 바이트(CRLF, 주석, 작은따옴표 철자)는 그대로이고, 백업 1개, 0600, 기록의 `previous`가 유지된다.
  - 두 번째 실행은 `present`이고 바이트와 백업 수가 그대로다.
  - 사용자가 적은 `type = "builtin"`은 `present`로 그대로 둔다.
  - 기록을 잃은 옛 설치도 고쳐진다.
  - 사용자가 지우면 `removed-by-user` 판정이 그대로 유지된다(우리 command 기준이라 type 보충 때문에 이 판정이 깨지지 않는다).
- 지시문 2(`nodeOnPath` 절대 경로만): `isAbsolute` 하나로 막는다. 빈 항목도 이전처럼 걸러진다. 시험이 있다.
- 지시문 3(cursor 동시 쓰기): 건드리지 않았다. 지시대로다.
- 직접 재현(임시 GROK_HOME, `/tmp` 아래 probe 스크립트):
  - 헤더가 파일 끝(`a = 1\r\n[ui.status_line]`, 줄바꿈 없음)에 있으면 줄바꿈을 붙이고 type과 command를 넣는다. 정상이다.
  - 사용자가 `type = "command"`와 자기 command를 적어 둔 경우는 `installed`가 되고 `previous = "my-sl"`이 기록된다. 설계대로 래핑된다(아래 낮음 2 참조).

## 운영 상태 넷
- ① 이미 쌓인 상태 — **확인함**. 맥의 595d603 설치본(type 없음 + 기록 있음)은 다음 대화형 `teamgrok run`에서 `updated`로 type 한 줄만 받는다. 근거는 시험 `grok install: an earlier install without \`type\`…`(옛 판이 쓴 모양 그대로)이다. 예전에 `type` 키 때문에 「key teamproxy does not know (type)」 알림만 남기고 건너뛴 기계(사용자가 이미 type이 있는 grok 상태 줄을 쓰는 경우)는 이번 판부터 설치된다. 이때 사용자 명령은 `previous`로 기록되어 우리 표 앞에서 계속 불린다. 설계대로이지만 시험이 따로 없다(낮음 2).
- ② 두 번째 실행 — **확인함**. 같은 시험의 두 번째 호출이 `present`이고 파일과 백업이 그대로다.
- ③ 순서가 반대일 때(옛 판이 새 판 뒤에 돌 때) — **확인함(코드 읽기)**. 595d603 코드는 `type` 키를 모르므로 새 판이 쓴 절을 보면 `grokEdit`가 skip을 돌려준다. 그래서 파일을 건드리지 않고 기록에 `notice`만 덧붙인다(`{...state, notice}`, file/command/previous는 유지). 그 뒤 새 판이 돌면 그대로 `present`가 된다. 안전한 쪽이다.
- ④ 외부 동작 가정 — **지적 아님, 근거는 지휘 실측**. 「grok 1.0.92는 type 없는 절을 버린다」는 지시문에 인용된 맥 실측(`grok inspect --json`의 configWarnings)이 근거다. 이 기계(chw-wsl)에는 grok이 없어서(`which grok` → not found, `~/.grok` 없음) 실제 확인은 맥에서 지휘가 해야 한다. 「type = "builtin"이면 grok이 command를 쓰지 않는다」도 같은 경고 문구에서 미루어 본 것이고 실측한 것은 아니다(낮음 1과 관련).

## 지적

### 낮음 1 — 사용자의 `type = "builtin"` 절에도 우리 command를 넣고 「추가됨」이라고 알린다
- 자리: src/hud/pool-statusline.js:226(`if (m[2] === 'type') typed = true;`, 값은 보지 않음), :237-244, :394(`installed` 알림)
- 무엇이 틀렸나: 이번 판부터 `type` 키를 받아들이면서, 사용자가 `type = "builtin"`을 적은 절도 설치 대상이 되었다. type은 그대로 두고 command를 넣거나 바꾼 뒤 `Account table added to the grok status line`을 알린다. grok은 builtin을 그리므로 우리 표는 나오지 않는다. 예전 판은 이 절을 「key teamproxy does not know (type)」로 건드리지 않았다.
- 근거(재현): `[ui.status_line]\ntype = "builtin"\ncommand = "my-sl"\n` → action `installed`, 로그 「Account table added…」, 결과는 `type = "builtin"` + `command = "/n/node /s/p.js --pool grok …"`, previous `my-sl`. `type = "builtin"`만 있는 절에도 command 줄이 더해지고 같은 알림이 나온다.
- 피해: 사용자 파일이 쓸모없이 한 번 바뀌고(백업은 남음) 알림이 사실과 다르다. 표는 원래부터 안 나오는 상태이므로 데이터 손실이나 보안 문제는 없다.
- 고치는 방향: `type` 값이 `"command"`가 아니면 「grok [ui.status_line] type is <값> (the user's choice)」로 skip하고 한 번만 알린다. 이미 우리 command가 있는 절에서 사용자가 type을 builtin으로 바꾼 경우의 `present`는 지금처럼 둔다. 시험 하나를 추가한다.

### 낮음 2 — 사용자 자신의 `type = "command"` 상태 줄을 래핑하는 새 경로에 시험이 없다
- 자리: src/hud/pool-statusline.js:192(`KNOWN_GROK_KEYS`에 `type` 추가), test/pool-statusline.test.js
- 무엇이 틀렸나: 이전에 건너뛰던 「사용자가 쓰던 grok 상태 줄(type + command)」이 이번 판부터 우리 명령으로 바뀐다(previous 기록, 앞에서 불림). 실제 grok 사용자가 가진 동작하는 상태 줄은 모두 이 모양이므로 운영에서 가장 흔한 첫 설치 장면이다. 그런데 시험은 type 없는 사용자 절만 덮고 있다.
- 근거: 재현에서 `type = "command"` + `command = "my-sl"` → `installed`, previous `my-sl`, type 줄 바이트 그대로였다. 동작은 맞지만 이를 고정하는 시험이 없다.
- 고치는 방향: 첫 grok install 시험의 원본 절에 `type = "command"`를 둔 경우를 하나 더한다(type 줄 그대로, command만 바뀜, previous 기록, 줄이 두 번 들어가지 않음).

## 정리
- 띄운 프로세스: 없다. 시험은 모두 `timeout` 안에서 끝났고, `pgrep -fl '/home/ciner/src/teamproxy.wt/tp-grok-statusline-type/'`로 찾은 결과도 없었다.
- 임시 폴더: `mktemp -d` 두 개(옛 코드 시험용, probe용). 지우지 않았다.
