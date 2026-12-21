// SPDX-License-Identifier: AGPL-3.0-only
#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon::design::akd_bridge::AkortDesignBridgeConfig;
use akort_daemon::design::engine::{parse_design, render_png};
use akort_daemon::fixture::ids;
use akort_daemon::server::AkortService;
use akort_daemon::v1::artifact_service_server::ArtifactService;
use akort_daemon::v1::render_design_preview_request::Source;
use akort_daemon::{AkortDaemon, DaemonConfig, v1};
use tokio_stream::StreamExt;
use tonic::Code;

use crate::common::{TestDir, clock, local, owner_request, shutdown};

const DEFAULT_META_XML: &str = r#"<document name="Hero Doc"><page id="p1" name="Page 1"><frame id="hero" name="Hero" x="0" y="0" width="640" height="480"/></page></document>"#;

struct RestoreModeGuard(PathBuf);

impl Drop for RestoreModeGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

fn sample_png_bytes() -> Vec<u8> {
    let doc = parse_design(
        br##"{"schema_version":1,"name":"fixture","artboards":[{"id":"b","width":32,"height":24,"fill":"#3b82f6","children":[]}]}"##,
    )
    .expect("fixture design");
    render_png(&doc, None).expect("fixture png")
}

fn write_exec(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

struct MockEnv {
    _dir: TestDir,
    png: Vec<u8>,
    log_file: PathBuf,
    count_file: PathBuf,
    daemon: Arc<AkortDaemon>,
    svc: AkortService,
}

fn setup_mock_with_check(name: &str, check_cmd: &str) -> MockEnv {
    let dir = TestDir::new(name);
    let png = sample_png_bytes();
    let (fixture_png, meta_file) = (dir.path().join("fixture.png"), dir.path().join("meta.xml"));
    fs::write(&fixture_png, &png).expect("png");
    fs::write(&meta_file, DEFAULT_META_XML).expect("meta");
    let (log_file, count_file) = (dir.path().join("calls.log"), dir.path().join("renders.log"));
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
HAS_ASSET=0
if [ -n "$ROOT" ] && [ -f "$ROOT/assets/hero.jpg" ]; then HAS_ASSET=1; fi
printf '%s|%s|%s|%s\n' "$CMD" "$ROOT" "$FILE" "$HAS_ASSET" >> '{}'
case "$CMD" in
  import) printf 'frame Imported {{ size: 640x480 }}\n' > "$OUT"; printf '{{"applied_writes":1}}\n' ;;
  render) printf '1\n' >> '{}'; cp '{}' "$OUT"; printf '{{"width":640,"height":480}}\n' ;;
  check) {check_cmd} ;;
  tokens) printf '{{"values":{{}}}}\n' ;;
  mcp)
    while IFS= read -r _line; do :; done
    XML=$(sed 's/"/\\"/g' '{}')
    printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2025-03-26"}}}}\n'
    printf '{{"jsonrpc":"2.0","id":2,"result":{{"structuredContent":{{"xml":"%s"}}}}}}\n' "$XML"
    ;;
  *) exit 2 ;;
esac
"##,
        log_file.display(),
        count_file.display(),
        fixture_png.display(),
        meta_file.display()
    );
    let bin = write_exec(dir.path(), "mock-akd", &script);
    let bridge = AkortDesignBridgeConfig::default()
        .with_binary_path(&bin)
        .with_timeout(Duration::from_secs(15));
    let cfg = DaemonConfig::new(dir.path())
        .with_clock(clock())
        .with_atlas_seed()
        .with_akd_bridge(bridge);
    let daemon = AkortDaemon::open(cfg).expect("open daemon");
    let svc = AkortService::new(daemon.clone());
    MockEnv {
        _dir: dir,
        png,
        log_file,
        count_file,
        daemon,
        svc,
    }
}

fn setup_mock(name: &str) -> MockEnv {
    setup_mock_with_check(
        name,
        r#"printf '{"passed":true,"validation_issues":[],"lint":{"error_count":0,"warning_count":0,"info_count":0,"issues":[]}}\n'"#,
    )
}

