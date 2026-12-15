# 감사 audit-atq3rz4-6dtsj7 — tp-gemini-thread @ 416d7a31f4dbb31e446a7624529112e37ae9d899 (2차, 읽기 전용)

- 감사자: Claude Opus 5.5 (pro-m5max, 읽기 전용 사본, HEAD 416d7a3). 원래 작업 트리는 읽기만 했고 HEAD 416d7a3·변경 없음을 확인했다.
- 범위: 앞 차수 이후 고침 `git diff 3f3af90..416d7a3`(5개 파일 +888/−208: relay.rs·web.rs·ego.rs(시험용 가짜)·CLI gemini_mcp.rs·tests/fake_agy_cli.rs). 전체 `origin/main...416d7a3`(19개 파일)은 1차에서 본 곳이라 짧게 다시 훑었다.
- 판정: **높음 0 · 중간 0 · 낮음 1**

## 돌린 것
- `cargo test -p teamproxy-core gemini_mcp` → **124 passed, 0 failed**
- `cargo test -p teamproxy-cli --test gemini_mcp --test fake_agy_cli` → **42 passed + 4 passed, 0 failed**
- `cargo clippy -p teamproxy-core -p teamproxy-cli --all-targets -- -D warnings` → 경고 0, 종료 0
- 빌드는 `mktemp -d` 임시 target 폴더에서 했다. 사본 `git status` 깨끗, 남긴 cargo·rustc 프로세스 없음. 전체 검증(herdr-verify)은 지시대로 돌리지 않았다.
- 고치기 전 코드에서 새 시험이 실패하는지: 새 시험은 바뀐 시그니처(`save_session_thread_with`에서 `default_path`를 뺌)와 새 API(`save_session_thread_if_unchanged`·`staged_plugin_needs_refresh`·가짜 EGO `mutate_session_on_turn`)를 불러, 3f3af90에서는 컴파일되지 않는다. 지적 1의 옛 동작은 1차 감사에서 3f3af90 사본에 재현 시험을 넣어 실패를 확인했다(앞 보고서의 출력). 이번 시험은 같은 장면(기본값 ON → 짝 저장 → 기본값 OFF → 훅 `{}`)을 그대로 단언한다.

## 앞 차수 지적 확인
| # | 앞 등급 | 결과 | 근거 |
|---|---|---|---|
| 1 | 중간 | **고쳐짐** | `relay.rs` `RelayStateWire`: 대화별 설정이 없으면 짝 저장이 `thread`·`updatedAtMs`만 쓴다(`enabled`·`account`·`model`·`effort` 없음). 훅 `handle_pre_invocation_with_default`(relay.rs:2508)는 `has_preference()`가 아니면 전역 기본값을 본다. 시험 `save_session_thread_keeps_default_dynamic_preserves_explicit_and_refuses_broken_or_symlinks`가 다음을 단언한다: 기본값 모델 변경이 반영된다(`model=id-neon`). 기본값을 끄면 `{}`가 된다. 반대 방향(OFF → 저장 → ON)도 확인한다. `{}`·깨진 JSON·심볼릭 링크는 거절한다. 명시 설정(`relay on/off/effort`)은 그대로 보존된다. |
| 2 | 낮음 | **고쳐짐** | `web.rs` `send_turn_with_continuation`: 저장 오류가 나도 `Ok(TurnAnswer)`로 답을 그대로 돌려주고, `thread_reason`에 「다음 턴 이어 쓰기 저장 실패(…)」를 싣는다. 오류 글에 경로는 없다(relay 쪽 오류 문구가 모두 경로를 빼고 쓴다). 시험 `post_answer_save_failure_keeps_answer_and_concurrent_relay_new_is_not_revived` |
| 3 | 낮음 | **고쳐짐** (방향 둘 가운데 「13이면 짝을 지우지 않음」을 택함) | `classify_thread_not_found_failure`: 5·10·404는 확정 없음으로 보고 짝을 지운 뒤 새 대화를 연다. 13 + 빈 cid는 짝을 지우지 않고 새 대화로 한 번만 다시 보낸다. 다시 보낸 턴이 성공하면 CAS 저장(expected = 옛 짝)으로 새 짝이 덮인다. 실패하면 옛 짝이 그대로 남는다(`threadCode13ThenFail500` 시험). |
| 4 | 낮음 | **고쳐짐** | `staged_plugin_needs_refresh`가 설치된 경우에만(`st.installed &&`) 판단한다. `/gemini-web-new` 스킬이 없거나 `plugin.json` version이 `CARGO_PKG_VERSION`과 다르면 `relay status`가 `needs_plugin_refresh: true`와 안내 글을 낸다. plugin.json version은 스테이징 때 `env!("CARGO_PKG_VERSION")`로 쓰인다(relay.rs:1228). 그래서 판 번호를 올린 뒤 scan·install 전까지 안내가 뜨는 것이 의도대로다. `fake_agy_cli` 시험이 true → 재설치 → false를 단언한다. |
| 5 | 낮음 | **고쳐짐** | `save_session_thread_if_unchanged`는 같은 잠금 안에서 디스크의 짝과 턴 시작 때 읽은 짝(`raw_saved_thread`, 유효성 거르기 전 값)을 비교한다. 같을 때만 덮는다. 가짜 EGO가 `executeSubscription` 도중 `clear_session_thread`를 부르는 시험으로, 지운 짝이 되살아나지 않고 다음 턴이 `new`인지 확인한다. |

