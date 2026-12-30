use std::collections::BTreeMap;

use akort_design::error::{DesignError, DesignResult};
use akort_design::fs::{DirEntryMeta, FileDigest, FileSection, WorkspaceFs};
use akort_design::linker::sha256_hex;
use parking_lot::Mutex;
use prost::encoding::encoded_len_varint;

use super::witness::{listing_stamp, probe_kind};
use super::{FileStamp, ProbedKind, SourceWitness};
use crate::bundle::{
    DesignBundle, INLINE_ENTRY, MAX_BUNDLE_BYTES, MAX_BUNDLE_FILES, MAX_BUNDLE_PATH_BYTES,
};
use crate::error::CaptureLimit;

pub(super) const MAX_FOLDERS: usize = 64;
pub(super) const MAX_ENTRIES: usize = 4_096;
pub(super) const MAX_PROBES: usize = 2_048;
pub(super) const MAX_PATH_SEGMENTS: usize = 16;
pub(super) const MAX_PATH_TEXT_BYTES: usize = 256 * 1024;

/// Reads a workspace within the capture limits and remembers all it saw; paths are workspace-relative.
pub(super) struct Recorder<'a> {
    fs: &'a dyn WorkspaceFs,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    files: BTreeMap<String, RecordedFile>,
    probes: BTreeMap<String, ProbedKind>,
    listings: BTreeMap<String, Vec<DirEntryMeta>>,
    /// Folder that becomes the root of the bundle.
    root: String,
    /// Size of the encoded bundle with the files read so far.
    encoded: u64,
    entries: usize,
    path_text: usize,
    exceeded: Option<CaptureLimit>,
}

struct RecordedFile {
    data: Vec<u8>,
    stamp: FileStamp,
}

impl State {
    fn check(&mut self, limit: &'static str, actual: u64, max: usize) -> DesignResult<()> {
        let max = max as u64;
        if actual <= max {
            return Ok(());
        }
        self.exceeded = Some(CaptureLimit { limit, actual, max });
        Err(DesignError::LimitExceeded { limit, actual, max })
    }

    fn check_path(&mut self, path: &str) -> DesignResult<()> {
        self.check(
            "MAX_CAPTURE_PATH_BYTES",
            path.len() as u64,
            MAX_BUNDLE_PATH_BYTES,
        )?;
        self.check(
            "MAX_CAPTURE_PATH_SEGMENTS",
            path.split('/').count() as u64,
            MAX_PATH_SEGMENTS,
        )?;
        // The bundle owns the rule for path spelling, so an empty one judges the path.
        let files = [INLINE_ENTRY, path].map(|path| (path.to_owned(), Vec::new()));
        DesignBundle::new(INLINE_ENTRY, BTreeMap::from(files)).map_err(|error| {
            DesignError::PathOutsideRoot {
                path: path.to_owned(),
                reason: error.to_string(),
            }
        })?;
        Ok(())
    }

    /// Admits one more path to a map that holds `count` of at most `max`.
    fn admit(
        &mut self,
        path: &str,
        limit: &'static str,
        count: usize,
        max: usize,
    ) -> DesignResult<()> {
        self.check_path(path)?;
        self.check(limit, count as u64 + 1, max)?;
        self.charge_text(path.len() as u64)
    }

    fn charge_text(&mut self, bytes: u64) -> DesignResult<()> {
        let text = bytes.saturating_add(self.path_text as u64);
        self.check("MAX_CAPTURE_PATH_TEXT_BYTES", text, MAX_PATH_TEXT_BYTES)?;
        self.path_text = text as usize;
        Ok(())
    }
}

impl<'a> Recorder<'a> {
    pub(super) fn new(fs: &'a dyn WorkspaceFs) -> Self {
        Self {
            fs,
            state: Mutex::default(),
        }
    }

    /// The capture limit that stopped the work, if one did.
    pub(super) fn exceeded(&self) -> Option<CaptureLimit> {
        self.state.lock().exceeded
    }

    pub(super) fn check_path(&self, path: &str) -> DesignResult<()> {
        self.state.lock().check_path(path)
    }

    /// Sets the bundle's root and entry, which the byte limit counts; call it before the first read.
    pub(super) fn place(&self, root: &str, entry: &str) -> DesignResult<()> {
        let mut state = self.state.lock();
        state.encoded = VERSION_FIELD_BYTES + field_len(relative_to(root, entry)?.len() as u64);
        state.root = root.to_owned();
        Ok(())
    }

