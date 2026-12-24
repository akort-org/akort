//! S6 bundle quarantine (B2): A-checks, A→B import, recovery states, origin `<imp>.git` and pack publish.
//!
//! Op A runs in the attempt's private `q.git` (writable: `$Q/<d>/<attempt>/rw` only, mirror objects as a
//! read-only alternate). Nothing touches the mirror until every A-check passed. Op B pipes exactly the
//! verified closure into the mirror under its `MirrorLock`, then creates the staging ref create-only.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use rusqlite::params;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};

use super::git::{ContainedGit, GitLimits, GitSandbox};
use super::promotion::ZERO_SHA;
use super::{MeshRuntime, QuarantineDirection, QuarantineState};
use crate::Io;
use crate::containment::SpawnIo;
use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, issue};

/// A peer-received attempt no Start pinned within this long is collectible (A2); 08's orphan TTL, far past
/// any Start an origin could still retry, so admission (`staged_at_ms > now − TTL`) never races collection.
pub const STAGED_ATTEMPT_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
const MAX_TREE_DEPTH: usize = 64;
const MAX_ATTRIBUTE_BLOB: u64 = 1024 * 1024;
const MAX_SYMLINK_TARGET: u64 = 4096;
const MAX_SYMLINK_HOPS: usize = 40;
const MAX_TREE_RECORD: u64 = 4096 + 64;
const MAX_BUNDLE_HEADER: u64 = 64 * 1024;
const MAX_PREREQUISITES: usize = 1024;
const EXPANDED_HEADROOM: u64 = 2 * 1024 * 1024 * 1024;
const PACK_HEADER: u64 = 12;
const CHECKSUM: u64 = 20;
const IDX_HEADER: u64 = 8 + 256 * 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptKey {
    pub dispatch_id: String,
    pub attempt_id: String,
    pub direction: QuarantineDirection,
}

impl AttemptKey {
    pub fn staging_ref(&self) -> String {
        format!(
            "refs/akort/staging/{}/{}",
            self.dispatch_id, self.attempt_id
        )
    }

    fn validate(&self) -> Result<(), DaemonError> {
        let ok = |id: &str| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        };
        if ok(&self.dispatch_id) && ok(&self.attempt_id) {
            Ok(())
        } else {
            Err(reject("invalid dispatch or attempt id"))
        }
    }
}

/// The authenticated dispatch tuple an attempt is received under; immutable once its row records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptBinding {
    pub origin_env_id: String,
    pub repo_id: String,
    pub owner_epoch: u64,
    pub dispatch_fence: u64,
    pub ref_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quarantined {
    pub key: AttemptKey,
    pub state: QuarantineState,
    pub tip_sha: Option<String>,
    pub staging_ref: Option<String>,
    /// Names (`pack-<sha>` stems) of the packs this attempt imported; publish copies only these.
    pub packs: Vec<String>,
}

/// One received bundle. `attempt_dir` is `$Q/<d>/<attempt>`; the bundle sits in its `rw/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuarantineRequest {
    pub key: AttemptKey,
    pub binding: AttemptBinding,
    pub attempt_dir: PathBuf,
    pub bundle: PathBuf,
    /// The import target: the peer's Akort mirror, or the origin's private `<imp>.git`.
    pub mirror: PathBuf,
    /// Read-only object stores the target borrows (origin: the user repo's `objects`).
    pub mirror_alternates: Vec<PathBuf>,
    pub advertised_ref: String,
    pub expected_prerequisites: Vec<String>,
    pub expected_tip: Option<String>,
    pub ro_dir: PathBuf,
}

#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
pub(crate) fn test_binding(dispatch_id: &str) -> AttemptBinding {
    AttemptBinding {
        origin_env_id: "env-origin".into(),
        repo_id: "repo".into(),
        owner_epoch: 1,
        dispatch_fence: 1,
        ref_name: format!("refs/akort/dispatch/{dispatch_id}/in"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuarantineLimits {
    pub max_objects: u64,
    pub max_expanded_bytes: u64,
    /// The bundle's pack payload, checked from its header before `unbundle` writes anything.
    pub max_pack_bytes: u64,
    pub max_tree_entries: u64,
    pub max_tree_path_bytes: u64,
    /// Per-command cgroup/rlimit bounds for every op A and op B git run.
    pub git: GitLimits,
}

impl Default for QuarantineLimits {
    fn default() -> Self {
        Self {
            max_objects: GitLimits::MAX_OBJECTS,
            max_expanded_bytes: GitLimits::MAX_EXPANDED_BYTES,
            max_pack_bytes: GitLimits::MAX_BUNDLE_BYTES,
            max_tree_entries: GitLimits::MAX_OBJECTS,
            max_tree_path_bytes: 128 * 1024 * 1024,
            git: GitLimits::default(),
        }
    }
}

/// Durable `quarantine_attempts` rows; the daemon impl writes through its writer.
pub trait AttemptLedger: Send + Sync {
    /// Inserts the `receiving` row with its binding; `false` when the attempt already exists.
    fn begin<'a>(
        &'a self,
        key: &'a AttemptKey,
        binding: &'a AttemptBinding,
    ) -> Io<'a, Result<bool, DaemonError>>;
    /// `false` when the row is not in `from` or carries another tip. Never moves into `staged` ([`Self::mark_staged`]).
    fn transition<'a>(
        &'a self,
        key: &'a AttemptKey,
        from: QuarantineState,
        to: QuarantineState,
        tip_sha: Option<&'a str>,
    ) -> Io<'a, Result<bool, DaemonError>>;
    /// The only way into `staged`: `imported_unreferenced → staged` at `tip_sha`, recording `pin`, the key the
    /// request verified under. A peer receive also needs its origin's live pin to be exactly `pin` (B7).
    fn mark_staged<'a>(
        &'a self,
        key: &'a AttemptKey,
        tip_sha: &'a str,
        pin: &'a [u8],
    ) -> Io<'a, Result<bool, DaemonError>>;
    /// Errors unless exactly the staged row at `tip_sha` took `published_at`.
    fn mark_published<'a>(
        &'a self,
        key: &'a AttemptKey,
        tip_sha: &'a str,
        at_ms: i64,
    ) -> Io<'a, Result<(), DaemonError>>;
    /// `verified → imported_unreferenced`, recording the imported packs once (they are immutable after).
    fn imported<'a>(
        &'a self,
        key: &'a AttemptKey,
        tip_sha: &'a str,
        _packs: &'a [String],
    ) -> Io<'a, Result<bool, DaemonError>> {
        self.transition(
            key,
            QuarantineState::Verified,
            QuarantineState::ImportedUnreferenced,
            Some(tip_sha),
        )
    }
    /// The packs `imported` recorded; `None` when this ledger keeps none.
    fn packs<'a>(
        &'a self,
        _key: &'a AttemptKey,
    ) -> Io<'a, Result<Option<Vec<String>>, DaemonError>> {
        Box::pin(async { Ok(None) })
    }
}

fn encode_packs(packs: &[String]) -> String {
    packs.join(",")
}

fn decode_packs(names: &str) -> Vec<String> {
    names
        .split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

fn ttl_ms() -> i64 {
    i64::try_from(STAGED_ATTEMPT_TTL.as_millis()).unwrap_or(i64::MAX)
}

/// The one admission pin (A2/#11): the staged peer attempt must carry exactly `binding`, have been staged under
/// the origin's current live pin key (B7), and either be pinned already (an exact replay) or be unclaimed by GC
/// and younger than the TTL. Runs inside the caller's writer tx.
pub fn pin_staged_attempt(
    sql: &rusqlite::Connection,
    key: &AttemptKey,
    binding: &AttemptBinding,
    wnow: i64,
) -> rusqlite::Result<bool> {
    let (Ok(epoch), Ok(fence)) = (
        i64::try_from(binding.owner_epoch),
        i64::try_from(binding.dispatch_fence),
    ) else {
        return Ok(false);
    };
    let rows = sql.execute(
        "UPDATE quarantine_attempts SET pinned_at_ms = COALESCE(pinned_at_ms, ?3)
         WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = 'peer_receive' AND state = 'staged'
           AND origin_env_id = ?4 AND repo_id = ?5 AND owner_epoch = ?6 AND dispatch_fence = ?7
           AND ref_name = ?8
           AND EXISTS (SELECT 1 FROM mesh_peer_pins p
                       WHERE p.env_id = ?4 AND p.revoked = 0 AND p.ed25519_pub = quarantine_attempts.pin_ed25519)
           AND (pinned_at_ms IS NOT NULL
                OR (gc_claimed_at_ms IS NULL AND staged_at_ms > ?3 - ?9))",
        params![
            key.dispatch_id,
            key.attempt_id,
            wnow,
            binding.origin_env_id,
            binding.repo_id,
            epoch,
            fence,
            binding.ref_name,
            ttl_ms()
        ],
    )?;
    Ok(rows == 1)
}

impl AttemptLedger for AkortDaemon {
    fn begin<'a>(
        &'a self,
        key: &'a AttemptKey,
        binding: &'a AttemptBinding,
    ) -> Io<'a, Result<bool, DaemonError>> {
        let (d, a, dir) = (
            key.dispatch_id.clone(),
            key.attempt_id.clone(),
            key.direction.as_str(),
        );
        let binding = binding.clone();
        Box::pin(async move {
            let (Ok(epoch), Ok(fence)) = (
                i64::try_from(binding.owner_epoch),
                i64::try_from(binding.dispatch_fence),
            ) else {
                return Err(reject("attempt binding exceeds i64"));
            };
            host_write(self, move |sql| {
                sql.execute(
                    "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state,
                       origin_env_id, repo_id, owner_epoch, dispatch_fence, ref_name)
                     VALUES (?1, ?2, ?3, 'receiving', ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT (dispatch_id, attempt_id) DO NOTHING",
                    params![
                        d,
                        a,
                        dir,
                        binding.origin_env_id,
                        binding.repo_id,
                        epoch,
                        fence,
                        binding.ref_name
                    ],
                )
            })
            .await
            .map(|rows| rows == 1)
        })
    }

    fn transition<'a>(
        &'a self,
        key: &'a AttemptKey,
        from: QuarantineState,
        to: QuarantineState,
        tip_sha: Option<&'a str>,
    ) -> Io<'a, Result<bool, DaemonError>> {
        let (d, a, dir) = (
            key.dispatch_id.clone(),
            key.attempt_id.clone(),
            key.direction.as_str(),
        );
        let (from, to) = (from.as_str(), to.as_str());
        let tip = tip_sha.map(str::to_owned);
        Box::pin(async move {
            if to == QuarantineState::Staged.as_str() {
                return Err(reject("an attempt is staged only by mark_staged"));
            }
            host_write(self, move |sql| {
                sql.execute(
                    "UPDATE quarantine_attempts SET state = ?5, tip_sha = COALESCE(?6, tip_sha)
                     WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = ?3 AND state = ?4
                       AND (?6 IS NULL OR tip_sha IS NULL OR tip_sha = ?6)",
                    params![d, a, dir, from, to, tip],
                )
            })
            .await
            .map(|rows| rows == 1)
        })
    }

    fn mark_staged<'a>(
        &'a self,
        key: &'a AttemptKey,
        tip_sha: &'a str,
        pin: &'a [u8],
    ) -> Io<'a, Result<bool, DaemonError>> {
        let (d, a, dir, tip, pin) = (
            key.dispatch_id.clone(),
            key.attempt_id.clone(),
            key.direction.as_str(),
            tip_sha.to_owned(),
            pin.to_vec(),
        );
        let clock = self.mesh().clock().clone();
        Box::pin(async move {
            host_write(self, move |sql| {
                // Staging stamps the A2 clock; a peer attempt needs its origin still pinned under `pin` (#11, B7).
                let wnow = clock.now_ms();
                sql.execute(
                    "UPDATE quarantine_attempts SET state = 'staged', pin_ed25519 = ?5, staged_at_ms = ?6,
                       gc_due_at_ms = CASE WHEN direction = 'peer_receive' THEN ?6 + ?7 ELSE gc_due_at_ms END
                     WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = ?3
                       AND state = 'imported_unreferenced' AND tip_sha = ?4
                       AND (direction <> 'peer_receive'
                            OR EXISTS (SELECT 1 FROM mesh_peer_pins p
                                       WHERE p.env_id = quarantine_attempts.origin_env_id AND p.revoked = 0
                                         AND p.ed25519_pub = ?5))",
                    params![d, a, dir, tip, pin, wnow, ttl_ms()],
                )
            })
            .await
            .map(|rows| rows == 1)
        })
    }

    fn imported<'a>(
        &'a self,
        key: &'a AttemptKey,
        tip_sha: &'a str,
        packs: &'a [String],
    ) -> Io<'a, Result<bool, DaemonError>> {
        let (d, a, dir, tip) = (
            key.dispatch_id.clone(),
            key.attempt_id.clone(),
            key.direction.as_str(),
            tip_sha.to_owned(),
        );
        let packs = encode_packs(packs);
        Box::pin(async move {
            host_write(self, move |sql| {
                sql.execute(
                    "UPDATE quarantine_attempts SET state = 'imported_unreferenced', tip_sha = ?4,
                       pack_names = ?5
                     WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = ?3 AND state = 'verified'
                       AND (tip_sha IS NULL OR tip_sha = ?4) AND pack_names IS NULL",
                    params![d, a, dir, tip, packs],
                )
            })
            .await
            .map(|rows| rows == 1)
        })
    }

    fn packs<'a>(
        &'a self,
        key: &'a AttemptKey,
    ) -> Io<'a, Result<Option<Vec<String>>, DaemonError>> {
        let (d, a, dir) = (
            key.dispatch_id.clone(),
            key.attempt_id.clone(),
            key.direction.as_str(),
        );
        Box::pin(async move {
            self.query_ledger(move |sql| {
                let names: Option<Option<String>> = sql
                    .query_row(
                        "SELECT pack_names FROM quarantine_attempts
                         WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = ?3",
                        params![d, a, dir],
                        |row| row.get(0),
                    )
                    .map(Some)
                    .or_else(|error| match error {
                        rusqlite::Error::QueryReturnedNoRows => Ok(None),
                        other => Err(other),
                    })?;
                Ok(names.flatten().as_deref().map(decode_packs))
            })
            .await
            .map_err(|status| DaemonError::Invalid(status.message().to_owned()))
        })
    }

    fn mark_published<'a>(
        &'a self,
        key: &'a AttemptKey,
        tip_sha: &'a str,
        at_ms: i64,
    ) -> Io<'a, Result<(), DaemonError>> {
        let (d, a, dir, tip) = (
            key.dispatch_id.clone(),
            key.attempt_id.clone(),
            key.direction.as_str(),
            tip_sha.to_owned(),
        );
        Box::pin(async move {
            let rows = host_write(self, move |sql| {
                sql.execute(
                    "UPDATE quarantine_attempts SET published_at = ?4
                     WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = ?3 AND state = 'staged'
                       AND tip_sha = ?5",
                    params![d, a, dir, at_ms, tip],
                )
            })
            .await?;
            if rows != 1 {
                return Err(DaemonError::Invalid(format!(
                    "attempt {} is not staged; published_at not recorded",
                    key.attempt_id
                )));
            }
            Ok(())
        })
    }
}

async fn host_write(
    daemon: &AkortDaemon,
    write: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<usize> + Send + 'static,
) -> Result<usize, DaemonError> {
    daemon
        .host(move |tx| write(tx.sql()).map_err(|_| issue(akort_proto::v1::IssueCode::Unsupported)))
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
        .map_err(|_| DaemonError::Invalid("quarantine_attempts write rejected".into()))
}

