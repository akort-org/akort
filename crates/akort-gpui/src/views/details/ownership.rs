//! File ownership and worktrees.

use super::*;

pub(super) fn render_ownership(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if !session.is_shadow() {
        return components::empty_state(
            "shield-check",
            "No ownership data yet",
            "This thread isn't reporting file owners or worktrees.",
        )
        .into_any_element();
    }
    let granted = cx
        .try_global::<DetailsUiState>()
        .is_some_and(|s| s.files_granted);
    let rows = [
        (
            "src/location/stream.rs",
            "Location stream",
            "atlas-api",
            !granted,
        ),
        ("src/map/courier_layer.tsx", "Map view", "atlas-app", false),
        ("src/events/position.rs", "Events", "atlas-api", false),
        (
            "tests/replay/offline.rs",
            "Replay tests",
            "atlas-app",
            false,
        ),
    ];

    let mut files = card().child(
        section_header("Who owns which files", bump).child(
            components::primary_button(
                "details-grant-files",
                if granted { "Granted" } else { "Grant files" },
            )
            .debug_selector(|| "details-grant-files".to_owned())
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                let ui = cx.default_global::<DetailsUiState>();
                ui.files_granted = !ui.files_granted;
                cx.notify();
            })),
        ),
    );
    for (index, (path, owner, repo, contested)) in rows.into_iter().enumerate() {
        if index > 0 {
            files = files.child(components::hairline_h());
        }
        let status = if contested {
            badge("Contested", components::Tone::Warn, bump)
        } else {
            badge("Exclusive", components::Tone::Neutral, bump)
        };
        files = files.child(status_row(
            components::mono(theme::size::CHROME_SMALL + bump, theme::INK, path),
            owner,
            repo,
            status,
            bump,
        ));
    }

    let worktrees = card()
        .child(
            section_header("Worktrees", bump).child(
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::TERTIARY,
                    "Cleaned up after merge",
                )
                .flex_none(),
            ),
        )
        .child(worktree_row("atlas-app", "main → feat/live-map #248", bump))
        .child(components::hairline_h())
        .child(worktree_row("atlas-api", "main → feat/stream #193", bump));

    page("details-ownership-scroll")
        .child(page_body().child(files).child(worktrees))
        .into_any_element()
}

fn worktree_row(repo: &str, branch: &str, bump: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(components::title(
            theme::size::CHROME + bump,
            repo.to_owned(),
        ))
        .child(
            components::mono(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                branch.to_owned(),
            )
            .min_w_0()
            .truncate(),
        )
}
