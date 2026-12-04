# SPDX-License-Identifier: MIT
"""capstan-stream-ui asks the daemon whether a service is signed in, never the session files.

Same call as Capstan's Home: {"cmd": "services"} on stream.sock, 0.25 s deadline, booleans and a fixed error code
only. A runtime tripwire makes any touch of $XDG_CONFIG_HOME/capstan-stream (a fake directory here) fail, and a
static check keeps session-file names and config-dir lookups out of the UI package."""
from __future__ import annotations

import ast
import builtins
import io
import json
import os
import socket
import sys
import tempfile
import threading
import time
import unittest
from contextlib import ExitStack
from pathlib import Path
from unittest import mock

UI_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(UI_ROOT))

from capstan_stream_ui import client as C  # noqa: E402
from capstan_stream_ui.client import StreamClient, parse_services_reply, query_services  # noqa: E402

FAKE_TOKEN = "FAKE-TOKEN-not-a-secret-0000"


def reply(tidal=(True, False, None), qobuz=(False, False, None), **extra) -> bytes:
    def ent(t):
        return {"signed_in": t[0], "offline": t[1], "error": t[2]}
    return (json.dumps({"ok": True, "services": {"tidal": ent(tidal), "qobuz": ent(qobuz)}, "services_rev": 1, **extra})
            + "\n").encode()


class FakeDaemon:
    """A unix socket that answers each connection with `answer` (bytes, or a callable(conn))."""

    def __init__(self, path: Path, answer):
        self.path = path
        self.answer = answer
        self.requests: list[bytes] = []
        self.srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.srv.bind(str(path))
        self.srv.listen(8)
        self.srv.settimeout(3)
        self._stop = False
        self.t = threading.Thread(target=self._loop, daemon=True)
        self.t.start()

    def _loop(self):
        while not self._stop:
            try:
                conn, _ = self.srv.accept()
            except OSError:
                return
            with conn:
                try:
                    self.requests.append(conn.recv(4096))
                    if callable(self.answer):
                        self.answer(conn)
                    else:
                        conn.sendall(self.answer)
                except OSError:
                    pass

    def close(self):
        self._stop = True
        try:
            self.srv.close()
        except OSError:
            pass


class ServicesTestBase(unittest.TestCase):
    def setUp(self):
        self.td = tempfile.TemporaryDirectory()
        self.addCleanup(self.td.cleanup)
        self.root = Path(self.td.name)
        self.run = self.root / "run"
        self.run.mkdir()
        # A fake config dir with fake session files: the tripwire proves the UI never opens it.
        self.cfg = self.root / "config" / "capstan-stream"
        self.cfg.mkdir(parents=True)
        (self.cfg / "tidal-session.json").write_text(json.dumps({"access_token": FAKE_TOKEN, "country_code": "PT"}))
        (self.cfg / "qobuz-session.json").write_text(json.dumps({"user_auth_token": FAKE_TOKEN}))
        env = mock.patch.dict(os.environ, {"XDG_CONFIG_HOME": str(self.root / "config"), "HOME": str(self.root)})
        env.start()
        self.addCleanup(env.stop)

    def daemon(self, answer) -> FakeDaemon:
        d = FakeDaemon(self.run / "stream.sock", answer)
        self.addCleanup(d.close)
        return d


class TestParse(unittest.TestCase):
    def test_states(self):
        r = parse_services_reply(json.loads(reply((True, False, None), (True, True, "network"))))
        self.assertTrue(r.known)
        self.assertTrue(r.get("tidal").logged_in and not r.get("tidal").offline)
        self.assertTrue(r.get("qobuz").logged_in and r.get("qobuz").offline)
        self.assertEqual(r.get("qobuz").error, "network")

    def test_auth_expired_and_offline_only_when_signed_in(self):
        r = parse_services_reply(json.loads(reply((False, True, "auth_expired"))))
        self.assertFalse(r.get("tidal").logged_in)
        self.assertFalse(r.get("tidal").offline)
        self.assertEqual(r.get("tidal").error, "auth_expired")

    def test_only_strict_booleans_and_known_codes(self):
        data = {"ok": True, "services": {"tidal": {"signed_in": "true", "offline": 1, "error": "HTTP 500: body"},
                                          "qobuz": {"signed_in": 1}}}
        r = parse_services_reply(data)
        self.assertTrue(r.known)
        for svc in ("tidal", "qobuz"):
            a = r.get(svc)
            self.assertFalse(a.logged_in)
            self.assertFalse(a.offline)
            self.assertIsNone(a.error)

    def test_unsupported_and_bad(self):
        self.assertEqual(parse_services_reply({"ok": False, "error": "invalid request"}).reason, C.REASON_UNSUPPORTED)
        self.assertEqual(parse_services_reply([]).reason, C.REASON_BAD_REPLY)
        self.assertEqual(parse_services_reply({"ok": True}).reason, C.REASON_BAD_REPLY)
        self.assertFalse(parse_services_reply({"ok": True}).get("tidal").known)

    def test_leaked_token_is_not_kept(self):
        data = json.loads(reply())
        data["services"]["tidal"]["access_token"] = FAKE_TOKEN
        data["token"] = FAKE_TOKEN
        r = parse_services_reply(data)
        self.assertNotIn(FAKE_TOKEN, repr(r))


