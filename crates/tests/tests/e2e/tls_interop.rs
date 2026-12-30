//! External `curl` interoperability tests across HTTP/1.1, HTTP/2, and HTTP/3 with TLS and mTLS.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rapira_config::Mode;
use rcgen::{BasicConstraints, ExtendedKeyUsagePurpose};
use serde_json::Value;
use tests::{fixture, poll};

use crate::harness::tls::{http_tls_extra, make_ca, make_leaf, make_signed_ca, sha256_hex};
use crate::harness::{ScratchDir, Server, Spawn, diagnostics, logged_h3_udp_addr, scratch_dir};

static REQ_SEQ: AtomicU64 = AtomicU64::new(0);

struct InteropCerts {
    dir: ScratchDir,
    root_ca: PathBuf,
    server_chain: PathBuf,
    server_key: PathBuf,
    client_cert: PathBuf,
    client_key: PathBuf,
    client_fingerprint: String,
    untrusted_client_cert: PathBuf,
    untrusted_client_key: PathBuf,
}

impl InteropCerts {
    fn create() -> Self {
        let dir = scratch_dir();
        let path = dir.path();

        let root = make_ca("Rapira Interop Root CA");
        let inter = make_signed_ca(
            "Rapira Interop Intermediate CA",
            BasicConstraints::Constrained(0),
            &root.issuer,
        );

        let (server_cert, server_key) = make_leaf(
            &inter.issuer,
            vec!["localhost".to_owned(), "127.0.0.1".to_owned()],
            &[0x01, 0x02],
            None,
            Some(ExtendedKeyUsagePurpose::ServerAuth),
        );
        let (client_cert, client_key) = make_leaf(
            &root.issuer,
            vec!["client.local".to_owned()],
            &[0x00, 0x9b, 0x24],
            Some("Rapira Interop Org"),
            Some(ExtendedKeyUsagePurpose::ClientAuth),
        );

        let untrusted_ca = make_ca("Untrusted Client CA");
        let (untrusted_client, untrusted_client_key) = make_leaf(
            &untrusted_ca.issuer,
            vec!["evil.local".to_owned()],
            &[0x09],
            Some("Evil Org"),
            Some(ExtendedKeyUsagePurpose::ClientAuth),
        );

        let root_ca = path.join("root-ca.pem");
        let server_chain = path.join("server-chain.pem");
        let server_key_path = path.join("server.key");
        let client_cert_path = path.join("client.pem");
        let client_key_path = path.join("client.key");
        let untrusted_client_cert = path.join("untrusted-client.pem");
        let untrusted_client_key_path = path.join("untrusted-client.key");

        let mut chain_pem = server_cert.pem();
        chain_pem.push_str(&inter.cert.pem());

        std::fs::write(&root_ca, root.cert.pem()).expect("write root CA");
        std::fs::write(&server_chain, chain_pem).expect("write server chain");
        std::fs::write(&server_key_path, server_key.serialize_pem()).expect("write server key");
        std::fs::write(&client_cert_path, client_cert.pem()).expect("write client cert");
        std::fs::write(&client_key_path, client_key.serialize_pem()).expect("write client key");
        std::fs::write(&untrusted_client_cert, untrusted_client.pem())
            .expect("write untrusted client cert");
        std::fs::write(
            &untrusted_client_key_path,
            untrusted_client_key.serialize_pem(),
        )
        .expect("write untrusted client key");

        Self {
            dir,
            root_ca,
            server_chain,
            server_key: server_key_path,
            client_cert: client_cert_path,
            client_key: client_key_path,
            client_fingerprint: sha256_hex(client_cert.der().as_ref()),
            untrusted_client_cert,
            untrusted_client_key: untrusted_client_key_path,
        }
    }

    fn tls_extra(&self, extra: &str) -> String {
        http_tls_extra(&self.server_chain, &self.server_key, extra)
    }
}

struct CurlFeatures {
    has_http2: bool,
    has_http3: bool,
}

struct CurlTool {
    bin: String,
    version_output: String,
    features: CurlFeatures,
}

fn require_http3_env() -> bool {
    std::env::var_os("RAPIRA_REQUIRE_CURL_HTTP3").is_some_and(|v| !v.is_empty() && v != "0")
}

fn parse_curl_features(version_output: &str) -> CurlFeatures {
    let mut has_http2 = false;
    let mut has_http3 = false;
    for line in version_output.lines() {
        if let Some(rest) = line.strip_prefix("Features:") {
            for token in rest.split_whitespace() {
                match token {
                    "HTTP2" => has_http2 = true,
                    "HTTP3" => has_http3 = true,
                    _ => {}
                }
            }
        }
    }
    CurlFeatures {
        has_http2,
        has_http3,
    }
}

