# 감사 atq44ii-ctujpj — tp-version-2-0-40 @ 6e180dcf1ac68cdc7b255c88c4136e999d516724

감사자: Claude Opus 5.5 (읽기 전용, hyeongsu-wsl). 판정: **높음 0 · 중간 0 · 낮음 0**.

## 범위
- `git diff origin/main...6e180dc` = `Cargo.toml` 1줄 + `Cargo.lock` 7줄, +8/−8. 커밋 1개(`chore(release): bump teamproxy version to v2.0.40`, 끝줄 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`).
- 기준: `git fetch` 뒤 `origin/main` = `fb06aa0`(선행 `tp-upgrade-single-path` 착지 커밋) = 레인 커밋의 merge-base. 이미 최신 main 위에 있다.

## 확인한 것
1. **원 지시문 대조**
   - `[workspace.package] version` 2.0.39 → 2.0.40 — 맞음.
   - `Cargo.lock` 변경은 워크스페이스 크레이트 7개(teamproxy-cli·core·gui·platform·server·testkit·xtask)의 `version` 줄뿐. 옛/새 lock의 `name`+`version` 쌍을 견줘 다른 줄 14개(7쌍)뿐이고, 외부 크레이트 판 변화 0.
   - 지난 판 커밋 `d47a274`와 같은 모양(`git diff --stat` 똑같이 Cargo.lock 14 · Cargo.toml 2, +8/−8).
   - 다른 파일 변경 없음, 태그·릴리스 없음(`git ls-remote --tags origin 'v2.0.40*'` 빈 결과), 문서(`*.md`)에 판 번호 없음.
2. **lock 일관성**: `cargo metadata --locked --offline` 성공 — Cargo.toml과 Cargo.lock이 맞아서 lock을 다시 쓸 일이 없다. 7개 크레이트 모두 `2.0.40`.
3. **실제 빌드 결과**: 레인 작업 트리의 `target/debug/teamproxy --version` → `teamproxy 2.0.40`(09:34 빌드, 레인 검증 산출물).
4. **자체 점검 사실 확인**
   - 「`2.0.39`가 남은 곳은 `commands.rs:6932-6944`, `auto_update_task.rs:1050-1055`뿐이고 고정 입력값이다」 — 사실. 두 곳 모두 `self_update_applied_*("2.0.38","2.0.39",…)`, `mark_applied(…,"2.0.39",…)`처럼 시나리오 값을 함수에 직접 넘긴다.
   - 빠진 것: `"2.0.40"`·`"2.0.41"`을 고정값으로 쓰는 시험(`commands.rs:7107·7144`, `gui/backend.rs:7779-7860`, `auto_update_task.rs:1036-1043`)도 현재 판과 겹치는지 따로 봤다. 모두 실행 중인 판을 `"2.0.37"`로 직접 넘기고(`check_self_update_with_probe(…, "2.0.37".to_string(), …)`, `effective_target_installed_version(…, "2.0.37", …)`), `hand_over_after_upgrade_with(…, "2.0.40")`도 인자로만 넘긴다. `CARGO_PKG_VERSION`과 무관해서 이번 판 올림으로 뜻이 바뀌지 않는다. 지적거리는 아님.
   - `env!("CARGO_PKG_VERSION")`을 쓰는 시험(`cli_integration.rs:1931`, `relay.rs:2819·5078`)은 현재 판을 그대로 받아 견주므로 판에 묶이지 않는다.
   - 레인 사건 기록(`events.tsv` 00:34:57Z 「완료 … 검증 ok 1270 통과」)이 자체 점검 내용과 맞다. 판 번호만 바뀐 변경이고 레인이 전체 검증을 돌렸으므로, 감사에서 전체 시험을 다시 돌리지 않았다(환경 규칙).
5. **새 시험**: 없음(판 번호 변경이라 해당 없음).

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: `relay.rs:2270`이 설치된 Antigravity 중계 플러그인 매니페스트의 `version`이 현재 판과 다르면 갱신 대상으로 본다. 2.0.40이 깔리면 기존 2.0.39 매니페스트가 한 번 「outdated」로 잡혀 새로 고쳐진다. 판을 올릴 때마다 생기는 기존 동작이고 `relay.rs:5078` 시험이 덮는다 — 확인함.
- ② 두 번째 실행: 판 문자열만 바뀌므로 해당 없음 — 확인함.
- ③ 순서가 반대일 때: 선행 `fb06aa0`이 이미 origin/main에 있고 그 위에 rebase된 상태(merge-base = origin/main). 병합기가 다른 커밋을 먼저 넣어도 Cargo.toml·Cargo.lock 판 줄만 건드리므로 충돌 범위가 좁다 — 확인함.
- ④ 외부 서비스: 이 레인은 태그·릴리스를 만들지 않는다. 배포 워커가 v2.0.40 릴리스를 만들어야 기존 설치본의 자가 업데이트가 2.0.40을 받는다. 이 레인의 범위 밖이라 지적하지 않는다 — 확인함.

## 범위 밖 수정
없음.

```hc-findings
```
