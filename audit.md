# 감사 보고서 — tp-auth-space (`f659da0cbb70f0de7262c3596820eec5316d76cd`, 1차)

- 감사 ID: `atpzkcm-v9dcom`
- 대상 브랜치/커밋: `tp-auth-space` / `f659da0cbb70f0de7262c3596820eec5316d76cd` (기준 `origin/main` `f4b0907ca9d92aecd6efaee4e43f9cfcbfffdcf3`, 선행 `tp-byok-layout` 포함 확인)
- 변경 파일: `crates/teamproxy-gui/src/views/byok.rs` 1개 (`+3 / -1`)
- 판정: **높음 0 · 중간 0 · 낮음 0** (지적 없음, 착지 가능)

## 1. 자체 점검 및 원 지시문 대조 확인

- **자체 점검 파일 (`~/.local/share/hc-fill/reports/tp-auth-space.precheck.md`)**: 존재하며 HEAD(`f659da0cbb70f0de7262c3596820eec5316d76cd`)와 기록 내용 사실 확인 완료.
  - 호출자 대조 (`git grep`): `shared_byok_card` 호출자 1건(`views/byok.rs:19`), `byok::view` 호출자 1건(`views/mod.rs:23`), `auth_header`는 같은 파일(`views/byok.rs:342·352·434`) 내부 전용, `alert_box_style` 타 호출자(`dashboard.rs:657·929`, `install.rs:240·308·517`, `modals.rs:221`, `remote.rs:73`)는 `theme.rs` 미변경으로 영향 없음 확인.
  - 같은 카드 내 다른 pill 배지(상태 배지 2개, `"이 컴퓨터 공용 설정"`, 풀 주소 라벨)는 짧은 고정 문구라 여러 줄 감김이 발생하지 않음을 PNG로 재확인.
- **원 지시문 범위·완료 조건·금지 사항**:
  - 선행 커밋 `f4b0907ca9d92aecd6efaee4e43f9cfcbfffdcf3` 위에서 단일 파일(`crates/teamproxy-gui/src/views/byok.rs`)만 최소 수정(`+3 / -1`).
  - `auth_header` 행(`byok.rs:342-349`)에 UI 표준 간격 `.spacing(10)` 추가(같은 파일 38·285·415줄 및 다른 뷰들과 일관). `space::horizontal()`이 0폭으로 수축할 때 제목과 아이디 상자 사이에 안정적인 여백(약 20pt) 확보 확인.
  - 긴 아이디 상자(`byok.rs:351-363`) 스타일을 `theme::badge_style`(pill `radius: 999.0`)에서 기존 `theme::alert_box_style(p.success_soft, p.success)`(`ALERT_BOX_RADIUS = 8.0`, 1px 테두리)로 전환. `theme.rs` 전역 변경 없음, 아이디 생략 없음(`Wrapping::WordOrGlyph` 유지), 인증 설정·키·버전·태그·릴리스·설치 변경 없음.
  - `CLAUDE.md` 하드 제약 준수 확인: 비-Rust 스크립트 0건(`git ls-files` 확인), OS `#[cfg]` 분기 없음, 작업 트리 clean.
- **전후 실제 한글 렌더 PNG 및 결과 기록 (`/tmp/tp-auth-space-result.md`)**:
  - 결과 파일에 커밋 SHA, 수정 내용, 임시 렌더 PNG 폴더·SHA-256(`active-long-light-920x620.png`, `active-long-dark-920x620.png`), `.claude/herdr-verify.sh` 로그 경로(`rc=0`, `[herdr-verify] ok`) 기록 확인 및 해시 일치 검증 완료.
  - 수정 전(`/tmp/tp-byok-layout-shots/after/active-long-light-920x620.png`)과 수정 후(`render.kzYmXg/shots/active-long-{light,dark}-920x620.png`, `active-long-light-1180x780.png`, `unset-light-920x620.png`, `pool-off-light-920-full.png`) 직접 육안 대조 완료:
    - 920×620 라이트/다크 모두 제목과 아이디 상자 간격이 확보되었고, 3줄로 감긴 긴 아이디가 각진 상자 모서리에 닿지 않음.
    - 1180×780에서는 한 줄 상자로 오른쪽 정렬, Basic Auth 미설정(`unset`·`pool-off`) 장면은 변화 없음.
    - 가짜 키·가짜 아이디만 사용, 실제 비밀/계정 노출 없음.
- **로컬 검증 실행 결과** (버리는 읽기 사본에서 변경 크레이트 범위만 수행):
  - `cargo test -p teamproxy-gui`: **152 passed; 0 failed** (기존 `views::byok::tests::*`, `theme::tests::*` WCAG AA 대비 검증 포함).
  - `cargo clippy -p teamproxy-gui --all-targets -- -D warnings`: 경고 0, 통과.
  - (원 지시문이 제품 코드 내 과한 테스트 도구 없이 전후 PNG 실측 확인을 요구했으므로 별도 단위 시험 미추가는 지시문에 부합.)

## 2. 운영 상태 체크포인트 (깔리는 순간의 동작)

- ① **이미 쌓여 있는 상태**: 확인함 — 설정 파일(`~/.config/teamproxy-byok.json`) 스키마나 읽기/쓰기 로직을 건드리지 않은 순수 뷰 변경이며, 기존에 긴 Basic Auth 아이디가 저장된 상태(`active-long`)·미설정(`unset`)·풀 꺼짐(`pool-off`) 24장 PNG로 정상 표시 확인.
- ② **같은 길이 두 번째 돌 때**: 확인함 — `shared_byok_card`는 `AppState`에서 매 프레임 위젯 트리를 생성하는 순수 함수로 별도 상태·캐시·파일을 남기지 않아 탭 전환·리사이즈(920↔1180)·다크/라이트 전환 반복 시 동일하게 동작.
- ③ **순서가 반대일 때**: 확인함 — 서버 동기화 전 초기 상태(`AppState::initial()`) 및 원격 릴레이 숨김 키 상태(`byok_view_renders_for_a_relay_pool_with_a_hidden_key`)에서 패닉이나 레이아웃 깨짐 없음 확인.
- ④ **외부 서비스의 실제 동작 가정**: 확인함 — 외부 서비스 호출 없음. 헤드리스 `tiny-skia` 렌더와 실앱 `wgpu` 경로가 동일한 `iced_widget v0.14.2`·`cosmic-text v0.15.0` 레이아웃 엔진을 공유함을 확인.

## 3. 지적 목록

지적 없음.

```hc-findings
```
