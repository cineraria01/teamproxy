# 감사 보고 — tp-fix-server-stream @ d4703071e28528ffcd526f806919b5b62bc54dc4 (차수 atp8j7a-uqednl, 1차)

- 감사 범위: `git diff origin/main...d4703071` — CLAUDE.md, src/server.js, src/sse.js, test/server-midstream.test.js, test/sse.test.js (커밋 11개)
- 감사자: Opus 5.5 (claude-opus-5-5), effort high, chw-wsl, 읽기 전용(코드 수정·커밋·push 없음)
- 판정: **높음 0 · 중간 0 · 낮음 1** — 착지를 막는 결함 없음

## 돌린 것과 결과

| 확인 | 명령 | 결과 |
|---|---|---|
| 바뀐 범위 시험 | `node --test test/server-midstream.test.js test/sse.test.js test/server-stream-usage-multibyte*.test.js test/supervisor-midstream.test.js` | 51 통과 · 0 실패 (multibyte 시험 둘 포함) |
| 새 시험이 고치기 전에 실패하는가 | origin/main을 `git archive`로 임시 폴더(`~/.hctmp.noindex/ooctuu/tmp.iWkP3KzXpi`)에 풀고 새 시험 파일 두 개만 덮어 실행 | 새 시험 10건 **모두 실패**(fail 10 · pass 34). SseFramer 골든 2건은 옛 코드에서도 통과 — 동작을 지키는 시험이라 맞다 |
| 처리기 변경이 다른 프록시 경로를 깨는가 | `node --test test/server*.test.js test/supervisor*.test.js` (36+ 파일) | 424 중 423 통과. 실패 1건은 아래 「범위 밖 참고」(origin/main에서도 똑같이 실패). 새로 넣은 보장 층 로그 `finished with its response still open`은 **0번** 찍힘 — 정상 경로가 응답을 연 채 돌아오는 곳이 없다 |
| lint | `npx --yes eslint@10.15.0 src/server.js src/sse.js test/server-midstream.test.js test/sse.test.js` | 출력 없음, 종료 0 |
| SseFramer 경계 탐색 좁히기가 출력을 바꾸는가 | 옛판(origin/main)과 새판에 같은 무작위 바이트(`\n` `\r` 등 섞음)를 무작위 조각(1~7바이트)으로 먹이는 차등 퍼즈 20,000회, 작은 `maxBufferedBytes`로 passthrough 전환도 섞음 | `runs=20000 diffs=0` (돌려준 바이트·pending·sawTerminal·passthrough 모두 같음) |
| 끊긴 클라이언트에 보장 층이 헛 502·헛 로그를 내는가 | Node 26.13에서 클라이언트가 끊은 뒤 `res` 상태 실측 | `destroyed=true writableEnded=false headersSent=false` → `endFailedResponse`·맨 바깥 finally 모두 `res.destroyed`로 건너뜀 |

## 지시문 항목별 대조

