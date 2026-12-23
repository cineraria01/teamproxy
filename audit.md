# 감사 tp-chatgpt-tools-read-1223 — f2e1ad34dbda6f75151e88230eeaaa99016e5afa (1차)

- 감사 모델 · effort: Opus 5.6(`claude-opus-5-6`). effort는 세션 안에서 확인하지 못했다.
- 판정: **높음 0 · 중간 1 · 낮음 6**
- 읽기 규칙(허용 폴더 · 경로 · 비밀 이름 · 추적 · 링크 · 계정 · 스위치)을 뚫는 길은 찾지 못했다. 막는 것은 터널 응답 꼴 하나다.

## 지적

### 1. [중간] core `chatgpt_tools/tunnel_poller.rs:361` — JSON-RPC 알림의 응답 꼴이 OpenAI 규격과 다르고, 시험이 없다
- **무엇이**: id가 없는 알림(`notifications/initialized` 등)에 `resp_type: "jsonrpc_response"`, `resp_code: 202`를 `resp_json` 없이 올린다.
- **재현**: 가짜 터널로 `notifications/initialized`를 보내 받은 본문
  `{"channel":"main","request_id":"r1","resp_code":202,"resp_type":"jsonrpc_response"}`
- **근거** (공개 저장소 `openai/tunnel-client` master, 2026-12-23 확인)
  - `docs/protocol.md` 562~566행: `jsonrpc_response`는 「result or error with `resp_json`」, `notify_ack`은 「Terminal acknowledgment for a JSON-RPC notification that has no result」.
  - 공식 클라이언트 `pkg/controlplane/internal/tunnel_service_client.go:647`은 알림에 `notify_ack`을 보낸다.
  - OpenAI의 가짜 서버 `mock_tunnel_service.go:1254`는 「notifications/initialized must use notify_ack」로 실패시킨다.
- **영향**: `initialize`로 시작하는 연결(이 서버가 지원한다고 알리는 옛 판 넷)은 바로 뒤에 이 알림을 보낸다. 서버가 이 꼴을 거절하거나 끝난 것으로 치지 않으면 연결이 막히거나 늦어진다. **실제 서버가 어떻게 받는지는 확인하지 못했다.**
- **앞 실측이 덮지 않는 까닭**: 옛 폴러도 같은 꼴이라 이번에 생긴 회귀는 아니다. 다만 실측 8턴 기록(`dot-tunnel-step0.md`)에 알림이 오갔다는 내용이 없다. 자체 점검의 「가짜 터널의 칸 이름은 옛 폴러와 같다」도 이 값의 근거가 되지 않는다.
- **고치는 방향**: `None` 갈래에서 `resp_type`을 `notify_ack`으로 바꾼다. 가짜 터널 시험에 id 없는 명령을 하나 넣어 `resp_type`과 `resp_json` 없음을 확인한다.

### 2. [낮음] core `chatgpt_tools/git.rs:102` — 병합 충돌 중인 저장소에서 검색 결과가 세 번씩 나온다
- `ls-files --stage`는 충돌한 파일을 단계 1 · 2 · 3으로 세 줄 준다. 같은 경로를 걸러내지 않아 파일을 세 번 뒤진다.
- 재현: 충돌한 `a.txt`에서 `NEEDLE` 두 줄이 6건으로 나오고 `files_searched`가 3이다. `max_results`도 세 배로 빨리 찬다.
- 방향: 경로가 같은 항목은 하나로 합친다(하나라도 일반 파일이 아니면 막는 쪽).

### 3. [낮음] core `chatgpt_tools/redact.rs:22` — 소스에 PEM 머리글 글자만 있어도 파일 끝까지 가려지고, 가렸다는 표시가 없다
- 재현: `const A: &str = "-----BEGIN PRIVATE KEY-----";` 다음 줄 `fn after() {}`가 빈 줄이 된다. 답은 `truncated: false`, `cut_lines: []`다.
- 막는 쪽이라 새는 것은 없다. ChatGPT는 뒤가 빈 파일로 읽는다. 이 저장소에서 걸리는 파일은 `redact.rs`의 시험 부분뿐이다.
- 방향: 머리글 다음이 base64 줄일 때만 끝까지 가리거나, 가린 곳이 있다고 답에 적는다.

### 4. [낮음] core `chatgpt_tools/access.rs:12` — 흔한 비밀 파일 이름이 목록에 빠졌다
- 재현: 추적된 `secrets.json` · `secrets.yaml` · `.secrets` · `.dev.vars`(Cloudflare 로컬 비밀)가 모두 읽힌다. `password: …` 같은 값은 토큰 모양이 아니라 가려지지도 않는다.
- 지시문이 이름을 든 꼴은 모두 들어 있어 위반은 아니다. git에 올린 파일일 때만 해당한다.
- 방향: `secrets.*` · `.secrets*` · `.dev.vars*`를 더한다.

### 5. [낮음] core `chatgpt_tools/mcp.rs:222` — 도는 중에 `reset-owner`를 해도 그 호출의 답은 나간다
- 일이 끝난 뒤 스위치와 폴더는 다시 보지만 계정은 다시 보지 않는다(코드로 확인, 돌려 보지는 않음). 이미 허용됐던 계정의 호출 하나에만 해당한다.
- 방향: 마지막 확인에서 계정도 함께 본다.

