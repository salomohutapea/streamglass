//! Mitmproxy-compatible Certificate Authority (`mitmproxy-ca.pem` / `mitmproxy-ca-cert.pem`)
//! and thread-safe LRU leaf certificate synthesis for TLS interception.

use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Formatter};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;

use parking_lot::Mutex;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, PKCS_RSA_SHA256, SerialNumber,
};
use rustls::crypto::ring::sign;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use time::{Duration as TimeDuration, OffsetDateTime};

use crate::ProxyError;

const LEAF_CACHE_CAPACITY: usize = 512;

struct SignedLeaf {
    cert_der: CertificateDer<'static>,
    key_der: Vec<u8>,
}

struct CaKeyPair {
    key_pem: String,
    cert_pem: String,
}

struct LeafCache {
    capacity: usize,
    order: VecDeque<String>,
    entries: HashMap<String, Arc<CertifiedKey>>,
}

impl LeafCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::with_capacity(capacity.max(1)),
            entries: HashMap::with_capacity(capacity.max(1)),
        }
    }

    fn get(&mut self, host: &str) -> Option<Arc<CertifiedKey>> {
        let key = self.entries.get(host)?.clone();
        if let Some(pos) = self.order.iter().position(|h| h == host) {
            self.order.remove(pos);
            self.order.push_back(host.to_string());
        }
        Some(key)
    }

    fn insert(&mut self, host: String, cert: Arc<CertifiedKey>) {
        if self.entries.contains_key(&host) {
            if let Some(pos) = self.order.iter().position(|h| h == &host) {
                self.order.remove(pos);
            }
        } else if self.entries.len() >= self.capacity
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.order.push_back(host.clone());
        self.entries.insert(host, cert);
    }
}

/// Mitmproxy-compatible CA manager that loads or generates an ECDSA P-256 root CA
/// and signs per-host leaf certificates with an in-memory LRU cache.
pub struct CertAuthority {
    confdir: PathBuf,
    ca_pem_path: PathBuf,
    ca_cert_path: PathBuf,
    ca_cert_pem: String,
    ca_cert_der: CertificateDer<'static>,
    issuer: Issuer<'static, KeyPair>,
    leaf_cache: Mutex<LeafCache>,
}

impl fmt::Debug for CertAuthority {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("CertAuthority")
            .field("confdir", &self.confdir)
            .field("ca_cert_path", &self.ca_cert_path)
            .finish()
    }
}

impl CertAuthority {
    /// Load existing `mitmproxy-ca.pem` / `mitmproxy-ca-cert.pem` from `confdir`,
    /// or generate a new ECDSA P-256 CA and persist both PEM files.
    pub fn load_or_generate(confdir: impl AsRef<Path>) -> Result<Self, ProxyError> {
        let confdir = confdir.as_ref().to_path_buf();
        ensure_private_dir_sync(&confdir)?;

        let ca_pem_path = confdir.join("mitmproxy-ca.pem");
        let ca_cert_path = confdir.join("mitmproxy-ca-cert.pem");

        let ca_pair = if ca_pem_path.exists() {
            let combined = fs::read_to_string(&ca_pem_path)?;
            let key_pem = extract_pem_block(
                &combined,
                &["PRIVATE KEY", "EC PRIVATE KEY", "RSA PRIVATE KEY"],
            )
            .ok_or_else(|| {
                ProxyError::InvalidCa("Missing private key in mitmproxy-ca.pem".into())
            })?;
            let cert_pem = if ca_cert_path.exists() {
                let pub_raw = fs::read_to_string(&ca_cert_path)?;
                extract_pem_block(&pub_raw, &["CERTIFICATE"])
                    .or_else(|| extract_pem_block(&combined, &["CERTIFICATE"]))
            } else {
                extract_pem_block(&combined, &["CERTIFICATE"])
            }
            .ok_or_else(|| {
                ProxyError::InvalidCa("Missing certificate in mitmproxy-ca.pem".into())
            })?;

            if !ca_cert_path.exists() {
                write_atomic_sync(&ca_cert_path, cert_pem.as_bytes(), 0o644)?;
            }
            CaKeyPair { key_pem, cert_pem }
        } else {
            let pair = generate_ca_pair()?;
            let combined = format!("{}{}", pair.key_pem, pair.cert_pem);
            write_atomic_sync(&ca_pem_path, combined.as_bytes(), 0o600)?;
            write_atomic_sync(&ca_cert_path, pair.cert_pem.as_bytes(), 0o644)?;
            pair
        };

        let ca_key = load_ca_keypair(&ca_pair.key_pem)?;
        let issuer = Issuer::from_ca_cert_pem(&ca_pair.cert_pem, ca_key)?;
        let ca_cert_der = parse_first_cert_der(&ca_pair.cert_pem)?;

        Ok(Self {
            confdir,
            ca_pem_path,
            ca_cert_path,
            ca_cert_pem: ca_pair.cert_pem,
            ca_cert_der,
            issuer,
            leaf_cache: Mutex::new(LeafCache::new(LEAF_CACHE_CAPACITY)),
        })
    }

