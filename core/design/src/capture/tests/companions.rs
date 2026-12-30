use super::*;

#[test]
fn companions_share_the_project_root_of_the_entry() {
    let fs = project();
    fs.write("design/old.fig", b"fig");
    fs.write("design/shot.png", b"png");
    for compare in ["design/old.fig", "design/shot.png", PAGE] {
        let with = Companions {
            theme: Some("design/themes/dark.akd"),
            compare: Some(compare),
        };
        let captured = capture(&fs, PAGE, with).unwrap();
        assert_eq!(captured.theme.as_deref(), Some("themes/dark.akd"));
        assert_eq!(captured.compare.as_deref(), compare.strip_prefix("design/"));
        for path in [&captured.theme, &captured.compare].into_iter().flatten() {
            assert!(captured.bundle.files().contains_key(path), "{path}");
        }
        let twin = "design/themes/dark.akdesign";
        assert_eq!(captured.witness.probes[twin], ProbedKind::Absent);
        captured.witness.verify(&fs).unwrap();
    }
}

#[test]
fn a_companion_of_another_project_is_refused_with_both_roots() {
    let fs = project();
    fs.write("loose.akd", b"");
    fs.write("design/themes/near/akdesign.toml", b"");
    fs.write("design/themes/near/dark.akd", b"");
    for (path, root) in [
        ("other/pages/home.akd", "\"other\""),
        ("loose.akd", "\".\""),
        ("design/themes/near/dark.akd", "\"design/themes/near\""),
    ] {
        for with in [theme(path), compare(path)] {
            let error = capture(&fs, PAGE, with).unwrap_err();
            assert_eq!(error.code(), "INVALID_PARAMS");
            let text = error.to_string();
            assert!(text.contains(root) && text.contains("\"design\""), "{text}");
        }
    }
}

#[test]
fn a_theme_with_a_twin_is_refused() {
    let fs = project();
    fs.write("design/themes/dark.akdesign", b"");
    let with = theme("design/themes/dark.akd");
    let error = capture(&fs, PAGE, with).unwrap_err();
    assert_eq!(error.code(), "VALIDATION_ERROR");
    assert!(error.to_string().contains("name the same source"));
    fs.remove("design/themes/dark.akd");
    assert_eq!(capture(&fs, PAGE, with).unwrap_err().code(), "NOT_FOUND");
}

#[test]
fn a_fig_above_the_container_limit_of_the_manifest_is_refused() {
    let fs = project();
    let manifest = b"name = \"demo\"\n\n[limits]\nmax_fig_container_bytes = 3\n";
    fs.write("design/akdesign.toml", manifest);
    fs.write("design/old.fig", b"fig");
    capture(&fs, PAGE, compare("design/old.fig")).unwrap();
    fs.write("design/old.fig", b"fig!");
    for (entry, with) in [
        (PAGE, compare("design/old.fig")),
        ("design/old.fig", compare(PAGE)),
    ] {
        let error = capture(&fs, entry, with).unwrap_err();
        assert_eq!(error.code(), "LIMIT_EXCEEDED");
        let text = error.to_string();
        assert!(text.contains("MAX_FIG_CONTAINER_BYTES"), "{text}");
    }
}
