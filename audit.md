# 감사 atqgx39-vpx4gs — tp-version-2-0-45 @ 04996d1aef231c5f6581157c6b7db7121c3c8d15 (1차)

감사 모델: claude-opus-5-6. 판정: **높음 0 · 중간 0 · 낮음 0**. 지적 없음.
범위: `origin/main(cdfe71f)...04996d1` — 커밋 1개, Cargo.toml 1줄 · Cargo.lock 7줄.

## 지시문 완료 조건과 대조
- 확인함 · 변경 모양: numstat `Cargo.lock 7/7`, `Cargo.toml 1/1` = +8/−8. 지난 판 커밋 b170ccb의 stat과 같다. 다른 파일 변경 없음.
- 확인함 · 외부 크레이트: Cargo.lock에서 바뀐 줄은 `-version = "2.0.44"` 7개와 `+version = "2.0.45"` 7개뿐. 이름은 teamproxy-cli·core·gui·platform·server·testkit·xtask.
- 확인함 · 잠금 정합: `cargo metadata --locked --offline` 종료 0, 워크스페이스 7개 모두 2.0.45. 크레이트 7개 모두 `version.workspace = true`라 따로 남은 판이 없다.
- 확인함 · 커밋 제목과 `Co-Authored-By` 끝줄이 지시문과 같다.
- 확인함 · 선행 두 레인: `refs/hc-landed/tp-account-pick-5h-1223`(b6504d3), `refs/hc-landed/tp-token-purge-update-build-1223`(cdfe71f)이 모두 이 커밋의 조상. 원격 main은 감사 때도 cdfe71f(레인의 기준과 같음).
- 확인함 · 태그·릴리스 안 함: 원격에 v2.0.45 태그가 없다(v2.0.43·v2.0.44만 있음).

## 자체 점검 파일 대조
- 판을 읽는 코드는 모두 `env!("CARGO_PKG_VERSION")`(또는 그것을 담은 CURRENT_VERSION)이다. 적힌 목록이 `git grep`과 맞다.
- 남은 `2.0.44` 글자(commands.rs 6399·6466·6475·7933·7940, app_json.rs:53, CLAUDE.md 28·42)는 「2.0.44까지의 옛 판」 설명이라 그대로 두는 것이 맞다. 수정 10개가 v2.0.44 태그 뒤에 들어가 2.0.45가 첫 판이므로 문구가 사실과 맞는다.
- 레인이 빌드한 바이너리 `--version` → `teamproxy 2.0.45`.
- 「전체 검증 종료 0, 1594 통과」는 레인의 기록이고, 감사 규칙대로 전체 검증을 다시 돌리지는 않았다.

## 직접 돌린 시험 (모두 통과, 실패 0)
- teamproxy-core lib `updater relay auto_update app_json`: 81
- teamproxy-server lib `auto_update upgrade_watcher`: 37
- teamproxy-cli lib `self_update auto_update gemini_mcp`: 12
- cli_integration `self_update version`: 2
- 안 돌린 것: gui·xtask 시험, clippy, windows·linux 교차 check(레인의 전체 검증 기록에만 있음).
- 새 시험이 없는 레인이라 「고치기 전 코드에서 실패」 확인은 해당 없음.

## 깔리는 순간의 운영 상태
- ① 쌓인 상태에 처음: 확인함(코드·시험) — 2.0.44 설치본은 `is_newer_version`(SemVer 비교)으로 2.0.45를 새 판으로 본다. 설치된 Gemini 중계 플러그인은 manifest 판이 달라 `staged_plugin_needs_refresh`가 새로고침을 안내한다(판을 올릴 때마다 있는 기존 동작).
- ② 두 번째: 확인함 — 같은 판이면 `is_newer_version`이 거짓이라 다시 받지 않는다(updater 시험).
- ③ 순서 반대: 확인함 — 착지만 되고 공개 전이면 태그·릴리스가 없어 기존 설치본은 2.0.44에 머문다. 공개는 배포 워커 몫.
- ④ 바깥 가정: 이 diff가 새로 더한 외부 서비스 가정 없음.

## 정리
감사가 띄운 시험 프로세스는 모두 끝났다. 작업 트리·브랜치 변경 없음(빌드 산출물은 `$TMPDIR` 안).

```hc-findings
```
