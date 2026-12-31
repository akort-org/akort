//! Stages and Watcher show the host's real rows for this mission, and their actions send what was shown.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::details_support::Harness;
use akort_client::shadow::atlas::{
    AGENT_MAP_VIEW, AGENT_PR_WATCH, ENV_LOCAL, MISSION_SEARCH, NODE_MAP_VIEW,
};
use akort_client::{StoreSnapshot, v1};

const STAGES: &str = "details-tab-Stages";
const WATCHER: &str = "details-tab-Watcher";
const WAIVE: &str = "details-check-waive-check-open";
const CONFIRM: &str = "details-check-waive-confirm";
const TOGGLE: &str = "watcher-toggle-pause";
const NO_CHECKS: &str = "This stage has no checks.";
const NOT_READ: &str = "The checks of this stage were not read.";
const NO_STAGES: &str = "No stages yet";
const NOT_REPORTING: &str = "This watcher isn't reporting its triggers or past runs.";
const NO_RUNS: &str = "This watcher has no recorded runs.";
const GAP: Duration = Duration::from_secs(2);
/// 2026-12-05 10:30 UTC.
const AT: u64 = 1_796_466_600;

fn reference(kind: &str, id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision: 6,
        environment_id: ENV_LOCAL.to_owned(),
    })
}

fn at<T: From<SystemTime>>(seconds: u64) -> Option<T> {
    Some((SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)).into())
}

fn stage(id: &str, name: &str, ordinal: u64, owner: Option<v1::Ref>) -> v1::Stage {
    v1::Stage {
        r#ref: reference("stages", id),
        owner,
        ordinal,
        name: name.to_owned(),
        satisfied: 1,
        required: 3,
        ..Default::default()
    }
}

fn check(id: &str, name: &str, ordinal: u64) -> v1::StageCheck {
    v1::StageCheck {
        r#ref: reference("stage_checks", id),
        ordinal,
        name: name.to_owned(),
        expected_kind: "artifact".to_owned(),
        required: true,
        ..Default::default()
    }
}

fn watcher(id: &str, rule: &str, agent: &str) -> v1::Watcher {
    v1::Watcher {
        r#ref: reference("watchers", id),
        rule_ref: reference("watch_rules", rule),
        root_id: agent.to_owned(),
        enabled: true,
        last_run_at: at(AT),
        generation: 17,
    }
}

