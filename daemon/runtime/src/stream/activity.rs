//! `ActivityService`: the host's activity journal as one response, read at one commit.

use akort_daemon_authz::authz::{ReadScope, UnknownBridge};
use akort_proto::v1;
use akort_proto::{MAX_ACTIVITY_ROW_BYTES, MAX_ACTIVITY_ROWS};
use akort_rpc::v1::activity_service_server::ActivityService;
use tonic::{Request, Response, Status};

use super::audience::row_visible_to;
use super::target_matches;
use crate::daemon::{Actor, AkortDaemon};
use crate::event_scope::{activity_floor, activity_scope};
use crate::mesh::policy::Rpc;
use crate::paging::MAX_PAGE_BYTES;
use crate::server::AkortService;
use crate::state::Entity;
use crate::storage::log_bounds;

#[cfg(test)]
mod tests;

const _: () = assert!(MAX_ACTIVITY_ROWS * (MAX_ACTIVITY_ROW_BYTES + 3) + 1024 <= MAX_PAGE_BYTES);

/// Every row `actor` may see within `target`, with the head and the eviction floor of the same commit.
async fn journal(
    daemon: &AkortDaemon,
    actor: &Actor,
    target: Option<v1::Target>,
) -> Result<v1::ActivityJournal, Status> {
    let mut cut = daemon.cut();
    let window = v1::Window {
        target,
        ..Default::default()
    };
    daemon
        .read_pinned(
            actor,
            ReadScope::HostAdmin,
            UnknownBridge::Unauthenticated,
            move |state, viewer, sql| {
                cut.head = log_bounds(sql, &cut.env, &cut.epoch)?.head;
                // Only an authorized caller may learn whether this host serves the target.
                cut.check_window(Some(&window))?;
                let target = window.target.unwrap_or_default();
                let evicted_through = activity_floor(sql)?;
                let rows = state
                    .tables
                    .activity
                    .values()
                    .filter(|row| {
                        let scope = activity_scope(row);
                        target_matches(&scope, &target)
                            && row_visible_to(viewer.actor, &row.key(), &scope)
                    })
                    .cloned()
                    .collect();
                Ok(v1::ActivityJournal {
                    rows,
                    at: Some(cut.cursor()),
                    evicted_through,
                })
            },
            |journal, _| Ok(journal),
        )
        .await
}

#[tonic::async_trait]
impl ActivityService for AkortService {
    async fn get_activity(
        &self,
        request: Request<v1::GetActivityRequest>,
    ) -> Result<Response<v1::ActivityJournal>, Status> {
        let (actor, _) = self.authorize(&request, Rpc::ExistingRead).await?;
        let target = request.into_inner().target;
        Ok(Response::new(journal(&self.daemon, &actor, target).await?))
    }
}
