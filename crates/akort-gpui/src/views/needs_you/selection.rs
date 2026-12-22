//! Which inbox card the shortcuts act on, tracked by identity and never by position.

use gpui::{
    AnyElement, App, Context, FocusHandle, InteractiveElement, IntoElement, MouseButton,
    ParentElement, ScrollHandle, Styled, Window, canvas, div, point, px,
};

use super::{InboxFilter, NeedsYouUiState};
use crate::session::DesktopSession;

const REVEAL_MARGIN: f32 = 20.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum InboxCard {
    Request(String),
    Failback(String),
}

impl InboxCard {
    fn element_id(&self) -> String {
        match self {
            Self::Request(id) => format!("inbox-card-{id}"),
            Self::Failback(id) => format!("inbox-failback-{id}"),
        }
    }
}

#[derive(Default)]
pub(super) struct InboxSelection {
    selected: Option<InboxCard>,
    /// Set once the current filter has been on screen; only that first look may highlight a card.
    seen: bool,
    pending_reveal: bool,
    pending_focus: bool,
    scroll: ScrollHandle,
}

impl InboxSelection {
    /// Position of the selected card; a card that is gone is forgotten, never replaced.
    pub(super) fn position(&mut self, cards: &[InboxCard]) -> Option<usize> {
        let position = self
            .selected
            .as_ref()
            .and_then(|selected| cards.iter().position(|card| card == selected));
        if position.is_none() {
            self.selected = None;
            self.pending_reveal = false;
        }
        position
    }

    /// Like `position`, but a filter shown for the first time starts on its top card.
    pub(super) fn position_on_screen(&mut self, cards: &[InboxCard]) -> Option<usize> {
        if !std::mem::replace(&mut self.seen, true) {
            self.selected = cards.first().cloned();
        }
        self.position(cards)
    }

    pub(super) fn select(&mut self, card: InboxCard) {
        self.selected = Some(card);
        self.seen = true;
    }

    /// Moves through the cards on screen; without a selection either key starts at the top.
    pub(super) fn step(&mut self, delta: isize, cards: &[InboxCard]) {
        let next = self.position(cards).map_or(0, |current| {
            current.saturating_add_signed(delta).min(cards.len() - 1)
        });
        if let Some(card) = cards.get(next) {
            self.select(card.clone());
            self.pending_reveal = true;
        }
    }

    pub(super) fn restart(&mut self) {
        self.selected = None;
        self.seen = false;
    }

    pub(super) fn scroll_handle(&self) -> ScrollHandle {
        self.scroll.clone()
    }
}

/// Selects one request under All, scrolls to it and gives the inbox the keyboard.
pub(crate) fn reveal_request(req_id: &str, cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<NeedsYouUiState>();
    ui.filter = InboxFilter::All;
    ui.selection.select(InboxCard::Request(req_id.to_owned()));
    ui.selection.pending_reveal = true;
    ui.selection.pending_focus = true;
    cx.notify();
}

/// The request the inbox shortcuts act on, while the inbox has keyboard focus.
pub fn focused_request_id(window: &Window, cx: &App) -> Option<String> {
    let ui = cx.try_global::<NeedsYouUiState>()?;
    ui.focus_handle.as_ref().filter(|f| f.is_focused(window))?;
    match ui.selection.selected.as_ref()? {
        InboxCard::Request(id) => Some(id.clone()),
        InboxCard::Failback(_) => None,
    }
}

/// Wraps a card so that any click in it selects it and a pending reveal scrolls to it.
pub(super) fn selectable(
    card: InboxCard,
    selected: bool,
    content: AnyElement,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let selector = card.element_id();
    let mut frame = div()
        .debug_selector(move || selector)
        .relative()
        .flex()
        .flex_col()
        .flex_none()
        .w_full()
        .child(content)
        .capture_any_mouse_down(cx.listener(move |_, event: &gpui::MouseDownEvent, _, cx| {
            let selection = &mut cx.default_global::<NeedsYouUiState>().selection;
            if event.button == MouseButton::Left && selection.selected.as_ref() != Some(&card) {
                selection.select(card.clone());
                cx.notify();
            }
        }));
    if selected {
        frame = frame.child(
            canvas(
                |bounds, window, cx| {
                    let selection = &mut cx.default_global::<NeedsYouUiState>().selection;
                    if std::mem::take(&mut selection.pending_reveal) {
                        let scroll = selection.scroll.clone();
                        scroll_into_view(&scroll, bounds, window, cx);
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        );
    }
    frame.into_any_element()
}

fn scroll_into_view(
    scroll: &ScrollHandle,
    card: gpui::Bounds<gpui::Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let view = scroll.bounds();
    let margin = px(REVEAL_MARGIN);
    let above = view.top() + margin - card.top();
    let below = card.bottom() + margin - view.bottom();
    let shift = if above > px(0.0) {
        above
    } else if below > px(0.0) {
        above.max(-below)
    } else {
        return;
    };
    let offset = scroll.offset();
    scroll.set_offset(point(offset.x, offset.y + shift));
    window.defer(cx, |window, _| window.refresh());
}

/// Hands the inbox the keyboard once, after the shell has settled focus for the frame.
pub(super) fn focus_when_revealed(handle: FocusHandle) -> impl IntoElement {
    canvas(
        move |_, window, cx| {
            let selection = &mut cx.default_global::<NeedsYouUiState>().selection;
            if std::mem::take(&mut selection.pending_focus) {
                window.focus(&handle, cx);
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size(px(0.0))
}
