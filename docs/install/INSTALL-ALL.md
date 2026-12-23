# 새 macOS·Linux 머신에 teamproxy 설치

새 머신의 Claude Code(또는 Codex)에 이 문서를 붙여 넣거나, 한 줄로 이렇게 시킨다:

> https://raw.githubusercontent.com/cineraria01/teamproxy/main/docs/install/INSTALL-ALL.md 를 읽고 그 절차를 순서대로 수행해. 업스트림 저장소에서는 절대 설치하지 마.

v2.0.0부터 teamproxy는 순수 Rust 실행 파일 하나(`teamproxy`)와 데스크톱 앱(`teamproxy-gui`)이다. Node·Python 설치기(`scripts/install.py`),
풀마다 따로 두던 npm 설치 폴더, 하단 줄(`src/hud/`), Claude 상태줄 설치기(`statusline/`)는 없어졌다. 예전 절차가 필요하면 이 파일의 git 기록을 본다.

**지킬 것**

- 소스와 릴리스는 `cineraria01/teamproxy`에서만 가져온다. `sangrokjung/teamclaude`, `jung-wan-kim/teamclaude`, npm의
  `@karpeleslab/teamclaude`는 이름만 비슷한 원본이라 설치하지 않는다.
- 토큰이 든 설정 파일(`~/.config/team*.json`)을 다른 머신에서 복사해 오지 않는다. 갱신 토큰을 두 머신이 함께 쓰면 서로 로그아웃시킨다.
  머신마다 새로 로그인하거나, 계정 없이 다른 머신의 풀을 빌려 쓴다(§7).

## 0. 준비

- `~/.local/bin`이 PATH에 있어야 한다. 없으면 셸 rc에 `export PATH="$HOME/.local/bin:$PATH"`를 넣고 새 셸을 연다.
- 소스에서 빌드하려면 Rust 도구(`rustup`)와 git이 필요하다. 릴리스 파일을 쓰면 필요 없다.

## 1. 설치

릴리스의 `TeamProxy-<판>-macos-<arch>.dmg` 또는 `TeamProxy-<판>-linux-<arch>.tar.gz`를 받거나 소스에서 빌드한다.

```sh
mkdir -p ~/src && cd ~/src
git clone https://github.com/cineraria01/teamproxy.git
cd teamproxy
cargo build --release --workspace
```

그 실행 파일로 명령 이름을 깐다.

```sh
./target/release/teamproxy install                       # 여섯 풀
./target/release/teamproxy install --pools claude,codex  # 쓰는 풀만
```

- `~/.local/bin`에 `teamproxy`와 풀 이름(`teamclaude`·`teamcodex`·`teamagy`·`teamgrok`·`teambuild`·`teamgateway`)이 생긴다. 모두 같은
  실행 파일을 가리키니, 소스 폴더의 `target`이나 받은 폴더를 지우거나 옮기면 명령도 끊긴다. 옮겼으면 `install`을 다시 한다.
- Claude Code·Codex·Antigravity CLI가 없으면 공식 설치기로 함께 깐다. 건너뛰려면 `--no-clis`. Grok·Cursor는
  `teamproxy cli install grok|cursor`로 따로 깐다.
- 같은 이름의 옛 명령·서비스가 남아 있는지는 `teamproxy doctor`가 알려 준다.

## 2. 계정 로그인

각 계정을 풀마다 **한 번만** 로그인한다. 서버가 떠 있지 않아도 된다. 끊긴 계정은 새로 넣지 말고 `<풀> reauth <이름>`으로 되살린다.

```sh
teamclaude login --name lt-1        # 브라우저 로그인
teamcodex login --name codex-1      # 원격 머신이면 --device-auth
teamagy login --name pro-1
teamgrok login --name grok-1
teambuild login --name cursor-1
teamgateway add --preset openrouter --name or-1   # API 키를 화면에 안 보이게 묻는다
teamclaude accounts                 # 풀마다 확인
```

