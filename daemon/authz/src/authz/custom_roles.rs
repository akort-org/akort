//! Authorization base class for configured custom roles (`custom_role_bases`, harness hook H2).

use rusqlite::{Connection, OptionalExtension, params};

use super::CanonicalRole;

/// Base class for a non-canonical `role_key`, or `None` (PERMISSION_DENIED) when it cannot be resolved.
///
/// Only configured roles (a `role.config.<key>` meta row) resolve. Their `custom_role_bases` row names the
/// class; a role without one keeps the least-privilege `Researcher` default (D-10). A base that is invalid,
/// `root` or `sub_coordinator` denies.
pub fn base_class(sql: &Connection, role_key: &str) -> Option<CanonicalRole> {
    let config_key = format!("{}{role_key}", crate::role_config::ROLE_CONFIG_META_PREFIX);
    crate::storage::read_meta(sql, &config_key).ok().flatten()?;
    let base: Option<String> = sql
        .query_row(
            "SELECT base_role FROM custom_role_bases WHERE role_key = ?1",
            params![role_key],
            |row| row.get(0),
        )
        .optional()
        .ok()?;
    match base {
        None => Some(CanonicalRole::Researcher),
        Some(base) => permitted_base(&base),
    }
}

/// The class a custom role may be based on: any canonical role except `root` and `sub_coordinator`.
pub fn permitted_base(raw: &str) -> Option<CanonicalRole> {
    CanonicalRole::parse(raw)
        .filter(|role| !matches!(role, CanonicalRole::Root | CanonicalRole::SubCoordinator))
}
