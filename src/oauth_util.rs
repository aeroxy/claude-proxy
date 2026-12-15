//! Shared browser-OAuth helpers used by [`crate::reauth`] (the automatic
//! re-auth on `invalid_grant`) and [`crate::login`] (the `login` subcommands):
//! a minimal localhost callback server, percent-encoding, and opening a URL in
//! the default browser. Also [`token_failure`], how a failed refresh is reported
//! to the client.

use hyper::StatusCode;
use tracing::warn;

/// Whether a token endpoint's refusal says nothing about the credential, so the
/// same refresh may work later.
pub fn is_transient(status: StatusCode) -> bool {
    status.is_server_error() || matches!(status.as_u16(), 408 | 429)
}

/// The status and error type to answer a client with when there's no token for
/// its request. A `401` tells it to sign in again, so that's only for a
/// credential that is missing or was refused. When the token endpoint couldn't
/// be reached or had a problem of its own it's a `502`, which SDKs retry.
///
/// Reads what the `creds` modules leave in the error: the endpoint's status, or
/// the [`reqwest::Error`] of a call that got no answer.
pub fn token_failure(e: &anyhow::Error) -> (StatusCode, &'static str) {
    let transient = match e.downcast_ref::<StatusCode>() {
        Some(status) => is_transient(*status),
        None => e.is::<reqwest::Error>(),
    };
    if transient {
        (StatusCode::BAD_GATEWAY, "api_error")
    } else {
        (StatusCode::UNAUTHORIZED, "authentication_error")
    }
}

/// Accept a single connection on `listener`, parse the OAuth redirect, and
/// return the `code` query parameter. Responds to the browser with a small
/// success/error page. Works regardless of the callback path.
pub async fn accept_oauth_callback(listener: &tokio::net::TcpListener) -> anyhow::Result<String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    // Browsers open speculative pre-connections and fetch /favicon.ico when
    // navigating to a loopback URL, so the OAuth redirect may not arrive on the
    // first connection. Loop until we see a request carrying `code` or `error`,
    // ignoring everything else. The outer 5-minute timeout in `login.rs` bounds
    // the whole wait.
    loop {
        let (mut stream, _) = listener.accept().await?;

        // Read just the request line. `read_line` buffers until the newline so a
        // TCP-segmented request can't truncate it; the per-connection timeout
        // keeps a silent pre-connection (socket opened, no bytes sent) from
        // stalling the loop. Scope the reader to release its borrow on `stream`.
        let path = {
            let mut reader = tokio::io::BufReader::new(&mut stream);
            match tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut first_line = String::new();
                reader.read_line(&mut first_line).await?;
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                    line.clear();
                }
                Ok::<_, std::io::Error>(first_line)
            })
            .await
            {
                Ok(Ok(first_line)) => first_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string(),
                // Timed out or read error — treat as noise and wait for the next.
                _ => String::new(),
            }
        };

        if let Some(error) = extract_query_param(&path, "error") {
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n\
                 <html><body><h2>Authentication Failed</h2>\
                 <p>Error: {}</p>\
                 <p>You can close this window.</p></body></html>",
                error
            );
            // Best-effort failure page; we abort regardless, so surface the OAuth
            // error rather than a write error when the browser is already gone.
            let _ = stream.write_all(response.as_bytes()).await;
            anyhow::bail!("OAuth error: {}", error);
        }

        if let Some(code) = extract_query_param(&path, "code") {
            let response = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n\
                 <html><body><h2>Authentication Successful!</h2>\
                 <p>You can close this window and return to your terminal.</p></body></html>";
            // The code is already captured; the success page is best-effort, so
            // a browser that closed the socket must not abort a valid login.
            let _ = stream.write_all(response.as_bytes()).await;
            return Ok(code);
        }

        // Speculative pre-connect, favicon, or other noise — acknowledge briefly
        // (best-effort) and keep waiting for the real redirect.
        let _ = stream
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .await;
    }
}

