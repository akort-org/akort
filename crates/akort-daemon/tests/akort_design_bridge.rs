// SPDX-License-Identifier: AGPL-3.0-only
#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_daemon::authz::agent_device_id;
use akort_daemon::design::akd_bridge::AkortDesignBridgeConfig;
use akort_daemon::design::engine::{Layer, parse_design, render_png};
use akort_daemon::fixture::ids;
use akort_daemon::mcp::{McpTokenAuthority, MintTokenSpec};
use akort_daemon::server::{ACTOR_HEADER, AkortService, CREDENTIAL_HEADER, DEVICE_HEADER};
use akort_daemon::v1::artifact_service_server::ArtifactService;
use akort_daemon::v1::render_design_preview_request::Source;
use akort_daemon::{AkortDaemon, DaemonConfig, v1};
use tokio_stream::StreamExt;
use tonic::Code;

use crate::common::{TestDir, clock, local, owner_request, shutdown};

const DEFAULT_META_XML: &str = r#"<document name="Hero Doc"><page id="p1" name="Page 1"><frame id="hero" name="Hero" x="0" y="0" width="640" height="480"><rect id="bg" name="Background" x="12" y="16" width="616" height="448"/><text id="title" name="Hello World" x="24" y="32" width="200" height="24"/></frame></page></document>"#;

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

fn open_with_bridge(dir: &TestDir, bridge: AkortDesignBridgeConfig) -> Arc<AkortDaemon> {
    let cfg = DaemonConfig::new(dir.path())
        .with_clock(clock())
        .with_atlas_seed()
        .with_akd_bridge(bridge);
    AkortDaemon::open(cfg).expect("open daemon")
}

struct MockEnv {
    _dir: TestDir,
    png: Vec<u8>,
    log_file: PathBuf,
    count_file: PathBuf,
    daemon: Arc<AkortDaemon>,
    svc: AkortService,
}

fn default_check_cmd() -> &'static str {
    r#"printf '{"passed":true,"validation_issues":[],"lint":{"error_count":0,"warning_count":1,"info_count":2,"issues":[{"rule":"no-hardcoded-colors","severity":"Warning","node_id":"hero","message":"use token"}]}}\n'"#
}

fn default_mcp_cmd() -> &'static str {
    r#"while IFS= read -r _line; do :; done
XML=$(sed 's/"/\\"/g' '__META_FILE__')
printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26"}}\n'
printf '{"jsonrpc":"2.0","id":2,"result":{"structuredContent":{"xml":"%s"}}}\n' "$XML""#
}

fn setup_mock_custom(
    name: &str,
    meta_xml: &str,
    check_cmd: &str,
    mcp_cmd: &str,
    timeout: Duration,
) -> MockEnv {
    let dir = TestDir::new(name);
    let png = sample_png_bytes();
    let (fixture_png, meta_file) = (dir.path().join("fixture.png"), dir.path().join("meta.xml"));
    fs::write(&fixture_png, &png).expect("png");
    fs::write(&meta_file, meta_xml).expect("meta");
    let (log_file, count_file) = (dir.path().join("calls.log"), dir.path().join("renders.log"));
    let mcp_body = mcp_cmd.replace("__META_FILE__", &meta_file.display().to_string());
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
printf '%s|%s|%s|%s\n' "$CMD" "$ROOT" "$FILE" "${{AKORT_SECRET_LEAK:-}}" >> '{}'
case "$CMD" in
  import) printf 'frame Imported {{ size: 640x480 }}\n' > "$OUT"; printf '{{"applied_writes":1}}\n' ;;
  render) printf '1\n' >> '{}'; cp '{}' "$OUT"; printf '{{"width":640,"height":480,"png_sha256":"ignored","diagnostics":["ok"]}}\n' ;;
  check) {check_cmd} ;;
  tokens) printf '{{"values":{{"Color.primary":"#3B82F6","Spacing.md":16,"Font.body":14}}}}\n' ;;
  mcp) {mcp_body} ;;
  *) exit 2 ;;
