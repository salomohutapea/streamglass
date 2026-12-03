//! 1-to-1 port of `backend/codecs.py`:
//! built-in Base64, AES-CBC / AES-CTR / AES-GCM, bounded gzip/deflate/brotli/zstd decompression,
//! JSONPath field decoding, session-only key derivation (`base64` / `native64`), custom-JS codec
//! execution via [`ScriptExecutor`], and verified decoded breakpoint edits.

use std::collections::HashMap;
use std::io::{Cursor, Read, Write};

use aes::cipher::block_padding::Pkcs7;
use aes::cipher::{BlockCipherEncrypt, BlockModeDecrypt, BlockModeEncrypt, KeyInit, KeyIvInit};
use aes::{Aes128, Aes192, Aes256};
use aes_gcm::aead::Aead;
use aes_gcm::{Aes128Gcm, Aes256Gcm, AesGcm, Nonce as GcmNonce};
use base64::Engine as _;
use flate2::Compression;
use flate2::bufread::GzDecoder;
use flate2::write::GzEncoder;
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::lan_guard::fnmatch_case;
use crate::large_body::decode_preview;
use crate::models::{
    CodecProfile, CoreError, DecodedGateEdit, HttpMessage, ScriptExecutionRequest, ScriptExecutor,
    validate_codecs,
};
use crate::productivity::{JsonPathToken, parse_json_path};

pub const CODEC_BODY_LIMIT: usize = 4 * 1024 * 1024;
pub const CODEC_WARNING: &str = "Primitive codec only; native bundle envelopes and signatures require a matching custom codec. CBC/CTR do not authenticate the key or plaintext.";
const CODEC_FAIL_MSG: &str = "Codec failed: check key, format, compression and complete body";

/// Result of `POST /api/records/{id}/decode` and `POST /api/pending/{token}/decode` (`codecs.py:132`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodecDecodeResult {
    pub codec_id: String,
    pub body: String,
    pub editable: bool,
    pub warning: String,
}

pub fn validate_profiles(profiles: &[CodecProfile]) -> Result<Vec<CodecProfile>, CoreError> {
    validate_codecs(profiles)
}

/// Enforce the 4 MiB UTF-8 byte limit (`codecs.py:45-48`).
pub fn bounded_text(text: &str) -> Result<&str, CoreError> {
    if text.len() > CODEC_BODY_LIMIT {
        return Err(CoreError::Validation(
            "Codec body must be text under 4 MiB".to_string(),
        ));
    }
    Ok(text)
}

/// Derive raw AES key bytes from a session key string (`codecs.py:51-64`).
pub fn key_bytes(profile: &CodecProfile, supplied: Option<&str>) -> Result<Vec<u8>, CoreError> {
    let Some(supplied) = supplied else {
        return Err(CoreError::Validation(
            "Set a session key for this codec".to_string(),
        ));
    };
    if profile.key_format == "native64" {
        if supplied.len() != 64 || !supplied.is_ascii() {
            return Err(CoreError::Validation(
                "Native key must contain 64 ASCII characters".to_string(),
            ));
        }
        let b = supplied.as_bytes();
        let mut key = Vec::with_capacity(16);
        key.extend_from_slice(&b[52..56]);
        key.extend_from_slice(&b[3..7]);
        key.extend_from_slice(&b[10..14]);
        key.extend_from_slice(&b[17..21]);
        return Ok(key);
    }
    let key = base64::engine::general_purpose::STANDARD
        .decode(supplied)
        .map_err(|_| CoreError::Validation("Key must be valid base64".to_string()))?;
    if !matches!(key.len(), 16 | 24 | 32) {
        return Err(CoreError::Validation(
            "AES key must contain 16, 24 or 32 bytes".to_string(),
        ));
    }
    Ok(key)
}

/// Bounded decompression across gzip, deflate, deflateraw, br, and zstd.
pub fn decode_bounded(raw: &[u8], encoding: &str, limit: usize) -> Result<Vec<u8>, CoreError> {
    decode_preview(raw, encoding, limit)
}

fn gzip_compress(data: &[u8]) -> Result<Vec<u8>, CoreError> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(data)
        .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?;
    encoder
        .finish()
        .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))
}

