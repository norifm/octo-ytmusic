//! `resources.tidal.com`, answered here so octo-fiesta shows covers while browsing. octo-fiesta fetches
//! every album and song cover from `https://resources.tidal.com/images/<cover>/<size>.jpg`, and this
//! server's covers are YouTube's. With the server reachable under that name (a Docker network alias)
//! and its own certificate authority trusted by octo-fiesta, those fetches come here.
//!
//! The authority is made on first start and kept beside the ids file, so a restart keeps it trusted.
//! `ca-bundle.crt` there is the system's authorities and this one: octo-fiesta's `SSL_CERT_FILE`.

use std::fs;
use std::io;
use std::path::Path;

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose};
use tiny_http::SslConfig;

/// The name octo-fiesta fetches covers from.
pub const HOST: &str = "resources.tidal.com";

/// The certificate for [`HOST`], signed by the authority kept in `dir` (made there when missing), and
/// `dir/ca-bundle.crt` written from `system` (the system's authorities) and that authority.
pub fn prepare(dir: &Path, system: &Path) -> io::Result<SslConfig> {
    fs::create_dir_all(dir)?;
    let (ca_pem, ca_key) = authority(dir)?;
    let key = KeyPair::generate().map_err(io::Error::other)?;
    let mut params = CertificateParams::new(vec![HOST.to_string()]).map_err(io::Error::other)?;
    params.distinguished_name.push(DnType::CommonName, HOST);
    let issuer = Issuer::from_ca_cert_pem(&ca_pem, ca_key).map_err(io::Error::other)?;
    let cert = params.signed_by(&key, &issuer).map_err(io::Error::other)?;

    let system = fs::read_to_string(system).unwrap_or_default();
    let bundle = format!("{}\n{ca_pem}", system.trim_end());
    let staged = dir.join(".ca-bundle.crt");
    fs::write(&staged, bundle)?;
    fs::rename(staged, dir.join("ca-bundle.crt"))?;

    Ok(SslConfig { certificate: format!("{}{ca_pem}", cert.pem()).into_bytes(), private_key: key.serialize_pem().into_bytes() })
}

/// The authority kept in `dir` (`ca.crt`, `ca.key`), made there first when either is missing.
fn authority(dir: &Path) -> io::Result<(String, KeyPair)> {
    let (cert_file, key_file) = (dir.join("ca.crt"), dir.join("ca.key"));
    if let (Ok(pem), Ok(key)) = (fs::read_to_string(&cert_file), fs::read_to_string(&key_file)) {
        return Ok((pem, KeyPair::from_pem(&key).map_err(io::Error::other)?));
    }
    let key = KeyPair::generate().map_err(io::Error::other)?;
    let mut params = CertificateParams::new(Vec::new()).map_err(io::Error::other)?;
    params.distinguished_name.push(DnType::CommonName, "octo-ytmusic covers");
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let pem = params.self_signed(&key).map_err(io::Error::other)?.pem();
    fs::write(&key_file, key.serialize_pem())?;
    fs::write(&cert_file, &pem)?;
    Ok((pem, key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_authority_is_kept_and_bundled_after_the_systems() {
        let dir = std::env::temp_dir().join(format!("octo-ytmusic-tls-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let system = dir.with_extension("system.crt");
        fs::write(&system, "-----BEGIN CERTIFICATE-----\nSYSTEM\n-----END CERTIFICATE-----\n").unwrap();

        let first = prepare(&dir, &system).unwrap();
        let ca = fs::read_to_string(dir.join("ca.crt")).unwrap();
        let bundle = fs::read_to_string(dir.join("ca-bundle.crt")).unwrap();
        assert!(bundle.starts_with("-----BEGIN CERTIFICATE-----\nSYSTEM") && bundle.ends_with(&ca));
        assert!(String::from_utf8(first.certificate).unwrap().ends_with(&ca), "the chain ends with the authority");
        assert!(String::from_utf8(first.private_key).unwrap().contains("BEGIN PRIVATE KEY"), "PKCS#8, as tiny_http reads it");

        prepare(&dir, &system).unwrap();
        assert_eq!(fs::read_to_string(dir.join("ca.crt")).unwrap(), ca, "the same authority after a restart");
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_file(system).unwrap();
    }
}
