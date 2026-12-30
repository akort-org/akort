use crate::store::StoreSnapshot;
use crate::store::bounded::{
    BoundedRow, SelectRows, admit_rows, install_rows, replace_subset_admitted, rid,
};
use crate::store::scoped_rows::ScopedRow;
use crate::v1;

impl StoreSnapshot {
    /// Admits a listed scoped page: counts malformed and foreign rows, then replaces the scope or merges.
    pub(in crate::store) fn install_scoped<T: ScopedRow>(
        &mut self,
        scope: Option<&str>,
        rows: Vec<T>,
        replace: bool,
    ) -> Vec<T> {
        let mut rows = admit_rows(rows, &mut self.rejected_malformed_events);
        if let Some(scope) = scope {
            let before = rows.len();
            rows.retain(|row| row.scope_id() == scope);
            self.rejected_malformed_events = self
                .rejected_malformed_events
                .saturating_add((before - rows.len()) as u64);
        }
        let map = T::select(self);
        match scope {
            Some(scope) if replace => {
                replace_subset_admitted(map, |row| row.scope_id() == scope, rows.clone());
            }
            _ => install_rows(map, rows.clone(), replace),
        }
        rows
    }

    pub fn pr_checks(&self, pr_id: &str) -> Vec<&v1::PrCheck> {
        let mut rows: Vec<_> = self
            .pr_checks
            .values()
            .filter(|c| c.pr_id == pr_id)
            .collect();
        rows.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        rows
    }

    pub fn pr_threads(&self, pr_id: &str) -> Vec<&v1::ReviewThread> {
        let mut rows: Vec<_> = self
            .pr_threads
            .values()
            .filter(|t| t.pr_id == pr_id)
            .collect();
        rows.sort_by(|a, b| rid(&a.r#ref).cmp(rid(&b.r#ref)));
        rows
    }

    pub fn pr_changes(&self, pr_id: &str) -> Vec<&v1::ChangedFile> {
        let mut rows: Vec<_> = self
            .pr_changes
            .values()
            .filter(|f| f.pr_id == pr_id)
            .collect();
        rows.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        rows
    }

    pub fn pr_hunks(&self, file_id: &str) -> Vec<&v1::Hunk> {
        let mut rows: Vec<_> = self
            .pr_hunks
            .values()
            .filter(|h| h.file_id == file_id)
            .collect();
        rows.sort_by(|a, b| {
            a.ordinal
                .cmp(&b.ordinal)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        rows
    }

    pub fn thread_markers(&self, thread_id: &str) -> Vec<&v1::Marker> {
        let mut rows: Vec<_> = self
            .markers
            .values()
            .filter(|m| m.thread_id == thread_id)
            .collect();
        rows.sort_by(|a, b| {
            a.ordinal
                .cmp(&b.ordinal)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        rows
    }

    /// Hydrates one listed Wave 4 collection, counting and skipping rows that fail admission.
    pub(in crate::store) fn hydrate<T: BoundedRow>(
        &mut self,
        select: SelectRows<T>,
        rows: Vec<T>,
        replace: bool,
    ) {
        let admitted = admit_rows(rows, &mut self.rejected_malformed_events);
        install_rows(select(self), admitted, replace);
    }
}
