//! Which inbox card is highlighted and which one the user chose, tracked by identity.

use gpui::{
    AnyElement, App, Bounds, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Pixels, Point, ScrollHandle, Styled, Window, canvas, div, point,
    px,
};

use super::{InboxFilter, NeedsYouUiState, is_covered};
use crate::v1;
use akort_ui_session::session::DesktopSession;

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

/// How far a card is from being confirmed by the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CardMark {
    Idle,
    /// Navigation starts here; the shortcuts do not act on it yet.
    Highlighted,
    /// Picked by the user, so the shortcuts act on it.
    Chosen,
}

/// What a key on a card would answer.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum CardContent {
    Request(Box<v1::OwnerRequest>),
    Route { pin_generation: u64, name: String },
}

/// Where the list stood when the chosen card was measured on screen.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Sighting {
    offset: Point<Pixels>,
    view: Bounds<Pixels>,
}

#[derive(Default)]
pub(super) struct InboxSelection {
    current: Option<InboxCard>,
    /// Where `current` was last listed; the highlight stays there when that card goes away.
    index: usize,
    chosen: bool,
    /// Set by the latest layout if the chosen card was on screen and nothing lay over it.
    seen: Option<Sighting>,
    /// What the chosen card said when it was first seen; another content must be chosen again.
    content: Option<CardContent>,
    pending_reveal: bool,
    pending_focus: bool,
    /// Number of the inbox that opened last.
    visit: u64,
    scroll: ScrollHandle,
}

impl InboxSelection {
    /// Position of the current card; when it is gone, its neighbour is highlighted but not chosen.
    pub(super) fn resolve(&mut self, cards: &[InboxCard]) -> Option<usize> {
        let find = |current: &InboxCard| cards.iter().position(|card| card == current);
        let mut position = self.current.as_ref().and_then(find);
        if position.is_none() {
            self.release();
            position = cards.len().checked_sub(1).map(|last| self.index.min(last));
            self.current = position.map(|index| cards[index].clone());
        }
        self.index = position.unwrap_or(0);
        position
    }

    pub(super) fn mark(&self, card: &InboxCard) -> CardMark {
        match self.current.as_ref() == Some(card) {
            true if self.chosen => CardMark::Chosen,
            true => CardMark::Highlighted,
            false => CardMark::Idle,
        }
    }

    /// True when the user chose `card`, sees it, and it still says `now`; nothing else may be confirmed.
    pub(super) fn is_actionable(&self, card: &InboxCard, now: Option<&CardContent>) -> bool {
        self.is_in_sight(card) && now.is_some() && self.content.as_ref() == now
    }

    /// False also after a scroll or a resize that no layout has followed yet.
    fn is_in_sight(&self, card: &InboxCard) -> bool {
        let stands = Sighting {
            offset: self.scroll.offset(),
            view: self.scroll.bounds(),
        };
        self.mark(card) == CardMark::Chosen && self.seen == Some(stands)
    }

    /// Also true for a card that was not seen before.
    fn still_says(&self, drawn: &Option<CardContent>) -> bool {
        self.content.is_none() || self.content == *drawn
    }

    fn choose(&mut self, card: InboxCard) {
        self.current = Some(card);
        self.chosen = true;
        self.seen = None;
        self.content = None;
    }

    pub(super) fn choose_and_reveal(&mut self, card: InboxCard) {
        self.choose(card);
        self.pending_reveal = true;
    }

    pub(super) fn reveal_card(&mut self, card: InboxCard) {
        self.choose_and_reveal(card);
        self.pending_focus = true;
    }

    /// Back to highlight-only: the card stays the start of navigation and nothing more.
    fn release(&mut self) {
        self.chosen = false;
        self.seen = None;
        self.content = None;
        self.pending_reveal = false;
        self.pending_focus = false;
    }

    /// Moves the choice; from a highlight, any step first lands on the highlighted card.
    pub(super) fn step(&mut self, delta: isize, cards: &[InboxCard]) {
        let Some(current) = self.resolve(cards) else {
            return;
        };
        let next = if self.chosen {
            current.saturating_add_signed(delta).min(cards.len() - 1)
        } else {
            current
        };
        self.choose_and_reveal(cards[next].clone());
    }

    /// Whether a layer over the inbox keeps back its focus or the first look at the chosen card.
    pub(super) fn waits_for_view(&self) -> bool {
        self.pending_focus || self.chosen && self.seen.is_none()
    }

    pub(super) fn open_visit(&mut self) -> u64 {
        self.visit += 1;
        self.visit
    }

    /// A jump opens the new inbox before the old one closes, and the choice belongs to the new one.
    pub(super) fn close_visit(&mut self, visit: u64) {
        if self.visit == visit {
            self.release();
        }
    }

