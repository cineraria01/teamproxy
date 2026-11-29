# 감사 atp8n8z-xxpwd6 — tp-fix-test-cleanup @ fcdb7fc3e5ac1b6be45721b85b1372625a96d29d (chw-wsl, 읽기 전용)

모델·effort: claude-opus-5-5 · high. 범위: `git diff origin/main...fcdb7fc` (커밋 4개, 13파일, +14 −3742). origin/main(4ac72e5)은 이 가지의 바로 밑이라 rebase 없이 깔린다.

판정: **높음 0 · 중간 1 · 낮음 1**

## 지적

### [중간] fable routing 모듈이 `getStatus`만 고치고, 같은 꼴로 인자를 버리는 `getActiveAccount`·`_tryAcquire` 덮어쓰기는 그대로 — 모듈을 켠 서버에서 모델 격리·복구 고정이 무시된다
- 위치: `statusline/teamclaude-fable-routing.mjs:23-32` (이 diff가 고친 `getStatus` 바로 위 두 함수)
- 무엇이 틀렸나: 이 포크의 시그니처는 `getActiveAccount(exclude, model)`, `_tryAcquire(exclude, affinityKey, model, preferredAccountUuid)`(`src/account-manager.js:271`, `:448`)이다. 모듈은 `getActiveAccount.call(this, exclude)`, `_tryAcquire.call(this, exclude, null)`로 넘겨 `model`과 `preferredAccountUuid`를 버린다. 그래서 모듈을 켜면 (1) `markModelUnsupported`로 표시된 계정(모델 권한 404, `credits_required` 429)이 그 모델 요청에 다시 골라지고, (2) 복구 요청의 계정 고정(`preferredAccountUuid`)이 사라진다. 레인은 같은 종류의 결함(`getStatus`가 `{ includeIdentity }`를 버림)을 「작업 중 발견해 함께 고침」으로 고쳤고, 커밋 제목·시험을 「이 포크에 맞춤」으로 `test:hud`에 묶었다. 그런데 시험이 `model` 인자를 한 번도 넘기지 않아서, 호환성을 검증한다고 보이지만 실제로는 이 결함을 덮는다.
- 근거 (재현, 임시 폴더 스크립트, 작업 트리 무변경):
  ```
  계정 a에 markModelUnsupported(0, 'claude-mythos-5-2', 1h) 뒤 acquireAccount(null,0,null,null,'claude-mythos-5-2')
  fable routing 없이: b
  fable routing 켬: a
  ```
- 고치는 방향: 인자를 그대로 넘긴다. `getActiveAccount = function (exclude = null, ...rest) { …; return getActiveAccount.call(this, exclude, ...rest); }`, `_tryAcquire = function (exclude = null, _affinityKey = null, ...rest) { return _tryAcquire.call(this, exclude, null, ...rest); }`(소켓 친화만 버리는 원래 뜻은 그대로 둔다). 이어서 `statusline/test_fable_routing.mjs`에 실패하는 시험을 먼저 넣는다. 위 재현(표시된 계정을 모델 요청이 건너뜀)과, `preferredAccountUuid`를 준 acquire가 그 계정을 돌려주는지 보는 두 줄이다. 모듈 덮어쓰기 넷(`_weeklyResetTime`·`getActiveAccount`·`_tryAcquire`·`getStatus`)을 한 번에 「받은 인자를 다 넘긴다」로 맞추는 것이라 덧대기가 아니다.

### [낮음] 고친 fable routing 모듈이 이미 깔린 사본에는 닿지 않는다
- 위치: `statusline/install-fable-routing.py:24-27` (사본 `~/.claude/teamclaude-fable-routing.mjs`), `src/update.js` `syncStatusline`의 파일 목록(이 모듈은 없다)
- 무엇: `getStatus` 수정(과 위 중간 지적의 수정)은 `install-fable-routing.py`를 다시 돌려야 LaunchAgent가 `--import`하는 사본에 들어간다. `update`·`statusline/install.sh`는 이 파일을 맞추지 않는다. chw-wsl에는 사본이 없다(`ls ~/.claude/teamclaude-fable-routing.mjs` → 없음). 맥 쪽 기계는 이 감사에서 볼 수 없다.
- 고치는 방향: 코드는 그대로 둔다. 레인 보고에 「모듈을 쓰는 기계는 `install-fable-routing.py`를 다시 돌린다」를 한 줄 적어 지휘가 판단하게 한다.

