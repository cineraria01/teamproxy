# 감사 atp8klc-9u7mew — tp-fix-probe-entitlement @ 93387788f1cdefc2be15a25f02920c4cbcbe2345 (1차, 읽기 전용)

감사자: Claude Opus 5.5 (claude-opus-5-5), chw-wsl. 범위 `git diff origin/main...9338778` (커밋 1개, 8 파일 +613/−126). 원 지시문 `tp-fix-probe-entitlement-run.md`의 범위·결정 1~4·시험·합격 기준과 대조했다.

## 판정: 높음 0 · 중간 0 · 낮음 3

## 돌려 본 것 (작업 트리 무변경)

| 명령 | 결과 |
|---|---|
| `node --test test/server-warmup-entitlement.test.js test/quota-freshness.test.js test/warmup.test.js test/warmup-oauth-usage.test.js test/server-anthropic-model-404.test.js test/server-anthropic-credits-required.test.js test/tui.test.js` (세션 변수 뺌) | **148 통과 / 0 실패** |
| `node --test test/account-manager.test.js test/status-cli.test.js test/hud-render.test.js test/hud-statusline.test.js test/remote.test.js test/server-rotation.test.js test/concurrency.test.js` | **183 통과 / 0 실패** |
| 고치기 전 코드: `git archive origin/main src package.json`을 `mktemp -d` 폴더에 풀고 새 시험 두 파일만 넣어 실행 | **10 실패 / 28 통과** — 새 시험 5개 전부(server-warmup-entitlement)와 quota-freshness의 새·바뀐 시험 5개(needsRemeasure 집합, limit 줄 낡음, 한도 계정 타이머 재측정, R Fable 두 건)가 옛 코드에서 실패. 새 코드에서는 모두 통과 |
| `npx eslint@10.15.0` (바뀐 src·test 6개) | 종료 0 |
| `sha256sum src/account-manager.js` | `6f197aa2…a9adf` = `test/test_model_recovery_gate.py` 새 해시 줄과 같음 |
| `git merge-base --is-ancestor origin/main HEAD` (fetch 뒤) | origin/main 위에 있음 |

전체 `npm test`·`herdr-verify.sh`는 지시대로 돌리지 않았다. 띄운 상주 프로세스 없음(옛 코드 사본 실행은 `timeout 300`으로 감쌈, 끝난 뒤 pgrep 확인).

## 지적

### 낮음 1 — CLI `reload` 결과 줄은 못 잰 계정 이름·까닭을 아직 보이지 않는다
- 위치: `src/index.js:3811` 부근(`Re-measured M/N … the rest failed or were skipped`), `src/index.js:2969`(`--json`은 `measured/targets/total`만 넘김)
- 무엇: 결정 2 「R의 결과 줄(targets/measured)이 못 잰 계정 이름과 까닭을 함께 보인다」. 서버 쪽은 됐다 — `refreshQuotaAll`이 `unmeasured: [{name, reason}]`를 돌려주고(`src/server.js:2229`), 두 reload 엔드포인트가 그대로 실으며, 서버 로그에 `Quota re-measure: not measured — "a1" (HTTP 404 not_found_error)` 한 줄이 남는다(TUI는 이 로그 줄을 활동 칸에 보인다). 그러나 `teamclaude reload`(CLI)와 `--json`은 이 필드를 읽지 않아 터미널 사용자에게는 옛 문구가 그대로다.
- 까닭: `src/index.js`는 이 레인 「파일:」 밖(다른 레인 소유)이라 레인이 못 고친 것으로 보인다. 결함이 아니라 마무리 누락이다.
- 고치는 방향: index.js 레인(또는 후속)에서 `data.unmeasured`를 결과 줄 뒤에 `"lt-3" (HTTP 404 not_found_error)` 꼴로 붙이고 `--json`에도 싣는다.

