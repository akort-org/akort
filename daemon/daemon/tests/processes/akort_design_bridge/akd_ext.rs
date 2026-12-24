// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

fn alt_png_bytes() -> Vec<u8> {
    let doc = parse_design(
        br##"{"schema_version":1,"name":"alt","artboards":[{"id":"b","width":16,"height":16,"fill":"#ef4444","children":[]}]}"##,
    )
    .expect("alt design");
    render_png(&doc, None).expect("alt png")
}

struct LegacyMockEnv {
    _dir: TestDir,
    png_akd: Vec<u8>,
    png_legacy: Vec<u8>,
    log_file: PathBuf,
    mcp_log_file: PathBuf,
    dep_seen_file: PathBuf,
    snap_dump_dir: PathBuf,
    daemon: Arc<AkortDaemon>,
    svc: AkortService,
}

fn setup_legacy_mock(name: &str) -> LegacyMockEnv {
    setup_legacy_mock_with_caps(
        name,
        akort_daemon::design::akd_bridge::DEFAULT_MAX_SNAPSHOT_FILES,
        akort_daemon::design::akd_bridge::DEFAULT_MAX_SNAPSHOT_BYTES,
    )
}

fn setup_legacy_mock_with_caps(name: &str, max_files: usize, max_bytes: usize) -> LegacyMockEnv {
    let dir = TestDir::new(name);
    let png_akd = sample_png_bytes();
    let png_legacy = alt_png_bytes();
    assert_ne!(png_akd, png_legacy);
    let (akd_png, legacy_png, meta_file) = (
        dir.path().join("akd.png"),
        dir.path().join("legacy.png"),
        dir.path().join("meta.xml"),
    );
    fs::write(&akd_png, &png_akd).expect("akd png");
    fs::write(&legacy_png, &png_legacy).expect("legacy png");
    fs::write(&meta_file, DEFAULT_META_XML).expect("meta");
    let log_file = dir.path().join("calls.log");
    let mcp_log_file = dir.path().join("mcp.log");
    let dep_seen_file = dir.path().join("dep_seen.log");
    let snap_dump_dir = dir.path().join("snap_dump");
    fs::create_dir_all(&snap_dump_dir).expect("snap_dump");
    let script = format!(
        r##"#!/bin/sh
set -eu
ROOT=""; CMD=""; OUT=""; FILE=""
while [ $# -gt 0 ]; do
  case "$1" in
    --root) ROOT="$2"; shift 2 ;;
    --json) shift ;;
    import|render|check|tokens|mcp) CMD="$1"; shift; FILE="${{1:-}}"; [ $# -gt 0 ] && shift ;;
    -o|--out) OUT="$2"; shift 2 ;;
    -f|--format|-s|--scale|--max-edge|--node) shift 2 ;;
    *) shift ;;
  esac
done
printf '%s|%s|%s\n' "$CMD" "$ROOT" "$FILE" >> '{}'
case "$FILE" in
  *.akd|*.AKD)
    printf "error[LinkError]: link error: module path '%s' must end with '.akdesign'\n" "$FILE" >&2
    exit 1
    ;;
esac
if [ "$CMD" = "render" ] && [ -f "$ROOT/$FILE" ]; then
  BAD_USE=$(grep -E '^[[:space:]]*use[[:space:]]+"[^"]*"' "$ROOT/$FILE" | grep -E '\.(akd|AKD|foo)"' | head -n 1 || true)
  if [ -n "$BAD_USE" ]; then
    BAD_PATH=$(printf '%s' "$BAD_USE" | sed -n 's/.*use[[:space:]]*"\([^"]*\)".*/\1/p')
    printf "error[LinkError]: link error: module path '%s' must end with '.akdesign'\n" "$BAD_PATH" >&2
    exit 1
  fi
