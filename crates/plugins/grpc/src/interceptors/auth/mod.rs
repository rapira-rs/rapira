//! The auth interceptor of the grpc plugin. A call needs one authorization value with a configured bearer token. The Health Check and Watch methods need none.

mod config;

pub(crate) use config::{Section, Settings, resolve};

use anyhow::{Context, bail};
use connectrpc::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use connectrpc::http::{HeaderMap, HeaderValue};
use connectrpc::{ConnectError, Interceptor, RequestHead};
use sha2::{Digest, Sha256};
use subtle::{Choice, ConstantTimeEq};

/// The gRPC health check methods. Kubernetes gRPC probes cannot send metadata, so they need no token.
const HEALTH_CHECK: &str = "/grpc.health.v1.Health/Check";
const HEALTH_WATCH: &str = "/grpc.health.v1.Health/Watch";

/// Accepts a call that carries one of the configured bearer tokens.
pub(crate) struct Auth {
    digests: Vec<[u8; 32]>,
}

impl Auth {
    pub(crate) fn load(settings: &Settings) -> anyhow::Result<Auth> {
        let path = settings.tokens_file.display();
        let text = rapira_bundle::read_to_string(&settings.tokens_file)
            .with_context(|| format!("reading grpc.auth.tokens_file `{path}`"))?;
        let digests = parse(&text)
            .with_context(|| format!("grpc.auth.tokens_file `{path}`"))?
            .into_iter()
            .map(|token| token_digest(token.as_bytes()))
            .collect();
        Ok(Auth { digests })
    }

    /// True for exactly one `authorization` value `Bearer <token>` with a configured token.
    fn accepts(&self, headers: &HeaderMap) -> bool {
        let mut values = headers.get_all(AUTHORIZATION).iter();
        let (Some(value), None) = (values.next(), values.next()) else {
            return false;
        };
        let Some(token) = bearer_token(value.as_bytes()) else {
            return false;
        };
        let got = token_digest(token);
        let matched = self
            .digests
            .iter()
            .fold(Choice::from(0u8), |acc, digest| acc | digest.ct_eq(&got));
        bool::from(matched)
    }
}

#[connectrpc::async_trait]
impl Interceptor for Auth {
    async fn intercept_head(&self, head: &mut RequestHead<'_>) -> Result<(), ConnectError> {
        if matches!(head.path(), HEALTH_CHECK | HEALTH_WATCH) || self.accepts(head.headers()) {
            return Ok(());
        }
        // A 401 must carry a challenge. See https://www.rfc-editor.org/rfc/rfc9110#section-15.5.2
        let mut challenge = HeaderMap::new();
        challenge.insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        Err(
            ConnectError::unauthenticated("missing or invalid bearer token")
                .with_headers(challenge),
        )
    }
}

/// Returns the text after `Bearer 1*SP`. `parse` checks the b64token grammar of the configured tokens, so a value with other characters matches none. https://www.rfc-editor.org/rfc/rfc6750#section-2.1
fn bearer_token(value: &[u8]) -> Option<&[u8]> {
    let (scheme, rest) = value.split_at_checked(6)?;
    if !scheme.eq_ignore_ascii_case(b"Bearer") {
        return None;
    }
    let spaces = rest.iter().take_while(|&&b| b == b' ').count();
    (spaces > 0 && spaces < rest.len()).then_some(&rest[spaces..])
}

/// `1*( ALPHA / DIGIT / "-" / "." / "_" / "~" / "+" / "/" ) *"="`. https://www.rfc-editor.org/rfc/rfc6750#section-2.1
fn is_b64token(token: &str) -> bool {
    let body = token.trim_end_matches('=');
    !body.is_empty()
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
}

/// Hashes a token to a fixed-size digest so comparison reveals neither length nor position.
fn token_digest(token: &[u8]) -> [u8; 32] {
    Sha256::digest(token).into()
}

