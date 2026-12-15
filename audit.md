# 감사 audit-atq3qs7-06enb5 — tp-gemini-thread @ 3f3af90dd9af16d97cbf57b33933dd43efc3c032 (1차, 읽기 전용)

- 감사자: Claude Opus 5.5 (pro-m5max, 읽기 전용 사본 `$HC_LANE_READ_COPY`, HEAD 3f3af90)
- 범위: `git diff origin/main...3f3af90` 18개 파일 +4279/−187 (web.rs·relay.rs·ego.rs·ego_script.rs·images.rs·protocol.rs·stream.rs, CLI gemini_mcp·rpc·jobs·backend·commands, 시험, GUI 시험 리터럴, README·CLAUDE.md)
- 판정: **높음 0 · 중간 1 · 낮음 4**

## 돌린 것
- `cargo test -p teamproxy-core gemini_mcp` → **122 passed, 0 failed**
- `cargo test -p teamproxy-cli --test gemini_mcp` → **42 passed, 0 failed**
- 자체 점검에 적힌 시험 이름 22개를 `git grep`으로 확인 → 모두 하나씩 실재.
- 재현 시험 1개(사본에만 임시로 넣고 `git checkout`으로 되돌림, 지금 사본 `git status` 깨끗) — 아래 지적 1.
- 전체 검증(herdr-verify)은 지시대로 돌리지 않음. 띄운 배경 프로세스 없음(`pgrep` 0건).
- 새 시험이 origin/main에서 실패하는지: 새 시험들은 새 API(`TurnRequest`·`save_session_thread_with`·`relay new` 등)를 부르므로 옛 코드에서는 컴파일조차 되지 않는다 — 실제 실행 확인은 생략(읽기로 판단).

## 지적

### 1. 중간 — `crates/teamproxy-core/src/gemini_mcp/relay.rs:411` 턴마다 저장하는 대화 짝이 「항상 중계」 기본값을 그 대화 파일에 굳혀 버린다
- **무엇이 틀렸나**: `save_session_thread_with`는 대화 파일이 없으면 전역 기본값(`gemini-relay-default.json`)의 `enabled`·`account`·`model`·`effort`를 복사해 **새 대화 파일을 만든다**. 훅(`handle_pre_invocation_with_default`, relay.rs:2300)은 대화 파일이 있으면 기본값을 보지 않는다. 그래서 「항상 중계」로 중계된 대화는 첫 턴이 끝나는 순간 대화 파일이 생기고, 그 뒤 사용자가 GUI 카드·트레이 「Gemini 웹 중계」·`relay default off`로 항상 중계를 꺼도 **그 대화는 계속 중계된다**(기본값의 계정·모델을 바꿔도 따라가지 않는다). 지금까지는 사용자가 명시적으로 고른 명령(`relay on/off/effort`)만 대화 파일을 만들었는데, 이 변경으로 자동 턴이 만든다. 같은 레인의 `clear_session_thread_with`는 「기본값이 계속 먹게」 파일을 만들지 않는데, 저장 쪽은 반대로 만든다.
- **근거(재현)**: 사본에 임시 시험을 넣어 실행 — 기본값 ON → `save_session_thread_with(.., "conv-x", Some(thread))` → 기본값 OFF로 바꾼 뒤 훅 호출:
  ```
  before-save default-on: {"injectSteps":[{"systemMessage":{"systemMessage":"[TeamProxy Gemini 중계 켜짐 | conversation_key=conv-x | ... | source=default] ...
  after default-off: {"injectSteps":[{"systemMessage":{"systemMessage":"[TeamProxy Gemini 중계 켜짐 | conversation_key=conv-x | account=auto | model=auto | effort=auto] ...
  assertion `left == right` failed: relay still injected after always-relay turned off
  ```
  레인 시험 `save_session_thread_preserves_fields_inherits_default_and_refuses_broken_or_symlinks`(relay.rs:4490 근처)는 이 상속을 오히려 기대값으로 굳혀 두었다. 기본값 OFF일 때도 `enabled:false` 파일이 생겨, 나중에 항상 중계를 켜도 그 대화는 꺼진 채로 남는다.
