use std::sync::Arc;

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
