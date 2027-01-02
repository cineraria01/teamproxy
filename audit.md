# 감사 tp-version-2-0-50 (1차) · 5550ea74bc351b659597c70680a16a00353f3181

감사 모델: Opus 5.6(`claude-opus-5-6`)
결론: 지적 없음. 높음 0 · 중간 0 · 낮음 0.

## 확인한 것
- **범위**: `origin/main...5550ea7`은 커밋 1개, `Cargo.toml` 1줄과 `Cargo.lock` 7줄(+8 −8)뿐이다. 지시문이 정한 두 파일 말고 바뀐 것이 없다.
- **기준**: 원격 `main`은 `6b5f46a`이고, `ad4ff76` 뒤로 `6b5f46a` 하나만 있다(`git ls-remote`, `git log`). 이 커밋의 부모가 `6b5f46a`라 사용자가 정한 범위와 같다.
- **모양**: 판 번호를 지우고 견주면 `ad4ff76`의 바뀐 줄과 똑같다. 외부 크레이트 변화는 0이다.
- **잠금 파일**: `cargo metadata --locked --offline --no-deps`에서 워크스페이스 크레이트 7개가 모두 2.0.50이다. `cargo tree --locked --offline --workspace`는 Linux·Windows 대상에서 종료 0이다. Linux 의존성에 openssl·native-tls·aws-lc·ring은 없다.
- **빠뜨린 곳**: 저장소에 `2.0.49`는 0건이다. 크레이트 7개는 모두 `version.workspace = true`를 쓴다.
- **커밋 글**: 제목과 `Co-Authored-By` 끝줄이 지시문과 같다.
- **자체 점검 대조**: 레인의 검증 로그를 읽었다. 통과 1824 · 실패 0 · 무시 0, `[herdr-verify] ok`, `exit=0`. 자체 점검에 적힌 시험 5개가 모두 로그에 `ok`로 있다. 레인이 빌드한 `teamproxy --version`은 `teamproxy 2.0.50`이다.

## 깔리는 순간의 운영 상태
- ① 이미 쌓인 상태: 확인함. 2.0.49에서 2.0.50은 새 판으로 판정된다. `is_newer_version`이 숫자로 견주고(`updater.rs:447`), 자릿수가 다른 `2.0.9 → 2.0.10`도 시험에 있다(`updater.rs:1923`). 옛 태그 `v2.0.5`는 더 낮은 판이라 겹치지 않는다.
- ② 두 번째 돌 때: 확인함. 같은 판은 새 판으로 보지 않는다(`updater.rs:1920`).
- ③ 순서가 반대일 때: 해당 없음. 이 커밋은 새 동작을 더하지 않는다.
- ④ 외부 서비스: 확인함. 원격에 `v2.0.50` 태그가 없고, 공개 목록의 최신은 v2.0.49다(`git ls-remote`, `gh release list`).

## 못 봄
- 전체 검증과 시험은 다시 돌리지 않았다(감사 규칙). 시험 결과는 레인의 로그로 확인했다.
- macOS 대상의 잠금 해석은 따로 돌리지 않았다. 전체 대상 `cargo metadata --locked --offline`은 Android용 `android-activity`가 이 기계에 내려받아져 있지 않아 끝나지 못했다(잠금 불일치 오류는 아니다).
- 공개된 2.0.49에서 2.0.50으로 실제 업데이트하는 것은 서명·공개 뒤에만 볼 수 있다(배포 워커 몫).
- 새 시험이 없어 옛 코드에서의 실패 확인은 해당 없다.

```hc-findings
```
