import contextlib
import io
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_workspace_deps

SCRIPT = Path(check_workspace_deps.__file__)
ROOT_MANIFEST = '[workspace]\nmembers = ["a"]\n[workspace.dependencies]\nserde = "1"\n'


class CheckWorkspaceDeps(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()
        self.write("", ROOT_MANIFEST)

    def write(self, folder, text):
        path = self.root / folder / "Cargo.toml"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def crate(self, name, text=""):
        self.write(name, f'{text}\n[package]\nname = "crate-{Path(name).name}"\n')

    def run_main(self, root=None):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = check_workspace_deps.main(["--root", str(root or self.root)])
        return code, out.getvalue(), err.getvalue()

    def assert_violations(self, *expected):
        violations, _, _ = check_workspace_deps.check(self.root)
        self.assertEqual([(v.crate, v.section, v.dependency) for v in violations], list(expected))
        code, _, err = self.run_main()
        self.assertEqual(code, 1 if expected else 0, err)
        for violation in violations:
            self.assertIn(
                f"{violation.crate} ({violation.manifest}): [{violation.section}] {violation.dependency}:", err
            )

    def assert_broken(self, message):
        code, _, err = self.run_main()
        self.assertEqual(code, 2, err)
        self.assertIn(message, err)

    def test_real_checkout_passes(self):
        code, out, err = self.run_main(SCRIPT.parent.parent)
        self.assertEqual(code, 0, err)
        self.assertRegex(out, r"ok, [1-9]\d* members, [1-9]\d* dependency entries")

    def test_inline_entries_fail_in_every_form(self):
        forms = {
            "bare string": '[dependencies]\nserde = "1"',
            "version table": '[dependencies]\nserde = { version = "1", features = ["derive"] }',
            "path table": '[dependencies]\nserde = { path = "../serde" }',
            "git table": '[dependencies]\nserde = { git = "https://example.com/serde" }',
            "workspace = false": "[dependencies]\nserde = { workspace = false }",
            "workspace as a string": '[dependencies]\nserde = { workspace = "true" }',
            "version next to workspace": '[dependencies]\nserde = { workspace = true, version = "=0.0.1" }',
            "path next to workspace": '[dependencies]\nserde = { workspace = true, path = "missing" }',
            "dotted key": '[dependencies]\nserde.version = "1"',
            "header": '[dependencies.serde]\nversion = "1"',
        }
        for name, text in forms.items():
            with self.subTest(name):
                self.crate("a", text)
                self.assert_violations(("crate-a", "dependencies", "serde"))

    def test_every_section_is_checked(self):
        kinds = (
            "dependencies",
            "dev-dependencies",
            "dev_dependencies",
            "build-dependencies",
            "build_dependencies",
        )
        targets = ("target.'cfg(unix)'.", "target.'cfg(target_os = \"linux\")'.", "target.'x86_64-pc-windows-msvc'.")
        for section in [prefix + kind for prefix in ("", *targets) for kind in kinds]:
            with self.subTest(section):
                self.crate("a", f'[{section}]\nserde = "1"')
                self.assert_violations(("crate-a", section, "serde"))

    def test_inherited_entries_pass(self):
        self.crate(
            "a",
            '[dependencies]\nserde = { workspace = true, features = ["derive"], optional = true }\n'
            "one.workspace = true\n[dependencies.two]\nworkspace = true\n"
            "[target.'cfg(unix)'.dev-dependencies]\nserde.workspace = true",
        )
        self.assert_violations()
        self.assertIn("ok, 1 members, 4 dependency entries", self.run_main()[1])

    def test_glob_members_and_exclude(self):
        self.write("", '[workspace]\nmembers = ["crates/*"]\nexclude = ["crates/skipped"]\n')
        self.crate("crates/one", '[dependencies]\nserde = "1"')
        self.crate("crates/two", '[dependencies]\nserde = "1"')
        self.crate("crates/skipped", '[dependencies]\nserde = "1"')
        (self.root / "crates/README.md").touch()
        self.assert_violations(("crate-one", "dependencies", "serde"), ("crate-two", "dependencies", "serde"))

    def test_root_package_is_checked(self):
        self.write("", ROOT_MANIFEST + '[package]\nname = "top"\n[dependencies]\nserde = "1"\n')
        self.crate("a")
        self.assert_violations(("top", "dependencies", "serde"))

    def test_root_path_dependency_must_be_a_member(self):
        self.write("", ROOT_MANIFEST + 'a = { path = "./a" }\nb = { path = "b" }\n')
        self.crate("a")
        self.crate("b")
        self.assert_violations(("workspace root", "workspace.dependencies", "b"))

    def test_all_violations_are_reported(self):
        self.write("", '[workspace]\nmembers = ["a", "b"]\n[workspace.dependencies]\nc = { path = "c" }\n')
        self.crate("a", '[dependencies]\nserde = "1"\nok.workspace = true\n[build-dependencies]\ncc = "1"')
        self.crate("b", "[target.'cfg(unix)'.dev-dependencies]\nlibc = \"1\"")
        self.assert_violations(
            ("workspace root", "workspace.dependencies", "c"),
            ("crate-a", "dependencies", "serde"),
            ("crate-a", "build-dependencies", "cc"),
            ("crate-b", "target.'cfg(unix)'.dev-dependencies", "libc"),
        )
        self.assertIn("4 violation(s). Fix: declare", self.run_main()[2])

    def test_broken_input(self):
        self.assert_broken(str(self.root / "a/Cargo.toml"))
        self.write("a", "not toml")
        self.assert_broken(str(self.root / "a/Cargo.toml"))
        self.write("a", "dependencies = 1")
        self.assert_broken("dependencies is not a table")
        for text, message in {
            "[workspace]\nmembers = []": "lists no workspace members",
            "[workspace]": "lists no workspace members",
            '[package]\nname = "x"': "has no [workspace]",
            '[workspace]\nmembers = ["none/*"]': "'none/*' matches nothing",
        }.items():
            with self.subTest(text):
                self.write("", text)
                self.assert_broken(message)
        (self.root / "Cargo.toml").unlink()
        self.assert_broken("cannot read")

    def test_python_without_tomllib(self):
        code = "import runpy, sys; sys.modules['tomllib'] = None; runpy.run_path(sys.argv[1], run_name='__main__')"
        result = subprocess.run(
            [sys.executable, "-c", code, str(SCRIPT)], capture_output=True, text=True, timeout=30, check=False
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("Python 3.11", result.stderr)


if __name__ == "__main__":
    unittest.main()
