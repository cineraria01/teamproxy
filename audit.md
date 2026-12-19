# 감사 atq9nag-76km5p — tp-windows-supervision-1219 @ 93ff89c9058ae5bf676070dd8260a6fe310c8b3c (2차, 읽기 전용)

- 감사자: Claude Opus 5.5 (claude-opus-5-5), pro-m5max, 버리는 사본 `/Users/cineraria/.hctmp.noindex/srHOIp/rc`(HEAD = 93ff89c)
- 범위: `git diff f2d761d..93ff89c`. 커밋 6개(`890f587`·`0bb18d5`·`9a9ff41`·`01fd72a`·`e081c69`·`93ff89c`), 5개 파일 +569/−113. 1차에서 본 곳(`9fd951b`·`f2d761d`)은 짧게만 다시 봤다.
- 읽은 것: 1차 보고서 `audit-atq9l69-ki2p0l.md`, 지휘 지시 `coord-notes.md`, 자체 점검(2차 절), 레인 보고서(장면 1-B·3-B·4·⑤), diff 전체, 바뀐 함수의 호출자(`cmd_server`·`upgrade_watcher_parts`·`start_proxy_server`·`launch_local_server`의 `RestartPlan::Service` 분기·`stop_local_server_with`)

## 판정 요약

높음 0 · 중간 0 · 낮음 2. 1차 중간 1건과 낮음 5건이 모두 반영됐다. 지휘 지시 (1)~(3)도 지켜졌다. 실기 장면 1-B와 3-B의 출력이 보고서에 붙어 있고, 단위 시험이 새로 생긴 `restart_windows_service_with`를 고정한다. 남은 것은 이번 차수가 새로 연 좁은 길 둘이다. 착지를 막을 결함은 아니다.

## 돌려 본 것 (작업 트리는 건드리지 않음)

| 확인 | 결과 |
|---|---|
| `cargo test -p teamproxy-platform -p teamproxy-server --lib` | 150 / 155 통과, 0 실패 |
| `cargo test -p teamproxy-cli -- hand_over real_lifecycle` | 5 통과(`real_lifecycle_invocations_are_never_refused`·`hand_over_restart_service_delegates…` 포함) |
| `cargo clippy -p teamproxy-platform -p teamproxy-server --target x86_64-pc-windows-msvc -- -D warnings` | 경고 0 |
| `cargo check -p teamproxy-gui` | 통과(`backend.rs`의 `service_config_for` 호출 자리) |
| 변형 시험: `restart_windows_service_with`의 `runner.write_cmd(..)?`를 `let _ = …`(1차 때 동작)으로 되돌림 | `service_restart_upgrades_legacy_cmd_waits_out_of_running_and_starts` **실패**(1938줄 단언). 사본에서 Edit로 바꾼 뒤 `git checkout --`로 되돌렸고 `git status --short`는 비어 있다 |
| 남은 프로세스 | 내가 띄운 cargo·시험 프로세스 없음 |

## 1차 지적이 고쳐졌는지

| 1차 지적 | 고친 커밋 | 확인 |
|---|---|---|
| 중간: `service_restart`·Running 위 재설치가 실기에서 돌지 않음 | `93ff89c` | 순수 실행기(`WindowsRestartRunner`)를 뽑아 순서·2회차 멱등·쓰기 실패 전파를 시험으로 고정했다. 변형 시험으로 확인함. 레인 보고서 장면 3-B: `RestartElapsedMs=8035`, `plan="service"`, 새 PID, `Supervision=supervisor`, 디스크 `.cmd`가 감독 루프로 바뀜. 장면 1-B: `ServerCount=1`, `BackoffSleepCount=0`. 앞 다섯 장면도 최종 실행 파일로 다시 돌렸다는 출력이 있다. 지휘 지시 (1) 충족 |
| 낮음: 헬퍼 실패가 흔적을 남기지 않음 | `01fd72a` | `.cmd`의 `LOG`(없으면 `fallback.log_path`)에 `[upgrade-handover] ERROR: … (cmd_swapped=…, state=…)`를 UTF-8로 덧붙인다. 경로의 작은따옴표는 `ps_literal`로 이스케이프된다(시험). `LOG`는 `render_server_cmd`가 글자 그대로의 경로로 쓰므로 PowerShell 쪽에서 `%VAR%`를 펼 일이 없다 |
| 낮음: 물러남이 PATH의 `powershell`에 기댐 | `9a9ff41` | `%SystemRoot%` → `%WINDIR%` → `powershell.exe` 순서이고 상수 하나(`WINDOWS_POWERSHELL_REL_PATH`)를 `system_powershell_exe`와 함께 쓴다. 갈래마다 `PING.EXE -n 61` 폴백(60초)이 붙는다. 실기 장면 5가 절대 경로 PowerShell 프로세스를 실측했다 |
| 낮음: 시작 때 CIM 조회 두 번 | `0bb18d5` | `OnceLock` 캐시로 프로세스당 한 번만 조회한다. 첫 조회는 아직 `async fn cmd_server`의 맨 앞(`upgrade_watcher_parts`)에서 동기로 돈다. 하지만 시작할 때 한 번뿐이고 그 시점에는 다른 작업이 없어 문제 삼지 않는다. 일시적으로 실패한 조회(`None`)도 캐시되지만, 1차 때도 그 결과로 판정했으므로 회귀는 아니다 |
| 낮음: 헬퍼가 도는 사이의 `stop`을 `/Run`이 되살림 | `e081c69` | 창의 대부분(대기·교체·`/Run` 직전)은 닫혔다. `/Run` 직후 경합 갈래만 남았다 → 아래 낮음 ① |
| 낮음: `ServiceConfig` 규칙 중복 | `890f587` | `service_config_for` 하나를 CLI install·GUI install·전환 폴백 세 곳이 부른다. 내용은 1차 때와 같고 시험 `service_config_for_populates_canonical_args_env_and_log_path`가 있다 |

