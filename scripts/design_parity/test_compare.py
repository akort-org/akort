"""CompareTests for Akort Desktop design parity tooling."""

from __future__ import annotations

import os
import sys
import tempfile
import unittest
from pathlib import Path

import numpy as np
from PIL import Image

_SCRIPTS_DIR = str(Path(__file__).resolve().parents[1])
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from design_parity import compare  # noqa: E402
from design_parity._test_support import (  # noqa: E402
    _diagonal_aa_pair,
    _solid_rgba,
    _write_rgba_png,
)


class CompareTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="akort-parity-test-")
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_identical_images_pass_with_zero_diff_and_unit_ssim(self) -> None:
        arr = _solid_rgba(64, 48, (32, 64, 96, 255))
        arr[8:20, 10:30] = (200, 180, 120, 255)
        ref = _write_rgba_png(self.tmp / "ref.png", arr)
        app = _write_rgba_png(self.tmp / "app.png", arr)

        result = compare.compare_images(ref, app)

        self.assertTrue(result.passed)
        self.assertEqual(result.reason, "ok")
        self.assertEqual(result.ref_size, (64, 48))
        self.assertEqual(result.app_size, (64, 48))
        self.assertEqual(result.total_pixels, 64 * 48)
        self.assertEqual(result.diff_pixels, 0)
        self.assertEqual(result.aa_pixels, 0)
        self.assertEqual(result.diff_pct, 0.0)
        self.assertEqual(result.ssim, 1.0)
        self.assertIsNone(result.diff_bbox)
        self.assertEqual(result.max_yiq_delta, 0.0)
        self.assertEqual(result.mean_yiq_delta, 0.0)
        self.assertIsNone(result.diff_path)
        self.assertIsNone(result.side_by_side_path)

    def test_identical_images_write_requested_artifacts(self) -> None:
        arr = _solid_rgba(40, 32, (24, 24, 24, 255))
        ref = _write_rgba_png(self.tmp / "ref.png", arr)
        app = _write_rgba_png(self.tmp / "app.png", arr)
        diff_path = self.tmp / "out" / "diff.png"
        sbs_path = self.tmp / "out" / "sbs.png"

        result = compare.compare_images(
            ref, app, diff_path=diff_path, side_by_side_path=sbs_path
        )

        self.assertTrue(result.passed)
        self.assertEqual(result.diff_path, str(diff_path))
        self.assertEqual(result.side_by_side_path, str(sbs_path))
        self.assertTrue(diff_path.is_file())
        self.assertTrue(sbs_path.is_file())
        with Image.open(sbs_path) as sbs_img:
            self.assertEqual(sbs_img.size, (3 * 40 + 4 * 16, 34 + 32 + 16))

    def test_anti_aliased_edge_ignored_when_enabled_and_flagged_when_disabled(self) -> None:
        ref_arr, app_arr, fringe_count = _diagonal_aa_pair(size=48)
        ref = _write_rgba_png(self.tmp / "ref.png", ref_arr)
        app = _write_rgba_png(self.tmp / "app.png", app_arr)
        diff_ignored_path = self.tmp / "diff_aa_ignored.png"

        ignored = compare.compare_images(
            ref,
            app,
            compare.CompareOptions(
                max_diff_pct=0.0,
                color_threshold=0.10,
                min_ssim=None,
                ignore_aa=True,
            ),
            diff_path=diff_ignored_path,
        )
        self.assertTrue(ignored.passed)
        self.assertEqual(ignored.reason, "ok")
        self.assertEqual(ignored.diff_pixels, 0)
        self.assertEqual(ignored.aa_pixels, fringe_count)
        self.assertGreater(ignored.aa_pixels, 0)
        self.assertIsNone(ignored.diff_bbox)
        with Image.open(diff_ignored_path) as diff_img:
            diff_rgb = np.asarray(diff_img.convert("RGB"))
            self.assertEqual(tuple(diff_rgb[12, 12]), (235, 195, 56))

        flagged = compare.compare_images(
            ref,
            app,
            compare.CompareOptions(
                max_diff_pct=0.0,
                color_threshold=0.10,
                min_ssim=None,
                ignore_aa=False,
            ),
        )
        self.assertFalse(flagged.passed)
        self.assertEqual(flagged.reason, "diff_pct_exceeded")
        self.assertEqual(flagged.diff_pixels, fringe_count)
        self.assertGreater(flagged.diff_pixels, 0)
        self.assertEqual(flagged.aa_pixels, 0)
        self.assertIsNotNone(flagged.diff_bbox)

    def test_block_mismatch_metrics_bbox_diff_and_side_by_side(self) -> None:
        w, h = 128, 96
        ref_arr = _solid_rgba(w, h, (20, 24, 30, 255))
        app_arr = ref_arr.copy()
        app_arr[25:41, 30:50] = (230, 240, 255, 255)
        ref = _write_rgba_png(self.tmp / "ref.png", ref_arr)
        app = _write_rgba_png(self.tmp / "app.png", app_arr)
        diff_path = self.tmp / "diff.png"
        sbs_path = self.tmp / "side_by_side.png"

        result = compare.compare_images(
            ref,
            app,
            compare.CompareOptions(max_diff_pct=1.0, color_threshold=0.10, min_ssim=0.5),
            diff_path=diff_path,
            side_by_side_path=sbs_path,
        )

        expected_pixels = 20 * 16
        expected_pct = 100.0 * expected_pixels / (w * h)
        self.assertFalse(result.passed)
        self.assertEqual(result.reason, "diff_pct_exceeded")
        self.assertEqual(result.diff_pixels, expected_pixels)
        self.assertAlmostEqual(result.diff_pct, expected_pct, places=9)
        self.assertEqual(result.diff_bbox, compare.BoundingBox(x=30, y=25, width=20, height=16))
        self.assertIsNotNone(result.ssim)
        self.assertTrue(diff_path.is_file())
        self.assertTrue(sbs_path.is_file())

        with Image.open(diff_path) as diff_img:
            self.assertEqual(diff_img.size, (w, h))
            diff_rgb = np.asarray(diff_img.convert("RGB"))
            block = diff_rgb[25:41, 30:50]
            self.assertTrue(np.all(block == np.array([255, 38, 59], dtype=np.uint8)))
            self.assertNotEqual(tuple(diff_rgb[0, 0]), (255, 38, 59))

        with Image.open(sbs_path) as sbs_img:
            self.assertEqual(sbs_img.size, (3 * w + 4 * 16, 34 + h + 16))

    def test_ssim_threshold_enforcement_and_disable(self) -> None:
        w, h = 64, 64
        ref_arr = _solid_rgba(w, h, (128, 128, 128, 255))
        app_arr = ref_arr.copy()
        yy, xx = np.indices((h, w))
        shift = np.where((xx + yy) % 2 == 0, 18, -18).astype(np.int16)
        for ch in range(3):
            app_arr[..., ch] = np.clip(app_arr[..., ch].astype(np.int16) + shift, 0, 255).astype(
                np.uint8
            )
        ref = _write_rgba_png(self.tmp / "ref.png", ref_arr)
        app = _write_rgba_png(self.tmp / "app.png", app_arr)

        ssim_fail = compare.compare_images(
            ref,
            app,
            compare.CompareOptions(max_diff_pct=2.0, color_threshold=0.10, min_ssim=0.95),
        )
        self.assertFalse(ssim_fail.passed)
        self.assertEqual(ssim_fail.reason, "ssim_below_min")
        self.assertEqual(ssim_fail.diff_pixels, 0)
        self.assertIsNotNone(ssim_fail.ssim)
        assert ssim_fail.ssim is not None
        self.assertLess(ssim_fail.ssim, 0.95)

        ssim_disabled = compare.compare_images(
            ref,
            app,
            compare.CompareOptions(max_diff_pct=2.0, color_threshold=0.10, min_ssim=None),
        )
        self.assertTrue(ssim_disabled.passed)
        self.assertEqual(ssim_disabled.reason, "ok")

        block_app_arr = ref_arr.copy()
        block_app_arr[0:32, 0:64] = (255, 255, 255, 255)
        block_app = _write_rgba_png(self.tmp / "block_app.png", block_app_arr)
        both_fail = compare.compare_images(
            ref,
            block_app,
            compare.CompareOptions(max_diff_pct=1.0, color_threshold=0.10, min_ssim=0.99),
        )
        self.assertFalse(both_fail.passed)
        self.assertEqual(both_fail.reason, "diff_pct_and_ssim_failed")

    def test_dimension_mismatch_fails_without_diff_png_and_writes_side_by_side(self) -> None:
        ref = _write_rgba_png(self.tmp / "ref.png", _solid_rgba(100, 80, (10, 20, 30, 255)))
        app = _write_rgba_png(self.tmp / "app.png", _solid_rgba(120, 80, (10, 20, 30, 255)))
        diff_path = self.tmp / "diff.png"
        sbs_path = self.tmp / "mismatch.png"

        result = compare.compare_images(
            ref, app, diff_path=diff_path, side_by_side_path=sbs_path
        )

        self.assertFalse(result.passed)
        self.assertEqual(result.reason, "dimension_mismatch")
        self.assertEqual(result.ref_size, (100, 80))
        self.assertEqual(result.app_size, (120, 80))
        self.assertIsNone(result.ssim)
        self.assertIsNone(result.diff_bbox)
        self.assertIsNone(result.diff_path)
        self.assertFalse(diff_path.exists())
        self.assertEqual(result.side_by_side_path, str(sbs_path))
        self.assertTrue(sbs_path.is_file())
        with Image.open(sbs_path) as img:
            self.assertEqual(img.size, (540, 36 + 28 + 80 + 16))

    def test_compute_ssim_and_yiq_validation_and_dense_path(self) -> None:
        ref_arr = _solid_rgba(16, 16, (0, 0, 0, 255))
        app_arr = _solid_rgba(16, 16, (255, 255, 255, 255))

        self.assertEqual(compare.compute_ssim(ref_arr, ref_arr), 1.0)
        self.assertLess(compare.compute_ssim(ref_arr, app_arr), 0.01)

        delta = compare.compute_yiq_delta(ref_arr, app_arr)
        self.assertEqual(delta.shape, (16, 16))
        expected_bw_delta = 0.5053 * 255.0 * 255.0
        self.assertTrue(np.allclose(np.abs(delta), expected_bw_delta, rtol=1e-3))

        with self.assertRaises(ValueError):
            compare.compute_ssim(ref_arr, ref_arr, window_size=0)

        with self.assertRaises(ValueError):
            compare.compare_images(
                _write_rgba_png(self.tmp / "a.png", ref_arr),
                _write_rgba_png(self.tmp / "b.png", app_arr),
                compare.CompareOptions(color_threshold=1.5),
            )

    def test_border_opaque_mismatch_reports_real_diff(self) -> None:
        dark = (20, 20, 20, 255)
        mid = (130, 130, 130, 255)
        light = (240, 240, 240, 255)
        ref_arr = np.array(
            [
                [mid, dark, light, light],
                [dark, mid, light, light],
                [dark, dark, light, light],
                [dark, dark, light, light],
            ],
            dtype=np.uint8,
        )
        app_arr = ref_arr.copy()
        # (1, 0) has exactly 2 mid neighbors; border +1 offset raises zeroes from 2 to 3.
        app_arr[0, 1] = mid
        ref_arr[0, 1] = dark
        ref = _write_rgba_png(self.tmp / "border_ref.png", ref_arr)
        app = _write_rgba_png(self.tmp / "border_app.png", app_arr)

        result = compare.compare_images(
            ref,
            app,
            compare.CompareOptions(
                max_diff_pct=0.0,
                color_threshold=0.10,
                min_ssim=None,
                ignore_aa=True,
            ),
        )
        self.assertFalse(result.passed)
        self.assertEqual(result.reason, "diff_pct_exceeded")
        self.assertEqual(result.diff_pixels, 1)
        self.assertEqual(result.aa_pixels, 0)
        self.assertEqual(result.diff_bbox, compare.BoundingBox(x=1, y=0, width=1, height=1))

    def test_border_aa_fringe_respects_ignore_aa(self) -> None:
        dark = (20, 20, 20, 255)
        mid = (130, 130, 130, 255)
        light = (240, 240, 240, 255)
        ref_arr = np.array(
            [
                [dark, dark, light, light],
                [dark, dark, light, light],
                [dark, light, light, light],
                [dark, light, light, light],
            ],
            dtype=np.uint8,
        )
        app_arr = ref_arr.copy()
        app_arr[0, 1] = mid
        ref = _write_rgba_png(self.tmp / "border_aa_ref.png", ref_arr)
        app = _write_rgba_png(self.tmp / "border_aa_app.png", app_arr)

        ignored = compare.compare_images(
            ref,
            app,
            compare.CompareOptions(
                max_diff_pct=0.0,
                color_threshold=0.10,
                min_ssim=None,
                ignore_aa=True,
            ),
        )
        self.assertTrue(ignored.passed)
        self.assertEqual(ignored.diff_pixels, 0)
        self.assertGreaterEqual(ignored.aa_pixels, 1)

        flagged = compare.compare_images(
            ref,
            app,
            compare.CompareOptions(
                max_diff_pct=0.0,
                color_threshold=0.10,
                min_ssim=None,
                ignore_aa=False,
            ),
        )
        self.assertFalse(flagged.passed)
        self.assertGreaterEqual(flagged.diff_pixels, 1)
        self.assertEqual(flagged.aa_pixels, 0)

    def test_luma_equal_vs_rgba_equal_and_strip_boundary_equivalence(self) -> None:
        dark = (20, 20, 20, 255)
        light = (240, 240, 240, 255)
        mid = (130, 130, 130, 255)
        # (255, 255, 255, 255) and (128, 64, 255, 0) share luma 255 on white but differ in RGBA.
        transparent_diff = (128, 64, 255, 0)
        white_opaque = (255, 255, 255, 255)

        def _make_pair(height: int, y_offset: int) -> tuple[np.ndarray, np.ndarray]:
            ref_img = _solid_rgba(16, height, dark)
            app_img = ref_img.copy()
            yy, xx = np.indices((height, 16))
            # Diagonal edge crossing y_offset..y_offset+5 (tested across strip boundary y=126..130).
            ref_img[yy - y_offset >= xx - 5] = light
            app_img[yy - y_offset >= xx - 5] = light
            for i in range(5):
                y = y_offset + i
                x = 5 + i
                app_img[y, x] = mid
            # Isolated block with luma-equal, RGBA-different neighbors to exercise packed sibling check.
            ref_img[y_offset : y_offset + 3, 12:15] = white_opaque
            app_img[y_offset : y_offset + 3, 12:15] = white_opaque
            ref_img[y_offset + 1, 13] = transparent_diff
            app_img[y_offset + 1, 13] = (0, 0, 0, 0)
            return ref_img, app_img

        opts = compare.CompareOptions(
            max_diff_pct=0.0,
            color_threshold=0.10,
            min_ssim=None,
            ignore_aa=True,
        )
        ref_inner, app_inner = _make_pair(144, 10)
        ref_cross, app_cross = _make_pair(144, 126)

        res_inner = compare.compare_images(
            _write_rgba_png(self.tmp / "strip_inner_ref.png", ref_inner),
            _write_rgba_png(self.tmp / "strip_inner_app.png", app_inner),
            opts,
        )
        res_cross = compare.compare_images(
            _write_rgba_png(self.tmp / "strip_cross_ref.png", ref_cross),
            _write_rgba_png(self.tmp / "strip_cross_app.png", app_cross),
            opts,
        )

        self.assertEqual(res_cross.diff_pixels, res_inner.diff_pixels)
        self.assertEqual(res_cross.aa_pixels, res_inner.aa_pixels)
        self.assertEqual(res_cross.diff_pct, res_inner.diff_pct)
        self.assertEqual(res_cross.diff_bbox, res_inner.diff_bbox)
        self.assertGreater(res_cross.aa_pixels, 0)

        # Confirm packed RGBA sibling count does not treat distinct transparent RGBA as identical siblings.
        sibling_ref = _solid_rgba(5, 5, white_opaque)
        sibling_ref[1, 1] = transparent_diff
        sibling_ref[1, 2] = (10, 20, 30, 0)
        sibling_ref[2, 1] = (40, 50, 60, 0)
        sibling_ref[2, 2] = (70, 80, 90, 0)
        packed = compare._pack_rgba(sibling_ref)
        many = compare._has_many_siblings_strip(packed, 0, 5, 0, 5)
        self.assertFalse(bool(many[1, 1]))
        luma = compare._compute_luma(sibling_ref)
        self.assertTrue(np.allclose(luma, 255.0))

    def test_alpha_compositing_exact_equality_at_zero_threshold(self) -> None:
        ref_arr = np.array(
            [
                [(0, 0, 0, 0), (55, 55, 55, 100)],
                [(0, 0, 0, 0), (55, 55, 55, 100)],
            ],
            dtype=np.uint8,
        )
        app_arr = np.array(
            [
                [(128, 64, 255, 0), (155, 155, 155, 200)],
                [(128, 64, 255, 0), (155, 155, 155, 200)],
            ],
            dtype=np.uint8,
        )
        ref = _write_rgba_png(self.tmp / "alpha_ref.png", ref_arr)
        app = _write_rgba_png(self.tmp / "alpha_app.png", app_arr)

        result = compare.compare_images(
            ref,
            app,
            compare.CompareOptions(
                max_diff_pct=0.0,
                color_threshold=0.0,
                min_ssim=None,
                ignore_aa=False,
            ),
        )
        self.assertTrue(result.passed)
        self.assertEqual(result.diff_pixels, 0)
        self.assertEqual(result.diff_pct, 0.0)
        self.assertEqual(result.max_yiq_delta, 0.0)

    def test_dimension_mismatch_removes_preexisting_diff_png(self) -> None:
        ref = _write_rgba_png(self.tmp / "mm_ref.png", _solid_rgba(64, 64, (10, 20, 30, 255)))
        app = _write_rgba_png(self.tmp / "mm_app.png", _solid_rgba(80, 64, (10, 20, 30, 255)))
        diff_path = self.tmp / "stale_diff.png"
        _write_rgba_png(diff_path, _solid_rgba(64, 64, (255, 0, 0, 255)))
        self.assertTrue(diff_path.is_file())

        result = compare.compare_images(ref, app, diff_path=diff_path)

        self.assertFalse(result.passed)
        self.assertEqual(result.reason, "dimension_mismatch")
        self.assertIsNone(result.diff_path)
        self.assertFalse(diff_path.exists())

    def test_output_path_aliasing_rejected_without_deleting_inputs(self) -> None:
        ref_arr = _solid_rgba(100, 80, (11, 22, 33, 255))
        app_arr = _solid_rgba(120, 80, (44, 55, 66, 255))
        ref = _write_rgba_png(self.tmp / "alias_ref.png", ref_arr)
        app = _write_rgba_png(self.tmp / "alias_app.png", app_arr)
        ref_bytes = ref.read_bytes()
        app_bytes = app.read_bytes()

        ref_link = self.tmp / "ref_link.png"
        ref_link.symlink_to(ref)
        app_link = self.tmp / "app_link.png"
        app_link.symlink_to(app)
        shared_out = self.tmp / "shared.png"
        shared_link = self.tmp / "shared_link.png"
        shared_link.symlink_to(shared_out)

        cases = [
            ("diff_eq_ref", ref, None),
            ("diff_eq_app", app, None),
            ("sbs_eq_ref", None, ref),
            ("sbs_eq_app", None, app),
            ("diff_eq_sbs", shared_out, shared_out),
            ("diff_symlink_ref", ref_link, None),
            ("sbs_symlink_app", None, app_link),
            ("diff_sbs_symlink_alias", shared_out, shared_link),
        ]
        for name, diff_path, sbs_path in cases:
            with self.subTest(case=name):
                with self.assertRaises(ValueError):
                    compare.compare_images(
                        ref, app, diff_path=diff_path, side_by_side_path=sbs_path
                    )
                self.assertEqual(ref.read_bytes(), ref_bytes)
                self.assertEqual(app.read_bytes(), app_bytes)


if __name__ == "__main__":
    unittest.main()
