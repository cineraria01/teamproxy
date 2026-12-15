# 감사 tp-agx-google @hyeongsu-wsl — cb8d365cf3b4e67bed203c48ea6fcb44d496290d (1차)

감사자: Claude Opus 5.5 (지휘 감사 + 내부 읽기 전용 검토 3갈래: 등록·CLI / EGO·웹 프로토콜 / GUI·플랫폼·문서, 각 Opus 5.5 high)
범위: `git diff origin/main...cb8d365` = 6c3293a 위 29개 파일, +6085/−7.
판정 기준: 지휘 coord-notes 2026-12-15T06:28:32Z·06:47:32Z 「Google 화면의 Gemini 웹 MCP 연결·해제만 유효, 옛 agx 게이트웨이·오빗·HTTP/API·모드·세션·플러그인 범위 폐기·복원 요구 금지」. 원 지시문의 옛 범위(agx 게이트웨이 /agx/v1 등)는 판정에 쓰지 않았다.

## 결론
높음 0 · 중간 3 · 낮음 17. 핵심 결함은 「등록 해제(OFF) 뒤에도 이미 받은 작업이 웹에 요청을 보낼 수 있다」와 「두 번째 작업의 시간 한도에 앞 작업 대기 시간이 들어간다」이다(두 검토 갈래가 따로 찾았고 감사자가 코드로 확인). 그 밖에 GUI 카드가 실패·외부 변경 뒤 다시 읽을 길이 없다.

## 돌린 검증 (읽기 사본, 작업 트리 무변경)
| 명령 | 결과 |
|---|---|
| `cargo test -p teamproxy-core --lib gemini_mcp` | 46 통과 · 0 실패 (자체 점검의 16+30과 일치) |
| `cargo test -p teamproxy-cli --test gemini_mcp` | 21 통과 · 0 실패 |
| `cargo test -p teamproxy-gui` | 169 통과 · 0 실패 |
| `cargo test -p teamproxy-testkit` (timing_lint 포함) | 6+4 통과 |
| `cargo clippy -p teamproxy-{core,cli,gui,platform} --all-targets -- -D warnings` | 경고 0 |
| `cargo check --workspace --target x86_64-pc-windows-msvc` | 성공 |
| `git ls-files '*.js' … ':!.claude/herdr-verify.sh'` | 0 |
| `git diff --stat 6c3293a cb8d365 -- crates/teamproxy-server` / `Cargo.toml`·`Cargo.lock` | 둘 다 비어 있음(서버 변경 0, 새 의존성 0) |
| diff의 `cfg(target_os|unix|windows)` 중 platform 밖 | 0 |
| diff의 orbit/오빗/agx (THIRD_PARTY_NOTICES 제외) | protocol.rs·stream.rs 머리 주석의 MIT 출처 표기 2곳뿐(화면·문서 노출 없음, 출처 보존 목적이라 지적 안 함) |

새 시험이 origin/main에서 실패하는지: 새 모듈(`gemini_mcp`) 자체가 origin/main에 없어 옛 코드로 돌릴 대상이 없다(컴파일 불가 = 기능 부재). 기존 시험 기대값 변경은 없다.

자체 점검(`tp-agx-google.precheck.md`): 있음. MCP 전용 판 절의 시험 개수(core 46, cli 21, gui 169)는 실측과 일치. 「매 호출 등록 재확인」을 도구 호출 단위로만 시험했다는 점이 빠져 있다(아래 중간 1).

## 지적

