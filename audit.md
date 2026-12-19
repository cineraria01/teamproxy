# 감사 tp-version-2-0-42 — 897716d0067227fbbea79243acf1d5287a390105 (차수 atq9x6j-w58uyp, 1차, 읽기 전용)

판정: 높음 0 · 중간 0 · 낮음 0

## 범위
- `git diff origin/main...897716d` = 커밋 1개(`chore(release): bump teamproxy version to v2.0.42`), Cargo.toml 1줄 · Cargo.lock 7줄(+8/−8).
- 원 지시문 `tp-version-2-0-42-run.md`의 완료 조건(Cargo.toml 1줄 + Cargo.lock 워크스페이스 크레이트 7개만, 지난 판 커밋 `ea885fb`와 같은 모양, 다른 파일 변경 금지, 커밋 제목·끝줄)과 대조.

## 확인한 것
- **diff 모양**: Cargo.toml `[workspace.package] version` 2.0.41→2.0.42 한 줄. Cargo.lock은 teamproxy-cli·core·gui·platform·server·testkit·xtask 7개 `version` 줄만 바뀜. 외부 크레이트 판·checksum 변경 0. `git show --stat ea885fb`도 같은 두 파일 +8/−8 — 같은 모양.
- **판 상속**: 워크스페이스 멤버 7개(`Cargo.toml` members) 모두 `version.workspace = true` — 따로 판을 적은 크레이트 없음.
- **잠금 일관성**: 같은 커밋의 읽기 사본에서 `cargo metadata --offline --locked` 통과(lock을 다시 쓸 필요 없음 = Cargo.toml과 Cargo.lock 일치).
- **빌드 결과**: 레인 작업 트리의 `target/debug/teamproxy --version` → `teamproxy 2.0.42`(12:46 빌드). 제품 코드는 모두 `env!("CARGO_PKG_VERSION")`로 판을 읽어 추가 수정 불필요 — 자체 점검의 목록과 일치.
- **남은 "2.0.41" 글자**: `git grep`으로 commands.rs:7982, gui backend.rs:9155~9171·10982~11023, state.rs:6303~6310, views/mod.rs:965~981, auto_update_task.rs:1074, windows_render.rs(주석·측정 고정값)를 열어 봄. 모두 시험 안의 가짜 릴리스 판·pendingUpgrade 문자열·marker 값이거나 2.0.41 장애를 설명하는 주석이고 `CURRENT_VERSION`과 비교하지 않는다(예: backend.rs:9150대 시험은 디스크 판 2.0.40 대 최신 2.0.41을 대역 서버로 비교). 판 올림으로 뜻이 바뀌지 않음 — 자체 점검 주장 사실.
- **커밋 메시지**: 제목·`Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>` 끝줄 지시대로.
- **지시문 위반**: 다른 파일 변경·태그·릴리스·문서 수정 없음.
- **자체 점검 파일**: 있음. 「Locking 7 packages」, verify 1회 통과(1505 통과·0 실패) 기재. 시험 전체를 다시 돌리지는 않았다(환경 규칙상 전체 검증 금지, 판 번호만 바뀐 diff라 바뀐 범위 시험이 따로 없음).

## 운영 장면
- ① 이미 쌓인 상태: 확인함 — 이 레인은 판 번호만 바꾼다. 2.0.41로 돌고 있는 서버가 2.0.42 바이너리를 만나는 전환은 배포 뒤 기존 `BinaryUpgradeWatcher`·선행 레인(`.cmd` 전환 수정 3ee27a2)이 맡고, 이 diff는 그 경로를 건드리지 않는다.
- ② 두 번째 실행: 해당 없음(새 동작 없음).
- ③ 순서 반대: 확인함 — 897716d의 부모가 origin/main 3ee27a2(선행 `tp-windows-cmd-upgrade-env-1219` 착지분)이고 `git merge-base --is-ancestor origin/main 897716d` 참, fetch 뒤에도 origin/main은 3ee27a2 그대로. 선행 수정 없이 2.0.42가 나갈 길은 없다.
- ④ 외부 서비스 가정: 해당 없음 — 빌드·서명·태그·공개는 이 레인 범위 밖(별도 배포 워커).

## 지적
없음.

```hc-findings
```
