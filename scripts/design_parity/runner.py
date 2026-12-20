"""Subprocess and isolated Xvfb orchestration for Akort Desktop design parity."""

from __future__ import annotations

import fcntl
import os
import select
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from pathlib import Path
from types import TracebackType
from typing import IO, Any

from .manifest import (
    MAX_DIM,
    MIN_DIM,
    Dimensions,
    ManifestError,
    ScreenConfig,
    png_dimensions,
    validate_backend_and_seed,
)

_MAX_OUTPUT_CHARS = 800
_XVFB_DISPLAYFD_SLICE_SECS = 0.1
_XVFB_MAX_ATTEMPTS = 10
_XVFB_STOP_WAIT_SECS = 2.0
_XVFB_MAX_DISPLAYFD_BYTES = 64
_DEFAULT_ICD_DIR = Path("/usr/share/vulkan/icd.d")
_DEFAULT_X11_DIR = Path("/tmp/.X11-unix")
_DEFAULT_LOCK_DIR = Path("/tmp")


class RunnerError(RuntimeError):
    """Raised when an export, Xvfb session, or desktop capture step fails."""


@contextmanager
def screen_artifact_lock(out_dir: Path, screen_id: str) -> Iterator[None]:
    out_dir.mkdir(parents=True, exist_ok=True)
    lock_path = out_dir / f".{screen_id}.lock"
    fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(fd, fcntl.LOCK_UN)
    finally:
        os.close(fd)


def _is_executable_file(path: Path) -> bool:
    return path.is_file() and os.access(path, os.X_OK)


def _decode_stream(data: str | bytes | None) -> str:
    if data is None:
        return ""
    if isinstance(data, bytes):
        return data.decode("utf-8", errors="replace")
    return data


def _format_output(stdout: str | bytes | None, stderr: str | bytes | None) -> str:
    err_text = _decode_stream(stderr).strip()
    out_text = _decode_stream(stdout).strip()
    parts: list[str] = []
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


def _resolve_explicit_bin(
    value: Path | str,
    label: str,
    *,
    which: Callable[[str], str | None],
) -> Path:
    raw = os.fspath(value).strip()
    if not raw:
        raise RunnerError(f"{label} is empty")
    has_sep = os.sep in raw or (bool(os.altsep) and os.altsep in raw)
    if has_sep or raw.startswith("."):
        path = Path(raw).expanduser().resolve()
    else:
        found = which(raw)
        if found is None:
            raise RunnerError(f"{label} not found or not executable: {raw}")
        path = Path(found)
    if not _is_executable_file(path):
        raise RunnerError(f"{label} not found or not executable: {path}")
    return path


def _allocate_staging_png(target_png: Path) -> Path:
    with tempfile.NamedTemporaryFile(
        dir=target_png.parent,
        prefix=f".{target_png.stem}.",
        suffix=".tmp.png",
        delete=False,
    ) as tmp:
        return Path(tmp.name)


def validate_png_file(path: Path) -> Dimensions:
    try:
        dims = png_dimensions(path)
    except ManifestError as exc:
        raise RunnerError(str(exc)) from exc
    from PIL import Image

    try:
        with Image.open(path) as img:
            img.load()
            actual = Dimensions(width=img.width, height=img.height)
    except (OSError, SyntaxError, ValueError, Image.DecompressionBombError) as exc:
        raise RunnerError(f"invalid or truncated PNG {path}: {exc}") from exc
    if actual != dims:
        raise RunnerError(f"PNG dimension mismatch in {path}: header={dims}, decoded={actual}")
    return actual


def _read_stderr_detail(stderr_file: IO[bytes]) -> str:
    stderr_file.seek(0)
    data = stderr_file.read(_MAX_OUTPUT_CHARS * 4)
    return _format_output(None, data)


def _validate_bounds(size: Dimensions, label: str) -> None:
    if not (MIN_DIM <= size.width <= MAX_DIM and MIN_DIM <= size.height <= MAX_DIM):
        raise RunnerError(
            f"{label}: size {size} is outside akort-desktop bounds {MIN_DIM}..={MAX_DIM}"
        )


