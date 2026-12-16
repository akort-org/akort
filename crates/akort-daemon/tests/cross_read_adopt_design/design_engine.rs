// SPDX-License-Identifier: AGPL-3.0-only
//! Track 4F design engine: strict parse, limits, layout, SVG, digest, `.fig` refs and path resolution.

use akort_daemon::design::engine::{
    ArtifactPathError, Bounds, DesignError, LayerKind, LayerNode, MAX_ARTBOARDS,
    MAX_ARTIFACT_BYTES, MAX_DEPTH, MAX_LAYERS, MAX_PNG_BYTES, MAX_TEXT_BYTES, MAX_TOKENS_PER_GROUP,
    artifact_sha256, inspect, parse_design, read_artifact, read_artifact_with_hook, render_svg,
    validate_png_asset,
};
use serde_json::{Value, json};

use super::common::TestDir;

fn sample() -> Value {
    json!({
        "schema_version": 1,
        "name": "Login",
        "tokens": {
            "colors": {"brand": "#3366ff"},
            "spacing": {"md": 8},
            "font_sizes": {"body": 16}
        },
        "artboards": [{
            "id": "home", "name": "Home", "x": 0, "y": 0, "width": 400, "height": 800,
            "fill": "#ffffff", "layout": "column", "gap": 10, "padding": 20,
            "children": [
                {"type": "rect", "id": "hero", "width": 100, "height": 50, "fill": "$brand"},
                {"type": "text", "id": "t1", "text": "Hi", "font_size": 10},
                {"type": "frame", "id": "row", "width": 300, "height": 40, "layout": "row", "gap": 5, "padding": 2,
                 "children": [
                    {"type": "rect", "id": "a", "width": 10, "height": 10},
                    {"type": "rect", "id": "b", "width": 20, "height": 10, "fill": "#fff"}
                 ]},
                {"type": "image", "id": "img", "width": 64, "height": 64, "asset": "assets/logo.png"}
            ]
        }],
        "fig": {"file_key": "AbC123", "node_id": "1:2", "url": "https://www.figma.com/design/AbC123/x"}
    })
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("serialize")
}

fn parse_err(value: &Value) -> DesignError {
    parse_design(&bytes(value)).expect_err("must be rejected")
}

fn find<'a>(nodes: &'a [LayerNode], id: &str) -> &'a LayerNode {
    for node in nodes {
        if node.id == id {
            return node;
        }
        if let Some(hit) = find_opt(&node.children, id) {
            return hit;
        }
    }
    panic!("layer {id} not found");
}

fn find_opt<'a>(nodes: &'a [LayerNode], id: &str) -> Option<&'a LayerNode> {
    for node in nodes {
        if node.id == id {
            return Some(node);
        }
        if let Some(hit) = find_opt(&node.children, id) {
            return Some(hit);
        }
    }
    None
}

fn bounds(x: f64, y: f64, width: f64, height: f64) -> Bounds {
    Bounds {
        x,
        y,
        width,
        height,
    }
}

fn board_with(children: Vec<Value>) -> Value {
    json!({
        "schema_version": 1,
        "artboards": [{"id": "board", "x": 0, "y": 0, "width": 100, "height": 50, "children": children}]
    })
}

fn rect(id: &str) -> Value {
    json!({"type": "rect", "id": id, "width": 1, "height": 1})
}

#[test]
fn valid_document_parses() {
    let doc = parse_design(&bytes(&sample())).expect("valid");
    let inspection = inspect(&doc);
    assert_eq!(inspection.artboards.len(), 1);
    assert_eq!(inspection.artboards[0].kind, LayerKind::Artboard);
    assert_eq!(inspection.artboards[0].children.len(), 4);
}

