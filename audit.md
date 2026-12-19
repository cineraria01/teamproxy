# 감사 tp-version-2-0-41 — ea885fb2a884818031f956028f80227ab3444a1d (1차, 읽기 전용)

감사 차수: atq9sla-rooqmu · 기계 hyeongsu-wsl · 범위 `git diff origin/main...ea885fb` · 판정 **높음 0 · 중간 0 · 낮음 0**

## 무엇을 봤나
- 원 지시문 `tp-version-2-0-41-run.md`: 판 번호만 2.0.40 → 2.0.41, Cargo.toml 1줄 + Cargo.lock 7줄(+8/−8), 외부 크레이트 판 변화 금지, 다른 파일 변경 금지, 커밋 제목·끝줄 고정.
- 레인 자체 점검 `tp-version-2-0-41.precheck.md`: 적힌 내용을 하나씩 대조했다 — 모두 사실.

## 확인함 (근거)
1. **diff 모양** — `git diff --stat origin/main...ea885fb`: `Cargo.lock | 14`, `Cargo.toml | 2`, 2 files +8/−8. 지난 판 커밋 `6e180dc`(v2.0.40)의 stat과 글자 그대로 같다.
2. **바뀐 줄** — Cargo.toml `[workspace.package] version` 1줄, Cargo.lock은 `-version = "2.0.40"` 7줄 → `+version = "2.0.41"` 7줄뿐(teamproxy-cli·core·gui·platform·server·testkit, xtask). 외부 크레이트 판·checksum·의존 목록 변화 0.
3. **잠금 일치** — 같은 커밋의 읽기 사본에서 `cargo metadata --locked --offline` 통과(잠금 파일을 다시 쓸 필요 없음), 워크스페이스 7개 크레이트 모두 2.0.41.
4. **커밋** — 단일 커밋 ea885fb, 제목 `chore(release): bump teamproxy version to v2.0.41`, 끝줄 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. 현재 `origin/main`(db7ea0e)의 바로 위(`merge-base --is-ancestor` 참).
5. **지시문 금지 사항** — 다른 파일·태그·릴리스·버전 문서 변경 없음.
6. **판 번호를 따라가는 이웃 자리** — 제품 코드는 모두 `env!("CARGO_PKG_VERSION")`(core `updater::CURRENT_VERSION`, gui `APP_VERSION`, server `TEAMPROXY_VERSION`, xtask `package.rs`, Gemini MCP `rpc.rs`·`relay.rs`)로 워크스페이스 판을 따른다 → 손볼 곳 없음.
7. **고정 판 값이 든 시험이 새 판에서 깨지지 않는가** — `git grep '2\.0\.4[1-9]'`로 "2.0.41" 고정값 시험(gui `self_update_with_probe_uses_disk_baseline_against_loopback_release_server`, server `effective_target_installed_version_probes_disk_…`, cli `hand_over_restart_service_…`, gui `pending_upgrade` 시험들)을 읽었다. 모두 실행 중 판을 `"2.0.37"` 등으로 **직접 주입**하고 `CURRENT_VERSION`과 비교하지 않아, 실제 판이 2.0.41이 돼도 결과가 같다. `CARGO_PKG_VERSION`과 비교하는 시험(cli_integration 1988 — 최신 99.0.0 대역, relay manifest 시험)은 판과 무관하게 맞는다.
8. **판에 민감한 시험 실제 실행** — 읽기 사본에서 `cargo test --locked --offline -p teamproxy-core --lib relay`: `test result: ok. 34 passed; 0 failed` (relay `plugin.json` 판 기록·`staged_plugin_needs_refresh` 비교 포함). 전체 검증(`.claude/herdr-verify.sh`)은 규칙대로 돌리지 않았다(레인이 착지 때 돌린다).
9. **남은 "2.0.40" 글자** — commands.rs 7943·8015, backend.rs·auto_update_task.rs·platform lib.rs 시험값, 호환 설명 주석들은 "옛 판 호환"·고정 시험 인자라 고칠 대상이 아니다. 지난 판 커밋도 2.0.39 고정 시험값을 그대로 두었다(`git grep '2\.0\.39' 6e180dc`로 확인).

## 운영 장면
- ① 이미 쌓인 상태: 2.0.40으로 깔린 relay 플러그인은 `plugin.json` 판이 달라 `staged_plugin_needs_refresh`가 참 → `relay status`가 새로 고침을 권한다. 매 판마다 같은 기존 동작이며 위 relay 시험이 덮는다. 디스크 판·applied 표시와의 비교는 7번 시험들이 덮는다. 확인함.
- ② 두 번째 실행: 판 번호 상수만 바뀌어 새 경로가 없다. 해당 없음.
- ③ 순서 반대(착지·제출·보고): 단일 커밋, origin/main 바로 위라 rebase 충돌 여지 없음. 선행 tp-three-fixes-1219는 이미 origin/main에 들어가 있다. 확인함.
- ④ 외부 서비스 가정: 없음(빌드·태그·공개는 이 레인 범위 밖, 배포 워커 몫).

## 자체 점검 대조
- 「Locking 7 packages, 외부 판 변화 0」 — diff로 확인, 사실.
- 「2 files +8/−8, 6e180dc와 같은 모양」 — 사실.
- 「제품 코드는 CARGO_PKG_VERSION을 따름, 남은 2.0.40은 고정 시험값」 — 사실.
- 빠진 것: 없음(판 번호만 바꾸는 일이라 운영 장면을 전체 검증 하나로 적은 것은 타당).

## 정리
- 내가 띄운 프로세스 없음(`cargo test`는 끝남). 작업 트리·브랜치 변경 없음. 읽기 사본 시험은 레인 `target/`을 빌드 캐시로만 썼다.

```hc-findings
```
