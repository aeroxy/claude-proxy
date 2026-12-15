//! Claude Code's voice dictation as a local WebSocket:
//! `ws://127.0.0.1:7777/claude_code/speech_to_text/voice_stream`.
//!
//! The handshake is sent to the real endpoint with the Claude Code credential
//! and the headers the CLI sends, then the two connections are joined by
//! [`tunnel_websocket`]. Frames are never parsed: raw PCM goes up, JSON
//! transcripts come down. The credential is the only one the endpoint takes, an
//! API key gets `account_session_invalid`.
//!
//! Origin mode only. Over MITM the real CLI opens this socket itself, with its
//! own credential.

use std::future::Future;

use hyper::header::{
    HeaderValue, ACCEPT, AUTHORIZATION, CONNECTION, SEC_WEBSOCKET_EXTENSIONS, SEC_WEBSOCKET_KEY,
    SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION, UPGRADE, USER_AGENT,
};
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use tracing::info;

use super::{creds, disguise, error_response, UPSTREAM_BASE};
use crate::config::ClaudeOAuthConfig;
use crate::oauth_util::token_failure;
use crate::proxy::{is_websocket_upgrade, tunnel_websocket, ProxyBody, WsClients};

const PATH: &str = "/claude_code/speech_to_text/voice_stream";
const UPSTREAM_PATH: &str = "/api/ws/speech_to_text/voice_stream";

/// The query the CLI sends. The endpoint refuses a socket without the audio
/// format, and sends no partial transcripts without the rest.
const DEFAULT_QUERY: &[(&str, &str)] = &[
    ("encoding", "linear16"),
    ("sample_rate", "16000"),
    ("channels", "1"),
    ("endpointing_ms", "300"),
    ("utterance_end_ms", "1000"),
    ("language", "en"),
    ("use_conversation_engine", "true"),
];

/// Words the transcription favors, sent by the CLI on every socket. It also adds
/// the project folder and the branch name, which we can't know for our client.
const KEYTERMS: &str = "MCP,symlink,grep,regex,localhost,codebase,TypeScript,JSON,OAuth,webhook,\
                        gRPC,dotfiles,subagent,worktree";
const VSCODE_KEYTERMS: &str = "VS Code,IDE,webview,IntelliSense";

pub fn is_voice_path(path: &str) -> bool {
    path.split('?').next() == Some(PATH)
}

/// The real endpoint, with [`DEFAULT_QUERY`] for what the client's query leaves
/// out.
fn upstream_url(client_query: Option<&str>) -> String {
    let client: Vec<&str> = client_query
        .unwrap_or_default()
        .split('&')
        .filter(|pair| !pair.is_empty())
        .collect();
    let sent = |name: &str| client.iter().any(|p| p.split('=').next() == Some(name));
    let query: Vec<String> = DEFAULT_QUERY
        .iter()
        .filter(|(name, _)| !sent(name))
        .map(|(name, value)| format!("{name}={value}"))
        .chain(client.iter().map(|pair| pair.to_string()))
        .collect();
    format!("{UPSTREAM_BASE}{UPSTREAM_PATH}?{}", query.join("&"))
}

/// `anthropic-client-platform`. Only the VS Code value is from a capture; the
/// others are the CLI's own strings for a terminal and an SDK run.
fn client_platform(entrypoint: &str) -> &'static str {
    match entrypoint {
        "cli" => "claude_code_cli",
        "claude-vscode" => "claude_code_vscode",
        _ => "claude_code_sdk",
    }
}

/// The handshake headers, all but `authorization`. An allowlist, as for
/// `/v1/messages`: the WebSocket ones and `x-config-keyterms` are the client's,
/// the rest are the CLI's. Dropping `origin` is required, not cosmetic: the
/// endpoint refuses a web page's with `ws_origin_not_allowed`.
fn handshake_headers(client: &HeaderMap, cfg: &ClaudeOAuthConfig) -> anyhow::Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for name in [
        CONNECTION,
        UPGRADE,
        SEC_WEBSOCKET_VERSION,
        SEC_WEBSOCKET_EXTENSIONS,
        SEC_WEBSOCKET_KEY,
        SEC_WEBSOCKET_PROTOCOL,
    ] {
        for value in client.get_all(&name) {
            headers.append(name.clone(), value.clone());
        }
    }
    headers.insert(USER_AGENT, disguise::user_agent(cfg).try_into()?);
    headers.insert(
        "anthropic-client-platform",
        HeaderValue::from_static(client_platform(&cfg.entrypoint)),
    );
    headers.insert("x-app", HeaderValue::from_static("cli"));
    let keyterms = match client.get("x-config-keyterms") {
        Some(terms) => terms.clone(),
        None if cfg.entrypoint == "claude-vscode" => {
            format!("{VSCODE_KEYTERMS},{KEYTERMS}").try_into()?
        }
        None => HeaderValue::from_static(KEYTERMS),
    };
    headers.insert("x-config-keyterms", keyterms);
    headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
    Ok(headers)
}

