//! Workspace discovery of one session: the local scan and the saved imports, then a preview of each new source.

use akort_client::{Command, PendingCommand, PendingPhase};
use gpui::{App, Context, WeakEntity};

use crate::v1;
use akort_ui_session::session::{DesktopSession, PreviewEnd};

use super::model::{ImportSourceKind, build_import_source_ref};
use super::scan::{
    cached_detected_sources, cached_failed_sources, ensure_discovery_scan, scan_pending,
};
use super::state::{
    bind_session_scope, invalidate_discovery_caches, settle_session_selection, ui_state,
};
use super::workspace_data::{has_refused_folder_import, is_active_import_status};
use super::workspace_ops::{manifest_matches_source, unpreviewed_local_sources};
use run::{DiscoveryRun, SOURCES, SourcePlan, T3_CODE};

mod manual;
mod run;

pub(super) use manual::{
    manual_preview_refusal, preview_manually, read_items_manually, restage_refusal,
};
pub use run::{DiscoveryProgress, DiscoverySource, DiscoveryStatus};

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
    let mut progress = match session.is_shadow() {
        true => DiscoveryProgress::complete(),
        false => run_mut(cx).progress(),
    };
    progress.saved_imports_failed |= has_refused_folder_import(session);
    progress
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
        hydrate_shadow_imports(session, cx);
    } else {
        advance(session, cx);
    }
}

/// Runs discovery again: rescans, rereads every manifest's items and retries failed sources.
pub(super) fn restart_discovery(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    if session.is_workspace_import_busy() {
        tracing::warn!("ignored a workspace rescan while an import runs");
        return;
    }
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
    if run_mut(cx).can_list() {
        list_saved_imports(session, cx);
    }
    if run_mut(cx).can_plan_sources() {
        let has_strays = !stray_previews(session, cx).is_empty();
        run_mut(cx).note_strays(has_strays);
        let plans = plan_sources(session, cx);
        let previews = run_mut(cx).plan_sources(plans);
        start_previews(previews, cx);
    }
    if run_mut(cx).is_settled() {
        settle_session_selection(session, cx);
    }
}

fn advance_local_scan(cx: &mut Context<DesktopSession>) {
    if run_mut(cx).local.is_finished() {
        return;
    }
    if scan_pending(cx) {
        ensure_discovery_scan(cx);
        run_mut(cx).local = DiscoveryStatus::Scanning;
        return;
    }
    let st = ui_state(cx);
    let is_scan_lost = st.scan_failed;
    let found = st.discovered.as_ref();
    let is_incomplete = found.is_some_and(|found| found.is_repos_incomplete);
    let run = run_mut(cx);
    run.is_scan_lost = is_scan_lost;
    run.local = DiscoveryStatus::from_ok(!is_scan_lost && !is_incomplete);
}

