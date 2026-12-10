# 감사 atpums0-k6k3ve — teamproxy-agy-429-hardening @ 3e60f87c800e38d42cc82f80f9cf66948acb3f63 (2차, 읽기 전용)

- 범위: `origin/main...3e60f87` (26파일, +5331/−317). 2차라 앞 차수(786f9d6, 감사 atpulou-e0b7i5: 높음 1·중간 5·낮음 13)의 고침 `786f9d6..3e60f87`(9파일, +720/−193)을 중심으로 봤고, 나머지는 1차에서 확인한 범위라 짧게 다시 훑었다.
- 지휘 지시(coord-notes 2026-12-10T20:51Z, v2.0.21 자동 업데이트·유휴 드레인 통합)는 같은 레인·한 번의 검증으로 들어왔다 — 지켜짐.
- 판정: **높음 0 · 중간 0 · 낮음 7**. 앞 차수의 높음·중간 여섯 건은 모두 저장소 안에서 고쳐졌고, 각각 시험이 붙어 있다. 착지해도 된다.

## 직접 돌린 검증 (버리는 사본 /Users/hyeongsukim/.hctmp.noindex/uvBAqs/rc, 작업 트리 무변경)
- `cargo test -p teamproxy-core -p teamproxy-server -p teamproxy-cli`: 종료 0 — core 단위 288, server lib 118, proxy_integration 54, agy_hardening 10, cli 52 등 전부 통과.
- **고치기 전 코드에서 새 시험이 실패하는지**: 786f9d6 사본(`git archive`를 임시 폴더에 풀어 씀)에 새 시험 `m3_confirmation_read_after_a_quota_429_keeps_that_groups_block`, `m3_reading_without_the_groups_bucket_never_lifts_its_block`, `l6_…`, `l7_…`을 끼워 돌렸더니 **4개 모두 FAILED**(단언에서 panic, 컴파일은 정상). 고침이 겨눈 동작을 시험이 실제로 잡는다.
- `proxy_integration` 반복: 3e60f87에서 18회 중 2회, **origin/main에서도 14회 중 2회** 같은 시험 `cursor_http1_agent_stream_first_frame_exhaustion_fails_over`(`proxy_integration.rs:4482`, `heads.len()` 3≠2)가 실패했다 → 이 레인과 상관없는 기존 간헐 실패다(앞 차수 L12의 이름을 이번에 잡음).
- 띄운 시험 프로세스는 모두 끝났다(`pgrep -fl 'uvBAqs/rc/target'` 0건). 임시 사본 셋은 `mktemp -d` 폴더에 남겨 두었다(지우지 않음).

## 자체 점검(precheck) 대조
- 파일 있음. 둘째 절 「감사 atpulou-e0b7i5 고침」의 지적별 고친 자리·시험 이름이 diff와 맞고, 위 실행 결과와도 맞다. 고치지 않은 낮음(L8·L9·L11·L12)과 저장소 밖 H1 잔여(`teamproxy-hc-server`의 `env -i`)를 스스로 밝혔다 — 사실이다.
- 빠진 것: L12를 「Agy·BYOK 시험 8회 반복 18/18」로 덮었지만, 실패하던 시험은 Cursor 쪽이라 그 반복이 잡을 수 없었다(아래 낮음 4). 복원(import) 쪽 치유가 M-3(b) 규칙을 따르지 않는 점(낮음 1)도 이웃 점검에 없다.

