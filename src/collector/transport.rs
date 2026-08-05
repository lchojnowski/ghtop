//! Per-account network transport.
//!
//! GitHub traffic keeps flowing through the `gh` CLI (it owns auth and can
//! surface an ETag via `gh api -i`). Forgejo has no ETag-capable CLI, so
//! those accounts speak HTTPS directly via `ureq`. Both paths share the
//! same `CondResult` vocabulary, so the ETag / quota accounting in
//! `collector::gh` works identically for either provider.

use std::process::Command;
use std::time::Duration;

/// Outcome of a conditional (ETag) GET.
#[derive(Debug)]
pub enum CondResult {
    /// 2xx — fresh body and (usually) a new ETag to remember.
    Modified { body: Vec<u8>, etag: Option<String> },
    /// 304 — resource unchanged. Costs **no** quota; reuse cached data.
    NotModified,
    /// 403/429 — rate-limited / secondary limit. Not an auth failure.
    RateLimited,
    /// Anything else (auth error, 404, network, malformed). Non-fatal.
    Err,
}

/// How one account's API traffic is carried.
pub enum Transport {
    /// GitHub via the `gh` CLI. `token` (when set) is injected as `GH_TOKEN`
    /// on every invocation; a non-`github.com` hostname also sets `GH_HOST`.
    Gh { hostname: String, token: Option<String> },
    /// Forgejo over plain HTTPS. `base_url` has no trailing slash and no
    /// `/api/v1` suffix — that prefix is added per request.
    Forgejo {
        base_url: String,
        token: String,
        agent: ureq::Agent,
    },
}

impl Transport {
    /// Forgejo transport with a fresh agent: 15 s global timeout, and
    /// `http_status_as_error` off so we can inspect 304/403 ourselves.
    pub fn forgejo(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .http_status_as_error(false)
            .build()
            .new_agent();
        Transport::Forgejo {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            token: token.into(),
            agent,
        }
    }

    /// Conditional GET against the account's REST API.
    ///
    /// Passing the last-seen ETag as `If-None-Match` lets the server answer
    /// `304 Not Modified` when nothing changed — and a 304 does **not**
    /// count against the GitHub REST quota, which is the whole point.
    pub fn api_conditional(&self, path: &str, etag: Option<&str>) -> CondResult {
        match self {
            Transport::Gh { hostname, token } => {
                gh_api_conditional(hostname, token.as_deref(), path, etag)
            }
            Transport::Forgejo { .. } => {
                let Some(mut resp) = self.forgejo_get(path, etag) else {
                    return CondResult::Err;
                };
                let status = resp.status().as_u16();
                match status {
                    304 => return CondResult::NotModified,
                    // Forgejo answers 403 both for quota exhaustion and for
                    // plain auth/permission errors — only the rate-limit
                    // header marks the former.
                    403 | 429 => {
                        let limited = resp
                            .headers()
                            .get("x-ratelimit-remaining")
                            .and_then(|v| v.to_str().ok())
                            .map(|v| v.trim() == "0")
                            .unwrap_or(false);
                        return if limited {
                            CondResult::RateLimited
                        } else {
                            CondResult::Err
                        };
                    }
                    s if !(200..300).contains(&s) => return CondResult::Err,
                    _ => {}
                }
                let etag = resp
                    .headers()
                    .get("etag")
                    .and_then(|v| v.to_str().ok())
                    .map(|v| v.trim().to_string())
                    .filter(|s| !s.is_empty());
                match resp.body_mut().read_to_string() {
                    Ok(body) => CondResult::Modified {
                        body: body.into_bytes(),
                        etag,
                    },
                    Err(_) => CondResult::Err,
                }
            }
        }
    }

    /// Plain GET returning the parsed JSON body, `None` on any failure
    /// (non-2xx, network error, malformed JSON).
    pub fn api(&self, path: &str) -> Option<serde_json::Value> {
        match self {
            Transport::Gh { hostname, token } => {
                let bytes = gh_cmd(hostname, token.as_deref(), &["api", path])?;
                serde_json::from_slice(&bytes).ok()
            }
            Transport::Forgejo { .. } => {
                let mut resp = self.forgejo_get(path, None)?;
                if !resp.status().is_success() {
                    return None;
                }
                let body = resp.body_mut().read_to_string().ok()?;
                serde_json::from_str(&body).ok()
            }
        }
    }

    /// True iff the account's credentials currently authenticate.
    pub fn auth_status(&self) -> bool {
        match self {
            Transport::Gh { hostname, token } => {
                let mut args = vec!["auth", "status"];
                if hostname != "github.com" {
                    args.push("--hostname");
                    args.push(hostname);
                }
                gh_cmd(hostname, token.as_deref(), &args).is_some()
            }
            // Any authenticated endpoint works; /user is the lightest.
            Transport::Forgejo { .. } => self
                .forgejo_get("/user", None)
                .map(|r| r.status().as_u16() == 200)
                .unwrap_or(false),
        }
    }

