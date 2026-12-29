//! TLS for the daemon API.
//!
//! The API listens on loopback by default and the platform reaches it through
//! an SSH tunnel. A node can instead be reached directly, and then the port is
//! exposed to the network — at which point the bearer token, which grants full
//! control of the machine, must never travel in the clear.
//!
//! The certificate is self-signed: nodes have no domain of their own, and
//! requiring one would make direct access a privilege of DNS owners. The
//! platform pins the certificate's fingerprint at registration, exactly as it
//! already pins the SSH host key, so a self-signed certificate is verified
//! rather than trusted blindly.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use sha2::{Digest, Sha256};
use tracing::info;

use crate::daemon::config::{Config, TlsMode};

/// Certificate and key paths, kept next to config.toml.
pub fn cert_path() -> PathBuf {
    Config::path().with_file_name("api.crt")
}

pub fn key_path() -> PathBuf {
    Config::path().with_file_name("api.key")
}

/// A certificate the platform handed in — kept apart from the
/// self-signed pair and from an operator's own `tls_cert`, so neither is
/// overwritten.
pub fn custom_cert_path() -> PathBuf {
    Config::path().with_file_name("api-custom.crt")
}

pub fn custom_key_path() -> PathBuf {
    Config::path().with_file_name("api-custom.key")
}

/// Where ACME material lives: the account key, and the certificate and key
/// issued for the configured domain. Kept apart from the
/// self-signed pair so switching modes never overwrites the other's files.
pub fn acme_dir() -> PathBuf {
    Config::path().with_file_name("acme")
}

pub fn acme_cert_path(domain: &str) -> PathBuf {
    acme_dir().join(format!("{domain}.crt"))
}

pub fn acme_key_path(domain: &str) -> PathBuf {
    acme_dir().join(format!("{domain}.key"))
}

/// The certificate and key the configured mode serves from.
pub fn material_paths(config: &Config) -> Result<(PathBuf, PathBuf)> {
    match config.api.tls {
        TlsMode::Off => bail!("TLS is disabled"),
        TlsMode::SelfSigned => Ok((cert_path(), key_path())),
        TlsMode::Acme => {
            let domain = config
                .api
                .domain
                .clone()
                .context("api.tls = \"acme\" requires api.domain")?;
            Ok((acme_cert_path(&domain), acme_key_path(&domain)))
        }
        TlsMode::Files => {
            let certificate = config
                .api
                .tls_cert
                .clone()
                .context("api.tls = \"files\" requires api.tls_cert")?;
            let key = config
                .api
                .tls_key
                .clone()
                .context("api.tls = \"files\" requires api.tls_key")?;
            Ok((certificate, key))
        }
    }
}

/// A loaded certificate together with the fingerprint the platform pins.
pub struct Materials {
    pub config: Arc<ServerConfig>,
    pub fingerprint: String,
}

/// SHA-256 of the certificate in DER form, formatted like an SSH fingerprint
/// so both look the same in the panel.
pub fn fingerprint(certificate: &CertificateDer<'_>) -> String {
    let digest = Sha256::digest(certificate.as_ref());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("SHA256:{hex}")
}

/// Reads the current certificate's fingerprint without starting a server.
/// Used when reporting the node to the platform.
pub fn current_fingerprint() -> Option<String> {
    fingerprint_of(&cert_path())
}

/// The same for an arbitrary certificate file.
pub fn fingerprint_of(path: &Path) -> Option<String> {
    let certificates = CertificateDer::pem_file_iter(path)
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    certificates.first().map(fingerprint)
}

/// Prepares TLS material according to the configured mode, generating a
/// self-signed certificate on first use.
pub fn prepare(config: &Config) -> Result<Option<Materials>> {
    if config.api.tls == TlsMode::Off {
        return Ok(None);
    }
    if config.api.tls == TlsMode::SelfSigned {
        ensure_self_signed(config)?;
    }
    let (certificate_file, key_file) = material_paths(config)?;

    let certificates: Vec<CertificateDer<'static>> =
        CertificateDer::pem_file_iter(&certificate_file)
            .with_context(|| format!("cannot read certificate {}", certificate_file.display()))?
            .collect::<Result<Vec<_>, _>>()
            .with_context(|| format!("cannot parse certificate {}", certificate_file.display()))?;
    if certificates.is_empty() {
        bail!("{} contains no certificate", certificate_file.display());
    }
    let key = PrivateKeyDer::from_pem_file(&key_file)
        .with_context(|| format!("cannot read private key {}", key_file.display()))?;
    build(certificates, key).map(Some)
}

