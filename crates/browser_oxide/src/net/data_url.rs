//! `data:` URL decoding (RFC 2397 / WHATWG fetch "data: URL processor").

use base64::Engine;

/// Decode the body of a `data:` URL. Returns `None` if `url` is not a
/// `data:` URL or is malformed (no comma, invalid base64).
pub fn decode(url: &str) -> Option<Vec<u8>> {
    let rest = url
        .get(..5)
        .filter(|scheme| scheme.eq_ignore_ascii_case("data:"))
        .map(|_| &url[5..])?;
    let (meta, payload) = rest.split_once(',')?;
    let payload = payload.split('#').next().unwrap_or_default();
    let bytes: Vec<u8> = percent_encoding::percent_decode_str(payload).collect();
    let is_base64 = meta
        .rsplit(';')
        .next()
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("base64"));
    if !is_base64 {
        return Some(bytes);
    }
    // Forgiving base64: ASCII whitespace is ignored, padding optional.
    let compact: Vec<u8> = bytes
        .into_iter()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let trimmed = compact.strip_suffix(b"==").or_else(|| compact.strip_suffix(b"=")).unwrap_or(&compact);
    base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed).ok()
}

/// [`decode`] as UTF-8 text (lossy), for script bodies.
pub fn decode_text(url: &str) -> Option<String> {
    decode(url).map(|b| String::from_utf8_lossy(&b).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_base64_percent_and_rejects_non_data() {
        assert_eq!(decode_text("data:text/javascript;base64,YT0x").as_deref(), Some("a=1"));
        assert_eq!(decode_text("data:text/javascript;base64,YT0xOw==").as_deref(), Some("a=1;"));
        assert_eq!(decode_text("data:,a%3D1%3B").as_deref(), Some("a=1;"));
        assert_eq!(decode("https://x/data:,a"), None);
        assert_eq!(decode("data:text/plain;base64,@@@"), None);
    }
}
