// SPDX-License-Identifier: AGPL-3.0-only
//! Track 4F design engine: strict parse, limits, layout, SVG, digest, `.fig` refs and path resolution.

use akort_daemon::design::engine::{
    ArtifactPathError, Bounds, DesignError, Layer, LayerKind, LayerNode, MAX_ARTBOARDS,
    MAX_ARTIFACT_BYTES, MAX_DEPTH, MAX_LAYERS, MAX_PNG_BYTES, MAX_RENDER_DIMENSION,
    MAX_RENDER_GLYPH_SEGMENTS, MAX_RENDER_PAINT_PIXELS, MAX_RENDER_PIXELS, MAX_RENDER_SVG_BYTES,
    MAX_TEXT_BYTES, MAX_TOKENS_PER_GROUP, PngInfo, Rect, artifact_sha256, inspect, parse_design,
    read_artifact, render_png, render_svg, try_inspect, validate_png_asset,
};
#[cfg(unix)]
use akort_daemon::design::engine::{read_artifact_with_hook, read_artifact_with_step_hook};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use super::common::TestDir;

#[global_allocator]
static ALLOC: akort_test_alloc::CountingAlloc = akort_test_alloc::CountingAlloc;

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

fn canonical(dir: &TestDir) -> PathBuf {
    std::fs::canonicalize(dir.path()).expect("canon")
}

fn write(root: &Path, relative: &str, content: &[u8]) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, content).expect("write");
}

#[test]
fn read_artifact_reads_a_nested_regular_file() {
    let root = TestDir::new("design-root");
    let root_path = canonical(&root);
    write(&root_path, &format!("ui/login{NATIVE}"), b"{}");
    assert_eq!(
        read_artifact(&root_path, &format!("ui/login{NATIVE}")).expect("read"),
        b"{}"
    );
}

#[test]
fn read_artifact_rejects_hostile_relative_paths() {
    let root = TestDir::new("design-hostile");
    let root_path = canonical(&root);
    write(&root_path, &format!("ok{NATIVE}"), b"{}");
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
            read_artifact(&root_path, &relative).expect_err(&relative),
            expected,
            "{relative:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn read_artifact_reports_missing_and_non_files() {
    let root = TestDir::new("design-missing");
    let root_path = canonical(&root);
    std::fs::create_dir_all(root_path.join(format!("dir{NATIVE}"))).expect("mkdir");
    write(&root_path, &format!("file/x{NATIVE}"), b"{}");
    assert_eq!(
        read_artifact(&root_path, &format!("nope{NATIVE}")).expect_err("missing"),
        ArtifactPathError::NotFound
    );
    assert_eq!(
        read_artifact(&root_path, &format!("dir{NATIVE}")).expect_err("dir"),
        ArtifactPathError::NotFile
    );
    assert_eq!(
        read_artifact(&root_path, &format!("file/x{NATIVE}/y{NATIVE}")).expect_err("file as dir"),
        ArtifactPathError::NotFound
    );
}

#[cfg(unix)]
#[test]
fn read_artifact_rejects_every_symlink_component() {
    use std::os::unix::fs::symlink;

    let root = TestDir::new("design-symlink-root");
    let outside = TestDir::new("design-symlink-outside");
    let root_path = canonical(&root);
    let outside_path = canonical(&outside);
    write(&outside_path, &format!("secret{NATIVE}"), b"{}");
    write(&root_path, &format!("real/inside{NATIVE}"), b"{}");

    symlink(&outside_path, root_path.join("escape")).expect("dir link");
    symlink(
        outside_path.join(format!("secret{NATIVE}")),
        root_path.join(format!("leaf{NATIVE}")),
    )
    .expect("file link");
    symlink(root_path.join("real"), root_path.join("alias")).expect("inner link");

    for relative in [
        format!("escape/secret{NATIVE}"),
        format!("leaf{NATIVE}"),
        format!("alias/inside{NATIVE}"),
    ] {
        assert_eq!(
            read_artifact(&root_path, &relative).expect_err(&relative),
            ArtifactPathError::Symlink,
            "{relative}"
        );
    }
    read_artifact(&root_path, &format!("real/inside{NATIVE}")).expect("plain path still reads");
}

#[cfg(unix)]
#[test]
fn relative_root_missing_and_regular_file_root() {
    let cwd = std::env::current_dir().expect("cwd");
    assert_eq!(
        read_artifact(
            Path::new("."),
            &format!("missing-{}{NATIVE}", std::process::id())
        )
        .expect_err("missing file under relative root"),
        ArtifactPathError::NotFound
    );
    assert_eq!(std::env::current_dir().expect("cwd"), cwd);

    let temp = TestDir::new("design-file-root");
    let root = canonical(&temp);
    let file = root.join("not-a-dir");
    std::fs::write(&file, b"x").expect("write regular file");
    let result = read_artifact(&file, &format!("login{NATIVE}"));
    assert!(
        result.is_err(),
        "regular file root must not be read as a directory: {result:?}"
    );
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
    let root_path = canonical(&root);
    let outside_path = canonical(&outside);
    write(
        &root_path,
        &format!("ui/login{NATIVE}"),
        b"{\"inside\":true}",
    );
    write(
        &outside_path,
        &format!("login{NATIVE}"),
        b"{\"secret\":true}",
    );
    let ui = root_path.join("ui");
    let target = outside_path.clone();
    let mut swapped = false;
    let result = read_artifact_with_hook(&root_path, &format!("ui/login{NATIVE}"), || {
        std::fs::remove_dir_all(&ui).expect("rm ui");
        symlink(&target, &ui).expect("swap ui for symlink");
        swapped = true;
    });
    assert!(swapped, "swap hook must run");
    assert_eq!(result.expect_err("swapped dir"), ArtifactPathError::Symlink);
}

