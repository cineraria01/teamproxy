# 감사 tp-relay-env-off — 95dd3d2d3858d628bd357ab1a0ac667a45286be9 (1차, 읽기 전용)

감사자: Claude Opus 5.5 (effort high) · 기계 pro-m5max · 범위 `origin/main...95dd3d2` (6파일, +267/-32)

## 판정
높음 0 · 중간 0 · 낮음 1 — 착지해도 된다.

## 원 지시문 대조
| 지시 | 결과 |
|---|---|
| 1. `TEAMPROXY_GEMINI_RELAY`가 `off`/`0`/`false`(대소문자 무시)면 늘 `{}`, 그 밖·없음은 그대로 | 확인함 — `relay.rs:224` `relay_disabled_by_env`(trim 후 비교, 비 UTF-8·빈 값·`None`은 꺼지지 않음), `handle_pre_invocation_with_default` 맨 앞 가드(`relay.rs:250`) |
| 환경은 CLI 진입점 한 곳에서 읽고 core에는 값만 | 확인함 — `cmd_relay_hook`(`teamproxy-cli/src/gemini_mcp.rs:748`)에서 `std::env::var_os` 1회, core는 `Option<&OsStr>` 인자. 다른 호출자는 `git grep`으로 이 한 곳뿐(나머지는 core 단위 시험) |
| 늘 열린 채 실패(exit 0, 한 줄 JSON) 유지 | 확인함 — stdin은 여전히 끝까지 읽고 `{}`를 찍고 0으로 끝남(파이프 막힘 없음) |
| 2. 시험: off·OFF·0·false → `{}` / on·빈 값·없음 → 그대로 / CLI 실제 진입점 | 확인함 — core `handle_pre_invocation_respects_relay_env_opt_out`, CLI `cli_relay_hook_env_opt_out_overrides_default_and_session`(실제 `CARGO_BIN_EXE_teamproxy`에 환경을 주고 실행) |
| 3. README·CLAUDE.md 한 줄, GUI `RELAY_DEFAULT_ON_HINT`(자동 실행 포함·하나씩 처리) | 확인함 — README.md:146, CLAUDE.md core·cli 절, `views/gemini_mcp.rs:28` + 단언 3개 |
| 새 의존성·OS `cfg`·새 손잡이 없음 | 확인함 — Cargo 변경 없음, cfg 없음, 환경 변수 하나만 |
| 사용자 환경·판 번호 무변경 | 확인함 — diff에 판 번호·설정 파일 없음 |

## 돌린 것 (사본 + 복제한 target, 작업 트리 무변경)
- `cargo test -p teamproxy-core --lib gemini_mcp::relay` → 12 passed
- `cargo test -p teamproxy-cli --test gemini_mcp relay` → 3 passed (새 시험 포함)
- `cargo test -p teamproxy-gui --bin teamproxy-gui views::gemini_mcp` → 11 passed (좁은 폭 레이아웃 포함)
- `cargo clippy -p teamproxy-core -p teamproxy-cli -p teamproxy-gui --all-targets -- -D warnings` → 경고 0
- 순수 Rust 제약: `git ls-files '*.js' … ':!.claude/herdr-verify.sh'` → 0
- **변이 확인**(고치기 전 코드에서 실패하는지 — 시그니처가 바뀌어 옛 파일로는 컴파일 자체가 안 되므로 가드만 뺀 변이로 대신):
  - core 가드(`if relay_disabled_by_env … return {}`) 제거 → core 새 시험 `relay.rs:2229`에서 실패, CLI 새 시험 `tests/gemini_mcp.rs:1653`에서 실패
  - CLI가 환경을 넘기지 않게(`None`) 변이 → CLI 새 시험 `tests/gemini_mcp.rs:1653`에서 실패 (배선을 시험이 잡음)
  - 변이는 사본에서 `git checkout`으로 되돌림, `git status` 깨끗

