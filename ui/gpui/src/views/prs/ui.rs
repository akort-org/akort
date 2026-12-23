//! Pieces shared by the PR tabs.

use gpui::{Div, Stateful};

use super::*;
use crate::components::Tone;
use crate::theme::radius;

const PAGE_W: f32 = 960.0;
pub(super) const NARROW_W: f32 = 680.0;
pub(super) const GUTTER: f32 = 20.0;

/// The PR on screen and the window it is shown in.
#[derive(Clone, Copy)]
pub(super) struct PrContext<'a> {
    pub(super) session: &'a DesktopSession,
    pub(super) pr: Option<&'a v1::PullRequest>,
    pub(super) pr_id: &'a str,
    pub(super) lane_id: Option<&'a str>,
    pub(super) target: &'a PrInteractionTarget,
    pub(super) bump: f32,
    /// The panel is too narrow for one-line footers.
    pub(super) narrow: bool,
}

impl PrContext<'_> {
    pub(super) fn env_id(&self) -> &str {
        &self.session.snapshot.environment_id
    }

    pub(super) fn head(&self) -> &str {
        self.pr.map_or("", |p| p.head_sha.as_str())
    }

    pub(super) fn is_loading(&self, kind: PrCollectionKind, scope_id: &str, cx: &App) -> bool {
        cx.try_global::<PrFetchState>()
            .is_some_and(|state| state.collections.is_loading(self.env_id(), kind, scope_id))
    }

    /// Title of the live agent that owns this PR's lane, with its id.
    pub(super) fn owner(&self) -> Option<(String, String)> {
        let id = resolve_pr_owner_agent(&self.session.snapshot, self.lane_id)?;
        let title = self.session.agent(&id)?.title.clone();
        Some((id, title))
    }

    pub(super) fn meta(&self, text: impl Into<SharedString>) -> Div {
        components::text(theme::size::CHROME_SMALL + self.bump, theme::MUTED, text)
    }

    pub(super) fn body(&self, text: impl Into<SharedString>) -> Div {
        components::text(theme::size::CONVERSATION + self.bump, theme::BODY, text)
            .line_height(px(theme::size::CONVERSATION_LINE + self.bump))
    }

    pub(super) fn code(&self, text: impl Into<SharedString>) -> Div {
        components::mono(theme::size::MONO_LOG + self.bump, theme::INK, text)
    }

    pub(super) fn code_meta(&self, text: impl Into<SharedString>) -> Div {
        components::mono(theme::size::MONO_COUNTER + self.bump, theme::TERTIARY, text)
    }

    /// Added and removed line counts.
    pub(super) fn line_counts(&self, additions: u64, deletions: u64) -> Div {
        let count = |text: String, tone: Tone| {
            components::mono(theme::size::MONO_COUNTER + self.bump, tone.fg(), text)
        };
        row()
            .flex_none()
            .gap(px(6.0))
            .child(count(format!("+{additions}"), Tone::Positive))
            .child(count(format!("−{deletions}"), Tone::Danger))
    }
}

pub(super) fn row() -> Div {
    div().flex().flex_row().items_center().min_w_0()
}

pub(super) fn col() -> Div {
    div().flex().flex_col().min_w_0()
}

/// Scrolling page body with a centred column.
pub(super) fn page(id: &'static str, children: Vec<AnyElement>) -> AnyElement {
    div()
        .id(id)
        .flex()
        .flex_col()
        .size_full()
        .overflow_y_scroll()
        .child(
            div().flex_none().w_full().p(px(GUTTER)).child(
                components::page_column(PAGE_W)
                    .flex_none()
                    .gap(px(12.0))
                    .children(children),
            ),
        )
        .into_any_element()
}

/// A status pill without a dot, for labels that are not a live state.
pub(super) fn tag(label: impl Into<SharedString>, tone: Tone) -> Div {
    components::text(theme::size::TRAY_LABEL, tone.fg(), label)
        .flex()
        .flex_none()
        .items_center()
        .h(px(20.0))
        .px(px(8.0))
        .rounded_full()
        .bg(tone.fill())
        .font_weight(FontWeight::MEDIUM)
}

pub(super) fn pill(label: impl Into<SharedString>, tone: Tone) -> Div {
    components::state_pill(label, tone.fg(), tone.fill())
}

