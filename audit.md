# 감사 atpgu86-o8lo6k — tp-win-agy-fixes @ 5b19577638108a3137f8eef8a1e05c5a3237c3ce (2차)

감사자: Opus 5.5 (읽기 전용). 범위: `git diff origin/main...5b19577`. 앞 차수(atpgtt4, 9b87685) 뒤 바뀐 것: `9b87685..5b19577` = `src/win32.js` `taskUser`, `test/win32.test.js`, `test/install-win.test.js`, `docs/install/INSTALL-WINDOWS.md` 작업 행, `CLAUDE.md` Windows install 줄. agy 찾기(`src/agy.js`·`src/platform.js`·`win32.agyBin`/`locateWinBinary`)는 앞 차수 뒤로 바뀌지 않았다. 그 부분은 앞 보고서의 확인을 그대로 쓴다.

## 앞 지적의 처리
- **지적 1(중간, 재설치 때 whoami 소문자 철자로 작업을 다시 만듦): 고쳐짐.**
  - `taskUser`의 도메인은 whoami에서 받는다. 단, 환경 도메인(`USERDOMAIN`, WORKGROUP이면 `COMPUTERNAME`)과 대소문자만 다르면 환경 철자를 쓴다.
  - 새 시험 「a task an older installer made … is left as is when whoami answers in lowercase」: 옛 철자로 만든 작업에 whoami `pc\me`로 다시 돌린다 → 「그대로」, `/Create` 없음, 백업 없음.
- **지적 2(낮음, 한국어가 아닌 OEM 코드 페이지에서 비ASCII 이름이 깨짐): 고쳐짐.**
  - 이름은 `env.USERNAME`을 쓴다. whoami의 이름은 `USERNAME`이 없을 때만 쓴다.
  - 시험: CP850 `Jürgen` → `PC\Jürgen`, CP949 `홍길동` → `X\홍길동`.
- 이 고침이 새로 연 길 — 도메인 계정을 ssh로 쓰는 경우(`USERDOMAIN=WORKGROUP`, whoami `corp\u`)에는 `corp\u`가 된다(시험 있음). 완료 조건 「`USERDOMAIN=WORKGROUP`, `COMPUTERNAME=X`, `USERNAME=u` → `X\u`」은 whoami가 답할 때와 답하지 않을 때 모두 맞다.

## 돌린 것
- 바뀐 범위 시험: `node --test --import ./test/helpers/orphan-guard.js test/agy.test.js test/win32.test.js test/install-win.test.js` → **tests 44 · pass 44 · fail 0**.
- lint: `npx eslint@10.15.0`로 `src/win32.js src/agy.js src/platform.js scripts/install-win.mjs test/win32.test.js test/install-win.test.js`를 검사 → exit 0.
- 고치기 전 코드에서 새 시험이 실패하는지
  - 방법: `git archive 9b87685`를 임시 폴더에 풀고, 5b19577 판 시험 두 파일만 넣어 돌렸다.
  - 실패한 시험: `taskUser …`, `an ssh session …`(`x\u`≠`X\u`), `a task an older installer made …`.
  - 같은 사본에서 `status line: install.sh's files …`도 실패했다. 사본이 git 저장소가 아니라 `git cat-file`이 안 되는 탓이다. 앞 차수 보고와 같은 현상이고 이 레인과 상관없다.
  - 결론: 새 시험은 앞 코드에서 실제로 실패한다.
- 실제 whoami.exe(바깥 가정)
  - 출력: `"hyeongsu\\ciner\r\n"`.
  - 이 출력을 ssh 환경(`USERDOMAIN=WORKGROUP, COMPUTERNAME=HYEONGSU`)과 콘솔 환경(`USERDOMAIN=HYEONGSU`)에서 `taskUser`에 넣으면 둘 다 `HYEONGSU\ciner`이다.
  - whoami가 실패해도 `HYEONGSU\ciner`이다.
  - 즉 옛 설치기가 만든 철자와 같다.
- 띄운 프로세스: 시험과 node 확인은 모두 `timeout` 안에서 끝났다. 남은 내 프로세스는 없다.
- 저장소 전체 검증은 규칙대로 돌리지 않았다. 레인의 자체 점검에 `herdr-verify.sh` exit 0(1664 pass)이 적혀 있다.

## 자체 점검 대조
- 1차 고침 절(HEAD 5b19577)이 덧붙어 있다. 적힌 고친 자리·시험·호출자(`taskUser`는 `scripts/install-win.mjs:335` 한 곳)·문서 맞춤은 사실과 같다.
- `git grep taskUser` 결과 다른 호출이 없다.

## 운영 상태 넷
- ① 이미 쌓인 상태 — 확인함.
  - 옛 설치기는 작업 XML을 `USERDOMAIN\USERNAME` 철자로 만들었다. chw2372는 우회 덕분에 `CHW2372\ciner`이다.
  - 새 규칙은 대소문자만 다르면 환경 철자를 쓰므로 같은 바이트가 나와 「그대로」다(새 시험이 이 장면을 덮는다).
  - 실제 whoami 출력으로도 같은 철자가 나왔다(위).
- ② 두 번째 실행 — 확인함.
  - 로컬 계정이면 whoami가 성공하든 실패하든 같은 철자다(위 실측).
  - 도메인 계정을 ssh로 쓸 때 whoami가 실패하면 철자가 `X\u`로 바뀔 수 있다. 하지만 whoami.exe가 실패하는 것은 시스템 파일이 없을 때뿐이라 지적하지 않는다.
- ③ 순서가 반대일 때 — 해당 없다. 설치기는 한 번 도는 프로세스이고 바퀴·병합기와 엮이지 않는다.
- ④ 바깥 동작 가정 — 확인함.
  - whoami 출력 꼴(소문자 `컴퓨터\이름` + CRLF): 실제 whoami.exe로 확인했다.
  - agy 공식 설치 자리: 지시문에 적힌 chw2372 실측이 근거다(앞 차수와 같다).

## 판정: 높음 0 · 중간 0 · 낮음 0

지적 없음.

```hc-findings
```
