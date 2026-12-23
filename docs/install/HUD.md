# 상태줄(`teamproxy statusline`)과 CLI 실행 옵션

v2.0.0(순수 Rust)부터 계정 표는 `teamproxy` 실행 파일 하나가 그립니다. 예전 Node·Python 하단 줄(`src/hud/`)과 Claude 상태줄
설치기(`statusline/`)는 저장소에서 없어졌고, 따로 설치할 것도 없습니다. 옛 안내가 필요하면 이 파일의 git 기록을 보세요.

## 사용

```sh
teamclaude statusline                 # Claude 풀의 계정 표를 한 번 출력
teamproxy statusline --pool codex     # 풀을 직접 지정 (claude·codex·agy·grok·cursor·gateway)
teamagy statusline --width 80 --no-color
teamcodex statusline --mcp            # Codex 상태줄용 stdio MCP 서버
```

- 실행 중인 풀 서버의 상태를 읽어 그립니다. `server --port N`으로 띄운 서버도 `.server.json`에 적힌 실제 포트로 찾습니다.
  원격 클라이언트 모드(`<풀> remote use`)에서는 원격 풀의 상태를 그립니다.
- 서버에 닿지 못하면 아무것도 출력하지 않고 종료 코드 0으로 끝납니다. 비어 있으면 `<풀> status`나 `teamproxy doctor`로 확인하세요.
- `--width`의 기본값은 100입니다. 줄 수가 모자라면 한 줄에 여러 계정을 넣은 압축 모양으로 바뀝니다(Codex 3줄, Grok 5줄, 나머지 20줄까지).
- `TEAMCLAUDE_HUD`나 `TEAMCLAUDE_STATUSLINE_WRAPPED`가 있으면 표를 두 번 그리지 않도록 출력하지 않습니다(`--mcp`는 예외).

Claude Code 상태줄에 붙이려면 `~/.claude/settings.json`에 넣습니다. 이미 쓰는 `statusLine`이 있으면 그 명령을 바꾸게 되니 먼저 확인하세요.

```json
{ "statusLine": { "type": "command", "command": "teamclaude statusline" } }
```

Codex(0.172.0 이상)는 `~/.codex/config.toml`에 넣습니다. `command`에는 `command -v teamproxy`로 나온 절대 경로를 적습니다.

```toml
[features]
tui_extensions_statusline = true

[tui]
status_line_provider = { server = "teamproxy_statusline", tool = "statusline" }

[mcp_servers.teamproxy_statusline]
command = "/절대/경로/teamproxy"
args = ["statusline", "--mcp", "--pool", "codex"]
```

### 표시 의미

- `>`: 프록시가 지금 고른 계정. `*`: 그 계정이 요청을 처리하는 중.
- `ready`·`busy`·`back`: 쓸 수 있음. `off`: 꺼짐. `wait`·`cool`: 잠시 쉬는 중. `limit`: 한도에 닿음. `error`: 다시 로그인 등 조치 필요.
- `#n`: 손으로 정한 우선순위의 번호.
- `5h`·`7d`: 세션·주간 사용률과 초기화까지 남은 시간(잔여량이 아닙니다). 재지 않은 값은 `-`입니다. Claude 계정에 지금 5시간 창이 없으면
  `none`이고, 모든 계정이 그러면 칸이 없습니다.
- `3p`(Antigravity): Claude/GPT 묶음. `RL`(Grok): 요청 한도. `Use`(Cursor): 결제 주기 사용량. `Credit`(게이트웨이): 키 잔액.

계정을 바꾸거나 끄는 것은 상태줄이 아니라 명령으로 합니다: `<풀> use <번호|이름|auto>`, `<풀> enable|disable <이름>`, `<풀> priority <이름> <숫자|top|auto>`.

## 승인 생략이 기본이고, 직접 준 옵션이 이깁니다

`<풀> run`(인자 없는 `teamclaude` 등 포함)은 승인 없이 실행하는 옵션을 저절로 붙입니다. 아래 옵션을 하나라도 직접 주면 붙이지 않고 그 옵션을 따릅니다.
`--x 값`·`--x=값` 어느 꼴이든 같습니다. 아무것도 붙이지 않으려면 `--no-yolo`를 줍니다.

| 풀 | 저절로 붙는 옵션 | 이것을 주면 붙지 않음 |
|---|---|---|
| Claude | `--dangerously-skip-permissions` | `--permission-mode` · `--permission-prompt-tool` · `--permission-prompts` · `--allow-dangerously-skip-permissions` |
| Codex | `--dangerously-bypass-approvals-and-sandbox` | `-s`/`--sandbox` · `-a`/`--ask-for-approval` · `--approve-for-me` · `--full-auto` · `-c sandbox_mode=…` · `-c approval_policy=…` |
| Antigravity | `--dangerously-skip-permissions` | `--mode` · `--sandbox` |
| Grok | `--always-approve` | `--permission-mode` · `--sandbox` |
| Cursor | `--yolo` | `-f`/`--force` · `--mode` · `--plan` · `--sandbox` |

`mcp`·`login`·`update` 같은 관리 하위 명령에는 붙지 않습니다. teamproxy가 읽는 옵션은 첫 `--` 앞까지이고, 그 뒤는 그대로 CLI에 넘어갑니다.
Codex의 `--config`는 teamproxy의 `--config`와 이름이 같으니 `teamcodex run -- --config …`처럼 `--` 뒤에 두거나 `-c`를 씁니다.

### 에이전트·스크립트에서 쓰기 (`teamcodex run -- exec`)

화면 없이 한 번 실행하고 결과만 받을 때는 `teamcodex run -- exec`를 씁니다. 평범한 `codex exec`는 프록시를 거치지 않습니다.

```sh
teamcodex run -- -c model_reasoning_effort=high \
  exec --ignore-user-config -m <모델> -s read-only -C /path/to/git-repo -o out.md - < prompt.md
```

- **`-c` 설정은 `exec` 앞에 둡니다.** TeamCodex는 요청을 프록시로 보내는 `-c` 설정을 맨 앞에 붙이는데, `exec` 뒤에 `-c`를 주면 Codex가
  앞의 설정을 버리고 로컬 로그인으로 직접 나가 401로 끝납니다(2026-10-07 실측).
- `-C`에는 git 저장소를 줍니다. 저장소가 아니면 `--skip-git-repo-check`를 더합니다.
- `Failed to refresh token …` 같은 로그는 로컬 `~/.codex` 로그인 쪽 잡음입니다. 프록시가 풀 계정으로 바꿔 보내므로 응답에는 영향이 없습니다.
- 저장된 대화는 정확한 ID로 이어 갑니다: `teamcodex resume <SESSION_ID>`(`--last`·`--all`은 거절합니다).
