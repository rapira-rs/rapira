//! Push-based HTTP middleware contract for Rapira.
//!
//! Each middleware declares its active phases at boot so unused phases cost one bit check.
//! Request hooks run outer to inner. Response head hooks run inner to outer
//! and apply only to outer middlewares `0..idx` when middleware `idx` short-circuits.

pub mod coding;
pub mod compress;
pub mod static_files;

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use http::{Extensions, HeaderMap, Method, Uri, Version};

pub use rapira_net::PeerAddr;

/// Connection peer metadata attached to each request.
#[derive(Debug, Clone)]
pub struct Peer {
    pub remote: PeerAddr,
    pub server: PeerAddr,
    pub https: bool,
    pub tls: Option<Arc<rapira_net::TlsInfo>>,
    pub received_at: f64,
}

/// Bitmask of lifecycle phases a middleware participates in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Phases(u8);

impl Phases {
    pub const NONE: Self = Self(0);
    pub const REQUEST: Self = Self(1 << 0);
    pub const RESPONSE_HEAD: Self = Self(1 << 1);

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

/// The request hooks share this mutable context.
#[derive(Debug)]
pub struct RequestCtx {
    pub method: Method,
    pub uri: Uri,
    pub version: Version,
    pub headers: HeaderMap,
    pub peer: Peer,
    pub extensions: Extensions,
}

impl RequestCtx {
    pub fn new(parts: http::request::Parts, peer: Peer) -> Self {
        Self {
            method: parts.method,
            uri: parts.uri,
            version: parts.version,
            headers: parts.headers,
            peer,
            extensions: Extensions::new(),
        }
    }
}

/// Mutable response status and headers passed to Phase-2 hooks before wire framing.
#[derive(Clone, Debug)]
pub struct ResponseHead {
    pub status: u16,
    pub headers: HeaderMap,
    /// Known uncompressed body length when available before streaming begins.
    pub known_len: Option<u64>,
    /// Length of a body that PHP supplied for HEAD. Use it for negotiation only.
    pub omitted_len: Option<u64>,
    /// A file slice can occur in the response. Keep its bytes unchanged.
    pub no_transform: bool,
}

impl ResponseHead {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: HeaderMap::new(),
            known_len: None,
            omitted_len: None,
            no_transform: false,
        }
    }
}

/// The full representation determines `Vary` for both 206 and 304.
#[derive(Clone, Debug)]
pub struct RepresentationMeta {
    pub content_type: http::header::HeaderValue,
    pub len: u64,
}

/// Flush mode applied after encoding a body chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushMode {
    /// Buffer encoded output until the encoder emits full blocks.
    None,
    /// Flush buffered encoded bytes so the client receives incremental output.
    Sync,
    /// Finalize the encoded stream and emit any trailer bytes.
    Finish,
}

/// Push-based body transform (for example gzip or zstd compression).
pub trait BodyEncoder: Send {
    fn encode(&mut self, chunk: &[u8], mode: FlushMode, out: &mut Vec<u8>) -> io::Result<()>;
}

/// Asynchronous byte stream for short-circuit responses that stream beyond the initial chunk.
pub trait BodyStream: Send + Unpin {
    fn poll_next_chunk(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Bytes>>>;
}

/// Response returned directly by a Phase-1 middleware without reaching PHP.
pub struct ShortResponse {
    pub head: ResponseHead,
    /// Complete body for full responses, or eager first chunk for streamed responses.
    pub body: Bytes,
    /// Remaining chunks when the response streams past `body`.
    pub rest: Option<Box<dyn BodyStream>>,
}

impl ShortResponse {
    pub fn full(head: ResponseHead, body: Bytes) -> Self {
        Self {
            head,
            body,
            rest: None,
        }
    }
}

/// Only the outer middleware can change this response.
pub struct ShortCircuit {
    pub outer_depth: usize,
    pub response: ShortResponse,
    pub extensions: Extensions,
}

/// Synchronous fast path or async future returned by `Middleware::on_request`.
pub enum RequestStep<'a> {
    Next,
    Respond(ShortResponse),
    Async(Pin<Box<dyn Future<Output = Option<ShortResponse>> + Send + 'a>>),
}

/// Host-side HTTP middleware stage applied in config order with index 0 outermost.
pub trait Middleware: Send + Sync + 'static {
    fn phases(&self) -> Phases;

