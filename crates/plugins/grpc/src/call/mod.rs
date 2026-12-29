//! gRPC call state, response writes, metadata and `ErrorDetail` normalization.

#[cfg(test)]
mod tests;

use std::ffi::CStr;
use std::sync::Arc;
use std::time::Instant;

use base64::Engine as _;
use base64::alphabet;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD_NO_PAD};
use bytes::Bytes;
use connectrpc::http::header::{HeaderMap, HeaderName, HeaderValue};
use connectrpc::{ConnectError, ErrorDetail, Protocol};
use rapira_sapi::stream;
use rapira_sapi::types::Addr;
use rapira_sapi::work::{BudgetLease, Held, Outcome};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Copy)]
pub(crate) struct Deadline {
    pub at: Instant,
    pub unix: f64,
}

pub(crate) fn expired(until: Option<Instant>) -> bool {
    until.is_some_and(|at| Instant::now() >= at)
}

/// One call with one request message. `message` is the binary protobuf encoding of the method's input message.
pub(crate) struct Call {
    /// `package.Service/Method`, without a leading slash.
    pub method: Arc<str>,
    pub protocol: Protocol,
    /// The request headers as received. `for_each_context_field()` drops transport names and streams printable text values alongside pre-decoded `-bin` values.
    pub metadata: HeaderMap,
    pub deadline: Option<Deadline>,
    pub remote: Addr,
    pub tls: Option<Arc<rapira_net::TlsInfo>>,
    pub message: Bytes,
    pub received_at: f64,
}

impl Call {
    pub(crate) fn until(&self) -> Option<Instant> {
        self.deadline.map(|d| d.at)
    }
}

/// The outcome of a unary call. The metadata is in wire form, where `-bin` values are unpadded base64.
pub(crate) struct UnaryReply {
    pub headers: HeaderMap,
    pub trailers: HeaderMap,
    /// The output message, or the status the call failed with.
    pub outcome: Result<Bytes, ConnectError>,
}

/// The start of a streaming response, in wire form. `trailers` are the trailers of a stream that ends with success.
#[derive(Debug)]
pub(crate) struct Head {
    pub headers: HeaderMap,
    pub trailers: HeaderMap,
}

/// One step of a streaming response after its head. A sender that drops with no `End` and no `Fail` means that PHP lost the call.
#[derive(Debug)]
pub(crate) enum Part {
    /// The binary protobuf encoding of one output message.
    Message(Bytes),
    End,
    /// The status that the call failed with. It carries the trailers.
    Fail(ConnectError),
}

/// One metadata name with values in arrival or add order. `-bin` values are raw bytes.
#[derive(Debug, PartialEq)]
pub struct MetadataField {
    pub name: HeaderName,
    pub values: Vec<Vec<u8>>,
}

/// Request `-bin` values use the standard alphabet with or without padding. Implementations "MUST accept padded and un-padded values". See https://github.com/grpc/grpc/blob/master/doc/PROTOCOL-HTTP2.md#requests
const BIN_DECODE: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Names that the transport owns: gRPC and Connect control fields, content framing, Connect trailers in the head, and the HTTP connection-specific fields. `name` is lower-case.
fn reserved(name: &str) -> bool {
    const PREFIXES: [&str; 4] = ["grpc-", "connect-", "content-", "trailer-"];
    const NAMES: [&str; 9] = [
        "te",
        "trailer",
        "connection",
        "keep-alive",
        "proxy-connection",
        "transfer-encoding",
        "upgrade",
        "host",
        "accept-encoding",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p)) || NAMES.contains(&name)
}

/// The Metadata rule for a text value: printable ASCII, 0x20 to 0x7E.
fn printable(value: &[u8]) -> bool {
    value.iter().all(|b| (0x20..=0x7e).contains(b))
}

/// A metadata name that carries binary values.
fn is_binary(name: &[u8]) -> bool {
    name.ends_with(b"-bin")
}

