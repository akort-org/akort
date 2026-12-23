//! The page inside Step 01 that adds another account. Its form is not built yet, so it only points to Settings.

use gpui::{ClickEvent, Context, InteractiveElement, IntoElement, StatefulInteractiveElement, div};

use crate::session::DesktopSession;

use super::super::chrome::{footer_bar, secondary_btn};
use super::super::shell::{StepContent, step_head};
use super::actions::show_page;
use super::state::StepPage;

pub(super) fn render_add_page(bump: f32, cx: &mut Context<DesktopSession>) -> StepContent {
    let back = secondary_btn("accounts-add-back", "Back", bump)
        .debug_selector(|| "accounts-add-back".to_owned())
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| show_page(StepPage::List, cx)));
    StepContent {
        head: step_head(
            "Add another account",
            "You can add one in Settings, Accounts. Your choices here are kept.",
            bump,
        ),
        body: div(),
        foot: footer_bar(back.into_any_element(), div().into_any_element()),
        scroll_id: "accounts-scroll",
    }
}