    fn on_request<'a>(&'a self, req: &'a mut RequestCtx) -> RequestStep<'a> {
        let _ = req;
        RequestStep::Next
    }

    fn on_response_head(
        &self,
        is_head: bool,
        extensions: &Extensions,
        head: &mut ResponseHead,
    ) -> Option<Box<dyn BodyEncoder>> {
        let _ = (is_head, extensions, head);
        None
    }
}

/// Compiled middleware list tracking the union of active phases.
pub struct MiddlewareChain {
    all: Vec<Arc<dyn Middleware>>,
    active: Phases,
}

impl MiddlewareChain {
    pub fn new(middlewares: Vec<Arc<dyn Middleware>>) -> Self {
        let active = middlewares
            .iter()
            .fold(Phases::NONE, |acc, mw| acc.union(mw.phases()));
        Self {
            all: middlewares,
            active,
        }
    }

    #[inline]
    pub fn has_request(&self) -> bool {
        self.active.contains(Phases::REQUEST)
    }

    /// Run request hooks in order. A direct response takes the request extensions.
    pub async fn run_request(&self, req: &mut RequestCtx) -> Option<ShortCircuit> {
        for (idx, mw) in self.all.iter().enumerate() {
            if !mw.phases().contains(Phases::REQUEST) {
                continue;
            }
            let response = match mw.on_request(req) {
                RequestStep::Next => continue,
                RequestStep::Respond(res) => Some(res),
                RequestStep::Async(fut) => fut.await,
            };
            if let Some(response) = response {
                return Some(ShortCircuit {
                    outer_depth: idx,
                    response,
                    extensions: std::mem::take(&mut req.extensions),
                });
            }
        }
        None
    }

    /// Run response hooks from inner to outer. Only one middleware can supply an encoder.
    pub fn run_response_head(
        &self,
        outer_depth: Option<usize>,
        is_head: bool,
        extensions: &Extensions,
        head: &mut ResponseHead,
    ) -> Option<Box<dyn BodyEncoder>> {
        if !self.active.contains(Phases::RESPONSE_HEAD) {
            return None;
        }
        let mut encoder = None;
        let limit = outer_depth.map_or(self.all.len(), |d| d.min(self.all.len()));
        for mw in self.all[..limit].iter().rev() {
            if mw.phases().contains(Phases::RESPONSE_HEAD)
                && let Some(enc) = mw.on_response_head(is_head, extensions, head)
            {
                assert!(
                    encoder.is_none(),
                    "at most one middleware may supply a BodyEncoder"
                );
                encoder = Some(enc);
            }
        }
        encoder
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::{HeaderName, HeaderValue};
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    fn test_ctx() -> RequestCtx {
        RequestCtx {
            method: Method::GET,
            uri: Uri::from_static("/hello"),
            version: Version::HTTP_11,
            headers: HeaderMap::new(),
            peer: Peer {
                remote: PeerAddr::Inet(([127, 0, 0, 1], 40000).into()),
                server: PeerAddr::Inet(([127, 0, 0, 1], 8000).into()),
                https: false,
                tls: None,
                received_at: 0.0,
            },
            extensions: Extensions::new(),
        }
    }

    struct TraceMw {
        name: &'static str,
        short_circuit: bool,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl Middleware for TraceMw {
        fn phases(&self) -> Phases {
            Phases::REQUEST.union(Phases::RESPONSE_HEAD)
        }

        fn on_request<'a>(&'a self, req: &'a mut RequestCtx) -> RequestStep<'a> {
            req.headers.append(
                HeaderName::from_static("x-trace"),
                HeaderValue::from_str(&format!("{}-in", self.name)).unwrap(),
            );
            self.log.lock().unwrap().push(format!("{}-req", self.name));
            if self.short_circuit {
                return RequestStep::Async(Box::pin(async {
                    Some(ShortResponse::full(ResponseHead::new(204), Bytes::new()))
                }));
            }
            RequestStep::Next
        }

        fn on_response_head(
            &self,
            _is_head: bool,
            _extensions: &Extensions,
            head: &mut ResponseHead,
        ) -> Option<Box<dyn BodyEncoder>> {
            head.headers.append(
                HeaderName::from_static("x-trace"),
                HeaderValue::from_str(&format!("{}-out", self.name)).unwrap(),
            );
            self.log.lock().unwrap().push(format!("{}-head", self.name));
            None
        }
    }

    fn poll_ready<F: Future>(fut: F) -> F::Output {
        let mut fut = std::pin::pin!(fut);
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("expected synchronous completion"),
        }
    }

    #[test]
    fn onion_order_runs_outer_to_inner_then_inner_to_outer() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let chain = MiddlewareChain::new(vec![
            Arc::new(TraceMw {
                name: "outer",
                short_circuit: false,
                log: Arc::clone(&log),
            }),
            Arc::new(TraceMw {
                name: "inner",
                short_circuit: false,
                log: Arc::clone(&log),
            }),
        ]);
        let mut ctx = test_ctx();
        assert!(poll_ready(chain.run_request(&mut ctx)).is_none());
        let mut head = ResponseHead::new(200);
        chain.run_response_head(None, false, &ctx.extensions, &mut head);

        assert_eq!(
            *log.lock().unwrap(),
            vec!["outer-req", "inner-req", "inner-head", "outer-head"]
        );
    }