    pub(super) fn probe(&self, path: &str) -> DesignResult<ProbedKind> {
        let mut state = self.state.lock();
        if let Some(kind) = state.probes.get(path) {
            return Ok(*kind);
        }
        let count = state.probes.len();
        state.admit(path, "MAX_CAPTURE_PROBES", count, MAX_PROBES)?;
        let kind = if state.files.contains_key(path) {
            ProbedKind::File
        } else if state.listings.contains_key(path) {
            ProbedKind::Dir
        } else {
            probe_kind(self.fs, path)?
        };
        state.probes.insert(path.to_owned(), kind);
        Ok(kind)
    }

    /// Reads `path` once; `limit` and `max` are the caller's own bound.
    pub(super) fn read(&self, path: &str, limit: &'static str, max: usize) -> DesignResult<()> {
        self.with_file(path, limit, max, |_| ())
    }

    fn with_file<T>(
        &self,
        path: &str,
        limit: &'static str,
        max: usize,
        take: impl FnOnce(&RecordedFile) -> T,
    ) -> DesignResult<T> {
        let mut state = self.state.lock();
        if !state.files.contains_key(path) {
            let count = state.files.len();
            state.admit(path, "MAX_CAPTURE_FILES", count, MAX_BUNDLE_FILES)?;
            let name = relative_to(&state.root, path)?.len() as u64;
            let encoded = state.encoded;
            let with_file = |data: u64| encoded.saturating_add(file_field_len(name, data));
            state.check("MAX_CAPTURE_BYTES", with_file(0), MAX_BUNDLE_BYTES)?;
            let mut room = MAX_BUNDLE_BYTES as u64 - with_file(0);
            while with_file(room) > MAX_BUNDLE_BYTES as u64 {
                room -= 1;
            }
            let cap = max.min(room as usize);
            let data = match self.fs.read_bytes(path, cap) {
                Err(DesignError::LimitExceeded { actual, .. }) => {
                    if cap < max {
                        state.check("MAX_CAPTURE_BYTES", with_file(actual), MAX_BUNDLE_BYTES)?;
                    }
                    let max = max as u64;
                    return Err(DesignError::LimitExceeded { limit, actual, max });
                }
                read => read?,
            };
            state.encoded = with_file(data.len() as u64);
            let stamp = FileStamp {
                len: data.len() as u64,
                sha256: sha256_hex(&data),
            };
            state
                .files
                .insert(path.to_owned(), RecordedFile { data, stamp });
        }
        let file = &state.files[path];
        if file.data.len() > max {
            return Err(DesignError::LimitExceeded {
                limit,
                actual: file.stamp.len,
                max: max as u64,
            });
        }
        Ok(take(file))
    }

    fn list(&self, folder: &str, max: usize) -> DesignResult<Vec<DirEntryMeta>> {
        let mut state = self.state.lock();
        if !state.listings.contains_key(folder) {
            let count = state.listings.len();
            state.admit(folder, "MAX_CAPTURE_FOLDERS", count, MAX_FOLDERS)?;
            // Each entry adds at least the folder, a slash and one byte to the path text.
            let least_text = folder.len() + 2;
            let cap = max
                .min(MAX_ENTRIES - state.entries)
                .min((MAX_PATH_TEXT_BYTES - state.path_text) / least_text);
            let entries = match self.fs.list_dir_with_limit(folder, cap) {
                Err(DesignError::LimitExceeded { actual, .. }) if cap < max => {
                    let entries = actual.saturating_add(state.entries as u64);
                    state.check("MAX_CAPTURE_ENTRIES", entries, MAX_ENTRIES)?;
                    let text = actual.saturating_mul(least_text as u64);
                    state.charge_text(text)?;
                    return Err(too_many_entries(actual, max));
                }
                listed => listed?,
            };
            let text = entries
                .iter()
                .map(|entry| entry.rel_path.len() as u64)
                .sum();
            state.charge_text(text)?;
            state.entries += entries.len();
            state.listings.insert(folder.to_owned(), entries);
        }
        let entries = &state.listings[folder];
        if entries.len() > max {
            return Err(too_many_entries(entries.len() as u64, max));
        }
        Ok(entries.clone())
    }

    /// The bytes that were read, and what the workspace must still look like for them to be current.
    pub(super) fn into_parts(self) -> (BTreeMap<String, Vec<u8>>, SourceWitness) {
        let state = self.state.into_inner();
        let mut files = BTreeMap::new();
        let mut witness = SourceWitness {
            probes: state.probes,
            ..SourceWitness::default()
        };
        for (path, file) in state.files {
            witness.files.insert(path.clone(), file.stamp);
            files.insert(path, file.data);
        }
        for (folder, entries) in state.listings {
            witness.listings.insert(folder, listing_stamp(entries));
        }
        (files, witness)
    }
}

