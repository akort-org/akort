//! Commits that were sent and have no outcome yet, by their source: nothing else commits from there before they have one.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use akort_client::StoreSnapshot;
use parking_lot::Mutex;

use super::{ImportHost, is_commit_recorded, status_of};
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

type SourceKey = (String, PathBuf);

fn source_key(source: Option<&v1::Ref>) -> Option<SourceKey> {
    source.map(|r| (r.kind.clone(), PathBuf::from(&r.id)))
}

#[derive(Debug, Clone)]
struct OpenCommit {
    staged: v1::Ref,
    source: Option<SourceKey>,
    replaces: Option<String>,
    /// The call that is still awaited here.
    turn: Option<u64>,
    /// A call has ended without an answer, so a success would come as news.
    was_lost: bool,
}

#[derive(Debug, Default)]
struct State {
    open: Vec<OpenCommit>,
    /// Manifests known to be committed, whatever a list still shows.
    made: HashSet<String>,
    /// Previews from before such news; only a new preview of their source may be committed.
    outdated: HashSet<String>,
    last_turn: u64,
}

/// Shared by every `ImportHost` of a session.
#[derive(Clone, Default)]
pub(in crate::session) struct SentCommits(Arc<Mutex<State>>);

/// The right to commit from a source, given back when it is dropped, also with its task.
pub(super) struct Turn {
    sent: SentCommits,
    number: u64,
    /// An earlier attempt at the same commit has no outcome, so a refusal of this one does not end it.
    has_open_attempt: bool,
}

impl Turn {
    /// The answer to this call was lost.
    pub(super) fn lose(self) {
        let mut state = self.sent.0.lock();
        let own = |commit: &&mut OpenCommit| commit.turn == Some(self.number);
        if let Some(commit) = state.open.iter_mut().find(own) {
            commit.was_lost = true;
        }
    }

    /// The commit was refused for good, or never sent.
    pub(super) fn withdraw(self) {
        if !self.has_open_attempt {
            let mut state = self.sent.0.lock();
            state.open.retain(|c| c.turn != Some(self.number));
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut state = self.sent.0.lock();
        let own = state
            .open
            .iter_mut()
            .filter(|c| c.turn == Some(self.number));
        own.for_each(|commit| commit.turn = None);
    }
}

impl SentCommits {
    /// Remembers a replacement before it is staged: from then on it can be left behind, whatever answer is lost.
    pub(in crate::session) fn note_replacement(&self, manifest: &v1::Ref, origin: Origin) {
        self.0.lock().open.push(OpenCommit {
            staged: manifest.clone(),
            source: source_key(origin.source.as_ref()),
            replaces: origin.replaces,
            turn: None,
            was_lost: false,
        });
    }

    /// Reserves the source before anything is awaited, so that two commits cannot pass each other.
    pub(super) fn begin(&self, staged: &v1::Ref, origin: Origin) -> Result<Turn, Earlier> {
        let source = source_key(origin.source.as_ref());
        if source.is_none() {
            tracing::warn!(manifest_id = %staged.id, "a commit names no source, so earlier ones from there are not looked for");
        }
        let mut state = self.0.lock();
        if state.outdated.contains(&staged.id) {
            return Err(Earlier::Committed);
        }
        let is_near =
            |c: &OpenCommit| c.staged.id == staged.id || (source.is_some() && c.source == source);
        if state.open.iter().any(|c| c.turn.is_some() && is_near(c)) {
            return Err(Earlier::Running);
        }
        state.last_turn += 1;
        let number = state.last_turn;
        let known = state.open.iter_mut().find(|c| c.staged.id == staged.id);
        let has_open_attempt = known.is_some();
        match known {
            Some(commit) => {
                commit.staged = staged.clone();
                commit.turn = Some(number);
            }
            None => state.open.push(OpenCommit {
                staged: staged.clone(),
                source,
                replaces: origin.replaces,
                turn: Some(number),
                was_lost: false,
            }),
        }
        Ok(Turn {
            sent: self.clone(),
            number,
            has_open_attempt,
        })
    }

