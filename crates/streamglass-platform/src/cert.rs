//! Shared pure-Rust certificate parsing, SHA-256 fingerprinting, RFC 1321 MD5,
//! OpenSSL `subject_hash_old`, and atomic private-mode file persistence helpers.

use std::path::Path;
use std::sync::LazyLock;

use base64::engine::general_purpose::STANDARD as BASE64;
use regex::Regex;
use sha2::{Digest, Sha256};

use crate::os;
use crate::runner::PlatformError;

static PEM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN CERTIFICATE-----([A-Za-z0-9+/=\s]+)-----END CERTIFICATE-----")
        .expect("valid PEM regex")
});

/// Parsed public X.509 certificate in both DER and normalized 64-column PEM forms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicCertificate {
    pub der: Vec<u8>,
    pub pem: String,
}

/// Parse a PEM-encoded public certificate, strictly rejecting any private key material.
pub fn parse_public_certificate(pem: &str) -> Result<PublicCertificate, PlatformError> {
    use base64::Engine;

    if pem.contains("PRIVATE KEY") {
        return Err(PlatformError::InvalidInput(
            "A public PEM certificate is required".to_string(),
        ));
    }
    let captures = PEM_RE.captures(pem).ok_or_else(|| {
        PlatformError::InvalidInput("A public PEM certificate is required".to_string())
    })?;
    let raw_b64: String = captures[1]
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let der = BASE64.decode(&raw_b64).map_err(|_| {
        PlatformError::InvalidInput("A public PEM certificate is required".to_string())
    })?;
    if der.is_empty() {
        return Err(PlatformError::InvalidInput(
            "A public PEM certificate is required".to_string(),
        ));
    }
    let lines = wrap_64(&raw_b64, "\n");
    let normalized = format!("-----BEGIN CERTIFICATE-----\n{lines}\n-----END CERTIFICATE-----\n");
    Ok(PublicCertificate {
        der,
        pem: normalized,
    })
}

/// Wrap an ASCII string into chunks of 64 characters joined by `sep`.
#[must_use]
pub(crate) fn wrap_64(input: &str, sep: &str) -> String {
    let mut out = String::with_capacity(input.len() + input.len() / 64 * sep.len());
    for (idx, chunk) in input.as_bytes().chunks(64).enumerate() {
        if idx > 0 {
            out.push_str(sep);
        }
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
    }
    out
}

/// Lowercase SHA-256 hex digest of `data`.
#[must_use]
pub fn sha256_hex_lower(data: &[u8]) -> String {
    use std::fmt::Write;

    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Uppercase SHA-256 hex digest of `data` without colons.
#[must_use]
pub fn sha256_hex_upper(data: &[u8]) -> String {
    use std::fmt::Write;

    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(out, "{b:02X}");
    }
    out
}

/// Colon-separated uppercase SHA-256 fingerprint of a parsed certificate's DER bytes.
#[must_use]
pub fn certificate_fingerprint(certificate: &PublicCertificate) -> String {
    use std::fmt::Write;

    let digest = Sha256::digest(&certificate.der);
    let mut out = String::with_capacity(digest.len() * 3);
    for (idx, b) in digest.iter().enumerate() {
        if idx > 0 {
            out.push(':');
        }
        let _ = write!(out, "{b:02X}");
    }
    out
}

/// ASN.1 DER TLV slice boundaries (`start`..`end` with `content` offset).
struct DerTlv {
    start: usize,
    content: usize,
    end: usize,
}

fn parse_der_tlv(buffer: &[u8], start: usize) -> Result<DerTlv, PlatformError> {
    if start + 2 > buffer.len() {
        return Err(PlatformError::InvalidInput("Invalid DER".to_string()));
    }
    let mut offset = start + 1;
    let first_len = buffer[offset];
    offset += 1;
    let length: usize = if (first_len & 0x80) != 0 {
        let count = (first_len & 0x7f) as usize;
        if count == 0 || count > 4 || offset + count > buffer.len() {
            return Err(PlatformError::InvalidInput(
                "Invalid DER length".to_string(),
            ));
        }
        let mut len: usize = 0;
        for _ in 0..count {
            len = (len << 8) | (buffer[offset] as usize);
            offset += 1;
        }
        len
    } else {
        first_len as usize
    };
    let end = offset
        .checked_add(length)
        .filter(|&e| e <= buffer.len())
        .ok_or_else(|| PlatformError::InvalidInput("Invalid DER".to_string()))?;
    Ok(DerTlv {
        start,
        content: offset,
        end,
    })
}

/// Pure-Rust RFC 1321 MD5 digest (used exclusively for OpenSSL's legacy `subject_hash_old`
/// compatibility).
#[must_use]
pub fn md5_digest(input: &[u8]) -> [u8; 16] {
    const SHIFTS: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(input.len() + 72);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in padded.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let off = i * 4;
            *word =
                u32::from_le_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(SHIFTS[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

/// Compute OpenSSL-compatible `-subject_hash_old` (8 lowercase hex digits) from a public PEM
/// certificate.
pub fn subject_hash_old(pem: &str) -> Result<String, PlatformError> {
    if pem.contains("PRIVATE KEY") {
        return Err(PlatformError::InvalidInput(
            "Public certificate required".to_string(),
        ));
    }
    let cert = parse_public_certificate(pem)
        .map_err(|_| PlatformError::InvalidInput("Public certificate required".to_string()))?;
    let der = &cert.der;
    let certificate = parse_der_tlv(der, 0)?;
    let tbs = parse_der_tlv(der, certificate.content)?;
    let mut offset = tbs.content;
    if offset < der.len() && der[offset] == 0xa0 {
        offset = parse_der_tlv(der, offset)?.end;
    }
    for _ in 0..4 {
        offset = parse_der_tlv(der, offset)?.end;
    }
    let subject = parse_der_tlv(der, offset)?;
    let digest = md5_digest(&der[subject.start..subject.end]);
    let val = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]);
    Ok(format!("{val:08x}"))
}

/// Create directory with `0o700` permissions on Unix.
pub async fn ensure_private_dir(dir: &Path) -> Result<(), PlatformError> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    tokio::fs::create_dir_all(dir).await?;
    os::set_private_dir_permissions(dir)
}

/// Atomically write bytes to a unique private temp file with mode `0o600` (on Unix), sync to disk,
/// and rename to `path`.
pub async fn write_private_atomic(path: &Path, data: &[u8]) -> Result<(), PlatformError> {
    use tokio::io::AsyncWriteExt;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_dir(parent).await?;
    }
    let base = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let pid = std::process::id();
    let nonce = uuid::Uuid::new_v4().simple();
    let tmp_name = format!(".{base}.{pid}.{nonce}.tmp");
    let tmp_path = path.with_file_name(tmp_name);

    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);

    let write_res: Result<(), PlatformError> = async {
        let mut file = opts.open(&tmp_path).await?;
        file.write_all(data).await?;
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&tmp_path, path).await?;
        Ok(())
    }
    .await;

    if write_res.is_err() {
        let _ = tokio::fs::remove_file(&tmp_path).await;
    }
    write_res
}
