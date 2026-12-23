-- Edges absent from this table unlock on 'verified'.
CREATE TABLE IF NOT EXISTS plan_edge_policies (
    edge_id TEXT PRIMARY KEY NOT NULL CHECK (edge_id != ''),
    unlock_on TEXT NOT NULL CHECK (unlock_on IN ('verified', 'code_ready'))
);

CREATE TABLE IF NOT EXISTS node_pipelining (
    node_id TEXT PRIMARY KEY NOT NULL CHECK (node_id != ''),
    code_ready INTEGER NOT NULL CHECK (code_ready IN (0, 1)),
    code_ready_sha TEXT NOT NULL CHECK (length(code_ready_sha) IN (40, 64)),
    code_ready_branch TEXT CHECK (code_ready_branch IS NULL OR code_ready_branch != ''),
    final_sha TEXT CHECK (final_sha IS NULL OR length(final_sha) IN (40, 64))
);

-- One row per code_ready edge whose dependent has launched: what N owes to P.
CREATE TABLE IF NOT EXISTS node_upstreams (
    dependent_id TEXT NOT NULL CHECK (dependent_id != ''),
    prerequisite_id TEXT NOT NULL CHECK (prerequisite_id != ''),
    disposition TEXT NOT NULL CHECK (disposition IN ('after_done', 'speculative')),
    base_sha TEXT CHECK (base_sha IS NULL OR length(base_sha) IN (40, 64)),
    consumed_contracts TEXT,
    final_sha TEXT CHECK (final_sha IS NULL OR length(final_sha) IN (40, 64)),
    proven_upstream_sha TEXT,
    proven_tip TEXT,
    bump_json TEXT,
    state TEXT CHECK (state IS NULL OR state IN ('none', 'clean', 'needs_reconcile', 'reconciled')),
    reconciled_sha TEXT,
    needs_json TEXT,
    PRIMARY KEY (dependent_id, prerequisite_id),
    CHECK ((disposition = 'speculative') = (base_sha IS NOT NULL)),
    CHECK ((disposition = 'speculative') = (consumed_contracts IS NOT NULL)),
    CHECK ((disposition = 'speculative') = (state IS NOT NULL)),
    CHECK (disposition = 'speculative'
           OR (final_sha IS NULL AND proven_tip IS NULL AND bump_json IS NULL)),
    CHECK ((proven_upstream_sha IS NULL) = (proven_tip IS NULL)),
    CHECK ((state IS 'reconciled') = (reconciled_sha IS NOT NULL)),
    CHECK ((state IS 'needs_reconcile') = (needs_json IS NOT NULL)),
    CHECK (state IS NOT 'clean' OR final_sha IS base_sha),
    CHECK (state IS NOT 'reconciled' OR final_sha IS NOT NULL)
);

CREATE INDEX IF NOT EXISTS node_upstreams_prerequisite_idx
    ON node_upstreams (prerequisite_id);

-- The lane's verification baseline with the settled upstream changes merged in (7.5).
CREATE TABLE IF NOT EXISTS node_reconcile_baselines (
    node_id TEXT PRIMARY KEY NOT NULL CHECK (node_id != ''),
    baseline_sha TEXT NOT NULL CHECK (length(baseline_sha) IN (40, 64)),
    conflicts_json TEXT NOT NULL
);

-- A worktree move that git may or may not have performed; closed by the settle transaction.
CREATE TABLE IF NOT EXISTS node_reconcile_moves (
    node_id TEXT PRIMARY KEY NOT NULL CHECK (node_id != ''),
    repo_root TEXT NOT NULL CHECK (repo_root != ''),
    worktree_path TEXT NOT NULL CHECK (worktree_path != ''),
    branch TEXT NOT NULL CHECK (branch != ''),
    old_tip TEXT NOT NULL CHECK (length(old_tip) IN (40, 64)),
    new_tip TEXT NOT NULL CHECK (length(new_tip) IN (40, 64)),
    plan_json TEXT NOT NULL,
    CHECK (old_tip != new_tip)
);
