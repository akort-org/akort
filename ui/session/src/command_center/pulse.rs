//! What the trigger shows.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use akort_client::{ActivityFeed, ActivityMarks, v1};

use crate::command_center::scope::has_paused_leads;
use crate::command_center::{Headline, NeedsScope, Pulse, ongoing, recent};
use crate::session::{DesktopSession, DeviceLogEntry};

#[cfg(test)]
mod tests;

/// Caller-held cache so `pulse_cached` does no allocation when nothing changed.
#[derive(Debug, Default)]
pub struct PulseCache {
    requests: Option<Arc<BTreeMap<String, v1::OwnerRequest>>>,
    requests_meta: (usize, bool),
    open_requests: usize,
    recovery_batches: Option<Arc<BTreeMap<String, v1::RecoveryBatch>>>,
    dismissed_recoveries: Option<Arc<BTreeSet<String>>>,
    paused_leads: bool,
    missions: Option<Arc<BTreeMap<String, v1::Mission>>>,
    running_threads: usize,
    update_status: Option<Option<Arc<v1::UpdateStatus>>>,
    update_running: usize,
    update_headline: Option<Headline>,
    activity: Option<Arc<ActivityFeed>>,
    marks: Option<Arc<ActivityMarks>>,
    log: Option<Arc<Vec<DeviceLogEntry>>>,
    unread_failures: usize,
    pulse: Pulse,
}

/// Fresh trigger counts and headline for `session`.
pub fn pulse(session: &DesktopSession) -> Pulse {
    let mut cache = PulseCache::default();
    pulse_cached(session, &mut cache).clone()
}

/// Trigger counts and headline, reusing Arc-checked parts with zero allocation when unchanged.
pub fn pulse_cached<'a>(session: &DesktopSession, cache: &'a mut PulseCache) -> &'a Pulse {
    let requests_meta = (
        session.requests_settled_at_host(),
        session.capture_home_zero,
    );
    if !arc_same(&cache.requests, &session.snapshot.requests)
        || cache.requests_meta != requests_meta
    {
        cache.open_requests = session.requests_in(&NeedsScope::All).len();
        cache.requests = Some(Arc::clone(&session.snapshot.requests));
        cache.requests_meta = requests_meta;
    }

    if !arc_same(&cache.recovery_batches, &session.snapshot.recovery_batches)
        || !arc_same(
            &cache.dismissed_recoveries,
            &session.snapshot.dismissed_recoveries,
        )
    {
        cache.paused_leads = has_paused_leads(session);
        cache.recovery_batches = Some(Arc::clone(&session.snapshot.recovery_batches));
        cache.dismissed_recoveries = Some(Arc::clone(&session.snapshot.dismissed_recoveries));
    }

    if !arc_same(&cache.missions, &session.snapshot.missions) {
        cache.running_threads = ongoing::running_thread_count(session);
        cache.missions = Some(Arc::clone(&session.snapshot.missions));
    }

    let update_changed = !opt_arc_same(&cache.update_status, &session.snapshot.update_status);
    if update_changed {
        cache.update_running = ongoing::running_update_count(session);
        cache.update_headline = ongoing::active_update_headline(session);
        cache.update_status = Some(session.snapshot.update_status.as_ref().map(Arc::clone));
    }

    if !arc_same(&cache.activity, &session.snapshot.activity)
        || !arc_same(&cache.marks, &session.center.marks)
        || !arc_same(&cache.log, &session.center.log)
    {
        cache.unread_failures = recent::unread_failure_count(session);
        cache.activity = Some(Arc::clone(&session.snapshot.activity));
        cache.marks = Some(Arc::clone(&session.center.marks));
        cache.log = Some(Arc::clone(&session.center.log));
    }

    let import_running = ongoing::running_import_count(session);
    let import_headline = ongoing::active_import_headline(session);

    cache.pulse.needs = cache
        .open_requests
        .saturating_add(usize::from(cache.paused_leads));
    cache.pulse.unread_failures = cache.unread_failures;
    cache.pulse.running = cache
        .running_threads
        .saturating_add(cache.update_running)
        .saturating_add(import_running);
    if let Some(headline) = import_headline {
        if cache.pulse.job.as_ref() != Some(&headline) {
            cache.pulse.job = Some(headline);
        }
    } else if update_changed || cache.pulse.job != cache.update_headline {
        cache.pulse.job = cache.update_headline.clone();
    }
    &cache.pulse
}

fn arc_same<T>(cached: &Option<Arc<T>>, current: &Arc<T>) -> bool {
    cached
        .as_ref()
        .is_some_and(|prev| Arc::ptr_eq(prev, current))
}

fn opt_arc_same<T>(cached: &Option<Option<Arc<T>>>, current: &Option<Arc<T>>) -> bool {
    match (cached, current) {
        (Some(Some(prev)), Some(cur)) => Arc::ptr_eq(prev, cur),
        (Some(None), None) => true,
        _ => false,
    }
}
