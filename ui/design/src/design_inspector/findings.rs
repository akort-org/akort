//! The findings card: what the checks, the engine and the picture have to say about a design.

use std::collections::HashSet;

use akort_design::ir::{CapabilityDiagnostic, LintSeverity};
use akort_design_host::CheckItem;

use super::fetch::DesignProblem;
use super::loader::{DocumentReport, LoadedDesign};
use super::picture_canvas::PictureCanvasState;
use super::*;
use components::{Tone, count_pill, mono, state_pill, text};
use theme::size;

const MAX_SHOWN: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Severity {
    Error,
    Warning,
    Note,
}

impl Severity {
    fn of(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "error" | "err" => Self::Error,
            "warning" | "warn" => Self::Warning,
            _ => Self::Note,
        }
    }

    fn look(self) -> (&'static str, Tone) {
        match self {
            Self::Error => ("Error", Tone::Danger),
            Self::Warning => ("Warning", Tone::Warn),
            Self::Note => ("Note", Tone::Neutral),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Finding<'a> {
    severity: Severity,
    rule: &'a str,
    node_id: &'a str,
    message: &'a str,
}

impl<'a> From<&'a v1::DesignDiagnosticItem> for Finding<'a> {
    fn from(item: &'a v1::DesignDiagnosticItem) -> Self {
        Self {
            severity: Severity::of(&item.severity),
            rule: &item.rule,
            node_id: &item.node_id,
            message: &item.message,
        }
    }
}

impl<'a> From<&'a CapabilityDiagnostic> for Finding<'a> {
    fn from(note: &'a CapabilityDiagnostic) -> Self {
        Self {
            severity: Severity::Note,
            rule: &note.code,
            node_id: note.node_id.as_deref().unwrap_or(""),
            message: &note.message,
        }
    }
}

impl<'a> From<&'a CheckItem> for Finding<'a> {
    fn from(item: &'a CheckItem) -> Self {
        Self {
            severity: match item.severity {
                LintSeverity::Error => Severity::Error,
                LintSeverity::Warning => Severity::Warning,
                LintSeverity::Info => Severity::Note,
            },
            rule: &item.rule,
            node_id: item.node_id.as_deref().unwrap_or(""),
            message: &item.message,
        }
    }
}

/// Each finding once, the most severe first.
pub(super) fn sorted<'a>(all: impl IntoIterator<Item = Finding<'a>>) -> Vec<Finding<'a>> {
    let mut findings: Vec<_> = all.into_iter().collect();
    findings.sort_by_key(|finding| finding.severity);
    let mut seen = HashSet::new();
    findings.retain(|finding| seen.insert((finding.rule, finding.node_id, finding.message)));
    findings
}

/// What loading `design` and drawing its artboard on show had to say.
pub(super) fn of_design<'a>(
    design: &'a Arc<LoadedDesign>,
    cx: &'a App,
) -> impl Iterator<Item = Finding<'a>> {
    let canvas = cx
        .try_global::<PictureCanvasState>()
        .filter(|canvas| canvas.is_showing(design));
    let drawn = canvas.map_or(&[][..], PictureCanvasState::diagnostics);
    design.notes.iter().chain(drawn).map(Finding::from)
}

fn finding_row(finding: &Finding<'_>, bump: f32) -> gpui::Div {
    let (label, tone) = finding.severity.look();
    let headline = if finding.message.trim().is_empty() {
        "This check gave no explanation"
    } else {
        finding.message
    };
    let selector = match finding.severity {
        Severity::Error => "design-finding-error",
        Severity::Warning => "design-finding-warning",
        Severity::Note => "design-finding-note",
    };
    let mut origin = finding.rule.to_owned();
    if !finding.node_id.is_empty() {
        if !origin.is_empty() {
            origin.push_str(" · ");
        }
        origin.push_str(&format!("#{}", finding.node_id));
    }
    col(6.0)
        .debug_selector(move || selector.to_owned())
        .py(px(10.0))
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(
            text(size::NODE_TITLE + bump, theme::INK, headline.to_owned())
                .line_height(px(18.0 + bump)),
        )
        .child(
            row(8.0)
                .child(state_pill(label, tone.fg(), tone.fill()))
                .when(!origin.is_empty(), |el| {
                    el.child(mono(size::MONO_COUNTER + bump, theme::TERTIARY, origin).truncate())
                }),
        )
}

