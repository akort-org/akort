use std::sync::Arc;

use super::*;
use v1::AccountLifecycleStatus as Status;

const NOW: i64 = 1_000_000;

fn account(harness: &str, label: &str, status: Status) -> v1::Account {
    v1::Account {
        harness_key: harness.to_owned(),
        label: label.to_owned(),
        status: Some(status as i32),
        health: Some(v1::AccountHealth::Healthy as i32),
        ..Default::default()
    }
}

fn snapshot(accounts: &[(&str, v1::Account)]) -> StoreSnapshot {
    let provider = |key: &str, takes_accounts: bool| v1::ProviderDescriptor {
        provider_key: key.to_owned(),
        harness_key: key.to_owned(),
        hooks: Some(v1::ProviderHooks {
            auth_import: takes_accounts,
            ..Default::default()
        }),
        ..Default::default()
    };
    let providers = vec![
        provider("claude", true),
        provider("codex", true),
        provider("antigravity", true),
        provider("opencode", true),
        provider("nohooks", false),
    ];
    let mut snap = StoreSnapshot {
        provider_listing: akort_client::ProviderListing::Ready {
            providers: providers.into(),
            dropped: 0,
        },
        ..Default::default()
    };
    for (key, connection) in [
        ("claude", v1::HarnessConnection::Connected),
        ("codex", v1::HarnessConnection::Connected),
        ("opencode", v1::HarnessConnection::Available),
        ("nohooks", v1::HarnessConnection::Available),
        ("cursor", v1::HarnessConnection::Available),
        ("antigravity", v1::HarnessConnection::Disabled),
    ] {
        Arc::make_mut(&mut snap.harnesses).insert(
            key.to_owned(),
            v1::Harness {
                harness_key: key.to_owned(),
                label: key.to_uppercase(),
                connection: Some(connection as i32),
                ..Default::default()
            },
        );
    }
    for (id, account) in accounts {
        Arc::make_mut(&mut snap.accounts).insert((*id).to_owned(), account.clone());
    }
    snap
}

fn quota(snap: &mut StoreSnapshot, id: &str, window: &str, used: f64, resets: i64) {
    let mut row = v1::QuotaWindow {
        account_key: id.to_owned(),
        window_key: window.to_owned(),
        used_fraction: used,
        ..Default::default()
    };
    row.resets_at.get_or_insert_default().seconds = resets;
    Arc::make_mut(&mut snap.quotas).insert(format!("{id}-{window}"), row);
}

fn only(snap: &StoreSnapshot) -> AccountRow {
    let rows = table_rows(snap, NOW);
    let mut accounts = rows.iter().flat_map(|p| &p.accounts);
    let row = accounts.next().expect("one account").clone();
    assert!(accounts.next().is_none(), "one account");
    row
}

#[test]
fn providers_with_accounts_come_first_and_only_addable_ones_follow_empty() {
    let snap = snapshot(&[
        ("b", account("claude", "Team", Status::AccountStatusActive)),
        ("a", account("claude", "Max", Status::AccountStatusActive)),
    ]);
    let rows = table_rows(&snap, NOW);
    let shown: Vec<(&str, usize)> = rows
        .iter()
        .map(|p| (p.key.as_str(), p.accounts.len()))
        .collect();
    assert_eq!(shown, [("claude", 2), ("codex", 0), ("opencode", 0)]);
    assert_eq!(rows[0].accounts[0].label, "Max");
    assert_eq!(rows[0].accounts[1].label, "Team");
}

#[test]
fn an_account_without_a_measurement_is_never_zero_percent() {
    let mut team = account("claude", "Team", Status::AccountStatusActive);
    let row = only(&snapshot(&[("a", team.clone())]));
    assert_eq!(row.quota, Quota::Unknown);
    assert_eq!(row.quota.fraction(), None);
    assert_eq!(row.quota.text(), "Not reported");
    assert_eq!(reset_text(row.resets_at, NOW), "—");

    (team.slots_used, team.slots_total) = (Some(3), Some(4));
    let row = only(&snapshot(&[("a", team.clone())]));
    assert_eq!(row.quota.text(), "3 of 4 slots");
    assert_eq!(row.quota.fraction(), Some(0.75));
    team.slots_total = Some(0);
    assert_eq!(only(&snapshot(&[("a", team)])).quota, Quota::Unknown);
}

#[test]
fn the_fullest_window_that_still_runs_is_the_one_shown() {
    let mut snap = snapshot(&[("a", account("codex", "A", Status::AccountStatusActive))]);
    quota(&mut snap, "a", "five_hour", 0.2, NOW + 60);
    quota(&mut snap, "a", "seven_day", 0.9, NOW + 90_000);
    let row = only(&snap);
    assert_eq!(row.quota.text(), "90% used");
    assert_eq!(reset_text(row.resets_at, NOW), "in 1d 1h");

    quota(&mut snap, "a", "seven_day", 0.9, NOW - 5);
    assert_eq!(only(&snap).quota.text(), "20% used");
}

