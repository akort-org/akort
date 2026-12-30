// SPDX-License-Identifier: AGPL-3.0-only
use akort_design::CheckReport;
use akort_design::ir::{CapabilityDiagnostic, LintSeverity};
use akort_design_host::DesignHostError;
use akort_proto::v1::{DesignDiagnosticItem, RenderDesignPreviewResponse};

pub(super) const MAX_DIAGNOSTICS: usize = 256;
pub(super) const TRUNCATED_RULE: &str = "diagnostics-truncated";
const MAX_TEXT_CHARS: usize = 1_000;

/// Check result and diagnostics of one preview; the counts cover check findings and failures.
#[derive(Debug, Clone, Default)]
pub(super) struct Report {
    passed: bool,
    errors: u32,
    warnings: u32,
    infos: u32,
    items: Vec<DesignDiagnosticItem>,
}

impl Report {
    pub(super) fn add_check(&mut self, check: CheckReport) {
        self.passed = check.passed;
        for issue in check.validation.issues.into_iter().chain(check.lint.issues) {
            let severity = match issue.severity {
                LintSeverity::Error => {
                    self.errors += 1;
                    "error"
                }
                LintSeverity::Warning => {
                    self.warnings += 1;
                    "warning"
                }
                LintSeverity::Info => {
                    self.infos += 1;
                    "info"
                }
            };
            let node = issue.node_id.as_deref();
            self.items
                .push(item(&issue.rule, severity, &issue.message, node));
        }
    }

    pub(super) fn add_notes(&mut self, notes: &[CapabilityDiagnostic]) {
        self.items.extend(
            notes
                .iter()
                .map(|note| item(&note.code, "info", &note.message, note.node_id.as_deref())),
        );
    }

    /// Goes first, so that the limit on diagnostics never drops it.
    pub(super) fn add_failure(&mut self, error: &DesignHostError) {
        self.passed = false;
        let failure = item(error.code(), "error", &error.to_string(), None);
        // Check and render often stop at the same error.
        if self.items.first() != Some(&failure) {
            self.errors += 1;
            self.items.insert(0, failure);
        }
    }

    /// Applies the limit; the last item then says how many are missing.
    pub(super) fn bounded(mut self) -> Self {
        if self.items.len() > MAX_DIAGNOSTICS {
            let left_out = self.items.len() - (MAX_DIAGNOSTICS - 1);
            self.items.truncate(MAX_DIAGNOSTICS - 1);
            let message = format!("{left_out} more diagnostics are not listed");
            self.items
                .push(item(TRUNCATED_RULE, "warning", &message, None));
        }
        self
    }

    pub(super) fn write_to(self, response: &mut RenderDesignPreviewResponse) {
        let report = self.bounded();
        response.check_passed = report.passed;
        response.error_count = report.errors;
        response.warning_count = report.warnings;
        response.info_count = report.infos;
        response.diagnostics = report.items;
    }
}

/// Why there is no picture.
#[derive(Debug)]
pub(super) struct Failure {
    /// `<CODE>: <message>`
    pub(super) reason: String,
    pub(super) report: Report,
}

impl Failure {
    pub(super) fn new(error: &DesignHostError, mut report: Report) -> Self {
        report.add_failure(error);
        Self {
            reason: shortened(&format!("{}: {error}", error.code())),
            report: report.bounded(),
        }
    }
}

fn item(rule: &str, severity: &str, message: &str, node: Option<&str>) -> DesignDiagnosticItem {
    DesignDiagnosticItem {
        rule: rule.to_owned(),
        severity: severity.to_owned(),
        message: shortened(message),
        node_id: shortened(node.unwrap_or_default()),
    }
}

/// Names from the design end up in messages, so their length is not ours.
fn shortened(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT_CHARS) {
        Some((end, _)) => format!("{} [truncated]", &text[..end]),
        None => text.to_owned(),
    }
}
