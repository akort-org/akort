"""Shared error type, output formatting and bounded execution for external design tools."""

from __future__ import annotations

import os
import re
import signal
import subprocess
import threading
from collections.abc import Iterator, Sequence
from contextlib import contextmanager
from pathlib import Path
from typing import Any

_MAX_OUTPUT_CHARS = 800
_KILL_DRAIN_SECS = 2.0
_STAGING_PNG_PATH_RE = re.compile(r"(?:[^\s'\"()]+/)?\.[A-Za-z0-9._-]+\.tmp\.png")
_TEMP_PARITY_DIR_RE = re.compile(
    r"(?:[^\s'\"()]+/)?akort-parity-(?:akd|op|state)-[A-Za-z0-9_.-]+"
)
_STAGING_SEG_RE = re.compile(r"(?:[^\s'\"()]+/)?\.staging\.[A-Za-z0-9_.-]+")


class RunnerError(RuntimeError):
    """Raised when an export, Xvfb session, or desktop capture step fails."""

    def __init__(self, message: str, *, diagnostic: str | None = None) -> None:
        super().__init__(message)
        self.diagnostic = diagnostic if diagnostic is not None else message


def scrub_ephemeral_paths(
    text: str,
    *,
    staging_paths: Sequence[Path] = (),
    temp_dirs: Sequence[Path] = (),
) -> str:
    if not text:
        return text
    out = text
    replacements: list[tuple[str, str]] = []
    for path in staging_paths:
        for variant in {str(path), str(path.resolve())}:
            if variant:
                replacements.append((variant, "<staging-png>"))
    for path in temp_dirs:
        for variant in {str(path), str(path.resolve())}:
            if variant:
                replacements.append((variant, "<tmp-dir>"))
    for needle, token in sorted(replacements, key=lambda item: len(item[0]), reverse=True):
        out = out.replace(needle, token)
    out = _STAGING_PNG_PATH_RE.sub("<staging-png>", out)
    out = _TEMP_PARITY_DIR_RE.sub("<tmp-dir>", out)
    out = _STAGING_SEG_RE.sub("<staging>", out)
    return out


def _decode_stream(data: str | bytes | None) -> str:
    if data is None:
        return ""
    return data.decode("utf-8", errors="replace") if isinstance(data, bytes) else data


def _format_output(stdout: str | bytes | None, stderr: str | bytes | None) -> str:
    parts = []
    err_text, out_text = _decode_stream(stderr).strip(), _decode_stream(stdout).strip()
    if err_text:
        parts.append(f"stderr: {err_text}")
    if out_text:
        parts.append(f"stdout: {out_text}")
    if not parts:
        return ""
    combined = " | ".join(parts)
    if len(combined) > _MAX_OUTPUT_CHARS:
        combined = combined[: _MAX_OUTPUT_CHARS - 3] + "..."
    return f" ({combined})"


def _kill_group(proc: subprocess.Popen[bytes]) -> None:
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        proc.kill()


class _GroupGuard:
    """Turns SIGTERM into SystemExit, held back until the spawned process is known and can be killed."""

    def __init__(self) -> None:
        self._armed = False
        self._pending: int | None = None

    def on_signal(self, signum: int, _frame: Any) -> None:
        self._pending = signum
        if self._armed:
            raise SystemExit(128 + signum)

    def arm(self) -> None:
        self._armed = True
        self.raise_pending()

    def raise_pending(self) -> None:
        if self._pending is not None:
            raise SystemExit(128 + self._pending)


@contextmanager
def _guard_sigterm() -> Iterator[_GroupGuard]:
    guard = _GroupGuard()
    if threading.current_thread() is not threading.main_thread():
        yield guard
        return
    previous = signal.signal(signal.SIGTERM, guard.on_signal)
    try:
        yield guard
    finally:
        signal.signal(signal.SIGTERM, signal.SIG_DFL if previous is None else previous)


def run_bounded(cmd: Sequence[str], timeout_secs: float) -> subprocess.CompletedProcess[str]:
    """Run a command in its own process group; a timeout or SIGTERM ends the whole group."""
    with _guard_sigterm() as guard:
        try:
            proc = subprocess.Popen(
                list(cmd),
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                start_new_session=True,
            )
        except OSError:
            guard.raise_pending()
            raise
        with proc:
            try:
                guard.arm()
                out, err = proc.communicate(timeout=timeout_secs)
            except BaseException:
                _kill_group(proc)
                try:
                    proc.communicate(timeout=_KILL_DRAIN_SECS)
                except subprocess.TimeoutExpired:
                    for stream in (proc.stdout, proc.stderr):
                        if stream is not None:
                            stream.close()
                raise
    return subprocess.CompletedProcess(list(cmd), proc.returncode, _decode_stream(out), _decode_stream(err))