fi
case "$CMD" in
  render)
    rm -rf '{}'/*
    cp -R "$ROOT"/. '{}'
    if [ -f "$ROOT/tokens/theme.akdesign" ]; then printf 'yes\n' >> '{}'; fi
    if grep -q 'LEGACY_MARKER' "$ROOT/$FILE" 2>/dev/null; then
      cp '{}' "$OUT"
    else
      cp '{}' "$OUT"
    fi
    printf '{{"width":640,"height":480,"diagnostics":["ok"]}}\n'
    ;;
  check) {check_cmd} ;;
  tokens) printf '{{"values":{{"Color.primary":"#3B82F6"}}}}\n' ;;
  mcp)
    while IFS= read -r _line; do printf '%s\n' "$_line" >> '{}'; done
    XML=$(sed 's/"/\\"/g' '{}')
    printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2025-03-26"}}}}\n'
    printf '{{"jsonrpc":"2.0","id":2,"result":{{"structuredContent":{{"xml":"%s"}}}}}}\n' "$XML"
    ;;
  *) exit 2 ;;
esac
"##,
        log_file.display(),
        snap_dump_dir.display(),
        snap_dump_dir.display(),
        dep_seen_file.display(),
        legacy_png.display(),
        akd_png.display(),
        mcp_log_file.display(),
        meta_file.display(),
        check_cmd = default_check_cmd(),
    );
    let bin = write_exec(dir.path(), "mock-legacy-akd", &script);
    let mut cfg = AkortDesignBridgeConfig::default()
        .with_binary_path(&bin)
        .with_timeout(Duration::from_secs(15));
    cfg.max_snapshot_files = max_files;
    cfg.max_snapshot_bytes = max_bytes;
    let daemon = open_with_bridge(&dir, cfg);
    let svc = AkortService::new(daemon.clone());
    LegacyMockEnv {
        _dir: dir,
        png_akd,
        png_legacy,
        log_file,
        mcp_log_file,
        dep_seen_file,
        snap_dump_dir,
        daemon,
        svc,
    }
}

#[tokio::test]
async fn native_akd_workspace_preview_passes_akd_directly() {
    let env = setup_mock("akd-ext-native");
    let ws = TestDir::new("akd-ext-native-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir");
    fs::write(
        ws.path().join("screens/hero.akd"),
        "frame Hero { size: 640x480 }\n",
    )
    .expect("write akd");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let resp = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/hero.akd".into()),
        "",
        "Hero",
    )
    .await
    .expect("native akd render");
    assert!(resp.unavailable_reason.is_empty(), "{resp:?}");
    assert_eq!(
        fetch_png(
            &env.svc,
            &env.daemon,
            &resp.png_artifact_id,
            &resp.png_sha256,
        )
        .await,
        env.png
    );
    let log = fs::read_to_string(&env.log_file).expect("calls log");
    let lines: Vec<Vec<&str>> = log.lines().map(|l| l.split('|').collect()).collect();
    assert_eq!(lines.len(), 4, "expected render/check/tokens/mcp: {log}");
    for (parts, expected_cmd) in lines.iter().zip(["render", "check", "tokens", "mcp"]) {
        assert_eq!(parts[0], expected_cmd);
        let expected_arg = if expected_cmd == "mcp" {
            ""
        } else {
            "screens/hero.akd"
        };
        assert_eq!(parts[2], expected_arg, "must not alias on native CLI");
    }
    assert!(!ws.path().join("screens/hero.akdesign").exists());
    shutdown(env.daemon);
}

#[tokio::test]
async fn legacy_cli_falls_back_via_snapshot_alias_without_touching_workspace() {
    let env = setup_legacy_mock("akd-ext-legacy");
    let ws = TestDir::new("akd-ext-legacy-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir screens");
    fs::create_dir_all(ws.path().join("tokens")).expect("mkdir tokens");
    let hero_src = concat!(
        "use \"tokens/theme.akd\"\n",
        "use \"tokens/theme.akd\" as tok\n",
        "// use \"tokens/theme.akd\"\n",
        "artboard \"tokens/theme.akd\" id=\"hero\" {\n",
        "  text \"use \\\"tokens/theme.akd\\\"\" id=\"hero.lbl\"\n",
        "}\n",
    );
    fs::write(ws.path().join("screens/hero.akd"), hero_src).expect("write hero.akd");
    fs::write(
        ws.path().join("tokens/theme.akd"),
        "tokens \"Theme\" { color bg = #3b82f6 }\n",
    )
    .expect("write theme.akd");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let resp = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/hero.akd".into()),
        "",
        "Hero",
    )
    .await
    .expect("legacy fallback render");
    assert!(resp.unavailable_reason.is_empty(), "{resp:?}");
    assert_eq!(
        fetch_png(
            &env.svc,
            &env.daemon,
            &resp.png_artifact_id,
            &resp.png_sha256,
        )
        .await,
        env.png_akd
    );
    let log = fs::read_to_string(&env.log_file).expect("calls log");
    let lines: Vec<Vec<&str>> = log.lines().map(|l| l.split('|').collect()).collect();
    assert_eq!(
        lines.len(),
        5,
        "expected initial render + retry + check/tokens/mcp: {log}"
    );
    assert_eq!((lines[0][0], lines[0][2]), ("render", "screens/hero.akd"));
    for (parts, expected_cmd) in lines[1..].iter().zip(["render", "check", "tokens", "mcp"]) {
        assert_eq!(parts[0], expected_cmd);
        let expected_arg = if expected_cmd == "mcp" {
            ""
        } else {
            "screens/hero.akdesign"
        };
        assert_eq!(parts[2], expected_arg);
    }
    let mcp_log = fs::read_to_string(&env.mcp_log_file).expect("mcp log");
    assert!(
        mcp_log.contains("\"file\":\"screens/hero.akdesign\""),
        "mcp must inspect aliased entry file: {mcp_log}"
    );
    assert!(
        env.dep_seen_file.exists(),
        "secondary .akd dependency must be aliased to .akdesign in snapshot"
    );
    let dumped_hero =
        fs::read_to_string(env.snap_dump_dir.join("screens/hero.akdesign")).expect("dumped hero");
    assert!(
        dumped_hero.contains("use \"tokens/theme.akdesign\"\n"),
        "{dumped_hero}"
    );
    assert!(
        dumped_hero.contains("use \"tokens/theme.akdesign\" as tok\n"),
        "{dumped_hero}"
    );
    assert!(
        dumped_hero.contains("// use \"tokens/theme.akd\"\n"),
        "{dumped_hero}"
    );
    assert!(
        dumped_hero.contains("artboard \"tokens/theme.akd\" id=\"hero\""),
        "{dumped_hero}"
    );
    assert!(
        dumped_hero.contains("text \"use \\\"tokens/theme.akd\\\"\" id=\"hero.lbl\""),
        "{dumped_hero}"
    );
    assert!(!env.snap_dump_dir.join("screens/hero.akd").exists());
    assert!(!env.snap_dump_dir.join("tokens/theme.akd").exists());
    assert!(!ws.path().join("screens/hero.akdesign").exists());
    assert!(!ws.path().join("tokens/theme.akdesign").exists());
    assert_eq!(
        fs::read_to_string(ws.path().join("screens/hero.akd")).expect("ws hero"),
        hero_src
    );
    shutdown(env.daemon);
}

#[tokio::test]
async fn legacy_cli_akdesign_entry_importing_akd_retries_and_succeeds() {
    let env = setup_legacy_mock("akd-ext-akdesign-entry");
    let ws = TestDir::new("akd-ext-akdesign-entry-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir screens");
    fs::create_dir_all(ws.path().join("tokens")).expect("mkdir tokens");
    let main_src = "use \"tokens/theme.akd\"\nartboard \"Main\" id=\"main\" {}\n";
    fs::write(ws.path().join("screens/main.akdesign"), main_src).expect("write main");
    fs::write(
        ws.path().join("tokens/theme.akd"),
        "tokens \"Theme\" { color bg = #111 }\n",
    )
    .expect("write theme.akd");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let resp = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/main.akdesign".into()),
        "",
        "Main",
    )
    .await
    .expect("akdesign entry retry");
    assert!(resp.unavailable_reason.is_empty(), "{resp:?}");
    let log = fs::read_to_string(&env.log_file).expect("calls log");
    let lines: Vec<Vec<&str>> = log.lines().map(|l| l.split('|').collect()).collect();
    assert_eq!(lines.len(), 5, "expected retry for .akdesign entry: {log}");
    for (parts, expected_cmd) in lines
        .iter()
        .zip(["render", "render", "check", "tokens", "mcp"])
    {
        assert_eq!(parts[0], expected_cmd);
        let expected_arg = if expected_cmd == "mcp" {
            ""
        } else {
            "screens/main.akdesign"
        };
        assert_eq!(parts[2], expected_arg);
    }
    let dumped_main =
        fs::read_to_string(env.snap_dump_dir.join("screens/main.akdesign")).expect("dumped main");
    assert!(
        dumped_main.contains("use \"tokens/theme.akdesign\""),
        "{dumped_main}"
    );
    assert!(!env.snap_dump_dir.join("tokens/theme.akd").exists());
    assert_eq!(
        fs::read_to_string(ws.path().join("screens/main.akdesign")).expect("ws main"),
        main_src
    );
    assert!(!ws.path().join("tokens/theme.akdesign").exists());
    shutdown(env.daemon);
}

#[tokio::test]
async fn legacy_cli_dep_collision_preserves_implicit_alias_and_sibling() {
    let env = setup_legacy_mock("akd-ext-dep-collision");
    let ws = TestDir::new("akd-ext-dep-collision-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir screens");
    fs::create_dir_all(ws.path().join("tokens")).expect("mkdir tokens");
    let hero_src = concat!(
        "use \"tokens/theme.akd\"\n",
        "use \"tokens/theme.akd\" as tok\n",
        "use \"./tokens/theme.akd\" /* keep */ as \"custom\"\n",
        "artboard \"tokens/theme.akd\" id=\"hero\" {}\n",
    );
    fs::write(ws.path().join("screens/hero.akd"), hero_src).expect("write hero.akd");
    fs::write(
        ws.path().join("tokens/theme.akd"),
        "tokens \"ThemeAkd\" { color bg = #111 }\n",
    )
    .expect("write theme.akd");
    fs::write(
        ws.path().join("tokens/theme.akdesign"),
        "tokens \"ThemeLegacy\" { /* LEGACY_MARKER */ }\n",
    )
    .expect("write theme.akdesign");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let resp = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/hero.akd".into()),
        "",
        "Hero",
    )
    .await
    .expect("dep collision render");
    assert!(resp.unavailable_reason.is_empty(), "{resp:?}");
    let dumped_hero =
        fs::read_to_string(env.snap_dump_dir.join("screens/hero.akdesign")).expect("dumped hero");
    assert!(
        dumped_hero.contains("use \"tokens/theme-akd-compat-1.akdesign\" as \"theme\"\n"),
        "implicit alias must be preserved on collision: {dumped_hero}"
    );
    assert!(
        dumped_hero.contains("use \"tokens/theme-akd-compat-1.akdesign\" as tok\n"),
        "explicit alias must stay intact: {dumped_hero}"
    );
    assert!(
        dumped_hero
            .contains("use \"tokens/theme-akd-compat-1.akdesign\" /* keep */ as \"custom\"\n"),
        "commented explicit string alias must stay intact: {dumped_hero}"
    );
    assert!(
        dumped_hero.contains("artboard \"tokens/theme.akd\" id=\"hero\""),
        "artboard title must not be rewritten: {dumped_hero}"
    );
    let dumped_sibling = fs::read_to_string(env.snap_dump_dir.join("tokens/theme.akdesign"))
        .expect("dumped sibling");
    assert!(dumped_sibling.contains("LEGACY_MARKER"), "{dumped_sibling}");
    assert!(
        env.snap_dump_dir
            .join("tokens/theme-akd-compat-1.akdesign")
            .is_file()
    );
    assert!(!env.snap_dump_dir.join("tokens/theme.akd").exists());
    assert!(
        !ws.path()
            .join("tokens/theme-akd-compat-1.akdesign")
            .exists()
    );
    shutdown(env.daemon);
}

