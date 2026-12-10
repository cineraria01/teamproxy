# 감사 atpulou-e0b7i5 — teamproxy-agy-429-hardening @ 786f9d6afab7bfa8e0b77d6d049f0fc0dd99a844 (1차, 읽기 전용)

- 범위: `origin/main...786f9d6` (25파일, +4786/−299) — 원 지시문 B-1~B-7 + 지휘 추가 지시(addendum A~D, coord-notes 2026-12-10T20:51Z).
- 방법: 그룹 리드 + 내부 병렬 감사 셋(코어 Agy·계정관리 / 서버 proxy·warmup / 자동 업데이트·드레인). 지적은 모두 리드가 코드에서 다시 확인했다(H1은 이 기계 mini-m4 실측까지).
- 판정: **높음 1 · 중간 5 · 낮음 13** — 착지 불가(H1).

## 직접 돌린 검증 (버리는 사본 /Users/hyeongsukim/.hctmp.noindex/CFW2wg/rc, 작업 트리 무변경)
- `cargo test -p teamproxy-core -p teamproxy-server -p teamproxy-cli`: 전부 통과(core 단위 284, server lib 108, cli 52, agy_hardening 10, proxy_integration 54 등).
- `proxy_integration` 반복: 19회 중 1회 `53 passed; 1 failed`(시험 이름은 재현 실패로 못 잡음) → 낮음 L12.
- 하드 제약: 레거시 스크립트 0, platform 밖 새 `cfg(target_os|unix|windows)`·`cfg!`·`std::os::*` 0 (`file_dev_ino`는 platform 세 파일에만), 새 의존성 0(Cargo.lock은 판 번호만), 버전 2.0.21.
- 띄운 시험 프로세스는 모두 끝남(`pgrep -fl 'CFW2wg/rc/target'` 0건).

## 자체 점검(precheck) 대조
- 파일 있음. 적힌 시험 이름·통과는 위 실행과 맞는다. 「알려진 한계」 셋(exclude 전원 덮음 AllCapped, 원격 릴레이 keep-alive, GUI 업데이트 single-flight 밖)은 사실이다.
- 빠진 것: 「바깥 가정」에서 실제 감독 구성(launchd → `teamproxy-hc-server` → `env -i`)을 읽기 조회로 한 번도 확인하지 않아 H1을 놓쳤다. 비멱등 POST 재전송(M-1)·쿼터 429 확인 조회 치유(M-3)도 이웃 점검에 없다.

## 높음

### H1. 실제 배치에서 B(유휴 드레인 재기동)는 영영 안 되고, C(헤드리스 자동 업데이트)는 다른 풀을 감독 밖 데몬으로 바꿔 launchd 헛돌기를 만든다
- 자리: `crates/teamproxy-server/src/upgrade_watcher.rs:59-81` (`supervision_from_env`), `crates/teamproxy-server/src/auto_update_task.rs:222-226` (`switch_idle_servers_after_update_except`), `crates/teamproxy-server/src/lifecycle.rs:765` (Daemon 재시작), `crates/teamproxy-platform/src/lib.rs:90` (레거시 레이블 `com.hyeongsu.*`만 앎)
- 근거(mini-m4 실측):
  - `~/.local/bin/teamproxy-hc-server:49-51`이 서버를 `/usr/bin/env -i HOME PATH USER LOGNAME SHELL TMPDIR TERM LANG LC_ALL … "$HOME/.local/bin/$POOL" server`로 띄운다 → 실행 중 서버(pid 67044 `teamclaude server`)에 `HC_TERMINAL_ID`·`XPC_SERVICE_NAME`·`TEAMPROXY_SUPERVISED`가 없다. stdin은 hc 가상 터미널(TTY)이라 `INVOCATION_ID` 갈래도 안 탄다 → `Supervision::Unsupervised` → 재기동 보류, `pendingUpgrade`만 영원히 뜬다. addendum B의 「HC_TERMINAL_ID가 있는 teamproxy-hc-server 터미널은 감독 대상」 전제가 실제 배치와 다르다.
  - `~/.local/bin/teamclaude -> /Applications/TeamProxy.app/Contents/MacOS/teamproxy`(설치본) → 업데이트 지원 대상이라 헤드리스 태스크가 뜬다.
  - LaunchAgents 레이블이 `com.hyeongsukim.team*`라 `com.teamproxy.*`도 레거시 `com.hyeongsu.*`도 아니다 → 한 풀이 Applied 하면 `switch_idle_servers_after_update_except`가 나머지 유휴 풀을 `RestartPlan::Daemon`으로 재시작: hc 터미널 서버를 끄고 lifecycle 데몬을 새로 띄운다. hc-server 스크립트는 터미널 종료를 보고 끝나고, launchd KeepAlive가 스크립트를 다시 띄우면 새 `server`가 포트 점유로 곧 끝나 스크립트의 SPINNING 백오프(10초→600초)가 무한 반복된다. 대시보드 `hc attach <pool>-proxy`는 사라지고, 업데이트한 자기 풀은 보류라 옛 판에 남는다.
  - 수동 `self-update`도 같은 전환 경로였지만, 이제는 사람 손 없이 기계마다 릴리스마다 저절로 일어난다.
