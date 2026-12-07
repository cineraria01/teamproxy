# 감사 atpo8jn-66hdj4 — tp-client-update-2 @ db393f06917ad8e0c0848de6c49aade1d44010c6

판정: 높음 0 · 중간 0 · 낮음 0. 1차 감사(앞 차수 없음). 읽기 전용. 코드 수정·커밋·push 없음.

모델: Grok 4.7. 이 세션에 effort 지정값은 없다.

- 사본: `$HC_LANE_READ_COPY` (`/Users/cineraria/.hctmp.noindex/WlRmP7/rc`). HEAD `db393f06917ad8e0c0848de6c49aade1d44010c6`, 작업 트리 clean, 브랜치 없음(detached).
- 원 폴더: `/Users/cineraria/src/teamproxy.wt/tp-client-update-2`. 같은 SHA, `tp-client-update-2...origin/main [ahead 1]`, 추적 파일 변경 없음. 읽기만 했다.
- diff `origin/main...HEAD`: 8 files, +90/−24. `docs/install/INSTALL-ALL.md`, `docs/install/INSTALL-WINDOWS.md`, `src/index.js`, `src/remote-client.js`, `test/remote-client-pools.test.js`, `test/remote-client.test.js`, `test/status-cli.test.js`, `test/update.test.js`.
- 개인 값(기계 이름·토큰·계정 파일)은 diff에 없다. herdr-tools 동결 대상이 아니다. 「작업 중 발견해 함께 고침」 표시와 범위 밖 수정은 없다.

## 자체 점검

`~/.local/share/hc-fill/reports/tp-client-update-2.precheck.md`는 사실이다. 빠뜨린 결함으로 볼 것은 없다.

이번 감사가 다시 맞춘 것: `clientCommand` 호출은 `src/index.js:303` 한 곳, `command !== 'update'`는 `src/index.js:300` 한 곳, `update를 받지` 0건, `다시 띄울 풀`은 `src/update.js:151`와 `src/win32-update.js:133`, `statusCommand` 인쇄는 `src/index.js:3894`, `reload`가 같은 함수를 다시 부른다(`src/index.js:4024`). README는 update 거절을 말하지 않아 안 고쳐도 된다. precheck가 적은 전체 `herdr-verify.sh`·`npm test` 1721·lint 숫자는 이번 감사가 다시 돌리지 않았다(지시: 바뀐 범위만).

## 확인한 동작

클라이언트 모드(`client: {url, token}`)에서 `update`만 로컬 `case 'update'`(`src/index.js:405`)로 떨어진다. `argv`의 `--dry-run`·`--ref`·`--json`은 `args.slice(1)`로 `updateCommand`에 간다. `MACHINE_COMMANDS`(`src/index.js:234`)에 `update`가 없어 `--json`이 `machineCommand`로 새지 않는다. 풀 접두는 `command`를 정하기 전에 빠지므로 `agy update`도 같은 분기. Cursor는 `CLIENT_POOLS` 밖이라 원래 로컬 `update`다.

서버가 없으면 설치본(`SELF_ROOT`, `.git` 없는 `teamcodex`)만 대상이고, 다시 띄울 목록이 비면 「다시 띄울 풀: 없음」. dry-run은 파일을 덮지 않는다. 토큰으로 원격 URL을 열지 않는다(시험 URL `https://pool.example.ts.net:8456`, exit 0, stderr·JSON에 토큰 없음, 「풀 기계」 없음).

거절 문구(`src/remote-client.js:415-419`)에서 「업데이트」가 빠졌고 `here()`(`src/remote-client.js:305-306`)에 `update`가 있다. Windows는 같은 게이트를 타고 `src/platform.js`가 `win32-update.js`를 고른다. `win32-update.js`는 diff 밖이고, 작업이 없으면 `names`가 `없음`(`src/win32-update.js:131-134`). 원격 서버는 로컬 작업만 본다. 전용 Windows 신규 시험은 없다. 지시가 기존 `updateCommand`를 그대로 쓰라고 해서 중간으로 올리지 않는다.

status 머리줄은 `displayOrder`의 `n`이다(`src/hud/render.js:200-201`). `getStatus` 계정에 `n`이 없으면 배열 위치 `i+1`(설정 순번, `use N`과 같음). 정렬(usable → 한도 → 꺼짐, 버킷 안 `order`)은 번호에 안 묻는다. `Active account:`(`src/index.js:3885`)는 번호가 없다. `--json`·`accounts`·원격 클라이언트 표(`#` 칸)는 이 인쇄 밖이다.

## 시험 (이 세션)

HEAD 사본, 작업 트리 불변. exit 0, 10 pass / 0 fail, `duration_ms` 2187.563.

