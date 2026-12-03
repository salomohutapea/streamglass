//! Pure helpers that turn captured HTTP messages into display structures (port of
//! `frontend/src/http-structure.mjs`). Read-only: inputs are never mutated.
//!
//! Additions over the JS module, for a native renderer:
//! - [`image_preview`] returns the decoded bytes of an allowlisted image instead of a data URL,
//!   after a bounded header-only decode with the `image` crate (dimensions, size and allocation
//!   limits) so a hostile body cannot exhaust memory. SVG is allowlisted like the JS version and
//!   rendered by GPUI's sandboxed SVG rasterizer (no network or file access).

use std::io::Cursor;

use streamglass_core::HttpMessage;

/// `IMAGE_TYPES`: the only media types previewed as images.
pub const IMAGE_TYPES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/svg+xml",
];
/// `TEXT_PREVIEW_LIMIT`: bytes of a textual multipart part shown as text.
pub const TEXT_PREVIEW_LIMIT: usize = 2048;
/// Largest decoded image body previewed (bytes).
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// Largest raster width or height previewed (pixels).
pub const MAX_IMAGE_DIMENSION: u32 = 16_384;
/// Largest decoder allocation allowed while probing an image.
pub const MAX_IMAGE_ALLOC: u64 = 256 * 1024 * 1024;

/// A `{ name, value }` pair (query, form, cookie).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Pair {
    pub name: String,
    pub value: String,
}

impl Pair {
    fn new(name: &str, value: &str) -> Self {
        Self {
            name: name.to_string(),
            value: value.to_string(),
        }
    }
}

/// One parsed `Set-Cookie` header.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SetCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub expires: String,
    pub flags: Vec<String>,
}

/// One multipart/form-data part (metadata plus a bounded text preview).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MultipartPart {
    pub name: String,
    pub filename: String,
    pub content_type: String,
    pub size: usize,
    /// UTF-8 (lossy) preview of the first [`TEXT_PREVIEW_LIMIT`] bytes of textual parts.
    pub text: Option<String>,
    pub truncated: bool,
}

/// `requestStructure(request)`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RequestStructure {
    pub query: Vec<Pair>,
    pub cookies: Vec<Pair>,
    pub form: Vec<Pair>,
    pub parts: Vec<MultipartPart>,
}

