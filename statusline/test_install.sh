#!/usr/bin/env bash
# `sh test_install.sh` (bash in POSIX mode) stops at the first `<(…)` yet exits 0: rerun under plain bash.
if [ -z "${BASH_VERSION:-}" ] || shopt -oq posix 2>/dev/null; then exec bash "$0" "$@"; fi
set -euo pipefail

REPO_DIR="$(cd "$(dirname "$0")" && pwd)"
TEST_DIR="$(mktemp -d)"
trap 'rm -rf "$TEST_DIR"' EXIT

# Keep status-line invocations hermetic: a live installation on this machine
# shares the default cache path (and would leak real account data in), the
# status line would otherwise read this machine's proxy on the default port,
# and ANSI colors would break the exact-line greps below.
export TC_SL_CACHE_FILE="$TEST_DIR/statusline-cache.json"
export TEAMCLAUDE_CONFIG="$TEST_DIR/no-proxy.json"
printf '%s\n' '{"proxy":{"port":9}}' > "$TEAMCLAUDE_CONFIG"
# Run from a Claude Code session on another machine's pool, the status line would read that remote pool first.
unset ANTHROPIC_BASE_URL ANTHROPIC_API_KEY
export NO_COLOR=1
export NO_RELOAD_PATCH=1

# json FILE EXPRESSION: run a Node assertion with `j` = the parsed file (and `a` = the other arguments).
json() {
  local file=$1 expression=$2
  shift 2
  node -e 'const fs=require("node:fs");const [f,e,...a]=process.argv.slice(1);const j=JSON.parse(fs.readFileSync(f,"utf8"));
if(!new Function("j","a",`return (${e})`)(j,a)){console.error(`failed: ${e}\n${JSON.stringify(j)}`);process.exit(1)}' \
    "$file" "$expression" "$@"
}
# write_json FILE JS-VALUE [ARGS...]: write a JSON value built from `a` (the other arguments).
write_json() {
  local file=$1 expression=$2
  shift 2
  node -e 'const fs=require("node:fs");const [f,e,...a]=process.argv.slice(1);fs.writeFileSync(f,JSON.stringify(new Function("a",`return (${e})`)(a)))' \
    "$file" "$expression" "$@"
}

TEST_HOME="$TEST_DIR/home"
TEST_BIN="$TEST_DIR/bin"
mkdir -p "$TEST_HOME/.claude" "$TEST_BIN"
# Ubuntu's /etc/bash.bashrc (read even with --rcfile) prints a sudo hint into interactive output unless this exists.
touch "$TEST_HOME/.hushlogin"
printf '%s\n' "alias claude='teamclaude run --'" "export KEEP_ME=1" > "$TEST_HOME/.bashrc"
printf '%s\n' '{"keep": true}' > "$TEST_HOME/.claude/settings.json"

cat > "$TEST_BIN/teamclaude" <<'SH'
#!/usr/bin/env bash
if [ "${1:-}" = status ] && [ "${2:-}" = --json ]; then
  [ -n "${TC_TEST_NO_STATUS:-}" ] && exit 1
  if [ -n "${TC_TEST_NO_ACCOUNTS:-}" ]; then
    printf '%s\n' '{"accounts":[]}'
  elif [ -n "${TC_TEST_ORDERED:-}" ]; then
    # Rows out of config order (an older build listed selection order): `n` = the account number, never the position.
    printf '%s\n' '{"accounts":[{"name":"two@example.com","n":2},{"name":"one@example.com","n":1}]}'
  else
    printf '%s\n' '{"accounts":[{"name":"one@example.com"},{"name":"two@example.com"}]}'
  fi
  exit
fi
printf 'PIN=%s INDEX=%s ARGS=%s\n' \
  "${TC_ACCT:-}" "${TEAMCLAUDE_STATUSLINE_INDEX:-}" "$*"
SH
chmod +x "$TEST_BIN/teamclaude"

cat > "$TEST_BIN/claude" <<'SH'
#!/usr/bin/env bash
printf 'NATIVE=%s\n' "$*"
SH
chmod +x "$TEST_BIN/claude"

install_once() {
  HOME="$TEST_HOME" SHELL=/bin/bash CLAUDE_DIR="$TEST_HOME/.claude" \
    NO_PROBE=1 PATH="$TEST_BIN:$PATH" "$REPO_DIR/install.sh" >/dev/null
}

