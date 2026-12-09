//! Pure-Rust TLS setup (`rustls` + `rustls-rustcrypto` + `webpki-roots`).
//! Zero OpenSSL, zero `native-tls`, zero C crypto toolchain required.

use anyhow::{Context, Result};
use reqwest::redirect::Policy;
use rustls::RootCertStore;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

static CRYPTO_INSTALLED: OnceLock<()> = OnceLock::new();

/// Install the pure-Rust RustCrypto provider as the process default for `rustls`.
pub fn ensure_crypto_provider() {
    CRYPTO_INSTALLED.get_or_init(|| {
        let _ = rustls::crypto::CryptoProvider::install_default(rustls_rustcrypto::provider());
    });
}

/// Build a `rustls::ClientConfig` backed exclusively by `rustls-rustcrypto` and `webpki-roots`.
pub fn build_rustls_client_config(alpn_protocols: &[&[u8]]) -> rustls::ClientConfig {
    ensure_crypto_provider();
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls_rustcrypto::provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("rustls default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    if !alpn_protocols.is_empty() {
        cfg.alpn_protocols = alpn_protocols.iter().map(|p| p.to_vec()).collect();
    }
    cfg
}

/// Build a `reqwest::Client` using our pure-Rust TLS configuration.
pub fn build_http_client(timeout: Option<Duration>, allow_redirects: bool) -> Result<reqwest::Client> {
    let tls = build_rustls_client_config(&[b"http/1.1"]);
    let mut builder = reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .redirect(if allow_redirects {
            Policy::limited(5)
        } else {
            Policy::none()
        });
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }
    builder
        .build()
        .context("failed to build pure-Rust TLS reqwest client")
}

/// Separate timeout knobs for [`build_http_client_with_timeouts`].
///
/// `connect` bounds the TCP/TLS handshake, `read` is an idle timeout reset on every
/// received chunk (safe for long SSE streams), and `total` caps the whole request
/// including the body. Leave `total` as `None` for streaming upstreams so a healthy
/// SSE response is never cut at a fixed wall-clock deadline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HttpTimeouts {
    pub connect: Option<Duration>,
    pub read: Option<Duration>,
    pub total: Option<Duration>,
}

/// Build a pure-Rust TLS `reqwest::Client` with separate connect / idle-read / total timeouts.
pub fn build_http_client_with_timeouts(timeouts: HttpTimeouts, allow_redirects: bool) -> Result<reqwest::Client> {
    let tls = build_rustls_client_config(&[b"http/1.1"]);
    let mut builder = reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .redirect(if allow_redirects {
            Policy::limited(5)
        } else {
            Policy::none()
        });
    if let Some(t) = timeouts.connect {
        builder = builder.connect_timeout(t);
    }
    if let Some(t) = timeouts.read {
        builder = builder.read_timeout(t);
    }
    if let Some(t) = timeouts.total {
        builder = builder.timeout(t);
    }
    builder
        .build()
        .context("failed to build pure-Rust TLS reqwest client")
}
