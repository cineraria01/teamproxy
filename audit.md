# 감사 atq43g9-g2b7sq — tp-upgrade-single-path @ fb06aa0d2e07d930cf21ddb7c65a68bb70991dcf (1차, 읽기 전용)

감사자 모델: claude-opus-5-5. 범위: `git diff origin/main...fb06aa0`(17개 파일, +1811/−662). 원 지시문 `tp-upgrade-single-path-run.md`와 자체 점검 `tp-upgrade-single-path.precheck.md`를 먼저 읽었다.

## 판정 요약
높음 0 · 중간 0 · 낮음 3 — 착지 가능. 대안 1의 다섯 항목(업데이트 전환 단일 경로, stop/restart 같은 소유 규칙, `RestartPlan::Supervisor`, `RespawnDaemon` 직접 spawn, GUI 디스크 기준선)이 모두 구현돼 있고 장면별 시험이 있다.

## 돌린 검증 (작업 트리 무변경)
- `cargo test --workspace`: **1,253개 통과 · 실패 0**(자체 점검 숫자와 같다).
- `cargo clippy --workspace --all-targets -- -D warnings`: 경고 0(Finished, exit 0).
- **옛 코드에서 실패 재현**: `git archive origin/main`을 임시 폴더(scratchpad `old.UB2v`)에 풀고 `lifecycle_stop_never_boots_out_non_owning_legacy`와 같은 장면(데몬 pid 200 옆에 legacy가 loaded-idle이거나 다른 pid 100으로 running)을 옛 API로 옮긴 시험을 넣어 돌렸다. 결과는 `FAILED`(`legacy_stopped`가 비어 있지 않음 — 옛 `plan_stop_legacy`가 주인 아닌 legacy를 bootout함). 고친 코드에서는 같은 장면이 통과한다. 비대칭 버그가 실제로 있었고 고쳐졌음을 확인했다.

## 자체 점검 대조
- (이웃) 적힌 호출자는 `git grep`으로 맞춰 봤고 모두 맞다: `legacy_owns_server`/`plan_stop_legacy`/`plan_restart`가 `OwnershipFacts` 하나로 묶였다. `ServerStateFile` 생성처 4곳에 `supervision`이 들어갔다. `switch_idle_servers_after_update`·`restart_idle_servers_for_update`·`update_switch_*`·`busy_pool_notice`가 삭제돼 남은 호출이 0이다(컴파일로 보장됨). `teamproxy_platform::launchd::plan_stop_legacy`는 고치지 않아도 된다는 까닭도 맞다.
- (바깥 가정) mini-m4에서 실제 래퍼 `~/.local/bin/teamproxy-hc-server`와 plist(`KeepAlive=true`)를 읽었다. 래퍼는 `env -i … TEAMPROXY_SUPERVISED=1 <pool> server`를 hc 터미널로 띄우고, 터미널이 끝나면 exit 0 → launchd가 다시 띄운다. 서버 pid는 래퍼의 자손이 아니다(부모가 herdr-core). 그래서 `.server.json`의 `supervision`이나 `ps eww` 폴백이 실질 근거이고, 자손 검사는 보조다. 자체 점검의 `ps eww` 실측과도 맞는다.
- 빠진 것: 실제 래퍼의 재기동 **지연**(드레인·spin 대기)을 잰 것이 없다 → 낮음 1.

## 운영 상태 네 장면
① **이미 쌓인 상태**: 확인함. 지금 떠 있는 옛 서버(v2.0.39)의 `.server.json`에는 `supervision`이 없지만 `#[serde(default)]`로 읽히고, `process_supervision`(`ps eww`/`/proc/<pid>/environ`) 폴백으로 Supervisor/DaemonChild를 판정한다(`lifecycle_restart_supervised_wrapper_preserves_supervisor_with_zero_bootout` 장면 1). 단, **이 판으로 올라가는 첫 업데이트는 옛 GUI/CLI가 적용**하므로 옛 일괄 재시작 경로가 마지막으로 한 번 더 돈다 → 낮음 2.
② **두 번째 실행**: 지적(낮음 1). 시작한 지 30초 안에 `restart`를 다시 하면 실제 래퍼가 그 종료를 spin으로 세어 10초부터 두 배씩 쉰다. 그 시간이 `timeouts.ready` 15초를 넘으면 restart는 실패로 보고되지만, 서버는 나중에 다시 뜬다.
③ **순서 반대**: 확인함. `BinaryUpgradeWatcher`가 드레인하는 중에 `restart`가 오면 SIGTERM으로 같은 종료 경로를 타고, 감독자가 새 실행 파일로 다시 띄운다. `wait_ready_replacement`는 pid/start_token이 바뀐 기록만 준비로 인정하므로 옛 기록을 잘못 받아들이지 않는다. Supervisor 경로는 옛 기록을 지울 때 「같은 pid·token일 때만」 지워서, 감독자가 먼저 새 기록을 쓴 경우를 덮지 않는다.
④ **외부 동작 가정**: launchd `KeepAlive`가 다시 띄워 준다는 점과 `ps eww`의 env 출력 꼴은 plist와 실측으로 확인했다. 감독자가 **15초 안에** 다시 띄운다는 가정은 시험 대역(종료 즉시 재기동)만 덮는다 → 낮음 1.

## 지적

