use akort_daemon_authz::authz::{self, ActorKind, UnknownBridge};
use akort_proto::v1;
use tonic::Status;

use super::{Actor, AkortDaemon};
use crate::error::DaemonError;
use crate::state::DaemonState;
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
        let (reader, env, now_ms) = (
            actor.clone(),
            self.store.env.clone(),
            self.now().timestamp_millis(),
        );
        let request_id = query.client_request_id.clone();
        let authorized = move |state: &DaemonState, sql: &rusqlite::Connection| {
            authz::verify_actor_active_at(
                sql,
                state,
                &reader,
                now_ms,
                UnknownBridge::Unauthenticated,
            )?;
            if query.device_id.is_empty() {
                return Err(Status::invalid_argument("device_id is required"));
            }
            if query.device_id != reader.device {
                return Err(Status::permission_denied(
                    "cross-device receipt access denied",
                ));
            }
            if query.environment_id != env {
                return Err(Status::not_found("environment is not served by this host"));
            }
            Ok((reader, query))
        };
        let found = self
            .read_snapshot(authorized, |authorized, sql| {
                let (reader, query) = match authorized {
                    Ok(authorized) => authorized,
                    Err(status) => return Ok(Err(status)),
                };
                storage::lookup_receipt(
                    sql,
                    &reader.principal,
                    &reader.device,
                    &query.environment_id,
                    &query.client_request_id,
                )
                .map(Ok)
            })
            .await??;
        Ok(v1::ReceiptLookup {
            lookup: Some(match found {
                Some(receipt) => v1::receipt_lookup::Lookup::Receipt(receipt),
                None => v1::receipt_lookup::Lookup::Absent(v1::ReceiptAbsent {
                    client_request_id: request_id,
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
                        "SELECT 1 FROM receipts
                         WHERE actor = ?1 AND device_id = ?2 AND environment_id = ?3 AND client_request_id = ?4",
                        rusqlite::params![principal, device, env, request_id],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some())
            })
            .await
    }
}
