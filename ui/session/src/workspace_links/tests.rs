use super::*;

fn root() -> PathBuf {
    PathBuf::from("/workspace/project")
}

#[test]
fn resolves_relative_and_absolute_paths_with_suffixes() {
    let link = resolve_workspace_file_link(&root(), "src/lib.rs:12").expect("valid link");
    assert_eq!(link.relative_path, "src/lib.rs");
    assert_eq!(link.resolved_path, root().join("src/lib.rs"));
    assert_eq!(
        (link.line, link.end_line, link.column),
        (Some(12), None, None)
    );

    let col = resolve_workspace_file_link(&root(), "src/lib.rs:12:7").expect("col link");
    assert_eq!(
        (col.line, col.column, col.end_line),
        (Some(12), Some(7), None)
    );

    let range = resolve_workspace_file_link(&root(), "src/lib.rs:12-18").expect("range link");
    assert_eq!((range.line, range.end_line), (Some(12), Some(18)));

    let hash = resolve_workspace_file_link(&root(), "src/lib.rs#L12-L18").expect("#L link");
    assert_eq!((hash.line, hash.end_line), (Some(12), Some(18)));

    let abs = resolve_workspace_file_link(&root(), "/workspace/project/src/main.rs:3")
        .expect("absolute inside workspace");
    assert_eq!(abs.relative_path, "src/main.rs");
    assert_eq!(abs.line, Some(3));

    let normalized = resolve_workspace_file_link(&root(), "./src/../src/api.rs:4")
        .expect("lexically normalized");
    assert_eq!(normalized.relative_path, "src/api.rs");
}

#[test]
fn rejects_empty_schemes_invalid_and_windows_paths() {
    assert_eq!(
        resolve_workspace_file_link(&root(), "  "),
        Err(LinkError::Empty)
    );
    assert_eq!(
        resolve_workspace_file_link(&root(), "src/lib.rs\0:1"),
        Err(LinkError::InvalidCharacters)
    );
    assert!(matches!(
        resolve_workspace_file_link(&root(), "https://example.com/a.rs:1"),
        Err(LinkError::DisallowedScheme(_))
    ));
    assert!(matches!(
        resolve_workspace_file_link(&root(), "file:///etc/passwd:1"),
        Err(LinkError::DisallowedScheme(_))
    ));
    assert!(matches!(
        resolve_workspace_file_link(&root(), "javascript:alert(1)"),
        Err(LinkError::DisallowedScheme(_))
    ));
    assert!(matches!(
        resolve_workspace_file_link(&root(), "C:\\repo\\a.rs:1"),
        Err(LinkError::DisallowedScheme(_))
    ));
    assert!(matches!(
        resolve_workspace_file_link(&root(), "\\\\server\\share\\a.rs:1"),
        Err(LinkError::DisallowedScheme(_))
    ));
}

#[test]
fn rejects_traversal_and_absolute_outside_workspace() {
    assert_eq!(
        resolve_workspace_file_link(&root(), "../outside.rs:1"),
        Err(LinkError::TraversalOutsideWorkspace)
    );
    assert_eq!(
        resolve_workspace_file_link(&root(), "src/../../outside.rs:1"),
        Err(LinkError::TraversalOutsideWorkspace)
    );
    assert_eq!(
        resolve_workspace_file_link(&root(), "/etc/passwd:1"),
        Err(LinkError::AbsoluteOutsideWorkspace)
    );
    assert_eq!(
        resolve_workspace_file_link(&root(), "/workspace/project/../other/a.rs:1"),
        Err(LinkError::AbsoluteOutsideWorkspace)
    );
}

