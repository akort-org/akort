-- How `body` is stored: 0 raw, 1 one zstd frame; `src/storage/codec.rs` is its only reader and writer.
ALTER TABLE transcript_items ADD COLUMN codec INTEGER NOT NULL DEFAULT 0;
ALTER TABLE event_log ADD COLUMN codec INTEGER NOT NULL DEFAULT 0;
ALTER TABLE state_snapshots ADD COLUMN codec INTEGER NOT NULL DEFAULT 0;