#[cfg(target_os = "linux")]
#[test]
fn read_artifact_rejects_a_final_file_swapped_for_a_fifo_without_blocking() {
    let root = TestDir::new("design-fifo");
    let root_path = canonical(&root);
    write(&root_path, &format!("pipe{NATIVE}"), b"{}");
    let path = root_path.join(format!("pipe{NATIVE}"));
    let root_path_clone = root_path.clone();
    let (result, swapped) = with_deadline(move || {
        let mut swapped = false;
        let result = read_artifact_with_hook(&root_path_clone, &format!("pipe{NATIVE}"), || {
            std::fs::remove_file(&path).expect("rm file");
            nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).expect("mkfifo");
            swapped = true;
        });
        (result, swapped)
    });
    assert!(swapped, "swap hook must run");
    assert_eq!(result.expect_err("fifo"), ArtifactPathError::NotFile);
    let fifo = root_path.join(format!("fifo{NATIVE}"));
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("mkfifo");
    let direct = with_deadline(move || read_artifact(&root_path, &format!("fifo{NATIVE}")));
    assert_eq!(direct.expect_err("fifo"), ArtifactPathError::NotFile);
    drop(root);
}

#[test]
fn read_artifact_enforces_the_byte_cap() {
    let root = TestDir::new("design-cap");
    let root_path = canonical(&root);
    write(
        &root_path,
        &format!("big{NATIVE}"),
        &vec![b' '; MAX_ARTIFACT_BYTES + 1],
    );
    assert_eq!(
        read_artifact(&root_path, &format!("big{NATIVE}")).expect_err("too large"),
        ArtifactPathError::TooLarge
    );
}

// ---------------------------------------------------------------------------
// F233: golden SVG and PNG SHA-256 fixtures
// ---------------------------------------------------------------------------

const GOLDEN_SVG_SHA256: &str = "d9934292a02877b9cb32d72066413f22813abf180f9fb30917bedbb2be30d84c";
const GOLDEN_PNG_SHA256: &str = "1c1375bc916d86c913b1bf9410e7d402d3549cedd858931122f6120c3f69ba15";

fn golden_design() -> Value {
    json!({
        "schema_version": 1,
        "name": "Golden",
        "tokens": {"colors": {"brand": "#3366ff"}},
        "artboards": [{
            "id": "golden", "name": "Golden", "x": 0, "y": 0, "width": 320, "height": 220,
            "fill": "#ffffff", "children": []
        }]
    })
}

fn golden_design_children() -> Vec<Value> {
    let inner_col = json!({
        "type": "frame", "id": "col", "width": 80, "height": 52,
        "fill": "#ffffff", "layout": "column", "gap": 6, "padding": 4,
        "children": [
            {"type": "rect", "id": "inner-a", "width": 20, "height": 16, "fill": "#00ff00"},
            {"type": "rect", "id": "inner-b", "width": 20, "height": 16, "fill": "#0000ff", "radius": 3}
        ]
    });
    let panel = json!({
        "type": "frame", "id": "panel", "width": 276, "height": 60,
        "fill": "#112233", "radius": 8, "layout": "row", "gap": 8, "padding": 4,
        "children": [
            {"type": "rect", "id": "token", "width": 40, "height": 40, "fill": "$brand", "radius": 4},
            {"type": "rect", "id": "alpha", "width": 40, "height": 40, "fill": "#ff000080", "radius": 6},
            inner_col
        ]
    });
    let column = json!({
        "type": "frame", "id": "column", "x": 16, "y": 16, "width": 288, "height": 120,
        "layout": "column", "gap": 8, "padding": 6,
        "children": [
            panel,
            {"type": "rect", "id": "bottom", "width": 100, "height": 20, "fill": "$brand", "radius": 4}
        ]
    });
    let abs = json!({
        "type": "frame", "id": "abs", "x": 20, "y": 150, "width": 260, "height": 50,
        "fill": "#abcdef", "radius": 5,
        "children": [
            {"type": "rect", "id": "abs-child", "x": 10, "y": 10, "width": 20, "height": 20, "fill": "#123456"},
            {"type": "image", "id": "img", "x": 130, "y": 0, "width": 64, "height": 64, "asset": "assets/logo.png"},
            {"type": "text", "id": "label", "x": 210, "y": 10, "text": "A<B & \"C\" 'D'", "font_size": 12, "fill": "#000000"}
        ]
    });
    vec![column, abs]
}

#[test]
fn golden_svg_and_png_match_pinned_sha256_across_runs() {
    let mut design = golden_design();
    design["artboards"][0]["children"] = json!(golden_design_children());
    let raw = bytes(&design);
    let mut svgs = Vec::new();
    let mut pngs = Vec::new();
    for _ in 0..3 {
        let doc = parse_design(&raw).expect("valid golden");
        let svg = render_svg(&doc, None).expect("render svg");
        let png = render_png(&doc, None).expect("render png");
        svgs.push(svg);
        pngs.push(png);
    }
    for svg in &svgs[1..] {
        assert_eq!(svg, &svgs[0], "svg must be byte-identical across runs");
    }
    for png in &pngs[1..] {
        assert_eq!(png, &pngs[0], "png must be byte-identical across runs");
    }
    assert_eq!(artifact_sha256(svgs[0].as_bytes()), GOLDEN_SVG_SHA256);
    assert_eq!(artifact_sha256(&pngs[0]), GOLDEN_PNG_SHA256);
    assert!(
        pngs[0].len() <= MAX_PNG_BYTES,
        "golden png {} B exceeds {MAX_PNG_BYTES}",
        pngs[0].len()
    );
    assert_eq!(
        validate_png_asset(&pngs[0]).expect("valid png"),
        PngInfo {
            width: 320,
            height: 220
        }
    );
    println!(
        "GOLDEN svg={} png={}",
        artifact_sha256(svgs[0].as_bytes()),
        artifact_sha256(&pngs[0])
    );
}

