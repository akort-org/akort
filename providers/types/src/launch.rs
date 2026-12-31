use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_authz::authz::CanonicalRole;
use akort_daemon_kernel::session::{PoolError, SessionBinding};
use parking_lot::Mutex;
use zeroize::Zeroizing;

pub const ENV_AGENT_ROLE: &str = "AKORT_AGENT_ROLE";

/// The generation-fenced identity of one delivery: the outbox `intent_key` and the agent turn it was issued for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TurnAttempt {
    pub intent_key: String,
    pub turn_id: String,
    pub turn_generation: u64,
}

/// Committed transcript `covered_from..=covered_to` a replacement session has not received, resolved from its handoff packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffReplay {
    pub packet_id: String,
    pub covered_from: i64,
    pub covered_to: i64,
    pub summary: Option<String>,
    pub messages: Vec<ReplayMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayMessage {
    pub ordinal: i64,
    pub role: ReplayRole,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayRole {
    Owner,
    Coordinator,
    Agent,
    System,
}

impl ReplayRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Coordinator => "coordinator",
            Self::Agent => "agent",
            Self::System => "system",
        }
    }
}

impl std::fmt::Display for ReplayRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The proxy one launch talks to, resolved once and handed on unchanged; `Debug` never prints the key.
#[derive(Clone, PartialEq, Eq)]
pub struct UpstreamGrant {
    pub account_key: String,
    pub generation: u64,
    pub base_url: String,
    pub client_key: Zeroizing<String>,
    /// Set only for `http` on a loopback IP literal.
    pub loopback: Option<SocketAddr>,
}

impl std::fmt::Debug for UpstreamGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamGrant")
            .field("account_key", &self.account_key)
            .field("generation", &self.generation)
            .field("base_url", &self.base_url)
            .field("client_key", &"[redacted]")
            .field("loopback", &self.loopback)
            .finish()
    }
}

/// The account's numbers when the launch was built, so a session started under older ones can be told apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AccountStamp {
    pub generation: u64,
    pub credential_epoch: u64,
}

/// What a [`LaunchTicket`] holds on one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketHold {
    Reserved,
    Bound(SessionBinding),
}

enum Hold {
    Reserved(Box<dyn FnOnce() + Send>),
    Bound(SessionBinding),
}

/// One launch attempt's holds on shared hosts, by control channel URI; clones of a spec share it, and it equals only itself.
#[derive(Default)]
pub struct LaunchTicket {
    holds: Mutex<BTreeMap<String, Hold>>,
}

impl LaunchTicket {
    pub fn hold(&self, uri: &str) -> Option<TicketHold> {
        self.holds.lock().get(uri).map(|hold| match hold {
            Hold::Reserved(_) => TicketHold::Reserved,
            Hold::Bound(binding) => TicketHold::Bound(binding.clone()),
        })
    }

    /// Reserves `uri`; `release` runs if the ticket is dropped before [`Self::bind`]. False, dropping `release` unrun, when `uri` is already held.
    #[must_use = "false means `release` will never run"]
    pub fn reserve(&self, uri: &str, release: impl FnOnce() + Send + 'static) -> bool {
        let mut holds = self.holds.lock();
        if holds.contains_key(uri) {
            return false;
        }
        holds.insert(uri.to_owned(), Hold::Reserved(Box::new(release)));
        true
    }

    /// Turns the reservation on `uri` into `binding`. Repeating it succeeds, another binding is refused, and without a hold nothing is recorded.
    pub fn bind(&self, uri: &str, binding: &SessionBinding) -> Result<(), PoolError> {
        let mut holds = self.holds.lock();
        match holds.get_mut(uri) {
            None => Ok(()),
            Some(Hold::Bound(bound)) if bound == binding => Ok(()),
            Some(Hold::Bound(_)) => Err(PoolError::BindingMismatch(
                "this launch already bound another session on its host".into(),
            )),
            Some(hold) => {
                let reserved = std::mem::replace(hold, Hold::Bound(binding.clone()));
                // What `release` captured may use this ticket when it is dropped.
                drop(holds);
                drop(reserved);
                Ok(())
            }
        }
    }
}

