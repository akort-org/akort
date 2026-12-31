//! The state machine of one session's discovery: what is known, and which previews may start.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use akort_client::Command;
use akort_ui_session::session::PreviewEnd;

use super::super::model::ImportSourceKind;
use crate::v1;
use akort_proto::strip_windows_verbatim_drive;

const LOCAL_LABEL: &str = "Local repos";
const SAVED_LABEL: &str = "Saved imports";
pub(super) const SOURCES: [(ImportSourceKind, &str); 3] = [
    (ImportSourceKind::T3Code, "T3 Code"),
    (ImportSourceKind::ClaudeCode, "Claude Code"),
    (ImportSourceKind::Codex, "Codex"),
];
/// Its preview tells the host which sessions of the other sources it owns, so those wait for it.
pub(super) const T3_CODE: usize = 0;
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
    /// The saved imports, or the items of one, could not be read or were refused; they are a step, not one of `sources`.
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
    /// Not decided now, so the source keeps its status and sends nothing.
    Deferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewAnswer {
    Awaited,
    /// The host answered in time; its import is being read.
    Reading,
    /// Still running past its deadline: it may make a manifest at any time.
    Overdue,
}

/// The request that finds out what became of previews this session did not send.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Resolver {
    #[default]
    Idle,
    Awaited,
    Overdue,
}

/// Holds a source from its preview until its import is read, or its outcome is known.
#[derive(Debug)]
struct Reservation {
    generation: u64,
    command: Box<Command>,
    answer: PreviewAnswer,
}

fn request_id(command: &Command) -> Option<String> {
    Some(command.meta()?.client_request_id.clone())
}

/// Whether the host reads the same folder for both. It compares path components too, so `/x/./y/` is `/x/y`.
fn is_same_source(a: &v1::Ref, b: &v1::Ref) -> bool {
    let folder = |r: &v1::Ref| -> PathBuf {
        Path::new(strip_windows_verbatim_drive(&r.id))
            .components()
            .collect()
    };
    let kind = |r: &v1::Ref| ImportSourceKind::from_ref_kind(&r.kind);
    kind(a) == kind(b) && folder(a) == folder(b)
}

fn previews(command: &Command, source_ref: &v1::Ref) -> bool {
    matches!(command, Command::PreviewImport(request)
        if request.source_ref.as_ref().is_some_and(|sent| is_same_source(sent, source_ref)))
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
    /// Previews that ended without a receipt, kept across runs: only the same command can be sent again without risking a second manifest.
    lost: Vec<Command>,
    /// Sources with an import that this run's list may lack.
    unlisted: [bool; SOURCES.len()],
    /// Reads of this and older runs that could still store rows.
    reads: usize,
    resolver: Resolver,
    /// This run has asked for the outcome of stray previews.
    has_resolved: bool,
    /// A preview nobody accounts for was unanswered when this run listed, or later.
    has_strays: bool,
    /// Request IDs of previews that make no import of any of `SOURCES`.
    unrelated: HashSet<String>,
}

impl DiscoveryRun {
    pub(super) fn restart(&mut self) {
        *self = Self {
            generation: self.generation + 1,
            reload_items: true,
            reservations: std::mem::take(&mut self.reservations),
            lost: std::mem::take(&mut self.lost),
            reads: self.reads,
            resolver: self.resolver,
            unrelated: std::mem::take(&mut self.unrelated),
            ..Self::default()
        };
    }

    fn answer(&self, index: usize) -> Option<PreviewAnswer> {
        self.reservations[index].as_ref().map(|held| held.answer)
    }

    pub(super) fn is_preview_awaited(&self) -> bool {
        let on_time = [PreviewAnswer::Awaited, PreviewAnswer::Reading];
        (0..SOURCES.len()).any(|index| self.answer(index).is_some_and(|a| on_time.contains(&a)))
    }

    /// Everything older that is bounded in time has ended, so nothing of it can show up after this run.
    pub(super) fn can_list(&self) -> bool {
        self.saved == DiscoveryStatus::Pending
            && self.reads == 0
            && self.resolver != Resolver::Awaited
            && !self.is_preview_awaited()
    }

    /// Once per run, and never while an older resolver still runs.
    pub(super) fn begin_resolving(&mut self) -> bool {
        let ready = self.can_list() && !self.has_resolved && self.resolver == Resolver::Idle;
        if ready {
            self.has_resolved = true;
            self.resolver = Resolver::Awaited;
        }
        ready
    }

    pub(super) fn resolver_ended(&mut self) {
        self.resolver = Resolver::Idle;
    }

    /// Nobody waits for the resolver any longer, whether or not it is over.
    pub(super) fn resolver_settled(&mut self) {
        if self.resolver == Resolver::Awaited {
            self.resolver = Resolver::Overdue;
        }
    }

    pub(super) fn note_strays(&mut self, has_strays: bool) {
        self.has_strays |= has_strays;
    }

    pub(super) fn note_unrelated(&mut self, command: &Command) {
        self.unrelated.extend(request_id(command));
    }

    pub(super) fn accounts_for(&self, id: &String) -> bool {
        let held = self.reservations.iter().flatten().map(|r| &*r.command);
        self.unrelated.contains(id)
            || held
                .chain(&self.lost)
                .any(|command| request_id(command).as_ref() == Some(id))
    }

