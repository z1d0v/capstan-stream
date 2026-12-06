# SPDX-License-Identifier: MIT
"""Capstan theme bridge: uses live capstan_ui theme when installed on the player,
falling back cleanly to Capstan's Midnight Gold palette on standalone Linux desktops."""
from __future__ import annotations

import math
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from functools import lru_cache
from typing import Any

import cairo
import gi

gi.require_version("Pango", "1.0")
gi.require_version("PangoCairo", "1.0")
from gi.repository import Pango, PangoCairo  # noqa: E402

try:
    from capstan_ui import controls as _ccontrols  # type: ignore[import-not-found]
    from capstan_ui import icons as _cicons  # type: ignore[import-not-found]
    from capstan_ui import look as _clook  # type: ignore[import-not-found]
    from capstan_ui import style as _cs  # type: ignore[import-not-found]
    from capstan_ui import text as _ct  # type: ignore[import-not-found]
    from capstan_ui import theme as _ctheme  # type: ignore[import-not-found]
    from capstan_ui.typography import T as _CT  # type: ignore[import-not-found]

    HAS_CAPSTAN_UI = True
except Exception:  # noqa: BLE001
    _ccontrols = None
    _cicons = None
    _clook = None
    _cs = None
    _ct = None
    _ctheme = None
    _CT = None
    HAS_CAPSTAN_UI = False

try:
    from capstan_shell import indicator as _cindicator  # type: ignore[import-not-found]
except Exception:  # noqa: BLE001
    _cindicator = None

try:
    from capstan_ui import listskin as _clistskin  # type: ignore[import-not-found]
except Exception:  # noqa: BLE001
    _clistskin = None


def _color(name: str, fallback: tuple[float, float, float]) -> tuple[float, float, float]:
    if _cs is not None and hasattr(_cs, name):
        c = getattr(_cs, name)
        if isinstance(c, (tuple, list)) and len(c) >= 3:
            return (float(c[0]), float(c[1]), float(c[2]))
    return fallback


def _rgb_tuple(val: Any, fallback: tuple[float, float, float]) -> tuple[float, float, float]:
    if isinstance(val, (tuple, list)) and len(val) >= 3:
        return (float(val[0]), float(val[1]), float(val[2]))
    return fallback


@dataclass(frozen=True)
class Palette:
    bg: tuple[float, float, float]
    tile: tuple[float, float, float]
    group_fill: tuple[float, float, float]
    fg: tuple[float, float, float]
    muted: tuple[float, float, float]
    gold: tuple[float, float, float]
    gold_text: tuple[float, float, float]
    border: tuple[float, float, float]
    bar: tuple[float, float, float]
    border_thin: float
    radius: float
    radius_small: float
    title_size: int
    body_size: int
    small_size: int
    meta_size: int
    stage_title_size: int
    title_weight: int
    body_weight: int
    content_weight: int
    margin: float = 12.0
    panel_pad: float = 30.0
    space_s: float = 8.0
    space_m: float = 16.0
    space_l: float = 28.0
    title_y: float = 38.0
    frames: bool = False
    transport_circle: bool = True
    player_navbar: bool = False
    mini_margin: float = 16.0


def _theme_layout_bool(key: str, default: bool) -> bool:
    if _ctheme is None:
        return default
    try:
        cur = _ctheme.current()
        layout = getattr(cur, "layout", None)
        if isinstance(layout, dict) and key in layout:
            return bool(layout[key])
    except Exception:  # noqa: BLE001
        pass
    return default


def _theme_layout_float(key: str, default: float) -> float:
    if _ctheme is None:
        return default
    try:
        cur = _ctheme.current()
        layout = getattr(cur, "layout", None)
        if isinstance(layout, dict) and key in layout and layout[key] is not None:
            return float(layout[key])
    except Exception:  # noqa: BLE001
        pass
    return default


