# teamclaude · teamcodex · teamagy · teamgrok · teambuild · 상태라인 2종 — 새 머신 설치 프롬프트

새 머신의 Claude Code(또는 Codex)에 이 문서 전체를 붙여 넣거나, 한 줄로 이렇게 시킨다:

> https://raw.githubusercontent.com/cineraria01/teamproxy/main/docs/install/INSTALL-ALL.md 를 읽고 그 절차를 순서대로 수행해. 업스트림 저장소에서는 절대 설치하지 마.

**Windows PC는 이 문서가 아니라 [INSTALL-WINDOWS.md](INSTALL-WINDOWS.md)** — 설치기 한 명령(`scripts/install-win.mjs`)으로
같은 풀(래퍼 `team<풀>.cmd` + 작업 스케줄러 서버 + 설정)과 `update`·`restart`·`stop`을 맞춘다. 아래 절차는 macOS·Linux용이다.

---

당신은 이 머신에 Claude·Codex·Antigravity(agy) 다계정 프록시와 상태라인 두 개를 설치한다(teamagy·teamgrok·teambuild는 선택). **모든 소스는
GitHub `cineraria01` 계정의 포크에서만 가져온다.** `sangrokjung/teamclaude`,
`jung-wan-kim/teamclaude`, npm의 `@karpeleslab/teamclaude`는 **절대 설치하지 말 것**
(같은 이름의 원본이지만 우리 수정이 없다). 다른 머신의 `~/.config/teamclaude.json`·
`teamcodex.json`·`teamagy.json`(토큰 포함)을 복사해 오지 말고 이 머신에서 새로 로그인한다.

구성요소 셋과 출처(모두 `cineraria01/teamproxy` 포크 하나에 있다. 2026-10-10 저장소 이름을 `teamclaude`에서 `teamproxy`로 바꿨다):

| 구성요소 | 저장소 | 설치 위치 |
|---|---|---|
| 프록시 본체(Claude :3456 · Codex :3457 · agy :3458 · grok :3459 · cursor :3460, 다섯 풀이 같은 코드) | `cineraria01/teamproxy` 브랜치 `main`의 최신 커밋(설치기가 브랜치 tip을 받는다) | 프록시마다 따로: `~/.local/share/{teamcodex,teamclaude,teamagy,teamgrok,teamcursor}-global/lib/node_modules/teamcodex`(Cursor 풀 `teambuild`의 설치 폴더는 옛 이름 그대로) |
| Codex·agy 실행기 + 하단 줄(`src/hud/`), 프록시 설치기(`scripts/install.py`) | 같은 포크(2026-10-10 옛 `cineraria01/teamcodex`를 합침) | 프록시 설치본 안 `…/node_modules/teamcodex/src/hud` |
| Claude 상태라인 + 계정 선택기(`statusline/`) | 같은 포크(2026-10-10 옛 `cineraria01/teamclaude-statusline`을 합침) | `~/.claude/statusline-*.mjs`, `~/.claude/teamclaude-render.mjs`, `~/.claude/teamclaude-selector.sh` |

## 0. 전제 조건 확인

macOS 기준(Homebrew). Linux면 §4의 launchd 대신 `python3 scripts/install.py --service`(systemd)와
`docs/install/HUD.md`의 Linux 절을 따른다. **프록시 서버와 설치기는 Node 26 필요**(26 미만이면 시작 단계에서 거절; `status`·`accounts` 같은 클라이언트 조회 명령은 유지).

```sh
brew install node git python3   # 없는 것만
node -v; npm -v; git --version; python3 --version   # node 26+, python 3.9+
command -v hc                   # Herdr core: §4 상시 실행·하단 줄에 쓴다(2026-11-13 tmux 제거)
command -v claude; command -v codex   # Claude Code·Codex CLI가 먼저 설치돼 있어야 한다
command -v agy                        # teamagy를 쓸 때만: Antigravity CLI, agy에서 한 번 로그인해 둔다
ls ~/.grok/bin/grok                   # teamgrok을 쓸 때만: Grok Build CLI, grok에서 한 번 로그인해 둔다
ls ~/.local/bin/cursor-agent          # teambuild를 쓸 때만: Cursor CLI, cursor-agent login으로 한 번 로그인해 둔다
echo "$PATH" | tr ':' '\n' | grep -x "$HOME/.local/bin" || echo 'PATH에 ~/.local/bin 추가 필요'
```

`~/.local/bin`이 PATH에 없으면 셸 rc에 `export PATH="$HOME/.local/bin:$PATH"`를 추가하고
새 셸을 연다.

## 1. 프록시 본체 + Codex 실행기 설치 (포크의 scripts/install.py)

```sh
mkdir -p ~/src && cd ~/src
git clone https://github.com/cineraria01/teamproxy.git
cd teamproxy
grep -n 'UPSTREAM' scripts/install_teamcodex.py   # cineraria01/teamproxy.git#main 인지 확인
python3 scripts/install.py
```

이 한 번으로 생기는 것:
- `~/.local/share/teamcodex-global/…/teamcodex` — 포크 소스(npm 글로벌, 브랜치 tip)
- `~/.local/bin/teamcodex` — Codex 풀 래퍼(`TEAMCLAUDE_CONFIG=~/.config/teamcodex.json`).
  인자 없이 또는 Codex 옵션만 주면 상태줄 붙은 Codex(설치본 안 `src/hud/launcher.py`)를 띄운다

풀 래퍼(§1·§1-2~§1-5)는 같은 규칙을 따른다. 인자 없음이나 `-`로 시작하는 옵션은 하단 줄 붙은 CLI를 띄우고
(Claude Code·Codex·agy·grok·cursor-agent), CLI 하위 명령은 `--` 뒤에 둔다(`teamclaude -- mcp list`, 하단 줄 없이 실행).
예외는 teamcodex 하나다: 그 래퍼(`scripts/install_teamcodex.py`의 `LAUNCHER_ROUTE`)에는 `--` 갈래가 없어 `--`도 실행기로 가고,
실행기가 Codex만은 하단 줄을 붙여 둔다(`teamcodex -- resume <ID>`). `status`·`login`
같은 명령은 프록시로 가고(teamcodex는 터미널에서 친 `login`만 실행기), 서버는 §4의 launchd가 `… server`로 띄운다.

프록시마다 설치 폴더를 따로 둔다. 그래야 한쪽을 업데이트해도 다른 쪽 코드가 바뀌지 않는다.
CLI는 자기 설치 폴더에서 뜬 서버만 알아본다. 래퍼의 경로를 바꾸면 그 프록시를 재시작한다.

이미 `teamcodex` 명령이 PATH에 있으면 installer가 그것을 그대로 쓰고 설치를 건너뛴다
(`Using existing TeamCodex`). 그 경우 그것이 원본인지 확인하고 지운 뒤 다시 돌린다.

### 1-1. Codex 실행 옵션

포크에 기존 로컬 패치 05가 반영되어 별도 패치가 필요 없다.
추론 요청은 `model_providers.teamcodex_proxy.base_url`로 보내고,
`chatgpt_base_url`은 덮어쓰지 않아 Codex의 ChatGPT 부가 기능 주소를 유지한다.

### 1-2. Claude 풀 래퍼 `~/.local/bin/teamclaude` 만들기

포크 `package.json`의 `bin.teamclaude`(`src/teamclaude.js`)를 자기 설치 폴더·설정 파일로 띄우는 래퍼다.