## 지적

### [낮음] ① 헬퍼가 `/Run` 직후 `stop`을 알아채면 `schtasks /End`만 부른다. 이 코드의 주석대로라면 `/End`는 cmd 감독 루프와 서버를 남긴다. "멈춤이 이긴다"를 실기로 본 장면도 없다
- 파일: `crates/teamproxy-platform/src/windows_render.rs:874`(취소 갈래), `crates/teamproxy-platform/src/windows.rs:292,295`(토큰 지우기)
- 무엇이 틀렸나:
  - 같은 파일 915~916줄 주석은 `/End`에 대해 이렇게 적는다. 「`wscript.exe` exits on `/End`, while the child `cmd.exe` supervisor loop and server process survive」. 그래서 `stop_windows_service_with`는 `/End` 뒤에 살아남은 PID를 따로 죽인다. 헬퍼도 첫 단계(817줄)에서는 `/End` 다음에 모은 PID를 `Stop-Process`로 죽인다. 그런데 새로 넣은 취소 갈래는 `/End`만 부르고 끝난다.
  - 그러면 이런 순서가 가능하다. 헬퍼가 `/Run` 직전에 토큰을 확인한다(있음). 그 사이 사용자 `stop`이 토큰을 지우고, PID를 모으고, `/End`한 뒤 성공을 돌려준다. 그다음 헬퍼의 `/Run`이 새 wscript→cmd→서버 트리를 띄운다. 이 트리는 `stop`이 모은 PID에 없다. 300ms 뒤 헬퍼는 토큰이 없는 것을 보고 `/End`만 한다. 결과적으로 작업은 Ready인데 감독 루프와 서버는 살아 있고 포트도 잡혀 있다.
  - 창은 헬퍼의 「토큰 확인 → `Get-ScheduledTask` → `/Run`」 사이 수백 ms와 `stop`의 PID 수집 시점이 겹칠 때뿐이라 낮음이다.
  - 시험도 이 동작을 고정하지 못한다. `service_stop_removes_staged_handover_tokens_and_cancels_helper_run`은 스크립트 글자와 `remove_staged_handover_files_in_dir`만 본다. `service_stop`(windows.rs)이 그 함수를 부르는 배선은 어느 시험도 덮지 않아서, 두 호출을 지워도 모든 시험이 통과한다.
  - 레인 보고 ④ 277줄은 「분리 헬퍼 전환 도중의 `stop` 포함 … (장면 4)」라고 적었다. 하지만 장면 4는 헬퍼가 없는 평범한 `stop`이다. ⑤ 「못 한 것: 없음」도 이 점에서 사실과 다르다. 다만 지휘 지시는 「순수 시험 또는 실기 장면」이었으므로 지시 위반으로 보지는 않는다.
- 고치는 방향: 취소 갈래에서 `/End` 뒤에 헬퍼가 이미 가진 BFS 수집(첫 단계와 같은 `$cmdMatch`·`$vbs` 기준, `$PID` 제외) → `Stop-Process`를 한 번 더 돈다. 아니면 레인 보고에서 장면 4의 「헬퍼 도중 stop 포함」 문구를 빼고 알려진 창으로 적는다.