def resolve_openpencil_bin(
    explicit: Path | str | None = None,
    *,
    env: Mapping[str, str] | None = None,
    which: Callable[[str], str | None] = shutil.which,
    home: Path | None = None,
) -> Path:
    if explicit is not None:
        return _resolve_explicit_bin(explicit, "openpencil binary", which=which)

    env_map = os.environ if env is None else env
    env_bin = env_map.get("OPENPENCIL_BIN")
    if env_bin:
        return _resolve_explicit_bin(env_bin, "OPENPENCIL_BIN", which=which)

    found = which("openpencil")
    if found is not None:
        candidate = Path(found)
        if _is_executable_file(candidate):
            return candidate

    local_bin = (Path.home() if home is None else home) / ".local" / "bin" / "openpencil"
    if _is_executable_file(local_bin):
        return local_bin

    raise RunnerError(
        "openpencil binary not found; pass --openpencil-bin, set OPENPENCIL_BIN, "
        "or install openpencil in PATH or ~/.local/bin/openpencil"
    )


def resolve_desktop_bin(
    repo_root: Path,
    explicit: Path | str | None = None,
    *,
    env: Mapping[str, str] | None = None,
    which: Callable[[str], str | None] = shutil.which,
    home: Path | None = None,
) -> Path:
    if explicit is not None:
        return _resolve_explicit_bin(explicit, "akort-desktop binary", which=which)

    env_map = os.environ if env is None else env
    env_bin = env_map.get("AKORT_DESKTOP_BIN")
    if env_bin:
        return _resolve_explicit_bin(env_bin, "AKORT_DESKTOP_BIN", which=which)

    for candidate in (
        repo_root / "target" / "release" / "akort-desktop",
        repo_root / "target" / "debug" / "akort-desktop",
    ):
        if _is_executable_file(candidate):
            return candidate

    found = which("akort-desktop")
    if found is not None:
        candidate = Path(found)
        if _is_executable_file(candidate):
            return candidate

    local_bin = (Path.home() if home is None else home) / ".local" / "bin" / "akort-desktop"
    if _is_executable_file(local_bin):
        return local_bin

    raise RunnerError(
        "akort-desktop binary not found; build target/release/akort-desktop, "
        "pass --desktop-bin, or set AKORT_DESKTOP_BIN"
    )


def detect_lavapipe_icd(*, icd_dir: Path = _DEFAULT_ICD_DIR) -> Path | None:
    preferred = icd_dir / "lvp_icd.json"
    if preferred.is_file():
        return preferred
    for candidate in sorted(icd_dir.glob("lvp_icd*.json")):
        if candidate.is_file():
            return candidate
    return None


def build_export_command(
    openpencil_bin: Path,
    fig_path: Path,
    out_png: Path,
    screen: ScreenConfig,
) -> list[str]:
    targets = [
        ("--node", screen.node),
        ("--page", screen.page),
        ("--page-id", screen.page_id),
    ]
    selected_targets = [(flag, value) for flag, value in targets if value is not None]
    if len(selected_targets) > 1:
        flags = ", ".join(flag for flag, _ in selected_targets)
        raise RunnerError(f"screen '{screen.id}': mutually exclusive export targets set: {flags}")

    cmd = [
        str(openpencil_bin),
        "export",
        str(fig_path),
        "-f",
        "png",
        "-s",
        screen.scale_arg(),
        "--font-policy",
        screen.font_policy,
        "-o",
        str(out_png),
    ]
    if selected_targets:
        flag, value = selected_targets[0]
        cmd.extend([flag, value])
    return cmd


