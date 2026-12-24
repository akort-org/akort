//! B3 · S6 op W and the bundle wire: ref negotiation, WIP bundle creation, 64 KiB chunk streaming.
//!
//! Op W snapshots a worktree without mutating it: the real index is copied, objects go to a private
//! `wip.git` (alternates → the repo's common objects), and the dispatch ref lives in `wip.git` only.
//! Every entry is counted and sized before any content is read.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use akort_mesh::canon;
use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::dispatch::{self, DispatchHost, receive_into_attempt};
use super::git::{ContainedGit, GitLimits, GitSandbox};
use super::quarantine::{
    AttemptBinding, AttemptKey, Quarantine, QuarantineRequest, Quarantined, remove_attempt,
};
use super::{ConnCtx, QuarantineDirection, QuarantineState};
use crate::containment::SpawnIo;
use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::v1;

pub const CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_CANDIDATE_TIPS: usize = 64;

fn reject(message: impl Into<String>) -> DaemonError {
    DaemonError::QuarantineRejected(message.into())
}

fn is_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WipBundle {
    pub path: PathBuf,
    pub manifest: v1::BundleManifest,
}

/// What the origin sends, decided from the peer's negotiation answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundlePlan {
    /// The peer already has the tip: send an `EmptyDeltaNotice`, no bundle.
    Empty,
    /// `tip ^base`: one prerequisite the peer confirmed it has.
    Incremental { base: String },
    /// The peer shares no candidate: a self-contained bundle.
    Full,
}

impl BundlePlan {
    pub fn from_response(
        tip: &str,
        response: &v1::NegotiateBundleRefsResponse,
    ) -> Result<Self, DaemonError> {
        match response.peer_base_sha.as_deref() {
            Some(base) if !is_sha(base) => Err(reject("peer named a malformed base")),
            Some(base) if response.empty_delta && base == tip => Ok(Self::Empty),
            Some(_) if response.empty_delta => Err(reject("empty delta must name the tip")),
            Some(base) => Ok(Self::Incremental {
                base: base.to_owned(),
            }),
            None => Ok(Self::Full),
        }
    }

    pub fn prerequisites(&self) -> Vec<String> {
        match self {
            Self::Incremental { base } => vec![base.clone()],
            Self::Empty | Self::Full => Vec::new(),
        }
    }
}

/// Peer side: `candidate_tips` is newest-first and starts with the dispatched tip; the answer names
/// the newest candidate the mirror has (the one-prerequisite fallback), or none for a full bundle.
fn check_candidates(candidate_tips: &[String]) -> Result<(), DaemonError> {
    if candidate_tips.is_empty() || candidate_tips.len() > MAX_CANDIDATE_TIPS {
        return Err(reject(format!(
            "1..={MAX_CANDIDATE_TIPS} candidate tips required"
        )));
    }
    if !candidate_tips.iter().all(|sha| is_sha(sha)) {
        return Err(reject("candidate tips must be full object ids"));
    }
    Ok(())
}

pub async fn answer_negotiation(
    mirror: &ContainedGit,
    candidate_tips: &[String],
) -> Result<v1::NegotiateBundleRefsResponse, DaemonError> {
    check_candidates(candidate_tips)?;
    let query: String = candidate_tips
        .iter()
        .map(|sha| format!("{sha}\n"))
        .collect();
    let present = mirror
        .run_with_stdin(
            &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
            Some(query.as_bytes()),
        )
        .await?
        .ok("cat-file")?;
    let present = String::from_utf8_lossy(&present.stdout).into_owned();
    let base = candidate_tips
        .iter()
        .find(|sha| present.lines().any(|line| line == format!("{sha} commit")));
    Ok(v1::NegotiateBundleRefsResponse {
        peer_base_sha: base.cloned(),
        empty_delta: base.is_some_and(|base| *base == candidate_tips[0]),
        missing: None,
    })
}

/// Held by the caller for the whole capture (local worker quiesced or a `FileLock` write fence);
/// re-checked after capture so a fence lost mid-snapshot rejects the snapshot.
pub trait EditFence: Send + Sync {
    fn still_held(&self) -> Result<(), DaemonError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WipLimits {
    pub max_tracked: u64,
    pub max_untracked: u64,
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
}

impl Default for WipLimits {
    fn default() -> Self {
        Self {
            max_tracked: 100_000,
            max_untracked: 20_000,
            max_file_bytes: 10 * 1024 * 1024,
            max_total_bytes: 50 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WipRequest {
    pub dispatch_id: String,
    pub worktree: PathBuf,
    /// `$OQ/wip/<d>/`: the one writable path (index copy, `wip.git`, bundle).
    pub wip_dir: PathBuf,
    pub ro_dir: PathBuf,
    pub include_untracked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WipCapture {
    pub head_sha: String,
    pub tip_sha: String,
    pub ref_name: String,
    pub wip_git: PathBuf,
    pub common_objects: PathBuf,
}

/// The worktree's git dir: `.git` as a directory, or a linked worktree's `gitdir:` file.
pub(crate) fn resolve_git_dir(worktree: &Path) -> Result<PathBuf, DaemonError> {
    let dot_git = worktree.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git)?;
    if meta.is_dir() {
        return Ok(std::fs::canonicalize(dot_git)?);
    }
    if !meta.is_file() || meta.len() > 4096 {
        return Err(reject(".git is neither a directory nor a gitdir file"));
    }
    let text = std::fs::read_to_string(&dot_git)?;
    let target = text
        .trim()
        .strip_prefix("gitdir: ")
        .ok_or_else(|| reject("malformed gitdir file"))?;
    Ok(std::fs::canonicalize(worktree.join(target))?)
}

fn read_line(output: &[u8]) -> String {
    String::from_utf8_lossy(output).trim().to_owned()
}

/// Streams NUL-separated paths from `git <args>`, sizing each with `lstat` (never following links)
/// before any content is read; returns the paths and their total size.
async fn vet_paths(
    git: &ContainedGit,
    args: &[&str],
    worktree: &Path,
    max_entries: u64,
    limits: &WipLimits,
    total: &mut u64,
) -> Result<Vec<String>, DaemonError> {
    let mut listing = git
        .spawn(
            args,
            SpawnIo {
                stdin: Stdio::null(),
                stdout: Stdio::piped(),
                stderr: Stdio::null(),
            },
        )
        .await?;
    let stdout = listing
        .child()
        .stdout
        .take()
        .ok_or_else(|| reject("no listing"))?;
    let scan = async {
        let mut reader = BufReader::new(stdout);
        let (mut paths, mut record) = (Vec::new(), Vec::new());
        loop {
            record.clear();
            if reader.read_until(0, &mut record).await? == 0 {
                return Ok::<_, DaemonError>(paths);
            }
            if record.last() == Some(&0) {
                record.pop();
            }
            if paths.len() as u64 >= max_entries {
                return Err(reject(format!("more than {max_entries} WIP entries")));
            }
            let path = String::from_utf8(record.clone()).map_err(|_| reject("non-UTF-8 path"))?;
            if let Ok(meta) = std::fs::symlink_metadata(worktree.join(&path)) {
                let size = if meta.is_file() { meta.len() } else { 0 };
                if size > limits.max_file_bytes {
                    return Err(reject(format!(
                        "{path}: larger than {} bytes",
                        limits.max_file_bytes
                    )));
                }
                *total += size;
                if *total > limits.max_total_bytes {
                    return Err(reject(format!(
                        "WIP larger than {} bytes",
                        limits.max_total_bytes
                    )));
                }
            }
            paths.push(path);
        }
    };
    let scanned = scan.await;
    if scanned.is_err() {
        listing.kill();
    }
    let status = listing.wait().await?;
    let paths = scanned?;
    if status != 0 {
        return Err(reject(format!(
            "git {} failed",
            args.first().copied().unwrap_or_default()
        )));
    }
    Ok(paths)
}

/// Read-only contained git over a user worktree (canonical path) and its git dir.
pub(crate) fn user_worktree_git(
    sandbox: &GitSandbox,
    worktree: &Path,
    scratch: &Path,
    ro_dir: &Path,
) -> Result<(ContainedGit, PathBuf), DaemonError> {
    let git_dir = resolve_git_dir(worktree)?;
    let mut user =
        ContainedGit::user_read(sandbox, &git_dir, scratch, ro_dir).with_work_tree(worktree);
    // A linked worktree's HEAD and refs resolve through its common dir, which must be visible too.
    if let Ok(common) = std::fs::read_to_string(git_dir.join("commondir")) {
        user = user.with_ro(&std::fs::canonicalize(git_dir.join(common.trim()))?);
    }
    Ok((user, git_dir))
}

/// The copy keeps the source mtime: git's racy-clean check compares entry mtimes against it, and a fresh one hides same-size edits.
fn copy_index_keeping_mtime(index: &Path, copy: &Path) -> std::io::Result<()> {
    let mut source = std::fs::File::open(index)?;
    let modified = source.metadata()?.modified()?;
    let mut target = std::fs::File::create(copy)?;
    std::io::copy(&mut source, &mut target)?;
    target.set_modified(modified)
}

/// Op W. The user repo is never mutated: index copy, objects and the dispatch ref all live in `wip_dir`.
pub async fn capture_wip(
    sandbox: &GitSandbox,
    fence: &dyn EditFence,
    request: &WipRequest,
    limits: &WipLimits,
) -> Result<WipCapture, DaemonError> {
    fence.still_held()?;
    let worktree = std::fs::canonicalize(&request.worktree)?;
    std::fs::create_dir_all(&request.wip_dir)?;
    let scratch = request.wip_dir.join("scratch");
    std::fs::create_dir_all(&scratch)?;
    let (user, git_dir) = user_worktree_git(sandbox, &worktree, &scratch, &request.ro_dir)?;
    let paths = user
        .run(&[
            "rev-parse",
            "--git-common-dir",
            "--git-path",
            "index",
            "--verify",
            "HEAD",
        ])
        .await?
        .ok("rev-parse")?;
    let paths = String::from_utf8_lossy(&paths.stdout).into_owned();
    let mut lines = paths.lines();
    let (common, index, head) = match (lines.next(), lines.next(), lines.next()) {
        (Some(common), Some(index), Some(head)) if is_sha(head) => {
            (git_dir.join(common), git_dir.join(index), head.to_owned())
        }
        _ => return Err(reject("could not resolve the worktree's index and HEAD")),
    };
    let common = std::fs::canonicalize(common)?;
    let index = std::fs::canonicalize(index)?;
    if !index.starts_with(&common) {
        return Err(reject("index lives outside the repository"));
    }
    let index_copy = request.wip_dir.join("index");
    copy_index_keeping_mtime(&index, &index_copy)?;

    let wip_git = request.wip_dir.join("wip.git");
    std::fs::create_dir_all(&wip_git)?;
    let common_objects = common.join("objects");
    let wip = ContainedGit::private(sandbox, &wip_git, &request.wip_dir, &request.ro_dir)
        .with_work_tree(&worktree)
        .with_index_file(&index_copy)
        .with_alternates([common_objects.clone()])
        .with_ro(&common);
    wip.init()?;

    let mut total = 0u64;
    vet_paths(
        &wip,
        &["ls-files", "-z", "--cached"],
        &worktree,
        limits.max_tracked,
        &WipLimits {
            max_total_bytes: u64::MAX,
            max_file_bytes: u64::MAX,
            ..*limits
        },
        &mut 0,
    )
    .await?;
    // HEAD against the work tree: staged-only and unstaged changes alike, each path listed (and sized) once.
    vet_paths(
        &wip,
        &["diff-index", "--name-only", "-z", &head],
        &worktree,
        limits.max_tracked,
        limits,
        &mut total,
    )
    .await?;
    let untracked = if request.include_untracked {
        vet_paths(
            &wip,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            &worktree,
            limits.max_untracked,
            limits,
            &mut total,
        )
        .await?
    } else {
        Vec::new()
    };

    wip.run(&["add", "-u"]).await?.ok("add -u")?;
    if !untracked.is_empty() {
        let list: Vec<u8> = untracked
            .iter()
            .flat_map(|path| path.bytes().chain([0]))
            .collect();
        wip.run_with_stdin(
            &["add", "--pathspec-from-file=-", "--pathspec-file-nul"],
            Some(&list),
        )
        .await?
        .ok("add untracked")?;
    }
    let tree = read_line(&wip.run(&["write-tree"]).await?.ok("write-tree")?.stdout);
    let head_tree = read_line(
        &wip.run(&["rev-parse", &format!("{head}^{{tree}}")])
            .await?
            .ok("head tree")?
            .stdout,
    );
    let tip = if tree == head_tree {
        head.clone()
    } else {
        let message = format!("akort wip {}", request.dispatch_id);
        read_line(
            &wip.run(&[
                "-c",
                "user.name=Akort",
                "-c",
                "user.email=akort@localhost",
                "commit-tree",
                &tree,
                "-p",
                &head,
                "-m",
                &message,
            ])
            .await?
            .ok("commit-tree")?
            .stdout,
        )
    };
    let ref_name = format!("refs/akort/dispatch/{}/in", request.dispatch_id);
    wip.run(&["update-ref", &ref_name, &tip])
        .await?
        .ok("dispatch ref")?;
    fence.still_held()?;
    Ok(WipCapture {
        head_sha: head,
        tip_sha: tip,
        ref_name,
        wip_git,
        common_objects,
    })
}

/// `bundle create` of the dispatch ref against the plan's prerequisites; `None` for an empty delta.
pub async fn create_bundle(
    git: &ContainedGit,
    ref_name: &str,
    plan: &BundlePlan,
    out: &Path,
) -> Result<Option<PathBuf>, DaemonError> {
    if *plan == BundlePlan::Empty {
        return Ok(None);
    }
    if !out.starts_with(&git.rw_dir) {
        return Err(reject("bundle output must be in the writable dir"));
    }
    let out_str = out
        .to_str()
        .ok_or_else(|| reject("bundle path is not UTF-8"))?;
    let mut args = vec!["bundle", "create", "-q", out_str, ref_name];
    let negatives: Vec<String> = plan
        .prerequisites()
        .iter()
        .map(|sha| format!("^{sha}"))
        .collect();
    args.extend(negatives.iter().map(String::as_str));
    git.run(&args).await?.ok("bundle create")?;
    if std::fs::metadata(out)?.len() > GitLimits::MAX_BUNDLE_BYTES {
        return Err(reject("bundle exceeds the 512 MiB cap"));
    }
    Ok(Some(out.to_path_buf()))
}

pub fn file_sha256(path: &Path) -> Result<[u8; 32], DaemonError> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK_BYTES];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            return Ok(hasher.finalize().into());
        }
        hasher.update(&buf[..read]);
    }
}

