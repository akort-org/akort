// SPDX-License-Identifier: AGPL-3.0-only

use super::*;
use crate::jsonl::tests::{folder, skipped};
use crate::tests::TempDir;

const SCHEMA: &str = "
    PRAGMA journal_mode = WAL;
    CREATE TABLE projection_projects (
        project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT,
        created_at TEXT, updated_at TEXT, deleted_at TEXT, archived_at TEXT
    );
    CREATE INDEX idx_projection_projects_updated_at ON projection_projects(updated_at);
    CREATE INDEX idx_projection_projects_workspace_root_deleted_at
        ON projection_projects(workspace_root, deleted_at);
    CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY);";

/// A home whose T3 is closed and has this database.
fn home(sql: &str) -> (TempDir, T3) {
    let tmp = TempDir::new("t3");
    let db = tmp.write(".t3/userdata/statev2.sqlite", "");
    Connection::open(db)
        .and_then(|db| db.execute_batch(sql))
        .expect("seed");
    let reader = T3::new(Some(tmp.path()));
    (tmp, reader)
}

mod folders {
    use super::*;

    #[test]
    fn lists_active_projects_with_last_used_and_skips_deleted_archived_or_blank() {
        let (_tmp, reader) = home(&format!(
            "{SCHEMA} INSERT INTO projection_projects VALUES
            ('1', '', '/app', '2026-01-01T00:00:00Z', '2026-05-01T12:00:00Z', NULL, NULL),
            ('2', '', '/app', '2026-01-01T00:00:00Z', '2026-04-01T12:00:00Z', '', ' '),
            ('3', '', ' /no time ', '2026-01-01T00:00:00Z', NULL, NULL, NULL),
            ('4', '', '/bad time', '2026-01-01T00:00:00Z', 'soon', NULL, NULL),
            ('5', '', '/deleted', '', '', '2026-05-03T00:00:00Z', NULL),
            ('6', '', '/archived', '', '', NULL, '2026-05-03T00:00:00Z'),
            ('7', '', '', '', '', NULL, NULL), ('8', '', '  ', '', '', NULL, NULL),
            ('9', '', NULL, '', '', NULL, NULL),
            ('10', '', CAST(x'2FFF' AS TEXT), '', '', NULL, NULL);"
        ));
        assert_eq!(reader.id(), SourceId::T3Code);
        assert_eq!(reader.detect(), Detected::Found);
        let found = reader.folders().expect("folders");
        let newest = time::parse("2026-05-01T12:00:00Z");
        assert!(newest.is_some());
        let expected = [
            folder("/app", newest),
            folder("/bad time", None),
            folder(" /no time ", None),
        ];
        assert_eq!(found.items, expected);
        let expected = [
            ("a deleted project", Some(1)),
            ("a project that cannot be read", Some(1)),
            ("a project without a folder", Some(3)),
            ("an archived project", Some(1)),
        ];
        assert_eq!(skipped(&found), expected);
    }

    #[test]
    fn missing_database_is_absent_and_unknown_or_v1_schema_gives_its_sentence() {
        let tmp = TempDir::new("t3-missing");
        std::fs::create_dir_all(tmp.path().join(".t3/userdata")).expect("folder");
        let reader = T3::new(Some(tmp.path()));
        assert_eq!(reader.detect(), Detected::Absent);
        assert_eq!(reader.folders(), Ok(Found::default()));

        let drop_index = "DROP INDEX idx_projection_projects_workspace_root_deleted_at;";
        let cases = [
            (
                "CREATE TABLE projection_projects (workspace_root TEXT);".to_owned(),
                UPDATE_T3,
            ),
            ("CREATE TABLE other (id TEXT);".to_owned(), UNKNOWN_SCHEMA),
            (format!("{SCHEMA} {drop_index}"), UNKNOWN_SCHEMA),
            (
                format!("{SCHEMA} DROP TABLE projection_projects;"),
                UNKNOWN_SCHEMA,
            ),
        ];
        for (sql, expected) in &cases {
            let (_tmp, reader) = home(sql);
            assert_eq!(
                reader.detect(),
                Detected::Unreadable(expected.reason()),
                "{sql}"
            );
            assert_eq!(reader.folders(), Err(*expected), "{sql}");
        }
        assert_eq!(cases.len(), 4);
        println!("variants: {}", cases.len());
    }

