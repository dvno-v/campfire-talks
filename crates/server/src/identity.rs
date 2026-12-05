//! The server's self-signed TLS identity.
//!
//! Generated once on first start and kept in the data directory. Clients pin
//! the SHA-256 fingerprint of the certificate, so it never needs a domain name
//! or a certificate authority, and it deliberately never expires: replacing it
//! would invalidate every invite link and saved server entry.

use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::Context;
use campfire_proto::{Fingerprint, SERVER_NAME};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

pub(crate) const CERT_FILE: &str = "server-cert.der";
pub(crate) const KEY_FILE: &str = "server-key.der";

pub struct Identity {
    pub cert: CertificateDer<'static>,
    pub key: PrivatePkcs8KeyDer<'static>,
    pub fingerprint: Fingerprint,
}

pub fn fingerprint(cert: &[u8]) -> Fingerprint {
    Sha256::digest(cert).into()
}

pub fn load_or_create(dir: &Path) -> anyhow::Result<Identity> {
    let cert_path = dir.join(CERT_FILE);
    let key_path = dir.join(KEY_FILE);
    // The certificate is saved last, so having it means the key was saved
    // too. A key alone is left from a first start that was cut short; nobody
    // can have pinned that identity yet, so a new one is made.
    let (cert, key) = if cert_path.exists() {
        let cert =
            fs::read(&cert_path).with_context(|| format!("reading {}", cert_path.display()))?;
        let key = fs::read(&key_path).with_context(|| {
            format!(
                "reading {}; without it the server can't prove who it is. Restore it from a \
                 backup: a new identity would mean inviting everyone again",
                key_path.display()
            )
        })?;
        (cert, key)
    } else {
        let generated = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_owned()])
            .context("generating server certificate")?;
        let cert = generated.cert.der().to_vec();
        let key = generated.signing_key.serialize_der();
        write_private(&key_path, &key)?;
        write_private(&cert_path, &cert)?;
        (cert, key)
    };
    Ok(Identity {
        fingerprint: fingerprint(&cert),
        cert: CertificateDer::from(cert),
        key: PrivatePkcs8KeyDer::from(key),
    })
}

/// Write a file readable only by its owner (on Unix), all at once: it is
/// written beside its place and then renamed, so a crash never leaves half a
/// file.
fn write_private(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let partial = path.with_extension("partial");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&partial)
        .with_context(|| format!("creating {}", partial.display()))?;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&partial, path).with_context(|| format!("saving {}", path.display()))?;
    // Make the rename itself durable before anything relies on it.
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_kept_across_starts() {
        let dir = tempfile::tempdir().unwrap();
        let first = load_or_create(dir.path()).unwrap();
        let again = load_or_create(dir.path()).unwrap();
        assert_eq!(first.fingerprint, again.fingerprint);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in [CERT_FILE, KEY_FILE] {
                let mode = fs::metadata(dir.path().join(name))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600, "{name}");
            }
        }
    }

    #[test]
    fn a_first_start_cut_short_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        // The key was saved, the certificate never was.
        fs::write(dir.path().join(KEY_FILE), b"half").unwrap();
        fs::write(dir.path().join("server-cert.partial"), b"half").unwrap();
        let identity = load_or_create(dir.path()).unwrap();
        let cert = fs::read(dir.path().join(CERT_FILE)).unwrap();
        assert_eq!(fingerprint(&cert), identity.fingerprint);
        assert_ne!(fs::read(dir.path().join(KEY_FILE)).unwrap(), b"half");
    }

    #[test]
    fn a_missing_key_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        load_or_create(dir.path()).unwrap();
        fs::remove_file(dir.path().join(KEY_FILE)).unwrap();
        assert!(load_or_create(dir.path()).is_err());
    }
}
