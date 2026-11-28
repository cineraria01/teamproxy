#!/usr/bin/env bash
# Installer for teamclaude-statusline (the statusline/ folder of the cineraria01/teamproxy fork).
#
#   curl -fsSL "https://raw.githubusercontent.com/cineraria01/teamproxy/main/statusline/install.sh?$(date +%s)" | bash
#
# Options (env vars):
#   CLAUDE_DIR               Claude Code config dir (default: ~/.claude)
#   TEAMCLAUDE_SHELL_RC      shell rc file override (default: ~/.bashrc or ~/.zshrc)
#   NO_PROBE=1               skip enabling `teamclaude probe 300`
#   NO_RELOAD_PATCH=1        skip patching @karpeleslab/teamclaude with the
#                            live-reload commands (see teamclaude-reload-patch.sh)
set -euo pipefail

REPO_RAW="https://raw.githubusercontent.com/cineraria01/teamproxy/main"
CLAUDE_DIR="${CLAUDE_DIR:-$HOME/.claude}"
SCRIPT_DEST="$CLAUDE_DIR/statusline-teamclaude.mjs"
WRAPPER_DEST="$CLAUDE_DIR/statusline-wrapper.mjs"
RENDER_DEST="$CLAUDE_DIR/teamclaude-render.mjs"
SELECTOR_DEST="$CLAUDE_DIR/teamclaude-selector.sh"
AUTOUPDATE_DEST="$CLAUDE_DIR/statusline-autoupdate.sh"
SHA_DEST="$CLAUDE_DIR/teamclaude-statusline-installed-sha"
CONFIG_DEST="$CLAUDE_DIR/teamclaude-statusline-config.json"
SETTINGS="$CLAUDE_DIR/settings.json"

NODE_BIN=$(command -v node || true)
[ -n "$NODE_BIN" ] || { echo "error: node (Node.js) is required" >&2; exit 1; }
CACHE_BUST=$(date +%s)
if ! command -v teamclaude >/dev/null 2>&1; then
  echo "error: teamclaude is required" >&2
  echo "install: npm install -g @karpeleslab/teamclaude" >&2
  echo "then add an account: teamclaude login  (or: teamclaude import)" >&2
  exit 1
fi

TEAMCLAUDE_SERVER_DOWN=0
if TEAMCLAUDE_STATUS=$(teamclaude status --json 2>/dev/null); then
  ACCOUNT_COUNT=$("$NODE_BIN" -e 'let s="";process.stdin.on("data",c=>s+=c).on("end",()=>{try{console.log((JSON.parse(s).accounts||[]).length)}catch{}})' \
    <<< "$TEAMCLAUDE_STATUS" 2>/dev/null || true)
  if [ "$ACCOUNT_COUNT" = 0 ]; then
    echo "error: teamclaude has no accounts" >&2
    echo "add one: teamclaude login  (or: teamclaude import / teamclaude login --api)" >&2
    exit 1
  fi
else
  TEAMCLAUDE_ACCOUNTS=$(teamclaude accounts 2>/dev/null || true)
  if [[ "$TEAMCLAUDE_ACCOUNTS" == *"No accounts configured."* ]]; then
    echo "error: teamclaude has no accounts" >&2
    echo "add one: teamclaude login  (or: teamclaude import / teamclaude login --api)" >&2
    exit 1
  fi
  TEAMCLAUDE_SERVER_DOWN=1
fi

mkdir -p "$CLAUDE_DIR"

# Copy assets from a local checkout when run from the repo, otherwise download. Paths are from the repository root:
# the drawing lives in src/hud/render.js, shared with the account footer.
SRC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]:-/dev/null}")" 2>/dev/null && pwd || true)"
install_asset() {
  local path=$1 destination=$2
  if [ -n "$SRC_DIR" ] && [ -f "$SRC_DIR/install.sh" ] && [ -f "$SRC_DIR/../$path" ]; then
    cp "$SRC_DIR/../$path" "$destination"
  else
    curl -fsSL "$REPO_RAW/$path?v=$CACHE_BUST" -o "$destination"
  fi
}

install_asset src/hud/render.js "$RENDER_DEST"
install_asset statusline/statusline-teamclaude.mjs "$SCRIPT_DEST"
install_asset statusline/statusline-wrapper.mjs "$WRAPPER_DEST"
install_asset statusline/teamclaude-selector.sh "$SELECTOR_DEST"
install_asset statusline/statusline-autoupdate.sh "$AUTOUPDATE_DEST"
chmod +x "$SCRIPT_DEST" "$WRAPPER_DEST" "$AUTOUPDATE_DEST"
chmod 644 "$SELECTOR_DEST" "$RENDER_DEST"

