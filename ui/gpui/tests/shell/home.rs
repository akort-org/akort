use std::sync::Arc;

use akort_client::shadow::atlas::{
    ACCOUNT_CLAUDE_TEAM, ENV_LOCAL, MISSION_LIVE, MODEL_CLAUDE_OPUS,
};
use akort_client::{ConnectionState, ProviderListing, StoreSnapshot, v1};
use akort_gpui::session::{DesktopSession, ManagementView, PanelTab, SettingsPage};
use akort_gpui::views::home::{
    MAX_THREADS_PER_PROJECT, MAX_TRIAGE_CARDS, ThreadState, composer_error, composer_input,
    composer_project_id, host_pulse, provider_quotas, requests_for_project, thread_state,
    thread_summary,
};
use akort_gpui::views::needs_you::focused_request_id;
use akort_gpui::views::sidebar::{ProjectGroup, grouped_projects};
use akort_ui_kit::format::relative_age;
use gpui::{Context, TestAppContext, VisualTestContext, px, size};

use crate::home_support::*;

#[test]
fn thread_rows_read_like_sentences_and_agree_with_triage() {
    let counts = |running, waiting, needs_you, done| v1::AgentCounts {
        running,
        waiting,
        needs_you,
        done,
        ..Default::default()
    };
    let mission = |counts| v1::Mission {
        counts,
        ..Default::default()
    };
    let busy = counts(3, 1, 1, 4);
    assert_eq!(
        thread_summary(Some(&busy), false).as_deref(),
        Some("3 agents working, 2 waiting, 4 finished")
    );
    assert_eq!(
        thread_summary(Some(&busy), true).as_deref(),
        Some("3 agents working, 1 waiting, 1 waiting for you, 4 finished")
    );
    assert_eq!(
        thread_summary(Some(&counts(0, 1, 0, 12)), false).as_deref(),
        Some("1 agent waiting, 12 finished")
    );
    let failed_children = v1::AgentCounts {
        waiting: 1,
        failed: 1,
        done: 11,
        ..Default::default()
    };
    assert_eq!(
        thread_summary(Some(&failed_children), false).as_deref(),
        Some("1 agent waiting, 1 failed, 11 finished")
    );
    assert_eq!(
        thread_summary(Some(&counts(0, 1, 0, 0)), false).as_deref(),
        Some("1 agent waiting")
    );
    assert_eq!(
        thread_summary(Some(&counts(0, 0, 0, 2)), false).as_deref(),
        Some("2 agents finished")
    );
    let stopped = v1::AgentCounts {
        stopped: 3,
        ..Default::default()
    };
    assert_eq!(
        thread_summary(Some(&stopped), false).as_deref(),
        Some("3 agents stopped")
    );
    assert_eq!(thread_summary(Some(&counts(0, 0, 0, 0)), false), None);
    assert_eq!(thread_summary(None, false), None);

    assert_eq!(
        thread_state(&mission(Some(busy)), true),
        ThreadState::NeedsYou
    );
    assert_eq!(
        thread_state(&mission(Some(busy)), false),
        ThreadState::Running
    );
    assert_eq!(
        thread_state(&mission(Some(counts(0, 0, 2, 0))), false),
        ThreadState::Waiting
    );
    assert_eq!(thread_state(&mission(None), false), ThreadState::Idle);
    let paused = v1::Mission {
        pause_phase: Some(v1::PausePhase::Paused as i32),
        ..mission(Some(busy))
    };
    assert_eq!(thread_state(&paused, false), ThreadState::Paused);
}

#[test]
fn ages_are_relative_and_missing_ones_are_omitted() {
    let now = 1_000_000;
    let age = |secs: i64| relative_age(Some(now - secs), now);
    assert_eq!(age(5).as_deref(), Some("just now"));
    assert_eq!(age(120).as_deref(), Some("2m ago"));
    assert_eq!(age(7_200).as_deref(), Some("2h ago"));
    assert_eq!(age(200_000).as_deref(), Some("2d ago"));
    assert_eq!(age(-30), None);
    assert_eq!(relative_age(None, now), None);
    assert_eq!(relative_age(Some(0), now), None);
}

