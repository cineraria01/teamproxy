# 감사 tp-version-2-0-32 — 9493942 (1차, 읽기 전용)

판정: 높음 0 · 중간 0 · 낮음 0 — 착지 가능.

## 확인한 것
- 범위: `git diff origin/main...9493942` = `Cargo.toml` 1줄(`[workspace.package] version` 2.0.31→2.0.32), `Cargo.lock` 워크스페이스 7개 크레이트(cli·core·gui·platform·server·testkit·xtask) 판만 바뀜, +8/−8. 지난 판 커밋 `cf2d5ba`와 같은 모양(2 files, +8/−8). 외부 크레이트 판 변동 0건.
- 기준: 부모 `95dd3d2` = 현재 `origin/main`(선행 `tp-relay-env-off` 포함). `git diff 95dd3d2 9493942`도 같은 2파일뿐.
- 커밋: 제목 `chore(release): bump teamproxy version to v2.0.32`, 끝줄 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>` — 지시문과 일치.
- Lock 정합: 감사 사본(HEAD 9493942)에서 `cargo metadata --locked --format-version 1` 성공 → `Cargo.lock`이 `Cargo.toml`과 맞아 빌드가 lock을 다시 쓰지 않음.
- 남은 옛 판 문자열: `git grep '2\.0\.3[12]'`(Cargo.lock 제외) → `Cargo.toml:14` 하나뿐. 코드의 판 값(`CURRENT_VERSION`·`APP_VERSION`·`TEAMPROXY_VERSION`·xtask `VERSION`)은 모두 `env!("CARGO_PKG_VERSION")` 상속이라 따로 고칠 곳 없음 — 자체 점검 내용과 일치. 시험 픽스처의 `"2.0.30"`은 보류 판 입력값이라 무관.
- 자체 점검 파일 `tp-version-2-0-32.precheck.md` 있음, 적힌 이웃·검증 내용이 위 확인과 맞음.
- 지시문 위반 없음: 다른 파일·태그·릴리스·문서 변경 없음(원격 태그는 `v2.0.31`까지, `v2.0.32` 없음 — 배포는 별도 워커 몫).

## 운영 상태 4가지
- ① 쌓인 상태: 이미 설치된 2.0.31 앱·서버는 이 커밋만으로 바뀌지 않음(태그·공개 전). 확인함(원격 태그 목록).
- ② 두 번째 실행: 해당 없음(판 번호 상수 변경, 상태 파일·터미널을 만들지 않음).
- ③ 순서 반대: 선행 `95dd3d2`가 이미 main에 있고 그 위 단일 커밋이라 순서 문제 없음. 확인함(`origin/main` = 부모).
- ④ 외부 서비스 가정: 없음(판 번호만 바꿈, 자동 업데이트 비교는 기존 코드 그대로).

```hc-findings
```
