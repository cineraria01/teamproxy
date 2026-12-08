# 감사 보고서 — tp-oauth-key-followup (`a56b19a95b351074e5bd514fcd1049afb583080e`)

- 감사 차수: `atpq30u-mgaaqn` (1차, 읽기 전용)
- 대상 작업 트리: `/Users/cineraria/src/teamproxy.wt/tp-oauth-key-followup`
- 비교 범위: `origin/main...a56b19a95b351074e5bd514fcd1049afb583080e` (4개 파일, +80 / -13)
- 판정 요약: **높음 0 · 중간 0 · 낮음 1**

## 지적 목록

### [낮음] `crates/teamproxy-core/src/config.rs:625` — 빈 정본 OAuth 키에 유효한 옛 키가 없을 때 `Some("")`/`Some(" ")`가 그대로 남음
- **무엇이 틀렸나**: `load_config`의 `adopt` 클로저(`config.rs:624-630`)는 정본 필드가 빈 문자열·공백일 때 `extra`의 옛 키가 비어 있지 않으면 덮어쓰지만, 옛 키가 없거나 옛 키도 빈 문자열이면 `*field`를 `None`으로 정규화하지 않고 `Some("")`·`Some("  ")` 그대로 남긴다.
- **근거**:
  - `config.rs:622` 주석은 `"Blank values count as unset, matching how the providers read these fields."`라고 명시한다.
  - Grok 호출처(`grok.rs:182-184`, `196-198`, `250-252`)와 `agy.rs:273-279`는 `trim().is_empty()`로 거르므로 영향이 없지만, `crates/teamproxy-core/src/providers/agy.rs:363-364`는 `filter(|s| !s.is_empty())`만 검사해 공백-only 문자열(`"  "`)이 설정된 값으로 통과하고, `crates/teamproxy-core/src/account_manager.rs:1772`는 `st.endpoints.agy_client_id.is_none()`만 검사해 초기에 `""`/`"  "`로 시작된 서버가 이후 디스크에 저장된 agy OAuth 클라이언트를 재동기화(`sync_accounts_from_disk`) 시 채택하지 못한다.
  - 다만 이는 `origin/main`에서도 동일하게 존재하던 기존 동작이며, 이번 커밋의 핵심 목적(정본 키 통일·빈 정본 시 옛 키 폴백)을 깨뜨리지 않아 낮음으로 분류한다.
- **고치는 방향**: 후속 정리 시 `adopt`에서 정본이 공백이면 폴백이 없을 때 `*field = None`으로 정규화하거나(빈 키 저장 보존이 불필요하다면), `agy.rs:363-364`와 `account_manager.rs:1772`의 미설정 판정을 `!s.trim().is_empty()` 기준으로 맞춘다.

## 확인한 내용

### 1. 자체 점검(`tp-oauth-key-followup.precheck.md`) 검증
- 파일 존재 및 `HEAD a56b19a (v2.0.7)` 일치 확인.
- (이웃) `git grep`으로 나열된 호출처·오류 문구·문서 줄 번호(`account_manager.rs:381`, `commands.rs:1053,1238`, `backend.rs:2108,2442`, `agy.rs:274,276,291,363,367`, `grok.rs:124,196-198,250-252`, `docs/specs/2026-10-15-grok-mode.md:71`)가 실제 코드와 일치함을 확인.
- (작업 중 발견해 함께 고침) `read_grok_auth_file`의 공백 `client_id` 미처리 버그 수정 및 실패 시험 선행 추가 사실 확인.

