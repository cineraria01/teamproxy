# 감사 atp8q69-mm3evr — tp-fix-docs @chw-wsl, c8b6f615764d2e7e012652a1133f2bba2880bafd (1차, 읽기 전용)

- 범위: `git diff origin/main...c8b6f61`, 커밋 15개, 파일 31개(+524 −354). 거의 다 문서이고, 코드는 `src/index.js` 도움말 문구만 바뀌었다. 시험은 `test/docs-consistency.test.js`(새 파일, 10건)와 `test/install-doc-resume-guard.test.js`(1건 더함).
- 모델·effort: Opus 5.5(claude-opus-5-5), 지시대로 high.
- 판정: **높음 0 · 중간 0 · 낮음 4**

## 지적

### [낮음] 1. 자체 점검 파일이 없다
- 위치: `~/.local/share/hc-fill/reports/tp-fix-docs.precheck.md`
- 무엇: 파일이 없다(`cat: … No such file or directory`). 그래서 레인이 무엇을 스스로 확인했는지 대조할 수 없었다. 아래는 모두 이 감사가 직접 확인한 것이다.
- 고치는 방향: 다음 차수부터 자체 점검을 남긴다.

### [낮음] 2. `update` 클론 위치 설명이 코드와 조금 다르다
- 위치: README.md:481(환경 변수 표 `TEAMPROXY_UPDATE_URL` 줄), docs/install/INSTALL-ALL.md:489
- 무엇이 틀렸나:
  - README는 「클론은 `~/src/teamproxy`가 이 포크면 거기」라고 적었다. 그러나 `src/update.js:354-366` `prepareRepo`는 `~/src/teamproxy/.git`이 있으면 origin이 포크가 아니어도 그 클론을 쓴다(경고 `origin_not_fork`만 낸다). INSTALL-ALL §8은 이 점을 맞게 적었다.
  - INSTALL-ALL:489는 아직 `~/.cache/teamproxy-update`로만 적었다. 코드는 `process.env.XDG_CACHE_HOME || ~/.cache`를 따른다. 이것은 원 지시문 「도움말·환경 변수」 항목의 「update 캐시는 `$XDG_CACHE_HOME`을 따른다」가 README에만 반영되고 INSTALL-ALL에는 빠진 것이다.
- 고치는 방향: README를 「`~/src/teamproxy`에 클론이 있으면 거기(포크가 아니면 경고)」로, INSTALL-ALL:489를 `${XDG_CACHE_HOME:-~/.cache}/teamproxy-update`로 고친다.

### [낮음] 3. 도움말의 `--version, -v  Print the version`은 사람이 치는 래퍼로는 프록시 판을 보이지 않는다
- 위치: src/index.js의 Claude·Codex·agy·grok·cursor 도움말에 더한 `--version, -v` 줄(diff 4298, 4337, 4376, 4422, 4475 근처)
- 무엇: 도움말 머리는 이제 `Usage: teamclaude [command]`다. 그런데 `teamclaude --version`(과 `-v`)은 래퍼의 `''|-*)` 갈래로 실행기에 가서 Claude Code의 판을 보인다. 레인 스스로 6dfdfec에서 이 점을 찾아 README·CONTRIBUTING·버그 제보 양식에는 「래퍼는 `--version`을 CLI로 보낸다」고 적었지만, 도움말 줄에는 그 단서가 없다. 동작이 틀린 것은 아니고(`node <설치본>/src/index.js --version`은 맞게 판+커밋을 낸다) 문구가 오해를 부를 뿐이다.
- 고치는 방향: 도움말 줄을 「Print the proxy version (through the pool wrapper `--version` reaches the CLI; use `node <install>/src/index.js --version`)」처럼 고친다. 문구만 바뀌므로 `docs-consistency` 시험(`--version` 포함 확인)은 그대로 통과한다.

### [낮음] 4. 기록 머리 줄 두 곳이 읽는 사람에게 잘 보이지 않거나 오해를 부른다
- docs/plans/2026-09-08-ci-test-workflow.md:2 — 「2026-11-29 cmux 코드 삭제 — 이 문서는 기록」을 YAML 머리말(`---` 안)에 `# …` 주석으로 넣었다. GitHub는 머리말을 표로 그리고 주석은 버리므로 웹에서는 안 보인다. 시험(앞 8줄 안에 문구가 있는지)은 통과한다.
- docs/specs/2026-10-10-agy-mode.md:3 — agy 명세 머리에 「이 문서는 기록」을 달았다. 그런데 CLAUDE.md의 agy 절은 이 명세를 현행 사실 문서로 가리킨다(「Facts, measurements, and the decisions below: docs/specs/2026-10-10-agy-mode.md」). 괄호로 「cmux 언급은 Codex 기능 이름」이라고 덧붙였지만, 머리 문구만 보면 agy 명세 전체가 옛 문서로 읽힌다.
- 고치는 방향: 앞 파일은 머리말 `---` 닫는 줄 뒤에 `>` 인용으로 옮긴다. agy 명세는 「본문의 cmux 언급만 기록(2026-11-29 cmux 코드 삭제)」처럼 범위를 좁힌다. 시험 정규식은 「2026-11-29 cmux 코드 삭제」를 찾으므로 그대로 통과한다.

