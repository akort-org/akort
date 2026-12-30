"""Unit tests for Akort Desktop design parity tooling."""

from __future__ import annotations

import contextlib
import io
import json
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

import numpy as np
from PIL import Image

_SCRIPTS_DIR = str(Path(__file__).resolve().parents[1])
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from design_parity import cli, compare, manifest, runner  # noqa: E402

_REPO_ROOT = Path(__file__).resolve().parents[2]
_WRAPPER_BIN = _REPO_ROOT / "scripts" / "design-parity"


def _write_rgba_png(path: Path, array: np.ndarray) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    Image.fromarray(np.asarray(array, dtype=np.uint8), mode="RGBA").save(path, format="PNG")
    return path


def _solid_rgba(width: int, height: int, rgba: tuple[int, int, int, int]) -> np.ndarray:
    arr = np.empty((height, width, 4), dtype=np.uint8)
    arr[..., 0] = rgba[0]
    arr[..., 1] = rgba[1]
    arr[..., 2] = rgba[2]
    arr[..., 3] = rgba[3]
    return arr


def _diagonal_aa_pair(size: int = 48) -> tuple[np.ndarray, np.ndarray, int]:
    dark = (20, 20, 20, 255)
    light = (240, 240, 240, 255)
    fringe = (130, 130, 130, 255)
    ref = _solid_rgba(size, size, dark)
    yy, xx = np.indices((size, size))
    ref[yy >= xx] = light
    app = ref.copy()
    fringe_coords = [(i, i) for i in range(10, size - 10)]
    for y, x in fringe_coords:
        app[y, x] = fringe
    return ref, app, len(fringe_coords)


def _make_screen(
    screen_id: str = "imports",
    *,
    fig: str = "design/screens/imports.fig",
    view: str = "imports",
    node: str | None = None,
    page: str | None = None,
    page_id: str | None = None,
    size: manifest.Dimensions | None = manifest.Dimensions(1512, 960),
    engine: str = "akort-design",
    scale: float = 1.0,
    backend: str = "shadow",
    seed_atlas: bool = False,
    mode: str | None = "dense",
    font_policy: str = "warn",
    enabled: bool = True,
) -> manifest.ScreenConfig:
    return manifest.ScreenConfig(
        id=screen_id,
        fig=fig,
        view=view,
        node=node,
        page=page,
        page_id=page_id,
        size=size,
        engine=engine,
        scale=scale,
        backend=backend,
        seed_atlas=seed_atlas,
        mode=mode,
        font_policy=font_policy,
        enabled=enabled,
    )


def _run_cli(argv: list[str]) -> tuple[int, str, str]:
    stdout = io.StringIO()
    stderr = io.StringIO()
    with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
        rc = cli.main(argv)
    return rc, stdout.getvalue(), stderr.getvalue()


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


class ManifestTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="akort-manifest-test-")
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _write_manifest(self, text: str, subdir: str | None = None) -> Path:
        base = self.tmp / subdir if subdir else self.tmp
        base.mkdir(parents=True, exist_ok=True)
        path = base / "parity.toml"
        path.write_text(text, encoding="utf-8")
        return path

    def test_loads_real_repo_manifest(self) -> None:
        loaded = manifest.load_manifest(_REPO_ROOT / "design" / "parity.toml")
        self.assertEqual(loaded.repo_root, _REPO_ROOT.resolve())
        ids = [screen.id for screen in loaded.screens]
        app_screens = ["home-triage", "home-zero", "thread-tree", "thread-focus", "thread-chat", "needs-you", "plan"]
        self.assertEqual(ids, [*app_screens, "onboarding-connect", "onboarding-project", "command-center-drawer"])
        for screen in loaded.screens:
            self.assertTrue(screen.source_path(loaded.repo_root).is_file(), screen.id)
            self.assertEqual(str(screen.size), "1512x960")
            self.assertEqual((screen.max_diff_pct, screen.color_threshold, screen.min_ssim), (2.0, 0.10, 0.95))
        enabled = [screen.id for screen in manifest.select_screens(loaded)]
        self.assertEqual(enabled, [*app_screens, "onboarding-connect"])
        by_id = loaded.by_id()
        self.assertEqual(by_id["home-triage"].mode, "dense")
        self.assertEqual(by_id["onboarding-connect"].mode, "guided")
        self.assertEqual(by_id["thread-tree"].view, "101-focused")

    def test_defaults_inheritance_and_per_screen_overrides(self) -> None:
        path = self._write_manifest(
            """
[defaults]
scale = 2.0
backend = "shadow"
seed_atlas = false
mode = "guided"
max_diff_pct = 1.5
color_threshold = 0.08
min_ssim = 0.97
ignore_aa = false
font_policy = "strict"
enabled = true

[[screen]]
id = "inherited"
fig = "design/screens/a.fig"
view = "home"

[[screen]]
id = "overridden"
fig = "design/screens/b.fig"
view = "imports"
size = "1440x900"
scale = 1.5
backend = "grpc://127.0.0.1:50051"
mode = false
min_ssim = false
seed_atlas = false
font_policy = "allow"
enabled = false
max_diff_pct = 0.5
color_threshold = 0.02
ignore_aa = true
""",
            subdir="design",
        )
        loaded = manifest.load_manifest(path)
        self.assertEqual(loaded.repo_root, self.tmp.resolve())
        inh = loaded.by_id()["inherited"]
        self.assertIsNone(inh.size)
        self.assertEqual(inh.scale, 2.0)
        self.assertEqual(inh.scale_arg(), "2")
        self.assertEqual(inh.backend, "shadow")
        self.assertFalse(inh.seed_atlas)
        self.assertEqual(inh.mode, "guided")
        self.assertEqual(inh.max_diff_pct, 1.5)
        self.assertEqual(inh.color_threshold, 0.08)
        self.assertEqual(inh.min_ssim, 0.97)
        self.assertFalse(inh.ignore_aa)
        self.assertEqual(inh.font_policy, "strict")
        self.assertTrue(inh.enabled)

        ovr = loaded.by_id()["overridden"]
        self.assertEqual(ovr.size, manifest.Dimensions(1440, 900))
        self.assertEqual(ovr.scale, 1.5)
        self.assertEqual(ovr.scale_arg(), "1.5")
        self.assertEqual(ovr.backend, "grpc://127.0.0.1:50051")
        self.assertIsNone(ovr.mode)
        self.assertIsNone(ovr.min_ssim)
        self.assertFalse(ovr.seed_atlas)
        self.assertEqual(ovr.font_policy, "allow")
        self.assertFalse(ovr.enabled)
        self.assertEqual(ovr.max_diff_pct, 0.5)
        self.assertEqual(ovr.color_threshold, 0.02)
        self.assertTrue(ovr.ignore_aa)

    def test_select_screens_enabled_explicit_dedup_and_unknown(self) -> None:
        path = self._write_manifest(
            """
[[screen]]
id = "a"
fig = "a.fig"
view = "va"
enabled = true

[[screen]]
id = "b"
fig = "b.fig"
view = "vb"
enabled = false

[[screen]]
id = "c"
fig = "c.fig"
view = "vc"
enabled = true
"""
        )
        loaded = manifest.load_manifest(path)
        self.assertEqual([s.id for s in manifest.select_screens(loaded)], ["a", "c"])
        self.assertEqual([s.id for s in manifest.select_screens(loaded, [])], ["a", "c"])
        self.assertEqual(
            [s.id for s in manifest.select_screens(loaded, ["b", "a", "b"])],
            ["b", "a"],
        )
        with self.assertRaises(manifest.ManifestError):
            manifest.select_screens(loaded, ["a", "missing"])

    def test_rejects_invalid_manifests(self) -> None:
        cases = {
            "unknown_top_level": 'extra = 1\n',
            "unknown_default": '[defaults]\nfoo = "bar"\n',
            "unknown_screen": (
                '[[screen]]\nid = "a"\nfig = "a.fig"\nview = "v"\nunknown = 1\n'
            ),
            "duplicate_id": (
                '[[screen]]\nid = "dup"\nfig = "a.fig"\nview = "v"\n'
                '[[screen]]\nid = "dup"\nfig = "b.fig"\nview = "v"\n'
            ),
            "unsafe_id_dot": '[[screen]]\nid = ".hidden"\nfig = "a.fig"\nview = "v"\n',
            "unsafe_id_slash": '[[screen]]\nid = "a/b"\nfig = "a.fig"\nview = "v"\n',
            "empty_id": '[[screen]]\nid = "  "\nfig = "a.fig"\nview = "v"\n',
            "absolute_fig_posix": '[[screen]]\nid = "a"\nfig = "/tmp/a.fig"\nview = "v"\n',
            "absolute_fig_windows": '[[screen]]\nid = "a"\nfig = "C:\\\\a.fig"\nview = "v"\n',
            "parent_fig": '[[screen]]\nid = "a"\nfig = "../a.fig"\nview = "v"\n',
            "node_and_page": (
                '[[screen]]\nid = "a"\nfig = "a.fig"\nview = "v"\nnode = "1:2"\npage = "P1"\n'
            ),
            "node_and_page_id": (
                '[[screen]]\nid = "a"\nfig = "a.fig"\nview = "v"\nnode = "1:2"\npage_id = "0:1"\n'
            ),
            "page_and_page_id": (
                '[[screen]]\nid = "a"\nfig = "a.fig"\nview = "v"\npage = "P1"\npage_id = "0:1"\n'
            ),
            "size_too_small": (
                '[[screen]]\nid = "a"\nfig = "a.fig"\nview = "v"\nsize = "319x400"\n'
            ),
            "size_too_large": (
                '[[screen]]\nid = "a"\nfig = "a.fig"\nview = "v"\nsize = "8193x400"\n'
            ),
            "size_bad_format": (
                '[[screen]]\nid = "a"\nfig = "a.fig"\nview = "v"\nsize = "800X600"\n'
            ),
            "max_diff_pct_high": '[defaults]\nmax_diff_pct = 100.1\n',
            "max_diff_pct_neg": '[defaults]\nmax_diff_pct = -0.1\n',
            "color_threshold_high": '[defaults]\ncolor_threshold = 1.1\n',
            "color_threshold_neg": '[defaults]\ncolor_threshold = -0.01\n',
            "min_ssim_high": '[defaults]\nmin_ssim = 1.01\n',
            "min_ssim_neg": '[defaults]\nmin_ssim = -0.1\n',
            "min_ssim_true": '[defaults]\nmin_ssim = true\n',
            "scale_zero": '[defaults]\nscale = 0\n',
            "scale_neg": '[defaults]\nscale = -2\n',
            "bool_for_scale": '[defaults]\nscale = true\n',
            "bool_for_max_diff": '[defaults]\nmax_diff_pct = false\n',
            "bool_for_threshold": '[defaults]\ncolor_threshold = true\n',
            "invalid_mode": '[defaults]\nmode = "compact"\n',
            "invalid_mode_true": '[defaults]\nmode = true\n',
            "invalid_font_policy": '[defaults]\nfont_policy = "ignore"\n',
            "missing_fig": '[[screen]]\nid = "a"\nview = "v"\n',
            "missing_view": '[[screen]]\nid = "a"\nfig = "a.fig"\n',
            "invalid_toml": '[defaults\nscale = 1.0\n',
        }
        for name, content in cases.items():
            with self.subTest(case=name):
                path = self._write_manifest(content, subdir=name)
                with self.assertRaises(manifest.ManifestError):
                    manifest.load_manifest(path)

    def test_png_dimensions_valid_and_invalid(self) -> None:
        valid = _write_rgba_png(self.tmp / "valid.png", _solid_rgba(320, 240, (0, 0, 0, 255)))
        self.assertEqual(manifest.png_dimensions(valid), manifest.Dimensions(320, 240))

        truncated = self.tmp / "truncated.png"
        truncated.write_bytes(b"\x89PNG\r\n\x1a\n1234")
        with self.assertRaises(manifest.ManifestError):
            manifest.png_dimensions(truncated)

        bad_sig = self.tmp / "bad_sig.png"
        bad_sig.write_bytes(b"NOTAPNG!" + struct.pack(">I4sII", 13, b"IHDR", 10, 10))
        with self.assertRaises(manifest.ManifestError):
            manifest.png_dimensions(bad_sig)

        bad_ihdr = self.tmp / "bad_ihdr.png"
        bad_ihdr.write_bytes(b"\x89PNG\r\n\x1a\n" + struct.pack(">I4sII", 13, b"NOPE", 10, 10))
        with self.assertRaises(manifest.ManifestError):
            manifest.png_dimensions(bad_ihdr)

        zero_dim = self.tmp / "zero.png"
        zero_dim.write_bytes(b"\x89PNG\r\n\x1a\n" + struct.pack(">I4sII", 13, b"IHDR", 0, 10))
        with self.assertRaises(manifest.ManifestError):
            manifest.png_dimensions(zero_dim)

        with self.assertRaises(manifest.ManifestError):
            manifest.png_dimensions(self.tmp / "does_not_exist.png")

    def test_backend_and_seed_atlas_validation(self) -> None:
        valid_backends = [
            "shadow",
            "grpc://127.0.0.1:50051",
            "grpc://localhost:50051",
            "grpc://[::1]:50051",
        ]
        for idx, backend in enumerate(valid_backends):
            with self.subTest(valid_backend=backend):
                path = self._write_manifest(
                    f'[[screen]]\nid = "s"\nfig = "a.fig"\nview = "v"\nbackend = "{backend}"\n',
                    subdir=f"ok_backend_{idx}",
                )
                loaded = manifest.load_manifest(path)
                self.assertEqual(loaded.by_id()["s"].backend, backend)

        invalid_cases = {
            "unix": '[[screen]]\nid = "s"\nfig = "a.fig"\nview = "v"\nbackend = "unix:///tmp/a.sock"\n',
            "npipe": '[[screen]]\nid = "s"\nfig = "a.fig"\nview = "v"\nbackend = "npipe://akortd-1"\n',
            "grpcs": '[[screen]]\nid = "s"\nfig = "a.fig"\nview = "v"\nbackend = "grpcs://host:443"\n',
            "coord_wss": '[[screen]]\nid = "s"\nfig = "a.fig"\nview = "v"\nbackend = "coord+wss://relay"\n',
            "non_loopback_grpc": '[[screen]]\nid = "s"\nfig = "a.fig"\nview = "v"\nbackend = "grpc://example.com:50051"\n',
            "port_zero": '[[screen]]\nid = "s"\nfig = "a.fig"\nview = "v"\nbackend = "grpc://127.0.0.1:0"\n',
            "port_overflow": '[[screen]]\nid = "s"\nfig = "a.fig"\nview = "v"\nbackend = "grpc://127.0.0.1:65536"\n',
            "seed_default_shadow": '[defaults]\nbackend = "shadow"\nseed_atlas = true\n',
            "seed_default_grpc": '[defaults]\nbackend = "grpc://127.0.0.1:50051"\nseed_atlas = true\n',
            "seed_screen_shadow": '[[screen]]\nid = "s"\nfig = "a.fig"\nview = "v"\nbackend = "shadow"\nseed_atlas = true\n',
            "seed_screen_grpc": '[[screen]]\nid = "s"\nfig = "a.fig"\nview = "v"\nbackend = "grpc://127.0.0.1:50051"\nseed_atlas = true\n',
        }
        for name, content in invalid_cases.items():
            with self.subTest(invalid_case=name):
                path = self._write_manifest(content, subdir=f"bad_backend_{name}")
                with self.assertRaises(manifest.ManifestError):
                    manifest.load_manifest(path)

    def test_fig_symlink_outside_repo_root_rejected(self) -> None:
        repo_root = self.tmp / "repo"
        screens_dir = repo_root / "design" / "screens"
        screens_dir.mkdir(parents=True)
        outside = self.tmp / "secret.fig"
        outside.write_bytes(b"outside")
        link = screens_dir / "escape.fig"
        link.symlink_to(outside)

        screen = _make_screen(fig="design/screens/escape.fig")
        with self.assertRaisesRegex(manifest.ManifestError, "outside repository root"):
            screen.fig_path(repo_root)

    def test_load_manifest_rejects_fig_symlink_outside_repo_root(self) -> None:
        repo_root = self.tmp / "repo"
        design_dir = repo_root / "design"
        design_dir.mkdir(parents=True)
        outside = self.tmp / "evil.fig"
        outside.write_bytes(b"outside")
        (design_dir / "evil.fig").symlink_to(outside)
        mpath = design_dir / "parity.toml"
        mpath.write_text(
            '[[screen]]\nid = "evil"\nfig = "design/evil.fig"\nview = "home"\n',
            encoding="utf-8",
        )

        with self.assertRaisesRegex(manifest.ManifestError, "outside repository root"):
            manifest.load_manifest(mpath)

    def test_huge_digit_size_raises_manifest_error(self) -> None:
        huge = ("9" * 4301) + "x400"
        with self.assertRaises(manifest.ManifestError):
            manifest.parse_size(huge)

        path = self._write_manifest(
            f'[[screen]]\nid = "huge"\nfig = "a.fig"\nview = "v"\nsize = "{huge}"\n',
            subdir="huge_size",
        )
        with self.assertRaises(manifest.ManifestError):
            manifest.load_manifest(path)

    def test_scale_arg_preserves_precision(self) -> None:
        self.assertEqual(_make_screen(scale=1.1234567).scale_arg(), "1.1234567")
        self.assertEqual(_make_screen(scale=2.0).scale_arg(), "2")
        self.assertEqual(_make_screen(scale=0.5).scale_arg(), "0.5")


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