/// Held across op B and every staging retry so one repo never has two importers.
#[derive(Debug)]
pub struct MirrorLock {
    pub mirror: PathBuf,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl MirrorLock {
    pub async fn acquire(mirror: &Path) -> Result<Self, DaemonError> {
        static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
            OnceLock::new();
        let mirror = std::fs::canonicalize(mirror)?;
        let lock = LOCKS
            .get_or_init(Default::default)
            .lock()
            .entry(mirror.clone())
            .or_default()
            .clone();
        Ok(Self {
            mirror,
            _guard: lock.lock_owned().await,
        })
    }

    fn guards(&self, mirror: &Path) -> Result<(), DaemonError> {
        if std::fs::canonicalize(mirror)? == self.mirror {
            Ok(())
        } else {
            Err(reject("mirror lock held for a different repo"))
        }
    }
}

/// Everything a quarantine needs besides the request.
#[derive(Clone)]
pub struct Quarantine {
    pub sandbox: GitSandbox,
    pub runtime: MeshRuntime,
    pub ledger: Arc<dyn AttemptLedger>,
    pub limits: QuarantineLimits,
}

fn reject(message: impl Into<String>) -> DaemonError {
    DaemonError::QuarantineRejected(message.into())
}

fn is_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Bytes an unprivileged process may still write on `dir`'s filesystem.
pub(crate) fn free_bytes(dir: &Path) -> Result<u64, DaemonError> {
    #[cfg(unix)]
    {
        let stat = rustix::fs::statvfs(dir).map_err(std::io::Error::from)?;
        Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Err(DaemonError::Unsupported(
            "the free-space statvfs check requires Unix".into(),
        ))
    }
}

/// Positioned read that never leaves the file's cursor moved on platforms where positioned I/O shares it.
fn read_exact_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
    }
    #[cfg(windows)]
    {
        use std::io::{Seek, SeekFrom};
        use std::os::windows::fs::FileExt;

        let mut cursor = file;
        let saved = cursor.stream_position()?;
        let result = (|| {
            let mut done = 0usize;
            while done < buf.len() {
                let read = FileExt::seek_read(file, &mut buf[done..], offset + done as u64)?;
                if read == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "failed to fill whole buffer",
                    ));
                }
                done += read;
            }
            Ok(())
        })();
        let restored = cursor.seek(SeekFrom::Start(saved)).map(drop);
        result.and(restored)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, buf, offset);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "positioned file reads are unsupported on this platform",
        ))
    }
}

/// Receive precheck: free space ≥ 2 × (bundle + 2 GiB expanded cap) on the `$Q` filesystem.
pub fn check_free_space(q_dir: &Path, bundle_bytes: u64) -> Result<(), DaemonError> {
    let free = free_bytes(q_dir)?;
    let needed = bundle_bytes
        .saturating_add(EXPANDED_HEADROOM)
        .saturating_mul(2);
    if free < needed {
        return Err(reject(format!(
            "quarantine needs {needed} free bytes, {free} available"
        )));
    }
    Ok(())
}

fn remove_temp_packs(pack_dir: &Path) -> Result<(), DaemonError> {
    for entry in std::fs::read_dir(pack_dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with("tmp_") {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Removes `$Q/<d>/<attempt>` (on `failed`, `staged`, or boot GC).
pub fn remove_attempt(attempt_dir: &Path) -> Result<(), DaemonError> {
    match std::fs::remove_dir_all(attempt_dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// What the bundle header and pack header promise, read before any git touches the bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BundleHeader {
    tip: String,
    objects: u64,
    /// The pack as sent: `unbundle` keeps these bytes in place and `--fix-thin` appends bases after them.
    pack_bytes: u64,
    /// `unbundle`'s file-size rlimit: the sent pack plus at most the expansion cap of appended bases.
    unbundle_fsize: u64,
}

fn header_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    consumed: &mut u64,
) -> Result<(), DaemonError> {
    line.clear();
    let read = reader.read_until(b'\n', line)?;
    if line.pop() != Some(b'\n') {
        return Err(reject("bundle header is truncated or too large"));
    }
    *consumed += read as u64;
    Ok(())
}

/// Bounded pack preflight: header shape, one advertised ref, pack bytes/object count caps, scratch room.
fn preflight_bundle(
    bundle: &Path,
    scratch: &Path,
    advertised: &str,
    limits: &QuarantineLimits,
) -> Result<BundleHeader, DaemonError> {
    let file = std::fs::File::open(bundle)?;
    let total = file.metadata()?.len();
    let mut reader = std::io::BufReader::new((&file).take(MAX_BUNDLE_HEADER));
    let (mut line, mut consumed) = (Vec::new(), 0u64);
    header_line(&mut reader, &mut line, &mut consumed)?;
    let v3 = match line.as_slice() {
        b"# v2 git bundle" => false,
        b"# v3 git bundle" => true,
        _ => return Err(reject("not a v2/v3 git bundle")),
    };
    let (mut tip, mut prerequisites) = (None, 0usize);
    loop {
        header_line(&mut reader, &mut line, &mut consumed)?;
        match line.first() {
            None => break,
            Some(b'@') if v3 && line == b"@object-format=sha1" => {}
            Some(b'@') => return Err(reject("unsupported bundle capability")),
            Some(b'-') => {
                prerequisites += 1;
                let sha = line
                    .get(1..41)
                    .and_then(|sha| std::str::from_utf8(sha).ok());
                let separated = line.len() == 41 || line.get(41) == Some(&b' ');
                if prerequisites > MAX_PREREQUISITES || !sha.is_some_and(is_sha) || !separated {
                    return Err(reject("malformed or excessive bundle prerequisites"));
                }
            }
            Some(_) => {
                let advertised_ok = std::str::from_utf8(&line)
                    .ok()
                    .and_then(|text| text.split_once(' '))
                    .filter(|(sha, name)| *name == advertised && is_sha(sha));
                match (advertised_ok, &tip) {
                    (Some((sha, _)), None) => tip = Some(sha.to_owned()),
                    _ => {
                        return Err(reject(format!(
                            "bundle must advertise exactly {advertised}"
                        )));
                    }
                }
            }
        }
    }
    let tip = tip.ok_or_else(|| reject(format!("bundle must advertise exactly {advertised}")))?;
    let pack_bytes = total.saturating_sub(consumed);
    if pack_bytes < PACK_HEADER + CHECKSUM {
        return Err(reject("bundle pack is truncated"));
    }
    let mut pack = [0u8; PACK_HEADER as usize];
    read_exact_at(&file, &mut pack, consumed)?;
    let word = |at: usize| u32::from_be_bytes([pack[at], pack[at + 1], pack[at + 2], pack[at + 3]]);
    if &pack[..4] != b"PACK" || !matches!(word(4), 2 | 3) {
        return Err(reject("bundle payload is not a v2/v3 pack"));
    }
    let objects = u64::from(word(8));
    if pack_bytes > limits.max_pack_bytes || pack_bytes > limits.git.fsize_bytes {
        return Err(reject(format!(
            "bundle pack is {pack_bytes} bytes, over the {} byte cap",
            limits.max_pack_bytes.min(limits.git.fsize_bytes)
        )));
    }
    if objects > limits.max_objects {
        return Err(reject(format!(
            "bundle pack declares {objects} objects, more than {}",
            limits.max_objects
        )));
    }
    // Thin bases are whole objects re-deflated from the mirror: bounded by the expansion cap plus zlib and
    // entry-header overhead. Scratch must hold that pack, its idx/rev (≤ 2 entries per sent object).
    let appended = limits
        .max_expanded_bytes
        .saturating_add(limits.max_expanded_bytes / 1024)
        .saturating_add(objects.saturating_mul(64));
    let unbundle_fsize = pack_bytes
        .saturating_add(appended)
        .min(limits.git.fsize_bytes);
    let needed = unbundle_fsize.saturating_add(objects.saturating_mul(2 * 64));
    let free = free_bytes(scratch)?;
    if free < needed {
        return Err(reject(format!(
            "quarantine scratch needs {needed} free bytes, {free} available"
        )));
    }
    Ok(BundleHeader {
        tip,
        objects,
        pack_bytes,
        unbundle_fsize,
    })
}

/// A v2 pack `.idx`, read with positioned reads so lookups never load the object table.
struct PackIndex {
    file: std::fs::File,
    len: u64,
    fanout: Vec<u32>,
    count: u32,
}

impl PackIndex {
    fn open(path: &Path) -> Result<Self, DaemonError> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        let mut head = vec![0u8; IDX_HEADER as usize];
        if len < IDX_HEADER {
            return Err(reject("pack index is truncated"));
        }
        read_exact_at(&file, &mut head, 0)?;
        if head[..8] != [0xff, b't', b'O', b'c', 0, 0, 0, 2] {
            return Err(reject("not a v2 pack index"));
        }
        let fanout: Vec<u32> = head[8..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_be_bytes(*word))
            .collect();
        if fanout.windows(2).any(|pair| pair[0] > pair[1]) {
            return Err(reject("pack index fanout is not monotonic"));
        }
        let count = fanout[255];
        let fixed = IDX_HEADER + u64::from(count) * 28 + 2 * CHECKSUM;
        if len < fixed || !(len - fixed).is_multiple_of(8) || (len - fixed) / 8 > u64::from(count) {
            return Err(reject("pack index size is inconsistent"));
        }
        Ok(Self {
            file,
            len,
            fanout,
            count,
        })
    }

    fn oid(&self, at: u32) -> Result<[u8; 20], DaemonError> {
        let mut oid = [0u8; 20];
        read_exact_at(&self.file, &mut oid, IDX_HEADER + u64::from(at) * 20)?;
        Ok(oid)
    }

    fn position(&self, oid: &[u8; 20]) -> Result<Option<u32>, DaemonError> {
        let first = usize::from(oid[0]);
        let mut lo = first.checked_sub(1).map_or(0, |prev| self.fanout[prev]);
        let mut hi = self.fanout[first];
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.oid(mid)?.cmp(oid) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(Some(mid)),
            }
        }
        Ok(None)
    }

    /// Entry `at`'s byte offset in the pack (v2: 31-bit table, MSB indexes the 64-bit table).
    fn offset(&self, at: u32) -> Result<u64, DaemonError> {
        let count = u64::from(self.count);
        let mut word = [0u8; 4];
        read_exact_at(
            &self.file,
            &mut word,
            IDX_HEADER + count * 24 + u64::from(at) * 4,
        )?;
        let small = u32::from_be_bytes(word);
        if small & 0x8000_0000 == 0 {
            return Ok(u64::from(small));
        }
        let large = u64::from(small & 0x7fff_ffff);
        let table = IDX_HEADER + count * 28;
        if table + (large + 1) * 8 > self.len - 2 * CHECKSUM {
            return Err(reject("pack index large offset is out of range"));
        }
        let mut wide = [0u8; 8];
        read_exact_at(&self.file, &mut wide, table + large * 8)?;
        Ok(u64::from_be_bytes(wide))
    }

    fn pack_checksum(&self) -> Result<[u8; 20], DaemonError> {
        let mut sum = [0u8; 20];
        read_exact_at(&self.file, &mut sum, self.len - 2 * CHECKSUM)?;
        Ok(sum)
    }
}

/// The `pack-<sha>` names in `dir`; every `.pack` must have exactly its `.idx` and vice versa.
fn pack_pairs(dir: &Path) -> Result<Vec<String>, DaemonError> {
    let (mut packs, mut indexes) = (Vec::new(), Vec::new());
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| reject("non-UTF-8 name in the pack dir"))?;
        let Some(stem) = name.strip_prefix("pack-") else {
            continue;
        };
        if let Some(sha) = stem.strip_suffix(".pack") {
            packs.push(sha.to_owned());
        } else if let Some(sha) = stem.strip_suffix(".idx") {
            indexes.push(sha.to_owned());
        }
    }
    packs.sort();
    indexes.sort();
    if packs != indexes || !packs.iter().all(|sha| is_sha(sha)) {
        return Err(reject("pack dir holds an unpaired or misnamed pack/idx"));
    }
    Ok(packs)
}

/// Name == pack trailer == the idx's recorded pack checksum, and the idx counts the pack's objects.
fn verify_pair(dir: &Path, sha: &str) -> Result<PackIndex, DaemonError> {
    let pack = std::fs::File::open(dir.join(format!("pack-{sha}.pack")))?;
    let len = pack.metadata()?.len();
    if len < PACK_HEADER + CHECKSUM {
        return Err(reject(format!("pack-{sha}.pack is truncated")));
    }
    let (mut head, mut trailer) = ([0u8; PACK_HEADER as usize], [0u8; 20]);
    read_exact_at(&pack, &mut head, 0)?;
    read_exact_at(&pack, &mut trailer, len - CHECKSUM)?;
    let objects = u32::from_be_bytes([head[8], head[9], head[10], head[11]]);
    if &head[..4] != b"PACK" || hex::encode(trailer) != sha {
        return Err(reject(format!("pack-{sha}.pack does not match its name")));
    }
    let index = PackIndex::open(&dir.join(format!("pack-{sha}.idx")))?;
    if index.pack_checksum()? != trailer || index.count != objects {
        return Err(reject(format!(
            "pack-{sha}.idx belongs to a different pack"
        )));
    }
    Ok(index)
}

/// Both trailers are SHA-1 over everything before them; a flipped body byte fails here, not in git later.
fn verify_checksums(dir: &Path, sha: &str) -> Result<(), DaemonError> {
    for ext in ["pack", "idx"] {
        let file = std::fs::File::open(dir.join(format!("pack-{sha}.{ext}")))?;
        let body = file
            .metadata()?
            .len()
            .checked_sub(CHECKSUM)
            .ok_or_else(|| reject(format!("pack-{sha}.{ext} is truncated")))?;
        let mut trailer = [0u8; 20];
        read_exact_at(&file, &mut trailer, body)?;
        let mut hasher = Sha1::default();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut input = (&file).take(body);
        loop {
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        if hasher.finalize() != trailer {
            return Err(reject(format!("pack-{sha}.{ext} body checksum mismatch")));
        }
    }
    Ok(())
}

/// Plain SHA-1 (FIPS 180-4) for git's pack/idx trailers; akort-daemon has no SHA-1 dependency.
#[derive(Clone)]
pub(super) struct Sha1 {
    state: [u32; 5],
    block: [u8; 64],
    filled: usize,
    total: u64,
}

impl Default for Sha1 {
    fn default() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xefcd_ab89,
                0x98ba_dcfe,
                0x1032_5476,
                0xc3d2_e1f0,
            ],
            block: [0; 64],
            filled: 0,
            total: 0,
        }
    }
}

impl Sha1 {
    pub(super) fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        while !data.is_empty() {
            let take = (64 - self.filled).min(data.len());
            self.block[self.filled..self.filled + take].copy_from_slice(&data[..take]);
            self.filled += take;
            data = &data[take..];
            if self.filled == 64 {
                self.compress();
                self.filled = 0;
            }
        }
    }

    pub(super) fn finalize(mut self) -> [u8; 20] {
        let bits = self.total.wrapping_mul(8);
        self.update(&[0x80]);
        while self.filled != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        let mut out = [0u8; 20];
        for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *chunk = word.to_be_bytes();
        }
        out
    }

    fn compress(&mut self) {
        let mut w = [0u32; 80];
        for (i, word) in self.block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.state;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..20 => ((b & c) | (!b & d), 0x5a82_7999),
                20..40 => (b ^ c ^ d, 0x6ed9_eba1),
                40..60 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, next);
        }
        for (held, add) in self.state.iter_mut().zip([a, b, c, d, e]) {
            *held = held.wrapping_add(add);
        }
    }
}

/// Splits idx entries by pack offset: before the sent pack's trailer is what the bundle carried (exactly
/// `header.objects`, each one a closure member); after it is what `--fix-thin` appended. Returns the latter.
fn classify_entries(
    index: &PackIndex,
    marked: &[u64],
    header: &BundleHeader,
) -> Result<Vec<u32>, DaemonError> {
    let sent_end = header.pack_bytes - CHECKSUM;
    let (mut sent, mut appended) = (0u64, Vec::new());
    for at in 0..index.count {
        let offset = index.offset(at)?;
        if offset < PACK_HEADER {
            return Err(reject("pack index offset inside the pack header"));
        }
        let slot = at as usize;
        let in_closure = marked[slot / 64] & (1 << (slot % 64)) != 0;
        if offset >= sent_end {
            appended.push(at);
        } else if in_closure {
            sent += 1;
        } else {
            return Err(reject(format!(
                "sent object {} is not in the closure",
                hex::encode(index.oid(at)?)
            )));
        }
    }
    if sent != header.objects {
        return Err(reject(format!(
            "bundle sends {} objects but {sent} closure objects are in the sent pack",
            header.objects
        )));
    }
    Ok(appended)
}

fn parse_oid(hex_oid: &str) -> Result<[u8; 20], DaemonError> {
    let mut oid = [0u8; 20];
    hex::decode_to_slice(hex_oid.trim(), &mut oid).map_err(|_| reject("bad object id"))?;
    Ok(oid)
}

/// One `delim`-terminated record of at most `max` bytes; `false` at a clean EOF.
async fn read_bounded(
    reader: &mut (impl AsyncBufRead + Unpin),
    record: &mut Vec<u8>,
    max: u64,
    delim: u8,
) -> Result<bool, DaemonError> {
    record.clear();
    let read = (&mut *reader)
        .take(max + 1)
        .read_until(delim, record)
        .await?;
    if read == 0 {
        return Ok(false);
    }
    if record.last() == Some(&delim) {
        record.pop();
    } else if read as u64 > max {
        return Err(reject(format!("git record longer than {max} bytes")));
    }
    Ok(true)
}

fn piped_out() -> SpawnIo {
    SpawnIo {
        stdin: Stdio::null(),
        stdout: Stdio::piped(),
        stderr: Stdio::null(),
    }
}