install_once
first_rc_checksum=$(cksum < "$TEST_HOME/.bashrc")
install_once
test "$first_rc_checksum" = "$(cksum < "$TEST_HOME/.bashrc")"

test -x "$TEST_HOME/.claude/statusline-teamclaude.mjs"
test -x "$TEST_HOME/.claude/statusline-wrapper.mjs"
test -r "$TEST_HOME/.claude/teamclaude-render.mjs"
cmp -s "$TEST_HOME/.claude/teamclaude-render.mjs" "$REPO_DIR/../src/hud/render.js"
test -r "$TEST_HOME/.claude/teamclaude-selector.sh"
test -x "$TEST_HOME/.claude/statusline-autoupdate.sh"
test -s "$TEST_HOME/.claude/teamclaude-statusline-installed-sha"
test "$(grep -c '^# >>> teamclaude-statusline selector >>>$' "$TEST_HOME/.bashrc")" -eq 1
grep -q '^export KEEP_ME=1$' "$TEST_HOME/.bashrc"
# The command runs the wrapper with the Node that ran the install (Claude Code's shell may not find another).
json "$TEST_HOME/.claude/settings.json" \
  'j.keep === true && j.statusLine.command === `${a[0]} ${a[1]}/statusline-wrapper.mjs` && j.statusLine.refreshInterval === 30' \
  "$(command -v node)" "$TEST_HOME/.claude"
# Backups carry a time stamp and an unchanged re-install writes nothing, so the one backup is the user's original.
test ! -e "$TEST_HOME/.claude/settings.json.bak"
backups=("$TEST_HOME/.claude/settings.json.bak-"*)
test "${#backups[@]}" -eq 1
test "$(cat "${backups[0]}")" = '{"keep": true}'
rc_backups=("$TEST_HOME/.bashrc.bak-"*)
test "${#rc_backups[@]}" -eq 1
! grep -q 'teamclaude-statusline selector' "${rc_backups[0]}"
# The registered command draws (the proxy is down here: the rows come from `teamclaude status --json`).
drawn=$(printf '%s\n' '{"model":{"display_name":"Fable 5"}}' | HOME="$TEST_HOME" PATH="$TEST_BIN:$PATH" \
  /bin/sh -c "$(node -e 'console.log(JSON.parse(require("node:fs").readFileSync(process.argv[1],"utf8")).statusLine.command)' \
  "$TEST_HOME/.claude/settings.json")")
grep -q '^Fable 5$' <<< "$drawn"
grep -q '^  1\. one@example.c' <<< "$drawn"

selected=$(HOME="$TEST_HOME" PATH="$TEST_BIN:$PATH" \
  bash --noprofile --rcfile "$TEST_HOME/.bashrc" -ic 'claude 2 --continue' 2>/dev/null)
grep -q 'TeamClaude #2: two@example.com' <<< "$selected"
grep -q 'PIN=two@example.com INDEX=2 ARGS=--continue' <<< "$selected"
# `claude N` picks the account numbered N (its status-line number), not the Nth row.
selected=$(HOME="$TEST_HOME" PATH="$TEST_BIN:$PATH" TC_TEST_ORDERED=1 \
  bash --noprofile --rcfile "$TEST_HOME/.bashrc" -ic 'claude 1' 2>/dev/null)
grep -q 'TeamClaude #1: one@example.com' <<< "$selected"
grep -q 'PIN=one@example.com INDEX=1' <<< "$selected"
# Flags open the footer launcher (`teamclaude …`); a first word is a Claude subcommand (`teamclaude -- …`).
routed=$(HOME="$TEST_HOME" PATH="$TEST_BIN:$PATH" \
  bash --noprofile --rcfile "$TEST_HOME/.bashrc" -ic 'claude; claude -c; claude mcp list; claude 2 mcp list' 2>/dev/null)
grep -qx 'PIN= INDEX= ARGS=' <<< "$routed"
grep -qx 'PIN= INDEX= ARGS=-c' <<< "$routed"
grep -qx 'PIN= INDEX= ARGS=-- mcp list' <<< "$routed"
grep -qx 'PIN=two@example.com INDEX=2 ARGS=-- mcp list' <<< "$routed"

updated=$(HOME="$TEST_HOME" PATH="$TEST_BIN:$PATH" \
  bash --noprofile --rcfile "$TEST_HOME/.bashrc" -ic 'claude update' 2>/dev/null)
grep -qx 'NATIVE=update' <<< "$updated"