#[test]
fn text_rasterizes_into_a_white_artboard_and_an_overpaint_restores_the_bare_board() {
    let bare = json!({
        "schema_version": 1,
        "artboards": [{"id": "board", "x": 0, "y": 0, "width": 100, "height": 50, "fill": "#ffffff"}]
    });
    let with_text = json!({
        "schema_version": 1,
        "artboards": [{"id": "board", "x": 0, "y": 0, "width": 100, "height": 50, "fill": "#ffffff", "children": [
            {"type": "text", "id": "t", "x": 10, "y": 10, "text": "AB", "font_size": 20, "fill": "#000000"}
        ]}]
    });
    let covered = json!({
        "schema_version": 1,
        "artboards": [{"id": "board", "x": 0, "y": 0, "width": 100, "height": 50, "fill": "#ffffff", "children": [
            {"type": "text", "id": "t", "x": 10, "y": 10, "text": "AB", "font_size": 20, "fill": "#000000"},
            {"type": "rect", "id": "cover", "x": 0, "y": 0, "width": 100, "height": 50, "fill": "#ffffff"}
        ]}]
    });
    let bare_png = render_png(&parse_design(&bytes(&bare)).expect("valid"), None).expect("render");
    let text_png =
        render_png(&parse_design(&bytes(&with_text)).expect("valid"), None).expect("render");
    let covered_png =
        render_png(&parse_design(&bytes(&covered)).expect("valid"), None).expect("render");

    assert_ne!(bare_png, text_png, "text layer must change the raster");
    assert_eq!(
        bare_png, covered_png,
        "an opaque white rect over the text box must restore the bare white board exactly"
    );
    let pixmap = resvg::tiny_skia::Pixmap::decode_png(&text_png).expect("decode text png");
    let ink = (0..50)
        .flat_map(|y| (0..100).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let c = pixmap.pixel(x, y).expect("in bounds").demultiply();
            c.red() < 255 || c.green() < 255 || c.blue() < 255
        })
        .count();
    assert!(ink > 0, "text layer must paint non-white pixels");
    assert_eq!(
        validate_png_asset(&text_png).expect("valid"),
        PngInfo {
            width: 100,
            height: 50
        }
    );
}

// ---------------------------------------------------------------------------
// F232: U+FFFE / U+FFFF rejected in every text field
// ---------------------------------------------------------------------------

