# 감사 tp-fix-token-sync @chw-wsl — 6eadd526ff6fa1ee5420931cf9ca7832788dca8c (1차, 읽기 전용)

모델·effort: claude-opus-5-5 · high
범위: `git diff origin/main...6eadd526` (9커밋, src/config.js·src/index.js·src/reauth.js·src/oauth.js·CLAUDE.md·test/config.test.js·test/reauth.test.js·test/run-env.test.js·test/test_model_recovery_gate.py)

## 판정: 높음 0 · 중간 0 · 낮음 2

## 지적

### [낮음 1] 갱신이 도는 동안 디스크에 들어온 가져오기·재인증 자격을, 늦게 끝난 갱신 결과가 덮는다
- 위치: src/config.js:324-327 (`createTokenRefreshPersister`의 충돌 분기 `!storedCredentialMatches(...) && !diskIsStaler(diskAccount, newTokens)`)
- 무엇이: 「디스크가 갱신 직전 값과 다르다」의 까닭을 만료 시각으로만 가린다. 디스크 값이 다른 프로세스가 방금 넣은 자격이라도 그 만료가 방금 받은 갱신 결과보다 이르면(예: `teamclaude import`가 Claude Code 자격 파일에서 읽은, 몇 시간 전에 발급된 토큰) 「우리 저장 실패」로 보고 덮는다. 고치기 전에는 디스크 값을 채택했다.
- 근거(재현, 임시 설정): 디스크 `rtX`(만료 +1h, 가져오기가 넣은 값), 갱신 직전 `rt0`, 갱신 결과 `rt2`(만료 +8h)로 `createTokenRefreshPersister`를 부르면 `disk after: rt2 live: rt2` — 가져온 자격이 사라지고 CLI는 「Updated account」를 이미 찍은 뒤다. 갱신 왕복(1초 안쪽) 사이에 가져오기가 끼어야 하므로 창이 좁고, 남는 `rt2`도 살아 있는 체인이라 계정이 죽지는 않는다. 다만 요청 경로 401로 격리된 계정(체인은 갱신되는데 access가 거절됨)을 가져오기로 고치려던 경우에는 고침이 조용히 되돌려진다.
- 지휘 결정(「동기화 경로와 같은 만료 비교 규칙」)을 그대로 따른 결과라 착지를 막지 않는다.
- 고치는 방향(나중): 저장이 실패할 때 그 계정에 「디스크에 남은 우리 옛 값」(= 실패한 저장의 `previousTokens`)을 메모리에 적어 두고, 충돌 분기는 디스크가 그 값과 **같을 때만** 우리 실패로 본다. 만료 비교 없이 정확하고, 다른 프로세스가 쓴 값은 지금처럼 채택된다.

### [낮음 2] 프로필 없는 가져오기의 토큰 일치가 `--name`보다 앞서, 다른 계정의 이름으로 바꿔 이름이 두 벌이 된다
- 위치: src/config.js:264-277 (`planOAuthImport`)
- 무엇이: 토큰이 맞는 항목을 대상으로 고른 뒤 이름을 `name`(요청 이름)으로 바꾸는데, 그 이름이 다른 항목에 이미 있는지 보지 않는다.
- 근거(재현): `[{lt-1, rtX, uuid 없음}, {lt-2, uuid u2}]`에 `--name lt-2`, 프로필 실패, `refreshToken rtX` → `0 [ 'lt-2:-', 'lt-2:u2' ]`. 이름이 두 벌이면 `sameAccountIdentity`의 이름 비교가 두 항목에 다 맞아 `enable lt-2` 등이 엉킨다.
- 같은 꼴은 고치기 전에도 있었다(프로필 uuid가 lt-1에 맞고 `--name lt-2`면 똑같이 두 벌, origin/main `upsertOAuthAccount`도 이름 중복을 안 봄 — `assertNameFree`는 `--json` 모드만). 이번 수정이 그 길을 프로필 실패 경우로 넓혔을 뿐이고, 사용자가 다른 계정의 이름을 잘못 준 경우에만 난다.
- 고치는 방향: `planOAuthImport`에서 대상(index≥0)과 다른 항목이 이미 `name`을 쓰면 오류(또는 `assertNameFree`를 json 모드 밖에도). TUI가 이 함수를 쓰게 될 tp-fix-tui와 함께 보면 한 곳에서 끝난다.

## 확인함 (지적 없음)

