// SPDX-License-Identifier: AGPL-3.0-only
//! Counts what a witness check really does, in the units of `SourceWitness::max_operations`.

use std::sync::atomic::{AtomicU64, Ordering};

use akort_design::fs::{DirEntryMeta, FileDigest, WorkspaceFs};
use akort_design::{DesignError, DesignResult};

pub(super) struct Metered<'a> {
    fs: &'a dyn WorkspaceFs,
    bytes: AtomicU64,
    operations: AtomicU64,
}

impl<'a> Metered<'a> {
    pub(super) fn new(fs: &'a dyn WorkspaceFs) -> Self {
        Self {
            fs,
            bytes: AtomicU64::new(0),
            operations: AtomicU64::new(0),
        }
    }

    /// Bytes read, then files opened, paths probed, folders opened and entries visited.
    pub(super) fn used(&self) -> (u64, u64) {
        (
            self.bytes.load(Ordering::Relaxed),
            self.operations.load(Ordering::Relaxed),
        )
    }

    fn charge(&self, bytes: u64, operations: u64) {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.operations.fetch_add(operations, Ordering::Relaxed);
    }

    /// An open that stopped part-way does not say how far it got, so it costs all of `max`.
    fn charge_file<T>(&self, result: &DesignResult<T>, max: usize, len: impl Fn(&T) -> u64) {
        let bytes = match result {
            Ok(value) => len(value),
            Err(DesignError::Io(_) | DesignError::Merge(_)) => max as u64,
            Err(_) => 0,
        };
        self.charge(bytes, 1);
    }

    fn charge_folder(&self, result: &DesignResult<Vec<DirEntryMeta>>, max: usize) {
        let entries = match result {
            Ok(entries) => entries.len() as u64,
            Err(DesignError::LimitExceeded { actual, .. }) => *actual,
            Err(DesignError::NotFound(_)) => 0,
            Err(_) => (max as u64).saturating_add(1),
        };
        self.charge(0, entries.saturating_add(1));
    }
}

impl WorkspaceFs for Metered<'_> {
    fn root_display(&self) -> String {
        self.fs.root_display()
    }

    fn read_bytes(&self, rel_path: &str, max_bytes: usize) -> DesignResult<Vec<u8>> {
        let result = self.fs.read_bytes(rel_path, max_bytes);
        self.charge_file(&result, max_bytes, |bytes| bytes.len() as u64);
        result
    }

    fn read_to_string(&self, rel_path: &str, max_bytes: usize) -> DesignResult<String> {
        let result = self.fs.read_to_string(rel_path, max_bytes);
        self.charge_file(&result, max_bytes, |text| text.len() as u64);
        result
    }

    fn exists(&self, rel_path: &str) -> DesignResult<bool> {
        self.charge(0, 1);
        self.fs.exists(rel_path)
    }

    fn list_dir(&self, rel_path: &str) -> DesignResult<Vec<DirEntryMeta>> {
        let max = akort_design::DesignLimits::default().max_project_files;
        self.list_dir_with_limit(rel_path, max)
    }

    fn list_dir_with_limit(
        &self,
        rel_path: &str,
        max_entries: usize,
    ) -> DesignResult<Vec<DirEntryMeta>> {
        let result = self.fs.list_dir_with_limit(rel_path, max_entries);
        self.charge_folder(&result, max_entries);
        result
    }

    fn write_atomic(&self, rel_path: &str, contents: &[u8]) -> DesignResult<()> {
        self.fs.write_atomic(rel_path, contents)
    }

    fn stat_digest(&self, rel_path: &str) -> DesignResult<FileDigest> {
        let max = akort_design::DesignLimits::default().max_project_total_bytes;
        self.stat_digest_with_limit(rel_path, max)
    }

    fn stat_digest_with_limit(&self, rel_path: &str, max_bytes: usize) -> DesignResult<FileDigest> {
        let result = self.fs.stat_digest_with_limit(rel_path, max_bytes);
        self.charge_file(&result, max_bytes, |digest| digest.len);
        result
    }
}