#[tokio::test]
async fn legacy_cli_compat_rewrite_charges_snapshot_byte_budget() {
    let hero_src = "use \"tokens/theme.akd\"\nartboard \"Hero\" id=\"h\" {}\n";
    let theme_akd = "tokens \"A\" { color c = #111 }\n";
    let theme_akd_legacy = "tokens \"B\" { color c = #222 }\n";
    let initial_bytes = hero_src.len() + theme_akd.len() + theme_akd_legacy.len();

    let env_tight = setup_legacy_mock_with_caps("akd-ext-budget-tight", 16, initial_bytes + 8);
    let ws = TestDir::new("akd-ext-budget-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir screens");
    fs::create_dir_all(ws.path().join("tokens")).expect("mkdir tokens");
    fs::write(ws.path().join("screens/hero.akd"), hero_src).expect("write hero.akd");
    fs::write(ws.path().join("tokens/theme.akd"), theme_akd).expect("write theme.akd");
    fs::write(ws.path().join("tokens/theme.akdesign"), theme_akd_legacy)
        .expect("write theme.akdesign");
    bind_project_root(&env_tight.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let resp = render(
        &env_tight.svc,
        &env_tight.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/hero.akd".into()),
        "",
        "Hero",
    )
    .await
    .expect("tight budget returns unavailable");
    assert!(
        resp.unavailable_reason.contains("snapshot budget")
            && resp.unavailable_reason.contains("bytes"),
        "expected snapshot byte budget error: {resp:?}"
    );
    shutdown(env_tight.daemon);

    let env_ok = setup_legacy_mock_with_caps("akd-ext-budget-ok", 16, initial_bytes + 256);
    bind_project_root(&env_ok.daemon, ids::PROJECT_ATLAS, ws.path()).await;
    let ok_resp = render(
        &env_ok.svc,
        &env_ok.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/hero.akd".into()),
        "",
        "Hero",
    )
    .await
    .expect("ample budget succeeds");
    assert!(ok_resp.unavailable_reason.is_empty(), "{ok_resp:?}");
    shutdown(env_ok.daemon);
}

#[tokio::test]
async fn legacy_cli_does_not_retry_when_snapshot_has_no_akd_files() {
    let env = setup_legacy_mock("akd-ext-no-akd-no-retry");
    let ws = TestDir::new("akd-ext-no-akd-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir screens");
    fs::write(
        ws.path().join("screens/main.akdesign"),
        "use \"tokens/missing.foo\"\nartboard \"Main\" id=\"m\" {}\n",
    )
    .expect("write main.akdesign");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let resp = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/main.akdesign".into()),
        "",
        "Main",
    )
    .await
    .expect("no retry returns unavailable");
    assert!(!resp.unavailable_reason.is_empty(), "{resp:?}");
    let log = fs::read_to_string(&env.log_file).expect("calls log");
    assert_eq!(
        log.lines().count(),
        1,
        "must not retry without .akd files: {log}"
    );
    shutdown(env.daemon);
}

