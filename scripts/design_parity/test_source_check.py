"""Tests for the akort-design version gate and design-source validation."""

from __future__ import annotations

import json
import os
import select
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

_SCRIPTS_DIR = str(Path(__file__).resolve().parents[1])
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

from design_parity import engines, source_check, tool_process, tool_version  # noqa: E402
from design_parity.manifest import load_manifest  # noqa: E402
from design_parity.test_akort_design import (  # noqa: E402
    _make_exec,
    _make_stub_openpencil,
    _read_log,
    _run_cli,
    _write_png,
)
from design_parity.tool_process import RunnerError  # noqa: E402

_STUB = """#!{python}
import json, pathlib, sys, time
argv = sys.argv[1:]
with pathlib.Path({log!r}).open("a", encoding="utf-8") as fh:
    fh.write(json.dumps({{"tool": "akort-design", "argv": argv}}) + "\\n")
if argv == ["--version"]:
    print({version!r})
    sys.exit(0)
step = argv[2]
if step in ("check", "lint", "fmt"):
    if step == {hang!r}:
        time.sleep(60)
    if step in {failing!r}:
        print("[touch-target-size] Warning: small control")
        sys.stderr.write(f"error[ParseError]: {{step}} rejected the source\\n")
        sys.exit(3)
    print(f"{{step}}: 0 errors, 321 warnings")
    sys.exit(0)
out = pathlib.Path(argv[argv.index("-o") + 1])
if step == "build":
    out.write_bytes(b"stub-fig")
    sys.exit(0)
import numpy as np
from PIL import Image
arr = np.empty((320, 320, 4), dtype=np.uint8)
arr[...] = (24, 32, 48, 255)
Image.fromarray(arr, mode="RGBA").save(out, format="PNG")
"""


def _real_tool() -> str | None:
    try:
        return str(engines.require_akort_design().path)
    except RunnerError:
        return None


_REAL_TOOL = _real_tool()


class _Fixture(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="akort-source-check-")
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        self.repo = self.tmp / "repo"
        self.log = self.tmp / "calls.jsonl"
        self.out = self.tmp / "out"
        self.json = self.tmp / "report.json"
        cache = mock.patch.dict(tool_version._verified, clear=True)
        cache.start()
        self.addCleanup(cache.stop)

    def stub(
        self, *, version: str = "akort-design 1.2.0", failing: tuple[str, ...] = (), hang: str = ""
    ) -> Path:
        text = _STUB.format(
            python=sys.executable, log=str(self.log), version=version, failing=failing, hang=hang
        )
        return _make_exec(self.tmp / "akort-design", text)

    def touch(self, rel: str, content: str = "stub\n") -> Path:
        path = self.repo / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        return path

    def manifest(self, *screens: tuple[str, str, bool], touch: bool = True) -> Path:
        body = ""
        for sid, source, enabled in screens:
            if touch:
                self.touch(source)
            body += (
                f'[[screen]]\nid = "{sid}"\nsource = "{source}"\nview = "home"\n'
                f'size = "320x320"\nenabled = {str(enabled).lower()}\n'
            )
        return self.touch("design/parity.toml", body)

    def workspace(self) -> None:
        self.touch("design/akdesign.toml", 'name = "Stub"\n')

    def argvs(self) -> list[list[str]]:
        return [call["argv"] for call in _read_log(self.log)]

    def step_argvs(self) -> list[list[str]]:
        return [argv for argv in self.argvs() if argv[2:3] and argv[2] in ("check", "lint", "fmt")]

    def report(self) -> dict:
        return json.loads(self.json.read_text(encoding="utf-8"))

    def validate(self, manifest: Path, binary: Path, *extra: str) -> tuple[int, str, str]:
        return _run_cli([
            "validate", "--manifest", str(manifest), "--akort-design-bin", str(binary),
            "--json", str(self.json), *extra,
        ])

    def check(self, manifest: Path, binary: Path, *extra: str) -> tuple[int, str, str]:
        return _run_cli([
            "check", "--manifest", str(manifest), "--akort-design-bin", str(binary),
            "--out-dir", str(self.out), "--skip-capture", "--json", str(self.json), *extra,
        ])