### 6. [낮음] core `chatgpt_tools/audit.rs:74 · 89` — 기록 파일에 UTF-8이 아닌 바이트가 섞이면 1 MiB부터 모든 호출이 거절된다
- 재현: 깨진 바이트가 든 1 MiB 기록에서 `projects`가 `log_failed`로 거절된다. 줄이기가 `read_to_string`에서 늘 실패해 스스로 낫지 않는다. `log` 명령도 같은 까닭으로 실패한다.
- 한글 경로를 적다가 디스크가 차거나 전원이 나가면 생길 수 있다.
- 방향: 바이트로 읽어 줄 단위로 자르고, 못 읽는 줄은 건너뛴다.

### 7. [낮음] server `chatgpt_tools.rs:95` — 「못 뜬 터널을 다시 띄운다」(585581f)에 시험이 없다
- 고친 커밋에 시험이 없고, 감독 루프의 이 갈래를 지나는 시험도 없다.
- 방향: 못 뜨는 주소로 시작한 뒤 주소는 그대로 두고 다시 시도하는지 보는 시험을 더한다.

## 돌려 본 것 (격리 사본, 전체 검증은 규칙대로 돌리지 않음)
| 시험 | 결과 |
|---|---|
| server `chatgpt_tools_integration` | 3 통과 |
| core `chatgpt_tools` | 18 통과 |
| cli `chatgpt_tools` · 도움말 · 수명 주기 호출 | 8 통과 |
| platform `open_regular_beneath` · ego 찾기 | 2 통과 |
| 옛 코드(origin/main)에서 `enabled:true` + `/codex/responses` | 503 `dot_bridge_not_ready`로 **실패** — 고치기 전 실패가 사실 |

clippy와 Windows · 맥 대상 검사는 다시 돌리지 않았다.

## 자체 점검 대조
- Dot 참조 0건, 소유자 해시 호환(옛 기록도 SHA-256 64자 전체), 상태 폴더 규칙(옛 `resolve_dot_dir`과 같음), 웜업 예외 네 자리 제거: 모두 사실이다.
- 빠진 것: 「바깥 가정」에 응답 꼴(`resp_type` 값)이 없다(지적 1).
- 더한 코드에 TODO · `#[ignore]` · `#[allow]`는 없다. 범위 밖 수정은 platform의 링크 안 따라가는 열기와 쓰지 않는 찾기 제거뿐이고 보고서에 적혀 있다.

## 깔리는 순간의 운영 상태
1. **이미 쌓인 상태 — 확인함**: 옛 `config.json`의 `enabled`는 뜻이 없고 새 `toolsEnabled`는 기본 꺼짐이다. 터널 ID · 키 · 계정 고정은 이어 쓴다. 옛 상태 파일은 `clear-old-data`가 모두 다루고 스스로 지우지 않는다. 근거: 옛 코드의 파일 이름 대조와 시험 `a_leftover_…` · `old_data_is_named_…`.
2. **두 번째 돌 때 — 확인함**: 켬 → 끔 → 켬에서 새 폴러가 뜨고, 폴러마다 상태가 따로라 옛 것이 덮지 않는다. 같은 폴더 두 번 더하기는 거절한다.
3. **순서가 반대일 때 — 확인함**: 새 CLI를 옛 서버에 쓰면 상태 주소가 없어 「이 판의 서버가 돌고 있지 않다」고 안내한다(코드로 확인). 터널 명령은 업그레이드의 유휴 판정에 들지 않아, 서버가 바뀌는 순간의 호출 하나는 답 없이 끝날 수 있다. 읽기 전용이라 다시 부르면 된다.
4. **외부 서비스 가정 — 지적 1**: 폴링 · 409 처리 · shard 토큰 · 시간 제한은 공개 프로토콜 문서와 맞는다. 알림 응답 꼴만 다르다. ChatGPT가 `openai/subject`를 늘 보내는지는 레인과 마찬가지로 확인하지 못했다.

## 못 본 것
- 실제 ChatGPT · 터널, 맥과 Windows에서의 실행(`~/Documents` 권한, Windows 링크 거절)

```hc-findings
중간	crates/teamproxy-core/src/chatgpt_tools/tunnel_poller.rs:361	JSON-RPC 알림에 notify_ack 대신 jsonrpc_response를 올려 OpenAI 터널 규격과 다르고 시험이 없음
낮음	crates/teamproxy-core/src/chatgpt_tools/git.rs:102	병합 충돌 중인 저장소에서 같은 파일을 세 번 검색해 결과가 겹침
낮음	crates/teamproxy-core/src/chatgpt_tools/redact.rs:22	PEM 머리글 글자만 있어도 파일 끝까지 가려지고 가렸다는 표시가 없음
낮음	crates/teamproxy-core/src/chatgpt_tools/access.rs:12	secrets.* · .secrets · .dev.vars 같은 흔한 비밀 파일 이름이 목록에 없음
낮음	crates/teamproxy-core/src/chatgpt_tools/mcp.rs:222	도는 중 reset-owner를 해도 마지막 확인이 계정을 다시 보지 않아 답이 나감
낮음	crates/teamproxy-core/src/chatgpt_tools/audit.rs:74	기록에 UTF-8이 아닌 바이트가 섞이면 1 MiB부터 모든 호출이 계속 거절됨
낮음	crates/teamproxy-server/src/chatgpt_tools.rs:95	못 뜬 터널을 다시 띄우는 고침에 시험이 없음
```
