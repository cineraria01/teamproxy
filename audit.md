# 감사 atp8s23-8436lx — tp-test-port-race @ f70c680ab963aa59fb62c8d550e096369b5fd8bb (1차, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 3**

범위: `git diff origin/main...f70c680` (커밋 3개: f0d4ddd claude-recovery 순서, 361e126 포트 도우미 한 벌, f70c680 도우미 보완), 시험 29개 파일(+1181/−1013). 제품 코드 `src/` 변경 0줄 — 지휘 결정 「시험만 고친다」를 지킴.

## 돌려 본 것 (결과)

| 확인 | 명령 | 결과 |
|---|---|---|
| 바뀐 시험 28개 파일 | `git diff --name-only origin/main...f70c680 -- 'test/*.test.js' \| xargs timeout 900 env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test` | tests 422 · pass 421 · fail 0 · skipped 1(기존 `cmd.exe only` Windows 시험) · 41.8 s |
| 린트 | `npm run lint` | 출력 없음(통과) |
| 사본 제거 합격 기준 | `git grep -n "function freePort\|function unusedPort" -- test` | 0건(도우미는 `listen`·`listenOn`·`serveOnFreePort`라는 이름으로 `test/helpers/ports.js` 한 곳) |
| 고르고-닫고-다시-쓰는 패턴 잔존 | `git grep -nE "\.close\(" -- test \| grep -iE "probe\|port"` | `helpers/ports.js:74`(도우미 자신)와 `oauth-callback.test.js:11`(::1 지원 여부 탐지 — 번호를 다시 쓰지 않음)만 |
| 새 시험이 고치기 전 도우미에서 실패하는가 | 361e126의 `ports.js` 사본(+`throwIfPortTaken`만 덧붙임)으로 f70c680의 `test-ports.test.js`를 임시 폴더에서 실행 | 「a CLI server that ended … is started again」 **실패**(`did not take port 50975 (exit 1, attempt 1)`), 나머지 5 통과 — 레인 커밋 본문 주장과 일치 |
| skip/only/TODO 추가 | diff의 `+` 줄 grep | 0건 |
| 작업 트리 | `git status --short` | 변화 없음 |
| 남은 프로세스 | `pgrep -fl` 작업 트리·임시 폴더 | 없음 |

## 확인한 것 (지적 아님)

- **소유 확인이 「남의 서버에 붙는」 길을 막는가**: `owner()`는 상태 파일의 port + lifecycle.id를 읽고, `127.0.0.1:port`의 `/teamclaude/status`(proxy.apiKey + `x-teamcodex-status-identity: 1`)가 같은 `lifecycleId`를 답할 때만 'ours'. `src/server.js:2893`이 identity 요청에만 `lifecycleId`를 싣는 것, `src/index.js:1413`이 상태 파일에 `lifecycle.id`를 쓰는 것을 확인. 다른 시험의 프록시가 같은 apiKey(`tc-test`)를 써도 lifecycleId가 달라 'theirs'. 비-teamclaude 서버(401·비JSON)도 'theirs'. 이전 시도의 상태 파일이 남아도 port가 다르면 null, 같으면 lifecycle 불일치로 'theirs' → 안전한 쪽.
- **macOS `::` 이중 바인드**: 레인 주장(남이 127.0.0.1:P를 쥐어도 모든 인터페이스 서버는 P에 뜬다)은 test-ports 첫 시험이 덮음 — 상태 파일만으론 부족해 HTTP 응답으로 확인하는 설계가 맞다.
- **f0d4ddd(claude-recovery)**: `src/claude-recovery.js:648` `watchSessionAlone`(O_EXCL 잠금)이 `superviseClaude`→`spawnClaude`보다 먼저 await되므로, 「A의 첫 spawn 뒤 B 시작」이면 A가 잠금을 쥔 상태가 보장된다. 단언은 그대로.
- **update 시험 가짜 서버**: `LIFECYCLE = 'lifecycle-' + process.pid + …`로 프로세스마다 달라 소유 확인이 성립(`test/update.test.js:43·61`).
- **단언 불변**: hud-footer·server-supervisor·run-recovery 등은 포트 얻기/띄우기 줄만 바뀜. run-recovery 「replacement supervisor」는 교체 서버를 시험이 띄우도록 바뀜(레인이 「가정/결정」으로 보고, run이 새 포트를 따르는 단언 유지).
- **멈춤 방지**: hud-footer 실서버 요청에 `req.setTimeout(10_000)`(실패로 드러남), `owner()` fetch에 `AbortSignal.timeout(2000)`.
- **CLOSED_PORT 사용처 전수(24곳)**: 서버가 실제로 뜨는 자리가 있는지 하나씩 봄 — agy/grok/cursor `run` 시험은 가짜 status 서버 포트로 덮어씀, run-recovery:1270은 계정 0이라 `run`이 자동 시작하지 않음(`src/index.js:3436-3443`), event-log:189는 apiKey 없음으로 bind 전 거절, server-proxy-host:48은 203.0.113.1 bind 실패, installer류는 가짜 launchctl, lifecycle의 `--version`·`--bogus`·빈 apiKey·accounts는 서버를 띄우지 않음. 현재는 모두 서버 없는 자리.

## 운영 상태 4항목 (시험 전용 변경이라 해당 범위만)