fn piped_both() -> SpawnIo {
    SpawnIo {
        stdin: Stdio::piped(),
        stdout: Stdio::piped(),
        stderr: Stdio::null(),
    }
}

impl Quarantine {
    fn q_git(&self, request: &QuarantineRequest) -> ContainedGit {
        let rw = request.attempt_dir.join("rw");
        let mut alternates = vec![request.mirror.join("objects")];
        alternates.extend(request.mirror_alternates.iter().cloned());
        ContainedGit::private(&self.sandbox, &rw.join("q.git"), &rw, &request.ro_dir)
            .with_alternates(alternates)
            .with_limits(self.limits.git)
    }

    /// An object-less private repo whose only stores are the target's, read-only: op A's view of the mirror.
    fn probe_git(&self, request: &QuarantineRequest) -> ContainedGit {
        let rw = request.attempt_dir.join("rw");
        let mut alternates = vec![request.mirror.join("objects")];
        alternates.extend(request.mirror_alternates.iter().cloned());
        ContainedGit::private(&self.sandbox, &rw.join("probe.git"), &rw, &request.ro_dir)
            .with_alternates(alternates)
            .with_limits(self.limits.git)
    }

    fn mirror_git(&self, request: &QuarantineRequest) -> ContainedGit {
        ContainedGit::private(
            &self.sandbox,
            &request.mirror,
            &request.mirror,
            &request.ro_dir,
        )
        .with_alternates(request.mirror_alternates.iter().cloned())
        .with_limits(self.limits.git)
    }

    /// Records the new attempt under its binding; an existing attempt id is never reused.
    pub async fn begin(&self, request: &QuarantineRequest) -> Result<(), DaemonError> {
        request.key.validate()?;
        if self.ledger.begin(&request.key, &request.binding).await? {
            return Ok(());
        }
        Err(reject(format!(
            "attempt {} already exists",
            request.key.attempt_id
        )))
    }

    async fn advance(
        &self,
        key: &AttemptKey,
        from: QuarantineState,
        to: QuarantineState,
        tip: Option<&str>,
    ) -> Result<(), DaemonError> {
        if self.ledger.transition(key, from, to, tip).await? {
            return Ok(());
        }
        Err(reject(format!(
            "attempt {} is not {} (wanted {})",
            key.attempt_id,
            from.as_str(),
            to.as_str()
        )))
    }

    /// A then B. A rejection before import removes the attempt and leaves the mirror byte-identical. `pin` is
    /// the ed25519 key that verified the request; `staged` records it (see [`AttemptLedger::mark_staged`]).
    pub async fn quarantine(
        &self,
        request: &QuarantineRequest,
        pin: &[u8],
    ) -> Result<Quarantined, DaemonError> {
        self.import_closure(request, &request.expected_prerequisites, pin)
            .await
    }

    /// Like [`Self::quarantine`] (ancestry still checked against `expected_prerequisites`), but op B imports
    /// `tip --not base` as one pack: an origin return passes the commits the user repo already holds, so the
    /// retained WIP commit (only in a `mirror_alternates` store) lands in the published closure (#7).
    pub async fn import_closure(
        &self,
        request: &QuarantineRequest,
        base: &[String],
        pin: &[u8],
    ) -> Result<Quarantined, DaemonError> {
        if base.iter().any(|sha| !is_sha(sha)) {
            return Err(reject("malformed import base"));
        }
        self.begin(request).await?;
        let tip = match self.verify(request).await {
            Ok(tip) => tip,
            Err(error) => {
                let failed = self
                    .advance(
                        &request.key,
                        QuarantineState::Receiving,
                        QuarantineState::Failed,
                        None,
                    )
                    .await;
                remove_attempt(&request.attempt_dir)?;
                failed?;
                return Err(error);
            }
        };
        self.advance(
            &request.key,
            QuarantineState::Receiving,
            QuarantineState::Verified,
            Some(&tip),
        )
        .await?;
        self.import(request, &tip, base, pin).await
    }

    /// Op A: everything runs in `q.git`; returns the advertised ref's verified tip.
    async fn verify(&self, request: &QuarantineRequest) -> Result<String, DaemonError> {
        let q = self.q_git(request);
        q.init()?;
        let bundle = request
            .bundle
            .to_str()
            .ok_or_else(|| reject("bundle path is not UTF-8"))?;
        if !request.bundle.starts_with(&q.rw_dir) {
            return Err(reject("bundle must live in the attempt's rw dir"));
        }
        let header = preflight_bundle(
            &request.bundle,
            &q.rw_dir,
            &request.advertised_ref,
            &self.limits,
        )?;
        let tip = header.tip.as_str();
        if request
            .expected_tip
            .as_deref()
            .is_some_and(|expected| expected != tip)
        {
            return Err(reject("bundle tip differs from the manifest"));
        }
        q.run(&["bundle", "verify", "--quiet", bundle])
            .await?
            .ok("bundle verify")?;
        let mut unbundler = q.clone();
        unbundler.limits.fsize_bytes = header.unbundle_fsize;
        let unbundled = unbundler
            .run(&["bundle", "unbundle", bundle])
            .await?
            .ok("unbundle")?;
        if !String::from_utf8_lossy(&unbundled.stdout).starts_with(&format!("{tip} ")) {
            return Err(reject("unbundle produced a different tip"));
        }
        q.run(&["update-ref", "refs/akort/q", tip, ZERO_SHA])
            .await?
            .ok("q ref")?;
        for prerequisite in &request.expected_prerequisites {
            if !is_sha(prerequisite) {
                return Err(reject("malformed prerequisite"));
            }
            let ancestor = q
                .run(&["merge-base", "--is-ancestor", prerequisite, tip])
                .await?;
            if !ancestor.success() {
                return Err(reject(format!(
                    "{prerequisite} is not an ancestor of {tip}"
                )));
            }
        }
        self.check_closure(request, &q, &header).await?;
        q.run(&["fsck", "--strict", "--no-dangling", "--no-progress"])
            .await?
            .ok("fsck")?;
        self.check_tree(&q, tip).await?;
        Ok(header.tip)
    }

    /// Streams the closure through the unbundled pack's idx and `cat-file`, bounding count and size.
    async fn check_closure(
        &self,
        request: &QuarantineRequest,
        q: &ContainedGit,
        header: &BundleHeader,
    ) -> Result<(), DaemonError> {
        let pack_dir = q.git_dir.join("objects/pack");
        let index = match pack_pairs(&pack_dir)?.as_slice() {
            [sha] => verify_pair(&pack_dir, sha)?,
            _ => return Err(reject("unbundle must produce exactly one pack")),
        };
        // Each appended base serves at least one sent REF_DELTA, so a sound unbundle at most doubles.
        if u64::from(index.count) > header.objects.saturating_mul(2) {
            return Err(reject("unbundled pack holds too many objects"));
        }
        let mut marked = vec![0u64; (index.count as usize).div_ceil(64)];
        let prerequisites = &request.expected_prerequisites;
        let mut args = vec!["rev-list", "--objects", "--no-object-names", &header.tip];
        if !prerequisites.is_empty() {
            args.push("--not");
            args.extend(prerequisites.iter().map(String::as_str));
        }
        let mut list = q.spawn(&args, piped_out()).await?;
        let mut sizes = q
            .spawn(&["cat-file", "--batch-check=%(objectsize)"], piped_both())
            .await?;
        let listed = list.child().stdout.take();
        let mut feed = sizes.child().stdin.take();
        let measured = sizes.child().stdout.take();
        let limits = self.limits;
        let (index_ref, marked_ref) = (&index, &mut marked);
        let count = async move {
            let mut count = 0u64;
            let mut lines =
                BufReader::new(listed.ok_or_else(|| reject("no rev-list output"))?).lines();
            while let Some(line) = lines.next_line().await? {
                count += 1;
                if count > limits.max_objects {
                    return Err(reject(format!("more than {} objects", limits.max_objects)));
                }
                let at = index_ref.position(&parse_oid(&line)?)?.ok_or_else(|| {
                    reject(format!("closure object {line} is not in the bundle pack"))
                })? as usize;
                marked_ref[at / 64] |= 1 << (at % 64);
                if let Some(feed) = feed.as_mut() {
                    feed.write_all(format!("{line}\n").as_bytes()).await?;
                }
            }
            drop(feed.take());
            Ok::<_, DaemonError>(count)
        };
        let total = async {
            let mut total = 0u64;
            let mut lines =
                BufReader::new(measured.ok_or_else(|| reject("no cat-file output"))?).lines();
            while let Some(line) = lines.next_line().await? {
                total = total.saturating_add(
                    line.trim()
                        .parse::<u64>()
                        .map_err(|_| reject("bad object size"))?,
                );
                if total > limits.max_expanded_bytes {
                    return Err(reject(format!(
                        "expands past {} bytes",
                        limits.max_expanded_bytes
                    )));
                }
            }
            Ok::<_, DaemonError>(())
        };
        // try_join: the first rejection drops the other side, then the kill unblocks both pipes.
        let checked = tokio::try_join!(count, total);
        if checked.is_err() {
            list.kill();
            sizes.kill();
        }
        let (listed, measured) = (list.wait().await, sizes.wait().await);
        let (closure, ()) = checked?;
        if listed? != 0 || measured? != 0 {
            return Err(reject("object enumeration failed"));
        }
        if closure != header.objects {
            return Err(reject(format!(
                "bundle packs {} objects for a {closure}-object closure",
                header.objects
            )));
        }
        let appended = classify_entries(&index, &marked, header)?;
        self.probe_appended(request, &index, &appended).await
    }

    /// Re-proves each `--fix-thin` base is in the target's stores, from a private repo that only reads them.
    async fn probe_appended(
        &self,
        request: &QuarantineRequest,
        index: &PackIndex,
        appended: &[u32],
    ) -> Result<(), DaemonError> {
        if appended.is_empty() {
            return Ok(());
        }
        let probe_git = self.probe_git(request);
        probe_git.init()?;
        let mut probe = probe_git
            .spawn(&["cat-file", "--batch-check=%(objectname)"], piped_both())
            .await?;
        let feed = probe.child().stdin.take();
        let replies = probe.child().stdout.take();
        let checked = async {
            let mut feed = feed.ok_or_else(|| reject("no cat-file stdin"))?;
            let mut replies = BufReader::new(replies.ok_or_else(|| reject("no cat-file stdout"))?);
            let mut reply = Vec::new();
            for &at in appended {
                let oid = hex::encode(index.oid(at)?);
                feed.write_all(format!("{oid}\n").as_bytes()).await?;
                feed.flush().await?;
                let answered = read_bounded(&mut replies, &mut reply, 128, b'\n').await?;
                if !answered || reply != oid.as_bytes() {
                    return Err(reject(format!(
                        "thin base {oid} is not in the import target's stores"
                    )));
                }
            }
            Ok::<_, DaemonError>(())
        }
        .await;
        if checked.is_err() {
            probe.kill();
        }
        let status = probe.wait().await;
        checked?;
        if status? != 0 {
            return Err(reject("thin base probe failed"));
        }
        Ok(())
    }

    /// One capped, streamed `ls-tree -r -z` pass; attributes and symlinks resolve via `cat-file --batch-command`.
    async fn check_tree(&self, q: &ContainedGit, tip: &str) -> Result<(), DaemonError> {
        let mut tree = q
            .spawn(&["ls-tree", "-r", "-z", "--full-tree", tip], piped_out())
            .await?;
        let mut oracle = q
            .spawn(
                &[
                    "cat-file",
                    "--batch-command=%(objectmode) %(objectname) %(objecttype) %(objectsize)",
                ],
                piped_both(),
            )
            .await?;
        let listed = tree.child().stdout.take();
        let lookup = match (oracle.child().stdin.take(), oracle.child().stdout.take()) {
            (Some(feed), Some(replies)) => Some(TreeLookup {
                tip,
                feed,
                replies: BufReader::new(replies),
                reply: Vec::new(),
            }),
            _ => None,
        };
        let scanned = match lookup {
            Some(mut lookup) => scan_tree(listed, &mut lookup, &self.limits).await,
            None => Err(reject("no cat-file pipes")),
        };
        if scanned.is_err() {
            tree.kill();
            oracle.kill();
        }
        let (listed, looked) = (tree.wait().await, oracle.wait().await);
        scanned?;
        if listed? != 0 || looked? != 0 {
            return Err(reject("tree walk failed"));
        }
        Ok(())
    }

    /// Op B under the `MirrorLock`: verified closure → mirror, then the create-only staging ref.
    async fn import(
        &self,
        request: &QuarantineRequest,
        tip: &str,
        base: &[String],
        pin: &[u8],
    ) -> Result<Quarantined, DaemonError> {
        let lock = MirrorLock::acquire(&request.mirror).await?;
        let q = self.q_git(request);
        let mirror = self.mirror_git(request);
        let mut wanted = format!("{tip}\n");
        for excluded in base {
            wanted.push_str(&format!("^{excluded}\n"));
        }
        let mut pack = q
            .spawn(
                &["pack-objects", "--revs", "--stdout", "--quiet"],
                piped_both(),
            )
            .await?;
        let mut index = mirror
            .spawn(
                &["index-pack", "--stdin", "--strict", "--fix-thin"],
                SpawnIo {
                    stdin: Stdio::piped(),
                    stdout: Stdio::piped(),
                    stderr: Stdio::null(),
                },
            )
            .await?;
        let announced = index.child().stdout.take();
        let mut wants = pack
            .child()
            .stdin
            .take()
            .ok_or_else(|| reject("no pack stdin"))?;
        let mut packed = pack
            .child()
            .stdout
            .take()
            .ok_or_else(|| reject("no pack stdout"))?;
        let mut indexed = index
            .child()
            .stdin
            .take()
            .ok_or_else(|| reject("no index stdin"))?;
        let feed = async move {
            wants.write_all(wanted.as_bytes()).await?;
            drop(wants);
            Ok::<_, std::io::Error>(())
        };
        let pipe = async move {
            tokio::io::copy(&mut packed, &mut indexed).await?;
            indexed.shutdown().await?;
            Ok::<_, std::io::Error>(())
        };
        let named = async move {
            let mut reader = BufReader::new(announced.ok_or_else(|| reject("no index stdout"))?);
            let mut line = Vec::new();
            read_bounded(&mut reader, &mut line, 128, b'\n').await?;
            let line = String::from_utf8_lossy(&line).into_owned();
            match line.split_once('\t') {
                Some(("pack" | "keep", sha)) if is_sha(sha) => Ok(format!("pack-{sha}")),
                _ => Err(reject("index-pack named no pack")),
            }
        };
        let (fed, piped, named) = tokio::join!(feed, pipe, named);
        let (packed, indexed) = (pack.wait().await, index.wait().await);
        let imported = match (fed, piped, packed, indexed, named) {
            (Ok(()), Ok(()), Ok(0), Ok(0), Ok(name)) => Ok(name),
            (_, _, Err(error), _, _) | (_, _, _, Err(error), _) => Err(error),
            (_, _, _, _, Err(error)) => Err(error),
            _ => Err(reject("pack import failed")),
        };
        let pack_name = match imported {
            Ok(name) => name,
            Err(error) => {
                // Nothing references a partial import; a killed index-pack leaves only its temp files.
                remove_temp_packs(&request.mirror.join("objects/pack"))?;
                let failed = self
                    .advance(
                        &request.key,
                        QuarantineState::Verified,
                        QuarantineState::Failed,
                        Some(tip),
                    )
                    .await;
                remove_attempt(&request.attempt_dir)?;
                failed?;
                return Err(error);
            }
        };
        let packs = vec![pack_name];
        if !self.ledger.imported(&request.key, tip, &packs).await? {
            return Err(reject(format!(
                "attempt {} is not verified (wanted imported_unreferenced)",
                request.key.attempt_id
            )));
        }
        #[cfg(any(test, feature = "mesh-test-hooks"))]
        self.runtime
            .failpoints()
            .hit(super::failpoint::Point::QuarantineAfterImport)
            .await?;
        self.stage(request, tip, &lock, packs, pin).await
    }

    /// Recovery from `imported_unreferenced`: takes the `MirrorLock`, then one more create-only attempt.
    pub async fn reference(
        &self,
        request: &QuarantineRequest,
        tip: &str,
        pin: &[u8],
    ) -> Result<Quarantined, DaemonError> {
        request.key.validate()?;
        if !is_sha(tip) {
            return Err(reject("malformed staging tip"));
        }
        let lock = MirrorLock::acquire(&request.mirror).await?;
        let packs = self.ledger.packs(&request.key).await?.unwrap_or_default();
        self.stage(request, tip, &lock, packs, pin).await
    }

