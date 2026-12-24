//! What Step 01 remembers while the app runs, and the search for logins behind it.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use gpui::{App, BackgroundExecutor, Context, Entity, EntityId, FocusHandle, Global, ScrollHandle};

use akort_ui_kit::scan_slot::ScanSlot;
use akort_ui_kit::text_input::{
    TextInput, TextInputConfig, TextInputEvent, input_for, prune_text_inputs,
};
use akort_ui_kit::theme;
use akort_ui_session::session::{DesktopSession, OnboardingCapture};

use super::add_form::AddForm;
use super::capture;
use super::copy::{Progress, StepView};
use super::detect::{Detection, detect_logins};
use super::model::{
    AccountName, FoundLogin, SignIn, account_rows, merge_detection, settle_default_names,
};
use super::provider::Provider;
use super::rename::{self, Renaming};
use akort_ui_session::projects_cache::user_home_dir;

const NAME_INPUT_PREFIX: &str = "accounts-name-";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum StepPage {
    #[default]
    List,
    AddAccount,
}

/// Belongs to one gpui app, so a search never changes what another app shows.
#[derive(Default)]
pub(super) struct AccountsStep {
    session: Option<EntityId>,
    capture: Option<OnboardingCapture>,
    search: ScanSlot,
    pub(super) found: Vec<FoundLogin>,
    pub(super) not_copyable: Vec<Provider>,
    pub(super) page: StepPage,
    pub(super) form: AddForm,
    pub(super) renaming: Option<Renaming>,
    pub(super) scroll: ScrollHandle,
    row_focus: HashMap<String, FocusHandle>,
    /// Takes the keyboard on the next frame.
    pub(super) focus_next: Option<FocusHandle>,
    pub(super) subscribed: HashSet<EntityId>,
    /// Searched instead of the user's own home.
    home: Option<PathBuf>,
}

impl Global for AccountsStep {}

pub(super) fn step(cx: &mut App) -> &mut AccountsStep {
    cx.default_global()
}

/// Makes Step 01 search `home` instead of the user's own, from the next search on.
#[cfg(any(test, debug_assertions))]
pub fn search_accounts_in_for_tests(home: impl Into<PathBuf>, cx: &mut App) {
    let step = step(cx);
    step.home = Some(home.into());
    step.search.invalidate();
}

fn bind_session(session: EntityId, capture: Option<OnboardingCapture>, cx: &mut App) {
    if step(cx).session == Some(session) && step(cx).capture == capture {
        return;
    }
    let home = step(cx).home.take();
    *step(cx) = AccountsStep {
        session: Some(session),
        capture,
        home,
        ..AccountsStep::default()
    };
    prune_text_inputs(NAME_INPUT_PREFIX, None, cx);
}

