<p align="center">
  <img src="docs/assets/teamcodex-hero.png" alt="여러 계정이 로컬 프록시 하나를 거쳐 CLI와 GUI로 이어지는 그림" width="100%">
</p>

# teamproxy (100% Pure Rust)

Claude Code, Codex CLI, Antigravity CLI(`agy`), Grok Build CLI(`grok`), Cursor CLI(`cursor-agent`)를 각각 여러 계정 풀에 연결하는 **100% 순수 Rust 로컬 프록시 + 네이티브 데스크톱 GUI(`iced` 0.14)** 입니다.

- **단일 언어·단일 배포**: Node.js / Python / Shell / OpenSSL 런타임 의존성 0개 (`rustls` + `rustls-rustcrypto` + `webpki-roots` 순수 Rust TLS).
- **3대 OS 네이티브 지원**: macOS(`launchd`·Keychain), Windows(`schtasks`·`.cmd` 멀티콜 심), Linux(`systemd --user`·`secret-tool`/파일). OS별 코드는 모두 `crates/teamproxy-platform`에만 격리됩니다.
- **6개 완전 격리 풀**: `teamclaude (3456)` · `teamcodex (3457)` · `teamagy (3458)` · `teamgrok (3459)` · `teambuild (3460, 구 teamcursor)` · `teamgateway (3461, OpenRouter · OpenGateway.ai · Custom)`.
- **쉬운 한국어 네이티브 GUI (`teamproxy-gui`)**: GPU 가속(`wgpu`) + 소프트웨어 폴백(`tiny-skia`) + 3대 OS 시스템 한글 폰트 + 3대 OS 시스템 트레이 상주 + 원클릭 **항상 켜두기(로그인 자동 실행 · CLI 6종 설치 · 활성 풀 자동 시작)**.
- **앞으로 24시간 예측과 알림**: 「한눈에」의 풀마다 「쓸 수 있음 · 빠듯함 · 멈춤 · 모름」을 막대로 보여 줍니다. 최근 5시간에 쓴 속도와 공급자가 알려 준 리셋 시각만 근거로 쓰고, 기록이 모자라거나 오래됐으면 「모름」입니다. 멈추기 30분 전과 다시 풀렸을 때 한 번씩 운영체제 알림으로 알립니다(옆 판의 스위치로 끕니다). 로그인 풀림·구독 끝남·모델 이름 바뀜은 「손볼 곳」에 고치는 버튼과 함께 나옵니다. 계정을 고르는 순서는 바꾸지 않습니다. 예측 기록은 앱이 켜져 있을 때만 `~/.config/teamproxy-forecast.json`에 7일치를 남기며, 계정 식별자와 사용 비율만 들어 있습니다.
- **전 풀 통합 BYOK (기본 ON)**: 6개 풀 모두 `http://127.0.0.1:<포트>/byok/v1` (`3456`~`3461`) 통일 주소와 공용 설정 `~/.config/teamproxy-byok.json`(`TEAMPROXY_BYOK_CONFIG` 경로 재정의, `0600` 원자적 쓰기)으로 기본 활성화(`minUsableAccounts: 1`, 1계정 허용)됩니다. 공통 마스터 키(`x-api-key`/`Bearer`) · 풀 개별 키(하위 호환) · 순수 Rust PBKDF2-HMAC-SHA256 HTTP Basic Auth(`Authorization: Basic`) 3종 인증을 재시작 없는 핫리로드로 지원합니다(풀별 `byok.enabled = false` 또는 공용 `enabled = false` 개별 제어 존중; Claude 마커 주입, Agy `/v1internal:*` · Codex `/v1/*` 자동 정규화, Cursor `/byok/v1/models` · `/chat/completions` 지원).

> 자기 구독 계정만 사용합니다. 한 좌석을 여러 사람이 공유하거나 한도를 우회하지 않으며, 이미 결제한 한도를 마감 임박(Use-or-Lose) 순으로 깔끔하게 소진하도록 돕습니다.

---

## 6개 풀 요약