- **고치는 방향**: 대화 짝은 중계 설정과 따로 둔다 — 예: 짝 전용 파일(`<key>.thread.json`)에 두거나, 대화 파일이 없을 때 만드는 파일은 `enabled`·설정 없이 `thread`만 담고 훅이 「설정 없는 파일」은 기본값으로 넘어가게 한다. 「기본값 ON → 짝 저장 → 기본값 OFF → 훅 `{}`」와 반대 방향(OFF→저장→ON → 중계됨) 시험을 더한다.

### 2. 낮음 — `crates/teamproxy-core/src/gemini_mcp/web.rs:1019` 답을 받은 뒤 짝 저장이 실패하면 답을 버리고 오류로 끝난다
- `send_turn_with_continuation`은 Gemini가 답을 끝까지 준 뒤 `save_session_thread_with`가 실패하면(잠금 대기 초과·그 사이 파일 깨짐·디스크 가득 등) `NeedsUser` 오류를 돌려주고 받은 `text`를 버린다. 보낸 뒤 재시도 0 규칙 때문에 사용자는 같은 질문을 다시 보내야 하고 사용량이 두 번 든다.
- 고치는 방향: 답은 그대로 돌려주고 `thread_reason`에 「다음 턴 이어 쓰기 저장 실패(까닭)」를 싣는다.

### 3. 낮음 — `crates/teamproxy-core/src/gemini_mcp/web.rs:472` 일반 내부 오류(code 13)를 「대화 없음」으로 보고 짝을 지우고 다시 보낸다
- `is_thread_not_found_codes`는 이어 쓰기 턴에서 `code 13` + 빈 `conversationId`면 대화 없음으로 보고, 짝을 지우고 같은 질문을 새 대화로 한 번 더 보낸다. code 13은 Gemini의 「Internal error encountered」라 살아 있는 대화의 일시 오류일 수도 있다. 레인 실측 근거는 「지운 대화·가짜 ID → 13」뿐이고, 살아 있는 대화의 일시 13이 어떤 꼴인지는 확인하지 않았다(④ 바깥 가정). 틀리면 이어 오던 대화 문맥을 잃고(짝 삭제) 보낸 뒤 재전송이 1회 생긴다. 안내 문구가 뜨므로 조용한 손실은 아니다.
- 고치는 방향: 5·10·404만 확정 「없음」으로 두고 13은 짝을 지우지 않고 오류로 돌려주거나, 13일 때는 짝을 지우지 말고 새 대화 결과만 안내한다.

### 4. 낮음 — `crates/teamproxy-core/src/gemini_mcp/relay.rs:2186` 이미 설치된 중계 플러그인은 업그레이드만으로는 새 안내문을 받지 못한다 (운영 ①)
- 바이너리를 올려도 설치된 `teamproxy-gemini-relay` 플러그인 파일(서브에이전트 `gemini-web` 문서·`/gemini-web-new` 스킬)은 `accounts scan`(CLI)·「EGO에서 계정 찾기」(GUI)·재설치 때만 다시 만들어진다(`refresh_if_installed` 호출 자리는 이 둘뿐). 그 사이 옛 서브에이전트 문서는 `gemini_task_start`에 `conversation_key`·`images`를 넘기라는 줄이 없어 사용자가 고쳐 달라던 「매번 새 대화」가 그대로 남고, 새 훅 문맥은 아직 없는 `/gemini-web-new`를 안내한다. 사용자의 이 맥 실제 설정에도 중계가 설치돼 있다.
- 고치는 방향: 착지 보고·릴리스 안내에 「업그레이드 뒤 `teamagy gemini-mcp accounts scan` 또는 「EGO에서 계정 찾기」 1회」를 적거나, `relay status`가 플러그인 판(`plugin.json` version)과 바이너리 판이 다르면 갱신을 권한다.

### 5. 낮음 — `crates/teamproxy-core/src/gemini_mcp/web.rs:935` `relay new`와 진행 중인 턴의 순서가 반대면 지운 짝이 되살아난다 (운영 ③)
- 턴이 진행 중일 때 `relay new`가 짝을 지우고, 그 뒤 턴이 끝나 `save_session_thread_with`가 앞 대화 짝을 다시 쓴다 → 다음 턴이 「새로 시작」이 아니라 앞 대화를 잇는다. 세대 번호나 「턴 시작 때 본 짝과 같을 때만 저장」 조건이 없다. 보통은 서브에이전트가 턴을 끝까지 기다려서 드물다.
- 고치는 방향: 턴 시작 때 읽은 짝(또는 `updatedAtMs`)과 저장 직전 파일의 짝이 같을 때만 덮는다(잠금 안에서 비교).

