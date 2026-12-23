//! Add account: pick a provider, then sign in or describe the account.

use super::*;
use crate::components::Tone;
use crate::views::settings::parts::page_title;

pub(in crate::views) fn render_add_account(
    session: &DesktopSession,
    provider: Option<&str>,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let page = col()
        .gap(px(24.0))
        .child(page_title("Add account", None, None, bump))
        .children(sources::render_login_state(bump, cx));
    let Some(key) = provider else {
        return page.child(accounts::render_provider_choice(
            &session.snapshot,
            "Pick a provider",
            "Choose what the account is for.",
            cx,
        ));
    };
    match add_source::bind_for_visit(session, key, cx) {
        Some(binding) => page.child(add_source::render_add_source_panel(
            session, binding, bump, cx,
        )),
        None => page.child(notice(
            Tone::Warn,
            pools::unsupported_reason(&providers::provider_label(&session.snapshot, key)),
            bump,
        )),
    }
}
