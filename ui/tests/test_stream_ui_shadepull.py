# SPDX-License-Identifier: MIT
"""capstan-stream-ui wiring of the core top-zone swipe (capstan_ui.shadepull): no tap, no scroll."""
from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace

UI_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(UI_ROOT))



class Feed:
    def __init__(self) -> None:
        self.calls: list[tuple[str, float, float]] = []

    def __call__(self, phase: str, x: float, y: float) -> bool:
        self.calls.append((phase, x, y))
        return True

    @property
    def phases(self) -> list[str]:
        return [c[0] for c in self.calls]


def _app():
    try:
        from capstan_stream_ui import app as A
    except Exception as e:
        raise unittest.SkipTest(f"no GTK: {e}") from e
    from capstan_stream_ui.client import StreamClient

    td = tempfile.TemporaryDirectory()
    a = A.StreamApp(client=StreamClient(run_dir=Path(td.name)))
    a._td = td
    if A.ShadePullGesture.__module__ != "capstan_ui.shadepull":
        td.cleanup()
        raise unittest.SkipTest("capstan_ui.shadepull not installed")
    a.feed = Feed()
    a._shade = A.ShadePullGesture(a.feed)
    a.taps, a.scrolls = [], []
    a.st.handle_tap = lambda x, y: a.taps.append((x, y))
    a.st.scroll_by = lambda d: a.scrolls.append(d)
    return a


def ev(x: float, y: float) -> SimpleNamespace:
    return SimpleNamespace(x=x, y=y)


class TestAppGtk3(unittest.TestCase):
    def setUp(self):
        self.a = _app()
        self.addCleanup(self.a._td.cleanup)

    def touch(self, *points):
        a = self.a
        a._on_press_gtk3(None, ev(*points[0]))
        for p in points[1:]:
            a._on_motion_gtk3(None, ev(*p))
        a._on_release_gtk3(None, ev(*points[-1]))

    def test_swipe_down_from_top_opens_quick_settings_not_a_tap(self):
        self.touch((360, 30), (360, 50), (360, 200), (360, 500))
        self.assertEqual(self.a.feed.phases, ["begin", "move", "move", "move", "end"])
        self.assertEqual(self.a.taps, [], "the control under the finger is not tapped")
        self.assertEqual(self.a.scrolls, [], "the list does not scroll")

    def test_tap_on_header_still_taps(self):
        self.touch((120, 60), (122, 62))
        self.assertEqual(self.a.taps, [(122.0, 62.0)])
        self.assertEqual(self.a.feed.calls, [])

    def test_list_drag_and_bottom_swipe_unchanged(self):
        self.a.st.tab = "library"
        # Drag UP scrolls the list normally (dragging DOWN at scroll=0 triggers pull-to-refresh).
        self.touch((360, 800), (360, 640), (360, 500))
        self.assertTrue(self.a.scrolls)
        self.assertEqual(self.a.taps, [])
        self.a.scrolls.clear()
        self.touch((360, 1270), (360, 1200), (360, 900))   # bottom home zone, upward: smooth home sheet
        self.assertTrue(self.a._home_sheet_on)
        self.assertEqual(self.a.feed.calls, [])
        self.assertEqual(self.a.taps, [])
        # Player tab swipe-down engages the finger-following collapse sheet (no tap, no shade).
        self.a._stop_home_sheet(restore_opaque=False)
        self.a.st.status = {"active": True, "state": "playing", "duration_s": 200.0, "elapsed_s": 10.0}
        self.a.st.tab = "player"
        self.a.st.queue_open = False
        self.touch((360, 500), (360, 620), (360, 820))
        self.assertTrue(self.a._view_sheet_on)
        self.assertEqual(self.a._view_sheet_kind, "collapse")
        self.assertEqual(self.a.taps, [])
        self.assertEqual(self.a.feed.calls, [])

    def test_sideways_from_top_is_not_the_shade(self):
        self.touch((100, 40), (200, 42), (300, 44))
        self.assertEqual(self.a.feed.calls, [])


class TestCore(unittest.TestCase):
    def test_uses_the_core_gesture_and_the_automatic_handler_stands_down(self):
        try:
            from capstan_ui import shadepull, topswipe
        except ImportError as e:
            raise unittest.SkipTest(f"no capstan_ui: {e}") from e
        a = _app()
        self.addCleanup(a._td.cleanup)
        self.assertIsInstance(a._shade, shadepull.ShadePullGesture)
        self.assertTrue(hasattr(a._shade, "took"))
        self.assertGreaterEqual(shadepull.explicit_gestures(), 1)
        self.assertTrue(topswipe.stands_down())   # no handling twice in this process

    def test_without_capstan_ui_the_app_runs_and_never_takes_a_touch(self):
        code = (
            "import sys; sys.modules['capstan_ui'] = None; sys.modules['capstan_ui.shadepull'] = None\n"
            f"sys.path.insert(0, {str(UI_ROOT)!r})\n"
            "from capstan_stream_ui import app as A\n"
            "g = A.ShadePullGesture(A.default_feed())\n"
            "assert A.default_feed() is None\n"
            "assert not g.press(360, 30) and not g.move(360, 300) and not g.release(360, 300)\n"
            "assert not g.on and not g.took\n"
            "print('ok')\n"
        )
        r = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=60, check=False)
        if "No module named 'gi'" in r.stderr or "Namespace Gtk not available" in r.stderr:
            raise unittest.SkipTest("no GTK")
        self.assertEqual(r.stdout.strip(), "ok", r.stderr)


if __name__ == "__main__":
    unittest.main()