fn rejected() -> v1::Receipt {
    v1::Receipt {
        phase: Some(v1::ReceiptPhase::Rejected as i32),
        issue: Some(v1::Issue {
            code: Some(v1::IssueCode::PermissionDenied as i32),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn set_stages(h: &Harness, rows: Vec<v1::Stage>) {
    h.scripts.list_stages.reply(v1::ListStagesResponse {
        rows,
        ..Default::default()
    });
}

/// `rows` are the checks of stage `stage-a`; every other stage has none.
fn set_checks(h: &Harness, rows: Vec<v1::StageCheck>) {
    h.scripts.list_checks.with(move |request| {
        let mut rows = if request.stage_id == "stage-a" {
            rows.clone()
        } else {
            Vec::new()
        };
        for row in &mut rows {
            row.stage_id.clone_from(&request.stage_id);
        }
        Box::pin(async move {
            Ok(v1::ListChecksResponse {
                rows,
                ..Default::default()
            })
        })
    });
}

fn set_watchers(h: &Harness, rows: Vec<v1::Watcher>) {
    h.scripts.list_watchers.reply(v1::ListWatchersResponse {
        rows,
        ..Default::default()
    });
}

fn set_runs(h: &Harness, rows: Vec<v1::WatcherRun>) {
    h.scripts
        .list_watcher_runs
        .reply(v1::ListWatcherRunsResponse {
            rows,
            ..Default::default()
        });
}

/// Refetches after a snapshot change and draws anew.
fn refresh(h: &mut Harness) {
    h.change(|s| {
        s.snapshot = Arc::new(StoreSnapshot {
            revision: s.snapshot.revision + 1,
            ..(*s.snapshot).clone()
        });
    });
    h.advance(GAP);
    h.redraw();
}

fn mission_ref(h: &Harness) -> Option<v1::Ref> {
    let id = h
        .session
        .read_with(&h.vcx, |s, _| s.active_mission_id.clone());
    reference("missions", &id)
}

fn title(h: &Harness, agent: &str) -> String {
    h.session
        .read_with(&h.vcx, |s, _| s.agent(agent).unwrap().title.clone())
}

/// Loads the search mission's Coordinator and returns its id.
fn load_other_agent(h: &mut Harness) -> String {
    let mut id = String::new();
    h.change(|s| {
        let mut snapshot = (*s.snapshot).clone();
        id.clone_from(&snapshot.missions[MISSION_SEARCH].root_id);
        Arc::make_mut(&mut snapshot.agents)
            .entry(id.clone())
            .or_default();
        assert_eq!(snapshot.agent_mission(&id).as_deref(), Some(MISSION_SEARCH));
        s.snapshot = Arc::new(snapshot);
    });
    id
}

fn assert_shown(h: &Harness, texts: &[&str]) {
    for text in texts {
        assert!(h.shown(text), "missing {text:?}");
    }
}

fn assert_hidden(h: &Harness, texts: &[&str]) {
    for text in texts {
        assert!(!h.shown(text), "shown {text:?}");
    }
}

#[test]
fn stages_render_their_real_checks_and_only_this_missions() {
    let mut h = Harness::open(false);
    let other = load_other_agent(&mut h);
    let mission = mission_ref(&h);
    let mut child = stage(
        "stage-b",
        "Live child",
        1,
        reference("plan_nodes", NODE_MAP_VIEW),
    );
    child.parent_stage = reference("stages", "stage-a");
    set_stages(
        &h,
        vec![
            child,
            stage(
                "stage-a",
                "Live parent",
                1,
                reference("agents", AGENT_MAP_VIEW),
            ),
            stage("stage-c", "Live mission stage", 2, mission),
            stage(
                "stage-x",
                "Other mission stage",
                1,
                reference("agents", &other),
            ),
            stage(
                "stage-y",
                "Unplaced stage",
                1,
                reference("agents", "agent-gone"),
            ),
        ],
    );
    let mut met = check("check-met", "Schema frozen live", 1);
    met.satisfied = true;
    met.evidence_ref = reference("artifacts", "artifact-9");
    met.verified_by = Some(AGENT_PR_WATCH.to_owned());
    let mut waived = check("check-waived", "Replay on device", 2);
    waived.satisfied = true;
    waived.waiver = Some(v1::StageWaiver {
        actor_id: "owner-test".to_owned(),
        reason: "no device in the lab".to_owned(),
        waived_at: at(AT),
    });
    set_checks(
        &h,
        vec![check("check-open", "Backoff tuned", 3), waived, met],
    );
    h.open_tab(STAGES);
    h.redraw();
    let node = h.session.read_with(&h.vcx, |s, _| {
        s.snapshot.plan_nodes[NODE_MAP_VIEW].title.clone().unwrap()
    });
    let recorded = format!("recorded by {}", title(&h, AGENT_PR_WATCH));
    assert_shown(
        &h,
        &[
            "Live parent",
            "Live child",
            "Live mission stage",
            &title(&h, AGENT_MAP_VIEW),
            &node,
            "1 of 3 required",
            "Schema frozen live",
            "Met",
            "evidence artifacts artifact-9",
            &recorded,
            "Waived",
            "waived by owner-test, 2026-12-05 10:30 UTC: no device in the lab",
            "Backoff tuned",
            "Open",
            "expects artifact",
            NO_CHECKS,
            "1 stage on this host has an owner that isn't in any loaded thread",
            "Queued for Coordinator",
        ],
    );
    assert_hidden(
        &h,
        &["Other mission stage", "Unplaced stage", NO_STAGES, NOT_READ],
    );
    assert!(h.has(WAIVE));
    assert!(!h.has("details-check-waive-check-met"));
    assert!(!h.has("details-check-waive-check-waived"));
    h.close();
}

#[test]
fn a_stage_whose_checks_were_not_read_says_so() {
    let mut h = Harness::open(false);
    let mission = mission_ref(&h);
    let rows = (0..201)
        .map(|i| {
            stage(
                &format!("stage-{i}"),
                &format!("Stage {i}"),
                i,
                mission.clone(),
            )
        })
        .collect();
    set_stages(&h, rows);
    h.scripts.list_checks.reply(v1::ListChecksResponse {
        rows: vec![check("check-any", "Some check", 1)],
        ..Default::default()
    });
    h.open_tab(STAGES);
    h.redraw();
    assert_eq!(h.scripts.list_checks.calls().len(), 200);
    assert_shown(&h, &["Stage 200", NOT_READ, "some checks were not read"]);
    assert_hidden(&h, &[NO_CHECKS]);
    h.close();
}

#[test]
fn waiving_needs_a_reason_and_a_confirm_and_shows_a_rejection() {
    let mut h = Harness::open(false);
    set_stages(
        &h,
        vec![stage("stage-a", "Live parent", 1, mission_ref(&h))],
    );
    set_checks(&h, vec![check("check-open", "Backoff tuned", 1)]);
    h.scripts.update_stage.settle(rejected());
    h.open_tab(STAGES);
    h.click(WAIVE);
    assert!(h.shown("will count as met without evidence"));
    h.click(CONFIRM);
    assert!(h.scripts.update_stage.calls().is_empty(), "no reason typed");
    h.redraw();
    assert!(h.shown("Type a reason to waive this check."));
    assert!(
        h.session.read_with(&h.vcx, |s, _| s.center.log.is_empty()
            && s.toasts.is_empty()),
        "rejected input is neither logged nor toasted"
    );
    h.vcx.simulate_input("  covered by the replay suite ");
    h.settle();
    assert!(h.scripts.update_stage.calls().is_empty(), "not confirmed");

    let lists = h.scripts.list_stages.calls().len();
    h.click(CONFIRM);
    let sent = h.scripts.update_stage.calls();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].check_id, "check-open");
    assert_eq!(
        sent[0].waive_reason.as_deref(),
        Some("covered by the replay suite")
    );
    assert_eq!(sent[0].evidence_ref, None);
    assert_eq!(sent[0].meta.as_ref().unwrap().expected_revision, 6);
    assert!(h.scripts.list_stages.calls().len() > lists, "refetched");
    h.redraw();
    assert_shown(&h, &["waive check: permission denied", "Open"]);

    h.click(WAIVE);
    let mut changed = check("check-open", "Backoff tuned", 1);
    changed.r#ref.as_mut().unwrap().revision = 7;
    set_checks(&h, vec![changed]);
    refresh(&mut h);
    assert!(!h.has(CONFIRM), "a changed check disarms the form");
    assert!(h.has(WAIVE));
    h.close();
}

#[test]
fn watcher_records_and_runs_render_their_real_values() {
    let mut h = Harness::open(false);
    let other = load_other_agent(&mut h);
    let mut disabled = watcher("watcher-2", "rule-second", AGENT_MAP_VIEW);
    disabled.enabled = false;
    disabled.last_run_at = None;
    set_watchers(
        &h,
        vec![
            disabled,
            watcher("watcher-other", "rule-other-mission", &other),
            watcher("watcher-1", "rule-live-prs", AGENT_PR_WATCH),
        ],
    );
    let run = |id: &str, started, outcome: v1::WatcherRunOutcome| v1::WatcherRun {
        r#ref: reference("watcher_runs", id),
        started_at: at(started),
        outcome: Some(outcome as i32),
        trigger_key: format!("slot:{id}"),
        ..Default::default()
    };
    let mut notified = run("n1", AT, v1::WatcherRunOutcome::Notified);
    notified.finished_at = at(AT + 83);
    notified.result_ref = reference("findings", "finding-4");
    let running = run("r1", AT + 1_800, v1::WatcherRunOutcome::Running);
    set_runs(&h, vec![notified, running]);
    h.open_tab(WATCHER);
    h.redraw();
    let shown = format!("Watch rule of {}", title(&h, AGENT_PR_WATCH));
    let second = format!("Watch rule of {}", title(&h, AGENT_MAP_VIEW));
    assert_shown(
        &h,
        &[
            &shown,
            "rule-live-prs",
            "Enabled",
            "17",
            "2026-12-05 10:30 UTC",
            "Notified",
            "took 1m 23s",
            "trigger slot:n1 · result findings finding-4",
            "2026-12-05 11:00 UTC",
            "Running",
            "not finished",
            "trigger slot:r1 · no result recorded",
            &second,
            "rule-second",
            "Disabled",
            "never",
        ],
    );
    assert_hidden(&h, &["rule-other-mission", NOT_REPORTING, NO_RUNS]);
    let asked = h.scripts.list_watcher_runs.calls();
    assert!(asked.iter().all(|r| r.watcher_id != "watcher-other"));
    h.close();
}

#[test]
fn a_watcher_whose_agent_is_not_loaded_is_counted_not_shown() {
    let mut h = Harness::open(false);
    let known = watcher("watcher-1", "rule-live-prs", AGENT_PR_WATCH);
    let lost = watcher("watcher-lost", "rule-lost", "agent-gone");
    set_watchers(&h, vec![known.clone(), lost]);
    set_runs(&h, Vec::new());
    h.open_tab(WATCHER);
    h.redraw();
    let note = "1 watcher is not shown: the agent isn't loaded, so the thread is unknown.";
    assert_shown(&h, &["rule-live-prs", note]);
    assert_hidden(&h, &["rule-lost"]);

    set_watchers(&h, vec![known]);
    refresh(&mut h);
    assert_hidden(&h, &["not shown"]);
    h.close();
}

#[test]
fn pausing_sends_the_shown_watchers_rule_and_shows_a_rejection() {
    let mut h = Harness::open(false);
    set_watchers(
        &h,
        vec![watcher("watcher-1", "rule-live-prs", AGENT_PR_WATCH)],
    );
    set_runs(&h, Vec::new());
    h.scripts.set_watcher.settle(rejected());
    h.open_tab(WATCHER);
    h.click(TOGGLE);
    let sent = h.scripts.set_watcher.calls();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].action, Some(v1::WatcherAction::Disable as i32));
    assert_eq!(sent[0].rule_ref.as_ref().unwrap().id, "rule-live-prs");
    let target = sent[0].meta.as_ref().unwrap().target.as_ref().unwrap();
    assert_eq!(target.entity_id.as_deref(), Some(AGENT_PR_WATCH));
    h.redraw();
    assert_shown(&h, &["pause watcher: permission denied", "Pause watcher"]);
    h.close();
}

