//! Overlays own the keyboard over Home, and Escape unwinds them before the page and the thread.

mod home_support;

use akort_client::shadow::atlas::AGENT_CLIENT;
use akort_gpui::TextInputEvent;
use akort_gpui::session::{DesktopSession, ManagementView};
use akort_gpui::views::home::composer_input;
use gpui::{Context, TestAppContext, px, size};
use home_support::*;

type Open = fn(&mut DesktopSession, &mut Context<DesktopSession>);

fn first_project(session: &DesktopSession) -> String {
    let projects = session.all_projects();
    projects[0].r#ref.as_ref().expect("project ref").id.clone()
}

#[gpui::test]
fn every_overlay_takes_the_keyboard_from_home_and_gives_it_back(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    vcx.simulate_input("Ship it");
    let overlays: [(&str, bool, Open); 7] = [
        ("import", true, |s, cx| s.open_import_modal(cx)),
        ("palette", false, |s, cx| s.toggle_command_palette(cx)),
        ("new thread", false, |s, cx| s.open_new_thread_popover(cx)),
        ("account", true, |s, cx| s.toggle_account_popover(cx)),
        ("route picker", false, |s, cx| {
            s.open_route_picker_for(None, cx);
        }),
        ("project settings", true, |s, cx| {
            s.open_project_settings(first_project(s), cx);
        }),
        ("agent menu", false, |s, cx| {
            s.open_context_menu(AGENT_CLIENT.to_owned(), (100.0, 100.0), cx);
        }),
    ];
    for (name, press_enter, open) in overlays {
        assert!(composer_focused(&mut vcx), "before {name}");
        session.update(&mut vcx, open);
        vcx.run_until_parked();
        assert!(!composer_focused(&mut vcx), "{name} leaves Home focused");
        vcx.simulate_input("x");
        if press_enter {
            vcx.simulate_keystrokes("enter");
        }
        session.read_with(&vcx, |s, _| {
            assert!(s.main_window_overlay_open(), "{name} stays open");
            assert!(!s.new_thread_submitting, "{name} launched a thread");
        });
        assert_eq!(draft(&mut vcx), "Ship it", "{name} let typing through");
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert!(!s.main_window_overlay_open(), "{name} closes");
            assert_eq!(s.visible_management(), HOME);
        });
        assert!(composer_focused(&mut vcx), "{name} did not restore focus");
    }
}

#[gpui::test]
fn the_import_shortcut_blocks_a_launch_from_home(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    vcx.simulate_input("Ship it");
    vcx.simulate_keystrokes("ctrl-shift-i enter");
    session.read_with(&vcx, |s, _| {
        assert!(s.import_modal_open);
        assert!(!s.new_thread_submitting);
    });
}

#[gpui::test]
fn home_ignores_a_submit_that_arrives_before_the_overlay_is_drawn(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    vcx.simulate_input("Ship it");
    vcx.update(|_, cx| {
        session.update(cx, |s, cx| s.open_import_modal(cx));
        composer_input(cx).update(cx, |_, cx| cx.emit(TextInputEvent::Submit));
    });
    assert!(!session.read_with(&vcx, |s, _| s.new_thread_submitting));
}

#[gpui::test]
fn the_portrait_drawer_takes_the_keyboard_too(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    vcx.simulate_resize(size(px(900.0), px(1200.0)));
    vcx.run_until_parked();
    vcx.simulate_input("Ship it");
    vcx.simulate_keystrokes("ctrl-b enter");
    session.read_with(&vcx, |s, _| {
        assert!(s.drawer_open);
        assert!(!s.new_thread_submitting);
    });
    vcx.simulate_keystrokes("escape");
    assert!(!session.read_with(&vcx, |s, _| s.drawer_open));
    assert!(composer_focused(&mut vcx));
}

#[gpui::test]
fn escape_closes_a_palette_opened_over_the_import_dialog_first(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    session.update(&mut vcx, |s, cx| s.open_import_modal(cx));
    vcx.run_until_parked();
    vcx.simulate_keystrokes("ctrl-k");
    let layers = |vcx: &gpui::VisualTestContext| {
        session.read_with(vcx, |s, _| (s.command_palette_open, s.import_modal_open))
    };
    assert_eq!(layers(&vcx), (true, true));
    vcx.simulate_keystrokes("escape");
    assert_eq!(layers(&vcx), (false, true));
    assert!(!composer_focused(&mut vcx));
    vcx.simulate_keystrokes("escape");
    assert_eq!(layers(&vcx), (false, false));
    assert!(composer_focused(&mut vcx));
}

#[gpui::test]
fn escape_closes_the_page_and_leaves_the_thread_as_it_was(cx: &mut TestAppContext) {
    let (session, mut vcx) = open_home(cx, true, |_| {});
    let pages: [Open; 3] = [
        |s, cx| s.open_home(cx),
        |s, cx| s.set_settings_open(true, cx),
        |s, cx| s.open_management(Some(ManagementView::Docs), cx),
    ];
    for open in pages {
        let before = session.update(&mut vcx, |s, cx| {
            assert!(s.open_agent_inline_by_id(AGENT_CLIENT, cx));
            s.tree_focused_subtree = Some(AGENT_CLIENT.to_owned());
            s.queue_editor_open = true;
            let before = (s.inline_agent.clone(), s.selected_agent_id.clone());
            open(s, cx);
            assert!(s.full_page_open());
            before
        });
        vcx.run_until_parked();
        vcx.simulate_keystrokes("escape");
        session.read_with(&vcx, |s, _| {
            assert!(!s.full_page_open());
            assert_eq!(
                before,
                (s.inline_agent.clone(), s.selected_agent_id.clone())
            );
            assert!(s.inline_agent.is_some() && s.selected_agent_id.is_some());
            assert!(s.tree_focused_subtree.is_some() && s.queue_editor_open);
        });
    }
}
