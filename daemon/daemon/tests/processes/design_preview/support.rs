#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::identity::agent_device_id;
use akort_daemon_mcp::mcp::{McpTokenAuthority, MintTokenSpec};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::design::preview::DesignPreviewConfig;
use akort_daemon_runtime::server::{ACTOR_HEADER, AkortService, CREDENTIAL_HEADER, DEVICE_HEADER};
use akort_proto::v1;
use akort_proto::v1::render_design_preview_request::Source;
use akort_rpc::v1::artifact_service_server::ArtifactService;
use prost::Message as _;
use sha2::{Digest as _, Sha256};
use tokio_stream::StreamExt;
use tonic::{Request, Status};

use crate::common::{TestDir, clock, local, owner_request};

/// Bounds every wait; nothing here is expected to take this long.
pub const PATIENCE: Duration = Duration::from_secs(60);

pub const RED_PNG: &[u8] = include_bytes!("red.png");
pub const BLUE_PNG: &[u8] = include_bytes!("blue.png");
/// `board("#3b82f6")`, compiled by akort-design 1.2.0.
pub const BOARD_FIG: &[u8] = include_bytes!("board.fig");

pub const THEME: &str = "tokens \"Theme\" modes=[light] {\n  color bg = #ffffff\n}\n";

/// A 64 by 48 artboard with one card in `color`.
pub fn board(color: &str) -> String {
    format!(
        "artboard \"Home\" id=\"home\" w=64 h=48 layout=none fill=#ffffff {{\n  \
         rect \"Card\" id=\"home.card\" x=8 y=8 w=20 h=20 fill={color}\n}}\n"
    )
}

/// The same artboard, filled from `tokens/theme.akd`.
pub fn themed_board() -> String {
    format!(
        "use \"tokens/theme.akd\" as tok\n{}",
        board("#3b82f6").replace("fill=#ffffff", "fill=$tok.bg")
    )
}

/// The same artboard with the image at `path` instead of the card.
pub fn image_board(path: &str) -> String {
    format!(
        "artboard \"Home\" id=\"home\" w=64 h=48 layout=none fill=#ffffff {{\n  \
         image \"{path}\" id=\"home.logo\" x=8 y=8 w=16 h=16\n}}\n"
    )
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Where the engine expects `png`: assets are named after their content.
pub fn asset_path(png: &[u8]) -> String {
    format!("assets/{}.png", sha256_hex(png))
}

pub fn inline(source: impl Into<String>) -> v1::RenderDesignPreviewRequest {
    v1::RenderDesignPreviewRequest {
        target: Some(local()),
        source: Some(Source::InlineSource(source.into())),
        ..Default::default()
    }
}

pub fn at_path(project_id: &str, path: &str) -> v1::RenderDesignPreviewRequest {
    v1::RenderDesignPreviewRequest {
        target: Some(local()),
        project_id: project_id.to_owned(),
        source: Some(Source::WorkspacePath(path.to_owned())),
        ..Default::default()
    }
}

/// A project folder without links above it, as the daemon demands.
pub struct Workspace {
    _dir: TestDir,
    root: PathBuf,
}

impl Workspace {
    pub fn new(name: &str) -> Self {
        let dir = TestDir::new(name);
        let root = fs::canonicalize(dir.path()).expect("canonical workspace");
        Self { _dir: dir, root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn write(&self, path: &str, data: impl AsRef<[u8]>) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("create folder");
        fs::write(path, data).expect("write workspace file");
    }
}

/// Every path below `root`: the content of a file, the target of a link, `None` for a folder.
pub fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).expect("list folder") {
            let path = entry.expect("entry").path();
            let kind = fs::symlink_metadata(&path).expect("metadata").file_type();
            let content = if kind.is_dir() {
                folders.push(path.clone());
                None
            } else if kind.is_symlink() {
                let target = fs::read_link(&path).expect("link target");
                Some(target.to_string_lossy().into_owned().into_bytes())
            } else {
                Some(fs::read(&path).expect("read file"))
            };
            found.insert(path, content);
        }
    }
    found
}