/// Serve a request for [`PATH`]. `cfg` is `None` without a `[claude_oauth]`
/// table.
pub async fn handle(
    mut req: Request<()>,
    ws_clients: &WsClients,
    cfg: Option<&ClaudeOAuthConfig>,
) -> Response<ProxyBody> {
    let Some(cfg) = cfg else {
        return error_response(
            StatusCode::NOT_FOUND,
            "Voice streaming needs a `[claude_oauth]` table in config.toml",
            "not_found_error",
        );
    };
    if req.method() != Method::GET || !is_websocket_upgrade(req.headers()) {
        let mut resp = error_response(
            StatusCode::UPGRADE_REQUIRED,
            "This is a WebSocket endpoint: open it with a WebSocket client",
            "invalid_request_error",
        );
        let headers = resp.headers_mut();
        headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(CONNECTION, HeaderValue::from_static("upgrade"));
        return resp;
    }
    let token = match creds::ensure_fresh(cfg.write_back, None).await {
        Ok(token) => token,
        Err(e) => return no_credential(e),
    };
    let url = upstream_url(req.uri().query());
    match handshake_headers(req.headers(), cfg) {
        Ok(headers) => *req.headers_mut() = headers,
        Err(e) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Can't build the handshake from `[claude_oauth]`: {e}"),
                "api_error",
            )
        }
    }
    connect(&mut req, &url, ws_clients, token, |rejected| async move {
        creds::ensure_fresh(cfg.write_back, Some(&rejected)).await
    })
    .await
}

/// Open the tunnel with `token`. A bad token is a plain `401` before the
/// upgrade, so as on `/v1/messages` it's refreshed and tried once more.
async fn connect<F>(
    req: &mut Request<()>,
    url: &str,
    ws_clients: &WsClients,
    token: String,
    refresh: impl FnOnce(String) -> F,
) -> Response<ProxyBody>
where
    F: Future<Output = anyhow::Result<String>>,
{
    if let Err(e) = set_bearer(req, &token) {
        return no_credential(e);
    }
    let resp = tunnel_websocket(req, url, ws_clients).await;
    if resp.status() != StatusCode::UNAUTHORIZED {
        return resp;
    }
    info!("claude-oauth: voice handshake got a 401; refreshing the token and retrying once");
    match refresh(token)
        .await
        .and_then(|fresh| set_bearer(req, &fresh))
    {
        Ok(()) => tunnel_websocket(req, url, ws_clients).await,
        Err(e) => no_credential(e),
    }
}

fn no_credential(e: anyhow::Error) -> Response<ProxyBody> {
    let (status, kind) = token_failure(&e);
    error_response(status, &format!("Claude credential unavailable: {e}"), kind)
}