## 자체 점검 파일
`tp-relay-env-off.precheck.md` 있음. 적힌 이웃(호출자 4곳·`build_agy_run_env`가 이 변수를 지우지 않음·`cli()` 시험 도우미 `env_remove`)과 시험 이름이 실제와 맞다. 범위 밖 flaky(`cursor_http1_agent_stream_first_frame_exhaustion_fails_over`) 1회 실패 후 재실행 통과도 앞선 감사들에서 본 기존 현상과 같다.

## 운영 상태 (깔리는 순간)
- ① 이미 쌓인 상태: 설치된 플러그인 `~/.gemini/config/plugins/teamproxy-gemini-relay/hooks.json`의 명령은 `"/Applications/TeamProxy.app/Contents/MacOS/teamproxy" agy gemini-mcp relay-hook` 그대로라 **플러그인 재설치는 필요 없다**. 다만 지금 깔린 앱은 `teamproxy 2.0.31`(이 변경 없음)이라 **이 커밋이 든 판이 배포·설치되기 전에는 `TEAMPROXY_GEMINI_RELAY=off`가 아무 효과가 없다**. 지금 이 맥에는 `gemini-relay-default.json`이 없어(항상 중계 꺼짐) 당장 새는 것은 없다 — 지휘는 새 판 설치 뒤에 「항상 중계」를 켜야 한다(확인함, 코드 결함 아님).
- ② 두 번째 실행: 훅은 상태를 쓰지 않는 순수 함수(옵트아웃 경로는 파일을 읽지도 않음) — 반복 실행 영향 없음(확인함, 시험이 같은 상태로 여러 번 호출).
- ③ 순서 반대: 해당 없음(병합기·대기열과 무관한 단일 프로세스 판단). 다만 위 ①의 「새 판 설치 → 항상 중계 켜기」 순서가 반대면 자동 실행이 중계된다.
- ④ 외부 동작 가정 — 「agy가 훅 프로세스에 자기 환경을 물려준다」: 실측 근거 — `ps`로 본 agy CLI는 각자 독립 프로세스이고 공유 데몬(language_server)을 쓰지 않으며(IDE `Antigravity.app`의 language_server만 따로 있음), 이 레인을 띄운 agy(pid 24812)와 그 자식 `teamproxy agy gemini-mcp serve`(pid 25308) 모두 환경에 `TEAMPROXY_GEMINI_RELAY=off`가 있다 → agy의 자식은 환경을 물려받는다. 훅 자체가 실제로 불리는 순간은 관찰하지 못했다(실제 agy 대화를 돌리면 계정·중계 상태를 건드리므로 하지 않음). IDE(`Antigravity.app`)가 같은 플러그인 훅을 쓰는 경우 IDE 쪽 환경은 이 변수로 제어되지 않는다 — 지시문 범위(자동 실행 CLI)와 맞음.

## 지적
1. **낮음** · `crates/teamproxy-gui/src/state.rs:2502` · 「항상 중계」를 켤 때 뜨는 알림 문구는 아직 「이제 모든 새 Antigravity 대화가 Gemini 웹으로 중계됩니다」뿐이라, 카드 안내(`RELAY_DEFAULT_ON_HINT`)에 새로 넣은 「자동 실행 포함·`TEAMPROXY_GEMINI_RELAY=off`로 끄기」와 맞지 않는다. 카드 안내가 늘 보이므로 사용자 피해는 작다(지시문 파일 목록 밖이라 레인이 일부러 남김 — 자체 점검에 적혀 있음). 고치는 방향: 다음에 GUI를 손볼 때 알림 문구에 같은 한 구절을 넣는다.

```hc-findings
낮음	crates/teamproxy-gui/src/state.rs:2502	항상 중계 켜기 알림 문구에 자동 실행 포함·TEAMPROXY_GEMINI_RELAY=off 안내가 없어 카드 안내와 어긋남
```
