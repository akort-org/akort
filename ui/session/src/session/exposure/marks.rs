//! The marks of read and dismissed rows: bounded by the journal, and kept in device storage.

use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_client::{ActivityFeed, AkortStore};
use gpui::{AppContext as _, Context, Task};

use crate::session::{DesktopSession, Failure, SessionEvent};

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

/// The store the marks belong to: one connection to one environment.
#[derive(Clone, Default)]
struct MarksOwner(Option<AkortStore>);

impl MarksOwner {
    fn is(&self, store: &AkortStore) -> bool {
        self.0.as_ref().is_some_and(|own| is_same_store(own, store))
    }
}

impl std::fmt::Debug for MarksOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scope = self.0.as_ref().map(AkortStore::scope);
        f.debug_tuple("MarksOwner").field(&scope).finish()
    }
}

impl PartialEq for MarksOwner {
    fn eq(&self, other: &Self) -> bool {
        match &other.0 {
            Some(store) => self.is(store),
            None => self.0.is_none(),
        }
    }
}

impl Eq for MarksOwner {}

/// Clones of a store share one scope, and the stores compared here are all alive.
fn is_same_store(a: &AkortStore, b: &AkortStore) -> bool {
    std::ptr::eq(a.scope(), b.scope())
}

/// What storage is doing with the marks; one call runs at a time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum StoragePhase {
    /// The stored marks are not part of `center.marks` yet, so nothing may be written.
    #[default]
    Unread,
    Reading,
    Idle,
    Writing,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct MarksSync {
    owner: MarksOwner,
    pruned: PrunedFeed,
    phase: StoragePhase,
    changed: bool,
    write_scheduled: bool,
    last_write_at: Option<Instant>,
    /// A write came due during a call and starts when that one ends.
    write_next: bool,
    read_failure_told: bool,
    write_failure_told: bool,
    refusal_told: bool,
}

impl DesktopSession {
    /// Takes the marks the session's store already holds, without touching storage; does nothing for the same store.
    pub(in crate::session) fn take_restored_marks(&mut self, cx: &mut Context<Self>) {
        if self.center.exposure.marks.owner.is(&self.store) {
            return;
        }
        self.center.exposure.marks = MarksSync {
            owner: MarksOwner(Some(self.store.clone())),
            ..Default::default()
        };
        self.center.marks = Arc::new(self.store.activity_marks());
        self.tell_refused_marks(cx);
        self.prune_marks(cx);
    }

    /// Runs with every applied snapshot; does nothing while the journal is the same.
    pub(in crate::session) fn follow_activity(&mut self, cx: &mut Context<Self>) {
        self.take_restored_marks(cx);
        if self.snapshot.activity.loads == 0 {
            return;
        }
        self.prune_marks(cx);
        if !self.center.exposure.marks.read_failure_told {
            self.read_marks(cx);
        }
    }

    /// Keeps only marks of rows in the journal, once it was loaded, and has a smaller set written.
    fn prune_marks(&mut self, cx: &mut Context<Self>) {
        let feed = &self.snapshot.activity;
        let center = &mut self.center;
        let pruned = &mut center.exposure.marks.pruned;
        if feed.loads == 0 || pruned.0.as_ref().is_some_and(|p| Arc::ptr_eq(p, feed)) {
            return;
        }
        *pruned = PrunedFeed(Some(feed.clone()));
        let mut ids = center.marks.read.iter().chain(&center.marks.dismissed);
        if ids.any(|id| !feed.rows.contains_key(id)) {
            let marks = Arc::make_mut(&mut center.marks);
            marks.read.retain(|id| feed.rows.contains_key(id));
            marks.dismissed.retain(|id| feed.rows.contains_key(id));
            self.marks_changed(cx);
        }
    }

    pub(super) fn marks_changed(&mut self, cx: &mut Context<Self>) {
        let sync = &mut self.center.exposure.marks;
        sync.changed = true;
        if std::mem::replace(&mut sync.write_scheduled, true) {
            return;
        }
        self.write_marks_after(WRITE_EVERY, cx);
    }