/// Strict bounded gzip decompression requiring EOF and zero trailing bytes (`codecs.py:92-96`).
fn gzip_decompress_strict(data: &[u8], limit: usize) -> Result<Vec<u8>, CoreError> {
    let decoder = GzDecoder::new(Cursor::new(data));
    let mut out = Vec::with_capacity(data.len().min(limit));
    let mut limited = decoder.take((limit + 1) as u64);
    limited
        .read_to_end(&mut out)
        .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?;
    if out.len() > limit {
        return Err(CoreError::Validation(CODEC_FAIL_MSG.to_string()));
    }
    let decoder = limited.into_inner();
    let cursor = decoder.into_inner();
    if cursor.position() != data.len() as u64 {
        return Err(CoreError::Validation(CODEC_FAIL_MSG.to_string()));
    }
    Ok(out)
}

fn aes_cbc_encrypt(key: &[u8], iv: &[u8; 16], data: &[u8]) -> Result<Vec<u8>, CoreError> {
    let padded_cap = data.len() + 16;
    let mut buf = vec![0u8; padded_cap];
    buf[..data.len()].copy_from_slice(data);
    let ct_len = match key.len() {
        16 => {
            let k: &[u8; 16] = key.try_into().unwrap();
            cbc::Encryptor::<Aes128>::new(k.into(), iv.into())
                .encrypt_padded::<Pkcs7>(&mut buf, data.len())
                .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?
                .len()
        }
        24 => {
            let k: &[u8; 24] = key.try_into().unwrap();
            cbc::Encryptor::<Aes192>::new(k.into(), iv.into())
                .encrypt_padded::<Pkcs7>(&mut buf, data.len())
                .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?
                .len()
        }
        32 => {
            let k: &[u8; 32] = key.try_into().unwrap();
            cbc::Encryptor::<Aes256>::new(k.into(), iv.into())
                .encrypt_padded::<Pkcs7>(&mut buf, data.len())
                .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?
                .len()
        }
        _ => return Err(CoreError::Validation(CODEC_FAIL_MSG.to_string())),
    };
    buf.truncate(ct_len);
    Ok(buf)
}

fn aes_cbc_decrypt(key: &[u8], iv: &[u8; 16], data: &[u8]) -> Result<Vec<u8>, CoreError> {
    if data.is_empty() || data.len() % 16 != 0 {
        return Err(CoreError::Validation(CODEC_FAIL_MSG.to_string()));
    }
    let mut buf = data.to_vec();
    let pt_len = match key.len() {
        16 => {
            let k: &[u8; 16] = key.try_into().unwrap();
            cbc::Decryptor::<Aes128>::new(k.into(), iv.into())
                .decrypt_padded::<Pkcs7>(&mut buf)
                .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?
                .len()
        }
        24 => {
            let k: &[u8; 24] = key.try_into().unwrap();
            cbc::Decryptor::<Aes192>::new(k.into(), iv.into())
                .decrypt_padded::<Pkcs7>(&mut buf)
                .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?
                .len()
        }
        32 => {
            let k: &[u8; 32] = key.try_into().unwrap();
            cbc::Decryptor::<Aes256>::new(k.into(), iv.into())
                .decrypt_padded::<Pkcs7>(&mut buf)
                .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?
                .len()
        }
        _ => return Err(CoreError::Validation(CODEC_FAIL_MSG.to_string())),
    };
    buf.truncate(pt_len);
    Ok(buf)
}

fn aes_ctr_xor(key: &[u8], iv: &[u8; 16], data: &[u8]) -> Result<Vec<u8>, CoreError> {
    let mut out = data.to_vec();
    let mut counter = u128::from_be_bytes(*iv);
    match key.len() {
        16 => {
            let k: &[u8; 16] = key.try_into().unwrap();
            let cipher = Aes128::new(k.into());
            for chunk in out.chunks_mut(16) {
                let mut block = counter.to_be_bytes().into();
                cipher.encrypt_block(&mut block);
                for (b, k) in chunk.iter_mut().zip(block.as_slice()) {
                    *b ^= *k;
                }
                counter = counter.wrapping_add(1);
            }
        }
        24 => {
            let k: &[u8; 24] = key.try_into().unwrap();
            let cipher = Aes192::new(k.into());
            for chunk in out.chunks_mut(16) {
                let mut block = counter.to_be_bytes().into();
                cipher.encrypt_block(&mut block);
                for (b, k) in chunk.iter_mut().zip(block.as_slice()) {
                    *b ^= *k;
                }
                counter = counter.wrapping_add(1);
            }
        }
        32 => {
            let k: &[u8; 32] = key.try_into().unwrap();
            let cipher = Aes256::new(k.into());
            for chunk in out.chunks_mut(16) {
                let mut block = counter.to_be_bytes().into();
                cipher.encrypt_block(&mut block);
                for (b, k) in chunk.iter_mut().zip(block.as_slice()) {
                    *b ^= *k;
                }
                counter = counter.wrapping_add(1);
            }
        }
        _ => return Err(CoreError::Validation(CODEC_FAIL_MSG.to_string())),
    }
    Ok(out)
}