/// Yields printable text values for `name` directly from `headers` without copying.
fn printable_values<'a>(
    headers: &'a HeaderMap,
    name: &'a HeaderName,
) -> impl Iterator<Item = &'a [u8]> + 'a {
    headers.get_all(name).iter().filter_map(move |v| {
        let bytes = v.as_bytes();
        if printable(bytes) {
            Some(bytes)
        } else {
            tracing::debug!(target: "grpc", "dropped a non-printable {name} value");
            None
        }
    })
}

fn decode_bin_values(headers: &HeaderMap, name: &HeaderName) -> Vec<Vec<u8>> {
    let mut values = Vec::new();
    for v in headers.get_all(name) {
        for piece in v.as_bytes().split(|&b| b == b',').map(<[u8]>::trim_ascii) {
            match BIN_DECODE.decode(piece) {
                Ok(decoded) => values.push(decoded),
                Err(e) => {
                    tracing::debug!(target: "grpc", "dropped an undecodable {name} value: {e}");
                }
            }
        }
    }
    values
}

/// Decodes only `-bin` request headers into `MetadataField` entries.
/// Call this before Zend allocation runs so decoded buffers live outside Zend bailout frames.
/// A `-bin` value is split on "," first: "Implementations must split Binary-Headers on "," before decoding the Base64-encoded values." https://github.com/grpc/grpc/blob/master/doc/PROTOCOL-HTTP2.md#requests
/// The optional whitespace around "," follows the HTTP list rule. https://www.rfc-editor.org/rfc/rfc9110#section-5.6.1
pub fn decode_context_bin(headers: &HeaderMap) -> Vec<MetadataField> {
    let mut out = Vec::new();
    for name in headers.keys() {
        let key = name.as_str();
        if reserved(key) || !is_binary(key.as_bytes()) {
            continue;
        }
        let values = decode_bin_values(headers, name);
        if !values.is_empty() {
            out.push(MetadataField {
                name: name.clone(),
                values,
            });
        }
    }
    out
}

/// Streams `Context::$metadata` fields in header order without copying text values or header names.
/// It drops reserved names, non-printable text values, and keys with no values left.
/// `decoded_bin` must come from `decode_context_bin(headers)`.
pub fn for_each_context_field<'a>(
    headers: &'a HeaderMap,
    decoded_bin: &'a [MetadataField],
    mut visit: impl FnMut(&'a str, &mut dyn Iterator<Item = &'a [u8]>),
) {
    let mut bin_idx = 0usize;
    for name in headers.keys() {
        let key = name.as_str();
        if reserved(key) {
            continue;
        }
        if is_binary(key.as_bytes()) {
            if let Some(field) = decoded_bin.get(bin_idx)
                && field.name == name
            {
                let mut iter = field.values.iter().map(Vec::as_slice);
                visit(key, &mut iter);
                bin_idx += 1;
            }
            continue;
        }
        let mut iter = printable_values(headers, name).peekable();
        if iter.peek().is_some() {
            visit(key, &mut iter);
        }
    }
}

/// Validates a response metadata field name and text value before mutating call state.
/// Returns the lower-case header name.
pub fn validate_response_field(
    binary: bool,
    name: &[u8],
    value: &[u8],
) -> Result<HeaderName, &'static CStr> {
    let Ok(name) = HeaderName::from_bytes(name) else {
        return Err(c"the metadata name is not a valid header name");
    };
    // The Header-Name rule. See https://github.com/grpc/grpc/blob/master/doc/PROTOCOL-HTTP2.md#requests
    if !name
        .as_str()
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'z' | b'_' | b'-' | b'.'))
    {
        return Err(c"a metadata name must use only 0-9 a-z _ - .");
    }
    if reserved(name.as_str()) {
        return Err(c"the metadata name is reserved for the transport");
    }
    match (binary, is_binary(name.as_str().as_bytes())) {
        (false, true) => {
            return Err(
                c"a metadata name with the -bin suffix takes binary values: use addBinaryHeader() or addBinaryTrailer()",
            );
        }
        (true, false) => {
            return Err(c"a binary metadata name must have the -bin suffix");
        }
        _ => {}
    }
    if !binary && !printable(value) {
        return Err(c"a text metadata value must be printable ASCII");
    }
    Ok(name)
}

