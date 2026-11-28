# 감사 atp8eub-c5vd9b — tp-fix-entry-gates @chw-wsl, 109b9ce193a0b0074a84726a80d52aade95f8bc8 (1차, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 2** — 착지해도 된다.

범위: `git diff origin/main...109b9ce` — 커밋 47afb95(요청 대상 검사)와 109b9ce(BYOK 허용 목록). 바뀐 파일은 `src/server.js`, `test/server-request-target.test.js`(새 파일), `test/server-byok.test.js`, `CLAUDE.md`, `docs/reference/upstream-README.md`. 원 지시문 `tp-fix-entry-gates-run.md`와 레인 보고 `tp-fix-entry-gates-report.md`도 읽었다.

## 지적

### [낮음] 1. `Expect: 100-continue`가 붙은 요청: 계정은 안 바뀌지만 엉뚱한 답이 나간다 (원래 있던 결함, 이번 diff 밖)
- 위치: `src/server.js:4170-4185`(업스트림 헤더 만드는 곳, `expect`를 거르지 않음) → `src/server.js:5535-5578`(일시 오류 분기)
- 무엇이 틀렸나:
  - undici `fetch`는 `expect` 헤더를 받지 않는다(`UND_ERR_NOT_SUPPORTED`, 메시지 `fetch failed`).
  - 메시지가 `fetch failed`라서 이 실패는 「네트워크 오류」로 분류된다. 그래서 계정이 격리되지는 않는다.
  - 대신 GET이면 계정 셋을 차례로 다 시도한 뒤 응답 없이 소켓을 끊는다. POST면 「Upstream connection failed after dispatch」 502가 나간다.
  - 요청 탓 오류인데 네트워크 오류로 답하는 셈이다. curl처럼 큰 POST 본문에 `Expect`를 붙이는 클라이언트는 이 프록시를 거치면 늘 실패한다.
- 근거(실측, 워커만 띄워서):
  ```
  Expect POST -> HTTP/1.1 100 Continue / HTTP/1.1 502 Bad Gateway | active,active,active
  Expect GET  -> HTTP/1.1 100 Continue (최종 응답 없음, a2→a0→a1 「Network error … switching account」) | active,active,active
  ```
  origin/main 사본에서도 출력이 같았다. 즉 이번 diff가 만든 결함이 아니다.
- 이 레인과의 관계: 원 지시문은 「요청 탓 오류가 더 있는지 그 분기를 훑는다」였다. 레인의 결론(「계정 격리까지 닿는 요청 탓 오류는 URL 부류 하나」)은 맞다. 이 건은 격리가 아니라 답이 틀리는 다른 부류다.
- 고치는 방향: 헤더를 만들 때 `expect`를 홉바이홉처럼 거른다(Node 서버가 이미 100 Continue를 답했으므로 업스트림에 넘길 까닭이 없다). 실패 시험부터 더한다. 이 줄은 server.js 전달 경로라 뒤 레인(tp-fix-server-forward) 몫이다.

### [낮음] 2. `forwardRequest`의 400 갈래는 지금 닿지 않는다
- 위치: `src/server.js:5588` — `ctx.status = isOriginFormTarget(req.url) ? 502 : 400`
- 무엇이 틀렸나: 입구 검사(`src/server.js:2338`)가 origin-form이 아닌 대상을 이미 막는다. BYOK가 `req.url`을 바꾸는 길도 허용 목록이 `/v1/`로 시작하는 경로만 남긴다. 그래서 이 줄은 늘 502다.
- 레인이 「가정/결정」에 「지금은 닿지 않는 방어 층」이라고 이미 적었다. 결함이 아니라 읽는 사람에게 헷갈림을 주는 정도다.
- 고치는 방향: 그대로 두거나, 다음에 이 근처를 고칠 때 502 하나로 줄인다.

## 확인한 것 (지적 없음)

