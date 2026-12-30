use super::super::provider::tests::{demo_five, listing};
use super::*;
use akort_accounts::upstream_identity::{IdentityStrength, UpstreamIdentity};
use akort_ui_session::session::{AccountCopy, found_row_id};

pub(in super::super) fn login(provider: &str, key: &str) -> DetectedLogin {
    let strength = match key.contains("-token:") {
        true => IdentityStrength::Token,
        false => IdentityStrength::Account,
    };
    let identities = (!key.is_empty()).then(|| UpstreamIdentity {
        key: key.to_owned(),
        strength,
    });
    DetectedLogin {
        provider: provider.into(),
        folder: format!("/home/me/.{provider}"),
        identities: identities.into_iter().collect(),
    }
}

pub(in super::super) fn found_two() -> Vec<FoundLogin> {
    let logins = [
        login("claude", "claude-acct:1"),
        login("codex", "codex-email:1"),
    ];
    let rows = logins.into_iter();
    rows.map(|login| FoundLogin::new(found_row_id(&login.provider), login))
        .collect()
}

/// A snapshot with these accounts: id, name, identity and whether each is enabled.
pub(in super::super) fn accounts(rows: &[(&str, &str, &str, bool)]) -> StoreSnapshot {
    let mut snapshot = listing(demo_five());
    let sources = Arc::make_mut(&mut snapshot.account_sources);
    for (id, label, identity, enabled) in rows {
        let source = v1::AccountSource {
            harness_key: id.split('-').next().unwrap().to_owned(),
            label: (*label).to_owned(),
            upstream_identity: (*identity).to_owned(),
            enabled: *enabled,
            ..Default::default()
        };
        sources.insert((*id).to_owned(), source);
    }
    snapshot
}

pub(in super::super) fn batch(states: &[(&str, AccountCopyState)]) -> AccountsBatch {
    let copies = states.iter().map(|(row_id, state)| AccountCopy {
        row_id: (*row_id).to_owned(),
        state: state.clone(),
    });
    AccountsBatch {
        running: false,
        copies: copies.collect(),
    }
}

pub(in super::super) fn added(id: &str) -> AccountCopyState {
    AccountCopyState::Added {
        account_id: id.to_owned(),
    }
}

pub(in super::super) fn sign_in(id: &str, name: &str, phase: NamedSignInPhase) -> SignIn {
    SignIn {
        provider: id.split('-').next().unwrap().into(),
        account_id: id.to_owned(),
        name: name.to_owned(),
        phase,
    }
}

fn shown(rows: &[AccountRow]) -> Vec<(&str, &RowState)> {
    rows.iter()
        .map(|row| (row.id.as_str(), &row.state))
        .collect()
}

fn ready(ticked: bool) -> RowState {
    RowState::Ready {
        ticked,
        problem: None,
    }
}

#[test]
fn found_logins_start_ticked_with_a_default_name() {
    let mut found = found_two();
    let rows = account_rows(&found, &AccountsBatch::default(), &[], &accounts(&[]));
    assert_eq!(
        shown(&rows),
        [
            ("found-claude", &ready(true)),
            ("found-codex", &ready(true))
        ]
    );
    assert!(rows.iter().all(|row| row.name == "Personal"));

    let snapshot = accounts(&[
        ("claude-personal", "Personal", "claude-acct:9", true),
        ("claude-personal-2", "Personal 2", "claude-acct:8", false),
    ]);
    settle_default_names(&mut found, &[], &snapshot);
    assert_eq!(
        found[0].name.text, "Personal 3",
        "a removed one keeps its name"
    );
    assert_eq!(found[1].name.text, "Personal");

    let waiting = [sign_in(
        "codex-personal",
        "Personal",
        NamedSignInPhase::Open,
    )];
    settle_default_names(&mut found, &waiting, &snapshot);
    assert_eq!(found[1].name.text, "Personal 2");
    let next = default_name("codex", &found, &waiting, &snapshot);
    assert_eq!(next.text, "Personal 3");
}

#[test]
fn a_typed_name_is_never_replaced_but_checked() {
    let mut found = found_two();
    let snapshot = accounts(&[("claude-work", "Work", "claude-acct:9", true)]);
    let problem = |found: &[FoundLogin]| {
        let rows = account_rows(found, &AccountsBatch::default(), &[], &snapshot);
        let row = rows.iter().find(|row| row.id == "found-claude").unwrap();
        match &row.state {
            RowState::Ready { problem, .. } => problem.clone().unwrap_or_default(),
            other => panic!("{other:?}"),
        }
    };
    found[0].keeps_name = true;
    for (name, expected) in [
        ("Client", ""),
        ("", "Enter a name"),
        ("a/b", "/ or \\"),
        ("con", "reserved"),
        ("wORK", "Claude already has an account with this name"),
    ] {
        found[0].name = AccountName::new("claude", name);
        settle_default_names(&mut found, &[], &snapshot);
        assert_eq!(found[0].name.text, name);
        let said = problem(&found);
        assert!(said.contains(expected), "{name}: {said}");
        assert_eq!(said.is_empty(), expected.is_empty());
    }
    found[0].ticked = false;
    assert_eq!(
        problem(&found),
        "",
        "an unticked name stands in nobody's way"
    );
}

