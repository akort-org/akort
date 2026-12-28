"""Minimum akort-design version gate."""

from __future__ import annotations

import re
import subprocess
from pathlib import Path
from typing import NamedTuple

from .tool_process import RunnerError, _format_output, run_bounded

MIN_AKORT_DESIGN_VERSION = (1, 1, 0)
VERSION_PROBE_TIMEOUT_SECS = 10.0

_NUM = r"(0|[1-9][0-9]{0,8})"
_IDENTS = r"[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*"
_PRE_IDENT = r"(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
_VERSION_RE = re.compile(
    rf"akort-design ({_NUM}\.{_NUM}\.{_NUM}(?:-(?P<pre>{_PRE_IDENT}(?:\.{_PRE_IDENT})*))?(?:\+{_IDENTS})?)"
)


class AkortDesignTool(NamedTuple):
    path: Path
    version: str


_verified: dict[tuple[str, int, int, int, int, int], str] = {}


def minimum_version_text() -> str:
    return ".".join(map(str, MIN_AKORT_DESIGN_VERSION))


def _rejected(path: Path, reported: str) -> RunnerError:
    minimum = minimum_version_text()
    return RunnerError(
        f"akort-design binary {path} {reported}; akort-design >= {minimum} is required. "
        "Install it with `cargo install --git https://github.com/akort-org/akort-design "
        f"--tag v{minimum} --locked --no-default-features --bin akort-design`, "
        "or select another binary with --akort-design-bin or AKORT_DESIGN_BIN"
    )


def _probe_version(path: Path, timeout_secs: float) -> str:
    try:
        proc = run_bounded([str(path), "--version"], timeout_secs)
    except subprocess.TimeoutExpired as exc:
        raise _rejected(path, f"did not answer --version within {timeout_secs:.3g}s") from exc
    except OSError as exc:
        raise _rejected(path, f"could not be executed: {exc}") from exc
    if proc.returncode != 0:
        detail = _format_output(proc.stdout, proc.stderr)
        raise _rejected(path, f"failed on --version with exit {proc.returncode}{detail}")
    match = _VERSION_RE.fullmatch(proc.stdout.strip())
    if match is None:
        detail = _format_output(proc.stdout, proc.stderr) or " (no output)"
        raise _rejected(path, f"reported an unrecognized version{detail}")
    version = match.group(1)
    numbers = (int(match.group(2)), int(match.group(3)), int(match.group(4)))
    if (numbers, match.group("pre") is None) < (MIN_AKORT_DESIGN_VERSION, True):
        raise _rejected(path, f"reported version {version}")
    return version


def require_min_version(path: Path, *, timeout_secs: float | None = None) -> AkortDesignTool:
    """Return the verified tool, or raise RunnerError; only successes are cached, per file identity."""
    try:
        resolved = path.resolve(strict=True)
        stat = resolved.stat()
    except OSError as exc:
        raise _rejected(path, f"could not be read: {exc}") from exc
    # ctime and inode catch a replacement that keeps the old size and mtime.
    key = (str(resolved), stat.st_dev, stat.st_ino, stat.st_ctime_ns, stat.st_mtime_ns, stat.st_size)
    version = _verified.get(key)
    if version is None:
        limit = VERSION_PROBE_TIMEOUT_SECS
        if timeout_secs is not None:
            limit = max(0.0, min(limit, timeout_secs))
        version = _verified[key] = _probe_version(path, limit)
    return AkortDesignTool(path, version)