### 항목별 대조
- **[높음] 1. 요청 대상 검사**: 워커 요청 처리 맨 앞(인증·BYOK보다 앞, `src/server.js:2338`)에 있다. 판정 `isOriginFormTarget`은 내보내져 있고, 규칙은 `apiCommand`와 같다(`/`로 시작, `//`로 시작하지 않음). 감독 쪽 검사는 지휘 결정대로 tp-fix-lifecycle 몫이다(`src/index.js`는 아직 이 함수를 쓰지 않는다).
  - 실제 감독(`src/index.js server`, 임시 설정, 가짜 apikey 계정 셋)으로 끝에서 끝까지 재현했다.
    ```
    109b9ce:     OPTIONS * -> 400 · GET *x/ -> 400 · after: active,active,active · next GET /v1/models -> 200
    origin/main: OPTIONS * -> 401 · GET *x/ -> 401 · after: error/send-failed ×3   · next GET /v1/models -> 401
    ```
- **URL을 못 만드는 경우의 판정(`isBuildableUpstreamUrl`)**: fetch가 던지는 `Failed to parse URL`과 자격 증명이 든 URL 오류는 둘 다 메시지에 `fetch failed`가 없다. 그래서 고치기 전에는 격리 분기로 갔다. 새 검사는 그 분기보다 앞이고, 다른 계정으로 넘기지 않는다. 계정과 상관없는 URL이므로 맞다.
- **요청 탓 오류 부류 훑기**를 실측했다. 결과는 레인 보고와 같다.
  - 제어 문자(0x01·0x7f)가 든 헤더: Node 파서가 400으로 거른다.
  - 0xff 바이트가 든 헤더: 200.
  - 본문이 붙은 GET: 본문을 빼고 보내 200.
  - `content-length`·`transfer-encoding`·`expect` 오류: 모두 `fetch failed` 꼴이라 격리되지 않는다(`expect`는 위 낮음 1).
  - TRACE: 재시도 안전 메서드가 아니라 격리 분기에 닿지 않는다.
- **[높음] BYOK 허용 목록**: `/v1/`로 시작하는 경로만 받고, `/v1/oauth/token`·`CLIENT_CREDENTIAL_PATHS`·(cursor 모드의) `isCursorOpenAIPath`·점 경로는 404다. 제어 표면 검사는 모두 바뀐 `req.url`을 보는데, 허용 목록이 그보다 앞에 있다(`isTeamproxyPath`, `stripCursorLane`, `/teamclaude/*`). 워커가 따로 보는 자격 증명 경로 검사(`req.url === '/v1/oauth/token'`, `CLIENT_CREDENTIAL_PATHS` 앞부분 일치)와 BYOK 쪽 검사도 같은 정규화된 경로를 본다.
  - 실제 감독으로 재현했다(BYOK 키와 남의 Origin을 함께 보냄).
    ```
    GET /byok/teamproxy/status -> 404 · POST /byok/teamproxy/accounts/1/disable -> 404
    GET /byok/api/oauth/validate -> 404 · GET /byok/v1/models -> 200 · final: active ×3
    ```
- **[중간] 자격 증명 중계로 BYOK 키가 나감**: 같은 허용 목록으로 막혔다. 시험이 업스트림 호출 0건을 본다.
- **[낮음] 상수 시간 비교**: `keyMatches`로 바뀌었다. 키 길이가 다르면 `timingSafeEqual` 전에 걸러 mismatch로 처리한다.
- **cursor 모드**: `/byok/v1/chat/completions`, `/byok/v1/models`, `/byok/openai/v1/*`, `/byok/teamcursor-lane/*`가 404이고 cursor-agent는 한 번도 실행되지 않는다(시험). 레인이 cursor 모드 BYOK를 의도된 표면이 아니라고 본 근거(BYOK 절은 Anthropic Messages용, cursor OpenAI 명세는 BYOK를 말하지 않음)는 타당하다.
- **원격 BYOK**: 기존 `test/remote.test.js`의 `/byok` 두 건은 실제 감독과 serve 헤더를 거치는 시험이다. 109b9ce에서 통과했다. 원격에서 `/byok/teamproxy/*`로 들어와도 워커의 같은 허용 목록이 키 검사보다 먼저 404를 준다.
- **문서**: CLAUDE.md는 Request flow 1번과 BYOK 「Nothing but plain API paths」 두 문장만, upstream-README는 BYOK 안전 장치 한 항목만 바뀌었다. 지시문 범위와 맞는다.
- **범위**: 범위 밖 수정은 없다. 새 시험 파일 `test/server-request-target.test.js`는 server.js의 시험이라 「그 시험 파일」에 든다.

