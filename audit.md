# 감사 보고서: teamproxy-updater-land (`b55c244aa79e4b58628d876519f80d5d04639489`)

- 감사 대상: `teamproxy-updater-land` (`origin/main...b55c244aa79e4b58628d876519f80d5d04639489`, 14개 파일 `+2629/-820`)
- 차수: 1차 (`atptg56-zlibld`, 읽기 전용)
- 판정 요약: **높음 0 · 중간 0 · 낮음 2** (착지 가능)

## 1. 자체 점검(`teamproxy-updater-land.precheck.md`) 확인
- `~/.local/share/hc-fill/reports/teamproxy-updater-land.precheck.md` 존재 및 HEAD(`b55c244aa79e4b58628d876519f80d5d04639489`) 일치 확인.
- 자체 점검에 적힌 테스트 통과·하드 제약 3종·이웃 호출자 대조·`b55c244`의 `installer_runs_in_its_own_session_without_a_terminal` 경쟁 조건 수정(「작업 중 발견해 함께 고침」 명시) 모두 실제 코드 및 시험 결과와 일치함.

## 2. 범위·완료 조건·하드 제약 및 시험 검증 결과
- 원 지시문 변경 파일 범위(14개) 및 요구사항(M1~M6, L1~L7, L10, L13, L15~L17) 전부 반영 확인.
- 하드 제약 직접 검증:
  - 레거시 JS/TS/Py/Sh/Cmd 파일(`git ls-files ... ':!.claude/herdr-verify.sh'`): **0개**.
  - 금지 TLS/암호화 의존성(`cargo tree | grep -iE 'openssl|native-tls|aws-lc|ring'`): **0건**.
  - OS `#[cfg]` 격리(`git grep -nE 'cfg\(.*(target_os|unix|windows)' crates/`): `teamproxy-platform/src/lib.rs` 맨 위 `mod imp` 선언 3줄 및 `macos.rs`·`linux.rs`·`windows.rs` 파일 헤더 `#![cfg(...)]` 외 **0건**.
- 바뀐 범위 시험 직접 실행(사본 `/Users/cineraria/.hctmp.noindex/Os8foo/rc`에서 실행):
  - `cargo test -p teamproxy-platform --lib`: **100 통과 / 0 실패** (macOS 번들 교체 2건, `extract_macos_app_zip`, `codesign -R`, 잠금·잔재 보호 2건, 세션 테스트 포함).
  - `cargo test -p teamproxy-core --lib updater`: **33 통과 / 0 실패** (`zip_validate_only_blocks_symlink_overlap_duplicates_and_deflate_bombs`, `request_failure_strips_signed_download_url_query_params`, `stage_rejects_mismatched_release_version_and_tag`, `download_small_classifies_missing_sig_as_security_and_honours_cancel_and_timeout` 등 포함).
  - `cargo test -p teamproxy-server` (변경 범위 3묶음): `lifecycle_update_switch` **3 통과**, `teamproxy_status_active_requests` **1 통과**, `audit_cfg` **1 통과**.
  - `cargo test -p xtask macos_app_zip_staples_bundle_before_zipping`: **1 통과**.
  - `cargo test -p teamproxy-cli --test cli_integration self_update_check_reads_a_loopback_release`: **1 통과**.
  - `cargo test -p teamproxy-gui --bin teamproxy-gui` (변경 범위 4건): `concurrent_gui_preference_updates_do_not_lose_either_toggle`, `update_switch_summary_names_restarted_kept_unknown_and_failed_pools`, `updated_notice_is_shown_once_after_a_restart`, `toggling_auto_update_off_during_automatic_check_blocks_late_download_and_install` **전부 통과**.
  - 교차 컴파일 검증: `cargo check -p teamproxy-platform --tests --target x86_64-unknown-linux-gnu` 및 `x86_64-pc-windows-msvc` **경고 0 통과**.
- 새 시험의 `origin/main` 실패 실측(`mktemp -d`에 `git archive origin/main` 사본 생성 후 주입):
  - `zip_validate_only_blocks_symlink_overlap_duplicates_and_deflate_bombs` → `origin/main`에서 `Ok(())` 반환으로 **실패 확인 (exit 101)**.
  - `leftover_cleanup_protects_fresh_hard_link_backup_despite_old_mtime` 핵심 시나리오 → `origin/main`에서 2시간 된 원본의 새 hard-link 백업이 삭제되어 **실패 확인 (exit 101)**.

