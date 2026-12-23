//! The accounts of one provider and the card that lists them.

use super::accounts_model::{AccountRow, provider_accounts, row_id};
use super::*;
use crate::session::SettingsAnchor;
use crate::views::settings::parts::anchor_target;

pub(super) struct PoolAccount<'a> {
    /// The row the Accounts table shows for it; its id is what every action is sent for.
    pub(super) row: AccountRow,
    /// `None` while the host reports only a sign-in source.
    pub(super) account: Option<&'a v1::Account>,
    pub(super) agents: usize,
    sources: Vec<&'a v1::AccountSource>,
}

fn source_id(source: &v1::AccountSource) -> &str {
    source.r#ref.as_ref().map_or("", |r| r.id.as_str())
}

impl PoolAccount<'_> {
    /// True for the row's id and for the id of a sign-in source it runs on.
    pub(super) fn answers_to(&self, id: &str) -> bool {
        self.row.id == id || self.sources.iter().any(|source| source_id(source) == id)
    }

    /// The sign-in folder the host reports, if it reports one.
    pub(super) fn home(&self) -> Option<String> {
        self.sources
            .iter()
            .filter(|source| !account_rows::is_stand_in(source))
            .find_map(|source| source.home_path.as_deref().filter(|path| !path.is_empty()))
            .map(crate::views::import_wizard::shorten_home_path)
    }
}

/// Accounts of `harness` in the order the Accounts table lists them.
pub(super) fn pool_accounts<'a>(
    snapshot: &'a StoreSnapshot,
    harness: &str,
    now: i64,
) -> Vec<PoolAccount<'a>> {
    let sources: Vec<(UnifiedAccountRow, &v1::AccountSource)> = snapshot
        .account_sources
        .values()
        .filter(|source| providers::same_provider(&source.harness_key, harness))
        .map(|source| (build_unified_account_row(snapshot, source, now), source))
        .collect();
    provider_accounts(snapshot, harness, now)
        .into_iter()
        .map(|row| PoolAccount {
            account: snapshot.accounts.get(&row.id),
            agents: snapshot.pins_on(&row.id),
            sources: sources
                .iter()
                .filter(|(source, _)| row_id(source) == row.id)
                .map(|(_, source)| *source)
                .collect(),
            row,
        })
        .collect()
}

pub(super) fn unsupported_reason(label: &str) -> String {
    format!("Accounts for {label} cannot be added from Akort")
}

pub(super) fn render_empty(target: &account_setup::AccountTarget, label: &str) -> Div {
    let body = if target.binding.is_some() {
        "Add an account so agents can run on this provider.".to_owned()
    } else {
        format!("{}.", unsupported_reason(label))
    };
    components::card().child(components::empty_state(
        "user-round",
        "No accounts connected",
        body,
    ))
}

pub(super) fn render_accounts_card(
    session: &DesktopSession,
    accounts: &[PoolAccount<'_>],
    narrow: bool,
    now: i64,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let rows: Vec<AnyElement> = accounts
        .iter()
        .map(|account| {
            let row = pool_account::render_account(session, account, narrow, now, bump, cx);
            let anchor = match &session.settings_anchor {
                Some(SettingsAnchor::Account(id)) if account.answers_to(id) => id.clone(),
                _ => account.row.id.clone(),
            };
            anchor_target(session, &SettingsAnchor::Account(anchor), row, cx).into_any_element()
        })
        .collect();
    rows_card(rows)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn reference(id: &str) -> Option<v1::Ref> {
        Some(v1::Ref {
            id: id.to_owned(),
            ..Default::default()
        })
    }

    fn snapshot(home: Option<&str>, identity: &str) -> StoreSnapshot {
        let mut snapshot = StoreSnapshot::default();
        for id in ["one", "two"] {
            Arc::make_mut(&mut snapshot.accounts).insert(
                id.to_owned(),
                v1::Account {
                    r#ref: reference(id),
                    harness_key: "codex".to_owned(),
                    label: "Same name".to_owned(),
                    ..Default::default()
                },
            );
        }
        Arc::make_mut(&mut snapshot.account_sources).insert(
            "one".to_owned(),
            v1::AccountSource {
                r#ref: reference("one"),
                harness_key: "codex".to_owned(),
                kind: Some(v1::AccountSourceKind::Local as i32),
                home_path: home.map(str::to_owned),
                upstream_identity: identity.to_owned(),
                ..Default::default()
            },
        );
        snapshot
    }

    fn homes(snapshot: &StoreSnapshot) -> Vec<(String, Option<String>)> {
        pool_accounts(snapshot, "codex", 0)
            .iter()
            .map(|a| (a.row.id.clone(), a.home()))
            .collect()
    }

    #[test]
    fn a_path_is_shown_only_for_the_account_the_host_reports_it_for() {
        let home = std::env::var("HOME").expect("HOME is set");
        let path = format!("{home}/state/accounts/codex/one");
        assert_eq!(
            homes(&snapshot(Some(&path), "me@example.com")),
            [
                (
                    "one".to_owned(),
                    Some("~/state/accounts/codex/one".to_owned())
                ),
                ("two".to_owned(), None)
            ]
        );
        assert_eq!(homes(&snapshot(None, "me"))[0].1, None);
        assert_eq!(
            homes(&snapshot(Some("/legacy/accounts/one"), "legacy:one"))[0].1,
            None,
            "a stand-in folder does not exist"
        );
    }
}
