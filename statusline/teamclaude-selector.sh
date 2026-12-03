# Numbered account selector for teamclaude-statusline.
# Sourced by Bash/Zsh; `claude` keeps automatic rotation and `claude N` pins
# the new session to account N (the status-line number = config order; `n` in
# `teamclaude status --json`).
# Like `teamclaude`: no arguments or Claude flags open Claude Code with the
# account footer; a first word (a Claude subcommand) runs directly, without it.

unalias claude 2>/dev/null || true

claude() {
    if ! command -v teamclaude >/dev/null 2>&1; then
        printf 'TeamClaude is not installed. Run: npm install -g @karpeleslab/teamclaude\n' >&2
        return 127
    fi

    case "${1:-}" in
        update)
            command claude "$@"
            return
            ;;
        ''|-*)
            command teamclaude "$@"
            return
            ;;
        *[!0-9]*)
            command teamclaude -- "$@"
            return
            ;;
    esac

    local number=$1 account
    shift
    account=$(command teamclaude status --json 2>/dev/null | node -e '
let raw = "";
process.stdin.on("data", c => { raw += c; }).on("end", () => {
  const accounts = JSON.parse(raw).accounts || [];
  const number = Number(process.argv[1]);
  // `n` is the account number (the status-line number); the array is config order, but `n` wins.
  // Builds without `n` list config order too, so the position is the number there.
  const found = accounts.some(a => "n" in a) ? accounts.find(a => a.n === number)
    : number > 0 && number <= accounts.length ? accounts[number - 1] : null;
  console.log(found?.name || "");
});
' "$number" 2>/dev/null)

    # Fallback for teamclaude builds without `status --json`: ask the running
    # proxy's status endpoint directly (127.0.0.1 only, no environment proxy).
    if [ -z "$account" ]; then
        account=$(node -e '
const fs = require("node:fs");
const http = require("node:http");
let port = 3456; let apiKey = null;
try {
  const proxy = JSON.parse(fs.readFileSync(process.argv[2] + "/.config/teamclaude.json", "utf8")).proxy || {};
  port = proxy.port || 3456;
  apiKey = proxy.apiKey || null;
} catch { /* defaults */ }
const index = Number(process.argv[1]) - 1;
const req = http.get({ host: "127.0.0.1", port, path: "/teamclaude/status", agent: false, timeout: 3000,
  headers: { "x-teamcodex-status-identity": "1", ...(apiKey ? { "x-api-key": apiKey } : {}) } }, res => {
  let raw = "";
  res.on("data", c => { raw += c; }).on("end", () => {
    let accounts = [];
    try { accounts = JSON.parse(raw).accounts || []; } catch { /* none */ }
    console.log(index >= 0 && index < accounts.length ? accounts[index].name || "" : "");
  });
});
req.on("timeout", () => req.destroy());
req.on("error", () => console.log(""));
' "$number" "$HOME" 2>/dev/null)
    fi

    if [ -z "$account" ]; then
        printf 'TeamClaude account number not found: %s\n' "$number" >&2
        return 2
    fi

    printf 'TeamClaude #%s: %s\n' "$number" "$account"
    case "${1:-}" in
        ''|-*) ;;
        *) set -- -- "$@" ;;
    esac
    TEAMCLAUDE_STATUSLINE_INDEX="$number" TC_ACCT="$account" \
        command teamclaude "$@"
}

# The other pools' short names, by the same rule: no arguments or CLI flags open the CLI with the account
# footer (`teamgrok …`), a first word (a CLI subcommand) goes after `--` (`teamgrok -- models`). grok, agy and
# cursor run a subcommand without the footer; the teamcodex wrapper hands `--` to its launcher, so a Codex
# subcommand keeps it (`teamcodex -- resume ID`, docs/install/HUD.md).
# update/login/logout manage the CLI itself (codex, grok and cursor-agent all list them, agy lists update),
# so they go to the real CLI. `cursor-agent` too, so Herdr's Cursor menu entry (it runs `cursor-agent`)
# gets the footer. Each is defined only where its pool wrapper is installed; elsewhere `codex` and the
# others stay as they are. The wrappers and the pool run the real CLI by absolute path or without a shell
# (TEAMCURSOR_CURSOR_BIN, node spawn), so nothing recurses into these functions.
# Each function carries its whole body, calling no helper: Claude Code's shell snapshot drops functions
# whose name starts with a single `_` (typeset +f | grep -vE '^_[^_]').

# A Cursor editor's `cursor` (any executable `cursor` on PATH other than the cursor-agent installer's shim,
# the shim's own find_cursor test) keeps its name; `cursor-agent` is still defined.
_tp_editor= _tp_path=$PATH:
while [ -n "$_tp_path" ]; do
    _tp_dir=${_tp_path%%:*}
    _tp_path=${_tp_path#*:}
    if [ -n "$_tp_dir" ] && [ -f "$_tp_dir/cursor" ] && [ -x "$_tp_dir/cursor" ] \
        && ! [ "$_tp_dir/cursor" -ef "$HOME/.local/bin/cursor" ]; then
        _tp_editor=1
        break
    fi
done

# `agent` is the cursor-agent installer's own name for it, and grok's installer (1.0.100) puts an `agent` link to
# grok ahead of it on PATH, so a bare `agent` ran grok outside any pool. Like every entry here it is a function
# of interactive shells only: a script's `agent` still finds whichever comes first on PATH.
for _tp_entry in codex:teamcodex:codex grok:teamgrok:grok agy:teamagy:agy cursor:teambuild:cursor-agent \
        cursor-agent:teambuild:cursor-agent agent:teambuild:cursor-agent; do
    _tp_name=${_tp_entry%%:*}
    _tp_rest=${_tp_entry#*:}
    _tp_pool=${_tp_rest%%:*}
    _tp_cli=${_tp_rest#*:}
    # sh and `bash --posix` reject `-` in a function name, and that eval error would abort the sourcing shell.
    case $_tp_name in
        *-*) [ -n "${ZSH_VERSION:-}" ] || { [ -n "${BASH_VERSION:-}" ] && ! shopt -oq posix; } || continue ;;
        cursor) [ -z "$_tp_editor" ] || continue ;;
    esac
    # A machine scripts/rename-cursor-pool.mjs has not moved yet has only the old wrapper name.
    if [ "$_tp_pool" = teambuild ] && ! command -v teambuild >/dev/null 2>&1; then _tp_pool=teamcursor; fi
    command -v "$_tp_pool" >/dev/null 2>&1 || continue
    # `cursor agent` is how the cursor-agent installer's `cursor` shim starts the agent: alone or with flags it
    # opens the agent like plain `cursor`.
    _tp_agent=
    if [ "$_tp_cli" = cursor-agent ]; then
        _tp_agent='if [ "${1-}" = agent ]; then
        if [ "$#" -eq 1 ]; then shift; else case "$2" in -*) shift ;; esac; fi
    fi
    '
    fi
    unalias "$_tp_name" 2>/dev/null || true
    # eval: the name comes from the loop, and an alias of that name is gone before this parses.
    eval "$_tp_name"'() {
    '"$_tp_agent"'case "${1-}" in
        update|login|logout) command '"$_tp_cli"' "$@" ;;
        -*) command '"$_tp_pool"' "$@" ;;
        *) if [ "$#" -eq 0 ]; then command '"$_tp_pool"'; else command '"$_tp_pool"' -- "$@"; fi ;;
    esac
}'
done
unset _tp_editor _tp_path _tp_dir _tp_entry _tp_name _tp_rest _tp_pool _tp_cli _tp_agent