## 앞 차수 지적별 확인
- **H1 — 고쳐짐(저장소 안).** `auto_update_task.rs`의 헤드리스 경로는 `Applied` 뒤 루프만 끝내고(`run_until_applied`), 바깥에서 다른 풀을 끄고 다시 띄우는 전환(`switch_idle_servers_after_update_except`)과 `skip_pool` 덧댐을 지웠다. `lifecycle.rs`는 origin/main과 같은 모양으로 돌아왔다(CLI·GUI 호출 그대로, `_except` 호출자 0). 모든 서버는 각자의 watcher로만 넘겨준다. 시험 `auto_update_task_applied_ends_the_loop_and_leaves_servers_to_their_watchers`. 남은 운영상 사실은 낮음 3.
- **M-1 — 고쳐짐.** `send_upstream_request`가 `anyhow::Error::from(e.without_url())`로 `reqwest::Error`를 꺼낼 수 있게 남기고, `not_sent = is_connect()`일 때만 Agy 추론을 다른 계정으로 넘긴다. 헤더 타임아웃·본문을 보낸 뒤 끊김·설정 오류는 502로 끝나고 다시 보내지 않는다. 시험 셋(연결 거부 → 페일오버, 본문 받은 뒤 끊김 → 재전송 0·쿨다운 0, 잘못된 업스트림 URL → 쿨다운 0·업스트림 0건)이 다 있다. L4의 502 문구도 갈래에 맞게 나뉘었다.
- **M-2 — 고쳐짐.** 막다른 곳 4단계에서 Agy `AllCapped`/`ShortCooldown`이면 저장한 `last_429`보다 원인 답을 먼저 준다. 시험은 B를 미리 막지 않고 182348s 429를 직접 받게 한 뒤 `Retry-After: 5`를 확인한다(1차 지적의 재현 장면 그대로).
- **M-3 — 고쳐짐(살아 있는 경로).** (a) `exhausted_group == 그 그룹`인 확인 조회에서는 치유를 건너뛰고, 확인한 차단의 `blocked_set_at`을 그 조회가 도착한 시각으로 올려 재기동 뒤에도 치유 근거가 되지 않게 했다. (b) 치유 근거는 이번 응답이 잰 창(`agy_group_measured(incoming)`)으로 한정했다. 시험 둘이 옛 코드에서 실패한다. 다만 복원 쪽은 (b)를 따르지 않는다 → 낮음 1.
- **M-4 — 고쳐짐.** `supervision_from_env`에서 `HC_TERMINAL_ID`를 뺐다. `supervision_table`이 갱신됐고, `env -i` 장면을 그대로 옮긴 시험이 더해졌다(표식이 없으면 Unsupervised, `TEAMPROXY_SUPERVISED=1`이면 Supervisor).
- **M-5 — 고쳐짐(macOS·Linux).** `claim_check`가 `installed_newer`(이 실행 파일을 덮은 더 새 적용 마커)를 `check_due`보다 먼저 본다. 시험이 실행 파일·번들 폴더·빈 목록·다른 설치·같은 판을 모두 다룬다. Windows 경로 모양은 낮음 2.
- **낮음 고침 확인**: L1(BYOK 동시성 자리를 본문 버퍼링 전에 CAS로 잡고, 본문 뒤에는 여유만 `admit_byok(usable, 0, …)`로 본다. 용량 관문 429 때는 guard가 drop돼 자리가 풀린다), L2(503 본문 `error.status == "UNAVAILABLE"`이거나 본문이 비었을 때만 넘김), L3(지난 `quotaResetTimeStamp`는 다음 출처로), L5(`AllAuthError`·`NoEnabledAccounts`는 continuity를 기다리지 않음 + `tried_capacity.clear()`), L6(`agy_quota_at = fetched_at.min(now)`), L7(`short_hold_until` 하나로 원인 판정과 `account_free_at`이 같은 규칙을 씀), L10(`AutoUpdatePaths` 주입: 실제 `~/.config`를 쓰지 않음), L13(CLAUDE.md 새 모듈·`self-update --auto`, 주석, 시험 이름) — 모두 맞다.

## 낮음

### 낮음 1. 재기동 복원 때는 이어 온(held) 값만으로도 차단이 풀린다 — M-3(b) 규칙이 살아 있는 경로에만 적용됨
- 자리: `crates/teamproxy-core/src/account_manager.rs:3375` (`import_quota_snapshot`의 `heal_agy_group_block(g, agy_group_measured(g), …)`)
- 무엇이 틀렸나: 살아 있는 경로는 「이번 응답이 잰 창」(`incoming`)만 치유 근거로 본다. 그런데 복원 경로는 저장된 **합친 값**(`merge_window`가 이어 붙든 차단 전 값 포함)으로 `measured`를 판정한다. 그래서 정기 조회가 그 그룹 버킷 없이 돌아와 살아 있는 쪽에서는 차단이 유지된 경우(`agy_quota_at`은 차단 뒤 시각)에도, 재기동하면 차단 전 30%를 「측정됨」으로 보고 차단을 푼다.
- 근거(재현): 3e60f87 사본에 시험을 끼움 — 30% 측정 → `block_agy_group(gemini, 1h)` → 그룹 버킷 없는 정기 조회(`fetched_at = now+1`) → 살아 있는 쪽 단언 통과 → `export/import` 재기동 → `restart lifted the block on held values`에서 **FAILED**.
- 영향: 재기동 1회마다 그 계정에서 업스트림 429가 한 번 더 나고 다시 막힌다(반복 폭주는 아님).
- 고치는 방향: 스냅샷에 「그 판독이 그룹을 실제로 쟀는지」를 함께 남기거나, 복원 치유는 차단 뒤 판독이 그룹 버킷을 실제로 잰 경우로 한정한다. 위 장면을 시험으로 고정한다.