1. **[중간] continuity에서 message_stop 뒤 소켓 끊김 → 529**: `src/server.js:6048-6059` 고침이 지시문 안과 같음(transactional이면 sawTerminal일 때 `break` → 6166 이후 `flushTransaction`). 시험 `continuity mode: a socket death AFTER message_stop …`(옛 코드 실패 확인). 끝 이벤트 뒤 남은 조각을 내보내는 것은 비-transactional 회복 모드의 같은 경우와 똑같다. `completed`는 `endedNormally`가 false라 false — 비-transactional 쪽과 같은 규칙이라 회귀 아님.
2. **[중간] 버린 시도의 staged 바이트가 전역 예산에 남음 + 502 문구**: `stagedReservedBytes`(5844)를 `stageChunk`에서 세고 finally(6218)에서 헤더가 안 나갔을 때만 돌려준다. 확인한 길: preStreamFailure·limitExceeded(헤더 전) → 돌려줌 / flush로 헤더가 나감 → 요청 끝(`finish`/`close`)에 풀림 / 클라이언트가 먼저 끊김(`close` → `responseReleased=true`) → `releaseReservedResponseBytes`가 `responseReleased`에서 바로 돌아가 두 번 놓기·underflow 없음 / flush 첫 읽기에서 던짐(헤더 전) → 돌려준 뒤 처리기 catch가 502. 문구는 `limitReason`으로 나뉨(`buffer-budget` 세 곳, `response-limit` 한 곳 — `limitExceeded`를 세우는 곳 전부에 이유가 붙음). 시험 2건(옛 코드 실패 확인).
3. **[중간] recovery 스트림 도중 예산 부족 → 조용한 잘림**: 6146-6155. 주입 조건이 지시문 안과 같고, framer가 예산 실패로 `null`을 돌려줄 때 완성 프레임도 내보내지 않으므로 이미 나간 바이트는 프레임 경계에서 끝난다(주입이 깨끗함). 호출부(5398)는 헤더가 나갔으면 502를 건너뛰고 `outcome.injected` 로그 줄(5483)을 찍는다. 시험 1건(옛 코드 실패 확인).
4. **[낮음·두 번째 수정] 응답이 안 끝나는 구조**: 구조 수정으로 고침 — `streamResponse` finally는 정리 사슬을 안쪽 try에, `res.end()`를 바깥 finally에 둠(6201-6224). 처리기 안쪽 catch·바깥 catch가 `endFailedResponse`(헤더 전 502, 뒤 destroy)를 부르고, 프록시 경로 맨 바깥 finally(3102-3107)가 열린 응답을 로그 한 줄과 함께 닫는다. `/teamclaude/status`는 본문을 만든 뒤 `writeHead`. 덧댄 예외·스위치 없음. 시험 3건(옛 코드에서 셋 다 「열린 채」로 실패 확인).
5. **[낮음] codex 1 MiB 넘는 이벤트 뒤 사용량 집계 꺼짐**: `usageBufferDisabled = true` 한 줄만 지움. 시험 1건(옛 코드 실패 확인).
6. **[낮음] codex 끝 이벤트 관찰 SseFramer가 예산 밖**: worker 쪽은 `createEncodedSseObserver`와 같은 꼴(aux 예약·해제, push 뒤 `releaseForwarded`)로 고침. `releaseForwarded(observed.length)`는 `forwardedReservationBytes`(부모 길이) 전체를 놓고 나머지만 장부에 남겨 맞다. supervisor `src/index.js:1240`은 지시문대로 손대지 않음(남김). 시험 1건(옛 코드 실패 확인).
7. **[개선] 본문 도중 끊김 로그**: `req.aborted || err.code === 'ECONNRESET'`이면 로그 생략, 응답 마무리는 그대로. 시험 1건(옛 코드 실패 확인). relayRaw는 자기 오류를 스스로 잡으므로 upstream 쪽 ECONNRESET이 이 조건으로 숨겨질 길은 찾지 못함.
8. **[개선] 주석·문서**: server.js 두 곳과 CLAUDE.md Request flow 7·Mid-stream 절의 해당 문장만 고침. 고친 문장이 실제 동작(legacy는 평범한 종료, `endFailedResponse`)과 맞음.
9. **[개선] SseFramer.push 이차 비용**: 경계 탐색만 좁힘(떼어 내기는 지시대로 안 함). 불변식(「pending에는 완성 경계가 없다」)은 push의 세 갈래(경계 없음·나머지·passthrough)와 `takePending`에서 모두 성립함을 코드로 확인했고, 위 차등 퍼즈로 출력이 같음을 확인.

범위: 바뀐 파일이 지시문 「파일:」 4개와 CLAUDE.md(문서 규칙이 허용)뿐. 범위 밖 수정 없음. 커밋 제목 머리 `tp-fix-server-stream:` 지킴. 비밀값 없음.

## 지적

