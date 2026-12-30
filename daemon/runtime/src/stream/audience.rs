//! Who may see a journal row: the one rule behind list, live, replay and deletion events.

use akort_daemon_authz::authz::ActorKind;
use akort_proto::v1;

use crate::daemon::Actor;
use crate::event_scope::{EventScope, non_empty};
use crate::state::Entity;
use crate::storage::change_identity;

/// Whether `viewer` may see a journal row or its deletion with this scope; without a readable audience only the owner may.
pub(super) fn row_visible_to(viewer: &Actor, scope: &EventScope) -> bool {
    let audience = scope
        .audience
        .and_then(|raw| v1::ActivityAudience::try_from(raw).ok());
    if audience.is_none() {
        tracing::warn!(
            audience = ?scope.audience,
            "activity event without a readable audience; only the owner may see it"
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
    let journal = event
        .change
        .as_ref()
        .is_some_and(|change| change_identity(change).0 == v1::ActivityEvent::KIND);
    !journal || row_visible_to(viewer, scope)
}
