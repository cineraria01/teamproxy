# 감사 atq3s8w-eajaqt — wait-teamproxy-1216 @hyeongsu-wsl (1차, 읽기 전용)

- 대상: `2035dad5cfd2a945ebb0aa962462abc4c3049778` (`feat(gui): show a spinning, labelled indicator beside every user wait`)
- 범위: `origin/main...2035dad` — `crates/teamproxy-gui/src/views/{busy.rs(새), mod.rs, sidebar.rs, gemini_mcp.rs, install.rs, modals.rs}` 6파일 +1183/−94. state.rs·backend.rs는 0줄. origin/main은 레인 기준 뒤로 더 나아가지 않았음(`git log HEAD..origin/main` 0건).
- 감사 모델: claude-opus-5-5

## 판정 요약
높음 0 · 중간 1 · 낮음 0. 고리 위젯, 메인 띠, 모달·설치·Gemini 카드 배선은 맞게 동작한다. 다만 사용자가 직접 누르는 「등록 새로고침」(Gemini 웹 MCP 카드)은 대기 중에도 아무 표시가 없다. 지시문은 「개별 사용자 동작을 화면별로 누락 없이」, 「누르면 바로 관련 위치에 회전 표시와 한국어 문구」를 요구한다.

## 지적

### 중간 — 「등록 새로고침」을 누르면 버튼만 꺼지고 고리·문구가 없다. 「빠른 로컬 읽기」라는 전제도 틀렸다
- 자리: `crates/teamproxy-gui/src/views/gemini_mcp.rs:107-112`(`registration_line`의 `(None, None) if ui.reading` 주석·분기), `:241-244`(`relay_line` 같은 규칙), `:438-441`(「등록 새로고침」 버튼, 라벨 고정), `state.rs:2534`(`GeminiMcpRecheck => self.gemini_mcp_read_task()`)
- 무엇이 틀렸나: 이 레인은 Gemini 상태를 「다시 읽을」 때 고리를 띄우지 않기로 했다(주석 「a quick local read」, 결과 파일 「제외: 풀 전환 때의 빠른 로컬 읽기」). 풀 전환·대시보드 복귀 때 깜빡이지 않게 하려는 결정이다. 그런데 같은 읽기 경로를 사용자가 직접 누르는 「등록 새로고침」 버튼(`Message::GeminiMcpRecheck`)도 탄다. 상태를 이미 아는 카드에서 이 버튼을 누르면, 읽기가 끝날 때까지 바뀌는 것은 버튼 비활성(`recheck_enabled: idle && !ui.reading`)뿐이다. 라벨은 그대로 「등록 새로고침」이고 고리도 「확인 중」 문구도 없다. 결과 파일의 「제외」 목록도 풀 전환만 적었고, 이 버튼을 점검한 기록은 없다.
- 근거:
  - 읽기는 로컬 파일만 읽는 것이 아니다. `backend::gemini_mcp_status()`(backend.rs:5581)가 `gemini_relay::status()`를 부르고, 이 함수는 `agy` 바이너리가 있으면 `SystemAgyRunner::with_timeout(bin, STATUS_AGY_TIMEOUT)`로 하위 프로세스를 실행한다(core `gemini_mcp/relay.rs:1830-1838`, `STATUS_AGY_TIMEOUT = 5s`, `:46`). 그래서 누른 뒤 최대 약 5초 동안 화면에 아무 반응이 없을 수 있다.
  - 레인이 넣은 시험도 이 동작을 그대로 확정한다. `registration_write_and_read_show_the_ring_until_they_end`의 「A re-read of a known state (pool select, back to the dashboard, 「등록 새로고침」) … no ring」, `every_busy_state_lays_out_with_its_ring_and_the_ring_goes_away`의 「re-read … adds no ring」(rings == 0).
- 고치는 방향: 자동 다시 읽기(풀 전환·복귀)의 「깜빡이지 않음」은 그대로 두고, 사용자가 누른 다시 읽기에만 표시를 붙인다. 가장 작은 수정은 뷰 안에서만 하는 것이다. 읽는 동안(`ui.reading`) 「등록 새로고침」 버튼 자리에 고리를 붙이고 라벨을 「확인 중…」으로 바꾼다(버튼은 이미 그동안 꺼져 있으니 자동 읽기 때도 바로 그 버튼 옆에서만 작게 돈다). 자동 읽기와 사용자 읽기를 완전히 나누려면 `GeminiMcpUi`에 누가 시작했는지 표시가 필요한데, 이것은 state.rs를 건드리므로 tp-gemini-thread와 겹치는지 먼저 본다. 주석의 「quick local read」도 `agy` 상태 조회(최대 5초)가 들어 있다는 사실에 맞게 고친다. 시험은 「알려진 상태에서 GeminiMcpRecheck → 버튼 근처 고리 1·문구 → 결과 도착 → 0」 하나를 넣는다.