#[test]
fn pulse_omits_providers_and_hosts_without_data() {
    let mut snapshot = StoreSnapshot::default();
    assert!(provider_quotas(&snapshot, 0).is_empty());
    assert_eq!(host_pulse(&snapshot), None);

    Arc::make_mut(&mut snapshot.account_sources).insert(
        "source-codex".to_owned(),
        v1::AccountSource {
            harness_key: "codex".to_owned(),
            enabled: true,
            ..Default::default()
        },
    );
    assert!(provider_quotas(&snapshot, 0).is_empty());

    let account = |status: v1::AccountLifecycleStatus| v1::Account {
        harness_key: "claude".to_owned(),
        status: Some(status as i32),
        ..Default::default()
    };
    let window = |account: &str, used_fraction| v1::QuotaWindow {
        account_key: account.to_owned(),
        used_fraction,
        ..Default::default()
    };
    use v1::AccountLifecycleStatus::{AccountStatusActive, AccountStatusCooldown};
    for (id, status) in [
        ("main", AccountStatusActive),
        ("spare", AccountStatusActive),
        ("cooling", AccountStatusCooldown),
    ] {
        Arc::make_mut(&mut snapshot.accounts).insert(id.to_owned(), account(status));
    }
    assert!(provider_quotas(&snapshot, 0).is_empty());
    for (id, quota) in [
        ("q1", window("main", 0.9)),
        ("q2", window("spare", 0.2)),
        ("q3", window("spare", 0.6)),
        ("q4", window("cooling", 0.0)),
    ] {
        Arc::make_mut(&mut snapshot.quotas).insert(id.to_owned(), quota);
    }
    assert_eq!(provider_quotas(&snapshot, 0)[0].label, "claude");
    snapshot.provider_listing = ProviderListing::Ready {
        providers: Arc::new([v1::ProviderDescriptor {
            provider_key: "claude".to_owned(),
            harness_key: "claude".to_owned(),
            label: "Claude".to_owned(),
            ..Default::default()
        }]),
        dropped: 0,
    };
    let quotas = provider_quotas(&snapshot, 0);
    assert_eq!(quotas.len(), 1);
    assert_eq!(
        (quotas[0].label.as_str(), quotas[0].percent_left),
        ("Claude", 40)
    );

    snapshot.environment_id = "env-a".to_owned();
    let env = v1::Environment {
        name: "This Mac".to_owned(),
        ..Default::default()
    };
    Arc::make_mut(&mut snapshot.environments).insert("env-a".to_owned(), env);
    snapshot.connection = ConnectionState::Live;
    assert!(host_pulse(&snapshot).is_some_and(|h| h.online && h.name == "This Mac"));
    snapshot.connection = ConnectionState::Reconnecting { attempt: 1 };
    assert!(host_pulse(&snapshot).is_some_and(|h| !h.online));
}

type Open = fn(&mut DesktopSession, &mut Context<DesktopSession>);

