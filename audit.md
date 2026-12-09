# 감사 atpshrj-hm2907 — teamproxy-grok-token-persist @ b24e6b742e04c4ae73a20b188e832aa1d75128e1

- 감사 범위: `git diff origin/main...b24e6b7` (기준 2eade46 = origin/main, 커밋 1개, 5파일 +1456/−36)
- 원 지시문 `teamproxy-grok-token-persist-run.md`, 자체 점검 `teamproxy-grok-token-persist.precheck.md`를 끝까지 읽음
- 판정: **높음 0 · 중간 0 · 낮음 3** — 착지 막을 결함 없음

## 돌려 본 것 (작업 트리는 건드리지 않음, 읽기 사본 `$HC_LANE_READ_COPY`에서)
| 확인 | 결과 |
|---|---|
| `cargo test -p teamproxy-core -p teamproxy-server` (b24e6b7) | core 47 + core_contracts 14 + server 1 + proxy_integration 23 **모두 통과**, 실패 0 |
| `cargo clippy -p teamproxy-core -p teamproxy-server --all-targets -- -D warnings` | 경고 0 |
| `git ls-files '*.js' … ':!.claude/herdr-verify.sh' \| wc -l` | 0 |
| `cargo tree \| grep -iE "openssl\|native-tls\|aws-lc\|ring"` | 빈 출력 |
| diff 안 `#[cfg(target_os\|unix\|windows)]` 추가 | 0건 |
| 토큰 원문 로그 | 없음 (새 로그는 계정 이름만, 저장 실패 오류는 `redact_log_line` 통과) |
| **고치기 전 실패 확인**: `git archive origin/main`을 임시 폴더에 풀고 새 `proxy_integration.rs`(새 API를 쓰는 백오프 시험 1개만 뺌)를 얹어 **따로 된 target 폴더**로 실행 | 새 통합 시험 5개 **모두 FAILED** (회전 토큰 영속화·재시작, 늦은 갱신 CAS, 묵은 디스크 덮기, 버전 헤더, Grok reload) — 자체 점검 주장과 일치 |

참고: 처음엔 사본의 target 폴더를 같이 써서 5개가 모두 통과했는데, cargo의 dep-info가 절대 경로로 새 코드 소스를 가리켜 새 코드 rlib을 재사용한 것이었다. target을 따로 두고 다시 돌린 결과가 위 표다.

## 지시문 대조
- 1. 영속화: `stored_credential_matches`·`apply_oauth_tokens`·`persist_refreshed_tokens`(config.rs), `TokenRefreshEvent`·`on_token_refresh`·`adopt_disk_tokens`·`still_holds_tokens`·`refresh_lapsed_tokens`·`update_grok_user_meta`(account_manager.rs), `TokenPersister`(proxy.rs: `persist_lock` 직렬화, `spawn_blocking` 안 설정 잠금, 파일 없으면 만들지 않음, 메모리 사본 반영, 충돌 때 채택, 60초 재시도 + 종료 신호 때 마지막 1회, `still_holds_tokens`로 중단), `shutdown()`의 저장 대기(최대 35초) — 모두 있음. 옛 JS `createTokenRefreshPersister`/`applyOAuthTokens`/`refreshLapsedTokens`(b9f7cb6~1)와 한 줄씩 맞춰 봄: 규칙이 같음(빈 refresh 토큰 보존은 Rust 쪽이 더 안전).
- 2. Grok 버전: `grok-shell/` UA일 때 `x-grok-client-version` 우선, 없을 때만 UA 버전 — 있음, 시험 있음.
- 3. warmup: `sweep_tick` → `refresh_lapsed_tokens`, 시동 정착 작업에서 1회 스윕, Grok reload는 활성·비오류만 + `fresh_credential` 뒤 조회 + `update_grok_user_meta` — 있음.
- 4. 회귀 시험 6종: 모두 있음(통합 6 + core 단위 시험들).
- 변경 파일 5개가 지시문 범위 그대로. `sync_accounts_from_disk`의 디스크 자격 채택을 `LiveAccount::adopt_stored_credential`로 뺀 것은 같은 규칙 공유(빈 access_token 무시·`refresh_retry_at` 해제가 더해짐)로 범위 안.