/// Splits a bundle into 64 KiB chunks; the first carries `metadata` (the signed manifest).
pub fn chunks(
    path: &Path,
    dispatch_id: &str,
    metadata: Option<v1::bundle_chunk::Metadata>,
) -> Result<impl Iterator<Item = Result<v1::BundleChunk, DaemonError>> + use<>, DaemonError> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let count = len.div_ceil(CHUNK_BYTES as u64).max(1);
    let dispatch_id = dispatch_id.to_owned();
    let mut metadata = metadata;
    Ok((0..count).map(move |ordinal| {
        let mut data = vec![0u8; CHUNK_BYTES];
        let mut filled = 0;
        while filled < CHUNK_BYTES {
            let read = file.read(&mut data[filled..])?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        data.truncate(filled);
        Ok(v1::BundleChunk {
            dispatch_id: dispatch_id.clone(),
            ordinal,
            data,
            final_chunk: ordinal + 1 == count,
            metadata: metadata.take(),
        })
    }))
}

/// Receive side: in-order ordinals, one dispatch, the 512 MiB cap, streaming sha256; RSS stays one chunk.
pub struct BundleReceiver {
    path: PathBuf,
    file: tokio::fs::File,
    hasher: Sha256,
    dispatch_id: Option<String>,
    next: u64,
    bytes: u64,
    cap: u64,
    metadata: Option<v1::bundle_chunk::Metadata>,
}

#[derive(Debug)]
pub struct Received {
    pub path: PathBuf,
    pub dispatch_id: String,
    pub sha256: [u8; 32],
    pub bytes: u64,
    pub metadata: Option<v1::bundle_chunk::Metadata>,
}

impl BundleReceiver {
    /// `path` is the attempt's `rw/in.bundle`; free space is checked before the first byte lands.
    pub async fn create(path: &Path, cap: u64) -> Result<Self, DaemonError> {
        let dir = path
            .parent()
            .ok_or_else(|| reject("bundle path has no parent"))?;
        super::quarantine::check_free_space(dir, cap)?;
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .await?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            hasher: Sha256::new(),
            dispatch_id: None,
            next: 0,
            bytes: 0,
            cap,
            metadata: None,
        })
    }

    /// `Some` once the final chunk arrived and the file is synced.
    pub async fn push(&mut self, chunk: v1::BundleChunk) -> Result<Option<Received>, DaemonError> {
        if chunk.ordinal != self.next {
            return Err(reject(format!(
                "chunk {} arrived, expected {}",
                chunk.ordinal, self.next
            )));
        }
        match &self.dispatch_id {
            None => self.dispatch_id = Some(chunk.dispatch_id.clone()),
            Some(id) if *id != chunk.dispatch_id => {
                return Err(reject("chunks from two dispatches"));
            }
            Some(_) => {}
        }
        if chunk.metadata.is_some() {
            if self.next != 0 {
                return Err(reject("metadata only on the first chunk"));
            }
            self.metadata = chunk.metadata;
        }
        if chunk.data.len() > CHUNK_BYTES {
            return Err(reject("chunk larger than 64 KiB"));
        }
        self.bytes += chunk.data.len() as u64;
        if self.bytes > self.cap {
            return Err(reject(format!("bundle exceeds {} bytes", self.cap)));
        }
        self.hasher.update(&chunk.data);
        self.file.write_all(&chunk.data).await?;
        self.next += 1;
        if !chunk.final_chunk {
            return Ok(None);
        }
        self.file.sync_all().await?;
        Ok(Some(Received {
            path: self.path.clone(),
            dispatch_id: self.dispatch_id.clone().unwrap_or_default(),
            sha256: self.hasher.clone().finalize().into(),
            bytes: self.bytes,
            metadata: self.metadata.take(),
        }))
    }
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn manifest_message(manifest: &v1::BundleManifest) -> canon::CanonicalMessage {
    let prerequisites: Vec<&str> = manifest
        .expected_prerequisites
        .iter()
        .map(String::as_str)
        .collect();
    canon::bundle_manifest(&canon::BundleManifestFields {
        dispatch_id: &manifest.dispatch_id,
        repo_id: &manifest.repo_id,
        expected_prerequisites: &prerequisites,
        advertised_ref: &manifest.advertised_ref,
        expected_tip_sha: &manifest.expected_tip_sha,
        bundle_sha256: &manifest.bundle_sha256,
        owner_epoch: manifest.owner_epoch,
        dispatch_fence: manifest.dispatch_fence,
    })
}

/// Fills `sender_ed25519_sig` over every other manifest field.
pub fn sign_manifest(key: &SigningKey, manifest: &mut v1::BundleManifest) {
    manifest.sender_ed25519_sig = canon::sign(key, &manifest_message(manifest)).to_vec();
}

/// Format first, then the signature against the sender's pinned ed25519 key.
pub fn verify_manifest(
    pinned_ed25519: &[u8],
    manifest: &v1::BundleManifest,
) -> Result<(), DaemonError> {
    if !is_sha256_hex(&manifest.bundle_sha256) {
        return Err(reject("manifest bundle_sha256 is not 64 lowercase hex"));
    }
    canon::verify(
        pinned_ed25519,
        &manifest_message(manifest),
        &manifest.sender_ed25519_sig,
    )
    .map_err(|_| reject("manifest signature does not verify"))
}

