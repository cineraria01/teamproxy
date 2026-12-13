# 감사 보고서 — tp-usage-1213 (차수 `atpzd3s-ojvmw0`, 1차)

- **대상 커밋**: `8d6bc45969fed1cb8bab372c30c2f1181556db52` (`origin/main..HEAD`, 6커밋, 8파일 +2553/-446)
- **작업 트리**: `/Users/hyeongsukim/src/teamproxy.wt/tp-usage-1213` (읽기 전용 확인, 무수정)
- **판정 요약**: **높음 0 · 중간 2 · 낮음 2**

---

## 1. 자체 점검 및 검증 확인

- **자체 점검 파일**: `~/.local/share/hc-fill/reports/tp-usage-1213.precheck.md` 존재·내용 확인.
  - `build_teamproxy_status` 호출자(`proxy.rs:2425`, `lifecycle.rs:2098`, `remote.rs` 시험 4곳, `tests/audit_cfg.rs:200`), `NavTab`/`PoolOverview`/`AccountCardVm` 호출자, `all_pool_usage` 합산 경로(`detail_cache` 미사용), `Message::*` 핸들러 무누락을 `git grep`·diff로 대조해 일치함을 확인.
  - 하드 제약 확인: 레거시 스크립트 0건, `Cargo.toml`/`Cargo.lock` 변경 없음(새 의존성 없음), `#[cfg(target_os|unix|windows)]` 추가 없음, `theme.rs`의 `on_accent`/`Color::WHITE`는 `theme.rs` 내부 전용으로 타 뷰 대비 회귀 없음.
  - 캡처 16장(`~/.local/state/tp-usage-1213-shots/`) 중 다크/라이트·기본(1180×780)/최소(920×620)·대시보드/통계/하단 표 6장을 직접 열어 잘림·겹침·대비·합계 일치를 확인.
- **변경 범위 시험·검사 재실행** (버리는 사본에서 수행):
  - `cargo test -p teamproxy-gui --bin teamproxy-gui`: **140 passed, 0 failed**
  - `cargo test -p teamproxy-server --lib remote::tests`: **14 passed, 0 failed**
  - `cargo test -p teamproxy-testkit` (`timing_lint` 포함): **10 passed, 0 failed**
  - `cargo clippy -p teamproxy-gui -p teamproxy-server --all-targets -- -D warnings`: **경고 0, 통과**
- **수정 전(`origin/main`) 실패 검증** (임시 폴더 `mktemp -d`에 `git archive origin/main` 추출 후 새 시험 이식):
  - `remote::tests::teamproxy_status_accounts_carry_only_the_four_usage_counters`: `origin/main`에서 실패(`left: Null`, `right: Object { ... }`).
  - `theme::tests::{body_text_reads_at_aa_on_every_surface, status_colours_read_at_aa_on_cards_and_their_own_badge_tint, filled_button_labels_read_at_aa}`: `origin/main`에서 3건 모두 실패(`Dark primary button label: 3.68`, `Dark accent on card_bg: 3.98`, `Dark text_dim on app_bg: 3.75`).

---

## 2. 깔리는 순간의 운영 상태 점검 (4항목)

