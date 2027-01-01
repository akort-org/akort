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

    def crate(self, name, text="", akort="layer = 1"):
        package = f'[package]\nname = "crate-{Path(name).name}"\n[package.metadata.akort]\n{akort}\n'
        self.write(name, f"{text}\n{package}")

    def layers(self, a, b, text="[dependencies]\nb.workspace = true"):
        """Crate `a` depends on crate `b`; both are given by their akort metadata."""
        shared = 'b = { path = "b" }\ntonic = "0.14"\nserde = "1"\n'
        self.write("", f'[workspace]\nmembers = ["a", "b"]\n[workspace.dependencies]\n{shared}')
        self.crate("a", text, a)
        self.crate("b", akort=b)

    def run_main(self, root=None):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = check_workspace_deps.main(["--root", str(root or self.root)])
        return code, out.getvalue(), err.getvalue()

    def assert_violations(self, *expected):
        violations, _ = check_workspace_deps.check(self.root)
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
        self.assertRegex(out, r"ok, [1-9]\d* members, [1-9]\d* dependency entries, [1-9]\d* edges, \d+ exceptions, ")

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
        package = '[package]\nname = "top"\nmetadata.akort.layer = 0\n'
        self.write("", ROOT_MANIFEST + package + '[dependencies]\nserde = "1"\n')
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

    def test_unlisted_edge_fails(self):
        for a, b in ((1, 2), (4, 3), (5, 4), (6, 7), (7, 5), (9, 3), (8, 0)):
            with self.subTest(f"{a} on {b}"):
                self.layers(f"layer = {a}", f"layer = {b}")
                self.assert_violations(("crate-a", "dependencies", "b"))
                self.assertIn(f"layer {a} (", self.run_main()[2])
                self.assertIn("1 violation(s). Layers: ", self.run_main()[2])
                self.layers(f'layer = {a}\nlayer-exceptions.b = "moves later"', f"layer = {b}")
                self.assert_violations()
                self.assertIn(" 1 edges, 1 exceptions, 0 tonic exceptions", self.run_main()[1])
        for a, b in ((1, 1), (4, 2), (6, 5), (7, 6), (9, 8), (0, 9)):
            with self.subTest(f"{a} on {b}"):
                self.layers(f"layer = {a}", f"layer = {b}")
                self.assert_violations()
                self.assertIn(" 1 edges, 0 exceptions, 0 tonic exceptions", self.run_main()[1])

    def test_stale_exception_fails(self):
        stale = ("crate-a", "package.metadata.akort.layer-exceptions", "b")
        listed = 'layer = 4\nlayer-exceptions.b = "moves later"'
        self.layers(listed, "layer = 3", text="")
        self.assert_violations(stale)
        self.layers(listed, "layer = 2")
        self.assert_violations(stale)
        self.layers(listed, "layer = 3", "[dev-dependencies]\nb.workspace = true")
        self.assert_violations(stale)

    def test_missing_layer_fails(self):
        for akort in ("", "layer = 10", "layer = true", "layer = 1.0", 'layer = "1"'):
            with self.subTest(akort):
                self.layers("layer = 1", akort)
                self.assert_violations(("crate-b", "package.metadata.akort", "layer"))
        self.write("b", '[package]\nname = "crate-b"\n')
        self.assert_violations(("crate-b", "package.metadata.akort", "layer"))

    def test_metadata_is_checked(self):
        forbidden = ("crate-a", "dependencies", "b")
        self.layers('layer = 4\nlayer-exception.b = "a typo"', "layer = 3")
        self.assert_violations(("crate-a", "package.metadata.akort", "layer-exception"), forbidden)
        for reason in ('""', '" "', "true"):
            with self.subTest(reason):
                self.layers(f"layer = 4\nlayer-exceptions.b = {reason}", "layer = 3")
                self.assert_violations(("crate-a", "package.metadata.akort.layer-exceptions", "b"))
        self.layers('layer = 4\nlayer-exceptions = ["b"]', "layer = 3")
        self.assert_broken("layer-exceptions is not a table")

    def test_renamed_dependency_counts(self):
        self.layers("layer = 4", "layer = 3", "[dependencies]\nshort.workspace = true\nrpc.workspace = true")
        shared = 'short = { path = "./b", package = "crate-b" }\nrpc = { package = "tonic", version = "0.14" }\n'
        self.write("", f'[workspace]\nmembers = ["a", "b"]\n[workspace.dependencies]\n{shared}')
        self.assert_violations(("crate-a", "dependencies", "short"), ("crate-a", "dependencies", "rpc"))

    def test_per_target_dependency_counts(self):
        text = "[target.'cfg(unix)'.dependencies]\nb.workspace = true\ntonic.workspace = true"
        section = "target.'cfg(unix)'.dependencies"
        self.layers("layer = 4", "layer = 3", text)
        self.assert_violations(("crate-a", section, "b"), ("crate-a", section, "tonic"))
        self.layers('layer = 4\nlayer-exceptions.b = "later"\ntonic-exception = "later"', "layer = 3", text)
        self.assertIn(" 1 edges, 1 exceptions, 1 tonic exceptions", self.run_main()[1])

    def test_dev_dependency_does_not_count(self):
        for kind in ("dev-dependencies", "build-dependencies", "target.'cfg(unix)'.dev-dependencies"):
            with self.subTest(kind):
                self.layers("layer = 4", "layer = 3", f"[{kind}]\nb.workspace = true\ntonic.workspace = true")
                self.assert_violations()
                self.assertIn(" 2 dependency entries, 0 edges, ", self.run_main()[1])

    def test_tonic_needs_a_reason_outside_doors(self):
        uses = "[dependencies]\ntonic.workspace = true"
        setting = ("crate-a", "package.metadata.akort", "tonic-exception")
        self.layers("layer = 4", "layer = 1", uses)
        self.assert_violations(("crate-a", "dependencies", "tonic"))
        self.layers('layer = 4\ntonic-exception = ""', "layer = 1", uses)
        self.assert_violations(setting)
        self.layers('layer = 4\ntonic-exception = "its errors are tonic::Status"', "layer = 1", uses)
        self.assert_violations()
        self.assertIn(" 0 edges, 0 exceptions, 1 tonic exceptions", self.run_main()[1])
        self.layers("layer = 7", "layer = 1", uses)
        self.assert_violations()
        for akort, text in (("layer = 7", uses), ("layer = 4", "")):
            with self.subTest(f"stale, {akort}"):
                self.layers(f'{akort}\ntonic-exception = "stale"', "layer = 1", text)
                self.assert_violations(setting)
        for name in ("akort-rpc", "akort-client-grpc"):
            self.write("a", f'{uses}\n[package]\nname = "{name}"\nmetadata.akort.layer = 1\n')
            self.assert_violations()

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
