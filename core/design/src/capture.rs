use std::collections::BTreeMap;

use akort_design::fs::WorkspaceFs;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::bundle::DesignBundle;
use crate::error::DesignHostError;

mod recorder;
#[cfg(test)]
mod tests;
mod witness;

/// Further files, relative to the workspace root, that must land in the same bundle.
#[derive(Debug, Clone, Copy, Default)]
pub struct Companions<'a> {
    pub theme: Option<&'a str>,
    pub compare: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedDesign {
    pub bundle: DesignBundle,
    pub witness: SourceWitness,
    /// Path of the theme inside the bundle.
    pub theme: Option<String>,
    /// Path of the compared design inside the bundle.
    pub compare: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub len: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbedKind {
    Absent,
    File,
    Dir,
}

/// Everything in the workspace that decided what the bundle contains; paths are workspace-relative.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceWitness {
    pub files: BTreeMap<String, FileStamp>,
    pub probes: BTreeMap<String, ProbedKind>,
    /// Folder to `<entries>:<sha256 over sorted (kind, name)>`.
    pub listings: BTreeMap<String, String>,
}

/// The workspace no longer matches the witness, or could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("design source {path:?} changed: {reason}")]
pub struct WitnessMismatch {
    pub path: String,
    pub reason: String,
}

#[expect(unused_variables, reason = "lane C1 writes the body")]
pub fn capture(
    fs: &dyn WorkspaceFs,
    entry: &str,
    with: Companions<'_>,
) -> Result<CapturedDesign, DesignHostError> {
    Err(DesignHostError::not_implemented("design capture"))
}

impl SourceWitness {
    /// Identifies equal witnesses; lowercase hex SHA-256.
    pub fn digest(&self) -> String {
        let mut hasher = Sha256::new();
        let mut field = |bytes: &[u8]| {
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        };
        field(&(self.files.len() as u64).to_le_bytes());
        for (path, stamp) in &self.files {
            field(path.as_bytes());
            field(&stamp.len.to_le_bytes());
            field(stamp.sha256.as_bytes());
        }
        field(&(self.probes.len() as u64).to_le_bytes());
        for (path, kind) in &self.probes {
            field(path.as_bytes());
            field(match kind {
                ProbedKind::Absent => b"absent",
                ProbedKind::File => b"file",
                ProbedKind::Dir => b"dir",
            });
        }
        field(&(self.listings.len() as u64).to_le_bytes());
        for (folder, listing) in &self.listings {
            field(folder.as_bytes());
            field(listing.as_bytes());
        }
        hex::encode(hasher.finalize())
    }

    /// How many bytes a full check hashes; saturates, so a forged witness cannot wrap to a small value.
    pub fn hashed_bytes(&self) -> u64 {
        self.files
            .values()
            .fold(0, |total, stamp| total.saturating_add(stamp.len))
    }

    #[expect(unused_variables, reason = "lane C1 writes the body")]
    pub fn verify(&self, fs: &dyn WorkspaceFs) -> Result<(), WitnessMismatch> {
        Err(WitnessMismatch {
            path: String::new(),
            reason: "design witness check is not implemented".to_owned(),
        })
    }
}
