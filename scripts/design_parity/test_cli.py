"""CliTests for Akort Desktop design parity tooling."""

from __future__ import annotations

import contextlib
import io
import json
import os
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

from design_parity import cli, compare, manifest, runner  # noqa: E402
from design_parity._test_support import (  # noqa: E402
    _REPO_ROOT,
    _WRAPPER_BIN,
    _run_cli,
    _solid_rgba,
    _write_rgba_png,
)


class CliTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="akort-cli-test-")
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _write_manifest(self, text: str) -> Path:
        path = self.tmp / "parity.toml"
        path.write_text(text, encoding="utf-8")
        return path

    def test_list_text_json_and_invalid_manifest(self) -> None:
        mpath = self._write_manifest(
            """
[[screen]]
id = "alpha"
fig = "design/screens/alpha.fig"
view = "imports"
size = "800x600"
enabled = true
"""
        )
        json_out = self.tmp / "list.json"
        rc, stdout, stderr = _run_cli(["list", "--manifest", str(mpath), "--json", str(json_out)])
        self.assertEqual(rc, 0, stderr)
        self.assertIn("alpha", stdout)
        payload = json.loads(json_out.read_text(encoding="utf-8"))
        self.assertEqual(payload["version"], 1)
        self.assertEqual(len(payload["screens"]), 1)
        self.assertEqual(payload["screens"][0]["id"], "alpha")
        self.assertEqual(payload["screens"][0]["size"], "800x600")
        self.assertFalse(payload["screens"][0]["fig_exists"])

        bad = self._write_manifest("bogus = 1\n")
        rc_bad, _, stderr_bad = _run_cli(["list", "--manifest", str(bad)])
        self.assertEqual(rc_bad, 2)
        self.assertIn("ERROR:", stderr_bad)

    def test_wrapper_script_list(self) -> None:
        proc = subprocess.run(
            [str(_WRAPPER_BIN), "list"],
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("home-triage", proc.stdout)
        self.assertIn("onboarding-project", proc.stdout)

    def test_compare_exit_codes_and_json_output(self) -> None:
        ref_arr = _solid_rgba(64, 48, (20, 20, 20, 255))
        app_same = ref_arr.copy()
        app_diff = ref_arr.copy()
        app_diff[10:26, 10:26] = (240, 240, 240, 255)
        app_wrong_size = _solid_rgba(80, 48, (20, 20, 20, 255))

        ref = _write_rgba_png(self.tmp / "ref.png", ref_arr)
        same = _write_rgba_png(self.tmp / "same.png", app_same)
        diff = _write_rgba_png(self.tmp / "diff.png", app_diff)
        wrong = _write_rgba_png(self.tmp / "wrong.png", app_wrong_size)

        pass_json = self.tmp / "pass.json"
        rc_pass, out_pass, err_pass = _run_cli(
            ["compare", str(ref), str(same), "--json", str(pass_json)]
        )
        self.assertEqual(rc_pass, 0, err_pass)
        self.assertIn("PASS", out_pass)
        pass_data = json.loads(pass_json.read_text(encoding="utf-8"))
        self.assertTrue(pass_data["passed"])
        self.assertEqual(pass_data["reason"], "ok")
        self.assertEqual(pass_data["ssim"], 1.0)

        fail_json = self.tmp / "fail.json"
        diff_png = self.tmp / "out.diff.png"
        rc_fail, out_fail, _ = _run_cli(
            [
                "compare",
                str(ref),
                str(diff),
                "--max-diff-pct",
                "1.0",
                "--diff",
                str(diff_png),
                "--json",
                str(fail_json),
            ]
        )
        self.assertEqual(rc_fail, 1)
        self.assertIn("FAIL", out_fail)
        self.assertTrue(diff_png.is_file())
        fail_data = json.loads(fail_json.read_text(encoding="utf-8"))
        self.assertFalse(fail_data["passed"])
        self.assertEqual(fail_data["diff_pixels"], 16 * 16)

        mismatch_diff = self.tmp / "mismatch.diff.png"
        mismatch_sbs = self.tmp / "mismatch.sbs.png"
        mismatch_json = self.tmp / "mismatch.json"
        rc_mismatch, out_mismatch, _ = _run_cli(
            [
                "compare",
                str(ref),
                str(wrong),
                "--diff",
                str(mismatch_diff),
                "--side-by-side",
                str(mismatch_sbs),
                "--json",
                str(mismatch_json),
            ]
        )
        self.assertEqual(rc_mismatch, 1)
        self.assertIn("dimension_mismatch", out_mismatch)
        self.assertFalse(mismatch_diff.exists())
        self.assertTrue(mismatch_sbs.is_file())
        mismatch_data = json.loads(mismatch_json.read_text(encoding="utf-8"))
        self.assertIsNone(mismatch_data["ssim"])
        self.assertEqual(mismatch_data["reason"], "dimension_mismatch")

        rc_invalid, _, err_invalid = _run_cli(
            ["compare", str(ref), str(same), "--max-diff-pct", "150"]
        )
        self.assertEqual(rc_invalid, 2)
        self.assertIn("ERROR:", err_invalid)

    def test_check_skip_export_skip_capture_modes(self) -> None:
        out_dir = self.tmp / "out"
        report_path = self.tmp / "report.json"

        mpath = self._write_manifest(
            """
[[screen]]
id = "s1"
fig = "design/screens/s1.fig"
view = "imports"
size = "320x320"
max_diff_pct = 1.0
enabled = true
"""
        )
        base = _solid_rgba(320, 320, (30, 32, 38, 255))
        _write_rgba_png(out_dir / "s1.ref.png", base)
        _write_rgba_png(out_dir / "s1.app.png", base)

        rc_pass, _, err_pass = _run_cli(
            [
                "check",
                "--manifest",
                str(mpath),
                "--out-dir",
                str(out_dir),
                "--skip-export",
                "--skip-capture",
                "--json",
                str(report_path),
            ]
        )
        self.assertEqual(rc_pass, 0, err_pass)
        report = json.loads(report_path.read_text(encoding="utf-8"))
        self.assertEqual(report["version"], 1)
        self.assertTrue(report["passed"])
        self.assertEqual(
            report["summary"], {"total": 1, "passed": 1, "failed": 0, "errored": 0}
        )
        self.assertEqual(report["screens"][0]["id"], "s1")
        self.assertEqual(report["screens"][0]["status"], "pass")
        self.assertTrue(report["screens"][0]["passed"])
        self.assertIsNone(report["screens"][0]["error"])
        self.assertIsInstance(report["screens"][0]["result"], dict)

        changed = base.copy()
        changed[40:120, 40:120] = (255, 255, 255, 255)
        _write_rgba_png(out_dir / "s1.app.png", changed)
        rc_fail, _, err_fail = _run_cli(
            [
                "check",
                "--manifest",
                str(mpath),
                "--out-dir",
                str(out_dir),
                "--skip-export",
                "--skip-capture",
                "--json",
                str(report_path),
            ]
        )
        self.assertEqual(rc_fail, 1)
        self.assertIn("FAIL", err_fail)
        fail_report = json.loads(report_path.read_text(encoding="utf-8"))
        self.assertFalse(fail_report["passed"])
        self.assertEqual(
            fail_report["summary"], {"total": 1, "passed": 0, "failed": 1, "errored": 0}
        )
        self.assertEqual(fail_report["screens"][0]["status"], "fail")
        self.assertTrue((out_dir / "s1.diff.png").is_file())
        self.assertTrue((out_dir / "s1.compare.png").is_file())

        _write_rgba_png(out_dir / "s1.ref.png", _solid_rgba(400, 320, (30, 32, 38, 255)))
        rc_size, _, err_size = _run_cli(
            [
                "check",
                "--manifest",
                str(mpath),
                "--out-dir",
                str(out_dir),
                "--skip-export",
                "--skip-capture",
                "--json",
                str(report_path),
            ]
        )
        self.assertEqual(rc_size, 1)
        self.assertIn("does not match manifest size", err_size)
        size_report = json.loads(report_path.read_text(encoding="utf-8"))
        self.assertFalse(size_report["passed"])
        self.assertEqual(
            size_report["summary"], {"total": 1, "passed": 0, "failed": 0, "errored": 1}
        )
        self.assertEqual(size_report["screens"][0]["status"], "error")

        rc_unknown, _, err_unknown = _run_cli(
            [
                "check",
                "--manifest",
                str(mpath),
                "--screen",
                "nonexistent",
                "--skip-export",
                "--skip-capture",
            ]
        )
        self.assertEqual(rc_unknown, 2)
        self.assertIn("unknown screen id", err_unknown)

        empty_manifest = self._write_manifest(
            """
[[screen]]
id = "disabled_one"
fig = "design/screens/d.fig"
view = "imports"
enabled = false
"""
        )
        rc_empty, out_empty, err_empty = _run_cli(
            [
                "check",
                "--manifest",
                str(empty_manifest),
                "--skip-export",
                "--skip-capture",
                "--json",
                str(report_path),
            ]
        )
        self.assertEqual(rc_empty, 0, err_empty)
        self.assertIn("No enabled screens", out_empty)
        empty_report = json.loads(report_path.read_text(encoding="utf-8"))
        self.assertTrue(empty_report["passed"])
        self.assertEqual(
            empty_report["summary"], {"total": 0, "passed": 0, "failed": 0, "errored": 0}
        )
        self.assertEqual(empty_report["screens"], [])

    def test_check_invalidates_stale_artifacts_after_failed_export_or_capture(self) -> None:
        out_dir = self.tmp / "out"
        fig_path = self.tmp / "design" / "screens" / "s1.fig"
        fig_path.parent.mkdir(parents=True, exist_ok=True)
        fig_path.write_bytes(b"fig")
        mpath = self._write_manifest(
            """
[[screen]]
id = "s1"
fig = "design/screens/s1.fig"
view = "imports"
size = "320x320"
enabled = true
"""
        )
        base = _solid_rgba(320, 320, (30, 32, 38, 255))
        ref_png = out_dir / "s1.ref.png"
        app_png = out_dir / "s1.app.png"
        diff_png = out_dir / "s1.diff.png"
        compare_png = out_dir / "s1.compare.png"

        op_fail = self.tmp / "fail-openpencil"
        op_fail.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
        op_fail.chmod(0o755)
        desktop_fail = self.tmp / "fail-desktop"
        desktop_fail.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
        desktop_fail.chmod(0o755)

        _write_rgba_png(ref_png, base)
        _write_rgba_png(app_png, base)
        rc_ok, _, err_ok = _run_cli(
            [
                "check",
                "--manifest",
                str(mpath),
                "--out-dir",
                str(out_dir),
                "--skip-export",
                "--skip-capture",
            ]
        )
        self.assertEqual(rc_ok, 0, err_ok)
        self.assertTrue(diff_png.is_file())
        self.assertTrue(compare_png.is_file())

        rc_exp_fail, _, _ = _run_cli(
            [
                "check",
                "--manifest",
                str(mpath),
                "--out-dir",
                str(out_dir),
                "--engine",
                "openpencil",
                "--openpencil-bin",
                str(op_fail),
                "--skip-capture",
            ]
        )
        self.assertEqual(rc_exp_fail, 1)
        self.assertFalse(ref_png.exists())
        self.assertFalse(diff_png.exists())
        self.assertFalse(compare_png.exists())

        rc_after_exp, _, _ = _run_cli(
            [
                "check",
                "--manifest",
                str(mpath),
                "--out-dir",
                str(out_dir),
                "--skip-export",
                "--skip-capture",
            ]
        )
        self.assertEqual(rc_after_exp, 1)

        _write_rgba_png(ref_png, base)
        _write_rgba_png(app_png, base)
        rc_ok2, _, err_ok2 = _run_cli(
            [
                "check",
                "--manifest",
                str(mpath),
                "--out-dir",
                str(out_dir),
                "--skip-export",
                "--skip-capture",
            ]
        )
        self.assertEqual(rc_ok2, 0, err_ok2)
        self.assertTrue(diff_png.is_file())
        self.assertTrue(compare_png.is_file())

        fake_xvfb = mock.MagicMock()
        fake_xvfb.__enter__.return_value = mock.MagicMock(display=":122")
        fake_xvfb.__exit__.return_value = None
        with (
            mock.patch("shutil.which", return_value="/usr/bin/import"),
            mock.patch.object(runner, "XvfbSession", return_value=fake_xvfb),
        ):
            rc_cap_fail, _, _ = _run_cli(
                [
                    "check",
                    "--manifest",
                    str(mpath),
                    "--out-dir",
                    str(out_dir),
                    "--desktop-bin",
                    str(desktop_fail),
                    "--skip-export",
                ]
            )
        self.assertEqual(rc_cap_fail, 1)
        self.assertFalse(app_png.exists())
        self.assertFalse(diff_png.exists())
        self.assertFalse(compare_png.exists())

        rc_after_cap, _, _ = _run_cli(
            [
                "check",
                "--manifest",
                str(mpath),
                "--out-dir",
                str(out_dir),
                "--skip-export",
                "--skip-capture",
            ]
        )
        self.assertEqual(rc_after_cap, 1)

    def test_list_huge_digit_size_exits_2(self) -> None:
        huge = ("9" * 4301) + "x400"
        mpath = self._write_manifest(
            f'[[screen]]\nid = "s"\nfig = "a.fig"\nview = "v"\nsize = "{huge}"\n'
        )
        rc, _, stderr = _run_cli(["list", "--manifest", str(mpath)])
        self.assertEqual(rc, 2)
        self.assertIn("ERROR:", stderr)

    def test_check_skip_export_rejects_truncated_24_byte_ihdr_png(self) -> None:
        out_dir = self.tmp / "out"
        out_dir.mkdir(parents=True)
        report_path = self.tmp / "trunc_report.json"
        mpath = self._write_manifest(
            """
[[screen]]
id = "s1"
fig = "design/screens/s1.fig"
view = "imports"
size = "320x320"
enabled = true
"""
        )
        ihdr_only = b"\x89PNG\r\n\x1a\n" + struct.pack(">I4sII", 13, b"IHDR", 320, 320)
        (out_dir / "s1.ref.png").write_bytes(ihdr_only)
        _write_rgba_png(out_dir / "s1.app.png", _solid_rgba(320, 320, (0, 0, 0, 255)))

        rc, _, stderr = _run_cli(
            [
                "check",
                "--manifest",
                str(mpath),
                "--out-dir",
                str(out_dir),
                "--skip-export",
                "--skip-capture",
                "--json",
                str(report_path),
            ]
        )
        self.assertEqual(rc, 1)
        self.assertIn("ERROR:", stderr)
        report = json.loads(report_path.read_text(encoding="utf-8"))
        self.assertFalse(report["passed"])
        self.assertEqual(report["screens"][0]["status"], "error")

    def test_cli_explicit_dot_slash_bin_does_not_fallback_to_path(self) -> None:
        path_dir = self.tmp / "path_bin"
        path_dir.mkdir()
        path_prog = path_dir / "missing-prog"
        path_prog.write_text("#!/bin/sh\nexit 99\n", encoding="utf-8")
        path_prog.chmod(0o755)
        empty_cwd = self.tmp / "empty_cwd"
        empty_cwd.mkdir()
        fig_path = self.tmp / "design" / "screens" / "s1.fig"
        fig_path.parent.mkdir(parents=True, exist_ok=True)
        fig_path.write_bytes(b"fig")
        mpath = self._write_manifest(
            """
[[screen]]
id = "s1"
fig = "design/screens/s1.fig"
view = "imports"
size = "320x320"
enabled = true
"""
        )
        out_dir = self.tmp / "out"
        env = dict(os.environ)
        env["PATH"] = f"{path_dir}{os.pathsep}{env.get('PATH', '')}"

        proc_exp = subprocess.run(
            [
                str(_WRAPPER_BIN),
                "export",
                "--manifest",
                str(mpath),
                "--out-dir",
                str(out_dir),
                "--engine",
                "openpencil",
                "--openpencil-bin",
                "./missing-prog",
            ],
            cwd=empty_cwd,
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(proc_exp.returncode, 1)
        self.assertIn("not found or not executable", proc_exp.stderr)

        proc_cap = subprocess.run(
            [
                str(_WRAPPER_BIN),
                "capture",
                "--manifest",
                str(mpath),
                "--out-dir",
                str(out_dir),
                "--desktop-bin",
                "./missing-prog",
            ],
            cwd=empty_cwd,
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(proc_cap.returncode, 1)
        self.assertIn("not found or not executable", proc_cap.stderr)

    def test_standalone_capture_invalidates_stale_app_png_when_size_unresolvable(self) -> None:
        out_dir = self.tmp / "out"
        mpath = self._write_manifest(
            """
[[screen]]
id = "s1"
fig = "design/screens/s1.fig"
view = "imports"
enabled = true
"""
        )
        base = _solid_rgba(320, 320, (30, 32, 38, 255))
        ref_png = out_dir / "s1.ref.png"
        app_png = out_dir / "s1.app.png"
        _write_rgba_png(app_png, base)
        self.assertTrue(app_png.is_file())
        self.assertFalse(ref_png.exists())

        rc_cap, _, stderr_cap = _run_cli(
            ["capture", "--manifest", str(mpath), "--out-dir", str(out_dir)]
        )
        self.assertEqual(rc_cap, 1)
        self.assertIn("no capture size", stderr_cap)
        self.assertFalse(app_png.exists())

        _write_rgba_png(ref_png, base)
        rc_check, _, stderr_check = _run_cli(
            [
                "check",
                "--manifest",
                str(mpath),
                "--out-dir",
                str(out_dir),
                "--skip-export",
                "--skip-capture",
            ]
        )
        self.assertEqual(rc_check, 1)
        self.assertIn("missing captured PNG", stderr_check)

    def test_compare_cli_rejects_output_path_aliasing(self) -> None:
        ref = _write_rgba_png(self.tmp / "ref.png", _solid_rgba(64, 48, (10, 20, 30, 255)))
        app = _write_rgba_png(self.tmp / "app.png", _solid_rgba(80, 48, (40, 50, 60, 255)))
        ref_bytes = ref.read_bytes()
        app_bytes = app.read_bytes()

        ref_link = self.tmp / "ref_alias.png"
        ref_link.symlink_to(ref)

        rc_diff, _, err_diff = _run_cli(["compare", str(ref), str(app), "--diff", str(ref)])
        self.assertEqual(rc_diff, 2)
        self.assertIn("ERROR:", err_diff)
        self.assertEqual(ref.read_bytes(), ref_bytes)

        rc_sbs, _, err_sbs = _run_cli(["compare", str(ref), str(app), "--side-by-side", str(app)])
        self.assertEqual(rc_sbs, 2)
        self.assertIn("ERROR:", err_sbs)
        self.assertEqual(app.read_bytes(), app_bytes)

        rc_link, _, err_link = _run_cli(["compare", str(ref), str(app), "--diff", str(ref_link)])
        self.assertEqual(rc_link, 2)
        self.assertIn("ERROR:", err_link)
        self.assertEqual(ref.read_bytes(), ref_bytes)

    def test_list_rejects_escaping_fig_symlink_cleanly(self) -> None:
        repo_root = self.tmp / "repo"
        design_dir = repo_root / "design"
        design_dir.mkdir(parents=True)
        outside = self.tmp / "outside.fig"
        outside.write_bytes(b"secret")
        (design_dir / "evil.fig").symlink_to(outside)
        mpath = design_dir / "parity.toml"
        mpath.write_text(
            '[[screen]]\nid = "evil"\nfig = "design/evil.fig"\nview = "home"\n',
            encoding="utf-8",
        )

        rc, _, stderr = _run_cli(["list", "--manifest", str(mpath)])
        self.assertEqual(rc, 2)
        self.assertIn("ERROR:", stderr)
        self.assertIn("outside repository root", stderr)
        self.assertNotIn("Traceback", stderr)

    def test_concurrent_check_runs_serialize_and_do_not_mix_artifacts(self) -> None:
        out_dir = self.tmp / "concurrent_out"
        mpath = self._write_manifest(
            """
[[screen]]
id = "s1"
fig = "design/screens/s1.fig"
view = "imports"
size = "320x320"
max_diff_pct = 0.0
enabled = true
"""
        )
        red = _solid_rgba(320, 320, (220, 20, 20, 255))
        blue = _solid_rgba(320, 320, (20, 20, 220, 255))
        order: list[str] = []
        order_lock = threading.Lock()
        first_exported = threading.Event()
        thread_colors = {"A": red, "B": blue}
        tls = threading.local()

        def _fake_export(_screen, _repo_root, out_png: Path, **_kwargs):
            label = tls.label
            with order_lock:
                order.append(f"export:{label}")
            _write_rgba_png(out_png, thread_colors[label])
            if label == "A":
                first_exported.set()
                # Yield so thread B contends on screen_artifact_lock before A captures.
                time.sleep(0.05)
            return manifest.Dimensions(320, 320)

        def _fake_capture(_screen, _repo_root, size, out_png: Path, **_kwargs):
            label = tls.label
            with order_lock:
                order.append(f"capture:{label}")
            _write_rgba_png(out_png, thread_colors[label])
            return size

        results: dict[str, tuple[int, dict[str, object]]] = {}
        errors: list[BaseException] = []

        def _run_check(label: str) -> None:
            tls.label = label
            report = self.tmp / f"report_{label}.json"
            try:
                if label == "B":
                    self.assertTrue(first_exported.wait(timeout=5.0))
                rc = cli.main(
                    [
                        "check",
                        "--manifest",
                        str(mpath),
                        "--out-dir",
                        str(out_dir),
                        "--json",
                        str(report),
                    ]
                )
                results[label] = (rc, json.loads(report.read_text(encoding="utf-8")))
            except BaseException as exc:
                errors.append(exc)

        with (
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()),
            mock.patch.object(cli, "export_screen", side_effect=_fake_export),
            mock.patch.object(cli, "capture_screen", side_effect=_fake_capture),
        ):
            ta = threading.Thread(target=_run_check, args=("A",))
            tb = threading.Thread(target=_run_check, args=("B",))
            ta.start()
            tb.start()
            ta.join(timeout=10.0)
            tb.join(timeout=10.0)

        self.assertFalse(ta.is_alive())
        self.assertFalse(tb.is_alive())
        self.assertEqual(errors, [])
        self.assertEqual(results["A"][0], 0)
        self.assertEqual(results["B"][0], 0)
        self.assertEqual(results["A"][1]["screens"][0]["result"]["diff_pixels"], 0)
        self.assertEqual(results["B"][1]["screens"][0]["result"]["diff_pixels"], 0)
        self.assertEqual(order, ["export:A", "capture:A", "export:B", "capture:B"])


if __name__ == "__main__":
    unittest.main()
