#[path = "../common/mod.rs"]
mod common;

mod account_identity;
mod account_pool_routing;
mod account_without_source;
mod codex_cliproxy_skip;
mod disconnected_account;
mod named_account_login;
mod onboarding_accounts_import;
mod onboarding_restage_confirm;
mod onboarding_workflow_and_dir;
#[cfg(unix)]
mod pasted_code_login;
#[cfg(unix)]
mod two_file_login;
mod unified_accounts_pool;

/// The account keys whose CLI signs in through a browser, as the installed providers say.
#[cfg(unix)]
fn browser_sign_in_providers() -> Vec<&'static str> {
    let port = akort_daemon_harness::test_support::account_port();
    let entries = port.catalog().entries().iter();
    entries
        .map(|entry| entry.meta.account_key)
        .filter(|provider| {
            port.login_style(provider)
                == Some(akort_daemon_kernel::login_files::LoginStyle::OpensBrowser)
        })
        .collect()
}
