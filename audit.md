# 감사 atp8oo9-t5047x — tp-fix-test-cleanup @ 83521010029076efca2c1615eedb8cedcdda36f9 (chw-wsl, 읽기 전용, 2차)

모델·effort: claude-opus-5-5 · high. 범위: `git diff origin/main...8352101` (13파일, +32 −3746). 2차 diff `fcdb7fc..8352101` = `statusline/teamclaude-fable-routing.mjs`·`statusline/test_fable_routing.mjs` 두 파일.

판정: **높음 0 · 중간 0 · 낮음 1**

## 앞 차수 지적 처리

### [중간 → 고쳐짐] fable routing 모듈이 `getActiveAccount`·`_tryAcquire`의 `model`·`preferredAccountUuid`를 버림
- `statusline/teamclaude-fable-routing.mjs:25-35`: `getActiveAccount = function (...args) { …; return getActiveAccount.apply(this, args) }`, `_tryAcquire = function (exclude = null, _affinityKey = null, ...rest) { return _tryAcquire.call(this, exclude, null, ...rest) }`. 소켓 친화 키만 버리는 원래 뜻은 그대로이고, 이 포크의 시그니처 `getActiveAccount(exclude, model)`(`src/account-manager.js:271`), `_tryAcquire(exclude, affinityKey, model, preferredAccountUuid)`(`:448`)와 맞는다.
- 시험 `statusline/test_fable_routing.mjs:72-82`: 계정 표시(`markModelUnsupported`) 뒤 `getActiveAccount(null, model)`과 `acquireAccount(…, model)`이 표시 안 된 계정을 고르는지, `preferredAccountUuid` 고정이 지켜지는지를 본다.
- 근거(작업 트리 무변경, `mktemp -d` 사본):
  - 새 코드: `node statusline/test_fable_routing.mjs src/teamclaude.js` → rc=0
  - 새 시험 + 앞 차수(fcdb7fc) 모듈 → rc=1, 77줄(모델 표시 단언)에서 실패
  - 같은 조합에서 모델 단언 두 줄을 주석 처리 → rc=1, 81줄(복구 고정 단언)에서 실패. 두 단언 모두 옛 모듈을 잡는다.
  - 최신 origin/main(7738e8a, account-manager 130줄 변경 포함) 소스 위에 새 모듈·시험을 얹어 돌림 → rc=0
- `_weeklyResetTime` 덮어쓰기는 `model`을 받지 않지만 감싸기가 아니라 통째로 바꾸는 것이고, 원본에서 `model`은 `_orderQuota`의 agy 3p 그룹에만 쓰인다(`src/account-manager.js:832-841`). 이 모듈은 Claude 풀 전용이라 결함이 아니다.

### [낮음 → 그대로, 코드 밖] 고친 fable 모듈이 이미 깔린 사본에는 닿지 않는다
- `statusline/install-fable-routing.py`가 만든 `~/.claude/teamclaude-fable-routing.mjs` 사본은 `update`·`statusline/install.sh`가 맞추지 않는다. 이번 차수로 고친 것이 둘(`getStatus`, 인자 전달)이 되었다. chw-wsl에는 사본이 없다(`ls` → 없음). 맥 쪽은 이 감사에서 볼 수 없다.
- 고치는 방향: 코드는 그대로 둔다. 완료 보고에 「모듈을 쓰는 기계는 `install-fable-routing.py`를 다시 돌린다」를 적어 지휘가 판단하게 한다.

## 다시 확인한 것
- `npm run lint` rc=0
- `npm run test:hud`(sudo 그룹 사용자 환경) rc=0, 21초. 마지막 줄 「Fable routing: … HTTP failover passed」
- `node --test test/server-codex-auto-detect.test.js` → tests 21 · pass 21 · fail 0 · skipped 0
- 게이트·감시기 삭제와 남은 참조: 1차 확인 그대로. 최신 origin/main에서도 `docs/` 밖 참조는 지울 파일 자신뿐이다(`git grep … origin/main -- ':!docs'`).
- 범위: 2차 diff는 `statusline/` 두 파일. 1차와 같이 「작업 중 발견해 함께 고침」이고 실패 시험이 있다. 이 파일을 고치는 다른 가지는 없다.

## 깔리는 순간의 운영 상태
- ① 쌓인 상태: 깔린 fable 모듈 사본은 위 [낮음]. 감시기·배포 스크립트 설치본은 chw-wsl에 없다(1차에서 확인).
- ② 두 번째 실행: `applyFableRouting` 두 번 적용은 시험이 덮는다(30-31줄). 시험 뒤 남은 프로세스는 0건이다(`pgrep -fl <작업 트리>/` → 자기 zsh만).
- ③ 순서 반대: origin/main이 그새 13커밋 나아갔다(tp-fix-cross-leftovers·tp-fix-auth401-evidence 착지). `git merge-tree origin/main 8352101` → **충돌 1건**: `test/test_model_recovery_gate.py` modify/delete(main이 해시 두 줄을 바꿈). 지휘 결정대로 지운 쪽으로 풀면 된다. 그 밖에 충돌은 없다. 이 가지 위에서 시험한 fable 시험은 최신 main 소스에서도 rc=0이다.
- ④ 외부 서비스: 해당 없음.

임시 파일은 `/home/ciner/.hctmp.noindex/g41suI/tmp.eivWD5zRVD`, `/tmp/audit-oo9-*.txt`. 작업 트리는 바꾸지 않았다(`git status --short` 빈 줄).