#[test]
fn unknown_fields_are_rejected_everywhere() {
    for mutate in [
        |v: &mut Value| v["extra"] = json!(1),
        |v: &mut Value| v["artboards"][0]["extra"] = json!(1),
        |v: &mut Value| v["artboards"][0]["children"][0]["extra"] = json!(1),
        |v: &mut Value| v["artboards"][0]["children"][2]["children"][0]["extra"] = json!(1),
        |v: &mut Value| v["tokens"]["extra"] = json!({}),
        |v: &mut Value| v["fig"]["extra"] = json!(1),
    ] {
        let mut doc = sample();
        mutate(&mut doc);
        assert!(matches!(parse_err(&doc), DesignError::Json(_)), "{doc}");
    }
}

#[test]
fn unknown_layer_type_and_schema_version_are_rejected() {
    let mut doc = sample();
    doc["artboards"][0]["children"][0]["type"] = json!("script");
    assert!(matches!(parse_err(&doc), DesignError::Json(_)));

    let mut doc = sample();
    doc["schema_version"] = json!(2);
    assert!(matches!(parse_err(&doc), DesignError::UnsupportedSchema(2)));
}

#[test]
fn byte_limit_is_enforced() {
    let mut data = bytes(&sample());
    data.resize(MAX_ARTIFACT_BYTES + 1, b' ');
    assert!(matches!(
        parse_design(&data),
        Err(DesignError::TooLarge { .. })
    ));
}

#[test]
fn layer_count_limit_is_enforced() {
    let at_limit = board_with((0..MAX_LAYERS).map(|i| rect(&format!("r{i}"))).collect());
    parse_design(&bytes(&at_limit)).expect("exactly MAX_LAYERS is allowed");

    let over = board_with((0..=MAX_LAYERS).map(|i| rect(&format!("r{i}"))).collect());
    assert!(matches!(
        parse_err(&over),
        DesignError::Limit { what: "layers", .. }
    ));
}

fn nested(depth: usize) -> Value {
    let mut layer = rect("leaf");
    for level in (0..depth - 1).rev() {
        layer = json!({"type": "frame", "id": format!("f{level}"), "width": 10, "height": 10, "children": [layer]});
    }
    board_with(vec![layer])
}

#[test]
fn depth_limit_is_enforced() {
    parse_design(&bytes(&nested(MAX_DEPTH))).expect("exactly MAX_DEPTH is allowed");
    assert!(matches!(
        parse_err(&nested(MAX_DEPTH + 1)),
        DesignError::Limit { what: "depth", .. }
    ));
}

#[test]
fn hostile_nesting_is_rejected_without_overflow() {
    let hostile = "[".repeat(100_000);
    assert!(matches!(
        parse_design(hostile.as_bytes()),
        Err(DesignError::Json(_))
    ));
    assert!(parse_design(&bytes(&nested(300))).is_err());
}

#[test]
fn artboard_token_and_text_limits_are_enforced() {
    let boards: Vec<Value> = (0..=MAX_ARTBOARDS)
        .map(|i| json!({"id": format!("b{i}"), "x": 0, "y": 0, "width": 1, "height": 1, "children": []}))
        .collect();
    let doc = json!({"schema_version": 1, "artboards": boards});
    assert!(matches!(
        parse_err(&doc),
        DesignError::Limit {
            what: "artboards",
            ..
        }
    ));

    let mut doc = sample();
    let colors: serde_json::Map<String, Value> = (0..=MAX_TOKENS_PER_GROUP)
        .map(|i| (format!("c{i}"), json!("#000000")))
        .collect();
    doc["tokens"]["colors"] = Value::Object(colors);
    assert!(matches!(
        parse_err(&doc),
        DesignError::Limit { what: "tokens", .. }
    ));

    let doc = board_with(vec![
        json!({"type": "text", "id": "t", "text": "x".repeat(MAX_TEXT_BYTES + 1), "font_size": 10}),
    ]);
    assert!(matches!(
        parse_err(&doc),
        DesignError::Limit {
            what: "text_bytes",
            ..
        }
    ));
}

type Mutation = Box<dyn Fn(&mut Value)>;

