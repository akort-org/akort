//! Whether agents may run without a sandbox on this Mac: what the owner chose and what the running host does.

use gpui::{Context, SharedString};

use super::{BackgroundHost, DesktopSession};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerContainment {
    /// What the owner chose; every host started from now on follows it.
    pub allow_uncontained: bool,
    /// What the running host reported; `None` until it did.
    pub applied: Option<bool>,
}

impl WorkerContainment {
    pub fn new(allow_uncontained: bool) -> Self {
        Self {
            allow_uncontained,
            applied: None,
        }
    }

    /// The position of the switch: the choice, or for a host started outside the app what that host does.
    pub fn is_on(&self, host: BackgroundHost) -> bool {
        match host {
            BackgroundHost::External => self.applied == Some(true),
            BackgroundHost::Unknown | BackgroundHost::Managed { .. } => self.allow_uncontained,
        }
    }

    /// The running host was started before the choice changed.
    pub fn needs_new_host(&self, host: BackgroundHost) -> bool {
        matches!(host, BackgroundHost::Managed { .. })
            && self
                .applied
                .is_some_and(|applied| applied != self.allow_uncontained)
    }
}

impl DesktopSession {
    /// Who runs the host behind this window, as far as it said.
    pub fn background_host(&self) -> BackgroundHost {
        self.background
            .map_or(BackgroundHost::Unknown, |mode| mode.host)
    }

    /// Why the saved choice could not be read; it counts as off then.
    pub fn worker_choice_problem(&self) -> Option<&SharedString> {
        self.worker_choice_problem.as_ref()
    }

    /// Changes nothing unless the host is known to be started by the app.
    pub fn set_allow_uncontained(&mut self, allow: bool, cx: &mut Context<Self>) {
        if !self.background.is_some_and(|mode| mode.is_editable()) {
            return;
        }
        let Some(containment) = self.worker_containment.as_mut() else {
            return;
        };
        if containment.allow_uncontained != allow {
            containment.allow_uncontained = allow;
            cx.notify();
        }
    }

    pub fn set_applied_containment(&mut self, applied: Option<bool>, cx: &mut Context<Self>) {
        let Some(containment) = self.worker_containment.as_mut() else {
            return;
        };
        if containment.applied != applied {
            containment.applied = applied;
            cx.notify();
        }
    }

    /// Shows what is saved, and why it could not be read.
    pub fn show_saved_containment(
        &mut self,
        allow: bool,
        problem: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let applied = self.worker_containment.and_then(|c| c.applied);
        let next = Some(WorkerContainment {
            allow_uncontained: allow,
            applied,
        });
        if self.worker_containment != next || self.worker_choice_problem != problem {
            self.worker_containment = next;
            self.worker_choice_problem = problem;
            cx.notify();
        }
    }

    /// Returns the switch to what is really saved and says why.
    pub fn containment_not_saved(&mut self, saved: bool, error: &str, cx: &mut Context<Self>) {
        let problem = self.worker_choice_problem.clone();
        self.show_saved_containment(saved, problem, cx);
        self.push_error_toast(
            "Could not save Run agents without a sandbox",
            Some(error.to_owned().into()),
            cx,
        );
    }
}

#[cfg(test)]
mod tests;