    /// `GET {base_url}/api/v1{path}` with the token header (and
    /// `If-None-Match` when given). `None` on any transport-level error.
    fn forgejo_get(
        &self,
        path: &str,
        etag: Option<&str>,
    ) -> Option<ureq::http::Response<ureq::Body>> {
        let Transport::Forgejo {
            base_url,
            token,
            agent,
        } = self
        else {
            return None;
        };
        let url = format!("{}/api/v1{}", base_url, path);
        let mut req = agent
            .get(&url)
            .header("Authorization", format!("token {}", token));
        if let Some(tag) = etag {
            req = req.header("If-None-Match", tag);
        }
        req.call().ok()
    }
}

// --- gh CLI helpers -----------------------------------------------------------

/// Build a `gh` command for one account: injects `GH_TOKEN` (multi-account
/// support) and `GH_HOST` (non-github.com hosts) into the child environment.
fn gh_command(hostname: &str, token: Option<&str>) -> Command {
    let mut cmd = Command::new("gh");
    if let Some(tok) = token {
        cmd.env("GH_TOKEN", tok);
    }
    if hostname != "github.com" {
        cmd.env("GH_HOST", hostname);
    }
    cmd
}

/// Run `gh` with the given args. Returns stdout bytes on success, `None`
/// on any failure (non-zero exit, gh not installed, etc.). Stderr is
/// discarded to keep the TUI clean.
fn gh_cmd(hostname: &str, token: Option<&str>, args: &[&str]) -> Option<Vec<u8>> {
    let out = gh_command(hostname, token).args(args).output().ok()?;
    if out.status.success() {
        Some(out.stdout)
    } else {
        None
    }
}

/// Conditional GET against the GitHub REST API via `gh api -i`.
///
/// `gh` exits non-zero on a 304/403 but still emits the status line +
/// headers (and any body) with `-i`; depending on the `gh` version that
/// payload lands on stdout or stderr, so we parse whichever stream carries
/// the `HTTP/…` status line.
fn gh_api_conditional(
    hostname: &str,
    token: Option<&str>,
    path: &str,
    etag: Option<&str>,
) -> CondResult {
    let inm;
    let mut args: Vec<&str> = vec!["api", "-i", path];
    if let Some(tag) = etag {
        inm = format!("If-None-Match: {}", tag);
        args.push("-H");
        args.push(&inm);
    }
    let out = match gh_command(hostname, token).args(&args).output() {
        Ok(o) => o,
        Err(_) => return CondResult::Err,
    };
    if contains_http_status(&out.stdout) {
        parse_http_response(&out.stdout)
    } else if contains_http_status(&out.stderr) {
        parse_http_response(&out.stderr)
    } else {
        CondResult::Err
    }
}

/// True if `bytes` contains an HTTP status line (`HTTP/…`).
fn contains_http_status(bytes: &[u8]) -> bool {
    String::from_utf8_lossy(bytes)
        .lines()
        .any(|l| l.starts_with("HTTP/"))
}

/// Parse a `gh api -i` payload (status line + headers + optional body) into a
/// `CondResult`. The body is split off the raw bytes (not the lossy string)
/// so non-ASCII JSON round-trips intact.
fn parse_http_response(bytes: &[u8]) -> CondResult {
    let text = String::from_utf8_lossy(bytes);
    let status = text
        .lines()
        .find(|l| l.starts_with("HTTP/"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok());
    let status = match status {
        Some(s) => s,
        None => return CondResult::Err,
    };
    match status {
        304 => return CondResult::NotModified,
        403 | 429 => return CondResult::RateLimited,
        s if !(200..300).contains(&s) => return CondResult::Err,
        _ => {}
    }
    let etag = text
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("etag:"))
        .and_then(|l| l.split_once(':'))
        .map(|(_, v)| v.trim().to_string())
        .filter(|s| !s.is_empty());
    CondResult::Modified {
        body: split_body(bytes),
        etag,
    }
}