#[test]
fn noncharacters_fffe_and_ffff_are_rejected_in_text_name_and_artboard_name() {
    for forbidden in ['\u{FFFE}', '\u{FFFF}'] {
        let value = format!("a{forbidden}b");
        for (label, mutate) in [
            (
                "text",
                // boxed closure with matching type
                Box::new(|v: &mut Value| v["artboards"][0]["children"][1]["text"] = json!(value))
                    as Box<dyn Fn(&mut Value)>,
            ),
            (
                "document name",
                Box::new(|v: &mut Value| {
                    v["name"] = json!(format!("a{forbidden}b"));
                }) as Box<dyn Fn(&mut Value)>,
            ),
            (
                "artboard name",
                Box::new(|v: &mut Value| {
                    v["artboards"][0]["name"] = json!(format!("a{forbidden}b"));
                }) as Box<dyn Fn(&mut Value)>,
            ),
        ] {
            let mut doc = sample();
            mutate(&mut doc);
            let err = parse_design(&bytes(&doc)).expect_err(label);
            assert!(
                matches!(err, DesignError::Invalid { .. }),
                "{label} ({forbidden:?}): {err:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// F234: truncated PNG IHDR lengths
// ---------------------------------------------------------------------------

#[test]
fn truncated_png_ihdr_24_and_32_bytes_are_rejected() {
    let full = png_header(2, 3);
    assert_eq!(full.len(), 33);
    for len in [0, 20, 24, 32] {
        assert!(
            matches!(
                validate_png_asset(&full[..len]),
                Err(DesignError::Invalid { .. })
            ),
            "{len} bytes must be rejected"
        );
    }
    assert_eq!(
        validate_png_asset(&full).expect("33-byte header"),
        PngInfo {
            width: 2,
            height: 3
        }
    );
    let doc = parse_design(&bytes(&sample())).expect("valid");
    let real = render_png(&doc, None).expect("render png");
    assert_eq!(
        validate_png_asset(&real).expect("real png"),
        PngInfo {
            width: 400,
            height: 800
        }
    );
}

// ---------------------------------------------------------------------------
// F300: step hook races
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn step_hook_swaps_after_intermediate_dir_open() {
    use std::os::unix::fs::symlink;

    // (1) Swap `b` for a symlink to outside after `a` opens (step 1).
    let root = TestDir::new("f300-b");
    let outside = TestDir::new("f300-b-out");
    let root_path = canonical(&root);
    let outside_path = canonical(&outside);
    write(&root_path, &format!("a/b/login{NATIVE}"), b"{}");
    write(
        &outside_path,
        &format!("login{NATIVE}"),
        b"{\"secret\":true}",
    );
    let b = root_path.join("a/b");
    let target = outside_path.clone();
    let mut swapped = false;
    let result = read_artifact_with_step_hook(&root_path, &format!("a/b/login{NATIVE}"), |step| {
        if step == 1 {
            std::fs::remove_dir_all(&b).expect("rm b");
            symlink(&target, &b).expect("swap b");
            swapped = true;
        }
    });
    assert!(swapped, "swap hook must run");
    assert_eq!(result.expect_err("swapped b"), ArtifactPathError::Symlink);

    // (2) Swap the leaf for a symlink to outside after `a` opens (step 1).
    let root = TestDir::new("f300-leaf");
    let outside = TestDir::new("f300-leaf-out");
    let root_path = canonical(&root);
    let outside_path = canonical(&outside);
    write(&root_path, &format!("a/login{NATIVE}"), b"{}");
    write(
        &outside_path,
        &format!("login{NATIVE}"),
        b"{\"secret\":true}",
    );
    let leaf = root_path.join(format!("a/login{NATIVE}"));
    let outside_leaf = outside_path.join(format!("login{NATIVE}"));
    let mut swapped = false;
    let result = read_artifact_with_step_hook(&root_path, &format!("a/login{NATIVE}"), |step| {
        if step == 1 {
            std::fs::remove_file(&leaf).expect("rm leaf");
            symlink(&outside_leaf, &leaf).expect("swap leaf");
            swapped = true;
        }
    });
    assert!(swapped, "swap hook must run");
    assert_eq!(
        result.expect_err("swapped leaf"),
        ArtifactPathError::Symlink
    );

    // (3) Rename `a` away and symlink `a -> outside` after `a` opens (step 1); pinned read returns inside content.
    let root = TestDir::new("f300-pin");
    let outside = TestDir::new("f300-pin-out");
    let root_path = canonical(&root);
    let outside_path = canonical(&outside);
    write(
        &root_path,
        &format!("a/login{NATIVE}"),
        b"{\"inside\":true}",
    );
    write(
        &outside_path,
        &format!("login{NATIVE}"),
        b"{\"secret\":true}",
    );
    let a = root_path.join("a");
    let renamed = root_path.join("a-moved");
    let target = outside_path.clone();
    let mut swapped = false;
    let result = read_artifact_with_step_hook(&root_path, &format!("a/login{NATIVE}"), |step| {
        if step == 1 {
            std::fs::rename(&a, &renamed).expect("move a");
            symlink(&target, &a).expect("symlink a");
            swapped = true;
        }
    })
    .expect("still pinned to opened a inode");
    assert!(swapped, "swap hook must run");
    assert_eq!(result, b"{\"inside\":true}");
    assert_ne!(result, b"{\"secret\":true}");
}

// ---------------------------------------------------------------------------
// F301: root symlink and traversal rejection
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn root_symlink_trailing_slash_ancestor_symlink_and_dotdot_are_rejected() {
    use std::os::unix::fs::symlink;

    let temp = TestDir::new("f301-temp");
    let real = TestDir::new("f301-real");
    let temp_path = canonical(&temp);
    let real_path = canonical(&real);
    write(&real_path, &format!("login{NATIVE}"), b"{}");
    let link = temp_path.join("link");
    symlink(&real_path, &link).expect("root symlink");
    assert_eq!(
        read_artifact(&link, &format!("login{NATIVE}")).expect_err("root symlink"),
        ArtifactPathError::Symlink
    );
    assert_eq!(
        read_artifact(
            Path::new(&format!("{}/", link.display())),
            &format!("login{NATIVE}")
        )
        .expect_err("trailing slash root symlink"),
        ArtifactPathError::Symlink
    );
    let linked = temp_path.join("linked");
    symlink(&real_path, &linked).expect("ancestor symlink");
    assert_eq!(
        read_artifact(&linked.join("sub"), &format!("login{NATIVE}")).expect_err("ancestor"),
        ArtifactPathError::Symlink
    );
    std::fs::create_dir_all(temp_path.join("sub")).expect("sub dir");
    assert_eq!(
        read_artifact(&temp_path.join("sub/../sub"), &format!("login{NATIVE}"))
            .expect_err("dotdot root"),
        ArtifactPathError::Traversal
    );
    read_artifact(&real_path, &format!("login{NATIVE}")).expect("plain root");
}

#[cfg(target_os = "linux")]
struct RestoreMode<'a>(&'a Path, std::fs::Permissions);

#[cfg(target_os = "linux")]
impl Drop for RestoreMode<'_> {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(self.0, self.1.clone());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn search_only_ancestor_still_serves_artifacts_and_rejects_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = TestDir::new("f354-search");
    let outside = TestDir::new("f354-search-out");
    let temp_path = canonical(&temp);
    let outside_path = canonical(&outside);
    write(&outside_path, &format!("secret{NATIVE}"), b"secret");
    let ancestor = temp_path.join("0111");
    let root = ancestor.join("root");
    write(&root, &format!("sub/login{NATIVE}"), b"payload");
    symlink(&outside_path, root.join(format!("sub/link{NATIVE}"))).expect("file symlink");
    symlink(&outside_path, root.join("linkdir")).expect("dir symlink");

    let original = std::fs::metadata(&ancestor)
        .expect("stat ancestor")
        .permissions();
    std::fs::set_permissions(&ancestor, std::fs::Permissions::from_mode(0o111))
        .expect("chmod 0111");
    let _restore = RestoreMode(&ancestor, original);

    if rustix::process::geteuid().is_root() {
        let _ = std::fs::set_permissions(&ancestor, std::fs::Permissions::from_mode(0o755));
        return;
    }
    assert_eq!(
        read_artifact(&root, &format!("sub/login{NATIVE}")).expect("read beneath search-only"),
        b"payload"
    );
    assert_eq!(
        read_artifact(&root, &format!("sub/link{NATIVE}")).expect_err("symlinked leaf"),
        ArtifactPathError::Symlink
    );
    assert_eq!(
        read_artifact(&root, &format!("linkdir/secret{NATIVE}")).expect_err("symlinked dir"),
        ArtifactPathError::Symlink
    );
}

// ---------------------------------------------------------------------------
// Explicit resource budgets and perf
// ---------------------------------------------------------------------------

#[test]
fn render_dimension_and_pixel_caps_are_enforced() {
    let wide = parse_design(&bytes(&json!({
        "schema_version": 1,
        "artboards": [{"id": "b", "width": MAX_RENDER_DIMENSION + 1, "height": 1}]
    })))
    .expect("valid");
    assert_eq!(
        render_png(&wide, None),
        Err(DesignError::Limit {
            what: "render_dimension",
            limit: MAX_RENDER_DIMENSION as usize
        })
    );

    let tall = parse_design(&bytes(&json!({
        "schema_version": 1,
        "artboards": [{"id": "b", "width": 1, "height": MAX_RENDER_DIMENSION + 1}]
    })))
    .expect("valid");
    assert_eq!(
        render_png(&tall, None),
        Err(DesignError::Limit {
            what: "render_dimension",
            limit: MAX_RENDER_DIMENSION as usize
        })
    );

    let area = parse_design(&bytes(&json!({
        "schema_version": 1,
        "artboards": [{"id": "b", "width": 2049, "height": 2048}]
    })))
    .expect("valid");
    assert!(2049usize * 2048 > MAX_RENDER_PIXELS as usize);
    assert_eq!(
        render_png(&area, None),
        Err(DesignError::Limit {
            what: "render_pixels",
            limit: MAX_RENDER_PIXELS as usize
        })
    );

    let union = parse_design(&bytes(&json!({
        "schema_version": 1,
        "artboards": [
            {"id": "a", "x": 0, "y": 0, "width": 2048, "height": 2048},
            {"id": "b", "x": 2048, "y": 0, "width": 2048, "height": 2048}
        ]
    })))
    .expect("valid");
    assert_eq!(
        render_png(&union, None),
        Err(DesignError::Limit {
            what: "render_pixels",
            limit: MAX_RENDER_PIXELS as usize
        })
    );
    let one = render_png(&union, Some("a")).expect("single artboard renders");
    assert_eq!(
        validate_png_asset(&one).expect("valid"),
        PngInfo {
            width: 2048,
            height: 2048
        }
    );
}

// ---------------------------------------------------------------------------
// F346-F348, F352-F353: regression fixtures
// ---------------------------------------------------------------------------

#[test]
fn padded_narrow_frame_keeps_its_width_and_offsets_inner_child() {
    let value = board_with(vec![
        json!({
            "type": "frame", "id": "pad", "width": 2, "height": 10,
            "layout": "row", "padding": 10,
            "children": [{"type": "rect", "id": "inner", "width": 5, "height": 5}]
        }),
        json!({"type": "rect", "id": "next", "width": 5, "height": 5}),
    ]);
    let mut board = value.clone();
    board["artboards"][0]["layout"] = json!("row");
    board["artboards"][0]["gap"] = json!(5);
    let tree = inspect(&parse_design(&bytes(&board)).expect("valid")).artboards;
    assert_eq!(find(&tree, "pad").bounds.width, 2.0);
    assert_eq!(find(&tree, "next").bounds.x, 7.0);
    assert_eq!(find(&tree, "inner").bounds.x, 10.0);
}

#[test]
fn far_artboard_and_child_coordinate_cancel_without_precision_loss() {
    let doc = json!({
        "schema_version": 1,
        "artboards": [{
            "id": "board", "x": -100_000.0, "y": 0, "width": 200_000.0, "height": 10,
            "children": [{"type": "rect", "id": "r", "x": 100_000.003, "y": 0, "width": 1, "height": 1}]
        }]
    });
    let tree = inspect(&parse_design(&bytes(&doc)).expect("valid")).artboards;
    assert!((find(&tree, "r").bounds.x - 0.003).abs() <= 1e-9);
}

#[test]
fn fractional_artboard_viewport_clips_paint_past_the_authored_edge() {
    let bare = json!({
        "schema_version": 1,
        "artboards": [{"id": "board", "x": 0, "y": 0, "width": 1.1, "height": 4}]
    });
    let painted = json!({
        "schema_version": 1,
        "artboards": [{"id": "board", "x": 0, "y": 0, "width": 1.1, "height": 4, "children": [
            {"type": "rect", "id": "r", "x": 1.25, "y": 0, "width": 2, "height": 4, "fill": "#ff0000"}
        ]}]
    });
    let bare_png = render_png(&parse_design(&bytes(&bare)).expect("valid"), None).expect("render");
    let painted_png =
        render_png(&parse_design(&bytes(&painted)).expect("valid"), None).expect("render");
    assert_eq!(bare_png, painted_png);
    assert_eq!(
        validate_png_asset(&painted_png).expect("valid"),
        PngInfo {
            width: 2,
            height: 4
        }
    );
}

#[test]
fn try_inspect_svg_and_png_all_reject_mutated_invalid_designs() {
    let mut noncharacter = parse_design(&bytes(&sample())).expect("valid");
    let Layer::Text(text) = &mut noncharacter.artboards[0].children[1] else {
        panic!("text layer");
    };
    text.text = "\u{FFFE}".to_owned();
    assert!(matches!(
        try_inspect(&noncharacter),
        Err(DesignError::Invalid { .. })
    ));
    assert!(matches!(
        render_svg(&noncharacter, None),
        Err(DesignError::Invalid { .. })
    ));
    assert!(matches!(
        render_png(&noncharacter, None),
        Err(DesignError::Invalid { .. })
    ));

    let mut future = parse_design(&bytes(&sample())).expect("valid");
    future.schema_version = 2;
    assert_eq!(
        try_inspect(&future).map(|i| i.artboards.len()),
        Err(DesignError::UnsupportedSchema(2))
    );
    assert_eq!(
        render_svg(&future, None),
        Err(DesignError::UnsupportedSchema(2))
    );
    assert_eq!(
        render_png(&future, None),
        Err(DesignError::UnsupportedSchema(2))
    );

    let mut over_limit = parse_design(&bytes(&board_with(vec![rect("r0")]))).expect("valid");
    over_limit.artboards[0].children = (0..=MAX_LAYERS)
        .map(|i| {
            Layer::Rect(Rect {
                id: format!("r{i}"),
                x: None,
                y: None,
                width: 1.0,
                height: 1.0,
                fill: None,
                radius: None,
            })
        })
        .collect();
    assert!(matches!(
        try_inspect(&over_limit),
        Err(DesignError::Limit { what: "layers", .. })
    ));
    assert!(matches!(
        render_svg(&over_limit, None),
        Err(DesignError::Limit { what: "layers", .. })
    ));
    assert!(matches!(
        render_png(&over_limit, None),
        Err(DesignError::Limit { what: "layers", .. })
    ));
}

#[test]
fn coincident_far_boards_render_at_the_full_pixel_budget() {
    let doc = json!({
        "schema_version": 1,
        "artboards": [
            {"id": "a", "x": 2048.1, "y": 0, "width": 2048, "height": 2048},
            {"id": "b", "x": 2048.1, "y": 0, "width": 2048, "height": 2048}
        ]
    });
    let png = render_png(&parse_design(&bytes(&doc)).expect("valid"), None).expect("render");
    assert_eq!(
        validate_png_asset(&png).expect("valid"),
        PngInfo {
            width: 2048,
            height: 2048
        }
    );
}

// ---------------------------------------------------------------------------
// F344: paint-work budget integration
// ---------------------------------------------------------------------------

fn overdraw_layers(count: usize) -> Value {
    let layers: Vec<Value> = (0..count)
        .map(|i| {
            json!({
                "type": "rect", "id": format!("r{i}"), "x": 0, "y": 0,
                "width": 2048, "height": 2048, "fill": "#ff000008"
            })
        })
        .collect();
    json!({
        "schema_version": 1,
        "artboards": [{"id": "b", "width": 2048, "height": 2048, "children": layers}]
    })
}

#[test]
fn paint_work_budget_rejects_overdraw_immediately_and_renders_the_exact_ceiling() {
    for count in [100, 5] {
        let doc = parse_design(&bytes(&overdraw_layers(count))).expect("valid");
        let started = Instant::now();
        let result = render_png(&doc, None);
        let elapsed = started.elapsed();
        assert_eq!(
            result,
            Err(DesignError::Limit {
                what: "render_paint_pixels",
                limit: MAX_RENDER_PAINT_PIXELS as usize
            }),
            "{count} overlapping layers"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "{count} overlapping layers rejected in {elapsed:?}, expected immediate"
        );
    }

    let at_ceiling = json!({
        "schema_version": 1,
        "artboards": [{
            "id": "b", "width": 2048, "height": 2048, "fill": "#ffffff",
            "children": [
                {"type": "rect", "id": "r0", "x": 0, "y": 0, "width": 2048, "height": 2048, "fill": "#ff000008"},
                {"type": "rect", "id": "r1", "x": 0, "y": 0, "width": 2048, "height": 2048, "fill": "#00ff0008"},
                {"type": "rect", "id": "r2", "x": 0, "y": 0, "width": 2048, "height": 2048, "fill": "#0000ff08"}
            ]
        }]
    });
    let doc = parse_design(&bytes(&at_ceiling)).expect("valid");
    let started = Instant::now();
    let png = render_png(&doc, None).expect("exact ceiling renders");
    let elapsed = started.elapsed();
    assert_eq!(
        validate_png_asset(&png).expect("valid"),
        PngInfo {
            width: 2048,
            height: 2048
        }
    );
    assert!(
        elapsed <= Duration::from_secs(30),
        "exact ceiling took {elapsed:?}"
    );
}

// ---------------------------------------------------------------------------
// F390: glyph segment and raster SVG byte budgets
// ---------------------------------------------------------------------------

/// Tiny `font_size: 0.1` text on a 100x20 canvas: each `#` is 12 segments in a 0.06 px cell, so
/// paint area stays tiny while glyph subpaths explode. `lines` is one text layer per line.
fn dense_text_design(lines: &[String]) -> Value {
    let children: Vec<Value> = lines
        .iter()
        .enumerate()
        .map(|(i, text)| {
            json!({"type": "text", "id": format!("t{i}"), "x": 0, "y": (i % 160) as f64 * 0.12,
                "text": text, "font_size": 0.1, "fill": "#000000"})
        })
        .collect();
    json!({
        "schema_version": 1,
        "artboards": [{"id": "b", "width": 100, "height": 20, "fill": "#ffffff", "children": children}]
    })
}

fn dense_text_attack() -> Value {
    dense_text_design(&vec!["#".repeat(MAX_TEXT_BYTES); 24])
}

/// Exactly [`MAX_RENDER_GLYPH_SEGMENTS`] visible segments: 2,730 `#` (12 each) plus 8 `-` (1 each),
/// plus `extra` more `-`.
fn dense_text_at_ceiling(extra: usize) -> Value {
    let hashes = "#".repeat(1365);
    let dashes = "-".repeat(8 + extra);
    dense_text_design(&[hashes.clone(), hashes, dashes])
}

#[test]
fn dense_text_attack_is_rejected_before_building_glyph_paths() {
    let raw = bytes(&dense_text_attack());
    assert!(raw.len() < 100 * 1024, "{} B attack", raw.len());
    let doc = parse_design(&raw).expect("valid");
    let started = Instant::now();
    let result = render_png(&doc, None);
    let elapsed = started.elapsed();
    assert_eq!(
        result,
        Err(DesignError::Limit {
            what: "render_glyph_segments",
            limit: MAX_RENDER_GLYPH_SEGMENTS
        })
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "rejected in {elapsed:?}"
    );
}

/// F394: 2,730 `#` (32,760 segments, under the glyph ceiling) at `font_size` 1e-300, where every
/// coordinate prints ~300 digits, so the glyph path passes the SVG byte budget mid-layer.
fn long_coordinate_text() -> Value {
    json!({"schema_version": 1, "artboards": [{"id": "b", "width": 1, "height": 1,
        "children": [{"type": "text", "id": "t", "text": "#".repeat(2730), "font_size": 1e-300}]}]})
}

#[test]
fn long_coordinate_text_is_rejected_at_the_svg_byte_budget() {
    let raw = bytes(&long_coordinate_text());
    assert!(raw.len() < 4 * 1024, "{} B design", raw.len());
    let doc = parse_design(&raw).expect("valid");
    assert_eq!(
        render_png(&doc, None),
        Err(DesignError::Limit {
            what: "render_svg_bytes",
            limit: MAX_RENDER_SVG_BYTES
        })
    );
}

#[test]
fn dense_text_at_the_glyph_segment_ceiling_renders_and_one_more_is_rejected() {
    let at = parse_design(&bytes(&dense_text_at_ceiling(0))).expect("valid");
    let png = render_png(&at, None).expect("exact ceiling renders");
    assert_eq!(
        validate_png_asset(&png).expect("valid"),
        PngInfo {
            width: 100,
            height: 20
        }
    );
    let over = parse_design(&bytes(&dense_text_at_ceiling(1))).expect("valid");
    assert_eq!(
        render_png(&over, None),
        Err(DesignError::Limit {
            what: "render_glyph_segments",
            limit: MAX_RENDER_GLYPH_SEGMENTS
        })
    );
}

// ---------------------------------------------------------------------------
// F345: isolated subprocess perf on combined at-budget fixtures
// ---------------------------------------------------------------------------

const PERF_PROBE_ENV: &str = "AKORT_DESIGN_PERF_PROBE";
const PERF_COMBINED_SVG_WALL: Duration = Duration::from_secs(1);
const PERF_COMBINED_SVG_HEAP: usize = 8 * 1024 * 1024;
const PERF_COMBINED_PNG_WALL: Duration = Duration::from_secs(10);
const PERF_COMBINED_PNG_HEAP: usize = 64 * 1024 * 1024;
const PERF_OVERDRAW_PNG_WALL: Duration = Duration::from_secs(10);
const PERF_OVERDRAW_PNG_HEAP: usize = 64 * 1024 * 1024;
const PERF_DENSE_TEXT_PNG_WALL: Duration = Duration::from_secs(2);
const PERF_DENSE_TEXT_PNG_HEAP: usize = 16 * 1024 * 1024;
const PERF_ATTACK_REJECT_WALL: Duration = Duration::from_millis(500);
const PERF_ATTACK_REJECT_HEAP: usize = 1024 * 1024;
const PERF_SVG_BYTES_REJECT_WALL: Duration = Duration::from_millis(500);
const PERF_SVG_BYTES_REJECT_HEAP: usize = MAX_RENDER_SVG_BYTES + 1024 * 1024;

/// Combined at-budget fixture: 64 artboards on an 8x8 tile of 256x256 boards covering the full
/// 2048x2048 canvas (64 * 65,536 = 4,194,304 board-fill px), 5,000 layers total (16 layers of flex
/// stacks/text per board + ~62 translucent 64x46 rects: 64 * (65,536 + 11,552 + 432 + 62 * 2,944)
/// = 16.64M px, 99.2% of MAX_RENDER_PAINT_PIXELS = 16,777,216), plus a 2048x2048 board with 4
/// overlapping full-screen translucent rects = 4 * 4,194,304 = 16,777,216 px at the exact ceiling.
/// Costs per render: 2048*2048*4 B = 16 MiB pixmap + encode; run in an isolated child process.
#[test]
fn design_perf_probe_child() {
    let Ok(spec) = std::env::var(PERF_PROBE_ENV) else {
        return;
    };
    assert_eq!(spec, "1");
    let raw = combined_at_budget_design();
    assert!(raw.len() <= MAX_ARTIFACT_BYTES, "fixture {} B", raw.len());
    let doc = parse_design(&raw).expect("valid combined fixture");
    assert_eq!(doc.artboards.len(), MAX_ARTBOARDS);

    let heap_before = akort_test_alloc::current();
    akort_test_alloc::reset_peak();
    let started = Instant::now();
    let inspection = inspect(&doc);
    let svg = render_svg(&doc, None).expect("render svg");
    let svg_wall = started.elapsed();
    let svg_heap = akort_test_alloc::peak().saturating_sub(heap_before);
    assert_eq!(inspection.artboards.len(), MAX_ARTBOARDS);
    assert!(!svg.is_empty());

    let heap_before_png = akort_test_alloc::current();
    akort_test_alloc::reset_peak();
    let started = Instant::now();
    let png = render_png(&doc, None).expect("render all boards png");
    let png_wall = started.elapsed();
    let png_heap = akort_test_alloc::peak().saturating_sub(heap_before_png);
    assert_eq!(
        validate_png_asset(&png).expect("valid png"),
        PngInfo {
            width: 2048,
            height: 2048
        }
    );

    let overdraw = parse_design(&bytes(&at_ceiling_overdraw_design())).expect("valid overdraw");
    let heap_before_over = akort_test_alloc::current();
    akort_test_alloc::reset_peak();
    let started = Instant::now();
    let over_png = render_png(&overdraw, None).expect("render overdraw png");
    let over_wall = started.elapsed();
    let over_heap = akort_test_alloc::peak().saturating_sub(heap_before_over);
    assert_eq!(
        validate_png_asset(&over_png).expect("valid png"),
        PngInfo {
            width: 2048,
            height: 2048
        }
    );

    let dense = parse_design(&bytes(&dense_text_at_ceiling(0))).expect("valid dense text");
    let heap_before_dense = akort_test_alloc::current();
    akort_test_alloc::reset_peak();
    let started = Instant::now();
    render_png(&dense, None).expect("render dense text at ceiling");
    let dense_wall = started.elapsed();
    let dense_heap = akort_test_alloc::peak().saturating_sub(heap_before_dense);

    let attack = parse_design(&bytes(&dense_text_attack())).expect("valid attack");
    let heap_before_attack = akort_test_alloc::current();
    akort_test_alloc::reset_peak();
    let started = Instant::now();
    render_png(&attack, None).expect_err("dense text attack rejected");
    let attack_wall = started.elapsed();
    let attack_heap = akort_test_alloc::peak().saturating_sub(heap_before_attack);

    let long = parse_design(&bytes(&long_coordinate_text())).expect("valid long coordinates");
    let heap_before_long = akort_test_alloc::current();
    akort_test_alloc::reset_peak();
    let started = Instant::now();
    let long_result = render_png(&long, None);
    let long_wall = started.elapsed();
    let long_heap = akort_test_alloc::peak().saturating_sub(heap_before_long);
    assert_eq!(
        long_result,
        Err(DesignError::Limit {
            what: "render_svg_bytes",
            limit: MAX_RENDER_SVG_BYTES
        })
    );

    println!(
        "DESIGN_PERF svg_wall_ms={} svg_heap={} png_wall_ms={} png_heap={} overdraw_wall_ms={} overdraw_heap={} \
         dense_wall_ms={} dense_heap={} attack_wall_ms={} attack_heap={} svg_bytes_wall_ms={} svg_bytes_heap={}",
        svg_wall.as_millis(),
        svg_heap,
        png_wall.as_millis(),
        png_heap,
        over_wall.as_millis(),
        over_heap,
        dense_wall.as_millis(),
        dense_heap,
        attack_wall.as_millis(),
        attack_heap,
        long_wall.as_millis(),
        long_heap
    );
}

fn at_ceiling_overdraw_design() -> Value {
    let side = 2048;
    let layers: Vec<Value> = (0..4)
        .map(|i| {
            json!({
                "type": "rect", "id": format!("r{i}"), "x": 0, "y": 0,
                "width": side, "height": side, "fill": "#ff000008"
            })
        })
        .collect();
    json!({
        "schema_version": 1,
        "artboards": [{"id": "b", "width": side, "height": side, "children": layers}]
    })
}

fn combined_at_budget_design() -> Vec<u8> {
    let mut artboards = Vec::with_capacity(MAX_ARTBOARDS);
    let mut remaining = MAX_LAYERS;
    for board in 0..MAX_ARTBOARDS {
        let bx = (board % 8) * 256;
        let by = (board / 8) * 256;
        let layers_for_board = remaining / (MAX_ARTBOARDS - board);
        remaining -= layers_for_board;
        let mut children = Vec::with_capacity(layers_for_board);
        let mut used = 0;
        for g in 0..2 {
            let mut cols = Vec::new();
            for c in 0..2 {
                let mut rects = Vec::new();
                for r in 0..2 {
                    rects.push(json!({
                        "type": "rect", "id": format!("b{board}-g{g}-c{c}-r{r}"),
                        "width": 38, "height": 38, "fill": "#3366ff80", "radius": 3
                    }));
                    used += 1;
                }
                cols.push(json!({
                    "type": "frame", "id": format!("b{board}-g{g}-c{c}"),
                    "width": 38, "height": 78, "layout": "column", "gap": 2, "children": rects
                }));
                used += 1;
            }
            children.push(json!({
                "type": "frame", "id": format!("b{board}-g{g}"),
                "x": 4, "y": 4 + g * 84,
                "width": 84, "height": 78, "layout": "row", "gap": 4, "children": cols
            }));
            used += 1;
        }
        for t in 0..2 {
            children.push(json!({
                "type": "text", "id": format!("b{board}-t{t}"),
                "x": 4 + t * 100, "y": 176,
                "text": "Max", "font_size": 10, "fill": "#000000"
            }));
            used += 1;
        }
        while used < layers_for_board {
            children.push(json!({
                "type": "rect", "id": format!("b{board}-r{used}"),
                "x": 0, "y": 0, "width": 64, "height": 46,
                "fill": "#3366ff80", "radius": 4
            }));
            used += 1;
        }
        artboards.push(json!({
            "id": format!("board-{board}"), "x": bx, "y": by, "width": 256, "height": 256,
            "fill": "#ffffff", "children": children
        }));
    }
    assert_eq!(remaining, 0, "all 5,000 layers allocated");
    serde_json::to_vec(&json!({
        "schema_version": 1,
        "name": "Combined At Budget",
        "tokens": {"colors": {"brand": "#3366ff"}},
        "artboards": artboards
    }))
    .expect("serialize")
}

#[test]
fn perf_combined_at_budget_fixture_stays_within_wall_and_heap_budgets() {
    let output = Command::new(std::env::current_exe().expect("current exe"))
        .args([
            "--exact",
            "design_engine::design_perf_probe_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PERF_PROBE_ENV, "1")
        .output()
        .expect("spawn design perf probe child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "design perf probe child failed: {stdout}{stderr}"
    );
    let line = stdout
        .lines()
        .find_map(|line| line.split_once("DESIGN_PERF ").map(|(_, rest)| rest))
        .unwrap_or_else(|| panic!("probe child did not print metrics: {stdout}{stderr}"));
    let field = |name: &str| -> u64 {
        line.split_whitespace()
            .find_map(|part| part.strip_prefix(name))
            .unwrap_or_else(|| panic!("{name} missing in {line:?}"))
            .parse()
            .expect("numeric metric")
    };
    let svg_wall_ms = field("svg_wall_ms=");
    let svg_heap = field("svg_heap=") as usize;
    let png_wall_ms = field("png_wall_ms=");
    let png_heap = field("png_heap=") as usize;
    let over_wall_ms = field("overdraw_wall_ms=");
    let over_heap = field("overdraw_heap=") as usize;
    let dense_wall_ms = field("dense_wall_ms=");
    let dense_heap = field("dense_heap=") as usize;
    let attack_wall_ms = field("attack_wall_ms=");
    let attack_heap = field("attack_heap=") as usize;
    let svg_bytes_wall_ms = field("svg_bytes_wall_ms=");
    let svg_bytes_heap = field("svg_bytes_heap=") as usize;

    println!(
        "DESIGN_PERF: combined 64-board/5000-layer layout+svg = {svg_wall_ms} ms, heap {svg_heap} B; \
         combined png = {png_wall_ms} ms, heap {png_heap} B; overdraw png = {over_wall_ms} ms, heap {over_heap} B; \
         dense text at glyph ceiling png = {dense_wall_ms} ms, heap {dense_heap} B; \
         dense text attack rejected = {attack_wall_ms} ms, heap {attack_heap} B; \
         svg byte budget rejected = {svg_bytes_wall_ms} ms, heap {svg_bytes_heap} B"
    );

    assert!(svg_wall_ms <= PERF_COMBINED_SVG_WALL.as_millis() as u64);
    assert!(svg_heap <= PERF_COMBINED_SVG_HEAP);
    assert!(png_wall_ms <= PERF_COMBINED_PNG_WALL.as_millis() as u64);
    assert!(png_heap <= PERF_COMBINED_PNG_HEAP);
    assert!(over_wall_ms <= PERF_OVERDRAW_PNG_WALL.as_millis() as u64);
    assert!(over_heap <= PERF_OVERDRAW_PNG_HEAP);
    assert!(dense_wall_ms <= PERF_DENSE_TEXT_PNG_WALL.as_millis() as u64);
    assert!(dense_heap <= PERF_DENSE_TEXT_PNG_HEAP);
    assert!(attack_wall_ms <= PERF_ATTACK_REJECT_WALL.as_millis() as u64);
    assert!(attack_heap <= PERF_ATTACK_REJECT_HEAP);
    assert!(svg_bytes_wall_ms <= PERF_SVG_BYTES_REJECT_WALL.as_millis() as u64);
    assert!(svg_bytes_heap <= PERF_SVG_BYTES_REJECT_HEAP);
}