#[test]
fn every_state_has_its_own_pill_and_only_active_is_ready() {
    let state = |edit: fn(&mut v1::Account)| {
        let mut row = account("codex", "A", Status::AccountStatusActive);
        edit(&mut row);
        only(&snapshot(&[("a", row)])).state
    };
    assert_eq!(state(|_| {}), AccountState::Active);
    assert_eq!(
        state(|a| a.status = Some(Status::AccountStatusCooldown as i32)),
        AccountState::OutOfQuota
    );
    assert_eq!(
        state(|a| a.status = Some(Status::AccountStatusDraining as i32)),
        AccountState::Pausing
    );
    assert_eq!(
        state(|a| a.status = Some(Status::AccountStatusDisabled as i32)),
        AccountState::TurnedOff
    );
    assert_eq!(
        state(|a| a.status = Some(Status::AccountStatusDisconnected as i32)),
        AccountState::Disconnected
    );
    assert_eq!(
        state(|a| a.pending_status = Some(Status::AccountStatusDisconnected as i32)),
        AccountState::Disconnecting
    );
    assert_eq!(
        state(|a| a.health = Some(v1::AccountHealth::Unhealthy as i32)),
        AccountState::NotResponding
    );
    assert_eq!(state(|a| a.status = None), AccountState::Unknown);
    let mark = |a: &mut v1::Account| a.sign_in_required = Some("Sign in again.".to_owned());
    assert_eq!(state(mark), AccountState::Rejected);
    assert_eq!(
        state(|a| a.sign_in_required = Some(String::new())),
        AccountState::Active
    );

    let off = snapshot(&[(
        "a",
        account("antigravity", "A", Status::AccountStatusActive),
    )]);
    assert_eq!(only(&off).state, AccountState::TurnedOff);
}

#[test]
fn a_sign_in_source_joins_its_account_or_stands_alone_as_unchecked() {
    let source = |id: &str, enabled: bool, priority: u32| v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: String::new(),
        }),
        harness_key: "codex".to_owned(),
        label: format!("Source {id}"),
        enabled,
        priority,
        ..Default::default()
    };
    let mut snap = snapshot(&[("a", account("codex", "A", Status::AccountStatusActive))]);
    let sources = Arc::make_mut(&mut snap.account_sources);
    sources.insert("a".to_owned(), source("a", true, 1));
    sources.insert("new".to_owned(), source("new", true, 0));
    let rows = table_rows(&snap, NOW);
    let codex = rows.iter().find(|p| p.key == "codex").expect("codex");
    let shown: Vec<(&str, AccountState)> = codex
        .accounts
        .iter()
        .map(|a| (a.label.as_str(), a.state))
        .collect();
    assert_eq!(
        shown,
        [
            ("Source new", AccountState::Unknown),
            ("A", AccountState::Active)
        ],
        "in sign-in order"
    );

    let sources = Arc::make_mut(&mut snap.account_sources);
    sources.remove("new");
    sources.insert("a".to_owned(), source("a", false, 1));
    assert_eq!(only(&snap).state, AccountState::TurnedOff);
}

#[test]
fn the_summary_counts_ready_accounts_and_names_what_is_wrong() {
    let mut studio = account("codex", "Studio", Status::AccountStatusCooldown);
    studio.resets_at.get_or_insert_default().seconds = NOW + 2 * 3600 + 25 * 60;
    let mut accounts = vec![
        ("a", account("claude", "Max", Status::AccountStatusActive)),
        ("b", studio),
    ];
    let say = |accounts: &[(&str, v1::Account)], now: i64| {
        summary(&table_rows(&snapshot(accounts), now), now)
    };
    assert_eq!(say(&[], NOW), None);
    assert_eq!(
        say(&accounts[..1], NOW).as_deref(),
        Some("Your account is ready.")
    );
    assert_eq!(
        say(&accounts, NOW).as_deref(),
        Some("1 of 2 accounts ready. CODEX Studio is out of quota for another 2h 25m.")
    );
    assert_eq!(
        say(&accounts, NOW + 8700).as_deref(),
        Some("1 of 2 accounts ready. CODEX Studio is out of quota and should be back soon.")
    );
    for id in ["c", "d"] {
        accounts.push((id, account("claude", id, Status::AccountStatusDisconnected)));
    }
    assert_eq!(
        say(&accounts, NOW).as_deref(),
        Some(
            "1 of 4 accounts ready. CODEX Studio is out of quota for another 2h 25m. CLAUDE c is disconnected. 1 more is not ready."
        )
    );
}

#[test]
fn a_reset_counts_down_and_then_stops_asking_for_repaints() {
    for (left, text) in [
        (8700, "in 2h 25m"),
        (8641, "in 2h 25m"),
        (8640, "in 2h 24m"),
        (3600, "in 1h 00m"),
        (61, "in 2m"),
        (59, "in 59s"),
        (0, "soon"),
        (-5, "soon"),
    ] {
        assert_eq!(reset_text(Some(NOW + left), NOW), text, "{left}");
    }
    let mut snap = snapshot(&[("a", account("codex", "A", Status::AccountStatusActive))]);
    quota(&mut snap, "a", "five_hour", 0.2, NOW + 60);
    assert!(counts_down(&table_rows(&snap, NOW), NOW));
    assert!(!counts_down(&table_rows(&snap, NOW + 60), NOW + 60));
}