- 고치는 방향: (저장소 안) 헤드리스 경로는 바깥에서 끄는 전환을 하지 말고 각 서버 watcher에 맡기거나, 서버가 `/teamproxy/status`로 자기 인계 방식(supervisor/daemon/held)을 알리고 `switch_idle…`가 held·자기 전환 가능한 서버를 건드리지 않게 한다. 감독 판정이 실제 구성과 맞는지 보는 시험을 더한다. (저장소 밖, 지휘 판단) `teamproxy-hc-server`의 `env -i` 목록에 `TEAMPROXY_SUPERVISED=1`을 넘긴다 — 이 스크립트는 저장소 밖 개인 도구다.

## 중간

### M-1. Agy 추론 POST가 업스트림에 도착한 뒤 끊기거나 5분 헤더 타임아웃이어도 다른 계정으로 재전송된다 (비멱등 no-replay 위반)
- 자리: `crates/teamproxy-server/src/proxy.rs:3293-3298`(`send_upstream_request` Err를 모두 `before_headers: true`), `:4153-4172`(`agy_failover`)
- 근거: 연결 실패·본문 송신 뒤 끊김·`DEFAULT_UPSTREAM_RESPONSE_TIMEOUT_MS`(300초) 헤더 타임아웃을 구분하지 않는다. 비스트리밍 `generateContent`는 생성이 끝나야 헤더가 오므로 「헤더 전 = 아무것도 생성 안 됨」 가정이 틀린다 → 계정 N개면 최악 N×5분 대기·N배 쿼터 소모. 새 시험 `agy_inference_fails_over_on_a_pre_response_503_and_a_dropped_connection`(:5986)의 모의 서버는 본문을 다 읽은 뒤 끊어 재전송을 정답으로 굳힌다. 같은 함수 5xx 경로와 CLAUDE.md는 「NEVER replay」. (지시문 B-4 문구가 「연결 실패/타임아웃」을 적었으니 구현만의 잘못은 아님.)
- 고치는 방향: `reqwest::Error::is_connect()`(요청이 안 나간 경우)만 페일오버, 헤더 타임아웃·송신 뒤 끊김은 502. 모의 서버는 accept 직후 닫게, 「본문 받은 뒤 끊기면 재전송 안 함」 반대 시험 추가.

### M-2. 저장된 업스트림 429(`last_429`)가 B-1 원인 분기보다 앞서, 다른 계정의 수만 초 `retryDelay`가 여전히 나간다
- 자리: `crates/teamproxy-server/src/proxy.rs:3128-3130`
- 재현 장면: 쿼터 상태를 아직 모르는 계정 B가 골라져 `QUOTA_EXHAUSTED` 429 + `retryDelay:"182348s"` → `last_429` 저장·B 제외 → 유일 가용 A는 포화로 `queue_timeout` 뒤 획득 실패 → `agy_reason == AllCapped`인데 `last_429`가 먼저 반환돼 클라이언트가 182348초를 받는다(이번 사고와 같은 모양). B-1 시험은 B를 미리 차단해 두어 이 경로를 안 덮는다.
- 고치는 방향: Agy에서 `agy_reason`이 `AllCapped`/`ShortCooldown`이면 `last_429`보다 원인 답을 먼저. B를 차단하지 않고 429를 받게 하는 시험 추가.