impl RequestStructure {
    /// Whether the Structured/Raw toggle appears (`hasStructure`).
    #[must_use]
    pub fn has_structure(&self) -> bool {
        !self.query.is_empty() || !self.form.is_empty() || !self.parts.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Headers and media types
// ---------------------------------------------------------------------------

/// `headerValues(headers, name)`: every value of a header, case-insensitive.
#[must_use]
pub fn header_values<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .collect()
}

/// `headerValue(headers, name)`: the first value.
#[must_use]
pub fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// `mediaType(contentType)`: lowercase type before `;`.
#[must_use]
pub fn media_type(content_type: Option<&str>) -> String {
    content_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

// ---------------------------------------------------------------------------
// URL encoding
// ---------------------------------------------------------------------------

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// `decodeURIComponent`: `None` on a malformed `%` escape or invalid UTF-8.
#[must_use]
pub fn decode_uri_component(text: &str) -> Option<String> {
    if !text.contains('%') {
        return Some(text.to_string());
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let high = bytes.get(i + 1).copied().and_then(hex_value)?;
            let low = bytes.get(i + 2).copied().and_then(hex_value)?;
            out.push(high << 4 | low);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `decodeComponent(text)`: `+` is a space; malformed escapes keep the text.
#[must_use]
pub fn decode_component(text: &str) -> String {
    let value = text.replace('+', " ");
    decode_uri_component(&value).unwrap_or(value)
}

/// `parseUrlEncoded(text)`.
#[must_use]
pub fn parse_url_encoded(text: &str) -> Vec<Pair> {
    text.split('&')
        .filter(|part| !part.is_empty())
        .map(|part| match part.find('=') {
            None => Pair {
                name: decode_component(part),
                value: String::new(),
            },
            Some(index) => Pair {
                name: decode_component(&part[..index]),
                value: decode_component(&part[index + 1..]),
            },
        })
        .collect()
}

/// `parseQuery(url)`: pairs after the first `?`, up to a following `#`.
#[must_use]
pub fn parse_query(url: &str) -> Vec<Pair> {
    let Some(start) = url.find('?') else {
        return Vec::new();
    };
    let rest = &url[start + 1..];
    let query = match rest.find('#') {
        Some(hash) => &rest[..hash],
        None => rest,
    };
    parse_url_encoded(query)
}

// ---------------------------------------------------------------------------
// Cookies
// ---------------------------------------------------------------------------

/// `parseCookies(header)`: a `Cookie` request header.
#[must_use]
pub fn parse_cookies(header: &str) -> Vec<Pair> {
    header
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| match part.find('=') {
            None => Pair::new(part, ""),
            Some(index) => Pair::new(part[..index].trim(), part[index + 1..].trim()),
        })
        .collect()
}

/// `parseSetCookie(values)`: one entry per non-blank `Set-Cookie` value.
#[must_use]
pub fn parse_set_cookie<S: AsRef<str>>(values: &[S]) -> Vec<SetCookie> {
    values
        .iter()
        .map(AsRef::as_ref)
        .filter(|value| !value.trim().is_empty())
        .map(|value| {
            let mut segments = value.split(';');
            let first = segments.next().unwrap_or("");
            let attributes: Vec<Pair> = segments
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(|part| match part.find('=') {
                    None => Pair::new(part, ""),
                    Some(at) => Pair::new(part[..at].trim(), part[at + 1..].trim()),
                })
                .collect();
            let find = |key: &str| -> Option<&str> {
                attributes
                    .iter()
                    .find(|item| item.name.to_lowercase() == key)
                    .map(|item| item.value.as_str())
            };
            let (name, cookie_value) = match first.find('=') {
                None => ("", first),
                Some(index) => (&first[..index], &first[index + 1..]),
            };
            let mut flags: Vec<String> = attributes
                .iter()
                .filter(|item| {
                    matches!(
                        item.name.to_lowercase().as_str(),
                        "secure" | "httponly" | "partitioned"
                    )
                })
                .map(|item| item.name.clone())
                .collect();
            if let Some(same_site) = find("samesite").filter(|v| !v.is_empty()) {
                flags.push(format!("SameSite={same_site}"));
            }
            SetCookie {
                name: name.trim().to_string(),
                value: cookie_value.trim().to_string(),
                domain: find("domain").unwrap_or("").to_string(),
                path: find("path").unwrap_or("").to_string(),
                expires: find("expires")
                    .or_else(|| find("max-age"))
                    .unwrap_or("")
                    .to_string(),
                flags,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Base64 (`atob`)
// ---------------------------------------------------------------------------

fn base64_value(byte: u8) -> Option<u32> {
    match byte {
        b'A'..=b'Z' => Some((byte - b'A') as u32),
        b'a'..=b'z' => Some((byte - b'a' + 26) as u32),
        b'0'..=b'9' => Some((byte - b'0' + 52) as u32),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// `base64ToBytes` / WHATWG forgiving-base64 decode (what `atob` accepts).
#[must_use]
pub fn base64_to_bytes(text: &str) -> Option<Vec<u8>> {
    let mut data: Vec<u8> = text
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\x0c' | b'\r'))
        .collect();
    if data.len() % 4 == 0 {
        if data.ends_with(b"==") {
            data.truncate(data.len() - 2);
        } else if data.ends_with(b"=") {
            data.truncate(data.len() - 1);
        }
    }
    if data.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for byte in data {
        buffer = buffer << 6 | base64_value(byte)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn is_strict_base64(text: &str) -> bool {
    // `/^[A-Za-z0-9+/]*={0,2}$/`
    let trimmed = text.trim_end_matches('=');
    text.len() - trimmed.len() <= 2
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

// ---------------------------------------------------------------------------
// Multipart
// ---------------------------------------------------------------------------

/// `multipartBoundary(contentType)`: `boundary="…"` or `boundary=…`.
pub fn multipart_boundary(content_type: Option<&str>) -> String {
    let text = content_type.unwrap_or("");
    let lower = text.to_ascii_lowercase();
    let Some(at) = lower.find("boundary=") else {
        return String::new();
    };
    let rest = &text[at + "boundary=".len()..];
    if let Some(quoted) = rest.strip_prefix('"')
        && let Some(close) = quoted.find('"')
        && close > 0
    {
        return quoted[..close].to_string();
    }
    let end = rest
        .find(|c: char| c == ';' || c.is_whitespace())
        .unwrap_or(rest.len());
    rest[..end].to_string()
}

fn index_of_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (from..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

fn is_textual(media: &str) -> bool {
    media.is_empty()
        || media.starts_with("text/")
        || ["json", "xml", "javascript", "x-www-form-urlencoded", "html"]
            .iter()
            .any(|t| media.contains(t))
}

/// `param(key)` on a Content-Disposition value:
/// `(?:^|;)\s*key=(?:"((?:[^"\\]|\\.)*)"|([^;]*))`, case-insensitive, then unescape and trim.
fn disposition_param(disposition: &str, key: &str) -> String {
    let lower = disposition.to_ascii_lowercase();
    let mut starts = vec![0];
    starts.extend(disposition.match_indices(';').map(|(i, _)| i + 1));
    for start in starts {
        let after_ws = start + disposition[start..].len() - disposition[start..].trim_start().len();
        let probe = format!("{key}=");
        if !lower[after_ws..].starts_with(&probe) {
            continue;
        }
        let value_start = after_ws + probe.len();
        let rest = &disposition[value_start..];
        let raw =
            quoted_value(rest).unwrap_or_else(|| rest.split(';').next().unwrap_or("").to_string());
        return unescape(&raw).trim().to_string();
    }
    String::new()
}

fn quoted_value(rest: &str) -> Option<String> {
    let body = rest.strip_prefix('"')?;
    let mut chars = body.char_indices();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '"' => return Some(body[..index].to_string()),
            '\\' => {
                // `\\.`: any char except a line terminator.
                match chars.next() {
                    Some((_, '\n' | '\r' | '\u{2028}' | '\u{2029}')) | None => return None,
                    Some(_) => {}
                }
            }
            _ => {}
        }
    }
    None
}

fn unescape(text: &str) -> String {
    // `.replace(/\\(.)/g, '$1')`
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(&next) = chars.peek()
            && !matches!(next, '\n' | '\r' | '\u{2028}' | '\u{2029}')
        {
            out.push(next);
            chars.next();
            continue;
        }
        out.push(ch);
    }
    out
}

fn split_header_lines(text: &str) -> Vec<(String, String)> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.is_empty())
        .map(|line| match line.find(':') {
            None => (line.to_string(), String::new()),
            Some(at) => (
                line[..at].trim().to_string(),
                line[at + 1..].trim().to_string(),
            ),
        })
        .collect()
}

/// `parseMultipart(contentType, bodyBase64, limit)`: whatever parts could be read; broken or
/// unknown input yields fewer (or no) parts, never an error.
#[must_use]
pub fn parse_multipart(
    content_type: Option<&str>,
    body_base64: &str,
    limit: usize,
) -> Vec<MultipartPart> {
    let boundary = multipart_boundary(content_type);
    if boundary.is_empty() || body_base64.is_empty() {
        return Vec::new();
    }
    let Some(bytes) = base64_to_bytes(body_base64) else {
        return Vec::new();
    };
    let delimiter = format!("--{boundary}").into_bytes();
    let mut parts = Vec::new();
    let mut position = index_of_bytes(&bytes, &delimiter, 0);
    while let Some(found) = position {
        let mut start = found + delimiter.len();
        if bytes.get(start) == Some(&b'-') && bytes.get(start + 1) == Some(&b'-') {
            break;
        }
        if bytes.get(start) == Some(&b'\r') {
            start += 1;
        }
        if bytes.get(start) == Some(&b'\n') {
            start += 1;
        }
        let Some(next) = index_of_bytes(&bytes, &delimiter, start) else {
            break;
        };
        let mut end = next;
        if end > 0 && bytes[end - 1] == b'\n' {
            end -= 1;
        }
        if end > 0 && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        let section = &bytes[start..end.max(start)];
        let (split, gap) = match index_of_bytes(section, b"\r\n\r\n", 0) {
            Some(split) => (Some(split), 4),
            None => (index_of_bytes(section, b"\n\n", 0), 2),
        };
        let header_bytes = split.map_or(section, |at| &section[..at]);
        let content: &[u8] = split.map_or(&[], |at| &section[at + gap..]);
        let headers = split_header_lines(&String::from_utf8_lossy(header_bytes));
        let disposition = header_value(&headers, "content-disposition")
            .unwrap_or("")
            .to_string();
        let part_type = header_value(&headers, "content-type")
            .unwrap_or("")
            .to_string();
        let filename = disposition_param(&disposition, "filename");
        let textual = is_textual(&media_type(Some(&part_type)))
            && !(!filename.is_empty() && part_type.is_empty());
        parts.push(MultipartPart {
            name: disposition_param(&disposition, "name"),
            filename,
            content_type: part_type,
            size: content.len(),
            text: textual.then(|| {
                String::from_utf8_lossy(&content[..content.len().min(limit)]).into_owned()
            }),
            truncated: content.len() > limit,
        });
        position = Some(next);
    }
    parts
}

// ---------------------------------------------------------------------------
// Sizes and images
// ---------------------------------------------------------------------------

/// JS `Number.prototype.toFixed` (ties round away from zero, unlike Rust's `{:.N}`).
#[must_use]
pub fn to_fixed(value: f64, digits: usize) -> String {
    if !value.is_finite() {
        return if value.is_nan() {
            "NaN".into()
        } else if value > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    let negative = value < 0.0;
    let magnitude = value.abs();
    let exact = format!("{:.*}", digits.saturating_add(30), magnitude);
    let (int_part, frac_part) = exact.split_once('.').unwrap_or((exact.as_str(), ""));
    let kept_frac_len = digits.min(frac_part.len());
    let tail = &frac_part[kept_frac_len..];
    let tie = tail.starts_with('5') && tail[1..].bytes().all(|b| b == b'0');
    let mut out = if tie {
        // Round the magnitude up at the last kept digit.
        let mut kept: Vec<u8> = int_part
            .bytes()
            .chain(frac_part[..kept_frac_len].bytes())
            .collect();
        let mut i = kept.len();
        loop {
            if i == 0 {
                kept.insert(0, b'1');
                break;
            }
            i -= 1;
            if kept[i] == b'9' {
                kept[i] = b'0';
            } else {
                kept[i] += 1;
                break;
            }
        }
        let split = kept.len().saturating_sub(kept_frac_len);
        let mut text = String::from_utf8(kept[..split].to_vec()).unwrap_or_default();
        if kept_frac_len > 0 {
            text.push('.');
            text.push_str(std::str::from_utf8(&kept[split..]).unwrap_or_default());
        }
        text
    } else {
        format!("{:.*}", digits, magnitude)
    };
    if negative && out.bytes().any(|b| b.is_ascii_digit() && b != b'0') {
        out.insert(0, '-');
    }
    out
}

/// `formatSize(bytes)`: `—` when unknown.
#[must_use]
pub fn format_size(bytes: Option<f64>) -> String {
    let Some(n) = bytes.filter(|n| n.is_finite()) else {
        return "—".into();
    };
    if n < 1024.0 {
        let whole = if n.fract() == 0.0 {
            format!("{n:.0}")
        } else {
            n.to_string()
        };
        return format!("{whole} B");
    }
    if n < 1024.0 * 1024.0 {
        return format!(
            "{} KB",
            to_fixed(n / 1024.0, if n < 10240.0 { 1 } else { 0 })
        );
    }
    format!("{} MB", to_fixed(n / 1_048_576.0, 1))
}

/// An allowlisted image body ready for GPUI (`img(Arc<Image>)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePreview {
    /// One of [`IMAGE_TYPES`].
    pub mime: &'static str,
    pub bytes: Vec<u8>,
    /// Raster dimensions from a header-only probe; `None` for SVG.
    pub dimensions: Option<(u32, u32)>,
}

impl ImagePreview {
    /// Returns `true` when the previewed image has MIME type `image/svg+xml`.
    #[must_use]
    pub fn is_svg(&self) -> bool {
        self.mime == "image/svg+xml"
    }
}

fn allowlisted(headers: &[(String, String)]) -> Option<&'static str> {
    let media = media_type(header_value(headers, "content-type"));
    IMAGE_TYPES.iter().copied().find(|t| *t == media)
}

/// `imageDataUrl(headers, bodyBase64)`: a data URL for allowlisted types, else empty.
#[must_use]
pub fn image_data_url(headers: &[(String, String)], body_base64: &str) -> String {
    match allowlisted(headers) {
        Some(mime) if !body_base64.is_empty() && is_strict_base64(body_base64) => {
            format!("data:{mime};base64,{body_base64}")
        }
        _ => String::new(),
    }
}

fn raster_format(mime: &str) -> Option<image::ImageFormat> {
    match mime {
        "image/png" => Some(image::ImageFormat::Png),
        "image/jpeg" => Some(image::ImageFormat::Jpeg),
        "image/gif" => Some(image::ImageFormat::Gif),
        "image/webp" => Some(image::ImageFormat::WebP),
        _ => None,
    }
}

/// Probe raster dimensions with strict decoder limits, without decoding pixels. The sniffed
/// format must match the declared one, so a mislabeled body is never handed to a decoder.
#[must_use]
pub fn probe_raster(bytes: &[u8], declared: image::ImageFormat) -> Option<(u32, u32)> {
    if image::guess_format(bytes).ok()? != declared {
        return None;
    }
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), declared);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC);
    reader.limits(limits);
    let (width, height) = reader.into_dimensions().ok()?;
    (width > 0 && height > 0 && width <= MAX_IMAGE_DIMENSION && height <= MAX_IMAGE_DIMENSION)
        .then_some((width, height))
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(1024)];
    let text = String::from_utf8_lossy(head);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    (text.starts_with("<?xml")
        || text.starts_with("<svg")
        || text.starts_with("<!--")
        || text.starts_with("<!DOCTYPE"))
        && String::from_utf8_lossy(bytes).contains("<svg")
}

/// Image preview for a response: allowlisted media type, retained body, strict base64, size
/// cap, and (for rasters) a successful bounded probe.
#[must_use]
pub fn image_preview(response: &HttpMessage) -> Option<ImagePreview> {
    if response.body_unavailable.unwrap_or(false) {
        return None;
    }
    let body = response.body_base64.as_str();
    if image_data_url(&response.headers, body).is_empty() {
        return None;
    }
    let mime = allowlisted(&response.headers)?;
    // Reject before decoding: base64 expands 4:3.
    if body.len() / 4 * 3 > MAX_IMAGE_BYTES + 3 {
        return None;
    }
    let bytes = base64_to_bytes(body)?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let dimensions = match raster_format(mime) {
        Some(format) => Some(probe_raster(&bytes, format)?),
        None => {
            if !looks_like_svg(&bytes) {
                return None;
            }
            None
        }
    };
    Some(ImagePreview {
        mime,
        bytes,
        dimensions,
    })
}

// ---------------------------------------------------------------------------
// requestStructure / sizes
// ---------------------------------------------------------------------------

/// `requestStructure(request)`.
#[must_use]
pub fn request_structure(request: &HttpMessage, record_url: &str) -> RequestStructure {
    let content_type = header_value(&request.headers, "content-type");
    let media = media_type(content_type);
    let url = request.url.as_deref().unwrap_or(record_url);
    let mut result = RequestStructure {
        query: parse_query(url),
        cookies: parse_cookies(&header_values(&request.headers, "cookie").join("; ")),
        ..RequestStructure::default()
    };
    if media == "application/x-www-form-urlencoded" {
        result.form = parse_url_encoded(&request.body);
    } else if media == "multipart/form-data" {
        result.parts = parse_multipart(content_type, &request.body_base64, TEXT_PREVIEW_LIMIT);
    }
    result
}

/// `sized(m)` in `OverviewDetails`: declared size, else the UTF-8 length of a retained body.
#[must_use]
pub fn message_size(message: &HttpMessage) -> Option<f64> {
    if let Some(size) = message.size {
        return Some(size as f64);
    }
    if message.body_unavailable.unwrap_or(false) || message.body.is_empty() {
        return None;
    }
    Some(message.body.len() as f64)
}

/// Transfer size: `encodedSize`, else an all-digit `Content-Length`.
#[must_use]
pub fn transfer_size(response: &HttpMessage) -> Option<f64> {
    if let Some(size) = response.encoded_size {
        return Some(size as f64);
    }
    let length = header_value(&response.headers, "content-length")?;
    (!length.is_empty() && length.bytes().all(|b| b.is_ascii_digit()))
        .then(|| length.parse::<f64>().ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn b64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = (chunk[0] as u32) << 16
                | (*chunk.get(1).unwrap_or(&0) as u32) << 8
                | *chunk.get(2).unwrap_or(&0) as u32;
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(TABLE[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[test]
    fn query_parsing_decodes_and_stops_at_hash() {
        let pairs = parse_query(
            "https://api.example.test/p?a=1&b=two+words&c=%E2%9C%93&flag&&d=%zz#frag?x=1",
        );
        assert_eq!(
            pairs,
            vec![
                Pair::new("a", "1"),
                Pair::new("b", "two words"),
                Pair::new("c", "✓"),
                Pair::new("flag", ""),
                Pair::new("d", "%zz"),
            ]
        );
        assert!(parse_query("https://api.example.test/").is_empty());
        assert_eq!(parse_query("/x?k=a=b"), vec![Pair::new("k", "a=b")]);
        assert_eq!(decode_component("%C3%28"), "%C3%28");
    }

    #[test]
    fn form_parsing() {
        assert_eq!(
            parse_url_encoded("user=a%40b.test&note=hi+there&empty="),
            vec![
                Pair::new("user", "a@b.test"),
                Pair::new("note", "hi there"),
                Pair::new("empty", "")
            ]
        );
    }

    #[test]
    fn cookie_parsing() {
        assert_eq!(
            parse_cookies(" sid=abc ; theme = dark;flag;; "),
            vec![
                Pair::new("sid", "abc"),
                Pair::new("theme", "dark"),
                Pair::new("flag", "")
            ]
        );
    }

    #[test]
    fn set_cookie_parsing() {
        let cookies = parse_set_cookie(&[
            "sid=abc; Domain=example.test; Path=/; Max-Age=60; Secure; HttpOnly; SameSite=Lax",
            "  ",
            "legacy; Expires=Wed, 21 Oct 2026 07:28:00 GMT; Max-Age=5; Partitioned; SameSite=",
        ]);
        assert_eq!(cookies.len(), 2);
        assert_eq!(cookies[0].name, "sid");
        assert_eq!(cookies[0].value, "abc");
        assert_eq!(cookies[0].domain, "example.test");
        assert_eq!(cookies[0].path, "/");
        assert_eq!(cookies[0].expires, "60");
        assert_eq!(cookies[0].flags, vec!["Secure", "HttpOnly", "SameSite=Lax"]);
        assert_eq!(cookies[1].name, "");
        assert_eq!(cookies[1].value, "legacy");
        assert_eq!(cookies[1].expires, "Wed, 21 Oct 2026 07:28:00 GMT");
        assert_eq!(cookies[1].flags, vec!["Partitioned"]);
    }

    #[test]
    fn header_lookup_is_case_insensitive() {
        let h = headers(&[
            ("Set-Cookie", "a=1"),
            ("content-type", "Text/HTML; charset=utf-8"),
            ("set-cookie", "b=2"),
        ]);
        assert_eq!(header_values(&h, "set-cookie"), vec!["a=1", "b=2"]);
        assert_eq!(media_type(header_value(&h, "Content-Type")), "text/html");
        assert_eq!(header_value(&h, "x-missing"), None);
    }

    #[test]
    fn base64_matches_atob() {
        assert_eq!(base64_to_bytes("aGk=").unwrap(), b"hi");
        assert_eq!(base64_to_bytes("aGk").unwrap(), b"hi");
        assert_eq!(base64_to_bytes(" aG\nk= ").unwrap(), b"hi");
        assert!(base64_to_bytes("a").is_none());
        assert!(base64_to_bytes("a*==").is_none());
        assert_eq!(base64_to_bytes("").unwrap(), b"");
    }

    #[test]
    fn multipart_metadata_and_bounded_previews() {
        let long = "x".repeat(TEXT_PREVIEW_LIMIT + 10);
        let body = format!(
            "--XyZ\r\nContent-Disposition: form-data; name=\"field\"\r\n\r\nhello\r\n\
             --XyZ\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\\\"b.png\"\r\nContent-Type: image/png\r\n\r\n\u{1}\u{2}\u{3}\r\n\
             --XyZ\r\nContent-Disposition: form-data; name=big\r\nContent-Type: application/json\r\n\r\n{long}\r\n\
             --XyZ\r\nContent-Disposition: form-data; name=\"upload\"; filename=\"notes.txt\"\r\n\r\nraw\r\n\
             --XyZ--\r\n"
        );
        let parts = parse_multipart(
            Some("multipart/form-data; boundary=\"XyZ\""),
            &b64(body.as_bytes()),
            TEXT_PREVIEW_LIMIT,
        );
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0].name, "field");
        assert_eq!(parts[0].text.as_deref(), Some("hello"));
        assert_eq!(parts[0].size, 5);
        assert_eq!(parts[1].filename, "a\"b.png");
        assert_eq!(parts[1].content_type, "image/png");
        assert_eq!(parts[1].text, None);
        assert_eq!(parts[1].size, 3);
        assert_eq!(parts[2].name, "big");
        assert!(parts[2].truncated);
        assert_eq!(parts[2].text.as_ref().unwrap().len(), TEXT_PREVIEW_LIMIT);
        // A file without a declared type is not previewed as text.
        assert_eq!(parts[3].filename, "notes.txt");
        assert_eq!(parts[3].text, None);
        assert!(
            parse_multipart(
                Some("multipart/form-data"),
                &b64(body.as_bytes()),
                TEXT_PREVIEW_LIMIT
            )
            .is_empty()
        );
        assert!(
            parse_multipart(
                Some("multipart/form-data; boundary=XyZ"),
                "!!!",
                TEXT_PREVIEW_LIMIT
            )
            .is_empty()
        );
        assert_eq!(
            multipart_boundary(Some("multipart/form-data; BOUNDARY=abc; x=y")),
            "abc"
        );
    }

    #[test]
    fn request_structure_picks_body_kind() {
        let form = HttpMessage {
            headers: headers(&[
                ("Content-Type", "application/x-www-form-urlencoded"),
                ("Cookie", "a=1"),
                ("cookie", "b=2"),
            ]),
            body: "x=1&y=2".into(),
            ..HttpMessage::default()
        };
        let s = request_structure(&form, "https://h.test/p?q=1");
        assert_eq!(s.query, vec![Pair::new("q", "1")]);
        assert_eq!(s.cookies, vec![Pair::new("a", "1"), Pair::new("b", "2")]);
        assert_eq!(s.form.len(), 2);
        assert!(s.has_structure());
        let json = HttpMessage {
            headers: headers(&[("content-type", "application/json")]),
            body: "{}".into(),
            ..HttpMessage::default()
        };
        assert!(!request_structure(&json, "https://h.test/").has_structure());
    }

    #[test]
    fn sizes_format_like_js() {
        assert_eq!(format_size(None), "—");
        assert_eq!(format_size(Some(0.0)), "0 B");
        assert_eq!(format_size(Some(1023.0)), "1023 B");
        assert_eq!(format_size(Some(1536.0)), "1.5 KB");
        assert_eq!(format_size(Some(10240.0)), "10 KB");
        assert_eq!(format_size(Some(1_572_864.0)), "1.5 MB");
        assert_eq!(to_fixed(0.125, 2), "0.13");
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(1.005, 2), "1.00");
        assert_eq!(to_fixed(-0.0001, 2), "0.00");
        assert_eq!(to_fixed(-1.5, 0), "-2");
        assert_eq!(to_fixed(9.995, 2), "9.99");
        assert_eq!(to_fixed(99.5, 0), "100");
        let res = HttpMessage {
            headers: headers(&[("Content-Length", "42")]),
            body: "héllo".into(),
            ..HttpMessage::default()
        };
        assert_eq!(transfer_size(&res), Some(42.0));
        assert_eq!(message_size(&res), Some(6.0));
        let gone = HttpMessage {
            body_unavailable: Some(true),
            body: "x".into(),
            ..HttpMessage::default()
        };
        assert_eq!(message_size(&gone), None);
    }

    fn png_1x1() -> Vec<u8> {
        // Synthetic 2x3 grayscale PNG.
        let mut bytes = Vec::new();
        image::GrayImage::new(2, 3)
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .expect("encode png");
        bytes
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[test]
    fn strict_image_allowlist() {
        let png = b64(&png_1x1());
        let ok = HttpMessage {
            headers: headers(&[("Content-Type", "image/png")]),
            body_base64: png.clone(),
            ..HttpMessage::default()
        };
        let preview = image_preview(&ok).expect("png preview");
        assert_eq!(preview.mime, "image/png");
        assert_eq!(preview.dimensions, Some((2, 3)));
        assert!(image_data_url(&ok.headers, &png).starts_with("data:image/png;base64,"));

        // Not allowlisted, mislabeled, unretained, or non-strict base64: no preview.
        for (content_type, body, unavailable) in [
            ("image/bmp", png.clone(), false),
            ("image/x-icon", png.clone(), false),
            ("text/html", png.clone(), false),
            ("image/jpeg", png.clone(), false),
            ("image/png", png.clone(), true),
            ("image/png", format!("{png}\n"), false),
            ("image/png", String::new(), false),
        ] {
            let message = HttpMessage {
                headers: headers(&[("content-type", content_type)]),
                body_base64: body,
                body_unavailable: unavailable.then_some(true),
                ..HttpMessage::default()
            };
            assert!(
                image_preview(&message).is_none(),
                "{content_type} unavailable={unavailable}"
            );
        }

        let svg = HttpMessage {
            headers: headers(&[("Content-Type", "image/svg+xml; charset=utf-8")]),
            body_base64: b64(
                b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"4\" height=\"4\"/>",
            ),
            ..HttpMessage::default()
        };
        let preview = image_preview(&svg).expect("svg preview");
        assert!(preview.is_svg());
        assert_eq!(preview.dimensions, None);
        let not_svg = HttpMessage {
            headers: svg.headers.clone(),
            body_base64: b64(b"hello"),
            ..HttpMessage::default()
        };
        assert!(image_preview(&not_svg).is_none());
    }

    #[test]
    fn oversized_raster_dimensions_are_rejected() {
        let mut bytes = png_1x1();
        bytes[16..20].copy_from_slice(&(MAX_IMAGE_DIMENSION + 1).to_be_bytes());
        let crc = crc32(&bytes[12..29]);
        bytes[29..33].copy_from_slice(&crc.to_be_bytes());
        assert_eq!(probe_raster(&bytes, image::ImageFormat::Png), None);
    }
}
