# 감사 teamproxy-release-2-0-23 — 7d83dd2de492b028201c05f87ec5960e81dab71d (1차, 읽기 전용)

- 감사자 모델·effort: claude-opus-5-5 · (이 세션 기본)
- 범위: `git diff origin/main...7d83dd2` (기준 origin/main = merge-base = f353419)
  - 6213ec0 `test(server): wait for the queued token saves instead of a fixed 500ms sleep` — `crates/teamproxy-server/tests/proxy_integration.rs` +7/−2
  - 7d83dd2 `chore(release): bump teamproxy version to v2.0.23` — `Cargo.toml` 1줄, `Cargo.lock` 6줄

## 판정 요약
높음 0 · 중간 0 · 낮음 1. 착지해도 된다.

## 확인한 것
1. **자체 점검 파일** (`teamproxy-release-2-0-23.precheck.md`) — 있음. 적힌 내용 대조:
   - `env!("CARGO_PKG_VERSION")` 사용처 4곳(updater.rs:30, backend.rs:74, package.rs:29, proxy.rs:121) + cli_integration.rs:1881 — `git grep`으로 같음을 확인. 모두 빌드 때 읽으므로 같이 고칠 곳 없음 — 사실.
   - `Cargo.lock` 바뀐 줄은 워크스페이스 크레이트 6개의 `version`뿐, 외부 크레이트 변경 0 — `git diff … -- Cargo.lock | grep '^[-+]' | grep -v version` 출력 0줄로 확인.
   - 남은 `2.0.22`는 gui `state.rs:4391`, server `auto_update_task.rs`, `upgrade_watcher.rs`의 시험 자료(버전을 인자로 받는 고정 문자열) — 확인. 현재 버전과 비교하는 자리 없음. `.rs`·`Cargo.lock` 밖의 버전 표기는 `Cargo.toml:13` 하나뿐(`git grep -nE '2\.0\.2[0-3]' -- ':!*.rs' ':!Cargo.lock'`).
2. **원 지시문 대조** — 범위 파일은 `Cargo.toml`·`Cargo.lock`. 지난 올리기 커밋 e970ce8도 같은 두 파일(+7/−7)만 바꿨고 이번 7d83dd2도 같은 꼴. 태그·릴리스·패키징 없음 — 지켜짐.
3. **범위 밖 수정 (6213ec0)** — 「작업 중 발견해 함께 고침」 규칙에 따른 것으로 자체 점검에 원인·첫 번째 고침(`git log -S` 이력 없음)·검증이 적혀 있고 커밋도 따로 나뉘어 있음. 제품 코드는 안 건드린 시험 대기 방식만의 변경이라 「실패하는 시험 먼저」 대상이 아니다(불안정 시험의 타이밍 고침).
   - 코드 근거: `TokenPersister::save_once`(proxy.rs:680)가 `persist_lock` 아래 `pending_write`(proxy.rs:645)로 쓸 값을 정한다. 줄 선 save2(at-2→at-3 사건)는 계정이 at-4를 쥐고 있으므로 최신 사건(at-4)을 at-2 기반으로 쓰고, save3(at-3→at-4)는 at-4를 at-3 기반으로 시도해 CAS 충돌(`persist_refreshed_tokens`, config.rs:1312) → 디스크가 이미 at-4라 `already_on_disk`. 따라서 디스크가 at-4에 닿은 뒤 디스크를 되돌리는 저장은 없다는 주석 주장은 맞다.
   - 실행: 읽기 사본에서 별도 `CARGO_TARGET_DIR`로 `cargo test -p teamproxy-server --test proxy_integration refreshes_that_outrun_their_saves_keep_the_disk_rotation_chain_intact` **10/10 통과**(0.27~2.09초). 2.09·2.03초가 나온 두 번은 저장이 500ms를 넘긴 경우로, 원래 고정 500ms 대기가 부하에서 모자랐다는 자체 점검의 원인 설명과 맞는다.
4. **운영 상태 넷**
   - ① 이미 쌓인 상태: 2.0.22가 깔린 기계는 2.0.23을 새 판으로 본다 — 자동 업데이트 경로는 버전을 인자로 받는 기존 시험(auto_update_task·upgrade_watcher)이 덮음. 확인함(새 동작 없음, 버전 문자열만 바뀜).
   - ② 두 번째 실행: 해당 없음(상태를 남기는 새 동작 없음). 시험 쪽은 10회 반복으로 확인함.
   - ③ 순서 반대: 공개(태그·릴리스)는 지휘가 Suya Apps 반영 뒤 맥에서 한다 — 이 레인에는 순서에 걸린 동작 없음. 확인함.
   - ④ 외부 서비스 가정: 없음(GitHub Release 등은 이 레인 범위 밖).
5. 남긴 프로세스 없음(시험은 `timeout`으로 감쌌고 끝난 뒤 `pgrep`으로 확인).

## 지적

### 낮음 1 — `crates/teamproxy-server/tests/proxy_integration.rs:5259` 대기가 「줄 선 저장이 모두 끝남」이 아니라 「최신 토큰이 처음 디스크에 닿음」에서 풀린다
- 무엇: 옛 500ms 대기는 줄 선 저장 save2·save3가 모두 끝난 뒤를 기대했지만, 새 `wait_until`은 save2가 at-4를 쓰는 순간 풀린다. 그때 save3은 아직 `persist_lock` 뒤에 남아 있을 수 있고, 시험은 곧바로 다음 갱신(`ensure_token_fresh`, at-4→at-5)을 한다.
- 근거(코드 추론, 재현 안 함): save3가 at-5 갱신 뒤에 돌면 `pending_write`가 최신 사건(at-5)을 at-3 기반으로 쓰려다 CAS 충돌하고, 이 시험은 일부러 모든 JWT의 `exp`를 같게 두므로 `disk_is_staler`가 거짓 → `adopt_disk_tokens(at-4)`(account_manager.rs:3062 → `adopt_stored_credential` 3836)가 메모리 계정을 이미 쓴 at-4/rt-4로 되돌릴 수 있다. 시험의 마지막 단언(`invalid == 0`)은 그 되돌림 전에 끝난 갱신만 보므로 이 경로를 잡지 못한다. 제품에서 같은 일은 같은 초 안에 갱신이 셋 이상 겹칠 때만 나는 좁은 기존 경우(이 diff가 만든 것 아님)이고, 시험이 실패하는 일은 아니다 — 10/10 통과.
- 고치는 방향(나중에): 대기 조건을 「at-4가 디스크에 있음 + 그 계정의 줄 선 저장 0개」로 하거나(시험용으로 `TokenPersister::pending` 수를 보이는 길), 마지막 갱신 뒤 live 자격이 at-5인지도 단언한다. 제품 쪽 같은-`exp` 되돌림은 별건으로 따진다.

```hc-findings
낮음	crates/teamproxy-server/tests/proxy_integration.rs:5259	대기가 줄 선 저장 전부가 아니라 at-4 첫 도착에서 풀려 save3과 마지막 갱신이 겹칠 수 있음
```