### 낮음 2 — 「그 밖의」 자리는 「가장 최근」이 아니라 「처음」 수락 템플릿을 지키고, 시험 머리말은 「latest」라고 적는다
- 위치: `src/server.js:712`(`probeTemplateWanted`: 자리가 비었거나 복원본일 때만 커밋), `test/server-warmup-entitlement.test.js:10`(「the latest other one」), CLAUDE.md 「each slot keeps its first fresh shape」
- 무엇: 지휘 결정 1은 「창 유도 템플릿 / 그 밖의 **가장 최근** 수락 템플릿」이다. 구현은 프로세스 안에서 처음 신선하게 수락된 비창 모양을 끝까지 쓴다(본문 파싱을 커밋 가능할 때만 치르는 옛 원칙 유지 — CLAUDE.md는 코드대로 적었다). 실무 위험은 작다: 그 자리를 채우는 것은 보통 Claude Code의 haiku/opus 요청이고 여섯 계정 모두 받는 모델이다. 다만 첫 비창 모양의 모델이 어떤 계정에 권한이 없으면(두 자리 모두 표시) 그 계정은 6시간 TTL마다 404 두 번을 다시 받고 재시작 전까지 안 재진다 — 「가장 최근」이었다면 다른 모델 요청이 바로잡았을 길이다. 시험 머리말과 코드·문서가 서로 다르게 말하는 것도 정리할 일이다.
- 고치는 방향: 「처음」을 유지하려면 시험 머리말을 코드대로 고치고 보고 「가정/결정」에 까닭(파싱 비용)을 적는다. 「가장 최근」으로 가려면 비창 2xx마다 파싱 비용이 생기니, 그 자리의 모델이 어떤 계정에 미지원 표시를 받은 때만 교체를 허용하는 쪽이 비용 없이 맞다.

