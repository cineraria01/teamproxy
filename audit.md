# 감사 atq3eip-l7dud9 — tp-relay-model-shortcuts @ b1d4a7f1140274566eb46c68943bbbc3d5253c33 (3차, 읽기 전용)

- 감사자: Claude Opus 5.5.
- 원 작업 트리(`/Users/cineraria/src/teamproxy.wt/tp-relay-model-shortcuts`)는 읽기만 했다. HEAD가 b1d4a7f인 것을 확인했다.
- 시험과 뮤테이션은 `git archive b1d4a7f`로 푼 임시 사본(`mktemp -d`)에서만 돌렸다. 띄운 상주 프로세스는 없다.
- 범위: 앞 차수 이후 바뀐 것(`git diff 3d15d5a..b1d4a7f`)은 `relay.rs` 1파일, +229/−6이다. 앞 차수에서 확인한 나머지 범위(`origin/main...b1d4a7f`)는 바뀌지 않아 짧게만 다시 봤다.

## 판정 요약
높음 0 · 중간 0 · 낮음 1.

2차 지적 4건은 모두 고쳐졌다.
- 지적 1(중간, 잠금 시험 없음)은 새 동시성 시험이 지킨다. 잠금 셋과 잠금 안 재확인을 하나씩 빼 보니 넷 다 새 시험이 잡았다.

남은 것은 하나다.
- 새 대기 시간 60초가 가장 나쁜 경우의 다단계 agy 실행(최대 75초)보다 여전히 짧다.
- 결과는 오류 문구가 나오는 것뿐이고 데이터는 깨지지 않는다. 그래서 낮음이다.

## 2차 지적별 확인

| 2차 지적 | 결과 | 근거 |
|---|---|---|
| 1 [중간] 플러그인 작업 잠금을 덮는 시험 없음 | 고침 ✔ | `plugin_op_lock_serializes_install_uninstall_and_rechecks_refresh`(`relay.rs:3814`). 아래 뮤테이션 A~D가 모두 실패한다 |
| 2 [낮음] precheck의 시험 이름 오기 | 고침 ✔ | 3차 precheck가 실제 이름(`…_refuses_malformed_json`, `refresh_if_installed_updates_model_skills_prunes_stale…`)으로 고쳤다. 새 시험 이름도 실제와 같다 |
| 3 [낮음] 잠금 대기 10초가 짧음 | 일부 고침 | `PLUGIN_OP_LOCK_TIMEOUT` 60초와 「다른 중계 플러그인 작업이 진행 중입니다 — 잠시 뒤 다시 시도하세요」 문구를 넣었다. 다만 가장 나쁜 경우보다 짧다 → 아래 지적 1 |
| 4 [낮음] SKILL이 `parsed_effort`·`effort_error`를 쓰지 않음 | 고침 ✔ | `render_skill_effort_md`·`render_skill_model_md`의 1~2단계가 두 값을 먼저 읽는다. 키 이름이 훅이 넣는 `parsed_effort=`·`effort_error=`(`relay.rs:1881–1889`)와 같다. 생성된 SKILL.md에 두 단어가 있는지도 시험이 단언한다 |

## 돌린 것 (근거)
- `cargo test -p teamproxy-core --lib gemini_mcp`: 99 통과 / 0 실패(2차의 98에 새 시험 1개가 더해졌다).
- `cargo test -p teamproxy-testkit --test timing_lint`: 4 통과. 새 시험은 `HANG_GUARD`·`NEVER_HAPPENS`와 `mpsc` 게이트만 쓴다. 고정 sleep은 없다.
- `cargo clippy -p teamproxy-core --all-targets -- -D warnings`: 통과.
- 새 시험을 15번 반복해 돌렸다: 15/15 통과, 흔들림 없음.
- 뮤테이션은 임시 사본에서 하나씩 적용했고, 끝난 뒤 원본과 같은지 `diff`로 확인했다.

  | 뮤테이션 | 결과 |
  |---|---|
  | A `install_with_models`의 잠금 제거 | 실패 ✔ `install_with_models must block while the plugin op lock is held` |
  | B `refresh_if_installed_with`의 잠금 제거 | 실패 ✔ `refresh_if_installed_with must wait for uninstall_with's plugin op lock` |
  | C 잠금 안 재확인 제거 | 실패 ✔ `refresh must re-check under the op lock and return None after concurrent uninstall` |
  | D `uninstall_with`의 잠금 제거 | 실패 ✔ (B와 같은 단언) |