#[gpui::test]
fn a_lost_connection_is_said_everywhere(cx: &mut TestAppContext) {
    const ROUTE: &str = "route-row:route-claude-claude-opus-claude-team";
    let popover: Open = |s, cx| {
        s.close_account_popover(cx);
        s.toggle_account_popover(cx);
    };
    // Where to look, what is drawn there while connected, and what once the connection is lost.
    let places: [(Open, &[&'static str], &[&'static str]); 8] = [
        (
            |s, cx| s.open_management(None, cx),
            &["status-link:Connected"],
            &["status-link:Not connected"],
        ),
        (
            popover,
            &["popover-online:1/1 online"],
            &["popover-online:0/1 online"],
        ),
        (
            popover,
            &["popover-machine-env-local:Local"],
            &["popover-machine-env-local:Offline"],
        ),
        (
            |s, cx| s.open_route_picker_for(None, cx),
            &[ROUTE],
            &[ROUTE, "route-env:This Mac · offline"],
        ),
        (
            DesktopSession::open_home,
            &["home-host:This Mac"],
            &["home-host:This Mac offline"],
        ),
        (
            |s, cx| s.open_settings(SettingsPage::Machines, cx),
            &[
                "env-summary:1 machine, online.",
                "env-group-online",
                "env-running-env-local:1 thread running",
            ],
            &[
                "env-summary:1 machine, offline.",
                "env-group-offline",
                "env-running-env-local:1 thread when last seen",
            ],
        ),
        (
            |s, cx| s.open_settings(SettingsPage::Machine(ENV_LOCAL.to_owned()), cx),
            &[
                "env-state:Online",
                "env-contact:Connected now",
                "env-state:In use",
            ],
            &["env-state:Offline", "env-contact:Not connected"],
        ),
        (
            |s, cx| {
                s.settings_query = "This Mac".to_owned();
                cx.notify();
            },
            &["settings-result-machine-env-local:Online"],
            &["settings-result-machine-env-local:Offline"],
        ),
    ];
    let variants = places.len();
    cx.update(|cx| cx.set_reduce_motion(true));
    let (session, mut vcx) = open_home(cx, true, |_| {});
    session.update(&mut vcx, |s, cx| {
        s.detach_store_feed();
        let one_of_each = |snapshot: &mut StoreSnapshot| {
            Arc::make_mut(&mut snapshot.environments).retain(|id, _| id == ENV_LOCAL);
            Arc::make_mut(&mut snapshot.missions).retain(|id, _| id == MISSION_LIVE);
            Arc::make_mut(&mut snapshot.models)
                .retain(|_, model| model.model_key == MODEL_CLAUDE_OPUS);
            Arc::make_mut(&mut snapshot.accounts).retain(|id, _| id == ACCOUNT_CLAUDE_TEAM);
            assert_eq!(snapshot.environments[ENV_LOCAL].stale_since, None);
            assert_eq!(snapshot.connection, ConnectionState::Live);
        };
        s.publish_edit_for_test(one_of_each, cx);
    });
    let assert_drawn = |vcx: &mut VisualTestContext, said: &[&str], ids: &[&'static str]| {
        for &id in ids {
            let drawn = vcx.debug_bounds(id).is_some();
            assert_eq!(drawn, said.contains(&id), "{id}, where {said:?} is said");
        }
    };
    for (open, online, offline) in places {
        session.update(&mut vcx, open);
        vcx.run_until_parked();
        assert_drawn(&mut vcx, online, &[online, offline].concat());
        // Nothing but the connection changes from here, so only it can have a screen drawn anew.
        for (connection, said) in [
            (ConnectionState::Reconnecting { attempt: 1 }, offline),
            (ConnectionState::Live, online),
        ] {
            session.update(&mut vcx, |s, cx| {
                s.publish_edit_for_test(|snapshot| snapshot.connection = connection, cx);
            });
            vcx.run_until_parked();
            assert_drawn(&mut vcx, said, &[online, offline].concat());
        }
    }
    assert_eq!(variants, 8);
    println!("variants: {variants}");
}

#[gpui::test]
fn launching_creates_the_thread_and_opens_it(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    let before = session.read_with(&vcx, |s, _| s.active_mission_id.clone());
    vcx.update(|window, cx| assert!(composer_input(cx).read(cx).is_focused(window)));

    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert!(
        session
            .update(&mut vcx, |_, cx| composer_error(cx))
            .is_some()
    );
    assert!(!session.read_with(&vcx, |s, _| s.new_thread_submitting));

    vcx.simulate_input("Polish the launch card");
    assert_eq!(session.update(&mut vcx, |_, cx| composer_error(cx)), None);
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    assert_eq!(draft(&mut vcx), "Polish the launch card");
    settle(&session, &mut vcx, |s| {
        !s.new_thread_submitting && s.active_mission_id != before
    });
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.visible_management(), None);
        assert_eq!(
            s.active_mission().map(|m| m.title.as_str()),
            Some("Polish the launch card")
        );
    });
    assert_eq!(draft(&mut vcx), "");
}