### M-3. 쿼터 429 직후 확인 조회가 그 429로 건 차단을 곧바로 푼다 (429 반복 회귀)
- 자리: `crates/teamproxy-core/src/account_manager.rs:1809-1818`(`merge_group` 안 `heal_agy_group_block`이 `exhausted_group` 처리보다 먼저), `:102-114`
- 근거: proxy가 `block_agy_group`(blocked_set_at=T1) 후 `refresh_agy_account_in_background(id, Some(g))`를 보내면 그 조회의 `fetched_at ≥ T1`이라 경합 방어를 통과하고, 그룹 요약이 여유(예: 모델별 쿼터만 바닥, 그룹 버킷 30%)면 치유가 먼저 돌아 차단이 풀리고 뒤 `hard_reset`/near 분기에도 걸리지 않는다. 또 이번 응답에 그 그룹 버킷이 없으면 `merge_window`가 붙든 **차단 전 값**을 「측정됨」으로 보고 푼다. origin/main은 retryDelay 동안 묶었는데 이제는 조회 1회(약 1초)만 묶인다 → 요청마다 업스트림 429 + 쿼터 조회 1회씩, 이 레인이 없애려던 429 폭주 모양. B-2 문구(「사유 무관 여유 실측이면 해제」)의 과한 해석이라 지휘 판단 필요. 이 장면을 고정하는 시험이 없다.
- 고치는 방향: (a) `exhausted_group == 그 그룹`인 확인 조회에서는 치유하지 않고 정기 조회부터, 그리고/또는 (b) 치유 근거를 이번 응답이 실제로 잰 창(`incoming`)으로 한정. 시험 추가.

### M-4. 아무 hc 터미널에서 손으로 띄운 서버도 「감독 대상」으로 판정돼 업데이트 뒤 exit(0)로 죽고 아무도 다시 안 띄운다
- 자리: `crates/teamproxy-server/src/upgrade_watcher.rs:71-73`
- 근거: `HC_TERMINAL_ID`는 teamproxy-hc-server 터미널만이 아니라 모든 hc 터미널(에이전트 세션, `hc run --name x -- teamagy server`)에 있다. 이런 서버는 업데이트 감지 후 드레인·`exit(0)` → 풀 정지. (H1과 짝: 정작 hc-server 터미널은 `env -i`로 이 변수를 잃는다.)
- 고치는 방향: `HC_TERMINAL_ID`를 감독 근거에서 빼고 `TEAMPROXY_SUPERVISED`만 믿는다(H1 스크립트 수정과 짝). 시험 표(`supervision_table`) 갱신.

### M-5. GUI·CLI가 업데이트한 뒤에도 보류된 옛 판 서버가 같은 판을 다시 받아 설치하고 유휴 풀을 모두 재시작한다
- 자리: `crates/teamproxy-server/src/auto_update_task.rs:93-98, 115-124`
- 근거: `lastAppliedVersion`은 헤드리스 경로에서만 기록. GUI 자동 업데이트나 `self-update`로 2.0.22가 깔린 뒤 보류 중인 2.0.21 서버(H1 상황)가 다음 주기에 `perform_self_update(current="2.0.21")` → 2.0.22를 새 판으로 보고 재다운로드·교체·마커 재기록·Applied → 이미 새 판인 유휴 풀들을 다시 재시작(H1의 Daemon 전환까지 다시).
- 고치는 방향: `check_due`/claim에서 적용 마커(`read_applied_marker_at`)의 `to`가 현재 판보다 새로우면 NotDue. 시험 추가.