## 확인함 (지적 없음)
- **자체 점검 파일**(`wait-teamproxy-1216.precheck.md`): 호출자 목록(`compose_root`·`cli_install_controls`가 3곳에서 쓰임·`gateway_add_body/import_tab/api_key_tab`는 `add_account_modal` 한 곳·`Tone`은 파일 안에서만)을 `git grep`으로 맞춰 봤고 사실이다. 시험 이름도 모두 실제로 있다. 「다시 읽기 = 고리 0」은 사실이지만 그 범위에 「등록 새로고침」 버튼이 들어간다는 점이 빠졌다(위 중간 지적).
- **시험 실행**(사본, 작업 트리 안 바꿈): `cargo test -p teamproxy-gui --bin teamproxy-gui` → `225 passed; 0 failed`. `cargo clippy -p teamproxy-gui --all-targets -- -D warnings` → exit 0.
- **새 시험이 고치기 전에도 실패하는지**: 임시 사본(`mktemp -d`)에서 `compose_root`의 `busy_slot`만 `empty_slot()`으로 되돌리고 `cargo test … busy_strip` 실행 → `busy_strip_shows_the_running_action_above_the_page_and_clears_when_it_ends`·`busy_strip_stays_after_the_confirm_dialog_closes` 둘 다 FAILED(mod.rs:842, :904). 기능이 없으면 시험이 잡는다. 나머지 새 시험은 새 기호(`busy`, `Tone::Busy`, `accounts_busy`)를 쓰므로 옛 코드에서는 컴파일되지 않는다.
- **바깥 가정(④) — iced 프레임 경로**: Cargo.lock은 `iced_winit 0.14.1`, `iced_widget 0.14.2`다. `iced_winit-0.14.1/src/lib.rs:815-817`이 매 프레임 `RedrawRequested(Instant::now())`를 UI로 보내고, `:962-968`이 UI가 돌려준 `redraw_request`를 `window.request_redraw`에 넘기는 것을 직접 읽었다. 고리를 감싸는 위젯 셋 모두 이벤트를 안쪽으로 넘긴다. `button::update`는 내용물 update를 먼저 부른다(button.rs:286). `scrollable`도 내용물 update로 넘긴다(scrollable.rs:807, 스크롤바를 끄는 동안에만 넘기지 않아 그사이 고리가 잠깐 멈춤, 무해). opaque·stack도 RedrawRequested를 잡아먹지 않는다. 그래서 「항상 중계」 버튼 안 고리와 스크롤 안 카드 고리도 돈다.
- **① 이미 쌓인 상태로 처음 그릴 때**: 앱이 시작될 때 자동 업데이트 확인(`check_is_auto`)에는 고리가 없다(`only_a_user_started_update_step_spins`). 시작할 때 자동으로 도는 CLI 상태 확인에는 고리가 있는데, 결과 파일이 그동안 원클릭 설치 버튼이 막힌다는 근거와 함께 결정으로 적어 두었다. 대기가 없는 창은 프레임을 요청하지 않는다(`update_line_spins_only_for_a_user_started_check`: `RedrawRequest::Wait`).
- **② 같은 길을 두 번째 돌 때**: `busy_strip_shows…`가 같은 `StartServer`를 성공·실패로 두 번 돌려, 띠가 다시 나타났다가 사라지는 것을 확인한다. 띠 칸은 늘 `[banner, busy, main_scroll]` 고정 자리라 위치 기반 Tree diff가 흔들리지 않는다. 기존 스크롤·모달 입력 보존 시험도 통과한다.
- **③ 순서가 반대일 때(늦게 온 응답)**: Gemini 카드에서 오래된 읽기·쓰기 응답을 무시하고 같은 결과가 두 번 와도 무시하는 시험이 있다(`registration_write_and_read…`의 stale 분기, `relay_install_and_always_relay…`의 두 번째 결과 None). 메인 띠는 기존 `busy_action`/`ActionFinished`를 그대로 쓴다(바꾼 것 없음).
- **중복 실행 차단·취소**: 버튼 비활성 규칙(`busy_action.is_some()`, `su.is_busy()`, Gemini 가드)은 그대로다. 모달 닫기 = 취소 뒤 `busy_action` 해제는 `modal_submit_shows_its_running_action_beside_the_button`이 확인한다.
- **가짜 진척 없음**: 고리는 비율·타이머를 그리지 않는다. 다운로드 %, 설치 로그 같은 실제 진척은 기존 줄 그대로다.
- **하드 제약**: 금지 확장자 파일 0개, diff 안 `cfg(target_os|unix|windows)` 0줄, 새 의존성 없음, 외부 네트워크 시험 없음(`example.invalid`만 쓰고 연결하지 않음).
- **지시문 위반 없음**: state.rs·backend.rs 0줄(tp-gemini-thread와 겹치지 않음), SDK·버전·설정·CLI·서버 동작 변경 없음, 배포 없음. 범위 밖 관찰(가져오기 제출 중 브라우저 로그인 탭 버튼이 막히지 않음)은 고치지 않고 보고로만 남겼다. 규칙에 맞다.
- **비용**: 대기 중에만 100ms마다 다시 그리고, 고리가 화면에서 빠지면 프레임 요청이 0이 된다. 브라우저 로그인 대기처럼 몇 분 이어질 수 있는 대기에서도 초당 10번 다시 그리는 정도라 문제 삼지 않았다.
- **띄운 프로세스**: 내 cargo test/clippy는 모두 끝났다(남은 pid 없음). 임시 사본 `/home/ciner/.hctmp.noindex/dr85pU/tmp.LVn4G8yD0u`는 규칙대로 지우지 않고 남겼다.

```hc-findings
중간	crates/teamproxy-gui/src/views/gemini_mcp.rs:107	「등록 새로고침」 사용자 다시 읽기(agy 조회 최대 5초)에 고리·문구가 없고 「빠른 로컬 읽기」 전제가 틀림
```
