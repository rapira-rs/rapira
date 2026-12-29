//! Unified HTTP response head normalizer, wire framing, encoding, and PHP-to-IO handoff.

mod body;
mod slot;
#[cfg(test)]
mod tests;

use crate::middleware::{
    BodyEncoder, BodyStream, FlushMode, MiddlewareChain, ResponseHead, ShortCircuit,
};
use bytes::Bytes;
use http::header::{
    CACHE_CONTROL, CONNECTION, CONTENT_LENGTH, HeaderName, HeaderValue, TE, TRAILER,
    TRANSFER_ENCODING, UPGRADE,
};
use http::{Extensions, HeaderMap, Response, StatusCode};
use tokio::sync::mpsc;

use body::{StreamBody, encode};

/// The blocking pool encodes complete bodies and interactive chunks above this size.
const INLINE_ENCODE_MAX: usize = 128 << 10;

pub(crate) use body::ResponseBody;
#[cfg(test)]
pub(crate) use slot::INTERIM_CHANNEL_CAP;
pub(crate) use slot::{Chunk, HttpResponder, ResponseSlot, SlotEvent, Start};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WireProtocol {
    Http1,
    Http2,
    Http3,
}

/// True for HTTP statuses that carry no message body (RFC 9112 §6.3: 1xx, 204, 304).
/// https://www.rfc-editor.org/rfc/rfc9112#section-6.3
#[inline]
pub(crate) fn is_bodiless_status(status: u16) -> bool {
    status < 200 || matches!(status, 204 | 304)
}

#[inline]
pub(crate) fn is_hop_by_hop(name: &HeaderName) -> bool {
    *name == CONTENT_LENGTH
        || *name == TRANSFER_ENCODING
        || *name == CONNECTION
        || *name == UPGRADE
        || *name == TRAILER
        || *name == TE
        || name.as_str() == "keep-alive"
        || name.as_str() == "proxy-connection"
}

/// Strips hop-by-hop headers (RFC 9110 §7.6.1) plus any header names listed in `Connection`.
/// Preserves `Trailer` on HTTP/2 and HTTP/3 so responses can declare trailing fields.
pub(crate) fn strip_hop_by_hop(headers: &mut HeaderMap, wire: WireProtocol) {
    if headers.is_empty() || !headers.keys().any(is_hop_by_hop) {
        return;
    }
    const KEEP_ALIVE: HeaderName = HeaderName::from_static("keep-alive");
    const PROXY_CONNECTION: HeaderName = HeaderName::from_static("proxy-connection");
    if headers.contains_key(CONNECTION) {
        let mut nominated: Vec<HeaderName> = Vec::new();
        for val in headers.get_all(CONNECTION) {
            if let Ok(text) = val.to_str() {
                for token in text.split(',') {
                    let token = token.trim();
                    if !token.is_empty()
                        && let Ok(name) = HeaderName::from_bytes(token.as_bytes())
                    {
                        nominated.push(name);
                    }
                }
            }
        }
        for name in nominated {
            headers.remove(&name);
        }
    }
    headers.remove(CONTENT_LENGTH);
    headers.remove(TRANSFER_ENCODING);
    headers.remove(CONNECTION);
    headers.remove(KEEP_ALIVE);
    headers.remove(UPGRADE);
    if wire == WireProtocol::Http1 {
        headers.remove(TRAILER);
    }
    headers.remove(TE);
    headers.remove(PROXY_CONNECTION);
}

/// Builds a standardized host refusal response (`Cache-Control: private, no-store`).
/// Emits `Connection: close` on HTTP/1.x only.
pub(crate) fn refusal(status: StatusCode, wire: WireProtocol) -> Response<ResponseBody> {
    let mut res = Response::new(ResponseBody::Empty);
    *res.status_mut() = status;
    let hdrs = res.headers_mut();
    hdrs.insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    if wire == WireProtocol::Http1 {
        hdrs.insert(CONNECTION, HeaderValue::from_static("close"));
    }
    res
}

