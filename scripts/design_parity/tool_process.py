"""Shared error type, output formatting and bounded execution for external design tools."""

from __future__ import annotations

import os
import re
import signal
import subprocess
from collections.abc import Sequence
from pathlib import Path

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


def run_bounded(cmd: Sequence[str], timeout_secs: float) -> subprocess.CompletedProcess[str]:
    """Run a command in its own process group, so a timeout also ends children that hold its pipes."""
    proc = subprocess.Popen(
        list(cmd),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        start_new_session=True,
    )
    with proc:
        try:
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