const VERSION_FIELD_BYTES: u64 = 2;

/// Encoded size of a length-delimited field with a one-byte key, as all fields of a bundle have.
fn field_len(bytes: u64) -> u64 {
    bytes.saturating_add(1 + encoded_len_varint(bytes) as u64)
}

/// What one file adds to the encoded bundle; an empty content is left out of the encoding.
fn file_field_len(name: u64, data: u64) -> u64 {
    let content = if data == 0 { 0 } else { field_len(data) };
    field_len(field_len(name).saturating_add(content))
}

fn too_many_entries(actual: u64, max: usize) -> DesignError {
    DesignError::LimitExceeded {
        limit: "MAX_PROJECT_FILES",
        actual,
        max: max as u64,
    }
}

/// One design project inside the workspace, as the linker sees it; paths are relative to `root`.
pub(super) struct ProjectFs<'a> {
    pub(super) recorder: &'a Recorder<'a>,
    pub(super) root: &'a str,
}

impl ProjectFs<'_> {
    pub(super) fn workspace_path(&self, path: &str) -> String {
        join(self.root, path)
    }
}

pub(super) fn join(folder: &str, path: &str) -> String {
    if folder.is_empty() {
        path.to_owned()
    } else {
        format!("{folder}/{path}")
    }
}

/// `path` as seen from `folder`; an error if it lies elsewhere.
pub(super) fn relative_to(folder: &str, path: &str) -> DesignResult<String> {
    let inside = if folder.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(folder)
            .and_then(|rest| rest.strip_prefix('/'))
    };
    inside
        .map(str::to_owned)
        .ok_or_else(|| DesignError::PathOutsideRoot {
            path: path.to_owned(),
            reason: format!("is not inside {folder:?}"),
        })
}

impl WorkspaceFs for ProjectFs<'_> {
    fn root_display(&self) -> String {
        join(&self.recorder.fs.root_display(), self.root)
    }

    fn read_bytes(&self, rel_path: &str, max_bytes: usize) -> DesignResult<Vec<u8>> {
        let path = self.workspace_path(rel_path);
        self.recorder
            .with_file(&path, "read_bytes", max_bytes, |file| file.data.clone())
    }

    fn read_bytes_fixed_cap(&self, rel_path: &str, cap: usize) -> DesignResult<Vec<u8>> {
        let path = self.workspace_path(rel_path);
        self.recorder
            .with_file(&path, "read_bytes_fixed_cap", cap, |file| file.data.clone())
    }

    fn read_to_string(&self, rel_path: &str, max_bytes: usize) -> DesignResult<String> {
        String::from_utf8(self.read_bytes(rel_path, max_bytes)?).map_err(|error| {
            DesignError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })
    }

    fn exists(&self, rel_path: &str) -> DesignResult<bool> {
        let kind = self.recorder.probe(&self.workspace_path(rel_path))?;
        Ok(kind != ProbedKind::Absent)
    }

    fn list_dir(&self, rel_path: &str) -> DesignResult<Vec<DirEntryMeta>> {
        self.list_dir_with_limit(rel_path, usize::MAX)
    }

    fn list_dir_with_limit(
        &self,
        rel_path: &str,
        max_entries: usize,
    ) -> DesignResult<Vec<DirEntryMeta>> {
        let mut entries = self
            .recorder
            .list(&self.workspace_path(rel_path), max_entries)?;
        for entry in &mut entries {
            entry.rel_path = relative_to(self.root, &entry.rel_path)?;
        }
        Ok(entries)
    }

    /// `None` makes the linker read through this recorder instead of from an open file.
    fn open_stream(&self, _rel_path: &str) -> DesignResult<Option<FileSection>> {
        Ok(None)
    }

    fn write_atomic(&self, rel_path: &str, _contents: &[u8]) -> DesignResult<()> {
        Err(DesignError::ReadOnlyViolation(format!(
            "a design capture may not write `{rel_path}`"
        )))
    }

    fn stat_digest(&self, rel_path: &str) -> DesignResult<FileDigest> {
        self.stat_digest_with_limit(rel_path, usize::MAX)
    }

    fn stat_digest_with_limit(&self, rel_path: &str, max_bytes: usize) -> DesignResult<FileDigest> {
        let path = self.workspace_path(rel_path);
        self.recorder
            .with_file(&path, "MAX_PROJECT_TOTAL_BYTES", max_bytes, |file| {
                FileDigest {
                    len: file.stamp.len,
                    mtime_nanos: 0,
                    sha256: file.stamp.sha256.clone(),
                }
            })
    }
}
