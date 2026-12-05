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
    let (cert, key) = if cert_path.exists() || key_path.exists() {
        let cert =
            fs::read(&cert_path).with_context(|| format!("reading {}", cert_path.display()))?;
        let key = fs::read(&key_path).with_context(|| format!("reading {}", key_path.display()))?;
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

fn write_private(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}