class VersionGateTests(_Fixture):
    def test_accepts_the_minimum_and_newer(self) -> None:
        for version in ("1.2.0", "1.2.1", "1.3.0", "2.0.0", "1.10.0", "1.2.0+build.5", "1.2.1-rc1"):
            with self.subTest(version=version):
                tool_version._verified.clear()
                tool = engines.require_akort_design(self.stub(version=f"akort-design {version}"))
                self.assertEqual(tool.version, version)

    def test_rejects_older_and_unparseable_versions(self) -> None:
        for reported in (
            "akort-design 1.1.0", "akort-design 1.1.9", "akort-design 0.9.12", "akort-design 1.2.0-rc1",
            "akort-design 1.2.0-rc1+build.5", "akort-design 1.2", "akort-design 01.2.0", "akort-design 1.3.0-01",
            "akort-design v1.2.0", "akort-design 1.2.0 extra", "other-tool 9.9.9", "garbage", "",
        ):
            with self.subTest(reported=reported):
                binary = self.stub(version=reported)
                with self.assertRaises(RunnerError) as ctx:
                    engines.require_akort_design(binary)
                message = str(ctx.exception)
                for token in (
                    str(binary), reported.removeprefix("akort-design "), "akort-design >= 1.2.0",
                    "cargo install akort-design --version =1.2.0 "
                    "--locked --no-default-features --bin akort-design",
                    "--akort-design-bin", "AKORT_DESIGN_BIN",
                ):
                    self.assertIn(token, message)

    def test_rejects_nonzero_exit_and_exec_failure(self) -> None:
        nonzero = _make_exec(self.tmp / "nonzero", "#!/bin/sh\necho 'akort-design 1.2.0'\nexit 4\n")
        with self.assertRaisesRegex(RunnerError, r"exit 4 .*1\.2\.0 is required"):
            engines.require_akort_design(nonzero)
        broken = _make_exec(self.tmp / "broken", "#!/nonexistent/interpreter\n")
        with self.assertRaisesRegex(RunnerError, r"could not be executed.*1\.2\.0 is required"):
            engines.require_akort_design(broken)

    def test_hang_is_bounded_even_when_a_child_holds_the_pipes(self) -> None:
        hang = _make_exec(self.tmp / "hang", "#!/bin/sh\nsleep 60 &\nsleep 60\n")
        started = time.monotonic()
        with self.assertRaisesRegex(RunnerError, r"did not answer --version within 0\.3s"):
            engines.require_akort_design(hang, timeout_secs=0.3)
        self.assertLess(time.monotonic() - started, 10.0)

    def test_success_is_cached_until_the_binary_changes(self) -> None:
        binary = self.stub()
        for _ in range(3):
            engines.require_akort_design(binary)
        self.assertEqual(self.argvs(), [["--version"]])
        self.stub(version="akort-design 1.1.0")
        for _ in range(2):
            with self.assertRaisesRegex(RunnerError, "1.1.0"):
                engines.require_akort_design(binary)
        self.assertEqual(len(self.argvs()), 3)

    def test_replacement_with_the_same_size_and_mtime_is_probed_again(self) -> None:
        def write(name: str, version: str) -> Path:
            return _make_exec(self.tmp / name, f"#!/bin/sh\necho akort-design {version}\n")

        binary, older = write("tool", "1.2.0"), write("older", "1.1.0")
        engines.require_akort_design(binary)
        stat = binary.stat()
        os.utime(older, ns=(stat.st_atime_ns, stat.st_mtime_ns))
        os.replace(older, binary)
        self.assertEqual((binary.stat().st_size, binary.stat().st_mtime_ns), (stat.st_size, stat.st_mtime_ns))
        with self.assertRaisesRegex(RunnerError, "reported version 1.1.0"):
            engines.require_akort_design(binary)

    def test_sigterm_ends_the_detached_tool(self) -> None:
        fifo = self.tmp / "alive"
        os.mkfifo(fifo)
        # The tool holds the pipe's only write end, so end of file means that it is gone.
        tool = _make_exec(self.tmp / "slow", f"#!/bin/sh\nexec 3>'{fifo}'\necho up >&3\nsleep 60\n")
        code = f"from design_parity.tool_process import run_bounded; run_bounded([{str(tool)!r}], 60)"
        harness = subprocess.Popen([sys.executable, "-c", code], cwd=_SCRIPTS_DIR)
        self.addCleanup(harness.wait, timeout=10)
        self.addCleanup(harness.kill)
        reader = os.open(fifo, os.O_RDONLY | os.O_NONBLOCK)
        self.addCleanup(os.close, reader)

        def read() -> bytes:
            self.assertTrue(select.select([reader], [], [], 10)[0], "the tool neither wrote nor closed the pipe")
            return os.read(reader, 16)

        self.assertEqual(read(), b"up\n")
        harness.send_signal(signal.SIGTERM)
        self.assertEqual(harness.wait(timeout=10), 128 + signal.SIGTERM)
        self.assertEqual(read(), b"")

    def test_sigterm_while_spawning_ends_the_tool_and_restores_the_handler(self) -> None:
        tool = _make_exec(self.tmp / "slow", "#!/bin/sh\nsleep 60\n")
        previous = signal.getsignal(signal.SIGTERM)
        spawned: list[subprocess.Popen[bytes]] = []
        real_popen = subprocess.Popen

        def popen_then_sigterm(*args: object, **kwargs: object) -> subprocess.Popen[bytes]:
            spawned.append(real_popen(*args, **kwargs))
            signal.raise_signal(signal.SIGTERM)
            return spawned[0]

        with (
            mock.patch.object(tool_process.subprocess, "Popen", popen_then_sigterm),
            self.assertRaises(SystemExit) as ctx,
        ):
            tool_process.run_bounded([str(tool)], 30)
        self.assertEqual(ctx.exception.code, 128 + signal.SIGTERM)
        self.assertEqual(spawned[0].returncode, -signal.SIGKILL)
        self.assertIs(signal.getsignal(signal.SIGTERM), previous)

    def test_every_akort_design_export_path_enforces_the_minimum(self) -> None:
        openpencil = _make_stub_openpencil(self.tmp / "openpencil", self.log)
        old = self.stub(version="akort-design 1.1.0")
        for engine, source in (
            ("akort-design", "design/screens/main.akdesign"),
            ("akort-design", "design/screens/main.fig"),
            ("openpencil", "design/screens/main.akdesign"),
        ):
            with self.subTest(engine=engine, source=source):
                self.log.unlink(missing_ok=True)
                rc, _, err = _run_cli([
                    "export", "--manifest", str(self.manifest(("main", source, True))),
                    "--out-dir", str(self.out), "--engine", engine,
                    "--akort-design-bin", str(old), "--openpencil-bin", str(openpencil),
                ])
                self.assertEqual(rc, 1)
                self.assertIn("akort-design >= 1.2.0 is required", err)
                self.assertEqual(self.argvs(), [["--version"]])

    def test_openpencil_fig_export_needs_no_akort_design(self) -> None:
        openpencil = _make_stub_openpencil(self.tmp / "openpencil", self.log)
        rc, _, err = _run_cli([
            "export", "--manifest", str(self.manifest(("main", "design/screens/main.fig", True))),
            "--out-dir", str(self.out), "--engine", "openpencil",
            "--akort-design-bin", str(self.tmp / "missing"), "--openpencil-bin", str(openpencil),
        ])
        self.assertEqual(rc, 0, err)


