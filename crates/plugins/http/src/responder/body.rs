//! Concrete `http_body::Body` and unified streaming, sendfile, encoder, and abort state machine.

use std::fmt;
use std::fs::File;
use std::future::Future;
use std::io;
use std::os::fd::AsRawFd as _;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use crate::middleware::{BodyEncoder, BodyStream, FlushMode};
use bytes::Bytes;
use http::HeaderMap;
use http_body::{Body, Frame, SizeHint};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::slot::Chunk;

const SENDFILE_SLICE: usize = 256 << 10;

/// Error returned from `ResponseBody::poll_frame` so `hyper` drops the connection without writing a chunk terminator.
#[derive(Debug)]
pub(crate) struct StreamAbort;

impl fmt::Display for StreamAbort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("response stream aborted")
    }
}

impl std::error::Error for StreamAbort {}

/// Encode a body chunk with the requested flush mode.
pub(super) fn encode(
    encoder: &mut dyn BodyEncoder,
    input: &[u8],
    mode: FlushMode,
) -> io::Result<Bytes> {
    let mut out = Vec::new();
    encoder.encode(input, mode, &mut out)?;
    Ok(Bytes::from(out))
}

struct FileRead {
    file: File,
    buf: Vec<u8>,
    result: io::Result<usize>,
}

/// Reads a `sendFile()` slice asynchronously via `spawn_blocking`.
struct ActiveFile {
    file: Option<File>,
    offset: u64,
    remaining: u64,
    in_flight: Option<JoinHandle<FileRead>>,
}

impl ActiveFile {
    fn new(file: File, offset: u64, len: u64) -> Self {
        Self {
            file: Some(file),
            offset,
            remaining: len,
            in_flight: None,
        }
    }

    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes, ()>>> {
        loop {
            if let Some(handle) = &mut self.in_flight {
                let out = match Pin::new(handle).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(out) => {
                        self.in_flight = None;
                        out
                    }
                };
                let Ok(FileRead { file, buf, result }) = out else {
                    return Poll::Ready(Some(Err(())));
                };
                self.file = Some(file);
                match result {
                    Ok(0) => {
                        tracing::warn!(target: "http", "the file shrank mid-send");
                        return Poll::Ready(Some(Err(())));
                    }
                    Ok(n) => {
                        self.offset += n as u64;
                        self.remaining -= n as u64;
                        return Poll::Ready(Some(Ok(Bytes::from(buf))));
                    }
                    Err(e) => {
                        tracing::warn!(target: "http", "sendFile read failed: {e}");
                        return Poll::Ready(Some(Err(())));
                    }
                }
            }
            if self.remaining == 0 {
                return Poll::Ready(None);
            }
            let Some(file) = self.file.take() else {
                return Poll::Ready(None);
            };
            let want = (self.remaining as usize).min(SENDFILE_SLICE);
            let offset = self.offset;
            self.in_flight = Some(tokio::task::spawn_blocking(move || {
                let mut buf = Vec::with_capacity(want);
                let result = pread_into(&file, &mut buf, want, offset);
                FileRead { file, buf, result }
            }));
        }
    }
}

