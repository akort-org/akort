use akort_design::error::{DesignError, DesignResult};
use akort_design::fs::{DirEntryMeta, WorkspaceFs};
use sha2::{Digest as _, Sha256};

use super::{ProbedKind, SourceWitness, WitnessMismatch};

/// What `path` is, found without reading a file or a whole folder.
pub(super) fn probe_kind(fs: &dyn WorkspaceFs, path: &str) -> DesignResult<ProbedKind> {
    if !fs.exists(path)? {
        return Ok(ProbedKind::Absent);
    }
    match file_len(fs, path) {
        Ok(_) => Ok(ProbedKind::File),
        // An error of the folder check would only hide why the file check failed.
        Err(error) => match check_folder(fs, path) {
            Ok(()) => Ok(ProbedKind::Dir),
            Err(_) => Err(error),
        },
    }
}

/// The limit of zero makes the backend refuse the file by its size, before it reads.
fn file_len(fs: &dyn WorkspaceFs, path: &str) -> DesignResult<u64> {
    match fs.stat_digest_with_limit(path, 0) {
        Ok(digest) => Ok(digest.len),
        Err(DesignError::LimitExceeded { actual, .. }) => Ok(actual),
        Err(error) => Err(error),
    }
}

fn check_folder(fs: &dyn WorkspaceFs, path: &str) -> DesignResult<()> {
    match fs.list_dir_with_limit(path, 0) {
        Ok(_) | Err(DesignError::LimitExceeded { .. }) => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) fn listing_stamp(entries: Vec<DirEntryMeta>) -> String {
    let mut names: Vec<(bool, &str)> = entries
        .iter()
        .map(|entry| {
            let name = entry.rel_path.rsplit('/').next();
            (entry.is_dir, name.unwrap_or(&entry.rel_path))
        })
        .collect();
    names.sort_unstable();
    let mut hasher = Sha256::new();
    for (is_dir, name) in &names {
        hasher.update([u8::from(*is_dir)]);
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name.as_bytes());
    }
    format!("{}:{}", names.len(), hex::encode(hasher.finalize()))
}

fn listed_entries(stamp: &str) -> Option<usize> {
    stamp.split_once(':')?.0.parse().ok()
}

fn mismatch(path: &str, reason: impl Into<String>) -> WitnessMismatch {
    WitnessMismatch {
        path: path.to_owned(),
        reason: reason.into(),
    }
}

fn unreadable(path: &str, error: &DesignError) -> WitnessMismatch {
    mismatch(path, format!("cannot be checked: {error}"))
}

impl SourceWitness {
    /// Checks probes, listings and lengths before it hashes a single file.
    pub fn verify(&self, fs: &dyn WorkspaceFs) -> Result<(), WitnessMismatch> {
        for (path, kind) in &self.probes {
            if !self.is_checked_later(path, *kind) {
                verify_probe(fs, path, *kind)?;
            }
        }
        for (folder, stamp) in &self.listings {
            verify_listing(fs, folder, stamp)?;
        }
        for (path, stamp) in &self.files {
            let len = file_len(fs, path).map_err(|error| unreadable(path, &error))?;
            if len != stamp.len {
                let reason = format!("has {len} bytes, not {}", stamp.len);
                return Err(mismatch(path, reason));
            }
        }
        for (path, stamp) in &self.files {
            let max = usize::try_from(stamp.len)
                .map_err(|_| mismatch(path, "is recorded with an impossible length"))?;
            let digest = fs
                .stat_digest_with_limit(path, max)
                .map_err(|error| unreadable(path, &error))?;
            if digest.len != stamp.len || digest.sha256 != stamp.sha256 {
                return Err(mismatch(path, "has different content"));
            }
        }
        Ok(())
    }

