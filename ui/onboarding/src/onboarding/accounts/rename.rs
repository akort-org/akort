//! The one name that is being changed in the compact list. It counts once it is saved.

use gpui::{Context, Entity, FocusHandle, Focusable as _, Subscription};

use akort_ui_kit::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

use super::copy::{Stage, StepView};
use super::found::AccountName;
use super::model::{AccountRow, RowState};
use super::state::{found_mut, rename, row_focus, step, step_view};

const INPUT: &str = "accounts-name-draft";

pub(super) struct Renaming {
    row_id: String,
    /// Takes the keyboard again once the name is saved or restored.
    back_to: FocusHandle,
    /// Nobody asked for it; its name has a problem.
    by_itself: bool,
    _events: Subscription,
}

pub(super) fn draft_input(bump: f32, cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut config = TextInputConfig::single_line("Account name");
    config.font_size = theme::size::NODE_TITLE + bump;
    input_for(INPUT, config, cx)
}

fn focus_input(cx: &mut Context<DesktopSession>) {
    let focus = draft_input(0.0, cx).focus_handle(cx);
    step(cx).focus_next = Some(focus);
}

/// Opens the name of `row_id`, unless the one open now cannot be saved.
pub(super) fn start(session: &mut DesktopSession, row_id: &str, cx: &mut Context<DesktopSession>) {
    let already = step(cx)
        .renaming
        .as_ref()
        .is_some_and(|r| r.row_id == row_id);
    if already {
        focus_input(cx);
    } else if save(session, cx) {
        open(row_id, false, cx);
    }
    cx.notify();
}

/// Opens the name of `row_id` while no other one is open.
pub(super) fn open(row_id: &str, by_itself: bool, cx: &mut Context<DesktopSession>) {
    let back_to = row_focus(row_id, cx);
    let Some(row) = found_mut(row_id, cx) else {
        return;
    };
    row.draft = Some(row.name.clone());
    let text = row.name.text.clone();
    let input = draft_input(0.0, cx);
    input.update(cx, |input, cx| input.sync_external(&text, cx));
    let events = cx.subscribe(&input, |session, _, event, cx| match event {
        TextInputEvent::Change(text) => typed(text, cx),
        TextInputEvent::Submit => {
            save(session, cx);
        }
        _ => {}
    });
    step(cx).renaming = Some(Renaming {
        row_id: row_id.to_owned(),
        back_to,
        by_itself,
        _events: events,
    });
    focus_input(cx);
}

fn typed(text: &str, cx: &mut Context<DesktopSession>) {
    let Some(row_id) = step(cx).renaming.as_ref().map(|r| r.row_id.clone()) else {
        return;
    };
    if let Some(row) = found_mut(&row_id, cx) {
        row.draft = Some(AccountName::new(&row.login.provider, text));
        cx.notify();
    }
}

fn problem_of(row: &AccountRow) -> Option<&String> {
    match &row.state {
        RowState::Ready { problem, .. } => problem.as_ref(),
        _ => None,
    }
}

/// Saves the open name. One that cannot be used stays open and in view, and `false` comes back.
pub(super) fn save(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) -> bool {
    let view = step_view(session, cx);
    let Some(at) = view.rows.iter().position(|row| row.renaming) else {
        return true;
    };
    if problem_of(&view.rows[at]).is_some() {
        step(cx).scroll.scroll_to_item(at);
        focus_input(cx);
        cx.notify();
        return false;
    }
    let row_id = view.rows[at].id.clone();
    let draft = found_mut(&row_id, cx).and_then(|row| row.draft.take());
    if let Some(draft) = draft {
        rename(session, &row_id, draft.text, cx);
    }
    close(cx);
    true
}

/// Takes Esc while a name is open; `false` leaves it to the step, so a name that opened by itself never holds anyone there.
pub(super) fn dismiss(cx: &mut Context<DesktopSession>) -> bool {
    let step = step(cx);
    let Some(renaming) = &step.renaming else {
        return false;
    };
    let mut found = step.found.iter();
    let row = found.find(|row| row.row_id == renaming.row_id);
    let changed = row.is_some_and(|row| row.draft.as_ref() != Some(&row.name));
    if renaming.by_itself && !changed {
        return false;
    }
    close(cx);
    true
}

/// Closes the open name; what was typed and not saved is gone.
fn close(cx: &mut Context<DesktopSession>) {
    let step = step(cx);
    for row in &mut step.found {
        row.draft = None;
    }
    if let Some(renaming) = step.renaming.take() {
        step.focus_next = Some(renaming.back_to);
    }
    cx.notify();
}

/// Brings the open name in line with the rows on screen; `true` when that changed them.
/// A name nobody is changing can be unusable too, for example when the host refused it. Its field opens by itself.
pub(super) fn settle(view: &StepView, cx: &mut Context<DesktopSession>) -> bool {
    if view.compact && view.rows.iter().any(|row| row.renaming) {
        return false;
    }
    let step = step(cx);
    if step.renaming.take().is_some() {
        for row in &mut step.found {
            row.draft = None;
        }
        return true;
    }
    if !view.compact || view.stage == Stage::Copying {
        return false;
    }
    let Some(at) = view.rows.iter().position(|row| problem_of(row).is_some()) else {
        return false;
    };
    step.scroll.scroll_to_item(at);
    open(&view.rows[at].id, true, cx);
    true
}
