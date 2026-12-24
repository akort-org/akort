//! B3 · S6 op W and the bundle wire: ref negotiation, WIP bundle creation, 64 KiB chunk streaming.
//!
//! Op W snapshots a worktree without mutating it: the real index is copied, objects go to a private
//! `wip.git` (alternates → the repo's common objects), and the dispatch ref lives in `wip.git` only.
//! Every entry is counted and sized before any content is read.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use akort_mesh::canon;
use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::git::{ContainedGit, GitLimits, GitSandbox};
use super::quarantine::{
    AttemptBinding, AttemptKey, Quarantine, QuarantineRequest, Quarantined, remove_attempt,
};
use super::{ConnCtx, QuarantineState};
use crate::containment::SpawnIo;
use crate::error::DaemonError;
use crate::v1;

pub const CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_CANDIDATE_TIPS: usize = 64;

#[doc(hidden)]
pub fn reject(message: impl Into<String>) -> DaemonError {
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
#[doc(hidden)]
pub fn check_candidates(candidate_tips: &[String]) -> Result<(), DaemonError> {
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
#[doc(hidden)]
pub fn resolve_git_dir(worktree: &Path) -> Result<PathBuf, DaemonError> {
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

#[doc(hidden)]
pub fn mesh_sender(ctx: &ConnCtx) -> Result<&str, DaemonError> {
    ctx.mesh_peer
        .as_ref()
        .map(|peer| peer.env_id.as_str())
        .ok_or_else(|| reject("bundle RPCs need an authenticated mesh peer"))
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
#[doc(hidden)]
pub fn missing_receipt(dispatch_id: &str, shas: Vec<String>) -> v1::BundleReceipt {
    v1::BundleReceipt {
        dispatch_id: dispatch_id.to_owned(),
        accepted: false,
        missing: Some(v1::MissingPrerequisites { shas }),
        ..Default::default()
    }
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
#[doc(hidden)]
pub struct GcRow {
    #[doc(hidden)]
    pub key: AttemptKey,
    #[doc(hidden)]
    pub mirror: Option<(String, String)>,
    #[doc(hidden)]
    pub tip: Option<String>,
    #[doc(hidden)]
    pub claimed: bool,
    #[doc(hidden)]
    pub staged_at_ms: i64,
}

#[doc(hidden)]
pub const GC_DUE: &str = "direction = 'peer_receive' AND state = 'staged' AND pinned_at_ms IS NULL
     AND gc_done_at_ms IS NULL AND gc_due_at_ms <= ?1";

#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::test_support::host_git;
    use super::*;
    use crate::containment::ContainmentPolicy;
    use crate::mesh::MeshRuntime;
    use crate::mesh::clock::SystemBootClock;
    use crate::mesh::lane_process;
    use std::sync::Arc;

    struct Held;

    impl EditFence for Held {
        fn still_held(&self) -> Result<(), DaemonError> {
            Ok(())
        }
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
}
