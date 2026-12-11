# 감사 atpw5b3-rhzy0q — teamproxy-run-exec-handoff @ 61b8aa10d9b7ca56704170dadee34b78b0bdf3bd

- 감사자: Claude Opus 5.5 (claude-opus-5-5), 읽기 전용, hyeongsu-wsl
- 범위: `git diff origin/main...61b8aa1` (7파일, +207 −36) — `commands.rs`(run/resume 넘김), platform `hand_over_process`(lib·linux·macos·windows), 통합 시험 3건, CLAUDE.md 한 줄
- 판정: 높음 0 · 중간 0 · 낮음 1 — 착지해도 된다

## 자체 점검 대조
`teamproxy-run-exec-handoff.precheck.md`가 있고, 확인해 보니 적힌 내용이 사실이다.
- `run_child`·`run_pool_child`·`spawn_pool_cli`는 남은 곳이 없다. `cmd_run`을 부르는 곳은 `dispatch`의 407행(`run`)과 408행(`resume`) 둘뿐이다. 그래서 6풀 run/resume이 모두 `launch_pool_cli`를 지난다.
- 데몬 `spawn_server`(`teamproxy-server/src/lifecycle.rs:282`)는 setsid도 PDEATHSIG도 쓰지 않는다. stdin은 null, stdout/err는 로그 파일이다. 그래서 exec로 넘긴 뒤에도 앞과 똑같이 따로 사는 프로세스로 남는다.
- 시그널: run 경로에는 SignalWatcher·SIG_IGN·O_NONBLOCK 설정이 없다(`grep` 확인). 잡아 둔 시그널 처리기는 exec가 저절로 되돌리고, 시그널 마스크와 SIGPIPE는 Rust std가 되돌린다. std·mio가 여는 fd는 모두 CLOEXEC라 CLI 쪽으로 새지 않는다.
- exec 시점에 살아 있는 잠금 guard가 없다. `cmd_run` 안의 값은 `cfg`와 `DaemonOutcome` 임시값뿐이다.

## 확인한 것 (재현·출력)
1. **고치기 전과 뒤 비교** (가짜 claude, Anthropic 원격 모드, 임시 HOME):
   ```
   teamproxy 2.0.21: 띄운 pid=3391977 CLI pid=3391995 종료=7 env=[1|http://127.0.0.1:1|unset|--dangerously-skip-permissions --fake-flag|]
   teamproxy 2.0.22: 띄운 pid=3392016 CLI pid=3392016 종료=7 env=[1|http://127.0.0.1:1|unset|--dangerously-skip-permissions --fake-flag|]
   ```
   옛 판으로는 pid가 달라서 새 시험 `run_hands_its_process_over_to_the_pool_cli`의 pid 단언이 실패한다. 새 판(이 레인 빌드)에서는 같다. 종료 코드 7, `TEAMCLAUDE_SESSION_SUPERVISED=1`, `ANTHROPIC_BASE_URL`가 그대로 들어오고, `TEAMCLAUDE_CONFIG`는 지워진다.
   - 옛 판 자리에는 이 기계에 깔린 2.0.21을 썼다. origin/main(e970ce8)을 다시 빌드하는 것은 부하 때문에 하지 않았다(load 7). 2.0.21부터 e970ce8까지 run 경로는 `run_child` → `cmd.status()` 그대로다.
2. **exec 경로에서 없는 CLI 안내** (로컬 모드 codex, `TEAMCODEX_CODEX_BIN`=없는 파일, 이 레인 빌드):
   ```
   [teamcodex] 오류: OpenAI Codex CLI가 아직 설치되지 않았습니다. 'teamproxy cli install codex'로 설치할 수 있습니다.
   exit=1
   ```
   그다음 `stop --json`은 `{"pid":3391716,"pidTerminated":true,"stopped":true}`를 냈다. run이 띄운 데몬이 exec 실패 뒤에도 살아 있었고, 확인된 pid로 멈췄다는 뜻이다. 재현 포트는 모두 닫혔고, 띄운 프로세스는 남은 것이 없다.
