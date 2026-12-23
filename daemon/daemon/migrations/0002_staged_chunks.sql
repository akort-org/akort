CREATE TABLE staged_chunks (
  batch_id TEXT NOT NULL,
  ordinal INTEGER NOT NULL,
  purpose INTEGER NOT NULL,
  chunk BLOB NOT NULL,
  PRIMARY KEY (batch_id, ordinal)
);

CREATE TABLE staged_batches (
  batch_id TEXT PRIMARY KEY,
  purpose INTEGER NOT NULL,
  digest TEXT NOT NULL,
  body BLOB NOT NULL,
  sealed_cursor INTEGER NOT NULL
);