impl Drop for LaunchTicket {
    fn drop(&mut self) {
        for (uri, hold) in std::mem::take(self.holds.get_mut()) {
            let Hold::Reserved(release) = hold else {
                continue;
            };
            // One failed release must not keep the other hosts reserved.
            let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(release)) else {
                continue;
            };
            tracing::error!(code = "launch_release_panicked", %uri, "releasing a launch reservation panicked; its host may stay reserved");
            // A payload may panic in its own destructor, and so may that panic's payload: the second is leaked.
            if let Err(second) = std::panic::catch_unwind(AssertUnwindSafe(|| drop(payload))) {
                std::mem::forget(second);
            }
        }
    }
}

impl PartialEq for LaunchTicket {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for LaunchTicket {}

impl std::fmt::Debug for LaunchTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let holds = self.holds.lock();
        f.write_str("LaunchTicket")?;
        f.debug_map()
            .entries(holds.iter().map(|(uri, hold)| {
                let state = match hold {
                    Hold::Reserved(_) => "reserved",
                    Hold::Bound(_) => "bound",
                };
                (uri, state)
            }))
            .finish()
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct LaunchSpec {
    pub cwd: PathBuf,
    pub model: Option<String>,
    /// Reasoning effort, as the provider names it.
    pub effort: Option<String>,
    pub env: BTreeMap<String, String>,
    /// The lease scope a contained launch joins before bubblewrap forks; its outcome is the join acknowledgement.
    pub scope_join: Option<akort_daemon_containment::containment::ScopeJoin>,
    /// `None` when the account launches on its own login.
    pub upstream: Option<Arc<UpstreamGrant>>,
    pub account: Option<AccountStamp>,
    /// Names this launch attempt; every default spec gets its own.
    pub ticket: Arc<LaunchTicket>,
}

impl LaunchSpec {
    pub fn role(&self) -> Option<CanonicalRole> {
        self.env
            .get(ENV_AGENT_ROLE)
            .and_then(|value| CanonicalRole::parse(value.trim()))
    }

    pub fn with_role(mut self, role: CanonicalRole) -> Self {
        self.env
            .insert(ENV_AGENT_ROLE.to_owned(), role.as_str().to_owned());
        self
    }
}

impl std::fmt::Debug for LaunchSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchSpec")
            .field("cwd", &self.cwd)
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("scope_join", &self.scope_join)
            .field("upstream", &self.upstream)
            .field("account", &self.account)
            .field("ticket", &self.ticket)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    const KEY: &str = "client-key-sekret";
    const URI: &str = "uds:///run/host.sock";

    fn grant() -> UpstreamGrant {
        UpstreamGrant {
            account_key: "acct".into(),
            generation: 7,
            base_url: "http://127.0.0.1:8317".into(),
            client_key: Zeroizing::new(KEY.into()),
            loopback: Some(([127, 0, 0, 1], 8317).into()),
        }
    }

    fn binding(session_gen: i64) -> SessionBinding {
        SessionBinding {
            resume_attempt_id: "attempt".into(),
            session_gen,
            session_bind_token: "bind".into(),
            control_channel_uri: Some(URI.into()),
        }
    }

