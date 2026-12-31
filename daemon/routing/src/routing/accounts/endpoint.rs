//! The one Local /v1 endpoint an account is reached at: its `--route-endpoint` flag, else its row's own keyless address.

use akort_accounts::endpoint_uri::local_v1_uri;

use super::{AccountError, AccountSource, Binding, NewAccount};
use crate::state::{AccountEndpoint, AccountMeta};
use crate::storage::Tx;

/// The only `account_sources.provider` that is reached at an endpoint.
pub const PROVIDER: &str = "local_v1";

/// An account id that a flag may name, as a log or error may show it: a pasted URL can pass for an id, and it may hold a credential.
pub fn shown_flag_id(account_id: &str) -> &str {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_');
    match account_id.bytes().all(plain) {
        true => account_id,
        false => "<id not shown>",
    }
}

/// Refuses a local endpoint address that could never route.
pub fn ensure_usable_address(account: &NewAccount) -> Result<(), AccountError> {
    let Binding::Custom { base_url, .. } = &account.binding else {
        return Ok(());
    };
    if account.provider != PROVIDER {
        return Ok(());
    }
    local_v1_uri(base_url, "models")
        .map(drop)
        .map_err(|reason| {
            tracing::warn!(
                code = "local_endpoint_address_refused",
                account_id = shown_flag_id(&account.account_id),
                %reason,
                "a local endpoint was not saved: its address could never be routed"
            );
            AccountError::Invalid {
                field: "base_url",
                reason,
            }
        })
}

/// Refuses to add an account of another provider under an id that a recorded `--route-endpoint` flag names.
pub fn ensure_flag_fits(tx: &Tx, account_id: &str, provider: &str) -> Result<(), AccountError> {
    if provider == PROVIDER || !tx.internal_ref().route_endpoints.contains_key(account_id) {
        return Ok(());
    }
    tracing::warn!(
        code = "route_endpoint_wrong_provider",
        account_id = shown_flag_id(account_id),
        provider,
        "an account was not added: --route-endpoint names its id, but only a Local /v1 account takes an endpoint"
    );
    Err(AccountError::Invalid {
        field: "account_id",
        reason: "is named by --route-endpoint, which only fits a Local /v1 account".into(),
    })
}

/// The endpoint `row` is reached at now; an address of its own that cannot be used says why in the log, never itself.
pub fn resolve_endpoint(
    flag: Option<&AccountEndpoint>,
    row: &AccountSource,
) -> Option<AccountEndpoint> {
    if row.provider != PROVIDER || !row.enabled {
        return None;
    }
    if let Some(flag) = flag {
        return Some(flag.clone());
    }
    let Binding::Custom {
        base_url,
        secret_ref,
    } = &row.binding
    else {
        return None;
    };
    if secret_ref.is_some() {
        tracing::warn!(
            code = "local_endpoint_key_unsupported",
            account_id = shown_flag_id(&row.account_id),
            "a local endpoint with a stored key is not routed; add it without a key or name it with --route-endpoint"
        );
        return None;
    }
    if let Err(reason) = local_v1_uri(base_url, "models") {
        tracing::warn!(
            code = "local_endpoint_address_refused",
            account_id = shown_flag_id(&row.account_id),
            %reason,
            "a local endpoint is not routed: its address breaks the --route-endpoint rules"
        );
        return None;
    }
    Some(AccountEndpoint {
        url: base_url.clone(),
        secret: None,
    })
}

