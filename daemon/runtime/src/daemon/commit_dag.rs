use std::sync::atomic::Ordering;

use akort_daemon_authz::authz::ActorKind;
use akort_proto::v1;
use tonic::Status;

use super::{
    AGENT_NOT_ADMITTING, Actor, AkortDaemon, DRAINING_FOR_UPDATE, admitted_while_draining,
};
use crate::error::DaemonError;
use crate::plan_engine::{self, commit_dag::CommitDagOutcome};
use crate::storage::{self, CommandEnvelope};

impl AkortDaemon {
    /// Evaluates (`dry_run`) or atomically commits a plan DAG through `Writer::command_checked_with_post_receipt`.
    pub async fn commit_dag(
        &self,
        actor: &Actor,
        input: plan_engine::commit_dag::CommitDagInput,
    ) -> Result<plan_engine::commit_dag::CommitDagOutcome, DaemonError> {
        use plan_engine::commit_dag::{
            COMMIT_DAG_METHOD, CommitDagRejected, authorize_commit_dag, canonical_request_bytes,
            evaluate_dry_run, execute_commit_dag,
        };
        if input.dry_run {
            let actor = actor.clone();
            let clock = self.clock.clone();
            return self
                .read_snapshot(
                    move |state, sql| {
                        let now_ms = clock.now().timestamp_millis();
                        evaluate_dry_run(Some(sql), state, &actor, &input, now_ms)
                    },
                    |outcome, _| Ok(outcome),
                )
                .await;
        }
        if actor.device.is_empty() {
            return Ok(CommitDagOutcome::Rejected(CommitDagRejected::simple(
                &input,
                v1::IssueCode::PermissionDenied,
                None,
                "authenticated device_id is required",
            )));
        }
        if input.client_request_id.is_empty() {
            return Ok(CommitDagOutcome::Rejected(CommitDagRejected::simple(
                &input,
                v1::IssueCode::InvalidArgument,
                None,
                "client_request_id is required",
            )));
        }
        if self.is_draining_for_update() && !admitted_while_draining(COMMIT_DAG_METHOD, actor) {
            return Err(DaemonError::Invalid(DRAINING_FOR_UPDATE.into()));
        }
        let request_bytes = canonical_request_bytes(&input)?;
        let owner_epoch = match &actor.kind {
            ActorKind::Agent { owner_epoch, .. } => *owner_epoch,
            _ => 0,
        };
        let target = v1::Target {
            environment_id: self.store.env.clone(),
            mission_id: Some(input.mission_id.clone()),
            owner_epoch,
            ..Default::default()
        };
        let envelope = CommandEnvelope {
            method: COMMIT_DAG_METHOD,
            actor: actor.principal.clone(),
            sender: actor.kind.clone(),
            device: actor.device.clone(),
            request_id: input.client_request_id.clone(),
            target: Some(target),
            request: request_bytes,
            redacted_request: None,
        };
        let actor_for_guard = actor.clone();
        let mission_for_guard = input.mission_id.clone();
        let clock_for_guard = self.clock.clone();
        let guard: storage::PreReplayGuard = Box::new(move |sql, state| {
            authorize_commit_dag(
                Some(sql),
                state,
                &actor_for_guard,
                &mission_for_guard,
                clock_for_guard.now().timestamp_millis(),
            )
            .map_err(|(_, msg)| Status::permission_denied(msg))?;
            if let ActorKind::Agent { agent_id, .. } = &actor_for_guard.kind
                && akort_daemon_mission::harness::session_store::admission_for(sql, agent_id)
                    != akort_daemon_mission::harness::session_store::Admission::Admit
            {
                return Err(Status::unavailable(AGENT_NOT_ADMITTING));
            }
            Ok(())
        });
        let drain_admitted = admitted_while_draining(COMMIT_DAG_METHOD, actor);
        let draining = self.draining_for_update.clone();
        let actor_for_decide = actor.clone();
        let clock_for_decide = self.clock.clone();
        let env_for_outcome = self.store.env.clone();
        self.store
            .run(move |writer| {
                let outcome_slot = std::cell::RefCell::new(None::<CommitDagOutcome>);
                let result = writer.command_checked_with_post_receipt(
                    &envelope,
                    Some(guard),
                    |_sql, _state| {
                        if !drain_admitted && draining.load(Ordering::Acquire) {
                            return Err(Status::unavailable(DRAINING_FOR_UPDATE));
                        }
                        Ok(())
                    },
                    |tx| match execute_commit_dag(
                        tx,
                        &actor_for_decide,
                        &input,
                        clock_for_decide.now().timestamp_millis(),
                    ) {
                        Ok((accepted, committed)) => {
                            *outcome_slot.borrow_mut() =
                                Some(CommitDagOutcome::Accepted(committed));
                            Ok(accepted)
                        }
                        Err((rejection, rejected)) => {
                            *outcome_slot.borrow_mut() =
                                Some(CommitDagOutcome::Rejected(*rejected));
                            Err(rejection)
                        }
                    },
                    |sql, receipt| {
                        let rejected_phase =
                            receipt.phase == Some(v1::ReceiptPhase::Rejected as i32);
                        let mut slot = outcome_slot.borrow_mut();
                        if rejected_phase
                            && matches!(slot.as_ref(), Some(CommitDagOutcome::Accepted(_)))
                        {
                            *slot = Some(CommitDagOutcome::Rejected(
                                CommitDagRejected::from_replayed_receipt(&input, receipt),
                            ));
                        }
                        if let Some(outcome) = slot.as_ref() {
                            let encoded = serde_json::to_string(outcome)?;
                            storage::write_commit_dag_outcome(
                                sql,
                                &envelope.actor,
                                &env_for_outcome,
                                &envelope.request_id,
                                &envelope.device,
                                &encoded,
                            )?;
                        }
                        Ok(())
                    },
                )?;
                match result {
                    Err(status) if status.code() == tonic::Code::PermissionDenied => {
                        Ok(CommitDagOutcome::Rejected(CommitDagRejected::simple(
                            &input,
                            v1::IssueCode::PermissionDenied,
                            None,
                            status.message(),
                        )))
                    }
                    Err(status) => Err(DaemonError::Invalid(status.message().to_owned())),
                    Ok(receipt) => {
                        if let Some(outcome) = outcome_slot.into_inner() {
                            return Ok(outcome);
                        }
                        if receipt.committed_at.is_none() {
                            return Ok(CommitDagOutcome::Rejected(
                                CommitDagRejected::from_replayed_receipt(&input, &receipt),
                            ));
                        }
                        let encoded = storage::read_commit_dag_outcome(
                            writer.conn(),
                            &envelope.actor,
                            writer.env(),
                            &envelope.request_id,
                            &envelope.device,
                        )?;
                        replayed_outcome(encoded.as_deref(), &envelope, writer.env())
                    }
                }
            })
            .await?
    }
}

