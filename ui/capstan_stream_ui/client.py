# SPDX-License-Identifier: MIT
"""Headless client talking to $XDG_RUNTIME_DIR/capstan-stream/stream.sock (with CLI fallback)."""
from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any


def default_bin() -> str:
    env = os.environ.get("CAPSTAN_STREAM_BIN")
    if env:
        return env
    local_rel = Path(__file__).resolve().parents[2] / "target" / "release" / "capstan-stream"
    if local_rel.is_file():
        return str(local_rel)
    return shutil.which("capstan-stream") or "/usr/bin/capstan-stream"


def default_run_dir() -> Path:
    env = os.environ.get("CAPSTAN_STREAM_RUN_DIR")
    if env:
        return Path(env)
    xdg = os.environ.get("XDG_RUNTIME_DIR")
    if xdg:
        return Path(xdg) / "capstan-stream"
    return Path(f"/tmp/capstan-stream-{os.environ.get('USER', 'user')}")


def _pid_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    try:
        os.kill(pid, 0)
    except PermissionError:
        return True
    except OSError:
        return False
    return True


SERVICE_LABELS = {"tidal": "TIDAL", "qobuz": "QOBUZ"}

# The daemon's read-only services call (same request and limits as Capstan's Home, capstan_widgets.sources): one
# JSON line each way on stream.sock, booleans and a fixed error code per service, never a token or upstream text.
SERVICES_REQUEST = b'{"cmd": "services"}\n'
SERVICES_TIMEOUT_S = 0.25        # whole exchange (connect + send + reply)
SERVICES_MAX_REPLY = 16 * 1024   # a services reply is a few hundred bytes
SERVICES_RETRY_S = 5.0           # an unanswered call is asked again at most this often
ERROR_CODES = ("auth_expired", "network", "unavailable", "config")

REASON_OK = "ok"
REASON_DOWN = "down"                # no socket / connection refused: daemon not running
REASON_TIMEOUT = "timeout"          # connected but no full reply before the deadline
REASON_UNSUPPORTED = "unsupported"  # a daemon without the services call
REASON_BAD_REPLY = "bad_reply"      # not the documented reply shape


@dataclass(frozen=True)
class ServiceAccount:
    """One service as the daemon reports it. known: the daemon answered the services call (else logged_in is
    False and nothing is claimed). error: None or one of ERROR_CODES."""
    service: str
    label: str
    known: bool = False
    logged_in: bool = False
    offline: bool = False
    error: str | None = None


@dataclass(frozen=True)
class ServicesReport:
    known: bool = False
    accounts: tuple[ServiceAccount, ...] = ()
    reason: str = REASON_DOWN

    def get(self, service: str) -> ServiceAccount:
        for acc in self.accounts:
            if acc.service == service:
                return acc
        return ServiceAccount(service=service, label=SERVICE_LABELS.get(service, service.upper()), known=self.known)


def parse_services_reply(data: Any) -> ServicesReport:
    """The daemon's reply -> ServicesReport. Only strict booleans and the fixed error codes are kept; any other key
    or value (a token a buggy daemon might add, upstream text) is dropped."""
    if not isinstance(data, dict):
        return ServicesReport(reason=REASON_BAD_REPLY)
    if data.get("ok") is not True:
        return ServicesReport(reason=REASON_UNSUPPORTED)
    block = data.get("services")
    if not isinstance(block, dict):
        return ServicesReport(reason=REASON_BAD_REPLY)
    accounts = []
    for svc, label in SERVICE_LABELS.items():
        entry = block.get(svc)
        entry = entry if isinstance(entry, dict) else {}
        signed = entry.get("signed_in") is True
        err = entry.get("error")
        accounts.append(ServiceAccount(
            service=svc,
            label=label,
            known=True,
            logged_in=signed,
            offline=signed and entry.get("offline") is True,
            error=err if err in ERROR_CODES else None,
        ))
    return ServicesReport(known=True, accounts=tuple(accounts), reason=REASON_OK)