### 중간 1 — 이미 받은 작업은 등록 해제 뒤에도 Gemini 웹에 요청을 보낸다
- 위치: `crates/teamproxy-cli/src/gemini_mcp/rpc.rs:255-261`(Models·Start에서만 `gate.check()`), `crates/teamproxy-cli/src/gemini_mcp/jobs.rs:298-300`, `crates/teamproxy-core/src/gemini_mcp/ego.rs:263-266`(`busy_wait: None` → `EGO_RUN.lock().await` 무제한 대기), `crates/teamproxy-core/src/gemini_mcp/web.rs:185`(`ask`가 페이지·모델·XSRF·턴으로 ego를 여러 번 실행).
- 무엇이 틀렸나: 등록 확인은 `gemini_task_start`를 받을 때 한 번뿐이다. 작업 A가 EGO를 잡고 있는 동안 작업 B는 잠금 앞에서 최대 10분 기다린다. 그 사이 사용자가 `uninstall`하거나 Antigravity에서 꺼도, 잠금이 풀리면 B는 사용자 prompt가 담긴 턴을 그대로 보낸다.
- 근거: 이 커밋의 문서가 스스로 더 강한 계약을 적었다 — `backend.rs` 「registration Gate checked before every web request」·「read fresh before every web request, so a removed or disabled entry stops even an MCP process that is already running」, CLAUDE.md 「Before every web call it re-checks」. 지휘 지시 「꺼지면 기존 프로세스도 다음 호출 시 새 웹 요청 차단」. 시험(cli tests/gemini_mcp.rs)은 모두 도구 호출 단위 확인이라 이 틈을 덮지 않는다(운영 장면 ③ 순서 반대: 시작 → 해제 → 실제 전송).
- 고치는 방향: 등록 확인 콜백을 `ask`/`list_models` 경로(EgoTransport)에 넘겨 `EGO_RUN`을 얻은 직후·각 `send` 직전에 다시 보고, 꺼졌으면 `GATE_CLOSED`로 끝낸다. 시험: 가짜 웹에 「잠금 대기」 단계를 두고 대기 중 unregister → 전송 0회.

### 중간 2 — 작업 시간 한도(600초)에 앞 작업을 기다린 시간이 들어가 정상 작업이 timed_out으로 끝난다
- 위치: `crates/teamproxy-cli/src/gemini_mcp/jobs.rs:37-38`(`max_running: 2`, `task_timeout: 600s`), `jobs.rs:298-300`(`timeout(600s, backend.ask(..))`), `ego.rs:35`(`TURN_TIMEOUT` 30분), `ego.rs:263-266`.
- 무엇이 틀렸나: 동시 실행 상한은 2지만 EGO는 프로세스 안에서 한 번에 하나라 실제로는 실행 1 + 대기 1이다. 대기 시간이 두 번째 작업의 600초에 들어간다. A가 9분 걸리면 B는 1분 안에 턴을 끝내야 하고, 「600초 안에 끝나지 않아 멈췄습니다」라는 엉뚱한 원인으로 실패한다(웹 쪽 사용량은 이미 썼을 수 있음). 또 턴 상한 30분은 MCP 경로에서 절대 쓰이지 않아 10분 넘는 Deep Think 턴은 늘 실패한다 — 두 한도가 서로 모순이다.
- 근거: 코드 인용(위). 시험 `a_task_past_its_time_limit_fails_as_timed_out`은 단일 작업만 본다.
- 고치는 방향: jobs 층에 실행 자리 1개(세마포어)와 `queued` 상태를 두고 자리를 얻은 뒤부터 시간 한도를 잰다(중간 1의 재확인도 그 시점에). 턴 상한과 작업 상한을 한 곳에서 정한다.

### 중간 3 — GUI 카드가 실패·외부 변경 뒤 다시 읽을 길이 없어 ON/OFF 표시가 틀린 채 남는다
- 위치: `crates/teamproxy-gui/src/state.rs:2139`(등록 상태 읽기는 SelectPool 때만), `state.rs:2197-2209`(SelectNav는 읽지 않음), `crates/teamproxy-gui/src/views/gemini_mcp.rs:108-110`(읽기 오류·CLI 없음이면 등록·해제 버튼 모두 꺼짐), 카드에 「다시 확인」 없음.
- 무엇이 틀렸나: (a) 깨진 JSON·심링크로 「읽지 못함 — 파일을 고친 뒤 다시 하세요」가 뜬 뒤 파일을 고쳐도 카드·버튼이 그대로다. (b) 「CLI를 찾지 못했습니다 · 설치 탭에서 먼저 설치하세요」 안내대로 설치 탭에서 설치하고 대시보드로 돌아와도 다시 읽지 않아 같은 막다른 화면이다. (c) Antigravity에서 끄거나 CLI로 install/uninstall하면 카드는 옛 상태(「등록됨」)를 계속 보인다. 사이드바에서 풀을 다시 눌러야 풀리는데 어디에도 안내가 없다. 지휘 지시 「MCP의 실제 등록 여부 한 곳이 ON/OFF의 정본」에 비해 화면이 정본을 따라가지 못한다.
- 근거: 코드 인용. GUI 시험은 SelectPool 경로와 버튼 상태 모델만 본다.
- 고치는 방향: 카드에 읽기 전용 「다시 확인」 버튼(기존 `begin_read` seq 그대로) 또는 대시보드 탭 복귀 시 Agy이면 `gemini_mcp_read_task` 한 번. 2초 주기 동기화에는 넣지 않는다. 시험: 설치 탭 → 대시보드 복귀 시 읽기 Task가 나가는지.