fn set_bearer(req: &mut Request<()>, token: &str) -> anyhow::Result<()> {
    let value = HeaderValue::try_from(format!("Bearer {token}"))?;
    req.headers_mut().insert(AUTHORIZATION, value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn only_the_exact_path_is_ours() {
        assert!(is_voice_path(PATH));
        assert!(is_voice_path(&format!("{PATH}?language=zh")));
        assert!(!is_voice_path(&format!("{PATH}/x")));
        assert!(!is_voice_path(UPSTREAM_PATH));
    }

    #[test]
    fn the_query_is_the_clis_unless_the_client_says_otherwise() {
        let real = "https://api.anthropic.com/api/ws/speech_to_text/voice_stream?encoding=linear16\
                    &sample_rate=16000&channels=1&endpointing_ms=300&utterance_end_ms=1000\
                    &language=en&use_conversation_engine=true";
        assert_eq!(upstream_url(None), real);
        assert_eq!(upstream_url(Some("")), real);
        // The CLI's own full query goes out as it came.
        assert_eq!(upstream_url(real.split('?').nth(1)), real);

        let url = upstream_url(Some("language=zh&new=1"));
        assert!(
            url.ends_with("&use_conversation_engine=true&language=zh&new=1"),
            "{url}"
        );
        assert_eq!(url.matches("language=").count(), 1);
    }

    fn browser() -> HeaderMap {
        [
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-extensions", "permessage-deflate"),
            ("sec-websocket-key", "a2V5"),
            ("host", "localhost:7777"),
            ("origin", "http://localhost:3000"),
            ("cookie", "a=b"),
            ("authorization", "Bearer theirs"),
            ("user-agent", "Mozilla/5.0"),
        ]
        .into_iter()
        .map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap()))
        .collect()
    }

    #[test]
    fn the_handshake_is_the_captured_one() {
        let cfg = ClaudeOAuthConfig {
            entrypoint: "claude-vscode".into(),
            cli_version: "2.1.347".into(),
            agent_sdk_version: "0.3.347".into(),
            ..Default::default()
        };
        let headers = handshake_headers(&browser(), &cfg).unwrap();
        // Claude Code 2.1.347 in VS Code, minus its project and branch keyterms.
        let captured = [
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-extensions", "permessage-deflate"),
            ("sec-websocket-key", "a2V5"),
            (
                "user-agent",
                "claude-cli/2.1.347 (external, claude-vscode, agent-sdk/0.3.347)",
            ),
            ("anthropic-client-platform", "claude_code_vscode"),
            ("x-app", "cli"),
            (
                "x-config-keyterms",
                "VS Code,IDE,webview,IntelliSense,MCP,symlink,grep,regex,localhost,codebase,\
                 TypeScript,JSON,OAuth,webhook,gRPC,dotfiles,subagent,worktree",
            ),
            ("accept", "*/*"),
        ];
        for (name, value) in captured {
            assert_eq!(headers[name], value, "{name}");
        }
        assert_eq!(headers.len(), captured.len(), "{headers:?}");
    }

    #[test]
    fn a_terminal_handshake_and_the_clients_own_keyterms() {
        let cfg = ClaudeOAuthConfig::default();
        let headers = handshake_headers(&browser(), &cfg).unwrap();
        assert_eq!(headers["anthropic-client-platform"], "claude_code_cli");
        assert_eq!(headers["x-config-keyterms"], KEYTERMS);

        let mut client = browser();
        client.insert("x-config-keyterms", HeaderValue::from_static("Kubernetes"));
        let headers = handshake_headers(&client, &cfg).unwrap();
        assert_eq!(headers["x-config-keyterms"], "Kubernetes");
    }

    #[tokio::test]
    async fn anything_but_a_configured_handshake_is_refused() {
        let ws = WsClients::for_tests();
        let cfg = ClaudeOAuthConfig::default();
        let handshake = |method: Method| {
            let mut req = Request::new(());
            *req.method_mut() = method;
            *req.headers_mut() = browser();
            req
        };

        let resp = handle(handshake(Method::GET), &ws, None).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        for req in [Request::new(()), handshake(Method::POST)] {
            let resp = handle(req, &ws, Some(&cfg)).await;
            assert_eq!(resp.status(), StatusCode::UPGRADE_REQUIRED);
            assert_eq!(resp.headers()[UPGRADE], "websocket");
            assert_eq!(resp.headers()[CONNECTION], "upgrade");
        }
    }

    /// Runs [`connect`] with the token `old` against an upstream that refuses it
    /// and takes any other. Returns the reply's status and the tokens it was sent.
    async fn connect_with_old_token<F>(
        refresh: impl FnOnce(String) -> F,
    ) -> (StatusCode, Vec<String>)
    where
        F: Future<Output = anyhow::Result<String>>,
    {
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/ws", upstream.local_addr().unwrap());
        let (tokens, mut sent) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = upstream.accept().await {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                }
                let request = String::from_utf8(request).unwrap();
                let token = request.split("Bearer ").nth(1).unwrap();
                let token = token.split("\r\n").next().unwrap().to_string();
                let reply = match token.as_str() {
                    "old" => "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                    _ => "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
                };
                tokens.send(token).unwrap();
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let mut req = Request::new(());
        *req.headers_mut() = handshake_headers(&browser(), &ClaudeOAuthConfig::default()).unwrap();
        let resp = connect(
            &mut req,
            &url,
            &WsClients::for_tests(),
            "old".into(),
            refresh,
        )
        .await;
        let mut seen = Vec::new();
        while let Ok(token) = sent.try_recv() {
            seen.push(token);
        }
        (resp.status(), seen)
    }

    #[tokio::test]
    async fn a_refused_token_is_refreshed_and_retried_once() {
        let (status, seen) = connect_with_old_token(|rejected| async move {
            assert_eq!(rejected, "old");
            Ok("new".to_string())
        })
        .await;
        assert_eq!(status, StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(seen, ["old", "new"]);

        // Still refused after the refresh: no third try.
        let (status, seen) = connect_with_old_token(|_| async { Ok("old".to_string()) }).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(seen, ["old", "old"]);

        let (status, seen) = connect_with_old_token(|_| async { anyhow::bail!("revoked") }).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(seen, ["old"]);
    }
}
