# 감사 atpzhva-9ouqao — teamproxy-release-2-0-27 @hyeongsu-wsl

- 대상 커밋: 15e7ce5c63b9ea9a41bda79c7986faa5e2195c96 (`chore(release): bump teamproxy version to v2.0.27`)
- 기준: origin/main = 6462f015d6c22445b2d1845124f2b641fce370d2 (원 지시문의 기준 main과 같음, 15e7ce5^와 같음 — 커밋 1개)
- 판정: 높음 0 · 중간 0 · 낮음 0

## 확인한 것

1. **범위 (원 지시문 「루트 14줄 및 lock의 로컬 7개만」)**
   - `git diff origin/main...15e7ce5 --stat` → `Cargo.lock | 14 (±7)`, `Cargo.toml | 2 (±1)`. 다른 파일·코드·문서 변경 0.
   - Cargo.toml:14 `[workspace.package] version` 2.0.26→2.0.27 한 줄.
   - Cargo.lock 바뀐 7개는 teamproxy-cli·core·gui·platform·server·testkit·xtask, 모두 `source` 없는 로컬 패키지. 외부 크레이트 줄(checksum·source) 변경 없음.
   - 직전 판 커밋 215708a6(2.0.26)과 모양이 같음(Cargo.lock 14 · Cargo.toml 2).
2. **판 번호 상속**: 7개 크레이트 `Cargo.toml:3` 모두 `version.workspace = true` — 따로 고칠 판 번호 없음.
3. **하드코딩 판 번호**: `git grep '2\.0\.2[67]' 15e7ce5 -- ':!Cargo.lock'` → Cargo.toml:14와 `crates/teamproxy-server/src/remote.rs:1792`(`build_teamproxy_status` 입력용 시험 견본 문자열, 단언은 usage 칸만 봄 — 현재 판과 무관). 자체 점검 기술과 일치.
4. **lock 정합**: 읽기 사본(HEAD=15e7ce5)에서 `cargo metadata --format-version 1 --no-deps --locked --offline` → EXIT=0. 작업 트리 변경 없음(`git status --short` 빈 결과).
5. **레인 검증 로그 사실 확인**: `/tmp/tp-version-27-verify.log` 끝 `[herdr-verify] ok`, `test result` 줄 합계 passed 946 · failed 0 — 자체 점검 기술과 일치.
6. **자체 점검 파일**: `~/.local/share/hc-fill/reports/teamproxy-release-2-0-27.precheck.md` 있음. 이웃(CARGO_PKG_VERSION 사용처 updater.rs·backend.rs·proxy.rs·xtask package.rs·cli 시험 — 모두 매크로라 빌드 때 따라감)·운영 장면·바깥 가정 모두 적혀 있고 위 확인과 어긋나는 것 없음.
7. **지시문 위반**: 경로 명시 커밋 메시지 지시문 그대로, 외부 의존성·코드·문서 변경 없음, 태그·패키징·릴리스 미수행(지휘 맥 담당) — 위반 없음.

## 운영 상태 (깔리는 순간)

- ① 이미 쌓인 상태: 확인함 — 판 번호 문자열만 바뀌어 상태 파일·설정을 읽거나 쓰는 새 길이 없음. 기존 설치는 업데이트 때 updater.rs `CURRENT_VERSION`(=CARGO_PKG_VERSION) 비교로 2.0.26→2.0.27을 새 판으로 봄(기존 시험 범위).
- ② 두 번째 실행: 해당 없음 — 새 동작 없음.
- ③ 순서 반대(먼저 착지·병합기 순서): 확인함 — 기준이 origin/main 바로 위 1커밋이라 rebase 충돌 여지는 같은 시점의 다른 판 올림뿐이고, 그때는 병합기가 충돌로 거절함.
- ④ 외부 서비스 가정: 해당 없음 — 이 레인은 태그·릴리스·업로드를 하지 않음.

## 감사가 띄운 프로세스
- `cargo metadata`(timeout 300, 정상 종료)뿐. 남은 pid 없음.

```hc-findings
```
