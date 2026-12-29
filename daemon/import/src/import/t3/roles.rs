// SPDX-License-Identifier: AGPL-3.0-only
//! Maps Umcode role slugs to Akort role keys.
#![allow(dead_code)]

use super::reader::{Query, ReadError, Reader, id_sql, id_too_long_sql, warn_ids_too_long};

/// The base Akort gives custom roles, and the least privileged working role.
const FALLBACK: &str = "researcher";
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

fn role_key(slug: &str) -> Option<&'static str> {
    ROLE_KEYS
        .iter()
        .find(|(known, _)| *known == slug)
        .map(|(_, key)| *key)
}

/// The fork database and which of its role columns exist.
pub(super) struct RoleSource<'f> {
    pub reader: &'f Reader<'f>,
    /// `fork_orch_members` has `thread_id` and `role_slug`.
    pub members: bool,
    /// `fork_orch_members` has `reservation_id`; `fork_orch_reservations` has `id` and `role_slug`.
    pub reservations: bool,
    /// `fork_orch_roles` has `slug` and `inherits_from`.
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
        if !self.members {
            return Ok(None);
        }
        let (column, join) = if self.reservations {
            (
                "COALESCE(m.role_slug, r.role_slug)",
                " LEFT JOIN fork_orch_reservations r ON r.id = m.reservation_id",
            )
        } else {
            ("m.role_slug", "")
        };
        let from = format!("FROM fork_orch_members m{join} WHERE m.thread_id = ?1");
        self.name("member_role", column, &from, thread_id)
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
        warn_ids_too_long(name, usize::from(too_long));
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;
    use crate::import::t3::tests::logs::logged;
    use crate::import::test_support::UMCODE_FORK_SQL;

    fn fork_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(UMCODE_FORK_SQL).unwrap();
        conn
    }

    fn add_member(conn: &Connection, id: &str, slug: Option<&str>, reservation: Option<&str>) {
        conn.execute(
            "INSERT INTO fork_orch_members (thread_id, root_thread_id, parent_thread_id, depth, kind,
               reservation_id, role_slug, role_source, source, created_at)
             VALUES (?1, 'r', 'r', 1, 'subagent', ?3, ?2,
               CASE WHEN ?2 IS NOT NULL THEN 'orch_delegate' END, 'delegate', '1')",
            (id, slug, reservation),
        )
        .unwrap();
    }

    fn add_custom_role(conn: &Connection, slug: &str, base: Option<&str>) {
        conn.execute(
            "INSERT INTO fork_orch_roles
               (slug, label, kind, glyph, tint, inherits_from, upstream_role, sort_key, revision, updated_at)
             VALUES (?1, 'L', 'custom', 'g', 't', ?2, 'general', 1, 1, '1')",
            (slug, base),
        )
        .unwrap();
    }

    fn full<'f>(reader: &'f Reader<'f>) -> Roles<'f> {
        Roles::new(Some(RoleSource {
            reader,
            members: true,
            reservations: true,
            inheritance: true,
        }))
    }

    #[test]
    fn known_slugs_use_the_table_and_no_slug_reaches_root_or_coordinator() {
        let conn = fork_db();
        for (slug, _) in ROLE_KEYS {
            add_member(&conn, slug, Some(slug), None);
        }
        for slug in ["root", "coordinator", "mechanical", "unheard-of"] {
            add_member(&conn, slug, Some(slug), None);
        }
        let reader = Reader::new(&conn);
        let roles = full(&reader);
        for (slug, key) in ROLE_KEYS {
            assert!(!["root", "coordinator"].contains(&key));
            let role = roles.of(Some(slug));
            assert_eq!((role.key, role.mapped), (key, true), "{slug}");
        }
        for slug in ["root", "coordinator", "mechanical", "unheard-of"] {
            let role = roles.of(Some(slug));
            assert_eq!((role.key, role.mapped), (FALLBACK, false), "{slug}");
            assert_eq!(role.slug.as_deref(), Some(slug));
        }
    }

    #[test]
    fn a_reservation_fills_a_missing_slug_and_a_custom_role_uses_its_base() {
        let conn = fork_db();
        conn.execute_batch(
            "INSERT INTO fork_orch_reservations (id, root_thread_id, parent_thread_id, kind, request_key,
               request_namespace, client_request_id, state, role_slug, created_at, updated_at)
             VALUES ('res', 'r', 'r', 'local_delegate', 'k', 'n', 'c', 'bound', 'tester', '1', '1');",
        )
        .unwrap();
        add_custom_role(&conn, "ux-polish", Some("implementer"));
        add_custom_role(&conn, "baseless", None);
        add_member(&conn, "reserved", None, Some("res"));
        add_member(&conn, "own", Some("lead"), Some("res"));
        add_member(&conn, "custom", Some("ux-polish"), None);
        add_member(&conn, "baseless", Some("baseless"), None);
        add_member(&conn, "bare", None, Some("gone"));
        let reader = Reader::new(&conn);
        let roles = full(&reader);
        let (found, log) = logged(|| {
            ["reserved", "own", "custom", "baseless", "bare", "absent"].map(|id| {
                let role = roles.of(Some(id));
                assert!(!role.unread, "{id}");
                (role.key, role.slug)
            })
        });
        let slug = |s: &str| Some(s.to_owned());
        assert_eq!(
            found,
            [
                ("tester", slug("tester")),
                ("lead", slug("lead")),
                ("implementer", slug("ux-polish")),
                (FALLBACK, slug("baseless")),
                (FALLBACK, None),
                (FALLBACK, None),
            ]
        );
        assert!(!log.contains("umcode_"), "{log}");
        assert_eq!(Roles::new(None).of(Some("own")).key, FALLBACK);
        assert_eq!(roles.of(None).slug, None);
    }

    #[test]
    fn an_older_shape_is_read_without_its_missing_parts_and_a_failed_read_is_marked() {
        let old = Connection::open_in_memory().unwrap();
        old.execute_batch(
            "CREATE TABLE fork_orch_members (thread_id TEXT PRIMARY KEY, role_slug TEXT);
             INSERT INTO fork_orch_members VALUES ('t', 'speccer'), ('c', 'custom');",
        )
        .unwrap();
        let reader = Reader::new(&old);
        let roles = Roles::new(Some(RoleSource {
            reader: &reader,
            members: true,
            reservations: false,
            inheritance: false,
        }));
        assert_eq!(roles.of(Some("t")).key, "speccer");
        let custom = roles.of(Some("c"));
        assert_eq!((custom.key, custom.unread), (FALLBACK, false));

        let (role, log) = logged(|| full(&reader).of(Some("t")));
        assert_eq!((role.key, role.unread), (FALLBACK, true));
        assert!(log.contains("umcode_query_failed"), "{log}");
    }
}