esac
"##,
        log_file.display(),
        count_file.display(),
        fixture_png.display()
    );
    let bin = write_exec(dir.path(), "mock-akd", &script);
    let daemon = open_with_bridge(
        &dir,
        AkortDesignBridgeConfig::default()
            .with_binary_path(&bin)
            .with_timeout(timeout),
    );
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
    setup_mock_custom(
        name,
        DEFAULT_META_XML,
        default_check_cmd(),
        default_mcp_cmd(),
        Duration::from_secs(15),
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

struct AgentCred {
    agent_id: String,
    bearer: String,
}

impl AgentCred {
    fn req<T>(&self, value: T) -> tonic::Request<T> {
        let mut req = tonic::Request::new(value);
        req.metadata_mut()
            .insert(ACTOR_HEADER, self.agent_id.parse().expect("actor"));
        req.metadata_mut().insert(
            DEVICE_HEADER,
            agent_device_id(&self.agent_id).parse().expect("device"),
        );
        req.metadata_mut()
            .insert(CREDENTIAL_HEADER, self.bearer.parse().expect("bearer"));
        req
    }

    async fn render(
        &self,
        svc: &AkortService,
        target: v1::Target,
        project_id: &str,
        source: Source,
    ) -> Result<v1::RenderDesignPreviewResponse, tonic::Status> {
        render_req(
            svc,
            self.req(v1::RenderDesignPreviewRequest {
                target: Some(target),
                project_id: project_id.to_owned(),
                source: Some(source),
                ..Default::default()
            }),
        )
        .await
    }

    async fn fetch(
        &self,
        svc: &AkortService,
        id: &str,
        sha: &str,
    ) -> Result<Vec<u8>, tonic::Status> {
        fetch_png_with(svc, self.req(fetch_req(id, sha))).await
    }
}

async fn mint_agent(daemon: &AkortDaemon, agent_id: &str, mission_id: &str) -> AgentCred {
    let aid = agent_id.to_owned();
    daemon
        .host(move |tx| {
            let pin_ref = tx.make_ref("pins", &aid, 1);
            tx.put(v1::Pin {
                r#ref: Some(pin_ref.clone()),
                agent_id: aid.clone(),
                generation: 1,
                ..Default::default()
            });
            if let Some(mut agent) = tx.get::<v1::Agent>(&aid).cloned() {
                agent.pin_ref = Some(pin_ref);
                tx.put(agent);
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed pin");
    let role_key = daemon.read(|s| {
        s.get::<v1::Agent>(agent_id)
            .map_or_else(|| "implementer".to_owned(), |a| a.role_key.clone())
    });
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(mission_id)
            .map_or(1, |m| m.owner_epoch)
    });
    let minted = McpTokenAuthority::new()
        .expect("authority")
        .mint_agent_token(
            daemon,
            MintTokenSpec {
                agent_id: agent_id.into(),
                role_key,
                mission_id: mission_id.into(),
                owner_epoch,
                pin_generation: 1,
            },
        )
        .await
        .expect("mint token");
    AgentCred {
        agent_id: agent_id.to_owned(),
        bearer: minted.bearer().to_owned(),
    }
}

fn fetch_req(id: &str, sha: &str) -> v1::FetchArtifactRequest {
    v1::FetchArtifactRequest {
        target: Some(local()),
        artifact_id: id.to_owned(),
        expected_sha256: sha.to_owned(),
        offset: 0,
    }
}

async fn render_req(
    svc: &AkortService,
    req: tonic::Request<v1::RenderDesignPreviewRequest>,
) -> Result<v1::RenderDesignPreviewResponse, tonic::Status> {
    svc.render_design_preview(req).await.map(|r| r.into_inner())
}

async fn render(
    svc: &AkortService,
    daemon: &AkortDaemon,
    pid: &str,
    source: Source,
    node_id: &str,
    title: &str,
) -> Result<v1::RenderDesignPreviewResponse, tonic::Status> {
    let req = owner_request(
        daemon,
        v1::RenderDesignPreviewRequest {
            target: Some(local()),
            project_id: pid.to_owned(),
            source: Some(source),
            node_id: node_id.to_owned(),
            title: title.to_owned(),
            scale: 1.5,
            max_edge: 1024,
        },
    );
    render_req(svc, req).await
}

async fn fetch_png_with(
    svc: &AkortService,
    req: tonic::Request<v1::FetchArtifactRequest>,
) -> Result<Vec<u8>, tonic::Status> {
    let mut stream = svc.fetch_artifact(req).await?.into_inner();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk?.data);
    }
    Ok(out)
}

async fn fetch_png(svc: &AkortService, daemon: &AkortDaemon, id: &str, sha: &str) -> Vec<u8> {
    fetch_png_with(svc, owner_request(daemon, fetch_req(id, sha)))
        .await
        .expect("fetch")
}