- 같은 프로세스의 다른 스레드도 실제로 기다린다. `acquire_config_lock`은 같은 pid가 쥔 잠금을 버려진 잠금으로 보지 않는다(`config.rs:1036`). 그래서 이 시험이 프로세스 사이의 직렬화 경로를 그대로 탄다.
- 60초 대기가 화면을 멈추지 않는다: GUI의 scan·설치·해제는 모두 `tokio::task::spawn_blocking` 안에서 돈다(`backend.rs` `gemini_accounts_scan`·`gemini_relay_set_installed`). CLI는 그 명령만 기다린다.
- 하드 제약: 새 `#[cfg(target_os|unix|windows)]` 0건, Cargo.toml·Cargo.lock 변경 0건, 스크립트 파일 0건. 이번 diff는 `relay.rs` 하나다.

## 지적

### 1. [낮음] 플러그인 잠금 대기 60초가 가장 나쁜 경우의 다단계 agy 실행(75초)보다 짧음
- 위치: `crates/teamproxy-core/src/gemini_mcp/relay.rs:57` (`PLUGIN_OP_LOCK_TIMEOUT`). 주석은 「wait longer than a full multi-step run」이라고 적었다.
- 무엇이 틀렸나: 잠금을 쥔 동안의 agy 호출은 각각 최대 `DEFAULT_AGY_TIMEOUT`(15초)이다.
  - `install_with_models`: `validate` → (flash 대체 시) `validate` 한 번 더 → `install` → `enable` → `status_with`의 `list`. 최대 5번, 75초다.
  - `refresh_if_installed_with`: 잠금 안 `list` → `validate`×2 → `install` → `list`. 역시 최대 75초다.
  - 그래서 agy가 매번 시간 끝까지 걸리는 드문 경우, 겹친 쪽이 60초 뒤에 「다른 중계 플러그인 작업이 진행 중입니다」로 실패할 수 있다.
- 영향: 데이터 손실은 없다. 안내 문구대로 다시 하면 된다. 실제 agy 호출은 보통 1초 안팎이라 드물다.
- 고치는 방향 (둘 중 하나):
  - 대기 시간을 `DEFAULT_AGY_TIMEOUT * 6`처럼 단계 수에서 계산한다.
  - 주석을 「보통 경우를 덮는다」로 고친다.

## 운영 장면 (①~④)
- **① 깔리는 순간 이미 쌓인 상태**
  - 이번 변경은 잠금 대기 시간, 오류 문구, SKILL 문서 문구, 시험뿐이다.
  - 이미 설치된 플러그인의 SKILL.md는 다음 `relay install` 또는 계정 scan이 갱신할 때 새 문구로 바뀐다. 그때까지는 옛 문구로 동작하고, 옛 문구도 CLI가 `parse_strict`로 강도를 검증하므로 결과가 틀리지 않는다. 확인함: 2차 감사의 판단 그대로이고, README에도 안내가 있다.
  - 앞 실행이 남긴 잠금 파일은 죽은 pid면 회수된다. 확인함: `config.rs:1036`, 그리고 시험이 끝에 잠금 파일이 남지 않는지 단언한다.
- **② 두 번째 실행**: 새 시험이 같은 cfg에서 설치 → (해제 ∥ 갱신) → 설치 → 해제를 차례로 돌린다. 잠금 파일은 매번 풀리고, 상태도 이어진다. 확인함.
- **③ 순서가 반대일 때**: 해제가 먼저 잠금을 쥐고 갱신이 빠른 확인을 통과한 경우가 바로 시험의 시나리오 2다. 갱신은 잠금 안에서 다시 확인하고 `Ok(None)`을 돌려주며, 플러그인을 다시 설치하지 않는다. 확인함: 뮤테이션 B·C·D.
- **④ 외부 동작 가정**: agy 호출 형태는 바뀌지 않았다. 60초 대기는 「agy 한 번이 최대 15초」라는 우리 쪽 상한에서 나온 값이다. 실제 소요는 재 보지 않았다 → 지적 1.

```hc-findings
낮음	crates/teamproxy-core/src/gemini_mcp/relay.rs:57	플러그인 잠금 대기 60초 < 최악 다단계 agy 실행(5회×15초=75초) — 주석 주장과 다르고 드물게 대기 대신 실패
```