def current_palette() -> Palette:
    """Read live Capstan theme colors, look & typography (or Modern defaults)."""
    body_sz = max(20, int(getattr(_CT, "body", 24)) if _CT is not None else 24)
    title_sz = max(24, int(getattr(_CT, "title", 28)) if _CT is not None else 28)
    small_sz = max(16, int(getattr(_CT, "small", max(16, body_sz - 4))) if _CT is not None else max(16, body_sz - 4))
    title_w = int(getattr(_CT, "title_weight", 700)) if _CT is not None else 700
    body_w = int(getattr(_CT, "body_weight", 400)) if _CT is not None else 400
    content_w = int(getattr(_CT, "content_weight", body_w)) if _CT is not None else body_w

    frames = bool(_clook.frames()) if (_clook is not None and hasattr(_clook, "frames")) else False
    transport_circle = (
        bool(_clook.get("transport") == "circle")
        if (_clook is not None and hasattr(_clook, "get"))
        else (not frames)
    )
    stage_title_sz = (
        max(title_sz, int(_clook.stage_title_size()))
        if (_clook is not None and hasattr(_clook, "stage_title_size"))
        else max(title_sz + 4, 34)
    )
    tile = _color("TILE_BG", (0.090, 0.098, 0.122))
    group_fill = (
        _rgb_tuple(_clook.group_fill(), tile)
        if (_clook is not None and hasattr(_clook, "group_fill"))
        else (0.115, 0.125, 0.152)
    )
    player_navbar = _theme_layout_bool("player_navbar", frames)
    default_mini_margin = 8.0
    try:
        from capstan_ui import template as _ctemplate  # type: ignore[import-not-found]

        default_mini_margin = float(getattr(_ctemplate, "MINI_MARGIN", 8.0))
    except Exception:  # noqa: BLE001
        default_mini_margin = 0.0 if frames else 8.0
    mini_margin = _theme_layout_float("mini_margin", default_mini_margin)

    margin = float(getattr(_cs, "MARGIN", 12.0)) if _cs is not None else 12.0
    panel_pad = 30.0
    if _cs is not None and hasattr(_cs, "_m"):
        try:
            panel_pad = float(_cs._m("panel_pad"))  # noqa: SLF001
        except Exception:  # noqa: BLE001
            panel_pad = 30.0
    space_s = float(getattr(_cs, "SPACE_S", 8.0)) if _cs is not None else 8.0
    space_m = float(getattr(_cs, "SPACE_M", 16.0)) if _cs is not None else 16.0
    space_l = float(getattr(_cs, "SPACE_L", 28.0)) if _cs is not None else 28.0
    title_y = float(getattr(_clistskin, "PAGE_TITLE_Y", 38.0)) if _clistskin is not None else 38.0

    return Palette(
        bg=_color("FULL_BG", (0.051, 0.055, 0.067)),
        tile=tile,
        group_fill=group_fill,
        fg=_color("FG", (0.937, 0.914, 0.863)),
        muted=_color("MUTED", (0.553, 0.537, 0.494)),
        gold=_color("GOLD", (0.831, 0.686, 0.216)),
        gold_text=_color("GOLD_TEXT", (0.831, 0.686, 0.216)),
        border=_color("TEAL_BORDER", (0.173, 0.192, 0.235)),
        bar=_color("DARK_BAR", (0.125, 0.137, 0.169)),
        border_thin=float(getattr(_cs, "BORDER_THIN", 1.5)) if _cs is not None else 1.5,
        radius=float(getattr(_cs, "RADIUS", 14.0)) if _cs is not None else 14.0,
        radius_small=float(getattr(_cs, "RADIUS_SMALL", 8.0)) if _cs is not None else 8.0,
        title_size=title_sz,
        body_size=body_sz,
        small_size=small_sz,
        meta_size=body_sz,
        stage_title_size=stage_title_sz,
        title_weight=title_w,
        body_weight=body_w,
        content_weight=content_w,
        margin=margin,
        panel_pad=panel_pad,
        space_s=space_s,
        space_m=space_m,
        space_l=space_l,
        title_y=title_y,
        frames=frames,
        transport_circle=transport_circle,
        player_navbar=player_navbar,
        mini_margin=mini_margin,
    )


