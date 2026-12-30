//! The http plugin. It serves HTTP/1.1 on the configured listener, and PHP answers every request.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::middleware::MiddlewareChain;
use rapira_net::{ListenAddr, PreparedListener};
use rapira_sapi::plugin::{Plugin, ServeFuture};
use rapira_sapi::rapira_plugin;
use rapira_sapi::work::Intake;
use tokio::sync::watch;

pub mod config;
mod drivers;
pub mod intake;
pub mod middleware;
pub mod multipart;
pub mod otel;
pub mod php;
mod responder;
mod serve;

pub use php::rapira_http_register_classes;

pub struct Config {
    pub listen: ListenAddr,
    pub server_name: String,
    pub server_port: u16,
    pub max_body_size: usize,
    /// The classic and worker modes build the CGI view, so they drop the field names that alias a CGI variable.
    pub superglobals: bool,
    pub write_timeout: Duration,
    pub keepalive_timeout: Duration,
    pub tls: Option<rapira_net::tls::TlsAcceptor>,
    pub http2: Option<config::Http2Settings>,
    pub http3: Option<config::Http3Settings>,
    /// Precomputed `Alt-Svc` response header emitted on HTTPS HTTP/1.1 and HTTP/2 responses when `[http.http3]` is enabled.
    pub alt_svc: Option<http::HeaderValue>,
    /// `[http].middleware` in config order. The first entry is outermost.
    pub middleware: MiddlewareChain,
    /// The multipart limits and the process spool directory for dispatcher mode.
    pub uploads: Option<Arc<multipart::Uploads>>,
    /// The containment root of sendFile() in dispatcher mode.
    pub sendfile_root: Option<PathBuf>,
}

pub struct Server {
    config: Config,
    prepared: PreparedListener,
    prepared_h3: Option<drivers::h3::PreparedH3>,
}

impl Plugin for Server {
    fn name(&self) -> &'static str {
        "http"
    }

    fn dispatcher(&self) -> *const rapira_plugin {
        &raw const php::rapira_http_plugin
    }

    fn worker_init(&self) -> Arc<dyn Fn() + Send + Sync> {
        let identity =
            rapira_sapi::HttpIdentity::new(&self.config.server_name, self.config.server_port);
        let sendfile_root = self.config.sendfile_root.clone();
        Arc::new(move || {
            identity.enter();
            if let Some(root) = &sendfile_root {
                php::set_sendfile_root(root.clone());
            }
        })
    }

    fn serve(
        self: Box<Self>,
        intake: Intake,
        otel: Option<Arc<rapira_otel::Otel>>,
        stop: watch::Receiver<bool>,
        drain_grace: Duration,
    ) -> ServeFuture {
        Box::pin(serve::serve(*self, intake, otel, stop, drain_grace))
    }
}
