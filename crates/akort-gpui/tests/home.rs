use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, StoreSnapshot, connect, v1,
};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, ManagementView, PanelTab, bootstrap_store};
use akort_gpui::views::home::{
    MAX_THREADS_PER_PROJECT, MAX_TRIAGE_CARDS, ThreadState, composer_error, composer_input,
    filter_groups, host_pulse, live_filter, order_groups, provider_quotas, relative_age,
    requests_for_project, thread_state, thread_summary,
};
use akort_gpui::views::shortcuts::register_keybindings;
use akort_gpui::views::sidebar::{ProjectGroup, grouped_projects};
use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, px, size};

const HOME: Option<ManagementView> = Some(ManagementView::Home);

fn open_home(
    cx: &mut TestAppContext,
    seeded: bool,
    prepare: impl FnOnce(&mut DesktopSession),
) -> (Entity<DesktopSession>, VisualTestContext) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: if seeded { ENV_LOCAL } else { "env-home-test" }.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::with_storage(
            connected.client.clone(),
            scope,
            Arc::new(MemoryDeviceStorage::new()),
        );
        let mission_id = if seeded {
            bootstrap_store(&store).await.expect("bootstraps")
        } else {
            String::new()
        };
        (store, connected.shadow, mission_id)
    });
    cx.update(register_keybindings);
    let session = cx.new(|cx| {
        let mut s = DesktopSession::new(rt.clone(), store, shadow, "Shadow", mission_id, false, cx);
        s.projects_loaded = true;
        prepare(&mut s);
        s
    });
    let (_root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(1600.0)));
    session.update(&mut vcx, |s, cx| {
        s.open_management(HOME, cx);
    });
    vcx.run_until_parked();
    (session, vcx)
}

fn click(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is on screen"));
    vcx.simulate_click(bounds.center(), Modifiers::default());
    vcx.run_until_parked();
}

fn leak(selector: String) -> &'static str {
    Box::leak(selector.into_boxed_str())
}

fn settle(
    session: &Entity<DesktopSession>,
    vcx: &mut VisualTestContext,
    done: impl Fn(&DesktopSession) -> bool,
) {
    let rt = session.read_with(vcx, |s, _| s.rt.clone());
    for _ in 0..500 {
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(2)).await });
        vcx.run_until_parked();
        if session.read_with(vcx, |s, _| done(s)) {
            return;
        }
    }
    panic!("session did not settle within one second");
}

fn draft(vcx: &mut VisualTestContext) -> String {
    vcx.update(|_, cx| composer_input(cx).read(cx).text().to_owned())
}

fn project(id: &str, name: &str) -> v1::Project {
    v1::Project {
        r#ref: Some(v1::Ref {
            kind: "projects".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: "env-home-test".to_owned(),
        }),
        name: name.to_owned(),
        ..Default::default()
    }
}

fn group(id: &str, threads: usize) -> ProjectGroup {
    ProjectGroup {
        id: id.to_owned(),
        name: id.to_owned(),
        host: "Local".to_owned(),
        env_id: String::new(),
        settings: None,
        archived: false,
        revision: 1,
        missions: (0..threads)
            .map(|i| (format!("{id}-{i}"), format!("Thread {i}")))
            .collect(),
    }
}

fn ids(groups: &[ProjectGroup]) -> Vec<&str> {
    groups.iter().map(|g| g.id.as_str()).collect()
}

#[test]
fn groups_filter_and_put_the_busiest_project_first() {
    let mut archived = group("old", 9);
    archived.archived = true;
    let groups = vec![
        group("alpha", 1),
        group("beta", 3),
        group("empty", 0),
        archived,
        group("gamma", 2),
    ];
    let all = filter_groups(&groups, None);
    assert_eq!(ids(&all), ["alpha", "beta", "gamma"]);
    assert_eq!(ids(&order_groups(all)), ["beta", "alpha", "gamma"]);
    assert_eq!(ids(&filter_groups(&groups, Some("gamma"))), ["gamma"]);
    assert!(filter_groups(&groups, Some("empty")).is_empty());
    assert!(order_groups(Vec::new()).is_empty());

    assert_eq!(live_filter(&groups, Some("beta")), Some("beta"));
    assert_eq!(live_filter(&groups, Some("gone")), None);
    assert_eq!(live_filter(&groups, None), None);
}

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
        Some("3 agents working, 2 waiting")
    );
    assert_eq!(
        thread_summary(Some(&busy), true).as_deref(),
        Some("3 agents working, 1 waiting, 1 waiting for you")
    );
    assert_eq!(
        thread_summary(Some(&counts(0, 1, 0, 0)), false).as_deref(),
        Some("1 agent waiting")
    );
    assert_eq!(
        thread_summary(Some(&counts(0, 0, 0, 2)), false).as_deref(),
        Some("2 agents finished")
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
    let quotas = provider_quotas(&snapshot, 0);
    assert_eq!(quotas.len(), 1);
    assert_eq!(
        (quotas[0].label.as_str(), quotas[0].percent_left),
        ("Claude", 40)
    );

    snapshot.environment_id = "env-a".to_owned();
    let env = |stale: bool| v1::Environment {
        name: "This Mac".to_owned(),
        stale_since: stale.then(Default::default),
        ..Default::default()
    };
    Arc::make_mut(&mut snapshot.environments).insert("env-a".to_owned(), env(false));
    assert!(host_pulse(&snapshot).is_some_and(|h| h.online && h.name == "This Mac"));
    Arc::make_mut(&mut snapshot.environments).insert("env-a".to_owned(), env(true));
    assert!(host_pulse(&snapshot).is_some_and(|h| !h.online));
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
    let (session, mut vcx) = open_home(cx, false, |s| {
        s.projects.push(project("project-ghost", "Ghost"));
    });
    vcx.simulate_input("Keep this draft");
    click(&mut vcx, "home-start-thread");
    settle(&session, &mut vcx, |s| !s.new_thread_submitting);
    let error = session.update(&mut vcx, |s, cx| {
        assert_eq!(s.visible_management(), HOME);
        assert_eq!(composer_error(cx), s.last_error);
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
fn review_opens_needs_you_in_the_requesting_thread(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    let (req_id, mission) = session.read_with(&vcx, |s, _| {
        let req = s.owner_requests()[0].clone();
        let mission = s
            .snapshot
            .needs_you_source(&req)
            .mission_id
            .map(str::to_owned);
        (req.r#ref.expect("request ref").id, mission)
    });
    click(&mut vcx, leak(format!("home-review-{req_id}")));
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_tab, PanelTab::NeedsYou);
        assert_eq!(s.visible_management(), None);
        assert_eq!(Some(s.active_mission_id.clone()), mission);
    });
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
