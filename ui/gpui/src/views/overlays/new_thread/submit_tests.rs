use std::fs;
use std::path::Path;
use std::sync::Arc;

use akort_ui_session::session::BackgroundMode;
use akort_ui_session::test_support::{TestDir, shadow_session, wait_until};
use gpui::{Entity, TestAppContext};

use super::*;
use crate::v1;

fn init_git_repo(dir: &Path) {
    for part in ["objects", "refs/heads"] {
        fs::create_dir_all(dir.join(".git").join(part)).expect("git folder");
    }
    fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    fs::write(
        dir.join(".git/refs/heads/main"),
        "0123456789abcdef0123456789abcdef01234567",
    )
    .expect("main ref");
}

fn prepare_waiting_popover(
    session: &Entity<DesktopSession>,
    repo_dir: &Path,
    initial: &str,
    cx: &mut TestAppContext,
) {
    session.update(cx, |s, cx| {
        s.background = Some(BackgroundMode::new(false));
        let project_id = available_projects(s)
            .into_iter()
            .next()
            .expect("shadow session has a project")
            .id;
        let project = Arc::make_mut(&mut Arc::make_mut(&mut s.snapshot).projects)
            .get_mut(&project_id)
            .expect("project exists in snapshot");
        project.workspace_ref = Some(v1::Ref {
            kind: "dir_binding".to_owned(),
            id: repo_dir.display().to_string(),
            ..Default::default()
        });
        s.open_new_thread_popover_for(Some(project_id), cx);
        sync_new_thread_lifecycle(s, cx);
        let input = new_thread_input(cx);
        input.update(cx, |i, cx| i.sync_external(initial, cx));
    });
}

#[gpui::test]
fn typing_during_worktree_check_is_kept_when_launch_is_accepted(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    init_git_repo(dir.path());
    let (rt, store, session) = shadow_session(cx);
    prepare_waiting_popover(&session, dir.path(), "First draft", cx);

    session.update(cx, |s, cx| {
        submit_new_thread(s, "First draft".to_owned(), cx);
        assert!(worktree_form(cx.entity_id(), cx).is_waiting());
        assert!(!s.new_thread_submitting);
        let input = new_thread_input(cx);
        input.update(cx, |i, cx| {
            i.sync_external("First draft + typed during check", cx);
        });
    });

    cx.run_until_parked();
    assert!(session.read_with(cx, |s, _| s.new_thread_submitting));
    wait_until(cx, &rt, &session, |s| !s.new_thread_submitting);

    session.update(cx, |s, cx| {
        assert!(s.new_thread_popover_open);
        assert_eq!(
            new_thread_input(cx).read(cx).text(),
            "First draft + typed during check"
        );
    });
    store.close();
}

#[gpui::test]
fn normal_submit_clears_composer_including_leading_and_trailing_spaces(cx: &mut TestAppContext) {
    for prompt in ["Normal prompt", "  padded prompt  "] {
        let dir = TestDir::new();
        init_git_repo(dir.path());
        let (rt, store, session) = shadow_session(cx);
        prepare_waiting_popover(&session, dir.path(), prompt, cx);

        session.update(cx, |s, cx| {
            submit_new_thread(s, prompt.to_owned(), cx);
            assert!(worktree_form(cx.entity_id(), cx).is_waiting());
        });

        cx.run_until_parked();
        assert!(session.read_with(cx, |s, _| s.new_thread_submitting));
        wait_until(cx, &rt, &session, |s| !s.new_thread_submitting);

        session.update(cx, |s, cx| {
            assert!(!s.new_thread_popover_open, "{prompt:?}");
            assert_eq!(new_thread_input(cx).read(cx).text(), "", "{prompt:?}");
        });
        store.close();
    }

    let (rt, store, session) = shadow_session(cx);
    session.update(cx, |s, cx| {
        s.open_new_thread_popover(cx);
        sync_new_thread_lifecycle(s, cx);
        let input = new_thread_input(cx);
        input.update(cx, |i, cx| i.sync_external("  padded immediate  ", cx));
        submit_new_thread(s, "  padded immediate  ".to_owned(), cx);
        assert!(s.new_thread_submitting);
    });
    wait_until(cx, &rt, &session, |s| !s.new_thread_submitting);
    session.update(cx, |s, cx| {
        assert!(!s.new_thread_popover_open);
        assert_eq!(new_thread_input(cx).read(cx).text(), "");
    });
    store.close();
}