/// Matches a received bundle against its manifest's declared digest (the signature is `verify_manifest`).
pub fn check_digest(received: &Received, manifest: &v1::BundleManifest) -> Result<(), DaemonError> {
    if manifest.dispatch_id != received.dispatch_id {
        return Err(reject("manifest names another dispatch"));
    }
    if manifest.bundle_sha256 != hex::encode(received.sha256) {
        return Err(reject("bundle digest differs from the manifest"));
    }
    Ok(())
}

pub(super) fn mesh_sender(ctx: &ConnCtx) -> Result<&str, DaemonError> {
    ctx.mesh_peer
        .as_ref()
        .map(|peer| peer.env_id.as_str())
        .ok_or_else(|| reject("bundle RPCs need an authenticated mesh peer"))
}

/// Peer side: answers only from the calling origin's own mirror of `repo_id` (never another origin's),
/// and never creates it; an origin with no mirror yet shares no base.
pub async fn negotiate_bundle_refs(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::NegotiateBundleRefsRequest,
) -> Result<v1::NegotiateBundleRefsResponse, DaemonError> {
    let origin = mesh_sender(ctx)?.to_owned();
    dispatch::pinned_ed25519(daemon, &origin).await?;
    check_candidates(&request.candidate_tips)?;
    negotiate_with(&DispatchHost::for_daemon(daemon)?, &origin, &request).await
}

/// The pin-checked core: `origin`'s own mirror only; an absent mirror is answered, never created.
pub(crate) async fn negotiate_with(
    host: &DispatchHost,
    origin: &str,
    request: &v1::NegotiateBundleRefsRequest,
) -> Result<v1::NegotiateBundleRefsResponse, DaemonError> {
    let path = host.layout.mirror(origin, &request.repo_id)?;
    if !path.join("objects").is_dir() {
        return Ok(v1::NegotiateBundleRefsResponse::default());
    }
    let mirror = host.owned_repo(&path, Vec::new())?;
    answer_negotiation(&mirror, &request.candidate_tips).await
}

/// A dispatch this host already tombstoned at or past `fence` takes no more bundles.
async fn tombstoned(
    daemon: &AkortDaemon,
    dispatch_id: &str,
    fence: u64,
) -> Result<bool, DaemonError> {
    let id = dispatch_id.to_owned();
    daemon
        .query_ledger(move |sql| {
            Ok(sql.query_row(
                "SELECT EXISTS (SELECT 1 FROM dispatch_tombstones WHERE dispatch_id = ?1 AND dispatch_fence >= ?2)",
                rusqlite::params![id, fence as i64],
                |row| row.get(0),
            )?)
        })
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))
}

fn verify_empty_delta(pinned: &[u8], notice: &v1::EmptyDeltaNotice) -> Result<(), DaemonError> {
    let message = canon::empty_delta_notice(&canon::EmptyDeltaFields {
        repo_id: &notice.repo_id,
        base_sha: &notice.base_sha,
        tip_sha: &notice.tip_sha,
        ref_name: &notice.ref_name,
        dispatch_id: &notice.dispatch_id,
        owner_epoch: notice.owner_epoch,
        dispatch_fence: notice.dispatch_fence,
    });
    canon::verify(pinned, &message, &notice.sender_ed25519_sig)
        .map_err(|_| reject("empty-delta notice signature does not verify"))
}

/// The only ref a dispatch bundle may carry or stage (#12).
pub fn dispatch_in_ref(dispatch_id: &str) -> String {
    format!("refs/akort/dispatch/{dispatch_id}/in")
}

/// What a received dispatch bundle claims, after its signature, digest and exact ref were checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleClaims {
    pub dispatch_id: String,
    pub binding: AttemptBinding,
    pub prerequisites: Vec<String>,
    /// `Some` for a manifest (the bundle's tip); an empty delta stages `empty_delta_tip` instead.
    pub expected_tip: Option<String>,
    pub empty_delta_tip: Option<String>,
}

/// Checks a received bundle's signed metadata against the origin's pin; both the manifest and the empty
/// delta must name exactly `refs/akort/dispatch/<their dispatch>/in` for the dispatch that was streamed.
pub fn check_claims(
    origin: &str,
    pinned: &[u8],
    received: &Received,
) -> Result<BundleClaims, DaemonError> {
    let (repo_id, dispatch_id, ref_name, epoch, fence) = match &received.metadata {
        Some(v1::bundle_chunk::Metadata::Manifest(manifest)) => {
            verify_manifest(pinned, manifest)?;
            check_digest(received, manifest)?;
            (
                &manifest.repo_id,
                &manifest.dispatch_id,
                &manifest.advertised_ref,
                manifest.owner_epoch,
                manifest.dispatch_fence,
            )
        }
        Some(v1::bundle_chunk::Metadata::EmptyDelta(notice)) => {
            verify_empty_delta(pinned, notice)?;
            if received.bytes != 0 || notice.base_sha != notice.tip_sha || !is_sha(&notice.tip_sha)
            {
                return Err(reject("an empty delta carries no bundle and names one tip"));
            }
            (
                &notice.repo_id,
                &notice.dispatch_id,
                &notice.ref_name,
                notice.owner_epoch,
                notice.dispatch_fence,
            )
        }
        _ => return Err(reject("a dispatch bundle needs a signed manifest")),
    };
    if *dispatch_id != received.dispatch_id {
        return Err(reject("manifest names another dispatch"));
    }
    if *ref_name != dispatch_in_ref(dispatch_id) {
        return Err(reject(format!(
            "dispatch {dispatch_id} must carry {}",
            dispatch_in_ref(dispatch_id)
        )));
    }
    let (prerequisites, expected_tip, empty_delta_tip) = match &received.metadata {
        Some(v1::bundle_chunk::Metadata::Manifest(manifest)) => (
            manifest.expected_prerequisites.clone(),
            Some(manifest.expected_tip_sha.clone()),
            None,
        ),
        Some(v1::bundle_chunk::Metadata::EmptyDelta(notice)) => {
            (Vec::new(), None, Some(notice.tip_sha.clone()))
        }
        _ => return Err(reject("a dispatch bundle needs a signed manifest")),
    };
    Ok(BundleClaims {
        dispatch_id: dispatch_id.clone(),
        binding: AttemptBinding {
            origin_env_id: origin.to_owned(),
            repo_id: repo_id.clone(),
            owner_epoch: epoch,
            dispatch_fence: fence,
            ref_name: ref_name.clone(),
        },
        prerequisites,
        expected_tip,
        empty_delta_tip,
    })
}

/// A typed refusal naming what the mirror lacks; the origin retries once with a full bundle (#15).
fn missing_receipt(dispatch_id: &str, shas: Vec<String>) -> v1::BundleReceipt {
    v1::BundleReceipt {
        dispatch_id: dispatch_id.to_owned(),
        accepted: false,
        missing: Some(v1::MissingPrerequisites { shas }),
        ..Default::default()
    }
}

/// Peer side of op A/B for a dispatch bundle: signed manifest against the origin's pin, digest, then
/// quarantine into the mirror. An `EmptyDeltaNotice` only stages a tip the mirror already holds.
/// §2.5: UNAVAILABLE until peer lanes finished boot reconcile (an embedded listener can serve before that).
pub async fn stream_git_bundle<S>(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    chunks: S,
) -> Result<v1::BundleReceipt, tonic::Status>
where
    S: tokio_stream::Stream<Item = Result<v1::BundleChunk, tonic::Status>> + Unpin,
{
    if !super::peer_lane::lanes_ready(daemon) {
        return Err(tonic::Status::unavailable("peer lanes are not ready"));
    }
    Ok(receive_dispatch_bundle(daemon, ctx, chunks).await?)
}

async fn receive_dispatch_bundle<S>(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    chunks: S,
) -> Result<v1::BundleReceipt, DaemonError>
where
    S: tokio_stream::Stream<Item = Result<v1::BundleChunk, tonic::Status>> + Unpin,
{
    let origin = mesh_sender(ctx)?.to_owned();
    let lanes = DispatchHost::for_daemon(daemon)?;
    let pinned = dispatch::pinned_ed25519(daemon, &origin).await?;
    receive_into_attempt(
        &lanes,
        chunks,
        async |received: Received, attempt_dir: PathBuf| {
            let claims = check_claims(&origin, &pinned, &received)?;
            let dispatch_id = claims.dispatch_id.clone();
            if tombstoned(daemon, &dispatch_id, claims.binding.dispatch_fence).await? {
                return Err(reject("late bundle for a tombstoned dispatch"));
            }
            let mirror = lanes.layout.mirror(&origin, &claims.binding.repo_id)?;
            lanes.owned_repo(&mirror, Vec::new())?;
            let attempt_id = attempt_dir
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| reject("attempt dir has no name"))?
                .to_owned();
            let request = QuarantineRequest {
                key: AttemptKey {
                    dispatch_id: dispatch_id.clone(),
                    attempt_id,
                    direction: QuarantineDirection::PeerReceive,
                },
                advertised_ref: claims.binding.ref_name.clone(),
                binding: claims.binding,
                attempt_dir: attempt_dir.clone(),
                bundle: received.path.clone(),
                mirror,
                mirror_alternates: Vec::new(),
                expected_prerequisites: claims.prerequisites,
                expected_tip: claims.expected_tip,
                ro_dir: lanes.layout.ro_dir(),
            };
            let quarantine = lanes.quarantine();
            let staged = match &claims.empty_delta_tip {
                Some(tip) => stage_present_tip(&quarantine, &request, tip, &pinned).await?,
                None => {
                    let missing = quarantine
                        .missing_prerequisites(&request, &request.expected_prerequisites)
                        .await?;
                    if !missing.is_empty() {
                        remove_attempt(&request.attempt_dir)?;
                        return Ok(missing_receipt(&dispatch_id, missing));
                    }
                    Staged::Done(quarantine.quarantine(&request, &pinned).await?)
                }
            };
            Ok(match staged {
                Staged::Missing(shas) => missing_receipt(&dispatch_id, shas),
                Staged::Done(staged) => v1::BundleReceipt {
                    dispatch_id,
                    accepted: true,
                    staging_ref: staged.staging_ref,
                    verified_tip_sha: staged.tip_sha,
                    ..Default::default()
                },
            })
        },
    )
    .await
}

