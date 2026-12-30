use std::fs::File;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rapira_config::Mode;
use rapira_net::ListenAddr;
use serde_json::Value;
use tests::poll;

/// The boot timeout is long enough for slow macOS CI hosts.
pub const BOOT: Duration = Duration::from_secs(30);

/// A worker reached the boot failure limit before its pool served.
pub const EXIT_FAILBOOT: i32 = 70;
pub const EXIT_OK: i32 = 0;

/// This includes the default `server.stop_timeout_secs` of 30 seconds.
pub const STOP_BUDGET: Duration = Duration::from_secs(45);

const OBSERVABILITY_TIMEOUT: Duration = Duration::from_secs(10);

// Only the server binds the port. The test reads the address from that server's log.
const LOOPBACK: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));

/// A server and the directory that holds its config and log.
pub struct Server {
    child: Child,
    /// The TCP address of the first pool. A Unix listener has no TCP address here.
    pub addr: SocketAddr,
    pub dir: PathBuf,
    /// The first PHP pool in the config.
    pub(super) first_pool: &'static str,
    /// The listener of the `[grpc]` pool, when the config has one.
    pub grpc: Option<ListenAddr>,
}

impl Server {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The stdout and stderr of the server.
    pub fn log_file(&self) -> PathBuf {
        self.dir.join("server.log")
    }

    pub fn observability_addr(&self) -> SocketAddr {
        poll(OBSERVABILITY_TIMEOUT, || {
            logged_tcp_addr(&self.dir, "observability")
        })
        .unwrap_or_else(|| panic!("observability did not open\n{}", diagnostics(self)))
    }

    /// Sends SIGQUIT and waits for the server to exit. The log stays available until drop.
    /// Do not assert that a freed port refuses connections after stop because another process can bind it.
    pub fn stop(&mut self) {
        signal(self.pid(), libc::SIGQUIT);
        let status = self.wait_exit(STOP_BUDGET);
        assert_exit_code(status, EXIT_OK, self);
    }

    pub fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        // A try_wait error ends the poll, because transpose gives Some(Err). Result::ok then maps the error to None.
        poll(timeout, || self.child.try_wait().transpose()).and_then(Result::ok)
    }

    pub fn try_status(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    fn wait_for_listener(&mut self, pool: &str, mut listen: ListenAddr) {
        poll(BOOT, || {
            if let Some(status) = self.child.try_wait().expect("check server exit") {
                panic!("server exited with {status} before {pool} was ready");
            }
            if matches!(&listen, ListenAddr::Tcp(addr) if addr.port() == 0) {
                listen = ListenAddr::Tcp(logged_tcp_addr(&self.dir, pool)?);
            }
            let connected = match &listen {
                ListenAddr::Tcp(addr) => {
                    TcpStream::connect_timeout(addr, Duration::from_millis(200)).is_ok()
                }
                ListenAddr::Unix(path) => UnixStream::connect(path).is_ok(),
            };
            connected.then_some(())
        })
        .unwrap_or_else(|| panic!("{pool} did not accept connections within {BOOT:?}"));
        if pool == self.first_pool
            && let ListenAddr::Tcp(addr) = &listen
        {
            self.addr = *addr;
        }
        if pool == "grpc" {
            self.grpc = Some(listen);
        }
    }
}

