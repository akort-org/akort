//! The findings card: what the checks, the engine and the picture have to say about a design.

use std::collections::HashSet;

use akort_design::ir::CapabilityDiagnostic;

use super::fetch::DesignProblem;
use super::loader::LoadedDesign;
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
    let mut origin = finding.rule.to_owned();
    if !finding.node_id.is_empty() {
        if !origin.is_empty() {
            origin.push_str(" · ");
        }
        origin.push_str(&format!("#{}", finding.node_id));
    }
    col(6.0)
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

/// `remark` stands above the list; without one, `empty` says that there is nothing to list.
pub(super) fn render_findings(
    selector: &'static str,
    findings: &[Finding<'_>],
    remark: Option<String>,
    empty: &'static str,
    bump: f32,
) -> AnyElement {
    let total = findings.len();
    let badge = (total > 0).then(|| count_pill(total, Tone::Neutral).into_any_element());
    let is_silent = total == 0 && remark.is_none();
    section_card_with("Findings", badge, bump)
        .debug_selector(move || selector.to_owned())
        .children(remark.map(|remark| quiet(remark, bump)))
        .when(is_silent, |card| card.child(quiet(empty, bump)))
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

/// The findings on the design under review.
pub(super) fn render_review_findings(
    design: &Arc<LoadedDesign>,
    document_notes: Option<&Result<Vec<CapabilityDiagnostic>, DesignProblem>>,
    bump: f32,
    cx: &App,
) -> AnyElement {
    let (notes, remark) = match document_notes {
        Some(Ok(notes)) => (notes.as_slice(), None),
        Some(Err(problem)) => {
            let detail = problem.detail();
            let remark = format!("This list may be incomplete: {detail}. Refresh to try again.");
            (&[][..], Some(remark))
        }
        None => (&[][..], Some("Checking the whole design…".to_owned())),
    };
    let findings = sorted(of_design(design, cx).chain(notes.iter().map(Finding::from)));
    let empty = "The engine reported nothing about this design.";
    render_findings("design-findings-card", &findings, remark, empty, bump)
}

#[cfg(test)]
mod tests {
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
}