#[test]
fn rejects_symlink_escape_when_root_exists() {
    let base = std::env::temp_dir().join(format!(
        "akort-link-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let workspace = base.join("ws");
    let outside = base.join("outside");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(workspace.join("src/ok.rs"), "fn main() {}").unwrap();
    std::fs::write(outside.join("secret.rs"), "secret").unwrap();
    std::os::unix::fs::symlink(&outside, workspace.join("escape")).unwrap();

    let ok = resolve_workspace_file_link(&workspace, "src/ok.rs:1").expect("inside ok");
    assert_eq!(ok.resolved_path, workspace.join("src/ok.rs"));
    let missing = resolve_workspace_file_link(&workspace, "src/new_file.rs:1")
        .expect("missing file under existing ancestor ok");
    assert_eq!(missing.relative_path, "src/new_file.rs");

    assert_eq!(
        resolve_workspace_file_link(&workspace, "escape/secret.rs:1"),
        Err(LinkError::SymlinkEscape)
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn extracts_file_line_tokens_and_skips_urls_and_times() {
    let text = "Patched src/map/renderer.rs:42 and crates/x/lib.rs:12:7 then README.md#L3-L9 at 10:23 view https://example.com/a.rs:1 (see src/a.rs:2).";
    let tokens: Vec<String> = extract_file_line_tokens(text)
        .into_iter()
        .map(|(_, token)| token)
        .collect();
    assert_eq!(
        tokens,
        vec![
            "src/map/renderer.rs:42",
            "crates/x/lib.rs:12:7",
            "README.md#L3-L9",
            "src/a.rs:2",
        ]
    );
    assert!(extract_file_line_tokens("meeting at 10:23").is_empty());
}

#[test]
fn link_error_display_is_non_empty() {
    for err in [
        LinkError::Empty,
        LinkError::DisallowedScheme("https".to_owned()),
        LinkError::InvalidCharacters,
        LinkError::AbsoluteOutsideWorkspace,
        LinkError::TraversalOutsideWorkspace,
        LinkError::SymlinkEscape,
    ] {
        assert!(!err.to_string().is_empty());
    }
}

#[test]
fn activation_history_is_bounded_and_lexical_validation_avoids_filesystem() {
    let nonexistent = PathBuf::from("/nonexistent/akort/workspace");
    let lexical =
        validate_workspace_file_link_lexical(&nonexistent, "src/lib.rs:4").expect("lexical");
    assert_eq!(lexical.relative_path, "src/lib.rs");
    assert_eq!(lexical.resolved_path, nonexistent.join("src/lib.rs"));
    assert_eq!(
        validate_workspace_file_link_lexical(&nonexistent, "../outside.rs:1"),
        Err(LinkError::TraversalOutsideWorkspace)
    );
}

#[gpui::test]
fn workspace_root_state_override_and_activation(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        set_workspace_root_for_test(Some(PathBuf::from("/tmp/ws")), cx);
        assert_eq!(workspace_root(cx), PathBuf::from("/tmp/ws"));
        let link = resolve_workspace_file_link(&PathBuf::from("/tmp/ws"), "a.rs:2").unwrap();
        activate_workspace_link(link.clone(), cx);
        let state = cx.try_global::<FileLinkState>().expect("state created");
        assert_eq!(state.last_activated.as_ref(), Some(&link));
        assert_eq!(state.activation_history.len(), 1);
        for i in 0..(MAX_LINK_HISTORY + 8) {
            let link =
                resolve_workspace_file_link(&PathBuf::from("/tmp/ws"), &format!("a{i}.rs:2"))
                    .unwrap();
            activate_workspace_link(link, cx);
        }
        let state = cx.try_global::<FileLinkState>().expect("state created");
        assert_eq!(state.activation_history.len(), MAX_LINK_HISTORY);
        set_workspace_root_for_test(None, cx);
        assert_ne!(workspace_root(cx), PathBuf::from("/tmp/ws"));
    });
}

#[test]
fn extracts_absolute_in_workspace_design_tokens_and_rejects_outside_paths() {
    let ws = root();
    let text = "Inspect /workspace/project/design/hero.akdesign and /workspace/project/design/modal.akdesign:12 (not /etc/outside.akdesign or /workspace/project2/sneaky.akdesign or /workspace/project/../other/x.akdesign).";
    let tokens: Vec<String> = extract_design_file_tokens_for_root(text, Some(&ws))
        .into_iter()
        .map(|(_, tok)| tok)
        .collect();
    assert_eq!(
        tokens,
        vec![
            "/workspace/project/design/hero.akdesign",
            "/workspace/project/design/modal.akdesign:12",
        ]
    );
    let normalized: Vec<String> = tokens
        .iter()
        .filter_map(|tok| normalize_design_rel_path_for_root(Some(&ws), tok))
        .collect();
    assert_eq!(
        normalized,
        vec!["design/hero.akdesign", "design/modal.akdesign"]
    );
    assert!(extract_design_file_tokens(text).is_empty());
    assert_eq!(
        normalize_design_rel_path_for_root(Some(&ws), "/etc/outside.akdesign"),
        None
    );
}