- **① 깔리는 순간 이미 쌓여 있는 상태(구 로컬 서버 2.0.21~2.0.26·기존 `.quota.json`·원격 오프라인·빈 풀)**: **지적(아래 중간 #1·#2)** — 로컬 구 서버 `/teamclaude/status` id/이름 보완, 오프라인 `.quota.json` id 매칭 및 재사용 이름 배제, 원격 오프라인 시 로컬 스냅샷 비노출(`RemoteOffline`)은 확인함(`backend.rs` 단위 시험 8건). 다만 서버가 `usage: null`·`{}`·무효 카운터만 내려주는 경우(`Live` + `accounts_reported == 0`) 뷰가 초록색 `"실시간"`으로 모순 표시하고(중간 #1), Build/Cursor 등 토큰 미보고 풀의 비교 행 요약 줄이 `입력 0 · 출력 0`을 노출함(중간 #2).
- **② 같은 길이 두 번째 돌 때(2초 주기 반복 갱신·풀 전환·선택/비선택 교대)**: **확인함(근거)** — `all_pool_usage`는 `overviews`만 풀당 1회 합산하고 `detail_cache`를 쓰지 않으며, `live_account_usages`·`offline_usage_summary`가 요약과 행을 동일 경로로 생성함(`state::tests::repeated_refreshes_and_pool_switches_never_inflate_totals`, `backend::tests::usage_live_new_server_*`).
- **③ 갱신·전환 순서가 반대일 때(느린 6풀 스냅샷이 빠른 선택 풀 스냅샷보다 늦게 도착)**: **확인함(근거)** — `state.rs:1662-1683` `apply_snapshot`과 `1699-1718` `apply_selected_pool_update`가 풀별 `pool_data_seq` 단조 비교(`seq > self.pool_seq(pool)`)로 옛 응답을 버리며, 시험 `repeated_refreshes_and_pool_switches_never_inflate_totals`(3596줄)가 늦게 도착한 `seq=2`의 0 덮어쓰기 차단을 검증함.
- **④ 외부/실제 서버 동작 가정(`/teamproxy/status`·`/teamclaude/status`·`.quota.json`)**: **확인함(근거)** — `crates/teamproxy-core/src/account_manager.rs:341-356, 3511-3585`와 `crates/teamproxy-server/src/proxy.rs:2224-2260, 2419-2445`에서 4개 카운터 키(`totalRequests`, `totalInputTokens`, `totalOutputTokens`, `lastUsed`), `iso_from_ms` 고정 밀리초 UTC 포맷, `x-teamcodex-status-identity: 1` 헤더 계약을 직접 확인했고, `precheck.md:30-31`의 실제 실행 중 구 서버(2.0.21) 및 `.quota.json` 모양과 일치함.

---

## 3. 지적 상세

### [중간] `UsageSource::Live`인데 집계된 계정이 0개일 때 미확인 대신 초록색 `실시간`으로 표시
- **위치**: `crates/teamproxy-gui/src/views/usage.rs:578` (연관: `crates/teamproxy-gui/src/views/dashboard.rs:515`, `crates/teamproxy-gui/src/backend.rs:1539`)
- **무엇이 틀렸나**:
  - 서버 응답의 모든 계정이 `"usage": null`·`{}`·무효 카운터뿐이라 `PoolUsageSummary { source: UsageSource::Live, accounts_total: N(>0), accounts_reported: 0 }`가 만들어졌을 때, `usage::source_label`이 `is_partial()`(`accounts_reported > 0 && accounts_reported < accounts_total`)이 `false`라는 이유로 `"실시간"`을 반환한다.
  - 그 결과 AI 사용량 화면(`views/usage.rs:127, 137`)에서는 풀 제목 옆에 `"실시간"`이라고 쓰고 바로 아랫줄에 `"미확인 · 이 풀의 숫자는 합계에 들어가지 않습니다"`라고 모순되게 표시한다.
  - 대시보드(`views/dashboard.rs:513-520, 547`)에서도 `usage_source_colors`가 `UsageSource::Live if !u.is_partial()`로 떨어져 **초록색 `"실시간"` 배지**를 그리면서 숫자 5칸은 전부 `—`, 안내 문구(`notes`)는 빈 상태로 둔다.
  - 같은 이유로 계정이 0개인 실행 중 풀(`UsageSource::Live, accounts_total == 0`)도 대시보드 누적 카드에서 `"계정 없음"` 배지가 초록색으로 그려져 꺼진 빈 풀(`NoSaved`, 중립 회색)과 일관되지 않는다.
- **근거**:
  - `crates/teamproxy-server/src/remote.rs:436-459` 및 테스트 `teamproxy_status_accounts_carry_only_the_four_usage_counters`는 `usage`가 없거나 `null`인 계정에 `"usage": null`을 출력한다.
  - `crates/teamproxy-gui/src/backend.rs:1539-1565`에서 `status_carries_usage`는 `x.get("usage").is_some()`이므로 `usage: null`/`{}`/무효값만 있어도 `UsageSource::Live`를 반환하며, 실제로 `backend.rs:7083-7088` 테스트(`all_bad`)가 `(UsageSource::Live, accounts_total: 2, accounts_reported: 0)`을 유효한 출력으로 단정하고 있다.
  - `views/usage.rs:597`과 `views/dashboard.rs:1138`의 뷰 단위 테스트에는 `(UsageSource::Live, 2, 0)` 및 `(UsageSource::Live, 0, 0)` 케이스가 빠져 있다.
- **고치는 방향**:
  - `views/usage.rs::source_label`에서 `UsageSource::Live if !u.has_data()`(계정이 있는데 집계된 계정이 0개)일 때 `"미확인 · 사용량 없음"`(또는 미확인 계열 문구)을 반환하도록 분기한다.
  - `views/dashboard.rs::usage_source_colors`에서 `!u.has_data()`인 경우(`accounts_total == 0` 빈 풀과 `accounts_reported == 0` 미확인 풀 모두) 중립색 `(p.card_elevated, p.text_muted)`을 반환하도록 고친다.
  - 두 함수의 단위 테스트에 `(UsageSource::Live, 2, 0)`과 `(UsageSource::Live, 0, 0)` 회귀 테스트를 추가한다.

### [중간] 토큰 미보고 풀의 비교 행 요약 줄이 `입력 0 · 출력 0`으로 표시됨
- **위치**: `crates/teamproxy-gui/src/views/usage.rs:146-155`
- **무엇이 틀렸나**:
  - 요청은 기록됐지만 공급자가 토큰을 보고하지 않은 풀(`tokens_unreported_total(u.requests, u.total_tokens()) == true`, 예: Cursor/Build)에서 `pool_row`는 윗줄(`141-142`)에 `"토큰 미보고 · 요청 수만 기록됨"`이라고 표시하면서, 바로 아래 `detail` 줄(`146-152`)은 분기 없이 `fmt_compact(u.input_tokens)`·`fmt_compact(u.output_tokens)`를 그대로 찍어 `"요청 30건 · 입력 0 · 출력 0 · 최근 …"`을 출력한다.
- **근거**:
  - 같은 파일 `views/usage.rs:372` 주석(`Requests were served but no token count is known at all — show 「미보고」, never 0`), 상단 4타일(`tile_text:379-387`), 계정별 표(`account_cells:494-499`), 대시보드 누적 카드(`dashboard.rs:479-486`)는 모두 미보고 토큰을 `0`으로 표기하지 않도록 구현·테스트했으나, `pool_row`의 `detail` 조립만 인라인 `format!`으로 빠져 있어 분기와 단위 테스트가 모두 누락되었다.
- **고치는 방향**:
  - `pool_row`의 요약 줄 문자열 생성을 순수 헬퍼 함수(예: `pool_row_detail(u: &PoolUsageSummary) -> String`)로 분리하고, `tokens_unreported_total(u.requests, u.total_tokens())`일 때는 `입력 0 · 출력 0` 대신 `토큰 미보고`(또는 `입력 미보고 · 출력 미보고`)로 출력하도록 수정한 뒤 단위 테스트를 추가한다.

### [낮음] `summarize_usage`의 `last_used` 최신 시각 선택이 문자열 사전순 비교에만 의존
- **위치**: `crates/teamproxy-gui/src/backend.rs:1605`
- **무엇이 틀렸나**: `out.last_used = out.last_used.take().max(u.last_used.clone());`는 `teamproxy-core::account_manager::iso_from_ms`가 항상 고정 길이 UTC 밀리초 포맷(`YYYY-MM-DDTHH:MM:SS.sssZ`)을 쓰는 동안에는 맞지만, 구 스냅샷·외부 편집 등으로 초 단위(`...00Z`)와 밀리초 단위(`...00.500Z`, `'Z'(90) > '.'(46)`) 또는 다른 타임존 오프셋(`+09:00` vs `Z`)이 섞이면 더 이른 시각을 최신으로 고른다.
- **고치는 방향**: 이미 GUI 의존성에 있는 `chrono::DateTime::parse_from_rfc3339`로 UTC 시각을 비교하고 파싱 실패 시에만 문자열 비교로 폴백한다.

### [낮음] 원격 오프라인 빈 풀에서 대시보드 누적 카드와 아래 계정 영역의 빈 상태 문구가 어긋남
- **위치**: `crates/teamproxy-gui/src/views/dashboard.rs:281-300`
- **무엇이 틀렸나**: 원격 클라이언트 풀이 연결 끊김이고 로컬 계정이 0개일 때, 바로 위 「누적 사용」 카드는 `"원격 연결 안 됨 — 원격 계정 목록을 알 수 없음"`을 보여 주지만, 아래 계정 영역은 기존 문구 그대로 `"아직 등록된 계정이 없습니다."`와 비활성 `+ 첫 계정 추가 / 로그인` 버튼을 보여 준다(기존 `origin/main` 동작 유지라 회귀는 아니나 같은 화면 안에서 상충).
- **고치는 방향**: `is_remote_client && !d.running`일 때 빈 계정 카드도 원격 연결 끊김 안내 문구로 맞추면 자연스럽다.

```hc-findings
중간	crates/teamproxy-gui/src/views/usage.rs:578	UsageSource::Live인데 집계된 계정이 0개일 때 미확인 대신 초록색 실시간으로 표시
중간	crates/teamproxy-gui/src/views/usage.rs:146	토큰 미보고 풀의 비교 행 요약 줄이 입력 0 · 출력 0으로 표시됨
낮음	crates/teamproxy-gui/src/backend.rs:1605	summarize_usage의 last_used 최신 시각 선택이 문자열 사전순 비교에만 의존
낮음	crates/teamproxy-gui/src/views/dashboard.rs:281	원격 오프라인 빈 풀에서 대시보드 누적 카드와 아래 계정 영역의 빈 상태 문구가 어긋남
```