## 낮음
- **L1** `proxy.rs:1636-1659` — BYOK 동시성 예약이 용량 관문·본문 버퍼링 뒤로 옮겨져, 한도 넘은 BYOK 요청도 본문 받는 동안 `active_requests` 자리를 차지한다(6풀 공통). 동시성 예약은 원래 자리, 모델 그룹 여유 검사만 본문 뒤로.
- **L2** `proxy.rs:3503-3512` — Agy 추론 503은 본문 `status:"UNAVAILABLE"` 확인 없이 모두 페일오버(Codex는 본문 코드 확인).
- **L3** `crates/teamproxy-core/src/providers/agy.rs:1062` — 과거 `quotaResetTimeStamp`가 0ms로 읽혀 뒤 순위 `Retry-After`를 가리고 쿼터 429에서 1초 차단이 된다. 과거값은 None으로 다음 출처로. 시험 `classify_429_reads_quota_reset_delay_go_durations`가 `Some(0)`을 정답으로 굳힘.
- **L4** `proxy.rs:3293`, `:4184` — URL·헤더 같은 설정 오류도 `before_headers: true`라 전 계정에 10초 쿨다운을 돌린 뒤 502. 재전송 뒤 나가는 502 문구 「Request was not replayed」가 사실과 다르다.
- **L5** `proxy.rs:3104-3125` — 획득 실패 지점 continuity 대기가 `tried_capacity`를 비우지 않음(429 경로 `:4092`는 비움). continuity가 켜진 Agy에서 `AllAuthError`/`NoEnabledAccounts`도 마감(기본 15분)까지 1초씩 자다 답하고, 만료 토큰 계정은 1초마다 갱신 재시도(Agy continuity 기본 꺼짐이라 영향 작음).
- **L6** `account_manager.rs:1864`, `:3350` — `agy_quota_at`에 `fetched_at`이 아닌 `now`가 들어가, 차단 전에 나간 조회가 반영된 뒤 재기동하면 import가 그 옛 값으로 차단을 푼다(B-2 경합 방어가 재기동을 넘지 못함). 옛 형식(blocked_set_at 없음) 블록도 복원 때 여유면 풀림(업그레이드 1회).
- **L7** `account_manager.rs:4760-4776` — 원인 판정 빈틈: `account_free_at`이 None인 계정만 있으면 `AllCapped`(「동시 한도」 5초), exclude가 전원을 덮으면 풀 전체로 판정, 모델 없는 Agy 요청에서 `is_near_quota_by_id(None)`과 `account_free_at(None)` 기준이 달라 `ShortCooldown{≈7일}`이 날 수 있음.
- **L8** `crates/teamproxy-cli/src/commands.rs:830-831, 878` — 데몬 재스폰이 `handle.shutdown` 뒤라, 새 판이 설정 때문에 기동 실패하면 풀이 내려간 채 남는다(DaemonChild는 감독자 없음). 1회 재시도나 크게 남기는 로그.
- **L9** `commands.rs:756` 대비 watcher 생성 시점, `upgrade_watcher.rs:35` — 파일 지문을 서버 기동 뒤 잡아 그 틈의 교체를 놓침(옛 판 유지, 무한 루프는 아님). 드레인 10초라 유휴 판정 직후 들어온 긴 스트림이 끊길 수 있음.
- **L10** `auto_update_task.rs` 시험 — `auto_update_task_up_to_date_against_a_loopback_release_server`가 실제 `perform_self_update`(실제 temp root·실제 `~/.config/self-update-applied.json` 경로)를 부르고, `…never_spawns_from_a_test_binary`는 실제 `~/.config/teamproxy-gui.json`에 기대 사용자가 자동 업데이트를 꺼 두면 엉뚱한 이유로 통과. 경로 주입 seam으로.
- **L11** 마커·상태 파일·설정 파일이 `write_atomic_file(…, false)`로 0644(비밀은 없음, 설정 파일은 원래 0644).
- **L12** `crates/teamproxy-server/tests/proxy_integration.rs` — 사본에서 19회 중 1회 실패(53/54), 시험 이름 미확보. 시간 의존 시험 점검 필요.
- **L13** 문서·이름 — `CLAUDE.md`(단일 진실 문서) 워크스페이스 구조에 새 모듈(`core/auto_update.rs`, `server/auto_update_task.rs`, `server/upgrade_watcher.rs`)과 `self-update --auto`가 없음. `account_manager.rs:1883` `block_agy_group` 주석 「a later reading … cannot lift it」은 B-2 뒤 틀림. 시험 `agy_near_limit_capacity_429_blocks_until_reset_fails_over_and_refreshes`는 이제 「차단 안 함」을 검증해 이름이 반대.

