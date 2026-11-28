# 감사 atp8ezp-ua1yjf — tp-hc-server-script @ d5707184010b50921f02311f10fdea0bfaf69d40 (mini-m4, 읽기 전용)

판정: **높음 0 · 중간 0 · 낮음 3**. 착지해도 된다. 낮음 3은 기록해 두고 나중에 고쳐도 된다. 그 가운데 낮음 2·3은 다른 레인(update.js, tp-fix-lifecycle) 쪽에 알려야 할 내용이다.

범위: `git diff origin/main...d570718` — `scripts/teamproxy-hc-server`(새 파일, 100755), `test/hc-server-script.test.js`(새 파일), `docs/install/INSTALL-ALL.md` §4(박혀 있던 사본을 `install -m 755`로 바꿈). 부르는 쪽인 `src/update.js`의 `restartMethod`·`launchdLabel`·`restartAndVerify`, `src/index.js`의 즉시 종료 경로(418·1655줄), README 282줄도 읽었다.

## 돌려 본 것 (결과)
- 새 판 시험: `node --test --test-reporter=tap test/hc-server-script.test.js test/update.test.js test/install-doc-resume-guard.test.js` → **pass 32 · fail 0**
- 옛 코드에서도 실패하는지: origin/main INSTALL-ALL의 heredoc 사본을 임시 폴더 `scripts/`로 꺼내고 같은 시험을 돌렸다 → **4개 실패**(헛돌기 물러나기·10번째 알림·횟수 지우기·먼저 끝난 서버). 넘겨받기와 코어 없음, 이 2개는 통과했다. 지켜야 할 옛 성질을 고정하는 시험이니 옛 코드에서도 통과하는 것이 맞다.
- 실제 hc 코어 끝까지 재현: 임시 HOME, HOME을 되돌리는 hc 래퍼, 1초 만에 「already running」을 찍고 `exit 1`하는 가짜 풀을 놓고 스크립트를 두 번 돌렸다. 로그에 `ended: exit 1 signal null after 1s`와 `| [TeamClaude] A server is already running on port 3456 (pid 4242).`이 남았다. 첫 번째에만 `SPINNING:`이 찍혔고, 쉬는 시간은 `10`→`20`, `.spins`는 `2`였다. 끝난 뒤 터미널은 지워졌다(`hc get` rc=3).
- `sh -n`·`dash -n` 통과. 캐시된 eslint로 `test/hc-server-script.test.js` 검사 rc=0. diff에서 기계 이름·계정·IP·메일 grep 결과 0건.
- 재현용으로 만든 터미널 둘(`audit-ua1yjf-probe`, `auditua1yjf-proxy`)은 지웠고 `hc get` rc=3으로 확인했다. 남은 pid는 없다.

## 원 지시문 대조
- (1) `rm` 전에 끝난 까닭을 남긴다: 종료 코드·signal·살아 있던 시간·빈 줄을 뺀 마지막 5줄(줄마다 200자) — **충족**. 시험 1에서 `read`가 `rm`보다 먼저 불리는 것까지 본다.
- (2) 30초 안에 끝나면 횟수를 파일에 세고, 쉬는 시간을 10초에서 두 배씩 늘린다(상한 600초). 첫 번째와 10번째에 알리고, 오래 돈 뒤에는 횟수를 지운다 — **충족**(시험 1·2·3).
- (3) 「already running」으로 끝나도 자연히 물러난다 — **충족**(시험 1의 화면 내용, 실제 hc 재현). Claude 풀의 「No accounts configured.」 메시지는 빈 줄을 빼면 5줄이고 다른 풀은 4줄이라, 첫 줄까지 마지막 5줄 안에 들어온다(`src/index.js:1656-1673`).
- 지킬 성질: 살아 있는 터미널 넘겨받기(시험 5), 코어 `error`이면 띄우지 않기(시험 6), `env -i`(시험 1에서 `runs`를 본다) — **지킴**.
- 원본은 한 곳: INSTALL-ALL §4가 `~/src/teamproxy/scripts/…`를 깐다. §1이 `~/src`에 clone하니 경로가 맞는다. update.js가 찾는 이름 `teamproxy-hc-server <pool>`은 그대로다.
- 시험 훅 `TEAMPROXY_HC_SLEEP`은 환경 변수 하나다(지시대로).