    #[test]
    fn a_file_that_is_no_database_gives_its_sentence() {
        let tmp = TempDir::new("t3-garbage");
        tmp.write(".t3/userdata/statev2.sqlite", &"no database ".repeat(100));
        let found = T3::new(Some(tmp.path())).folders();
        let expected = ReadError::Unreadable("T3 Code's database cannot be read");
        assert_eq!(found, Err(expected));
    }

    #[test]
    fn threads_title_and_read_are_unsupported() {
        crate::jsonl::tests::assert_lists_only_folders(&T3::new(None));
    }
}

mod budget {
    use super::*;

    /// All that SQLite runs to open the database and look at its schema, its own statements included.
    const LOOK: [&str; 11] = [
        "PRAGMA temp_store='MEMORY'",
        "BEGIN DEFERRED",
        "PRAGMA table_info='projection_projects'",
        "SELECT name FROM pragma_table_info(?1)",
        "PRAGMA table_info='orchestration_v2_projection_threads'",
        "SELECT name FROM pragma_table_info(?1)",
        "PRAGMA index_xinfo='idx_projection_projects_workspace_root_deleted_at'",
        "PRAGMA index_xinfo='idx_projection_projects_updated_at'",
        "PRAGMA index_xinfo='sqlite_autoindex_projection_projects_1'",
        "PRAGMA index_list='projection_projects'",
        "SELECT i.name FROM pragma_index_list(?1) i JOIN pragma_index_xinfo(i.name) c \
         WHERE NOT i.partial AND c.seqno = 0 AND c.name = 'workspace_root' AND c.coll = 'BINARY'",
    ];

    #[test]
    fn folders_is_one_indexed_query_with_no_full_scan() {
        let (tmp, reader) = home(&format!(
            "{SCHEMA} WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4097)
            INSERT INTO projection_projects (project_id, workspace_root) SELECT i, '/p/' || i FROM n;"
        ));
        let looked = |more: usize| {
            let mut all = open::hooks::take_statements();
            assert_eq!(all.pop().expect("the last one").0, "ROLLBACK");
            let others = all.split_off(all.len() - more);
            let sql: Vec<_> = all.into_iter().map(|(sql, _)| sql).collect();
            assert_eq!(sql, LOOK);
            others
        };
        crate::dir::opened::take();
        open::hooks::take_opened();
        assert_eq!(reader.detect(), Detected::Found);
        looked(0);

        let found = reader.folders().expect("folders");
        assert_eq!(found.items.len(), 4_096);
        assert_eq!(
            skipped(&found),
            [("more folders than can be looked at", None)]
        );
        let (sql, scanned) = looked(1).remove(0);
        assert_eq!(scanned, 0);
        assert_eq!(open::hooks::take_opened(), 2, "once for each call");
        assert_eq!(crate::dir::opened::take(), 0, "opened past SQLite");

        let db = Connection::open(tmp.path().join(".t3/userdata/statev2.sqlite")).expect("open");
        let mut plan = db
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("explain");
        let plan = plan.query_map([], |row| row.get(3)).expect("plan");
        let plan: Vec<String> = plan.collect::<Result<_, _>>().expect("plan");
        let index = "USING INDEX idx_projection_projects_workspace_root_deleted_at";
        assert!(plan.iter().any(|step| step.contains(index)), "{plan:?}");
        assert!(
            plan.iter().all(|step| !step.starts_with("SCAN")),
            "{plan:?}"
        );
    }
}
