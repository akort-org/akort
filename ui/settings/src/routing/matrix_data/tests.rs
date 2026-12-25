use std::sync::Arc;

use akort_client::ProviderListing;
use v1::CapabilitySupport::{self, Partial, Supported, Unavailable, Unknown};

use super::*;

fn title(key: &str) -> String {
    let (first, rest) = key.split_at(1);
    first.to_uppercase() + rest
}

/// A connected provider.
pub(in super::super) fn harness(key: &str, adapter: &str) -> v1::Harness {
    v1::Harness {
        harness_key: key.to_owned(),
        label: title(key),
        adapter_key: adapter.to_owned(),
        connection: Some(v1::HarnessConnection::Connected as i32),
        ..Default::default()
    }
}

fn capability(key: &str, support: CapabilitySupport, reason: &str) -> v1::Capability {
    v1::Capability {
        key: key.to_owned(),
        support: Some(support as i32),
        reason: reason.to_owned(),
        ..Default::default()
    }
}

pub(in super::super) fn provider(
    key: &str,
    support: &[(&str, CapabilitySupport, &str)],
) -> v1::ProviderDescriptor {
    v1::ProviderDescriptor {
        provider_key: key.to_owned(),
        harness_key: key.to_owned(),
        label: title(key),
        turn_support: support
            .iter()
            .map(|(key, support, reason)| capability(key, *support, reason))
            .collect(),
        ..Default::default()
    }
}

pub(in super::super) fn snapshot(
    harnesses: Vec<v1::Harness>,
    providers: Vec<v1::ProviderDescriptor>,
) -> StoreSnapshot {
    let rows = harnesses.into_iter().map(|h| (h.harness_key.clone(), h));
    StoreSnapshot {
        harnesses: Arc::new(rows.collect()),
        provider_listing: ProviderListing::Ready {
            providers: providers.into(),
            dropped: 0,
        },
        ..StoreSnapshot::default()
    }
}

fn cell(snapshot: &StoreSnapshot, live: &[v1::Capability], column: usize) -> (CapLevel, String) {
    let key = snapshot.harnesses.keys().next().expect("a harness").clone();
    let cache = HashMap::from([(key, live.to_vec())]);
    let cell = build_matrix_rows(snapshot, &cache)[0].caps[column].clone();
    (cell.level, cell.reason)
}

fn is(level: CapLevel, reason: &str) -> (CapLevel, String) {
    (level, reason.to_owned())
}

#[test]
fn matrix_levels_and_reasons_come_from_the_descriptor() {
    let listed = provider(
        "claude",
        &[
            ("tools", Supported, ""),
            ("mcp", Partial, ""),
            ("images", Unavailable, ""),
            ("plan", Unknown, ""),
            ("low_memory", Unavailable, "One process per agent."),
        ],
    );
    let snapshot = snapshot(vec![harness("claude", "claude")], vec![listed]);
    for (column, expected) in [
        (0, is(CapLevel::Full, "This provider supports it.")),
        (
            1,
            is(
                CapLevel::Partial,
                "Supported with provider-specific limits.",
            ),
        ),
        (2, is(CapLevel::None, "Not available with this provider.")),
        (
            3,
            is(CapLevel::Unverified, "The host has not checked this yet."),
        ),
        (4, is(CapLevel::Unverified, NOT_REPORTED)),
        (8, is(CapLevel::None, "One process per agent.")),
    ] {
        assert_eq!(cell(&snapshot, &[], column), expected, "{column}");
    }
}

#[test]
fn matrix_live_answer_wins_over_the_descriptor() {
    let listed = provider(
        "codex",
        &[
            ("tools", Supported, "Listed."),
            ("mcp", Supported, "Listed."),
        ],
    );
    let snapshot = snapshot(vec![harness("codex", "codex")], vec![listed]);
    let live = [capability("tools", Unavailable, "Live.")];
    assert_eq!(cell(&snapshot, &live, 0), is(CapLevel::None, "Live."));
    assert_eq!(cell(&snapshot, &live, 1), is(CapLevel::Full, "Listed."));
    let pending = [capability("tools", Supported, "local_discovery_pending")];
    assert_eq!(
        cell(&snapshot, &pending, 0),
        is(CapLevel::Unverified, CONNECT_FIRST)
    );
}