/// Every committed receipt has an outcome row from its own transaction, so a missing or undecodable one is corruption.
fn replayed_outcome(
    encoded: Option<&str>,
    envelope: &CommandEnvelope,
    environment_id: &str,
) -> Result<CommitDagOutcome, DaemonError> {
    let corrupt = |cause: String| {
        tracing::error!(
            code = "commit_dag_outcome_corrupt",
            actor = %envelope.actor,
            device = %envelope.device,
            environment_id,
            request_id = %envelope.request_id,
            %cause,
            "a committed commit_dag receipt has no readable outcome; its replay is refused"
        );
        DaemonError::Corrupt(format!(
            "commit_dag outcome of request {}: {cause}",
            envelope.request_id
        ))
    };
    let encoded = encoded.ok_or_else(|| corrupt("the row is missing".into()))?;
    // Never the error's own text: it can quote stored values.
    let mut outcome = serde_json::from_str::<CommitDagOutcome>(encoded).map_err(|error| {
        corrupt(format!(
            "malformed JSON ({:?}) at line {} column {}",
            error.classify(),
            error.line(),
            error.column()
        ))
    })?;
    if let CommitDagOutcome::Accepted(committed) = &mut outcome {
        committed.replayed = true;
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope() -> CommandEnvelope {
        CommandEnvelope {
            method: plan_engine::commit_dag::COMMIT_DAG_METHOD,
            actor: "owner".into(),
            sender: ActorKind::Owner,
            device: "device".into(),
            request_id: "req-lost".into(),
            target: None,
            request: Vec::new(),
            redacted_request: None,
        }
    }

    #[test]
    fn a_replay_without_a_readable_outcome_row_is_corrupt() {
        for encoded in [None, Some("{}")] {
            let refused = replayed_outcome(encoded, &envelope(), "env");
            assert!(
                matches!(&refused, Err(DaemonError::Corrupt(cause)) if cause.contains("req-lost")),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn an_undecodable_outcome_error_never_quotes_the_stored_value() {
        const SECRET: &str = "sk-ant-secret-0123456789";
        let stored = format!(r#"{{"status":"{SECRET}"}}"#);
        let raw = serde_json::from_str::<CommitDagOutcome>(&stored).expect_err("unknown status");
        assert!(raw.to_string().contains(SECRET), "serde quotes the value");

        let refused = replayed_outcome(Some(&stored), &envelope(), "env").expect_err("corrupt");
        assert!(matches!(refused, DaemonError::Corrupt(_)), "{refused:?}");
        let text = format!("{refused} {refused:?}");
        assert!(text.contains("malformed JSON (Data) at line 1"), "{text}");
        assert!(!text.contains(SECRET), "{text}");
    }
}
