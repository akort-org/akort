-- 0008 admitted only `/...` roots; the CHECK below mirrors `akort_proto::is_repo_root_path`.
CREATE TABLE project_repo_bindings_v21 (
  project_id TEXT PRIMARY KEY,
  repo_root  TEXT NOT NULL CHECK (
    length(CAST(repo_root AS BLOB)) BETWEEN 1 AND 4096
    AND instr(CAST(repo_root AS BLOB), x'00') = 0
    AND (
      (substr(repo_root, 1, 1) = '/' AND substr(repo_root, 1, 4) NOT IN ('//?/', '//./'))
      OR (length(repo_root) >= 3
        AND substr(repo_root, 1, 1) GLOB '[A-Za-z]'
        AND substr(repo_root, 2, 1) = ':'
        AND substr(repo_root, 3, 1) IN ('/', '\'))
    )
  ),
  updated_at TEXT NOT NULL
);
INSERT INTO project_repo_bindings_v21 (project_id, repo_root, updated_at)
  SELECT project_id, repo_root, updated_at FROM project_repo_bindings;
DROP TABLE project_repo_bindings;
ALTER TABLE project_repo_bindings_v21 RENAME TO project_repo_bindings;