/// Authenticated AES-GCM encryption (12-byte random nonce prepended to ciphertext + 16-byte tag).
pub fn aes_gcm_encrypt(key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, CoreError> {
    let mut nonce_bytes = [0u8; 12];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let nonce = GcmNonce::from(nonce_bytes);
    let ct = match key.len() {
        16 => {
            let k: &[u8; 16] = key.try_into().unwrap();
            Aes128Gcm::new(k.into())
                .encrypt(&nonce, plaintext)
                .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?
        }
        24 => {
            let k: &[u8; 24] = key.try_into().expect("key length checked");
            AesGcm::<Aes192, aes::cipher::consts::U12>::new(k.into())
                .encrypt(&nonce, plaintext)
                .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?
        }
        32 => {
            let k: &[u8; 32] = key.try_into().unwrap();
            Aes256Gcm::new(k.into())
                .encrypt(&nonce, plaintext)
                .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?
        }
        _ => return Err(CoreError::Validation(CODEC_FAIL_MSG.to_string())),
    };
    let mut out = Vec::with_capacity(12 + ct.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Authenticated AES-GCM decryption expecting 12-byte nonce prefix + ciphertext + tag.
pub fn aes_gcm_decrypt(key: &[u8], ciphertext_with_nonce: &[u8]) -> Result<Vec<u8>, CoreError> {
    if ciphertext_with_nonce.len() < 12 + 16 {
        return Err(CoreError::Validation(CODEC_FAIL_MSG.to_string()));
    }
    let nonce_bytes: [u8; 12] = ciphertext_with_nonce[..12].try_into().unwrap();
    let nonce = GcmNonce::from(nonce_bytes);
    let ct = &ciphertext_with_nonce[12..];
    match key.len() {
        16 => {
            let k: &[u8; 16] = key.try_into().unwrap();
            Aes128Gcm::new(k.into())
                .decrypt(&nonce, ct)
                .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))
        }
        24 => {
            let k: &[u8; 24] = key.try_into().expect("key length checked");
            AesGcm::<Aes192, aes::cipher::consts::U12>::new(k.into())
                .decrypt(&nonce, ct)
                .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))
        }
        32 => {
            let k: &[u8; 32] = key.try_into().unwrap();
            Aes256Gcm::new(k.into())
                .decrypt(&nonce, ct)
                .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))
        }
        _ => Err(CoreError::Validation(CODEC_FAIL_MSG.to_string())),
    }
}

