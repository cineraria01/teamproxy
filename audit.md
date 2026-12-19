# 감사 보고서 — tp-windows-cmd-upgrade-env-1219 (차수 atq9wjr-42aq2d · 2차)

- **대상 커밋**: `3ee27a2503122f1595a7369f211ed57ac2c139c3` (`origin/main` `ea885fb` 대비 6커밋 · 1차 감사 `5b389c7` 이후 4커밋: `58abfb5`, `cb40cea`, `b99750d`, `3ee27a2`)
- **판정 요약**: **높음 0 · 중간 0 · 낮음 0** (감사 통과 — 1차 지적 4건 및 지휘 지시 전량 해소 확인)

---

## 1. 1차 감사 지적(중간 3 · 낮음 1) 및 지휘 지시(`coord-notes.md`) 반영 확인

지휘 지시 기준(넷 다 수정 · 지적 하나에 커밋 하나 · 실패하는 시험 먼저 · 기존 단언 불변 · 지적 1·3 hyeongsu 실기 재검증 · 범위 확장 금지)이 모두 지켜졌음을 확인했다.

1. **[해소 확인 — 1차 중간 1] `service_env_value`의 `TEAMCLAUDE_CONFIG` `%VAR%` 펼침 (`3ee27a2`)**
   - `crates/teamproxy-platform/src/windows.rs:191-196`의 `service_env_value`가 `windows_render::cmd_path_value(..., &OsCmdHost)`(`cmd_set_value_raw` → `expand_batch_text` → `is_windows_absolute`)를 호출하도록 수정됐다.
   - `service_env_value`의 유일한 호출자는 `teamproxy_platform::service_config_path`(`SERVICE_CONFIG_ENV = "TEAMCLAUDE_CONFIG"`)이며, 그 결과를 받는 `lifecycle.rs`(`plan_restart`/`stop`), `commands.rs`(`uninstall`), `doctor.rs`(`gather_pool`) 네 곳 모두 `service_owns_config`의 동일 규칙으로 연결된다.
   - 옛 JS 설치기(`%USERPROFILE%\.config\teamcodex.json`)는 실제 사용자 경로로 펼쳐져 `owns_config == true` → `RestartPlan::Service`로 진입하고, v2.0.41이 이중 이스케이프한 `%%USERPROFILE%%\.config\…`는 `cmd.exe`에서 상대 문자열 `%USERPROFILE%\…`로 남으므로 `None`(기본 설정 소유)으로 판정되어 역시 `RestartPlan::Service`로 진입한다. 현대 `render_server_cmd`가 이스케이프한 리터럴 `%` 경로(`C:\Users\홍길동\100%\%TEMP%\teamcodex.json`)도 정확히 왕복 복원된다(`service_config_path_value_is_expanded_like_cmd_and_only_absolute_paths_count`).
   - hyeongsu 2차 실기 장면 1·3에서 고치기 전 빌드(`"plan":"daemon"`, `.cmd` 미교체) 대비 고친 빌드(`"plan":"service"`, 감독 루프 교체·기동) 전환이 실증됐다.

2. **[해소 확인 — 1차 중간 2] `doctor::check_service`의 `installed` · `owns_config` 조건 적용 (`58abfb5`)**
   - `crates/teamproxy-cli/src/doctor.rs:334`를 `if let (Some(_), true, Some(problem)) = (installed, f.owns_config, &f.definition_problem)`으로 고쳐, 작업 스케줄러에 등록되어 있고 현재 점검 중인 설정을 소유한 서비스만 `Level::Error`로 보고한다.
   - 미등록 작업의 고아 `{label}-server.cmd`(`Level::Info`, `"등록되어 있지 않습니다"`) 및 `doctor --config-dir <외부폴더>`(`Level::Info`, `"다른 설정 파일을 씁니다"`)에서 오류가 나지 않음을 단위 시험(`a_service_definition_that_cannot_start_the_server_is_an_error_with_the_install_fix`)으로 검증했고, 고치기 전 `5b389c7` 코드에서 해당 단언이 `left: Error, right: Info`로 실제 실패함을 격리 사본에서 재현 확인했다.

3. **[해소 확인 — 1차 중간 3] `Leave` 시 상대 경로 `%LOCALAPPDATA%\…` 로그 폴더 생성 차단 (`b99750d`)**
   - `crates/teamproxy-platform/src/windows_render.rs:212-234`에 크로스-OS 문자열 판별 함수 `is_windows_absolute`(`C:\…`, `C:/…`, UNC `\\…`)와 `cmd_path_value`를 도입해 `resolve_handover_log_path`가 유효한 Windows 절대 경로만 채택하고, `BROKEN_2041`의 `%LOCALAPPDATA%\…`나 `%UNSET%\…`(`"\x.log"`) 같은 비절대 경로는 설정의 절대 경로 `fallback`(`config.log_path`)으로 떨어지게 고쳤다(기존 단언 3종 보존).
   - 동시에 `cmd_can_start`에도 `is_windows_absolute` 조건을 추가해 현재 폴더 기준 상대 경로 실행 파일이 우연히 존재하더라도 통과하지 못하게 막았다.
   - 고치기 전 `5b389c7` 코드에서 새 단언이 `log_upgrade_failure:teamcodex:%LOCALAPPDATA%\teamproxy\logs\teamcodex.log:...`로 실제 실패함을 격리 사본에서 재현 확인했으며, hyeongsu 2차 실기 장면 5에서도 `RelativeLogFolderCreatedUnderCwd`가 `True` → `False`로 바뀜이 확인됐다.

