-- Transcript rows leave `entities` for their own table; `src/transcript/backfill.rs` moves them in this same transaction.
CREATE TABLE transcript_items (
  id             TEXT PRIMARY KEY NOT NULL,
  thread_id      TEXT NOT NULL,
  ordinal        INTEGER NOT NULL,
  turn_id        TEXT NOT NULL DEFAULT '',
  marker_id      TEXT NOT NULL DEFAULT '',
  import_scope   TEXT NOT NULL DEFAULT '', -- the raw imported author a row verifies
  body           BLOB NOT NULL,
  updated_cursor INTEGER NOT NULL
);
CREATE INDEX transcript_thread ON transcript_items (thread_id, ordinal, id);
CREATE INDEX transcript_turn ON transcript_items (thread_id, turn_id, ordinal, id);
CREATE INDEX transcript_scope ON transcript_items (thread_id, import_scope);
CREATE INDEX transcript_marker ON transcript_items (thread_id, ordinal, id) WHERE marker_id <> '';
CREATE INDEX transcript_marker_id ON transcript_items (thread_id, marker_id) WHERE marker_id <> '';

-- Every id a transcript row references, by the lookup it serves ('artifact' or 'staged').
CREATE TABLE transcript_refs (
  ref_kind TEXT NOT NULL,
  ref_id   TEXT NOT NULL,
  item_id  TEXT NOT NULL,
  PRIMARY KEY (ref_kind, ref_id, item_id)
) WITHOUT ROWID;
CREATE INDEX transcript_refs_item ON transcript_refs (item_id);

-- NULL on events older than this migration; `event_log_usage.legacy_committed_at_ms` stands in for them.
ALTER TABLE event_log ADD COLUMN committed_at_ms INTEGER;

CREATE TABLE event_log_usage (
  singleton              INTEGER PRIMARY KEY CHECK (singleton = 1),
  logged_bytes           INTEGER NOT NULL CHECK (logged_bytes >= 0),
  legacy_committed_at_ms INTEGER NOT NULL
);

-- The highest event cursor ever pruned; no row means nothing was pruned.
CREATE TABLE event_log_floor (
  environment_id TEXT NOT NULL,
  stream_epoch   TEXT NOT NULL,
  pruned_through INTEGER NOT NULL,
  PRIMARY KEY (environment_id, stream_epoch)
);