async fn bind_project_root(daemon: &AkortDaemon, project_id: &str, root: &Path) {
    let (pid, root_s) = (project_id.to_owned(), root.to_string_lossy().into_owned());
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT OR REPLACE INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                    rusqlite::params![pid, root_s],
                )
                .expect("bind repo root");
            Ok(())
        })
        .await
        .expect("host")
        .expect("commit");
}

async fn render(
    svc: &AkortService,
    daemon: &AkortDaemon,
    pid: &str,
    source: Source,
) -> Result<v1::RenderDesignPreviewResponse, tonic::Status> {
    let req = owner_request(
        daemon,
        v1::RenderDesignPreviewRequest {
            target: Some(local()),
            project_id: pid.to_owned(),
            source: Some(source),
            scale: 1.0,
            max_edge: 1024,
            ..Default::default()
        },
    );
    svc.render_design_preview(req).await.map(|r| r.into_inner())
}

async fn fetch_png(svc: &AkortService, daemon: &AkortDaemon, id: &str, sha: &str) -> Vec<u8> {
    let req = owner_request(
        daemon,
        v1::FetchArtifactRequest {
            target: Some(local()),
            artifact_id: id.to_owned(),
            expected_sha256: sha.to_owned(),
            offset: 0,
        },
    );
    let mut stream = svc.fetch_artifact(req).await.expect("fetch").into_inner();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk.expect("chunk").data);
    }
    out
}

fn render_count(env: &MockEnv) -> usize {
    fs::read_to_string(&env.count_file)
        .unwrap_or_default()
        .lines()
        .count()
}

#[tokio::test]
async fn workspace_root_binding_drift_rejected_and_subprocesses_use_private_snapshot() {
    let env = setup_mock("akd-sec-drift");
    let parent = TestDir::new("akd-sec-parent");
    let ws = parent.path().join("project-ws");
    let other = parent.path().join("other-ws");
    fs::create_dir_all(ws.join("screens")).expect("mkdir screens");
    fs::create_dir_all(ws.join("assets")).expect("mkdir assets");
    fs::write(
        ws.join("screens/home.akdesign"),
        "frame Home { size: 320x240 }\n",
    )
    .expect("write akd");
    fs::write(ws.join("assets/hero.jpg"), b"jpg-v1").expect("write jpg");
    fs::write(ws.join("login.fig"), b"fig-stub").expect("write fig");
    fs::create_dir_all(other.join("screens")).expect("mkdir other");
    fs::write(
        other.join("screens/home.akdesign"),
        "frame Other { size: 320x240 }\n",
    )
    .expect("write other");

    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, &ws).await;
    let ok = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/home.akdesign".into()),
    )
    .await
    .expect("initial workspace render");
    assert!(ok.unavailable_reason.is_empty());

    let log = fs::read_to_string(&env.log_file).expect("calls log");
    let ws_str = ws.to_string_lossy();
    let lines: Vec<Vec<&str>> = log.lines().map(|l| l.split('|').collect()).collect();
    assert_eq!(lines.len(), 4, "expected render/check/tokens/mcp: {log}");
    for parts in &lines {
        assert!(
            parts[1].contains("akort-akd-ws-") && parts[1] != ws_str.as_ref(),
            "subprocess {} must run against private snapshot, got root={}",
            parts[0],
            parts[1]
        );
        assert_eq!(
            parts[3], "1",
            "snapshot must include staged assets/hero.jpg"
        );
    }

    let fig_ok = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("login.fig".into()),
    )
    .await
    .expect("fig render");
    assert!(fig_ok.unavailable_reason.is_empty());
    let log_after_fig = fs::read_to_string(&env.log_file).expect("calls log");
    let import_line: Vec<&str> = log_after_fig
        .lines()
        .find(|l| l.starts_with("import|"))
        .expect("import logged")
        .split('|')
        .collect();
    assert!(
        import_line[1].contains("akort-akd-fig-") && import_line[1] != ws_str.as_ref(),
        "import must receive private --root, got {}",
        import_line[1]
    );

    // Replace recorded workspace root with a symlink to another directory.
    fs::remove_dir_all(&ws).expect("remove original ws");
    symlink(&other, &ws).expect("replace root with symlink");
    let drift_err = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screens/home.akdesign".into()),
    )
    .await
    .expect_err("symlinked root must fail closed");
    assert_eq!(drift_err.code(), Code::FailedPrecondition, "{drift_err}");
    assert!(
        drift_err.message().contains("symlink"),
        "expected symlink message, got: {}",
        drift_err.message()
    );

    // Non-normalized recorded binding with `..` must also fail closed.
    let dotted = parent.path().join("sub").join("..").join("other-ws");
    bind_project_root(&env.daemon, ids::PROJECT_BEACON, &dotted).await;
    let norm_err = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_BEACON,
        Source::WorkspacePath("screens/home.akdesign".into()),
    )
    .await
    .expect_err("non-normalized root must fail closed");
    assert_eq!(norm_err.code(), Code::FailedPrecondition, "{norm_err}");
    shutdown(env.daemon);
}

