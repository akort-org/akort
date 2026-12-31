use std::path::PathBuf;
use std::sync::Arc;

use akort_client::shadow::atlas::{AGENT_MAP_VIEW, ENV_LOCAL, PROJECT_ATLAS};
use akort_gpui::session::DesktopSession;
use akort_gpui::v1 as wire_v1;
use akort_gpui::views::agent_chat::{links, rich_text};
use akort_ui_session::test_support::shadow_session;
use gpui::TestAppContext;

use super::TempDir;
use super::host::{drain_async, intercepted_session};

#[test]
fn rich_markdown_blocks_and_syntax_highlighting_are_multibyte_safe() {
    let text = "Hello `world` at src/lib.rs:12.\n\n```rust\nfn main() {}\n```\n\n```diff\n@@ -1 +1 @@\n-old\n+new\n```\n\n| Name | Count | Note |\n| :--- | :---: | ---: |\n| a | 1 | x |\n\n```mermaid\ngraph TD\nA[Start] -->|go| B(End)\n```\n\n```html\n<p>Hi</p>\n```\n\n```svg\n<svg width=\"10\" height=\"10\"><rect /></svg>\n```";
    let blocks = rich_text::parse_rich_blocks(text);
    assert_eq!(blocks.len(), 7);
    let rich_text::RichBlock::Paragraph(paragraph) = &blocks[0] else {
        panic!("expected paragraph");
    };
    assert!(paragraph.contains("world"));
    let rich_text::RichBlock::CodeBlock { language, code } = &blocks[1] else {
        panic!("expected code block");
    };
    assert_eq!(language.as_deref(), Some("rust"));
    assert_eq!(code, "fn main() {}");
    let rich_text::RichBlock::DiffBlock { lines } = &blocks[2] else {
        panic!("expected diff block");
    };
    assert!(
        lines
            .iter()
            .any(|line| line.kind == rich_text::DiffLineKind::Addition)
    );
    assert!(
        lines
            .iter()
            .any(|line| line.kind == rich_text::DiffLineKind::Deletion)
    );
    let rich_text::RichBlock::TableBlock {
        headers,
        alignments,
        rows,
    } = &blocks[3]
    else {
        panic!("expected table block");
    };
    assert_eq!(headers.len(), 3);
    assert_eq!(
        alignments,
        &vec![
            rich_text::TableAlign::Left,
            rich_text::TableAlign::Center,
            rich_text::TableAlign::Right
        ]
    );
    assert_eq!(rows.len(), 1);
    assert!(matches!(
        blocks[4],
        rich_text::RichBlock::MermaidBlock { .. }
    ));
    assert!(matches!(
        blocks[5],
        rich_text::RichBlock::InertHtmlBlock { .. }
    ));
    assert!(matches!(
        blocks[6],
        rich_text::RichBlock::InertSvgBlock { .. }
    ));

    let standalone_svg =
        rich_text::parse_rich_blocks("<svg width=\"4\" height=\"4\"><rect /></svg>");
    assert!(matches!(
        standalone_svg.first(),
        Some(rich_text::RichBlock::InertSvgBlock { .. })
    ));

    let samples = [
        (Some("rust"), "let s = \"héllo 🚀\"; // ok"),
        (Some("python"), "def café(): return '🚀' # ok"),
        (Some("json"), "{\"clé\": \"🚀\", \"n\": 12}"),
        (Some("sql"), "SELECT 'héllo 🚀' FROM t -- ok"),
        (Some("css"), ".café::after { content: \"🚀\"; }"),
        (None, "plain 🚀 text"),
    ];
    for (language, line) in samples {
        let tokens = rich_text::highlight_code_line(language, line);
        for (range, _) in &tokens {
            assert!(range.start <= range.end);
            assert!(range.end <= line.len());
            assert!(line.is_char_boundary(range.start));
            assert!(line.is_char_boundary(range.end));
        }
    }
    let rust_tokens = rich_text::highlight_code_line(Some("rust"), "let s = \"héllo 🚀\"; // ok");
    assert!(
        rust_tokens
            .iter()
            .any(|(_, kind)| *kind == rich_text::SyntaxTokenKind::Keyword)
    );
    assert!(
        rust_tokens
            .iter()
            .any(|(_, kind)| *kind == rich_text::SyntaxTokenKind::String)
    );
    assert!(
        rust_tokens
            .iter()
            .any(|(_, kind)| *kind == rich_text::SyntaxTokenKind::Comment)
    );
}