/// Parse a pasted string from standard input in `--no-browser` mode.
/// Accepts:
/// - A raw authorization code (e.g. `4/0AdLI...` or similar alphanumeric, no whitespace/slashes)
/// - A full redirect URL (e.g. `http://localhost:51121/oauth-callback?code=4/0AdLI...&state=...`)
/// - A query string (e.g. `code=4/0AdLI...&state=...` or `?code=4/0AdLI...`)
///
/// Returns the extracted authorization code, or an error if the URL/input represents
/// an explicit OAuth error (e.g. containing `error=access_denied`).
pub fn parse_callback_code(input: &str) -> anyhow::Result<String> {
    let input = input.trim();
    if input.is_empty() {
        anyhow::bail!("Input is empty");
    }

    // `extract_query_param` only inspects the segment after a `?`. A bare query
    // string (`code=…&state=…`, no leading `?`) would otherwise be missed and
    // fall through to the raw-code branch, sending a malformed code upstream.
    // Prepend a `?` so the query parser sees it.
    let normalized = if !input.contains('?') && input.contains('=') {
        format!("?{}", input)
    } else {
        input.to_string()
    };

    // 1. Check for explicit OAuth error in input
    if let Some(error) = extract_query_param(&normalized, "error") {
        anyhow::bail!("OAuth authentication error: {}", error);
    }
    if input.contains("error=") {
        // Fallback check if extract_query_param missed it (e.g. no '?' / '&')
        anyhow::bail!("OAuth authentication failed (error param detected)");
    }

    // 2. Check for code as query parameter (full URL or query segment)
    if let Some(code) = extract_query_param(&normalized, "code") {
        let code = code.trim().to_string();
        if !code.is_empty() {
            return Ok(code);
        }
    }

    // 3. Fallback: treat the raw input as the authorization code.
    // Clean it up: some users might copy extra whitespace, but an authorization code
    // shouldn't contain spaces.
    let code = input.to_string();
    if code.contains(' ') || code.contains('\n') || code.contains('\r') {
        anyhow::bail!("Malformed input — code cannot contain whitespace");
    }
    Ok(code)
}

/// Open `url` in the default browser (macOS `open`).
pub fn open_browser(url: &str) {
    if let Err(e) = std::process::Command::new("open").arg(url).spawn() {
        warn!("Failed to open browser: {}", e);
    }
}

fn extract_query_param(path: &str, key: &str) -> Option<String> {
    let query = path.split('?').nth(1)?;
    query.split('&').find_map(|param| {
        let (k, v) = param.split_once('=')?;
        if k == key {
            Some(percent_decode(v))
        } else {
            None
        }
    })
}

pub fn percent_encode(input: &str) -> String {
    let mut encoded = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                encoded.push_str(&format!("%{:02X}", byte));
            }
        }
    }
    encoded
}

pub fn percent_decode(input: &str) -> String {
    // Decode at the byte level, then validate once. Percent-escapes encode UTF-8
    // bytes, so a multi-byte character spans several `%XX` pairs — collecting
    // decoded bytes (rather than pushing each as a `char`) keeps it intact. Hex
    // pairs are decoded straight from the byte stream, with no temporary
    // allocation per escape.
    let mut bytes: Vec<u8> = Vec::with_capacity(input.len());
    let mut iter = input.bytes();
    while let Some(b) = iter.next() {
        match b {
            b'%' => {
                let (h1, h2) = (iter.next(), iter.next());
                let decoded = match (h1, h2) {
                    (Some(d1), Some(d2)) => {
                        (d1 as char).to_digit(16).zip((d2 as char).to_digit(16))
                    }
                    _ => None,
                };
                match decoded {
                    Some((v1, v2)) => bytes.push((v1 << 4 | v2) as u8),
                    // Malformed escape — preserve the literal characters.
                    None => {
                        bytes.push(b'%');
                        bytes.extend(h1);
                        bytes.extend(h2);
                    }
                }
            }
            b'+' => bytes.push(b' '),
            // Any other source byte (incl. UTF-8 continuation bytes) passes through.
            other => bytes.push(other),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_callback_code_forms() {
        // Full redirect URL.
        assert_eq!(
            parse_callback_code("http://localhost:51121/oauth-callback?code=abc123&state=x")
                .unwrap(),
            "abc123"
        );
        // Query string with a leading `?`.
        assert_eq!(
            parse_callback_code("?code=abc123&state=x").unwrap(),
            "abc123"
        );
        // Bare query string, no `?` (the regression — must not be treated as raw code).
        assert_eq!(
            parse_callback_code("code=abc123&state=x").unwrap(),
            "abc123"
        );
        // Raw authorization code (no `=`, no `?`).
        assert_eq!(parse_callback_code("4/0AdLIabc-_").unwrap(), "4/0AdLIabc-_");
        // Percent-encoded code is decoded.
        assert_eq!(parse_callback_code("?code=ab%2Fcd").unwrap(), "ab/cd");
    }

    #[test]
    fn parse_callback_code_errors() {
        assert!(parse_callback_code("").is_err());
        assert!(parse_callback_code("   ").is_err());
        // Explicit OAuth error in the pasted URL/query.
        assert!(
            parse_callback_code("http://localhost:51121/oauth-callback?error=access_denied")
                .is_err()
        );
        assert!(parse_callback_code("error=access_denied").is_err());
        // Whitespace inside an otherwise-raw code is rejected.
        assert!(parse_callback_code("abc def").is_err());
    }
}
