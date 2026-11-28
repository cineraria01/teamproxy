# 감사 atp8h20-f23eih — tp-fix-test-infra @ 1d57074c1384f80fd165bc4f5ca3545d56c97125 (1차, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 3** — 착지해도 된다.

범위: `git diff origin/main...1d57074` (13커밋, 25파일). 원 지시문 `tp-fix-test-infra-run.md`와 추가 지시 `~/.local/share/hc-lane/briefs/tp-fix-test-infra-add1.md`를 대조했다.

## 돌려 본 것 (작업 트리는 바꾸지 않음)

| 명령 | 결과 |
|---|---|
| `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test` 바뀐 시험 12파일(server-supervisor, server-proxy-connection, server-state-ownership, subscription-supervisor, supervisor-midstream, remote, worker-health, app-installer, server-model-fallback, concurrency, install-win, model-recovery-gate) | tests 189 · pass 189 · fail 0, 63초 |
| `npm run --silent lint` (= `npx --yes eslint@10.15.0 .`) | 종료 0, 오류·경고 0 |
| `npm run --silent test:hud` | 종료 0, 30.7초 (지시문 기준 133초 → hud DNS 수정 효과 확인) |
| 새 app-installer 시험을 origin/main 사본(`git archive` → mktemp)에서 | 실패 `actual: 0, expected: 2` → 고치기 전 실패 확인 |
| `ls test/*.test.js` / 옛 기본 패턴에 걸리던 파일 | 94개. test/ 밖에서 옛 기본 패턴에 걸리는 파일 0개, test/ 안에서 빠지는 것은 helpers 3개뿐 → 도는 시험 파일 수 그대로 |
| `git ls-files -ci --exclude-standard` | 0줄 — 새 .gitignore 줄이 추적 파일을 숨기지 않음 |
| 나가기 전 `pgrep -fl 'tp-fix-test-infra/src/index.js'` | 남은 프로세스 없음 |

전체 `npm test`·herdr-verify는 규칙대로 돌리지 않았다(레인 보고: 최종 herdr-verify 1363 중 1362 pass·1 skip, 99초).

## 지시문 대조

- engines `>=20.19.0`·CI 20.19 잡·CLAUDE.md 한 문장: 원 지시문은 「바꾸지 않는다」였지만 추가 지시 1(사용자 결정 2026-11-29 「20.19 이상으로 올린다」)이 뒤집었다 → 위반 아님.
- herdr-verify 전체화 + HERDR_VERIFIED_TREE 조각 유지 + `HERDR_VERIFY_*`/`HERDR_SPEC_*`를 시험에 안 넘김: 조각이 origin/main 그대로 남아 있음, `compgen -e | grep` 루프로 나머지 조종 변수도 `env -u` (추가 지시 2 충족). 낡은 「41~48」 주석 삭제됨.
- `npm test` 실행 쪽 수정 + fake-schtasks 가드 삭제(두 번째 수정 → 구조 수정): 충족.
- lint 고정판·CI 린트·globals `ReadableStream`·`globalThis.` 우회 제거: 충족(server-401·server-codex-auto-detect의 `globalThis.Response`는 fetch 덮어쓰기 문맥이라 남아도 무방).
- CI 빨강 원인 `tokenRefreshIntervalMs: 0`: `src/index.js:1964-1965`가 `> 0`일 때만 스윕을 띄우는 것 확인. src/ 미수정 지킴.
- stopChild 한 벌(`test/helpers/stop-child.js`, `ref:false`): 여섯 파일 import·호출부만 바뀜. SIGKILL 뒤 `await exited`는 옛 `once(child,'exit')`와 같음.
- worker-health 판정표 시험: inconclusive·keep 갈래 포함.
- install-app `parseArgs`: install-win과 같은 규칙. 새 시험이 고치기 전 실패.
- update.js 플랫폼 덮어쓰기 지적은 src/update.js가 다른 레인 파일이라 고치지 않고 `중간` 사건으로 지휘에 알림(events.tsv 22:23:22Z) → 규칙대로.
- AGENTS.md·CONTRIBUTING.md는 「파일:」 밖이지만 감사 항목이 「문서 네 곳 통일」을 명시 → 위반으로 보지 않음.

## 지적

