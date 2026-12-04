"""Offline lifecycle check with PTYs and fake Herdr programs; no login or inference (tmux footer removed 2026-11-13)."""

import fcntl
import json
import os
from pathlib import Path
import pty
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time

HUD = Path(__file__).resolve().parents[2] / "src/hud"
sys.path.insert(0, str(HUD))
import launcher  # noqa: E402


def eventually(predicate, seconds=8):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.05)
    raise AssertionError("lifecycle condition timed out")


def alive(pid):
    result = subprocess.run(["ps", "-p", str(pid), "-o", "stat="], capture_output=True, text=True)
    return result.returncode == 0 and not result.stdout.strip().startswith("Z")


def kill_left(pid):
    """SIGKILL a process the test left behind; one that ended since alive() said yes is already done."""
    try:
        os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def drain(fd, into):
    try:
        while chunk := os.read(fd, 4096):
            into.append(chunk)
    except OSError:
        pass


def herdr_footer():
    """Inside a Herdr terminal the CLI runs in it directly (so Herdr sees its status) and the footer is a Herdr
    split under it, closed when the CLI exits. Fake herdr-app and hc record what the launcher asked; the fake
    split starts the footer program like Herdr does, so its own end can be watched."""
    with tempfile.TemporaryDirectory(prefix="tcodex-test-") as directory:
        folder = Path(directory)
        calls = folder / "calls.jsonl"
        foot_pid = folder / "foot.pid"
        log = f"open({str(calls)!r}, 'a').write(json.dumps(sys.argv[1:]) + chr(10))\n"
        # herdr-app and hc sit in folders of their own so a run can leave either off PATH (a machine with Herdr core
        # only, or an HC_TERMINAL_ID inherited onto a PATH without hc).
        (folder / "app").mkdir()
        (folder / "core").mkdir()
        (folder / "home").mkdir()
        (folder / "app/herdr-app").write_text(
            f"#!{sys.executable}\nimport json, os, signal, subprocess, sys\n{log}"
            "a = sys.argv[1:]\n"
            "if a[1:2] == ['pane.split']:\n"
            "    foot = subprocess.Popen(json.loads(a[2])['argv'], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,"
            " stderr=subprocess.DEVNULL, start_new_session=True)\n"
            f"    open({str(foot_pid)!r}, 'w').write(str(foot.pid))\n"
            "if a[1:2] == ['pane.close']:\n"
            f"    try: os.kill(int(open({str(foot_pid)!r}).read()), signal.SIGTERM)\n"
            "    except (OSError, ValueError): pass\n"
            "print(json.dumps({'spaces': [{'tabs': [{'terminals': [] if os.environ.get('NO_PANE') else [{'terminal': 't-me', 'pane': 'p-me'}]}]}]}"
            " if a == ['ls'] else {'pane': os.environ.get('SPLIT_PANE', 'p-foot'), 'terminal': 't-foot'}"
            " if a[1:2] == ['pane.split'] else {'ok': True}))\n")
        (folder / "core/hc").write_text(
            f"#!{sys.executable}\nimport json, os, sys\n{log}"
            # t-me's program is on the launcher's tty; t-other's (this check) is not.
            "if sys.argv[1:2] == ['label']: print('{}'); sys.exit(0)\n"
            "a = sys.argv[2]\n"
            "parent = os.environ.get('HC_PARENT') or None\n"
            "print(json.dumps({'pid': os.getppid(), 'parent': parent} if a == 't-me' else {'pid': int(os.environ['TEST_PID'])}))\n")
        for name in ("teamcodex", "teamclaude", "teamgrok", "teamagy"):
            (folder / name).write_text(
                f"#!{sys.executable}\nimport json, os, sys, time\n"
                f"open({str(folder / 'cli.json')!r}, 'w').write(json.dumps([sys.argv[1:], os.environ.get('TEAMCLAUDE_HUD')]))\n"
                # Like `teamcodex run`, the real CLI is a child of the launcher's child.
                "import subprocess\n"
                "slow = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)']) if os.environ.get('SLOW') else None\n"
                f"open({str(folder / 'cli.pid')!r}, 'w').write(str(slow.pid if slow else 0))\n"
                "slow and slow.wait()\n")
        for name in ("app/herdr-app", "core/hc", "teamcodex", "teamclaude", "teamgrok", "teamagy"):
            (folder / name).chmod(0o755)

        def run(arguments, terminal="t-me", stop=None, jobs=True, app=True, core=True, lines=50, **inherited):
            for path in (calls, folder / "cli.json", folder / "cli.pid", foot_pid):
                path.unlink(missing_ok=True)
            runner = (f"import launcher, os, sys\nopen({str(folder / 'launcher.pid')!r}, 'w').write(str(os.getpid()))\n"
                      f"raise SystemExit(launcher.launch({arguments!r}))\n")
            master, slave = pty.openpty()
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", lines, 120, 0, 0))
            # A HOME of its own: the footer must never read this machine's pool configs or reach its proxies.
            env = {k: v for k, v in os.environ.items()
                   if k not in ("LINES", "COLUMNS", "TEAMCLAUDE_HUD", "TEAMCLAUDE_CONFIG", "XDG_CONFIG_HOME",
                                "TEAMCLAUDE_STATUSLINE_INDEX")}
            # Without app (core), no herdr-app (hc) anywhere on PATH, whatever this machine has installed. Whole
            # folders go; what the run needs besides the fakes is the shell's sleep, Node and Python.
            gone = [name for name, keep in (("herdr-app", app), ("hc", core)) if not keep]
            path = [d for d in env["PATH"].split(os.pathsep) if not any((Path(d) / name).exists() for name in gone)]
            fakes = [directory, *([str(folder / "app")] if app else []), *([str(folder / "core")] if core else [])]
            env.update(PATH=os.pathsep.join([*fakes, *path]), HOME=str(folder / "home"),
                       HC_TERMINAL_ID=terminal, SLOW="1" if stop else "", TEST_PID=str(os.getpid()), **inherited)
            env.update(PY=sys.executable, RUNNER=runner, HOLD="3" if stop else "0")

            # A shell owns the pty as its controlling terminal and outlives the launcher, as in a real terminal
            # (the launcher checks that tty; its exit must not hang the terminal up and kill the CLI for it).
            def own_terminal():
                os.setsid()
                fcntl.ioctl(0, termios.TIOCSCTTY, 0)
            # `set -m`: a job of its own, as an interactive shell (or the wrappers' exec) gives the launcher.
            # Without it the launcher shares the shell's group, as under `sh -c 'teamcodex; next'`.
            launched = subprocess.Popen(["/bin/sh", "-c", ("set -m; " if jobs else "")
                                         + '"$PY" -c "$RUNNER"; code=$?; sleep "$HOLD"; exit $code'],
                                        cwd=HUD, preexec_fn=own_terminal, stdin=slave, stdout=slave, stderr=slave,
                                        env=env)
            os.close(slave)
            # Read the terminal like a real one: an exiting shell otherwise waits for unread output to drain.
            output = []
            reader = threading.Thread(target=lambda: drain(master, output), daemon=True)
            reader.start()
            footer_ended = None
            if stop:
                eventually(lambda: (folder / "cli.pid").exists() and foot_pid.exists())
                footer = int(foot_pid.read_text())
                launcher_pid = int((folder / "launcher.pid").read_text())
                if stop == "kill":
                    # SIGKILL (or OOM): no finally, no pane.close. The footer sees its launcher gone and ends.
                    os.kill(launcher_pid, signal.SIGKILL)
                    started = time.monotonic()
                    eventually(lambda: not alive(footer), seconds=5)
                    footer_ended = time.monotonic() - started
                else:
                    os.kill(launcher_pid, signal.SIGTERM)
                    eventually(lambda: calls.exists() and '"pane.close"' in calls.read_text())
                time.sleep(0.3)
                # Only the launcher was signalled; the CLI under `teamcodex run` must not outlive a SIGTERM. Sharing
                # the shell's group, only the direct child gets the signal (the shell must live on).
                grandchild = int((folder / "cli.pid").read_text())
                assert stop == "kill" or not jobs or not alive(grandchild), "the CLI was left running"
                if alive(grandchild):
                    kill_left(grandchild)
            code = launched.wait(timeout=10)
            reader.join(timeout=2)
            os.close(master)
            recorded = [json.loads(line) for line in calls.read_text().splitlines()] if calls.exists() else []
            cli = json.loads((folder / "cli.json").read_text()) if (folder / "cli.json").exists() else None
            if foot_pid.exists():
                pid = int(foot_pid.read_text())
                if alive(pid):
                    # The footer ends by itself within a second of its launcher (its parent check): it may be gone now.
                    kill_left(pid)
            return code, cli, recorded, b"".join(output).decode(), footer_ended

        note = "starting without the account footer"
        # Codex: no config yet (the proxy is not up either): header, one row, the cache row and the key line.
        code, cli, recorded, output, _ = run(["--yolo"])
        # With the footer open, the CLI's own status line (src/hud/pool-statusline.js) drops the table: every pool.
        assert code == 0 and cli == [["run", "--", "--dangerously-bypass-approvals-and-sandbox"], "1"], cli
        # One split, focus back, one first size from the config; no reading of the footer's rows from hc.
        assert [c[:2] for c in recorded] == [["get", "t-me"], ["ls"], ["do", "pane.split"], ["do", "pane.focus"],
                                             ["do", "layout.resize"], ["do", "pane.close"]], recorded
        split = json.loads(recorded[2][2])
        assert split["pane"] == "p-me" and split["direction"] == "down", split
        argv = split["argv"]
        assert Path(argv[0]).name.startswith("node") and argv[1] == str(HUD / "footer.js"), argv
        assert argv[2:4] == ["--pool", "codex"] and argv[argv.index("--parent-pid") + 1] == (folder / "launcher.pid").read_text()
        assert argv[argv.index("--config") + 1] == str(folder / "home/.config/teamcodex.json"), argv
        pane_file = Path(argv[argv.index("--pane-file") + 1])
        assert not pane_file.exists(), "the launcher removes the pane file when it closes the footer"
        assert json.loads(recorded[4][2]) == {"id": "p-foot", "px": 60 + 20 * 4}, recorded[4]
        assert json.loads(recorded[-1][2]) == {"pane": "p-foot"}
        assert note not in output, output
        # More accounts in the config: a taller first size (the footer corrects it from the rows it really gets).
        (folder / "home/.config").mkdir()
        (folder / "home/.config/teamgrok.json").write_text(json.dumps({"accounts": [{"name": f"g{i}"} for i in range(6)]}))
        code, cli, recorded, output, _ = run(["--grok"])
        assert json.loads(next(c for c in recorded if c[:2] == ["do", "layout.resize"])[2])["px"] == 60 + 20 * 9, recorded
        assert cli == [["run", "--"], "1"], cli
        # A split that answers without a pane: the CLI starts alone and says why.
        code, cli, recorded, output, _ = run(["--yolo"], SPLIT_PANE="")
        assert code == 0 and cli[0] == ["run", "--", "--dangerously-bypass-approvals-and-sandbox"], cli
        assert output.count(note) == 1 and "the split returned no pane" in output, output
        # Claude's own status line drops the account table only when the footer shows it; `claude N` pins the row.
        code, cli, recorded, output, _ = run(["--claude"], TEAMCLAUDE_STATUSLINE_INDEX="2")
        assert cli == [["run", "--", "--effort", "xhigh"], "1"], cli
        argv = json.loads(recorded[2][2])["argv"]
        assert argv[2:4] == ["--pool", "claude"] and argv[-2:] == ["--pin", "2"], argv
        # A Claude subcommand after `--` runs directly, without the footer (as the help says).
        code, cli, recorded, output, _ = run(["--claude", "--", "mcp", "list"])
        assert code == 0 and cli == [["run", "--", "mcp", "list"], None] and not recorded, (cli, recorded)
        # Client mode (`teamclaude remote use`): no local proxy to read, so Claude starts quietly with no footer
        # and no Herdr call at all (no note, no empty table).
        client = folder / "client.json"
        client.write_text(json.dumps({"accounts": [], "client": {"url": "https://pool.example.ts.net:8456", "token": "t"}}))
        code, cli, recorded, output, _ = run(["--claude"], TEAMCLAUDE_CONFIG=str(client))
        assert code == 0 and cli == [["run", "--", "--effort", "xhigh"], None], (code, cli)
        assert not recorded and note not in output, (recorded, output)
        client.write_text(json.dumps({"accounts": [], "client": {"url": "https://pool.example.ts.net:8456"}}))
        code, cli, recorded, output, _ = run(["--claude"], TEAMCLAUDE_CONFIG=str(client))
        assert cli == [["run", "--", "--effort", "xhigh"], "1"], cli
        argv = json.loads(recorded[2][2])["argv"]
        assert argv[argv.index("--config") + 1] == str(client), argv
        # Codex, agy and grok in client mode (their own ~/.config/team<pool>.json): no footer either.
        for flag, name, plain in (([], "teamcodex", ["run", "--"]), (["--agy"], "teamagy", ["run", "--"]),
                                  (["--grok"], "teamgrok", ["run", "--"])):
            pool_config = folder / f"home/.config/{name}.json"
            before = pool_config.read_text() if pool_config.exists() else None
            pool_config.write_text(json.dumps({"accounts": [], "client": {"url": "https://pool.example.ts.net:8457", "token": "t"}}))
            code, cli, recorded, output, _ = run(flag)
            assert code == 0 and cli == [plain, None], (name, code, cli)
            assert not recorded and note not in output, (name, recorded, output)
            if before is None:
                pool_config.unlink()
            else:
                pool_config.write_text(before)
        # A terminal too short for the footer starts the CLI alone instead of refusing, and says why.
        code, cli, recorded, output, _ = run(["--grok"], lines=8)
        assert code == 0 and cli == [["run", "--"], None] and "pane.split" not in str(recorded), (code, cli, recorded)
        assert f"teamgrok: {note} (under 19 rows)" in output, output
        # A terminal id that is not this terminal's (inherited) splits nothing; the CLI runs alone, says why, and an
        # inherited TEAMCLAUDE_HUD does not hide the status line's table with no footer to show it.
        code, cli, recorded, output, _ = run(["--claude"], terminal="t-other", TEAMCLAUDE_HUD="1")
        assert code == 0 and cli == [["run", "--", "--effort", "xhigh"], None], (code, cli)
        assert [c[:2] for c in recorded] == [["get", "t-other"]], recorded
        assert f"teamclaude: {note} (t-other is not this terminal)" in output, output
        # Herdr core without herdr-app: Claude starts quietly, its status line draws the account table instead.
        code, cli, recorded, output, _ = run(["--claude"], app=False, TEAMCLAUDE_HUD="1")
        assert code == 0 and not recorded and note not in output, (code, recorded, output)
        assert cli == [["run", "--", "--effort", "xhigh"], None], cli
        # The other pools have no such fallback: they still say why there is no footer, in one line.
        for pool, command in ((None, "teamcodex"), ("--grok", "teamgrok")):
            code, cli, recorded, output, _ = run([pool] if pool else [], app=False)
            assert code == 0 and not recorded and cli[0] == ["run", "--"], (pool, code, cli, recorded)
            assert output.count(note) == 1 and f"{command}: {note} (herdr-app not installed)" in output, (pool, output)
        # Without hc as well it is still a machine without herdr-app: Claude stays quiet.
        code, cli, recorded, output, _ = run(["--claude"], app=False, core=False)
        assert code == 0 and not recorded and note not in output, (code, recorded, output)
        assert cli == [["run", "--", "--effort", "xhigh"], None], cli
        # Codex on a machine with neither (no Herdr at all): the note names hc, the first thing missing.
        code, cli, recorded, output, _ = run([], app=False, core=False)
        assert code == 0 and not recorded and cli[0] == ["run", "--"], (code, cli, recorded)
        assert output.count(note) == 1 and f"teamcodex: {note} (hc not installed)" in output, output
        # herdr-app but no hc on PATH (an inherited HC_TERMINAL_ID): the note names the program that is missing, and
        # Claude says it too.
        for pool, command, argv in (("--claude", "teamclaude", ["--effort", "xhigh"]), (None, "teamcodex", [])):
            code, cli, recorded, output, _ = run([pool] if pool else [], core=False, TEAMCLAUDE_HUD="1")
            assert code == 0 and not recorded and cli == [["run", "--", *argv], None], (pool, code, cli, recorded)
            assert output.count(note) == 1 and f"{command}: {note} (hc not installed)" in output, (pool, output)
        # Worker / sub-agent terminal (parent != None): skip opening a duplicate split footer pane quietly.
        code, cli, recorded, output, _ = run(["--claude"], HC_PARENT="t-lead", lines=8)
        assert code == 0 and cli == [["run", "--", "--effort", "xhigh"], None], (code, cli)
        assert [c[:2] for c in recorded] == [["get", "t-me"]] and note not in output, (recorded, output)
        # Active Herdr layout embedding the native teamproxy-hud mod: no split footer pane, TEAMCLAUDE_HUD=1 set.
        app_home = folder / "home/.config/herdr-app"
        (app_home / "mods/teamproxy-hud").mkdir(parents=True, exist_ok=True)
        (app_home / "layouts").mkdir(parents=True, exist_ok=True)
        (app_home / "mods/teamproxy-hud/main.js").write_text("export default class {}\n")
        (app_home / "shared.json").write_text(json.dumps({"layout": "teamproxy"}))
        (app_home / "layouts/teamproxy.json").write_text(json.dumps({
            "id": "root", "type": "column", "children": [{"id": "hud", "type": "block", "content": {"mod": "teamproxy-hud"}}]
        }))
        code, cli, recorded, output, _ = run(["--claude"], lines=8)
        assert code == 0 and cli == [["run", "--", "--effort", "xhigh"], "1"], (code, cli)
        assert [c[:2] for c in recorded] == [["get", "t-me"], ["ls"], ["label", "t-me"], ["label", "t-me"]] and note not in output, (recorded, output)
        assert recorded[2][2] == "teamproxy.pool=claude" and recorded[3][2] == "teamproxy.pool=", recorded
        # Outside Herdr desktop (an attached hc terminal with no Herdr pane): do NOT suppress the CLI's own
        # terminal status line even when the desktop app has the teamproxy-hud layout configured.
        code, cli, recorded, output, _ = run(["--claude"], NO_PANE="1")
        assert code == 0 and cli == [["run", "--", "--effort", "xhigh"], None], (code, cli)
        assert [c[:2] for c in recorded] == [["get", "t-me"], ["ls"]], recorded
        # Explicit opt-out restores the split terminal footer even when the mod is installed.
        code, cli, recorded, output, _ = run(["--claude"], TEAMPROXY_HERDR_MOD="0")
        assert code == 0 and cli == [["run", "--", "--effort", "xhigh"], "1"] and any(c[:2] == ["do", "pane.split"] for c in recorded), (code, cli, recorded)
        # Clean up mock herdr-app layout so subsequent checks see the plain Herdr path.
        (app_home / "shared.json").unlink()
        # Killing the launcher reaches the CLI and still closes the footer.
        code, cli, recorded, _, _ = run([], stop="term")
        # The shell that started the launcher is not signalled with it (it exits normally, not by SIGTERM).
        assert code >= 0 and recorded[-1][:2] == ["do", "pane.close"], (code, recorded)
        code, cli, recorded, _, _ = run([], stop="term", jobs=False)
        assert code >= 0 and recorded[-1][:2] == ["do", "pane.close"], (code, recorded)
        # SIGKILL of the launcher (its finally never runs): the footer closes its own pane (whatever Herdr does with a
        # pane whose program ended), removes the pane file and ends, within a few seconds.
        for pool in ([], ["--grok"]):
            code, cli, recorded, _, ended = run(pool, stop="kill")
            argv = json.loads(next(c for c in recorded if c[:2] == ["do", "pane.split"])[2])["argv"]
            closes = [json.loads(c[2]) for c in recorded if c[:2] == ["do", "pane.close"]]
            assert closes == [{"pane": "p-foot"}], recorded
            assert not Path(argv[argv.index("--pane-file") + 1]).exists(), "the footer removes its pane file"
            assert ended is not None and ended < 3, ended


