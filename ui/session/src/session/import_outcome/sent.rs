//! Commits that were sent, by their source: while one has no outcome, or has left its original standing, nothing else commits from there blindly.

use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;

use super::{CommitState, ImportHost, commit_state, status_of};
use crate::v1;

/// Where a commit comes from, and which staged original it stands in for.
#[derive(Debug, Clone, Default)]
pub(in crate::session) struct Origin {
    pub(in crate::session) source: Option<v1::Ref>,
    pub(in crate::session) replaces: Option<String>,
}

/// Why an earlier commit from the same source keeps a new one back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::session) enum Earlier {
    Open,
    Running,
    Committed,
}

impl std::fmt::Display for Earlier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Open => {
                "an earlier import of this source has no answer yet and could not be called off, so nothing more was imported; try again when the host answers"
            }
            Self::Running => {
                "another import of this source is still running; try again when it has ended"
            }
            Self::Committed => {
                "an earlier import of this source was completed after all; preview the source again, so that nothing is imported twice"
            }
        })
    }
}

#[derive(Debug, Clone)]
struct SentCommit {
    staged: v1::Ref,
    source: Option<(String, PathBuf)>,
    replaces: Option<String>,
    /// Its call has not ended here yet.
    is_awaited: bool,
    is_committed: bool,
    /// Whoever sent it, or a later import, has taken its success into account.
    is_known: bool,
}

/// Shared by every `ImportHost` of a session.
#[derive(Clone, Default)]
pub(in crate::session) struct SentCommits(Arc<Mutex<Vec<SentCommit>>>);

fn source_key(source: Option<&v1::Ref>) -> Option<(String, PathBuf)> {
    source.map(|r| (r.kind.clone(), PathBuf::from(&r.id)))
}

/// Marks a commit as awaited until it is dropped, also when its task is.
pub(super) struct Turn {
    sent: SentCommits,
    id: String,
    /// An earlier attempt at the same commit has no outcome, so a refusal of this one does not end it.
    has_open_attempt: bool,
}

impl Turn {
    /// The commit was refused for good, or never sent.
    pub(super) fn withdraw(self) {
        if !self.has_open_attempt {
            self.sent.drop_commit(&self.id);
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.sent
            .change(&self.id, |commit| commit.is_awaited = false);
    }
}

impl SentCommits {
    fn change(&self, id: &str, change: impl FnOnce(&mut SentCommit)) {
        let mut commits = self.0.lock();
        if let Some(commit) = commits.iter_mut().find(|commit| commit.staged.id == id) {
            change(commit);
        }
    }

    fn drop_commit(&self, id: &str) {
        self.0.lock().retain(|commit| commit.staged.id != id);
    }

    /// Remembers a replacement before it is staged: from then on it can be left behind, whatever answer is lost.
    pub(in crate::session) fn note_replacement(&self, manifest: &v1::Ref, origin: &Origin) {
        self.0.lock().push(SentCommit {
            staged: manifest.clone(),
            source: source_key(origin.source.as_ref()),
            replaces: origin.replaces.clone(),
            is_awaited: false,
            is_committed: false,
            is_known: false,
        });
    }

    /// Reserves the source for this commit before anything is awaited, so that two cannot pass each other.
    pub(super) fn begin(&self, staged: &v1::Ref, origin: &Origin) -> Result<Turn, Earlier> {
        let source = source_key(origin.source.as_ref());
        if source.is_none() {
            tracing::warn!(manifest_id = %staged.id, "a commit names no source, so earlier ones from there cannot be settled first");
        }
        let mut commits = self.0.lock();
        let is_near = |commit: &SentCommit| {
            commit.staged.id == staged.id || (source.is_some() && commit.source == source)
        };
        if commits.iter().any(|c| c.is_awaited && is_near(c)) {
            return Err(Earlier::Running);
        }
        let known = commits.iter_mut().find(|c| c.staged.id == staged.id);
        let has_open_attempt = known.is_some();
        match known {
            Some(commit) => {
                commit.staged = staged.clone();
                commit.is_awaited = true;
            }
            None => commits.push(SentCommit {
                staged: staged.clone(),
                source,
                replaces: origin.replaces.clone(),
                is_awaited: true,
                is_committed: false,
                is_known: false,
            }),
        }
        Ok(Turn {
            sent: self.clone(),
            id: staged.id.clone(),
            has_open_attempt,
        })
    }

    /// The manifest was committed, and whoever asked for it knows.
    pub(super) fn note_committed(&self, id: &str) {
        self.change(id, |commit| commit.is_committed = true);
        self.acknowledge(id);
        self.original_gone(id);
    }

    /// A success is remembered only while the original it stands in for can still be committed too.
    pub(in crate::session) fn acknowledge(&self, id: &str) {
        self.change(id, |commit| commit.is_known = true);
        self.0
            .lock()
            .retain(|c| c.staged.id != id || !c.is_committed || c.replaces.is_some());
    }