### 2. 원 지시문 범위·완료 조건 대조
- `grok_oauth_client_id` 정본 직렬화 키 `#[serde(rename = "grokOAuthClientId", ...)]` 지정 및 `serde alias` 미사용 확인(`config.rs:470`).
- `load_config`에서 선행 `agy` 폴백을 단일 `adopt` 클로저로 확장해 `agyOauthClientId`·`agyOauthClientSecret`·`grokOauthClientId` 세 필드를 한 벌로 처리함 확인(`config.rs:624-633`).
- `Cargo.toml` 및 `Cargo.lock` 내 6개 워크스페이스 크레이트 버전 `2.0.6` → `2.0.7` 일관 올림 확인.
- `CLAUDE.md` Hard constraints 확인: 레거시 스크립트 0건(`git ls-files` 확인), `cargo tree -p teamproxy-core`에서 `openssl|native-tls|aws-lc|ring` 0건, diff 내 OS 분기·하드코딩 시크릿·외부 네트워크 호출 없음.

### 3. 시험·정적 검사 실행 결과
- `cargo test -p teamproxy-core`: 유닛 21개 + 계약 9개 = 30개 전부 통과(실패 0).
- `cargo clippy -p teamproxy-core --all-targets -- -D warnings`: 경고 0, 종료 0.
- 수정 전(`origin/main`) 실패 재현: 임시 폴더(`mktemp -d`)에 `git show origin/main:...`으로 꺼낸 `config.rs`·`grok.rs`에 신규 시험 3개를 붙여 실행한 결과 3건 모두 실패 확인(`grok_oauth_client_id_loads_canonical_and_legacy_spellings` `None != Some("new")`, `agy_oauth_legacy_fallback_skips_blank_values` `Some("") != Some("rs-id")`, `read_grok_auth_file_treats_blank_client_id_as_default` `not   ` 오류).

### 4. 깔리는 순간의 운영 상태 점검
- ① 이미 쌓여 있는 상태: **확인함** — 기존 2.0.0~2.0.6 설정에 `grokOauthClientId`만 있거나, 정본 `grokOAuthClientId`와 옛 키가 함께 있거나, 정본이 공백이고 옛 키에 값이 있는 경우 모두 duplicate-field 오류 없이 기대대로 읽힘을 `grok_oauth_client_id_loads_canonical_and_legacy_spellings`·`agy_oauth_legacy_fallback_skips_blank_values`로 확인.
- ② 같은 길이 두 번째 돌 때: **확인함** — 옛 키만 있던 설정을 `load_config` → `save_config_atomic`하면 디스크에 정본 키와 `extra`의 옛 키가 함께 저장되지만, `serde alias`를 쓰지 않아 두 번째 `load_config`에서도 충돌 없이 정본 키가 우선 채택됨(`c.json`·`f.json` 및 `agy`의 `d.json` 시험으로 확인; 선행 `b3fc068`과 동일한 무손실 `extra` 보존 설계).
- ③ 순서가 반대일 때(실행 중 서버 재동기화·동시 갱신): **지적(낮음)** — `atomic_config_update` 잠금 및 `load_config` 경로 자체는 정본 키와 폴백을 일관 적용하나, 위 낮음 지적대로 초기 설정에 빈 문자열 `agyOAuthClientId: ""`만 있을 때 `load_config`가 `Some("")`를 유지해 `sync_accounts_from_disk`의 `is_none()` 조건을 통과하지 못하는 틈이 남아 있음(기존 동작).
- ④ 외부 서비스·도구 실제 동작 가정: **확인함** — `grok` CLI의 `~/.grok/auth.json` 실제 형식(`"https://auth.x.ai::<cid>": { "key", "refresh_token", "oidc_client_id", ... }`)이 `docs/specs/2026-10-15-grok-mode.md:80` 실측 기록 및 레인 자체 점검의 키 조회 결과와 일치하며, `parse_grok_auth_file`이 `::<cid>` 접미사와 `oidc_client_id`를 모두 매칭해 시험 대역과 실제 파일이 같은 경로를 탄다.

```hc-findings
낮음	crates/teamproxy-core/src/config.rs:625	빈 정본 OAuth 키에 폴백 없을 때 Some("")/Some(" ") 유지
```
