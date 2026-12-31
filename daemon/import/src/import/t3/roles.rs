// SPDX-License-Identifier: AGPL-3.0-only
//! Maps Umcode role slugs to Akort role keys.

#[cfg(test)]
mod tests;

use super::reader::{Query, ReadError, Reader, id_sql, id_too_long_sql};

/// The base Akort gives custom roles, and the least privileged working role.
pub(in crate::import) const FALLBACK: &str = "researcher";
const ROLE_KEYS: [(&str, &str); 10] = [
    ("implementer", "implementer"),
    ("speccer", "speccer"),
    ("researcher", "researcher"),
    ("reviewer", "reviewer"),
    ("tester", "tester"),
    ("lead", "lead"),
    ("mechanical-implementer", "mechanical"),
    ("high-reasoning-implementer", "high_reasoning_implementer"),
    ("fanout-orchestrator", "fanout"),
    ("spec-reviewer", "spec_reviewer"),
];

pub(in crate::import) fn role_key(slug: &str) -> Option<&'static str> {
    ROLE_KEYS
        .iter()
        .find(|(known, _)| *known == slug)
        .map(|(_, key)| *key)
}

/// The fork database, which always has members and reservations.
pub(super) struct RoleSource<'f> {
    pub reader: &'f Reader<'f>,
    /// `ForkShape::roles`.
    pub inheritance: bool,
}

/// Role lookup over the fork database; without one every child gets the fallback role.
pub(super) struct Roles<'f> {
    fork: Option<RoleSource<'f>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Role {
    pub key: &'static str,
    /// The slug Umcode stored, unscrubbed.
    pub slug: Option<String>,
    /// False when `key` is the fallback and not a mapped role.
    pub mapped: bool,
    /// A role lookup failed; the reader has already warned.
    pub unread: bool,
}

impl<'f> Roles<'f> {
    pub(super) fn new(fork: Option<RoleSource<'f>>) -> Self {
        Self { fork }
    }

    /// Without a fork database a missing role is normal.
    pub(super) fn known(&self) -> bool {
        self.fork.is_some()
    }

    pub(super) fn of(&self, thread_id: Option<&str>) -> Role {
        let fallback = Role {
            key: FALLBACK,
            slug: None,
            mapped: false,
            unread: false,
        };
        let (Some(fork), Some(thread_id)) = (&self.fork, thread_id) else {
            return fallback;
        };
        let slug = match fork.slug(thread_id) {
            Ok(Some(slug)) => slug,
            Ok(None) => return fallback,
            Err(_) => {
                return Role {
                    unread: true,
                    ..fallback
                };
            }
        };
        let (key, unread) = match role_key(&slug) {
            Some(key) => (Some(key), false),
            None => match fork.inherited(&slug) {
                Ok(base) => (base.as_deref().and_then(role_key), false),
                Err(_) => (None, true),
            },
        };
        Role {
            key: key.unwrap_or(FALLBACK),
            slug: Some(slug),
            mapped: key.is_some(),
            unread,
        }
    }
}

impl RoleSource<'_> {
    fn slug(&self, thread_id: &str) -> Result<Option<String>, ReadError> {
        let from = "FROM fork_orch_members m
             LEFT JOIN fork_orch_reservations r ON r.id = m.reservation_id WHERE m.thread_id = ?1";
        let column = "COALESCE(m.role_slug, r.role_slug)";
        self.name("member_role", column, from, thread_id)
    }

    fn inherited(&self, slug: &str) -> Result<Option<String>, ReadError> {
        if !self.inheritance {
            return Ok(None);
        }
        let from = "FROM fork_orch_roles WHERE slug = ?1";
        self.name("role_base", "inherits_from", from, slug)
    }

    fn name(
        &self,
        name: &'static str,
        column: &str,
        from: &str,
        key: &str,
    ) -> Result<Option<String>, ReadError> {
        let sql = format!(
            "SELECT {}, {} {from}",
            id_too_long_sql(&[column.to_owned()]),
            id_sql(column)
        );
        let query = Query { name, sql: &sql };
        let row = self.reader.one(query, &[&key], |row| {
            Ok((row.get::<_, bool>(0)?, row.get::<_, Option<String>>(1)?))
        })?;
        let (too_long, value) = row.unwrap_or_default();
        self.reader.ids_too_long(name, usize::from(too_long));
        Ok(value)
    }
}
