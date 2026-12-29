//! The response slot and `HttpResponder` connect PHP to the connection task.

use std::cell::{RefCell, UnsafeCell};
use std::collections::VecDeque;
use std::fs::File;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use crate::middleware::ResponseHead;
use bytes::{Bytes, BytesMut};
use http::HeaderMap;
use rapira_sapi::CgiResponder;
use rapira_sapi::types::parse_declared_content_length;
use tokio::sync::mpsc;

pub(crate) const INTERIM_CHANNEL_CAP: usize = 8;
const STREAM_CHANNEL_CAP: usize = 16;
const SMALL_BODY_MAX: usize = 4 << 10;
const SMALL_BODY_SLAB_BYTES: usize = 16 << 10;

thread_local! {
    static SMALL_BODY_SLAB: RefCell<Option<BytesMut>> = const { RefCell::new(None) };
}

/// Copies small PHP bodies into a worker-local 16 KiB `BytesMut` slab so responses share one backing allocation.
fn copy_small_response_bytes(src: &[u8]) -> Bytes {
    SMALL_BODY_SLAB.with(|cell| {
        let mut guard = cell.borrow_mut();
        let slab = guard.get_or_insert_with(|| BytesMut::with_capacity(SMALL_BODY_SLAB_BYTES));
        slab.extend_from_slice(src);
        slab.split().freeze()
    })
}

/// Copies a PHP slice into `Bytes`, using a worker-local slab for small bodies.
fn copy_response_bytes(src: &[u8]) -> Bytes {
    if src.is_empty() {
        return Bytes::new();
    }
    if src.len() <= SMALL_BODY_MAX {
        return copy_small_response_bytes(src);
    }
    Bytes::copy_from_slice(src)
}

const SLOT_EMPTY: u8 = 0;
const SLOT_REGISTERING: u8 = 1;
const SLOT_WAKER_SET: u8 = 2;
const SLOT_READY: u8 = 3;
const SLOT_CLOSED: u8 = 4;
const SLOT_WAKING: u8 = 5;

/// Event delivered to the connection task from `ResponseSlot::poll_event`.
pub(crate) enum SlotEvent {
    Interim(HeaderMap),
    Start(Result<Start, ()>),
}

/// Single-allocation lock-free oneshot, lazy interim `103` queue, and cancellation state shared between one HTTP request and one PHP worker.
pub(crate) struct ResponseSlot {
    slot_state: AtomicU8,
    cancelled: AtomicBool,
    has_interim: AtomicBool,
    interim: Mutex<VecDeque<HeaderMap>>,
    waker: UnsafeCell<Option<Waker>>,
    payload: UnsafeCell<Option<Start>>,
}

// SAFETY: `payload` is written exclusively by the single sender before `SLOT_READY` (and cleared by the sender
// only if it observes `SLOT_CLOSED`), and read exclusively by the single receiver after `SLOT_READY`.
// `waker` is written exclusively by the single receiver while holding `SLOT_REGISTERING`, and taken exclusively
// by the single sender on `SLOT_WAKER_SET -> SLOT_READY | SLOT_CLOSED | SLOT_WAKING` or by the receiver on `SLOT_WAKER_SET -> SLOT_CLOSED`.
// `interim` is synchronized by `Mutex` and never allocates until PHP sends a `103` head.
unsafe impl Send for ResponseSlot {}
unsafe impl Sync for ResponseSlot {}

