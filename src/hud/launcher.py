#!/usr/bin/env python3
"""Launch Claude Code (teamclaude --claude), Codex (teamcodex), agy (teamagy --agy), grok (teamgrok --grok) or
cursor-agent (teambuild --cursor) with the account footer (footer.js, Node): a Herdr split inside Herdr core, a new
Herdr core terminal outside it. Without hc the CLI runs alone (tmux footer removed 2026-11-13)."""

import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import uuid
from pathlib import Path

from codex_login import login

# Each wrapper names its pool with the first argument (teamcodex passes none). `oneshot` flags print once and
# exit, so a footer would vanish with them; those runs, and runs without a terminal, skip the footer.
# `yolo` is the CLI's own flag that skips every approval; `--yolo` stands for it in every pool.
MODES = {
    "claude": ("teamclaude", "Claude", ("p", "print", "v", "version"), "--dangerously-skip-permissions"),
    "agy": ("teamagy", "agy", ("p", "print", "prompt", "version"), "--dangerously-skip-permissions"),
    "codex": ("teamcodex", "Codex", ("V", "version"), "--dangerously-bypass-approvals-and-sandbox"),
    "grok": ("teamgrok", "Grok", ("p", "single", "prompt-file", "prompt-json", "v", "version"), "--always-approve"),
    # --yolo is cursor-agent's own flag already.
    "cursor": ("teambuild", "Cursor", ("p", "print", "list-models", "v", "version", "h"), "--yolo"),
}
# Subcommands that print and exit (or manage settings), so they skip the footer like the oneshot flags.
# cursor-agent's chat commands (agent, ls, resume) keep it.
ONESHOT_SUBCOMMANDS = {
    "grok": ("agent", "models", "version"),
    "cursor": ("about", "bedrock", "create-chat", "generate-rule", "help", "install-shell-integration", "login",
               "logout", "mcp", "models", "persist", "plugin", "rule", "status", "team",
               "uninstall-shell-integration", "update", "whoami", "worker"),
}
# The caller's choices that must reach the CLI in a new hc terminal (it gets the core's environment, not ours):
# Codex and Claude config homes, and `claude N`'s pinned account.
FORWARD = ("CODEX_HOME", "CLAUDE_CONFIG_DIR", "TC_ACCT", "TEAMCLAUDE_STATUSLINE_INDEX")
# Set in the terminal hc_terminal starts: that launch must never start another one.
HC_STARTED = "TEAMPROXY_HUD_HC_STARTED"


# 2026-12-03 the Cursor pool's commands became teambuild. A machine scripts/rename-cursor-pool.mjs has not moved yet
# has only the old wrapper on PATH and the old config: the same rule as src/config.js OLD_POOL_NAMES (poolConfigPath)
# and statusline/teamclaude-selector.sh, copied here (Python cannot import it).
OLD_NAMES = {"teambuild": "teamcursor"}


def config_path(mode):
    """The pool config the footer reads: Claude's is the file `teamclaude` reads (src/config.js getConfigPath)."""
    if mode == "claude":
        return os.environ.get("TEAMCLAUDE_CONFIG") or str(
            Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "teamclaude.json")
    path = Path.home() / f".config/{MODES[mode][0]}.json"
    old = OLD_NAMES.get(MODES[mode][0])
    if old and not path.exists() and (Path.home() / f".config/{old}.json").exists():
        return str(Path.home() / f".config/{old}.json")
    return str(path)


def remote_client(mode="claude"):
    """The pool config names a remote pool (`client.url`, written by `<pool> remote use`)."""
    try:
        client = json.loads(Path(config_path(mode)).read_text()).get("client") or {}
    except (OSError, ValueError, AttributeError):
        return False
    return isinstance(client, dict) and bool(client.get("url")) and bool(client.get("token"))


def footer_rows(mode):
    """About how many rows the footer draws, from the config's account count (the proxy may not be up yet): the
    header (not Claude), FLEET with two or more accounts, one per account, Codex's cache row and the key line.
    Only for the "is the terminal tall enough" check; the footer sizes its own pane."""
    try:
        count = len(json.loads(Path(config_path(mode)).read_text()).get("accounts") or [])
    except (OSError, ValueError, AttributeError, TypeError):
        count = 0
    return (mode != "claude") + (count > 1) + max(1, count) + (mode == "codex") + 1


def oneshot(arguments, flags):
    return any(a.startswith("-") and a.lstrip("-").split("=")[0] in flags for a in arguments)


