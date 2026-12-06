# SPDX-License-Identifier: MIT
"""Headless 4-tab UI state & hit-action controller for capstan-stream-ui."""
from __future__ import annotations

import json
import os
import random
import threading
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from .client import ServiceAccount, StreamClient
from .theme import open_player_view, open_streaming_settings, osk_show, request_go_home

TABS = ("player", "sound", "search", "library")
PLAYER_PAGES = ("cover", "spectrum")
SERVICES = ("tidal", "qobuz")
BROWSE_SECTIONS = ("playlists", "tracks", "albums")
SEARCH_MODES = ("tracks", "albums")
QUALITIES = ("hi-res", "lossless", "high")
PHASE_CYCLE = ("off", "a-low", "a-normal", "a-high", "b-low", "b-normal", "b-high", "c-low", "c-normal", "c-high")
NORM_CYCLE = ("off", "on", "gentle")
RG_CYCLE = ("off", "track", "album", "auto")
VINYL_CYCLE = ("off", "standard", "arm", "turntable", "surface")


@dataclass
class HitBox:
    rid: str
    x: float
    y: float
    w: float
    h: float

    def contains(self, px: float, py: float) -> bool:
        return self.x <= px <= self.x + self.w and self.y <= py <= self.y + self.h


def _load_dsp_module() -> Any:
    try:
        from capstan_widgets import dsp as _dsp  # type: ignore[import-not-found]

        return _dsp
    except Exception:  # noqa: BLE001
        return None