/// Built-in Base64 / AES-CBC / AES-CTR (+ optional gzip) encode/decode (`codecs.py:67-99`).
pub fn transform(
    profile: &CodecProfile,
    text: &str,
    key: Option<&[u8]>,
    encode: bool,
) -> Result<String, CoreError> {
    bounded_text(text)?;

    if encode {
        let mut data = text.as_bytes().to_vec();
        if profile.compression == "gzip" {
            data = gzip_compress(&data)?;
        }
        if profile.kind.starts_with("aes-") {
            let key = key.ok_or_else(|| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?;
            if profile.kind == "aes-gcm" {
                data = aes_gcm_encrypt(key, &data)?;
            } else {
                let mut iv = [0u8; 16];
                rand::rng().fill_bytes(&mut iv);
                let encrypted = match profile.kind.as_str() {
                    "aes-cbc" => aes_cbc_encrypt(key, &iv, &data)?,
                    "aes-ctr" => aes_ctr_xor(key, &iv, &data)?,
                    _ => return Err(CoreError::Validation(CODEC_FAIL_MSG.to_string())),
                };
                let mut combined = Vec::with_capacity(16 + encrypted.len());
                combined.extend_from_slice(&iv);
                combined.extend_from_slice(&encrypted);
                data = combined;
            }
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(&data);
        bounded_text(&encoded)?;
        return Ok(encoded);
    }

    let mut data = base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?;
    if profile.kind.starts_with("aes-") {
        let key = key.ok_or_else(|| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?;
        if profile.kind == "aes-gcm" {
            data = aes_gcm_decrypt(key, &data)?;
        } else {
            if data.len() < 16 {
                return Err(CoreError::Validation(CODEC_FAIL_MSG.to_string()));
            }
            let iv: [u8; 16] = data[..16].try_into().unwrap();
            let payload = &data[16..];
            data = match profile.kind.as_str() {
                "aes-cbc" => aes_cbc_decrypt(key, &iv, payload)?,
                "aes-ctr" => aes_ctr_xor(key, &iv, payload)?,
                _ => return Err(CoreError::Validation(CODEC_FAIL_MSG.to_string())),
            };
        }
    }
    if profile.compression == "gzip" {
        data = gzip_decompress_strict(&data, CODEC_BODY_LIMIT)?;
    }
    let decoded =
        String::from_utf8(data).map_err(|_| CoreError::Validation(CODEC_FAIL_MSG.to_string()))?;
    bounded_text(&decoded)?;
    Ok(decoded)
}

/// Select the first enabled codec matching `url`, optional `codec_id`, and optional `bundle_id`
/// (`codecs.py:102-109`).
pub fn select_codec<'a>(
    codecs: &'a [CodecProfile],
    url: &str,
    message: &HttpMessage,
    codec_id: Option<&str>,
) -> Result<&'a CodecProfile, CoreError> {
    if message.body_unavailable.unwrap_or(false) || message.body_truncated.unwrap_or(false) {
        return Err(CoreError::Validation(
            "Complete body is required for decoding".to_string(),
        ));
    }
    let bundle_header = message.header("x-bundle-id");
    codecs
        .iter()
        .find(|p| {
            p.enabled
                && codec_id.is_none_or(|id| p.id == id)
                && fnmatch_case(&p.pattern, url)
                && p.bundle_id
                    .as_deref()
                    .filter(|b| !b.is_empty())
                    .is_none_or(|b| bundle_header == Some(b))
        })
        .ok_or_else(|| CoreError::Validation("No enabled codec matches this response".to_string()))
}

/// Encode or decode text using either a built-in codec or `custom-js` via [`ScriptExecutor`]
/// (`codecs.py:112-126`).
pub fn convert_codec(
    profile: &CodecProfile,
    codec_keys: &HashMap<String, String>,
    script_executor: Option<&dyn ScriptExecutor>,
    text: &str,
    value: &HttpMessage,
    url: &str,
    encode: bool,
    request_context: Option<&HttpMessage>,
) -> Result<String, CoreError> {
    if profile.kind != "custom-js" {
        let key = if profile.kind.starts_with("aes-") {
            Some(key_bytes(
                profile,
                codec_keys.get(&profile.id).map(String::as_str),
            )?)
        } else {
            None
        };
        return transform(profile, text, key.as_deref(), encode);
    }

    let source = if encode {
        profile.encode_source.as_deref()
    } else {
        profile.decode_source.as_deref()
    }
    .filter(|s| !s.is_empty());

    let (Some(source), Some(executor)) = (source, script_executor) else {
        return Err(CoreError::Validation(
            "Custom codec source or JavaScript worker is unavailable".to_string(),
        ));
    };

    let mut response_val = serde_json::to_value(value)?;
    if let Some(obj) = response_val.as_object_mut() {
        obj.insert(
            "body".to_string(),
            Value::String(bounded_text(text)?.to_string()),
        );
    }
    let req_val = match request_context {
        Some(r) => serde_json::to_value(r)?,
        None => serde_json::json!({}),
    };

    let wrapper = format!(
        "const onResponse = async (context,url,request,response) => {{ const codec = ({source}); const body = await codec(response.body, response.headers, context); if (typeof body !== \"string\") throw Error(\"Codec must return text\"); return {{...response,body}}; }};"
    );
    let result = executor
        .execute(ScriptExecutionRequest {
            source: wrapper,
            hook: "onResponse".to_string(),
            flow_id: String::new(),
            url: url.to_string(),
            request: req_val,
            response: Some(response_val),
            stage_key: "response".to_string(),
            stage_value: Value::Null,
        })
        .map_err(|_| CoreError::Validation("Custom codec failed in sandbox".to_string()))?;

    let body = result
        .value
        .get("body")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreError::Validation("Custom codec failed in sandbox".to_string()))?;
    Ok(bounded_text(body)?.to_string())
}

