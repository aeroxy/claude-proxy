use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body as HttpBody, Bytes, Frame, Incoming};
use hyper::http::uri::Authority;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::upgrade::Upgraded;
use hyper::{HeaderMap, Method, Request, Response};
use reqwest::Client;
use rustls::ServerConfig;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, error, info, warn};
// use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Unified response body for the proxy. Most responses are fully buffered
/// (`Full<Bytes>`), but the Gemini `:streamGenerateContent` path returns a true
/// SSE stream, so every handler returns this boxed body type.
pub type ProxyBody = BoxBody<Bytes, std::io::Error>;

/// Build a fully-buffered `ProxyBody` from raw bytes.
pub fn full_body(bytes: Bytes) -> ProxyBody {
    Full::new(bytes).map_err(|never| match never {}).boxed()
}

/// Re-box a `Response<Full<Bytes>>` (returned by the interceptor helpers) into a
/// `Response<ProxyBody>` so it can be returned from the unified handlers.
pub fn box_full(resp: Response<Full<Bytes>>) -> Response<ProxyBody> {
    resp.map(|b| b.map_err(|never| match never {}).boxed())
}

/// Disconnect-safe raw-byte passthrough: stream an upstream `reqwest::Response`
/// body into a [`ProxyBody`] unchanged. Mirrors the `biased`
/// `tokio::select!`-on-`tx.closed()` contract of [`crate::gemini`]'s `stream_sse`
/// so a client disconnect promptly tears down the upstream connection — but
/// forwards raw bytes rather than reframing lines, so upstream SSE framing stays
/// byte-exact. Shared by the surfaces that pipe a provider's stream through
/// untranslated ([`crate::openai`], [`crate::claude_oauth`]).
pub fn stream_passthrough(resp: reqwest::Response) -> ProxyBody {
    use tokio_stream::StreamExt;

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(16);

    tokio::spawn(async move {
        let mut upstream = Box::pin(resp.bytes_stream());
        loop {
            let chunk = tokio::select! {
                biased;
                _ = tx.closed() => return, // client gone — drop upstream + channel
                next = upstream.next() => next,
            };
            match chunk {
                Some(Ok(c)) => {
                    if tx.send(Ok(Frame::data(c))).await.is_err() {
                        return; // client gone
                    }
                }
                Some(Err(e)) => {
                    warn!("stream passthrough: upstream read error: {}", e);
                    // Surface as a broken body rather than a clean EOF.
                    let _ = tx.send(Err(std::io::Error::other(e))).await;
                    return;
                }
                None => break, // upstream finished
            }
        }
    });

    http_body_util::StreamBody::new(tokio_stream::wrappers::ReceiverStream::new(rx)).boxed()
}

/// Snapshot a response's headers for replay to dedup waiters, dropping the
/// hop-by-hop and per-client ones.
fn filter_response_headers(headers: &HeaderMap) -> HeaderMap {
    let mut filtered = HeaderMap::new();
    for (k, v) in headers.iter() {
        if !STRIPPED_RESPONSE_HEADERS.contains(&k.as_str().to_lowercase().as_str()) {
            filtered.insert(k.clone(), v.clone());
        }
    }
    filtered
}

/// Resolve a routed request's dedup promise with the response we're about to
/// return, so byte-identical concurrent duplicates are served from it instead of
/// each driving its own upstream generation.
///
/// The routed Gemini/Anthropic surfaces stream, so — unlike the buffered
/// upstream-forward path — there are usually no complete bytes to hand a waiter
/// at the time the response is built. Buffered responses (error envelopes,
/// non-stream `/v1/messages`, `count_tokens`) are collected here; streams go
/// through [`RecordingBody`], which resolves the promise at EOF.
///
/// Non-2xx resolves `None`, matching the upstream-forward path: failures are
/// never replayed, waiters retry on their own.
async fn record_for_dedup(
    resp: Response<ProxyBody>,
    guard: RequestPrimaryGuard,
) -> Response<ProxyBody> {
    let status = resp.status();
    if !status.is_success() {
        guard.resolve(None).await;
        return resp;
    }

    let headers = filter_response_headers(resp.headers());
    let (parts, body) = resp.into_parts();

    // An exact size hint means the body is already in memory, so collecting it
    // is free and keeps `Content-Length` intact — no need to thread it through
    // the recorder.
    if body.size_hint().exact().is_some() {
        match body.collect().await {
            Ok(collected) => {
                let bytes = collected.to_bytes();
                guard
                    .resolve(Some(Arc::new(BufferedResponse {
                        status: status.as_u16(),
                        headers,
                        body: bytes.clone(),
                    })))
                    .await;
                return Response::from_parts(parts, full_body(bytes));
            }
            Err(e) => {
                guard.resolve(None).await;
                return Response::builder()
                    .status(502)
                    .body(full_body(Bytes::from(e.to_string())))
                    .unwrap();
            }
        }
    }

    let recorder = RecordingBody {
        inner: body,
        guard: Some(guard),
        status: status.as_u16(),
        headers,
        recording: None,
        decided: false,
    };
    Response::from_parts(parts, recorder.boxed())
}

/// Which handling path a dedup key belongs to. Carried inside the key's URL
/// field, so an entry registered by one mode can never be replayed to a request
/// that would be handled by a different one — the modes produce different
/// response bytes from the same input.
///
/// This is defense in depth rather than a live bug fix: today every mode is
/// chosen by a pure function of the body, and the body is already in the key, so
/// two requests with equal keys always take the same path. The namespace means
/// that stops being load-bearing — a future gate keyed on a header, a config
/// reload, or a host would otherwise silently start cross-replaying.
///
/// Private to this module; the dedup key is built only by [`dedup_key`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum DedupMode<'a> {
    /// Served by the Anthropic surface, translated to a Gemini provider upstream.
    RoutedGemini,
    /// Served by the Claude subscription passthrough (real Anthropic API).
    /// `betas` is [`crate::claude_oauth::dedup_betas`]: that surface forwards
    /// the client's `anthropic-beta` values, which the body doesn't carry.
    RoutedClaude { betas: &'a str },
    /// Forwarded upstream unchanged.
    Forward,
}

impl DedupMode<'_> {
    fn tag(self) -> &'static str {
        match self {
            Self::RoutedGemini => "routed-gemini",
            Self::RoutedClaude { .. } => "routed-claude",
            Self::Forward => "forward",
        }
    }
}

/// Build the in-flight request-dedup key. Single definition for all four dedup
/// sites (routed origin, routed-Gemini MITM, routed-Claude MITM, upstream
/// forward) so the contractual shape (see wiki/request-dedup.md) can't drift
/// between them.
///
/// The canonical layout stays exactly `method url\nbody` — two
/// whitespace-separated fields, then the body. [`DedupMode`] rides *inside* the
/// URL field as a `#mode=` fragment rather than becoming a third field: a
/// fragment can never appear in a real request target (hyper would have
/// percent-encoded a literal `#`), so the suffix is unambiguous and the field
/// count is unchanged. A routed-Claude fragment also carries `&betas=<digest>`
/// when the client sent any: the same body under other betas can be answered
/// differently there, so it must not share a response.
fn dedup_key(mode: DedupMode, method: &Method, url: &str, body: &str) -> String {
    let betas = match mode {
        DedupMode::RoutedClaude { betas } if !betas.is_empty() => format!("&betas={betas}"),
        _ => String::new(),
    };
    format!("{} {}#mode={}{}\n{}", method, url, mode.tag(), betas, body)
}

/// Which surface serves an origin-mode `/v1/chat/completions` request.
#[derive(Debug, PartialEq, Eq)]
enum ChatCompletionsRoute {
    /// A Gemini provider prefix (`gemini-cli/`, `antigravity/`, …), translated
    /// to the Cloud Code Assist upstreams.
    Gemini,
    /// Cline, with the upstream model to send (our prefix stripped).
    Cline(String),
    /// The `[[openai]]` aggregator (which itself requires a configured prefix).
    OpenAI,
}

/// Decide the route for an origin-mode `/v1/chat/completions` body. Three
/// surfaces share the path and the order is a contract, pinned by the tests
/// below — a silent reorder would move traffic between them:
///
/// 1. Gemini providers, on their built-in prefixes.
/// 2. Cline: `cline/<model>`, or a bare name when `serve_unprefixed` — but never
///    a model an `[[openai]]` `name` would claim (`cline::routes` asks
///    `openai::split_model` first), so Cline being always on moves no existing
///    traffic.
/// 3. The `[[openai]]` aggregator.
fn origin_chat_completions_route(
    body: &[u8],
    cline: &crate::config::ClineConfig,
    openai: &[crate::config::OpenAIProvider],
) -> ChatCompletionsRoute {
    if crate::gemini::openai::model_has_provider_prefix(body) {
        return ChatCompletionsRoute::Gemini;
    }
    match crate::cline::routes(body, cline, openai, true) {
        Some(model) => ChatCompletionsRoute::Cline(model),
        None => ChatCompletionsRoute::OpenAI,
    }
}