/// Section title, its summary and a quiet refresh.
pub(super) fn section_bar(
    ctx: &PrContext<'_>,
    title: &'static str,
    summary: Option<Div>,
    refresh: Option<AnyElement>,
) -> Div {
    row()
        .flex_none()
        .min_h(px(28.0))
        .gap(px(12.0))
        .child(components::title(theme::size::NODE_TITLE + ctx.bump, title).flex_none())
        .children(summary.map(|s| s.min_w_0().truncate()))
        .child(div().flex_1())
        .children(refresh)
}

/// Refresh for one PR collection; inert until a PR is selected.
pub(super) fn refresh_button(
    ctx: &PrContext<'_>,
    id: &'static str,
    kind: PrCollectionKind,
    fingerprint: fn(&v1::PullRequest) -> String,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if ctx.pr_id.is_empty() {
        return components::disabled_cta(
            SharedString::from(format!("{id}-disabled")),
            "Refresh",
            "No PR selected",
        )
        .into_any_element();
    }
    let pr_id = ctx.pr_id.to_owned();
    let fp = ctx.pr.map(fingerprint).unwrap_or_default();
    components::ghost_button(id, "Refresh")
        .on_click(cx.listener(move |session, _, _, cx| {
            if kind == PrCollectionKind::Changes {
                cx.default_global::<PrFetchState>()
                    .hunk_bodies
                    .clear_unavailable_for_env(&session.snapshot.environment_id);
            }
            request_manual_pr_collection_refresh(session, kind, &pr_id, &fp, cx);
        }))
        .into_any_element()
}

/// Opens another PR tab in the same window.
pub(super) fn open_tab_button(
    ctx: &PrContext<'_>,
    button: Stateful<Div>,
    tab: PrSubTab,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let target = ctx.target.clone();
    button
        .flex_none()
        .on_click(cx.listener(move |session, _, _, cx| {
            target.update(session, cx, |v| v.pr_sub_tab = tab);
        }))
}

/// Shows a file in the diff, optionally at a line range.
pub(super) fn open_file(
    ctx: &PrContext<'_>,
    file: &v1::ChangedFile,
    line_range: Option<(u32, u32)>,
    cx: &mut Context<DesktopSession>,
) -> impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static {
    let key = (ctx.env_id().to_owned(), ctx.pr_id.to_owned());
    let file_id = changed_file_id(file);
    let fingerprint = file_hunks_fingerprint(file);
    let target = ctx.target.clone();
    cx.listener(move |session, _, _, cx| {
        let hunk_id = line_range.and_then(|(start, _)| {
            session
                .pr_hunks(&file_id)
                .into_iter()
                .find(|h| {
                    start >= h.new_start
                        && u64::from(start) < u64::from(h.new_start) + u64::from(h.new_lines)
                })
                .map(hunk_id_of)
        });
        cx.default_global::<PrFetchState>().ui_local.drawer.insert(
            key.clone(),
            PrDrawerSelection {
                file_id: Some(file_id.clone()),
                hunk_id,
                line_range,
            },
        );
        spawn_pr_collection_refresh(session, PrCollectionKind::Hunks, &file_id, &fingerprint, cx);
        target.update(session, cx, |v| {
            v.pr_sub_tab = PrSubTab::Changes;
            v.pr_diff_open = true;
        });
    })
}

/// Clickable rows in one card; inset so their fills clear the rounded corners.
pub(super) fn menu_card(rows: impl IntoIterator<Item = AnyElement>) -> Div {
    components::card()
        .flex_none()
        .p(px(4.0))
        .gap(px(2.0))
        .children(rows)
}

/// A clickable [`menu_card`] row.
pub(super) fn menu_row(id: impl Into<gpui::ElementId>, active: bool) -> Stateful<Div> {
    row()
        .id(id)
        .min_h(px(36.0))
        .px(px(12.0))
        .gap(px(12.0))
        .rounded(px(radius::INPUT))
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED))
        .when(active, |r| r.bg(theme::TINT))
}

/// Rows in one card, separated by hairlines.
pub(super) fn list_card(rows: impl IntoIterator<Item = AnyElement>) -> Div {
    let mut card = components::card().flex_none();
    for (idx, item) in rows.into_iter().enumerate() {
        if idx > 0 {
            card = card.child(components::hairline_h());
        }
        card = card.child(item);
    }
    card
}

pub(super) fn code_block(ctx: &PrContext<'_>, text: impl Into<SharedString>) -> Div {
    div()
        .min_w_0()
        .p(px(10.0))
        .rounded(px(radius::BTN))
        .bg(theme::BG)
        .child(ctx.code(text).text_color(theme::BODY))
}

pub(super) fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}
