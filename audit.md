# 감사 atpwa8g-p8s86k — teamproxy-token-persist-race @ 1f231169314f9359f45187cfcec37355ade3c0ad (1차, 읽기 전용)

- 감사 모델·effort: claude-opus-5-5 · 지시문 기본값
- 범위: `origin/main...1f23116` = b362c6e(실패 시험) + 1f23116(구조 다시 짜기). 바뀐 파일 `crates/teamproxy-core/src/config.rs`, `crates/teamproxy-server/src/proxy.rs`.
- 판정: **높음 0 · 중간 0 · 낮음 3** — 착지해도 된다.

## 1. 지시문 대조

| 지시문 항목 | 결과 |
|---|---|
| 1. 결정적인 실패 시험 먼저 | 확인함. 옛 코드(b362c6e 트리를 `git archive`로 임시 폴더에 꺼냄)에서 `a_refresh_between_saves_never_rolls_the_account_back_to_a_spent_chain_link`를 직접 돌렸더니 `assertion left == right failed: the account rolled back to a spent chain link / left: "at-4" / right: "at-5"`로 실패했다. sleep이나 부하 없이 단계를 차례로 불러 순서를 정한다. 최종판 시험은 새 seam(`take_plan`→`write_plan`→`settle`)으로 옮겨 써서 옛 코드에서는 컴파일되지 않는다. 고치기 전 실패는 b362c6e 판으로 증명됐다. |
| 2. 원인 고치기, 판단은 한 곳 | 확인함. 「디스크 값 ∈ 우리 사슬」 판단은 `persist_refreshed_tokens`(config.rs:1341-1344) 한 곳에만 있다. 사슬 밖 값(재로그인·다른 프로세스)을 채택하는 기존 시험은 인자 꼴만 바뀌고 뜻은 그대로다(`persist_refreshed_tokens_keeps_newer_external_rotation`, 통합 `late_refresh_keeps_newer_disk_credential_and_adopts_it`). |
| 3. 같은 문제의 두 번째 수정인지 확인 | 확인함. 레인이 이력(b24e6b7 → 71802bf `pending_write`·`already_on_disk` → 21efdaa `LatestRefresh`)을 보고 「세 번째 덧대기」라며 막힘으로 보고했다(보고 파일 §2). 사용자 결정 「구조 다시 짜기 = 가안」(지휘 t147r 전달)을 받은 뒤 1f23116에서 구현했다. 「토큰 저장 구조 전체 개편은 보고만」 조항은 사용자 결정으로 풀렸다. 그래서 지시문 위반이 아니다. |
| 범위 파일 | 지킴. proxy.rs(TokenPersister와 그 시험)와 config.rs(술어 인자·시험)만 바꿨다. account_manager.rs는 그대로다. 버전 올리기·릴리스는 없다. |
| 외부 네트워크 금지·작업 종료 | 지킴. 새 시험은 임시 폴더의 설정 파일과 진짜 `AccountManager`만 쓴다. 서버·리스너를 띄우지 않는다. |

## 2. 돌려 본 것 (읽기 사본 `$HC_LANE_READ_COPY` = HEAD 1f23116, 작업 트리는 건드리지 않음)
- `cargo test -p teamproxy-server -p teamproxy-core`: 모두 통과.
  - core: lib 299, core_contracts 14
  - server: lib 120, agy_hardening 10, audit_cfg 6, audit_cursor 38, proxy_integration 55
- 통합 시험 `refreshes_that_outrun_their_saves_keep_the_disk_rotation_chain_intact`, `refresh_overwrites_disk_credential_left_staler_by_a_failed_save`, `grok_rotated_refresh_token_is_persisted_and_survives_restart`도 위 55건에 들어 있고 통과했다.
- `cargo clippy -p teamproxy-core -p teamproxy-server --all-targets -- -D warnings`: 경고 0.
- 저장소 전체 검증(`.claude/herdr-verify.sh`)은 규칙대로 돌리지 않았다.
- 재현용으로 띄운 프로세스는 없다(모두 앞에서 도는 cargo가 끝났다).