#[tokio::test]
async fn inline_render_projects_schema_v1_fetches_png_and_jails_root() {
    let env = setup_mock("akd-inline");
    let src = Source::InlineSource("frame Hero { size: 640x480 }\n".into());
    let resp = render(&env.svc, &env.daemon, "", src, "hero", "Hero Card")
        .await
        .expect("inline");
    assert!(resp.unavailable_reason.is_empty(), "{resp:?}");
    assert!(!resp.cache_hit);
    assert_eq!((resp.width, resp.height), (640, 480));
    assert!(resp.check_passed);
    assert_eq!(
        (resp.error_count, resp.warning_count, resp.info_count),
        (0, 1, 2)
    );
    assert!(
        resp.diagnostics
            .iter()
            .any(|d| d.rule == "no-hardcoded-colors")
    );
    let doc = parse_design(resp.inspector_json.as_bytes()).expect("valid schema v1");
    assert_eq!(
        (doc.artboards.len(), doc.artboards[0].children.len()),
        (1, 2)
    );
    assert_eq!(
        doc.tokens.colors.get("Color.primary").map(String::as_str),
        Some("#3B82F6")
    );
    assert_eq!(doc.tokens.spacing.get("Spacing.md"), Some(&16.0));
    assert_eq!(doc.tokens.font_sizes.get("Font.body"), Some(&14.0));
    assert_eq!(
        fetch_png(
            &env.svc,
            &env.daemon,
            &resp.png_artifact_id,
            &resp.png_sha256
        )
        .await,
        env.png
    );
    let log = fs::read_to_string(&env.log_file).expect("log");
    let parts: Vec<&str> = log.lines().next().expect("logged").split('|').collect();
    assert_eq!((parts[0], parts[2]), ("render", "inline.akdesign"));
    assert!(
        parts[1].contains("akort-akd-inline-"),
        "must jail: {}",
        parts[1]
    );
    assert!(parts[3].is_empty());
    shutdown(env.daemon);
}

#[tokio::test]
async fn workspace_akdesign_render_and_content_hash_cache_hit() {
    let env = setup_mock("akd-ws-cache");
    let ws = TestDir::new("akd-ws-root");
    fs::create_dir_all(ws.path().join("screens")).expect("mkdir");
    fs::write(
        ws.path().join("screens/home.akdesign"),
        "frame Home { size: 640x480 }\n",
    )
    .expect("write");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let src = || Source::WorkspacePath("screens/home.akdesign".into());
    let r1 = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        src(),
        "",
        "Custom A",
    )
    .await
    .expect("r1");
    let r2 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src(), "", "")
        .await
        .expect("r2");
    let r3 = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        src(),
        "",
        "Custom B",
    )
    .await
    .expect("r3");
    assert!(!r1.cache_hit && r2.cache_hit && r3.cache_hit);
    assert_eq!(
        (r1.title.as_str(), r2.title.as_str(), r3.title.as_str()),
        ("Custom A", "home", "Custom B")
    );
    assert_eq!(
        (r1.content_sha256, r1.png_artifact_id),
        (r2.content_sha256, r2.png_artifact_id)
    );
    assert_eq!(
        fs::read_to_string(&env.count_file)
            .expect("count")
            .lines()
            .count(),
        1
    );
    shutdown(env.daemon);
}

#[tokio::test]
async fn fig_two_step_import_then_render_stages_verified_bytes() {
    let env = setup_mock("akd-fig");
    let ws = TestDir::new("akd-fig-ws");
    let ws_fig = ws.path().join("login.fig");
    fs::write(&ws_fig, b"fig-kiwi-stub").expect("fig");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    let src = Source::WorkspacePath("login.fig".into());
    let resp = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src, "", "")
        .await
        .expect("fig");
    assert!(resp.unavailable_reason.is_empty(), "{resp:?}");
    assert_eq!(
        fetch_png(
            &env.svc,
            &env.daemon,
            &resp.png_artifact_id,
            &resp.png_sha256
        )
        .await,
        env.png
    );
    let log = fs::read_to_string(&env.log_file).expect("log");
    let lines: Vec<Vec<&str>> = log.lines().map(|l| l.split('|').collect()).collect();
    assert_eq!((lines[0][0], lines[1][0]), ("import", "render"));
    assert!(
        lines[0][2].ends_with("/input.fig")
            && !lines[0][2].contains(ws_fig.to_string_lossy().as_ref()),
        "import must read staged input.fig, not workspace path: {}",
        lines[0][2]
    );
    shutdown(env.daemon);
}

#[tokio::test]
async fn root_escape_traversal_absolute_and_symlink_rejected() {
    let (dir, ws, outside) = (
        TestDir::new("akd-esc"),
        TestDir::new("akd-esc-ws"),
        TestDir::new("akd-esc-out"),
    );
    let secret = outside.path().join("secret.akdesign");
    fs::write(&secret, "frame Secret { size: 100x100 }\n").expect("secret");
    symlink(&secret, ws.path().join("link.akdesign")).expect("symlink");
    let bin = write_exec(dir.path(), "noop", "#!/bin/sh\nexit 0\n");
    let daemon = open_with_bridge(
        &dir,
        AkortDesignBridgeConfig::default().with_binary_path(&bin),
    );
    bind_project_root(&daemon, ids::PROJECT_ATLAS, ws.path()).await;
    let svc = AkortService::new(daemon.clone());

    for bad in [
        "../secret.akdesign",
        "/etc/passwd.akdesign",
        "link.akdesign",
        "-flag.akdesign",
    ] {
        let err = render(
            &svc,
            &daemon,
            ids::PROJECT_ATLAS,
            Source::WorkspacePath(bad.into()),
            "",
            "",
        )
        .await
        .expect_err(bad);
        assert_eq!(err.code(), Code::InvalidArgument);
    }
    let err = render(
        &svc,
        &daemon,
        "",
        Source::InlineSource("frame A {}".into()),
        "--evil",
        "",
    )
    .await
    .expect_err("node_id");
    assert_eq!(err.code(), Code::InvalidArgument);
    shutdown(daemon);
}