# codex/grok/agy/cursor/cursor-agent go to their pool wrappers by the same rule; update/login/logout go to the
# real CLI. Each stub prints every argument in brackets, so argument boundaries are checked too.
stub() {
  printf '#!/bin/sh\nprintf "%%s" "%s"; for a; do printf " [%%s]" "$a"; done; echo\n' "$2" > "$1"
  chmod +x "$1"
}
for pool in teamcodex teamgrok teamagy teambuild; do stub "$TEST_BIN/$pool" "$pool"; done
for cli in codex grok agy cursor-agent; do stub "$TEST_BIN/$cli" "REAL $cli"; done
# Hermetic PATH: a real Cursor editor or installer shim on this machine must not decide what `cursor` is.
SHORT_PATH="$TEST_BIN:/usr/bin:/bin"
SELECTOR="$TEST_HOME/.claude/teamclaude-selector.sh"
short_calls='codex
codex --no-daemon
codex resume ID
codex exec "a b"
codex update
codex login
codex ""
grok
grok -p hi
grok models
grok logout
agy
agy -c
agy mcp list
agy update
cursor
cursor --yolo
cursor agent
cursor agent --yolo
cursor agent fix it
cursor agent ""
cursor ls
cursor update
cursor-agent
cursor-agent -p hi
cursor-agent agent --yolo
cursor-agent ls
cursor-agent login
agent
agent -p hi
agent ls
agent login'
short_expected='teamcodex
teamcodex [--no-daemon]
teamcodex [--] [resume] [ID]
teamcodex [--] [exec] [a b]
REAL codex [update]
REAL codex [login]
teamcodex [--] []
teamgrok
teamgrok [-p] [hi]
teamgrok [--] [models]
REAL grok [logout]
teamagy
teamagy [-c]
teamagy [--] [mcp] [list]
REAL agy [update]
teambuild
teambuild [--yolo]
teambuild
teambuild [--yolo]
teambuild [--] [agent] [fix] [it]
teambuild [--] [agent] []
teambuild [--] [ls]
REAL cursor-agent [update]
teambuild
teambuild [-p] [hi]
teambuild [--yolo]
teambuild [--] [ls]
REAL cursor-agent [login]
teambuild
teambuild [-p] [hi]
teambuild [--] [ls]
REAL cursor-agent [login]'
check_short() {
  local label=$1 got=$2
  if [ "$got" != "$short_expected" ]; then
    printf 'short names (%s) differ:\n' "$label" >&2
    diff <(printf '%s\n' "$short_expected") <(printf '%s\n' "$got") >&2 || true
    return 1
  fi
}
check_short bash-rc "$(HOME="$TEST_HOME" PATH="$SHORT_PATH" \
  bash --noprofile --rcfile "$TEST_HOME/.bashrc" -ic "$short_calls" 2>/dev/null)"
# An alias of the same name is replaced (the next lines parse after the source).
check_short zsh "$(PATH="$SHORT_PATH" zsh -fc "alias codex=nope
source '$SELECTOR'
$short_calls")"
# Sourced under set -eu, twice.
check_short bash-eu-twice "$(PATH="$SHORT_PATH" bash -c "set -eu
. '$SELECTOR'
. '$SELECTOR'
$short_calls")"
check_short zsh-eu-twice "$(PATH="$SHORT_PATH" zsh -fc "set -eu
source '$SELECTOR'
source '$SELECTOR'
$short_calls")"
# Claude Code's shell snapshot keeps only functions not named `_x…` (typeset +f | grep -vE '^_[^_]'), so each
# function must work from its own body in a fresh shell that sources only the snapshot.
SNAPSHOT="$TEST_DIR/snapshot.zsh"
PATH="$SHORT_PATH" zsh -fc "source '$SELECTOR'
typeset +f | grep -vE '^_[^_]' | while read f; do typeset -f \$f; done > '$SNAPSHOT'"
check_short zsh-snapshot "$(PATH="$SHORT_PATH" zsh -fc "source '$SNAPSHOT'
$short_calls")"

# Without a pool wrapper the short name is left alone (here only teamcodex is installed).
ONLY_CODEX_BIN="$TEST_DIR/only-codex-bin"
mkdir -p "$ONLY_CODEX_BIN"
cp "$TEST_BIN/teamcodex" "$ONLY_CODEX_BIN/"
test "$(PATH="$ONLY_CODEX_BIN:/usr/bin:/bin" bash -c \
  "source '$SELECTOR'; type -t codex; type -t grok agy cursor cursor-agent agent || echo none")" = "function