### 시험·검사 (작업 트리는 바꾸지 않음)
- `node --test test/server-request-target.test.js test/server-byok.test.js test/byok.test.js test/remote.test.js test/server-supervisor.test.js` 결과: tests 99, pass 98, fail 1.
  - 실패 1건은 `teamclaude run starts a missing proxy before launching Claude Code`(「Refusing to signal pid …: lifecycle identity could not be verified」)다.
  - origin/main 사본에서도 같은 시험이 두 번 다 같은 식으로 실패했다. 이번 diff 밖이고, 레인 보고가 「알려진 환경 실패(tp-fix-lifecycle 몫)」라고 적은 것과 같다.
  - 이 시험은 실패할 때마다 임시 감독·워커 쌍을 남긴다. 이번 감사에서 생긴 열 개를 정확한 pid로 끝냈다.
- 새 시험이 옛 코드에서 실패하는지 확인했다. `git archive origin/main`을 임시 폴더에 풀고 새 시험 파일을 넣어 돌렸다.
  - `server-byok`: 허용 목록 시험과 cursor 시험 2건 실패.
  - `server-request-target`: 옛 코드에 없는 판정 함수 import만 빼고 돌렸더니 10/10 실패.
  - 상수 시간 시험은 옛 코드에서도 통과한다. 레인이 회귀 시험이라고 밝힌 것과 같다.
- lint: 109b9ce 사본에서 `npx eslint .`(eslint 10.16.0)가 출력 없이 종료 0으로 끝났다. 저장소에 lock 파일이 없어 `npm ci`는 쓸 수 없다. 레인은 10.15.0으로 돌렸다.
- 전체 `.claude/herdr-verify.sh`는 지시대로 돌리지 않았다.

### 깔리는 순간의 운영 상태
- ① **이미 쌓인 상태**: 앞서 `*` 요청으로 `send-failed`가 된 계정은 이 판이 깔릴 때 재시작으로 풀린다(`error` 상태는 quota 스냅샷에 저장되지 않는다, CLAUDE.md 「Quota persistence」). 기존 BYOK 클라이언트 가운데 `/v1/` 밖 경로를 쓰는 것이 있으면 이제 404를 받는다. 지금 알려진 클라이언트는 Selvi 원격(`/byok/v1/messages`, 142067d)과 Anthropic API(경로가 모두 `/v1/`)뿐이다. 확인함.
- ② **두 번째 실행**: 두 검사 모두 상태가 없는 순수 판정이고 파일이나 참조를 남기지 않는다. 같은 요청을 거듭 보내도 결과가 같다(재현에서 `OPTIONS *`와 `GET *x/`를 이어 보냄). 확인함.
- ③ **순서가 반대일 때**: 감독 쪽 검사(tp-fix-lifecycle)와는 서로 기대지 않는다. 감독은 `*`를 그대로 워커에 넘기고, 워커가 400을 답하는 것을 실제 감독으로 확인했다. 감독 레인이 먼저 착지해도 이 검사는 겹으로 남을 뿐 해가 없다. 감독 레인이 이 함수를 import하려면 이 레인이 먼저 착지해야 하는데, 그것은 그 레인이 rebase할 때 드러난다. 확인함.
- ④ **외부 동작 가정**: 「Node HTTP 서버는 `*`나 절대형 대상을 받는다」「fetch는 자격 증명이 든 URL을 거부한다」 두 가지다. Node v26.13에서 실측했고, 뒤의 것은 WHATWG fetch 명세의 규칙이라 Node 18의 undici도 같다. 업스트림(Anthropic 등)의 동작은 가정하지 않는다. 확인함.

## 재현 파일 (지우지 않음)
- 실제 감독 재현: `/home/ciner/.hctmp.noindex/lSkH6j/tmp.nmXEAyhjvU/e2e.mjs`
- 헤더 부류 실측: `/home/ciner/.hctmp.noindex/lSkH6j/tmp.*/hdr.mjs` (가장 최근 폴더)
- origin/main 사본: `/home/ciner/.hctmp.noindex/lSkH6j/tmp.9hRyJf3qM8`
- 감사가 띄운 프로세스는 남아 있지 않다(`pgrep`으로 확인).

모델·effort: claude-opus-5-5, high(이 세션 지시대로).
