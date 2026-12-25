//! The route endpoint an account is reached at: a `--route-endpoint` flag, else the address of an owner-added keyless local endpoint.

use rusqlite::Connection;

use super::{AccountError, AccountSource, Binding, is_managed_source, list};
use crate::state::{AccountEndpoint, AccountMeta};

const PROVIDER: &str = "local_v1";

/// The owner-added local endpoints, whose rows keep the owner's own address even while a flag overrides it.
pub fn managed_endpoint_rows(sql: &Connection) -> Result<Vec<AccountSource>, AccountError> {
    let mut rows = list(sql, PROVIDER)?;
    rows.retain(is_managed_source);
    Ok(rows)
}

/// The endpoint `row` routes to; a flag always wins, and a row that cannot be used says why in the log, never its address.
pub fn route_endpoint(
    flag: Option<&AccountEndpoint>,
    row: &AccountSource,
) -> Option<AccountEndpoint> {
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
    if row.provider != PROVIDER || !row.enabled || !is_managed_source(row) {
        return None;
    }
    if secret_ref.is_some() {
        tracing::warn!(
            code = "local_endpoint_key_unsupported",
            account_id = %row.account_id,
            "a local endpoint with a stored key is not routed; add it without a key or name it with --route-endpoint"
        );
        return None;
    }
    if let Err(reason) = akort_daemon_kernel::net::local_v1_uri(base_url, "models") {
        tracing::warn!(
            code = "local_endpoint_address_refused",
            account_id = %row.account_id,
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
            generation: 1,
            label: String::new(),
        }
    }

    #[test]
    fn only_an_enabled_keyless_managed_row_with_a_flag_grade_address_routes() {
        let url = "http://127.0.0.1:9/v1";
        let routed = |row: &AccountSource| route_endpoint(None, row).map(|endpoint| endpoint.url);
        assert_eq!(routed(&row(url, None)).as_deref(), Some(url), "as typed");
        assert_eq!(routed(&row(url, Some("vault:local_v1/gpu"))), None);
        let changed = [
            AccountSource {
                enabled: false,
                ..row(url, None)
            },
            AccountSource {
                provider: "codex".into(),
                ..row(url, None)
            },
            AccountSource {
                provider_account_id: "legacy:gpu".into(),
                ..row(url, None)
            },
        ];
        assert!(changed.iter().all(|row| routed(row).is_none()));
        for refused in [
            "http://gpu.example",
            "http://localhost:9",
            "https://user:pw@gpu.example",
            "https://gpu.example?key=1",
        ] {
            assert_eq!(routed(&row(refused, None)), None, "{refused}");
        }
        let flag = AccountEndpoint {
            url: "https://flag.example".into(),
            secret: None,
        };
        for row in [row(url, None), row(url, Some("vault:local_v1/gpu"))] {
            assert_eq!(route_endpoint(Some(&flag), &row), Some(flag.clone()));
        }
    }

    #[test]
    fn only_a_changed_endpoint_bumps_the_probe_epoch() {
        let mut meta = AccountMeta::default();
        let endpoint = route_endpoint(None, &row("https://gpu.example", None));
        assert!(set_route_endpoint(&mut meta, endpoint.clone()));
        assert!(!set_route_endpoint(&mut meta, endpoint));
        assert_eq!(meta.probe_epoch, 1);
        assert!(set_route_endpoint(&mut meta, None));
        assert_eq!((meta.endpoint, meta.probe_epoch), (None, 2));
    }
}