#[tokio::test]
async fn real_cli_linked_akd_smoke_check() {
    let bin = Path::new("/projects/akort-design/target/debug/akort-design");
    if !bin.is_file() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(bin)
            .map(|m| m.permissions().mode() & 0o111 == 0)
            .unwrap_or(true)
        {
            return;
        }
    }
    let dir = TestDir::new("akd-ext-real-cli");
    let ws = TestDir::new("akd-ext-real-cli-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir screens");
    fs::create_dir_all(ws.path().join("tokens")).expect("mkdir tokens");
    fs::write(ws.path().join("akdesign.toml"), "name = \"AkdSmoke\"\n").expect("manifest");
    fs::write(
        ws.path().join("tokens/theme.akd"),
        "tokens \"Theme\" {\n  color bg.surface = #0f1115\n}\n",
    )
    .expect("theme.akd");
    fs::write(
        ws.path().join("screens/linked.akd"),
        "use \"tokens/theme.akd\"\n\nartboard \"Home\" id=\"home\" w=64 h=64 fill=$theme.bg.surface {\n  rect \"Card\" id=\"home.card\" w=20 h=20 fill=#3b82f6\n}\n",
    )
    .expect("linked.akd");

    let daemon = open_with_bridge(
        &dir,
        AkortDesignBridgeConfig::default()
            .with_binary_path(bin)
            .with_timeout(Duration::from_secs(30)),
    );
    let svc = AkortService::new(daemon.clone());
    bind_project_root(&daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let resp = render(
        &svc,
        &daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/linked.akd".into()),
        "",
        "Linked",
    )
    .await
    .expect("real cli render");
    assert!(resp.unavailable_reason.is_empty(), "{resp:?}");
    assert!(resp.check_passed, "expected check_passed: {resp:?}");
    assert_eq!(resp.error_count, 0, "expected 0 errors: {resp:?}");
    let png = fetch_png(&svc, &daemon, &resp.png_artifact_id, &resp.png_sha256).await;
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "expected valid PNG");
    assert!(!ws.path().join("screens/linked.akdesign").exists());
    assert!(!ws.path().join("tokens/theme.akdesign").exists());
    shutdown(daemon);
}