- ① 이미 쌓인 상태: 같은 기계의 다른 `npm test`·다른 레인 서버가 그 번호를 쥔 상태 → lifecycleId 확인으로 'theirs' 판정 후 새 번호(test-ports 첫 시험이 덮음). 이전 시도의 상태 파일 잔존 → 위 「확인한 것」 근거로 안전. **확인함**.
- ② 두 번째 실행: 매 시험 `mkdtemp` 새 폴더, 시도마다 새 포트. **확인함**.
- ③ 순서 반대: 「서버가 포트를 잃고 끝났는데 확인 시점엔 가져간 쪽도 이미 놓음」 → f70c680이 「지금 쥐였나」를 보지 않고 다시 띄움(test-ports 셋째 시험, 옛 도우미에서 실패 확인). **확인함**.
- ④ 외부 동작 가정: macOS 비루트의 1024 미만 포트 bind — 감사가 실측함(아래 낮음 1). fetch의 금지 포트 목록에 4가 없다는 가정은 test-ports 마지막 시험(ECONNREFUSED)이 덮음. **확인함 + 낮음 1**.

## 지적

### 낮음 1 — `CLOSED_PORT` 설명이 macOS에서 사실과 다름(아무도 4번을 못 가져간다는 전제)
- 위치: `test/helpers/ports.js:13-15`
- 무엇: 주석은 「listen(0)은 1024 아래를 주지 않으니 아무 시험 서버도 이 포트를 못 가져간다」고 한다. listen(0)에 대해서는 맞지만, **설정에 CLOSED_PORT를 적은 채 서버가 실제로 뜨면** macOS에서는 비루트도 모든 인터페이스로 4번을 잡는다. 그러면 「4번은 ECONNREFUSED」를 믿는 다른 시험(remote:514 `remote on`이 「서버 없음」을 기대, remote-client:294 등)이 그 서버에 붙는다. 레인도 이 계열(lifecycle 「no accounts」가 CLOSED_PORT에서 다른 벌과 부딪힘)을 f70c680에서 한 번 고쳤다.
- 근거(실측, 이 맥):
  ```
  node -e "…listen(4,'127.0.0.1')…"  → err EACCES
  node -e "…listen(4)…"              → bound any { address: '::', family: 'IPv6', port: 4 }
  ```
  `proxy.host`가 없는 설정은 모든 인터페이스에 뜬다(CLAUDE.md config.js 절).
- 지금 상태: 전수 확인 결과 현재 CLOSED_PORT로 서버가 뜨는 시험은 없다(위 「확인한 것」). 다만 회귀(예: `--bogus`가 서버를 띄우게 되는 제품 회귀)나 앞으로 더해질 시험에서 같은 경합이 조용히 다시 열린다.
- 고치는 방향: 주석을 「서버가 뜨지 않는 설정에만 쓴다 — macOS는 비루트도 `::`로 1024 아래를 잡을 수 있어, 여기서 서버가 뜨면 남의 시험이 붙는다」로 바로잡는다(코드 변경 불필요).

### 낮음 2 — claude-recovery 두 런처 시험의 무한 대기
- 위치: `test/claude-recovery.test.js:2285` `while (calls.A.length === 0) await …setTimeout 1ms`
- 무엇: A가 첫 spawn 전에 실패(예: 제품 회귀로 잠금 단계에서 throw)하면 이 루프는 끝나지 않고, 이 시험엔 `timeout`이 없어(node:test 기본 무한) 전체 `npm test`가 멈춘다 — 이 레인이 없애려던 「멈춤」과 같은 꼴. 지금 제품 코드에선 A가 반드시 spawn하므로 실제로는 안 걸린다.
- 고치는 방향: 시험에 `{ timeout: … }`을 주거나 루프에 상한(예: 5 s 뒤 `assert.fail`)을 둔다.

### 낮음 3 — 레인 자체 점검 파일 없음, 고친 뒤 동시 실행 잔여 실패의 근거가 보고에 없음
- 위치: `~/.local/share/hc-fill/reports/tp-test-port-race.precheck.md` (없음)
- 무엇: 감사 지시가 먼저 읽으라는 자체 점검이 이 기계에 없다. 완료 보고(events.tsv 02:24:47Z)는 「고친 뒤 멈춤 0·포트/순서 0(스냅숏 전용 update 2건·server-429 타이밍 1건만)」이라 했으나, update 2건이 포트와 무관하다는 근거(실패 메시지·위치)가 보고에 없다. update.test.js는 이 레인이 바꾼 파일이다. 감사가 단독 실행한 update 시험은 통과했다.
- 고치는 방향: 다음 보고에 그 2건의 실패 줄을 붙이거나, 포트와 무관함을 한 줄로 밝힌다(착지 막을 일은 아님).

## 원 지시문 대조
- 「덧대기(재시도 횟수·대기 늘리기·포트 대역 나누기) 금지」: `tries = 5`는 기존 대기를 늘린 것이 아니라 「소유 확인 → 새 번호」 구조의 상한이고, 소유를 못 한 원인을 마지막에 보고한다. 위반 아님.
- (가) in-process 서버 `listen(0)` / (나) CLI 서버 소유 확인+새 번호 / (다) 닫힌 포트 전용 이름 — 셋 다 구현됨.
- 범위 밖 수정: 없음(`src/` 0줄). 「작업 중 찾은 버그」로 고친 것은 claude-recovery 순서(f0d4ddd, 지휘 추가 2로 표시됨, 동시 4벌×20회 2/80→0/80 커밋 본문에 숫자).
