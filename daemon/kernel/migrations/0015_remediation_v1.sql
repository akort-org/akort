-- Remediation v1: push token registry, PR change/hunk projections, transcript attachments, account source label.
CREATE TABLE push_tokens (
    device_id TEXT NOT NULL PRIMARY KEY
        CHECK (typeof(device_id) = 'text' AND length(CAST(device_id AS BLOB)) BETWEEN 1 AND 256),
    platform TEXT NOT NULL CHECK (platform IN ('ios', 'android')),
    token_ciphertext_or_opaque TEXT NOT NULL
        CHECK (typeof(token_ciphertext_or_opaque) = 'text' AND length(CAST(token_ciphertext_or_opaque AS BLOB)) BETWEEN 1 AND 4096),
    endpoint TEXT NOT NULL DEFAULT ''
        CHECK (typeof(endpoint) = 'text' AND length(CAST(endpoint AS BLOB)) <= 2048),
    topic TEXT NOT NULL DEFAULT ''
        CHECK (typeof(topic) = 'text' AND length(CAST(topic AS BLOB)) <= 512),
    updated_at INTEGER NOT NULL CHECK (typeof(updated_at) = 'integer' AND updated_at >= 0),
    owner_principal TEXT NOT NULL
        CHECK (typeof(owner_principal) = 'text' AND length(CAST(owner_principal AS BLOB)) BETWEEN 1 AND 256)
);
CREATE INDEX push_tokens_owner_idx ON push_tokens (owner_principal, updated_at);

-- Projection for PrService.ListChanges -> v1::ChangedFile.
CREATE TABLE pr_changes (
    file_id TEXT NOT NULL PRIMARY KEY
        CHECK (typeof(file_id) = 'text' AND length(CAST(file_id AS BLOB)) BETWEEN 1 AND 256),
    pr_id TEXT NOT NULL
        CHECK (typeof(pr_id) = 'text' AND length(CAST(pr_id AS BLOB)) BETWEEN 1 AND 256),
    path TEXT NOT NULL
        CHECK (typeof(path) = 'text' AND length(CAST(path AS BLOB)) BETWEEN 1 AND 4096),
    old_path TEXT
        CHECK (old_path IS NULL OR (typeof(old_path) = 'text' AND length(CAST(old_path AS BLOB)) BETWEEN 1 AND 4096)),
    change_kind TEXT NOT NULL CHECK (change_kind IN ('added', 'modified', 'deleted', 'renamed')),
    additions INTEGER NOT NULL DEFAULT 0 CHECK (typeof(additions) = 'integer' AND additions >= 0),
    deletions INTEGER NOT NULL DEFAULT 0 CHECK (typeof(deletions) = 'integer' AND deletions >= 0),
    hunk_count INTEGER NOT NULL DEFAULT 0 CHECK (typeof(hunk_count) = 'integer' AND hunk_count >= 0),
    revision INTEGER NOT NULL DEFAULT 1 CHECK (typeof(revision) = 'integer' AND revision >= 1),
    updated_at_ms INTEGER NOT NULL CHECK (typeof(updated_at_ms) = 'integer' AND updated_at_ms >= 0),
    UNIQUE (file_id, pr_id)
);
CREATE INDEX pr_changes_pr_path_idx ON pr_changes (pr_id, path, file_id);

-- Projection for PrService.ListHunks -> v1::Hunk.
CREATE TABLE pr_hunks (
    hunk_id TEXT NOT NULL PRIMARY KEY
        CHECK (typeof(hunk_id) = 'text' AND length(CAST(hunk_id AS BLOB)) BETWEEN 1 AND 256),
    file_id TEXT NOT NULL
        CHECK (typeof(file_id) = 'text' AND length(CAST(file_id AS BLOB)) BETWEEN 1 AND 256),
    pr_id TEXT NOT NULL
        CHECK (typeof(pr_id) = 'text' AND length(CAST(pr_id AS BLOB)) BETWEEN 1 AND 256),
    ordinal INTEGER NOT NULL CHECK (typeof(ordinal) = 'integer' AND ordinal >= 0),
    old_start INTEGER NOT NULL CHECK (typeof(old_start) = 'integer' AND old_start >= 0),
    old_lines INTEGER NOT NULL CHECK (typeof(old_lines) = 'integer' AND old_lines >= 0),
    new_start INTEGER NOT NULL CHECK (typeof(new_start) = 'integer' AND new_start >= 0),
    new_lines INTEGER NOT NULL CHECK (typeof(new_lines) = 'integer' AND new_lines >= 0),
    body_ref_kind TEXT NOT NULL DEFAULT ''
        CHECK (typeof(body_ref_kind) = 'text' AND length(CAST(body_ref_kind AS BLOB)) <= 128),
    body_ref_id TEXT NOT NULL DEFAULT ''
        CHECK (typeof(body_ref_id) = 'text' AND length(CAST(body_ref_id AS BLOB)) <= 256),
    revision INTEGER NOT NULL DEFAULT 1 CHECK (typeof(revision) = 'integer' AND revision >= 1),
    updated_at_ms INTEGER NOT NULL CHECK (typeof(updated_at_ms) = 'integer' AND updated_at_ms >= 0),
    FOREIGN KEY (file_id, pr_id) REFERENCES pr_changes(file_id, pr_id) ON DELETE CASCADE,
    CONSTRAINT pr_hunks_body_ref_pair CHECK ((body_ref_kind = '') = (body_ref_id = ''))
);
CREATE UNIQUE INDEX pr_hunks_file_ordinal_idx ON pr_hunks (file_id, ordinal);
CREATE INDEX pr_hunks_pr_idx ON pr_hunks (pr_id, file_id, ordinal);

CREATE TABLE transcript_attachments (
    item_id TEXT NOT NULL
        CHECK (typeof(item_id) = 'text' AND length(CAST(item_id AS BLOB)) BETWEEN 1 AND 256),
    ordinal INTEGER NOT NULL CHECK (typeof(ordinal) = 'integer' AND ordinal >= 0),
    artifact_id TEXT NOT NULL
        CHECK (typeof(artifact_id) = 'text' AND length(CAST(artifact_id AS BLOB)) BETWEEN 1 AND 256),
    media_type TEXT NOT NULL
        CHECK (typeof(media_type) = 'text' AND length(CAST(media_type AS BLOB)) BETWEEN 1 AND 256),
    filename TEXT NOT NULL DEFAULT ''
        CHECK (typeof(filename) = 'text' AND length(CAST(filename AS BLOB)) <= 512),
    size_bytes INTEGER NOT NULL CHECK (typeof(size_bytes) = 'integer' AND size_bytes >= 0),
    sha256 TEXT NOT NULL
        CHECK (typeof(sha256) = 'text' AND length(CAST(sha256 AS BLOB)) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
    created_at_ms INTEGER NOT NULL CHECK (typeof(created_at_ms) = 'integer' AND created_at_ms >= 0),
    PRIMARY KEY (item_id, ordinal)
);
CREATE INDEX transcript_attachments_artifact_idx ON transcript_attachments (artifact_id);

ALTER TABLE account_sources ADD COLUMN label TEXT NOT NULL DEFAULT ''
    CHECK (typeof(label) = 'text' AND length(CAST(label AS BLOB)) <= 256);