/// Response metadata in wire form. `-bin` values are base64 without padding, because implementations "should emit un-padded values" (PROTOCOL-HTTP2 Requests).
/// A text value loses its edge spaces. An HTTP/2 field value "MUST NOT start or end with an ASCII whitespace character" (https://www.rfc-editor.org/rfc/rfc9113#section-8.2.1), and for gRPC "it may be stripped" (PROTOCOL-HTTP2 Requests).
pub(crate) fn wire(fields: &[MetadataField]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for MetadataField { name, values } in fields {
        let binary = is_binary(name.as_str().as_bytes());
        for v in values {
            let value = if binary {
                HeaderValue::try_from(STANDARD_NO_PAD.encode(v))
            } else {
                HeaderValue::from_bytes(v.trim_ascii())
            };
            map.append(
                name.clone(),
                value.expect("add accepts only printable ASCII text, and base64 is ASCII"),
            );
        }
    }
    map
}

/// Normalizes a PHP `ErrorDetail` into a `connectrpc::ErrorDetail` with unpadded base64 value bytes.
/// A Connect detail carries the bare type name; gRPC and gRPC-Web keep the `google.protobuf.Any` type URL whole, because connectrpc adds `type.googleapis.com/` only to a name without `/`.
pub(crate) fn normalize_error_detail(
    protocol: Protocol,
    type_url: &[u8],
    value: &[u8],
) -> ErrorDetail {
    let whole_url = matches!(protocol, Protocol::Grpc | Protocol::GrpcWeb);
    let url = String::from_utf8_lossy(type_url);
    ErrorDetail {
        type_url: match url.rsplit_once('/') {
            Some((_, name)) if !whole_url => name.to_owned(),
            _ => url.into_owned(),
        },
        value: Some(STANDARD_NO_PAD.encode(value)),
        debug: None,
    }
}

/// Where the outcome of a call goes.
pub(crate) enum Reply {
    Unary(oneshot::Sender<UnaryReply>),
    Stream(StreamReply),
}

/// The two senders of a streaming response. The handler holds both receivers until the head arrives, then the response stream holds the receiver of `parts`. So a closed `parts` means in each phase that the plugin closed the call.
pub(crate) struct StreamReply {
    /// None after the head went out.
    head: Option<oneshot::Sender<Result<Head, ConnectError>>>,
    parts: mpsc::Sender<Part>,
    /// A trailer was added after the head went out. A stream that ends with success does not send it.
    late_trailer: bool,
}

impl StreamReply {
    pub(crate) fn new(
        head: oneshot::Sender<Result<Head, ConnectError>>,
        parts: mpsc::Sender<Part>,
    ) -> Self {
        Self {
            head: Some(head),
            parts,
            late_trailer: false,
        }
    }
}

/// The PHP adapter throws the corresponding exception after it drops the owned state.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verb {
    Ok,
    Finalized,
    Discarded,
    HeadersCommitted,
    BadField(&'static CStr),
}

/// Sends the head when it is not out yet, with both metadata halves as they are now. Returns false when the plugin closed the call.
fn commit(out: &mut StreamReply, headers: &[MetadataField], trailers: &[MetadataField]) -> bool {
    let Some(head) = out.head.take() else {
        return true;
    };
    head.send(Ok(Head {
        headers: wire(headers),
        trailers: wire(trailers),
    }))
    .is_ok()
}

/// Pure Rust state machine for one unary or server-streaming gRPC call.
pub(crate) struct CallState {
    req: Call,
    /// None after the outcome went out or the call was discarded. The call is then finalized.
    reply: Option<Reply>,
    discarded: bool,
    streaming: bool,
    headers: Vec<MetadataField>,
    trailers: Vec<MetadataField>,
    /// Decoded `-bin` metadata for `Context::$metadata` so Zend OOM bailout frames hold no `Drop` values.
    decoded_bin: Vec<MetadataField>,
    /// Reserved pool body-budget bytes held until `getMessage()` copies into PHP or the call drops.
    budget: Option<BudgetLease>,
}