#[test]
fn semantic_validation_rejects_bad_values() {
    let cases: Vec<(&str, Mutation)> = vec![
        (
            "bad color",
            Box::new(|v| v["artboards"][0]["fill"] = json!("red")),
        ),
        (
            "unknown token",
            Box::new(|v| v["artboards"][0]["children"][0]["fill"] = json!("$nope")),
        ),
        (
            "negative size",
            Box::new(|v| v["artboards"][0]["children"][0]["width"] = json!(-1)),
        ),
        (
            "huge coordinate",
            Box::new(|v| v["artboards"][0]["width"] = json!(1e12)),
        ),
        (
            "duplicate id",
            Box::new(|v| v["artboards"][0]["children"][1]["id"] = json!("hero")),
        ),
        (
            "bad id",
            Box::new(|v| v["artboards"][0]["children"][0]["id"] = json!("a b\"<")),
        ),
        (
            "control char text",
            Box::new(|v| v["artboards"][0]["children"][1]["text"] = json!("a\u{0}b")),
        ),
        (
            "stack child with x",
            Box::new(|v| v["artboards"][0]["children"][0]["x"] = json!(4)),
        ),
        (
            "asset traversal",
            Box::new(|v| v["artboards"][0]["children"][3]["asset"] = json!("../x.png")),
        ),
        (
            "asset url",
            Box::new(|v| v["artboards"][0]["children"][3]["asset"] = json!("https://evil/x.png")),
        ),
        (
            "asset not png",
            Box::new(|v| v["artboards"][0]["children"][3]["asset"] = json!("assets/x.svg")),
        ),
    ];
    for (name, mutate) in cases {
        let mut doc = sample();
        mutate(&mut doc);
        assert!(
            matches!(parse_design(&bytes(&doc)), Err(DesignError::Invalid { .. })),
            "{name} must be Invalid, got {:?}",
            parse_design(&bytes(&doc)).err()
        );
    }
}

#[test]
fn stack_layout_bounds_are_exact() {
    let inspection = inspect(&parse_design(&bytes(&sample())).expect("valid"));
    let tree = &inspection.artboards;
    assert_eq!(tree[0].bounds, bounds(0.0, 0.0, 400.0, 800.0));
    assert_eq!(find(tree, "hero").bounds, bounds(20.0, 20.0, 100.0, 50.0));
    assert_eq!(find(tree, "t1").bounds, bounds(20.0, 80.0, 12.0, 12.0));
    assert_eq!(find(tree, "row").bounds, bounds(20.0, 102.0, 300.0, 40.0));
    assert_eq!(find(tree, "a").bounds, bounds(22.0, 104.0, 10.0, 10.0));
    assert_eq!(find(tree, "b").bounds, bounds(37.0, 104.0, 20.0, 10.0));
    assert_eq!(find(tree, "img").bounds, bounds(20.0, 152.0, 64.0, 64.0));
}

#[test]
fn absolute_layout_is_offset_by_the_artboard_and_parent_frames() {
    let doc = json!({
        "schema_version": 1,
        "artboards": [{"id": "board", "x": 100, "y": 200, "width": 300, "height": 300, "children": [
            {"type": "frame", "id": "f", "x": 10, "y": 20, "width": 100, "height": 100, "children": [
                {"type": "rect", "id": "r", "x": 5, "y": 6, "width": 7, "height": 8}
            ]}
        ]}]
    });
    let tree = inspect(&parse_design(&bytes(&doc)).expect("valid")).artboards;
    assert_eq!(find(&tree, "f").bounds, bounds(110.0, 220.0, 100.0, 100.0));
    assert_eq!(find(&tree, "r").bounds, bounds(115.0, 226.0, 7.0, 8.0));
}

fn golden_doc() -> Value {
    json!({
        "schema_version": 1,
        "artboards": [{"id": "board", "x": 0, "y": 0, "width": 100, "height": 50, "fill": "#ffffff", "children": [
            {"type": "rect", "id": "r", "x": 10, "y": 5, "width": 20, "height": 10, "fill": "#ff0000", "radius": 2},
            {"type": "text", "id": "t", "x": 10, "y": 30, "text": "A<B", "font_size": 12, "fill": "#000000"}
        ]}]
    })
}

