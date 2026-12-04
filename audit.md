# 감사 atpjh6m-vcos3q — tp-remote-client-pools @ afa6646189e15992ef032be8824d26376d0c51d2 (3차, 읽기 전용)

판정: 높음 0 · 중간 0 · 낮음 1

## 돌려 본 것
- 바뀐 범위 시험(사본 afa6646): `node --test --import ./test/helpers/orphan-guard.js test/remote-client-pools.test.js test/remote-client.test.js test/install-win.test.js test/win32.test.js test/lifecycle-supervisor.test.js test/remote.test.js` → tests 125 / pass 124 / fail 0 / skipped 1(Windows 전용).
- `npx eslint@10.15.0 src/platform.js src/win32.js test/helpers/fake-schtasks.mjs test/remote-client-pools.test.js` → 통과.
- 새 시험이 고치기 전 코드에서 실패하는지: `git archive f5753c6` 임시 사본에 새 시험 파일과 새 `fake-schtasks.mjs`만 넣고 두 새 시험을 이름으로 골라 돌림 → **둘 다 실패**, 까닭도 맞다.
  - Windows: 끈 뒤 다시 `remote use` → `actual: 1, expected: 0`(옛 `taskExists`가 꺼진 작업도 감독으로 봄).
  - macOS: 끄는 줄 → `actual: 'launchctl bootout gui/501/com.example.teamcodex'`(disable 없음).
- 실제 도구(읽기만): `man launchctl` — `disable`은 「This state persists across boots」. `launchctl print-disabled gui/501`이 gui 영역의 끈 서비스 목록을 돌려준다(gui 영역도 끄기 상태를 둔다). `~/.local/bin/teamproxy-hc-server`를 읽음 — 서버는 `hc run --bg --outlive-parent`로 hc 터미널 `<풀>-proxy`에서 돈다.
- 저장소 전체 검증은 규칙대로 돌리지 않음. 띄운 프로세스는 모두 `timeout`으로 감쌌고 끝난 뒤 `pgrep`으로 남은 것 없음 확인.

## 앞 지적(2차 atpjgb4-nyxp63) 고침 확인
- 중간 1(Windows `/Disable` 뒤에도 계속 거절): `src/win32.js:94` `taskEnabled` — `/Query /TN <작업> /XML`을 `decodeSchtasksOutput`로 읽어 `<Settings>` 안의 `<Enabled>false</Enabled>`만 본다. `<IdleSettings>`는 `<Settings>` 글자와 겹치지 않고, 트리거의 Enabled는 `<Settings>` 밖이라 안 본다. Settings에 Enabled가 없으면(기본값 true) 켜짐으로 읽어 맞다. `poolService`만 바꿨고 `taskExists`를 쓰는 다른 자리(install-win, win32-update, taskStart/taskLifecycle)는 그대로 — 맞다. **고쳐짐**, 시험 있음(가짜 schtasks에 `/Change /Disable|/Enable` 추가, UTF-16 BOM 유지).
- 중간 2(macOS `bootout`만으로는 다음 로그인에 돌아옴): `supervisorOf` launchd 객체에 `offForGood` = `bootout && disable`, `poolService`만 그걸 쓴다. `stop` 거절 안내(unixLifecycle)의 `off`는 일시 끄기 그대로 — 맞는 구분이다. **고쳐짐**, 시험 있음(상태를 가진 가짜 launchctl, 「로그인」 흉내 뒤 통과).
- 문서 §9-4·CLAUDE.md: 영구 끄는 줄과 되돌리는 줄(enable + bootstrap, `systemctl --user enable --now`, `schtasks /Enable`)이 코드와 맞다.
- precheck(자체 점검)의 3차 기록은 코드·시험과 맞다(호출자 다시 보기 포함). 실제 Windows·재부팅 실측 안 함은 precheck에 스스로 적혀 있다.

## 지적

