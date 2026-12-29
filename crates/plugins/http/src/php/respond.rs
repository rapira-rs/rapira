//! This module implements writeHead(), writeBody(), writeTrailers() and flush() over the HTTP responder.

use rapira_sapi::zend_string;

use super::headers::{SplitHead, forbidden_trailer, visit_head_table, walk_response_head};
use super::*;

/// A core returns a Verb and throws nothing. `throw_verb` throws after the core dropped its owned state, because `zend_throw_*` can bail out.
#[derive(Debug, PartialEq)]
pub(super) enum Verb {
    Ok,
    Finalized,
    HeadWritten,
    Discarded,
    ContentLengthExceeded,
    BadField(&'static CStr),
    FileNotSendable(&'static CStr),
    HeadNotWritten,
}

/// Throws the exception of `v`. Returns true for `Verb::Ok`, which throws nothing.
/// # Safety
/// The engine is active. The call can bail out on OOM.
pub(super) unsafe fn throw_verb(v: Verb) -> bool {
    unsafe {
        match v {
            Verb::Ok => return true,
            Verb::Finalized => zend::throw_exception(
                rapira_ce_already_finalized_error,
                c"the response already ended",
            ),
            Verb::HeadWritten => zend::throw_exception(
                rapira_ce_http_head_already_written_error,
                c"the final head has already been written",
            ),
            Verb::Discarded => zend::throw_exception(
                rapira_ce_work_discarded_exception,
                c"the host closed the exchange first",
            ),
            Verb::ContentLengthExceeded => zend::throw_exception(
                rapira_ce_http_content_length_exceeded_error,
                c"the write goes past the content-length the head declared",
            ),
            Verb::BadField(msg) => zend::throw_value_error(msg),
            Verb::HeadNotWritten => zend::throw_exception(
                rapira_ce_http_head_not_written_error,
                c"no final head has been committed yet",
            ),
            Verb::FileNotSendable(msg) => {
                zend::throw_exception(rapira_ce_http_file_not_sendable_exception, msg);
            }
        }
    }
    false
}

pub(super) struct Closed;

fn set_length(st: &ExchangeState, head: &mut ResponseHead, len: Option<u64>) {
    if st.bodiless {
        head.omitted_len = len;
    } else {
        head.known_len = st.declared_cl.or(len);
    }
}

/// Emits the committed or implicit 200 response head onto the wire.
pub(super) fn emit_head(st: &mut ExchangeState, no_transform: bool) -> Result<(), Closed> {
    let (mut head, needs_hop_strip) = match std::mem::replace(&mut st.phase, Phase::Sent) {
        Phase::Open => (ResponseHead::new(200), false),
        Phase::Committed(committed) => (committed.head, committed.has_hop_by_hop),
        phase => {
            st.phase = phase;
            return Ok(());
        }
    };
    head.no_transform = no_transform;
    set_length(st, &mut head, None);
    let Some(responder) = st.responder.as_mut() else {
        return Err(Closed);
    };
    responder
        .write_head(head, needs_hop_strip)
        .map_err(|_| Closed)
}

/// Sets `Phase::Discarded` so `release()` does not count the unit a second time.
pub(super) fn discard_unit(st: &mut ExchangeState) {
    if st.settled() {
        return;
    }
    st.phase = Phase::Discarded;
    st.unlink_spools();
    Outcome::Failure.record();
    if let Some(mut responder) = st.responder.take() {
        responder.discard();
    }
}

/// The check before a write. It discards a cancelled unit. A settled unit takes no more writes.
pub(super) fn closed(st: &mut ExchangeState) -> Option<Verb> {
    if st.cancelled() {
        discard_unit(st);
        return Some(Verb::Discarded);
    }
    st.settled().then_some(Verb::Finalized)
}

/// # Safety
/// The engine is active on this thread.
pub(super) unsafe fn write_trailers_core(
    st: &mut ExchangeState,
    trailers: Option<HeaderMap>,
) -> Verb {
    if let Some(verb) = closed(st) {
        return verb;
    }
    if matches!(st.phase, Phase::Open) {
        return Verb::HeadNotWritten;
    }
    if matches!(st.phase, Phase::Committed(_)) && st.sent_body == 0 {
        return send_complete(st, &[], 0, trailers);
    }
    unsafe { seal_with_trailers(st, trailers) };
    Verb::Ok
}

/// # Safety
/// `held` is the slot of a live exchange. `trailers` is a live array that ZPP owns. The engine is active.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_exchange_write_trailers(
    held: *const HeldPtr,
    trailers: *mut HashTable,
) -> bool {
    guard(false, || unsafe {
        let st = &mut *(*held).state::<ExchangeState>();
        let collect = st.accepts_trailers() && !st.bodiless;
        let mut map = collect.then(HeaderMap::new);
        let mut forbidden = false;
        if let Err(msg) = visit_head_table(trailers, |name, value| {
            forbidden |= forbidden_trailer(name.as_str());
            if let Some(map) = &mut map {
                map.append(name, value);
            }
        }) {
            zend::throw_value_error(msg);
            return false;
        }
        if forbidden {
            zend::throw_value_error(
                c"the field may not travel in a trailer section: framing, routing, authentication, request modifiers, response controls and content format stay in the head",
            );
            return false;
        }
        let map = map.filter(|m| !m.is_empty());
        throw_verb(write_trailers_core(st, map))
    })
}

/// Interim `1xx` heads are advisory. HTTP/1.x drops them, while HTTP/2 delivers `103 Early Hints`.
pub(super) fn write_interim_head_core(st: &mut ExchangeState, interim: Option<HeaderMap>) -> Verb {
    if st.cancelled() {
        discard_unit(st);
        return Verb::Discarded;
    }
    if !matches!(st.phase, Phase::Open) {
        return Verb::HeadWritten;
    }
    if let Some(headers) = interim
        && let Some(responder) = st.responder.as_mut()
        && responder.send_interim(headers).is_err()
    {
        discard_unit(st);
        return Verb::Discarded;
    }
    Verb::Ok
}

pub(super) fn write_head_core(st: &mut ExchangeState, status: u16, split: SplitHead) -> Verb {
    let check = write_interim_head_core(st, None);
    if check != Verb::Ok {
        return check;
    }
    let declared_cl = match split.declared_cl {
        Ok(cl) => cl,
        Err(msg) => return Verb::BadField(msg),
    };
    st.declared_cl = declared_cl;
    st.phase = Phase::Committed(CommittedHead {
        head: ResponseHead {
            headers: split.headers,
            known_len: declared_cl,
            ..ResponseHead::new(status)
        },
        has_hop_by_hop: split.has_hop_by_hop,
    });
    // A 1xx response carries no body (RFC 9112 §6.3), the same as 204 and 304. A committed 101 therefore drops its chunks. https://www.rfc-editor.org/rfc/rfc9112#section-6.3
    if crate::responder::is_bodiless_status(status) {
        st.bodiless = true;
    }
    Verb::Ok
}

/// # Safety
/// `held` is the slot of a live exchange. `headers` is NULL or a live array that ZPP owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_exchange_write_head(
    held: *const HeldPtr,
    status: i64,
    headers: *mut HashTable,
) -> bool {
    guard(false, || unsafe {
        let st = &mut *(*held).state::<ExchangeState>();
        if !(100..=599).contains(&status) {
            rapira_sapi::zend_value_error(
                c"status must be between 100 and 599, %lld given".as_ptr(),
                status as std::ffi::c_longlong,
            );
            return false;
        }
        let status = status as u16;
        if status != 101 && (100..200).contains(&status) {
            let mut interim = (status == 103 && st.accepts_interim()).then(HeaderMap::new);
            if let Err(msg) = visit_head_table(headers, |name, value| {
                if let Some(map) = &mut interim {
                    map.append(name, value);
                }
            }) {
                zend::throw_value_error(msg);
                return false;
            }
            if let Some(map) = &mut interim {
                crate::responder::strip_hop_by_hop(map, crate::responder::WireProtocol::Http1);
            }
            return throw_verb(write_interim_head_core(st, interim));
        }
        let split = match walk_response_head(headers) {
            Ok(split) => split,
            Err(msg) => {
                zend::throw_value_error(msg);
                return false;
            }
        };
        throw_verb(write_head_core(st, status, split))
    })
}

