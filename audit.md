# 감사 atpw69n-i3wk0z — teamproxy-run-exec-notfound-test @hyeongsu-wsl (f353419d221b885702d012764df82e5b952a192d)

감사자 모델·effort: claude-opus-5-5 · high. 읽기 전용 — 시험·돌연변이는 버리는 사본(`$HC_LANE_READ_COPY`)과 `mktemp -d` 빌드 폴더에서만 했고, 원래 작업 트리는 건드리지 않았다.

## 범위
- `git diff origin/main...f353419` = `crates/teamproxy-cli/tests/cli_integration.rs` +32줄. 시험 `run_in_local_mode_turns_a_missing_pool_cli_at_hand_over_into_the_install_hint` 하나만 더했다. 코드 동작 변경은 없다(지시문 3 「시험 파일만」 지킴).

## 자체 점검 대조
- `~/.local/share/hc-fill/reports/teamproxy-run-exec-notfound-test.precheck.md` 있음. 적힌 내용이 사실이다.
  - 호출 경로 `cmd_run`(로컬) → `run_pool_cli(…, HandOver)` → `launch_pool_cli`(commands.rs:1551) → `hand_over_process` NotFound → `missing_pool_cli_error`(commands.rs:1500): 코드로 확인했다. Codex는 `resolve_codex_cli_bin`이 env 경로를 존재 검사 없이 돌려주므로(cli_tools.rs:290 「env override (returned even when missing)」) exec까지 간다.
  - 돌연변이 출력 `[teamcodex] 오류: No such file or directory (os error 2)`: 감사에서 다시 돌려 같은 글을 얻었다(아래).
  - Agy·Grok·Cursor도 같은 분기(commands.rs:1560)를 지나므로 시험 하나로 충분하다는 판단에 동의한다.

## 돌려 본 것 (결과)
1. 원래 커밋: `cargo test -p teamproxy-cli --test cli_integration run_in_local_mode` →
   `run_in_local_mode_turns_a_missing_pool_cli_at_hand_over_into_the_install_hint ... ok`, `run_in_local_mode_hands_over_and_the_started_daemon_outlives_the_cli ... ok`, `2 passed; 0 failed`.
2. 돌연변이(사본에서 commands.rs:1560–1562 NotFound 분기 3줄 제거) → 새 시험 `FAILED`, `panicked at cli_integration.rs:2211` (종료 코드 단언), `stderr: [teamcodex] 오류: No such file or directory (os error 2)`. 되돌린 뒤 `git status --short` 비어 있음. 시험이 그 길을 실제로 지난다.
3. `cargo clippy -p teamproxy-cli --tests -- -D warnings` → 경고 0.
4. 순수 Rust 규칙: `git ls-files '*.js' … ':!.claude/herdr-verify.sh' | wc -l` → 0.
5. 띄운 프로세스: 시험 뒤 `pgrep -af "teamproxy|cli_integration"`에 시험이 띄운 데몬·시험 바이너리 없음(`ServerGuard` drop의 `stop --config teamcodex.json`이 데몬을 끝냄 — Codex는 dedicated 풀이 아니라 `pool_config_mismatch`에 걸리지 않음, config.rs:220).

## 시험 품질
- 서버가 떴는지(`read_server_state(...).is_some()`)를 먼저 단언해, `resolve_*`나 서버 시작 단계에서 막혀 우연히 통과하는 경우를 배제한다. 종료 코드 1·「아직 설치되지 않았습니다」·「cli install」·`teamproxy cli install codex`를 모두 본다.
- 외부 네트워크 없음: `upstream`은 닫힌 루프백 포트, `allowNoAccounts`로 계정 없이 뜬다. `isolated_cli_command`가 PATH를 빈 폴더로 두고 다른 `*_BIN` 변수를 지운 뒤 `TEAMCODEX_CODEX_BIN`만 다시 넣는다.

## 운영 장면
- ① 쌓인 상태: 해당 없음 — 시험만 더함, 운영 동작 변경 없음. 시험은 새 tempdir에서 시작한다.
- ② 두 번째 실행: 확인함 — 시험마다 새 tempdir·새 포트이고 guard가 데몬을 끝내 다음 실행에 남는 것이 없다(시험 뒤 pgrep 0건).
- ③ 순서 반대: 해당 없음 — 병합기·대기열 순서와 무관한 시험 추가.
- ④ 외부 서비스 가정: 확인함 — 바깥 가정은 「없는 경로를 exec하면 ENOENT」 하나이고, 돌연변이 실행의 실제 출력 `os error 2`로 확인했다.

## 지적
없음.

```hc-findings
```
