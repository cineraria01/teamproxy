# 감사 atq3bwf-wi9tag — tp-autoupdate-keep-checking @ 6ee28ddd5fd66846d4ebe771f72bfa2518814de7 (1차, 읽기 전용)

감사자 모델: Opus 5.5 (claude-opus-5-5). 범위: `origin/main...6ee28dd` (6파일 +917/−147).
판정: **높음 0 · 중간 0 · 낮음 4** — 착지 가능.

## 확인한 것
- **자체 점검 파일**: 있음. 적힌 호출자·시험 이름·운영 장면을 대조했고 사실과 맞다(`check_once`/`check_due`/`run_until_applied`/`check_self_update`/`install_self_update`/`extract_tar_gz`의 바깥 호출자는 `git grep`으로 다시 봐도 적힌 곳뿐). 표식 `from` 값이 기준 판으로 바뀐 것은 시험 하나(`updater.rs:2789`) 밖에 읽는 곳이 없어 영향 없음.
- **A 패키징**: `write_linux_tar_gz`로 데스크톱·musl CLI 두 경로가 모두 `sparse(false)`를 탄다. 프로덕션 `tar::Builder`는 이 한 곳뿐. updater는 GNU sparse를 계속 거부한다(`tar_gnu_sparse_entry_is_refused`). 지시문대로 updater 쪽 허용은 넣지 않았다.
- **B 헤드리스 루프**: `Applied` 뒤에도 돈다. 기준 판 = max(실행 판, 디스크 `--version` 탐침(없으면 우리 표식), 이 루프가 깐 판). 탐침은 claim이 성공한 뒤에만 돈다(NotDue·Disabled·LockBusy는 탐침 0). 6시간 간격·백오프·기계 단위 한 번 규칙은 그대로다. 넘겨받기·드레인 코드(`upgrade_watcher.rs`)는 바뀌지 않았다.
- **C GUI**: 「준비됨」에서도 6시간마다 확인한다. 같은 판이나 옛 판은 `decide_after_check`가 UpToDate로 돌려 다시 받지 않는다. 더 새 판을 받는 동안에는 배너·재시작이 막히고, 실패·취소·자동 확인 오류·자동 업데이트 끄기·확인 중 재시작 뒤에도 준비된 판이 유지된다. 재시작 버튼은 `banner_version()`으로만 보이므로(`views/install.rs:207`) 설치 중에는 보이지 않는다.
- **실행한 시험**(`git archive`로 만든 임시 사본, 작업 트리는 건드리지 않음):
  - `teamproxy-core tar_gnu_sparse` 1 통과, `xtask linux_tar_gz` 1 통과, `teamproxy-server auto_update_task` 11 통과, `teamproxy-gui update|ready_state|effective_version` 16 통과, `teamproxy-testkit timing_lint` 4 통과
  - `cargo clippy -p teamproxy-server -p xtask -p teamproxy-gui -p teamproxy-core --all-targets -- -D warnings` 통과(외부 `block 0.1.6` future-incompat 안내만 나옴)
- **변이 시험**(고치기 전 동작을 사본에 되살림):
  - GUI `auto_check_due`에 `ready_version().is_none()`을 되돌리면 → `ready_state_rechecks_…`·`ready_state_preserves_…`·`update_banner_transitions_…` 3개 실패
  - 서버 루프가 `Applied`에서 끝나게 하면 → `auto_update_task_keeps_checking_after_applied_and_only_installs_newer` 실패
  - 디스크 탐침을 무시하면 → `…loopback_release_server_respects_disk_probe_baseline`·`…installed_newer_by_gui_or_cli_is_not_reinstalled`·`…keeps_checking…` 3개 실패
  - `sparse(false)`를 빼면 → 이 맥에서는 xtask 시험이 **그대로 통과**함(아래 지적 1)
- **운영 상태 넷**
  - ① 이미 쌓인 상태(옛 `lastAppliedVersion`, 옛 표식): 확인함. `check_due`는 더 이상 `lastAppliedVersion`으로 막지 않고(시험 `…applied_history`), 다른 설치를 가리키는 표식은 기준을 올리지 않는다(`…installed_newer…` 3번 사례). 다만 **이미 멈춘 프로세스는 이 수정으로 풀리지 않는다**(지적 3).
  - ② 두 번째 실행: 확인함. 같은 판은 UpToDate, 더 새 판만 Applied(`…keeps_checking…`: 기준 판 순서 `2.0.21, 2.0.22, 2.0.22, 2.0.23`, 설치 2회). 잡혀 있는(hold) 서버의 `pendingUpgrade` 표시는 두 번째 교체 뒤 낡는다(지적 4).
  - ③ 순서가 반대인 경우(GUI·CLI·다른 풀이 먼저 깜): 서버 쪽은 디스크 탐침으로 막음(시험 있음). GUI 쪽은 디스크를 보지 않는다(지적 2).
  - ④ 바깥 가정: `tar` 0.4.46 소스에서 `find_sparse_entries_seek`가 `linux|android|freebsd` 전용이고 `Builder::new`가 `sparse: true`가 기본인 것을 직접 확인했다. `--version` 출력 형식은 기존 `parse_version_output`을 그대로 쓴다.

## 지적