## 고침이 연 길 점검 (호출자·운영 장면)
- **호출자**: `save_session_thread_with`의 비시험 호출자는 0건이다(web.rs는 `save_session_thread_if_unchanged`만 쓴다). `with_relay_state_dir`의 바뀐 시그니처를 CLI·GUI가 부르는 곳은 없다(`git grep`). `read_session_state` 비시험 호출자는 web.rs:1119 하나이고 `thread`만 쓴다. 짝 전용 파일을 `enabled=false`로 펼쳐도 영향이 없다. GUI·CLI는 대화별 파일을 나열하거나 읽지 않는다(전역 기본값 파일만 읽는다). `write_session_state`가 이제 잠금을 잡지만 비시험 호출자는 없다.
- **① 이미 쌓인 상태**: main(v2.0.35)의 대화별 파일은 모두 `enabled`가 있으므로 명시 설정으로 그대로 읽힌다. 짝 전용 파일은 이 레인 전에는 없었다. 3f3af90은 착지하지 않아, 기본값이 굳은 파일이 운영에 남아 있을 수 없다. 확인함.
- **② 두 번째 실행**: `relay new`를 두 번 하거나 파일이 없는 키에 하면 파일을 만들지 않는다. 짝 전용 파일에 `relay new`를 하면 파일을 지워 기본값으로 돌아간다(`clear_session_thread_clears_only_thread_and_never_creates_missing_file`). 같은 키로 두 턴을 보내면 continued다. 확인함.
- **③ 순서 반대**: 턴 도중 `relay new`가 오면 CAS가 막는다(시험 있음). 턴 도중 `relay on/off/effort`가 오면 짝을 보존한 채 명시 파일로 바뀌고, 저장은 같은 짝을 보고 명시 설정을 지킨다(`persist_thread_wire_unlocked`의 `has_preference` 갈래). 이 갈래는 읽어서 확인했고 시험은 relay 단위 시험(명시 파일 보존)이 덮는다.
- **④ 바깥 가정**: code 13 + 빈 cid 해석은 1차와 같다(레인 실측: 지운 대화·가짜 ID → 13). 이번에는 짝을 지우지 않으므로, 해석이 틀려도 문맥을 잃는 일이 없어졌다. 13일 때 한 번 다시 보내는 것(보낸 뒤 재전송 1회)은 지시문의 「대화 없음 → 새 대화 1회」 규칙 안이다. 확인함.
- **옛 판 바이너리**: 옛 판(main)의 `RelaySessionState.enabled`는 필수 칸이다. 그래서 짝 전용 파일을 옛 판 훅이 읽으면 오류가 나고, 그 대화만 중계를 하지 않는다(실패해도 닫히지 않는 쪽, `{}`). 판을 되돌리거나 바이너리 판이 섞일 때만 생기고 데이터 손실은 없어서 지적하지 않는다.

## 지적

### 1. 낮음 — `crates/teamproxy-core/src/gemini_mcp/web.rs:1066` 상태 파일이 깨지면 그 대화는 막히는데, 안내가 고칠 길을 알려 주지 않는다
- **무엇이 틀렸나**: 지적 2를 고친 뒤 답은 보존된다. 그러나 깨진 대화별 파일은 그대로 남는다. 그 뒤 같은 대화 키로 오는 턴은 `ask_turn_detailed`의 `read_session_state`(web.rs:1119)에서 `NeedsUser`로 끝나고, 훅은 오류를 「중계 안 함」으로 처리한다. `/gemini-web-new`(`relay new`)도 깨진 JSON을 거절한다(`clear_session_thread_with` → `read_session_wire` 오류). 그래서 사용자가 고칠 방법은 파일을 손으로 지우는 것뿐인데, 오류·안내 글에는 경로가 없다(경로를 빼는 규칙은 맞다). 어느 파일을 지우라는 말도 없다. 디스크 손상이나 외부 편집이 있어야 생기는 드문 일이고, 데이터 손실은 없다.
- **근거**: 시험 `post_answer_save_failure_keeps_answer_and_concurrent_relay_new_is_not_revived`는 답이 보존되는 데까지만 단언하고, 다음 턴은 보지 않는다. 코드를 읽어 보면 깨진 파일을 덮지 않는 규칙(relay.rs `read_session_wire`)이 저장·`relay new`·`relay on/off` 모두에 걸린다.
- **고치는 방향**: 안내 글에 대화 키와 「`<config dir>/teamproxy/gemini-relay/<키>.json`을 지운다」 같은 복구 방법을 적는다(`relay on/off`도 깨진 파일을 거절하므로 대안이 되지 못한다). 또는 `relay new`만은 깨진 파일을 `.bak`으로 옮기고 새로 시작하게 한다. 나중에 고쳐도 된다.

```hc-findings
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1066	대화별 상태 파일이 깨지면 그 대화가 막히는데 relay new도 거절하고 안내에 복구 방법이 없음
```
