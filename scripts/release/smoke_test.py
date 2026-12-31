#!/usr/bin/env python3
"""Unpack one native archive, check its binaries and sizes, then start and stop its akortd."""

from __future__ import annotations

import argparse
import os
import queue
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from pathlib import Path

BINARIES = ("akortd", "akort-desktop", "akort-mcp-bridge", "akort-browser-host", "akort-shim")
SIZE_LIMITS = {"akortd": 115_000_000, "akort-desktop": 105_000_000}
READY_PREFIX = "akortd ready"
TIME_LIMIT = 30.0


class SmokeError(Exception):
    pass


def unpack(archive: Path, folder: str, destination: Path) -> Path:
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        files = sorted(member.name for member in members if not member.isdir())
        expected = sorted(f"{folder}/{name}" for name in BINARIES)
        if files != expected:
            raise SmokeError(f"{archive.name} holds {files}, expected {expected}")
        for member in members:
            if not member.isdir() and not (member.isreg() and member.mode & 0o111):
                raise SmokeError(f"{member.name} is not an executable file")
        tar.extractall(destination, filter="data")
    return destination / folder


def check_sizes(binaries: Path, limits: dict[str, int]) -> None:
    for name, limit in limits.items():
        size = (binaries / name).stat().st_size
        print(f"{name}: {size} bytes, limit {limit}")
        if size > limit:
            raise SmokeError(f"{name} is {size} bytes, over the limit of {limit}")


def check_image_id(akortd: Path, version: str, source_sha: str, env: dict[str, str]) -> None:
    try:
        result = subprocess.run(
            [str(akortd), "--image-id"], env=env, capture_output=True, text=True, timeout=TIME_LIMIT
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise SmokeError(f"akortd --image-id did not run: {exc}") from exc
    expected = f"{version} {source_sha}"
    if result.returncode != 0 or result.stdout.strip() != expected:
        raise SmokeError(
            f"akortd --image-id exited {result.returncode} with {result.stdout.strip()!r}, "
            f"expected {expected!r}: {result.stderr.strip()}"
        )


def wait_ready(lines: queue.Queue[str | None], limit: float) -> None:
    deadline = time.monotonic() + limit
    while True:
        try:
            line = lines.get(timeout=max(0.0, deadline - time.monotonic()))
        except queue.Empty:
            raise SmokeError(f"akortd was not ready within {limit:g} s") from None
        if line is None:
            raise SmokeError("akortd ended before it was ready")
        if line.startswith(READY_PREFIX):
            return


def start_and_stop(akortd: Path, home: Path, env: dict[str, str], limit: float = TIME_LIMIT) -> None:
    log = home / "akortd.log"
    lines: queue.Queue[str | None] = queue.Queue()
    with log.open("w", encoding="utf-8") as stderr:
        process = subprocess.Popen(
            [str(akortd), "--state-dir", str(home / "state"), "--update-check-interval-secs", "0"],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=stderr,
            text=True,
        )

    def read_stdout() -> None:
        for line in process.stdout:
            lines.put(line)
        lines.put(None)

    reader = threading.Thread(target=read_stdout, daemon=True)
    reader.start()
    try:
        wait_ready(lines, limit)
        process.terminate()
        try:
            code = process.wait(timeout=limit)
        except subprocess.TimeoutExpired:
            raise SmokeError(f"akortd did not stop within {limit:g} s of SIGTERM") from None
        if code != 0:
            raise SmokeError(f"akortd exited {code} after SIGTERM")
    except SmokeError:
        tail = "\n".join(log.read_text(encoding="utf-8", errors="replace").splitlines()[-60:])
        print(f"---- akortd log ----\n{tail}\n---- end ----", file=sys.stderr)
        raise
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        reader.join(timeout=5)
        process.stdout.close()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--target", required=True)
    parser.add_argument("--source-sha", required=True)
    args = parser.parse_args(argv)
    # Unix socket paths are limited to 104 bytes on macOS, whose default temporary folder is long.
    with tempfile.TemporaryDirectory(prefix="akort-smoke-", dir="/tmp") as tmp:
        home = Path(tmp)
        env = {"HOME": str(home), "PATH": "/usr/bin:/bin", "RUST_LOG": "info", "TMPDIR": os.fspath(home)}
        try:
            binaries = unpack(args.archive, f"akort-{args.version}-{args.target}", home)
            check_sizes(binaries, SIZE_LIMITS)
            check_image_id(binaries / "akortd", args.version, args.source_sha, env)
            start_and_stop(binaries / "akortd", home, env)
        except (SmokeError, tarfile.TarError, OSError) as exc:
            print(f"::error::smoke_test.py: {args.target}: {exc}", file=sys.stderr)
            return 1
    print(f"{args.target}: smoke test passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
