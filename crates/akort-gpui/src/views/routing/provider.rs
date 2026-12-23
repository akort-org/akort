//! One provider: its accounts, sign-in order and the agents pinned to them.

use super::*;

pub(in crate::views) fn render_provider(
    session: &DesktopSession,
    harness_key: &str,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    account_setup::show_provider(harness_key);
    let target = account_setup::AccountTarget::of(&session.snapshot, harness_key);
    pools::render_pools(session, &target, layout.type_bump, cx)
}
