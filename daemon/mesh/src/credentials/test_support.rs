//! The vault a daemon of this build opens, for every crate whose tests must stay off the OS keyring.

pub fn default_vault_mode(state_dir: &std::path::Path) -> &'static str {
    super::default_vault_mode(state_dir)
}
