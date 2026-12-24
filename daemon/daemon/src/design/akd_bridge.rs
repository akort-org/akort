// SPDX-License-Identifier: AGPL-3.0-only
pub(crate) mod scope;

use std::ffi::OsStr;
use std::path::Path;

use akort_proto::v1;
use parking_lot::Mutex;
use serde_json::Value;
use tonic::Status;

use crate::bound::design::{prepare_source, register_preview_artifact_row};
use crate::daemon::{Actor, AkortDaemon};
use crate::design::binary::{AkortDesignBinaryResolution as BinRes, resolve_akort_design_binary};

use self::compat::{should_retry_legacy_compat, stage_akdesign_compat_aliases};
use self::exec::{PrivateTempDir, blob_exists, read_png_bounded, run_cli};
use self::metadata::{build_inspector_json_from_metadata, fetch_metadata_xml};
use self::project::{
    MAX_DIAGNOSTICS, check_unavailable, compute_content_hash, parse_check_output,
    parse_render_json, summarize_failure,
};
use self::scope::authorize_preview_scope;
use self::workspace::SourceKind;
pub use crate::design::akd_bridge::config::{
    AkortDesignBridgeConfig, BinaryResolver, DEFAULT_CACHE_CAPACITY, DEFAULT_MAX_SNAPSHOT_BYTES,
    DEFAULT_MAX_SNAPSHOT_FILES, DEFAULT_MAX_STDERR_BYTES, DEFAULT_MAX_STDOUT_BYTES,
    DEFAULT_TIMEOUT,
};
pub(crate) use crate::design::akd_bridge::config::{
    build_render_args, jailed_args, os_args, unavail,
};
pub(crate) use akort_daemon_workspace::design::akd_bridge::{
    compat, config, exec, metadata, project, workspace,
};

pub struct AkortDesignBridge {
    config: AkortDesignBridgeConfig,
    cache: Mutex<Vec<(String, v1::RenderDesignPreviewResponse)>>,
}

impl AkortDesignBridge {
    pub fn new(config: AkortDesignBridgeConfig) -> Self {
        Self {
            config,
            cache: Mutex::new(Vec::new()),
        }
    }

    fn cache_get(&self, key: &str) -> Option<v1::RenderDesignPreviewResponse> {
        let mut g = self.cache.lock();
        let pos = g.iter().position(|(k, _)| k == key)?;
        let entry = g.remove(pos);
        let resp = entry.1.clone();
        g.push(entry);
        Some(resp)
    }

    fn cache_put(&self, key: String, resp: v1::RenderDesignPreviewResponse) {
        if self.config.cache_capacity == 0 {
            return;
        }
        let mut g = self.cache.lock();
        if let Some(pos) = g.iter().position(|(k, _)| k == &key) {
            g.remove(pos);
        } else if g.len() >= self.config.cache_capacity {
            g.remove(0);
        }
        g.push((key, resp));
    }

