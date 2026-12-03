# 감사 atpgtt4-9bcmh1 — tp-win-agy-fixes @ 9b87685a21901b8aab8f2719d49f72637f21d976

감사자: Opus 5.5 (읽기 전용). 범위: `git diff origin/main...9b87685` (CLAUDE.md, docs/install/INSTALL-WINDOWS.md, scripts/install-win.mjs, src/agy.js, src/platform.js, src/win32.js, test/agy.test.js, test/install-win.test.js, test/win32.test.js).

## 돌린 것
- 바뀐 범위 시험: `node --test --import ./test/helpers/orphan-guard.js test/agy.test.js test/win32.test.js test/install-win.test.js` → **tests 43 · pass 43 · fail 0**.
- 고치기 전 코드에서 새 시험이 실패하는지: `git archive origin/main`을 임시 폴더에 풀고 새 시험 세 파일만 9b87685 판으로 넣어 돌림 → `agy binary on Windows …` 실패, `an ssh session (USERDOMAIN=WORKGROUP) …` 실패, `test/win32.test.js` 불러오기 실패(`agyBin` export 없음). 즉 새 시험은 옛 코드에서 실제로 실패한다. (같은 사본에서 `status line: install.sh's files …`도 실패했는데, git 저장소가 아닌 사본이라 `git cat-file blob HEAD:`가 안 되는 탓이다. 이 레인과는 상관없다.)
- lint: `npx eslint@10.15.0`로 바뀐 7개 파일 → exit 0.
- 실제 whoami(바깥 가정): `/mnt/c/Windows/System32/whoami.exe` 출력 바이트 = `hyeongsu\ciner\r\n`(소문자). 자체 점검에 적힌 내용과 같고, 시험 대역(`x\u\r\n`)과 꼴이 같다.
- 재설치 장면 재현(아래 지적 1): 가짜 schtasks로 설치기를 두 번 돌림.
- 띄운 프로세스: 시험과 설치기는 모두 `timeout` 안에서 끝났고, 남은 내 프로세스는 없다(`pgrep`에 남은 것은 codegraph 서버뿐이며 내가 띄운 것이 아니다).

## 자체 점검 대조
- 이웃(호출 자리) 확인: `resolveAgyBin`은 `src/index.js:4874`(`agy run` spawnSync), `locateAgyBinary`는 `src/index.js:4787`(`ensureAgyOAuthClient`)에서 부른다. 둘 다 기본 인자(process.env)로 부르니 Windows 분기를 탄다. 적힌 내용이 맞다. `USERDOMAIN`을 읽는 다른 자리도 없다.
- 설치기의 agy 「주의」를 `locateAgyBinary`로 바꾼 것: 「작업 중 발견해 함께 고침」으로 적혀 있고 시험(install-win ssh 시험의 주의 줄)도 있다.
- 지시문 규칙 대조
  - Windows 동작은 `src/win32.js`에 있다(`taskUser`·`agyBin`·`locateWinBinary`).
  - 공통 코드는 `src/platform.js`의 `agyBinaryLookup` 한 곳에서 고른다. `process.platform` 검사를 공통 코드에 더하지 않았다.
  - macOS·Linux 길은 그대로다(기존 시험 + PATH 검색 시험 한 줄).
- 완료 조건 대조
  - `USERDOMAIN=WORKGROUP, COMPUTERNAME=X, USERNAME=u` → whoami가 답하면 `x\u`, 답하지 않으면 `X\u`다. 두 경우 모두 시험이 있다.
  - PATH에 `…\agy\bin`만 있을 때 → agy.exe를 찾는다.
  - 역슬래시 `TEAMAGY_AGY_BIN` → 그 경로를 쓴다.
  - 공식 설치 자리(`%LOCALAPPDATA%\agy\bin\agy.exe`)를 찾는다.
  - 모두 시험이 있다.
- 문서: INSTALL-WINDOWS.md의 찾기 순서 설명(`TEAMAGY_AGY_BIN` → 공식 자리 → PATH의 agy.exe)이 코드와 같다. 우회 안내는 필요 없어졌고 남아 있지 않다.

## 운영 상태 넷
- ① 이미 쌓인 상태(이미 깔린 작업)에 처음 돌 때: **지적 1**. 옛 판 설치기가 만든 작업 XML(`PC\me`처럼 환경 변수 철자, chw2372는 우회로 `CHW2372\ciner`)이 이미 있다. 그런데 새 판은 whoami의 소문자 철자(`pc\me`)로 XML을 만든다. 표식 XML이 바이트 단위로 달라져서 작업을 백업하고 `/Create /F`로 다시 만든다.
- ② 같은 길을 두 번째 돌 때: 새 판끼리면 whoami 답이 같으니 「그대로」다. 단, whoami가 실패한 실행과 성공한 실행이 섞이면 철자가 오가며 작업을 다시 만든다(지적 1과 같은 뿌리).
- ③ 순서가 반대일 때: 해당 없다. 설치기는 한 번 도는 프로세스이고 바퀴·병합기와 엮이지 않는다. 다만 「PATH를 바꾸기 전에 뜬 작업 서버」 장면은 공식 자리 후보로 덮여 있다(시험 있음). 확인함.
- ④ 바깥 동작 가정
  - whoami 출력 꼴(`컴퓨터\이름` + CRLF): 실제 whoami.exe로 확인했다.
  - agy 설치 자리 `%LOCALAPPDATA%\agy\bin\agy.exe`: 지시문에 적힌 chw2372 실측이 근거다. 이 기계에는 agy가 없다.
  - Windows spawn이 이름만 받으면 `.com`·`.exe`를 붙여 찾는다는 것(libuv): `locateWinBinary`가 같은 규칙을 따른다. 받아들일 만하다.
  - 아래 지적 2의 OEM 코드 페이지 가정은 시험이 덮지 않는다.

