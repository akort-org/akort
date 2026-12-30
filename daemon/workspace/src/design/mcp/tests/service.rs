// SPDX-License-Identifier: AGPL-3.0-only
use akort_design::ir::{LintIssue, McpOverlapAnalysis, McpVerifyLintContent};

use super::*;

#[test]
fn answers_name_files_as_the_workspace_does() {
    let rig = Rig::new();
    let before = rig.workspace.snapshot();

    let metadata = rig.service.get_metadata(PAGE, None, None).unwrap();
    let McpStructuredContent::Metadata(content) = metadata.structured_content() else {
        panic!("{metadata:?}");
    };
    assert_eq!(content.file, PAGE);
    assert_eq!(text(&metadata), content.xml);
    assert!(content.xml.contains("probe"));

    let linted = rig.service.verify_design(PAGE, &lint()).unwrap();
    let McpStructuredContent::VerifyLint(content) = linted.structured_content() else {
        panic!("{linted:?}");
    };
    assert_eq!(content.file, PAGE);
    let issue = content
        .issues
        .iter()
        .find(|issue| issue.node_id.as_deref() == Some("probe"));
    assert_eq!(issue.unwrap().file.as_deref(), Some(PAGE));
    assert!(text(&linted).starts_with(&format!("Lint `{PAGE}`")));

    let base = "design/pages/old.akd";
    let diff = rig.service.verify_design(PAGE, &diff_design(base)).unwrap();
    let McpStructuredContent::VerifyDiffDesign(content) = diff.structured_content() else {
        panic!("{diff:?}");
    };
    assert_eq!((&*content.base, &*content.head), (base, PAGE));
    assert_eq!(content.semantic.changes.len(), 1);
    assert!(text(&diff).starts_with(&format!("Design diff `{base}` -> `{PAGE}`")));

    assert_untouched(&rig, &before);
}

#[test]
fn a_screenshot_and_a_pixel_diff_against_a_picture_of_the_project() {
    let rig = Rig::new();
    let before = rig.workspace.snapshot();
    let look = BlurLook::default();
    let shot = rig
        .service
        .get_screenshot(PAGE, None, None, None, None, None, look)
        .unwrap();
    let McpStructuredContent::Screenshot(content) = shot.structured_content() else {
        panic!("{shot:?}");
    };
    assert_eq!(
        (&*content.file, content.width, content.height),
        (PAGE, 40, 30)
    );
    assert!(text(&shot).starts_with(&format!("Screenshot of `{PAGE}`")));
    assert!(matches!(shot.content()[1], McpContentBlock::Image { .. }));
    assert_untouched(&rig, &before);

    // The picture comes from the staged engine, so that the diff must find no change.
    let captured = capture(
        &RootedFs::open(&rig.workspace.0).unwrap(),
        PAGE,
        Companions::default(),
    )
    .unwrap();
    let png = on_design_thread(|| {
        let stage = DesignStage::open(&captured.bundle, StageMode::Raw, &rig.scratch.0)?;
        Ok(stage.render(None, 1.0, None)?.output.png_bytes)
    })
    .unwrap();
    rig.workspace.write("design/shots/home.png", png);
    let before = rig.workspace.snapshot();
    let target = "design/shots/home.png";
    let diff = rig
        .service
        .verify_design(PAGE, &diff_pixels(target))
        .unwrap();
    let McpStructuredContent::VerifyDiffPixels(content) = diff.structured_content() else {
        panic!("{diff:?}");
    };
    assert_eq!((&*content.file, &*content.target), (PAGE, target));
    assert_eq!(content.total_pixels, 1200);
    assert_eq!(content.changed_pixels, 0);
    assert_untouched(&rig, &before);
}