#[tokio::test]
async fn fifo_workspace_file_rejected_without_hanging() {
    let env = setup_mock("akd-fifo");
    let ws = TestDir::new("akd-fifo-ws");
    for name in ["trap.akdesign", "trap.fig"] {
        let st = std::process::Command::new("mkfifo")
            .arg(ws.path().join(name))
            .status()
            .expect("mkfifo");
        assert!(st.success(), "mkfifo failed for {name}");
    }
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws.path()).await;

    for name in ["trap.akdesign", "trap.fig"] {
        let started = Instant::now();
        let err = render(
            &env.svc,
            &env.daemon,
            ids::PROJECT_ATLAS,
            Source::WorkspacePath(name.into()),
            "",
            "",
        )
        .await
        .expect_err(name);
        assert_eq!(err.code(), Code::InvalidArgument, "{name}: {err}");
        assert!(started.elapsed() < Duration::from_secs(2), "FIFO open hung");
    }
    shutdown(env.daemon);
}

#[tokio::test]
async fn agent_project_authorization_bound_to_authenticated_mission() {
    let env = setup_mock("akd-authz");
    let (ws_a, ws_b) = (TestDir::new("akd-authz-a"), TestDir::new("akd-authz-b"));
    fs::write(ws_a.path().join("screen.akdesign"), "frame A {}\n").expect("a");
    fs::write(ws_b.path().join("screen.akdesign"), "frame B {}\n").expect("b");
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws_a.path()).await;
    bind_project_root(&env.daemon, ids::PROJECT_BEACON, ws_b.path()).await;

    let agent = mint_agent(&env.daemon, ids::AGENT_EVENTS, ids::MISSION_LIVE).await;
    let src = || Source::WorkspacePath("screen.akdesign".into());

    for mid in [None, Some(ids::MISSION_LIVE.to_owned())] {
        let t = v1::Target {
            mission_id: mid,
            ..local()
        };
        let err = agent
            .render(&env.svc, t, ids::PROJECT_BEACON, src())
            .await
            .expect_err("cross-project");
        assert_eq!(err.code(), Code::PermissionDenied, "{err}");
    }
    let bad_target = v1::Target {
        project_id: Some(ids::PROJECT_BEACON.into()),
        ..local()
    };
    let err = agent
        .render(&env.svc, bad_target, ids::PROJECT_ATLAS, src())
        .await
        .expect_err("target mismatch");
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");

    let owner_conflict = owner_request(
        &env.daemon,
        v1::RenderDesignPreviewRequest {
            target: Some(v1::Target {
                project_id: Some(ids::PROJECT_ATLAS.into()),
                ..local()
            }),
            project_id: ids::PROJECT_BEACON.into(),
            source: Some(src()),
            ..Default::default()
        },
    );
    assert_eq!(
        render_req(&env.svc, owner_conflict)
            .await
            .expect_err("owner conflict")
            .code(),
        Code::InvalidArgument
    );

    let owner_mission_mismatch = owner_request(
        &env.daemon,
        v1::RenderDesignPreviewRequest {
            target: Some(v1::Target {
                mission_id: Some(ids::MISSION_LIVE.into()),
                ..local()
            }),
            project_id: ids::PROJECT_BEACON.into(),
            source: Some(src()),
            ..Default::default()
        },
    );
    assert_eq!(
        render_req(&env.svc, owner_mission_mismatch)
            .await
            .expect_err("mission mismatch")
            .code(),
        Code::PermissionDenied
    );

    let ok = agent
        .render(&env.svc, local(), "", src())
        .await
        .expect("own mission project");
    assert!(ok.unavailable_reason.is_empty());
    assert_eq!(
        agent
            .fetch(&env.svc, &ok.png_artifact_id, &ok.png_sha256)
            .await
            .expect("fetch"),
        env.png
    );
    shutdown(env.daemon);
}

