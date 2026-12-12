# 감사 atpxh5z-v8309b — tp-default-cli @ 67b1a198fb5ffc32aa6acdf4eb6198d59f1c1c1a (1차, 읽기 전용)

감사자 모델: claude-opus-5-5. 범위: `git diff origin/main...67b1a19` (README, cli commands.rs·cli_integration.rs, core cli_tools.rs, gui backend.rs·state.rs — 6파일 +348/−8).

## 판정 요약
높음 0 · 중간 0 · 낮음 2. 원 지시문의 범위·완료 조건(없는 Claude Code·Codex·agy만 공식 설치기로 자동 설치, Grok/Cursor 선택 유지, Gateway 제외, CLI `install`과 복사형 앱의 최초 정상 GUI 실행 1회, 뜻하지 않은 설치 금지, 기존 설치·로그인 보존, 중복 실행 방지, 개별 실패·재시도 안내, 재시작 없는 상태 갱신, 자동 인증 없음, 문서, 오프라인 시험)을 모두 충족한다. 착지해도 된다.

## 자체 점검(precheck) 대조
- 파일 있음. 이웃·운영 장면·바깥 가정·전체 검증·「작업 중 발견해 함께 고침」(fd 잠금 → `acquire_config_lock` 교체) 모두 적혀 있다.
- 사실 확인: `install_external_cli` 호출자 3곳(CLI `install_one_cli`·`auto_install_missing_clis`, GUI `backend::install_external_cli`)이 모두 core `install_external_cli_with`의 새 잠금을 거친다 — `git grep` 확인함.
- 작은 부정확: 「기존 통합 시험의 install 호출 5곳」은 실제로는 시험 3개 안의 호출 7곳이고, 7곳 모두 `--no-clis`가 붙었다(`cli_integration.rs:312·388·391·403·406·985·1017`). 결과에는 영향 없음.
- 빠진 것: 없음(아래 낮음 1이 시험 쪽 빈칸).

## 확인한 것 (근거)
- **뜻하지 않은 설치 경로 없음**: 저장소 안에서 `install` 서브명령을 스스로 부르는 코드는 없다(`git grep '"install"'`·`arg("install")` — 진입은 `commands.rs:348` 사용자 호출뿐). GUI 「CLI·서비스 설치」 버튼은 `install_cli_and_services_at`(backend.rs:3829)로 링크·서비스만 만들고 CLI 설치를 부르지 않는다. 자기 업데이트(updater.rs)·headless 자동 업데이트·서비스·`.claude/herdr-verify.sh`·herdr-tools/개인 설정/`~/.local/bin`에도 `teamproxy install` 자동 호출 없음.
- **시험이 네트워크에 안 나감**: 시험 폴더의 `install` 호출은 모두 `--no-clis`이거나(7곳), 새 시험(`cli_integration.rs:1640`)처럼 빈 PATH·임시 HOME에서 세 CLI를 모두 env override로 지정하거나 대상 풀을 빼서 설치 단계 자체가 비게 했다. core 기존 시험 중 `InstallOptions::default()`를 쓰는 것은 Gateway 거절 시험(cli_tools.rs:1604) 하나인데 잠금 전에 돌아가 실제 `~/.config/teamproxy`에 잠금 파일을 만들지 않는다. GUI 시험은 iced `Task`를 실행하지 않으므로 `persist_prefs`·설치가 실제로 돌지 않는다.
- **잠금 위치**: `private_temp_root()` = `<config>/teamproxy/tmp` → 잠금은 `<config>/teamproxy/external-cli-<id>.lock`, 사용자별이다(Linux `/tmp` 공유 문제 없음). `Duration::ZERO`여도 죽은 PID 잠금은 회수 후 `continue`로 다시 잡는다(config.rs:1049). 같은 프로세스가 같은 CLI를 다시 잡으면 `owner.pid == my_pid`라 stale로 안 보고 거절 — GUI의 기존 「두 번 시작 금지」와 맞다.
- **최초 실행 판정 순서**: `boot`에서 `is_first_gui_launch()`가 `load_gui_preferences`·서버 시작·`persist_prefs`보다 먼저 계산된다(state.rs:871). main.rs의 단일 인스턴스 잠금·글꼴 탐색은 설정 파일을 쓰지 않는다.
- **최초 시작 뒤 다시 안 돎**: `arm_cli_auto_install`이 설정 파일을 만들고, `start_pending_cli_auto_install`은 `mem::take`로 한 번만 소비한다. 시작 때 CLI 감지는 1회(state.rs:891)라 첫 결과가 오래된 결과로 버려져 놓치는 길은 없다.
- **선택 유지·보존**: `wants_auto_install`이 세 풀 + `bin_path` 없음일 때만 참. env override가 없는 파일을 가리켜도 `bin_path=Some`이라 건드리지 않는다(cli_tools.rs:457 설명과 일치). 비JSON 경로는 `install_one_cli`의 「이미 설치됨」 재확인도 거친다.
- **JSON 계약**: `install --json`에 `clis` 배열이 더해졌고 설치기 출력은 stderr로 간다. `ok`·종료 코드는 링크·서비스만 반영(주석으로 명시) — README와 일치. 이 JSON을 읽는 저장소 안 소비자는 없다.
- **하드 제약**: 새 JS/TS/Python/Shell 파일 없음, 새 의존성 없음, 새 `#[cfg]` 없음(OS 분리 유지), 고정 sleep·임의 timeout 없음.

