# 감사 tp-version-2-0-30 — 4f68f0c3a4346b3e8417d5be255a7e8bcc4e6649 (1차, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 0** — 착지해도 된다.

## 범위
- `git diff origin/main...4f68f0c` = `Cargo.toml` 1줄 + `Cargo.lock` 7줄(+8/−8). 커밋 1개(`chore(release): bump teamproxy version to v2.0.30`, 끝줄 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`).
- 원 지시문 `tp-version-2-0-30-run.md`: 판 번호만 2.0.29 → 2.0.30, 다른 파일·태그·배포 금지.

## 확인한 것
- **기준**: `git fetch origin main` 뒤 `origin/main` = `4f68f0c~1` = `783da6f0` (선행 tp-gemini-multi 착지 위). 
- **모양이 지난 판 커밋 4f37c2d와 같음**: 4f37c2d도 `Cargo.lock 14 / Cargo.toml 2, +8/−8`, 바뀐 줄이 모두 `version = "…"`. 이번 diff의 Cargo.lock 변경 줄은 워크스페이스 7개(`teamproxy-cli/core/gui/platform/server/testkit`, `xtask`)의 `version` 뿐이고, `name`·`source`·`checksum` 줄 변경 0건 → 외부 크레이트 판 변동 없음.
- **잠금 일관성**: 읽기 사본(HEAD=4f68f0c)에서 `cargo metadata --locked --offline --no-deps` 성공(잠금 파일 갱신 필요 없음), 7개 패키지 모두 `2.0.30`.
- **금지 TLS 의존성**: `cargo tree --locked --offline -i openssl` → 패키지 없음.
- **레인 빌드 바이너리**: `…/tp-version-2-0-30/target/debug/teamproxy --version` → `teamproxy 2.0.30`. 작업 트리 깨끗, HEAD 일치.
- **판 번호를 쓰는 곳**: `CURRENT_VERSION`·`APP_VERSION`·`TEAMPROXY_VERSION`·`rpc.rs`·`relay.rs`·`package.rs` 모두 `env!("CARGO_PKG_VERSION")`이라 자동 상속(자체 점검과 일치). 코드 안의 `"2.0.30"` 문자열(`commands.rs:6518`, `auto_update.rs:178`, `state.rs:5275`)은 선호 파일 왕복 보존용 임의 값이라 현재 판과 같아져도 뜻이 바뀌지 않음(`state.rs` 시험은 `held_version`을 그대로 복사하는지만 봄). `2.0.29` 주석(accounts.rs·web.rs)은 하위 호환 설명이라 남는 게 맞다.
- **자체 점검 파일**: 있음, 머리 줄 HEAD 일치. 적힌 내용(기준 커밋, +8/−8, 외부 변동 0, `--version` 출력)을 위에서 직접 다시 확인해 사실과 맞음. 전체 검증(`herdr-verify.sh` 종료 0)은 감사 규칙상 다시 돌리지 않았다.
- **지시문 위반 없음**: 다른 파일 변경 없음, 원격 태그 `v2.0.30` 없음(배포 워커 몫).

## 운영 장면
- ① 쌓인 상태: 코드 변경이 없어 기존 설정·선호 파일(`heldUpdateVersion` 등) 처리가 바뀌지 않음 — 확인함(diff가 판 번호 8줄뿐).
- ② 두 번째 실행: 해당 없음(판 번호 상수).
- ③ 순서 반대: main이 착지 전에 움직이면 병합기가 rebase한다. Cargo.lock 충돌은 다른 판 올림 커밋이 끼어들 때만 생기고, 그때는 rebase 충돌로 드러난다 — 확인함(지금 origin/main = 기준 커밋).
- ④ 외부 서비스 가정: 없음(빌드·태그·공개는 이 레인 범위 밖).

## 지적
없음.

```hc-findings
```
