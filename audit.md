# 감사 atpjgb4-nyxp63 — tp-remote-client-pools @ f5753c6e1235b3deb77e5f1f88490fbca867528b (2차, 읽기 전용)

판정: 높음 0 · 중간 2 · 낮음 0

## 돌려 본 것
- 바뀐 범위 시험(사본 f5753c6): `node --test --import ./test/helpers/orphan-guard.js test/remote-client-pools.test.js test/remote-client.test.js test/install-win.test.js test/win32.test.js test/lifecycle-supervisor.test.js test/remote.test.js` → tests 123 / pass 122 / fail 0 / skipped 1(Windows 전용).
- `npx eslint@10.15.0 src/index.js src/platform.js src/remote-client.js scripts/install-win.mjs test/remote-client-pools.test.js test/install-win.test.js` → 통과.
- 새 시험이 고치기 전 코드에서 실패하는지: `git archive fc88f1e` 임시 사본에 새 시험 두 파일을 넣고 이름으로 골라 돌림 → 새 시험 3개(`remote use refuses while a supervisor or server runs this pool …`, `teamclaude codex … is not codex client mode`, install-win의 codex 클라이언트 단락) **모두 실패**. 시험이 고침을 실제로 잡는다.
- 이 기계 운영 상태(읽기만): `~/Library/LaunchAgents/com.cineraria.team{claude,codex,agy,grok,build}.plist`, teamcodex plist `RunAtLoad => true`, `KeepAlive => true`.
- 띄운 프로세스는 모두 `timeout`으로 감쌌고, 끝난 뒤 `pgrep`으로 남은 것 없음 확인.

## 앞 지적(1차 atpjfj7-sxna0b) 고침 확인
- 중간 1(상주 감독 → 끝없는 재시작): `remoteUseCommand`에 `localServer` 확인, `src/platform.js` `poolService`, 문서 §9-4 단락 추가 — **고쳐짐**. 다만 보여 주는 「끄는 줄」 둘이 실제로는 끄지 못한다(아래 중간 1·2). Linux `systemctl --user disable --now`는 맞다(재부팅 뒤에도 꺼지고, 다음 `supervisorOf`가 `is-active`·`is-enabled` 둘 다 아니라 null).
- 중간 2(Windows 설치기): `scripts/install-win.mjs` `Boolean(CLIENT_POOLS[pool]) && !remote && existing?.client`, 안내 cli 이름 — **고쳐짐**, 시험 있음.
- 낮음 1(Ctrl-C 두 번): SIGINT는 빈 처리기로 삼키고 SIGTERM·SIGHUP만 넘김 — 고쳐짐. 처리기는 `done`에서 resolve 전에 떼므로 `propagateChildExit`가 SIGINT를 다시 일으킬 때 삼켜지지 않는다. 시험 없음은 precheck에 적혀 있다.
- 낮음 2(`teamclaude codex …`): `CLIENT_POOLS[CURRENT_POOL]?.provider === (onDisk?.provider ?? 'anthropic')` — 고쳐짐. `createDefaultConfig`는 provider를 늘 쓰고(anthropic 포함), 11-18부터 있던 Claude 클라이언트 설정은 provider 없음/anthropic이라 그대로 클라이언트 모드(기존 `test/remote-client.test.js` 통과). codex·agy·grok은 `remote use`가 provider를 적는다.
- precheck(자체 점검)의 고침 기록은 코드와 맞다. 빠진 것: 끄는 줄을 따른 뒤 `remote use`가 실제로 풀리는지(두 번째 실행 장면)는 시험·점검 모두 없음 — 아래 두 지적이 그 틈이다.

## 지적

### 중간 1 — Windows: 안내대로 `schtasks /Change /TN <풀> /Disable` 해도 `remote use`가 계속 거절된다(막다른 길)
- 자리: `src/platform.js:278-279`(`poolService` Windows 갈래), 문서 `docs/install/INSTALL-ALL.md` §9-4 새 단락.
- 무엇이: 거절 판단은 `win32.taskExists(cli)` = `schtasks /Query /TN <풀>`의 종료 코드 0이다(`src/win32.js:90`). 꺼진(Disabled) 작업도 `/Query`에는 그대로 나오고(상태 칸만 「사용 안 함/Disabled」) 0으로 끝나므로, 안내대로 끈 뒤 다시 `remote use`를 해도 같은 「예약 작업 teamcodex이(가) … 먼저 내리세요: schtasks /Change … /Disable」로 또 거절된다. 사용자는 끈 작업을 직접 지우는(`/Delete`) 것 말고는 빠져나올 길이 없고, 화면·문서 어디에도 그 말이 없다.
- 근거: 코드 경로(`poolService` → `taskExists` → `/Query` 종료 코드만 봄). 시험은 거절 문구만 보고, 안내를 따른 뒤 풀리는지는 보지 않는다(가짜 schtasks는 `/Change`를 지원하지도 않음 — `test/helpers/fake-schtasks.mjs`의 마지막 `else` → exit 1).
- 고치는 방향: (가) 안내를 `schtasks /End /TN <풀>` + `schtasks /Delete /TN <풀> /F`로 바꾸거나, (나) 꺼진 작업은 감독으로 치지 않도록 `/Query /TN <풀> /XML`(이미 `decodeSchtasksOutput`로 읽는 꼴)의 `<Enabled>false</Enabled>`를 본다(언어와 무관). 어느 쪽이든 「안내대로 한 뒤 → `remote use` 통과」 시험 하나(가짜 schtasks에 그 동작 추가).