| 풀 | CLI 명령 | 기본 포트 | BYOK 통일 주소 | 설정 파일 | 업스트림 | 쿼터 창 |
|---|---|---:|---|---|---|---|
| Claude | `teamclaude` | 3456 | `http://127.0.0.1:3456/byok/v1` | `~/.config/teamclaude.json` | Anthropic API | 5h · 7d · Fable 주간(`7d_oi`) |
| Codex | `teamcodex` | 3457 | `http://127.0.0.1:3457/byok/v1` | `~/.config/teamcodex.json` | ChatGPT Codex | 5h · 7d · 리셋 크레딧 |
| Antigravity | `teamagy` | 3458 | `http://127.0.0.1:3458/byok/v1` | `~/.config/teamagy.json` | Cloud Code (`agy`) | `gemini` 5h/7d · `3p` 5h/7d |
| Grok | `teamgrok` | 3459 | `http://127.0.0.1:3459/byok/v1` | `~/.config/teamgrok.json` | `cli-chat-proxy.grok.com` | `x-ratelimit-*` |
| Cursor / Build | `teambuild` (`teamcursor`) | 3460 | `http://127.0.0.1:3460/byok/v1` | `~/.config/teambuild.json` | `api2.cursor.sh` · `agentn.global.api5.cursor.sh` (`h2c`) | 결제 주기 사용량 |
| 게이트웨이 | `teamgateway` | 3461 | `http://127.0.0.1:3461/byok/v1` | `~/.config/teamgateway.json` | OpenRouter · OpenGateway.ai · Custom Base URL | OpenRouter `/v1/key` 잔액·사용량 |

---

## 워크스페이스 구조 (6개 크레이트)

```text
Cargo.toml
crates/
├── teamproxy-platform/   # 3대 OS 격리층 (macos.rs / linux.rs / windows.rs: 서비스·자동실행·키체인·프로세스·CJK 폰트·시그널)
├── teamproxy-core/       # 설정(무손실 JSON)·AccountManager·SSE 프레이머·BYOK(자동 고정키)·6개 풀 프로바이더·순수 Rust TLS
├── teamproxy-server/     # HTTP/1.1 + Cursor h2c 프록시·제어 API(/teamproxy/*, /teamclaude/*)·Tailscale 원격·워밍업
├── teamproxy-cli/        # 멀티콜 단일 바이너리 `teamproxy` (서브커맨드·--json·상태바·Codex MCP·`gui`)
├── teamproxy-gui/        # `iced` 0.14 네이티브 데스크톱 앱 `teamproxy-gui` (다크/라이트·트레이 상주·자동 실행·한국어 UI)
└── xtask/                # 순수 Rust 아이콘 생성·3대 OS 패키징(DMG/ZIP/tar.gz)·macOS 서명/공증 도구
```

---

## 빠른 시작 (빌드 · 설치 · 실행)

### 1. 빌드 (macOS / Windows / Linux 공통)

```bash
cargo build --release --workspace
```

빌드 산출물:
- `target/release/teamproxy` (Windows: `teamproxy.exe`) — 멀티콜 CLI 및 프록시 서버
- `target/release/teamproxy-gui` (Windows: `teamproxy-gui.exe`) — 네이티브 데스크톱 GUI 앱

### 2. GUI 바로 실행

```bash
./target/release/teamproxy-gui
# 또는 CLI에서 실행
./target/release/teamproxy gui
```

### 3. CLI 멀티콜 링크 & OS 자동 시작 서비스 원클릭 설치

```bash
# 6개 풀 멀티콜 명령(teamclaude, teamcodex, teamagy, teamgrok, teambuild, teamgateway) 설치
./target/release/teamproxy install

# OS 자동 시작 서비스(launchd / systemd / schtasks)까지 함께 등록
./target/release/teamproxy install --service
```

### 제거

```bash
teamclaude uninstall                        # Claude 풀 하나만 (링크·OS 서비스, 설정은 유지)
teamproxy uninstall --pools codex,grok      # 적은 풀만
teamproxy uninstall                         # 여섯 풀 모두 (설정은 유지)
teamproxy uninstall --pools claude --purge  # 서버를 끈 뒤 계정 설정까지 삭제
teamproxy uninstall --pools all --purge     # 전부 삭제는 이렇게 적어야 합니다
```

