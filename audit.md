# 감사 보고 — tp-defects-midlow-1223 · f295f297ae2dfa98fa58a42f49bc0bf3c44b2261 (1차)

**결론: 높음 0 · 중간 3 · 낮음 17. 중간 3건을 고친 뒤 착지한다.**
레인이 고쳤다고 한 지적은 원래 장면이 모두 고쳐져 있었다. 예외는 cli 6으로, 승인 옵션 표에 빠진 것이 있다. 중간 1·2는 이번 고침이 새로 연 회귀다.

- 모델: Opus 5.6(`claude-opus-5-6`). effort는 세션 안에서 확인하지 못했다.
- 방식: proxy·accounts·신원(cli 2·9)·새 판 감지는 내가 직접 읽었다. platform/서비스, Gemini, CLI/GUI는 읽기 전용 하위 감사 셋이 읽었다. 중간 지적 셋은 내가 코드로 다시 확인했고, 낮음은 1번만 내가 재현했다(나머지는 하위 감사의 확인).
- 자체 점검 파일은 있고, 대조한 항목은 아래 지적 말고는 사실과 맞았다.

## 중간

### 중간 1. `crates/teamproxy-core/src/gemini_mcp/web.rs:1447` (`:1649`, `:635`) — 한도에 걸린 같은 Gemini 계정에 질문마다 다시 보낸다 (gemini 2의 회귀)
- **틀린 것**: 전송 뒤에는 실시간 모델의 등급(`prepared.chosen.mode_category`)으로 「모드별 검사가 이 요청을 이미 막는다」(`held`)고 보고 뒤로 밀림 표시를 하지 않는다. 다음 질문의 전송 전 검사(`check_account_pre_send_quota`)는 등록부에 저장된 `acc.models`에서 등급을 찾는다. 등록부에 그 모델이나 등급이 없으면 막는 것도 미는 것도 없다.
- **생기는 때**: 스캔에서 모델 목록 읽기가 실패해 `models: []`인 계정, 스캔 뒤 새로 나온 모델.
- **재현**: 등록부 `models: []`, Pro 잠김 + 1037로 세 번 연달아 물음. main은 2번째부터 다음 계정으로 넘어갔다. f295f29는 매번 A에 다시 보냈고 표시도 없었다. 풀림 시각까지 다른 계정으로 넘어가지 않는다.
- **시험이 못 잡은 까닭**: `a_locked_mode_behind_a_quota_error_blocks_only_that_mode`가 등록부에 등급을 미리 넣어 둔다.
- **방향**: `held`를 전송 전 검사와 같은 출처(등록부 계정 + 요청 모델)로 판정하고, 못 막으면 `Mode(…)` 표시로 뒤로 민다. `models: []` 시험을 더한다.

### 중간 2. `crates/teamproxy-server/src/lifecycle.rs:1384` · `crates/teamproxy-core/src/lifecycle.rs:281` — 자기 서비스가 띄운 서버를 「외부 감독자」로 보아 재설치를 거절한다 (P3의 회귀)
- **틀린 것**: `service_owns_server`가 `ServiceStatus.running`이 참일 때만 소유로 본다. 서비스가 도는데 상태 조회가 「돌지 않음」이면, 그 서버(기록 `supervision: supervisor`)는 `RestartPlan::Supervisor`가 되고 `install_pool_service`가 「외부 감독 프로세스가 …」로 거절한다. main의 설치에는 이 거절이 없었다.
- **장면 ㉠ macOS SSH**: `macos.rs`의 `service_definition` 주석이 「`launchctl list` misses it from an SSH session」이라고 적었는데 `service_status`는 여전히 `launchctl list`를 쓴다. SSH에서 `install --service`를 다시 돌리면 거절된다. 안내대로 `stop`해도 KeepAlive가 되살린다.
- **장면 ㉡ Windows**: 작업 스케줄러에서 「끝내기」를 누르면 작업은 Ready지만 `.cmd` 감독 루프와 서버는 남는다(`windows_render.rs`의 `stop_windows_service_with` 주석). 이때 설치/갱신이 거절된다. `restart`는 서버만 죽이고 기다리며 `.cmd` 갱신을 건너뛴다.
- **재현**: 가짜 OS로 「등록됨 · running=false · 서버=supervisor · 정의=이 설정」을 만들자 설치와 purge가 실패했다. macOS·Windows 실기는 확인하지 못했고, 두 장면의 근거는 저장소 주석이다.
- **시험**: `service_install_is_refused_before_anything_changes`가 바로 이 조합을 「거절이 맞다」로 고정하고 있다.
- **방향**: 상태를 실제에 맞게 잰다. macOS는 `launchctl print gui/<uid>/<label>`에서 pid를 읽는다. Windows는 작업 스크립트의 자손인지(`process_runs_under_task_scripts`)로 `server_descends_from_service`를 채우고, 자손이면 `running`이 아니어도 소유로 본다.