## 확인함 (지적 없음)
- **게이트 삭제에 고유 검사 손실 없음**: 지운 `test/model-recovery-gate.test.js`·`test/test_model_recovery_gate.py`가 이름으로 돌리던 시험 7개는 모두 그대로 있다. `codex-resume`·`config`·`run-recovery`·`server-429` ×2·`server-supervisor` ×2이고, 각각 `git grep -F`로 해당 파일에서 찾았다. `node --check`는 `npm test`의 import가 대신한다. sha256 핀과 운영본 비교(`~/.local/bin/codex_502_watchdog.py`)는 감시기와 함께 없어지는 것이 맞다. 옛 게이트의 `# skipped 0` 단언 하나는 사라지는데, 그 세 파일에 조건부 skip이 없어 손실이 없다(`git grep skip`에는 시험 이름만 걸린다).
- **남은 참조**: `git grep "codex_502_watchdog\|manual-rollout\|CODEX_WATCHDOG\|test_model_recovery_gate\|model-recovery-gate\|gate_qa_status_cli\|codex-model-recovery-account-manager"` → 코드·시험·`package.json`·`.github`·`.claude`·CLAUDE.md에서 0건이다. 남은 곳은 `docs/`(runbook 2·spec 2·evidence json·계획 문서의 옛 기록)뿐이고, 지시문상 tp-fix-docs 몫이다.
- **fable routing 시험**: 새 코드에서 `node statusline/test_fable_routing.mjs src/teamclaude.js` → rc=0(「… HTTP failover passed」). 옛 시험+새 모듈 조합은 53줄(`_403KeptActiveAt`)에서 rc=1로 원래 지적이 재현된다. 새 시험+옛 모듈(origin/main) 조합은 112줄 `currentAccount`가 `undefined`라 rc=1이다. 「함께 고친」 `getStatus` 수정에 실패하는 시험이 있다.
- **`globalThis.Response` → `Response`**: `node --test test/server-codex-auto-detect.test.js` → tests 21 · pass 21 · fail 0 · skipped 0. `git grep "globalThis\.\(Response\|ReadableStream\)" -- test`에는 `server-401.test.js`만 남는데, 지시문상 tp-fix-auth401-evidence 몫이다.
- **lint**: `npm run lint` rc=0.
- **test:hud** (이 기계, sudo 그룹 사용자 `ciner adm cdrom sudo …`): rc=0, 24초. 새로 묶인 fable 시험도 돈다. `statusline/test_install.sh`의 `.hushlogin` 고침(38줄)은 이미 origin/main에 있어 이 diff에는 없다.
- **범위**: `statusline/teamclaude-fable-routing.mjs`는 「파일:」 밖(statusline/ 레인 구역)이지만 몇 줄이고, 원격·로컬 가지 가운데 이 파일을 고치는 가지는 이 레인뿐이다(`git diff origin/main...<가지>`로 훑음). 「작업 중 발견해 함께 고침」 표시와 실패 시험도 있다.

## 깔리는 순간의 운영 상태
- ① 쌓인 상태: 지운 감시기·배포 스크립트의 설치본은 chw-wsl에 없다(`~/.local/bin/codex_502_watchdog.py` 없음, systemd user 유닛 0건). 다른 10대는 지휘가 0건을 확인했다고 지시문에 적혀 있고, 이 감사는 그 대수를 직접 보지 못했다. fable 모듈의 깔린 사본은 위 [낮음] 지적.
- ② 두 번째 실행: `applyFableRouting` 두 번 적용은 시험이 덮는다(`fableResetRouting` 표식). 시험은 포트 0을 쓰고 `finally`에서 둘 다 닫는다. 시험 뒤 남은 프로세스 0건(`pgrep -fl <작업 트리>/` → 자기 zsh만).
- ③ 순서 반대: `tp-fix-cross-leftovers` 가지가 `test/test_model_recovery_gate.py`의 해시 줄을 고친다. 어느 쪽이 먼저 착지하든 나중 쪽 rebase에서 modify/delete 충돌이 나고, 지휘 결정대로 **지운 쪽**으로 풀면 된다. 지시문이 두 레인 모두에 적혀 있다.
- ④ 외부 서비스: 해당 없음. CI(`.github/workflows/tests.yml:51`)와 착지 검증(`.claude/herdr-verify.sh`)이 `test:hud`를 도니 새 fable 시험도 거기서 돈다.

재현에 쓴 임시 파일은 `mktemp -d` 폴더와 `/tmp/dummy-*-out.txt`에 있고 작업 트리는 바꾸지 않았다(`git status --short` 빈 줄).