def export_screen(
    screen: ScreenConfig,
    repo_root: Path,
    out_png: Path,
    *,
    openpencil_bin: Path | str | None = None,
    timeout_secs: float = 60.0,
) -> Dimensions:
    target_png = Path(out_png)
    # Remove any prior output before preflight so failures cannot leave stale refs behind.
    target_png.unlink(missing_ok=True)

    try:
        fig_path = screen.fig_path(repo_root)
    except ManifestError as exc:
        raise RunnerError(str(exc)) from exc
    if not fig_path.is_file():
        raise RunnerError(f"screen '{screen.id}': fig file not found: {fig_path}")

    resolved_bin = resolve_openpencil_bin(openpencil_bin)
    target_png.parent.mkdir(parents=True, exist_ok=True)
    staging_png = _allocate_staging_png(target_png)

    try:
        cmd = build_export_command(resolved_bin, fig_path, staging_png, screen)
        try:
            proc = subprocess.run(
                cmd,
                capture_output=True,
                text=True,
                stdin=subprocess.DEVNULL,
                timeout=timeout_secs,
            )
        except subprocess.TimeoutExpired as exc:
            detail = _format_output(exc.stdout, exc.stderr)
            raise RunnerError(
                f"screen '{screen.id}': openpencil export timed out after {timeout_secs:g}s: "
                f"{shlex.join(cmd)}{detail}"
            ) from exc
        except OSError as exc:
            raise RunnerError(
                f"screen '{screen.id}': failed to execute {shlex.join(cmd)}: {exc}"
            ) from exc

        if proc.returncode != 0:
            detail = _format_output(proc.stdout, proc.stderr)
            raise RunnerError(
                f"screen '{screen.id}': openpencil export failed (exit {proc.returncode}): "
                f"{shlex.join(cmd)}{detail}"
            )

        if screen.font_policy == "warn" and proc.stderr and proc.stderr.strip():
            print(proc.stderr.rstrip("\n"), file=sys.stderr)

        try:
            actual = validate_png_file(staging_png)
        except RunnerError as exc:
            raise RunnerError(f"screen '{screen.id}': {exc}") from exc

        if screen.size is not None and actual != screen.size:
            raise RunnerError(
                f"screen '{screen.id}': exported PNG size {actual} does not match manifest size {screen.size}"
            )
        _validate_bounds(actual, f"screen '{screen.id}' exported PNG")
        os.replace(staging_png, target_png)
        return actual
    finally:
        staging_png.unlink(missing_ok=True)


def pick_free_display(
    start: int = 100,
    end: int = 300,
    *,
    x11_dir: Path = _DEFAULT_X11_DIR,
    lock_dir: Path = _DEFAULT_LOCK_DIR,
) -> int:
    if start < 100:
        raise RunnerError(f"display search start must be >= 100 to avoid :0 and :99, got {start}")
    if end <= start:
        raise RunnerError(f"display range [{start}, {end}) is empty")

    for num in range(start, end):
        if num in (0, 99):
            continue
        if not (x11_dir / f"X{num}").exists() and not (lock_dir / f".X{num}-lock").exists():
            return num

    raise RunnerError(f"no free X11 display found in range :{start}..:{end - 1}")


def _stop_process(proc: subprocess.Popen[bytes]) -> None:
    try:
        if proc.poll() is None:
            try:
                proc.terminate()
            except ProcessLookupError:
                return
            try:
                proc.wait(timeout=_XVFB_STOP_WAIT_SECS)
            except subprocess.TimeoutExpired:
                pass
        if proc.poll() is None:
            try:
                proc.kill()
            except ProcessLookupError:
                return
            try:
                proc.wait(timeout=_XVFB_STOP_WAIT_SECS)
            except subprocess.TimeoutExpired:
                pass
    finally:
        if proc.poll() is None:
            try:
                proc.kill()
            except ProcessLookupError:
                pass
            try:
                proc.wait(timeout=_XVFB_STOP_WAIT_SECS)
            except subprocess.TimeoutExpired:
                pass
        for stream in (proc.stdout, proc.stderr):
            if stream is not None:
                stream.close()