    pub async fn render_preview(
        &self,
        daemon: &AkortDaemon,
        actor: &Actor,
        req: v1::RenderDesignPreviewRequest,
    ) -> Result<v1::RenderDesignPreviewResponse, Status> {
        let scope = authorize_preview_scope(daemon, actor, &req).await?;

        if !req.scale.is_finite() {
            return Err(Status::invalid_argument("scale must be finite"));
        }
        let scale = if req.scale == 0.0 {
            1.0
        } else {
            req.scale.clamp(0.5, 2.0)
        };
        let max_edge = if req.max_edge == 0 {
            1200
        } else {
            req.max_edge.clamp(128, 2048)
        };
        if req.node_id.len() > 128
            || req.node_id.chars().any(char::is_control)
            || req.node_id.starts_with('-')
        {
            return Err(Status::invalid_argument("invalid node_id"));
        }

        let prepared = prepare_source(
            daemon,
            actor,
            &scope,
            &req,
            self.config.max_snapshot_files,
            self.config.max_snapshot_bytes,
        )
        .await?;
        if let Some(reason) = prepared.unavailable_reason {
            return Ok(unavail(String::new(), prepared.title, reason));
        }
        let res = self
            .config
            .resolver
            .as_ref()
            .map_or_else(resolve_akort_design_binary, |r| r());
        let bin = match res {
            BinRes::Available { path, .. } => path,
            BinRes::Unavailable { reason } => {
                return Ok(unavail(String::new(), prepared.title, reason));
            }
        };

        let sha = compute_content_hash(
            &prepared.kind,
            &prepared.bytes,
            &req.node_id,
            scale,
            max_edge,
            &bin,
        );
        if prepared.cacheable
            && let Some(mut hit) = self.cache_get(&sha)
            && !hit.png_sha256.is_empty()
            && blob_exists(daemon.state_dir().to_path_buf(), hit.png_sha256.clone()).await
        {
            let scoped_id = register_preview_artifact_row(
                daemon,
                actor,
                &scope,
                &hit.png_sha256,
                u64::from(hit.png_byte_len),
            )
            .await?;
            hit.png_artifact_id = scoped_id;
            hit.cache_hit = true;
            hit.title = prepared.title;
            return Ok(hit);
        }

        let outcome = self
            .run_pipeline(
                &bin,
                &prepared.kind,
                &prepared.bytes,
                &prepared.title,
                &req.node_id,
                scale,
                max_edge,
            )
            .await?;
        let (png_bytes, mut resp) = match outcome {
            Ok(ok) => ok,
            Err(reason) => return Ok(unavail(sha, prepared.title, reason)),
        };
        let png_len = u32::try_from(png_bytes.len())
            .map_err(|_| Status::resource_exhausted("rendered png exceeds u32 length"))?;
        let state_dir = daemon.state_dir().to_path_buf();
        let stored_sha = tokio::task::spawn_blocking(move || {
            crate::artifacts::store_artifact_blob(&state_dir, &png_bytes)
        })
        .await
        .map_err(|_| Status::internal("artifact write worker aborted"))?
        .map_err(|e| Status::internal(format!("store preview png failed: {e}")))?;
        let scoped_id =
            register_preview_artifact_row(daemon, actor, &scope, &stored_sha, u64::from(png_len))
                .await?;
        resp.content_sha256 = sha.clone();
        resp.png_artifact_id = scoped_id;
        resp.png_sha256 = stored_sha;
        resp.png_byte_len = png_len;
        if prepared.cacheable {
            let mut cached = resp.clone();
            cached.png_artifact_id.clear();
            cached.title.clear();
            self.cache_put(sha, cached);
        }
        Ok(resp)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_pipeline(
        &self,
        bin: &Path,
        kind: &SourceKind,
        bytes: &[u8],
        title: &str,
        node_id: &str,
        scale: f32,
        max_edge: u32,
    ) -> Result<Result<(Vec<u8>, v1::RenderDesignPreviewResponse), String>, Status> {
        let mut _work_dir = None;
        let (jailed_root, rel_file, snapshot_files, snapshot_bytes) = match kind {
            SourceKind::Inline => {
                let dir = PrivateTempDir::new("inline")?;
                std::fs::write(dir.path().join("inline.akdesign"), bytes)
                    .map_err(|e| Status::internal(format!("write inline source: {e}")))?;
                let root = dir.path().to_path_buf();
                _work_dir = Some(dir);
                (root, "inline.akdesign".to_owned(), 1, bytes.len())
            }
            SourceKind::WorkspaceAkDesign {
                rel_path,
                snapshot,
                snapshot_files,
                snapshot_bytes,
                ..
            } => (
                snapshot.path().to_path_buf(),
                rel_path.clone(),
                *snapshot_files,
                *snapshot_bytes,
            ),
            SourceKind::WorkspaceFig { .. } => {
                let dir = PrivateTempDir::new("fig")?;
                let input_fig = dir.path().join("input.fig");
                std::fs::write(&input_fig, bytes)
                    .map_err(|e| Status::internal(format!("write staged fig: {e}")))?;
                let imported = dir.path().join("imported.akdesign");
                let args = os_args(&[
                    OsStr::new("--root"),
                    dir.path().as_os_str(),
                    OsStr::new("import"),
                    input_fig.as_os_str(),
                    OsStr::new("-o"),
                    imported.as_os_str(),
                ]);
                let out = run_cli(bin, &args, "import", &self.config).await?;
                if !out.status.success() || !imported.is_file() {
                    return Ok(Err(summarize_failure("import", &out)));
                }
                let root = dir.path().to_path_buf();
                _work_dir = Some(dir);
                (root, "imported.akdesign".to_owned(), 1, bytes.len())
            }
        };

        let out_dir = PrivateTempDir::new("out")?;
        let out_png = out_dir.path().join("preview.png");
        let (scale_s, edge_s) = (format!("{scale}"), max_edge.to_string());
        let mut effective_rel_file = rel_file.clone();
        let r_args = build_render_args(
            &jailed_root,
            &rel_file,
            &scale_s,
            &edge_s,
            &out_png,
            node_id,
        );
        let mut r_out = run_cli(bin, &r_args, "render", &self.config).await?;
        if r_out.stdout_truncated {
            return Ok(Err("akort-design render stdout exceeded output cap".into()));
        }
        if should_retry_legacy_compat(&jailed_root, &rel_file, &r_out) {
            let (root_clone, entry_clone) = (jailed_root.clone(), rel_file.clone());
            let (max_files, max_bytes) = (
                self.config.max_snapshot_files,
                self.config.max_snapshot_bytes,
            );
            effective_rel_file = match tokio::task::spawn_blocking(move || {
                stage_akdesign_compat_aliases(
                    &root_clone,
                    &entry_clone,
                    snapshot_files,
                    snapshot_bytes,
                    max_files,
                    max_bytes,
                )
            })
            .await
            .map_err(|_| Status::internal("compat alias worker aborted"))??
            {
                Ok(rel) => rel,
                Err(reason) => return Ok(Err(reason)),
            };
            let _ = std::fs::remove_file(&out_png);
            let retry_args = build_render_args(
                &jailed_root,
                &effective_rel_file,
                &scale_s,
                &edge_s,
                &out_png,
                node_id,
            );
            r_out = run_cli(bin, &retry_args, "render", &self.config).await?;
            if r_out.stdout_truncated {
                return Ok(Err("akort-design render stdout exceeded output cap".into()));
            }
        }
        if !r_out.status.success() {
            return Ok(Err(summarize_failure("render", &r_out)));
        }
        let png_bytes = match read_png_bounded(&out_png) {
            Ok(b) => b,
            Err(reason) => return Ok(Err(reason)),
        };
        let (mut width, mut height, mut diagnostics) = parse_render_json(&r_out.stdout);
        if (width == 0 || height == 0) && png_bytes.len() >= 24 && &png_bytes[12..16] == b"IHDR" {
            width = u32::from_be_bytes(png_bytes[16..20].try_into().unwrap_or_default());
            height = u32::from_be_bytes(png_bytes[20..24].try_into().unwrap_or_default());
        }

        let (check_passed, error_count, warning_count, info_count, c_diags) = match run_cli(
            bin,
            &jailed_args(&jailed_root, "check", &effective_rel_file, &[]),
            "check",
            &self.config,
        )
        .await
        {
            Ok(c_out) => parse_check_output(&c_out),
            Err(status) => check_unavailable(format!(
                "akort-design check unavailable: {}",
                status.message()
            )),
        };
        let rem = MAX_DIAGNOSTICS.saturating_sub(diagnostics.len());
        diagnostics.extend(c_diags.into_iter().take(rem));

        let t_args = jailed_args(&jailed_root, "tokens", &effective_rel_file, &["-f", "json"]);
        let tokens = match run_cli(bin, &t_args, "tokens", &self.config).await {
            Ok(out) if out.status.success() && !out.stdout_truncated => {
                serde_json::from_slice::<Value>(&out.stdout).ok()
            }
            _ => None,
        };
        let meta_xml = fetch_metadata_xml(
            bin,
            &jailed_root,
            &effective_rel_file,
            node_id,
            &self.config,
        )
        .await;
        let inspector_json =
            build_inspector_json_from_metadata(title, meta_xml.as_deref(), tokens.as_ref());
        Ok(Ok((
            png_bytes,
            v1::RenderDesignPreviewResponse {
                title: title.to_owned(),
                width,
                height,
                inspector_json,
                check_passed,
                error_count,
                warning_count,
                info_count,
                diagnostics,
                ..Default::default()
            },
        )))
    }
}
