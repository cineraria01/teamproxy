# 감사 tp-build-login-url — 6b5f46a3a653fcbb25a9b1afb41ca40f2e7ede25 (1차)

판정: 높음 0 · 중간 0 · 낮음 0. 착지를 막을 것이 없다.
감사 모델: Opus 5.6(`claude-opus-5-6`). 기준 origin/main ad4ff76. 레인의 작업 트리는 읽기만 했다.

## 확인한 것
- **할 일 1**: `build_cursor_run_env`가 `CURSOR_WEBSITE_URL`을 준다. 값은 기존 상수이고, 사용자가 정한 값은 그대로 둔다. 부르는 곳은 `pool_cli_command`의 Cursor 갈래 하나다(commands.rs:2268). 같은 줄의 `env_clear()` 뒤에 넣으니 빠지지 않는다.
- **할 일 2**: `cmd_env`의 Cursor 갈래가 같은 함수의 값을 찍는다. `posix_single_quote`를 거쳐 `eval`해도 사용자 값이 실행되지 않는다.
- **할 일 3**: 설계 문서에 까닭과 함께 들어갔다. `cursorWebsiteUrl` 연결·리다이렉트·새 선택지·새 의존성·`#[allow]`·`#[ignore]`·고정 sleep은 없다. 바뀐 파일은 지시문의 네 개뿐이다.
- **이웃**: `CURSOR_API_ENDPOINT`를 주는 다른 자리는 `cursor_lane_env` 하나다. API 키로 도는 격리 레인이고 골든 시험이 환경을 고정하므로, 그대로 둔 판단이 맞다. README·docs/install에 `env` 출력을 적은 곳은 없다.
- **자체 점검**: 위 이웃 항목과 시험 항목은 적힌 대로다.

## 돌린 시험 (버리는 사본, CARGO_INCREMENTAL=0)
- 새 코드: `cli_integration`의 `cursor_login_page_stays_on_the_cursor_website`·`env_prints_the_port_of_the_running_server` 2 통과, `teamproxy-core --lib cursor` 20 통과. 실패 0.
- 옛 코드(ad4ff76)에 새 시험만 얹음: 통합 시험은 `env` 출력이 한 줄이라 실패, 단위 시험은 변수 없음으로 실패.
- 자체 점검이 「따로 돌지 않았다」고 적은 `run` 부분은 `env` 반복만 비운 사본으로 따로 돌렸다. 옛 코드에서 `["http://localhost:46115", "unset"]`로 실패한다. 즉 `run` 단언도 결함을 잡는다.

## 운영 상태 네 가지
- ① 쌓인 상태: 확인함(코드 읽기). 설정·상태 파일을 읽거나 쓰는 것이 늘지 않았다. 떠 있는 서버를 다시 띄울 필요 없이, 새 바이너리로 `run`하는 때부터 먹는다.
- ② 두 번째 실행: 확인함(코드 읽기, 사용자 값 유지 시험). `eval $(teambuild env)` 뒤에 `run`하면 물려받은 `https://cursor.com`을 그대로 쓴다. 결과가 같다.
- ③ 순서 반대: 해당 없음(루프·병합기와 무관).
- ④ 바깥 도구: 확인함. 공식 배포 꾸러미 두 판(2026.12.02-8b70b6c, 지금 설치되는 2026.12.29-c9d2c23, linux/x64)을 받아 **실행하지 않고** `index.js`를 읽었다.
  - 엔드포인트가 아는 값이 아니면 로그인 웹주소는 `CURSOR_WEBSITE_URL`, 없으면 엔드포인트의 origin이다. 증상·원인과 맞는다.
  - 환경 변수 값은 허용 목록을 거친다. `https://cursor.com`은 두 판 모두 허용된다.
  - 빈 값은 없는 것과 같게 읽혀 엔드포인트로 돌아간다. 레인이 빈 값을 기본값으로 바꾼 것은 404를 막는 데 필요한 처리다.

## 지적은 아니고 알아 둘 것
- 사용자가 `CURSOR_WEBSITE_URL`에 Cursor 로그인 사이트도 엔드포인트 자신도 아닌 주소를 정해 두면, cursor-agent가 그 값을 무시하고 다시 엔드포인트로 연다. 그 경우에는 404가 남는다. 「사용자 값은 그대로 둔다」는 지시문의 결정이고, 그런 값은 `--website-url`로 주라는 안내 글이 cursor-agent에 있다.

## 못 봄
- 실제 로그인 창이 열리는 화면: 이 기계에 cursor-agent가 설치돼 있지 않고, 시험이 실제 도구를 건드리지 않는 것이 지시다. 위 번들 읽기와 지휘의 맥 실측에 기댄다.
- 저장소 전체 검증: 규칙대로 돌리지 않았다. 레인의 「1,824 통과」는 다시 확인하지 않은 값이다.

```hc-findings
```
