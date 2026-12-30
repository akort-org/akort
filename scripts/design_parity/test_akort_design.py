"""Unit and stub-subprocess tests for akort-design parity engine integration."""

from __future__ import annotations

import contextlib
import io
import json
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

from design_parity import cli, engines, manifest, runner  # noqa: E402


def _write_png(path: Path, width: int = 320, height: int = 320, color: tuple[int, int, int, int] = (24, 32, 48, 255)) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    arr = np.empty((height, width, 4), dtype=np.uint8)
    arr[...] = color
    Image.fromarray(arr, mode="RGBA").save(path, format="PNG")
    return path


def _make_exec(path: Path, content: str = "#!/bin/sh\nexit 0\n") -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(0o755)
    return path


_STUB_PROBE_PY = (
    "import sys\n"
    "if sys.argv[1:] == ['--version']:\n"
    "    print('akort-design 1.2.0')\n"
    "    sys.exit(0)\n"
    "if sys.argv[1:2] == ['--root'] and sys.argv[3:4] in (['check'], ['lint'], ['fmt']):\n"
    "    print('stub: 0 errors, 0 warnings')\n"
    "    sys.exit(0)\n"
)
_STUB_PROBE_SH = (
    "if [ \"$1\" = --version ]; then echo 'akort-design 1.2.0'; exit 0; fi\n"
    "case \"$3\" in check|lint|fmt) exit 0;; esac\n"
)


def _run_cli(argv: list[str]) -> tuple[int, str, str]:
    stdout, stderr = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
        rc = cli.main(argv)
    return rc, stdout.getvalue(), stderr.getvalue()


def _make_stub_akort_design(stub_path: Path, log_path: Path, w: int = 320, h: int = 320) -> Path:
    script = f"""#!{sys.executable}
{_STUB_PROBE_PY}
import json, pathlib, sys
log_path = pathlib.Path({str(log_path)!r})
argv = sys.argv[1:]
rec = {{"tool": "akort-design", "argv": argv}}
if "--root" in argv and "--theme" in argv:
    rec["theme_exists"] = (pathlib.Path(argv[argv.index("--root") + 1]) / argv[argv.index("--theme") + 1]).is_file()
with log_path.open("a", encoding="utf-8") as fh:
    fh.write(json.dumps(rec) + "\\n")
if "build" in argv:
    out_path = pathlib.Path(argv[argv.index("-o") + 1])
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(b"stub-artifact")
    sys.exit(0)
if "render" in argv:
    import numpy as np
    from PIL import Image
    out_path = pathlib.Path(argv[argv.index("-o") + 1])
    out_path.parent.mkdir(parents=True, exist_ok=True)
    arr = np.empty(({h}, {w}, 4), dtype=np.uint8)
    arr[...] = (24, 32, 48, 255)
    Image.fromarray(arr, mode="RGBA").save(out_path, format="PNG")
    sys.exit(0)
sys.stderr.write("unexpected args: " + " ".join(argv) + "\\n")
sys.exit(2)
"""
    return _make_exec(stub_path, script)


def _make_stub_openpencil(stub_path: Path, log_path: Path, w: int = 320, h: int = 320) -> Path:
    script = f"""#!{sys.executable}
import json, pathlib, sys
import numpy as np
from PIL import Image
argv = sys.argv[1:]
with pathlib.Path({str(log_path)!r}).open("a", encoding="utf-8") as fh:
    fh.write(json.dumps({{"tool": "openpencil", "argv": argv}}) + "\\n")
if argv and argv[0] == "export":
    out_path = pathlib.Path(argv[argv.index("-o") + 1])
    out_path.parent.mkdir(parents=True, exist_ok=True)
    arr = np.empty(({h}, {w}, 4), dtype=np.uint8)
    arr[...] = (24, 32, 48, 255)
    Image.fromarray(arr, mode="RGBA").save(out_path, format="PNG")
    sys.exit(0)
sys.stderr.write("unexpected openpencil args\\n")
sys.exit(2)
"""
    return _make_exec(stub_path, script)


def _read_log(log_path: Path) -> list[dict[str, object]]:
    if not log_path.exists():
        return []
    return [json.loads(line) for line in log_path.read_text(encoding="utf-8").splitlines() if line]


class ResolveAkortDesignTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="akort-akd-resolve-")
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_precedence_explicit_env_path_release_debug(self) -> None:
        explicit_bin = _make_exec(self.tmp / "explicit" / "akort-design")
        env_bin = _make_exec(self.tmp / "env" / "akort-design")
        path_bin = _make_exec(self.tmp / "path" / "akort-design")
        dev_root = self.tmp / "dev"
        release_bin = _make_exec(dev_root / "target" / "release" / "akort-design")
        debug_bin = _make_exec(dev_root / "target" / "debug" / "akort-design")
        which = lambda name: str(path_bin) if name == "akort-design" else None

        self.assertEqual(
            engines.resolve_akort_design_bin(str(explicit_bin), env={"AKORT_DESIGN_BIN": str(env_bin)}, which=which, dev_root=dev_root),
            explicit_bin.resolve(),
        )
        self.assertEqual(
            engines.resolve_akort_design_bin(env={"AKORT_DESIGN_BIN": str(env_bin)}, which=which, dev_root=dev_root),
            env_bin.resolve(),
        )
        self.assertEqual(engines.resolve_akort_design_bin(env={}, which=which, dev_root=dev_root), path_bin)
        self.assertEqual(engines.resolve_akort_design_bin(env={}, which=lambda _n: None, dev_root=dev_root), release_bin)
        release_bin.chmod(0o644)
        self.assertEqual(engines.resolve_akort_design_bin(env={}, which=lambda _n: None, dev_root=dev_root), debug_bin)

    def test_explicit_path_never_falls_back_to_path(self) -> None:
        path_bin = _make_exec(self.tmp / "path" / "akort-design")
        empty_cwd = self.tmp / "empty"
        empty_cwd.mkdir()
        which = lambda name: str(path_bin) if name == "akort-design" else None
        prev = os.getcwd()
        try:
            os.chdir(empty_cwd)
            for bad in ("./akort-design", str(self.tmp / "missing" / "akort-design")):
                with self.subTest(explicit=bad):
                    with self.assertRaisesRegex(runner.RunnerError, "not found or not executable"):
                        engines.resolve_akort_design_bin(bad, env={}, which=which, dev_root=self.tmp / "dev")
        finally:
            os.chdir(prev)

    def test_missing_or_non_executable_raises_crisp_error(self) -> None:
        dev_root = self.tmp / "dev"
        non_exec = _make_exec(dev_root / "target" / "release" / "akort-design")
        non_exec.chmod(0o644)
        with self.assertRaises(runner.RunnerError) as ctx:
            engines.resolve_akort_design_bin(env={}, which=lambda _n: None, dev_root=dev_root)
        msg = str(ctx.exception)
        for token in ("--akort-design-bin", "AKORT_DESIGN_BIN", "PATH", "target/release/akort-design"):
            self.assertIn(token, msg)


class AkortDesignManifestTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="akort-akd-manifest-")
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _write_manifest(self, text: str) -> Path:
        path = self.tmp / "parity.toml"
        path.write_text(text, encoding="utf-8")
        return path

    def test_repo_manifest_uses_akort_design_default(self) -> None:
        loaded = manifest.load_manifest(Path(__file__).resolve().parents[2] / "design" / "parity.toml")
        self.assertEqual(loaded.defaults.engine, "akort-design")
        for screen in loaded.screens:
            self.assertEqual(screen.engine, "akort-design")
            self.assertEqual(Path(screen.source).suffix, ".akdesign")

    def test_engine_source_design_mode_and_theme_parsing(self) -> None:
        mpath = self._write_manifest(
            """
[defaults]
engine = "akort-design"
mode = "dense"
design_mode = "Theme=Dark"
theme = "design/themes/base.json"

[[screen]]
id = "akd-screen"
source = "design/screens/main.akdesign"
view = "home"

[[screen]]
id = "fig-legacy"
fig = "design/screens/legacy.fig"
view = "imports"
engine = "openpencil"
mode = "guided"
design_mode = false
theme = false
"""
        )
        loaded = manifest.load_manifest(mpath)
        akd, leg = loaded.by_id()["akd-screen"], loaded.by_id()["fig-legacy"]
        self.assertEqual((akd.engine, akd.source, akd.fig, akd.mode), ("akort-design", "design/screens/main.akdesign", "design/screens/main.akdesign", "dense"))
        self.assertEqual((akd.design_mode, akd.theme), ("Theme=Dark", "design/themes/base.json"))
        self.assertEqual((leg.engine, leg.source, leg.fig, leg.mode), ("openpencil", "design/screens/legacy.fig", "design/screens/legacy.fig", "guided"))
        self.assertIsNone(leg.design_mode)
        self.assertIsNone(leg.theme)

        json_out = self.tmp / "list.json"
        rc, _, stderr = _run_cli(["list", "--manifest", str(mpath), "--json", str(json_out)])
        self.assertEqual(rc, 0, stderr)
        payload = json.loads(json_out.read_text(encoding="utf-8"))
        self.assertEqual(payload["version"], 1)
        by_id = {s["id"]: s for s in payload["screens"]}
        self.assertEqual(by_id["akd-screen"]["fig"], "design/screens/main.akdesign")
        self.assertEqual(by_id["akd-screen"]["source"], "design/screens/main.akdesign")
        self.assertEqual(by_id["akd-screen"]["engine"], "akort-design")
        self.assertEqual(by_id["akd-screen"]["design_mode"], "Theme=Dark")
        self.assertEqual(by_id["akd-screen"]["theme"], "design/themes/base.json")
        self.assertEqual(by_id["fig-legacy"]["engine"], "openpencil")

    def test_rejects_invalid_engine_source_fig_and_theme(self) -> None:
        outside = self.tmp.parent / f"outside-theme-{os.getpid()}.json"
        outside.write_text("{}", encoding="utf-8")
        self.addCleanup(lambda: outside.unlink(missing_ok=True))
        escape_link = self.tmp / "escape-theme.json"
        escape_link.symlink_to(outside)
        cases = {
            "bad_engine": '[defaults]\nengine = "figma"\n',
            "both_fig_and_source": '[[screen]]\nid = "a"\nfig = "a.fig"\nsource = "a.akdesign"\nview = "v"\n',
            "missing_fig_and_source": '[[screen]]\nid = "a"\nview = "v"\n',
            "fig_with_akdesign_ext": '[[screen]]\nid = "a"\nfig = "a.akdesign"\nview = "v"\n',
            "source_with_bad_ext": '[[screen]]\nid = "a"\nsource = "a.png"\nview = "v"\n',
            "source_parent": '[[screen]]\nid = "a"\nsource = "../a.akdesign"\nview = "v"\n',
            "theme_abs": '[defaults]\ntheme = "/tmp/t.json"\n',
            "theme_parent": '[defaults]\ntheme = "../t.json"\n',
            "theme_bool_true": '[defaults]\ntheme = true\n',
            "theme_symlink_escape": f'[defaults]\ntheme = "{escape_link.name}"\n',
            "design_mode_empty": '[defaults]\ndesign_mode = "  "\n',
            "design_mode_true": '[defaults]\ndesign_mode = true\n',
        }
        for name, content in cases.items():
            with self.subTest(case=name):
                with self.assertRaises(manifest.ManifestError):
                    manifest.load_manifest(self._write_manifest(content))

    def test_akd_primary_source_manifest_parsing_and_rejections(self) -> None:
        mpath = self._write_manifest(
            """
[[screen]]
id = "akd-primary"
source = "design/screens/main.akd"
theme = "design/tokens/oled.akd"
view = "home"
"""
        )
        loaded = manifest.load_manifest(mpath)
        scr = loaded.by_id()["akd-primary"]
        self.assertEqual(scr.source, "design/screens/main.akd")
        self.assertEqual(scr.fig, "design/screens/main.akd")
        self.assertEqual(scr.theme, "design/tokens/oled.akd")
        for name, bad in {
            "fig_with_akd_ext": '[[screen]]\nid = "a"\nfig = "a.akd"\nview = "v"\n',
            "source_akd_parent": '[[screen]]\nid = "a"\nsource = "../a.akd"\nview = "v"\n',
        }.items():
            with self.subTest(case=name):
                with self.assertRaises(manifest.ManifestError):
                    manifest.load_manifest(self._write_manifest(bad))


class AkortDesignExportAndCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="akort-akd-export-")
        self.tmp = Path(self._tmp.name)
        self.log = self.tmp / "calls.jsonl"
        self.akd_bin = _make_stub_akort_design(self.tmp / "stub-akort-design", self.log)
        self.op_bin = _make_stub_openpencil(self.tmp / "stub-openpencil", self.log)
        self.out_dir = self.tmp / "out"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _write_manifest(self, text: str) -> Path:
        path = self.tmp / "parity.toml"
        path.write_text(text, encoding="utf-8")
        return path

    def _touch(self, rel: str, content: str = "stub\n") -> Path:
        path = self.tmp / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        return path

    def test_export_and_check_akdesign_with_akort_design(self) -> None:
        self._touch("design/screens/main.akdesign")
        self._touch("design/themes/dark.json", "{}")
        mpath = self._write_manifest(
            """
[[screen]]
id = "main"
source = "design/screens/main.akdesign"
view = "home"
node = "12:34"
size = "320x320"
scale = 2.0
design_mode = "Theme=Dark"
theme = "design/themes/dark.json"
enabled = true
"""
        )
        rc, _, stderr = _run_cli(["export", "--manifest", str(mpath), "--out-dir", str(self.out_dir), "--akort-design-bin", str(self.akd_bin)])
        self.assertEqual(rc, 0, stderr)
        self.assertTrue((self.out_dir / "main.ref.png").is_file())
        self.assertEqual(list(self.out_dir.glob("*.tmp.png")), [])
        calls = _read_log(self.log)
        self.assertEqual(len(calls), 1)
        argv = calls[0]["argv"]
        self.assertEqual(argv[:10], ["--root", str(self.tmp.resolve()), "render", "design/screens/main.akdesign", "--direct", "-f", "png", "-s", "2", "-o"])
        self.assertEqual(argv[11:], ["--node", "12:34", "--viewport", "320x320", "--mode", "Theme=Dark", "--theme", "design/themes/dark.json"])
        self.assertTrue(calls[0]["theme_exists"])

        _write_png(self.out_dir / "main.app.png", 320, 320)
        report_path = self.tmp / "report.json"
        rc_check, _, err_check = _run_cli([
            "check", "--manifest", str(mpath), "--out-dir", str(self.out_dir),
            "--akort-design-bin", str(self.akd_bin), "--skip-capture", "--json", str(report_path),
        ])
        self.assertEqual(rc_check, 0, err_check)
        report = json.loads(report_path.read_text(encoding="utf-8"))
        self.assertEqual(report["version"], 1)
        self.assertTrue(report["passed"])
        self.assertEqual(report["summary"], {"total": 1, "passed": 1, "failed": 0, "errored": 0})
        self.assertEqual(report["screens"][0]["status"], "pass")
        self.assertTrue((self.out_dir / "main.diff.png").is_file())
        self.assertTrue((self.out_dir / "main.compare.png").is_file())

    def test_check_failure_clears_stale_ref_and_reports_error(self) -> None:
        self._touch("design/screens/main.akdesign")
        failing = _make_exec(self.tmp / "fail-akd", f"#!/bin/sh\n{_STUB_PROBE_SH}echo boom >&2\nexit 1\n")
        mpath = self._write_manifest(
            '[[screen]]\nid = "main"\nsource = "design/screens/main.akdesign"\nview = "home"\nsize = "320x320"\nenabled = true\n'
        )
        _write_png(self.out_dir / "main.ref.png", 320, 320)
        report_path = self.tmp / "fail-report.json"
        rc, _, stderr = _run_cli([
            "check", "--manifest", str(mpath), "--out-dir", str(self.out_dir),
            "--akort-design-bin", str(failing), "--skip-capture", "--json", str(report_path),
        ])
        self.assertEqual(rc, 1)
        self.assertIn("boom", stderr)
        self.assertFalse((self.out_dir / "main.ref.png").exists())
        report = json.loads(report_path.read_text(encoding="utf-8"))
        self.assertFalse(report["passed"])
        self.assertEqual(report["screens"][0]["status"], "error")

    def test_export_fig_renders_directly_in_its_workspace_with_theme(self) -> None:
        self._touch("design/akdesign.toml", 'name = "Test"\n')
        self._touch("design/screens/legacy.fig", "fig-bytes")
        self._touch("design/themes/dark.json", "{}")
        mpath = self._write_manifest(
            """
[[screen]]
id = "legacy"
fig = "design/screens/legacy.fig"
view = "imports"
page_id = "0:1"
size = "320x320"
design_mode = "Theme=Dark"
theme = "design/themes/dark.json"
enabled = true
"""
        )
        rc, _, stderr = _run_cli([
            "export", "--manifest", str(mpath), "--out-dir", str(self.out_dir),
            "--engine", "akort-design", "--akort-design-bin", str(self.akd_bin),
        ])
        self.assertEqual(rc, 0, stderr)
        self.assertTrue((self.out_dir / "legacy.ref.png").is_file())
        calls = _read_log(self.log)
        self.assertEqual(len(calls), 1)
        argv = calls[0]["argv"]
        self.assertEqual(argv[:5], ["--root", str(self.tmp.resolve() / "design"), "render", "screens/legacy.fig", "--direct"])
        self.assertEqual(argv[argv.index("--node") + 1], "0:1")
        self.assertEqual(argv[argv.index("--theme") + 1], "themes/dark.json")
        self.assertTrue(calls[0]["theme_exists"])

    def test_akort_design_rejects_page_selector(self) -> None:
        self._touch("design/screens/p.akdesign")
        mpath = self._write_manifest(
            '[[screen]]\nid = "by-page"\nsource = "design/screens/p.akdesign"\nview = "home"\npage = "Main"\nenabled = true\n'
        )
        rc, _, stderr = _run_cli(["export", "--manifest", str(mpath), "--out-dir", str(self.out_dir), "--akort-design-bin", str(self.akd_bin)])
        self.assertEqual(rc, 1)
        self.assertIn("does not support 'page' selector", stderr)
        self.assertEqual(_read_log(self.log), [])

    def test_openpencil_fallback_for_fig_and_akdesign(self) -> None:
        fig = self._touch("design/screens/f.fig", "fig")
        self._touch("design/screens/a.akdesign", "akd")
        self._touch("design/themes/dark.json", "{}")
        mpath = self._write_manifest(
            """
[[screen]]
id = "from-fig"
fig = "design/screens/f.fig"
view = "home"
page = "Main"
size = "320x320"
enabled = true

[[screen]]
id = "from-akd"
source = "design/screens/a.akdesign"
view = "imports"
page = "Main"
size = "320x320"
design_mode = "Theme=Dark"
theme = "design/themes/dark.json"
enabled = true
"""
        )
        rc, _, stderr = _run_cli([
            "export", "--manifest", str(mpath), "--out-dir", str(self.out_dir),
            "--engine", "openpencil", "--akort-design-bin", str(self.akd_bin), "--openpencil-bin", str(self.op_bin),
        ])
        self.assertEqual(rc, 0, stderr)
        self.assertTrue((self.out_dir / "from-fig.ref.png").is_file())
        self.assertTrue((self.out_dir / "from-akd.ref.png").is_file())
        calls = _read_log(self.log)
        self.assertEqual(len(calls), 3)
        self.assertEqual(calls[0]["tool"], "openpencil")
        self.assertEqual(calls[0]["argv"][:2], ["export", str(fig.resolve())])
        build_argv = calls[1]["argv"]
        self.assertEqual(calls[1]["tool"], "akort-design")
        self.assertEqual(build_argv[:5], ["--root", str(self.tmp.resolve()), "build", "design/screens/a.akdesign", "-o"])
        self.assertEqual(build_argv[6:], ["--viewport", "320x320", "--mode", "Theme=Dark", "--theme", "design/themes/dark.json"])
        self.assertEqual(calls[2]["tool"], "openpencil")
        self.assertEqual(calls[2]["argv"][:2], ["export", build_argv[5]])
        self.assertEqual(calls[2]["argv"][-2:], ["--page", "Main"])

    def test_check_failure_json_report_is_byte_identical_across_temp_dirs(self) -> None:
        self._touch("design/screens/broken.akdesign", "not valid dsl {{{\n")
        failing = _make_exec(
            self.tmp / "fail-akd",
            f"#!{sys.executable}\n{_STUB_PROBE_PY}"
            "import sys\n"
            "argv = sys.argv[1:]\n"
            "out = argv[argv.index('-o') + 1] if '-o' in argv else ''\n"
            "sys.stderr.write(f'parse error while targeting {out}\\n')\n"
            "sys.exit(1)\n",
        )
        mpath = self._write_manifest(
            '[[screen]]\nid = "broken"\nsource = "design/screens/broken.akdesign"\nview = "home"\nsize = "320x320"\nenabled = true\n'
        )
        tmp_a = self.tmp / "tmpdir-alpha"
        tmp_b = self.tmp / "tmpdir-beta"
        tmp_a.mkdir()
        tmp_b.mkdir()
        prev_tmpdir = os.environ.get("TMPDIR")
        prev_tempdir = tempfile.tempdir
        try:
            os.environ["TMPDIR"] = str(tmp_a)
            tempfile.tempdir = str(tmp_a)
            report_1 = self.tmp / "report-1.json"
            rc1, _, err1 = _run_cli([
                "check", "--manifest", str(mpath), "--out-dir", str(self.out_dir),
                "--akort-design-bin", str(failing), "--skip-capture", "--json", str(report_1),
            ])
            os.environ["TMPDIR"] = str(tmp_b)
            tempfile.tempdir = str(tmp_b)
            report_2 = self.tmp / "report-2.json"
            rc2, _, err2 = _run_cli([
                "check", "--manifest", str(mpath), "--out-dir", str(self.out_dir),
                "--akort-design-bin", str(failing), "--skip-capture", "--json", str(report_2),
            ])
            self.assertEqual((rc1, rc2), (1, 1))
            self.assertEqual(report_1.read_bytes(), report_2.read_bytes())
            self.assertIn(".tmp.png", err1)
            self.assertIn(".tmp.png", err2)
            payload = json.loads(report_1.read_text(encoding="utf-8"))
            err_msg = payload["screens"][0]["error"]
            self.assertIn("akort-design render", err_msg)
            self.assertIn("design/screens/broken.akdesign", err_msg)
            self.assertNotIn(".tmp.png", err_msg)
            self.assertNotIn("tmpdir-alpha", err_msg)
            self.assertNotIn("tmpdir-beta", err_msg)

            os.environ["TMPDIR"] = str(tmp_a)
            tempfile.tempdir = str(tmp_a)
            op_report_1 = self.tmp / "report-op-1.json"
            rc3, _, err3 = _run_cli([
                "check", "--manifest", str(mpath), "--out-dir", str(self.out_dir),
                "--engine", "openpencil", "--akort-design-bin", str(failing),
                "--openpencil-bin", str(self.op_bin), "--skip-capture", "--json", str(op_report_1),
            ])
            os.environ["TMPDIR"] = str(tmp_b)
            tempfile.tempdir = str(tmp_b)
            op_report_2 = self.tmp / "report-op-2.json"
            rc4, _, err4 = _run_cli([
                "check", "--manifest", str(mpath), "--out-dir", str(self.out_dir),
                "--engine", "openpencil", "--akort-design-bin", str(failing),
                "--openpencil-bin", str(self.op_bin), "--skip-capture", "--json", str(op_report_2),
            ])
            self.assertEqual((rc3, rc4), (1, 1))
            self.assertEqual(op_report_1.read_bytes(), op_report_2.read_bytes())
            self.assertIn("tmpdir-alpha", err3)
            self.assertIn("tmpdir-beta", err4)
            op_err = json.loads(op_report_1.read_text(encoding="utf-8"))["screens"][0]["error"]
            self.assertIn("akort-design build", op_err)
            self.assertIn("design/screens/broken.akdesign", op_err)
            self.assertNotIn("akort-parity-op-", op_err)
            self.assertNotIn("tmpdir-alpha", op_err)
            self.assertNotIn("tmpdir-beta", op_err)
        finally:
            tempfile.tempdir = prev_tempdir
            if prev_tmpdir is None:
                os.environ.pop("TMPDIR", None)
            else:
                os.environ["TMPDIR"] = prev_tmpdir

    def test_check_require_enabled_fails_on_zero_enabled_and_preserves_default(self) -> None:
        mpath = self._write_manifest(
            """
[[screen]]
id = "disabled-one"
source = "design/screens/disabled.akdesign"
view = "home"
size = "320x320"
enabled = false
"""
        )
        default_report = self.tmp / "default-report.json"
        rc_default, out_default, err_default = _run_cli([
            "check", "--manifest", str(mpath), "--skip-export", "--skip-capture",
            "--json", str(default_report),
        ])
        self.assertEqual(rc_default, 0, err_default)
        self.assertIn("No enabled screens", out_default)
        self.assertEqual(err_default, "")
        default_payload = json.loads(default_report.read_text(encoding="utf-8"))
        self.assertEqual(default_payload["version"], 1)
        self.assertTrue(default_payload["passed"])
        self.assertEqual(default_payload["summary"], {"total": 0, "passed": 0, "failed": 0, "errored": 0})
        self.assertEqual(default_payload["screens"], [])
        self.assertNotIn("error", default_payload)

        req_report_1 = self.tmp / "req-report-1.json"
        req_report_2 = self.tmp / "req-report-2.json"
        rc_req_1, out_req_1, err_req_1 = _run_cli([
            "check", "--manifest", str(mpath), "--require-enabled",
            "--skip-export", "--skip-capture", "--json", str(req_report_1),
        ])
        rc_req_2, _, err_req_2 = _run_cli([
            "check", "--manifest", str(mpath), "--require-enabled",
            "--skip-export", "--skip-capture", "--json", str(req_report_2),
        ])
        self.assertEqual((rc_req_1, rc_req_2), (2, 2))
        self.assertEqual(out_req_1, "")
        self.assertIn("ERROR:", err_req_1)
        self.assertIn("No enabled screens", err_req_1)
        self.assertEqual(err_req_1, err_req_2)
        self.assertEqual(req_report_1.read_bytes(), req_report_2.read_bytes())
        req_payload = json.loads(req_report_1.read_text(encoding="utf-8"))
        self.assertEqual(req_payload["version"], 1)
        self.assertFalse(req_payload["passed"])
        self.assertEqual(req_payload["summary"], {"total": 0, "passed": 0, "failed": 0, "errored": 0})
        self.assertEqual(req_payload["screens"], [])
        self.assertIn("No enabled screens", req_payload["error"])

        rc_no_json, out_no_json, err_no_json = _run_cli([
            "check", "--manifest", str(mpath), "--require-enabled",
            "--skip-export", "--skip-capture",
        ])
        self.assertEqual(rc_no_json, 2)
        self.assertEqual(out_no_json, "")
        self.assertIn("ERROR:", err_no_json)
        self.assertIn("No enabled screens", err_no_json)

    def test_check_require_enabled_passes_with_screen_override_or_enabled_screen(self) -> None:
        self._touch("design/screens/main.akdesign")
        _write_png(self.out_dir / "main.app.png", 320, 320)

        disabled_manifest = self._write_manifest(
            """
[[screen]]
id = "main"
source = "design/screens/main.akdesign"
view = "home"
size = "320x320"
enabled = false
"""
        )
        override_report = self.tmp / "override-report.json"
        rc_override, _, err_override = _run_cli([
            "check", "--manifest", str(disabled_manifest), "--screen", "main", "--require-enabled",
            "--out-dir", str(self.out_dir), "--akort-design-bin", str(self.akd_bin),
            "--skip-capture", "--json", str(override_report),
        ])
        self.assertEqual(rc_override, 0, err_override)
        override_payload = json.loads(override_report.read_text(encoding="utf-8"))
        self.assertTrue(override_payload["passed"])
        self.assertEqual(override_payload["summary"], {"total": 1, "passed": 1, "failed": 0, "errored": 0})

        enabled_manifest = self._write_manifest(
            """
[[screen]]
id = "main"
source = "design/screens/main.akdesign"
view = "home"
size = "320x320"
enabled = true
"""
        )
        enabled_report = self.tmp / "enabled-report.json"
        rc_enabled, _, err_enabled = _run_cli([
            "check", "--manifest", str(enabled_manifest), "--require-enabled",
            "--out-dir", str(self.out_dir), "--akort-design-bin", str(self.akd_bin),
            "--skip-capture", "--json", str(enabled_report),
        ])
        self.assertEqual(rc_enabled, 0, err_enabled)
        enabled_payload = json.loads(enabled_report.read_text(encoding="utf-8"))
        self.assertTrue(enabled_payload["passed"])
        self.assertEqual(enabled_payload["summary"], {"total": 1, "passed": 1, "failed": 0, "errored": 0})

    def test_export_akd_native_with_akort_design(self) -> None:
        self._touch("design/screens/main.akd", "screen Main {}")
        self._touch("design/tokens/oled.akd", "tokens OLED {}")
        mpath = self._write_manifest(
            """
[[screen]]
id = "main"
source = "design/screens/main.akd"
view = "home"
size = "320x320"
theme = "design/tokens/oled.akd"
enabled = true
"""
        )
        rc, _, stderr = _run_cli([
            "export", "--manifest", str(mpath), "--out-dir", str(self.out_dir),
            "--akort-design-bin", str(self.akd_bin),
        ])
        self.assertEqual(rc, 0, stderr)
        self.assertTrue((self.out_dir / "main.ref.png").is_file())
        calls = _read_log(self.log)
        self.assertEqual(len(calls), 1)
        argv = calls[0]["argv"]
        self.assertEqual(argv[:5], ["--root", str(self.tmp.resolve()), "render", "design/screens/main.akd", "--direct"])
        self.assertEqual(argv[argv.index("--theme") + 1], "design/tokens/oled.akd")
        self.assertTrue(calls[0]["theme_exists"])

    def test_akd_rejection_fails_loudly_and_never_retries(self) -> None:
        self._touch("design/screens/main.akd", "bad dsl")
        fail_bin = _make_exec(
            self.tmp / "parse-fail-akd",
            f"#!{sys.executable}\n{_STUB_PROBE_PY}import json, pathlib, sys\n"
            f"with pathlib.Path({str(self.log)!r}).open('a', encoding='utf-8') as fh:\n"
            "    fh.write(json.dumps({'argv': sys.argv[1:]}) + '\\n')\n"
            "sys.stderr.write(\"module path 'main.akd' must end with '.akdesign'\\n\")\nsys.exit(1)\n",
        )
        mpath = self._write_manifest(
            '[[screen]]\nid = "main"\nsource = "design/screens/main.akd"\nview = "home"\nsize = "320x320"\nenabled = true\n'
        )
        rc, _, stderr = _run_cli([
            "export", "--manifest", str(mpath), "--out-dir", str(self.out_dir),
            "--akort-design-bin", str(fail_bin),
        ])
        self.assertEqual(rc, 1)
        self.assertIn("must end with '.akdesign'", stderr)
        self.assertEqual(len(_read_log(self.log)), 1)

    def test_openpencil_builds_akd_sources_natively(self) -> None:
        self._touch("design/screens/a.akd", 'use "../tokens/oled.akd"\nscreen A {}\n')
        self._touch("design/tokens/oled.akd", "tokens OLED {}\n")
        mpath = self._write_manifest(
            """
[[screen]]
id = "from-akd"
source = "design/screens/a.akd"
view = "home"
page = "Main"
size = "320x320"
theme = "design/tokens/oled.akd"
enabled = true
"""
        )
        rc, _, stderr = _run_cli([
            "export", "--manifest", str(mpath), "--out-dir", str(self.out_dir),
            "--engine", "openpencil", "--akort-design-bin", str(self.akd_bin), "--openpencil-bin", str(self.op_bin),
        ])
        self.assertEqual(rc, 0, stderr)
        native_calls = _read_log(self.log)
        self.assertEqual(len(native_calls), 2)
        self.assertEqual(native_calls[0]["argv"][:5], ["--root", str(self.tmp.resolve()), "build", "design/screens/a.akd", "-o"])
        self.assertEqual(native_calls[1]["tool"], "openpencil")

    def test_missing_akd_source_fails(self) -> None:
        missing_screen = manifest.ScreenConfig(id="missing", source="design/screens/missing.akd", view="home")
        with self.assertRaisesRegex(runner.RunnerError, "source file not found"):
            runner.export_screen(missing_screen, self.tmp, self.out_dir / "missing.ref.png")

    def test_export_error_scrubs_temp_paths_unless_verbose(self) -> None:
        self._touch("screens/main.akd")
        failing = _make_exec(
            self.tmp / "fail-build",
            f"#!{sys.executable}\n{_STUB_PROBE_PY}import sys\nargv = sys.argv[1:]\n"
            "sys.stderr.write(f\"boom inside {argv[argv.index('-o') + 1]}\\n\")\nsys.exit(1)\n",
        )
        mpath = self._write_manifest(
            '[[screen]]\nid = "s"\nsource = "screens/main.akd"\nview = "home"\nsize = "320x320"\nenabled = true\n'
        )
        args = [
            "export", "--manifest", str(mpath), "--out-dir", str(self.out_dir), "--engine", "openpencil",
            "--akort-design-bin", str(failing), "--openpencil-bin", str(self.op_bin),
        ]
        rc, _, err = _run_cli(args)
        self.assertEqual(rc, 1)
        self.assertNotIn("akort-parity-op-", err)
        self.assertIn("<tmp-dir>", err)
        rc_v, _, err_v = _run_cli([*args, "--verbose"])
        self.assertEqual(rc_v, 1)
        self.assertIn("akort-parity-op-", err_v)


if __name__ == "__main__":
    unittest.main()