#[test]
fn a_login_that_is_an_enabled_account_cannot_be_ticked() {
    let found = found_two();
    let rows = |enabled| {
        let snapshot = accounts(&[("claude-work", "Work", "claude-acct:1", enabled)]);
        account_rows(&found, &AccountsBatch::default(), &[], &snapshot)
    };
    let connected = RowState::AlreadyConnected {
        label: Some("Work".to_owned()),
    };
    assert_eq!(
        shown(&rows(true)),
        [("found-claude", &connected), ("found-codex", &ready(true))],
        "one login is one row"
    );
    assert_eq!(
        rows(false)[0].state,
        ready(true),
        "a removed account is free"
    );
}

#[test]
fn any_key_of_a_login_finds_its_account() {
    let mut found = found_two();
    found[0].login.identities.push(UpstreamIdentity {
        key: "claude-email:2".to_owned(),
        strength: IdentityStrength::Account,
    });
    let snapshot = accounts(&[("claude-work", "Work", "claude-email:2", true)]);
    let rows = account_rows(&found, &AccountsBatch::default(), &[], &snapshot);
    assert!(matches!(rows[0].state, RowState::AlreadyConnected { .. }));
}

#[test]
fn copying_never_moves_a_row_and_an_account_is_shown_once() {
    let mut found = found_two();
    found[1].ticked = false;
    let snapshot = accounts(&[
        ("claude-personal", "Personal", "claude-acct:1", true),
        ("claude-work", "Work", "claude-acct:2", true),
        ("opencode-home", "Home", "local:opencode:home", true),
    ]);
    let states = [("found-claude", added("claude-personal"))];
    let rows = account_rows(&found, &batch(&states), &[], &snapshot);
    assert_eq!(
        shown(&rows),
        [
            ("found-claude", &RowState::Added),
            ("claude-work", &RowState::Added),
            ("found-codex", &ready(false)),
            ("opencode-home", &RowState::Added),
        ]
    );
    let not_read_back = account_rows(&found, &batch(&states), &[], &accounts(&[]));
    assert_eq!(not_read_back[0].state, RowState::Added);
    let removed = accounts(&[("claude-personal", "Personal", "claude-acct:1", false)]);
    let again = account_rows(&found, &batch(&states), &[], &removed);
    assert!(again[0].is_ticked(), "a removed account can be added again");
}

#[test]
fn a_refused_duplicate_names_the_account_it_is() {
    let found = found_two();
    let states = [(
        "found-claude",
        AccountCopyState::AlreadyConnected {
            account_id: "claude-old".to_owned(),
        },
    )];
    let snapshot = accounts(&[("claude-old", "Old", "local:claude:old", true)]);
    let rows = account_rows(&found, &batch(&states), &[], &snapshot);
    let label = Some("Old".to_owned());
    assert_eq!(rows[0].state, RowState::AlreadyConnected { label });
    assert_eq!(rows.len(), 2);
    let unknown = account_rows(&found, &batch(&states), &[], &accounts(&[]));
    assert_eq!(unknown[0].state, RowState::AlreadyConnected { label: None });
}

#[test]
fn a_name_the_host_refused_goes_back_to_its_field() {
    let found = found_two();
    let states = [(
        "found-codex",
        AccountCopyState::Failed(AccountCopyFailure::NameTaken),
    )];
    let rows = account_rows(&found, &batch(&states), &[], &accounts(&[]));
    let RowState::Ready { ticked, problem } = &rows[1].state else {
        panic!("{:?}", rows[1]);
    };
    assert!(*ticked && problem.as_ref().is_some_and(|p| p.contains("this name")));
}

#[test]
fn a_sign_in_takes_the_place_of_the_failed_copy_it_is_for() {
    let mut found = found_two();
    let failed = AccountCopyState::Failed(AccountCopyFailure::NoLogin);
    let states = batch(&[("found-codex", failed)]);
    let ids = |found: &[FoundLogin], sign_ins: &[SignIn], snapshot: &StoreSnapshot| {
        let rows = account_rows(found, &states, sign_ins, snapshot);
        rows.into_iter().map(|row| row.id).collect::<Vec<_>>()
    };
    let none = accounts(&[]);
    let waiting = [sign_in(
        "codex-personal",
        "Personal",
        NamedSignInPhase::Open,
    )];
    assert_eq!(ids(&found, &[], &none), ["found-claude", "found-codex"]);
    found[1].signing_in = true;
    assert_eq!(
        ids(&found, &waiting, &none),
        ["found-claude", "sign-in-codex-personal"]
    );
    assert_eq!(ids(&found, &[], &none), ["found-claude", "found-codex"]);
    let done = [sign_in(
        "codex-personal",
        "Personal",
        NamedSignInPhase::Added,
    )];
    let snapshot = accounts(&[("codex-personal", "Personal", "codex-email:3", true)]);
    assert_eq!(
        ids(&found, &done, &snapshot),
        ["found-claude", "codex-personal"]
    );
}

