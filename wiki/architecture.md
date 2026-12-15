# Claude Proxy Architecture

## Overview
`claude-proxy` is a local, Rust-based MITM (Man-in-the-Middle) HTTPS proxy specifically designed to intercept and optimize traffic for the `claude` CLI. It reduces unnecessary Vertex AI resource consumption ("heat-up" requests) and caches Google OAuth tokens to minimize latency and redundant token generation.

## Core Components

The application is structured into four primary modules:

1. **`main.rs`**: Application entry point, orchestrating configuration loading, certificate initialization, and spawning the async Tokio-based proxy server.
2. **`config.rs`**: Configuration management, reading from environment variables (e.g., `HTTPS_PROXY`) or falling back to a local `config.toml`.
3. **`certs.rs`**: Certificate generation and management using `rcgen` and `rustls`, handling the creation of the local Root CA and dynamic leaf certificates for intercepted domains.
4. **`proxy.rs`**: The core HTTP/HTTPS proxy engine built on `hyper` and `reqwest`. Handles `CONNECT` upgrades, TLS termination, and request routing.
5. **`interceptors.rs`**: The business logic for modifying specific API flows (Google OAuth and Vertex AI).

## Architectural Flow

### 1. Interception and TLS Termination
- The proxy listens on `127.0.0.1:7777`.
- When the `claude` CLI sends an HTTPS request (e.g., to `oauth2.googleapis.com`), it first sends an HTTP `CONNECT` request to the proxy.
- **`proxy::handle_connect`**: The proxy intercepts the `CONNECT` request, dynamically generates a TLS leaf certificate signed by the local Root CA (`~/.config/claude-proxy/ca.crt`), and terminates the TLS connection.
- The decrypted HTTP request is then routed to `handle_intercepted_request`.
- **Exception, `no_mitm_hosts`**: a `CONNECT` whose host matches an entry (`*`/`?` wildcards, as in Map Local) skips all of the above. `proxy::relay_tunnel` dials the host directly (not through `upstream_proxy`) and copies bytes both ways, so the client's TLS session runs end to end with the real server and nothing in section 2 applies to it.

### 2. Request Routing & Interception Logic
Within `handle_intercepted_request`, traffic is evaluated in this order: **Map Local → WebSocket tunnel → Gemini → Anthropic → Claude-OAuth → Google OAuth caching → Vertex AI heat-up → request dedup → upstream forward.** A hit at any stage short-circuits the rest. The API-surface stages are gated by host and by the body's `model` — see [gemini-providers.md](gemini-providers.md) and [claude-oauth.md](claude-oauth.md); the stages below them are the `interceptors.rs` rules documented here.

