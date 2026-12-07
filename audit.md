# 감사 atpo6vj-k0c9rk — df159ef74559ac1a9413d3722824a41de1e1df42

판정: 높음 0 · 중간 0 · 낮음 0. 원격 클라이언트 `teamclaude status` 표가 괄호 이름과 «쓸 수 있는 계정 먼저»로 바뀌고, 로컬 표·`--json`·계정 고르기는 그대로다.

커밋은 `origin/main` 위 하나(`fix(remote): client status table shows bracketed names and usable accounts first`). diff는 `src/hud/render.js`, `src/remote-client.js`, `test/remote-client.test.js` 세 파일, +33/−7.

## 지시문과 맞는지

1. 이름 칸은 새 함수 없이 `displayAccountName`을 쓴다. `#`는 `a.n` 그대로다.
2. 순서는 `displayOrder`다. `displayBucket`이 로컬의 `enabled`/`disabled`/`usable`/`status`에 더해 원격 `state`를 읽는다. `off`는 꺼짐, `limit`·`wait`·`cool`·`error` 또는 `usable === false`는 가운데, 나머지는 위다. `order`가 계정마다 정수이면 묶음 안은 `order` 다음 `n`이다.
3. `resolveAccount`, 수동 표시(`manualAccount.name === a.name`, 원래 이름), `--json` 본문은 안 바뀌었다. `status`·`accounts` 글 표와 enable/disable/use 뒤에 다시 그리는 표만 같은 함수라 같이 바뀐다.
4. 시험 `formatRemoteStatus: bracketed labels as names, usable accounts above limited ones whatever their order`가 라벨 섞임·한도가 order 앞인 장면을 고정한다. 기존 `one row per account`는 꺼진 계정이 맨 뒤로 가도록 기대만 바꿨다.

## 자체 점검

`tp-remote-status-bracket-c.precheck.md`는 사실과 맞다. CodeGraph에서 `render.js`의 `displayBucket` 호출자는 `displayOrder` 하나고, `formatRemoteStatus` 호출자는 `clientCommand`(331·363·399행)와 시험뿐이다. `src/hud/herdr-mods/src/pools.ts`의 `displayBucket`은 따로이고 `http://127.0.0.1:${port}/teamclaude/status`만 읽는다(436행). 로컬 `getStatus` 계정 객체에는 `state`가 없다.

## 확인한 동작

고치기 전 `origin/main`의 `formatRemoteStatus`를 임시 폴더(`/tmp/audit-remote-status.vb5ohh`, 의존은 빈 stub)에서 같은 계정 여섯으로 돌렸다. 결과는 한도가 위이고 이름이 통째다.

```
["3","lt-3 [car]","한도"], ["2","lt-2 [kimron]","한도"], ["*","1","lt-1 [cine]"], …
```

새 기대(`*` `[cine]` → `spare` → `[car]` → `[kimron]` → `plain` → `[off]`)와 다르며, 그 단언은 실패했다.

이 커밋으로 사용자 실측과 같은 세 줄을 그리면 아래다. `(수동)`은 화면 이름 `[cine]`가 아니라 원래 이름 `lt-1 [cine]`와 비교해서 붙는다.

```
*  1  [cine]    대기(수동)  27%   12%    -      자동
   3  [car]     한도        99%   0%     -      자동
   2  [kimron]  한도        99%   0%     -      자동
```

같은 함수로 가장자리도 확인했다. `back`·`ready`가 위, `usable === false`인 `busy`와 `cool`·`error`가 가운데(`order` 순), `state === 'off'`(enabled가 true여도)와 `enabled === false`가 맨 아래다. `state`가 없는 로컬 모양은 예전과 같이 쓸 수 있음 → 못 씀 → 꺼짐이다. `order`가 아예 없으면 묶음 안은 받은 순서다. `buildTeamproxyStatus`는 설정 순서(= `n` 오름차순)로 내보내므로, 전원 `order`가 없거나 전원 정수이면 옛 «order 다음 n»과 같다. 일부 계정만 `order`가 있는 응답은 `displayOrder`가 받은 순서를 유지한다. 지금 `getStatus`는 모든 계정에 정수 `order`를 넣어서 운영 경로는 아니다. 지시문이 두 벌 대신 이 함수를 쓰라고 한 규칙이다.

`src/remote.js` `buildTeamproxyStatus`(136–158행)가 시험이 쓰는 칸 `n`·`name`·`enabled`·`active`·`order`·`state`·`usable`을 만든다. `accountState` 값 `off`/`error`/`wait`/`cool`/`busy`/`limit`/`back`/`ready`는 표의 `STATE`와 묶음 조건에 있다. 원격 풀 기계에 실제로 조회하지는 않았다. 이 맥은 클라이언트 모드가 아니고, 생산자가 이 저장소 안에 있다.

## 운영 장면

① 쌓인 옛 응답: `order`가 없는 `STATUS` 고정(사용 중·대기·꺼짐)은 꺼짐이 맨 뒤다. 시험 `one row per account`가 통과했다. `state`/`usable`이 없고 `enabled`만 있는 계정은 예전 묶음과 같다.
② 두 번째: `formatRemoteStatus`는 입력을 바꾸지 않고 파일을 남기지 않는다. 다시 그려도 같은 표다. `resolveAccount`는 받은 배열(설정 순서)을 그대로 본다.
③ 순서가 반대: 한도 계정의 `order`가 1·2이고 쓸 수 있는 계정이 3·6이어도 쓸 수 있는 쪽이 위다. 새 시험이 통과했다.
④ 바깥 서비스: `/teamproxy/status` 칸은 위 생산자 코드로 대조했다. 시험 대역만 믿은 것은 아니다.

로컬 발자국: `test/fixtures/footer-golden`의 `state`는 `subscription.state`뿐이라 계정 `state`가 아니다. golden 92쪽 렌더는 바이트가 같다. `fromRemote`는 `state`를 빼고 `usable`/`status`로 바꾼 뒤 같은 `displayOrder`를 쓴다. 클라이언트 모드 상태 줄과 이 글 표는 지금 생산자 기준으로 같은 묶음이다.

## 시험

Node 26.13.0에서 범위 시험은 통과했다. 먼저 돌린 Node 22.23.4(`/Users/hyeongsukim/.local/bin/node`)에서는 이 변경과 무관한 7건이 실패했다(설치 스크립트의 Node 26 거부, 가짜 CLI가 안 뜸, 서버가 포트를 못 잡음). 같은 7건을 Node 26으로 다시 돌리면 8건 모두 통과(이름 패턴에 Windows cmd 시험이 하나 더 걸려 8이다).

통과한 것(Node 26, 그리고 표 시험은 Node 22에서도 통과):

- `formatRemoteStatus` 세 시험, `resolveAccount`, `client mode status --json`, `client mode use`
- `displayOrder`·`displayAccountName`·golden 바이트 비교·`fromRemote` 매핑
- `priority-order-truth`의 «screens built from the config-ordered arrays»(그 함대는 전원 한도 아래라 선택 순서와 표시 순서가 같음)
- 풀별 열 머리(claude/codex/agy/grok)

전체 `.claude/herdr-verify.sh`는 감사 규칙대로 돌리지 않았다. 레인이 자체 점검에 통과를 적어 두었다. 띄운 `node --test`와 옛 코드 탐색은 끝났고, 남은 pid는 없다.

```hc-findings
```