class XvfbSession:
    def __init__(
        self,
        width: int,
        height: int,
        *,
        xvfb_bin: str | None = None,
        startup_timeout: float = 5.0,
        start_display: int = 100,
        end_display: int = 300,
        x11_dir: Path = _DEFAULT_X11_DIR,
        lock_dir: Path = _DEFAULT_LOCK_DIR,
    ) -> None:
        if width <= 0 or height <= 0:
            raise RunnerError(f"Xvfb dimensions must be positive, got {width}x{height}")
        if startup_timeout <= 0:
            raise RunnerError(f"Xvfb startup_timeout must be > 0, got {startup_timeout}")
        self.width = width
        self.height = height
        self._explicit_xvfb_bin = xvfb_bin
        self.startup_timeout = startup_timeout
        self._start_display = start_display
        self._end_display = end_display
        self._x11_dir = x11_dir
        self._lock_dir = lock_dir
        self._proc: subprocess.Popen[bytes] | None = None
        self.display: str | None = None
        self._stderr_file: IO[bytes] | None = None
        self._prev_sigterm: Any = None
        self._installed_sigterm = False

    def _resolve_xvfb_bin(self) -> str:
        if self._explicit_xvfb_bin is not None:
            return str(_resolve_explicit_bin(self._explicit_xvfb_bin, "Xvfb binary", which=shutil.which))
        found = shutil.which("Xvfb")
        if found is None:
            raise RunnerError("Xvfb binary not found on PATH")
        return found

    def _install_sigterm_handler(self) -> None:
        if threading.current_thread() is not threading.main_thread():
            return
        self._prev_sigterm = signal.getsignal(signal.SIGTERM)
        self._installed_sigterm = True

        def _handle_sigterm(signum: int, _frame: Any) -> None:
            self._teardown()
            raise SystemExit(128 + signum)

        signal.signal(signal.SIGTERM, _handle_sigterm)

    def _teardown(self) -> None:
        if self._installed_sigterm:
            prev = self._prev_sigterm
            self._prev_sigterm = None
            self._installed_sigterm = False
            if prev is not None and threading.current_thread() is threading.main_thread():
                signal.signal(signal.SIGTERM, prev)
        proc = self._proc
        self._proc = None
        self.display = None
        stderr_file = self._stderr_file
        self._stderr_file = None
        try:
            if proc is not None:
                _stop_process(proc)
        finally:
            if stderr_file is not None:
                stderr_file.close()

    def __enter__(self) -> XvfbSession:
        resolved_bin = self._resolve_xvfb_bin()
        next_start = self._start_display
        last_error = "no attempts executed"

        self._install_sigterm_handler()
        try:
            for _ in range(_XVFB_MAX_ATTEMPTS):
                display_num = pick_free_display(
                    start=next_start,
                    end=self._end_display,
                    x11_dir=self._x11_dir,
                    lock_dir=self._lock_dir,
                )
                next_start = display_num + 1
                display = f":{display_num}"
                rfd, wfd = os.pipe()
                wfd_closed = False
                stderr_file: IO[bytes] | None = None
                keep_stderr = False
                proc: subprocess.Popen[bytes] | None = None

                try:
                    stderr_file = tempfile.TemporaryFile()
                    cmd = [
                        resolved_bin,
                        display,
                        "-displayfd",
                        str(wfd),
                        "-screen",
                        "0",
                        f"{self.width}x{self.height}x24",
                        "-nolisten",
                        "tcp",
                        "-noreset",
                    ]
                    try:
                        proc = subprocess.Popen(
                            cmd,
                            stdin=subprocess.DEVNULL,
                            stdout=subprocess.DEVNULL,
                            stderr=stderr_file,
                            pass_fds=(wfd,),
                        )
                        self._proc = proc
                        self._stderr_file = stderr_file
                    except OSError as exc:
                        raise RunnerError(f"failed to spawn {shlex.join(cmd)}: {exc}") from exc
                    finally:
                        if not wfd_closed:
                            wfd_closed = True
                            os.close(wfd)

                    deadline = time.monotonic() + self.startup_timeout
                    buf = bytearray()
                    while b"\n" not in buf:
                        remaining = deadline - time.monotonic()
                        if remaining <= 0:
                            _stop_process(proc)
                            detail = _read_stderr_detail(stderr_file)
                            self._proc = None
                            self._stderr_file = None
                            raise RunnerError(
                                f"Xvfb {display} did not become ready within {self.startup_timeout:g}s{detail}"
                            )
                        ready, _, _ = select.select([rfd], [], [], min(_XVFB_DISPLAYFD_SLICE_SECS, remaining))
                        if ready:
                            chunk = os.read(rfd, _XVFB_MAX_DISPLAYFD_BYTES)
                            if not chunk:
                                exit_code = proc.poll()
                                if exit_code is None:
                                    try:
                                        exit_code = proc.wait(timeout=0.5)
                                    except subprocess.TimeoutExpired:
                                        exit_code = None
                                detail = _read_stderr_detail(stderr_file)
                                _stop_process(proc)
                                self._proc = None
                                self._stderr_file = None
                                if exit_code is not None:
                                    last_error = f"Xvfb {display} exited with code {exit_code}{detail}"
                                    proc = None
                                    break
                                raise RunnerError(
                                    f"Xvfb {display} closed -displayfd without reporting a display{detail}"
                                )
                            buf.extend(chunk)
                            if len(buf) > _XVFB_MAX_DISPLAYFD_BYTES:
                                _stop_process(proc)
                                self._proc = None
                                self._stderr_file = None
                                raise RunnerError(
                                    f"Xvfb {display} returned oversized -displayfd output: {bytes(buf)!r}"
                                )
                            continue

                        exit_code = proc.poll()
                        if exit_code is not None:
                            detail = _read_stderr_detail(stderr_file)
                            last_error = f"Xvfb {display} exited with code {exit_code}{detail}"
                            _stop_process(proc)
                            self._proc = None
                            self._stderr_file = None
                            proc = None
                            break

                    if proc is None:
                        continue

                    raw_line = bytes(buf).split(b"\n", 1)[0].decode("ascii", errors="replace").strip()
                    try:
                        reported = int(raw_line)
                    except ValueError as exc:
                        detail = _read_stderr_detail(stderr_file)
                        _stop_process(proc)
                        self._proc = None
                        self._stderr_file = None
                        raise RunnerError(
                            f"Xvfb {display} reported invalid display {raw_line!r} via -displayfd{detail}"
                        ) from exc
                    if reported != display_num:
                        _stop_process(proc)
                        self._proc = None
                        self._stderr_file = None
                        raise RunnerError(
                            f"Xvfb {display} reported mismatched display :{reported} via -displayfd"
                        )
                    if proc.poll() is not None:
                        detail = _read_stderr_detail(stderr_file)
                        last_error = f"Xvfb {display} exited with code {proc.returncode}{detail}"
                        _stop_process(proc)
                        self._proc = None
                        self._stderr_file = None
                        continue

                    self.display = display
                    keep_stderr = True
                    return self
                finally:
                    if not wfd_closed:
                        wfd_closed = True
                        os.close(wfd)
                    os.close(rfd)
                    if stderr_file is not None and not keep_stderr:
                        if self._stderr_file is stderr_file:
                            self._stderr_file = None
                        if not stderr_file.closed:
                            stderr_file.close()

            raise RunnerError(
                f"failed to start Xvfb after {_XVFB_MAX_ATTEMPTS} attempts; last error: {last_error}"
            )
        except BaseException:
            self._teardown()
            raise

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        self._teardown()


