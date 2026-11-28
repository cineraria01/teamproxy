#!/usr/bin/env bash
# Uninstaller for teamclaude-statusline: removes the statusLine entry it
# registered and deletes the scripts. Leaves everything else untouched.
set -euo pipefail

CLAUDE_DIR="${CLAUDE_DIR:-$HOME/.claude}"
CONFIG_DEST="$CLAUDE_DIR/teamclaude-statusline-config.json"
SETTINGS="$CLAUDE_DIR/settings.json"
NODE_BIN=$(command -v node || true)
[ -n "$NODE_BIN" ] || { echo "error: node (Node.js) is required" >&2; exit 1; }

if [ -f "$SETTINGS" ]; then
  # The "ours" rule (src/hud/render.js isOurStatusLine): the installed copy, else this checkout's.
  RENDER="$CLAUDE_DIR/teamclaude-render.mjs"
  SRC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]:-/dev/null}")" 2>/dev/null && pwd || true)"
  if [ ! -f "$RENDER" ] && [ -f "$SRC_DIR/../src/hud/render.js" ]; then RENDER="$SRC_DIR/../src/hud/render.js"; fi
  "$NODE_BIN" - "$SETTINGS" "$CONFIG_DEST" "$CLAUDE_DIR" "$RENDER" <<'JS'
const fs = require('node:fs');
const { pathToFileURL } = require('node:url');
const [settingsPath, configPath, dir, renderPath] = process.argv.slice(2);
const d = new Date(); const p2 = n => String(n).padStart(2, '0');
const backup = `${settingsPath}.bak-${d.getFullYear()}${p2(d.getMonth() + 1)}${p2(d.getDate())}-${p2(d.getHours())}`
  + `${p2(d.getMinutes())}${p2(d.getSeconds())}-${String(process.hrtime()[1]).padStart(9, '0').slice(0, 6)}`;
(async () => {
let isOurs;
try {
  const R = await import(pathToFileURL(renderPath).href);
  isOurs = command => R.isOurStatusLine(command, dir);
} catch {
  // No renderer: an install from before 2026-11-29 (Python), uninstalled through `curl … | bash` (no checkout).
  // The commands our installers wrote: a quoted or bare first word, `node` in front or not, one of our four files.
  const path = require('node:path');
  const real = p => { try { return fs.realpathSync(p); } catch { return p; } };
  const ours = ['statusline-wrapper.mjs', 'statusline-teamclaude.mjs', 'statusline-wrapper.py', 'statusline-teamclaude.py']
    .map(name => real(path.join(dir, name)));
  isOurs = command => {
    if (typeof command !== 'string') return false;
    const words = [...command.trim().matchAll(/'([^']*)'|"([^"]*)"|(\S+)/g)].slice(0, 2).map(m => m[1] ?? m[2] ?? m[3]);
    const script = words.length > 1 && /^node(\.exe)?$/i.test(path.basename(words[0])) ? words[1] : words[0];
    return Boolean(script) && ours.includes(real(script.replace(/^~(?=\/|$)/, process.env.HOME || '')));
  };
}
const settings = JSON.parse(fs.readFileSync(settingsPath, 'utf8'));
const sl = settings.statusLine;
if (isOurs(sl && typeof sl === 'object' ? sl.command : null)) {
  fs.copyFileSync(settingsPath, backup);
  let previous = null;
  try { previous = JSON.parse(fs.readFileSync(configPath, 'utf8')).previousStatusLine ?? null; } catch { previous = null; }
  let message;
  if (previous === null || isOurs(previous && typeof previous === 'object' ? previous.command : null)) {
    delete settings.statusLine;
    message = 'statusLine removed';
  } else {
    settings.statusLine = previous;
    message = 'previous statusLine restored';
  }
  fs.writeFileSync(settingsPath, `${JSON.stringify(settings, null, 2)}\n`);
  console.log(`${message} in ${settingsPath} (backup: ${backup})`);
} else {
  console.log("statusLine in settings.json is not ours; leaving it as-is");
}
})().catch(err => { console.error(`error: ${err.message}`); process.exit(1); });
JS
fi

if [ -n "${TEAMCLAUDE_SHELL_RC:-}" ]; then
  SHELL_RCS=("$TEAMCLAUDE_SHELL_RC")
else
  SHELL_RCS=("$HOME/.bashrc" "$HOME/.zshrc")
fi

for SHELL_RC in "${SHELL_RCS[@]}"; do
  [ -f "$SHELL_RC" ] || continue
  "$NODE_BIN" - "$SHELL_RC" <<'JS'
const fs = require('node:fs');
const [rcPath] = process.argv.slice(2);
const begin = '# >>> teamclaude-statusline selector >>>';
const end = '# <<< teamclaude-statusline selector <<<';
const content = fs.readFileSync(rcPath, 'utf8');
const start = content.indexOf(begin);
const finish = start >= 0 ? content.indexOf(end, start) : -1;
if (start >= 0 && finish >= 0) {
  const updated = `${(content.slice(0, start) + content.slice(finish + end.length)).trimEnd()}\n`;
  const d = new Date(); const p2 = n => String(n).padStart(2, '0');
  fs.copyFileSync(rcPath, `${rcPath}.bak-${d.getFullYear()}${p2(d.getMonth() + 1)}${p2(d.getDate())}-${p2(d.getHours())}`
    + `${p2(d.getMinutes())}${p2(d.getSeconds())}-${String(process.hrtime()[1]).padStart(9, '0').slice(0, 6)}`);
  fs.writeFileSync(rcPath, updated);
  console.log(`numbered account selector removed from ${rcPath}`);
}
JS
done

# Revert the live-reload patch on @karpeleslab/teamclaude, if we applied it.
PATCHES_DIR="$CLAUDE_DIR/teamclaude-patches"
if [ -x "$PATCHES_DIR/teamclaude-reload-patch.sh" ]; then
  "$PATCHES_DIR/teamclaude-reload-patch.sh" --revert \
    || echo "note: live-reload patch not reverted (already gone, or backup missing); 'npm install -g @karpeleslab/teamclaude' restores stock sources" >&2
  rm -rf "$PATCHES_DIR"
fi

# The Node files, and the Python pair an install before 2026-11-29 left.
rm -f "$CLAUDE_DIR/statusline-teamclaude.mjs" "$CLAUDE_DIR/statusline-wrapper.mjs" "$CLAUDE_DIR/teamclaude-render.mjs" \
  "$CLAUDE_DIR/statusline-teamclaude.py" "$CLAUDE_DIR/statusline-wrapper.py" \
  "$CLAUDE_DIR/teamclaude-selector.sh" "$CONFIG_DEST" \
  "$CLAUDE_DIR/statusline-autoupdate.sh" \
  "$CLAUDE_DIR/teamclaude-statusline-installed-sha" \
  "$CLAUDE_DIR/teamclaude-statusline-update-stamp" \
  "$CLAUDE_DIR/teamclaude-statusline-update.log"
rmdir "$CLAUDE_DIR/.teamclaude-statusline-update.lock" 2>/dev/null || true
echo "Removed TeamClaude status line files from $CLAUDE_DIR"
echo "Note: 'teamclaude probe' was left as-is; run 'teamclaude probe off' if you want it off."