fn probe_curl(bin: &str) -> Result<CurlTool> {
    let out = Command::new(bin)
        .args(["-q", "-V"])
        .output()
        .with_context(|| format!("execute `{bin} -q -V`"))?;
    ensure!(
        out.status.success(),
        "`{bin} -V` exited with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let version_output = String::from_utf8_lossy(&out.stdout).into_owned();
    let features = parse_curl_features(&version_output);
    Ok(CurlTool {
        bin: bin.to_owned(),
        version_output,
        features,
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
            if require_http3 && !(tool.features.has_http2 && tool.features.has_http3) {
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
        let mut fallback: Option<Self> = None;
        for candidate in candidates {
            let Ok(tool) = probe_curl(candidate) else {
                continue;
            };
            if tool.features.has_http2 && tool.features.has_http3 {
                return Some(tool);
            }
            let prefer = fallback
                .as_ref()
                .is_none_or(|prev| tool.features.has_http2 && !prev.features.has_http2);
            if prefer {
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

    fn detect_http2(test_name: &str) -> Option<Self> {
        let Some(tool) = Self::detect() else {
            eprintln!("skipping {test_name}: no curl binary found");
            return None;
        };
        if !tool.features.has_http2 {
            eprintln!("skipping {test_name}: {} lacks HTTP2", tool.bin);
            return None;
        }
        Some(tool)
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

struct ResponseBlock {
    status: u16,
    headers: Vec<(String, String)>,
}

impl ResponseBlock {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct ParsedHeaders {
    responses: Vec<ResponseBlock>,
    trailers: Vec<(String, String)>,
}

impl ParsedHeaders {
    fn trailer(&self, name: &str) -> Option<&str> {
        self.trailers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn parse_header_dump(raw: &str) -> Result<ParsedHeaders> {
    let mut responses = Vec::new();
    let mut trailers = Vec::new();
    let mut block_lines = Vec::new();

    let flush = |lines: &mut Vec<&str>,
                 responses: &mut Vec<ResponseBlock>,
                 trailers: &mut Vec<(String, String)>|
     -> Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        if lines[0].starts_with("HTTP/") {
            let status_str = lines[0]
                .split_whitespace()
                .nth(1)
                .with_context(|| format!("missing status code in `{}`", lines[0]))?;
            let status: u16 = status_str
                .parse()
                .with_context(|| format!("invalid status code `{status_str}` in `{}`", lines[0]))?;
            let mut headers = Vec::new();
            for line in &lines[1..] {
                let (k, v) = line
                    .split_once(':')
                    .with_context(|| format!("invalid header line `{line}`"))?;
                headers.push((k.to_owned(), v.trim().to_owned()));
            }
            responses.push(ResponseBlock { status, headers });
        } else {
            for line in lines.iter() {
                let (k, v) = line
                    .split_once(':')
                    .with_context(|| format!("invalid trailer line `{line}`"))?;
                trailers.push((k.to_owned(), v.trim().to_owned()));
            }
        }
        lines.clear();
        Ok(())
    };

    for raw_line in raw.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            flush(&mut block_lines, &mut responses, &mut trailers)?;
        } else {
            block_lines.push(line);
        }
    }
    flush(&mut block_lines, &mut responses, &mut trailers)?;

    Ok(ParsedHeaders {
        responses,
        trailers,
    })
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
    let body_path = certs.dir.path().join(format!("body-{seq}.bin"));
    let headers_path = certs.dir.path().join(format!("headers-{seq}.txt"));
    let req_path = certs.dir.path().join(format!("req-{seq}.bin"));

    let mut cmd = Command::new(&curl.bin);
    cmd.args([
        "-q",
        "--silent",
        "--show-error",
        "--max-time",
        "10",
        "--noproxy",
        "*",
        "--cacert",
    ])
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
    let trimmed = stdout.trim();
    ensure!(
        !trimmed.is_empty(),
        "`{}` exited with {} before writing JSON for {path} (stderr: {stderr})",
        curl.bin,
        out.status
    );
    let meta: Value = serde_json::from_str(trimmed).with_context(|| {
        format!(
            "parse curl write-out JSON for {path} (status: {}, stderr: {stderr}): `{trimmed}`",
            out.status
        )
    })?;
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

fn count_handshake_failures(srv: &Server, prefix: &str, reason: &str) -> usize {
    let Ok(log) = std::fs::read_to_string(srv.log_file()) else {
        return 0;
    };
    let Some((complete, _)) = log.rsplit_once('\n') else {
        return 0;
    };
    complete
        .lines()
        .filter(|line| line.contains(prefix) && line.contains(" failed: ") && line.contains(reason))
        .count()
}

fn wait_handshake_failure(
    srv: &Server,
    prefix: &str,
    reason: &str,
    before: usize,
    label: &str,
) -> Result<()> {
    let found = poll(Duration::from_secs(2), || {
        (count_handshake_failures(srv, prefix, reason) > before).then_some(())
    });
    ensure!(
        found.is_some(),
        "{label}: expected new `{prefix}... failed: ...{reason}` log entry in server.log\n{}",
        diagnostics(srv)
    );
    Ok(())
}

fn assert_tls_rejected(
    resp: &CurlResponse,
    allowed_exit_codes: &[i32],
    require_stderr: bool,
    label: &str,
) -> Result<()> {
    ensure!(!resp.ok, "{label}: expected TLS rejection, got exit 0");
    ensure!(
        resp.http_code == Some(0),
        "{label}: expected http_code=0 on rejected handshake, got {:?}",
        resp.http_code
    );
    ensure!(
        resp.exit_code
            .is_some_and(|code| allowed_exit_codes.contains(&code)),
        "{label}: expected exit code in {allowed_exit_codes:?}, got {:?} (stderr: {})",
        resp.exit_code,
        resp.stderr
    );
    if require_stderr {
        let lower = resp.stderr.to_ascii_lowercase();
        let tls_error = [
            "ssl",
            "tls",
            "alert",
            "certificate",
            "handshake",
            "protocol version",
            "crypto",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
        ensure!(
            tls_error,
            "{label}: expected TLS error text in stderr, got: {}",
            resp.stderr
        );
    }
    Ok(())
}

struct MultiplexCase<'a> {
    label: &'a str,
    flag: &'a str,
    http_version: &'a str,
    protocol: &'a str,
    alpn: &'a str,
    post_body: &'a [u8],
    expect_cipher: bool,
    expected_alt_svc: Option<&'a str>,
}

fn verify_multiplex_protocol(
    curl: &CurlTool,
    certs: &InteropCerts,
    port: u16,
    case: &MultiplexCase<'_>,
) -> Result<()> {
    let r = run_curl(
        curl,
        certs,
        port,
        &[case.flag],
        "/inspect",
        Some(case.post_body),
    )?;
    let j = parse_inspect_json(&r, case.label)?;
    assert_eq!(r.http_version.as_deref(), Some(case.http_version));
    assert_eq!(j["protocol"], case.protocol);
    assert_eq!(j["tls"]["version"], "TLSv1.3");
    assert_eq!(j["tls"]["negotiatedProtocol"], case.alpn);
    if case.expect_cipher {
        assert!(j["tls"]["cipher"].as_str().is_some_and(|c| !c.is_empty()));
    } else {
        assert!(j["tls"]["cipher"].is_null());
    }
    assert_eq!(j["tls"]["requestedServerName"], "localhost");
    assert_eq!(j["body_len"], case.post_body.len());
    if let Some(expected_alt_svc) = case.expected_alt_svc {
        let parsed = parse_header_dump(&r.headers)?;
        let final_resp = parsed
            .responses
            .last()
            .context("expected response header block")?;
        assert_eq!(final_resp.status, 200);
        assert_eq!(final_resp.header("alt-svc"), Some(expected_alt_svc));
    }

    let hints = run_curl(curl, certs, port, &[case.flag], "/hints", None)?;
    ensure!(
        hints.ok && hints.http_code == Some(200),
        "{} /hints failed (exit {:?}): {}",
        case.label,
        hints.exit_code,
        hints.stderr
    );
    assert_eq!(hints.http_version.as_deref(), Some(case.http_version));
    assert_eq!(hints.ssl_verify_result, Some(0));
    assert_eq!(hints.body, b"hints-ok");
    let parsed_hints = parse_header_dump(&hints.headers)?;
    assert_eq!(
        parsed_hints.responses.len(),
        3,
        "{} /hints expected two 103 blocks and one 200 block:\n{}",
        case.label,
        hints.headers
    );
    assert_eq!(parsed_hints.responses[0].status, 103);
    assert_eq!(
        parsed_hints.responses[0].header("link"),
        Some("</a.css>; rel=preload; as=style")
    );
    assert_eq!(parsed_hints.responses[1].status, 103);
    assert_eq!(
        parsed_hints.responses[1].header("link"),
        Some("</b.js>; rel=preload; as=script")
    );
    assert_eq!(parsed_hints.responses[2].status, 200);

    let trailers = run_curl(curl, certs, port, &[case.flag], "/trailers-stream", None)?;
    ensure!(
        trailers.ok && trailers.http_code == Some(200),
        "{} /trailers-stream failed (exit {:?}): {}",
        case.label,
        trailers.exit_code,
        trailers.stderr
    );
    assert_eq!(trailers.http_version.as_deref(), Some(case.http_version));
    assert_eq!(trailers.ssl_verify_result, Some(0));
    assert_eq!(trailers.body, b"part1-part2");
    let parsed_trailers = parse_header_dump(&trailers.headers)?;
    assert_eq!(
        parsed_trailers.responses.len(),
        1,
        "{} /trailers-stream expected one response block:\n{}",
        case.label,
        trailers.headers
    );
    assert_eq!(parsed_trailers.responses[0].status, 200);
    assert_eq!(
        parsed_trailers.responses[0].header("trailer"),
        Some("x-digest")
    );
    assert_eq!(
        parsed_trailers.trailer("x-digest"),
        Some("sha256-ok"),
        "{} /trailers-stream missing x-digest trailer in dump:\n{}",
        case.label,
        trailers.headers
    );

    Ok(())
}

#[test]
fn curl_interop_http1_http2_http3_tls_chain_and_features() -> Result<()> {
    let Some(curl) =
        CurlTool::detect_http2("curl_interop_http1_http2_http3_tls_chain_and_features")
    else {
        return Ok(());
    };

    let certs = InteropCerts::create();
    let mut srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .http_extra(&certs.tls_extra("min_version = \"1.2\"\n[http.http2]\n[http.http3]\n"))
        .spawn();
    let port = srv.addr.port();
    assert_eq!(logged_h3_udp_addr(&srv), srv.addr);
    let expected_alt_svc = format!("h3=\":{port}\"; ma=86400");

    // HTTP/1.1 with TLS 1.2 (leaf + intermediate chain validated by curl TLS backend).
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
    let parsed_h1 = parse_header_dump(&r.headers)?;
    let final_h1 = parsed_h1
        .responses
        .last()
        .context("expected HTTP/1.1 response header block")?;
    assert_eq!(final_h1.header("alt-svc"), Some(expected_alt_svc.as_str()));

    // HTTP/1.1 with TLS 1.3 POST body.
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

    // HTTP/2 over TLS (and HTTP/3 over QUIC when supported by curl).
    let mut cases = vec![MultiplexCase {
        label: "http2",
        flag: "--http2",
        http_version: "2",
        protocol: "HTTP/2",
        alpn: "h2",
        post_body: b"hello-h2-alpn",
        expect_cipher: true,
        expected_alt_svc: Some(expected_alt_svc.as_str()),
    }];
    if curl.features.has_http3 {
        cases.push(MultiplexCase {
            label: "http3",
            flag: "--http3-only",
            http_version: "3",
            protocol: "HTTP/3",
            alpn: "h3",
            post_body: b"hello-h3-quic",
            expect_cipher: false,
            expected_alt_svc: None,
        });
    } else {
        eprintln!(
            "skipping HTTP/3 curl interop checks: {} lacks HTTP3",
            curl.bin
        );
    }
    for case in &cases {
        verify_multiplex_protocol(&curl, &certs, port, case)?;
    }

    srv.stop();
    Ok(())
}

#[test]
fn curl_interop_tls_min_version_13_rejects_tls12() -> Result<()> {
    let Some(curl) = CurlTool::detect() else {
        eprintln!("skipping curl_interop_tls_min_version_13_rejects_tls12: no curl binary found");
        return Ok(());
    };

    let certs = InteropCerts::create();
    let mut srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .rust_log("info,http=debug")
        .http_extra(&certs.tls_extra("min_version = \"1.3\"\n"))
        .spawn();
    let port = srv.addr.port();

    let before = count_handshake_failures(&srv, "TLS handshake from ", "peer is incompatible:");
    let rejected = run_curl(
        &curl,
        &certs,
        port,
        &["--http1.1", "--tlsv1.2", "--tls-max", "1.2"],
        "/fast",
        None,
    )?;
    assert_tls_rejected(&rejected, &[35], true, "min_version=1.3 rejects tls1.2")?;
    wait_handshake_failure(
        &srv,
        "TLS handshake from ",
        "peer is incompatible:",
        before,
        "min_version=1.3 rejects tls1.2",
    )?;

    let accepted = run_curl(
        &curl,
        &certs,
        port,
        &["--http1.1", "--tlsv1.3"],
        "/inspect",
        None,
    )?;
    let j = parse_inspect_json(&accepted, "min_version=1.3 tls1.3")?;
    assert_eq!(j["tls"]["version"], "TLSv1.3");

    srv.stop();
    Ok(())
}

#[test]
fn curl_interop_mtls_required_across_http1_http2_and_http3() -> Result<()> {
    let Some(curl) =
        CurlTool::detect_http2("curl_interop_mtls_required_across_http1_http2_and_http3")
    else {
        return Ok(());
    };

    let certs = InteropCerts::create();
    let mut srv = Spawn::http(Mode::Dispatcher, fixture("http2/dispatcher.php"))
        .rust_log("info,http=debug")
        .http_extra(&certs.tls_extra(&format!(
            "min_version = \"1.2\"\nclient_auth = \"required\"\nclient_ca = {:?}\n[http.http2]\n[http.http3]\n",
            certs.root_ca
        )))
        .spawn();
    let port = srv.addr.port();
    assert_eq!(logged_h3_udp_addr(&srv), srv.addr);

    let cert_arg = certs.client_cert.to_string_lossy().into_owned();
    let key_arg = certs.client_key.to_string_lossy().into_owned();
    let untrusted_cert_arg = certs.untrusted_client_cert.to_string_lossy().into_owned();
    let untrusted_key_arg = certs.untrusted_client_key.to_string_lossy().into_owned();

    struct MtlsCase<'a> {
        flag: &'a str,
        expected_protocol: &'a str,
        log_prefix: &'a str,
        allowed_exits: &'a [i32],
    }

    let mut cases = vec![
        MtlsCase {
            flag: "--http1.1",
            expected_protocol: "HTTP/1.1",
            log_prefix: "TLS handshake from ",
            allowed_exits: &[35, 55, 56],
        },
        MtlsCase {
            flag: "--http2",
            expected_protocol: "HTTP/2",
            log_prefix: "TLS handshake from ",
            allowed_exits: &[35, 55, 56],
        },
    ];
    if curl.features.has_http3 {
        cases.push(MtlsCase {
            flag: "--http3-only",
            expected_protocol: "HTTP/3",
            log_prefix: "HTTP/3 handshake from ",
            allowed_exits: &[35, 56, 95],
        });
    } else {
        eprintln!("skipping HTTP/3 curl mTLS checks: {} lacks HTTP3", curl.bin);
    }

    for case in cases {
        let missing_label = format!("{} mTLS missing client cert", case.expected_protocol);
        let before = count_handshake_failures(&srv, case.log_prefix, "peer sent no certificates");
        let missing = run_curl(&curl, &certs, port, &[case.flag], "/inspect", None)?;
        assert_tls_rejected(&missing, case.allowed_exits, false, &missing_label)?;
        wait_handshake_failure(
            &srv,
            case.log_prefix,
            "peer sent no certificates",
            before,
            &missing_label,
        )?;

        let untrusted_label = format!("{} mTLS untrusted client cert", case.expected_protocol);
        let before = count_handshake_failures(
            &srv,
            case.log_prefix,
            "invalid peer certificate: UnknownIssuer",
        );
        let untrusted = run_curl(
            &curl,
            &certs,
            port,
            &[
                case.flag,
                "--cert",
                &untrusted_cert_arg,
                "--key",
                &untrusted_key_arg,
            ],
            "/inspect",
            None,
        )?;
        assert_tls_rejected(&untrusted, case.allowed_exits, false, &untrusted_label)?;
        wait_handshake_failure(
            &srv,
            case.log_prefix,
            "invalid peer certificate: UnknownIssuer",
            before,
            &untrusted_label,
        )?;

        let with_cert = run_curl(
            &curl,
            &certs,
            port,
            &[case.flag, "--cert", &cert_arg, "--key", &key_arg],
            "/inspect",
            None,
        )?;
        let j = parse_inspect_json(&with_cert, &format!("{} mTLS", case.expected_protocol))?;
        assert_eq!(j["protocol"], case.expected_protocol);
        assert_eq!(j["tls"]["certSerial"], "9b24");
        assert_eq!(j["tls"]["certOrganization"], "Rapira Interop Org");
        assert_eq!(j["tls"]["certFingerprint"], certs.client_fingerprint);
    }

    srv.stop();
    Ok(())
}