    /// Return the directory where CA PEM files are stored.
    #[must_use]
    pub fn confdir(&self) -> &Path {
        &self.confdir
    }

    /// Return the path to the combined private key + certificate PEM file.
    #[must_use]
    pub fn ca_pem_path(&self) -> &Path {
        &self.ca_pem_path
    }

    /// Return the path to the public CA certificate PEM file.
    #[must_use]
    pub fn ca_cert_path(&self) -> &Path {
        &self.ca_cert_path
    }

    /// Return the public CA certificate in PEM format.
    #[must_use]
    pub fn public_ca_pem(&self) -> &str {
        &self.ca_cert_pem
    }

    /// Return the public CA certificate in DER format.
    #[must_use]
    pub fn ca_cert_der(&self) -> &CertificateDer<'static> {
        &self.ca_cert_der
    }

    /// Return a cached or freshly signed ECDSA P-256 leaf `CertifiedKey` for `host`.
    pub fn certified_key_for_host(&self, host: &str) -> Result<Arc<CertifiedKey>, ProxyError> {
        let normalized = normalize_cert_host(host);
        if normalized.is_empty() {
            return Err(ProxyError::InvalidCa("Empty host for certificate".into()));
        }

        if let Some(cached) = self.leaf_cache.lock().get(&normalized) {
            return Ok(cached);
        }

        let certified = Arc::new(self.sign_leaf(&normalized)?);
        self.leaf_cache.lock().insert(normalized, certified.clone());
        Ok(certified)
    }

    fn sign_leaf(&self, host: &str) -> Result<CertifiedKey, ProxyError> {
        let signed = sign_leaf_with_issuer(&self.issuer, host)?;
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signed.key_der));
        let signing_key = sign::any_ecdsa_type(&key_der)?;

        Ok(CertifiedKey::new(
            vec![signed.cert_der, self.ca_cert_der.clone()],
            signing_key,
        ))
    }

    /// Build a per-connection `ResolvesServerCert` falling back to `fallback_host`
    /// if SNI is absent.
    #[must_use]
    pub fn resolver_for_host(self: &Arc<Self>, fallback_host: &str) -> Arc<dyn ResolvesServerCert> {
        Arc::new(ConnectionCertResolver {
            ca: Arc::clone(self),
            fallback_host: normalize_cert_host(fallback_host),
        })
    }
}

/// Sign a synthetic leaf certificate from a persisted CA PEM pair.
///
/// Returns `(cert_der, pkcs8_key_der)` on success.
pub fn sign_leaf_for_host(
    ca_cert_pem: &str,
    ca_key_pem: &str,
    host: &str,
) -> Result<(Vec<u8>, Vec<u8>), ProxyError> {
    let ca_key = load_ca_keypair(ca_key_pem)?;
    let issuer = Issuer::from_ca_cert_pem(ca_cert_pem, ca_key)?;
    let signed = sign_leaf_with_issuer(&issuer, host)?;
    Ok((signed.cert_der.as_ref().to_vec(), signed.key_der))
}