impl CallState {
    /// Creates one open call state. A dropped `reply` reports a lost call as `INTERNAL` to the client.
    pub(crate) fn new(req: Call, reply: Reply) -> Self {
        Self {
            req,
            reply: Some(reply),
            discarded: false,
            streaming: false,
            headers: Vec::new(),
            trailers: Vec::new(),
            decoded_bin: Vec::new(),
            budget: None,
        }
    }

    pub(crate) fn attach_budget(&mut self, lease: BudgetLease) {
        self.budget = Some(lease);
    }

    pub(crate) fn request(&self) -> &Call {
        &self.req
    }

    pub(crate) fn is_stream(&self) -> bool {
        matches!(self.reply, Some(Reply::Stream(_)))
    }

    pub(crate) fn settled(&self) -> bool {
        self.reply.is_none()
    }

    /// A pending reply needs both an open receiver and a live call deadline.
    pub(crate) fn cancelled(&self) -> bool {
        self.discarded
            || self.reply.as_ref().is_some_and(|reply| {
                let closed = match reply {
                    Reply::Unary(tx) => tx.is_closed(),
                    Reply::Stream(out) => out.parts.is_closed(),
                };
                closed || expired(self.req.until())
            })
    }

    pub(crate) fn headers(&self) -> &[MetadataField] {
        &self.headers
    }

    pub(crate) fn trailers(&self) -> &[MetadataField] {
        &self.trailers
    }

    /// Decodes only `-bin` request headers into `self.decoded_bin` before Zend allocation runs.
    pub(crate) fn prepare_context_bin(&mut self) {
        self.decoded_bin = decode_context_bin(&self.req.metadata);
    }

    pub(crate) fn decoded_bin(&self) -> &[MetadataField] {
        &self.decoded_bin
    }

    pub(crate) fn release_context(&mut self) {
        self.decoded_bin = Vec::new();
        self.req.metadata = HeaderMap::new();
    }

    pub(crate) fn release_message(&mut self) {
        self.req.message = Bytes::new();
        self.budget = None;
    }

    /// Marks an open call discarded, drops its reply channel, and records an errored pool outcome once.
    pub(crate) fn discard(&mut self) {
        if self.settled() {
            return;
        }
        self.discarded = true;
        self.streaming = false;
        self.reply = None;
        Outcome::Failure.record();
    }

    /// Rejects a queued call whose worker failed to boot with `UNAVAILABLE`.
    pub(crate) fn shed(self) {
        let err = ConnectError::unavailable("the worker failed to boot");
        match self.reply {
            Some(Reply::Unary(reply)) => {
                let _ = reply.send(UnaryReply {
                    headers: HeaderMap::new(),
                    trailers: HeaderMap::new(),
                    outcome: Err(err),
                });
            }
            Some(Reply::Stream(StreamReply {
                head: Some(head), ..
            })) => {
                let _ = head.send(Err(err));
            }
            _ => {}
        }
    }

    /// Validates one response metadata entry, then adds it to its half. Checks the entry before call state so a bad entry gives `ValueError` on a finalized call too.
    pub(crate) fn add(&mut self, trailer: bool, binary: bool, name: &[u8], value: &[u8]) -> Verb {
        let name = match validate_response_field(binary, name, value) {
            Ok(name) => name,
            Err(error) => return Verb::BadField(error),
        };
        if self.is_finalized() {
            return Verb::Finalized;
        }
        // The first yield of a streaming response sent the headers. It also fixed the trailers of a stream that ends with success; fail() sends a later trailer.
        if let Some(Reply::Stream(out)) = self.reply.as_mut()
            && out.head.is_none()
        {
            if !trailer {
                return Verb::HeadersCommitted;
            }
            out.late_trailer = true;
        }
        let half = if trailer {
            &mut self.trailers
        } else {
            &mut self.headers
        };
        match half.iter_mut().find(|field| field.name == name) {
            Some(field) => field.values.push(value.to_vec()),
            None => half.push(MetadataField {
                name,
                values: vec![value.to_vec()],
            }),
        }
        Verb::Ok
    }