/// Decode a message body with matching (or explicit) codec (`codecs.py:129-132`).
pub fn decode_message(
    codecs: &[CodecProfile],
    codec_keys: &HashMap<String, String>,
    script_executor: Option<&dyn ScriptExecutor>,
    url: &str,
    value: &HttpMessage,
    codec_id: Option<&str>,
    request_context: Option<&HttpMessage>,
) -> Result<CodecDecodeResult, CoreError> {
    let profile = select_codec(codecs, url, value, codec_id)?;
    let body = convert_codec(
        profile,
        codec_keys,
        script_executor,
        &value.body,
        value,
        url,
        false,
        request_context,
    )?;
    let editable = profile.allow_editing
        && (profile.kind != "custom-js"
            || profile
                .encode_source
                .as_deref()
                .is_some_and(|s| !s.is_empty()));
    Ok(CodecDecodeResult {
        codec_id: profile.id.clone(),
        body,
        editable,
        warning: CODEC_WARNING.to_string(),
    })
}

/// Decode all string values selected by a JSONPath inside a JSON payload (`01-backend-spec` / Phase 1B).
/// Returns a cloned JSON value with matching string fields replaced by their decoded text (or parsed JSON
/// if `parse_decoded_json` is true and the decoded text is valid JSON).
pub fn decode_json_path_field(
    json_text: &str,
    path: &str,
    profile: &CodecProfile,
    codec_keys: &HashMap<String, String>,
    script_executor: Option<&dyn ScriptExecutor>,
    parse_decoded_json: bool,
) -> Result<Value, CoreError> {
    let tokens = parse_json_path(path)?;
    let mut doc: Value = serde_json::from_str(json_text)?;
    let dummy_msg = HttpMessage::default();
    apply_codec_at_tokens(
        &mut doc,
        &tokens,
        profile,
        codec_keys,
        script_executor,
        &dummy_msg,
        parse_decoded_json,
    )?;
    Ok(doc)
}

fn apply_codec_at_tokens(
    value: &mut Value,
    tokens: &[JsonPathToken],
    profile: &CodecProfile,
    codec_keys: &HashMap<String, String>,
    script_executor: Option<&dyn ScriptExecutor>,
    dummy_msg: &HttpMessage,
    parse_decoded_json: bool,
) -> Result<(), CoreError> {
    let Some((first, rest)) = tokens.split_first() else {
        if let Some(s) = value.as_str() {
            let decoded = convert_codec(
                profile,
                codec_keys,
                script_executor,
                s,
                dummy_msg,
                &profile.pattern,
                false,
                None,
            )?;
            if parse_decoded_json && let Ok(parsed) = serde_json::from_str::<Value>(&decoded) {
                *value = parsed;
            } else {
                *value = Value::String(decoded);
            }
        }
        return Ok(());
    };
    match first {
        JsonPathToken::Wildcard => match value {
            Value::Object(map) => {
                for v in map.values_mut() {
                    apply_codec_at_tokens(
                        v,
                        rest,
                        profile,
                        codec_keys,
                        script_executor,
                        dummy_msg,
                        parse_decoded_json,
                    )?;
                }
            }
            Value::Array(arr) => {
                for v in arr.iter_mut() {
                    apply_codec_at_tokens(
                        v,
                        rest,
                        profile,
                        codec_keys,
                        script_executor,
                        dummy_msg,
                        parse_decoded_json,
                    )?;
                }
            }
            _ => {}
        },
        JsonPathToken::Key(k) => {
            if let Some(obj) = value.as_object_mut()
                && let Some(child) = obj.get_mut(k)
            {
                apply_codec_at_tokens(
                    child,
                    rest,
                    profile,
                    codec_keys,
                    script_executor,
                    dummy_msg,
                    parse_decoded_json,
                )?;
            }
        }
        JsonPathToken::Index(idx) => {
            if let Some(arr) = value.as_array_mut()
                && let Some(child) = arr.get_mut(*idx)
            {
                apply_codec_at_tokens(
                    child,
                    rest,
                    profile,
                    codec_keys,
                    script_executor,
                    dummy_msg,
                    parse_decoded_json,
                )?;
            }
        }
    }
    Ok(())
}