none"
test "$(PATH="$ONLY_CODEX_BIN:/usr/bin:/bin" zsh -fc \
  "grok() { echo mine; }; source '$SELECTOR'; whence -w codex agy cursor cursor-agent agent; grok")" = "codex: function
agy: none
cursor: none
cursor-agent: none
agent: none
mine"

# A machine scripts/rename-cursor-pool.mjs has not moved yet has only the old wrapper name: the Cursor names go there.
OLD_NAME_BIN="$TEST_DIR/old-name-bin"
mkdir -p "$OLD_NAME_BIN"
stub "$OLD_NAME_BIN/teamcursor" "teamcursor"
test "$(PATH="$OLD_NAME_BIN:/usr/bin:/bin" bash -c \
  "source '$SELECTOR'; cursor ls; agent -p hi")" = "teamcursor [--] [ls]
teamcursor [-p] [hi]"

# A Cursor editor's `cursor` on PATH keeps its name; `cursor-agent` is still routed. The cursor-agent
# installer's shim ($HOME/.local/bin/cursor) is not an editor.
EDITOR_BIN="$TEST_DIR/editor-bin"
mkdir -p "$EDITOR_BIN" "$TEST_HOME/.local/bin"
stub "$EDITOR_BIN/cursor" "EDITOR"
stub "$TEST_HOME/.local/bin/cursor" "SHIM"
test "$(HOME="$TEST_HOME" PATH="$EDITOR_BIN:$SHORT_PATH" bash -c \
  ". '$SELECTOR'; type -t cursor; cursor .; cursor-agent ls")" = "file
EDITOR [.]
teambuild [--] [ls]"
test "$(HOME="$TEST_HOME" PATH="$EDITOR_BIN:$SHORT_PATH" zsh -fc \
  "source '$SELECTOR'; whence -w cursor cursor-agent")" = "cursor: command
cursor-agent: function"
test "$(HOME="$TEST_HOME" PATH="$TEST_HOME/.local/bin:$SHORT_PATH" bash -c \
  ". '$SELECTOR'; type -t cursor; cursor ls")" = "function
teambuild [--] [ls]"

# POSIX shells cannot name a function `cursor-agent`: sourcing still finishes, `cursor` routes, `cursor-agent` is the CLI.
for posix_sh in "bash --posix" sh; do
  test "$(PATH="$SHORT_PATH" $posix_sh -c \
    ". '$SELECTOR'; cursor ls; cursor-agent -p hi")" = "teambuild [--] [ls]
REAL cursor-agent [-p] [hi]"
done

HOME="$TEST_HOME" SHELL=/bin/zsh CLAUDE_DIR="$TEST_HOME/.claude" \
  PATH="$TEST_BIN:$PATH" \
  "$REPO_DIR/uninstall.sh" >/dev/null

test ! -e "$TEST_HOME/.claude/statusline-teamclaude.mjs"
test ! -e "$TEST_HOME/.claude/statusline-wrapper.mjs"
test ! -e "$TEST_HOME/.claude/teamclaude-render.mjs"
test ! -e "$TEST_HOME/.claude/teamclaude-selector.sh"
! grep -q 'teamclaude-statusline selector' "$TEST_HOME/.bashrc"
grep -q "^alias claude='teamclaude run --'$" "$TEST_HOME/.bashrc"
grep -q '^export KEEP_ME=1$' "$TEST_HOME/.bashrc"
json "$TEST_HOME/.claude/settings.json" 'JSON.stringify(j) === JSON.stringify({ keep: true })'

ORCA_HOOK="$TEST_HOME/orca-statusline.sh"
printf '%s\n' '#!/bin/sh' "printf 'ORCA\\n'" > "$ORCA_HOOK"
chmod +x "$ORCA_HOOK"
write_json "$TEST_HOME/.claude/settings.json" \
  '({ keep: true, statusLine: { type: "command", command: `if [ -x '"'"'${a[0]}'"'"' ]; then /bin/sh '"'"'${a[0]}'"'"'; else cat >/dev/null; fi` } })' \
  "$ORCA_HOOK"
install_once
combined=$(printf '%s\n' '{"model":{"display_name":"Fable 5"}}' | \
  HOME="$TEST_HOME" PATH="$TEST_BIN:$PATH" \
  "$TEST_HOME/.claude/statusline-wrapper.mjs")