- 모르는 인자나 값이 빠진 옵션이 있으면 아무것도 하지 않고 종료 코드 2로 거절합니다. 풀을 적지 않은 `teamproxy uninstall --purge`도 거절합니다.
- 서버를 끄지 못한 풀은 설정을 지우지 않고 오류로 알립니다.
- OS 서비스는 서비스 관리자가 실제로 띄운 정의가 그 설정을 실행할 때만 제거하거나 덮어씁니다. 다른 설정의 서비스이거나 확인할 수 없으면 건드리지 않습니다.

### 4. 로그인에 쓰는 CLI 자동 설치 (Claude Code · Codex · agy)

- `teamproxy install`은 Claude Code(`claude`)·Codex(`codex`)·Antigravity(`agy`) CLI 중 **없는 것만** 공식 설치기로 바로 설치합니다. 이미 설치된 CLI와 그 로그인은 건드리지 않고, 환경 변수(`TEAMCLAUDE_CLAUDE_BIN` 등)로 경로를 지정한 CLI도 그대로 둡니다. 하나가 실패해도 나머지는 계속 설치하고, 실패한 것은 `teamproxy cli install <풀>`로 다시 시도하라고 알려 줍니다. 건너뛰려면 `--no-clis`.
- 앱(DMG·zip·tar.gz를 복사해 쓰는 GUI)은 **이 기계에서 처음 정상 실행할 때 한 번만**(GUI 설정 파일 `~/.config/teamproxy-gui.json`도 풀 설정 파일도 없을 때) 같은 설치를 진행합니다. 업데이트 뒤 실행, 로그인 자동 시작(`--minimized`), 그 뒤의 실행에서는 설치하지 않습니다. 진행·실패·다시 설치는 대시보드와 설치 탭에 보입니다.
- 설치가 끝나면 재시작 없이 바로 로그인할 수 있습니다(`teamclaude login` 등). 로그인 자체는 자동으로 하지 않습니다.
- Grok·Cursor CLI는 지금처럼 원하는 때 설치 탭이나 `teamproxy cli install grok|cursor`로 설치합니다. 게이트웨이는 CLI가 필요 없습니다.
- `cursor-agent`가 Grok 통합판으로 바뀐 기계에서는 남아 있는 Cursor 단독판을 자동으로 씁니다(통합판은 프록시를 거칠 수 없습니다). 단독판이 없으면 `teamproxy cli install cursor`로 설치하거나 `TEAMBUILD_CURSOR_BIN`으로 지정하세요.
- 같은 CLI를 두 곳(앱과 터미널 등)에서 동시에 설치하지 않도록 CLI마다 잠금을 잡습니다. 이미 진행 중이면 기다리지 않고 바로 알려 줍니다.

---

## 주요 CLI 명령

