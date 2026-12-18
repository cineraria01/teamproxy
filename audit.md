# 감사 atq9ia2-ag2oc1 — tp-defect-sweep-1219b @ `ea59780a1573f9fcb3bb6de898e68a75a1cd2913` (4차, 읽기 전용)

- 감사자: Claude Opus 5.5 (claude-opus-5-5). 시험과 빌드는 버리는 사본 `/Users/cineraria/.hctmp.noindex/Tk16nX/rc`(HEAD = ea59780)에서 돌렸다. 원래 작업 트리는 읽기만 했다. 원래 트리의 HEAD는 그대로 `ea59780`이고 `status`도 깨끗하다.
- 범위: 3차가 본 `b6bd2aa`부터 `ea59780`까지의 3커밋(`6b92248`·`447b671`·`ea59780`). 3차 지적 3건이 고쳐졌는지, 지휘의 3차 지시(`coord-notes.md` 마지막 항목 (1)~(3))를 지켰는지 대조했다. 나머지는 3차 보고서에서 이미 확인했으므로 짧게 봤다.
- 판정: **높음 0 · 중간 0 · 낮음 0**

## 돌려 본 것 (사본에서, 작업 트리는 바꾸지 않음)

| 명령 | 결과 |
|---|---|
| `cargo test -p teamproxy-platform` | 138 통과 · 0 실패 |
| `cargo test -p teamproxy-cli --test cli_integration -- uninstall install_reports` | 7 통과 · 0 실패 (`uninstall_purge_in_default_config_dir_preserves_global_shared_byok`, `install_reports_repaired_shared_byok_and_cumulative_uninstall_keeps_shared_and_cleans_self_link`, `uninstall_purge_preserves_external_shared_byok_from_env` 포함) |
| **고치기 전 코드로 새 시험 실행**: `git archive ea59780`를 임시 폴더에 풀고 `commands.rs`만 `b6bd2aa` 판으로 바꾼 뒤 같은 두 시험을 돌림 | 둘 다 **FAILED**: `cli_integration.rs:3364`(전역 BYOK 파일 삭제됨)와 `:2836`. 새 코드에서는 통과한다. 시험이 3차 중간 지적을 실제로 잡는다는 증거다. |
| `cargo check -p teamproxy-platform --tests --target x86_64-unknown-linux-gnu` / `x86_64-pc-windows-msvc` | 둘 다 통과 |
| `cargo clippy -p teamproxy-platform -p teamproxy-cli --all-targets -- -D warnings` | 경고 0 |
| 실제 `~/.config/teamproxy-byok.json` | 수정 시각이 `12월 9 16:36` 그대로다 |
| 남은 프로세스 | 내가 띄운 것 0개(`pgrep -fl "Tk16nX\|old.apwy"`의 출력이 비어 있음) |

플랫폼 시험 `terminate_verified_process_distinguishes_pid_reuse_from_unreadable_before_sigkill`은 옛 코드에서 돌려 보지 않았다. 확인기 꼴이 `Result<()>`에서 `ProcessIdentityCheck`로 바뀌어 옛 코드에서는 컴파일되지 않기 때문이다. 대신 코드로 따져 봤다. 옛 코드(`b6bd2aa`)는 재확인이 `Err`이면 무조건 `Ok(true)`를 돌려준다. 새 시험의 2번째 경우는 `unwrap_err()`를 기대하므로 옛 코드에서는 실패한다.

`.claude/herdr-verify.sh` 전체와 GUI 크레이트 시험은 지시대로 돌리지 않았다. 레인이 적은 숫자(1,413 통과)는 직접 재현하지 않았다.

## 3차 지적과 지휘 3차 지시의 처리 확인

- **3차 중간 / 지휘 (1) purge 때 공용 BYOK 삭제 → 통째로 뺌**(`6b92248`): 확인함.
  - `cmd_uninstall`을 `origin/main`(2.0.40)과 비교했다. 남은 차이는 링크 실패 수집(`link_failures`), 누적 제거 시 자체 링크 제거, `eprint_redacted`뿐이다. BYOK와 관련된 줄은 0줄이다.
  - `is_direct_child_of_dir`·`has_any_remaining_pool_config`·`sharedByokRemoved`가 코드에 0건 남았다. 시험 안의 「필드 없음」 단언 하나만 있다.
  - `install --config-dir`로 만든 사본도 지우지 않는다. 이것은 보고서 §5(398줄)에 「남는 사본」 한 줄로 적혀 있다.
  - 보고서 §6-4 #7(496줄)의 판정은 「고침 (`6b92248`) … 2.0.40 동작과 완전히 일치」로 사실대로 고쳐졌다.
  - 도움말(`commands.rs:660`)과 `docs/install/APP-INSTALL.md`에는 purge가 공용 BYOK를 지운다는 서술이 없다. 고칠 문서는 없다.