/// The `remarks` and what to do about them stand above the list.
pub(super) fn render_findings(
    selector: &'static str,
    findings: &[Finding<'_>],
    remarks: Vec<String>,
    action: Option<AnyElement>,
    bump: f32,
) -> AnyElement {
    let total = findings.len();
    let badge = (total > 0).then(|| count_pill(total, Tone::Neutral).into_any_element());
    section_card_with("Findings", badge, bump)
        .debug_selector(move || selector.to_owned())
        .children(remarks.into_iter().map(|remark| quiet(remark, bump)))
        .children(action.map(|action| row(0.0).child(action)))
        .children(
            findings
                .iter()
                .take(MAX_SHOWN)
                .map(|finding| finding_row(finding, bump)),
        )
        .when(total > MAX_SHOWN, |card| {
            let more = format!("{} more not shown", total - MAX_SHOWN);
            card.child(quiet(more, bump))
        })
        .into_any_element()
}

type Report = Result<DocumentReport, DesignProblem>;

/// How many errors the checks found, each counted once; 0 while they have not answered.
pub(super) fn error_count(report: Option<&Report>) -> usize {
    let checks = report.and_then(|report| report.as_ref().ok()?.checks.as_ref().ok());
    let findings = sorted(checks.into_iter().flatten().map(Finding::from));
    let errors = findings.iter().filter(|f| f.severity == Severity::Error);
    errors.count()
}

/// What has to be said about the report itself, and whether asking again can help.
fn remarks(report: Option<&Report>) -> (Vec<String>, bool) {
    let report = match report {
        None => return (vec!["Checking the whole design…".to_owned()], false),
        Some(Err(problem)) => {
            let detail = problem.detail();
            return (vec![format!("The checks could not run: {detail}.")], true);
        }
        Some(Ok(report)) => report,
    };
    let mut remarks = Vec::new();
    match &report.checks {
        Ok(items) if items.is_empty() => {
            remarks.push("The checks found no problems.".to_owned());
        }
        Ok(_) => {}
        Err(error) => {
            let detail = DesignProblem::from(error).detail();
            remarks.push(format!("The checks could not run: {detail}."));
        }
    }
    if let Err(error) = &report.notes {
        let detail = DesignProblem::from(error).detail();
        remarks.push(format!("Missing parts may not be listed: {detail}."));
    }
    (remarks, !report.is_whole())
}

/// The findings on the design under review of `node_id`.
pub(super) fn render_review_findings(
    node_id: &str,
    design: &Arc<LoadedDesign>,
    report: Option<&Report>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (remarks, is_partial) = remarks(report);
    let retry = is_partial.then(|| {
        let node_id = node_id.to_owned();
        components::secondary_button("design-checks-retry", "Retry")
            .debug_selector(|| "design-checks-retry".to_owned())
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                retry_artifact_fetch(session, &node_id, cx);
            }))
            .into_any_element()
    });
    let whole = report.and_then(|report| report.as_ref().ok());
    let notes = whole.and_then(|report| report.notes.as_ref().ok());
    let checks = whole.and_then(|report| report.checks.as_ref().ok());
    let findings = sorted(
        checks
            .into_iter()
            .flatten()
            .map(Finding::from)
            .chain(of_design(design, cx))
            .chain(notes.into_iter().flatten().map(Finding::from)),
    );
    render_findings("design-findings-card", &findings, remarks, retry, bump)
}

#[cfg(test)]
mod tests {
    use super::super::loader::DesignLoadError;
    use super::*;

    #[test]
    fn findings_are_listed_once_with_the_worst_first() {
        let note = CapabilityDiagnostic {
            code: "MissingGlyphTofu".to_owned(),
            node_id: Some("a".to_owned()),
            message: "no glyph".to_owned(),
        };
        let item =
            |severity: &str, rule: &str, node: &str, message: &str| v1::DesignDiagnosticItem {
                rule: rule.to_owned(),
                severity: severity.to_owned(),
                message: message.to_owned(),
                node_id: node.to_owned(),
            };
        let items = [
            item("info", "render", "", "small"),
            item("Warning", "MissingGlyphTofu", "a", "no glyph"),
            item("error", "check", "b", "broken"),
        ];
        let engine = std::iter::once(Finding::from(&note));
        let all = sorted(engine.chain(items.iter().map(Finding::from)));
        let rules: Vec<_> = all.iter().map(|f| (f.severity, f.rule)).collect();
        assert_eq!(
            rules,
            [
                (Severity::Error, "check"),
                (Severity::Warning, "MissingGlyphTofu"),
                (Severity::Note, "render"),
            ]
        );
    }

    #[test]
    fn a_clean_bill_needs_checks_that_ran() {
        let item = |severity, rule: &str| CheckItem {
            rule: rule.to_owned(),
            severity,
            message: "why".to_owned(),
            node_id: None,
        };
        let failed = || DesignLoadError::Task("gone".to_owned());
        let report = |checks| {
            Ok(DocumentReport {
                notes: Ok(Vec::new()),
                checks,
            })
        };
        let clean = report(Ok(Vec::new()));
        let (said, can_retry) = remarks(Some(&clean));
        assert_eq!(said, ["The checks found no problems."]);
        assert!(!can_retry);

        let broken = report(Err(failed()));
        let missing = Err(DesignProblem::from(&failed()));
        for report in [&broken, &missing] {
            let (said, can_retry) = remarks(Some(report));
            assert!(said[0].starts_with("The checks could not run"), "{said:?}");
            assert!(can_retry);
            assert_eq!(error_count(Some(report)), 0);
        }
        assert_eq!(
            remarks(None),
            (vec!["Checking the whole design…".to_owned()], false)
        );

        let errors = report(Ok(vec![
            item(LintSeverity::Error, "contrast"),
            item(LintSeverity::Warning, "spacing"),
            item(LintSeverity::Error, "contrast"),
            item(LintSeverity::Error, "names"),
        ]));
        assert_eq!(error_count(Some(&errors)), 2);
        assert_eq!(remarks(Some(&errors)), (Vec::new(), false));
    }
}
