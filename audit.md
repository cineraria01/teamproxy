# 감사 atpw1jk-6azivm — teamproxy-account-rename @ 8d8f905701677159fc988df4c0136b650d7799af

- 감사자 모델: claude-opus-5-5 (읽기 전용 감사 레인)
- 범위: `git diff origin/main...8d8f905` (15파일, +1859/−138) — core(config·account_manager·app_json), server(proxy·remote·warmup), CLI(commands·doctor), GUI(backend·state·main·dashboard), 시험 3종, README
- 판정: **높음 0 · 중간 2 · 낮음 4**

## 돌려 본 것 (결과)
- HEAD 사본에서 바뀐 범위 시험만 골라 실행(`cargo test -p teamproxy-core -p teamproxy-gui -p teamproxy-cli -p teamproxy-server -- rename identity quota_snapshot load_config_assigns validate_account_name live_views build_accounts_from_live keyboard`):
  core 13 통과, GUI 10 통과, CLI `cli_rename_*` 2 통과, server `uuidless_apikey_account_rename_preserves_id_and_manual_selection_across_sync` 통과. 실패 0.
- 옛 코드에서 새 시험이 실제로 실패하는지: `git archive origin/main`으로 꺼낸 임시 사본에 `sync_from_disk_renaming_uuidless_account_preserves_live_id_quota_usage_manual_and_settings`를 그대로 붙여 실행 →
  `assertion failed: renaming an existing account must not add a new account` (added=1)로 **실패 확인**. 자체 점검의 「구현 전 실패」 주장은 사실이다.
- 아래 중간 2건은 HEAD 임시 사본(`git archive HEAD`)에 재현 시험을 붙여 실제로 실패시킴(출력 첨부). 작업 트리·브랜치는 건드리지 않았고 띄운 프로세스는 남기지 않았다(`pgrep` 0건).
- 저장소 제약: diff에 `#[cfg(target_os|unix|windows)]` 추가 없음, JS/TS/Py/Sh 파일 추가 없음, 새 크레이트 없음(id는 기존 `rand`+`hex`).

## 자체 점검(precheck) 대조
- 이웃 점검 목록(`same_account_identity`·`find_account_index_by_identity`·`persist_refreshed_tokens`·`load_config`·`account_views` 두 정의·이름 규칙 공유)은 `git grep`으로 맞춰 본 결과 사실이다.
- 빠진 것: `plan_oauth_import`(OAuth 재로그인 시 계정 항목을 통째 교체하는 자리)가 이름 규칙의 「이웃」인데 점검에 없다 → 중간 #2. `load_config`의 잠금 실패 분기(잠금 없이 저장)에 대한 장면이 없다 → 중간 #1.

## 지적

### [중간 #1] `load_config`가 잠금을 못 잡으면 잠금 없이 옛 사본을 저장해 다른 쓰기(토큰 갱신 등)를 덮는다
- 파일: `crates/teamproxy-core/src/config.rs:808-818` (`load_config`의 `else { let _ = save_config_atomic(path, &cfg); }`)
- 무엇이 틀렸나: id가 없는 설정을 처음 읽을 때 5초 안에 설정 잠금을 못 잡으면, **잠금 전에 읽어 둔 옛 사본**(cfg)에 무작위 id를 붙여 잠금 없이 원자 저장한다. 그 사이 잠금을 쥔 쪽(서버의 `persist_refreshed_tokens`, `atomic_config_update` 등)이 쓴 새 값(회전된 refresh token 포함)이 통째로 사라진다 — 갱신 토큰을 잃으면 그 계정은 다음 갱신에서 로그아웃(auth-revoked)된다. 기존 코드에는 잠금 없는 설정 쓰기가 없었다(`atomic_config_update`는 시간 초과면 오류로 끝남).
- 근거(재현, HEAD 사본): 잠금을 쥔 채 디스크에 `apiKey: sk-NEW`를 쓰고 5.5초 뒤 잠금을 놓는 사이 다른 스레드가 `load_config`를 부름 →
  ```
  AUDIT disk apiKey="sk-OLD" id="acc_265c2934604e3d77"
  assertion failed: left: String("sk-OLD") right: "sk-NEW"  (locked writer's update was clobbered)
  ```
