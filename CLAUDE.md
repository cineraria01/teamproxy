# CLAUDE.md

This file is the single source of truth for agents working on **`teamproxy`** (`cineraria01/teamproxy`). `AGENTS.md` only points here — always update `CLAUDE.md` and never grow a second copy.

## What this is

`teamproxy` is a **100% pure-Rust** multi-pool local proxy, multicall CLI, and native desktop GUI (`iced` 0.14) managing six completely isolated account pools:

| Pool | `PoolKind` | CLI alias | Default Port | Default Config | Upstream |
|---|---|---|---:|---|---|
| Claude | `Anthropic` | `teamclaude` | 3456 | `~/.config/teamclaude.json` | `https://api.anthropic.com` |
| Codex | `Codex` | `teamcodex` | 3457 | `~/.config/teamcodex.json` | `https://chatgpt.com/backend-api/codex` |
| Antigravity | `Agy` | `teamagy` | 3458 | `~/.config/teamagy.json` | `https://daily-cloudcode-pa.googleapis.com` |
| Grok | `Grok` | `teamgrok` | 3459 | `~/.config/teamgrok.json` | `https://cli-chat-proxy.grok.com` |
| Cursor / Build | `Cursor` | `teambuild` (`teamcursor`) | 3460 | `~/.config/teambuild.json` (`teamcursor.json` legacy fallback) | `https://api2.cursor.sh` + `https://agentn.global.api5.cursor.sh` (`h2c`) |
| Gateway | `Gateway` | `teamgateway` | 3461 | `~/.config/teamgateway.json` | OpenRouter · OpenGateway.ai · Custom Base URL |

## Workspace architecture (6 crates + the dev-only `teamproxy-testkit`)