def home_indicator_y() -> float:
    if _cindicator is not None and hasattr(_cindicator, "HOME_INDICATOR"):
        try:
            return float(_cindicator.HOME_INDICATOR[1])
        except Exception:  # noqa: BLE001
            pass
    return 1262.0


def draw_home_indicator(cr: cairo.Context, pal: Palette | None = None) -> None:
    """Shared bottom home-indicator capsule (matches capstan-player-ui)."""
    if _cindicator is not None and hasattr(_cindicator, "draw_home_indicator"):
        try:
            _cindicator.draw_home_indicator(cr)
            return
        except Exception:  # noqa: BLE001
            pass
    p = pal or current_palette()
    w, h = 148.0, 6.0
    x = (720.0 - w) / 2.0
    y = home_indicator_y()
    cr.save()
    draw_round_rect(cr, x, y, w, h, h / 2.0)
    set_source(cr, p.muted, 0.45)
    cr.fill()
    cr.restore()


def paint_theme_icon(
    cr: cairo.Context,
    name: str,
    cx: float,
    cy: float,
    size: float,
    color: Sequence[float],
    *,
    fit: str = "ink",
    nudge: float = 0.0,
) -> bool:
    """Paint a themed SVG icon via capstan_ui.icons when available."""
    if _cicons is not None and hasattr(_cicons, "paint"):
        try:
            _cicons.paint(cr, name, cx, cy, size, color, fit=fit, nudge=nudge)
            return True
        except Exception:  # noqa: BLE001
            return False
    return False


def paint_slider_knob(
    cr: cairo.Context,
    cx: float,
    cy: float,
    *,
    radius: float,
    color: Sequence[float],
    dragging: bool = False,
    halo_color: Sequence[float] | None = None,
) -> None:
    """Paint a seek-bar thumb with expanded halo while dragging (matches capstan-player-ui)."""
    if _ccontrols is not None and hasattr(_ccontrols, "paint_slider_knob"):
        try:
            _ccontrols.paint_slider_knob(
                cr, cx, cy, radius=radius, color=color, dragging=dragging, halo_color=halo_color
            )
            return
        except Exception:  # noqa: BLE001
            pass
    cr.save()
    if dragging:
        hc = halo_color if halo_color is not None else color
        cr.new_path()
        set_source(cr, hc, 0.24)
        cr.arc(cx, cy, radius * 2.1, 0.0, 2.0 * math.pi)
        cr.fill()
    r = radius * (1.22 if dragging else 1.0)
    cr.new_path()
    set_source(cr, color)
    cr.arc(cx, cy, r, 0.0, 2.0 * math.pi)
    cr.fill()
    cr.restore()


def watch_theme(on_change: Callable[[], None]) -> list[Any]:
    """Subscribe to live Capstan theme changes (re-skin on `capstan-theme set`)."""
    if _ctheme is None or not hasattr(_ctheme, "watch"):
        return []

    def _on(th: Any = None) -> None:
        try:
            if _cs is not None and hasattr(_cs, "retheme"):
                _cs.retheme(th)
        except Exception:  # noqa: BLE001
            pass
        clear_text_cache()
        on_change()

    try:
        return list(_ctheme.watch(_on) or [])
    except Exception:  # noqa: BLE001
        return []


def set_source(cr: cairo.Context, color: Sequence[float], alpha: float = 1.0) -> None:
    if alpha >= 1.0:
        cr.set_source_rgb(float(color[0]), float(color[1]), float(color[2]))
    else:
        cr.set_source_rgba(float(color[0]), float(color[1]), float(color[2]), float(alpha))


def draw_round_rect(cr: cairo.Context, x: float, y: float, w: float, h: float, r: float) -> None:
    if _cs is not None and hasattr(_cs, "draw_round_rect"):
        _cs.draw_round_rect(cr, x, y, w, h, r)
        return
    r = max(0.0, min(r, w / 2.0, h / 2.0))
    cr.new_sub_path()
    cr.arc(x + w - r, y + r, r, -math.pi / 2, 0)
    cr.arc(x + w - r, y + h - r, r, 0, math.pi / 2)
    cr.arc(x + r, y + h - r, r, math.pi / 2, math.pi)
    cr.arc(x + r, y + r, r, math.pi, 3 * math.pi / 2)
    cr.close_path()