#[tokio::test]
async fn workspace_cache_invalidates_on_jpg_webp_and_font_asset_changes() {
    let env = setup_mock("akd-sec-assets");
    let ws = TestDir::new("akd-sec-assets-ws");
    fs::create_dir_all(ws.path().join("assets")).expect("mkdir assets");
    fs::create_dir_all(ws.path().join("fonts")).expect("mkdir fonts");
    fs::write(ws.path().join("screen.akdesign"), "frame S {}\n").expect("akd");
    fs::write(ws.path().join("assets/photo.jpg"), b"jpg-1").expect("jpg");
    fs::write(ws.path().join("assets/banner.webp"), b"webp-1").expect("webp");
    fs::write(ws.path().join("fonts/inter.woff2"), b"woff2-1").expect("font");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let src = || Source::WorkspacePath("screen.akdesign".into());
    let r1 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src())
        .await
        .expect("r1");
    let r2 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src())
        .await
        .expect("r2");
    assert!(!r1.cache_hit && r2.cache_hit);
    assert_eq!(render_count(&env), 1);

    // Modifying .jpg invalidates cache.
    fs::write(ws.path().join("assets/photo.jpg"), b"jpg-2").expect("edit jpg");
    let r3 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src())
        .await
        .expect("r3");
    assert!(!r3.cache_hit);
    assert_eq!(render_count(&env), 2);

    // Adding a new .webp invalidates cache.
    fs::write(ws.path().join("assets/extra.webp"), b"webp-extra").expect("add webp");
    let r4 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src())
        .await
        .expect("r4");
    assert!(!r4.cache_hit);
    assert_eq!(render_count(&env), 3);

    // Removing an existing .webp invalidates cache.
    fs::remove_file(ws.path().join("assets/banner.webp")).expect("rm webp");
    let r5 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src())
        .await
        .expect("r5");
    assert!(!r5.cache_hit);
    assert_eq!(render_count(&env), 4);

    // Modifying a font (.woff2) invalidates cache.
    fs::write(ws.path().join("fonts/inter.woff2"), b"woff2-2").expect("edit font");
    let r6 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src())
        .await
        .expect("r6");
    assert!(!r6.cache_hit);
    assert_eq!(render_count(&env), 5);
    shutdown(env.daemon);
}

