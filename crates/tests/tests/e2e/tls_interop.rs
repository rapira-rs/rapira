//! External `curl` interoperability tests across HTTP/1.1, HTTP/2, and HTTP/3 with TLS and mTLS.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail, ensure};
use rapira_config::Mode;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SerialNumber,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tests::fixture;

use crate::harness::{Spawn, logged_h3_udp_addr, stop};

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);
static REQ_SEQ: AtomicU64 = AtomicU64::new(0);

struct InteropCerts {
    path: PathBuf,
    root_ca: PathBuf,
    server_chain: PathBuf,
    server_key: PathBuf,
    client_cert: PathBuf,
    client_key: PathBuf,
    client_fingerprint: String,
}

impl Drop for InteropCerts {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

impl InteropCerts {
    fn create() -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rapira-curl-interop-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create interop cert temp dir");

        let mut root_params = CertificateParams::new(Vec::new()).expect("root CA params");
        root_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        root_params
            .distinguished_name
            .push(DnType::CommonName, "Rapira Interop Root CA");
        root_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let root_key = KeyPair::generate().expect("root CA key");
        let root_cert = root_params.self_signed(&root_key).expect("root CA cert");
        let root_issuer = Issuer::new(root_params, root_key);

        let mut inter_params = CertificateParams::new(Vec::new()).expect("intermediate CA params");
        inter_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        inter_params
            .distinguished_name
            .push(DnType::CommonName, "Rapira Interop Intermediate CA");
        inter_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let inter_key = KeyPair::generate().expect("intermediate CA key");
        let inter_cert = inter_params
            .signed_by(&inter_key, &root_issuer)
            .expect("intermediate CA cert");
        let inter_issuer = Issuer::new(inter_params, inter_key);

        let mut server_params =
            CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .expect("server leaf params");
        server_params.is_ca = IsCa::NoCa;
        server_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        server_params.serial_number = Some(SerialNumber::from_slice(&[0x01, 0x02]));
        let server_key = KeyPair::generate().expect("server leaf key");
        let server_cert = server_params
            .signed_by(&server_key, &inter_issuer)
            .expect("server leaf cert");

        let mut client_params =
            CertificateParams::new(vec!["client.local".to_owned()]).expect("client leaf params");
        client_params.is_ca = IsCa::NoCa;
        client_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        client_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        client_params
            .distinguished_name
            .push(DnType::OrganizationName, "Rapira Interop Org");
        client_params.serial_number = Some(SerialNumber::from_slice(&[0x00, 0x9b, 0x24]));
        let client_key = KeyPair::generate().expect("client leaf key");
        let client_cert = client_params
            .signed_by(&client_key, &root_issuer)
            .expect("client leaf cert");

        let root_ca = path.join("root-ca.pem");
        let server_chain = path.join("server-chain.pem");
        let server_key_path = path.join("server.key");
        let client_cert_path = path.join("client.pem");
        let client_key_path = path.join("client.key");

        let mut chain_pem = server_cert.pem();
        chain_pem.push_str(&inter_cert.pem());

        std::fs::write(&root_ca, root_cert.pem()).expect("write root CA");
        std::fs::write(&server_chain, chain_pem).expect("write server chain");
        std::fs::write(&server_key_path, server_key.serialize_pem()).expect("write server key");
        std::fs::write(&client_cert_path, client_cert.pem()).expect("write client cert");
        std::fs::write(&client_key_path, client_key.serialize_pem()).expect("write client key");

        Self {
            path,
            root_ca,
            server_chain,
            server_key: server_key_path,
            client_cert: client_cert_path,
            client_key: client_key_path,
            client_fingerprint: hex_lower(&Sha256::digest(client_cert.der().as_ref())),
        }
    }

    fn tls_extra(&self, extra: &str) -> String {
        format!(
            "[http.tls]\ncert = {:?}\nkey = {:?}\n{extra}",
            self.server_chain, self.server_key
        )
    }
}

struct CurlTool {
    bin: String,
    version_output: String,
    has_http2: bool,
    has_http3: bool,
}

