//! The Resources tab shows the host's real leases, releases them, and never passes an error off as "empty".

mod details_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use akort_client::shadow::atlas::{
    AGENT_MAP_VIEW, AGENT_PR_WATCH, ENV_LOCAL, MISSION_SEARCH, NODE_MAP_VIEW,
};
use akort_client::{StoreSnapshot, v1};
use details_support::Harness;

const LEASE: &str = "lease-live-1";
const RELEASE: &str = "details-lease-release-lease-live-1";
const ATTEST: &str = "details-lease-attest-lease-live-1";
const RECHECK: &str = "details-lease-recheck-lease-live-1";
const CONFIRM: &str = "details-lease-confirm-lease-live-1";
const RETRY: &str = "details-live-retry";
const EMPTY: &str = "No shared resources in use";
const GAP: Duration = Duration::from_secs(2);

fn lease(key: &str, holder: &str, fence: u64) -> v1::Lease {
    v1::Lease {
        r#ref: Some(v1::Ref {
            kind: "leases".to_owned(),
            id: LEASE.to_owned(),
            revision: fence,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        environment_id: ENV_LOCAL.to_owned(),
        resource_key: key.to_owned(),
        slots: 3,
        holder_id: holder.to_owned(),
        fence,
        acquired_at: Some((std::time::SystemTime::now() - Duration::from_secs(372)).into()),
        phase: Some(v1::LeasePhase::Verify as i32),
        ..Default::default()
    }
}

fn rows(rows: Vec<v1::Lease>) -> v1::ListLeasesResponse {
    v1::ListLeasesResponse {
        rows,
        ..Default::default()
    }
}