```sh
rsync -a ~/.local/share/teamcodex-global/ ~/.local/share/teamclaude-global/
cat > ~/.local/bin/teamclaude <<EOF
#!/bin/sh
# Claude pool (:3456). Own install (~/.local/share/teamclaude-global), cineraria01/teamproxy fork.
PKG=\$HOME/.local/share/teamclaude-global/lib/node_modules/teamcodex
# No args or Claude flags open Claude Code with the account footer (src/hud/launcher.py --claude runs teamclaude run -- …;
# -p and non-terminal runs skip the footer). A Claude subcommand goes after -- and runs without it.
EOF
# 중복 재개 가드(2026-11-04): 같은 세션 ID를 이미 살아 있는 Claude가 돌리면 --resume/-r <ID>를 종료 75로 거절한다.
cat >> ~/.local/bin/teamclaude <<'EOF'
# >>> resume-guard (2026-11-04, selvi .qa/2026-11-04/concurrent-edit-guard 1단계 A): a session runs once.
# --resume/-r <id> while ~/.claude/sessions/<pid>.json (Claude writes it) shows that sessionId in a live process
# (pid alive, procStart = its start: Linux the start ticks, field 22 of /proc/<pid>/stat, counted after the last ") "
# because the command name may hold spaces; macOS its `ps lstart` in UTC; either one matching is the same process)
# exits 75. No bypass; an unreadable registry goes on.
# Runs on every path (footer, run, --), so the footer calling this wrapper again checks again before Claude starts.
_rg_id= _rg_prev=
for _rg_a in "$@"; do
  case $_rg_prev in --resume|-r) _rg_id=$_rg_a ;; esac
  case $_rg_a in --resume=*) _rg_id=${_rg_a#--resume=} ;; esac
  _rg_prev=$_rg_a
done
if [ -n "$_rg_id" ]; then
  _rg_us=$(printf '\037')
  while IFS=$_rg_us read -r _rg_pid _rg_st _rg_name _rg_cwd; do
    [ -n "$_rg_pid" ] && kill -0 "$_rg_pid" 2>/dev/null || continue
    [ -z "$_rg_st" ] ||
      [ "$(sed 's/.*) //' "/proc/$_rg_pid/stat" 2>/dev/null | cut -d' ' -f20)" = "$_rg_st" ] ||
      [ "$(echo $(LC_ALL=C TZ=UTC ps -o lstart= -p "$_rg_pid" 2>/dev/null))" = "$(echo $_rg_st)" ] || continue
    echo "teamclaude: 세션 $(printf %.8s "$_rg_id")는 pid $_rg_pid($_rg_name, cwd $_rg_cwd)이 이미 돌리는 중. hc ls / hc read로 확인하라." >&2
    exit 75
  done <<_RG_EOF
$(_rg_q='select(.sessionId == $s) | [.pid, .procStart, .name, .cwd] | map(. // "" | tostring) | join("\u001f")'
  _rg_d=${CLAUDE_CONFIG_DIR:-$HOME/.claude}/sessions   # files have no trailing newline: a JSON stream, per file if one is broken
  /usr/bin/jq -r --arg s "$_rg_id" "$_rg_q" "$_rg_d"/*.json 2>/dev/null ||
    for _rg_f in "$_rg_d"/*.json; do /usr/bin/jq -r --arg s "$_rg_id" "$_rg_q" "$_rg_f" 2>/dev/null; done)
_RG_EOF
fi
# <<< resume-guard
EOF
cat >> ~/.local/bin/teamclaude <<EOF
case "\${1-}" in
  -h|--help) ;;
  --) shift; set -- run -- "\$@" ;;
  ''|-*) exec python3 "\$PKG/src/hud/launcher.py" --claude "\$@" ;;
esac
exec env TEAMCLAUDE_CONFIG=\$HOME/.config/teamclaude.json $(command -v node) "\$PKG/src/teamclaude.js" "\$@"
EOF
chmod 755 ~/.local/bin/teamclaude
teamclaude --help | head -3
```

가운데 `<<'EOF'` 조각은 중복 재개 가드다(2026-11-04, 같은 세션을 두 프로세스가 이어 돌려 서로의 작업을 덮은 일 뒤). `--resume`·`-r`·`--resume=`에 준 세션 ID를
Claude가 스스로 쓰는 `~/.claude/sessions/<pid>.json`에서 찾아, 그 pid가 살아 있고 시작 시각(`procStart`)이 같으면
종료 75로 거절한다(pid 재사용은 시작 시각이 달라 통과). `procStart`는 리눅스에서 `/proc/<pid>/stat` 22번째 칸(시작 틱 — 프로그램 이름
칸에 공백·괄호가 들 수 있어 마지막 `) ` 뒤에서 센다), 맥에서 UTC `ps -o lstart=` 꼴이라 둘 다 견주고 하나가 같으면 같은 프로세스다.
2026-11-29 전 래퍼는 `ps lstart`만 견줘 리눅스에서는 아무것도 막지 못했다 — 리눅스 기계는 블록을 새로 넣는다. 우회 변수는 없고 레지스트리를 못 읽으면 그대로 진행한다. 하단 줄 실행기가
래퍼를 다시 불러도 Claude가 뜨기 전이라 자기 자신을 막지 않는다. `--continue`·ID 없는 선택기·맨 `claude --resume`은 이 래퍼를 거치지
않아 못 막는다. 시험: `test/install-doc-resume-guard.test.js`. 이미 깔린 래퍼에는 `# >>> resume-guard`~`# <<< resume-guard` 블록만
`case "${1-}" in` 줄 앞에 넣으면 된다.

### 1-3. agy 풀 래퍼 `~/.local/bin/teamagy` 만들기 (선택)

Antigravity CLI(`agy`) 계정 풀이다. Gemini CLI는 개인 계정을 더 받지 않아 agy를 쓴다.
agy에서 한 번 로그인해 두어야 한다(프록시가 요청의 인증을 풀 계정 것으로 바꾼다).
설정 경로와 `agy` 접두를 함께 고정해 Claude·Codex 설정을 건드리지 않게 한다.

```sh
rsync -a ~/.local/share/teamcodex-global/ ~/.local/share/teamagy-global/
cat > ~/.local/bin/teamagy <<EOF
#!/bin/sh
# Antigravity (agy) pool (:3458). Own install (~/.local/share/teamagy-global), cineraria01/teamproxy fork.
if [ "\${1-}" = agy ]; then shift; fi
PKG=\$HOME/.local/share/teamagy-global/lib/node_modules/teamcodex
# No args or agy flags open agy with the account footer (src/hud/launcher.py --agy runs teamagy run -- …;
# print mode and non-terminal runs skip the footer). An agy subcommand goes after -- and runs without it.
case "\${1-}" in
  -h|--help) ;;
  --) shift; set -- run -- "\$@" ;;
  ''|-*) exec python3 "\$PKG/src/hud/launcher.py" --agy "\$@" ;;
esac
exec env -u TEAMCLAUDE_SESSION_SUPERVISED TEAMCLAUDE_PROVIDER=agy TEAMCLAUDE_CONFIG=\$HOME/.config/teamagy.json TEAMAGY_AGY_BIN=$(command -v agy) $(command -v node) "\$PKG/src/index.js" agy "\$@"
EOF
chmod 755 ~/.local/bin/teamagy
teamagy --help | head -3
```

### 1-4. grok 풀 래퍼 `~/.local/bin/teamgrok` 만들기 (선택)

xAI Grok Build CLI(`grok`)의 SuperGrok 계정 풀이다(:3459). grok에서 한 번 로그인해 두어야 한다(어느 계정이든;
프록시가 요청의 인증과 신원 헤더를 풀 계정 것으로 바꾼다). Selvi 앱 같은 다른 클라이언트도 이 풀을 쓸 수 있다.

```sh
rsync -a ~/.local/share/teamcodex-global/ ~/.local/share/teamgrok-global/
cat > ~/.local/bin/teamgrok <<EOF
#!/bin/sh
# Grok pool (:3459). Own install (~/.local/share/teamgrok-global), cineraria01/teamproxy fork.
if [ "\${1-}" = grok ]; then shift; fi
PKG=\$HOME/.local/share/teamgrok-global/lib/node_modules/teamcodex
# No args or grok flags open grok with the account footer (src/hud/launcher.py --grok runs teamgrok run -- …;
# print mode and non-terminal runs skip the footer). A grok subcommand goes after -- and runs without it.
case "\${1-}" in
  -h|--help) ;;
  --) shift; set -- run -- "\$@" ;;
  ''|-*) exec python3 "\$PKG/src/hud/launcher.py" --grok "\$@" ;;
esac
exec env -u TEAMCLAUDE_SESSION_SUPERVISED TEAMCLAUDE_PROVIDER=grok TEAMCLAUDE_CONFIG=\$HOME/.config/teamgrok.json TEAMGROK_GROK_BIN=\$HOME/.grok/bin/grok GROK_DISABLE_AUTOUPDATER=1 $(command -v node) "\$PKG/src/index.js" grok "\$@"
EOF
chmod 755 ~/.local/bin/teamgrok
teamgrok --help | head -3
```

### 1-5. Cursor 풀 래퍼 `~/.local/bin/teambuild` 만들기 (선택)

Cursor CLI(`cursor-agent`)의 Cursor 계정 풀이다(:3460). cursor-agent에서 한 번 로그인해 두어야 한다(어느 계정이든;
프록시가 요청의 인증을 풀 계정 것으로 바꾼다). 추론은 HTTP/2(h2c)로 오므로 프록시는 `localhost`(IPv4·IPv6 루프백)에서 받는다.
2026-12-03 Cursor가 Grok Build로 이름을 바꿔 명령이 `teambuild`가 되었다(옛 `teamcursor`). 설치 폴더 `teamcursor-global`과
`TEAMCURSOR_CURSOR_BIN`은 옛 이름 그대로다. 옛 이름으로 깔린 기계는 아래를 새로 하지 말고 `node ~/src/teamproxy/scripts/rename-cursor-pool.mjs`
(먼저 `--dry-run`)로 옮긴다 — 설정·래퍼·launchd/systemd를 새 이름으로 옮기고 `teamcursor`는 별칭으로 남긴다.
순서는 **갱신 먼저**(`teamcursor update --all`), 그다음 옮기기다. 래퍼의 설치본이 아직 옛 코드면 스크립트가 바꾸지 않고 멈춘다.
xAI SuperGrok의 `teamgrok`(§1-4)과는 계정도 서버도 다른 풀이다.

```sh
rsync -a ~/.local/share/teamcodex-global/ ~/.local/share/teamcursor-global/
cat > ~/.local/bin/teambuild <<EOF
#!/bin/sh
# Cursor pool (:3460). Own install (~/.local/share/teamcursor-global), cineraria01/teamproxy fork.
if [ "\${1-}" = cursor ]; then shift; fi
PKG=\$HOME/.local/share/teamcursor-global/lib/node_modules/teamcodex
# No args or cursor-agent flags open cursor-agent with the account footer (src/hud/launcher.py --cursor runs
# teambuild run -- …; print mode and non-terminal runs skip the footer). A cursor-agent subcommand goes after --.
case "\${1-}" in
  -h|--help) ;;
  --) shift; set -- run -- "\$@" ;;
  ''|-*) exec python3 "\$PKG/src/hud/launcher.py" --cursor "\$@" ;;
esac
exec env -u TEAMCLAUDE_SESSION_SUPERVISED TEAMCLAUDE_PROVIDER=cursor TEAMCLAUDE_CONFIG=\$HOME/.config/teambuild.json TEAMCURSOR_CURSOR_BIN=\$HOME/.local/bin/cursor-agent $(command -v node) "\$PKG/src/index.js" cursor "\$@"
EOF
chmod 755 ~/.local/bin/teambuild
teambuild --help | head -3
```

