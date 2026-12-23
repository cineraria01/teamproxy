# 감사 보고 — tp-unconfirmed4-1223 · de4787d4d7e90eff977b83a022e60456575ed793 (1차)

판정: **높음 0 · 중간 0 · 낮음 2** — 착지를 막을 것은 없다. 감사 모델 Opus 5.6 · high.

## 지적

### 1. [낮음] crates/teamproxy-cli/tests/cli_integration.rs:3333 — 시험 설명이 단언과 반대
- 무엇이: `reload_exit_code_and_text_follow_what_was_measured`의 설명은 「잴 것이 없는 풀은 실패가 아니다」인데, 표는 `targets: 0`에 종료 값 **1**을 요구한다(3353줄).
- 근거: 코드 대조. 동작은 지시문(「측정 0건이면 0이 아닌 값」), `finish_reload`의 설명, CLAUDE.md와 맞다. 틀린 것은 이 설명 한 줄뿐이다.
- 방향: 「잴 계정이 없는 풀도 CLI는 1」로 고친다.

### 2. [낮음] crates/teamproxy-gui/src/backend.rs:9458 — 빌드 폴더 위치에 기대는 시험이 다른 자리에 남음
- 무엇이: platform의 `only_lasting_executables_are_registrable`은 고쳐졌다. 그러나 같은 꼴의 `gui_registers_only_executables_that_will_still_be_there`와, 빌드한 바이너리로 `install`을 돌리는 CLI 통합 시험 9개는 빌드 폴더가 `$TMPDIR` 안이면 여전히 실패한다.
- 재현: `CARGO_TARGET_DIR=$TMPDIR/tgt`에서 GUI 1개, CLI 9개 실패(「임시 폴더의 실행 파일은…」). `TMPDIR`만 다른 폴더로 바꾸면 GUI 127/127, CLI 76/76 통과.
- 제품 결함이 아니고 전부터 있던 것이다. 지시문은 platform 시험 하나만 가리켰으므로 지시 위반도 아니다. 레인 보고의 「남은 것」에는 없다.
- 방향: GUI 시험은 분류 조건을 넣는 시험용 입구를 쓰거나, 빌드 폴더를 `$TMPDIR` 밖에 둔다는 전제를 적는다.

## 항목별 확인
- **미확인 1 · 2 (답 버림 · 시간대)**: 실측이 「못 봄」·「아님」이라 안 고친 것이 지시와 맞다. 해당 코드에 변경 없음.
- **3 앱 교체**: 복사본 확정 → 서명 확인 → 교체 → 부모 폴더 확정 → 삭제 순서. 확정에 실패하면 옛 번들이 제자리로 돌아가고, 그것도 실패하면 지우지 않고 위치를 알린다.
- **4 제공자 스위치**: 공식 문서 https://code.claude.com/docs/en/env-vars 원문을 받아 `CLAUDE_CODE_USE_*`를 모두 뽑았다. 제공자 스위치는 정확히 여섯이고 목록과 같다(나머지 하나는 PowerShell 도구). 빈 값을 미설정으로 읽는다는 것도 문서에 있다. `claude`를 띄우는 세 자리가 모두 같은 함수를 쓴다.
- **9 · 10 · 11 · 17**: 호출자까지 대조함. 앱과 CLI가 같은 규칙(`local_server_port`, `describe_reload`)을 쓴다.
- **12 · 13 한도 범위**: 한도 오류 · 429 · 옛 기록 읽기가 모두 `limit_reach`를 거친다. 5시간·주간·예산이 소진된 계정의 차단은 모드 잠금과 시각이 같아도 유지된다. 세 번째 갈래 없음.
- **15 보냄 여부**: 질문 전송은 `send_turn_once` 하나뿐이고 실행 직전에만 `SendLatch`를 지난다. 실제 `EGO_SCRIPT`를 가짜 API로 아홉 장면 돌렸다. 요청 전 네 장면에만 `notSent`가 있고, 요청 뒤 다섯 장면(성공 · 시간 초과 · 막힘 · 제어권 넘어감 · 넘기기 실패)에는 없다. 「보냈을 수 있음」이 빠지는 쪽의 오류는 찾지 못했다.
- **서비스 되돌리기**: 새 서비스 정지 → 데몬 복귀 → 전 등록 복원. 맥에서 이미 내려간 라벨의 `bootout`은 성공으로 처리되므로 두 번 불러도 거짓 실패가 나지 않는다. 못 되살린 것은 이름과 백업 위치가 오류 글에 실린다.
- **지휘가 더한 2건(키 가림 · 끊긴 기록 줄)**: 확인함.
- **자체 점검 파일**: 적힌 호출자 표와 EGO 장면이 사실과 맞다. 빠진 것은 위 지적 2.
- 금지 패턴(TODO · `#[ignore]` · `#[allow]` · 고정 sleep) 추가 없음, `Cargo.toml`·`Cargo.lock` 변경 없음.
- 바뀐 줄이 2,074줄로 권장 1,500줄을 넘는다. 레인이 보고했고 지휘가 중간에 2건을 더한 결과라 지적으로 세지 않았다.

## 깔리는 순간의 운영 상태
- ① 쌓인 상태: 확인함 — 2.0.45가 남긴 계정 전체 차단은 읽을 때 다시 판정된다(`an_old_whole_account_block_…`, 여섯 꼴). 끊긴 채 남은 접속 기록도 다음 기록이 붙지 않는다.
- ② 두 번째 실행: 확인함 — 끊긴 줄 뒤 연속 기록, 일부만 성공한 새로고침 뒤에도 옛 차단이 되살아나지 않는다. 등록이 이미 있는 재설치의 되돌리기 시험도 있다.
- ③ 순서 반대: 확인함 — 취소가 보내기 직전에 들어오면 질문이 나가지 않는다. 되돌릴 때 데몬이 전 등록보다 먼저 포트를 잡는다.
- ④ 바깥 가정: 환경 변수는 공식 문서로 확인. `systemctl --user show`의 두 칸 이름은 이 기계의 실제 출력으로 확인. 실제 EGO · launchd · schtasks · tailscale은 이 기계에서 못 봄(레인도 그렇게 적음).

## 돌린 시험 (임시 빌드 폴더, 전체 검증은 돌리지 않음)
- core · platform 전체 통과(593 · 15 · 195). server의 lifecycle · remote 75 통과.
- CLI 전체: 통합 시험 76은 `TMPDIR`를 바꿔 통과, 나머지는 그대로 통과. GUI `backend::` 127도 `TMPDIR`를 바꿔 통과.
- `cargo check --tests` platform: `aarch64-apple-darwin` · `x86_64-pc-windows-msvc` 통과. 맥 · 윈도 시험 실행은 못 함.
- 새 시험을 origin/main 코드에 얹음: `reload_exit_code_…` · `byok_addresses_…` · `claude_never_starts_…` · `an_entry_after_a_cut_line_is_kept` · `an_unfinished_key_is_hidden_…` 모두 실패함(기대대로). `other_pools_keep_…`는 통과(처음부터 지킴 시험이라는 레인 보고와 같음).

```hc-findings
낮음	crates/teamproxy-cli/tests/cli_integration.rs:3333	reload 시험 설명이 단언(잴 계정 0개는 종료 값 1)과 반대로 적힘
낮음	crates/teamproxy-gui/src/backend.rs:9458	빌드 폴더가 TMPDIR 안이면 실패하는 시험이 GUI 1개·CLI 9개 남음
```