def build_capture_env(
    display: str,
    *,
    base_env: Mapping[str, str] | None = None,
    vk_icd: Path | str | None = None,
    use_lavapipe: bool = True,
    icd_detector: Callable[[], Path | None] = detect_lavapipe_icd,
) -> dict[str, str]:
    env = dict(os.environ if base_env is None else base_env)
    env.pop("WAYLAND_DISPLAY", None)
    env.pop("WAYLAND_SOCKET", None)
    env["DISPLAY"] = display

    if vk_icd is not None:
        icd_str = str(vk_icd)
        env["VK_ICD_FILENAMES"] = icd_str
        env["VK_DRIVER_FILES"] = icd_str
    elif use_lavapipe and not env.get("VK_ICD_FILENAMES") and not env.get("VK_DRIVER_FILES"):
        detected = icd_detector()
        if detected is not None:
            icd_str = str(detected)
            env["VK_ICD_FILENAMES"] = icd_str
            env["VK_DRIVER_FILES"] = icd_str

    return env


def build_capture_command(
    desktop_bin: Path,
    screen: ScreenConfig,
    size: Dimensions,
    state_dir: Path,
    out_png: Path,
) -> list[str]:
    cmd = [
        str(desktop_bin),
        "--backend",
        screen.backend,
        "--state-dir",
        str(state_dir),
        "--size",
        str(size),
        "--view",
        screen.view,
        "--screenshot",
        str(out_png),
    ]
    if screen.mode is not None:
        cmd.extend(["--mode", screen.mode])
    if screen.seed_atlas:
        cmd.append("--seed-atlas")
    return cmd


