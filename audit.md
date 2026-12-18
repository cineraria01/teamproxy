# 감사 atq9k03-2pqtrh — tp-token-chain-tests-1219 @ 73dc2c63d6e97154ee8853afe2827ddd9398e3d3 (1차, 읽기 전용)

- 감사자: claude-opus-5-5 · 기계 hyeongsu-wsl · 버리는 사본(HEAD = 73dc2c6)에서 실행, 원래 작업 트리는 읽기만 함.
- 범위: `git diff origin/main...73dc2c6` = `crates/teamproxy-server/src/proxy.rs` +93줄(커밋 1개).
- 판정: **높음 0 · 중간 0 · 낮음 0** — 착지해도 된다.

## 1. 자체 점검(precheck) 대조
| 자체 점검의 말 | 확인 |
|---|---|
| 운영 빌드 변경 0줄 | 사실. 새 필드 `release_gate`(:594), 초기화 2곳(:1403, :5838), 메서드 `pause_before_release`(:688), 호출 1줄(:750)이 모두 `#[cfg(test)]`. `cargo clippy -p teamproxy-server --all-targets -D warnings`(lib 비시험 빌드 포함) 경고 0. |
| `TokenPersister {` 생성 자리는 `start_proxy_server`(:1392)·`persister_for`(:5828) 둘뿐 | 사실(`git grep -n "TokenPersister {"`). |
| `run` 호출자는 `schedule` 하나 | 사실. |
| 기존 시험 단언을 바꾸거나 지우지 않음 | 사실 — diff는 `+`만 있고, `a_refresh_between_saves_…`에는 훅 연결·저장 잠금 쥐기·단언 2개·끝 확인만 더해졌다. |
| 변이 2가지로 각 시험이 실패 | 감사자가 직접 다시 돌려 같은 출력을 얻음(아래 3). |
| 시험 수 1421 → 1422 | 1422는 레인 실측, 1421은 계산. 새 `#[tokio::test]`가 정확히 1개라 계산이 맞다. |

## 2. 원 지시문 대조
- 낮음 1(settle과 슬롯 반납 사이 갱신): 새 시험 `a_refresh_between_settle_and_slot_release_still_reaches_the_disk`가 시험 전용 게이트로 `Done` 뒤·`release_writer` 앞에서 저장기를 세우고, 그 창에서 `tokens.rotate`를 부른 뒤 디스크에 at-4·rt-4가 도착하는지 단언한다 — 지시 그대로.
- 낮음 2(라운드 중 합류): `a_refresh_between_saves_…`에 훅을 걸고 write 뒤·settle 전 합류 직후 `pending == 1` · `writers.len() == 1` 단언 — 검토 원문의 고치는 방향 그대로.
- 구조 변경(「저장기 있음」을 사슬 안으로) 없음 — 지시대로.
- 고정 sleep·임의 timeout 없음: 게이트 대기는 testkit `within`(HANG_GUARD), 완료는 `wait_until` 기반 `wait_saves_done`. `cargo test -p teamproxy-testkit --test timing_lint` 5 통과.
- 새 의존성·`#[ignore]`·`#[allow]`·TODO 없음. 외부 망 없음(로컬 `RotatingTokenServer`).
- 게이트 안전성: `resume` 송신부가 떨어지면(시험 패닉) `resume.await`가 Err로 풀려 저장기가 멈추지 않는다. 게이트는 `take()`로 한 번만 쓰여 두 번째 `Done`은 그냥 지나간다.

## 3. 시험이 실제로 무엇을 잡나 — 감사자 변이 실측(사본에서 바꾸고 되돌림, `git status` 깨끗)
기준(변이 없음): 관련 시험 4개 통과, 30회 반복 실패 0.

| 변이 | 무엇을 흉내 내나 | 결과 |
|---|---|---|
| M1 `has_pending_token_save` 확인을 게이트·`release_writer` 앞으로 | Dekker 순서 뒤집기(검토 낮음 1의 걱정) | 새 시험 실패 `left: "at-3" right: "at-4"`(:6082) |
| M2 `claim_writer`에서 `return None` 제거 | 합류 때 저장기 추가 | 3개 실패: `a_refresh_between_saves_…` left 3 right 1, 새 시험 left 2 right 1, 기존 `token_persister_drops_…` left 2 right 1 |
| M3 `reclaim_writer`·`continue` 제거 | 늦은 갱신을 보고도 다시 잡지 않음 | 새 시험 실패 `left: "at-3" right: "at-4"` |
| M4 `save_round`에서 plan을 잡자마자 슬롯 제거 | 라운드 **진행 중** 슬롯 반납 | 새 시험 실패(:6074 「the slot is not released yet」). `a_refresh_between_saves_…`는 통과 — 그 시험의 진짜 저장기는 저장 잠금 앞에서 기다리는 중이라 라운드 안에 있지 않다. 다만 이 회귀 부류는 새 시험이 잡으므로 공백은 아니다(참고만, 지적 아님). |

## 4. 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: 확인함 — 운영 빌드에 들어가는 줄이 0이라(모두 `#[cfg(test)]`) 떠 있는 풀 서버·옛 설정 파일에서 달라지는 동작이 없다.
- ② 두 번째 실행: 확인함 — 게이트는 한 번만 잡히고, 새 시험이 게이트 뒤 두 번째 라운드(at-4 저장)까지 돈다. 30회 반복 통과.
- ③ 순서 반대: 확인함 — 반납 **뒤** 갱신은 기존 `token_persister_drops_…`, 반납 **앞** 갱신은 새 시험, 라운드 중 합류는 `a_refresh_between_saves_…`가 덮는다.
- ④ 외부 서비스 가정: 해당 없음 — 시험은 로컬 대역 `RotatingTokenServer`만 쓰고 새 대역·새 가정을 더하지 않았다. 갱신 훅이 갱신마다 조건 없이 불린다는 전제는 `account_manager.rs:2942-2946`(`event`가 있으면 늘 `hook(event)`)으로 확인했다.

## 5. 참고(지적 아님)
- 검토 원문 낮음 2는 `chain_in_flight`·충돌 시험에서도 옛 `is_none()` 단언이 사라졌다고 적었지만, 원 지시문은 `a_refresh_between_saves_…` 하나만 정했다. `claim_writer` 회귀는 이제 시험 3개가 잡는다(M2).
- 감사가 띄운 프로세스: 모두 끝남(`cargo test`·`clippy`는 전경 실행·`timeout` 감쌈, 남은 pid 없음).

```hc-findings
```
