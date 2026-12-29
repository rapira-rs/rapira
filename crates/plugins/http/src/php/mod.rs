//! This module has the Rust code behind the PHP classes of the http plugin: the class entries and the exchange state.

use std::{
    ffi::{CStr, c_char},
    fmt::NumBuffer,
    net::{IpAddr, SocketAddr},
};

use crate::middleware::ResponseHead;
use http::HeaderMap;
use http::header::{HeaderName, HeaderValue};
use rapira_sapi::callbacks::guard;
use rapira_sapi::exchange::{build_address, ip_text};
use rapira_sapi::types::{Addr, Request};
use rapira_sapi::work::{BudgetLease, Held, HeldPtr, Outcome};
use rapira_sapi::{
    HashTable, IS_ARRAY, IS_STRING, add_next_index_object, object_init_ex, rapira_array_init,
    rapira_ce_already_finalized_error, rapira_ce_work_discarded_exception, rapira_plugin, zend,
    zend_class_entry, zval,
};

use crate::multipart::{HeaderRef, MultipartBody, SpooledFile, UploadedFile};
use crate::responder::HttpResponder;

mod headers;
mod request;
mod respond;
mod sendfile;
#[cfg(test)]
mod tests;

pub(crate) use sendfile::set_sendfile_root;

// The class entries of the http stub. rapira_http_register_classes assigns them in MINIT (rapira_http.h).
unsafe extern "C" {
    pub static mut rapira_ce_http_multipart: *mut zend_class_entry;
    pub static mut rapira_ce_http_form_field: *mut zend_class_entry;
    pub static mut rapira_ce_http_uploaded_file: *mut zend_class_entry;
    pub static mut rapira_ce_http_request: *mut zend_class_entry;
    pub static mut rapira_ce_http_head_already_written_error: *mut zend_class_entry;
    pub static mut rapira_ce_http_head_not_written_error: *mut zend_class_entry;
    pub static mut rapira_ce_http_content_length_exceeded_error: *mut zend_class_entry;
    pub static mut rapira_ce_http_file_not_sendable_exception: *mut zend_class_entry;
    // The unit class. It is the class of the object that receive() creates for an ExchangeState.
    static mut rapira_ce_http_exchange: *mut zend_class_entry;
    // The record of the http plugin (rapira_http_classes.c).
    pub static mut rapira_http_plugin: rapira_plugin;
    pub fn rapira_http_register_classes();
}

pub(super) struct CommittedHead {
    pub(super) head: ResponseHead,
    pub(super) has_hop_by_hop: bool,
}

/// The head locks on the first head or body write. A body write sends an implicit 200 head first.
enum Phase {
    /// No head is written.
    Open,
    /// `writeHead()` stored the final head, and it is not sent.
    Committed(CommittedHead),
    /// The head went out onto the wire.
    Sent,
    /// The exchange finished cleanly.
    Sealed,
    /// The unit closed before finishing.
    Discarded,
}

/// Formats `$uri` into `push`, returning false if `push` rejects a slice (for example stack buffer full).
pub(crate) fn write_uri_abs(
    req: &Request,
    authority: Option<&[u8]>,
    mut push: impl FnMut(&str) -> bool,
) -> bool {
    let scheme = if req.https { "https://" } else { "http://" };
    if !push(scheme) {
        return false;
    }
    match authority {
        Some(a) => {
            if !push(&String::from_utf8_lossy(a)) {
                return false;
            }
        }
        None => match &req.server {
            Addr::Inet(SocketAddr::V4(sa)) => {
                let mut ip_buf = [0u8; 39];
                let ip = ip_text(IpAddr::V4(*sa.ip()), &mut ip_buf);
                let mut port_buf = NumBuffer::new();
                if !push(ip) || !push(":") || !push(sa.port().format_into(&mut port_buf)) {
                    return false;
                }
            }
            Addr::Inet(sa) => {
                if !push(&sa.to_string()) {
                    return false;
                }
            }
            Addr::Unix(_) => {
                let identity = rapira_sapi::HttpIdentity::current();
                let mut port_buf = NumBuffer::new();
                if !push(identity.name())
                    || !push(":")
                    || !push(identity.port.format_into(&mut port_buf))
                {
                    return false;
                }
            }
        },
    }
    let uri_str = req.uri.as_str();
    let path = if uri_str.starts_with('/') {
        uri_str
    } else {
        "/"
    };
    push(path)
}

