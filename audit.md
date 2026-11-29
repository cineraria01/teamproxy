# 감사 atp9vqz-884y1e — tp-claude-statusline-everywhere @ 9934ea118ed9e6eb6d84f4a539b15dac3f284bc8 (2차, 읽기 전용)

감사자: Opus 5.5 · effort high · chw-wsl. 범위 `git diff origin/main...9934ea1`, 2차 고침 `git diff 5318323..9934ea1`(9파일 +193/−36).

## 판정: 높음 0 · 중간 0 · 낮음 3

## 돌린 것
- `node --test test/hud-statusline.test.js test/install-win.test.js test/win32-update.test.js test/hud-render.test.js` → tests 53, pass 53, fail 0. `npm run lint` → 종료 0.
- 새 시험을 1차 코드(5318323, `git archive`를 임시 폴더에 풀고 9934ea1의 시험 셋만 넣음)에서 돌림 → 실패 4: `remote pool and the cache: …`, `wrapper: the preserved status line runs through the platform shell …`, `test/install-win.test.js`(`findGitBash` export 없음), `the status line scripts/install-win.mjs puts in place …`(CRLF 갈래: 깔린 사본이 `\r\n`). 레인 자체 점검의 「실패 4」와 같다.
- Windows 기본값 흉내: `GIT_CONFIG_GLOBAL`에 `core.autocrlf = true`를 두고 이 브랜치를 `-c core.autocrlf=true`로 클론(작업 트리 CRLF 확인)한 뒤 `test/win32-update.test.js test/install-win.test.js` → pass 21, fail 2(아래 낮음 1).
- 저장소 전체 검증은 지시대로 돌리지 않음. 띄운 상주 프로세스 없음(시험은 모두 `timeout` 안에서 끝남). 임시 폴더는 지우지 않음.

## 앞 지적(atp9v60) 처리 확인
1. 중간 1(CRLF 클론) — **고쳐짐.** `scripts/install-win.mjs:212-224`가 `git cat-file blob <HEAD>:<경로>` 바이트를 복사하고, 못 읽으면 작업 트리로 떨어지며 그때는 installed-sha를 적지 않는다(`:234-238`). `syncStatusline`과 같은 출처라 비교가 맞는다. 시험 `the status line scripts/install-win.mjs puts in place …`의 `core.autocrlf=true` 갈래(설치 → sync `up_to_date`, `local` 없음, 재설치 시 `.bak-install-*` 없음)가 1차 코드에서 실패하고 지금 통과한다. 남은 installed-sha(작업 트리로 떨어진 재설치 뒤 옛 표식)는 `syncStatusline`이 역사 범위를 넓히는 데만 쓰므로 해가 없다(`src/update.js:578-583`).
2. 중간 2(Git Bash) — **고쳐짐.** `findGitBash`(`CLAUDE_CODE_GIT_BASH_PATH` → `where git` 기준 `..\bin\bash.exe`·`..\..\bin\bash.exe`)가 찾은 경로를 `previousStatusLineShell`에 적고, 래퍼는 그 값을 `shell`로 쓴다(값이 없으면 `true`). 래퍼에 `process.platform`·`'/bin/sh'`가 없음을 시험이 단언한다(공통 코드에 플랫폼 분기 없음 — 지시문 규칙 지킴). Node는 win32에서 cmd가 아닌 `shell` 문자열이면 `[shell, '-c', command]`로 부르므로 bash 문법이 그대로 간다. 레인이 chw2372에서 실제 Git Bash로 실측(원래 bash 문법 줄 먼저, 원격 표 7줄, 종료 0) — ④의 근거로 받아들임. 못 찾으면 키를 지우고 원래 상태 줄이 있을 때 「주의」를 낸다(시험 있음).
3. 낮음 3(원격 실패 반복) — **고쳐짐.** `<cache>.remote-failed`에 origin을 적고 캐시 시간 동안 원격을 묻지 않는다(`src/hud/render.js:1022-1031`). 시험: 500 원격에 세 번 그려도 원격 요청 1번.
4. 낮음 4(캐시 섞임) — **고쳐짐.** 원격 표에 `statusSource` = origin, 읽을 때 지금 출처와 같을 때만 쓴다. 로컬 캐시는 칸이 없어 예전 바이트와 같다. `normalize`·`claudeRows`는 이 칸을 읽지 않는다.
5. 낮음 5(바깥 IPv4 없는 기계) — **고쳐짐.** 원격 시험 넷이 `t.skip(NO_OUTSIDE)`.

## 지적

