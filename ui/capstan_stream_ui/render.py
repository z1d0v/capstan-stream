# SPDX-License-Identifier: MIT
"""Pure-Cairo 720x1280 portrait player renderer for capstan-stream-ui.

Matches capstan-player-ui's exact visual grammar: live Capstan typography (T.body / T.title / T.small),
theme-driven framed vs frameless look, 52 px 4-tab bottom dock, floating rounded mini-player,
full-screen stage player with top-left collapse chevron, and shared home indicator (no legacy W mark).
"""
from __future__ import annotations

import concurrent.futures
import math
import threading
import time
import urllib.request
from collections import OrderedDict
from collections.abc import Callable
from functools import lru_cache
from pathlib import Path
from typing import Any

import cairo
import gi

gi.require_version("GdkPixbuf", "2.0")
from gi.repository import GdkPixbuf, GLib  # noqa: E402

try:
    from capstan_ui import text as _capstan_text  # type: ignore[import-not-found]
except Exception:  # noqa: BLE001
    _capstan_text = None

try:
    from capstan_ui.case import sentence as _sentence_case  # type: ignore[import-not-found]
except Exception:  # noqa: BLE001
    _sentence_case = None

try:
    from capstan_player_ui import tab_icons as _tab_icons  # type: ignore[import-not-found]
except Exception:  # noqa: BLE001
    _tab_icons = None

from .client import ServiceAccount
from .state import BROWSE_SECTIONS, PLAYER_PAGES, QUALITIES, SEARCH_MODES, SERVICES, TABS, HitBox, StreamUIState
from . import theme as _theme
from .theme import (
    Palette,
    current_palette,
    draw_home_indicator,
    draw_round_rect,
    draw_text,
    fit_no_ellipsis,
    home_indicator_y,
    paint_slider_knob,
    paint_theme_icon,
    set_source,
    spectrum_available,
    spectrum_module,
)

_MEASURE_SURF: cairo.ImageSurface | None = None
_MEASURE_CTX: cairo.Context | None = None


def _measure_ctx() -> cairo.Context:
    global _MEASURE_SURF, _MEASURE_CTX
    if _MEASURE_CTX is None:
        _MEASURE_SURF = cairo.ImageSurface(cairo.FORMAT_A8, 8, 8)
        _MEASURE_CTX = cairo.Context(_MEASURE_SURF)
    return _MEASURE_CTX


@lru_cache(maxsize=1024)
def _measure_text_fallback(text: str, size: int, weight: int) -> tuple[float, float]:
    """Bounded Pango measurement cache used when running standalone without capstan_ui."""
    return _theme.text_extents(_measure_ctx(), text, size, weight)


def measure_text(text: str, size: int, weight: int = 400) -> tuple[float, float]:
    """Cached Pango logical extents `(width, height)`, delegating to `capstan_ui.text` when present."""
    s = text or ""
    sz, wt = int(size), int(weight)
    if _capstan_text is not None and hasattr(_capstan_text, "text_size"):
        return _capstan_text.text_size(s, sz, weight=wt)
    return _measure_text_fallback(s, sz, wt)


def text_extents(cr: cairo.Context, text: str, size: int, weight: int = 400) -> tuple[float, float]:
    del cr
    return measure_text(text, size, weight)


@lru_cache(maxsize=512)
def _fit_text_cached(text: str, size: int, max_w_tenths: int, weight: int, _family: str) -> str:
    return fit_no_ellipsis(text, lambda s: measure_text(s, size, weight)[0], max_w_tenths / 10.0)


def fit_text(text: str, size: int, max_w: float, weight: int = 400) -> str:
    """Cached whole-word fitting without ellipsis."""
    fam = str(getattr(_capstan_text, "FONT_FAMILY", "sans-serif")) if _capstan_text is not None else "sans-serif"
    return _fit_text_cached(text or "", int(size), max(0, int(round(max_w * 10.0))), int(weight), fam)


def clear_text_cache() -> None:
    """Drop cached text measurements and fitted labels (e.g. after a live theme/font switch)."""
    _measure_text_fallback.cache_clear()
    _fit_text_cached.cache_clear()
    _theme.clear_text_cache()

W = 720.0
H = 1280.0
LEFT = 42.0
RIGHT = W - 42.0
INNER_W = RIGHT - LEFT
DOCK_ICON = 52.0
DOCK_H = 148.0
DOCK_Y = H - DOCK_H
MINI_H = 128.0
EDGE_BAND = 28.0
OSK_H = 416.0
STATUS_CLEAR_Y = 72.0  # clean breathing room below Capstan's 56 px status bar
PLAYER_ROW_Y = 104.0   # matches capstan_player_ui.layout.ROW_Y (TITLE_Y 38 + PAGE_CONTENT_DY 66)
PREV_X = 210.0
PLAY_X = 360.0
NEXT_X = 510.0
PLAY_R = 46.0


def _header_y(pal: Palette) -> float:
    """Top Y for page titles, guaranteed clear of the 56 px status bar on fullscreen."""
    return max(float(pal.title_y), STATUS_CLEAR_Y)


def dock_metrics(pal: Palette | None = None) -> tuple[float, float, float, float]:
    """Return `(dock_y, dock_h, pad_top, label_h)` matching capstan-player-ui's dock geometry."""
    p = pal or current_palette()
    label_h = max(float(measure_text("Player", p.body_size, 600)[1]), float(p.body_size))
    pad_bottom = float(p.space_l) + (H - home_indicator_y())
    pad_top = float(round((pad_bottom - float(p.space_s)) * 0.6))
    ink_h = DOCK_ICON + float(p.space_s) + label_h
    visual_h = float(p.border_thin) + pad_top + ink_h + pad_bottom
    dock_y = H - visual_h
    return dock_y, visual_h, pad_top, label_h


def player_full_screen(st: StreamUIState, pal: Palette | None = None) -> bool:
    """True when the active Player runs full-screen without the bottom dock (matching capstan-player-ui).

    When nothing is playing yet, keep the bottom dock visible so Library / Search are immediately reachable.
    """
    p = pal or current_palette()
    active = bool((st.status or {}).get("active"))
    return st.tab == "player" and not st.queue_open and not p.player_navbar and active


def dock_visible(st: StreamUIState, pal: Palette | None = None) -> bool:
    return not player_full_screen(st, pal)


def mini_metrics(pal: Palette | None = None) -> tuple[float, float, float, float]:
    """Return `(x, y, w, h)` of the floating mini-player matching capstan-player-ui."""
    p = pal or current_palette()
    dock_y, _dh, _pt, _lh = dock_metrics(p)
    inset = 10.0 if p.frames else 14.0
    title_h = max(float(measure_text("Ag", p.title_size, 600)[1]), float(p.title_size))
    body_h = max(float(measure_text("Ag", p.body_size, 400)[1]), float(p.body_size))
    mh = float(max(132, int(round(inset + 6.0 + title_h + 8.0 + body_h + 18.0 + 24.0))))
    gap = float(p.mini_margin) if p.mini_margin > 0 else 16.0
    if p.mini_margin > 0:
        return (float(p.mini_margin), dock_y - gap - mh, W - 2.0 * float(p.mini_margin), mh)
    return (LEFT, dock_y - gap - mh, INNER_W, mh)


def player_stack_metrics(st: StreamUIState, pal: Palette | None = None) -> dict[str, float]:
    """Compute Player tab vertical stack matching capstan-player-ui's stage layout."""
    p = pal or current_palette()
    dock_y, _dh, _pt, _lh = dock_metrics(p)
    full = player_full_screen(st, p)
    bottom = min(H - EDGE_BAND, home_indicator_y() - float(p.space_s)) if full else dock_y
    body_h = max(float(measure_text("Ag", p.body_size, 400)[1]), float(p.body_size))
    title_h = max(float(measure_text("Ag", p.stage_title_size, p.content_weight)[1]), float(p.stage_title_size))
    strip_h = max(36.0, body_h + 10.0)
    strip_top = bottom - 6.0 - strip_h
    transport_y = strip_top - (PLAY_R + float(p.space_m))
    seek_y = transport_y - 96.0
    time_y = seek_y + 18.0
    dots_y = seek_y - 44.0
    text_block_h = title_h + 6.0 + body_h + 4.0 + body_h
    fmt_y = PLAYER_ROW_Y if full else (_header_y(p) + 54.0)
    fmt_h = max(32.0, body_h + 8.0)
    cover_top = fmt_y + fmt_h + float(p.space_m) + 4.0
    gap = float(p.space_m)
    cover_avail = max(180.0, dots_y - 22.0 - gap - text_block_h - gap - cover_top)
    cover_size = min(INNER_W, cover_avail)
    cover_y = cover_top + max(0.0, (cover_avail - cover_size) / 2.0)
    text_y = cover_y + cover_size + gap + 4.0
    return {
        "bottom": bottom,
        "strip_top": strip_top,
        "transport_y": transport_y,
        "seek_y": seek_y,
        "time_y": time_y,
        "dots_y": dots_y,
        "text_y": text_y,
        "title_h": title_h,
        "body_h": body_h,
        "fmt_y": fmt_y,
        "fmt_h": fmt_h,
        "cover_y": cover_y,
        "cover_size": cover_size,
    }


def seek_hit_rect(st: StreamUIState, pal: Palette | None = None) -> tuple[float, float, float, float]:
    m = player_stack_metrics(st, pal)
    return (LEFT - 20.0, m["seek_y"] - 26.0, INNER_W + 40.0, 52.0)


def cover_box_rect(st: StreamUIState, pal: Palette | None = None) -> tuple[float, float, float, float]:
    m = player_stack_metrics(st, pal)
    sz = m["cover_size"]
    return ((W - sz) / 2.0, m["cover_y"], sz, sz)

_COVER_CACHE: dict[tuple[str, int, int], cairo.ImageSurface | None] = {}
_COVER_GLOW_CACHE: dict[tuple[str, int], tuple[float, float, float] | None] = {}
_THUMB_CACHE: OrderedDict[str, cairo.ImageSurface] = OrderedDict()
_THUMB_FAIL_UNTIL: dict[str, float] = {}
_THUMB_INFLIGHT: set[str] = set()
_THUMB_LOCK = threading.Lock()
_THUMB_POOL: concurrent.futures.ThreadPoolExecutor | None = None
_THUMB_MAX = 48
_THUMB_POOL_WORKERS = 4
_THUMB_FAIL_TTL_S = 15.0
PULL_REFRESH_PX = 90.0
GRID_COLS = 2
GRID_GAP = 24.0
GRID_COVER = (INNER_W - GRID_GAP) / GRID_COLS  # 306 px square covers matching capstan-player-ui


