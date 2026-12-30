use akort_daemon_authz::authz::{self, ReadScope};
use akort_proto::v1;
use tonic::Status;

use super::{Actor, AkortDaemon};

fn pr_change_kind(kind: &str) -> Option<v1::FileChangeKind> {
    match kind {
        "added" => Some(v1::FileChangeKind::Added),
        "modified" => Some(v1::FileChangeKind::Modified),
        "deleted" => Some(v1::FileChangeKind::Deleted),
        "renamed" => Some(v1::FileChangeKind::Renamed),
        _ => None,
    }
}

fn sql_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

fn sql_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

impl AkortDaemon {
    /// `ListChanges` from the `pr_changes` projection, filtered to PRs the caller may see.
    pub async fn read_pr_changes(
        &self,
        actor: &Actor,
        request: v1::ListChangesRequest,
    ) -> Result<v1::ListChangesResponse, Status> {
        let cut = self.cut();
        let at = cut.cursor();
        let scope = ReadScope::PullRequests {
            pr_id: (!request.pr_id.is_empty()).then(|| request.pr_id.clone()),
        };
        let actor_for_read = actor.clone();
        let (rows, page) = self
            .read_state_and_sql_authorized(actor, scope, move |state, sql| {
                let viewer = akort_daemon_authz::authz::Viewer::resolve(sql, &actor_for_read);
                let mut stmt = sql.prepare(
                    "SELECT file_id, pr_id, path, old_path, change_kind, additions, deletions, hunk_count, revision
                     FROM pr_changes WHERE (?1 = '' OR pr_id = ?1) ORDER BY pr_id, path, file_id",
                )?;
                let files = stmt
                    .query_map(rusqlite::params![request.pr_id], |row| {
                        Ok(v1::ChangedFile {
                            r#ref: Some(v1::Ref {
                                kind: "pr_changes".to_owned(),
                                id: row.get(0)?,
                                revision: sql_u64(row.get(8)?),
                                environment_id: cut.env.clone(),
                            }),
                            pr_id: row.get(1)?,
                            path: row.get(2)?,
                            old_path: row.get(3)?,
                            change: pr_change_kind(&row.get::<_, String>(4)?).map(|k| k as i32),
                            additions: sql_u64(row.get(5)?),
                            deletions: sql_u64(row.get(6)?),
                            hunk_count: sql_u64(row.get(7)?),
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut visible: Vec<(String, &v1::ChangedFile)> = files
                    .iter()
                    .filter(|file| authz::agent_can_see_pr_id(state, &viewer, &file.pr_id))
                    .map(|file| {
                        let id = file.r#ref.as_ref().map_or("", |r| r.id.as_str());
                        (format!("{}\0{}\0{id}", file.pr_id, file.path), file)
                    })
                    .collect();
                visible.sort_by(|a, b| a.0.cmp(&b.0));
                let scope = format!("changes:{}", request.pr_id);
                Ok(crate::paging::page(&cut, request.window.as_ref(), &scope, visible))
            })
            .await??;
        Ok(v1::ListChangesResponse {
            rows,
            page: Some(page),
            at: Some(at),
        })
    }

    /// `ListHunks` from the `pr_hunks` projection, filtered to PRs the caller may see.
    pub async fn read_pr_hunks(
        &self,
        actor: &Actor,
        request: v1::ListHunksRequest,
    ) -> Result<v1::ListHunksResponse, Status> {
        let cut = self.cut();
        let at = cut.cursor();
        let actor_for_read = actor.clone();
        let scope = ReadScope::PullRequests { pr_id: None };
        let (rows, page) = self
            .read_state_and_sql_authorized(actor, scope, move |state, sql| {
                let viewer = akort_daemon_authz::authz::Viewer::resolve(sql, &actor_for_read);
                let mut stmt = sql.prepare(
                    "SELECT hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines,
                            body_ref_kind, body_ref_id, revision
                     FROM pr_hunks WHERE (?1 = '' OR file_id = ?1) ORDER BY file_id, ordinal, hunk_id",
                )?;
                let hunks = stmt
                    .query_map(rusqlite::params![request.file_id], |row| {
                        let pr_id: String = row.get(2)?;
                        let body_ref_kind: String = row.get(8)?;
                        let body_ref_id: String = row.get(9)?;
                        let hunk = v1::Hunk {
                            r#ref: Some(v1::Ref {
                                kind: "pr_hunks".to_owned(),
                                id: row.get(0)?,
                                revision: sql_u64(row.get(10)?),
                                environment_id: cut.env.clone(),
                            }),
                            file_id: row.get(1)?,
                            ordinal: sql_u64(row.get(3)?),
                            old_start: sql_u32(row.get(4)?),
                            old_lines: sql_u32(row.get(5)?),
                            new_start: sql_u32(row.get(6)?),
                            new_lines: sql_u32(row.get(7)?),
                            body_ref: (!body_ref_id.is_empty()).then(|| v1::Ref {
                                kind: body_ref_kind,
                                id: body_ref_id,
                                revision: 0,
                                environment_id: cut.env.clone(),
                            }),
                        };
                        Ok((pr_id, hunk))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut visible: Vec<(String, &v1::Hunk)> = hunks
                    .iter()
                    .filter(|(pr_id, _)| authz::agent_can_see_pr_id(state, &viewer, pr_id))
                    .map(|(_, hunk)| {
                        let id = hunk.r#ref.as_ref().map_or("", |r| r.id.as_str());
                        (format!("{}\0{:020}\0{id}", hunk.file_id, hunk.ordinal), hunk)
                    })
                    .collect();
                visible.sort_by(|a, b| a.0.cmp(&b.0));
                let scope = format!("hunks:{}", request.file_id);
                Ok(crate::paging::page(&cut, request.window.as_ref(), &scope, visible))
            })
            .await??;
        Ok(v1::ListHunksResponse {
            rows,
            page: Some(page),
            at: Some(at),
        })
    }
}
