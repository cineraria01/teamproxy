# teamclaude · teamcodex · teamagy · teamgrok · teambuild 하단 줄

2026-10-10부터 프록시 포크 `cineraria01/teamproxy`의 `src/hud/`에 들어 있습니다(옛 `cineraria01/teamcodex`, 그 전 `tcodex` 저장소를 합침).
프록시 설치본마다 함께 들어가므로 따로 설치하지 않습니다. Claude Code 상태줄은 같은 포크의 [`statusline/`](../../statusline/README.md)입니다.

| 파일 | 하는 일 | 언어 |
|---|---|---|
| `src/hud/footer.js` | 하단 줄 본체: 2초마다 `GET /teamclaude/status`를 읽어 그리고, 키로 계정을 바꿈, 자기 창 높이를 맞춤 | Node |
| `src/hud/render.js` | 다섯 풀의 표 그리기 한 벌(Claude 상태줄도 이것을 씀), 상태 읽기, 상태줄 명령 규칙 | Node |
| `src/hud/pool-statusline.js` | 하단 줄이 없을 때 Codex·agy·grok·cursor-agent 자기 상태 줄에 같은 표(아래 「Herdr 밖: CLI 상태 줄의 계정 표」) | Node |
| `src/hud/launcher.py` | CLI 실행, Herdr 분할 창 열기, 신호 넘기기 | Python(3단계에서 옮길 예정) |
| `src/hud/codex_login.py` | Codex 브라우저 콜백 붙여넣기 로그인 | Python |

### 하단 줄에서 바로 계정 바꾸기 (2026-11-29)

사용자 요청 「하단에 보이는 상태바 … 에서도 바로 내가 전환하고 싶으면 전환 되면 좋겠는데」. 하단 창을 눌러 초점을 준 뒤 키를 누르고,
다시 CLI 창을 누릅니다. 하단 줄은 상태를 들고 있지 않고 프록시의 이미 있는 명령만 부릅니다(`<풀> use|enable|disable|reload`, 폰 화면과
같은 길). 설정 파일을 직접 고치지 않습니다.

**수동 전환과 자동 복귀**(2026-11-29 사용자 「순서는 지금대로 Wk 에 따라서 자동 처리 되는게 맞고 … 그 자리 그 위치에서 그냥 사용만 하게
하는 스위칭 기능」): Enter는 순서(순번 → 주간 리셋 빠른 순)를 **바꾸지 않고** 고른 계정을 「지금 쓰는 계정」으로만 합니다. 줄 순서도 `#`
배지도 그대로이고, 그 줄 끝에 `manual` 꼬리표가 붙습니다. 설정 파일은 한 글자도 바뀌지 않습니다(실행 중 상태, 프록시를 다시 띄워도 그
계정이 쓸 수 있으면 남음). 고른 계정이 한도·잠시 막힘·용량 대기·꺼짐·오류·삭제로 못 쓰게 되거나 `0`을 누르면 자동 순서로 돌아갑니다.
순번을 손으로 정하는 길은 따로 남습니다: 서버 TUI `o`, `<풀> priority`.

| 키 | 하는 일 | 부르는 API |
|---|---|---|
| ↑/↓ (k/j) | 커서 옮기기(처음 누르면 지금 쓰는 계정에서 시작) | — |
| Enter, 숫자 1~9 | 커서 계정·그 번호 계정을 지금 쓰기(순서 그대로, `<풀> use <n>`) | `POST /teamproxy/accounts/<n>/use {"name":…}` |
| 0 | 수동 선택을 풀고 자동 순서로(커서 없이) | `POST /teamproxy/use/auto` |
| e | 켜기 / 끄기(끄기는 `e`를 한 번 더) | `… /enable`, `… /disable` |
| R | 사용량 다시 재기 | `POST /teamproxy/reload` |
| Esc | 커서·안내 줄 숨기기(다른 키를 누르면 다시 보임) | — |

- 「이 계정 쓰기」는 같은 세션의 **다음 요청부터** 그 계정으로 갑니다(처리 중인 요청은 원래 계정에서 끝남). 재평가 시각이 지나도 그대로입니다.
  agy·grok·cursor는 계정에 대화 상태가 있어 **새 대화부터** 그 계정입니다. 그 계정의 동시 요청 한도가 차서 넘친 요청, 그 계정이 못 받는
  한 모델의 요청은 그때만 다른 계정으로 가고 수동 선택은 풀리지 않습니다. 수동 선택이 없을 때 `0`은 「이미 자동 순서입니다」 한 줄.
- 화면에 `limit`으로 보이는 계정(관리자가 방금 초기화했지만 프록시가 아직 모르는 경우)에 Enter는 프록시가 **그 계정 하나를 먼저 다시 재고**
  (탐침 1회) 쓸 수 있으면 전환, 아니면 까닭과 리셋까지 남은 시간을 「(방금 다시 쟀음)」과 함께 한 줄로 보입니다. 꺼짐·오류·잠시 막힘·용량
  대기 계정은 재지 않고 까닭만 보입니다(프록시에 보내지 않음).
- 결과 줄(✓ 성공·✗ 오류)은 안내 줄 자리에 10초 보입니다. 표 아래 한 줄만 늘어납니다.
- 커서는 계정 **이름**에 붙고, 보낼 번호는 키를 누른 순간 상태를 다시 읽어 찾습니다. 본문의 `name`과 그 번호의 계정이 다르면 프록시가
  `409 account_changed`로 거절하고(그 확인이 있는 판), 하단 줄은 「계정 목록이 바뀌었습니다 — 다시 고르세요」를 보입니다.
- `127.0.0.1`만 부르고 리다이렉트를 따라가지 않으며 환경 변수 프록시를 쓰지 않습니다. 프록시 키는 설정 파일에서 읽기만 하고 화면에
  내지 않습니다. 계정 이름의 제어 문자는 `?`로 보입니다. 원격 풀 클라이언트 모드(`teamclaude remote use`)에는 하단 줄이 없습니다.
- 커서는 계정 이름 칸을 반전(SGR 7)해 보입니다(모양 문자 `▸`는 CJK 터미널에서 두 칸이 될 수 있어 쓰지 않음).

Codex CLI를 실행하면서 하단에 여러 계정의 사용률과 선택 상태를 보여주는 터미널 실행기입니다.
계정 전환은 외부 TeamCodex 프록시가 담당합니다. 하단에는 구독 기간 종료일과 D-day도 표시합니다.

![teamcodex terminal preview](../assets/terminal-preview.svg)

실제 터미널 캡처를 SVG로 옮긴 미리보기입니다. 작업 경로는 `~/project`로 치환했습니다.

