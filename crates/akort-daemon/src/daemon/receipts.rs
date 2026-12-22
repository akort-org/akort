use akort_proto::v1;
use tonic::Status;

use super::{Actor, AkortDaemon};
use crate::authz::{self, ActorKind};
use crate::error::DaemonError;
use crate::storage;

impl AkortDaemon {
    pub async fn get_receipt(
        &self,
        actor: &Actor,
        query: v1::ReceiptQuery,
    ) -> Result<v1::ReceiptLookup, Status> {
        if matches!(actor.kind, ActorKind::Bridge { .. }) {
            return Err(Status::permission_denied(
                "bridge credential is limited to local browser RPCs",
            ));
        }
        if actor.device.is_empty() {
            return Err(Status::unauthenticated(
                "authenticated device_id is required",
            ));
        }
        self.verify_actor_active(actor).await?;
        if query.device_id.is_empty() {
            return Err(Status::invalid_argument("device_id is required"));
        }
        if query.device_id != actor.device {
            return Err(Status::permission_denied(
                "cross-device receipt access denied",
            ));
        }
        if self.is_device_revoked(&query.device_id) {
            return Err(Status::permission_denied("device revoked"));
        }
        if query.environment_id != self.store.env {
            return Err(Status::not_found("environment is not served by this host"));
        }
        let env = self.store.env.clone();
        let principal = actor.principal.clone();
        let device = actor.device.clone();
        let request_id = query.client_request_id.clone();
        let actor_for_sql = actor.clone();
        let (found, role) = self
            .store
            .read_sql(move |conn| {
                let mut role = None;
                if let ActorKind::Agent {
                    token_id,
                    agent_id,
                    role_key,
                    mission_id,
                    owner_epoch,
                    pin_generation,
                } = &actor_for_sql.kind
                {
                    let active = authz::check_agent_token_unrevoked_sql(
                        conn,
                        token_id,
                        agent_id,
                        role_key,
                        mission_id,
                        *owner_epoch,
                        *pin_generation,
                    )?;
                    if !active {
                        return Ok(Err(Status::permission_denied(
                            "agent token revoked or inactive",
                        )));
                    }
                    role = authz::effective_role_class(conn, role_key);
                }
                Ok(Ok((
                    storage::lookup_receipt(conn, &principal, &device, &env, &request_id)?,
                    role,
                )))
            })
            .await??;
        self.read(|state| {
            if let ActorKind::Agent {
                agent_id,
                role_key,
                mission_id,
                owner_epoch,
                pin_generation,
                ..
            } = &actor.kind
            {
                authz::verify_agent_state_fences(
                    state,
                    agent_id,
                    role_key,
                    role,
                    mission_id,
                    *owner_epoch,
                    *pin_generation,
                )?;
            }
            Ok::<_, Status>(())
        })?;
        Ok(v1::ReceiptLookup {
            lookup: Some(match found {
                Some(receipt) => v1::receipt_lookup::Lookup::Receipt(receipt),
                None => v1::receipt_lookup::Lookup::Absent(v1::ReceiptAbsent {
                    client_request_id: query.client_request_id,
                }),
            }),
        })
    }

    /// True when `actor` already holds a receipt for `client_request_id`, so a replay skips admission IO.
    pub(crate) async fn has_receipt_for_request(
        &self,
        actor: &Actor,
        client_request_id: &str,
    ) -> Result<bool, DaemonError> {
        let (principal, device) = (actor.principal.clone(), actor.device.clone());
        let (env, request_id) = (self.store.env.clone(), client_request_id.to_owned());
        self.store
            .read_sql(move |conn| {
                use rusqlite::OptionalExtension;
                Ok(conn
                    .query_row(
                        "SELECT 1 FROM receipts WHERE actor = ?1 AND environment_id = ?2 AND client_request_id = ?3 AND (provenance_unknown = 1 OR device_id = ?4) LIMIT 1",
                        rusqlite::params![principal, env, request_id, device],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some())
            })
            .await
    }
}