class ValidateCommandTests(_Fixture):
    def test_success_covers_disabled_screens_once_per_workspace(self) -> None:
        self.workspace()
        manifest = self.manifest(
            ("one", "design/screens/one.akdesign", True), ("two", "design/pages/sub/two.akdesign", False)
        )
        rc, out, err = self.validate(manifest, self.stub())
        self.assertEqual((rc, err), (0, ""))
        root = str(self.repo / "design")
        self.assertEqual(self.step_argvs(), [
            ["--root", root, "check", "akdesign.toml"],
            ["--root", root, "lint", "akdesign.toml"],
            ["--root", root, "fmt", "--check", "akdesign.toml"],
        ])
        self.assertIn("design/akdesign.toml: lint: lint: 0 errors, 321 warnings", out)
        report = self.report()
        self.assertEqual(report["version"], 1)
        self.assertEqual(report["validation"], {
            "status": "passed",
            "reason": None,
            "tool_version": "1.2.0",
            "workspaces": [{
                "root": "design",
                "target": "akdesign.toml",
                "screens": ["one", "two"],
                "steps": [
                    {
                        "step": step, "passed": True, "exit_code": 0,
                        "summary": f"{step.split()[0]}: 0 errors, 321 warnings",
                        "output": f"{step.split()[0]}: 0 errors, 321 warnings",
                    }
                    for step in ("check", "lint", "fmt --check")
                ],
            }],
            "unvalidated_sources": [],
        })

    def test_each_failing_step_fails_without_stopping_the_others(self) -> None:
        self.workspace()
        manifest = self.manifest(("one", "design/screens/one.akdesign", True))
        for step in ("check", "lint", "fmt"):
            with self.subTest(step=step):
                self.log.unlink(missing_ok=True)
                rc, _, err = self.validate(manifest, self.stub(failing=(step,)))
                self.assertEqual(rc, 1)
                self.assertEqual(len(self.step_argvs()), 3)
                self.assertIn(f"{step} rejected the source", err)
                self.assertIn("1 warning and info lines not repeated here", err)
                validation = self.report()["validation"]
                self.assertEqual(validation["status"], "failed")
                self.assertIn("(exit 3)", validation["reason"])
                failed = [s for s in validation["workspaces"][0]["steps"] if not s["passed"]]
                self.assertEqual([s["step"].split()[0] for s in failed], [step])
                self.assertEqual(failed[0]["exit_code"], 3)
                self.assertIn("Warning: small control", failed[0]["output"])

    def test_step_timeout_is_a_failure(self) -> None:
        self.workspace()
        manifest = self.manifest(("one", "design/screens/one.akdesign", True))
        rc, _, err = self.validate(manifest, self.stub(hang="lint"), "--timeout", "2")
        self.assertEqual(rc, 1)
        self.assertIn("lint failed: timed out after 2s", err)
        self.assertEqual([s["passed"] for s in self.report()["validation"]["workspaces"][0]["steps"]], [True, False, True])

    def test_without_workspace_manifest_each_source_is_checked_from_the_repo_root(self) -> None:
        manifest = self.manifest(
            ("one", "design/screens/one.akdesign", True),
            ("again", "design/screens/one.akdesign", True),
            ("two", "design/screens/two.akd", True),
        )
        rc, _, err = self.validate(manifest, self.stub())
        self.assertEqual(rc, 0, err)
        expected = [
            ["--root", str(self.repo), *step, source]
            for source in ("design/screens/one.akdesign", "design/screens/two.akd")
            for step in source_check.STEPS
        ]
        self.assertEqual(self.step_argvs(), expected)

    def test_sources_the_workspace_scan_ignores_are_checked_directly(self) -> None:
        self.workspace()
        manifest = self.manifest(
            ("std", "design/screens/one.akdesign", True),
            ("outside", "design/drafts/two.akdesign", True),
            ("akd", "design/drafts/three.akd", True),
            ("std-akd", "design/screens/four.akd", True),
        )
        rc, _, err = self.validate(manifest, self.stub())
        self.assertEqual(rc, 0, err)
        self.assertEqual(
            [argv[-1] for argv in self.step_argvs()][::3],
            ["akdesign.toml", "drafts/two.akdesign", "drafts/three.akd"],
        )

    def test_missing_source_and_old_binary_fail(self) -> None:
        self.workspace()
        manifest = self.manifest(("one", "design/screens/gone.akdesign", True), touch=False)
        rc, _, err = self.validate(manifest, self.stub())
        self.assertEqual(rc, 1)
        self.assertIn("source file not found: design/screens/gone.akdesign", err)

        manifest = self.manifest(("one", "design/screens/one.akdesign", True))
        rc, _, err = self.validate(manifest, self.stub(version="akort-design 1.1.0"))
        self.assertEqual(rc, 1)
        self.assertIn("akort-design >= 1.2.0 is required", err)
        self.assertEqual(self.step_argvs(), [])
        self.assertIsNone(self.report()["validation"]["tool_version"])

    def test_nothing_to_validate_and_bad_arguments_exit_2(self) -> None:
        fig = self.manifest(("one", "design/screens/one.fig", True))
        rc, _, err = self.validate(fig, self.tmp / "missing")
        self.assertEqual(rc, 2)
        self.assertIn("one.fig: .fig source, nothing to validate", err)
        self.assertIn("no .akdesign or .akd sources to validate", err)
        validation = self.report()["validation"]
        self.assertEqual(validation["status"], "failed")
        self.assertEqual(validation["unvalidated_sources"], ["design/screens/one.fig"])

        self.assertEqual(self.validate(fig, self.stub(), "--timeout", "0")[0], 2)
        self.assertEqual(self.validate(self.repo / "none.toml", self.stub())[0], 2)

    @unittest.skipUnless(_REAL_TOOL, "akort-design >= 1.2.0 is not available")
    def test_real_binary_passes_valid_and_rejects_broken_sources(self) -> None:
        self.workspace()
        manifest = self.manifest(("one", "design/screens/one.akdesign", True))
        source = self.touch(
            "design/screens/one.akdesign",
            'artboard "Main" id="main" w=90 h=70 fill=#ff0000\n',
        )
        rc, _, err = self.validate(manifest, Path(str(_REAL_TOOL)))
        self.assertEqual(rc, 0, err)
        source.write_text("artboard {{{\n", encoding="utf-8")
        rc, _, err = self.validate(manifest, Path(str(_REAL_TOOL)))
        self.assertEqual(rc, 1)
        self.assertIn("ParseError", err)

    @unittest.skipUnless(_REAL_TOOL, "akort-design >= 1.2.0 is not available")
    def test_real_repo_sources_have_no_errors(self) -> None:
        loaded = load_manifest(Path(__file__).resolve().parents[2] / "design" / "parity.toml")
        result = source_check.validate_sources(
            loaded.screens, loaded.repo_root, akort_design_bin=_REAL_TOOL
        )
        self.assertEqual(result.status, "passed", result.reason)