Claude 상태줄([`statusline/`](../../statusline/README.md))의 표시 방식을
[TeamCodex](https://github.com/sangrokjung/teamclaude)용으로 옮긴 상태줄입니다(2026-11-29부터 키로 계정을 바꿀 수 있음 — 위 절).

```text
TeamCodex | 2 accounts | switch 98% | > selected, * busy
  FLEET      x2       avg   5h [    -     ] 7d [ 34% 5d5h ]
> 1.codex-1  pro      ready 5h [    -     ] 7d [ 69% 5d5h ] End [ 09/14 D-3  ]
  2.codex-2  pro      ready 5h [    -     ] 7d [ 0% 6d23h ] End [ 10/08 D-27 ]
Cache last: 98.9% | 148,864/150,566 in | new 1,702
```

예시는 사용률이며 잔여량이 아닙니다. 시간은 쿼터 초기화까지 남은 시간입니다.
컬러 터미널에서는 사용률에 따라 막대가 초록·노랑·빨강으로 채워집니다.
계정 행은 Claude 상태바처럼 짙은 회색과 밝은 회색 배경을 번갈아 사용합니다.

`Cache last`는 해당 teamcodex 창의 가장 최근 요청에서 캐시로 읽은 입력 비율과
캐시/전체 입력 토큰, 비캐시 입력(`new`)을 표시합니다. 응답 사용량이 기록되면
2초마다 갱신하며, 요청 진행 중에는 직전 수치를 유지합니다. 구독 한도 절감률은 아닙니다.
해당 CLI 프로세스가 연 대화 로그만 읽으며 다른 창과 서브에이전트는 제외합니다.
대화 안에서 재로그인이나 별도 Codex 명령이 실행돼도 원래 대화의 사용량을 표시합니다.
첫 요청 전처럼 세션 로그나 사용량 기록이 아직 없으면 `waiting for usage`를 표시합니다.
대화를 하나로 식별할 수 없거나 로그 읽기·사용량 검증에 실패하면 `unavailable`을 표시합니다.
이 표시는 `lsof`와 `ps`가 필요하며, 실행기 없이 `footer.js`만 띄우면(`--parent-pid` 없음) 나타나지 않습니다.

### teamclaude (Claude 풀)

`teamclaude`와 `claude` 함수(계정 선택기)도 같은 실행기를 씁니다(래퍼가 `launcher.py --claude`로 부름, 2026-10-10).
인자 없이 또는 Claude 옵션만 주면 Claude Code 아래에 계정 줄이 붙습니다. 줄은 Claude Code 상태줄
([`statusline/`](../../statusline/README.md))과 같은 함수(`src/hud/render.js` `claudeRows`)가 그리는 같은 표이고 2초마다 갱신합니다.
하단 줄 안에서 뜬 Claude Code에는 `TEAMCLAUDE_HUD=1`이 붙어, Claude 안의 상태줄은 표를 숨기고 모델 줄만 보입니다.
인쇄 모드(`-p`·`--print`)·`--version`, 터미널이 아닌 실행은 하단 줄 없이 바로 가고, Claude 하위 명령은 `teamclaude -- mcp list`
(`claude mcp list`)처럼 하단 줄 없이 실행됩니다. `claude N`은 N번 계정에 고정하고 하단 줄에도 그 계정에 `>`가 붙습니다.
같은 셀렉터가 `codex`·`grok`·`agy`·`cursor`·`cursor-agent`도 같은 규칙으로 `teamcodex`·`teamgrok`·`teamagy`·`teambuild`에
넘깁니다(2026-11-13, 그 풀 래퍼가 있는 기계에서만). 인자 없음·옵션은 하단 줄, 첫 낱말은 `teamX -- …`이고, 하위 명령에는
grok·agy·cursor는 하단 줄이 없고 Codex는 래퍼가 `--`를 실행기로 보내 붙습니다(아래 「명령은 `teamcodex` 하나」).
`update`·`login`·`logout`은 진짜 CLI(`cursor`는 `cursor-agent`)로 가고, `cursor agent`(옵션만)는 `cursor`와 같습니다.
맨 `agent`도 `cursor-agent`와 똑같이 Cursor 풀(`teambuild`)로 갑니다(2026-12-03: grok 1.0.100 설치기가 PATH 앞쪽
`~/.grok/bin/agent`에 grok 링크를 만들어, 맨 `agent`가 풀 없이 grok을 띄웠다). 함수라 대화형 셸에서만 먹고, 스크립트 안의
`agent`는 PATH에서 먼저 찾은 것을 씁니다. 옛 이름 래퍼 `teamcursor`만 있는 기계(아직 옮기지 않음)에서는 그쪽으로 넘깁니다.
Herdr `+` 메뉴의 Codex·Grok·Antigravity·Cursor(`cursor-agent`)도 이 함수를 거쳐 하단 줄이 붙습니다.
- 같은 이름의 기존 함수·별칭은 이 함수로 바뀝니다. 다만 PATH에 Cursor 편집기의 `cursor`(cursor-agent 설치기의
  `~/.local/bin/cursor` 말고)가 있으면 `cursor`는 편집기 그대로 두고 `cursor-agent`만 넘깁니다.
  이 판정은 셀렉터를 source할 때 한 번만 하니, rc에서 셀렉터 source 줄은 PATH 설정 뒤에 둡니다.
- `-h`·`--help`는 `claude --help`처럼 풀 도움말이 나옵니다. CLI 자체 도움말은 `codex help`처럼 하위 명령으로 봅니다.
- 에이전트(Claude Code 등)의 Bash 도구가 부르는 `codex`도 이 함수를 타서 teamcodex의 제한이 그대로 걸립니다
  (`resume --last`·`--all` 거부, `exec` 뒤 `-c`는 종료 2 — 아래 「에이전트·스크립트에서 쓰기」).
- `sh`·`bash --posix`는 이름에 `-`가 든 함수를 못 만들어 거기서는 `cursor-agent`만 그대로입니다.

```text
     FLEET         x5 pooled  Ses    2% 9m     Wk   51% 4h9m   Fbl      -
> 2. lt-2             active  Ses   10% 4h9m   Wk    60% 3d    Fbl      -
  1. lt-1             active  Ses   0% 1h29m   Wk   0% 6d23h   Fbl      -
```

빈 칸은 그리지 않습니다(2026-11-29). 어느 줄에도 보여 줄 값이 없는 칸은 빼고, 값이 없는 줄만 있으면 그 자리를 빈칸으로 두어
세로 줄을 맞춥니다.

- `Ses`(5시간 창): 프록시가 「이 계정엔 5시간 창이 없다」고 말한 계정(`sessionWindowStated: false`)은 빈칸, 모든 계정이
  그렇다면 FLEET 줄과 계정 줄 모두에서 칸을 뺍니다(예전에는 `Ses none`). Claude 로그인 계정은 지금 살아 있는 5시간 값이 있을 때만
  `true`이고, 창이 끝났거나 아직 재지 않았으면 `false`입니다(쉬는 창 0%는 `true`, 2026-12-23). FLEET의 `Ses`는 창이 있는 계정들의
  평균입니다. 원격 풀 클라이언트 모드(`teamclaude remote use`)에서는 원격 `/teamproxy/status`의 계정 칸 `fiveHourWindow`(`status --json`과
  같은 뜻: `false` 없음·`true` 있음, 다른 풀과 API 키 계정은 `null`)로 같은 규칙이 먹습니다. 그 칸이 없는 옛 풀을 읽으면 모르는 것으로
  쳐 `-`를 그립니다.
- `End`(종료·갱신일): 날짜를 아는 계정이 하나도 없으면 칸을 빼고, 섞이면 모르는 계정 자리는 빈칸입니다(예전에는 `-`).
- 요금제 칸: 폭이 실제로 그리는 글(요금제 이름, FLEET의 `x6`·`x3 +1 off`) 가운데 가장 넓은 것에 맞습니다. 둘 다 없으면 칸이 없습니다.
- `Wk`·`Fbl`은 늘 그립니다. 거기의 `-`는 「아직 안 쟀다」는 뜻이고 몇 분 안에 숫자로 바뀝니다.

프록시가 숫자를 30분(재측정 기준 `quotaMaxAgeMs`의 2배) 넘게 갱신하지 못한 계정은 막대가 회색으로 바래고(값은 그대로 보임)
줄 끝에 `2h ago`처럼 경과 시간이 붙습니다(2026-11-10). 다른 기기에서 쓴 사용량이 빠졌을 수 있다는 뜻입니다. 켜져 있고 오류가
없는 계정(2026-11-29부터 한도·쉼 계정 포함 — 다시 재기가 계속 실패하면 오래된 `limit` 98% 대신 나이가 보임)만 이렇게 보이고,
꺼짐·오류 계정은 원래 색 그대로입니다.

`>`는 풀의 주 계정(대부분의 요청이 가는 곳)입니다. 주 계정이 못 받는 모델(그 계정에 허용되지 않은 모델, 그 계정의 Fable 주간 창
소진)의 요청은 프록시가 그 요청만 다른 계정으로 보냅니다. 그때 주 계정 줄 끝에 `no mythos-5.2`(Fable 창이면 `no Fbl`),
그 요청이 실제로 가는 계정 줄 끝에 `mythos-5.2 here`가 붙습니다(2026-11-29). 받을 계정이 하나도 없으면 `no mythos-5.2 (no account)`입니다.
값은 프록시 상태의 `modelRoutes`(`/teamclaude/status`·`/teamproxy/status`·`status --json`)에서 옵니다. 칸이 좁으면 줄 끝인
이 꼬리표부터 잘립니다.

### 풀 명령 공통 `--yolo`

`teamclaude --yolo`·`claude --yolo`·`teamcodex --yolo`·`teamagy --yolo`는 승인 없이 실행합니다(2026-10-10 사용자 요청 "--yolo 로 하자 3개모두").
실행기가 Claude Code·agy에는 `--dangerously-skip-permissions`, Codex에는 `--dangerously-bypass-approvals-and-sandbox`로 바꿔 넘깁니다.
`teamgrok --yolo`는 grok의 `--always-approve`가 됩니다(2026-10-15). `teambuild --yolo`는 cursor-agent의 `--yolo` 그대로입니다(2026-10-24).
인쇄 모드(`teamagy --yolo -p …`)에도 적용됩니다. 옛 tmux 하단 줄의 `--keep-alive`는 2026-11-13부터 받아서 버립니다(hc 터미널은 늘 떼어도 남음).

2026-10-31부터 승인 없는 실행이 기본입니다(사용자 요청 "teamproxy 모드는 기본 yolo"). `<풀> run`(`src/index.js`)이 위 플래그를 맨 앞에 붙이므로
하단 줄 실행, `teamclaude -- PROMPT`, `teamcodex run -- exec …`, 인쇄·비터미널 실행이 모두 같습니다. 명시한 플래그는 한 번만 넘어갑니다.
승인·권한·샌드박스 모드를 직접 주면 붙이지 않습니다: Claude `--permission-mode`·`--allow-dangerously-skip-permissions`,
Codex `-s`·`-a`·`--approve-for-me`·`--yolo`·`-c approval_policy=…`·`-c sandbox_mode=…`, agy `--mode`·`--sandbox`, grok `--permission-mode`·`--sandbox`,
cursor-agent `-f`·`--force`·`--mode`·`--plan`·`--sandbox`. Claude 하위 명령(`teamclaude -- mcp list`)과 관리 명령(`status`·`server` 등)은 그대로입니다.
Claude 자동 재개(`autoResumeClaude`)가 다시 띄우는 세션에는 붙이지 않습니다(안전 거부 뒤 권한을 올리지 않는 기존 설계).
모델·추론은 처음 실행의 `--model`·`--effort`(설정 `launchModel`로 붙은 값 포함)를 그대로 이어 붙입니다(2026-11-10). Claude Code는
`--resume`만으로는 추론을 되살리지 않아 모델별 저장값으로 돌아가고, 첫 답이 오기 전에 끊긴 세션은 모델도 기본값(`settings.json` `model`)으로 엽니다.

### Claude 대화 세션은 추론 xhigh

`teamclaude`로 띄운 Claude Code 대화 세션에는 `--effort`가 없으면 실행기가 `--effort xhigh`를 더합니다. 실행기는 `--model`을 붙이지 않습니다. 모델은 `~/.claude/settings.json`의 `model`과, `--model`이 없을 때 `teamclaude run`이 붙이는 `~/.config/teamclaude.json`의 `launchModel`이 정하므로 기본 모델을 바꿀 때는 둘을 같게 둡니다. `CLAUDE_CODE_EFFORT_LEVEL`은 서브에이전트까지 덮어써서 쓰지 않고 실행기가 맡습니다. `--effort max` 같은 값을 주면 그대로 두며, 인쇄 모드와 `--` 하위 명령에는 더하지 않습니다.

### Herdr 안에서는 그 터미널에서 바로 (2026-11-02)

Herdr 터미널(`HC_TERMINAL_ID`가 있음) 안에서 다섯 명령의 CLI는 그 터미널에서 바로 돌고, 하단 줄은
그 아래 Herdr 분할 창(`herdr-app do pane.split`, `node footer.js --pool <풀> --parent-pid <실행기> --pane-file <파일>`)으로 붙은 뒤 초점을
CLI로 돌려줍니다. CLI가 끝나거나 창이 닫히거나 실행기가 신호를 받으면 하단 줄 창도 닫습니다(신호는 작업 프로세스 그룹 전체로 넘겨 `run`
감독자 아래의 진짜 CLI까지 끝냅니다). 실행기가 SIGKILL·OOM으로 죽어 닫지 못하면 하단 줄이 `--parent-pid`가 사라진 것을 1초 안에 보고
자기 창에 `pane.close`를 보내고 pane 파일을 지운 뒤 끝납니다(2026-11-29, 전에는 빈 CLI 창 아래 하단 줄이 남았음). 프로그램이 끝난
pane을 Herdr가 스스로 닫는지에 기대지 않습니다.

높이(2026-11-29): 실행기는 설정의 계정 수로 어림한 첫 크기(`layout.resize`, 60 px + 한 줄 20 px) 한 번만 보내고, 그 뒤로는 하단 줄이
그릴 줄 수와 자기 터미널이 실제로 가진 행 수(TIOCGWINSZ)를 견주어 다르면 자기 창(실행기가 `--pane-file`에 적어 준 pane id)을 맞춥니다.
처음은 공식대로, 그다음은 실제로 받은 행 수로 한 줄 높이를 다시 재서 보내고, 같은 크기에 네 번까지 시도합니다. 프록시가 늦게 뜨거나
계정 수가 바뀌어 표가 늘고 줄어도 따라갑니다. 전에는 실행기가 띄울 때 hc가 늦게 알려 주는 rows를 읽어 짐작으로 한 번 맞추었고
(네 차례 고친 자리), 프록시가 꺼진 채 띄우면 Claude는 1줄로 굳고 다른 풀은 하단 줄이 아예 없었습니다.
tmux 안에서는 CLI가 Herdr에 보내는 상태 질의(OSC 7501)가 막혀 Herdr가 작업 중·질문 대기·끝남을 보지 못했기 때문입니다(사용자
결정 "순정이 가장 좋은데", "tmux 없이 하단에 바로 나오면 좋긴 하겠다"). 그 터미널의 프로그램이 실행기와 같은 tty에 있지 않거나(물려받은
ID), 창이 `어림한 표 줄 수 + 10`행보다 낮거나, `node`·`herdr-app`·`hc`가 없거나 pane이 없으면(배경 `hc run`) 하단 줄 없이 CLI만 띄우고 이유를
한 줄 찍습니다(없는 프로그램 이름을 적음). 다만 `herdr-app`이 없는 기계(Herdr 코어만 둔 리눅스 서버)의 Claude는 그 줄 없이
조용히 뜹니다. `TEAMCLAUDE_HUD`가 없으니 Claude Code 상태줄이 계정 표를 직접 그려 잃는 것이 없기 때문입니다(2026-11-11).
Herdr 경로는 물려받은 `TEAMCLAUDE_HUD`를 늘 지우고, 하단 줄을 붙인 CLI에 1을 넣습니다(2026-11-29부터 다섯 풀 모두, 전에는 Claude만). Codex 하단 줄은
`--parent-pid`의 실행기 아래 Codex CLI의 `Cache last` 줄을 함께 그립니다. `claude N`의 고정 번호는 `--pin N`으로 넘어가 하단 줄에도 `>`가
그 계정에 붙습니다.

### tmux 하단 줄 제거 (2026-11-13)

사용자 요청 "Teamproxy 에 tmux 도 제거하자"로 `hc`가 없는 기계용 tmux 하단 줄(소켓 `<풀>-hud`, `src/hud/tmux.conf`, Shift+Enter 매핑,
`--keep-alive`, 표 줄 수에 맞춰 칸 높이 바꾸기)을 지웠습니다. `hc`나 `herdr-app`이 없으면 하단 줄 없이 CLI만 뜨고 없는 프로그램 이름을 한 줄 찍습니다
(Claude는 상태줄이 계정 표를 그리니 조용히). 실행 순서는 Herdr 터미널 안이면 위 분할 창, 밖이고 `hc`가 있으면 아래 새 hc 터미널,
`hc`도 없으면 CLI만입니다.

### Herdr core 밖에서는 새 hc 터미널로 (2026-11-02)

모든 기계에서 tmux를 지우면서(사용자 요청 "다른곳들도 모두 tmux 은 종료 제거하고 허더 코어로 옮겨"), 다섯 명령을 hc 밖(일반 SSH·터미널)에서
인자 없이 대화형으로 실행하면 `hc run --bg --no-parent --name <cli>-<8자리> --cwd <현재 폴더>`로 **새 Herdr core 터미널**을 만들고
실행기를 같은 인자로 그 안에서 다시 띄운 뒤 `hc attach`로 지금 터미널을 붙입니다. 그 안에서는 위 Herdr 경로를 탑니다(창이 없는
배경 터미널이라 하단 줄 없이 CLI만, 이유 한 줄. 위 예외대로 `herdr-app` 없는 기계의 Claude는 조용히). `Ctrl+\`로 떼면 계속 돌고
`hc attach <주소>` 안내가 나오며, CLI가 끝나면 그 종료 코드를 돌려주고 터미널을 지웁니다(0이 아니면 마지막 20줄을 먼저 보여 줌).
새 터미널은 core의 환경을 받으므로 `PATH`와 `CODEX_HOME`·`TC_ACCT`·`TEAMCLAUDE_STATUSLINE_INDEX`만 넘기고,
`TEAMPROXY_HUD_HC_STARTED=1`을 붙여 그 안의 실행이 터미널을 또 만들지 않게 합니다.
`-p`·`--version` 같은 한 번 실행, `--` 하위 명령, 터미널 밖 실행은 예전처럼 바로 `<명령> run -- …`입니다. 다만 teamcodex의
`--` 하위 명령(`teamcodex -- resume <ID>`)은 하단 줄이 붙는 대화형 실행으로 갑니다(실행기가 Codex만 `--` 뒤에도 하단 줄을 둠).

### Herdr 밖: CLI 상태 줄의 계정 표 (2026-11-29)

사용자 요청 「허더가 아닌 터미널이나 직접 사용되는곳에선 바로 이어 붙여서 보이겐 안되나?」 → 「Omc 와 같은 방식 처럼」, 「노드로」.
하단 줄 창이 없을 때(배경 hc 터미널, `hc` 없는 기계, 래퍼 없이 친 `<풀> run`) Codex·agy·grok·cursor-agent가 **자기 상태 줄**에 같은 계정
표를 그립니다. Claude Code 상태줄과 같은 방식이고 그리는 것은 `src/hud/pool-statusline.js` 하나입니다(표는 `render.js` `fitPool`).
하단 줄이 붙은 실행에는 `TEAMCLAUDE_HUD=1`이 들어가 상태 줄은 표를 빼고, 프록시가 꺼져 있으면 아무것도 그리지 않습니다.

| CLI | 넣는 길 | 줄·폭 | 다시 그림 |
|---|---|---|---|
| Codex(0.172.0 이상) | `teamcodex run`이 띄울 때 `-c`로 상태 줄 제공자(MCP)를 붙임, 이번 실행만 | 3줄: 모델·Fast·남은 문맥 + FLEET, 그 아래 계정 압축, 색 없음. 폭은 띄울 때 터미널 열 − 2 | 약 1초마다 읽고, 상태는 2초마다 미리 읽어 둠 |
| agy | `teamagy run`이 `--settings`로 붙임(agy가 저장하지 않음), agy 기본 줄은 위에 남음 | 20줄, `terminal_width` | 사건 때만(쉬는 동안은 그대로) |
| grok | 사용자 `$GROK_HOME/config.toml`(기본 `~/.grok`)의 `[ui.status_line]`에 한 번 설치 | 5줄 — 다 들어가면 하단 줄 표 그대로, 아니면 압축, `COLUMNS` | 상태가 바뀔 때 + 새로 만든 절이면 `refresh_interval = 10`초 |
| cursor-agent | 사용자 `cli-config.json`(`CURSOR_CONFIG_DIR` → `$XDG_CONFIG_HOME/cursor` → `~/.cursor`)의 `statusLine`에 한 번 설치 | 20줄, `render_width_chars` | 사건 때만(주기 갱신 없음) |

압축 모양(줄이 모자랄 때): `TeamGrok 6 | FLEET RL 34%` 다음 줄부터 `>5.lt-5 RL- | *1.lt-1 RL26 | 3.lt-3 limit RL99 | … +2`.
`>`(지금 계정)·`*`(요청 중)·`manual`은 하단 줄과 같은 뜻이고, 못 넣은 계정 수가 끝의 `+N`입니다. 실제 codex 0.172.0 화면(폭 200):

```text
› Ask Codex to do anything

  GPT-6.2-Sol | TeamCodex 6 | FLEET 5h 67% 7d 52%
  >5.lt-5 5h- 7d2 | *1.lt-1 5h26 7d16 | 6.lt-6-long-ac cool 5h75 7d92 | 3.lt-3 limit 5h99 7d98 | 4.lt-4 error 5h- 7d- | 2.lt-2 off 5h- 7d50
```

- **넣는 조건**: 대화 화면을 여는 실행만(인쇄 모드·`--version`·하위 명령은 하단 줄과 같은 규칙으로 뺌, Codex는 `resume`·`fork`는 넣음).
  Codex는 `codex --version`이 0.172.0 이상일 때만(더 옛 판은 MCP 서버를 그냥 도구로 띄움), 사용자가 `tui.status_line_provider`를 `-c`나
  `config.toml`에 따로 두면 넣지 않습니다. agy는 사용자가 `--settings`를 주면 넣지 않습니다.
- **grok·cursor-agent 설치**: 띄울 때 옵션이 없어 사용자 설정 파일에 한 번 씁니다(하단 줄 아래 실행에서도 씀, 그때는 명령이 스스로 표를 뺌).
  쓰기 전에 `<파일>.bak-teamproxy-<시각>` 백업, 바꾸는 것은 grok은 그 절의 `command` 줄 하나와, 절에 `type`이 없으면 그 아래
  `type = "command"` 한 줄(grok은 `type` 없는 절을 버림 — 이 줄 없이 넣은 옛 설치도 다음 `teamgrok run`에 이 한 줄만 받음, 사용자가 적은
  `type`은 그대로)(절이 없으면 절을 새로 붙임), cursor는
  `statusLine`의 `command` 글자 하나(없으면 그 항목 하나)뿐이고 나머지 바이트는 그대로, 0600으로 임시 파일 + 이름 바꾸기. 원래 있던 상태 줄
  명령은 풀 설정 옆 `<풀 설정>.statusline.json`에 적어 두고 우리 표 **앞에** 같은 stdin으로 먼저 부릅니다(1초 넘으면 버림).
  grok 그 절에 `type`·`command`·`refresh_interval` 밖의 키가 있거나 다른 꼴로 적혀 있으면 손대지 않고 한 줄 알립니다. cursor는 파일이 아직 없으면
  (cursor-agent가 처음 뜰 때 만듦) 다음 실행으로 미룹니다. 한 번 넣은 뒤 사용자가 지우거나 바꾸면 **다시 넣지 않습니다**.
- 명령은 늘 종료 코드 0, 1.5초 안(상태 읽기 1초). Codex 제공자는 모르는 메서드(-32601) 말고는 오류를 돌려주지 않습니다(읽기는
  프록시가 꺼져도·입력이 이상해도 늘 성공 — 오류 한 번이면 Codex가 그 세션의 상태 줄을 멈춤).
- grok·cursor-agent에 넣은 명령은 사용자 설정에 남아 `teamgrok`·`teambuild`를 거치지 않은 맨 `grok`·`cursor-agent`도 부릅니다.
  표는 그 세션의 주소(`GROK_CLI_CHAT_PROXY_BASE_URL`·`CURSOR_API_ENDPOINT`, `<풀> run`이 넣음)가 이 풀의 로컬 포트일 때만 그리고,
  아니면 원래 상태 줄만 나옵니다. 명령에 적는 node는 PATH의 `node`입니다(Node를 올려도 경로가 그대로, `<풀> update`와 같은 규칙,
  상대 경로인 PATH 항목은 보지 않음).
  설정 파일이 링크면 링크는 두고 가리키는 파일을 고칩니다. 설치하지 못한 까닭은 같은 까닭이면 한 번만 알립니다. Codex 0.172.0의 상태 스냅샷에는 추론 강도가 없어 표시하지 못합니다(칸이 생기면 읽음).
- 하지 않는 것: 상태 줄에서 계정 전환 키, Codex 상태 줄의 색, agy·cursor 쉬는 동안 갱신, 깔린 상태 줄을 지우는 명령. 지우려면 백업에서
  되돌리거나 그 줄을 지우면 됩니다(다시 넣지 않음).

### teamagy (Antigravity agy 풀)

`teamagy`도 같은 실행기를 씁니다(래퍼가 `launcher.py --agy`로 부름). 인자 없이 또는 agy 옵션만 주면 agy 화면 아래에
계정 줄이 붙습니다. 5h·7d 막대는 Gemini 그룹, `3p`는 Claude/GPT 그룹에서 더 찬 창(5h·주간 중)입니다.
agy에는 구독 종료일이 없어 `End` 칸과 `Cache last` 줄이 없습니다. 인쇄 모드(`-p`·`--print`·`--prompt`)와
터미널이 아닌 실행은 하단 줄 없이 `teamagy run -- …`으로 바로 넘어가고, agy 하위 명령은 `teamagy -- models`처럼
`--` 뒤에 두면 하단 줄 없이 실행됩니다.

```text
TeamAgy | 1 accounts | switch 98% | 5h 7d Gemini, 3p Claude/GPT | > selected, * busy
> 1.pro-1          -       ready      5h [   20% 10m   ] 7d [      -      ] 3p [   60% 1d0h  ]
```

### teamgrok (xAI Grok 풀, 2026-10-15)

`teamgrok`도 같은 실행기를 씁니다(래퍼가 `launcher.py --grok`로 부름). 막대는 하나(`RL`)로, 응답 헤더
`x-ratelimit-{limit,remaining}-{requests,tokens}`에서 요청·토큰 중 더 찬 쪽입니다(초기화 시각은 모름). 플랜 칸은 구독 등급
(`SuperGrokPro` 등)이고 `End` 칸은 없습니다. 인쇄·버전 옵션(`-p`·`--single`·`--prompt-file`·`--prompt-json`·`-v`·`--version`)과
하위 명령 `agent`·`models`·`version`, 터미널이 아닌 실행은 하단 줄 없이 `teamgrok run -- …`으로 바로 넘어갑니다.

```text
TeamGrok | 1 accounts | switch 98% | RL rate limit | > selected, * busy
> 1.grok-1         SuperGr ready      RL [    1%       ]
```

### teambuild (Cursor 풀, 2026-10-24)

`teambuild`도 같은 실행기를 씁니다(래퍼가 `launcher.py --cursor`로 부름). 막대는 하나(`Use`)로, 이번 결제 주기의 포함 사용량
(`GetCurrentPeriodUsage`의 지출/한도와 Auto·API 사용률 중 가장 찬 값)이고 초기화 시각은 주기 끝입니다. 플랜 칸은 요금제(`Ultra` 등),
`End` 칸은 없습니다. 인쇄·버전 옵션(`-p`·`--print`·`--list-models`·`-v`·`--version`)과 설정·관리 하위 명령(`status`·`models`·`mcp`·
`login`·`logout`·`about` 등), 터미널이 아닌 실행은 하단 줄 없이 `teambuild run -- …`으로 바로 넘어갑니다. 대화 명령(`agent`·`ls`·
`resume`)은 하단 줄이 붙습니다. 줄바꿈은 Ctrl+J(cursor-agent가 어느 터미널에서나 줄바꿈으로 읽는 키)입니다.

```text
TeamBuild | 1 accounts | switch 98% | Use included usage | > selected, * busy
> 1.cursor-1      Ultra   ready      Use [   0% 23d1h  ]
```

## 사용

### OmO Native 연결

`omo-ai`와 두 프록시가 설치·로그인되어 있다면 다음 명령으로 연결합니다.

```sh
python3 scripts/configure_omo.py
omo
```

기본 모델은 `teamclaude/claude-opus-5-5`이며 `/model`에서 `teamcodex/gpt-6-astra`도
선택할 수 있습니다. 로그인·계정 전환은 기존 프록시가 관리합니다. OMO에는 계정 토큰을
복사하지 않고 요청할 때 프록시 설정의 접속 키를 읽습니다. 기존 OMO 로그인은 보존하며,
모델 선택 범위는 두 프록시로 제한하고 OMO 자체 모델 폴백은 끕니다.

설정은 `~/.omo/agent/models.json`과 `settings.json`에 적용하며 기존 파일은 백업합니다.
실행 중인 OMO는 재시작하세요. 기본 설치 경로는 Bun 전역 설치이며 다른 위치라면
`--senpi-dir /path/to/@code-yeongyu/senpi`를 지정합니다. Node.js와 Python 3가 필요합니다.

TeamClaude의 구독 인증 요청에는 일반 API 키 요청과 다른 헤더·시스템 메시지·도구 형식이
필요합니다. 스크립트의 `sk-ant-oat-teamclaude-proxy`는 Senpi의 OAuth 요청 형식을 선택하는
식별값이며 실제 토큰이 아닙니다. 실제 Authorization은 프록시 접속 키로 덮어씁니다.
이 호환 처리는 OmO 5.0.0 / Senpi 2026.9.26에서 검증했으며 엔진 업데이트 후 재검증이
필요합니다. TeamCodex는 `/codex` Responses 경로와 해당 요청 제약을 사용합니다.

### Codex CLI 설치

macOS의 기존 실행기와 Linux의 로그인·상시 서비스를 검증했습니다. Python 3.9 이상과 공식 Codex CLI가 필요하며, Codex 실행 화면에는 실행 중인 TeamCodex가 필요합니다.
설치기는 TeamCodex가 없으면 포크 `cineraria01/teamproxy`(브랜치 `main`)의 최신 커밋을 별도 경로에 함께 설치합니다. Node.js/npm과 Git이 필요하며, 하단 줄에는 Herdr core(`hc`)가 필요합니다(없으면 CLI만 뜹니다). 자세한 안내는 [설치 및 계정 등록](SETUP.md)을 참고하세요.

```sh
git clone https://github.com/cineraria01/teamproxy.git
cd teamproxy
python3 scripts/install.py       # 없는 경우 TeamCodex(프록시 + 실행기) 설치
# Linux에서 프록시를 상시 실행하려면:
python3 scripts/install.py --service  # 사용자 systemd 서비스 + 로그인 종료 후 유지
teamcodex login --name codex-1
teamcodex login --name codex-2      # 추가할 계정마다 반복
node ~/.local/share/teamcodex-global/lib/node_modules/teamcodex/src/hud/footer.js --pool codex --once   # 현재 상태 한 번 표시(--once 없이: 2초마다 + 키, --pool agy: teamagy)
teamcodex                        # Codex와 계정 상태줄을 같은 화면에 표시
teamcodex -- resume SESSION_ID          # 지정한 기존 대화 재개
```

`teamcodex login`은 hc나 실행 중인 프록시 없이 사용할 수 있습니다. 출력된 인증 링크를
브라우저에서 열고 로그인하세요. 다른 계정은 시크릿 창을 사용하면 편합니다.
원격 서버에서 마지막 `localhost` 페이지가 열리지 않으면 주소창의
`http://localhost:1455/auth/callback?...` 전체를 **로그인 중인 터미널에 붙여넣고 Enter**를 누릅니다.
입력은 화면에 표시되지 않으며, 현재 로그인과 일치하는 로컬 주소만 전달합니다.
주소를 다른 사람에게 전달하거나 채팅에 붙여넣을 필요가 없습니다. 로컬 브라우저가 직접
콜백에 연결하면 자동으로 완료되고, `Ctrl-C`는 로그인 프로세스까지 정리합니다.
`teamcodex login --device-auth`도 사용할 수 있습니다.

Linux의 `--service`는 `teamcodex.service`를 활성화하고 `Restart=always`로 재시작합니다.
설치 시 `loginctl enable-linger`가 거절되면 출력된 관리자 명령을 실행해야 로그아웃 뒤에도
유지됩니다. 상태는 `systemctl --user status teamcodex`, 로그는
`journalctl --user -u teamcodex -f`로 확인합니다. 서비스는 수동 `teamcodex server`와
동시에 실행하지 마세요. macOS 자동 시작은 [launchd 안내](SETUP.md#3-macos-로그인-시-자동-시작-선택)를 따릅니다.
자동 시작을 설정하지 않은 경우 별도 터미널에서 `teamcodex server`를 켜두세요.

`~/.local/bin`이 PATH에 있어야 합니다. 인자 없는 `teamcodex`는 현재 폴더에서 `teamcodex run`을
실행합니다. Herdr 터미널 안이면 그 아래 분할 창에, 밖이면 위 "Herdr core 밖에서는" 절대로 새 hc 터미널에서 돌며, 기존 Codex·Claude
설정 파일을 수정하지 않습니다. hc 터미널은 `Ctrl+\`로 떼어도 계속 돌고 `hc attach <주소>`로 다시 붙습니다. 저장된 대화는
`teamcodex -- resume SESSION_ID`로 재개할 수 있습니다.

Codex 인수는 그대로 전달됩니다. 예: `teamcodex -m MODEL`,
`teamcodex --dangerously-bypass-approvals-and-sandbox`. 마지막 옵션은 승인 확인과 샌드박스를
해제합니다. 실행기가 기본으로 추가하지 않으며, 생략 시 기존 Codex 설정을 따릅니다.

Codex를 종료하면 하단 줄 창도 닫힙니다. 창 폭은 상관없습니다(좁으면 계정 줄의 오른쪽이 잘립니다). 높이가 어림한 표 줄 수 + 10행보다
낮으면 하단 줄 없이 CLI만 띄웁니다.

### 명령은 `teamcodex` 하나 (2026-10-10)

예전의 `tcodex` 명령은 `teamcodex`로 합쳤습니다. 래퍼가 첫 인수를 보고 나눕니다.

- 인수 없음, Codex 옵션(`-`로 시작), 터미널에서 친 `login` → 상태줄 실행기
- 그 밖의 명령(`run`, `server`, `status`, `resume` …)과 `-h`/`--help` → 프록시
- Codex 하위 명령을 상태줄과 함께 쓰려면 `--` 뒤에 둡니다. 예: `teamcodex -- resume SESSION_ID`

설치기는 새로 만드는 래퍼에 이 분기를 넣고, 분기가 있으면 옛 `~/.local/bin/tcodex`·`teamcodex-statusline` 링크와
`~/.local/share/teamcodex-statusline` 사본을 지웁니다.
이미 쓰던 `teamcodex` 래퍼를 그대로 두는 경우에는 `exec` 줄보다 앞에 다음을 넣으세요(경로는 설치 위치).

```sh
LAUNCHER="$HOME/.local/share/teamcodex-global/lib/node_modules/teamcodex/src/hud/launcher.py"
case "${1-}" in
  -h|--help) ;;
  ''|-*) exec python3 "$LAUNCHER" "$@" ;;
  login) if [ -t 0 ]; then exec python3 "$LAUNCHER" "$@"; fi ;;
