//! The window around the pages: layout, keyboard, home, inbox, overlays and onboarding.

mod action_prompt;
mod actions;
mod command_center;
mod home;
mod home_navigation;
pub(crate) mod home_support;
mod idle_repaints;
mod inbox_choice;
mod inbox_selection;
mod keyboard;
mod layout;
mod onboarding_accounts;
mod onboarding_held_provider;
#[path = "onboarding_accounts/host.rs"]
pub(crate) mod onboarding_host;
mod onboarding_many;
mod onboarding_paste_code;
mod onboarding_providers;
mod onboarding_redesign;
mod overlay_focus;
mod permission_card;
mod pr_diff_close;
mod setup_skip;
mod shell_chrome;
mod sidebar_threads;
mod startup;
mod thread_effort_and_place;
mod thread_launch;
mod thread_mode;