- **3차 낮음 1 / 지휘 (2) SIGKILL 직전 재확인에서 「읽지 못함」과 「PID 재사용」을 구분**(`447b671`): 확인함.
  - `check_process_identity_outcome`이 `Matched`·`Mismatched`·`Unreadable` 셋을 돌려준다(`lib.rs:1138-1196`). `into_result()`로 옛 `Result` 의미를 그대로 지킨다. 명령줄을 읽지 못한 경우도 전에는 `unwrap_or_default()` 때문에 불일치 `Err`였고, 지금은 `Unreadable`이 되어 역시 `Err`다. 첫 검사의 의미는 바뀌지 않았다.
  - SIGKILL 직전 동작(`macos.rs:739-751`, `linux.rs:620-632`)은 이렇다.
    - `Mismatched`면 `Ok(true)`를 돌려준다.
    - `Unreadable`이면 살아 있는지 다시 본다. 이미 죽었으면 `Ok(true)`, 살아 있으면 SIGKILL을 보내지 않고 `Err`를 돌려준다.
    - 지휘 지시 「읽지 못했으면 종료됨으로 보고하지 말고 오류로」에 맞는다.
  - 리눅스 좀비 경우도 봤다. 좀비는 `cmdline`이 비어 `Unreadable`이 된다. 하지만 `is_process_alive`가 `Z`/`X` 상태를 죽은 것으로 보므로(`linux.rs:499-502`) 오류가 아니라 `Ok(true)`가 된다.
  - Windows는 `verify_process_identity`가 `.into_result()`로 같은 규칙을 쓴다. 동작은 바뀌지 않았다.
  - 호출처는 `lifecycle.rs:273/280`(`SystemOps`) 두 곳이다. 둘 다 `anyhow::Result<bool>`를 그대로 위로 올린다.
  - 오류 문구 `start token mismatch` 등을 문자열로 비교하는 곳은 platform 밖에 없다(`git grep`).
- **3차 낮음 2 / 지휘 (3) `CLAUDE.md:41`**(`ea59780`): 확인함. 괄호 안이 `UPGRADE_DRAIN_TIMEOUT + TOKEN_SAVE_SHUTDOWN_WAIT` = 45s로 고쳐졌다. SIGKILL 직전 재확인 서술도 들어갔다. 바뀐 것은 이 한 줄뿐이다.
- **지휘 「다른 것은 건드리지 않는다」**: `b6bd2aa..ea59780`에서 바뀐 파일은 7개(CLAUDE.md, cli `commands.rs`·`cli_integration.rs`, platform `lib/linux/macos/windows.rs`)다. 모두 위 셋의 범위 안이다.
- **자체 점검(`tp-defect-sweep-1219b.precheck.md` §6)**: 적힌 커밋·자리·시험 이름·호출처 재확인이 위에서 확인한 사실과 맞다. 빠진 것도 찾지 못했다.

## 깔리는 순간의 운영 상태 (새 동작별)

- **purge 때 BYOK 삭제를 뺌**
  - ① 이미 쌓인 상태: 2.0.40과 같은 동작으로 돌아간 것이다. 이미 깔린 기계의 공용 키 파일은 그대로 남는다. 확인함(시험과 `cmd_uninstall` 대조).
  - ② 두 번째 실행: 반복 purge도 BYOK 파일을 건드리지 않는다(`install_reports_…_keeps_shared…`가 누적 두 번을 본다). 확인함.
  - ④ 외부 동작 가정: 없음.
- **SIGKILL 직전 Unreadable → Err**
  - ① 옛 판 서버를 새 판 CLI로 멈추거나 재시작하는 경우: 확인은 CLI 쪽에서만 한다. 그래서 서버의 판과 상관없이 새 규칙이 적용된다. 확인함.
  - ② 두 번째 실행: `Err`로 끝난 뒤 사용자가 다시 `restart`/`stop`을 해도 상태 파일을 바꾸지 않는다. 그래서 같은 검사부터 다시 시작한다. 확인함(코드 읽기, 상태를 쓰는 곳 없음).
  - ③ 순서가 반대일 때(재확인 순간에 대상이 이미 끝남): 살아 있는지 다시 보는 단계가 `Ok(true)`로 처리한다. 확인함.
  - ④ 외부 동작 가정: macOS `ps -o lstart=`/`command=`가 살아 있는 프로세스에 대해 실패하는 경우는 드물다. 그런 경우가 생겨도 잘못 「종료됨」으로 보고하지 않고 오류로 끝나는 안전한 쪽이다. 지적하지 않는다.

## 참고 (지적 아님)

- Windows `terminate_verified_process`에는 SIGKILL 직전 재확인이 없다. 이번 범위가 아니고, 2.0.40부터 그랬던 동작이라 세지 않았다.

```hc-findings
```