4. **[해소 확인 — 1차 낮음 1] `CHW2372_CLAUDE` 실측 표본 추가 및 진단 문구 한국어 통일 (`cb40cea`)**
   - `windows_render.rs:1915, 1956`에 `CHW2372_CLAUDE` 상수를 추가했으며, `~/.local/state/tp-deploy-2041/chw2372/teamclaude-server.cmd`(LF 줄바꿈·끝 줄바꿈 없음)와 바이트 단위로 일치함을 확인했다.
   - `windows.rs:380-384`의 `service_definition_problem` 진단 문구 2종이 한국어로 통일됐다.

---

## 2. 자체 점검 · 시험 · 하드 제약 검증

- **자체 점검(`tp-windows-cmd-upgrade-env-1219.precheck.md`)**: 1차 점검 아래에 2차 반영 표(`HEAD 3ee27a2503122f1595a7369f211ed57ac2c139c3`), 호출자 재확인, 지휘 지시와 기존 단언 간 선택 근거, 2차 실기 요약이 사실대로 기록돼 있다.
- **바뀐 범위 시험 및 3-OS 검사 결과**:
  - `cargo test -p teamproxy-platform` (159 passed), `cargo test -p teamproxy-cli doctor::` (13 passed), `cargo test -p teamproxy-cli hand_over` (4 passed), `cargo test -p teamproxy-server lifecycle::` (34 passed), `cargo test -p teamproxy-testkit` (7 + `timing_lint` 5 passed) 모두 통과.
  - 호스트 `cargo clippy -p teamproxy-platform -p teamproxy-server -p teamproxy-cli --all-targets -- -D warnings`, Windows 타겟 `cargo clippy ... --target x86_64-pc-windows-msvc -- -D warnings`, Linux 타겟 `cargo check ... --target x86_64-unknown-linux-gnu` 모두 경고·오류 0.
  - 하드 제약: 레거시 스크립트 파일 수 `0`, `teamproxy-platform` 밖 `#[cfg(target_os|unix|windows)]` `0`, diff 내 `#[ignore]`·`#[allow(...)]`·`TODO` `0`.

---

## 3. 운영 상태 4항목 점검 (깔리는 순간의 상태)

- **① 깔리는 순간 이미 쌓여 있는 상태에 처음 돌 때**: 확인함 — 저장소 이력 단발 7꼴(`JS_*` 3꼴, `RUST_200`~`RUST_2040_VERBATIM` 4꼴), chw2372 실측 3꼴(`CHW2372_CODEX`·`AGY`·`CLAUDE`), 깨진 2.0.41 감독 루프(`%%LOCALAPPDATA%%`·`%%USERPROFILE%%`), 미등록 고아 `.cmd`, 외부 `--config-dir` 설정 모두 단위 시험 및 hyeongsu 실기 장면 1·3·4·5로 정상 전환·진단 확인.
- **② 같은 길이 두 번째 돌 때**: 확인함 — 전환 완료된 감독 `.cmd`에서 두 번째 `restart` 및 `handover_server_cmd`는 `ServerCmdPlan::Leave(None)`으로 파일 재기록·경고 로그 없이 기동만 수행(`every_historic_one_shot_or_broken_cmd_is_replaced_by_the_rendered_config`, `service_restart_upgrades_legacy_cmd_waits_out_of_running_and_starts`).
- **③ 순서가 반대일 때**: 확인함 — 분리 헬퍼가 먼저 교체한 뒤 `restart`가 돌면 `Leave(None)`으로 재시작만 수행하며, 전환 중 `stop`/`restart` 진입 시 `stop_windows_service_with`가 전후로 `.{label}-server.cmd.next-<pid>` 취소 토큰을 지워 헬퍼가 `Stop-TaskTree` 후 종료함(W1 경합은 원 지시문대로 범위 제외).
- **④ 외부 서비스·OS 도구(`cmd.exe`, 작업 스케줄러)의 실제 동작을 가정한 곳**: 확인함 — 배치 `%VAR%`·`%%`·미정의 변수·`%1` 전개(`expand_batch_text`), 절대 경로 판별(`is_windows_absolute`), `\\?\` verbatim 실행 불가(`cmd_can_start`) 모두 Windows `cmd.exe` 명세 및 hyeongsu 실기 장면 1~5 실측 출력에 근거함.

```hc-findings
```