- **[높음] 저장 실패 뒤 옛 토큰으로 되돌림** — 고쳐짐. 충돌 분기가 `diskIsStaler`로 우리 실패한 저장을 가리고, 실패하면 60초(unref) 뒤 같은 저장을 다시 부른다(계정이 아직 그 토큰을 쥘 때만, `accounts[account.index] === account` 확인). 다음 갱신(T2, previous T1, 디스크 T0)은 T0가 더 일러 T2를 쓴다. 재시도 앞에 다른 갱신이 오면 재시도는 손을 떼고 새 갱신이 저장한다. codex·agy·grok 갱신 결과에도 `expiresAt`가 있어(codex.js:71·137, agy.js:273, grok.js:58) 같은 규칙이 먹는다.
- **`diskIsStaler` 정규화** — `normalizeExpiresAt` 두 쪽, 둘 다 있을 때만 참. `import --json`은 `upsertOAuthAccount` → `planOAuthImport`에서 ms로 저장(index.js:2554→2577), `importCredentials`도 정규화(oauth.js:21).
- **[중간] 프로필 실패 가져오기** — `planOAuthImport`가 uuid → 같은 refresh/access 토큰(다른 uuid 항목 제외) → 이름 순, 대상의 `accountUuid`·라우팅 설정을 이어받음. `index.js` `upsertOAuthAccount`가 잠금 안의 새 설정으로 부름. TUI는 지휘 결정대로 손대지 않았고 보고에 함수 계약이 적혀 있다.
- **이름 변경 동기화**, **디스크 자격을 다시 쓰지 않음**(`persist=false` + 설정 사본에 `applyOAuthTokens`), **재인증 꼬리표 되돌리기**, **`sameAccountIdentity`/`findAccountByIdentity` 한 벌**(reauth.js의 configAccount 찾기가 uuid 없는 설정 항목도 이름으로 찾게 된 것은 같은 계정이라 맞음), **`saveConfig` 삭제**(src 사용처 0), **`'exhausted'` 읽는 곳 삭제**(index.js 한 곳, run-env 시험 예 하나 — 「작업 중 발견해 함께 고침」으로 적힘).
- **API 키 교체 회복(`updateAccountTokens`로)** — 고치지 않음이 맞다: `updateAccountTokens`는 `type !== 'oauth'`면 돌아간다(account-manager.js:2141). 레인 보고에 까닭과 넘길 레인이 적혀 있다.
- **순환 import 없음**: config.js가 새로 부르는 oauth.js·codex.js·subscription.js는 config.js를 부르지 않는다(oauth.js·codex.js의 import 목록 확인).
- **CLAUDE.md** — config.js 설명과 「Never overwrite fresher tokens」 문장만 맞춤, 동작과 일치.
- **범위** — 지시 파일 + 시험 파일 + 해시 상수 한 줄(`test/test_model_recovery_gate.py`, sha256 `4d77c6c9…2136`이 지금 src/config.js와 같음을 `sha256sum`으로 확인).

## 운영 상태 (깔리는 순간)

- ① 이미 쌓인 상태: 디스크에 초 단위 `expiresAt`가 있는 설정 → 이제 정규화해 비교하므로 더 맞게 동작(시험 「disk sync applies a newer credential whose expiresAt is in seconds」). 같은 refresh 토큰을 쥔 중복 항목이 이미 있으면 `planOAuthImport`는 첫 항목을 고른다(덜 망가뜨림, 더 늘리지 않음). 확인함(코드·시험).
- ② 두 번째: 저장 재시도는 실패할 때마다 다시 걸리고 성공·토큰 교체·계정 삭제로 멈춘다. 같은 값을 두 번 써도 해가 없다. 확인함(시험 「a refreshed token whose save failed is saved again later」).
- ③ 순서 반대: 재시도 전에 다음 갱신이 옴 → 재시도 건너뜀, 새 갱신이 저장(코드 349-351). 가져오기가 갱신 중에 끼면 → 낮음 1.
- ④ 외부 가정: Anthropic refresh token 회전(앞 값 무효)은 저장소 CLAUDE.md의 기존 사실, 이 레인이 새로 가정한 외부 동작 없음. 재시작 사이에 걸린 재시도는 사라진다(메모리 타이머) — CLAUDE.md 문장에 「while the live account still holds the token」으로 범위가 적혀 있다.

## 돌린 시험

- `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test test/config.test.js test/reauth.test.js test/run-env.test.js` → tests 75, pass 75, fail 0.
- `npx --no-install eslint src/config.js src/index.js src/reauth.js src/oauth.js test/config.test.js test/reauth.test.js` → 0 (eslint v10.16.0).
- 고치기 전 실패 확인: 6eadd526 사본(`git archive`)에서 src/config.js의 수정만 되돌린 판(충돌 분기 `diskIsStaler` 빼기, 재시도 끄기, 토큰 일치·uuid 이어받기 빼기, 정규화 빼기, 이름 옮기기 빼기, `persist` 원래대로)으로 `test/config.test.js` → fail 8 / pass 19: 「a refreshed token whose save failed is not replaced …」「… is saved again later」「diskIsStaler compares …」「disk sync applies … seconds」「disk sync carries a rename …」「disk sync does not write …」「import by name without a profile keeps …」「import without a profile updates …」. 고친 판에서는 모두 통과.
- 파이썬 관문 `python3 -m unittest discover -s test -p test_model_recovery_gate.py` → 3개 중 2 실패. 안의 not ok는 「teamclaude run starts a missing proxy before launching Claude Code」(`Refusing to signal pid …: lifecycle identity could not be verified`)와 같은 시험을 도는 「active recovery bounds …」뿐이고, 앞의 것은 **origin/main 사본(`git archive origin/main`)에서도 같은 오류로 실패** → 이 기계 환경 실패, 레인과 무관(레인 보고의 알려진 환경 실패 2건과 같음). 뒤의 것은 감독 환경변수를 빼고 따로 돌리면 통과.
- 전체 `npm test`·`.claude/herdr-verify.sh`는 지시대로 돌리지 않음.

## 정리

- 이 감사의 시험이 남긴 `src/index.js server` 9개(TMPDIR `KTDG5X` 아래 임시 설정: pid 93134·96377·97031·101269·107116·108310·110445·116073·120387, 각 워커 자식 포함)는 정확한 pid로 끝냈고 남은 것 없음을 `ps`로 확인.
- 내 것이 아닌 남은 서버: 다른 TMPDIR `KSExqV`의 임시 설정 서버 5개(pid 42863·47470·49927·53702·54709, 06:40~06:41 시작, 이 작업 트리의 `src/index.js server`, 설정 `teamclaude-run-autostart-*`·`teamclaude-run-recovery-port-move-*`)가 떠 있다. 감사 시작 전에 생긴 것(레인의 마지막 시험 실행으로 보임)이라 건드리지 않았다 — 레인 `hc-lane clean` 전에 그 pid로 정리 필요.
