//! The projection's lock; debug builds refuse the nestings that deadlock behind a waiting writer.

use std::cell::RefCell;
use std::ops::Deref;

use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::state::DaemonState;

#[doc(hidden)]
pub struct Projection(RwLock<DaemonState>);

thread_local! {
    /// Address of every projection this thread is reading.
    static READING: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

impl Projection {
    pub(super) fn new(state: DaemonState) -> Self {
        Self(RwLock::new(state))
    }

    /// Never nest it on one thread: the second read would queue behind a writer that waits for the first.
    #[doc(hidden)]
    pub fn read(&self) -> ProjectionRead<'_> {
        self.assert_unread("read the projection twice");
        let guard = self.0.read();
        if cfg!(debug_assertions) {
            READING.with_borrow_mut(|reading| reading.push(self.address()));
        }
        ProjectionRead {
            guard,
            address: self.address(),
        }
    }

    pub(super) fn write(&self) -> RwLockWriteGuard<'_, DaemonState> {
        self.assert_unread("write the projection it is reading");
        self.0.write()
    }

    /// Debug builds panic when the calling thread is inside a read of this projection.
    pub(super) fn assert_unread(&self, attempt: &str) {
        debug_assert!(
            !READING.with_borrow(|reading| reading.contains(&self.address())),
            "a thread tried to {attempt}"
        );
    }

    fn address(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }
}

#[doc(hidden)]
pub struct ProjectionRead<'a> {
    guard: RwLockReadGuard<'a, DaemonState>,
    address: usize,
}

impl Deref for ProjectionRead<'_> {
    type Target = DaemonState;

    fn deref(&self) -> &DaemonState {
        &self.guard
    }
}

impl Drop for ProjectionRead<'_> {
    fn drop(&mut self) {
        if cfg!(debug_assertions) {
            READING.with_borrow_mut(|reading| reading.retain(|address| *address != self.address));
        }
    }
}
