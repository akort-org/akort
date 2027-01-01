use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_kernel::session::ProviderSignal;
use akort_daemon_kernel::usage::{CommandSample, UsageSample};

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeCall {
    Spawn(SessionKey),
    Resume {
        key: SessionKey,
        external_session_id: String,
        binding: SessionBinding,
    },
    Reattach {
        key: SessionKey,
        binding: SessionBinding,
    },
    Terminate(String),
    /// A delivery the runtime accepted for the first time; same-intent retries are not recorded.
    DeliverTurn(TurnAttempt),
    CancelTurn(TurnAttempt),
    SteerTurn {
        attempt: TurnAttempt,
        text: String,
    },
    Probe(ProbeTarget),
    ResumeTracking {
        attempt: TurnAttempt,
        provider_turn_id: Option<String>,
    },
    CancelProviderTurn {
        attempt: TurnAttempt,
        provider_turn_id: String,
    },
}

struct FakeSession {
    key: SessionKey,
    binding: SessionBinding,
    launch: SessionLaunch,
}

struct FakeState {
    calls: Vec<FakeCall>,
    specs: Vec<(SessionKey, LaunchSpec)>,
    live: BTreeMap<String, FakeSession>,
    next_id: u32,
    prepares: usize,
    prepare_failure: Option<PoolError>,
    launch_failure: Option<PoolError>,
    delivery_failure: Option<PoolError>,
    reattach: Option<Result<Reattached, ReattachRefused>>,
    accepted: BTreeMap<String, TurnAccepted>,
    delivered: Vec<TurnRequest>,
    steer: Option<Result<(), PoolError>>,
    probe: Option<ProbeOutcome>,
    identity: Option<Option<String>>,
    resume_tracking: Option<Result<(), PoolError>>,
    cancel_provider: Option<CancelOutcome>,
}

/// Scriptable adapter for tests: records calls, counts live native sessions and dedupes turns by `intent_key`.
pub struct FakeAdapter {
    adapter_key: &'static str,
    class: RuntimeClass,
    state: Mutex<FakeState>,
    observer: Option<Arc<dyn TurnObserver>>,
    reads_attachments: bool,
    replays_output: bool,
}

impl FakeAdapter {
    pub fn new(adapter_key: &'static str, class: RuntimeClass) -> Self {
        Self {
            adapter_key,
            class,
            state: Mutex::new(FakeState {
                calls: Vec::new(),
                specs: Vec::new(),
                live: BTreeMap::new(),
                next_id: 1,
                prepares: 0,
                prepare_failure: None,
                launch_failure: None,
                delivery_failure: None,
                reattach: None,
                accepted: BTreeMap::new(),
                delivered: Vec::new(),
                steer: None,
                probe: None,
                identity: None,
                resume_tracking: None,
                cancel_provider: None,
            }),
            observer: None,
            reads_attachments: false,
            replays_output: false,
        }
    }

    /// Its agents can open attachments; without this, a turn with files is refused.
    pub fn with_readable_attachments(mut self) -> Self {
        self.reads_attachments = true;
        self
    }

    /// It reports a resumed turn's output again from its start; the test pushes that output itself.
    pub fn with_output_replay(mut self) -> Self {
        self.replays_output = true;
        self
    }

    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Reports usage for `key`'s agent through the observer; a no-op without one.
    pub async fn emit_usage(&self, key: &SessionKey, sample: UsageSample) {
        if let Some(observer) = &self.observer {
            observer.on_usage(&key.agent_id, sample).await;
        }
    }

    /// Reports attempt-keyed usage for `key`'s agent through the observer; a no-op without one.
    pub async fn emit_attempt_usage(
        &self,
        key: &SessionKey,
        attempt: &TurnAttempt,
        sample: UsageSample,
    ) {
        if let Some(observer) = &self.observer {
            observer
                .on_attempt_usage(&key.agent_id, attempt, sample)
                .await;
        }
    }

    pub async fn emit_provider_error(
        &self,
        key: &SessionKey,
        attempt: &TurnAttempt,
        signal: ProviderSignal,
    ) {
        if let Some(observer) = &self.observer {
            observer
                .on_provider_error(&key.agent_id, attempt, signal)
                .await;
        }
    }

    /// Reports quota window telemetry for `key`'s account through the observer; a no-op without one.
    pub async fn emit_quota_telemetry(&self, key: &SessionKey, windows: Vec<QuotaWindowSample>) {
        if let Some(observer) = &self.observer {
            observer.on_quota_telemetry(&key.account_key, windows).await;
        }
    }

    pub async fn emit_file_edit(&self, key: &SessionKey, path: &str, changed_loc: u64) {
        if let Some(observer) = &self.observer {
            observer
                .on_file_edit(&key.agent_id, path, changed_loc)
                .await;
        }
    }