```
env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE \
  node --test --import ./test/helpers/orphan-guard.js \
  --test-name-pattern 'client mode: update --dry-run|status numbers stay the config number|status orders usable accounts first|status shows bracketed labels|status lists in selection order|status appends the age|what only the pool machine can do is refused|pool-machine commands refused' \
  test/update.test.js test/status-cli.test.js test/remote-client.test.js test/remote-client-pools.test.js
```

통과: teamcodex/teamagy/teamgrok `pool-machine commands refused`, `what only the pool machine can do is refused`, status 네 개(순서·나이·대괄호·usable 먼저), `status numbers stay the config number when a limit account sorts later` (87ms), `client mode: update --dry-run prints the overlay plan and restarts no pool` (643ms).

origin/main 실패 확인: 임시 폴더 `/tmp/audit-tp-client-2WyV`(지우지 않음). 소스는 origin/main(`command !== 'update'` 없음), 시험 파일만 HEAD. 같은 러너로 새 시험 두 개만. exit 1, fail 2 / pass 0, `duration_ms` 455.9.

- status: `Active account: [cine]` 다음이 `  [cine] (oauth) *` / `  [full] (oauth)`. `/^  2\. \[cine\]/` 불일치. 번호가 없다.
- update: exit 1. stderr에 `계정 추가·로그인·제거·업데이트·서버 켜고 끄기는 풀 기계에서 하세요.` `1 !== 0`.

살아있는 로컬 풀(port 3456)을 사본에서 `node src/index.js status`로 GET만 했다. `lifecycle identity unverified`는 이 사본이 그 서버를 띄운 프로세스가 아니라는 뜻이다. 인쇄 머리줄:

```
Active account: lt-1
  1. lt-1 (oauth) *
  4. lt-5 (oauth)
  5. lt-6 (oauth)
  3. lt-3 (oauth)
  2. lt-2 (oauth)
```

쓸 수 있는 계정이 앞이고, 한도(lt-3·lt-2)가 뒤다. 번호 1·4·5·3·2는 정렬 뒤 자리가 아니라 설정 배열 자리다. precheck와 같다.

## 운영 네 장면

1. 쌓인 상태(설치본이 뒤처지고 로컬 서버 없음)에 처음: 확인함. `test/update.test.js:742`가 R1 설치본·origin R2·`client` 설정·서버 없음에서 `--dry-run --ref main`이 `dry_run`, `파일 N개 바뀜`, `다시 띄울 풀: 없음`, `덮습니다`를 내고 설치본 바이트와 토큰 출력이 그대로임을 단언한다. origin/main에서는 같은 시험이 거절(exit 1)이다.
2. 두 번째: 확인함. 게이트는 설정만 보고 상태를 남기지 않는다. 이미 같은 커밋이면 `update.js`가 `up_to_date`로 끝난다. 그 경로는 기존 시험 `test/update.test.js:395`, `:630`, `:637`. 클라이언트 키를 `update.js`가 읽지 않는다.
3. 순서가 반대: 확인함. `test/status-cli.test.js:376`은 설정 1번(한도, `usable: false`)이 인쇄에서 뒤로 가고 설정 2번이 앞에 와도 번호가 `2.` 다음 `1.`임을 단언한다. 위 3456 출력도 1·4·5가 3·2보다 앞이다.
4. 외부 서비스 가정: 확인함. 새 코드가 GitHub API를 가정하지 않는다. fetch는 기존 `update`의 git origin이고, 시험 remote는 `TEAMPROXY_UPDATE_URL` 로컬 origin이다.

## 올려 보지 않은 것

- `docs/install/INSTALL-ALL.md:668-670`의 「원격에 못 닿으면」은 그 앞 문장의 원격 명령에 붙는다. update는 같은 문단 괄호에서 원격 풀 서버를 안 건드린다고 적혀 있다.
- status 기존 시험의 머리줄 찾기가 `  N. name`으로 바뀐 것은 기대 출력 수정이다. 제품 결함 아님.
- dry-run 시험은 마커 파일명을 직접 단언하지 않는다. `파일 N개 바뀜`·`dry_run`·바이트 불변·토큰 미출력은 단언한다.
- 다른 풀의 update 성공 시험은 teamclaude 진입 하나다. 분기는 `src/index.js:300` 한 곳이고, teamagy·teamgrok 거절 목록에서 `update`가 빠진 것은 해당 시험이 통과한다.
- 클라이언트 모드의 비-dry-run 덮기는 게이트 통과 뒤 기존 install 교체와 같다. 새 시험은 게이트·계획·무재시작을 덮는다.

자기가 띄운 프로세스는 없다. `node --test`와 `node src/index.js status`는 둘 다 끝났다. 원 워크트리의 codegraph·레인 worker는 남의 프로세스라 그대로 뒀다. 임시 폴더 `/tmp/audit-tp-client-2WyV`는 지우지 않았다.

```hc-findings
```
