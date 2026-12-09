# 감사 atpsu72-7hcq32 (2차) — teamproxy-hardening-core-server @ 71802bfd0d49b12bb82ae0cb16f512efa1c77d97

- 범위: 앞 차수 지적 고침 `git diff 7c7bb52..71802bf` (6파일, +741/−258). 나머지는 앞 차수(atpssco-9u7awp)가 본 `origin/main...7c7bb52`와 같아 짧게 봤다.
- 읽은 것: 원 지시문 `teamproxy-hardening-core-server-run.md`, 앞 보고서 `audit-atpssco-9u7awp.md`, 자체 점검 `teamproxy-hardening-core-server.precheck.md`(HEAD 71802bf 절 포함), 바뀐 함수와 그 호출자(CLI `commands.rs` 원격 BYOK·릴레이, GUI `backend.rs` rotate, `proxy.rs` acquire·대기·폴백 경로).
- 방법: 읽기 전용 사본(`$HC_LANE_READ_COPY`, HEAD 71802bf)과 `git archive`로 꺼낸 임시 사본에서만 빌드·시험했다. 원래 작업 트리·브랜치는 건드리지 않았다(원래 폴더 HEAD 71802bf 그대로).
- 실행 모델: Opus 5.5.

## 판정: 착지 가능 — 높음 0 · 중간 0 · 낮음 5

앞 차수의 높음 1·중간 4는 모두 고쳐졌다. 그 고침이 새로 연 길 가운데 착지를 막을 것은 없다. 아래 낮음 5건은 새로 본 것이다. 앞 차수 낮음 가운데 이번에 고치지 않은 21건(2~12, 14, 16, 19~26)은 앞 보고서의 지적 목록에 이미 올라 있어 여기 목록에는 다시 적지 않는다.

## 앞 지적 고침 확인

**H1 (릴레이 `%2f`+`..` 우회) — 고쳐짐**
- `remote.rs:878` `relay_outbound_url`이 보낼 `Url`을 먼저 만들고 그 `url.path()`로 판정한다. 검사한 그 `Url`을 `client.request(method, url)`(:1007)로 그대로 보낸다. 검사와 송신이 서로 다른 해석을 할 틈이 없다.
- 원 경로에 `%2f`·`%5c`·`\`·`.`/`..`·`;`·이중 인코딩이 있으면 core `byok::has_unsafe_segments`(= `canonical_byok_pathname` 실패)로 403이다. 판정은 경로 부분만 보고, 쿼리는 보지 않는다.
- 앞 보고서의 4가지 꼴은 단위 시험(`sent(...) == Err(Forbidden)`)과 실제 릴레이 시험(`relay_refuses_encoded_slash_dot_dot_control_bypasses_before_upstream`, upstream 0회)이 덮는다.
- `target_base`에 경로가 붙으면 첫 세그먼트 판정을 비켜 갈 수 있는지 봤다. `normalize_remote_origin`이 경로 붙은 주소를 거부하므로 안전하다(`audit_cfg.rs:145` 시험).
- `/%74eamproxy/status`·`//teamproxy/…`·`/TeamProxy/status`는 디코딩·대소문자 무시 판정 뒤 정확 일치에 실패해 403이다(코드로 확인).

**M1 (원격 enable·rotate 키 평문) — 고쳐짐**
- `proxy.rs:2096` `byok_key_for_caller` 한 규칙이 status·shared status·shared rotate·enable·rotate 응답에 함께 쓰인다.
- 원격이면 `apiKey: null`이고 `hasKey`만 준다. `remote_byok_enable_and_rotate_manage_the_pool_key_without_ever_returning_it`가 빈 본문·`{}`·rotate 응답에 `byok-` 문자열이 0개임을 본다. 로컬은 평문 그대로다.
- CLI 원격 갈래(`commands.rs:3092·3161`)는 `as_str()`이 None이면 줄을 찍지 않으므로 깨지지 않는다.

**M2 (릴레이 헤더 300초) — 고쳐짐**
- `RelayTimeouts::from_settings`는 continuity 대기 + upstream 응답 제한 + 연결 10초로 잡는다. 기본값은 15분 + 5분 + 10초 = 20분 10초이고, CLI 두 호출처(`commands.rs:635`, `:1354`)는 이 기본값을 쓴다.
- 원격 서버가 기본보다 긴 값을 쓸 때 로컬 릴레이가 그 값을 모르는 문제는 남는다. 자체 점검은 이를 후속 CLI 레인 몫으로 적었다(낮음 5 참고).