#[tokio::test]
async fn legacy_cli_collision_safety_renders_akd_without_clobbering_sibling() {
    let env = setup_legacy_mock("akd-ext-collision");
    let ws = TestDir::new("akd-ext-collision-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir screens");
    fs::write(
        ws.path().join("screens/hero.akd"),
        "frame HeroAkd { /* AKD_MARKER */ }\n",
    )
    .expect("write akd");
    fs::write(
        ws.path().join("screens/hero.akdesign"),
        "frame HeroLegacy { /* LEGACY_MARKER */ }\n",
    )
    .expect("write legacy sibling");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let resp = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/hero.akd".into()),
        "",
        "Hero",
    )
    .await
    .expect("collision fallback render");
    assert!(resp.unavailable_reason.is_empty(), "{resp:?}");
    let fetched = fetch_png(
        &env.svc,
        &env.daemon,
        &resp.png_artifact_id,
        &resp.png_sha256,
    )
    .await;
    assert_eq!(
        fetched, env.png_akd,
        "must render hero.akd, not sibling hero.akdesign"
    );
    assert_ne!(fetched, env.png_legacy);

    let log = fs::read_to_string(&env.log_file).expect("calls log");
    let lines: Vec<Vec<&str>> = log.lines().map(|l| l.split('|').collect()).collect();
    assert_eq!(lines.len(), 5, "expected 5 calls: {log}");
    assert_eq!((lines[0][0], lines[0][2]), ("render", "screens/hero.akd"));
    for (parts, expected_cmd) in lines[1..].iter().zip(["render", "check", "tokens", "mcp"]) {
        assert_eq!(parts[0], expected_cmd);
        let expected_arg = if expected_cmd == "mcp" {
            ""
        } else {
            "screens/hero-akd-compat-1.akdesign"
        };
        assert_eq!(parts[2], expected_arg);
    }
    let mcp_log = fs::read_to_string(&env.mcp_log_file).expect("mcp log");
    assert!(
        mcp_log.contains("\"file\":\"screens/hero-akd-compat-1.akdesign\""),
        "mcp must inspect collision-safe compat alias: {mcp_log}"
    );
    let real_sibling =
        fs::read_to_string(ws.path().join("screens/hero.akdesign")).expect("real sibling");
    assert!(real_sibling.contains("LEGACY_MARKER"));
    assert!(
        !ws.path()
            .join("screens/hero-akd-compat-1.akdesign")
            .exists()
    );
    shutdown(env.daemon);
}

