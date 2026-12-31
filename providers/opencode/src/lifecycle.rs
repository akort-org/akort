//! Picking a host for a launch, and stopping one that no session needs.

use super::records::IdleHost;
use super::*;

impl OpenCodeServe {
    /// Whether every host serves one agent; one shared by several is retired for a launch only when idle and on an older login.
    fn per_agent(&self) -> bool {
        self.launcher().backend.uses_contained_launch()
    }

    /// The slot's host for this launch attempt. One that serves a single agent fits its folders as they are now and is reserved. The caller holds the slot's lock.
    pub(super) async fn host_for_launch(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
    ) -> Result<Arc<HostInstance<Arc<OpenCodeHost>>>, PoolError> {
        let slot = self.host_slot(key);
        self.stage(&slot, key, spec)?;
        let running = self.supervisor.ensure(&slot).await?;
        if !self.per_agent() {
            return self.shared_host_for(&slot, key, spec, running).await;
        }
        // Before the reservation, which would itself make the host busy.
        if let Some(reason) = self.stale(&running, spec)? {
            let uri = &running.control_channel_uri;
            let retired = self.supervisor.retire_if_idle(&slot, uri).await?;
            if retired == Retired::Busy {
                return Err(PoolError::LaunchRefused(format!(
                    "opencode: this agent's host is still in use and cannot serve this launch: {reason}"
                )));
            }
            self.drop_stream(uri);
            tracing::info!(%uri, %reason, ?retired, "an opencode host was started on other folders; replacing it");
            self.stage(&slot, key, spec)?;
        }
        let instance = self
            .supervisor
            .ensure_for_launch(&slot, &spec.ticket)
            .await?;
        match self.stale(&instance, spec)? {
            None => Ok(instance),
            Some(reason) => Err(PoolError::LaunchRefused(format!(
                "opencode: the agent's folders changed while its host was started: {reason}"
            ))),
        }
    }

    /// `running`, unless it is idle and was started under an older login than `spec` carries.
    async fn shared_host_for(
        &self,
        slot: &str,
        key: &SessionKey,
        spec: &LaunchSpec,
        running: Arc<HostInstance<Arc<OpenCodeHost>>>,
    ) -> Result<Arc<HostInstance<Arc<OpenCodeHost>>>, PoolError> {
        let uri = &running.control_channel_uri;
        let (_, record) = self.launcher().recorded_host(uri)?;
        if !record.start.older_login(spec) {
            return Ok(running);
        }
        if self.supervisor.retire_if_idle(slot, uri).await? == Retired::Busy {
            tracing::warn!(
                code = "opencode_host_on_older_login",
                %uri,
                "joining an opencode host started under an older login, because it still has open sessions"
            );
            return Ok(running);
        }
        self.drop_stream(uri);
        self.launcher().settle_exited(uri)?;
        tracing::info!(%uri, "replacing an idle opencode host started under an older login");
        self.stage(slot, key, spec)?;
        self.supervisor.ensure(slot).await
    }

    pub(super) fn stale(
        &self,
        instance: &HostInstance<Arc<OpenCodeHost>>,
        spec: &LaunchSpec,
    ) -> Result<Option<String>, PoolError> {
        let (_, record) = self
            .launcher()
            .recorded_host(&instance.control_channel_uri)?;
        record.start.stale_for(spec)
    }

    /// Stops hosts on this account that no session needs any more. An OAuth account serves one host at a time, so a leftover would keep every other agent out.
    pub(super) async fn retire_leftovers(&self, account_key: &str) {
        if !self.per_agent() {
            return;
        }
        let idle = match self.launcher().idle_hosts(account_key) {
            Ok(idle) => idle,
            Err(error) => {
                tracing::warn!(code = "opencode_leftover_hosts_unknown", %error, "cannot look for idle opencode hosts");
                return;
            }
        };
        for IdleHost { slot, uri } in idle {
            let lock = self.slot_lock(&slot);
            // Whoever holds it is starting or ending that host.
            let Ok(_guard) = lock.try_lock() else {
                continue;
            };
            self.retire(&slot, &uri).await;
        }
    }