## 판정: 높음 0 · 중간 1 · 낮음 1

## 지적

### 1. 중간 — `src/win32.js:126` (`taskUser`), `scripts/install-win.mjs:409-413`: 이미 깔린 PC에서 설치기를 다시 돌리면, 대소문자만 다른 사용자 이름 때문에 멀쩡한 작업을 백업하고 다시 만든다
- **무엇이 틀렸나**
  - whoami는 `컴퓨터\이름`을 소문자로 준다(이 호스트 실측 `hyeongsu\ciner`). 옛 설치기는 `USERDOMAIN\USERNAME`, 즉 대문자 컴퓨터 이름으로 XML을 썼다.
  - 설치기는 표식 XML을 바이트로 견준다(`variants.some(v => marked?.equals(v))`). 그래서 지금 깔려 있는 모든 Windows 풀이 다음 재실행(`--pools all`, 풀 추가 등)에서 「바꿈」 길로 간다. 그 길은 `/Query /XML` 백업 뒤 `/Create /F`다.
  - 같은 계정이니 결과는 같다. 하지만 이 길은 권한이 있어야 한다. 설치기 문구대로 로그온 트리거 작업은 「액세스가 거부」될 수 있다. 그러면 전에는 「그대로」로 끝나던 재실행이 실패로 끝날 수 있다.
  - 이 장면을 덮는 시험이 없다. 「a second run changes nothing」 시험은 whoami를 빈 값으로 두어 옛 철자 그대로 돈다.
- **근거(재현)**: 가짜 schtasks, `USERDOMAIN=PC COMPUTERNAME=PC USERNAME=me`로 설치기를 두 번 돌렸다.
  ```
  --- 1회(TEAMPROXY_WIN_WHOAMI='' → PC\me, 옛 판과 같은 철자)
  [install-win] teamagy: 작업 teamagy 만듦
  --- 2회(TEAMPROXY_WIN_WHOAMI='pc\me')
  [install-win] teamagy: 래퍼 그대로 … 서버 그대로, 창 없이 그대로
  [install-win] teamagy: 작업 teamagy 바꿈(전 판 teamagy.task.bak-install-20261203-194736.xml)
  ```
- **고치는 방향**: whoami 답이 환경 변수에서 만든 이름과 대소문자만 다르면 환경 변수 철자를 쓴다. 환경 변수 이름은 `USERDOMAIN`(WORKGROUP이면 `COMPUTERNAME`) + `\` + `USERNAME`이다. 더 단순하게는 whoami에서는 도메인 부분만 가져오고 이름은 `env.USERNAME`을 쓰는 방법도 있다(지적 2도 함께 풀린다). 시험으로는 「옛 철자로 깔린 작업 → whoami 소문자로 재실행 → 작업 그대로, 백업 없음」을 더한다.

### 2. 낮음 — `src/win32.js:127` (`taskUser`의 `decodeSchtasksOutput`): 한국어가 아닌 Windows에서 이름에 비ASCII 글자가 있으면 사용자 이름이 깨진다
- **무엇이 틀렸나**
  - whoami 출력은 OEM 코드 페이지로 나온다. 이것을 UTF-8로 읽고, 실패하면 EUC-KR로 읽는다.
  - 예를 들어 CP850 PC의 `Jürgen`은 EUC-KR로 잘못 읽힌다. 그래도 정규식(`도메인\이름`)은 통과하니 깨진 이름이 작업 사용자가 되고 `/Create`가 매핑 오류로 실패한다.
  - 전에는 `USERNAME`(Node가 UTF-16으로 받음)을 써서 맞았다. 한국어 PC들만 쓰고 있고 schtasks 출력 해석도 같은 가정을 하니 지금 당장 터지지는 않는다.
- **고치는 방향**: 이름은 `env.USERNAME`을 쓰고 whoami에서는 도메인만 쓴다(지적 1과 같은 고침).

```hc-findings
중간	src/win32.js:126	재설치 때 whoami 소문자 철자가 옛 작업 XML과 달라 멀쩡한 작업을 백업·재생성(권한 없으면 실패), 시험 없음
낮음	src/win32.js:127	whoami 출력을 UTF-8/EUC-KR로만 읽어 한국어 아닌 OEM 코드 페이지의 비ASCII 사용자 이름이 깨짐
```