    pub async fn emit_command(&self, key: &SessionKey, sample: CommandSample) {
        if let Some(observer) = &self.observer {
            observer.on_command(&key.agent_id, sample).await;
        }
    }

    /// The next `prepare` fails with `error`.
    pub fn fail_next_prepare(&self, error: PoolError) {
        self.state.lock().prepare_failure = Some(error);
    }

    /// The next `spawn` or `resume` fails with `error` without creating a session.
    pub fn fail_next_launch(&self, error: PoolError) {
        self.state.lock().launch_failure = Some(error);
    }

    /// The next `deliver_turn` fails with `error` and records nothing.
    pub fn fail_next_delivery(&self, error: PoolError) {
        self.state.lock().delivery_failure = Some(error);
    }

    /// Overrides `reattach`; unscripted, a multiplexed fake verifies the binding against its own live sessions.
    pub fn script_reattach(&self, outcome: Result<Reattached, ReattachRefused>) {
        self.state.lock().reattach = Some(outcome);
    }

    /// Every `steer_turn` returns `outcome`; unscripted, it is `Unsupported`.
    pub fn script_steer(&self, outcome: Result<(), PoolError>) {
        self.state.lock().steer = Some(outcome);
    }

    /// Every `probe` returns `outcome`; unscripted, it is `Unsupported`.
    pub fn script_probe(&self, outcome: ProbeOutcome) {
        self.state.lock().probe = Some(outcome);
    }

    /// Every `turn_identity` returns `identity`; unscripted, it is `None`.
    pub fn script_turn_identity(&self, identity: Option<String>) {
        self.state.lock().identity = Some(identity);
    }

    /// Every `resume_tracking` returns `outcome`; unscripted, it is `Unsupported`.
    pub fn script_resume_tracking(&self, outcome: Result<(), PoolError>) {
        self.state.lock().resume_tracking = Some(outcome);
    }

    /// Every `cancel_provider_turn` returns `outcome`; unscripted, it is `Unknown`.
    pub fn script_cancel_provider_turn(&self, outcome: CancelOutcome) {
        self.state.lock().cancel_provider = Some(outcome);
    }

    pub fn calls(&self) -> Vec<FakeCall> {
        self.state.lock().calls.clone()
    }

    pub fn prepares(&self) -> usize {
        self.state.lock().prepares
    }

    /// Every `LaunchSpec` passed to `spawn` or `resume`, in order.
    pub fn launch_specs(&self) -> Vec<(SessionKey, LaunchSpec)> {
        self.state.lock().specs.clone()
    }

    /// Each turn the runtime accepted, once per `intent_key`.
    pub fn delivered_turns(&self) -> Vec<TurnRequest> {
        self.state.lock().delivered.clone()
    }

    pub fn live_sessions(&self, key: &SessionKey) -> usize {
        self.state
            .lock()
            .live
            .values()
            .filter(|session| session.key == *key)
            .count()
    }

    pub fn total_live_sessions(&self) -> usize {
        self.state.lock().live.len()
    }

    fn host_uri(&self, key: &SessionKey) -> String {
        format!("fake://{}/{}", self.adapter_key, key.account_key)
    }

    fn launch(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
        external_session_id: Option<&str>,
        binding: &SessionBinding,
    ) -> Result<SessionLaunch, PoolError> {
        let mut state = self.state.lock();
        state.specs.push((key.clone(), spec.clone()));
        if let Some(error) = state.launch_failure.take() {
            return Err(error);
        }
        let n = state.next_id;
        state.next_id += 1;
        let external_session_id =
            external_session_id.map_or_else(|| format!("fake-session-{n}"), str::to_owned);
        let pid = 100_000 + n;
        let subprocess = self.class == RuntimeClass::PerSessionSubprocess;
        let launch = SessionLaunch {
            pid: subprocess.then_some(pid),
            start_identity: subprocess.then(|| fake_start_identity(n)),
            external_session_id: external_session_id.clone(),
            control_channel_uri: binding.control_channel_uri.clone(),
            session_bind_token: binding.session_bind_token.clone(),
            process_group_token: subprocess.then(|| process_group_token(pid)),
        };
        state.live.insert(
            external_session_id,
            FakeSession {
                key: key.clone(),
                binding: binding.clone(),
                launch: launch.clone(),
            },
        );
        Ok(launch)
    }

    fn verify_binding(
        &self,
        state: &FakeState,
        key: &SessionKey,
        binding: &SessionBinding,
    ) -> Result<Reattached, ReattachRefused> {
        if !self.reconnectable() || binding.control_channel_uri.is_none() {
            return Err(ReattachRefused::NotReconnectable);
        }
        state
            .live
            .values()
            .find(|session| session.key == *key && session.binding == *binding)
            .map(|session| Reattached {
                launch: session.launch.clone(),
                session_gen: session.binding.session_gen,
            })
            .ok_or(ReattachRefused::Mismatch)
    }
}

