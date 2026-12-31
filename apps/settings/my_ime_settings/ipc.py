"""Stateless Unix domain socket NDJSON IPC and CLI runner for my-ime-settings."""

from __future__ import annotations

from dataclasses import dataclass
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
from typing import Optional

ENV_SOCKET_DIR = "MY_IME_SOCKET_DIR"
INPUT_SOCKET_NAME = "input.sock"
DEFAULT_TIMEOUT_SECS = 0.5


class IpcError(RuntimeError):
    """Raised when the daemon returns an explicit error or malformed response."""


@dataclass(frozen=True)
class DaemonStatus:
    pid: int
    layout: str
    mode: str
    mode_scope: str
    flexible_compose_order: bool
    active_contexts: int
    config_path: Optional[str] = None
    compose_choseong_ssang: bool = False

    @classmethod
    def from_payload(cls, data: dict) -> "DaemonStatus":
        return cls(
            pid=int(data["pid"]),
            layout=str(data["layout"]),
            mode=str(data["mode"]),
            mode_scope=str(data["mode_scope"]),
            flexible_compose_order=bool(data["flexible_compose_order"]),
            active_contexts=int(data["active_contexts"]),
            config_path=data.get("config_path"),
            compose_choseong_ssang=bool(data.get("compose_choseong_ssang", False)),
        )


def default_socket_dir() -> Path:
    """Mirrors `protocol::paths::default_socket_dir`."""
    override = os.environ.get(ENV_SOCKET_DIR, "").strip()
    if override:
        return Path(override)
    xdg = os.environ.get("XDG_RUNTIME_DIR", "").strip()
    if xdg:
        return Path(xdg) / "my-ime"
    return Path(tempfile.gettempdir()) / "my-ime"


def default_config_path() -> Path:
    """Mirrors `protocol::paths::default_config_path`."""
    xdg = os.environ.get("XDG_CONFIG_HOME", "").strip()
    if xdg:
        return Path(xdg) / "my-ime" / "config.toml"
    home = os.environ.get("HOME", "").strip()
    if home:
        return Path(home) / ".config" / "my-ime" / "config.toml"
    return Path.home() / ".config" / "my-ime" / "config.toml"


def input_socket_path(socket_dir: Path) -> Path:
    return socket_dir / INPUT_SOCKET_NAME


def _send_control_request(
    socket_dir: Path,
    payload: dict,
    timeout: float = DEFAULT_TIMEOUT_SECS,
) -> dict:
    sock_path = input_socket_path(socket_dir)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        sock.connect(str(sock_path))
        encoded = (json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8")
        sock.sendall(encoded)

        chunks: list[bytes] = []
        while True:
            data = sock.recv(4096)
            if not data:
                break
            chunks.append(data)
            if b"\n" in data:
                break

    raw = b"".join(chunks).split(b"\n", 1)[0].decode("utf-8", errors="replace").strip()
    if not raw:
        raise IpcError("daemon closed connection without response")
    try:
        resp = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise IpcError(f"invalid JSON from daemon: {exc}") from exc
    if not isinstance(resp, dict):
        raise IpcError(f"unexpected daemon response: {resp!r}")
    return resp


def query_status(
    socket_dir: Path,
    timeout: float = DEFAULT_TIMEOUT_SECS,
) -> Optional[DaemonStatus]:
    """Queries live daemon status; returns None if daemon is stopped/unreachable."""
    try:
        resp = _send_control_request(socket_dir, {"type": "status"}, timeout=timeout)
    except (FileNotFoundError, ConnectionRefusedError, ConnectionResetError, TimeoutError, OSError):
        return None

    resp_type = resp.get("type")
    if resp_type == "status":
        try:
            return DaemonStatus.from_payload(resp)
        except (KeyError, TypeError, ValueError) as exc:
            raise IpcError(f"malformed status payload: {exc}") from exc
    if resp_type == "error":
        raise IpcError(str(resp.get("message", "unknown daemon error")))
    raise IpcError(f"unexpected response type: {resp_type!r}")


def reload_config(
    socket_dir: Path,
    timeout: float = DEFAULT_TIMEOUT_SECS,
) -> Optional[DaemonStatus]:
    """Requests daemon hot-reload; returns None if daemon is stopped/unreachable."""
    try:
        resp = _send_control_request(
            socket_dir, {"type": "reload_config"}, timeout=timeout
        )
    except (FileNotFoundError, ConnectionRefusedError, ConnectionResetError, TimeoutError, OSError):
        return None

    resp_type = resp.get("type")
    if resp_type == "status":
        try:
            return DaemonStatus.from_payload(resp)
        except (KeyError, TypeError, ValueError) as exc:
            raise IpcError(f"malformed reload payload: {exc}") from exc
    if resp_type == "error":
        raise IpcError(str(resp.get("message", "failed to reload config")))
    raise IpcError(f"unexpected response type: {resp_type!r}")


def find_my_ime_cli(script_path: Optional[Path] = None) -> Optional[Path]:
    """Finds the `my-ime` CLI binary next to the app, in repo target/, or on $PATH."""
    candidates: list[Path] = []
    if script_path is not None:
        resolved = script_path.resolve()
        # Installed sibling (e.g. /usr/local/bin/my-ime-settings -> /usr/local/bin/my-ime)
        candidates.append(resolved.parent / "my-ime")
        # Repo layout: <repo>/apps/settings/my-ime-settings -> <repo>/target/{release,debug}/my-ime
        for parent in resolved.parents:
            if (parent / "Cargo.toml").is_file():
                candidates.append(parent / "target" / "release" / "my-ime")
                candidates.append(parent / "target" / "debug" / "my-ime")
                break
    else:
        here = Path(__file__).resolve()
        for parent in here.parents:
            if (parent / "Cargo.toml").is_file():
                candidates.append(parent / "target" / "release" / "my-ime")
                candidates.append(parent / "target" / "debug" / "my-ime")
                break

    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate

    found = shutil.which("my-ime")
    return Path(found) if found else None


def run_cli_action(
    action: str,
    socket_dir: Path,
    config_path: Path,
    script_path: Optional[Path] = None,
) -> tuple[bool, str]:
    """Runs `my-ime start` or `my-ime restart` and returns (ok, output_message)."""
    if action not in {"start", "restart"}:
        return False, f"unsupported action: {action}"

    cli = find_my_ime_cli(script_path)
    if cli is None:
        return (
            False,
            "Could not find `my-ime` CLI binary on PATH or in target/release",
        )

    cmd = [
        str(cli),
        "--socket-dir",
        str(socket_dir),
        "--config",
        str(config_path),
        action,
    ]
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=10.0,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return False, f"failed to run `my-ime {action}`: {exc}"

    output = (proc.stdout or proc.stderr or "").strip()
    if proc.returncode == 0:
        return True, output or f"Daemon {action} succeeded"
    return False, output or f"`my-ime {action}` exited with code {proc.returncode}"
