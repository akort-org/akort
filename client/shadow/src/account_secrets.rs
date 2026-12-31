//! `StoreAccountSecret` in shadow mode: validates cheaply and returns the daemon's ref without storing the key.

use super::Shared;
use crate::{ClientError, v1};

const MAX_SECRET_BYTES: usize = 4096;

fn single_component(value: &str) -> bool {
    let mut components = std::path::Path::new(value).components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(part)), None) if part == value
    )
}

fn validate_secret(secret: &[u8]) -> Result<(), ClientError> {
    if secret.is_empty() || secret.len() > MAX_SECRET_BYTES {
        return Err(ClientError::InvalidArgument(format!(
            "secret must be 1 to {MAX_SECRET_BYTES} bytes"
        )));
    }
    let printable = secret.iter().all(|byte| matches!(byte, b' '..=b'~'));
    if !printable || secret.starts_with(b" ") || secret.ends_with(b" ") {
        return Err(ClientError::InvalidArgument(
            "secret must be printable ASCII without spaces or line breaks around it".into(),
        ));
    }
    Ok(())
}

fn issued_ref(provider: &str, source_id: &str, kind: v1::AccountSecretKind) -> String {
    match kind {
        v1::AccountSecretKind::Management => {
            format!("vault:akort/account/{provider}/{source_id}/api-key")
        }
        v1::AccountSecretKind::Client => {
            format!("vault:akort/account/{provider}/{source_id}/client-key/a")
        }
    }
}

impl Shared {
    pub(crate) fn store_account_secret(
        &self,
        req: v1::StoreAccountSecretRequest,
    ) -> Result<v1::StoreAccountSecretResponse, ClientError> {
        self.require_owner("StoreAccountSecretRequest")?;
        let kind = req
            .kind
            .and_then(|kind| v1::AccountSecretKind::try_from(kind).ok())
            .ok_or_else(|| {
                ClientError::InvalidArgument(
                    "kind must name the management or the client key".into(),
                )
            })?;
        if !single_component(&req.provider_key) {
            return Err(ClientError::InvalidArgument(
                "provider_key must be a single path component".into(),
            ));
        }
        if !single_component(&req.source_id) {
            return Err(ClientError::InvalidArgument(
                "source_id must be a single path component".into(),
            ));
        }
        validate_secret(&req.secret)?;
        Ok(v1::StoreAccountSecretResponse {
            secret_ref: issued_ref(&req.provider_key, &req.source_id, kind),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ShadowBackend;
    use crate::client::AkortClient;

    fn req(kind: Option<i32>, secret: &[u8]) -> v1::StoreAccountSecretRequest {
        v1::StoreAccountSecretRequest {
            provider_key: "claude".into(),
            source_id: "acct-1".into(),
            kind,
            secret: secret.to_vec(),
        }
    }

    #[tokio::test]
    async fn issues_deterministic_refs_for_management_and_client_keys() {
        let (backend, _) = ShadowBackend::atlas();
        let mgmt = backend
            .store_account_secret(req(
                Some(v1::AccountSecretKind::Management as i32),
                b"mgmt-key-1",
            ))
            .await
            .expect("management");
        assert_eq!(mgmt.secret_ref, "vault:akort/account/claude/acct-1/api-key");

        let client = backend
            .store_account_secret(req(
                Some(v1::AccountSecretKind::Client as i32),
                b"client-key-1",
            ))
            .await
            .expect("client");
        assert_eq!(
            client.secret_ref,
            "vault:akort/account/claude/acct-1/client-key/a"
        );
    }

    #[tokio::test]
    async fn rejects_bad_kind_and_bad_secrets() {
        let (backend, _) = ShadowBackend::atlas();
        let valid_kind = Some(v1::AccountSecretKind::Client as i32);
        let long = vec![b'a'; MAX_SECRET_BYTES + 1];
        for bad in [
            req(None, b"ok"),
            req(Some(99), b"ok"),
            req(valid_kind, b""),
            req(valid_kind, &long),
            req(valid_kind, b" leading"),
            req(valid_kind, b"trailing "),
            req(valid_kind, b"line\nbreak"),
        ] {
            assert!(
                matches!(
                    backend.store_account_secret(bad).await,
                    Err(ClientError::InvalidArgument(_))
                ),
                "expected InvalidArgument"
            );
        }
    }
}