## 확인함 (지적 없음)
- **지시문 범위**: 대화 키 매핑·`thread: continued|new`·`thread_reason`, 계정 고정·보내기 전 장애 넘김(다음 계정 새 대화 + 까닭), 대화 없음 → 새 대화 1회, 키 없으면 매번 새 대화(하위 호환), `/gemini-web-new`·`relay new`(파일 없으면 만들지 않음), 모델·강도 바꿔도 짝 유지(`set_session_on/off_with`·`update_session_effort_with`가 `thread` 보존), 하위 대화 규칙 그대로, 이미지(확장자 5종·10개·20MiB·심볼릭 링크/폴더/장치 거절, 업로드 실패는 보내기 전 실패로 넘김) — 모두 코드와 시험이 있다.
- **보안·하드 제약**: EGO 스크립트 허용 주소는 `UPLOAD_URL` 1개만 추가, 스크립트와 `check_upload_request` 양쪽에서 주소·메서드·머리글 목록을 막는다. 쿠키·`response.headers`·`evaluate` 접근 없음. `UploadRequest` Debug는 본문·push-id·pctx를 찍지 않는다. 상태 파일에는 프로필 id·이메일 SHA-256·`c_/r_/rc_` 값만 들어가고 대화 내용·원문 이메일은 없다(`RelayThreadState`). 멀티파트 경계(`tp-upload-<uuid>`)에 `-`가 있어 base64 본문과 겹칠 수 없다. OS 분기·외부 네트워크 시험·고정 sleep 추가 없음.
- **스크립트 입력 크기**: 큰 이미지 본문은 명령 줄이 아니라 stdin으로 넘어간다(ego.rs:597·612) — 인자 길이 한도 문제 없음.
- **대화 키**: `normalize_conversation_key`는 이미 정규화된 `k_…`/영숫자 키를 그대로(소문자) 돌려주므로 훅 문맥의 `conversation_key`와 MCP·`relay new`가 같은 파일을 본다.
- **② 두 번째 실행**: 같은 키로 두 턴 → 두 번째가 `identifiers`를 싣고 `continued`(`conversation_key_continues_thread_across_turns_and_persists_safe_state`). `relay new` 두 번·파일 없는 키는 파일을 만들지 않음(`cli_relay_new_clears_only_thread_and_stays_noop_without_file`).
- **① 옛 상태 파일**: `thread` 없는 옛 JSON 무손실 읽기·0600(`relay_thread_state_validation_and_legacy_json_compat_without_leaking_secrets`).
- **④ 바깥 가정**: 이어 쓰기 값 위치·업로드 주소·응답 `blobId`·agy 첨부 경로는 레인이 이 맥 실제 EGO·agy로 실측해 자체 점검에 적었다(가짜 EGO 칸과 일치한다고 기록). code 13 해석만 근거가 좁다(지적 3).
- **자체 점검**: 있음. 적힌 시험 이름·건수(core 122·cli 42)는 사실과 맞다. 모델 칸이 「Gemini 4 Neon (XHigh)」로 적혀 지시문 기본값(Opus 5.5 high)과 다르지만 보고는 했으므로 지적하지 않는다. 대화 짝 저장이 기본값을 굳히는 영향(지적 1)은 이웃 점검 표에 빠져 있다.

```hc-findings
중간	crates/teamproxy-core/src/gemini_mcp/relay.rs:411	턴마다 저장하는 대화 짝이 「항상 중계」 기본값을 대화 파일에 굳혀, 기본값을 꺼도 그 대화는 계속 중계됨
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1019	답을 받은 뒤 짝 저장이 실패하면 답을 버리고 오류로 끝남
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:472	일반 내부 오류 code 13을 대화 없음으로 보고 짝을 지우고 재전송
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:2186	설치된 중계 플러그인은 업그레이드만으로 새 안내문(conversation_key·/gemini-web-new)을 받지 못함
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:935	relay new와 진행 중 턴의 순서가 반대면 지운 짝이 되살아남
```