impl Drop for Server {
    /// Signal only an unreaped process. The kernel can reuse a reaped PID.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            signal(self.child.id(), libc::SIGTERM);
            if self.wait_exit(Duration::from_secs(5)).is_none() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        if std::thread::panicking() {
            eprintln!("{}", log_tail(&self.dir));
            return;
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The root package builds the binary. Use `RAPIRA_BIN`, or find `rapira` in a directory above the test binary. Make a relative path absolute because the server starts in the scratch directory.
pub fn rapira_bin() -> PathBuf {
    if let Ok(p) = std::env::var("RAPIRA_BIN") {
        if !p.contains('/') {
            return PathBuf::from(p);
        }
        return std::path::absolute(p).expect("absolute RAPIRA_BIN");
    }
    let exe = std::env::current_exe().expect("current_exe");
    // the depth of the test binary below target/<profile> depends on the cargo version
    for dir in exe.ancestors() {
        let bin = dir.join("rapira");
        if bin.is_file() {
            return bin;
        }
    }
    panic!(
        "rapira binary not found above {}; build it first (cargo build -p rapira_core --bin rapira) or set RAPIRA_BIN",
        exe.display()
    );
}

/// The version that `rapira --version` prints.
pub fn rapira_version() -> String {
    let out = Command::new(rapira_bin())
        .arg("--version")
        .output()
        .expect("run rapira --version");
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim()
        .strip_prefix("rapira ")
        .unwrap_or_else(|| panic!("unexpected --version output {text:?}"))
        .to_owned()
}

/// PHP_VERSION of the PHP that `php-config` names. The build links the libphp of that PHP.
pub fn php_version() -> String {
    php_config("--version").expect("run php-config --version")
}

/// A server that exited.
pub struct Exited {
    pub status: ExitStatus,
    /// The whole server.log.
    pub log: String,
}

/// Renders `[http.pool]` before `[http]`.
/// TOML accepts an explicit super-table header after its sub-table.
/// `http_extra` renders last, so a header it opens ends the file.
fn render_config(
    listen: &ListenAddr,
    workers: usize,
    fixture: &str,
    http_extra: &str,
    extra: &str,
) -> String {
    format!(
        "[http.pool]\nworkers = {workers}\nentrypoint = \"{fixture}\"\n{extra}\n[http]\nlisten = \"{listen}\"\n{http_extra}"
    )
}

/// Renders a `[grpc]` pool with `workers` threads. A `None` value for `services` leaves the key out.
fn render_grpc(
    listen: &ListenAddr,
    workers: usize,
    entrypoint: &str,
    descriptor_set: &str,
    services: Option<&[String]>,
    extra: &str,
    pool: &str,
) -> String {
    let services = services.map_or(String::new(), |names| {
        let quoted: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
        format!("services = [{}]\n", quoted.join(", "))
    });
    format!(
        "[grpc]\nlisten = \"{listen}\"\ndescriptor_set = \"{descriptor_set}\"\n{services}{extra}\n\
         [grpc.pool]\nworkers = {workers}\nentrypoint = \"{entrypoint}\"\n{pool}"
    )
}

/// [`Spawn::http`] or [`Spawn::grpc`] starts the config. Each pool has one worker unless [`Spawn::workers`] sets its count.
/// Each fixture directory is copied to `http/` or `grpc/`, so the fixture can include its siblings. The server starts in the scratch directory.
/// PHPRC names a `php.ini` in the scratch dir with the contents of `crates/tests/fixtures/ini/shared/php.ini`, unless [`Spawn::php_ini`] replaces them or [`Spawn::no_phprc`] leaves PHPRC unset.
pub struct Spawn {
    http: Option<HttpPool>,
    http_listen: ListenAddr,
    grpc: Option<PathBuf>,
    grpc_listen: ListenAddr,
    /// The `[grpc] services` list; None leaves the key out.
    services: Option<Vec<String>>,
    /// The `[grpc] descriptor_set`; None stages `echo.binpb`.
    descriptor_set: Option<PathBuf>,
    /// Number of worker threads in each pool.
    workers: usize,
    http_extra: String,
    /// Keys inside `[http.pool]`, after `mode`.
    http_pool: String,
    grpc_extra: String,
    /// Keys inside `[grpc.pool]`.
    grpc_pool: String,
    toml: String,
    php_ini: String,
    /// False leaves PHPRC unset, so PHP reads its compiled-in php.ini.
    phprc: bool,
    env: Vec<(String, String)>,
    /// The RUST_LOG filter; None removes RUST_LOG from the environment, so the `[log]` section sets the filter.
    rust_log: Option<String>,
}

/// Builder for spawning a packed `rapira` executable directly.
pub struct PackedSpawn {
    bin: PathBuf,
    pool: &'static str,
    args: Vec<String>,
    work_dir: Option<PathBuf>,
    env: Vec<(String, String)>,
    rust_log: Option<String>,
}

impl PackedSpawn {
    /// Appends CLI arguments for the packed executable.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Sets the working directory for the packed executable.
    pub fn work_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.work_dir = Some(dir.into());
        self
    }

    /// Adds an environment variable for the packed server.
    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.to_owned(), value.to_owned()));
        self
    }

    /// Starts the packed executable and waits for its listener.
    pub fn spawn(self) -> Server {
        let dir = self.work_dir.unwrap_or_else(|| scratch_dir().into_path());
        std::fs::create_dir_all(&dir).expect("create packed work_dir");
        let mut cmd = Command::new(&self.bin);
        cmd.args(&self.args)
            .env_remove("RAPIRA_EXTRACT_DIR")
            .stdin(Stdio::null());
        let mut srv = start_child(
            cmd,
            dir,
            self.pool,
            false,
            self.rust_log.as_deref(),
            &self.env,
        );
        srv.wait_for_listener(self.pool, ListenAddr::Tcp(LOOPBACK));
        srv
    }
}

