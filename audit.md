# 감사 보고서 — tp-agy-client-key-fix (`b3fc06823fb1f530c184818534db127b2927e287`)

- 차수 ID: `atpq1nu-39bv25` (1차 감사, 읽기 전용)
- 대상 작업 트리: `/Users/cineraria/src/teamproxy.wt/tp-agy-client-key-fix`
- 감사 범위: `git diff origin/main...b3fc06823fb1f530c184818534db127b2927e287` (`Cargo.toml`, `Cargo.lock`, `crates/teamproxy-core/src/config.rs`, `crates/teamproxy-server/src/warmup.rs`, `crates/teamproxy-server/tests/proxy_integration.rs`)
- 판정 요약: **높음 0 · 중간 0 · 낮음 2** (착지 가능)

## 1. 자체 점검(`tp-agy-client-key-fix.precheck.md`) 대조 결과

- 파일 존재 및 `HEAD b3fc068` 일치 확인.
- 호출자 전수 점검(`git grep` 대조):
  - `TeamProxyConfig.agy_oauth_client_id` / `agy_oauth_client_secret`: `account_manager.rs:378,1771`, `agy.rs:271,276`, `commands.rs:1030,1031`, `backend.rs:2084,2085` 모두 구조체 필드로 접근하며 문자열 오류 문구(`agy.rs:291,367`)는 이미 `agyOAuthClientId`/`agyOAuthClientSecret`으로 일치함.
  - `load_config`: CLI·GUI·서버·`config.rs`의 모든 실제 설정 로드 경로가 `load_config`를 거침 확인(`parse_json_text::<TeamProxyConfig>` 직접 호출은 테스트 전용).
  - `WarmupController::refresh_quota_all`: `proxy.rs:918,1175` 호출부 시그니처 불변. `fresh_credential`은 Codex·Agy·Anthropic에서 공통 사용되며 `proxy.rs:1610` 요청 경로와 Codex 401 강제 갱신 분기(`warmup.rs:228`)는 이미 갱신 후 재조회함.
- 버전 올림: 원 지시문은 `v2.0.5`를 적었으나 `origin/main`(`aa186ae`)이 이미 `v2.0.5` 태그를 사용 중이므로 `Cargo.toml`·`Cargo.lock`을 `v2.0.6`으로 올린 것은 기존 관례에 부합함.
- CLAUDE.md Hard constraints: 순수 Rust(`git ls-files '*.js' '*.mjs' '*.ts' '*.py' '*.sh' '*.cmd'` = 0), 외부 네트워크 호출 없음, 작업 트리 수정·커밋 없음 확인.

## 2. 검증 및 실패 재현 실측

- 변경 크레이트 시험 및 클리피(사본에서 실행):
  - `cargo test -p teamproxy-core`: 18 passed (lib) + 9 passed (`core_contracts`), 0 failed
  - `cargo test -p teamproxy-server`: 8 passed (`proxy_integration`), 0 failed
  - `cargo clippy -p teamproxy-core -p teamproxy-server --all-targets -- -D warnings`: exit 0
- `origin/main` 코드(임시 `mktemp -d` 아카이브 사본)에서 신규 시험 2건의 실패 재현 확인:
  - `config::tests::agy_oauth_client_keys_load_node_and_rust_spellings`: `left: None, right: Some("node-id")`로 실패 확인.
  - `proxy_integration::agy_reload_measures_quota_with_token_refreshed_in_same_pass`: `{"measured":0,"targets":1,"total":1,"unmeasured":[{"name":"agy-1","reason":"retrieveUserQuotaSummary failed (HTTP 401)"}]}`로 실패 확인.

## 3. 운영 상태 점검 (①~④)

