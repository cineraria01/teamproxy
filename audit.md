# 감사 보고서 — tp-byok-layout (`f4b0907ca9d92aecd6efaee4e43f9cfcbfffdcf3`, 1차)

- 감사 ID: `atpzjim-swr4ph`
- 대상 브랜치/커밋: `tp-byok-layout` / `f4b0907ca9d92aecd6efaee4e43f9cfcbfffdcf3` (기준 `origin/main` `15e7ce5c63b9ea9a41bda79c7986faa5e2195c96`, v2.0.27)
- 변경 파일: `crates/teamproxy-gui/src/views/byok.rs` 1개 (+53 / -46)
- 판정: **높음 0 · 중간 0 · 낮음 1** (착지 가능)

## 1. 자체 점검 및 원 지시문 대조 확인

- **자체 점검 파일 (`~/.local/share/hc-fill/reports/tp-byok-layout.precheck.md`)**: 존재하며 기록 내용 사실 확인 완료.
  - 호출자 대조 (`git grep`): `shared_byok_card` 호출자 1건(`views/byok.rs:19`), `byok::view` 호출자 1건(`views/mod.rs:23`), 문구 `"Basic Auth 활성"` 외부·시험 참조 0건 — 모두 사실.
- **원 지시문 범위·완료 조건·금지 사항**:
  - `card_header`(`byok.rs:278-294`): 제목+`이 컴퓨터 공용 설정` 1행, 상태 배지(`6개 풀 기본 ON`/`공통 BYOK 꺼짐` + `Basic Auth 활성`/`Basic Auth 미설정`) 전용 2행, 설명 독립 3행으로 분리. 가변 아이디는 상단 배지에서 제거하고 아래 Basic Auth 절 배지(`byok.rs:350-361`)에 유지.
  - 개별 풀 `header`(`byok.rs:23-44`): 상태 배지(`BYOK 켜짐`/`이 풀 개별 꺼짐`)를 제목 옆으로 올리고 설명을 독립 줄로 분리. 가장 긴 풀 이름(`Cursor / Build`)도 920px 폭 기준 충분한 여유 폭 확보 확인.
  - `long_value`(`byok.rs:453-460`, `Length::Fill` + `Wrapping::WordOrGlyph`): `base_url_box`·`key_box`·`master_key_box`·6개 풀 접속 주소 행에 적용하고 `space::horizontal()` 제거(`base_url_box`에 `.spacing(8)` 추가). 버튼이 먼저 자연 폭을 확보하고 긴 키·주소는 글자 영역에서만 감김.
  - 픽셀 매직넘버 땜질·다른 화면 변경·테마/글자 크기 축소·인증 동작 변경·버전/태그 변경·제품 코드 내 캡처용 변경 없음 확인.
  - `CLAUDE.md` 하드 제약(순수 Rust 파일만 유지 `0`건, OS 분기 없음) 준수 확인.
- **전후 실제 한글 렌더 PNG 및 결과 기록 (`/tmp/tp-byok-layout-result.md`)**:
  - `/tmp/tp-byok-layout-shots/{before,after}/` 각 24장 존재 및 주요 장면(`unset-dark-920x620`, `active-long-dark-920x620`, `active-long-light-920-full`, `pool-off-dark-920x620`, `pool-off-light-920-full`, `unset-light-1180x780`, `active-long-dark-1180x780`, `unset-light-920-full`) 육안 확인 완료.
  - 수정 전 920×620에서 `"6개 풀 기본 ON"` 세로 낱글자·`"Basic Auth 미설정"` 소실·키 보기 시 `"키 복사"` 세로화 및 `"재발급"` 잘림·긴 아이디 배지 카드 밖 유출이 수정 후 모두 해소됨 확인.
  - 가짜 키(`byok-0123…`)·가짜 아이디만 사용, 실제 비밀/계정 노출 없음 확인.
- **로컬 검증 실행 결과** (버리는 읽기 사본에서 변경 크레이트 범위만 수행):
  - `cargo test -p teamproxy-gui`: **152 passed; 0 failed** (기존 `hidden_remote_key_notice_only_for_a_relay_without_the_key`, `byok_view_renders_for_a_relay_pool_with_a_hidden_key` 포함)
  - `cargo clippy -p teamproxy-gui --all-targets -- -D warnings`: 경고 0, 통과.
  - (새 단위 시험 추가 없음 — 원 지시문의 "과한 테스트 전용 도구는 저장소에 넣지 말고 전후 실측 우선"에 부합하므로 `origin/main` 실패 재현 단계는 전후 PNG 실측으로 대체됨.)