esac
```

`login`은 터미널에서 칠 때만 실행기로 갑니다. 실행기는 입력을 닫은 채 `teamcodex login`을
부르므로 다시 실행기로 돌아오지 않습니다.

### 에이전트·스크립트에서 쓰기 (`teamcodex run -- exec`)

화면 없이 한 번 실행하고 결과만 받는 경우(에이전트·스크립트)는 인자 없는 `teamcodex` 대신
`teamcodex run -- exec`를 씁니다. 평범한 `codex exec`는 프록시를 거치지 않아 401이 납니다.

```sh
teamcodex run -- -c model_reasoning_effort=high \
  exec --ignore-user-config -m gpt-6-astra -s read-only -C /path/to/git-repo -o out.md - < prompt.md
```

- **`-c` 설정은 반드시 `exec` 앞에 둡니다.** 추론 단계(`model_reasoning_effort`)나 MCP 서버처럼
  `-c`로 주는 설정이 모두 해당합니다.
  - TeamCodex는 요청을 프록시로 보내는 설정(`-c model_provider="teamcodex_proxy"` 등)을 사용자 인수
    맨 앞에 붙입니다.
  - `exec` 뒤에 `-c`를 하나라도 주면 Codex가 그 앞 설정을 버리고 로컬 로그인으로 직접 나갑니다.
    그러면 `Reconnecting... 5/5` 뒤에 `workspace routing discovery unauthorized (401)`로 끝납니다.
  - 래퍼(`teamcodex`)는 이 순서를 만나면 실행하지 않고 고칠 방법을 알려 줍니다(종료 코드 2).
  - 2026-10-07 실측: `exec … -c model_reasoning_effort=max`는 401로 실패했고,
    `run -- -c model_reasoning_effort=max exec …`는 정상 응답했습니다.
- `-c`가 없으면(추론 단계 기본값) 이 문제가 생기지 않습니다.
- `-C`에는 git 저장소를 줍니다. 저장소가 아니면 `--skip-git-repo-check`를 더합니다.
- 로그의 `Failed to refresh token … refresh token was already used`·`refresh_token_reused`는 로컬
  `~/.codex` 로그인 쪽 잡음입니다. 프록시가 풀 계정 토큰으로 바꿔 보내므로 응답에는 영향이 없고,
  `codex login`을 다시 할 필요도 없습니다.
- 모델 이름과 추론 단계 값은 모델 목록을 따릅니다. 예: `gpt-6.1-sol`, `gpt-6-astra`.
  추론 단계는 `low`·`medium`·`high`·`xhigh`·`ultra`·`max`입니다.

### Fast 모드 표시와 시작 기본값

`/fast`로 모드를 전환해도 입력창 아래에 상태가 보이지 않으면 Codex의
`tui.status_line` 목록에 `"fast-mode"`가 있는지 확인하세요. `/statusline`에서
해당 항목을 선택하거나, `~/.codex/config.toml`의 기존 `[tui]` 섹션을 수정합니다.
`CODEX_HOME`을 지정했다면 해당 디렉터리의 `config.toml`을 사용합니다.
기존 항목을 유지하면서 `"fast-mode"`만 추가하세요. 다음은 예시입니다.

```toml
[tui]
status_line = ["model-with-reasoning", "fast-mode", "git-branch", "context-remaining", "total-input-tokens", "total-output-tokens", "five-hour-limit", "weekly-limit"]
```

파일을 직접 수정했다면 `teamcodex`를 다시 실행하세요. Codex CLI 0.153.4에서
`gpt-6-astra medium · Fast on` 표시를 확인했습니다. 이 항목은 현재 모드 설정을
표시하며, 모드를 켜거나 서버의 실제 우선 처리를 검증하지 않습니다.
설치기는 개인 Codex 설정을 변경하지 않으므로 이 설정은 별도로 적용합니다.

Codex CLI 0.155.1에서는 인수 없는 `/fast`로 On/Off를 전환하며, 선택은 실행 중인
Codex가 사용하는 `config.toml`에 저장됩니다. 새 `teamcodex` 실행이 같은 설정 파일을 사용하면
Off도 유지됩니다. 파일에서 시작 기본값을 Off로 설정하려면 최상위 `service_tier`와
기존 `[features]`를 아래처럼 갱신하세요. 키나 섹션을 중복 추가하지 마세요.

```toml
service_tier = "default" # Fast off. 최상위: [tui] 등 다른 섹션보다 위