grep -q '^ORCA$' <<< "$combined"
grep -q '^Fable 5$' <<< "$combined"
test ! -e "$TEST_HOME/.claude/teamclaude-statusline-update-stamp"

HOME="$TEST_HOME" SHELL=/bin/bash CLAUDE_DIR="$TEST_HOME/.claude" \
  PATH="$TEST_BIN:$PATH" "$REPO_DIR/uninstall.sh" >/dev/null
json "$TEST_HOME/.claude/settings.json" 'j.keep === true && j.statusLine.command.includes(a[0])' "$ORCA_HOOK"

WEIRD_CLAUDE="$TEST_HOME/.claude weird ' \$()"
WEIRD_RC="$TEST_HOME/.weirdrc"
HOME="$TEST_HOME" SHELL=/bin/bash CLAUDE_DIR="$WEIRD_CLAUDE" \
  TEAMCLAUDE_SHELL_RC="$WEIRD_RC" NO_PROBE=1 PATH="$TEST_BIN:$PATH" \
  "$REPO_DIR/install.sh" >/dev/null
bash -n "$WEIRD_RC"
# Claude Code runs statusLine.command through a shell, so a path with spaces or quotes must still run.
weird_cmd=$(node -e 'console.log(JSON.parse(require("node:fs").readFileSync(process.argv[1],"utf8")).statusLine.command)' \
  "$WEIRD_CLAUDE/settings.json")
weird_out=$(printf '%s\n' '{"model":{"display_name":"Fable 5"}}' | HOME="$TEST_HOME" PATH="$TEST_BIN:$PATH" \
  /bin/sh -c "$weird_cmd")
grep -q '^Fable 5$' <<< "$weird_out"
HOME="$TEST_HOME" CLAUDE_DIR="$WEIRD_CLAUDE" TEAMCLAUDE_SHELL_RC="$WEIRD_RC" \
  "$REPO_DIR/uninstall.sh" >/dev/null

NO_ACCOUNT_HOME="$TEST_DIR/no-account-home"
! HOME="$NO_ACCOUNT_HOME" SHELL=/bin/bash CLAUDE_DIR="$NO_ACCOUNT_HOME/.claude" \
  TC_TEST_NO_ACCOUNTS=1 NO_PROBE=1 PATH="$TEST_BIN:$PATH" \
  "$REPO_DIR/install.sh" >/dev/null 2>&1
test ! -e "$NO_ACCOUNT_HOME/.claude/settings.json"

NO_TC_HOME="$TEST_DIR/no-teamclaude-home"
NO_TC_BIN="$TEST_DIR/no-teamclaude-bin"
mkdir -p "$NO_TC_BIN"
ln -s /bin/bash "$NO_TC_BIN/bash"
ln -s "$(command -v node)" "$NO_TC_BIN/node"
! HOME="$NO_TC_HOME" SHELL=/bin/bash CLAUDE_DIR="$NO_TC_HOME/.claude" \
  NO_PROBE=1 PATH="$NO_TC_BIN" "$REPO_DIR/install.sh" >/dev/null 2>&1
test ! -e "$NO_TC_HOME/.claude/settings.json"

# A linked ~/.claude (dotfiles) reinstalled through its real path (what the self-updater passes) is still ours:
# the wrapper must never be saved as the "previous" status line, which made it re-run itself forever.
LINK_HOME="$TEST_DIR/link-home"
mkdir -p "$LINK_HOME" "$TEST_DIR/dotfiles/claude"
ln -s "$TEST_DIR/dotfiles/claude" "$LINK_HOME/.claude"
REAL_CLAUDE="$(cd -P "$LINK_HOME/.claude" && pwd)"
install_at() {
  HOME="$LINK_HOME" SHELL=/bin/bash CLAUDE_DIR="$1" TEAMCLAUDE_SHELL_RC="$LINK_HOME/.bashrc" \
    NO_PROBE=1 PATH="$TEST_BIN:$PATH" "$REPO_DIR/install.sh" >/dev/null
}
install_at "$LINK_HOME/.claude"
install_at "$REAL_CLAUDE"
install_at "$LINK_HOME/.claude/"
json "$REAL_CLAUDE/teamclaude-statusline-config.json" 'j.previousStatusLine === null'