    fn counted(releases: &Arc<AtomicU32>) -> impl FnOnce() + Send + 'static {
        let releases = Arc::clone(releases);
        move || {
            releases.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn debug_of_a_grant_and_its_spec_never_prints_the_key() {
        let spec = LaunchSpec {
            effort: Some("high".into()),
            upstream: Some(Arc::new(grant())),
            account: Some(AccountStamp {
                generation: 7,
                credential_epoch: 3,
            }),
            ..LaunchSpec::default()
        };
        for debug in [
            format!("{:?}", grant()),
            format!("{spec:?}"),
            format!("{spec:#?}"),
        ] {
            assert!(!debug.contains(KEY), "{debug}");
            assert!(debug.contains("[redacted]"), "{debug}");
        }
        let debug = format!("{spec:?}");
        for shown in ["\"high\"", "credential_epoch: 3", "LaunchTicket"] {
            assert!(debug.contains(shown), "{shown}: {debug}");
        }
    }

    #[test]
    fn a_spec_equals_its_clones_and_no_other_launch() {
        let spec = LaunchSpec::default();
        assert_eq!(spec, spec.clone());
        assert!(Arc::ptr_eq(&spec.ticket, &spec.clone().ticket));
        assert_ne!(spec, LaunchSpec::default());
    }

    #[test]
    fn a_reservation_is_released_once_and_only_with_the_last_clone() {
        let releases = Arc::new(AtomicU32::new(0));
        let spec = LaunchSpec::default();
        assert_eq!(spec.ticket.hold(URI), None);
        assert!(spec.ticket.reserve(URI, counted(&releases)));
        assert!(!spec.ticket.reserve(URI, counted(&releases)));
        assert_eq!(spec.ticket.hold(URI), Some(TicketHold::Reserved));
        let clone = spec.clone();
        drop(spec);
        assert_eq!(releases.load(Ordering::SeqCst), 0);
        drop(clone);
        assert_eq!(releases.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn binding_drops_the_release_outside_the_lock() {
        struct Reenters(std::sync::Weak<LaunchTicket>, Arc<AtomicU32>);
        impl Drop for Reenters {
            fn drop(&mut self) {
                let ticket = self.0.upgrade().unwrap();
                assert!(ticket.holds.try_lock().is_some(), "the ticket is locked");
                self.1.fetch_add(1, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicU32::new(0));
        let ticket = Arc::new(LaunchTicket::default());
        let capture = Reenters(Arc::downgrade(&ticket), Arc::clone(&dropped));
        assert!(ticket.reserve(URI, move || drop(capture)));
        ticket.bind(URI, &binding(1)).unwrap();
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_panicking_release_does_not_skip_the_others() {
        let releases = Arc::new(AtomicU32::new(0));
        let ticket = LaunchTicket::default();
        assert!(ticket.reserve("uds:///a", || panic!("release failed")));
        assert!(ticket.reserve("uds:///b", counted(&releases)));
        drop(ticket);
        assert_eq!(releases.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_panic_payload_that_panics_when_dropped_does_not_skip_the_others() {
        struct Bomb;
        impl Drop for Bomb {
            fn drop(&mut self) {
                std::panic::panic_any(Bomb);
            }
        }
        let releases = Arc::new(AtomicU32::new(0));
        let ticket = LaunchTicket::default();
        assert!(ticket.reserve("uds:///a", || std::panic::panic_any(Bomb)));
        assert!(ticket.reserve("uds:///b", counted(&releases)));
        drop(ticket);
        assert_eq!(releases.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_bound_ticket_keeps_its_binding_and_releases_nothing() {
        let releases = Arc::new(AtomicU32::new(0));
        let ticket = LaunchTicket::default();
        ticket.bind(URI, &binding(1)).unwrap();
        assert_eq!(ticket.hold(URI), None);
        assert!(ticket.reserve(URI, counted(&releases)));
        ticket.bind(URI, &binding(1)).unwrap();
        ticket.bind(URI, &binding(1)).unwrap();
        assert!(matches!(
            ticket.bind(URI, &binding(2)),
            Err(PoolError::BindingMismatch(_))
        ));
        assert!(!ticket.reserve(URI, counted(&releases)));
        assert_eq!(ticket.hold(URI), Some(TicketHold::Bound(binding(1))));
        drop(ticket);
        assert_eq!(releases.load(Ordering::SeqCst), 0);
    }
}
