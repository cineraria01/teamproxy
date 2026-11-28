# 감사 atp8frt-cw5hm8 — tp-verify-skip-verified @ b3cd08f569933d78031191ff783f97646eb2ca03 (mini-m6-1, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 2** — 착지해도 된다.

범위: `.claude/herdr-verify.sh` 한 파일(+17 −1). 원 지시문의 조각이 글자 그대로 들어갔고, `clean=(env -u …)`에 네 변수가 더해졌으며, 다른 부분은 손대지 않았다(diff로 확인).

## 실측 (임시 클론 `/var/folders/z_/cz9948ss3sbdv5blx9p24nlw0000gn/T/tmp.T5H4l4QwCm/r`, 작업 트리 무변경)
| # | 조건 | 결과 |
|---|---|---|
| 0 | `bash -n .claude/herdr-verify.sh` | 통과 |
| 1 | VERIFIED_TREE = 지금 트리, 원격 기록 없음 | 「…— verifying」 → eslint → `ok` |
| 2 | VERIFIED_TREE = 다른 값 | 「…— verifying」 → `ok` |
| 3 | 변수 없음 | 고치기 전과 같은 출력(eslint → no changed node tests → ok) |
| 4 | 기록 있음(가짜 bare origin에 `refs/herdr/verified/<트리>` push)·추적 깨끗·untracked 파일 하나 | `[herdr-verify] skipped — tree 8af0026c… already passed`, 종료 0 |
| 5 | 기록 있음·추적 파일(src/sse.js) 더러움 | 「verifying」 → 검증 |
| 6 | origin이 없는 경로(ls-remote 실패) | `set -euo pipefail`에 죽지 않고 「verifying」 → 검증 |
| 8 | 기록 있음·변수 없음 | 평소 검증 |

조건식은 herdr-tools origin/main `.claude/herdr-verify.sh` 22~30줄과 글자 그대로 같다(그쪽만 있는 `[ "${1-}" != --cheap-only ]`는 이 저장소에 사전 검사 인자가 없어 해당 없음).

## 지적

### 낮음 1 — 건너뜀 줄 머리가 병합기 계약 꼴이 아니라 일지가 「직접 검증(모름)」으로 적힌다
- 파일: `.claude/herdr-verify.sh:20`
- 무엇: 계약(herdr-tools `docs/hc-lane/merger-spec-verify.md` 「검증 기록 프로토콜」)은 건너뛸 때 한 줄을 「건너뜀 검증」 또는 「▸ 건너뜀 — 검증 기록」으로 **시작**하라고 한다. 병합기 `cmd/hc-merger/why.go:87`이 `strings.HasPrefix(l, "건너뜀 검증")`로만 「검증 건너뜀」을 적고, 아니면 `:100` 「직접 검증(모름)」. 이 스크립트는 `[herdr-verify] skipped — …`를 찍어, 실제로 건너뛰어도 병합기 일지·`hc-lane merger --why`에는 「직접 검증(모름)」으로 남는다(착지 동작은 그대로 — 판정 문구만 틀림, `judge.go:80,129`).
- 근거: 위 실측 4의 출력 줄과 why.go 87줄 비교.
- 원 지시문이 이 영어 줄을 그대로 주었으니 레인 위반은 아니다.
- 고치는 방향: 그 줄을 `echo "건너뜀 검증 — 이 트리($vt_)는 이미 통과(refs/herdr/verified)"`로(줄 머리 그대로). 같은 파일을 고치는 tp-fix-test-infra rebase 때 함께 해도 된다.

### 낮음 2 — 자식 환경에서 빼는 조종 변수가 문서 범위(`HERDR_VERIFY_*`·`HERDR_SPEC_*`)보다 좁다
- 파일: `.claude/herdr-verify.sh:28-29`
- 무엇: 지시문대로 네 개만 뺐다. `HERDR_VERIFY_SHARD`·`HERDR_VERIFY_PARTS_FROM`·`HERDR_SPEC_TREE` 등은 남는다.
- 근거: `git grep HERDR_ -- test src statusline scripts` 0건 — 지금 시험은 어느 것도 읽지 않아 실제 영향 없음.
- 고치는 방향: 나중에 접두로 거르기(`env | sed -n 's/^\(HERDR_VERIFY_[^=]*\|HERDR_SPEC_[^=]*\)=.*/-u \1/p'`)나 목록 보강. 급하지 않다.

## 운영 상태 넷
- ① 깔리는 순간 쌓인 상태: 확인함 — 원격 `refs/herdr/verified/*` 2개가 있지만 그 기록의 `script=`는 옛 스크립트 blob이다. hc-lane(`cmd/hc-lane/landverified.go`·`internal/verified`)은 기록의 script blob이 그 트리의 스크립트 blob과 같을 때만 변수를 넘기고, 이 변경이 들어간 뒤의 트리는 새 blob이라 옛 기록으로 건너뛰는 일이 없다.
- ② 두 번째 실행: 확인함 — 조각은 파일·참조를 남기지 않는다(읽기만). 실측 4를 되풀이해도 같은 결과.
- ③ 순서 반대: 확인함 — 레인 직접 착지는 hc-lane이 물려받은 `HERDR_VERIFIED_TREE`를 늘 지우고(`landverified.go:24`) 병합기일 때만 둔다. 변수 없으면 실측 3처럼 평소대로.
- ④ 외부(GitHub) 가정: `git ls-remote origin refs/herdr/verified/<트리>`가 사용자 정의 ref를 보인다는 가정 — herdr-tools 검증 스크립트·병합기가 같은 GitHub 원격(`cineraria01/*`)에서 이미 이 길로 건너뛰고 있다(문서·why.go 판정). 조회 실패는 실측 6처럼 검증으로 간다(안전한 쪽). ls-remote에 시간 상한은 없다(herdr-tools와 같음 — 지적 아님).

## 그 밖
- 기준(merge-base) 의존: 이 스크립트의 시험 목록은 `git merge-base HEAD origin/main`에 따라 달라지지만, 기록은 트리가 같아야만 쓰이고 추측 일꾼의 기준이 병합기보다 앞설 수는 없어 건너뛴 시험이 더 좁아지는 길은 보이지 않았다.
- 범위 밖 수정 없음. 띄운 배경 프로세스 없음(모든 실행은 `timeout 300` 전경).
