# 감사 atqgw6k-i3w9cn — tp-token-purge-update-build-1223 (2차)

- 대상: `cdfe71f1e81959d0d729ed932480b3bf4dba0e1f` (1차가 본 `04587a3` 위에 커밋 2개: `c5cdf52`·`cdfe71f`)
- 모델: claude-opus-5-6
- 판정: **높음 0 · 중간 0 · 낮음 2**
- 1차의 중간 1건은 고쳐졌다. 낮음 네 건 가운데 셋도 풀렸고, 하나는 배포 때 실제 맥에서 확인할 일로 남았다.

## 1차 지적이 고쳐졌는가

| 1차 지적 | 결과 | 근거 |
|---|---|---|
| 중간 1 `--auto status`가 옛 서버를 「확인하지 않음」으로 말함 | 고쳐짐 | 임시 `HOME`에서 이름을 올리지 않는 서버(개발 빌드, `--port 0`)를 띄우고 돌렸다. 「떠 있는 서버(grok)가 업데이트를 확인하는지는 알 수 없습니다」, `"checksRunning":null`, `"serversUnconfirmed":["grok"]`가 나왔다. 서버가 없을 때는 「확인을 돌릴 서버·앱이 없어」와 `false`다. 2.0.44 릴리스 서버로는 돌려 보지 않았다 |
| 낮음 2 모든 유닉스 종료가 45초라는 문구 | 고쳐짐 | `SERVER_STOP_GRACE` 주석과 `CLAUDE.md`에 예외 둘(옛 `com.hyeongsu.team*`, `ExitTimeOut` 없는 plist의 `stop`)이 적혔다. 동작은 그대로다 |
| 낮음 3 `%h`·드롭인 | 고쳐짐 | 유닛 파일 대신 `systemctl --user show -p Environment` 값을 쓴다. 남은 빈틈은 아래 1 |
| 낮음 4 `launchctl print` 꼴 | 닫힘 | 지휘가 실제 맥에서 대조했다고 보고와 시험 주석에 적혀 있다. 이 감사는 맥에 닿지 못해 직접 보지 않았다 |
| 낮음 5 단독판의 자체 전환 | 남음 | 코드 변경 없음. 아래 2 |

## 낮음

### 1. `EnvironmentFile=`로 설정을 정한 systemd 유닛을 「기본 설정」 서비스로 잘못 본다
- 자리: `crates/teamproxy-platform/src/linux.rs:207` (조회는 194)
- 무엇이 틀렸나: `Environment`만 묻는다. 유닛이 `EnvironmentFile=`에서 `TEAMCLAUDE_CONFIG`를 받으면 그 속성에는 보이지 않는다. 그러면 「설정 이름 없음」이 되어, 유닛이 놓인 홈의 기본 설정이 주인이 된다. 확인할 수 없으면 건드리지 않는다는 지시문 B-5와 반대쪽으로 틀린다.
- 근거(재현): 일회용 유닛을 `EnvironmentFile=<임시 파일>`로 띄웠다. 프로세스 환경에는 값이 있는데 조회에는 비어 있다.
  ```
  Environment=
  EnvironmentFiles=…/env (ignore_errors=no)
  TEAMCLAUDE_CONFIG=/other/c.json      ← 실제 프로세스 환경
  ```
- 등급 까닭: 손으로 쓴 유닛에서만 생긴다. teamproxy가 만드는 유닛은 `Environment=`만 쓰고, 레인이 받은 리눅스 유닛 8개는 환경을 아예 정하지 않는다고 한다. 고치기 전에도 같은 빈틈이 있었다.
- 고치는 방향: `-p EnvironmentFiles`도 함께 묻고, `Environment`에 설정이 없는데 이 값이 있으면 `Unknown`으로 돌린다.

### 2. 가장 새 단독판이 터미널에서 스스로 통합판으로 넘어갈 수 있다 (1차 낮음 5, 그대로 남음)
- 자리: `crates/teamproxy-core/src/cli_tools.rs:444`
- 레인 보고의 「남은 위험 1」과 같다. 지시문대로 우회는 넣지 않았다. 배포 때 고장 난 3대에서 레인 요청과 `teambuild run`을 따로 확인해야 한다.

