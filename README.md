<p align="center">
  <img src="docs/assets/teamcodex-hero.png" alt="여러 계정이 로컬 프록시 하나를 거쳐 CLI로 이어지는 그림" width="100%">
</p>

# teamproxy

Claude Code, Codex CLI, Antigravity CLI(`agy`), Grok Build CLI(`grok`), Cursor CLI(`cursor-agent`)를 각각 여러 계정 풀에 물리는 로컬 프록시 다섯 개다.
다섯 프록시는 한 저장소의 같은 코드로 돌고, 설정·포트·설치본·래퍼·서버는 풀마다 따로 둔다.
한 계정이 5시간·주간 한도에 가까워지면 다음 요청부터 다른 계정으로 넘긴다. CLI는 주소 하나에만 붙어 있으면 된다.

- 런타임 의존성 0(Node.js 26+ 내장 모듈만). 빌드 단계 없음.
- 다섯 명령 `teamclaude` · `teamcodex` · `teamagy` · `teamgrok` · `teambuild`. 인자 없이 치면 CLI 아래에 계정별 사용량 하단 줄이 붙는다.
  `teambuild`는 Cursor 풀이다(2026-12-03 Cursor가 Grok Build로 이름을 바꿔 `teamcursor`에서 개명, 옛 이름은 별칭으로 남음, 옮기기는
  `node scripts/rename-cursor-pool.mjs`). xAI SuperGrok 계정의 `teamgrok`과는 계정도 서버도 다른 풀이다.
- 서버는 launchd(macOS, Herdr core 터미널 안)나 systemd(Linux)가 띄우고, 대시보드는 `hc attach <풀>-proxy`로 본다.

> 자기 구독 계정만 넣는다. 한 좌석을 여러 사람이 나눠 쓰는 용도는 지원하지 않는다.
> 한도를 늘리거나 우회하지 않는다. 이미 낸 한도를 버리지 않고 쓰게 할 뿐이다.

## 목차