    /// Stops the host at `uri` if nothing needs it, and says whether an idle one is left running. The caller holds the slot's lock.
    async fn retire(&self, slot: &str, uri: &str) -> bool {
        let retired = match self.supervisor.retire_detached_if_idle(slot, uri).await {
            Ok(Retired::Busy) => Ok(Retired::Busy),
            Ok(retired) => {
                self.drop_stream(uri);
                self.launcher().settle_exited(uri).map(|()| retired)
            }
            Err(error) => Err(error),
        };
        match retired {
            Ok(retired) => {
                tracing::info!(%uri, ?retired, "looked whether an opencode host is still needed");
                false
            }
            Err(error) => {
                tracing::warn!(code = "idle_host_not_stopped", %uri, %error, "no session needs this opencode host, but its teardown failed; the account's next launch tries again");
                true
            }
        }
    }

    /// Ends a proven unbind. The unbind stands whatever becomes of the host: `Unbound` says that the host may still run.
    pub(super) async fn after_unbind(
        &self,
        slot: &str,
        uri: &str,
        oauth: bool,
    ) -> TerminateOutcome {
        match (self.per_agent() || oauth) && self.retire(slot, uri).await {
            true => TerminateOutcome::Unbound,
            false => TerminateOutcome::NotRunning,
        }
    }

    /// Terminate for a session this daemon holds no live object for.
    pub(super) async fn terminate_unattached(
        &self,
        launch: &SessionLaunch,
    ) -> Result<TerminateOutcome, PoolError> {
        let launcher = self.launcher();
        let recorded = launch.control_channel_uri.as_deref().and_then(|uri| {
            let (_, instance_id) = parse_host_uri(uri)?;
            let (dir, record) = launcher.recorded_host(uri).ok()?;
            Some((uri, instance_id, dir, record))
        });
        let Some((uri, instance_id, dir, record)) = recorded else {
            return terminate_detached(&self.supervisor, launch, "opencode").await;
        };
        let slot = self.host_slot_for_record(&record);
        let lock = self.slot_lock(&slot);
        let _guard = lock.lock().await;
        let named = |held: &StoredBinding| binding_matches_launch(held, uri, launch);
        // A host that was stopped, or died, no longer answers, but its records still do.
        let proven = launcher.recorded_unbind(&dir, named)
            || (launcher.process_gone(&record) && launcher.mark_unbound(&dir, named)?);
        if !proven {
            terminate_detached(&self.supervisor, launch, "opencode").await?;
        }
        let oauth = match &record.account_home {
            // An unreadable lease counts, so that the teardown reports it.
            Some(account_home) => !matches!(
                launcher.oauth_leases.lease_record_for_runtime(
                    account_home,
                    &record.runtime_home,
                    &instance_id,
                    record.launcher.as_ref(),
                ),
                Ok(None)
            ),
            None => false,
        };
        Ok(self.after_unbind(&slot, uri, oauth).await)
    }

    /// Frees the host from a launch that provably created no session; its open binding would keep the host busy for ever.
    pub(super) async fn settle_launch(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
        launched: Result<SessionLaunch, PoolError>,
    ) -> Result<SessionLaunch, PoolError> {
        let refused = matches!(
            launched,
            Err(PoolError::LaunchRefused(_) | PoolError::NeverRan(_))
        );
        let uri = binding.control_channel_uri.as_deref();
        let Some(uri) = uri.filter(|_| refused) else {
            return launched;
        };
        let slot = self.host_slot(key);
        let lock = self.slot_lock(&slot);
        let _guard = lock.lock().await;
        let attached = self
            .shared
            .sessions
            .lock()
            .values()
            .any(|session| session.binding == *binding);
        if attached {
            return launched;
        }
        let launcher = self.launcher();
        let given_up = launcher.recorded_host(uri).and_then(|(dir, _)| {
            launcher.mark_unbound(&dir, |held| SessionBinding::from(held.clone()) == *binding)
        });
        match given_up {
            Ok(true) if self.per_agent() => {
                self.retire(&slot, uri).await;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(code = "opencode_refused_binding_kept", %uri, %error, "a refused launch left its binding open, which keeps its host running");
            }
        }
        launched
    }
}

#[cfg(all(test, unix))]
#[path = "lifecycle_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "older_login_tests.rs"]
mod older_login_tests;