impl ResponseSlot {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            slot_state: AtomicU8::new(SLOT_EMPTY),
            cancelled: AtomicBool::new(false),
            has_interim: AtomicBool::new(false),
            interim: Mutex::new(VecDeque::new()),
            waker: UnsafeCell::new(None),
            payload: UnsafeCell::new(None),
        })
    }

    /// Resets `slot` in place when the connection task holds the sole `Arc` reference so the connection can reuse it.
    pub(crate) fn try_reset(slot: &mut Arc<Self>) -> bool {
        let Some(inner) = Arc::get_mut(slot) else {
            return false;
        };
        *inner.slot_state.get_mut() = SLOT_EMPTY;
        *inner.cancelled.get_mut() = false;
        *inner.has_interim.get_mut() = false;
        inner.interim.get_mut().unwrap().clear();
        *inner.waker.get_mut() = None;
        *inner.payload.get_mut() = None;
        true
    }

    /// Queues an advisory interim `103` head and wakes any parked receiver without allocating unless called.
    pub(crate) fn send_interim(&self, headers: HeaderMap) -> Result<(), ()> {
        if self.is_cancelled() || self.slot_state.load(Ordering::Acquire) == SLOT_CLOSED {
            return Err(());
        }
        {
            let mut queue = self.interim.lock().unwrap();
            if queue.len() >= INTERIM_CHANNEL_CAP {
                return Ok(());
            }
            queue.push_back(headers);
            self.has_interim.store(true, Ordering::SeqCst);
        }
        let mut state = self.slot_state.load(Ordering::SeqCst);
        loop {
            match state {
                SLOT_EMPTY | SLOT_READY => return Ok(()),
                SLOT_CLOSED => {
                    self.clear_interim();
                    return Err(());
                }
                SLOT_REGISTERING | SLOT_WAKING => {
                    std::hint::spin_loop();
                    state = self.slot_state.load(Ordering::SeqCst);
                }
                SLOT_WAKER_SET => {
                    match self.slot_state.compare_exchange_weak(
                        SLOT_WAKER_SET,
                        SLOT_WAKING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            // SAFETY: we exclusively transitioned out of `SLOT_WAKER_SET` into `SLOT_WAKING`.
                            let waker = unsafe { (*self.waker.get()).take() };
                            self.slot_state.store(SLOT_EMPTY, Ordering::Release);
                            if let Some(w) = waker {
                                w.wake();
                            }
                            return Ok(());
                        }
                        Err(next) => state = next,
                    }
                }
                _ => unreachable!("invalid ResponseSlot state"),
            }
        }
    }

    fn pop_interim(&self) -> Option<HeaderMap> {
        if !self.has_interim.load(Ordering::Acquire) {
            return None;
        }
        let mut queue = self.interim.lock().unwrap();
        let item = queue.pop_front();
        if queue.is_empty() {
            self.has_interim.store(false, Ordering::SeqCst);
        }
        item
    }

    fn clear_interim(&self) {
        if !self.has_interim.load(Ordering::Acquire) {
            return;
        }
        let mut queue = self.interim.lock().unwrap();
        queue.clear();
        self.has_interim.store(false, Ordering::SeqCst);
    }

    /// Transitions the sender side out of `SLOT_EMPTY` or `SLOT_WAKER_SET` into `target` (`SLOT_READY` or `SLOT_CLOSED`),
    /// waking any registered receiver. Returns true if this call completed the transition.
    fn transition_sender(&self, target: u8) -> bool {
        let mut state = self.slot_state.load(Ordering::Acquire);
        loop {
            match state {
                SLOT_EMPTY => {
                    match self.slot_state.compare_exchange_weak(
                        SLOT_EMPTY,
                        target,
                        Ordering::Release,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return true,
                        Err(next) => state = next,
                    }
                }
                SLOT_REGISTERING | SLOT_WAKING => {
                    std::hint::spin_loop();
                    state = self.slot_state.load(Ordering::Acquire);
                }
                SLOT_WAKER_SET => {
                    match self.slot_state.compare_exchange_weak(
                        SLOT_WAKER_SET,
                        target,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            // SAFETY: we exclusively transitioned out of `SLOT_WAKER_SET`, so the receiver will not touch `waker`.
                            if let Some(w) = unsafe { (*self.waker.get()).take() } {
                                w.wake();
                            }
                            return true;
                        }
                        Err(next) => state = next,
                    }
                }
                _ => return false,
            }
        }
    }

    /// Sends the initial response `Start` once from the PHP thread and wakes the waiting connection task.
    fn send(&self, start: Start) -> Result<(), ()> {
        // SAFETY: sole sender; receiver never reads `payload` until `SLOT_READY`.
        unsafe { *self.payload.get() = Some(start) };
        if self.transition_sender(SLOT_READY) {
            Ok(())
        } else {
            // SAFETY: receiver transitioned to `SLOT_CLOSED` without reading `payload`, so sender reclaims it.
            unsafe { *self.payload.get() = None };
            Err(())
        }
    }

    /// Closes the sender half if `HttpResponder` drops without sending `Start`.
    fn close_sender(&self) {
        let _ = self.transition_sender(SLOT_CLOSED);
    }

    fn poll_start(
        &self,
        cx: &mut Context<'_>,
        check_interim: bool,
    ) -> Poll<Option<Result<Start, ()>>> {
        let mut state = self.slot_state.load(Ordering::Acquire);
        loop {
            match state {
                SLOT_READY => {
                    if check_interim && self.has_interim.load(Ordering::SeqCst) {
                        return Poll::Ready(None);
                    }
                    // SAFETY: sender finished writing `payload` before releasing `SLOT_READY`.
                    let start = unsafe { (*self.payload.get()).take() };
                    self.slot_state.store(SLOT_CLOSED, Ordering::Relaxed);
                    return Poll::Ready(Some(start.ok_or(())));
                }
                SLOT_CLOSED => return Poll::Ready(Some(Err(()))),
                SLOT_WAKING => {
                    std::hint::spin_loop();
                    state = self.slot_state.load(Ordering::Acquire);
                }
                SLOT_EMPTY | SLOT_WAKER_SET => {
                    match self.slot_state.compare_exchange_weak(
                        state,
                        SLOT_REGISTERING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            // SAFETY: sole receiver holds `SLOT_REGISTERING`; sender spins until `SLOT_WAKER_SET`.
                            let old_waker = unsafe {
                                let slot = &mut *self.waker.get();
                                match slot {
                                    Some(existing) if existing.will_wake(cx.waker()) => None,
                                    _ => slot.replace(cx.waker().clone()),
                                }
                            };
                            self.slot_state.store(SLOT_WAKER_SET, Ordering::SeqCst);
                            drop(old_waker);
                            if check_interim && self.has_interim.load(Ordering::SeqCst) {
                                return Poll::Ready(None);
                            }
                            return Poll::Pending;
                        }
                        Err(next) => state = next,
                    }
                }
                _ => unreachable!("invalid ResponseSlot state"),
            }
        }
    }

    /// Polls for the initial `Start` message on the connection task.
    pub(crate) fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<Result<Start, ()>> {
        match self.poll_start(cx, false) {
            Poll::Ready(Some(res)) => Poll::Ready(res),
            Poll::Ready(None) => unreachable!("poll_start skips interim checks when false"),
            Poll::Pending => Poll::Pending,
        }
    }

    /// Polls for interim `103` hints strictly before the final `Start` message.
    pub(crate) fn poll_event(&self, cx: &mut Context<'_>) -> Poll<SlotEvent> {
        loop {
            if let Some(headers) = self.pop_interim() {
                return Poll::Ready(SlotEvent::Interim(headers));
            }
            match self.poll_start(cx, true) {
                Poll::Ready(Some(res)) => return Poll::Ready(SlotEvent::Start(res)),
                Poll::Ready(None) => continue,
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    /// Closes the receiver half if `handle_request` drops before observing `SLOT_READY`.
    pub(crate) fn close_receiver(&self) {
        self.clear_interim();
        let mut state = self.slot_state.load(Ordering::Acquire);
        loop {
            match state {
                SLOT_EMPTY => {
                    match self.slot_state.compare_exchange_weak(
                        SLOT_EMPTY,
                        SLOT_CLOSED,
                        Ordering::Release,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return,
                        Err(next) => state = next,
                    }
                }
                SLOT_WAKING => {
                    std::hint::spin_loop();
                    state = self.slot_state.load(Ordering::Acquire);
                }
                SLOT_WAKER_SET => {
                    match self.slot_state.compare_exchange_weak(
                        SLOT_WAKER_SET,
                        SLOT_CLOSED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            // SAFETY: we exclusively transitioned out of `SLOT_WAKER_SET`.
                            unsafe { *self.waker.get() = None };
                            return;
                        }
                        Err(next) => state = next,
                    }
                }
                SLOT_READY => {
                    // SAFETY: sender already finished; receiver owns and drops `payload`.
                    unsafe { *self.payload.get() = None };
                    self.slot_state.store(SLOT_CLOSED, Ordering::Relaxed);
                    return;
                }
                _ => return,
            }
        }
    }

    #[inline]
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    #[inline]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// First message sent from a PHP worker to the connection task over `ResponseSlot`.
pub(crate) enum Start {
    /// Complete single-shot response (no `mpsc` channel allocated).
    Complete {
        head: ResponseHead,
        body: Bytes,
        truncated: bool,
        needs_hop_strip: bool,
        trailers: Option<HeaderMap>,
    },
    /// One-shot `sendFile()` response streamed directly from an open file (no `mpsc` channel allocated).
    File {
        head: ResponseHead,
        file: File,
        offset: u64,
        len: u64,
        needs_hop_strip: bool,
    },
    /// Streamed response (created lazily only on `flush()` or multi-chunk writes).
    Stream {
        head: ResponseHead,
        rx: mpsc::Receiver<Chunk>,
        needs_hop_strip: bool,
    },
    /// Host error response before any head went out (`500` / `503`).
    Error(u16),
}

pub(crate) enum Chunk {
    Data(Bytes),
    File { file: File, offset: u64, len: u64 },
    End(Option<HeaderMap>),
}

/// PHP-side response sink for both dispatcher mode (`ExchangeState`) and classic/worker mode (`CgiResponder`).
pub(crate) struct HttpResponder {
    slot: Arc<ResponseSlot>,
    allow_interim: bool,
    allow_trailers: bool,
    sent_start: bool,
    stream: Option<mpsc::Sender<Chunk>>,
    bodiless: bool,
}

impl HttpResponder {
    pub(crate) fn with_slot(slot: Arc<ResponseSlot>, bodiless: bool) -> Self {
        Self {
            slot,
            allow_interim: false,
            allow_trailers: false,
            sent_start: false,
            stream: None,
            bodiless,
        }
    }

    pub(crate) fn with_multiplexed(slot: Arc<ResponseSlot>, bodiless: bool) -> Self {
        Self {
            slot,
            allow_interim: true,
            allow_trailers: true,
            sent_start: false,
            stream: None,
            bodiless,
        }
    }

    #[inline]
    pub(crate) fn accepts_interim(&self) -> bool {
        self.allow_interim
    }

    #[inline]
    pub(crate) fn accepts_trailers(&self) -> bool {
        self.allow_trailers
    }

    /// Sends an advisory interim `103` head. Returns `Err(())` only when the receiver closed.
    pub(crate) fn send_interim(&mut self, headers: HeaderMap) -> Result<(), ()> {
        if !self.allow_interim {
            return Ok(());
        }
        self.slot.send_interim(headers)
    }

    pub(super) fn send_start(&mut self, start: Start) -> Result<(), ()> {
        if self.sent_start {
            return Err(());
        }
        self.sent_start = true;
        self.allow_interim = false;
        self.slot.send(start)
    }

    #[inline]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.slot.is_cancelled()
    }

    /// Sends a one-shot response with owned `Bytes` without allocating a stream channel.
    pub(crate) fn write_complete_bytes(
        &mut self,
        head: ResponseHead,
        body: Bytes,
        needs_hop_strip: bool,
    ) -> Result<(), ()> {
        let bodiless = self.bodiless || super::is_bodiless_status(head.status);
        let bytes = if bodiless { Bytes::new() } else { body };
        self.send_start(Start::Complete {
            head,
            body: bytes,
            truncated: false,
            needs_hop_strip,
            trailers: None,
        })
    }

    /// Sends a one-shot response without allocating a stream channel.
    pub(crate) fn write_complete(
        &mut self,
        head: ResponseHead,
        body: &[u8],
        needs_hop_strip: bool,
        trailers: Option<HeaderMap>,
    ) -> Result<(), ()> {
        let bodiless = self.bodiless || super::is_bodiless_status(head.status);
        let bytes = if bodiless {
            Bytes::new()
        } else {
            copy_response_bytes(body)
        };
        let trailers = (!bodiless).then_some(trailers).flatten();
        self.send_start(Start::Complete {
            head,
            body: bytes,
            truncated: false,
            needs_hop_strip,
            trailers,
        })
    }

    /// Sends a one-shot `sendFile()` response directly over `ResponseSlot` without allocating a stream channel.
    pub(crate) fn write_file(
        &mut self,
        head: ResponseHead,
        file: File,
        offset: u64,
        len: u64,
        needs_hop_strip: bool,
    ) -> Result<(), ()> {
        if self.bodiless || super::is_bodiless_status(head.status) || len == 0 {
            self.bodiless = true;
            return self.send_start(Start::Complete {
                head,
                body: Bytes::new(),
                truncated: false,
                needs_hop_strip,
                trailers: None,
            });
        }
        self.send_start(Start::File {
            head,
            file,
            offset,
            len,
            needs_hop_strip,
        })
    }

    /// Commits the response head. Bodiless heads complete on the one-shot path; streamed heads open a bounded channel.
    pub(crate) fn write_head(
        &mut self,
        head: ResponseHead,
        needs_hop_strip: bool,
    ) -> Result<(), ()> {
        if self.bodiless || super::is_bodiless_status(head.status) {
            self.bodiless = true;
            return self.send_start(Start::Complete {
                head,
                body: Bytes::new(),
                truncated: false,
                needs_hop_strip,
                trailers: None,
            });
        }
        let (chunk_tx, chunk_rx) = mpsc::channel(STREAM_CHANNEL_CAP);
        self.stream = Some(chunk_tx);
        self.send_start(Start::Stream {
            head,
            rx: chunk_rx,
            needs_hop_strip,
        })
    }

    /// # Safety
    /// Must run on a PHP worker thread inside the Tokio handle context (`rapira_sapi::stream::send`).
    pub(crate) unsafe fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), ()> {
        if self.bodiless || chunk.is_empty() {
            return if self.is_cancelled() { Err(()) } else { Ok(()) };
        }
        unsafe { self.write_bytes(copy_response_bytes(chunk)) }
    }

    /// # Safety
    /// Must run on a PHP worker thread inside the Tokio handle context (`rapira_sapi::stream::send`).
    pub(crate) unsafe fn write_bytes(&mut self, bytes: Bytes) -> Result<(), ()> {
        if self.bodiless || bytes.is_empty() {
            return if self.is_cancelled() { Err(()) } else { Ok(()) };
        }
        let Some(tx) = self.stream.as_ref() else {
            return Err(());
        };
        if unsafe { rapira_sapi::stream::send(tx, Chunk::Data(bytes), None) } {
            Ok(())
        } else {
            Err(())
        }
    }

    /// # Safety
    /// Must run on a PHP worker thread inside the Tokio handle context (`rapira_sapi::stream::send`).
    pub(crate) unsafe fn send_file(&mut self, file: File, offset: u64, len: u64) -> Result<(), ()> {
        if self.bodiless || len == 0 {
            return if self.is_cancelled() { Err(()) } else { Ok(()) };
        }
        let Some(tx) = self.stream.as_ref() else {
            return Err(());
        };
        if unsafe { rapira_sapi::stream::send(tx, Chunk::File { file, offset, len }, None) } {
            Ok(())
        } else {
            Err(())
        }
    }

    /// # Safety
    /// Must run on a PHP worker thread inside the Tokio handle context (`rapira_sapi::stream::send`).
    pub(crate) unsafe fn finish(&mut self, trailers: Option<HeaderMap>) {
        if let Some(tx) = self.stream.take() {
            let trailers = (!self.bodiless).then_some(trailers).flatten();
            let _ = unsafe { rapira_sapi::stream::send(&tx, Chunk::End(trailers), None) };
        }
    }

    pub(crate) fn send_error(&mut self, status: u16) {
        let _ = self.send_start(Start::Error(status));
    }

    pub(crate) fn discard(&mut self) {
        if !self.sent_start {
            self.sent_start = true;
            self.allow_interim = false;
            self.slot.close_sender();
        }
        self.stream = None;
    }
}