#[tokio::test]
async fn akd_dependency_change_invalidates_cached_preview() {
    let env = setup_mock("akd-ext-dep-cache");
    let ws = TestDir::new("akd-ext-dep-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir screens");
    fs::create_dir_all(ws.path().join("tokens")).expect("mkdir tokens");
    fs::write(
        ws.path().join("screens/hero.akd"),
        "import \"../tokens/theme.akd\"\nframe Hero { size: 320x240 }\n",
    )
    .expect("write screen");
    fs::write(ws.path().join("tokens/theme.akd"), "token c = #111\n").expect("write dep");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let src = || Source::WorkspacePath("screens/hero.akd".into());
    let r1 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src(), "", "")
        .await
        .expect("r1");
    let r2 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src(), "", "")
        .await
        .expect("r2");
    assert!(!r1.cache_hit && r2.cache_hit);

    fs::write(ws.path().join("tokens/theme.akd"), "token c = #fff\n").expect("edit dep");
    let r3 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src(), "", "")
        .await
        .expect("r3");
    assert!(!r3.cache_hit);
    assert_ne!(r1.content_sha256, r3.content_sha256);
    assert_eq!(
        fs::read_to_string(&env.count_file)
            .expect("count")
            .lines()
            .count(),
        2
    );
    shutdown(env.daemon);
}

#[tokio::test]
async fn invalid_akd_paths_rejected_with_invalid_argument() {
    let env = setup_mock("akd-ext-invalid");
    let ws = TestDir::new("akd-ext-invalid-ws");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    for bad in [".akd", "dir/.akd", ".AKD", "dir/.AKD"] {
        let err = render(
            &env.svc,
            &env.daemon,
            ids::PROJECT_ATLAS,
            Source::WorkspacePath(bad.into()),
            "",
            "",
        )
        .await
        .expect_err(bad);
        assert_eq!(err.code(), Code::InvalidArgument, "{bad}: {err}");
        assert!(
            err.message().contains(".akd, .akdesign, or .fig"),
            "{bad}: unexpected message: {}",
            err.message()
        );
    }
    shutdown(env.daemon);
}