class TestQuery(ServicesTestBase):
    def test_roundtrip_sends_the_services_request(self):
        d = self.daemon(reply())
        r = query_services(self.run / "stream.sock")
        self.assertEqual(r.reason, C.REASON_OK)
        self.assertEqual(d.requests, [b'{"cmd": "services"}\n'])

    def test_down_missing_and_stale_socket(self):
        self.assertEqual(query_services(self.run / "stream.sock").reason, C.REASON_DOWN)
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.bind(str(self.run / "stream.sock"))
        s.close()  # stale socket file: ECONNREFUSED
        self.assertEqual(query_services(self.run / "stream.sock").reason, C.REASON_DOWN)

    def test_slow_daemon_times_out_within_the_deadline(self):
        def slow(conn):
            time.sleep(0.6)
        self.daemon(slow)
        t0 = time.monotonic()
        r = query_services(self.run / "stream.sock", timeout=0.2)
        self.assertEqual(r.reason, C.REASON_TIMEOUT)
        self.assertLess(time.monotonic() - t0, 0.5)

    def test_oversized_truncated_and_garbage(self):
        self.daemon(b"x" * (C.SERVICES_MAX_REPLY + 10))
        self.assertEqual(query_services(self.run / "stream.sock").reason, C.REASON_BAD_REPLY)

    def test_truncated(self):
        self.daemon(b'{"ok": true, "serv')
        self.assertEqual(query_services(self.run / "stream.sock").reason, C.REASON_BAD_REPLY)

    def test_not_json(self):
        self.daemon(b"hello\n")
        self.assertEqual(query_services(self.run / "stream.sock").reason, C.REASON_BAD_REPLY)


class TestClientCache(ServicesTestBase):
    def write_status(self, pid=10, rev=1):
        (self.run / "stream.json").write_text(json.dumps({"pid": pid, "services_rev": rev, "state": "stopped"}))

    def test_asks_again_only_on_rev_or_pid_change(self):
        self.write_status()
        d = self.daemon(reply())
        cli = StreamClient(run_dir=self.run)
        for _ in range(5):
            self.assertTrue(cli.account("tidal").logged_in)
            cli.account("qobuz")
        self.assertEqual(len(d.requests), 1)
        self.write_status(rev=2)
        cli.account("tidal")
        self.assertEqual(len(d.requests), 2)
        self.write_status(pid=11, rev=2)
        cli.account("tidal")
        self.assertEqual(len(d.requests), 3)

    def test_unanswered_retries_after_a_while(self):
        self.write_status()
        d = self.daemon(b'{"ok": false, "error": "invalid request: unknown variant"}\n')
        now = [100.0]
        cli = StreamClient(run_dir=self.run, clock=lambda: now[0])
        self.assertFalse(cli.account("tidal").known)
        cli.account("tidal")
        self.assertEqual(len(d.requests), 1)
        now[0] += C.SERVICES_RETRY_S + 0.1
        cli.account("tidal")
        self.assertEqual(len(d.requests), 2)

    def test_no_socket_no_connect(self):
        cli = StreamClient(run_dir=self.run)
        with mock.patch.object(C, "query_services") as q:
            self.assertFalse(cli.account("tidal").known)
        q.assert_not_called()

    def test_cli_gets_no_config_dir_unless_given(self):
        seen = []

        def fake_run(cmd, **kw):
            seen.append(cmd)
            return mock.Mock(returncode=0, stdout="[]", stderr="")

        with mock.patch.object(C.subprocess, "run", fake_run):
            StreamClient(bin_path="/bin/true", run_dir=self.run).search("tidal", "x")
            StreamClient(bin_path="/bin/true", run_dir=self.run, config_dir="/elsewhere").search("tidal", "x")
        self.assertNotIn("--config-dir", seen[0])
        self.assertIn("--config-dir", seen[1])