### 중간 3. `crates/teamproxy-cli/src/commands.rs:1816` — Claude 승인 옵션 `--permission-prompt-tool`·`--permission-prompts`가 표에 없다 (cli 6, 결정 8 「빠진 것을 채운다」)
- **재현**: 이 커밋의 실행 파일과 가짜 `claude`로 `teamclaude -p --permission-prompts none x`를 돌리면 `--dangerously-skip-permissions`가 앞에 붙는다. `--permission-prompt-tool …`도 같다. `--permission-mode plan`은 정상이다.
- **근거**: 이 기계의 Claude Code 2.1.356 실행 파일에 두 옵션이 있다(문자열로 확인, 실제 실행은 안 함).
- **결과**: 물을 일을 거절하거나 승인 도구에 맡기려던 무인 실행이 전부 승인으로 돈다.
- **방향**: 두 옵션을 표, 시험의 유지 목록, `docs/install/HUD.md`의 표에 더한다.

## 낮음

1. `crates/teamproxy-server/src/proxy.rs:3521` — 순간 429를 받은 계정과 소진된 계정이 섞이면 자리가 비었는데도 「every account is busy (at its concurrency limit)」 503으로 답한다. 모두 제외된 요청을 풀 전체로 다시 판정할 때, 이 요청에서만 제외된 계정이 「쓸 수 있음」이라 `AllCapped`가 된다. 재현(계정 둘, 업스트림 호출 2번): 새 코드는 Anthropic·Codex 모두 503 + 5초, main은 업스트림의 429 + 3600초. 클라이언트 재시도로 풀리므로 낮음. 방향: 빈자리가 있는데 이 요청에서 제외만 된 경우를 갈라 마지막 429를 돌려준다.
2. `crates/teamproxy-platform/src/linux.rs:167` — `EnvironmentFile`은 `Environment=`를 덮는데(systemd.exec(5)) 반대로 가정한다. 파일이 다른 설정을 주면 남의 서비스를 자기 것으로 본다. 지시문 문구대로 구현한 것이라 위반은 아니다.
3. `crates/teamproxy-server/src/lifecycle.rs:926` — 링크로 둔 설정을 `--purge`하면 토큰이 든 원본은 남는데 「설정 삭제: true」로 알린다.
4. `crates/teamproxy-server/src/lifecycle.rs:1419` — 설치가 데몬을 멈춘 뒤 서비스가 실제로 떴는지 보지 않는다. 등록만 되고 바로 죽으면 풀이 꺼진 채 「설치 완료」다. `wait_ready_replacement`로 확인하고 실패하면 데몬을 복구한다.
5. `crates/teamproxy-core/src/lifecycle.rs:289` — Windows에서 터미널로 띄운 서버와 도는 작업이 함께 있으면 그 서버를 서비스 소유로 보고 멈추지 않는다. 중간 2의 Windows 방향으로 함께 풀린다.
6. `crates/teamproxy-platform/src/lib.rs:2325` — 숨김 입력이 ESC만 버려 화살표(`[D`)와 붙여넣기 표식(`[200~`)이 키에 섞여 저장된다(가상 터미널 재현).
7. `crates/teamproxy-platform/src/linux.rs:1273`(macos.rs:1348) — 키를 묻는 중 SIGTERM으로 끝나면 터미널의 echo·isig가 꺼진 채 남는다(재현).
8. `crates/teamproxy-gui/src/backend.rs:6559` — `TEAMCLAUDE_CONFIG`가 없는 파일을 가리키면 2초 Dot 상태 조회가 그 파일을 Codex 설정으로 만들어 Claude 화면이 기본 설정으로 바뀐다(코드로 확인). Dot 제외 규칙이 있어 지휘 판단.
9. `crates/teamproxy-cli/src/commands.rs:4839` — `remote on`이 실제 포트가 아닌 설정 포트를 연결한다(전부터 있던 것, cli 11의 이웃).
10. `crates/teamproxy-cli/src/commands.rs:3888` — CLI `reload`가 측정 0·`error`도 성공으로 끝낸다(전부터 있던 것, gui 2의 이웃).
11. `crates/teamproxy-gui/src/backend.rs:5623` — 가져오기 안내가 `CLAUDE_CONFIG_DIR`를 무시하고, README의 `remote use` 예시 포트 8443은 기본 8456~8461과 다르다.
12. `crates/teamproxy-core/src/gemini_mcp/web.rs:1522` — HTTP 429 갈래는 여전히 다른 모드의 잠금 시각을 계정 한도로 읽어 뒤로 밀지 않는다(재현, main도 같음).
13. `crates/teamproxy-core/src/gemini_mcp/usage.rs:1028` — 2.0.45가 적어 둔 잘못된 계정 전체 차단이 올린 뒤에도, 시각이 지나거나 「사용량 새로고침」이 성공할 때까지 남는다(재현).
14. `crates/teamproxy-cli/src/gemini_mcp/rpc.rs:626` — 상대가 출력을 읽지 않으면 SIGTERM·SIGINT로 끝나지 않는다(재현, main은 즉시 끝남). 작업과 EGO를 멈춘 뒤의 대기라 빈 프로세스만 남는다.
15. `crates/teamproxy-core/src/gemini_mcp/ego.rs:710`(jobs.rs:318) — 확실히 안 보낸 실패·취소에도 「보냈을 수 있음」이 붙는다. 안전한 쪽의 오차이고, 붙어야 할 때 빠지는 갈래는 찾지 못했다.
16. `crates/teamproxy-core/src/gemini_mcp/accounts.rs:695` — 다른 구글 계정으로 바뀐 프로필이 앞 계정의 모델 목록을 물려받는다(재현, gemini 3의 빠진 자리).
17. `crates/teamproxy-gui/src/backend.rs:6210` — 정상 계정이 0개인 스캔에서 중계 새로고침 실패를 버린다(CLI는 알림).

