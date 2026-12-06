# 감사 보고: tp-upstream-h2-single-conn (1차, `atplwod-lyu4ts`)

- 대상 커밋: `73ca9627f2aa11c624c07767de7c0036f246c485` (`tp-upstream-h2-single-conn: pin upstream fetch to HTTP/1.1 connection pool`)
- 기준 브랜치: `origin/main`
- 바뀐 파일: `src/server.js` (+135), `test/upstream-http1.test.js` (+410)
- 판정 요약: **높음 0 · 중간 0 · 낮음 0** (지적 없음)

## 1. 자체 점검(`precheck.md`) 검증

`~/.local/share/hc-fill/reports/tp-upstream-h2-single-conn.precheck.md`를 읽고 각 항목을 대조했다.

- **이웃 호출자 확인**: `createProxyServer` 프로덕션 호출자는 `src/index.js:1982`(`proxyWorkerCommand`) 1곳뿐이며, `teeConsoleToEventLog('worker')` 이후·`server.listen` 이전에 호출되어 전역 디스패처 고정 및 실패 경고 기록 시점이 맞다.
- **Cursor `node:http2` 격리**: `src/server.js:1353`(`http2.connect`) 및 `src/server.js:3459`(`http2.createServer`)은 미수정이며 `test/server-cursor.test.js` 전체 통과를 재확인했다.
- **바깥 가정(Node v26.13.0 런타임 조회)**: 동일 기계의 Node v26.13.0에서 직접 재조회해 `undici.globalDispatcher.2`(`Agent`, `Symbol(options)`), `undici.globalDispatcher.1`(`Dispatcher1Wrapper`), `NODE_USE_ENV_PROXY=1 HTTPS_PROXY=http://127.0.0.1:9999` 환경의 `EnvHttpProxyAgent`(`Symbol(no proxy agent)` 및 내부 `ProxyAgent`의 `Symbol(proxy agent)` `allowH2: false` 전파)가 기록과 일치함을 확인했다.

## 2. 원 지시문·완료 조건 대조

- **실패하는 시험부터 (origin/main 재현)**: `mktemp -d` 임시 폴더에 `origin/main`을 풀고 `test/upstream-http1.test.js`의 통합 시험 2건을 돌려 둘 다 실패함을 확인했다.
  - `upstream TLS fetch negotiates HTTP/1.1 connection pool instead of single HTTP/2 session`: `AssertionError: expected HTTP/1.1 upstream, got {"path":"/v1internal:generateContent?n=0","httpVersion":"2.0","alpn":"h2","connId":1}`
  - `destroying one upstream HTTP/1.1 socket does not break concurrent requests on other sockets`: `AssertionError: healthy concurrent request 1 must not fail when another socket dies (502 !== 200)`
- **고친 뒤 검증**:
  - 관련 시험군(`test/upstream-http1.test.js`, `test/server-cursor.test.js`, `test/concurrency.test.js`, `test/server-401.test.js`, `test/server-codex-auto-detect.test.js`): **157 pass / 0 fail** (단독 `test/upstream-http1.test.js` 4 pass / 0 fail, 0.38s).
  - ESLint (`npx --yes eslint@10.15.0 src/server.js test/upstream-http1.test.js`): **0 error / 0 warning**.
- **의존성 0개·범위 준수**: `package.json` 미변경(의존성 추가 없음), 커밋 제목 머리 `tp-upstream-h2-single-conn:` 준수, `src/server.js`·`test/upstream-http1.test.js` 외 범위 밖 수정 없음, 개인 경로·계정 문자열 없음.
- **미래 Node 호환 실패 경고**: 심볼 누락·생성자 오류·`dispatch()` 부재·`allowH2: false` 무시·읽기 전용 슬롯 모두 조용히 HTTP/2로 넘어가지 않고 `[TeamClaude] Warning: could not pin upstream fetch to HTTP/1.1 (...)` 경고를 남기며 단위 시험이 이를 덮는다.

## 3. 깔리는 순간의 운영 상태 점검

- ① **이미 쌓여 있는 상태에 처음 돌 때**: 확인함(근거: 워커 시작 시 `createProxyServer()` 전에 `resolveAccounts`·`agyOAuthForServer`가 `await`로 선행 실행되어 `undici.globalDispatcher.2`가 기본 `Agent`로 먼저 초기화되더라도, `configureHttp1FetchDispatcher()`가 `allowH2: false` 새 인스턴스로 교체하고 `undici.globalDispatcher.1`(`Dispatcher1Wrapper`)을 새 인스턴스로 다시 감싼 뒤 기존 `Agent`를 `close()`로 정리함을 Node v26.13.0 실측과 `src/index.js:1753-1982` 추적으로 확인. `NODE_USE_ENV_PROXY=1` + `HTTPS_PROXY`/`HTTP_PROXY` 조합에서도 `EnvHttpProxyAgent`가 프록시 URL을 유지한 채 내부 `no proxy agent`와 `ProxyAgent`의 `proxy agent`에 `allowH2: false`를 전달함을 실측 확인).
- ② **같은 길이 두 번째 돌 때**: 확인함(근거: `http1PinnedDispatchers`(`WeakSet`)로 이미 고정된 디스패처를 기억해 2회차 호출은 `alreadyPinned: true`로 즉시 반환하며 기존 풀을 닫거나 재생성하지 않음. 실패 시에도 `loggedGlobalHttp1Warning`으로 전역 경고 1회 제한. `test/upstream-http1.test.js` 멱등 시험 및 다중 `createProxyServer()` 시험군 157건 통과로 확인).
- ③ **순서가 반대일 때(지연 로드·테스트 대역 선행 등)**: 확인함(근거: 모듈 로드 시 원본 `fetch`를 `NATIVE_FETCH`로 보존하고, `void target.Headers` → `NATIVE_FETCH('http://127.0.0.1', { signal: AbortSignal.abort() })` 순으로 undici 지연 로드를 유발하므로 첫 `fetch` 이전 호출과 `globalThis.fetch` 대역 교체 이후 호출 모두 동작함. Node v26.13.0 실측 및 `test/concurrency.test.js`·`test/server-401.test.js`·`test/server-codex-auto-detect.test.js` 통과로 확인).
- ④ **외부 서비스·런타임 실제 동작 가정**: 확인함(근거: Node v26.13.0 내장 undici 8.12.2의 `Agent`·`Dispatcher1Wrapper`·`EnvHttpProxyAgent` 심볼 구조 및 `ALPNProtocols: allowH2 ? ... : ['http/1.1']` 분기를 직접 검사했고, CI 하한 Node 20.19(undici 6)·Node 24(undici 7)의 `undici.globalDispatcher.1` 단독 배치와 `ALPNProtocols: ['http/1.1']` 동작도 확인함. 5개 공급자 중 HTTP/2가 필수인 Cursor 양방향 스트림은 `node:http2` 직접 연결이라 영향 없음을 `test/server-cursor.test.js` 28건 통과로 확인).

```hc-findings
```