    /// Writes when `wait` is over, or later if another write started less than `WRITE_EVERY` before that.
    fn write_marks_after(&mut self, wait: Duration, cx: &mut Context<Self>) {
        let due = cx.background_executor().timer(wait);
        self.when_marks_call_ends(due, cx, |session, (), cx| {
            let now = cx.background_executor().now();
            let sync = &mut session.center.exposure.marks;
            let since = sync
                .last_write_at
                .map(|at| now.saturating_duration_since(at));
            let left = since.map_or(Duration::ZERO, |since| WRITE_EVERY.saturating_sub(since));
            if sync.changed && !left.is_zero() {
                session.write_marks_after(left, cx);
                return;
            }
            sync.write_scheduled = false;
            session.write_marks(cx);
        });
    }

    /// Writes changed marks now, or as soon as a running call has ended and the stored marks are known.
    pub(super) fn write_marks(&mut self, cx: &mut Context<Self>) {
        let sync = &mut self.center.exposure.marks;
        if !sync.changed || !sync.owner.is(&self.store) {
            return;
        }
        if sync.phase != StoragePhase::Idle {
            sync.write_next = true;
            self.read_marks(cx);
            return;
        }
        sync.changed = false;
        sync.phase = StoragePhase::Writing;
        sync.last_write_at = Some(cx.background_executor().now());
        let saved = cx.background_spawn(self.store.save_activity_marks(&self.center.marks));
        self.when_marks_call_ends(saved, cx, |session, outcome, cx| {
            let sync = &mut session.center.exposure.marks;
            sync.phase = StoragePhase::Idle;
            sync.changed |= outcome.is_err();
            let is_told = std::mem::replace(&mut sync.write_failure_told, outcome.is_err());
            if let Err(error) = outcome {
                tracing::warn!(%error, "the read marks of events were not saved");
                if !is_told {
                    let text = format!("Couldn't save which events you have seen: {error}");
                    session.report_failure(Failure::read(text), cx);
                }
            }
            session.write_marks_if_due(cx);
        });
    }

    fn write_marks_if_due(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.center.exposure.marks.write_next) {
            self.write_marks(cx);
        }
    }

    /// Adds the stored marks to those of this session, once; a failed read is tried again with the next write.
    fn read_marks(&mut self, cx: &mut Context<Self>) {
        let sync = &mut self.center.exposure.marks;
        if sync.phase != StoragePhase::Unread {
            return;
        }
        sync.phase = StoragePhase::Reading;
        let loaded = cx.background_spawn(self.store.load_activity_marks());
        self.when_marks_call_ends(loaded, cx, |session, outcome, cx| {
            let sync = &mut session.center.exposure.marks;
            if let Err(error) = outcome {
                tracing::warn!(%error, "the read marks of events could not be loaded");
                sync.phase = StoragePhase::Unread;
                sync.write_next = false;
                if !std::mem::replace(&mut sync.read_failure_told, true) {
                    let text = format!("Couldn't read which events you have seen: {error}");
                    session.report_failure(Failure::read(text), cx);
                }
                return;
            }
            sync.phase = StoragePhase::Idle;
            session.add_stored_marks(cx);
            session.write_marks_if_due(cx);
        });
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
        self.center.exposure.marks.pruned = PrunedFeed::default();
        self.tell_refused_marks(cx);
        self.prune_marks(cx);
        if self.center.exposure.marks.changed {
            self.marks_changed(cx);
        }
        cx.emit(SessionEvent::StoreChanged);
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

    /// Runs `then` with what `call` gave, unless the session has another store by then.
    fn when_marks_call_ends<T: 'static>(
        &mut self,
        call: Task<T>,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let store = self.store.clone();
        cx.spawn(async move |this, cx| {
            let outcome = call.await;
            this.update(cx, |session, cx| {
                let is_current = is_same_store(&session.store, &store)
                    && session.center.exposure.marks.owner.is(&store);
                if is_current {
                    then(session, outcome, cx);
                } else {
                    tracing::debug!("a call about the marks of an earlier store has ended");
                }
            })
            .ok();
        })
        .detach();
    }
}