### 낮음 3 — 바쁜 계정도 권한 404 뒤 즉시 재탐침을 보낸다(R 문서 문장과 어긋남, 영향 미미)
- 위치: `src/server.js:2075`(`measureAgain` → `warmupAccount(account, { force: true, again: true })`)
- 무엇: R 문서는 「the template as committed only when … the account was idle when R started (a busy one's own responses refresh 5h/7d)」인데, 바쁜 계정(R·Fable 패스가 실제 자리로 탐침)이 창 템플릿에 404를 받으면 다른 자리 템플릿 탐침을 하나 더 보낸다. 실제 자리를 잡고 상한을 넘지 않으므로 해는 없고, 표시가 걸려 있어 6시간 TTL당 한 번뿐이다.
- 고치는 방향: 필요하면 `measureAgain`에 「처음 호출 때 `reserved`가 아니었음」을 더하거나, 문서 문장에 이 예외를 적는다. 착지를 막을 일은 아니다.

## 확인함 (지적 없음)

- **결정 1 (한 곳에서 고르기)**: `probeTemplateFor`(`src/server.js:1885`)가 warm-up·`topUpModelWeekly`·`remeasureStale`·`refreshQuotaAll`·`topUpPartialQuota`·`recheckSubscriptionDisabled`가 모두 지나는 `warmupAccount` 안에서 쓰이고, Fable 모델 판단 `modelWeeklyModel(account)`도 그 함수를 읽는다. 조건이 네 군데에 흩어지지 않았다. 모델 이름 하드코딩·새 설정 키 없음.
- **같은 판정·표시**: 탐침 404는 요청 길의 `isAnthropicModelNotFound(text, template.model)`(정확한 본문, 대괄호 접미사 제거)와 `markModelUnsupported(…, ANTHROPIC_MODEL_NOT_FOUND_TTL_MS)`를 그대로 쓴다. 재귀는 표시된 모델을 다시 고르지 않으므로 최대 두 번(두 자리 모두 표시되면 null로 멈춤, 두 자리가 같은 모델이어도 멈춤).
- **창 유도 404의 Fable 처리**: `!model && template._elicitsModelWeekly`면 `_mwProbeAt`를 지워 다음 바퀴 Fable 패스가 바꿔 보내기로 잰다(시험 「the timer: … Fable window by the swap」이 고정).
- **헛탐침 로그**: 계정·모델 구간에 한 줄, HTTP 코드와 정규식으로 거른 `error.type`만, 본문·토큰 없음(시험이 `secret detail`·`tok-0` 부재 확인). 2xx 헤더 없음·400·`rejected` 아닌 429·5xx 네 경우 모두 시험됨. 2xx 본문은 읽지 않고 cancel, 오류 본문만 읽음(탐침 시한 신호 안).
- **결정 3 (한 집합)**: `_keepsMeasured`(켜짐·오류 아님)를 `needsRemeasure`·`isQuotaStale`·`topUpModelWeekly` 대상·그 뒤 템플릿 재시도가 함께 쓴다. `isQuotaStale`은 여전히 저장된 값만 읽는다(창 쓸기 없음 — TUI 재진입 규칙 유지, `tui.test.js` 통과). 계정 상태 값은 `active`/`error`뿐이라 옛 `status === 'active'` 조건과 같은 뜻. 한도 계정 탐침이 `rejected` 429를 받아도 `status: active`, `rateLimitedUntil: null`, 오류 없음, 전역 쿨다운 없음(다음 클라이언트 요청이 1초 안에 a0에서 200)을 시험이 고정.
- **결정 4**: 해시 줄 갱신 확인(위 표). CLAUDE.md 「Active warm-up」·「Idle re-measure」·「Freshness stamp」·「Per-account model entitlement 404」 문장이 코드와 맞다(낮음 2·3의 표현 차이 빼고).
- **R 결과의 이름 노출**: `unmeasured[].name`은 로컬 전용 `/teamclaude/reload`(프록시 키가 있으면 필수)와 원격 토큰을 거친 `/teamproxy/reload`로만 나간다. 같은 관문의 `/teamclaude/rotate`가 이미 계정 이름·UUID를 돌려주므로 새 노출 범위가 아니다. 까닭 문자열에 토큰·본문 없음.
- **범위**: 고친 파일은 지시문 「파일:」 + 그 시험 파일(`test/warmup*.test.js` 두 개는 기존 시험의 기대값 조정 — 로그 문구·`unmeasured` 필드). 범위 밖 수정 없음.

## 깔리는 순간의 운영 상태

- ① **이미 쌓인 상태**: 확인함. 지휘 맥 스냅샷은 옛 한 자리(`claude-mythos-5-2`, `_elicitsModelWeekly: true`) → `importProbeTemplate`가 창 자리에 넣고 그 밖 자리는 빈다(시험 「an old single slot still loads」). 미지원 표시는 스냅샷에 없으므로(메모리 전용) 재시작 뒤 lt-3·lt-6은 첫 탐침에서 404 → 표시. lt-3의 `updatedAt`은 436분 전, `_remeasureAt`은 재시작으로 0이라 **첫 타이머 바퀴(기본 `warmupIntervalMs` 5분)** 에 대상이 된다. 먼저 OAuth 사용량 보고(`refreshAnthropicUsage`)가 되면 탐침 없이 바로 재진다(옛 코드는 한도 계정을 대상에서 뺐기에 이 길도 안 탔다). 보고가 안 되면 탐침: 재시작 뒤 비-Mythos 요청(Claude Code의 haiku/opus 호출)이 한 번이라도 지나갔으면 그 자리로 즉시 재측정 → **약 5분 안**. 그런 요청이 아직 없으면 「no other probe shape yet」 한 줄을 남기고, `_remeasureAt` 간격(`quotaMaxAgeMs` 15분) 뒤 다시 → **최악 약 20분 + 비창 요청 하나**. 롤백(옛 판이 새 스냅샷을 읽음): 옛 `importProbeTemplate`는 알려진 필드만 복사하므로 최상위 창 템플릿을 읽고 `other`는 무시 — 안전.
- ② **두 번째 돌 때**: 확인함. 새 스냅샷은 두 자리(`other`) 왕복(시험 round trip). 재시작마다 표시가 사라져 거부 계정마다 404 한 번·로그 한 줄이 다시 나온다(재시작당 1회, 스팸 아님). 같은 프로세스 안 두 번째 R·타이머는 표시 덕에 거부 모델을 다시 보내지 않음(시험 「never again inside the TTL」·「nothing it cannot use is sent again」).
- ③ **순서가 반대**: 확인함. 창 템플릿만 있고 그 밖 자리가 빈 상태에서 R·타이머가 먼저 돌면 「no probe shape it can use」/404 한 줄과 R `unmeasured` 까닭으로 드러나고, 나중에 비창 요청이 그 자리를 채우면 다음 간격에 재측정(시험 「no other template yet」). 같은 때 server.js를 고치는 다른 레인과는 탐침 함수 밖을 건드리지 않았고, 브랜치는 지금 origin/main 위에 있다 — 착지 때 hc-lane이 다시 rebase한다.
- ④ **외부 서비스 가정**: (a) 권한 없는 모델 → 정확히 `404 {"error":{"type":"not_found_error","message":"model: <id>"}}`: 지휘가 2026-11-29 lt-3·lt-6에 같은 요청을 보내 실측했고, 요청 길이 2026-11-21부터 같은 판정으로 운영 중이다. (b) 한도 계정 탐침 → 헤더가 실린 `rejected` 429: R이 이전부터 이 가정으로 한도 계정을 재 왔고(CLAUDE.md Forced fleet re-measure), 시험은 가짜 업스트림이다 — 실측 근거는 R의 운영 이력이다. (c) 같은 요청에 모델만 opus로 바꾸면 lt-3 200: 지휘 실측.