def with_effort(arguments):
    # The conversation session gets xhigh from the launcher unless the caller chose an effort; CLAUDE_CODE_EFFORT_LEVEL
    # is not used because it would override subagent effort too (2026-11-04 to 11-09 this was max).
    # The model is never added here: settings.json and the config's launchModel (added by `<pool> run`) choose it.
    if any(a == "--effort" or a.startswith("--effort=") for a in arguments):
        return arguments
    return [*arguments, "--effort", "xhigh"]


def _layout_has_mod(node, mod_name):
    if isinstance(node, dict):
        content = node.get("content")
        if isinstance(content, dict) and content.get("mod") == mod_name:
            return True
        return any(_layout_has_mod(child, mod_name) for child in (node.get("children") or ()))
    if isinstance(node, list):
        return any(_layout_has_mod(child, mod_name) for child in node)
    return False


def herdr_mod_active(mod_name="teamproxy-hud"):
    """True when the user's active Herdr layout embeds the native teamproxy-hud mod (so no split terminal footer
    should be opened alongside it)."""
    override = os.environ.get("TEAMPROXY_HERDR_MOD", "").strip().lower()
    if override in ("0", "false", "no", "off"):
        return False
    if override in ("1", "true", "yes", "on"):
        return True
    app_home = Path(os.environ.get("HERDR_APP_HOME") or (Path.home() / ".config/herdr-app"))
    if not (app_home / "mods" / mod_name / "main.js").is_file():
        return False
    try:
        layout_name = json.loads((app_home / "shared.json").read_text()).get("layout") or "main"
    except (OSError, ValueError, AttributeError):
        return False
    if not isinstance(layout_name, str) or "/" in layout_name or "\\" in layout_name or ".." in layout_name:
        return False
    try:
        layout_doc = json.loads((app_home / "layouts" / f"{layout_name}.json").read_text())
    except (OSError, ValueError):
        return False
    return _layout_has_mod(layout_doc, mod_name)


