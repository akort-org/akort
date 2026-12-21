// SPDX-License-Identifier: AGPL-3.0-only
use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use akort_proto::v1;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tonic::Status;

use super::{AkortDesignBridgeConfig, PreviewScope};
use crate::authz::ActorKind;
use crate::daemon::{Actor, AkortDaemon};

const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

pub(super) struct SubprocessOutput {
    pub(super) status: ExitStatus,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
    pub(super) stdout_truncated: bool,
    pub(super) stderr_truncated: bool,
}

pub(super) async fn blob_exists(state_dir: PathBuf, sha256: String) -> bool {
    tokio::task::spawn_blocking(move || {
        crate::artifacts::read_artifact_blob(&state_dir, &sha256).is_ok()
    })
    .await
    .unwrap_or(false)
}

pub(super) fn scoped_artifact_id(scope: &PreviewScope, png_sha256: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"akd-prev-scope-v1\0");
    h.update(scope.mission_id.as_deref().unwrap_or("").as_bytes());
    h.update(b"\0");
    h.update(scope.project_id.as_deref().unwrap_or("").as_bytes());
    let scope_hex = hex::encode(h.finalize());
    let png_prefix = &png_sha256[..png_sha256.len().min(16)];
    format!("akd-prev-{}-{png_prefix}", &scope_hex[..8])
}

pub(super) async fn register_preview_artifact_row(
    daemon: &AkortDaemon,
    actor: &Actor,
    scope: &PreviewScope,
    png_sha256: &str,
    size_bytes: u64,
) -> Result<String, Status> {
    let id = scoped_artifact_id(scope, png_sha256);
    let author_id = match (&actor.kind, scope.mission_id.as_deref()) {
        (ActorKind::Agent { mission_id, .. }, _) => format!("mission:{mission_id}"),
        (_, Some(mid)) if !mid.is_empty() => format!("mission:{mid}"),
        _ => actor.principal.clone(),
    };
    let (row_id, digest, rev) = (
        id.clone(),
        format!("sha256:{png_sha256}"),
        format!("akd-preview:{id}"),
    );
    daemon
        .host(move |tx| {
            if tx.get::<v1::Artifact>(&row_id).is_none() {
                tx.put(v1::Artifact {
                    r#ref: Some(tx.make_ref("artifacts", &row_id, 1)),
                    source_revision: rev,
                    digest,
                    media_type: "image/png".to_owned(),
                    size_bytes,
                    author_id,
                });
            }
            Ok(())
        })
        .await?
        .map_err(crate::error::issue_status)?;
    Ok(id)
}

pub(super) struct PrivateTempDir(PathBuf);

impl PrivateTempDir {
    pub(super) fn new(label: &str) -> Result<Self, Status> {
        let name = format!(
            "akort-akd-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        );
        let path = std::env::temp_dir().join(name);
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&path)
            .map_err(|e| Status::internal(format!("temp dir: {e}")))?;
        Ok(Self(path))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// Kills the child's entire process group while unreaped so timeouts never leak grandchildren.
struct ProcessGroupGuard(Option<u32>);

impl ProcessGroupGuard {
    fn kill(&self) {
        #[cfg(unix)]
        if let Some(g) = self
            .0
            .and_then(|p| i32::try_from(p).ok())
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(g, rustix::process::Signal::KILL);
        }
        #[cfg(not(unix))]
        let _ = self.0;
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn read_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let (mut out, mut truncated, mut buf) = (Vec::new(), false, [0u8; 8192]);
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let keep = cap.saturating_sub(out.len()).min(n);
        out.extend_from_slice(&buf[..keep]);
        if keep < n {
            truncated = true;
        }
    }
    Ok((out, truncated))
}

pub(super) async fn run_cli(
    bin: &Path,
    args: &[OsString],
    subcmd: &str,
    cfg: &AkortDesignBridgeConfig,
) -> Result<SubprocessOutput, Status> {
    run_subprocess(bin, args, subcmd, None, cfg).await
}

pub(super) async fn run_subprocess(
    bin: &Path,
    args: &[OsString],
    subcmd: &str,
    stdin_bytes: Option<&[u8]>,
    cfg: &AkortDesignBridgeConfig,
) -> Result<SubprocessOutput, Status> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env_clear()
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in std::env::vars_os() {
        if k.to_str().is_some_and(|s| {
            matches!(s, "PATH" | "HOME" | "LANG" | "TZ" | "TMPDIR")
                || s.starts_with("LC_")
                || (cfg!(windows) && matches!(s, "SYSTEMROOT" | "TEMP" | "TMP" | "PATHEXT"))
        }) {
            cmd.env(k, v);
        }
    }
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| Status::internal(format!("spawn akort-design {subcmd}: {e}")))?;
    let mut guard = ProcessGroupGuard(child.id());
    let mut stdin = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Status::internal("stdout pipe missing"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Status::internal("stderr pipe missing"))?;
    let work = async {
        let write_in = async {
            if let (Some(bytes), Some(mut pipe)) = (stdin_bytes, stdin.take()) {
                let _ = pipe.write_all(bytes).await;
                let _ = pipe.shutdown().await;
            }
        };
        let ((), o, e) = tokio::join!(
            write_in,
            read_capped(stdout, cfg.max_stdout_bytes),
            read_capped(stderr, cfg.max_stderr_bytes)
        );
        let status = child.wait().await?;
        let ((stdout, stdout_truncated), (stderr, stderr_truncated)) = (o?, e?);
        Ok::<_, std::io::Error>(SubprocessOutput {
            status,
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
        })
    };
    match tokio::time::timeout(cfg.timeout, work).await {
        Ok(Ok(out)) => {
            guard.disarm();
            Ok(out)
        }
        res => {
            guard.kill();
            let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            guard.disarm();
            match res {
                Ok(Err(e)) => Err(Status::internal(format!("akort-design {subcmd} io: {e}"))),
                Err(_) => Err(Status::deadline_exceeded(format!(
                    "akort-design {subcmd} timed out after {}ms",
                    cfg.timeout.as_millis()
                ))),
                Ok(Ok(_)) => unreachable!(),
            }
        }
    }
}

pub(super) fn read_png_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("rendered png missing: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("rendered png stat: {e}"))?;
    if !meta.is_file() || meta.len() > MAX_PNG_BYTES as u64 {
        return Err("rendered png must be a regular file <= 16 MiB".into());
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(MAX_PNG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read png: {e}"))?;
    if bytes.len() > MAX_PNG_BYTES || bytes.len() < PNG_MAGIC.len() || bytes[..8] != PNG_MAGIC {
        return Err("rendered output is not a valid PNG <= 16 MiB".into());
    }
    Ok(bytes)
}
