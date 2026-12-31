//! Failure values describing inline error, toast, and device-log behaviour for `report_failure`.

use std::ops::Deref;

use akort_client::ClientError;
use gpui::Context;

use super::DesktopSession;
use crate::command_center::Action;

#[cfg(test)]
mod tests;

/// Identifies the operation and target that produced a `last_error`, so only a later success or dismissal of the same operation clears it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorOwner {
    ScheduledTaskList,
    PrGuide {
        environment_id: String,
        pr_id: String,
    },
    DetailsAction {
        mission_id: String,
        tab: &'static str,
        key: String,
    },
    PlanReconcile {
        mission_id: String,
        node_id: String,
    },
    ImportCommit {
        manifest_id: String,
    },
}

/// Readable everywhere, writable only in this module.
#[derive(Debug)]
pub struct LastError {
    text: Option<String>,
    owner: Option<ErrorOwner>,
}

impl LastError {
    pub(super) fn none() -> Self {
        Self {
            text: None,
            owner: None,
        }
    }

    /// The manifest of the wizard commit whose failure this is.
    pub(super) fn failed_commit(&self) -> Option<&str> {
        match &self.owner {
            Some(ErrorOwner::ImportCommit { manifest_id }) => Some(manifest_id),
            _ => None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn set_for_test(&mut self, error: Option<String>) {
        self.text = error;
        self.owner = None;
    }
}

impl Deref for LastError {
    type Target = Option<String>;

    fn deref(&self) -> &Self::Target {
        &self.text
    }
}

impl PartialEq<Option<String>> for LastError {
    fn eq(&self, other: &Option<String>) -> bool {
        self.text == *other
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureToast {
    None,
    UnlessPainted,
    Always,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub title: String,
    pub detail: Option<String>,
    pub inline_error: bool,
    pub clear_status_notice: bool,
    pub toast: FailureToast,
    pub log: bool,
    pub manifest_id: Option<String>,
    pub action: Option<Action>,
    pub owner: Option<ErrorOwner>,
}

impl Failure {
    pub fn action(title: impl Into<String>, detail: Option<String>) -> Self {
        Self {
            title: title.into(),
            detail,
            inline_error: true,
            clear_status_notice: true,
            toast: FailureToast::UnlessPainted,
            log: true,
            manifest_id: None,
            action: None,
            owner: None,
        }
    }

    pub fn read(text: impl Into<String>) -> Self {
        Self {
            title: text.into(),
            detail: None,
            inline_error: true,
            clear_status_notice: true,
            toast: FailureToast::None,
            log: true,
            manifest_id: None,
            action: None,
            owner: None,
        }
    }

    pub fn shown(text: impl Into<String>) -> Self {
        Self {
            title: text.into(),
            detail: None,
            inline_error: true,
            clear_status_notice: true,
            toast: FailureToast::None,
            log: true,
            manifest_id: None,
            action: None,
            owner: None,
        }
    }

    pub fn input(text: impl Into<String>) -> Self {
        Self {
            title: text.into(),
            detail: None,
            inline_error: true,
            clear_status_notice: true,
            toast: FailureToast::None,
            log: false,
            manifest_id: None,
            action: None,
            owner: None,
        }
    }

    pub fn keep_status_notice(mut self) -> Self {
        self.clear_status_notice = false;
        self
    }

    pub fn with_toast(mut self) -> Self {
        self.toast = FailureToast::Always;
        self
    }

    pub fn with_manifest(mut self, manifest_id: impl Into<String>) -> Self {
        self.manifest_id = Some(manifest_id.into());
        self
    }

    pub fn with_action(mut self, action: Action) -> Self {
        self.action = Some(action);
        self
    }

    pub fn with_owner(mut self, owner: ErrorOwner) -> Self {
        self.owner = Some(owner);
        self
    }

    pub fn inline_text(&self) -> String {
        inline_text(&self.title, self.detail.as_deref())
    }
}

/// How the inline error words a failure.
pub(super) fn inline_text(title: &str, detail: Option<&str>) -> String {
    match detail {
        Some(detail) if !detail.is_empty() => format!("{title}: {detail}"),
        _ => title.to_owned(),
    }
}

/// Classifies a `ClientError` before turning it into text: `OwnerOnly` on a read is neither logged nor toasted.
pub(super) fn client_error_failure(
    label: &str,
    error: &ClientError,
    make_failure: impl FnOnce(String) -> Failure,
) -> Failure {
    let mut failure = make_failure(format!("{label}: {error}"));
    if matches!(error, ClientError::OwnerOnly(_)) && failure.toast == FailureToast::None {
        failure.log = false;
    }
    failure
}

impl DesktopSession {
    pub fn clear_last_error(&mut self) {
        self.last_error.text = None;
        self.last_error.owner = None;
    }

    /// Clears `last_error` only when it belongs to `owner`.
    pub fn clear_error_of(&mut self, owner: &ErrorOwner) {
        if self.last_error.owner.as_ref() == Some(owner) {
            self.clear_last_error();
        }
    }

    /// The one entry point for failures: sets the inline error, writes the log and decides on the toast.
    pub fn report_failure(&mut self, failure: Failure, cx: &mut Context<Self>) {
        self.report_failure_at(failure, chrono::Utc::now().timestamp_millis(), cx);
    }

    pub(super) fn report_failure_at(
        &mut self,
        failure: Failure,
        at_ms: i64,
        cx: &mut Context<Self>,
    ) {
        if failure.inline_error {
            if failure.clear_status_notice {
                self.status_notice = None;
            }
            self.last_error.text = Some(failure.inline_text());
            self.last_error.owner = failure.owner.clone();
        }
        let row = failure.log.then(|| {
            let logged = self.center.log_failure(&failure, at_ms);
            if let Some(earlier) = logged.replaced {
                self.center.exposure.follow_row(earlier, logged.id);
            }
            logged.id
        });
        match (failure.toast, row) {
            (FailureToast::None, _) => {}
            (FailureToast::UnlessPainted, Some(row)) if self.lands_on_screen(row) => {
                self.hold_failure_toast(row, failure.title, failure.detail, cx);
            }
            (FailureToast::UnlessPainted | FailureToast::Always, row) => {
                self.show_failure_toast(row, failure.title, failure.detail, cx);
            }
        }
        cx.notify();
    }
}