```bash
# 프록시 서버 제어
teamclaude server             # 포그라운드 실행 (--daemon 지원)
teamclaude stop               # 검증된 PID / OS 서비스 안전 중지 (토큰 저장이 끝나기를 최대 45초 기다림, 보통은 바로 끝남)
teamclaude restart            # OS 서비스·외부 감독자(launchd/hc)·데몬 소유권을 유지하며 재시작
teamproxy self-update         # 서명 검증 후 바이너리 교체 — 실행 중 서버는 유휴 시 각자 자동 전환
teamproxy self-update --auto on|off|status  # 6시간 주기 자동 업데이트 설정(GUI와 공유, 재시작 없이 적용. 떠 있는 서버·앱이 확인합니다)

# 계정 추가 · 가져오기 · 관리
teamclaude login              # 브라우저 OAuth PKCE 로그인
teamcodex login --device-auth # Codex 디바이스 코드 로그인
teamgrok login                # xAI 디바이스 코드 로그인
teamclaude import             # 기존 CLI 자격증명 가져오기 (계정을 확인하지 못하면 저장하지 않고 까닭을 알림. `claude setup-token` 장기 토큰은 --name 필수: docs/install/INSTALL-ALL.md §2-1)
teamgateway add --preset openrouter --name <이름>  # API 키 계정 추가 (키는 안 보이게 묻거나 표준 입력에서 읽음)
teamgateway add --preset custom --url http://127.0.0.1:8940/v1 --name video --route /v1/videos  # 이 경로만, 이 경로는 이 계정만 (설정 `routePrefixes`)
eval "$(teamclaude env)"      # 실행 중 서버의 실제 포트로 환경변수 설정
teamclaude status --json      # JSON 상태 조회
teamclaude use <계정|auto>    # 수동 전환 / 자동 복귀
teamclaude priority <계정> <번호|auto>
teamclaude rename <번호|이름> <새 이름>
teamclaude enable <계정> / disable <계정> / remove <계정>

# 전 풀 통합 BYOK (기본 ON · ~/.config/teamproxy-byok.json · 재시작 없이 핫리로드)
teamclaude byok status --json            # 선택 풀 + 공용 마스터 키/Basic Auth 상태 조회
teamclaude byok shared status            # 6개 풀 공통 BYOK 상태 조회
teamclaude byok shared rotate            # 전 풀 공통 마스터 키 재발급 (6개 풀 즉시 반영)
teamclaude byok rotate --shared          # 위와 동일 (공통 마스터 키 재발급 단축 옵션)
teamclaude byok auth set --user <아이디> --password-stdin  # 전 풀 공통 HTTP Basic Auth 설정 (PBKDF2-HMAC-SHA256)
teamclaude byok auth clear               # 전 풀 공통 HTTP Basic Auth 해제
teamclaude byok on / off / rotate        # 개별 풀 BYOK 켜기 · 끄기(키 보존) · 풀 개별 키 재발급
# 제어 API: GET /teamproxy/byok/shared/status, POST /teamproxy/byok/shared/{rotate,auth}

# 원격 Tailscale 공유 및 클라이언트 연결
teamclaude remote on / off / status / token --rotate
teamclaude remote use <https://host.ts.net:8456> --token-file <경로>

# 상태바 & Codex MCP 서버 (붙이는 법과 승인 옵션: docs/install/HUD.md)
teamclaude statusline
teamcodex statusline --mcp

# ChatGPT에서 이 컴퓨터의 파일 보기 · 일 맡기기 (둘 다 기본 꺼짐)
teamproxy chatgpt-tools                  # 상태와 다음 할 일
teamproxy chatgpt-tools setup            # 터널 ID · API 키를 물어 저장
teamproxy chatgpt-tools folders [add|remove <저장소 폴더>]
teamproxy chatgpt-tools on / off / pair / reset-owner / log / clear-old-data
teamproxy chatgpt-tools tasks [on|off|list|show <id>|apply <id>|discard <id>|cancel <id>] [--json]

# Gemini 웹 MCP (기본 미등록)
teamagy gemini-mcp install     # Antigravity에 등록
teamagy gemini-mcp status      # 등록 상태 보기
teamagy gemini-mcp uninstall   # 등록 해제
teamagy gemini-mcp accounts scan|list|usage [<계정>]|enable <계정>|disable <계정>|priority <계정> <n> [--json]
teamagy gemini-mcp relay install|status|uninstall [--json]
teamagy gemini-mcp relay on <대화키> [--account <계정>] [--model <모델>] [--effort <강도>]
teamagy gemini-mcp relay effort <대화키> <강도>
teamagy gemini-mcp relay new <대화키>
teamagy gemini-mcp relay off <대화키>
teamagy gemini-mcp relay default on|off|status [--account <계정>] [--model <모델>] [--effort <강도>] [--json]
```

**ChatGPT에서 이 컴퓨터의 파일 보기**

ChatGPT가 허용한 git 저장소의 파일을 찾고 읽습니다. 저장소를 고치는 도구는 없습니다(아래 「일 맡기기」도 사본에서만 일합니다). 연결은 OpenAI의 공식 Secure MCP Tunnel로 하고, `teamcodex` 서버 안에서 돕니다(따로 설치할 것 없음, Codex 요청은 늘 그대로 Codex로 갑니다).

