"""RunnerTests for Akort Desktop design parity tooling."""

from __future__ import annotations

import contextlib
import io
import os
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

_SCRIPTS_DIR = str(Path(__file__).resolve().parents[1])
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from design_parity import manifest, runner  # noqa: E402
from design_parity._test_support import (  # noqa: E402
    _make_screen,
    _solid_rgba,
    _write_rgba_png,
)


class RunnerTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="akort-runner-test-")
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _make_fake_exec(self, name: str) -> Path:
        path = self.tmp / name
        path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        path.chmod(0o755)
        return path

    def test_build_export_command_variants(self) -> None:
        op_bin = Path("/bin/openpencil")
        fig = Path("/repo/design/screens/imports.fig")
        out = Path("/tmp/imports.ref.png")

        base = runner.build_export_command(
            op_bin, fig, out, _make_screen(scale=2.0, font_policy="strict")
        )
        self.assertEqual(
            base,
            [
                str(op_bin),
                "export",
                str(fig),
                "-f",
                "png",
                "-s",
                "2",
                "--font-policy",
                "strict",
                "-o",
                str(out),
            ],
        )

        with_node = runner.build_export_command(op_bin, fig, out, _make_screen(node="12:34"))
        self.assertEqual(with_node[-2:], ["--node", "12:34"])
        self.assertIn(str(fig), with_node)

        with_page = runner.build_export_command(op_bin, fig, out, _make_screen(page="Main"))
        self.assertEqual(with_page[-2:], ["--page", "Main"])

        with_page_id = runner.build_export_command(op_bin, fig, out, _make_screen(page_id="0:1"))
        self.assertEqual(with_page_id[-2:], ["--page-id", "0:1"])

        with self.assertRaises(runner.RunnerError):
            runner.build_export_command(op_bin, fig, out, _make_screen(node="1:2", page="Main"))

    def test_export_screen_auto_size_mismatch_missing_fig_and_nonzero_exit(self) -> None:
        op_bin = self._make_fake_exec("openpencil")
        fig_rel = "design/screens/imports.fig"
        fig_path = self.tmp / fig_rel
        fig_path.parent.mkdir(parents=True, exist_ok=True)
        fig_path.write_bytes(b"fig")
        out_png = self.tmp / "out" / "imports.ref.png"

        def write_export(size: tuple[int, int]):
            def _fake_run(cmd, **_kwargs):
                out_idx = cmd.index("-o") + 1
                _write_rgba_png(Path(cmd[out_idx]), _solid_rgba(size[0], size[1], (0, 0, 0, 255)))
                return subprocess.CompletedProcess(cmd, 0, stdout="ok", stderr="")

            return _fake_run

        with mock.patch("subprocess.run", side_effect=write_export((800, 600))):
            dims = runner.export_screen(
                _make_screen(fig=fig_rel, size=None, engine="openpencil"),
                self.tmp,
                out_png,
                openpencil_bin=op_bin,
            )
        self.assertEqual(dims, manifest.Dimensions(800, 600))

        with mock.patch("subprocess.run", side_effect=write_export((800, 600))):
            with self.assertRaisesRegex(runner.RunnerError, "does not match manifest size"):
                runner.export_screen(
                    _make_screen(
                        fig=fig_rel,
                        size=manifest.Dimensions(1024, 768),
                        engine="openpencil",
                    ),
                    self.tmp,
                    out_png,
                    openpencil_bin=op_bin,
                )

        with self.assertRaisesRegex(runner.RunnerError, "fig file not found"):
            runner.export_screen(
                _make_screen(fig="missing.fig", engine="openpencil"),
                self.tmp,
                out_png,
                openpencil_bin=op_bin,
            )

        def _fail_run(cmd, **_kwargs):
            return subprocess.CompletedProcess(cmd, 2, stdout="", stderr="boom")

        with mock.patch("subprocess.run", side_effect=_fail_run):
            with self.assertRaisesRegex(runner.RunnerError, "boom"):
                runner.export_screen(
                    _make_screen(fig=fig_rel, size=None, engine="openpencil"),
                    self.tmp,
                    out_png,
                    openpencil_bin=op_bin,
                )

        def _noop_run(cmd, **_kwargs):
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        _write_rgba_png(out_png, _solid_rgba(400, 400, (1, 2, 3, 255)))
        with mock.patch("subprocess.run", side_effect=_noop_run):
            with self.assertRaises(runner.RunnerError):
                runner.export_screen(
                    _make_screen(fig=fig_rel, size=None, engine="openpencil"),
                    self.tmp,
                    out_png,
                    openpencil_bin=op_bin,
                )

    def test_build_capture_command(self) -> None:
        desktop = Path("/bin/akort-desktop")
        state = Path("/tmp/state")
        out = Path("/tmp/imports.app.png")
        size = manifest.Dimensions(1512, 960)

        cmd = runner.build_capture_command(
            desktop,
            _make_screen(backend="shadow", view="imports", mode="dense", seed_atlas=True),
            size,
            state,
            out,
        )
        self.assertEqual(
            cmd,
            [
                str(desktop),
                "--backend",
                "shadow",
                "--state-dir",
                str(state),
                "--size",
                "1512x960",
                "--view",
                "imports",
                "--screenshot",
                str(out),
                "--mode",
                "dense",
                "--seed-atlas",
            ],
        )

        no_optional = runner.build_capture_command(
            desktop,
            _make_screen(mode=None, seed_atlas=False),
            size,
            state,
            out,
        )
        self.assertNotIn("--mode", no_optional)
        self.assertNotIn("--seed-atlas", no_optional)

    def test_build_capture_env_strips_wayland_and_configures_vulkan(self) -> None:
        base = {
            "PATH": "/usr/bin",
            "WAYLAND_DISPLAY": "wayland-0",
            "WAYLAND_SOCKET": "5",
            "DISPLAY": ":0",
        }
        lvp = Path("/usr/share/vulkan/icd.d/lvp_icd.json")
        env = runner.build_capture_env(":105", base_env=base, icd_detector=lambda: lvp)
        self.assertNotIn("WAYLAND_DISPLAY", env)
        self.assertNotIn("WAYLAND_SOCKET", env)
        self.assertEqual(env["DISPLAY"], ":105")
        self.assertEqual(env["VK_ICD_FILENAMES"], str(lvp))
        self.assertEqual(env["VK_DRIVER_FILES"], str(lvp))

        custom = Path("/opt/custom_icd.json")
        env_custom = runner.build_capture_env(
            ":106",
            base_env={**base, "VK_ICD_FILENAMES": "/old.json"},
            vk_icd=custom,
            icd_detector=lambda: lvp,
        )
        self.assertEqual(env_custom["VK_ICD_FILENAMES"], str(custom))
        self.assertEqual(env_custom["VK_DRIVER_FILES"], str(custom))

        env_no_lvp = runner.build_capture_env(
            ":107", base_env=base, use_lavapipe=False, icd_detector=lambda: lvp
        )
        self.assertNotIn("VK_ICD_FILENAMES", env_no_lvp)
        self.assertNotIn("VK_DRIVER_FILES", env_no_lvp)

        env_existing = runner.build_capture_env(
            ":108",
            base_env={**base, "VK_DRIVER_FILES": "/preset.json"},
            icd_detector=lambda: lvp,
        )
        self.assertEqual(env_existing["VK_DRIVER_FILES"], "/preset.json")
        self.assertNotIn("VK_ICD_FILENAMES", env_existing)

    def test_pick_free_display_avoids_reserved_sockets_and_locks(self) -> None:
        x11_dir = self.tmp / "x11"
        lock_dir = self.tmp / "locks"
        x11_dir.mkdir()
        lock_dir.mkdir()
        (x11_dir / "X100").touch()
        (lock_dir / ".X101-lock").touch()

        picked = runner.pick_free_display(start=100, end=105, x11_dir=x11_dir, lock_dir=lock_dir)
        self.assertEqual(picked, 102)
        self.assertNotIn(picked, (0, 99))

        with self.assertRaises(runner.RunnerError):
            runner.pick_free_display(start=0, end=105, x11_dir=x11_dir, lock_dir=lock_dir)
        with self.assertRaises(runner.RunnerError):
            runner.pick_free_display(start=99, end=105, x11_dir=x11_dir, lock_dir=lock_dir)
        with self.assertRaises(runner.RunnerError):
            runner.pick_free_display(start=100, end=102, x11_dir=x11_dir, lock_dir=lock_dir)

    def test_xvfb_session_terminates_on_exception_and_closes_pipes(self) -> None:
        x11_dir = self.tmp / "x11"
        lock_dir = self.tmp / "locks"
        x11_dir.mkdir()
        lock_dir.mkdir()
        xvfb_bin = self._make_fake_exec("Xvfb")

        proc = mock.MagicMock()
        proc.poll.return_value = None
        proc.stdout = None
        proc.stderr = None
        captured_stderr_files: list[object] = []
        prev_handler = signal.getsignal(signal.SIGTERM)

        def _fake_popen(cmd, **kwargs):
            disp_num = cmd[1].lstrip(":")
            fd = int(cmd[cmd.index("-displayfd") + 1])
            os.write(fd, f"{disp_num}\n".encode("ascii"))
            captured_stderr_files.append(kwargs["stderr"])
            (x11_dir / f"X{disp_num}").touch()
            return proc

        def _terminate():
            proc.poll.return_value = -15

        proc.terminate.side_effect = _terminate

        with mock.patch("subprocess.Popen", side_effect=_fake_popen):
            with self.assertRaisesRegex(RuntimeError, "boom inside session"):
                with runner.XvfbSession(
                    800,
                    600,
                    xvfb_bin=str(xvfb_bin),
                    x11_dir=x11_dir,
                    lock_dir=lock_dir,
                ) as session:
                    self.assertEqual(session.display, ":100")
                    self.assertIsNot(signal.getsignal(signal.SIGTERM), prev_handler)
                    raise RuntimeError("boom inside session")

        proc.terminate.assert_called_once()
        proc.wait.assert_called()
        self.assertEqual(len(captured_stderr_files), 1)
        self.assertTrue(captured_stderr_files[0].closed)
        self.assertIs(signal.getsignal(signal.SIGTERM), prev_handler)
        self.assertIsNone(session.display)

    def test_xvfb_session_displayfd_mismatch_stderr_and_sigterm_handler(self) -> None:
        x11_dir = self.tmp / "x11"
        lock_dir = self.tmp / "locks"
        x11_dir.mkdir()
        lock_dir.mkdir()
        xvfb_bin = self._make_fake_exec("Xvfb")
        prev_handler = signal.getsignal(signal.SIGTERM)

        mismatch_proc = mock.MagicMock()
        mismatch_proc.poll.return_value = None
        mismatch_proc.stdout = None
        mismatch_proc.stderr = None
        mismatch_proc.terminate.side_effect = lambda: setattr(
            mismatch_proc.poll, "return_value", -15
        )

        def _mismatch_popen(cmd, **_kwargs):
            fd = int(cmd[cmd.index("-displayfd") + 1])
            os.write(fd, b"105\n")
            return mismatch_proc

        with mock.patch("subprocess.Popen", side_effect=_mismatch_popen):
            with self.assertRaisesRegex(runner.RunnerError, "mismatched display :105"):
                with runner.XvfbSession(
                    800, 600, xvfb_bin=str(xvfb_bin), x11_dir=x11_dir, lock_dir=lock_dir
                ):
                    pass
        mismatch_proc.terminate.assert_called_once()
        self.assertIs(signal.getsignal(signal.SIGTERM), prev_handler)

        def _early_exit_popen(cmd, **kwargs):
            kwargs["stderr"].write(b"fatal xvfb startup error\n")
            kwargs["stderr"].flush()
            p = mock.MagicMock()
            p.poll.return_value = 1
            p.returncode = 1
            p.stdout = None
            p.stderr = None
            return p

        with mock.patch("subprocess.Popen", side_effect=_early_exit_popen):
            with self.assertRaisesRegex(runner.RunnerError, "fatal xvfb startup error"):
                with runner.XvfbSession(
                    800,
                    600,
                    xvfb_bin=str(xvfb_bin),
                    x11_dir=x11_dir,
                    lock_dir=lock_dir,
                ):
                    pass
        self.assertIs(signal.getsignal(signal.SIGTERM), prev_handler)

        term_proc = mock.MagicMock()
        term_proc.poll.return_value = None
        term_proc.stdout = None
        term_proc.stderr = None
        term_proc.terminate.side_effect = lambda: setattr(term_proc.poll, "return_value", -15)

        def _ok_popen(cmd, **_kwargs):
            disp_num = cmd[1].lstrip(":")
            fd = int(cmd[cmd.index("-displayfd") + 1])
            os.write(fd, f"{disp_num}\n".encode("ascii"))
            return term_proc

        with mock.patch("subprocess.Popen", side_effect=_ok_popen):
            with self.assertRaises(SystemExit) as sys_exit:
                with runner.XvfbSession(
                    800, 600, xvfb_bin=str(xvfb_bin), x11_dir=x11_dir, lock_dir=lock_dir
                ):
                    handler = signal.getsignal(signal.SIGTERM)
                    self.assertTrue(callable(handler))
                    handler(signal.SIGTERM, None)
        self.assertEqual(sys_exit.exception.code, 128 + signal.SIGTERM)
        term_proc.terminate.assert_called_once()
        self.assertIs(signal.getsignal(signal.SIGTERM), prev_handler)

    def test_export_and_capture_fail_closed_and_clean_staging_files(self) -> None:
        op_bin = self._make_fake_exec("openpencil")
        desktop_bin = self._make_fake_exec("akort-desktop")
        fig_rel = "design/screens/imports.fig"
        fig_path = self.tmp / fig_rel
        fig_path.parent.mkdir(parents=True, exist_ok=True)
        fig_path.write_bytes(b"fig")
        out_dir = self.tmp / "out"
        ref_png = out_dir / "imports.ref.png"
        app_png = out_dir / "imports.app.png"

        _write_rgba_png(ref_png, _solid_rgba(320, 320, (1, 2, 3, 255)))
        with self.assertRaisesRegex(runner.RunnerError, "fig file not found"):
            runner.export_screen(
                _make_screen(fig="missing.fig", engine="openpencil"),
                self.tmp,
                ref_png,
                openpencil_bin=op_bin,
            )
        self.assertFalse(ref_png.exists())
        self.assertEqual(list(out_dir.glob("*.tmp.png")), [])

        _write_rgba_png(ref_png, _solid_rgba(320, 320, (1, 2, 3, 255)))
        seen_export_out: list[Path] = []

        def _fail_export_after_write(cmd, **_kwargs):
            out_path = Path(cmd[cmd.index("-o") + 1])
            seen_export_out.append(out_path)
            _write_rgba_png(out_path, _solid_rgba(320, 320, (9, 9, 9, 255)))
            return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="export boom")

        with mock.patch("subprocess.run", side_effect=_fail_export_after_write):
            with self.assertRaisesRegex(runner.RunnerError, "export boom"):
                runner.export_screen(
                    _make_screen(
                        fig=fig_rel,
                        size=manifest.Dimensions(320, 320),
                        engine="openpencil",
                    ),
                    self.tmp,
                    ref_png,
                    openpencil_bin=op_bin,
                )
        self.assertNotEqual(seen_export_out[0], ref_png)
        self.assertFalse(ref_png.exists())
        self.assertEqual(list(out_dir.glob("*.tmp.png")), [])

        _write_rgba_png(app_png, _solid_rgba(320, 320, (1, 2, 3, 255)))
        seen_capture_out: list[Path] = []

        def _fail_capture_after_write(cmd, **_kwargs):
            out_path = Path(cmd[cmd.index("--screenshot") + 1])
            seen_capture_out.append(out_path)
            _write_rgba_png(out_path, _solid_rgba(320, 320, (9, 9, 9, 255)))
            return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="capture boom")

        fake_xvfb = mock.MagicMock()
        fake_xvfb.__enter__.return_value = mock.MagicMock(display=":120")
        fake_xvfb.__exit__.return_value = None
        with (
            mock.patch("shutil.which", return_value="/usr/bin/import"),
            mock.patch.object(runner, "XvfbSession", return_value=fake_xvfb),
            mock.patch("subprocess.run", side_effect=_fail_capture_after_write),
        ):
            with self.assertRaisesRegex(runner.RunnerError, "capture boom"):
                runner.capture_screen(
                    _make_screen(fig=fig_rel, size=manifest.Dimensions(320, 320)),
                    self.tmp,
                    manifest.Dimensions(320, 320),
                    app_png,
                    desktop_bin=desktop_bin,
                )
        self.assertNotEqual(seen_capture_out[0], app_png)
        self.assertFalse(app_png.exists())
        self.assertEqual(list(out_dir.glob("*.tmp.png")), [])

    def test_capture_screen_rejects_invalid_backend_and_seed_atlas(self) -> None:
        desktop_bin = self._make_fake_exec("akort-desktop")
        out_png = self.tmp / "out" / "imports.app.png"
        cases = [
            ("unix:///tmp/a.sock", False),
            ("grpc://example.com:50051", False),
            ("shadow", True),
            ("grpc://127.0.0.1:50051", True),
        ]
        for backend, seed_atlas in cases:
            with self.subTest(backend=backend, seed_atlas=seed_atlas):
                _write_rgba_png(out_png, _solid_rgba(320, 320, (1, 2, 3, 255)))
                with self.assertRaises(runner.RunnerError):
                    runner.capture_screen(
                        _make_screen(backend=backend, seed_atlas=seed_atlas),
                        self.tmp,
                        manifest.Dimensions(320, 320),
                        out_png,
                        desktop_bin=desktop_bin,
                    )
                self.assertFalse(out_png.exists())

    def test_export_screen_rejects_fig_symlink_outside_repo_root(self) -> None:
        op_bin = self._make_fake_exec("openpencil")
        repo_root = self.tmp / "repo"
        screens_dir = repo_root / "design" / "screens"
        screens_dir.mkdir(parents=True)
        outside = self.tmp / "outside.fig"
        outside.write_bytes(b"fig")
        (screens_dir / "escape.fig").symlink_to(outside)
        out_png = self.tmp / "out.ref.png"
        _write_rgba_png(out_png, _solid_rgba(320, 320, (0, 0, 0, 255)))

        with self.assertRaisesRegex(runner.RunnerError, "outside repository root"):
            runner.export_screen(
                _make_screen(fig="design/screens/escape.fig", engine="openpencil"),
                repo_root,
                out_png,
                openpencil_bin=op_bin,
            )
        self.assertFalse(out_png.exists())

    def test_truncated_24_byte_ihdr_png_rejected(self) -> None:
        ihdr_only = b"\x89PNG\r\n\x1a\n" + struct.pack(">I4sII", 13, b"IHDR", 320, 320)
        self.assertEqual(len(ihdr_only), 24)
        bad_png = self.tmp / "ihdr_only.png"
        bad_png.write_bytes(ihdr_only)
        with self.assertRaisesRegex(runner.RunnerError, "truncated|cannot identify"):
            runner.validate_png_file(bad_png)

        op_bin = self._make_fake_exec("openpencil")
        desktop_bin = self._make_fake_exec("akort-desktop")
        fig_rel = "design/screens/imports.fig"
        fig_path = self.tmp / fig_rel
        fig_path.parent.mkdir(parents=True, exist_ok=True)
        fig_path.write_bytes(b"fig")
        out_dir = self.tmp / "out"
        ref_png = out_dir / "imports.ref.png"
        app_png = out_dir / "imports.app.png"

        def _write_trunc_export(cmd, **_kwargs):
            Path(cmd[cmd.index("-o") + 1]).write_bytes(ihdr_only)
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with mock.patch("subprocess.run", side_effect=_write_trunc_export):
            with self.assertRaises(runner.RunnerError):
                runner.export_screen(
                    _make_screen(
                        fig=fig_rel,
                        size=manifest.Dimensions(320, 320),
                        engine="openpencil",
                    ),
                    self.tmp,
                    ref_png,
                    openpencil_bin=op_bin,
                )
        self.assertFalse(ref_png.exists())
        self.assertEqual(list(out_dir.glob("*.tmp.png")), [])

        def _write_trunc_capture(cmd, **_kwargs):
            Path(cmd[cmd.index("--screenshot") + 1]).write_bytes(ihdr_only)
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        fake_xvfb = mock.MagicMock()
        fake_xvfb.__enter__.return_value = mock.MagicMock(display=":121")
        fake_xvfb.__exit__.return_value = None
        with (
            mock.patch("shutil.which", return_value="/usr/bin/import"),
            mock.patch.object(runner, "XvfbSession", return_value=fake_xvfb),
            mock.patch("subprocess.run", side_effect=_write_trunc_capture),
        ):
            with self.assertRaises(runner.RunnerError):
                runner.capture_screen(
                    _make_screen(fig=fig_rel, size=manifest.Dimensions(320, 320)),
                    self.tmp,
                    manifest.Dimensions(320, 320),
                    app_png,
                    desktop_bin=desktop_bin,
                )
        self.assertFalse(app_png.exists())
        self.assertEqual(list(out_dir.glob("*.tmp.png")), [])

    def test_explicit_dot_slash_bin_does_not_fallback_to_path(self) -> None:
        path_dir = self.tmp / "bin"
        path_dir.mkdir()
        path_prog = path_dir / "missing-prog"
        path_prog.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        path_prog.chmod(0o755)
        empty_cwd = self.tmp / "empty_cwd"
        empty_cwd.mkdir()

        prev_cwd = os.getcwd()
        try:
            os.chdir(empty_cwd)
            with self.assertRaisesRegex(runner.RunnerError, "missing-prog"):
                runner.resolve_openpencil_bin(
                    "./missing-prog", which=lambda name: str(path_prog) if name == "missing-prog" else None
                )
            with self.assertRaisesRegex(runner.RunnerError, "missing-prog"):
                runner.resolve_desktop_bin(
                    empty_cwd,
                    "./missing-prog",
                    which=lambda name: str(path_prog) if name == "missing-prog" else None,
                )
        finally:
            os.chdir(prev_cwd)

    def test_export_screen_forwards_warn_stderr_on_success(self) -> None:
        op_bin = self._make_fake_exec("openpencil")
        fig_rel = "design/screens/imports.fig"
        fig_path = self.tmp / fig_rel
        fig_path.parent.mkdir(parents=True, exist_ok=True)
        fig_path.write_bytes(b"fig")
        out_png = self.tmp / "imports.ref.png"

        def _warn_run(cmd, **_kwargs):
            _write_rgba_png(Path(cmd[cmd.index("-o") + 1]), _solid_rgba(320, 320, (0, 0, 0, 255)))
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="warning: missing font\n")

        stderr_buf = io.StringIO()
        with (
            mock.patch("subprocess.run", side_effect=_warn_run),
            contextlib.redirect_stderr(stderr_buf),
        ):
            runner.export_screen(
                _make_screen(
                    fig=fig_rel,
                    size=manifest.Dimensions(320, 320),
                    font_policy="warn",
                    engine="openpencil",
                ),
                self.tmp,
                out_png,
                openpencil_bin=op_bin,
            )
        self.assertIn("warning: missing font", stderr_buf.getvalue())

        stderr_allow = io.StringIO()
        with (
            mock.patch("subprocess.run", side_effect=_warn_run),
            contextlib.redirect_stderr(stderr_allow),
        ):
            runner.export_screen(
                _make_screen(
                    fig=fig_rel,
                    size=manifest.Dimensions(320, 320),
                    font_policy="allow",
                    engine="openpencil",
                ),
                self.tmp,
                out_png,
                openpencil_bin=op_bin,
            )
        self.assertEqual(stderr_allow.getvalue(), "")

    def test_xvfb_session_sigterm_during_startup_exits_143_and_kills_child(self) -> None:
        x11_dir = self.tmp / "x11"
        lock_dir = self.tmp / "locks"
        x11_dir.mkdir()
        lock_dir.mkdir()
        sock_path = self.tmp / "xvfb_ready.sock"

        # Dummy Xvfb reports its PID over a Unix socket and blocks before writing -displayfd.
        dummy_xvfb = self.tmp / "dummy-xvfb"
        dummy_xvfb.write_text(
            f"""#!{sys.executable}
import os, socket, time
with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
    s.connect({str(sock_path)!r})
    s.sendall(f"{{os.getpid()}}\\n".encode("ascii"))
time.sleep(60)
""",
            encoding="utf-8",
        )
        dummy_xvfb.chmod(0o755)

        child_code = f"""
import sys
from pathlib import Path
sys.path.insert(0, {_SCRIPTS_DIR!r})
from design_parity.runner import XvfbSession
with XvfbSession(
    800,
    600,
    xvfb_bin={str(dummy_xvfb)!r},
    startup_timeout=15.0,
    x11_dir=Path({str(x11_dir)!r}),
    lock_dir=Path({str(lock_dir)!r}),
):
    pass
"""
        server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        server.bind(str(sock_path))
        server.listen(1)
        server.settimeout(10.0)
        child: subprocess.Popen[str] | None = None
        dummy_pid: int | None = None
        try:
            child = subprocess.Popen(
                [sys.executable, "-c", child_code],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            conn, _ = server.accept()
            with conn:
                conn.settimeout(10.0)
                raw = conn.recv(64).decode("ascii").strip()
            dummy_pid = int(raw)

            child.terminate()
            child.wait(timeout=10.0)
            self.assertEqual(child.returncode, 143, child.stderr.read() if child.stderr else "")

            with self.assertRaises(ProcessLookupError):
                os.kill(dummy_pid, 0)
            dummy_pid = None
        finally:
            server.close()
            if dummy_pid is not None:
                with contextlib.suppress(ProcessLookupError):
                    os.kill(dummy_pid, signal.SIGKILL)
            if child is not None:
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=5.0)
                if child.stdout is not None:
                    child.stdout.close()
                if child.stderr is not None:
                    child.stderr.close()

    def test_screen_artifact_lock_serializes_concurrent_subprocesses(self) -> None:
        out_dir = self.tmp / "lock_out"
        events_path = self.tmp / "lock_events.log"
        sock_path = self.tmp / "lock_ctrl.sock"

        worker_code = f"""
import socket, sys
from pathlib import Path
sys.path.insert(0, {_SCRIPTS_DIR!r})
from design_parity.runner import screen_artifact_lock

label = sys.argv[1]
out_dir = Path({str(out_dir)!r})
events_path = Path({str(events_path)!r})
with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as ctrl:
    ctrl.settimeout(10.0)
    ctrl.connect({str(sock_path)!r})
    ctrl.sendall(f"{{label}}:attempt\\n".encode("ascii"))
    with screen_artifact_lock(out_dir, "same"):
        with events_path.open("a", encoding="utf-8") as fh:
            fh.write(f"enter:{{label}}\\n")
        ctrl.sendall(f"{{label}}:entered\\n".encode("ascii"))
        if label == "A":
            ctrl.recv(16)
        with events_path.open("a", encoding="utf-8") as fh:
            fh.write(f"exit:{{label}}\\n")
"""
        server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        server.bind(str(sock_path))
        server.listen(2)
        server.settimeout(10.0)
        proc_a: subprocess.Popen[str] | None = None
        proc_b: subprocess.Popen[str] | None = None
        conn_a: socket.socket | None = None
        conn_b: socket.socket | None = None
        try:
            proc_a = subprocess.Popen(
                [sys.executable, "-c", worker_code, "A"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            conn_a, _ = server.accept()
            conn_a.settimeout(10.0)
            a_msgs = conn_a.recv(128).decode("ascii")
            while "A:entered" not in a_msgs:
                a_msgs += conn_a.recv(128).decode("ascii")

            proc_b = subprocess.Popen(
                [sys.executable, "-c", worker_code, "B"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            conn_b, _ = server.accept()
            conn_b.settimeout(10.0)
            b_msg = conn_b.recv(128).decode("ascii")
            self.assertIn("B:attempt", b_msg)
            self.assertNotIn("B:entered", b_msg)
            time.sleep(0.05)

            conn_a.sendall(b"GO\n")
            self.assertEqual(proc_a.wait(timeout=10.0), 0, proc_a.stderr.read() if proc_a.stderr else "")
            self.assertEqual(proc_b.wait(timeout=10.0), 0, proc_b.stderr.read() if proc_b.stderr else "")
        finally:
            for conn in (conn_a, conn_b, server):
                if conn is not None:
                    conn.close()
            for proc in (proc_a, proc_b):
                if proc is not None:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait(timeout=5.0)
                    if proc.stdout is not None:
                        proc.stdout.close()
                    if proc.stderr is not None:
                        proc.stderr.close()

        lines = events_path.read_text(encoding="utf-8").splitlines()
        self.assertEqual(lines, ["enter:A", "exit:A", "enter:B", "exit:B"])


if __name__ == "__main__":
    unittest.main()