### [낮음] ② 이번 차수부터 `.cmd` 교체가 실패하면 서버를 아예 다시 띄우지 않는다(1차 판은 옛 `.cmd`로라도 다시 띄웠다)
- 파일: `crates/teamproxy-platform/src/windows_render.rs:860`(`if ($swapped)`), `crates/teamproxy-platform/src/windows_render.rs:960`(`runner.write_cmd(..)?`)
- 무엇이 틀렸나:
  - **헬퍼**: f2d761d의 헬퍼는 `Move-Item`이 8번 실패해도 `/Run` 루프를 돌았다. 그래서 새 실행 파일이 옛 단발 `.cmd` 아래에서 떴다. 감독은 없어도 풀은 살아 있었고, 다음 판 업데이트 때 다시 전환됐다(실기 장면 3이 이 길로 동작함을 보였다). 이제는 `$swapped`가 거짓이면 `/Run`을 건너뛰고 오류 줄만 남긴다. 그러면 백신이 잠그는 등으로 교체가 끝내 실패했을 때 풀이 다음 로그온이나 사용자 조치까지 내려가 있다. 1차 낮음 지적(「서버가 내려간 채 남음」)은 흔적을 남기라는 것이었는데, 이 고침은 흔적을 남기는 대신 내려가는 길을 새로 넓혔다.
  - **수동 `restart`**: 쓰기 실패를 전파하므로, 사용자가 `restart`를 누르면 서버가 멈춘 채 「OS 서비스 재시작 실패」로 끝난다(`lifecycle.rs:1044`). 사용자에게 오류가 보이므로 헬퍼보다는 가볍다.
  - `write_atomic_file`과 헬퍼 모두 재시도가 있어 드물므로 낮음이다.
- 고치는 방향: 교체가 실패하면 오류 줄을 남긴 뒤 옛 `.cmd`로라도 `/Run`(`restart`는 `start`)하고, 경고를 반환하거나 로그에 남긴다. 시험의 `fail_write` 기대값도 이에 맞춘다.

## 확인함 (지적 없음)

- **토큰 이름 판정**: `is_staged_handover_file_name`은 대소문자 무시 접두사와 숫자 PID(+선택 `.swap`)만 받는다. 본 `.cmd`·다른 풀 토큰·빈 PID는 지우지 않는다. 실제 임시 폴더로 시험했다. `service_stop`은 멈추기 전과 뒤에 두 번 지운다. 그래서 멈추는 동안 죽은 서버가 직전에 남긴 토큰도 치운다.
- **헬퍼 교체 순서**: `Copy-Item staged → .swap` → `Move-Item .swap → dest`이므로 토큰이 `/Run` 끝까지 남는다. 한 번 실패해도 다음 시도에 `-Force`로 덮는다. `dest`가 없거나(제거됨) 작업이 꺼져 있으면 조용히 나간다.
- **물러남 줄**: 괄호 블록 안에 `)`가 없고, `%SystemRoot%`는 블록을 해석할 때 펴진다. 실기의 `.cmd`(보고서 206~226줄)가 렌더된 꼴과 같다.
- **`service_config_for`**: 세 호출자의 인자·env·로그 경로가 1차 때 각자 쓰던 내용과 같다. `commands.rs`에서 `server_log_path` import가 빠졌지만 빌드가 통과하므로 다른 사용처가 없다.
- **CLAUDE.md·고정 제약**: 이번 차수는 CLAUDE.md를 바꾸지 않았다. `windows.rs` 설명 줄과 어긋나는 내용은 없다(토큰 취소는 세부라서 빠져 있어도 된다). 플랫폼 밖 `cfg(`, 스크립트 파일, TLS 의존은 늘지 않았다.

### 깔리는 순간의 운영 상태
- ① **이미 쌓인 상태**: 1차 판(f2d761d)이 남긴 `.{label}-server.cmd.next-<pid>` 토큰은 다음 `stop`·`install`·`restart` 때 `service_stop`이 지운다. 이미 설치된 기계의 옛 `.cmd`는 장면 3-B(수동 `restart`)와 장면 3(무인 전환)이 실측했다. 확인함.
- ② **두 번째 실행**: 이미 감독 루프인 `.cmd`에 `restart`하면 `write_cmd`를 건너뛴다(시험). 감독 루프 아래 업데이트는 `ExitForSupervisor` 길이다(장면 2). 확인함.
- ③ **순서 반대**: 헬퍼 도중의 `stop` → 낮음 ①. 교체 실패 뒤의 상태 → 낮음 ②.
- ④ **외부 동작 가정**: 「`/End`는 cmd·서버를 남긴다」는 이 코드의 주석과 실기 장면 3이 근거다. 바로 이 가정 때문에 낮음 ①의 취소 갈래가 모자란다. `Get-ScheduledTask … .Settings.Enabled`는 1차 자체 점검 §3에서 실측한 불리언 꼴과 같다.

```hc-findings
낮음	crates/teamproxy-platform/src/windows_render.rs:874	헬퍼의 /Run 직후 취소 갈래가 /End만 불러 cmd 감독 루프·서버가 살아남을 수 있음 — stop 배선 무시험, 보고서의 장면 4 근거 과장
낮음	crates/teamproxy-platform/src/windows_render.rs:860	.cmd 교체·쓰기 실패 시 이번 차수부터 /Run·start를 건너뛰어 풀이 내려간 채 남음(1차 판은 옛 .cmd로 다시 띄움)
```