    /// Records for good that `id` is committed. News of a lost commit outdates every preview of its source.
    pub(in crate::session) fn note_made(&self, id: &str, snapshot: &StoreSnapshot) {
        let mut state = self.0.lock();
        state.made.insert(id.to_owned());
        let Some(at) = state.open.iter().position(|c| c.staged.id == id) else {
            return;
        };
        let commit = state.open.remove(at);
        state.outdated.extend(commit.replaces);
        if commit.was_lost && commit.source.is_some() {
            let old = snapshot
                .import_manifests
                .iter()
                .filter(|(other, manifest)| {
                    let status = status_of(manifest);
                    *other != id
                        && source_key(manifest.source_ref.as_ref()) == commit.source
                        && matches!(
                            status,
                            Some(v1::ImportStatus::Previewed | v1::ImportStatus::Staged)
                        )
                });
            state.outdated.extend(old.map(|(other, _)| other.clone()));
        }
    }

    pub(super) fn note_cancelled(&self, id: &str) {
        self.0.lock().open.retain(|c| c.staged.id != id);
    }

    pub(in crate::session) fn is_made(&self, id: &str) -> bool {
        self.0.lock().made.contains(id)
    }

    pub(in crate::session) fn is_outdated(&self, id: &str) -> bool {
        self.0.lock().outdated.contains(id)
    }

    /// The original a replacement without an outcome stands in for.
    pub(in crate::session) fn original_of(&self, id: &str) -> Option<String> {
        let state = self.0.lock();
        let commit = state.open.iter().find(|c| c.staged.id == id)?;
        commit.replaces.clone()
    }

    fn others_of(&self, source: Option<&v1::Ref>, own: &str) -> Vec<v1::Ref> {
        let source = source_key(source);
        let state = self.0.lock();
        let near = state
            .open
            .iter()
            .filter(|c| c.source.is_some() && c.source == source && c.staged.id != own);
        near.map(|c| c.staged.clone()).collect()
    }
}

/// How calling a manifest off ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::session) enum CalledOff {
    Gone,
    Committed,
    Unknown,
}

impl ImportHost {
    /// Gives every other commit sent from `source` an outcome.
    pub(super) async fn end_earlier(
        &self,
        source: Option<&v1::Ref>,
        own: &str,
    ) -> Result<(), Earlier> {
        for staged in self.sent.others_of(source, own) {
            match self.call_off(staged).await {
                CalledOff::Gone => {}
                CalledOff::Committed => return Err(Earlier::Committed),
                CalledOff::Unknown => return Err(Earlier::Open),
            }
        }
        Ok(())
    }

    /// Cancels a manifest of ours, also when it has moved since `manifest_ref`. Only a definite answer counts, because a cancelled manifest refuses a commit that arrives later.
    pub(in crate::session) async fn call_off(&self, mut manifest_ref: v1::Ref) -> CalledOff {
        let id = manifest_ref.id.clone();
        for _ in 0..2 {
            let snapshot = self.snapshot();
            if self.sent.is_made(&id) || is_commit_recorded(&snapshot.activity, &id) {
                self.sent.note_made(&id, &snapshot);
                return CalledOff::Committed;
            }
            let end = self.discard(manifest_ref.clone()).await;
            if end.is_ok_and(|end| end.is_done()) {
                return CalledOff::Gone;
            }
            let listed = self.manifests().await;
            let Ok(Some(row)) = listed.as_ref().map(|listed| listed.get(&id).ok().flatten()) else {
                break;
            };
            match (status_of(row), row.r#ref.clone()) {
                (Some(v1::ImportStatus::Committed), _) => {
                    self.sent.note_made(&id, &self.snapshot());
                    return CalledOff::Committed;
                }
                (_, Some(current)) if current.revision != manifest_ref.revision => {
                    manifest_ref = current;
                }
                _ => break,
            }
        }
        tracing::warn!(manifest_id = %id, "a manifest could not be called off");
        CalledOff::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_its_own_guard_gives_a_source_back() {
        let sent = SentCommits::default();
        let manifest = |id: &str| v1::Ref {
            id: id.to_owned(),
            ..Default::default()
        };
        let origin = || Origin {
            source: Some(manifest("/history")),
            replaces: None,
        };
        let begin = |id: &str| sent.begin(&manifest(id), origin());
        let first = begin("a").expect("free");
        // The journal proves it while its call is still awaited, and the same manifest is tried again.
        sent.note_made("a", &StoreSnapshot::default());
        let second = begin("a").expect("nothing is open");
        drop(first);
        assert_eq!(begin("b").err(), Some(Earlier::Running));
        drop(second);
        assert!(begin("b").is_ok());
    }
}