#[tokio::test]
async fn legacy_cli_utf8_asset_filenames_do_not_panic() {
    let env = setup_legacy_mock("akd-ext-utf8-assets");
    let ws = TestDir::new("akd-ext-utf8-assets-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir screens");
    fs::create_dir_all(ws.path().join("tokens")).expect("mkdir tokens");
    fs::create_dir_all(ws.path().join("assets")).expect("mkdir assets");
    fs::write(ws.path().join("assets/école.png"), b"\x89PNG").expect("école.png");
    fs::write(ws.path().join("tokens/café.png"), b"\x89PNG").expect("café.png");
    fs::write(
        ws.path().join("tokens/theme.akd"),
        "tokens \"Theme\" { color bg = #111 }\n",
    )
    .expect("theme.akd");
    fs::write(
        ws.path().join("screens/hero.akd"),
        "use \"tokens/theme.akd\"\nartboard \"Hero\" id=\"h\" {}\n",
    )
    .expect("hero.akd");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let resp = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/hero.akd".into()),
        "",
        "Hero",
    )
    .await
    .expect("legacy fallback with utf8 asset filenames");
    assert!(resp.unavailable_reason.is_empty(), "{resp:?}");
    assert_eq!(
        fetch_png(
            &env.svc,
            &env.daemon,
            &resp.png_artifact_id,
            &resp.png_sha256,
        )
        .await,
        env.png_akd
    );
    shutdown(env.daemon);
}

#[tokio::test]
async fn legacy_cli_remaps_fig_envelope_sidecars() {
    let env = setup_legacy_mock("akd-ext-sidecar");
    let ws = TestDir::new("akd-ext-sidecar-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir screens");
    fs::write(ws.path().join("screens/hero.akd"), "frame Hero {}\n").expect("hero.akd");
    fs::write(
        ws.path().join("screens/hero.akd.fig-envelope.json"),
        r#"{"origin":"akd"}"#,
    )
    .expect("hero.akd sidecar");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let resp = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/hero.akd".into()),
        "",
        "Hero",
    )
    .await
    .expect("sidecar remap");
    assert!(resp.unavailable_reason.is_empty(), "{resp:?}");
    assert_eq!(
        fs::read_to_string(
            env.snap_dump_dir
                .join("screens/hero.akdesign.fig-envelope.json")
        )
        .expect("remapped sidecar"),
        r#"{"origin":"akd"}"#
    );
    assert!(
        !env.snap_dump_dir
            .join("screens/hero.akd.fig-envelope.json")
            .exists()
    );
    assert!(
        ws.path()
            .join("screens/hero.akd.fig-envelope.json")
            .is_file()
    );
    assert!(
        !ws.path()
            .join("screens/hero.akdesign.fig-envelope.json")
            .exists()
    );

    fs::write(
        ws.path().join("screens/hero.akdesign"),
        "frame HeroLegacy { /* LEGACY_MARKER */ }\n",
    )
    .expect("sibling hero.akdesign");
    fs::write(
        ws.path().join("screens/hero.akdesign.fig-envelope.json"),
        r#"{"origin":"legacy"}"#,
    )
    .expect("sibling sidecar");
    let resp_collision = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/hero.akd".into()),
        "",
        "HeroCollision",
    )
    .await
    .expect("sidecar collision remap");
    assert!(
        resp_collision.unavailable_reason.is_empty(),
        "{resp_collision:?}"
    );
    assert_eq!(
        fs::read_to_string(
            env.snap_dump_dir
                .join("screens/hero-akd-compat-1.akdesign.fig-envelope.json")
        )
        .expect("collision remapped sidecar"),
        r#"{"origin":"akd"}"#
    );
    assert_eq!(
        fs::read_to_string(
            env.snap_dump_dir
                .join("screens/hero.akdesign.fig-envelope.json")
        )
        .expect("sibling sidecar kept"),
        r#"{"origin":"legacy"}"#
    );
    assert!(
        !env.snap_dump_dir
            .join("screens/hero.akd.fig-envelope.json")
            .exists()
    );
    assert!(
        !ws.path()
            .join("screens/hero-akd-compat-1.akdesign.fig-envelope.json")
            .exists()
    );
    shutdown(env.daemon);
}