/// A current-boot procfs identity for a pid no real process holds, so `ProcfsHost` proves it exited.
fn fake_start_identity(n: u32) -> String {
    let boot = ProcfsHost::boot_id().unwrap_or_else(|| "fake-boot".into());
    format!("procfs:{boot}:fake-{n}")
}

impl RuntimeAdapter for FakeAdapter {
    fn adapter_key(&self) -> &'static str {
        self.adapter_key
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.class
    }

    fn replays_turn_output(&self) -> bool {
        self.replays_output
    }

    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        _spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state.prepares += 1;
            if let Some(error) = state.prepare_failure.take() {
                return Err(error);
            }
            Ok(Prepared {
                control_channel_uri: (self.class == RuntimeClass::Multiplexed)
                    .then(|| self.host_uri(key)),
            })
        })
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.state.lock().calls.push(FakeCall::Spawn(key.clone()));
            self.launch(key, spec, None, binding)
        })
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.state.lock().calls.push(FakeCall::Resume {
                key: key.clone(),
                external_session_id: external_session_id.to_owned(),
                binding: binding.clone(),
            });
            self.launch(key, spec, Some(external_session_id), binding)
        })
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state.calls.push(FakeCall::Reattach {
                key: key.clone(),
                binding: binding.clone(),
            });
            if !self.reconnectable() {
                return Err(ReattachRefused::NotReconnectable);
            }
            match state.reattach.clone() {
                Some(scripted) => scripted,
                None => self.verify_binding(&state, key, binding),
            }
        })
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state
                .calls
                .push(FakeCall::Terminate(launch.external_session_id.clone()));
            Ok(match state.live.remove(&launch.external_session_id) {
                Some(_) if self.class == RuntimeClass::Multiplexed => TerminateOutcome::Unbound,
                Some(_) => TerminateOutcome::Signaled,
                None => TerminateOutcome::NotRunning,
            })
        })
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move {
            let mut state = self.state.lock();
            if let Some(accepted) = state.accepted.get(&turn.attempt.intent_key) {
                return Ok(accepted.clone());
            }
            if let Some(error) = state.delivery_failure.take() {
                return Err(error);
            }
            if !state.live.contains_key(&launch.external_session_id) {
                return Err(PoolError::Launch(format!(
                    "session {} is not live",
                    launch.external_session_id
                )));
            }
            let accepted = TurnAccepted {
                runtime_ack_id: format!("fake-ack-{}", state.accepted.len() + 1),
            };
            state
                .accepted
                .insert(turn.attempt.intent_key.clone(), accepted.clone());
            state.delivered.push(turn.clone());
            state
                .calls
                .push(FakeCall::DeliverTurn(turn.attempt.clone()));
            Ok(accepted)
        })
    }

    fn reconcile_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        Box::pin(async move {
            match self.state.lock().accepted.get(intent_key) {
                Some(accepted) => TurnReconcile::Accepted(accepted.clone()),
                None => TurnReconcile::NotExecuted,
            }
        })
    }

    fn cancel_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            self.state
                .lock()
                .calls
                .push(FakeCall::CancelTurn(attempt.clone()));
            Ok(())
        })
    }

    fn steer_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        text: &'a str,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state.calls.push(FakeCall::SteerTurn {
                attempt: attempt.clone(),
                text: text.to_owned(),
            });
            state
                .steer
                .clone()
                .unwrap_or(Err(PoolError::Unsupported("steer_turn")))
        })
    }

    fn attachments_readable(&self, _launch: &SessionLaunch) -> Result<(), String> {
        self.reads_attachments
            .then_some(())
            .ok_or_else(|| "this fake's agents cannot open attachments".to_owned())
    }

    fn probe<'a>(&'a self, target: &'a ProbeTarget) -> Io<'a, ProbeOutcome> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state.calls.push(FakeCall::Probe(target.clone()));
            state.probe.unwrap_or(ProbeOutcome::Unsupported)
        })
    }

    fn turn_identity<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        Box::pin(async move { self.state.lock().identity.clone().flatten() })
    }

    fn resume_tracking<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state.calls.push(FakeCall::ResumeTracking {
                attempt: attempt.clone(),
                provider_turn_id: provider_turn_id.map(str::to_owned),
            });
            state
                .resume_tracking
                .clone()
                .unwrap_or(Err(PoolError::Unsupported("resume_tracking")))
        })
    }

    fn cancel_provider_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state.calls.push(FakeCall::CancelProviderTurn {
                attempt: attempt.clone(),
                provider_turn_id: provider_turn_id.to_owned(),
            });
            state.cancel_provider.unwrap_or(CancelOutcome::Unknown)
        })
    }
}