pub struct Env {
    pub svc: AkortService,
    pub daemon: Arc<AkortDaemon>,
    _dir: TestDir,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

impl Env {
    pub fn new(name: &str) -> Self {
        Self::with(
            name,
            DesignPreviewConfig {
                timeout: PATIENCE,
                ..Default::default()
            },
        )
    }

    pub fn with(name: &str, preview: DesignPreviewConfig) -> Self {
        let dir = TestDir::new(name);
        let config = DaemonConfig::new(dir.path())
            .with_clock(clock())
            .with_atlas_seed()
            .with_design_preview(preview);
        let daemon = AkortDaemon::open(config).expect("open daemon");
        Self {
            svc: AkortService::new(daemon.clone()),
            daemon,
            _dir: dir,
        }
    }

    pub async fn bind(&self, project_id: &str, root: &Path) {
        let (project, root) = (project_id.to_owned(), root.to_string_lossy().into_owned());
        self.daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "INSERT OR REPLACE INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                        rusqlite::params![project, root],
                    )
                    .expect("bind repo root");
                Ok(())
            })
            .await
            .expect("host")
            .expect("commit");
    }

    /// Previews as the owner.
    pub async fn preview(
        &self,
        request: v1::RenderDesignPreviewRequest,
    ) -> Result<v1::RenderDesignPreviewResponse, Status> {
        self.send_preview(owner_request(&self.daemon, request))
            .await
    }

    /// Previews as the owner and expects a picture.
    pub async fn picture(
        &self,
        request: v1::RenderDesignPreviewRequest,
    ) -> v1::RenderDesignPreviewResponse {
        let response = self.preview(request).await.expect("preview");
        assert_drawn(&response);
        response
    }

    pub async fn fetch(&self, id: &str, sha256: &str) -> Result<Vec<u8>, Status> {
        self.send_fetch(owner_request(&self.daemon, fetch_request(id, sha256)))
            .await
    }

    pub async fn fetch_png(&self, response: &v1::RenderDesignPreviewResponse) -> Vec<u8> {
        let png = self
            .fetch(&response.png_artifact_id, &response.png_sha256)
            .await
            .expect("fetch picture");
        assert_png(&png, response);
        png
    }

    pub async fn fetch_bundle(
        &self,
        response: &v1::RenderDesignPreviewResponse,
    ) -> v1::DesignBundle {
        let bytes = self
            .fetch(&response.bundle_artifact_id, &response.content_sha256)
            .await
            .expect("fetch bundle");
        decode_bundle(&bytes, response)
    }

    async fn send_preview(
        &self,
        request: Request<v1::RenderDesignPreviewRequest>,
    ) -> Result<v1::RenderDesignPreviewResponse, Status> {
        let answer = self.svc.render_design_preview(request).await;
        answer.map(tonic::Response::into_inner)
    }

    async fn send_fetch(
        &self,
        request: Request<v1::FetchArtifactRequest>,
    ) -> Result<Vec<u8>, Status> {
        let mut stream = self.svc.fetch_artifact(request).await?.into_inner();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            bytes.extend_from_slice(&chunk?.data);
        }
        Ok(bytes)
    }
}

fn fetch_request(id: &str, sha256: &str) -> v1::FetchArtifactRequest {
    v1::FetchArtifactRequest {
        target: Some(local()),
        artifact_id: id.to_owned(),
        expected_sha256: sha256.to_owned(),
        offset: 0,
    }
}

pub fn assert_drawn(response: &v1::RenderDesignPreviewResponse) {
    assert_eq!(response.unavailable_reason, "", "{response:?}");
    for (id, prefix) in [
        (&response.png_artifact_id, "design-png-"),
        (&response.bundle_artifact_id, "design-src-"),
    ] {
        assert!(id.starts_with(prefix), "{response:?}");
    }
}

