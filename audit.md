# 감사 atpwdgj-4xnti3 — teamproxy-token-chain-followup @ edd7fd6effb426de3cbf0938a3a5ed5cf4e045b0

- 감사자 모델·effort: claude-opus-5-5 · (지시문 기본)
- 범위: `git diff origin/main...edd7fd6` — `account_manager.rs`(+19), `config.rs`(+15), `proxy.rs`(+253)
- 판정: **높음 0 · 중간 0 · 낮음 2** — 착지해도 된다.

## 돌린 것 (작업 트리는 건드리지 않음 — 버리는 사본 + 별도 `mktemp -d` 대상 폴더)
1. HEAD 그대로, 관련 서버 시험 8개: 모두 통과
   (`a_reload_never_rolls_…`, `an_account_action_never_rolls_…`, `a_reload_or_account_action_adopts_…`,
   `a_refresh_joining_a_failed_save_is_saved_at_once`, `a_refresh_between_saves_…`, `a_credential_from_another_writer_…`, `token_persister_*` 2개)
2. **고침만 되돌린 사본**(Retry 대기를 옛 60초 sleep으로, `sync_accounts_from`의 사슬 판단을 `false`로)에서 새 시험:
   ```
   a_reload_never_rolls_the_account_back_to_our_own_chain_link ... FAILED   left: "at-4" right: "at-5"
   an_account_action_never_rolls_the_account_back_to_our_own_chain_link ... FAILED   left: "at-4" right: "at-5"
   a_refresh_joining_a_failed_save_is_saved_at_once ... FAILED   (proxy.rs:5808 token saves never finished, 11.23s)
   a_reload_or_account_action_adopts_a_credential_from_outside_our_chain ... ok   (사슬 밖 채택은 원래 동작 유지 확인용)
   ```
   → 자체 점검의 「4개 중 3개 실패」와 일치.
3. 재적재·계정 제어의 `token_persist_lock`(proxy.rs:1102, 1121) 두 줄을 뺀 사본: 서버 lib 시험 124개 **모두 통과** → 낮음 1.
4. HEAD 그대로 `cargo test -p teamproxy-core -p teamproxy-server`: 299·14·124·10·6·38·55 통과, 실패 0. `cargo clippy -p teamproxy-core -p teamproxy-server --all-targets -- -D warnings` 통과.
   전체 검증(`herdr-verify.sh`)은 이 환경 규칙대로 돌리지 않았다(자체 점검의 884 통과 숫자는 확인 못 함, 바뀐 두 크레이트는 위에서 다시 확인).

## 지시문 대조
- 판단 한 곳: `holds_chain_link`(config.rs) 하나를 `persist_refreshed_tokens`의 쓰기 판단과 `PersistChain::holds` → `sync_accounts_from` 채택 판단이 함께 쓴다. 두 곳에 따로 만들지 않음 — 맞음.
- 서버의 디스크→계정 동기화 호출자 2곳(`reload_shared_from_disk`, 계정 제어 API `update_accounts_config` — enable/disable/priority/remove 공통 경로, `use`는 설정을 쓰지 않고 먼저 반환)이 모두 바뀜. `/teamclaude/accounts/sync`도 `reload_shared_from_disk`를 거침. cli·gui 호출 0건(`grep`) — 맞음.
- `adopt_stored_credential`의 다른 호출자 `adopt_disk_tokens`(account_manager.rs:3067)는 settle의 충돌 경로(디스크가 사슬 밖일 때만)라 판단 불필요 — 자체 점검 내용 사실.
- Retry 대기: `joined: Notify` + `while !dirty { select! }`. `notify_one`은 기다리는 쪽이 없으면 허가를 남기므로 dirty 검사와 `notified()` 사이에 합류해도 잃지 않는다. 실패 라운드 중 합류(dirty=true)면 바로 재시도, 남은 허가는 다음 대기에서 한 번 헛깨어 dirty를 다시 보고 계속 기다림 — 빈 회전 없음. 계정 제거(사슬 없음)는 `unwrap_or(true)` → `take_plan` None → Done. 종료 신호는 기존대로 마지막 1회.
- 잠금 순서: `sync_accounts_from`은 계정 상태 잠금 → 사슬 잠금. 반대 순서 없음 확인 — 갱신 훅은 `drop(st)` 뒤(account_manager.rs:2864), 제거 훅은 `forget_account_flights`가 `drop(st)` 뒤(3325), `take_plan`은 사슬 잠금을 놓은 뒤 `still_holds_tokens`, `settle`은 `adopt_disk_tokens` 뒤 사슬 잠금. tokio 저장 잠금은 save_round·재적재·계정 제어만 잡고 서로 안에서 다시 잡지 않음 — 교착 없음.
- `MetaPersister`는 여전히 따로 잠금을 쓴다(바뀌지 않음, 자격을 계정에 넣지 않아 무관).
- 범위 밖 수정: 시험 도우미 `wait_saves_done` 상한 2.5→10초(60초 Retry보다 충분히 짧아 새 시험의 판별력 유지) — 자체 점검에 까닭 적힘. 버전·릴리스 변경 없음. 순수 Rust·OS 분리·바깥 네트워크 없는 시험 규칙 위반 없음.

