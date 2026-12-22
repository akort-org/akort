//! A finished launch opens its thread only where the user left it, and a failed one keeps the draft.

mod home_support;

use std::sync::Arc;

use akort_gpui::TextInputConfig;
use akort_gpui::session::{DesktopSession, ManagementView, OnboardingStep, PanelTab, ToastKind};
use akort_gpui::text_input::input_for;
use akort_gpui::views::home::composer_error;
use akort_gpui::views::onboarding::reset_onboarding_ui_state;
use akort_gpui::views::overlays::selected_new_thread_project_id;
use gpui::{Context, Entity, TestAppContext, VisualTestContext, px, size};
use home_support::*;

const LAUNCH: Option<ManagementView> = Some(ManagementView::Onboarding(OnboardingStep::Launch));

fn popover_text(vcx: &mut VisualTestContext) -> String {
    vcx.update(|_, cx| {
        let config = TextInputConfig::composer("What do you want to work on? (optional)");
        let input = input_for("new-thread-prompt", config, cx);
        input.read(cx).text().to_owned()
    })
}

/// Follows the toast's "Open thread" action and returns the thread it opened.
fn follow_offer(session: &Entity<DesktopSession>, vcx: &mut VisualTestContext) -> String {
    session.update(vcx, |s, cx| {
        let toast = s.toasts.last().expect("a toast").clone();
        assert_eq!(toast.title.as_ref(), "Thread created");
        assert_eq!(toast.action_label.as_deref(), Some("Open thread"));
        s.trigger_toast_action(toast.id, cx);
        assert_eq!(s.visible_management(), None);
        s.active_mission().expect("the new thread").title.clone()
    })
}

#[gpui::test]
fn a_late_receipt_never_pulls_the_user_off_another_page(cx: &mut TestAppContext) {
    type Leave = fn(&mut DesktopSession, &mut Context<DesktopSession>);
    let (session, mut vcx) = open_home(cx, true, |_| {});
    let routes: [(&str, Leave); 4] = [
        ("Tab", |s, cx| s.set_tab(PanelTab::Plan, cx)),
        ("Settings", |s, cx| {
            s.open_management(None, cx);
            s.set_settings_open(true, cx);
        }),
        ("Round trip", |s, cx| {
            s.open_management(Some(ManagementView::Docs), cx);
            s.open_home(cx);
        }),
        ("Overlay", |s, cx| s.open_import_modal(cx)),
    ];
    for (title, leave) in routes {
        session.update(&mut vcx, |s, cx| s.open_home(cx));
        vcx.run_until_parked();
        click(&mut vcx, "home-composer-field");
        vcx.simulate_input(title);
        vcx.simulate_keystrokes("enter");
        let place = |s: &DesktopSession| {
            (
                s.active_mission_id.clone(),
                s.active_tab,
                s.visible_management(),
                s.settings_open,
                s.import_modal_open,
            )
        };
        let there = session.update(&mut vcx, |s, cx| {
            assert!(s.new_thread_submitting);
            leave(s, cx);
            place(s)
        });
        settle(&session, &mut vcx, |s| !s.new_thread_submitting);
        assert_eq!(session.read_with(&vcx, |s, _| place(s)), there, "{title}");
        assert_eq!(draft(&mut vcx), "", "an accepted draft is cleared");
        assert_eq!(follow_offer(&session, &mut vcx), title);
    }
}

#[gpui::test]
fn a_failed_launch_keeps_the_draft_after_the_user_left_home(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, false, ghost);
    vcx.simulate_input("Keep this draft");
    vcx.simulate_keystrokes("enter");
    session.update(&mut vcx, |s, cx| {
        assert!(s.new_thread_submitting);
        s.set_settings_open(true, cx);
        s.active_management = None;
    });
    settle(&session, &mut vcx, |s| !s.new_thread_submitting);
    session.update(&mut vcx, |s, cx| {
        assert!(s.settings_open && s.active_mission_id.is_empty());
        assert_eq!(s.toasts.last().map(|t| t.kind), Some(ToastKind::Error));
        assert_eq!(composer_error(cx), s.last_error);
    });
    assert_eq!(draft(&mut vcx), "Keep this draft");
}

