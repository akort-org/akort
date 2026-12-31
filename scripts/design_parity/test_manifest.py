"""ManifestTests for Akort Desktop design parity tooling."""

from __future__ import annotations

import os
import struct
import sys
import tempfile
import unittest
from pathlib import Path

_SCRIPTS_DIR = str(Path(__file__).resolve().parents[1])
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from design_parity import manifest  # noqa: E402
from design_parity._test_support import (  # noqa: E402
    _REPO_ROOT,
    _make_screen,
    _solid_rgba,
    _write_rgba_png,
)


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
        app_screens.append("design-review")
        self.assertEqual(ids, [*app_screens, "onboarding-connect", "onboarding-project", "command-center-drawer"])
        for screen in loaded.screens:
            self.assertTrue(screen.source_path(loaded.repo_root).is_file(), screen.id)
            self.assertEqual(str(screen.size), "1512x960")
            self.assertEqual((screen.max_diff_pct, screen.color_threshold, screen.min_ssim), (2.0, 0.10, 0.95))
        enabled = [screen.id for screen in manifest.select_screens(loaded)]
        self.assertEqual(enabled, [*app_screens, "onboarding-connect", "command-center-drawer"])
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


if __name__ == "__main__":
    unittest.main()