## 운영 상태 넷
- ① 깔리는 순간 쌓여 있는 상태 — **확인함**. 처음 깔 때는 `.spins` 파일이 없어 0부터 센다. 남아 있는 끝난 `<풀>-proxy`는 시작 고리의 `finished) reap`이 로그를 남기고 지운다. 살아 있는 터미널은 넘겨받는다(시험 5). 돌고 있는 옛 감독 셸은 파일을 새 inode로 바꾸면(macOS `install`은 대상을 먼저 unlink한다) 옛 내용으로 끝까지 돈다. 같은 inode에 덮어쓰는 배포(`cat >`, `rsync --inplace`)를 하면 도는 sh가 새 파일의 엉뚱한 위치를 읽는다. 지휘가 배포할 때 볼 점이고, 이 diff의 결함은 아니다.
- ② 같은 길이 두 번째 돌 때 — **확인함**(시험 1·2가 연달아 돌리고, 실제 hc로 두 번 돌렸다). 다만 횟수가 묵는 경우가 있다 → 낮음 1.
- ③ 순서가 반대일 때 — **지적**(낮음 2·3). 쉬는 동안에는 「launchd 작업은 살아 있는데 터미널도 서버도 없는」 상태가 최대 10분 이어진다. 다른 레인은 이 상태를 가정하지 않았다.
- ④ 외부 동작 가정 — **확인함(근거)**. 이 기계의 실제 hc 코어로 `hc get --json`을 찍었다. 압축 JSON이고 `"exit_code":7,"finished_ms":…,"created_ms":…,"signal":null`이 있어 `field()`의 정규식과 맞는다. 끝난 터미널에서도 `hc read`가 화면을 돌려준다(빈 줄과 공백 줄 포함 → grep으로 거른다). 참고로 `hc read`는 읽는 쪽이 일찍 닫으면 broken pipe로 panic한다. 스크립트는 `tail`이 끝까지 읽으므로 해당하지 않는다.

## 지적

### 낮음 1 — 묵은 헛돎 횟수: 오래 돈 끝을 감독이 보지 못하면 횟수가 남는다
- 위치: `scripts/teamproxy-hc-server:67-80`
- 무엇이 틀렸나: 횟수는 「오래 돈 터미널의 끝을 이 스크립트가 reap할 때」만 지워진다. 오래 도는 도중에 감독이 죽으면(재부팅, `launchctl bootout`·`kickstart -k`) 횟수는 그대로 남는다. 재부팅에서는 코어가 새로 떠서 터미널이 absent이니, 다음 감독은 reap할 것이 없다. 예: 헛돎 5번 → 계정을 고쳐 정상으로 며칠 돎 → 재부팅. 그 뒤 첫 시작이 어떤 까닭으로든 한 번 빨리 끝나면 10초가 아니라 320초를 쉰다. 시험이 덮지 않는다.
- 근거: 코드 읽기. `rm -f "$SPINS"`는 `LIFE ≥ 30`이거나 LIFE를 모를 때만 돈다. 시험 2가 보듯 `.spins`에 9가 있으면 첫 헛돎부터 600초다.
- 영향: 상한 10분 안에서 한 번 더 오래 쉴 뿐이다. `kickstart -k`로 끊을 수 있다. 재부팅 직후 첫 시작이 헛도는 일도 드물다.
- 고치는 방향: 횟수 파일이 「그 판의 쉬는 시간 + FAST + 여유」보다 오래 묵었으면 0으로 본다. 예: `find "$SPINS" -mmin +15`가 걸리면 무시한다. 고치면 시험 하나를 더한다.