- 운영 상태 ①: 깔리는 순간(모든 설정에 id가 없을 때) statusline·GUI 2초 폴링·서버가 한꺼번에 `load_config`를 부르는 바로 그 시점에만 열리는 창이지만, 손실 대상이 갱신 토큰이라 피해가 크다. 시험이 이 분기를 덮지 않는다.
- 고치는 방향: 잠금을 못 잡으면 **저장하지 말고** 메모리 사본만 돌려준다(다음 잠금 성공 때 저장됨). 위 재현을 시험으로 남긴다.

### [중간 #2] 이름을 바꾼 OAuth 계정을 다시 로그인(`login`/`import`, GUI 계정 추가)하면 이름이 이메일로 되돌아간다
- 파일: `crates/teamproxy-core/src/config.rs:1350-1354` (`plan_oauth_import`의 `name = preferred_name.or(email).or(existing name)`), 교체 자리 `crates/teamproxy-cli/src/commands.rs:2032`, `crates/teamproxy-gui/src/backend.rs:4423`
- 무엇이 틀렸나: 같은 uuid의 기존 계정이 잡혀도(index=Some) 새 이름은 `--name`이 없으면 **이메일이 기존 이름보다 앞선다**. id는 이어받지만(이번 변경) 사용자가 붙인 이름(`main [cine]` 등)은 조용히 이메일로 덮인다. 「고정 ID + 이름 자유 수정」의 핵심(바꾼 이름이 유지됨)이 흔한 재로그인 한 번으로 깨진다. GUI 카드의 「다시 로그인」(reauth)은 `preferred_name = target`이라 안전하지만, CLI `teamclaude login`·`import`와 GUI 계정 추가 모달로 같은 계정을 다시 넣는 경로는 되돌린다.
- 근거(재현, HEAD 사본): 기존 `{id: acc_1, name: "main [cine]", uuid: uuid-1, email: alice@example.com}`에 같은 uuid로 `plan_oauth_import` →
  ```
  AUDIT relogin index=Some(0) id=acc_1 name=alice@example.com
  assertion failed: left: "alice@example.com" right: "main [cine]"
  ```
- 고치는 방향: 기존 항목이 잡혔으면 `preferred_name → 기존 이름 → 이메일` 순으로 이름을 정한다(자리표시 이름 `account-1`의 이메일 승격이 필요하면 그 경우만 따로). 위 재현을 시험으로 남긴다.

### [낮음 #3] `same_account_identity`와 `find_*_by_identity`의 우선순위가 어긋남 (id 불일치가 uuid 일치를 이김)
- 파일: `crates/teamproxy-core/src/config.rs:1121-1140` vs `:1142-1172`, `account_manager.rs:3704-3735`, `sync_accounts_from_disk` 1단계(`account_manager.rs:3126-3141`)
- 무엇: `find_*`는 「id → uuid → 이름」으로 uuid가 같으면 id가 달라도 잡지만, `same_account_identity`는 양쪽 id가 있고 다르면 uuid가 같아도 `false`. 그래서 디스크 항목의 id가 바뀌고 uuid는 같으면(손 편집·id 지움 후 재부여) sync 1단계가 실행 중 계정을 지우고 2단계가 새로 더해 사용량·수동 고정이 풀린다.
- 고치는 방향: 한 규칙으로 맞춘다(예: `same_account_identity`도 uuid 일치를 id 불일치보다 앞에 두거나, 두 `find_*`가 `same_account_identity` 하나만 쓰게).

### [낮음 #4] 저장이 계속 실패하면 읽을 때마다 다른 무작위 id가 생겨 sync가 모든 계정을 지웠다 다시 더한다
- 파일: `crates/teamproxy-core/src/config.rs:812·817` (`let _ = save_config_atomic(...)` — 오류를 버림)
- 무엇: 설정 폴더가 쓰기 불가 등으로 id 저장이 실패하면 매 `load_config`가 새 id를 만든다. 서버 메모리 id와 다음 sync 때 읽은 id가 달라 「삭제 + 새 계정」이 되고(변경 전엔 이름으로 유지됐음) 사용량·고정이 풀린다. 드문 환경이라 낮음.
- 고치는 방향: 저장 실패를 로그로 남기고, 저장 실패 시엔 id 비교를 건너뛰고 uuid/이름으로 떨어지게 하거나(메모리에서 만든 id 표시), id를 이름·uuid에서 결정적으로 유도하는 방안 검토.