#[test]
fn only_paths_are_renamed_and_not_node_ids_that_look_like_one() {
    let rig = Rig::new();
    let workspace = RootedFs::open(&rig.workspace.0).unwrap();
    let captured = capture(&workspace, PAGE, Companions::default()).unwrap();
    let project = StagedProject::new(PAGE, captured, Vec::new()).unwrap();
    let staged = "pages/home.akd";
    let issue = LintIssue {
        node_id: Some(staged.to_owned()),
        file: Some(staged.to_owned()),
        message: format!("Node `{staged}`"),
        ..LintIssue::default()
    };
    let content = McpVerifyLintContent {
        mode: "lint".to_owned(),
        file: staged.to_owned(),
        node_id: Some(staged.to_owned()),
        passed: false,
        error_count: 1,
        warning_count: 0,
        info_count: 0,
        issues: vec![issue],
        overlaps: McpOverlapAnalysis::default(),
    };
    for (summary, expected) in [
        (
            format!("Lint `{staged}`: `{staged}`"),
            format!("Lint `{PAGE}`: `{staged}`"),
        ),
        (format!("New `{staged}`"), format!("New `{staged}`")),
    ] {
        let answer = McpToolResult::ok(summary, McpStructuredContent::VerifyLint(content.clone()));
        let answer = project.in_workspace(answer).unwrap();
        assert_eq!(text(&answer), expected);
        let McpStructuredContent::VerifyLint(lint) = answer.structured_content() else {
            panic!("{answer:?}");
        };
        assert_eq!((&*lint.file, lint.node_id.as_deref()), (PAGE, Some(staged)));
        let issue = &lint.issues[0];
        assert_eq!(issue.file.as_deref(), Some(PAGE));
        assert_eq!(issue.node_id.as_deref(), Some(staged));
        assert_eq!(issue.message, format!("Node `{staged}`"));
    }
}

#[test]
fn a_file_name_with_a_backtick_is_renamed() {
    let rig = Rig::new();
    let page = "design/pages/a`b.akd";
    rig.workspace.write(page, HOME);
    let diff = rig.service.verify_design(page, &diff_design(PAGE)).unwrap();
    let head = format!("Design diff `{PAGE}` -> `{page}`: ");
    assert!(text(&diff).starts_with(&head), "{diff:?}");
}

#[test]
fn a_theme_of_the_project_changes_the_variables() {
    let rig = Rig::new();
    let variables = |overlay: Option<&ThemeOverlay>| {
        rig.service
            .get_variable_defs(PAGE, None, overlay, None)
            .unwrap()
    };
    let (plain, themed) = (
        variables(None),
        variables(Some(&dark("design/themes/dark.akd"))),
    );
    assert!(!plain.is_error() && !themed.is_error(), "{themed:?}");
    assert_ne!(value_of_bg(&plain), value_of_bg(&themed));
}

#[test]
fn companions_of_another_project_are_refused_with_both_roots() {
    let rig = Rig::new();
    rig.workspace.write("loose.akd", DARK);
    rig.workspace.write("loose.png", "png");
    rig.workspace
        .write("other/akdesign.toml", "name = \"other\"\n");
    rig.workspace.write("other/page.akd", DARK);
    for (path, root) in [("other/page.akd", "\"other\""), ("loose.akd", "\".\"")] {
        let themed = rig
            .service
            .get_variable_defs(PAGE, None, Some(&dark(path)), None);
        let compared = rig.service.verify_design(PAGE, &diff_design(path));
        for answer in [themed, compared] {
            let (code, message) = refusal(answer);
            assert_eq!(code, ErrorCode::InvalidParams);
            assert!(
                message.contains(root) && message.contains("\"design\""),
                "{message}"
            );
        }
    }
    let (code, message) = refusal(rig.service.verify_design(PAGE, &diff_pixels("loose.png")));
    assert_eq!(code, ErrorCode::InvalidParams);
    assert!(message.contains("\"design\"") && message.contains("\".\""));
}

#[test]
fn a_theme_with_a_twin_is_refused_with_the_message_of_the_crate() {
    let rig = Rig::new();
    rig.workspace.write("design/themes/dark.akdesign", DARK);
    let overlay = dark("design/themes/dark.akd");
    let (code, message) = refusal(
        rig.service
            .get_variable_defs(PAGE, None, Some(&overlay), None),
    );
    assert_eq!(code, ErrorCode::ValidationError);
    assert!(
        message.contains(
            "`themes/dark.akd` and `themes/dark.akdesign` name the same source; keep only one of them"
        ),
        "{message}"
    );
}