#[tokio::test]
async fn legacy_cli_compat_exact_file_and_byte_budget_succeeds() {
    let hero_src = "use \"tokens/theme.akd\"\nartboard \"Hero\" id=\"h\" {}\n";
    let theme_src = "tokens \"Theme\" { color bg = #111 }\n";
    let final_hero_len = "use \"tokens/theme.akdesign\"\nartboard \"Hero\" id=\"h\" {}\n".len();
    let exact_bytes = final_hero_len + theme_src.len();

    let env = setup_legacy_mock_with_caps("akd-ext-exact-caps", 2, exact_bytes);
    let ws = TestDir::new("akd-ext-exact-caps-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir screens");
    fs::create_dir_all(ws.path().join("tokens")).expect("mkdir tokens");
    fs::write(ws.path().join("screens/hero.akd"), hero_src).expect("hero.akd");
    fs::write(ws.path().join("tokens/theme.akd"), theme_src).expect("theme.akd");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let resp = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/hero.akd".into()),
        "",
        "Hero",
    )
    .await
    .expect("exact caps render");
    assert!(resp.unavailable_reason.is_empty(), "{resp:?}");
    shutdown(env.daemon);
}

#[tokio::test]
async fn real_cli_linked_akd_with_same_stem_sibling_passes_check() {
    let bin = Path::new("/projects/akort-design/target/debug/akort-design");
    if !bin.is_file() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(bin)
            .map(|m| m.permissions().mode() & 0o111 == 0)
            .unwrap_or(true)
        {
            return;
        }
    }
    let dir = TestDir::new("akd-ext-real-cli-collision");
    let ws = TestDir::new("akd-ext-real-cli-collision-ws");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir screens");
    fs::create_dir_all(ws.path().join("tokens")).expect("mkdir tokens");
    fs::write(ws.path().join("akdesign.toml"), "name = \"AkdCollision\"\n").expect("manifest");
    fs::write(
        ws.path().join("tokens/theme.akd"),
        "tokens \"Theme\" {\n  color bg.surface = #0f1115\n}\n",
    )
    .expect("theme.akd");
    fs::write(
        ws.path().join("tokens/theme.akdesign"),
        "tokens \"ThemeLegacy\" {\n  color bg.surface = #ef4444\n}\n",
    )
    .expect("theme.akdesign");
    fs::write(
        ws.path().join("screens/linked.akd"),
        "use \"tokens/theme.akd\"\n\nartboard \"Home\" id=\"home\" w=64 h=64 fill=$theme.bg.surface {\n  rect \"Card\" id=\"home.card\" w=20 h=20 fill=#3b82f6\n}\n",
    )
    .expect("linked.akd");
    fs::write(
        ws.path().join("screens/linked.akdesign"),
        "artboard \"Legacy\" id=\"legacy\" w=64 h=64 fill=#ef4444 {}\n",
    )
    .expect("linked.akdesign");

    let daemon = open_with_bridge(
        &dir,
        AkortDesignBridgeConfig::default()
            .with_binary_path(bin)
            .with_timeout(Duration::from_secs(30)),
    );
    let svc = AkortService::new(daemon.clone());
    bind_project_root(&daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let resp = render(
        &svc,
        &daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/linked.akd".into()),
        "",
        "LinkedCollision",
    )
    .await
    .expect("real cli collision render");
    assert!(resp.unavailable_reason.is_empty(), "{resp:?}");
    assert!(resp.check_passed, "expected check_passed: {resp:?}");
    assert_eq!(resp.error_count, 0, "expected 0 errors: {resp:?}");
    let png = fetch_png(&svc, &daemon, &resp.png_artifact_id, &resp.png_sha256).await;
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "expected valid PNG");
    assert!(
        !ws.path()
            .join("screens/linked-akd-compat-1.akdesign")
            .exists()
    );
    assert!(
        !ws.path()
            .join("tokens/theme-akd-compat-1.akdesign")
            .exists()
    );
    shutdown(daemon);
}