#[tokio::test]
async fn unreadable_subdir_and_workspace_symlink_return_incomplete_without_rendering() {
    let env = setup_mock("akd-sec-unreadable");
    let ws = TestDir::new("akd-sec-unreadable-ws");
    let outside = TestDir::new("akd-sec-outside");
    fs::write(ws.path().join("screen.akdesign"), "frame S {}\n").expect("akd");
    let locked = ws.path().join("locked");
    fs::create_dir_all(&locked).expect("mkdir locked");
    let _restore = RestoreModeGuard(locked.clone());
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod 000");
    assert!(
        fs::read_dir(&locked).is_err(),
        "test requires non-root EACCES on 0o000 directory"
    );
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let src = || Source::WorkspacePath("screen.akdesign".into());
    let r1 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src())
        .await
        .expect("r1");
    assert!(
        r1.unavailable_reason.contains("unreadable directory"),
        "expected unreadable directory unavailable reason, got: {r1:?}"
    );
    assert!(r1.png_artifact_id.is_empty());
    assert_eq!(
        render_count(&env),
        0,
        "unreadable directory must never invoke renderer on partial snapshot"
    );

    // Restore directory mode and place an internal symlink; snapshot must fail closed too.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    let link_path = ws.path().join("linked_assets");
    symlink(outside.path(), &link_path).expect("symlink dir");
    let r2 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src())
        .await
        .expect("r2");
    assert!(
        r2.unavailable_reason.contains("symlink"),
        "expected symlink unavailable reason, got: {r2:?}"
    );
    assert!(r2.png_artifact_id.is_empty());
    assert_eq!(
        render_count(&env),
        0,
        "workspace symlink must never invoke renderer on partial snapshot"
    );

    // Removing the symlink makes the snapshot complete and renderable.
    fs::remove_file(&link_path).expect("unlink");
    let r3 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src())
        .await
        .expect("r3");
    assert!(r3.unavailable_reason.is_empty(), "{r3:?}");
    assert_eq!(render_count(&env), 1);
    shutdown(env.daemon);
}

#[tokio::test]
async fn check_exit_zero_incomplete_json_reports_unavailable_and_preserves_png() {
    for (name, check_cmd) in [
        ("akd-sec-empty-obj", "printf '{}\\n'"),
        ("akd-sec-bad-passed", r#"printf '{"passed":"yes"}\n'"#),
    ] {
        let env = setup_mock_with_check(name, check_cmd);
        let resp = render(
            &env.svc,
            &env.daemon,
            "",
            Source::InlineSource("frame Check {}\n".into()),
        )
        .await
        .expect(name);
        assert!(resp.unavailable_reason.is_empty(), "{name}: {resp:?}");
        assert!(!resp.check_passed, "{name}: incomplete check must not pass");
        assert!(resp.warning_count >= 1);
        assert!(
            resp.diagnostics.iter().any(|d| {
                d.rule == "check-unavailable"
                    && d.severity == "warning"
                    && d.message.contains("passed")
            }),
            "{name}: {:?}",
            resp.diagnostics
        );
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
        shutdown(env.daemon);
    }
}

#[tokio::test]
async fn snapshot_budget_overflow_returns_unavailable_instead_of_truncated_preview() {
    let dir = TestDir::new("akd-sec-snap-budget");
    let png = sample_png_bytes();
    let fixture_png = dir.path().join("fixture.png");
    fs::write(&fixture_png, &png).expect("png");
    let count_file = dir.path().join("renders.log");
    let script = format!(
        "#!/bin/sh\nset -eu\nprintf '1\\n' >> '{}'\nexit 0\n",
        count_file.display()
    );
    let bin = write_exec(dir.path(), "mock-akd", &script);
    let mut cfg = AkortDesignBridgeConfig::default().with_binary_path(&bin);
    cfg.timeout = Duration::from_secs(5);
    cfg.max_snapshot_bytes = 256;
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_clock(clock())
            .with_atlas_seed()
            .with_akd_bridge(cfg),
    )
    .expect("daemon");
    let svc = AkortService::new(daemon.clone());

    let ws = TestDir::new("akd-sec-snap-ws");
    fs::create_dir_all(ws.path().join("assets")).expect("assets");
    fs::write(ws.path().join("screen.akdesign"), "frame S {}\n").expect("screen");
    fs::write(ws.path().join("huge.json"), "x".repeat(512)).expect("huge json");
    fs::write(ws.path().join("assets/hero.png"), &png).expect("hero png");
    let ws_canon = fs::canonicalize(ws.path()).expect("canon");
    bind_project_root(&daemon, ids::PROJECT_ATLAS, &ws_canon).await;

    let resp = render(
        &svc,
        &daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("screen.akdesign".into()),
    )
    .await
    .expect("render returns graceful unavailable");
    assert!(
        resp.unavailable_reason.contains("snapshot budget"),
        "expected snapshot budget unavailable reason, got: {resp:?}"
    );
    assert!(resp.png_artifact_id.is_empty());
    assert!(
        !count_file.exists(),
        "truncated snapshot must never invoke render subprocess"
    );
    shutdown(daemon);
}