/// The `[http]` pool of a [`Spawn`].
struct HttpPool {
    mode: Mode,
    entrypoint: Entrypoint,
}

/// The `entrypoint` of the `[http]` pool.
enum Entrypoint {
    /// A fixture whose directory the spawn copies into the scratch dir.
    Fixture(PathBuf),
    /// A path that goes into the config as given, with nothing staged.
    Verbatim(String),
}

impl Spawn {
    /// An `[http]` pool in `mode` over `fixture`. `Server::addr` is its listener.
    pub fn http(mode: Mode, fixture: impl Into<PathBuf>) -> Spawn {
        Spawn {
            http: Some(HttpPool {
                mode,
                entrypoint: Entrypoint::Fixture(fixture.into()),
            }),
            ..Spawn::empty()
        }
    }

    /// An `[http]` pool in `mode` whose `entrypoint` is `path` as given, with nothing staged, so a path that no fixture can stage reaches the boot check.
    pub fn http_entrypoint(mode: Mode, path: &str) -> Spawn {
        Spawn {
            http: Some(HttpPool {
                mode,
                entrypoint: Entrypoint::Verbatim(path.to_owned()),
            }),
            ..Spawn::empty()
        }
    }

    /// A `[grpc]` pool over `fixture` that serves `rapira.test.v1.EchoService` out of `echo.binpb`. `Server::grpc` is its listener, and `Server::addr` too when it listens on TCP.
    pub fn grpc(fixture: impl Into<PathBuf>) -> Spawn {
        Spawn {
            grpc: Some(fixture.into()),
            ..Spawn::empty()
        }
    }

    /// A packed `rapira` executable whose embedded config starts `pool`.
    pub fn packed(bin: impl Into<PathBuf>, pool: &'static str) -> PackedSpawn {
        PackedSpawn {
            bin: bin.into(),
            pool,
            args: Vec::new(),
            work_dir: None,
            env: Vec::new(),
            rust_log: Some("info".to_owned()),
        }
    }

    fn empty() -> Spawn {
        let ini = tests::fixture("ini/shared/php.ini");
        Spawn {
            http: None,
            http_listen: ListenAddr::Tcp(LOOPBACK),
            grpc: None,
            grpc_listen: ListenAddr::Tcp(LOOPBACK),
            services: Some(vec![tests::grpc::ECHO_SERVICE.to_owned()]),
            descriptor_set: None,
            workers: 1,
            http_extra: String::new(),
            http_pool: String::new(),
            grpc_extra: String::new(),
            grpc_pool: String::new(),
            toml: String::new(),
            php_ini: std::fs::read_to_string(&ini)
                .unwrap_or_else(|e| panic!("read {}: {e}", ini.display())),
            phprc: true,
            env: Vec::new(),
            rust_log: Some("info".to_owned()),
        }
    }

    /// Adds the `[grpc]` pool of [`Spawn::grpc`] next to the `[http]` pool. `Server::grpc` is its listener.
    pub fn with_grpc(mut self, fixture: impl Into<PathBuf>) -> Spawn {
        self.grpc = Some(fixture.into());
        self
    }

    /// The `[http]` pool listens on `listen`.
    pub fn http_listen(mut self, listen: ListenAddr) -> Spawn {
        self.http_listen = listen;
        self
    }