[features]
fast_mode = true
```

Fast on의 저장값은 `service_tier = "fast"`입니다. `fast_mode = true`는 Fast 선택 기능을
활성화하는 설정이므로, 이 값이 켜져 있어도 모드는 Off일 수 있습니다.

일반 터미널의 기본 경로는 `~/.codex/config.toml`입니다. Orca 등에서 `CODEX_HOME`을
지정한 실행은 별도 설정 파일을 사용하며 두 파일은 자동으로 동기화되지 않습니다.
Off로 바꿨는데 새 실행이 On이면, 모드를 바꾼 실행과 새 `teamcodex` 실행의 `CODEX_HOME`이
같은지 확인하고 새 실행이 읽는 설정의 `service_tier`를 확인하세요.

2026-09-20: Codex CLI 0.155.1에서 On → Off 전환 후 `default` 저장과 종료·재실행 시
Fast off 표시를 확인했습니다.

## 표시 의미

- `>`: 프록시가 선택한 계정. 해당 Codex 대화에 고정된 계정이라는 뜻은 아닙니다.
- `*` / `busy`: 현재 요청 처리 중. 여러 대화가 동시에 사용하면 여러 계정이 표시될 수 있습니다.
- `ready`, `off`, `wait`, `limit`, `error`: 사용 가능, 제외, 제한 대기, 쿼터/용량 제한, 인증 등 오류.
- `cool 8m`: 모델 용량 오류 뒤 냉각까지 남은 시간. 냉각 중인 계정에는 선택 표시 `>`를 붙이지 않습니다. `*`는 이미 진행 중인 요청이며 냉각 상태보다 우선하지 않습니다. `back`은 최근 정상 응답을 완료한 계정입니다.
- `End`: 프록시가 보고한 종료일을 우선하고, 없으면 같은 계정의 로컬 로그인 ID 토큰에 기록된 `chatgpt_subscription_active_until`을 표시합니다. OAuth 토큰 만료 시각은 쓰지 않습니다. 날짜는 현지 시간 기준이며 3일 이하 빨강·7일 이하 노랑·나머지 초록입니다. 시작일도 있으면 구독 기간 경과 비율만큼 막대를 채웁니다.
- 로그인 정보의 날짜는 실시간 결제 조회가 아닙니다. 토큰이 갱신돼도 이전 구독 날짜가 남을 수 있으므로, 그 날짜가 지나면 `check date`(현재 종료일 확인 필요)를 표시합니다. 기록된 해지 종료일이 지났을 때는 `past`, 날짜가 없으면 `-`입니다. 이 표시만으로 계정 사용 가능 여부를 판정하지 않습니다.
- `check date`가 나오면 `teamcodex reauth <계정 이름>`으로 재로그인할 수 있습니다. 새 로그인 정보의 구독 날짜는 다음 화면 갱신 때 반영됩니다. 매달 갱신일을 별도로 자동 조회하는 기능은 아닙니다.
- `subscription cancel --ends-on`으로 기록한 종료일은 마지막 사용 가능 날짜로 표시합니다. 내부에 저장된 다음 날 자정을 종료 날짜로 표시하지 않습니다.
- `5h`, `7d`: 프록시가 보고하는 세션·주간 사용률과 리셋 시간. 미보고 값은 `-`입니다.
- `FLEET avg`: 활성화되고 오류가 없는 계정 중 측정된 값의 단순 평균. 요금제별 용량 가중 합계가 아닙니다.
- 프록시가 고르는 차례(`/teamclaude/status`의 `order`, 1이 먼저)로 놓되 원래 계정 번호(설정 차례)는 유지합니다. `order`가 없는
  옛 프록시(2026-11-23 전)면 설정 차례 그대로 놓습니다. 표시만으로는 라우팅이 바뀌지 않고, 바꾸는 것은 키(Enter·숫자·`0`·`e`)를 눌렀을 때뿐입니다.

Codex가 제공하지 않는 Fable 쿼터는 표시하지 않습니다. 사용량 값은 TeamCodex의
관측 주기에 따르며, 화면의 2초 갱신이 OpenAI 쿼터를 새로 조회한다는 뜻은 아닙니다.
응답 오류 시 오래된 값을 현재 상태처럼 표시하지 않습니다.

## 연결 범위

Codex CLI의 기본 `tui.status_line`은 내장 항목만 지원합니다. 이 프로젝트는 공식 CLI를
수정하지 않고 하단 패널로 표시합니다. Orca의 그래픽 채팅 화면에 직접 삽입하는 기능은
없으며, Orca 안의 터미널에서는 `teamcodex`로 사용할 수 있습니다.

`~/.config/teamcodex.json`의 로컬 프록시 포트와 프록시 인증키를 읽고
`/teamclaude/status`를 조회합니다. 구독 날짜는 동일 설정 파일의 ID 토큰을 로컬에서
해석해 표시용 메타데이터만 사용합니다. OAuth 토큰은 전송하지 않으며 별도 캐시도 저장하지
않습니다. 환경 HTTP 프록시와 HTTP 리다이렉트를 사용하지 않습니다.

## 검증 / 제거

두 계정 사이에서 같은 CLI 프로세스의 대화가 유지되는 것을 수동 계정 제외로 확인했습니다.
실제 한도를 소진한 시험은 아니며, 429 자동 전환은 검증한 upstream의 모의 서버 테스트 범위입니다.
계정 전환 후 모든 도구 호출의 중복 실행 방지까지 보장하는 것은 아닙니다.
아래 검사는 계정 로그인이나 모델 호출 없이 렌더링, 로컬 HTTP 인증, 리다이렉트 거부,
설치 재실행 및 기존 명령 보존을 확인합니다.

```sh
node --test test/hud-*.test.js    # 하단 줄·상태줄 그리기(파이썬 시절 출력과 바이트까지 같은지), 키, 창 높이, 합격 기준 1~8
npm run test:hud                  # test/hud/*.py(가짜 hc·herdr-app으로 실행기·하단 줄 수명) + statusline/test_install.sh
```

기존 TeamCodex가 있으면 그대로 사용합니다(래퍼에 실행기 분기가 없으면 위 블록을 넣으라고 안내합니다).

실행기는 프록시 설치본 안(`…/node_modules/teamcodex/src/hud/`)에 있어 따로 지울 것이 없습니다.
TeamCodex 서버와 계정 설정은 별개입니다. Linux 자동 시작을 제거하려면 먼저
`systemctl --user disable --now teamcodex`를 실행하고 자신이 설치한
`~/.config/systemd/user/teamcodex.service`를 제거한 뒤 `systemctl --user daemon-reload`를 실행합니다. 설치 테스트는 `TEAMCODEX_HUD_PREFIX`로
별도 경로를 지정할 수 있습니다.

MIT([`src/hud/LICENSE`](../../src/hud/LICENSE)). 막대 표시 방식과 FLEET 설계는 Claude 상태줄(`statusline/`)에서 가져왔습니다.