- 그 머신의 CLI가 이미 로그인돼 있으면 `<풀> import --name <이름>`으로 가져올 수 있다. Claude는 `CLAUDE_CONFIG_DIR`가 있으면 그 폴더의
  `.credentials.json`을, 없으면 `~/.claude/.credentials.json`을 읽는다. 다른 파일은 `--file <경로>`.
- `teamgateway add`의 키는 파이프로도 넣는다: `teamgateway add --preset openrouter --name or-1 < 키파일`. `--api-key <키>`도 되지만
  프로세스 목록과 셸 기록에 남는다.

### 2-1. Claude 장기 토큰(`claude setup-token`) 계정

갱신 토큰 없이 약 1년 쓰는 계정이다. `teamclaude login` 계정은 약 한 달 뒤 `Refresh token expired`로 끊기지만 이 계정은 그 만료가 없고,
토큰이 바뀌지 않으므로 같은 토큰을 여러 머신에 넣어도 서로 끊지 않는다.

1. 발급(계정마다, Claude Code 세션 밖의 일반 터미널에서). 브라우저에서 그 계정으로 승인하고 출력된 `sk-ant-oat01-…`를 복사한다.
   ```sh
   env -u ANTHROPIC_BASE_URL -u ANTHROPIC_AUTH_TOKEN -u ANTHROPIC_API_KEY ~/.local/bin/claude setup-token
   ```
2. 길이가 **108자**인지 본다. 터미널 줄바꿈에서 끝 글자가 빠져 107자 무효 토큰이 된 일이 두 번 있었다.
   ```sh
   pbpaste | tr -d '[:space:]' | wc -c     # Linux는 pbpaste 대신 wl-paste 또는 xclip -o -selection clipboard
   ```
3. 이름을 정해 넣는다. 토큰은 표준 입력으로만 지나가 명령 인자·셸 기록·출력에 남지 않는다.
   ```sh
   pbpaste | tr -d '[:space:]' | sed 's/.*/{"accessToken":"&"}/' | teamclaude import --name lt-1 --file /dev/stdin
   ```
   - 같은 이름의 장기 토큰 계정이 있으면 토큰만 바뀌고 순서·우선순위·켜짐은 그대로다(교체할 때도 같은 명령).
   - 그 이름이 로그인(갱신 방식)·API 키 계정이거나, 같은 토큰이 다른 이름으로 이미 있으면 저장하지 않는다.
   - 넣을 때 프로필 조회가 **403이면 정상**(권한이 없을 뿐)이고, 401이면 무효 토큰이라 저장하지 않는다.
   - Windows에는 `/dev/stdin`이 없다. `{"accessToken":"…"}`를 파일로 만들어 `--file <파일>`로 넣고 그 파일을 지운다.
4. 실행 중인 서버에는 바로 반영된다. 계정 이메일을 알 수 없으니 어느 이름이 어느 계정인지, 언제 발급했는지 적어 둔다(약 1년 뒤 교체).

프록시가 이 계정을 다루는 방식은 [runbook](../runbooks/claude-setup-token-accounts.md)에 있다.

## 3. 설정

로그인이 풀마다 설정 파일(`~/.config/teamclaude.json`·`teamcodex.json`·`teamagy.json`·`teamgrok.json`·`teambuild.json`·`teamgateway.json`,
권한 0600)을 만든다. 토큰이 들어 있으니 git에 넣지 않는다. 기본 포트는 차례로 3456 · 3457 · 3458 · 3459 · 3460 · 3461이다.
계정 명령은 실행 중인 서버에 바로 반영되고, 그 밖의 값을 손으로 고쳤으면 `<풀> restart`로 반영한다.

## 4. 상시 실행 (launchd · systemd)

```sh
teamproxy install --service                 # 깐 풀 모두를 로그인 때 자동 시작
teamproxy install --pools claude --service  # 풀을 골라서
```

