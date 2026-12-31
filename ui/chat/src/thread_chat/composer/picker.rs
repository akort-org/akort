//! The file picker behind a composer's Attach button.

use std::path::PathBuf;

use gpui::{Context, PathPromptOptions};

use super::Binding;
use crate::agent_chat::IncomingAttachment;
use akort_ui_session::session::DesktopSession;

/// The picked files, `None` when the owner cancelled, or why there was no picker.
type Picked = Result<Option<Vec<PathBuf>>, String>;

pub(super) fn open(
    binding: &Binding,
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) {
    binding.act_on_files(session, cx, |_, cx| {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        let binding = binding.clone();
        cx.spawn(async move |this, cx| {
            let picked = match answer.await {
                Ok(Ok(paths)) => Ok(paths),
                Ok(Err(error)) => Err(error.to_string()),
                Err(_) => Err("the picker gave no answer".to_owned()),
            };
            let applied = this.update(cx, |session, cx| {
                apply(&binding, session, picked, cx);
            });
            if let Err(error) = applied {
                tracing::warn!(code = "attachment_pick_dropped", %error, "session closed before the picked files were attached");
            }
        })
        .detach();
    });
}

/// Attaches what was picked; the picker can be open for long, so the target is checked again.
fn apply(
    binding: &Binding,
    session: &mut DesktopSession,
    picked: Picked,
    cx: &mut Context<DesktopSession>,
) {
    match picked {
        Ok(Some(paths)) => {
            let items = paths.into_iter().map(IncomingAttachment::File).collect();
            binding.attach(session, items, "Attachment rejected", cx);
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(code = "attachment_picker_failed", %error, "the file picker could not open");
            let detail = format!("Drop or paste the file here instead ({error})");
            session.push_error_toast("Cannot open the file picker", Some(detail.into()), cx);
        }
    }
}

#[cfg(test)]
#[path = "picker_tests.rs"]
mod tests;
