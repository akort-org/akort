//! What the buttons of Step 01 do.

use akort_client::v1;
use akort_proto::account_name::NamedAccount;
use akort_proto::upstream_identity::IdentityStrength;
use gpui::Context;

use crate::session::{AccountCopyRequest, DesktopSession, ManagementView, OnboardingStep};

use super::model::{FoundLogin, default_name};
use super::provider::Provider;
use super::state::{StepPage, found_mut, sign_ins, step, step_view};

const NEXT: OnboardingStep = OnboardingStep::Project;

pub(super) fn open_next_step(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    session.open_management(Some(ManagementView::Onboarding(NEXT)), cx);
}

pub(super) fn show_page(page: StepPage, cx: &mut Context<DesktopSession>) {
    step(cx).page = page;
    cx.notify();
}

pub(super) fn toggle(row_id: &str, cx: &mut Context<DesktopSession>) {
    if let Some(row) = found_mut(row_id, cx) {
        row.ticked = !row.ticked;
        cx.notify();
    }
}

pub(super) fn copy_ticked(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let view = step_view(session, cx);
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
        let provider = row.login.provider.key();
        let same = requests.iter().filter(|r| r.source.harness_key == provider);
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
    let provider = row.login.provider.key();
    let last = session
        .account_sources_for_harness(provider)
        .iter()
        .map(|source| source.priority)
        .max();
    // A token changes over time, so the host stores a login that has nothing better under its placeholder.
    let lasting = row
        .login
        .identities
        .first()
        .filter(|identity| identity.strength != IdentityStrength::Token);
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
    let (provider, name) = (row.login.provider, row.name.text.clone());
    session.start_named_sign_in(provider.key(), &name, cx);
}

/// Signs in without asking for a name first.
pub(super) fn sign_in(
    session: &mut DesktopSession,
    provider: Provider,
    cx: &mut Context<DesktopSession>,
) {
    let sign_ins = sign_ins(session);
    let name = default_name(provider, &step(cx).found, &sign_ins, &session.snapshot);
    session.start_named_sign_in(provider.key(), &name.text, cx);
}
