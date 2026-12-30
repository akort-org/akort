"""Regression tests: exports run from the nearest akdesign.toml workspace inside the repository."""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from PIL import Image

_SCRIPTS_DIR = str(Path(__file__).resolve().parents[1])
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from design_parity import engines  # noqa: E402
from design_parity.manifest import Dimensions, ScreenConfig  # noqa: E402
from design_parity.test_akort_design import (  # noqa: E402
    _STUB_PROBE_SH,
    _make_exec,
    _make_stub_akort_design,
    _make_stub_openpencil,
    _read_log,
    _run_cli,
)
from design_parity.test_source_check import _REAL_TOOL  # noqa: E402


class WorkspaceRootTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="akort-workspace-root-")
        self.tmp = Path(self._tmp.name).resolve()
        self.repo = self.tmp / "repo"
        self.log = self.tmp / "calls.jsonl"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _touch(self, rel: str, content: str = "stub\n") -> Path:
        path = self.repo / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        return path

    def _export(self, source: str, theme: str | None = None, *extra: str) -> tuple[int, str]:
        theme_line = f'theme = "{theme}"\n' if theme else ""
        manifest = self._touch(
            "design/parity.toml",
            f'[[screen]]\nid = "main"\nsource = "{source}"\nview = "home"\nsize = "320x320"\n{theme_line}',
        )
        rc, _, stderr = _run_cli(
            ["export", "--manifest", str(manifest), "--out-dir", str(self.tmp / "out"), *extra]
        )
        return rc, stderr

    def test_nested_workspace_is_root_for_both_engines(self) -> None:
        self._touch("design/akdesign.toml", 'name = "Nested"\n')
        self._touch("design/screens/main.akdesign")
        self._touch("design/themes/dark.json", "{}")
        akd = _make_stub_akort_design(self.tmp / "akd", self.log)
        op = _make_stub_openpencil(self.tmp / "op", self.log)
        for engine, verb in (("akort-design", "render"), ("openpencil", "build")):
            with self.subTest(engine=engine):
                self.log.unlink(missing_ok=True)
                rc, err = self._export(
                    "design/screens/main.akdesign", "design/themes/dark.json", "--engine", engine,
                    "--akort-design-bin", str(akd), "--openpencil-bin", str(op),
                )
                self.assertEqual(rc, 0, err)
                call = _read_log(self.log)[0]
                argv = call["argv"]
                self.assertEqual(argv[:4], ["--root", str(self.repo / "design"), verb, "screens/main.akdesign"])
                self.assertEqual(argv[argv.index("--theme") + 1], "themes/dark.json")
                self.assertTrue(call["theme_exists"])

    def test_without_workspace_manifest_the_repo_root_is_kept(self) -> None:
        (self.tmp / "akdesign.toml").write_text('name = "Above repo"\n', encoding="utf-8")
        self._touch("design/screens/main.akdesign")
        self.assertEqual(
            engines.resolve_akd_workspace(self.repo, "design/screens/main.akdesign", None),
            (self.repo, "design/screens/main.akdesign", None),
        )

    def test_symlink_escapes_are_rejected(self) -> None:
        self._touch("design/akdesign.toml", 'name = "Nested"\n')
        self._touch("design/screens/main.akdesign")
        (self.tmp / "outside.akdesign").write_text("stub\n", encoding="utf-8")
        (self.tmp / "outside.json").write_text("{}", encoding="utf-8")
        (self.repo / "design/screens/escape.akdesign").symlink_to(self.tmp / "outside.akdesign")
        (self.repo / "design/escape.json").symlink_to(self.tmp / "outside.json")
        akd = _make_stub_akort_design(self.tmp / "akd", self.log)
        for source, theme in (
            ("design/screens/escape.akdesign", None),
            ("design/screens/main.akdesign", "design/escape.json"),
        ):
            with self.subTest(source=source, theme=theme):
                rc, err = self._export(source, theme, "--akort-design-bin", str(akd))
                self.assertNotEqual(rc, 0)
                self.assertIn("resolves outside repository root", err)
        self.assertFalse(self.log.exists())

    def test_binary_without_direct_fails_loudly_and_never_retries(self) -> None:
        self._touch("design/screens/main.akdesign")
        old = _make_exec(
            self.tmp / "old",
            f"#!/bin/sh\n{_STUB_PROBE_SH}echo call >> {self.log}\necho 'unknown flag `--direct` for `render`' >&2\nexit 2\n",
        )
        rc, err = self._export("design/screens/main.akdesign", None, "--akort-design-bin", str(old))
        self.assertNotEqual(rc, 0)
        self.assertIn("does not support render --direct; upgrade it", err)
        self.assertEqual(self.log.read_text(encoding="utf-8"), "call\n")

    @unittest.skipUnless(_REAL_TOOL, "akort-design >= 1.2.0 is not available")
    def test_real_direct_render_honours_node_viewport_mode_and_theme(self) -> None:
        self._touch("design/akdesign.toml", 'name = "Nested"\n')
        self._touch(
            "design/tokens/theme.akdesign",
            'tokens "Theme" modes=[light, dark] default=light {\n  color bg = #ffffff dark=#102030\n}\n',
        )
        self._touch(
            "design/screens/main.akdesign",
            'use "tokens/theme.akdesign" as theme\n\n'
            'artboard "Main" id="main" w=90 h=70 fill=#ff0000 {\n'
            '  rect "Panel" id="panel" w=64 h=48 fill=$theme.bg\n}\n',
        )
        self._touch("design/themes/alt.akdesign", 'theme "Theme" mode=dark {\n  color bg = #405060\n}\n')
        source = self.repo / "design/screens/main.akdesign"
        for theme, rgb in ((None, (0x10, 0x20, 0x30)), ("design/themes/alt.akdesign", (0x40, 0x50, 0x60))):
            with self.subTest(theme=theme):
                screen = ScreenConfig(
                    id="main", source="design/screens/main.akdesign", view="home", node="panel",
                    size=Dimensions(1512, 960), design_mode="Theme=dark", theme=theme,
                )
                out = self.tmp / "real.png"
                engines.export_with_engine(screen, self.repo, source, out)
                with Image.open(out) as image:
                    self.assertEqual(image.size, (64, 48))
                    self.assertEqual(image.convert("RGB").getpixel((32, 24)), rgb)

    @unittest.skipUnless(_REAL_TOOL, "akort-design >= 1.2.0 is not available")
    def test_real_akd_imports_and_fig_theme_render_in_place(self) -> None:
        self._touch("design/akdesign.toml", 'name = "Nested"\n')
        self._touch("design/tokens/theme.akd", 'tokens "Theme" {\n  color bg = #102030\n}\n')
        self._touch("design/tokens/alt.akd", 'theme "Theme" {\n  color bg = #405060\n}\n')
        akd = self._touch(
            "design/screens/main.akd",
            'use "tokens/theme.akd" as theme\n\nartboard "Main" id="main" w=64 h=48 fill=$theme.bg\n',
        )
        design = self.repo / "design"
        fig = design / "screens/main.fig"
        screen = ScreenConfig(id="main", source="design/screens/main.akd", view="home")
        build = engines.build_akort_design_build_command(_REAL_TOOL, design, "screens/main.akd", fig, screen)
        subprocess.run(build, check=True, capture_output=True, timeout=30)
        before = sorted(design.rglob("*"))
        for source in (akd, fig):
            for theme, rgb in ((None, (0x10, 0x20, 0x30)), ("design/tokens/alt.akd", (0x40, 0x50, 0x60))):
                with self.subTest(source=source.name, theme=theme):
                    rel = source.relative_to(self.repo).as_posix()
                    out = self.tmp / "real.png"
                    engines.export_with_engine(
                        ScreenConfig(id="main", source=rel, view="home", theme=theme), self.repo, source, out,
                        akort_design_bin=_REAL_TOOL,
                    )
                    with Image.open(out) as image:
                        self.assertEqual(image.convert("RGB").getpixel((32, 24)), rgb)
        self.assertEqual(sorted(design.rglob("*")), before)

    def test_theme_outside_the_workspace_fails_loudly(self) -> None:
        self._touch("design/akdesign.toml", 'name = "Nested"\n')
        self._touch("design/screens/main.akdesign")
        self._touch("themes/dark.json", "{}")
        akd = _make_stub_akort_design(self.tmp / "akd", self.log)
        rc, err = self._export("design/screens/main.akdesign", "themes/dark.json", "--akort-design-bin", str(akd))
        self.assertNotEqual(rc, 0)
        self.assertIn("outside the design workspace 'design'", err)


if __name__ == "__main__":
    unittest.main()
