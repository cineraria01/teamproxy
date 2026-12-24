# 감사 보고 — tp-forecast · 66b70f68a4cfde70aa43f426d5855dfbc2427f0a (1차, atqkl6x-vaddim)

판정: **높음 0 · 중간 5 · 낮음 1**. 모델: Claude Opus 5.6. 코드 수정·커밋 없음(재현은 임시 사본에서만).

계정 고르는 순서, 재시도 동작, 토큰·키 노출에서는 문제를 못 찾았다. 중간 다섯은 모두 예측·알림·고치는 버튼이 **사실과 다른 말을 하는 경우**이고, 다섯 다 재현했다.

## 중간

### 1. 5시간 창이 리셋되면 그 창이 없는 계정으로 읽어 24시간 「넉넉함」이라고 한다
- 자리: `crates/teamproxy-core/src/forecast.rs:146`, `:159` (`read_account`)
- 무엇이 틀렸나: 서버는 5시간 리셋 시각이 지나면 값을 비워 `session: null`, `fiveHourWindow: false`로 답한다(`account_manager.rs:4734`, `session_window_live`). 이것은 「지금 살아 있는 값이 없다」는 뜻이다. `read_account`는 「5시간 한도가 없는 계정」으로 읽고, 주간 값만 있으면 `Ready`(값을 다 앎)로 친다. 지시문 1의 「자료가 모자라면 모름, 넉넉하다고 하지 않는다」에 어긋난다.
- 재현: 진짜 `AccountManager`(Claude, 5시간 99%·주간 10%)를 리셋 시각까지 기다린 뒤 `build_teamproxy_status` → `from_status` → `forecast`. 앞 기록은 5시간 창을 시간당 33%로 써서 3시간 만에 다 찬 것으로 넣었다.
  - 리셋 뒤 실제 상태: `session=null fiveHourWindow=false stale=false usable=true` → `Ready`, 창 `[없음, 주간 10%]`
  - 예측: `Available 0~1440분`
  - 같은 기록에서 5시간 창을 0%로 알려 주면: 185분 뒤 멈춤, 그 뒤로 5시간마다 멈춤(다섯 번)
- 언제까지 틀리나: 그 계정의 다음 응답이 새 5시간 값을 주거나, 값이 30분 넘게 묵어 `stale`이 될 때까지. 막 풀린 풀에서 바로 「넉넉함」이 보인다.
- 고치는 방향: 기록에 그 계정의 5시간 창이 있었으면 리셋 뒤에는 `used 0 · 리셋 없음`(첫 사용 때 시작)으로 이어 가고, 기록으로도 알 수 없으면 `Unmeasured`로 둔다. 5시간 창이 정말 없는 로그인도 있으니(`core_contracts.rs:305`) 상태 한 장만으로 단정하지 않는다. 진짜 상태 JSON으로 리셋 직후를 보는 시험이 필요하다.

### 2. Codex에서는 「새 이름으로 바꾸기」를 눌러도 요청이 계속 실패하고, 「손볼 곳」에서는 사라진다
- 자리: `crates/teamproxy-gui/src/backend.rs:3887`·`:3906`, 숨기는 곳 `crates/teamproxy-core/src/account_manager.rs:686`
- 무엇이 틀렸나: 버튼은 `modelFallbacks`를 쓰고 「앞으로 「새 이름」로 보냅니다」라고 말한다. 그런데 Codex의 400 「모델 미지원」은 다시 보내지 않고 그대로 돌려준다(`proxy.rs:3873-3893`). 대체 모델은 모든 계정이 그 모델로 막힌 뒤에만 쓰인다. 막힘 표시는 30분(`CODEX_MODEL_UNSUPPORTED_TTL_MS`)이면 풀리므로 실패가 되풀이된다(되풀이는 코드로 본 것). 대체 목록이 생기는 순간 `still_failing`이 거짓이 되어 실패 줄은 숨는다.
- 재현: 계정 3개 Codex 풀, `modelFallbacks {gpt-old: [gpt-new]}`, `gpt-old`로 다섯 번 요청.
  ```
  1번째 400 · 손볼 곳 []
  2번째 400 · 손볼 곳 []
  3번째 400 · 손볼 곳 []
  4번째 200 · 손볼 곳 []
  5번째 200 · 손볼 곳 []
  ```
- 시험 빈 곳: 대체 모델 시험은 Anthropic뿐이고, Codex 시험은 제안까지만 본다.
- 고치는 방향: 이름을 바꾼 모델은 처음부터 새 이름으로 보내거나, Codex에는 이 버튼 대신 「모델 이름 복사」를 준다. 적어도 실패가 이어지면 줄을 숨기지 않는다. 재시도 규칙(POST 재전송 금지)은 그대로 둔다.