- [teamproxy란](#teamproxy란)
- [빠른 시작](#빠른-시작)
- [명령 쓰는 법](#명령-쓰는-법)
- [하단 줄과 Claude 상태줄](#하단-줄과-claude-상태줄)
- [풀별 위치](#풀별-위치)
- [계정 관리](#계정-관리)
- [서버 운영](#서버-운영)
- [동작 요약](#동작-요약)
- [문서](#문서)
- [개발과 검사](#개발과-검사)
- [원본과의 관계와 라이선스](#원본과의-관계와-라이선스)

## teamproxy란

| 풀 | 붙는 CLI | 계정 | 업스트림 | 쿼터 창 |
|---|---|---|---|---|
| teamclaude | Claude Code | Claude Max/Pro OAuth, API 키, 장기 토큰(`claude setup-token`) | Anthropic API | 5h · 7d · Fable 주간 |
| teamcodex | Codex CLI | ChatGPT OAuth(Codex) | ChatGPT Codex 백엔드 | 5h · 7d |
| teamagy | Antigravity CLI(`agy`) | Google AI Pro/Ultra | Cloud Code(agy용) | Gemini 그룹 5h·주간, Claude/GPT 그룹(`3p`) 5h·주간 |
| teamgrok | Grok Build CLI(`grok`), 다른 로컬 클라이언트(Selvi 앱) | xAI SuperGrok(OIDC 기기 코드 로그인) | `cli-chat-proxy.grok.com` | `x-ratelimit` 요청·토큰 사용률(초기화 시각 없음) |
| teambuild | Cursor CLI(`cursor-agent`) | Cursor(브라우저 로그인, 60일 세션 토큰) | `api2.cursor.sh`(API) · `agentn.global.api5.cursor.sh`(추론, h2c 양방향 스트림) | 결제 주기의 포함 사용량(표시만) |

진입점은 하나다. `src/index.js`가 명령을 나누고, `codex`·`agy`·`grok`·`cursor` 접두가 붙으면 그 풀로 돈다
(`node src/index.js codex …`, `node src/index.js agy …`, `node src/index.js grok …`, `node src/index.js cursor …`). `src/teamclaude.js`는 물려받은
`TEAMCLAUDE_PROVIDER`를 지운 뒤 `index.js`를 불러, 셸이나 launchd에 남은 값이 Claude 명령을 다른 풀로 끌고 가지 못하게 한다.
다섯 풀은 설정 파일·쿼터 상태·서버 상태 파일을 공유하지 않는다. agy·grok·cursor 풀은 `"provider"`가 자기 것이 아닌 설정을 읽지 않고,
다른 풀도 agy·grok·cursor 설정을 거부한다.

이 저장소에는 프록시 말고 두 가지가 더 있다.

- `src/hud/`: 하단 줄. `launcher.py`(CLI를 띄우고 그 아래 Herdr 분할 창에 하단 줄을 붙이는 실행기), `footer.js`(하단 줄 — 키로
  계정 맨 앞으로·켜기/끄기·다시 재기), `render.js`(표 그리기 한 벌, 상태줄도 씀), `pool-statusline.js`(하단 줄이 없을 때
  Codex·agy·grok·cursor-agent 자기 상태 줄에 같은 표), `codex_login.py`(Codex 브라우저 로그인).
  프록시 설치본에 함께 들어간다.
- `statusline/`: Claude Code 상태줄(Node)과 계정 선택기(`claude` 셸 함수). `statusline/install.sh`가 `~/.claude`에 설치한다.
  npm 패키지에는 들어가지 않는다.

## 빠른 시작

설치 절차의 정본은 [`docs/install/INSTALL-ALL.md`](docs/install/INSTALL-ALL.md)다. 다섯 풀, 래퍼, 계정 로그인,
운영 설정값, launchd, 상태줄까지 순서대로 들어 있다. 앱(셀비 등)이 동의를 받은 뒤 설치하는 비대화형 모드는
[`docs/install/APP-INSTALL.md`](docs/install/APP-INSTALL.md)다. 새 머신의 Claude Code나 Codex에게 이렇게 시키면 된다.

> https://raw.githubusercontent.com/cineraria01/teamproxy/main/docs/install/INSTALL-ALL.md 를 읽고 그 절차를 순서대로 수행해. 업스트림 저장소에서는 절대 설치하지 마.

손으로 할 때의 흐름은 이렇다(세부는 INSTALL-ALL의 각 절).

```sh
brew install node git python3             # macOS. node 26+, python 3.9+, claude·codex(·agy) CLI와 Herdr core(hc)는 미리 설치
git clone https://github.com/cineraria01/teamproxy.git ~/src/teamproxy
cd ~/src/teamproxy
python3 scripts/install.py                # Codex 풀 설치본 + ~/.local/bin/teamcodex  (INSTALL-ALL §1)
# teamclaude·teamagy 래퍼                  (§1-2, §1-3)
# 계정 로그인                               (§2)
# 운영 설정값                               (§3)
# launchd + hc 터미널로 상시 실행           (§4)
cd statusline && NO_PROBE=1 NO_RELOAD_PATCH=1 ./install.sh   # Claude 상태줄 (§5)
```

끝나면 확인한다.

```sh
teamclaude status; teamcodex status; teamagy status
teamclaude                                # Claude Code + 하단 줄
```

설치하지 말 것: 업스트림 `sangrokjung/teamclaude`·`jung-wan-kim/teamclaude`, npm `@karpeleslab/teamclaude`,
npm 레지스트리의 `teamcodex`. 이름은 같지만 이 포크의 수정이 없다. 다른 머신의 설정 파일(토큰 포함)도 복사해 오지 않는다.

## 명령 쓰는 법

다섯 래퍼는 첫 인자를 보고 같은 규칙으로 나눈다.

| 첫 인자 | 가는 곳 |
|---|---|
| 없음, 또는 `-`로 시작하는 옵션 | 그 CLI(Claude Code·Codex·agy·grok·cursor-agent)를 띄우고 아래에 하단 줄을 붙인다(Herdr 터미널 안이면 분할 창, 밖이면 새 hc 터미널). 옵션은 CLI에 그대로 넘긴다 |
| `--` | 뒤의 것은 CLI 하위 명령. 하단 줄 없이 실행한다. **teamcodex만 예외**: 래퍼가 `-`로 시작하는 첫 인자를 모두 실행기로 보내므로 `teamcodex -- resume <ID>`에도 하단 줄이 붙는다(터미널에서 친 `teamcodex login`도 실행기로 간다) |
| 그 밖의 낱말(`server`, `status`, `accounts`, `login`, `import`, `enable`, `disable`, `priority`, `reload`, `run`, `env`, `remove` …)과 `-h`/`--help` | 프록시 명령 |

하단 줄 없이 바로 실행하는 경우: 인쇄 모드(`-p`/`--print`, agy는 `--prompt`도, grok은 `--single`·`--prompt-file`·`--prompt-json`도, cursor-agent는 `--list-models`도)와 `--version`, 터미널이 아닌 실행,
높이가 계정 수 + 12줄보다 낮은 창. 폭이 좁은 창은 하단 줄 오른쪽이 잘린다.
Herdr 밖에서 띄우면 새 hc 터미널에서 돌고 지금 터미널이 거기에 붙는다. `Ctrl+\`로 떼도 계속 돌고 `hc attach <주소>`로 다시 붙는다.
`hc`가 없는 기계에서는 하단 줄 없이 CLI만 뜨고 그 이유를 한 줄 알린다(Claude는 상태줄이 계정 표를 그려 조용히 뜬다. 2026-11-13 tmux 하단 줄 제거). 옛 `--keep-alive`는 받아서 버린다.
`--yolo`를 주면 승인 없이 실행한다. 다섯 명령 모두 같은 낱말이고, 실행기가 각 CLI의 플래그로 바꿔 넘긴다
(Claude Code·agy `--dangerously-skip-permissions`, Codex `--dangerously-bypass-approvals-and-sandbox`, grok `--always-approve`, cursor-agent는 자기 `--yolo`).
2026-10-31부터는 `--yolo` 없이도 기본이다: `<풀> run`(하단 줄, `--` 경로, 인쇄·비터미널 실행 모두)이 같은 플래그를 맨 앞에 붙인다.
승인·권한·샌드박스 모드를 직접 주면(예: Claude `--permission-mode plan`, Codex `-s read-only`·`-c sandbox_mode=…`, agy·cursor-agent `--mode`, `--sandbox`) 붙이지 않고, Claude 하위 명령(`teamclaude -- mcp list`)도 그대로다.
Claude Code 대화 세션(하단 줄 경로)에는 `--effort`를 주지 않으면 `--effort xhigh`를 더한다(2026-11-10 사용자 결정, 2026-11-04~11-09에는 max). 모델은 더하지 않는다(`teamclaude run`이 설정의 `launchModel`을 붙인다). 인쇄 모드와 `--` 하위 명령에는 더하지 않는다.

```sh
# Claude
teamclaude                          # Claude Code + 하단 줄
teamclaude -c                       # Claude Code 옵션은 그대로 넘어간다
teamclaude --yolo                   # 승인 없이(기본값, 다섯 명령 공통)
teamclaude -p "이 저장소 요약"        # 인쇄 모드: 하단 줄 없이
teamclaude -- mcp list              # Claude Code 하위 명령
teamclaude status                   # 프록시 명령

# Codex
teamcodex                           # Codex + 하단 줄
teamcodex -- resume SESSION_ID      # 기존 대화 재개

# agy
teamagy                             # agy + 하단 줄
teamagy -p "Reply with exactly: OK" # 인쇄 모드
teamagy -- models                   # agy 하위 명령
eval "$(teamagy env)"               # 직접 띄운 agy를 프록시로(CLOUD_CODE_URL)

# grok
teamgrok                            # grok + 하단 줄
teamgrok -p "Reply with exactly: OK" # 인쇄 모드
teamgrok -- models                  # grok 하위 명령
eval "$(teamgrok env)"              # 직접 띄운 grok을 프록시로(GROK_CLI_CHAT_PROXY_BASE_URL)

# cursor-agent
teambuild                          # cursor-agent + 하단 줄
teambuild -p "Reply with exactly: OK" # 인쇄 모드
teambuild -- models                # cursor-agent 하위 명령
eval "$(teambuild env)"            # 직접 띄운 cursor-agent를 프록시로(CURSOR_API_ENDPOINT=http://localhost:<포트>)
curl -s http://127.0.0.1:3460/v1/models   # OpenAI 호환 주소(앱용, 아래 "cursor 풀")
```

프록시 명령 `run`은 서버가 없으면 띄운 뒤 CLI를 프록시에 물려 실행한다. `teamclaude run`은 `ANTHROPIC_BASE_URL`만 넣어
Claude Code를 구독 모드로 둔다. `teamcodex run`은 Codex에 프록시 provider 설정을 붙인다. `teamagy run`은 agy에
`CLOUD_CODE_URL`을 준다(agy는 한 번 로컬 로그인돼 있어야 한다). `teamgrok run`은 grok에
`GROK_CLI_CHAT_PROXY_BASE_URL=http://127.0.0.1:<포트>/v1`을 준다(grok도 한 번 로컬 로그인돼 있어야 한다, 어느 계정이든).
`teambuild run`은 cursor-agent에 `CURSOR_API_ENDPOINT=http://localhost:<포트>`를 준다. 주소는 꼭 `localhost`여야 한다 —
IP로 주면 cursor-agent가 추론을 Cursor로 바로 보낸다(cursor-agent도 한 번 로컬 로그인돼 있어야 한다, 어느 계정이든).

### 에이전트·스크립트에서 Codex 쓰기

화면 없이 한 번 돌리고 결과만 받을 때는 `teamcodex run -- exec`를 쓴다. 평범한 `codex exec`는 프록시를 거치지 않는다.

```sh
teamcodex run -- -c model_reasoning_effort=high \
  exec --ignore-user-config -m MODEL -s read-only -C /path/to/git-repo -o out.md - < prompt.md
```

`-c` 설정은 반드시 `exec` 앞에 둔다. `exec` 뒤의 `-c`는 프록시 설정을 지워 401로 끝나고, 래퍼가 그 순서를 종료 코드 2로 막는다.
자세한 내용은 [HUD.md의 에이전트·스크립트 절](docs/install/HUD.md#에이전트스크립트에서-쓰기-teamcodex-run----exec).

## 하단 줄과 Claude 상태줄

하단 줄은 CLI 화면 아래 Herdr 분할 창에서 자기 풀의 `GET /teamclaude/status`를 2초마다 읽어 계정 행을 그린다.
CLI는 Herdr 터미널에서 바로 돌아 Herdr가 작업 중·질문 대기·끝남을 보고, Shift+Enter·Esc도 CLI가 직접 받는다.
2026-11-13에 tmux 하단 줄(`<풀>-hud` 소켓, `src/hud/tmux.conf`)을 지웠다. `hc`가 없는 기계에서는 하단 줄 없이 CLI만 뜬다.
계정이 둘 이상이면 맨 위에 FLEET(평균) 행이 붙는다.

하단 줄 창이 없으면(Herdr 밖, 배경 hc 터미널) 2026-11-29부터 Codex(0.172.0 이상)·agy·grok·cursor-agent도 Claude처럼 **자기 상태 줄**에
같은 계정 표를 그린다(`src/hud/pool-statusline.js`). Codex·agy는 `<풀> run`이 띄울 때 이번 실행에만 붙이고, grok·cursor-agent는
대화형 `<풀> run` 때 사용자 설정 파일에 백업을 남기고 한 번 넣는다(원래 상태 줄은 이어 부름, 지우면 다시 넣지 않음). 줄이 모자란
Codex(3줄)·grok(5줄)은 압축 모양이다. 자세한 것은 [HUD](docs/install/HUD.md) 「Herdr 밖: CLI 상태 줄의 계정 표」.

| 풀 | 계정 행의 막대 |
|---|---|
| teamclaude | `Ses`(5h) · `Wk`(7d) · `Fbl`(Fable 주간) · `End`(다음 결제일 추정, 장기 토큰 계정은 `-`). Claude 상태줄이 그리는 표를 그대로 쓴다 |
| teamcodex | `5h` · `7d` · `End`, 맨 아래 `Cache last`(그 창의 최근 요청 캐시 비율) |
| teamagy | `5h` · `7d`(Gemini 그룹) · `3p`(Claude/GPT 그룹에서 더 찬 창) |
| teamgrok | `RL`(요청·토큰 중 더 찬 `x-ratelimit` 사용률), 플랜 칸은 구독 등급 |
| teambuild | `Use`(이번 결제 주기 포함 사용량, 초기화 = 주기 끝), 플랜 칸은 요금제(`Ultra` 등) |

Codex 하단 줄:

```text
TeamCodex | 2 accounts | switch 98% | > selected, * busy
  FLEET      x2       avg   5h [    -     ] 7d [ 34% 5d5h ]
> 1.codex-1  pro      ready 5h [    -     ] 7d [ 69% 5d5h ] End [ 09/14 D-3  ]
  2.codex-2  pro      ready 5h [    -     ] 7d [ 0% 6d23h ] End [ 10/08 D-27 ]
Cache last: 98.9% | 148,864/150,566 in | new 1,702
```

agy 하단 줄:

```text
TeamAgy | 1 accounts | switch 98% | 5h 7d Gemini, 3p Claude/GPT | > selected, * busy
> 1.pro-1          -       ready      5h [   20% 10m   ] 7d [      -      ] 3p [   60% 1d0h  ]
```

읽는 법:

- 숫자는 사용률이고 잔여량이 아니다. 뒤의 시간은 그 창이 초기화될 때까지 남은 시간이다. `-`는 프록시가 아직 보고하지 않은 값이다.
- `>` 선택된 계정, `*`/`busy` 요청 처리 중. 상태는 `ready`·`off`(제외)·`wait`·`limit`·`error`.
- 컬러 터미널에서는 막대가 사용률만큼 초록·노랑·빨강으로 찬다.
- Claude 풀: 프록시가 숫자를 30분(`quotaMaxAgeMs`의 2배) 넘게 갱신하지 못한 계정은 막대가 회색으로 바래고 줄 끝에 `2h ago`처럼
  경과 시간이 붙는다. 다른 기기의 사용분이 빠졌을 수 있다는 뜻이다. 지금 쓸 수 있는 계정만 이렇게 보이고, 한도 근처·쉼·꺼짐·오류
  계정은 원래 색 그대로다. `teamclaude status`와 대시보드도 같다.
- `End`는 날짜와 D-day. 3일 이하 빨강, 7일 이하 노랑.
- `FLEET avg`는 켜져 있고 오류가 없는 계정 중 측정된 값의 단순 평균이다.

표시 항목의 전체 의미, Codex `Cache last`·`End` 판정, OmO 연결은 [`docs/install/HUD.md`](docs/install/HUD.md)에 있다.

### Claude 상태줄과 `claude` 함수

`statusline/install.sh`는 `~/.claude`에 상태줄을 설치하고 `settings.json`의 `statusLine`에 등록한다.
셸 rc에는 계정 선택기인 `claude` 함수를 넣는다.

```sh
claude          # teamclaude와 같다: 하단 줄을 붙여 띄우고 계정은 자동 회전
claude 1        # 새 세션을 1번 계정에 고정
claude 2 -c     # 2번 계정에 고정해 최근 세션 이어 가기
```

번호는 상태줄·`teamclaude status` 줄 앞의 `N.`(설정 차례 `n`)이다. 줄은 선택 순서(`order`)로 정렬되므로, 순번을 준 풀에서는
맨 위 줄이 `3.`일 수 있고 그때 `claude 1`은 맨 위가 아니라 `1.` 계정에 고정한다. 하단 줄 안에서 돌 때 Claude 상태줄은 표를 숨기고
모델 줄만 보인다. 하단 줄 없이 돈 세션(인쇄 모드, 낮은 창 등)에서는 상태줄에 같은 계정 표가 나온다.

```text
Fable 5
     FLEET         x4      pooled  Ses [   7% 6m    ] Wk [ 11% 6h10m  ] Fbl [ 37% 6h10m  ]
  1. alice@exampl  Max 20x active  Ses [  0% 1h30m  ] Wk [ 14% 1d14h  ] Fbl [ 27% 1d14h  ]   D-8
> 2. bob@example.  Max 20x active  Ses [  27% 5m    ] Wk [  8% 6h10m  ] Fbl [ 15% 6h10m  ]  D-25
  3. carol@exampl  Max 20x active  Ses [  0% 3h40m  ] Wk [     -      ] Fbl [ 97% 2d16h  ]   D-9
```

설치 옵션, 자동 업데이트, 제거는 [`statusline/README.md`](statusline/README.md).

## 풀별 위치

| | teamclaude | teamcodex | teamagy | teamgrok | teambuild |
|---|---|---|---|---|---|
| 포트 | 3456 | 3457 | 3458 | 3459 | 3460 |
| 설정 | `~/.config/teamclaude.json` | `~/.config/teamcodex.json` | `~/.config/teamagy.json` | `~/.config/teamgrok.json` | `~/.config/teambuild.json` |
| 설치본 | `~/.local/share/teamclaude-global/lib/node_modules/teamcodex` | `~/.local/share/teamcodex-global/lib/node_modules/teamcodex` | `~/.local/share/teamagy-global/lib/node_modules/teamcodex` | `~/.local/share/teamgrok-global/lib/node_modules/teamcodex` | `~/.local/share/teamcursor-global/lib/node_modules/teamcodex`(옛 이름 그대로) |
| 래퍼 | `~/.local/bin/teamclaude` | `~/.local/bin/teamcodex` | `~/.local/bin/teamagy` | `~/.local/bin/teamgrok` | `~/.local/bin/teambuild` |
| 실행 | `src/teamclaude.js` | `src/index.js codex …` | `src/index.js agy …` | `src/index.js grok …` | `src/index.js cursor …` |
| 대시보드 | `hc attach teamclaude-proxy` | `hc attach teamcodex-proxy` | `hc attach teamagy-proxy` | `hc attach teamgrok-proxy` | `hc attach teambuild-proxy` |
| launchd(INSTALL-ALL §4) | `com.local.teamclaude` | `com.local.teamcodex` | `com.local.teamagy` | `com.local.teamgrok` | `com.local.teambuild` |

- 설치본을 풀마다 따로 두므로 한 풀을 갱신해도 다른 풀 코드는 그대로다. CLI는 자기 설치본에서 뜬 서버만 알아본다.
- 설정 파일 옆에 `<설정>.server.json`(supervisor pid·`workerPid`·포트), `<설정>.quota.json`(쿼터 스냅숏),
  `<설정>.events.log`(감독·워커의 활동 줄과 받은 신호·종료 코드, 5 MiB에서 `.1`로 한 벌 넘김)가 생긴다.
- 설치본의 판: `node <설치본>/src/index.js --version`(판과 커밋) 또는 `<설치본>/.teamproxy-commit`. 래퍼의 `--version`은 프록시가 아니라
  그 CLI(Claude Code 등)의 판을 보인다.
- 설정 파일은 토큰이 들어 있어 `0600`으로 쓴다. git에 넣지 않는다.

## 계정 관리

다섯 풀이 같은 명령을 쓴다. 서버가 떠 있지 않아도 로그인·가져오기는 된다.

| 명령 | 하는 일 |
|---|---|
| `login [--name 이름]` | 브라우저 로그인으로 계정 추가. Claude는 OAuth, Codex는 임시 `CODEX_HOME`에서 공식 로그인, agy는 Google 로그인(agy 자체 로그인은 그대로), grok은 xAI 기기 코드 로그인(이름 기본값 `grok-1`, `grok-2` …), cursor는 Cursor 브라우저 로그인(cursor-agent 자체 로그인은 그대로, `cursor-1` …) |
| `login --api` | (Claude) API 키 계정 추가 |
| `import [--name 이름]` | 이미 로그인된 CLI에서 가져오기. Claude Code 자격 증명, `~/.codex/auth.json`, agy 키체인(`--file`로 JSON), grok `~/.grok/auth.json`(refresh 토큰을 grok과 나눠 쓰게 되니 `login`을 권함), cursor-agent 키체인(`--file`로 JSON, 토큰을 나눠 쓰고 갱신이 없으니 `login`을 권함) |
| `accounts [-v]` | 설정된 계정 목록. `-v`는 토큰 만료 시각까지 |
| `status` | 실행 중인 서버의 계정·쿼터·오류 |
| `disable <이름>` / `enable <이름>` | 회전에서 빼기·되돌리기. 진행 중 요청은 마저 끝난다 |
| `priority <이름> <n\|top\|auto>` | 순서 고정(작을수록 먼저). 같은 값끼리는 자동 순서(주간 리셋 빠른 순)이고, 겹치면 결과에 「…과 같은 순번」 줄이 붙는다(`--json`은 `tiedWith`). `top`은 다른 모든 계정 앞(가장 작은 값 − 1), `auto`는 자동 순서로 돌린다 |
| `reload` | 모든 유휴 계정의 사용량을 지금 다시 재고 status를 보인다(대시보드 `R`). agy는 쿼터 요약을, grok은 구독 등급을, cursor는 사용량과 요금제를 다시 읽는다 |
| `remove <이름>` | 계정 삭제 |
| `reauth <이름>` | (Claude·Codex) 기존 계정 재인증. 돌아온 계정 ID가 맞을 때만 토큰을 바꾼다 |
| `subscription …` | Claude `<이름> <disabled\|ok>`, Codex `cancel\|clear`(해지 예정 기록) |

`enable`·`disable`·`priority`·`login`·`reauth`는 살아 있는 서버에 바로 반영된다.

풀별로 알아 둘 것:

- Claude: 2026-10-07부터 장기 토큰(`claude setup-token`)으로 넣는다. `teamclaude login`의 refresh 토큰은 약 한 달 만에
  끊긴다. 장기 토큰은 회전하지 않아 여러 머신에 같은 값을 넣어도 된다. 절차는 INSTALL-ALL §2-1과
  `scripts/claude-setup-tokens-apply.mjs`.
- Codex: 머신마다 따로 로그인한다(refresh 토큰이 회전하고 재사용을 감지해 서로를 로그아웃시킨다).
  계정을 지울 때는 `scripts/codex-remove-account.mjs`가 설정에서 빼고 그 refresh 토큰을 폐기한다.
- agy: agy를 한 번 로컬 로그인해 둔다. 토큰 갱신에 쓰는 OAuth 클라이언트는 저장소에 없고, 설치된 `agy` 바이너리에서 찾아
  검증한 뒤 설정에 캐시한다. 계정을 지워도 Google 권한은 취소하지 않는다.
- grok: grok을 한 번 로컬 로그인해 둔다(어느 계정이든). OAuth 클라이언트는 grok의 공개 클라이언트(비밀값 없음)라 코드에 있고
  `grokOAuthClientId`로 바꿀 수 있다. 같은 xAI 사용자(`userId`)를 다시 로그인하면 그 계정을 갱신한다. 계정을 지워도 권한은 취소하지 않는다.
- cursor: cursor-agent를 한 번 로컬 로그인해 둔다(어느 계정이든). Cursor 토큰은 60일짜리 세션 토큰이고 갱신 수단이 없다
  (cursor-agent도 만료되면 다시 로그인한다). `teambuild accounts`가 만료 시각을 보이고, 지나면 그 계정은 `refresh-failed`로
  빠지니 `teambuild login --name <같은 이름>`으로 다시 로그인한다. 같은 Cursor 사용자(`userId`)는 그 자리에서 갱신된다.
- 공통: 같은 계정을 한 풀에 두 번 로그인하지 않는다. 일시 오류에 재로그인하지 말고, 재인증은 `reauth`로 한다.

## 서버 운영

INSTALL-ALL §4대로 설치하면 launchd가 `~/.local/bin/teamproxy-hc-server <풀>`을 띄우고, 그 스크립트가 Herdr core 터미널 `<풀>-proxy` 안에서
`<풀> server`를 돌린다. 서버가 죽으면 launchd가 다시 띄운다(2026-11-13까지 쓰던 tmux 세션 `proxy`는 지웠다).

```sh
hc attach teamclaude-proxy                  # 대시보드. Ctrl+\로 분리(보기만: hc read teamclaude-proxy)
launchctl list | grep -E 'teamclaude|teamcodex|teamagy|teamgrok|teambuild'
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:3456/teamclaude/status
hc kill teamclaude-proxy                    # 재시작(launchd가 다시 띄운다)
```

<p align="center">
  <img src="docs/assets/teamcodex-dashboard.png" alt="데모 계정 세 개가 보이는 프록시 대시보드" width="100%">
</p>

대시보드 키:

| 키 | 동작 |
|---|---|
| `↑`/`↓` | 계정 선택 |
| `s` | 선택한 계정으로 전환 |
| `e` | 선택한 계정 켜기·끄기 |
| `o` | 순서 바꾸기: `↑`/`↓` 이동, `a` 전체 자동 순서로, `c` 이 계정만 순서 해제 |
| `a` / `d` | 계정 추가 / 삭제(`DELETE <계정 이름>`을 쳐야 지워진다) |
| `r` | 인증 오류 계정 재인증(`재인증 필요 [r]` 표시 행) |
| `R` | 설정에서 계정을 다시 읽고 유휴 계정 사용량을 다시 잰다 |
| `q` | 서버 종료(launchd가 다시 띄운다) |

재시작할 때 주의:

- 재시작하면 그 프록시를 거치던 진행 중 요청이 끊기고, Codex 쪽은 실행 중인 teamcodex 화면 세션까지 죽는다.
  계정 설정만 바뀐 것이면 재시작하지 말고 위 명령이나 `R`로 반영한다.
- 설정 파일의 **계정 칸**(`accounts`)을 직접 고쳤으면 워커에 SIGHUP을 보내 무중단으로 다시 읽힌다. 워커 pid는 `<설정>.server.json`의
  `workerPid`다. SIGHUP·`R`은 계정만 다시 읽는다 — `switchThreshold`·`quotaMaxAgeMs` 같은 그 밖의 설정은 아래 `<풀> restart`로 반영한다.
- `<풀> restart`는 진행 중 요청이 끝나기를 기다린 뒤(최대 15초) 감독을 거쳐 다시 띄운다: launchd가 감독하는 hc 터미널
  `<풀>-proxy`면 `hc kill <풀>-proxy`, systemd 사용자 단위면 `systemctl --user restart <풀>`. 친 터미널에서 서버를 돌리지
  않는다. 감독이 있는데 감독 밖 서버가 포트를 쥐고 있으면 그 서버만 끄고 감독이 자기 서버를 띄우기를 기다린다.
  감독이 없는 기계(손으로 띄운 서버)만 그 자리에서 다시 띄운다. `<풀> stop`은 launchd 아래에서는 거절하고 끄는 법
  (`launchctl bootout gui/<uid>/<라벨>`)을 알려 준다(KeepAlive가 곧 다시 띄우므로). 프록시를 거치는 Claude Code 세션 안에서는
  자기 프록시의 `stop`·`restart`가 거부된다.

### 다른 기계의 풀 쓰기 (클라이언트 모드)

자기 계정이 없는 기계(맥·리눅스·Windows)는 풀 기계의 Claude 풀을 원격으로 쓴다: 풀 기계에서 `teamclaude remote on`,
쓰는 기계에서 `teamclaude remote use https://<풀 기계>.<tailnet>.ts.net:8456 --token-file <토큰 파일>`(토큰은 표준 입력도 됨,
화면에 안 찍힘). 그 뒤 `teamclaude`·`-p`·`--`는 원격 풀로 Claude Code를 띄우고, `status`·`reload`·`enable`·`disable`·`priority`는
원격 풀 전체에 적용되며, `restart`는 원격 reload로 대신한다. 끄기 `teamclaude remote use --off`. 자세히: INSTALL-ALL §9-4.
Windows PC는 설치기 한 명령으로 풀(래퍼 `team<풀>.cmd` + 작업 스케줄러 서버)을 깔고 `update`·`restart`·`stop`도 맥처럼 쓴다:
`node scripts\install-win.mjs [--pools all] [--remote <주소> --token-file <파일>]` — [docs/install/INSTALL-WINDOWS.md](docs/install/INSTALL-WINDOWS.md).
Windows 코드는 따로 된 파일(`scripts/install-win.mjs`, `src/win32*.js`, `src/teamproxy-win32.js`, `src/teamclaude-win32.js`)에만 있다.

### 업데이트

포크 main의 최신판으로 올릴 때는 풀 명령 하나면 된다. 받기 → 로컬 수정 검사 → 요청 0 대기·drain → 백업 → 덮기 → 다시 띄우기 → 확인
순서로 하고, 확인이 실패하면 백업으로 되돌려 다시 띄운다. 맥(launchd + hc 터미널)·Linux(systemd 사용자 서비스) 같은 명령이다.
`~/.claude`에 깔린 상태줄 자산(`statusline-*.mjs`·`teamclaude-render.mjs`·`teamclaude-selector.sh`·`statusline-autoupdate.sh`)도 함께 맞춘다(손으로 고친 파일은 둔다.
옛 파이썬 상태줄이면 Node 파일을 깐 뒤 `settings.json`의 `statusLine.command`만 Node 명령으로 바꾼다).

```sh
teamclaude update --dry-run     # 할 일만 보기
teamclaude update               # 이 풀의 설치본
teamcodex update --all          # 이 기계의 설치본 모두
```

옵션(`--ref`·`--no-restart`·`--wait`·`--json`), 단계별 동작, 비상용 손 절차는
[INSTALL-ALL §8](docs/install/INSTALL-ALL.md#8-최신판으로-갱신--풀-update). 셀비 앱 모드 설치본(`~/.local/share/teamproxy-app`)은 앱이 갱신하므로 건드리지 않는다.

Linux는 launchd 대신 `python3 scripts/install.py --service`가 Codex 풀용 사용자 systemd 서비스(`teamcodex.service`)를 만든다.
나머지는 [`docs/install/HUD.md`](docs/install/HUD.md)와 [`docs/install/SETUP.md`](docs/install/SETUP.md)의 Linux 안내를 따른다.

`GET /teamclaude/status`는 토큰 없는 상태 JSON이다(계정 이름·ID는 로컬에서 프록시 키와 전용 헤더를 함께 보낼 때만 나온다).
`usableCount`가 0이면 배관 문제가 아니라 쿼터·구독 문제다. 재시작해도 바뀌지 않는다.
증상별 복구는 [`docs/runbooks/`](docs/runbooks/)에 있다.

## 동작 요약

근거와 세부는 [`CLAUDE.md`](CLAUDE.md)(아키텍처)와 [`docs/specs/`](docs/specs/)에 있다. 여기 적은 것은 그 요약이다.

**프로세스.** supervisor가 공개 포트를 잡고 요청을 버퍼링해 loopback 워커로 넘긴다. 워커가 응답 헤더 전에 죽으면
`GET`·`HEAD`·`OPTIONS`와 워커에 아직 닿지 않은 요청은 새 워커를 기다렸다가 다시 간다. 워커가 이미 받은 POST는 다시 보내지 않고
502로 돌려줘 클라이언트가 다시 보내게 한다. 공개 리스너는 사라지지 않는다.

**계정 고르기.**
- 처음에는 아직 측정 안 된 계정부터 돌려 쿼터를 잰다. active warm-up이 마지막으로 받아들여진 요청 모양으로 1토큰 요청을 보내
  나머지 계정도 바로 잰다(Claude 풀 기본 켜짐).
- 다른 기기에서 쓴 사용량은 이 프록시를 지나지 않는다. 그래서 쉬는 계정도 숫자가 `quotaMaxAgeMs`(기본 15분, `0`·`false`면 끔)보다
  오래되면 warm-up 주기(`warmupIntervalMs`, 기본 5분)에 R과 같은 1토큰 요청으로 다시 잰다(Claude 풀). 요청 처리 중·꺼짐·오류·냉각·한도
  근처 계정과 곧 만료될 토큰은 건너뛰고, 계정 선택은 새 숫자로만 바뀐다. 예전 설정에 남은 `quotaProbeSeconds`는 읽지 않는다.
- Fable 주간(`7d_oi`)은 Fable 급 응답에만 실려 Opus·Haiku 요청과 probe로는 갱신되지 않는다. 그래서 창마다 잰 시각을 따로 두고,
  `quotaMaxAgeMs`보다 오래된 계정은 다음 주기에 Fable 모양 1토큰 요청(틀이 Fable이면 그대로, 아니면 모델만
  `modelWeeklyProbeModel`, 기본 `claude-fable-5-1`)으로 다시 잰다. 이 응답이 5h·7d도 함께 주므로 쉬는 계정 재측정과 겹쳐 두 번
  보내지 않는다. 요청 처리 중인 계정도 빈 자리가 있으면 그 자리를 잡고 재고, R(`teamclaude reload`)은 그 자리에서 잰다.
  계정당 `quotaMaxAgeMs`에 한 번(실패 포함)이고, 창을 끝내 주지 않는 계정은 세 번 뒤 멈춘다(2026-11-11, 기계마다 Fable 값이
  달랐던 일). probe는 틀의 system 대신 Claude Code 첫 줄만 보낸다(입력 34토큰).
  `quotaMaxAgeMs`를 바꾸거나 끈 것은 `teamclaude restart`(또는 워커 교체) 뒤에 반영된다(`reload`·SIGHUP은 계정만 다시 읽는다).
- 그 뒤로는 use-or-lose다. `switchThreshold`(기본 0.99) 아래인 계정 중 주간 한도가 가장 빨리 초기화되는 계정을 먼저 쓴다.
  동률이면 세션 초기화가 빠른 쪽, 그다음 세션 사용률이 낮은 쪽이다. `priority`로 고정한 계정이 이보다 앞선다.
  같은 `priority` 값끼리는 이 자동 순서로 쓴다. 대시보드·`status`·폰 화면·하단 줄·상태줄은 모두 프록시가 실제로 고르는
  이 순서로 줄을 세우고(서버가 내려 주는 `order`로 정렬한다), 순번 배지는 값이 같은 계정에 같은 번호(`#1 #1 #1 #2 …`)를 준다.
  한도 임계에 닿은 계정처럼 지금 못 쓰는 계정은 `active`가 아니라 `limit`으로 보인다(2026-11-23).
- 고른 계정은 프롬프트 캐시를 위해 붙어 있는다. 우선순위는 `reevalIntervalMs`(기본 5분)마다, 그리고 지금 계정을 못 쓰게 되면
  바로 다시 고른다. 같은 연결의 연속 요청은 같은 계정으로 간다(연결 친화). 다만 연결이 붙은 계정이 지금 기준 계정보다
  선택 순서에서 뒤이면, 기준 계정에 자리가 있고 그 모델을 쓸 수 있을 때 다음 요청에서 기준 계정으로 옮긴다(기준이 바뀔 때
  연결당 한 번, 동률이면 그대로). 한 모델만 못 쓰는 사정(모델 미지원·그 모델 주간 한도·그 모델 식히기)은 그 요청만 다른 계정으로
  보내고 풀 전체의 기준 계정은 옮기지 않는다(2026-11-23). agy도 묶음 한정 사정(gemini만 바닥 등)으로는 기준 계정을 옮기지 않는다.
  기계가 읽는 계정 배열(`status --json`·`accounts --json`·`/teamclaude/status`·`/teamproxy/status`)은 **설정 파일 차례**이고
  `n`이 계정 번호(상태줄 번호, `claude N`이 고르는 번호), 선택 순서는 `order` 칸(1이 먼저), 순번 배지는 `rank` 칸이다.
  갱신기(`update`)가 이 차례로 설정과 견주니 배열을 다시 정렬하지 않는다(2026-11-23 사고).

**동시성.** 계정마다 동시 요청 상한(`maxConcurrentPerAccount`, 기본 3, agy·grok·cursor 8)이 있고, 모두 차면 대기열에서 최대 15초 기다린다.
상한은 순간 몰림 429를 막는 것이고 쿼터 소진 429는 아래 경로가 맡는다.

**429와 오류.**
- 계정 쿼터 소진: 그 계정을 `retry-after`(1초~5분)만큼 쉬게 하고 바로 다른 계정으로 보낸다. 모든 계정이 막히면 429를 돌려준다.
- 소진이 아닌 429: `rateLimitFailovers`만큼 다른 계정을 시도한다. `continuityMode`가 켜져 있으면 프록시 안에서 기다렸다 재시도한다
  (Claude 기본 꺼짐, Codex 기본 켜짐. INSTALL-ALL 운영값은 둘 다 끔).
- 401: 토큰을 강제로 갱신해 다시 시도하고, 그래도 거절되면 그 요청에서만 그 계정을 빼고 다른 계정으로 보낸다. 계정을 세우는 판정은
  다른 계정이 같은 요청을 받아 준 증거로만 한다(아무 계정도 못 받은 요청은 증거가 아니다). 세부는
  [`docs/specs/2026-09-05-auth-401-cascade-guard.md`](docs/specs/2026-09-05-auth-401-cascade-guard.md).
- 네트워크 오류·5xx·첫 이벤트 전 스트림 끊김으로 다른 계정에 다시 보내는 것은 `GET`·`HEAD`·`OPTIONS`뿐이다. 업스트림이 이미 받았을 수 있는
  POST(Claude Code의 모든 `/v1/messages`)는 프록시 안에서 다시 보내지 않고 재시도 가능한 오류(502·529·5xx 그대로)로 돌려줘 클라이언트가 정하게 한다.
- `modelFallbacks`를 설정하면 풀 전체가 그 모델 한도에 막혔을 때 정해 둔 다음 모델로 바꿔 보낸다.

**스트림 복구(Claude 풀).** SSE는 완전한 이벤트 단위로만 전달해 클라이언트가 반쪽 JSON을 받지 않게 한다. 스트림이 끝 이벤트 없이
끊기면 재시도 가능한 `overloaded_error` 이벤트로 깔끔하게 끝내, 아직 본문이 나오기 전이면 Claude Code가 스스로 다시 요청한다.
워커가 응답 도중 죽어도 supervisor가 같은 방식으로 끝낸다. `streamRecovery: false`로 끈다.

**토큰과 상태 보존.** 5분 안에 만료될 OAuth 토큰은 요청 전에 갱신하고, 5분마다 유휴·비활성 계정 토큰도 돌려 refresh 체인이
끊기지 않게 한다. 계정별 쿼터와 그 숫자가 갱신된 시각, warm-up 요청 모양은 1분마다와 종료 때 `<설정>.quota.json`에 남겨
재시작 뒤에 복원한다.
클라이언트의 `/v1/oauth/token` 요청은 손대지 않고 그대로 넘긴다.

**Codex 풀.**
- 사용량은 계정별 `wham/usage` 조회와 `x-codex-*` 응답 헤더로 잰다.
- usage 조회가 401/403을 연속 3번 받으면 갱신과 재조회로 확인한 뒤에야 계정을 세운다. 그 결과 풀이 비게 되면 세우지 않는다.
- 모든 계정이 알려진 초기화까지 막히면 Codex가 자체 "usage limit" 문구로 보여 주는 429 본문으로 바로 답한다.
- 무료 한도 초기화 크레딧 자동 사용은 `codexResetCredits: true`일 때만 한다.

**agy 풀.**
- 쿼터 헤더가 없어 계정별 쿼터 요약을 시작 때, 10분마다, 사용 뒤, 소진 429 직후에 읽는다.
- 요청 모델로 그룹을 정하고(`claude-*`·`gpt-*`는 `3p`, 나머지는 Gemini) 그 그룹이 막힌 계정만 피한다.
- agy는 계정별로 서버 쪽 상태를 가지므로 대화는 그 계정이 모델을 못 쓸 때까지 같은 계정에 남는다.

**grok 풀.** 명세 [`docs/specs/2026-10-15-grok-mode.md`](docs/specs/2026-10-15-grok-mode.md).
- 클라이언트의 `authorization`·`x-api-key`·`cookie`를 빼고 풀 계정 bearer를 넣는다. 로컬 로그인의 신원 헤더(`x-userid`·`x-grok-user-id`·
  `x-email`·`x-teamid`)가 있으면 고른 계정 것으로 바꾼다(없으면 더하지 않는다). 경로는 가리지 않고 그대로 넘긴다.
- grok이 아닌 클라이언트(Selvi 앱, curl)에 `x-grok-client-version`이 없으면 grok에서 마지막으로 본 값(없으면 `1.0.46`)을 채운다.
- 사용률은 응답의 `x-ratelimit-*` 헤더로만 잰다(조회 없음). 이 값으로 계정을 빼지는 않고, 추론 경로의 429만 그 계정을
  `retry-after`(초·HTTP 날짜, 없으면 5분)만큼 쉬게 하고 바로 다른 계정으로 보낸다. 남은 계정이 없으면 업스트림 429 본문을 그대로 준다.
- 세션(`x-grok-session-id`, `x-grok-conv-id`, `/v1/sessions/<id>`)은 그 계정이 못 쓸 때까지 같은 계정에 남는다.
- 범위 밖: 로그인 없는 실행, xAI API 키 모드(`api.x.ai`), 스트림 복구, 구독 결제·종량 한도, macOS 밖 키체인.

**cursor 풀.** 명세 [`docs/specs/2026-10-24-cursor-mode.md`](docs/specs/2026-10-24-cursor-mode.md).
- cursor-agent의 추론(`/agent.v1.AgentService/Run`)은 HTTP/2 평문(h2c) Connect 양방향 스트림이다. 공개 포트가 h2 머리말을 알아보고
  그 연결을 워커의 h2c 수신기로 그대로 넘기면, 워커가 스트림마다 계정 bearer를 넣어 `agentn.global.api5.cursor.sh`로 중계한다.
  양쪽 바이트는 손대지 않는다. 그 밖의 API 호출(HTTP/1.1)은 기존 경로로 `api2.cursor.sh`에 간다. h2 연결은 루프백에서만 받는다.
- 클라이언트의 `authorization`·`x-api-key`·`cookie`를 빼고 풀 계정 bearer를 넣는다. 계정에 묶인 다른 머리는 없다.
- 사용량은 계정별 `GetCurrentPeriodUsage`·`GetPlanInfo`를 시작 때, 10분마다, 추론 뒤(2분 넘게 묵었으면), `reload` 때 읽는다. 표시만 하고
  계정을 빼지는 않는다(Cursor는 포함 사용량을 넘어도 계속 쓴다).
- 응답 바이트가 클라이언트에 가기 전에 HTTP 429나 스트림 끝 오류 `resource_exhausted`가 오면 그 계정을 5분(또는 `retry-after`) 쉬게 하고
  받아 둔 요청 바이트를 다른 계정으로 다시 보낸다. `unauthenticated`(401)면 다른 계정으로 넘기고, 계정을 세우는 판정은 위 401과 같은 증거 규칙이다. 한 요청이 소진으로 넘기는 횟수는 `rateLimitFailovers`(최소 1)까지다. 남은 계정이 없으면 업스트림 응답을
  그대로 준다. 실제 한도 소진 응답 모양은 아직 못 봤다(방어적 설계).
- 대화(`x-blob-encryption-key`, 대화마다 하나)는 그 계정이 못 쓸 때까지 같은 계정에 남는다.
- **OpenAI 호환 주소** `http://127.0.0.1:3460/v1`(`GET /models`, `POST /chat/completions`, 루프백은 키 없이, teamgrok `3459/v1`과 같은 꼴).
  처음 주소 `http://127.0.0.1:3460/openai/v1`도 그대로 받는다(앱 묶음 1.6.0·저장된 주소). `/v1` 아래는 이 두 경로만 받고 나머지 `/v1/…`는
  지금처럼 Cursor로 넘긴다(cursor-agent가 엔드포인트로 보내는 요청에는 `/v1/…`가 없다, 2026.10.22 번들 확인).
  명세 [`docs/specs/2026-10-25-cursor-openai.md`](docs/specs/2026-10-25-cursor-openai.md). Cursor에는 공개 추론 API가 없어서
  완성 한 번마다 `cursor-agent -p --mode ask`를 풀 전용 HOME(`~/.config/teambuild.openai`)에서 한 번 돌려 답을 OpenAI 모양으로 바꾼다
  (도구 호출은 프롬프트로 JSON을 받아 되돌림, 그림은 빼고 알림 줄, `stream`은 끝난 뒤 한꺼번에). 모델 목록 맨 앞은 `composer-2.5`.
  그 cursor-agent는 로컬 도구를 하나도 못 쓰고(레인 `cli-config.json` 권한 + 모든 도구를 막는 `hooks.json`), 환경 변수는 허용 목록만
  물려받으며, 자격은 메모리에만 둔다(키체인 창 없음). 레인 폴더는 프록시가 쉬는 동안 지워도 다음 요청이 다시 만든다.
  오류는 401(로그인 없음·만료)·429(`insufficient_quota` 풀 전체 소진, `rate_limit_error` 일시 한도·동시 4개 초과)·502·503(cursor-agent 없음)·504.
  따뜻할 때 한 번에 4~6초.
- 범위 밖: API 키 모드(`--api-key`/`CURSOR_API_KEY`), Cursor 데스크톱 편집기, HTTP/1.1 에이전트 전송(`useHttp1ForAgent`)의 스트리밍(경로는 에이전트 상류로 넘기지만 다 받은 뒤 전달), 스트림 복구,
  종량 과금 한도 관리, 토큰 갱신.

**BYOK(선택).** `byok` 설정을 넣었을 때만 `/byok/v1/…` 경로로 외부 "자기 키" 클라이언트를 받는다. Claude Code가 쓰는 `/v1/…`
요청은 바이트 그대로다. 키 경계와 위험은 [`CLAUDE.md`](CLAUDE.md)의 BYOK 절.
`byok.allowLocalWithoutKey: true`면 루프백 프로세스가 키 없이 `POST /byok/v1/messages`를 쓴다(감독이 저장된 키를 채운다).
원격(`tailscale serve`, 폰에서 AI 연결)으로 `/byok`를 쓰려면 이 기계 BYOK가 켜져 있어야 한다 — 원격 토큰을 통과한 요청에 BYOK 키를 넣어 주고, 꺼져 있으면 409 `byok_off`(INSTALL-ALL §9-2).

설정 키 전체 목록은 [원본 README 사본의 Configuration 절](docs/reference/upstream-README.md#configuration)과 [`config.example.json`](config.example.json),
이 포크의 운영값은 INSTALL-ALL §3. 코드는 읽지만 위 둘에 없는 운영 키와 환경 변수는 아래 표다(설정 키는 `<풀> restart` 뒤에 반영된다).

| 이름 | 기본값 | 뜻 |
|---|---|---|
| `maxBufferedResponseBytes` | 256 MiB | 진행 중인 모든 응답이 함께 쓰는 버퍼 예산(응답 하나는 `maxResponseBytes`) |
| `workerReadyTimeoutMs` | 30000 | 워커가 뜨거나 바뀌는 동안 감독이 요청을 붙들고 기다리는 한도 |
| `workerHealthIntervalMs` · `workerHealthTimeoutMs` · `workerHealthFailureThreshold` | 5000 · 5000 · 3 | 감독의 워커 건강 확인 주기·한도·연속 실패 수(넘으면 IPC로 한 번 더 확인한 뒤 워커를 바꾼다) |
| `workerRecycleGraceMs` | 5000 | 바꿀 워커에 SIGTERM 뒤 SIGKILL까지 주는 시간 |
| `deploymentDrainLeaseMs` | 15000 | 배포 drain(`update`·`stop`·`restart`가 거는 「새 요청 받지 않음」)이 풀어 주지 않아도 저절로 풀리는 시간 |
| `subscriptionRecheckIntervalMs` | 900000 | 조직 접근 403·`auth-revoked`로 세운 Claude 계정을 다시 확인하는 주기(`0`이면 자동 확인 끔, R은 그대로) |
| `continuityJitterMs` | 500 | continuity 대기에 더하는 무작위 지연 |
| `oauthUsageUrl` | `https://api.anthropic.com/api/oauth/usage` | Claude OAuth 사용량 보고 주소(`false`면 안 부름, 업스트림이 api.anthropic.com이 아니면 기본 없음) |
| `codexUsageRefresh` · `agyQuotaRefresh` | 켜짐 | Codex `wham/usage`·agy 쿼터 요약 조회(`false`면 끔) |
| `TEAMPROXY_UPDATE_URL` (환경) | 이 포크 GitHub 주소 | `update`가 받는 저장소. 클론은 `~/src/teamproxy`가 이 포크면 거기, 아니면 `${XDG_CACHE_HOME:-~/.cache}/teamproxy-update` |
| `TEAMCODEX_CAPACITY_COOLDOWN_MS` (환경) | 600000 | Codex 용량 거절(`server_is_overloaded`) 뒤 그 계정·모델을 식히는 시간 |
| `TEAMCLAUDE_OVERLOAD_RETRIES` · `TEAMCLAUDE_OVERLOAD_BACKOFF_BASE_MS` · `…_CAP_MS` (환경) | 6 · 1000 · 10000 | 프록시 안에서 일시 429·과부하(재전송해도 되는 요청의 5xx)를 다시 시도할 때 마감 없는 방식(`continuityMaxWaitMs: 0`)의 횟수와 지수 대기(횟수 `0`이면 끔) |
| `TEAMCLAUDE_STATUS_PROBE_TIMEOUT_MS` (환경) | 1500 | CLI가 실행 중인 서버를 찾을 때 `/teamclaude/status` 한 번의 한도(250~30000) |
| `TEAMCODEX_CODEX_ROUTER_URL` · `TEAMCODEX_ROUTER_KEY` (환경) | 없음 | `teamcodex run` 앞에 로컬 codex-router를 둘 때(설정 `codexRouter`와 같음) 주소와 호출 키 |
| `TEAMAGY_SECURITY_BIN` (환경) | macOS `security` | `teamagy import`가 키체인을 읽는 프로그램(다른 OS에서 시험용) |
| `GROK_HOME` (환경) | `~/.grok` | grok 로그인(`auth.json`)과 바이너리(`bin/grok`)를 찾는 곳 |
| `TEAMPROXY_APP_HEALTH_WAIT` (환경) | 15 | `install-app.mjs`가 새 서버의 응답을 기다리는 초 |

## 문서

| 문서 | 내용 |
|---|---|
| [`docs/install/INSTALL-ALL.md`](docs/install/INSTALL-ALL.md) | 새 머신에 다섯 풀과 상태줄 전부 설치(정본) |
| [`docs/install/INSTALL-WINDOWS.md`](docs/install/INSTALL-WINDOWS.md) | Windows PC 설치기(`scripts/install-win.mjs`)와 작업 스케줄러 |
| [`docs/install/APP-INSTALL.md`](docs/install/APP-INSTALL.md) | 앱용 비대화형 설치(`install-app.mjs --app --json`, Node만 필요), 묶음, `proxy.host` |
| [`docs/install/HUD.md`](docs/install/HUD.md) | 하단 줄 상세, 에이전트용 `teamcodex run -- exec`, OmO 연결 |
| [`docs/install/SETUP.md`](docs/install/SETUP.md) | Codex 프록시 준비, Linux systemd, macOS 자동 시작 |
| [`statusline/README.md`](statusline/README.md) | Claude 상태줄과 계정 선택기 |
| [`docs/README.md`](docs/README.md) | 문서 목차(스펙·계획·런북·증거) |
| [`docs/runbooks/`](docs/runbooks/) | 증상별 진단과 복구 |
| [`docs/specs/`](docs/specs/) · [`docs/plans/`](docs/plans/) | 동작 변경마다 스펙과 구현 계획 |
| [`docs/reference/upstream-README.md`](docs/reference/upstream-README.md) | 원본 영문 README 사본(설정 키, Codex 세부, BYOK) |
| [`CLAUDE.md`](CLAUDE.md) | 아키텍처와 지켜야 할 제약 |

## 개발과 검사

```sh
node src/index.js <명령>                                # 빌드 없이 소스로 실행
TEAMCLAUDE_CONFIG=./config.json node src/index.js server  # 임시 설정으로(config.json은 gitignore)
npm test                                               # node --test, test/*.test.js(하단 줄·상태줄 그리기 test/hud-*.test.js 포함)
npm run test:hud                                       # 실행기 수명(Python, 가짜 hc·herdr-app) + statusline/test_install.sh
npm run lint                                           # npx --yes eslint@10.15.0 . (고정 판, devDependency 없음)
bash .claude/herdr-verify.sh                           # 착지 검사(hc-lane land가 부름): lint + npm test + test:hud
```

`.claude/herdr-verify.sh`는 매번 `npm run lint`, `npm test`, `npm run test:hud`를 모두 돌린다(teamclaude 세션이 물려준 변수와
착지 도구의 `HERDR_*` 제어 변수는 빼고).

지킬 것:

- 런타임 의존성 0. `dependencies`에 아무것도 넣지 않는다.
- ES 모듈, Node 26+(`engines`, 프록시 서버와 설치기는 26 미만에서 거절). 새 전역(타이머, `crypto` 같은 Web API)을 쓰면 `eslint.config.js`의 `globals`에 더한다.
- 설정 파일은 서버, 대시보드, 외부 CLI가 함께 쓴다. 쓰기 전에 항상 디스크를 다시 읽고(`atomicConfigUpdate`),
  계정은 `accountUuid` 다음 `name`으로 맞춘다. 자세한 규칙은 `CLAUDE.md`.
- 문서 예시에 계정 주소, 토큰, 프록시 키를 넣지 않는다.

## 원본과의 관계와 라이선스

- 계보: [KarpelesLab/teamclaude](https://github.com/KarpelesLab/teamclaude)(npm `@karpeleslab/teamclaude`)
  → [jung-wan-kim/teamclaude](https://github.com/jung-wan-kim/teamclaude)
  → [sangrokjung/teamclaude](https://github.com/sangrokjung/teamclaude)(Codex 풀, 모델 폴백, 네트워크 복구)
  → 이 저장소 `cineraria01/teamproxy`.
- 2026-10-10 저장소 이름을 `cineraria01/teamclaude`에서 `cineraria01/teamproxy`로 바꿨다. 기본 브랜치는 `main`(옛 `qjc/resilient-routing`).
  같은 날 옛 `cineraria01/teamcodex`(하단 줄)와 `cineraria01/teamclaude-statusline`(Claude 상태줄)을 `src/hud/`·`statusline/`으로 합쳤다.
- npm 패키지 이름은 그대로 `teamcodex`다(bin `teamclaude` → `src/teamclaude.js`, `teamcodex` → `src/index.js`). 레지스트리에 올리지 않고
  이 저장소에서 설치한다.
- 오너 포크 전용이다. 원본 저장소에는 PR·이슈·푸시를 보내지 않는다.

라이선스는 MIT다. [`LICENSE`](LICENSE)는 원 저작권(KarpelesLab, Sangrok Jung) 표기를 그대로 유지한다.
`src/hud/`와 `statusline/`은 각 폴더의 `LICENSE`(MIT)를 따른다.
