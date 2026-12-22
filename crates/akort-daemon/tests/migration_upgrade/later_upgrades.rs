use akort_daemon::clock::digest_hex;
use akort_daemon::storage::{LATEST_SCHEMA_VERSION, migrate_through};

use crate::common::*;
use crate::peer_lane_support::{db, has_column, has_object};
use crate::released::{CHECKSUMS, all_rows};
use crate::support::{ENV, MIGRATION_SQLS};
use crate::wave4_schema::assert_constraint_violation;

#[tokio::test]
async fn upgrade_0014_to_0015_adds_remediation_tables_and_account_label() {
    let dir = TestDir::new("migration-0015-remediation");
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 14).expect("migrate through 14");
        conn.execute_batch(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, generation, created_at_ms,
               updated_at_ms)
             VALUES ('acct-0015', 'claude', 'org-0015', 'custom', 1, 1, 'none',
                     'https://gw.test/v1', 'vault:old', 2, 1, 1)",
        )
        .expect("0014-era account source");
        assert!(!has_column(&conn, "account_sources", "label"));
        assert!(!has_object(&conn, "table", "push_tokens"));
    }

    let shipped_0015 = digest_hex(&[MIGRATION_SQLS[14].1.as_bytes()]);
    for pass in ["upgrade", "reopen"] {
        shutdown(open_plain(&dir, ENV, clock()));
        let conn = db(&dir);
        conn.pragma_update(None, "foreign_keys", "ON")
            .expect("foreign_keys");
        let newest: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("newest version");
        assert_eq!(newest, LATEST_SCHEMA_VERSION, "{pass}: newest version");
        assert_eq!(newest, 19, "{pass}: schema is at 19");
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(after.len(), 19, "{pass}: 1..=19 are applied once");
        assert_eq!(
            after[14],
            vec![15.into(), shipped_0015.clone().into()],
            "{pass}: 0015 records the shipped sql"
        );

        for table in [
            "push_tokens",
            "pr_changes",
            "pr_hunks",
            "transcript_attachments",
        ] {
            assert!(has_object(&conn, "table", table), "{pass}: {table} exists");
        }
        for index in [
            "push_tokens_owner_idx",
            "pr_changes_pr_path_idx",
            "pr_hunks_file_ordinal_idx",
            "pr_hunks_pr_idx",
            "transcript_attachments_artifact_idx",
        ] {
            assert!(has_object(&conn, "index", index), "{pass}: {index} exists");
        }

        assert_eq!(
            all_rows(&conn, "SELECT account_id, label FROM account_sources"),
            vec![vec!["acct-0015".to_owned().into(), "".to_owned().into()]],
            "{pass}: the legacy account keeps its row with an empty label"
        );
    }

    let conn = db(&dir);
    conn.pragma_update(None, "foreign_keys", "ON")
        .expect("foreign_keys");

    conn.execute_batch(
        "UPDATE account_sources SET label = 'Work account' WHERE account_id = 'acct-0015'",
    )
    .expect("label update passes the existing triggers");
    assert_eq!(
        all_rows(
            &conn,
            "SELECT label, generation, secret_ref FROM account_sources"
        ),
        vec![vec![
            "Work account".to_owned().into(),
            2.into(),
            "vault:old".to_owned().into()
        ]],
        "a label change does not touch the binding"
    );

    conn.execute_batch(
        "INSERT INTO push_tokens (device_id, platform, token_ciphertext_or_opaque, updated_at, owner_principal)
         VALUES ('dev-1', 'ios', 'opaque-token', 1, 'principal-1');
         INSERT INTO pr_changes (file_id, pr_id, path, old_path, change_kind, additions, deletions,
           hunk_count, updated_at_ms)
         VALUES ('file-1', 'pr-1', 'src/b.rs', 'src/a.rs', 'renamed', 3, 1, 1, 1);
         INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start,
           new_lines, updated_at_ms)
         VALUES ('hunk-1', 'file-1', 'pr-1', 0, 1, 2, 1, 4, 1);
         INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, size_bytes,
           sha256, created_at_ms)
         VALUES ('item-1', 0, 'artifact-1', 'image/png', 10,
                 '0000000000000000000000000000000000000000000000000000000000000000', 1);",
    )
    .expect("valid rows");
    assert_eq!(
        all_rows(
            &conn,
            "SELECT endpoint, topic FROM push_tokens WHERE device_id = 'dev-1'"
        ),
        vec![vec!["".to_owned().into(), "".to_owned().into()]],
        "push token defaults"
    );
    assert_eq!(
        all_rows(
            &conn,
            "SELECT revision, body_ref_kind, body_ref_id FROM pr_hunks WHERE hunk_id = 'hunk-1'"
        ),
        vec![vec![1.into(), "".to_owned().into(), "".to_owned().into()]],
        "hunk defaults"
    );

    for (case, sql) in [
        (
            "push platform",
            "INSERT INTO push_tokens (device_id, platform, token_ciphertext_or_opaque, updated_at, owner_principal) VALUES ('dev-2', 'web', 't', 1, 'p')",
        ),
        (
            "push empty token",
            "INSERT INTO push_tokens (device_id, platform, token_ciphertext_or_opaque, updated_at, owner_principal) VALUES ('dev-3', 'ios', '', 1, 'p')",
        ),
        (
            "push duplicate device",
            "INSERT INTO push_tokens (device_id, platform, token_ciphertext_or_opaque, updated_at, owner_principal) VALUES ('dev-1', 'ios', 't', 1, 'p')",
        ),
        (
            "pr change kind",
            "INSERT INTO pr_changes (file_id, pr_id, path, change_kind, updated_at_ms) VALUES ('file-2', 'pr-1', 'x', 'copied', 1)",
        ),
        (
            "pr change revision",
            "INSERT INTO pr_changes (file_id, pr_id, path, change_kind, revision, updated_at_ms) VALUES ('file-3', 'pr-1', 'x', 'added', 0, 1)",
        ),
        (
            "orphan hunk file",
            "INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, updated_at_ms) VALUES ('hunk-2', 'file-missing', 'pr-1', 0, 1, 1, 1, 1, 1)",
        ),
        (
            "hunk pr_id drifts from its file's pr_id",
            "INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, updated_at_ms) VALUES ('hunk-drift', 'file-1', 'pr-2', 5, 1, 1, 1, 1, 1)",
        ),
        (
            "hunk body ref kind without id",
            "INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, body_ref_kind, body_ref_id, updated_at_ms) VALUES ('hunk-kind', 'file-1', 'pr-1', 6, 1, 1, 1, 1, 'blob', '', 1)",
        ),
        (
            "hunk body ref id without kind",
            "INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, body_ref_kind, body_ref_id, updated_at_ms) VALUES ('hunk-id', 'file-1', 'pr-1', 7, 1, 1, 1, 1, '', 'ref-1', 1)",
        ),
        (
            "attachment sha256 uppercase",
            "INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, size_bytes, sha256, created_at_ms) VALUES ('item-upper', 0, 'a', 'text/plain', 1, 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA', 1)",
        ),
        (
            "attachment sha256 non-hex",
            "INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, size_bytes, sha256, created_at_ms) VALUES ('item-nonhex', 0, 'a', 'text/plain', 1, 'gggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggg', 1)",
        ),
        (
            "account label over 256 bytes",
            "UPDATE account_sources SET label = printf('%0257d', 0) WHERE account_id = 'acct-0015'",
        ),
        (
            "duplicate hunk ordinal",
            "INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, updated_at_ms) VALUES ('hunk-3', 'file-1', 'pr-1', 0, 1, 1, 1, 1, 1)",
        ),
        (
            "attachment sha256 length",
            "INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, size_bytes, sha256, created_at_ms) VALUES ('item-2', 0, 'a', 'text/plain', 1, 'abc', 1)",
        ),
        (
            "attachment duplicate ordinal",
            "INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, size_bytes, sha256, created_at_ms) VALUES ('item-1', 0, 'a', 'text/plain', 1, '0000000000000000000000000000000000000000000000000000000000000000', 1)",
        ),
    ] {
        assert_constraint_violation(&conn, case, sql);
    }

    conn.execute_batch("DELETE FROM pr_changes WHERE file_id = 'file-1'")
        .expect("delete file");
    assert_eq!(
        all_rows(&conn, "SELECT COUNT(*) FROM pr_hunks"),
        vec![vec![0.into()]],
        "hunks cascade with their file"
    );
    drop(conn);

    shutdown(open_plain(&dir, ENV, clock()));
    let conn = db(&dir);
    assert_eq!(
        all_rows(&conn, "SELECT label FROM account_sources"),
        vec![vec!["Work account".to_owned().into()]],
        "reopening preserves the label"
    );
    assert_eq!(
        all_rows(&conn, "SELECT device_id FROM push_tokens"),
        vec![vec!["dev-1".to_owned().into()]],
        "reopening preserves the push token"
    );
    assert_eq!(
        all_rows(&conn, "SELECT COUNT(*) FROM schema_migrations"),
        vec![vec![LATEST_SCHEMA_VERSION.into()]],
        "reopening does not reapply 0015..=0019"
    );
}

