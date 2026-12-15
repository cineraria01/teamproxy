# 감사 audit-atq3mv0-qf2tna — tp-version-2-0-35 @ 7370094eb33f721e36823180967fb91d4c235777 (1차, 읽기 전용)

## 결론
높음 0 · 중간 0 · 낮음 1. 판 번호만 올린 커밋으로 지시문 범위·모양을 그대로 지켰다. 착지해도 된다.

## 확인한 것
- **범위**: `git diff origin/main...7370094` = `Cargo.toml` 1줄 + `Cargo.lock` 7줄(+8/−8). 지난 판 커밋 `231bce4`의 `--stat`과 같다(Cargo.lock 14, Cargo.toml 2, +8/−8). 다른 파일 변경 없음.
- **Cargo.lock**: 바뀐 7개는 teamproxy-cli·core·gui·platform·server·testkit·xtask의 `version = "2.0.34" → "2.0.35"`뿐이다. 외부 크레이트 판·checksum 변화 0. 읽기 사본(같은 커밋)에서 `cargo metadata --locked --offline` → 「lock 일관 OK」(lock과 Cargo.toml이 맞음).
- **커밋 메시지**: 제목 `chore(release): bump teamproxy version to v2.0.35`, 끝줄 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>` — 지시문과 같다.
- **자체 점검 파일**: 있고 내용이 사실과 맞다. `CARGO_PKG_VERSION`을 읽는 자리(updater·proxy·gui backend·xtask package·gemini_mcp rpc/relay)는 모두 워크스페이스 판을 물려받는다. 그 밖의 `2.0.34` 글자는 `commands.rs:6024`·`cli_integration.rs:2302`의 회귀 이력 주석뿐(`git grep '2\.0\.3[45]'`로 다시 확인) — 고칠 필요 없음.
- **새 시험**: 없음(판 올림만이라 해당 없음). 검증 `.claude/herdr-verify.sh` exit 0은 레인 보고를 따름 — 감사는 이 환경 규칙대로 전체 검증을 다시 돌리지 않았다.
- **금지 사항**: 태그·릴리스·배포·설치·버전 문서 수정 없음.

## 운영 상태 넷
- ① 깔리는 순간 쌓인 상태: 확인함 — 이미 깔린 2.0.34는 자가 갱신이 `CURRENT_VERSION`(=CARGO_PKG_VERSION)과 공개 판을 비교하므로 2.0.35 공개 뒤 정상 갱신 경로를 탄다. 이 커밋은 공개를 하지 않으므로 착지만으로 운영에 바뀌는 것은 없다.
- ② 두 번째 실행: 해당 없음(상태를 남기는 새 동작 없음).
- ③ 순서 반대: 지적(낮음, 아래 1) — 레인 기준 `6add748` 뒤 `origin/main`에 `2a369c0`이 먼저 들어왔다. `git merge-tree --write-tree origin/main 7370094` 충돌 없음, 결과 트리의 `Cargo.toml` 판은 `2.0.35`. 착지 때 rebase·검증을 다시 하므로 코드 결함은 아니다.
- ④ 외부 서비스 가정: 해당 없음.

## 지적
### 1. 낮음 — 2.0.35 공개 내용에 핫픽스 밖 GUI 기능이 함께 실린다
- 파일: `-` (main 순서 문제)
- 무엇: 지시문은 「2.0.34 회귀(`server --headless` 거절) 고침을 바로 배포」인데, 레인 기준 뒤에 `2a369c0 feat(gui): auto-ensure Gemini MCP registration and relay install on EGO account scan`(5파일 +1447/−143, gui backend·state·views)이 main에 들어왔다. 착지(rebase) 후 2.0.35 태그는 이 GUI 기능까지 포함한다.
- 근거: `git log 6add748..origin/main` → `2a369c0` 1건, origin/main `Cargo.toml` 판은 아직 2.0.34.
- 고치는 방향: 코드 수정은 필요 없다. 지휘·배포 워커가 2.0.35에 `2a369c0`이 같이 실리는 것을 알고 가면 되고(릴리스 노트에 함께 적기), 핫픽스만 따로 내야 한다면 지휘가 판단한다. 착지 때 rebase 후 `.claude/herdr-verify.sh`가 이 기능을 포함한 트리로 다시 돈다.

```hc-findings
낮음	-	2.0.35 공개에 레인 기준 뒤 착지한 GUI 기능(2a369c0)이 함께 실림
```
