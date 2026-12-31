// SPDX-License-Identifier: AGPL-3.0-only
//! Blobs that get their final name as the last step of a transaction, claimed on disk until it has committed.

use std::io;
use std::path::Path;
use std::sync::Arc;

use super::store_dir::{StoreDir, open_existing_store_dir, open_store_dir};
use super::{TEMP_PREFIX, is_valid_sha256_hex, random_nonce, storable_digest};
use crate::storage::Tx;

#[cfg(test)]
mod tests;

const CLAIM_PREFIX: &str = ".claim-";
const STAGE_PREFIX: &str = ".stage-";

/// A blob without its final name. Dropping it deletes its data and its claim.
#[must_use]
#[derive(Debug)]
pub struct StagedBlob {
    // Dropped in this order, so data never lies there without its claim.
    data: StagedData,
    claim: Claim,
}

/// Off the writer: claims the digest and writes the data beside its final name, all of it synced.
pub fn stage_artifact_blob(state_dir: &Path, bytes: &[u8]) -> io::Result<StagedBlob> {
    let sha256 = storable_digest(state_dir, bytes)?;
    let store = Arc::new(open_store_dir(state_dir)?);
    let nonce = random_nonce()?;
    let claim_name = format!("{CLAIM_PREFIX}{nonce}-{sha256}");
    store.write_new(&claim_name, &[])?;
    let claim = Claim {
        store: Arc::clone(&store),
        name: claim_name,
        kept: false,
    };
    let data_name = format!("{STAGE_PREFIX}{nonce}-{sha256}");
    store.write_new(&data_name, bytes)?;
    let data = StagedData {
        store,
        name: data_name,
        sha256,
        given_away: false,
    };
    data.store.sync()?;
    Ok(StagedBlob { data, claim })
}

impl StagedBlob {
    pub fn sha256(&self) -> &str {
        &self.data.sha256
    }

    /// The last step of a transaction; after an error the caller must refuse, as the blob may lack its final name.
    pub fn publish(self, tx: &mut Tx) -> io::Result<()> {
        let Self { data, claim } = self;
        // Before the rename: from then on a final blob may exist that only the claim accounts for.
        tx.on_rollback(move || claim.keep());
        data.give_final_name()
    }
}

#[derive(Debug)]
struct StagedData {
    store: Arc<StoreDir>,
    name: String,
    sha256: String,
    given_away: bool,
}

impl StagedData {
    fn give_final_name(mut self) -> io::Result<()> {
        // Also when the rename fails: the claim stays then, and the next start clears both.
        self.given_away = true;
        self.store.rename(&self.name, &self.sha256)?;
        self.store.sync()
    }
}

impl Drop for StagedData {
    fn drop(&mut self) {
        if !self.given_away {
            self.store.discard(&self.name);
        }
    }
}

#[derive(Debug)]
struct Claim {
    store: Arc<StoreDir>,
    name: String,
    kept: bool,
}

impl Claim {
    fn keep(mut self) {
        self.kept = true;
        tracing::warn!(
            code = "design_blob_commit_failed",
            claim = %self.name,
            "a design blob was published but its transaction did not commit; the next start settles it"
        );
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if !self.kept {
            self.store.discard(&self.name);
        }
    }
}

/// What [`settle_claims`] found and did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ClaimReport {
    /// Claims whose blob a row names; the blob stays.
    pub confirmed: usize,
    /// Claims whose blob no row names; the blob is gone.
    pub reclaimed: usize,
    /// Unfinished data files that were deleted.
    pub leftovers: usize,
    /// Claims and files that could not be dealt with; the next start tries again.
    pub unsettled: usize,
}

/// At start, before anything can stage. `has_row`: an artifact row names this digest.
pub fn settle_claims(state_dir: &Path, has_row: impl Fn(&str) -> bool) -> io::Result<ClaimReport> {
    let Some(store) = open_existing_store_dir(state_dir)? else {
        return Ok(ClaimReport::default());
    };
    let names = store.names()?;
    let mut report = ClaimReport::default();
    let mut settled = Vec::new();
    for name in &names {
        let Some(sha256) = claimed_digest(name) else {
            continue;
        };
        if has_row(sha256) {
            report.confirmed += 1;
            settled.push(name);
            continue;
        }
        match remove_blob(&store, sha256) {
            Ok(blob_deleted) => {
                tracing::warn!(
                    code = "design_blob_reclaimed",
                    sha256,
                    blob_deleted,
                    "no row names the blob of this claim; it was never attached"
                );
                report.reclaimed += 1;
                settled.push(name);
            }
            Err(error) => report.leave(name, &error),
        }
    }
    for name in &names {
        if name.starts_with(STAGE_PREFIX) || name.starts_with(TEMP_PREFIX) {
            match store.remove(name) {
                Ok(_) => report.leftovers += 1,
                Err(error) => report.leave(name, &error),
            }
        }
    }
    if !settled.is_empty() {
        // A claim must outlive its blob, also through a power cut.
        store.sync()?;
    }
    for name in settled {
        if let Err(error) = store.remove(name) {
            report.leave(name, &error);
        }
    }
    Ok(report)
}

impl ClaimReport {
    fn leave(&mut self, name: &str, error: &io::Error) {
        self.unsettled += 1;
        tracing::warn!(
            code = "artifact_claims_unsettled",
            name,
            %error,
            "could not settle a file of the artifact store; the next start tries again"
        );
    }
}

fn claimed_digest(name: &str) -> Option<&str> {
    let (_nonce, sha256) = name.strip_prefix(CLAIM_PREFIX)?.split_once('-')?;
    is_valid_sha256_hex(sha256).then_some(sha256)
}

/// Whether a blob was there. A folder in its place is no blob, and is what made the rename fail.
fn remove_blob(store: &StoreDir, sha256: &str) -> io::Result<bool> {
    if store.is_folder(sha256)? {
        return Ok(false);
    }
    store.remove(sha256)
}
