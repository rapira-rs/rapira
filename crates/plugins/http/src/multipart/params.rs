//! MIME Content-Type and Content-Disposition parameter parsing for multipart/form-data.

use std::borrow::Cow;
use std::collections::HashSet;

use http::StatusCode;
use memchr::{memchr, memchr2};

pub fn is_multipart(content_type: &[u8]) -> bool {
    let media = content_type.split(|&b| b == b';').next().unwrap_or(b"");
    media
        .trim_ascii()
        .eq_ignore_ascii_case(b"multipart/form-data")
}

/// Read all parameters before accepting a boundary. A second boundary is an error.
pub fn boundary(content_type: &[u8]) -> Result<Cow<'_, [u8]>, StatusCode> {
    parameters(content_type)?
        .boundary
        .filter(|value| !value.is_empty())
        .ok_or(StatusCode::BAD_REQUEST)
}

/// A MIME comment separates tokens. Parentheses inside a quoted value are data.
/// https://www.rfc-editor.org/rfc/rfc2045#section-5.1
pub(super) fn without_comments(header: &[u8]) -> Result<Cow<'_, [u8]>, StatusCode> {
    if memchr2(b'(', b')', header).is_none() {
        return Ok(Cow::Borrowed(header));
    }
    let mut out = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut quoted = false;
    let mut bytes = header.iter().enumerate();
    while let Some((i, byte)) = bytes.next() {
        match byte {
            b'\\' if quoted || depth > 0 => {
                bytes.next();
            }
            b'"' if depth == 0 => quoted = !quoted,
            b'(' if !quoted => {
                if depth == 0 {
                    out.extend_from_slice(&header[start..i]);
                    out.push(b' ');
                }
                depth += 1;
            }
            b')' if !quoted => {
                let Some(next_depth) = depth.checked_sub(1) else {
                    return Err(StatusCode::BAD_REQUEST);
                };
                depth = next_depth;
                if depth == 0 {
                    start = i + 1;
                }
            }
            _ => {}
        }
    }
    if depth != 0 || quoted {
        return Err(StatusCode::BAD_REQUEST);
    }
    if start == 0 {
        return Ok(Cow::Borrowed(header));
    }
    out.extend_from_slice(&header[start..]);
    Ok(Cow::Owned(out))
}

/// Character classes for parameter names (`1`) and unquoted values (`1` or `2`).
/// RFC 9110 section 5.6.2 `tchar` (`1`) plus `obs-text` (`2`) for non-UTF-8 boundaries.
/// https://www.rfc-editor.org/rfc/rfc9110#section-5.6.2
const PARAM_CHAR: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut b = 0usize;
    while b < 256 {
        let ch = b as u8;
        if ch.is_ascii_alphanumeric()
            || matches!(
                ch,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
        {
            table[b] = 1;
        } else if ch >= 0x80 {
            table[b] = 2;
        }
        b += 1;
    }
    table
};

/// Tracks extension parameter names on the stack for common headers before moving to a set.
enum SeenExtensions<'a> {
    Inline { buf: [&'a [u8]; 8], len: usize },
    Spilled(HashSet<Vec<u8>>),
}

impl<'a> SeenExtensions<'a> {
    fn new() -> Self {
        Self::Inline {
            buf: [&[]; 8],
            len: 0,
        }
    }

    fn insert(&mut self, key: &'a [u8]) -> bool {
        match self {
            Self::Inline { buf, len } => {
                if buf[..*len]
                    .iter()
                    .any(|prev| prev.eq_ignore_ascii_case(key))
                {
                    return false;
                }
                if *len < buf.len() {
                    buf[*len] = key;
                    *len += 1;
                    return true;
                }
                let mut set: HashSet<Vec<u8>> = buf[..*len]
                    .iter()
                    .map(|prev| prev.to_ascii_lowercase())
                    .collect();
                set.insert(key.to_ascii_lowercase());
                *self = Self::Spilled(set);
                true
            }
            Self::Spilled(set) => set.insert(key.to_ascii_lowercase()),
        }
    }
}

#[derive(Default)]
pub(super) struct Parameters<'a> {
    pub(super) boundary: Option<Cow<'a, [u8]>>,
    pub(super) name: Option<Cow<'a, [u8]>>,
    pub(super) filename: Option<Cow<'a, [u8]>>,
}

/// Parameter names ignore case. A semicolon inside quotes belongs to the value.
/// https://www.rfc-editor.org/rfc/rfc9110#section-5.6.6
pub(super) fn parameters(header: &[u8]) -> Result<Parameters<'_>, StatusCode> {
    let mut params = Parameters::default();
    let Some(start) = memchr(b';', header) else {
        return Ok(params);
    };
    let mut rest = &header[start..];
    let mut extensions = SeenExtensions::new();
    while let Some(next) = rest.strip_prefix(b";") {
        rest = next.trim_ascii_start();
        if rest.is_empty() || rest.starts_with(b";") {
            continue;
        }
        let eq = memchr2(b'=', b';', rest).ok_or(StatusCode::BAD_REQUEST)?;
        let key = rest[..eq].trim_ascii_end();
        if rest[eq] != b'=' || key.is_empty() || !key.iter().all(|&b| PARAM_CHAR[b as usize] == 1) {
            return Err(StatusCode::BAD_REQUEST);
        }
        rest = rest[eq + 1..].trim_ascii_start();
        let value = if let Some(quoted) = rest.strip_prefix(b"\"") {
            rest = quoted;
            let value = quoted_value(&mut rest)?;
            rest = rest.trim_ascii_start();
            if !rest.is_empty() && !rest.starts_with(b";") {
                return Err(StatusCode::BAD_REQUEST);
            }
            value
        } else {
            let end = memchr(b';', rest).unwrap_or(rest.len());
            let value = rest[..end].trim_ascii_end();
            rest = &rest[end..];
            if value.is_empty() || !value.iter().all(|&b| PARAM_CHAR[b as usize] != 0) {
                return Err(StatusCode::BAD_REQUEST);
            }
            Cow::Borrowed(value)
        };
        let repeated = match key {
            k if k.eq_ignore_ascii_case(b"name") => params.name.replace(value).is_some(),
            k if k.eq_ignore_ascii_case(b"filename") => params.filename.replace(value).is_some(),
            k if k.eq_ignore_ascii_case(b"boundary") => params.boundary.replace(value).is_some(),
            _ => !extensions.insert(key),
        };
        if repeated {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(params)
}

/// php-src decodes only an escaped quote or backslash. Keep other backslashes.
/// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/rfc1867.c#L519-L534
fn quoted_value<'a>(rest: &mut &'a [u8]) -> Result<Cow<'a, [u8]>, StatusCode> {
    let bytes = *rest;
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while let Some(pos) = memchr2(b'"', b'\\', &bytes[i..]) {
        i += pos;
        if bytes[i] == b'"' {
            *rest = &bytes[i + 1..];
            if start == 0 {
                return Ok(Cow::Borrowed(&bytes[..i]));
            }
            out.extend_from_slice(&bytes[start..i]);
            return Ok(Cow::Owned(out));
        }
        if matches!(bytes.get(i + 1), Some(b'\\' | b'"')) {
            out.extend_from_slice(&bytes[start..i]);
            i += 1;
            start = i;
        }
        i += 1;
    }
    Err(StatusCode::BAD_REQUEST)
}