    /// The most files opened, paths probed, folders opened and entries visited by [`Self::verify`].
    pub fn max_operations(&self) -> u64 {
        let probes = self.probes.iter().map(|(path, kind)| match kind {
            _ if self.is_checked_later(path, *kind) => 0,
            ProbedKind::Absent | ProbedKind::File => 1,
            ProbedKind::Dir => 2,
        });
        // One folder opened and one entry past the count; a malformed stamp must never fit a budget.
        let listings = self.listings.values().map(|stamp| {
            listed_entries(stamp).map_or(u64::MAX, |entries| (entries as u64).saturating_add(2))
        });
        // One open for the length and one for the hash.
        let files = (self.files.len() as u64).saturating_mul(2);
        probes.chain(listings).fold(files, u64::saturating_add)
    }

    fn is_checked_later(&self, path: &str, kind: ProbedKind) -> bool {
        match kind {
            ProbedKind::Absent => false,
            ProbedKind::File => self.files.contains_key(path),
            ProbedKind::Dir => self.listings.contains_key(path),
        }
    }
}

fn verify_probe(fs: &dyn WorkspaceFs, path: &str, kind: ProbedKind) -> Result<(), WitnessMismatch> {
    let checked = match kind {
        ProbedKind::Absent => fs.exists(path).map(|exists| !exists),
        ProbedKind::File => file_len(fs, path).map(|_| true),
        ProbedKind::Dir => check_folder(fs, path).map(|()| true),
    };
    match checked {
        Ok(true) => Ok(()),
        Ok(false) => Err(mismatch(path, "exists now")),
        Err(error) => Err(unreadable(path, &error)),
    }
}

fn verify_listing(fs: &dyn WorkspaceFs, folder: &str, stamp: &str) -> Result<(), WitnessMismatch> {
    let recorded =
        listed_entries(stamp).ok_or_else(|| mismatch(folder, "has a malformed listing stamp"))?;
    let entries = fs
        .list_dir_with_limit(folder, recorded)
        .map_err(|error| match error {
            DesignError::LimitExceeded { .. } => {
                mismatch(folder, format!("holds more than {recorded} entries"))
            }
            error => unreadable(folder, &error),
        })?;
    if listing_stamp(entries) != stamp {
        return Err(mismatch(folder, "holds different entries"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::FileStamp;
    use super::super::tests::MemFs;
    #[cfg(unix)]
    use super::super::tests::{PAGE, alone, project};
    #[cfg(unix)]
    use super::super::{Companions, capture};
    use super::*;

    #[test]
    fn the_largest_witness_fits_one_budget_and_a_forged_one_never_does() {
        let stamp = FileStamp {
            len: 1,
            sha256: String::new(),
        };
        let mut witness = SourceWitness {
            files: (0..256).map(|i| (format!("f{i}"), stamp.clone())).collect(),
            probes: (0..2_048)
                .map(|i| (format!("p{i}"), ProbedKind::Absent))
                .collect(),
            listings: (0..64)
                .map(|i| (format!("d{i}"), "64:x".to_owned()))
                .collect(),
        };
        assert_eq!(witness.max_operations(), 6_784);
        witness.listings.insert("d0".to_owned(), "many".to_owned());
        assert_eq!(witness.max_operations(), u64::MAX);
        let error = witness.verify(&MemFs::default()).unwrap_err();
        assert_eq!(error.path, "d0");
    }

    #[cfg(unix)]
    #[test]
    fn a_jailed_folder_is_captured_and_verified_like_memory() {
        let root = std::env::temp_dir().join(format!("akort-capture-{}", uuid::Uuid::now_v7()));
        let memory = project();
        for (path, data) in memory.files.lock().iter() {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        let jail = akort_design::JailedFs::new(&root).unwrap();
        let captured = capture(&jail, PAGE, Companions::default()).unwrap();
        assert_eq!(captured, alone(&memory, PAGE).unwrap());
        captured.witness.verify(&jail).unwrap();
        std::fs::write(root.join("design/assets/logo.png"), "LOGO").unwrap();
        let error = captured.witness.verify(&jail).unwrap_err();
        assert_eq!(error.path, "design/assets/logo.png");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