/// Verify and re-encode a decoded breakpoint edit (`codecs.py:135-164`).
/// Protects `x-nonce` and `x-bundle-id` headers, preserves wire bytes on no-op, and checks the
/// encode-then-decode inverse before releasing the gate.
pub fn prepare_decoded_gate_edit(
    codecs: &[CodecProfile],
    codec_keys: &HashMap<String, String>,
    script_executor: Option<&dyn ScriptExecutor>,
    stage: &str,
    gate_url: &str,
    original: &HttpMessage,
    decoded_edit: &DecodedGateEdit,
    candidate_value: &HttpMessage,
    request_context: Option<&HttpMessage>,
) -> Result<HttpMessage, CoreError> {
    if stage != "response" {
        return Err(CoreError::Validation(
            "Decoded edits require a response breakpoint and codecId/body".to_string(),
        ));
    }
    let profile = select_codec(codecs, gate_url, original, Some(&decoded_edit.codec_id))?;
    let before = decode_message(
        codecs,
        codec_keys,
        script_executor,
        gate_url,
        original,
        Some(&profile.id),
        request_context,
    )?;
    let body = bounded_text(&decoded_edit.body)?;
    if !before.editable {
        return Err(CoreError::Validation("This codec is read only".to_string()));
    }

    let mut result = candidate_value.clone();
    let is_protected = |name: &str| {
        name.eq_ignore_ascii_case("x-nonce") || name.eq_ignore_ascii_case("x-bundle-id")
    };
    let original_protected: Vec<(String, String)> = original
        .headers
        .iter()
        .filter(|(k, _)| is_protected(k))
        .cloned()
        .collect();
    let candidate_protected: Vec<(String, String)> = result
        .headers
        .iter()
        .filter(|(k, _)| is_protected(k))
        .cloned()
        .collect();
    if candidate_protected != original_protected {
        let mut rebuilt: Vec<(String, String)> = result
            .headers
            .iter()
            .filter(|(k, _)| !is_protected(k))
            .cloned()
            .collect();
        rebuilt.extend(original_protected);
        result.headers = rebuilt;
    }

    if body == before.body {
        result.body = original.body.clone();
        result.body_base64 = original.body_base64.clone();
        return Ok(result);
    }

    let encoded = convert_codec(
        profile,
        codec_keys,
        script_executor,
        body,
        original,
        gate_url,
        true,
        request_context,
    )?;
    let roundtrip = convert_codec(
        profile,
        codec_keys,
        script_executor,
        &encoded,
        original,
        gate_url,
        false,
        request_context,
    )?;
    if roundtrip != body {
        return Err(CoreError::Validation(
            "Codec encode/decode verification failed".to_string(),
        ));
    }
    result.body = encoded;
    result.body_base64.clear();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ScriptExecutionResult;

    fn profile(kind: &str, compression: &str) -> CodecProfile {
        CodecProfile {
            id: "test".to_string(),
            name: "Test".to_string(),
            enabled: true,
            pattern: "*".to_string(),
            bundle_id: None,
            kind: kind.to_string(),
            compression: compression.to_string(),
            key_format: "base64".to_string(),
            decode_source: None,
            encode_source: None,
            allow_editing: true,
        }
    }

    #[test]
    fn roundtrip_base64_aes_cbc_ctr_gcm_and_corrupt() {
        let key16 = [b'0'; 16];
        let wrong_key = [b'1'; 16];
        for kind in ["base64", "aes-cbc", "aes-ctr", "aes-gcm"] {
            let p = profile(kind, "gzip");
            let payload = r#"{"nonce":"synthetic","unicode":"✓"}"#;
            let encoded = transform(&p, payload, Some(&key16), true).unwrap();
            let decoded = transform(&p, &encoded, Some(&key16), false).unwrap();
            assert_eq!(decoded, payload);
            assert!(transform(&p, "invalid!", Some(&key16), false).is_err());
            if kind != "base64" {
                assert!(transform(&p, &encoded, Some(&wrong_key), false).is_err());
            }
        }
    }

    #[test]
    fn native64_key_derivation_and_json_path_field_decode() {
        let mut p = profile("base64", "none");
        p.key_format = "native64".to_string();
        let raw_key: String = (0..64).map(|i| (b'a' + (i % 26) as u8) as char).collect();
        let derived = key_bytes(&p, Some(&raw_key)).unwrap();
        assert_eq!(derived.len(), 16);
        let expected = format!(
            "{}{}{}{}",
            &raw_key[52..56],
            &raw_key[3..7],
            &raw_key[10..14],
            &raw_key[17..21]
        );
        assert_eq!(derived, expected.as_bytes());

        let doc = r#"{"payload":{"secret":"aGVsbG8="},"other":"keep"}"#;
        let out = decode_json_path_field(
            doc,
            "$.payload.secret",
            &profile("base64", "none"),
            &HashMap::new(),
            None,
            false,
        )
        .unwrap();
        assert_eq!(out["payload"]["secret"], "hello");
        assert_eq!(out["other"], "keep");
    }

    #[test]
    fn decoded_gate_edit_protects_headers_preserves_noop_and_verifies_inverse() {
        let p = profile("aes-cbc", "gzip");
        let key_b64 = base64::engine::general_purpose::STANDARD.encode([b'0'; 16]);
        let mut keys = HashMap::new();
        keys.insert("test".to_string(), key_b64);
        let wire = transform(
            &p,
            r#"{"context":{"nonce":"test"}}"#,
            Some(&[b'0'; 16]),
            true,
        )
        .unwrap();
        let orig = HttpMessage {
            headers: vec![
                ("x-nonce".to_string(), "test".to_string()),
                ("x-bundle-id".to_string(), "bundle".to_string()),
            ],
            body: wire.clone(),
            body_base64: "original-raw".to_string(),
            ..Default::default()
        };

        // No-op keeps original body & bodyBase64
        let same = prepare_decoded_gate_edit(
            &[p.clone()],
            &keys,
            None,
            "response",
            "https://example.test",
            &orig,
            &DecodedGateEdit {
                codec_id: "test".to_string(),
                body: r#"{"context":{"nonce":"test"}}"#.to_string(),
            },
            &orig,
            None,
        )
        .unwrap();
        assert_eq!(same, orig);

        // Edited body re-encodes, clears bodyBase64, and restores tampered protected headers
        let mut tampered_candidate = orig.clone();
        tampered_candidate.headers = vec![
            ("x-nonce".to_string(), "hijacked".to_string()),
            ("x-extra".to_string(), "1".to_string()),
        ];
        let edited = prepare_decoded_gate_edit(
            &[p.clone()],
            &keys,
            None,
            "response",
            "https://example.test",
            &orig,
            &DecodedGateEdit {
                codec_id: "test".to_string(),
                body: r#"{"context":{"nonce":"test"},"ok":true}"#.to_string(),
            },
            &tampered_candidate,
            None,
        )
        .unwrap();
        assert!(edited.body_base64.is_empty());
        assert!(
            edited
                .headers
                .contains(&("x-nonce".to_string(), "test".to_string()))
        );
        assert!(
            edited
                .headers
                .contains(&("x-bundle-id".to_string(), "bundle".to_string()))
        );
        assert!(
            edited
                .headers
                .contains(&("x-extra".to_string(), "1".to_string()))
        );
        assert_eq!(
            transform(&p, &edited.body, Some(&[b'0'; 16]), false).unwrap(),
            r#"{"context":{"nonce":"test"},"ok":true}"#
        );

        // Failing custom-js encode does not succeed
        struct FailingEncoder;
        impl ScriptExecutor for FailingEncoder {
            fn execute(
                &self,
                req: ScriptExecutionRequest,
            ) -> Result<ScriptExecutionResult, CoreError> {
                if req.source.contains("decode") {
                    Ok(ScriptExecutionResult {
                        value: serde_json::json!({"body": "decoded"}),
                        logs: vec![],
                    })
                } else {
                    Err(CoreError::Validation("encode boom".to_string()))
                }
            }
        }
        let mut custom = profile("custom-js", "none");
        custom.decode_source = Some("decode".to_string());
        custom.encode_source = Some("encode".to_string());
        assert!(
            prepare_decoded_gate_edit(
                &[custom],
                &HashMap::new(),
                Some(&FailingEncoder),
                "response",
                "https://example.test",
                &orig,
                &DecodedGateEdit {
                    codec_id: "test".to_string(),
                    body: "changed".to_string(),
                },
                &orig,
                None,
            )
            .is_err()
        );
    }
}
