//! What the trigger shows.

use std::sync::Arc;

use crate::command_center::scope::has_paused_leads;
use crate::command_center::{Headline, NeedsScope, Pulse, ongoing, recent};
use crate::session::DesktopSession;

#[cfg(test)]
mod tests;

/// Caller-held cache so `pulse_cached` does no allocation when nothing changed.
#[derive(Debug, Default)]
pub struct PulseCache {
    requests_key: Option<(usize, usize, bool)>,
    open_requests: usize,
    missions_ptr: Option<usize>,
    running_threads: usize,
    update_ptr: Option<usize>,
    update_running: usize,
    update_headline: Option<Headline>,
    pulse: Pulse,
}

/// Fresh trigger counts and headline for `session`.
pub fn pulse(session: &DesktopSession) -> Pulse {
    let mut cache = PulseCache::default();
    pulse_cached(session, &mut cache).clone()
}

/// Trigger counts and headline, reusing cached pointer-checked parts with zero allocation when unchanged.
pub fn pulse_cached<'a>(session: &DesktopSession, cache: &'a mut PulseCache) -> &'a Pulse {
    let requests_key = (
        Arc::as_ptr(&session.snapshot.requests) as usize,
        session.requests_settled_at_host(),
        session.capture_home_zero,
    );
    if cache.requests_key != Some(requests_key) {
        cache.open_requests = session.requests_in(&NeedsScope::All).len();
        cache.requests_key = Some(requests_key);
    }

    let missions_ptr = Arc::as_ptr(&session.snapshot.missions) as usize;
    if cache.missions_ptr != Some(missions_ptr) {
        cache.running_threads = ongoing::running_thread_count(session);
        cache.missions_ptr = Some(missions_ptr);
    }

    let update_ptr = session
        .snapshot
        .update_status
        .as_ref()
        .map_or(0, |s| Arc::as_ptr(s) as usize);
    let update_changed = cache.update_ptr != Some(update_ptr);
    if update_changed {
        cache.update_running = ongoing::running_update_count(session);
        cache.update_headline = ongoing::active_update_headline(session);
        cache.update_ptr = Some(update_ptr);
    }

    let import_running = ongoing::running_import_count(session);
    let import_headline = ongoing::active_import_headline(session);

    let needs = cache
        .open_requests
        .saturating_add(usize::from(has_paused_leads(session)));
    let unread_failures = recent::unread_failure_count(session);
    let running = cache
        .running_threads
        .saturating_add(cache.update_running)
        .saturating_add(import_running);

    cache.pulse.needs = needs;
    cache.pulse.unread_failures = unread_failures;
    cache.pulse.running = running;
    if let Some(headline) = import_headline {
        if cache.pulse.job.as_ref() != Some(&headline) {
            cache.pulse.job = Some(headline);
        }
    } else if update_changed || cache.pulse.job != cache.update_headline {
        cache.pulse.job = cache.update_headline.clone();
    }
    &cache.pulse
}