1. [OpenAI 플랫폼](https://platform.openai.com/settings/organization/tunnels)에서 터널을 만들고, 그 터널을 쓸 [API 키](https://platform.openai.com/settings/organization/api-keys)(권한 Tunnels Read + Use)를 만듭니다.
2. `teamproxy chatgpt-tools setup`에 터널 ID와 API 키를 넣습니다.
3. `teamproxy chatgpt-tools folders add <저장소 폴더>`로 보여 줄 저장소를 더합니다. 처음에는 하나도 없습니다.
4. `teamproxy chatgpt-tools on`으로 켜고, ChatGPT 설정의 커넥터에서 이 터널을 연결합니다.
5. `teamproxy chatgpt-tools pair`를 실행하고 5분 안에 ChatGPT에서 「내 컴퓨터의 프로젝트 목록을 보여 줘」처럼 한 번 부릅니다. 처음 부른 계정 하나만 앞으로 쓸 수 있습니다.

- **보이는 것**: git이 추적하는 일반 파일만. `.gitignore`로 빠진 파일, 심볼릭 링크, 하위 모듈, `.git` 안은 보이지 않습니다. 추적하더라도 비밀 파일 꼴(`.env*`·`*.pem`·`*.key`·`id_*`·`credentials*` 등)은 거절하고, 내용 속 토큰 모양은 가립니다.
- **끄기**: `teamproxy chatgpt-tools off` — 다음 호출부터 거절하고 연결을 끊습니다. 계정을 바꾸려면 `reset-owner` 뒤 다시 `pair`.
- **기록**: `teamproxy chatgpt-tools log` — 시각·도구·프로젝트·경로·허용/거절만 이 컴퓨터에 남깁니다(내용과 검색어는 남기지 않음).
- 예전 「ChatGPT Dot 연동」은 없어졌습니다. 그때의 대화 기록이 남아 있으면 상태에 크기가 보이고, `clear-old-data`로 지웁니다.

**ChatGPT에서 이 컴퓨터의 Codex에게 일 맡기기**

위의 보기 도구를 연결한 뒤 따로 켭니다. ChatGPT가 허용한 저장소의 일을 맡기면 이 컴퓨터의 Codex가 그 저장소의 **사본**에서 하고, 결과를 원래 폴더에 넣을지는 이 컴퓨터의 사람이 정합니다.

1. `teamproxy chatgpt-tools tasks on`으로 켜고, ChatGPT 설정의 커넥터에서 도구 목록을 새로 고칩니다.
2. ChatGPT에서 「app 프로젝트의 실패하는 시험을 고쳐 줘」처럼 맡깁니다.
3. `teamproxy chatgpt-tools tasks`에서 id를 찾아 `tasks show <id>`로 지시문·요약·바뀐 내용을 봅니다.
4. `tasks apply <id>`로 원래 폴더에 넣거나 `tasks discard <id>`로 버립니다. 도는 작업은 `tasks cancel <id>`로 멈춥니다.

- **안전**: 사본에는 위의 「보이는 것」만 들어가고(비밀 파일 없음) `.codex/`도 빠집니다. Codex는 사본 밖의 사용자 파일을 읽지 못하고(Cargo·Rust·Homebrew·nvm 같은 개발 도구 폴더는 읽기만) 네트워크도 쓰지 못하며, 이 막힘이 실제로 듣는지 작업마다 먼저 검사해 안 들으면 시작하지 않습니다. 한 번에 하나, 최대 60분입니다.
- **적용**: ChatGPT는 적용할 수 없습니다. 맡긴 뒤에 원래 파일이 바뀌었으면 아무것도 쓰지 않고 그 파일들을 알려 줍니다. git add·커밋·push는 하지 않습니다.
- **끄기**: `teamproxy chatgpt-tools tasks off` — 도는 작업은 1초쯤 안에 멈춥니다.
- **한계**: 네트워크가 없어 `127.0.0.1`을 여는 시험은 실패합니다. Windows에서는 먼저 하는 검사에서 거절합니다. 끝난 작업은 30개, 14일까지만 남습니다.

**Gemini 웹 MCP 쓰는 법**

1. [EGO 브라우저](https://lite.ego.app/)를 설치하고, EGO의 각 프로필에서 Gemini(gemini.google.com)에 직접 로그인합니다.
2. TeamProxy 앱 「한눈에」 화면의 풀 목록에서 「Antigravity」를 고르고, 아래쪽 「Gemini 웹 MCP」 카드에서 「EGO에서 계정 찾기」를 누릅니다(TeamProxy 서버는 켜지 않아도 됩니다). 정상 계정이 1개 이상 확인되면 빠진 MCP 등록(`teamproxy-gemini`)과 Antigravity 중계 플러그인 설치(이미 설치·활성화된 경우 모델 명령 갱신)까지 한 번에 처리합니다.
   해제해 둔 상태라도 빠진 단계는 다시 채우고 결과 줄에 무엇을 켰는지 표시하며, `agy` CLI가 없으면 MCP 등록만 마치고 중계 설치는 건너뛴다고 안내합니다. 앞 단계가 실패하면 뒤 단계는 진행하지 않고, 「항상 중계」 전역 기본값(`gemini-relay-default.json`)은 건드리지 않습니다(끄려면 카드의 「해제」·「중계 해제」 버튼 사용).
   CLI는 기존과 같이 `teamagy gemini-mcp accounts scan`이 계정 스캔과 이미 설치된 중계 플러그인의 모델 명령 갱신만 수행하므로, 등록과 중계 설치는 `teamagy gemini-mcp install`·`teamagy gemini-mcp relay install`을 따로 실행합니다.
3. Antigravity를 다시 열고 `/mcp`에서 `teamproxy-gemini` 도구 5개가 보이면 이렇게 맡깁니다(도구 사용은 Antigravity가 물을 때 직접 허용):

   > Gemini 웹 에이전트에게 이 저장소의 README를 요약해 달라고 맡기고 결과를 가져와 줘.

4. **중계 모드(선택)**: GUI의 「EGO에서 계정 찾기」로 자동 설치되거나 카드의 「중계 설치」(CLI: `teamagy gemini-mcp relay install`)를 실행하면 Antigravity 대화에서 `/gemini-web`으로 중계 모드를 켜고 `/gemini-web-off`로 끌 수 있습니다(`teamagy gemini-mcp relay status|uninstall|on|off|effort|new`).
   - **대화 이어 쓰기 및 `/gemini-web-new`**: 같은 Antigravity 대화(`conversation_key`)는 같은 Gemini 웹 대화 하나에 짝지어 이어 쓰며, `/gemini-web-<모델>`·`/gemini-web-effort`로 모델·강도를 바꿔도 같은 대화를 유지합니다. Antigravity에서 새 대화를 열면 자동으로 새 Gemini 대화가 되고, 같은 대화 안에서 Gemini 대화만 새로 시작하려면 `/gemini-web-new [질문]`(CLI: `teamagy gemini-mcp relay new <대화키>`)을 씁니다. 짝 계정이 전송 전 단계에서 막히거나 Gemini가 이전 대화를 찾지 못하면 새 대화로 전환하고 그 까닭을 안내합니다.
   - **이미지 전달**: Antigravity에 이미지를 첨부하거나 경로를 주면 `gemini_task_start`의 `images` 인자로 전달해(로컬 일반 파일만, `png·jpg·jpeg·webp·gif`, 최대 10개·파일당 20MB, 심볼릭 링크·장치 파일 거절) EGO에서 먼저 업로드한 뒤 참조로 같은 Gemini 대화에 보냅니다.
   켜진 계정의 실측 모델 목록으로 `/gemini-web-<모델> [강도] [질문]` 바로가기 명령과 추론 강도만 바꾸는 `/gemini-web-effort <값>`(`auto|low|medium|high|deep`)이 자동 생성되며, `accounts scan` 또는 카드의 「EGO에서 계정 찾기」 뒤 설치된 플러그인의 모델 명령 목록도 자동 갱신됩니다(`relay status`에서 확인).
   카드의 「항상 중계」 스위치·트레이(메뉴 막대) 「Gemini 웹 중계」 항목(또는 `teamagy gemini-mcp relay default on|off|status`)을 켜면 전역 기본값 파일(`gemini-relay-default.json`)에 저장되어 모든 새 Antigravity 대화가 자동으로 중계되며, 특정 대화만 끄려면 그 대화에서 `/gemini-web-off`를 입력합니다.
   자동 실행(레인·스크립트)은 `TEAMPROXY_GEMINI_RELAY=off`로 띄우면 중계하지 않습니다(`0`·`false`·대소문자 무시도 동일).
   TeamProxy 앱을 삭제하거나 실행 파일 경로를 바꾸기 전에는 `teamagy gemini-mcp relay uninstall`(또는 카드의 「중계 해제」)을 먼저 실행하는 것을 권장합니다.

- **사용량 조회 및 표시**: `teamagy gemini-mcp accounts usage [<계정>] [--json]` 또는 GUI 「Gemini 웹 MCP」 카드의 「사용량 새로고침」 버튼으로 계정별 사용량을 읽고 저장합니다(CLI 종료 코드: 대상 계정 전부 실패 시 `1`·JSON에 `error: "usage_refresh_failed"`와 `message` 포함, 부분/전부 성공 시 `0`). 계정을 지정하지 않은 전체 새로고침은 등록된 모든 계정(꺼진 계정 포함, 단 로그인 이메일 미확인 계정은 제외)을 대상으로 조회해 사용자가 한도 해제 여부를 보고 다시 켤 수 있게 합니다. `accounts list` · `gemini_status` · `gemini_models` 및 GUI 카드에서 5시간(`5시간(Ses)`)·주간(`주간(Wk)`) 사용량 막대, 일일 남음, 잠긴 모드(및 충전·초기화 시각), 읽은 시각(30분 초과 시 흐리게 표시)을 함께 보여 줍니다. 배경 주기 조회는 하지 않으며, 각 턴 직후 같은 EGO 실행 안에서 자동으로 갱신하고(추가 브라우저 실행 없음, 턴 결과에 영향 없음) `accounts scan`이나 명시적 새로고침 시에만 갱신합니다.
- **다계정 프로필 격리 및 한도 분류·페일오버**: EGO 프로필마다 독립 작업 공간을 쓰며 스캔 시 웹 에이전트(`/agent`)·일반 채팅(`/app`) 지원 여부를 자동 구분합니다. 한도 도달 오류는 일반 쿼리와 에이전트(Remy)로 나누어 초기화 시각(`한도 도달 · <초기화 시각>`)을 안내하고, 일시 과부하 오류와도 따로 구분합니다. 계정을 지정하지 않으면 우선순위 순으로 **전송 전** 오류(로그인 만료·한도 도달 등)에 대해서만 다음 활성 계정으로 전환하며(고정 대화가 있으면 사유와 함께 새 대화 시작), 요청을 **전송한 뒤에는 절대 재시도하지 않습니다**.
- **보안·제어**: Antigravity가 직접 맡긴 작업만 보내고 한 번에 한 작업만 처리합니다(진행 중이면 바쁘다고 알려 줍니다). 등록을 해제하거나 Antigravity에서 끄면 진행 중인 EGO 실행 하나만 마치고 더 보내지 않습니다. 로그인은 EGO에서 본인이 합니다. TeamProxy는 쿠키·세션을 읽거나 저장하지 않으며, 로그인 계정 바뀜 감지를 위해 이메일은 가림 표시와 SHA-256 해시만 저장하고 원문은 저장·노출하지 않습니다. 출처 고지는 `THIRD_PARTY_NOTICES.txt`에 있습니다.

---

## 개발 및 검증

```bash
# 전체 단위·계약·프록시·CLI·GUI 상태 테스트 (외부 네트워크 호출 0건)
cargo test --workspace

# 엄격한 린트 검사 (0 경고)
cargo clippy --workspace --all-targets -- -D warnings

# 3대 OS 교차 컴파일 검증
cargo check --workspace
cargo check --workspace --target x86_64-pc-windows-msvc
cargo check --workspace --target x86_64-unknown-linux-gnu
```

---

## 라이선스

MIT (`LICENSE` 참조). 이 저장소는 `cineraria01/teamproxy` 포크입니다.
