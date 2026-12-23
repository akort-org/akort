//! Step 01 of setup: the accounts Akort can use now, ticked and one click away.

mod actions;
mod add_form;
mod auth_json;
mod capture;
mod compact;
mod copy;
mod detect;
mod empty;
mod list;
mod model;
mod parts;
mod provider;
mod rename;
mod state;
mod view;

pub(crate) use actions::dismiss_inside_step;
pub(crate) use capture::seed as seed_capture;
pub(super) use copy::StepView;
pub(super) use state::step_view;
pub(super) use view::render_step_accounts;

#[cfg(any(test, debug_assertions))]
pub use state::search_accounts_in_for_tests;