## 이번 고침이 새로 연 길
- `systemctl show`의 따옴표 꼴을 실제 systemd 255와 대조했다. 공백·한글·`"`·`$`·`%%`·`'`가 든 값이 `"TEAMCLAUDE_CONFIG=/home/u/my cfg/한글/\"q\"/\$x/100%%.json" B=2 "C=it's"`로 나왔고, 새 해석기가 기대하는 꼴과 같다. 자체 점검이 「공백 든 실물은 못 봄」으로 남긴 부분이다.
- `%%` 풀기는 유닛 파일을 읽을 때만 한다. systemd가 이미 푼 값을 두 번 풀지 않는다.
- 유닛 파일이 지워진 채 떠 있는 서비스는 전에는 「모름」이었고, 이제 관리자가 쥔 값으로 판단한다. 더 정확한 쪽이다.
- 새 `--json` 칸 이름이 `serversNotChecking`에서 `serversUnconfirmed`로 바뀌었다. 앞 이름은 릴리스된 적이 없고 저장소에 남은 곳도 없다.
- 「2.0.44까지」는 지금 `Cargo.toml` 판과 같다. 이 변경은 다음 판부터 실려야 맞는 말이 된다.

## 나머지 범위 (1차가 확인한 곳은 짧게)
- **A**: 갱신과 초기화권 사용이 `run_to_end` 한 곳에서 돌고 잠금을 태스크가 쥔다. 패닉이 나도 잠금과 「도는 일」 수가 남지 않는다.
- **B**: 서비스 제거 → 서버 정지 → 파일 삭제 순서다. 서비스를 못 지우거나, 서버를 못 끄거나, 포트를 모르는 프로세스가 쥐고 있으면 파일을 남긴다.
- **C**: 반복 작업은 교체할 수 있는 설치면 늘 만들어지고, 시작할 때 이름을 올린다.
- 새 의존성, `TODO`·`#[ignore]`·`#[allow]`·고정 sleep은 더해지지 않았다.
- 자체 점검 파일은 사실과 맞다. 머리 줄의 HEAD만 `04587a3`로 남아 있다(1차 처리 표는 덧붙었다).

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: 확인함. 옛 서버가 떠 있어도 「알 수 없음」으로 말한다(위 실행). 설정 이름이 없는 옛 유닛은 그 홈의 기본 설정으로 본다(시험 `lifecycle_treats_a_unit_without_a_config_as_the_default_configs_own_service`).
- ② 두 번째 실행: 확인함. 두 번째 purge는 파일이 없으면 바로 끝나고, 끝난 프로세스의 확인 기록은 pid와 시작 시각으로 걸러진다.
- ③ 순서가 반대일 때: 확인함. 서비스가 서버를 다시 띄우지 못하게 서비스를 먼저 지운다.
- ④ 외부 동작 가정: **지적**(낮음 1·2). `systemctl show` 꼴은 실물로 확인했다. macOS·Windows의 실제 동작은 이 기계에서 확인하지 못했다.

## 돌린 시험 (전체 검증은 규칙대로 돌리지 않음)
- platform lib 173, core lib 544, server lib 고른 것 62, cli lib 94, cli_integration의 uninstall 9, uninstall_scope 5, cursor_unified_cli 5, token_refresh_disconnect 5: 모두 통과.
- clippy(platform·core·server·cli, `--all-targets -D warnings`): 경고 0.
- 새 systemd 시험을 `04587a3`의 구현에 붙여 돌리면 실패한다(`left: Unknown`, `right: Config("/real/teamclaude.json")`).
- 앱(gui) 시험은 다시 돌리지 않았다. 2차 커밋이 앱 코드를 바꾸지 않았다. 레인 보고의 전체 시험 수(1594)도 다시 세지 않았다.
- 띄운 임시 서버와 일회용 유닛은 모두 끝났다.

```hc-findings
낮음	crates/teamproxy-platform/src/linux.rs:207	EnvironmentFile=로 설정을 정한 systemd 유닛을 기본 설정의 서비스로 잘못 본다
낮음	crates/teamproxy-core/src/cli_tools.rs:444	가장 새 단독판이 터미널에서 스스로 통합판으로 넘어갈 수 있어 고장 난 3대 확인이 필요하다
```
