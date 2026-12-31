//! Who may see a journal row: the one rule behind list, live, replay and deletion events.

use std::time::{Duration, Instant};

use akort_daemon_authz::authz::ActorKind;
use akort_proto::v1;
use parking_lot::Mutex;

use crate::daemon::Actor;
use crate::event_scope::{EventScope, non_empty};
use crate::state::Entity;
use crate::storage::change_identity;

const WARN_EVERY: Duration = Duration::from_secs(60);

static UNREADABLE: WarnLimit = WarnLimit::new();

/// Admits one warning per [`WARN_EVERY`] and counts those it holds back.
struct WarnLimit(Mutex<(Option<Instant>, u64)>);

impl WarnLimit {
    const fn new() -> Self {
        Self(Mutex::new((None, 0)))
    }

    /// How many warnings were held back since the last one, or `None` when this one is held back too.
    fn admit(&self, now: Instant) -> Option<u64> {
        let mut state = self.0.lock();
        let (last, suppressed) = &mut *state;
        if last.is_some_and(|last| now.saturating_duration_since(last) < WARN_EVERY) {
            *suppressed += 1;
            return None;
        }
        *last = Some(now);
        Some(std::mem::take(suppressed))
    }
}

/// Whether `viewer` may see a journal row or its deletion with this scope; without a readable audience only the owner may.
pub(super) fn row_visible_to(viewer: &Actor, id: &str, scope: &EventScope) -> bool {
    let audience = scope
        .audience
        .and_then(|raw| v1::ActivityAudience::try_from(raw).ok());
    if audience.is_none()
        && let Some(suppressed) = UNREADABLE.admit(Instant::now())
    {
        tracing::warn!(
            id,
            suppressed,
            audience = ?scope.audience,
            "activity event without a readable audience; only the owner may see it; repeats within a minute are only counted"
        );
    }
    match viewer.kind {
        ActorKind::Owner => true,
        ActorKind::Device => match audience {
            Some(v1::ActivityAudience::HostReaders) => true,
            Some(v1::ActivityAudience::Principal) => {
                non_empty(&scope.principal_id) == Some(viewer.principal.as_str())
            }
            Some(v1::ActivityAudience::Owner) | None => false,
        },
        ActorKind::Agent { .. } | ActorKind::Bridge { .. } => false,
    }
}

/// [`row_visible_to`] for journal events; every other event passes.
pub(super) fn event_visible_to(viewer: &Actor, event: &v1::Event, scope: &EventScope) -> bool {
    let Some((kind, id)) = event.change.as_ref().map(change_identity) else {
        return true;
    };
    kind != v1::ActivityEvent::KIND || row_visible_to(viewer, &id, scope)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_warnings_are_counted_and_reported_with_the_next_one() {
        let (limit, start) = (WarnLimit::new(), Instant::now());
        assert_eq!(limit.admit(start), Some(0), "the first is logged");
        for _ in 0..1_000 {
            assert_eq!(limit.admit(start + WARN_EVERY / 2), None);
        }
        assert_eq!(limit.admit(start + WARN_EVERY), Some(1_000));
        assert_eq!(limit.admit(start + WARN_EVERY * 2), Some(0));
    }
}