#[test]
fn svg_matches_the_golden_bytes() {
    let doc = parse_design(&bytes(&golden_doc())).expect("valid");
    let expected = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"100\" height=\"50\" viewBox=\"0 0 100 50\">\n\
<rect data-id=\"board\" x=\"0\" y=\"0\" width=\"100\" height=\"50\" fill=\"#ffffff\"/>\n\
<rect data-id=\"r\" x=\"10\" y=\"5\" width=\"20\" height=\"10\" rx=\"2\" fill=\"#ff0000\"/>\n\
<text data-id=\"t\" x=\"10\" y=\"42\" font-size=\"12\" font-family=\"sans-serif\" fill=\"#000000\">A&lt;B</text>\n\
</svg>\n";
    assert_eq!(render_svg(&doc, None).expect("render"), expected);
}

#[test]
fn svg_is_byte_identical_across_renders_and_safe() {
    let mut value = sample();
    value["artboards"][0]["children"][1]["text"] = json!("<&\"'>");
    let doc = parse_design(&bytes(&value)).expect("valid");
    let first = render_svg(&doc, None).expect("render");
    let second = render_svg(&parse_design(&bytes(&value)).expect("valid"), None).expect("render");
    assert_eq!(first, second);
    assert!(first.contains("&lt;&amp;&quot;&apos;&gt;"), "{first}");
    for banned in [
        "<script",
        "href",
        "foreignObject",
        "javascript:",
        "http://www.w3.org/1999/xlink",
    ] {
        assert!(!first.contains(banned), "{banned} leaked into {first}");
    }
    assert!(first.contains("fill=\"#3366ff\""), "token resolved");
}

#[test]
fn svg_renders_one_artboard_or_rejects_an_unknown_one() {
    let doc = parse_design(&bytes(&sample())).expect("valid");
    let one = render_svg(&doc, Some("home")).expect("render");
    assert!(
        one.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"400\" height=\"800\"")
    );
    assert!(matches!(
        render_svg(&doc, Some("missing")),
        Err(DesignError::Invalid { .. })
    ));
}

#[test]
fn tokens_are_extracted_for_the_inspector() {
    let tokens = inspect(&parse_design(&bytes(&sample())).expect("valid")).tokens;
    assert_eq!(
        tokens.colors.get("brand").map(String::as_str),
        Some("#3366ff")
    );
    assert_eq!(tokens.spacing.get("md"), Some(&8.0));
    assert_eq!(tokens.font_sizes.get("body"), Some(&16.0));
}