### 낮음 2 — update.js의 복원과 쉬는 시간이 겹친다 (범위 밖 파일, 알림)
- 위치: `src/update.js:491-504`(`restartMethod`), `:268-281`(`restartAndVerify`, 120초). 원인 쪽은 `scripts/teamproxy-hc-server:77`.
- 무엇이 틀렸나: 잘못된 판을 깔아 새 서버가 바로 죽으면 감독은 10→20→40→80초로 물러난다. update가 되돌린 판을 다시 띄우려고 `hc kill <풀>-proxy`를 부를 때는 쉬는 중이라 터미널이 없다. 그러면 kill이 실패해 「되돌린 판도 확인 실패 … 손으로 확인하세요」(restore_failed)로 끝날 수 있다. 실제 기동도 쉬는 시간만큼(대략 160초 무렵까지) 늦어진다. 옛 스크립트에서도 10초 틈에 같은 일이 날 수 있었지만, 틈이 넓어졌다.
- 근거: 코드 읽기(update.js 시각 계산). 실행으로 재현하지는 않았다.
- 고치는 방향: update 쪽 레인이 「launchd 작업이 살아 있고 터미널이 없다」를 쉬는 중으로 보고, `launchctl kickstart -k gui/<uid>/<라벨>`로 쉬는 시간을 끊고 바로 띄운다. 이 레인 파일은 고칠 것이 없다.

### 낮음 3 — tp-fix-lifecycle 레인이 「감독 틈」을 pid `-`로만 본다 (교차 레인, 지휘 전달)
- 위치: `refs/park/tp-fix-lifecycle`(f1bcced)의 `test/lifecycle-supervisor.test.js`. 시험 「run during the launchd gap waits for the supervisor …」가 틈을 `launchctl list`의 pid `-`로 흉내 낸다.
- 무엇이 틀렸나: 이 스크립트에서는 틈이 「작업 pid는 살아 있음(sh가 sleep 중), 터미널 없음, 듣는 서버 없음」으로 최대 600초 이어질 수 있다. lifecycle 구현이 이 상태를 「감독을 기다린다」로 다루면 `run`이 최대 10분 걸린다. 「감독 밖에서 띄운다」로 다루면 그 서버 때문에 감독이 다시 헛돌아 물러나기가 커진다. 그 서버가 사라진 뒤에는 최대 10분 동안 풀이 빈다.
- 근거: 두 레인의 코드와 시험을 읽어 맞대 봤다. lifecycle 레인은 아직 「준비(실패 시험)」 커밋까지만 있다.
- 고치는 방향: lifecycle 레인 지시문에 이 상태를 더한다. 감독이 있으면 `kickstart -k`로 쉬는 시간을 끊고 띄우게 하거나, 기다리는 시간에 상한을 둔다. 시험 하나도 더한다. 이 레인은 고칠 것이 없다.

## 확인했지만 지적하지 않은 것
- `field()`의 탐욕스러운 `.*`: 실제 JSON에서 `exit_code`·`created_ms`·`finished_ms`·`signal`은 한 번씩만 나온다(`labels`는 `{}`).
- 횟수 파일 내용이 깨진 경우: 비어 있으면 `$(( + 1))` → 1이다. 스크립트만 쓰는 파일이라 다른 값은 생기지 않는다.
- `cut -c1-200`: launchd 환경(LANG 없음)에서는 바이트로 잘려 한글 끝 글자가 깨질 수 있다. 로그 모양만의 문제다.
- 화면 마지막 5줄이 로그에 남는 것: 로컬 `~/Library/Logs` 파일이다. 서버 종료 문구에는 토큰이 없다(계정 이름은 남을 수 있다).
- CLAUDE.md: 스크립트 동작을 적은 문장이 없어(update.js 절의 이름만 있음) 고칠 문장이 없다.