/// Reads one token per line and skips blank lines and `#` lines. An error names the line, never its text.
fn parse(text: &str) -> anyhow::Result<Vec<&str>> {
    let mut tokens = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !is_b64token(line) {
            bail!("line {} is not a valid bearer token", i + 1);
        }
        tokens.push(line);
    }
    if tokens.is_empty() {
        bail!("the file has no token");
    }
    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values: the `b64token` grammar of RFC 6750 §2.1, and the tokens file format (one token per line, trimmed, blank lines and `#` lines skipped, at least one token).
    #[test]
    fn tokens_file_parses() {
        struct Case {
            name: &'static str,
            text: &'static str,
            expected: Result<&'static [&'static str], &'static str>,
        }
        let cases = [
            Case {
                name: "one token",
                text: "alpha-token\n",
                expected: Ok(&["alpha-token"]),
            },
            Case {
                name: "comments and blank lines",
                text: "# ci\n\nalpha\n  # rotated 2026-09\nbeta\n",
                expected: Ok(&["alpha", "beta"]),
            },
            Case {
                name: "surrounding whitespace",
                text: "  alpha \t\n",
                expected: Ok(&["alpha"]),
            },
            Case {
                name: "every b64token character and padding",
                text: "aZ09-._~+/==\n",
                expected: Ok(&["aZ09-._~+/=="]),
            },
            Case {
                name: "crlf line endings",
                text: "alpha\r\nbeta\r\n",
                expected: Ok(&["alpha", "beta"]),
            },
            Case {
                name: "no final newline",
                text: "alpha",
                expected: Ok(&["alpha"]),
            },
            Case {
                name: "space inside a token",
                text: "alpha\nnot a token\n",
                expected: Err("line 2 is not a valid bearer token"),
            },
            Case {
                name: "padding before other characters",
                text: "ab=c\n",
                expected: Err("line 1 is not a valid bearer token"),
            },
            Case {
                name: "padding only",
                text: "==\n",
                expected: Err("line 1 is not a valid bearer token"),
            },
            Case {
                name: "utf-8 bom",
                text: "\u{feff}alpha\n",
                expected: Err("line 1 is not a valid bearer token"),
            },
            Case {
                name: "comments only",
                text: "# nothing yet\n\n",
                expected: Err("the file has no token"),
            },
            Case {
                name: "empty file",
                text: "",
                expected: Err("the file has no token"),
            },
        ];
        for case in cases {
            let got = parse(case.text);
            match (got, case.expected) {
                (Ok(tokens), Ok(want)) => assert_eq!(tokens, want, "{}", case.name),
                (Err(e), Err(want)) => assert_eq!(e.to_string(), want, "{}", case.name),
                (got, want) => panic!("{}: got {got:?}, want {want:?}", case.name),
            }
        }
    }

    /// Expected values: RFC 6750 §2.1 (`credentials = "Bearer" 1*SP b64token`) and RFC 9110 §11.1, which makes the scheme case-insensitive. The interceptor accepts exactly one `authorization` value.
    #[test]
    fn authorization_is_checked() {
        struct Case {
            name: &'static str,
            values: &'static [&'static [u8]],
            accepted: bool,
        }
        let cases = [
            Case {
                name: "valid token",
                values: &[b"Bearer alpha"],
                accepted: true,
            },
            Case {
                name: "second token",
                values: &[b"Bearer beta=="],
                accepted: true,
            },
            Case {
                name: "lower-case scheme",
                values: &[b"bearer alpha"],
                accepted: true,
            },
            Case {
                name: "upper-case scheme",
                values: &[b"BEARER alpha"],
                accepted: true,
            },
            Case {
                name: "several spaces",
                values: &[b"Bearer   alpha"],
                accepted: true,
            },
            Case {
                name: "no header",
                values: &[],
                accepted: false,
            },
            Case {
                name: "wrong token",
                values: &[b"Bearer gamma"],
                accepted: false,
            },
            Case {
                name: "prefix of a token",
                values: &[b"Bearer alph"],
                accepted: false,
            },
            Case {
                name: "token with a suffix",
                values: &[b"Bearer alphaa"],
                accepted: false,
            },
            Case {
                name: "other scheme",
                values: &[b"Basic alpha"],
                accepted: false,
            },
            Case {
                name: "scheme only",
                values: &[b"Bearer"],
                accepted: false,
            },
            Case {
                name: "scheme and a space",
                values: &[b"Bearer "],
                accepted: false,
            },
            Case {
                name: "no space",
                values: &[b"Beareralpha"],
                accepted: false,
            },
            Case {
                name: "tab after the scheme",
                values: &[b"Bearer\talpha"],
                accepted: false,
            },
            Case {
                name: "trailing space",
                values: &[b"Bearer alpha "],
                accepted: false,
            },
            Case {
                name: "token only",
                values: &[b"alpha"],
                accepted: false,
            },
            Case {
                name: "non-ascii value",
                values: &[b"Bearer alph\xe9"],
                accepted: false,
            },
            Case {
                name: "two values",
                values: &[b"Bearer alpha", b"Bearer alpha"],
                accepted: false,
            },
        ];
        let auth = Auth {
            digests: vec![token_digest(b"alpha"), token_digest(b"beta==")],
        };
        for case in cases {
            let mut headers = HeaderMap::new();
            for value in case.values {
                headers.append(
                    AUTHORIZATION,
                    HeaderValue::from_bytes(value).expect("a header value"),
                );
            }
            assert_eq!(auth.accepts(&headers), case.accepted, "{}", case.name);
        }
    }

    #[test]
    fn bearer_token_rejects_empty_token_after_spaces() {
        assert_eq!(bearer_token(b"Bearer "), None);
        assert_eq!(bearer_token(b"Bearer   "), None);
        assert_eq!(bearer_token(b"Bearer a"), Some(&b"a"[..]));
    }

    #[test]
    fn health_bypass_matches_only_check_and_watch() {
        use std::pin::Pin;
        use std::task::{Context, Poll, Waker};

        struct Case {
            name: &'static str,
            path: &'static str,
            want_ok: bool,
        }
        let cases = [
            Case {
                name: "Health Check skips auth",
                path: "/grpc.health.v1.Health/Check",
                want_ok: true,
            },
            Case {
                name: "Health Watch skips auth",
                path: "/grpc.health.v1.Health/Watch",
                want_ok: true,
            },
            Case {
                name: "Health List requires auth",
                path: "/grpc.health.v1.Health/List",
                want_ok: false,
            },
            Case {
                name: "unknown Health method requires auth",
                path: "/grpc.health.v1.Health/Unknown",
                want_ok: false,
            },
            Case {
                name: "Health Check suffix requires auth",
                path: "/grpc.health.v1.Health/CheckExtra",
                want_ok: false,
            },
        ];

        let auth = Auth {
            digests: vec![token_digest(b"alpha")],
        };
        let headers = HeaderMap::new();
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        for case in cases {
            let mut ext = connectrpc::http::Extensions::new();
            let mut head = RequestHead::new(case.path, &headers, &mut ext);
            let mut fut = auth.intercept_head(&mut head);
            let Poll::Ready(res) = Pin::new(&mut fut).poll(&mut cx) else {
                panic!("{}: intercept_head must resolve immediately", case.name);
            };
            assert_eq!(res.is_ok(), case.want_ok, "{}", case.name);
        }
    }
}
