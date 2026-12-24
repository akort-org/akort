//! Checks a clicked file link against the workspace off the UI thread before anything is opened.

use std::path::PathBuf;

use gpui::{ClipboardItem, Context, Global, Task};

use akort_ui_session::session::DesktopSession;

use super::links;

/// The check for the newest click; a newer click replaces it.
#[derive(Default)]
struct PendingLink(Option<Task<()>>);

impl Global for PendingLink {}

pub(super) fn open_verified_link(root: PathBuf, raw: String, cx: &mut Context<DesktopSession>) {
    let check = cx
        .background_executor()
        .spawn(async move { links::resolve_workspace_file_link(&root, &raw) });
    let open = cx.spawn(async move |this, cx| {
        let checked = check.await;
        let _ = this.update(cx, |session, cx| match checked {
            Ok(verified) => {
                let display = verified.display.clone();
                links::activate_workspace_link(verified, cx);
                cx.write_to_clipboard(ClipboardItem::new_string(display.clone()));
                session.push_info_toast(format!("Copied {display}"), None, cx);
            }
            Err(error) => {
                session.push_error_toast("Link blocked", Some(error.to_string().into()), cx);
            }
        });
    });
    cx.default_global::<PendingLink>().0 = Some(open);
}

#[cfg(test)]
#[path = "link_open_tests.rs"]
mod tests;