class CheckValidationTests(_Fixture):
    def setUp(self) -> None:
        super().setUp()
        self.workspace()
        self.screens = self.manifest(
            ("one", "design/screens/one.akdesign", True), ("off", "design/drafts/off.akdesign", False)
        )
        _write_png(self.out / "one.app.png")

    def test_validates_selected_screens_once_before_rendering(self) -> None:
        rc, _, err = self.check(self.screens, self.stub())
        self.assertEqual(rc, 0, err)
        verbs = [argv[0] if argv == ["--version"] else argv[2] for argv in self.argvs()]
        self.assertEqual(verbs, ["--version", "check", "lint", "fmt", "render"])
        report = self.report()
        self.assertEqual(set(report), {"version", "passed", "summary", "screens", "validation"})
        self.assertEqual(report["validation"]["status"], "passed")
        self.assertEqual(report["validation"]["workspaces"][0]["screens"], ["one"])

    def test_validation_failure_alone_fails_the_check_but_still_compares(self) -> None:
        binary = self.stub(failing=("lint",))
        rc, out, err = self.check(self.screens, binary)
        self.assertEqual(rc, 1)
        self.assertIn("lint rejected the source", err)
        self.assertIn("PASS", out)
        first = self.json.read_bytes()
        report = self.report()
        self.assertFalse(report["passed"])
        self.assertEqual(report["summary"], {"total": 1, "passed": 1, "failed": 0, "errored": 0})
        self.assertEqual(report["screens"][0]["status"], "pass")
        self.assertEqual(report["validation"]["status"], "failed")
        self.assertEqual(self.check(self.screens, binary)[0], 1)
        self.assertEqual(self.json.read_bytes(), first)

    def test_skip_flags_warn_and_run_no_validation(self) -> None:
        _write_png(self.out / "one.ref.png")
        for flag in ("--skip-validate", "--skip-export"):
            with self.subTest(flag=flag):
                self.log.unlink(missing_ok=True)
                rc, _, err = self.check(self.screens, self.stub(failing=("lint",)), flag)
                self.assertEqual(rc, 0, err)
                self.assertRegex(err, rf"WARNING: validation skipped: {flag}")
                self.assertEqual(self.step_argvs(), [])
                validation = self.report()["validation"]
                self.assertEqual(validation["status"], "skipped")
                self.assertIn(flag, validation["reason"])
        self.assertEqual(self.argvs(), [])

    def test_require_enabled_exits_2_before_validation(self) -> None:
        manifest = self.manifest(("off", "design/screens/one.akdesign", False))
        rc, _, err = self.check(manifest, self.stub(), "--require-enabled")
        self.assertEqual(rc, 2)
        self.assertNotIn("validate:", err)
        self.assertEqual(self.argvs(), [])
        self.assertEqual(self.report()["validation"]["status"], "skipped")


if __name__ == "__main__":
    unittest.main()
