//! Workspace discovery of one session: the local scan and the saved imports, then a preview of each new source.

use std::collections::HashSet;

use gpui::{App, Context, WeakEntity};

use crate::v1;
use akort_ui_session::session::DesktopSession;

use super::model::{ImportSourceKind, build_import_source_ref};
use super::scan::{cached_detected_sources, ensure_discovery_scan, scan_pending};
use super::state::{
    bind_session_scope, invalidate_discovery_caches, settle_session_selection, ui_state,
};
use super::workspace_data::is_active_import_status;
use super::workspace_ops::{manifest_matches_source, unpreviewed_local_sources};

const LOCAL_LABEL: &str = "Local repos";
const SAVED_LABEL: &str = "Saved imports";
const SOURCES: [(ImportSourceKind, &str); 3] = [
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
    fn is_finished(self) -> bool {
        matches!(self, Self::Done | Self::NotFound | Self::Failed)
    }

    fn from_ok(ok: bool) -> Self {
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
    fn complete() -> Self {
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
enum SourcePlan {
    Finished(DiscoveryStatus),
    Preview(v1::Ref),
}

/// The transitions of one session's discovery, without its RPCs.
#[derive(Debug, Default)]
struct DiscoveryRun {
    generation: u64,
    reload_items: bool,
    local: DiscoveryStatus,
    saved: DiscoveryStatus,
    loading_items: HashSet<String>,
    failed_items: HashSet<String>,
    sources: [DiscoveryStatus; SOURCES.len()],
    /// Counts older runs too: their manifests must exist before this run lists the saved imports.
    previews_in_flight: usize,
}

impl DiscoveryRun {
    fn restart(&mut self) {
        *self = Self {
            generation: self.generation + 1,
            reload_items: true,
            previews_in_flight: self.previews_in_flight,
            ..Self::default()
        };
    }

    fn begin_saved_imports(&mut self) -> bool {
        let ready = self.saved == DiscoveryStatus::Pending && self.previews_in_flight == 0;
        if ready {
            self.saved = DiscoveryStatus::Scanning;
        }
        ready
    }

    fn saved_imports_failed(&mut self, generation: u64) {
        if generation == self.generation {
            self.saved = DiscoveryStatus::Failed;
        }
    }

    fn saved_imports_listed(&mut self, generation: u64, loading: HashSet<String>) {
        if generation == self.generation {
            self.loading_items = loading;
            self.finish_items();
        }
    }

    fn items_settled(&mut self, generation: u64, manifest_id: String, ok: bool) {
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

    fn can_plan_sources(&self) -> bool {
        self.local.is_finished()
            && self.saved.is_finished()
            && self.sources.contains(&DiscoveryStatus::Pending)
    }

    /// Returns the previews to start.
    fn plan_sources(&mut self, plans: [SourcePlan; SOURCES.len()]) -> Vec<(usize, v1::Ref)> {
        let mut previews = Vec::new();
        for (index, plan) in plans.into_iter().enumerate() {
            self.sources[index] = match plan {
                SourcePlan::Finished(status) => status,
                SourcePlan::Preview(source_ref) => {
                    previews.push((index, source_ref));
                    DiscoveryStatus::Scanning
                }
            };
        }
        self.previews_in_flight += previews.len();
        previews
    }

    fn preview_settled(&mut self, generation: u64, index: usize, ok: bool) {
        self.previews_in_flight = self.previews_in_flight.saturating_sub(1);
        if generation == self.generation {
            self.sources[index] = DiscoveryStatus::from_ok(ok);
        }
    }

    fn steps(&self) -> impl Iterator<Item = DiscoveryStatus> {
        [self.local, self.saved].into_iter().chain(self.sources)
    }

    fn is_settled(&self) -> bool {
        self.steps().all(DiscoveryStatus::is_finished)
    }

    fn progress(&self) -> DiscoveryProgress {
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

pub(super) struct SessionDiscovery {
    session: WeakEntity<DesktopSession>,
    run: DiscoveryRun,
}

fn run_mut<'a>(cx: &'a mut Context<DesktopSession>) -> &'a mut DiscoveryRun {
    let session = cx.weak_entity();
    let entry = ui_state(cx).discovery.entry(session.entity_id());
    let found = entry.or_insert_with(|| SessionDiscovery {
        session,
        run: DiscoveryRun::default(),
    });
    &mut found.run
}

pub(super) fn discovery_progress(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> DiscoveryProgress {
    if session.is_shadow() {
        return DiscoveryProgress::complete();
    }
    run_mut(cx).progress()
}

/// Everything that can be listed is listed, or has failed.
pub(super) fn discovery_settled(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> bool {
    session.is_shadow() || run_mut(cx).is_settled()
}

/// Starts whatever discovery needs next; views call it on every render.
pub(crate) fn drive_discovery(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    bind_session_scope(cx.entity_id(), cx);
    if session.is_shadow() {
        ensure_discovery_scan(cx);
        hydrate_shadow_imports(session, cx);
    } else {
        advance(session, cx);
    }
}

/// Runs discovery again: rescans, rereads every manifest's items and retries failed sources.
pub(super) fn restart_discovery(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    invalidate_discovery_caches(session_id, cx);
    if session.is_shadow() {
        session.refresh_imports(cx);
        for manifest_ref in take_unread_manifests(session, true, cx) {
            session.refresh_import_items(manifest_ref, cx);
        }
    } else {
        run_mut(cx).restart();
        let st = ui_state(cx);
        if st.active_session_id == Some(session_id) {
            st.selection_initialized = false;
        }
        drive_discovery(session, cx);
    }
    cx.notify();
}

/// Lets every live session that waited for the scan go on, whether or not it is on screen.
pub(super) fn resume_after_scan(cx: &mut App) {
    let sessions = &mut ui_state(cx).discovery;
    sessions.retain(|_, found| found.session.upgrade().is_some());
    let waiting: Vec<_> = sessions
        .values()
        .filter(|found| !found.run.local.is_finished())
        .filter_map(|found| found.session.upgrade())
        .collect();
    for session in waiting {
        session.update(cx, |session, cx| {
            advance(session, cx);
            cx.notify();
        });
    }
}

fn advance(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    advance_local_scan(cx);
    if run_mut(cx).begin_saved_imports() {
        read_saved_imports(cx);
    }
    if run_mut(cx).can_plan_sources() {
        let plans = plan_sources(session, cx);
        let previews = run_mut(cx).plan_sources(plans);
        start_previews(previews, cx);
    }
    if run_mut(cx).is_settled() {
        settle_session_selection(session, cx);
        hydrate_new_manifests(session, cx);
    }
}

fn advance_local_scan(cx: &mut Context<DesktopSession>) {
    if run_mut(cx).local.is_finished() {
        return;
    }
    let status = if scan_pending(cx) {
        ensure_discovery_scan(cx);
        DiscoveryStatus::Scanning
    } else {
        DiscoveryStatus::from_ok(!ui_state(cx).scan_failed)
    };
    run_mut(cx).local = status;
}

fn read_saved_imports(cx: &mut Context<DesktopSession>) {
    let generation = run_mut(cx).generation;
    defer_on_session(cx, move |session, cx| {
        session.refresh_imports_then(cx, move |session, result, cx| {
            if generation != run_mut(cx).generation {
                return;
            }
            match result {
                Ok(()) => read_manifest_items(session, cx),
                Err(error) => {
                    tracing::warn!(source = "saved imports", %error, "workspace discovery failed");
                    run_mut(cx).saved_imports_failed(generation);
                }
            }
            advance(session, cx);
            cx.notify();
        });
    });
}

fn read_manifest_items(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let run = run_mut(cx);
    let (generation, reload) = (run.generation, run.reload_items);
    let unread = take_unread_manifests(session, reload, cx);
    let ids = unread.iter().map(|manifest| manifest.id.clone()).collect();
    run_mut(cx).saved_imports_listed(generation, ids);
    for manifest_ref in unread {
        let manifest_id = manifest_ref.id.clone();
        session.refresh_import_items_then(manifest_ref, cx, move |session, result, cx| {
            if let Err(error) = &result {
                tracing::warn!(source = %manifest_id, %error, "workspace discovery could not read an import's items");
            }
            run_mut(cx).items_settled(generation, manifest_id, result.is_ok());
            advance(session, cx);
            cx.notify();
        });
    }
}

/// Every preview makes a new manifest, so a source is previewed only when none can cover it.
fn plan_sources(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> [SourcePlan; SOURCES.len()] {
    let detected = cached_detected_sources(cx);
    let unpreviewed = unpreviewed_local_sources(session, cx);
    let run = run_mut(cx);
    let unread: Vec<_> = session
        .import_manifests()
        .into_iter()
        .filter(|manifest| is_active_import_status(manifest.status))
        .filter(|manifest| {
            let manifest_ref = manifest.r#ref.as_ref();
            manifest_ref.is_some_and(|r| run.failed_items.contains(&r.id))
        })
        .collect();
    SOURCES.map(|(kind, label)| {
        let failed = |error: &str| {
            tracing::warn!(source = label, error, "workspace discovery failed");
            SourcePlan::Finished(DiscoveryStatus::Failed)
        };
        if run.local == DiscoveryStatus::Failed {
            return failed("the local scan failed, so the source is unknown");
        }
        let found = detected.iter().find(|source| source.kind == kind);
        let is_unread = unread.iter().any(|manifest| match found {
            Some(source) => manifest_matches_source(manifest, source),
            None => {
                let source_ref = manifest.source_ref.as_ref();
                source_ref.and_then(|r| ImportSourceKind::from_ref_kind(&r.kind)) == Some(kind)
            }
        });
        if is_unread {
            return failed("the items of its saved import could not be read");
        }
        let Some(source) = found else {
            return SourcePlan::Finished(DiscoveryStatus::NotFound);
        };
        if run.saved == DiscoveryStatus::Failed {
            return failed("the saved imports could not be read");
        }
        if !unpreviewed.contains(source) {
            return SourcePlan::Finished(DiscoveryStatus::Done);
        }
        match build_import_source_ref(kind, &source.full_path, &session.snapshot.environment_id) {
            Ok(source_ref) => SourcePlan::Preview(source_ref),
            Err(error) => failed(&error),
        }
    })
}

fn start_previews(previews: Vec<(usize, v1::Ref)>, cx: &mut Context<DesktopSession>) {
    if previews.is_empty() {
        return;
    }
    let generation = run_mut(cx).generation;
    defer_on_session(cx, move |session, cx| {
        for (index, source_ref) in previews {
            session.preview_import_then(source_ref, cx, move |session, result, cx| {
                if let Err(error) = &result {
                    tracing::warn!(source = SOURCES[index].1, %error, "workspace discovery failed");
                }
                run_mut(cx).preview_settled(generation, index, result.is_ok());
                advance(session, cx);
                cx.notify();
            });
        }
    });
}

/// Views drive discovery while they render, so its requests start afterwards.
fn defer_on_session(
    cx: &mut Context<DesktopSession>,
    start: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>) + 'static,
) {
    let session = cx.weak_entity();
    cx.defer(move |cx| {
        if let Some(session) = session.upgrade() {
            session.update(cx, start);
        }
    });
}

/// The manifests whose items this session has not asked for yet, or all of them on `reload`.
fn take_unread_manifests(
    session: &DesktopSession,
    reload: bool,
    cx: &mut Context<DesktopSession>,
) -> Vec<v1::Ref> {
    let session_id = cx.entity_id();
    let requested = &mut ui_state(cx).hydrated_manifests;
    session
        .import_manifests()
        .into_iter()
        .filter_map(|manifest| Some((manifest.r#ref.clone()?, manifest.item_count)))
        .filter(|(manifest_ref, item_count)| {
            let unread = *item_count > 0 && session.import_items(&manifest_ref.id).is_empty();
            (reload || unread)
                && (requested.insert((session_id, manifest_ref.id.clone())) || reload)
        })
        .map(|(manifest_ref, _)| manifest_ref)
        .collect()
}

/// Reads the items of manifests that arrived on their own, such as from another device.
fn hydrate_new_manifests(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let unread = take_unread_manifests(session, false, cx);
    if unread.is_empty() {
        return;
    }
    defer_on_session(cx, move |session, cx| {
        for manifest_ref in unread {
            session.refresh_import_items(manifest_ref, cx);
        }
    });
}

fn hydrate_shadow_imports(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    if !session.import_manifests().is_empty() {
        hydrate_new_manifests(session, cx);
    } else if ui_state(cx).initial_refreshed_sessions.insert(session_id) {
        defer_on_session(cx, |session, cx| session.refresh_imports(cx));
    }
}

#[cfg(test)]
#[path = "discovery_tests.rs"]
pub(super) mod tests;