/// The design never became a bundle, so there is nothing to fetch.
pub fn assert_not_captured(response: &v1::RenderDesignPreviewResponse, reason: &str) {
    assert!(
        response.unavailable_reason.contains(reason),
        "expected {reason:?}: {response:?}"
    );
    assert_eq!(response.content_sha256, "", "{response:?}");
    assert_eq!(response.bundle_artifact_id, "", "{response:?}");
    assert_no_picture(response);
}

pub fn assert_no_picture(response: &v1::RenderDesignPreviewResponse) {
    assert_eq!(response.png_artifact_id, "", "{response:?}");
    assert_eq!(response.png_sha256, "", "{response:?}");
    assert!(!response.check_passed && !response.cache_hit);
    assert!(response.error_count >= 1, "{response:?}");
    let first = response.diagnostics.first().expect("a diagnostic");
    assert_eq!(first.severity, "error", "{response:?}");
}

pub fn assert_png(png: &[u8], response: &v1::RenderDesignPreviewResponse) {
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "not a PNG");
    assert_eq!(png.len(), response.png_byte_len as usize);
    assert_eq!(sha256_hex(png), response.png_sha256);
}

pub fn decode_bundle(bytes: &[u8], response: &v1::RenderDesignPreviewResponse) -> v1::DesignBundle {
    assert_eq!(sha256_hex(bytes), response.content_sha256);
    v1::DesignBundle::decode(bytes).expect("decode bundle")
}

pub fn bundle_paths(bundle: &v1::DesignBundle) -> Vec<&str> {
    bundle.files.iter().map(|file| file.path.as_str()).collect()
}

/// An agent with its own bearer token, bound to one mission.
pub struct Agent {
    agent_id: String,
    bearer: String,
}

impl Agent {
    pub async fn mint(env: &Env, agent_id: &str, mission_id: &str) -> Self {
        let id = agent_id.to_owned();
        env.daemon
            .host(move |tx| {
                let pin_ref = tx.make_ref("pins", &id, 1);
                tx.put(v1::Pin {
                    r#ref: Some(pin_ref.clone()),
                    agent_id: id.clone(),
                    generation: 1,
                    ..Default::default()
                });
                if let Some(mut agent) = tx.get::<v1::Agent>(&id).cloned() {
                    agent.pin_ref = Some(pin_ref);
                    tx.put(agent);
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed pin");
        let role_key = env.daemon.read(|state| {
            state
                .get::<v1::Agent>(agent_id)
                .map(|agent| agent.role_key.clone())
                .expect("seeded agent")
        });
        let owner_epoch = env.daemon.read(|state| {
            state
                .internal
                .missions
                .get(mission_id)
                .map_or(1, |mission| mission.owner_epoch)
        });
        let minted = McpTokenAuthority::new()
            .expect("authority")
            .mint_agent_token(
                &env.daemon,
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
        Self {
            agent_id: agent_id.to_owned(),
            bearer: minted.bearer().to_owned(),
        }
    }

    pub async fn preview(
        &self,
        env: &Env,
        request: v1::RenderDesignPreviewRequest,
    ) -> Result<v1::RenderDesignPreviewResponse, Status> {
        env.send_preview(self.signed(request)).await
    }

    pub async fn fetch(&self, env: &Env, id: &str, sha256: &str) -> Result<Vec<u8>, Status> {
        env.send_fetch(self.signed(fetch_request(id, sha256))).await
    }

    fn signed<T>(&self, value: T) -> Request<T> {
        let mut request = Request::new(value);
        for (header, value) in [
            (ACTOR_HEADER, self.agent_id.clone()),
            (DEVICE_HEADER, agent_device_id(&self.agent_id)),
            (CREDENTIAL_HEADER, self.bearer.clone()),
        ] {
            let value = value.parse().expect("header value");
            request.metadata_mut().insert(header, value);
        }
        request
    }
}