    #[test]
    fn short_circuit_unwinds_only_outer_middlewares() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let chain = MiddlewareChain::new(vec![
            Arc::new(TraceMw {
                name: "outer",
                short_circuit: false,
                log: Arc::clone(&log),
            }),
            Arc::new(TraceMw {
                name: "mid",
                short_circuit: true,
                log: Arc::clone(&log),
            }),
            Arc::new(TraceMw {
                name: "inner",
                short_circuit: false,
                log: Arc::clone(&log),
            }),
        ]);
        let mut ctx = test_ctx();
        let mut reply = poll_ready(chain.run_request(&mut ctx)).expect("short circuit");
        chain.run_response_head(
            Some(reply.outer_depth),
            false,
            &reply.extensions,
            &mut reply.response.head,
        );

        assert_eq!(
            *log.lock().unwrap(),
            vec!["outer-req", "mid-req", "outer-head"]
        );
    }

    struct SyncShortMw;

    impl Middleware for SyncShortMw {
        fn phases(&self) -> Phases {
            Phases::REQUEST
        }

        fn on_request<'a>(&'a self, _req: &'a mut RequestCtx) -> RequestStep<'a> {
            RequestStep::Respond(ShortResponse::full(
                ResponseHead::new(200),
                Bytes::from_static(b"fast"),
            ))
        }
    }

    #[test]
    fn synchronous_respond_short_circuits_without_async_boxing() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let chain = MiddlewareChain::new(vec![
            Arc::new(TraceMw {
                name: "outer",
                short_circuit: false,
                log: Arc::clone(&log),
            }),
            Arc::new(SyncShortMw),
            Arc::new(TraceMw {
                name: "inner",
                short_circuit: false,
                log: Arc::clone(&log),
            }),
        ]);
        let mut ctx = test_ctx();
        let reply = poll_ready(chain.run_request(&mut ctx)).expect("short circuit");
        assert_eq!(reply.outer_depth, 1);
        assert_eq!(reply.response.body, Bytes::from_static(b"fast"));
        assert_eq!(*log.lock().unwrap(), vec!["outer-req"]);
    }

    struct DummyEncoder;

    impl BodyEncoder for DummyEncoder {
        fn encode(
            &mut self,
            _chunk: &[u8],
            _mode: FlushMode,
            _out: &mut Vec<u8>,
        ) -> io::Result<()> {
            Ok(())
        }
    }

    struct EncoderMw;

    impl Middleware for EncoderMw {
        fn phases(&self) -> Phases {
            Phases::RESPONSE_HEAD
        }

        fn on_response_head(
            &self,
            _is_head: bool,
            _extensions: &Extensions,
            _head: &mut ResponseHead,
        ) -> Option<Box<dyn BodyEncoder>> {
            Some(Box::new(DummyEncoder))
        }
    }

    #[test]
    #[should_panic(expected = "at most one middleware may supply a BodyEncoder")]
    fn run_response_head_panics_when_two_middlewares_supply_encoders() {
        let chain = MiddlewareChain::new(vec![Arc::new(EncoderMw), Arc::new(EncoderMw)]);
        let mut head = ResponseHead::new(200);
        let _ = chain.run_response_head(None, false, &Extensions::new(), &mut head);
    }
}
