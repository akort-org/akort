//! A late reply changes only what the screen says; the command it belongs to keeps running.

use std::time::Duration;

use gpui::{Context, Task};

use super::DesktopSession;

const REPLY_NOTICE_AFTER: Duration = Duration::from_secs(60);

impl DesktopSession {
    /// Runs `mark` once a reply is overdue; dropping the task cancels only the notice.
    pub(super) fn notice_when_late(
        &self,
        mark: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let timer = cx.background_executor().timer(REPLY_NOTICE_AFTER);
        let due = async move {
            timer.await;
            true
        };
        self.notice_after(due, mark, cx)
    }

    /// Runs `mark` once `due` resolves to true.
    pub(super) fn notice_after(
        &self,
        due: impl Future<Output = bool> + 'static,
        mark: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            if due.await {
                this.update(cx, |session, cx| {
                    mark(session, cx);
                    cx.notify();
                })
                .ok();
            }
        })
    }
}