#[test]
fn digest_is_stable_and_changes_on_edit() {
    assert_eq!(
        artifact_sha256(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let original = bytes(&sample());
    assert_eq!(
        artifact_sha256(&original),
        artifact_sha256(&original.clone())
    );
    let mut edited = sample();
    edited["artboards"][0]["children"][0]["width"] = json!(101);
    assert_ne!(artifact_sha256(&original), artifact_sha256(&bytes(&edited)));
}

#[test]
fn fig_reference_is_validated_and_optional() {
    let mut without = sample();
    without.as_object_mut().expect("object").remove("fig");
    parse_design(&bytes(&without)).expect("fig is optional");

    let bad: [Value; 9] = [
        json!({"file_key": "a/b"}),
        json!({"file_key": ""}),
        json!({"file_key": "AbC", "node_id": "<script>"}),
        json!({"file_key": "AbC", "url": "http://www.figma.com/design/AbC"}),
        json!({"file_key": "AbC", "url": "https://evil.com/design/AbC"}),
        json!({"file_key": "AbC", "url": "https://figma.com.evil.com/design/AbC"}),
        json!({"file_key": "AbC", "url": "https://www.figma.com@evil.com/design/AbC"}),
        json!({"file_key": "AbC", "url": "https://www.figma.com/design/AbC x"}),
        json!({"node_id": "1:2"}),
    ];
    for fig in bad {
        let mut doc = sample();
        doc["fig"] = fig.clone();
        let err = parse_design(&bytes(&doc)).expect_err(&fig.to_string());
        assert!(
            matches!(err, DesignError::Invalid { .. } | DesignError::Json(_)),
            "{fig}: {err:?}"
        );
    }

    let mut only_key = sample();
    only_key["fig"] = json!({"file_key": "AbC123"});
    parse_design(&bytes(&only_key)).expect("file key alone is enough");
}

fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut png = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
    ];
    png.extend_from_slice(&width.to_be_bytes());
    png.extend_from_slice(&height.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    png
}

#[test]
fn png_asset_is_validated_by_magic_and_size() {
    let info = validate_png_asset(&png_header(2, 3)).expect("valid header");
    assert_eq!((info.width, info.height), (2, 3));

    let mut bad_magic = png_header(2, 3);
    bad_magic[1] = b'X';
    assert!(matches!(
        validate_png_asset(&bad_magic),
        Err(DesignError::Invalid { .. })
    ));
    assert!(matches!(
        validate_png_asset(&png_header(2, 3)[..20]),
        Err(DesignError::Invalid { .. })
    ));
    assert!(matches!(
        validate_png_asset(&png_header(0, 3)),
        Err(DesignError::Invalid { .. })
    ));
    assert!(matches!(
        validate_png_asset(&png_header(u32::MAX, 3)),
        Err(DesignError::Limit { .. })
    ));

    let mut huge = png_header(2, 3);
    huge.resize(MAX_PNG_BYTES + 1, 0);
    assert!(matches!(
        validate_png_asset(&huge),
        Err(DesignError::TooLarge { .. })
    ));
}

const NATIVE: &str = ".akort.design.json";

fn write(root: &TestDir, relative: &str, content: &[u8]) {
    let path = root.path().join(relative);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, content).expect("write");
}

#[test]
fn read_artifact_reads_a_nested_regular_file() {
    let root = TestDir::new("design-root");
    write(&root, &format!("ui/login{NATIVE}"), b"{}");
    assert_eq!(
        read_artifact(root.path(), &format!("ui/login{NATIVE}")).expect("read"),
        b"{}"
    );
}

#[test]
fn read_artifact_rejects_hostile_relative_paths() {
    let root = TestDir::new("design-hostile");
    write(&root, &format!("ok{NATIVE}"), b"{}");
    let cases: Vec<(String, ArtifactPathError)> = vec![
        (String::new(), ArtifactPathError::Empty),
        (format!("/etc/passwd{NATIVE}"), ArtifactPathError::Absolute),
        (format!("../x{NATIVE}"), ArtifactPathError::Traversal),
        (format!("a/../ok{NATIVE}"), ArtifactPathError::Traversal),
        (format!("a\\b{NATIVE}"), ArtifactPathError::Backslash),
        (format!("a\0b{NATIVE}"), ArtifactPathError::Nul),
        (format!("a//b{NATIVE}"), ArtifactPathError::BadSegment),
        (format!("./ok{NATIVE}"), ArtifactPathError::BadSegment),
        ("ok.json".to_owned(), ArtifactPathError::WrongExtension),
        (format!("ok{NATIVE}.bak"), ArtifactPathError::WrongExtension),
        (NATIVE.to_owned(), ArtifactPathError::WrongExtension),
        (
            format!("{}{NATIVE}", "a".repeat(2000)),
            ArtifactPathError::TooLong,
        ),
    ];
    for (relative, expected) in cases {
        assert_eq!(
            read_artifact(root.path(), &relative).expect_err(&relative),
            expected,
            "{relative:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn read_artifact_reports_missing_and_non_files() {
    let root = TestDir::new("design-missing");
    std::fs::create_dir_all(root.path().join(format!("dir{NATIVE}"))).expect("mkdir");
    write(&root, &format!("file/x{NATIVE}"), b"{}");
    assert_eq!(
        read_artifact(root.path(), &format!("nope{NATIVE}")).expect_err("missing"),
        ArtifactPathError::NotFound
    );
    assert_eq!(
        read_artifact(root.path(), &format!("dir{NATIVE}")).expect_err("dir"),
        ArtifactPathError::NotFile
    );
    assert_eq!(
        read_artifact(root.path(), &format!("file/x{NATIVE}/y{NATIVE}")).expect_err("file as dir"),
        ArtifactPathError::NotFound
    );
}

#[cfg(unix)]
#[test]
fn read_artifact_rejects_every_symlink_component() {
    use std::os::unix::fs::symlink;

    let root = TestDir::new("design-symlink-root");
    let outside = TestDir::new("design-symlink-outside");
    write(&outside, &format!("secret{NATIVE}"), b"{}");
    write(&root, &format!("real/inside{NATIVE}"), b"{}");

    symlink(outside.path(), root.path().join("escape")).expect("dir link");
    symlink(
        outside.path().join(format!("secret{NATIVE}")),
        root.path().join(format!("leaf{NATIVE}")),
    )
    .expect("file link");
    symlink(root.path().join("real"), root.path().join("alias")).expect("inner link");

    for relative in [
        format!("escape/secret{NATIVE}"),
        format!("leaf{NATIVE}"),
        format!("alias/inside{NATIVE}"),
    ] {
        assert_eq!(
            read_artifact(root.path(), &relative).expect_err(&relative),
            ArtifactPathError::Symlink,
            "{relative}"
        );
    }
    read_artifact(root.path(), &format!("real/inside{NATIVE}")).expect("plain path still reads");
}

#[cfg(target_os = "linux")]
fn with_deadline<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(run());
    });
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .expect("read_artifact blocked instead of returning")
}

