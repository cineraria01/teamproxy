# 감사 atp8u0r-0sglg9 — tp-footer-hide-no-session @ b295fac414874e743da954f01459834ee3813f20

감사자: Opus 5.5 (읽기 전용, 작업 트리 변경 없음). 범위 `git diff origin/main...b295fac` (커밋 2개: f54aea3 Ses 칸, b295fac 빈 칸 한 규칙·End·요금제 칸).

판정: **높음 0 · 중간 0 · 낮음 2**

## 지적

### 낮음 1 — 시험 머리 주석·자체 점검의 골든 바뀐 줄 수가 틀림
- 파일: `test/hud-render.test.js:4-7` (「24 lines」), 자체 점검 `tp-footer-hide-no-session.precheck.md` (「Claude 8장면 24줄만 바뀜」)
- 무엇: 실제로 바뀐 줄은 **32줄**(8장면 × 4줄: lt-5 `Ses none` → 빈칸, lt-6·lt-4·lt-2 `End [ - ]` → 빈칸).
- 근거: origin/main과 b295fac의 `golden.json`을 node로 비교 → 키 92=92 동일, 바뀐 장면 8개(`claude/six|throttled` × `plain|color` × 모델 유무), `changed lines 32`. 나머지 84장면은 바이트 그대로.
- 고치는 방향: 주석의 「24 lines」를 「32 lines」로. 동작 영향 없음.

### 낮음 2 — 클라이언트 모드(`teamclaude remote use`)에서는 여전히 Ultra 계정에 `Ses [ - ]`가 남고 칸도 안 빠짐
- 파일: `src/remote.js:150`(no-window도 안 잰 계정도 `session: null`), `src/hud/render.js:581-597` `fromRemote`(`sessionWindowStated`를 만들 근거가 없음)
- 무엇: `/teamproxy/status`가 「창 없음」과 「안 잼」을 같은 `null`로 보내서 원격 풀을 쓰는 기계의 상태 줄은 새 규칙(결정 3: 모르는 것은 `-`)대로 칸을 남긴다. 회귀는 아니다(고치기 전에도 `-`였음). 사용자 요청 「5시간이 없는 것들은 안 보여줘도」가 그 기계들에서는 아직 안 된다.
- 고치는 방향: `/teamproxy/status` 계정에 `fiveHourWindow: false` 같은 칸을 더하고 `fromRemote`가 `quota.sessionWindowStated = false`로 옮긴다. `src/remote.js`는 다른 레인 소유라 후속 레인 몫.

## 확인한 것 (지적 없음)
- 자체 점검 내용 대조: 이웃(`noneCell` 삭제·호출자 0, `barsCell` 호출자 `claudeRows` 하나, `claudeRows` 호출자 `claudeStatusText`·`footer.js` table()) — `git grep`·읽기로 사실 확인. `renderPool`(다른 풀) 안 바뀜 — 골든 84장면 바이트 그대로로 확인.
- 폭 계산: 빈칸 폭 `5 + gaugeW` = 「Ses」3 + 공백 + 막대 + 공백, End는 「 End 」5 + 칸(plain은 괄호 +2) — 색·plain 둘 다 맞음, 시험이 `indexOf('Wk')` 세로 맞춤과 길이 차로 확인.
- 결정 3(안 잰 계정이 있으면 칸 유지)과 FLEET 평균(창 있는 계정만) — 시험 「an unmeasured account …」「some accounts without the window …」.
- 시험 실행(이 작업 트리, 수정 없음): `node --test test/hud-render.test.js test/hud-footer.test.js test/hud-statusline.test.js` → **39 통과 / 0 실패**. `eslint@10.15.0 src/hud/render.js test/hud-*.test.js` → 통과. `npm run test:hud` → 통과(마지막 줄 「Fable routing: … passed」).
- 새 시험이 옛 코드에서 실패하는지: `git archive origin/main`을 임시 폴더(`/var/folders/.../tmp.agWmcWtpbT`)에 풀고 b295fac의 시험 3개·골든만 넣어 실행 → **9개 실패**(Ses 시험 5, End·plan·status 3, golden 1), 30 통과. 자체 점검 주장과 일치.
- 범위: 바뀐 파일 7개 모두 지시문 「파일:」 안. End·요금제 칸 변경은 커밋에 「지휘 추가 결정 1」(사용자 「다른 빈 공간도 필요 없거나 하면 숨김 처리로 처리」)로 적혀 있다 — 그 지시 원문 파일은 이 기계 hc-fill 폴더에서 찾지 못해 원문 대조는 못 했다(참고, 등급 없음).
- 문서: `CLAUDE.md` 해당 문단 한 문장만, `docs/install/HUD.md` 예시·설명 — 새 동작과 일치(예시 표의 요금제 칸 폭 2 = `x5` 확인).

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: 깔린 상태 줄 사본(`~/.claude/teamclaude-render.mjs`)은 다음 `update`의 `syncStatusline`이 바꾼다(착지 뒤 이 blob이 포크 역사에 들어감). 상태 줄 캐시는 그린 글이 아니라 상태 JSON(`render.js` `loadClaudeStatus` → `writePrivate(cachePath, JSON.stringify(data))`)이라 옛 그림이 남지 않음 — 확인함(코드).
- ② 두 번째 그리기: 칸이 사라져 줄이 좁아져도 footer는 매 그리기마다 `\x1b[H\x1b[J`로 지우고 다시 쓴다(`src/hud/footer.js:175`) — 잔상 없음. 확인함(코드).
- ③ 순서 반대: 순수 그리기라 해당 없음. 안 잰 계정이 「창 없음」으로 재어지는 순간 칸이 빠지는 것은 결정 3의 의도 — 시험 「no 5-hour window on any account …」(kept vs all) 가 덮음.
- ④ 외부 가정: 실제 Claude 프록시 `GET 127.0.0.1:3456/teamclaude/status`(읽기만) → 계정 6, `sessionWindowStated===false` 6, `subscription.endsAt` 0 — 시험 대역의 칸이 실제 출력에 있음. 확인함.

재현용으로 띄운 상주 프로세스 없음(`pgrep` 확인).