def hc_terminal():
    """Outside Herdr core an interactive launch starts the launcher again, same arguments, in a new hc terminal and
    attaches to it: the exit code and a failed run's last lines come back. A fake hc records the calls."""
    with tempfile.TemporaryDirectory(prefix="tcodex-test-") as directory:
        folder = Path(directory)
        calls = folder / "calls.jsonl"
        (folder / "hc").write_text(
            f"#!{sys.executable}\nimport json, os, sys\n"
            f"open({str(calls)!r}, 'a').write(json.dumps(sys.argv[1:]) + chr(10))\n"
            "a, state = sys.argv[1:], os.environ.get('STATE', 'finished')\n"
            "if a[0] == 'run' and os.environ.get('FAIL'): sys.exit('core down')\n"
            "print(json.dumps({'address': 'lucy/t5'}) if a[0] == 'run' else 'boom' if a[0] == 'read' else"
            " json.dumps({'state': state, 'exit_code': int(os.environ.get('CODE', '0')) if state == 'finished' else None})"
            " if a[0] == 'get' else '')\n")
        for name in ("hc", "teamclaude"):
            if name == "teamclaude":
                (folder / name).write_text(f"#!{sys.executable}\nraise SystemExit('the CLI must not run here')\n")
            (folder / name).chmod(0o755)

        def run(arguments, **extra):
            calls.unlink(missing_ok=True)
            master, slave = pty.openpty()
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 50, 120, 0, 0))
            # Only the fakes on PATH: no real hc, no herdr-app.
            env = {"PATH": directory, "HOME": directory, "TC_ACCT": "2", **extra}
            child = subprocess.Popen([sys.executable, str(HUD / "launcher.py"), *arguments], cwd=directory,
                                     stdin=slave, stdout=slave, stderr=slave, env=env)
            os.close(slave)
            output = []
            reader = threading.Thread(target=lambda: drain(master, output), daemon=True)
            reader.start()
            code = child.wait(timeout=10)
            reader.join(timeout=2)
            os.close(master)
            recorded = [json.loads(line) for line in calls.read_text().splitlines()] if calls.exists() else []
            return code, b"".join(output).decode(), recorded

        arguments = ["--claude", "--yolo", "--model", "m", "--keep-alive"]
        code, output, recorded = run(arguments, CODE="3", CLAUDE_CONFIG_DIR=str(folder / "claude-two"))
        assert code == 3 and "boom" in output, (code, output)
        assert [c[0] for c in recorded] == ["run", "attach", "get", "read", "rm"], recorded
        launched = recorded[0]
        assert launched[launched.index("--name") + 1].startswith("claude-") and "--no-parent" in launched
        assert Path(launched[launched.index("--cwd") + 1]).resolve() == Path(directory).resolve(), launched
        # Same raw arguments to the same launcher, marked so it never starts another terminal; caller's choices kept
        # (the Claude config folder too: the new terminal gets the core's environment).
        tail = launched[launched.index("--") + 1:]
        assert tail[:2] == ["env", "TEAMPROXY_HUD_HC_STARTED=1"] and f"PATH={directory}" in tail and "TC_ACCT=2" in tail
        assert f"CLAUDE_CONFIG_DIR={folder / 'claude-two'}" in tail, tail
        assert tail[-len(arguments) - 2:] == [sys.executable, str(HUD / "launcher.py"), *arguments], tail
        assert recorded[1] == ["attach", "lucy/t5"] and recorded[-1] == ["rm", "lucy/t5"]
        # A clean exit is removed quietly with its code.
        code, output, recorded = run(["--claude"])
        assert code == 0 and [c[0] for c in recorded] == ["run", "attach", "get", "rm"], recorded
        # Detached: it keeps running, nothing removed, the address to reattach is shown.
        code, output, recorded = run(["--claude"], STATE="live")
        assert code == 0 and "hc attach lucy/t5" in output and [c[0] for c in recorded] == ["run", "attach", "get"]
        # hc cannot start it: the error comes back, nonzero.
        code, output, recorded = run(["--claude"], FAIL="1")
        assert code != 0 and "core down" in output and [c[0] for c in recorded] == ["run"], output
        # The launch inside that terminal never starts another one: there, outside a Herdr pane, the CLI runs alone.
        (folder / "teamclaude").write_text(f"#!{sys.executable}\nprint('direct', *__import__('sys').argv[1:])\n")
        code, output, recorded = run(["--claude"], TEAMPROXY_HUD_HC_STARTED="1")
        assert code == 0 and "direct run -- --effort xhigh" in output and not recorded, output
        # Print mode still runs directly, never through hc.
        code, output, recorded = run(["--claude", "-p", "hi"])
        assert code == 0 and "direct run -- -p hi" in output and not recorded, output