    /// Nobody can commit this original any more.
    pub(in crate::session) fn original_gone(&self, id: &str) {
        self.0
            .lock()
            .retain(|c| !(c.is_committed && c.replaces.as_deref() == Some(id)));
    }

    pub(super) fn note_cancelled(&self, id: &str) {
        self.drop_commit(id);
        self.original_gone(id);
    }

    /// The original a sent commit stands in for.
    pub(in crate::session) fn original_of(&self, id: &str) -> Option<String> {
        let commits = self.0.lock();
        let commit = commits.iter().find(|commit| commit.staged.id == id)?;
        commit.replaces.clone()
    }

    fn of_source(&self, source: Option<&v1::Ref>, keep: &[&str]) -> Vec<SentCommit> {
        let source = source_key(source);
        let commits = self.0.lock();
        let near = commits
            .iter()
            .filter(|c| c.source.is_some() && c.source == source);
        near.filter(|c| !keep.contains(&c.staged.id.as_str()))
            .cloned()
            .collect()
    }
}

/// What earlier commits from a source came to.
#[derive(Debug, Default)]
pub(in crate::session) struct Settlement {
    /// Committed manifests the new import has to take into account.
    pub(in crate::session) committed: Vec<String>,
    /// Manifests cancelled just now, so that their commit can never apply.
    pub(in crate::session) called_off: Vec<String>,
}

/// How calling a manifest off ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::session) enum CalledOff {
    Gone,
    Committed,
    Unknown,
}

impl ImportHost {
    /// Finds out what became of the commits sent from `source`, except `keep`, and cancels those still open. `target` is the manifest about to be imported.
    pub(in crate::session) async fn settle_earlier(
        &self,
        source: Option<&v1::Ref>,
        target: Option<&str>,
        keep: &[&str],
    ) -> Result<Settlement, Earlier> {
        let earlier = self.sent.of_source(source, keep);
        let mut found = Settlement::default();
        if earlier.is_empty() {
            return Ok(found);
        }
        if earlier.iter().any(|commit| commit.is_awaited) {
            return Err(Earlier::Running);
        }
        let listed = self.manifests().await.map_err(|error| {
            tracing::warn!(%error, "earlier imports of a source could not be looked up");
            Earlier::Open
        })?;
        for commit in earlier {
            let id = commit.staged.id.as_str();
            let state = match listed.get(id) {
                // A stage on its way can still make it one to commit.
                Ok(Some(row)) if status_of(row) == Some(v1::ImportStatus::Previewed) => {
                    CommitState::Open
                }
                Ok(row) => commit_state(row, commit.is_committed),
                Err(_) => CommitState::Open,
            };
            let ended = match state {
                CommitState::Committed => CalledOff::Committed,
                CommitState::Removed | CommitState::Never => {
                    self.sent.drop_commit(id);
                    continue;
                }
                CommitState::Open => self.call_off(commit.staged.clone()).await,
            };
            match ended {
                CalledOff::Gone => found.called_off.push(id.to_owned()),
                CalledOff::Committed => {
                    self.sent.change(id, |commit| commit.is_committed = true);
                    let stands_in = target.is_some() && commit.replaces.as_deref() == target;
                    if !commit.is_known || stands_in {
                        found.committed.push(id.to_owned());
                    }
                }
                CalledOff::Unknown => return Err(Earlier::Open),
            }
        }
        Ok(found)
    }

    /// Cancels a manifest of ours, also when it has moved since `manifest_ref`. Only a definite answer counts, because a cancelled manifest refuses a commit that arrives later.
    pub(in crate::session) async fn call_off(&self, mut manifest_ref: v1::Ref) -> CalledOff {
        let id = manifest_ref.id.clone();
        for _ in 0..2 {
            let end = self.discard(manifest_ref.clone()).await;
            if end.is_ok_and(|end| end.is_done()) {
                return CalledOff::Gone;
            }
            let listed = match self.manifests().await {
                Ok(listed) => listed,
                Err(error) => {
                    tracing::warn!(manifest_id = %id, %error, "a manifest could not be called off");
                    return CalledOff::Unknown;
                }
            };
            let Ok(row) = listed.get(&id) else {
                tracing::warn!(manifest_id = %id, "a manifest to call off is missing in a list that ended early");
                return CalledOff::Unknown;
            };
            let status = row.and_then(status_of);
            let current = row.and_then(|row| row.r#ref.clone());
            match (status, current) {
                (Some(v1::ImportStatus::Committed), _) => return CalledOff::Committed,
                (Some(v1::ImportStatus::Previewed | v1::ImportStatus::Staged), Some(current)) => {
                    if current.revision == manifest_ref.revision {
                        break;
                    }
                    manifest_ref = current;
                }
                _ => {
                    self.sent.note_cancelled(&id);
                    return CalledOff::Gone;
                }
            }
        }
        tracing::warn!(manifest_id = %id, "a manifest to call off still stands");
        CalledOff::Unknown
    }
}