    fn settle(&mut self, sent: bool) -> Verb {
        if sent {
            Outcome::Success.record();
            Verb::Ok
        } else {
            self.discarded = true;
            Outcome::Failure.record();
            Verb::Discarded
        }
    }

    /// Sends the one outcome of the call, with both metadata halves in wire form. On a streaming response the outcome is a status: before the head it goes out with both halves; after the head it ends the stream with every trailer.
    /// # Safety
    /// For a stream, the calling thread must run an active PHP request.
    pub(crate) unsafe fn finish(&mut self, result: Result<&[u8], ConnectError>) -> Verb {
        if self.cancelled() {
            self.discard();
            return Verb::Discarded;
        }
        let Some(reply) = self.reply.take() else {
            return Verb::Finalized;
        };
        self.streaming = false;
        let trailers = wire(&self.trailers);
        // The receiver can drop after the cancelled() check.
        let sent = match (reply, result) {
            (Reply::Unary(reply), outcome) => reply
                .send(UnaryReply {
                    headers: wire(&self.headers),
                    trailers,
                    outcome: outcome.map(Bytes::copy_from_slice),
                })
                .is_ok(),
            (Reply::Stream(mut out), Err(err)) => match out.head.take() {
                Some(head) => head
                    .send(Err(err
                        .with_headers(wire(&self.headers))
                        .with_trailers(trailers)))
                    .is_ok(),
                // SAFETY: The caller runs the streaming PHP request.
                None => unsafe {
                    stream::send(
                        &out.parts,
                        Part::Fail(err.with_trailers(trailers)),
                        self.req.until(),
                    )
                },
            },
            (Reply::Stream(_), Ok(_)) => unreachable!("only UnaryCall has respond(string)"),
        };
        self.settle(sent)
    }

    /// Pre-generator check for `ServerStreamingCall::respond(\Generator)`.
    pub(crate) fn begin(&mut self) -> Verb {
        if self.cancelled() {
            self.discard();
            return Verb::Discarded;
        }
        if self.settled() || self.streaming {
            return Verb::Finalized;
        }
        self.streaming = true;
        Verb::Ok
    }

    /// Clears the active-generator flag when `respond(\Generator)` exits without finalizing.
    pub(crate) fn leave(&mut self) {
        self.streaming = false;
    }

    /// Sends one message of a streaming response. The first message commits the head before it. Returns false when the message has no destination and discards the call.
    /// # Safety
    /// The calling thread must run an active PHP request.
    pub(crate) unsafe fn send(&mut self, message: &[u8]) -> bool {
        if self.cancelled() {
            self.discard();
            return false;
        }
        // fail() inside the running generator finalized the call, so the generator gets the discard exception at its yield.
        let Some(Reply::Stream(out)) = self.reply.as_mut() else {
            return false;
        };
        // SAFETY: The caller runs the streaming PHP request.
        let sent = commit(out, &self.headers, &self.trailers)
            && unsafe {
                stream::send(
                    &out.parts,
                    Part::Message(Bytes::copy_from_slice(message)),
                    self.req.until(),
                )
            };
        if !sent {
            self.discard();
            return false;
        }
        true
    }

    /// After the generator ends, sends the head of a stream with no message, then the end of the stream.
    /// # Safety
    /// The calling thread must run an active PHP request.
    pub(crate) unsafe fn end(&mut self) {
        self.streaming = false;
        if self.cancelled() {
            self.discard();
            return;
        }
        // fail() inside the running generator finalized the call.
        let Some(Reply::Stream(mut out)) = self.reply.take() else {
            return;
        };
        // SAFETY: The caller runs the streaming PHP request.
        let sent = commit(&mut out, &self.headers, &self.trailers)
            && unsafe { stream::send(&out.parts, Part::End, self.req.until()) };
        if out.late_trailer {
            tracing::debug!(
                target: "grpc",
                "{}: a trailer added after the first yield is not sent",
                self.req.method
            );
        }
        let _ = self.settle(sent);
    }
}
