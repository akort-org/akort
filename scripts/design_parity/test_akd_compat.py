"""Regression tests for akd_compat root-relative imports, aliases, rewriting, and sidecars."""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

import numpy as np
from PIL import Image

_SCRIPTS_DIR = str(Path(__file__).resolve().parents[1])
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from design_parity import akd_compat, compare  # noqa: E402

_REAL_AKORT_DESIGN_BIN = Path("/projects/akort-design/target/debug/akort-design")


class AkdCompatRegressionTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="akort-akd-compat-")
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _touch(self, rel: str, content: str) -> Path:
        path = self.tmp / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        return path

    def test_root_relative_import_never_strips_nested_base_or_rebinds_sibling(self) -> None:
        self._touch("design/akdesign.toml", 'name = "Nested"\n')
        self._touch("tokens/theme.akdesign", 'tokens "Root" {\n  color bg = #ff0000\n}\n')
        self._touch("design/tokens/theme.akd", 'tokens "Nested" {\n  color bg = #101828\n}\n')
        self._touch(
            "screens/linked.akd",
            'use "design/tokens/theme.akd" as theme\n'
            'artboard "Main" id="main" w=64 h=64 fill=$theme.bg {}\n',
        )
        self._touch(
            "design/screens/inner.akd",
            'use "tokens/theme.akd" as theme\n'
            'artboard "Inner" id="inner" w=64 h=64 fill=$theme.bg {}\n',
        )
        with tempfile.TemporaryDirectory(prefix="akort-stage-") as stage_str:
            stage_dir = Path(stage_str)
            aliased_linked, _ = akd_compat.stage_legacy_akd_workspace(
                self.tmp.resolve(),
                stage_dir,
                "screens/linked.akd",
                None,
                deadline=time.monotonic() + 10.0,
            )
            self.assertEqual(aliased_linked, "screens/linked.akdesign")
            linked_text = (stage_dir / aliased_linked).read_text(encoding="utf-8")
            self.assertIn('use "design/tokens/theme.akdesign" as theme', linked_text)
            self.assertNotIn('use "tokens/theme.akdesign"', linked_text)
            self.assertTrue((stage_dir / "design/tokens/theme.akdesign").is_file())
            self.assertTrue((stage_dir / "tokens/theme.akdesign").is_file())
        with tempfile.TemporaryDirectory(prefix="akort-stage-inner-") as inner_stage_str:
            inner_stage = Path(inner_stage_str)
            aliased_inner, _ = akd_compat.stage_legacy_akd_workspace(
                self.tmp.resolve(),
                inner_stage,
                "design/screens/inner.akd",
                None,
                deadline=time.monotonic() + 10.0,
            )
            self.assertTrue((inner_stage / "design/akdesign.toml").is_file())
            inner_text = (inner_stage / aliased_inner).read_text(encoding="utf-8")
            self.assertIn('use "tokens/theme.akd" as theme', inner_text)
            self.assertNotIn('use "tokens/theme.akdesign"', inner_text)

    @unittest.skipUnless(
        _REAL_AKORT_DESIGN_BIN.is_file() and os.access(_REAL_AKORT_DESIGN_BIN, os.X_OK),
        "real debug akort-design binary not available",
    )
    def test_real_cli_nested_import_and_kebab_collision_pixel_parity(self) -> None:
        self._touch("design/akdesign.toml", 'name = "Nested"\n')
        self._touch("tokens/theme.akdesign", 'tokens "RootRed" {\n  color bg = #ff0000\n}\n')
        self._touch("design/tokens/theme.akdesign", 'tokens "NestedGreen" {\n  color bg = #00ff00\n}\n')
        self._touch("design/tokens/theme.akd", 'tokens "IntendedNavy" {\n  color bg = #101828\n}\n')
        self._touch(
            "screens/linked.akd",
            'use "design/tokens/theme.akd" as theme\n'
            'artboard "Main" id="main" w=64 h=64 fill=$theme.bg {}\n',
        )
        with (
            tempfile.TemporaryDirectory(prefix="akort-stage-real-") as stage_str,
            tempfile.TemporaryDirectory(prefix="akort-ref-real-") as ref_str,
        ):
            stage_dir = Path(stage_str)
            ref_dir = Path(ref_str)
            aliased_src, _ = akd_compat.stage_legacy_akd_workspace(
                self.tmp.resolve(),
                stage_dir,
                "screens/linked.akd",
                None,
                deadline=time.monotonic() + 15.0,
            )
            self.assertTrue((stage_dir / "design/tokens/theme-akd-compat-1.akdesign").is_file())
            staged_text = (stage_dir / aliased_src).read_text(encoding="utf-8")
            self.assertIn('use "design/tokens/theme-akd-compat-1.akdesign" as theme', staged_text)

            check_proc = subprocess.run(
                [str(_REAL_AKORT_DESIGN_BIN), "--root", str(stage_dir), "check", aliased_src],
                capture_output=True,
                text=True,
                timeout=20,
            )
            self.assertEqual(check_proc.returncode, 0, check_proc.stderr + check_proc.stdout)

            staged_png = stage_dir / "staged.png"
            ren_proc = subprocess.run(
                [
                    str(_REAL_AKORT_DESIGN_BIN),
                    "--root",
                    str(stage_dir),
                    "render",
                    aliased_src,
                    "-f",
                    "png",
                    "-o",
                    str(staged_png),
                ],
                capture_output=True,
                text=True,
                timeout=20,
            )
            self.assertEqual(ren_proc.returncode, 0, ren_proc.stderr + ren_proc.stdout)

            (ref_dir / "design/tokens").mkdir(parents=True)
            (ref_dir / "screens").mkdir(parents=True)
            (ref_dir / "design/tokens/theme.akdesign").write_text(
                'tokens "IntendedNavy" {\n  color bg = #101828\n}\n', encoding="utf-8"
            )
            (ref_dir / "screens/linked.akdesign").write_text(
                'use "design/tokens/theme.akdesign" as theme\n'
                'artboard "Main" id="main" w=64 h=64 fill=$theme.bg {}\n',
                encoding="utf-8",
            )
            ref_png = ref_dir / "ref.png"
            ref_proc = subprocess.run(
                [
                    str(_REAL_AKORT_DESIGN_BIN),
                    "--root",
                    str(ref_dir),
                    "render",
                    "screens/linked.akdesign",
                    "-f",
                    "png",
                    "-o",
                    str(ref_png),
                ],
                capture_output=True,
                text=True,
                timeout=20,
            )
            self.assertEqual(ref_proc.returncode, 0, ref_proc.stderr + ref_proc.stdout)

            pixel = tuple(int(c) for c in np.asarray(Image.open(staged_png).convert("RGB"))[32, 32])
            self.assertEqual(pixel, (0x10, 0x18, 0x28))
            result = compare.compare_images(
                ref_png,
                staged_png,
                compare.CompareOptions(max_diff_pct=0.0, color_threshold=0.0, min_ssim=1.0, ignore_aa=False),
            )
            self.assertEqual(result.diff_pct, 0.0)
            self.assertEqual(result.ssim, 1.0)
            self.assertTrue(result.passed)

    def test_kebab_case_multiple_collision_aliases(self) -> None:
        self._touch("tokens/theme.akdesign", "existing\n")
        self._touch("tokens/theme-akd-compat-1.akdesign", "existing-1\n")
        self._touch("tokens/theme.akd", "new\n")
        with tempfile.TemporaryDirectory(prefix="akort-coll-") as stage_str:
            stage_dir = Path(stage_str)
            aliased_src, _ = akd_compat.stage_legacy_akd_workspace(
                self.tmp.resolve(),
                stage_dir,
                "tokens/theme.akd",
                None,
                deadline=time.monotonic() + 10.0,
            )
            self.assertEqual(aliased_src, "tokens/theme-akd-compat-2.akdesign")
            self.assertNotIn("_", Path(aliased_src).stem)
            self.assertNotIn(".", Path(aliased_src).stem)

    def test_rewrite_use_imports_single_pass_and_deadline(self) -> None:
        aliases = {f"tokens/m{i}.akd": f"tokens/m{i}.akdesign" for i in range(200)}
        src = "\n".join(
            f'use "tokens/m{i}.akd" as m{i} // comment {i}' for i in range(200)
        ) + '\nartboard "X" id="x" {}\n'
        rewritten, changed = akd_compat.rewrite_use_imports(
            src, "screens/s.akd", aliases, deadline=time.monotonic() + 10.0
        )
        self.assertTrue(changed)
        expected = "\n".join(
            f'use "tokens/m{i}.akdesign" as m{i} // comment {i}' for i in range(200)
        ) + '\nartboard "X" id="x" {}\n'
        self.assertEqual(rewritten, expected)

        with mock.patch.object(akd_compat.time, "monotonic", side_effect=[0.0, 0.0, 0.0, 100.0]):
            with self.assertRaisesRegex(akd_compat.AkdStageError, "timed out"):
                akd_compat.rewrite_use_imports(src, "screens/s.akd", aliases, deadline=50.0)

    def test_fig_envelope_sidecar_remapping_collision_and_symlink_safety(self) -> None:
        self._touch("screens/entry.akd", 'artboard "A" id="a" {}\n')
        self._touch("screens/entry.akd.fig-envelope.json", '{"v":1,"entry":"plain"}\n')
        self._touch("screens/coll.akd", 'artboard "B" id="b" {}\n')
        self._touch("screens/coll.akdesign", 'artboard "B0" id="b0" {}\n')
        self._touch("screens/coll.akd.fig-envelope.json", '{"v":1,"entry":"coll"}\n')
        self._touch("screens/keep.akd", 'artboard "C" id="c" {}\n')
        self._touch("screens/keep.akd.fig-envelope.json", '{"v":1,"entry":"new"}\n')
        self._touch("screens/keep-akd-compat-1.akdesign.fig-envelope.json", '{"v":1,"entry":"keep"}\n')
        self._touch("screens/keep.akdesign", 'artboard "C0" id="c0" {}\n')
        outside = self.tmp.parent / f"outside-env-{os.getpid()}.json"
        outside.write_text('{"secret":true}\n', encoding="utf-8")
        self.addCleanup(lambda: outside.unlink(missing_ok=True))
        self._touch("screens/sym.akd", 'artboard "D" id="d" {}\n')
        (self.tmp / "screens/sym.akd.fig-envelope.json").symlink_to(outside)

        with tempfile.TemporaryDirectory(prefix="akort-sidecar-") as stage_str:
            stage_dir = Path(stage_str)
            aliased_src, _ = akd_compat.stage_legacy_akd_workspace(
                self.tmp.resolve(),
                stage_dir,
                "screens/entry.akd",
                None,
                deadline=time.monotonic() + 10.0,
            )
            self.assertEqual(aliased_src, "screens/entry.akdesign")
            self.assertEqual(
                (stage_dir / "screens/entry.akdesign.fig-envelope.json").read_text(encoding="utf-8"),
                '{"v":1,"entry":"plain"}\n',
            )
            self.assertEqual(
                (stage_dir / "screens/coll-akd-compat-1.akdesign.fig-envelope.json").read_text(encoding="utf-8"),
                '{"v":1,"entry":"coll"}\n',
            )
            self.assertEqual(
                (stage_dir / "screens/keep-akd-compat-1.akdesign.fig-envelope.json").read_text(encoding="utf-8"),
                '{"v":1,"entry":"keep"}\n',
            )
            self.assertFalse((stage_dir / "screens/sym.akdesign.fig-envelope.json").exists())

        with tempfile.TemporaryDirectory(prefix="akort-sidecar-budget-") as stage_str:
            stage_dir = Path(stage_str)
            with self.assertRaisesRegex(akd_compat.AkdStageError, "files="):
                akd_compat.stage_legacy_akd_workspace(
                    self.tmp.resolve(),
                    stage_dir,
                    "screens/entry.akd",
                    None,
                    deadline=time.monotonic() + 10.0,
                    max_files=11,
                )


if __name__ == "__main__":
    unittest.main()
