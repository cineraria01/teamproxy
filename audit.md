# 감사 atq41zq-yvnhj8 — tp-flaky-lockfile-test @ bb80db3b6ecb0f96c13590f8a7e53af688fcd4e8 (2차, 읽기 전용)

감사자: Claude Opus 5.5 (claude-opus-5-5) · mini-m4 · 읽기 사본 `~/.hctmp.noindex/XpDaat/rc`(HEAD = bb80db3)
범위: `git diff origin/main...bb80db3` — `crates/teamproxy-core/src/config.rs`(+65), `crates/teamproxy-core/src/gemini_mcp/ego.rs`(+9/−3), `crates/teamproxy-platform/src/lib.rs`(+48). 2차분은 `git diff ca38b4f..bb80db3`(config.rs, lib.rs 시험 이름).

## 요약
1차 지적 둘 다 고쳤고, 새로 연 길은 없다. 착지해도 된다.

## 1차 지적 대조
- **중간 1 (`config.rs` `reclaim_stale_lock`, drop만 하고 unlock 없음) — 고침 확인.**
  - `RecoverLockGuard`(config.rs:964)가 생겼다. `Drop`에서 `locked`일 때 `self.file.unlock()`을 부른 뒤 닫는다. 잠금을 지원하지 않는 FS(`TryLockError::Error`)면 `locked = false`라 unlock을 건너뛴다. 이 분기의 옛 동작(best-effort 비교 뒤 지우기)은 그대로다.
  - 가드는 `fs::read`·`remove_file` 판정을 모두 감싼다. 꼬리 식의 값이 계산된 뒤 지역 변수가 drop되므로, 잠금은 판정이 끝난 뒤에 풀린다. 옛 `drop(recover); outcome`과 순서가 같다.
  - `WouldBlock`은 가드를 만들기 전에 `return Ok(false)`로 나간다. 그래서 잡지 않은 잠금은 풀지 않는다. 맞다.
  - 결정적 회귀 시험 `stale_lock_reclaim_unlocks_recover_file_even_with_cloned_fd`(config.rs:2155)를 더했다.
  - 시험을 위한 이음매 `reclaim_stale_lock_with(…, on_locked)`는 운영 길에서 빈 클로저로만 불린다. 호출자는 `acquire_config_lock_with_grace`(1074) 한 곳이고 시그니처는 그대로다.
- **낮음 2 (`lib.rs` `_dup` 이름) — 고침 확인.** `dup`으로 바꿨다.
- 자체 점검 2차 절의 이웃 7 정정과 호출자 목록이 `git grep reclaim_stale_lock` 결과(1074, 2145·2148·2151, 2164·2171)와 맞는다.

## 확인한 것 (실행 결과)
읽기 사본에서 돌렸고, `CARGO_TARGET_DIR`은 스크래치 폴더다.
- `cargo test -p teamproxy-core --lib stale_lock_reclaim` → 2 passed
- `cargo test -p teamproxy-platform --lib private_lock` → 2 passed
- `cargo test -p teamproxy-testkit`(timing_lint 포함) → 모두 통과. diff에 새 sleep·timeout은 없다.
- `cargo clippy -p teamproxy-platform -p teamproxy-core --all-targets -- -D warnings` → 통과
- **고치기 전 꼴에서 새 시험이 실패하는지**: 읽기 사본의 config.rs:976 `self.file.unlock()`을 no-op로 잠깐 바꿔 돌렸다. 새 시험은 `config.rs:2170` 단언(두 번째 reclaim이 `Ok(false)`)에서 FAILED, 옛 시험은 ok였다. 돌린 뒤 `git checkout`으로 되돌렸고 `git diff --quiet bb80db3`로 확인했다. 원래 작업 트리는 건드리지 않았다.
- 다른 파일 잠금 자리(`git grep '\.try_lock()\|\.unlock()'`):
  - platform `PrivateFileLock`, `SingleInstanceGuard` 셋(linux·macos·windows)은 모두 명시 unlock한다.
  - testkit `daemon_port`는 잠금을 놓지 않는다.
  - account_manager의 `try_lock`은 파일 잠금이 아니다(Mutex).
  - 같은 원인이 남은 자리는 이제 없다.
- 하드 제약: JS·sh 등 파일 0개다. diff에 OS `cfg` 분기, 의존성 변경, 외부 망 사용이 없다.
- origin/main(d47a274, v2.0.39 판 올림)과 `git merge-tree`로 맞춰 봤다. 충돌이 없다.

## 운영 장면
- ① 이미 쌓인 상태: `<lock>-recover` 경로, 생성 옵션(create, truncate false), 형식이 그대로다. 옛 판이 남긴 recover 파일도 그대로 쓴다. 확인함(diff에 경로 변경 없음).
- ② 두 번째 실행: 같은 프로세스가 recover를 연달아 잡는 길이 바로 이번 수정의 대상이다. 새 시험과 옛 3연속 시험이 이 길을 덮는다. 확인함.
- ③ 순서 반대: 다른 핸들이 recover를 먼저 잡고 있으면 `WouldBlock` → `Ok(false)`가 되고, 호출자가 다시 시도한다. 이 길은 바뀌지 않았고 unlock도 하지 않는다. 확인함(코드 읽기).
- ④ 외부 서비스 가정: 없다. 실제 OS flock과 실제 fd 복제만 쓴다. 해당 없음.

## 지적
없음. 참고로, 파일 잠금 RAII가 platform `PrivateFileLock`과 core `RecoverLockGuard` 두 벌이다. 다만 recover 쪽은 잠금이 없는 FS에서도 진행해야 해서 `try_lock_private_file`(이때 Err를 돌려줌)로 바꿀 수 없다. 1차 보고서가 이미 짚은 이유라 지적하지 않는다.

```hc-findings
```
