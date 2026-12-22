use crate::client::{Rpc, list_scheduled_tasks_request};
use crate::command::Command;
use crate::store::listing::list_all_pages;
use crate::store::load::{ScopedRows, scope_of};
use crate::store::scheduled::ScheduledTasksFilter;
use crate::store::{AkortStore, PagedList};
use crate::v1;

impl AkortStore {
    pub fn upsert_scheduled_task(&self, req: v1::UpsertScheduledTaskRequest) -> Rpc<v1::Receipt> {
        let existing_rev = req
            .scheduled_task_id
            .as_deref()
            .and_then(|id| self.snapshot().scheduled_tasks.get(id).map(|t| t.revision))
            .unwrap_or(0);
        let mut target = self.target();
        if target.project_id.is_none() {
            target.project_id = req.project_id.clone();
        }
        if target.entity_id.is_none() {
            target.entity_id = req.scheduled_task_id.clone();
        }
        let fallback_meta = self.meta(target, existing_rev);
        self.submit_built(Command::upsert_scheduled_task(req, fallback_meta))
    }

    pub fn list_scheduled_tasks(
        &self,
        req: v1::ListScheduledTasksRequest,
    ) -> Rpc<v1::ListScheduledTasksResponse> {
        self.inner.client.list_scheduled_tasks(req)
    }

    pub fn refresh_scheduled_tasks(
        &self,
        project_id: Option<&str>,
    ) -> Rpc<PagedList<v1::ScheduledTask>> {
        let inner = self.inner.clone();
        let window = self.list_window();
        let scope = scope_of(project_id);
        let project_filter = scope.clone();
        Box::pin(async move {
            let (generation, start_epoch) = {
                let mut state = inner.state.lock();
                (
                    state.begin_refresh(),
                    state.table.epoch().map(str::to_owned),
                )
            };
            let client = inner.client.clone();
            let (listed, first_at) = list_all_pages(
                None,
                |token, size| {
                    client.list_scheduled_tasks(list_scheduled_tasks_request(
                        window(token, size),
                        project_filter.clone(),
                        None,
                        None,
                    ))
                },
                |r: v1::ListScheduledTasksResponse| (r.rows, r.page, r.at),
            )
            .await?;
            let mut state = inner.state.lock();
            let filter = ScheduledTasksFilter {
                project_id: scope.as_deref(),
                prefix: None,
                scheduled_task_id: None,
            };
            state.install_scheduled_tasks_listing(
                "scheduled_tasks",
                Some(filter),
                scope.is_none(),
                generation,
                start_epoch.as_deref(),
                first_at.as_ref(),
                ScopedRows::new(
                    PagedList {
                        rows: listed.rows.clone(),
                        complete: listed.complete,
                        next_page_token: listed.next_page_token.clone(),
                    },
                    scope.clone(),
                ),
            );
            inner.publish(&mut state);
            Ok(listed)
        })
    }

    pub fn delete_scheduled_task(&self, scheduled_task_id: impl Into<String>) -> Rpc<v1::Receipt> {
        let id = scheduled_task_id.into();
        let revision = self
            .snapshot()
            .scheduled_tasks
            .get(&id)
            .map_or(0, |t| t.revision);
        let target = v1::Target {
            entity_id: Some(id.clone()),
            ..self.target()
        };
        self.submit_built(Command::delete_scheduled_task(
            self.meta(target, revision),
            id,
        ))
    }

    pub fn run_scheduled_task_now(&self, scheduled_task_id: impl Into<String>) -> Rpc<v1::Receipt> {
        let id = scheduled_task_id.into();
        let revision = self
            .snapshot()
            .scheduled_tasks
            .get(&id)
            .map_or(0, |t| t.revision);
        let target = v1::Target {
            entity_id: Some(id.clone()),
            ..self.target()
        };
        self.submit_built(Command::run_scheduled_task_now(
            self.meta(target, revision),
            id,
        ))
    }
}
