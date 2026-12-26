//! The window around the pages: layout, keyboard, home, inbox, overlays and onboarding.

mod actions;
mod home;
mod home_navigation;
mod home_support;
mod inbox_choice;
mod inbox_selection;
mod keyboard;
mod layout;
mod onboarding_accounts;
mod onboarding_held_provider;
#[path = "onboarding_accounts/host.rs"]
mod onboarding_host;
mod onboarding_many;
mod onboarding_paste_code;
mod onboarding_providers;
mod onboarding_redesign;
mod overlay_focus;
#[path = "../paste_code_host/mod.rs"]
mod paste_code_host;
mod pr_diff_close;
mod setup_skip;
mod shell_chrome;
mod thread_launch;
mod thread_mode;
#[path = "../ui_sources/mod.rs"]
mod ui_sources;