#[test]
fn matrix_without_a_descriptor_says_not_reported_by_this_host() {
    assert!(NOT_REPORTED.contains("not reported by this host"));
    let mut unlisted = snapshot(vec![harness("claude", "claude")], Vec::new());
    for listing in [
        unlisted.provider_listing.clone(),
        ProviderListing::HostTooOld,
        ProviderListing::Denied,
    ] {
        unlisted.provider_listing = listing;
        for column in 0..MATRIX_COLS.len() {
            assert_eq!(
                cell(&unlisted, &[], column),
                is(CapLevel::Unverified, NOT_REPORTED)
            );
        }
    }
}

#[test]
fn matrix_custom_agents_use_only_the_live_answer() {
    let snapshot = snapshot(
        vec![harness("lab-runner", "acp")],
        vec![provider("lab-runner", &[("tools", Supported, "")])],
    );
    assert_eq!(
        cell(&snapshot, &[], 0),
        is(CapLevel::Unverified, NOT_REPORTED)
    );
    let live = [capability("tools", Partial, "Handshake.")];
    assert_eq!(
        cell(&snapshot, &live, 0),
        is(CapLevel::Partial, "Handshake.")
    );
}

#[test]
fn matrix_providers_that_are_not_connected_ask_to_connect() {
    let mut cursor = harness("cursor", "cursor");
    cursor.connection = Some(v1::HarnessConnection::Available as i32);
    let snapshot = snapshot(
        vec![cursor],
        vec![provider("cursor", &[("tools", Supported, "Listed.")])],
    );
    let expected = is(CapLevel::Unverified, CONNECT_FIRST);
    for live in [
        vec![],
        vec![capability("tools", Unavailable, "harness_not_connected")],
        vec![capability("tools", Supported, "")],
    ] {
        assert_eq!(cell(&snapshot, &live, 0), expected);
    }
}

#[test]
fn matrix_order_follows_the_hosts_provider_list() {
    let mut off = harness("codex", "codex");
    off.connection = Some(v1::HarnessConnection::Disabled as i32);
    let snapshot = snapshot(
        vec![
            harness("claude", "claude"),
            off,
            harness("local-v1", "local-v1"),
            harness("sixth", "sixth"),
            harness("b-unknown", "b-unknown"),
            harness("a-unknown", "a-unknown"),
            harness("a-custom", "acp"),
        ],
        vec![
            provider("codex", &[]),
            provider("sixth", &[("tools", Supported, "")]),
            provider("local_v1", &[]),
            provider("claude", &[]),
        ],
    );
    let rows = build_matrix_rows(&snapshot, &HashMap::new());
    let keys: Vec<_> = rows.iter().map(|row| row.harness_key.as_str()).collect();
    assert_eq!(
        keys,
        [
            "sixth",
            "local-v1",
            "claude",
            "a-unknown",
            "b-unknown",
            "a-custom",
            "codex"
        ]
    );
    assert_eq!(rows[0].label, "Sixth");
    assert_eq!(rows[0].caps[0].level, CapLevel::Full);
}

#[test]
fn matrix_notice_names_connected_providers_without_an_answer() {
    let mut off = harness("off", "off");
    off.connection = Some(v1::HarnessConnection::Disabled as i32);
    let snapshot = snapshot(
        vec![harness("first", "first"), harness("sixth", "sixth"), off],
        vec![provider("sixth", &[("tools", Supported, "")])],
    );
    let rows = build_matrix_rows(&snapshot, &HashMap::new());
    let text = |keys: &[&str]| {
        let unread = keys.iter().map(|key| (*key).to_owned()).collect();
        built_in_notice(&rows, &unread)
    };
    assert_eq!(text(&[]), None);
    assert_eq!(text(&["off"]), None);
    let one = text(&["first"]).expect("a notice");
    assert!(one.contains("did not answer") && one.contains("for First."));
    let all = text(&["first", "sixth", "off"]).expect("a notice");
    assert!(all.contains("for each provider") && !all.contains("built-in"));
}

#[test]
fn matrix_columns_and_colors_hold() {
    assert_eq!(MATRIX_COLS.len(), 9);
    assert_eq!(MATRIX_COLS[8], ("low_memory", "Low memory"));
    assert_eq!(CapLevel::Unverified.label(), "Not checked yet");
    assert_eq!(CapLevel::from_proto(None), CapLevel::Unverified);
    assert_eq!(CapLevel::None.cell_color(true), theme::INK);
    assert_eq!(CapLevel::Unverified.cell_color(true), theme::INK);
}