## 확인해서 문제없던 것
- **proxy 2~8 · accounts 2·4·5·6·7 · coordinator**: 한 규칙의 401/503/429, 읽지 않는 클라이언트의 자리 반환, 요청 머리 시간 제한, 긴 Retry-After, 거절된 갱신 토큰을 다시 보내지 않음, 디스크 동기화의 풀 상한·계정 종류. Codex 전환 대기(`SwitchDraining`)는 지금 동작을 지키는 타당한 예외로 본다.
- **cli 2·9**: 폐기 요청은 CLI·앱 모두 `previous_refresh_token`만 쓰고, 이 값은 같은 신원으로 증명된 항목에만 있다. 다른 사람의 토큰을 폐기하는 길을 찾지 못했다.
- **표시 없는 새 판 감지**: 같은 지문을 두 번 본 뒤 한 번만 묻고, 새 판이 아니면 무시하며, 되돌아오면 거둔다. 되풀이 재시작 길을 찾지 못했다.
- **platform P1·P3·P4·P7~P17, gui 1·2·5~9·11~14, cli 5·6·8·10~12·14~17, gemini 1~3·5~13**: 원래 장면은 고쳐졌다(위 지적과 레인이 밝힌 P13 일부 제외). 미확인으로 남긴 4건(P18·gemini 4·14·cli 13)은 결정 10과 맞다.
- 더한 줄에 새 TODO·`#[ignore]`·`#[allow]` 0.

## 돌린 시험
- core 고른 31개, server 단위 58개, server 통합 `agy_hardening`·`audit_cursor`·`proxy_integration` 121개: 내가 돌려 모두 통과.
- 하위 감사가 돌린 것: platform 186개와 server `lifecycle` 53개(감사용 시험을 더한 사본), Gemini core 196 · CLI 52 · 가짜 agy 4, `cli_integration`에서 고른 10개, GUI에서 고른 13개. 모두 통과.
- 고치기 전 코드(main)에서 새 시험 셋이 실제로 실패함을 확인했다: `a_pool_without_a_working_account_…`(429≠401), `a_pool_that_is_only_busy_…`(429≠503), `a_tiny_continuity_sleep_cap_…`(min > max panic). 옛 코드가 오래 기다리므로 사본에서 대기 상한만 3초로 줄였다.
- 저장소 전체 검증은 규칙대로 돌리지 않았다.

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: **확인함** — 옛 `.server.json`(`startToken`만), 옛 설정의 없앤 키, 사용자 id 없는 Codex 항목, `startToken` 없는 잠금은 그대로 읽힌다. **지적** — Gemini 옛 차단(낮음 13), `models: []` 등록부(중간 1).
- ② 두 번째 돌 때: **지적** — 중간 1은 두 번째 질문, 중간 2는 재설치에서 나타난다. 그 밖의 재설치·재시작은 확인함.
- ③ 순서가 반대일 때: **확인함** — 서비스와 데몬의 앞뒤, 종료와 작업의 앞뒤.
- ④ 외부 가정: **지적** — `launchctl list`의 SSH 동작(중간 2), systemd 환경 파일 우선순위(낮음 2). **확인함** — Claude Code에 두 옵션이 있음.