/// Starts the search off the UI thread unless its result is current or it already runs.
fn ensure_search(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let demo = session.is_shadow();
    let capture = session.onboarding_capture();
    let step = step(cx);
    if capture == Some(OnboardingCapture::Checking) {
        return;
    }
    let Some(ticket) = step.search.begin() else {
        return;
    };
    if demo {
        if step.search.settle(ticket) {
            match capture {
                Some(capture) => capture::fill(capture, cx),
                None => {
                    take_detection(Detection::demo(), step);
                }
            }
        }
        return;
    }
    let told = step.home.clone();
    let home = home_to_search(told, cx.background_executor(), user_home_dir);
    let search = cx
        .background_executor()
        .spawn(async move { detect_logins(home.as_deref()) });
    cx.spawn(async move |this, cx| {
        let detection = search.await;
        this.update(cx, |session, cx| {
            let step = self::step(cx);
            // A refused result has to be searched again, which the next frame does.
            if step.search.settle(ticket) {
                for row_id in take_detection(detection, step) {
                    session.onboarding_accounts_batch.forget(&row_id);
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
}

/// A test finds logins only in a folder it names, never those of whoever runs it.
fn home_to_search(
    told: Option<PathBuf>,
    executor: &BackgroundExecutor,
    own: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    if told.is_none() && !executor.is_test() {
        return own();
    }
    told
}

fn take_detection(detection: Detection, step: &mut AccountsStep) -> Vec<String> {
    step.not_copyable = detection.not_copyable;
    merge_detection(&mut step.found, detection.logins)
}

pub(super) fn sign_ins(session: &DesktopSession) -> Vec<SignIn> {
    session
        .named_sign_ins()
        .iter()
        .map(|sign_in| SignIn {
            provider: Provider::of(sign_in.provider),
            account_id: sign_in.account.account_id.clone(),
            name: sign_in.account.label.clone(),
            phase: session.named_sign_in_phase(sign_in),
        })
        .collect()
}

/// The step as it stands now, with the live accounts merged in.
pub(in crate::onboarding) fn step_view(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> StepView {
    bind_session(cx.entity_id(), session.onboarding_capture(), cx);
    ensure_search(session, cx);
    let view = view_now(session, cx);
    if rename::settle(&view, cx) {
        return view_now(session, cx);
    }
    view
}

fn view_now(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> StepView {
    let sign_ins = sign_ins(session);
    let batch = &session.onboarding_accounts_batch;
    let step = step(cx);
    settle_default_names(&mut step.found, &sign_ins, &session.snapshot);
    let progress = Progress {
        checking: step.search.is_pending(),
        copying: batch.running,
        finished: batch.finished(),
        total: batch.copies.len(),
    };
    let rows = account_rows(&step.found, batch, &sign_ins, &session.snapshot);
    StepView {
        adding: (step.page == StepPage::AddAccount).then_some(step.form.provider),
        ..StepView::new(rows, progress, &step.not_copyable)
    }
}

pub(super) fn check_again(cx: &mut Context<DesktopSession>) {
    step(cx).search.invalidate();
    cx.notify();
}

pub(super) fn found_mut<'a>(row_id: &str, cx: &'a mut App) -> Option<&'a mut FoundLogin> {
    step(cx).found.iter_mut().find(|row| row.row_id == row_id)
}

/// What the keyboard is on when a row of the compact list has it.
pub(super) fn row_focus(row_id: &str, cx: &mut App) -> FocusHandle {
    if let Some(focus) = step(cx).row_focus.get(row_id) {
        return focus.clone();
    }
    let focus = cx.focus_handle();
    let rows = &mut step(cx).row_focus;
    rows.insert(row_id.to_owned(), focus.clone());
    focus
}

/// The name field of a found row, holding the name the row has.
pub(super) fn name_input(
    row_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let mut config = TextInputConfig::single_line("Account name");
    config.font_size = theme::size::NODE_TITLE + bump;
    let input = input_for(&format!("{NAME_INPUT_PREFIX}{row_id}"), config, cx);
    if let Some(name) = found_mut(row_id, cx).map(|row| row.name.text.clone())
        && input.read(cx).text() != name
    {
        input.update(cx, |input, cx| input.sync_external(&name, cx));
    }
    if step(cx).subscribed.insert(input.entity_id()) {
        let row_id = row_id.to_owned();
        cx.subscribe(&input, move |session, input, event, cx| {
            if matches!(event, TextInputEvent::Change(_)) {
                let text = input.read(cx).text().to_owned();
                rename(session, &row_id, text, cx);
            }
        })
        .detach();
    }
    input
}

pub(super) fn rename(
    session: &mut DesktopSession,
    row_id: &str,
    text: String,
    cx: &mut Context<DesktopSession>,
) {
    let Some(row) = found_mut(row_id, cx).filter(|row| row.name.text != text) else {
        return;
    };
    row.name = AccountName::new(row.login.provider, text);
    row.keeps_name = true;
    session.onboarding_accounts_batch.forget(row_id);
    cx.notify();
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