### 중간 2 — macOS: 안내한 `launchctl bootout`만으로는 다음 로그인·재부팅 때 KeepAlive 재시작 반복이 돌아온다
- 자리: `src/platform.js:169`(`supervisorOf` launchd 객체의 `off`), 문서 §9-4 새 단락.
- 무엇이: `bootout`은 지금 세션에서 작업을 내릴 뿐이고, plist는 `~/Library/LaunchAgents`에 남아 다음 로그인에 다시 올라온다. 이 기계의 plist는 `RunAtLoad => true`, `KeepAlive => true`(확인함). `bootout` 뒤 `remote use`는 통과해(그 순간 `launchctl list`에 없음) 클라이언트 모드로 저장되고, 재부팅 뒤 `teamcodex server`가 클라이언트 모드로 거절(exit 1) → launchd가 끝없이 다시 띄운다 — 1차 중간 1이 막으려던 바로 그 장면(「다음 재시작·재부팅 때」)이 그대로 남는다. 그때는 `remote use`도 다시 안 부르니 아무도 알려 주지 않는다.
- 근거: 이 기계 plist 값, launchd 동작(`bootout`은 세션 내 unload, 영구 끄기는 `launchctl disable gui/<uid>/<label>`이나 plist 치우기). Linux 쪽은 `disable --now`로 영구라 같은 구멍이 없다.
- 고치는 방향: `off`를 `launchctl bootout gui/<uid>/<label> && launchctl disable gui/<uid>/<label>`(또는 plist를 치우라는 안내)로, 문서 §9-4도 같이. 시험은 문구 대조로 충분(`off`에 `disable`이 들어가는지).

## 운영 상태 네 가지
- ① 이미 쌓인 상태: 확인함 — 감독이 있는 기계에서 `remote use`는 저장하지 않고 거절(시험 `remote use refuses while a supervisor …`, Windows 갈래는 가짜 schtasks로 실제 `poolService`까지). 로컬 계정이 남은 설정은 그 앞에서 거절(1차 확인). 이미 클라이언트가 켜진 설정에 감독이 살아 있어도 재지정 때 같은 거절.
- ② 두 번째 실행: **지적(중간 1·2)** — 안내를 따른 뒤 다시 도는 `remote use`가 Windows에서는 계속 막히고, macOS에서는 통과하지만 재부팅 뒤 재시작 반복으로 돌아온다. Linux는 확인함(`disable --now` 뒤 `supervisorOf` null).
- ③ 순서 반대: 확인함 — 서버를 먼저 띄운 뒤 `remote use`면 이 설정의 상태 파일 + `findRunningServer`로 잡아 `<풀> stop`을 안내(클라이언트 저장 전이라 `stop`은 아직 로컬로 돈다). 다른 설정의 서버가 같은 기본 포트에 있어도 상태 파일이 없으면 보지 않음(precheck가 적은 대로, 기존 시험 통과로 확인).
- ④ 바깥 가정: 지적 — `schtasks /Query`가 꺼진 작업에도 성공한다는 것, `launchctl bootout`이 영구가 아니라는 것은 이 diff가 가정한 반대쪽이다(근거: schtasks의 Disabled 상태 표기, launchd의 bootout/disable 구분과 이 기계 plist의 RunAtLoad). 실제 Windows PC·재부팅으로 실측하지는 않았다.

## 확인했고 문제없던 것
- `poolService`는 기본 설정 경로일 때만 감독을 본다(macOS/Linux는 `supervisorOf`의 경로 대조, Windows는 `~/.config/<cli>.json`). 시험용 임시 설정은 이 기계의 실제 launchd 작업에 걸리지 않는다(범위 시험 통과).
- 거절 위치가 토큰 읽기·원격 호출 앞이라 거절 때 토큰을 읽지도 보내지도 않는다(시험이 원격 호출 0 확인).
- `--off`와 보기(`remote use`)는 감독 확인 없이 돈다 — 맞다(끄기는 막을 까닭이 없다).
- Windows 설치기 고침은 이미 있던 작업을 지우지 않는다(클라이언트면 `continue`) — 기존 동작과 같고 새 문제는 아님.

```hc-findings
중간	src/platform.js:279	Windows: 안내한 schtasks /Disable 뒤에도 taskExists(/Query 성공)라 remote use가 계속 거절되는 막다른 길
중간	src/platform.js:169	macOS: 안내한 launchctl bootout은 세션 한정이라 재부팅 뒤 RunAtLoad+KeepAlive로 server 거절 재시작 반복이 돌아옴
```