def _cover_glow_color(path: str, surf: cairo.ImageSurface | None) -> tuple[float, float, float] | None:
    """Sample a muted ambient glow RGB from a loaded cover surface (cached per file+mtime)."""
    if surf is None or not path:
        return None
    try:
        mtime = int(Path(path).stat().st_mtime_ns)
    except OSError:
        mtime = 0
    key = (path, mtime)
    if key in _COVER_GLOW_CACHE:
        return _COVER_GLOW_CACHE[key]
    if len(_COVER_GLOW_CACHE) > 8:
        _COVER_GLOW_CACHE.clear()
    try:
        w, h = surf.get_width(), surf.get_height()
        stride = surf.get_stride()
        data = surf.get_data()
        step_x = max(1, w // 12)
        step_y = max(1, h // 12)
        r_sum = g_sum = b_sum = w_sum = 0.0
        for yy in range(step_y // 2, h, step_y):
            row = yy * stride
            for xx in range(step_x // 2, w, step_x):
                off = row + xx * 4
                b = data[off] / 255.0
                g = data[off + 1] / 255.0
                r = data[off + 2] / 255.0
                mx = max(r, g, b)
                mn = min(r, g, b)
                sat = (mx - mn) / mx if mx > 0.05 else 0.0
                wt = 0.25 + sat * 1.5
                r_sum += r * wt
                g_sum += g * wt
                b_sum += b * wt
                w_sum += wt
        if w_sum <= 0.0:
            _COVER_GLOW_CACHE[key] = None
            return None
        col = (min(1.0, r_sum / w_sum), min(1.0, g_sum / w_sum), min(1.0, b_sum / w_sum))
        # Avoid invisible pure-black glow; keep subtle luminance floor.
        if max(col) < 0.14:
            col = None
        _COVER_GLOW_CACHE[key] = col
        return col
    except Exception:  # noqa: BLE001
        _COVER_GLOW_CACHE[key] = None
        return None


def _paint_cover_glow(cr: cairo.Context, bx: float, by: float, box_size: float, col: tuple[float, float, float] | None, pal: Palette) -> None:
    """Soft radial ambient cover glow behind the album art (kept clear of header, matching capstan-player-ui)."""
    if col is None:
        return
    cx = bx + box_size / 2.0
    cy = by + box_size / 2.0
    r_inner = box_size * 0.25
    r_outer = box_size * 0.92
    cr.save()
    top_clip = float(pal.title_y) + 44.0
    cr.rectangle(0.0, top_clip, W, H - top_clip)
    cr.clip()
    pat = cairo.RadialGradient(cx, cy, r_inner, cx, cy, r_outer)
    pat.add_color_stop_rgba(0.0, col[0], col[1], col[2], 0.22)
    pat.add_color_stop_rgba(0.55, col[0], col[1], col[2], 0.10)
    pat.add_color_stop_rgba(1.0, col[0], col[1], col[2], 0.0)
    cr.set_source(pat)
    cr.paint()
    cr.restore()


def _draw_cover_placeholder_emblem(cr: cairo.Context, cx: float, cy: float, size: float, color: tuple[float, float, float]) -> None:
    """Minimal vector music emblem for covers without artwork yet."""
    s = max(24.0, size * 0.24)
    cr.save()
    set_source(cr, color, 0.45)
    cr.set_line_width(max(2.0, s / 16.0))
    cr.set_line_cap(cairo.LINE_CAP_ROUND)
    cr.set_line_join(cairo.LINE_JOIN_ROUND)
    # Minimal double-beamed note mark
    x1, x2 = cx - s * 0.28, cx + s * 0.28
    y_bot = cy + s * 0.28
    y_top1 = cy - s * 0.26
    y_top2 = cy - s * 0.36
    cr.move_to(x1, y_bot)
    cr.line_to(x1, y_top1)
    cr.line_to(x2, y_top2)
    cr.line_to(x2, y_bot - s * 0.08)
    cr.stroke()
    r = max(4.0, s * 0.14)
    cr.arc(x1 - r * 0.7, y_bot, r, 0.0, 2.0 * math.pi)
    cr.fill()
    cr.arc(x2 - r * 0.7, y_bot - s * 0.08, r, 0.0, 2.0 * math.pi)
    cr.fill()
    cr.restore()


def _draw_bottom_fade(cr: cairo.Context, bottom_y: float, pal: Palette, height: float = 28.0) -> None:
    """Soft gradient fade above the mini-player / dock so scrolling rows never hard-clip."""
    if bottom_y <= height:
        return
    cr.save()
    pat = cairo.LinearGradient(0.0, bottom_y - height, 0.0, bottom_y)
    pat.add_color_stop_rgba(0.0, pal.bg[0], pal.bg[1], pal.bg[2], 0.0)
    pat.add_color_stop_rgba(1.0, pal.bg[0], pal.bg[1], pal.bg[2], 1.0)
    cr.rectangle(0.0, bottom_y - height, W, height)
    cr.set_source(pat)
    cr.fill()
    cr.restore()


def _get_thumb_pool() -> concurrent.futures.ThreadPoolExecutor:
    global _THUMB_POOL
    with _THUMB_LOCK:
        if _THUMB_POOL is None:
            _THUMB_POOL = concurrent.futures.ThreadPoolExecutor(
                max_workers=_THUMB_POOL_WORKERS,
                thread_name_prefix="capstan-stream-thumb",
            )
        return _THUMB_POOL


def _record_thumb_failure(key: str, now: float) -> None:
    """Remember a transient thumbnail fetch failure briefly (never permanently)."""
    _THUMB_FAIL_UNTIL[key] = now + _THUMB_FAIL_TTL_S
    if len(_THUMB_FAIL_UNTIL) > _THUMB_MAX * 2:
        expired = [k for k, exp in _THUMB_FAIL_UNTIL.items() if exp <= now]
        for k in expired:
            _THUMB_FAIL_UNTIL.pop(k, None)
        while len(_THUMB_FAIL_UNTIL) > _THUMB_MAX * 2:
            _THUMB_FAIL_UNTIL.pop(next(iter(_THUMB_FAIL_UNTIL)))


def _fmt_time(sec: float | int | None) -> str:
    n = max(0, int(sec or 0))
    m, s = divmod(n, 60)
    return f"{m}:{s:02d}"


def _khz_label(rate: int) -> str:
    khz = rate / 1000.0
    if abs(khz - round(khz)) < 1e-9:
        return f"{int(round(khz))} kHz"
    return f"{khz:.1f} kHz"


def _is_hires_tag(qtag: str) -> bool:
    u = (qtag or "").upper()
    return "HI_RES" in u or "HIRES" in u


def _pixbuf_to_surface(pb: GdkPixbuf.Pixbuf) -> cairo.ImageSurface:
    w, h = pb.get_width(), pb.get_height()
    surf = cairo.ImageSurface(cairo.FORMAT_ARGB32, w, h)
    blitted = False
    # Never invoke Gdk/Gtk functions off the GTK main thread.
    if threading.current_thread() is threading.main_thread():
        try:
            gi.require_version("Gdk", "3.0")
            from gi.repository import Gdk

            if hasattr(Gdk, "cairo_set_source_pixbuf"):
                cr_tmp = cairo.Context(surf)
                Gdk.cairo_set_source_pixbuf(cr_tmp, pb, 0, 0)
                cr_tmp.paint()
                blitted = True
        except Exception:  # noqa: BLE001
            blitted = False
    if not blitted:
        has_alpha = pb.get_has_alpha()
        stride, nc = pb.get_rowstride(), pb.get_n_channels()
        pixels = pb.get_pixels()
        dst = surf.get_data()
        dstride = surf.get_stride()
        for y in range(h):
            row_s = y * stride
            row_d = y * dstride
            for x in range(w):
                si = row_s + x * nc
                di = row_d + x * 4
                r, g, b = pixels[si], pixels[si + 1], pixels[si + 2]
                a = pixels[si + 3] if has_alpha else 255
                dst[di] = (b * a) // 255
                dst[di + 1] = (g * a) // 255
                dst[di + 2] = (r * a) // 255
                dst[di + 3] = a
        surf.mark_dirty()
    return surf


def _decode_thumb_pixbuf(url: str, size: int) -> GdkPixbuf.Pixbuf | None:
    """Download and decode a thumbnail into a GdkPixbuf on a worker thread (no Gdk/Gtk calls)."""
    req = urllib.request.Request(url, headers={"User-Agent": "capstan-stream/0.8"})
    with urllib.request.urlopen(req, timeout=4.0) as resp:  # noqa: S310
        data = resp.read(2 * 1024 * 1024)
    if not data:
        return None
    loader = GdkPixbuf.PixbufLoader()
    loader.set_size(size, size)
    loader.write(data)
    loader.close()
    return loader.get_pixbuf()


def _load_cover_surface(path: str, size: int) -> cairo.ImageSurface | None:
    if not path or not Path(path).is_file():
        return None
    try:
        mtime = int(Path(path).stat().st_mtime_ns)
    except OSError:
        return None
    key = (path, mtime, size)
    if key in _COVER_CACHE:
        return _COVER_CACHE[key]
    if len(_COVER_CACHE) > 4:
        _COVER_CACHE.clear()
    try:
        pb = GdkPixbuf.Pixbuf.new_from_file_at_scale(path, size, size, False)
        surf = _pixbuf_to_surface(pb)
        _COVER_CACHE[key] = surf
        return surf
    except Exception:  # noqa: BLE001
        _COVER_CACHE[key] = None
        return None


def _get_thumb(
    url: str | None,
    size: int,
    st: StreamUIState,
    *,
    clock: Callable[[], float] = time.monotonic,
) -> cairo.ImageSurface | None:
    """Non-blocking cached remote album thumbnail (never stalls Cairo draw or calls Gdk off-thread)."""
    u = (url or "").strip()
    if not u or not (u.startswith("https://") or u.startswith("http://")):
        return None
    key = f"{size}:{u}"
    now = clock()
    with _THUMB_LOCK:
        if key in _THUMB_CACHE:
            _THUMB_CACHE.move_to_end(key)
            return _THUMB_CACHE[key]
        fail_until = _THUMB_FAIL_UNTIL.get(key)
        if fail_until is not None:
            if now < fail_until:
                return None
            _THUMB_FAIL_UNTIL.pop(key, None)
        if key in _THUMB_INFLIGHT:
            return None
        if st.spawn is not None:
            return None
        _THUMB_INFLIGHT.add(key)

    def fetch() -> None:
        pb: GdkPixbuf.Pixbuf | None = None
        try:
            pb = _decode_thumb_pixbuf(u, size)
        except Exception:  # noqa: BLE001
            pb = None

        if pb is None:
            with _THUMB_LOCK:
                _THUMB_INFLIGHT.discard(key)
                _record_thumb_failure(key, clock())
            return

        def finish_on_main(decoded: GdkPixbuf.Pixbuf = pb) -> bool:
            surf: cairo.ImageSurface | None = None
            try:
                surf = _pixbuf_to_surface(decoded)
            except Exception:  # noqa: BLE001
                surf = None
            with _THUMB_LOCK:
                _THUMB_INFLIGHT.discard(key)
                if surf is not None:
                    _THUMB_FAIL_UNTIL.pop(key, None)
                    while len(_THUMB_CACHE) >= _THUMB_MAX:
                        _THUMB_CACHE.popitem(last=False)
                    _THUMB_CACHE[key] = surf
                else:
                    _record_thumb_failure(key, clock())
            if surf is not None:
                st._notify()  # noqa: SLF001
            return False

        idle = st.idle_add if st.idle_add is not None else GLib.idle_add
        idle(finish_on_main)

    _get_thumb_pool().submit(fetch)
    return None


def _draw_pill(
    cr: cairo.Context,
    x: float,
    y: float,
    label: str,
    size: int,
    pal: Palette,
    *,
    active: bool = True,
    pad_x: float = 14.0,
    pad_y: float = 7.0,
) -> tuple[float, float]:
    tw, th = text_extents(cr, label, size, 600 if active else 400)
    pw = tw + pad_x * 2.0
    ph = max(36.0, th + pad_y * 2.0)
    draw_round_rect(cr, x + 0.5, y + 0.5, pw - 1.0, ph - 1.0, max(6.0, pal.radius_small / 2.0))
    set_source(cr, pal.gold if active else pal.border)
    cr.set_line_width(pal.border_thin)
    cr.stroke()
    draw_text(
        cr,
        x + pad_x,
        y + (ph - th) / 2.0,
        label,
        size,
        pal.gold_text if active else pal.muted,
        weight=600 if active else 400,
    )
    return pw, ph


_PULSE_ALPHAS = (1.0, 0.78, 0.52, 0.34, 0.52, 0.78)


def _draw_panel_frame(cr: cairo.Context, st: StreamUIState, pal: Palette) -> None:
    if not pal.frames:
        return
    dock_y, _dh, _pt, _lh = dock_metrics(pal)
    bot = (dock_y - pal.margin) if dock_visible(st, pal) else (H - pal.margin)
    px = pal.margin
    py = pal.margin
    pw = W - 2.0 * pal.margin
    ph = max(100.0, bot - py)
    draw_round_rect(cr, px + 1.0, py + 1.0, pw - 2.0, ph - 2.0, pal.radius)
    set_source(cr, pal.tile)
    cr.fill_preserve()
    set_source(cr, pal.border)
    cr.set_line_width(pal.border_thin)
    cr.stroke()


def _draw_player_down(cr: cairo.Context, st: StreamUIState, pal: Palette, cy: float | None = None) -> None:
    """Top-left collapse chevron (aligned cleanly below status bar on PLAYER_ROW_Y)."""
    s = 28.0
    if cy is None:
        cy = PLAYER_ROW_Y + 18.0
    cx = LEFT + s / 2.0
    cr.save()
    cr.new_path()
    set_source(cr, pal.fg)
    cr.set_line_width(max(2.0, s / 12.0))
    cr.set_line_cap(cairo.LINE_CAP_ROUND)
    cr.set_line_join(cairo.LINE_JOIN_ROUND)
    cr.move_to(cx - s / 2.0, cy - s / 5.0)
    cr.line_to(cx, cy + s / 5.0)
    cr.line_to(cx + s / 2.0, cy - s / 5.0)
    cr.stroke()
    cr.restore()
    st.hits.append(HitBox("player:collapse", LEFT - 20.0, cy - 36.0, 96.0, 72.0))


def _draw_player_queue_btn(cr: cairo.Context, st: StreamUIState, pal: Palette, cy: float) -> None:
    """Subtle top-right queue list icon balanced symmetrically opposite the collapse chevron."""
    s = st.status or {}
    if not (s.get("active") and int(s.get("queue_len") or 0) > 0):
        return
    cx = RIGHT - 16.0
    cr.save()
    set_source(cr, pal.muted)
    cr.set_line_width(2.2)
    cr.set_line_cap(cairo.LINE_CAP_ROUND)
    for dy, w in ((-8.0, 22.0), (0.0, 22.0), (8.0, 15.0)):
        cr.move_to(cx - 11.0, cy + dy)
        cr.line_to(cx - 11.0 + w, cy + dy)
    cr.stroke()
    cr.restore()
    st.hits.append(HitBox("queue:open", RIGHT - 64.0, cy - 36.0, 84.0, 72.0))


def _draw_pulse_dot(cr: cairo.Context, st: StreamUIState, cx: float, cy: float, pal: Palette) -> None:
    if not (hasattr(st, "is_activity_pending") and st.is_activity_pending()):
        return
    alpha = _PULSE_ALPHAS[int(getattr(st, "pulse_phase", 0)) % len(_PULSE_ALPHAS)]
    cr.save()
    cr.new_path()
    set_source(cr, pal.gold, alpha)
    cr.arc(cx, cy, 5.5, 0.0, 2.0 * math.pi)
    cr.fill()
    cr.restore()


def _draw_header(cr: cairo.Context, st: StreamUIState, title: str, pal: Palette, badge: str = "") -> None:
    _draw_panel_frame(cr, st, pal)
    title_y = _header_y(pal)
    bsz = max(16, int(pal.small_size))
    badge_w = (text_extents(cr, badge, bsz, 600)[0] + 28.0) if badge else 0.0
    max_title_w = INNER_W - (badge_w + 20.0 if badge else 24.0)
    if title:
        display_title = str(_sentence_case(title)) if (_sentence_case is not None and title.islower()) else title
        shown = fit_no_ellipsis(
            display_title, lambda s: text_extents(cr, s, pal.title_size, pal.title_weight)[0], max_title_w
        )
        draw_text(cr, LEFT, title_y, shown, pal.title_size, pal.fg, weight=pal.title_weight)
        tw, th = text_extents(cr, shown, pal.title_size, pal.title_weight)
        _draw_pulse_dot(cr, st, LEFT + tw + 16.0, title_y + th * 0.55, pal)
    if badge:
        _draw_pill(cr, RIGHT - badge_w, title_y, badge, bsz, pal, active=True, pad_x=14.0, pad_y=6.0)


def _dock_label(tab: str) -> str:
    """Match capstan-player-ui's dock label casing ('Player', 'Sound', 'Search', 'Library')."""
    if _sentence_case is not None:
        return str(_sentence_case(tab))
    return tab.capitalize()


def _draw_dock(cr: cairo.Context, st: StreamUIState, pal: Palette) -> None:
    if not dock_visible(st, pal):
        return
    dock_y, dock_h, pad_top, _label_h = dock_metrics(pal)
    set_source(cr, pal.bg)
    cr.rectangle(0.0, dock_y, W, dock_h)
    cr.fill()
    set_source(cr, pal.border)
    cr.set_line_width(pal.border_thin)
    cr.move_to(0.0, dock_y + 0.5)
    cr.line_to(W, dock_y + 0.5)
    cr.stroke()

    col_w = W / len(TABS)
    ink_top = dock_y + float(pal.border_thin) + pad_top
    hit_h = max(48.0, min(H - EDGE_BAND, H) - dock_y)
    for i, tab in enumerate(TABS):
        x = i * col_w
        cx = x + col_w / 2.0
        active = st.tab == tab
        label = _dock_label(tab)
        weight = 600 if active else 400
        tw, th = text_extents(cr, label, pal.body_size, weight)
        if _tab_icons is not None:
            _tab_icons.paint(cr, tab, cx, ink_top + DOCK_ICON / 2.0, DOCK_ICON, pal.gold if active else pal.muted)
            label_y = ink_top + DOCK_ICON + float(pal.space_s)
        else:
            label_y = ink_top + (DOCK_ICON + float(pal.space_s) - th) / 2.0
        draw_text(
            cr,
            cx - tw / 2.0,
            label_y,
            label,
            pal.body_size,
            pal.gold_text if active else pal.muted,
            weight=weight,
        )
        st.hits.append(HitBox(f"tab:{tab}", x, dock_y, col_w, hit_h))


def _mini_visible(st: StreamUIState) -> bool:
    return (
        st.tab != "player"
        and bool((st.status or {}).get("active"))
        and not (st.tab == "search" and st.search_focused)
    )


def _content_bottom(st: StreamUIState, pal: Palette | None = None) -> float:
    p = pal or current_palette()
    dock_y, _dh, _pt, _lh = dock_metrics(p)
    if st.tab == "search" and st.search_focused:
        return min(dock_y, H - OSK_H) - 8.0
    if _mini_visible(st):
        _mx, my, _mw, _mh = mini_metrics(p)
        gap = float(p.mini_margin) if p.mini_margin > 0 else 16.0
        return my - gap
    return dock_y - 8.0


def _draw_mini_player(cr: cairo.Context, st: StreamUIState, pal: Palette) -> None:
    if not _mini_visible(st):
        return
    s = st.status or {}
    mx, my, mw, mh = mini_metrics(pal)
    inset = 10.0 if pal.frames else 14.0
    cover_r = min(12.0, pal.radius_small)
    bar_r = cover_r + inset

    if pal.frames:
        set_source(cr, pal.tile)
        cr.rectangle(mx + 0.5, my + 0.5, mw - 1.0, mh - 1.0)
        cr.fill_preserve()
        set_source(cr, pal.border)
        cr.set_line_width(pal.border_thin)
        cr.stroke()
    else:
        draw_round_rect(cr, mx, my, mw, mh, bar_r)
        set_source(cr, pal.group_fill)
        cr.fill()

    # Concentric square cover thumbnail (matches capstan-player-ui's _mini_player)
    art_s = max(48.0, mh - inset * 2.0)
    tx = mx + inset
    ty = my + inset
    surf = _load_cover_surface(str(s.get("cover_path") or ""), int(round(art_s)))
    if surf is not None:
        cr.save()
        if pal.frames:
            cr.rectangle(tx, ty, art_s, art_s)
        else:
            draw_round_rect(cr, tx, ty, art_s, art_s, cover_r)
        cr.clip()
        cr.set_source_surface(surf, tx, ty)
        cr.paint()
        cr.restore()
    else:
        draw_round_rect(cr, tx, ty, art_s, art_s, 0.0 if pal.frames else cover_r)
        set_source(cr, pal.bar)
        cr.fill()

    # Title + Artist/Service + 2 px progress bar + T.body time + aligned Play/Pause button
    text_x = tx + art_s + 16.0
    icon_x = (mx + mw - inset - 14.0) if not pal.frames else (mx + mw - 40.0)
    btn_hit_w = 88.0
    ref_w = text_extents(cr, "9:08", pal.body_size, 400)[0]
    btn_x = (icon_x - 18.0) - ref_w / 2.0
    max_title_w = max(80.0, icon_x - text_x - 20.0)
    max_sub_w = max(80.0, min(max_title_w, btn_x - 28.0 - text_x))

    title = fit_no_ellipsis(
        str(s.get("title") or s.get("track_id") or "streaming"),
        lambda t: text_extents(cr, t, pal.title_size, 600)[0],
        max_title_w,
    )
    _, title_h = text_extents(cr, title, pal.title_size, 600)
    draw_text(cr, text_x, my + inset + 6.0, title, pal.title_size, pal.fg, weight=600)

    svc = str(s.get("service_label") or "").strip()
    artist = str(s.get("artist") or "").strip()
    sub_raw = f"{artist}  ·  {svc}" if (artist and svc) else (artist or svc)
    sub = fit_no_ellipsis(sub_raw, lambda t: text_extents(cr, t, pal.body_size, 400)[0], max_sub_w)
    if sub:
        draw_text(cr, text_x, my + inset + 6.0 + title_h + 6.0, sub, pal.body_size, pal.muted)

    dur = float(s.get("duration_s") or 0.0)
    el = float(s.get("elapsed_s") or 0.0)
    tm = f"{_fmt_time(el)} / {_fmt_time(dur)}"
    tw, th = text_extents(cr, tm, pal.body_size, 400)
    bar_w = max(40.0, icon_x - text_x - tw - 28.0)
    by = my + mh - 22.0
    set_source(cr, pal.bar)
    cr.rectangle(text_x, by, bar_w, 2.0)
    cr.fill()
    if dur > 0.0:
        pct = max(0.0, min(1.0, el / dur))
        set_source(cr, pal.gold)
        cr.rectangle(text_x, by, max(1.0, bar_w * pct), 2.0)
        cr.fill()
    draw_text(cr, text_x + bar_w + 12.0, by - th * 0.52, tm, pal.body_size, pal.muted)

    # Play / Pause button vertically centered on the bar (matching capstan-player-ui)
    is_playing = s.get("state") in ("playing", "buffering")
    name = "pause" if is_playing else "play"
    cy = my + mh / 2.0
    if not paint_theme_icon(cr, name, btn_x, cy, 28.0, pal.gold, fit="ink", nudge=(0.08 if name == "play" else 0.0)):
        set_source(cr, pal.gold)
        if is_playing:
            cr.rectangle(btn_x - 9.0, cy - 12.0, 6.0, 24.0)
            cr.rectangle(btn_x + 3.0, cy - 12.0, 6.0, 24.0)
            cr.fill()
        else:
            cr.move_to(btn_x - 8.0, cy - 13.0)
            cr.line_to(btn_x + 13.0, cy)
            cr.line_to(btn_x - 8.0, cy + 13.0)
            cr.close_path()
            cr.fill()

    st.hits.append(HitBox("mini:open", mx, my, max(1.0, mw - btn_hit_w), mh))
    st.hits.append(HitBox("mini:playpause", mx + mw - btn_hit_w, my, btn_hit_w + 16.0, mh))


def _draw_transport_icons(cr: cairo.Context, st: StreamUIState, pal: Palette, cy: float) -> None:
    is_playing = st.status.get("state") in ("playing", "buffering")
    active = bool(st.status.get("active"))
    name = "pause" if is_playing else "play"

    if pal.transport_circle:
        # Match capstan-player-ui's bare crisp symbols (_transport_circle)
        col = pal.fg if active else pal.muted
        if st.status.get("state") == "buffering":
            alpha = _PULSE_ALPHAS[int(getattr(st, "pulse_phase", 0)) % len(_PULSE_ALPHAS)]
            cr.save()
            cr.new_path()
            set_source(cr, pal.gold, alpha * 0.65)
            cr.set_line_width(2.5)
            cr.arc(PLAY_X, cy, PLAY_R, 0.0, 2.0 * math.pi)
            cr.stroke()
            cr.restore()
        if not paint_theme_icon(cr, "previous", PREV_X, cy, 34.0, col, fit="ink"):
            set_source(cr, col)
            cr.rectangle(PREV_X - 15.0, cy - 13.0, 4.0, 26.0)
            cr.fill()
            cr.move_to(PREV_X + 13.0, cy - 13.0)
            cr.line_to(PREV_X - 9.0, cy)
            cr.line_to(PREV_X + 13.0, cy + 13.0)
            cr.close_path()
            cr.fill()
        if not paint_theme_icon(cr, "next", NEXT_X, cy, 34.0, col, fit="ink"):
            set_source(cr, col)
            cr.rectangle(NEXT_X + 11.0, cy - 13.0, 4.0, 26.0)
            cr.fill()
            cr.move_to(NEXT_X - 13.0, cy - 13.0)
            cr.line_to(NEXT_X + 9.0, cy)
            cr.line_to(NEXT_X - 13.0, cy + 13.0)
            cr.close_path()
            cr.fill()
        if not paint_theme_icon(cr, name, PLAY_X, cy, PLAY_R, col, fit="ink", nudge=(0.08 if name == "play" else 0.0)):
            set_source(cr, col)
            if is_playing:
                cr.rectangle(PLAY_X - 12.0, cy - 16.0, 8.0, 32.0)
                cr.rectangle(PLAY_X + 4.0, cy - 16.0, 8.0, 32.0)
                cr.fill()
            else:
                cr.move_to(PLAY_X - 10.0, cy - 17.0)
                cr.line_to(PLAY_X + 18.0, cy)
                cr.line_to(PLAY_X - 10.0, cy + 17.0)
                cr.close_path()
                cr.fill()
    else:
        # Framed theme look: gold ring play button
        cr.new_sub_path()
        cr.arc(PLAY_X, cy, PLAY_R, 0, 2 * math.pi)
        set_source(cr, pal.gold if active else pal.border)
        cr.set_line_width(2.0)
        cr.stroke()
        set_source(cr, pal.gold if active else pal.muted)
        if is_playing:
            cr.rectangle(PLAY_X - 12.0, cy - 16.0, 8.0, 32.0)
            cr.rectangle(PLAY_X + 4.0, cy - 16.0, 8.0, 32.0)
            cr.fill()
        else:
            cr.move_to(PLAY_X - 10.0, cy - 17.0)
            cr.line_to(PLAY_X + 18.0, cy)
            cr.line_to(PLAY_X - 10.0, cy + 17.0)
            cr.close_path()
            cr.fill()

        col = pal.fg if active else pal.muted
        set_source(cr, col)
        cr.rectangle(PREV_X - 15.0, cy - 13.0, 4.0, 26.0)
        cr.fill()
        cr.move_to(PREV_X + 13.0, cy - 13.0)
        cr.line_to(PREV_X - 9.0, cy)
        cr.line_to(PREV_X + 13.0, cy + 13.0)
        cr.close_path()
        cr.fill()

        cr.rectangle(NEXT_X + 11.0, cy - 13.0, 4.0, 26.0)
        cr.fill()
        cr.move_to(NEXT_X - 13.0, cy - 13.0)
        cr.line_to(NEXT_X + 9.0, cy)
        cr.line_to(NEXT_X - 13.0, cy + 13.0)
        cr.close_path()
        cr.fill()

    st.hits.append(HitBox("playpause", PLAY_X - PLAY_R - 8.0, cy - PLAY_R - 8.0, (PLAY_R + 8.0) * 2.0, (PLAY_R + 8.0) * 2.0))
    st.hits.append(HitBox("prev", PREV_X - 46.0, cy - 46.0, 92.0, 92.0))
    st.hits.append(HitBox("next", NEXT_X - 46.0, cy - 46.0, 92.0, 92.0))


def _draw_note_banner(cr: cairo.Context, note: str, y: float, pal: Palette) -> float:
    """Draw a status/error note banner at y and return the reserved list top_y below it."""
    if not note:
        return y
    shown = fit_no_ellipsis(note, lambda s: text_extents(cr, s, pal.body_size, 400)[0], INNER_W)
    _, th = text_extents(cr, shown, pal.body_size, 400)
    draw_text(cr, LEFT, y + 4.0, shown, pal.body_size, pal.gold_text if "HTTP" in note or "failed" in note else pal.muted)
    return y + max(42.0, th + 16.0)


def _queue_service_badge(st: StreamUIState) -> str:
    """Active queue's service badge (from get_queue, queue track, or active status — never the browsed tab)."""
    if st.queue_service:
        return st.queue_service.upper()
    if st.queue_tracks:
        tsvc = str(st.queue_tracks[0].get("service") or "").strip()
        if tsvc:
            return tsvc.upper()
    s = st.status or {}
    if s.get("active"):
        lbl = str(s.get("service_label") or s.get("service") or "").strip()
        if lbl:
            return lbl.upper()
    return ""


def _draw_queue_view(cr: cairo.Context, st: StreamUIState, pal: Palette) -> None:
    dock_y, _dh, _pt, _lh = dock_metrics(pal)
    _draw_header(cr, st, "queue", pal, badge=_queue_service_badge(st))
    sub_y = _header_y(pal) + 58.0
    draw_text(cr, LEFT, sub_y, "← Player", pal.body_size, pal.gold_text)
    st.hits.append(HitBox("queue:close", LEFT - 8.0, sub_y - 12.0, 220.0, 56.0))
    rx = RIGHT
    if st.queue_tracks:
        clw, _ = text_extents(cr, "Clear", pal.body_size, 500)
        rx -= clw
        draw_text(cr, rx, sub_y, "Clear", pal.body_size, pal.gold_text, weight=500)
        st.hits.append(HitBox("queue:clear", rx - 16.0, sub_y - 12.0, max(clw + 32.0, 96.0), 56.0))
        rx -= 28.0
    if (st.status or {}).get("active"):
        stw, _ = text_extents(cr, "Stop", pal.body_size, 500)
        rx -= stw
        draw_text(cr, rx, sub_y, "Stop", pal.body_size, pal.muted, weight=500)
        st.hits.append(HitBox("stop", rx - 16.0, sub_y - 12.0, max(stw + 32.0, 88.0), 56.0))
    _, body_h = text_extents(cr, "Ag", pal.body_size, 400)
    list_top = sub_y + max(48.0, body_h + 20.0)
    if not st.queue_tracks:
        msg = "loading queue" if st.busy else (st.note or "queue is empty")
        draw_text(cr, LEFT, list_top + 8.0, msg, pal.body_size, pal.muted)
        st.max_scroll["queue"] = 0.0
        return
    top_y = _draw_note_banner(cr, st.note, list_top, pal)
    _draw_track_rows(
        cr,
        st,
        pal,
        st.queue_tracks,
        top_y=top_y,
        bottom_y=dock_y - 8.0,
        scroll_key="queue",
        hit_prefix="qtrack",
        active_index=int((st.status or {}).get("queue_index", st.queue_index)),
        remove_prefix="qrem",
    )


def _draw_player_dots(cr: cairo.Context, st: StreamUIState, pal: Palette, cy: float) -> None:
    """Pagination dots between metadata and seek bar (matches capstan-player-ui _dots)."""
    if not (bool((st.status or {}).get("active")) and spectrum_available()):
        return
    pages = PLAYER_PAGES
    gap = 28.0
    r = 5.5
    x0 = LEFT + (INNER_W - (len(pages) - 1) * gap) / 2.0
    cur_page = st.player_page if st.player_page in pages else "cover"
    for i, pg in enumerate(pages):
        cx = x0 + i * gap
        cr.new_path()
        if pg == cur_page:
            set_source(cr, pal.gold)
            cr.arc(cx, cy, r, 0.0, 2.0 * math.pi)
            cr.fill()
        else:
            set_source(cr, pal.border)
            cr.set_line_width(1.6)
            cr.arc(cx, cy, r - 1.0, 0.0, 2.0 * math.pi)
            cr.stroke()
        st.hits.append(HitBox(f"player:page:{pg}", cx - 18.0, cy - 22.0, 36.0, 44.0))


def _draw_player_spectrum(cr: cairo.Context, bx: float, by: float, box_size: float, pal: Palette) -> bool:
    """Render live 12-band spectrum / waveform via capstan-player-ui's shared spectrum engine."""
    sp, ss = spectrum_module()
    if sp is None:
        return False
    try:
        if not sp.available():
            return False
        style_obj = ss.active() if ss is not None else None
        if style_obj is not None:
            cr.save()
            cr.rectangle(bx, by, box_size, box_size)
            cr.clip()
            cr.translate(bx, by)
            sx = box_size / float(W)
            sy = box_size / float(H)
            scale = min(sx, sy)
            cr.scale(scale, scale)

            def _style_text(c: Any, tx: float, ty: float, text: str, size: int, color: Any, weight: int = 400) -> None:
                draw_text(c, tx, ty, text, size, color, weight=weight)

            style_obj.draw(cr, sp.FEED.model, _style_text, ss.colors(None))
            cr.restore()
            return True

        label_h = max(24.0, float(pal.small_size) + 6.0)
        box = (bx, by, box_size, box_size)
        sp.draw_spectrum(
            cr,
            (W, H),
            sp.FEED.model,
            clip=box,
            bar=sp.bar_grey(),
            accent=sp.high_column_color(),
            high_label=sp.high_label_color(),
            dim=pal.muted,
            bg=None,
            unavailable=False,
            frame=box,
            label_h=label_h,
            draw_text=lambda c, tx, ty, tw, t, col: draw_text(
                c, tx + (tw - text_extents(c, t, max(14, pal.small_size - 4), 400)[0]) / 2.0, ty, t, max(14, pal.small_size - 4), col
            ),
        )
        return True
    except Exception:  # noqa: BLE001
        return False


def _draw_player_tab(cr: cairo.Context, st: StreamUIState, pal: Palette) -> None:
    if st.queue_open:
        _draw_queue_view(cr, st, pal)
        return
    m = player_stack_metrics(st, pal)
    full = player_full_screen(st, pal)
    header_cy = m["fmt_y"] + m["fmt_h"] / 2.0
    if full:
        _draw_panel_frame(cr, st, pal)
        _draw_player_down(cr, st, pal, cy=header_cy)
        _draw_player_queue_btn(cr, st, pal, cy=header_cy)
        _draw_pulse_dot(cr, st, RIGHT - 44.0, header_cy, pal)
    else:
        _draw_header(cr, st, "streaming", pal)

    s = st.status or {}
    active = bool(s.get("active"))
    svc_label = str(s.get("service_label") or st.service.upper()) if active else st.service.upper()

    # Crisp small gold service pill + format text + HR / DSEE / PREVIEW pills (matches capstan-player-ui _stage_info)
    sr = int(s.get("sample_rate") or 0)
    bits = int(s.get("bits") or 0)
    codec = str(s.get("codec") or "").strip()
    quality_str = str(s.get("quality") or "").upper()
    rate_str = f"{_khz_label(sr)} / {bits} bit" if (sr and bits) else (_khz_label(sr) if sr else "")
    fmt_parts = [p for p in (codec, rate_str) if p]
    fmt_line = "  ".join(fmt_parts)
    hires = active and (sr > 48000 or bits > 16)
    dsee_on = active and bool(s.get("dsee_active"))
    is_preview = active and "PREVIEW" in quality_str

    bsz = max(12, int(pal.body_size * 0.6))
    pill_pad_x, pill_pad_y = 8.0, 3.0
    svc_w = text_extents(cr, svc_label, bsz, 600)[0] + 2.0 * pill_pad_x
    hr_w = (text_extents(cr, "HR", bsz, 600)[0] + 2.0 * pill_pad_x) if hires else 0.0
    dsee_w = (text_extents(cr, "DSEE", bsz, 600)[0] + 2.0 * pill_pad_x) if dsee_on else 0.0
    prev_w = (text_extents(cr, "PREVIEW", bsz, 600)[0] + 2.0 * pill_pad_x) if is_preview else 0.0
    gap = 10.0
    side_guard = 120.0 if full else 0.0
    avail_fmt = INNER_W - side_guard
    fixed_pills = (
        svc_w
        + (gap + hr_w if hires else 0.0)
        + (gap + dsee_w if dsee_on else 0.0)
        + (gap + prev_w if is_preview else 0.0)
    )
    shown_fmt = (
        fit_no_ellipsis(fmt_line, lambda t: text_extents(cr, t, pal.body_size, 400)[0], max(0.0, avail_fmt - fixed_pills - gap))
        if fmt_line
        else ""
    )
    fmt_w = text_extents(cr, shown_fmt, pal.body_size, 400)[0] if shown_fmt else 0.0
    total_w = fixed_pills + (gap + fmt_w if shown_fmt else 0.0)
    cx = LEFT + (INNER_W - total_w) / 2.0
    row_y = m["fmt_y"]
    _, fmt_line_h = text_extents(cr, "Ag", pal.body_size, 400)
    _, badge_th = text_extents(cr, svc_label, bsz, 600)
    badge_h = max(badge_th + 2.0 * pill_pad_y, fmt_line_h * 0.78)
    badge_y = row_y + (m["fmt_h"] - badge_h) / 2.0

    # Stage box (full-width square matching capstan-player-ui's BOX)
    box_size = m["cover_size"]
    bx = (W - box_size) / 2.0
    by = m["cover_y"]
    cover_path = str(s.get("cover_path") or "")
    show_spec = active and st.player_page == "spectrum" and spectrum_available()
    surf = _load_cover_surface(cover_path, int(round(box_size))) if (active and not show_spec) else None
    if surf is not None and not pal.frames:
        _paint_cover_glow(cr, bx, by, box_size, _cover_glow_color(cover_path, surf), pal)

    def _draw_small_badge(x0: float, label: str, bw: float) -> float:
        r = max(3.0, min(6.0, pal.radius_small / 4.0))
        draw_round_rect(cr, x0 + 0.5, badge_y + 0.5, bw - 1.0, badge_h - 1.0, r)
        set_source(cr, pal.gold)
        cr.set_line_width(max(1.0, pal.border_thin))
        cr.stroke()
        tw_b, th_b = text_extents(cr, label, bsz, 600)
        draw_text(cr, x0 + (bw - tw_b) / 2.0, badge_y + (badge_h - th_b) / 2.0, label, bsz, pal.gold_text, 600)
        return bw

    cx += _draw_small_badge(cx, svc_label, svc_w)
    if shown_fmt:
        cx += gap
        _, fh = text_extents(cr, shown_fmt, pal.body_size, 400)
        draw_text(cr, cx, row_y + (m["fmt_h"] - fh) / 2.0, shown_fmt, pal.body_size, pal.gold_text)
        cx += fmt_w
    if hires:
        cx += gap
        cx += _draw_small_badge(cx, "HR", hr_w)
    if dsee_on:
        cx += gap
        cx += _draw_small_badge(cx, "DSEE", dsee_w)
    if is_preview:
        cx += gap
        _draw_small_badge(cx, "PREVIEW", prev_w)

    # Stage content: Live Spectrum page OR crisp full-width square album cover
    cover_rad = pal.radius if pal.frames else 0.0
    if show_spec and _draw_player_spectrum(cr, bx, by, box_size, pal):
        pass
    elif surf is not None:
        cr.save()
        if cover_rad > 0.0:
            draw_round_rect(cr, bx, by, box_size, box_size, cover_rad)
        else:
            cr.rectangle(bx, by, box_size, box_size)
        cr.clip()
        cr.set_source_surface(surf, bx, by)
        cr.paint()
        cr.restore()
        if pal.frames:
            draw_round_rect(cr, bx + 0.5, by + 0.5, box_size - 1.0, box_size - 1.0, cover_rad)
            set_source(cr, pal.border)
            cr.set_line_width(pal.border_thin)
            cr.stroke()
    else:
        if cover_rad > 0.0:
            draw_round_rect(cr, bx, by, box_size, box_size, cover_rad)
        else:
            cr.rectangle(bx, by, box_size, box_size)
        set_source(cr, pal.group_fill if not pal.frames else pal.tile)
        cr.fill_preserve()
        set_source(cr, pal.border, 0.45)
        cr.set_line_width(pal.border_thin)
        cr.stroke()
        _draw_cover_placeholder_emblem(cr, bx + box_size / 2.0, by + box_size * 0.44, box_size, pal.muted)
        if s.get("state") == "buffering":
            msg = "buffering"
        elif s.get("state") == "error":
            msg = "playback error"
        elif not active:
            msg = "nothing playing"
        else:
            msg = svc_label
        mw, _mh = text_extents(cr, msg, pal.body_size, 400)
        draw_text(cr, bx + (box_size - mw) / 2.0, by + box_size * 0.65, msg, pal.body_size, pal.muted)

    # Centred title, artist, album (matching capstan-player-ui _stage_info)
    ty = m["text_y"]
    title_h = m["title_h"]
    body_h = m["body_h"]
    if active:
        title = fit_no_ellipsis(
            str(s.get("title") or s.get("track_id") or "—"),
            lambda t: text_extents(cr, t, pal.stage_title_size, pal.content_weight)[0],
            INNER_W,
        )
        artist = fit_no_ellipsis(
            str(s.get("artist") or "—"),
            lambda t: text_extents(cr, t, pal.body_size, pal.content_weight)[0],
            INNER_W,
        )
        album = fit_no_ellipsis(
            str(s.get("album") or ""),
            lambda t: text_extents(cr, t, pal.body_size, pal.content_weight)[0],
            INNER_W,
        )
        tw, _ = text_extents(cr, title, pal.stage_title_size, pal.content_weight)
        draw_text(cr, LEFT + (INNER_W - tw) / 2.0, ty, title, pal.stage_title_size, pal.fg, weight=pal.content_weight)
        aw, _ = text_extents(cr, artist, pal.body_size, pal.content_weight)
        draw_text(cr, LEFT + (INNER_W - aw) / 2.0, ty + title_h + 6.0, artist, pal.body_size, pal.muted, weight=pal.content_weight)
        if album:
            alw, _ = text_extents(cr, album, pal.body_size, pal.content_weight)
            draw_text(
                cr,
                LEFT + (INNER_W - alw) / 2.0,
                ty + title_h + 6.0 + body_h + 4.0,
                album,
                pal.body_size,
                pal.muted,
                weight=pal.content_weight,
            )
    else:
        hint = "open library or search to play"
        hw, _ = text_extents(cr, hint, pal.body_size, 400)
        draw_text(cr, LEFT + (INNER_W - hw) / 2.0, ty + 20.0, hint, pal.body_size, pal.muted)

    # Pagination dots (Cover · Spectrum)
    _draw_player_dots(cr, st, pal, m["dots_y"])

    # Clean white/FG seek bar + 9 px circular knob + elapsed & -remaining countdown (matches _draw_seek_knob)
    bar_y = m["seek_y"]
    dur = float(s.get("duration_s") or 0.0)
    el = float(s.get("elapsed_s") or 0.0)
    if st.seek_dragging and st.seek_frac is not None:
        pct = max(0.0, min(1.0, float(st.seek_frac)))
        shown_el = pct * dur
    else:
        pct = max(0.0, min(1.0, (el / dur) if dur > 0.0 else 0.0))
        shown_el = el
    set_source(cr, pal.bar)
    cr.rectangle(LEFT, bar_y, INNER_W, 2.0)
    cr.fill()
    if active and dur > 0.0:
        fill_col = pal.gold if st.seek_dragging else pal.fg
        set_source(cr, fill_col)
        cr.rectangle(LEFT, bar_y, max(1.0, INNER_W * pct), 2.0)
        cr.fill()
        paint_slider_knob(
            cr,
            LEFT + INNER_W * pct,
            bar_y + 1.0,
            radius=9.0,
            color=pal.fg,
            dragging=bool(st.seek_dragging),
            halo_color=pal.gold,
        )
        st.hits.append(HitBox("seek", LEFT, bar_y - 24.0, INNER_W, 48.0))
        el_s = _fmt_time(shown_el)
        rem_s = "-" + _fmt_time(max(0.0, dur - shown_el))
    else:
        el_s = "—"
        rem_s = "—"
    draw_text(cr, LEFT, m["time_y"], el_s, pal.body_size, pal.muted)
    rw, _ = text_extents(cr, rem_s, pal.body_size, 400)
    draw_text(cr, RIGHT - rw, m["time_y"], rem_s, pal.body_size, pal.muted)

    # Clean symmetrical 3-button transport
    _draw_transport_icons(cr, st, pal, m["transport_y"])

    # Status / error banner cleanly above bottom strip
    banner = st.note or (str(s.get("error") or "") if s.get("state") == "error" or not active else "")
    if banner:
        shown_b = fit_no_ellipsis(banner, lambda t: text_extents(cr, t, pal.body_size, 400)[0], INNER_W)
        nw, _ = text_extents(cr, shown_b, pal.body_size, 400)
        draw_text(cr, LEFT + (INNER_W - nw) / 2.0, m["strip_top"] + 4.0, shown_b, pal.body_size, pal.gold_text)


def _draw_track_rows(
    cr: cairo.Context,
    st: StreamUIState,
    pal: Palette,
    tracks: list[dict[str, Any]],
    *,
    top_y: float,
    bottom_y: float,
    scroll_key: str,
    hit_prefix: str,
    active_index: int | None = None,
    remove_prefix: str | None = None,
    numbered: bool = False,
) -> None:
    _, body_h = text_extents(cr, "Ag", pal.body_size, 400)
    _, small_h = text_extents(cr, "Ag", pal.small_size, 400)
    title_dy = 14.0
    sub_dy = title_dy + max(body_h, float(pal.body_size)) + 6.0
    row_h = max(96.0, sub_dy + max(small_h, float(pal.small_size)) + 16.0)
    rem_w = 56.0 if remove_prefix else 0.0
    num_w = 48.0 if numbered else 0.0
    text_x = LEFT + num_w
    right_text = RIGHT - rem_w
    clip_h = max(0.0, bottom_y - top_y)
    total_h = len(tracks) * row_h
    st.max_scroll[scroll_key] = max(0.0, total_h - clip_h)
    scroll = max(0.0, min(st.max_scroll[scroll_key], st.scroll.get(scroll_key, 0.0)))
    st.scroll[scroll_key] = scroll
    cur_tid = str((st.status or {}).get("track_id") or "") if (st.status or {}).get("active") else ""
    pull_off = min(56.0, max(0.0, float(getattr(st, "pull_overscroll", 0.0)) * 0.45)) if scroll_key == "library" else 0.0

    cr.save()
    cr.rectangle(LEFT, top_y, INNER_W, clip_h)
    cr.clip()
    for i, t in enumerate(tracks):
        y = top_y + pull_off + i * row_h - scroll
        if y + row_h <= top_y or y >= bottom_y:
            continue
        is_cur = (active_index is not None and i == active_index) or (
            active_index is None and bool(cur_tid) and str(t.get("id") or "") == cur_tid
        )
        if numbered:
            n_val = int(t.get("track_number") or (i + 1))
            n_str = f"{n_val:02d}"
            draw_text(
                cr,
                LEFT,
                y + title_dy + 2.0,
                n_str,
                pal.small_size,
                pal.gold_text if is_cur else pal.muted,
                weight=600 if is_cur else 400,
            )
        title = fit_no_ellipsis(
            str(t.get("title") or "—"),
            lambda s, w=(600 if is_cur else 400): text_extents(cr, s, pal.body_size, w)[0],
            INNER_W - num_w - 116.0 - rem_w,
        )
        sub = fit_no_ellipsis(
            f"{t.get('artist') or ''} — {t.get('album') or ''}".strip(" —"),
            lambda s: text_extents(cr, s, pal.small_size, 400)[0],
            INNER_W - num_w - 116.0 - rem_w,
        )
        draw_text(
            cr,
            text_x,
            y + title_dy,
            title,
            pal.body_size,
            pal.gold_text if is_cur else pal.fg,
            weight=600 if is_cur else 400,
        )
        if sub:
            draw_text(cr, text_x, y + sub_dy, sub, pal.small_size, pal.muted)
        dur = _fmt_time(t.get("duration_s"))
        dw, _ = text_extents(cr, dur, pal.small_size, 400)
        draw_text(cr, right_text - dw, y + title_dy + 2.0, dur, pal.small_size, pal.muted)
        qtag = str(t.get("quality_tag") or "")
        if _is_hires_tag(qtag):
            hr_sz = max(16, int(pal.small_size * 0.85))
            hw, _ = text_extents(cr, "HR", hr_sz, 600)
            draw_text(cr, right_text - hw, y + sub_dy, "HR", hr_sz, pal.gold_text, 600)

        if remove_prefix:
            rx = RIGHT - 22.0
            ry = y + row_h / 2.0
            set_source(cr, pal.muted, 0.85)
            cr.set_line_width(2.0)
            cr.move_to(rx - 7.0, ry - 7.0)
            cr.line_to(rx + 7.0, ry + 7.0)
            cr.move_to(rx + 7.0, ry - 7.0)
            cr.line_to(rx - 7.0, ry + 7.0)
            cr.stroke()

        set_source(cr, pal.border, 0.45)
        cr.set_line_width(1.0)
        cr.move_to(text_x, y + row_h - 1.0)
        cr.line_to(RIGHT, y + row_h - 1.0)
        cr.stroke()
        hy1 = max(top_y, y)
        hy2 = min(bottom_y, y + row_h)
        if hy2 > hy1:
            if remove_prefix:
                st.hits.append(HitBox(f"{remove_prefix}:{i}", RIGHT - rem_w, hy1, rem_w + 16.0, hy2 - hy1))
                st.hits.append(HitBox(f"{hit_prefix}:{i}", LEFT, hy1, INNER_W - rem_w, hy2 - hy1))
            else:
                st.hits.append(HitBox(f"{hit_prefix}:{i}", LEFT, hy1, INNER_W, hy2 - hy1))
    cr.restore()
    if total_h > clip_h:
        _draw_bottom_fade(cr, bottom_y, pal)


def _draw_album_grid(
    cr: cairo.Context,
    st: StreamUIState,
    pal: Palette,
    albums: list[dict[str, Any]],
    *,
    top_y: float,
    bottom_y: float,
    scroll_key: str,
    hit_prefix: str,
) -> None:
    """2-column square album-art grid matching capstan-player-ui's Library > Albums tab."""
    _, body_h = text_extents(cr, "Ag", pal.body_size, 400)
    _, small_h = text_extents(cr, "Ag", pal.small_size, 400)
    cover = GRID_COVER
    cell_h = cover + 12.0 + max(body_h, float(pal.body_size)) + 4.0 + max(small_h, float(pal.small_size)) + 24.0
    rows = (len(albums) + GRID_COLS - 1) // GRID_COLS
    clip_h = max(0.0, bottom_y - top_y)
    total_h = rows * cell_h
    st.max_scroll[scroll_key] = max(0.0, total_h - clip_h)
    scroll = max(0.0, min(st.max_scroll[scroll_key], st.scroll.get(scroll_key, 0.0)))
    st.scroll[scroll_key] = scroll
    pull_off = min(56.0, max(0.0, float(getattr(st, "pull_overscroll", 0.0)) * 0.45))

    cr.save()
    cr.rectangle(LEFT - 2.0, top_y, INNER_W + 4.0, clip_h)
    cr.clip()
    for i, alb in enumerate(albums):
        r, c = divmod(i, GRID_COLS)
        x = LEFT + c * (cover + GRID_GAP)
        y = top_y + pull_off + r * cell_h - scroll
        if y + cell_h <= top_y or y >= bottom_y:
            continue
        surf = _get_thumb(alb.get("cover_url"), int(round(cover)), st)
        cr_rad = 0.0 if pal.frames else min(12.0, pal.radius)
        if surf is not None:
            cr.save()
            draw_round_rect(cr, x, y, cover, cover, cr_rad)
            cr.clip()
            cr.set_source_surface(surf, x, y)
            cr.paint()
            cr.restore()
            if pal.frames:
                set_source(cr, pal.border)
                cr.set_line_width(pal.border_thin)
                cr.rectangle(x + 0.5, y + 0.5, cover - 1.0, cover - 1.0)
                cr.stroke()
        else:
            draw_round_rect(cr, x, y, cover, cover, cr_rad)
            set_source(cr, pal.group_fill if not pal.frames else pal.tile)
            cr.fill_preserve()
            set_source(cr, pal.border, 0.55)
            cr.set_line_width(1.0)
            cr.stroke()
            _draw_cover_placeholder_emblem(cr, x + cover / 2.0, y + cover / 2.0, cover, pal.muted)

        title = fit_no_ellipsis(
            str(alb.get("title") or "Untitled"),
            lambda s: text_extents(cr, s, pal.body_size, 500)[0],
            cover - 4.0,
        )
        artist = fit_no_ellipsis(
            str(alb.get("artist") or ""),
            lambda s: text_extents(cr, s, pal.small_size, 400)[0],
            cover - (36.0 if _is_hires_tag(str(alb.get("quality_tag") or "")) else 4.0),
        )
        draw_text(cr, x, y + cover + 10.0, title, pal.body_size, pal.fg, weight=500)
        sub_y = y + cover + 10.0 + max(body_h, float(pal.body_size)) + 4.0
        if artist:
            draw_text(cr, x, sub_y, artist, pal.small_size, pal.muted)
        if _is_hires_tag(str(alb.get("quality_tag") or "")):
            hr_sz = max(14, int(pal.small_size * 0.8))
            hw, _ = text_extents(cr, "HR", hr_sz, 600)
            draw_text(cr, x + cover - hw, sub_y, "HR", hr_sz, pal.gold_text, 600)

        hy1 = max(top_y, y)
        hy2 = min(bottom_y, y + cell_h - 12.0)
        if hy2 > hy1:
            st.hits.append(HitBox(f"{hit_prefix}:{i}", x, hy1, cover, hy2 - hy1))
    cr.restore()
    if total_h > clip_h:
        _draw_bottom_fade(cr, bottom_y, pal)


def _draw_album_rows(
    cr: cairo.Context,
    st: StreamUIState,
    pal: Palette,
    albums: list[dict[str, Any]],
    *,
    top_y: float,
    bottom_y: float,
    scroll_key: str,
    hit_prefix: str,
) -> None:
    _, body_h = text_extents(cr, "Ag", pal.body_size, 400)
    _, small_h = text_extents(cr, "Ag", pal.small_size, 400)
    title_dy = 18.0
    sub_dy = title_dy + max(body_h, float(pal.body_size)) + 6.0
    row_h = max(112.0, sub_dy + max(small_h, float(pal.small_size)) + 18.0)
    thumb_sz = 80
    clip_h = max(0.0, bottom_y - top_y)
    total_h = len(albums) * row_h
    st.max_scroll[scroll_key] = max(0.0, total_h - clip_h)
    scroll = max(0.0, min(st.max_scroll[scroll_key], st.scroll.get(scroll_key, 0.0)))
    st.scroll[scroll_key] = scroll

    cr.save()
    cr.rectangle(LEFT, top_y, INNER_W, clip_h)
    cr.clip()
    for i, alb in enumerate(albums):
        y = top_y + i * row_h - scroll
        if y + row_h <= top_y or y >= bottom_y:
            continue
        ty = y + (row_h - thumb_sz) / 2.0
        surf = _get_thumb(alb.get("cover_url"), thumb_sz, st)
        if surf is not None:
            cr.save()
            draw_round_rect(cr, LEFT, ty, thumb_sz, thumb_sz, 8.0)
            cr.clip()
            cr.set_source_surface(surf, LEFT, ty)
            cr.paint()
            cr.restore()
        else:
            draw_round_rect(cr, LEFT, ty, thumb_sz, thumb_sz, 8.0)
            set_source(cr, pal.group_fill if not pal.frames else pal.tile)
            cr.fill_preserve()
            set_source(cr, pal.border, 0.55)
            cr.set_line_width(1.0)
            cr.stroke()

        tx = LEFT + thumb_sz + 16.0
        max_w = RIGHT - tx - 60.0
        title = fit_no_ellipsis(
            str(alb.get("title") or "Untitled"),
            lambda s: text_extents(cr, s, pal.body_size, 400)[0],
            max_w,
        )
        cnt = int(alb.get("track_count") or 0)
        artist = str(alb.get("artist") or "").strip()
        sub_raw = f"{artist}  ·  {cnt} tracks" if (artist and cnt) else (artist or (f"{cnt} tracks" if cnt else ""))
        sub = fit_no_ellipsis(sub_raw, lambda s: text_extents(cr, s, pal.small_size, 400)[0], max_w)
        draw_text(cr, tx, y + title_dy, title, pal.body_size, pal.fg)
        if sub:
            draw_text(cr, tx, y + sub_dy, sub, pal.small_size, pal.muted)
        if _is_hires_tag(str(alb.get("quality_tag") or "")):
            hr_sz = max(16, int(pal.small_size * 0.85))
            hw, _ = text_extents(cr, "HR", hr_sz, 600)
            draw_text(cr, RIGHT - hw, y + (row_h - small_h) / 2.0, "HR", hr_sz, pal.gold_text, 600)

        set_source(cr, pal.border, 0.45)
        cr.set_line_width(1.0)
        cr.move_to(tx, y + row_h - 1.0)
        cr.line_to(RIGHT, y + row_h - 1.0)
        cr.stroke()
        hy1 = max(top_y, y)
        hy2 = min(bottom_y, y + row_h)
        if hy2 > hy1:
            st.hits.append(HitBox(f"{hit_prefix}:{i}", LEFT, hy1, INNER_W, hy2 - hy1))
    cr.restore()
    if total_h > clip_h:
        _draw_bottom_fade(cr, bottom_y, pal)


def account_line(service: str, acc: ServiceAccount | None) -> tuple[str, bool]:
    """The Browse tab's account line from the daemon's services report: (text, connected)."""
    svc_u = service.upper()
    if acc is None or not acc.known:
        return f"{svc_u} status unknown — streaming daemon not answering", False
    if acc.logged_in and acc.offline:
        return f"{svc_u} signed in — offline", False
    if acc.logged_in:
        return f"{svc_u} connected", True
    if acc.error == "auth_expired":
        return f"{svc_u} sign-in expired — open Settings to sign in", False
    return f"{svc_u} not signed in — open Settings to sign in", False


def _draw_signed_out_card(cr: cairo.Context, st: StreamUIState, pal: Palette, top_y: float) -> None:
    acc = st.account
    svc_name = "TIDAL" if st.service == "tidal" else "Qobuz"
    card_h = 236.0
    draw_round_rect(cr, LEFT, top_y, INNER_W, card_h, pal.radius)
    set_source(cr, pal.group_fill if not pal.frames else pal.tile)
    cr.fill_preserve()
    set_source(cr, pal.border)
    cr.set_line_width(pal.border_thin)
    cr.stroke()

    if acc is not None and acc.error == "auth_expired":
        headline = f"{svc_name} sign-in expired"
        detail = "Open Settings → Streaming to sign in again"
    elif acc is not None and acc.error == "config":
        headline = f"{svc_name} is not set up yet"
        detail = "Add your app config, then sign in from Settings"
    else:
        headline = f"sign in to {svc_name}"
        detail = "Manage accounts and quality in Settings → Streaming"

    draw_text(cr, LEFT + 24.0, top_y + 28.0, headline, pal.title_size, pal.fg, weight=pal.title_weight)
    shown_d = fit_no_ellipsis(detail, lambda s: text_extents(cr, s, pal.body_size, 400)[0], INNER_W - 48.0)
    draw_text(cr, LEFT + 24.0, top_y + 78.0, shown_d, pal.body_size, pal.muted)

    btn_y = top_y + 144.0
    btn_h = 64.0
    btn_w = INNER_W - 48.0
    draw_round_rect(cr, LEFT + 24.0, btn_y, btn_w, btn_h, pal.radius_small)
    set_source(cr, pal.gold)
    cr.set_line_width(pal.border_thin)
    cr.stroke()
    blbl = "open streaming settings"
    bw, bh = text_extents(cr, blbl, pal.body_size, 600)
    draw_text(cr, LEFT + 24.0 + (btn_w - bw) / 2.0, btn_y + (btn_h - bh) / 2.0, blbl, pal.body_size, pal.gold_text, 600)
    st.hits.append(HitBox("open:settings", LEFT + 24.0, btn_y, btn_w, btn_h))
    st.max_scroll["library"] = 0.0


def _draw_pull_cue(cr: cairo.Context, st: StreamUIState, y: float, pal: Palette) -> None:
    pull = float(getattr(st, "pull_overscroll", 0.0))
    if pull <= 8.0:
        return
    ready = pull >= PULL_REFRESH_PX
    lbl = "release to refresh" if ready else "pull to refresh"
    lw, _ = text_extents(cr, lbl, pal.small_size, 600 if ready else 400)
    draw_text(
        cr,
        LEFT + (INNER_W - lw) / 2.0,
        y + 4.0,
        lbl,
        pal.small_size,
        pal.gold_text if ready else pal.muted,
        weight=600 if ready else 400,
    )


def _draw_play_shuffle_bar(
    cr: cairo.Context,
    st: StreamUIState,
    pal: Palette,
    x: float,
    y: float,
    w: float,
) -> float:
    """Side-by-side Play (filled accent) and Shuffle (outlined) pill buttons matching capstan-player-ui."""
    btn_h = 52.0
    gap = 12.0
    bw = max(84.0, (w - gap) / 2.0)
    rad = btn_h / 2.0

    # Play button (gold filled pill, dark text)
    draw_round_rect(cr, x, y, bw, btn_h, rad)
    set_source(cr, pal.gold)
    cr.fill()
    pw, ph = text_extents(cr, "Play", pal.body_size, 600)
    draw_text(cr, x + (bw - pw) / 2.0, y + (btn_h - ph) / 2.0, "Play", pal.body_size, pal.bg, 600)
    st.hits.append(HitBox("browse:playall", x, y, bw, btn_h))

    # Shuffle button (subtle group fill + border)
    sx = x + bw + gap
    draw_round_rect(cr, sx + 0.5, y + 0.5, bw - 1.0, btn_h - 1.0, rad)
    set_source(cr, pal.group_fill if not pal.frames else pal.tile)
    cr.fill_preserve()
    set_source(cr, pal.border)
    cr.set_line_width(max(1.0, pal.border_thin))
    cr.stroke()
    sw, sh = text_extents(cr, "Shuffle", pal.body_size, 500)
    draw_text(cr, sx + (bw - sw) / 2.0, y + (btn_h - sh) / 2.0, "Shuffle", pal.body_size, pal.fg, 500)
    st.hits.append(HitBox("browse:shuffle", sx, y, bw, btn_h))
    return btn_h


def _draw_library_tab(cr: cairo.Context, st: StreamUIState, pal: Palette) -> None:
    bottom_y = _content_bottom(st, pal)
    _, body_h = text_extents(cr, "Ag", pal.body_size, 400)
    _, small_h = text_extents(cr, "Ag", pal.small_size, 400)
    _, title_h = text_extents(cr, "Library", pal.title_size, pal.title_weight)
    hdr_y = _header_y(pal)
    sub_top = hdr_y + max(56.0, title_h + 20.0)

    # Playlist Detail view
    if st.selected_playlist is not None:
        pl_name = str(st.selected_playlist.get("name") or "playlist")
        _draw_header(cr, st, pl_name, pal, badge=st.service.upper())
        draw_text(cr, LEFT, sub_top, "← Playlists", pal.body_size, pal.gold_text)
        st.hits.append(HitBox("browse:back", LEFT - 8.0, sub_top - 12.0, 240.0, 56.0))
        cnt = len(st.playlist_tracks) or int(st.selected_playlist.get("track_count") or 0)
        if cnt:
            ct = f"{cnt} tracks"
            cw, _ = text_extents(cr, ct, pal.small_size, 400)
            draw_text(cr, RIGHT - cw, sub_top + (body_h - small_h) / 2.0, ct, pal.small_size, pal.muted)
        meta_y = sub_top + max(44.0, body_h + 16.0)
        if st.playlist_tracks:
            bh = _draw_play_shuffle_bar(cr, st, pal, LEFT, meta_y, INNER_W)
            meta_y += bh + 18.0
        _draw_pull_cue(cr, st, meta_y, pal)
        top_y = _draw_note_banner(cr, st.note, meta_y, pal)
        cur_tid = str((st.status or {}).get("track_id") or "") if (st.status or {}).get("active") else ""
        active_i = next((i for i, tr in enumerate(st.playlist_tracks) if cur_tid and str(tr.get("id") or "") == cur_tid), None)
        _draw_track_rows(
            cr, st, pal, st.playlist_tracks,
            top_y=top_y, bottom_y=bottom_y, scroll_key="library", hit_prefix="pltrack",
            active_index=active_i, numbered=True,
        )
        return

    # Album Detail view (rich cover + metadata + Play/Shuffle bar matching capstan-player-ui)
    if st.selected_album is not None:
        alb = st.selected_album
        alb_title = str(alb.get("title") or "album")
        _draw_panel_frame(cr, st, pal)
        back_lbl = "← Search" if st.album_origin_tab == "search" else "← Albums"
        draw_text(cr, LEFT, hdr_y + 4.0, back_lbl, pal.body_size, pal.gold_text)
        st.hits.append(HitBox("browse:back", LEFT - 8.0, hdr_y - 8.0, 240.0, 56.0))
        svc_u = st.service.upper()
        sw, _ = text_extents(cr, svc_u, pal.small_size, 600)
        draw_text(cr, RIGHT - sw, hdr_y + 6.0, svc_u, pal.small_size, pal.gold_text, weight=600)

        card_y = sub_top
        art_sz = 220
        surf = _get_thumb(alb.get("cover_url"), art_sz, st)
        cr_rad = 0.0 if pal.frames else min(12.0, pal.radius_small)
        if surf is not None:
            cr.save()
            draw_round_rect(cr, LEFT, card_y, art_sz, art_sz, cr_rad)
            cr.clip()
            cr.set_source_surface(surf, LEFT, card_y)
            cr.paint()
            cr.restore()
        else:
            draw_round_rect(cr, LEFT, card_y, art_sz, art_sz, cr_rad)
            set_source(cr, pal.group_fill if not pal.frames else pal.tile)
            cr.fill_preserve()
            set_source(cr, pal.border, 0.55)
            cr.set_line_width(1.0)
            cr.stroke()
            _draw_cover_placeholder_emblem(cr, LEFT + art_sz / 2.0, card_y + art_sz / 2.0, float(art_sz), pal.muted)

        tx = LEFT + art_sz + 22.0
        max_tw = RIGHT - tx
        shown_t = fit_no_ellipsis(alb_title, lambda s: text_extents(cr, s, pal.title_size, pal.title_weight)[0], max_tw)
        draw_text(cr, tx, card_y + 4.0, shown_t, pal.title_size, pal.fg, weight=pal.title_weight)
        artist = str(alb.get("artist") or "").strip()
        ay = card_y + 4.0 + max(title_h, float(pal.title_size)) + 10.0
        if artist:
            draw_text(
                cr, tx, ay,
                fit_no_ellipsis(artist, lambda s: text_extents(cr, s, pal.body_size, 400)[0], max_tw),
                pal.body_size, pal.muted,
            )
            ay += max(body_h, float(pal.body_size)) + 8.0
        cnt = len(st.album_tracks) or int(alb.get("track_count") or 0)
        if cnt:
            draw_text(cr, tx, ay, f"{cnt} tracks", pal.small_size, pal.muted)
        if st.album_tracks:
            _draw_play_shuffle_bar(cr, st, pal, tx, card_y + art_sz - 52.0, max_tw)

        div_y = card_y + art_sz + 20.0
        set_source(cr, pal.border, 0.45)
        cr.set_line_width(1.0)
        cr.move_to(LEFT, div_y)
        cr.line_to(RIGHT, div_y)
        cr.stroke()
        list_start = div_y + 6.0
        _draw_pull_cue(cr, st, list_start, pal)
        top_y = _draw_note_banner(cr, st.note, list_start, pal)
        cur_tid = str((st.status or {}).get("track_id") or "") if (st.status or {}).get("active") else ""
        active_i = next((i for i, tr in enumerate(st.album_tracks) if cur_tid and str(tr.get("id") or "") == cur_tid), None)
        _draw_track_rows(
            cr, st, pal, st.album_tracks,
            top_y=top_y, bottom_y=bottom_y, scroll_key="library", hit_prefix="albtrack",
            active_index=active_i, numbered=True,
        )
        return

    # Library Root — clean Capstan typographic header + tabs (zero pill-box clutter!)
    _draw_panel_frame(cr, st, pal)
    title_y = hdr_y
    lib_title = _dock_label("library")
    draw_text(cr, LEFT, title_y, lib_title, pal.title_size, pal.fg, weight=pal.title_weight)
    ltw, lth = text_extents(cr, lib_title, pal.title_size, pal.title_weight)
    _draw_pulse_dot(cr, st, LEFT + ltw + 16.0, title_y + lth * 0.55, pal)

    # Inline typographic TIDAL / QOBUZ switcher on the right of the header row
    svc_gap = 24.0
    svc_items = [(svc, svc.upper(), text_extents(cr, svc.upper(), pal.body_size, 600 if st.service == svc else 400)) for svc in SERVICES]
    total_svc_w = sum(wh[0] for _, _, wh in svc_items) + svc_gap * (len(svc_items) - 1)
    sx = RIGHT - total_svc_w
    svc_y = title_y + (lth - body_h) / 2.0 + 1.0
    for svc, lbl, (sw, _sh) in svc_items:
        active = st.service == svc
        draw_text(cr, sx, svc_y, lbl, pal.body_size, pal.gold_text if active else pal.muted, weight=600 if active else 400)
        st.hits.append(HitBox(f"svc:{svc}", sx - 10.0, title_y - 6.0, sw + 20.0, max(48.0, lth + 16.0)))
        sx += sw + svc_gap

    # Signed-out onboarding card when daemon confirms service is not signed in
    if st.account is not None and st.account.known and not st.account.logged_in:
        acc_line, connected = account_line(st.service, st.account)
        draw_text(
            cr, LEFT, sub_top,
            fit_no_ellipsis(acc_line, lambda s: text_extents(cr, s, pal.body_size, 400)[0], INNER_W),
            pal.body_size, pal.gold_text if connected else pal.muted,
        )
        _draw_signed_out_card(cr, st, pal, sub_top + max(44.0, body_h + 18.0))
        return

    # Row 1: Clean Capstan typographic section tabs (Playlists   Tracks   Albums) + Refresh on right
    tab_y = sub_top
    tx = LEFT
    tab_gap = 28.0
    for sec in BROWSE_SECTIONS:
        active = st.browse_section == sec
        lbl = _dock_label(sec)
        w = 600 if active else 400
        tw, _ = text_extents(cr, lbl, pal.body_size, w)
        draw_text(cr, tx, tab_y, lbl, pal.body_size, pal.gold_text if active else pal.muted, weight=w)
        st.hits.append(HitBox(f"bsec:{sec}", tx - 10.0, tab_y - 10.0, tw + 20.0, max(48.0, body_h + 20.0)))
        tx += tw + tab_gap

    ref_lbl = "Loading" if st.busy else "Refresh"
    rw_txt, _ = text_extents(cr, ref_lbl, pal.small_size, 400)
    draw_text(cr, RIGHT - rw_txt, tab_y + (body_h - small_h) / 2.0, ref_lbl, pal.small_size, pal.muted)
    st.hits.append(HitBox("browse:refresh", RIGHT - rw_txt - 14.0, tab_y - 10.0, rw_txt + 24.0, max(48.0, body_h + 20.0)))

    # Row 2: Compact account status on left + clean typographic quality selector on right
    meta_y = tab_y + max(44.0, body_h + 16.0)
    acc_line, connected = account_line(st.service, st.account)
    short_acc = "Connected" if connected else fit_no_ellipsis(acc_line, lambda s: text_extents(cr, s, pal.small_size, 400)[0], INNER_W * 0.45)
    draw_text(cr, LEFT, meta_y, short_acc, pal.small_size, pal.gold_text if connected else pal.muted)

    q_gap = 18.0
    q_items = [(q, text_extents(cr, q, pal.small_size, 600 if st.quality == q else 400)) for q in QUALITIES]
    qx = RIGHT - (sum(wh[0] for _, wh in q_items) + q_gap * (len(q_items) - 1))
    for q, (qw, _qh) in q_items:
        active = st.quality == q
        draw_text(cr, qx, meta_y, q, pal.small_size, pal.gold_text if active else pal.muted, weight=600 if active else 400)
        st.hits.append(HitBox(f"quality:{q}", qx - 8.0, meta_y - 10.0, qw + 16.0, max(44.0, small_h + 20.0)))
        qx += qw + q_gap

    # Thin divider below header chrome
    div_y = meta_y + max(34.0, small_h + 14.0)
    set_source(cr, pal.border, 0.45)
    cr.set_line_width(1.0)
    cr.move_to(LEFT, div_y)
    cr.line_to(RIGHT, div_y)
    cr.stroke()

    list_top = div_y + 10.0
    _draw_pull_cue(cr, st, list_top, pal)
    top_y = _draw_note_banner(cr, st.note, list_top, pal)

    if st.browse_section == "tracks":
        _draw_track_rows(
            cr, st, pal, st.favorite_tracks,
            top_y=top_y, bottom_y=bottom_y, scroll_key="library", hit_prefix="favtrack",
        )
        return

    if st.browse_section == "albums":
        _draw_album_grid(
            cr, st, pal, st.favorite_albums,
            top_y=top_y, bottom_y=bottom_y, scroll_key="library", hit_prefix="favalbum",
        )
        return

    # Playlists list
    title_dy = 14.0
    sub_dy = title_dy + max(body_h, float(pal.body_size)) + 6.0
    row_h = max(96.0, sub_dy + max(small_h, float(pal.small_size)) + 16.0)
    clip_h = max(0.0, bottom_y - top_y)
    total_h = len(st.playlists) * row_h
    st.max_scroll["library"] = max(0.0, total_h - clip_h)
    scroll = max(0.0, min(st.max_scroll["library"], st.scroll.get("library", 0.0)))
    st.scroll["library"] = scroll
    pull_off = min(56.0, max(0.0, float(getattr(st, "pull_overscroll", 0.0)) * 0.45))

    cr.save()
    cr.rectangle(LEFT, top_y, INNER_W, clip_h)
    cr.clip()
    for i, pl in enumerate(st.playlists):
        y = top_y + pull_off + i * row_h - scroll
        if y + row_h <= top_y or y >= bottom_y:
            continue
        name = fit_no_ellipsis(
            str(pl.get("name") or "Untitled"),
            lambda s: text_extents(cr, s, pal.body_size, 400)[0],
            INNER_W - 80.0,
        )
        cnt = f"{int(pl.get('track_count') or 0)} tracks"
        draw_text(cr, LEFT, y + title_dy, name, pal.body_size, pal.fg)
        draw_text(cr, LEFT, y + sub_dy, cnt, pal.small_size, pal.muted)
        set_source(cr, pal.border, 0.45)
        cr.set_line_width(1.0)
        cr.move_to(LEFT, y + row_h - 1.0)
        cr.line_to(RIGHT, y + row_h - 1.0)
        cr.stroke()
        hy1 = max(top_y, y)
        hy2 = min(bottom_y, y + row_h)
        if hy2 > hy1:
            st.hits.append(HitBox(f"pl:{i}", LEFT, hy1, INNER_W, hy2 - hy1))
    cr.restore()
    if total_h > clip_h:
        _draw_bottom_fade(cr, bottom_y, pal)


def _draw_search_tab(cr: cairo.Context, st: StreamUIState, pal: Palette) -> None:
    bottom_y = _content_bottom(st, pal)
    _draw_header(cr, st, "search", pal, badge=st.service.upper())

    # Search input box + clear (×) + go button
    box_y = _header_y(pal) + 58.0
    box_h = 68.0
    go_w = 96.0
    in_w = INNER_W - go_w - 12.0
    draw_round_rect(cr, LEFT, box_y, in_w, box_h, pal.radius_small)
    set_source(cr, pal.group_fill if not pal.frames else pal.tile)
    cr.fill_preserve()
    set_source(cr, pal.gold if st.search_focused else pal.border)
    cr.set_line_width(pal.border_thin)
    cr.stroke()

    has_q = bool(st.search_query)
    clear_w = 54.0 if has_q else 0.0
    qtxt = st.search_query or "type artist, album or track"
    qcol = pal.fg if has_q else pal.muted
    shown_q = fit_no_ellipsis(
        qtxt, lambda s: text_extents(cr, s, pal.body_size, 400)[0], in_w - 32.0 - clear_w
    )
    _, qh = text_extents(cr, shown_q, pal.body_size, 400)
    qw = draw_text(cr, LEFT + 16.0, box_y + (box_h - qh) / 2.0, shown_q, pal.body_size, qcol)
    if st.search_focused:
        caret_x = LEFT + 16.0 + (qw if has_q else 0.0) + 2.0
        set_source(cr, pal.gold)
        cr.rectangle(caret_x, box_y + 14.0, 2.0, box_h - 28.0)
        cr.fill()
    st.hits.append(HitBox("search:entry", LEFT, box_y, in_w - clear_w, box_h))
    if has_q:
        cx_btn = LEFT + in_w - clear_w
        xw, xh = text_extents(cr, "×", pal.title_size, 400)
        draw_text(cr, cx_btn + (clear_w - xw) / 2.0, box_y + (box_h - xh) / 2.0 - 2.0, "×", pal.title_size, pal.muted)
        st.hits.append(HitBox("search:clear", cx_btn, box_y, clear_w, box_h))

    gx = LEFT + in_w + 12.0
    draw_round_rect(cr, gx, box_y, go_w, box_h, pal.radius_small)
    set_source(cr, pal.group_fill if not pal.frames else pal.tile)
    cr.fill_preserve()
    set_source(cr, pal.gold)
    cr.set_line_width(pal.border_thin)
    cr.stroke()
    gw, gh = text_extents(cr, "go", pal.body_size, 600)
    draw_text(cr, gx + (go_w - gw) / 2.0, box_y + (box_h - gh) / 2.0, "go", pal.body_size, pal.gold_text, 600)
    st.hits.append(HitBox("search:go", gx, box_y, go_w, box_h))

    # Row 2: Clean typographic Tracks / Albums tabs on left + TIDAL / QOBUZ switcher on right
    _, body_h = text_extents(cr, "Ag", pal.body_size, 400)
    row2_y = box_y + box_h + 18.0
    mx = LEFT
    for mode in SEARCH_MODES:
        active = st.search_mode == mode
        lbl = _dock_label(mode)
        mw, _ = text_extents(cr, lbl, pal.body_size, 600 if active else 400)
        draw_text(cr, mx, row2_y, lbl, pal.body_size, pal.gold_text if active else pal.muted, weight=600 if active else 400)
        st.hits.append(HitBox(f"smode:{mode}", mx - 10.0, row2_y - 10.0, mw + 20.0, max(48.0, body_h + 20.0)))
        mx += mw + 28.0

    # Right-aligned typographic service switcher
    svc_gap = 22.0
    svc_items = [(svc, text_extents(cr, svc.upper(), pal.small_size, 600 if st.service == svc else 400)) for svc in SERVICES]
    sx = RIGHT - sum(wh[0] for _, wh in svc_items) - svc_gap * (len(svc_items) - 1)
    _, small_h = text_extents(cr, "Ag", pal.small_size, 400)
    for svc, (sw, _sh) in svc_items:
        active = st.service == svc
        draw_text(cr, sx, row2_y + (body_h - small_h) / 2.0, svc.upper(), pal.small_size, pal.gold_text if active else pal.muted, weight=600 if active else 400)
        st.hits.append(HitBox(f"svc:{svc}", sx - 10.0, row2_y - 10.0, sw + 20.0, max(48.0, body_h + 20.0)))
        sx += sw + svc_gap

    div_y = row2_y + max(38.0, body_h + 14.0)
    set_source(cr, pal.border, 0.45)
    cr.set_line_width(1.0)
    cr.move_to(LEFT, div_y)
    cr.line_to(RIGHT, div_y)
    cr.stroke()

    top_y = _draw_note_banner(cr, st.note, div_y + 10.0, pal)

    if st.search_mode == "albums":
        _draw_album_rows(
            cr, st, pal, st.search_albums,
            top_y=top_y, bottom_y=bottom_y, scroll_key="search", hit_prefix="searchalbum",
        )
    else:
        _draw_track_rows(
            cr, st, pal, st.search_results,
            top_y=top_y, bottom_y=bottom_y, scroll_key="search", hit_prefix="searchtrack",
        )


def _normalizer_label(d: dict[str, Any]) -> str:
    norm = d.get("normalizer")
    if isinstance(norm, dict):
        if not norm.get("enabled"):
            return "off"
        mode = str(norm.get("mode") or "").strip().lower()
        return mode if mode in ("gentle", "on") else "on"
    if isinstance(norm, str) and norm.strip():
        return norm.strip().lower()
    return "off"


def _vinyl_label(d: dict[str, Any]) -> str:
    v = d.get("vinyl")
    if isinstance(v, dict):
        if not v.get("enabled"):
            return "off"
        mode = str(v.get("mode") or "standard").strip().lower()
        return mode or "on"
    if isinstance(v, str) and v.strip():
        return v.strip().lower()
    return "off"


def _draw_switch(cr: cairo.Context, x: float, cy: float, on: bool, pal: Palette) -> None:
    """Pill toggle switch matching capstan_ui.listskin (48x28)."""
    sw, sh = 48.0, 28.0
    sy = cy - sh / 2.0
    draw_round_rect(cr, x, sy, sw, sh, sh / 2.0)
    set_source(cr, pal.gold if on else pal.bar)
    cr.fill()
    kr = sh / 2.0 - 3.0
    kx = (x + sw - sh / 2.0) if on else (x + sh / 2.0)
    cr.new_path()
    set_source(cr, pal.bg if on else pal.fg)
    cr.arc(kx, cy, kr, 0.0, 2.0 * math.pi)
    cr.fill()


def _draw_sound_tab(cr: cairo.Context, st: StreamUIState, pal: Palette) -> None:
    _draw_header(cr, st, "sound adjustment", pal, badge=st.service.upper())
    d = st.dsp or {}
    dsee_active = bool(st.stream_dsee and (st.status or {}).get("dsee_active"))
    dsee_val = "Active" if dsee_active else ("On" if st.stream_dsee else "Off")
    eq_on = bool((d.get("eq") or {}).get("enabled"))
    phase_v = str(d.get("phase") or "off")
    vinyl_v = _vinyl_label(d)
    norm_v = _normalizer_label(d)
    rg_v = str((d.get("replaygain") or {}).get("mode") or "off")

    # (key, label, value, is_switch, switch_on)
    rows: list[tuple[str, str, str, bool, bool]] = [
        ("dsee", "DSEE Ultimate (streams)", dsee_val, True, bool(st.stream_dsee)),
    ]
    if not d.get("unavailable"):
        rows.extend([
            ("eq", "Equalizer", "On" if eq_on else "Off", True, eq_on),
            ("phase", "DC phase linearizer", phase_v.capitalize() if phase_v != "off" else "Off", False, phase_v != "off"),
            ("vinyl", "Vinyl processor", vinyl_v.capitalize() if vinyl_v != "off" else "Off", False, vinyl_v != "off"),
            ("normalizer", "Dynamic normalizer", norm_v.capitalize() if norm_v != "off" else "Off", False, norm_v != "off"),
            ("replaygain", "ReplayGain", rg_v.capitalize() if rg_v != "off" else "Off", False, rg_v != "off"),
        ])

    _, body_h = text_extents(cr, "Ag", pal.body_size, 400)
    card_x = LEFT if pal.frames else max(16.0, float(pal.mini_margin) * 2.0)
    card_w = INNER_W if pal.frames else (W - 2.0 * card_x)
    pad_x = 24.0
    row_h = max(84.0, body_h + 44.0)
    card_y = _header_y(pal) + 64.0
    card_h = row_h * len(rows)
    card_r = min(22.0, pal.radius)

    if pal.frames:
        set_source(cr, pal.tile)
        cr.rectangle(card_x + 0.5, card_y + 0.5, card_w - 1.0, card_h - 1.0)
        cr.fill_preserve()
        set_source(cr, pal.border)
        cr.set_line_width(pal.border_thin)
        cr.stroke()
    else:
        draw_round_rect(cr, card_x, card_y, card_w, card_h, card_r)
        set_source(cr, pal.group_fill)
        cr.fill()

    y = card_y
    for i, (key, label, val, is_switch, is_on) in enumerate(rows):
        ty = y + (row_h - body_h) / 2.0
        cy = y + row_h / 2.0
        draw_text(cr, card_x + pad_x, ty, label, pal.body_size, pal.fg)
        if is_switch:
            sw_x = card_x + card_w - pad_x - 48.0
            _draw_switch(cr, sw_x, cy, is_on, pal)
            if key == "dsee" and dsee_active:
                vw, _ = text_extents(cr, val, pal.small_size, 600)
                _, sh = text_extents(cr, val, pal.small_size, 600)
                draw_text(cr, sw_x - 14.0 - vw, cy - sh / 2.0, val, pal.small_size, pal.gold_text, 600)
        else:
            vw, _ = text_extents(cr, val, pal.body_size, 600 if is_on else 400)
            draw_text(cr, card_x + card_w - pad_x - vw, ty, val, pal.body_size, pal.gold_text if is_on else pal.muted, 600 if is_on else 400)
        if i < len(rows) - 1:
            set_source(cr, pal.border, 0.45)
            cr.set_line_width(1.0)
            cr.move_to(card_x + pad_x, y + row_h - 0.5)
            cr.line_to(card_x + card_w - pad_x, y + row_h - 0.5)
            cr.stroke()
        st.hits.append(HitBox(f"dsp:{key}", card_x, y, card_w, row_h))
        y += row_h

    # Audio status line + optional link to capstan-player-ui's native 10-band EQ & DSP editor
    y += 22.0
    any_dsp = bool(st.stream_dsee or eq_on or phase_v != "off" or vinyl_v != "off" or norm_v != "off" or rg_v != "off")
    status_lbl = "DSP active" if any_dsp else "Bit-perfect"
    draw_text(cr, card_x + pad_x, y, "Audio status", pal.body_size, pal.muted)
    sw, _ = text_extents(cr, status_lbl, pal.body_size, 600 if any_dsp else 400)
    draw_text(cr, card_x + card_w - pad_x - sw, y, status_lbl, pal.body_size, pal.gold_text if any_dsp else pal.fg, 600 if any_dsp else 400)
    y += max(44.0, body_h + 20.0)

    if not d.get("unavailable"):
        btn_h = 74.0
        if not pal.frames:
            draw_round_rect(cr, card_x, y, card_w, btn_h, card_r)
            set_source(cr, pal.group_fill)
            cr.fill()
        else:
            set_source(cr, pal.border)
            cr.rectangle(card_x + 0.5, y + 0.5, card_w - 1.0, btn_h - 1.0)
            cr.stroke()
        draw_text(cr, card_x + pad_x, y + (btn_h - body_h) / 2.0, "Equalizer & full DSP controls", pal.body_size, pal.gold_text, 500)
        cw, _ = text_extents(cr, "›", pal.title_size, 400)
        _, ch = text_extents(cr, "›", pal.title_size, 400)
        draw_text(cr, card_x + card_w - pad_x - cw, y + (btn_h - ch) / 2.0 - 2.0, "›", pal.title_size, pal.muted)
        st.hits.append(HitBox("dsp:open:sound", card_x, y, card_w, btn_h))
        y += btn_h + 16.0
    else:
        draw_text(
            cr, card_x + pad_x, y,
            fit_no_ellipsis("EQ and other hardware DSP controls are available on Capstan", lambda s: text_extents(cr, s, pal.small_size, 400)[0], card_w - 2.0 * pad_x),
            pal.small_size, pal.muted,
        )
        y += 44.0

    if st.note:
        draw_text(
            cr, card_x + pad_x, y,
            fit_no_ellipsis(st.note, lambda s: text_extents(cr, s, pal.body_size, 400)[0], card_w - 2.0 * pad_x),
            pal.body_size, pal.gold_text,
        )
    st.max_scroll["sound"] = 0.0


def _draw_pressed_wash(cr: cairo.Context, st: StreamUIState, pal: Palette) -> None:
    """Subtle theme-aware pressed wash on active touch target (matches capstan-player-ui)."""
    rect = getattr(st, "pressed_rect", None)
    rid = getattr(st, "pressed_hit", "")
    if not rect or not rid or rid == "seek":
        return
    px, py, pw, ph = rect
    if pw <= 1.0 or ph <= 1.0:
        return
    cr.save()
    rad = min(14.0, pal.radius_small, ph / 2.0)
    draw_round_rect(cr, px, py, pw, ph, rad)
    set_source(cr, pal.fg, 0.10)
    cr.fill()
    cr.restore()


def draw(cr: cairo.Context, st: StreamUIState, width: float = W, height: float = H) -> None:
    pal = current_palette()
    st.hits = []

    cr.save()
    sx = width / W
    sy = height / H
    scale = min(sx, sy)
    ox = (width - W * scale) / 2.0
    oy = (height - H * scale) / 2.0
    set_source(cr, pal.bg)
    cr.paint()
    cr.translate(ox, oy)
    cr.scale(scale, scale)

    if st.tab == "player":
        _draw_player_tab(cr, st, pal)
    elif st.tab == "library":
        _draw_library_tab(cr, st, pal)
    elif st.tab == "search":
        _draw_search_tab(cr, st, pal)
    elif st.tab == "sound":
        _draw_sound_tab(cr, st, pal)

    _draw_mini_player(cr, st, pal)
    _draw_dock(cr, st, pal)
    _draw_pressed_wash(cr, st, pal)
    draw_home_indicator(cr, pal)
    cr.restore()