fn receipt(phase: v1::ReceiptPhase, code: Option<v1::IssueCode>) -> v1::Receipt {
    v1::Receipt {
        phase: Some(phase as i32),
        issue: code.map(|code| v1::Issue {
            code: Some(code as i32),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A live panel on Resources whose host holds `leases`.
fn open(leases: Vec<v1::Lease>) -> Harness {
    let mut h = Harness::open(false);
    h.scripts.list_leases.reply(rows(leases));
    h.advance(GAP);
    bump(&mut h);
    h.advance(GAP);
    h.redraw();
    h
}

fn bump(h: &mut Harness) {
    h.change(|s| {
        s.snapshot = Arc::new(StoreSnapshot {
            revision: s.snapshot.revision + 1,
            ..(*s.snapshot).clone()
        });
    });
}

#[test]
fn live_leases_render_their_real_values() {
    let mut h = open(vec![lease("rig-7", AGENT_MAP_VIEW, 41)]);
    let title = h.session.read_with(&h.vcx, |s, _| {
        s.agent(AGENT_MAP_VIEW).unwrap().title.clone()
    });
    for text in [
        "rig-7",
        &title,
        "3 slots",
        "verify phase",
        "held 6m",
        "fence 41",
        "In use",
    ] {
        assert!(h.shown(text), "missing {text:?}");
    }
    assert!(!h.shown(EMPTY));

    let mut revoking = lease("rig-8", "lane-unknown", 42);
    revoking.revoking = true;
    revoking.state = Some(v1::LeaseState::Revoking as i32);
    h.scripts.list_leases.reply(rows(vec![revoking]));
    bump(&mut h);
    h.advance(GAP);
    h.redraw();
    for text in ["rig-8", "lane-unknown", "Releasing", "fence 42"] {
        assert!(h.shown(text), "missing {text:?}");
    }
    assert!(!h.has(RELEASE));

    h.scripts.list_leases.reply(rows(Vec::new()));
    bump(&mut h);
    h.advance(GAP);
    h.redraw();
    assert!(h.shown(EMPTY));
    h.close();
}

#[test]
fn release_needs_a_second_click_and_sends_the_shown_lease_and_fence() {
    let mut h = open(vec![lease("rig-7", AGENT_MAP_VIEW, 41)]);
    h.scripts
        .force_release
        .reply(receipt(v1::ReceiptPhase::Accepted, None));
    h.click(RELEASE);
    assert!(h.shown("unsaved work in them is lost"));
    assert!(h.scripts.force_release.calls().is_empty());

    let mut revoking = lease("rig-7", AGENT_MAP_VIEW, 42);
    revoking.revoking = true;
    h.scripts.list_leases.reply(rows(vec![revoking]));
    h.click(CONFIRM);
    let sent = h.scripts.force_release.calls();
    assert_eq!(sent.len(), 1);
    assert_eq!((sent[0].lease_id.as_str(), sent[0].fence), (LEASE, 41));
    assert!(!sent[0].confirm_quiesced);
    let confirmation = sent[0].confirmation_ref.as_ref().unwrap();
    assert_eq!(confirmation.kind, "owner_confirm");
    assert!(!confirmation.id.is_empty());

    h.redraw();
    assert!(h.shown("Releasing"), "refetched right after the action");
    h.scripts.force_release.reply(receipt(
        v1::ReceiptPhase::Rejected,
        Some(v1::IssueCode::GateBlocked),
    ));
    h.click(ATTEST);
    assert!(h.shown("You are vouching that"));
    assert_eq!(h.scripts.force_release.calls().len(), 1);
    h.click(CONFIRM);
    let sent = h.scripts.force_release.calls();
    assert_eq!((sent[1].lease_id.as_str(), sent[1].fence), (LEASE, 42));
    assert!(sent[1].confirm_quiesced);
    h.redraw();
    assert!(h.shown("confirm lease holder stopped: blocked"));

    h.click(RECHECK);
    h.click(CONFIRM);
    assert!(!h.scripts.force_release.calls()[2].confirm_quiesced);
    h.close();
}

#[test]
fn a_changed_fence_disarms_the_confirmation() {
    let mut h = open(vec![lease("rig-7", AGENT_MAP_VIEW, 41)]);
    h.click(RELEASE);
    assert!(h.has(CONFIRM));
    h.scripts
        .list_leases
        .reply(rows(vec![lease("rig-7", AGENT_MAP_VIEW, 50)]));
    bump(&mut h);
    h.advance(GAP);
    assert!(!h.has(CONFIRM));
    assert!(h.has(RELEASE));
    h.close();
}

/// Puts the holding lane in the hands of `owner` at `revision`; the lease itself stays as it is.
fn reassign(h: &mut Harness, owner: &str, revision: u64) {
    h.change(|s| {
        let mut snapshot = (*s.snapshot).clone();
        let node = Arc::make_mut(&mut snapshot.plan_nodes)
            .get_mut(NODE_MAP_VIEW)
            .unwrap();
        node.owner = owner.to_owned();
        node.structural_revision = revision;
        s.snapshot = Arc::new(snapshot);
    });
}

#[test]
fn a_reassigned_lane_disarms_the_confirmation_and_the_shown_lane_is_sent() {
    let mut h = open(vec![lease("rig-7", NODE_MAP_VIEW, 41)]);
    h.scripts
        .force_release
        .reply(receipt(v1::ReceiptPhase::Accepted, None));
    reassign(&mut h, AGENT_MAP_VIEW, 5);
    for (owner, revision) in [
        (AGENT_PR_WATCH, 6),
        (AGENT_MAP_VIEW, 6),
        (AGENT_MAP_VIEW, 7),
    ] {
        h.click(RELEASE);
        assert!(h.has(CONFIRM));
        reassign(&mut h, owner, revision);
        assert!(!h.has(CONFIRM), "{owner} at {revision}");
        assert!(h.has(RELEASE));
    }
    h.click(RELEASE);
    h.click(CONFIRM);
    let sent = h.scripts.force_release.calls();
    assert_eq!(sent.len(), 1);
    let named = sent[0].confirmation_ref.as_ref().unwrap();
    assert_eq!(
        (named.kind.as_str(), named.id.as_str(), named.revision),
        ("plan_nodes", NODE_MAP_VIEW, 7)
    );
    h.close();
}

#[test]
fn a_failed_list_shows_the_error_and_keeps_the_last_rows() {
    let mut h = Harness::open(false);
    h.scripts.list_leases.fail("host down");
    h.settle();
    h.redraw();
    assert!(h.shown("Couldn't load shared resources"));
    assert!(h.shown("host down"));
    assert!(!h.shown(EMPTY));
    let failed = h.scripts.list_leases.calls().len();
    h.advance(GAP * 5);
    assert_eq!(h.scripts.list_leases.calls().len(), failed, "no retry loop");

    h.scripts
        .list_leases
        .reply(rows(vec![lease("rig-7", AGENT_MAP_VIEW, 41)]));
    h.click(RETRY);
    h.redraw();
    assert!(h.shown("rig-7"));
    assert!(!h.has(RETRY));

    h.scripts.list_leases.fail("host down");
    bump(&mut h);
    h.advance(GAP);
    h.redraw();
    assert!(h.shown("Couldn't refresh shared resources"));
    assert!(h.shown("rig-7"), "the last rows stay");
    assert!(h.has(RETRY));
    h.close();
}

#[test]
fn a_response_for_a_mission_no_longer_shown_is_dropped() {
    let mut h = Harness::open(false);
    let asked = Arc::new(AtomicUsize::new(0));
    let (answer, held) = tokio::sync::oneshot::channel::<()>();
    let held = parking_lot::Mutex::new(Some(held));
    let count = asked.clone();
    h.scripts.list_leases.with(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        let wait = held.lock().take();
        Box::pin(async move {
            let key = if let Some(wait) = wait {
                wait.await.ok();
                "rig-old-mission"
            } else {
                "rig-new-mission"
            };
            Ok(rows(vec![lease(key, AGENT_MAP_VIEW, 1)]))
        })
    });
    h.settle();
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    bump(&mut h);
    h.advance(GAP * 3);
    assert_eq!(asked.load(Ordering::SeqCst), 1, "one fetch in flight");

    h.change(|s| s.active_mission_id = MISSION_SEARCH.to_owned());
    answer.send(()).ok();
    h.settle();
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    assert!(h.shown("rig-new-mission"));
    assert!(!h.shown("rig-old-mission"));
    h.close();
}

#[test]
fn only_the_open_tab_fetches_and_changes_are_spaced_with_a_trailing_fetch() {
    let mut h = open(vec![lease("rig-7", AGENT_MAP_VIEW, 41)]);
    let before = h.scripts.list_leases.calls().len();
    h.redraw();
    assert_eq!(h.scripts.list_leases.calls().len(), before, "not per frame");
    bump(&mut h);
    bump(&mut h);
    assert_eq!(h.scripts.list_leases.calls().len(), before, "spaced");
    h.advance(GAP);
    assert_eq!(h.scripts.list_leases.calls().len(), before + 1, "trailing");

    h.open_tab("details-tab-Log");
    bump(&mut h);
    h.advance(GAP * 2);
    assert_eq!(h.scripts.list_leases.calls().len(), before + 1);
    h.close();
}

#[test]
fn pages_are_followed_and_a_cut_list_says_so() {
    let mut h = Harness::open(false);
    h.scripts.list_leases.with(|request| {
        let page = request.window.and_then(|w| w.page).unwrap_or_default();
        let index: u64 = page.page_token.parse().unwrap_or(0);
        Box::pin(async move {
            Ok(v1::ListLeasesResponse {
                rows: vec![lease(&format!("rig-page-{index}"), AGENT_MAP_VIEW, index)],
                page: Some(v1::PageInfo {
                    next_page_token: (index + 1).to_string(),
                    has_more: true,
                    ..Default::default()
                }),
                ..Default::default()
            })
        })
    });
    h.settle();
    assert!(h.shown("rig-page-9"));
    assert!(!h.shown("rig-page-10"));
    assert!(h.shown("only the first 10 leases on this host were read"));
    h.close();
}
