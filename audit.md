# 감사 atqgvgj-u6jd0y — tp-token-purge-update-build-1223 (1차)

- 대상: `04587a3938dc2bb725d6c9cea1ea2953aa31b51a` (origin/main 위 커밋 5개, 26개 파일)
- 모델: claude-opus-5-6
- 판정: **높음 0 · 중간 1 · 낮음 4**
- 네 묶음의 핵심 결함(토큰 유실, 여섯 풀 삭제, 꺼짐·켜짐 무시, 통합판 실행)은 모두 막혔다. 중간 1건은 `self-update --auto status`가 옛 서버를 두고 사실과 다르게 말하는 것이다.

## 중간

### 1. `--auto status|on`이 실제로 확인을 돌리는 옛 서버를 「확인하지 않습니다」라고 말한다
- 자리: `crates/teamproxy-cli/src/commands.rs:6462` (판단은 같은 파일 6399~6418)
- 무엇이 틀렸나: `checkers`에 이름을 올리지 않은 서버를 모두 「확인하지 않는 서버」로 본다. 주석도 「꺼진 채 뜬 옛 빌드이거나 확인하지 않는 서버」라고 적었다. 빠진 경우가 있다. **켜진 채 뜬 옛 빌드(2.0.44까지)는 반복 작업을 돌리지만 `checkers`에 이름을 올리지 않는다.**
- 근거(코드): origin/main의 `spawn_headless_auto_update_with`는 설정이 켜져 있으면 반복 작업을 만든다. 상태 파일에는 `lastCheckAtMs`만 적고 `checkers`는 쓰지 않는다.
- 근거(재현): 임시 `HOME`에 `autoUpdate: true`와 10분 전 `lastCheckAtMs`를 두고, 고치기 전 빌드(`5c1ff12`) 서버를 `--port 0`으로 띄운 뒤 새 CLI를 돌렸다.
  ```
  자동 업데이트: 켜짐 — 다만 지금 확인을 돌릴 서버·앱이 없어 저절로 받지 않습니다.
  떠 있는 서버(grok)는 업데이트를 확인하지 않습니다 — 옛 버전이면 '<풀> restart' 뒤부터 확인합니다 …
  "checksRunning":false, "serversNotChecking":["grok"]
  ```
  재현의 한계: 개발 빌드 서버라 그 서버의 반복 작업은 실제로 돌지 않았다. 릴리스 빌드에서 돈다는 것은 위 코드로 확인했다.
- 언제 보이나: 새 판이 깔린 직후 실행 파일만 바뀌고 옛 서버가 아직 떠 있는 동안이다. 유휴가 될 때까지, 또는 감독이 없어 `pendingUpgrade`로 남은 서버면 다시 시작할 때까지 이어진다. 옛 판의 앱이 떠 있을 때도 「앱이 없다」고 나온다.
- 등급 까닭: 지시문 C는 「사실대로 말한다」를 요구한다. 깔리는 순간 이미 떠 있는 상태를 잘못 가정했고 시험이 덮지 않는다(`self_update_auto_says_on_but_nothing_checks_when_no_server_or_app_runs`는 「꺼진 채 뜬 옛 서버」만 가정한다). 안내대로 다시 시작해도 해는 없다.
- 고치는 방향: 이름을 올리지 않은 서버는 「확인하지 않음」이 아니라 「확인하는지 알 수 없음(옛 버전)」으로 말한다. 그런 서버가 있으면 첫 줄도 「없어」로 단정하지 않는다. 새 `--json` 칸도 같은 뜻으로 맞추고, 켜진 채 뜬 옛 서버 시험을 더한다.

## 낮음

### 2. 옛 LaunchAgent의 정지·재시작은 여전히 launchd 기본 20초인데, 문서는 모든 유닉스 종료가 45초라고 적었다
- 자리: `crates/teamproxy-platform/src/lib.rs:725`, 문구는 `crates/teamproxy-server/src/lifecycle.rs:39`와 `CLAUDE.md`
- `com.hyeongsu.team*`의 재시작은 `kickstart -k`, 정지는 `bootout`이다. 둘 다 그 plist의 `ExitTimeOut`(없으면 20초)을 따른다. 이번에 고친 `service_restart`는 새 이름표에만 쓰인다.
- 레인 보고는 「옛 plist의 stop」만 적었고 이 재시작은 빠졌다. 전보다 나빠진 것은 아니고, 갱신·저장이 20초를 넘을 때만 문제가 된다.
- 방향: 옛 서비스 재시작도 먼저 유예를 주고 끝내거나, 문구에 예외를 적는다.

### 3. systemd 유닛의 `%h` 같은 지정자와 드롭인을 풀지 않아 자기 유닛도 「다른 설정」이 된다
- 자리: `crates/teamproxy-platform/src/linux.rs:169` (`unit_env_value`는 146)
- `Environment=TEAMCLAUDE_CONFIG=%h/.config/teamclaude.json`이면 값이 `%h/…` 그대로 비교된다. 해석 자체는 전부터 있었지만, 이제 `install --service`가 이 값으로 거절하므로 손으로 쓴 유닛을 새 서비스로 바꾸지 못한다. `<유닛>.d/*.conf`도 읽지 않는다.
- 코드로만 확인했다. 이 기계에는 `team*` 유닛이 없어 실제로 이런 유닛이 있는지는 모른다. 틀려도 건드리지 않는 쪽이다.
- 방향: `systemctl --user show -p Environment`의 풀린 값을 쓴다.

