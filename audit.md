# 감사 tp-version-2-0-46 (1차) — 6f009ebd349d4bbba163f7565863ea17a6ac9ca1

판정: 높음 0 · 중간 0 · 낮음 0. 지적 없음. (감사 모델 Opus 5.6)

## 지시문 대조
- 범위: `git diff --stat origin/main...6f009eb` = `Cargo.toml` 1줄, `Cargo.lock` 7줄(+8/−8). 다른 파일 변경 없음. 지난 판 커밋 `04996d1`의 stat과 같다.
- 외부 크레이트: 두 `Cargo.lock`의 이름·판 목록을 뽑아 비교하니 다른 것은 워크스페이스 크레이트 7개(cli·core·gui·platform·server·testkit·xtask)의 2.0.45 → 2.0.46뿐이다.
- 기준: `git fetch` 뒤에도 `origin/main`은 `e14f9e7`이고 커밋은 그 바로 위 1개다. `e14f9e7`은 선행 레인 `tp-defects-midlow-1223`의 자체 점검이 적은 마지막 HEAD와 같다.
- 커밋 제목과 끝줄(`Co-Authored-By: Claude Opus 5.6 …`)이 지시문과 같다.

## 자체 점검(precheck) 대조
- `CARGO_PKG_VERSION`을 읽는 자리(updater·GUI·서버·xtask·gemini-mcp·relay·dot)는 모두 `env!`라 따라온다: 사실.
- `2.0.44`·`2.0.45` 글자는 옛 판 설명 주석·안내 문구·시험 입력뿐이다: 사실. 「2.0.45까지」라는 설명은 이 판이 2.0.46이 되면서 맞는 말이 된다.
- `target/debug/teamproxy --version` → `teamproxy 2.0.46`: 직접 돌려 확인.
- 원격 태그: `v2.0.45` → `04996d1`, `v2.0.46` 없음: 직접 확인.
- 전체 검증 `herdr-verify.sh` 통과는 레인의 기록이다. 감사 규칙대로 다시 돌리지 않았고 기록을 따로 확인하지도 않았다.

## 돌린 시험 (이 커밋 사본, 별도 target)
- `cargo metadata --locked --offline` 종료 0 (`Cargo.toml`과 `Cargo.lock` 일치).
- core `updater`·`version`·`relay` 거름: 76 통과, 실패 0.
- server `auto_update`·`upgrade_watcher` 거름: 45 통과, 실패 0.
- cli `self_update`·`version`·`gemini_mcp` 거름: 단위 13 통과, `cli_integration`(`self_update`·`version`) 2 통과, 실패 0.
- 새 시험이 없어 「고치기 전 코드에서 실패」 확인은 해당 없음.

## 깔리는 순간의 운영 상태
- ① 쌓인 상태: 확인함. 판이 다른 중계 플러그인은 `relay.rs`가 `plugin.json`의 판을 `CARGO_PKG_VERSION`과 견줘 낡음으로 본다. 판을 올릴 때마다 도는 기존 길이고 relay 시험이 통과했다.
- ② 두 번째 실행: 확인함. 같은 판이면 새 판으로 보지 않는다(`is_newer_version` 시험, `auto_update`의 `v{CURRENT_VERSION}` 시험).
- ③ 순서 반대: 해당 없음. 태그·공개는 배포 워커 몫이고 이 커밋은 판 번호만 바꾼다.
- ④ 외부 서비스 가정: 새로 생긴 가정 없음.
- 확인하지 않은 것: 2.0.45 서버가 실제 2.0.46 릴리스로 넘어가는 업데이트(릴리스가 아직 없다. 배포 뒤 확인할 일).

```hc-findings
```
