# 감사 atq3jue-3ud4bu — tp-version-2-0-34 @ 231bce4aa1ad0f6f84a32312a0c3f3710702fd50 (1차, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 0** — 착지해도 된다.

## 범위
`git diff origin/main...231bce4` = 커밋 1개(`231bce4 chore(release): bump teamproxy version to v2.0.34`), 기준 `55ec40c`(= 현재 origin/main, merge-base 같음).
Cargo.lock 14줄(+7/−7), Cargo.toml 2줄(+1/−1) → +8/−8. 지난 판 커밋 `1abd0dd`의 `--stat`과 정확히 같은 모양.

## 확인한 것
- **원 지시문 대조**
  - 루트 `Cargo.toml:14` `[workspace.package] version` `"2.0.33"` → `"2.0.34"` 한 줄만 바뀜. ✔
  - `Cargo.lock`에서 판이 바뀐 패키지는 `teamproxy-cli`·`teamproxy-core`·`teamproxy-gui`·`teamproxy-platform`·`teamproxy-server`·`teamproxy-testkit`·`xtask` 7개뿐(diff의 `version` 줄 앞 `name` 줄을 뽑아 확인). 외부 크레이트 판·checksum 변경 0. ✔
  - 다른 파일 변경 없음, 태그·릴리스·버전 문서 수정 없음. ✔
  - 커밋 제목 `chore(release): bump teamproxy version to v2.0.34`, 끝줄 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>` 일치. ✔
- **옛 판 번호 잔존**: `git grep -n '2\.0\.33' 231bce4` → 0건. `git grep '2\.0\.3[34]' -- ':!Cargo.lock'` → `Cargo.toml:14` 한 곳뿐(각 크레이트는 `version.workspace = true`로 물려받음). ✔
- **lock 일관성**: 감사 사본(같은 커밋)에서 `cargo metadata --locked --offline` 통과 — Cargo.toml과 Cargo.lock이 어긋나지 않음. ✔
- **자체 점검 사실 확인**: precheck 파일이 있고 HEAD가 감사 대상과 같다. 적힌 +8/−8, 외부 판 변경 0, 이웃 자리 1곳은 위 확인과 일치. 레인 작업 트리의 빌드 산출물 `target/debug/teamproxy --version` → `teamproxy 2.0.34`(산출 시각 12-16 02:12)로 「검증 1회 통과·빌드됨」 주장과 맞는다. 전체 검증은 환경 규칙대로 다시 돌리지 않았다.
- 레인 작업 트리 상태: HEAD `231bce4`, 커밋 안 된 변경 없음.

## 운영 장면
- ① 쌓인 상태에 처음 돌 때: 판 번호 값만 바뀌는 커밋이라 새 동작 없음. 깔린 뒤 자동 업데이트·업그레이드 감시는 기존처럼 판 비교만 한다 — 해당 없음(확인함: diff가 코드 0줄).
- ② 두 번째 돌 때: 해당 없음(새 실행 경로 없음).
- ③ 순서 반대: 기준 `55ec40c`가 현재 origin/main과 같아 rebase 없이 앞으로 감기 가능. 배포(태그·공개)는 지휘가 따로 맡긴 배포 워커 몫이라 이 커밋 착지 전에 배포가 먼저 나가면 2.0.34 바이너리가 main에 없는 판으로 빌드될 수 있으나, 이 레인 범위 밖이고 지시문이 순서를 정해 두었다 — 지적 아님.
- ④ 외부 서비스 가정: 없음.

## 범위 밖 수정
없음.

```hc-findings
```