def query_services(sock: Path | str, timeout: float = SERVICES_TIMEOUT_S) -> ServicesReport:
    """Ask the daemon {"cmd": "services"}. The deadline covers the whole exchange; the reply is never logged."""
    deadline = time.monotonic() + max(0.01, float(timeout))
    buf = b""
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(max(0.01, deadline - time.monotonic()))
            s.connect(str(sock))
            s.sendall(SERVICES_REQUEST)
            while b"\n" not in buf:
                left = deadline - time.monotonic()
                if left <= 0:
                    return ServicesReport(reason=REASON_TIMEOUT)
                s.settimeout(left)
                chunk = s.recv(4096)
                if not chunk:
                    break
                buf += chunk
                if len(buf) > SERVICES_MAX_REPLY:
                    return ServicesReport(reason=REASON_BAD_REPLY)
    except TimeoutError:
        return ServicesReport(reason=REASON_TIMEOUT)
    except OSError:
        return ServicesReport(reason=REASON_DOWN)
    if b"\n" not in buf:
        return ServicesReport(reason=REASON_BAD_REPLY if buf else REASON_DOWN)
    try:
        data = json.loads(buf.split(b"\n", 1)[0].decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        return ServicesReport(reason=REASON_BAD_REPLY)
    return parse_services_reply(data)


class StreamClient:
    """The streaming app's link to capstan-stream: stream.sock for browse, queue, playback, settings, and sign-in
    state (falling back to the CLI for older daemons), stream.json for status. Never touches config files."""

    def __init__(
        self,
        *,
        bin_path: str | None = None,
        run_dir: Path | str | None = None,
        config_dir: Path | str | None = None,
        clock: Any = time.monotonic,
    ) -> None:
        self.bin_path = bin_path or default_bin()
        self.run_dir = Path(run_dir) if run_dir else default_run_dir()
        # Only handed to the CLI (--config-dir) when given explicitly; the CLI's own default applies otherwise.
        self.config_dir = Path(config_dir) if config_dir else None
        self._clock = clock
        self._services: ServicesReport | None = None
        self._services_key: tuple[Any, ...] | None = None
        self._services_at = 0.0

    @property
    def sock_path(self) -> Path:
        return self.run_dir / "stream.sock"

    @property
    def status_path(self) -> Path:
        return self.run_dir / "stream.json"

    def _services_cache_key(self) -> tuple[Any, ...]:
        st = self.read_status()
        return (self.sock_path.exists(), st.get("pid"), st.get("services_rev"))

    def services(self, *, force: bool = False) -> ServicesReport:
        """The daemon's services report, asked again only when the daemon (socket, stream.json pid) or its
        services_rev changed, or SERVICES_RETRY_S after an unanswered call."""
        key = self._services_cache_key()
        now = self._clock()
        cached = self._services
        if (
            not force
            and cached is not None
            and key == self._services_key
            and (cached.known or now - self._services_at < SERVICES_RETRY_S)
        ):
            return cached
        rep = query_services(self.sock_path) if key[0] else ServicesReport(reason=REASON_DOWN)
        self._services, self._services_key, self._services_at = rep, key, now
        return rep

    def account(self, service: str) -> ServiceAccount:
        svc = "qobuz" if service == "qobuz" else "tidal"
        return self.services().get(svc)

    def tidal_account(self) -> ServiceAccount:
        return self.account("tidal")

    def qobuz_account(self) -> ServiceAccount:
        return self.account("qobuz")

    def _run_json(self, args: list[str], timeout: float = 20.0) -> Any:
        cmd = [self.bin_path]
        if self.config_dir is not None:
            cmd += ["--config-dir", str(self.config_dir)]
        cmd += ["--run-dir", str(self.run_dir), *args]
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, check=False)
        if proc.returncode != 0:
            err = (proc.stderr or proc.stdout or f"exit {proc.returncode}").strip()
            raise RuntimeError(err)
        return json.loads(proc.stdout)

    def _browse_daemon(
        self,
        service: str,
        kind: str,
        *,
        item_id: str | None = None,
        query: str | None = None,
        limit: int | None = None,
        timeout: float = 15.0,
    ) -> dict[str, Any] | None:
        """Try the daemon's in-process browse RPC. Returns None if socket is absent or daemon is older."""
        if not self.sock_path.exists():
            return None
        req: dict[str, Any] = {"cmd": "browse", "service": service, "kind": kind}
        if item_id is not None:
            req["id"] = item_id
        if query is not None:
            req["query"] = query
        if limit is not None:
            req["limit"] = int(limit)
        rep = self.send_daemon(req, timeout=timeout)
        if not rep.get("ok"):
            err = str(rep.get("error") or "")
            if "unknown variant" in err or "daemon not running" in err:
                return None
            raise RuntimeError(err or f"browse {kind} failed")
        return rep

    def search(self, service: str, query: str, limit: int = 25) -> list[dict[str, Any]]:
        q = (query or "").strip()
        if not q:
            return []
        svc = "qobuz" if service == "qobuz" else "tidal"
        rep = self._browse_daemon(svc, "search_tracks", query=q, limit=limit)
        if rep is not None:
            return list(rep.get("tracks") or [])
        data = self._run_json([svc, "search", q, "--limit", str(limit), "--json"])
        return list(data) if isinstance(data, list) else []

    def search_albums(self, service: str, query: str, limit: int = 20) -> list[dict[str, Any]]:
        q = (query or "").strip()
        if not q:
            return []
        svc = "qobuz" if service == "qobuz" else "tidal"
        rep = self._browse_daemon(svc, "search_albums", query=q, limit=limit)
        if rep is not None:
            return list(rep.get("albums") or [])
        raise RuntimeError("album search requires capstan-stream daemon >= 0.8.0-8")

    def list_playlists(self, service: str) -> list[dict[str, Any]]:
        svc = "qobuz" if service == "qobuz" else "tidal"
        rep = self._browse_daemon(svc, "playlists")
        if rep is not None:
            return list(rep.get("playlists") or [])
        data = self._run_json([svc, "playlists", "--json"])
        return list(data) if isinstance(data, list) else []

    def get_playlist_tracks(self, service: str, playlist_id: str) -> list[dict[str, Any]]:
        svc = "qobuz" if service == "qobuz" else "tidal"
        rep = self._browse_daemon(svc, "playlist_tracks", item_id=playlist_id)
        if rep is not None:
            return list(rep.get("tracks") or [])
        data = self._run_json([svc, "playlist", playlist_id, "--json"])
        return list(data) if isinstance(data, list) else []

    def get_album_tracks(self, service: str, album_id: str) -> list[dict[str, Any]]:
        svc = "qobuz" if service == "qobuz" else "tidal"
        rep = self._browse_daemon(svc, "album_tracks", item_id=album_id)
        if rep is not None:
            return list(rep.get("tracks") or [])
        raise RuntimeError("album browsing requires capstan-stream daemon >= 0.8.0-8")

    def favorite_tracks(self, service: str, limit: int = 50) -> list[dict[str, Any]]:
        svc = "qobuz" if service == "qobuz" else "tidal"
        rep = self._browse_daemon(svc, "favorite_tracks", limit=limit)
        if rep is not None:
            return list(rep.get("tracks") or [])
        raise RuntimeError("favorites require capstan-stream daemon >= 0.8.0-8")

    def favorite_albums(self, service: str, limit: int = 50) -> list[dict[str, Any]]:
        svc = "qobuz" if service == "qobuz" else "tidal"
        rep = self._browse_daemon(svc, "favorite_albums", limit=limit)
        if rep is not None:
            return list(rep.get("albums") or [])
        raise RuntimeError("favorite albums require capstan-stream daemon >= 0.8.0-8")

    def search_tidal(self, query: str, limit: int = 20) -> list[dict[str, Any]]:
        return self.search("tidal", query, limit=limit)

    def list_tidal_playlists(self) -> list[dict[str, Any]]:
        return self.list_playlists("tidal")

    def get_tidal_playlist_tracks(self, playlist_id: str) -> list[dict[str, Any]]:
        return self.get_playlist_tracks("tidal", playlist_id)

    def send_daemon(self, payload: dict[str, Any], timeout: float = 5.0) -> dict[str, Any]:
        if not self.sock_path.exists():
            return {"ok": False, "error": f"daemon not running ({self.sock_path})"}
        raw = (json.dumps(payload) + "\n").encode("utf-8")
        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                s.settimeout(timeout)
                s.connect(str(self.sock_path))
                s.sendall(raw)
                buf = b""
                while b"\n" not in buf:
                    chunk = s.recv(16384)
                    if not chunk:
                        break
                    buf += chunk
                    if len(buf) > 4 * 1024 * 1024:
                        return {"ok": False, "error": "daemon reply too large"}
            return json.loads(buf.decode("utf-8", errors="replace").strip())
        except (OSError, json.JSONDecodeError, ValueError) as exc:
            return {"ok": False, "error": str(exc)}

    def play_queue(
        self,
        track_ids: list[str],
        index: int = 0,
        *,
        service: str = "tidal",
        quality: str | None = None,
        tracks: list[dict[str, Any]] | None = None,
    ) -> dict[str, Any]:
        # No quality: the daemon plays at the service's saved Quality setting (capstan-stream >= 0.8.0-4).
        req: dict[str, Any] = {
            "cmd": "play_queue",
            "service": service,
            "track_ids": track_ids,
            "index": index,
        }
        if quality:
            req["quality"] = quality
        if tracks:
            req["tracks"] = tracks
        return self.send_daemon(req)

    def get_queue(self) -> dict[str, Any]:
        return self.send_daemon({"cmd": "get_queue"})

    def play_index(self, index: int) -> dict[str, Any]:
        return self.send_daemon({"cmd": "play_index", "index": int(index)})

    def remove_queue_index(self, index: int) -> dict[str, Any]:
        return self.send_daemon({"cmd": "remove_queue_index", "index": int(index)})

    def clear_queue(self) -> dict[str, Any]:
        return self.send_daemon({"cmd": "clear_queue"})

    def seek(self, position_s: float) -> dict[str, Any]:
        return self.send_daemon({"cmd": "seek", "position_s": float(position_s)})

    def get_settings(self) -> dict[str, Any]:
        return self.send_daemon({"cmd": "get_settings"}, timeout=2.0)

    def set_settings(self, **patch: Any) -> dict[str, Any]:
        req: dict[str, Any] = {"cmd": "set_settings"}
        req.update(patch)
        return self.send_daemon(req, timeout=2.0)

    def read_status(self) -> dict[str, Any]:
        try:
            data = json.loads(self.status_path.read_text(encoding="utf-8"))
            if not isinstance(data, dict):
                return {}
            pid = data.get("pid")
            if data.get("active") and isinstance(pid, int) and pid > 0 and not _pid_alive(pid):
                data = dict(data)
                data["active"] = False
                data["state"] = "stopped"
            return data
        except (OSError, json.JSONDecodeError):
            return {}
