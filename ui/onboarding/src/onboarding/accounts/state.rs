//! What Step 01 remembers while the app runs, and the search for logins behind it.

use std::collections::{HashMap, HashSet};

use akort_client::v1;
use gpui::{App, Context, Entity, EntityId, FocusHandle, Global, ScrollHandle, Subscription};

use akort_ui_kit::scan_slot::ScanSlot;
use akort_ui_kit::text_input::{
    TextInput, TextInputConfig, TextInputEvent, input_for, prune_text_inputs,
};
use akort_ui_kit::theme;
use akort_ui_session::session::{
    DesktopSession, ManagementView, OnboardingCapture, OnboardingStep,
};

use super::add_form::AddForm;
use super::capture;
use super::copy::{Progress, Stage, StepView};
use super::found::{AccountName, FoundLogin, merge_logins};
use super::model::{SignIn, account_rows, settle_default_names};
use super::notes::{SearchEnd, Sources};
use super::rename::{self, Renaming};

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
    /// Step 01 was the visible page when it was last looked at.
    open: bool,
    /// Notices that the page was left without being drawn again.
    _left: Option<Subscription>,
    /// A search was asked for since the step belongs to its session.
    asked: bool,
    search: ScanSlot,
    pub(super) found: Vec<FoundLogin>,
    /// What the last answered search could not do.
    pub(super) issues: Vec<v1::LocalLoginIssue>,
    /// `None` until a search was answered.
    end: Option<SearchEnd>,
    pub(super) page: StepPage,
    pub(super) form: AddForm,
    pub(super) renaming: Option<Renaming>,
    pub(super) scroll: ScrollHandle,
    row_focus: HashMap<String, FocusHandle>,
    /// Takes the keyboard on the next frame.
    pub(super) focus_next: Option<FocusHandle>,
    pub(super) subscribed: HashSet<EntityId>,
}

impl Global for AccountsStep {}

pub(super) fn step(cx: &mut App) -> &mut AccountsStep {
    cx.default_global()
}

impl AccountsStep {
    fn is_searching(&self) -> bool {
        self.asked && self.search.is_pending()
    }

    /// One that has not ended yet is the new one.
    fn ask_for_search(&mut self) {
        if !self.is_searching() {
            self.asked = true;
            self.search.invalidate();
        }
    }
}

fn is_open(session: &DesktopSession) -> bool {
    let connect = ManagementView::Onboarding(OnboardingStep::Connect);
    !session.settings_open && session.active_management == Some(connect)
}

fn bind_session(capture: Option<OnboardingCapture>, cx: &mut Context<DesktopSession>) {
    let session = cx.entity_id();
    if step(cx).session == Some(session) && step(cx).capture == capture {
        return;
    }
    let left = cx.observe_self(|session, cx| {
        if !is_open(session) {
            step(cx).open = false;
        }
    });
    *step(cx) = AccountsStep {
        session: Some(session),
        capture,
        _left: Some(left),
        ..AccountsStep::default()
    };
    prune_text_inputs(NAME_INPUT_PREFIX, None, cx);
}

/// Opening the step asks for a new search; drawing it again does not.
fn note_opening(session: &DesktopSession, cx: &mut App) {
    let step = step(cx);
    let was_open = std::mem::replace(&mut step.open, is_open(session));
    if step.open && !was_open {
        step.ask_for_search();
    }
}