#[test]
fn workspace_file_line_links_resolve_and_reject_escapes() {
    let root = PathBuf::from("/workspace/project");

    let single =
        links::resolve_workspace_file_link(&root, "crates/akort-gpui/src/views/coordinator.rs:179")
            .expect("single line link");
    assert_eq!(
        single.relative_path,
        "crates/akort-gpui/src/views/coordinator.rs"
    );
    assert_eq!(
        single.resolved_path,
        root.join(single.relative_path.as_str())
    );
    assert_eq!(
        (single.line, single.end_line, single.column),
        (Some(179), None, None)
    );

    let range = links::resolve_workspace_file_link(
        &root,
        "crates/akort-gpui/src/views/coordinator.rs:179-192",
    )
    .expect("range link");
    assert_eq!((range.line, range.end_line), (Some(179), Some(192)));

    let column = links::resolve_workspace_file_link(
        &root,
        "crates/akort-gpui/src/views/coordinator.rs:179:4",
    )
    .expect("column link");
    assert_eq!(
        (column.line, column.column, column.end_line),
        (Some(179), Some(4), None)
    );

    let hash = links::resolve_workspace_file_link(
        &root,
        "crates/akort-gpui/src/views/coordinator.rs#L179-L192",
    )
    .expect("hash range link");
    assert_eq!((hash.line, hash.end_line), (Some(179), Some(192)));

    assert_eq!(
        links::resolve_workspace_file_link(&root, "../../etc/passwd:1"),
        Err(links::LinkError::TraversalOutsideWorkspace)
    );
    assert_eq!(
        links::resolve_workspace_file_link(&root, "/etc/passwd:1"),
        Err(links::LinkError::AbsoluteOutsideWorkspace)
    );
    for (raw, scheme) in [
        ("file:///etc/passwd:1", "file:"),
        ("https://example.com:443", "https:"),
        ("javascript:alert(1)", "javascript:"),
        ("akort://open", "akort:"),
    ] {
        assert_eq!(
            links::resolve_workspace_file_link(&root, raw),
            Err(links::LinkError::DisallowedScheme(scheme.to_owned()))
        );
    }

    let tokens: Vec<String> = links::extract_file_line_tokens(
        "Patched crates/akort-gpui/src/views/coordinator.rs:179 and README.md#L3-L9 via https://example.com/a.rs:1",
    )
    .into_iter()
    .map(|(_, token)| token)
    .collect();
    assert_eq!(
        tokens,
        vec![
            "crates/akort-gpui/src/views/coordinator.rs:179".to_owned(),
            "README.md#L3-L9".to_owned(),
        ]
    );
}

#[cfg(unix)]
#[test]
fn workspace_file_links_deny_symlink_escape() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new("symlink");
    let workspace = temp.path().join("ws");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(workspace.join("src")).expect("workspace dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    std::fs::write(workspace.join("src/ok.rs"), "fn main() {}").expect("write ok");
    std::fs::write(outside.join("secret.rs"), "secret").expect("write secret");
    symlink(&outside, workspace.join("escape")).expect("create symlink");

    let ok = links::resolve_workspace_file_link(&workspace, "src/ok.rs:1").expect("inside ok");
    assert_eq!(ok.resolved_path, workspace.join("src/ok.rs"));
    assert_eq!(
        links::resolve_workspace_file_link(&workspace, "escape/secret.rs:1"),
        Err(links::LinkError::SymlinkEscape)
    );
}

