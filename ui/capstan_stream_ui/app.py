# SPDX-License-Identifier: MIT
"""GTK3 DrawingArea shell for capstan-stream-ui (720x1280 portrait player app).

Runs strictly on GTK3 + Cairo (Capstan's native player stack) with optional
`capstan_ui` integration (top-zone shade pull, kinetic `PointerScroll`, opaque
region tracking, and live theme/typography).
"""
from __future__ import annotations

import os
from typing import Any

import gi

gi.require_version("Gdk", "3.0")
gi.require_version("Gtk", "3.0")
GTK_MAJOR = 3

from gi.repository import Gdk, Gio, GLib, Gtk  # noqa: E402

from . import render as R  # noqa: E402
from . import theme as T  # noqa: E402
from .client import StreamClient  # noqa: E402
from .state import StreamUIState  # noqa: E402

try:  # top-zone swipe down -> quick settings: capstan_ui's core gesture
    from capstan_ui.shadepull import ShadePullGesture, default_feed
except ImportError:  # no Capstan core (desktop): the gesture never engages
    class ShadePullGesture:  # type: ignore[no-redef]
        on = False
        took = False

        def __init__(self, feed=None) -> None:
            self.feed = None

        def press(self, x: float, y: float) -> bool:
            return False

        def move(self, x: float, y: float) -> bool:
            return False

        def release(self, x: float, y: float) -> bool:
            return False

        def cancel(self) -> None:
            pass

    def default_feed():
        return None

try:  # kinetic touch scrolling inertia when capstan_ui is installed
    from capstan_ui.scroll import PointerScroll  # type: ignore[import-not-found]
except ImportError:
    PointerScroll = None  # type: ignore[assignment]

try:  # finger-following bottom swipe-up to Home & view sheets when capstan_ui is installed
    from capstan_ui.edges import in_home_zone as _in_home_zone, in_shade_zone as _in_shade_zone  # type: ignore[import-not-found]
    from capstan_ui.sheet import (  # type: ignore[import-not-found]
        ENGAGE_PX as _SHEET_ENGAGE_PX,
        SheetDrag as _SheetDrag,
        paint_home_surface as _paint_home_surface,
        sheet_dismiss_scale as _sheet_dismiss_scale,
    )
except ImportError:
    _in_home_zone = None  # type: ignore[assignment]
    _in_shade_zone = None  # type: ignore[assignment]
    _SheetDrag = None  # type: ignore[assignment]
    _paint_home_surface = None  # type: ignore[assignment]
    _sheet_dismiss_scale = None  # type: ignore[assignment]
    _SHEET_ENGAGE_PX = 10.0


STREAM_UI_BUS = "org.capstan.StreamUI"
STREAM_UI_PATH = "/org/capstan/StreamUI"
STREAM_UI_INTROSPECTION = """<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN"
"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node>
  <interface name="org.capstan.StreamUI">
    <method name="Hide"/>
    <method name="Show"/>
  </interface>
</node>
"""


def _decode_key(keyval: int) -> str:
    """Turn a GDK keyval into a printable Unicode char when applicable, else its GDK key name."""
    name = Gdk.keyval_name(keyval) or ""
    if name in ("Return", "KP_Enter", "BackSpace", "Escape", "space", "Left", "Right", "Up", "Down"):
        return name
    uni = Gdk.keyval_to_unicode(keyval)
    if uni and uni >= 32 and uni != 127:
        ch = chr(uni)
        if ch.isprintable():
            return ch
    return name


