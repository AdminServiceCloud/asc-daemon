//! Daemon modules. Future subsystems (tunnel, mcp, sftp, db) get their own
//! submodules here.

pub mod api;
pub mod apps;
pub mod backup;
pub mod client;
pub mod compose;
pub mod config;
pub mod console;
pub mod docker;
pub mod exec;
pub mod fail2ban;
pub mod files;
pub mod firewall;
pub mod http;
pub mod i18n;
pub mod logging;
pub mod mcp;
pub mod monitor;
pub mod pkg;
pub mod platform;
pub mod progress;
pub mod scheduler;
pub mod server;
pub mod service;
pub mod users;
pub mod webserver;
pub mod wireguard;

/// Keep ring across all release targets without adding CMake to the cross builds.
#[expect(deprecated, reason = "rustls 0.23.48 deprecated the ring provider")]
fn tls_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    rustls::crypto::ring::default_provider().into()
}

/// ureq 3.6 requires an explicit provider when built without aws-lc-rs.
fn http_tls() -> ureq::tls::TlsConfigBuilder {
    ureq::tls::TlsConfig::builder().unversioned_rustls_crypto_provider(tls_provider())
}