#[gpui::test]
fn a_rejected_launch_keeps_the_draft_and_says_why(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, false, ghost);
    vcx.simulate_input("Keep this draft");
    click(&mut vcx, "home-start-thread");
    settle(&session, &mut vcx, |s| !s.new_thread_submitting);
    let error = session.update(&mut vcx, |s, cx| {
        assert_eq!(s.visible_management(), HOME);
        assert_eq!(composer_error(cx).as_deref(), s.last_error.as_deref());
        composer_error(cx)
    });
    assert!(error.is_some_and(|message| !message.is_empty()));
    assert_eq!(draft(&mut vcx), "Keep this draft");
    assert!(vcx.debug_bounds("home-composer-error").is_some());
}

#[gpui::test]
fn recommended_answer_resolves_the_request(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    let (req_id, option) = session.read_with(&vcx, |s, _| {
        s.owner_requests()
            .into_iter()
            .take(MAX_TRIAGE_CARDS)
            .find_map(|req| match &req.body {
                Some(v1::owner_request::Body::Decision(d)) => {
                    let option = d.options.iter().find(|o| o.recommended)?;
                    Some((req.r#ref.as_ref()?.id.clone(), option.option_key.clone()))
                }
                _ => None,
            })
            .expect("the seed has a decision with a recommendation")
    });
    click(&mut vcx, leak(format!("home-answer-{req_id}")));
    settle(&session, &mut vcx, |s| {
        s.snapshot
            .requests
            .get(&req_id)
            .is_none_or(|r| r.resolution.is_some())
    });
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.last_error, None);
        assert_eq!(s.visible_management(), HOME);
        let answer = s
            .snapshot
            .requests
            .get(&req_id)
            .and_then(|r| r.resolution.as_ref())
            .and_then(|r| r.answer.as_ref())
            .and_then(|a| a.answer.clone());
        assert_eq!(answer, Some(v1::request_answer::Answer::OptionKey(option)));
    });
    assert!(
        vcx.debug_bounds(leak(format!("home-answer-{req_id}")))
            .is_none()
    );
}

#[gpui::test]
fn review_from_another_thread_reveals_and_focuses_that_request(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    let (req_id, mission) = session.read_with(&vcx, |s, _| {
        s.owner_requests()
            .into_iter()
            .take(MAX_TRIAGE_CARDS)
            .skip(1)
            .filter_map(|req| {
                let mission = s.snapshot.needs_you_source(req).mission_id?;
                Some((req.r#ref.as_ref()?.id.clone(), mission.to_owned()))
            })
            .next_back()
            .expect("the seed has several requests from threads")
    });
    session.update(&mut vcx, |s, cx| {
        let elsewhere = s.snapshot.missions.keys().find(|id| **id != mission);
        let elsewhere = elsewhere.expect("another thread").clone();
        s.select_mission(elsewhere, cx);
        s.open_home(cx);
    });
    vcx.run_until_parked();
    let review = leak(format!("home-review-{req_id}"));
    vcx.update(|window, cx| assert_eq!(focused_request_id(window, cx), None));
    assert!(vcx.debug_bounds(review).is_some());
    vcx.simulate_resize(size(px(1512.0), px(900.0)));
    vcx.run_until_parked();
    click(&mut vcx, review);

    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_tab, PanelTab::NeedsYou);
        assert_eq!(s.visible_management(), None);
        assert_eq!(s.active_mission_id, mission);
    });
    let focused = vcx.update(|window, cx| focused_request_id(window, cx));
    assert_eq!(focused.as_ref(), Some(&req_id));
    let card = vcx
        .debug_bounds(leak(format!("inbox-card-{req_id}")))
        .expect("the reviewed card is laid out");
    assert!(card.top() >= px(0.0) && card.top() < px(900.0), "{card:?}");

    vcx.simulate_keystrokes("ctrl-enter");
    settle(&session, &mut vcx, |s| {
        s.snapshot.requests[&req_id].resolution.is_some()
    });
}