class StreamApp(Gtk.Application):
    def __init__(self, client: StreamClient | None = None) -> None:
        super().__init__(application_id=STREAM_UI_BUS)
        self.client = client or StreamClient()
        self.st = StreamUIState(
            client=self.client,
            idle_add=GLib.idle_add,
            on_change=self._queue_draw,
        )
        self.win: Gtk.ApplicationWindow | None = None
        self.da: Gtk.DrawingArea | None = None
        self._mon: Gio.FileMonitor | None = None
        self._tick_id: int = 0
        self._fling_id: int = 0
        self._pulse_id: int = 0
        self._status_pending: bool = False
        self._theme_keep: list[Any] = []
        self._dbus_reg_id: int = 0
        self._pressed: bool = False
        self._press_x: float = 0.0
        self._press_y: float = 0.0
        self._drag_last_y: float = 0.0
        self._drag_moved: bool = False
        # Top-zone swipe down opens the shell's quick settings, as in Settings and the player.
        self._shade = ShadePullGesture(default_feed())
        # Kinetic fling inertia for scrollable lists when capstan_ui.scroll is installed.
        self._scroller = PointerScroll(get_range=self._scroll_range) if PointerScroll is not None else None
        # Finger-following bottom swipe-up to Home (matches capstan-player-ui & capstan-settings).
        self._home_sheet = _SheetDrag(travel=float(R.H)) if _SheetDrag is not None else None
        self._home_sheet_on: bool = False
        self._home_sheet_cand: bool = False
        self._home_sheet_front: Any = None
        self._home_sheet_tick: int = 0
        # Finger-following view transitions (Player collapse, Mini expand, Queue/Detail dismiss).
        self._view_sheet = _SheetDrag(travel=float(R.H)) if _SheetDrag is not None else None
        self._view_sheet_on: bool = False
        self._view_sheet_kind: str = ""
        self._view_sheet_cand: str = ""
        self._view_sheet_back: Any = None
        self._view_sheet_front: Any = None
        self._view_sheet_tick: int = 0
        self._player_swipe_up_cand: bool = False
        self._cover_swipe_cand: bool = False
        self._spectrum_id: int = 0
        self._spectrum_on: bool = False
        self._tick_count: int = 0
        self._set_opaque: Any = None

    def _sync_spectrum(self) -> None:
        """Subscribe to capstan-levels ONLY while the live Spectrum page is visible."""
        sp, _ss = T.spectrum_module()
        win_vis = bool(self.win is not None and self.win.get_visible()) if self.win is not None else False
        want = bool(
            sp is not None
            and win_vis
            and self.da is not None
            and self.st.tab == "player"
            and not self.st.queue_open
            and self.st.player_page == "spectrum"
            and (self.st.status or {}).get("active")
            and sp.available()
        )
        if not want:
            if getattr(self, "_spectrum_id", 0):
                try:
                    GLib.source_remove(self._spectrum_id)
                except Exception:  # noqa: BLE001
                    pass
                self._spectrum_id = 0
            if getattr(self, "_spectrum_on", False) and sp is not None:
                try:
                    sp.FEED.stop()
                except Exception:  # noqa: BLE001
                    pass
                self._spectrum_on = False
            return
        if not getattr(self, "_spectrum_on", False) and sp is not None:
            try:
                sp.FEED.start()
                self._spectrum_on = True
            except Exception:  # noqa: BLE001
                return
        if not getattr(self, "_spectrum_id", 0):
            import time as _time

            last_t = [_time.monotonic()]

            def _spec_tick() -> bool:
                if not self._spectrum_on or self.da is None:
                    self._spectrum_id = 0
                    return False
                now = _time.monotonic()
                dt = max(0.001, min(0.2, now - last_t[0]))
                last_t[0] = now
                if sp is not None:
                    try:
                        sp.FEED.step(dt, now)
                    except Exception:  # noqa: BLE001
                        pass
                self.da.queue_draw()
                return True

            self._spectrum_id = GLib.timeout_add(33, _spec_tick)

    def _sync_pulse(self) -> None:
        active = bool(self.st.is_activity_pending() and self.da is not None)
        if not active:
            if self._pulse_id:
                try:
                    GLib.source_remove(self._pulse_id)
                except Exception:
                    pass
                self._pulse_id = 0
            self.st.pulse_phase = 0
            return
        if self._pulse_id:
            return

        def _tick() -> bool:
            if not (self.st.is_activity_pending() and self.da is not None):
                self._pulse_id = 0
                self.st.pulse_phase = 0
                return False
            self.st.pulse_phase = (int(self.st.pulse_phase) + 1) % 6
            self.da.queue_draw()
            return True

        self._pulse_id = GLib.timeout_add(220, _tick)

    def _queue_draw(self) -> None:
        self._sync_pulse()
        self._sync_spectrum()
        if self.da is not None:
            self.da.queue_draw()

    def _area_size(self) -> tuple[float, float]:
        if self.da is None:
            return float(R.W), float(R.H)
        return max(1.0, float(self.da.get_allocated_width())), max(1.0, float(self.da.get_allocated_height()))

    def _scale(self) -> float:
        w, h = self._area_size()
        return max(0.01, min(w / R.W, h / R.H))

    def _to_design(self, px: float, py: float) -> tuple[float, float]:
        w, h = self._area_size()
        scale = min(w / R.W, h / R.H)
        ox = (w - R.W * scale) / 2.0
        oy = (h - R.H * scale) / 2.0
        return (px - ox) / scale, (py - oy) / scale

    def _scroll_range(self) -> tuple[float, float]:
        key = self.st._active_scroll_key()  # noqa: SLF001
        if key is None:
            return (0.0, 0.0)
        return (0.0, max(0.0, float(self.st.max_scroll.get(key, 0.0))))

    def _current_scroll(self) -> float:
        key = self.st._active_scroll_key()  # noqa: SLF001
        if key is None:
            return 0.0
        return float(self.st.scroll.get(key, 0.0))

    def _stop_fling(self) -> None:
        if self._fling_id:
            try:
                GLib.source_remove(self._fling_id)
            except Exception:  # noqa: BLE001
                pass
            self._fling_id = 0
        if self._scroller is not None:
            self._scroller.stop()

    def _start_fling(self) -> None:
        if self._scroller is None or not self._scroller.animating:
            return
        if not self._fling_id:
            self._fling_id = GLib.timeout_add(16, self._step_fling)

    def _step_fling(self) -> bool:
        if self._scroller is None or not self._scroller.animating:
            self._fling_id = 0
            return False
        prev = self._scroller.pos
        moved = self._scroller.advance()
        delta = self._scroller.pos - prev
        if moved and delta != 0.0:
            self.st.scroll_by(delta)
        if not self._scroller.animating:
            self._fling_id = 0
            return False
        return True

    def _schedule_status_refresh(self) -> None:
        if self._status_pending:
            return
        self._status_pending = True

        def run() -> bool:
            self._status_pending = False
            self.st.refresh_status_async()
            return False

        GLib.idle_add(run)

    def _watch_status_file(self) -> None:
        if self._mon is not None:
            return
        try:
            f = Gio.File.new_for_path(str(self.client.status_path))
            parent = f.get_parent()
            if parent is None:
                return
            parent_path = parent.get_path()
            if parent_path and not os.path.isdir(parent_path):
                try:
                    os.makedirs(parent_path, exist_ok=True)
                except OSError:
                    return
            self._mon = parent.monitor_directory(Gio.FileMonitorFlags.NONE, None)

            def changed(_m, child, _o, _ev) -> None:  # noqa: ANN001
                if child is not None and child.get_basename() == f.get_basename():
                    self._schedule_status_refresh()

            self._mon.connect("changed", changed)
        except Exception:  # noqa: BLE001
            self._mon = None

    def _register_dbus_hide(self) -> None:
        """Expose org.capstan.StreamUI.Hide on the session bus so Shell GoHome hides us cleanly."""
        if self._dbus_reg_id:
            return
        try:
            conn = self.get_dbus_connection()
            if conn is None:
                conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            info = Gio.DBusNodeInfo.new_for_xml(STREAM_UI_INTROSPECTION)

            def on_method(_conn, _sender, _path, _iface, method, _params, invocation) -> None:  # noqa: ANN001
                if method == "Hide":
                    GLib.idle_add(self.hide_window)
                elif method == "Show":
                    GLib.idle_add(self.show_window)
                invocation.return_value(None)

            self._dbus_reg_id = conn.register_object(
                STREAM_UI_PATH, info.interfaces[0], on_method, None, None
            )
        except Exception:  # noqa: BLE001
            self._dbus_reg_id = 0

    def _stop_home_sheet(self, *, restore_opaque: bool = True) -> None:
        if self._home_sheet_tick:
            try:
                if self.da is not None:
                    self.da.remove_tick_callback(self._home_sheet_tick)
            except Exception:  # noqa: BLE001
                try:
                    GLib.source_remove(self._home_sheet_tick)
                except Exception:  # noqa: BLE001
                    pass
            self._home_sheet_tick = 0
        was = self._home_sheet_on
        self._home_sheet_on = False
        self._home_sheet_cand = False
        self._home_sheet_front = None
        if was and restore_opaque and callable(self._set_opaque):
            self._set_opaque()

    def _engage_home_sheet(self, y0: float) -> bool:
        if self._home_sheet is None or _paint_home_surface is None:
            return False
        import cairo

        try:
            surf = cairo.ImageSurface(cairo.FORMAT_ARGB32, int(R.W), int(R.H))
            R.draw(cairo.Context(surf), self.st, R.W, R.H)
            surf.flush()
        except Exception:  # noqa: BLE001
            return False
        self._stop_fling()
        self._home_sheet_front = surf
        self._home_sheet_on = True
        self._home_sheet.travel = float(R.H)
        self._home_sheet.set_rest(1)
        self._home_sheet.begin(y0, rest=1)
        if callable(self._set_opaque):
            self._set_opaque()
        return True

    def _start_home_settle(self) -> None:
        if self._home_sheet is None or self._home_sheet_tick:
            return

        def step(*_a) -> bool:  # noqa: ANN002
            if not self._home_sheet_on or self._home_sheet is None:
                self._home_sheet_tick = 0
                return False
            self._home_sheet.advance()
            self._queue_draw()
            if not self._home_sheet.active:
                committed = self._home_sheet.target == 0
                self._home_sheet_tick = 0
                if committed:
                    self._stop_home_sheet(restore_opaque=False)
                    self.hide_window()
                    T.request_go_home()
                    if callable(self._set_opaque):
                        self._set_opaque()
                else:
                    self._stop_home_sheet(restore_opaque=True)
                    self._queue_draw()
                return False
            return True

        try:
            self._home_sheet_tick = self.da.add_tick_callback(step) if self.da is not None else GLib.timeout_add(16, step)
        except Exception:  # noqa: BLE001
            self._home_sheet_tick = GLib.timeout_add(16, step)

    def _stop_view_sheet(self) -> None:
        if self._view_sheet_tick:
            try:
                if self.da is not None:
                    self.da.remove_tick_callback(self._view_sheet_tick)
            except Exception:  # noqa: BLE001
                try:
                    GLib.source_remove(self._view_sheet_tick)
                except Exception:  # noqa: BLE001
                    pass
            self._view_sheet_tick = 0
        self._view_sheet_on = False
        self._view_sheet_kind = ""
        self._view_sheet_cand = ""
        self._view_sheet_back = None
        self._view_sheet_front = None

    def _draw_surface_now(self) -> Any:
        import cairo

        surf = cairo.ImageSurface(cairo.FORMAT_ARGB32, int(R.W), int(R.H))
        R.draw(cairo.Context(surf), self.st, R.W, R.H)
        surf.flush()
        return surf

    def _view_sheet_candidate(self, dx: float, dy: float) -> tuple[str, bool]:
        """Return `(sheet_kind, player_swipe_up_cand)` for a touch down at `(dx, dy)`."""
        st = self.st
        if _in_shade_zone is not None and _in_shade_zone(dy):
            return "", False
        if _in_home_zone is not None and _in_home_zone(dy, R.H):
            return "", False
        if st.tab == "player":
            if st.queue_open:
                if float(st.scroll.get("queue", 0.0)) <= 0.5:
                    return "queue-dismiss", False
                return "", False
            # Player view body: swipe down collapses to mini-player; swipe up opens queue.
            has_q = bool((st.status or {}).get("active") and int((st.status or {}).get("queue_len") or 0) > 0)
            return "collapse", has_q
        # Non-player tabs: swipe up on mini-player expands to full Player.
        if R._mini_visible(st):  # noqa: SLF001
            mx, my, mw, mh = R.mini_metrics()
            if mx <= dx <= mx + mw and my <= dy <= my + mh:
                return "expand", False
        # Album / Playlist detail at top of list: swipe down pops back.
        if st.tab == "library" and (st.selected_playlist is not None or st.selected_album is not None):
            if float(st.scroll.get("library", 0.0)) <= 0.5:
                return "page-dismiss", False
        return "", False

    def _render_view_surfaces(self, kind: str) -> tuple[Any, Any] | None:
        st = self.st
        saved = (
            st.tab,
            st.queue_open,
            st.selected_playlist,
            st.selected_album,
            list(st.hits),
        )
        try:
            if kind == "expand":
                back = self._draw_surface_now()
                st.tab = "player"
                st.queue_open = False
                front = self._draw_surface_now()
                return back, front
            front = self._draw_surface_now()
            if kind == "collapse":
                st.queue_open = False
                st.tab = st.last_browse_tab if st.last_browse_tab in ("library", "search", "sound") else "library"
            elif kind == "queue-dismiss":
                st.queue_open = False
            elif kind == "page-dismiss":
                was_search = st.selected_album is not None and st.album_origin_tab == "search"
                st.selected_playlist = None
                st.selected_album = None
                if was_search:
                    st.tab = "search"
            back = self._draw_surface_now()
            return back, front
        except Exception:  # noqa: BLE001
            return None
        finally:
            st.tab, st.queue_open, st.selected_playlist, st.selected_album, st.hits = saved

    def _engage_view_sheet(self, kind: str, y0: float) -> bool:
        if self._view_sheet is None:
            return False
        pair = self._render_view_surfaces(kind)
        if pair is None:
            return False
        self._stop_fling()
        self._view_sheet_back, self._view_sheet_front = pair
        self._view_sheet_kind = kind
        self._view_sheet_on = True
        self._view_sheet.travel = float(R.H)
        self._view_sheet.commit_px = 160.0 if kind == "page-dismiss" else None
        rest = 1 if kind == "expand" else 0
        self._view_sheet.set_rest(rest)
        self._view_sheet.begin(y0, rest=rest)
        return True

    def _commit_view_transition(self, kind: str) -> None:
        if kind == "collapse":
            self.st.collapse_player()
        elif kind == "expand":
            self.st.set_tab("player")
        elif kind == "queue-dismiss":
            self.st.queue_open = False
            self.st._notify()  # noqa: SLF001
        elif kind == "page-dismiss":
            self.st.handle_hit("browse:back")

    def _start_view_settle(self) -> None:
        if self._view_sheet is None or self._view_sheet_tick:
            return

        def step(*_a) -> bool:  # noqa: ANN002
            if not self._view_sheet_on or self._view_sheet is None:
                self._view_sheet_tick = 0
                return False
            self._view_sheet.advance()
            self._queue_draw()
            if not self._view_sheet.active:
                kind = self._view_sheet_kind
                committed = (self._view_sheet.target == 0) if kind == "expand" else (self._view_sheet.target == 1)
                self._view_sheet_tick = 0
                self._stop_view_sheet()
                if committed:
                    self._commit_view_transition(kind)
                self._queue_draw()
                return False
            return True

        try:
            self._view_sheet_tick = self.da.add_tick_callback(step) if self.da is not None else GLib.timeout_add(16, step)
        except Exception:  # noqa: BLE001
            self._view_sheet_tick = GLib.timeout_add(16, step)

    def _paint_view_sheet(self, cr: Any) -> None:
        import cairo

        p = max(0.0, min(1.0, float(self._view_sheet.shown())))  # type: ignore[union-attr]
        cr.set_source_surface(self._view_sheet_back, 0.0, 0.0)
        cr.paint()
        dim = float(self._view_sheet.dim())  # type: ignore[union-attr]
        if dim > 1e-3:
            cr.set_source_rgba(0.0, 0.0, 0.0, dim)
            cr.rectangle(0.0, 0.0, R.W, R.H)
            cr.fill()
        s = _sheet_dismiss_scale(p) if _sheet_dismiss_scale is not None else (1.0 - 0.04 * p)
        dx = (R.W - R.W * s) / 2.0
        dy = p * R.H
        cr.save()
        if s < 0.999:
            T.draw_round_rect(cr, dx, dy, R.W * s, R.H * s, 18.0 * min(1.0, p * 4.0))
            cr.clip()
        cr.translate(dx, dy)
        if s < 0.999:
            cr.scale(s, s)
        cr.set_source_surface(self._view_sheet_front, 0.0, 0.0)
        if s < 0.999:
            cr.get_source().set_filter(cairo.FILTER_FAST)
        cr.paint()
        cr.restore()

    def hide_window(self) -> bool:
        self._stop_fling()
        self._stop_home_sheet(restore_opaque=False)
        self._stop_view_sheet()
        self.st.clear_pressed()
        self.st._dismiss_osk()  # noqa: SLF001
        if self.win is not None:
            self.win.hide()
        self._sync_spectrum()
        if callable(self._set_opaque):
            self._set_opaque()
        return False

    def show_window(self) -> bool:
        if self.win is not None:
            if not os.environ.get("CAPSTAN_UI_WINDOWED"):
                self.win.fullscreen()
            self.win.show_all()
            self.win.present()
            self._schedule_status_refresh()
        return False

    def _track_opaque(self, win: Gtk.ApplicationWindow) -> None:
        try:
            from capstan_ui import opaque  # type: ignore[import-not-found]

            self._set_opaque = opaque.track(win, lambda: (not self._home_sheet_on) and opaque.solid(T.current_palette().bg))
        except Exception:  # noqa: BLE001
            self._set_opaque = None

    def _on_theme(self) -> None:
        R.clear_text_cache()
        self._queue_draw()

    def do_activate(self) -> None:
        # Single-instance guard: reuse existing window on re-activation instead of duplicating timers/monitors.
        if self.win is not None:
            self.show_window()
            return

        win = Gtk.ApplicationWindow(application=self, title="Capstan Streaming")
        win.set_default_size(360, 640)  # scales cleanly to 720x1280 fullscreen on the player
        win.set_app_paintable(True)
        try:
            visual = win.get_screen().get_rgba_visual()
            if visual is not None:
                win.set_visual(visual)
        except Exception:  # noqa: BLE001
            pass
        if not os.environ.get("CAPSTAN_UI_WINDOWED"):
            win.set_decorated(False)
            win.fullscreen()

        da = Gtk.DrawingArea()
        da.set_hexpand(True)
        da.set_vexpand(True)
        self.win = win
        self.da = da

        self._wire_gtk3(win, da)
        self._track_opaque(win)

        self._register_dbus_hide()
        self._theme_keep = T.watch_theme(self._on_theme)
        self._watch_status_file()
        if not self._tick_id:
            self._tick_id = GLib.timeout_add(1000, self._tick)
        win.present()

    # ── GTK3 wiring (Capstan player stack) ───────────────────────────────
    def _wire_gtk3(self, win: Gtk.ApplicationWindow, da: Gtk.DrawingArea) -> None:
        da.connect("draw", self._on_draw_gtk3)
        da.add_events(
            Gdk.EventMask.BUTTON_PRESS_MASK
            | Gdk.EventMask.BUTTON_RELEASE_MASK
            | Gdk.EventMask.POINTER_MOTION_MASK
            | Gdk.EventMask.SCROLL_MASK
            | Gdk.EventMask.SMOOTH_SCROLL_MASK
            | Gdk.EventMask.TOUCH_MASK
        )
        da.connect("button-press-event", self._on_press_gtk3)
        da.connect("motion-notify-event", self._on_motion_gtk3)
        da.connect("button-release-event", self._on_release_gtk3)
        da.connect("grab-broken-event", self._on_cancel_gtk3)
        da.connect("scroll-event", self._on_scroll_gtk3)
        win.connect("key-press-event", self._on_key_gtk3)
        win.add(da)
        win.show_all()

    def _on_draw_gtk3(self, area: Gtk.DrawingArea, cr) -> bool:  # noqa: ANN001
        w = max(1.0, float(area.get_allocated_width()))
        h = max(1.0, float(area.get_allocated_height()))
        if self._home_sheet_on and self._home_sheet is not None and self._home_sheet_front is not None and _paint_home_surface is not None:
            scale = min(w / R.W, h / R.H)
            ox = (w - R.W * scale) / 2.0
            oy = (h - R.H * scale) / 2.0
            cr.save()
            cr.translate(ox, oy)
            cr.scale(scale, scale)
            _paint_home_surface(cr, self._home_sheet_front, self._home_sheet.shown(), R.W, R.H)
            cr.restore()
            return False
        if self._view_sheet_on and self._view_sheet is not None and self._view_sheet_front is not None and self._view_sheet_back is not None:
            scale = min(w / R.W, h / R.H)
            ox = (w - R.W * scale) / 2.0
            oy = (h - R.H * scale) / 2.0
            cr.save()
            cr.translate(ox, oy)
            cr.scale(scale, scale)
            self._paint_view_sheet(cr)
            cr.restore()
            return False
        R.draw(cr, self.st, w, h)
        return False

    def _on_press_gtk3(self, _w, ev) -> bool:  # noqa: ANN001
        self._stop_fling()
        if self._home_sheet_on and self._home_sheet is not None and self._home_sheet.settling:
            self._stop_home_sheet(restore_opaque=False)
        if self._view_sheet_on and self._view_sheet is not None and self._view_sheet.settling:
            dx, dy = self._to_design(float(ev.x), float(ev.y))
            self._pressed = True
            self._press_x = float(ev.x)
            self._press_y = float(ev.y)
            self._drag_last_y = float(ev.y)
            self._view_sheet.begin(dy)
            return True
        self._pressed = True
        self._press_x = float(ev.x)
        self._press_y = float(ev.y)
        self._drag_last_y = float(ev.y)
        self._drag_moved = False
        dx, dy = self._to_design(float(ev.x), float(ev.y))
        # Seek bar horizontal scrub-drag takes priority on the active Player tab.
        s = self.st.status or {}
        if self.st.tab == "player" and not self.st.queue_open and s.get("active") and float(s.get("duration_s") or 0.0) > 0.0:
            sx, sy, sw, sh = R.seek_hit_rect(self.st)
            if sx <= dx <= sx + sw and sy <= dy <= sy + sh:
                self.st.seek_dragging = True
                self.st.seek_frac = max(0.0, min(1.0, (dx - R.LEFT) / R.INNER_W))
                self._home_sheet_cand = False
                self._view_sheet_cand = ""
                self._player_swipe_up_cand = False
                self._cover_swipe_cand = False
                self._queue_draw()
                return True
        self._cover_swipe_cand = False
        if self.st.tab == "player" and not self.st.queue_open and s.get("active"):
            cx, cy, cw, ch = R.cover_box_rect(self.st)
            if cx <= dx <= cx + cw and cy <= dy <= cy + ch:
                self._cover_swipe_cand = True
        self._home_sheet_cand = bool(_in_home_zone is not None and _in_home_zone(dy, R.H) and not self.st.search_focused)
        self._view_sheet_cand, self._player_swipe_up_cand = self._view_sheet_candidate(dx, dy)
        hit = self.st.hit_at(dx, dy)
        if hit is not None and hit.rid != "seek":
            self.st.set_pressed(hit.rid, (hit.x, hit.y, hit.w, hit.h))
        else:
            self.st.clear_pressed()
        self._shade.press(dx, dy)
        if self._scroller is not None:
            self._scroller.press(dy, self._current_scroll())
        return True

    def _on_motion_gtk3(self, _w, ev) -> bool:  # noqa: ANN001
        if not self._pressed:
            return False
        x, y = float(ev.x), float(ev.y)
        dx, dy = self._to_design(x, y)
        if self.st.seek_dragging:
            self.st.seek_frac = max(0.0, min(1.0, (dx - R.LEFT) / R.INNER_W))
            self._queue_draw()
            return True
        if self._home_sheet_on and self._home_sheet is not None:
            self._home_sheet.move(dy)
            self._queue_draw()
            self._drag_last_y = y
            return True
        if self._view_sheet_on and self._view_sheet is not None:
            self._view_sheet.move(dy)
            self._queue_draw()
            self._drag_last_y = y
            return True
        if self._home_sheet_cand:
            _px, py = self._to_design(self._press_x, self._press_y)
            d_dx = dx - _px
            d_dy = dy - py
            if d_dy <= -_SHEET_ENGAGE_PX and abs(d_dy) >= abs(d_dx):
                if self._engage_home_sheet(py):
                    self._home_sheet.move(dy)  # type: ignore[union-attr]
                    self._queue_draw()
                    self._drag_last_y = y
                    return True
            elif d_dy >= _SHEET_ENGAGE_PX or abs(d_dx) > _SHEET_ENGAGE_PX:
                self._home_sheet_cand = False
        if self._shade.move(dx, dy):
            # The shade owns this touch (or it is still undecided in the top zone): no scroll.
            if self._scroller is not None:
                self._scroller.stop()
            self._view_sheet_cand = ""
            self._player_swipe_up_cand = False
            self._drag_last_y = y
            return True
        if self._view_sheet_cand:
            _px, py = self._to_design(self._press_x, self._press_y)
            d_dx = dx - _px
            d_dy = dy - py
            want_up = self._view_sheet_cand == "expand"
            if abs(d_dx) > abs(d_dy) and abs(d_dx) > _SHEET_ENGAGE_PX:
                self._view_sheet_cand = ""
            elif (want_up and d_dy <= -_SHEET_ENGAGE_PX) or (not want_up and d_dy >= _SHEET_ENGAGE_PX):
                if self._engage_view_sheet(self._view_sheet_cand, py):
                    self._view_sheet_cand = ""
                    self._player_swipe_up_cand = False
                    self._view_sheet.move(dy)  # type: ignore[union-attr]
                    self._queue_draw()
                    self._drag_last_y = y
                    return True
                self._drag_moved = True
            elif (want_up and d_dy >= _SHEET_ENGAGE_PX) or (not want_up and d_dy <= -_SHEET_ENGAGE_PX):
                self._view_sheet_cand = ""
        scale = self._scale()
        delta_design = (self._drag_last_y - y) / scale
        dy_total = abs(y - self._press_y) / scale
        dx_total = abs(x - self._press_x) / scale
        if not self._drag_moved and dy_total > 14.0 and dy_total >= dx_total:
            self._drag_moved = True
            self.st.clear_pressed()
        elif dx_total > 18.0:
            self.st.clear_pressed()
        self._drag_last_y = y
        if self._drag_moved:
            # Pull-down-to-refresh on Library root when scrolled to top (matches Library & Settings Wi-Fi).
            if (
                self.st.tab == "library"
                and self.st.selected_playlist is None
                and self.st.selected_album is None
                and float(self.st.scroll.get("library", 0.0)) <= 0.5
                and (y - self._press_y) / scale > 0.0
            ):
                pull = max(0.0, min(180.0, (y - self._press_y) / scale))
                if abs(pull - float(getattr(self.st, "pull_overscroll", 0.0))) > 0.5:
                    self.st.pull_overscroll = pull
                    self._queue_draw()
                return True
            if float(getattr(self.st, "pull_overscroll", 0.0)) > 0.0:
                self.st.pull_overscroll = 0.0
            if self._scroller is not None and self._scroller.dragging:
                self._scroller.move(dy)
            self.st.scroll_by(delta_design)
        return True

    def _on_release_gtk3(self, _w, ev) -> bool:  # noqa: ANN001
        self._pressed = False
        self.st.clear_pressed()
        dx, dy = self._to_design(float(ev.x), float(ev.y))
        if self.st.seek_dragging:
            frac = max(0.0, min(1.0, (dx - R.LEFT) / R.INNER_W))
            self.st.seek_to(frac)
            self._queue_draw()
            return True
        if self._home_sheet_on and self._home_sheet is not None:
            self._home_sheet_cand = False
            self._view_sheet_cand = ""
            self._player_swipe_up_cand = False
            self._cover_swipe_cand = False
            self._drag_moved = False
            self._home_sheet.move(dy)
            self._home_sheet.release()
            self._start_home_settle()
            return True
        if self._view_sheet_on and self._view_sheet is not None:
            self._home_sheet_cand = False
            self._view_sheet_cand = ""
            self._player_swipe_up_cand = False
            self._cover_swipe_cand = False
            self._drag_moved = False
            self._view_sheet.move(dy)
            self._view_sheet.release()
            self._start_view_settle()
            return True
        self._home_sheet_cand = False
        cand = self._view_sheet_cand
        swipe_up_q = self._player_swipe_up_cand
        cover_swipe = self._cover_swipe_cand
        self._view_sheet_cand = ""
        self._player_swipe_up_cand = False
        self._cover_swipe_cand = False
        if self._shade.release(dx, dy):
            self._drag_moved = False   # the shade owned the touch: no tap
            self._stop_fling()
            return True
        # Pull-down-to-refresh release on Library root
        pull = float(getattr(self.st, "pull_overscroll", 0.0))
        if pull > 0.0:
            self.st.pull_overscroll = 0.0
            self._drag_moved = False
            self._stop_fling()
            if pull >= R.PULL_REFRESH_PX:
                self.st.refresh_browse()
            self._queue_draw()
            return True
        _px, py = self._to_design(self._press_x, self._press_y)
        d_dy = dy - py
        d_dx = dx - _px
        # Horizontal swipe on Player stage -> flip Cover <-> Spectrum when available, else next/prev track.
        if cover_swipe and abs(d_dx) >= 64.0 and abs(d_dx) > abs(d_dy) * 1.2:
            self._drag_moved = False
            self._stop_fling()
            if T.spectrum_available():
                self.st.flip_player_page(1 if d_dx < 0.0 else -1)
            else:
                self.st.send_transport("next" if d_dx < 0.0 else "prev")
            self._queue_draw()
            return True
        # Fallback threshold swipe handling (when SheetDrag is unavailable or for Player swipe-up -> Queue).
        if swipe_up_q and d_dy <= -64.0 and abs(d_dy) >= abs(d_dx):
            self._drag_moved = False
            self._stop_fling()
            self.st.open_queue()
            self._queue_draw()
            return True
        if cand and abs(d_dy) >= 64.0 and abs(d_dy) >= abs(d_dx):
            if (cand == "expand" and d_dy <= -64.0) or (cand != "expand" and d_dy >= 64.0):
                self._drag_moved = False
                self._stop_fling()
                self._commit_view_transition(cand)
                self._queue_draw()
                return True
        if self._drag_moved:
            self._drag_moved = False
            if self._scroller is not None and self._scroller.dragging:
                self._scroller.release(dy)
                self._start_fling()
            return True
        self._stop_fling()
        self.st.handle_tap(dx, dy)
        self._queue_draw()
        return True

    def _on_cancel_gtk3(self, _w, _ev) -> bool:  # noqa: ANN001
        self._pressed = False
        self.st.clear_pressed()
        self._drag_moved = False
        self._stop_fling()
        if float(getattr(self.st, "pull_overscroll", 0.0)) > 0.0:
            self.st.pull_overscroll = 0.0
            self._queue_draw()
        if self.st.seek_dragging:
            self.st.seek_dragging = False
            self.st.seek_frac = None
            self._queue_draw()
        if self._home_sheet_on and self._home_sheet is not None and self._home_sheet.dragging:
            self._home_sheet.release()
            self._start_home_settle()
        if self._view_sheet_on and self._view_sheet is not None and self._view_sheet.dragging:
            self._view_sheet.release()
            self._start_view_settle()
        self._home_sheet_cand = False
        self._view_sheet_cand = ""
        self._player_swipe_up_cand = False
        self._cover_swipe_cand = False
        self._shade.cancel()
        return False

    def _on_scroll_gtk3(self, _w, ev) -> bool:  # noqa: ANN001
        self._stop_fling()
        if ev.direction == Gdk.ScrollDirection.UP:
            self.st.scroll_by(-48.0)
            return True
        if ev.direction == Gdk.ScrollDirection.DOWN:
            self.st.scroll_by(48.0)
            return True
        if ev.direction == Gdk.ScrollDirection.SMOOTH:
            ok, _dx, dy = ev.get_scroll_deltas()
            if ok:
                self.st.scroll_by(float(dy) * 48.0)
                return True
        return False

    def _on_key_gtk3(self, _w, ev) -> bool:  # noqa: ANN001
        if self.st.handle_key(_decode_key(ev.keyval)):
            self._queue_draw()
            return True
        return False

    @staticmethod
    def _screen_is_on() -> bool:
        try:
            with open("/run/capstan/screen", encoding="utf-8") as f:
                return f.read().strip().lower() != "off"
        except OSError:
            return True

    def _tick(self) -> bool:
        if self.win is not None and not self.win.get_visible():
            return True
        s = self.st.status or {}
        if s.get("active") and self._screen_is_on():
            self._tick_count = (self._tick_count + 1) % 3
            if s.get("state") == "playing" and not self.st.seek_dragging:
                dur = float(s.get("duration_s") or 0.0)
                el = float(s.get("elapsed_s") or 0.0) + 1.0
                s["elapsed_s"] = min(el, dur) if dur > 0.0 else el
                self._queue_draw()
            if self._tick_count == 0 or s.get("state") == "buffering":
                self.st.refresh_status_async()
        return True


def main() -> int:
    app = StreamApp()
    return app.run(None)