/// Sends a one-shot response without allocating a stream channel and seals the exchange.
pub(super) fn finish_one_shot(
    st: &mut ExchangeState,
    accepted_len: u64,
    no_transform: bool,
    send: impl FnOnce(&mut HttpResponder, ResponseHead, bool) -> Result<(), ()>,
) -> Verb {
    st.unlink_spools();
    let (mut head, needs_hop_strip) = match std::mem::replace(&mut st.phase, Phase::Open) {
        Phase::Open => (ResponseHead::new(200), false),
        Phase::Committed(committed) => (committed.head, committed.has_hop_by_hop),
        other => {
            st.phase = other;
            unreachable!("finish_one_shot requires Open or Committed phase");
        }
    };
    head.no_transform = no_transform;
    set_length(st, &mut head, Some(accepted_len));
    let Some(mut responder) = st.responder.take() else {
        discard_unit(st);
        return Verb::Discarded;
    };
    if send(&mut responder, head, needs_hop_strip).is_err() {
        st.phase = Phase::Discarded;
        Outcome::Failure.record();
        return Verb::Discarded;
    }
    st.sent_body = accepted_len;
    st.phase = Phase::Sealed;
    Outcome::Success.record();
    Verb::Ok
}

fn send_complete(
    st: &mut ExchangeState,
    body: &[u8],
    accepted_len: u64,
    trailers: Option<HeaderMap>,
) -> Verb {
    finish_one_shot(
        st,
        accepted_len,
        false,
        |responder, head, needs_hop_strip| {
            responder.write_complete(head, body, needs_hop_strip, trailers)
        },
    )
}

