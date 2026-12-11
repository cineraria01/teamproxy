# 감사 atpw2vc-14f7gj — teamproxy-release-2-0-22 @ e970ce8c6c692f04b1b7a19b1c6794a105de908c

- 감사자: Claude Opus 5.5 (claude-opus-5-5), 읽기 전용
- 범위: `git diff origin/main...e970ce8` (origin/main = a84dc4c, fetch 뒤에도 같음) — 커밋 1개 `chore(release): bump teamproxy version to v2.0.22`
- 판정: **높음 0 · 중간 0 · 낮음 0**

## 확인한 것

1. **자체 점검 파일** (`teamproxy-release-2-0-22.precheck.md`) 있음. 적힌 내용을 하나씩 맞춰 봤고 모두 사실이다.
   - `git diff --stat`: `Cargo.lock 12 ++++++------`, `Cargo.toml 2 +-` (2 files, 7+/7-). 지난 버전 올리기 커밋 ebf2f13(v2.0.18)·f7b2249(v2.0.17)와 모양이 같다.
2. **원 지시문 범위**: 바꾼 파일은 `Cargo.toml`·`Cargo.lock` 두 개뿐이다. 태그·릴리스·패키징은 하지 않았다(지시문대로).
3. **Cargo.toml**: `[workspace.package] version` 값이 `2.0.21` → `2.0.22`로 바뀌었다. 멤버 크레이트 6개(cli·core·gui·platform·server·xtask)는 모두 `version.workspace = true`라 따로 고칠 곳이 없다.
4. **Cargo.lock**: 바뀐 줄은 워크스페이스 크레이트 6개의 `version` 줄뿐이다. 남은 `2.0.21`은 외부 크레이트 `thiserror`·`thiserror-impl 2.0.21`(crates.io registry, checksum 그대로)이라 바뀌면 안 되는 값이다. 외부 크레이트 버전은 바뀌지 않았다.
   - 읽기 사본(HEAD = e970ce8)에서 `cargo metadata --locked --offline` 통과. 잠금 파일이 매니페스트와 맞는다.
   - `cargo metadata`로 본 판: 6개 크레이트 모두 `2.0.22`.
5. **실제 바이너리**: 레인 작업 트리에서 빌드된 `target/debug/teamproxy --version`이 `teamproxy 2.0.22`를 낸다.
6. **판 표기가 빠진 곳**: `CARGO_PKG_VERSION`을 쓰는 곳(`updater.rs CURRENT_VERSION`, `gui backend.rs APP_VERSION`, `proxy.rs TEAMPROXY_VERSION`, `xtask package.rs VERSION`, `cli_integration.rs`)은 모두 컴파일할 때 버전을 읽어서 고칠 필요가 없다. README·docs에는 `2.0.2x` 표기가 없다. 그 밖에 남은 `2.0.21`은 업데이트 시험 자료와 v2.0.21 기능 주석으로, 옛 판을 가리키는 기록이라 그대로 두는 것이 맞다(지시문 2번).
7. **하드 제약**: diff는 Rust 매니페스트와 잠금 파일뿐이다. JS/TS/Python/Shell 파일이 늘지 않았고 의존성도 그대로라 OpenSSL·OS 분리 제약에 영향이 없다.
8. 저장소 전체 검증은 이 환경 규칙에 따라 다시 돌리지 않았다. 레인 보고 수치는 `[herdr-verify] ok`, 871 통과·0 실패이고, 위 4·5번으로 버전 결과를 따로 맞춰 봤다.

## 운영 상태 (깔리는 순간)

- ① 이미 쌓인 상태: 이 커밋은 판 숫자만 올린다. 이미 깔린 2.0.21은 GitHub Release가 올라온 뒤에야 자동 업데이트로 2.0.22를 본다. 릴리스는 이 레인 범위 밖이고 지휘가 맥에서 한다. 확인함(지시문 「태그·릴리스·패키징은 하지 않는다」, diff에 상태 파일 변경 없음)
- ② 두 번째 실행: 해당 없음. 버전 상수뿐이고 새 실행 경로가 없다.
- ③ 순서가 반대일 때: 착지 전에 다른 커밋이 main에 먼저 들어오면 rebase가 필요하다. 다만 `Cargo.toml`·`Cargo.lock`의 버전 줄만 겹치므로 `hc-lane land`의 rebase와 검증이 막는다. 확인함(지금 origin/main = 이 커밋의 부모 a84dc4c)
- ④ 외부 서비스 가정: 없음. 시험 대역의 추가·변경도 없다.

## 새 시험

없음. 버전만 올리는 레인이라 실패 시험을 먼저 확인할 대상이 없다. `cli_integration.rs`의 `current == CARGO_PKG_VERSION` 시험이 판 표기를 덮는다.

```hc-findings
```