## 3. 코드 검토 — 확인한 것
- **잠금 차례**: 갱신 훅은 계정별 `refresh_lock` 안에서 불린다(account_manager.rs:2703 → 2871). 그래서 한 계정의 사건이 뒤바뀐 차례로 `enqueue`되지 않는다. `enqueue`는 `chains` 잠금만 쥔다. `take_plan`·`settle`은 `chains` 잠금을 놓은 뒤 AM을 부르거나 AM 호출 뒤에 잠근다. 잠금 순서가 거꾸로 되는 일은 없다.
- **잃어버린 깨우기 없음**: 라운드 도중 들어온 갱신은 `dirty=true`가 되고, `settle`이 같은 `chains` 잠금 아래에서 그것을 보고 `Again`을 낸다. `settle`이 사슬을 지운 뒤 들어온 갱신은 새 writer를 띄운다. 옛 writer의 `ChainRelease`는 writer id가 달라 새 사슬을 지우지 않는다.
- **`settle`의 접두 가정**: `chain.links.split_off(plan.links.len())`는 라운드 동안 `links`가 덧붙이기로만 자란다고 본다. 줄이는 쪽은 같은 writer의 `settle`뿐이다(전역 `persist_lock`과 writer 하나로 차례가 정해진다). `forget_accounts`는 사슬째 지운다. 그래서 가정이 맞다.
- **conflict 뒤 채택이 거절된 경우**: 디스크 X가 live보다 엄격히 오래되어 채택이 거절되면, 사슬이 [X]부터 다시 시작해 다음 라운드가 X를 덮는다. 이 결과는 `disk_is_staler(X, new)` 규칙이 이미 허락하는 덮어쓰기와 같아서 새 구멍이 아니다.
- **비회전 공급자(Agy 등)**: `new_tokens.refresh_token`에 그대로 둔 rt가 들어가므로 다음 사건의 previous와 같은 쌍이 된다. 사슬 고리가 맞물린다.
- 없앤 이름(`pending_write`·`already_on_disk`·`LatestRefresh`·`LatestClaim`)이 저장소에 남은 곳은 `git grep`으로 0건이다. `persist_refreshed_tokens`의 바깥 호출자는 `write_plan` 하나다(CLI·GUI 0건).
- **자체 점검 파일**: 적힌 호출자·시험·「b362c6e에서 실패」가 모두 사실이었다.

## 4. 운영 장면 (①~④)
- ① **이미 쌓인 상태**: 확인함. 사슬은 메모리에만 있고 디스크에 남는 새 상태 파일이 없다. 재시작하면 계정이 디스크에서 읽히므로 첫 갱신의 previous가 디스크 값이다(`grok_rotated_refresh_token_is_persisted_and_survives_restart` 통과).
- ② **두 번째로 돌 때**: 확인함. writer가 끝나면 사슬이 지워지고, 다음 갱신은 새 writer·새 사슬([방금 쓴 값, 새 값])로 시작한다. `token_persister_drops_the_newest_credential_once_no_save_is_left`가 두 세대와 「계정당 writer 하나」를 단언한다.
- ③ **순서가 반대일 때**:
  - 쓰기와 settle 사이에 갱신: `a_refresh_between_saves…`
  - 다른 writer가 우리 쓰기보다 먼저 씀: `a_credential_from_another_writer_is_adopted_and_ends_our_chain`
  - 첫 라운드 전에 갱신이 합류: 같은 시험의 앞부분
  - 위 셋은 시험이 덮는다. 쓰기 실패 뒤 재시도(backoff) 동안의 합류는 덮지 않는다 → 낮음 1.
- ④ **외부 동작 가정**: 「한 번 쓴 갱신 토큰은 다시 쓰면 `invalid_grant`가 난다」는 회전형 OAuth 가정이다. 근거는 원 감사(atpw8lp-9g8gy4)와 기존 통합 시험의 루프백 가짜 끝점이다. 이번 diff가 새로 둔 가정은 없다.

## 5. 지적

### 낮음 1 — 쓰기 실패 뒤 60초 backoff 동안 합류한 갱신이 곧바로 시도되지 않고, 새 Retry 경로를 덮는 시험이 없다
- 자리: `crates/teamproxy-server/src/proxy.rs:693` (`run`), `:699` `SaveRound::Retry`, `:705` `TOKEN_SAVE_RETRY_MS`(60 000)
- 무엇이 다른가:
  - 옛 구조는 사건마다 저장 작업을 띄웠다. 앞 저장이 실패해 60초를 기다리는 동안 새 갱신이 오면, 그 새 저장이 곧바로(`persist_lock`만 기다리고) 시도했다.
  - 새 구조는 계정마다 writer가 하나다. 새 갱신은 `dirty`만 켜고 writer의 backoff가 끝날 때까지 최대 60초 기다린다.
  - 정상 종료는 `shut_rx`가 마지막 시도를 시키므로 괜찮다.
  - 그러나 일시적인 실패(설정 잠금 경합 등) 뒤 그 60초 안에 프로세스가 비정상 종료하면, 회전된 토큰이 디스크에 닿지 않는다. 그러면 재시작 뒤 이미 쓴 rt로 `invalid_grant`가 난다.
  - 같은 원인이 이어지는 실패라면 옛 구조에서도 실패했을 것이라 확률은 낮다.
