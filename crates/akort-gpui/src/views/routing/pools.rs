//! The accounts of one provider and the card that lists them.

use super::*;
use crate::session::SettingsAnchor;
use crate::views::settings::parts::anchor_target;

pub(super) struct PoolAccount<'a> {
    /// The host's own id, which every action is sent for.
    pub(super) id: &'a str,
    pub(super) account: &'a v1::Account,
    pub(super) agents: usize,
    sources: Vec<&'a v1::AccountSource>,
}

fn source_id(source: &v1::AccountSource) -> &str {
    source.r#ref.as_ref().map_or("", |r| r.id.as_str())
}

impl PoolAccount<'_> {
    /// True for the account's id and for the id of a sign-in source it runs on.
    pub(super) fn answers_to(&self, id: &str) -> bool {
        self.id == id || self.sources.iter().any(|source| source_id(source) == id)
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

/// Accounts of `harness` in the order they are listed.
pub(super) fn pool_accounts<'a>(
    snapshot: &'a StoreSnapshot,
    harness: &str,
) -> Vec<PoolAccount<'a>> {
    let joined: Vec<(&v1::AccountSource, &v1::Account)> = snapshot
        .account_sources
        .iter()
        .filter_map(|(id, source)| {
            let account = snapshot.account_source_status(id)?.account?;
            Some((source, account))
        })
        .collect();
    let mut accounts: Vec<PoolAccount<'a>> = snapshot
        .accounts
        .iter()
        .filter(|(_, account)| providers::same_provider(&account.harness_key, harness))
        .map(|(id, account)| PoolAccount {
            id,
            account,
            agents: snapshot.pins_on(id),
            sources: joined
                .iter()
                .filter(|(_, owner)| std::ptr::eq(*owner, account))
                .map(|(source, _)| *source)
                .collect(),
        })
        .collect();
    accounts.sort_by(|a, b| {
        let key =
            |row: &PoolAccount<'a>| (account_rank(&row.account.label), row.account.label.clone());
        key(a).cmp(&key(b)).then_with(|| a.id.cmp(b.id))
    });
    accounts
}

fn account_rank(label: &str) -> usize {
    ["North", "Team", "Studio"]
        .iter()
        .position(|known| *known == label)
        .unwrap_or(3)
}

pub(super) fn unsupported_reason(label: &str) -> String {
    format!("Accounts for {label} cannot be added from Akort")
}

pub(super) fn render_accounts_card(
    session: &DesktopSession,
    target: &account_setup::AccountTarget,
    label: &str,
    accounts: &[PoolAccount<'_>],
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    if accounts.is_empty() {
        let body = if target.binding.is_some() {
            "Add an account so agents can run on this provider.".to_owned()
        } else {
            format!("{}.", unsupported_reason(label))
        };
        return components::card().child(components::empty_state(
            "user-round",
            "No accounts connected",
            body,
        ));
    }
    let rows: Vec<AnyElement> = accounts
        .iter()
        .map(|account| {
            let row = pool_account::render_account(session, account, narrow, bump, cx);
            let anchor = match &session.settings_anchor {
                Some(SettingsAnchor::Account(id)) if account.answers_to(id) => id.clone(),
                _ => account.id.to_owned(),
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

    fn homes(snapshot: &StoreSnapshot) -> Vec<(&str, Option<String>)> {
        pool_accounts(snapshot, "codex")
            .iter()
            .map(|a| (a.id, a.home()))
            .collect()
    }

    #[test]
    fn a_path_is_shown_only_for_the_account_the_host_reports_it_for() {
        let home = std::env::var("HOME").expect("HOME is set");
        let path = format!("{home}/state/accounts/codex/one");
        assert_eq!(
            homes(&snapshot(Some(&path), "me@example.com")),
            [
                ("one", Some("~/state/accounts/codex/one".to_owned())),
                ("two", None)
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