### 낮음 1 — 끄는 줄을 따른 뒤에도 이미 돌던 서버는 남아, 두 번째 `remote use`가 한 번 더 거절된다(문서는 「다시 하면 된다」)
- 자리: `src/platform.js:280-286`(`poolService`), `docs/install/INSTALL-ALL.md` §9-4 새 단락.
- 무엇이: macOS의 `launchctl bootout`은 `teamproxy-hc-server`를 끝낼 뿐, 서버는 `--outlive-parent`로 띄운 hc 터미널 `<풀>-proxy`에서 계속 돈다. Windows의 `schtasks /Change /Disable`도 지금 도는 작업을 끝내지 않는다. 그래서 줄을 따른 뒤 `remote use`를 다시 하면 이번엔 `localServer`(이 설정의 상태 파일 + `findRunningServer`)가 `서버(pid …) … 먼저 내리세요: <풀> stop`으로 한 번 더 거절한다. 막다른 길은 아니다 — 두 번째 거절이 `<풀> stop`을 안내하고, 그때는 감독이 목록에 없거나(macOS) 꺼져 있어(Windows) `stop` 뒤 다시 뜨지 않는다. 다만 문서 「그 줄을 따른 뒤 `remote use`를 다시 하면 된다」와 실제 순서(끄기 → stop → remote use)가 다르다.
- 근거: `~/.local/bin/teamproxy-hc-server`의 `hc run --bg … --outlive-parent`, `src/index.js:5544-5550`의 두 단계 확인 순서. 새 macOS 시험은 서버가 없는 상태만 본다.
- 고치는 방향: 문서에 「끈 뒤 아직 도는 서버는 `<풀> stop`」 한 구절을 더하거나, 끄는 줄에 서버 끄기를 이어 붙인다(예: macOS `… && <풀> stop`). 착지를 막을 일은 아니다.

## 운영 상태 네 가지
- ① 이미 쌓인 상태: 확인함 — 감독이 떠 있는 기계에서는 저장하지 않고 거절한다(시험 둘이 실제 `poolService`까지 돎). 앞서 꺼 둔 Windows 작업(Settings/Enabled false)은 감독으로 치지 않는다. 꺼진 작업에서 `remote use --off` 뒤 `/Enable`을 잊으면 `ensureProxyRunning`은 `taskStart`(/Run 실패 → false)로 서버를 직접 띄운다 — 막히지 않음(코드 `src/win32.js:110`, `src/index.js:2468`).
- ② 두 번째 실행: 확인함 — 줄을 따른 뒤 다시 `remote use`는 macOS(시험, 로그인 흉내 포함)·Windows(시험) 모두 통과한다. 돌던 서버가 남아 한 번 더 거절되는 것은 낮음 1.
- ③ 순서 반대: 확인함 — `remote use`를 먼저 하고 감독을 나중에 끄는 순서는 거절로 저장 자체가 안 된다. 서버를 먼저 `stop`하고 감독을 나중에 꺼도, 감독이 있는 동안은 `poolService`가 거절한다.
- ④ 바깥 가정: 확인함 — `launchctl disable`이 재부팅 뒤에도 남는다는 것은 `man launchctl`과 `print-disabled gui/<uid>`로 확인했다. Windows `/Query /XML`의 Settings/Enabled는 Task Scheduler 스키마의 항목이고, 없으면 켜짐으로 읽으니 어느 쪽이든 안전하다. 실제 Windows PC 실측은 하지 않았다(precheck와 같음).

## 확인했고 문제없던 것
- `offForGood`의 `&&`: `poolService`가 감독을 돌려주는 것은 `launchctl list`에 그 라벨이 있을 때뿐이라 `bootout`이 실패할 까닭이 없다. 실패하면 감독이 그대로 목록에 남아 다음 `remote use`가 같은 줄로 다시 거절하니 막다른 길도 아니다.
- 시험의 가짜 launchctl은 PATH 앞에 둔 셸 스크립트이고, 기본 설정 경로가 임시 HOME 아래라 이 기계의 실제 launchd 작업에는 걸리지 않는다.
- 거절 위치는 토큰 읽기·원격 호출 앞 그대로다(시험이 원격 호출 0을 본다).

```hc-findings
낮음	src/platform.js:285	끄는 줄을 따른 뒤에도 돌던 서버(hc 터미널·Windows 작업)가 남아 두 번째 remote use가 stop 안내로 한 번 더 거절됨 — 문서 순서와 다름
```
