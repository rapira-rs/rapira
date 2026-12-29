#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Gzip,
    Zstd,
}

/// The request hook records the coding only when the client accepts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedEncoding {
    pub encoding: Encoding,
    pub min_size: u64,
}

/// Static preconditions and the response hook must select the same representation.
pub fn compressible(content_type: &[u8], len: Option<u64>, min_size: u64) -> bool {
    if len.is_some_and(|len| len == 0 || len < min_size) {
        return false;
    }
    let media = content_type
        .split(|&b| b == b';')
        .next()
        .unwrap_or_default()
        .trim_ascii();
    if media.len() >= 5 && media[..5].eq_ignore_ascii_case(b"text/") {
        return true;
    }
    const TYPES: [&[u8]; 8] = [
        b"application/json",
        b"application/javascript",
        b"application/xml",
        b"application/xhtml+xml",
        b"application/rss+xml",
        b"application/atom+xml",
        b"application/wasm",
        b"image/svg+xml",
    ];
    if TYPES.iter().any(|t| media.eq_ignore_ascii_case(t)) {
        return true;
    }
    let len = media.len();
    (len > 5 && media[len - 5..].eq_ignore_ascii_case(b"+json"))
        || (len > 4 && media[len - 4..].eq_ignore_ascii_case(b"+xml"))
}