fn require_http3_env() -> bool {
    std::env::var_os("RAPIRA_REQUIRE_CURL_HTTP3").is_some_and(|v| !v.is_empty() && v != "0")
}

fn parse_curl_features(version_output: &str) -> (bool, bool) {
    let mut has_http2 = false;
    let mut has_http3 = false;
    for line in version_output.lines() {
        if let Some(rest) = line.strip_prefix("Features:") {
            for token in rest.split_whitespace() {
                if token == "HTTP2" {
                    has_http2 = true;
                } else if token == "HTTP3" {
                    has_http3 = true;
                }
            }
        }
    }
    (has_http2, has_http3)
}

fn probe_curl(bin: &str) -> Result<CurlTool> {
    let out = Command::new(bin)
        .arg("-V")
        .output()
        .with_context(|| format!("execute `{bin} -V`"))?;
    ensure!(
        out.status.success(),
        "`{bin} -V` exited with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let version_output = String::from_utf8_lossy(&out.stdout).into_owned();
    let (has_http2, has_http3) = parse_curl_features(&version_output);
    Ok(CurlTool {
        bin: bin.to_owned(),
        version_output,
        has_http2,
        has_http3,
    })
}

impl CurlTool {
    fn detect() -> Option<Self> {
        let require_http3 = require_http3_env();
        if let Some(bin) = std::env::var_os("CURL_BIN").filter(|v| !v.is_empty()) {
            let bin = bin.to_string_lossy().into_owned();
            let tool = probe_curl(&bin).unwrap_or_else(|err| {
                panic!("CURL_BIN={bin} failed to run: {err}");
            });
            if require_http3 && !(tool.has_http2 && tool.has_http3) {
                panic!(
                    "RAPIRA_REQUIRE_CURL_HTTP3 is set, but {} lacks HTTP2/HTTP3:\n{}",
                    tool.bin, tool.version_output
                );
            }
            return Some(tool);
        }

        let candidates = [
            "curl",
            "/opt/homebrew/opt/curl/bin/curl",
            "/home/linuxbrew/.linuxbrew/opt/curl/bin/curl",
        ];
        let mut fallback = None;
        for candidate in candidates {
            let Ok(tool) = probe_curl(candidate) else {
                continue;
            };
            if tool.has_http2 && tool.has_http3 {
                return Some(tool);
            }
            if fallback.is_none() {
                fallback = Some(tool);
            }
        }
        if require_http3 {
            let detail = fallback.as_ref().map_or_else(
                || "no curl executable found".to_owned(),
                |t| format!("best candidate {}:\n{}", t.bin, t.version_output),
            );
            panic!(
                "RAPIRA_REQUIRE_CURL_HTTP3 is set, but no curl with HTTP2 and HTTP3 was found ({detail})"
            );
        }
        fallback
    }
}

struct CurlResponse {
    ok: bool,
    exit_code: Option<i32>,
    http_code: Option<u64>,
    http_version: Option<String>,
    ssl_verify_result: Option<i64>,
    headers: String,
    body: Vec<u8>,
    stderr: String,
}

fn run_curl(
    curl: &CurlTool,
    certs: &InteropCerts,
    port: u16,
    extra_args: &[&str],
    path: &str,
    body_bytes: Option<&[u8]>,
) -> Result<CurlResponse> {
    let seq = REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    let body_path = certs.path.join(format!("body-{seq}.bin"));
    let headers_path = certs.path.join(format!("headers-{seq}.txt"));
    let req_path = certs.path.join(format!("req-{seq}.bin"));

    let mut cmd = Command::new(&curl.bin);
    cmd.args(["--silent", "--show-error", "--max-time", "10", "--cacert"])
        .arg(&certs.root_ca)
        .args(["--resolve", &format!("localhost:{port}:127.0.0.1"), "-o"])
        .arg(&body_path)
        .arg("-D")
        .arg(&headers_path)
        .args(["-w", "%{json}"])
        .args(extra_args);

    if let Some(payload) = body_bytes {
        std::fs::write(&req_path, payload).context("write curl request body")?;
        cmd.arg("--data-binary")
            .arg(format!("@{}", req_path.display()));
    }

    cmd.arg(format!("https://localhost:{port}{path}"));
    let out = cmd
        .output()
        .with_context(|| format!("execute `{}` for {path}", curl.bin))?;

    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let meta: Value = serde_json::from_str(stdout.trim())
        .with_context(|| format!("parse curl write-out JSON `{stdout}` (stderr: {stderr})"))?;
    let body = std::fs::read(&body_path).unwrap_or_default();
    let headers = std::fs::read_to_string(&headers_path).unwrap_or_default();
    let _ = std::fs::remove_file(&body_path);
    let _ = std::fs::remove_file(&headers_path);
    if body_bytes.is_some() {
        let _ = std::fs::remove_file(&req_path);
    }

    Ok(CurlResponse {
        ok: out.status.success(),
        exit_code: out.status.code(),
        http_code: meta["http_code"].as_u64(),
        http_version: meta["http_version"].as_str().map(str::to_owned),
        ssl_verify_result: meta["ssl_verify_result"].as_i64(),
        headers,
        body,
        stderr,
    })
}

fn find_header_value<'a>(raw_headers: &'a str, name: &str) -> Option<&'a str> {
    raw_headers.lines().find_map(|line| {
        let (k, v) = line.trim_end_matches('\r').split_once(':')?;
        k.eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn parse_inspect_json(resp: &CurlResponse, label: &str) -> Result<Value> {
    ensure!(
        resp.ok,
        "{label}: curl failed (exit {:?}): {}",
        resp.exit_code,
        resp.stderr
    );
    ensure!(
        resp.http_code == Some(200),
        "{label}: expected HTTP 200, got {:?} (body: {})",
        resp.http_code,
        String::from_utf8_lossy(&resp.body)
    );
    ensure!(
        resp.ssl_verify_result == Some(0),
        "{label}: expected ssl_verify_result=0, got {:?}",
        resp.ssl_verify_result
    );
    serde_json::from_slice(&resp.body).with_context(|| format!("{label}: decode /inspect JSON"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn curl_interop_http1_http2_http3_tls_chain_and_features() -> Result<()> {
    let Some(curl) = CurlTool::detect() else {
        eprintln!("skipping curl interop test: no curl binary found");
        return Ok(());
    };
    if !curl.has_http2 {
        if require_http3_env() {
            bail!(
                "RAPIRA_REQUIRE_CURL_HTTP3 is set, but {} lacks HTTP2:\n{}",
                curl.bin,
                curl.version_output
            );
        }
        eprintln!("skipping curl interop test: {} lacks HTTP2", curl.bin);
        return Ok(());
    }

    let certs = InteropCerts::create();
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_extra(&certs.tls_extra("min_version = \"1.2\"\n[http.http2]\n[http.http3]\n"))
        .spawn();
    let port = srv.addr.port();
    assert_eq!(logged_h3_udp_addr(&srv), srv.addr);
    let expected_alt_svc = format!("h3=\":{port}\"; ma=86400");

    // 1. HTTP/1.1 with TLS 1.2 (leaf + intermediate chain validated by curl TLS backend).
    let r = run_curl(
        &curl,
        &certs,
        port,
        &["--http1.1", "--tlsv1.2", "--tls-max", "1.2"],
        "/inspect",
        None,
    )?;
    let j = parse_inspect_json(&r, "http1.1 tls1.2")?;
    assert_eq!(r.http_version.as_deref(), Some("1.1"));
    assert_eq!(j["protocol"], "HTTP/1.1");
    assert_eq!(j["tls"]["version"], "TLSv1.2");
    assert!(j["tls"]["cipher"].as_str().is_some_and(|c| !c.is_empty()));
    assert_eq!(j["tls"]["negotiatedProtocol"], "http/1.1");
    assert_eq!(j["tls"]["requestedServerName"], "localhost");
    assert_eq!(
        find_header_value(&r.headers, "alt-svc"),
        Some(expected_alt_svc.as_str())
    );

    // 2. HTTP/1.1 with TLS 1.3 POST body.
    let h1_body = b"hello-h1-tls13";
    let r = run_curl(
        &curl,
        &certs,
        port,
        &["--http1.1", "--tlsv1.3"],
        "/inspect",
        Some(h1_body),
    )?;
    let j = parse_inspect_json(&r, "http1.1 tls1.3 post")?;
    assert_eq!(j["tls"]["version"], "TLSv1.3");
    assert_eq!(j["body_len"], h1_body.len());

    // 3. HTTP/2 over TLS (ALPN h2) POST body + Alt-Svc.
    let h2_body = b"hello-h2-alpn";
    let r = run_curl(&curl, &certs, port, &["--http2"], "/inspect", Some(h2_body))?;
    let j = parse_inspect_json(&r, "http2 post")?;
    assert_eq!(r.http_version.as_deref(), Some("2"));
    assert_eq!(j["protocol"], "HTTP/2");
    assert_eq!(j["tls"]["negotiatedProtocol"], "h2");
    assert!(j["tls"]["cipher"].as_str().is_some_and(|c| !c.is_empty()));
    assert_eq!(j["body_len"], h2_body.len());
    assert_eq!(
        find_header_value(&r.headers, "alt-svc"),
        Some(expected_alt_svc.as_str())
    );

    // 4. HTTP/2 103 Early Hints and trailers.
    let r = run_curl(&curl, &certs, port, &["--http2"], "/hints", None)?;
    ensure!(
        r.ok && r.http_code == Some(200),
        "http2 /hints failed: {}",
        r.stderr
    );
    assert_eq!(r.body, b"hints-ok");
    assert!(
        r.headers.contains(" 103"),
        "expected 103 status in HTTP/2 headers:\n{}",
        r.headers
    );
    assert!(
        r.headers.contains("</a.css>; rel=preload; as=style"),
        "expected 103 Link header in HTTP/2 headers:\n{}",
        r.headers
    );

    let r = run_curl(&curl, &certs, port, &["--http2"], "/trailers-stream", None)?;
    ensure!(
        r.ok && r.http_code == Some(200),
        "http2 /trailers-stream failed: {}",
        r.stderr
    );
    assert_eq!(r.body, b"part1-part2");

    // 5. HTTP/3 over QUIC (--http3-only) when curl supports HTTP3.
    if curl.has_http3 {
        let h3_body = b"hello-h3-quic";
        let r = run_curl(
            &curl,
            &certs,
            port,
            &["--http3-only"],
            "/inspect",
            Some(h3_body),
        )?;
        let j = parse_inspect_json(&r, "http3 post")?;
        assert_eq!(r.http_version.as_deref(), Some("3"));
        assert_eq!(j["protocol"], "HTTP/3");
        assert_eq!(j["tls"]["version"], "TLSv1.3");
        assert_eq!(j["tls"]["negotiatedProtocol"], "h3");
        assert!(j["tls"]["cipher"].is_null());
        assert_eq!(j["tls"]["requestedServerName"], "localhost");
        assert_eq!(j["body_len"], h3_body.len());

        let r = run_curl(&curl, &certs, port, &["--http3-only"], "/hints", None)?;
        ensure!(
            r.ok && r.http_code == Some(200),
            "http3 /hints failed: {}",
            r.stderr
        );
        assert_eq!(r.body, b"hints-ok");
        assert!(
            r.headers.contains(" 103"),
            "expected 103 status in HTTP/3 headers:\n{}",
            r.headers
        );
        assert!(
            r.headers.contains("</a.css>; rel=preload; as=style"),
            "expected 103 Link header in HTTP/3 headers:\n{}",
            r.headers
        );

        let r = run_curl(
            &curl,
            &certs,
            port,
            &["--http3-only"],
            "/trailers-stream",
            None,
        )?;
        ensure!(
            r.ok && r.http_code == Some(200),
            "http3 /trailers-stream failed: {}",
            r.stderr
        );
        assert_eq!(r.body, b"part1-part2");
    } else if require_http3_env() {
        bail!(
            "RAPIRA_REQUIRE_CURL_HTTP3 is set, but {} lacks HTTP3:\n{}",
            curl.bin,
            curl.version_output
        );
    } else {
        eprintln!(
            "skipping HTTP/3 curl interop checks: {} lacks HTTP3",
            curl.bin
        );
    }
    let _ = stop(srv).await;

    // 6. min_version = "1.3" rejects TLS 1.2 and accepts TLS 1.3.
    let srv_13 = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_extra(&certs.tls_extra("min_version = \"1.3\"\n"))
        .spawn();
    let port_13 = srv_13.addr.port();
    let rejected = run_curl(
        &curl,
        &certs,
        port_13,
        &["--http1.1", "--tlsv1.2", "--tls-max", "1.2"],
        "/fast",
        None,
    )?;
    ensure!(
        !rejected.ok,
        "expected TLS 1.2 to be rejected when min_version = 1.3"
    );
    let accepted = run_curl(
        &curl,
        &certs,
        port_13,
        &["--http1.1", "--tlsv1.3"],
        "/inspect",
        None,
    )?;
    let j = parse_inspect_json(&accepted, "min_version=1.3 tls1.3")?;
    assert_eq!(j["tls"]["version"], "TLSv1.3");
    let _ = stop(srv_13).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn curl_interop_mtls_required_across_http1_http2_and_http3() -> Result<()> {
    let Some(curl) = CurlTool::detect() else {
        eprintln!("skipping curl mTLS interop test: no curl binary found");
        return Ok(());
    };
    if !curl.has_http2 {
        if require_http3_env() {
            bail!(
                "RAPIRA_REQUIRE_CURL_HTTP3 is set, but {} lacks HTTP2:\n{}",
                curl.bin,
                curl.version_output
            );
        }
        eprintln!("skipping curl mTLS interop test: {} lacks HTTP2", curl.bin);
        return Ok(());
    }

    let certs = InteropCerts::create();
    let srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_extra(&certs.tls_extra(&format!(
            "min_version = \"1.2\"\nclient_auth = \"required\"\nclient_ca = {:?}\n[http.http2]\n[http.http3]\n",
            certs.root_ca
        )))
        .spawn();
    let port = srv.addr.port();
    assert_eq!(logged_h3_udp_addr(&srv), srv.addr);

    let cert_arg = certs.client_cert.to_string_lossy().into_owned();
    let key_arg = certs.client_key.to_string_lossy().into_owned();

    let mut cases = vec![("--http1.1", "HTTP/1.1"), ("--http2", "HTTP/2")];
    if curl.has_http3 {
        cases.push(("--http3-only", "HTTP/3"));
    } else if require_http3_env() {
        bail!(
            "RAPIRA_REQUIRE_CURL_HTTP3 is set, but {} lacks HTTP3:\n{}",
            curl.bin,
            curl.version_output
        );
    } else {
        eprintln!("skipping HTTP/3 curl mTLS checks: {} lacks HTTP3", curl.bin);
    }

    for (flag, expected_protocol) in cases {
        let missing = run_curl(&curl, &certs, port, &[flag], "/inspect", None)?;
        ensure!(
            !missing.ok,
            "{expected_protocol}: expected mTLS rejection without client certificate"
        );

        let with_cert = run_curl(
            &curl,
            &certs,
            port,
            &[flag, "--cert", &cert_arg, "--key", &key_arg],
            "/inspect",
            None,
        )?;
        let j = parse_inspect_json(&with_cert, &format!("{expected_protocol} mTLS"))?;
        assert_eq!(j["protocol"], expected_protocol);
        assert_eq!(j["tls"]["certSerial"], "9b24");
        assert_eq!(j["tls"]["certOrganization"], "Rapira Interop Org");
        assert_eq!(j["tls"]["certFingerprint"], certs.client_fingerprint);
    }

    let _ = stop(srv).await;
    Ok(())
}
