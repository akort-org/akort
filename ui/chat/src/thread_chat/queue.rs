//! The queued prompts of one thread, docked above its composer.

mod editor;
mod removal;
mod row;

use akort_client::{QueueEdit, QueueEntry};
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::theme::{self, radius};
use akort_ui_session::session::{AgentTarget, DesktopSession};

pub(crate) use editor::EditSurface;

/// Everything in which the queue strip of one surface differs from another's.
pub(crate) struct QueueStripConfig<'a> {
    pub(crate) target: &'a AgentTarget,
    pub(crate) surface: EditSurface,
    pub(crate) list_id: &'static str,
    /// Starts the ID of every control in a row.
    pub(crate) id_prefix: &'static str,
    pub(crate) max_height: f32,
    pub(crate) reorder: bool,
    /// `None` keeps the list open under a plain heading.
    pub(crate) collapse: Option<Collapse>,
    pub(crate) bump: f32,
}

/// A heading that shows and hides the list.
pub(crate) struct Collapse {
    pub(crate) id: &'static str,
    pub(crate) open: bool,
    pub(crate) set_open: SetOpen,
}

type SetOpen = Box<dyn Fn(&mut DesktopSession, bool, &mut Context<DesktopSession>)>;

impl QueueStripConfig<'_> {
    fn id(&self, control: &str, idx: usize) -> String {
        format!("{}-{control}-{idx}", self.id_prefix)
    }
}

/// Call it on every draw of the surface, also with an empty queue: it lets go of edits that ended.
pub(crate) fn render_queue_strip(
    session: &DesktopSession,
    mut config: QueueStripConfig,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    editor::drop_ended(session, cx);
    let entries = session.snapshot.queue_view(&config.target.thread_id);
    if entries.is_empty() {
        return None;
    }
    let heading = heading(entries.len(), config.bump);
    let (heading, open) = match config.collapse.take() {
        Some(collapse) => {
            let open = collapse.open;
            let summary = summary(heading, collapse, config.surface.clone(), config.bump, cx);
            (summary.into_any_element(), open)
        }
        None => (heading.into_any_element(), true),
    };
    let list = open.then(|| {
        let mut list = div()
            .id(config.list_id)
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .max_h(px(config.max_height))
            .overflow_y_scroll();
        for idx in 0..entries.len() {
            list = list.child(row::render(session, &config, &entries, idx, cx));
        }
        list
    });
    Some(dock().child(heading).children(list).into_any_element())
}

/// Docks onto the composer's top edge, slightly narrower than the card below it.
fn dock() -> Div {
    div()
        .mx(px(14.0))
        .flex()
        .flex_col()
        .min_w_0()
        .px(px(12.0))
        .py(px(4.0))
        .rounded_t(px(radius::INPUT))
        .bg(theme::NAV)
        .border_t_1()
        .border_l_1()
        .border_r_1()
        .border_color(theme::CARD_EDGE)
}

fn heading(count: usize, bump: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .gap(px(8.0))
        .h(px(24.0))
        .child(components::icon("list-ordered", 13.0, theme::TERTIARY))
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                format!("{count} queued"),
            )
            .font_weight(FontWeight::MEDIUM),
        )
}

fn summary(
    heading: Div,
    collapse: Collapse,
    surface: EditSurface,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let Collapse { id, open, set_open } = collapse;
    let (label, chevron) = if open {
        ("Hide", "chevron-down")
    } else {
        ("Edit queue", "chevron-right")
    };
    heading
        .id(id)
        .debug_selector(move || id.to_owned())
        .w_full()
        .cursor_pointer()
        .child(div().flex_1())
        .child(
            components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, label).flex_none(),
        )
        .child(components::icon(chevron, 13.0, theme::TERTIARY))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            set_open(s, !open, cx);
            if open {
                editor::close(&surface, cx);
            }
            cx.notify();
        }))
}

fn action(id: String, label: &'static str, bump: f32) -> Stateful<Div> {
    components::ghost_button(SharedString::from(id.clone()), label)
        .debug_selector(move || id)
        .h(px(24.0))
        .px(px(6.0))
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
}

fn icon_action(id: String, icon: &'static str, tooltip: &'static str) -> Stateful<Div> {
    components::icon_button(SharedString::from(id.clone()), icon, false)
        .debug_selector(move || id)
        .size(px(24.0))
        .tooltip(components::text_tooltip(tooltip))
}