/// Either staged, or the typed list of what the mirror lacks.
#[derive(Debug)]
pub enum Staged {
    Done(Quarantined),
    Missing(Vec<String>),
}

/// Empty delta: a tip the mirror no longer holds is typed missing (#15); a held tip reruns the S6 tree checks
/// (it may be an ancestor no quarantine ever checked, #12), then the create-only staging ref.
pub async fn stage_present_tip(
    quarantine: &Quarantine,
    request: &QuarantineRequest,
    tip: &str,
    pin: &[u8],
) -> Result<Staged, DaemonError> {
    let missing = quarantine
        .missing_prerequisites(request, &[tip.to_owned()])
        .await?;
    if !missing.is_empty() {
        remove_attempt(&request.attempt_dir)?;
        return Ok(Staged::Missing(missing));
    }
    quarantine.check_tree_at(request, tip).await?;
    quarantine.begin(request).await?;
    let key = &request.key;
    for (from, to) in [
        (QuarantineState::Receiving, QuarantineState::Verified),
        (
            QuarantineState::Verified,
            QuarantineState::ImportedUnreferenced,
        ),
    ] {
        let tip = (to == QuarantineState::ImportedUnreferenced).then_some(tip);
        if !quarantine.ledger.transition(key, from, to, tip).await? {
            return Err(reject(format!(
                "attempt {} is not {}",
                key.attempt_id,
                to.as_str()
            )));
        }
    }
    let staged = quarantine.reference(request, tip, pin).await?;
    remove_attempt(&request.attempt_dir)?;
    Ok(Staged::Done(staged))
}

/// Rows per A2 pass; the selection is the frozen `quarantine_attempts_gc_idx` scan.
pub const GC_BATCH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GcPass {
    pub processed: usize,
    /// A full batch ran and another row is already due: the caller self-wakes.
    pub more: bool,
}

#[derive(Debug, Clone)]
struct GcRow {
    key: AttemptKey,
    mirror: Option<(String, String)>,
    tip: Option<String>,
    claimed: bool,
    staged_at_ms: i64,
}

async fn gc_write<R: Send + 'static>(
    daemon: &AkortDaemon,
    write: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<R> + Send + 'static,
) -> Result<R, DaemonError> {
    daemon
        .host(move |tx| {
            write(tx.sql())
                .map_err(|_| crate::error::issue(akort_proto::v1::IssueCode::Unsupported))
        })
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
        .map_err(|_| DaemonError::Invalid("staged-attempt GC write rejected".into()))
}

const GC_DUE: &str = "direction = 'peer_receive' AND state = 'staged' AND pinned_at_ms IS NULL
     AND gc_done_at_ms IS NULL AND gc_due_at_ms <= ?1";

