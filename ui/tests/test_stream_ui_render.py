# SPDX-License-Identifier: MIT
"""Cairo render and interaction tests for the 4-tab native capstan-stream-ui."""
from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import MagicMock

import cairo

UI_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(UI_ROOT))

from capstan_stream_ui import render as R
from capstan_stream_ui.client import ServiceAccount, StreamClient
from capstan_stream_ui.state import StreamUIState


def render_surface(st: StreamUIState) -> cairo.ImageSurface:
    surf = cairo.ImageSurface(cairo.FORMAT_ARGB32, int(R.W), int(R.H))
    cr = cairo.Context(surf)
    R.draw(cr, st, R.W, R.H)
    return surf


class TestStreamUiRenderAndInteraction(unittest.TestCase):
    def _make_state(self) -> tuple[StreamUIState, MagicMock]:
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        client = MagicMock(spec=StreamClient)
        client.account.side_effect = lambda svc: ServiceAccount(
            service=svc,
            label=svc.upper(),
            known=True,
            logged_in=True,
        )
        client.read_status.return_value = {
            "active": True,
            "service": "tidal",
            "service_label": "TIDAL",
            "state": "playing",
            "track_id": "55391790",
            "title": "Time",
            "artist": "Pink Floyd",
            "album": "The Dark Side of the Moon",
            "codec": "FLAC",
            "sample_rate": 96000,
            "bits": 24,
            "elapsed_s": 45.0,
            "duration_s": 423.0,
            "queue_index": 0,
            "queue_len": 10,
        }
        client.search.return_value = [
            {
                "id": "55391790",
                "title": "Time",
                "artist": "Pink Floyd",
                "album": "The Dark Side of the Moon",
                "duration_s": 423,
                "quality_tag": "HIRES_LOSSLESS",
            }
        ]
        client.list_playlists.return_value = [
            {"id": "pl-1", "name": "Chilled Afternoon", "track_count": 1}
        ]
        client.get_playlist_tracks.return_value = [
            {
                "id": "190405576",
                "title": "Get Lucky",
                "artist": "Daft Punk",
                "album": "RAM",
                "duration_s": 367,
                "quality_tag": "LOSSLESS",
            }
        ]
        client.play_queue.return_value = {"ok": True, "status": client.read_status.return_value}
        client.send_daemon.return_value = {"ok": True, "status": client.read_status.return_value}

        st = StreamUIState(
            client=client,
            spawn=lambda fn: fn(),
            idle_add=lambda fn: fn(),
        )
        return st, client

    def test_renders_all_four_tabs_and_registers_hitboxes(self):
        st, _ = self._make_state()

        # 1) Player tab (active Hi-Res TIDAL, full-screen stage matching capstan-player-ui)
        render_surface(st)
        rids = {h.rid for h in st.hits}
        self.assertTrue({"playpause", "prev", "next", "seek", "queue:open"} <= rids)
        self.assertNotIn("stop", rids)  # clean 3-button transport; Stop lives in Queue header
        self.assertNotIn("home", rids)  # legacy top-right gold W mark removed
        if R.player_full_screen(st):
            self.assertIn("player:collapse", rids)
            self.assertFalse(any(h.rid.startswith("tab:") for h in st.hits))

        # 2) Library tab -> playlists -> switch to Qobuz -> drill into playlist
        st.set_tab("library")
        render_surface(st)
        library_hits = {h.rid for h in st.hits}
        # Dock order matches capstan-player-ui exactly: player | sound | search | library
        dock_rids = [h.rid for h in sorted((h for h in st.hits if h.rid.startswith("tab:")), key=lambda b: b.x)]
        self.assertEqual(dock_rids, ["tab:player", "tab:sound", "tab:search", "tab:library"])
        self.assertIn("pl:0", library_hits)
        self.assertIn("svc:tidal", library_hits)
        self.assertIn("svc:qobuz", library_hits)
        self.assertNotIn("svc:spotify", library_hits)
        self.assertIn("quality:hi-res", library_hits)

        st.handle_hit("svc:qobuz")
        self.assertEqual(st.service, "qobuz")
        render_surface(st)

        st.handle_hit("pl:0")
        render_surface(st)
        self.assertIn("browse:back", {h.rid for h in st.hits})
        self.assertIn("pltrack:0", {h.rid for h in st.hits})

        # 3) Search tab -> type query -> submit -> tap result -> jumps to player
        st.set_tab("search")
        render_surface(st)
        self.assertIn("search:entry", {h.rid for h in st.hits})
        for ch in "Time":
            self.assertTrue(st.handle_key(ch))
        self.assertTrue(st.handle_key("Return"))
        render_surface(st)
        self.assertIn("searchtrack:0", {h.rid for h in st.hits})

        st.handle_hit("searchtrack:0")
        self.assertEqual(st.tab, "player")

        # 4) Sound tab (grouped list-skin card with Vinyl + full DSP editor link)
        st.dsp = {
            "eq": {"enabled": True},
            "dsee": {"enabled": False},
            "phase": "a-normal",
            "vinyl": {"enabled": False},
            "normalizer": {"enabled": False},
            "replaygain": {"mode": "album"},
        }
        st.tab = "sound"
        render_surface(st)
        sound_rids = {h.rid for h in st.hits}
        self.assertTrue(
            {"dsp:eq", "dsp:dsee", "dsp:phase", "dsp:vinyl", "dsp:normalizer", "dsp:replaygain", "dsp:open:sound"}
            <= sound_rids
        )

    def test_transport_taps_dispatch_to_daemon(self):
        st, client = self._make_state()
        render_surface(st)
        st.handle_hit("playpause")
        client.send_daemon.assert_called_with({"cmd": "pause"})
        st.handle_hit("next")
        client.send_daemon.assert_called_with({"cmd": "next"})
        st.handle_hit("stop")
        client.send_daemon.assert_called_with({"cmd": "stop"})

    def test_browse_favorites_albums_queue_miniplayer_and_dsee(self):
        st, client = self._make_state()
        client.favorite_tracks.return_value = [
            {"id": "t-fav-1", "title": "Wish You Were Here", "artist": "Pink Floyd", "album": "WYWH", "duration_s": 334, "quality_tag": "HI_RES_LOSSLESS"}
        ]
        client.favorite_albums.return_value = [
            {"id": "alb-1", "title": "Animals", "artist": "Pink Floyd", "track_count": 5, "duration_s": 2500, "quality_tag": "HI_RES"}
        ]
        client.get_album_tracks.return_value = [
            {"id": "t-alb-1", "title": "Dogs", "artist": "Pink Floyd", "album": "Animals", "duration_s": 1024, "quality_tag": "HI_RES"}
        ]
        client.search_albums.return_value = list(client.favorite_albums.return_value)
        client.get_queue.return_value = {
            "ok": True,
            "service": "tidal",
            "index": 0,
            "tracks": [{"id": "55391790", "title": "Time", "artist": "Pink Floyd", "album": "DSOTM", "duration_s": 423}],
        }
        client.play_index.return_value = {"ok": True, "status": client.read_status.return_value}
        client.get_settings.return_value = {"ok": True, "settings": {"dsee": False}}
        client.set_settings.return_value = {"ok": True, "settings": {"dsee": True}}

        # Queue overlay from Player tab (includes Stop + Clear + track rows)
        render_surface(st)
        self.assertIn("queue:open", {h.rid for h in st.hits})
        st.handle_hit("queue:open")
        render_surface(st)
        q_rids = {h.rid for h in st.hits}
        self.assertTrue({"qtrack:0", "queue:clear", "stop"} <= q_rids)
        st.handle_hit("qtrack:0")
        client.play_index.assert_called_with(0)
        self.assertFalse(st.queue_open)

        # Library sub-tabs + mini-player bar visible when active
        st.set_tab("library")
        render_surface(st)
        rids = {h.rid for h in st.hits}
        self.assertTrue({"bsec:playlists", "bsec:tracks", "bsec:albums", "browse:refresh", "mini:open", "mini:playpause"} <= rids)
        st.handle_hit("bsec:tracks")
        render_surface(st)
        self.assertIn("favtrack:0", {h.rid for h in st.hits})
        st.handle_hit("bsec:albums")
        render_surface(st)
        self.assertIn("favalbum:0", {h.rid for h in st.hits})
        st.handle_hit("favalbum:0")
        render_surface(st)
        alb_rids = {h.rid for h in st.hits}
        self.assertIn("albtrack:0", alb_rids)
        self.assertIn("browse:playall", alb_rids)
        self.assertIn("browse:shuffle", alb_rids)
        # Shuffle plays album tracks cleanly
        st.handle_hit("browse:shuffle")
        self.assertEqual(st.tab, "player")
        # Return to library album page for the rest of the browse flow
        st.set_tab("library")
        st.handle_hit("bsec:albums")
        st.handle_hit("favalbum:0")
        # Tactile press wash renders cleanly without raising
        st.set_pressed("browse:playall", (290.0, 290.0, 180.0, 52.0))
        render_surface(st)
        st.clear_pressed()
        # Player page pager toggles cover <-> spectrum cleanly
        self.assertTrue(st.flip_player_page(1))
        self.assertEqual(st.player_page, "spectrum")
        self.assertTrue(st.flip_player_page(-1))
        self.assertEqual(st.player_page, "cover")

        # Search albums -> open album -> back returns to Search
        st.set_tab("search")
        st.search_query = "Animals"
        st.handle_hit("smode:albums")
        render_surface(st)
        self.assertIn("searchalbum:0", {h.rid for h in st.hits})
        self.assertIn("search:clear", {h.rid for h in st.hits})
        st.handle_hit("searchalbum:0")
        self.assertEqual(st.tab, "library")
        st.handle_hit("browse:back")
        self.assertEqual(st.tab, "search")

        # Tapping a track in Search plays ONLY that track (not whole search result list)
        st.search_mode = "tracks"
        st.search_results = [
            {"id": "10", "title": "A", "artist": "X", "album": "Z", "duration_s": 100},
            {"id": "20", "title": "B", "artist": "Y", "album": "W", "duration_s": 200},
        ]
        st.handle_hit("searchtrack:1")
        args, _kw = client.play_queue.call_args
        self.assertEqual(args[0], ["20"])
        self.assertEqual(args[1], 0)

        # Sound tab DSEE toggles capstan-stream's own setting (not local MPD DSP)
        st.set_tab("sound")
        st.handle_hit("dsp:dsee")
        client.set_settings.assert_called_with(dsee=True)
        self.assertTrue(st.stream_dsee)
        # Normalizer "gentle" label renders cleanly
        self.assertEqual(R._normalizer_label({"normalizer": {"enabled": True, "mode": "gentle"}}), "gentle")

    def test_signed_out_browse_renders_settings_onboarding_card(self):
        st, client = self._make_state()
        client.account.side_effect = lambda svc: ServiceAccount(service=svc, label=svc.upper(), known=True, logged_in=False)
        st.account = client.account("tidal")
        st.set_tab("library")
        render_surface(st)
        self.assertIn("open:settings", {h.rid for h in st.hits})

    def test_stale_async_browse_dropped_after_service_switch(self):
        st, client = self._make_state()
        pending: list = []
        st.spawn = lambda fn: pending.append(fn)
        st.idle_add = lambda fn: fn()
        client.list_playlists.side_effect = lambda svc: [{"id": f"{svc}-1", "name": f"{svc} list", "track_count": 1}]
        st.set_tab("library")  # queues tidal request
        st.handle_hit("svc:qobuz")  # queues qobuz request (bumps browse generation)
        # Run qobuz first, then stale tidal second
        pending[-1]()
        pending[0]()
        self.assertEqual(st.playlists[0]["id"], "qobuz-1")

    def test_play_track_list_clears_stale_per_track_metadata_in_optimistic_status(self):
        st, _client = self._make_state()
        pending: list = []
        st.spawn = lambda fn: pending.append(fn)
        st.status = {
            "pid": 12345,
            "services_rev": 7,
            "settings_rev": 2,
            "account_rev": 3,
            "output_mode": "auto",
            "device_held": True,
            "active": True,
            "service": "tidal",
            "service_label": "TIDAL",
            "state": "playing",
            "track_id": "old-track",
            "title": "Old Song",
            "artist": "Old Artist",
            "album": "Old Album",
            "cover_path": "/run/user/1000/capstan-stream/stream-cover.jpg",
            "codec": "FLAC",
            "quality": "HI_RES_LOSSLESS",
            "sample_rate": 192000,
            "bits": 24,
            "bit_depth": 24,
            "channels": 2,
            "quality_badge": "HR",
            "hr": True,
            "dsee_active": True,
        }
        st.service = "qobuz"
        st.play_track_list(
            [{"id": "new-1", "title": "New Song", "artist": "New Artist", "album": "New Album", "duration_s": 210}],
            0,
        )
        # Inspect optimistic status before daemon reply runs
        self.assertEqual(st.status["track_id"], "new-1")
        self.assertEqual(st.status["service"], "qobuz")
        self.assertEqual(st.status["state"], "buffering")
        self.assertIsNone(st.status["cover_path"])
        self.assertIsNone(st.status["codec"])
        self.assertIsNone(st.status["quality"])
        self.assertIsNone(st.status["sample_rate"])
        self.assertIsNone(st.status["bits"])
        self.assertIsNone(st.status["channels"])
        self.assertFalse(st.status["dsee_active"])
        self.assertNotIn("bit_depth", st.status)
        self.assertNotIn("quality_badge", st.status)
        self.assertNotIn("hr", st.status)
        # Daemon-level metadata is preserved
        self.assertEqual(st.status["pid"], 12345)
        self.assertEqual(st.status["services_rev"], 7)

    def test_note_banner_offsets_row0_and_hitboxes_in_browse_detail_and_search(self):
        st, client = self._make_state()
        client.favorite_tracks.return_value = [
            {"id": "t1", "title": "Track One", "artist": "Artist", "album": "Album", "duration_s": 200}
        ]
        client.favorite_albums.return_value = [
            {"id": "a1", "title": "Album One", "artist": "Artist", "track_count": 5}
        ]
        client.get_album_tracks.return_value = list(client.favorite_tracks.return_value)
        client.search_albums.return_value = list(client.favorite_albums.return_value)

        def row0_box(rid: str):
            for h in st.hits:
                if h.rid == rid:
                    return h
            self.fail(f"missing hitbox {rid}")

        cases = [
            ("library_playlists", lambda: (st.set_tab("library"), st.set_browse_section("playlists")), "pl:0"),
            ("library_tracks", lambda: (st.set_tab("library"), st.set_browse_section("tracks")), "favtrack:0"),
            ("library_albums", lambda: (st.set_tab("library"), st.set_browse_section("albums")), "favalbum:0"),
            ("playlist_detail", lambda: (st.set_tab("library"), st.set_browse_section("playlists"), st.open_playlist(0)), "pltrack:0"),
            ("album_detail", lambda: st.open_album(client.favorite_albums.return_value[0], origin="library"), "albtrack:0"),
            ("search_tracks", lambda: (st.set_tab("search"), setattr(st, "search_mode", "tracks"), setattr(st, "search_results", list(client.favorite_tracks.return_value))), "searchtrack:0"),
            ("search_albums", lambda: (st.set_tab("search"), setattr(st, "search_mode", "albums"), setattr(st, "search_albums", list(client.favorite_albums.return_value))), "searchalbum:0"),
        ]
        for label, setup, rid in cases:
            with self.subTest(view=label):
                setup()
                st.note = ""
                render_surface(st)
                y_no_note = row0_box(rid).y

                st.note = "status banner message"
                render_surface(st)
                box_with_note = row0_box(rid)
                self.assertGreaterEqual(
                    box_with_note.y - y_no_note,
                    40.0,
                    f"{label}: row 0 must shift below st.note banner",
                )
                # Tapping inside the note banner area must NOT hit row 0
                self.assertFalse(box_with_note.contains(R.LEFT + 20.0, y_no_note + 10.0))
                # Tapping inside row 0's shifted hitbox DOES match
                self.assertTrue(box_with_note.contains(R.LEFT + 20.0, box_with_note.y + 10.0))

    def test_queue_overlay_shows_active_queue_service_not_browsed_tab_service(self):
        from unittest.mock import patch

        st, client = self._make_state()
        client.get_queue.return_value = {
            "ok": True,
            "service": "tidal",
            "index": 0,
            "tracks": [{"id": "55391790", "service": "tidal", "title": "Time", "artist": "Pink Floyd", "album": "DSOTM", "duration_s": 423}],
        }
        # User browsed Qobuz tab while a TIDAL queue is active
        st.service = "qobuz"
        st.tab = "player"
        st.open_queue()
        self.assertEqual(R._queue_service_badge(st), "TIDAL")

        badges: list[str] = []
        orig_header = R._draw_header

        def spy_header(cr, state, title, pal, badge=""):
            badges.append(badge)
            return orig_header(cr, state, title, pal, badge=badge)

        with patch.object(R, "_draw_header", side_effect=spy_header):
            render_surface(st)
        self.assertEqual(badges, ["TIDAL"])

        # Even if get_queue omits top-level service, derive from track/status rather than st.service
        st.queue_service = ""
        self.assertEqual(R._queue_service_badge(st), "TIDAL")
        st.queue_tracks = [{"id": "1", "title": "No Svc"}]
        self.assertEqual(R._queue_service_badge(st), "TIDAL")

    def test_get_thumb_uses_bounded_pool_main_thread_surface_and_ttl_retry(self):
        import io
        import threading
        from unittest.mock import patch

        # Build a valid 4x4 PNG in memory
        png_buf = io.BytesIO()
        tmp_surf = cairo.ImageSurface(cairo.FORMAT_ARGB32, 4, 4)
        tmp_surf.write_to_png(png_buf)
        png_bytes = png_buf.getvalue()

        class _FakeResp:
            def __init__(self, data: bytes) -> None:
                self._data = data

            def read(self, _n: int = -1) -> bytes:
                return self._data

            def __enter__(self):
                return self

            def __exit__(self, *_a):
                return False

        st, _client = self._make_state()
        st.spawn = None  # allow _get_thumb to submit to its bounded ThreadPoolExecutor
        idle_callbacks: list = []
        idle_event = threading.Event()

        def capture_idle(fn):
            idle_callbacks.append(fn)
            idle_event.set()
            return 1

        st.idle_add = capture_idle
        now = [100.0]
        url = "https://cdn.example/cover-retry-test.png"
        key = f"72:{url}"

        with R._THUMB_LOCK:
            R._THUMB_CACHE.pop(key, None)
            R._THUMB_FAIL_UNTIL.pop(key, None)
            R._THUMB_INFLIGHT.discard(key)

        pool = R._get_thumb_pool()
        self.assertEqual(pool._max_workers, 4)  # noqa: SLF001

        # 1) Transient network failure: must NOT permanently cache None in _THUMB_CACHE
        fail_done = threading.Event()

        def fail_urlopen(*_a, **_kw):
            try:
                raise OSError("temporary network glitch")
            finally:
                fail_done.set()

        with patch.object(R.urllib.request, "urlopen", side_effect=fail_urlopen):
            self.assertIsNone(R._get_thumb(url, 72, st, clock=lambda: now[0]))
            self.assertTrue(fail_done.wait(timeout=3.0))
            # Wait briefly for worker finally/lock release
            for _ in range(50):
                with R._THUMB_LOCK:
                    if key not in R._THUMB_INFLIGHT:
                        break
                threading.Event().wait(0.01)

        with R._THUMB_LOCK:
            self.assertNotIn(key, R._THUMB_CACHE, "transient error must not be cached permanently in _THUMB_CACHE")
            self.assertIn(key, R._THUMB_FAIL_UNTIL)

        # Within TTL: does not re-fetch
        with patch.object(R.urllib.request, "urlopen", side_effect=AssertionError("should respect failure TTL")):
            now[0] = 105.0
            self.assertIsNone(R._get_thumb(url, 72, st, clock=lambda: now[0]))

        # 2) After TTL expires: retries on worker thread, creates Cairo surface ONLY on main thread via idle_add
        now[0] = 100.0 + R._THUMB_FAIL_TTL_S + 1.0
        surface_threads: list[threading.Thread] = []
        orig_p2s = R._pixbuf_to_surface

        def spy_p2s(pb):
            surface_threads.append(threading.current_thread())
            return orig_p2s(pb)

        with patch.object(R.urllib.request, "urlopen", return_value=_FakeResp(png_bytes)), patch.object(
            R, "_pixbuf_to_surface", side_effect=spy_p2s
        ):
            self.assertIsNone(R._get_thumb(url, 72, st, clock=lambda: now[0]))
            self.assertTrue(idle_event.wait(timeout=3.0), "worker should schedule idle_add on main thread")
            self.assertEqual(surface_threads, [], "_pixbuf_to_surface must NOT run on background worker thread")
            self.assertEqual(len(idle_callbacks), 1)
            # Execute queued idle_add callback on the main thread
            idle_callbacks[0]()
            self.assertEqual(surface_threads, [threading.main_thread()])

        # Now cached as a Cairo ImageSurface
        cached = R._get_thumb(url, 72, st, clock=lambda: now[0])
        self.assertIsInstance(cached, cairo.ImageSurface)

    def test_pango_text_measurements_are_cached_and_clearable(self):
        from unittest.mock import patch

        R.clear_text_cache()
        # Standalone bounded @lru_cache fallback path (when capstan_ui.text is absent)
        with patch.object(R, "_capstan_text", None):
            w1, h1 = R.measure_text("Kind of Blue", 24, 500)
            self.assertGreater(w1, 0.0)
            self.assertGreater(h1, 0.0)
            info1 = R._measure_text_fallback.cache_info()
            w2, h2 = R.measure_text("Kind of Blue", 24, 500)
            info2 = R._measure_text_fallback.cache_info()
            self.assertEqual((w1, h1), (w2, h2))
            self.assertEqual(info2.hits, info1.hits + 1)
            self.assertEqual(info2.maxsize, 1024)

            R.clear_text_cache()
            self.assertEqual(R._measure_text_fallback.cache_info().currsize, 0)

        # Delegation path when capstan_ui.text is importable
        fake_ct = MagicMock()
        fake_ct.text_size.return_value = (123.0, 22.0)
        with patch.object(R, "_capstan_text", fake_ct):
            self.assertEqual(R.measure_text("Miles", 20, 400), (123.0, 22.0))
            fake_ct.text_size.assert_called_once_with("Miles", 20, weight=400)

    def test_browse_cache_tab_retap_queue_edit_and_pulse(self):
        st0, client = self._make_state()
        client.get_queue.return_value = {
            "ok": True,
            "service": "tidal",
            "index": 0,
            "tracks": [
                {"id": "1", "title": "Track One", "artist": "Miles", "album": "Blue", "duration_s": 120},
                {"id": "2", "title": "Track Two", "artist": "Miles", "album": "Blue", "duration_s": 150},
            ],
        }
        client.remove_queue_index.return_value = {
            "ok": True,
            "index": 0,
            "tracks": [{"id": "2", "title": "Track Two", "artist": "Miles", "album": "Blue", "duration_s": 150}],
        }
        client.clear_queue.return_value = {"ok": True, "index": 0, "tracks": []}

        with tempfile.TemporaryDirectory() as td:
            cdir = Path(td)
            # Item 5: First session fetches playlists and writes disk snapshot.
            st1 = StreamUIState(client=client, spawn=lambda fn: fn(), cache_dir=cdir)
            st1.set_tab("library")
            self.assertTrue((cdir / "browse-tidal.json").is_file())
            self.assertGreaterEqual(len(st1.playlists), 1)

            # Second cold-open hydrates playlists IMMEDIATELY before any network call.
            _, offline = self._make_state()
            offline.list_playlists.side_effect = RuntimeError("offline")
            st2 = StreamUIState(client=offline, spawn=lambda fn: fn(), cache_dir=cdir)
            self.assertGreaterEqual(len(st2.playlists), 1)
            st2.set_tab("library")
            self.assertGreaterEqual(len(st2.playlists), 1)
            self.assertIn("cached", st2.note)

        # Item 6: Re-tapping active Library tab pops back to root and resets scroll.
        st = StreamUIState(client=client, spawn=lambda fn: fn())
        st.set_tab("library")
        st.open_playlist(0)
        st.scroll["library"] = 240.0
        st.set_tab("library")
        self.assertIsNone(st.selected_playlist)
        self.assertEqual(st.scroll["library"], 0.0)

        # Item 9: Inline queue remove (qrem:0) + clear (queue:clear).
        st.set_tab("player")
        st.open_queue()
        render_surface(st)
        hit_ids = {h.rid for h in st.hits}
        self.assertIn("queue:clear", hit_ids)
        self.assertIn("qrem:0", hit_ids)
        st.handle_hit("qrem:0")
        client.remove_queue_index.assert_called_once_with(0)
        st.handle_hit("queue:clear")
        client.clear_queue.assert_called_once()
        self.assertEqual(st.queue_tracks, [])

        # Item 11: Pulsing header dot while busy / buffering renders cleanly.
        st.busy = True
        st.pulse_phase = 2
        self.assertTrue(st.is_activity_pending())
        render_surface(st)

    def test_player_parity_collapse_gestures_seek_and_typography(self):
        from types import SimpleNamespace
        from capstan_stream_ui import app as A, theme as T

        st, client = self._make_state()
        client.seek.return_value = {"ok": True, "status": {**client.read_status.return_value, "elapsed_s": 211.5}}

        # 1) Typography & layout parity with capstan-player-ui (no collapsed 16px body, 52px dock icons, >=128px mini)
        pal = T.current_palette()
        self.assertGreaterEqual(pal.body_size, 20)
        self.assertEqual(pal.meta_size, pal.body_size)
        self.assertEqual(R.DOCK_ICON, 52.0)
        _dy, dh, _pt, _lh = R.dock_metrics(pal)
        self.assertGreaterEqual(dh, 128.0)
        _mx, _my, _mw, mh = R.mini_metrics(pal)
        self.assertGreaterEqual(mh, 128.0)

        # 2) No legacy gold W ("home") mark on any tab or queue
        for tab in ("player", "library", "search", "sound"):
            st.tab = tab
            st.queue_open = False
            render_surface(st)
            self.assertNotIn("home", {h.rid for h in st.hits}, f"unexpected legacy W hit on {tab}")

        # 3) Collapse chevron & collapse_player return to last browse tab with mini-player
        st.set_tab("search")
        st.set_tab("player")
        render_surface(st)
        st.handle_hit("player:collapse")
        self.assertEqual(st.tab, "search")
        render_surface(st)
        self.assertIn("mini:open", {h.rid for h in st.hits})

        # 4) Seek tap & live seek-bar scrubbing
        st.set_tab("player")
        render_surface(st)
        seek_box = next(h for h in st.hits if h.rid == "seek")
        st.handle_tap(seek_box.x + seek_box.w * 0.5, seek_box.y + seek_box.h * 0.5)
        client.seek.assert_called_once()
        self.assertAlmostEqual(client.seek.call_args[0][0], 211.5, places=1)

        # 5) PREVIEW quality badge renders cleanly on Player tab
        st.status = {**st.status, "quality": "FLAC · PREVIEW", "duration_s": 30.0}
        render_surface(st)

        # 6) Swipe gestures in StreamApp: Player swipe-down -> collapse to mini-player;
        #    mini-player swipe-up -> expand to Player; Player swipe-up -> open Queue.
        app = A.StreamApp.__new__(A.StreamApp)
        app.client = client
        app.st = st
        app.win = None
        app.da = None
        app._fling_id = 0
        app._pulse_id = 0
        app._pressed = False
        app._press_x = 0.0
        app._press_y = 0.0
        app._drag_last_y = 0.0
        app._drag_moved = False
        app._shade = A.ShadePullGesture(None)
        app._scroller = None
        app._home_sheet = None
        app._home_sheet_on = False
        app._home_sheet_cand = False
        app._home_sheet_front = None
        app._home_sheet_tick = 0
        app._view_sheet = None
        app._view_sheet_on = False
        app._view_sheet_kind = ""
        app._view_sheet_cand = ""
        app._view_sheet_back = None
        app._view_sheet_front = None
        app._view_sheet_tick = 0
        app._player_swipe_up_cand = False
        app._cover_swipe_cand = False
        app._tick_count = 0
        app._set_opaque = None

        st.last_browse_tab = "library"
        st.tab = "player"
        st.queue_open = False
        render_surface(st)

        # Horizontal swipe LEFT on Player cover art -> Next track; swipe RIGHT -> Prev track
        cx, cy, cw, ch = R.cover_box_rect(st)
        client.send_daemon.reset_mock()
        app._on_press_gtk3(None, SimpleNamespace(x=cx + cw * 0.7, y=cy + ch * 0.5))
        app._on_motion_gtk3(None, SimpleNamespace(x=cx + cw * 0.2, y=cy + ch * 0.5))
        app._on_release_gtk3(None, SimpleNamespace(x=cx + cw * 0.2, y=cy + ch * 0.5))
        client.send_daemon.assert_called_with({"cmd": "next"})

        app._on_press_gtk3(None, SimpleNamespace(x=cx + cw * 0.2, y=cy + ch * 0.5))
        app._on_motion_gtk3(None, SimpleNamespace(x=cx + cw * 0.7, y=cy + ch * 0.5))
        app._on_release_gtk3(None, SimpleNamespace(x=cx + cw * 0.7, y=cy + ch * 0.5))
        client.send_daemon.assert_called_with({"cmd": "prev"})

        # Swipe DOWN on Player body -> collapses to Library (with mini-player)
        app._on_press_gtk3(None, SimpleNamespace(x=360.0, y=400.0))
        app._on_motion_gtk3(None, SimpleNamespace(x=360.0, y=540.0))
        app._on_release_gtk3(None, SimpleNamespace(x=360.0, y=540.0))
        self.assertEqual(st.tab, "library")

        # Pull-down-to-refresh at top of Library triggers refresh_browse
        st.scroll["library"] = 0.0
        st.selected_playlist = None
        st.selected_album = None
        client.list_playlists.reset_mock()
        app._on_press_gtk3(None, SimpleNamespace(x=360.0, y=400.0))
        app._on_motion_gtk3(None, SimpleNamespace(x=360.0, y=540.0))
        self.assertGreaterEqual(st.pull_overscroll, R.PULL_REFRESH_PX)
        app._on_release_gtk3(None, SimpleNamespace(x=360.0, y=540.0))
        self.assertEqual(st.pull_overscroll, 0.0)
        client.list_playlists.assert_called()

        # Idle Player (not active) keeps the bottom dock visible so Library/Search stay reachable
        st.status = {**st.status, "active": False, "state": "stopped"}
        st.tab = "player"
        st.queue_open = False
        self.assertTrue(R.dock_visible(st))
        render_surface(st)
        self.assertIn("tab:library", {h.rid for h in st.hits})
        st.status = {**st.status, "active": True, "state": "playing"}
        st.tab = "library"

        # Swipe UP on mini-player -> expands back to Player
        render_surface(st)
        mx, my, mw, mh = R.mini_metrics()
        app._on_press_gtk3(None, SimpleNamespace(x=mx + mw * 0.5, y=my + mh * 0.5))
        app._on_motion_gtk3(None, SimpleNamespace(x=mx + mw * 0.5, y=my - 120.0))
        app._on_release_gtk3(None, SimpleNamespace(x=mx + mw * 0.5, y=my - 120.0))
        self.assertEqual(st.tab, "player")

        # Swipe UP on Player body -> opens Queue
        render_surface(st)
        app._on_press_gtk3(None, SimpleNamespace(x=360.0, y=600.0))
        app._on_motion_gtk3(None, SimpleNamespace(x=360.0, y=460.0))
        app._on_release_gtk3(None, SimpleNamespace(x=360.0, y=460.0))
        self.assertTrue(st.queue_open)

        # Swipe DOWN at top of Queue -> closes Queue back to Player
        st.scroll["queue"] = 0.0
        app._on_press_gtk3(None, SimpleNamespace(x=360.0, y=300.0))
        app._on_motion_gtk3(None, SimpleNamespace(x=360.0, y=440.0))
        app._on_release_gtk3(None, SimpleNamespace(x=360.0, y=440.0))
        self.assertFalse(st.queue_open)


if __name__ == "__main__":
    unittest.main()
