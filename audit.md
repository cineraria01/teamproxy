# 감사 atq41m9-jdx6ms — tp-flaky-lockfile-test @ ca38b4f2d0705b4b8582ff6312302083ae9d6a5d (1차, 읽기 전용)

감사자: Claude Opus 5.5 (claude-opus-5-5) · mini-m4 · 읽기 사본 `~/.hctmp.noindex/NVYdJG/rc`(HEAD = ca38b4f)
범위: `git diff origin/main...ca38b4f` — `crates/teamproxy-platform/src/lib.rs`(+48/−?), `crates/teamproxy-core/src/gemini_mcp/ego.rs`(+9/−3)

## 요약
고친 내용은 맞다. `try_lock_private_file`이 `Drop`에서 `unlock()`하지 않는 `std::fs::File`을 돌려주던 것을 `PrivateFileLock`(Drop에서 `unlock()` 뒤 닫기)으로 바꿨다. fork에서 exec 사이의 창에 자식이 같은 open file description을 쥐고 있으면 `close()`만으로는 `flock`이 풀리지 않는데, 이 수정이 그 원인을 바로 없앤다. 다만 **같은 원인을 가진 이웃 자리 하나**(`config.rs` `reclaim_stale_lock`과 그 시험)를 자체 점검이 「즉시 실패 가정 없음」이라 잘못 판정하고 남겼다. 이것을 중간으로 잡는다.

## 확인한 것
- **원인이 사실인지**: 고치기 전 꼴과 고친 꼴을 표준 라이브러리만 쓴 단독 프로그램으로 돌렸다. 새 시험과 같은 순서다: 잠금 → `try_clone` → 원본 drop → 새 핸들로 `try_lock`.
  ```
  old(close only): second try_lock = false
  new(unlock+close): second try_lock = true
  ```
  복제된 fd가 하나라도 살아 있으면 close만으로는 잠금이 남는다. 그러니 새 회귀 시험 `private_lock_file_drop_unlocks_even_with_cloned_fd`의 같은 꼴은 고치기 전 코드에서 결정적으로 실패한다. 옛 반환 타입에는 `.file`이 없어 시험을 글자 그대로 옮길 수는 없었다. 그래서 같은 꼴을 단독 프로그램으로 확인했다(사본 `scratchpad/old.*/m.rs`, 작업 트리는 건드리지 않음).
- **바뀐 범위 시험**(읽기 사본, 따로 둔 `CARGO_TARGET_DIR`):
  - `cargo test -p teamproxy-platform private_lock`: 2 passed(새 시험, 원래 흔들리던 시험)
  - `cargo test -p teamproxy-core gemini_mcp::ego`: 22 passed
  - `cargo test -p teamproxy-core stale_lock_reclaim`: 1 passed
  - `cargo clippy -p teamproxy-platform -p teamproxy-core --all-targets -- -D warnings`: 통과
- **호출자**: `git grep try_lock_private_file|PrivateFileLock`으로 찾은 호출자는 platform 자체(`try_acquire_self_update_lock`, 시험 2), core `ego.rs`(`machine_turn`, `Fake::hold_machine_turn`, 시험 helper, `.is_some()` 단언)가 전부다. 모두 새 타입에 맞게 고쳤거나 그대로 맞는다. cli·gui 호출자는 없다. `SelfUpdateLockGuard`는 안쪽 `PrivateFileLock`에 맡겼고, 겹치던 Drop은 없앴다. 동작은 그대로다.
- **OS별**: Unix의 std `File::try_lock`/`unlock`은 `flock`이다. 그래서 macOS와 Linux 모두 open file description 단위로 잠기고, `LOCK_UN` 한 번으로 그 description의 잠금이 풀린다. Windows는 `LockFileEx`/`UnlockFile`이다. 핸들이 상속되지 않으니 명시 해제는 해가 없다.
- **하드 제약**: OS 분기를 새로 넣지 않았다. 의존성 변경, JS/sh 파일 추가, 외부 망 사용도 없다. 시험 helper는 `fresh_dir`(임시 경로)를 쓴다.
- **자체 점검 대조**: 원인, 재현 명령(`--test-threads=16` installer_ 시험과 함께 11회차 실패), 60회 반복 통과, 이웃 1–6·8은 사실과 맞다. 이웃 7은 아래 지적 1과 같이 틀렸다.
- **origin/main 이동**: main은 d47a274(v2.0.39 판 올림, `Cargo.toml`·`Cargo.lock`만)로 앞서 있다. 이 diff와 겹치는 파일은 없다.