#[tokio::test]
async fn workspace_cache_isolated_by_root_and_dependency_digest() {
    let env = setup_mock("akd-ws-iso");
    let (ws_a, ws_b) = (TestDir::new("akd-iso-a"), TestDir::new("akd-iso-b"));
    let body = "import \"./tokens.akdesign\"\nframe Screen { size: 320x240 }\n";
    for ws in [&ws_a, &ws_b] {
        fs::write(ws.path().join("screen.akdesign"), body).expect("screen");
        fs::write(ws.path().join("tokens.akdesign"), "token color = #111\n").expect("dep");
    }
    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, ws_a.path()).await;
    bind_project_root(&env.daemon, ids::PROJECT_BEACON, ws_b.path()).await;

    let src = || Source::WorkspacePath("screen.akdesign".into());
    let a1 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src(), "", "")
        .await
        .expect("a1");
    let b1 = render(&env.svc, &env.daemon, ids::PROJECT_BEACON, src(), "", "")
        .await
        .expect("b1");
    assert!(!a1.cache_hit && !b1.cache_hit);
    assert_ne!(a1.content_sha256, b1.content_sha256);

    fs::write(ws_a.path().join("tokens.akdesign"), "token color = #fff\n").expect("edit dep");
    let a2 = render(&env.svc, &env.daemon, ids::PROJECT_ATLAS, src(), "", "")
        .await
        .expect("a2");
    assert!(!a2.cache_hit);
    assert_ne!(a1.content_sha256, a2.content_sha256);
    assert_eq!(
        fs::read_to_string(&env.count_file)
            .expect("count")
            .lines()
            .count(),
        3
    );
    shutdown(env.daemon);
}

#[tokio::test]
async fn per_mission_artifact_rows_on_cache_hit_and_miss() {
    let env = setup_mock("akd-scope-rows");
    let agent_a = mint_agent(&env.daemon, ids::AGENT_EVENTS, ids::MISSION_LIVE).await;
    let agent_b = mint_agent(&env.daemon, "agent-ai-root", ids::MISSION_IMPORT).await;
    let src = || Source::InlineSource("frame Shared { size: 320x240 }\n".into());

    let resp_a = agent_a
        .render(&env.svc, local(), "", src())
        .await
        .expect("mission A");
    let resp_b = agent_b
        .render(&env.svc, local(), "", src())
        .await
        .expect("mission B");
    assert!(!resp_a.cache_hit && resp_b.cache_hit);
    assert_eq!(resp_a.png_sha256, resp_b.png_sha256);
    assert_ne!(resp_a.png_artifact_id, resp_b.png_artifact_id);

    assert_eq!(
        agent_a
            .fetch(&env.svc, &resp_a.png_artifact_id, &resp_a.png_sha256)
            .await
            .expect("A"),
        env.png
    );
    assert_eq!(
        agent_b
            .fetch(&env.svc, &resp_b.png_artifact_id, &resp_b.png_sha256)
            .await
            .expect("B"),
        env.png
    );
    let denied = agent_b
        .fetch(&env.svc, &resp_a.png_artifact_id, &resp_a.png_sha256)
        .await
        .expect_err("cross-mission");
    assert_eq!(denied.code(), Code::PermissionDenied);
    shutdown(env.daemon);
}

#[tokio::test]
async fn mcp_get_metadata_projects_nested_multi_artboard_and_falls_back_on_error() {
    let nested_xml = concat!(
        r#"<document name="App Flows"><page id="p1" name="Main">"#,
        r#"<frame id="home" name="Home" x="0" y="0" width="390" height="844">"#,
        r#"<frame id="hdr" name="Header" x="16" y="24" width="358" height="64">"#,
        r#"<text id="ttl" name="Welcome" x="32" y="40" width="200" height="24"/>"#,
        r#"</frame>"#,
        r#"<rect id="btn" name="CTA" x="16" y="760" width="358" height="48"/>"#,
        r#"<rect id="hid" name="Hidden" x="0" y="0" width="10" height="10" visible="false"/>"#,
        r#"</frame>"#,
        r#"<frame id="settings" name="Settings" x="450" y="0" width="390" height="844">"#,
        r#"<rect id="row1" name="Row" x="466" y="40" width="358" height="56"/>"#,
        r#"</frame></page></document>"#
    );
    let env = setup_mock_custom(
        "akd-meta-nested",
        nested_xml,
        default_check_cmd(),
        default_mcp_cmd(),
        Duration::from_secs(15),
    );
    let resp = render(
        &env.svc,
        &env.daemon,
        "",
        Source::InlineSource("frame Home {}\n".into()),
        "",
        "Flows",
    )
    .await
    .expect("nested");
    let doc = parse_design(resp.inspector_json.as_bytes()).expect("valid nested schema v1");
    assert_eq!(
        (
            doc.artboards.len(),
            doc.artboards[0].id.as_str(),
            doc.artboards[0].children.len()
        ),
        (2, "home", 2)
    );
    match &doc.artboards[0].children[0] {
        Layer::Frame(hdr) => {
            assert_eq!(
                (hdr.id.as_str(), hdr.x, hdr.y),
                ("hdr", Some(16.0), Some(24.0))
            );
            match &hdr.children[0] {
                Layer::Text(t) => {
                    assert_eq!(
                        (t.id.as_str(), t.text.as_str(), t.x, t.y),
                        ("ttl", "Welcome", Some(16.0), Some(16.0))
                    );
                    assert!(t.font_size > 0.0);
                }
                other => panic!("expected nested text, got {other:?}"),
            }
        }
        other => panic!("expected header frame, got {other:?}"),
    }
    match &doc.artboards[1].children[0] {
        Layer::Rect(r) => assert_eq!((r.id.as_str(), r.x, r.y), ("row1", Some(16.0), Some(40.0))),
        other => panic!("expected settings row rect, got {other:?}"),
    }
    shutdown(env.daemon);

    let fb = setup_mock_custom(
        "akd-meta-fallback",
        "",
        default_check_cmd(),
        "exit 1",
        Duration::from_secs(15),
    );
    let resp_fb = render(
        &fb.svc,
        &fb.daemon,
        "",
        Source::InlineSource("frame Fallback {}\n".into()),
        "",
        "Fallback",
    )
    .await
    .expect("fallback");
    assert!(resp_fb.unavailable_reason.is_empty() && resp_fb.inspector_json.is_empty());
    assert_eq!(
        fetch_png(
            &fb.svc,
            &fb.daemon,
            &resp_fb.png_artifact_id,
            &resp_fb.png_sha256
        )
        .await,
        fb.png
    );
    shutdown(fb.daemon);
}

