//! What the buttons of Step 01 do.

use akort_accounts::account_name::NamedAccount;
use akort_accounts::upstream_identity::IdentityStrength;
use akort_client::v1;
use gpui::{Context, Focusable as _};

use akort_ui_session::session::{
    AccountCopyRequest, DesktopSession, ManagementView, OnboardingStep,
};

use super::add_form::{self, AddForm};
use super::copy::StepView;
use super::found::FoundLogin;
use super::model::{RowState, SIGN_IN_ROW, default_name};
use super::rename;
use super::state::{StepPage, found_mut, sign_ins, step, step_view};

const NEXT: OnboardingStep = OnboardingStep::Project;

pub(super) fn open_next_step(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    session.open_management(Some(ManagementView::Onboarding(NEXT)), cx);
}

pub(super) fn show_list(cx: &mut Context<DesktopSession>) {
    step(cx).page = StepPage::List;
    cx.notify();
}

/// Takes Esc for what is open inside the step.
#[doc(hidden)]
pub fn dismiss_inside_step(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> bool {
    let here = Some(ManagementView::Onboarding(OnboardingStep::Connect));
    if session.active_management != here {
        return false;
    }
    if step(cx).page == StepPage::AddAccount {
        show_list(cx);
        return true;
    }
    rename::dismiss(cx)
}

pub(super) fn open_add_form(cx: &mut Context<DesktopSession>) {
    show_form(AddForm::default(), cx);
}

fn show_form(form: AddForm, cx: &mut Context<DesktopSession>) {
    let step = step(cx);
    step.form = form;
    step.page = StepPage::AddAccount;
    focus_form_name(cx);
    cx.notify();
}

pub(super) fn focus_form_name(cx: &mut Context<DesktopSession>) {
    let focus = add_form::name_input(0.0, cx).focus_handle(cx);
    step(cx).focus_next = Some(focus);
}

/// Opens the form again for a sign-in whose name the host did not take.
pub(super) fn change_refused_name(
    session: &mut DesktopSession,
    row_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    let account_id = row_id.strip_prefix(SIGN_IN_ROW).unwrap_or(row_id);
    let sign_ins = sign_ins(session);
    let Some(refused) = sign_ins.iter().find(|s| s.account_id == account_id) else {
        return;
    };
    let form = AddForm {
        provider: Some(refused.provider.clone()),
        name: refused.name.clone(),
        replaces: Some((refused.provider.clone(), refused.account_id.clone())),
    };
    show_form(form, cx);
}

/// Ticks every account that can be ticked, or none when all of them are.
pub(super) fn toggle_all(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let view = step_view(session, cx);
    let (ticked, all) = view.selected();
    set_ticks(&view, ticked < all, cx);
}

fn set_ticks(view: &StepView, ticked: bool, cx: &mut Context<DesktopSession>) {
    let ready = |row_id: &str| {
        let row = view.rows.iter().find(|row| row.id == row_id);
        row.is_some_and(|row| matches!(row.state, RowState::Ready { .. }))
    };
    for row in &mut step(cx).found {
        if ready(&row.row_id) {
            row.ticked = ticked;
        }
    }
    cx.notify();
}

pub(super) fn toggle(row_id: &str, cx: &mut Context<DesktopSession>) {
    if let Some(row) = found_mut(row_id, cx) {
        row.ticked = !row.ticked;
        cx.notify();
    }
}

pub(super) fn copy_ticked(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let saved = rename::save(session, cx);
    let view = step_view(session, cx);
    if !saved && view.rows.iter().any(|row| row.renaming && row.is_ticked()) {
        return;
    }
    let ticked = view.rows.iter().filter(|row| row.is_ticked());
    let row_ids: Vec<String> = ticked.map(|row| row.id.clone()).collect();
    copy_rows(session, &row_ids, cx);
}

/// Copies these rows, or none when one of their names is not usable.
pub(super) fn copy_rows(
    session: &mut DesktopSession,
    row_ids: &[String],
    cx: &mut Context<DesktopSession>,
) {
    let mut requests: Vec<AccountCopyRequest> = Vec::new();
    for row in &step(cx).found {
        if !row_ids.contains(&row.row_id) {
            continue;
        }
        let Ok(named) = &row.name.named else {
            tracing::warn!(row_id = %row.row_id, "nothing was copied: an account name is not usable");
            return;
        };
        let provider = &row.login.provider;
        let same = requests
            .iter()
            .filter(|r| r.source.harness_key == **provider);
        requests.push(copy_request(session, row, named, same.count() as u32));
    }
    for row in &mut step(cx).found {
        if row_ids.contains(&row.row_id) {
            row.keeps_name = true;
            row.signing_in = false;
        }
    }
    session.copy_onboarding_accounts(requests, Some(NEXT), cx);
}

fn copy_request(
    session: &DesktopSession,
    row: &FoundLogin,
    named: &NamedAccount,
    place: u32,
) -> AccountCopyRequest {
    let provider = &*row.login.provider;
    let last = session
        .account_sources_for_harness(provider)
        .iter()
        .map(|source| source.priority)
        .max();
    // A token changes over time, so the host stores a login that has nothing better under its placeholder.
    let lasting = row
        .login
        .identities
        .iter()
        .find(|identity| identity.strength != IdentityStrength::Token);
    let source = v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".to_owned(),
            id: named.account_id.clone(),
            revision: 1,
            environment_id: session.snapshot.environment_id.clone(),
        }),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: provider.to_owned(),
        label: named.label.clone(),
        priority: last
            .map_or(0, |p| p.saturating_add(1))
            .saturating_add(place),
        enabled: true,
        upstream_identity: lasting.map_or_else(
            || named.upstream_identity.clone(),
            |identity| identity.key.clone(),
        ),
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        generation: 1,
        ..Default::default()
    };
    AccountCopyRequest {
        row_id: row.row_id.clone(),
        source,
        import_source_path: Some(row.login.folder.clone()),
    }
}

/// Signs in for a found login whose copy failed, under the name the row has.
pub(super) fn sign_in_instead(
    session: &mut DesktopSession,
    row_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    let Some(row) = found_mut(row_id, cx) else {
        return;
    };
    row.signing_in = true;
    let (provider, name) = (row.login.provider.clone(), row.name.text.clone());
    session.start_named_sign_in(&provider, &name, cx);
}

/// Signs in without asking for a name first.
pub(super) fn sign_in(
    session: &mut DesktopSession,
    provider: &str,
    cx: &mut Context<DesktopSession>,
) {
    let sign_ins = sign_ins(session);
    let name = default_name(provider, &step(cx).found, &sign_ins, &session.snapshot);
    session.start_named_sign_in(provider, &name.text, cx);
}
