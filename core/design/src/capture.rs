use std::collections::BTreeMap;

use akort_design::assets::{collect_referenced_asset_hashes, find_orphan_assets};
use akort_design::error::DesignResult;
use akort_design::fs::WorkspaceFs;
use akort_design::ir::AkDesignDocument;
use akort_design::limits::RequestMemoryBudget;
use akort_design::linker::{
    MANIFEST_FILE, link_project_with_limits, load_project_graph_with_limits, parse_manifest_toml,
};
use akort_design::source_path::{is_source_path, twin_path};
use akort_design::{AkDesignParser, DesignError, DesignLimits, ParseMode};
use akort_proto::design_path_stem;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::bundle::DesignBundle;
use crate::error::DesignHostError;
use crate::limits::{effective_limits, engine_config};

mod recorder;
#[cfg(test)]
mod tests;
mod witness;

use recorder::{ProjectFs, Recorder, join, relative_to};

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

/// Reads the files that `entry` and its companions use, and packs them relative to their project root.
pub fn capture(
    fs: &dyn WorkspaceFs,
    entry: &str,
    with: Companions<'_>,
) -> Result<CapturedDesign, DesignHostError> {
    let recorder = Recorder::new(fs);
    let recorded = record(&recorder, entry, with);
    if let Some(limit) = recorder.exceeded() {
        return Err(limit.into());
    }
    let root = recorded?;
    let (files, witness) = recorder.into_parts();
    let files = files
        .into_iter()
        .map(|(path, data)| Ok((relative_to(&root, &path)?, data)))
        .collect::<DesignResult<_>>()?;
    let in_bundle = |path: Option<&str>| path.map(|path| relative_to(&root, path)).transpose();
    Ok(CapturedDesign {
        bundle: DesignBundle::new(relative_to(&root, entry)?, files)?,
        witness,
        theme: in_bundle(with.theme)?,
        compare: in_bundle(with.compare)?,
    })
}

/// Reads everything through `recorder` and returns the folder that becomes the root of the bundle.
fn record(
    recorder: &Recorder<'_>,
    entry: &str,
    with: Companions<'_>,
) -> Result<String, DesignHostError> {
    if design_path_stem(entry).is_none() {
        return Err(invalid(format!(
            "{entry:?} is not a named .akd, .akdesign or .fig file"
        )));
    }
    if let Some(theme) = with.theme.filter(|theme| !is_source_path(theme)) {
        return Err(invalid(format!(
            "theme {theme:?} is not an .akd or .akdesign file"
        )));
    }
    let is_comparable = |path: &&str| design_path_stem(path).is_some() || path.ends_with(".png");
    if let Some(compare) = with.compare.filter(|path| !is_comparable(path)) {
        return Err(invalid(format!(
            "{compare:?} is not an .akd, .akdesign, .fig or .png file to compare with"
        )));
    }
    for path in [Some(entry), with.theme, with.compare]
        .into_iter()
        .flatten()
    {
        recorder.check_path(path)?;
    }
    if with.theme.is_none() && with.compare.is_none() && !is_source_path(entry) {
        let root = parent(entry);
        recorder.place(root, entry)?;
        recorder.read(entry, "read_bytes", usize::MAX)?;
        return Ok(root.to_owned());
    }

    let (root, has_manifest) = project_root(recorder, entry)?;
    for (role, path) in [("theme", with.theme), ("comparison", with.compare)] {
        let Some(path) = path else { continue };
        let (other, _) = project_root(recorder, path)?;
        if other != root {
            return Err(invalid(format!(
                "{role} {path:?} belongs to the design project {:?}, but {entry:?} belongs to {:?}",
                shown(other),
                shown(root),
            )));
        }
    }

    recorder.place(root, entry)?;
    let project = ProjectFs { recorder, root };
    let max_manifest_bytes = engine_config().limits.max_source_bytes;
    let manifest = has_manifest
        .then(|| project.read_to_string(MANIFEST_FILE, max_manifest_bytes))
        .transpose()?
        .map(|raw| parse_manifest_toml(&raw))
        .transpose()?;
    let limits = effective_limits(manifest.as_ref())?.limits;
    record_design(&project, entry, &limits)?;
    if let Some(theme) = with.theme {
        refuse_twin(&project, &relative_to(root, theme)?)?;
        recorder.read(theme, "MAX_SOURCE_BYTES", limits.max_source_bytes)?;
    }
    if let Some(compare) = with.compare {
        record_design(&project, compare, &limits)?;
    }
    Ok(root.to_owned())
}

fn record_design(project: &ProjectFs<'_>, path: &str, limits: &DesignLimits) -> DesignResult<()> {
    if path.ends_with(".fig") {
        let max = limits.max_fig_container_bytes.unwrap_or(u64::MAX);
        let max = usize::try_from(max).unwrap_or(usize::MAX);
        return project.recorder.read(path, "MAX_FIG_CONTAINER_BYTES", max);
    }
    if !is_source_path(path) {
        return project.recorder.read(path, "read_bytes", usize::MAX);
    }
    let budget = RequestMemoryBudget::new(limits.max_peak_request_bytes);
    let graph = load_project_graph_with_limits(
        project,
        &AkDesignParser::new(),
        &relative_to(project.root, path)?,
        ParseMode::LosslessImport,
        Some(&budget),
        limits,
        None,
    )?;
    let linked = link_project_with_limits(graph, limits)?;
    record_stored_assets(project, &linked.document)
}

/// Reads what the engine's asset store loads for `document`; the graph does not know the thumbnails.
fn record_stored_assets(project: &ProjectFs<'_>, document: &AkDesignDocument) -> DesignResult<()> {
    if collect_referenced_asset_hashes(document).is_empty() || !project.exists("assets")? {
        return Ok(());
    }
    // The store loads each file that is no orphan here: both use one name parser and one set of hashes.
    let orphans = find_orphan_assets(project, document)?;
    for entry in project.list_dir("assets")? {
        if !entry.is_dir && orphans.binary_search(&entry.rel_path).is_err() {
            let path = project.workspace_path(&entry.rel_path);
            project.recorder.read(&path, "read_bytes", usize::MAX)?;
        }
    }
    Ok(())
}

/// The nearest folder above `path` that holds a manifest, else the workspace root; and whether it does.
fn project_root<'p>(recorder: &Recorder<'_>, path: &'p str) -> DesignResult<(&'p str, bool)> {
    let mut folder = parent(path);
    loop {
        if recorder.probe(&join(folder, MANIFEST_FILE))? != ProbedKind::Absent {
            return Ok((folder, true));
        }
        if folder.is_empty() {
            return Ok((folder, false));
        }
        folder = parent(folder);
    }
}

/// The engine makes this check in private; in the staged copy it could no longer see the twin.
fn refuse_twin(project: &ProjectFs<'_>, path: &str) -> DesignResult<()> {
    let Some(twin) = twin_path(path) else {
        return Ok(());
    };
    if !project.exists(&twin)? {
        return Ok(());
    }
    if project.exists(path)? {
        return Err(DesignError::Validation(format!(
            "`{path}` and `{twin}` name the same source; keep only one of them"
        )));
    }
    Err(DesignError::NotFound(format!(
        "`{path}` does not exist, but `{twin}` does; use that name"
    )))
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

fn shown(root: &str) -> &str {
    if root.is_empty() { "." } else { root }
}

fn invalid(message: String) -> DesignHostError {
    DesignError::InvalidParams(message).into()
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
}
