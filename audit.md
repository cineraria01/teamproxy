# 감사 atpzu7z-pk9a80 — teamproxy-release-2-0-28 @ 6c3293a7a7bc37d0851d5e5205ebbd5bd6630074 (읽기 전용, 1차)

판정: 높음 0 · 중간 0 · 낮음 0 — 착지해도 된다.

## 범위
`git diff origin/main...6c3293a7` = 커밋 1개 `chore(release): bump teamproxy version to v2.0.28`, `Cargo.toml` 1줄 + `Cargo.lock` 7줄(8+/8-). 기준 `origin/main` = `f659da0c`(지시문 기준과 같음, 커밋 부모도 f659da0c).

## 확인한 것
- **지시문 범위 준수**: 바뀐 파일은 Cargo.toml·Cargo.lock 둘뿐. Cargo.toml 14줄 `[workspace.package] version` 2.0.27→2.0.28, lock은 로컬 7개(teamproxy-cli·core·gui·platform·server·testkit, xtask) `version` 줄만. 외부 의존성·코드·문서 변경 0.
- **직전 판 갱신과 같은 모양**: 15e7ce5c(v2.0.27)와 이번 커밋의 `version` 증감 줄을 판 숫자만 가려 `diff` → 동일. 커밋 메시지도 같은 꼴, 공동 저자 줄 있음.
- **판 상속**: 크레이트 7개 Cargo.toml 모두 `version.workspace` 상속(git grep 7건), 따로 `version =`을 적은 곳은 루트 하나뿐 → 빠진 크레이트 없음.
- **lock 일치**: 읽기 사본(HEAD 6c3293a7)에서 `cargo metadata --no-deps --frozen` 통과, 7개 크레이트 모두 `2.0.28` 보고(--frozen이라 lock 불일치면 실패했을 것).
- **하드코딩 판 번호**: `git grep '2\.0\.2[78]'`(lock 제외) → Cargo.toml 외에는 `crates/teamproxy-server/src/remote.rs:1792` 시험 하나. `build_teamproxy_status`에 넘기는 임의 버전 인자이고 assert는 usage 칸만 본다 → 현재 판과 무관, 고칠 필요 없음(자체 점검 설명과 일치). 실제 판은 모두 `env!("CARGO_PKG_VERSION")`로 빌드 때 들어감(proxy.rs TEAMPROXY_VERSION, updater.rs CURRENT_VERSION, gui APP_VERSION, xtask VERSION — 자체 점검 기재, 근거 확인).
- **자체 점검 사실 확인**: precheck 파일 있음, 기재 내용(바뀐 줄·사용처·metadata 결과)이 위 확인과 모두 맞음. 전체 검증 결과 `/tmp/tp-version-28-result.md`에 `[herdr-verify] ok`, 946 통과·0 실패 기록 — 이 감사는 규칙대로 전체 검증을 다시 돌리지 않았다.
- **작업 트리 상태**: 원래 폴더 HEAD = 6c3293a7, 커밋 안 된 변경 0.

## 운영 상태 (깔리는 순간)
- ① 이미 쌓인 상태: 설치된 2.0.27 바이너리·서버는 이 커밋만으로는 바뀌지 않는다(태그·패키징·릴리스는 지휘 맥 몫, 지시문 명시). 새 판은 릴리스가 나간 뒤 updater의 `CURRENT_VERSION` 비교로만 잡힌다 — 확인함(updater가 env! 기반이라 빌드 판과 항상 일치).
- ② 두 번째 실행: 판 번호 갱신은 멱등 아님이 아니라 단순 값 교체라 해당 없음 — 확인함.
- ③ 순서 반대: 다른 레인이 먼저 main에 착지하면 lock의 로컬 7줄과 겹칠 수 있으나 hc-lane land의 rebase가 충돌로 멈추고 검증을 다시 돈다. 지금은 origin/main이 기준과 같아 충돌 없음 — 확인함.
- ④ 외부 서비스 가정: 이 커밋은 외부 서비스에 닿지 않는다(릴리스·R2 업로드 없음) — 해당 없음.

## 지적
없음.

```hc-findings
```
