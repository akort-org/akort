//! The state machine of one session's discovery: what is known, and which previews may start.

use std::collections::HashSet;

use akort_client::Command;

use super::super::model::ImportSourceKind;
use crate::v1;

const LOCAL_LABEL: &str = "Local repos";
const SAVED_LABEL: &str = "Saved imports";
pub(super) const SOURCES: [(ImportSourceKind, &str); 3] = [
    (ImportSourceKind::T3Code, "T3 Code"),
    (ImportSourceKind::ClaudeCode, "Claude Code"),
    (ImportSourceKind::Codex, "Codex"),
];
/// The local scan, the saved imports and every source, whether present or not.
const TOTAL_STEPS: usize = 2 + SOURCES.len();

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DiscoveryStatus {
    #[default]
    Pending,
    Scanning,
    Done,
    NotFound,
    Failed,
}

impl DiscoveryStatus {
    pub(super) fn is_finished(self) -> bool {
        matches!(self, Self::Done | Self::NotFound | Self::Failed)
    }

    pub(super) fn from_ok(ok: bool) -> Self {
        if ok { Self::Done } else { Self::Failed }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoverySource {
    pub label: &'static str,
    pub status: DiscoveryStatus,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryProgress {
    pub completed_steps: usize,
    pub total_steps: usize,
    pub sources: Vec<DiscoverySource>,
    /// The saved imports, or the items of one, could not be read; they are a step, not one of `sources`.
    pub saved_imports_failed: bool,
}

impl DiscoveryProgress {
    /// Shadow sessions have nothing to discover on this machine.
    pub(super) fn complete() -> Self {
        DiscoveryRun {
            local: DiscoveryStatus::Done,
            saved: DiscoveryStatus::Done,
            sources: [DiscoveryStatus::Done; SOURCES.len()],
            ..DiscoveryRun::default()
        }
        .progress()
    }

    pub fn fraction(&self) -> f32 {
        if self.total_steps == 0 {
            return 0.0;
        }
        self.completed_steps as f32 / self.total_steps as f32
    }

    pub fn checked_sources(&self) -> usize {
        self.sources
            .iter()
            .filter(|source| source.status.is_finished())
            .count()
    }

    pub fn failed_labels(&self) -> Vec<&'static str> {
        self.sources
            .iter()
            .filter(|source| source.status == DiscoveryStatus::Failed)
            .map(|source| source.label)
            .chain(self.saved_imports_failed.then_some(SAVED_LABEL))
            .collect()
    }
}

/// How the last phase treats one source.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum SourcePlan {
    Finished(DiscoveryStatus),
    Preview(Box<Command>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewAnswer {
    Awaited,
    /// Still running past its deadline: it may make a manifest at any time.
    Overdue,
    /// It ended without a receipt; only the same command can be sent again without risking a second manifest.
    Lost,
}

/// Holds a source while the outcome of its preview is unknown.
#[derive(Debug)]
struct Reservation {
    generation: u64,
    command: Box<Command>,
    answer: PreviewAnswer,
}

/// The transitions of one session's discovery, without its RPCs.
#[derive(Debug, Default)]
pub(super) struct DiscoveryRun {
    pub(super) generation: u64,
    pub(super) reload_items: bool,
    pub(super) local: DiscoveryStatus,
    /// The local scan gave no result at all, so no source can be judged.
    pub(super) is_scan_lost: bool,
    pub(super) saved: DiscoveryStatus,
    is_list_capped: bool,
    loading_items: HashSet<String>,
    pub(super) failed_items: HashSet<String>,
    pub(super) sources: [DiscoveryStatus; SOURCES.len()],
    /// Kept across runs, until each preview's outcome is known.
    reservations: [Option<Reservation>; SOURCES.len()],
    /// Sources whose preview was still running when this run began to list, so the list may lack its manifest.
    unlisted: [bool; SOURCES.len()],
}

impl DiscoveryRun {
    pub(super) fn restart(&mut self) {
        *self = Self {
            generation: self.generation + 1,
            reload_items: true,
            reservations: std::mem::take(&mut self.reservations),
            ..Self::default()
        };
    }

    fn answer(&self, index: usize) -> Option<PreviewAnswer> {
        self.reservations[index].as_ref().map(|held| held.answer)
    }

    pub(super) fn is_preview_awaited(&self) -> bool {
        (0..SOURCES.len()).any(|index| self.answer(index) == Some(PreviewAnswer::Awaited))
    }

    pub(super) fn begin_saved_imports(&mut self) -> bool {
        let ready = self.saved == DiscoveryStatus::Pending && !self.is_preview_awaited();
        if ready {
            self.saved = DiscoveryStatus::Scanning;
            self.unlisted = std::array::from_fn(|i| self.answer(i) == Some(PreviewAnswer::Overdue));
        }
        ready
    }

    pub(super) fn saved_imports_failed(&mut self, generation: u64) {
        if generation == self.generation {
            self.saved = DiscoveryStatus::Failed;
        }
    }

    pub(super) fn saved_imports_listed(
        &mut self,
        generation: u64,
        is_complete: bool,
        loading: HashSet<String>,
    ) {
        if generation == self.generation {
            self.is_list_capped = !is_complete;
            self.loading_items = loading;
            self.finish_items();
        }
    }

    pub(super) fn items_settled(&mut self, generation: u64, manifest_id: String, ok: bool) {
        if generation != self.generation || !self.loading_items.remove(&manifest_id) {
            return;
        }
        if !ok {
            self.failed_items.insert(manifest_id);
        }
        self.finish_items();
    }

    fn finish_items(&mut self) {
        if self.loading_items.is_empty() {
            self.saved = DiscoveryStatus::Done;
        }
    }

    pub(super) fn can_plan_sources(&self) -> bool {
        self.local.is_finished()
            && self.saved.is_finished()
            && self.sources.contains(&DiscoveryStatus::Pending)
    }

    /// Why no preview may start for a source that no listed manifest covers.
    pub(super) fn preview_refusal(&self, index: usize) -> Option<&'static str> {
        if self.saved == DiscoveryStatus::Failed {
            Some("the saved imports could not be read")
        } else if self.unlisted[index] || self.answer(index) == Some(PreviewAnswer::Overdue) {
            Some("an earlier preview may still add its import")
        } else if self.is_list_capped {
            Some("the list of saved imports stopped early and may lack its import")
        } else {
            None
        }
    }

    /// The command of an earlier preview of `source_ref` that ended without a receipt.
    pub(super) fn lost_preview(&self, index: usize, source_ref: &v1::Ref) -> Option<Box<Command>> {
        let held = self.reservations[index].as_ref()?;
        let is_same = matches!(&*held.command, Command::PreviewImport(request)
            if request.source_ref.as_ref() == Some(source_ref));
        (held.answer == PreviewAnswer::Lost && is_same).then(|| held.command.clone())
    }

    /// Returns the previews to start.
    pub(super) fn plan_sources(
        &mut self,
        plans: [SourcePlan; SOURCES.len()],
    ) -> Vec<(usize, Command)> {
        let mut previews = Vec::new();
        for (index, plan) in plans.into_iter().enumerate() {
            self.sources[index] = match plan {
                SourcePlan::Finished(status) => {
                    let is_covered = status == DiscoveryStatus::Done;
                    if is_covered && self.answer(index) == Some(PreviewAnswer::Lost) {
                        self.reservations[index] = None;
                    }
                    status
                }
                SourcePlan::Preview(command) => {
                    previews.push((index, (*command).clone()));
                    self.reservations[index] = Some(Reservation {
                        generation: self.generation,
                        command,
                        answer: PreviewAnswer::Awaited,
                    });
                    DiscoveryStatus::Scanning
                }
            };
        }
        previews
    }

    fn reservation_of(&mut self, generation: u64, index: usize) -> Option<&mut Reservation> {
        let held = self.reservations[index].as_mut();
        held.filter(|held| held.generation == generation)
    }

    /// The preview itself is over, however late; a receipt frees its source.
    pub(super) fn preview_ended(&mut self, generation: u64, index: usize, is_answered: bool) {
        let Some(held) = self.reservation_of(generation, index) else {
            return;
        };
        held.answer = PreviewAnswer::Lost;
        if is_answered {
            self.reservations[index] = None;
        }
    }

    /// Nobody waits for the preview any longer, whether or not it is over.
    pub(super) fn preview_settled(&mut self, generation: u64, index: usize, ok: bool) {
        if let Some(held) = self.reservation_of(generation, index)
            && held.answer == PreviewAnswer::Awaited
        {
            held.answer = PreviewAnswer::Overdue;
        }
        if generation == self.generation {
            self.sources[index] = DiscoveryStatus::from_ok(ok);
        }
    }

    /// Its cards would appear on their own after the reveal; only an explicit retry reads it again.
    pub(super) fn withholds(&self, manifest: &v1::ImportManifest) -> bool {
        let id = manifest.r#ref.as_ref().map(|r| r.id.as_str());
        let source_ref = manifest.source_ref.as_ref();
        let kind = source_ref.and_then(|r| ImportSourceKind::from_ref_kind(&r.kind));
        id.is_some_and(|id| self.failed_items.contains(id))
            || SOURCES
                .iter()
                .zip(self.sources)
                .any(|((source, _), status)| {
                    status == DiscoveryStatus::Failed && kind == Some(*source)
                })
    }

    fn steps(&self) -> impl Iterator<Item = DiscoveryStatus> {
        [self.local, self.saved].into_iter().chain(self.sources)
    }

    pub(super) fn is_settled(&self) -> bool {
        self.steps().all(DiscoveryStatus::is_finished)
    }

    pub(super) fn progress(&self) -> DiscoveryProgress {
        let mut sources = vec![DiscoverySource {
            label: LOCAL_LABEL,
            status: self.local,
        }];
        sources.extend(
            SOURCES
                .iter()
                .zip(self.sources)
                .map(|((_, label), status)| DiscoverySource { label, status }),
        );
        DiscoveryProgress {
            completed_steps: self.steps().filter(|step| step.is_finished()).count(),
            total_steps: TOTAL_STEPS,
            sources,
            saved_imports_failed: self.saved == DiscoveryStatus::Failed
                || !self.failed_items.is_empty(),
        }
    }
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