impl Drop for HttpResponder {
    fn drop(&mut self) {
        if !self.sent_start {
            self.slot.close_sender();
        }
    }
}

impl CgiResponder for HttpResponder {
    fn is_cancelled(&self) -> bool {
        self.slot.is_cancelled()
    }

    fn respond(
        mut self: Box<Self>,
        head: rapira_sapi::types::ResponseHead,
        body: Vec<u8>,
        truncated: bool,
    ) {
        let bodiless = self.bodiless || super::is_bodiless_status(head.status);
        let known_len = if bodiless {
            parse_declared_content_length(&head.headers)
        } else if truncated {
            None
        } else {
            Some(body.len() as u64)
        };
        let head = ResponseHead {
            headers: head.headers,
            known_len,
            ..ResponseHead::new(head.status)
        };
        let bytes = if bodiless {
            Bytes::new()
        } else {
            Bytes::from(body)
        };
        let _ = self.send_start(Start::Complete {
            head,
            body: bytes,
            truncated,
            needs_hop_strip: true,
            trailers: None,
        });
    }

    fn start_stream(
        &mut self,
        head: rapira_sapi::types::ResponseHead,
        declared_cl: Option<u64>,
        body: Vec<u8>,
    ) -> bool {
        let bodiless = self.bodiless || super::is_bodiless_status(head.status);
        let head = ResponseHead {
            headers: head.headers,
            known_len: declared_cl,
            ..ResponseHead::new(head.status)
        };
        if bodiless || declared_cl.is_some_and(|cl| (body.len() as u64) >= cl) {
            self.bodiless |= bodiless;
            let bytes = if bodiless {
                Bytes::new()
            } else {
                Bytes::from(body)
            };
            return self
                .send_start(Start::Complete {
                    head,
                    body: bytes,
                    truncated: false,
                    needs_hop_strip: true,
                    trailers: None,
                })
                .is_ok();
        }
        let (chunk_tx, chunk_rx) = mpsc::channel(STREAM_CHANNEL_CAP);
        if !body.is_empty() {
            // The new channel has capacity STREAM_CHANNEL_CAP, so try_send enqueues before waking the IO shard.
            let _ = chunk_tx.try_send(Chunk::Data(Bytes::from(body)));
        }
        if self
            .send_start(Start::Stream {
                head,
                rx: chunk_rx,
                needs_hop_strip: true,
            })
            .is_ok()
        {
            self.stream = Some(chunk_tx);
            true
        } else {
            false
        }
    }

    fn write_chunk(&mut self, chunk: &[u8]) -> bool {
        // SAFETY: CgiExchange runs on a PHP worker thread inside the Tokio handle context.
        unsafe { HttpResponder::write_chunk(self, chunk) }.is_ok()
    }

    fn finish_stream(mut self: Box<Self>) {
        // SAFETY: CgiExchange runs on a PHP worker thread inside the Tokio handle context.
        unsafe { HttpResponder::finish(&mut self, None) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_responses_keep_their_bytes_across_slab_rollover() {
        let count = SMALL_BODY_SLAB_BYTES / SMALL_BODY_MAX + 1;
        let mut input = [0; SMALL_BODY_MAX];
        let mut responses = Vec::new();
        for i in 0..count {
            input.fill(i as u8);
            responses.push(copy_response_bytes(&input));
        }
        for (i, response) in responses.iter().enumerate() {
            assert_eq!(response.as_ref(), &[i as u8; SMALL_BODY_MAX]);
        }
    }
}