fn pread_into(file: &File, buf: &mut Vec<u8>, want: usize, offset: u64) -> io::Result<usize> {
    let off =
        libc::off_t::try_from(offset).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    buf.clear();
    buf.reserve(want);
    loop {
        // SAFETY: `buf` has spare capacity of at least `want` bytes and `off` fits in `off_t`.
        let n = unsafe { libc::pread(file.as_raw_fd(), buf.as_mut_ptr().cast(), want, off) };
        if n >= 0 {
            let n = n as usize;
            assert!(n <= want, "pread returned {n} bytes for {want}-byte buffer");
            // SAFETY: `pread` initialized the first `n` bytes of `buf`.
            unsafe { buf.set_len(n) };
            return Ok(n);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

impl Drop for ActiveFile {
    fn drop(&mut self) {
        if let Some(handle) = self.in_flight.take() {
            handle.abort();
        }
    }
}

struct StreamChunk {
    bytes: Bytes,
    interactive: bool,
}

enum StreamEvent {
    Chunk(StreamChunk),
    End(Option<HeaderMap>),
    Abort,
}

struct EncodedChunk {
    encoder: Box<dyn BodyEncoder>,
    result: io::Result<Bytes>,
    last: bool,
}

struct NextEncode {
    chunk: Bytes,
    mode: FlushMode,
    last: bool,
    offload: bool,
}

enum StreamSource {
    Php {
        rx: mpsc::Receiver<Chunk>,
        active_file: Option<ActiveFile>,
    },
    SingleFile(Option<ActiveFile>),
    Middleware {
        first: Option<Bytes>,
        rest: Option<Box<dyn BodyStream>>,
    },
    Truncated {
        data: Option<Bytes>,
    },
}

impl StreamSource {
    fn stop(&mut self) {
        match self {
            Self::Php { active_file, .. } | Self::SingleFile(active_file) => *active_file = None,
            Self::Middleware { first, rest } => {
                *first = None;
                *rest = None;
            }
            Self::Truncated { data } => *data = None,
        }
    }

    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<StreamEvent> {
        match self {
            Self::Php { rx, active_file } => loop {
                if let Some(af) = active_file {
                    match af.poll_next(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Some(Ok(chunk))) => {
                            return Poll::Ready(StreamEvent::Chunk(StreamChunk {
                                bytes: chunk,
                                interactive: false,
                            }));
                        }
                        Poll::Ready(Some(Err(()))) => {
                            *active_file = None;
                            return Poll::Ready(StreamEvent::Abort);
                        }
                        Poll::Ready(None) => {
                            *active_file = None;
                            continue;
                        }
                    }
                }
                match rx.poll_recv(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(None) => return Poll::Ready(StreamEvent::Abort),
                    Poll::Ready(Some(Chunk::Data(chunk))) if chunk.is_empty() => continue,
                    Poll::Ready(Some(Chunk::Data(chunk))) => {
                        return Poll::Ready(StreamEvent::Chunk(StreamChunk {
                            bytes: chunk,
                            interactive: true,
                        }));
                    }
                    Poll::Ready(Some(Chunk::File { file, offset, len })) => {
                        if len > 0 {
                            *active_file = Some(ActiveFile::new(file, offset, len));
                        }
                    }
                    Poll::Ready(Some(Chunk::End(trailers))) => {
                        return Poll::Ready(StreamEvent::End(trailers));
                    }
                }
            },
            Self::SingleFile(active_file) => {
                let Some(af) = active_file.as_mut() else {
                    return Poll::Ready(StreamEvent::End(None));
                };
                match af.poll_next(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Some(Ok(chunk))) => Poll::Ready(StreamEvent::Chunk(StreamChunk {
                        bytes: chunk,
                        interactive: false,
                    })),
                    Poll::Ready(Some(Err(()))) => {
                        *active_file = None;
                        Poll::Ready(StreamEvent::Abort)
                    }
                    Poll::Ready(None) => {
                        *active_file = None;
                        Poll::Ready(StreamEvent::End(None))
                    }
                }
            }
            Self::Middleware { first, rest } => loop {
                if let Some(chunk) = first.take() {
                    if chunk.is_empty() {
                        continue;
                    }
                    return Poll::Ready(StreamEvent::Chunk(StreamChunk {
                        bytes: chunk,
                        interactive: false,
                    }));
                }
                let Some(stream) = rest.as_mut() else {
                    return Poll::Ready(StreamEvent::End(None));
                };
                match Pin::new(stream.as_mut()).poll_next_chunk(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(None) => {
                        *rest = None;
                        return Poll::Ready(StreamEvent::End(None));
                    }
                    Poll::Ready(Some(Ok(chunk))) if chunk.is_empty() => continue,
                    Poll::Ready(Some(Ok(chunk))) => {
                        return Poll::Ready(StreamEvent::Chunk(StreamChunk {
                            bytes: chunk,
                            interactive: false,
                        }));
                    }
                    Poll::Ready(Some(Err(e))) => {
                        tracing::error!(target: "http", "middleware stream read failed: {e}");
                        *rest = None;
                        return Poll::Ready(StreamEvent::Abort);
                    }
                }
            },
            Self::Truncated { data } => {
                if let Some(chunk) = data.take()
                    && !chunk.is_empty()
                {
                    return Poll::Ready(StreamEvent::Chunk(StreamChunk {
                        bytes: chunk,
                        interactive: false,
                    }));
                }
                Poll::Ready(StreamEvent::Abort)
            }
        }
    }
}

/// Unified streaming body handling PHP chunks/files, middleware streams, and truncated responses.
pub(crate) struct StreamBody {
    source: StreamSource,
    encoder: Option<Box<dyn BodyEncoder>>,
    in_flight_encode: Option<JoinHandle<EncodedChunk>>,
    encoded: bool,
    offload_finish: bool,
    allow_trailers: bool,
    declared_len: Option<u64>,
    sent_raw: u64,
    pending_trailers: Option<HeaderMap>,
    pending_error: bool,
    end_of_data: bool,
    finished: bool,
}

impl StreamBody {
    pub(super) fn php(
        rx: mpsc::Receiver<Chunk>,
        encoder: Option<Box<dyn BodyEncoder>>,
        declared_len: Option<u64>,
        allow_trailers: bool,
    ) -> Self {
        Self::new(
            StreamSource::Php {
                rx,
                active_file: None,
            },
            encoder,
            declared_len,
            allow_trailers,
        )
    }

    pub(super) fn single_file(
        file: File,
        offset: u64,
        len: u64,
        encoder: Option<Box<dyn BodyEncoder>>,
        declared_len: Option<u64>,
    ) -> Self {
        Self::new(
            StreamSource::SingleFile(Some(ActiveFile::new(file, offset, len))),
            encoder,
            declared_len,
            false,
        )
    }

    pub(super) fn middleware(
        first: Bytes,
        rest: Box<dyn BodyStream>,
        encoder: Option<Box<dyn BodyEncoder>>,
        declared_len: Option<u64>,
    ) -> Self {
        Self::new(
            StreamSource::Middleware {
                first: Some(first),
                rest: Some(rest),
            },
            encoder,
            declared_len,
            false,
        )
    }

    pub(super) fn truncated(data: Option<Bytes>, declared_len: Option<u64>) -> Self {
        Self::new(StreamSource::Truncated { data }, None, declared_len, false)
    }

    fn new(
        source: StreamSource,
        encoder: Option<Box<dyn BodyEncoder>>,
        declared_len: Option<u64>,
        allow_trailers: bool,
    ) -> Self {
        let encoded = encoder.is_some();
        Self {
            source,
            encoder,
            in_flight_encode: None,
            encoded,
            offload_finish: false,
            allow_trailers,
            declared_len,
            sent_raw: 0,
            pending_trailers: None,
            pending_error: false,
            end_of_data: false,
            finished: false,
        }
    }

    fn trigger_abort(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, StreamAbort>>> {
        // Let hyper flush the previous chunk before poll_frame reports the error.
        self.pending_error = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl Drop for StreamBody {
    fn drop(&mut self) {
        if let Some(handle) = self.in_flight_encode.take() {
            handle.abort();
        }
    }
}

impl Body for StreamBody {
    type Data = Bytes;
    type Error = StreamAbort;

    fn is_end_stream(&self) -> bool {
        self.finished
    }

    fn size_hint(&self) -> SizeHint {
        if !self.encoded
            && let Some(len) = self.declared_len
        {
            return SizeHint::with_exact(len.saturating_sub(self.sent_raw));
        }
        SizeHint::default()
    }

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        if this.pending_error {
            this.finished = true;
            return Poll::Ready(Some(Err(StreamAbort)));
        }
        if this.end_of_data {
            this.finished = true;
            if let Some(trailers) = this.pending_trailers.take() {
                return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
            }
            return Poll::Ready(None);
        }

        loop {
            let (wire, last) = if let Some(handle) = &mut this.in_flight_encode {
                let out = ready!(Pin::new(handle).poll(cx));
                this.in_flight_encode = None;
                let Ok(EncodedChunk {
                    encoder,
                    result,
                    last,
                }) = out
                else {
                    return this.trigger_abort(cx);
                };
                if !last {
                    this.encoder = Some(encoder);
                }
                match result {
                    Ok(bytes) => (bytes, last),
                    Err(_) => return this.trigger_abort(cx),
                }
            } else {
                let next = match ready!(this.source.poll_next(cx)) {
                    StreamEvent::Chunk(StreamChunk { bytes, interactive }) => {
                        this.sent_raw += bytes.len() as u64;
                        let last = !this.allow_trailers && this.declared_len == Some(this.sent_raw);
                        let mode = if last {
                            FlushMode::Finish
                        } else if interactive {
                            FlushMode::Sync
                        } else {
                            FlushMode::None
                        };
                        let offload = !interactive
                            || this.offload_finish
                            || bytes.len() > super::INLINE_ENCODE_MAX;
                        this.offload_finish = mode == FlushMode::None;
                        NextEncode {
                            chunk: bytes,
                            mode,
                            last,
                            offload,
                        }
                    }
                    StreamEvent::End(trailers) => {
                        if this.declared_len.is_some_and(|cl| this.sent_raw < cl) {
                            return this.trigger_abort(cx);
                        }
                        if this.allow_trailers {
                            this.pending_trailers = trailers.filter(|m| !m.is_empty());
                        }
                        NextEncode {
                            chunk: Bytes::new(),
                            mode: FlushMode::Finish,
                            last: true,
                            offload: this.offload_finish,
                        }
                    }
                    StreamEvent::Abort => return this.trigger_abort(cx),
                };

                if !this.encoded {
                    (next.chunk, next.last)
                } else if next.offload {
                    let mut encoder = this.encoder.take().expect("encoded stream holds encoder");
                    this.in_flight_encode = Some(tokio::task::spawn_blocking(move || {
                        let result = encode(encoder.as_mut(), &next.chunk, next.mode);
                        EncodedChunk {
                            encoder,
                            result,
                            last: next.last,
                        }
                    }));
                    continue;
                } else {
                    let encoder = this.encoder.as_mut().expect("encoded stream holds encoder");
                    match encode(encoder.as_mut(), &next.chunk, next.mode) {
                        Ok(bytes) => (bytes, next.last),
                        Err(_) => return this.trigger_abort(cx),
                    }
                }
            };

            if last {
                this.encoder = None;
                this.source.stop();
                this.end_of_data = true;
                if this.pending_trailers.is_none() {
                    this.finished = true;
                }
            }
            if !wire.is_empty() {
                return Poll::Ready(Some(Ok(Frame::data(wire))));
            }
            if last {
                this.finished = true;
                if let Some(trailers) = this.pending_trailers.take() {
                    return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
                }
                return Poll::Ready(None);
            }
        }
    }
}

/// Concrete unboxed `http_body::Body` returned to protocol drivers.
pub(crate) enum ResponseBody {
    Empty,
    Once {
        data: Option<Bytes>,
        trailers: Option<HeaderMap>,
    },
    Stream(Box<StreamBody>),
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = StreamAbort;

    #[inline]
    fn is_end_stream(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Once { data, trailers } => data.is_none() && trailers.is_none(),
            Self::Stream(s) => s.is_end_stream(),
        }
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Empty => SizeHint::with_exact(0),
            Self::Once { data, .. } => {
                SizeHint::with_exact(data.as_ref().map_or(0, |b| b.len() as u64))
            }
            Self::Stream(s) => s.size_hint(),
        }
    }

    #[inline]
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            Self::Empty => Poll::Ready(None),
            Self::Once { data, trailers } => {
                if let Some(b) = data.take()
                    && !b.is_empty()
                {
                    return Poll::Ready(Some(Ok(Frame::data(b))));
                }
                if let Some(t) = trailers.take()
                    && !t.is_empty()
                {
                    return Poll::Ready(Some(Ok(Frame::trailers(t))));
                }
                Poll::Ready(None)
            }
            Self::Stream(s) => Pin::new(s.as_mut()).poll_frame(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::thread::ThreadId;

    use super::*;

    struct EncodeCall {
        mode: FlushMode,
        tid: ThreadId,
    }

    struct RecordingEncoder(Arc<Mutex<Vec<EncodeCall>>>);

    impl BodyEncoder for RecordingEncoder {
        fn encode(&mut self, chunk: &[u8], mode: FlushMode, out: &mut Vec<u8>) -> io::Result<()> {
            self.0.lock().unwrap().push(EncodeCall {
                mode,
                tid: std::thread::current().id(),
            });
            out.extend_from_slice(chunk);
            Ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unflushed_chunk_arms_offload_finish_for_stream_end() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut body = StreamBody::new(
            StreamSource::Middleware {
                first: Some(Bytes::from_static(b"filedata")),
                rest: None,
            },
            Some(Box::new(RecordingEncoder(Arc::clone(&calls)))),
            None,
            false,
        );

        let mut got = Vec::new();
        while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
        {
            let data = frame
                .expect("stream frame ok")
                .into_data()
                .expect("data frame");
            got.extend_from_slice(&data);
        }
        assert_eq!(got, b"filedata");

        let current = std::thread::current().id();
        let recorded = calls.lock().unwrap();
        let modes: Vec<FlushMode> = recorded.iter().map(|c| c.mode).collect();
        assert_eq!(modes, [FlushMode::None, FlushMode::Finish]);
        assert_ne!(
            recorded[0].tid, current,
            "non-interactive chunk must offload"
        );
        assert_ne!(
            recorded[1].tid, current,
            "StreamEvent::End must offload after FlushMode::None arms offload_finish"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn interactive_flush_after_unflushed_chunk_offloads_then_returns_inline() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut body = StreamBody::new(
            StreamSource::Middleware {
                first: Some(Bytes::from_static(b"filedata")),
                rest: None,
            },
            Some(Box::new(RecordingEncoder(Arc::clone(&calls)))),
            None,
            false,
        );

        let mut got = Vec::new();
        let first = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
            .await
            .expect("first frame")
            .expect("first frame ok")
            .into_data()
            .expect("data frame");
        got.extend_from_slice(&first);

        let (tx, rx) = mpsc::channel(4);
        tx.try_send(Chunk::Data(Bytes::from_static(b"tail1")))
            .unwrap();
        tx.try_send(Chunk::Data(Bytes::from_static(b"tail2")))
            .unwrap();
        tx.try_send(Chunk::End(None)).unwrap();
        body.source = StreamSource::Php {
            rx,
            active_file: None,
        };

        while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
        {
            let data = frame
                .expect("stream frame ok")
                .into_data()
                .expect("data frame");
            got.extend_from_slice(&data);
        }
        assert_eq!(got, b"filedatatail1tail2");

        let current = std::thread::current().id();
        let recorded = calls.lock().unwrap();
        let modes: Vec<FlushMode> = recorded.iter().map(|c| c.mode).collect();
        assert_eq!(
            modes,
            [
                FlushMode::None,
                FlushMode::Sync,
                FlushMode::Sync,
                FlushMode::Finish,
            ]
        );
        assert_ne!(
            recorded[0].tid, current,
            "non-interactive chunk must offload"
        );
        assert_ne!(
            recorded[1].tid, current,
            "first interactive flush after FlushMode::None must offload buffered compression"
        );
        assert_eq!(
            recorded[2].tid, current,
            "second small interactive chunk returns inline after sync flush"
        );
        assert_eq!(
            recorded[3].tid, current,
            "final empty finish stays inline after sync flush"
        );
    }
}
