# 감사 atpw26q-vsd5iu (2차) — teamproxy-account-rename @ a84dc4c2fb0795b776019c55ec63df94bca680d4

- 감사자 모델: claude-opus-5-5 (읽기 전용 감사 레인)
- 범위: 앞 차수 이후 `git diff 8d8f905..a84dc4c` (5파일, +350/−114 — core config·account_manager·app_json, GUI main·state), 나머지 전체 diff(`origin/main...a84dc4c`)는 앞 차수에서 본 곳이라 짧게.
- 판정: **높음 0 · 중간 0 · 낮음 2**

## 돌려 본 것 (결과)
- HEAD 읽기 사본에서 바뀐 범위 시험만 실행
  (`cargo test -p teamproxy-core -p teamproxy-gui -p teamproxy-server -p teamproxy-cli -- rename identity load_config plan_oauth quota_snapshot escape keyboard sync_from_disk`):
  core 21 · GUI 10 · CLI 통합 2 · server lib 1 · proxy_integration 2 = **36 통과, 실패 0**.
- 새 시험이 고치기 전 코드에서 실제로 실패하는지: `git archive 8d8f905`로 꺼낸 임시 사본에 `plan_oauth_import_keeps_custom_renamed_name_on_relogin`을 그대로 붙여 실행 →
  ```
  assertion `left == right` failed: re-logging in without --name must preserve the user's custom account name
    left: "alice@example.com"
   right: "main [cine]"
  ```
  **실패 확인**. 잠금 시험(`load_config_never_clobbers_locked_writer_when_lock_times_out`)은 새 함수 `load_config_with_ops`를 써서 옛 코드에 그대로 붙일 수 없어 돌리지 않았다(앞 차수가 같은 장면을 옛 코드에서 재현해 실패시켰다).
- 작업 트리·브랜치는 건드리지 않았다. 띄운 프로세스 없음(`pgrep` 0건).
- 저장소 제약: `#[cfg(...)]` 추가 없음, 새 크레이트 없음, JS/TS/Py/Sh 추가 없음.