1. **`crates/teamproxy-platform`** — **The ONLY crate allowed to contain OS-specific `#[cfg(target_os|unix|windows)]` branches.**
   - `src/macos.rs`: `launchd` user agents, macOS Keychain (`/usr/bin/security`), `open`, `ps lstart` process verification, `0600` atomic writes, `Apple SD Gothic Neo` / `AppleGothic` CJK font discovery, Unix `SignalWatcher` (`SIGINT`/`SIGTERM`/`SIGHUP`).
   - `src/lib.rs` `find_ego_browser()`: the installed `ego-browser` (`TEAMPROXY_EGO_BROWSER` absolute override, then `PATH`, then each OS's `default_ego_browser_candidates()` — macOS `~/.local/bin`/Homebrew, Linux `~/.local/bin`//usr/local/bin, Windows `~/.local/bin` and `%LOCALAPPDATA%\Programs\ego-browser` (unconfirmed)); no network, no browser action.
   - `src/linux.rs`: `systemd --user` units, `secret-tool`/file secrets, `xdg-open`, `/proc/<pid>/stat` + `boot_id` verification, `0600` atomic writes, `Noto Sans CJK KR` / `NanumGothic` discovery, Unix `SignalWatcher`.
   - `src/windows.rs`: `schtasks` + XML `<Enabled>` inspection, PowerShell `Win32_Process` verification + `taskkill`, `cmd /c start`, `.cmd` multicall shims, 8-attempt antivirus rename retry, `Malgun Gothic` (`WINDIR\Fonts\malgun.ttf`) discovery, Ctrl-C `SignalWatcher`.
2. **`crates/teamproxy-core`** — Pure domain logic, zero UI/server socket state:
   - `tls.rs`: pure-Rust TLS via `rustls` + `rustls-rustcrypto` + `webpki-roots` (`default-features = false`).
   - `config.rs`: lossless `camelCase` JSON (`#[serde(flatten)] extra`), `pool_config_mismatch` guard protecting dedicated pools (`agy`/`grok`/`cursor`), lockfile + dead-PID stale lock recovery, atomic saves, `plan_oauth_import`, `redact_log_line`.
   - `account_manager.rs`: `use-or-lose` selection (`priority` → soonest future weekly reset → session reset → lowest session utilization), dense `order_rank`, per-account concurrency slots + FIFO overflow queue, Codex `singleActiveAccount` drain, manual switchover + auto-fallback + `.quota.json` snapshot persistence, 401 evidence rule (`authSuspect` → 2nd strike `auth-revoked`, last-account circuit breaker), Ultra no-5h window (`sessionWindowStated`), model-specific weekly quotas (`7d_oi`), Codex cancellation tracking + auto-detection watchdog + durable reset-credit ledger & 2-min grace window.
   - `byok.rs`: unified 6-pool BYOK (`http://127.0.0.1:<port>/byok/v1`, ports `3456`–`3461`) backed by shared config `~/.config/teamproxy-byok.json` (`TEAMPROXY_BYOK_CONFIG` override, `0600` atomic writes). Default ON across all pools with `minUsableAccounts: 1` (single-account ready, while honoring explicit per-pool `byok.enabled = false` or shared `enabled = false`). Auto-generates a CSPRNG 69-char master key (`byok-` + 64 hex), supports 3 auth modes — shared master key (`x-api-key`/`Bearer`), legacy per-pool `byok.apiKey`, and pure-Rust PBKDF2-HMAC-SHA256 HTTP Basic Auth (`Authorization: Basic`) — with zero-restart hot reload, path-segment isolation, control-plane 404 blocking, Claude Code system marker injection, browser header scrubbing, and constant-time comparison (`subtle`).
   - `auto_update.rs`: the one `autoUpdate` preference (`~/.config/teamproxy-gui.json`, unknown fields preserved) shared by GUI, CLI `self-update --auto on|off|status` and headless servers; `TEAMPROXY_DISABLE_AUTO_UPDATE`; the `self-update-applied.json` marker `updater.rs` writes after a binary swap.
   - `sse.rs`: raw-byte `\n\n`/`\r\n\r\n` `SseFramer` (UTF-8 multibyte safe) + synthetic retryable `overloaded_error` generator.
   - `gemini_mcp/`: Gemini web MCP for Antigravity — `registration.rs` (the `teamproxy-gemini` entry in `~/.gemini/config/mcp_config.json`, `TEAMPROXY_AGY_MCP_CONFIG` override; the only ON/OFF switch, checked before every web request; foreign same-name entries/symlinks/broken JSON refused, other fields kept), `accounts.rs` (per-profile registry `<config dir>/teamproxy/gemini-web-accounts.json`, `TEAMPROXY_GEMINI_WEB_ACCOUNTS` override, `0600` atomic writes, masked emails + SHA-256 hashes only, never raw emails/cookies/tokens), `ego.rs` + `ego_script.rs` (fixed `ego-browser nodejs` script, profile-isolated TaskSpaces, same-origin `page.fetch` on `/agent` or `/app`, process mutex + OS lock `<config dir>/teamproxy/locks/gemini-ego.lock`, optional `RunGate`, `kill_on_drop`; `TEAMPROXY_EGO_BROWSER` override), `web.rs` (multi-profile scan classifying agent vs plain chat, page context → live models → XSRF → one turn, pre-send failover only, zero post-send retry, never auto-approves, never silently downgrades an agent account to plain chat), `relay.rs` (Antigravity `teamproxy-gemini-relay` plugin staging/install/status/uninstall, `/gemini-web`·`/gemini-web-off` skills, `gemini-web` subagent, `PreInvocation` hook state under `<config dir>/teamproxy/gemini-relay/`), `protocol.rs`/`stream.rs` (MIT port, see `THIRD_PARTY_NOTICES.txt`). No cookie/session is read or stored; tests use the fake `ego-browser` and temp config paths only.
   - `providers/{anthropic,codex,agy,grok,cursor}.rs`: OAuth PKCE/device/browser-poll/import/refresh, `agy` secret-free binary scan + token-endpoint probe, `cursor` 5-byte Connect envelope peek & OpenAI compatibility surface.
3. **`crates/teamproxy-server`** — Async proxy server (`hyper 1.x` + `h2` + `tokio-rustls`):
   - `proxy.rs`: dual `127.0.0.1`/`[::1]` bind, Cursor `h2c` prior-knowledge (`PRI `) sniffer, `/teamproxy/*` & `/teamclaude/*` control APIs (incl. `/teamproxy/byok/{status,enable,disable,rotate}`, `/teamproxy/byok/shared/{status,rotate,auth}`, and `/teamproxy/accounts/<n>/{enable,disable,priority,use,remove}` with `409 account_changed`), untouched `/v1/oauth/token` relay, unified BYOK routing (hot-reloading `~/.config/teamproxy-byok.json`, Agy `/v1internal:*` & Codex `/v1/*` path normalization, Cursor `/byok/v1/models` & `/byok/v1/chat/completions`), non-idempotent POST no-replay rule, SSE midstream truncation recovery, graceful drain.
   - `cursor_h2.rs`: HTTP/2 Connect stream failover.
   - `remote.rs`: Tailscale Serve header auth/strip, `409 byok_off` guard, `remote_call`, `start_remote_relay`.
   - `warmup.rs`: 2-slot active warmup probe + Fable model swap, Agy quota polls (`update_agy_quota_at` with the request time) and low-rate `auth-revoked` Agy self-heal.
   - `auto_update_task.rs`: headless periodic self-update (machine-wide single flight via `~/.config/teamproxy-auto-update.json` + lock, exponential backoff); never runs for dev/unsupported installs or with `TEAMPROXY_DISABLE_AUTO_UPDATE`.
   - `upgrade_watcher.rs`: `BinaryUpgradeWatcher` — applied marker + binary fingerprint + `--version` probe → `pendingUpgrade` in status, drain when idle, hand over only under a real supervisor (`TEAMPROXY_SUPERVISED`, matching `XPC_SERVICE_NAME`, terminal-less `INVOCATION_ID`) or as a lifecycle daemon child (`TEAMPROXY_DAEMON_CHILD`).
4. **`crates/teamproxy-cli`** — Multicall single binary `teamproxy`:
   - `argv[0]` routing (`teamclaude`, `teamcodex`, `teamagy`, `teamgrok`, `teambuild`, `teamcursor`, `teamgateway`, `teamproxy`) + pool prefix + `TEAMCLAUDE_PROVIDER`.
   - `gemini_mcp.rs` + `gemini_mcp/{backend,jobs,rpc}.rs`: `teamagy gemini-mcp install|status|uninstall [--json]`, `accounts scan|list|enable|disable|priority [--json]`, `relay install|status|uninstall|on|off [--json]`, `relay-hook`, and `serve` — line-delimited JSON-RPC 2.0 stdio MCP (tools `gemini_status`, `gemini_models`, `gemini_task_start`, `gemini_task_status`, `gemini_task_cancel`, with optional `account` selector and public account summaries; one running job at a time — a second `gemini_task_start` is refused as busy, the job bound is core `TASK_TIMEOUT`, finished jobs capped, stdin EOF cancels all incl. a pending model list). The registration is checked on every tool call and again right before every EGO browser run (`GeminiWeb::with_gate` → `RunGate`), so turning it off stops even a job already under way before its next request; only `is_active()` (this canonical binary, not disabled) may reach the web. Results report the requested `model`, web-reported `answered_by`, `mode`, and masked account info separately. Handled before any pool config is read.
   - Full subcommand set (incl. `byok rotate --shared`, `byok shared status|rotate`, `byok auth set|clear`, `self-update --auto on|off|status`), `--json` contracts, statusline renderer + Codex `--mcp` JSON-RPC 2.0 server, `install`/`uninstall`, `gui` launcher.
   - `run`/`resume` hand the process over to the pool CLI (`PoolCliLaunch::HandOver` → `teamproxy_platform::hand_over_process`: Unix `exec`, Windows waits), so no `teamproxy` process stays under a user's session; only the Codex/Agy/Grok remote-client relay path waits beside its in-process relay (`PoolCliLaunch::WaitBesideRelay`).
5. **`crates/teamproxy-gui`** — Pure-Rust native desktop GUI (`iced` 0.14):
   - GPU (`wgpu`) + software fallback (`tiny-skia`) + automatic 3-OS system CJK font loading + pure-Rust 3-OS system tray (`tray-icon` with `ksni` on Linux) + one-click Always-On autostart (`--minimized` + close-to-tray).
   - Korean-first Dark Slate / Light themes, 2-second live sync across all 6 pools (usable accounts sorted first by soonest reset time, unusable below), offline config fallback, server start/stop/restart, browser OAuth / device-code / manual-code-paste / CLI import / Gateway presets (`OpenRouter` / `OpenGateway.ai` / `Custom`), unified 6-pool BYOK card (shared master key, PBKDF2 HTTP Basic Auth, 6-pool `/byok/v1` quick-copy list) + per-pool BYOK controls, Tailscale remote management, one-click CLI/service installer.
   - `views/gemini_mcp.rs`: the 「Gemini 웹 MCP」 card on the Antigravity screen — 「EGO에서 계정 찾기」 / 「EGO 연결 확인」 (buttons only; read-only status refresh never starts EGO), 등록/해제/등록 새로고침 of the `teamproxy-gemini` entry (`find_teamproxy_cli_bin`, ON only when `Registration::is_active()`), multi-account list (masked email, mode, model count, health, enable/disable toggle, ↑/↓ priority), and Antigravity relay mode install/uninstall (`teamproxy-gemini-relay`).
6. **`crates/xtask`** — Pure-Rust icon renderer (`icon.png`, `tray-icon.png`, `AppIcon.icns`, `icon.ico`), 3-OS packager (`package-macos`, `package-windows`, `package-linux`), and SuyaLabs-only (`9LNWS9X5P2`) macOS codesign/notarization runner (strictly blocks Selvi `22SPZTUMWM`).

## Hard constraints (do not break these)

1. **100% Pure Rust — zero legacy JS/TS/Python/Shell files.** `git ls-files '*.js' '*.mjs' '*.ts' '*.py' '*.sh' '*.cmd' ':!.claude/herdr-verify.sh'` must stay `0`. The only exception is `.claude/herdr-verify.sh`, the landing-check contract `hc-lane land`/the merger require (it only runs the verification commands below).
2. **Zero OpenSSL / `native-tls` / C-crypto dependencies.** Always use `rustls` + `rustls-rustcrypto` + `webpki-roots` (`default-features = false`). `cargo tree | grep -iE "openssl|native-tls|aws-lc|ring"` must remain empty so cross-OS checks work with zero C toolchains.
3. **Strict OS isolation.** All `#[cfg(target_os|unix|windows)]` code belongs exclusively in `crates/teamproxy-platform/src/{macos,linux,windows}.rs`.
4. **Never hardcode `agy` OAuth secrets.** Always resolve via config override or binary scan + side-effect-free token probe.
5. **No external network traffic in tests.** Use config test hooks (`anthropicTokenUrl`, `codexTokenUrl`, `agyTokenUrl`, `grokTokenUrl`, `grokDeviceUrl`, `upstream`, `cursorUpstream`, `cursorAgentUpstream`) pointing at local loopback test servers, and terminate every spawned server/task immediately after each test. Test servers bind `127.0.0.1:0` and the test reads the port they got (a spawned daemon runs with `--port 0` and its `.server.json` names the port; only a test of "bind the configured port" uses `daemon_port`; the CLI's start/restart waits follow the config's `lifecycleWaitMs`, which daemon tests set to `HANG_GUARD`); tests wait for completion signals, never fixed sleeps, under the one shared hang guard — helpers live in the dev-only `crates/teamproxy-testkit` (`wait_until`, `within`, `HANG_GUARD`, `closed_port`, `ReservedPort`, `daemon_port`), and its `timing_lint` test fails on a new fixed sleep, ad-hoc `timeout(Duration…)` or port-releasing helper.
6. **Fork boundary.** This is `cineraria01/teamproxy`. Never push, open PRs, or file issues against upstream repositories.

## Verification commands

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo check --workspace
cargo check --workspace --target x86_64-pc-windows-msvc
cargo check --workspace --target x86_64-unknown-linux-gnu
cargo build --bin teamproxy --bin teamproxy-gui
```