### [낮음] 예산이 모자라 codex 끝 이벤트 관찰이 멈추면 그 스트림의 성공 증거가 빠진다 — 시험 없음
- 위치: `src/server.js:6129-6132`(관찰 멈춤), `6199-6200`(`responseCompleted`), 쓰는 곳 `5489-5497`
- 무엇: 고침 6으로 관찰자가 공유 예산을 쓰게 되면서, 예산이 모자라면 `terminalObserver.limitExceeded`로 관찰을 멈춘다. 그러면 그 스트림의 `response.completed`를 못 봐 `outcome.responseCompleted`가 false가 되고, codex의 `markAccountSuccess`(자동 해지 감지 감시의 연속 실패 수를 지우는 양의 증거)와 `markCapacityRecovered`가 그 요청에서 빠진다. 전에는 관찰자가 예산 밖이라 늘 봤다.
- 근거: 코드 읽기. 새 시험 `codex: the terminal observer's held partial event …`는 다른 요청 B가 502가 되는 것과 A의 본문만 보고, A의 성공 표시가 빠지는 결과는 고정하지 않는다. 기본 예산 256 MiB에서 codex `response.created`가 수 MiB인 스트림이 수십 개 겹쳐야 생겨 운영 영향은 작다(실패 쪽은 「증거를 놓침」이라 계정을 잘못 세우지는 않는다).
- 고치는 방향(나중에): 그대로 두려면 커밋 메시지의 「관찰만 멈춤」 결과를 주석에 한 줄로 적고 시험으로 고정한다. 또는 예산이 모자랄 때 관찰자를 passthrough식 굴림 스캔(`_scanRaw`처럼 장부를 안 쓰는 끝 이벤트 찾기)으로 떨어뜨려 성공 증거를 지킨다.

## 운영 상태 점검(①~④)

- ① 깔리는 순간 쌓여 있는 상태: 확인함 — 바뀐 것은 요청마다 생기는 메모리 장부·응답 처리뿐이고, 디스크에 남는 형식(quota 스냅샷·state 파일·설정)은 그대로다. update로 worker가 바뀌어도 읽을 옛 상태가 없다.
- ② 같은 길이 두 번째 돌 때: 확인함 — `stagedReservedBytes`·`limitReason`은 `streamResponse` 호출마다 새로 생기고, 재시도 5번 시험(`continuity retries return …`, upstream 요청 5회 → 200)이 덮는다.
- ③ 순서가 반대일 때: 확인함 — 클라이언트가 먼저 끊겨 `close`가 장부를 다 푼 뒤 `streamResponse` finally가 staged 몫을 놓는 순서는 `responseReleased` 검사로 막힌다(코드 확인, 전용 시험은 없음 — 기존 `releaseReservedResponseBytes` 보호에 기대는 것이라 지적으로 올리지 않음). 맨 바깥 finally는 `res.destroyed`면 건너뜀(Node 실측).
- ④ 외부 서비스 가정: 확인함 — 새 주입(예산 부족)은 기존 문서가 근거로 든 「Claude Code가 in-stream `overloaded_error`를 내용 전 구간에서 재시도」(2.1.220 번들 확인, CLAUDE.md Mid-stream 절)에 그대로 기댄다. 새로 가정한 외부 동작은 없다. 「업스트림이 message_stop 뒤 chunked 종료 전에 끊길 수 있음」은 지시문 재현 근거.

## 범위 밖 참고(등급에 넣지 않음)

- `test/server-supervisor.test.js:785` 「teamclaude run starts a missing proxy before launching Claude Code」가 이 기계(chw-wsl, Node 26.13)에서 실패한다. 상태 파일을 바른 값으로 돌려놓은 뒤에도 `stop`이 `Refusing to signal pid …: lifecycle identity could not be verified.`(종료 1)로 거절한다. **origin/main 사본에서도 똑같이 실패**(단독 실행 2회 + main 1회)하므로 이 diff와 관계없다(src/index.js lifecycle 쪽 — 다른 레인 몫). 이 시험은 실패하면 띄운 supervisor·worker를 남긴다 — 이번 감사 실행이 남긴 4쌍(pid 361362/361379, 363412/363453, 363641/363653, 363776/363788, 모두 임시 설정 `teamclaude-run-autostart-*`)을 정확한 pid로 끝냈고 남은 것이 없음을 확인했다. 착지 검증이 이 기계에서 `npm test` 전체를 돌리면 이 1건에 걸릴 수 있다.

## 정리
- 띄운 프로세스: 위 시험 잔여 4쌍을 종료함(확인: `ps -p …` 비어 있음). 그 밖에 띄운 상주 프로세스 없음.
- 임시 폴더(지우지 않음): `~/.hctmp.noindex/ooctuu/tmp.iWkP3KzXpi`(origin/main 사본), 퍼즈 스크립트 폴더, `/tmp/audit-atp8j7a-server.log`.