fn sign_leaf_with_issuer(
    issuer: &Issuer<'_, KeyPair>,
    host: &str,
) -> Result<SignedLeaf, ProxyError> {
    let mut params = CertificateParams::new(vec![host.to_string()])?;
    params.distinguished_name.push(DnType::CommonName, host);
    params.use_authority_key_identifier_extension = true;
    params.key_usages.push(KeyUsagePurpose::DigitalSignature);
    params
        .extended_key_usages
        .push(ExtendedKeyUsagePurpose::ServerAuth);

    let now = OffsetDateTime::now_utc();
    params.not_before = now - TimeDuration::days(1);
    params.not_after = now + TimeDuration::days(365);
    params.serial_number = Some(random_serial_number());

    let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let leaf = params.signed_by(&leaf_key, issuer)?;
    Ok(SignedLeaf {
        cert_der: CertificateDer::from(leaf.der().to_vec()),
        key_der: leaf_key.serialize_der(),
    })
}

fn random_serial_number() -> SerialNumber {
    use rand::Rng as _;

    let mut serial_bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut serial_bytes);
    let serial = u64::from_be_bytes(serial_bytes).max(1);
    SerialNumber::from(serial)
}

/// Per-connection server cert resolver using TLS SNI when available or falling back
/// to the CONNECT host.
#[derive(Debug)]
struct ConnectionCertResolver {
    ca: Arc<CertAuthority>,
    fallback_host: String,
}

impl ResolvesServerCert for ConnectionCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let host = client_hello
            .server_name()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.fallback_host);
        match self.ca.certified_key_for_host(host) {
            Ok(key) => Some(key),
            Err(err) => {
                tracing::warn!(host, error = %err, "Failed to mint leaf certificate");
                None
            }
        }
    }
}

fn normalize_cert_host(host: &str) -> String {
    let trimmed = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    trimmed.to_ascii_lowercase()
}

fn generate_ca_pair() -> Result<CaKeyPair, ProxyError> {
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(DnType::CommonName, "mitmproxy");
    params
        .distinguished_name
        .push(DnType::OrganizationName, "mitmproxy");
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let now = OffsetDateTime::now_utc();
    params.not_before = now - TimeDuration::days(1);
    params.not_after = now + TimeDuration::days(3650);
    params.serial_number = Some(random_serial_number());

    let cert = params.self_signed(&key_pair)?;
    Ok(CaKeyPair {
        key_pem: key_pair.serialize_pem(),
        cert_pem: cert.pem(),
    })
}

fn load_ca_keypair(key_pem: &str) -> Result<KeyPair, ProxyError> {
    let mut cursor = Cursor::new(key_pem.as_bytes());
    let parsed = rustls_pemfile::private_key(&mut cursor)
        .map_err(|e| ProxyError::InvalidCa(format!("Failed to read CA private key PEM: {e}")))?;

    if let Some(PrivateKeyDer::Pkcs1(pkcs1)) = parsed {
        let pkcs8_der = wrap_rsa_pkcs1_as_pkcs8(pkcs1.secret_pkcs1_der());
        let pkcs8 = PrivatePkcs8KeyDer::from(pkcs8_der);
        return KeyPair::from_pkcs8_der_and_sign_algo(&pkcs8, &PKCS_RSA_SHA256)
            .map_err(ProxyError::Rcgen);
    }

    match KeyPair::from_pem(key_pem) {
        Ok(k) => Ok(k),
        Err(first_err) => KeyPair::from_pkcs8_pem_and_sign_algo(key_pem, &PKCS_RSA_SHA256)
            .map_err(|_| ProxyError::Rcgen(first_err)),
    }
}

