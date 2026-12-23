# 감사 보고 — tp-defects-midlow-1223 · e14f9e7f79cbb4e4530ed9c2512e386f3867d1b1 (2차)

**결론: 높음 0 · 중간 0 · 낮음 10. 착지해도 된다.**
1차의 중간 3건은 모두 고쳐졌고, 이번 고침이 새로 연 높음·중간 회귀는 찾지 못했다. 낮음 10건 가운데 새것은 2건이고, 나머지 8건은 레인이 「지휘 결정으로 다음에」라고 적고 남긴 1차 지적이다.

- 모델: Opus 5.6(`claude-opus-5-6`). effort는 세션 안에서 확인하지 못했다.
- 방식: 1차 뒤의 변경(`f295f297..e14f9e7`, 26개 파일)을 직접 읽고 부르는 곳을 따라갔다. 그 앞의 변경은 1차 감사의 확인을 그대로 받고 다시 읽지 않았다.
- 자체 점검 파일은 있고, 대조한 항목은 사실과 맞았다.
- 감사 지시문의 「지휘 지시」 칸은 비어 있다. 장기 토큰 가져오기, 답 없는 새 판 다시 묻기, 낮음 8건 미룸이 지휘 결정이라는 근거는 레인 보고서뿐이다.

## 1차 지적이 고쳐졌는가

| 1차 지적 | 결과 | 근거 |
|---|---|---|
| 중간 1 (Gemini 같은 계정에 되풀이) | 고쳐짐 | 전송 뒤 판정이 전송 전 검사와 같은 등록부 등급을 쓴다. 새 시험은 옛 `web.rs`에서 실패한다(두 번째 질문이 B가 아니라 A로 감) |
| 중간 2 (자기 서비스의 서버를 외부 감독자로 봄) | 코드상 고쳐짐, 실기 미확인 | macOS는 `launchctl print gui/<uid>/<label>`의 pid, Windows는 작업 스크립트의 자손인지로 판정한다. 진짜 외부 감독자 다섯 장면은 여전히 거절한다 |
| 중간 3 (Claude 승인 옵션 둘) | 고쳐짐 | 표·시험·`HUD.md`에 모두 들어갔다 |
| 낮음 1 (429 대신 503) | 고쳐짐 | 새 시험은 옛 `proxy.rs`에서 503 「every account is busy」로 실패한다 |
| 낮음 2·3·4·5·6·7·14·16 | 고쳐짐 | 코드와 시험 확인. 4는 아래 낮음 1이 남고, 5의 Windows 실기는 미확인 |
| 낮음 8·9·10·11·12·13·15·17 | 남음 | 레인이 미룬 것. 아래 낮음 3~10 |

## 낮음 — 새로 찾은 것

1. `crates/teamproxy-server/src/lifecycle.rs:1466` — 서비스의 서버가 뜨지 않아 설치를 되돌릴 때, 설치 전 상태로 돌아가지 않는다. `service_uninstall`만 불러 전에 있던 등록도 지우고, macOS에서는 백업으로 옮긴 옛 LaunchAgent(`com.hyeongsu.*`)를 되살리지 않는다. 옮긴 사실은 성공 결과에만 실려 오류 글에는 없다.
   - 장면: 데몬이 도는 채 `install --service` → 서버가 안 뜸 → 데몬은 되살아나지만, 전에 있던 로그인 자동 시작은 사라진다.
   - 근거: 코드로 확인(재현 안 함). 서버는 계속 돌고 plist 백업도 남아 낮음이다.
   - 방향: 플랫폼 설치가 이미 쓰는 되돌리기 정보(`previous`·`retire`)를 이 갈래에서도 쓰거나, 적어도 오류 글에 무엇이 사라졌는지 적는다.
2. `crates/teamproxy-platform/src/lib.rs:5673` — 시험 `only_lasting_executables_are_registrable`이 빌드 폴더 위치에 기댄다. 빌드 폴더가 `$TMPDIR` 안이면 자기 실행 파일이 임시 파일로 분류돼 실패한다.
   - 재현: `CARGO_TARGET_DIR=$TMPDIR/tgt`에서 실패, 같은 실행 파일을 `TMPDIR`만 바꿔 돌리면 통과. 제품 결함은 아니다.
   - 방향: 마지막 단언에 분류 조건을 직접 넣은 가짜 경로를 쓴다.

## 낮음 — 1차에서 미룬 것(그대로 남음)

3. `crates/teamproxy-gui/src/backend.rs:6566` — 없는 `TEAMCLAUDE_CONFIG` 파일을 Dot 상태 조회가 Codex 설정으로 만든다.
4. `crates/teamproxy-cli/src/commands.rs:4847` — `remote on`이 실제 포트가 아닌 설정 포트를 연결한다.
5. `crates/teamproxy-cli/src/commands.rs:3898` — CLI `reload`가 한 계정도 못 재도 성공으로 끝난다.
6. `crates/teamproxy-gui/src/backend.rs:5627` — 가져오기 안내가 `CLAUDE_CONFIG_DIR`를 무시하고, README의 `remote use` 예시 포트 8443이 기본값과 다르다.
7. `crates/teamproxy-core/src/gemini_mcp/web.rs:1529` — HTTP 429 갈래가 다른 모드의 잠금 시각을 계정 한도로 읽는다.
8. `crates/teamproxy-core/src/gemini_mcp/usage.rs:1028` — 옛 판이 적은 잘못된 계정 전체 차단이 올린 뒤에도 남는다.
9. `crates/teamproxy-core/src/gemini_mcp/ego.rs:710` — 확실히 안 보낸 실패·취소에도 「보냈을 수 있음」이 붙는다.
10. `crates/teamproxy-gui/src/backend.rs:6204` — 정상 계정이 0개인 스캔에서 중계 새로고침 실패를 버린다.