# Record the installed commit so the self-updater reinstalls only on change.
# Best-effort: without a SHA the updater just reinstalls once and records it.
INSTALLED_SHA=""
if [ -n "$SRC_DIR" ] && command -v git >/dev/null 2>&1; then
  INSTALLED_SHA=$(git -C "$SRC_DIR" rev-parse HEAD 2>/dev/null || true)
fi
if [ -z "$INSTALLED_SHA" ] && command -v git >/dev/null 2>&1; then
  INSTALLED_SHA=$(git ls-remote "https://github.com/cineraria01/teamproxy" refs/heads/main 2>/dev/null | cut -f1 || true)
fi
[ -n "$INSTALLED_SHA" ] && echo "$INSTALLED_SHA" > "$SHA_DEST"

# Preserve any existing status line, then register the combined wrapper (run by this Node). The same command and
# "ours" rule live in the renderer just installed (src/hud/render.js), shared with uninstall.sh, the wrapper and
# `<pool> update` (src/update.js syncStatusline).
"$NODE_BIN" - "$SETTINGS" "$CONFIG_DEST" "$CLAUDE_DIR" "$NODE_BIN" "$RENDER_DEST" <<'JS'
const fs = require('node:fs');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const [settingsPath, configPath, dir, node, renderPath] = process.argv.slice(2);
const d = new Date(); const p2 = n => String(n).padStart(2, '0');
const stamp = `${d.getFullYear()}${p2(d.getMonth() + 1)}${p2(d.getDate())}-${p2(d.getHours())}${p2(d.getMinutes())}${p2(d.getSeconds())}`
  + `-${String(process.hrtime()[1]).padStart(9, '0').slice(0, 6)}`;
(async () => {
const R = await import(pathToFileURL(renderPath).href);
const isOurs = (command, names) => R.isOurStatusLine(command, dir, names);

let original = null; let settings = {};
try {
  original = fs.readFileSync(settingsPath, 'utf8');
  settings = JSON.parse(original);
} catch (err) {
  if (err.code !== 'ENOENT') { console.error(`error: ${settingsPath} is not valid JSON; fix it and re-run`); process.exit(1); }
  original = null;
}
let config = {};
try { config = JSON.parse(fs.readFileSync(configPath, 'utf8')); } catch { config = {}; }
if (!config || typeof config !== 'object' || Array.isArray(config)) config = {};
const loaded = JSON.stringify(config);

const previous = settings.statusLine;
const previousCommand = previous && typeof previous === 'object' ? previous.command : null;
const saved = config.previousStatusLine;
if (previous !== undefined && previous !== null && !isOurs(previousCommand)) {
  config.previousStatusLine = previous;
  console.log('preserved existing statusLine; it will run before TeamClaude');
} else if (!('previousStatusLine' in config) || isOurs(saved && typeof saved === 'object' ? saved.command : null)) {
  config.previousStatusLine = null;
}
if (JSON.stringify(config) !== loaded || !fs.existsSync(configPath)) {
  const temporary = `${configPath}.tmp-${process.pid}`;
  fs.writeFileSync(temporary, `${JSON.stringify(config, null, 2)}\n`, { mode: 0o600 });
  fs.renameSync(temporary, configPath);
}

// Already on the Node wrapper before this run: the Python pair is no longer anyone's command, so it goes (never in
// the run that switches, where a running Claude Code may still call the old command).
const wasNode = isOurs(previousCommand, R.STATUSLINE_NODE);
settings.statusLine = { type: 'command', command: R.statusLineCommand(node, dir), refreshInterval: 30 };
const updated = `${JSON.stringify(settings, null, 2)}\n`;
if (updated !== original) {
  if (original !== null) {
    fs.copyFileSync(settingsPath, `${settingsPath}.bak-${stamp}`);
    console.log(`backed up settings to ${settingsPath}.bak-${stamp}`);
  }
  fs.writeFileSync(settingsPath, updated);
}
console.log(`statusLine registered in ${settingsPath}`);
if (wasNode) {
  for (const name of R.STATUSLINE_PYTHON) {
    try { fs.unlinkSync(path.join(dir, name)); console.log(`removed the old ${name}`); } catch { /* already gone */ }
  }
}
})().catch(err => { console.error(`error: ${err.message}`); process.exit(1); });
JS
chmod 600 "$CONFIG_DEST"