/// A2 (§2.7): one bounded pass over staged peer attempts no Start pinned within the TTL. An unclaimed row is
/// claimed in a writer tx first (a pin that won the race keeps it); an already claimed row (a crash or failed
/// removal after its claim) resumes straight to removal. Removal deletes exactly `AttemptKey::staging_ref()`
/// at its tip under the `MirrorLock`; an absent ref is done. Objects are never reclaimed (N7).
pub async fn collect_staged_attempts(
    host: &DispatchHost,
    wnow: i64,
) -> Result<GcPass, DaemonError> {
    let daemon = &host.daemon;
    let selected: Vec<GcRow> = daemon
        .query_ledger(move |sql| {
            let mut statement = sql.prepare(&format!(
                "SELECT dispatch_id, attempt_id, origin_env_id, repo_id, tip_sha, gc_claimed_at_ms, staged_at_ms
                 FROM quarantine_attempts WHERE {GC_DUE} ORDER BY gc_due_at_ms LIMIT {GC_BATCH}"
            ))?;
            let rows = statement.query_map(rusqlite::params![wnow], |row| {
                let origin: Option<String> = row.get(2)?;
                let repo: Option<String> = row.get(3)?;
                Ok(GcRow {
                    key: AttemptKey {
                        dispatch_id: row.get(0)?,
                        attempt_id: row.get(1)?,
                        direction: QuarantineDirection::PeerReceive,
                    },
                    mirror: origin.zip(repo),
                    tip: row.get(4)?,
                    claimed: row.get::<_, Option<i64>>(5)?.is_some(),
                    staged_at_ms: row.get::<_, Option<i64>>(6)?.unwrap_or(0),
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?;
    let processed = selected.len();
    let ttl = i64::try_from(super::quarantine::STAGED_ATTEMPT_TTL.as_millis()).unwrap_or(i64::MAX);
    let unclaimed: Vec<AttemptKey> = selected
        .iter()
        .filter(|row| !row.claimed)
        .map(|row| row.key.clone())
        .collect();
    let won: Vec<bool> = gc_write(daemon, move |sql| {
        unclaimed
            .iter()
            .map(|key| {
                let rows = sql.execute(
                    "UPDATE quarantine_attempts SET gc_claimed_at_ms = ?3
                     WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = 'peer_receive'
                       AND state = 'staged' AND pinned_at_ms IS NULL AND gc_claimed_at_ms IS NULL
                       AND staged_at_ms <= ?3 - ?4",
                    rusqlite::params![key.dispatch_id, key.attempt_id, wnow, ttl],
                )?;
                Ok(rows == 1)
            })
            .collect()
    })
    .await?;
    let mut won = won.into_iter();
    let removable: Vec<GcRow> = selected
        .into_iter()
        .filter(|row| row.claimed || won.next() == Some(true))
        .collect();

    let mut groups: std::collections::BTreeMap<Option<(String, String)>, Vec<GcRow>> =
        Default::default();
    for row in removable {
        groups.entry(row.mirror.clone()).or_default().push(row);
    }
    let (mut done, mut failed) = (Vec::new(), Vec::new());
    for (mirror, rows) in groups {
        match remove_staging_refs(host, mirror.as_ref(), &rows).await {
            Ok(()) => done.extend(rows.into_iter().map(|row| row.key)),
            Err(error) => {
                tracing::warn!(%error, "staged-attempt GC removal failed; backing off");
                failed.extend(rows);
            }
        }
    }
    let sweep = i64::try_from(super::host_keys::SWEEP_INTERVAL.as_millis()).unwrap_or(60_000);
    let next_due = gc_write(daemon, move |sql| {
        for key in &done {
            sql.execute(
                "UPDATE quarantine_attempts SET gc_done_at_ms = ?3
                 WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = 'peer_receive'
                   AND gc_claimed_at_ms IS NOT NULL AND gc_done_at_ms IS NULL",
                rusqlite::params![key.dispatch_id, key.attempt_id, wnow],
            )?;
        }
        for row in &failed {
            // Doubling backoff without a counter: wait as long as the row has been overdue, capped at 64 sweeps.
            let overdue = wnow.saturating_sub(row.staged_at_ms.saturating_add(ttl));
            let delay = overdue.clamp(sweep, 64 * sweep);
            sql.execute(
                "UPDATE quarantine_attempts SET gc_due_at_ms = ?3
                 WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = 'peer_receive'
                   AND gc_done_at_ms IS NULL",
                rusqlite::params![row.key.dispatch_id, row.key.attempt_id, wnow + delay],
            )?;
        }
        sql.query_row(
            &format!(
                "SELECT gc_due_at_ms FROM quarantine_attempts WHERE {GC_DUE}
                 ORDER BY gc_due_at_ms LIMIT 1"
            ),
            rusqlite::params![wnow],
            |row| row.get::<_, i64>(0),
        )
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })
    })
    .await?;
    Ok(GcPass {
        processed,
        more: processed == GC_BATCH && next_due.is_some(),
    })
}

/// Deletes each row's staging ref at its recorded tip in one transaction; refs already gone count as done.
async fn remove_staging_refs(
    host: &DispatchHost,
    mirror: Option<&(String, String)>,
    rows: &[GcRow],
) -> Result<(), DaemonError> {
    let (origin, repo) = mirror.ok_or_else(|| reject("attempt has no recorded mirror"))?;
    let path = host.layout.mirror(origin, repo)?;
    if !path.join("objects").is_dir() {
        return Ok(());
    }
    let _lock = super::quarantine::MirrorLock::acquire(&path).await?;
    let git = host.owned_repo(&path, Vec::new())?;
    let listed = git
        .run(&[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/akort/staging/",
        ])
        .await?
        .ok("for-each-ref")?;
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    let mut deletes = String::new();
    for row in rows {
        let staging = row.key.staging_ref();
        let Some(held) = listed.lines().find_map(|line| {
            line.split_once(' ')
                .filter(|(_, name)| *name == staging)
                .map(|(sha, _)| sha)
        }) else {
            continue;
        };
        if row.tip.as_deref() != Some(held) {
            return Err(reject(format!("{staging} moved off its staged tip")));
        }
        deletes.push_str(&format!("delete {staging} {held}\n"));
    }
    if deletes.is_empty() {
        return Ok(());
    }
    git.run_with_stdin(&["update-ref", "--stdin"], Some(deletes.as_bytes()))
        .await?
        .ok("update-ref -d")?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::containment::ContainmentPolicy;
    use crate::mesh::MeshRuntime;
    use crate::mesh::clock::SystemBootClock;
    use crate::mesh::lane_process;

    struct Held;

    impl EditFence for Held {
        fn still_held(&self) -> Result<(), DaemonError> {
            Ok(())
        }
    }

    fn host_git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "protocol.file.allow=always",
                "-C",
            ])
            .arg(repo)
            .args(args)
            .output()
            .expect("host git");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    }

    struct Fixture {
        root: PathBuf,
        sandbox: GitSandbox,
        repo: PathBuf,
        head: String,
    }

    impl Fixture {
        fn new() -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let root = PathBuf::from(format!("/tmp/akb-{}", &id[id.len() - 8..]));
            for dir in ["state", "data/ro", "data/repo", "data/wip"] {
                std::fs::create_dir_all(root.join(dir)).expect("dir");
            }
            let runtime = MeshRuntime::new(Arc::new(SystemBootClock));
            let sandbox = GitSandbox::new(
                ContainmentPolicy::new(),
                &root.join("state"),
                lane_process::test_launcher(&runtime, crate::SHIM_ENTRY),
                runtime.clock().clone(),
            )
            .expect("sandbox");
            let repo = root.join("data/repo");
            host_git(&repo, &["init", "-q", "-b", "main"]);
            std::fs::write(repo.join(".gitignore"), "ignored.txt\n").expect("ignore");
            std::fs::write(repo.join("a.txt"), "one\n").expect("a");
            host_git(&repo, &["add", "-A"]);
            host_git(&repo, &["commit", "-q", "-m", "one"]);
            let head = host_git(&repo, &["rev-parse", "HEAD"]);
            Self {
                root,
                sandbox,
                repo,
                head,
            }
        }

        fn request(&self, untracked: bool) -> WipRequest {
            WipRequest {
                dispatch_id: "d1".into(),
                worktree: self.repo.clone(),
                wip_dir: self.root.join("data/wip/d1"),
                ro_dir: self.root.join("data/ro"),
                include_untracked: untracked,
            }
        }

        fn user_state(&self) -> (Vec<u8>, String, String) {
            (
                std::fs::read(self.repo.join(".git/index")).expect("index"),
                host_git(&self.repo, &["for-each-ref"]),
                host_git(&self.repo, &["rev-parse", "HEAD"]),
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn wip_capture_snapshots_without_touching_the_user_repo() {
        let fx = Fixture::new();
        std::fs::write(fx.repo.join("a.txt"), "two\n").expect("modify");
        std::fs::write(fx.repo.join("new.txt"), "new\n").expect("untracked");
        std::fs::write(fx.repo.join("ignored.txt"), "secret\n").expect("ignored");
        let before = fx.user_state();
        let capture = capture_wip(&fx.sandbox, &Held, &fx.request(true), &WipLimits::default())
            .await
            .expect("capture");
        assert_eq!(
            fx.user_state(),
            before,
            "user index, refs and HEAD unchanged"
        );
        assert_ne!(capture.tip_sha, fx.head);
        let wip_dir = fx.root.join("data/wip/d1");
        let wip = ContainedGit::private(
            &fx.sandbox,
            &capture.wip_git,
            &wip_dir,
            &fx.root.join("data/ro"),
        )
        .with_alternates([capture.common_objects.clone()]);
        let listed = wip
            .run(&["ls-tree", "-r", "--name-only", &capture.ref_name])
            .await
            .expect("ls-tree");
        let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
        assert!(
            listed.contains("new.txt") && !listed.contains("ignored.txt"),
            "{listed}"
        );
        let body = wip
            .run(&["show", &format!("{}:a.txt", capture.ref_name)])
            .await
            .expect("show");
        assert_eq!(body.stdout, b"two\n");
        assert!(
            !fx.repo.join(".git").join(&capture.ref_name).exists(),
            "ref lives only in wip.git"
        );

        let out = wip_dir.join("out.bundle");
        let plan = BundlePlan::Incremental {
            base: fx.head.clone(),
        };
        let bundle = create_bundle(&wip, &capture.ref_name, &plan, &out)
            .await
            .expect("bundle")
            .expect("some");
        let heads = wip
            .run(&["bundle", "list-heads", bundle.to_str().expect("utf8")])
            .await
            .expect("heads");
        assert!(String::from_utf8_lossy(&heads.stdout).contains(&capture.tip_sha));
        assert_eq!(
            create_bundle(&wip, &capture.ref_name, &BundlePlan::Empty, &out)
                .await
                .expect("empty"),
            None
        );
    }

    fn set_mtime(path: &Path, when: std::time::SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open")
            .set_modified(when)
            .expect("set mtime");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn wip_capture_sees_a_same_size_edit_that_only_the_racy_check_catches() {
        use std::os::unix::fs::MetadataExt;

        let fx = Fixture::new();
        let (file, index) = (fx.repo.join("a.txt"), fx.repo.join(".git/index"));
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        // The capture git cannot see the user's config, so ctime must match too: edit within the entry's ctime second.
        let matched = (0..5).any(|_| {
            std::fs::write(&file, "one\n").expect("restore");
            set_mtime(&file, past);
            host_git(&fx.repo, &["update-index", "--refresh"]);
            let entry_ctime = std::fs::metadata(&file).expect("stat").ctime();
            std::fs::write(&file, "two\n").expect("edit");
            set_mtime(&file, past);
            std::fs::metadata(&file).expect("stat").ctime() == entry_ctime
        });
        assert!(matched, "could not edit within the entry's ctime second");
        set_mtime(&index, past);
        assert_eq!(
            host_git(&fx.repo, &["diff-index", "--name-only", "HEAD"]),
            "a.txt",
            "the user's own git catches the edit through the racy check"
        );

        let capture = capture_wip(
            &fx.sandbox,
            &Held,
            &fx.request(false),
            &WipLimits::default(),
        )
        .await
        .expect("capture");
        assert_ne!(capture.tip_sha, fx.head, "the edit must be captured");
        let wip = ContainedGit::private(
            &fx.sandbox,
            &capture.wip_git,
            &fx.root.join("data/wip/d1"),
            &fx.root.join("data/ro"),
        )
        .with_alternates([capture.common_objects.clone()]);
        let body = wip
            .run(&["show", &format!("{}:a.txt", capture.ref_name)])
            .await
            .expect("show");
        assert_eq!(body.stdout, b"two\n");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn clean_worktree_yields_head_and_untracked_stays_opt_in() {
        let fx = Fixture::new();
        std::fs::write(fx.repo.join("new.txt"), "new\n").expect("untracked");
        let capture = capture_wip(
            &fx.sandbox,
            &Held,
            &fx.request(false),
            &WipLimits::default(),
        )
        .await
        .expect("capture");
        assert_eq!(capture.tip_sha, fx.head, "no tracked change, no WIP commit");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn wip_bounds_reject_before_reading_content() {
        let fx = Fixture::new();
        std::fs::write(fx.repo.join("big.bin"), vec![0u8; 4096]).expect("big");
        let limits = WipLimits {
            max_file_bytes: 1024,
            ..WipLimits::default()
        };
        let error = capture_wip(&fx.sandbox, &Held, &fx.request(true), &limits)
            .await
            .expect_err("too big");
        assert!(error.to_string().contains("larger than"), "{error}");
        for i in 0..5 {
            std::fs::write(fx.repo.join(format!("u{i}")), "u").expect("u");
        }
        let limits = WipLimits {
            max_untracked: 3,
            ..WipLimits::default()
        };
        std::fs::remove_file(fx.repo.join("big.bin")).expect("rm");
        let error = capture_wip(&fx.sandbox, &Held, &fx.request(true), &limits)
            .await
            .expect_err("too many");
        assert!(error.to_string().contains("entries"), "{error}");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn negotiation_picks_the_newest_shared_candidate() {
        let fx = Fixture::new();
        std::fs::write(fx.repo.join("a.txt"), "two\n").expect("modify");
        host_git(&fx.repo, &["commit", "-q", "-am", "two"]);
        let tip = host_git(&fx.repo, &["rev-parse", "HEAD"]);
        let mirror_dir = fx.root.join("data/mirror.git");
        std::fs::create_dir_all(&mirror_dir).expect("mirror");
        let mirror = ContainedGit::private(
            &fx.sandbox,
            &mirror_dir,
            &mirror_dir,
            &fx.root.join("data/ro"),
        );
        mirror.init().expect("init");
        let candidates = vec![tip.clone(), fx.head.clone()];
        let none = answer_negotiation(&mirror, &candidates)
            .await
            .expect("none");
        assert_eq!(
            BundlePlan::from_response(&tip, &none).expect("plan"),
            BundlePlan::Full
        );
        host_git(
            &fx.repo,
            &[
                "push",
                "-q",
                mirror_dir.to_str().expect("utf8"),
                &format!("{}:refs/heads/base", fx.head),
            ],
        );
        let one = answer_negotiation(&mirror, &candidates).await.expect("one");
        assert_eq!(
            BundlePlan::from_response(&tip, &one).expect("plan"),
            BundlePlan::Incremental {
                base: fx.head.clone()
            }
        );
        host_git(
            &fx.repo,
            &[
                "push",
                "-q",
                mirror_dir.to_str().expect("utf8"),
                "main:refs/heads/tip",
            ],
        );
        let all = answer_negotiation(&mirror, &candidates).await.expect("all");
        assert_eq!(
            BundlePlan::from_response(&tip, &all).expect("plan"),
            BundlePlan::Empty
        );
        assert!(answer_negotiation(&mirror, &["HEAD".into()]).await.is_err());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn chunks_round_trip_and_the_receiver_enforces_order_cap_and_digest() {
        let fx = Fixture::new();
        let source = fx.root.join("data/wip/src.bin");
        let body: Vec<u8> = (0..150 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::write(&source, &body).expect("source");
        let manifest = v1::BundleManifest {
            dispatch_id: "d1".into(),
            bundle_sha256: hex::encode(file_sha256(&source).expect("sha")),
            ..Default::default()
        };
        let sent: Vec<v1::BundleChunk> = chunks(
            &source,
            "d1",
            Some(v1::bundle_chunk::Metadata::Manifest(manifest.clone())),
        )
        .expect("chunks")
        .collect::<Result<_, _>>()
        .expect("read");
        assert_eq!(sent.len(), 3);
        assert!(sent[2].final_chunk && sent[1].metadata.is_none());

        let mut receiver = BundleReceiver::create(&fx.root.join("data/wip/in.bundle"), 1 << 20)
            .await
            .expect("rx");
        let mut done = None;
        for chunk in sent.clone() {
            done = receiver.push(chunk).await.expect("push");
        }
        let received = done.expect("final");
        check_digest(&received, &manifest).expect("digest");
        assert_eq!(std::fs::read(&received.path).expect("bytes"), body);

        let mut out_of_order = BundleReceiver::create(&fx.root.join("data/wip/b"), 1 << 20)
            .await
            .expect("rx");
        assert!(out_of_order.push(sent[1].clone()).await.is_err());
        let mut capped = BundleReceiver::create(&fx.root.join("data/wip/c"), 100 * 1024)
            .await
            .expect("rx");
        capped.push(sent[0].clone()).await.expect("first");
        assert!(capped.push(sent[1].clone()).await.is_err());
        let tampered = v1::BundleManifest {
            bundle_sha256: "00".repeat(32),
            ..manifest
        };
        assert!(check_digest(&received, &tampered).is_err());
    }

    #[test]
    fn manifest_signature_binds_every_field_and_the_digest_format() {
        let key = SigningKey::from_bytes(&[7; 32]);
        let pinned = key.verifying_key().to_bytes();
        let mut manifest = v1::BundleManifest {
            dispatch_id: "d1".into(),
            repo_id: "r".into(),
            expected_prerequisites: vec!["b".repeat(40), "a".repeat(40)],
            advertised_ref: "refs/akort/dispatch/d1/in".into(),
            expected_tip_sha: "c".repeat(40),
            bundle_sha256: "e".repeat(64),
            owner_epoch: 2,
            dispatch_fence: 3,
            ..Default::default()
        };
        sign_manifest(&key, &mut manifest);
        verify_manifest(&pinned, &manifest).expect("verifies");

        let mut reordered = manifest.clone();
        reordered.expected_prerequisites.reverse();
        verify_manifest(&pinned, &reordered).expect("prerequisites are a set");

        let other = SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes();
        assert!(verify_manifest(&other, &manifest).is_err());
        let mut fenced = manifest.clone();
        fenced.dispatch_fence = 4;
        assert!(verify_manifest(&pinned, &fenced).is_err());
        for bad in [
            "E".repeat(64),
            "e".repeat(63),
            format!("{}g", "e".repeat(63)),
        ] {
            let mut malformed = manifest.clone();
            malformed.bundle_sha256 = bad;
            sign_manifest(&key, &mut malformed);
            assert!(verify_manifest(&pinned, &malformed).is_err());
        }
    }

    fn mesh_ctx(env_id: &str) -> ConnCtx {
        use crate::mesh::{ChannelBinding, Locality, MeshPeer, Transport};
        ConnCtx {
            locality: Locality::Remote,
            transport: Transport::MeshNoise,
            binding: ChannelBinding::Noise([4; 32]),
            mesh_peer: Some(MeshPeer {
                env_id: env_id.to_owned(),
                noise_static: [1; 32],
            }),
            device_static: None,
        }
    }

    fn negotiation(tip: &str) -> v1::NegotiateBundleRefsRequest {
        v1::NegotiateBundleRefsRequest {
            repo_id: "repo1".into(),
            candidate_tips: vec![tip.to_owned()],
            ..Default::default()
        }
    }

    /// Two pinned origins, `env-a` and `env-b`, on a daemon with a mesh work root under `root`.
    async fn two_origin_daemon(root: &Path) -> Arc<AkortDaemon> {
        use crate::mesh::PeerPin;
        let daemon = AkortDaemon::open(
            crate::daemon::DaemonConfig::new(root.join("state"))
                .with_mesh_work_root(root.join("work")),
        )
        .expect("daemon");
        daemon
            .host(|tx| {
                for (env, key) in [("env-a", 1u8), ("env-b", 2u8)] {
                    let pin = PeerPin {
                        env_id: env.into(),
                        ed25519_pub: [key; 32],
                        noise_x25519_pub: [key; 32],
                        sealing_x25519_pub: [key; 32],
                        revoked: false,
                    };
                    crate::mesh::pin_peer(tx, &pin, 1)?;
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("pins");
        daemon
    }

    fn scratch_root(tag: &str) -> PathBuf {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/{tag}-{}", &id[id.len() - 8..]));
        std::fs::create_dir_all(&root).expect("root");
        root
    }

    #[tokio::test]
    async fn negotiation_refuses_revoked_and_unpinned_origins_before_any_mirror() {
        let root = scratch_root("akneg");
        let daemon = two_origin_daemon(&root).await;
        daemon
            .host(|tx| crate::mesh::revoke_peer_pin(tx, "env-b"))
            .await
            .expect("host")
            .expect("revoke");
        let tip = "a".repeat(40);
        for env in ["env-b", "env-c"] {
            let refused = negotiate_bundle_refs(&daemon, &mesh_ctx(env), negotiation(&tip)).await;
            assert!(refused.is_err(), "{env} must be refused");
        }
        assert!(
            !root.join("work/mirrors").exists(),
            "a refused negotiation never creates a mirror"
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    #[tokio::test]
    async fn negotiation_answers_only_from_the_callers_own_mirror() {
        let root = scratch_root("akneg2");
        let daemon = two_origin_daemon(&root).await;
        let host = DispatchHost::new(
            &daemon,
            lane_process::test_launcher(daemon.mesh(), crate::SHIM_ENTRY),
        )
        .expect("host");
        let theirs = host.layout.mirror("env-a", "repo1").expect("mirror");
        host.owned_repo(&theirs, Vec::new()).expect("init");
        let src = root.join("src");
        std::fs::create_dir_all(&src).expect("src");
        host_git(&src, &["init", "-q", "-b", "main"]);
        std::fs::write(src.join("f.txt"), "secret\n").expect("write");
        host_git(&src, &["add", "-A"]);
        host_git(&src, &["commit", "-q", "-m", "a"]);
        let tip = host_git(&src, &["rev-parse", "HEAD"]);
        host_git(
            &src,
            &[
                "push",
                "-q",
                theirs.to_str().expect("utf8"),
                "main:refs/heads/base",
            ],
        );

        let probe = negotiate_with(&host, "env-b", &negotiation(&tip))
            .await
            .expect("answered");
        assert_eq!(
            probe.peer_base_sha, None,
            "env-b learns nothing about env-a's objects"
        );
        assert!(
            !host.layout.mirror("env-b", "repo1").expect("path").exists(),
            "negotiation never creates the caller's mirror"
        );
        let own = negotiate_with(&host, "env-a", &negotiation(&tip))
            .await
            .expect("answered");
        assert_eq!(own.peer_base_sha.as_deref(), Some(tip.as_str()));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn wip_limits_count_staged_only_changes() {
        let fx = Fixture::new();
        std::fs::write(fx.repo.join("a.txt"), vec![b'x'; 6 * 1024]).expect("staged");
        host_git(&fx.repo, &["add", "a.txt"]);
        let limits = WipLimits {
            max_total_bytes: 4096,
            ..WipLimits::default()
        };
        let error = capture_wip(&fx.sandbox, &Held, &fx.request(false), &limits)
            .await
            .expect_err("a staged-only change counts against the budget");
        assert!(error.to_string().contains("WIP larger"), "{error}");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_path_both_staged_and_modified_counts_once() {
        let fx = Fixture::new();
        std::fs::write(fx.repo.join("a.txt"), vec![b'x'; 3 * 1024]).expect("staged");
        host_git(&fx.repo, &["add", "a.txt"]);
        std::fs::write(fx.repo.join("a.txt"), vec![b'y'; 3 * 1024]).expect("modified");
        let limits = WipLimits {
            max_total_bytes: 4096,
            ..WipLimits::default()
        };
        let capture = capture_wip(&fx.sandbox, &Held, &fx.request(false), &limits)
            .await
            .expect("one path, sized once");
        assert_ne!(capture.tip_sha, fx.head);
    }

    fn signed_manifest(key: &SigningKey, dispatch_id: &str, ref_name: &str) -> v1::BundleManifest {
        let mut manifest = v1::BundleManifest {
            dispatch_id: dispatch_id.into(),
            repo_id: "repo1".into(),
            advertised_ref: ref_name.into(),
            expected_tip_sha: "c".repeat(40),
            bundle_sha256: hex::encode([7u8; 32]),
            owner_epoch: 2,
            dispatch_fence: 3,
            ..Default::default()
        };
        sign_manifest(key, &mut manifest);
        manifest
    }

    fn signed_empty_delta(
        key: &SigningKey,
        dispatch_id: &str,
        ref_name: &str,
    ) -> v1::EmptyDeltaNotice {
        let tip = "d".repeat(40);
        let sig = canon::sign(
            key,
            &canon::empty_delta_notice(&canon::EmptyDeltaFields {
                repo_id: "repo1",
                base_sha: &tip,
                tip_sha: &tip,
                ref_name,
                dispatch_id,
                owner_epoch: 2,
                dispatch_fence: 3,
            }),
        )
        .to_vec();
        v1::EmptyDeltaNotice {
            repo_id: "repo1".into(),
            base_sha: tip.clone(),
            tip_sha: tip,
            ref_name: ref_name.into(),
            dispatch_id: dispatch_id.into(),
            owner_epoch: 2,
            dispatch_fence: 3,
            sender_ed25519_sig: sig,
        }
    }

    fn received_with(metadata: v1::bundle_chunk::Metadata, bytes: u64) -> Received {
        Received {
            path: PathBuf::new(),
            dispatch_id: "d1".into(),
            sha256: [7; 32],
            bytes,
            metadata: Some(metadata),
        }
    }

    #[test]
    fn a_manifest_for_another_dispatch_ref_is_rejected() {
        use v1::bundle_chunk::Metadata;
        let key = SigningKey::from_bytes(&[7; 32]);
        let pinned = key.verifying_key().to_bytes();
        for wrong in [
            "refs/akort/dispatch/d2/in",
            "refs/heads/main",
            "refs/akort/dispatch/d1/out",
        ] {
            let manifest = Metadata::Manifest(signed_manifest(&key, "d1", wrong));
            let error = check_claims("env-a", &pinned, &received_with(manifest, 10))
                .expect_err("manifest names a foreign ref");
            assert!(error.to_string().contains("must carry"), "{error}");
            let notice = Metadata::EmptyDelta(signed_empty_delta(&key, "d1", wrong));
            let error = check_claims("env-a", &pinned, &received_with(notice, 0))
                .expect_err("empty delta names a foreign ref");
            assert!(error.to_string().contains("must carry"), "{error}");
        }
        let right = dispatch_in_ref("d1");
        let claims = check_claims(
            "env-a",
            &pinned,
            &received_with(Metadata::Manifest(signed_manifest(&key, "d1", &right)), 10),
        )
        .expect("manifest");
        assert_eq!(
            claims.binding,
            AttemptBinding {
                origin_env_id: "env-a".into(),
                repo_id: "repo1".into(),
                owner_epoch: 2,
                dispatch_fence: 3,
                ref_name: right.clone(),
            }
        );
        assert_eq!(claims.expected_tip, Some("c".repeat(40)));
        let claims = check_claims(
            "env-a",
            &pinned,
            &received_with(
                Metadata::EmptyDelta(signed_empty_delta(&key, "d1", &right)),
                0,
            ),
        )
        .expect("empty delta");
        assert_eq!(claims.empty_delta_tip, Some("d".repeat(40)));
        assert_eq!(claims.binding.ref_name, right);
    }

    /// A peer host over a two-origin daemon, with `env-a`'s `repo1` mirror holding `base`.
    struct PeerFixture {
        root: PathBuf,
        daemon: Arc<AkortDaemon>,
        host: DispatchHost,
        src: PathBuf,
        mirror: PathBuf,
        base: String,
    }

    impl Drop for PeerFixture {
        fn drop(&mut self) {
            self.daemon.shutdown();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    const STAGED_AT: i64 = 1_000;
    /// `env-a`'s pinned ed25519 key in [`two_origin_daemon`].
    const ENV_A_PIN: [u8; 32] = [1; 32];

    fn ttl() -> i64 {
        i64::try_from(super::super::quarantine::STAGED_ATTEMPT_TTL.as_millis()).expect("ttl")
    }

    /// One seeded `quarantine_attempts` row of dispatch `d1` in `env-a`'s `repo1`.
    struct Seed {
        attempt: String,
        state: &'static str,
        staged_at: i64,
        pinned: Option<i64>,
        claimed: Option<i64>,
        bound: bool,
        with_ref: bool,
    }

    impl Seed {
        fn staged(attempt: impl Into<String>) -> Self {
            Self {
                attempt: attempt.into(),
                state: "staged",
                staged_at: STAGED_AT,
                pinned: None,
                claimed: None,
                bound: true,
                with_ref: true,
            }
        }
    }

    impl PeerFixture {
        async fn new(tag: &str) -> Self {
            let root = scratch_root(tag);
            let daemon = two_origin_daemon(&root).await;
            let host = DispatchHost::new(
                &daemon,
                lane_process::test_launcher(daemon.mesh(), crate::SHIM_ENTRY),
            )
            .expect("host");
            let mirror = host.layout.mirror("env-a", "repo1").expect("mirror");
            host.owned_repo(&mirror, Vec::new()).expect("init");
            let src = root.join("src");
            std::fs::create_dir_all(&src).expect("src");
            host_git(&src, &["init", "-q", "-b", "main"]);
            std::fs::write(src.join("f.txt"), "base\n").expect("write");
            host_git(&src, &["add", "-A"]);
            host_git(&src, &["commit", "-q", "-m", "base"]);
            let base = host_git(&src, &["rev-parse", "HEAD"]);
            host_git(
                &src,
                &[
                    "push",
                    "-q",
                    mirror.to_str().expect("utf8"),
                    "main:refs/heads/base",
                ],
            );
            Self {
                root,
                daemon,
                host,
                src,
                mirror,
                base,
            }
        }

        fn binding(&self) -> AttemptBinding {
            AttemptBinding {
                origin_env_id: "env-a".into(),
                repo_id: "repo1".into(),
                owner_epoch: 1,
                dispatch_fence: 1,
                ref_name: dispatch_in_ref("d1"),
            }
        }

        fn key(attempt: &str) -> AttemptKey {
            AttemptKey {
                dispatch_id: "d1".into(),
                attempt_id: attempt.into(),
                direction: QuarantineDirection::PeerReceive,
            }
        }

        async fn seed(&self, seeds: Vec<Seed>) {
            let tip = self.base.clone();
            let refs: String = seeds
                .iter()
                .filter(|seed| seed.with_ref)
                .map(|seed| format!("create refs/akort/staging/d1/{} {tip}\n", seed.attempt))
                .collect();
            let ttl = ttl();
            self.daemon
                .host(move |tx| {
                    for seed in &seeds {
                        let (origin, repo) = if seed.bound {
                            (Some("env-a"), Some("repo1"))
                        } else {
                            (None, None)
                        };
                        tx.sql()
                            .execute(
                                "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state, tip_sha,
                                   origin_env_id, repo_id, owner_epoch, dispatch_fence, ref_name,
                                   staged_at_ms, gc_due_at_ms, pinned_at_ms, gc_claimed_at_ms, pin_ed25519)
                                 VALUES ('d1', ?1, 'peer_receive', ?2, ?3, ?4, ?5, 1, 1, 'refs/akort/dispatch/d1/in',
                                   ?6, ?6 + ?7, ?8, ?9, (SELECT ed25519_pub FROM mesh_peer_pins WHERE env_id = ?4))",
                                rusqlite::params![
                                    seed.attempt,
                                    seed.state,
                                    tip,
                                    origin,
                                    repo,
                                    seed.staged_at,
                                    ttl,
                                    seed.pinned,
                                    seed.claimed
                                ],
                            )
                            .expect("seed");
                    }
                    Ok(())
                })
                .await
                .expect("host")
                .expect("seed");
            if !refs.is_empty() {
                let out = Command::new("git")
                    .arg("-C")
                    .arg(&self.mirror)
                    .args(["update-ref", "--stdin"])
                    .stdin(Stdio::piped())
                    .spawn()
                    .and_then(|mut child| {
                        use std::io::Write;
                        child
                            .stdin
                            .take()
                            .expect("stdin")
                            .write_all(refs.as_bytes())?;
                        child.wait()
                    })
                    .expect("refs");
                assert!(out.success());
            }
        }

        fn refs(&self) -> String {
            host_git(
                &self.mirror,
                &["for-each-ref", "--format=%(objectname) %(refname)"],
            )
        }

        fn has_ref(&self, attempt: &str) -> bool {
            Command::new("git")
                .arg("-C")
                .arg(&self.mirror)
                .args([
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/akort/staging/d1/{attempt}"),
                ])
                .output()
                .expect("git")
                .status
                .success()
        }

        /// `(gc_claimed_at_ms, gc_done_at_ms, gc_due_at_ms)`.
        async fn gc(&self, attempt: &str) -> (Option<i64>, Option<i64>, Option<i64>) {
            let attempt = attempt.to_owned();
            self.daemon
                .query_ledger(move |sql| {
                    Ok(sql.query_row(
                        "SELECT gc_claimed_at_ms, gc_done_at_ms, gc_due_at_ms FROM quarantine_attempts
                         WHERE dispatch_id = 'd1' AND attempt_id = ?1",
                        [attempt],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )?)
                })
                .await
                .expect("row")
        }

        async fn pin(&self, attempt: &str, wnow: i64) -> bool {
            let (key, binding) = (Self::key(attempt), self.binding());
            self.daemon
                .host(move |tx| {
                    super::super::quarantine::pin_staged_attempt(tx.sql(), &key, &binding, wnow)
                        .map_err(|_| crate::error::issue(akort_proto::v1::IssueCode::Unsupported))
                })
                .await
                .expect("host")
                .expect("pin")
        }

        fn empty_delta_request(&self, attempt: &str) -> QuarantineRequest {
            let attempt_dir = self
                .host
                .layout
                .attempt_dir("d1", attempt)
                .expect("attempt");
            std::fs::create_dir_all(attempt_dir.join("rw")).expect("rw");
            QuarantineRequest {
                key: Self::key(attempt),
                binding: self.binding(),
                bundle: attempt_dir.join("rw/in.bundle"),
                attempt_dir,
                mirror: self.mirror.clone(),
                mirror_alternates: Vec::new(),
                advertised_ref: dispatch_in_ref("d1"),
                expected_prerequisites: Vec::new(),
                expected_tip: None,
                ro_dir: self.host.layout.ro_dir(),
            }
        }

        async fn rows(&self) -> i64 {
            self.daemon
                .query_ledger(|sql| {
                    Ok(
                        sql.query_row("SELECT COUNT(*) FROM quarantine_attempts", [], |row| {
                            row.get(0)
                        })?,
                    )
                })
                .await
                .expect("count")
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn empty_delta_naming_an_unchecked_ancestor_is_rejected() {
        let fx = PeerFixture::new("akem").await;
        std::fs::write(fx.src.join(".gitattributes"), "* filter=lfs\n").expect("attrs");
        host_git(&fx.src, &["add", "-A"]);
        host_git(&fx.src, &["commit", "-q", "-m", "unchecked"]);
        let ancestor = host_git(&fx.src, &["rev-parse", "HEAD"]);
        host_git(&fx.src, &["rm", "-q", ".gitattributes"]);
        host_git(&fx.src, &["commit", "-q", "-m", "checked"]);
        let checked = host_git(&fx.src, &["rev-parse", "HEAD"]);
        host_git(
            &fx.src,
            &[
                "push",
                "-q",
                fx.mirror.to_str().expect("utf8"),
                "main:refs/heads/checked",
            ],
        );
        let quarantine = fx.host.quarantine();
        stage_present_tip(
            &quarantine,
            &fx.empty_delta_request("e1"),
            &ancestor,
            &ENV_A_PIN,
        )
        .await
        .expect_err("the ancestor's tree was never S6-checked");
        assert!(!fx.has_ref("e1"));
        assert_eq!(
            fx.rows().await,
            0,
            "no attempt row before the tree checks pass"
        );
        let staged = stage_present_tip(
            &quarantine,
            &fx.empty_delta_request("e2"),
            &checked,
            &ENV_A_PIN,
        )
        .await
        .expect("a clean tip stages");
        let Staged::Done(staged) = staged else {
            panic!("{staged:?}");
        };
        assert_eq!(staged.tip_sha.as_deref(), Some(checked.as_str()));
        assert!(fx.has_ref("e2"));
    }

    #[tokio::test]
    async fn stream_git_bundle_answers_unavailable_until_peer_lanes_are_ready() {
        let root = scratch_root("aknr");
        let daemon = two_origin_daemon(&root).await;
        let ctx = ConnCtx {
            mesh_peer: Some(crate::mesh::MeshPeer {
                env_id: "env-a".into(),
                noise_static: [1; 32],
            }),
            ..ConnCtx::from_peer_transport(crate::daemon::PeerTransport::InProcess)
        };
        let chunks = tokio_stream::iter(Vec::<Result<v1::BundleChunk, tonic::Status>>::new());
        let refused = stream_git_bundle(&daemon, &ctx, chunks)
            .await
            .expect_err("not ready");
        assert_eq!(refused.code(), tonic::Code::Unavailable, "{refused:?}");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_re_pair_under_a_new_key_never_stages_a_receive_verified_under_the_old_one() {
        let fx = PeerFixture::new("akrp").await;
        let new_key = [3u8; 32];
        fx.daemon
            .host(move |tx| {
                crate::mesh::revoke_peer_pin(tx, "env-a")?;
                let pin = crate::mesh::PeerPin {
                    env_id: "env-a".into(),
                    ed25519_pub: new_key,
                    noise_x25519_pub: new_key,
                    sealing_x25519_pub: new_key,
                    revoked: false,
                };
                crate::mesh::pin_peer(tx, &pin, 2)
            })
            .await
            .expect("host")
            .expect("re-pair");
        let quarantine = fx.host.quarantine();
        stage_present_tip(
            &quarantine,
            &fx.empty_delta_request("e1"),
            &fx.base,
            &ENV_A_PIN,
        )
        .await
        .expect_err("verified under the revoked key");
        let state: String = fx
            .daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT state FROM quarantine_attempts WHERE attempt_id = 'e1'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .expect("row");
        assert_eq!(state, "imported_unreferenced", "never staged");
        let staged = stage_present_tip(
            &quarantine,
            &fx.empty_delta_request("e2"),
            &fx.base,
            &new_key,
        )
        .await
        .expect("the live key stages");
        assert!(matches!(staged, Staged::Done(_)), "{staged:?}");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_vanished_empty_delta_tip_is_typed_missing() {
        let fx = PeerFixture::new("akvm").await;
        std::fs::write(fx.src.join("g.txt"), "g\n").expect("write");
        host_git(&fx.src, &["add", "-A"]);
        host_git(&fx.src, &["commit", "-q", "-m", "never sent"]);
        let vanished = host_git(&fx.src, &["rev-parse", "HEAD"]);
        let request = fx.empty_delta_request("e1");
        let staged = stage_present_tip(&fx.host.quarantine(), &request, &vanished, &ENV_A_PIN)
            .await
            .expect("typed, not an error");
        let Staged::Missing(shas) = staged else {
            panic!("{staged:?}");
        };
        assert_eq!(shas, vec![vanished]);
        assert_eq!(
            missing_receipt("d1", shas)
                .missing
                .map(|missing| missing.shas.len()),
            Some(1)
        );
        assert!(!request.attempt_dir.exists());
        assert_eq!(fx.rows().await, 0);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn staged_attempts_past_ttl_are_collected_unless_started_or_unproven() {
        let fx = PeerFixture::new("akgc1").await;
        let wnow = STAGED_AT + ttl() + 1;
        fx.seed(vec![
            Seed::staged("old"),
            Seed {
                pinned: Some(STAGED_AT + 5),
                ..Seed::staged("started")
            },
            Seed {
                staged_at: wnow - 10,
                ..Seed::staged("young")
            },
            Seed {
                state: "imported_unreferenced",
                ..Seed::staged("unproven")
            },
        ])
        .await;
        let before = fx.refs();
        let pass = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
        assert_eq!(
            pass,
            GcPass {
                processed: 1,
                more: false
            }
        );
        assert!(!fx.has_ref("old"), "AttemptKey::staging_ref() is removed");
        let kept: Vec<&str> = before
            .lines()
            .filter(|line| !line.ends_with("refs/akort/staging/d1/old"))
            .collect();
        assert_eq!(
            fx.refs(),
            kept.join("\n"),
            "every other ref is byte-identical"
        );
        assert_eq!(
            fx.gc("old").await,
            (Some(wnow), Some(wnow), Some(STAGED_AT + ttl()))
        );
        for attempt in ["started", "young", "unproven"] {
            assert_eq!(fx.gc(attempt).await.1, None, "{attempt}");
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn gc_claim_before_admit_refuses_a_new_start_but_not_an_exact_replay() {
        let fx = PeerFixture::new("akgc2").await;
        let wnow = STAGED_AT + ttl() + 1;
        fx.seed(vec![
            Seed::staged("fresh"),
            Seed {
                pinned: Some(STAGED_AT + 5),
                ..Seed::staged("replayed")
            },
        ])
        .await;
        collect_staged_attempts(&fx.host, wnow).await.expect("pass");
        assert_eq!(fx.gc("fresh").await.0, Some(wnow), "claimed");
        assert!(
            !fx.pin("fresh", wnow).await,
            "a new Start after the claim is refused"
        );
        assert!(
            !fx.pin("fresh", STAGED_AT + 1).await,
            "the claim alone refuses it, even inside the TTL"
        );
        assert!(
            fx.pin("replayed", wnow).await,
            "an exact replay stays admitted"
        );
        assert!(fx.has_ref("replayed"));
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn admit_before_gc_claim_pins_the_attempt() {
        let fx = PeerFixture::new("akgc3").await;
        fx.seed(vec![Seed::staged("a")]).await;
        assert!(fx.pin("a", STAGED_AT + 1).await);
        let pass = collect_staged_attempts(&fx.host, STAGED_AT + 2 * ttl())
            .await
            .expect("pass");
        assert_eq!(pass.processed, 0, "a pinned row leaves the GC index");
        assert!(fx.has_ref("a"));
        assert_eq!(fx.gc("a").await.0, None);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn restart_after_ref_deletion_before_gc_done_completes_idempotently() {
        let fx = PeerFixture::new("akgc4").await;
        let wnow = STAGED_AT + ttl() + 1;
        fx.seed(vec![
            Seed {
                claimed: Some(5),
                with_ref: false,
                ..Seed::staged("gone")
            },
            Seed {
                claimed: Some(5),
                ..Seed::staged("kept")
            },
        ])
        .await;
        let pass = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
        assert_eq!(pass.processed, 2);
        for attempt in ["gone", "kept"] {
            let (claimed, done, _) = fx.gc(attempt).await;
            assert_eq!(
                claimed,
                Some(5),
                "{attempt}: the resume branch runs no claim tx"
            );
            assert_eq!(done, Some(wnow), "{attempt}");
        }
        assert!(!fx.has_ref("kept"));
        let again = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
        assert_eq!(again.processed, 0);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn an_eligible_row_behind_a_fully_pinned_and_failing_batch_is_collected() {
        let fx = PeerFixture::new("akgc5").await;
        let mut seeds: Vec<Seed> = (0..10)
            .map(|i| Seed {
                pinned: Some(STAGED_AT + 1),
                ..Seed::staged(format!("pinned{i}"))
            })
            .collect();
        seeds.extend((0..GC_BATCH).map(|i| Seed {
            bound: false,
            with_ref: false,
            ..Seed::staged(format!("failing{i}"))
        }));
        seeds.push(Seed {
            staged_at: STAGED_AT + 1_000,
            ..Seed::staged("eligible")
        });
        fx.seed(seeds).await;
        let wnow = STAGED_AT + 1_000 + ttl() + 1;
        let first = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
        assert_eq!(
            first,
            GcPass {
                processed: GC_BATCH,
                more: true
            }
        );
        assert!(fx.has_ref("eligible"));
        let backed_off = fx.gc("failing0").await;
        assert!(backed_off.2.is_some_and(|due| due > wnow), "{backed_off:?}");
        assert_eq!(backed_off.1, None);
        let second = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
        assert_eq!(
            second,
            GcPass {
                processed: 1,
                more: false
            }
        );
        assert!(!fx.has_ref("eligible"));
        assert!(fx.has_ref("pinned0"));
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_full_batch_of_already_claimed_rows_is_resumed_and_does_not_hide_an_eligible_row() {
        let fx = PeerFixture::new("akgc6").await;
        let mut seeds: Vec<Seed> = (0..GC_BATCH)
            .map(|i| Seed {
                claimed: Some(5),
                with_ref: i % 2 == 0,
                ..Seed::staged(format!("claimed{i}"))
            })
            .collect();
        seeds.push(Seed {
            staged_at: STAGED_AT + 1_000,
            ..Seed::staged("eligible")
        });
        fx.seed(seeds).await;
        let wnow = STAGED_AT + 1_000 + ttl() + 1;
        let first = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
        assert_eq!(
            first,
            GcPass {
                processed: GC_BATCH,
                more: true
            }
        );
        for i in 0..GC_BATCH {
            let attempt = format!("claimed{i}");
            assert_eq!(
                fx.gc(&attempt).await,
                (Some(5), Some(wnow), Some(STAGED_AT + ttl()))
            );
            assert!(!fx.has_ref(&attempt));
        }
        assert!(fx.has_ref("eligible"));
        let second = collect_staged_attempts(&fx.host, wnow).await.expect("pass");
        assert_eq!(
            second,
            GcPass {
                processed: 1,
                more: false
            }
        );
        assert!(!fx.has_ref("eligible"));
    }
}
