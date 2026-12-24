//! Changed files list, above the diff.

use super::ui::{PrContext, menu_card, menu_row, open_file, refresh_button, section_bar};
use super::*;
use akort_ui_kit::components::Tone;

const LIST_MAX_H: f32 = 236.0;

fn file_change(kind: Option<i32>) -> (&'static str, Tone) {
    match kind.and_then(|raw| v1::FileChangeKind::try_from(raw).ok()) {
        Some(v1::FileChangeKind::Added) => ("Added", Tone::Positive),
        Some(v1::FileChangeKind::Deleted) => ("Deleted", Tone::Danger),
        Some(v1::FileChangeKind::Renamed) => ("Renamed", Tone::Info),
        Some(v1::FileChangeKind::Modified) | None => ("Modified", Tone::Neutral),
    }
}

fn file_icon(kind: Tone) -> &'static str {
    match kind {
        Tone::Positive => "file-plus",
        _ => "file-diff",
    }
}

/// `None` when there is nothing to list; the page shows its empty state instead.
pub(super) fn render_changes_list(
    ctx: &PrContext<'_>,
    changes: &[&v1::ChangedFile],
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    if changes.is_empty() {
        return None;
    }
    let active_id =
        resolve_active_changed_file(cx, ctx.env_id(), ctx.pr_id, changes).map(changed_file_id);
    let refresh = refresh_button(
        ctx,
        "pr-changes-refresh",
        PrCollectionKind::Changes,
        pr_changes_fingerprint,
        cx,
    );
    let rows: Vec<AnyElement> = changes
        .iter()
        .enumerate()
        .map(|(idx, file)| {
            let (label, tone) = file_change(file.change);
            let active = active_id.as_deref() == Some(changed_file_id(file).as_str());
            let path = match file.old_path.as_deref().filter(|p| !p.is_empty()) {
                Some(old) if old != file.path => format!("{old} → {}", file.path),
                _ => file.path.clone(),
            };
            menu_row(("pr-change-file", idx), active)
                .on_click(open_file(ctx, file, None, cx))
                .child(components::icon(file_icon(tone), 14.0, tone.fg()))
                .child(ctx.code(path).flex_1().min_w_0().truncate())
                .child(ctx.meta(label).flex_none())
                .child(ctx.line_counts(file.additions, file.deletions))
                .into_any_element()
        })
        .collect();
    let summary = if changes.len() == 1 {
        "1 file".to_owned()
    } else {
        format!("{} files", changes.len())
    };
    Some(
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(8.0))
            .child(section_bar(
                ctx,
                "Changed files",
                Some(ctx.meta(summary)),
                Some(refresh),
            ))
            .child(
                div()
                    .id("pr-changes-scroll")
                    .flex_none()
                    .max_h(px(LIST_MAX_H))
                    .overflow_y_scroll()
                    .child(menu_card(rows)),
            )
            .into_any_element(),
    )
}

pub(super) fn render_no_changes(
    ctx: &PrContext<'_>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let loading = ctx.is_loading(PrCollectionKind::Changes, ctx.pr_id, cx);
    let (title, body) = match (ctx.pr, loading) {
        (None, _) => ("No PR selected", "Select a PR to see its changed files."),
        (_, true) => ("Loading changed files…", "This only takes a moment."),
        _ => (
            "No changed files yet",
            "Files show up here once the PR's diff is available.",
        ),
    };
    components::empty_state("file-diff", title, body)
        .child(refresh_button(
            ctx,
            "pr-changes-refresh",
            PrCollectionKind::Changes,
            pr_changes_fingerprint,
            cx,
        ))
        .into_any_element()
}