    /// Creates the staging ref create-only (never moves an existing one) while `lock` is held.
    async fn stage(
        &self,
        request: &QuarantineRequest,
        tip: &str,
        lock: &MirrorLock,
        packs: Vec<String>,
        pin: &[u8],
    ) -> Result<Quarantined, DaemonError> {
        lock.guards(&request.mirror)?;
        // Durable row first (a no-op self-transition is the conditional read): a stale or wrong-tip retry
        // must never create the ref that would then block the real recovery.
        self.advance(
            &request.key,
            QuarantineState::ImportedUnreferenced,
            QuarantineState::ImportedUnreferenced,
            Some(tip),
        )
        .await?;
        let mirror = self.mirror_git(request);
        let staging = request.key.staging_ref();
        let created = mirror.run(&["update-ref", &staging, tip, ZERO_SHA]).await?;
        if !created.success() {
            let existing = mirror
                .run(&["rev-parse", "--verify", "--quiet", &staging])
                .await?;
            let existing = String::from_utf8_lossy(&existing.stdout).trim().to_owned();
            if existing != tip {
                if !existing.is_empty() {
                    self.ledger
                        .transition(
                            &request.key,
                            QuarantineState::ImportedUnreferenced,
                            QuarantineState::Failed,
                            Some(tip),
                        )
                        .await?;
                }
                return Err(reject(format!("staging ref {staging} not created")));
            }
        }
        let closure = mirror
            .spawn(
                &["rev-list", "--objects", "--quiet", &staging],
                SpawnIo {
                    stdin: Stdio::null(),
                    stdout: Stdio::null(),
                    stderr: Stdio::null(),
                },
            )
            .await?
            .wait()
            .await?;
        if closure != 0 {
            return Err(reject("staged closure incomplete"));
        }
        let key = &request.key;
        if !self.ledger.mark_staged(key, tip, pin).await? {
            return Err(reject(format!(
                "attempt {} is not imported_unreferenced or its origin's pin changed",
                key.attempt_id
            )));
        }
        if request.key.direction == QuarantineDirection::PeerReceive {
            remove_attempt(&request.attempt_dir)?;
        }
        Ok(Quarantined {
            key: request.key.clone(),
            state: QuarantineState::Staged,
            tip_sha: Some(tip.to_owned()),
            staging_ref: Some(staging),
            packs,
        })
    }

    /// Origin return: [`Self::publish_packs`], then `published_at`.
    pub async fn publish_return(
        &self,
        staged: &Quarantined,
        imp_git: &Path,
        user_objects: &Path,
    ) -> Result<(), DaemonError> {
        self.publish_packs(staged, imp_git, user_objects).await?;
        self.record_published(staged).await
    }

    /// Origin return: verified pack/idx pairs → user `objects/pack/` (no git there), fsynced; no marker.
    pub async fn publish_packs(
        &self,
        staged: &Quarantined,
        imp_git: &Path,
        user_objects: &Path,
    ) -> Result<(), DaemonError> {
        if staged.state != QuarantineState::Staged
            || staged.key.direction != QuarantineDirection::OriginReturn
        {
            return Err(reject("only a staged origin return can be published"));
        }
        let tip = staged
            .tip_sha
            .as_deref()
            .filter(|tip| is_sha(tip))
            .ok_or_else(|| reject("a staged return without a tip"))?;
        let tip = parse_oid(tip)?;
        let _lock = MirrorLock::acquire(imp_git).await?;
        let source = imp_git.join("objects/pack");
        let target = user_objects.join("pack");
        // Only this attempt's packs: `<imp>.git` can hold other attempts' packs too (#13).
        let pairs = staged
            .packs
            .iter()
            .map(|name| {
                name.strip_prefix("pack-")
                    .filter(|sha| is_sha(sha))
                    .map(str::to_owned)
                    .ok_or_else(|| reject(format!("malformed pack name {name}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut holds_tip = false;
        for sha in &pairs {
            let index = verify_pair(&source, sha)?;
            verify_checksums(&source, sha)?;
            holds_tip |= index.position(&tip)?.is_some();
        }
        if !holds_tip {
            return Err(reject("no pack being published holds the staged tip"));
        }
        for sha in pairs {
            copy_durably(&source.join(format!("pack-{sha}.pack")), &target)?;
            copy_durably(&source.join(format!("pack-{sha}.idx")), &target)?;
            verify_pair(&target, &sha)?;
        }
        std::fs::File::open(&target)?.sync_all()?;
        #[cfg(any(test, feature = "mesh-test-hooks"))]
        self.runtime
            .failpoints()
            .hit(super::failpoint::Point::QuarantineAfterPublish)
            .await?;
        Ok(())
    }

    /// `published_at`: the durable predicate promotion reserves on, so only after the destination closure verified.
    pub async fn record_published(&self, staged: &Quarantined) -> Result<(), DaemonError> {
        let now = self.runtime.clock().now_ms();
        let tip = staged
            .tip_sha
            .as_deref()
            .ok_or_else(|| reject("a staged return has no tip"))?;
        self.ledger.mark_published(&staged.key, tip, now).await
    }

    /// Which of `shas` the import target's stores lack as commits (#15); probed from the object-less repo.
    pub async fn missing_prerequisites(
        &self,
        request: &QuarantineRequest,
        shas: &[String],
    ) -> Result<Vec<String>, DaemonError> {
        if shas.iter().any(|sha| !is_sha(sha)) {
            return Err(reject("malformed prerequisite"));
        }
        if shas.is_empty() {
            return Ok(Vec::new());
        }
        let probe = self.probe_git(request);
        probe.init()?;
        let query: String = shas.iter().map(|sha| format!("{sha}\n")).collect();
        let answered = probe
            .run_with_stdin(
                &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
                Some(query.as_bytes()),
            )
            .await?
            .ok("cat-file")?;
        let answered = String::from_utf8_lossy(&answered.stdout).into_owned();
        Ok(shas
            .iter()
            .filter(|sha| !answered.lines().any(|line| line == format!("{sha} commit")))
            .cloned()
            .collect())
    }

    /// The S6 tree checks for a tip the target already holds (an empty delta), run from the object-less probe.
    pub async fn check_tree_at(
        &self,
        request: &QuarantineRequest,
        tip: &str,
    ) -> Result<(), DaemonError> {
        if !is_sha(tip) {
            return Err(reject("malformed tip"));
        }
        let probe = self.probe_git(request);
        probe.init()?;
        self.check_tree(&probe, tip).await
    }

    /// Proves `candidate`'s full closure is in `user_objects` (§2.4) from a private object-less probe under
    /// `rw_dir` whose only store is `user_objects`: no refs, no `shallow` graft. `Err` means pending.
    pub async fn verify_destination_closure(
        &self,
        rw_dir: &Path,
        ro_dir: &Path,
        user_objects: &Path,
        candidate: &str,
    ) -> Result<Closure, DaemonError> {
        if !is_sha(candidate) {
            return Err(reject("malformed closure candidate"));
        }
        let git_dir = rw_dir.join("closure.git");
        remove_attempt(&git_dir)?;
        let probe = ContainedGit::private(&self.sandbox, &git_dir, rw_dir, ro_dir)
            .with_alternates([user_objects.to_path_buf()])
            .with_limits(self.limits.git);
        probe.init()?;
        let mut walk = probe
            .spawn(
                &[
                    "rev-list",
                    "--objects",
                    "--no-object-names",
                    "--missing=print",
                    candidate,
                ],
                SpawnIo {
                    stdin: Stdio::null(),
                    stdout: Stdio::piped(),
                    stderr: Stdio::piped(),
                },
            )
            .await?;
        let listed = walk.child().stdout.take();
        let errors = walk.child().stderr.take();
        let cgroup = walk.cgroup().clone();
        let scan = async move {
            let mut reader = BufReader::new(listed.ok_or_else(|| reject("no rev-list output"))?);
            let (mut sample, mut seen, mut line) = (Vec::new(), 0u64, Vec::new());
            while read_bounded(&mut reader, &mut line, 4096, b'\n').await? {
                let Some(oid) = line.strip_prefix(b"?") else {
                    continue;
                };
                if seen == 0 {
                    // The outcome is already definitive: stop the walk, keep reading what was buffered.
                    let _ = cgroup.kill();
                }
                seen += 1;
                if sample.len() < MAX_MISSING_SAMPLE {
                    sample.push(String::from_utf8_lossy(oid).into_owned());
                }
            }
            Ok::<_, DaemonError>((sample, seen))
        };
        let stderr = read_capped(errors, MAX_PROBE_STDERR);
        let (scanned, stderr) = tokio::join!(scan, stderr);
        if scanned.is_err() {
            walk.kill();
        }
        let status = walk.wait().await?;
        let (sample, seen) = scanned?;
        if seen > 0 {
            return Ok(Closure::Missing {
                truncated: true,
                total_seen: seen,
                sample,
            });
        }
        if status != 0 {
            return Err(DaemonError::Invalid(format!(
                "destination closure probe exited {status}: {}",
                String::from_utf8_lossy(&stderr.unwrap_or_default()).trim()
            )));
        }
        Ok(Closure::Verified)
    }
}

const MAX_MISSING_SAMPLE: usize = 32;
const MAX_PROBE_STDERR: usize = 64 * 1024;
const MAX_FAILURE_REASON: usize = 4096;

/// The destination-closure verdict (§2.4); the probe stops at the first missing object, so `truncated` is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Closure {
    Verified,
    Missing {
        sample: Vec<String>,
        total_seen: u64,
        truncated: bool,
    },
}

impl Closure {
    /// `failure_reason` for a definitive failure: `destination_closure: <sample>`, at most 4 KiB.
    pub fn failure_reason(&self) -> Option<String> {
        let Self::Missing { sample, .. } = self else {
            return None;
        };
        let mut reason = String::from("destination_closure:");
        for oid in sample {
            if reason.len() + 1 + oid.len() > MAX_FAILURE_REASON {
                break;
            }
            reason.push(' ');
            reason.push_str(oid);
        }
        Some(reason)
    }
}

/// Reads to EOF, keeping at most `cap` bytes.
async fn read_capped(
    pipe: Option<impl AsyncRead + Unpin>,
    cap: usize,
) -> Result<Vec<u8>, DaemonError> {
    let Some(mut pipe) = pipe else {
        return Ok(Vec::new());
    };
    let (mut kept, mut chunk) = (Vec::new(), vec![0u8; 8 * 1024]);
    loop {
        let read = pipe.read(&mut chunk).await?;
        if read == 0 {
            return Ok(kept);
        }
        let room = cap.saturating_sub(kept.len());
        kept.extend_from_slice(&chunk[..read.min(room)]);
    }
}

/// SHA-256 of everything read from `input`, handing each chunk to `sink` as well.
fn hash_stream(
    input: &mut impl Read,
    mut sink: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<[u8; 32], DaemonError> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            return Ok(hasher.finalize().into());
        }
        hasher.update(&buffer[..read]);
        sink(&buffer[..read])?;
    }
}

fn sha256_file(path: &Path) -> Result<[u8; 32], DaemonError> {
    hash_stream(&mut std::fs::File::open(path)?, |_| Ok(()))
}

/// Hashes `source` while copying it to a fresh temp, fsyncs, re-hashes the copy, then renames it in.
fn copy_durably(source: &Path, target_dir: &Path) -> Result<(), DaemonError> {
    let name = source
        .file_name()
        .ok_or_else(|| reject("pack without a name"))?;
    let destination = target_dir.join(name);
    match std::fs::symlink_metadata(&destination) {
        Ok(meta) if meta.is_file() => {
            return if sha256_file(&destination)? == sha256_file(source)? {
                Ok(())
            } else {
                Err(reject(format!(
                    "{} already exists with different content",
                    name.to_string_lossy()
                )))
            };
        }
        Ok(_) => return Err(reject(format!("{} is not a file", name.to_string_lossy()))),
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        Err(_) => {}
    }
    let temp = target_dir.join(format!(
        "tmp_akort_{}_{}",
        uuid::Uuid::now_v7().simple(),
        name.to_string_lossy()
    ));
    let copied = (|| {
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let expected = hash_stream(&mut std::fs::File::open(source)?, |chunk| {
            output.write_all(chunk)
        })?;
        output.sync_all()?;
        drop(output);
        if sha256_file(&temp)? != expected {
            return Err(reject(format!(
                "{} copy does not match its source",
                name.to_string_lossy()
            )));
        }
        std::fs::rename(&temp, &destination)?;
        Ok(())
    })();
    if copied.is_err() {
        // The copy's own error is the one worth reporting; a leftover tmp_ file is GC'd with the pack dir.
        let _ = std::fs::remove_file(&temp);
    }
    copied
}

/// `cat-file --batch-command` over the tip: `info <tip>:<path>` and `contents <sha>`.
struct TreeLookup<'t> {
    tip: &'t str,
    feed: ChildStdin,
    replies: BufReader<ChildStdout>,
    reply: Vec<u8>,
}

struct TreeEntry {
    mode: String,
    sha: String,
    size: u64,
}

impl TreeLookup<'_> {
    async fn ask(&mut self, command: &str) -> Result<Option<TreeEntry>, DaemonError> {
        if command.contains(['\n', '\0']) {
            return Err(reject("tree lookup with a control character"));
        }
        self.feed
            .write_all(format!("{command}\n").as_bytes())
            .await?;
        self.feed.flush().await?;
        if !read_bounded(
            &mut self.replies,
            &mut self.reply,
            MAX_TREE_RECORD + 128,
            b'\n',
        )
        .await?
        {
            return Err(reject("cat-file closed early"));
        }
        let reply = std::str::from_utf8(&self.reply).map_err(|_| reject("bad cat-file reply"))?;
        let mut fields = reply.rsplitn(4, ' ');
        match (fields.next(), fields.next(), fields.next(), fields.next()) {
            (Some(size), Some(_kind), Some(sha), Some(mode)) if is_sha(sha) => {
                Ok(Some(TreeEntry {
                    mode: mode.to_owned(),
                    sha: sha.to_owned(),
                    size: size.parse().map_err(|_| reject("bad cat-file size"))?,
                }))
            }
            _ if reply.ends_with(" missing") || reply.ends_with(" ambiguous") => Ok(None),
            _ => Err(reject("bad cat-file reply")),
        }
    }

    async fn info(&mut self, path: &str) -> Result<Option<TreeEntry>, DaemonError> {
        let command = format!("info {}:{path}", self.tip);
        self.ask(&command).await
    }

    async fn contents(&mut self, sha: &str, max: u64) -> Result<Vec<u8>, DaemonError> {
        let entry = self
            .ask(&format!("contents {sha}"))
            .await?
            .ok_or_else(|| reject(format!("blob {sha} is missing")))?;
        if entry.size > max {
            return Err(reject(format!("blob {sha} is over {max} bytes")));
        }
        let mut body = vec![0u8; entry.size as usize + 1];
        self.replies.read_exact(&mut body).await?;
        if body.pop() != Some(b'\n') {
            return Err(reject("bad cat-file contents framing"));
        }
        Ok(body)
    }

    /// Walks the link like the kernel would over the checked-out tip, with a hop limit and `.git` guard.
    async fn resolve_symlink(&mut self, link_path: &str, sha: &str) -> Result<(), DaemonError> {
        let escape = || reject(format!("{link_path}: symlink escapes the tree"));
        let mut resolved: Vec<String> = link_path.split('/').map(str::to_owned).collect();
        resolved.pop();
        let mut pending = VecDeque::new();
        let target = self.contents(sha, MAX_SYMLINK_TARGET).await?;
        push_target(&mut pending, &target).ok_or_else(escape)?;
        let (mut hops, mut lexical) = (1usize, false);
        while let Some(component) = pending.pop_front() {
            match component.as_str() {
                "" | "." => {}
                ".." => {
                    resolved.pop().ok_or_else(escape)?;
                }
                name => {
                    if fold_component(name) == ".git" {
                        return Err(reject(format!("{link_path}: symlink reaches .git")));
                    }
                    resolved.push(name.to_owned());
                    if resolved.len() > MAX_TREE_DEPTH {
                        return Err(escape());
                    }
                    if lexical {
                        continue;
                    }
                    match self.info(&resolved.join("/")).await? {
                        Some(entry) if entry.mode == "040000" => {}
                        Some(entry) if entry.mode == "120000" => {
                            hops += 1;
                            if hops > MAX_SYMLINK_HOPS {
                                return Err(reject(format!(
                                    "{link_path}: more than {MAX_SYMLINK_HOPS} symlink hops"
                                )));
                            }
                            resolved.pop();
                            let next = self.contents(&entry.sha, MAX_SYMLINK_TARGET).await?;
                            push_target(&mut pending, &next).ok_or_else(escape)?;
                        }
                        // A file or a dangling name ends real resolution; the rest is checked lexically.
                        _ => lexical = true,
                    }
                }
            }
        }
        Ok(())
    }
}