def draw_thin_bar(
    cr: cairo.Context,
    x: float,
    y: float,
    w: float,
    pct: float,
    fill: Sequence[float],
    track: Sequence[float],
) -> None:
    if _cs is not None and hasattr(_cs, "draw_thin_bar"):
        _cs.draw_thin_bar(cr, x, y, w, pct, fill=fill, track=track)
        return
    h = 4.0
    draw_round_rect(cr, x, y, w, h, 2.0)
    set_source(cr, track)
    cr.fill()
    fw = max(0.0, min(1.0, float(pct))) * w
    if fw > 0.5:
        draw_round_rect(cr, x, y, fw, h, 2.0)
        set_source(cr, fill)
        cr.fill()


def draw_w(cr: cairo.Context, x: float, y: float, size: float, fill: Sequence[float]) -> None:
    """Draw Capstan's signature gold W mark (using capstan_ui.style.draw_w when present)."""
    if _cs is not None and hasattr(_cs, "draw_w"):
        _cs.draw_w(cr, x, y, size, fill)
        return
    draw_text(cr, x, y, "W", int(round(size * 0.85)), fill, weight=700)


_MEASURE_SURF: cairo.ImageSurface | None = None
_MEASURE_CTX: cairo.Context | None = None


def _measure_context() -> cairo.Context:
    global _MEASURE_SURF, _MEASURE_CTX
    if _MEASURE_CTX is None:
        _MEASURE_SURF = cairo.ImageSurface(cairo.FORMAT_A8, 8, 8)
        _MEASURE_CTX = cairo.Context(_MEASURE_SURF)
    return _MEASURE_CTX


def _font_family_key() -> str:
    if _ct is not None and hasattr(_ct, "FONT_FAMILY"):
        return str(getattr(_ct, "FONT_FAMILY", "sans-serif"))
    return "sans-serif"


@lru_cache(maxsize=64)
def _font_desc_cached(size: int, weight: int, _family: str) -> Pango.FontDescription:
    if _ct is not None and hasattr(_ct, "font_desc"):
        return _ct.font_desc(size, weight=weight)
    fd = Pango.FontDescription()
    fd.set_family("sans-serif")
    fd.set_absolute_size(size * Pango.SCALE)
    fd.set_weight(Pango.Weight(weight) if hasattr(Pango, "Weight") else weight)
    return fd


def font_desc(size: int, weight: int = 400) -> Pango.FontDescription:
    return _font_desc_cached(int(size), int(weight), _font_family_key())


def make_layout(cr: cairo.Context, text: str, size: int, weight: int = 400) -> Pango.Layout:
    if _ct is not None and hasattr(_ct, "make_layout"):
        return _ct.make_layout(cr, text or "", size, weight=weight)
    lay = PangoCairo.create_layout(cr)
    lay.set_font_description(font_desc(size, weight))
    lay.set_text(text or "", -1)
    lay.set_ellipsize(Pango.EllipsizeMode.NONE)
    lay.set_single_paragraph_mode(True)
    return lay


@lru_cache(maxsize=1024)
def _measure_extents_cached(text: str, size: int, weight: int, _family: str) -> tuple[float, float]:
    rect = make_layout(_measure_context(), text, size, weight).get_pixel_extents()[1]
    return float(rect.width), float(rect.height)


def text_extents(cr: cairo.Context, text: str, size: int, weight: int = 400) -> tuple[float, float]:
    del cr  # measurement uses cached capstan_ui.text or scratch A8 context
    s = text or ""
    if _ct is not None and hasattr(_ct, "text_size"):
        return _ct.text_size(s, int(size), weight=int(weight))
    return _measure_extents_cached(s, int(size), int(weight), _font_family_key())


def clear_text_cache() -> None:
    _font_desc_cached.cache_clear()
    _measure_extents_cached.cache_clear()


