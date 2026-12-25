//! Step 01 of setup: the accounts Akort can use now, ticked and one click away.

mod actions;
mod add_form;
mod capture;
mod compact;
mod copy;
mod empty;
mod found;
mod list;
mod model;
mod notes;
mod parts;
mod provider;
mod rename;
mod state;
#[cfg(test)]
mod test_host;
mod view;

#[doc(hidden)]
pub use actions::dismiss_inside_step;
pub(super) use copy::StepView;
#[doc(hidden)]
pub use state::awaits_account_search;
pub(super) use state::step_view;
pub(super) use view::render_step_accounts;

/// The row of a found login that is not its provider's first.
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub fn found_row_id_at(provider_key: &str, source_path: &str) -> String {
    found::path_row_id(provider_key, source_path, 0)
}