## 2. 운영 상태 체크포인트 (깔리는 순간의 동작)

- ① **이미 쌓여 있는 상태**: 확인함 — 설정 파일(`~/.config/teamproxy-byok.json`, 풀별 설정) 스키마·읽기/쓰기 로직을 건드리지 않은 순수 뷰 변경이며, 기존에 긴 Basic Auth 아이디·긴 원격 URL·개별/공통 꺼짐 상태가 저장된 채 열어도 깨지지 않음을 `active-long`·`pool-off`·`unset` 24장 PNG 및 원격 숨김 키 시험으로 확인.
- ② **같은 길이 두 번째 돌 때**: 확인함 — `views::byok::view`는 `AppState`에서 매 프레임 순수 함수로 위젯 트리를 생성하며 별도 캐시·임시 상태 파일이 없어, 탭 왕복·리사이즈(920↔1180)·테마 전환·보기/숨기기 토글 반복 시 동일하게 동작.
- ③ **순서가 반대일 때**: 확인함 — 서버 동기화 전 `AppState::initial()`(`overviews` 비어 있어 `default_port()` 폴백, 상태 `확인 중`)과 원격 릴레이 키 미수신(`api_key == ""`) 상태 모두 `unset` 렌더 및 `byok_view_renders_for_a_relay_pool_with_a_hidden_key`로 패닉/깨짐 없음 확인.
- ④ **외부 서비스의 실제 동작 가정**: 확인함 — 외부 서비스 호출 없음. `tiny-skia` 헤드리스 렌더와 앱 기본 `wgpu` 경로가 동일한 `cosmic-text v0.15.0` 및 `iced_widget v0.14.2` 레이아웃 엔진을 공유함을 빌드 트리로 확인.

## 3. 지적 사항

### [낮음] `crates/teamproxy-gui/src/views/byok.rs:342` — 긴 Basic Auth 아이디일 때 `auth_header` 제목과 배지 사이 간격 0px 및 다중 줄 pill 모서리 밀착

- **무엇이 틀렸나**: `auth_header`(`row![text("Basic Auth (아이디 · 비밀번호)"), space::horizontal()]`)에 `.spacing(...)`이 없어, 아이디가 길어 `space::horizontal()` 폭이 0이 될 때 왼쪽 제목 `)`와 오른쪽 초록색 아이디 배지 경계가 0px로 맞닿아 붙는다. 또한 아이디 배지에 `theme::badge_style`(`radius: 999.0` pill)을 그대로 유지해 3줄 이상으로 감길 때 둥근 모서리 반지름이 커지면서 좌상·좌하단 글자에 바짝 붙는다(`theme.rs:231` 주석 참고).
- **근거**: `/tmp/tp-byok-layout-shots/after/active-long-dark-920x620.png` 및 `/tmp/tp-byok-layout-shots/after/active-long-light-920-full.png`에서 `"Basic Auth (아이디 · 비밀번호)"` 바로 오른쪽 0px에 `아이디: testuserwitha...` 녹색 배지가 붙어 있고, 3줄 높이의 pill 곡선이 첫 줄 `아`와 셋째 줄 `x` 모서리에 바짝 닿아 있음. 다만 기존처럼 카드 밖으로 잘려 나가지 않고 모든 글자가 읽히며, 일반적인 길이의 아이디에서는 1줄 오른쪽 정렬로 정상 표시되므로 착지를 막지 않는 낮음 등급.
- **고치는 방향**: 추후 `auth_header`에 `.spacing(8)`(또는 `space::horizontal()` 대신 제목 `Shrink` + 배지 우측 배치 시 최소 여백)을 두고, 여러 줄로 감길 수 있는 아이디 배지는 pill(`999.0`) 대신 둥근 사각형 모서리(`radius: 8.0` 등) 스타일을 적용한다.

```hc-findings
낮음	crates/teamproxy-gui/src/views/byok.rs:342	긴 Basic Auth 아이디일 때 auth_header 제목과 배지 사이 간격 0px 및 다중 줄 pill 모서리 밀착
```
