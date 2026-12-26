//! Settings pages: accounts, approvals, machines, models, projects and tools.

mod account_sources;
#[path = "settings_add_account/host.rs"]
mod add_account_host;
mod approvals_accounts;
mod approvals_support;
mod environments;
mod environments_support;
mod model_policy;
mod named_sign_in;
#[path = "../paste_code_host/mod.rs"]
mod paste_code_host;
mod settings_accounts;
mod settings_add_account;
mod settings_app_tools;
mod settings_held_provider;
mod settings_machines_usage;
mod settings_models;
mod settings_models_stages;
mod settings_paste_code;
mod settings_project;
mod settings_project_revisions;
mod settings_provider;
mod settings_renewal;
mod settings_search;
mod settings_shell;
mod settings_tools_data;
#[path = "../ui_sources/mod.rs"]
mod ui_sources;