## 운영 장면
- ① 이미 쌓인 상태: 잠금 파일 경로·형식·권한은 그대로다(`open_private_lock_file` 불변). 옛 판이 남긴 잠금 파일도 그대로 쓴다. 확인함(diff에 경로·생성 변경 없음).
- ② 두 번째 실행: 같은 프로세스 안에서 잠금을 다시 잡는 길이 이번 수정의 대상이다. 새 시험과 원래 시험이 다시 잡기를 덮는다. 확인함.
- ③ 순서 반대: 다른 프로세스나 핸들이 먼저 잡은 경우는 `WouldBlock`이면 `None`으로, 원래 시험 4417줄과 ego `another_process_holding_the_machine_turn…`가 덮는다. 확인함.
- ④ 외부 서비스 가정: 없다. 실제 OS 잠금과 실제 자식 프로세스만 쓴다. 해당 없음.

## 지적

### 1. 중간 — `crates/teamproxy-core/src/config.rs:994` `reclaim_stale_lock`이 같은 원인을 그대로 가짐(이웃 판정 틀림)
- **무엇이 틀렸나**: `reclaim_stale_lock`은 `<lock>-recover`에 `recover.try_lock()`을 걸고, 끝에서 `drop(recover)`로 닫기만 한다. 명시 `unlock()`이 없다. 이번 레인이 고친 것과 정확히 같은 꼴이다. teamproxy-core 시험 바이너리에는 자식 프로세스를 띄우는 자리가 10곳 있다(`git grep "Command::new\|\.spawn()" crates/teamproxy-core/src` = 10). 그래서 fork에서 exec 사이의 창에 이 drop이 걸리면 잠금이 남는다.
- **근거**:
  - 자체 점검 이웃 7은 「`WouldBlock` 시 호출자 재시도 루프로 복구되는 별도 경로 — 즉시 실패 가정 없음」이라고 적었다. 그런데 `config.rs:2115` 시험 `stale_lock_reclaim_never_removes_a_lock_that_changed_since_inspection`은 `reclaim_stale_lock`을 세 번 잇달아 부르고, 매번 `assert!(…unwrap())`로 `true`를 단언한다(2120·2123·2126줄). 앞 호출의 recover 잠금이 위 창 때문에 남으면 다음 호출은 `WouldBlock`으로 `Ok(false)`가 되고 단언이 실패한다. 이번에 고친 platform 시험과 같은 종류의 흔들림이다.
  - 위 단독 프로그램 출력 `old(close only) … false`가 이 꼴의 동작이다.
  - 운영 쪽(`acquire_config_lock`, 1049줄)은 `false`이면 20~50ms 뒤에 다시 시도하니 지연만 생긴다.
- **왜 중간인가**: 같은 문제를 다음에 또 따로 고치게 된다(「일하는 원칙」 4). 지시문 「작업 중 찾은 버그」와 자체 점검의 이웃 판정 규칙으로 보면 이 레인 범위 안이다. 고칠 몫은 한두 줄이다. 이번 감사에서 부하 재현은 하지 않았다(감사 규칙상 금지).
- **고치는 방향**: `drop(recover)` 앞에 `let _ = recover.unlock();`을 둔다. 잠금이 없는 파일 시스템 분기(`TryLockError::Error`)에서도 `unlock`은 해가 없다. 또는 recover 쪽도 `PrivateFileLock`처럼 해제하는 RAII로 감싼다. 다만 `try_lock_private_file`은 잠금이 없는 FS에서 `Err`를 돌려주는데 reclaim은 그때도 진행해야 하니, 그대로 갈아 끼울 수는 없다. 결정적 회귀 시험을 하나 더한다: recover 파일 fd를 `try_clone`으로 쥔 채 `reclaim_stale_lock`을 두 번 불러 둘 다 `true`인지 본다. 자체 점검 이웃 7도 바로잡는다.

### 2. 낮음 — `crates/teamproxy-platform/src/lib.rs:4447` 시험에서 `_dup`을 쓰고 명시 drop
- `_` 접두 바인딩을 `drop(_dup)`으로 다시 쓴다. 동작에는 문제가 없고 clippy 기본 설정도 통과한다. 하지만 「쓰지 않는 값」이라는 관례와 어긋난다. `dup`으로 이름을 바꾸면 된다. 나중에 고쳐도 된다.

```hc-findings
중간	crates/teamproxy-core/src/config.rs:994	reclaim_stale_lock가 같은 원인(drop만, unlock 없음)을 남겨 config 회수 시험이 같은 식으로 흔들릴 수 있음 — 이웃 판정 틀림
낮음	crates/teamproxy-platform/src/lib.rs:4447	새 시험이 _dup 바인딩을 다시 써서 명시 drop(이름 관례)
```