## 참고 (등급 없음, 착지 때 할 일)
- origin/main이 이 레인의 기준(8885119) 뒤로 두 커밋 나갔다(tp-fix-auth401-followup ca82fdb·dcdbb3d). `git merge-tree --write-tree origin/main c8b6f61`을 돌리면 **CLAUDE.md 한 곳**이 충돌한다(159~165줄, 「6.5」와 「7.」 두 줄).
  - origin은 6.5를 고쳤고, 이 레인은 바로 다음 줄 7을 고쳤다. 레인은 6.5를 건드리지 않았다(지휘 지시대로).
  - 착지 rebase에서 6.5는 origin 것을, 7은 이 레인 것을 살리면 된다.
  - cursor 「Worker relay」 줄(origin 쪽 변경)은 충돌하지 않는다.

## 시험·검증 (돌린 명령과 결과)
- 지금 커밋, 새 시험 두 파일: `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE node --test test/docs-consistency.test.js test/install-doc-resume-guard.test.js` → tests 12 · pass 12 · fail 0.
- 고치기 전 코드에서 실패하는지: `git archive origin/main`을 임시 폴더(`mktemp -d`, git init 뒤 경로를 지정해 add)에 풀고 새 시험 두 파일만 넣어 돌렸다 → pass 1 · **fail 11**. 새 시험 11건이 모두 고치기 전 판에서 실패했고, 통과한 1건은 원래 있던 시험이다.
- 도움말을 바꾼 데 닿는 CLI 시험: `node --test test/agy-cli.test.js test/cursor-cli.test.js test/grok-cli.test.js test/server-no-accounts.test.js test/remote-client.test.js test/claude-wrapper.test.js test/app-installer.test.js` → tests 105 · pass 104 · fail 0(1건 건너뜀).
- `npm run lint`(npx eslint@10.15.0 .) → 출력 없음, 통과.
- `.github/ISSUE_TEMPLATE/bug_report.yml`을 `yaml.safe_load`로 읽음 → 본문 6칸으로 정상 파싱.
- 저장소 전체 검증(`herdr-verify.sh`)은 지시대로 돌리지 않았다.
- 띄운 프로세스: 시험 안 `sleep`은 `t.after`가 끝냈다. `pgrep -af 'a\) b \(c'`, `pgrep -af /home/ciner/src/teamproxy.wt/tp-fix-docs/` 모두 0건이다.

## 확인한 것 (지적 없음)
- **CLAUDE.md에 새로 적은 사실**을 코드와 대조했고 모두 맞다.
  - 감독은 POST를 다시 보내지 않는다: `src/index.js:1236` `Proxy worker failed after dispatch; request was not replayed`.
  - `replaySafe`: 5xx는 `overloaded_error` 「Request was not replayed」(server.js:5317), 스트림 시작 전 실패는 529 + `retry-after: 5`(server.js:5505-5530), 네트워크 오류는 502(server.js:5753).
  - BYOK `fillByokKey`의 조건(POST `/v1/messages`, JSON, 자격 머리 없음, 브라우저 머리 없음)과 `applyLocalByokKey`·`applyRemoteByokKey`·409 `byok_off`(byok.js:150-180, index.js:735-760).
  - `singleActiveAccount`, `continuityMode` 기본값(`createDefaultConfig`), `ENABLE_TOOL_SEARCH ??=`(index.js:3525, remote-client.js:86).
  - `maxBufferedRequestBytes`·`maxBufferedResponseBytes` 256 MiB(config.js:531).
  - `autoResumeClaude`가 새 설정에 true로 들어감(config.js:552), `claudeAutoResumeMaxRetries` 3·`BackoffMs` 2000.
  - claude-wrapper는 zsh·`claude-vendor`·`~/.local/share/claude/versions`, claude-auth는 `teamclaude-local-recovery:`, codex-recovery 머리·경로, worker-health의 export 셋과 「198」 주석.
  - `ctx.held`, `poolConfigMismatch`.
  - 6.5(401)·Server lifecycle 절과 401 명세는 건드리지 않았다(지휘 지시 준수).
- **README의 운영 키·환경 변수 표 기본값 15개**를 코드와 하나씩 맞췄다. 2번 지적 말고는 모두 같다.
  - workerReadyTimeoutMs 30000, workerHealth* 5000·5000·3, workerRecycleGraceMs 5000, deploymentDrainLeaseMs 15000, subscriptionRecheckIntervalMs 15분(0이면 끔), continuityJitterMs 500.
  - oauthUsageUrl(`false`면 끔, 업스트림이 api.anthropic.com이 아니면 없음), TEAMCODEX_CAPACITY_COOLDOWN_MS 600000, OVERLOAD 6·1000·10000, STATUS_PROBE 1500(250~30000), APP_HEALTH_WAIT 15.
  - 원 지시문의 `TEAMCODEX_SOURCE_ROOT`·`CODEX_WATCHDOG_STATE_DIR`는 이제 코드에 없어 표에서 뺀 것이 맞다(`git grep` 0건).