The plain-HTTP (origin) branch of `handle_request` runs **Map Local → voice WebSocket → Gemini → (Claude-OAuth → Anthropic) → OpenAI**. The voice WebSocket is one path, `/claude_code/speech_to_text/voice_stream`, served with the Claude Code credential through `tunnel_websocket` (see [claude-oauth.md](claude-oauth.md#voice-streaming)). Note the inverted pair: inside the `/v1/messages` block Claude-OAuth is checked *before* `gemini::anthropic::try_handle`, because that handler serves every `/v1/messages` POST (404-ing an unroutable model) rather than declining, and would otherwise shadow the Claude-OAuth surface entirely. Don't reorder it.

Around that branch the listener adds CORS (`cors.rs`), so browser pages on any origin can use origin mode: it answers a preflight before Map Local, and gives every other plain-HTTP reply `Access-Control-Allow-Origin: *` unless a Map Local rule already set one. CONNECT replies and the MITM branch are left alone.

#### A. Map Local (runs first)
- **Trigger**: any `[[map_local]]` rule in `config.toml` whose URL pattern (fnmatch-style wildcards) and optional method match the request.
- **Effect**: returns a fixed response (inline `body`, local `file`, or empty) and bypasses every later interceptor — including upstream forwarding. Also runs in the plain-HTTP branch of `handle_request`; that's the only reason non-CONNECT is accepted at all.
- **Detail**: see [map-local.md](map-local.md) — config schema, wildcard semantics, specificity tiebreaker, Content-Type defaulting matrix, error envelope, and the canonical verification cases.

#### A2. WebSocket tunnel
- **Trigger**: a WebSocket opening handshake (`Connection: upgrade` + `Upgrade: websocket`, matched as tokens), e.g. Claude Code's voice dictation at `wss://api.anthropic.com/api/ws/speech_to_text/voice_stream`.
- **Logic (`tunnel_websocket`)**: the handshake is replayed upstream on a dedicated `http1_only()` client (an upgrade can't ride h2, which the forwarding client would negotiate), through `upstream_proxy` like any forward. A URL matching a `no_mitm_websockets` pattern (matched in its `wss://` form, `*`/`?` wildcards) uses a second `http1_only()` client built with `no_proxy()` instead, so it skips the chained proxy; that one validates certificates, since nothing sits between it and the server. On `101` the client gets the server's handshake headers and the two connections are joined with `copy_bidirectional`; frames are never parsed. Any other status (a 401, a 426, a redirect, which is not followed) is returned to the client as the server sent it; one whose body is cut short is a 502, as on the forward path.
- **Placement**: after Map Local, before everything that forwards. The forward path would buffer the `101` as an empty reply with no connection behind it.

#### B. Google OAuth Token Caching
- **Trigger**: `POST https://oauth2.googleapis.com/token`
- **Logic (`handle_token_request`)**:
  - The proxy reads the request body (containing the refresh token).
  - It checks for a cached token on disk at `~/.config/gcloud/application_default_credentials_access_token.json`.
  - **Disk Cache Hit**: If the cached token matches the request body and is not expired (`expires_on > now`), it calculates `expires_in` dynamically and returns a `200 OK` JSON response directly to the CLI, bypassing the network.
  - **In-Flight Promise Cache**: If multiple requests for the exact same token payload hit the proxy concurrently (before the first one writes to disk), the proxy uses a global Tokio `Mutex<HashMap>` to deduplicate them. The secondary requests subscribe to a `broadcast::channel` and pause execution until the primary request resolves.
  - **Cache Miss**: The primary request is forwarded upstream to Google. Upon a successful HTTP response:
    - The JSON payload is parsed.
    - An `expires_on` timestamp is calculated as `now + expires_in * 1000`.
    - The full token payload, including the original request body, is serialized and saved to `~/.config/gcloud/application_default_credentials_access_token.json` (`save_token_cache`).
    - The newly fetched token is broadcasted (`resolve_token_promise`) to any suspended secondary requests, allowing them to return immediately without hitting the network.

#### C. Vertex AI Heat-Up Blocking
- **Trigger**: `POST https://aiplatform.googleapis.com/.../models/claude-*:rawPredict`
- **Logic (`handle_vertex_heatup`)**:
  - The proxy inspects the JSON payload.
  - If the request is a single "user" message containing only `"."` with `max_tokens: 1`, it is identified as a "heat-up" request.
  - The proxy generates a mock Vertex AI JSON response (e.g., `text: "Hello"`) with a randomly generated Vertex-style ID (`msg_vrtx_...`).
  - This mock response is returned immediately, preventing the burn of Vertex AI resources.

#### D. Request Dedup
See [request-dedup.md](request-dedup.md) for the in-flight dedup machinery (`BufferedResponse`, `REQUEST_PROMISES`, `RequestPrimaryGuard`). Heat-up and Map Local must short-circuit before this stage so synthetic-response candidates don't inflate the in-flight set.

#### E. Upstream Forwarding
- **Trigger**: Any request not matching the interceptor rules.
- **Logic**: The request is forwarded to its original destination using a `reqwest::Client`.
- **Upstream Proxy Support**: If configured (via `HTTPS_PROXY` or `config.toml`), `reqwest` routes traffic through an external proxy (like Proxyman). The client is configured with `.danger_accept_invalid_certs(true)` to gracefully handle upstream MITM proxies without SSL verification errors.
- **Streaming**: a `text/event-stream` response is piped through as it arrives (`stream_passthrough`); anything else is buffered. How a streamed response interacts with dedup is in [request-dedup.md](request-dedup.md#forwarded-event-streams).

## Configuration & Environment

- **`config.toml`**: Supports the following fields:
  - `upstream_proxy`: Route upstream traffic through another proxy (e.g., `"http://127.0.0.1:9090"`).
  - `no_mitm_hosts` (optional list): Hosts relayed as an opaque tunnel instead of being intercepted. See the exception under section 1.
  - `no_mitm_websockets` (optional list): `wss://` URL patterns whose WebSocket is dialed directly rather than through `upstream_proxy`. TLS is still terminated (the URL is only visible inside it). See "A2. WebSocket tunnel".
  - `ca_cert_path` / `ca_key_path` (optional, must be set together): Use a user-supplied PEM CA cert+key instead of the auto-generated one. Both must point to PEM-encoded files. Tilde expansion is supported. If only one is set, the proxy exits with an error at startup.
  - `[[map_local]]` (zero or more): Map a wildcard URL + optional method to a fixed response (inline `body`, local `file`, or empty). See section "A. Map Local" above and the example config in [README.md](../README.md). Tilde expansion is applied to `file` at config load.
- **CA loading precedence** (`certs::get_or_create_ca`):
  1. User-supplied pair from `config.toml` (`ca_cert_path` + `ca_key_path`) — loaded via `CertificateParams::from_ca_cert_pem`.
  2. Managed CA on disk at `~/.config/claude-proxy/ca.{crt,key}` — same load path.
  3. Generate a new CA cert (saved to the managed path for future restarts).
- **Auto-generated CA extensions**: The CA cert includes `CN=Claude Proxy CA`, `O=Claude Proxy`, `basicConstraints=CA:TRUE`, and `keyUsage=keyCertSign,cRLSign,digitalSignature` — required by strict validators (e.g., macOS Security.framework / libcurl / cargo).
- **Environment Variables**:
  - `NODE_EXTRA_CA_CERTS`: Used by the `claude` CLI (Node.js) to trust the proxy's CA (`~/.config/claude-proxy/ca.crt` or the user-supplied cert).
  - `NODE_TLS_REJECT_UNAUTHORIZED=0`: Alternative to bypass CLI cert validation.
  - `CARGO_HTTP_CAINFO`: Set to the proxy CA cert so `cargo` accepts MITM leaf certs.

## Security Considerations
- The Root CA key (`ca.key`) is stored locally in `~/.config/claude-proxy/` and is used solely for dynamic cert generation during the proxy session.
- Upstream SSL verification is disabled to support chaining with external debugging proxies (e.g., Proxyman), which is safe in this controlled local development environment.