import contextlib
import io
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_doc_tests

CHECKOUT = Path(check_doc_tests.__file__).resolve().parent.parent
FENCE = "```"


def outer(*lines):
    return "".join(f"/// {line}".rstrip() + "\n" for line in lines) + "pub fn f() {}\n"


class CheckDocTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()
        self.write("Cargo.toml", '[workspace]\nmembers = ["a"]\n')
        self.manifest("doctest = false")

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def manifest(self, setting, crate="a"):
        self.write(f"{crate}/Cargo.toml", f'[package]\nname = "crate-{crate}"\n[lib]\n{setting}\n')

    def run_main(self, *arguments, root=None):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = check_doc_tests.main(["--root", str(root or self.root), *arguments])
        return code, out.getvalue(), err.getvalue()

    def assert_found(self, source, *lines, file="a/src/lib.rs"):
        self.write("a/src/lib.rs", source)
        violations, _, _ = check_doc_tests.check(self.root)
        found = [(str(v.file.relative_to(self.root)), v.line) for v in violations]
        self.assertEqual(found, [(file, line) for line in lines], source)

    def test_real_checkout_passes(self):
        code, out, err = self.run_main("--packages", root=CHECKOUT)
        self.assertEqual(code, 0, err)
        self.assertIn("akort-mesh", out.split())

    def test_the_doc_test_of_this_repository_would_be_found(self):
        source = (CHECKOUT / "core/mesh/src/pake.rs").read_text(encoding="utf-8")
        line = source.split("\n").index(f"/// {FENCE}compile_fail") + 1
        self.assert_found(source, line)

    def test_an_ordinary_block_fails_and_names_file_and_fix(self):
        self.write("a/src/lib.rs", outer("Text.", "", FENCE, "assert!(true);", FENCE))
        code, _, err = self.run_main()
        self.assertEqual(code, 1)
        self.assertIn(f"{self.root}/a/src/lib.rs:3: this doc test never runs: crate-a sets `doctest = false`", err)
        self.assertIn(f"{self.root}/a/Cargo.toml", err)
        self.assertIn("Fix: delete `doctest = false`", err)

    def test_languages_as_rustdoc_reads_them(self):
        runs = (
            "",
            "rust",
            "no_run",
            "should_panic",
            "compile_fail",
            "compile_fail,E0382",
            "edition2021",
            "rust,ignore-wasm",
            "ignore-windows",
            "test_harness",
            "standalone_crate",
            "text,rust",
            "rust,text",
            "{.shown}",
            " rust , no_run",
        )
        stays = (
            "text",
            "ignore",
            "rust,ignore",
            "sh",
            "json",
            "console",
            "custom",
            "custom,rust",
            "text,no_run",
            "E0382",
        )
        for info in runs + stays:
            with self.subTest(info):
                self.assert_found(outer(FENCE + info, "x", FENCE), *([1] if info in runs else []))

    def test_every_form_of_a_doc_comment(self):
        block = f"{FENCE}\\nx\\n{FENCE}"
        for source, line in {
            f"//! {FENCE}\n//! x\n//! {FENCE}\n": 1,
            f"/** Text\n\n{FENCE}\nx\n{FENCE}\n*/\nfn f() {{}}\n": 3,
            f"/*!\n * {FENCE}\n * x\n * {FENCE}\n */\n": 2,
            f'#[doc = "{block}"]\nfn f() {{}}\n': 1,
            f'#![doc = r#"\n{FENCE}\nx\n{FENCE}"#]\n': 1,
            f'#[cfg_attr(docsrs, doc = "{block}")]\nfn f() {{}}\n': 1,
            f"/// a\n#[derive(Debug)]\n// note\n/// {FENCE}\n/// x\n/// {FENCE}\nstruct S;\n": 4,
            "/// a\n///\n///     indented();\nfn f() {}\n": 3,
            "///     indented();\n/// text\nfn f() {}\n": 1,
            "/// - a\n///\n///       indented();\nfn f() {}\n": 3,
            f"/// - a\n///   {FENCE}\n///   x\n///   {FENCE}\nfn f() {{}}\n": 2,
            f"/// > {FENCE}\n/// > x\n/// > {FENCE}\nfn f() {{}}\n": 1,
            "/// ~~~\n/// x\n/// ~~~\nfn f() {}\n": 1,
            f"const Q: char = '\"';\n/// {FENCE}\n/// x\n/// {FENCE}\nfn f<'a>() {{}}\n": 2,
        }.items():
            with self.subTest(source):
                self.assert_found(source, line)

    def test_the_quick_filter_and_the_tokens_outside_attributes_miss_nothing(self):
        for source, *lines in (
            ("/// a\n///\n/// \tindented();\nfn f() {}\n", 3),
            ("//! ~~~\n//! x\n//! ~~~\n", 1),
            ("/** a\n\n~~~\nx\n~~~\n*/\nfn f() {}\n", 3),
            ("/** a\n\n        indented();\n\nb\n*/\nfn f() {}\n", 3),
            ("/*!\n\n    indented();\n\nb\n*/\n", 3),
            ('#[doc="~~~\\nx\\n~~~"]\nfn f() {}\n', 1),
            ('#[doc  =  r"~~~\nx\n~~~"]\nfn f() {}\n', 1),
            (f'#[doc /* why */ = "{FENCE}\\nx\\n{FENCE}"]\nfn f() {{}}\n', 1),
            (f'#[doc // why\n= "{FENCE}\\nx\\n{FENCE}"]\nfn f() {{}}\n', 1),
            ('#[doc = "a"]\n#[doc = ""]\n#[doc = "\\tindented();"]\nfn f() {}\n', 3),
            (f"macro_rules! m {{ () => {{\n/// {FENCE}\n/// x\n/// {FENCE}\nfn f() {{}}\n}} }}\n", 2),
            (f'macro_rules! m {{ () => {{\n#[doc = "{FENCE}\\nx\\n{FENCE}"]\nfn f() {{}}\n}} }}\n', 2),
            ("macro_rules! m { ($d:expr) => { #[doc = $d] fn f() {} } }\n", 1),
            (f'const S: &[u8] = br##"\n"# /// {FENCE}\n"##;\n/// {FENCE}\n/// x\n/// {FENCE}\nfn f() {{}}\n', 4),
            (f'm!(xr"\\", "/*");\n/// {FENCE}\n/// x\n/// {FENCE}\nfn f() {{}}\n',),
            (f'const G: &str = "src/**";\n/// {FENCE}\n/// x\n/// {FENCE}\nfn f() {{ let doc = 1; }}\n', 2),
        ):
            with self.subTest(source):
                self.assert_found(source, *lines)

    def test_what_rustdoc_does_not_run(self):
        for source in (
            f"// {FENCE}\n// x\n// {FENCE}\n",
            f"//// {FENCE}\n//// x\n//// {FENCE}\n",
            f"/* {FENCE}\nx\n{FENCE} */\n/*** {FENCE}\nx\n */\n",
            f'const S: &str = "\n/// {FENCE}\n/// x\n";\nconst R: &str = r#""\n/// {FENCE}\n"#;\n',
            "/// a\n///     continues the paragraph\nfn f() {}\n",
            "/// - a\n///\n///   more of a\n///\n///     still a\nfn f() {}\n",
            f"/// {FENCE}text\n///\n///     shown\n/// {FENCE}\nfn f() {{}}\n",
            f"/// - a\n/// {FENCE}text\n/// x\n/// {FENCE}\nfn f() {{}}\n",
            f"/// ````text\n/// {FENCE}\n/// ````\nfn f() {{}}\n",
            f"/// a {FENCE}b{FENCE} c\nfn f() {{}}\n",
            "#[doc(hidden)]\nfn f() { let doc = 1; }\n",
        ):
            with self.subTest(source):
                self.assert_found(source)

    def test_docs_outside_the_source_file(self):
        self.write("a/README.md", f"# A\n\n{FENCE}\nx\n{FENCE}\n")
        self.assert_found('#![doc = include_str!("../README.md")]\n', 3, file="a/src/../README.md")
        self.write("shared/part.rs", outer(FENCE, "x", FENCE))
        self.assert_found('#[path = "../../shared/part.rs"]\nmod part;\n', 1, file="shared/part.rs")
        self.write("a/build.rs", "tonic_prost_build::configure().compile_protos()")
        self.write("proto/x.proto", f"// {FENCE}\n// x\n// {FENCE}\n// {FENCE}rust\n// x\n// {FENCE}\n")
        self.assert_found("", 4, file="proto/x.proto")

    def test_docs_that_cannot_be_read_fail(self):
        self.assert_found('#[doc = concat!("a", "b")]\nfn f() {}\n', 1)
        self.write("a/src/lib.rs", '#![doc = include_str!("missing.md")]\n')
        code, _, err = self.run_main()
        self.assertEqual(code, 2)
        self.assertIn("missing.md", err)

    def test_only_library_sources_of_crates_without_doc_tests_count(self):
        block = outer(FENCE, "x", FENCE)
        for name in ("tests/t.rs", "examples/e.rs", "src/bin/b.rs", "src/main.rs", "build.rs"):
            self.write(f"a/{name}", block)
        self.assert_found("")
        self.write("a/src/deep/module.rs", block)
        self.assert_found("", 1, file="a/src/deep/module.rs")
        for setting in ("doctest = true", ""):
            self.manifest(setting)
            code, out, _ = self.run_main("--packages")
            self.assertEqual((code, out), (0, "crate-a\n"))
        self.manifest('doctest = "no"')
        self.assertEqual(self.run_main()[0], 2)


if __name__ == "__main__":
    unittest.main()