def check():
    # The footer cases must not see the Herdr terminal this check may run in.
    os.environ.pop("HC_TERMINAL_ID", None)
    # Print/version runs answer once and exit, so they never get a footer. Codex -p is --profile, not print.
    oneshot, modes = launcher.oneshot, launcher.MODES
    assert oneshot(["-p", "hi"], modes["agy"][2]) and oneshot(["--print=x"], modes["claude"][2])
    assert oneshot(["--model", "m", "--prompt", "x"], modes["agy"][2]) and oneshot(["--version"], modes["codex"][2])
    assert not oneshot(["--prompt-interactive", "x"], modes["agy"][2]) and not oneshot(["hi -p"], modes["claude"][2])
    assert not oneshot(["-p", "work"], modes["codex"][2]) and not oneshot([], modes["claude"][2])
    for flags in (["-p", "hi"], ["--single", "x"], ["--prompt-file=f"], ["--prompt-json", "{}"], ["-v"], ["--version"]):
        assert oneshot(flags, modes["grok"][2]), flags
    assert not oneshot(["--model", "grok-4.7"], modes["grok"][2])
    assert modes["grok"][1] == "Grok" and modes["grok"][3] == "--always-approve"
    for flags in (["-p", "hi"], ["--print"], ["--list-models"], ["-v"], ["--version"]):
        assert oneshot(flags, modes["cursor"][2]), flags
    assert not oneshot(["--model", "gpt-5"], modes["cursor"][2]) and not oneshot(["--resume", "x"], modes["cursor"][2])
    assert modes["cursor"][1] == "Cursor" and modes["cursor"][3] == "--yolo"
    # Claude conversations default to --effort xhigh; an explicit effort (max included) is kept.
    assert launcher.with_effort([]) == ["--effort", "xhigh"]
    assert launcher.with_effort(["--effort", "high"]) == ["--effort", "high"]
    assert launcher.with_effort(["--effort", "max"]) == ["--effort", "max"]
    assert launcher.with_effort(["--effort=low", "-c"]) == ["--effort=low", "-c"]
    assert launcher.with_effort(["--dangerously-skip-permissions"]) == ["--dangerously-skip-permissions", "--effort", "xhigh"]
    with tempfile.TemporaryDirectory(prefix="tcodex-test-") as directory:
        fake = Path(directory) / "teamagy"
        fake.write_text(f"#!{sys.executable}\nimport json, sys\nprint(json.dumps(sys.argv[1:]))\n")
        fake.chmod(0o755)
        env = {**os.environ, "PATH": directory + os.pathsep + os.environ["PATH"]}
        for arguments in (["-p", "hi"], ["--model", "m"]):  # print mode, or no terminal: run directly
            result = subprocess.run([sys.executable, str(HUD / "launcher.py"), "--agy", *arguments], env=env,
                                    stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=10)
            assert json.loads(result.stdout) == ["run", "--", *arguments], (arguments, result.stdout, result.stderr)
        # --yolo becomes each CLI's own skip-all-approvals flag; --keep-alive (old, ours) is dropped wherever it sits.
        for name in ("teamclaude", "teamcodex", "teamgrok", "teambuild"):
            (Path(directory) / name).write_text(fake.read_text())
            (Path(directory) / name).chmod(0o755)
        for pool, arguments, expected in (
                ("--agy", ["--yolo", "-p", "hi"], ["--dangerously-skip-permissions", "-p", "hi"]),
                ("--claude", ["-p", "hi", "--yolo"], ["-p", "hi", "--dangerously-skip-permissions"]),
                ("--grok", ["--yolo", "-p", "hi"], ["--always-approve", "-p", "hi"]),
                ("--grok", ["--", "models"], ["models"]),
                ("--cursor", ["--yolo", "-p", "hi"], ["--yolo", "-p", "hi"]),
                ("--cursor", ["--list-models"], ["--list-models"]),
                ("--cursor", ["--", "status"], ["status"]),
                (None, ["--yolo", "--keep-alive", "--version"], ["--dangerously-bypass-approvals-and-sandbox", "--version"])):
            result = subprocess.run([sys.executable, str(HUD / "launcher.py"), *([pool] if pool else []), *arguments],
                                    env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=10)
            assert json.loads(result.stdout) == ["run", "--", *expected], (arguments, result.stdout, result.stderr)
    # A machine scripts/rename-cursor-pool.mjs has not moved to teambuild yet: only the old wrapper and config.
    with tempfile.TemporaryDirectory(prefix="tcodex-old-name-") as directory:
        old = Path(directory) / "teamcursor"
        old.write_text(f"#!{sys.executable}\nimport json, sys\nprint(json.dumps(['old', *sys.argv[1:]]))\n")
        old.chmod(0o755)
        env = {**os.environ, "PATH": directory + os.pathsep + "/usr/bin:/bin", "HOME": directory}
        result = subprocess.run([sys.executable, str(HUD / "launcher.py"), "--cursor", "-p", "hi"], env=env,
                                stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=10)
        assert json.loads(result.stdout) == ["old", "run", "--", "-p", "hi"], (result.stdout, result.stderr)
        home = os.environ.get("HOME")
        os.environ["HOME"] = directory
        try:
            config = Path(directory) / ".config"
            config.mkdir()
            assert launcher.config_path("cursor") == str(config / "teambuild.json")
            (config / "teamcursor.json").write_text("{}")
            assert launcher.config_path("cursor") == str(config / "teamcursor.json"), "the footer reads the old config"
            (config / "teambuild.json").write_text("{}")
            assert launcher.config_path("cursor") == str(config / "teambuild.json"), "once moved, the new one"
            assert launcher.config_path("grok") == str(config / "teamgrok.json")
        finally:
            os.environ["HOME"] = home
    print("PASS: agy print mode and no terminal skip the footer")
    hc_terminal()
    print("PASS: outside Herdr core an interactive launch runs in a new hc terminal")
    herdr_footer()
    print("PASS: a Herdr terminal runs the CLI in it, the footer as a Herdr split")


if __name__ == "__main__":
    check()