#[tokio::test]
async fn check_timeout_and_garbage_stdout_preserve_rendered_png() {
    for (name, check_cmd, timeout) in [
        ("akd-check-timeout", "sleep 5", Duration::from_millis(300)),
        (
            "akd-check-garbage",
            "printf 'not-valid-json!!!\\n'",
            Duration::from_secs(15),
        ),
    ] {
        let env = setup_mock_custom(
            name,
            DEFAULT_META_XML,
            check_cmd,
            default_mcp_cmd(),
            timeout,
        );
        let resp = render(
            &env.svc,
            &env.daemon,
            "",
            Source::InlineSource("frame Check {}\n".into()),
            "",
            "",
        )
        .await
        .expect(name);
        assert!(resp.unavailable_reason.is_empty(), "{name}: {resp:?}");
        assert!(!resp.check_passed && resp.warning_count >= 1);
        assert!(
            resp.diagnostics
                .iter()
                .any(|d| d.rule == "check-unavailable" && d.severity == "warning"),
            "{name}: {:?}",
            resp.diagnostics
        );
        assert_eq!(
            fetch_png(
                &env.svc,
                &env.daemon,
                &resp.png_artifact_id,
                &resp.png_sha256
            )
            .await,
            env.png
        );
        shutdown(env.daemon);
    }
}

#[tokio::test]
async fn timeout_enforced_and_process_group_killed() {
    let dir = TestDir::new("akd-timeout");
    let pid_file = dir.path().join("child.pid");
    let body = format!(
        "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nwait\n",
        pid_file.display()
    );
    let bin = write_exec(dir.path(), "slow-akd", &body);
    let cfg = AkortDesignBridgeConfig::default()
        .with_binary_path(&bin)
        .with_timeout(Duration::from_millis(500));
    let daemon = open_with_bridge(&dir, cfg);
    let svc = AkortService::new(daemon.clone());

    let started = Instant::now();
    let err = render(
        &svc,
        &daemon,
        "",
        Source::InlineSource("frame Slow {}".into()),
        "",
        "",
    )
    .await
    .expect_err("timeout");
    assert_eq!(err.code(), Code::DeadlineExceeded);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "took {:?}",
        started.elapsed()
    );
    let raw = fs::read_to_string(&pid_file).expect("grandchild pid file must be written");
    let pid: i32 = raw.trim().parse().expect("valid grandchild pid");
    let rpid = rustix::process::Pid::from_raw(pid).expect("non-zero grandchild pid");
    for _ in 0..50 {
        if rustix::process::test_kill_process(rpid).is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        rustix::process::test_kill_process(rpid).is_err(),
        "grandchild pid {pid} survived"
    );
    shutdown(daemon);
}

async fn run_cap_case(name: &str, script: &str) -> v1::RenderDesignPreviewResponse {
    let dir = TestDir::new(name);
    let bin = write_exec(dir.path(), "flood", script);
    let cfg = AkortDesignBridgeConfig::default()
        .with_binary_path(&bin)
        .with_output_caps(4096, 4096)
        .with_timeout(Duration::from_secs(5));
    let daemon = open_with_bridge(&dir, cfg);
    let svc = AkortService::new(daemon.clone());
    let resp = render(
        &svc,
        &daemon,
        "",
        Source::InlineSource("frame Flood {}".into()),
        "",
        "",
    )
    .await
    .expect("cap case");
    shutdown(daemon);
    resp
}

