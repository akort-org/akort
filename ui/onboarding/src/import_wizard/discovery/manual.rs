//! Previews the user asks for; they hold their source just like the automatic ones.

use gpui::Context;

use crate::v1;
use akort_ui_session::session::{DesktopSession, Failure, PreviewEnd};

use super::super::model::{ImportSourceKind, build_import_source_ref};
use super::run::SOURCES;
use super::{advance, discovery_settled, run_mut, stray_previews};

fn source_index(kind: ImportSourceKind) -> Option<usize> {
    SOURCES.iter().position(|(source, _)| *source == kind)
}

fn unanswered_preview_refusal(
    session: &DesktopSession,
    kind: ImportSourceKind,
    cx: &mut Context<DesktopSession>,
) -> Option<&'static str> {
    if session.is_shadow() {
        return None;
    }
    if !discovery_settled(session, cx) {
        return Some("Wait for the workspace scan to finish");
    }
    let index = source_index(kind)?;
    if let Some(refusal) = run_mut(cx).manual_refusal(index) {
        return Some(refusal);
    }
    let has_strays = !stray_previews(session, cx).is_empty();
    has_strays.then_some("An earlier preview has no answer yet. Refresh first")
}

/// Why a source of this kind cannot be previewed right now.
pub(in super::super) fn manual_preview_refusal(
    session: &DesktopSession,
    kind: ImportSourceKind,
    cx: &mut Context<DesktopSession>,
) -> Option<&'static str> {
    if session.is_shadow() {
        return None;
    }
    if !discovery_settled(session, cx) {
        return Some("Wait for the workspace scan to finish");
    }
    let _ = source_index(kind)?;
    if session.is_workspace_import_busy() {
        return Some("Wait for the workspace import to finish");
    }
    unanswered_preview_refusal(session, kind, cx)
}

/// Why an import batch cannot preview this source anew; a running history import only delays it.
pub(in super::super) fn restage_refusal(
    session: &DesktopSession,
    source_ref: &v1::Ref,
    cx: &mut Context<DesktopSession>,
) -> Option<&'static str> {
    let kind = ImportSourceKind::from_ref_kind(&source_ref.kind)?;
    unanswered_preview_refusal(session, kind, cx).or_else(|| {
        let is_lost = !session.is_shadow() && run_mut(cx).lost_preview(source_ref).is_some();
        is_lost.then_some(
            "An earlier preview of this source has no answer yet. Refresh, or preview it again",
        )
    })
}

/// Previews `path` now, or reports in `last_error` why not.
pub(in super::super) fn preview_manually(
    session: &mut DesktopSession,
    kind: ImportSourceKind,
    path: &str,
    cx: &mut Context<DesktopSession>,
) {
    match start_preview(session, kind, path, cx) {
        Ok(()) => {
            session.clear_last_error();
            cx.notify();
        }
        Err(error) => session.report_failure(Failure::shown(error), cx),
    }
}

/// Reads the items of the import the user opened.
pub(in super::super) fn read_items_manually(
    session: &mut DesktopSession,
    manifest_ref: v1::Ref,
    cx: &mut Context<DesktopSession>,
) {
    if session.is_shadow() {
        session.refresh_import_items(manifest_ref, cx);
        return;
    }
    run_mut(cx).read_started();
    session.refresh_import_items_then(manifest_ref, cx, read_manually_ended);
}

fn read_manually_ended(
    session: &mut DesktopSession,
    result: Result<(), String>,
    cx: &mut Context<DesktopSession>,
) {
    run_mut(cx).read_ended();
    if let Err(error) = result {
        session.report_failure(Failure::shown(error), cx);
    }
    advance(session, cx);
    cx.notify();
}

fn start_preview(
    session: &mut DesktopSession,
    kind: ImportSourceKind,
    path: &str,
    cx: &mut Context<DesktopSession>,
) -> Result<(), String> {
    if let Some(refusal) = manual_preview_refusal(session, kind, cx) {
        tracing::warn!(source = kind.label(), refusal, "ignored a manual preview");
        return Err(refusal.to_owned());
    }
    let source_ref = build_import_source_ref(kind, path, &session.snapshot.environment_id)?;
    if session.is_shadow() {
        session.preview_import(source_ref, cx);
        return Ok(());
    }
    let Some(index) = source_index(kind) else {
        let command = session.import_preview_command(source_ref)?;
        let run = run_mut(cx);
        run.note_unrelated(&command);
        run.read_started();
        session.preview_import_then(command, cx, |_, _, _| {}, read_manually_ended);
        return Ok(());
    };
    let command = match run_mut(cx).lost_preview(&source_ref) {
        Some(lost) => lost,
        None => Box::new(session.import_preview_command(source_ref)?),
    };
    let run = run_mut(cx);
    let generation = run.generation;
    run.reserve(index, command.clone());
    let on_ended = move |session: &mut DesktopSession, end: PreviewEnd, cx: &mut Context<_>| {
        run_mut(cx).preview_ended(generation, index, end);
        advance(session, cx);
    };
    session.preview_import_then(*command, cx, on_ended, move |session, result, cx| {
        run_mut(cx).preview_settled(generation, index, result.is_ok());
        if let Err(error) = result {
            session.report_failure(Failure::shown(error), cx);
        }
        advance(session, cx);
        cx.notify();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::super::model::ImportSourceKind;
    use super::{preview_manually, read_manually_ended};

    #[gpui::test]
    fn failed_manual_preview_logs_once_without_toast_and_clears_on_success(
        cx: &mut gpui::TestAppContext,
    ) {
        let session = akort_ui_session::test_support::test_session(cx, false);
        session.update(cx, |s, cx| {
            preview_manually(s, ImportSourceKind::Codex, "/src/../codex", cx);
            assert!(s.last_error.is_some());
            assert_eq!(s.center.log.len(), 1);
            assert_eq!(s.center.log[0].times, 1);
            assert!(s.toasts.is_empty());

            preview_manually(s, ImportSourceKind::Codex, "/src/codex", cx);
            assert_eq!(s.last_error, None);

            read_manually_ended(s, Err("read failed".to_owned()), cx);
            assert_eq!(s.last_error.as_deref(), Some("read failed"));
            assert_eq!(s.center.log.len(), 2);
            assert_eq!(s.center.log[0].title, "read failed");
            assert_eq!(s.center.log[0].times, 1);
            assert!(s.toasts.is_empty());
        });
    }
}