class TestNeverTouchesConfig(ServicesTestBase):
    """Runtime tripwire: any file-system call on the (fake) config dir raises."""

    def _guard(self):
        root = str(self.cfg)
        hits: list[str] = []

        def check(p):
            try:
                s = os.fsdecode(os.fspath(p))
            except TypeError:
                return
            if os.path.abspath(s).startswith(root):
                hits.append(s)
                raise AssertionError(f"touched capstan-stream config: {s}")

        def wrap(fn):
            def inner(p, *a, **kw):
                check(p)
                return fn(p, *a, **kw)
            return inner

        stack = ExitStack()
        for mod, name in [(builtins, "open"), (io, "open"), (os, "open"), (os, "stat"), (os, "lstat"),
                          (os, "listdir"), (os, "scandir"), (os, "access"), (os, "readlink"),
                          (os.path, "exists"), (os.path, "isfile"), (os.path, "isdir"),
                          (os.path, "getsize"), (os.path, "getmtime")]:
            stack.enter_context(mock.patch.object(mod, name, wrap(getattr(mod, name))))
        return stack, hits

    def test_account_paths(self):
        self.daemon(reply((True, False, None), (True, False, None)))
        (self.run / "stream.json").write_text(json.dumps({"pid": 1, "services_rev": 1}))
        stack, hits = self._guard()
        with stack:
            cli = StreamClient(run_dir=self.run)
            for svc in ("tidal", "qobuz"):
                self.assertTrue(cli.account(svc).logged_in)
            cli.tidal_account()
            cli.qobuz_account()
            cli.read_status()
            from capstan_stream_ui.state import StreamUIState
            st = StreamUIState(client=cli)
            st.refresh_status()
        self.assertEqual(hits, [])

    def test_tripwire_works(self):
        stack, hits = self._guard()
        with stack, self.assertRaises(AssertionError):
            (self.cfg / "tidal-session.json").read_text()
        self.assertTrue(hits)


class TestStaticNoConfigReads(unittest.TestCase):
    """No session-file names, token field names or config-dir lookups in the UI package (docstrings excluded)."""

    BANNED = ("-session.json", "access_token", "user_auth_token", "refresh_token", "tidal.toml", "qobuz.toml")

    def test_package_source(self):
        bad = []
        for py in sorted((UI_ROOT / "capstan_stream_ui").glob("*.py")):
            tree = ast.parse(py.read_text(encoding="utf-8"))
            docs = set()
            for node in ast.walk(tree):
                if isinstance(node, (ast.Module, ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                    if node.body and isinstance(node.body[0], ast.Expr) and isinstance(node.body[0].value, ast.Constant):
                        docs.add(id(node.body[0].value))
            for node in ast.walk(tree):
                if isinstance(node, ast.Constant) and isinstance(node.value, str) and id(node) not in docs:
                    if any(b in node.value for b in self.BANNED):
                        bad.append(f"{py.name}:{node.lineno}: {node.value!r}")
            for fn in ast.walk(tree):
                if isinstance(fn, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    lits = [n.value for n in ast.walk(fn) if isinstance(n, ast.Constant) and isinstance(n.value, str)
                            and id(n) not in docs]
                    if any(x in ("XDG_CONFIG_HOME", ".config") for x in lits) and any("capstan-stream" in x for x in lits):
                        bad.append(f"{py.name}:{fn.lineno}: {fn.name} builds the capstan-stream config path")
        self.assertEqual(bad, [])


class TestAccountLine(unittest.TestCase):
    def test_lines(self):
        from capstan_stream_ui.client import ServiceAccount as A
        from capstan_stream_ui.render import account_line
        self.assertEqual(account_line("tidal", A("tidal", "TIDAL", known=True, logged_in=True)), ("TIDAL connected", True))
        self.assertEqual(account_line("tidal", A("tidal", "TIDAL", known=True, logged_in=True, offline=True))[1], False)
        self.assertIn("offline", account_line("tidal", A("tidal", "TIDAL", known=True, logged_in=True, offline=True))[0])
        self.assertIn("expired", account_line("qobuz", A("qobuz", "QOBUZ", known=True, error="auth_expired"))[0])
        self.assertIn("not signed in", account_line("qobuz", A("qobuz", "QOBUZ", known=True))[0])
        self.assertIn("unknown", account_line("qobuz", A("qobuz", "QOBUZ"))[0])
        self.assertIn("unknown", account_line("qobuz", None)[0])


if __name__ == "__main__":
    unittest.main()
