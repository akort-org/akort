use super::bounded::{BoundedRow, RowMap, rid, rrev};
use super::limits::{
    MAX_MARKER_ROW_BYTES, MAX_MARKERS, MAX_PR_CHANGE_ROW_BYTES, MAX_PR_CHANGES,
    MAX_PR_CHECK_ROW_BYTES, MAX_PR_CHECKS, MAX_PR_HUNK_ROW_BYTES, MAX_PR_HUNKS,
    MAX_PR_THREAD_ROW_BYTES, MAX_PR_THREADS,
};
use super::row_bytes::{
    estimate_marker_row_bytes, estimate_pr_change_row_bytes, estimate_pr_check_row_bytes,
    estimate_pr_hunk_row_bytes, estimate_pr_thread_row_bytes,
};
use super::validate::{non_empty, require_text};
use super::{
    MAX_SCHEDULED_TASK_ROW_BYTES, MAX_SCHEDULED_TASKS, StoreSnapshot,
    estimate_scheduled_task_row_bytes,
};
use crate::{ClientError, v1};

/// Implements `BoundedRow` and `ScopedRow` for an id-keyed row listed under one parent (a PR, a file or a thread).
macro_rules! scoped_row {
    ($row:ty, $kind:literal, $field:ident, $scope:ident, $max_rows:ident, $max_bytes:ident, $estimate:ident, |$this:ident| $validate:block) => {
        impl BoundedRow for $row {
            type Key = String;
            const KIND: &'static str = $kind;
            const MAX_ROWS: usize = $max_rows;
            const MAX_ROW_BYTES: usize = $max_bytes;
            fn row_key(&self) -> Option<String> {
                non_empty(rid(&self.r#ref)).map(str::to_owned)
            }
            fn row_revision(&self) -> u64 {
                rrev(&self.r#ref)
            }
            fn row_bytes(&self) -> usize {
                $estimate(self)
            }
            fn validate_row(&self) -> Result<(), ClientError> {
                let $this = self;
                $validate
            }
        }

        impl ScopedRow for $row {
            fn scope_id(&self) -> &str {
                &self.$scope
            }
            fn select(view: &mut StoreSnapshot) -> &mut RowMap<Self> {
                &mut view.$field
            }
        }
    };
}

/// A bounded row listed under one parent id, so a scoped read replaces only that parent's rows.
pub(super) trait ScopedRow: BoundedRow<Key = String> {
    fn scope_id(&self) -> &str;
    fn select(view: &mut StoreSnapshot) -> &mut RowMap<Self>;
}

scoped_row!(
    v1::PrCheck,
    "pr_check",
    pr_checks,
    pr_id,
    MAX_PR_CHECKS,
    MAX_PR_CHECK_ROW_BYTES,
    estimate_pr_check_row_bytes,
    |check| {
        require_text("pr_id", &check.pr_id)?;
        require_text("name", &check.name)?;
        akort_proto::optional_enum::<v1::CheckStatus>("status", check.status)?;
        Ok(())
    }
);
scoped_row!(
    v1::ReviewThread,
    "review_thread",
    pr_threads,
    pr_id,
    MAX_PR_THREADS,
    MAX_PR_THREAD_ROW_BYTES,
    estimate_pr_thread_row_bytes,
    |thread| { require_text("pr_id", &thread.pr_id) }
);
scoped_row!(
    v1::ChangedFile,
    "pr_change",
    pr_changes,
    pr_id,
    MAX_PR_CHANGES,
    MAX_PR_CHANGE_ROW_BYTES,
    estimate_pr_change_row_bytes,
    |file| {
        require_text("pr_id", &file.pr_id)?;
        require_text("path", &file.path)?;
        akort_proto::optional_enum::<v1::FileChangeKind>("change", file.change)?;
        Ok(())
    }
);
scoped_row!(
    v1::Hunk,
    "pr_hunk",
    pr_hunks,
    file_id,
    MAX_PR_HUNKS,
    MAX_PR_HUNK_ROW_BYTES,
    estimate_pr_hunk_row_bytes,
    |hunk| { require_text("file_id", &hunk.file_id) }
);
scoped_row!(
    v1::Marker,
    "marker",
    markers,
    thread_id,
    MAX_MARKERS,
    MAX_MARKER_ROW_BYTES,
    estimate_marker_row_bytes,
    |marker| {
        require_text("thread_id", &marker.thread_id)?;
        require_text("label", &marker.label)
    }
);

impl BoundedRow for v1::ScheduledTask {
    type Key = String;
    const KIND: &'static str = "scheduled_task";
    const MAX_ROWS: usize = MAX_SCHEDULED_TASKS;
    const MAX_ROW_BYTES: usize = MAX_SCHEDULED_TASK_ROW_BYTES;
    fn row_key(&self) -> Option<String> {
        non_empty(&self.id).map(str::to_owned)
    }
    fn row_revision(&self) -> u64 {
        self.revision
    }
    fn row_bytes(&self) -> usize {
        estimate_scheduled_task_row_bytes(self)
    }
    fn validate_row(&self) -> Result<(), ClientError> {
        require_text("id", &self.id)?;
        require_text("title", &self.title)?;
        require_text("prompt", &self.prompt)?;
        let trigger = self.trigger.as_ref().ok_or_else(|| {
            ClientError::InvalidArgument("scheduled_task trigger is required".into())
        })?;
        let kind = trigger.kind.as_ref().ok_or_else(|| {
            ClientError::InvalidArgument("scheduled_task trigger.kind is required".into())
        })?;
        if let v1::scheduled_task_trigger::Kind::FixedTime(ft) = kind
            && ft.weekdays.len() > akort_proto::MAX_SCHEDULE_WEEKDAYS
        {
            return Err(ClientError::InvalidArgument(format!(
                "fixed_time trigger has {} weekdays; maximum is {}",
                ft.weekdays.len(),
                akort_proto::MAX_SCHEDULE_WEEKDAYS
            )));
        }
        akort_proto::require_enum::<v1::ScheduledTaskRunStatus>(
            "scheduled_task.last_run_status",
            self.last_run_status,
        )?;
        crate::command::validate_scheduled_task_trigger(Some(trigger))
    }
}

impl ScopedRow for v1::ScheduledTask {
    fn scope_id(&self) -> &str {
        &self.project_id
    }
    fn select(view: &mut StoreSnapshot) -> &mut RowMap<Self> {
        &mut view.scheduled_tasks
    }
}