/// Return the bytes after the first blank line (the HTTP header/body
/// separator). Handles both CRLF and LF line endings.
fn split_body(bytes: &[u8]) -> Vec<u8> {
    if let Some(pos) = find_subslice(bytes, b"\r\n\r\n") {
        bytes[pos + 4..].to_vec()
    } else if let Some(pos) = find_subslice(bytes, b"\n\n") {
        bytes[pos + 2..].to_vec()
    } else {
        Vec::new()
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn parse_http_response_200_extracts_etag_and_body() {
        let raw = b"HTTP/2.0 200 OK\r\nETag: W/\"abc123\"\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}";
        match parse_http_response(raw) {
            CondResult::Modified { body, etag } => {
                assert_eq!(etag.as_deref(), Some("W/\"abc123\""));
                assert_eq!(body, b"{\"ok\":true}");
            }
            _ => panic!("expected Modified"),
        }
    }

    #[test]
    fn parse_http_response_304_is_not_modified() {
        let raw = b"HTTP/2.0 304 Not Modified\r\nETag: W/\"abc123\"\r\n\r\n";
        assert!(matches!(parse_http_response(raw), CondResult::NotModified));
    }

    #[test]
    fn parse_http_response_403_is_rate_limited() {
        let raw = b"HTTP/2.0 403 Forbidden\r\nX-RateLimit-Remaining: 0\r\n\r\n";
        assert!(matches!(parse_http_response(raw), CondResult::RateLimited));
    }

    #[test]
    fn parse_http_response_handles_lf_only_and_garbage() {
        // Bare LF separators (some environments) still split header/body.
        let raw = b"HTTP/1.1 200 OK\nETag: \"xyz\"\n\n[]";
        match parse_http_response(raw) {
            CondResult::Modified { body, etag } => {
                assert_eq!(etag.as_deref(), Some("\"xyz\""));
                assert_eq!(body, b"[]");
            }
            _ => panic!("expected Modified"),
        }
        // No status line at all → Err, never a false Modified.
        assert!(matches!(parse_http_response(b"junk"), CondResult::Err));
    }

    #[test]
    fn split_body_handles_crlf_and_lf() {
        assert_eq!(split_body(b"h\r\n\r\nbody"), b"body");
        assert_eq!(split_body(b"h\n\nbody"), b"body");
        assert_eq!(split_body(b"no separator"), b"");
    }

    // --- Forgejo HTTP layer (hand-rolled one-shot test server) -----------

    /// Serve exactly one canned HTTP response on a loopback socket and
    /// report the received request head over the returned channel.
    fn serve_once(response: &'static str) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while find_subslice(&buf, b"\r\n\r\n").is_none() {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
        });
        (format!("http://{}", addr), rx)
    }

    fn json_response(status: &str, etag: Option<&str>, body: &str) -> &'static str {
        let etag_line = etag
            .map(|e| format!("ETag: {}\r\n", e))
            .unwrap_or_default();
        format!(
            "HTTP/1.1 {}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
            status,
            etag_line,
            body.len(),
            body
        )
        .leak()
    }

    #[test]
    fn forgejo_conditional_200_sends_auth_and_returns_etag_body() {
        let (base, rx) = serve_once(json_response(
            "200 OK",
            Some("W/\"tag1\""),
            "{\"workflow_runs\":[]}",
        ));
        let t = Transport::forgejo(base, "secret-token");
        match t.api_conditional("/repos/o/r/actions/runs", Some("W/\"old\"")) {
            CondResult::Modified { body, etag } => {
                assert_eq!(etag.as_deref(), Some("W/\"tag1\""));
                assert_eq!(body, b"{\"workflow_runs\":[]}");
            }
            _ => panic!("expected Modified"),
        }
        let req = rx.recv().unwrap();
        assert!(req.starts_with("GET /api/v1/repos/o/r/actions/runs HTTP/1.1"));
        assert!(req.contains("authorization: token secret-token"));
        assert!(req.contains("if-none-match: W/\"old\""));
    }

    #[test]
    fn forgejo_conditional_304_is_not_modified() {
        let (base, _rx) = serve_once(json_response("304 Not Modified", None, ""));
        let t = Transport::forgejo(base, "tok");
        assert!(matches!(
            t.api_conditional("/repos/o/r/actions/runs", Some("W/\"x\"")),
            CondResult::NotModified
        ));
    }

    #[test]
    fn forgejo_conditional_403_rate_limit_header_maps_to_rate_limited() {
        let response: &'static str =
            "HTTP/1.1 403 Forbidden\r\nX-RateLimit-Remaining: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (base, _rx) = serve_once(response);
        let t = Transport::forgejo(base, "tok");
        assert!(matches!(
            t.api_conditional("/repos/o/r/actions/runs", None),
            CondResult::RateLimited
        ));
    }

    #[test]
    fn forgejo_conditional_403_without_rate_limit_is_plain_error() {
        let (base, _rx) = serve_once(json_response("403 Forbidden", None, "{}"));
        let t = Transport::forgejo(base, "tok");
        assert!(matches!(
            t.api_conditional("/repos/o/r/actions/runs", None),
            CondResult::Err
        ));
    }

    #[test]
    fn forgejo_api_parses_json_and_auth_status_uses_user_endpoint() {
        let (base, rx) = serve_once(json_response("200 OK", None, "{\"login\":\"octo\"}"));
        let t = Transport::forgejo(base, "tok");
        let v = t.api("/user").expect("expected JSON body");
        assert_eq!(v["login"], "octo");
        let req = rx.recv().unwrap();
        assert!(req.starts_with("GET /api/v1/user HTTP/1.1"));

        let (base, _rx) = serve_once(json_response("200 OK", None, "{}"));
        let t = Transport::forgejo(base, "tok");
        assert!(t.auth_status());

        let (base, _rx) = serve_once(json_response("401 Unauthorized", None, "{}"));
        let t = Transport::forgejo(base, "tok");
        assert!(!t.auth_status());
    }
}
