//! The marks of read and dismissed rows: bounded by the journal, and kept in device storage.

use std::sync::Arc;
use std::time::Duration;

use akort_client::ActivityFeed;
use gpui::{AppContext as _, Context};

use crate::session::{DesktopSession, Failure};

const WRITE_EVERY: Duration = Duration::from_secs(2);

/// The journal the marks were last pruned against, compared by identity.
#[derive(Debug, Clone, Default)]
struct PrunedFeed(Option<Arc<ActivityFeed>>);

impl PartialEq for PrunedFeed {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

impl Eq for PrunedFeed {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct MarksSync {
    pruned: PrunedFeed,
    /// The stored marks are part of `center.marks`; nothing is written before that.
    loaded: bool,
    loading: bool,
    changed: bool,
    write_scheduled: bool,
    load_failure_told: bool,
    write_failure_told: bool,
    refusal_told: bool,
}

impl DesktopSession {
    /// Takes the marks `restore_outbox` has already read, without touching storage.
    pub(in crate::session) fn take_restored_marks(&mut self, cx: &mut Context<Self>) {
        self.center.marks = Arc::new(self.store.activity_marks());
        self.tell_refused_marks(cx);
        self.prune_marks();
    }

    /// Runs with every applied snapshot; does nothing while the journal is the same.
    pub(in crate::session) fn follow_activity(&mut self, cx: &mut Context<Self>) {
        if self.snapshot.activity.loads == 0 {
            return;
        }
        self.prune_marks();
        if !self.center.exposure.marks.load_failure_told {
            self.load_marks(cx);
        }
    }

    /// Keeps only marks of rows in the journal, once it was loaded.
    fn prune_marks(&mut self) {
        let feed = &self.snapshot.activity;
        let center = &mut self.center;
        let sync = &mut center.exposure.marks;
        let is_pruned = sync.pruned.0.as_ref().is_some_and(|p| Arc::ptr_eq(p, feed));
        if feed.loads == 0 || is_pruned {
            return;
        }
        let mut ids = center.marks.read.iter().chain(&center.marks.dismissed);
        if ids.any(|id| !feed.rows.contains_key(id)) {
            let marks = Arc::make_mut(&mut center.marks);
            marks.read.retain(|id| feed.rows.contains_key(id));
            marks.dismissed.retain(|id| feed.rows.contains_key(id));
            sync.changed = true;
        }
        sync.pruned = PrunedFeed(Some(feed.clone()));
    }

    /// Adds the stored marks to those of this session; a failed read is tried again with the next write.
    fn load_marks(&mut self, cx: &mut Context<Self>) {
        let sync = &mut self.center.exposure.marks;
        if sync.loaded || sync.loading {
            return;
        }
        sync.loading = true;
        let loaded = cx.background_spawn(self.store.load_activity_marks());
        cx.spawn(async move |this, cx| {
            let outcome = loaded.await;
            this.update(cx, |session, cx| {
                session.center.exposure.marks.loading = false;
                match outcome {
                    Ok(()) => session.add_stored_marks(cx),
                    Err(error) => {
                        tracing::warn!(%error, "the read marks of events could not be loaded");
                        let told = &mut session.center.exposure.marks.load_failure_told;
                        if !std::mem::replace(told, true) {
                            let text = format!("Couldn't read which events you have seen: {error}");
                            session.report_failure(Failure::read(text), cx);
                        }
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn add_stored_marks(&mut self, cx: &mut Context<Self>) {
        let stored = self.store.activity_marks();
        let mut marks = (*self.center.marks).clone();
        marks.dismissed.extend(stored.dismissed);
        marks.read.extend(stored.read);
        marks.read.retain(|id| !marks.dismissed.contains(id));
        if marks != *self.center.marks {
            self.center.marks = Arc::new(marks);
        }
        let sync = &mut self.center.exposure.marks;
        sync.loaded = true;
        sync.pruned = PrunedFeed::default();
        self.tell_refused_marks(cx);
        self.prune_marks();
        if self.center.exposure.marks.changed {
            self.schedule_marks_write(cx);
        }
        cx.notify();
    }

    fn tell_refused_marks(&mut self, cx: &mut Context<Self>) {
        let Some(reason) = self.store.activity_marks_refused() else {
            return;
        };
        if !std::mem::replace(&mut self.center.exposure.marks.refusal_told, true) {
            let text =
                format!("The list of events you have seen was damaged and starts over: {reason}");
            self.report_failure(Failure::read(text), cx);
        }
    }

    pub(super) fn marks_changed(&mut self, cx: &mut Context<Self>) {
        self.center.exposure.marks.changed = true;
        self.schedule_marks_write(cx);
    }

    /// One write for all changes of the next two seconds.
    fn schedule_marks_write(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.center.exposure.marks.write_scheduled, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(WRITE_EVERY).await;
            this.update(cx, |session, cx| {
                session.center.exposure.marks.write_scheduled = false;
                session.write_marks(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Writes changed marks; before the stored ones are known, it reads those first.
    pub(super) fn write_marks(&mut self, cx: &mut Context<Self>) {
        let sync = &mut self.center.exposure.marks;
        if !sync.changed {
            return;
        }
        if !sync.loaded {
            self.load_marks(cx);
            return;
        }
        sync.changed = false;
        let saved = cx.background_spawn(self.store.save_activity_marks(&self.center.marks));
        cx.spawn(async move |this, cx| {
            let outcome = saved.await;
            this.update(cx, |session, cx| {
                let sync = &mut session.center.exposure.marks;
                match outcome {
                    Ok(()) => sync.write_failure_told = false,
                    Err(error) => {
                        tracing::warn!(%error, "the read marks of events were not saved");
                        sync.changed = true;
                        if !std::mem::replace(&mut sync.write_failure_told, true) {
                            let text = format!("Couldn't save which events you have seen: {error}");
                            session.report_failure(Failure::read(text), cx);
                        }
                    }
                }
            })
            .ok();
        })
        .detach();
    }
}
