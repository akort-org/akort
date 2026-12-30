use super::support::{ENV, all_rows, db, fresh_db, has_object};
use super::wave4_schema::assert_constraint_violation;
use crate::common::*;

#[tokio::test]
async fn push_token_pr_attachment_and_label_constraints() {
    let (dir, conn) = fresh_db("push-pr-attachment-constraints");
    for index in [
        "push_tokens_owner_idx",
        "pr_changes_pr_path_idx",
        "pr_hunks_file_ordinal_idx",
        "pr_hunks_pr_idx",
        "transcript_attachments_artifact_idx",
    ] {
        assert!(has_object(&conn, "index", index), "{index} exists");
    }
    conn.execute_batch(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, base_url, secret_ref, generation, created_at_ms,
           updated_at_ms)
         VALUES ('acct-label', 'claude', 'org-label', 'custom', 1, 1, 'none',
                 'https://gw.test/v1', 'vault:old', 2, 1, 1)",
    )
    .expect("account source");
    assert_eq!(
        all_rows(&conn, "SELECT account_id, label FROM account_sources"),
        vec![vec!["acct-label".to_owned().into(), "".to_owned().into()]],
        "an account starts with an empty label"
    );

    conn.execute_batch(
        "UPDATE account_sources SET label = 'Work account' WHERE account_id = 'acct-label'",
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
            "UPDATE account_sources SET label = printf('%0257d', 0) WHERE account_id = 'acct-label'",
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
}

#[tokio::test]
async fn project_settings_and_tracked_folder_constraints() {
    let (dir, conn) = fresh_db("project-settings-constraints");
    assert!(has_object(
        &conn,
        "index",
        "project_tracked_folders_project_ordinal_idx"
    ));
    conn.execute_batch(
        "INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, favicon_path, archived, updated_at)
         VALUES ('proj-1', 'lucide', 'rocket', 'indigo', 'favicon.svg', 0, '2026-01-01T00:00:00Z');
         INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name)
         VALUES ('proj-1', 0, '/repos/frontend', 'frontend'),
                ('proj-1', 127, '/repos/backend', 'Backend');",
    )
    .expect("valid rows");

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
}