#[test]
fn failures_keep_their_code_and_say_what_paths_are_relative_to() {
    let rig = Rig::new();
    rig.workspace
        .write("design/pages/broken.akd", "artboard \"X\" {{{");
    let broken = "design/pages/broken.akd";
    let (code, message) = refusal(rig.service.get_metadata(broken, None, None));
    assert_eq!(code, ErrorCode::ParseError);
    assert!(message.contains("nearest akdesign.toml"), "{message}");

    let (code, message) = refusal(rig.service.get_metadata(PAGE, Some("nope"), None));
    assert_eq!(code, ErrorCode::NotFound);
    assert!(message.contains("nope") && message.contains("project `design`"));

    let error = rig.service.get_code_connect_map(broken, None).unwrap_err();
    assert!(
        error.to_string().contains("PARSE_ERROR: parse error: "),
        "{error}"
    );

    let gone = "design/pages/gone.akd";
    let (code, message) = refusal(rig.service.get_metadata(gone, None, None));
    assert_eq!(
        (code, &*message),
        (ErrorCode::NotFound, "not found: design/pages/gone.akd")
    );
    let error = rig.service.get_code_connect_map(gone, None).unwrap_err();
    assert_eq!(error.to_string(), message);

    let escape = refusal(rig.service.get_metadata("../home.akd", None, None));
    assert_eq!(escape.0, ErrorCode::PathOutsideRoot);
}

#[test]
fn a_workspace_with_more_files_than_the_engine_allows_still_answers() {
    let rig = Rig::new();
    for index in 0..300 {
        rig.workspace.write(&format!("src/{index}.rs"), "");
    }
    let before = rig.workspace.snapshot();
    let answer = rig.service.get_metadata(PAGE, None, None).unwrap();
    assert!(!answer.is_error(), "{answer:?}");
    assert!(
        rig.service
            .get_code_connect_map(PAGE, None)
            .unwrap()
            .is_empty()
    );
    assert_untouched(&rig, &before);
}

#[test]
fn nested_layouts_fit_the_stack_of_the_design_thread() {
    let rig = Rig::new();
    let open: String = (0..100)
        .map(|index| format!("frame \"F{index}\" id=\"f{index}\" layout=column {{\n"))
        .collect();
    let close = "}\n".repeat(101);
    let deep = format!("artboard \"Deep\" id=\"deep\" layout=column {{\n{open}{close}");
    rig.workspace.write("deep.akd", deep);
    let answer = rig.service.get_metadata("deep.akd", None, None).unwrap();
    assert!(!answer.is_error() && text(&answer).contains("f99"));
}

#[test]
fn compiling_to_a_fig_is_not_offered() {
    let rig = Rig::new();
    let error = rig.service.compile_to_fig(PAGE, None, None).unwrap_err();
    assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
}

#[test]
fn the_server_speaks_json_lines_and_compares_with_a_fig() {
    let rig = Rig::new();
    let captured = capture(
        &RootedFs::open(&rig.workspace.0).unwrap(),
        PAGE,
        Companions::default(),
    )
    .unwrap();
    let fig = on_design_thread(|| {
        let stage = DesignStage::open(&captured.bundle, StageMode::Raw, &rig.scratch.0)?;
        let compiled = stage.engine().compile_to_fig(stage.entry(), None, None)?;
        let folder = std::fs::read_dir(&rig.scratch.0).unwrap().next().unwrap();
        Ok(std::fs::read(folder.unwrap().path().join(compiled.path)).unwrap())
    })
    .unwrap();
    rig.workspace.write("design/home.fig", fig);

    let requests = [
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "verify_design",
            "arguments": { "file": PAGE, "mode": "diff_design", "base": "design/home.fig" },
        } }),
    ];
    let input: String = requests.iter().map(|line| format!("{line}\n")).collect();
    let mut output = Vec::new();
    rig.service.serve(input.as_bytes(), &mut output).unwrap();
    let replies: Vec<serde_json::Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "akort-design");
    let answer = &replies[1]["result"];
    assert_eq!(answer["isError"], false, "{answer}");
    assert_eq!(answer["structuredContent"]["base"], "design/home.fig");
    assert_eq!(answer["structuredContent"]["head"], PAGE);
}