- **INSTALL-ALL §4의 hc 없는 맥 안내**(라벨이 `.<풀>`로 끝나면 `<풀> restart`)와 **SETUP.md의 `io.github.cineraria01.tcodex` 구성**(restart 쓰지 않음, `update` → `no_restart_method`)은 서로 반대처럼 보인다. 하지만 코드로 보면 둘 다 맞다.
  - `launchdLabel`(platform.js:81)은 라벨에 `teamcodex`가 들어 있어야 찾는다. 그래서 `.tcodex`는 감독이 없는 구성이고, restart가 그 터미널에서 서버를 띄운다.
  - 라벨이 `.<풀>`로 끝나면 `unixLifecycle`이 `stopOutside`로 서버를 끄고, launchd가 새 서버를 띄우기를 기다린다.
  - 두 구성 모두 `restartMethod`(update.js:498)는 null이다.
- **재개 가드(INSTALL-ALL §1-2)**: 이 리눅스 기계의 실제 `~/.claude/sessions/1208228.json`에 든 `procStart`는 `'15640708'`이다. `sed 's/.*) //' /proc/1208228/stat | cut -d' ' -f20`의 출력도 `15640708`로 같다. 문서의 셸 조각은 실제 Claude가 쓰는 값과 맞는다.
- **`teamcodex codex …` 안내**(index.js:1713·2067·2880·3072에 남음)는 틀린 것이 아니다. teamcodex 래퍼(`scripts/install_teamcodex.py:77` `if [ "${1-}" = codex ]; then shift; fi`)가 `codex` 하나를 떼므로 두 표기 모두 돈다. 레인이 Codex 도움말을 `Usage: teamcodex [command]`로 바꾼 것도 맞다.
- **teamcodex의 `--` 예외**(README·HUD·INSTALL-ALL): `LAUNCHER_ROUTE`의 `''|-*)`가 `--`도 실행기로 보내고, `login`은 터미널일 때만 보낸다. 코드와 같다.
- **런북의 판 확인 조각** `ROOT=$(dirname "$(dirname "$(ps -o args= -p "$PID" | awk '{print $2}')")")`: 래퍼가 `node <설치본>/src/index.js codex …`로 exec하므로(install_teamcodex.py:83) `$2`가 진입점이다. `x-teamcodex-source-hash`는 index.js:827이 실제로 낸다.
- **HUD.md**: 원 지시문에서 이 레인 몫인 HUD 항목(:65 풀 수, :109 `--` 예외, :347 정렬)만 고쳤다. 정렬 설명은 `displayOrder`(render.js:176), 회색 대상은 `isQuotaStale`(account-manager.js:1050)과 같다. footer-switch 레인이 먼저 착지했으므로 겹침은 없다.
- **CONTRIBUTING**: 「CI가 하한 판도 돈다」는 `.github/workflows/tests.yml` matrix `['24', '20.19.0']`와 같다. 「herdr-verify의 세 단계」도 스크립트 31-36줄과 같다.
- 범위 밖 수정: 코드 변경은 지휘가 허용한 도움말 문구(src/index.js)뿐이다. `accountsCommand`·`apiCommand` 안내 줄의 `cliName(config)`도 같은 도움말 범위다.

## 운영 상태 네 가지
- ① 깔리는 순간 이미 쌓인 상태 — 확인함. 문서와 도움말만 바뀌므로 상태 파일·터미널에 닿는 새 동작이 없다.
  - 예외는 재개 가드다. 이미 깔린 리눅스 래퍼는 옛 lstart 비교를 그대로 쓴다. 문서가 「리눅스 기계는 블록을 새로 넣는다」로 손 이전을 안내한다(자동 이전 없음, 문서 레인 범위로 맞음).
- ② 두 번째 실행 — 확인함. `docs-consistency` 시험은 읽기만 한다(도움말 시험은 실행마다 새 `mkdtemp`). 재개 가드 시험은 `t.after`에서 `sleep`을 끄고 임시 HOME을 지운다. 돌린 뒤 남은 프로세스 0건이다.
- ③ 순서가 반대일 때 — 지적이 아니라 참고. origin/main이 먼저 착지해 CLAUDE.md 6.5/7 인접 줄이 충돌한다(위 「참고」). 레인 착지 절차의 rebase가 양쪽을 살려 풀면 된다.
- ④ 외부 서비스 가정 — 확인함(근거).
  - GitHub 이슈 양식은 YAML로 파싱했다(이 감사).
  - GitHub가 YAML 머리말의 `#` 주석을 그리지 않는다는 판단(4번 지적)은 문서화된 렌더링 동작에 기댄 것이다. 웹에서 직접 보지는 않았다.
  - CI에서 `docs-consistency`가 `git ls-files`를 부르는 점: `actions/checkout@v4`가 git 저장소를 만들므로 돈다.