**M3 (exclude 재시도가 풀을 옮김) — 고쳐짐**
- `single_active_settle_current`가 풀의 현재 계정을 정한다. 이 계정은 수동 지정, 더 나은 계정으로의 재평가, 사용 불가일 때만 바뀐다.
- exclude와 모델 우회는 `single_active_target`의 1회성 선택으로만 처리하고 `current_index`를 바꾸지 않는다.
- **회귀 시험이 옛 코드에서 실패하는지 확인했다.** `codex_retry_excluding_the_busy_account_waits_and_keeps_the_pool`을 7c7bb52 사본에 넣어 돌렸고, `account_manager.rs:6905`(`current_index == 0` 단언)에서 FAILED였다.

**M4 (우회 진행 중 일반 요청이 막힘) — 고쳐짐**
- 바쁜 계정이 받을 수 있는 요청은 합류한다(`single_active_serve`).
- 실제 전환(`single_active_switching`: 현재 계정 ≠ `serving_home`)일 때만 새 합류를 막고 drain을 기다린다.
- **옛 코드에서 실패하는지 확인했다.** `codex_busy_model_bypass_is_joined_instead_of_blocking_the_pool`을 7c7bb52 사본에서 돌렸고, `:6937`(`expect("not blocked behind the bypass")`)에서 FAILED였다.
- 지시 중 「두 계정 동시 처리」를 하지 않은 까닭(dd2445e 「one account at a time」 계약)이 자체 점검에 적혀 있다. 원 설계와 맞는 판단이다.

**낮음 1·13·15·17·18·27 — 고쳐짐**
- 1: Bearer 규칙은 `byok::bearer_credential` 하나로 합쳐졌다. 호출처는 BYOK 키 추출, `relay_raw`, `presented_keys`다. 탭과 대소문자를 처리한다.
- 13: 재평가는 exclude를 보지 않는다(풀 단위 판정). 요청은 1회성 선택으로 계정을 받는다. 시험이 있다.
- 15: `TokenPersister::pending_write` + `latest`. 아래 「운영 상태」에서 따로 봤다.
- 17: `refresh_lock`·`reset_credit_flight`가 상태 잠금을 쥔 채 맵을 고친다. 잠금 순서(상태 → 맵)를 거꾸로 잡는 곳이 없음을 `git grep`으로 확인했다. 제거는 `forget_account_flights`에서 상태 잠금을 놓은 뒤 맵만 잡는다.
- 18: uuid 정확 일치를 먼저 찾고, 그다음 이름으로 찾는다. 시험이 있다.
- 27: 시험의 잠금 기한을 300초로 늘렸다. 배타성 단언은 그대로다. 원인 진단(비공정 잠금 + 부하)이 자체 점검에 있다.

## 새로 본 지적 (모두 낮음)

**L1. Codex single_active: 바쁜 계정을 exclude한 재시도는 부하가 이어지면 끝까지 못 받는다**
- 자리: `crates/teamproxy-core/src/account_manager.rs:4522`(바쁠 때 `chosen_id = sid`) · `:1083`(새 요청은 대기열보다 먼저 `try_acquire`)
- 무엇이 틀렸나:
  - 재시도(exclude={a})는 a가 다 빌 때까지 대기열에서 기다린다.
  - 그런데 새로 오는 일반 요청은 대기열을 건너뛰고 바로 a에 합류한다. 그래서 동시 요청이 이어지면 a의 inflight가 0이 되지 않는다.
  - 재시도는 `overflowQueueTimeoutMs`(기본 15초) 뒤 None을 받는다. 그다음 proxy는 모델 폴백(`proxy.rs:2985`, 설정이 있으면 모델 강등)이나 continuity 대기로 간다.
- 근거: 탐침 시험을 HEAD 사본에서 돌렸다. a를 쥔 채 900ms 동안 새 요청 81개를 a에 합류·반납시켰고, 600ms 대기 재시도의 결과는 `PROBE1 joined=81 retry=None`이었다.
  - origin/main도 바쁠 때 무조건 sid를 고르므로 결과가 같다. 회귀는 아니다.
  - M3 고침이 풀을 옮기지 않게 하면서, 7c7bb52에서 이 굶음을 풀던 길(현재 계정 이동 → 합류 중단)도 함께 사라졌다.
- 고치는 방향: 「대기열에 이 바쁜 계정이 못 받는 요청이 있으면 새 합류를 멈춘다」 같은 규칙을 `single_active_switching` 한 자리에서 정한다. 원칙 4대로 예외 덧대기가 아니라 판정 규칙 하나로 한다.