/// Starts the search that was asked for, once no login is being copied.
fn ensure_search(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let capture = session.onboarding_capture();
    if capture == Some(OnboardingCapture::Checking) {
        return;
    }
    if !step(cx).asked || (capture.is_none() && session.onboarding_accounts_batch.running) {
        return;
    }
    let Some(ticket) = step(cx).search.begin() else {
        return;
    };
    if let Some(capture) = capture {
        if step(cx).search.settle(ticket) {
            capture::fill(capture, session, cx);
        }
        return;
    }
    let search = session.rt.spawn(session.store.scan_local_logins());
    cx.spawn(async move |this, cx| {
        let answer = match search.await {
            Ok(Ok(scan)) => Ok(scan),
            Ok(Err(error)) => Err(error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        this.update(cx, |session, cx| {
            cx.notify();
            // Its rows must stand still, so the search starts over after the copy.
            if session.onboarding_accounts_batch.running {
                return;
            }
            let step = self::step(cx);
            if step.search.settle(ticket) {
                for row_id in take_answer(answer, step) {
                    session.onboarding_accounts_batch.forget(&row_id);
                }
            }
        })
        .ok();
    })
    .detach();
}

/// Without a new scan the rows stay as they are. Returns the ids no earlier copy result belongs to: of rows that are gone or new.
fn take_answer(
    answer: Result<Option<v1::LocalLoginScan>, String>,
    step: &mut AccountsStep,
) -> Vec<String> {
    match answer {
        Ok(Some(scan)) => {
            step.end = Some(SearchEnd::Searched);
            step.issues = scan.issues;
            let logins = scan.logins.into_iter().map(Into::into).collect();
            let known: HashSet<String> = step.found.iter().map(|row| row.row_id.clone()).collect();
            let mut stale = merge_logins(&mut step.found, logins);
            let ids = step.found.iter().map(|row| &row.row_id);
            stale.extend(ids.filter(|id| !known.contains(*id)).cloned());
            stale
        }
        Ok(None) => {
            step.end = Some(SearchEnd::NotSearched);
            Vec::new()
        }
        Err(error) => {
            tracing::warn!(%error, "the host's computer was not searched for logins");
            step.end = Some(SearchEnd::Failed(error));
            Vec::new()
        }
    }
}

pub(super) fn sign_ins(session: &DesktopSession) -> Vec<SignIn> {
    session
        .named_sign_ins()
        .iter()
        .map(|sign_in| SignIn {
            provider: sign_in.provider.clone(),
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
    bind_session(session.onboarding_capture(), cx);
    note_opening(session, cx);
    ensure_search(session, cx);
    let view = view_now(session, cx);
    if rename::settle(&view, cx) {
        return view_now(session, cx);
    }
    view
}

/// Step 01 is open and its search has not ended; the board that shows a running search is never waited for.
pub fn awaits_account_search(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> bool {
    if !is_open(session) || session.onboarding_capture() == Some(OnboardingCapture::Checking) {
        return false;
    }
    let view = step_view(session, cx);
    view.searching || view.stage == Stage::Checking
}

fn view_now(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> StepView {
    let sign_ins = sign_ins(session);
    let batch = &session.onboarding_accounts_batch;
    let step = step(cx);
    settle_default_names(&mut step.found, &sign_ins, &session.snapshot);
    let rows = account_rows(&step.found, batch, &sign_ins, &session.snapshot);
    let searching = step.is_searching();
    let progress = Progress {
        checking: searching && (step.end.is_none() || rows.is_empty()),
        copying: batch.running,
        finished: batch.finished(),
        total: batch.copies.len(),
    };
    let sources = Sources {
        snapshot: &session.snapshot,
        found: &step.found,
        issues: &step.issues,
        end: step.end.as_ref().unwrap_or(&SearchEnd::Searched),
    };
    let mut view = StepView::new(rows, progress, sources);
    view.searching = searching;
    if step.page == StepPage::AddAccount && (view.can_add() || step.form.provider.is_some()) {
        view.adding = step.form.chosen(&view.sign_ins, &session.snapshot);
    }
    view
}

pub(super) fn check_again(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    if session.onboarding_accounts_batch.running {
        return;
    }
    step(cx).ask_for_search();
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
    row.name = AccountName::new(&row.login.provider, text);
    row.keeps_name = true;
    session.onboarding_accounts_batch.forget(row_id);
    cx.notify();
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;
