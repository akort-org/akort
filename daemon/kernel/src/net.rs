use std::sync::Arc;

use http::Uri;

/// A rustls client config over the webpki roots plus `extra_der`; the error names the first unusable extra root.
// rustls deprecates the ring provider constructor only for lacking post-quantum groups, which ring cannot offer.
#[allow(deprecated)]
#[doc(hidden)]
pub fn tls_client_config(extra_der: &[Vec<u8>]) -> (rustls::ClientConfig, Option<String>) {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut error = None;
    for (index, der) in extra_der.iter().enumerate() {
        if let Err(err) = roots.add(rustls::pki_types::CertificateDer::from(der.clone())) {
            error.get_or_insert(format!(
                "extra root certificate #{index} is unusable: {err}"
            ));
        }
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("ring supports the default protocol versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
    (config, error)
}

/// `base` with `/v1/{leaf}` appended; only `https`, or `http` to a loopback IP literal, with a well-formed port and no userinfo, query or fragment.
#[doc(hidden)]
pub fn route_uri(base: &str, leaf: &str) -> Result<Uri, String> {
    if base.contains(['#', '?']) {
        return Err("endpoint url must not carry a fragment or query".into());
    }
    let base = base.trim_end_matches('/');
    let uri: Uri = format!("{base}/v1/{leaf}")
        .parse()
        .map_err(|err| format!("invalid endpoint url: {err}"))?;
    let authority = uri
        .authority()
        .ok_or_else(|| "endpoint url has no host".to_owned())?;
    if authority.as_str().contains('@') {
        return Err("endpoint url must not carry userinfo".into());
    }
    let host = authority.host();
    let port = &authority.as_str()[host.len()..];
    let port_ok = port.is_empty()
        || port.strip_prefix(':').is_some_and(|digits| {
            digits.bytes().all(|byte| byte.is_ascii_digit())
                && digits.parse::<u16>().is_ok_and(|port| port != 0)
        });
    if !port_ok {
        return Err("endpoint url has a malformed port".into());
    }
    // A name can resolve to a non-loopback address, so only an IP literal proves loopback.
    let loopback = host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    match uri.scheme_str() {
        Some("https") => Ok(uri),
        Some("http") if loopback => Ok(uri),
        _ => Err("endpoint url must be https:// (http:// only for a loopback host)".into()),
    }
}

/// [`route_uri`] for a Local /v1 endpoint, whose base may already end in one whole `/v1` segment, as OpenAI-compatible servers print it.
#[doc(hidden)]
pub fn local_v1_uri(base: &str, leaf: &str) -> Result<Uri, String> {
    let has_host = |rest: &&str| {
        rest.split_once("://")
            .is_some_and(|(_, host)| !host.is_empty())
    };
    let without_v1 = base
        .trim_end_matches('/')
        .strip_suffix("/v1")
        .filter(has_host);
    route_uri(without_v1.unwrap_or(base), leaf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_v1_base_may_already_end_in_one_v1_segment() {
        for (base, expected) in [
            ("https://h.test", "https://h.test/v1/models"),
            ("https://h.test/", "https://h.test/v1/models"),
            ("https://h.test/v1", "https://h.test/v1/models"),
            ("https://h.test/v1/", "https://h.test/v1/models"),
            ("https://h.test/v1/v1", "https://h.test/v1/v1/models"),
            ("https://h.test/proxy/v1", "https://h.test/proxy/v1/models"),
            ("https://h.test/apiv1", "https://h.test/apiv1/v1/models"),
            ("https://v1", "https://v1/v1/models"),
            ("https://v1/v1", "https://v1/v1/models"),
            ("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1/models"),
        ] {
            assert_eq!(
                local_v1_uri(base, "models").map(|uri| uri.to_string()),
                Ok(expected.to_owned()),
                "{base}"
            );
        }
        for refused in [
            "http://h.test/v1",
            "https://user:pw@h.test/v1",
            "https://h.test?x=/v1",
            "https://h.test#/v1",
            "https://h.test:0/v1",
            "https:///v1",
            "/v1",
        ] {
            let error = local_v1_uri(refused, "models").expect_err(refused);
            assert_eq!(Err(error), route_uri(refused, "models"), "{refused}");
        }
    }
}
