//! The findings of a design check, validation first.

use akort_design::CheckReport;
use akort_design::ir::LintSeverity;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckItem {
    pub rule: String,
    pub severity: LintSeverity,
    pub message: String,
    pub node_id: Option<String>,
}

pub fn check_items(report: &CheckReport) -> Vec<CheckItem> {
    report
        .validation
        .issues
        .iter()
        .chain(&report.lint.issues)
        .map(|issue| CheckItem {
            rule: issue.rule.clone(),
            severity: issue.severity,
            message: issue.message.clone(),
            node_id: issue.node_id.clone(),
        })
        .collect()
}
