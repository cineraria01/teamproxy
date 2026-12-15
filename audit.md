# 감사 atq3t3q-knasdz — tp-version-2-0-36 @ df61e9c294087a65bae46facce51fa4fd4ebee2b

판정: 높음 0 · 중간 0 · 낮음 1

## 확인한 것
- diff 범위(`origin/main...df61e9c`): `Cargo.toml` 1줄(`[workspace.package] version` 2.0.35→2.0.36), `Cargo.lock` 7줄(teamproxy-cli·core·gui·platform·server·testkit·xtask). 합계 +8/−8로 지난 판 `07a7519`의 stat과 같다. 외부 크레이트 판 변동 0건(diff에 워크스페이스 7개 항목만 있음). 다른 파일 변경 없음 — 지시문 「파일: Cargo.toml Cargo.lock」 준수.
- 커밋 메시지: 제목 `chore(release): bump teamproxy version to v2.0.36`, 끝줄 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>` — 지시문과 일치.
- `git grep '2\.0\.35' df61e9c` → 남은 참조 0건. 버전 소비처는 모두 `env!("CARGO_PKG_VERSION")`라 자동 반영(자체 점검의 호출자 목록과 일치).
- `cargo metadata --locked` 통과 → Cargo.toml과 Cargo.lock이 정합(lock 재작성 불필요). `cargo tree --locked -e normal | grep -iE "openssl|native-tls|aws-lc|ring v"` → 0건(Hard constraint 2 유지).
- 자체 점검(`tp-version-2-0-36.precheck.md`) 내용 — 이웃·운영 장면·바깥 가정 항목이 사실과 맞음. 작업 트리 깨끗, HEAD=df61e9c.
- `tp-gemini-usage` 착지 여부: `origin/main`(c36f139)까지 그 레인 커밋 없음(`origin/pr/tp-usage-1213`은 미착지) → 막힘 조건 아님.
- 착지 충돌: `git merge-tree --write-tree origin/main df61e9c` 깨끗 — 그 뒤 main에 들어온 두 커밋은 GUI 파일만 건드려 Cargo 파일과 겹치지 않음.

## 운영 장면
- ① 쌓인 상태: 판 번호만 바뀌므로 설치된 옛 판에서 자동 업데이트가 2.0.36을 새 판으로 본다 — 배포(태그·빌드·공개)는 이 레인 범위 밖이고 하지 않았음(확인함: diff에 태그·문서 없음).
- ② 두 번째 실행: 해당 없음(정적 판 번호 변경).
- ③ 순서 반대: 아래 낮음 지적 참조 — 기준선 뒤 main에 다른 레인이 먼저 착지함.
- ④ 외부 서비스 가정: 없음.

## 지적
### 낮음 — `-` — 착지하면 2.0.36에 사용자 승인 범위 밖의 GUI 변경 2건이 함께 실림
- 무엇: 레인 기준선은 `1ee1f37`이지만 지금 `origin/main`에는 그 뒤로 `b9e41ff feat(gui): show a spinning, labelled indicator beside every user wait`, `c36f139 fix(gui): spin in the 등록 새로고침 button …`(GUI 6파일 +1246/−94)이 들어와 있다. 착지 rebase 뒤 v2.0.36 태그는 이 두 커밋을 포함하게 된다. 원 지시문의 사용자 배포 승인은 `tp-gemini-thread`·`tp-gui-scroll-jump`만 적었고, 막힘 조건은 `tp-gemini-usage`뿐이라 레인의 결함은 아니다.
- 근거: `git log --oneline df61e9c..origin/main` → 위 두 커밋.
- 고치는 방향: 지휘가 배포 전에 「대기 표시(spinner) 변경도 2.0.36에 포함」을 확인하거나, 배포 워커가 태그할 커밋을 정할 때 이를 릴리스 노트에 적는다. 이 레인의 코드는 고칠 것 없음.

```hc-findings
낮음	-	착지 시 2.0.36에 승인 범위 밖 GUI 대기 표시 커밋(b9e41ff·c36f139)이 함께 실림
```