#[gpui::test]
fn the_popover_opens_its_thread_only_while_it_is_still_open(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    for (title, close) in [("Stayed", false), ("Closed", true)] {
        session.update(&mut vcx, |s, cx| {
            s.open_home(cx);
            s.open_new_thread_popover(cx);
        });
        vcx.run_until_parked();
        let before = session.read_with(&vcx, |s, _| s.active_mission_id.clone());
        vcx.simulate_input(title);
        vcx.simulate_keystrokes("enter");
        assert!(session.read_with(&vcx, |s, _| s.new_thread_submitting));
        if close {
            vcx.simulate_keystrokes("escape");
        }
        settle(&session, &mut vcx, |s| !s.new_thread_submitting);
        session.read_with(&vcx, |s, _| {
            assert!(!s.new_thread_popover_open);
            assert_eq!(s.active_mission_id == before, close, "{title}");
            assert_eq!(s.visible_management(), HOME.filter(|_| close));
        });
    }
    assert_eq!(follow_offer(&session, &mut vcx), "Closed");
}

#[gpui::test]
fn a_draft_rejected_after_its_popover_closed_returns_in_the_next_one(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, false, ghost);
    let reopen = |vcx: &mut VisualTestContext| {
        session.update(vcx, |s, cx| s.open_new_thread_popover(cx));
        vcx.run_until_parked();
        popover_text(vcx)
    };
    assert_eq!(reopen(&mut vcx), "");
    vcx.simulate_input("Keep this draft");
    vcx.simulate_keystrokes("enter");
    vcx.simulate_keystrokes("escape");
    assert_eq!(popover_text(&mut vcx), "");
    settle(&session, &mut vcx, |s| !s.new_thread_submitting);
    assert_eq!(reopen(&mut vcx), "Keep this draft");
    vcx.simulate_keystrokes("escape");
    assert_eq!(reopen(&mut vcx), "", "a draft closed by hand is discarded");
}

#[gpui::test]
fn a_failed_launch_never_lands_in_another_projects_popover(cx: &mut TestAppContext) {
    const OTHER: &str = "project-other";
    let (session, mut vcx) = open_home(cx, false, |s| {
        ghost(s);
        Arc::make_mut(&mut s.projects).push(project(OTHER, "Other"));
    });
    let open = |vcx: &mut VisualTestContext, id: &str| {
        session.update(vcx, |s, cx| {
            s.open_new_thread_popover_for(Some(id.to_owned()), cx);
        });
        vcx.run_until_parked();
    };
    let form = |vcx: &mut VisualTestContext| {
        let project = session.update(vcx, |s, cx| selected_new_thread_project_id(s, cx));
        (project, popover_text(vcx))
    };
    for typed in ["", "For the other one"] {
        open(&mut vcx, "project-ghost");
        vcx.simulate_input("For the ghost");
        vcx.simulate_keystrokes("enter escape");
        open(&mut vcx, OTHER);
        vcx.simulate_input(typed);
        assert!(session.read_with(&vcx, |s, _| s.new_thread_submitting));
        settle(&session, &mut vcx, |s| !s.new_thread_submitting);
        assert_eq!(form(&mut vcx), (OTHER.to_owned(), typed.to_owned()));

        vcx.simulate_keystrokes("escape");
        open(&mut vcx, OTHER);
        assert_eq!(form(&mut vcx), (OTHER.to_owned(), String::new()));
        vcx.simulate_keystrokes("escape");
        open(&mut vcx, "project-ghost");
        let kept = ("project-ghost".to_owned(), "For the ghost".to_owned());
        assert_eq!(form(&mut vcx), kept);
        vcx.simulate_keystrokes("escape");
    }
}

