# 감사 audit-atq3pg0-lnqsl8 — tp-gui-scroll-jump @ 0790140206fdbecd5c675c259b4838076a20cc68 (2차, 읽기 전용)

감사자: Claude Opus 5.5 (claude-opus-5-5) · mini-m4 · 버리는 사본 `/Users/hyeongsukim/.hctmp.noindex/29vewj/rc`(HEAD 0790140)에서 시험. 원 작업 트리는 읽기만 함(HEAD 0790140, 변경 없음).

## 판정 요약
높음 0 · 중간 0 · 낮음 1.
1차 지적 셋은 모두 반영됐다. 남은 것은 실측 장면(03:40 스캔 중 튐)을 라이브로 재현하지 못한 점이다. 레인은 이 사실을 완료 보고 줄에 적어 지휘(t1cd4)에 넘겼다. 1차 보고서의 고치는 방향 (c)와 맞으므로 낮음으로 둔다.

## 1차 지적별 확인
1. [중간 → 해소] 스캔 중 튐 장면의 원인 미확인
   - 자체 점검에 「배너 없는 스캔·갱신·토스트 경로(1~7단계)는 고치기 전 코드에서도 위치 유지, 튐은 update_banner 등장·소멸 때뿐」이라고 범위를 정확히 적었다.
   - 라이브 재현 시도: `/Applications/TeamProxy.app` v2.0.35를 격리 임시 HOME과 `TEAMPROXY_*` 덮어쓰기로 띄웠다. 화면 잠금(loginwindow) 때문에 클릭이 닿지 않아 끝내지 못했다고 적었다.
   - 완료 보고 줄(`events.tsv` 2026-12-15T19:13:35Z)에 「라이브 미재현(loginwindow)」이 들어가 지휘 t1cd4로 갔다.
   - 감사가 덧붙이는 정황 증거: mini-m4의 풀 서버 넷이 03:39:09~03:39:21에 다시 떴다(`~/.config/team*.server.json` `startedAt`). v2.0.35가 실측(03:40) 바로 전에 깔렸다는 뜻이다. pro-m5max GUI도 그 무렵 새 판을 내려받으며 배너를 숨겼다가 띄웠을 수 있다. 「배너 토글이 실측 원인」이라는 해석과 맞는다. 다만 다른 기계라 증명은 아니다(아래 낮음).
2. [낮음 → 해소] 합성 화면 대신 실제 `dashboard::view`
   - `dashboard.rs`가 `view_with_renderer<'a, R>`로 일반화됐다. 내부 도우미 `chip`·`kpi_*`·`section_header`·`cumulative_card`·`cli_onboarding_banner`·`account_card`·`gauge_widget`과, `install.rs`의 `log_viewer`·`failure_actions`·`cli_install_controls`도 같이 바뀌었다. 공개 `pub fn view`는 시그니처 그대로 위임만 한다. 운영 렌더러(`iced::Renderer`)에서 동작은 같고, 타입 매개변수만 늘었다.
   - `agy_root`는 이제 실제 대시보드를 그린다. 계정 8개(사용 가능 6, 한도 2)와 KPI·누적 카드, 맨 아래 Gemini 웹 MCP 카드가 들어간다.
   - **고치기 전 구조로 되돌려 다시 실행**: 사본의 `compose_root`에서 배너 칸만 옛 조건부 `column`으로 바꿔 돌린 뒤 `git restore`로 원복했다(`git status` 깨끗함 확인).
     ```
     main_scroll_has_fixed_id_and_survives_update_banner_toggle ... FAILED (before=420, after=0)
     main_scroll_survives_gemini_card_actions_and_periodic_refresh ... FAILED
        main scroll jumped at `update banner shown while busy`: expected 450, got 0
     ```
     실제 대시보드로 바꾼 뒤에도 시험이 회귀를 잡는다. 실제 대시보드에 시험이 헛통과하는 지름길이 생기지 않았다.
3. [낮음 → 해소] 고정 Id를 원인으로 적은 것
   - `MAIN_SCROLL_ID`(mod.rs:15-21)와 `SIDEBAR_SCROLL_ID`(sidebar.rs:12-14)의 문서 주석을 고쳤다. 「Tree::diff는 위치+Tag로 맞추고 Id를 보지 않는다, Id는 시험·operation용」이라고 정확히 적었다.

