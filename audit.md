# 감사 atpwf61-hnn71o — teamproxy-release-2-0-25 @ 30045aeddd51597a0c001cc244469aa7f9c221d4

- 감사자: claude-opus-5-5 (읽기 전용, 1차)
- 범위: `git diff origin/main...30045ae` = 커밋 1개 `chore(release): bump teamproxy version to v2.0.25`, `Cargo.toml` 2줄·`Cargo.lock` 14줄(+8/−8)
- 판정: **지적 없음** (높음 0·중간 0·낮음 0)

## 확인한 것
1. **자체 점검 사실 확인**: precheck 파일 있음. 적힌 내용과 실제가 같다.
   - `Cargo.toml` `[workspace.package] version` 2.0.24 → 2.0.25 한 줄만 바뀜.
   - 크레이트 7개(cli·core·gui·platform·server·testkit·xtask) 모두 `version.workspace = true`라서 따로 고칠 것이 없다(`git grep` 확인).
   - `Cargo.lock` 변화는 위 7개 내부 크레이트의 `version` 줄뿐이고, 외부 크레이트·checksum·의존성 줄 변화는 0이다(diff 전체를 읽음). 줄 수가 v2.0.24(12줄)보다 2줄 많은 까닭은 `f5253b1`에서 `teamproxy-testkit`이 워크스페이스 판을 물려받게 되어 7번째 항목이 생겼기 때문이다. 정상이다.
2. **원 지시문 대조**: 범위 파일은 `Cargo.toml`·`Cargo.lock` 두 개뿐 — 지켜짐. 태그·릴리스·패키징 없음. 커밋 메시지가 지시문과 정확히 같다. 지난 버전 올리기 커밋(27b6123·7d83dd2)과 같은 두 파일만 바뀌었다.
3. **옛 판 표기**: `git grep -n '2\.0\.24' 30045ae` → 0건. `2.0.2x` 표기가 남은 곳은 `crates/teamproxy-cli/src/commands.rs`의 self-update 시험 자료(2.0.20/2.0.21)뿐이다. 실제 판과 무관한 시험 값이라 그대로 두는 것이 맞다.
4. **잠금 일치**: 읽기 사본(HEAD=30045ae)에서 `cargo metadata --locked` 통과, `cargo tree --locked --workspace` 통과. 둘 다 lock을 새로 쓰지 않았고, 사본 `git status`도 깨끗하다. 금지 의존성(openssl·native-tls·aws-lc·ring)은 0건이다.
5. **순수 Rust 제약**: `git ls-files '*.js' … ':!.claude/herdr-verify.sh'` → 0.
6. **기준**: 커밋의 부모 `ee41bac`가 지금 `origin/main` 머리와 같다(fetch 뒤 `30045ae..origin/main` 0건). rebase가 필요 없다.
7. 전체 검증은 감사 규칙대로 다시 돌리지 않았다. 레인 보고(897 통과·0 실패, clippy·3-OS check·build 통과, `teamproxy --version` → `2.0.25`)는 lock 일치 확인과 어긋나지 않는다.

## 운영 상태 (①~④)
- ① 깔리는 순간 쌓여 있는 상태: 새 동작이 없다. 판 숫자만 바뀌었고, 판 비교(self-update·`BinaryUpgradeWatcher`)는 `CARGO_PKG_VERSION`을 빌드 때 읽는다. 확인함(근거: 판을 손으로 적은 곳 0건).
- ② 두 번째 실행: 해당 없음(새 동작 없음).
- ③ 순서 반대: 선행 레인(`token-chain-followup`·`v2.0.24`)이 이미 `origin/main`에 있고, 이 커밋은 그 위에 있다. 확인함(merge-base = origin/main 머리).
- ④ 외부 서비스 가정: 이 레인에는 없다. 태그·GitHub Release는 지휘가 맥에서 한다.

남긴 프로세스: 없음. cargo 명령은 모두 앞에서 끝났다.

```hc-findings
```