#[test]
fn rich_text_multibyte_line_starts_never_panic() {
    for sample in [
        "Summary:\n日本語のテキスト",
        "——",
        "aПривет",
        "🚀 launch\n中文标题\n— dash",
        "🎉",
    ] {
        let blocks = rich_text::parse_rich_blocks(sample);
        assert!(!blocks.is_empty());
    }
}

#[gpui::test]
fn workspace_link_root_does_not_blindly_pick_first_plan_worktree_f894(cx: &mut TestAppContext) {
    let (.., session) = shadow_session(cx);
    session.update(cx, |s, _| {
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.plan_nodes).insert(
            "000-unrelated-lane".to_owned(),
            wire_v1::PlanNode {
                id: "000-unrelated-lane".to_owned(),
                owner: "agent-other-lane".to_owned(),
                worktree_ref: Some(wire_v1::Ref {
                    kind: "worktree".to_owned(),
                    id: "/tmp/unrelated-first-plan-worktree".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                ..Default::default()
            },
        );
        s.inline_agent = None;
        s.selected_agent_id = None;
    });

    let root = cx.read(|cx| links::workspace_root_for_session(session.read(cx), cx));
    assert_ne!(
        root,
        Some(PathBuf::from("/tmp/unrelated-first-plan-worktree")),
        "workspace_root_for_session must not blindly pick the first plan node's worktree"
    );
}

#[gpui::test]
fn workspace_link_root_resolves_active_mission_project_root_via_project_records_f894(
    cx: &mut TestAppContext,
) {
    let (rt, session, intercept, store) = intercepted_session(cx);
    intercept.set_projects(vec![wire_v1::Project {
        r#ref: Some(wire_v1::Ref {
            kind: "projects".to_owned(),
            id: PROJECT_ATLAS.to_owned(),
            revision: 2,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        name: "Active Repo".to_owned(),
        workspace_ref: Some(wire_v1::Ref {
            kind: "local_repo".to_owned(),
            id: "/tmp/active-project-root".to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        ..Default::default()
    }]);
    session.update(cx, DesktopSession::refresh_projects);
    drain_async(&rt, cx);

    session.update(cx, |s, _| {
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.plan_nodes).insert(
            "000-unrelated-lane".to_owned(),
            wire_v1::PlanNode {
                id: "000-unrelated-lane".to_owned(),
                owner: "agent-other-lane".to_owned(),
                worktree_ref: Some(wire_v1::Ref {
                    kind: "worktree".to_owned(),
                    id: "/tmp/unrelated-first-plan-worktree".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                ..Default::default()
            },
        );
    });

    let resolved = cx.read(|cx| links::workspace_root_for_session(session.read(cx), cx));
    assert_eq!(
        resolved,
        Some(PathBuf::from("/tmp/active-project-root")),
        "relative links must resolve against the active mission's project root"
    );

    // When active project has no absolute root, active agent's own plan node worktree is used (not another lane's).
    session.update(cx, |s, _| {
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.projects)
            .get_mut(PROJECT_ATLAS)
            .and_then(|project| project.workspace_ref.as_mut())
            .expect("the listed project has a workspace")
            .id = "atlas-workspace".to_owned();
        Arc::make_mut(&mut snap.plan_nodes).insert(
            "lane-active-agent".to_owned(),
            wire_v1::PlanNode {
                id: "lane-active-agent".to_owned(),
                owner: AGENT_MAP_VIEW.to_owned(),
                worktree_ref: Some(wire_v1::Ref {
                    kind: "worktree".to_owned(),
                    id: "/tmp/active-agent-worktree".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                ..Default::default()
            },
        );
        s.selected_agent_id = Some(AGENT_MAP_VIEW.to_owned());
    });
    let agent_root = cx.read(|cx| links::workspace_root_for_session(session.read(cx), cx));
    assert_eq!(
        agent_root,
        Some(PathBuf::from("/tmp/active-agent-worktree")),
        "when project root is absent, active agent's own worktree is preferred over unrelated first plan node"
    );
    store.close();
}