#[cfg(unix)]
#[test]
fn read_artifact_rejects_an_intermediate_dir_swapped_for_a_symlink_after_validation() {
    use std::os::unix::fs::symlink;

    let root = TestDir::new("design-swap-root");
    let outside = TestDir::new("design-swap-outside");
    write(&root, &format!("ui/login{NATIVE}"), b"{\"inside\":true}");
    write(&outside, &format!("login{NATIVE}"), b"{\"secret\":true}");
    let ui = root.path().join("ui");
    let target = outside.path().to_path_buf();
    let result = read_artifact_with_hook(root.path(), &format!("ui/login{NATIVE}"), || {
        std::fs::remove_dir_all(&ui).expect("rm ui");
        symlink(&target, &ui).expect("swap ui for symlink");
    });
    assert_eq!(result.expect_err("swapped dir"), ArtifactPathError::Symlink);
}

#[cfg(target_os = "linux")]
#[test]
fn read_artifact_rejects_a_final_file_swapped_for_a_fifo_without_blocking() {
    let root = TestDir::new("design-fifo");
    write(&root, &format!("pipe{NATIVE}"), b"{}");
    let path = root.path().join(format!("pipe{NATIVE}"));
    let root_path = root.path().to_path_buf();
    let result = with_deadline(move || {
        read_artifact_with_hook(&root_path, &format!("pipe{NATIVE}"), || {
            std::fs::remove_file(&path).expect("rm file");
            nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).expect("mkfifo");
        })
    });
    assert_eq!(result.expect_err("fifo"), ArtifactPathError::NotFile);
    let fifo = root.path().join(format!("fifo{NATIVE}"));
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("mkfifo");
    let root_path = root.path().to_path_buf();
    let direct = with_deadline(move || read_artifact(&root_path, &format!("fifo{NATIVE}")));
    assert_eq!(direct.expect_err("fifo"), ArtifactPathError::NotFile);
    drop(root);
}

#[test]
fn read_artifact_enforces_the_byte_cap() {
    let root = TestDir::new("design-cap");
    write(
        &root,
        &format!("big{NATIVE}"),
        &vec![b' '; MAX_ARTIFACT_BYTES + 1],
    );
    assert_eq!(
        read_artifact(root.path(), &format!("big{NATIVE}")).expect_err("too large"),
        ArtifactPathError::TooLarge
    );
}