#[gpui::test]
fn an_archived_filter_asks_for_a_project_instead_of_picking_one(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    let target = |vcx: &mut _| session.update(vcx, |s, cx| composer_project_id(s, cx));
    let project = session.read_with(&vcx, |s, _| {
        let groups = grouped_projects(s, false).active;
        groups.last().expect("a project").id.clone()
    });
    assert_ne!(target(&mut vcx).as_ref(), Some(&project));
    click(&mut vcx, leak(format!("home-filter-{project}")));
    assert_eq!(target(&mut vcx).as_ref(), Some(&project));

    click(&mut vcx, "home-composer-field");
    vcx.simulate_input("Do not send this elsewhere");
    session.update(&mut vcx, |s, cx| {
        s.toggle_project_archived(project.clone(), true, cx);
    });
    settle(&session, &mut vcx, |s| {
        !grouped_projects(s, false)
            .active
            .iter()
            .any(|g| g.id == project)
    });
    assert_eq!(target(&mut vcx), None);
    vcx.simulate_keystrokes("enter");
    session.update(&mut vcx, |s, cx| {
        assert!(!s.new_thread_submitting);
        assert!(composer_error(cx).is_some());
    });

    click(&mut vcx, "home-composer-project");
    assert!(target(&mut vcx).is_some());
    assert_eq!(draft(&mut vcx), "Do not send this elsewhere");
}

#[gpui::test]
fn a_draft_stays_with_the_project_it_was_typed_for(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    let target = |vcx: &mut _| session.update(vcx, |s, cx| composer_project_id(s, cx));
    let shown = target(&mut vcx).expect("a default project");
    let other = session.read_with(&vcx, |s, _| {
        let mut missions = s.snapshot.missions.iter();
        let other = missions.find(|(_, m)| !m.project_id.is_empty() && m.project_id != shown);
        other.expect("a thread in another project").0.clone()
    });
    vcx.simulate_input("Keep me here");
    session.update(&mut vcx, |s, cx| {
        s.select_mission(other, cx);
        s.open_home(cx);
    });
    vcx.run_until_parked();
    assert_eq!(target(&mut vcx), Some(shown));
}

#[gpui::test]
fn project_pills_narrow_threads_and_requests(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    let (keep, hidden) = session.read_with(&vcx, |s, _| {
        let mut groups = grouped_projects(s, false).active;
        groups.retain(|g| !g.missions.is_empty());
        assert!(groups.len() > 1, "the seed has threads in several projects");
        for g in &groups {
            for req in requests_for_project(s, Some(&g.id)) {
                let id = s.snapshot.needs_you_source(req).mission_id.unwrap_or("");
                assert_eq!(s.snapshot.missions[id].project_id, g.id);
            }
        }
        assert!(
            groups
                .iter()
                .all(|g| g.missions.len() <= MAX_THREADS_PER_PROJECT)
        );
        (groups[0].clone(), groups[1].clone())
    });
    let row = |g: &ProjectGroup| leak(format!("home-thread-{}", g.missions[0].0));
    assert!(vcx.debug_bounds(row(&hidden)).is_some());
    click(&mut vcx, leak(format!("home-filter-{}", keep.id)));
    assert!(vcx.debug_bounds(row(&keep)).is_some());
    assert!(vcx.debug_bounds(row(&hidden)).is_none());

    click(&mut vcx, row(&keep));
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_mission_id, keep.missions[0].0);
        assert_eq!(s.visible_management(), None);
    });
}

#[gpui::test]
fn inbox_zero_is_calm_and_keeps_threads(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    assert!(vcx.debug_bounds("home-caught-up").is_none());
    let thread = session.update(&mut vcx, |s, cx| {
        s.apply_initial_view("w2-home-zero").expect("known stem");
        cx.notify();
        assert!(requests_for_project(s, None).is_empty());
        s.active_mission_id.clone()
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("home-caught-up").is_some());
    assert!(
        vcx.debug_bounds(leak(format!("home-thread-{thread}")))
            .is_some()
    );
}

#[gpui::test]
fn without_projects_the_composer_gives_way_to_add_project(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, false, |_| {});
    assert!(vcx.debug_bounds("home-start-thread").is_none());
    click(&mut vcx, "home-add-project");
    session.read_with(&vcx, |s, _| {
        assert!(matches!(
            s.active_management,
            Some(ManagementView::Onboarding(_))
        ));
    });
}