### 낮음
1. `ego.rs:43-44` — 「한 번에 하나」 잠금 `EGO_RUN`이 프로세스 안에서만 걸린다. GUI 「EGO 연결 확인」과 Antigravity 창마다의 `gemini-mcp serve`가 같은 EGO 공간·페이지를 동시에 쓸 수 있다(서로의 `page.goto`/`handOff`가 진행 중 턴을 끊을 수 있음 — 추정, EGO 동시 실행 동작 미확인). 방향: platform의 파일 잠금(죽은 PID 회수) 또는 다른 프로세스가 잡았을 때의 명시 Busy.
2. `web.rs:185-230`·`cli/src/gemini_mcp/backend.rs:29` — `WebReply.model`을 「the model that answered」라 하지만 실제로는 요청한 모델을 그대로 넣는다. 웹이 한도 때문에 다른 모델로 답해도(`modelAttributionName`은 stream.rs:324에서 읽고 버림) 잡지 못하고 잘못 보고한다. 방향: 마지막 프레임의 attribution을 실어 `answered_by`로 따로 보고하거나 불일치 시 명시.
3. `ego.rs:292-309` (추정) — 두 출력 통로 EOF까지 기다린다. `ego-browser`가 stdio를 물려받는 하위 프로세스를 남기면 결과를 받고도 시간 초과까지 간다. 맥 실측(12.1초 왕복)으로 지금 판에서는 문제없음이 보였으나 시험이 덮지 않는다. 방향: `child.wait()`와 함께 기다리고 종료 뒤 짧은 상한으로만 남은 출력 읽기.
4. `ego.rs:274`·`teamproxy-platform/src/windows.rs:682` (추정) — `kill_on_drop`/`start_kill`은 직접 자식만 죽인다. Windows `ego-browser.cmd`는 cmd.exe 밑의 node가 손자라 취소·시간 초과 뒤에도 남을 수 있다. 방향: platform에서 프로세스 그룹/Job Object 단위 종료.
5. `ego.rs:38-40` (추정) — 결과 상한 48MiB(통로별). 턴 본문이 누적 스냅숏 프레임 배열이라 긴 답변은 크기가 크게 불어 정상 턴이 `UnknownFormat`으로 버려질 수 있다. 방향: 실측 뒤 마지막 프레임만 돌려받기 등.
6. `ego.rs:353-357` — 결과 표식이 고정 문자열이고 stdout 우선·첫 줄 우선이다. 다른 출력이 같은 머리로 시작하면 진짜 결과를 가린다. 방향: 실행마다 nonce를 붙인 표식, 정확히 한 줄 확인.
7. `ego_script.rs:112` — `redirect: "error"`·same-origin 옵션을 EGO `page.fetch`가 실제로 지키는지 시험은 문자열 존재만 본다. 방향: 맥 실기에서 302 응답 시 fetchFailed 확인 기록.
8. `ego.rs:849-869` — 멈춘 실행 강제 종료 시험이 300ms 안에 pid가 안 써지면 검증 없이 통과한다(바로 뒤 시험이 일부 보완). 방향: pid 기록 확인 뒤 시간 제한.
9. `rpc.rs:428-431` — stdin EOF 때 `service.shutdown()`은 작업만 취소하고 진행 중인 `gemini_models` 호출은 끝날 때까지 기다린다(CLAUDE.md 「stdin EOF cancels all」과 어긋남). 방향: 취소 토큰과 `select!`.
10. `rpc.rs:415-416` — UTF-8이 아닌 줄 하나(`next_line()` Err)를 EOF로 처리해 모든 작업을 취소하고 서버가 끝난다. 방향: 바이트로 읽고 -32700으로 답한 뒤 계속.
11. `rpc.rs:302` — `"id": null` 요청을 받아 실행한다(MCP 사양은 요청 id null 금지). 방향: -32600.
12. `cli/src/gemini_mcp.rs:108` — Windows에서 `--json`의 `command`가 `\\?\C:\…`(canonicalize 원본)이고 파일에는 `C:\…`가 쓰인다. 표시만 어긋남.
13. `registration.rs:228-306` (추정) — 잠금은 TeamProxy끼리만 지킨다. Antigravity·편집기가 동시에 쓰면 읽은 뒤 끼어든 변경을 rename으로 덮을 수 있고(빈 파일을 `{}`로 읽음), `preserve_order` 없이 다시 쓰여 키 순서·들여쓰기가 바뀐다. 방향: rename 직전 원본 재확인, 필요 시 preserve_order.
14. `gui/src/backend.rs:2720-2734, 5090-5104` — 등록 경로에 격리 실행(App Translocation)·개발 빌드·임시 폴더 검사가 없다. `~/Downloads`에서 바로 연 앱이면 사라질 경로가 Antigravity 설정에 남는다. 기존 `inspect_self_update_target_for` 재사용 가능. 버튼으로만 일어나고 「다시 등록」으로 복구된다.
15. `gui/src/state.rs:1380` — 새 함수가 원래 `/// Fast path: only the selected pool (2–45ms).` 주석과 `fast_snapshot_task` 사이에 끼어 주석이 엉뚱한 함수에 붙었다.
16. `README.md:134`·`CLAUDE.md` — README는 「Google 화면」이라 하지만 GUI 사이드바 이름은 「Antigravity」다. CLAUDE.md(저장소 단일 정본)의 `teamproxy-gui`·`teamproxy-platform` 항목에 새 카드와 `find_ego_browser`/OS별 후보가 빠졌다.
17. 시험 누락 묶음 — `crates/xtask/src/package.rs:539,843,956` 3 OS 패키지에 THIRD_PARTY_NOTICES.txt가 들어가는지 시험 없음; 등록 파일 0600 권한, `.gemini` 폴더 자체가 심링크인 경우, register/unregister 동시 실행 시험 없음; `windows.rs:675` EGO 설치 후보는 주석대로 미확인(npm 전역 `%APPDATA%\npm` 없음).

