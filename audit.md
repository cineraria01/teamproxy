# 감사 atp8zzp-k029jf — tp-monotonic-waits @ 5e4ea8667688deadbfc0af4a6135a51df2995d43 (chw-wsl, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 2** — 착지해도 된다. 모델 claude-opus-5-5 · effort high.

범위: `git diff origin/main...5e4ea86` (커밋 4개, 20파일 +337/−110). 원 지시문 `tp-monotonic-waits-run.md`, 자체 점검 `tp-monotonic-waits.precheck.md`를 먼저 읽고 diff, 바뀐 함수 전체와 호출 자리를 읽었다.

## 지적

### 낮음 1 — 「설정 잠금은 그 시각이 되면 기다림」이라는 문서 설명이 코드와 맞지 않는다
- 자리: `CLAUDE.md:255`(「a time to reach — … the config lock — stays on the wall clock」), `src/platform.js:150-151`(「a lock file's time」), `test/monotonic-waits.test.js:4`(같은 말)
- 무엇이 틀렸나: `withConfigLock`(`src/config.js:213~`)은 `Date.now() + CONFIG_LOCK_TIMEOUT_MS`로 「지금부터 120초」를 기다릴 뿐이고, 잠금 파일의 시각과 견주지 않는다. 죽은 주인은 pid가 살았는지로 판정한다. 레인의 자체 점검도 이를 인정한다(「사실 정정: 파일 시각과 견주지는 않는다 … 성격은 순수한 기다림」). 벽시계로 둔 것은 지휘 결정 3에 따른 선택인데, 문서 세 곳은 이를 「그 시각에 닿는 일」로 분류해 다음 사람이 기준을 잘못 배울 수 있다. 「a lock file's time」이라는 것은 코드에 없다.
- 고치는 방향: CLAUDE.md의 그 괄호를 「… a continuity deadline — stays on the wall clock; the config lock's 120 s wait does too, by decision」처럼 고치고, platform.js 주석과 시험 머리말의 「a lock file's time」을 지운다. 동작은 바꾸지 않는다.

### 낮음 2 — 「노트북이 깨어나도 기다림을 다 써 버리지 않는다」는 주장은 macOS에서 확인되지 않았다
- 자리: `src/platform.js:149-150`(「or a laptop waking spent that much of the wait at once」), `src/worker-health.js:89-90`
- 무엇이 틀렸나: 단조 시계가 잠든 시간을 세는지는 OS와 libuv가 정한다. Linux의 `CLOCK_MONOTONIC`은 잠든 시간을 빼지만, macOS에서 Node `performance.now()`(uv_hrtime)가 잠든 시간을 세는지는 이 감사에서 확인하지 못했다(이 기계는 리눅스이고 잠자기를 재현할 수 없다). 세는 시계라면 깨어난 뒤 기다림이 곧바로 끝나는데, 이것은 고치기 전과 같은 동작이라 **회귀는 없다**. 시계 맞춤 계단(WSL)은 어느 쪽이든 고쳐졌다(아래 ④). 그래서 틀릴 수 있는 것은 주석의 주장뿐이다.
- 고치는 방향: 다음에 맥 레인에서 잠자기 전후 `performance.now()` 차이를 한 번 재서 주석을 맞추거나, 「잠자기」 문구를 「Linux에서」로 좁힌다.

## 확인한 것 (근거)

**새 시험이 옛 코드에서 실패하는지**: `git archive origin/main`을 임시 폴더(`/home/ciner/.hctmp.noindex/Zt3C7k/tmp.bOPz7afPdE`)에 풀고, 거기에 새 시험을 넣어 돌렸다. 작업 트리는 건드리지 않았다.
- `codex-resume` 「a wall-clock step while the launcher reads its crash receipt…」 → ✖ `actual: 1`(재개 안 함)
- `config` 「the lock queue mkdir retry stops at the lock deadline…」 → ✖ `Error: the retry loop never checked its deadline`
- 옛 API로 바꿔 쓴 시험: quiesce에 계단 +3초 → ✖ `{"ok":false,"active":0}`, createLoopStallMeter → ✖ `read 2900`
- 넷 모두 자체 점검에 적힌 출력과 같다.

**고친 뒤**: 바뀐 범위의 시험 16개 파일(`monotonic-waits`·`codex-resume`·`config`·`win32`·`win32-update`·`teamproxy-win32`·`hud-statusline`·`install-doc-resume-guard`·`remote`·`server-supervisor`·`test-ports`·`server-codex-reset-credits-guards`·`server-midstream`·`server-listen-error`·`lifecycle-supervisor`·`worker-health`)를 돌렸다. 결과는 **tests 227 · pass 227 · fail 0**(43.0초). `npx eslint@10.15.0 src test` 종료 0. 저장소 전체 검증은 규칙대로 돌리지 않았다.

**코드 정독**
- `waitIdle`의 `Date.now() + pollMs > deadline`과 새 `deadline.remainingMs() < pollMs`는 같은 부등식이다. quiesce가 풀마다 새 마감을 받는 것도 고치기 전과 같다.
- `quiesce`의 둘째 인자 뜻이 바뀌었다(절대 시각 → ms). `git grep quiesce(`로 찾은 저장소 안 호출자는 모두 새 꼴이다: index.js:2600, update.js:186·211, win32-update.js:71·137·150, 시험 두 곳. platform.js:199·win32.js:124의 `quiesce()`는 주입된 함수이고 인자가 없다. scripts/에는 호출이 없다.
- `waitForClaudeProxyRecovery`: `monotonicDeadline(0)`은 만들자마자 만료이므로, 첫 바퀴에 곧바로 자동 시작을 한다(옛 `nextLocalStartAt = 0`과 같다).
- `config.js`의 대기열 mkdir 고리: 새 숫자 없이 같은 `deadline`과 같은 오류 문구를 쓴다. `cleanup`은 자기 claim과 빈 대기열 폴더만 지운다(`rmdir`은 비어 있을 때만 성공하므로 남의 claim을 지우지 않는다).
- 정지 측정: 호출자는 index.js:548 하나이고, 자기 값끼리만 뺀다. 그래서 시계를 `performance.now()`로 바꿔도 다른 시계와 섞이지 않는다.
- 하드 제약: `performance`가 `eslint.config.js:26` globals에 이미 있다. 런타임 의존성 추가 없음.
- **순환 import `win32.js` ↔ `platform.js`**: Windows 진입점(`teamproxy-win32.js`·`teamclaude-win32.js`)이 `win32.js`를 먼저 부르므로, 이제 `win32.js`가 가장 늦게 평가된다. platform.js가 최상위에서 읽는 win32 이름은 `unverifiedServerHint`와 `taskLifecycle`인데, 둘 다 함수 선언이라 미리 초기화된다. `win32-update.js`의 최상위는 `POOLS`(const)를 읽지 않는다. 실측도 했다: `TEAMPROXY_APP_PLATFORM=win32`로 「win32.js 먼저 import → platform.serviceLifecycle === win32.taskLifecycle」과 「win32-update.js 먼저」 두 시험을 돌려 2/2 통과했다.
- 남은 `Date.now()`(index.js 555·582·1519·3207·3227·3788·4044·5096)는 영수증 수명, 로그 묶기, 리셋·만료 시각, 표시다. 영수증 30초 수명(555·582)은 성격이 「지금부터」 쪽이라 애매하지만, 레인이 표에 「그대로 — 까닭」으로 적었고 재개 창 5초와도 관계가 없다(지휘 결정의 「애매하면 고치지 말고 적는다」를 지켰다).
- CLAUDE.md는 그 문장만 고쳤다(절을 다시 쓰지 않음). 감사 atp8xpz 낮음 3에 따라 「plus what ps takes (ps has no time limit)」도 index.js 주석과 함께 맞췄다.

**흔들림 시험 고침(대기·재시도를 늘리지 않았는지)**: 8건 모두 시험 쪽만 고쳤다. 방법은 셋이다: 키 있는 요청만 세기(hud-statusline·server-supervisor·remote), 고정된 Date나 모의 setTimeout을 사건 시점에 tick(reset-credits-guards·midstream), 포트를 잡아 둔 채 쓰기(serveOnFreePort, listen-error). 시간 상한을 늘린 곳은 없다. `test-ports`의 `attempts === 2` → `>= 2`는 도우미가 설계대로 다시 시도하는 것을 받아들이는 고침이고, 「진짜 서버가 살아 있다」는 확인을 더했다. midstream은 시험 끝에 `tick(10_000)`으로 모의 시계를 흘린다. 다만 그 앞에서 단언이 실패하면 다음 시험이 멈출 수 있다(실패할 때만 생기는 연쇄라 지적하지 않음).

**자체 점검이 사실인지**: 자리 표, 새 시험의 앞뒤, 이웃(호출자), 운영 장면, 바깥 가정 절이 모두 있다. 앞뒤 출력은 위 재현과 맞는다. 「측정 2: 0/15 실패」는 부하 재현 금지 규칙 때문에 다시 돌리지 않았다. 시계가 멀쩡한 기계에서는 재지 못했다고 적혀 있다(자체 점검에 명시).

## 운영 상태 넷
- ① 깔리는 순간 쌓인 상태 — 확인함: 저장 파일 형식, HTTP 규약(drain·status·영수증), 설정 키가 바뀌지 않았다. 이미 돌던 서버는 재시작 전까지 옛 코드로 돈다. 새 CLI가 옛 서버를 stop·restart해도 같은 HTTP를 쓴다(lifecycle-supervisor 시험 통과).
- ② 두 번째 실행 — 확인함: quiesce와 restartAndVerify는 부를 때마다 새 단조 마감을 만든다. 남는 상태가 없다. 계단이 매번 끼는 경우는 codex-resume 시험의 preload가 덮는다(Date.now를 부를 때마다 +3초).
- ③ 순서 반대(옛 설치본이 update를 돌림) — 확인함: 옛 설치본의 `update`는 자기가 불러 둔 옛 update.js로 quiesce(절대 시각)를 부르고 src를 통째로 바꾼다. 새 quiesce는 새 코드끼리만 부른다. 옛 꼴 인자(`Date.now()+x`)를 넘기는 호출자가 저장소에 남지 않았다(git grep).
- ④ 바깥 가정 — WSL의 벽시계 계단: 자체 점검의 실측(`wall +3139 ms, monotonic +500 ms`)과 이 감사의 옛/새 코드 대조로 확인했다. macOS 잠자기 중 단조 시계의 동작은 확인하지 못했다 → 낮음 2(회귀 없음). schtasks 실제 출력은 리눅스라 대조할 수 없다. 시험은 상태 코드만 쓰고, 기존 win32 시험과 같은 꼴이다.

## 정리
띄운 프로세스는 `timeout`으로 감싼 `node --test` 실행뿐이었고 모두 끝났다. 임시 폴더 두 곳(`…/tmp.mEqvmrqaRE`, `…/tmp.bOPz7afPdE`)은 규칙대로 지우지 않았다.