## 이번 차수에서 새로 본 것
- 새 시험(역순): 토스트가 먼저 떠 있고 모달이 열린 뒤 토스트가 만료되는 경우다(mod.rs:749-760). 옛 가변 `stack`에서도 이 순서는 모달 인덱스가 바뀌지 않아 통과한다. 회귀 시험이 아니라 4칸 고정 구조를 지키는 시험이다. 1차 「③ 순서 반대 — 시험 없음」을 메운다. 문제없다.
- `stack` 칸 순서 `[base, toast, add_modal, confirm_modal]`은 옛 push 순서와 같다(`git show origin/main:…/views/mod.rs`). 그래서 토스트와 모달이 겹칠 때의 z 순서도 바뀌지 않았다.
- 시험 결과(사본, HEAD 0790140)
  - `cargo test -p teamproxy-gui --bin teamproxy-gui` → `203 passed; 0 failed`
  - `cargo clippy -p teamproxy-gui --all-targets -- -D warnings` → 통과
- 하드 제약: 스크립트 파일 0개(`git ls-files …` → 0). 새 OS 분기·의존성은 없다. 시험에 네트워크와 고정 sleep도 없다.
- 라이브 재현 시도가 실제 설정을 건드렸는지(원 지시문 「실제 `~/.gemini`·`~/.config/teamproxy`를 바꾸지 않는다」, mini-m4): 수정 시각으로 확인했다.
  - `~/.gemini/config/mcp_config.json`: 12-07
  - `~/.config/teamproxy/`: 12-12
  - `teamproxy-byok.json`: 12-09
  - `team*.json`: 12-12
  - LaunchAgents의 team* plist: 12-03 이전
  - 04시대에 바뀐 것은 돌고 있는 서버가 쓰는 `*.quota.json`뿐이다.
  - 실제 설정에 손대지 않았다. 격리 GUI 프로세스도 남아 있지 않다(`pgrep -fl teamproxy-gui` 없음).
- 자체 점검 대조: 호출자 목록이 사실이다. `dashboard::view`를 부르는 곳은 `views/mod.rs` 한 곳뿐이다. `cli_install_controls`는 `dashboard.rs`·`modals.rs`에서, `log_viewer`·`failure_actions`는 `install.rs` 안에서 부른다. 반환 타입은 추론으로 맞춰지고, 빌드와 clippy 통과로 확인했다.

## 운영 장면
- ① 쌓인 상태: 새 판은 프로세스를 새로 띄우므로 옛 위젯 상태를 이어받지 않는다. 해당 없음을 확인했다.
- ② 두 번째: 배너의 두 번째 전환(`DeferUpdate`)과 토스트 등장·만료를 시험이 덮는다. 확인했다.
- ③ 순서 반대: 토스트가 먼저 뜨고 모달이 열리는 순서를 이번 차수에 시험으로 더했다. 확인했다.
- ④ 외부 동작 가정: iced 0.14가 순서(인덱스)로 diff하는 동작은 1차에서 레지스트리 원문으로 확인했다. 「실측 튐 = 배너 토글」은 정황(03:39 서버 재기동 = v2.0.35 배포 시각)만 있고 라이브 확인은 없다. 아래 낮음으로, 지휘에 넘겨졌다.
- 프로세스 정리: 이 감사가 띄운 것은 `cargo test`·`cargo clippy`뿐이고 모두 끝났다. 남은 pid는 없다. 레인 작업 트리 아래에는 CodeGraph MCP 감시 프로세스(pid 61327, codegraph.db 감시)만 보인다. 감사나 레인이 띄운 것이 아니어서 건드리지 않았다.

## 지적

### 낮음 — `crates/teamproxy-gui/src/views/mod.rs:80` — 실측 장면(배너 없이 스캔 중 튐)은 라이브로 재현·확정되지 않음
- 무엇이 남았나: 코드상 본문이 맨 위로 튀는 길은 배너 등장·소멸뿐이다. 그 길은 고쳤고 시험이 덮는다. 다만 03:40 pro-m5max 장면이 정말 그 길이었는지는 라이브로 확인하지 못했다. 화면 잠금 때문이다.
- 근거: 레인 자체 점검과 보고 줄. mini-m4 서버 `startedAt` 03:39(v2.0.35 배포 시각) 정황.
- 고치는 방향: 착지에는 걸리지 않는다. 지휘가 pro-m5max에서 03:40 무렵 GUI에 「새 버전이 준비되었습니다」 배너가 나타나거나 사라졌는지 확인한다. 자동 업데이트 기록이나 사용자 기억으로 확인하면 된다. 새 판을 깐 뒤 배너 없이도 튀는 일이 다시 보이면, 그때 실측을 바탕으로 새 원인을 찾는다.

```hc-findings
낮음	crates/teamproxy-gui/src/views/mod.rs:80	실측 장면(배너 없이 스캔 중 튐)은 라이브 미재현 — 배너 토글이 원인이라는 정황만 있음, 지휘 확인으로 넘김
```