#[tokio::test]
async fn upgrade_0015_to_0016_adds_scheduled_tasks_table() {
    let dir = TestDir::new("migration-0016-scheduled-tasks");
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 15).expect("migrate through 15");
        assert!(!has_object(&conn, "table", "scheduled_tasks"));
    }

    let shipped_0016 = digest_hex(&[MIGRATION_SQLS[15].1.as_bytes()]);
    let shipped_0017 = digest_hex(&[MIGRATION_SQLS[16].1.as_bytes()]);
    for pass in ["upgrade", "reopen"] {
        shutdown(open_plain(&dir, ENV, clock()));
        let conn = db(&dir);
        conn.pragma_update(None, "foreign_keys", "ON")
            .expect("foreign_keys");
        let newest: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("newest version");
        assert_eq!(newest, LATEST_SCHEMA_VERSION, "{pass}: newest version");
        assert_eq!(newest, 19, "{pass}: schema is at 19");
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(after.len(), 19, "{pass}: 1..=19 are applied once");
        assert_eq!(
            after[15],
            vec![16.into(), shipped_0016.clone().into()],
            "{pass}: 0016 records the shipped sql"
        );
        assert_eq!(
            after[16],
            vec![17.into(), shipped_0017.clone().into()],
            "{pass}: 0017 records the shipped sql"
        );
        assert!(
            has_object(&conn, "table", "scheduled_tasks"),
            "{pass}: scheduled_tasks table exists"
        );
        for index in ["idx_scheduled_tasks_due", "idx_scheduled_tasks_project"] {
            assert!(has_object(&conn, "index", index), "{pass}: {index} exists");
        }
    }

    let conn = db(&dir);
    conn.execute_batch(
        "INSERT INTO scheduled_tasks (
            id, project_id, bound_mission_id, title, enabled, next_run_at_ms,
            run_count, last_run_at_ms, last_run_status, updated_at_ms,
            created_at_ms, client_request_id, body
         ) VALUES (
            'sched-000001', 'proj-1', NULL, 'Daily standup', 1, 1780000000000,
            0, NULL, 0, 1779999000000, 1779999000000, 'req-1', X'0A01'
         );",
    )
    .expect("valid scheduled task row");

    for (case, sql) in [
        (
            "empty id",
            "INSERT INTO scheduled_tasks (id, project_id, title, enabled, run_count, updated_at_ms, created_at_ms, client_request_id, body) VALUES ('', 'proj-1', 'T', 1, 0, 1, 1, 'r', X'01')",
        ),
        (
            "empty title",
            "INSERT INTO scheduled_tasks (id, project_id, title, enabled, run_count, updated_at_ms, created_at_ms, client_request_id, body) VALUES ('s-2', 'proj-1', '', 1, 0, 1, 1, 'r', X'01')",
        ),
        (
            "invalid enabled",
            "INSERT INTO scheduled_tasks (id, project_id, title, enabled, run_count, updated_at_ms, created_at_ms, client_request_id, body) VALUES ('s-3', 'proj-1', 'T', 2, 0, 1, 1, 'r', X'01')",
        ),
        (
            "negative run_count",
            "INSERT INTO scheduled_tasks (id, project_id, title, enabled, run_count, updated_at_ms, created_at_ms, client_request_id, body) VALUES ('s-4', 'proj-1', 'T', 1, -1, 1, 1, 'r', X'01')",
        ),
        (
            "invalid last_run_status",
            "INSERT INTO scheduled_tasks (id, project_id, title, enabled, run_count, last_run_status, updated_at_ms, created_at_ms, client_request_id, body) VALUES ('s-5', 'proj-1', 'T', 1, 0, 9, 1, 1, 'r', X'01')",
        ),
        (
            "empty body blob",
            "INSERT INTO scheduled_tasks (id, project_id, title, enabled, run_count, updated_at_ms, created_at_ms, client_request_id, body) VALUES ('s-6', 'proj-1', 'T', 1, 0, 1, 1, 'r', X'')",
        ),
    ] {
        assert_constraint_violation(&conn, case, sql);
    }
    drop(conn);

    shutdown(open_plain(&dir, ENV, clock()));
    let conn = db(&dir);
    assert_eq!(
        all_rows(&conn, "SELECT id, title FROM scheduled_tasks"),
        vec![vec![
            "sched-000001".to_owned().into(),
            "Daily standup".to_owned().into(),
        ]],
        "reopening preserves scheduled_tasks rows"
    );
}