- ① **깔리는 순간 이미 쌓여 있는 상태** — 확인함(근거): `mini-m6-2`의 실제 `~/.config/teamagy.json` 키 목록을 읽기 조회한 결과 `['agyOAuthClientId', 'agyOAuthClientSecret', 'agyOauthClientId', 'agyOauthClientSecret']`로 두 철자가 실제로 공존함. `serde(alias)`를 쓰지 않고 `load_config`에서 `extra`를 폴백으로 읽어 Node 판 전용(`agyOAuth…`), Rust 2.0.0~2.0.4 전용(`agyOauth…`), 두 철자 공존 3가지 상태 모두 오류 없이 정본 키 우선으로 로드됨(`agy_oauth_client_keys_load_node_and_rust_spellings` (a)(b)(c)). 기존 만료·`refresh-failed` 계정도 `list_all_accounts()`에 포함되어 첫 `reload`에서 갱신·치유 직후 새 토큰으로 즉시 할당량 측정됨(`agy_reload_measures_quota_with_token_refreshed_in_same_pass`).
- ② **같은 길이 두 번째 돌 때** — 확인함(근거): `agyOauth…`만 있던 설정을 저장(`save_config_atomic`)하면 정본 키 `agyOAuthClientId`/`agyOAuthClientSecret`로 기록되고(기존 키는 `extra`에 무손실 보존), 두 번째 로드에서도 정본 키 값이 유지·우선됨(시험 (d)). 이후 재로그인으로 정본 키가 갱신돼도 정본 키가 이김. `reload` 재호출 시 이미 fresh한 토큰은 `ensure_token_fresh`가 `Ok(None)`을 반환하고 `fresh_credential`이 현재 live 토큰을 그대로 사용함.
- ③ **순서가 반대일 때(서버 시작·`accounts/sync`·토큰 스윕·`reload` 경합)** — 확인함(근거): 서버가 키 없이 먼저 뜬 뒤 `teamagy login` 후 `/teamclaude/accounts/sync`가 오면 `load_config` → `sync_accounts_from_disk`(`account_manager.rs:1771`)가 `endpoints`를 채움. `sweep_tick`·프록시 요청·`reload`가 동시에 돌아도 `ensure_token_fresh`가 계정별 `refresh_locks`로 직렬화하고, `fresh_credential`이 갱신 후 최신 `list_all_accounts()`를 재조회하며 계정이 동시 제거돼도 스냅샷 폴백으로 패닉하지 않음.
- ④ **외부 서비스 동작 가정** — 확인함(근거): 통합 시험 대역이 흉내 내는 토큰 응답(`access_token`, `expires_in`)과 할당량 경로(`/v1internal:retrieveUserQuotaSummary`, `Bearer <token>`, `groups`)는 `crates/teamproxy-core/src/providers/agy.rs:409-424,722-751`의 실제 요청·파서 계약과 일치함. 로컬 `~/.config/teamagy.json`의 두 철자 공존 사실도 읽기 조회로 확인함(외부 네트워크 호출은 저장소 제약상 금지).

## 4. 지적 사항

### [낮음] `crates/teamproxy-core/src/config.rs:470` — `grok_oauth_client_id`에도 동일한 `OAuth`/`Oauth` 직렬화 키 불일치 존재
- **무엇이 틀렸나**: `TeamProxyConfig`는 `#[serde(rename_all = "camelCase")]`이므로 `grok_oauth_client_id`가 `grokOauthClientId`(소문자 `a`)로 직렬화/역직렬화됨. 그러나 `crates/teamproxy-core/src/providers/grok.rs:124` 오류 문구와 `docs/specs/2026-10-15-grok-mode.md:71`은 `grokOAuthClientId`(대문자 `A`)를 안내함.
- **근거**: `git grep -n -i 'grok.*oauth'` 확인 결과 `config.rs:470`에는 `#[serde(rename = "grokOAuthClientId")]`가 없음. Grok은 기본 상수 `GROK_CLIENT_ID`가 있어 평소 동작엔 영향이 없으나, 사용자가 안내대로 `grokOAuthClientId`를 설정에 넣으면 `extra`로 빠져 무시됨(이번 `teamagy` 수정 범위 밖의 기존 형제 결함).
- **고치는 방향**: 후속 수정에서 `grok_oauth_client_id`도 `#[serde(rename = "grokOAuthClientId")]`로 고정하고 `load_config`에서 `grokOauthClientId`를 폴백으로 읽도록 통일.

### [낮음] `crates/teamproxy-core/src/config.rs:621-624` — `load_config` 폴백이 빈 문자열 `agyOAuthClientId`를 미설정으로 취급하지 않음
- **무엇이 틀렸나**: `cfg.agy_oauth_client_id = cfg.agy_oauth_client_id.or(id)`는 정본 필드가 `Some("")`(빈 문자열/공백)일 때 `Some`으로 간주해 `extra["agyOauthClientId"]`로 폴백하지 않으며, 반대로 `extra["agyOauthClientId"]`가 `""`일 때도 `Some("")`로 채움.
- **근거**: `crates/teamproxy-core/src/providers/agy.rs:274,363`은 `.filter(|s| !s.is_empty())`로 빈 문자열을 미설정으로 취급함. 실제 Node/Rust 저장 경로는 빈 문자열을 쓰지 않으므로 수동 편집 파일에만 해당하는 경계 조건.
- **고치는 방향**: `let non_empty = |s: &String| !s.trim().is_empty();` 등으로 빈/공백 문자열을 `None`으로 정규화한 뒤 `.or(...)` 폴백 적용.

```hc-findings
낮음	crates/teamproxy-core/src/config.rs:470	grok_oauth_client_id도 동일한 OAuth/Oauth 직렬화 키 불일치 존재
낮음	crates/teamproxy-core/src/config.rs:621	load_config 폴백이 빈 문자열 agyOAuthClientId를 미설정으로 취급하지 않음
```