# A config already holding our own wrapper as "previous" is repaired by the next install, and other keys
# (autoUpdate) survive a re-install that preserves a new status line.
write_json "$REAL_CLAUDE/teamclaude-statusline-config.json" \
  '({ previousStatusLine: { type: "command", command: a[0] }, autoUpdate: true })' "$LINK_HOME/.claude/statusline-wrapper.mjs"
install_at "$REAL_CLAUDE"
json "$REAL_CLAUDE/teamclaude-statusline-config.json" 'j.previousStatusLine === null && j.autoUpdate === true && Object.keys(j).length === 2'
write_json "$REAL_CLAUDE/settings.json" '({ statusLine: { type: "command", command: "echo NEWMINE" } })'
install_at "$REAL_CLAUDE"
json "$REAL_CLAUDE/teamclaude-statusline-config.json" 'j.autoUpdate === true && j.previousStatusLine.command === "echo NEWMINE"'

# Last guard: a "previous" command that reaches the wrapper under any spelling runs once, never a chain.
COUNT="$TEST_DIR/previous-count"
# Bounded so an unfixed wrapper stops after five levels instead of forking forever.
write_json "$REAL_CLAUDE/teamclaude-statusline-config.json" \
  '({ previousStatusLine: { type: "command", command: `printf x >> '"'"'${a[0]}'"'"'; [ $(wc -c < '"'"'${a[0]}'"'"') -le 5 ] && exec /bin/sh -c '"'"'${a[1]}'"'"'` } })' \
  "$COUNT" "$LINK_HOME/.claude/statusline-wrapper.mjs"
nested=$(printf '%s\n' '{"model":{"display_name":"Fable 5"}}' | HOME="$LINK_HOME" PATH="$TEST_BIN:$PATH" \
  "$LINK_HOME/.claude/statusline-wrapper.mjs")
test "$(wc -c < "$COUNT" | tr -d ' ')" -eq 1
test "$(grep -c '^Fable 5$' <<< "$nested")" -eq 1

# Uninstall never restores our own wrapper (under another spelling, `node` in front) as the previous status line.
write_json "$REAL_CLAUDE/teamclaude-statusline-config.json" \
  '({ previousStatusLine: { type: "command", command: `node '"'"'${a[0]}'"'"'` } })' "$REAL_CLAUDE/statusline-wrapper.mjs"
HOME="$LINK_HOME" CLAUDE_DIR="$LINK_HOME/.claude" TEAMCLAUDE_SHELL_RC="$LINK_HOME/.bashrc" \
  "$REPO_DIR/uninstall.sh" >/dev/null
json "$REAL_CLAUDE/settings.json" '!("statusLine" in j)'

# An install from before 2026-11-29 (the Python pair, settings on the Python wrapper): a re-install points the
# settings at the Node wrapper and keeps the Python files (a running Claude Code may still call them); the next
# install, with the settings already on Node, removes them. The old wrapper is never kept as "previous".
OLD_HOME="$TEST_DIR/old-home"
mkdir -p "$OLD_HOME/.claude"
for name in statusline-teamclaude.py statusline-wrapper.py; do
  printf '#!/bin/sh\necho OLD %s\n' "$name" > "$OLD_HOME/.claude/$name"
  chmod +x "$OLD_HOME/.claude/$name"
done
write_json "$OLD_HOME/.claude/settings.json" \
  '({ keep: 1, statusLine: { type: "command", command: `'"'"'${a[0]}'"'"'`, refreshInterval: 30 } })' "$OLD_HOME/.claude/statusline-wrapper.py"
printf '%s\n' '{"previousStatusLine": null, "autoUpdate": true}' > "$OLD_HOME/.claude/teamclaude-statusline-config.json"
install_old() {
  HOME="$OLD_HOME" SHELL=/bin/bash CLAUDE_DIR="$OLD_HOME/.claude" TEAMCLAUDE_SHELL_RC="$OLD_HOME/.bashrc" \
    NO_PROBE=1 PATH="$TEST_BIN:$PATH" "$REPO_DIR/install.sh" >/dev/null
}
install_old
json "$OLD_HOME/.claude/settings.json" 'j.keep === 1 && j.statusLine.command.endsWith("/statusline-wrapper.mjs")'
json "$OLD_HOME/.claude/teamclaude-statusline-config.json" 'j.previousStatusLine === null && j.autoUpdate === true'
test -e "$OLD_HOME/.claude/statusline-wrapper.py"
test -e "$OLD_HOME/.claude/statusline-teamclaude.py"
install_old
test ! -e "$OLD_HOME/.claude/statusline-wrapper.py"
test ! -e "$OLD_HOME/.claude/statusline-teamclaude.py"
migrated=$(printf '%s\n' '{"model":{"display_name":"Fable 5"}}' | HOME="$OLD_HOME" PATH="$TEST_BIN:$PATH" \
  /bin/sh -c "$(node -e 'console.log(JSON.parse(require("node:fs").readFileSync(process.argv[1],"utf8")).statusLine.command)' \
  "$OLD_HOME/.claude/settings.json")")