#[tokio::test]
async fn capped_stdout_and_stderr_do_not_deadlock() {
    let png_dir = TestDir::new("akd-cap-png");
    let fixture_png = png_dir.path().join("fixture.png");
    fs::write(&fixture_png, sample_png_bytes()).expect("png");
    let stderr_script = format!(
        r#"#!/bin/sh
OUT=""; CMD=""
while [ $# -gt 0 ]; do
  case "$1" in
    render|check|tokens|mcp) CMD="$1"; shift; [ $# -gt 0 ] && shift ;;
    -o|--out) OUT="$2"; shift 2 ;;
    --root|-f|-s|--max-edge|--node) shift 2 ;;
    *) shift ;;
  esac
done
dd if=/dev/zero bs=4096 count=64 2>/dev/null | tr '\0' 'E' >&2
case "$CMD" in
  render) cp '{}' "$OUT"; printf '{{"width":32,"height":24}}\n' ;;
  check) printf '{{"passed":true,"validation_issues":[],"lint":{{"error_count":0,"warning_count":0,"info_count":0,"issues":[]}}}}\n' ;;
  tokens) printf '{{}}\n' ;;
  mcp) exit 1 ;;
esac
"#,
        fixture_png.display()
    );
    assert!(
        run_cap_case("akd-cap-err", &stderr_script)
            .await
            .unavailable_reason
            .is_empty()
    );

    let stdout_script = "#!/bin/sh\ndd if=/dev/zero bs=4096 count=64 2>/dev/null | tr '\\0' 'O'\n";
    assert!(
        run_cap_case("akd-cap-out", stdout_script)
            .await
            .unavailable_reason
            .contains("cap")
    );
}

#[tokio::test]
async fn missing_binary_degrades_gracefully() {
    let dir = TestDir::new("akd-missing");
    let cfg = AkortDesignBridgeConfig::default().with_binary_path(dir.path().join("missing-akd"));
    let daemon = open_with_bridge(&dir, cfg);
    let svc = AkortService::new(daemon.clone());
    let resp = render(
        &svc,
        &daemon,
        "",
        Source::InlineSource("frame Missing {}".into()),
        "",
        "Fallback",
    )
    .await
    .expect("missing");
    assert!(!resp.unavailable_reason.is_empty() && resp.png_artifact_id.is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn tracked_folder_only_project_renders_workspace_preview() {
    let env = setup_mock("akd-tracked-only");
    let ws = TestDir::new("akd-tracked-ws");
    let ws_canon = fs::canonicalize(ws.path()).expect("canon");
    fs::create_dir_all(ws_canon.join("screens")).expect("mkdir");
    fs::write(
        ws_canon.join("screens/home.akdesign"),
        "frame Tracked { size: 320x240 }\n",
    )
    .expect("write");

    let ws_str = ws_canon.to_string_lossy().into_owned();
    env.daemon
        .host(move |tx| {
            let pid = "proj-tracked-only".to_owned();
            let mid = "mission-tracked-only".to_owned();
            let aid = "agent-tracked-only".to_owned();
            let settings = v1::ProjectSettings {
                tracked_folders: vec![v1::TrackedFolder {
                    path: ws_str,
                    name: "main".into(),
                }],
                ..Default::default()
            };
            akort_daemon::projects::write_project_settings(tx.sql, &pid, &settings, tx.now)
                .expect("write project settings");
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", &pid, 1)),
                name: pid.clone(),
                workspace_ref: None,
                created_at: None,
                settings: Some(settings),
            });
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", &mid, 1)),
                project_id: pid,
                title: mid.clone(),
                ..Default::default()
            });
            tx.internal().missions.insert(
                mid.clone(),
                akort_daemon::state::MissionMeta {
                    owner_epoch: 1,
                    ..Default::default()
                },
            );
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &aid, 1)),
                role_key: "implementer".into(),
                ..Default::default()
            });
            tx.internal().agents.insert(
                aid,
                akort_daemon::state::AgentMeta {
                    mission_id: mid,
                    ..Default::default()
                },
            );
            Ok(())
        })
        .await
        .expect("host")
        .expect("commit");

    let src = || Source::WorkspacePath("screens/home.akdesign".into());
    let owner_resp = render(&env.svc, &env.daemon, "proj-tracked-only", src(), "", "")
        .await
        .expect("owner tracked-only render");
    assert!(owner_resp.unavailable_reason.is_empty(), "{owner_resp:?}");
    assert_eq!(
        fetch_png(
            &env.svc,
            &env.daemon,
            &owner_resp.png_artifact_id,
            &owner_resp.png_sha256,
        )
        .await,
        env.png
    );

    let agent = mint_agent(&env.daemon, "agent-tracked-only", "mission-tracked-only").await;
    let agent_resp = agent
        .render(&env.svc, local(), "", src())
        .await
        .expect("agent tracked-only render");
    assert!(agent_resp.unavailable_reason.is_empty(), "{agent_resp:?}");
    shutdown(env.daemon);
}