## 운영 장면
- ① 깔리는 순간 쌓인 상태 — **지적(낮음 3)**: 운영 디스크에는 이미 폐기된 Grok refresh 토큰이 남아 있고, 배포하려면 옛 서버를 재시작해야 하는데 옛 판은 메모리에서만 갱신했으므로 재시작 순간 그동안 회전된 Codex/Grok 토큰이 사라진다. 새 코드가 고칠 수 없는 일이라 배포 뒤 상태 확인·재로그인이 필요하다. Agy(구글, 회전 안 함)는 첫 스윕이 갱신해 디스크에 적으니 저절로 회복된다(`refresh_lapsed_tokens` + 훅, 시험 `grok_rotated_refresh_token_is_persisted_and_survives_restart`의 동작과 같은 길).
- ② 두 번째 실행 — 확인함: 재시작 뒤 디스크의 rt-2로 rt-3 갱신, invalid_grant 0회(`grok_rotated_refresh_token_is_persisted_and_survives_restart`), 백오프 안의 두 번째 스윕은 토큰 호출 0회(`lapsed_token_sweep_honors_failed_refresh_backoff`, `refresh_lapsed_tokens_respects_backoff_and_single_flight`).
- ③ 순서 반대 — 확인함: 늦은 갱신이 외부의 더 새 토큰 뒤에 오면 덮지 않고 채택(`late_refresh_keeps_newer_disk_credential_and_adopts_it`). 같은 서버 안 연속 갱신 두 건의 저장 작업 순서가 뒤바뀌어도 `disk_is_staler` 덮기 + 충돌 쪽 채택이 "변화 없음"으로 끝나 최신 토큰이 남는 것을 코드로 따라가 확인. 제어 API의 계정 조작(`atomic_config_update` + `sync_accounts_from_disk`)이 저장 사이에 끼어도 디스크를 새로 읽고 묵은 디스크 자격은 `disk_is_staler`로 거부되어 라이브 토큰을 잃지 않음.
- ④ 외부 서비스 가정 — 확인함(근거: 옛 JS `src/grok.js`·`src/server.js:1255-1275`·`src/index.js:2073-2075`와 대조, 실제 xAI 호출은 토큰 없이 불가). xAI의 1회용 refresh 토큰 회전·`invalid_grant`, `/v1/user` 응답 칸(`userId`·`teamId`·`subscriptionTier`)은 옛 JS 계약과 같다.

## 지적

### 낮음 1 — `crates/teamproxy-core/src/config.rs:861` 저장된 accessToken이 아예 없는 계정은 갱신 결과가 저장되지 않음
- 무엇: `stored_credential_matches`가 `account.access_token.as_deref() == Some(previous_access_token)`로 비교한다. 디스크 계정에 `accessToken` 칸이 없고 `refreshToken`만 있으면 라이브 자격은 `build_live_account`에서 `""`가 되어 이벤트의 `previous_access_token == ""`인데, 디스크는 `None`이라 일치하지 않는다. 만료도 디스크 쪽이 `None`이라 `disk_is_staler`가 거짓 → `conflict = true`. 그런데 디스크 `access_token`이 비어 `adopt_disk_tokens`도 부르지 않으므로 **아무것도 쓰지 않고 조용히 끝난다**. 회전형(xAI·Codex)이면 이 레인이 고치려던 것과 같은 증상(재시작 뒤 `invalid_grant`)이 이 꼴의 계정에 남는다.
- 근거: 코드 추적(`stored_credential_matches` / `persist_refreshed_tokens` 의 `writable` / `save_once`의 `conflict && disk.access_token non-empty`). 옛 JS는 `(account.accessToken ?? null) === (previousTokens.accessToken ?? null)`로 비교해서, 값이 없으면 null==null로 일치해 저장했다. 손으로 쓴 refresh 전용 설정에서만 생기고, 로그인·가져오기 경로는 항상 accessToken을 쓰므로 드물다.
- 고치는 방향: 비교 전에 양쪽의 빈 문자열을 `None`으로 맞춘다(`account.access_token.as_deref().filter(|s| !s.is_empty()) == Some(prev).filter(|s| !s.is_empty())`, refresh 토큰도 같게). core 단위 시험 하나(accessToken 없는 디스크 계정 + `previous_access_token == ""` → 저장됨)를 더한다.