#[test]
fn only_a_loaded_and_empty_list_gives_the_empty_state() {
    let mut h = Harness::open(false);
    h.scripts.list_stages.fail("host down");
    h.scripts.list_watchers.fail("host down");
    for (tab, error, empty) in [
        (STAGES, "Couldn't load stages", NO_STAGES),
        (WATCHER, "Couldn't load watcher runs", NOT_REPORTING),
    ] {
        h.open_tab(tab);
        h.redraw();
        assert_shown(&h, &[error, "host down"]);
        assert_hidden(&h, &[empty]);
        set_stages(&h, Vec::new());
        set_watchers(&h, Vec::new());
        h.click("details-live-retry");
        h.redraw();
        assert_shown(&h, &[empty]);
        assert_hidden(&h, &[error]);
        h.scripts.list_watchers.fail("host down");
    }

    set_watchers(
        &h,
        vec![watcher("watcher-1", "rule-live-prs", AGENT_PR_WATCH)],
    );
    set_runs(&h, Vec::new());
    refresh(&mut h);
    assert_shown(&h, &["rule-live-prs", NO_RUNS]);
    assert_hidden(&h, &[NOT_REPORTING]);

    h.scripts.list_watchers.fail("host down");
    refresh(&mut h);
    assert_shown(&h, &["Couldn't refresh watcher runs", "rule-live-prs"]);
    h.close();
}