#[gpui::test]
fn opening_the_portrait_sidebar_during_a_launch_keeps_it_open(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    vcx.simulate_resize(size(px(900.0), px(1200.0)));
    for (title, keys, open) in [
        ("Opened", "ctrl-b", true),
        ("Peeked", "ctrl-b ctrl-b", false),
    ] {
        session.update(&mut vcx, |s, cx| s.open_home(cx));
        vcx.run_until_parked();
        click(&mut vcx, "home-composer-field");
        vcx.simulate_input(title);
        let before = session.read_with(&vcx, |s, _| s.active_mission_id.clone());
        vcx.simulate_keystrokes("enter");
        assert!(session.read_with(&vcx, |s, _| s.new_thread_submitting));
        vcx.simulate_keystrokes(keys);
        settle(&session, &mut vcx, |s| !s.new_thread_submitting);
        session.read_with(&vcx, |s, _| {
            assert_eq!(s.drawer_open, open, "{title}");
            assert_eq!(s.active_mission_id, before, "{title}");
            assert_eq!(s.visible_management(), HOME, "{title}");
        });
        assert_eq!(follow_offer(&session, &mut vcx), title);
    }
}

fn open_launch_step(session: &Entity<DesktopSession>, vcx: &mut VisualTestContext) {
    session.update(vcx, |s, cx| {
        s.active_mission_id.clear();
        s.open_management(LAUNCH, cx);
    });
    vcx.run_until_parked();
}

#[gpui::test]
fn onboarding_stays_until_the_first_thread_exists(cx: &mut TestAppContext) {
    reset_onboarding_ui_state();
    let (session, mut vcx) = open_home(cx, true, |_| {});
    let before = session.read_with(&vcx, |s, _| s.snapshot.missions.len());
    open_launch_step(&session, &mut vcx);
    click(&mut vcx, "onboard-launch-thread");
    session.read_with(&vcx, |s, _| {
        assert!(s.new_thread_submitting);
        assert_eq!(s.active_management, LAUNCH);
    });
    click(&mut vcx, "onboard-launch-thread");
    settle(&session, &mut vcx, |s| !s.new_thread_submitting);
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.visible_management(), None);
        assert!(s.active_mission().is_some());
        assert!(s.fresh_onboarding_dismissed);
        assert_eq!(
            s.snapshot.missions.len(),
            before + 1,
            "one click, one thread"
        );
    });

    open_launch_step(&session, &mut vcx);
    click(&mut vcx, "onboard-launch-thread");
    session.update(&mut vcx, |s, cx| s.set_tab(PanelTab::NeedsYou, cx));
    settle(&session, &mut vcx, |s| !s.new_thread_submitting);
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_tab, PanelTab::NeedsYou);
        assert!(s.active_mission_id.is_empty());
    });
}

#[gpui::test]
fn a_failed_onboarding_launch_explains_itself_and_can_be_retried(cx: &mut TestAppContext) {
    reset_onboarding_ui_state();
    let (session, mut vcx) = open_home(cx, true, |_| {});
    session.update(&mut vcx, |s, _| {
        let ghost = project("project-ghost", "Ghost");
        Arc::make_mut(&mut s.snapshot).projects =
            Arc::new([("project-ghost".to_owned(), ghost)].into());
    });
    open_launch_step(&session, &mut vcx);
    click(&mut vcx, "onboard-launch-thread");
    settle(&session, &mut vcx, |s| !s.new_thread_submitting);
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, LAUNCH);
        assert!(!s.fresh_onboarding_dismissed);
        assert_eq!(s.toasts.last().map(|t| t.kind), Some(ToastKind::Error));
        assert!(s.last_error.is_some());
    });

    session.update(&mut vcx, |s, _| s.snapshot = s.store.snapshot());
    click(&mut vcx, "onboard-launch-thread");
    settle(&session, &mut vcx, |s| !s.new_thread_submitting);
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.last_error, None);
        assert!(!matches!(
            s.active_management,
            Some(ManagementView::Onboarding(_))
        ));
        assert!(!s.active_mission_id.is_empty());
    });
}
