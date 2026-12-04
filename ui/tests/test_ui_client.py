# SPDX-License-Identifier: MIT
"""Headless unit tests for capstan_stream_ui.client."""
from __future__ import annotations

import json
import socket
import stat
import sys
import tempfile
import threading
import unittest
from pathlib import Path

UI_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(UI_ROOT))

from capstan_stream_ui.client import StreamClient


class TestStreamUiClient(unittest.TestCase):
    def test_account_comes_from_the_daemon(self):
        """Sign-in state is the daemon's services reply (not the session files; see test_ui_services.py)."""
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            cli = StreamClient(run_dir=root)
            acc0 = cli.tidal_account()
            self.assertFalse(acc0.known)
            self.assertFalse(acc0.logged_in)

            sp = root / "stream.sock"
            srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            srv.bind(str(sp))
            srv.listen(1)
            seen: list[dict] = []

            def serve():
                conn, _ = srv.accept()
                with conn:
                    seen.append(json.loads(conn.recv(4096).decode("utf-8")))
                    conn.sendall(
                        b'{"ok":true,"services":{"tidal":{"signed_in":true,"offline":false,"error":null},'
                        b'"qobuz":{"signed_in":false,"offline":false,"error":null}},"services_rev":3}\n'
                    )
                srv.close()

            t = threading.Thread(target=serve, daemon=True)
            t.start()
            cli2 = StreamClient(run_dir=root)
            acc1 = cli2.tidal_account()
            t.join(timeout=2)
            self.assertEqual(seen, [{"cmd": "services"}])
            self.assertTrue(acc1.known)
            self.assertTrue(acc1.logged_in)
            self.assertEqual(acc1.label, "TIDAL")
            qacc = cli2.account("qobuz")  # same report, no second request
            self.assertTrue(qacc.known)
            self.assertFalse(qacc.logged_in)
            self.assertEqual(qacc.label, "QOBUZ")

    def test_search_and_playlists_via_stub_binary(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            stub = root / "capstan-stream"
            stub.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\n"
                "if 'search' in sys.argv:\n"
                "    print(json.dumps([{'id': '55391790', 'title': 'Time', 'artist': 'Pink Floyd', 'album': 'DSOTM', 'duration_s': 423}]))\n"
                "elif 'playlists' in sys.argv:\n"
                "    print(json.dumps([{'id': 'pl-1', 'name': 'Chilled Afternoon', 'track_count': 1}]))\n"
                "elif 'playlist' in sys.argv:\n"
                "    print(json.dumps([{'id': '190405576', 'title': 'Get Lucky', 'artist': 'Daft Punk', 'album': 'RAM', 'duration_s': 367}]))\n",
                encoding="utf-8",
            )
            stub.chmod(stub.stat().st_mode | stat.S_IXUSR)

            cli = StreamClient(bin_path=str(stub), run_dir=root)
            tracks = cli.search_tidal("Pink Floyd Time")
            self.assertEqual(len(tracks), 1)
            self.assertEqual(tracks[0]["id"], "55391790")

            pls = cli.list_tidal_playlists()
            self.assertEqual(pls[0]["name"], "Chilled Afternoon")

            pt = cli.get_tidal_playlist_tracks("pl-1")
            self.assertEqual(pt[0]["title"], "Get Lucky")

    def test_play_queue_socket_roundtrip(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            sp = root / "stream.sock"
            seen: list[dict] = []
            srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            srv.bind(str(sp))
            srv.listen(1)

            def serve():
                conn, _ = srv.accept()
                with conn:
                    raw = conn.recv(4096).decode("utf-8").strip()
                    seen.append(json.loads(raw))
                    conn.sendall(b'{"ok":true,"status":{"active":true,"service_label":"TIDAL"}}\n')
                srv.close()

            t = threading.Thread(target=serve, daemon=True)
            t.start()
            cli = StreamClient(run_dir=root)
            rep = cli.play_queue(["55391790", "190405576"], 1, quality="hi-res")
            t.join(timeout=2)
            self.assertTrue(rep["ok"])
            self.assertEqual(
                seen[0],
                {
                    "cmd": "play_queue",
                    "service": "tidal",
                    "track_ids": ["55391790", "190405576"],
                    "index": 1,
                    "quality": "hi-res",
                },
            )

    def _play_queue_payload(self, **kw):
        import json
        import socket
        import tempfile
        import threading
        from pathlib import Path

        from capstan_stream_ui.client import StreamClient

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            sp = root / "stream.sock"
            seen: list[dict] = []
            srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            srv.bind(str(sp))
            srv.listen(1)

            def serve():
                conn, _ = srv.accept()
                with conn:
                    seen.append(json.loads(conn.recv(4096).decode("utf-8").strip()))
                    conn.sendall(b'{"ok":true,"status":{"active":true}}\n')
                srv.close()

            t = threading.Thread(target=serve, daemon=True)
            t.start()
            StreamClient(run_dir=root).play_queue(["1"], 0, **kw)
            t.join(timeout=2)
            return seen[0]

    def test_play_queue_omits_quality_by_default(self):
        """No quality in the request: the daemon uses the service's saved Quality setting."""
        self.assertNotIn("quality", self._play_queue_payload(service="qobuz"))
        self.assertNotIn("quality", self._play_queue_payload(service="tidal", quality=None))
        self.assertEqual(self._play_queue_payload(quality="lossless")["quality"], "lossless")

    def test_state_sends_no_quality_until_a_pill_is_tapped(self):
        from capstan_stream_ui.state import StreamUIState

        calls: list = []

        import tempfile
        from pathlib import Path

        from capstan_stream_ui.client import StreamClient

        class FakeClient(StreamClient):
            def play_queue(self, ids, index=0, *, service="tidal", quality=None):
                calls.append((service, quality))
                return {"ok": True}

        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        st = StreamUIState(client=FakeClient(run_dir=Path(td.name)))
        st.spawn = lambda fn: fn()
        self.assertIsNone(st.quality)
        tracks = [{"id": "1", "title": "a"}, {"id": "2", "title": "b"}]
        st.play_track_list(tracks, 0)
        st.handle_hit("quality:lossless")
        self.assertEqual(st.quality, "lossless")
        st.play_track_list(tracks, 1)
        st.handle_hit("quality:lossless")
        self.assertIsNone(st.quality, "tapping the active pill goes back to the setting")
        st.play_track_list(tracks, 0)
        self.assertEqual(calls, [("tidal", None), ("tidal", "lossless"), ("tidal", None)])

    def test_default_run_dir_prefers_xdg_when_system_dir_unwritable(self):
        import os
        from unittest import mock
        from capstan_stream_ui.client import default_run_dir

        with tempfile.TemporaryDirectory() as td:
            with mock.patch.dict(os.environ, {"XDG_RUNTIME_DIR": td}, clear=False):
                os.environ.pop("CAPSTAN_STREAM_RUN_DIR", None)
                with mock.patch("capstan_stream_ui.client.os.access", return_value=False):
                    self.assertEqual(default_run_dir(), Path(td) / "capstan-stream")

    def test_app_module_imports_on_gtk3(self):
        from capstan_stream_ui import app as stream_app

        self.assertEqual(stream_app.GTK_MAJOR, 3)
        self.assertTrue(hasattr(stream_app, "StreamApp"))
        self.assertFalse(hasattr(stream_app.StreamApp, "_wire_gtk4"))

    def test_app_kinetic_fling_via_pointer_scroll(self):
        from types import SimpleNamespace
        from unittest import mock
        from capstan_stream_ui import app as stream_app

        class _FakePointerScroll:
            def __init__(self, get_range):
                self.get_range = get_range
                self.pos = 0.0
                self.dragging = False
                self.animating = False
                self._steps = 0

            def press(self, _y, pos):
                self.pos = pos
                self.dragging = True
                self.animating = False

            def move(self, y):
                self.pos = max(0.0, self.pos + 20.0)
                return self.pos

            def release(self, _y):
                self.dragging = False
                self.animating = True
                self._steps = 2
                return self.pos

            def advance(self):
                if self._steps <= 0:
                    self.animating = False
                    return False
                self._steps -= 1
                self.pos += 30.0
                if self._steps == 0:
                    self.animating = False
                return True

            def stop(self):
                self.dragging = False
                self.animating = False

        with tempfile.TemporaryDirectory() as td:
            a = stream_app.StreamApp(client=StreamClient(run_dir=Path(td)))
            a.st.tab = "library"
            a.st.max_scroll["library"] = 1000.0
            a._scroller = _FakePointerScroll(a._scroll_range)

            scheduled: list = []
            with mock.patch.object(stream_app.GLib, "timeout_add", side_effect=lambda _ms, fn: (scheduled.append(fn), 42)[1]):
                a._on_press_gtk3(None, SimpleNamespace(x=360.0, y=600.0))
                a._on_motion_gtk3(None, SimpleNamespace(x=360.0, y=540.0))
                a._on_release_gtk3(None, SimpleNamespace(x=360.0, y=520.0))

            self.assertEqual(len(scheduled), 1, "release after drag must schedule kinetic fling timer")
            before = a.st.scroll["library"]
            self.assertTrue(scheduled[0]())
            self.assertGreater(a.st.scroll["library"], before)
            self.assertFalse(scheduled[0](), "fling timer stops once PointerScroll finishes animating")
            self.assertEqual(a._fling_id, 0)


if __name__ == "__main__":
    unittest.main()