- 시험 누락: 새로 생긴 `SaveRound::Retry` 갈래를 지나는 시험이 없다. 이 갈래는 실패한 라운드 뒤 사슬 유지, 재시도 라운드가 합류분까지 쓰는지, 종료 중 `ChainRelease` 해제를 맡는다. 코드를 읽어서는 맞다(실패 라운드는 `links`를 바꾸지 않고, 다음 `take_plan`이 `dirty`와 상관없이 최신을 다시 잡는다).
- 고치는 방향:
  - (a) 시험: 쓰기 실패를 만드는 seam을 쓴다(예: 설정 경로를 디렉터리로 바꿔 `persist_refreshed_tokens`가 오류를 내게 함). 실패 라운드 → 갱신 합류 → 다음 라운드가 최신을 사슬 고리 위에 쓰는지 단언한다.
  - (b) 필요하면: 합류(`enqueue`의 `dirty=true`)가 backoff 중인 writer를 깨우게 한다(예: 사슬마다 `Notify`). (b)는 동작 손잡이를 늘리는 것이니 꼭 필요할 때만 한다.

### 낮음 2 — (범위 밖·기존) 계정 동작·reload가 디스크의 중간 고리를 「더 새 자격」으로 채택하는 같은 계열의 되감기 길이 남아 있다
- 자리:
  - `crates/teamproxy-core/src/account_manager.rs:3248` (`sync_accounts_from_disk` → `adopt_stored_credential`)
  - 이를 부르는 곳: `crates/teamproxy-server/src/proxy.rs:1051`(`reload_from_disk`), `:2869`(계정 enable/disable/priority/use 제어 API)
- 무엇이 틀렸나:
  1. writer가 1라운드에서 at-4를 쓴다. 그사이 계정은 at-5로 갱신됐다(합류).
  2. 2라운드가 at-5를 쓰기 전, 그 짧은 틈에 계정 동작이나 `/teamproxy/reload`가 디스크(at-4)를 읽어 `sync_accounts_from_disk`를 부른다.
  3. 만료 시각이 같거나 모르면(`disk_is_staler` 거짓) 계정이 at-4/rt-4(이미 쓴 고리)로 되돌아간다.
  4. 그러면 2라운드 `take_plan`은 `still_holds_tokens(at-5)`가 거짓이라 아무것도 쓰지 않는다. 원 감사와 같은 결말(다음 갱신 `invalid_grant`)이다.
- 이번 diff가 만든 것이 아니라 origin/main에도 있는 길이다. 틈이 라운드 사이 몇 ms이고, 실제 갱신은 보통 만료 시각이 늘어나므로 확률은 낮다.
- 이번 구조는 「무엇이 우리 사슬의 쓴 고리인지」를 알고 있지만, 그 정보를 이 길에는 쓰지 않는다.
- 고치는 방향: `sync_accounts_from_disk`가 자격을 채택하기 전에, 그 계정에 사슬이 살아 있고 디스크 값이 사슬 고리(최신 제외)이면 채택하지 않게 한다. 이렇게 판단을 persister 쪽 한 곳에서 묻는다. 지시문 범위 밖이므로 별도 레인 감이다.

### 낮음 3 — 레인 보고에 「고친 뒤 통과 출력」과 `herdr-verify.sh` 결과 숫자가 없다
- 자리: `~/.local/share/hc-fill/reports/teamproxy-token-persist-race.md`(막힘 보고 + 결정 한 줄로 끝남), `…precheck.md`
- 무엇이 빠졌나:
  - 원 지시문 「결과로 보고」는 1번 시험이 고치기 전에 실패하고 고친 뒤 통과한 출력, 그리고 `./.claude/herdr-verify.sh` 결과 숫자를 요구한다.
  - 보고 파일에는 고치기 전 실패 출력만 있고, 1f23116 뒤 통과 출력과 검증 숫자가 없다(precheck에는 「지금은 통과한다」는 글만 있다).
  - 감사가 직접 돌려 통과(위 §2)를 확인했으므로 착지를 막지는 않는다.
- 고치는 방향: 착지 전에 보고 파일에 통과 출력과 검증 숫자를 덧붙인다.

```hc-findings
낮음	crates/teamproxy-server/src/proxy.rs:693	쓰기 실패 backoff(60초) 동안 합류한 갱신이 곧바로 시도되지 않고 새 Retry 경로를 덮는 시험이 없음
낮음	crates/teamproxy-core/src/account_manager.rs:3248	(기존) 계정 동작·reload의 sync_accounts_from_disk가 디스크의 쓴 중간 고리를 채택하는 같은 계열 되감기 길이 남음
낮음	-	레인 보고에 고친 뒤 통과 출력과 herdr-verify 결과 숫자가 없음
```
