mod body;
mod cgi;
#[cfg(test)]
pub(crate) mod tests;

use std::sync::Arc;

use http::Method;
use http::header::HOST;

pub use body::{BodyCursor, BodyView, CgiBody, Chunks};
pub(crate) use cgi::cgi_cstring;
pub use cgi::{
    CgiExchange, CgiResponder, ResponseHead, cgi_method, parse_content_length,
    parse_declared_content_length,
};
pub use rapira_net::PeerAddr as Addr;
pub use rapira_net::TlsInfo;

pub type RequestHeaders = http::HeaderMap;
pub type ResponseHeaders = http::HeaderMap;

/// Origin-form or asterisk-form URI kept zero-copy from `http::Uri` when possible.
pub enum RequestUri {
    Static(&'static str),
    Parsed(http::Uri),
    Owned(String),
}

impl RequestUri {
    #[inline]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Static(s) => s,
            Self::Parsed(u) => u.path_and_query().map_or("/", |pq| pq.as_str()),
            Self::Owned(s) => s.as_str(),
        }
    }
}

/// Request authority kept zero-copy from the `Host` header in `Request.headers` on the common HTTP/1.1 path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authority {
    None,
    HostHeader,
    Explicit(http::uri::Authority),
}

pub struct Request {
    pub method: Method,
    pub uri: RequestUri,
    /// The request-target bytes. A plugin can rebuild them from its parsed URI. None uses the bytes of `uri`.
    pub target: Option<Vec<u8>>,
    /// The authority byte for byte as the client named it.
    pub authority: Authority,
    pub https: bool,
    /// The wire and CGI spelling, for example "HTTP/2.0". The exchange view maps it to the contract spelling.
    pub protocol: &'static str,
    pub remote: Addr,
    pub server: Addr,
    pub tls: Option<Arc<TlsInfo>>,
    pub headers: RequestHeaders,
    pub body: Chunks,
    /// Unix seconds.
    pub received_at: f64,
}

impl Request {
    #[inline]
    pub fn authority_bytes(&self) -> Option<&[u8]> {
        match &self.authority {
            Authority::None => None,
            Authority::HostHeader => self.headers.get(HOST).map(|v| v.as_bytes().trim_ascii()),
            Authority::Explicit(a) => Some(a.as_str().as_bytes()),
        }
    }
}