/// Prepends a relative target's components; `None` for absolute, empty, or non-UTF-8 targets.
fn push_target(pending: &mut VecDeque<String>, target: &[u8]) -> Option<()> {
    let target = std::str::from_utf8(target).ok()?;
    if target.is_empty() || target.starts_with('/') || target.contains(['\0', '\n']) {
        return None;
    }
    for component in target.split('/').rev() {
        pending.push_front(component.to_owned());
    }
    Some(())
}

/// Parses `<mode> <type> <sha>\t<path>\0` records as they stream by; nothing accumulates.
async fn scan_tree(
    listed: Option<impl AsyncRead + Unpin>,
    lookup: &mut TreeLookup<'_>,
    limits: &QuarantineLimits,
) -> Result<(), DaemonError> {
    let mut reader = BufReader::new(listed.ok_or_else(|| reject("no ls-tree output"))?);
    let mut record = Vec::new();
    let (mut entries, mut path_bytes) = (0u64, 0u64);
    while read_bounded(&mut reader, &mut record, MAX_TREE_RECORD, 0).await? {
        entries += 1;
        if entries > limits.max_tree_entries {
            return Err(reject(format!(
                "tree has more than {} entries",
                limits.max_tree_entries
            )));
        }
        let line = std::str::from_utf8(&record).map_err(|_| reject("non-UTF-8 path"))?;
        let (meta, path) = line
            .split_once('\t')
            .ok_or_else(|| reject("bad ls-tree record"))?;
        path_bytes = path_bytes.saturating_add(path.len() as u64);
        if path_bytes > limits.max_tree_path_bytes {
            return Err(reject(format!(
                "tree paths exceed {} bytes",
                limits.max_tree_path_bytes
            )));
        }
        let mut meta = meta.split(' ');
        let (mode, sha) = match (meta.next(), meta.next(), meta.next()) {
            (Some(mode), Some(_kind), Some(sha)) if is_sha(sha) => (mode, sha),
            _ => return Err(reject("bad ls-tree record")),
        };
        check_path(path)?;
        if mode == "160000" {
            return Err(reject(format!("{path}: submodule entry")));
        }
        let leaf = path.rsplit('/').next().unwrap_or(path);
        let attributes = leaf.eq_ignore_ascii_case(".gitattributes");
        if mode == "120000" {
            if attributes {
                return Err(reject(format!("{path}: symlinked .gitattributes")));
            }
            lookup.resolve_symlink(path, sha).await?;
        } else if attributes {
            let blob = lookup.contents(sha, MAX_ATTRIBUTE_BLOB).await?;
            if attributes_forbidden(&blob) {
                return Err(reject(format!("{path}: filter/diff/merge attribute")));
            }
        }
    }
    Ok(())
}

/// `..`, `.`, empty and absolute components; `.git` incl. NTFS/HFS+ aliases; `.gitmodules`; depth ≤ 64.
fn check_path(path: &str) -> Result<(), DaemonError> {
    if path.starts_with('/') || path.contains(['\0', '\n']) {
        return Err(reject(format!(
            "{path:?}: absolute path or control character"
        )));
    }
    let components: Vec<&str> = path.split('/').collect();
    if components.len() > MAX_TREE_DEPTH {
        return Err(reject(format!("{path}: tree deeper than {MAX_TREE_DEPTH}")));
    }
    for component in components {
        if component.is_empty() || component == "." || component == ".." {
            return Err(reject(format!("{path}: unsafe component")));
        }
        let folded = fold_component(component);
        if folded == ".git" || folded == "git~1" {
            return Err(reject(format!("{path}: .git alias")));
        }
        if folded == ".gitmodules" || folded.starts_with("gitmod~") {
            return Err(reject(format!("{path}: .gitmodules")));
        }
    }
    Ok(())
}

/// Lowercases, drops HFS+-ignorable code points, and trims NTFS trailing dots/spaces and `:stream`s.
fn fold_component(component: &str) -> String {
    const IGNORABLE: &[char] = &[
        '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}',
        '\u{202d}', '\u{202e}', '\u{206a}', '\u{206b}', '\u{206c}', '\u{206d}', '\u{206e}',
        '\u{206f}', '\u{feff}',
    ];
    let kept: String = component
        .chars()
        .filter(|c| !IGNORABLE.contains(c))
        .collect::<String>()
        .to_lowercase();
    let stem = kept.split(':').next().unwrap_or_default();
    stem.trim_end_matches(['.', ' ']).to_owned()
}