## 운영 상태 점검(①~④)
- ① 이미 쌓인 상태 — 확인함: 설정 파일 없음·깨짐·`autoUpdate` 비bool → 켜짐, 모르는 필드 보존(core `modify_prefs_at` + GUI `flatten extra`). v2.0.20은 마커를 안 써 옛 마커 없음, 깨진 마커 None, 상태 파일 없음·깨짐은 기본값. 옛 `.quota.json`(blockedSetAt 없음)은 None으로 읽고 import가 시각을 now로 자름(L6 한계). **지적**: 실제 설치된 감독 구성(hc-server `env -i`, `com.hyeongsukim.*` 레이블)에 처음 돌 때 H1.
- ② 두 번째 — 확인함: 재기동한 새 서버는 `marker.to == CURRENT`라 다시 안 돈다, 검증 실패한 (지문, 판)은 `rejected`로 미반복. **지적**: GUI/CLI가 먼저 업데이트한 뒤 옛 판 서버의 두 번째 체크가 재설치·재전환(M-5).
- ③ 순서 반대 — 확인함: 마커는 `apply_staged_self_update` 뒤에만 기록(`updater.rs:1448-1458`), 5스레드 경쟁에서 perform 1회, 락 Drop 해제. **지적**: 쿼터 429 차단 직후 확인 조회 도착(M-3), 차단 전 조회 반영 뒤 재기동(L6), 바깥 전환과 각 서버 자기 전환이 겹칠 수 있음(H1 방향으로 함께 풀림).
- ④ 외부 서비스 가정 — Agy `remainingFraction` proto3 생략 = 0 잔여, 429 `ErrorInfo`/`quotaResetDelay` 모양은 기존 시험 응답과의 대조뿐이고 실측 근거 없음(시험 금지라 불가, 낮음 수준 위험). launchd KeepAlive·systemd `Restart=always`는 plist·unit 생성 코드로 확인, 실제 배치의 감독 환경은 위 H1처럼 가정과 달랐다.

## 확인해서 문제없던 것(요약)
- B-1: AllCapped 429 + `Retry-After: 5`·`retryDelay "5s"`, ShortCooldown 실제 남은 초, AllAuthError 401, NoEnabledAccounts 503. status JSON `inflight`·`maxConcurrent`·`saturated` 추가, 기존 `usable`·`usableCount`·`totalCount`·`state` 유지. b1 시험은 origin/main에서 실패했을 것.
- B-2/B-3: 시간 단위 모두 ms, `blockedSetAt` camelCase·default·skip, remainingFraction 생략+미래 reset → `Some(1.0)`, reset 없음/과거 → None, hard_reset은 측정·임계 이상·미래 reset 창만, sweep이 reason·set_at도 지움.
- B-4: Retry-After(HTTP-date·음수·inf·거대값), quotaResetDelay Go duration 파싱, capacity/transient는 쿼터 차단 없이 `mark_capacity_cooldown` + 근처일 때만 배경 재측정, 예산 초과 뒤 continuity 대기 통합(무한 루프 경로 없음), 503 재시도는 스트리밍 시작 전만.
- B-5: `google/gemini-*`·`models/gemini-*`·대소문자 → gemini, `o1`·`o3-pro`·`o4-mini`·`openai/*`·`models/claude-*` → 3p, 겹치는 버킷은 높은 사용률, 중첩 `request.model`, `usable_count_for_model`.
- B-6: 만료 토큰 미전송·exclude, `refresh_unhelpful` 리셋, auth-revoked 자가 치유는 계정별 5분 간격·강제 갱신+쿼터 200 둘 다 성공 시만, 시험은 루프백만.
- 자동 업데이트: `TEAMPROXY_DISABLE_AUTO_UPDATE`·Unsupported에서 태스크·인계 모두 막힘, 백오프 15분→최대 6시간, 주기 6시간+지터, `lastError` redact, `auto_update.rs`(셸 덧붙임) 189줄 온전·중복 정의 없음, 시험이 실제 풀 포트·github.com 안 씀.
- 다른 풀 회귀: 공용 429 경로 변경은 Codex `eff_exclude`와 맞춘 것, 비 Agy 쿨다운 30초 그대로.

