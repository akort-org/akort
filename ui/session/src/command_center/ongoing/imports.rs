//! History imports as background jobs; the only file here that reads `DesktopSession.history_import`.

use crate::command_center::{Action, Headline, Jump, OngoingItem, OngoingKey, Progress};
use crate::session::{
    DesktopSession, DeviceLogEntry, HistoryImportPhase, HistoryImportSource, HistoryImportState,
};

#[cfg(test)]
mod tests;

/// All that Ongoing and Recent read of the imports. Copying and comparing it allocates nothing.
#[derive(Debug, Clone)]
pub struct ImportInputs(HistoryImportState);

impl PartialEq for ImportInputs {
    fn eq(&self, other: &Self) -> bool {
        self.0.is_same(&other.0)
    }
}

pub fn inputs(session: &DesktopSession) -> ImportInputs {
    ImportInputs(session.history_import.clone())
}

pub(super) fn push_items(session: &DesktopSession, out: &mut Vec<OngoingItem>) {
    out.extend(session.history_import.sources().iter().filter_map(item));
}

/// `None` once it has ended: the journal tells a success, the device log a failure, and the user knows of a cancel.
fn item(source: &HistoryImportSource) -> Option<OngoingItem> {
    let (detail, progress) = match source.phase {
        HistoryImportPhase::Queued => (Some("Waiting".to_owned()), Progress::Idle),
        HistoryImportPhase::Running => {
            let counts = source.done.zip(source.total);
            let counted = counts.map(|(done, total)| Progress::Counted { done, total });
            (None, counted.unwrap_or(Progress::Busy))
        }
        HistoryImportPhase::Succeeded
        | HistoryImportPhase::Failed
        | HistoryImportPhase::Cancelled => return None,
    };
    let cancel = source
        .can_cancel()
        .then(|| Action::CancelImport(source.id.clone()));
    Some(OngoingItem {
        key: OngoingKey::Import(source.id.clone()),
        title: source.title().to_string(),
        detail,
        progress,
        needs_you: false,
        actions: cancel.into_iter().collect(),
        jump: Jump::Imports,
    })
}

pub(in crate::command_center) fn running_count(session: &DesktopSession) -> usize {
    usize::from(session.history_import.current().is_some())
}

pub(in crate::command_center) fn headline(session: &DesktopSession) -> Option<Headline> {
    let source = session.history_import.current()?;
    Some(Headline {
        label: source.title(),
        animating: true,
    })
}

/// The button of a logged failure; Retry only while the import it names can be retried.
pub(in crate::command_center) fn log_action(
    session: &DesktopSession,
    entry: &DeviceLogEntry,
) -> Option<Action> {
    let action = entry.action.as_ref()?;
    if let Action::RetryImport(key) = action {
        let source = session.history_import.source(&key.manifest_id);
        source.filter(|source| source.can_retry_as(key))?;
    }
    Some(action.clone())
}
