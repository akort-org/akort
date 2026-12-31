//! Picking a host for a launch, and stopping one that no session needs.

use super::*;

impl CodexAppServer {
    /// The slot's host, started on the folders as they are now and reserved for this launch.
    pub(super) async fn host_for_launch(
        &self,
        slot: &str,
        spec: &LaunchSpec,
    ) -> Result<Arc<HostInstance<CodexHost>>, PoolError> {
        let launcher = self.supervisor.launcher();
        let running = self.supervisor.ensure(slot).await?;
        // Before the reservation, which would itself make the host busy.
        if let Some(reason) = launcher.stale_host(&running.handle.dirs.meta, spec)? {
            let uri = &running.control_channel_uri;
            let retired = self.supervisor.retire_if_idle(slot, uri).await?;
            if retired == Retired::Busy {
                return Err(PoolError::LaunchRefused(format!(
                    "codex: this agent's host is still in use and cannot serve this launch: {reason}"
                )));
            }
            tracing::info!(slot, %uri, %reason, ?retired, "a codex host was started on other folders; replacing it");
        }
        drop(running);
        let instance = self
            .supervisor
            .ensure_for_launch(slot, &spec.ticket)
            .await?;
        match launcher.stale_host(&instance.handle.dirs.meta, spec)? {
            None => Ok(instance),
            Some(reason) => Err(PoolError::LaunchRefused(format!(
                "codex: another launch of this agent started its host at the same time: {reason}"
            ))),
        }
    }

    /// Terminate for a session this daemon holds no live object for.
    pub(super) async fn terminate_unattached(
        &self,
        launch: &SessionLaunch,
    ) -> Result<TerminateOutcome, PoolError> {
        // Detached teardown masks connect errors as unproven, so a host without the transport says so first.
        transport::supported()?;
        let launcher = self.supervisor.launcher();
        let located = launch
            .control_channel_uri
            .as_deref()
            .and_then(|uri| Some((uri, launcher.locate(uri).ok()?)));
        let outcome = match &located {
            Some((uri, dirs))
                if matches!(
                    launcher.verify_reattach_dir(dirs, None),
                    Err(PoolError::LaunchRefused(_))
                ) =>
            {
                launcher
                    .retire_detached_unverified_binding(
                        uri,
                        &launch.session_bind_token,
                        &launch.external_session_id,
                    )
                    .await?
            }
            // A host retired after the unbind no longer answers, but its record still does.
            Some((uri, dirs)) if recorded_unbind(&dirs.meta, uri, &launch.session_bind_token) => {
                TerminateOutcome::NotRunning
            }
            _ => terminate_detached(&self.supervisor, launch, "codex").await?,
        };
        // A reattach that raced this unbind may have published the session after it was looked up.
        let raced = self.sessions.lock().remove(&launch.session_bind_token);
        if let Some(session) = raced {
            self.detach(&session, "codex session terminated");
        }
        if let Some((uri, _)) = located {
            let retired = match launcher.recorded_host(uri) {
                Ok(record) => {
                    self.supervisor
                        .retire_detached_if_idle(&record.slot(), uri)
                        .await
                }
                Err(error) => Err(error),
            };
            report_retired(uri, retired);
        }
        Ok(outcome)
    }
}

/// Logs what became of an unbound session's host. A failure never undoes the unbind, which is already proven.
pub(super) fn report_retired(uri: &str, retired: Result<Retired, PoolError>) {
    match retired {
        Ok(retired) => {
            tracing::info!(%uri, ?retired, "a codex session was unbound from its host");
        }
        Err(error) => {
            tracing::warn!(
                code = "idle_host_not_stopped",
                %uri,
                %error,
                "a codex session is gone, but its host could not be stopped and may still run"
            );
        }
    }
}

fn recorded_unbind(meta: &Path, uri: &str, session_bind_token: &str) -> bool {
    match Bindings(meta).read(session_bind_token) {
        Ok(record) => record.is_some_and(|record| {
            record.unbound
                && record.session_bind_token == session_bind_token
                && record.control_channel_uri.as_deref() == Some(uri)
        }),
        Err(error) => {
            tracing::warn!(code = "codex_binding_record_unreadable", %uri, %error, "asking the host instead");
            false
        }
    }
}