def capture_screen(
    screen: ScreenConfig,
    repo_root: Path,
    size: Dimensions,
    out_png: Path,
    *,
    desktop_bin: Path | str | None = None,
    vk_icd: Path | str | None = None,
    use_lavapipe: bool = True,
    timeout_secs: float = 90.0,
) -> Dimensions:
    target_png = Path(out_png)
    # Remove any prior output before preflight so failures cannot leave stale captures behind.
    target_png.unlink(missing_ok=True)

    _validate_bounds(size, f"screen '{screen.id}' capture request")
    try:
        validate_backend_and_seed(screen.backend, screen.seed_atlas, f"screen '{screen.id}'")
    except ManifestError as exc:
        raise RunnerError(str(exc)) from exc

    if shutil.which("import") is None:
        raise RunnerError(
            "ImageMagick 'import' binary not found on PATH; required by akort-desktop X11 capture"
        )

    if vk_icd is not None and not Path(vk_icd).is_file():
        raise RunnerError(f"Vulkan ICD file not found: {vk_icd}")

    resolved_bin = resolve_desktop_bin(repo_root, desktop_bin)
    target_png.parent.mkdir(parents=True, exist_ok=True)
    staging_png = _allocate_staging_png(target_png)

    try:
        with (
            tempfile.TemporaryDirectory(prefix="akort-parity-state-") as state_dir_str,
            XvfbSession(size.width, size.height) as xvfb,
        ):
            assert xvfb.display is not None
            env = build_capture_env(xvfb.display, vk_icd=vk_icd, use_lavapipe=use_lavapipe)
            cmd = build_capture_command(resolved_bin, screen, size, Path(state_dir_str), staging_png)
            try:
                proc = subprocess.run(
                    cmd,
                    env=env,
                    capture_output=True,
                    text=True,
                    stdin=subprocess.DEVNULL,
                    timeout=timeout_secs,
                )
            except subprocess.TimeoutExpired as exc:
                detail = _format_output(exc.stdout, exc.stderr)
                raise RunnerError(
                    f"screen '{screen.id}': akort-desktop capture timed out after {timeout_secs:g}s: "
                    f"{shlex.join(cmd)}{detail}"
                ) from exc
            except OSError as exc:
                raise RunnerError(
                    f"screen '{screen.id}': failed to execute {shlex.join(cmd)}: {exc}"
                ) from exc

            if proc.returncode != 0:
                detail = _format_output(proc.stdout, proc.stderr)
                raise RunnerError(
                    f"screen '{screen.id}': akort-desktop capture failed (exit {proc.returncode}): "
                    f"{shlex.join(cmd)}{detail}"
                )

        try:
            actual = validate_png_file(staging_png)
        except RunnerError as exc:
            raise RunnerError(f"screen '{screen.id}': {exc}") from exc

        if actual != size:
            raise RunnerError(
                f"screen '{screen.id}': captured PNG size {actual} does not match expected size {size}"
            )
        os.replace(staging_png, target_png)
        return actual
    finally:
        staging_png.unlink(missing_ok=True)