#[tokio::test]
async fn upgrade_0016_to_0017_adds_project_settings_and_multirepo_tables() {
    let dir = TestDir::new("migration-0017-project-settings");
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 16).expect("migrate through 16");
        assert!(has_object(&conn, "table", "scheduled_tasks"));
        assert!(!has_object(&conn, "table", "project_settings"));
        assert!(!has_object(&conn, "table", "project_tracked_folders"));
    }

    let shipped_0017 = digest_hex(&[MIGRATION_SQLS[16].1.as_bytes()]);
    for pass in ["upgrade", "reopen"] {
        shutdown(open_plain(&dir, ENV, clock()));
        let conn = db(&dir);
        let newest: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("newest version");
        assert_eq!(newest, LATEST_SCHEMA_VERSION, "{pass}: newest version");
        assert_eq!(newest, 19, "{pass}: schema is at 19");
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(after.len(), 19, "{pass}: 1..=19 are applied once");
        assert_eq!(
            after[16],
            vec![17.into(), shipped_0017.clone().into()],
            "{pass}: 0017 records the shipped sql"
        );
        for table in [
            "scheduled_tasks",
            "project_settings",
            "project_tracked_folders",
        ] {
            assert!(has_object(&conn, "table", table), "{pass}: {table} exists");
        }
        assert!(
            has_object(
                &conn,
                "index",
                "project_tracked_folders_project_ordinal_idx"
            ),
            "{pass}: index exists"
        );
    }

    let conn = db(&dir);
    conn.execute_batch(
        "INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, favicon_path, archived, updated_at)
         VALUES ('proj-1', 'lucide', 'rocket', 'indigo', 'favicon.svg', 0, '2026-01-01T00:00:00Z');
         INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name)
         VALUES ('proj-1', 0, '/repos/frontend', 'frontend'),
                ('proj-1', 127, '/repos/backend', 'Backend');",
    )
    .expect("valid 0017 rows");

    for (case, sql) in [
        (
            "invalid icon_color",
            "INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, updated_at) VALUES ('p-color', 'lucide', 'rocket', 'neon', 'now')",
        ),
        (
            "invalid icon_kind",
            "INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, updated_at) VALUES ('p-kind', 'svg', 'rocket', 'blue', 'now')",
        ),
        (
            "partial icon columns",
            "INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, updated_at) VALUES ('p-partial', 'lucide', 'rocket', NULL, 'now')",
        ),
        (
            "archived not in (0, 1)",
            "INSERT INTO project_settings (project_id, archived, updated_at) VALUES ('p-arch', 2, 'now')",
        ),
        (
            "favicon_path with NUL",
            "INSERT INTO project_settings (project_id, favicon_path, updated_at) VALUES ('p-nul', 'a' || char(0) || 'b.svg', 'now')",
        ),
        (
            "ordinal >= 128",
            "INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name) VALUES ('proj-2', 128, '/repos/too-many', 'too-many')",
        ),
        (
            "negative ordinal",
            "INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name) VALUES ('proj-2', -1, '/repos/neg', 'neg')",
        ),
        (
            "duplicate (project_id, folder_path)",
            "INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name) VALUES ('proj-1', 1, '/repos/frontend', 'dup')",
        ),
        (
            "folder_path with NUL",
            "INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name) VALUES ('proj-2', 0, '/repos/' || char(0) || 'x', 'x')",
        ),
    ] {
        assert_constraint_violation(&conn, case, sql);
    }
    drop(conn);

    shutdown(open_plain(&dir, ENV, clock()));
    let conn = db(&dir);
    assert_eq!(
        all_rows(
            &conn,
            "SELECT project_id, icon_kind, icon_color FROM project_settings"
        ),
        vec![vec![
            "proj-1".to_owned().into(),
            "lucide".to_owned().into(),
            "indigo".to_owned().into(),
        ]],
        "reopening preserves project_settings"
    );
    assert_eq!(
        all_rows(&conn, "SELECT COUNT(*) FROM schema_migrations"),
        vec![vec![LATEST_SCHEMA_VERSION.into()]],
        "reopening does not reapply 0017..=0019"
    );
}
