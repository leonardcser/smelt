//! Process-wide HTTP client construction.
//!
//! reqwest is built without a bundled TLS crypto provider, so every client
//! must be created after the `ring` provider has been installed. All client
//! construction goes through these helpers.

use std::sync::Once;

static INSTALL_CRYPTO_PROVIDER: Once = Once::new();

#[expect(
    deprecated,
    reason = "ring lacks post-quantum key exchange but keeps clean builds much faster than aws-lc-rs"
)]
fn install_crypto_provider() {
    INSTALL_CRYPTO_PROVIDER.call_once(|| {
        // Err means another provider is already installed process-wide, which is fine.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// A `reqwest::Client` with default settings.
pub fn client() -> reqwest::Client {
    client_builder()
        .build()
        .expect("default HTTP client configuration is valid")
}

/// A `reqwest::ClientBuilder` ready to build a TLS-capable client.
#[allow(clippy::disallowed_methods)]
pub fn client_builder() -> reqwest::ClientBuilder {
    install_crypto_provider();
    with_trust_roots(reqwest::Client::builder())
}

/// Hands every client the same parsed root set, so the system CA bundle is
/// read from disk once per process instead of once per client.
#[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
fn with_trust_roots(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    static ROOTS: std::sync::OnceLock<Vec<reqwest::Certificate>> = std::sync::OnceLock::new();
    builder.tls_certs_only(ROOTS.get_or_init(trust_roots).iter().cloned())
}

/// Other platforms verify through the operating system, which holds the roots.
#[cfg(not(all(unix, not(target_os = "android"), not(target_vendor = "apple"))))]
fn with_trust_roots(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    builder
}

/// The system CA bundle, or Mozilla's root set when the system has none, as
/// in minimal container images. Systems with a bundle keep their own trust
/// decisions.
#[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
fn trust_roots() -> Vec<reqwest::Certificate> {
    let system = usable_roots(rustls_native_certs::load_native_certs().certs.iter());
    if system.is_empty() {
        usable_roots(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter())
    } else {
        system
    }
}

/// Keeps the certificates that can anchor a chain. A bundle may hold entries
/// the verifier rejects, and one of them must not fail every client build.
#[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
fn usable_roots<'a>(
    certs: impl Iterator<Item = &'a rustls::pki_types::CertificateDer<'a>>,
) -> Vec<reqwest::Certificate> {
    certs
        .filter(|der| {
            rustls::RootCertStore::empty()
                .add((*der).clone().into_owned())
                .is_ok()
        })
        .filter_map(|der| reqwest::Certificate::from_der(der).ok())
        .collect()
}

#[cfg(all(test, unix, not(target_os = "android"), not(target_vendor = "apple")))]
mod tests {
    use super::*;

    #[test]
    fn bundled_roots_parse_and_build_a_client() {
        let roots = usable_roots(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter());
        assert_eq!(roots.len(), webpki_root_certs::TLS_SERVER_ROOT_CERTS.len());
        install_crypto_provider();
        #[allow(clippy::disallowed_methods)]
        let builder = reqwest::Client::builder();
        builder
            .tls_certs_only(roots)
            .build()
            .expect("client with bundled roots");
    }

    #[test]
    fn unusable_certificates_are_left_out_of_the_root_set() {
        let garbage = rustls::pki_types::CertificateDer::from(vec![0x30, 0x03, 0x02, 0x01, 0x01]);
        let good = &webpki_root_certs::TLS_SERVER_ROOT_CERTS[0];
        assert_eq!(usable_roots([&garbage, good].into_iter()).len(), 1);
    }
}