/// # Safety
/// `st` is valid. For streamed chunks, the caller runs inside a Tokio handle context.
pub(super) unsafe fn write_body_core(st: &mut ExchangeState, bytes: &[u8], eos: bool) -> Verb {
    if let Some(verb) = closed(st) {
        return verb;
    }
    let len = bytes.len();
    if len == 0 && !eos {
        return Verb::Ok;
    }
    // One-shot fast path: hand head + body over the single oneshot without allocating a stream channel.
    if eos
        && st.sent_body == 0
        && matches!(st.phase, Phase::Open | Phase::Committed(_))
        && st.declared_cl.is_none_or(|cl| (len as u64) <= cl)
    {
        return send_complete(st, bytes, len as u64, None);
    }

    if let Some(cl) = st.declared_cl
        && st.sent_body + (len as u64) > cl
    {
        let fit = (cl - st.sent_body) as usize;
        if st.sent_body == 0 && matches!(st.phase, Phase::Open | Phase::Committed(_)) {
            let _ = send_complete(st, &bytes[..fit], cl, None);
            return Verb::ContentLengthExceeded;
        }
        if fit > 0
            && !st.bodiless
            && let Some(responder) = st.responder.as_mut()
        {
            let _ = unsafe { responder.write_chunk(&bytes[..fit]) };
        }
        st.sent_body = cl;
        unsafe { seal(st) };
        return Verb::ContentLengthExceeded;
    }

    if emit_head(st, false).is_err() {
        discard_unit(st);
        return Verb::Discarded;
    }
    st.sent_body += len as u64;
    if len > 0 && !st.bodiless {
        let Some(responder) = st.responder.as_mut() else {
            discard_unit(st);
            return Verb::Discarded;
        };
        if unsafe { responder.write_chunk(bytes) }.is_err() {
            discard_unit(st);
            return Verb::Discarded;
        }
    }
    if eos {
        unsafe { seal(st) };
    }
    Verb::Ok
}

/// # Safety
/// `held` is the slot of a live exchange. `s` is a live string that ZPP holds for the call. The engine is active.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_exchange_write_body(
    held: *const HeldPtr,
    s: *mut zend_string,
    eos: bool,
) -> bool {
    guard(false, || unsafe {
        let st = &mut *(*held).state::<ExchangeState>();
        let bytes = zend::zstr_bytes(s);
        throw_verb(write_body_core(st, bytes, eos))
    })
}

/// # Safety
/// The engine is active on this thread.
pub(super) unsafe fn seal_with_trailers(st: &mut ExchangeState, trailers: Option<HeaderMap>) {
    st.unlink_spools();
    st.phase = Phase::Sealed;
    Outcome::Success.record();
    if let Some(mut responder) = st.responder.take() {
        unsafe { responder.finish(trailers) };
    }
}

/// # Safety
/// The engine is active on this thread.
pub(super) unsafe fn seal(st: &mut ExchangeState) {
    unsafe { seal_with_trailers(st, None) };
}

pub(super) fn flush_core(st: &mut ExchangeState) -> Verb {
    if let Some(verb) = closed(st) {
        return verb;
    }
    match emit_head(st, false) {
        Ok(()) => Verb::Ok,
        Err(Closed) => {
            discard_unit(st);
            Verb::Discarded
        }
    }
}

/// # Safety
/// `held` is the slot of a live exchange. The engine is active on this thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rapira_rs_exchange_flush(held: *const HeldPtr) -> bool {
    guard(false, || unsafe {
        let st = &mut *(*held).state::<ExchangeState>();
        throw_verb(flush_core(st))
    })
}
