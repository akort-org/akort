// SPDX-License-Identifier: AGPL-3.0-only
use akort_design::ErrorCode;
use akort_design::ir::{McpContentBlock, McpStructuredContent, VariableValue};

use super::*;

mod service;

const PAGE: &str = "design/pages/home.akd";

const HOME: &str = "use \"tokens/base.akd\" as tok\n\
    artboard \"Board\" id=\"board\" w=40 h=30 layout=none fill=$tok.bg {\n\
    rect \"Rectangle 1\" id=\"probe\" x=6 y=4 w=12 h=10 fill=#ff0000\n}\n";
const WHITE: &str = "tokens \"Base\" modes=[light] {\n  color bg = #ffffff\n}\n";
const DARK: &str = "tokens \"Base\" modes=[light] {\n  color bg = #112233\n}\n";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let name = format!("akort-design-mcp-{}", uuid::Uuid::now_v7());
        let path = std::env::temp_dir().canonicalize().unwrap().join(name);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, path: &str, data: impl AsRef<[u8]>) {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }

    /// Every path below the folder, with the content of the files.
    fn snapshot(&self) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        let mut found = BTreeMap::new();
        let mut folders = vec![self.0.clone()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                let content = path.is_file().then(|| std::fs::read(&path).unwrap());
                if content.is_none() {
                    folders.push(path.clone());
                }
                found.insert(path, content);
            }
        }
        found
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A workspace with a design project in `design`, and a service with a scratch folder of its own.
struct Rig {
    workspace: TempDir,
    scratch: TempDir,
    service: WorkspaceDesignService,
}

impl Rig {
    fn new() -> Self {
        let (workspace, scratch) = (TempDir::new(), TempDir::new());
        workspace.write("design/akdesign.toml", "name = \"demo\"\n");
        workspace.write(PAGE, HOME);
        workspace.write("design/pages/old.akd", HOME.replace("#ff0000", "#00ff00"));
        workspace.write("design/tokens/base.akd", WHITE);
        workspace.write("design/themes/dark.akd", DARK);
        let service = WorkspaceDesignService {
            root: workspace.0.clone(),
            scratch: scratch.0.clone(),
        };
        Self {
            workspace,
            scratch,
            service,
        }
    }
}

fn dark(path: &str) -> ThemeOverlay {
    ThemeOverlay {
        theme_file: Some(path.to_owned()),
        ..ThemeOverlay::default()
    }
}

fn lint() -> VerifyDesignParams {
    VerifyDesignParams::Lint {
        node_id: None,
        preset: None,
        theme_mode: None,
        all_modes: false,
        all_viewports: false,
        max_matrix: None,
    }
}

fn diff_design(base: &str) -> VerifyDesignParams {
    VerifyDesignParams::DiffDesign {
        base: base.to_owned(),
        node_id: None,
        visual: false,
        threshold: None,
        ignore_aa: true,
    }
}

fn diff_pixels(target: &str) -> VerifyDesignParams {
    VerifyDesignParams::DiffPixels {
        target: target.to_owned(),
        node_id: None,
        scale: None,
        threshold: None,
        ignore_aa: true,
        include_diff_image: false,
    }
}

fn text(answer: &McpToolResult) -> &str {
    match answer.content().first() {
        Some(McpContentBlock::Text { text }) => text,
        other => panic!("expected a text first, got {other:?}"),
    }
}

/// The code and message of a failed call.
fn refusal(answer: DesignResult<McpToolResult>) -> (ErrorCode, String) {
    let answer = answer.unwrap();
    assert!(answer.is_error(), "{answer:?}");
    match answer.structured_content() {
        McpStructuredContent::Error(envelope) => {
            (envelope.error.code, envelope.error.message.clone())
        }
        other => panic!("expected an error, got {other:?}"),
    }
}

fn arguments(args: &[&str]) -> Result<PathBuf, String> {
    parse_root(args.iter().map(OsString::from))
}

#[test]
fn the_command_takes_exactly_one_absolute_root() {
    assert_eq!(arguments(&["--root", "/ws"]), Ok(PathBuf::from("/ws")));
    let cases: [(&[&str], &str); 7] = [
        (&[], "is missing"),
        (&["--root"], "needs a folder"),
        (&["--root", "ws"], "not an absolute path"),
        (&["--root", ""], "not an absolute path"),
        (&["--root", "/a", "--root", "/b"], "given twice"),
        (&["--root", "/a", "--listen"], "unknown argument"),
        (&["/a"], "unknown argument"),
    ];
    for (args, reason) in cases {
        let message = arguments(args).unwrap_err();
        assert!(message.contains(reason), "{args:?}: {message}");
    }
}

#[test]
fn a_workspace_that_holds_the_temp_folder_or_is_a_link_is_refused_at_start() {
    let temp = std::env::temp_dir().canonicalize().unwrap();
    let error = WorkspaceDesignService::open(&temp).err().unwrap();
    assert_eq!(error.code(), "INVALID_PARAMS");
    assert!(
        error.to_string().contains("inside the workspace"),
        "{error}"
    );

    let folder = TempDir::new();
    folder.write("real/a.txt", "");
    std::os::unix::fs::symlink(folder.0.join("real"), folder.0.join("link")).unwrap();
    let open = |name: &str| WorkspaceDesignService::open(&folder.0.join(name));
    assert_eq!(open("link").err().unwrap().code(), "PATH_OUTSIDE_ROOT");
    assert_eq!(open("gone").err().unwrap().code(), "NOT_FOUND");
    open("real").unwrap();
}

#[test]
fn a_panic_fails_the_call_and_not_the_server() {
    let failed = on_design_thread(|| -> Result<(), Failure> { panic!("staged for the test") });
    let error = failed.unwrap_err().into_error();
    assert_eq!(error.code(), ErrorCode::InternalError);
    assert_eq!(on_design_thread(|| Ok(7)).unwrap(), 7);
}

#[test]
fn a_failure_keeps_its_text_when_it_turns_into_an_error() {
    for error in [
        DesignError::InvalidParams("a".to_owned()),
        DesignError::NotFound("a".to_owned()),
        DesignError::UnsupportedFeature("a".to_owned()),
        DesignError::Validation("a".to_owned()),
        DesignError::Link("a".to_owned()),
        DesignError::Codec("a".to_owned()),
        DesignError::Layout("a".to_owned()),
        DesignError::Merge("a".to_owned()),
        DesignError::Io(std::io::Error::other("a")),
        DesignError::Internal("a".to_owned()),
    ] {
        let (code, message) = (error.code(), error.to_string());
        let kept = Failure::from(error).into_error();
        assert_eq!((kept.code(), kept.to_string()), (code, message));
    }
    let limit = DesignError::LimitExceeded {
        limit: "MAX_NODES",
        actual: 2,
        max: 1,
    };
    let message = limit.to_string();
    let kept = Failure::from(limit).into_error().to_string();
    assert!(
        kept.contains(&format!("LIMIT_EXCEEDED: {message}")),
        "{kept}"
    );
}

/// The stage must have cleaned up, and the workspace must look as before.
fn assert_untouched(rig: &Rig, before: &BTreeMap<PathBuf, Option<Vec<u8>>>) {
    assert_eq!(rig.scratch.snapshot(), BTreeMap::new());
    assert!(rig.workspace.snapshot() == *before, "the workspace changed");
}

fn value_of_bg(answer: &McpToolResult) -> &VariableValue {
    match answer.structured_content() {
        McpStructuredContent::VariableDefs(defs) => &defs.values["Base.bg"],
        other => panic!("expected variables, got {other:?}"),
    }
}