```hc-findings
높음	crates/teamproxy-server/src/upgrade_watcher.rs:59	실제 배치(hc-server env -i)에서 유휴 드레인 재기동 불가 + 헤드리스 업데이트가 다른 풀을 감독 밖 데몬으로 바꿔 launchd 헛돌기
중간	crates/teamproxy-server/src/proxy.rs:4158	Agy 추론 POST가 송신 뒤 끊김·헤더 타임아웃에도 다른 계정으로 재전송(비멱등 no-replay 위반)
중간	crates/teamproxy-server/src/proxy.rs:3128	저장된 last_429가 B-1 원인 분기보다 앞서 다른 계정의 수만 초 retryDelay가 여전히 나감
중간	crates/teamproxy-core/src/account_manager.rs:1818	쿼터 429 직후 확인 조회가 방금 건 차단을 곧바로 풀어 429 반복
중간	crates/teamproxy-server/src/upgrade_watcher.rs:71	아무 hc 터미널의 수동 서버도 HC_TERMINAL_ID로 감독 대상 판정돼 업데이트 뒤 exit(0)로 정지
중간	crates/teamproxy-server/src/auto_update_task.rs:93	GUI/CLI 업데이트 뒤 보류된 옛 판 서버가 같은 판을 재설치하고 유휴 풀을 다시 재시작
낮음	crates/teamproxy-server/src/proxy.rs:1636	BYOK 동시성 예약이 본문 버퍼링 뒤로 옮겨져 한도 초과 요청이 active 자리 점유
낮음	crates/teamproxy-server/src/proxy.rs:3503	Agy 503 본문 UNAVAILABLE 확인 없이 모두 페일오버
낮음	crates/teamproxy-core/src/providers/agy.rs:1062	과거 quotaResetTimeStamp가 0ms로 읽혀 Retry-After를 가림
낮음	crates/teamproxy-server/src/proxy.rs:4184	설정 오류도 전 계정 쿨다운 후 502, 재전송 뒤 'not replayed' 문구 틀림
낮음	crates/teamproxy-server/src/proxy.rs:3104	획득 실패 continuity 대기가 tried_capacity 미정리·인증 오류도 마감까지 대기
낮음	crates/teamproxy-core/src/account_manager.rs:1864	agy_quota_at=now라 재기동 뒤 B-2 경합 방어가 빠짐
낮음	crates/teamproxy-core/src/account_manager.rs:4776	획득 실패 원인 판정 빈틈(free_at None·exclude 전원·모델 없음)
낮음	crates/teamproxy-cli/src/commands.rs:830	데몬 재스폰 실패 시 풀이 내려간 채 남음
낮음	crates/teamproxy-server/src/upgrade_watcher.rs:35	지문을 기동 뒤 늦게 잡음·드레인 10초에 긴 스트림 끊김 가능
낮음	crates/teamproxy-server/src/auto_update_task.rs:1	자동 업데이트 시험이 실제 ~/.config 경로에 기댐
낮음	-	마커·상태·설정 파일 권한 0644
낮음	crates/teamproxy-server/tests/proxy_integration.rs:1	proxy_integration 19회 중 1회 간헐 실패
낮음	CLAUDE.md:1	CLAUDE.md에 새 모듈·self-update --auto 미반영, 주석·시험 이름이 새 의미와 반대
```