/// Race a routed Anthropic request's dedup key against any concurrent
/// byte-identical duplicate — the wait/primary handling shared by the
/// plain-HTTP and MITM Anthropic branches.
///
/// `Err` carries a response the caller should return immediately: a primary
/// already resolved a replayable buffer for this key. `Ok(Some(guard))` means
/// we're the primary fetcher and must eventually resolve `guard` (directly or
/// via [`record_for_dedup`]). `Ok(None)` means proceed without a guard — no
/// duplicate joined, or the primary's resolution couldn't be replayed
/// (failure, cancellation, or a lagged broadcast), so this request falls
/// through to native handling same as a fresh primary would.
async fn dedup_or_replay(
    dedup_key: &str,
    url: &str,
) -> Result<Option<RequestPrimaryGuard>, Response<ProxyBody>> {
    match handle_dedup_request(dedup_key).await {
        RequestDedupState::Waiting(mut rx) => {
            info!("Waiting on primary in-flight routed request for {}...", url);
            match rx.recv().await {
                Ok(Some(buf)) => {
                    info!(
                        "Received response from primary in-flight routed request for {}.",
                        url
                    );
                    return Err(box_full(buffered_to_response(&buf)));
                }
                Ok(None) => {
                    info!("Primary returned None (failed/non-2xx/unrecorded). Serving natively.");
                }
                Err(broadcast::error::RecvError::Closed) => {
                    warn!("Primary channel closed without resolution (likely cancelled). Serving natively.");
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!("Broadcast lagged by {}, missed primary's resolution. Serving natively.", n);
                }
            }
            Ok(None)
        }
        RequestDedupState::Primary(guard) => {
            info!("We are the primary fetcher for routed request {}.", url);
            Ok(Some(guard))
        }
    }
}

/// Forwards a streaming body untouched while accumulating a copy, then resolves
/// the dedup promise with the whole thing at EOF.
///
/// Recording is decided **once**, on the first poll, from
/// [`RequestPrimaryGuard::has_waiters`]: with no duplicate in the wait queue
/// nothing is allocated. That decision must not be revisited mid-stream — a
/// waiter that joined after the first frame would get a truncated SSE body, so
/// late joiners are resolved with `None` and fall through to their own request.
///
/// Deliberately does not override `is_end_stream`/`size_hint`: the defaults keep
/// hyper polling until `Ready(None)`, which is what guarantees the promise is
/// resolved. If the client disconnects first, the body is dropped with the guard
/// still held and [`RequestPrimaryGuard`]'s `Drop` evicts the in-flight entry —
/// the same RAII path the upstream-forward side relies on.
struct RecordingBody {
    inner: ProxyBody,
    guard: Option<RequestPrimaryGuard>,
    status: u16,
    headers: HeaderMap,
    /// `Some` once recording has started, `None` when we decided not to record.
    recording: Option<Vec<u8>>,
    decided: bool,
}

impl RecordingBody {
    /// Resolve the promise exactly once. `complete` is false on a stream error,
    /// where the partial body must not be replayed.
    fn finish(&mut self, complete: bool) {
        let Some(guard) = self.guard.take() else {
            return;
        };
        let payload = match (complete, self.recording.take()) {
            (true, Some(buf)) => Some(Arc::new(BufferedResponse {
                status: self.status,
                headers: std::mem::take(&mut self.headers),
                body: Bytes::from(buf),
            })),
            _ => None,
        };
        // `resolve` is async (it takes the promise-map lock) and `poll_frame`
        // can't await, so hand it off.
        tokio::spawn(async move { guard.resolve(payload).await });
    }
}

impl HttpBody for RecordingBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();

        if !this.decided {
            this.decided = true;
            if this.guard.as_ref().is_some_and(|g| g.has_waiters()) {
                this.recording = Some(Vec::new());
            }
        }

        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(buf), Some(data)) = (this.recording.as_mut(), frame.data_ref()) {
                    buf.extend_from_slice(data);
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(e))) => {
                this.finish(false);
                Poll::Ready(Some(Err(e)))
            }
            Poll::Ready(None) => {
                this.finish(true);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

use crate::certs::{generate_leaf_cert, CaCert};
use crate::config::{MapLocalRule, ProxyConfig};
use crate::interceptors::{
    buffered_to_response, build_map_local_response, handle_dedup_request, handle_token_request,
    handle_vertex_heatup, match_map_local, save_token_cache, token_file_to_response,
    wildcard_match, BufferedResponse, PrimaryGuard, RequestDedupState, RequestPrimaryGuard,
    TokenRequestState, STRIPPED_RESPONSE_HEADERS,
};
use tokio::sync::broadcast;

use hyper_util::rt::TokioIo;

pub const DEFAULT_PORT: u16 = 7777;

/// Bind a TCP listener on `127.0.0.1:port`. Fails fast on `AddrInUse` rather than
/// hopping to another port: clients are pointed at a fixed port (default 7777),
/// so silently binding elsewhere would leave them unable to reach the proxy while
/// it appears "up". Returns the bound std listener and the (always-requested) port.
pub fn bind_listener(port: u16) -> anyhow::Result<(std::net::TcpListener, u16)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = std::net::TcpListener::bind(addr).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            anyhow::anyhow!(
                "127.0.0.1:{port} is already in use — another claude-proxy or process holds it. \
                 Stop it (`claude-proxy stop`) or choose another port (`--port <n>`)."
            )
        } else {
            anyhow::anyhow!("failed to bind 127.0.0.1:{port}: {e}")
        }
    })?;
    listener.set_nonblocking(true)?;
    Ok((listener, port))
}

pub async fn run_proxy(ca: CaCert, config: ProxyConfig, start_port: u16) -> anyhow::Result<()> {
    let (std_listener, _port) = bind_listener(start_port)?;
    run_proxy_with_listener(std_listener, ca, config).await
}