### 낮음 2. Windows에서는 `installed_newer`가 맞지 않아 M-5 막이가 듣지 않는다(코드 읽기 근거, 실기 미확인)
- 자리: `crates/teamproxy-server/src/auto_update_task.rs:148` (`paths.launch_exe.starts_with(r)`), `:242` (`current_exe().canonicalize()`)
- 무엇이 틀렸나: `launch_exe`는 `canonicalize()`라 Windows에서 `\\?\C:\…`(VerbatimDisk) 모양이다. `replaced`는 `inspect_self_update_target`이 쓰는 정규화 안 한 `C:\…` 경로다(`teamproxy-platform/src/lib.rs:2001-2007`의 주석이 바로 이 불일치를 들어 Windows만 정규화하지 않는다). `Path::starts_with`는 접두 성분이 달라 늘 거짓이 된다.
- 영향: Windows에서 GUI/CLI가 먼저 업데이트하면, 보류 중인 옛 서버가 같은 판을 한 번 더 내려받아 교체한다. 그 뒤에는 `lastAppliedVersion`으로 `check_due`가 막는다. 바깥 전환은 이제 없으니 풀 재시작은 없다.
- 고치는 방향: 비교 전에 양쪽을 같은 규칙으로 맞추거나(Windows는 `canonicalize` 하지 않기), 비교만 `dunce`식 접두 제거로 한다. Windows 모양 경로 표를 시험에 넣는다.

### 낮음 3. (저장소 밖, 지휘 판단) 실제 배치에서는 첫 자동 업데이트 뒤 모든 풀이 옛 판에 보류되고, 그 뒤 헤드리스 업데이트도 멈춘다
- 자리: `-` (mini-m4 `~/.local/bin/teamproxy-hc-server:49`의 `/usr/bin/env -i …` 목록에 `TEAMPROXY_SUPERVISED`가 아직 없음 — 이번에 읽기 조회로 다시 확인)
- 무엇이 일어나나: 서버는 Unsupervised라 넘겨주지 않고 `pendingUpgrade`만 띄운다(죽거나 헛돌지는 않는다, H1의 위험한 반쪽은 없어짐). 이어서 모든 옛 판 서버는 `installed_newer`로 NotDue가 되어, 다음 릴리스가 나와도 사람이 다시 띄우기 전까지 헤드리스 업데이트가 일어나지 않는다. addendum B(유휴 드레인 자가 재기동)는 스크립트를 고치기 전까지 실제 배치에서 효과가 없다.
- 고치는 방향: 개인 도구 `teamproxy-hc-server`의 `env -i` 목록에 `TEAMPROXY_SUPERVISED=1`을 넣는다(herdr-tools 개인 저장소 쪽 — 기능 동결 범위인지 지휘가 판단). 이 레인 착지를 막을 사유는 아니다.

### 낮음 4. `proxy_integration`의 Cursor 시험이 간헐 실패한다 — origin/main부터 있던 것
- 자리: `crates/teamproxy-server/tests/proxy_integration.rs:4482` (`cursor_http1_agent_stream_first_frame_exhaustion_fails_over`, `assert_eq!(up.heads.lock().unwrap().len(), 2)` → 3)
- 근거: 3e60f87 18회 중 2회, origin/main 14회 중 2회 실패. 업스트림 기록에 요청이 하나 더 찍힌다(배경 요청이나 재시도로 보이고, 원인은 확인하지 않았다).
- 영향: 착지 검증(`cargo test --workspace` 1회)이 약 10% 확률로 헛되이 실패할 수 있다. 앞 차수 L12의 정체다.
- 고치는 방향: 따로 수정 레인을 띄운다. 세는 대상을 `/agent.v1.AgentService/Run` 머리로 한정하거나, 추가 요청의 출처를 찾는다.