    pub(super) fn begin_saved_imports(&mut self) -> bool {
        let ready = self.can_list();
        if ready {
            self.saved = DiscoveryStatus::Scanning;
            self.read_started();
            self.unlisted = std::array::from_fn(|i| self.answer(i) == Some(PreviewAnswer::Overdue));
        }
        ready
    }

    /// A bounded read outside the run's own steps begins, which the next run has to wait for.
    pub(super) fn read_started(&mut self) {
        self.reads += 1;
    }

    /// A read of any run is over: it cannot store rows any more.
    pub(super) fn read_ended(&mut self) {
        self.reads = self.reads.saturating_sub(1);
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
            self.reads += loading.len();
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
            && (0..SOURCES.len()).any(|index| self.can_plan(index))
    }

    /// Whether a source is still open and does not wait for the preview of T3 Code.
    pub(super) fn can_plan(&self, index: usize) -> bool {
        let is_held = index != T3_CODE && self.sources[T3_CODE] == DiscoveryStatus::Scanning;
        self.sources[index] == DiscoveryStatus::Pending && !is_held
    }

    /// Why no preview may start for a source that no listed manifest covers.
    pub(super) fn preview_refusal(&self, index: usize) -> Option<&'static str> {
        if self.saved == DiscoveryStatus::Failed {
            Some("the saved imports could not be read")
        } else if self.unlisted[index] || self.answer(index) == Some(PreviewAnswer::Overdue) {
            Some("an earlier preview may have an import that is not listed")
        } else if self.has_strays {
            Some("an earlier preview has no answer yet")
        } else if self.is_list_capped {
            Some("the list of saved imports stopped early and may lack its import")
        } else {
            None
        }
    }

    /// Why the user cannot preview this source now.
    pub(super) fn manual_refusal(&self, index: usize) -> Option<&'static str> {
        match self.answer(index) {
            Some(PreviewAnswer::Awaited | PreviewAnswer::Reading) => {
                Some("A preview of this source is already running")
            }
            Some(PreviewAnswer::Overdue) => {
                Some("An earlier preview of this source is still running")
            }
            _ if self.unlisted[index] => {
                Some("An earlier preview of this source is not listed yet. Refresh first")
            }
            _ => None,
        }
    }

    /// Every preview of a source holds it, whoever asked for it.
    pub(super) fn reserve(&mut self, index: usize, command: Box<Command>) {
        self.reservations[index] = Some(Reservation {
            generation: self.generation,
            command,
            answer: PreviewAnswer::Awaited,
        });
    }

    /// The command of an earlier preview of `source_ref` that ended without a receipt.
    pub(super) fn lost_preview(&self, source_ref: &v1::Ref) -> Option<Box<Command>> {
        let mut lost = self.lost.iter();
        lost.find(|command| previews(command, source_ref))
            .map(|command| Box::new(command.clone()))
    }

    /// Returns the previews to start; a source that cannot be planned now stays as it is.
    pub(super) fn plan_sources(
        &mut self,
        plans: [SourcePlan; SOURCES.len()],
    ) -> Vec<(usize, Command)> {
        let mut previews = Vec::new();
        for (index, plan) in plans.into_iter().enumerate() {
            if !self.can_plan(index) {
                continue;
            }
            self.sources[index] = match plan {
                SourcePlan::Deferred => continue,
                SourcePlan::Finished(status) => status,
                SourcePlan::Preview(command) => {
                    previews.push((index, (*command).clone()));
                    self.reserve(index, command);
                    DiscoveryStatus::Scanning
                }
            };
        }
        if self.sources[T3_CODE] == DiscoveryStatus::Failed && !previews.is_empty() {
            tracing::warn!(
                reason = "t3_preview_unavailable",
                count = previews.len(),
                "previewing the other sources without T3 Code"
            );
        }
        previews
    }

    fn reservation_of(&mut self, generation: u64, index: usize) -> Option<&mut Reservation> {
        let held = self.reservations[index].as_mut();
        held.filter(|held| held.generation == generation)
    }

    /// The preview itself is over, however late.
    pub(super) fn preview_ended(&mut self, generation: u64, index: usize, end: PreviewEnd) {
        let Some(held) = self.reservation_of(generation, index) else {
            return;
        };
        let was_overdue = held.answer == PreviewAnswer::Overdue;
        let command = held.command.clone();
        if end == PreviewEnd::Imported && !was_overdue {
            held.answer = PreviewAnswer::Reading;
        } else {
            self.reservations[index] = None;
        }
        self.lost
            .retain(|lost| request_id(lost) != request_id(&command));
        if end == PreviewEnd::Unanswered {
            self.lost.push(*command);
        }
        // Nobody reads the import of an overdue preview before the next run.
        self.unlisted[index] |= was_overdue && end == PreviewEnd::Imported;
    }

    /// Nobody waits for the preview any longer: its import was read, a step failed, or its deadline passed.
    pub(super) fn preview_settled(&mut self, generation: u64, index: usize, ok: bool) {
        let Some(held) = self.reservation_of(generation, index) else {
            return;
        };
        match held.answer {
            PreviewAnswer::Awaited => held.answer = PreviewAnswer::Overdue,
            PreviewAnswer::Reading => {
                self.reservations[index] = None;
                self.unlisted[index] |= !ok;
            }
            PreviewAnswer::Overdue => {}
        }
    }

    pub(super) fn source_settled(&mut self, generation: u64, index: usize, ok: bool) {
        if generation == self.generation {
            self.sources[index] = DiscoveryStatus::from_ok(ok);
        }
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
