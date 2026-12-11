# 감사 atpw8lp-9g8gy4 — teamproxy-release-2-0-23 @ 060e0eefbd5bf865e1932f63e28749d150c136f3 (1차, 읽기 전용)

- 감사 모델·effort: claude-opus-5-5 · high
- 범위: `origin/main...060e0ee` — 커밋 3개(6213ec0 시험 흔들림 고침, 7d83dd2 버전 2.0.23, 060e0ee 병합기 반송 고침), 파일 5개(+83/−16)
- 판정: **높음 0 · 중간 0 · 낮음 2** — 착지를 막을 지적 없음

## 실제로 돌린 것 (버리는 사본, 별도 target)
| 명령 | 결과 |
|---|---|
| `cargo test -p teamproxy-cli --test cli_integration` | 35 passed / 0 failed (1.15초, 새 시험 2개 포함) |
| `cargo test -p teamproxy-server --test proxy_integration refreshes_that_outrun_their_saves` | 1 passed / 0 failed (0.27초) |
| 옛 `closed_port()`(bind 뒤 바로 놓기)로 사본을 되돌려 `a_closed_port_can_never_be_taken_by_another_listener` | **FAILED** — `closed port 43553 was taken by another listener` → 새 시험이 옛 코드에서 실제로 실패함을 확인. 사본은 `git checkout`으로 되돌림(`git status` 깨끗) |
| 띄운 프로세스 | 시험 프로세스는 모두 끝남. `pgrep -fl <사본 경로>`에 남은 pid 없음(걸린 것은 pgrep을 돌린 셸 자신) |

전체 `herdr-verify.sh`는 지시대로 돌리지 않았다.

## 자체 점검(precheck) 대조
- 버전: `Cargo.toml` 2.0.22→2.0.23, `Cargo.lock`은 워크스페이스 크레이트 6개 version과 teamproxy-cli 의존 목록의 `"socket2"` 한 줄뿐 — 사실. 잠금 파일 속 socket2는 0.6.5 하나뿐(`grep -c 'name = "socket2"'` = 1)이라 외부 크레이트 판 변경 0 — 사실.
- `env!("CARGO_PKG_VERSION")` 4곳은 빌드 때 읽는 값이라 같이 고칠 것 없음 — 맞음.
- 반송 원인(잡았다-놓기 TOCTOU로 `port_open`=true → `RestartRequired`): `probe_local_server_with` → `port_accepts_tcp`가 `127.0.0.1`만 connect하는 것을 읽어 확인(`lifecycle.rs:331-336`). 그래서 IPv4에만 쥔 소켓으로 충분하다(IPv6 `[::1]` 쪽에서 같은 번호를 다른 프로그램이 잡아도 probe에 안 보임).
- `closed_port()` 호출 19곳 분류: 남은 `closed_port()` 자리를 모두 읽었다. remote_client_env(Claude 원격 모드, 릴레이 없음), doctor, statusline 2곳, daemon 시험의 config port·upstream·`other`(거절되어야 하는 포트), codex import, agy URL, rename, run hand-over 2곳은 띄운 데몬이 bind하지 않는다. 데몬이 bind하는 `want`·`local_server_config` proxy.port·local-mode NotFound proxy.port 세 곳만 `free_port()`로 바뀌었다 — 분류가 맞음. (예약 소켓 포트를 데몬에 주면 bind가 실패한다는 설명도 맞음.)
- 범위 밖 수정(6213ec0 proxy_integration)은 precheck에 「작업 중 발견해 함께 고침」으로 적혀 있고 커밋 본문에 원인이 있다. 흔들림 고침이라 「실패 시험 먼저」는 해당하지 않음.
- server 시험 2개 흔들림(lifecycle·auto_update_task)은 지휘 t147r 결정(「공개 먼저, 구조는 별도 레인」)으로 이 레인에서 고치지 않았고 2회차 검증 877/0 통과 — precheck에 사실대로 적혀 있음. 「일하는 원칙」 4에 따라 구조 레인으로 넘긴 것도 맞다.

## 코드 확인 (지적 아님)
- `closed_port()`: socket2 소켓을 SO_REUSEADDR 없이 `127.0.0.1:0`에 bind하고 listen하지 않은 채 프로세스 끝까지 쥔다. Linux는 두 소켓 모두 SO_REUSEADDR이어야 같은 주소를 겹쳐 bind할 수 있어 std/tokio `bind`(Unix에서 SO_REUSEADDR 켬)도 실패하고, 커널은 쥔 포트를 `bind(:0)`에 내주지 않는다. Windows의 std는 SO_REUSEADDR을 켜지 않아 역시 실패. 새 재현 시험이 이 동작을 직접 단언한다.
- `free_port()`: `floor + ((base + n) % span)` — `%`가 `+`보다 먼저라 범위 [low/3, low) 안. `u16` 변환은 low ≤ 65535라 안전. 프로세스 안 `NEXT` 카운터로 호출마다 다른 포트. 임시 범위 아래라 같은 묶음 시험의 `bind(:0)`가 그 포트를 받지 않는다 → daemon 시험의 stop→restart 사이에 포트를 빼앗기던 길도 함께 닫힘.
- 하드 제약: 새 `#[cfg]` 없음(`/proc` 읽기 + 49152 기본값), 새 .sh/.py 없음, socket2는 C 암호 의존이 아님.
- proxy_integration `wait_until`(at-4가 디스크에 닿을 때까지, 최대 5초): `persist_refreshed_tokens`의 CAS(`stored_credential_matches(disk, previous…) || disk_is_staler`, `config.rs:1337`)상 디스크가 at-4가 된 뒤 그 위에 쓸 수 있는 저장은 previous=at-4인 사건뿐이고, 5번째 갱신 전에는 그런 사건이 없다. 그래서 「at-4에 닿으면 사슬을 되돌릴 저장이 남지 않는다」는 주장이 맞다. 사슬이 깨지면(디스크 at-2에 머묾) 시간 초과로 실패하니 회귀 검출력도 유지된다.