/// Stores the endpoint; a change bumps `probe_epoch`, so a probe of the old address proves nothing. Returns whether it changed.
pub fn set_route_endpoint(meta: &mut AccountMeta, endpoint: Option<AccountEndpoint>) -> bool {
    if meta.endpoint == endpoint {
        return false;
    }
    meta.endpoint = endpoint;
    meta.probe_epoch += 1;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{DaemonState, SecretRef};
    use crate::storage::run_detached;

    fn row(base_url: &str, secret_ref: Option<&str>) -> AccountSource {
        AccountSource {
            account_id: "gpu".into(),
            provider: PROVIDER.into(),
            provider_account_id: "own".into(),
            priority: 0,
            enabled: true,
            binding: Binding::Custom {
                base_url: base_url.into(),
                secret_ref: secret_ref.map(str::to_owned),
            },
            client_secret_ref: None,
            generation: 1,
            label: String::new(),
        }
    }

    #[test]
    fn only_an_enabled_keyless_local_row_with_a_flag_grade_address_routes_by_itself() {
        let url = "http://127.0.0.1:9/v1";
        let routed = |row: &AccountSource| resolve_endpoint(None, row).map(|endpoint| endpoint.url);
        assert_eq!(routed(&row(url, None)).as_deref(), Some(url), "as typed");
        assert_eq!(routed(&row(url, Some("vault:local_v1/gpu"))), None);
        for refused in [
            "http://gpu.example",
            "http://localhost:9",
            "https://user:pw@gpu.example",
            "https://gpu.example?key=1",
        ] {
            assert_eq!(routed(&row(refused, None)), None, "{refused}");
        }
    }

    #[test]
    fn a_flag_overrides_the_address_of_an_enabled_local_row_only() {
        let url = "http://127.0.0.1:9/v1";
        let flag = AccountEndpoint {
            url: "https://flag.example".into(),
            secret: Some(SecretRef::Env("GPU_KEY".into())),
        };
        for row in [row(url, None), row(url, Some("vault:local_v1/gpu"))] {
            assert_eq!(resolve_endpoint(Some(&flag), &row), Some(flag.clone()));
        }
        let disabled = AccountSource {
            enabled: false,
            ..row(url, None)
        };
        let codex = AccountSource {
            provider: "codex".into(),
            ..row(url, None)
        };
        for row in [disabled, codex] {
            assert_eq!(resolve_endpoint(Some(&flag), &row), None);
            assert_eq!(resolve_endpoint(None, &row), None);
        }
    }

    #[test]
    fn only_a_plain_flag_id_is_shown() {
        for plain in ["GPU-West", "gpu.west", "gpu_1"] {
            assert_eq!(shown_flag_id(plain), plain);
        }
        for pasted in ["owner:pw@gpu.example?x", "pw@gpu", "a b", "a\nb", "gpü"] {
            assert_eq!(shown_flag_id(pasted), "<id not shown>", "{pasted}");
        }
    }

    #[test]
    fn a_flagged_id_takes_only_a_local_account() {
        let mut state = DaemonState::default();
        let flag = AccountEndpoint {
            url: "https://flag.example".into(),
            secret: None,
        };
        state.internal.route_endpoints.insert("gpu".into(), flag);
        run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            assert!(ensure_flag_fits(tx, "gpu", PROVIDER).is_ok());
            assert!(ensure_flag_fits(tx, "other", "codex").is_ok());
            let refused = ensure_flag_fits(tx, "gpu", "codex").unwrap_err();
            assert!(
                matches!(
                    refused,
                    AccountError::Invalid {
                        field: "account_id",
                        ..
                    }
                ),
                "{refused}"
            );
            assert!(!refused.to_string().contains("flag.example"), "{refused}");
            Ok(())
        })
        .unwrap()
        .unwrap();
    }

    #[test]
    fn only_a_changed_endpoint_bumps_the_probe_epoch() {
        let mut meta = AccountMeta::default();
        let endpoint = resolve_endpoint(None, &row("https://gpu.example", None));
        assert!(set_route_endpoint(&mut meta, endpoint.clone()));
        assert!(!set_route_endpoint(&mut meta, endpoint));
        assert_eq!(meta.probe_epoch, 1);
        assert!(set_route_endpoint(&mut meta, None));
        assert_eq!((meta.endpoint, meta.probe_epoch), (None, 2));
    }
}