## 2. 계정 로그인

각 계정을 **도구당 한 번만** 로그인한다(재로그인은 세션을 하나씩 누적시키므로 일시 오류에
재로그인하지 말 것). 서버가 떠 있지 않아도 로그인은 된다.

```sh
teamcodex login --name codex-1      # Codex 계정마다 반복, 이름은 codex-1, codex-2 …
teamcodex accounts
teamagy import --name pro-1         # (teamagy) agy에 로그인된 계정을 가져온다
teamagy login --name pro-2          # (teamagy) 다른 계정은 브라우저 로그인, agy 로그인은 그대로
teamagy accounts
teamgrok login --name grok-1        # (teamgrok) 브라우저에서 기기 코드를 확인해 xAI 로그인, grok 로그인은 그대로
teamgrok accounts
teambuild login --name cursor-1    # (teambuild) 브라우저에서 Cursor 로그인, cursor-agent 로그인은 그대로
teambuild accounts                 # 토큰은 60일 뒤 만료(갱신 없음) — 만료 전에 같은 이름으로 다시 login
```

teamagy의 OAuth 클라이언트 비밀값은 저장소에 없다. 처음 가져올 때 agy 바이너리에서 찾아
`~/.config/teamagy.json`에 캐시한다.

### 2-1. Claude 계정은 장기 토큰(`claude setup-token`)으로 넣는다 (2026-10-07부터)

`teamclaude login`(refresh 방식)은 **약 한 달 만에** `invalid_grant: Refresh token expired`로 끊긴다
(2026-10-03~05에 서버 쪽 5계정이 차례로 끊겨 4일간 무음 장애). 그래서 Claude 계정은 갱신이 없는
장기 토큰으로 넣는다. 토큰은 회전하지 않으므로 **같은 토큰을 모든 머신에 넣어도 서로 끊지 않는다**
(refresh 토큰과 반대 — Codex는 여전히 머신마다 따로 로그인, 아래 "하지 말 것").

1. 발급(계정마다, Claude Code 세션 밖의 일반 터미널에서 — `claude`가 teamclaude 래퍼 함수라 원본 경로로):
   ```sh
   env -u ANTHROPIC_BASE_URL -u ANTHROPIC_AUTH_TOKEN -u ANTHROPIC_API_KEY ~/.local/bin/claude setup-token
   ```
   브라우저에서 그 계정으로 승인 → 출력된 `sk-ant-oat01-…`를 복사.
2. **길이 확인 — 108자여야 한다.** 터미널 줄바꿈에서 끝 글자가 빠져 107자 무효 토큰이 실제로 두 번 나왔다:
   ```sh
   pbpaste | tr -d '[:space:]' | wc -c     # 108
   ```
   유효성은 `curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer <토큰>" https://api.anthropic.com/api/oauth/profile`
   → **403이면 정상**(조회 권한이 없을 뿐), 401이면 무효.
3. 넣기: 토큰을 JSON으로 표준 입력에 넣어 `scripts/claude-setup-tokens-apply.mjs`로 계정 목록을 통째로
   교체한다(이름 `lt-1`~`lt-N`, 토큰을 명령 인자·출력에 남기지 않는다). 사용법은 스크립트 머리 주석.
4. 실행 중 서버에 반영: 포크 설치본은 `~/.config/teamclaude.server.json`의 `workerPid`에 `kill -HUP`
   (무중단, 계정만 다시 읽는다). `teamclaude restart`도 된다.

알아 둘 제약:
- 장기 토큰은 inference 권한만 있다 — `/api/oauth/profile`·`/api/oauth/usage`가 403이라 계정 이메일을
  알 수 없고(토큰 ↔ 계정 대응은 발급 순서로 직접 기록), 상태라인 `Fbl` 칸은 그 계정으로 Fable 요청이 지나가기
  전까지 빈다(프록시가 Fable 모양 측정 요청으로 채운다). 상태라인·하단 줄은 프록시가 주는 선택 순서(`order`)로 정렬하고
  프록시의 계정 선택도 응답 헤더로 잰 값을 쓰므로 영향이 없으며, 사용량 조회 실패는 계정을 격리하지 않는다(로그만 남는다).
- 실제 만료일은 표시되지 않는다(약 1년). 발급일을 기록해 11개월쯤 미리 교체한다.
- `teamclaude import|login|enable|disable|priority|remove`는 설정을 쓴 뒤 실행 중인 서버에 바로 반영한다(「Applied to the running
  server …」). 반영하지 못하면 「Apply the change with: teamclaude restart」를 찍는다(설정은 이미 써짐) — 그때는 위 SIGHUP이나
  `teamclaude restart`로 반영한다. `teamclaude reload`는 사용량을 다시 재는 명령이라 설정 재적재 대신 쓸 수 없다.
- SIGHUP(과 `POST /teamclaude/accounts/sync`)은 **계정만** 다시 읽는다. §3의 키처럼 그 밖의 설정을 바꿨으면 `<풀> restart`로
  반영한다(`quotaMaxAgeMs` 등은 워커가 시작할 때 읽는다).

### 2-2. 계정 제거 (Codex)

`scripts/codex-remove-account.mjs`가 설정에서 계정을 지우고 그 머신의 refresh 토큰을 OpenAI에서
폐기한다(`revokeCodexRefreshToken` — 포크 설치본에만 있다. 없으면 구판이니 §8로 갱신). 반영은 Codex 풀
워커(`~/.config/teamcodex.server.json`의 `workerPid`)에 `kill -HUP`(계정만 다시 읽는다).

원격 머신이라 브라우저가 못 열리면 출력된 인증 URL을 로컬 브라우저에서 열고, 마지막
`http://localhost:…/auth/callback?...` 전체 주소를 로그인 중인 터미널에 붙여 넣는다.

## 3. 프록시 설정값 (우리 운영값)

로그인이 설정 파일을 만든 뒤에 아래 키를 덧붙인다. 토큰이 든 파일이므로 git에 넣지 말 것.

```sh
python3 - <<'PY'
import json, os
def patch(path, updates):
    p = os.path.expanduser(path); d = json.load(open(p))
    d.update(updates); json.dump(d, open(p, 'w'), indent=2, ensure_ascii=False); os.chmod(p, 0o600)
    print(p, {k: d[k] for k in updates})
patch('~/.config/teamclaude.json', {
    'switchThreshold': 0.99,
    'rateLimitFailovers': 3,        # 429 때 계정 4개를 다 돌아본다(기본 1)
    'continuityMode': False,        # 제한 응답을 15분 내부 재시도하며 다른 세션까지 세우던 것 해제
    'launchModel': 'claude-fable-5-1[1m]',   # 새 claude 세션 기본 모델(없으면 sonnet 주입)
})
patch('~/.config/teamcodex.json', {
    'switchThreshold': 0.99,
    'rateLimitFailovers': 3,        # Claude와 같은 요청별 계정 전환 범위
    'continuityMode': False,        # 제한 응답을 프록시 안에서 장시간 재시도하지 않음
    'modelFallbacks': {},            # 계정 전환 시 요청 모델을 바꾸지 않음
})
PY
```

포트는 기본값(Claude 3456 · Codex 3457 · agy 3458 · grok 3459 · cursor 3460)을 그대로 쓴다. `teamgrok.json`·`teambuild.json`도 `"provider": "grok"`·`"provider": "cursor"`로 같은 규칙이다. `teamagy.json`에는 `"provider": "agy"`가 들어가며,
다른 풀의 설정 파일로는 teamagy가 실행되지 않는다. Claude 쪽 `proxy.apiKey`는 로그인이
만든 값을 유지한다(상태라인이 이 키로 status를 읽는다).

## 4. 상시 실행 — launchd + Herdr core 터미널 (macOS)

launchd가 감독 스크립트 `teamproxy-hc-server <풀>`을 띄우고, 그 스크립트가 프록시(`<풀> server`, TUI 대시보드)를
Herdr core(`hc`) 터미널 `<풀>-proxy` 안에서 돌린다. `hc`가 먼저 설치돼 있어야 한다(`command -v hc`).
2026-11-13부터 tmux는 쓰지 않는다(옛 `<풀>-tmux-server`·tmux 세션 `proxy`는 `update`가 감독자로 보지 않는다).
`hc`가 없는 맥은 대시보드 없이 `ProgramArguments`를 `[<홈 절대 경로>/.local/bin/<풀>, server]`로 두고(라벨은 `.<풀>`로 끝나게), 갱신은
`<풀> update --no-restart` 뒤 `<풀> restart`(서버를 끄면 launchd가 다시 띄운다) 또는 `launchctl kickstart -k gui/$(id -u)/<라벨>`로 한다.
`update`는 hc 터미널이 없으면 재시작 방법이 없다고 멈추기(`no_restart_method`) 때문이다. 이 구성에서 `kickstart -k`가 맞는 것은 launchd가
서버를 직접 돌리기 때문이고, 위 hc 구성에서는 `kickstart -k`가 감독 스크립트만 다시 띄우니 `<풀> restart`(= `hc kill <풀>-proxy`)를 쓴다.