**L2. Codex single_active: 1회성 계정(우회·재시도)이 부하가 이어지는 동안 사실상 풀의 계정이 되고, 그 사이 수동으로 원래 계정을 골라도 넘어가지 않는다**
- 자리: `crates/teamproxy-core/src/account_manager.rs:4447` `single_active_switching`(현재 계정 ≠ `serving_home`만 전환으로 봄)
- 무엇이 틀렸나:
  - 우회 요청이 b에서 시작하면 그 기간의 `serving_home`은 a다. 그 뒤 일반 요청은 모두 b에 합류한다(M4 고침의 의도).
  - b가 계속 바쁘면 현재 계정 a(use-or-lose 최선)는 쓰이지 않는다.
  - 사용자가 `use a`로 a를 수동 지정해도 현재 계정 = a = home이어서 전환으로 보지 않는다. 그래서 요청은 계속 b로 간다.
- 근거: 탐침 시험 결과 `PROBE2 use a ok=true`, `PROBE2 plain after manual a -> Some("b")`.
- 영향: b가 한 번 비면 a로 돌아오므로 데이터 손실은 없다. 수동 지정이 즉시 먹지 않고, 쓸 계정 순서가 잠시 어긋난다.
- 고치는 방향: L1과 같은 자리에서 판정한다. 예: 수동 지정 시각이 serving 기간 시작보다 뒤면 전환으로 본다. 또는 serving ≠ 현재 계정이고 그 1회성 사유가 끝났으면 합류를 멈춘다. 같은 규칙 하나로 L1·L2를 함께 푼다.

**L3. 원격 `byok/rotate`는 허용되지만 새 키를 돌려주지 않아, 원격 운영자가 키를 바꾸면 BYOK 클라이언트가 끊기고 원격에서는 새 키를 알 길이 없다**
- 자리: `crates/teamproxy-server/src/proxy.rs:2449` (rotate 응답) · CLI `crates/teamproxy-cli/src/commands.rs:3147-3163` · GUI `crates/teamproxy-gui/src/backend.rs:2847`
- 무엇이 틀렸나:
  - 앞 보고서 M1은 「원격 rotate 자체를 허용할지는 지휘가 정한다」고 남겼다. 레인은 rotate를 허용하고 키만 가렸다.
  - CLI 원격 rotate는 「BYOK 키를 재발급했습니다.」만 찍는다. 키가 가려졌다는 안내도, 로컬에서 확인하라는 안내도 없다. GUI 원격 rotate도 빈 키를 받는다.
- 근거: 코드 읽기. 시험 `remote_byok_enable_and_rotate…`가 원격 rotate로 키가 실제로 바뀌는 것을 단언한다.
- 고치는 방향: 원격 rotate를 막을지(403), 허용하되 CLI·GUI에 「새 키는 서버 기계에서 `byok status`로 확인」 안내를 낼지 지휘가 정한다. 안내는 후속 레인 `teamproxy-polish-cli-platform-gui` 몫이다.

**L4. `TokenPersister.latest`가 제거된 계정의 마지막 토큰 묶음을 프로세스가 끝날 때까지 들고 있다**
- 자리: `crates/teamproxy-server/src/proxy.rs:536` (`latest.insert`, 지우는 곳 없음)
- 무엇이 틀렸나:
  - 계정마다 마지막 갱신 이벤트(access·refresh 토큰 원문)를 맵에 넣고 지우지 않는다.
  - 계정을 지운 뒤에도 그 토큰이 메모리에 남는다. 양은 작다(계정당 1건).
- 고치는 방향: 저장이 끝나 `pending_write`가 그 이벤트를 다 쓴 뒤, 또는 계정 제거 때 `forget_account_flights`와 같은 자리에서 항목을 뺀다.

**L5. 릴레이 응답 헤더 기한이 로컬 기본값으로만 정해진다(원격 서버 설정과 무관)**
- 자리: `crates/teamproxy-server/src/remote.rs:711` (`RelayTimeouts::default()`), CLI `commands.rs:635·1354`
- 무엇이 틀렸나:
  - 원격 서버가 `continuityMaxWaitMs`나 `upstreamResponseTimeoutMs`를 기본보다 길게 잡으면, 로컬 릴레이는 20분 10초에 504를 낸다.
  - `from_config`는 있지만 원격 서버의 설정을 읽는 길이 없다. 자체 점검은 이를 후속 CLI 레인 몫으로 적었다.
- 고치는 방향: 후속 레인에서 원격 `/teamproxy/status`의 값을 받아 쓰거나, 클라이언트 설정에 릴레이 기한을 둔다.

## 자체 점검(precheck) 대조
- 있음. HEAD 71802bf 절의 지적별 고친 자리·시험 이름은 모두 사본에 있다.
- 시험 수는 사본에서 직접 돌려 맞췄다. `cargo test -p teamproxy-core -p teamproxy-server` 결과(평균 부하 약 10에서 1회, 실패 0):

  | 시험 묶음 | 통과 |
  |---|---|
  | core lib | 186 |
  | core_contracts | 14 |
  | server lib | 63 |
  | audit_cfg | 6 |
  | audit_cursor | 38 |
  | proxy_integration | 54 |

  자체 점검에 적은 숫자와 같다.
