//! Failure values describing inline error, toast, and device-log behaviour for `report_failure`.

use crate::command_center::Action;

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
    pub toast: FailureToast,
    pub log: bool,
    pub manifest_id: Option<String>,
    pub action: Option<Action>,
}

impl Failure {
    pub fn action(title: impl Into<String>, detail: Option<String>) -> Self {
        Self {
            title: title.into(),
            detail,
            inline_error: true,
            toast: FailureToast::UnlessPainted,
            log: true,
            manifest_id: None,
            action: None,
        }
    }

    pub fn read(text: impl Into<String>) -> Self {
        Self {
            title: text.into(),
            detail: None,
            inline_error: true,
            toast: FailureToast::None,
            log: true,
            manifest_id: None,
            action: None,
        }
    }

    pub fn shown(text: impl Into<String>) -> Self {
        Self {
            title: text.into(),
            detail: None,
            inline_error: true,
            toast: FailureToast::None,
            log: true,
            manifest_id: None,
            action: None,
        }
    }

    pub fn input(text: impl Into<String>) -> Self {
        Self {
            title: text.into(),
            detail: None,
            inline_error: true,
            toast: FailureToast::None,
            log: false,
            manifest_id: None,
            action: None,
        }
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

    pub fn inline_text(&self) -> String {
        match self.detail.as_deref() {
            Some(detail) if !detail.is_empty() => format!("{}: {detail}", self.title),
            _ => self.title.clone(),
        }
    }
}
