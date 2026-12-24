//! What the rail, header and status draw, computed ahead of rendering. The models join with their regions' `&Model` render functions.

pub(crate) mod rail;
pub(crate) mod settings_rail;

pub(crate) mod header;
pub(crate) mod status;

use std::cell::RefCell;
use std::sync::Arc;

use crate::v1;
use akort_ui_session::session::DesktopSession;

/// A value computed from one published list, kept until the list is replaced. Holding the list keeps its address from being reused.
pub(crate) struct ArcMemo<T, V>(RefCell<Option<(Arc<T>, V)>>);

impl<T, V> Default for ArcMemo<T, V> {
    fn default() -> Self {
        Self(RefCell::new(None))
    }
}

impl<T, V: Clone> ArcMemo<T, V> {
    pub(crate) fn get(&self, source: &Arc<T>, compute: impl FnOnce(&T) -> V) -> V {
        let mut kept = self.0.borrow_mut();
        if let Some((of, value)) = &*kept
            && Arc::ptr_eq(of, source)
        {
            return value.clone();
        }
        let value = compute(source);
        *kept = Some((Arc::clone(source), value.clone()));
        value
    }
}

type Requests = std::collections::BTreeMap<String, v1::OwnerRequest>;

/// The length of `owner_requests`, without reading every request on every event.
#[derive(Default)]
pub(crate) struct OpenRequests(ArcMemo<Requests, usize>);

impl OpenRequests {
    pub(crate) fn count(&self, session: &DesktopSession) -> usize {
        if session.capture_home_zero {
            return 0;
        }
        let open = self.0.get(&session.snapshot.requests, |requests| {
            requests.values().filter(|r| r.resolution.is_none()).count()
        });
        open - session.requests_settled_at_host()
    }
}

#[cfg(test)]
mod count_tests;
#[cfg(test)]
mod tests;
