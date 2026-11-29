"""Offline login flow check: python3 test/hud/test_login.py. No OAuth or model calls."""

import os
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

from loopback_http import LoopbackHTTPServer

HUD = Path(__file__).resolve().parents[2] / "src/hud"
sys.path.insert(0, str(HUD))
from codex_login import forward_callback, login_context


def check() -> None:
    expected = ('current-state', 1455)
    for url in (
        'https://localhost:1455/auth/callback?code=secret&state=current-state',
        'http://example.com:1455/auth/callback?code=secret&state=current-state',
        'http://localhost:1456/auth/callback?code=secret&state=current-state',
        'http://localhost:1455/other?code=secret&state=current-state',
        'http://user@localhost:1455/auth/callback?code=secret&state=current-state',
        'http://localhost:1455/auth/callback?code=secret&state=stale',
        'http://localhost:1455/auth/callback?code=secret&state=current-state&state=',
        'http://localhost:1455/auth/callback?code=&state=current-state',
        'http://localhost:1455/auth/callback?code=secret&state=current-state#fragment',
        'http://local\nhost:1455/auth/callback?code=secret&state=current-state',
    ):
        try:
            forward_callback(url, expected)
        except ValueError:
            continue
        raise AssertionError('Unsafe callback accepted')
    assert login_context('https://auth.openai.com/oauth/authorize?state=s&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback') == ('s', 1455)
    class RedirectHandler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            self.send_response(302)
            self.send_header('Location', 'http://example.com:1455/success?code=do-not-send')
            self.end_headers()

        def log_message(self, format: str, *args: str) -> None:
            return

    with LoopbackHTTPServer(('127.0.0.1', 0), RedirectHandler) as server:
        worker = threading.Thread(target=server.handle_request)
        worker.start()
        try:
            forward_callback(f'http://localhost:{server.server_port}/auth/callback?code=c&state=s', ('s', server.server_port))
        except ValueError:
            worker.join(timeout=2)
            assert not worker.is_alive()
        else:
            raise AssertionError('External completion redirect accepted')
    # Given a proxy CLI with a real loopback callback server, but no real account.
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        proxy = root / "teamcodex"
        proxy.write_text(f"#!{sys.executable}\nimport sys\nsys.path.insert(0, {str(Path(__file__).resolve().parent)!r})\n" + '''
from http.server import BaseHTTPRequestHandler
from urllib.parse import urlencode
from loopback_http import LoopbackHTTPServer

assert sys.argv[1:] == ['login', '--name', 'test-account'], sys.argv
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == '/auth/callback?code=test-code&state=test-state':
            self.send_response(302)
            self.send_header('Location', '/success')
        elif self.path == '/success':
            self.send_response(200)
        else:
            self.send_response(400)
        self.end_headers()
    def log_message(self, *args):
        return
with LoopbackHTTPServer(('127.0.0.1', 0), Handler) as server:
    query = urlencode({'state': 'test-state', 'redirect_uri':
                       f'http://localhost:{server.server_port}/auth/callback'})
    print('https://auth.openai.com/oauth/authorize?' + query, flush=True)
    for _ in range(2):
        server.handle_request()
print('REGISTERED_TEST_ACCOUNT', flush=True)
''')
        proxy.chmod(0o755)
        env = {**os.environ, "PATH": str(root) + os.pathsep + os.environ["PATH"],
               "HTTP_PROXY": "http://127.0.0.1:1", "ALL_PROXY": "http://127.0.0.1:1"}
        command = [sys.executable, str(HUD / "launcher.py"),
                   "login", "--name", "test-account"]
        # When login is launched and its own callback is pasted into stdin.
        with subprocess.Popen[str](command, env=env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              text=True) as process:
            assert process.stdout is not None
            authorization = process.stdout.readline().strip()
            assert authorization.startswith('https://auth.openai.com/oauth/authorize?'), authorization
            query = parse_qs(urlsplit(authorization).query)
            callback = query['redirect_uri'][0] + '?code=test-code&state=test-state'
            output, _ = process.communicate(callback + '\n', timeout=10)
            # Then the server completed login, with no callback secret printed.
            assert process.returncode == 0, output
            assert 'REGISTERED_TEST_ACCOUNT' in output, output
            assert 'test-code' not in output, output
    print('PASS: login CLI, callback HTTP, account completion, no callback echo')


def check_device_auth_returns_to_the_proxy() -> None:
    """`teamcodex login --device-auth` typed in a terminal: the wrapper sends a terminal `login` to the
    launcher, so the launcher must call `teamcodex login` with input closed (as the paste path does),
    or the wrapper sees a terminal again and calls the launcher again, without end."""
    import importlib.util
    import pty
    import select
    spec = importlib.util.spec_from_file_location(
        'install_teamcodex', Path(__file__).resolve().parents[2] / 'scripts/install_teamcodex.py')
    installer = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(installer)
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        log = root / 'calls.log'
        wrapper = root / 'teamcodex'
        # The installed wrapper's route; past it, the proxy (here: one line). A test-only stop ends a loop.
        wrapper.write_text('#!/bin/sh\n'
                           f'LAUNCHER={str(HUD / "launcher.py")!r}\n'
                           f'LOG={str(log)!r}\n'
                           'echo "wrapper $*" >> "$LOG"\n'
                           '[ "$(wc -l < "$LOG")" -gt 5 ] && { echo LOOPED; exit 99; }\n'
                           + installer.LAUNCHER_ROUTE +
                           'echo "PROXY_LOGIN $*"\n')
        wrapper.chmod(0o755)
        env = {**os.environ, 'PATH': str(root) + os.pathsep + os.environ['PATH']}
        env.pop('HC_TERMINAL_ID', None)
        primary, secondary = pty.openpty()
        process = subprocess.Popen([str(wrapper), 'login', '--device-auth'], env=env,
                                   stdin=secondary, stdout=secondary, stderr=secondary, close_fds=True)
        os.close(secondary)
        output = b''
        try:
            while True:
                ready, _, _ = select.select([primary], [], [], 10)
                if not ready:
                    raise AssertionError('device-auth login did not finish: ' + output.decode(errors='replace'))
                try:
                    chunk = os.read(primary, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                output += chunk
        finally:
            code = process.wait(timeout=10)
            os.close(primary)
        text = output.decode(errors='replace')
        calls = log.read_text().splitlines()
        assert 'LOOPED' not in text, f'the launcher called itself back: {calls}'
        assert code == 0, text
        assert 'PROXY_LOGIN login --device-auth' in text, text
        assert calls == ['wrapper login --device-auth', 'wrapper login --device-auth'], calls
    print('PASS: device-auth login goes launcher → proxy once, no loop')


if __name__ == '__main__':
    check()
    check_device_auth_returns_to_the_proxy()