감독 스크립트의 원본은 포크의 `scripts/teamproxy-hc-server` 하나다(시험 `test/hc-server-script.test.js`). 터미널이 끝나면
지우기 전에 종료 코드·살아 있던 시간·화면 마지막 다섯 줄을 launchd 로그에 남긴다. 30초 안에 끝나면(감독 밖 서버가 포트를 쥔
「already running」, 계정 0개 등) 헛돎으로 세어(`~/.local/state/teamproxy-hc-server/<풀>.spins`) 다시 띄우기 전 쉬는 시간을
10초부터 두 배씩 늘린다(상한 10분). 첫 헛돎과 10번째에 `SPINNING:` 한 줄이 찍히고, 오래 돈 뒤 끝나면 횟수를 지운다.

```sh
install -m 755 ~/src/teamproxy/scripts/teamproxy-hc-server ~/.local/bin/teamproxy-hc-server   # §1에서 받은 포크
[ -x ~/.local/bin/hc ] || echo "hc가 ~/.local/bin/hc에 없다: TEAMPROXY_HC를 plist EnvironmentVariables에 넣는다"

mkdir -p ~/.local/state/teamcodex ~/.local/state/teamagy ~/.local/state/teamgrok ~/.local/state/teambuild ~/Library/Logs
python3 - <<'PY'
import os, plistlib
from pathlib import Path
home = Path.home(); uid = os.getuid()
node_dir = str(Path(os.popen('command -v node').read().strip()).parent)
path_env = f"/opt/homebrew/bin:{home}/.local/bin:{node_dir}:/usr/local/bin:/usr/bin:/bin"
for label, pool, out in [
    ('com.local.teamclaude', 'teamclaude', home/'Library/Logs/teamclaude.log'),
    ('com.local.teamcodex',  'teamcodex',  home/'.local/state/teamcodex/server.log'),
    ('com.local.teamagy',    'teamagy',    home/'.local/state/teamagy/server.log'),
    ('com.local.teamgrok',   'teamgrok',   home/'.local/state/teamgrok/server.log'),
    ('com.local.teambuild', 'teambuild', home/'.local/state/teambuild/server.log'),
]:
    if not (home/'.local/bin'/pool).exists():   # teamagy·teamgrok·teambuild는 §1-3·§1-4·§1-5를 했을 때만
        continue
    p = home/'Library/LaunchAgents'/f'{label}.plist'
    p.parent.mkdir(parents=True, exist_ok=True)
    plistlib.dump({
        'Label': label,
        'ProgramArguments': [str(home/'.local/bin/teamproxy-hc-server'), pool],
        'RunAtLoad': True, 'KeepAlive': True, 'ThrottleInterval': 10,
        'ProcessType': 'Standard',
        'EnvironmentVariables': {'HOME': str(home), 'PATH': path_env},
        'StandardOutPath': str(out), 'StandardErrorPath': str(out),
    }, p.open('wb'))
    p.chmod(0o600); print('wrote', p)
PY
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.local.teamclaude.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.local.teamcodex.plist
[ -f ~/Library/LaunchAgents/com.local.teamagy.plist ] && launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.local.teamagy.plist
[ -f ~/Library/LaunchAgents/com.local.teamgrok.plist ] && launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.local.teamgrok.plist
[ -f ~/Library/LaunchAgents/com.local.teambuild.plist ] && launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.local.teambuild.plist
sleep 3
curl -s -o /dev/null -w 'claude %{http_code}\n' http://127.0.0.1:3456/teamclaude/status
curl -s -o /dev/null -w 'codex  %{http_code}\n' http://127.0.0.1:3457/teamclaude/status
curl -s -o /dev/null -w 'agy    %{http_code}\n' http://127.0.0.1:3458/teamclaude/status   # teamagy를 했을 때
curl -s -o /dev/null -w 'grok   %{http_code}\n' http://127.0.0.1:3459/teamclaude/status   # teamgrok을 했을 때
curl -s -o /dev/null -w 'cursor %{http_code}\n' http://127.0.0.1:3460/teamclaude/status   # teambuild를 했을 때
teamclaude status; teamcodex status; teamagy status
```

운영 요령:
- 재시작은 `<풀> restart`(예: `teamclaude restart`). 감독을 거친다: 요청 0과 drain을 최대 15초 기다린 뒤 `hc kill <풀>-proxy`로
  그 터미널을 끝내고(launchd가 다시 띄움) 새 서버가 뜰 때까지 기다린다. 부른 터미널에서 서버를 띄우지 않는다(감독이 없는 손 서버만
  예전처럼 그 터미널에서 다시 띄운다). `hc kill <풀>-proxy`를 직접 쳐도 같지만 drain이 없다. `<풀> stop`은 KeepAlive가 곧 다시
  띄우므로 거절하고 끄는 줄(`launchctl bootout gui/<uid>/<라벨>`)을 알려 준다. 풀로 띄운 Claude·Codex 세션 안에서는 `restart`·`stop`을
  거절하니 별도 터미널에서 친다. 감독을 알아보는 규칙과 생명주기 세부는 저장소 `CLAUDE.md` 「Server lifecycle」.
  재시작하면 그 풀을 거치던 응답이 끊기니(teamcodex면 돌고 있는 Codex 대화) 쉴 때 한다.