### [낮음] 1. 병합 검증은 전체 `npm test`를 기본 병렬로, CI는 `--test-concurrency=1`로 돌린다 — 시간 민감 시험이 관문을 가끔 반송시킬 수 있다
- 위치: `.claude/herdr-verify.sh:33` (`"${clean[@]}" npm test`), 대조 `.github/workflows/tests.yml` (`node --test --test-concurrency=1 test/*.test.js`)
- 근거: 레인 자신이 병렬 전체 실행 1회에서 범위 밖 흔들림 1건을 봤다(`test/server-codex-reset-credits-guards.test.js:345` 429!==200, 혼자 6번은 0 실패 — events.tsv 22:03:37Z). 옛 스크립트는 `--test-concurrency=1`이었다. 부하 76인 지휘 맥은 HERDR_VERIFIED_TREE 조각으로 대개 건너뛰지만, 검증 기계가 처음 돌리는 때는 1363개 전부가 관문이다.
- 고치는 방향: 흔들리는 시험 자체를 tp-fix-test-cleanup 등에서 고치는 것이 맞고(이미 지휘에 보고됨), 반송이 잦으면 그때 관문을 CI와 같은 `node --test --test-concurrency=1 test/*.test.js`로 맞출지 본다(시간이 늘어남). 지금 막을 일은 아님.

### [낮음] 2. `.gitignore`의 `config.*.json`·`config.json.*`이 루트에만 걸리지 않고 모든 깊이에 걸린다
- 위치: `.gitignore:5-6` (주석은 「./config.json 옆」)
- 근거: 슬래시 없는 패턴은 아무 폴더에나 맞는다. 지금 추적 파일 중 숨겨지는 것은 0개(`git ls-files -ci --exclude-standard` 빈 출력)지만, 나중에 `test/fixtures/config.legacy.json` 같은 고정 자료를 더하면 `git add`가 조용히 빼먹는다.
- 고치는 방향: `/config.*.json`, `/config.json.*`, `!/config.example.json`, `!/config.codex.example.json`으로 루트에 묶는다.

### [낮음] 3. 새 CI Node 20.19 잡은 다른 레인이 고치기 전까지 빨강이고, 그중 하나는 30분 시간 제한까지 매달린다
- 위치: `.github/workflows/tests.yml` matrix `node: ['24', '20.19.0']`, `timeout-minutes: 30`
- 근거: 레인 보고(events.tsv 22:22:49Z) — main 판에서도 Node 20.19로 `test/remote.test.js:500` cursor h2c 시험의 자식이 안 끝나 파일이 무한 대기, `test/cursor-openai.test.js:208` mtime 소수 정밀도 실패. 착지하면 매 push마다 20.19 잡이 30분을 쓰고 빨강으로 끝난다(`fail-fast: false`라 24 잡은 따로 판정됨).
- 고치는 방향: 지휘가 tp-fix-pools·cursor 몫 레인에 두 건을 넘기면 된다(이미 보고됨). 이 레인이 할 일은 없음.

## 깔리는 순간의 운영 상태

- ① 이미 쌓인 상태: 확인함 — 병합기·레인이 물려주는 `HERDR_VERIFIED_TREE`·`HERDR_VERIFY_GATE` 등은 그대로 조각이 처리하고 나머지 `HERDR_(VERIFY|SPEC)_*`는 `compgen -e`로 `env -u`. 다른 기계의 체크아웃은 pull 때 추적에서 빠진 루트 `.DS_Store`(Finder 보기 설정)가 지워질 뿐. 새 ignore 줄이 숨기는 추적 파일 0개.
- ② 두 번째 실행: 확인함 — herdr-verify는 상태를 남기지 않고, stopChild 공용 도우미는 순수 함수. 전체 시험을 두 번 돌려도 같은 조건.
- ③ 순서 반대: 확인함 — 긴급 레인 tp-verify-skip-verified의 조각은 이미 origin/main에 있어 diff 문맥으로 그대로 남는다(먼저 착지한 쪽을 살림). 이 레인보다 늦게 착지하는 레인은 이제 전체 시험·전체 린트를 통과해야 하므로, 다른 레인이 더한 흔들리는 시험은 그 레인의 착지를 막는다(의도된 강화, 지적 1과 같은 위험).
- ④ 외부 동작 가정: 확인함 — install-app의 실제 호출자 selvi `internal/teamproxy/install.go:205-217,238-240`가 쓰는 인자(`--app --json --node`, `--pools`, `--with-codex-cli`, `--uninstall --json --purge`)는 모두 새 `bare`/`valued` 집합 안. GitHub Actions `!cancelled()`는 문서화된 상태 함수, `actions/setup-node`의 정확한 판 `20.19.0`은 공개 판. `npx --yes eslint@10.15.0`의 레지스트리 의존은 옛 스크립트와 같다.

## 작업 중 발견해 함께 고친 것
- 범위 밖 수정 없음(src/ 미수정). 범위 밖 결함은 `중간` 사건 3건으로 지휘에 넘김.
