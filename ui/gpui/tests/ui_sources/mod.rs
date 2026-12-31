//! Source files of every UI crate, for tests that ban a text in all of them.

use std::path::{Path, PathBuf};

mod tokens;

use tokens::{match_delim, strip_cfg_test, tokenize_rust};

/// Folders of `ui/` whose crate holds more than its `lib.rs`; each crate cut from this one adds its own.
const CRATES_WITH_CODE: [&str; 10] = [
    "chat",
    "design",
    "docs",
    "gpui",
    "kit",
    "onboarding",
    "plan",
    "session",
    "settings",
    "work",
];

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read source dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

/// Reads every `ui/*/src`, and fails when the crates found there are not the expected ones.
pub fn ui_sources() -> Vec<PathBuf> {
    let ui = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    let mut with_code = Vec::new();
    for entry in std::fs::read_dir(&ui).expect("read ui folder") {
        let entry = entry.expect("dir entry");
        let src = entry.path().join("src");
        if !src.is_dir() {
            continue;
        }
        let before = files.len();
        collect_rs_files(&src, &mut files);
        if files[before..]
            .iter()
            .any(|file| *file != src.join("lib.rs"))
        {
            with_code.push(entry.file_name().into_string().expect("folder name"));
        }
    }
    with_code.sort();
    assert_eq!(with_code, CRATES_WITH_CODE, "UI crates that hold code");
    files
}

/// A production source file without comments and test-only items.
pub struct Module {
    pub path: PathBuf,
    tokens: Vec<String>,
}

impl Module {
    fn parse(path: PathBuf, source: &str) -> Self {
        let code = strip_cfg_test(&tokenize_rust(source));
        let has = |tokens: &[&str]| code.windows(tokens.len()).any(|t| t == tokens);
        for (tokens, name) in [
            (["#", "[", "path"].as_slice(), "#[path]"),
            (["include", "!"].as_slice(), "include!"),
        ] {
            assert!(
                !has(tokens),
                "{}: a production module with {name} is not followed",
                path.display()
            );
        }
        let tokens = code.into_iter().map(str::to_owned).collect();
        Self { path, tokens }
    }

    pub fn code(&self) -> String {
        self.tokens.concat()
    }

    /// Whether the code names `parent::child`, also as `parent::{child, …}`.
    pub fn names(&self, parent: &str, child: &str) -> bool {
        let tokens: Vec<&str> = self.tokens.iter().map(String::as_str).collect();
        let starts = tokens.windows(3).enumerate();
        let starts = starts.filter(|(_, t)| *t == [parent, ":", ":"]);
        let mut after = starts.map(|(at, _)| at + 3).filter(|at| *at < tokens.len());
        after.any(|at| {
            if tokens[at] != "{" {
                return tokens[at] == child;
            }
            let group = &tokens[at..match_delim(&tokens, at, "{", "}")];
            (1..group.len()).any(|i| {
                let depth = group[..i].iter().fold(0, |depth, t| match *t {
                    "{" => depth + 1,
                    "}" => depth - 1,
                    _ => depth,
                });
                depth == 1 && group[i] == child && matches!(group[i - 1], "{" | ",")
            })
        })
    }

    fn declared(&self) -> impl Iterator<Item = PathBuf> + '_ {
        let declared = self.tokens.windows(3);
        let declared = declared.filter(|t| t[0] == "mod" && t[2] == ";");
        declared.map(|t| module_file(&self.path, &t[1]))
    }
}

/// `root` and each module it declares outside `#[cfg(test)]`.
pub fn production_code(root: &Path) -> Vec<Module> {
    let mut open = vec![root.to_path_buf()];
    let mut read = Vec::new();
    while let Some(path) = open.pop() {
        let source = std::fs::read_to_string(&path).expect("read module");
        let module = Module::parse(path, &source);
        open.extend(module.declared());
        read.push(module);
    }
    read
}

/// The file of `mod name;` as declared in `parent`.
fn module_file(parent: &Path, name: &str) -> PathBuf {
    let dir = if parent.ends_with("mod.rs") {
        parent.with_file_name("")
    } else {
        parent.with_extension("")
    };
    let files = [
        dir.join(format!("{name}.rs")),
        dir.join(name).join("mod.rs"),
    ];
    let found = files.into_iter().find(|file| file.is_file());
    found.unwrap_or_else(|| panic!("{}: no file for `mod {name};`", parent.display()))
}

fn parsed(source: &str) -> Module {
    Module::parse(PathBuf::from("sample.rs"), source)
}

#[test]
#[should_panic(expected = "sample.rs: a production module with include! is not followed")]
fn an_included_file_stops_the_scan() {
    parsed("mod a { include!(\"fixtures.rs\"); }");
}

#[test]
fn other_macros_and_test_only_includes_do_not_stop_the_scan() {
    parsed("const A: &str = include_str!(\"a.txt\"); #[cfg(test)] mod t { include!(\"t.rs\"); }");
}

#[test]
fn a_module_is_found_in_every_form_of_its_path() {
    for source in [
        "use akort_client::shadow::atlas::AGENT;",
        "use akort_client::shadow::{atlas};",
        "use akort_client::{v1, shadow::{ScenarioInput, atlas as demo}};",
        "use akort_client::shadow::{faults::{A, B}, atlas::{AGENT}};",
        "fn f() { shadow::atlas::epoch_time(); }",
    ] {
        assert!(parsed(source).names("shadow", "atlas"), "{source}");
    }
    for source in [
        "use akort_client::shadow::{ScenarioInput};",
        "use akort_client::shadow::{other::atlas, atlas_map};",
        "use akort_client::shadow; // shadow::atlas",
    ] {
        assert!(!parsed(source).names("shadow", "atlas"), "{source}");
    }
}