def draw_text(
    cr: cairo.Context,
    x: float,
    y: float,
    text: str,
    size: int,
    color: Sequence[float],
    weight: int = 400,
    alpha: float = 1.0,
) -> float:
    lay = make_layout(cr, text, size, weight)
    set_source(cr, color, alpha)
    cr.move_to(x, y)
    PangoCairo.show_layout(cr, lay)
    return float(lay.get_pixel_extents()[1].width)


def fit_no_ellipsis(text: str, width_fn: Callable[[str], float], max_w: float) -> str:
    """Shorten by whole words without ever adding '...' (Capstan typography rule)."""
    if _cs is not None and hasattr(_cs, "shorten_no_ellipsis"):
        return str(_cs.shorten_no_ellipsis(text, width_fn, max_w))
    s = (text or "").strip()
    if not s or max_w <= 0 or width_fn(s) <= max_w:
        return s
    words = s.split()
    while len(words) > 1 and width_fn(" ".join(words)) > max_w:
        words.pop()
    out = " ".join(words)
    if width_fn(out) <= max_w:
        return out
    while len(out) > 1 and width_fn(out) > max_w:
        out = out[:-1]
    return out


def osk_show(visible: bool) -> None:
    """Show/hide capstan-osk on the player; safe no-op on desktop PCs."""
    try:
        from capstan_ui import osk  # type: ignore[import-not-found]
    except Exception:  # noqa: BLE001
        return
    try:
        if visible:
            osk.show()
        else:
            osk.hide()
    except Exception:  # noqa: BLE001
        pass


def open_player_view(view: str = "sound") -> bool:
    """Open one of capstan-player-ui's native DSP/Sound views ('sound', 'eq', 'phase', 'vinyl')."""
    try:
        from gi.repository import Gio, GLib

        bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        bus.call_sync(
            "org.mpris.MediaPlayer2.capstan",
            "/org/mpris/MediaPlayer2",
            "org.capstan.Player",
            "OpenView",
            GLib.Variant("(s)", (str(view or "sound"),)),
            None,
            Gio.DBusCallFlags.NONE,
            1500,
            None,
        )
        return True
    except Exception:  # noqa: BLE001
        return False


def spectrum_module() -> tuple[Any, Any]:
    """Return `(capstan_player_ui.spectrum, capstan_player_ui.spectrum_styles)` if installed."""
    try:
        from capstan_player_ui import spectrum as _sp  # type: ignore[import-not-found]
        from capstan_player_ui import spectrum_styles as _ss  # type: ignore[import-not-found]

        return _sp, _ss
    except Exception:  # noqa: BLE001
        return None, None


def spectrum_available() -> bool:
    sp, _ss = spectrum_module()
    if sp is None:
        return False
    try:
        return bool(sp.available())
    except Exception:  # noqa: BLE001
        return False


def open_streaming_settings() -> bool:
    """Open Capstan Settings directly on the Streaming page over session D-Bus."""
    try:
        from gi.repository import Gio, GLib

        bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        bus.call_sync(
            "org.capstan.Settings",
            "/org/capstan/Settings",
            "org.capstan.Settings",
            "OpenView",
            GLib.Variant("(s)", ("streaming",)),
            None,
            Gio.DBusCallFlags.NONE,
            1500,
            None,
        )
        return True
    except Exception:  # noqa: BLE001
        return False


def request_go_home() -> bool:
    """Ask Capstan Shell to return to Home (hides this window)."""
    try:
        from capstan_shell.home import request_go_home as _go_home  # type: ignore[import-not-found]

        return bool(_go_home())
    except Exception:  # noqa: BLE001
        try:
            from gi.repository import Gio

            bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
            bus.call_sync(
                "org.capstan.Shell",
                "/org/capstan/Shell",
                "org.capstan.Shell",
                "GoHome",
                None,
                None,
                Gio.DBusCallFlags.NONE,
                1500,
                None,
            )
            return True
        except Exception:  # noqa: BLE001
            return False