## 미확인
- `taskkill /T`가 부모 pid만 보고 무관한 프로세스까지 끄는지. 우리 목록은 이미 완전하니 `/T`를 빼면 확실하다.
- Windows에서 새 프로세스의 첫 설정 잠금마다 PowerShell을 한 번 띄우는 비용.
- macOS·Windows 실기, 실제 EGO·Gemini 웹·Tailscale 승인 대기, P14 시험의 Windows 실행.
- 이어 쓰던 Gemini 대화에서 코드 13 뒤 새 대화로 한 번 다시 보내는 기존 갈래(`web.rs:1731`): 앞 전송이 갔는지 모르는 경우다. 결정 11의 「스스로 다시 보내지 않는다」를 글자대로 볼지는 지휘가 정한다.

```hc-findings
중간	crates/teamproxy-core/src/gemini_mcp/web.rs:1447	등록부에 모델 등급이 없으면 한도에 걸린 같은 Gemini 계정에 질문마다 다시 보냄(gemini 2 회귀)
중간	crates/teamproxy-server/src/lifecycle.rs:1384	상태 조회가 돌지 않음이면 자기 서비스의 서버를 외부 감독자로 보아 재설치를 거절함(P3 회귀)
중간	crates/teamproxy-cli/src/commands.rs:1816	Claude 승인 옵션 --permission-prompt-tool·--permission-prompts가 표에 없어 승인 생략이 붙음
낮음	crates/teamproxy-server/src/proxy.rs:3521	순간 429와 소진이 섞이면 자리가 비었는데 모두 바쁨 503으로 답함
낮음	crates/teamproxy-platform/src/linux.rs:167	EnvironmentFile이 Environment를 덮는 것을 반대로 가정함
낮음	crates/teamproxy-server/src/lifecycle.rs:926	링크로 둔 설정을 purge하면 토큰이 든 원본이 남는데 삭제로 알림
낮음	crates/teamproxy-server/src/lifecycle.rs:1419	설치가 데몬을 멈춘 뒤 서비스가 실제로 떴는지 확인하지 않음
낮음	crates/teamproxy-core/src/lifecycle.rs:289	Windows에서 터미널로 띄운 서버를 서비스 소유로 봄
낮음	crates/teamproxy-platform/src/lib.rs:2325	숨김 입력이 화살표·붙여넣기 표식을 키에 섞어 저장함
낮음	crates/teamproxy-platform/src/linux.rs:1273	키를 묻는 중 SIGTERM으로 끝나면 터미널 모드가 복원되지 않음
낮음	crates/teamproxy-gui/src/backend.rs:6559	없는 TEAMCLAUDE_CONFIG 파일을 Dot 상태 조회가 Codex 설정으로 만듦
낮음	crates/teamproxy-cli/src/commands.rs:4839	remote on이 실제 포트가 아닌 설정 포트를 연결함
낮음	crates/teamproxy-cli/src/commands.rs:3888	CLI reload가 한 계정도 못 재도 성공으로 끝남
낮음	crates/teamproxy-gui/src/backend.rs:5623	가져오기 안내 경로와 README remote use 예시 포트가 실제와 다름
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1522	HTTP 429 갈래가 다른 모드의 잠금 시각을 계정 한도로 읽음
낮음	crates/teamproxy-core/src/gemini_mcp/usage.rs:1028	옛 판이 적은 잘못된 계정 전체 차단이 올린 뒤에도 남음
낮음	crates/teamproxy-cli/src/gemini_mcp/rpc.rs:626	표준출력이 막히면 SIGTERM·SIGINT로 끝나지 않음
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:710	확실히 안 보낸 실패·취소에도 보냈을 수 있음이 붙음
낮음	crates/teamproxy-core/src/gemini_mcp/accounts.rs:695	다른 구글 계정으로 바뀐 프로필이 앞 계정의 모델 목록을 물려받음
낮음	crates/teamproxy-gui/src/backend.rs:6210	정상 계정 0개 스캔에서 중계 새로고침 실패를 버림
```
