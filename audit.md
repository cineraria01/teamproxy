# 감사 atp8vk4-qiri9n — tp-client-status-passthrough @ 392f9d20c5e0664aaf26beeb770ce7dc68984edc

판정: 높음 0 · 중간 0 · 낮음 0 (읽기 전용, 모델 Opus 5.5)

범위: `git diff origin/main...392f9d2` — src/remote-client.js(+6/−2), test/remote-client.test.js(+60), CLAUDE.md 한 문장, docs/install/INSTALL-ALL.md §9-4 두 줄. 커밋 1개.

## 지적
없음.

## 확인한 것
- **지휘 결정 지킴**: `status --json` = `{ ...data, ...mine, pool: data.pool ?? null }` — 원격 응답 전체를 펼친 뒤 `ok`·`running`·`remote`를 얹어 원격의 같은 이름 칸이 못 덮는다. `pool`을 다시 적는 것은 원격이 `pool`을 빼도 `fromRemote`가 알아보는 조건(`'pool' in data`, src/hud/render.js:583)을 지키므로 필요하다. `accounts --json`은 키 다섯 개 그대로(시험이 순서까지 고정). 사람용 글(`formatRemoteStatus`)·`reload`·계정 동작 JSON은 손대지 않음.
- **새 시험이 옛 코드에서 실패**: `git archive 392f9d2`를 임시 폴더(`/var/folders/.../tmp.JnineFpVCh`)에 풀고 `src/remote-client.js`만 origin/main 판으로 바꿔 돌림 → `passes through` 시험 `not ok`(`actual: undefined` / `expected: [ { model: 'claude-mythos-5-2', … } ]`), 비밀 시험은 통과(코드 동작이 아니라 원격 응답 모양의 단정이라 당연). 작업 트리·브랜치는 건드리지 않음.
- **고친 코드에서 통과**: `node --test --test-reporter=tap test/remote-client.test.js test/remote.test.js test/hud-statusline.test.js test/hud-render.test.js` → tests 64 · pass 63 · fail 0 · skipped 1(플랫폼). `npm run lint` 종료 0. 전체 `npm test`는 지침대로 돌리지 않음(레인 자체 점검: 1558/1554/0/4).
- **비밀**: `buildTeamproxyStatus`(src/remote.js:126)가 계정마다 이름·태그·게이지·상태만 골라 내고, 꼭대기는 `pool·version·accounts·modelRoutes·requests·updatedAt`뿐. 비밀 시험은 대역이 아니라 실제 AccountManager(액세스·리프레시·API 키·accountUuid — 생성자가 `accessToken||apiKey`를 `credential`로 받음, account-manager.js:171) → `getStatus({includeIdentity:true})` → 빌더를 돌려 의미 있는 시험이다. `__proto__` 칸이 와도 JSON.parse·객체 펼침은 자기 칸으로만 복사해 프로토타입 오염 없음.
- **소비자(이웃)**: `status --json`을 읽는 곳 — `loadClaudeStatus`→`fromRemote`(이미 `modelRoutes`를 옮김), statusline/install.sh:36·teamclaude-selector.sh:33(둘 다 `accounts`만 읽음, 전과 같음), src/update.js:477·win32-update.js(로컬 풀 전용 — 클라이언트 모드는 `update`를 거절). 모두 영향 없음.
- **문서**: CLAUDE.md는 해당 문장 안에서만 덧붙임, INSTALL-ALL.md는 지시문 「파일:」에 있음. 지시문 「파일:」의 test/hud-statusline.test.js는 바뀌지 않았지만, 그리기 단정을 test/remote-client.test.js에서 `fromRemote`→`normalize`→`claudeStatusText`로 했으므로 합격 기준을 덮는다.
- **자체 점검 파일**: 있음. 적힌 호출자·시험 이름·결과가 위 확인과 맞음.

## 운영 장면
- ① 쌓인 상태: 상태 줄 캐시(`TC_SL_CACHE_TTL` 15초)에 옛 모양이 있으면 그 사이만 꼬리표가 없고 다음 그리기부터 새 모양 — 확인함(render.js loadClaudeStatus, 캐시는 `validStatus`만 봄). 새 칸이 없는 옛 원격 풀은 있는 칸만 넘어감 — 기존 시험 `client mode --json: one JSON object…` 통과.
- ② 두 번째 실행: 상태 없는 한 번 조회라 해당 없음 — 확인함(코드에 파일·전역 쓰기 없음).
- ③ 순서 반대(원격이 새 판·클라이언트가 옛 판, 또는 반대): 원격이 더 새면 이번 구조 덕에 새 칸도 그대로 넘어감(`futureField` 시험이 그 뜻), 원격이 옛 판이면 ①과 같음 — 확인함.
- ④ 바깥 가정: `tailscale serve`가 JSON 본문을 바꾸지 않는다는 가정은 이 레인 전부터의 것이고 이번 diff가 새로 기대지 않음. 가짜 원격의 꼭대기 칸은 실제 빌더가 내는 키와 같음(test/remote.test.js `Object.keys` 단정) — 확인함.

## 범위 밖 수정
없음.