    /// The `[grpc]` pool listens on `listen`.
    pub fn grpc_listen(mut self, listen: ListenAddr) -> Spawn {
        self.grpc_listen = listen;
        self
    }

    /// The `[grpc] services` list in place of `EchoService`. None leaves the key out, so the pool serves the services of the files that no other file imports.
    pub fn services(mut self, services: Option<&[&str]>) -> Spawn {
        self.services = services.map(|names| names.iter().map(|&n| n.to_owned()).collect());
        self
    }

    /// The `[grpc] descriptor_set` in place of `echo.binpb`.
    pub fn descriptor_set(mut self, path: &Path) -> Spawn {
        self.descriptor_set = Some(path.to_owned());
        self
    }

    /// Sets the number of worker threads in each pool.
    pub fn workers(mut self, count: usize) -> Spawn {
        self.workers = count;
        self
    }

    /// Keys inside `[http]`, for example `server_port = 8080`. The text may open `[http.*]` tables after its keys.
    pub fn http_extra(mut self, keys: &str) -> Spawn {
        self.http_extra += keys;
        self.http_extra.push('\n');
        self
    }

    /// Keys inside `[http.pool]`, for example `max_requests = 2`.
    pub fn http_pool(mut self, keys: &str) -> Spawn {
        self.http_pool += keys;
        self.http_pool.push('\n');
        self
    }

    /// Keys inside `[grpc]`, for example `reflection = true`. The text may open `[grpc.*]` tables after its keys.
    pub fn grpc_extra(mut self, keys: &str) -> Spawn {
        self.grpc_extra += keys;
        self.grpc_extra.push('\n');
        self
    }

    /// Keys inside `[grpc.pool]`, for example `max_boot_failures = 0`.
    pub fn grpc_pool(mut self, keys: &str) -> Spawn {
        self.grpc_pool += keys;
        self.grpc_pool.push('\n');
        self
    }

    /// Top-level tables at the end of the config, for example `[server]`.
    pub fn toml(mut self, tables: &str) -> Spawn {
        self.toml += tables;
        self.toml.push('\n');
        self
    }

    /// Let the OS select the observability port. Read it with `Server::observability_addr`.
    pub fn observability(self, tables: &str) -> Spawn {
        self.toml(&format!(
            "[observability]\nlisten = \"{LOOPBACK}\"\n{tables}"
        ))
    }

    /// `[log] format = "json"`, for the readers in `tests::server_log`. RUST_LOG still selects the records.
    pub fn json_log(self) -> Spawn {
        self.toml("[log]\nformat = \"json\"")
    }

    /// The contents of the `php.ini` in the scratch dir.
    pub fn php_ini(mut self, contents: &str) -> Spawn {
        contents.clone_into(&mut self.php_ini);
        self
    }

    /// Leaves PHPRC unset. PHP then reads the php.ini at its configured path.
    pub fn no_phprc(mut self) -> Spawn {
        self.phprc = false;
        self
    }

    /// An environment variable of the server.
    pub fn env(mut self, key: &str, value: &str) -> Spawn {
        self.env.push((key.to_owned(), value.to_owned()));
        self
    }

    /// The RUST_LOG filter of the server. The default is `info`.
    pub fn rust_log(mut self, filter: &str) -> Spawn {
        self.rust_log = Some(filter.to_owned());
        self
    }

    /// Removes RUST_LOG from the environment, so the `[log]` section sets the filter.
    pub fn no_rust_log(mut self) -> Spawn {
        self.rust_log = None;
        self
    }

    /// Start the server and wait for its listeners. Use [`super::wait_serving`] to wait for PHP.
    pub fn spawn(self) -> Server {
        let mut srv = self.spawn_without_waiting();
        if self.http.is_some() {
            srv.wait_for_listener("http", self.http_listen);
        }
        if self.grpc.is_some() {
            srv.wait_for_listener("grpc", self.grpc_listen);
        }
        srv
    }

    /// Start once without waiting for a listener. Competing servers can share the same address.
    pub fn spawn_without_waiting(&self) -> Server {
        let dir = scratch_dir().into_path();
        let config = dir.join("rapira.toml");
        std::fs::write(&config, self.stage(&dir)).expect("write config");
        let mut cmd = Command::new(rapira_bin());
        cmd.arg("serve").arg(config);
        start_child(
            cmd,
            dir,
            if self.http.is_some() { "http" } else { "grpc" },
            self.phprc,
            self.rust_log.as_deref(),
            &self.env,
        )
    }