if [ "$TEAMCLAUDE_SERVER_DOWN" = 1 ]; then
  echo "warning: TeamClaude proxy is not running; start it with 'teamclaude service install' or 'teamclaude server'" >&2
fi

# Source the numbered account selector after existing aliases/functions. The
# marked block is replaced idempotently and uninstall removes only this block.
SHELL_RC="${TEAMCLAUDE_SHELL_RC:-}"
if [ -z "$SHELL_RC" ]; then
  case "${SHELL##*/}" in
    bash) SHELL_RC="$HOME/.bashrc" ;;
    zsh) SHELL_RC="$HOME/.zshrc" ;;
  esac
fi

if [ -n "$SHELL_RC" ]; then
  "$NODE_BIN" - "$SHELL_RC" "$SELECTOR_DEST" <<'JS'
const fs = require('node:fs');
const path = require('node:path');
const [rcPath, selectorPath] = process.argv.slice(2);
const begin = '# >>> teamclaude-statusline selector >>>';
const end = '# <<< teamclaude-statusline selector <<<';
const quote = s => (/^[\w@%+=:,./-]+$/.test(s) ? s : `'${s.replace(/'/g, `'"'"'`)}'`);
const quoted = quote(selectorPath);
const block = `${begin}\n[ -r ${quoted} ] && . ${quoted}\n${end}`;
let content = '';
try { content = fs.readFileSync(rcPath, 'utf8'); } catch (err) { if (err.code !== 'ENOENT') throw err; }
const original = content;
const start = content.indexOf(begin);
if (start >= 0) {
  const finish = content.indexOf(end, start);
  if (finish < 0) { console.error(`error: incomplete teamclaude-statusline selector block in ${rcPath}`); process.exit(1); }
  content = content.slice(0, start) + content.slice(finish + end.length);
}
const base = content.trimEnd();
const updated = `${base ? `${base}\n\n` : ''}${block}\n`;
if (updated !== original) {
  if (fs.existsSync(rcPath)) {
    const d = new Date(); const p2 = n => String(n).padStart(2, '0');
    const stamp = `${d.getFullYear()}${p2(d.getMonth() + 1)}${p2(d.getDate())}-${p2(d.getHours())}${p2(d.getMinutes())}${p2(d.getSeconds())}`
      + `-${String(process.hrtime()[1]).padStart(9, '0').slice(0, 6)}`;
    fs.copyFileSync(rcPath, `${rcPath}.bak-${stamp}`);
  }
  fs.mkdirSync(path.dirname(rcPath) || '.', { recursive: true });
  fs.writeFileSync(rcPath, updated);
}
console.log(`numbered account selector registered in ${rcPath}`);
JS
else
  echo "warning: numbered selector supports Bash/Zsh only; set TEAMCLAUDE_SHELL_RC to a Bash/Zsh rc file" >&2
fi

# Enable the background quota probe so idle accounts' usage stays fresh.
# It only reads the usage endpoint and does not spend quota.
if [ -z "${NO_PROBE:-}" ]; then
  teamclaude probe 300 || echo "warning: could not enable probe (proxy stopped, or this teamclaude build lacks the probe command; quota still refreshes as requests flow)" >&2
fi

# Live-reload patch for @karpeleslab/teamclaude: adds `teamclaude reload` and
# makes enable/disable/priority apply to the running server without a restart.
# Assets land in ~/.claude/teamclaude-patches/ so the patch can be re-applied
# after `npm update -g` overwrites the package. Skips itself when the build
# already has the endpoint (a fork, or a future upstream) or on NO_RELOAD_PATCH=1.
PATCHES_DIR="$CLAUDE_DIR/teamclaude-patches"
if [ -z "${NO_RELOAD_PATCH:-}" ]; then
  mkdir -p "$PATCHES_DIR"
  install_asset statusline/teamclaude-reload-patch.sh "$PATCHES_DIR/teamclaude-reload-patch.sh"
  install_asset statusline/patches/reload-endpoint.server.js.patch "$PATCHES_DIR/reload-endpoint.server.js.patch"
  install_asset statusline/patches/reload-endpoint.index.js.patch "$PATCHES_DIR/reload-endpoint.index.js.patch"
  chmod +x "$PATCHES_DIR/teamclaude-reload-patch.sh"
  "$PATCHES_DIR/teamclaude-reload-patch.sh" \
    || echo "warning: live-reload patch not applied; account changes need 'teamclaude restart' as before" >&2
fi

echo
echo "Done. Restart Claude Code (or start a new session) to see the status line."
echo "Open a new shell, then use 'claude 1', 'claude 2', ... to pin an account."