### 1. 낮음 — `test/win32-update.test.js`의 새 상태 줄 시험이 Windows 러너(autocrlf=true 체크아웃)에서 실패한다
- 자리: `test/win32-update.test.js:204`(sync 뒤 `teamclaude-render.mjs`를 시험 저장소의 **작업 트리** `src/hud/render.js`와 비교)와 새 CRLF 갈래의 같은 꼴 단언(`readFileSync(join(crlfDir, 'teamclaude-render.mjs'))` ↔ `readFileSync(join(repo, 'src/hud/render.js'))`).
- 무엇이 틀렸나: 시험 저장소 `repo`는 체크아웃의 파일을 `cpSync`로 복사해 커밋한다. Windows 러너는 Git for Windows 기본값(`core.autocrlf=true`)으로 체크아웃하므로(actions/checkout의 알려진 동작, 이 기계에서는 미측정) 복사본이 CRLF이고, 커밋 blob은 LF로 정규화된다. 제품 코드는 이제 blob(LF)을 깔고 sync도 blob을 쓰므로 맞는데, 시험이 그것을 CRLF 작업 트리와 비교해 실패한다 — 지적 1(atp9v60)과 같은 갈래가 시험 쪽에 남은 것.
- 근거(재현): `GIT_CONFIG_GLOBAL=<autocrlf=true>`로 이 브랜치를 `-c core.autocrlf=true` 클론 → `node --test test/win32-update.test.js` → `the status line scripts/install-win.mjs puts in place …` 실패, `at … win32-update.test.js:204:12`, actual `…\n` / expected `…\r\n`. 같은 조건에서 main에 이미 있는 `updateCommand --json (win32): …`도 실패한다(`:170`, `teamclaude-statusline-installed-sha` ENOENT — 그 시험은 작업 트리 render.js를 깔아 두므로 sync가 손 고침으로 봄). 그 시험은 이 레인 범위 밖의 기존 결함이다.
- 낮음인 까닭: 제품 동작은 맞고, 지금 main의 Windows CI 작업은 앞 단계 `App mode tests`에서 이미 실패해 이 단계(`Windows install tests`)까지 가지 않는다(main 실행 46278729258 등). Windows CI를 고치면 바로 드러난다.
- 고치는 방향: 비교 기준을 작업 트리가 아니라 `git -C repo cat-file blob HEAD:src/hud/render.js`로(첫 install-win 시험이 이미 그렇게 한다). 기존 `updateCommand --json` 시험도 `cpSync` 대신 blob을 깔면 같은 문제가 사라진다.

### 2. 낮음 — Windows에서 원격이 답하지 않으면 「teamclaude not installed」로 잘못 나온다
- 자리: `src/hud/render.js:1040-1045`(`runStatusJson` → `spawn('teamclaude')`), `:650`.
- 무엇이 틀렸나: chw2372(클라이언트 모드)에서 원격이 실패하면 로컬도 없고, 마지막 `teamclaude status --json`은 Windows에서 `.cmd`를 `spawn`하지 못해 ENOENT → `'missing'` → 「teamclaude not installed」. 실제로는 깔려 있고 원격이 내려간 것이다. 음성 캐시 때문에 그 문구가 캐시 시간 동안 이어진다. 1차부터 있던 길이다(1차 감사가 놓침).
- 고치는 방향: 원격 길을 탄 세션(`remote`가 있음)에서는 `'missing'` 대신 `null`(TC down)로 돌려준다 — 플랫폼 분기 없이 공통 코드에서 된다.

### 3. 낮음 — 적어 둔 Git Bash 경로가 사라지면 원래 상태 줄이 소리 없이 사라진다
- 자리: `statusline/statusline-wrapper.mjs:57-61`.
- 무엇이 틀렸나: Git을 지우거나 옮기면 `previousStatusLineShell` 경로가 없어져 `spawnSync`가 ENOENT로 끝나고(stderr 버림) 원래 줄이 빈다. `update`의 `syncStatusline`은 이 설정 파일을 건드리지 않으므로 install-win을 다시 돌리기 전까지 그대로다.
- 고치는 방향: `result.error?.code === 'ENOENT'`이면 `shell: true`로 한 번 더(플랫폼 분기 없음). 나중에 해도 된다.

## 운영 장면
- ① 이미 쌓인 상태: chw2372의 OMC HUD 상태 줄 — `previousStatusLine`으로 보존되고 Git Bash로 돈다(레인 실측). 1차 판으로 이미 깐 Windows 사본(CRLF·백슬래시 node 경로)이 있으면, 다시 돌린 install-win이 blob과 다른 사본을 `.bak-install-*`로 남기고 바꾸며 `statusLine`은 늘 지금 명령으로 다시 쓴다(`:269-276`) — 확인함(코드). 음성 캐시 파일이 없는 첫 실행은 원격을 묻는다 — 확인함(시험).
- ② 두 번째: install-win 재실행 → 파일·설정·config 「그대로」(Git Bash 경로가 같으면 config도 다시 안 씀) — 확인함(시험 `.bak-install-*` 없음, 코드 `JSON.stringify(config) !== loaded`). 원격 실패 두 번째 그리기 → 원격 안 물음 — 확인함(시험).
- ③ 순서 반대: install-win → update → install-win, autocrlf 클론 — 서로 같은 blob 바이트라 번갈아 쓰지 않음 — 확인함(시험 CRLF 갈래).
- ④ 외부 가정: Claude Code의 Windows 상태 줄 셸 = Git Bash — 번들 문구(1차 감사)와 레인의 chw2372 실측. chw2372 `core.autocrlf` = true — 레인 실측. Node win32 `shell` 문자열 → `-c` — Node 동작(문서·소스). Windows 러너 autocrlf=true — 알려진 동작, 미측정(지적 1의 전제).

## 자체 점검 파일
- 적힌 시험 이름·통과 수·「먼저 실패 4」가 사실이다(다시 돌려 일치). 빠진 것은 CRLF 체크아웃에서 시험 자신이 버티는지(지적 1)와 Windows 원격 실패 문구(지적 2).