### 3. 사용자가 계정을 모두 꺼 둔 풀을 「멈췄습니다」라고 하고, 다른 풀의 진짜 멈춤을 가린다
- 자리: `crates/teamproxy-core/src/forecast.rs:368-369`, 쓰는 곳 `crates/teamproxy-gui/src/outlook.rs:153`
- 무엇이 틀렸나: 계정이 모두 `Off`면 `serving()`은 「모름」이라고 답해 알림을 안 내는데, `forecast()`는 24시간 내내 `Stopped`를 만든다. 두 판단이 어긋난다. `first_stop`은 가장 이른 멈춤 하나만 고르므로, 안 쓰려고 꺼 둔 풀이 화면 첫 줄과 트레이 한 줄을 계속 차지한다.
- 재현: Codex는 한도가 차 2시간 뒤 풀림, Claude는 유일한 계정이 꺼짐.
  - 트레이: `Claude 멈춤`(Codex 없음)
  - 첫 줄: `Claude가 멈췄습니다` / `24시간 안에는 풀리지 않습니다. 24시간 안에 멈추는 다른 풀: Codex.`
- 고치는 방향: 켜진 계정이 없는 풀은 예측하지 않고(`serving()`과 같은 답) 「켜진 계정이 없습니다」로 보인다. 꺼 둔 풀과 실제 멈춤이 함께 있는 시험을 더한다.

### 4. Cursor가 포함 사용량을 넘기면 계속 쓰이는데도 「멈췄습니다」라고 하고 알림까지 낸다
- 자리: `crates/teamproxy-core/src/forecast.rs:166`, `:335`
- 무엇이 틀렸나: 계정 관리자는 Cursor·Grok을 사용률로 막지 않는다(`account_manager.rs:4782`가 늘 `false`). 포함 사용량 100%여도 `usable: true`로 계속 고른다. 예측은 모든 풀에 「기준을 넘으면 못 씀」을 적용한다. 그래서 같은 상태에서 `serving()`은 쓸 수 있음, 예측은 멈춤이 된다.
- 재현: `update_cursor_usage(utilization 1.0, 주기 끝 9일 뒤)` → 진짜 상태 JSON → `ForecastBook::observe`
  ```
  usable=true · standing=Ready serving=Some(true)
  예측 Stopped 0~1440분
  알림 StopsSoon { at: 지금, resumes_at: None }
  ```
  사용자는 「곧 멈춥니다 … 24시간 안에는 풀리지 않습니다」 알림을 받지만 프록시는 그 계정을 계속 고른다.
- 고치는 방향: 서버가 `usable: true`라고 한 계정은 지금 멈춘 것으로 치지 않는다. 사용률로 막지 않는 풀은 기준 넘음을 멈춤의 근거로 쓰지 않고 「모름」으로 둔다.

### 5. 앱이 5시간 넘게 꺼졌다 켜지면 같은 멈춤을 또 알린다
- 자리: `crates/teamproxy-core/src/forecast.rs:452` (`Told::next`)
- 무엇이 틀렸나: 마지막으로 본 지 5시간이 넘으면 `Told`를 통째로 비운다. 멈춤이 아직 안 끝났어도 「이미 알렸다」는 기록이 사라진다. 지시문 2의 「같은 일로 되풀이해 알리지 않는다」와 이 구조체의 설명(다시 켜도 한 번)에 어긋난다. 밤에 노트북을 닫는 사람은 주간 한도 하나로 아침마다 알림을 받는다.
- 재현: 리셋이 72시간 뒤인 주간 한도 하나, 매일 10시간 꺼짐.
  ```
  0시간째 Stopped · 24시간째 Stopped · 48시간째 Stopped
  ```
- 시험 빈 곳: `a_warning_that_wavers_…`는 「며칠 뒤 풀렸음을 알리지 않음」만 보고, 아직 멈춰 있는 경우는 안 본다. 재시작 시험은 끊긴 시간이 없다.
- 고치는 방향: 멈춤을 실제 리셋 시각(24시간 밖이어도)으로 알아보고, 그 시각이 안 지났으면 오래 못 봤어도 기록을 남긴다. 오래된 「풀렸음」만 버린다.

## 낮음