## 운영 장면 (깔리는 순간)
- ① 이미 쌓인 상태: 사용자 `~/.gemini/config/mcp_config.json`에 다른 서버·동명 외부 항목·disabled·깨진 JSON·심링크가 있을 때 — 확인함(registration 시험 16개: 충돌·깨짐·심링크 무수정, 다른 칸 보존, 실행 결과 일치). 기본 미등록·읽기만으로 파일을 만들지 않음 — 확인함(`gemini_registration_read_never_creates_the_config`). 설치된 기존 Agy 서버·OAuth·BYOK — 확인함(teamproxy-server diff 0).
- ② 두 번째: 등록 두 번 무쓰기, 등록→disabled→해제→재등록, 다른 경로 재등록 뒤 옛 서버 차단 — 확인함(시험). 두 번째 *작업*이 첫 작업 뒤에 줄 서는 경우 — 지적(중간 2).
- ③ 순서 반대: 작업 시작 → 해제 → 실제 웹 전송 — 지적(중간 1). GUI에서 외부 CLI/Antigravity가 먼저 바꾼 경우 — 지적(중간 3).
- ④ 외부 가정: 맥 ego-browser 2.2.1이 stderr로만 내보냄, `page.fetch` 옵션, Antigravity CLI 1.5.31 `mcp_config.json` 형식 — 근거는 지휘 맥 실측(coord-notes 06:17·06:40·06:47: 실제 agy mcp list, 공식 SDK 1.32.2, 카본 턴 12.1초). 리다이렉트 거부·동시 실행·Windows 설치 경로는 실측 근거 없음(낮음 4·7, 낮음 1·17).