## 운영 장면 (①~④)
- ① 쌓인 상태: 시험 도우미뿐이라 운영에 깔리는 상태가 없다. 버전만 바뀐 바이너리는 `BinaryUpgradeWatcher`/`auto_update` 기존 길을 그대로 탄다 — 확인함(제품 코드 변경 0, diff 확인).
- ② 두 번째 실행: `closed_port()`가 쥔 소켓은 프로세스가 끝나면 OS가 닫는다. 다음 `cargo test`가 같은 포트를 받아도 그때는 새로 쥔다 — 확인함(코드). 시험을 다시 돌려도 통과(위 35/35).
- ③ 순서 반대: daemon `want` 포트를 stop→restart로 다시 bind할 때 다른 시험의 `bind(:0)`가 그 사이에 끼어들 수 없다(임시 범위 밖) — 확인함(코드).
- ④ 외부 가정: OS 동작 두 가지를 가정한다 — (a) 쥔 비-listen 소켓에 다른 bind 불가 → 새 시험이 이 기계(Linux)에서 직접 단언하고 옛 코드에서 실패함을 확인. (b) `bind(:0)`가 `ip_local_port_range` 밖을 주지 않음 → Linux 커널 규칙, 이 기계의 범위 `/proc/sys/net/ipv4/ip_local_port_range`를 도우미가 직접 읽음. macOS·Windows는 IANA 49152 가정(아래 낮음 2).

## 지적

### 낮음 1 — 기존 코드(이 diff 밖): 줄 선 저장이 5번째 갱신보다 늦게 돌면 이미 쓴 토큰을 「더 새 디스크 값」으로 다시 받아들일 수 있음
- 자리: `crates/teamproxy-server/src/proxy.rs:645-737` (`TokenPersister::pending_write`·`save_once`), `crates/teamproxy-core/src/account_manager.rs:3836-3848` (`adopt_stored_credential`)
- 무엇: 이번 시험 변경을 확인하다 코드를 읽어 찾은 경합이다. **재현하지 않았다.** 차례: save2(사건 at-3)가 at-4를 base at-2로 디스크에 쓰고 persist_lock을 놓기 전에 at-4→at-5 갱신이 끼면 `latest`가 at-5로 바뀐다. save3(사건 at-4)의 `pending_write`는 계정이 at-5를 쥐었으니 at-5를 **이 사건의 base at-3** 위에 쓰려 한다 → 디스크 at-4 ≠ at-3이라 conflict, `already_on_disk`(디스크 == at-5)도 거짓 → `adopt_disk_tokens(at-4)`. 같은 `exp`면 `disk_is_staler`가 거짓이라 계정이 at-4/rt-4(이미 쓴 갱신 토큰)로 되돌아가고, save4(at-5)는 `pending_write`가 None이라 아무것도 쓰지 않는다 → 다음 갱신이 `invalid_grant`.
- 이번 diff와의 관계: 이번 시험은 디스크가 at-4가 되자마자 다음 단계로 가므로 5번째 갱신이 save3보다 먼저 올 수 있다. 하지만 그 뒤 단언이 `invalid` 개수뿐이라(5번째 갱신은 그 전에 live rt-4로 끝남) 시험이 흔들리지는 않는다. 제품 동작은 바뀌지 않았다.
- 고치는 방향(별도 레인): conflict일 때 디스크 값이 이 사건 자신의 `new_tokens`(우리가 쓴 사슬의 한 고리)면 받아들이지 말고 최신 토큰을 디스크 값 위에 다시 쓴다. `proxy.rs` 단위 시험 seam(`persist_lock`을 쥐고 `schedule`)에 ServerShared를 붙여 결정적으로 재현하는 시험을 먼저 둔다.

### 낮음 2 — `free_port()`의 임시 범위 하한을 macOS·Windows에서는 49152로 가정
- 자리: `crates/teamproxy-cli/tests/cli_integration.rs:173-178` (`ephemeral_port_low`)
- 무엇: Linux만 `/proc`에서 읽고, 그 밖은 49152 고정이다. 관리자가 동적 범위를 낮춘 Windows(`netsh int ipv4 set dynamicport`)·macOS(`net.inet.ip.portrange.first`)에서는 `free_port()`가 고른 포트가 `bind(:0)` 범위 안에 들어가 원래 경합이 그 기계에서만 되살아날 수 있다. 기본 설정에서는 맞고, 지금 검증 기계(맥·리눅스)는 기본값이라 시급하지 않다.
- 고치는 방향: 시험 도우미가 그 OS의 값을 읽게 하거나(`sysctl -n net.inet.ip.portrange.first`), 범위를 `low/3..low` 대신 더 낮은 고정 구간으로 둔다. `#[cfg]`는 platform 크레이트에만 둘 수 있으니 명령 실행 결과로 읽는 쪽이 맞다.

```hc-findings
낮음	crates/teamproxy-server/src/proxy.rs:680	기존 코드: 5번째 갱신보다 늦게 돈 줄 선 저장이 이미 쓴 토큰(at-4)을 디스크 값으로 다시 받아들일 수 있음(재현 안 함, 별도 레인)
낮음	crates/teamproxy-cli/tests/cli_integration.rs:173	free_port 임시 범위 하한을 macOS·Windows에서 49152로 가정 — 범위를 바꾼 기계에선 경합 재발 가능
```