### [낮음 #5] 업그레이드 과도기: 옛 서버가 아직 돌 때 새 CLI/GUI로 이름을 바꾸면 그 계정의 사용량·고정이 풀린다 (운영 상태 ①)
- 파일: `crates/teamproxy-cli/src/commands.rs:2875-2985` (`cmd_rename` → `notify_running_server_sync`), `crates/teamproxy-gui/src/backend.rs:3008-3040`
- 무엇: 자동 업데이트로 바이너리만 바뀌고 서버가 넘겨받기 전(`pendingUpgrade`)이면 옛 서버의 sync는 이름으로만 맞춰 「삭제 + 추가」를 한다. 일시적이지만 시험·안내가 없다.
- 고치는 방향: 상태 JSON에 `id`가 없으면(옛 서버) rename 뒤 「서버 재시작 뒤 반영」으로 안내하거나 sync를 미루기.

### [낮음 #6] Esc가 포커스된 입력칸에서도 전역으로 처리돼 계정 추가 모달이 입력 중 닫힐 수 있다
- 파일: `crates/teamproxy-gui/src/main.rs:58-62` (`Escape`는 `event::Status`와 무관하게 `EscapePressed`)
- 무엇: 인라인 이름 편집 취소를 위해 Captured 상태의 Esc도 보내게 바꿨는데, 같은 메시지가 계정 추가 모달(수동 코드 붙여넣기 칸 등)에서도 모달을 닫는다(이전 `keyboard::listen()`은 위젯이 잡은 키를 넘기지 않았다). 의도된 변경일 수 있으나 시험·설명이 없다.
- 고치는 방향: Captured Esc는 `rename_edit`이 있을 때만 취소로 쓰고, 모달 닫기는 Ignored일 때만.

## 운영 상태 넷
- ① 이미 쌓인 상태: id 없는 옛 설정 → 첫 로드에서 id 부여·저장, 두 번째 로드 동일 id (`load_config_assigns_unique_persistent_ids_and_fixes_duplicates_or_blanks`) — 확인함. 옛 판 `.quota.json`(id 없음) → 이름/uuid로 복원 (`import_quota_snapshot_uses_the_shared_identity_rule`) — 확인함. 첫 로드 동시 경합의 잠금 실패 분기 — **지적(중간 #1)**. 옛 서버 + 새 CLI — 지적(낮음 #5).
- ② 두 번째 실행: 재로드 시 id 유지, 같은 이름으로 다시 rename은 GUI에서 저장 없이 닫힘(`inline_rename_validates_...`) — 확인함.
- ③ 순서 반대: 디스크 rename 뒤 sync 전에 서버가 토큰·메타를 저장해도 `config_id`로 찾으므로 바뀐 이름 항목에 정확히 쓰인다(`TokenPersister`·`MetaPersister`가 `Some(config_id)` 전달, 코드로 확인). sync 전 스냅샷 저장도 id로 복원 — 확인함(코드·`quota_snapshot_restores_...`).
- ④ 외부 서비스 가정: 이번 변경은 외부 API 동작을 새로 가정하지 않는다. GUI 실제 조작은 레인이 agent-desktop으로 실물 바이너리에서 확인(precheck 3절) — 근거로 받아들임.

```hc-findings
중간	crates/teamproxy-core/src/config.rs:817	load_config가 잠금 실패 시 잠금 없이 옛 사본을 저장해 토큰 갱신 등 동시 쓰기를 덮음
중간	crates/teamproxy-core/src/config.rs:1350	이름 바꾼 OAuth 계정을 다시 login/import하면 plan_oauth_import가 이름을 이메일로 되돌림
낮음	crates/teamproxy-core/src/config.rs:1121	same_account_identity(id 불일치 우선)와 find_*_by_identity(uuid 우선) 규칙 불일치로 sync가 계정을 지웠다 더할 수 있음
낮음	crates/teamproxy-core/src/config.rs:812	id 저장 실패를 버려 매 로드마다 새 id가 생기고 sync가 전 계정을 삭제·재추가함
낮음	crates/teamproxy-cli/src/commands.rs:2875	업그레이드 과도기 옛 서버에 rename sync 시 이름 매칭으로 사용량·고정이 풀림
낮음	crates/teamproxy-gui/src/main.rs:58	Captured 상태의 Esc도 전역 처리돼 계정 추가 모달이 입력 중 닫힐 수 있음
```