/// Previews without an answer that this session did not send, such as those of an earlier app run.
fn stray_previews(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Vec<PendingCommand> {
    let run = run_mut(cx);
    let snapshot = session.store.snapshot();
    let previews = snapshot.pending.values().filter(|row| {
        row.method == "preview_import"
            && row.phase != PendingPhase::Accepted
            && !run.accounts_for(&row.client_request_id)
    });
    previews.cloned().collect()
}

/// Lists only once the outcome of every stray preview is known, or cannot be learned in time.
fn list_saved_imports(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let strays = stray_previews(session, cx);
    let unanswered: Vec<_> = strays
        .iter()
        .filter(|row| row.phase == PendingPhase::Unknown)
        .map(|row| row.client_request_id.clone())
        .collect();
    if !unanswered.is_empty() && run_mut(cx).begin_resolving() {
        resolve_strays(unanswered, cx);
        return;
    }
    let run = run_mut(cx);
    run.note_strays(!strays.is_empty());
    if run.begin_saved_imports() {
        read_saved_imports(cx);
    }
}

fn resolve_strays(ids: Vec<String>, cx: &mut Context<DesktopSession>) {
    defer_on_session(cx, move |session, cx| {
        let on_ended = |_: &mut DesktopSession, cx: &mut Context<_>| {
            run_mut(cx).resolver_ended();
        };
        session.resolve_previews_then(ids, cx, on_ended, |session, cx| {
            run_mut(cx).resolver_settled();
            advance(session, cx);
            cx.notify();
        });
    });
}

fn read_saved_imports(cx: &mut Context<DesktopSession>) {
    let generation = run_mut(cx).generation;
    defer_on_session(cx, move |session, cx| {
        session.refresh_imports_then(cx, move |session, result, cx| {
            let run = run_mut(cx);
            run.read_ended();
            let is_current = generation == run.generation;
            match result {
                _ if !is_current => {}
                Ok(is_complete) => read_manifest_items(session, is_complete, cx),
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

fn read_manifest_items(
    session: &mut DesktopSession,
    is_complete: bool,
    cx: &mut Context<DesktopSession>,
) {
    if !is_complete {
        tracing::warn!("workspace discovery got only a part of the saved imports");
    }
    let run = run_mut(cx);
    let (generation, reload) = (run.generation, run.reload_items);
    let unread = take_unread_manifests(session, reload, cx);
    let ids = unread.iter().map(|manifest| manifest.id.clone()).collect();
    run_mut(cx).saved_imports_listed(generation, is_complete, ids);
    for manifest_ref in unread {
        let manifest_id = manifest_ref.id.clone();
        session.refresh_import_items_then(manifest_ref, cx, move |session, result, cx| {
            if let Err(error) = &result {
                tracing::warn!(source = %manifest_id, %error, "workspace discovery could not read an import's items");
            }
            run_mut(cx).read_ended();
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
    let unchecked = cached_failed_sources(cx);
    let unpreviewed = unpreviewed_local_sources(session, cx);
    let run = run_mut(cx);
    let mut active = session.import_manifests();
    active.retain(|manifest| is_active_import_status(manifest.status));
    let unread: Vec<_> = active
        .into_iter()
        .filter(|manifest| {
            let manifest_ref = manifest.r#ref.as_ref();
            manifest_ref.is_some_and(|r| run.failed_items.contains(&r.id))
        })
        .collect();
    let plan = |index: usize| {
        let (kind, label) = SOURCES[index];
        let failed = |error: &str| {
            tracing::warn!(source = label, error, "workspace discovery failed");
            SourcePlan::Finished(DiscoveryStatus::Failed)
        };
        if run.is_scan_lost {
            return failed("the local scan failed, so the source is unknown");
        }
        if unchecked.contains(&kind) {
            return failed("its folder could not be checked");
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
        let is_covered = run.saved != DiscoveryStatus::Failed && !unpreviewed.contains(source);
        let env_id = &session.snapshot.environment_id;
        let source_ref = build_import_source_ref(kind, &source.full_path, env_id);
        let lost = source_ref.as_ref().ok().and_then(|r| run.lost_preview(r));
        let refusal = run.preview_refusal(index);
        // A listed import may be an older one, so only the host's answer to an unanswered request settles it.
        if is_covered && (lost.is_none() || refusal.is_some()) {
            return SourcePlan::Finished(DiscoveryStatus::Done);
        }
        if let Some(refusal) = refusal {
            return failed(refusal);
        }
        let command = source_ref
            .and_then(|r| lost.map_or_else(|| session.import_preview_command(r).map(Box::new), Ok));
        match command {
            Ok(command) => SourcePlan::Preview(command),
            Err(error) => failed(&error),
        }
    };
    let mut is_t3_previewed = false;
    std::array::from_fn(|index| {
        if is_t3_previewed || !run.can_plan(index) {
            return SourcePlan::Deferred;
        }
        let planned = plan(index);
        is_t3_previewed = index == T3_CODE && matches!(planned, SourcePlan::Preview(_));
        planned
    })
}

fn start_previews(previews: Vec<(usize, Command)>, cx: &mut Context<DesktopSession>) {
    if previews.is_empty() {
        return;
    }
    let generation = run_mut(cx).generation;
    defer_on_session(cx, move |session, cx| {
        for (index, command) in previews {
            let on_ended =
                move |session: &mut DesktopSession, end: PreviewEnd, cx: &mut Context<_>| {
                    run_mut(cx).preview_ended(generation, index, end);
                    advance(session, cx);
                };
            session.preview_import_then(command, cx, on_ended, move |session, result, cx| {
                if let Err(error) = &result {
                    tracing::warn!(source = SOURCES[index].1, %error, "workspace discovery failed");
                }
                run_mut(cx).preview_settled(generation, index, result.is_ok());
                run_mut(cx).source_settled(generation, index, result.is_ok());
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

fn hydrate_shadow_imports(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    if !session.import_manifests().is_empty() {
        let unread = take_unread_manifests(session, false, cx);
        if !unread.is_empty() {
            defer_on_session(cx, move |session, cx| {
                for manifest_ref in unread {
                    session.refresh_import_items(manifest_ref, cx);
                }
            });
        }
    } else if ui_state(cx).initial_refreshed_sessions.insert(session_id) {
        defer_on_session(cx, |session, cx| session.refresh_imports(cx));
    }
}

#[cfg(test)]
#[path = "discovery_tests.rs"]
pub(super) mod tests;