## 3. 깔리는 순간의 운영 상태 점검 (①~④)
- ① **이미 쌓여 있는 상태**: 확인함(근거: `parse_leftover_suffix`가 구형 `<hex>` 및 Windows `<name>.exe.old`를 `Some(None)`으로 인식해 `mtime` 기준으로 정리 호환을 유지함을 `leftover_names_match_only_what_a_swap_creates`로 검증; `GuiPreferences.pending_updated_note`는 `#[serde(default)]`로 기존 `teamproxy-gui.json`과 호환; `~/.config/teamproxy/locks` 및 `teamproxy-gui.json` 부모 폴더 부재 시 각각 `create_private_dir_all`과 `acquire_config_lock`의 `create_dir_all`로 생성).
- ② **같은 길이 두 번째 돌 때**: 확인함(근거: `self-update-<hash>.lock`은 `unlock()` 후 재획득 가능함을 `leftover_cleanup_skips_directory_while_update_lock_is_held`로 검증; `pending_updated_from`·`pending_updated_note`는 1회 표시 후 함께 `None`으로 초기화되어 재실행 시 중복 알림 없음).
- ③ **순서가 반대일 때**: 확인함(근거: 자동 `Checking` 도중 `ToggleAutoUpdate(false)` 후 늦게 도착한 응답은 `seq` 무효화 + `UpdateCheckDecision::AutoDisabled`로 차단됨을 `toggling_auto_update_off_during_automatic_check_blocks_late_download_and_install`로 검증; `/teamproxy/status`는 `proxy.rs:1381`에서 `active_requests.fetch_add` 이전에 분기되어 자기 자신의 상태 조회 요청을 `active`에 포함하지 않음; zip 내 파일이 심볼릭 링크보다 먼저 오는 역순도 전체 스캔 후 상위 경로 대조로 차단됨을 검증).
- ④ **외부 서비스·도구의 실제 동작 가정**: 확인함(근거: `/usr/bin/codesign --verify --deep --strict -R '=anchor apple generic and certificate leaf[subject.OU] = "9LNWS9X5P2"'`는 `verify_release_codesign_requirement_syntax_compiles_on_macos`에서 `/usr/bin/true` 대상으로 실제 실행해 문법 통과 및 팀 불일치 거부를 실측; `/usr/bin/ditto -c -k --keepParent`/`-x -k`는 `extract_macos_app_zip_unpacks_bundle_intact` 및 xattr/심볼릭 링크 실측으로 확인; `xtask`의 `xcrun stapler staple TeamProxy.app`은 DMG 복사 전후 `dist/TeamProxy.app`을 변경하지 않아 DMG 공증 티켓의 CDHash와 일치).

## 4. 지적 사항

### [낮음] `crates/teamproxy-core/src/updater.rs:1308-1323` — `ZipScan::ValidateOnly`가 선언 크기(`declared`)보다 큰 변조 deflate 항목을 상한(`remaining`)까지 모두 디코딩한 뒤 거부함
- **무엇이 틀렸나**: `ZipScan::Extract` 분기(1341~1343줄)는 `let limit = declared.min(remaining);`으로 `limit + 1`바이트만 읽고 즉시 중단하지만, `ZipScan::ValidateOnly` 분기(1308~1309줄)는 `remaining.saturating_add(1)`을 상한으로 읽어 `actual != declared` 검사를 수행한다.
- **근거**: 예컨대 `declared = 10`이고 실제 압축 해제 크기가 400MiB인 변조 zip을 검사할 때(서명·SHA-256을 이미 통과한 이후의 defense-in-depth 단계이며 `MAX_EXTRACTED_BYTES=512MiB`를 넘기지는 않지만), 11바이트에서 바로 멈추지 않고 400MiB 전체를 sink로 디코딩한 뒤에야 1320줄 `actual != declared`로 거부한다.
- **고치는 방향**: `ValidateOnly` 분기에서도 `Extract`와 동일하게 `let limit = declared.min(remaining);`을 적용해 `(&mut entry).take(limit.saturating_add(1))`만 읽도록 통일한다.

### [낮음] `crates/teamproxy-core/src/updater.rs:1049` — `StagedUpdate.version`에 검증·정규화된 `trusted_version` 대신 원본 `release.version`을 대입함
- **무엇이 틀렸나**: `stage_into` 978줄에서 `trusted_release_version(release)?`로 `release.version.trim() == version_from_tag(&release.tag)`를 확인해 `trusted_version`을 얻어 `asset_name` 생성에는 사용하지만, 1049줄 반환값 `StagedUpdate.version`에는 `release.version.clone()`을 그대로 넣는다.
- **근거**: `parse_api_release`와 HTML fallback 경로는 모두 `version_from_tag(&tag)`로 공백 없는 문자열을 넣으므로 일반 경로에서는 문제없으나, 호출자가 앞뒤 공백이 포함된 `ReleaseInfo.version`을 전달할 경우 `trusted_release_version`은 `trim()`으로 통과시키고 반환되는 `StagedUpdate.version`에 공백이 남는다.
- **고치는 방향**: `StagedUpdate.version`에 `trusted_version`을 그대로 사용한다.

```hc-findings
낮음	crates/teamproxy-core/src/updater.rs:1308	ZipScan::ValidateOnly가 declared.min(remaining) 대신 remaining 전체까지 디코딩한 뒤 크기 불일치를 거부함
낮음	crates/teamproxy-core/src/updater.rs:1049	stage_into가 정규화된 trusted_version 대신 원본 release.version을 StagedUpdate.version에 반환함
```