/// Wrap a PKCS#1 `RSAPrivateKey` DER into an RFC 5208 PKCS#8 `PrivateKeyInfo` DER envelope
/// so `rcgen` (`ring` backend) can load existing `mitmproxy-ca.pem` RSA keys.
fn wrap_rsa_pkcs1_as_pkcs8(pkcs1_der: &[u8]) -> Vec<u8> {
    const VERSION_ZERO: &[u8] = &[0x02, 0x01, 0x00];
    // AlgorithmIdentifier: SEQUENCE { OID 1.2.840.113549.1.1.1 (rsaEncryption), NULL }
    const RSA_ALGO_ID: &[u8] = &[
        0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
    ];
    let octet = der_tlv(0x04, pkcs1_der);
    let mut inner = Vec::with_capacity(VERSION_ZERO.len() + RSA_ALGO_ID.len() + octet.len());
    inner.extend_from_slice(VERSION_ZERO);
    inner.extend_from_slice(RSA_ALGO_ID);
    inner.extend_from_slice(&octet);
    der_tlv(0x30, &inner)
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let len = content.len();
    let mut out = Vec::with_capacity(1 + 5 + len);
    out.push(tag);
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let be = len.to_be_bytes();
        let first_nonzero = be.iter().position(|&b| b != 0).unwrap_or(be.len() - 1);
        let len_bytes = &be[first_nonzero..];
        out.push(0x80 | (len_bytes.len() as u8));
        out.extend_from_slice(len_bytes);
    }
    out.extend_from_slice(content);
    out
}

fn parse_first_cert_der(cert_pem: &str) -> Result<CertificateDer<'static>, ProxyError> {
    let mut cursor = Cursor::new(cert_pem.as_bytes());
    for item in rustls_pemfile::certs(&mut cursor) {
        if let Ok(der) = item {
            return Ok(der);
        }
    }
    Err(ProxyError::InvalidCa(
        "Failed to parse CA certificate PEM".into(),
    ))
}

fn extract_pem_block(input: &str, labels: &[&str]) -> Option<String> {
    for label in labels {
        let begin = format!("-----BEGIN {label}-----");
        let end = format!("-----END {label}-----");
        if let Some(start_idx) = input.find(&begin)
            && let Some(end_rel) = input[start_idx..].find(&end)
        {
            let block_end = start_idx + end_rel + end.len();
            let mut block = input[start_idx..block_end].to_string();
            block.push('\n');
            return Some(block);
        }
    }
    None
}

fn ensure_private_dir_sync(dir: &Path) -> Result<(), ProxyError> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::fs::Permissions;
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_atomic_sync(path: &Path, data: &[u8], mode: u32) -> Result<(), ProxyError> {
    if let Some(parent) = path.parent() {
        ensure_private_dir_sync(parent)?;
    }
    let tmp_name = format!(
        "{}.tmp.{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("ca"),
        process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);

    #[cfg(unix)]
    {
        use std::fs::OpenOptions;
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&tmp_path)?;
        file.write_all(data)?;
        file.flush()?;
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        fs::write(&tmp_path, data)?;
    }

    fs::rename(&tmp_path, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn der_tlv_encodes_short_and_long_lengths() {
        assert_eq!(der_tlv(0x04, &[1, 2, 3]), vec![0x04, 0x03, 1, 2, 3]);

        let mid = vec![0xaa; 128];
        let enc_mid = der_tlv(0x04, &mid);
        assert_eq!(&enc_mid[..3], &[0x04, 0x81, 0x80]);
        assert_eq!(enc_mid.len(), 3 + 128);

        let big = vec![0xbb; 300];
        let enc_big = der_tlv(0x30, &big);
        assert_eq!(&enc_big[..4], &[0x30, 0x82, 0x01, 0x2c]);
        assert_eq!(enc_big.len(), 4 + 300);
    }

    #[test]
    fn wrap_rsa_pkcs1_as_pkcs8_builds_private_key_info_header() {
        let wrapped = wrap_rsa_pkcs1_as_pkcs8(&[0x30, 0x03, 0x02, 0x01, 0x00]);
        // Outer SEQUENCE (len 25 = 0x19), version 0, rsaEncryption OID+NULL, OCTET STRING len 5
        assert_eq!(
            &wrapped[..22],
            &[
                0x30, 0x19, 0x02, 0x01, 0x00, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7,
                0x0d, 0x01, 0x01, 0x01, 0x05, 0x00, 0x04, 0x05,
            ]
        );
        assert_eq!(&wrapped[22..], &[0x30, 0x03, 0x02, 0x01, 0x00]);
    }
}
