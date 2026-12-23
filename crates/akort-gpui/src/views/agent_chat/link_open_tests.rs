use gpui::{App, TestAppContext};

use super::*;
use crate::views::agent_chat::links::FileLinkState;
use crate::views::test_support::{TestDir, test_session};

fn opened(cx: &App) -> Option<String> {
    cx.try_global::<FileLinkState>()
        .and_then(|state| state.last_activated.as_ref())
        .map(|link| link.relative_path.clone())
}

#[gpui::test]
fn a_link_opens_only_after_the_background_check_and_never_outside_the_workspace(
    cx: &mut TestAppContext,
) {
    let temp = TestDir::new();
    let workspace = temp.path().join("workspace");
    let outside = temp.path().join("outside");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::create_dir_all(&outside).expect("outside");
    std::fs::write(workspace.join("ok.rs"), "").expect("file");
    std::fs::write(outside.join("secret.rs"), "").expect("file");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, workspace.join("escape")).expect("symlink");
    let session = test_session(cx, false);
    let click = |cx: &mut TestAppContext, raw: &str| {
        session.update(cx, |_, cx| {
            open_verified_link(workspace.clone(), raw.to_owned(), cx);
        });
    };

    let mut refused = vec!["../outside/secret.rs:1", "/etc/passwd:1"];
    if cfg!(unix) {
        refused.push("escape/secret.rs:1");
    }
    for raw in refused {
        click(cx, raw);
        cx.run_until_parked();
        assert_eq!(cx.read(opened), None, "{raw}");
        let blocked = session.read_with(cx, |s, _| {
            s.toasts.last().map(|toast| toast.title.to_string())
        });
        assert_eq!(blocked.as_deref(), Some("Link blocked"), "{raw}");
    }

    click(cx, "ok.rs:1");
    assert_eq!(cx.read(opened), None, "nothing opens before the check");
    cx.run_until_parked();
    assert_eq!(cx.read(opened).as_deref(), Some("ok.rs"));
}