3. 저장소 규칙: 스크립트 파일 0개. CLI 크레이트 diff에 `#[cfg]` 0개(시험은 `platform_name()`으로 실행 중에 분기). OS 분기는 platform의 `{linux,macos,windows}.rs`에만 있다.
4. Windows: `hand_over_process`는 옛 `run_child`와 같은 `cmd.status()`라 동작이 바뀌지 않는다.
5. 지시문 3번(넘기는 길과 기다리는 길을 이름으로 구분, exec 전 flush): `PoolCliLaunch::{HandOver, WaitBesideRelay}`로 나눴고, Codex/Agy/Grok(·Gateway) 원격 중계 경로는 `WaitBesideRelay`다. flush는 platform `hand_over_process`가 한다. 지시문대로다.

## 운영 상태 점검
- ① 이미 쌓인 상태 — 확인함. 깔리기 전에 띄운 세션은 옛 `teamproxy run` 프로세스 밑에서 계속 돈다. 이 고침은 깔린 뒤 새로 띄운 세션만 지킨다. 그다음 업데이트 때 옛 세션을 지키는 일은 suya-apps 레인 몫이다(지시문 원인 1). 데몬이 이미 떠 있으면 `probe_running_server`가 그 포트를 그대로 쓰고 넘긴다.
- ② 두 번째 실행 — 확인함. 두 번째 run은 데몬을 찾아 같은 `HandOver`로 간다. 데몬이 CLI의 자식으로 남는 것은 옛 판에서도 같았다(그때는 `teamproxy run`의 자식). 어느 쪽도 데몬을 회수(reap)하지 않으니 바뀐 것이 없다. 리눅스 `is_process_alive`는 좀비(Z)를 죽은 것으로 본다.
- ③ 순서가 반대일 때 — 확인함. 세션 중 데몬 업그레이드가 일어나도 데몬이 스스로 다시 띄운다(`TEAMPROXY_DAEMON_CHILD`). run 쪽 프로세스와는 상관이 없어 이 변경의 영향을 받지 않는다.
- ④ 바깥 가정 — 확인함. exec 의미(pid·TTY·종료 코드 유지)를 이 리눅스 워커에서 실제 바이너리로 봤다. macOS 코드는 리눅스와 같은 `CommandExt::exec`이고, 새 시험은 유닉스 공통이라 macOS 착지 검증에서도 돈다. 이 기계의 herdr 도구(hc-sweep·hc-lane·herdr-core) 바이너리에는 `teamclaude`/`teamproxy` 프로세스 이름에 기대는 문자열이 없다.

## 지적

### 낮음 — `crates/teamproxy-cli/src/commands.rs:1560` exec 실패를 설치 안내로 바꾸는 길을 시험이 덮지 않는다
- 무엇이 틀렸나: 새 시험 `run_without_the_pool_cli_prints_the_install_hint`는 `TEAMCLAUDE_CLAUDE_BIN`을 없는 파일로 둔다. 그러면 `resolve_claude_bin`(1480행)의 `is_file` 검사에서 먼저 막혀 exec까지 가지 않는다. 자체 점검에도 고치기 전에 이미 통과한 2건 가운데 하나로 나온다. 그래서 `launch_pool_cli`가 `hand_over_process`의 `NotFound`를 `missing_pool_cli_error`로 바꾸는 길(Codex·Agy·Grok·Cursor 로컬 모드 run)을 덮는 시험이 없다. 예전 그 길은 `run_pool_child`였고, 지금은 exec 경로라는 새 길이다.
- 근거: 위 「확인한 것」 2에서 실제 바이너리로 재현하니 동작은 맞다.
- 고치는 방향: 로컬 모드(`local_server_config` + `ServerGuard`)에서 `TEAMCODEX_CODEX_BIN`이나 `TEAMAGY_AGY_BIN`을 없는 파일로 두고 run을 돌리는 시험을 하나 더한다. 종료 1과 「아직 설치되지 않았습니다 … cli install」을 확인한다. 나중에 고쳐도 된다.

```hc-findings
낮음	crates/teamproxy-cli/src/commands.rs:1560	exec 경로의 NotFound→설치 안내 대응을 시험이 덮지 않음(새 시험은 resolve_claude_bin에서 먼저 걸림)
```