@dataclass
class StreamUIState:
    client: StreamClient = field(default_factory=StreamClient)
    tab: str = "player"
    service: str = "tidal"
    quality: str | None = None   # None: the saved per-service Quality setting decides
    status: dict[str, Any] = field(default_factory=dict)
    account: ServiceAccount | None = None
    # Browse / Library state
    browse_section: str = "playlists"
    playlists: list[dict[str, Any]] = field(default_factory=list)
    favorite_tracks: list[dict[str, Any]] = field(default_factory=list)
    favorite_albums: list[dict[str, Any]] = field(default_factory=list)
    selected_playlist: dict[str, Any] | None = None
    playlist_tracks: list[dict[str, Any]] = field(default_factory=list)
    selected_album: dict[str, Any] | None = None
    album_tracks: list[dict[str, Any]] = field(default_factory=list)
    # Return target when leaving Album Detail ("library" or "search")
    album_origin_tab: str = "library"
    # Search state
    search_mode: str = "tracks"
    search_query: str = ""
    search_focused: bool = False
    search_results: list[dict[str, Any]] = field(default_factory=list)
    search_albums: list[dict[str, Any]] = field(default_factory=list)
    # Queue overlay state (from Player tab)
    queue_open: bool = False
    queue_service: str = ""
    queue_tracks: list[dict[str, Any]] = field(default_factory=list)
    queue_index: int = 0
    # Player sub-page ("cover" | "spectrum") matching capstan-player-ui pager
    player_page: str = "cover"
    # Tactile press wash state (set on touch down, cleared on drag/release)
    pressed_hit: str = ""
    pressed_rect: tuple[float, float, float, float] | None = None
    # Last non-player tab to return to when collapsing the full-screen player
    last_browse_tab: str = "library"
    # Live seek-bar scrubbing state (matches capstan-player-ui)
    seek_dragging: bool = False
    seek_frac: float | None = None
    # Pull-to-refresh overscroll in design px (Library / Detail)
    pull_overscroll: float = 0.0
    # Sound / DSP state (DSEE comes from capstan-stream's own settings!)
    dsp: dict[str, Any] = field(default_factory=dict)
    stream_dsee: bool = False
    stream_dsee_known: bool = False
    # Scroll positions and per-tab max_scroll (populated by render.py)
    scroll: dict[str, float] = field(default_factory=lambda: {"library": 0.0, "search": 0.0, "sound": 0.0, "queue": 0.0})
    max_scroll: dict[str, float] = field(default_factory=lambda: {"library": 0.0, "search": 0.0, "sound": 0.0, "queue": 0.0})
    note: str = ""
    busy: bool = False
    pulse_phase: int = 0
    hits: list[HitBox] = field(default_factory=list)
    dsp_runner: Any = None
    spawn: Callable[[Callable[[], None]], None] | None = None
    idle_add: Callable[[Callable[[], bool]], Any] | None = None
    on_change: Callable[[], None] | None = None
    cache_dir: Path | None = None
    _gen: dict[str, int] = field(default_factory=dict, repr=False)
    _fresh_sections: set[tuple[str, str]] = field(default_factory=set, repr=False)

    def __post_init__(self) -> None:
        self.status = self.client.read_status()
        acc = self.client.account(self.service)
        # Smart initial service selection: if default TIDAL is not signed in, pick Qobuz if signed in.
        if self.service == "tidal" and acc is not None and acc.known and not acc.logged_in:
            qacc = self.client.account("qobuz")
            if qacc is not None and qacc.known and qacc.logged_in:
                self.service = "qobuz"
                acc = qacc
        self.account = acc
        self._load_browse_cache()

    def _browse_cache_path(self, svc: str | None = None) -> Path | None:
        if os.environ.get("CAPSTAN_STREAM_BROWSE_CACHE", "1").strip().lower() in ("0", "off", "false", "no"):
            return None
        if self.cache_dir is not None:
            base = Path(self.cache_dir)
        elif type(self.client) is StreamClient:
            xdg = os.environ.get("XDG_CACHE_HOME", "").strip()
            base = (Path(xdg) if xdg else Path.home() / ".cache") / "capstan-stream"
        else:
            return None
        key = (svc or self.service or "tidal").strip().lower()
        if key not in SERVICES:
            return None
        return base / f"browse-{key}.json"

    def _load_browse_cache(self, svc: str | None = None) -> bool:
        """Hydrate playlists/favorites immediately from disk snapshot for zero-flash cold open."""
        path = self._browse_cache_path(svc)
        if path is None or not path.is_file():
            return False
        try:
            raw = json.loads(path.read_text(encoding="utf-8"))
        except Exception:
            return False
        if not isinstance(raw, dict):
            return False
        loaded = False
        for key in ("playlists", "favorite_tracks", "favorite_albums"):
            items = raw.get(key)
            if isinstance(items, list) and items and not getattr(self, key):
                setattr(self, key, [dict(x) for x in items[:200] if isinstance(x, dict)])
                loaded = True
        return loaded

    def _save_browse_cache(self, svc: str | None = None) -> None:
        """Persist current service's browse snapshot atomically (public metadata only, never tokens)."""
        path = self._browse_cache_path(svc)
        if path is None:
            return
        payload = {
            "v": 1,
            "service": svc or self.service,
            "playlists": list(self.playlists[:200]),
            "favorite_tracks": list(self.favorite_tracks[:200]),
            "favorite_albums": list(self.favorite_albums[:200]),
        }
        try:
            path.parent.mkdir(parents=True, exist_ok=True)
            tmp = path.with_suffix(f".tmp.{os.getpid()}")
            tmp.write_text(json.dumps(payload, separators=(",", ":")), encoding="utf-8")
            try:
                os.chmod(tmp, 0o600)
            except OSError:
                pass
            os.replace(tmp, path)
        except Exception:
            pass

    def _notify(self) -> None:
        if self.on_change is not None:
            self.on_change()

    def is_activity_pending(self) -> bool:
        """True while a network browse/RPC or track buffering is in flight."""
        return bool(self.busy or (self.status or {}).get("state") == "buffering")

    def _next_gen(self, lane: str) -> int:
        g = self._gen.get(lane, 0) + 1
        self._gen[lane] = g
        return g

    def _bg(
        self,
        work_fn: Callable[[], Any],
        on_ok: Callable[[Any], None],
        on_err: Callable[[str], None] | None = None,
        *,
        lane: str | None = None,
    ) -> None:
        gen = self._next_gen(lane) if lane is not None else 0

        def runner() -> None:
            try:
                res = work_fn()

                def deliver_ok(r: Any = res) -> bool:
                    if lane is not None and self._gen.get(lane, 0) != gen:
                        return False
                    on_ok(r)
                    self._notify()
                    return False

                if self.idle_add is not None:
                    self.idle_add(deliver_ok)
                else:
                    deliver_ok()
            except Exception as exc:  # noqa: BLE001
                msg = str(exc)

                def deliver_err(m: str = msg) -> bool:
                    if lane is not None and self._gen.get(lane, 0) != gen:
                        return False
                    if on_err is not None:
                        on_err(m)
                    else:
                        self.note = m
                    self._notify()
                    return False

                if self.idle_add is not None:
                    self.idle_add(deliver_err)
                else:
                    deliver_err()

        if self.spawn is not None:
            self.spawn(runner)
        else:
            threading.Thread(target=runner, daemon=True, name="capstan-stream-ui-bg").start()

    def _dismiss_osk(self) -> None:
        if self.search_focused:
            self.search_focused = False
            osk_show(False)

    def set_tab(self, tab: str) -> None:
        if tab == "browse":
            tab = "library"
        if tab not in TABS:
            return
        if tab == self.tab:
            # Re-tapping the active dock tab pops back to root and scrolls to top.
            if tab == "library":
                if self.selected_playlist is not None or self.selected_album is not None:
                    self.selected_playlist = None
                    self.selected_album = None
                    self.playlist_tracks = []
                    self.album_tracks = []
                    self._ensure_browse_loaded()
                self.scroll["library"] = 0.0
            elif tab == "search":
                self.scroll["search"] = 0.0
            elif tab == "sound":
                self.scroll["sound"] = 0.0
            elif tab == "player":
                self.queue_open = False
            self.note = ""
            self._notify()
            return
        if self.tab == "search" and tab != "search":
            self._dismiss_osk()
        if tab != "player":
            self.queue_open = False
            self.last_browse_tab = tab
        self.tab = tab
        self.note = ""
        if tab == "library":
            if self.selected_playlist is None and self.selected_album is None:
                self._ensure_browse_loaded()
        elif tab == "sound":
            self.refresh_dsp()
        elif tab == "player":
            self.refresh_status()
        self._notify()

    def collapse_player(self) -> None:
        """Collapse the full-screen Player back to the last browse tab (showing the mini-player)."""
        self.queue_open = False
        self.seek_dragging = False
        self.seek_frac = None
        target = self.last_browse_tab if self.last_browse_tab in ("library", "search", "sound") else "library"
        self.set_tab(target)

    def seek_to(self, frac: float) -> None:
        """Seek the active stream to fraction `0..1` of its duration."""
        s = self.status or {}
        dur = float(s.get("duration_s") or 0.0)
        if not s.get("active") or dur <= 0.0:
            self.seek_dragging = False
            self.seek_frac = None
            self._notify()
            return
        clamped = max(0.0, min(1.0, float(frac)))
        target_s = clamped * dur
        self.seek_dragging = False
        self.seek_frac = None
        self.status = {**s, "elapsed_s": target_s}
        self._notify()

        def ok(rep: dict[str, Any]) -> None:
            if isinstance(rep.get("status"), dict):
                self.status = rep["status"]
            if not rep.get("ok"):
                self.note = str(rep.get("error") or "")

        self._bg(lambda: self.client.seek(target_s), ok, lambda m: setattr(self, "note", m), lane="seek")

    def refresh_status(self) -> None:
        self.account = self.client.account(self.service)
        self.status = self.client.read_status()

    def refresh_status_async(self) -> None:
        """Read status + services report off the GTK main thread (used by FileMonitor)."""
        svc = self.service

        def work() -> tuple[dict[str, Any], ServiceAccount]:
            st = self.client.read_status()
            acc = self.client.account(svc)
            return st, acc

        def ok(res: tuple[dict[str, Any], ServiceAccount]) -> None:
            st, acc = res
            self.status = st
            if self.service == svc:
                self.account = acc

        self._bg(work, ok, lambda _m: None, lane="status")

    # ── Browse / Library ──────────────────────────────────────────────────

    def _ensure_browse_loaded(self) -> None:
        key = (self.service, self.browse_section)
        if self.browse_section == "playlists" and (not self.playlists or key not in self._fresh_sections):
            self.refresh_playlists(silent=bool(self.playlists))
        elif self.browse_section == "tracks" and (not self.favorite_tracks or key not in self._fresh_sections):
            self.refresh_favorite_tracks(silent=bool(self.favorite_tracks))
        elif self.browse_section == "albums" and (not self.favorite_albums or key not in self._fresh_sections):
            self.refresh_favorite_albums(silent=bool(self.favorite_albums))

    def set_browse_section(self, section: str) -> None:
        if section not in BROWSE_SECTIONS:
            return
        self.browse_section = section
        self.selected_playlist = None
        self.selected_album = None
        self.scroll["library"] = 0.0
        self.note = ""
        self._ensure_browse_loaded()
        self._notify()

    def refresh_browse(self) -> None:
        self.scroll["library"] = 0.0
        if self.selected_playlist is not None:
            self._load_playlist_tracks(self.selected_playlist)
        elif self.selected_album is not None:
            self._load_album_tracks(self.selected_album)
        elif self.browse_section == "tracks":
            self.refresh_favorite_tracks()
        elif self.browse_section == "albums":
            self.refresh_favorite_albums()
        else:
            self.refresh_playlists()

    def refresh_playlists(self, *, silent: bool = False) -> None:
        svc = self.service
        self.account = self.client.account(svc)
        if not silent:
            self.busy = True
            self.note = "loading playlists"

        def ok(items: list[dict[str, Any]]) -> None:
            self.busy = False
            self.playlists = items
            self._fresh_sections.add((svc, "playlists"))
            self._save_browse_cache(svc)
            self.note = "" if items else "no playlists"

        def err(msg: str) -> None:
            self.busy = False
            self.note = "offline · cached" if (silent and self.playlists) else msg

        self._bg(lambda: self.client.list_playlists(svc), ok, err, lane="browse")

    def refresh_favorite_tracks(self, *, silent: bool = False) -> None:
        svc = self.service
        self.account = self.client.account(svc)
        if not silent:
            self.busy = True
            self.note = "loading favorites"

        def ok(items: list[dict[str, Any]]) -> None:
            self.busy = False
            self.favorite_tracks = items
            self._fresh_sections.add((svc, "tracks"))
            self._save_browse_cache(svc)
            self.note = "" if items else "no favorite tracks"

        def err(msg: str) -> None:
            self.busy = False
            self.note = "offline · cached" if (silent and self.favorite_tracks) else msg

        self._bg(lambda: self.client.favorite_tracks(svc, limit=50), ok, err, lane="browse")

    def refresh_favorite_albums(self, *, silent: bool = False) -> None:
        svc = self.service
        self.account = self.client.account(svc)
        if not silent:
            self.busy = True
            self.note = "loading albums"

        def ok(items: list[dict[str, Any]]) -> None:
            self.busy = False
            self.favorite_albums = items
            self._fresh_sections.add((svc, "albums"))
            self._save_browse_cache(svc)
            self.note = "" if items else "no favorite albums"

        def err(msg: str) -> None:
            self.busy = False
            self.note = "offline · cached" if (silent and self.favorite_albums) else msg

        self._bg(lambda: self.client.favorite_albums(svc, limit=50), ok, err, lane="browse")

    def open_playlist(self, index: int) -> None:
        if not (0 <= index < len(self.playlists)):
            return
        pl = self.playlists[index]
        self.selected_playlist = pl
        self.selected_album = None
        self.playlist_tracks = []
        self.scroll["library"] = 0.0
        self._load_playlist_tracks(pl)

    def _load_playlist_tracks(self, pl: dict[str, Any]) -> None:
        svc = self.service
        self.busy = True
        self.note = "loading tracks"

        def ok(tracks: list[dict[str, Any]]) -> None:
            self.busy = False
            self.playlist_tracks = tracks
            self.note = "" if tracks else "playlist is empty"

        def err(msg: str) -> None:
            self.busy = False
            self.note = msg

        self._bg(lambda: self.client.get_playlist_tracks(svc, str(pl["id"])), ok, err, lane="browse")

    def open_album(self, album: dict[str, Any], *, origin: str = "library") -> None:
        self._dismiss_osk()
        self.album_origin_tab = "library" if origin == "browse" else origin
        self.selected_album = album
        self.selected_playlist = None
        self.album_tracks = []
        self.tab = "library"
        self.scroll["library"] = 0.0
        self._load_album_tracks(album)
        self._notify()

    def _load_album_tracks(self, album: dict[str, Any]) -> None:
        svc = self.service
        self.busy = True
        self.note = "loading album"

        def ok(tracks: list[dict[str, Any]]) -> None:
            self.busy = False
            self.album_tracks = tracks
            self.note = "" if tracks else "no tracks in album"

        def err(msg: str) -> None:
            self.busy = False
            self.note = msg

        self._bg(lambda: self.client.get_album_tracks(svc, str(album["id"])), ok, err, lane="browse")

    # ── Search ────────────────────────────────────────────────────────────

    def submit_search(self) -> None:
        q = self.search_query.strip()
        if not q:
            return
        svc = self.service
        mode = self.search_mode
        self._dismiss_osk()
        self.busy = True
        self.note = "searching"
        self.scroll["search"] = 0.0

        if mode == "albums":
            def ok_alb(items: list[dict[str, Any]]) -> None:
                self.busy = False
                self.search_albums = items
                self.note = "" if items else "no albums found"

            def err_alb(msg: str) -> None:
                self.busy = False
                self.note = msg

            self._bg(lambda: self.client.search_albums(svc, q, limit=20), ok_alb, err_alb, lane="search")
        else:
            def ok_trk(items: list[dict[str, Any]]) -> None:
                self.busy = False
                self.search_results = items
                self.note = "" if items else "no results"

            def err_trk(msg: str) -> None:
                self.busy = False
                self.note = msg

            self._bg(lambda: self.client.search(svc, q, limit=25), ok_trk, err_trk, lane="search")

    # ── Queue & Playback ──────────────────────────────────────────────────

    def open_queue(self) -> None:
        self.queue_open = True
        self.scroll["queue"] = 0.0
        self.busy = True

        def ok(rep: dict[str, Any]) -> None:
            self.busy = False
            if rep.get("ok"):
                self.queue_tracks = list(rep.get("tracks") or [])
                self.queue_index = int(rep.get("index") or 0)
                svc = str(rep.get("service") or "").strip()
                if not svc and self.queue_tracks:
                    svc = str(self.queue_tracks[0].get("service") or "").strip()
                self.queue_service = svc
            else:
                self.queue_tracks = []
                self.queue_service = ""
                self.note = str(rep.get("error") or "")

        def err(msg: str) -> None:
            self.busy = False
            self.note = msg

        self._bg(lambda: self.client.get_queue(), ok, err, lane="queue")
        self._notify()

    def remove_queue_index(self, index: int) -> None:
        if not (0 <= index < len(self.queue_tracks)):
            return
        # Optimistic UI removal so the row disappears at once.
        self.queue_tracks = [t for i, t in enumerate(self.queue_tracks) if i != index]
        if index < self.queue_index:
            self.queue_index = max(0, self.queue_index - 1)
        elif self.queue_tracks:
            self.queue_index = min(self.queue_index, len(self.queue_tracks) - 1)
        else:
            self.queue_index = 0
            self.queue_service = ""
        self._notify()

        def ok(rep: dict[str, Any]) -> None:
            if rep.get("ok"):
                self.queue_tracks = list(rep.get("tracks") or [])
                self.queue_index = int(rep.get("index") or 0)
                if not self.queue_tracks:
                    self.queue_service = ""
            self.status = self.client.read_status()

        self._bg(lambda: self.client.remove_queue_index(index), ok, lambda m: setattr(self, "note", m), lane="queue")

    def clear_queue(self) -> None:
        self.queue_tracks = []
        self.queue_index = 0
        self.queue_service = ""
        self.note = ""
        self._notify()

        def ok(_rep: dict[str, Any]) -> None:
            self.status = self.client.read_status()

        self._bg(lambda: self.client.clear_queue(), ok, lambda m: setattr(self, "note", m), lane="queue")

    def play_track_list(self, tracks: list[dict[str, Any]], index: int) -> None:
        if not (0 <= index < len(tracks)):
            return
        self._dismiss_osk()
        ids = [str(t["id"]) for t in tracks]
        t = tracks[index]
        svc = self.service
        prev = self.status or {}
        # Optimistic immediate Player tab view so tap feels instant; clear all per-track
        # format/cover/quality fields instead of spreading stale metadata from the previous track.
        self.status = {
            **{
                k: prev[k]
                for k in ("pid", "services_rev", "settings_rev", "account_rev", "output_mode", "device_held")
                if k in prev
            },
            "active": True,
            "service": svc,
            "service_label": svc.upper(),
            "state": "buffering",
            "track_id": str(t["id"]),
            "title": str(t.get("title") or ""),
            "artist": str(t.get("artist") or ""),
            "album": str(t.get("album") or ""),
            "cover_url": t.get("cover_url"),
            "cover_path": None,
            "codec": None,
            "quality": None,
            "sample_rate": None,
            "bits": None,
            "channels": None,
            "dsee_active": False,
            "duration_s": float(t.get("duration_s") or 0),
            "elapsed_s": 0.0,
            "queue_index": index,
            "queue_len": len(ids),
            "error": None,
        }
        self.queue_service = svc
        self.queue_open = False
        self.tab = "player"
        self.note = ""
        self._notify()

        def ok(rep: dict[str, Any]) -> None:
            if isinstance(rep.get("status"), dict):
                self.status = rep["status"]
            if not rep.get("ok"):
                self.note = str(rep.get("error") or "playback failed")

        # Pass normalized TrackMeta list when client supports it (graceful fallback for FakeClient subclasses).
        meta_payload = [
            {
                "service": str(tr.get("service") or svc),
                "id": str(tr["id"]),
                "title": str(tr.get("title") or ""),
                "artist": str(tr.get("artist") or ""),
                "album": str(tr.get("album") or ""),
                "duration_s": int(tr.get("duration_s") or 0),
                "cover_url": tr.get("cover_url"),
                "quality_tag": tr.get("quality_tag"),
                "track_number": tr.get("track_number"),
            }
            for tr in tracks
        ]

        def work() -> dict[str, Any]:
            try:
                return self.client.play_queue(ids, index, service=svc, quality=self.quality, tracks=meta_payload)
            except TypeError:
                return self.client.play_queue(ids, index, service=svc, quality=self.quality)

        self._bg(work, ok, lane="play")

    def send_transport(self, cmd: str) -> None:
        def ok(rep: dict[str, Any]) -> None:
            if isinstance(rep.get("status"), dict):
                self.status = rep["status"]
            if not rep.get("ok"):
                self.note = str(rep.get("error") or "")

        self._bg(lambda: self.client.send_daemon({"cmd": cmd}), ok)

    # ── Sound / DSP ───────────────────────────────────────────────────────

    def refresh_dsp(self) -> None:
        dsp = _load_dsp_module()

        def work() -> tuple[dict[str, Any], dict[str, Any]]:
            d = dict(dsp.dsp_status(runner=self.dsp_runner) or {}) if dsp is not None else {"unavailable": True}
            try:
                srep = self.client.get_settings()
            except Exception:  # noqa: BLE001
                srep = {}
            return d, srep

        def ok(res: tuple[dict[str, Any], dict[str, Any]]) -> None:
            d, srep = res
            self.dsp = d
            if isinstance(srep, dict) and srep.get("ok") and isinstance(srep.get("settings"), dict):
                self.stream_dsee = bool(srep["settings"].get("dsee", False))
                self.stream_dsee_known = True

        self._bg(work, ok, lane="sound")

    def toggle_dsp_item(self, key: str) -> None:
        if key == "dsee":
            # Stream DSEE lives in capstan-stream's own settings (never local MPD's DSEE switch).
            want = not self.stream_dsee
            self.stream_dsee = want
            self._notify()

            def work_dsee() -> dict[str, Any]:
                rep = self.client.set_settings(dsee=want)
                if not rep.get("ok"):
                    raise RuntimeError(str(rep.get("error") or "DSEE change refused"))
                return rep

            def ok_dsee(rep: dict[str, Any]) -> None:
                if isinstance(rep.get("settings"), dict):
                    self.stream_dsee = bool(rep["settings"].get("dsee", want))
                    self.stream_dsee_known = True
                self.note = ""

            def err_dsee(msg: str) -> None:
                self.stream_dsee = not want
                self.note = msg

            self._bg(work_dsee, ok_dsee, err_dsee, lane="sound")
            return

        dsp = _load_dsp_module()
        if dsp is None:
            self.note = "capstan-sys DSP unavailable on this host"
            self._notify()
            return

        cur = self.dsp or {}

        def work() -> dict[str, Any]:
            if key == "eq":
                on = not bool((cur.get("eq") or {}).get("enabled"))
                res = dsp.dsp_eq(on, runner=self.dsp_runner)
            elif key == "phase":
                now = str(cur.get("phase") or "off")
                nxt = PHASE_CYCLE[(PHASE_CYCLE.index(now) + 1) % len(PHASE_CYCLE)] if now in PHASE_CYCLE else "a-normal"
                res = dsp.dsp_phase(nxt, runner=self.dsp_runner)
            elif key == "normalizer":
                now = dsp.normalizer_mode(cur)
                nxt = NORM_CYCLE[(NORM_CYCLE.index(now) + 1) % len(NORM_CYCLE)] if now in NORM_CYCLE else "on"
                res = dsp.dsp_normalizer(nxt, runner=self.dsp_runner)
            elif key == "replaygain":
                now = str((cur.get("replaygain") or {}).get("mode") or "off")
                nxt = RG_CYCLE[(RG_CYCLE.index(now) + 1) % len(RG_CYCLE)] if now in RG_CYCLE else "track"
                res = dsp.dsp_replaygain(nxt, runner=self.dsp_runner)
            elif key == "vinyl":
                v = cur.get("vinyl")
                now = str(v.get("mode") if isinstance(v, dict) else (v or "off")).lower()
                if isinstance(v, dict) and not v.get("enabled"):
                    now = "off"
                nxt = VINYL_CYCLE[(VINYL_CYCLE.index(now) + 1) % len(VINYL_CYCLE)] if now in VINYL_CYCLE else "standard"
                fn = getattr(dsp, "dsp_vinyl", None)
                if fn is None:
                    return cur
                res = fn(nxt, runner=self.dsp_runner)
            else:
                return cur
            if res.ok and isinstance(res.status, dict) and res.status:
                return res.status
            if not res.ok:
                raise RuntimeError(res.error or "DSP change refused")
            return dict(dsp.dsp_status(runner=self.dsp_runner) or {})

        self._bg(work, lambda d: (setattr(self, "dsp", d), setattr(self, "note", "")), lane="sound")

    # ── Input handling ────────────────────────────────────────────────────

    def handle_key(self, keyval_name: str) -> bool:
        if self.tab != "search":
            return False
        if keyval_name in ("Return", "KP_Enter"):
            self.submit_search()
            return True
        if keyval_name == "BackSpace":
            if self.search_query:
                self.search_query = self.search_query[:-1]
                self._notify()
            return True
        if keyval_name == "Escape":
            if self.search_focused:
                self._dismiss_osk()
                self._notify()
                return True
            if self.search_query:
                self.search_query = ""
                self._notify()
                return True
            return False
        if keyval_name in ("space", " "):
            self.search_query += " "
            self._notify()
            return True
        if len(keyval_name) == 1 and keyval_name.isprintable():
            self.search_query += keyval_name
            self._notify()
            return True
        return False

    def set_pressed(self, rid: str, rect: tuple[float, float, float, float] | None) -> None:
        if rid == self.pressed_hit and rect == self.pressed_rect:
            return
        self.pressed_hit = rid
        self.pressed_rect = rect
        self._notify()

    def clear_pressed(self) -> None:
        if not self.pressed_hit and self.pressed_rect is None:
            return
        self.pressed_hit = ""
        self.pressed_rect = None
        self._notify()

    def set_player_page(self, page: str) -> bool:
        if page not in PLAYER_PAGES or page == self.player_page:
            return False
        self.player_page = page
        self._notify()
        return True

    def flip_player_page(self, delta: int) -> bool:
        idx = PLAYER_PAGES.index(self.player_page) if self.player_page in PLAYER_PAGES else 0
        nxt = idx + (1 if delta > 0 else -1)
        if not (0 <= nxt < len(PLAYER_PAGES)):
            return False
        self.player_page = PLAYER_PAGES[nxt]
        self._notify()
        return True

    def hit_at(self, x: float, y: float) -> HitBox | None:
        for box in reversed(self.hits):
            if box.contains(x, y):
                return box
        return None

    def handle_tap(self, x: float, y: float) -> str:
        for box in reversed(self.hits):
            if box.contains(x, y):
                if box.rid == "seek" and box.w > 0.0:
                    frac = max(0.0, min(1.0, (x - box.x) / box.w))
                    self.seek_to(frac)
                    return "seek"
                return self.handle_hit(box.rid)
        if self.tab == "search" and self.search_focused:
            self._dismiss_osk()
            self._notify()
        return ""

    def handle_hit(self, rid: str) -> str:
        if rid == "home":
            self._dismiss_osk()
            request_go_home()
            return rid
        if rid == "player:collapse":
            self.collapse_player()
            return rid
        if rid.startswith("player:page:"):
            self.set_player_page(rid.split(":", 2)[2])
            return rid
        if rid == "open:settings":
            self._dismiss_osk()
            open_streaming_settings()
            return rid
        if rid == "mini:open":
            self.set_tab("player")
            return rid
        if rid == "mini:playpause":
            is_playing = self.status.get("state") in ("playing", "buffering")
            self.send_transport("pause" if is_playing else "resume")
            return rid
        if rid.startswith("tab:"):
            self.set_tab(rid.split(":", 1)[1])
            return rid
        if rid.startswith("svc:"):
            svc = rid.split(":", 1)[1]
            if svc in SERVICES and svc != self.service:
                self.service = svc
                self.selected_playlist = None
                self.selected_album = None
                self.playlists = []
                self.favorite_tracks = []
                self.favorite_albums = []
                self._load_browse_cache(svc)
                self.search_results = []
                self.search_albums = []
                self.scroll["library"] = 0.0
                self.scroll["search"] = 0.0
                self.note = ""
                self.account = self.client.account(svc)
                if self.tab == "library":
                    self.refresh_browse()
                elif self.tab == "search" and self.search_query.strip():
                    self.submit_search()
                self._notify()
            elif svc in SERVICES:
                self.account = self.client.account(svc)
                if self.tab == "library":
                    self.refresh_browse()
            return rid
        if rid.startswith("bsec:"):
            self.set_browse_section(rid.split(":", 1)[1])
            return rid
        if rid == "browse:refresh":
            self.refresh_browse()
            return rid
        if rid.startswith("quality:"):
            q = rid.split(":", 1)[1]
            if q in QUALITIES:
                # A pill overrides the setting for this session; tapping the active one goes back to it.
                self.quality = None if self.quality == q else q
                self._notify()
            return rid
        if rid == "playpause":
            is_playing = self.status.get("state") in ("playing", "buffering")
            self.send_transport("pause" if is_playing else "resume")
            return rid
        if rid in ("prev", "next", "stop"):
            self.send_transport(rid)
            return rid
        if rid == "queue:open":
            self.open_queue()
            return rid
        if rid == "queue:close":
            self.queue_open = False
            self._notify()
            return rid
        if rid == "queue:clear":
            self.clear_queue()
            return rid
        if rid.startswith("qrem:"):
            idx = int(rid.split(":", 1)[1])
            self.remove_queue_index(idx)
            return rid
        if rid.startswith("qtrack:"):
            idx = int(rid.split(":", 1)[1])
            self.queue_open = False
            self._bg(
                lambda: self.client.play_index(idx),
                lambda rep: (
                    setattr(self, "status", rep["status"]) if isinstance(rep.get("status"), dict) else None,
                    setattr(self, "note", "" if rep.get("ok") else str(rep.get("error") or "")),
                ),
                lane="play",
            )
            self._notify()
            return rid
        if rid == "browse:back":
            self._next_gen("browse")
            self.busy = False
            self.note = ""
            was_album_from_search = self.selected_album is not None and self.album_origin_tab == "search"
            self.selected_playlist = None
            self.selected_album = None
            self.playlist_tracks = []
            self.album_tracks = []
            self.scroll["library"] = 0.0
            if was_album_from_search:
                self.tab = "search"
            self._notify()
            return rid
        if rid == "browse:playall":
            tracks = self.playlist_tracks if self.selected_playlist is not None else self.album_tracks
            if tracks:
                self.play_track_list(tracks, 0)
            return rid
        if rid == "browse:shuffle":
            tracks = list(self.playlist_tracks if self.selected_playlist is not None else self.album_tracks)
            if tracks:
                random.shuffle(tracks)
                self.play_track_list(tracks, 0)
            return rid
        if rid.startswith("pl:"):
            self.open_playlist(int(rid.split(":", 1)[1]))
            return rid
        if rid.startswith("pltrack:"):
            self.play_track_list(self.playlist_tracks, int(rid.split(":", 1)[1]))
            return rid
        if rid.startswith("favtrack:"):
            self.play_track_list(self.favorite_tracks, int(rid.split(":", 1)[1]))
            return rid
        if rid.startswith("favalbum:"):
            idx = int(rid.split(":", 1)[1])
            if 0 <= idx < len(self.favorite_albums):
                self.open_album(self.favorite_albums[idx], origin="library")
            return rid
        if rid.startswith("albtrack:"):
            self.play_track_list(self.album_tracks, int(rid.split(":", 1)[1]))
            return rid
        if rid == "search:entry":
            self.search_focused = True
            osk_show(True)
            self._notify()
            return rid
        if rid == "search:clear":
            self.search_query = ""
            self.search_results = []
            self.search_albums = []
            self.note = ""
            self.scroll["search"] = 0.0
            self._notify()
            return rid
        if rid == "search:go":
            self.submit_search()
            return rid
        if rid.startswith("smode:"):
            mode = rid.split(":", 1)[1]
            if mode in SEARCH_MODES and mode != self.search_mode:
                self.search_mode = mode
                self.scroll["search"] = 0.0
                self.note = ""
                if self.search_query.strip():
                    self.submit_search()
                self._notify()
            return rid
        if rid.startswith("searchtrack:"):
            idx = int(rid.split(":", 1)[1])
            if 0 <= idx < len(self.search_results):
                # Play the tapped search result cleanly without queuing unrelated search hits.
                self.play_track_list([self.search_results[idx]], 0)
            return rid
        if rid.startswith("searchalbum:"):
            idx = int(rid.split(":", 1)[1])
            if 0 <= idx < len(self.search_albums):
                self.open_album(self.search_albums[idx], origin="search")
            return rid
        if rid.startswith("dsp:open:"):
            view = rid.split(":", 2)[2]
            if not open_player_view(view):
                self.note = "capstan-player DSP view unavailable"
                self._notify()
            return rid
        if rid.startswith("dsp:"):
            self.toggle_dsp_item(rid.split(":", 1)[1])
            return rid
        return ""

    def _active_scroll_key(self) -> str | None:
        if self.tab == "player" and self.queue_open:
            return "queue"
        if self.tab in self.scroll:
            return self.tab
        return None

    def scroll_by(self, dy: float) -> None:
        key = self._active_scroll_key()
        if key is None:
            return
        hi = float(self.max_scroll.get(key, 0.0))
        cur = float(self.scroll.get(key, 0.0))
        nxt = max(0.0, min(hi, cur + dy)) if hi > 0 else 0.0
        if nxt != cur:
            self.scroll[key] = nxt
            self._notify()