    pub(super) fn restart(&mut self) {
        self.release();
        self.current = None;
        self.index = 0;
    }

    pub(super) fn scroll_handle(&self) -> ScrollHandle {
        self.scroll.clone()
    }
}

/// Chooses one request under All, scrolls to it and gives the inbox the keyboard.
#[doc(hidden)]
pub fn reveal_request(req_id: &str, cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<NeedsYouUiState>();
    ui.selection
        .reveal_card(InboxCard::Request(req_id.to_owned()));
    let session = cx.entity();
    cx.defer(move |cx| {
        session.update(cx, |s, cx| s.set_inbox_filter(InboxFilter::All, cx));
    });
    cx.notify();
}

/// The chosen request as last drawn on screen, while the inbox has keyboard focus.
pub fn focused_request_id(window: &Window, cx: &App) -> Option<String> {
    let ui = cx.try_global::<NeedsYouUiState>()?;
    ui.focus_handle.as_ref().filter(|f| f.is_focused(window))?;
    match ui.selection.current.as_ref()? {
        card @ InboxCard::Request(id) => ui.selection.is_in_sight(card).then(|| id.clone()),
        InboxCard::Failback(_) => None,
    }
}

/// Wraps a card so that any click in it chooses it, and layout tracks whether it is on screen.
pub(super) fn selectable(
    card: InboxCard,
    mark: CardMark,
    drawn: Option<CardContent>,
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
            if event.button == MouseButton::Left && selection.mark(&card) != CardMark::Chosen {
                selection.choose(card.clone());
                cx.notify();
            }
        }));
    if mark == CardMark::Chosen {
        let session = cx.entity();
        frame = frame.child(
            canvas(
                move |card, window, cx| track_chosen_card(&session, drawn, card, window, cx),
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        );
    }
    frame.into_any_element()
}

/// Scrolls to a newly chosen card, then releases the choice if that card leaves the screen or says something else.
fn track_chosen_card(
    session: &Entity<DesktopSession>,
    drawn: Option<CardContent>,
    card: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let covered = is_covered(session.read(cx), cx);
    let selection = &mut cx.default_global::<NeedsYouUiState>().selection;
    selection.seen = None;
    if !selection.chosen {
        return;
    }
    let view = selection.scroll.bounds();
    if std::mem::take(&mut selection.pending_reveal)
        && let Some(shift) = reveal_shift(view, card)
    {
        let offset = selection.scroll.offset();
        selection
            .scroll
            .set_offset(point(offset.x, offset.y + shift));
    } else if covered {
        // Nobody sees the card yet; the shell repaints the inbox once the layer is gone.
        return;
    } else if mostly_visible(view, card) && selection.still_says(&drawn) {
        selection.content = drawn;
        selection.seen = Some(Sighting {
            offset: selection.scroll.offset(),
            view,
        });
        return;
    } else {
        selection.release();
    }
    window.defer(cx, akort_ui_kit::repaint::panel);
}

fn mostly_visible(view: Bounds<Pixels>, card: Bounds<Pixels>) -> bool {
    let shown = card.bottom().min(view.bottom()) - card.top().max(view.top());
    shown * 2.0 >= card.size.height.min(view.size.height)
}

/// The scroll that brings `card` fully into `view`, or its top when it is taller.
fn reveal_shift(view: Bounds<Pixels>, card: Bounds<Pixels>) -> Option<Pixels> {
    let margin = px(REVEAL_MARGIN);
    let above = view.top() + margin - card.top();
    let below = card.bottom() + margin - view.bottom();
    if above > px(0.0) {
        Some(above)
    } else if below > px(0.0) {
        Some(above.max(-below)).filter(|shift| *shift != px(0.0))
    } else {
        None
    }
}

/// Alive while the inbox is on screen; leaving the inbox releases the choice.
struct InboxVisit(u64);

/// Hands the inbox the keyboard once, after the shell has settled focus for the frame and no layer lies over it.
pub(super) fn focus_when_revealed(
    handle: FocusHandle,
    session: Entity<DesktopSession>,
) -> impl IntoElement {
    canvas(
        move |_, window, cx| {
            window.use_keyed_state("needs-you-visit", cx, |_, cx| {
                cx.on_release(|visit: &mut InboxVisit, cx| {
                    let ui = cx.default_global::<NeedsYouUiState>();
                    ui.selection.close_visit(visit.0);
                })
                .detach();
                let ui = cx.default_global::<NeedsYouUiState>();
                InboxVisit(ui.selection.open_visit())
            });
            if is_covered(session.read(cx), cx) {
                return;
            }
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