### 6. 적중률 문구가 확인한 횟수를 멈춘 횟수처럼 말한다
- 자리: `crates/teamproxy-gui/src/views/forecast.rs:169`
- `score.stops`는 (예측 시각 × 뒤의 매시각) 짝의 수라, 멈춤 한 번이 여러 번 세어진다. 레인 시험 `past_forecasts_are_scored_…`에서도 48시간에 5시간 창이 많아야 열 번 도는데 `stops > 100`을 기대한다. 화면은 「실제로 멈춰 있던 120번 중」처럼 말해 멈춤이 120번 있었다고 읽힌다.
- 고치는 방향: 「멈춰 있던 때를 확인한 n번 중」처럼 쓰거나 멈춤을 한 번씩 센다.

## 깔리는 순간의 운영 상태
- ① 처음 돌 때: 기록 파일이 없으면 한 시간 동안 「모름 · 사용 속도를 재는 중」 — 확인함(시험 `too_little_or_old_data…`, 코드). 옛 서버에 새 앱이면 새 칸이 없어도 읽힘 — 확인함(`troubles_from_status`에 빈 값). 이미 꺼 둔 풀이 있으면 — **지적 3**. 이미 포함 사용량을 넘긴 Cursor면 — **지적 4**.
- ② 두 번째 돌 때: 저장했다 바로 다시 읽으면 되풀이 없음 — 확인함(`a_stop_and_its_end…`). 5시간 넘게 끊겼다 돌면 — **지적 5**. 이름 바꾸기 두 번은 같은 결과 — 확인함(`a_renamed_model…`).
- ③ 순서가 반대일 때: 늦게 온 옛 답은 `apply_snapshot`·`apply_selected_pool_update`의 순번 검사 뒤에만 예측에 들어감 — 확인함(코드).
- ④ 바깥 서비스 가정: 리셋 뒤 상태 값의 뜻을 잘못 봄 — **지적 1**. Codex가 대체 모델로 바로 넘어간다고 봄 — **지적 2**. 실제 운영체제 알림이 뜨는 모습은 레인도 이 감사도 못 봤다(사용자 화면에 띄우지 않으려고 돌리지 않음).

## 확인한 것
- 자체 점검 파일이 있고, 거기 적힌 시험은 돌린 묶음 안에서 통과한다. 위 다섯 장면은 빠져 있다.
- 시험(전체 검증 스크립트는 돌리지 않음): core 596 · core_contracts 15 · forecast 11 · gui 339 · proxy_integration 75 · server의 remote 19 · platform의 알림 5 · testkit 통과. 실패 0.
- clippy `-D warnings`(바뀐 네 크레이트, 시험 포함) 통과. platform의 Windows 대상 check 통과.
- 옛 코드 대조: 새 서버 시험 셋을 origin/main에 얹으면 셋 다 실패한다(`modelFailures` 없음).
- 계정 고르기(`selection_compare`·`acquire_*`)는 바뀐 줄이 없다. 상태에 더한 것은 모델 이름·횟수·시각·제안과 `switchThreshold`뿐이고, 토큰·요청 내용이 없음을 원격 답까지 시험이 본다. 기록 파일은 계정 식별자(없으면 이름의 해시)·우선순위·비율·리셋 시각만 남긴다.
- 알림 글은 세 운영체제 모두 인자나 환경 변수로만 넘어간다(코드·시험).
- 레인이 찍은 1280×800 어두운·밝은 첫 화면을 봤다. 채운 버튼은 하나이고 실명·실제 이메일은 없다.
- 바뀐 줄 약 2,500줄로 목표 1,500줄을 넘겼다. 레인이 이유와 함께 보고해 지적으로 세지 않았다.
- 감사가 띄운 프로세스는 모두 끝났다.

```hc-findings
중간	crates/teamproxy-core/src/forecast.rs:159	5시간 창이 리셋된 계정을 그 창이 없는 계정으로 읽어 24시간 「넉넉함」이라고 한다
중간	crates/teamproxy-gui/src/backend.rs:3887	Codex에서 「새 이름으로 바꾸기」 뒤에도 계정마다 400이 나고 「손볼 곳」에서는 사라진다
중간	crates/teamproxy-core/src/forecast.rs:368	계정을 모두 꺼 둔 풀을 「멈췄습니다」라고 하고 첫 줄·트레이에서 다른 풀의 멈춤을 가린다
중간	crates/teamproxy-core/src/forecast.rs:166	포함 사용량을 넘긴 Cursor가 계속 쓰이는데도 「멈췄습니다」라고 하고 알림을 낸다
중간	crates/teamproxy-core/src/forecast.rs:452	앱이 5시간 넘게 꺼졌다 켜지면 끝나지 않은 같은 멈춤을 또 알린다
낮음	crates/teamproxy-gui/src/views/forecast.rs:169	적중률 문구가 확인한 횟수를 멈춘 횟수처럼 말한다
```