- macOS는 launchd 사용자 에이전트(`com.teamproxy.<풀>`), Linux는 `systemd --user` 단위(`team<풀>`, Cursor는 `teambuild`)로 등록한다.
- Linux에서 로그아웃 뒤에도 돌게 하려면 `loginctl enable-linger`를 한 번 실행한다(teamproxy가 대신 하지 않는다).
- 로그는 macOS `~/Library/Logs/teamproxy/`, Linux `~/.local/state/teamproxy/logs/`에 있다.
- 서비스를 쓰지 않아도 `teamclaude` 등으로 CLI를 띄우면 서버가 배경에서 저절로 뜬다. 손으로는 `<풀> server --daemon`.
- 재시작은 `<풀> restart`, 멈추기는 `<풀> stop`이다. 어느 쪽이든 그 풀을 거치던 응답이 끊길 수 있으니 쉴 때 한다.

## 5. 상태줄

따로 설치할 것이 없다. `teamclaude statusline`을 Claude Code의 `statusLine`에, `teamcodex statusline --mcp`를 Codex에 붙이는 법은
[HUD.md](HUD.md#사용)에 있다.

## 6. 점검과 갱신

```sh
teamproxy doctor             # 설정·서버·서비스·계정·PATH를 읽기만 하며 점검하고 고칠 명령을 알려 준다
teamclaude status            # 풀마다
teamclaude -p "Reply with exactly: OK"
teamcodex run -- exec --skip-git-repo-check "Reply with exactly: OK"

teamproxy self-update --check           # 새 판 확인만
teamproxy self-update                   # 서명을 검증하고 교체. 실행 중 서버는 쉴 때 스스로 새 판으로 바뀐다
teamproxy self-update --auto on|off|status
```

소스에서 빌드한 것은 `git pull` 뒤 다시 빌드한다.

## 7. 다른 기기에서 쓰기 (`<풀> remote`)

프록시는 `127.0.0.1`에서만 받고, 원격은 `tailscale serve`(tailnet 안에서만 열리는 HTTPS)가 앞에 선다. 원격 포트는 풀마다
8456(Claude) · 8457(Codex) · 8458(Antigravity) · 8459(Grok) · 8460(Cursor) · 8461(게이트웨이)이다.

**풀이 있는 기계에서**

```sh
teamclaude remote on                   # 토큰을 만들고 serve를 켠다. 허용 로그인은 이 기계의 Tailscale 로그인(--allow-login으로 지정)
teamclaude remote status
teamclaude remote token                # 토큰 보기, --rotate는 새 토큰(옛 토큰은 바로 막힘)
teamclaude remote off
```

- 원격 요청은 토큰과 허용 로그인이 둘 다 맞아야 한다. 브라우저 화면은 `https://<기계>.<tailnet>.ts.net:8456/teamproxy/hud`다.

**쓰는 기계에서** (계정 없이)

```sh
teamclaude remote use https://<기계>.<tailnet>.ts.net:8456                       # 토큰을 화면에 안 보이게 묻는다. 파이프로 넣어도 된다
teamclaude remote use https://<기계>.<tailnet>.ts.net:8456 --token-file <파일>
teamclaude remote use --off                                                      # 되돌리기
```

- 저장하기 전에 원격을 한 번 불러 확인한다. 로컬 계정이 있는 풀에서는 켤 수 없다. Cursor 풀은 원격 클라이언트 모드를 지원하지 않는다.
- Claude Code는 이때 API 키 모드로 뜬다. 「이 API 키를 쓸까?」가 안 뜨게 키 끝 20자를 `~/.claude.json`(`CLAUDE_CONFIG_DIR`가 있으면
  그 안)의 `customApiKeyResponses.approved`에 넣는다.
- Claude Code `settings.json`의 `env`에 `ANTHROPIC_BASE_URL`·`ANTHROPIC_API_KEY`를 손으로 넣어 두었으면 그 값이 이기니 지운다.

## 8. 제거

```sh
teamproxy uninstall                         # 명령과 OS 서비스만, 설정은 남김
teamproxy uninstall --pools claude --purge  # 서버를 끄고 그 풀의 계정 설정까지 삭제
```