### 1. 낮음 — `crates/xtask/src/package.rs:1886` 희소 tar 회귀 시험이 맥에서는 아무것도 잡지 못함
- 무엇: `tar`는 리눅스·안드로이드·FreeBSD에서만 빈 구간을 찾는다. 그래서 맥(병합기 mini-m6-4, 지휘 맥)에서는 `sparse(false)`를 지워도 이 시험이 통과한다.
- 근거: 변이 M4(`sparse(false)` 줄 삭제) → `test result: ok. 1 passed`. `tar-0.4.46/src/builder.rs:1072,1077`의 `#[cfg(any(target_os = "android", target_os = "freebsd", target_os = "linux"))]`.
- 고치는 방향: 실제 출시물은 리눅스에서 묶이므로, OS와 무관하게 패키저 쪽에서 막는 편이 확실하다. 예를 들어 `package_linux`가 만든 압축 파일을 곧바로 다시 읽어 `Regular`가 아닌 항목이 있으면 실패하게 한다(updater의 `extract_tar_gz` 검사 재사용). 아니면 시험 주석에 "리눅스 워커에서만 회귀를 잡는다"는 한계를 적는다.

### 2. 낮음 — `crates/teamproxy-gui/src/state.rs:323` GUI 기준 판이 디스크를 보지 않아, 서버가 깐 판을 GUI가 다시 받음
- 무엇: 맥에서는 GUI와 헤드리스 서버가 같은 `TeamProxy.app`(`SelfUpdateTarget::MacosAppBundle`)을 대상으로 한다. 서버 루프가 새 판 X를 깔아도, GUI의 기준은 `APP_VERSION`과 자기가 받은 `ready_version`뿐이다. 그래서 6시간 안에 같은 X를 다시 내려받아 다시 교체한다. 이전에도 GUI가 Idle일 때 한 번은 있던 일이지만, 이제는 두 쪽 모두 멈추지 않으므로 **출시마다** 되풀이된다. 두 교체가 겹치면 서로 잠그지 않는다(서버의 상태 잠금은 claim 동안만 잡힘).
- 근거: `effective_version()`은 `effective_version_for(APP_VERSION, self.ready_version())`뿐이다. GUI 크레이트에서 `read_applied_marker`·`probe_binary_version`을 쓰는 곳은 0건이다(`grep`).
- 고치는 방향: 서버의 `marker_installed_version`이나 `probe_binary_version`과 같은 규칙으로 GUI 기준 판에 디스크 판을 더한다(core로 옮겨 함께 쓰기). 이번 지시문 C의 "같은 판을 다시 받는 일 0"은 GUI 혼자 기준으로는 지켜졌으므로 후속 레인으로 처리해도 된다.

### 3. 낮음 — `-` 이미 멈춘 13대는 이 수정을 실어도 스스로 풀리지 않음(배포 안내)
- 무엇: 맥 워커처럼 2.0.25에서 루프가 이미 끝나고 hc 터미널에서 hold 중인 서버, 그리고 「준비됨」에 멈춘 트레이 GUI는 옛 코드로 돌고 있다. 그래서 2.0.33이 나와도 확인하지 않는다. **프로세스를 한 번 손으로 다시 시작해야** 새 루프가 돈다. 리눅스는 실패 백오프 중이라 루프가 살아 있다. 따라서 리눅스에서 묶은 non-sparse tar가 게시되면 옛 updater도 스스로 받는다(updater가 Regular 항목을 받는 것은 `linux_tar_gz_…` 시험의 `extract_tar_gz` 통과로 확인).
- 고치는 방향: 코드가 아니라 배포 절차의 일이다. 2.0.33 게시 뒤 맥 워커·트레이 GUI를 한 번 다시 시작하는 단계를 지휘 배포 목록에 넣는다.

### 4. 낮음 — `crates/teamproxy-server/src/upgrade_watcher.rs:250` 잡힌 서버의 `pendingUpgrade`가 두 번째 교체 뒤 옛 판을 계속 보임
- 무엇: `wait_until_idle_upgrade`는 hold면 처음 찾은 판으로 `set_pending_upgrade`를 한 번 부른 뒤 `pending()`으로 영원히 멈춘다. 이번 변경으로 hold 서버 아래에서도 두 번째·세 번째 교체가 일어나므로, status의 `pendingUpgrade`가 디스크 판(예: 2.0.34)이 아닌 첫 판(2.0.33)으로 남는다. 표시만 틀리고 동작은 같다(재시작하면 디스크 판이 뜬다).
- 고치는 방향: 지시문이 넘겨받기·드레인 규칙을 바꾸지 말라고 했으므로 이번에는 그대로 둔다. 후속으로 hold 분기에서도 `check()`를 주기적으로 다시 돌려 표시를 갱신하는 것을 검토한다.

```hc-findings
낮음	crates/xtask/src/package.rs:1886	희소 tar 회귀 시험이 맥(병합기)에서는 sparse(false)를 빼도 통과함
낮음	crates/teamproxy-gui/src/state.rs:323	GUI 기준 판이 디스크를 보지 않아 서버가 깐 같은 판을 출시마다 다시 받음
낮음	-	이미 멈춘 맥 워커 서버·트레이 GUI는 2.0.33 게시 뒤 손으로 1회 재시작이 필요함(배포 안내)
낮음	crates/teamproxy-server/src/upgrade_watcher.rs:250	hold 서버의 pendingUpgrade가 두 번째 교체 뒤 첫 판에 머묾
```