#[tokio::test]
async fn mission_selected_repo_overrides_legacy_binding_for_preview() {
    let env = setup_mock("akd-mission-repo");
    let legacy_ws = TestDir::new("akd-legacy-ws");
    let selected_ws = TestDir::new("akd-selected-ws");
    let legacy_canon = fs::canonicalize(legacy_ws.path()).expect("canon legacy");
    let selected_canon = fs::canonicalize(selected_ws.path()).expect("canon selected");
    fs::write(
        legacy_canon.join("legacy_only.akdesign"),
        "frame LegacyOnly { size: 320x240 }\n",
    )
    .expect("legacy only");
    fs::write(
        selected_canon.join("selected_only.akdesign"),
        "frame SelectedOnly { size: 640x480 }\n",
    )
    .expect("selected only");
    fs::write(
        legacy_canon.join("shared.akdesign"),
        "frame LegacyShared { size: 320x240 }\n",
    )
    .expect("legacy shared");
    fs::write(
        selected_canon.join("shared.akdesign"),
        "frame SelectedShared { size: 640x480 }\n",
    )
    .expect("selected shared");

    bind_project_root(&env.daemon, ids::PROJECT_ATLAS, &legacy_canon).await;
    let legacy_str = legacy_canon.to_string_lossy().into_owned();
    let selected_str = selected_canon.to_string_lossy().into_owned();
    env.daemon
        .host(move |tx| {
            let settings = v1::ProjectSettings {
                tracked_folders: vec![
                    v1::TrackedFolder {
                        path: legacy_str,
                        name: "legacy".into(),
                    },
                    v1::TrackedFolder {
                        path: selected_str.clone(),
                        name: "selected".into(),
                    },
                ],
                ..Default::default()
            };
            akort_daemon::projects::write_project_settings(
                tx.sql,
                ids::PROJECT_ATLAS,
                &settings,
                tx.now,
            )
            .expect("write tracked folders");
            let mut project = tx
                .get::<v1::Project>(ids::PROJECT_ATLAS)
                .cloned()
                .expect("atlas project");
            project.settings = Some(settings);
            tx.put(project);
            tx.internal()
                .missions
                .get_mut(ids::MISSION_LIVE)
                .expect("mission meta")
                .target_folders = vec![selected_str.clone()];
            let mut mission = tx
                .get::<v1::Mission>(ids::MISSION_LIVE)
                .cloned()
                .expect("live mission");
            mission.target_folders = vec![selected_str];
            tx.put(mission);
            Ok(())
        })
        .await
        .expect("host")
        .expect("commit");

    let agent = mint_agent(&env.daemon, ids::AGENT_EVENTS, ids::MISSION_LIVE).await;
    let ok = agent
        .render(
            &env.svc,
            local(),
            "",
            Source::WorkspacePath("selected_only.akdesign".into()),
        )
        .await
        .expect("agent renders from mission selected repo");
    assert!(ok.unavailable_reason.is_empty(), "{ok:?}");

    let missing_legacy = agent
        .render(
            &env.svc,
            local(),
            "",
            Source::WorkspacePath("legacy_only.akdesign".into()),
        )
        .await
        .expect_err("mission must not read from legacy binding");
    assert_eq!(missing_legacy.code(), Code::NotFound, "{missing_legacy}");

    let owner_mission_selected = render_req(
        &env.svc,
        owner_request(
            &env.daemon,
            v1::RenderDesignPreviewRequest {
                target: Some(v1::Target {
                    mission_id: Some(ids::MISSION_LIVE.into()),
                    ..local()
                }),
                project_id: ids::PROJECT_ATLAS.into(),
                source: Some(Source::WorkspacePath("selected_only.akdesign".into())),
                scale: 1.5,
                max_edge: 1024,
                ..Default::default()
            },
        ),
    )
    .await
    .expect("owner mission renders from selected repo");
    assert!(
        owner_mission_selected.unavailable_reason.is_empty(),
        "{owner_mission_selected:?}"
    );

    let owner_legacy_shared = render(
        &env.svc,
        &env.daemon,
        ids::PROJECT_ATLAS,
        Source::WorkspacePath("shared.akdesign".into()),
        "",
        "",
    )
    .await
    .expect("owner legacy shared");
    let owner_mission_shared = render_req(
        &env.svc,
        owner_request(
            &env.daemon,
            v1::RenderDesignPreviewRequest {
                target: Some(v1::Target {
                    mission_id: Some(ids::MISSION_LIVE.into()),
                    ..local()
                }),
                project_id: ids::PROJECT_ATLAS.into(),
                source: Some(Source::WorkspacePath("shared.akdesign".into())),
                scale: 1.5,
                max_edge: 1024,
                ..Default::default()
            },
        ),
    )
    .await
    .expect("owner mission shared");
    assert_ne!(
        owner_legacy_shared.content_sha256,
        owner_mission_shared.content_sha256
    );
    shutdown(env.daemon);
}