### 낮음 1 — 감독 재시작 대기가 실제 감독자의 재기동 지연을 담지 못함
- 파일: `crates/teamproxy-server/src/lifecycle.rs:975`(`wait_ready_replacement`를 `timeouts.ready`, 기본 15초로 부름)
- 무엇: `RestartPlan::Supervisor`는 서버에 SIGTERM을 보내고 15초 동안 새 기록을 기다린다. 실제 경로의 지연은 다음을 더한 값이다:
  - 서버 SIGTERM 드레인(최대 10초, `cmd_server`의 `Duration::from_secs(10)`)
  - 래퍼 `reap` 처리
  - spin이면 대기(서버 수명이 30초 미만일 때 10초에서 시작해 두 배씩, 최대 600초)
  - launchd 재기동
  - 서버 콜드 스타트

  요청 처리 중인 서버를 재시작하거나 연속으로 재시작하면 15초를 넘기 쉽다. 그러면 CLI·GUI는 `NotReady` 실패를 보이는데, 서버는 뒤늦게 다시 뜬다. 감독 판정(예: `INVOCATION_ID`만 있고 Restart=no인 유닛)이 틀린 경우에는 서버가 내려간 채로 남는다. 이 판정 규칙은 `BinaryUpgradeWatcher`가 이미 믿어 온 것이라 새 위험은 아니다.
- 근거: 실제 래퍼 본문의 `FAST=30`·`pause=10…600` 줄. 시험 대역 `respawn_on_terminate`는 종료 즉시 다시 띄운다.
- 고칠 방향: Supervisor 경로는 기다림 상한을 `stop + ready`나 별도 값으로 넉넉히 잡는다. 시간을 넘기면 「감독자가 아직 다시 띄우지 않음(종료는 요청됨)」처럼 실패와 구분되는 안내를 낸다. 데이터 손실은 없다.

### 낮음 2 — 이 판으로 올라가는 첫 업데이트는 옛 판의 경로가 적용함
- 파일: `-`
- 무엇: v2.0.39 이하의 GUI·CLI `self-update`가 이 판을 깔면, 옛 코드의 `switch_idle_servers_after_update`(비대칭 bootout 포함)가 그 자리에서 한 번 더 돈다. 옛 데몬 자식의 watcher도 옛 `RespawnDaemon`(legacy plist bootstrap) 경로를 쓴다. 코드로는 막을 수 없는 전환기 효과다.
- 고칠 방향: 배포 안내나 릴리스 노트에 「이 판으로 올린 직후 한 번, launchd 감독 상태(`launchctl list | grep team`)를 확인하고 정리」를 적는다. 지시문의 「이 맥 정리」와 묶으면 된다.

### 낮음 3 — GUI가 옛 판에 남은 무감독 서버를 더는 알리지 않음
- 파일: `crates/teamproxy-gui/src/state.rs:1718`
- 무엇: 일괄 재시작을 없애면서 `pending_updated_note`가 늘 `None`이 됐다. GUI는 `/teamproxy/status`의 `pendingUpgrade`도 표시하지 않는다. 그래서 터미널에서 직접 띄운 포그라운드 서버(감독·데몬 표시 없음)가 옛 판으로 남아도 GUI 사용자는 알 수 없다. CLI는 안내 줄을 낸다. 지시문이 이 예외를 「남기지 않아도 됨」으로 허용했으므로 결함은 아니고 안내가 빠진 것이다.
- 고칠 방향: 나중에 GUI 풀 카드에 `pendingUpgrade`가 있으면 「`<풀> restart`로 전환」 배지를 단다. `pending_updated_note` 쓰기 경로가 죽었으니 정리해도 된다.

## 확인했고 문제 없음
- `legacy_owns_server`는 lp==sp, 래퍼 자손, Supervisor 기록 가운데 하나만 맞으면 running legacy를 주인으로 본다. stop과 restart가 같은 함수를 쓴다. 데몬 자식 옆의 loaded/다른 pid legacy는 bootout하지 않는다(옛 코드에서 실패 재현함).
- `plan_restart`의 우선순위는 Service → Supervisor(직접 pid 일치가 아닐 때) → Legacy → Daemon이다. `--port` 덮어쓰기는 Supervisor 주인일 때 곧바로 거절하고 아무것도 건드리지 않는다.
- `respawn_daemon_local_server_with`는 `detect_legacy`·`restart_legacy`를 부르지 않고 바꿔 끼운 실행 파일로 직접 spawn한다. 준비되지 않으면 자식을 죽이고 기록을 지운다(이 동작은 옛 Daemon 분기에서 그대로 옮겨 왔다).
- GUI 기준선은 `effective_target_installed_version`(디스크 `--version` → 마커 폴백)을 서버 루프와 함께 쓴다. 이미 깔린 판이면 내려받기 없이 `Ready`가 된다(루프백 릴리스 서버 시험에서 에셋 요청 0).
- `self-update --json`은 `servers: []`, `serversChecked: false`를 내서 꼴 호환을 지킨다.
- 하드 제약: OS 분기는 platform 크레이트에만 있다(`process_env_values`·`process_is_descendant_of`는 macos/linux/windows에 나뉘어 있음). 새 고정 sleep 없음(testkit `timing_lint` 통과). 새 의존성 없음.
- 이 감사가 띄운 프로세스: cargo 빌드·시험뿐이고 모두 끝났다(`pgrep` 0건).

```hc-findings
낮음	crates/teamproxy-server/src/lifecycle.rs:975	감독 재시작 대기(15초)가 실제 래퍼의 드레인·spin 대기를 담지 못해 거짓 실패 보고 가능
낮음	-	이 판으로 올라가는 첫 업데이트는 옛 GUI/CLI의 일괄 재시작·bootout 경로가 한 번 더 돈다 — 올린 뒤 launchd 감독 상태 정리 필요
낮음	crates/teamproxy-gui/src/state.rs:1718	GUI가 옛 판에 남은 무감독 포그라운드 서버를 알리지 않음(pending_updated_note 상시 None, pendingUpgrade 미표시)
```