### 낮음 5~7. 앞 차수에서 고치지 않기로 한 낮음(그대로 남음)
- **L8** `crates/teamproxy-cli/src/commands.rs:831` — 데몬 재스폰이 `handle.shutdown` 뒤라, 새 판이 기동에 실패하면 풀이 내려간 채 남는다.
- **L9** `crates/teamproxy-server/src/upgrade_watcher.rs:35` — 파일 지문을 서버 기동 뒤에 잡아 그 틈의 교체를 놓칠 수 있고, 드레인 10초라 긴 스트림이 끊길 수 있다.
- **L11** `-` — 마커·상태·설정 파일 권한이 0644다(비밀은 없음).

## 운영 상태 점검(①~④)
- ① 이미 쌓인 상태 — 확인함: 이 기계에는 `self-update-applied.json`·`teamproxy-auto-update.json`이 없고 `teamproxy-gui.json`도 비어 있다 → 처음 돌 때 자동 업데이트 켜짐, 마커 없음이라 `installed_newer`는 거짓, `check_due`는 기본값이다. 옛 판 마커(`to`가 현재 판 이하)는 무시된다(시험 「the new binary checks normally」). 옛 `.quota.json`의 `blockedSetAt` 없는 블록은 복원 때 더 오래된 것으로 보고 치유를 판정한다(1차 L6 한계, 낮음 1과 같은 갈래). **지적**: 실제 hc-server 구성에서는 보류(낮음 3).
- ② 두 번째 실행 — 확인함: `Applied` 뒤 루프가 끝나 같은 프로세스가 다시 설치하지 않는다. 새 판 프로세스는 `marker.to == CURRENT`라 정상 주기로 확인한다. 보류된 옛 판은 `installed_newer`로 재설치하지 않는다(macOS·Linux). **지적**: Windows는 한 번 재설치(낮음 2), 보류가 길어지면 헤드리스 확인이 멈춤(낮음 3).
- ③ 순서 반대 — 확인함: GUI/CLI가 먼저 교체한 뒤 헤드리스가 확인하는 순서는 M-5 시험이 덮는다. 쿼터 429 차단 → 확인 조회 도착 순서는 M-3 시험이 덮는다. 차단 전에 나간 조회가 차단 뒤에 도착 → 재기동하는 순서는 L6 시험이 덮는다. **지적**: 그룹 버킷 없는 조회 → 재기동 순서는 덮지 않는다(낮음 1, 재현함).
- ④ 외부 서비스 가정 — `reqwest::Error::is_connect()`는 연결 거부·TLS 핸드셰이크 실패처럼 connector 단계 오류에서만 참이다. 시험이 연결 거부로 참임을 실제로 확인했다. hyper가 연결을 다시 쓰다가 쓰기 전에 끊기면 is_connect가 아닐 수 있는데, 그때는 재전송하지 않는 쪽(502)으로 떨어져 안전하다. Agy 503 본문 `error.status` 모양과 429 `ErrorInfo`는 기존 시험 응답과 대조한 것뿐이고 실측 근거는 없다(외부 호출 금지, 1차와 같음).

## 하드 제약
- 레거시 스크립트·새 의존성·platform 밖 새 `cfg` 분기는 이번 고침 diff에 없다(9파일 모두 Rust 본문·시험과 CLAUDE.md). 새 시험은 모두 루프백·임시 경로만 쓴다(BYOK 시험의 업스트림은 `127.0.0.1:9`).

```hc-findings
낮음	crates/teamproxy-core/src/account_manager.rs:3375	재기동 복원 치유가 이어 온 값으로 차단을 풀어 M-3(b) 규칙이 복원 경로에 없음
낮음	crates/teamproxy-server/src/auto_update_task.rs:148	Windows에서 canonicalize한 launch_exe와 replaced 경로 모양이 달라 installed_newer가 늘 거짓
낮음	-	실제 hc-server env -i에 TEAMPROXY_SUPERVISED가 없어 첫 자동 업데이트 뒤 전 풀 보류·헤드리스 업데이트 정지(저장소 밖)
낮음	crates/teamproxy-server/tests/proxy_integration.rs:4482	Cursor http1 페일오버 시험 간헐 실패(origin/main부터, 약 1/7)
낮음	crates/teamproxy-cli/src/commands.rs:831	데몬 재스폰 실패 시 풀이 내려간 채 남음(L8 이월)
낮음	crates/teamproxy-server/src/upgrade_watcher.rs:35	지문을 기동 뒤 늦게 잡음·드레인 10초에 긴 스트림 끊김 가능(L9 이월)
낮음	-	마커·상태·설정 파일 권한 0644(L11 이월)
```