def herdr_footer(mode, cli):
    """Run the CLI in this Herdr terminal with the account footer as a Herdr split under it. Without
    herdr-app or hc, or when this terminal has no pane (a background hc run), the CLI runs alone and says why in
    one line, except Claude without herdr-app: its status line shows the accounts then."""
    app, hc = shutil.which("herdr-app"), shutil.which("hc")

    # Herdr calls never get the terminal: after a hangup it is gone and a program reading it fails to start.
    def call(*args):
        return json.loads(subprocess.run(args, check=True, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                                         timeout=5).stdout)

    footer, child, pane_file, labeled = {}, [], [], []

    def close():
        if labeled:
            subprocess.run([hc, "label", labeled[0], "teamproxy.pool="],
                           stdin=subprocess.DEVNULL, capture_output=True, timeout=5)
            labeled.clear()
        if footer.get("pane"):
            subprocess.run([app, "do", "pane.close", json.dumps({"pane": footer["pane"]})],
                           stdin=subprocess.DEVNULL, capture_output=True, timeout=5)
        for path in pane_file:
            Path(path).unlink(missing_ok=True)
        pane_file.clear()

    # Hangup or kill reaches the whole job: `teamcodex run` starts the real CLI as its own child, so sending it
    # to the direct child alone would leave the CLI holding the terminal. The launcher, now ignoring both, waits
    # for the CLI and closes the footer. Before the CLI runs it just ends the launcher (through the finally).
    def forward(sig, _frame):
        if not child:
            raise SystemExit(1)
        for each in (signal.SIGHUP, signal.SIGTERM):
            signal.signal(each, signal.SIG_IGN)
        # A shell without job control (`sh -c 'teamcodex; next'`) shares the group: then only the child.
        if os.getpgrp() == os.getpid():
            os.killpg(os.getpgrp(), sig)
        else:
            child[0].send_signal(sig)

    # Ctrl+C belongs to the CLI; the launcher stays to close the footer when the CLI exits.
    signal.signal(signal.SIGINT, signal.SIG_IGN)
    for sig in (signal.SIGHUP, signal.SIGTERM):
        signal.signal(sig, forward)
    env = dict(os.environ)
    # Only a footer this launch opened may hide the Claude status line's table; an inherited value would hide it
    # with no footer to show it.
    env.pop("TEAMCLAUDE_HUD", None)
    try:
        try:
            if not hc:
                raise RuntimeError("hc not installed")
            if not app:
                raise RuntimeError("herdr-app not installed")
            node = shutil.which("node")
            if not node:
                raise RuntimeError("node not installed")
            me = os.environ.get("HC_TERMINAL_ID")
            if not me:
                raise RuntimeError("not in a Herdr terminal")
            embedded_mod = herdr_mod_active()
            # HC_TERMINAL_ID can be inherited from another terminal (a multiplexer, a pty an agent opened): split only
            # when that terminal's program is on this launcher's own tty.
            info = call(hc, "get", me)
            program = str(info.get("pid") or 0)
            tty = subprocess.run(["ps", "-o", "tty=", "-p", program], stdin=subprocess.DEVNULL, capture_output=True,
                                 text=True).stdout.strip()
            if not tty or tty != os.ttyname(0).removeprefix("/dev/"):
                raise RuntimeError(f"{me} is not this terminal")
            if info.get("parent"):
                # Sub-agent / worker terminals belong inside the coordinator's layout rather than spawning another
                # split footer pane under each worker.
                if embedded_mod:
                    env["TEAMCLAUDE_HUD"] = "1"
            else:
                pane = next((t["pane"] for space in call(app, "ls")["spaces"] for tab in space["tabs"]
                             for t in tab["terminals"] if t["terminal"] == me), None)
                if not pane:
                    raise RuntimeError(f"{me} has no pane")
                if embedded_mod:
                    # Embedded native Herdr HUD mod handles the footer inside the Herdr desktop window:
                    # tag this terminal with its pool so the mod recognizes all 5 pools immediately (even before
                    # the CLI emits OSC app info, e.g. Cursor's Workspace Trust prompt), skip the split terminal
                    # footer, and hide the CLI's duplicate status-line table.
                    subprocess.run([hc, "label", me, f"teamproxy.pool={mode}"],
                                   stdin=subprocess.DEVNULL, capture_output=True, timeout=5)
                    labeled.append(me)
                    env["TEAMCLAUDE_HUD"] = "1"
                else:
                    # From the config, not the proxy: `<pool> run` starts a proxy that is not up yet.
                    rows = footer_rows(mode)
                    if shutil.get_terminal_size().lines < rows + 10:
                        raise RuntimeError(f"under {rows + 10} rows")
                    # The footer finds its own pane id in this file (written once the split answers) to resize itself,
                    # and ends when this launcher is gone (--parent-pid; Codex also reads the cache use of the CLI).
                    descriptor, path = tempfile.mkstemp(prefix="teamproxy-footer-", suffix=".pane")
                    os.close(descriptor)
                    pane_file.append(path)
                    pin = os.environ.get("TEAMCLAUDE_STATUSLINE_INDEX", "") if mode == "claude" else ""
                    footer = call(app, "do", "pane.split", json.dumps({
                        "direction": "down", "pane": pane,
                        "argv": [node, str(Path(__file__).resolve().with_name("footer.js")), "--pool", mode,
                                 "--config", config_path(mode), "--parent-pid", str(os.getpid()), "--pane-file", path,
                                 *(["--pin", pin] if pin.isdigit() and int(pin) > 0 else [])]}))
                    if not footer.get("pane"):
                        raise RuntimeError("the split returned no pane")
                    Path(path).write_text(footer["pane"])
                    call(app, "do", "pane.focus", json.dumps({"pane": pane}))
                    # Herdr sizes panes in pixels (about 60 px of chrome plus 20 px a row). This first size is a guess
                    # from the config; the footer then fits its pane to the rows it really draws and really got.
                    call(app, "do", "layout.resize", json.dumps({"id": footer["pane"], "px": min(420, 60 + 20 * rows)}))
                    # Every pool's status line (Claude Code's, and src/hud/pool-statusline.js in the other four CLIs)
                    # drops the table the footer already shows.
                    env["TEAMCLAUDE_HUD"] = "1"
        except Exception as error:
            close()
            footer = {}
            # Without herdr-app (a machine with Herdr core only) Claude loses nothing: with no TEAMCLAUDE_HUD its
            # status line draws the account table itself, so the note would be noise. The other pools have no such
            # fallback.
            if app or mode != "claude":
                print(f"{MODES[mode][0]}: starting without the account footer ({error})", file=sys.stderr)
        child.append(subprocess.Popen(cli, env=env,
                                      preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL)))
        return child[0].wait()
    finally:
        for sig in (signal.SIGHUP, signal.SIGTERM):
            signal.signal(sig, signal.SIG_IGN)
        close()