## 자체 점검(precheck) 대조
- 2차 절의 「고친 자리·그 시험」은 diff와 맞다. `find_index_by_identity` 호출 3곳(config.rs:1228, account_manager.rs:3710, app_json.rs:96)과 `same_account_identity` 남은 직접 호출(account_manager.rs:3133 sync 1단계, config.rs:1218 내부)은 `git grep`으로 맞춰 본 결과 사실이다.
- `859 passed` 등 전체 검증 숫자는 규칙대로 다시 돌리지 않았다(레인이 착지 때 돈다).
- 지휘 지시 (1)~(4)를 따랐다고 적었으나 이 감사 지시문의 지휘 지시 칸은 비어 있어 원문 대조는 못 했다. 결과(엄격한 id→uuid→name 단일 규칙, 저장 실패 전파, Captured Esc 분리, #5 유지)는 코드로 확인했다.

## 앞 지적 6건 — 고쳐졌나
| 앞 지적 | 결과 | 근거 |
|---|---|---|
| 중간 #1 잠금 실패 시 잠금 없이 저장 | **고쳐짐** | `load_config_with_ops`(config.rs:808~)가 잠금 실패면 쓰지 않고 `raw_cfg`를 돌려줌. 시험이 잠금 쥔 쪽의 `sk-NEW` 보존과 잠금 해제 뒤 id 저장을 확인 |
| 중간 #2 재로그인 시 이름이 이메일로 되돌아감 | **고쳐짐** | `plan_oauth_import`(config.rs:1414) `preferred_name → 기존 이름 → 이메일`. 옛 코드에서 실패·새 코드에서 통과 확인. CLI `login/import`·GUI 추가 모달 모두 `preferred_name`은 `--name`/입력값일 때만 넘김(`commands.rs:1642·2052`, `backend.rs:3990·4026`) |
| 낮음 #3 identity 규칙 불일치 | **고쳐짐(엄격 규칙으로 통일)** | 세 조회를 `find_index_by_identity` 하나로 모음. uuid 단계도 `target_id.is_none() \|\| item id 없음`일 때만 잡아 `same_account_identity`와 같은 답을 낸다. 양쪽 id가 다르면 uuid가 같아도 다른 계정 — 지휘가 고른 방향이고 시험(`sync_from_disk_identity_step1_and_step2_agree_when_ids_differ`)이 덮는다 |
| 낮음 #4 저장 실패를 버려 매번 새 id | **고쳐짐** | 잠금을 잡은 뒤 저장이 실패하면 `Err` 전파. 설정 폴더가 쓰기 불가면 `publish_lock_record`가 바로 오류 → 잠금 실패 분기로 가서 읽기는 계속된다(5초 기다림 없음, config.rs:1022 `?`). `doctor`는 `load_config_readonly` 유지 |
| 낮음 #5 업그레이드 과도기 옛 서버 | **그대로(지휘 결정으로 유지)** | 아래 낮음 B로 다시 적음 |
| 낮음 #6 Captured Esc가 추가 모달을 닫음 | **고쳐짐** | `EscapePressed { captured }` — captured면 모달 없을 때 인라인 편집 취소만. 시험이 captured Esc로 추가 모달이 안 닫힘을 확인 |

## 이번 고침이 새로 연 길

### [낮음 A] 잠금 실패 분기가 정규화 전 원본(빈 id·겹친 id)을 돌려줘, 그 순간 뜬 서버는 계정 id 없이 돈다
- 파일: `crates/teamproxy-core/src/config.rs:840-851` (`Err(err) => { ... Ok(Some(raw_cfg)) }`)
- 무엇: id 없는 옛 설정을 처음 읽는 순간 다른 쪽이 설정 잠금을 5초 넘게 쥐고 있으면, 서버는 `config_id`가 빈 `LiveAccount`로 뜬다. 이 상태에서 **첫 sync가 이름 바꾸기**면 sync 1단계가 빈 id → uuid → 이름으로 떨어져(uuid 없는 API 키 계정은 이름이 달라짐) 실행 중 계정을 지우고 2단계가 새로 더한다 — 이 레인이 막으려던 「삭제 + 새 계정」(사용량·「바로 쓰기」 고정 풀림)이 그 세션에 한해 다시 난다. 이름을 바꾸기 전에 한 번이라도 sync가 돌면 2단계가 `a.config_id = da.id`(account_manager.rs:3171)로 고쳐 넣으므로 스스로 낫는다. 원본에 겹친 id가 있으면(손 편집 복사) 같은 창에서 유령 계정이 남을 수도 있다.
- 왜 낮음: 잠금을 5초 넘게 쥐는 살아 있는 프로세스와 첫 이전(id 부여)이 겹쳐야만 열린다. 시험은 「빈 id를 돌려준다」까지만 덮고 그 뒤 서버 쪽 결과는 덮지 않는다.
- 운영 상태 ①(깔리는 순간): 해당 — 위 장면이 바로 ①의 창이다.
- 고치는 방향: 서버(`start_proxy_server` 등 상주 쪽)는 id가 비어 있으면 시작 직후 잠금을 다시 잡아 한 번 더 불러 오거나, sync 1단계에서 실행 중 계정의 `config_id`가 비었으면 디스크 쪽 이름 바꾸기 전에 id를 먼저 채우는 한 번의 재시도를 둔다. 덧대기보다 「서버는 id가 저장된 설정으로만 뜬다」를 한 곳에서 보장하는 편이 맞다.

### [낮음 B] (앞 낮음 #5, 지휘 결정으로 유지) 업그레이드 과도기에 옛 서버가 돌 때 새 CLI/GUI로 이름을 바꾸면 사용량·고정이 풀린다
- 파일: `crates/teamproxy-cli/src/commands.rs:2875` (`cmd_rename` → `notify_running_server_sync`), `crates/teamproxy-gui/src/backend.rs:3008`
- 무엇·근거: 앞 차수와 같다. 이번 커밋에서 바뀌지 않았다(precheck에 「지휘 지시대로 유지」).
- 운영 상태 ①: 해당(자동 업데이트로 바이너리만 바뀐 `pendingUpgrade` 구간).
- 고치는 방향: 상태 JSON에 `id`가 없으면 「서버 재시작 뒤 반영」으로 안내.

## 확인함 (지적 아님)
- 재로그인 이름 우선순위 변경으로, 이메일 없이 들어와 자리표시 이름(`account-1` 등)을 받은 계정은 다시 로그인해도 이메일로 승격되지 않는다. 사용자가 붙인 이름을 지키는 쪽이 지시문 의도에 맞아 지적하지 않는다.
- 잠금을 잡은 뒤 저장 실패를 `Err`로 올리면, 디스크가 꽉 찬 경우 같은 드문 상황에서 `load_config` 호출자(서버 시작·statusline·GUI)가 실패한다. 오류 원인이 메시지에 남고(`failed to persist normalized account ids to …`), 쓰기 불가 폴더는 잠금 단계에서 걸러져 읽기가 계속되므로 받아들였다.
- iced `text_input`은 Esc를 받으면 포커스를 풀고 이벤트를 잡는다 → 추가 모달 입력 중 첫 Esc는 포커스만 풀고, 두 번째 Esc(Ignored)가 모달을 닫는다. 앞 지적의 「입력 중 닫힘」은 사라졌다.

## 운영 상태 넷
- ① 이미 쌓인 상태: id 없는 옛 설정 첫 로드 — 잠금 성공 시 저장(시험), 잠금 실패 시 쓰지 않음(시험), 그 뒤 서버 쪽 결과 — **지적(낮음 A)**. 옛 서버+새 CLI — 지적(낮음 B).
- ② 두 번째 실행: 잠금 해제 뒤 다시 읽으면 id가 저장되고 값(`sk-NEW`) 유지 — 확인함(`load_config_never_clobbers_locked_writer_when_lock_times_out` 끝부분).
- ③ 순서 반대: 잠금 쥔 쪽이 먼저 쓰고 읽는 쪽이 나중에 와도 덮지 않음 — 확인함(같은 시험). 디스크 이름 바꾸기 뒤 sync 전 토큰·메타 저장은 `config_id`로 찾음 — 앞 차수 확인 그대로(이번 diff는 그 길을 바꾸지 않음).
- ④ 외부 서비스 가정: 이번 diff는 외부 API 동작을 새로 가정하지 않는다. iced Esc 동작은 iced 0.14 `text_input`의 Escape 처리(포커스 해제·capture)에 기댄다 — 레인의 GUI 단위 시험은 Message 단계만 덮으므로 실물 확인은 1차 precheck의 agent-desktop 조작이 근거다.

```hc-findings
낮음	crates/teamproxy-core/src/config.rs:850	잠금 실패 분기가 정규화 전 원본(빈·겹친 id)을 돌려줘 그 순간 뜬 서버는 첫 sync가 이름 바꾸기면 삭제·재추가
낮음	crates/teamproxy-cli/src/commands.rs:2875	업그레이드 과도기 옛 서버에 rename sync 시 이름 매칭으로 사용량·고정이 풀림(지휘 결정으로 유지)
```
