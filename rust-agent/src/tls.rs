//! Client TLS for `https://` peer pulls, the same approach as the Rust CP's
//! agent client (`rust-cp/src/client.rs`): rustls 0.23 with the ring
//! provider, certificate and host-name verification always on, and one
//! trust store built once per process from the first of `$CURL_CA_BUNDLE`,
//! `$SSL_CERT_FILE` (set and non-empty), else the first existing system
//! bundle. A configured bundle that is missing, unreadable or holds no
//! certificate fails closed: it is never replaced by a system bundle.
//!
//! v0.9.7 accepts `https://` peer URLs but never completes one (its
//! libwebsockets client drops every handshake; rust-agent/PARITY.md
//! "Pull, download, delete, scan settings"), so there is no release trust
//! rule to match and the CP's rule is used.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

/// Bundles curl and OpenSSL fall back to when no variable names one
/// (Debian/Ubuntu/Arch, then Fedora/RHEL, then macOS: `/etc/ssl/cert.pem`
/// is the bundle the system LibreSSL and `/usr/bin/curl` use there; it
/// also exists on Alpine and the BSDs).
const SYSTEM_BUNDLES: [&str; 3] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
];

/// The CA bundle to trust: `$CURL_CA_BUNDLE` if set non-empty, else
/// `$SSL_CERT_FILE` if set non-empty, else the first existing system
/// bundle. A configured variable is used even when its file is missing
/// (loading then fails, naming the file).
fn pick_bundle(
    env: impl Fn(&str) -> Option<String>,
    exists: impl Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    if let Some(configured) = ["CURL_CA_BUNDLE", "SSL_CERT_FILE"]
        .iter()
        .find_map(|name| env(name).filter(|v| !v.is_empty()))
    {
        return Ok(PathBuf::from(configured));
    }
    SYSTEM_BUNDLES
        .iter()
        .map(PathBuf::from)
        .find(|path| exists(path))
        .ok_or_else(|| "no CA bundle found".to_owned())
}

/// Every certificate in a PEM bundle as a trust root. A missing,
/// unreadable or certificate-less file is an error.
fn load_roots(path: &Path) -> Result<RootCertStore, String> {
    let shown = path.display();
    let certs = CertificateDer::pem_file_iter(path)
        .map_err(|e| format!("CA bundle {shown}: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("CA bundle {shown}: {e}"))?;
    let mut roots = RootCertStore::empty();
    let (added, _ignored) = roots.add_parsable_certificates(certs);
    if added == 0 {
        return Err(format!("CA bundle {shown}: no usable certificates"));
    }
    Ok(roots)
}

pub(crate) fn build_config(bundle: Result<PathBuf, String>) -> Result<Arc<ClientConfig>, String> {
    let roots = load_roots(&bundle?)?;
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS setup: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(Arc::new(config))
}

/// The process-wide client configuration, built on first use.
pub fn config() -> Result<Arc<ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            build_config(pick_bundle(
                |name| std::env::var(name).ok(),
                |path| path.is_file(),
            ))
        })
        .clone()
}

/// The TLS handshake over an established TCP connection to `host`
/// (a DNS name or an IP literal, verified against the certificate).
/// The caller bounds it with its connect timeout.
pub async fn handshake(
    config: Arc<ClientConfig>,
    host: &str,
    tcp: TcpStream,
) -> Result<TlsStream<TcpStream>, String> {
    let name = ServerName::try_from(host.to_owned())
        .map_err(|e| format!("invalid TLS server name: {e}"))?;
    TlsConnector::from(config)
        .connect(name, tcp)
        .await
        .map_err(|e| format!("TLS handshake failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wg-agent-tls-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn openssl(dir: &Path, args: &[&str]) -> bool {
        Command::new("/usr/bin/openssl")
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dir)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn bundle_choice_follows_curl_then_openssl_then_system() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        let all = |_: &Path| true;
        let none = |_: &Path| false;
        let both = &[("CURL_CA_BUNDLE", "/c.pem"), ("SSL_CERT_FILE", "/s.pem")];
        assert_eq!(pick_bundle(env(both), none), Ok("/c.pem".into()));
        let only_ssl = &[("SSL_CERT_FILE", "/s.pem")];
        assert_eq!(pick_bundle(env(only_ssl), none), Ok("/s.pem".into()));
        let empty_curl = &[("CURL_CA_BUNDLE", ""), ("SSL_CERT_FILE", "/s.pem")];
        assert_eq!(pick_bundle(env(empty_curl), none), Ok("/s.pem".into()));
        assert_eq!(
            pick_bundle(env(&[]), all),
            Ok("/etc/ssl/certs/ca-certificates.crt".into())
        );
        let rhel = |p: &Path| p == Path::new("/etc/pki/tls/certs/ca-bundle.crt");
        assert_eq!(
            pick_bundle(env(&[("CURL_CA_BUNDLE", "")]), rhel),
            Ok("/etc/pki/tls/certs/ca-bundle.crt".into())
        );
        let macos = |p: &Path| p == Path::new("/etc/ssl/cert.pem");
        assert_eq!(pick_bundle(env(&[]), macos), Ok("/etc/ssl/cert.pem".into()));
        // A configured variable still wins over the macOS bundle.
        assert_eq!(pick_bundle(env(only_ssl), macos), Ok("/s.pem".into()));
        assert!(pick_bundle(env(&[]), none).is_err());
    }

    #[test]
    fn configured_bundle_fails_closed() {
        let dir = temp_dir("closed");
        let missing = dir.join("missing.pem");
        let err = build_config(Ok(missing.clone())).unwrap_err();
        assert!(err.contains(&missing.display().to_string()), "{err}");
        let empty = dir.join("empty.pem");
        std::fs::write(&empty, "").unwrap();
        assert!(
            build_config(Ok(empty))
                .unwrap_err()
                .contains("no usable certificates")
        );
        let junk = dir.join("junk.pem");
        std::fs::write(&junk, "not a certificate\n").unwrap();
        assert!(build_config(Ok(junk)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trust_roots_from_pem_files() {
        let dir = temp_dir("roots");
        assert!(
            openssl(
                &dir,
                &[
                    "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "k.pem", "-out",
                    "c.pem", "-days", "1", "-subj", "/CN=t",
                ],
            ),
            "throwaway certificate from /usr/bin/openssl"
        );
        let roots = load_roots(&dir.join("c.pem")).unwrap();
        assert_eq!(roots.len(), 1);
        assert!(build_config(Ok(dir.join("c.pem"))).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