/// The `$uri` of the `Request` object.
pub fn uri_abs(req: &Request) -> String {
    let authority = req.authority_bytes();
    let host_len = authority.map_or(21, <[u8]>::len);
    let mut out = String::with_capacity(8 + host_len + req.uri.as_str().len().max(1));
    write_uri_abs(req, authority, |s| {
        out.push_str(s);
        true
    });
    out
}

/// Multipart storage for an exchange: full parsed body until `getRequest()` copies it into PHP, then only spooled upload files until finalize or drop.
enum Multipart {
    None,
    Parsed(Box<MultipartBody>),
    Spools(Vec<SpooledFile>),
}

pub struct ExchangeState {
    // The multipart field comes before responder, so the drop in declaration order unlinks the spool files before the responder signals completion.
    multipart: Multipart,
    /// Cleared after `getRequest()` memoizes the PHP `Request` object.
    req: Option<Request>,
    responder: Option<HttpResponder>,
    /// The first `getRequest()` fills it. The state keeps the owned `$uri` because a Zend OOM bailout longjmps through the builder frame, so that frame holds no values with Drop glue.
    uri_abs: Option<String>,
    /// Reserved pool body-budget bytes held until `getRequest()` copies into PHP or the unit drops.
    budget: Option<BudgetLease>,
    phase: Phase,
    declared_cl: Option<u64>,
    /// The bytes accepted toward `declared_cl`. Bodiless units count too, so a HEAD handler gets the same errors.
    sent_body: u64,
    /// True for 204, 304, 101 or a HEAD request. The state then accepts chunks and drops them.
    bodiless: bool,
}

impl ExchangeState {
    pub(crate) fn new(
        req: Request,
        multipart: Option<Box<MultipartBody>>,
        responder: HttpResponder,
    ) -> Self {
        let bodiless = req.method == http::Method::HEAD;

        Self {
            multipart: multipart.map_or(Multipart::None, Multipart::Parsed),
            req: Some(req),
            responder: Some(responder),
            uri_abs: None,
            budget: None,
            phase: Phase::Open,
            declared_cl: None,
            sent_body: 0,
            bodiless,
        }
    }

    fn unlink_spools(&mut self) {
        match &mut self.multipart {
            Multipart::None => {}
            Multipart::Parsed(body) => {
                for f in &mut body.files {
                    f.file.unlink();
                }
            }
            Multipart::Spools(files) => {
                for f in files {
                    f.unlink();
                }
            }
        }
    }

    /// Drops Rust request storage and releases the pool body budget after `getRequest()` copies them into PHP.
    pub(super) fn release_request(&mut self) {
        self.req = None;
        self.uri_abs = None;
        if let Multipart::Parsed(body) = std::mem::replace(&mut self.multipart, Multipart::None) {
            let spools = body.into_spools();
            if !spools.is_empty() {
                self.multipart = Multipart::Spools(spools);
            }
        }
        self.budget = None;
    }

    #[inline]
    pub(super) fn accepts_interim(&self) -> bool {
        self.responder
            .as_ref()
            .is_some_and(HttpResponder::accepts_interim)
    }

    #[inline]
    pub(super) fn accepts_trailers(&self) -> bool {
        self.responder
            .as_ref()
            .is_some_and(HttpResponder::accepts_trailers)
    }

    /// Seals a unit that PHP did not answer. Sends `status` before the head goes out; after that, dropping the responder aborts the stream without blocking.
    fn fail(&mut self, status: u16) {
        self.unlink_spools();
        let Some(mut responder) = self.responder.take() else {
            return;
        };
        if !matches!(self.phase, Phase::Sent) {
            responder.send_error(status);
        }
    }
}

impl Held for ExchangeState {
    fn settled(&self) -> bool {
        matches!(self.phase, Phase::Sealed | Phase::Discarded)
    }

    /// A finalized unit holds no responder, so only an open one can see the client go.
    fn cancelled(&self) -> bool {
        matches!(self.phase, Phase::Discarded)
            || self
                .responder
                .as_ref()
                .is_some_and(HttpResponder::is_cancelled)
    }

    fn discard(&mut self) {
        respond::discard_unit(self);
    }

    /// Seals the unit with a 500.
    fn lost(&mut self) {
        self.fail(500);
    }

    /// Seals the unit with a 503 after a failed boot.
    fn shed(mut self: Box<Self>) {
        self.fail(503);
    }

    fn class(&self) -> *mut zend_class_entry {
        // SAFETY: MINIT sets the class entry before any worker starts.
        unsafe { rapira_ce_http_exchange }
    }

    fn attach_budget(&mut self, lease: BudgetLease) {
        self.budget = Some(lease);
    }
}