- `enable|disable|priority|login|import|remove|reauth`는 살아 있는 서버에 즉시 반영되므로 재시작 불필요. 그 밖의 설정 키를 고쳤으면 `<풀> restart`.
- 대시보드: `hc attach teamclaude-proxy` / `hc attach teamcodex-proxy` / `hc attach teamagy-proxy`, `Ctrl+\`로 분리.
  보기만 할 때는 `hc read <풀>-proxy`. TUI에서 `q`는 서버 종료(launchd가 재기동).

## 5. Claude 상태라인 + 계정 선택기 (포크의 statusline/)

`teamclaude`가 PATH에 있고 계정이 하나 이상 있어야 installer가 진행된다(§1-2·§2 완료 후).

```sh
cd ~/src/teamproxy/statusline && NO_PROBE=1 NO_RELOAD_PATCH=1 ./install.sh   # §1에서 받은 포크
```

- `NO_PROBE=1`·`NO_RELOAD_PATCH=1`: `probe` 명령과 reload 패치는 karpeleslab 원본용이다. 포크
  빌드에는 그 명령이 없고 enable/disable/priority가 이미 라이브 반영된다.
- 설치되는 것: `~/.claude/statusline-teamclaude.mjs`·`statusline-wrapper.mjs`·`teamclaude-render.mjs`(= `src/hud/render.js`)·
  `statusline-autoupdate.sh`·`teamclaude-selector.sh`, `settings.json`의 `statusLine`(설치한 Node로 래퍼를 실행; Python은 필요 없음),
  셸 rc의 `claude` 함수 블록(`teamclaude`와 같이 하단 줄 붙은 Claude Code, `claude N`은 N번 계정 고정).
  같은 블록은 §1·§1-3~1-5의 풀 래퍼가 있으면 `codex`·`grok`·`agy`·`cursor`·`cursor-agent`도 `teamcodex`·`teamgrok`·
  `teamagy`·`teambuild`로 넘긴다(인자 없음·옵션은 하단 줄, 첫 낱말은 `-- …`, `update`·`login`·`logout`은 진짜 CLI, 2026-11-13).
  래퍼를 나중에 만들었으면 새 셸부터 먹는다.
- 자동 업데이트는 기본 꺼짐(`~/.claude/teamclaude-statusline-config.json`의 `autoUpdate: false`).

Claude Code 설정에 도구 검색을 켠다(비 Anthropic base URL에서는 기본 꺼져 있어 MCP 도구
정의가 매 요청 27만 토큰을 먹는다):

```sh
python3 - <<'PY'
import json, os
p = os.path.expanduser('~/.claude/settings.json'); d = json.load(open(p))
d.setdefault('env', {})['ENABLE_TOOL_SEARCH'] = 'true'
json.dump(d, open(p, 'w'), indent=2, ensure_ascii=False); print(d['env'])
PY
```

새 셸을 열고 `type claude`(풀 래퍼가 있으면 `type codex grok agy cursor cursor-agent`도)가 함수로 나오는지, `claude`를 띄웠을 때 Claude Code 아래 하단 줄(Herdr 분할 창)에
계정별 Ses/Wk/Fbl 막대가 그려지는지(Claude 안의 상태줄에는 모델 줄만) 확인한다.

## 6. Codex 상태라인 (teamcodex) 확인

§1에서 이미 설치됐다. 확인만 한다:

```sh
cd ~/some-project && teamcodex # Codex 화면 아래 하단 줄(Herdr 안이면 분할 창, 밖이면 새 hc 터미널)
```

`teamcodex`는 `--dangerously-bypass-approvals-and-sandbox` 같은 Codex 인자를 그대로 넘긴다.
Herdr 밖에서 띄운 것은 hc 터미널이라 `Ctrl+\`로 떼어도 계속 돌고 `hc attach <주소>`로 다시 붙는다.

teamagy를 설치했다면:

```sh
teamagy -p "Reply with exactly: OK" --model gemini-3.8-flash-medium   # 프록시를 거친 agy 응답
cd ~/some-project && teamagy                                         # agy 화면 + 하단 계정 줄(Gemini 5h·7d, 3p)
```

teamgrok을 설치했다면:

```sh
teamgrok -p "Reply with exactly: OK"                                 # 프록시를 거친 grok 응답
cd ~/some-project && teamgrok                                        # grok 화면 + 하단 계정 줄(RL 사용률, 등급)
```

teambuild를 설치했다면:

```sh
teambuild -p "Reply with exactly: OK" --trust                       # 프록시를 거친 cursor-agent 응답
teambuild --list-models | head -3                                   # 모델 목록도 프록시를 거친다
cd ~/some-project && teambuild                                      # cursor-agent 화면 + 하단 계정 줄(Use 사용량, 요금제)
```

## 7. 최종 점검표

- [ ] `grep -c isOverloadEvent ~/.local/share/teamcodex-global/lib/node_modules/teamcodex/src/server.js` ≥ 1 — 포크에만 있는 수정이 들어 있다(원본이면 0). `npm ls -g --prefix ~/.local/share/teamcodex-global`은 `teamcodex@<판>`(포크 `package.json`의 `version`)
- [ ] `buildCodexProxyArgs`가 `chatgpt_base_url` 옵션을 추가하지 않음 — 포크의 `test/codex.test.js`, `test/codex-run.test.js`로 검증
- [ ] `launchctl list | grep -E 'teamclaude|teamcodex|teamagy|teamgrok|teambuild'` 설치한 풀 수만큼(기본 두 줄), 상태 0
- [ ] `teamclaude status`·`teamcodex status`에 계정이 보이고 `curl` status 200
- [ ] `claude -p "OK" --model claude-fable-5-1` 응답, 하단 상태라인 표시
- [ ] `teamcodex` 실행 시 하단 상태줄 표시
- [ ] `teamagy status`에 계정이 보이고 `teamagy -p …`가 응답(teamagy를 했을 때)
- [ ] `teamgrok status`에 계정이 보이고 `teamgrok -p …`가 응답(teamgrok을 했을 때)
- [ ] `teambuild status`에 계정이 보이고 `teambuild -p …`가 응답(teambuild를 했을 때)
- [ ] `~/.config/teamclaude.json`·`teamcodex.json`·`teamagy.json`·`teamgrok.json`·`teambuild.json`이 0600이고 어떤 git 저장소에도 없음

## 8. 최신판으로 갱신 — `<풀> update`

설치한 뒤 포크 main이 바뀌면 풀 명령 하나로 갱신한다. 맥(launchd + hc 터미널)과 Linux(systemd 사용자 서비스) 모두 같은 명령이다.

```sh
teamclaude update --dry-run      # 무엇을 바꾸고 무엇을 다시 띄울지만 본다
teamclaude update                # 이 풀의 설치본 하나
teamcodex update --all           # 이 기계에서 찾은 설치본 모두
teamagy update --ref <브랜치|태그|커밋> --wait 900 --json
```

| 옵션 | 뜻 |
|---|---|
| (없음) | 그 풀의 서버가 실제로 돌고 있는 설치본(`ps -ww`로 본 서버 명령의 경로)을 갱신한다. 서버가 없으면 명령을 실행한 설치본 |
| `--all` | 다섯 풀 서버의 설치본, `~/.local/share/*/lib/node_modules/teamcodex`, 명령을 실행한 설치본을 모두 |
| `--dry-run` | 바꿀 파일 수와 재시작 방법만 출력한다(포크 `fetch`는 한다) |
| `--no-restart` | 파일만 바꾼다. 다음 재시작 때 반영된다(나중에 `update`를 다시 돌리면 옛 코드로 도는 서버만 다시 띄운다) |
| `--ref` | 기본 `main`. `origin/<브랜치>`가 있으면 그것, 없으면 태그·커밋 |
| `--wait` | 진행 중 요청이 0이 되기를 기다리는 최대 초(기본 600) |
| `--json` | 사람용 줄은 stderr, stdout 끝 줄에 `{"ok":…,"installs":[…]}` |

설치본마다 하는 일:

1. 받기: `~/src/teamproxy`가 있으면 그 클론(깨끗하고 그 브랜치에 있을 때만 fast-forward), 없으면
   `~/.cache/teamproxy-update`에 clone. 설치할 내용은 대상 커밋의 `git archive`라 클론의 수정 중 파일은 섞이지 않는다.
   `~/src/teamproxy`의 origin이 포크가 아니면 경고한다(`--json`의 `warnings: ["origin_not_fork"]`). 그 저장소의 커밋을 그대로 설치하니 확인한다.
2. 로컬 수정 검사: 설치본 `src/`의 파일(`__pycache__`·`.pyc` 제외)마다 git blob id가 포크 이력에 있는지 본다. 이력은 대상 커밋,
   `origin/main`, 그리고 그 설치본에 마지막으로 설치한 커밋(`<설치본>/.teamproxy-commit`, `--ref <기능 브랜치>`로 올렸어도 다음 main 갱신이 막히지 않게)이다.
   없는 파일이 하나라도 있으면 그 목록을 보이고 멈춘다(`local_changes`, 아무것도 바꾸지 않는다).
   파일이 같고 서버의 `x-teamcodex-source-hash`도 같으면 "이미 최신"이다. 파일만 같고 서버가 옛 코드로 돌면 재시작만 한다.
3. 재시작 방법 확인: 감독자가 다시 띄워 주는 풀만 재시작한다. Linux는 systemd 사용자 단위 `<풀>`이 active일 때 `systemctl --user restart <풀>`만,
   맥은 hc 터미널 `<풀>-proxy`가 살아 있고 launchd 작업(라벨이 `.<풀>`로 끝나거나 그 프로세스가 `teamproxy-hc-server <풀>`)이 떠 있을 때
   `hc kill <풀>-proxy`로 그 터미널을 끝낸다(launchd가 다시 띄운다). 옛 tmux 세션 `proxy`는 2026-11-13부터 감독자로 보지 않는다. 없으면 바꾸기 전에 멈춘다(`no_restart_method`. `--no-restart`로 파일만 바꾸고 손으로 다시 띄운다).
4. 잠금: `<설치본>/.update.lock`(pid). 살아 있는 다른 update가 쥐고 있으면 멈춘다(`locked`), 죽은 pid의 잠금은 넘겨받는다.
5. 요청 0 대기와 drain(runbook [teamcodex-runtime-deployment](../runbooks/teamcodex-runtime-deployment.md)의 순서):
   감독자의 `x-teamcodex-active-requests`(없는 옛 서버는 계정 `inflight` 합)가 2초 간격 두 번 연속 0이 되면
   `POST /teamclaude/deployment/drain`(lifecycle id + `x-api-key`, 15초 뒤 자동 해제)으로 새 요청을 503으로 돌린다. 그 순간 진행 중이 0이 아니면
   drain을 풀고 다시 기다린다. `--wait`를 넘기면 "진행 중 요청 N개"를 보이고 아무것도 바꾸지 않고 멈춘다(`wait_timeout`).
   그 풀을 다른 세션·에이전트가 계속 쓰고 있으면 0이 오지 않으니 그들이 쉴 때 다시 실행한다. 재시작 직전에 풀마다 다시 확인한다.
6. 백업과 덮기: 새 판을 같은 폴더의 `src.new-<YYYYMMDD-HHMMSS>`에 먼저 다 복사한 뒤 이름 바꾸기 두 번(`src`→`src.pre-…`, `src.new-…`→`src`)만 한다.
   `package.json`도 같은 방식(`package.json.pre-…`). 대상 `package.json`에 런타임 의존성이 있으면 덮지 않는다.
7. 다시 띄우기와 확인: 새 서버 pid가 뜰 때까지(최대 120초) 기다린 뒤 `<풀> status --json`이 `ok`·`running`,
   계정 이름·활성 상태가 설정 파일과 같은지(이름으로 맞춰 보니 차례는 따지지 않는다), 모델 목록이 200인지 본다. 모델 목록은 갱신 **전에도** 200이던 풀만 요구한다.
   - Claude `GET /v1/models` + `anthropic-version: 2023-06-01`, Codex `GET /codex/models?client_version=<codex --version>`,
     agy `POST /v1internal:fetchAvailableModels`, grok `GET /v1/models`, cursor `POST /aiserver.v1.DashboardService/GetMe`(Connect JSON)
8. 확인이 실패하면 새 판을 `src.failed-…`·`package.json.failed-…`로 옮기고 백업을 제자리로 돌린 뒤, 이미 재시작한 풀만 다시 띄운다
   (`restored`, 종료 코드 1). 되돌리기도 실패하면 `restore_failed`와 설치본 상태(`state`)를 낸다. 파일은 그대로이고 재시작만 실패했으면 `restart_failed`.
9. 백업(`src.pre-*`·`package.json.pre-*`·`*.failed-*`)은 종류마다 최근 2개만 남긴다.

설치본이 모두 성공하면(이미 최신이어도) 기계마다 한 번, **상태줄 자산도 함께 맞춘다**(§5가 깐 `~/.claude` 사본, install.sh처럼 `CLAUDE_DIR`가 있으면 그 폴더 — `CLAUDE_CONFIG_DIR`는 보지 않는다):
`teamclaude-render.mjs`(← `src/hud/render.js`)·`statusline-teamclaude.mjs`·`statusline-wrapper.mjs`·`teamclaude-selector.sh`·
`statusline-autoupdate.sh`를 대상 커밋의 것으로. 상태줄(Node 판이나 2026-11-29 전의 Python 판)이 없는 기계는 아무것도 만들지 않는다.
깔린 파일이 포크 이력에 있는 판일 때만 바꾸고, **손으로 고친 파일은 그대로 두고** 한 줄로 알린다(update는 실패하지 않는다).
바꾼 파일은 `<파일>.pre-<시각>`으로 백업(파일마다 2개), 권한은 install.sh와 같고(선택기·render 644, 나머지 755), 끝나면
`teamclaude-statusline-installed-sha`에 대상 커밋을 적는다(손으로 고친 파일이나 대상 커밋에 없어 건너뛴 파일이 남으면 적지 않는다).
아직 Python 판을 쓰는 기계(`settings.json`의 `statusLine.command`가 `statusline-wrapper.py`)는 Node 파일이 다 깔린 뒤 그 명령만
`'<PATH의 node>' '<폴더>/statusline-wrapper.mjs'`로 바꾼다(`settings.json.bak-<시각>`, 나머지 키는 그대로). 옛 `.py` 사본은 그다음
update에서(설정이 이미 Node를 가리킬 때) 지운다 — 바꾸기 전에 뜬 Claude Code가 옛 명령을 부를 수 있어서다. 2026-11-29 전 설치본이 돌리는
첫 update는 옛 코드라 설정을 바꾸지 못하고, 그다음 update(또는 `statusline/install.sh`)가 바꾼다.
셸 rc·`teamclaude-statusline-config.json`은 건드리지 않는다. `--dry-run`은 바꿀 파일과 설정 전환만 보이고, `--json`에는 `statusline` 항목이 붙는다.

Ctrl-C·SIGTERM으로 끊으면 덮은 뒤일 때 옛 파일로 되돌리고 이미 재시작한 풀을 다시 띄운 뒤 끝낸다(종료 코드 130, `interrupted_restored`).

한 설치본을 여러 풀이 같이 쓰면(예: `teamcodex-global` 하나로 teamclaude·teamcodex) 그 풀들을 모두 다시 띄운다.
셀비 앱 모드 설치본(`~/.local/share/teamproxy-app`, launchd `kr.selvi.teamproxy.*`)은 건드리지 않고 안내만 한다. 그건 앱이 고정 묶음으로 갱신한다.
git 클론(`.git`이 있는 폴더)도 설치본이 아니라 건너뛴다.

`--ref`로 `update` 명령이 없는 옛 판(이 명령이 생기기 전 커밋)으로 내리면 그 설치본에서는 이 명령이 사라진다. 그때는 경고를 내고,
다음 갱신은 다른 설치본의 `update`나 §8-1 손 절차로 한다.

다시 띄우는 동안 그 프록시를 거치던 스트림은 끊긴다. drain 동안(최대 15초) 새 요청은 503 + `retry-after: 1`을 받는다.

### 8-1. 손 절차 (비상용)

`update`를 쓸 수 없을 때(이 명령이 없는 옛 설치본을 처음 올릴 때 등)만 쓴다. `<설치본>`은 서버의 실제 경로로 확인한다
(`ps -ww -o command= -p <pid>`, pid는 `<설정>.server.json`. `-ww` 없이 보면 경로가 잘린다).

```sh
git -C ~/src/teamproxy pull --ff-only
cd <설치본>/src && for f in $(find . -type f ! -path '*__pycache__*'); do
  [ -n "$(git -C ~/src/teamproxy log origin/main --find-object=$(git hash-object "$f") -1 --format=%h)" ] || echo "로컬 전용: $f"
done                                    # 하나라도 나오면 멈춘다
d=$(date +%Y%m%d)
cp -a <설치본>/src <설치본>/src.pre-$d && cp <설치본>/package.json <설치본>/package.json.pre-$d
rsync -a --delete ~/src/teamproxy/src/ <설치본>/src/ && cp ~/src/teamproxy/package.json <설치본>/package.json
curl -s -D - -o /dev/null http://127.0.0.1:<포트>/teamclaude/status | grep -i x-teamcodex-active-requests   # 0일 때
hc kill <풀>-proxy                      # 맥. Linux는 systemctl --user restart <풀>
<풀> status --json                      # ok:true, 계정 수·이름·활성 상태가 전과 같은지
curl -s -o /dev/null -w '%{http_code}\n' -H 'anthropic-version: 2023-06-01' http://127.0.0.1:3456/v1/models   # 200
```

확인이 실패하면 `src`·`package.json`을 `.pre-$d`로 되돌리고 같은 방법으로 다시 띄운다.

## 9. 원격 접속 — 아이폰·다른 기기에서 풀 쓰기 (`<풀> remote`)

프록시는 `127.0.0.1`에서만 받고, 원격은 `tailscale serve`(tailnet 안에서만 열리는 HTTPS, 인증서 정상)가 앞에 선다.
Funnel(공개 주소)은 쓰지 않는다. 풀마다 원격 포트가 정해져 있다.

| 풀 | 로컬 | 원격 주소 |
|---|---|---|
| teamclaude | 3456 | `https://<기계>.<tailnet>.ts.net:8456` |
| teamcodex | 3457 | `…:8457` |
| teamagy | 3458 | `…:8458` |
| teamgrok | 3459 | `…:8459` |
| teambuild | 3460 | `…:8460` |

### 9-1. 켜기·끄기·토큰

```sh
teamclaude remote on          # 토큰(32바이트)을 만들고, 허용 로그인 = 이 기계의 Tailscale 로그인, serve를 켠다
teamclaude remote status      # 켬/끔, 주소, serve 상태, 허용 로그인 (토큰은 찍지 않는다)
teamclaude remote token       # 토큰 보기 — 이 기계 터미널에서만
teamclaude remote token --rotate   # 새 토큰. 옛 토큰은 바로 막힌다(재시작 없음)
teamclaude remote off         # 원격 요청 거절 + serve 끔
```

- 원격 요청(serve가 붙이는 `Tailscale-User-Login`·`X-Forwarded-For`가 있는 요청)은 **토큰**(`x-api-key: <토큰>` 또는
  `Authorization: Bearer <토큰>`)과 **허용 로그인**(`remote.allowLogins`, 설정 파일에서 더할 수 있다)이 둘 다 맞아야 한다.
  틀리면 401/403이고 연속 실패는 점점 늦게 답한다. 헤더 없는 루프백 요청은 예전 그대로다.
- 원격 토큰을 가져도 운영 경로(`/teamclaude/reload`·`rotate`·`accounts/sync`·reset-credit·drain)는 로컬에서만 된다.
- serve 표시가 붙은 HTTP/2(cursor 풀의 h2c 길)는 토큰이 있어도 거절한다 — h2는 이 기계의 cursor-agent 전용이다.
- 로컬에서도 `/teamproxy/*`는 `Host`가 루프백 이름(`127.0.0.1`·`localhost`·`[::1]`)일 때만 받고, 다른 사이트에서 온
  POST(`Origin`·`Sec-Fetch-Site`)는 거절한다.
- `remote on`은 원격을 모르는 옛 서버가 떠 있으면 거절한다. 먼저 `<풀> update`로 올린다.
- 설정의 `proxy.host`가 없거나 `0.0.0.0`이면 `remote status`가 경고한다. `"proxy.host": "127.0.0.1"`로 두고 `<풀> restart`.
- 맥의 `tailscale` 명령은 `/Applications/Tailscale.app/Contents/MacOS/Tailscale`을 쓴다(`TEAMPROXY_TAILSCALE_BIN`으로 바꿀 수 있다).

### 9-2. 아이폰에서

1. 아이폰에 **Tailscale 앱**을 깔고 프록시 PC와 **같은 계정**으로 로그인한다(둘 다 로그인돼 있어야 한다).
2. 사파리에서 `https://<기계>.<tailnet>.ts.net:8456/teamproxy/hud`를 연다. 처음 한 번 토큰을 넣으면 그 브라우저에만
   저장된다. 계정은 프록시가 고르는 차례로 놓이고(순번 배지 `#n`, 같은 값은 같은 번호), 계정마다 5h·7d·Fable 막대, 상태,
   켜기·끄기·「이 계정 쓰기」(순서는 그대로 두고 그 계정을 지금 쓰기, 고른 계정 카드에는 「수동」과 「자동으로」) 단추,
   「사용량 다시 불러오기」가 있고 10초마다 새로 고친다(= `<풀> enable|disable|use|reload`). 공유 → 홈 화면에 추가로 앱처럼 쓸 수 있다.
3. **API 주소와 키를 바꿀 수 있는 앱**(Anthropic·OpenAI 호환 클라이언트, 셀비 「원격 프록시」)은 주소에
   `https://<기계>.<tailnet>.ts.net:8456`(Codex 풀은 `:8457`), 키 칸에 토큰을 넣는다. `http://` 평문 주소는 쓰지 않는다.
   원격 `/byok`(셀비 「원격 프록시」의 Claude 글 AI)는 **이 기계 BYOK가 켜져 있어야 한다**(설정 `byok.enabled`·`byok.apiKey` 뒤 `teamclaude restart`). 토큰만 보내면 프록시가 BYOK 키를 넣어 주고, 꺼져 있으면 409 `byok_off`.

자료 API: `GET /teamproxy/status`(토큰. 로컬은 `proxy.apiKey`도 된다) — `{pool, version, accounts:[{n, name, tag, enabled, active, priority,
order, rank, state, usable, session, weekly, fable, thirdParty, end, stale}], requests:{active}, updatedAt}`. `accounts`는 설정 파일
차례(`n` 순)로 놓이고, 프록시가 고르는 차례는 `order`(1이 먼저), `rank`는 순번 배지 번호(같은 값은 같은 번호, 순번 없으면 `null`)다.
화면은 `order`로 정렬해 그린다. `status --json`·`accounts --json`의 `accounts`도 같은 약속이다. `usable`은 지금 고를 수
있는지(`state`는 `busy`가 `limit`보다 앞서니 임계에 닿은 계정도 요청 중이면 `busy`다). 막대는 `{pct, resetsAt}`이고
풀에 없는 칸은 `null`(grok·cursor는 `session` 하나, Fable은 Claude만, `thirdParty`는 agy의 Claude/GPT 묶음,
`end`는 기록된 구독 끝 날짜). 동작: `POST /teamproxy/accounts/<n>/enable|disable`,
`POST /teamproxy/accounts/<n>/priority` 본문 `{"priority": 1}`·`{"priority": "top"}`(다른 모든 계정 앞) 또는 `{"priority": "auto"}`
(응답 `tiedWith`는 같은 값을 가진 다른 계정 이름), `POST /teamproxy/reload`
(로컬에서도 `proxy.apiKey`나 토큰이 필요하다. 키가 하나도 없는 설정에서만 로컬은 키 없이 된다). `<n>`은 `<풀> accounts`의 번호다.

### 9-3. Ovis 탭으로 하단 표시줄 보기

Ovis(폰 화면)는 Herdr 터미널을 탭으로 보여 준다. 하단 표시줄을 hc 터미널로 따로 띄운다:

```sh
hc run --bg --no-parent --name teamproxy-hud -- \
  node ~/.local/share/teamclaude-global/lib/node_modules/teamcodex/src/hud/footer.js --pool claude --plain
# Codex 풀: node ~/.local/share/teamcodex-global/lib/node_modules/teamcodex/src/hud/footer.js --pool codex --plain
# (agy·grok·cursor는 그 풀 설치본의 footer.js에 --pool agy·grok·cursor)
```

하단 줄 실행기가 Herdr 분할 창에 띄우는 것과 같은 Node 프로그램(`src/hud/footer.js`)이다. `--once` 없이 띄우면 2초마다 다시 그리고
키(↑/↓·Enter·0·e·R)도 받는다. `--plain`은 색을 뺀다. 설정은 그 풀의 기본 파일(`~/.config/team<풀>.json`)을 읽고, 다른 파일이면
`--config <경로>`. `--parent-pid`를 주지 않으니 Codex의 `Cache last` 줄은 없다. 이 기계의 `hc-sweep`이 닫지 않게 이름을 `~/.claude-tasks/keep`에 넣는다.

### 9-4. 다른 기계의 풀 쓰기 — 클라이언트 모드 (`teamclaude remote use`, 맥·리눅스·Windows)

Windows 설치(`teamclaude.cmd`)와 Windows에서만 다른 것은 §9-5.

자기 계정 없이 풀 기계(예: 주 작업 맥)의 Claude 풀을 쓰는 기계. 같은 node 코드라 세 OS에서 똑같이 돈다.
Claude Code는 API 키 모드로 `ANTHROPIC_BASE_URL=<풀 주소>`, `ANTHROPIC_API_KEY=<원격 토큰>`을 받는다(`ANTHROPIC_AUTH_TOKEN`·
`CLAUDE_CODE_OAUTH_TOKEN`은 뺀다). 「이 API 키를 쓸까?」가 안 뜨게 키 끝 20자를 `~/.claude.json`
(`CLAUDE_CONFIG_DIR`가 있으면 그 안)의 `customApiKeyResponses.approved`에 한 번 넣는다(원자적 쓰기, 다른 칸 그대로).
이 기계에서는 로컬 서버를 찾거나 띄우지 않는다.

**풀 기계에서** (한 번): `teamclaude remote on` → `teamclaude remote token`으로 토큰을 보고 안전한 길로 옮긴다.
쓰는 기기의 Tailscale 로그인이 풀 기계와 다르면 풀 기계 설정 `remote.allowLogins`에 더한다.
tailnet 밖 기기(SSH 터널·hosts로 그 이름을 잇는 경우)의 연결은 기계마다 따로 맞춘다 — 이 절 밖이다.

**쓰는 기계에서 켜기** (토큰은 명령줄·화면·로그에 안 나온다. 넣기 전에 원격을 한 번 불러 맞는지 본다):

```sh
teamclaude remote use https://<풀 기계>.<tailnet>.ts.net:8456 --token-file token.txt   # 그다음 token.txt를 지운다
teamclaude remote use https://<풀 기계>.<tailnet>.ts.net:8456   # 또는 토큰을 붙여 넣기(화면에 안 보임)·파이프
teamclaude remote use          # 지금 설정 보기 (토큰은 안 보임)
teamclaude remote use --off    # 끄기 = 되돌리기 (설정의 client 칸을 지움)
```

- 설정은 `teamclaude.json`의 `"client": {"url", "token"}`(유닉스 0600. Windows는 0600이 무시되고 `%USERPROFILE%\.config`의 상속 ACL — 그 사용자·SYSTEM·Administrators — 을 따른다). 주소는
  `https://` 원점만(경로 없음. 평문 `http://`는 루프백만). 로컬 계정이 있는 설정·Claude 풀이 아닌 주소(`:8457` 등)·
  안 닿는 주소는 거절하고 저장하지 않는다(연결 전에 저장만 하려면 `--no-check`).
- 쓰기: `teamclaude`(대화형) · `teamclaude -p "…"`·`--model …` 등 Claude 옵션 · `teamclaude -- mcp list`(Claude 하위 명령).
  승인 생략(`--dangerously-skip-permissions`)은 로컬 풀과 같은 규칙으로 붙는다.
- 관리(원격 풀 전체에 적용): `status`·`accounts`(원격 표: 번호·이름·상태·주간·Fable·5시간·우선·`*` 지금 계정·처리 중 요청,
  `status --json`은 원격 응답 그대로에 `ok`·`running`·`remote`를 얹은 것, `accounts --json`은 `ok`·`running`·`remote`·`pool`·`accounts`
  다섯 칸) · `reload` · `enable|disable <번호|이름>` · `priority <번호|이름> <n|top|auto>` · `use <번호|이름|auto>`
  (순서는 그대로 두고 그 계정을 지금 쓰기, 못 쓰게 되거나 `auto`면 자동 순서로; 표에 `(수동)`)(이름은 앞부분만
  써도 하나로 정해지면 된다) · `restart` = 이 기계에 서버가 없으니 원격 reload로 대신한다(원격 풀 재시작은 원격 API에 없고,
  하면 그 기계 세션이 모두 끊긴다).
- 여기서 못 하는 것(`login`·`logout`·`import`·`remove`·`server`·`stop`·`env`·`remote on|off|token` …)은 한국어 안내와
  종료 1. `update`(`--dry-run`·`--ref`·`--json`)는 이 기계에서 돈다(설치본을 덮고, 다시 띄울 로컬 풀이 없으면 「다시 띄울 풀: 없음」.
  원격 풀 서버는 그대로). 원격에 못 닿으면 한 줄(연결 실패·401 토큰·403 허용 로그인·원격 꺼짐)과 종료 1.
- 맥·리눅스 sh 래퍼(§1-2)는 그대로 쓴다. 하단 줄(Herdr 분할)은 읽을 로컬 서버가 없어 클라이언트 모드에서는 조용히 띄우지
  않는다(원격 표는 `teamclaude status`). 이 기계에 `statusline/`의 Claude 상태줄을 깔았으면, 로컬 서버가 없을 때 쓰는 `teamclaude status --json`이 원격 응답을
  주고 상태줄이 그 모양을 알아본다(5h·주간·Fable·구독 끝·지금 계정·5시간 창 없음·`no mythos-5.2`/`mythos-5.2 here` 모델 꼬리표, 오래된 값의 나이는 모름). 그리기마다 원격을 한 번 부른다(캐시 TTL 안이면 안 부름).
- 토큰은 Claude Code 자식 환경의 `ANTHROPIC_API_KEY`로 Claude가 띄우는 도구·MCP 서버·셸에 그대로 물려진다(API 키 모드의 성질).
  Claude가 `env`를 돌리면 대화 기록에 남을 수 있으니, 새면 풀 기계에서 `remote token --rotate` 뒤 `remote use`로 다시 넣는다.

- 손으로 넣어 둔 Claude Code `settings.json`의 `env.ANTHROPIC_BASE_URL`·`env.ANTHROPIC_API_KEY`가 있으면 그 값이 이 명령보다 이긴다.
  클라이언트 모드로 옮길 때 그 두 칸을 지운다.
- 시험: `test/remote-client.test.js`(가짜 원격 서버, 실제 외부 호출 없음).

**Codex·agy·grok 풀도 같다** (2026-12-05): `teamcodex`·`teamagy`·`teamgrok remote use https://<풀 기계>.<tailnet>.ts.net:<8457|8458|8459>`.
명령·거절·관리 명령은 위와 같고 이름만 그 풀의 것이다(설정은 그 풀의 `team<풀>.json`에 `client`와 `provider`). 표의 칸은 풀마다
다르다(Codex 주간·5시간, agy 주간·5시간·3p, grok RL). 다른 점:

- **먼저 그 풀의 상주 서버를 내린다**(네 풀 모두): 클라이언트 모드에서는 `server`가 거절(종료 1)되어 launchd KeepAlive·systemd·
  Windows 예약 작업이 끝없이 다시 띄우고, `stop`·`restart`도 원격 쪽으로 바뀐다. 그래서 `remote use`는 그 풀의 감독이나 이 설정의
  서버가 있으면 저장하지 않고 끄는 줄을 보인다. 모두 다음 로그인·재부팅에도 꺼진 채로 남는 줄이다 — macOS `launchctl bootout
  gui/$UID/<라벨> && launchctl disable gui/$UID/<라벨>`(bootout만으로는 다음 로그인에 plist가 다시 올라온다), Linux `systemctl
  --user disable --now <풀>`, Windows `schtasks /Change /TN <풀> /Disable`(꺼진 작업은 남아 있어도 감독으로 치지 않는다), 손으로
  띄운 서버는 `<풀> stop`. 그 줄을 따른 뒤 `remote use`를 다시 하면 된다. 로컬 풀로 되돌릴 때는 `remote use --off` 뒤 macOS
  `launchctl enable gui/$UID/<라벨> && launchctl bootstrap gui/$UID ~/Library/LaunchAgents/<라벨>.plist`, Linux `systemctl --user
  enable --now <풀>`, Windows `schtasks /Change /TN <풀> /Enable`. Windows 설치기도 클라이언트 설정이면 그 풀의 작업을 만들지 않는다.

- `run`은 이 기계 `127.0.0.1`의 임의 포트에 그 실행 동안만 사는 중계를 열고, CLI는 그 중계를 풀로 안다(Codex `-c model_provider`,
  agy `CLOUD_CODE_URL`, grok `GROK_CLI_CHAT_PROXY_BASE_URL`). 중계가 원격 토큰을 붙이고 CLI 자신의 `authorization`·`x-api-key`는
  뗀다. 그래서 토큰은 CLI의 환경·인자·화면에 들어가지 않는다(Claude Code의 API 키 모드와 다른 점). CLI가 끝나면 중계도 닫힌다.
- agy·grok은 이 기계에서 CLI 자체 로그인을 한 번 해 둬야 한다(그 CLI가 로그인 없이 안 뜬다. 요청의 계정 토큰은 풀이 바꿔 끼운다).
- 이 기계의 상태줄·하단 줄은 없다(읽을 로컬 서버가 없다). Codex 비정상 종료 뒤 자동 이어 하기도 없다(그 영수증은 풀 기계에 있다).
- Cursor(`teambuild`)는 안 된다: 에이전트 흐름이 HTTP/2(h2c)라 tailscale serve가 풀 기계의 감독 프로세스까지 실어 주지 않는다.
  `teambuild remote use`는 거절하고 종료 1.
- 시험: `test/remote-client-pools.test.js`(가짜 원격·가짜 CLI로 중계를 거친 스트리밍과 토큰 미노출).

### 9-5. Windows — `teamclaude.cmd`와 Windows에서만 다른 것

**Windows 설치는 [INSTALL-WINDOWS.md](INSTALL-WINDOWS.md)의 설치기**(`scripts/install-win.mjs`)가 기본이다 — 원격 풀 모드도
`--remote <주소> --token-file <파일>`로 같은 설치기가 한다. 아래는 그 전부터 있던 teamclaude 한 개짜리 손 설치(원격 풀용)이고,
설치기는 이 손 설치의 `teamclaude.cmd` shim을 넘겨받는다(백업 `*.bak-install-<날짜>`).

Windows 쪽은 따로 된 파일에만 있다: 래퍼 틀 `scripts/win32/teamclaude.cmd`, 진입점 `src/teamclaude-win32.js`, Windows 동작
`src/win32.js`(공통 코드는 `src/platform.js` 한 곳에서 고른다). 맥·리눅스 sh 래퍼(§1-2)와 그 경로는 이 파일들을 쓰지 않는다.
관리자 권한·PowerShell 실행 정책 변경이 필요 없다. Node 26+(`node`가 PATH에)와 Claude Code 네이티브 설치
(`%USERPROFILE%\.local\bin\claude.exe`)가 있어야 한다.

```powershell
git clone https://github.com/cineraria01/teamproxy.git "$env:USERPROFILE\.local\share\teamproxy"
# PATH에 이미 있는 %USERPROFILE%\.local\bin에 한 줄짜리 shim. 래퍼 본문은 저장소의 scripts\win32\teamclaude.cmd (git pull로 같이 갱신)
'@call "%USERPROFILE%\.local\share\teamproxy\scripts\win32\teamclaude.cmd" %*' |
  Set-Content -Encoding ascii "$env:USERPROFILE\.local\bin\teamclaude.cmd"
where.exe teamclaude          # %USERPROFILE%\.local\bin\teamclaude.cmd 가 나와야 한다 (없으면 그 폴더를 PATH에)
# 토큰 파일은 UTF-8/ASCII로 (메모장 기본값 그대로. PowerShell이면 Set-Content -Encoding ascii)
teamclaude remote use https://<풀 기계>.<tailnet>.ts.net:8456 --token-file "$env:USERPROFILE\token.txt"
Remove-Item "$env:USERPROFILE\token.txt"
teamclaude status
teamclaude                    # Claude Code (원격 풀)
```

- 인자 규칙은 sh 래퍼와 같다(`src/win32.js` `wrapperArgs`): 인자 없음·`-`로 시작 → Claude Code, `--` 뒤 → Claude 하위 명령,
  `-h`·`--help`와 그 밖의 말 → teamclaude 명령. `.cmd`가 `TEAMCLAUDE_CONFIG=%USERPROFILE%\.config\teamclaude.json`을 고정한다.
- sh 래퍼와 다른 점: 하단 줄 실행기가 없어 `--effort xhigh` 기본값·하단 줄이 붙지 않고, 중복 재개 가드(§1-2)도 없다.
  Ctrl+C 뒤 cmd가 「일괄 작업을 끝내시겠습니까(Y/N)?」를 물을 수 있다(.cmd의 성질).
- UTF-16 토큰 파일(`Set-Content -Encoding Unicode`)은 NUL이 남아 「제어 문자」로 거절된다 — ASCII/UTF-8로 다시 쓴다.
- 갱신: `git -C "$env:USERPROFILE\.local\share\teamproxy" pull`. 되돌리기: `teamclaude remote use --off`, 그다음
  `%USERPROFILE%\.local\bin\teamclaude.cmd`와 저장소 폴더를 지운다. `~/.claude.json`에 넣은 키 승인(끝 20자)은 남아도 해가 없다.
- 설치기가 만든 작업 `team<풀>`이 있으면 `stop`·`restart`는 그 작업을 끝내고 다시 띄운다([INSTALL-WINDOWS §3](INSTALL-WINDOWS.md#3-다시-띄우기끄기갱신)).
  작업 없이 Windows에서 **로컬 풀**을 돌릴 때 `teamclaude stop`·`restart`는 서버를 끄지 않는다(ps·lsof가 없어 프로세스 신원을 확인할 수
  없고, 확인 안 된 pid에는 신호를 보내지 않는다). 대신 `tasklist /FI "PID eq <pid>"`·`taskkill /PID <pid> /T /F`·`teamclaude server`
  순서를 찍고 종료 1로 끝낸다(`src/win32.js` `unverifiedServerHint`). 앱 모드(셀비)는 앱이 서버를 끄고 켠다([APP-INSTALL.md](APP-INSTALL.md#windows)).
- 시험: `test/remote-client.test.js` — 진입점·인자 규칙·안내는 어느 OS에서나(`TEAMPROXY_APP_PLATFORM=win32`, `node --test` 안에서만),
  진짜 `.cmd`는 CI `windows-latest`에서 `cmd.exe`로 돈다.

## 하지 말 것

- 업스트림(sangrokjung·jung-wan-kim·karpeleslab)에서 설치하거나 그쪽에 PR·이슈를 보내지 않는다.
- 토큰이 든 설정 파일을 다른 머신에서 복사하지 않는다(refresh 토큰은 회전+재사용 감지라 서로를 로그아웃시킨다).
  예외는 Claude 장기 토큰(§2-1)뿐이다 — 회전하지 않아 여러 머신이 같은 값을 써도 된다. Codex(ChatGPT 로그인)는
  refresh 방식이라 지금도 머신마다 따로 로그인한다.
- 같은 계정을 한 도구에서 두 번 로그인하지 않는다. 재인증은 `teamclaude reauth <이름>`·`teamcodex login --name <기존이름>`으로만.