### 낮음 2 — `crates/teamproxy-server/src/warmup.rs:766-775` 시동 토큰 스윕이 웜업 설정에 묶여 있고 시험이 없음
- 무엇: 시동 직후 `refresh_lapsed_tokens()`는 `if auto_poll_quotas && warmup_ms > 0` 안에서만 돈다. `warmupIntervalMs: 0`인 풀은 시동 스윕이 없고, 첫 `sweep_tick`(기본 5분) 전까지 꺼진 동안 만료된 토큰이 갱신·저장되지 않는다. 옛 JS는 `tokenRefreshIntervalMs > 0`이면 웜업과 상관없이 `setImmediate(refreshLapsedTokens)`였다(`src/index.js:2073-2075`). 통합 시험은 모두 `start_proxy_server(…, false)`라 이 시동 스윕 길을 한 번도 지나지 않는다.
- 근거: 지시문이 바로 그 자리에 넣으라고 적어서 지시문을 어긴 것은 아니다. 요청 경로가 필요할 때 갱신하니 실제 영향은 "최대 5분 늦게 저장"에 그친다.
- 고치는 방향: 시동 스윕을 `sweep_tick` 쪽(웜업 조건 밖)으로 옮겨 JS처럼 토큰 주기 설정만 따르게 하고, `write_state_files=true`로 띄운 서버에서 만료 토큰이 몇 초 안에 디스크에 저장되는지 보는 시험을 하나 더한다. 나중에 고쳐도 된다.

### 낮음 3 — `-` 배포 때 옛 서버 재시작으로 메모리에만 있던 회전 토큰이 사라짐(운영 안내)
- 무엇: 옛 판은 갱신 토큰을 디스크에 쓰지 않았다. 그래서 새 판을 깔려고 옛 서버를 멈추는 순간, 옛 서버가 띄워진 뒤 회전된 teamcodex·teamgrok 계정의 refresh 토큰이 사라진다. 새 판의 시동 스윕/첫 요청은 디스크에 남은 폐기 토큰으로 `invalid_grant` → `refresh-failed`가 된다. teamgrok은 이미 그 상태다(지시문 배경).
- 근거: 지시문 배경의 실측(12/08 18:20 뒤 디스크 정지)과, 새 코드에는 옛 프로세스 메모리를 꺼낼 길이 없다는 점.
- 고치는 방향: 코드 결함이 아니라 배포 절차다. 착지·배포 뒤 기계마다 `teamcodex status`·`teamgrok status`(필요하면 `teamagy`·`teamclaude`도)로 `refresh-failed`를 보고, 그런 계정만 다시 로그인한다. 다시 로그인한 뒤에는 이 레인의 영속화가 막아 준다.

## 확인했지만 문제 없던 것 (짧게)
- 훅은 state 뮤텍스를 푼 뒤 부르고, 갱신 도중 자격이 바뀌었거나 계정이 지워졌으면 부르지 않음(`return Ok(None)`이 이벤트 만들기 전).
- 이벤트의 `account_uuid`는 갱신 전 값이라 Codex/Grok의 `account_id` 재키잉 뒤에도 디스크 계정을 찾음. `update_grok_user_meta`는 uuid가 비었을 때만 채우고, 디스크 쪽이 비어 있으면 `same_account_identity`가 이름으로 되돌아가므로 저장·`sync_accounts_from_disk` 대응이 깨지지 않음.
- `PendingSave` Drop으로 런타임이 spawn을 거부해도 pending 수가 새지 않음. `shutdown`은 pending>0일 때만 기다려 다른 시험 시간 변화 없음(통합 23개 4.03초).
- `TokenPersister`는 `Weak<ServerShared>`를 쥐어 AccountManager↔ServerShared 순환 참조가 없음.
- 범위 밖 수정 없음(`adopt_stored_credential` 추출은 지시문 1의 `adopt_disk_tokens`가 요구한 공유 규칙).
- 남긴 프로세스 없음(모든 cargo 실행은 `timeout`으로 감싸 끝까지 기다림, 끝난 뒤 `pgrep`으로 확인).

```hc-findings
낮음	crates/teamproxy-core/src/config.rs:861	accessToken 칸이 없는 디스크 계정은 갱신 토큰이 조용히 저장되지 않음(None vs "" 비교)
낮음	crates/teamproxy-server/src/warmup.rs:766	시동 토큰 스윕이 웜업 설정에 묶이고(JS와 다름) 시험이 없음
낮음	-	배포 때 옛 서버 재시작으로 메모리에만 있던 Codex/Grok 회전 토큰 유실 — 배포 뒤 status 확인·재로그인 필요
```