#[test]
fn open_sign_ins_come_last_and_finished_ones_join_their_provider() {
    let found = found_two();
    let phases = [
        (
            NamedSignInPhase::Starting,
            RowState::SigningIn { opening: true },
        ),
        (
            NamedSignInPhase::Open,
            RowState::SigningIn { opening: false },
        ),
        (
            NamedSignInPhase::Refused {
                at: RefusedAt::SignIn,
                message: "No.".to_owned(),
            },
            RowState::SignInFailed {
                reason: "No.".to_owned(),
                at_name: false,
            },
        ),
        (
            NamedSignInPhase::AlreadyConnected {
                label: "Work".to_owned(),
            },
            RowState::AlreadyConnected {
                label: Some("Work".to_owned()),
            },
        ),
    ];
    for (phase, state) in phases {
        let sign_ins = [sign_in("claude-new", "New", phase)];
        let rows = account_rows(&found, &AccountsBatch::default(), &sign_ins, &accounts(&[]));
        assert_eq!(rows[2].id, "sign-in-claude-new");
        assert_eq!(rows[2].state, state);
        assert!(!rows[2].is_ticked() && !rows[2].is_usable());
    }
    let sign_ins = [sign_in("claude-new", "New", NamedSignInPhase::Added)];
    let rows = account_rows(&found, &AccountsBatch::default(), &sign_ins, &accounts(&[]));
    assert_eq!(rows[1].id, "sign-in-claude-new");
    assert!(rows[1].is_usable());
}

#[test]
fn rows_follow_the_hosts_order_and_unlisted_providers_come_last_by_key() {
    let mut snapshot = accounts(&[
        ("zeta-one", "One", "local:zeta:one", true),
        ("claude-work", "Work", "claude-acct:9", true),
        ("codex-work", "Work", "codex-email:9", true),
        ("alpha-one", "One", "local:alpha:one", true),
        ("local_v1-lab", "Lab", "local:local_v1:lab", true),
    ]);
    let mut five = demo_five();
    five.swap(0, 1);
    snapshot.provider_listing = listing(five).provider_listing;
    let names = |snapshot: &StoreSnapshot| {
        let rows = account_rows(&[], &AccountsBatch::default(), &[], snapshot);
        let names = rows.iter().map(|row| row.provider.account_label.clone());
        names.collect::<Vec<_>>()
    };
    assert_eq!(
        names(&snapshot),
        ["Codex", "Claude", "Local endpoint", "alpha", "zeta"]
    );
    snapshot.provider_listing = akort_client::ProviderListing::Denied;
    assert_eq!(
        names(&snapshot),
        ["alpha", "claude", "codex", "local_v1", "zeta"],
        "accounts stay without a provider list, under their keys"
    );
}

#[test]
fn a_login_the_host_cannot_copy_is_no_row() {
    let mut found = found_two();
    let nohooks = login("nohooks", "nohooks-acct:1");
    found[1] = FoundLogin::new(found_row_id(&nohooks.provider), nohooks);
    let mut providers = demo_five();
    providers.push(v1::ProviderDescriptor {
        provider_key: "nohooks".to_owned(),
        harness_key: "nohooks".to_owned(),
        label: "NoHooks".to_owned(),
        account_label: "NoHooks".to_owned(),
        hooks: None,
        ..Default::default()
    });
    let rows = account_rows(&found, &AccountsBatch::default(), &[], &listing(providers));
    assert_eq!(shown(&rows), [("found-claude", &ready(true))]);

    let opencode = login("opencode", "opencode-key:1");
    found[1] = FoundLogin::new(found_row_id(&opencode.provider), opencode);
    let rows = account_rows(&found, &AccountsBatch::default(), &[], &accounts(&[]));
    assert_eq!(
        shown(&rows),
        [
            ("found-claude", &ready(true)),
            ("found-opencode", &ready(true)),
        ]
    );
}

#[test]
fn a_sign_in_the_machine_cannot_open_says_the_hosts_reason() {
    let refused = NamedSignInPhase::Refused {
        at: RefusedAt::Machine,
        message: "No.".to_owned(),
    };
    let sign_ins = [sign_in("codex-new", "New", refused)];
    let reason = |snapshot: &StoreSnapshot| {
        let rows = account_rows(&[], &AccountsBatch::default(), &sign_ins, snapshot);
        match &rows[0].state {
            RowState::SignInFailed { reason, .. } => reason.clone(),
            other => panic!("{other:?}"),
        }
    };
    let mut five = demo_five();
    assert!(
        reason(&listing(five.clone())).starts_with("This computer cannot open Codex's sign-in.")
    );
    five[1].login_blocker = "Install a browser first.".to_owned();
    assert_eq!(reason(&listing(five)), "Install a browser first.");
}