## 확인했고 문제없는 것
- 스크립트 주입: 사용자 입력은 base64 칸 하나로만 들어가고 `replacen(…,1)`, 적대 본문 시험 있음. 허용 경로(Rust 쪽): `%`·`..`·`//`·호스트·`#`·백슬래시 거부, 메서드·헤더 허용 목록, 거부 시 ego 미실행.
- 자동 승인 경로 없음(후속 요청 코드 자체가 없음), REQUIRES_CLIENT_ACTION → `needs_approval`, 일반 채팅 대체 없음, 없는 모델은 `ModelNotFound`.
- 외부 데이터 파서에 unwrap/무검사 인덱싱 없음, UTF-8 경계 안전, 오류는 코드만 노출·Debug 마스킹.
- JSON-RPC: 알림 무응답, 오류 코드(-32700/-32600/-32601/-32602), 배치, 판 협상, stdout은 프로토콜만.
- 등록 판별은 파일 이름 전체(대소문자 무시) — `/opt/teamproxy.py`·`teamagy.sh`·`.cmd` 외부 처리, 외부 command 원문 비노출, 자격증명·다른 경로 미저장, 원자 쓰기 0600.
- GUI: 등록·EGO 확인은 버튼·spawn_blocking/Task로만, 2초 동기화는 파일·EGO 안 건드림, seq로 늦은 결과 버림, 등록 대상은 CLI `teamproxy`(GUI·`.cmd` 거절), 3 OS 패키지에 CLI 동봉, 주소·키·모델·질문 폼 없음.
- THIRD_PARTY_NOTICES.txt 본문·저작권 줄이 upstream LICENSE와 일치, 3 OS 패키지 포함(시험만 없음).
- 제약: 순수 Rust, 새 의존성 0, OS cfg는 platform에만, 시험 고정 sleep 없음(timing_lint 통과), 외부망 없음.

## 기계가 읽는 지적 목록

```hc-findings
중간	crates/teamproxy-cli/src/gemini_mcp/rpc.rs:255	이미 받은 작업은 등록 해제 뒤에도 웹 요청을 보냄(재확인이 도구 호출 때 한 번뿐)
중간	crates/teamproxy-cli/src/gemini_mcp/jobs.rs:298	작업 600초 한도에 EGO 잠금 대기가 들어가 두 번째 작업이 엉뚱하게 timed_out, 턴 상한 30분과 모순
중간	crates/teamproxy-gui/src/state.rs:2197	GUI 카드가 실패·외부 변경 뒤 다시 읽을 길이 없어 버튼 막힘·옛 ON/OFF 표시
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:43	EGO 한 번에 하나 잠금이 프로세스 안에서만 걸림(GUI·여러 serve 동시)
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:185	답한 모델 대신 요청 모델을 answered로 보고, 웹 쪽 모델 바뀜 미검출
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:292	결과를 두 통로 EOF까지 기다림(하위 프로세스가 통로를 쥐면 시간 초과, 추정)
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:274	취소·시간 초과 종료가 직접 자식만(Windows .cmd 손자 잔존, 추정)
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:38	48MiB 결과 상한이 긴 정상 답변을 버릴 수 있음(추정)
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:353	결과 표식 고정·첫 줄 우선이라 위조·가림에 약함
낮음	crates/teamproxy-core/src/gemini_mcp/ego_script.rs:112	redirect error·same-origin 옵션 실효성 미검증(문자열 시험뿐)
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:849	멈춘 실행 종료 시험이 pid 미기록 시 검증 없이 통과
낮음	crates/teamproxy-cli/src/gemini_mcp/rpc.rs:428	stdin EOF 때 진행 중 gemini_models 호출은 취소되지 않음
낮음	crates/teamproxy-cli/src/gemini_mcp/rpc.rs:415	UTF-8 아닌 줄 하나에 서버 전체가 종료됨
낮음	crates/teamproxy-cli/src/gemini_mcp/rpc.rs:302	id null 요청을 받아 실행함(MCP 사양 위반)
낮음	crates/teamproxy-cli/src/gemini_mcp.rs:108	Windows --json command 표시가 파일에 쓴 값과 다름
낮음	crates/teamproxy-core/src/gemini_mcp/registration.rs:228	외부 동시 쓰기 유실 가능·다시 쓸 때 키 순서 변경(추정)
낮음	crates/teamproxy-gui/src/backend.rs:5090	격리 실행·개발 빌드 경로를 검사 없이 Antigravity에 등록
낮음	crates/teamproxy-gui/src/state.rs:1380	fast_snapshot_task 주석이 새 함수에 잘못 붙음
낮음	README.md:134	README 화면 이름(Google)이 GUI(Antigravity)와 다르고 CLAUDE.md에 GUI 카드·platform 항목 누락
낮음	crates/xtask/src/package.rs:539	고지 파일 패키징·등록 파일 0600·.gemini 심링크·동시 등록 시험 누락, Windows EGO 후보 미확인
```