    /// Spawn the server, wait for it to exit, and return its status with the full log. A long backtrace can hide the boot error in the last 40 lines.
    pub fn boot_failure(self) -> Exited {
        let mut srv = self.spawn_without_waiting();
        let status = srv.wait_exit(BOOT).expect("rapira did not exit");
        let log = std::fs::read_to_string(srv.log_file()).unwrap_or_default();
        Exited { status, log }
    }

    /// Copy the fixtures and render the configuration.
    fn stage(&self, dir: &Path) -> String {
        std::fs::write(dir.join("php.ini"), &self.php_ini).expect("write php.ini");
        let mut config = String::new();
        if let Some(pool) = &self.http {
            let entrypoint = match &pool.entrypoint {
                Entrypoint::Fixture(fixture) => stage_dir(dir, "http", fixture),
                Entrypoint::Verbatim(path) => path.clone(),
            };
            let extra = format!("mode = \"{}\"\n{}", pool.mode, self.http_pool);
            config += &render_config(
                &self.http_listen,
                self.workers,
                &entrypoint,
                &self.http_extra,
                &extra,
            );
            config.push('\n');
        }
        if let Some(fixture) = &self.grpc {
            let descriptor_set = match &self.descriptor_set {
                Some(path) => path.display().to_string(),
                None => {
                    std::fs::copy(tests::echo_descriptor_set(), dir.join("echo.binpb"))
                        .expect("copy echo.binpb");
                    "echo.binpb".to_owned()
                }
            };
            config += &render_grpc(
                &self.grpc_listen,
                self.workers,
                &stage_dir(dir, "grpc", fixture),
                &descriptor_set,
                self.services.as_deref(),
                &self.grpc_extra,
                &self.grpc_pool,
            );
            config.push('\n');
        }
        config + &self.toml
    }
}

fn start_child(
    mut cmd: Command,
    dir: PathBuf,
    first_pool: &'static str,
    phprc: bool,
    rust_log: Option<&str>,
    env: &[(String, String)],
) -> Server {
    let log = File::create(dir.join("server.log")).expect("create server.log");
    cmd.current_dir(&dir);
    cmd.env_remove("OTEL_TRACES_SAMPLER");
    if phprc {
        cmd.env("PHPRC", &dir);
    } else {
        cmd.env_remove("PHPRC");
    }
    match rust_log {
        Some(v) => cmd.env("RUST_LOG", v),
        None => cmd.env_remove("RUST_LOG"),
    };
    for (k, v) in env {
        cmd.env(k, v);
    }
    let child = cmd
        .stdout(Stdio::from(log.try_clone().expect("clone log fd")))
        .stderr(Stdio::from(log))
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {:?}: {e}", cmd.get_program()));
    Server {
        child,
        addr: LOOPBACK,
        dir,
        first_pool,
        grpc: None,
    }
}

/// Copies the files of the directory of `fixture` into `dir/sub`; returns the entrypoint relative to `dir`.
fn stage_dir(dir: &Path, sub: &str, fixture: &Path) -> String {
    let name = fixture
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_else(|| panic!("fixture {} has no utf-8 file name", fixture.display()));
    let from = fixture.parent().expect("fixture has a directory");
    let to = dir.join(sub);
    std::fs::create_dir_all(&to).expect("create the fixture dir");
    for entry in std::fs::read_dir(from).unwrap_or_else(|e| panic!("read {}: {e}", from.display()))
    {
        let path = entry.expect("fixture dir entry").path();
        if path.is_file() {
            std::fs::copy(&path, to.join(path.file_name().expect("file name")))
                .unwrap_or_else(|e| panic!("copy {}: {e}", path.display()));
        }
    }
    format!("{sub}/{name}")
}