## 운영 상태 넷
- ① 깔리는 순간 쌓인 상태: 사슬은 메모리에만 있어 시작 때 비어 있음 → 디스크 값은 옛 규칙(만료 비교)대로 채택. 확인함(`ServerShared::token_chains` 기본값, 설정 파일 없는 서버는 저장 담당이 없어 사슬 항상 빔).
- ② 두 번째: 재적재를 두 번 하거나 Retry가 두 번 실패해도 같은 규칙. 두 번째 실패 뒤 남은 Notify 허가는 헛깨움 1회뿐(코드로 확인, 시험 없음 — 결과가 달라지지 않아 지적 안 함).
- ③ 순서 반대: (가) 저장 라운드가 재적재의 디스크 읽기와 동기화 **사이**에 끝나 사슬을 지우는 순서 → 잠금으로 막혀 있으나 시험이 없음 → **낮음 1**. (나) 갱신이 계정에 들어간 뒤 훅이 사슬을 만들기 **전**에 재적재 → **낮음 2**(레인이 스스로 밝힌 남은 틈).
- ④ 바깥 서비스 가정: 없음. 쓰기 실패는 실제 `persist_refreshed_tokens`가 깨진 JSON을 읽는 오류, 디스크는 실제 `save_config_atomic`/`load_config`, 계정 제어는 실제 `apply_account_action_to_config`. 확인함.

## 지적

### 낮음 1 — 재적재·계정 제어가 「읽기~동기화」 동안 저장 잠금을 쥐는 것을 덮는 시험이 없다
- 파일: `crates/teamproxy-server/src/proxy.rs:1102`, `:1121`
- 무엇: 이 잠금이 없으면 디스크 at-4를 읽은 뒤 저장 담당이 at-5를 쓰고 settle해 사슬을 지우고, 그다음 동기화가 사슬 없이 at-4(갱신 토큰이 이미 쓰인 고리)를 받아들여 계정을 되감는다(만료 시각이 같거나 없을 때). 지금 코드는 잠금을 쥐어 맞다.
- 근거: 두 줄을 지운 사본에서 서버 lib 시험 124개 모두 통과.
- 고치는 방향: 시험이 저장 잠금을 쥔 채 재적재를 띄우고(재적재가 잠금에서 기다림을 확인), 그사이 디스크 at-5 쓰기·사슬 정리를 끝낸 뒤 잠금을 풀어 계정이 at-5인지 보는 결정적 시험 하나. 나중에 해도 된다.

### 낮음 2 — 갱신 훅이 계정 상태 잠금 밖에서 불려, 사슬이 생기기 전 틈에 재적재가 직전 고리를 받을 수 있다
- 파일: `crates/teamproxy-core/src/account_manager.rs:2864`(`drop(st)` 다음 `hook(event)`)
- 무엇: 처음 갱신(사슬 없음) 직후 마이크로초 틈에 재적재가 끼면, 만료 시각을 모르는 계정은 디스크의 직전 값(이미 쓴 갱신 토큰)을 채택한다. 만료 시각이 있으면 `disk_is_staler`가 막는다.
- 근거: 코드 읽기. 레인 자체 점검 「남은 좁은 틈」에 스스로 적었고, core 훅 계약을 바꾸는 구조 결정이라 덧대지 않았다고 밝힘 — 지시문 3(새 예외가 필요하면 멈추고 보고)에 맞는 처리.
- 고치는 방향: 고치려면 훅(또는 사슬 등록)을 상태 잠금 안으로 옮기는 core 계약 변경 — 지휘·사용자 판단 사항으로 넘긴다.

```hc-findings
낮음	crates/teamproxy-server/src/proxy.rs:1102	재적재·계정 제어의 읽기~동기화 저장 잠금을 덮는 시험 없음(잠금 빼도 124개 통과)
낮음	crates/teamproxy-core/src/account_manager.rs:2864	갱신 훅이 상태 잠금 밖에서 불려 사슬 생기기 전 틈에 재적재가 직전 고리 채택 가능(만료 모를 때)
```