## 운영 상태 넷
- ① 이미 쌓인 상태: 기존 사용자(GUI 설정 파일 또는 풀 설정 있음)는 최초로 안 본다 — `first_gui_launch_only_without_gui_prefs_and_pool_configs`(옛 `teamcursor.json` 포함). 옛 GUI는 시작마다 설정 파일을 쓰지 않으므로 「설정 한 번도 안 바꾸고 계정도 없는」 옛 사용자는 업데이트 뒤 최초로 보인다 → 낮음 2.
- ② 두 번째: GUI는 설정 파일 생성 + `mem::take`로 재시작·새로고침에서 다시 안 돎(`first_start_installs_only_the_missing_auto_install_clis_once`). CLI 재실행은 설치된 CLI를 건너뜀.
- ③ 순서 반대(앱 최초 실행과 터미널 `install`이 동시에): CLI별 잠금이 늦게 온 쪽을 다운로드 전에 거절하고 재시도 명령을 알린다 — `a_second_install_of_the_same_cli_is_refused_while_the_first_holds_the_lock`.
- ④ 외부 서비스: 공식 설치기의 실제 동작은 이 레인이 새로 가정한 것이 아니고 기존 `cli install` 경로를 그대로 쓴다. 레인이 실제 `cli status --json`을 읽기로 돌려 `binPath` 칸을 확인했다(precheck). 확인함.

## 돌린 시험 (이 사본, 작업 트리 변경 없음)
`cargo test -p teamproxy-core -p teamproxy-gui -p teamproxy-cli -- auto_install a_second_install_of_the_same_cli first_gui_launch first_start_installs no_auto_install_unless install_cli_summary e2e_ a_running_install` → 16개 통과, 실패 0(cli_tools 5개 — 규칙 1·잠금 1·e2e 설치 3, updater e2e 6개, GUI 4개, CLI 요약 1개).
통합 시험 `install_auto_cli_step_keeps_present_clis_and_skips_overrides_and_other_pools`는 **돌리지 못함**: 이 기계 디스크가 가득 차(여유 117MB, `No space left on device`) 빌드가 실패했다. 감사가 만든 빌드 폴더(3.4G)는 지웠고 지금 여유 3.5G — 다시 빌드하면 또 채울 수 있어 멈췄다. 이 시험은 레인 전체 검증(891 통과)에 들어 있고, 코드를 읽어 네트워크에 나가지 않음을 확인했다(위). 새 시험은 새 함수(`wants_auto_install`·`lock_cli_install`·`first_gui_launch_at`·`arm_cli_auto_install`)를 부르므로 origin/main에서는 컴파일부터 실패한다.
※ 지휘 참고: 이 기계(감사 터미널 기계) 디스크 여유가 매우 적다 — 다른 레인 빌드도 같은 오류를 낼 수 있다.

## 지적

### 낮음 1 — CLI `install`의 자동 설치 반복문에 실제 설치 쪽 오프라인 시험이 없다
- 자리: `crates/teamproxy-cli/src/commands.rs:4738` (`auto_install_missing_clis`)
- 무엇: 시험은 「아무것도 설치하지 않는」 쪽(override·대상 밖 풀)과 요약 문구만 본다. 「없는 CLI를 골라 설치 호출 → 하나가 실패해도 다음 진행 → `clis` JSON 보고 → 취소 뒤 남은 것은 취소로 보고」는 CLI 쪽에서 덮이지 않는다(GUI 쪽은 state 시험이 덮음). 반복문이 `?` 없이 단순해 지금 결함은 없다.
- 근거: `InstallerSource::Custom`은 일부러 env로 열 수 없어 바이너리 통합 시험으로는 이 길을 돌릴 수 없다.
- 고치는 방향: 반복문을 「설치 함수」를 인자로 받는 작은 내부 함수로 나눠 대역 설치기(실패·성공 섞기)로 단위 시험 하나를 둔다. 나중에 해도 됨.

### 낮음 2 — 「업데이트 뒤 실행에서는 설치하지 않습니다」가 일부 옛 사용자에게는 사실이 아니다
- 자리: `crates/teamproxy-gui/src/backend.rs:504` (`is_first_gui_launch`), README.md:80
- 무엇: 옛 GUI는 설정을 바꾸거나 앱 안 업데이트를 할 때만 `teamproxy-gui.json`을 쓴다(`boot_self_update`의 `pending_updated_from` 등). 설정을 한 번도 안 바꾸고 계정(풀 설정)도 없는 옛 사용자가 DMG를 새로 받아 덮어 실행하면 「최초 실행」으로 보고 없는 CLI를 설치한다. 계정이 없는 사용자라 사실상 새 설치와 같아 해는 작다.
- 고치는 방향: README 문구를 「GUI 설정 파일이나 풀 설정이 있으면(업데이트 뒤 실행 포함) 설치하지 않습니다」처럼 판정 조건으로 바로 쓰거나, 그대로 두고 알려진 한계로 적는다.

## 확인 못 함
- GUI 최초 실행에서 세 공식 설치기가 동시에 돌 때 셸 rc(`~/.zshrc` 등) PATH 추가가 겹치는지는 실제 설치기를 돌려야 알 수 있어 보지 않았다(실설치 금지). CLI 쪽은 차례대로 돈다.

```hc-findings
낮음	crates/teamproxy-cli/src/commands.rs:4738	CLI install 자동 설치 반복문(실패 뒤 계속·clis 보고·취소)에 실제 설치 쪽 오프라인 시험 없음
낮음	crates/teamproxy-gui/src/backend.rs:504	설정 파일·계정 없는 옛 GUI 사용자는 업데이트 뒤 첫 실행을 최초 실행으로 봐 README 문구와 어긋남
```