### 4. `launchctl print` 출력 꼴을 실제 맥에서 대조하지 않았다
- 자리: `crates/teamproxy-platform/src/lib.rs:246`
- 레인도 「확인하지 못함」으로 밝혔다. 이 기계에서는 맥에 닿을 수 없어(`hc machine ls` 0대) 감사도 확인하지 못했다.
- 꼴이 다르면 「모름」이 되어 `install --service`가 자기 서비스도 거절하고 `uninstall`이 서비스를 남긴다. `stop`은 pid 일치로 계속 된다. 데이터 손실 쪽은 아니다.
- 방향: 착지 뒤 맥 한 대에서 `launchctl print gui/$(id -u)/com.teamproxy.claude`에 `path = …`와 `environment = {` 안의 `TEAMCLAUDE_CONFIG => …`가 있는지 본다.

### 5. 가장 새 단독판이 터미널에서 스스로 통합판으로 넘어갈 수 있다
- 자리: `crates/teamproxy-core/src/cli_tools.rs:444`
- 레인 보고의 「남은 위험 1」이다. 2026.12.15판은 `teambuild run`에서 통합판으로 넘어갈 수 있다고 한다. 고르는 규칙은 지시문대로이고 우회 금지도 지켰다. 레인(프록시 요청) 경로는 해당하지 않는다고 적혀 있다.
- 이 기계에는 Cursor CLI가 없어 감사에서 확인하지 못했다. 착지 뒤 고장 난 3대에서 레인 요청과 `teambuild run`을 따로 확인해야 한다.

## 묶음별로 확인한 것
- **A**: 갱신과 초기화권 사용이 `run_to_end` 한 곳에서 돌고 잠금을 태스크가 쥔다. 저장 예약이 「도는 일」 수에서 빠지기 전에 동기로 잡혀, 종료가 둘 다 0으로 잘못 보는 틈이 없다. 끝난 자식(좀비)은 살아 있지 않은 것으로 봐서 45초를 헛되이 기다리지 않는다. 서버의 신호 종료 드레인은 10초라 45초 계산과 맞는다.
- **B**: 별칭·머리말, 모르는 인자, 빈 값, `--purge` 단독이 지시대로다. CLI와 앱이 `purge_pool` 하나를 쓰고, 끄지 못하면 파일을 남긴다. 서비스 소유 판단은 install·uninstall·stop·restart·doctor·앱이 같은 함수를 쓴다.
- **C**: 서버는 바퀴마다, 앱은 확인 직전·내려받기 직전·2초마다 같은 판정을 부른다. 누르는 중인 스위치는 파일 값에 되돌아가지 않는다. 영구 보류는 서명·주소·미지원에만 남았다.
- **D**: Cursor 실행 파일을 찾는 곳(레인 2곳, `run`, `cli status`, `doctor`)이 모두 한 함수를 거친다. 통합판만 있으면 프로세스를 띄우지 않는다. `resolve_pool_cli_bin`의 `expect`에 Cursor로 들어오는 호출은 없다.
- 새 의존성·설정 키·환경 변수, `TODO`·`#[ignore]`·`#[allow]`·고정 sleep은 더해지지 않았다. 바꾼 옛 단언은 보고에 까닭이 있고 뜻이 맞다.
- 자체 점검 파일의 `systemctl --user show` 대조(없는 유닛은 `not-found`와 빈 `FragmentPath`)는 이 기계에서 다시 돌려 같음을 확인했다.

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: **지적**(중간 1). 상태 파일의 모르는 칸은 옛 판·새 판 모두 보존한다. 앱에 남은 옛 보류 판은 이 판보다 새것이 아니라 막지 않는다.
- ② 두 번째 실행: 확인함. 두 번째 purge는 아무것도 하지 않고(시험 있음), 끝난 프로세스의 확인 기록은 pid와 시작 시각으로 걸러진다.
- ③ 순서가 반대일 때: 확인함. 서비스를 먼저 지우고 서버를 끄고 파일을 지운다. 서비스 제거가 실패하면 파일을 남긴다.
- ④ 외부 동작 가정: **지적**(낮음 3·4·5).

## 돌린 시험 (전체 검증은 규칙대로 돌리지 않음)
- 04587a3: core lib 544, platform lib 173, server lib 고른 것 61, cli lib 94, cli_integration의 uninstall 9, gui 고른 것 30, 새 통합 시험 5+5+5, testkit(시간 규칙 포함) 12. 모두 통과.
- 고치기 전(`5c1ff12`, 새 시험만 있고 고침 없음): uninstall_scope 3개, cursor_unified_cli 2개, token_refresh_disconnect 4개가 실패했다. 새 시험이 옛 결함을 실제로 잡는다.
- 레인 보고의 전체 시험 수(1593)는 다시 세지 않았다.

```hc-findings
중간	crates/teamproxy-cli/src/commands.rs:6462	--auto status가 켜진 채 뜬 옛 서버를 업데이트를 확인하지 않는 서버로 잘못 알린다
낮음	crates/teamproxy-platform/src/lib.rs:725	옛 LaunchAgent의 정지·재시작은 20초 유예 그대로인데 문서는 모든 유닉스 종료가 45초라고 적었다
낮음	crates/teamproxy-platform/src/linux.rs:169	systemd 유닛의 %h 지정자와 드롭인을 풀지 않아 자기 유닛도 다른 설정으로 보고 install을 거절한다
낮음	crates/teamproxy-platform/src/lib.rs:246	launchctl print 출력 꼴을 실제 맥에서 대조하지 않았다
낮음	crates/teamproxy-core/src/cli_tools.rs:444	가장 새 단독판이 터미널에서 스스로 통합판으로 넘어갈 수 있어 고장 난 3대 확인이 필요하다
```