/// Parses a logged listener socket address, ignoring an incomplete trailing line.
pub(super) fn logged_listener_addr(dir: &Path, target: &str, suffix: &str) -> Option<SocketAddr> {
    let log = std::fs::read_to_string(dir.join("server.log")).ok()?;
    let prefix = format!("{target}: listening on ");
    log.rsplit_once('\n')?.0.lines().find_map(|line| {
        if let Some((_, rest)) = line.split_once(&prefix) {
            return rest.strip_suffix(suffix)?.parse().ok();
        }
        let record: Value = serde_json::from_str(line).ok()?;
        if record["target"] != target {
            return None;
        }
        record["fields"]["message"]
            .as_str()?
            .strip_prefix("listening on ")?
            .strip_suffix(suffix)?
            .parse()
            .ok()
    })
}

/// Port zero takes its bound address from the listener log.
fn logged_tcp_addr(dir: &Path, pool: &str) -> Option<SocketAddr> {
    logged_listener_addr(dir, pool, "")
}

pub fn signal(pid: u32, sig: i32) {
    // SAFETY: kill is a plain syscall; a stale pid returns ESRCH, which we ignore.
    unsafe {
        libc::kill(pid as libc::pid_t, sig);
    }
}

pub fn assert_exit_code(status: Option<ExitStatus>, expected: i32, srv: &Server) {
    match status.and_then(|s| s.code()) {
        Some(code) if code == expected => {}
        Some(code) => panic!("expected exit {expected}, got {code}\n{}", diagnostics(srv)),
        None => panic!(
            "expected exit {expected}, but the server got a fatal signal or still runs\n{}",
            diagnostics(srv)
        ),
    }
}

/// The server PID and recent log records for failure messages.
pub fn diagnostics(srv: &Server) -> String {
    format!("server pid {}\n{}", srv.pid(), log_tail(&srv.dir))
}

fn log_tail(dir: &Path) -> String {
    let path = dir.join("server.log");
    let content = std::fs::read_to_string(&path).unwrap_or_default();
    let tail: Vec<&str> = content.lines().rev().take(40).collect();
    let body: String = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
    format!(
        "--- server.log tail ({}) ---\n{body}\n--- end ---",
        path.display()
    )
}

/// Scratch directory that removes its tree on drop.
pub struct ScratchDir(Option<PathBuf>);

impl ScratchDir {
    pub fn path(&self) -> &Path {
        self.0.as_deref().expect("scratch dir present")
    }

    /// Consumes the guard and keeps the directory on disk for another owner.
    fn into_path(mut self) -> PathBuf {
        self.0.take().expect("scratch dir present")
    }
}

impl std::ops::Deref for ScratchDir {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        self.path()
    }
}

impl AsRef<Path> for ScratchDir {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

pub fn scratch_dir() -> ScratchDir {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("rapira-e2e-{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    ScratchDir(Some(dir))
}

pub fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/e2e/fixtures")
        .join(name)
}

/// Trimmed stdout of the `php-config` that the build script uses (crates/sapi/build.rs), or None when it fails.
fn php_config(arg: &str) -> Option<String> {
    let bin = std::env::var("PHP_CONFIG").unwrap_or_else(|_| "php-config".into());
    let out = Command::new(bin).arg(arg).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// `extension_dir` of the linked PHP.
fn php_extension_dir() -> Option<PathBuf> {
    php_config("--extension-dir").map(PathBuf::from)
}

/// The shared object for `name`, or None when this PHP build lacks it.
pub fn php_extension(name: &str) -> Option<PathBuf> {
    php_extension_dir()
        .map(|d| d.join(name))
        .filter(|p| p.exists())
}

/// Bind and release an ephemeral loopback port. Only address-conflict tests require the same nonzero port for two listeners.
pub fn free_port() -> u16 {
    let l = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    l.local_addr().expect("local_addr").port()
}

/// Waits for exit 0 on a blocking thread. The clients on the test runtime can continue during the drain.
pub async fn exited(mut srv: Server) -> Server {
    tokio::task::spawn_blocking(move || {
        let status = srv.wait_exit(STOP_BUDGET);
        assert_exit_code(status, EXIT_OK, &srv);
        srv
    })
    .await
    .expect("the wait task")
}

/// Sends SIGQUIT, then waits in [`exited`].
pub async fn stop(srv: Server) -> Server {
    signal(srv.pid(), libc::SIGQUIT);
    exited(srv).await
}