3~7은 지금 코드에서 해당 줄을 다시 봤다. 8·9·10은 1차 뒤 바뀐 줄에 없다는 것만 확인했다.

## 새로 들어온 동작에서 확인한 것
- **장기 토큰 가져오기**: CLI와 앱의 저장이 `place_oauth_import` 하나를 거친다. 로그인·API 키 계정을 덮는 길, 이전 토큰을 폐기하는 길, 토큰이 출력에 남는 길은 없다.
- **답 없는 새 판 다시 묻기**: 간격은 30초부터 두 배씩 최대 15분이다. 답이 없다는 것만으로는 서버를 내리지 않고, 답한 파일은 다시 묻지 않는다.
- **링크 설정의 purge**: 링크만 지우고 원본이 남는다고 CLI·앱이 같은 문구로 알린다. JSON은 `purged: false`와 `purgeKept`를 낸다.
- **숨김 입력**: SIGTERM에서 원래 터미널 모드를 되돌린다(리눅스 시험 통과).
- `origin/main` 대비 더한 줄에 TODO·`#[ignore]`·`#[allow]`·`thread::sleep` 0, 1차 뒤 새 의존성 0.

## 돌린 시험
| 범위 | 결과 |
|---|---|
| platform | 185 통과 · 1 실패(위 낮음 2). 실패한 시험은 `TMPDIR`를 바꿔 다시 돌려 통과 |
| core(gemini·lifecycle·enrich·config) | 267 통과 |
| server 단위(lifecycle·upgrade_watcher) | 82 통과 |
| server `proxy_integration`(429·busy·dead·login) | 10 통과 |
| CLI | `gemini_mcp` 5 · `cli_integration` 10 · 단위 5 통과 |
| GUI(install·uninstall·import) | 45 통과 |

- macOS·Windows 타깃은 platform의 시험 코드까지 `cargo check`를 통과했다. 실행은 하지 못했다.
- 고치기 전 코드에서의 실패는 새 시험 둘(중간 1·낮음 1)만 확인했다. 나머지는 레인의 기록이다.
- 저장소 전체 검증은 규칙대로 돌리지 않았다.

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: **확인함** — `source`가 없는 옛 장기 토큰 항목은 갱신 토큰·uuid·이메일이 모두 비었을 때만 장기 토큰으로 본다. `models: []` 등록부도 시험이 덮는다. **지적** — 옛 Gemini 차단(낮음 8).
- ② 두 번째 돌 때: **확인함** — 자기 서비스 위의 재설치는 서버를 따로 끄지 않고, 같은 이름의 토큰 재가져오기는 토큰만 바꾼다. **지적** — 실패한 재설치는 옛 등록을 지운다(낮음 1).
- ③ 순서가 반대일 때: **확인함** — 데몬이 먼저 도는 채 설치, 서비스의 서버가 안 뜨는 경우, 터미널 서버와 도는 작업이 함께 있는 경우를 시험이 덮는다.
- ④ 외부 가정: **미확인** — `launchctl print`의 정상 출력은 레인이 실물 확인을 전해 적었다. 작업이 없을 때의 오류 문구(`Could not find service`·`Could not find domain`)는 실물로 보지 못했다. 다른 문구가 오면 「없음」이 아니라 오류로 처리해 설치·중지가 멈춘다.

## 미확인
- macOS·Windows 실기: SSH에서의 재설치, 「끝내기」 뒤 재설치, 숨김 입력. 이 자리의 hc에는 등록된 다른 기계가 없어 읽기 조회도 못 했다.
- 실제 EGO·Gemini 웹·Tailscale.

```hc-findings
낮음	crates/teamproxy-server/src/lifecycle.rs:1466	서비스 서버가 뜨지 않아 설치를 되돌릴 때 전에 있던 등록과 옛 LaunchAgent를 되살리지 않음
낮음	crates/teamproxy-platform/src/lib.rs:5673	시험 only_lasting_executables_are_registrable이 빌드 폴더가 TMPDIR 안이면 실패함
낮음	crates/teamproxy-gui/src/backend.rs:6566	없는 TEAMCLAUDE_CONFIG 파일을 Dot 상태 조회가 Codex 설정으로 만듦
낮음	crates/teamproxy-cli/src/commands.rs:4847	remote on이 실제 포트가 아닌 설정 포트를 연결함
낮음	crates/teamproxy-cli/src/commands.rs:3898	CLI reload가 한 계정도 못 재도 성공으로 끝남
낮음	crates/teamproxy-gui/src/backend.rs:5627	가져오기 안내 경로와 README remote use 예시 포트가 실제와 다름
낮음	crates/teamproxy-core/src/gemini_mcp/web.rs:1529	HTTP 429 갈래가 다른 모드의 잠금 시각을 계정 한도로 읽음
낮음	crates/teamproxy-core/src/gemini_mcp/usage.rs:1028	옛 판이 적은 잘못된 계정 전체 차단이 올린 뒤에도 남음
낮음	crates/teamproxy-core/src/gemini_mcp/ego.rs:710	확실히 안 보낸 실패·취소에도 보냈을 수 있음이 붙음
낮음	crates/teamproxy-gui/src/backend.rs:6204	정상 계정 0개 스캔에서 중계 새로고침 실패를 버림
```