pub async fn run_proxy_with_listener(
    std_listener: std::net::TcpListener,
    ca: CaCert,
    config: ProxyConfig,
) -> anyhow::Result<()> {
    let local_addr = std_listener.local_addr()?;
    std_listener.set_nonblocking(true)?;
    let listener = TcpListener::from_std(std_listener)?;
    info!("Proxy listening on http://{}", local_addr);

    let ca = Arc::new(ca);
    if let Some(proxy_url) = &config.upstream_proxy {
        info!("Using upstream proxy: {}", proxy_url);
    }
    let client = Arc::new(upstream_client_builder(&config)?.build()?);
    let ws_clients = Arc::new(WsClients::new(&config)?);
    if !ws_clients.direct_urls.is_empty() {
        info!(
            "WebSockets dialed directly: {}",
            ws_clients.direct_urls.join(", ")
        );
    }
    let map_local = Arc::new(config.map_local.clone());
    if !map_local.is_empty() {
        info!("Loaded {} Map Local rule(s)", map_local.len());
    }
    let no_mitm_hosts = Arc::new(config.no_mitm_hosts.clone());
    if !no_mitm_hosts.is_empty() {
        info!("Not intercepting: {}", no_mitm_hosts.join(", "));
    }

    let compress = Arc::new(config.compress.clone());
    if !compress.providers.is_empty() {
        info!(
            "Compression ready ({} provider(s): {})",
            compress.providers.len(),
            compress
                .providers
                .keys()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let openai = Arc::new(config.openai.clone());
    if !openai.is_empty() {
        info!(
            "OpenAI aggregator ready ({} provider(s): {})",
            openai.len(),
            openai
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let claude_oauth = Arc::new(config.claude_oauth.clone());
    if let Some(cfg) = (*claude_oauth).as_ref().filter(|c| c.oauth_token.is_some()) {
        // Nothing to read: the configured token is the credential, and it says
        // nothing about the subscription behind it.
        info!(
            "Claude subscription passthrough ready (prefix: {}/, credential: [claude_oauth] oauth_token, unprefixed origin: {})",
            cfg.prefix, cfg.serve_unprefixed
        );
    } else if let Some(cfg) = claude_oauth.as_ref() {
        // `load_blocking` even here: it shells out to `security`, and this runs on
        // the runtime just before the accept loop starts.
        match crate::claude_oauth::creds::load_blocking().await {
            Some(cred) => info!(
                "Claude subscription passthrough ready (prefix: {}/, subscription: {}, unprefixed origin: {})",
                cfg.prefix,
                if cred.subscription_type.is_empty() {
                    "unknown"
                } else {
                    &cred.subscription_type
                },
                cfg.serve_unprefixed
            ),
            // Not fatal: the credential is read per request, so signing in with
            // `claude` after we start is enough.
            None => warn!(
                "Claude subscription passthrough enabled (prefix: {}/) but no Claude Code \
                 credential could be read. Sign in with `claude`, then check with: {}",
                cfg.prefix,
                // Where `claude` keeps it: the Keychain on macOS, a file elsewhere.
                if cfg!(target_os = "macos") {
                    "security find-generic-password -s 'Claude Code-credentials' -a \"$USER\" -w"
                } else {
                    "ls -l ~/.claude/.credentials.json"
                }
            ),
        }
    }

    let gemini = Arc::new(crate::gemini::GeminiState::new(
        config
            .settings
            .auth_dirs
            .clone()
            .unwrap_or_else(crate::gemini::creds::default_auth_dirs),
        config.settings.models_file.clone(),
        config.anthropic_model_map.clone(),
        config.aicode.clone(),
        config.antigravity.clone(),
        config.gemini_cli.clone(),
    ));
    info!("Gemini providers ready (auth dirs: {:?})", gemini.auth_dirs);
    if !gemini.anthropic_model_map.is_empty() {
        info!(
            "Anthropic model map ready ({} entr{}: {})",
            gemini.anthropic_model_map.len(),
            if gemini.anthropic_model_map.len() == 1 { "y" } else { "ies" },
            gemini
                .anthropic_model_map
                .iter()
                .map(|(from, to)| format!("{from} -> {to}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let cline = Arc::new(config.cline.clone());
    // Read once here so the operator can see which store is in play; the request
    // path re-reads it every time (from the same `gemini.auth_dirs`), so signing
    // in afterwards is enough. The surface is always on, so "no credential" is
    // the normal state for anyone not using Cline — info, not a warning.
    match crate::cline::creds::load_blocking(&cline, &gemini.auth_dirs).await {
        Some(cred) => info!(
            "Cline provider ready (prefix: {}/, account: {}, unprefixed origin: {})",
            cline.prefix,
            crate::cline::creds::describe(&cred),
            cline.serve_unprefixed
        ),
        None => info!(
            "Cline provider: no credential on disk; `{}/` requests will 401 until \
             `claude-proxy login cline` or a `cline` CLI sign-in",
            cline.prefix
        ),
    }

    loop {
        let (stream, _) = listener.accept().await?;
        let ca = Arc::clone(&ca);
        let client = Arc::clone(&client);
        let ws_clients = Arc::clone(&ws_clients);
        let map_local = Arc::clone(&map_local);
        let no_mitm_hosts = Arc::clone(&no_mitm_hosts);
        let gemini = Arc::clone(&gemini);
        let openai = Arc::clone(&openai);
        let compress = Arc::clone(&compress);
        let claude_oauth = Arc::clone(&claude_oauth);
        let cline = Arc::clone(&cline);

        tokio::spawn(async move {
            if let Err(err) = http1::Builder::new()
                .preserve_header_case(true)
                .title_case_headers(true)
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |req| {
                        // Origin mode answers browser pages on any origin (see
                        // `cors`). A CONNECT reply opens a tunnel instead, and
                        // the MITM'd requests inside it never come back here.
                        let preflight = crate::cors::preflight(&req);
                        let tunnel = req.method() == Method::CONNECT;
                        let reply = handle_request(
                            req,
                            Arc::clone(&ca),
                            Arc::clone(&client),
                            Arc::clone(&ws_clients),
                            Arc::clone(&map_local),
                            Arc::clone(&no_mitm_hosts),
                            Arc::clone(&gemini),
                            Arc::clone(&openai),
                            Arc::clone(&compress),
                            Arc::clone(&claude_oauth),
                            Arc::clone(&cline),
                        );
                        async move {
                            match preflight {
                                Some(resp) => Ok(resp),
                                None if tunnel => reply.await,
                                None => reply.await.map(crate::cors::allow),
                            }
                        }
                    }),
                )
                .with_upgrades()
                .await
            {
                error!("Failed to serve connection: {}", err);
            }
        });
    }
}

/// A builder for an upstream client: accepts invalid certs (so we can chain
/// through Proxyman/mitmproxy) and goes through `upstream_proxy` when set.
fn upstream_client_builder(config: &ProxyConfig) -> anyhow::Result<reqwest::ClientBuilder> {
    let mut builder = Client::builder().danger_accept_invalid_certs(true);
    if let Some(proxy_url) = &config.upstream_proxy {
        builder = builder.proxy(reqwest::Proxy::all(proxy_url)?);
    }
    Ok(builder)
}

async fn handle_request(
    mut req: Request<Incoming>,
    ca: Arc<CaCert>,
    client: Arc<Client>,
    ws_clients: Arc<WsClients>,
    map_local: Arc<Vec<MapLocalRule>>,
    no_mitm_hosts: Arc<Vec<String>>,
    gemini: Arc<crate::gemini::GeminiState>,
    openai: Arc<Vec<crate::config::OpenAIProvider>>,
    compress: Arc<crate::compress::CompressConfig>,
    claude_oauth: Arc<Option<crate::config::ClaudeOAuthConfig>>,
    cline: Arc<crate::config::ClineConfig>,
) -> Result<Response<ProxyBody>, hyper::Error> {
    if req.method() == Method::CONNECT {
        let Some(authority) = req.uri().authority().cloned() else {
            return Ok(Response::builder()
                .status(400)
                .body(full_body(Bytes::from("CONNECT needs a host:port")))
                .unwrap());
        };
        // A `no_mitm_hosts` match is relayed untouched: TLS is never terminated,
        // so nothing below this point sees the traffic.
        let relay = no_mitm_hosts
            .iter()
            .any(|p| wildcard_match(p, authority.host()));

        tokio::spawn(async move {
            match hyper::upgrade::on(&mut req).await {
                Ok(upgraded) => {
                    let result = if relay {
                        relay_tunnel(upgraded, authority.as_str()).await
                    } else {
                        handle_connect(
                            upgraded,
                            ca,
                            authority,
                            client,
                            ws_clients,
                            map_local,
                            gemini,
                            compress,
                            claude_oauth,
                            cline,
                        )
                        .await
                    };
                    if let Err(e) = result {
                        error!("Error handling CONNECT: {}", e);
                    }
                }
                Err(e) => error!("upgrade error: {}", e),
            }
        });

        Ok(Response::new(full_body(Bytes::new())))
    } else {
        // Plain HTTP. Map Local can match `http://` URLs here, and we serve the
        // Gemini API as a plain-HTTP origin (opencode `@ai-sdk/google` baseURL
        // pointed at us). Everything else keeps returning 500.
        let method = req.method().clone();
        let (parts, incoming_body) = req.into_parts();
        let path = parts
            .uri
            .path_and_query()
            .map(|p| p.as_str())
            .unwrap_or("/")
            .to_string();
        let url = if parts.uri.scheme().is_some() {
            parts.uri.to_string()
        } else {
            let host = parts
                .headers
                .get("host")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            format!("http://{}{}", host, path)
        };

        if let Some(rule) = match_map_local(&map_local, &method, &url) {
            info!("Map Local hit (plain HTTP): {} {}", method, url);
            return Ok(box_full(build_map_local_response(rule).await));
        }

        if crate::claude_oauth::voice::is_voice_path(&path) {
            let req = Request::from_parts(parts, ());
            let cfg = claude_oauth.as_ref().as_ref();
            return Ok(crate::claude_oauth::voice::handle(req, &ws_clients, cfg).await);
        }

        if crate::gemini::is_gemini_path(&path) {
            let raw_body = incoming_body.collect().await?.to_bytes();
            let body_bytes = if compress.providers.is_empty() {
                raw_body
            } else {
                compress_gemini_body_async(raw_body, path.clone(), (*compress).clone()).await
            };
            if let Some(resp) =
                crate::gemini::try_handle(&method, &path, body_bytes, &client, &gemini).await
            {
                return Ok(resp);
            }
        } else if crate::gemini::anthropic::is_messages_path(&path) {
            let raw_body = incoming_body.collect().await?.to_bytes();

            // Claude subscription passthrough (real Anthropic API, Keychain OAuth
            // credential). Resolved *before* the Gemini-Anthropic handler because
            // that one serves every `/v1/messages` POST — 404-ing an unroutable
            // model rather than declining — so it would shadow this surface
            // entirely. `routes` never claims a model the Gemini surface would
            // serve, so nothing that works today changes destination.
            //
            // Compression is deliberately skipped on this path: it exists to
            // shrink tool results for weaker providers, and here the upstream *is*
            // Anthropic, so the body should reach it exactly as the client wrote it.
            let claude_cfg = claude_oauth.as_ref().as_ref().filter(|cfg| {
                crate::claude_oauth::routes(&raw_body, cfg, &gemini.anthropic_model_map, true)
            });

            // Same duplicate-collapsing as the MITM branch (see the comment on
            // the Anthropic gate in `handle_intercepted_request`). This branch
            // has no upstream-forward fallback, so dedup only exists here. The
            // routing decision above feeds the key's mode, so the two surfaces
            // that share this path never share an in-flight entry, and the
            // Claude-OAuth one also keys on the client's betas, which it forwards.
            let betas = claude_cfg.map(|_| crate::claude_oauth::dedup_betas(&parts.headers));
            let mode = match betas.as_deref() {
                Some(betas) => DedupMode::RoutedClaude { betas },
                None => DedupMode::RoutedGemini,
            };
            let dedup_key = dedup_key(mode, &method, &url, &String::from_utf8_lossy(&raw_body));
            let dedup_guard = match dedup_or_replay(&dedup_key, &url).await {
                Err(resp) => return Ok(resp),
                Ok(guard) => guard,
            };

            if let Some(cfg) = claude_cfg {
                if let Some(resp) = crate::claude_oauth::try_handle(
                    &method,
                    &path,
                    raw_body.clone(),
                    &client,
                    cfg,
                    &parts.headers,
                )
                .await
                {
                    return Ok(match dedup_guard {
                        Some(guard) => record_for_dedup(resp, guard).await,
                        None => resp,
                    });
                }
            }

            // Unlike the MITM branch, `routed_provider` is *not* a gate here — this
            // branch was already selected by path, and `try_handle` resolves the
            // model itself. It's only used to pick the compression provider, so skip
            // the parse entirely when compression is off (the default): both arms
            // below return the body unchanged in that case anyway.
            let body_bytes = if compress.providers.is_empty() {
                raw_body
            } else {
                // `[anthropic_model_map]` applies on this transport too, so resolve the
                // provider for compression the same way the MITM gate does rather than
                // letting `compress` sniff a `/` out of `model` — see the comment there.
                // A `None` provider means the model isn't routable at all and
                // `try_handle` is about to 404; keep the sniffing path for it so
                // behavior is unchanged.
                match crate::gemini::anthropic::routed_provider(
                    &raw_body,
                    &gemini.anthropic_model_map,
                ) {
                    Some(provider) => {
                        compress_with_provider_async(
                            raw_body,
                            provider.to_string(),
                            (*compress).clone(),
                        )
                        .await
                    }
                    None => crate::compress::maybe_apply_async(raw_body, (*compress).clone()).await,
                }
            };
            match crate::gemini::anthropic::try_handle(
                &method, &path, body_bytes, &client, &gemini,
            )
            .await
            {
                Some(resp) => {
                    return Ok(match dedup_guard {
                        Some(guard) => record_for_dedup(resp, guard).await,
                        None => resp,
                    })
                }
                None => {
                    if let Some(guard) = dedup_guard {
                        guard.resolve(None).await;
                    }
                }
            }
        } else if crate::cline::is_models_path(&path) {
            // `GET /v1/models`, origin mode only. A client pointed at us asks
            // *us* for the catalog, so there is no upstream to forward to — we
            // either answer it or 404. Deliberately not wired into the MITM
            // branch: there the same path belongs to whoever the client was
            // really calling, and `api.cline.bot/api/v1/models` in particular
            // has to keep reaching the real API for the `cline` CLI itself.
            if let Some(resp) = crate::cline::try_handle_models(
                &method,
                &path,
                &client,
                &cline,
                &gemini.auth_dirs,
            )
            .await
            {
                return Ok(resp);
            }
        } else if crate::openai::is_chat_completions_path(&path)
            || crate::gemini::openai::is_chat_completions_path(&path)
            || crate::cline::is_chat_completions_path(&path)
        {
            // `/v1/chat/completions` origin. Three surfaces share this path:
            //   1. Gemini providers (gemini-cli/<model>, antigravity/<model>) —
            //      translated to the Cloud Code Assist upstreams.
            //   2. Cline (`cline/<model>`, or bare names when
            //      `serve_unprefixed`) — passthrough to api.cline.bot.
            //   3. The `[[openai]]` aggregator — pure passthrough to configured
            //      OpenAI-compatible backends.
            // Routing is by provider prefix on the body's `model`, in that
            // order. Cline sits ahead of the aggregator but never claims a model
            // an `[[openai]]` `name` would match (it asks `openai::split_model`
            // before taking an unprefixed one), so no existing traffic moves.
            let raw_body = incoming_body.collect().await?.to_bytes();
            let body_bytes = if compress.providers.is_empty() {
                raw_body
            } else {
                crate::compress::maybe_apply_async(raw_body, (*compress).clone()).await
            };
            match origin_chat_completions_route(&body_bytes, &cline, &openai) {
                ChatCompletionsRoute::Gemini => {
                    if let Some(resp) = crate::gemini::openai::try_handle(
                        &method, &path, body_bytes, &client, &gemini,
                    )
                    .await
                    {
                        return Ok(resp);
                    }
                }
                ChatCompletionsRoute::Cline(upstream_model) => {
                    if let Some(resp) = crate::cline::try_handle(
                        &method,
                        &path,
                        body_bytes,
                        &upstream_model,
                        &client,
                        &cline,
                        &gemini.auth_dirs,
                        &parts.headers,
                    )
                    .await
                    {
                        return Ok(resp);
                    }
                }
                ChatCompletionsRoute::OpenAI => {
                    let incoming_auth = parts.headers.get(hyper::header::AUTHORIZATION).cloned();
                    if let Some(resp) = crate::openai::try_handle(
                        &method,
                        &path,
                        body_bytes,
                        &client,
                        &openai,
                        incoming_auth,
                    )
                    .await
                    {
                        return Ok(resp);
                    }
                }
            }
            // Cline's `/api/v1` mount is the one path here the other two
            // surfaces decline, so a body they were routed to has nowhere to
            // go. An OpenAI-shaped 404 naming the fix beats the generic 500.
            if crate::cline::is_cline_only_path(&path) {
                return Ok(crate::cline::unroutable_response(&cline));
            }
        }

        warn!(
            "Unhandled plain-HTTP request — returning 500: {} {}",
            method, url
        );
        Ok(Response::builder()
            .status(500)
            .body(full_body(Bytes::from("Only CONNECT supported")))
            .unwrap())
    }
}

async fn handle_connect(
    upgraded: Upgraded,
    ca: Arc<CaCert>,
    authority: Authority,
    client: Arc<Client>,
    ws_clients: Arc<WsClients>,
    map_local: Arc<Vec<MapLocalRule>>,
    gemini: Arc<crate::gemini::GeminiState>,
    compress: Arc<crate::compress::CompressConfig>,
    claude_oauth: Arc<Option<crate::config::ClaudeOAuthConfig>>,
    cline: Arc<crate::config::ClineConfig>,
) -> anyhow::Result<()> {
    let (cert, key) = generate_leaf_cert(&ca, authority.host())?;

    let mut server_config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(cert, key)?;

    server_config.alpn_protocols = vec![b"http/1.1".to_vec()];

    let tls_acceptor = TlsAcceptor::from(Arc::new(server_config));
    let tls_stream = tls_acceptor.accept(TokioIo::new(upgraded)).await?;

    if let Err(err) = http1::Builder::new()
        .preserve_header_case(true)
        .title_case_headers(true)
        .serve_connection(
            TokioIo::new(tls_stream),
            service_fn(move |req| {
                handle_intercepted_request(
                    req,
                    authority.clone(),
                    Arc::clone(&client),
                    Arc::clone(&ws_clients),
                    Arc::clone(&map_local),
                    Arc::clone(&gemini),
                    Arc::clone(&compress),
                    Arc::clone(&claude_oauth),
                    Arc::clone(&cline),
                )
            }),
        )
        // Lets a `101` hand the connection to `tunnel_websocket`.
        .with_upgrades()
        .await
    {
        // hyper returns an error here mainly when the connection can't be shut
        // down gracefully — almost always because the client already closed or
        // aborted (keep-alive close, Ctrl-C, end of an SSE stream). That's
        // routine teardown, not a server fault, so keep it at debug.
        debug!("Intercepted connection closed early: {}", err);
    }

    Ok(())
}

/// Relay a `CONNECT` for a `no_mitm_hosts` entry to `addr` byte-for-byte. The
/// client's TLS session runs end to end with the real server. Dials directly:
/// `upstream_proxy` belongs to the forwarding HTTP client, which never sees
/// this traffic.
async fn relay_tunnel(upgraded: Upgraded, addr: &str) -> anyhow::Result<()> {
    info!("Tunneling {} without interception", addr);
    let mut server = tokio::net::TcpStream::connect(addr).await?;
    let mut client = TokioIo::new(upgraded);
    if let Err(err) = tokio::io::copy_bidirectional(&mut client, &mut server).await {
        // Same as `handle_connect`: either side hanging up is routine teardown.
        debug!("Tunnel to {} closed early: {}", addr, err);
    }
    Ok(())
}

/// True for a WebSocket opening handshake (RFC 6455 §4.1): `Upgrade: websocket`
/// plus an `upgrade` token in `Connection`. Both are comma-separated token
/// lists, matched case-insensitively.
pub(crate) fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    let has_token = |name: hyper::header::HeaderName, token: &str| {
        headers.get_all(name).iter().any(|v| {
            v.to_str()
                .is_ok_and(|s| s.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
        })
    };
    has_token(hyper::header::CONNECTION, "upgrade") && has_token(hyper::header::UPGRADE, "websocket")
}

/// The clients a WebSocket handshake is replayed on. Both are HTTP/1.1-only: an
/// upgrade can't ride an h2 stream, and the forwarding client offers h2 to every
/// server that speaks it.
pub(crate) struct WsClients {
    /// Through `upstream_proxy`, like any forward.
    proxied: Client,
    /// `no_proxy()`, for a URL in `no_mitm_websockets`. Validates certificates:
    /// the forwarding client skips that only to chain through another MITM.
    direct: Client,
    direct_urls: Vec<String>,
}

impl WsClients {
    fn new(config: &ProxyConfig) -> anyhow::Result<Self> {
        // A redirect is the client's to see, like any other refusal.
        let build = |builder: reqwest::ClientBuilder| {
            builder
                .http1_only()
                .redirect(reqwest::redirect::Policy::none())
                .build()
        };
        Ok(Self {
            proxied: build(upstream_client_builder(config)?)?,
            direct: build(Client::builder().no_proxy())?,
            direct_urls: config.no_mitm_websockets.clone(),
        })
    }

    /// Dials everything directly: `proxied` would pick up an `HTTP_PROXY` from
    /// the shell running the tests.
    #[cfg(test)]
    pub(crate) fn for_tests() -> Self {
        let clients = Self::new(&ProxyConfig::default()).unwrap();
        Self {
            proxied: clients.direct.clone(),
            ..clients
        }
    }
}

/// Whether `url` (the `https://` form `handle_intercepted_request` builds)
/// matches a `no_mitm_websockets` pattern. Patterns are written as `wss://`
/// URLs, the address the client dialed, so that's the form matched.
fn dials_websocket_direct(patterns: &[String], url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let wss = format!("wss://{rest}");
    patterns.iter().any(|p| wildcard_match(p, &wss))
}

/// Carry a WebSocket through the MITM. The handshake is replayed upstream on an
/// HTTP/1.1-only client (direct for a `no_mitm_websockets` URL, otherwise via
/// `upstream_proxy`); on its `101` the client gets the server's handshake
/// headers and the two connections are joined byte for byte. Frames are never
/// parsed, so any subprotocol or extension passes untouched. A refusal (an auth
/// failure, a `426`) reaches the client as the server sent it, and leaves `req`
/// good for another attempt.
pub(crate) async fn tunnel_websocket(
    req: &mut Request<()>,
    url: &str,
    ws_clients: &WsClients,
) -> Response<ProxyBody> {
    let ws_client = if dials_websocket_direct(&ws_clients.direct_urls, url) {
        info!(
            "Tunneling WebSocket {} (direct, not via upstream_proxy)",
            url
        );
        &ws_clients.direct
    } else {
        info!("Tunneling WebSocket {}", url);
        &ws_clients.proxied
    };
    let skipped = [
        hyper::header::HOST,
        hyper::header::ACCEPT_ENCODING,
        hyper::header::CONTENT_LENGTH,
    ];
    let mut upstream = ws_client.request(req.method().clone(), url);
    for (k, v) in req.headers() {
        if !skipped.contains(k) {
            upstream = upstream.header(k.clone(), v.clone());
        }
    }
    let bad_gateway = |e: reqwest::Error| {
        Response::builder()
            .status(502)
            .body(full_body(Bytes::from(e.to_string())))
            .unwrap()
    };
    let resp = match upstream.send().await {
        Ok(resp) => resp,
        Err(e) => {
            error!("WebSocket handshake to {} failed: {}", url, e);
            return bad_gateway(e);
        }
    };
    let status = resp.status();
    let mut reply = Response::builder().status(status);
    for (k, v) in resp.headers() {
        reply = reply.header(k.clone(), v.clone());
    }
    if status != hyper::StatusCode::SWITCHING_PROTOCOLS {
        info!("WebSocket handshake to {} refused: {}", url, status);
        return match resp.bytes().await {
            Ok(body) => reply.body(full_body(body)).unwrap(),
            Err(e) => {
                error!("WebSocket refusal from {} cut short: {}", url, e);
                bad_gateway(e)
            }
        };
    }
    let mut server = match resp.upgrade().await {
        Ok(io) => io,
        Err(e) => {
            error!("WebSocket upgrade from {} failed: {}", url, e);
            return bad_gateway(e);
        }
    };
    // Resolves once hyper has written our `101`, so it's awaited off this task.
    // Only past the refusals above: it takes the upgrade out of `req`, and a
    // retry after that would get its `101` with nothing joined behind it.
    let client_side = hyper::upgrade::on(req);
    let url = url.to_string();
    tokio::spawn(async move {
        match client_side.await {
            Ok(io) => {
                let mut client = TokioIo::new(io);
                match tokio::io::copy_bidirectional(&mut client, &mut server).await {
                    Ok((up, down)) => {
                        debug!("WebSocket {} closed ({} bytes up, {} down)", url, up, down)
                    }
                    // Either side hanging up is routine teardown, as in `relay_tunnel`.
                    Err(e) => debug!("WebSocket {} closed early: {}", url, e),
                }
            }
            Err(e) => error!("WebSocket client upgrade for {} failed: {}", url, e),
        }
    });
    reply.body(full_body(Bytes::new())).unwrap()
}

/// The URL of an intercepted request. A port other than 443 is kept, so it's the
/// one dialed and matched.
fn intercepted_url(authority: &Authority, path: &str) -> String {
    match authority.port_u16() {
        Some(port) if port != 443 => format!("https://{}:{}{}", authority.host(), port, path),
        _ => format!("https://{}{}", authority.host(), path),
    }
}

async fn handle_intercepted_request(
    req: Request<Incoming>,
    authority: Authority,
    client: Arc<Client>,
    ws_clients: Arc<WsClients>,
    map_local: Arc<Vec<MapLocalRule>>,
    gemini: Arc<crate::gemini::GeminiState>,
    compress: Arc<crate::compress::CompressConfig>,
    claude_oauth: Arc<Option<crate::config::ClaudeOAuthConfig>>,
    cline: Arc<crate::config::ClineConfig>,
) -> Result<Response<ProxyBody>, hyper::Error> {
    let (parts, incoming_body) = req.into_parts();
    let mut body_bytes = incoming_body.collect().await?.to_bytes();
    let path = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");

    let host = authority.host();
    let url = intercepted_url(&authority, path);
    info!("Intercepted: {} {}", parts.method, url);

    if let Some(rule) = match_map_local(&map_local, &parts.method, &url) {
        let source = if rule.body.is_some() {
            "<inline>".to_string()
        } else if let Some(p) = &rule.file {
            p.display().to_string()
        } else {
            "<empty>".to_string()
        };
        info!("Map Local hit: {} {} -> {}", parts.method, url, source);
        return Ok(box_full(build_map_local_response(rule).await));
    }

    // A WebSocket's `101` hands the connection over, so it's tunneled rather
    // than forwarded: the forward path would buffer it as an empty reply and
    // leave the connections unjoined. After Map Local, so a rule can still
    // answer a socket URL. The handshake is always a GET, so no body is dropped.
    if parts.method == Method::GET && is_websocket_upgrade(&parts.headers) {
        return Ok(tunnel_websocket(&mut Request::from_parts(parts, ()), &url, &ws_clients).await);
    }

    // Gemini API (opencode @ai-sdk/google) via MITM of the default Google host.
    if host == crate::gemini::GEMINI_UPSTREAM_HOST && crate::gemini::is_gemini_path(path) {
        let compressed = if compress.providers.is_empty() {
            body_bytes.clone()
        } else {
            compress_gemini_body_async(body_bytes.clone(), path.to_string(), (*compress).clone())
                .await
        };
        if let Some(resp) =
            crate::gemini::try_handle(&parts.method, path, compressed, &client, &gemini).await
        {
            return Ok(resp);
        }
    }

    // Cline via MITM of api.cline.bot — gated on the **explicit** `cline/` prefix
    // only (`allow_unprefixed = false`). `HTTPS_PROXY` points every client on the
    // machine at us, so the real `cline` CLI's own traffic already arrives here;
    // it never carries our prefix, and must reach its own API with its own
    // credential untouched. Same safety crux as the Anthropic gate below.
    //
    // No dedup registration, matching this surface's sibling `crate::openai`:
    // nothing is known to fire byte-identical concurrent chat completions the way
    // Claude Code does for `/v1/messages`.
    if host == crate::cline::CLINE_UPSTREAM_HOST && crate::cline::is_chat_completions_path(path) {
        // The `[[openai]]` provider list is only consulted when unprefixed models
        // are allowed, which they never are here — hence the empty slice.
        if let Some(upstream_model) = crate::cline::routes(&body_bytes, &cline, &[], false) {
            if let Some(resp) = crate::cline::try_handle(
                &parts.method,
                path,
                body_bytes.clone(),
                &upstream_model,
                &client,
                &cline,
                &gemini.auth_dirs,
                &parts.headers,
            )
            .await
            {
                return Ok(resp);
            }
        }
    }

    // Anthropic Messages API via MITM of api.anthropic.com — gated on the body's
    // `model` being routable (a provider prefix, or an exact `[anthropic_model_map]`
    // entry) so only requests meant for us are served; everything else falls
    // through to the real Anthropic API untouched, so the normal `claude` CLI
    // keeps working.
    // `routed_provider` returning `Some` *is* the routability condition — the gate
    // is unchanged, it just keeps the resolved provider so compression below can
    // use it (a mapped, unprefixed model gives `compress` nothing to key on).
    let anthropic_provider = if host == crate::gemini::anthropic::ANTHROPIC_UPSTREAM_HOST
        && crate::gemini::anthropic::is_messages_path(path)
    {
        crate::gemini::anthropic::routed_provider(&body_bytes, &gemini.anthropic_model_map)
    } else {
        None
    };
    // Claude subscription passthrough over MITM. Gated on the **explicit**
    // `claude-oauth/` prefix only (`allow_unprefixed = false`): an unprefixed
    // model here is the real `claude` CLI talking to its own API with its own
    // credential, and must never be rerouted through us.
    let claude_mitm = if anthropic_provider.is_none()
        && host == crate::gemini::anthropic::ANTHROPIC_UPSTREAM_HOST
        && crate::gemini::anthropic::is_messages_path(path)
    {
        claude_oauth.as_ref().as_ref().filter(|cfg| {
            crate::claude_oauth::routes(&body_bytes, cfg, &gemini.anthropic_model_map, false)
        })
    } else {
        None
    };

    if let Some(provider) = anthropic_provider {
        // Dedup applies here too, not just on the upstream-forward path below:
        // this early return jumps over that block, and without it a client that
        // fires byte-identical concurrent requests (Claude Code does exactly
        // that for session-title generation) burns one provider generation per
        // duplicate. Keyed on the pre-compression body — what the client sent —
        // in the same `method url\nbody` shape the forward path uses, so a
        // routed and a forwarded request can never collide (routability is a
        // pure function of the body).
        let dedup_key = dedup_key(
            DedupMode::RoutedGemini,
            &parts.method,
            &url,
            &String::from_utf8_lossy(&body_bytes),
        );
        let dedup_guard = match dedup_or_replay(&dedup_key, &url).await {
            Err(resp) => return Ok(resp),
            Ok(guard) => guard,
        };

        // Compress against the *resolved* provider rather than letting `compress`
        // sniff the body: it derives the provider from a `/` in `model`, which a
        // `[anthropic_model_map]` target doesn't have on the way in (the body still
        // says e.g. `claude-sonnet-5`). Sniffing would silently skip the configured
        // `[compress.providers.<name>]` block for exactly the mapped traffic the
        // feature exists to redirect. The body's `model` is left alone so
        // `try_handle` still logs the `<from> -> <to>` mapping.
        let compressed = compress_with_provider_async(
            body_bytes.clone(),
            provider.to_string(),
            (*compress).clone(),
        )
        .await;
        match crate::gemini::anthropic::try_handle(
            &parts.method,
            path,
            compressed,
            &client,
            &gemini,
        )
        .await
        {
            Some(resp) => {
                return Ok(match dedup_guard {
                    Some(guard) => record_for_dedup(resp, guard).await,
                    None => resp,
                })
            }
            // Unreachable in practice (`try_handle` only declines paths that
            // `is_messages_path` already rejected), but the guard must still be
            // resolved before falling through, or a concurrent duplicate already
            // waiting on this key hangs until `Drop` evicts the entry. (The
            // forward path below no longer collides with it — it keys under
            // `Forward` — so only same-mode waiters are at stake.)
            None => {
                if let Some(guard) = dedup_guard {
                    guard.resolve(None).await;
                }
            }
        }
    } else if let Some(cfg) = claude_mitm {
        // Same dedup contract as the routed-Gemini arm above: this early return
        // jumps over the shared dedup block, and the key is the pre-disguise body
        // the client sent, in the same `mode method url\nbody` shape — under this
        // surface's own mode, so it shares no entry with the other two, and with
        // the client's betas, which this surface forwards.
        let betas = crate::claude_oauth::dedup_betas(&parts.headers);
        let dedup_key = dedup_key(
            DedupMode::RoutedClaude { betas: &betas },
            &parts.method,
            &url,
            &String::from_utf8_lossy(&body_bytes),
        );
        let dedup_guard = match dedup_or_replay(&dedup_key, &url).await {
            Err(resp) => return Ok(resp),
            Ok(guard) => guard,
        };
        match crate::claude_oauth::try_handle(
            &parts.method,
            path,
            body_bytes.clone(),
            &client,
            cfg,
            &parts.headers,
        )
        .await
        {
            Some(resp) => {
                return Ok(match dedup_guard {
                    Some(guard) => record_for_dedup(resp, guard).await,
                    None => resp,
                })
            }
            // Unreachable (`claude_mitm` already required a messages path), but
            // the guard must still be resolved before falling through so a
            // same-mode duplicate already waiting on this key doesn't hang.
            None => {
                if let Some(guard) = dedup_guard {
                    guard.resolve(None).await;
                }
            }
        }
    } else if host == crate::gemini::anthropic::ANTHROPIC_UPSTREAM_HOST
        && crate::gemini::anthropic::is_messages_path(path)
    {
        // Unrouted `/v1/messages` falling through to the real Anthropic API.
        // The only rewrites applied here strip assistant content blocks the
        // gemini→claude translation wrote into the transcript that the real
        // API rejects: empty `text` blocks ("text content blocks must be
        // non-empty") and signature-less `thinking` blocks ("Invalid
        // `signature` in `thinking` block"). Claude Code resends both every
        // turn, so a poisoned session would otherwise 400 forever once it
        // switches back to a real Anthropic model. Healthy bodies are
        // forwarded byte-identical (`None` from both). Runs before the dedup
        // block below so duplicates key on the same scrubbed body.
        if let Some(scrubbed) = crate::gemini::anthropic::scrub_empty_text_blocks(&body_bytes) {
            info!(
                "Scrubbed empty assistant text block(s) from {} body before forwarding",
                path
            );
            body_bytes = Bytes::from(scrubbed);
        }
        if let Some(scrubbed) = crate::gemini::anthropic::scrub_unsigned_thinking_blocks(&body_bytes)
        {
            info!(
                "Scrubbed unsigned assistant thinking block(s) from {} body before forwarding",
                path
            );
            body_bytes = Bytes::from(scrubbed);
        }
    }

    // Vertex AI Anthropic (e.g. streamRawPredict) — compress request body
    // using the "vertex" provider config before forwarding upstream.
    // Two-clause host match: bare domain and the production regional form
    // `{LOCATION}-aiplatform.googleapis.com` (e.g. `us-central1-aiplatform.googleapis.com`).
    if host == "aiplatform.googleapis.com" || host.ends_with("-aiplatform.googleapis.com") {
        if let Some(provider) = crate::compress::vertex_provider_from_path(path) {
            body_bytes = if compress.providers.is_empty() {
                body_bytes
            } else {
                compress_with_provider_async(body_bytes, provider, (*compress).clone()).await
            };
        }
    }

    let body_str = String::from_utf8_lossy(&body_bytes);
    let mut primary_guard: Option<PrimaryGuard> = None;
    if host == "oauth2.googleapis.com" && path.starts_with("/token") {
        match handle_token_request(&body_str).await {
            TokenRequestState::Cached(resp) => return Ok(box_full(resp)),
            TokenRequestState::Waiting(mut rx) => {
                info!("Waiting on primary in-flight token request...");
                match rx.recv().await {
                    Ok(Some(token_data)) => {
                        info!("Received token from primary in-flight request.");
                        return Ok(box_full(token_file_to_response(&token_data)));
                    }
                    Ok(None) => {
                        info!("Primary explicitly returned None (failed). Fetching natively.");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        warn!("Primary channel closed without resolution (likely cancelled). Fetching natively.");
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!("Broadcast lagged by {}, missed primary's resolution. Fetching natively.", n);
                    }
                }
            }
            TokenRequestState::Primary(guard) => {
                info!("We are the primary fetcher, making the upstream request...");
                primary_guard = Some(guard);
            }
        }
    }

    if (host == "aiplatform.googleapis.com" || host.ends_with("-aiplatform.googleapis.com"))
        && path.contains(":rawPredict")
    {
        let parts_path = path.split('/').collect::<Vec<_>>();
        if let Some(model_part) = parts_path.iter().find(|p| p.starts_with("claude-")) {
            if let Some(heatup_resp) = handle_vertex_heatup(&body_str, model_part) {
                return Ok(box_full(heatup_resp));
            }
        }
    }

    let mut request_dedup_guard: Option<RequestPrimaryGuard> = None;
    {
        let dedup_key = dedup_key(DedupMode::Forward, &parts.method, &url, &body_str);
        match handle_dedup_request(&dedup_key).await {
            RequestDedupState::Waiting(mut rx) => {
                info!("Waiting on primary in-flight request for {}...", url);
                match rx.recv().await {
                    Ok(Some(buf)) => {
                        info!(
                            "Received response from primary in-flight request for {}.",
                            url
                        );
                        return Ok(box_full(buffered_to_response(&buf)));
                    }
                    Ok(None) => {
                        info!("Primary returned None (failed/non-2xx). Fetching natively.");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        warn!("Primary channel closed without resolution (likely cancelled). Fetching natively.");
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!("Broadcast lagged by {}, missed primary's resolution. Fetching natively.", n);
                    }
                }
            }
            RequestDedupState::Primary(guard) => {
                info!("We are the primary fetcher for {}.", url);
                request_dedup_guard = Some(guard);
            }
        }
    }

    let mut req_builder = client.request(parts.method.clone(), &url);
    for (k, v) in parts.headers.iter() {
        let key_str = k.as_str().to_lowercase();
        if key_str != "host" && key_str != "accept-encoding" && key_str != "content-length" {
            req_builder = req_builder.header(k.clone(), v.clone());
        }
    }

    req_builder = req_builder.body(reqwest::Body::from(body_bytes.clone()));

    tracing::debug!("Sending upstream request to {}", url);
    let send_result = req_builder.send().await;
    tracing::debug!("Upstream send() returned for {}", url);

    match send_result {
        Ok(resp) => {
            let status = resp.status();
            info!("Upstream response status for {}: {}", url, status);
            let upstream_headers = resp.headers().clone();
            let mut builder = Response::builder().status(status);

            for (k, v) in upstream_headers.iter() {
                builder = builder.header(k.clone(), v.clone());
            }

            // An event stream is piped through as it arrives rather than
            // buffered: buffered, the client gets every event at once at the end,
            // and a stream that never ends (an MCP server's GET channel) never
            // answers at all.
            let upstream_is_sse = upstream_headers
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
            if upstream_is_sse {
                tracing::debug!("Streaming upstream event stream for {}", url);
                let streamed = builder.body(stream_passthrough(resp)).unwrap();
                return Ok(match request_dedup_guard.take() {
                    // A GET event stream is a subscription: it may never end and
                    // each subscriber needs its own, so it is never replayed. A
                    // duplicate goes upstream now instead of waiting on it.
                    Some(guard) if parts.method == Method::GET => {
                        guard.resolve(None).await;
                        streamed
                    }
                    // Anything else is a generation (Vertex `:streamRawPredict`,
                    // `/v1/messages`): recorded for byte-identical duplicates,
                    // as on the routed path.
                    Some(guard) => record_for_dedup(streamed, guard).await,
                    None => streamed,
                });
            }

            tracing::debug!("Reading upstream response body for {}", url);
            let resp_bytes = match resp.bytes().await {
                Ok(b) => b,
                Err(e) => {
                    // A mid-body read failure must not be masked as an empty 2xx:
                    // that would resolve dedup waiters with an empty success buffer
                    // and hand the client a bogus empty body. Treat it exactly like
                    // the send() error path — fail both guards and return 502.
                    tracing::error!("Upstream body read error for {}: {}", url, e);
                    if let Some(guard) = primary_guard {
                        guard.resolve(None).await;
                    }
                    if let Some(guard) = request_dedup_guard.take() {
                        guard.resolve(None).await;
                    }
                    return Ok(Response::builder()
                        .status(502)
                        .body(full_body(Bytes::from(e.to_string())))
                        .unwrap());
                }
            };
            tracing::debug!("Got {} bytes from {}", resp_bytes.len(), url);

            if let Some(guard) = request_dedup_guard.take() {
                if status.is_success() {
                    let buf = Arc::new(BufferedResponse {
                        status: status.as_u16(),
                        headers: filter_response_headers(&upstream_headers),
                        body: resp_bytes.clone(),
                    });
                    guard.resolve(Some(buf)).await;
                } else {
                    guard.resolve(None).await;
                }
            }

            if let Some(guard) = primary_guard {
                if status.is_success() {
                    match serde_json::from_slice::<serde_json::Value>(&resp_bytes) {
                        Ok(json) => {
                            let token_file = save_token_cache(&body_str, &json).await;
                            guard.resolve(token_file).await;
                        }
                        Err(e) => {
                            warn!(
                                "Failed to parse Google OAuth JSON response: {} (body: {:?})",
                                e,
                                String::from_utf8_lossy(&resp_bytes)
                            );
                            guard.resolve(None).await;
                        }
                    }
                } else {
                    warn!(
                        "Google OAuth upstream returned status {}. Body: {}",
                        status,
                        String::from_utf8_lossy(&resp_bytes)
                    );

                    let is_invalid_grant = if status.as_u16() == 400 {
                        serde_json::from_slice::<serde_json::Value>(&resp_bytes)
                            .ok()
                            .and_then(|json| json.get("error")?.as_str().map(String::from))
                            .map(|e| e == "invalid_grant")
                            .unwrap_or(false)
                    } else {
                        false
                    };

                    if is_invalid_grant {
                        warn!("Detected invalid_grant — initiating automatic re-authentication");
                        match crate::reauth::handle_invalid_grant().await {
                            Some(reauth_result) => {
                                let token_file =
                                    save_token_cache(&body_str, &reauth_result.token_response_json)
                                        .await;
                                if let Some(ref tf) = token_file {
                                    info!("Re-auth succeeded. Returning fresh token to client.");
                                    let response = box_full(token_file_to_response(tf));
                                    guard.resolve(token_file).await;
                                    return Ok(response);
                                } else {
                                    warn!("Re-auth returned tokens but couldn't cache them. Returning original error.");
                                    guard.resolve(None).await;
                                }
                            }
                            None => {
                                warn!("Re-auth failed or timed out. Returning original error to client.");
                                guard.resolve(None).await;
                            }
                        }
                    } else {
                        guard.resolve(None).await;
                    }
                }
            }

            Ok(builder.body(full_body(resp_bytes)).unwrap())
        }
        Err(e) => {
            tracing::error!("Upstream error for {}: {}", url, e);
            if let Some(guard) = primary_guard {
                guard.resolve(None).await;
            }
            if let Some(guard) = request_dedup_guard.take() {
                guard.resolve(None).await;
            }
            Ok(Response::builder()
                .status(502)
                .body(full_body(Bytes::from(e.to_string())))
                .unwrap())
        }
    }
}

fn compress_gemini_body(
    body: Bytes,
    path: &str,
    compress: &crate::compress::CompressConfig,
) -> Bytes {
    if compress.providers.is_empty() {
        return body;
    }
    let provider = crate::compress::gemini_provider_from_path(path);
    if let Some(p) = provider {
        crate::compress::apply(body, &p, compress)
    } else {
        crate::compress::maybe_apply(body, compress)
    }
}

/// Async wrapper around [`compress_gemini_body`] — see
/// [`crate::compress::maybe_apply_async`] for rationale.
async fn compress_gemini_body_async(
    body: Bytes,
    path: String,
    compress: crate::compress::CompressConfig,
) -> Bytes {
    if compress.providers.is_empty() {
        return body;
    }
    let original_body = body.clone();
    match tokio::task::spawn_blocking(move || compress_gemini_body(body, &path, &compress)).await {
        Ok(res) => res,
        Err(_) => original_body,
    }
}

/// Async wrapper for compressing against an already-resolved provider — offloads
/// the CPU-bound `compress::apply` to the blocking thread pool, consistent with
/// `compress_gemini_body_async` and `compress::maybe_apply_async`. Used by the
/// Vertex AI path (provider from the URL) and the routed Anthropic path (provider
/// from the model, possibly via `[anthropic_model_map]`), both of which know the
/// provider without `compress` having to sniff it out of the body.
async fn compress_with_provider_async(
    body: Bytes,
    provider: String,
    compress: crate::compress::CompressConfig,
) -> Bytes {
    if compress.providers.is_empty() {
        return body;
    }
    let original_body = body.clone();
    match tokio::task::spawn_blocking(move || crate::compress::apply(body, &provider, &compress))
        .await
    {
        Ok(res) => res,
        Err(_) => original_body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://api.anthropic.com/v1/messages";

    /// The key's shape is contractual (wiki/request-dedup.md): exactly two
    /// whitespace-separated fields, then a newline, then the body. The routing
    /// namespace must ride inside the URL field, not add a field.
    #[test]
    fn dedup_key_keeps_the_canonical_two_field_layout() {
        let key = dedup_key(DedupMode::Forward, &Method::POST, URL, "{\"a\":1}");
        let (head, body) = key
            .split_once('\n')
            .expect("a newline separates the head from the body");
        assert_eq!(body, "{\"a\":1}");
        assert_eq!(
            head.split(' ').count(),
            2,
            "canonical layout is `method url`, got {head:?}"
        );
        let (method, url) = head.split_once(' ').unwrap();
        assert_eq!(method, "POST");
        assert_eq!(url, format!("{URL}#mode=forward"));
    }

    #[test]
    fn each_mode_gets_its_own_key() {
        let key = |mode| dedup_key(mode, &Method::POST, URL, "body");
        let forward = key(DedupMode::Forward);
        let gemini = key(DedupMode::RoutedGemini);
        let claude = key(DedupMode::RoutedClaude { betas: "" });
        assert_ne!(forward, gemini);
        assert_ne!(gemini, claude);
        assert_ne!(forward, claude);
    }

    /// The Claude-OAuth surface forwards the client's `anthropic-beta` values,
    /// which the body doesn't carry, so the same body under other betas gets
    /// its own entry, inside the same two-field layout.
    #[test]
    fn a_claude_key_carries_the_client_betas() {
        let key = |betas| {
            dedup_key(
                DedupMode::RoutedClaude { betas },
                &Method::POST,
                URL,
                "body",
            )
        };
        assert_eq!(key("0123456789abcdef"), key("0123456789abcdef"));
        assert_ne!(key("0123456789abcdef"), key("fedcba9876543210"));
        assert_ne!(key(""), key("0123456789abcdef"));
        assert_eq!(key(""), format!("POST {URL}#mode=routed-claude\nbody"));
        assert_eq!(
            key("0123456789abcdef"),
            format!("POST {URL}#mode=routed-claude&betas=0123456789abcdef\nbody")
        );
    }

    #[test]
    fn method_url_and_body_all_discriminate() {
        let base = dedup_key(DedupMode::Forward, &Method::POST, URL, "body");
        assert_ne!(base, dedup_key(DedupMode::Forward, &Method::GET, URL, "body"));
        assert_ne!(
            base,
            dedup_key(DedupMode::Forward, &Method::POST, "https://x/y", "body")
        );
        assert_ne!(base, dedup_key(DedupMode::Forward, &Method::POST, URL, "other"));
    }

    fn chat_body(model: &str) -> Vec<u8> {
        serde_json::json!({ "model": model, "messages": [] })
            .to_string()
            .into_bytes()
    }

    fn openai_provider(name: &str) -> crate::config::OpenAIProvider {
        crate::config::OpenAIProvider {
            name: name.to_string(),
            base_url: "https://example.invalid/v1".to_string(),
            ..Default::default()
        }
    }

    /// The origin `/v1/chat/completions` order is Gemini → Cline → `[[openai]]`,
    /// and Cline being always on must not move any request that routed before it
    /// existed.
    #[test]
    fn origin_chat_completions_order_is_gemini_then_cline_then_openai() {
        use ChatCompletionsRoute::*;
        let defaults = crate::config::ClineConfig::default();
        let permissive = crate::config::ClineConfig { serve_unprefixed: true, ..defaults.clone() };
        let providers = [openai_provider("opengateway")];
        let route = |model: &str, cline: &crate::config::ClineConfig| {
            origin_chat_completions_route(&chat_body(model), cline, &providers)
        };

        // 1. A Gemini prefix wins even when Cline would take any bare name.
        assert_eq!(route("gemini-cli/gemini-2.5-pro", &permissive), Gemini);
        // 2. The explicit prefix routes to Cline, stripped — with zero config.
        assert_eq!(
            route("cline/anthropic/claude-haiku-4.5", &defaults),
            Cline("anthropic/claude-haiku-4.5".into())
        );
        // 3. A configured `[[openai]]` name keeps its models: Cline doesn't steal,
        //    even when opted into bare names.
        assert_eq!(route("opengateway/minimax/minimax-m3", &permissive), OpenAI);
        // A bare name nobody else claims goes to Cline only when opted in …
        assert_eq!(route("z-ai/glm-5.3-flash", &permissive), Cline("z-ai/glm-5.3-flash".into()));
        // … and by default to the aggregator (which will reject it) — exactly
        // where it went before the Cline surface existed. This is the line that
        // keeps "always on" from silently spending a Cline account.
        assert_eq!(route("z-ai/glm-5.3-flash", &defaults), OpenAI);
    }

    #[test]
    fn websocket_upgrade_needs_both_headers_as_tokens() {
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.append(*k, v.parse().unwrap());
            }
            h
        };
        // What Claude Code's voice stream sends, and a token in a list.
        assert!(is_websocket_upgrade(&headers(&[
            ("connection", "Upgrade"),
            ("upgrade", "websocket")
        ])));
        assert!(is_websocket_upgrade(&headers(&[
            ("connection", "keep-alive, upgrade"),
            ("upgrade", "WebSocket")
        ])));
        // The token on a second `Connection` line.
        assert!(is_websocket_upgrade(&headers(&[
            ("connection", "keep-alive"),
            ("connection", "upgrade"),
            ("upgrade", "websocket")
        ])));
        // Either header alone, or another protocol, is an ordinary request.
        assert!(!is_websocket_upgrade(&headers(&[("upgrade", "websocket")])));
        assert!(!is_websocket_upgrade(&headers(&[("connection", "upgrade")])));
        assert!(!is_websocket_upgrade(&headers(&[
            ("connection", "upgrade"),
            ("upgrade", "h2c")
        ])));
        // A token, not a substring.
        assert!(!is_websocket_upgrade(&headers(&[
            ("connection", "upgraded"),
            ("upgrade", "websocket")
        ])));
    }

    #[test]
    fn intercepted_url_keeps_a_port_other_than_443() {
        let url = |authority| intercepted_url(&Authority::from_static(authority), "/a?b=1");
        assert_eq!(url("h.test:443"), "https://h.test/a?b=1");
        assert_eq!(url("h.test:8443"), "https://h.test:8443/a?b=1");
        assert_eq!(url("[::1]:8443"), "https://[::1]:8443/a?b=1");
    }

    #[test]
    fn websocket_direct_patterns_match_the_wss_url() {
        let patterns = vec!["wss://api.anthropic.com/api/ws/*".to_string()];
        let voice = "https://api.anthropic.com/api/ws/speech_to_text/voice_stream?language=en";
        assert!(dials_websocket_direct(&patterns, voice));
        // Another socket on the same host stays on `upstream_proxy`.
        assert!(!dials_websocket_direct(
            &patterns,
            "https://api.anthropic.com/v1/socket"
        ));
        // Patterns name the `wss://` address the client dialed, not our `https://` form.
        let https = vec!["https://api.anthropic.com/api/ws/*".to_string()];
        assert!(!dials_websocket_direct(&https, voice));
        assert!(!dials_websocket_direct(&[], voice));
    }

    /// Sends a handshake, then `frames`, through `tunnel_websocket`, served by
    /// hyper as in the MITM branch. The upstream answers with `reply`, echoes
    /// four bytes if that was a `101`, and hangs up. Returns what the client got,
    /// up to and including `until`.
    async fn through_tunnel(reply: &'static str, frames: &str, until: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/ws", upstream.local_addr().unwrap());
        tokio::spawn(async move {
            // A loop, so a followed redirect would get an answer too.
            while let Ok((mut socket, _)) = upstream.accept().await {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.unwrap());
                }
                socket.write_all(reply.as_bytes()).await.unwrap();
                if reply.starts_with("HTTP/1.1 101") {
                    let mut frame = [0; 4];
                    socket.read_exact(&mut frame).await.unwrap();
                    socket.write_all(&frame).await.unwrap();
                }
            }
        });

        let clients = Arc::new(WsClients::for_tests());
        let (mut client, server) = tokio::io::duplex(4096);
        tokio::spawn(
            http1::Builder::new()
                .serve_connection(
                    TokioIo::new(server),
                    service_fn(move |req: Request<Incoming>| {
                        let (url, clients) = (url.clone(), clients.clone());
                        async move {
                            let mut req = req.map(|_| ());
                            Ok::<_, hyper::Error>(tunnel_websocket(&mut req, &url, &clients).await)
                        }
                    }),
                )
                .with_upgrades(),
        );
        let handshake = "GET /ws HTTP/1.1\r\nHost: ws.test\r\nConnection: Upgrade\r\n\
                         Upgrade: websocket\r\n\r\n";
        client.write_all(handshake.as_bytes()).await.unwrap();
        client.write_all(frames.as_bytes()).await.unwrap();

        let mut got = String::new();
        while !got.contains(until) {
            match client.read_u8().await {
                Ok(byte) => got.push(byte as char),
                Err(_) => break,
            }
        }
        got
    }

    #[tokio::test]
    async fn websocket_tunnel_joins_both_ends_after_the_101() {
        let reply = "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\
                     Upgrade: websocket\r\nSec-WebSocket-Accept: from-server\r\n\r\n";
        let got = through_tunnel(reply, "ping", "ping").await;
        assert!(got.starts_with("HTTP/1.1 101"), "{got}");
        assert!(got.contains("from-server"), "{got}");
        assert!(got.ends_with("\r\n\r\nping"), "{got}");
    }

    #[tokio::test]
    async fn websocket_refusals_reach_the_client_as_sent() {
        let refused = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 6\r\n\r\nno key";
        let got = through_tunnel(refused, "", "no key").await;
        assert!(got.starts_with("HTTP/1.1 401"), "{got}");
        assert!(got.ends_with("no key"), "{got}");
        // A redirect is relayed, not followed.
        let moved = "HTTP/1.1 302 Found\r\nLocation: /else\r\nContent-Length: 0\r\n\r\n";
        let got = through_tunnel(moved, "", "\r\n\r\n").await;
        assert!(got.starts_with("HTTP/1.1 302"), "{got}");
        // A body cut short is a 502, not the upstream's status with nothing in it.
        let cut = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 99\r\n\r\nno";
        let got = through_tunnel(cut, "", "\r\n\r\n").await;
        assert!(got.starts_with("HTTP/1.1 502"), "{got}");
    }
}