def hc_terminal(hc, cli, raw):
    """Outside Herdr core: start this launcher again, with the same arguments, in a new hc terminal (there it takes
    the Herdr path) and attach this terminal to it. Detaching (Ctrl+\\) leaves it running; its exit code comes back."""
    # hc terminals get the core's environment, not ours: PATH finds the same wrapper, FORWARD keeps the choices.
    env = ["env", f"{HC_STARTED}=1", *(f"{name}={os.environ[name]}" for name in ("PATH", *FORWARD) if name in os.environ)]
    started = subprocess.run([hc, "run", "--bg", "--json", "--no-parent", "--name", cli.lower() + "-" + uuid.uuid4().hex[:8],
                              "--cwd", os.getcwd(), "--", *env, sys.executable, str(Path(__file__).resolve()), *raw],
                             stdin=subprocess.DEVNULL, capture_output=True, text=True)
    if started.returncode:
        sys.exit(f"Could not start {cli} in Herdr core: " + (started.stderr or started.stdout).strip())
    address = json.loads(started.stdout)["address"]
    subprocess.call([hc, "attach", address])
    got = subprocess.run([hc, "get", "--json", address], stdin=subprocess.DEVNULL, capture_output=True, text=True)
    state = json.loads(got.stdout) if got.returncode == 0 else {}
    if state.get("state") != "finished":
        print(f"{cli} is still running in Herdr core: hc attach {address}", file=sys.stderr)
        return 0
    code = state.get("exit_code")
    if code != 0:
        # It may have ended before the attach showed anything (a missing proxy): show its last lines.
        sys.stderr.write(subprocess.run([hc, "read", "--lines", "20", address], stdin=subprocess.DEVNULL,
                                        capture_output=True, text=True).stdout)
    subprocess.run([hc, "rm", address], stdin=subprocess.DEVNULL, capture_output=True)
    return 1 if code is None else code


def launch(arguments):
    raw = list(arguments)
    mode = arguments[0][2:] if arguments and arguments[0] in ("--claude", "--agy", "--grok", "--cursor") else "codex"
    if mode != "codex":
        arguments = arguments[1:]
    command, cli, flags, yolo = MODES[mode]
    # --keep-alive (the old tmux footer's) is still taken and dropped: an hc terminal always outlives a detach.
    arguments = [yolo if a == "--yolo" else a for a in arguments if a != "--keep-alive"]
    if arguments and arguments[0] == "login" and mode == "codex":
        return login(arguments[1:])
    if arguments == ["--help"]:
        print(f"Usage: {command} [{cli} flags]\n"
              f"  {command}                  {cli} + live account footer\n"
              + ("  teamcodex login [--name NAME]  Add an account with browser callback paste\n"
                 "  teamcodex -- resume ID     Continue an existing conversation\n" if mode == "codex" else
                 f"  {command} -p PROMPT          Print mode, no footer (also without a terminal)\n"
                 f"  {command} -- SUBCOMMAND      {cli} subcommand, no footer\n")
              + (f"  {command}                  … (Claude: --effort xhigh by default)\n" if mode == "claude" else "")
              + f"  {command} --yolo               {cli} without approval prompts ({yolo})\n"
              + "  Outside Herdr core it runs in a new hc terminal: Ctrl+\\ detaches, hc attach ADDRESS reattaches.\n"
              "  Without hc (herdr-core) it runs without the footer.\n"
              f"Requires: Python 3, running {command} proxy; the footer needs Node.js and hc (herdr-core)")
        return 0
    # `teamcodex -- resume ID`: the `--` only gets Codex subcommands past the teamcodex wrapper.
    subcommand = bool(arguments) and arguments[0] == "--"
    if subcommand:
        arguments = arguments[1:]
    proxy = shutil.which(command) or shutil.which(OLD_NAMES.get(command, command))
    if not proxy:
        sys.exit(f"Requires {command} on PATH")
    # A subcommand after `--` runs without the footer, as the help says (Codex keeps it: `teamcodex -- resume ID`).
    if (oneshot(arguments, flags) or (arguments[:1] and arguments[0] in ONESHOT_SUBCOMMANDS.get(mode, ()))
            or (subcommand and mode != "codex") or not (sys.stdin.isatty() and sys.stdout.isatty())):
        os.execv(proxy, [proxy, "run", "--", *arguments])
    if mode == "claude" and not subcommand:
        arguments = with_effort(arguments)
    if mode in ("claude", "codex", "agy", "grok") and remote_client(mode):
        # Client mode (`<pool> remote use`): no local proxy for the footer to read, so no footer at all —
        # quietly, not an error line or an empty table. `<pool> status` shows the remote pool.
        os.execv(proxy, [proxy, "run", "--", *arguments])
    hc = shutil.which("hc")
    if hc and not os.environ.get("HC_TERMINAL_ID") and not os.environ.get(HC_STARTED):
        return hc_terminal(hc, cli, raw)
    # Inside a Herdr terminal the CLI runs in it directly and the footer is a Herdr split below it, so Herdr sees
    # the CLI's working/question/done status. Without hc (or herdr-app) the CLI runs alone and says why.
    return herdr_footer(mode, [proxy, "run", "--", *arguments])


if __name__ == "__main__":
    sys.exit(launch(sys.argv[1:]))