/// A PEM pair handed in over the API, checked the same way `prepare` checks
/// files — before anything is written.
pub fn materials_from_pem(certificate_pem: &str, key_pem: &str) -> Result<Materials> {
    let certificates: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(certificate_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .context("cannot parse the certificate")?;
    if certificates.is_empty() {
        bail!("the certificate PEM contains no certificate");
    }
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
        .context("cannot parse the private key")?;
    build(certificates, key)
}

fn build(
    certificates: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<Materials> {
    let print = fingerprint(&certificates[0]);
    let mut server_config = ServerConfig::builder_with_provider(crate::daemon::tls_provider())
        .with_safe_default_protocol_versions()
        .context("cannot select TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .context("certificate and key do not match")?;
    // gRPC needs h2; REST and the WebSocket console stay on HTTP/1.1.
    server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    Ok(Materials {
        config: Arc::new(server_config),
        fingerprint: print,
    })
}

/// Serve the API with a certificate the platform handed in:
/// validate the pair, write it next to config.toml, switch `[api] tls` to
/// `files` and save. The caller swaps the running listener over with
/// [`Live::set`]; a listener that is not TLS picks it up on restart.
pub fn install_custom(
    config: &mut Config,
    certificate_pem: &str,
    key_pem: &str,
    domain: Option<&str>,
) -> Result<Materials> {
    let materials = materials_from_pem(certificate_pem, key_pem)?;
    write_secret(&custom_cert_path(), certificate_pem.as_bytes(), 0o644)?;
    write_secret(&custom_key_path(), key_pem.as_bytes(), 0o600)?;
    config.api.tls = TlsMode::Files;
    config.api.tls_cert = Some(custom_cert_path());
    config.api.tls_key = Some(custom_key_path());
    if let Some(domain) = domain.map(str::trim).filter(|d| !d.is_empty()) {
        config.api.domain = Some(domain.to_ascii_lowercase());
    }
    config.api.validate()?;
    config.save()?;
    info!(fingerprint = %materials.fingerprint, "installed an API certificate from the platform");
    Ok(materials)
}

/// The TLS configuration the running listener hands to each new connection.
/// Empty while the listener is plain (loopback) — then a new
/// certificate needs a restart. Connections already open keep the one they
/// were accepted with, so swapping never cuts the call that asked for it.
#[derive(Clone, Default)]
pub struct Live(Arc<std::sync::RwLock<Option<Arc<ServerConfig>>>>);

impl Live {
    pub fn get(&self) -> Option<Arc<ServerConfig>> {
        self.0
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    pub fn set(&self, config: Arc<ServerConfig>) {
        *self.0.write().unwrap_or_else(|poison| poison.into_inner()) = Some(config);
    }
}

/// Issues a self-signed certificate if none exists yet. The SANs cover
/// everything the platform might dial the node by.
fn ensure_self_signed(config: &Config) -> Result<()> {
    if cert_path().exists() && key_path().exists() {
        return Ok(());
    }

    let mut names: Vec<String> = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    if let Some(host) = hostname() {
        names.push(host);
    }
    // The domain is what the platform dials once one is configured, so the
    // certificate has to carry it even in self-signed mode.
    if let Some(domain) = &config.api.domain {
        names.push(domain.clone());
    }
    names.extend(config.api.tls_sans.iter().cloned());
    names.sort();
    names.dedup();

    let certified = rcgen::generate_simple_self_signed(names.clone())
        .context("cannot generate a self-signed certificate")?;
    write_secret(&cert_path(), certified.cert.pem().as_bytes(), 0o644)?;
    write_secret(
        &key_path(),
        certified.signing_key.serialize_pem().as_bytes(),
        0o600,
    )?;
    info!(names = ?names, file = %cert_path().display(), "generated a self-signed API certificate");
    Ok(())
}

fn hostname() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn write_secret(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("cannot create directory {}", dir.display()))?;
    }
    std::fs::write(path, bytes).with_context(|| format!("cannot write {}", path.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("cannot set permissions on {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pem_pair_is_checked_before_anything_is_written() {
        let one = rcgen::generate_simple_self_signed(vec!["node.example.com".to_string()]).unwrap();
        let two = rcgen::generate_simple_self_signed(vec!["node.example.com".to_string()]).unwrap();
        let cert = one.cert.pem();
        let key = one.signing_key.serialize_pem();

        let materials = materials_from_pem(&cert, &key).unwrap();
        assert_eq!(
            materials.fingerprint,
            fingerprint(&CertificateDer::from(one.cert.der().to_vec()))
        );
        assert!(materials_from_pem(&cert, &two.signing_key.serialize_pem()).is_err());
        assert!(materials_from_pem("not a certificate", &key).is_err());
        assert!(materials_from_pem(&cert, "not a key").is_err());
    }

    #[test]
    fn the_live_config_swaps() {
        let live = Live::default();
        assert!(live.get().is_none());
        let one = rcgen::generate_simple_self_signed(vec!["a.example.com".to_string()]).unwrap();
        let materials =
            materials_from_pem(&one.cert.pem(), &one.signing_key.serialize_pem()).unwrap();
        live.set(Arc::clone(&materials.config));
        assert!(Arc::ptr_eq(&live.get().unwrap(), &materials.config));
    }

    #[test]
    fn fingerprints_are_stable_and_prefixed() {
        let certificate = CertificateDer::from(vec![1, 2, 3, 4]);
        let print = fingerprint(&certificate);
        assert!(print.starts_with("SHA256:"));
        assert_eq!(print.len(), "SHA256:".len() + 64);
        assert_eq!(print, fingerprint(&certificate));
        assert_ne!(print, fingerprint(&CertificateDer::from(vec![4, 3, 2, 1])));
    }
}
