//! Protocol-specific HTTP connection drivers sharing the core intake, middleware, responder, and pool.

pub(crate) mod h1;
pub(crate) mod h2;

use std::sync::Arc;

use crate::middleware::PeerAddr;

/// Connection peer metadata passed from the accept/handshake stage into a protocol driver.
pub(crate) struct ConnPeer {
    pub remote: PeerAddr,
    pub server: PeerAddr,
    pub tls: Option<Arc<rapira_net::TlsInfo>>,
}