- 「되돌리면 실패 확인」은 M1만 적혀 있다. M3·M4는 감사가 7c7bb52 사본에서 실패를 직접 확인했다(위).
- 빠진 것:
  - L1(재시도 굶음)과 L2(1회성 계정 고착·수동 지정) 장면이 운영 장면에 없다.
  - 원격 rotate의 운영 결과(L3)도 장면에 없다.
- 하드 제약:
  - 레거시 스크립트 0.
  - 이번 차분에서 `Cargo.toml`·`Cargo.lock` 변경 0, 새 의존성 없음.
  - 이번 차분에서 platform 밖에 추가된 OS `#[cfg]` 0.

## 운영 상태 4가지
- ① 깔리는 순간 쌓인 상태:
  - 확인함: 릴레이 기한이 늘었다(300초 → 20분 10초). 이 기계처럼 client 모드인 풀은 곧바로 새 기한을 쓰고, 연속 대기 기본값과 맞는다(`relay_header_bound_covers_the_remote_continuity_wait`).
  - 확인함: 이미 켜진 풀에 원격 enable을 부르면 키 없이 `hasKey: true`를 받는다(시험).
  - 지적 L5: 원격 서버 설정이 기본보다 길면 여전히 잘린다.
- ② 같은 길 두 번째:
  - 확인함: 저장 전에 회전이 세 번 이어지면 앞 저장이 최신 토큰을 쓰고, 뒤 저장은 「already on disk」가 된다. `adopt_disk_tokens`는 같은 값이면 `changed=false`로 아무것도 하지 않는다(`account_manager.rs:3553`). 시험은 `refreshes_that_outrun_their_saves_keep_the_disk_rotation_chain_intact`(exp가 같은 최악 조건).
  - 지적 L4: `latest` 항목이 남는다.
- ③ 순서 반대:
  - 확인함: 저장 작업이 잠금을 잡는 순서가 뒤바뀔 수 있다(B와 C가 거꾸로). 그러나 갱신은 네트워크 왕복을 거치므로 앞 작업이 먼저 대기열에 들어간다. tokio Mutex는 FIFO다. 실제 갱신은 만료 시각이 늘어나므로 `disk_is_staler`가 한 번 더 막는다.
  - 지적 L1·L2: 바쁜 계정과 대기 요청이 겹치면 대기 요청이 굶거나, 1회성 계정이 이어서 쓰인다.
- ④ 외부 서비스 가정:
  - 확인함: url 크레이트가 `%2f`를 풀지 않는 동작은 이제 판정이 송신 URL 자체를 보므로 가정할 필요가 없다. `%2f`가 들어 있으면 미리 거부한다.
  - 확인함: CLI·GUI는 원격 응답의 `apiKey: null`을 받아도 깨지지 않는다(`as_str()` 분기).

## 범위 밖 수정
- 없다. 바뀐 6파일 모두 원 지시문 「변경 파일 범위」 안이다.

## 재현·정리
- 시험 빌드: `/home/ciner/.hctmp.noindex/zvE72m/tmp.WDzpUoxXp2/target`.
- 탐침·옛 코드 사본: `/home/ciner/.hctmp.noindex/zvE72m/tmp.9VMxG1RCib/{new,old}`(`git archive` 사본, 작업 트리 밖).
- 옛 사본은 파일 시각 때문에 처음에 새 바이너리를 재사용했다. 그래서 `touch` 뒤 다시 빌드해 실패를 확인했다.
- 띄운 서버·상주 프로세스 없음(시험 프로세스는 모두 종료, `pgrep` 확인).

```hc-findings
낮음	crates/teamproxy-core/src/account_manager.rs:4522	Codex single_active에서 바쁜 계정을 exclude한 재시도가 연속 부하 중 대기열에서 굶어 15초 뒤 모델 폴백·continuity로 감
낮음	crates/teamproxy-core/src/account_manager.rs:4447	1회성 계정(우회·재시도)이 부하 동안 계속 합류를 받아 원래 계정 수동 지정도 즉시 반영 안 됨
낮음	crates/teamproxy-server/src/proxy.rs:2449	원격 byok/rotate는 허용되나 새 키를 안 돌려줘 원격 운영자가 키를 알 길 없음(CLI·GUI 안내 없음)
낮음	crates/teamproxy-server/src/proxy.rs:536	TokenPersister.latest가 제거된 계정의 토큰 묶음을 지우지 않음
낮음	crates/teamproxy-server/src/remote.rs:711	릴레이 응답 헤더 기한이 로컬 기본값 고정이라 원격 서버의 긴 continuity 설정을 모름
```