grep -q '^Fable 5$' <<< "$migrated"
! grep -q 'OLD' <<< "$migrated"

# Uninstalling a Python-era install the documented way (`curl … uninstall.sh | bash`: no checkout, no renderer yet)
# removes its statusLine too — never leaves settings.json pointing at the Python files it deletes.
PY_HOME="$TEST_DIR/py-home"
mkdir -p "$PY_HOME/.claude"
for name in statusline-teamclaude.py statusline-wrapper.py; do
  printf '#!/bin/sh\necho OLD\n' > "$PY_HOME/.claude/$name"
  chmod +x "$PY_HOME/.claude/$name"
done
write_json "$PY_HOME/.claude/settings.json" \
  '({ theme: "dark", statusLine: { type: "command", command: `'"'"'${a[0]}'"'"'`, refreshInterval: 30 } })' "$PY_HOME/.claude/statusline-wrapper.py"
printf '%s\n' '{"previousStatusLine": null}' > "$PY_HOME/.claude/teamclaude-statusline-config.json"
(cd "$TEST_DIR" && HOME="$PY_HOME" CLAUDE_DIR="$PY_HOME/.claude" TEAMCLAUDE_SHELL_RC="$PY_HOME/.bashrc" \
  bash < "$REPO_DIR/uninstall.sh" >/dev/null)
json "$PY_HOME/.claude/settings.json" 'JSON.stringify(j) === JSON.stringify({ theme: "dark" })'
test ! -e "$PY_HOME/.claude/statusline-wrapper.py"
# Someone else's command stays, the same way.
mkdir -p "$PY_HOME/.claude"
write_json "$PY_HOME/.claude/settings.json" '({ statusLine: { type: "command", command: "/opt/other/line.sh" } })'
(cd "$TEST_DIR" && HOME="$PY_HOME" CLAUDE_DIR="$PY_HOME/.claude" TEAMCLAUDE_SHELL_RC="$PY_HOME/.bashrc" \
  bash < "$REPO_DIR/uninstall.sh" >/dev/null)
json "$PY_HOME/.claude/settings.json" 'j.statusLine.command === "/opt/other/line.sh"'

# The selector's proxy-endpoint fallback (no `status --json`) reads a HOME with spaces and quotes.
WEIRD_HOME="$TEST_DIR/a b'\"c"
PORT_FILE="$TEST_DIR/status-port"
mkdir -p "$WEIRD_HOME/.config"
node -e '
const http = require("node:http");
const fs = require("node:fs");
const server = http.createServer((req, res) => {
  res.writeHead(200, { "content-type": "application/json" });
  res.end(JSON.stringify({ accounts: [{ name: "one@example.com" }, { name: "two@example.com" }] }));
});
server.listen(0, "127.0.0.1", () => {
  fs.writeFileSync(process.argv[1] + ".tmp", String(server.address().port));
  fs.renameSync(process.argv[1] + ".tmp", process.argv[1]);
});
' "$PORT_FILE" &
STATUS_PID=$!
trap 'kill "$STATUS_PID" 2>/dev/null || true; rm -rf "$TEST_DIR"' EXIT
for _ in $(seq 100); do [ -s "$PORT_FILE" ] && break; sleep 0.1; done
printf '{"proxy":{"port":%s}}\n' "$(cat "$PORT_FILE")" > "$WEIRD_HOME/.config/teamclaude.json"
fallback=$(HOME="$WEIRD_HOME" TC_TEST_NO_STATUS=1 PATH="$TEST_BIN:$PATH" \
  bash -c ". '$REPO_DIR/teamclaude-selector.sh'; claude 2" 2>&1)
kill "$STATUS_PID"
wait "$STATUS_PID" 2>/dev/null || true
grep -q 'PIN=two@example.com INDEX=2' <<< "$fallback"
echo "test_install.sh: ok"