enum ResponseSource {
    Complete {
        body: Bytes,
        truncated: bool,
        trailers: Option<HeaderMap>,
    },
    SingleFile {
        file: std::fs::File,
        offset: u64,
        len: u64,
    },
    PhpStream {
        rx: mpsc::Receiver<Chunk>,
    },
    MiddlewareStream {
        first: Bytes,
        rest: Box<dyn BodyStream>,
    },
}

struct ResponseSpec {
    head: ResponseHead,
    outer_depth: Option<usize>,
    source: ResponseSource,
    needs_hop_strip: bool,
}

async fn encode_complete(
    encoder: Option<Box<dyn BodyEncoder>>,
    body: Bytes,
    finish: bool,
) -> Result<Bytes, StatusCode> {
    let Some(mut encoder) = encoder else {
        return Ok(body);
    };
    let mode = if finish {
        FlushMode::Finish
    } else {
        FlushMode::Sync
    };
    let inline = body.len() <= INLINE_ENCODE_MAX;
    let mut run = move || encode(encoder.as_mut(), &body, mode);
    if inline {
        run()
    } else {
        tokio::task::spawn_blocking(run)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    }
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// Single HTTP response normalizer shared by Middleware short-circuits, CGI, and Dispatcher responses.
async fn build_response(
    chain: &MiddlewareChain,
    wire: WireProtocol,
    is_head: bool,
    closing: bool,
    extensions: &Extensions,
    spec: ResponseSpec,
) -> Result<Response<ResponseBody>, StatusCode> {
    let ResponseSpec {
        mut head,
        outer_depth,
        source,
        needs_hop_strip,
    } = spec;

    let truncated_complete = matches!(
        source,
        ResponseSource::Complete {
            truncated: true,
            ..
        }
    );

    if head.status < 200 {
        let mut res = Response::new(ResponseBody::Empty);
        *res.status_mut() = StatusCode::BAD_GATEWAY;
        if wire == WireProtocol::Http1 && (closing || truncated_complete) {
            res.headers_mut()
                .insert(CONNECTION, HeaderValue::from_static("close"));
        }
        return Ok(res);
    }

    let declared_len = head.known_len;
    let bodiless = is_head || is_bodiless_status(head.status);
    head.known_len = if bodiless {
        declared_len
    } else {
        match &source {
            ResponseSource::Complete {
                truncated: true, ..
            } => None,
            ResponseSource::Complete { body, .. } => declared_len.or(Some(body.len() as u64)),
            ResponseSource::SingleFile { len, .. } => declared_len.or(Some(*len)),
            ResponseSource::PhpStream { .. } | ResponseSource::MiddlewareStream { .. } => {
                declared_len
            }
        }
    };

    if needs_hop_strip {
        strip_hop_by_hop(&mut head.headers, wire);
    }
    let encoder = chain.run_response_head(outer_depth, is_head, extensions, &mut head);
    let bodiless = bodiless || is_bodiless_status(head.status);
    let status = StatusCode::from_u16(head.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut headers = head.headers;
    if wire == WireProtocol::Http1 && (closing || (truncated_complete && bodiless)) {
        headers.insert(CONNECTION, HeaderValue::from_static("close"));
    }

    let allow_trailers = matches!(wire, WireProtocol::Http2 | WireProtocol::Http3);
    let resp_body = if bodiless {
        if is_head
            && !matches!(head.status, 204 | 304)
            && encoder.is_none()
            && let Some(cl) = head.known_len
        {
            headers.insert(CONTENT_LENGTH, HeaderValue::from(cl));
        }
        ResponseBody::Empty
    } else {
        match source {
            ResponseSource::Complete {
                body,
                truncated,
                trailers,
            } => {
                let under_run =
                    !truncated && declared_len.is_some_and(|cl| (body.len() as u64) < cl);
                if truncated || under_run {
                    let hint_len = (under_run && encoder.is_none())
                        .then_some(declared_len)
                        .flatten();
                    let wire_bytes = encode_complete(encoder, body, false).await?;
                    ResponseBody::Stream(Box::new(StreamBody::truncated(
                        (!wire_bytes.is_empty()).then_some(wire_bytes),
                        hint_len,
                    )))
                } else {
                    let trailers = allow_trailers
                        .then_some(trailers)
                        .flatten()
                        .filter(|m| !m.is_empty());
                    let wire_bytes = encode_complete(encoder, body, true).await?;
                    if wire_bytes.is_empty() && trailers.is_none() {
                        ResponseBody::Empty
                    } else {
                        ResponseBody::Once {
                            data: (!wire_bytes.is_empty()).then_some(wire_bytes),
                            trailers,
                        }
                    }
                }
            }
            ResponseSource::SingleFile { file, offset, len } => ResponseBody::Stream(Box::new(
                StreamBody::single_file(file, offset, len, encoder, declared_len),
            )),
            ResponseSource::PhpStream { rx } => {
                if !allow_trailers && encoder.is_none() && head.known_len == Some(0) {
                    ResponseBody::Empty
                } else {
                    ResponseBody::Stream(Box::new(StreamBody::php(
                        rx,
                        encoder,
                        declared_len,
                        allow_trailers,
                    )))
                }
            }
            ResponseSource::MiddlewareStream { first, rest } => ResponseBody::Stream(Box::new(
                StreamBody::middleware(first, rest, encoder, declared_len),
            )),
        }
    };

    let mut res = Response::new(resp_body);
    *res.status_mut() = status;
    *res.headers_mut() = headers;
    Ok(res)
}

/// Converts a Phase-1 middleware `ShortResponse` into a response, running outer Phase-2 hooks.
pub(crate) async fn build_short_response(
    chain: &MiddlewareChain,
    wire: WireProtocol,
    is_head: bool,
    closing: bool,
    reply: ShortCircuit,
) -> Result<Response<ResponseBody>, StatusCode> {
    let short = reply.response;
    let source = match short.rest {
        Some(rest) => ResponseSource::MiddlewareStream {
            first: short.body,
            rest,
        },
        None => ResponseSource::Complete {
            body: short.body,
            truncated: false,
            trailers: None,
        },
    };
    build_response(
        chain,
        wire,
        is_head,
        closing,
        &reply.extensions,
        ResponseSpec {
            head: short.head,
            outer_depth: Some(reply.outer_depth),
            source,
            needs_hop_strip: true,
        },
    )
    .await
}

/// Converts a PHP `Start` message into a `Response<ResponseBody>`, or a refusal `StatusCode`.
pub(crate) async fn build_php_response(
    chain: &MiddlewareChain,
    wire: WireProtocol,
    is_head: bool,
    closing: bool,
    extensions: &Extensions,
    start: Start,
) -> Result<Response<ResponseBody>, StatusCode> {
    let spec = match start {
        Start::Error(code) => {
            return Err(StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR));
        }
        Start::Complete {
            head,
            body,
            truncated,
            needs_hop_strip,
            trailers,
        } => ResponseSpec {
            head,
            outer_depth: None,
            source: ResponseSource::Complete {
                body,
                truncated,
                trailers,
            },
            needs_hop_strip,
        },
        Start::File {
            head,
            file,
            offset,
            len,
            needs_hop_strip,
        } => ResponseSpec {
            head,
            outer_depth: None,
            source: ResponseSource::SingleFile { file, offset, len },
            needs_hop_strip,
        },
        Start::Stream {
            head,
            rx,
            needs_hop_strip,
        } => ResponseSpec {
            head,
            outer_depth: None,
            source: ResponseSource::PhpStream { rx },
            needs_hop_strip,
        },
    };
    build_response(chain, wire, is_head, closing, extensions, spec).await
}
