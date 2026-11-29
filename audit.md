# 감사 atp93us-3uxmbe — tp-rm-fable-routing @chw-wsl, 04e02ed251a78cc5eabbfb83ae07e958a2bc6331 (1차, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 1** — 착지해도 된다.

모델·effort: claude-opus-5-5 · high(지시문 기본값과 같음).

## 범위
`git diff origin/main...04e02ed` — 커밋 1개, 파일 11개, +14 / −336. 기준 origin/main(5159291)이 04e02ed의 조상이다(기준 최신).

## 지적

### 낮음 1 — 핀 갈래 삭제에 저장소 시험 없이 `node -e` 증거만 있음
- 위치: `src/hud/render.js:559` `pinnedNumber`, `test/hud-footer.test.js:177`, `test/hud-statusline.test.js:345`
- 무엇: 원 지시문 규칙은 「항목마다 고치기 전에 실패하는 시험 먼저」다. 이 레인은 `routingPolicy` 갈래를 고정하던 시험을 걷기만 했다. 「옛 `routingPolicy: 'fable-reset'`가 섞여 와도 핀이 보인다」는 새 동작은 자체 점검의 `node -e` 한 번으로만 보였다. 고친 footer 시험(`routingPolicy` 없는 상태로 핀 2 → `> 2. b`)은 옛 코드에서도 통과한다.
- 근거: 새 판 `pinnedNumber({TEAMCLAUDE_STATUSLINE_INDEX:'1'},{routingPolicy:'fable-reset'})` → `1`, 옛 판(`git show origin/main:src/hud/render.js` 사본) → `null`.
- 영향: 사실상 없다. 그 값을 내던 것은 지운 모듈뿐이고, 프록시 본체에는 0줄이다(아래). 이미 없어진 값을 무시하는지 시험으로 못 박을 실익도 작다.
- 고치는 방향: 그대로 둬도 된다. 남기려면 `hud-statusline` 표 시험에 `routingPolicy: 'fable-reset'`를 섞은 상태에서도 핀 줄이 `> 1.`로 나오는지 보는 단언을 한 줄 더한다.

## 확인함 (근거)
- **자체 점검이 사실인가**: `tp-rm-fable-routing.precheck.md`가 있다. 적힌 내용을 다시 돌려 봤다.
  - `pinnedNumber` 호출자는 둘이다(`src/hud/footer.js:130`, `src/hud/render.js:578`). 둘 다 인자 하나로 바뀌었다.
  - `statusline/statusline-teamclaude.mjs`는 `claudeStatusText`만 거쳐 쓴다. 그 함수의 서명은 그대로다.
  - 지운 파일 다섯을 가리키던 곳은 package.json 한 줄뿐이었다.
- **합격 grep**: `git grep -n -i -E "fable.?routing|fable-reset|routingPolicy|applyFableRouting|FABLE_ROUTING" 04e02ed` → 1줄 남는다. `test/account-manager.test.js:533` 「fresh Fable-full preferred account is skipped for Fable routing」이다. 이것은 프록시 본체의 Fable 주간 창 시험이라 지시문의 「지우지 않는 것」에 든다. 남긴 것이 맞다.
- **프록시 본체가 `routingPolicy`를 내는가**: origin/main의 `src/account-manager.js`·`server.js`·`remote.js`에 0줄이다(합격 grep 결과에 본체 줄이 없다).
- **`fable` 줄 앞뒤**: 611 → 563줄(−48). 파일별 내역은 아래와 같고, 모두 지시문 1~4에 든다.
  - 지운 파일 다섯: 12 + 5 + 9 + 8 + 4
  - package.json: 1
  - runbook: 1
  - footer.js: 1(주석)
  - render.js: 10 → 8(주석·조건)
  - hud-footer.test.js: 2
  - hud-statusline.test.js: 23 → 20(제목·갈래 3줄)
  - 7d_oi·Fbl·modelWeeklyProbeModel·modelRoutes 같은 본체 쿼터 기능 줄은 그대로다.
- **문서**:
  - CLAUDE.md·README.md·docs/install/HUD.md·statusline/README.md에 이 기능을 가리키는 말이 원래 없다(`git grep -i "fable.?rout|install-fable|teamclaude-fable|test_fable"`에 남는 것은 위 본체 시험 이름뿐).
  - runbook 한 문장만 지웠다.
- **시험**:
  - `node --test test/hud-*.test.js test/docs-consistency*.test.js` → 54/54 통과(hud-render 골든 92그림 포함).
  - 바뀐 파일 eslint@10.15.0 → 통과.
  - `npm run test:hud` → 파이썬 수명 시험 전부 PASS, `test_install.sh: ok`.
  - 전체 `npm test`·`herdr-verify.sh`는 규칙대로 돌리지 않았다. 레인 자체 점검에는 1601 통과·0 실패·1 건너뜀(Windows 전용, 원래부터)으로 적혀 있다.
- **지시문 범위**: 바뀐 파일이 모두 「파일:」 목록 안이다. 깔린 사본을 지우는 코드는 넣지 않았다(지시대로). 범위 밖 수정은 없다.

## 운영 상태 ①~④
- ① **깔리는 순간 이미 쌓인 상태**: 확인함. 근거는 넷이다.
  - 기계의 `~/.claude/teamclaude-render.mjs`는 `syncStatusline`이 새 blob으로 바꾼다. 같이 깔린 `statusline-teamclaude.mjs`(옛 판이든 손으로 고친 판이든)는 `render.claudeStatusText(session, data, {env})`만 부르고, 그 서명은 바뀌지 않았다.
  - footer.js와 render.js는 같은 `src/` 안에서 함께 교체되니, 판이 섞일 일이 없다.
  - 옛 호출이 인자 둘을 넘겨도 JS가 둘째 인자를 버리므로 무해하다.
  - 깔린 라우팅 모듈·`--import` 흔적은 아홉 대에 0이다(지휘 확인, 원 지시문). `syncStatusline`·install.sh·uninstall.sh 목록에도 그 파일이 없다(grep 0).
- ② **두 번째 실행**: 해당 없음. 이 변경은 상태 파일·터미널을 남기지 않는다(읽기 전용 그리기 경로).
- ③ **순서가 반대일 때**:
  - 같은 파일을 건드린 다른 가지를 견줬다. `lane/tp-fix-test-cleanup`이 fable 모듈·`test_fable_routing.mjs`·`test:hud`를 고친 커밋(fada579·17ae419)은 `git cherry` 결과 main에 같은 패치가 이미 있다. 이 diff는 그 위에서 지운 것이라 충돌하지 않는다.
  - `lane/tp-footer-model-route`(24b663c)의 render.js diff에는 `pinned`·`routingPolicy` 줄이 없다. main에도 이미 `modelRoutes`가 있다.
- ④ **외부 서비스 가정**: 해당 없음. 이 변경은 외부 응답을 새로 가정하지 않고, 상태 응답에서 읽던 칸 하나를 덜 읽을 뿐이다.

## 정리
- 임시 사본은 `mktemp -d` 폴더 하나에 두었고 지우지 않았다.
- 이 감사가 띄운 상주 프로세스는 없다. `pgrep -fl '<작업 트리>/'`에는 이 터미널의 zsh만 보인다.