fn attributes_forbidden(blob: &[u8]) -> bool {
    String::from_utf8_lossy(blob).lines().any(|line| {
        let line = line.trim();
        !line.starts_with('#')
            && line.split_whitespace().skip(1).any(|attr| {
                let name = attr.trim_start_matches(['-', '!']);
                let name = name.split('=').next().unwrap_or_default();
                matches!(name, "filter" | "diff" | "merge")
            })
    })
}
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::process::Command;

    use crate::daemon::DaemonConfig;

    use super::*;
    use crate::containment::ContainmentPolicy;
    use crate::mesh::clock::SystemBootClock;
    use crate::mesh::failpoint::Point;
    use crate::mesh::lane_process;

    #[test]
    fn path_rules_reject_escapes_and_aliases() {
        for bad in [
            "../x",
            "a/../../b",
            "/abs",
            ".git/config",
            "a/.GIT/x",
            "a/.git./x",
            "a/.git /x",
            "a/git~1/x",
            "a/.g\u{200c}it/x",
            ".gitmodules",
            "a/.GitModules",
            "a//b",
        ] {
            assert!(check_path(bad).is_err(), "{bad:?}");
        }
        let deep = vec!["d"; 65].join("/");
        assert!(check_path(&deep).is_err());
        for good in ["src/main.rs", ".github/x", "a/.gitignore", "a/..b", "git"] {
            assert!(check_path(good).is_ok(), "{good:?}");
        }
        assert!(attributes_forbidden(b"*.bin filter=lfs\n"));
        assert!(attributes_forbidden(b"*.c diff\n"));
        assert!(attributes_forbidden(b"* -merge\n"));
        assert!(!attributes_forbidden(b"# filter=x\n*.txt text eol=lf\n"));
    }

    /// `env-origin`'s pinned ed25519 key in [`pin_origin`].
    const TEST_PIN: [u8; 32] = [1; 32];

    /// `(attempt_id, state, tip_sha, published_at)` per accepted write, in order.
    type Row = (String, QuarantineState, Option<String>, Option<i64>);

    /// Mirrors the daemon's conditional SQL: per-key state and an immutable tip.
    #[derive(Default)]
    struct Ledger {
        rows: Mutex<Vec<Row>>,
        states: Mutex<HashMap<String, (QuarantineState, Option<String>)>>,
    }

    impl AttemptLedger for Ledger {
        fn begin<'a>(
            &'a self,
            key: &'a AttemptKey,
            _binding: &'a AttemptBinding,
        ) -> Io<'a, Result<bool, DaemonError>> {
            let mut states = self.states.lock();
            let fresh = !states.contains_key(&key.attempt_id);
            if fresh {
                states.insert(key.attempt_id.clone(), (QuarantineState::Receiving, None));
                self.rows.lock().push((
                    key.attempt_id.clone(),
                    QuarantineState::Receiving,
                    None,
                    None,
                ));
            }
            Box::pin(async move { Ok(fresh) })
        }

        fn transition<'a>(
            &'a self,
            key: &'a AttemptKey,
            from: QuarantineState,
            to: QuarantineState,
            tip: Option<&'a str>,
        ) -> Io<'a, Result<bool, DaemonError>> {
            let mut states = self.states.lock();
            let current = states.get(&key.attempt_id).cloned();
            let moved = current.as_ref().is_some_and(|(state, held)| {
                *state == from && (tip.is_none() || held.is_none() || held.as_deref() == tip)
            });
            if moved {
                let kept = tip.map(str::to_owned).or(current.and_then(|row| row.1));
                states.insert(key.attempt_id.clone(), (to, kept));
                self.rows
                    .lock()
                    .push((key.attempt_id.clone(), to, tip.map(str::to_owned), None));
            }
            Box::pin(async move { Ok(moved) })
        }

        fn mark_staged<'a>(
            &'a self,
            key: &'a AttemptKey,
            tip_sha: &'a str,
            _pin: &'a [u8],
        ) -> Io<'a, Result<bool, DaemonError>> {
            let from = QuarantineState::ImportedUnreferenced;
            self.transition(key, from, QuarantineState::Staged, Some(tip_sha))
        }

        fn mark_published<'a>(
            &'a self,
            key: &'a AttemptKey,
            _tip_sha: &'a str,
            at_ms: i64,
        ) -> Io<'a, Result<(), DaemonError>> {
            let staged = self
                .states
                .lock()
                .get(&key.attempt_id)
                .is_some_and(|row| row.0 == QuarantineState::Staged);
            if staged {
                self.rows.lock().push((
                    key.attempt_id.clone(),
                    QuarantineState::Staged,
                    None,
                    Some(at_ms),
                ));
            }
            Box::pin(async move {
                if staged {
                    Ok(())
                } else {
                    Err(DaemonError::Invalid("not staged".into()))
                }
            })
        }
    }

    impl Ledger {
        fn last_state(&self) -> QuarantineState {
            self.rows.lock().last().expect("row").1
        }
    }

    struct Fixture {
        root: PathBuf,
        quarantine: Quarantine,
        ledger: Arc<Ledger>,
        src: PathBuf,
        mirror: PathBuf,
        base: String,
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

    impl Fixture {
        fn new() -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let root = PathBuf::from(format!("/tmp/akq-{}", &id[id.len() - 8..]));
            let state = root.join("state");
            for dir in ["state", "data/ro", "data/src", "data/q"] {
                std::fs::create_dir_all(root.join(dir)).expect("dir");
            }
            let runtime = MeshRuntime::new(Arc::new(SystemBootClock));
            let sandbox = GitSandbox::new(
                ContainmentPolicy::new(),
                &state,
                lane_process::test_launcher(&runtime, crate::SHIM_ENTRY),
                runtime.clock().clone(),
            )
            .expect("sandbox");
            let src = root.join("data/src");
            host_git(&src, &["init", "-q", "-b", "main"]);
            std::fs::write(src.join("a.txt"), "base\n").expect("write");
            host_git(&src, &["add", "-A"]);
            host_git(&src, &["commit", "-q", "-m", "base"]);
            let base = host_git(&src, &["rev-parse", "HEAD"]);
            let mirror = root.join("data/mirror.git");
            std::fs::create_dir_all(&mirror).expect("mirror");
            let mirror_git =
                ContainedGit::private(&sandbox, &mirror, &mirror, &root.join("data/ro"));
            mirror_git.init().expect("init mirror");
            host_git(
                &src,
                &[
                    "push",
                    "-q",
                    mirror.to_str().expect("utf8"),
                    "main:refs/heads/base",
                ],
            );
            let ledger = Arc::new(Ledger::default());
            let quarantine = Quarantine {
                sandbox,
                runtime,
                ledger: ledger.clone(),
                limits: QuarantineLimits::default(),
            };
            Self {
                root,
                quarantine,
                ledger,
                src,
                mirror,
                base,
            }
        }

        /// Commits `files` on top of base and bundles `base..main` as `advertised`.
        fn bundle(
            &self,
            attempt: &str,
            files: &[(&str, &[u8])],
            symlinks: &[(&str, &str)],
            advertised: &str,
        ) -> QuarantineRequest {
            host_git(&self.src, &["checkout", "-q", "-B", "main", &self.base]);
            host_git(&self.src, &["clean", "-q", "-fdx"]);
            for (path, body) in files {
                let full = self.src.join(path);
                std::fs::create_dir_all(full.parent().expect("parent")).expect("dirs");
                std::fs::write(full, body).expect("write");
            }
            for (link, target) in symlinks {
                let full = self.src.join(link);
                std::fs::create_dir_all(full.parent().expect("parent")).expect("dirs");
                std::os::unix::fs::symlink(target, full).expect("symlink");
            }
            host_git(&self.src, &["add", "-A"]);
            host_git(&self.src, &["commit", "-q", "-m", attempt]);
            host_git(&self.src, &["update-ref", advertised, "HEAD"]);
            let attempt_dir = self.root.join("data/q").join(attempt);
            let rw = attempt_dir.join("rw");
            std::fs::create_dir_all(&rw).expect("rw");
            let bundle = rw.join("in.bundle");
            host_git(
                &self.src,
                &[
                    "bundle",
                    "create",
                    "-q",
                    bundle.to_str().expect("utf8"),
                    advertised,
                    &format!("^{}", self.base),
                ],
            );
            QuarantineRequest {
                key: AttemptKey {
                    dispatch_id: "d1".into(),
                    attempt_id: attempt.into(),
                    direction: QuarantineDirection::PeerReceive,
                },
                binding: test_binding("d1"),
                attempt_dir,
                bundle,
                mirror: self.mirror.clone(),
                mirror_alternates: Vec::new(),
                advertised_ref: "refs/akort/dispatch/d1/in".into(),
                expected_prerequisites: vec![self.base.clone()],
                expected_tip: None,
                ro_dir: self.root.join("data/ro"),
            }
        }

        /// Every mirror path (config, info/, objects/info/alternates, packs, refs…) with its bytes, inode
        /// and mtime: a reseal rewrites identical bytes into a new inode, so it shows up here too.
        fn mirror_snapshot(&self) -> Vec<(String, Vec<u8>, u64, i64, i64)> {
            use std::os::unix::fs::MetadataExt;
            let walk = Command::new("find")
                .arg(&self.mirror)
                .output()
                .expect("find");
            let mut paths: Vec<String> = String::from_utf8_lossy(&walk.stdout)
                .lines()
                .map(str::to_owned)
                .collect();
            paths.sort();
            paths
                .into_iter()
                .map(|path| {
                    let meta = std::fs::symlink_metadata(&path).expect("meta");
                    let bytes = if meta.is_file() {
                        std::fs::read(&path).expect("read")
                    } else {
                        Vec::new()
                    };
                    (path, bytes, meta.ino(), meta.mtime(), meta.mtime_nsec())
                })
                .collect()
        }

        fn staging_ref_in_mirror(&self, request: &QuarantineRequest) -> Option<String> {
            let out = Command::new("git")
                .arg("--git-dir")
                .arg(&self.mirror)
                .args([
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &request.key.staging_ref(),
                ])
                .output()
                .expect("git");
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    const IN_REF: &str = "refs/akort/dispatch/d1/in";

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn valid_bundle_is_staged_with_its_full_closure() {
        let fx = Fixture::new();
        let request = fx.bundle(
            "a1",
            &[("src/lib.rs", b"fn x() {}\n")],
            &[("src/link", "lib.rs")],
            IN_REF,
        );
        let staged = fx
            .quarantine
            .quarantine(&request, &TEST_PIN)
            .await
            .expect("staged");
        let tip = staged.tip_sha.clone().expect("tip");
        assert_eq!(staged.state, QuarantineState::Staged);
        let mirror = ContainedGit::private(
            &fx.quarantine.sandbox,
            &fx.mirror,
            &fx.mirror,
            &request.ro_dir,
        );
        let resolved = mirror
            .run(&["rev-parse", &request.key.staging_ref()])
            .await
            .expect("rev-parse");
        assert_eq!(String::from_utf8_lossy(&resolved.stdout).trim(), tip);
        mirror
            .run(&["fsck", "--strict", "--no-progress"])
            .await
            .expect("fsck")
            .ok("fsck")
            .expect("clean");
        assert!(
            !request.attempt_dir.exists(),
            "peer attempts are removed once staged"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn rejected_bundles_leave_the_mirror_untouched() {
        let fx = Fixture::new();
        let before = fx.mirror_snapshot();
        let cases: Vec<(&str, QuarantineRequest)> = vec![
            (
                "ref substitution",
                fx.bundle("r1", &[("x", b"1")], &[], "refs/heads/other"),
            ),
            (
                "gitmodules",
                fx.bundle(
                    "r2",
                    &[(".gitmodules", b"[submodule \"s\"]\n\turl = file:///etc\n")],
                    &[],
                    IN_REF,
                ),
            ),
            (
                "attributes filter",
                fx.bundle("r3", &[(".gitattributes", b"* filter=evil\n")], &[], IN_REF),
            ),
            (
                "symlink escape",
                fx.bundle("r4", &[], &[("esc", "../../../etc/passwd")], IN_REF),
            ),
        ];
        for (name, request) in cases {
            let error = fx
                .quarantine
                .quarantine(&request, &TEST_PIN)
                .await
                .expect_err(name);
            assert!(
                matches!(error, DaemonError::QuarantineRejected(_)),
                "{name}: {error}"
            );
            assert_eq!(fx.ledger.last_state(), QuarantineState::Failed, "{name}");
            assert!(!request.attempt_dir.exists(), "{name}: attempt removed");
            assert_eq!(fx.mirror_snapshot(), before, "{name}: mirror changed");
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn object_and_expansion_bombs_are_rejected_before_import() {
        let mut fx = Fixture::new();
        let before = fx.mirror_snapshot();
        fx.quarantine.limits = QuarantineLimits {
            max_objects: 2,
            ..QuarantineLimits::default()
        };
        let request = fx.bundle(
            "b1",
            &[("a/1", b"1"), ("a/2", b"2"), ("a/3", b"3")],
            &[],
            IN_REF,
        );
        let error = fx
            .quarantine
            .quarantine(&request, &TEST_PIN)
            .await
            .expect_err("count bomb");
        assert!(error.to_string().contains("objects"), "{error}");
        fx.quarantine.limits = QuarantineLimits {
            max_expanded_bytes: 1024,
            ..QuarantineLimits::default()
        };
        let request = fx.bundle("b2", &[("big", &vec![b'z'; 64 * 1024])], &[], IN_REF);
        let error = fx
            .quarantine
            .quarantine(&request, &TEST_PIN)
            .await
            .expect_err("expansion bomb");
        assert!(error.to_string().contains("expands"), "{error}");
        assert_eq!(fx.mirror_snapshot(), before);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn crash_after_import_recovers_create_only() {
        let fx = Fixture::new();
        fx.quarantine
            .runtime
            .failpoints()
            .crash(Point::QuarantineAfterImport);
        let request = fx.bundle("c1", &[("c", b"c")], &[], IN_REF);
        fx.quarantine
            .quarantine(&request, &TEST_PIN)
            .await
            .expect_err("crash");
        assert_eq!(
            fx.ledger.last_state(),
            QuarantineState::ImportedUnreferenced
        );
        let tip = fx
            .ledger
            .rows
            .lock()
            .last()
            .and_then(|row| row.2.clone())
            .expect("tip");
        let staged = fx
            .quarantine
            .reference(&request, &tip, &TEST_PIN)
            .await
            .expect("resume");
        assert_eq!(staged.state, QuarantineState::Staged);
        let other = fx.bundle("c2", &[("d", b"d")], &[], IN_REF);
        let wrong = QuarantineRequest {
            key: request.key.clone(),
            ..other
        };
        let error = fx
            .quarantine
            .reference(&wrong, &fx.base, &TEST_PIN)
            .await
            .expect_err("never moved");
        assert!(
            error.to_string().contains("is not imported_unreferenced"),
            "{error}"
        );
        assert_eq!(fx.staging_ref_in_mirror(&request), Some(tip.clone()));
        assert_eq!(
            fx.ledger.last_state(),
            QuarantineState::Staged,
            "a staged attempt is never flipped to failed by a stray retry"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn origin_return_publishes_packs_into_the_user_repo_then_commits() {
        let fx = Fixture::new();
        let mut request = fx.bundle("o1", &[("o", b"o")], &[], IN_REF);
        let user_objects = fx.src.join(".git/objects");
        let imp = request.attempt_dir.join("imp.git");
        std::fs::create_dir_all(&imp).expect("imp");
        ContainedGit::private(&fx.quarantine.sandbox, &imp, &imp, &request.ro_dir)
            .with_alternates([user_objects.clone()])
            .init()
            .expect("init imp");
        host_git(&fx.src, &["checkout", "-q", "-B", "main", &fx.base]);
        host_git(&fx.src, &["update-ref", "-d", IN_REF]);
        host_git(&fx.src, &["reflog", "expire", "--expire=now", "--all"]);
        host_git(&fx.src, &["gc", "-q", "--prune=now"]);
        request.key.direction = QuarantineDirection::OriginReturn;
        request.mirror = imp.clone();
        request.mirror_alternates = vec![user_objects.clone()];
        let staged = fx
            .quarantine
            .quarantine(&request, &TEST_PIN)
            .await
            .expect("staged");
        let tip = staged.tip_sha.clone().expect("tip");
        let missing = Command::new("git")
            .arg("-C")
            .arg(&fx.src)
            .args(["cat-file", "-e", &tip])
            .status()
            .expect("git");
        assert!(
            !missing.success(),
            "user repo must not have the objects before publish"
        );
        let (source, target) = (imp.join("objects/pack"), user_objects.join("pack"));
        let sha = pack_pairs(&source).expect("pairs").pop().expect("one pack");
        let publish = |claim: Quarantined| {
            let (quarantine, imp, user_objects) =
                (fx.quarantine.clone(), imp.clone(), user_objects.clone());
            async move {
                quarantine
                    .publish_return(&claim, &imp, &user_objects)
                    .await
                    .map_err(|error| error.to_string())
            }
        };
        assert_eq!(staged.packs, vec![format!("pack-{sha}")]);
        let mut misnamed = staged.clone();
        misnamed.packs = vec!["pack-../x".into()];
        let error = publish(misnamed).await.expect_err("malformed name");
        assert!(error.contains("malformed pack name"), "{error}");
        // A flipped body byte keeps the name, trailer and idx back-pointer intact; only SHA-1 sees it.
        let index_len = std::fs::metadata(source.join(format!("pack-{sha}.idx")))
            .expect("idx")
            .len();
        let pack_len = std::fs::metadata(source.join(format!("pack-{sha}.pack")))
            .expect("pack")
            .len();
        for (ext, at) in [
            ("pack", pack_len / 2),
            ("idx", index_len - 2 * CHECKSUM - 1),
        ] {
            let path = source.join(format!("pack-{sha}.{ext}"));
            let original = std::fs::read(&path).expect("read");
            let mut tampered = original.clone();
            tampered[at as usize] ^= 0x01;
            let rewrite = |bytes: &[u8]| {
                std::fs::remove_file(&path).expect("rm read-only pack file");
                std::fs::write(&path, bytes).expect("rewrite");
            };
            rewrite(&tampered);
            verify_pair(&source, &sha).expect("the cheap pair check still passes");
            let error = publish(staged.clone()).await.expect_err(ext);
            assert!(error.contains("body checksum"), "{ext}: {error}");
            rewrite(&original);
        }
        let mut unbound = staged.clone();
        unbound.tip_sha = Some(fx.base.clone());
        let error = publish(unbound).await.expect_err("tip not in the pair");
        assert!(error.contains("staged tip"), "{error}");
        assert!(
            !target.join(format!("pack-{sha}.pack")).exists(),
            "nothing is copied before every pair and the tip check out"
        );
        let squatted = target.join(format!("pack-{sha}.idx"));
        std::fs::write(&squatted, b"junk").expect("squat");
        let error = publish(staged.clone()).await.expect_err("different bytes");
        assert!(error.contains("different content"), "{error}");
        std::fs::remove_file(&squatted).expect("rm");
        let victim = fx.root.join("victim");
        std::fs::write(&victim, b"victim").expect("victim");
        for ext in ["pack", "idx"] {
            std::os::unix::fs::symlink(&victim, target.join(format!("tmp_akort_pack-{sha}.{ext}")))
                .expect("plant");
        }
        publish(staged.clone()).await.expect("publish");
        assert_eq!(
            std::fs::read(&victim).expect("victim"),
            b"victim",
            "temp names are unique"
        );
        for ext in ["pack", "idx"] {
            let name = format!("pack-{sha}.{ext}");
            assert_eq!(
                sha256_file(&target.join(&name)).expect("dest"),
                sha256_file(&source.join(&name)).expect("src")
            );
        }
        host_git(&fx.src, &["cat-file", "-e", &tip]);
        assert!(
            fx.ledger.rows.lock().last().and_then(|row| row.3).is_some(),
            "published_at committed last"
        );
        let mut forged = staged.clone();
        forged.key.attempt_id = "o-forged".into();
        let error = publish(forged)
            .await
            .expect_err("published_at must be durable");
        assert!(error.contains("not staged"), "{error}");
    }

    /// Writes `base..main` as a hand-built non-thin v2 bundle, optionally packing one extra blob.
    fn crafted(fx: &Fixture, attempt: &str, extra: Option<&[u8]>) -> QuarantineRequest {
        let request = fx.bundle(attempt, &[(attempt, attempt.as_bytes())], &[], IN_REF);
        let tip = host_git(&fx.src, &["rev-parse", "HEAD"]);
        let mut objects = host_git(
            &fx.src,
            &[
                "rev-list",
                "--objects",
                "--no-object-names",
                &tip,
                "--not",
                &fx.base,
            ],
        );
        if let Some(extra) = extra {
            let path = fx.root.join(format!("{attempt}.extra"));
            std::fs::write(&path, extra).expect("extra");
            objects.push('\n');
            objects.push_str(&host_git(
                &fx.src,
                &["hash-object", "-w", path.to_str().expect("utf8")],
            ));
        }
        let mut packer = Command::new("git")
            .arg("-C")
            .arg(&fx.src)
            .args(["pack-objects", "--stdout", "--quiet"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("pack-objects");
        packer
            .stdin
            .take()
            .expect("stdin")
            .write_all(format!("{objects}\n").as_bytes())
            .expect("objects");
        let packed = packer.wait_with_output().expect("pack");
        assert!(packed.status.success());
        let mut bytes =
            format!("# v2 git bundle\n-{} base\n{tip} {IN_REF}\n\n", fx.base).into_bytes();
        bytes.extend(packed.stdout);
        std::fs::write(&request.bundle, bytes).expect("bundle");
        request
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn preflight_caps_the_pack_before_unbundle_writes_anything() {
        let fx = Fixture::new();
        let request = fx.bundle("p1", &[("p/1", b"1"), ("p/2", b"2")], &[], IN_REF);
        let rw = request.attempt_dir.join("rw");
        let defaults = QuarantineLimits::default();
        let header =
            preflight_bundle(&request.bundle, &rw, IN_REF, &defaults).expect("honest bundle");
        assert!(header.objects >= 4, "{header:?}");
        for (limits, needle) in [
            (
                QuarantineLimits {
                    max_pack_bytes: 32,
                    ..defaults
                },
                "byte cap",
            ),
            (
                QuarantineLimits {
                    max_objects: 1,
                    ..defaults
                },
                "declares",
            ),
        ] {
            let mut quarantine = fx.quarantine.clone();
            quarantine.limits = limits;
            let error = quarantine.verify(&request).await.expect_err(needle);
            assert!(error.to_string().contains(needle), "{error}");
            let packed = std::fs::read_dir(rw.join("q.git/objects/pack"))
                .expect("pack dir")
                .count();
            assert_eq!(packed, 0, "{needle}: unbundle ran before the preflight");
        }
        let bytes = std::fs::read(&request.bundle).expect("bundle");
        let split = bytes
            .windows(2)
            .position(|pair| pair == b"\n\n")
            .expect("end")
            + 2;
        let (head, pack) = bytes.split_at(split);
        let body = &head[head.iter().position(|b| *b == b'\n').expect("sig") + 1..];
        let tip = &header.tip;
        let mut count_bomb = head.to_vec();
        count_bomb.extend(b"PACK\0\0\0\x02\xff\xff\xff\xff");
        count_bomb.extend([0u8; 20]);
        let cases: Vec<(&str, Vec<u8>)> = vec![
            (
                "v3 filter",
                [
                    b"# v3 git bundle\n@filter=blob:none\n".as_slice(),
                    body,
                    pack,
                ]
                .concat(),
            ),
            (
                "second ref",
                [
                    &head[..split - 1],
                    format!("{tip} refs/heads/x\n\n").as_bytes(),
                    pack,
                ]
                .concat(),
            ),
            (
                "unterminated header",
                [b"# v2 git bundle\n".as_slice(), &[b'-'; 70 * 1024]].concat(),
            ),
            ("not a pack", [head, &[b'J'; 64]].concat()),
            ("count bomb", count_bomb),
        ];
        for (name, crafted) in cases {
            std::fs::write(&request.bundle, crafted).expect("write");
            let error = preflight_bundle(&request.bundle, &rw, IN_REF, &defaults).expect_err(name);
            assert!(
                matches!(error, DaemonError::QuarantineRejected(_)),
                "{name}: {error}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn packed_objects_outside_the_closure_are_rejected() {
        let fx = Fixture::new();
        let honest = crafted(&fx, "s0", None);
        fx.quarantine
            .quarantine(&honest, &TEST_PIN)
            .await
            .expect("a closure-exact hand-built bundle stages");
        let before = fx.mirror_snapshot();
        let smuggled = crafted(&fx, "s1", Some(b"smuggled payload\n"));
        let error = fx
            .quarantine
            .quarantine(&smuggled, &TEST_PIN)
            .await
            .expect_err("surplus");
        assert!(error.to_string().contains("bundle packs"), "{error}");
        assert_eq!(fx.mirror_snapshot(), before);
    }

    fn host_raw(repo: &Path, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}");
        out.stdout
    }

    fn zlib_stored(data: &[u8]) -> Vec<u8> {
        let len = u16::try_from(data.len()).expect("one stored block");
        let mut out = vec![0x78, 0x01, 0x01];
        out.extend(len.to_le_bytes());
        out.extend((!len).to_le_bytes());
        out.extend(data);
        let (mut a, mut b) = (1u32, 0u32);
        for byte in data {
            a = (a + u32::from(*byte)) % 65521;
            b = (b + a) % 65521;
        }
        out.extend(((b << 16) | a).to_be_bytes());
        out
    }

    fn leb128(mut value: usize, out: &mut Vec<u8>) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    fn pack_entry(kind: u8, size: usize, out: &mut Vec<u8>) {
        let mut byte = (kind << 4) | (size & 15) as u8;
        let mut rest = size >> 4;
        while rest > 0 {
            out.push(byte | 0x80);
            byte = (rest & 0x7f) as u8;
            rest >>= 7;
        }
        out.push(byte);
    }

    /// Thin bundle by hand: the mirror holds `x` (on a side ref, outside the prerequisite closure); the
    /// commit adds `y.txt = x + "more\n"`, sent as a REF_DELTA against `x`, so `--fix-thin` appends `x`.
    /// `x_in_tree` also adds `x.txt` to the commit (making `x` a closure member the sender omits) and
    /// `smuggle` packs that extra object in its place.
    fn thin(
        fx: &Fixture,
        attempt: &str,
        x: &[u8],
        x_in_tree: bool,
        smuggle: Option<&str>,
    ) -> QuarantineRequest {
        host_git(&fx.src, &["checkout", "-q", "-B", "main", &fx.base]);
        host_git(&fx.src, &["clean", "-q", "-fdx"]);
        std::fs::write(fx.src.join("x.txt"), x).expect("x");
        host_git(&fx.src, &["add", "-A"]);
        host_git(&fx.src, &["commit", "-q", "-m", "side"]);
        host_git(
            &fx.src,
            &[
                "push",
                "-q",
                fx.mirror.to_str().expect("utf8"),
                &format!("HEAD:refs/heads/side-{attempt}"),
            ],
        );
        let x_oid = host_git(&fx.src, &["rev-parse", "HEAD:x.txt"]);
        host_git(&fx.src, &["checkout", "-q", "-B", "main", &fx.base]);
        if x_in_tree {
            std::fs::write(fx.src.join("x.txt"), x).expect("x");
        }
        let y = [x, b"more\n"].concat();
        std::fs::write(fx.src.join("y.txt"), &y).expect("y");
        host_git(&fx.src, &["add", "-A"]);
        host_git(&fx.src, &["commit", "-q", "-m", attempt]);
        let tip = host_git(&fx.src, &["rev-parse", "HEAD"]);
        let tree = host_git(&fx.src, &["rev-parse", "HEAD^{tree}"]);
        let mut delta = Vec::new();
        leb128(x.len(), &mut delta);
        leb128(y.len(), &mut delta);
        let mut copy = vec![0x80u8];
        for (byte, flag) in (x.len() as u32)
            .to_le_bytes()
            .iter()
            .zip([0x10, 0x20, 0x40])
        {
            if *byte != 0 {
                copy[0] |= flag;
                copy.push(*byte);
            }
        }
        delta.extend(copy);
        delta.push(5);
        delta.extend(b"more\n");
        let mut entries = Vec::new();
        let mut count = 0u32;
        for (kind, oid) in [(1u8, tip.as_str()), (2, tree.as_str())] {
            let raw = host_raw(
                &fx.src,
                &["cat-file", if kind == 1 { "commit" } else { "tree" }, oid],
            );
            pack_entry(kind, raw.len(), &mut entries);
            entries.extend(zlib_stored(&raw));
            count += 1;
        }
        pack_entry(7, delta.len(), &mut entries);
        entries.extend(parse_oid(&x_oid).expect("oid"));
        entries.extend(zlib_stored(&delta));
        count += 1;
        if let Some(extra) = smuggle {
            let kind = host_git(&fx.src, &["cat-file", "-t", extra]);
            let raw = host_raw(&fx.src, &["cat-file", &kind, extra]);
            let code = match kind.as_str() {
                "commit" => 1,
                "tree" => 2,
                _ => 3,
            };
            pack_entry(code, raw.len(), &mut entries);
            entries.extend(zlib_stored(&raw));
            count += 1;
        }
        let mut pack = b"PACK\0\0\0\x02".to_vec();
        pack.extend(count.to_be_bytes());
        pack.extend(entries);
        let mut hasher = Sha1::default();
        hasher.update(&pack);
        pack.extend(hasher.finalize());
        let attempt_dir = fx.root.join("data/q").join(attempt);
        std::fs::create_dir_all(attempt_dir.join("rw")).expect("rw");
        let bundle = attempt_dir.join("rw/in.bundle");
        let mut bytes =
            format!("# v2 git bundle\n-{} base\n{tip} {IN_REF}\n\n", fx.base).into_bytes();
        bytes.extend(pack);
        std::fs::write(&bundle, bytes).expect("bundle");
        QuarantineRequest {
            key: AttemptKey {
                dispatch_id: "d1".into(),
                attempt_id: attempt.into(),
                direction: QuarantineDirection::PeerReceive,
            },
            binding: test_binding("d1"),
            attempt_dir,
            bundle,
            mirror: fx.mirror.clone(),
            mirror_alternates: Vec::new(),
            advertised_ref: IN_REF.into(),
            expected_prerequisites: vec![fx.base.clone()],
            expected_tip: Some(tip),
            ro_dir: fx.root.join("data/ro"),
        }
    }

    fn x_body(len: usize) -> Vec<u8> {
        (0..len as u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect()
    }

    #[test]
    fn sha1_matches_known_vectors() {
        let digest = |data: &[u8]| {
            let mut hasher = Sha1::default();
            hasher.update(data);
            hex::encode(hasher.finalize())
        };
        assert_eq!(digest(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(digest(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        let mut split = Sha1::default();
        let million = vec![b'a'; 1_000_000];
        for chunk in million.chunks(997) {
            split.update(chunk);
        }
        assert_eq!(
            hex::encode(split.finalize()),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );
    }

    /// P1-1: the thin-base probe reads the mirror from a private repo; op A never reseals the mirror.
    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn thin_bundle_verify_never_writes_the_mirror() {
        let fx = Fixture::new();
        let request = thin(&fx, "h1", &x_body(200), false, None);
        let before = fx.mirror_snapshot();
        fx.quarantine.verify(&request).await.expect("thin verify");
        let probe = request.attempt_dir.join("rw/probe.git");
        assert!(probe.is_dir(), "the appended base went through the probe");
        assert_eq!(fx.mirror_snapshot(), before, "op A wrote the mirror");
        let staged = fx
            .quarantine
            .quarantine(&thin(&fx, "h2", &x_body(201), false, None), &TEST_PIN)
            .await
            .expect("an honest thin bundle stages");
        assert_eq!(staged.state, QuarantineState::Staged);
    }

    /// P1-2: an object the mirror already holds, packed in place of an omitted closure member whose
    /// base `--fix-thin` appends, keeps the count right but sits at a sent offset outside the closure.
    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn sent_entries_are_classified_by_offset_not_mirror_membership() {
        let fx = Fixture::new();
        let base_blob = host_git(&fx.src, &["rev-parse", &format!("{}:a.txt", fx.base)]);
        let request = thin(&fx, "m1", &x_body(200), true, Some(&base_blob));
        let before = fx.mirror_snapshot();
        let error = fx.quarantine.verify(&request).await.expect_err("smuggled");
        assert!(
            error.to_string().contains("is not in the closure"),
            "{error}"
        );
        assert_eq!(fx.mirror_snapshot(), before);
    }

    /// P1-2: `--fix-thin` growth is capped by `unbundle`'s rlimit, set from the preflight before it runs.
    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn thin_base_expansion_is_bounded_before_unbundle() {
        let mut fx = Fixture::new();
        let request = thin(&fx, "e1", &x_body(60_000), false, None);
        fx.quarantine.limits = QuarantineLimits {
            max_expanded_bytes: 4096,
            ..QuarantineLimits::default()
        };
        let header = preflight_bundle(
            &request.bundle,
            &request.attempt_dir.join("rw"),
            IN_REF,
            &fx.quarantine.limits,
        )
        .expect("preflight");
        assert!(header.unbundle_fsize < 60_000, "{header:?}");
        let error = fx.quarantine.verify(&request).await.expect_err("bounded");
        assert!(error.to_string().contains("unbundle"), "{error}");
        for entry in
            std::fs::read_dir(request.attempt_dir.join("rw/q.git/objects/pack")).expect("pack dir")
        {
            let len = entry.expect("entry").metadata().expect("meta").len();
            assert!(len <= header.unbundle_fsize, "{len} written past the bound");
        }
    }

    /// P1-4: the durable row is checked before the ref exists, so a wrong tip leaves nothing behind.
    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn stale_wrong_tip_retry_leaves_no_ref_and_recovery_still_stages() {
        let fx = Fixture::new();
        fx.quarantine
            .runtime
            .failpoints()
            .crash(Point::QuarantineAfterImport);
        let request = fx.bundle("w1", &[("w", b"w")], &[], IN_REF);
        fx.quarantine
            .quarantine(&request, &TEST_PIN)
            .await
            .expect_err("crash");
        let tip = fx
            .ledger
            .rows
            .lock()
            .last()
            .and_then(|row| row.2.clone())
            .expect("tip");
        let error = fx
            .quarantine
            .reference(&request, &fx.base, &TEST_PIN)
            .await
            .expect_err("wrong tip");
        assert!(
            error.to_string().contains("is not imported_unreferenced"),
            "{error}"
        );
        assert_eq!(
            fx.staging_ref_in_mirror(&request),
            None,
            "stale retry created the ref"
        );
        assert_eq!(
            fx.ledger.last_state(),
            QuarantineState::ImportedUnreferenced
        );
        let staged = fx
            .quarantine
            .reference(&request, &tip, &TEST_PIN)
            .await
            .expect("the valid recovery still stages");
        assert_eq!(staged.state, QuarantineState::Staged);
        assert_eq!(fx.staging_ref_in_mirror(&request), Some(tip));
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn tree_walk_caps_entries_and_path_bytes() {
        let mut fx = Fixture::new();
        let before = fx.mirror_snapshot();
        for (attempt, limits, needle) in [
            (
                "t1",
                QuarantineLimits {
                    max_tree_entries: 2,
                    ..QuarantineLimits::default()
                },
                "entries",
            ),
            (
                "t2",
                QuarantineLimits {
                    max_tree_path_bytes: 8,
                    ..QuarantineLimits::default()
                },
                "tree paths exceed",
            ),
        ] {
            fx.quarantine.limits = limits;
            let request = fx.bundle(attempt, &[("t/one", b"1"), ("t/two", b"2")], &[], IN_REF);
            let error = fx
                .quarantine
                .quarantine(&request, &TEST_PIN)
                .await
                .expect_err(needle);
            assert!(error.to_string().contains(needle), "{error}");
        }
        assert_eq!(fx.mirror_snapshot(), before);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn symlinks_resolve_through_the_tree_with_a_hop_limit() {
        let fx = Fixture::new();
        let before = fx.mirror_snapshot();
        type Links<'a> = &'a [(&'a str, &'a str)];
        let cases: [(&str, Links, &str); 3] = [
            ("y1", &[("a/up", ".."), ("a/esc", "up/../..")], "escapes"),
            ("y2", &[("l1", "l2"), ("l2", "l1")], "hops"),
            ("y3", &[("g", "."), ("h", "g/.GIT/config")], ".git"),
        ];
        for (attempt, links, needle) in cases {
            let request = fx.bundle(attempt, &[("a/f", b"f")], links, IN_REF);
            let error = fx
                .quarantine
                .quarantine(&request, &TEST_PIN)
                .await
                .expect_err(needle);
            assert!(error.to_string().contains(needle), "{attempt}: {error}");
        }
        assert_eq!(fx.mirror_snapshot(), before);
        let chain = fx.bundle(
            "y4",
            &[("c/f", b"f")],
            &[("c/l1", "../l2"), ("l2", "a.txt")],
            IN_REF,
        );
        fx.quarantine
            .quarantine(&chain, &TEST_PIN)
            .await
            .expect("an in-tree chain stages");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn staging_retry_takes_the_mirror_lock_and_is_conditional() {
        let fx = Fixture::new();
        fx.quarantine
            .runtime
            .failpoints()
            .crash(Point::QuarantineAfterImport);
        let request = fx.bundle("k1", &[("k", b"k")], &[], IN_REF);
        fx.quarantine
            .quarantine(&request, &TEST_PIN)
            .await
            .expect_err("crash");
        let tip = fx
            .ledger
            .rows
            .lock()
            .last()
            .and_then(|row| row.2.clone())
            .expect("tip");
        let held = MirrorLock::acquire(&fx.mirror).await.expect("lock");
        let (quarantine, retry_request, retry_tip) =
            (fx.quarantine.clone(), request.clone(), tip.clone());
        let mut retry = tokio::spawn(async move {
            quarantine
                .reference(&retry_request, &retry_tip, &TEST_PIN)
                .await
        });
        let blocked = tokio::time::timeout(std::time::Duration::from_millis(500), &mut retry).await;
        assert!(
            blocked.is_err(),
            "the retry ran while the mirror lock was held"
        );
        let staging = Command::new("git")
            .arg("--git-dir")
            .arg(&fx.mirror)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &request.key.staging_ref(),
            ])
            .status()
            .expect("git");
        assert!(
            !staging.success(),
            "staging ref created under someone else's lock"
        );
        drop(held);
        let staged = retry
            .await
            .expect("join")
            .expect("staged after the lock frees");
        assert_eq!(staged.state, QuarantineState::Staged);
        let again = fx
            .quarantine
            .reference(&request, &tip, &TEST_PIN)
            .await
            .expect_err("already staged");
        assert!(
            again.to_string().contains("is not imported_unreferenced"),
            "{again}"
        );
    }

    #[tokio::test]
    async fn daemon_ledger_transitions_are_conditional_and_publish_is_durable() {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akl-{}", &id[id.len() - 8..]));
        std::fs::create_dir_all(root.join("state")).expect("state");
        let daemon = AkortDaemon::open(DaemonConfig::new(root.join("state"))).expect("daemon");
        let ledger: &dyn AttemptLedger = &*daemon;
        let key = AttemptKey {
            dispatch_id: "d1".into(),
            attempt_id: "a1".into(),
            direction: QuarantineDirection::OriginReturn,
        };
        let (tip, other) = (&*"a".repeat(40), &*"b".repeat(40));
        use QuarantineState::*;
        let binding = test_binding("d1");
        let step = |from, to, tip| ledger.transition(&key, from, to, tip);
        assert!(ledger.begin(&key, &binding).await.expect("insert"));
        assert!(!ledger.begin(&key, &binding).await.expect("insert-only"));
        step(Verified, Staged, None)
            .await
            .expect_err("only mark_staged enters staged");
        assert!(step(Receiving, Verified, Some(tip)).await.expect("verify"));
        assert!(
            !step(Verified, ImportedUnreferenced, Some(other))
                .await
                .expect("tip"),
            "the tip is immutable once recorded"
        );
        ledger
            .mark_published(&key, tip, 1)
            .await
            .expect_err("not staged yet");
        assert!(
            step(Verified, ImportedUnreferenced, Some(tip))
                .await
                .expect("import")
        );
        assert!(
            ledger
                .mark_staged(&key, tip, &TEST_PIN)
                .await
                .expect("stage")
        );
        assert!(
            !step(ImportedUnreferenced, Failed, Some(tip))
                .await
                .expect("stale")
        );
        ledger
            .mark_published(&key, other, 7)
            .await
            .expect_err("publication is bound to the staged tip");
        ledger
            .mark_published(&key, tip, 7)
            .await
            .expect("published");
        let unknown = AttemptKey {
            attempt_id: "nope".into(),
            ..key.clone()
        };
        ledger
            .mark_published(&unknown, tip, 7)
            .await
            .expect_err("no row");
        drop(daemon);
        let _ = std::fs::remove_dir_all(&root);
    }

    async fn pin_origin(daemon: &AkortDaemon, env: &str) {
        let pin = crate::mesh::PeerPin {
            env_id: env.into(),
            ed25519_pub: [1; 32],
            noise_x25519_pub: [1; 32],
            sealing_x25519_pub: [1; 32],
            revoked: false,
        };
        daemon
            .host(move |tx| crate::mesh::pin_peer(tx, &pin, 1))
            .await
            .expect("host")
            .expect("pin");
    }

    async fn pin(
        daemon: &AkortDaemon,
        key: &AttemptKey,
        binding: &AttemptBinding,
        wnow: i64,
    ) -> bool {
        let (key, binding) = (key.clone(), binding.clone());
        daemon
            .host(move |tx| {
                pin_staged_attempt(tx.sql(), &key, &binding, wnow)
                    .map_err(|_| issue(akort_proto::v1::IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("pin tx")
    }

    #[tokio::test]
    async fn a_peer_attempt_stages_only_under_a_live_pin_and_records_its_packs_and_gc_clock() {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akp-{}", &id[id.len() - 8..]));
        std::fs::create_dir_all(root.join("state")).expect("state");
        let daemon = AkortDaemon::open(DaemonConfig::new(root.join("state"))).expect("daemon");
        let ledger: &dyn AttemptLedger = &*daemon;
        let key = |attempt: &str| AttemptKey {
            dispatch_id: "d1".into(),
            attempt_id: attempt.into(),
            direction: QuarantineDirection::PeerReceive,
        };
        let (a1, a2) = (key("a1"), key("a2"));
        let binding = test_binding("d1");
        let tip = &*"a".repeat(40);
        let packs = vec![format!("pack-{}", "c".repeat(40))];
        use QuarantineState::*;
        for k in [&a1, &a2] {
            assert!(ledger.begin(k, &binding).await.expect("begin"));
            assert!(
                ledger
                    .transition(k, Receiving, Verified, Some(tip))
                    .await
                    .expect("verify")
            );
            assert!(ledger.imported(k, tip, &packs).await.expect("imported"));
        }
        assert!(!ledger.imported(&a1, tip, &packs).await.expect("once"));
        assert_eq!(ledger.packs(&a1).await.expect("packs"), Some(packs.clone()));
        assert!(
            !ledger
                .mark_staged(&a1, tip, &TEST_PIN)
                .await
                .expect("stage"),
            "an unpinned origin cannot stage"
        );
        pin_origin(&daemon, "env-origin").await;
        assert!(
            !ledger.mark_staged(&a1, tip, &[2; 32]).await.expect("stage"),
            "a key other than the live pin cannot stage"
        );
        assert!(
            ledger
                .mark_staged(&a1, tip, &TEST_PIN)
                .await
                .expect("stage")
        );
        let (staged_at, due): (i64, i64) = daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT staged_at_ms, gc_due_at_ms FROM quarantine_attempts WHERE attempt_id = 'a1'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .await
            .expect("row");
        assert_eq!(due - staged_at, ttl_ms());
        let mut stale = binding.clone();
        stale.dispatch_fence += 1;
        assert!(
            !pin(&daemon, &a1, &stale, staged_at + 1).await,
            "the exact tuple only"
        );
        assert!(
            !pin(&daemon, &a1, &binding, staged_at + ttl_ms()).await,
            "past the TTL"
        );
        assert!(pin(&daemon, &a1, &binding, staged_at + 1).await);
        assert!(
            pin(&daemon, &a1, &binding, staged_at + 2 * ttl_ms()).await,
            "a replay stays pinned"
        );
        daemon
            .host(|tx| crate::mesh::revoke_peer_pin(tx, "env-origin"))
            .await
            .expect("host")
            .expect("revoke");
        assert!(
            !ledger
                .mark_staged(&a2, tip, &TEST_PIN)
                .await
                .expect("stage"),
            "a revoked origin cannot stage"
        );
        drop(daemon);
        let _ = std::fs::remove_dir_all(&root);
    }

    impl Fixture {
        fn objects(&self) -> PathBuf {
            self.src.join(".git/objects")
        }

        fn ro(&self) -> PathBuf {
            self.root.join("data/ro")
        }

        fn probe_dir(&self) -> PathBuf {
            self.root.join("data/probe")
        }

        /// Bundles `ref_name ^negative` into a fresh attempt dir.
        fn bundle_into(&self, attempt: &str, ref_name: &str, negative: &str) -> (PathBuf, PathBuf) {
            let attempt_dir = self.root.join("data/q").join(attempt);
            let rw = attempt_dir.join("rw");
            std::fs::create_dir_all(&rw).expect("rw");
            let bundle = rw.join("in.bundle");
            host_git(
                &self.src,
                &[
                    "bundle",
                    "create",
                    "-q",
                    bundle.to_str().expect("utf8"),
                    ref_name,
                    &format!("^{negative}"),
                ],
            );
            (attempt_dir, bundle)
        }

        /// Resets the user repo to base and prunes everything else, so only `base` stays reachable or stored.
        fn forget_all_but_base(&self) {
            host_git(&self.src, &["checkout", "-q", "-B", "main", &self.base]);
            let refs = host_git(
                &self.src,
                &["for-each-ref", "--format=%(refname)", "refs/akort"],
            );
            for name in refs.lines() {
                host_git(&self.src, &["update-ref", "-d", name]);
            }
            host_git(&self.src, &["reflog", "expire", "--expire=now", "--all"]);
            host_git(&self.src, &["gc", "-q", "--prune=now"]);
        }

        fn has(&self, sha: &str) -> bool {
            Command::new("git")
                .arg("-C")
                .arg(&self.src)
                .args(["cat-file", "-e", sha])
                .status()
                .expect("git")
                .success()
        }

        fn imp(&self) -> PathBuf {
            let imp = self.root.join("data/imp.git");
            std::fs::create_dir_all(&imp).expect("imp");
            ContainedGit::private(&self.quarantine.sandbox, &imp, &imp, &self.ro())
                .with_alternates([self.objects()])
                .init()
                .expect("init imp");
            imp
        }

        fn origin_return(
            &self,
            attempt: &str,
            bundle: (PathBuf, PathBuf),
            imp: &Path,
        ) -> QuarantineRequest {
            QuarantineRequest {
                key: AttemptKey {
                    dispatch_id: "d1".into(),
                    attempt_id: attempt.into(),
                    direction: QuarantineDirection::OriginReturn,
                },
                binding: test_binding("d1"),
                attempt_dir: bundle.0,
                bundle: bundle.1,
                mirror: imp.to_path_buf(),
                mirror_alternates: Vec::new(),
                advertised_ref: OUT_REF.into(),
                expected_prerequisites: Vec::new(),
                expected_tip: None,
                ro_dir: self.ro(),
            }
        }

        /// The origin's WIP commit on base, kept only in a separate `wip.git` (the retained WIP store).
        fn wip_store(&self) -> (String, PathBuf) {
            host_git(&self.src, &["checkout", "-q", "-B", "main", &self.base]);
            std::fs::write(self.src.join("wip.txt"), "uncommitted\n").expect("wip");
            host_git(&self.src, &["add", "-A"]);
            host_git(&self.src, &["commit", "-q", "-m", "wip"]);
            let wip = host_git(&self.src, &["rev-parse", "HEAD"]);
            let store = self.root.join("data/wip.git");
            let init = Command::new("git")
                .args(["init", "-q", "--bare"])
                .arg(&store)
                .status();
            assert!(init.expect("git").success());
            host_git(
                &self.src,
                &[
                    "push",
                    "-q",
                    store.to_str().expect("utf8"),
                    &format!("{wip}:{IN_REF}"),
                ],
            );
            (wip, store)
        }

        fn commit_on(&self, parent: &str, file: &str) -> String {
            host_git(&self.src, &["checkout", "-q", "-B", "main", parent]);
            std::fs::write(self.src.join(file), format!("{file}\n")).expect("write");
            host_git(&self.src, &["add", "-A"]);
            host_git(&self.src, &["commit", "-q", "-m", file]);
            let sha = host_git(&self.src, &["rev-parse", "HEAD"]);
            host_git(&self.src, &["update-ref", OUT_REF, &sha]);
            sha
        }
    }

    const OUT_REF: &str = "refs/akort/dispatch/d1/out";

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn import_closure_publishes_a_return_built_on_fresh_wip() {
        let fx = Fixture::new();
        let (wip, store) = fx.wip_store();
        let peer = fx.commit_on(&wip, "peer.txt");
        let first = fx.bundle_into("r1", OUT_REF, &wip);
        let second = fx.bundle_into("r2", OUT_REF, &wip);
        fx.forget_all_but_base();
        assert!(
            !fx.has(&wip) && !fx.has(&peer),
            "the WIP commit lives only in the WIP store"
        );
        let imp = fx.imp();
        let returned = |attempt, bundle| QuarantineRequest {
            mirror_alternates: vec![fx.objects(), store.join("objects")],
            expected_prerequisites: vec![wip.clone()],
            expected_tip: Some(peer.clone()),
            ..fx.origin_return(attempt, bundle, &imp)
        };
        let (probe, ro, objects) = (fx.probe_dir(), fx.ro(), fx.objects());
        let closure = || {
            fx.quarantine
                .verify_destination_closure(&probe, &ro, &objects, &peer)
        };

        // The old import scope (`tip --not <wip>`) publishes a closure that lacks the WIP commit.
        let narrow = fx
            .quarantine
            .quarantine(&returned("r1", first), &TEST_PIN)
            .await
            .expect("staged");
        fx.quarantine
            .publish_return(&narrow, &imp, &fx.objects())
            .await
            .expect("publish");
        match closure().await.expect("proof") {
            Closure::Missing { sample, .. } => assert!(sample.contains(&wip), "{sample:?}"),
            Closure::Verified => panic!("the WIP commit is not in the user repo"),
        }

        let staged = fx
            .quarantine
            .import_closure(
                &returned("r2", second),
                std::slice::from_ref(&fx.base),
                &TEST_PIN,
            )
            .await
            .expect("staged");
        assert_eq!(staged.packs.len(), 1);
        fx.quarantine
            .publish_return(&staged, &imp, &fx.objects())
            .await
            .expect("publish");
        assert_eq!(closure().await.expect("proof"), Closure::Verified);
        assert_eq!(
            host_git(&fx.src, &["show", &format!("{peer}:wip.txt")]),
            "uncommitted"
        );
        assert_eq!(host_git(&fx.src, &["rev-parse", &format!("{peer}^")]), wip);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn import_closure_rejects_a_return_that_does_not_descend_from_the_wip_commit() {
        let fx = Fixture::new();
        let (wip, store) = fx.wip_store();
        let stray = fx.commit_on(&fx.base, "stray.txt");
        let bundle = fx.bundle_into("r1", OUT_REF, &fx.base);
        fx.forget_all_but_base();
        let imp = fx.imp();
        let packs_before = pack_pairs(&imp.join("objects/pack")).expect("pairs");
        let request = QuarantineRequest {
            mirror_alternates: vec![fx.objects(), store.join("objects")],
            expected_prerequisites: vec![wip.clone()],
            expected_tip: Some(stray),
            ..fx.origin_return("r1", bundle, &imp)
        };
        let error = fx
            .quarantine
            .import_closure(&request, std::slice::from_ref(&fx.base), &TEST_PIN)
            .await
            .expect_err("not on the WIP commit");
        assert!(error.to_string().contains("is not an ancestor"), "{error}");
        assert_eq!(
            pack_pairs(&imp.join("objects/pack")).expect("pairs"),
            packs_before
        );
        assert_eq!(fx.ledger.last_state(), QuarantineState::Failed);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn publish_copies_only_the_claimed_attempts_packs() {
        let fx = Fixture::new();
        let mine = fx.commit_on(&fx.base, "mine.txt");
        let mine_bundle = fx.bundle_into("r1", OUT_REF, &fx.base);
        let theirs = fx.commit_on(&fx.base, "theirs.txt");
        let their_bundle = fx.bundle_into("r2", OUT_REF, &fx.base);
        fx.forget_all_but_base();
        let imp = fx.imp();
        let returned = |attempt, bundle, tip: &String| QuarantineRequest {
            mirror_alternates: vec![fx.objects()],
            expected_prerequisites: vec![fx.base.clone()],
            expected_tip: Some(tip.clone()),
            ..fx.origin_return(attempt, bundle, &imp)
        };
        let staged = fx
            .quarantine
            .quarantine(&returned("r1", mine_bundle, &mine), &TEST_PIN)
            .await
            .expect("mine");
        let other = fx
            .quarantine
            .quarantine(&returned("r2", their_bundle, &theirs), &TEST_PIN)
            .await
            .expect("theirs");
        assert_ne!(staged.packs, other.packs);
        fx.quarantine
            .publish_return(&staged, &imp, &fx.objects())
            .await
            .expect("publish");
        let published = pack_pairs(&fx.objects().join("pack")).expect("pairs");
        for name in &staged.packs {
            assert!(
                published.iter().any(|sha| format!("pack-{sha}") == *name),
                "{name}"
            );
        }
        for name in &other.packs {
            assert!(
                !published.iter().any(|sha| format!("pack-{sha}") == *name),
                "{name} leaked"
            );
        }
        assert!(fx.has(&mine) && !fx.has(&theirs));
    }

    fn drop_loose(repo: &Path, sha: &str) {
        let path = repo.join(".git/objects").join(&sha[..2]).join(&sha[2..]);
        std::fs::remove_file(&path).expect("loose object");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn closure_proof_catches_a_missing_blob_behind_an_existing_ref() {
        let fx = Fixture::new();
        let held = fx.commit_on(&fx.base, "lost.txt");
        let blob = host_git(&fx.src, &["rev-parse", &format!("{held}:lost.txt")]);
        drop_loose(&fx.src, &blob);
        let candidate = host_git(
            &fx.src,
            &[
                "commit-tree",
                &format!("{held}^{{tree}}"),
                "-p",
                &held,
                "-m",
                "next",
            ],
        );
        let assumed = Command::new("git")
            .arg("-C")
            .arg(&fx.src)
            .args([
                "rev-list",
                "--objects",
                "--missing=print",
                &candidate,
                "--not",
                "--all",
            ])
            .output()
            .expect("git");
        assert!(
            !String::from_utf8_lossy(&assumed.stdout).contains('?'),
            "trusting existing refs hides the hole"
        );
        let verdict = fx
            .quarantine
            .verify_destination_closure(&fx.probe_dir(), &fx.ro(), &fx.objects(), &candidate)
            .await
            .expect("proof");
        let Closure::Missing { sample, .. } = &verdict else {
            panic!("{verdict:?}");
        };
        assert!(sample.contains(&blob), "{sample:?}");
        assert!(verdict.failure_reason().expect("reason").contains(&blob));
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn closure_proof_catches_a_missing_parent_in_a_shallow_destination() {
        let fx = Fixture::new();
        fx.commit_on(&fx.base, "second.txt");
        let shallow = fx.root.join("data/shallow");
        let cloned = Command::new("git")
            .args([
                "-c",
                "protocol.file.allow=always",
                "clone",
                "-q",
                "--depth",
                "1",
            ])
            .arg(format!("file://{}", fx.src.display()))
            .arg(&shallow)
            .status()
            .expect("git");
        assert!(cloned.success());
        std::fs::write(shallow.join("x.txt"), "x\n").expect("write");
        host_git(&shallow, &["add", "-A"]);
        host_git(&shallow, &["commit", "-q", "-m", "x"]);
        let candidate = host_git(&shallow, &["rev-parse", "HEAD"]);
        let in_repo = Command::new("git")
            .arg("-C")
            .arg(&shallow)
            .args(["rev-list", "--objects", "--missing=print", &candidate])
            .output()
            .expect("git");
        assert!(in_repo.status.success());
        assert!(
            !String::from_utf8_lossy(&in_repo.stdout).contains('?'),
            "the shallow graft hides the missing parent in the user repo"
        );
        let verdict = fx
            .quarantine
            .verify_destination_closure(
                &fx.probe_dir(),
                &fx.ro(),
                &shallow.join(".git/objects"),
                &candidate,
            )
            .await
            .expect("proof");
        match verdict {
            Closure::Missing { sample, .. } => assert!(sample.contains(&fx.base), "{sample:?}"),
            Closure::Verified => panic!("the probe has no shallow graft"),
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn closure_infra_failure_is_pending_not_definitive() {
        let fx = Fixture::new();
        let stalled = Quarantine {
            limits: QuarantineLimits {
                git: GitLimits {
                    command_timeout: std::time::Duration::from_millis(1),
                    ..GitLimits::default()
                },
                ..QuarantineLimits::default()
            },
            ..fx.quarantine.clone()
        };
        let error = stalled
            .verify_destination_closure(&fx.probe_dir(), &fx.ro(), &fx.objects(), &fx.base)
            .await
            .expect_err("a timed-out walk is pending");
        assert!(error.to_string().contains("time limit"), "{error}");
        fx.quarantine
            .verify_destination_closure(
                &fx.probe_dir(),
                &fx.ro(),
                &fx.root.join("nowhere/objects"),
                &fx.base,
            )
            .await
            .expect_err("an unreadable store is pending");
        let absent = "e".repeat(40);
        assert!(
            matches!(
                fx.quarantine
                    .verify_destination_closure(&fx.probe_dir(), &fx.ro(), &fx.objects(), &absent)
                    .await
                    .expect("proof"),
                Closure::Missing { .. }
            ),
            "a candidate the destination lacks is a definitive `?` line, not an infra failure"
        );
        assert_eq!(
            fx.quarantine
                .verify_destination_closure(&fx.probe_dir(), &fx.ro(), &fx.objects(), &fx.base)
                .await
                .expect("proof"),
            Closure::Verified
        );
    }

    struct Recorder(tokio::sync::mpsc::UnboundedSender<crate::mesh::ProcIdentity>);

    impl lane_process::ProcLedger for Recorder {
        fn record<'a>(
            &'a self,
            identity: &'a crate::mesh::ProcIdentity,
        ) -> Io<'a, Result<(), DaemonError>> {
            let _ = self.0.send(identity.clone());
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn closure_diagnostics_are_bounded_and_the_walk_stops_at_the_first_missing() {
        let fx = Fixture::new();
        host_git(&fx.src, &["checkout", "-q", "-B", "main", &fx.base]);
        for i in 0..100 {
            std::fs::write(fx.src.join(format!("b{i}.txt")), format!("blob {i}\n")).expect("write");
        }
        host_git(&fx.src, &["add", "-A"]);
        host_git(&fx.src, &["commit", "-q", "-m", "many"]);
        let candidate = host_git(&fx.src, &["rev-parse", "HEAD"]);
        for i in 0..100 {
            drop_loose(
                &fx.src,
                &host_git(&fx.src, &["rev-parse", &format!("HEAD:b{i}.txt")]),
            );
        }
        let (tx, mut records) = tokio::sync::mpsc::unbounded_channel();
        let quarantine = Quarantine {
            sandbox: fx
                .quarantine
                .sandbox
                .clone()
                .with_ledger(Arc::new(Recorder(tx))),
            ..fx.quarantine.clone()
        };
        let verdict = quarantine
            .verify_destination_closure(&fx.probe_dir(), &fx.ro(), &fx.objects(), &candidate)
            .await
            .expect("proof");
        let Closure::Missing {
            sample,
            total_seen,
            truncated,
        } = &verdict
        else {
            panic!("{verdict:?}");
        };
        assert!(
            (1..=MAX_MISSING_SAMPLE).contains(&sample.len()),
            "{}",
            sample.len()
        );
        assert!(*truncated && *total_seen >= sample.len() as u64);
        let reason = verdict.failure_reason().expect("reason");
        assert!(reason.starts_with("destination_closure:") && reason.len() <= MAX_FAILURE_REASON);
        let mut exited = None;
        while let Ok(identity) = records.try_recv() {
            if identity.state == crate::mesh::ProcState::Exited {
                exited = Some(identity);
            }
        }
        let exited = exited.expect("the killed walk's exit proof is recorded before the verdict");
        assert!(exited.exited_at_ms.is_some());
        assert!(!exited.cgroup_path.exists(), "populated 0 and removed");
        let many = Closure::Missing {
            sample: vec!["f".repeat(40); 500],
            total_seen: 500,
            truncated: true,
        };
        assert!(many.failure_reason().expect("reason").len() <= MAX_FAILURE_REASON);
    }
}

#[cfg(test)]
mod positioned_read_tests {
    use super::read_exact_at;

    #[test]
    fn read_exact_at_reads_at_offset_and_preserves_cursor() {
        use std::io::{Read, Seek, SeekFrom};

        let path = std::env::temp_dir().join(format!("akort-reat-{}", uuid::Uuid::now_v7()));
        std::fs::write(&path, b"0123456789").expect("write");
        let mut file = std::fs::File::open(&path).expect("open");
        file.seek(SeekFrom::Start(3)).expect("seek");
        let mut buf = [0u8; 4];
        read_exact_at(&file, &mut buf, 5).expect("read");
        assert_eq!(&buf, b"5678");
        let mut tail = [0u8; 2];
        file.read_exact(&mut tail).expect("cursor preserved");
        assert_eq!(&tail, b"34");
        let saved_pos = file.stream_position().expect("position");
        let err = read_exact_at(&file, &mut buf, 8).expect_err("short read");
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        assert_eq!(file.stream_position().expect("position"), saved_pos);
        drop(file);
        let _ = std::fs::remove_file(path);
    }
}
