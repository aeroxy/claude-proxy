//! Claude subscription passthrough: serve `POST /v1/messages` (+
//! `/count_tokens`) against the **real** Anthropic API using the Claude Code
//! OAuth credential from the macOS Keychain.
//!
//! This is a near-pure pipe, like [`crate::openai`] and unlike the Gemini
//! surfaces — Anthropic in, Anthropic out, no format translation. The work is
//! all in the two layers beside it: [`creds`] (Keychain read + refresh) and
//! [`disguise`] (making the request look like `claude-cli`, which Anthropic
//! requires before it will honor an OAuth credential for inference).
//!
//! Routing, by transport:
//!
//! - **Origin** (`ANTHROPIC_BASE_URL=http://127.0.0.1:7777`): the model may
//!   carry the `claude-oauth/` prefix, and with `serve_unprefixed = true`
//!   (default) plain real model names are served too — a client pointing at us
//!   wants us to serve it. Models the Gemini surface would claim are left to it.
//! - **MITM** of `api.anthropic.com`: **only** the explicit prefix routes here.
//!   Everything else falls through to the real API untouched, so the normal
//!   `claude` CLI is never hijacked — same safety crux as
//!   [`crate::gemini::anthropic`]'s gate.
//!
//! [`voice`] serves the CLI's voice dictation socket with the same credential,
//! origin mode only.
//!
//! Dedup: registered by the caller in `REQUEST_PROMISES` exactly like the routed
//! Gemini-Anthropic path, since this early-returns past the shared dedup block.

pub mod creds;
pub mod disguise;
pub mod voice;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use hyper::body::Bytes;
use hyper::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};
use tracing::{info, warn};

use crate::config::ClaudeOAuthConfig;
use crate::oauth_util::token_failure;
use crate::proxy::{full_body, stream_passthrough, ProxyBody};

/// Base URL of the real Anthropic API — where this surface forwards to.
const UPSTREAM_BASE: &str = "https://api.anthropic.com";

/// Response headers worth returning to the client: rate-limit state (SDKs use it
/// to back off), the upstream request id (support/debugging), and `retry-after`.
/// Everything else — including framing headers — is dropped and re-synthesized.
fn forwardable_response_header(name: &str) -> bool {
    name.starts_with("anthropic-ratelimit-")
        || matches!(
            name,
            "request-id" | "retry-after" | "anthropic-organization-id" | "x-should-retry"
        )
}

/// Upstream `request-id` of the last `/v1/messages` call per session, feeding the
/// next call's `cc_prev_req`. In-memory only: a fresh process (like a fresh
/// conversation) has no previous request, and the billing block then omits the
/// field. Only generation calls are recorded — a `count_tokens` id is not what
/// the CLI chains.
static PREV_REQUEST_IDS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Ceiling on remembered sessions. The daemon runs for months and every Claude
/// Code conversation is a new session id, so the map only ever grows; a client
/// minting a fresh id per request would grow it per request. At the cap the map
/// is cleared rather than LRU-evicted: the value is one cosmetic billing field,
/// and forgetting it costs exactly one `cc_prev_req`-less request per session.
const MAX_REMEMBERED_SESSIONS: usize = 4096;

fn prev_request_id(session: &str) -> Option<String> {
    PREV_REQUEST_IDS.lock().ok()?.get(session).cloned()
}

fn record_request_id(session: &str, headers: &reqwest::header::HeaderMap) {
    let id = headers.get("request-id").and_then(|v| v.to_str().ok());
    if let Ok(mut map) = PREV_REQUEST_IDS.lock() {
        record(&mut map, session, id);
    }
}

/// Record this response's id as the session's previous request — or, when the
/// response carried none (a CDN error page, say), **forget** the session's entry:
/// the id we held is no longer the previous request, and chaining it would be
/// exactly the faked `cc_prev_req` the billing block otherwise omits.
fn record(map: &mut HashMap<String, String>, session: &str, id: Option<&str>) {
    match id {
        Some(id) => remember(map, session, id),
        None => {
            map.remove(session);
        }
    }
}

/// Insert under [`MAX_REMEMBERED_SESSIONS`]; see the constant for the policy.
/// A session id is a UUID from the CLI (36 bytes); one far longer is a client
/// stuffing the header, and is simply not remembered rather than stored.
fn remember(map: &mut HashMap<String, String>, session: &str, id: &str) {
    const MAX_SESSION_ID_LEN: usize = 128;
    if session.len() > MAX_SESSION_ID_LEN {
        return;
    }
    if !map.contains_key(session) && map.len() >= MAX_REMEMBERED_SESSIONS {
        map.clear();
    }
    map.insert(session.to_string(), id.to_string());
}

/// The body's `model`, or `""`.
fn model_of(body: &[u8]) -> String {
    #[derive(serde::Deserialize)]
    struct ModelQuery {
        model: String,
    }
    serde_json::from_slice::<ModelQuery>(body)
        .map(|q| q.model)
        .unwrap_or_default()
}

/// Whether this request belongs to us.
///
/// `allow_unprefixed` is the transport difference: `true` on the origin branch
/// (where `serve_unprefixed` decides), always `false` over MITM so unprefixed
/// traffic reaches the real Anthropic API.
///
/// A model the Gemini-Anthropic surface would serve is never claimed here, so
/// adding this surface can't change where existing traffic goes.
pub fn routes(
    body: &[u8],
    cfg: &ClaudeOAuthConfig,
    gemini_model_map: &HashMap<String, String>,
    allow_unprefixed: bool,
) -> bool {
    let model = model_of(body);
    if model.is_empty() {
        return false;
    }
    if model.starts_with(&format!("{}/", cfg.prefix)) {
        return true;
    }
    if !allow_unprefixed || !cfg.serve_unprefixed {
        return false;
    }
    crate::gemini::anthropic::resolve_provider_model(&model, gemini_model_map).is_none()
}

/// Handle a `/v1/messages` (or `/count_tokens`) request against the real
/// Anthropic API. Returns `None` only when the path isn't ours — routing is the
/// caller's gate ([`routes`]).
pub async fn try_handle(
    method: &Method,
    path: &str,
    body: Bytes,
    client: &reqwest::Client,
    cfg: &ClaudeOAuthConfig,
    client_headers: &HeaderMap,
) -> Option<Response<ProxyBody>> {
    let path_only = path.split('?').next().unwrap_or(path);
    if !crate::gemini::anthropic::is_messages_path(path_only) {
        return None;
    }

    if method != Method::POST {
        return Some(error_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "Only POST is supported",
            "invalid_request_error",
        ));
    }

    Some(handle(path_only, heal_transcript(body), client, cfg, client_headers).await)
}

/// Strip the assistant content blocks an earlier gemini→claude translation wrote
/// into the transcript that the real Anthropic API rejects outright — empty
/// `text` blocks and signature-less `thinking` blocks.
///
/// This surface's upstream *is* the real Anthropic API, so the poison is exactly
/// as fatal here as on the unrouted fall-through in [`crate::proxy`], and reached
/// the same way: a Claude Code session that switches between a provider-backed
/// model and `claude-oauth/…` resends the poisoned turns forever. Both scrubbers
/// substring-pre-check and return `None` unless a block was actually removed, so
/// a healthy body is handed on unchanged. (Compression stays skipped on this
/// path — that mangles content the client meant to send; this only removes blocks
/// the API would refuse.)
fn heal_transcript(mut body: Bytes) -> Bytes {
    if let Some(scrubbed) = crate::gemini::anthropic::scrub_empty_text_blocks(&body) {
        info!("claude-oauth: scrubbed empty assistant text block(s) from the request body");
        body = Bytes::from(scrubbed);
    }
    if let Some(scrubbed) = crate::gemini::anthropic::scrub_unsigned_thinking_blocks(&body) {
        info!("claude-oauth: scrubbed unsigned assistant thinking block(s) from the request body");
        body = Bytes::from(scrubbed);
    }
    body
}

/// Fields `POST /v1/messages/count_tokens` accepts. Its schema is strict —
/// anything else fails with `Extra inputs are not permitted` — so on that route
/// the body is reduced to this set instead of being decorated like a real
/// generation request.
const COUNT_TOKENS_FIELDS: &[&str] = &[
    "model",
    "messages",
    "system",
    "tools",
    "tool_choice",
    "thinking",
    "mcp_servers",
];

/// Build the disguised upstream payload: real model name, CLI-shaped `system`,
/// cosmetic fields, config injections, and a fast-mode `speed` dropped unless
/// configured ([`disguise::strip_fast_mode`]). Returns the serialized body plus
/// the stream flag and the model we're sending, for logging.
///
/// `session` and `prompt_id` are derived once by the caller and shared with the
/// `x-claude-code-session-id` and `x-claude-code-prompt-id` headers, so the body
/// and the headers can't disagree.
fn build_payload(
    req: &mut Value,
    cfg: &ClaudeOAuthConfig,
    session: &str,
    prompt_id: &str,
    count_tokens: bool,
) -> Result<(Vec<u8>, bool, String), Response<ProxyBody>> {
    let model_full = req
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or_default()
        .to_string();
    let model = disguise::resolve_model(&model_full, cfg);
    req["model"] = json!(model.clone());

    let stream = req.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);

    let prev_req = prev_request_id(session);

    // count_tokens still needs the system-prompt disguise (the OAuth gate applies
    // to every route), but none of the cosmetic decoration — and it rejects even
    // the fields a client may legitimately have sent, so trim to the schema.
    if count_tokens {
        if let Some(obj) = req.as_object_mut() {
            obj.retain(|key, _| COUNT_TOKENS_FIELDS.contains(&key.as_str()));
        }
        disguise::normalize_system(req, cfg, prompt_id, prev_req.as_deref());
        return Ok((serialize_payload(req)?, false, model));
    }

    disguise::normalize_system(req, cfg, prompt_id, prev_req.as_deref());
    disguise::apply_metadata(req, session, creds::account_uuid().as_deref());
    disguise::apply_cosmetic_fields(req);
    disguise::apply_inject(req, cfg);
    // After the injections, so an injected `speed` meets the same rule.
    if let Some(speed) = disguise::strip_fast_mode(req, cfg) {
        warn!(
            "claude-oauth: dropped `speed: {}` from the body: fast mode bills beyond the \
             subscription, so this request runs at standard speed. List a `fast-mode-*` beta in \
             `[claude_oauth] betas` to allow it.",
            speed
        );
    }
    if disguise::ensure_max_tokens(req) {
        info!(
            "claude-oauth: client sent no max_tokens; substituting a default for {}",
            model
        );
    }

    Ok((serialize_payload(req)?, stream, model))
}

/// Serialize the disguised body, surfacing a failure instead of POSTing nothing.
///
/// Serializing a `Value` that we assembled ourselves shouldn't fail, but
/// `unwrap_or_default()` here would send an **empty body** upstream and surface as
/// a baffling Anthropic 400 about missing fields. A 500 naming the real cause is
/// worth the branch.
fn serialize_payload(req: &Value) -> Result<Vec<u8>, Response<ProxyBody>> {
    serde_json::to_vec(req).map_err(|e| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("Failed to serialize the upstream request body: {e}"),
            "api_error",
        )
    })
}

/// Every `anthropic-beta` value the client sent. Repeated header lines are one
/// comma-separated list, so all of them count, not just the first. A line with a
/// byte outside ASCII is decoded lossily, not skipped: skipping would drop every
/// beta on it and serve a request the API refuses direct.
fn client_betas(headers: &HeaderMap) -> Vec<Cow<'_, str>> {
    headers
        .get_all("anthropic-beta")
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()))
        .collect()
}

/// The client's `anthropic-beta` lines as a short digest, for the dedup key
/// (`proxy::dedup_key`). This surface forwards them and the body doesn't carry
/// them, so the same body under other betas can be answered differently, or
/// refused, and must not share a response. A digest, so whatever a client
/// writes there can't change the key's layout. Empty when it sent none.
pub fn dedup_betas(headers: &HeaderMap) -> String {
    let lines = client_betas(headers);
    if lines.is_empty() {
        return String::new();
    }
    // Header values can't hold a newline, so the join can't make two lists equal.
    disguise::hex_digest(&lines.join("\n"), 16)
}

/// Apply the header disguise to an outgoing request builder. `token` is the
/// Bearer credential; the client's own auth headers never reach upstream.
/// `betas` is the merged `anthropic-beta` value ([`disguise::merge_betas`]).
fn apply_headers(
    mut builder: reqwest::RequestBuilder,
    token: &str,
    cfg: &ClaudeOAuthConfig,
    session: &str,
    prompt_id: &str,
    betas: &str,
) -> reqwest::RequestBuilder {
    // Allowlist, not denylist: we send exactly this set, so a calling SDK can't
    // leak its own fingerprint (or an `x-api-key` that would outrank our Bearer).
    // `accept` is the SDK's fixed default even for a stream — the API streams on
    // the body's `stream`. `x-claude-code-request-class` and
    // `x-claude-1p-request-class` are the CLI's request-class hints against
    // api.anthropic.com; every caller here is a main turn.
    // `x-claude-code-prompt-id` repeats the billing block's `cc_prompt_id`.
    builder = builder
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-dangerous-direct-browser-access", "true")
        .header("x-app", "cli")
        .header("user-agent", disguise::user_agent(cfg))
        .header("x-claude-code-session-id", session)
        .header("x-claude-code-prompt-id", prompt_id)
        .header("x-claude-code-request-class", "main")
        .header("x-claude-1p-request-class", "main")
        .header("x-client-request-id", uuid::Uuid::new_v4().to_string())
        .header("anthropic-beta", betas);
    for (name, value) in disguise::STAINLESS_HEADERS {
        builder = builder.header(*name, *value);
    }
    builder
}

async fn handle(
    path: &str,
    body: Bytes,
    client: &reqwest::Client,
    cfg: &ClaudeOAuthConfig,
    client_headers: &HeaderMap,
) -> Response<ProxyBody> {
    let mut req: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        Ok(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "Invalid request body: expected a JSON object",
                "invalid_request_error",
            )
        }
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &format!("Invalid JSON: {e}"),
                "invalid_request_error",
            )
        }
    };

    let session = disguise::session_id(
        &req,
        client_headers
            .get("x-claude-code-session-id")
            .and_then(|v| v.to_str().ok()),
    );
    let prompt = disguise::prompt_id(
        &req,
        &session,
        client_headers
            .get("x-claude-code-prompt-id")
            .and_then(|v| v.to_str().ok()),
    );
    let count_tokens = path.ends_with("/count_tokens");
    let (payload, stream, model) =
        match build_payload(&mut req, cfg, &session, &prompt, count_tokens) {
            Ok(built) => built,
            Err(resp) => return resp,
        };

    // `?beta=true` is what the CLI sends on this route.
    let url = format!("{UPSTREAM_BASE}{path}?beta=true");

    let mut token = match creds::ensure_fresh(cfg.write_back, None).await {
        Ok(t) => t,
        Err(e) => {
            let (status, kind) = token_failure(&e);
            return error_response(status, &format!("Claude credential unavailable: {e}"), kind);
        }
    };

    info!(
        "claude-oauth: {} -> api.anthropic.com model={} (stream={})",
        path, model, stream
    );

    // Merged once, outside `send`, which runs twice on the 401 retry.
    let lines = client_betas(client_headers);
    let (betas, refused) = disguise::merge_betas(cfg, lines.iter().map(|l| l.as_ref()));
    if !refused.is_empty() {
        warn!(
            "claude-oauth: not forwarding client beta(s) [{}]: they can spend beyond the \
             subscription. List the exact value in `[claude_oauth] betas` to allow it.",
            refused.join(", ")
        );
    }

    // The upstream POST reuses the proxy's shared client on purpose: it keeps
    // `upstream_proxy` chaining (Proxyman) working, and api.anthropic.com isn't
    // us, so there's no loop. Only the *token refresh* needs `no_proxy()`.
    let send = |token: &str| {
        apply_headers(client.post(&url), token, cfg, &session, &prompt, &betas)
            .body(payload.clone())
            .send()
    };

    let mut resp = match send(&token).await {
        Ok(r) => r,
        Err(e) => {
            warn!("claude-oauth: upstream request failed: {}", e);
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("Upstream error: {e}"),
                "api_error",
            );
        }
    };

    // A 401 on a token we believed was fresh means the stored one was revoked or
    // rotated out from under us (the real CLI refreshing is enough to do it).
    // Retry once. Passing the *rejected* token is what lets `ensure_fresh` tell
    // "the store still holds the bad token, so refresh" apart from "someone
    // already replaced it, use theirs" — without it, a token another process
    // rotated in before this request even started would still cost a refresh.
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        info!("claude-oauth: upstream 401; refreshing the token and retrying once");
        // Bound the borrow of `token` to this statement so the arm below can
        // reassign it.
        let refreshed = creds::ensure_fresh(cfg.write_back, Some(&token)).await;
        match refreshed {
            Ok(fresh) => {
                token = fresh;
                match send(&token).await {
                    Ok(r) => resp = r,
                    Err(e) => {
                        return error_response(
                            StatusCode::BAD_GATEWAY,
                            &format!("Upstream error after token refresh: {e}"),
                            "api_error",
                        )
                    }
                }
            }
            Err(e) => {
                let (status, kind) = token_failure(&e);
                return error_response(
                    status,
                    &format!("Token refresh after 401 failed: {e}"),
                    kind,
                );
            }
        }
    }

    let status = resp.status();
    let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if !count_tokens {
        record_request_id(&session, resp.headers());
    }
    let passthrough_headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter(|(k, _)| forwardable_response_header(k.as_str()))
        .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str().to_string(), v.to_string())))
        .collect();

    if !status.is_success() {
        let upstream_is_json = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("json"));
        let raw = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                return error_response(
                    StatusCode::BAD_GATEWAY,
                    &format!("Failed to read upstream error body: {e}"),
                    "api_error",
                )
            }
        };
        let text = String::from_utf8_lossy(&raw);
        warn!("claude-oauth: upstream {} for {}: {}", status, model, text);
        // The one failure mode specific to this surface: the credential is fine
        // but Anthropic didn't accept the request as Claude Code traffic.
        if (status.as_u16() == 401 || status.as_u16() == 403) && text.contains("Claude Code") {
            warn!(
                "claude-oauth: upstream rejected the request as non-Claude-Code traffic. The \
                 system-prompt disguise may be stale — check `[claude_oauth] cli_version` and that \
                 the identity block is still block 1 of `system`."
            );
        }
        if upstream_is_json {
            return json_with_headers(code, raw.to_vec(), &passthrough_headers);
        }
        return error_response(
            code,
            &format!("Upstream returned a non-JSON {} response", status.as_u16()),
            upstream_error_type(code),
        );
    }

    if stream {
        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-cache");
        for (k, v) in &passthrough_headers {
            builder = builder.header(k, v);
        }
        return builder
            .body(stream_passthrough(resp))
            .unwrap_or_else(|_| Response::new(full_body(Bytes::new())));
    }

    let raw = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("Failed to read upstream response body: {e}"),
                "api_error",
            )
        }
    };
    json_with_headers(code, raw.to_vec(), &passthrough_headers)
}

/// Map an upstream HTTP status to an Anthropic error `type`.
fn upstream_error_type(code: StatusCode) -> &'static str {
    match code.as_u16() {
        400 => "invalid_request_error",
        401 | 403 => "authentication_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

fn json_with_headers(
    status: StatusCode,
    body: Vec<u8>,
    headers: &[(String, String)],
) -> Response<ProxyBody> {
    let bytes = Bytes::from(body);
    let mut builder = Response::builder()
        .status(status)
        .header("content-type", "application/json");
    for (k, v) in headers {
        builder = builder.header(k, v);
    }
    builder
        .body(full_body(bytes.clone()))
        .unwrap_or_else(|_| Response::new(full_body(bytes)))
}

/// Anthropic error envelope: `{"type":"error","error":{"type":…,"message":…}}`.
fn error_response(status: StatusCode, message: &str, atype: &str) -> Response<ProxyBody> {
    warn!(
        "claude-oauth request failed [{} {}]: {}",
        status.as_u16(),
        atype,
        message
    );
    let body = json!({
        "type": "error",
        "error": { "type": atype, "message": message },
    });
    json_with_headers(status, body.to_string().into_bytes(), &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ClaudeOAuthConfig {
        ClaudeOAuthConfig::default()
    }

    fn body(model: &str) -> Vec<u8> {
        json!({"model": model, "messages": []}).to_string().into_bytes()
    }

    const PROMPT: &str = "931ee6a5-aadc-40ca-830a-28b845e88e15";

    #[test]
    fn prefixed_model_routes_on_both_transports() {
        let map = HashMap::new();
        assert!(routes(&body("claude-oauth/claude-opus-5"), &cfg(), &map, false));
        assert!(routes(&body("claude-oauth/claude-opus-5"), &cfg(), &map, true));
    }

    #[test]
    fn unprefixed_model_never_routes_over_mitm() {
        // The safety crux: the real `claude` CLI must reach the real API.
        assert!(!routes(&body("claude-opus-5"), &cfg(), &HashMap::new(), false));
    }

    #[test]
    fn unprefixed_model_routes_on_origin_by_default() {
        assert!(routes(&body("claude-opus-5"), &cfg(), &HashMap::new(), true));
    }

    #[test]
    fn serve_unprefixed_false_requires_the_prefix_everywhere() {
        let mut c = cfg();
        c.serve_unprefixed = false;
        assert!(!routes(&body("claude-opus-5"), &c, &HashMap::new(), true));
        assert!(routes(&body("claude-oauth/claude-opus-5"), &c, &HashMap::new(), true));
    }

    #[test]
    fn gemini_traffic_is_never_stolen() {
        let map = HashMap::new();
        assert!(!routes(&body("gemini-cli/gemini-3.5-flash"), &cfg(), &map, true));
        // ...including a model redirected by [anthropic_model_map].
        let mut mapped = HashMap::new();
        mapped.insert("claude-sonnet-5".to_string(), "gemini-cli/x".to_string());
        assert!(!routes(&body("claude-sonnet-5"), &cfg(), &mapped, true));
    }

    #[test]
    fn missing_or_unparseable_model_does_not_route() {
        assert!(!routes(b"{}", &cfg(), &HashMap::new(), true));
        assert!(!routes(b"not json", &cfg(), &HashMap::new(), true));
        assert!(!routes(&body(""), &cfg(), &HashMap::new(), true));
    }

    #[test]
    fn payload_keeps_the_client_prompt_and_strips_the_prefix() {
        let mut req = json!({
            "model": "claude-oauth/claude-opus-5",
            "system": "You are a pirate.",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 100,
        });
        let Ok((payload, stream, model)) = build_payload(&mut req, &cfg(), "sess-1", PROMPT, false)
        else {
            panic!("a hand-built body must serialize");
        };
        assert_eq!(model, "claude-opus-5");
        assert!(!stream);
        let sent: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(sent["model"], "claude-opus-5");
        let system = sent["system"].as_array().unwrap();
        assert_eq!(system.len(), 3);
        assert_eq!(system[2]["text"], "You are a pirate.");
        assert_eq!(sent["max_tokens"], 100);
        // Cosmetic decoration belongs on generation requests.
        assert!(sent["metadata"]["user_id"].is_string());
        assert!(sent.get("diagnostics").is_some());
    }

    #[test]
    fn count_tokens_payload_is_trimmed_to_the_strict_schema() {
        // The endpoint 400s on anything outside its schema ("Extra inputs are not
        // permitted"), including fields the client itself supplied.
        let mut req = json!({
            "model": "claude-oauth/claude-opus-5",
            "system": "You are a pirate.",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 100,
            "stream": true,
            "metadata": {"user_id": "mine"},
            "context_management": {"edits": []},
        });
        let Ok((payload, stream, model)) = build_payload(&mut req, &cfg(), "sess-1", PROMPT, true)
        else {
            panic!("a hand-built body must serialize");
        };
        assert_eq!(model, "claude-opus-5");
        assert!(!stream);
        let sent: Value = serde_json::from_slice(&payload).unwrap();
        for rejected in ["max_tokens", "stream", "metadata", "context_management", "diagnostics"] {
            assert!(sent.get(rejected).is_none(), "{rejected} should be stripped");
        }
        // ...but the auth-critical system disguise still applies.
        let system = sent["system"].as_array().unwrap();
        assert!(system[0]["text"].as_str().unwrap().starts_with(disguise::BILLING_PREFIX));
        assert_eq!(system[1]["text"], disguise::IDENTITY_CLI);
        assert_eq!(system[2]["text"], "You are a pirate.");
    }

    #[test]
    fn headers_carry_the_request_class_and_the_billing_blocks_prompt_id() {
        let mut req =
            json!({"model": "claude-opus-5", "messages": [{"role": "user", "content": "hi"}]});
        let Ok((payload, _, _)) = build_payload(&mut req, &cfg(), "sess-1", PROMPT, false) else {
            panic!("a hand-built body must serialize");
        };
        let sent: Value = serde_json::from_slice(&payload).unwrap();
        let billing = sent["system"][0]["text"].as_str().unwrap();
        assert!(billing.contains(&format!("cc_prompt_id={PROMPT};")));

        let (betas, _) = disguise::merge_betas(&cfg(), std::iter::empty());
        let builder = reqwest::Client::new().post("http://127.0.0.1:9/v1/messages");
        let built = apply_headers(builder, "tok", &cfg(), "sess-1", PROMPT, &betas)
            .build()
            .unwrap();
        let header = |name: &str| built.headers().get(name).and_then(|v| v.to_str().ok());
        assert_eq!(header("x-claude-code-prompt-id"), Some(PROMPT));
        assert_eq!(header("x-claude-code-request-class"), Some("main"));
        assert_eq!(header("x-claude-1p-request-class"), Some("main"));
    }

    #[test]
    fn every_client_beta_header_line_reaches_upstream() {
        // Repeated header lines are one list; reading only the first would drop
        // the rest exactly the way the old fixed list did.
        let mut headers = HeaderMap::new();
        for line in [
            "dangerous-tool-use-2026-09-03,afk-mode-2026-01-31",
            "fast-mode-2026-02-01",
            "redact-thinking-2026-02-12",
        ] {
            headers.append("anthropic-beta", line.parse().unwrap());
        }
        let lines = client_betas(&headers);
        let (betas, refused) = disguise::merge_betas(&cfg(), lines.iter().map(|l| l.as_ref()));
        assert_eq!(refused, ["fast-mode-2026-02-01"]);

        let builder = reqwest::Client::new().post("http://127.0.0.1:9/v1/messages");
        let built = apply_headers(builder, "tok", &cfg(), "sess-1", PROMPT, &betas)
            .build()
            .unwrap();
        let sent = built
            .headers()
            .get("anthropic-beta")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(sent.starts_with("claude-code-20250219,oauth-2025-04-20,"));
        assert!(sent.ends_with(
            ",dangerous-tool-use-2026-09-03,afk-mode-2026-01-31,redact-thinking-2026-02-12"
        ));
    }

    #[test]
    fn a_beta_line_outside_ascii_still_reaches_upstream() {
        // `to_str` refuses any byte outside ASCII. Skipping the line would drop
        // the valid beta beside it and serve a request the API refuses direct.
        let mut headers = HeaderMap::new();
        headers.append(
            "anthropic-beta",
            hyper::header::HeaderValue::from_bytes(b"afk-mode-2026-01-31,caf\xe9").unwrap(),
        );
        let lines = client_betas(&headers);
        let (betas, _) = disguise::merge_betas(&cfg(), lines.iter().map(|l| l.as_ref()));
        assert!(
            betas.ends_with(",afk-mode-2026-01-31,caf\u{FFFD}"),
            "{betas}"
        );

        let builder = reqwest::Client::new().post("http://127.0.0.1:9/v1/messages");
        let built = apply_headers(builder, "tok", &cfg(), "sess-1", PROMPT, &betas)
            .build()
            .unwrap();
        assert_eq!(
            built.headers()["anthropic-beta"].as_bytes(),
            betas.as_bytes()
        );
        assert_ne!(dedup_betas(&headers), "");
    }

    #[test]
    fn dedup_betas_tell_beta_lists_apart() {
        let digest = |lines: &[&str]| {
            let mut headers = HeaderMap::new();
            for line in lines {
                headers.append("anthropic-beta", line.parse().unwrap());
            }
            dedup_betas(&headers)
        };
        assert_eq!(digest(&[]), "");
        let known = digest(&["afk-mode-2026-01-31"]);
        assert_eq!(known, digest(&["afk-mode-2026-01-31"]));
        // An unknown beta must get its own 400, not a waiter's seat on a 200.
        assert_ne!(
            known,
            digest(&["afk-mode-2026-01-31,no-such-beta-2099-01-01"])
        );
        assert_ne!(digest(&["a,b"]), digest(&["a", "b"]));
        // Hex only, whatever the client wrote, so the key keeps its layout.
        let spaced = digest(&["a b", "c\td"]);
        assert_eq!(spaced.len(), 16);
        assert!(spaced.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn a_fast_mode_request_is_sent_at_standard_speed_unless_configured() {
        // `speed` as the client sent it, `None` for a body without one.
        let sent = |speed: Option<&str>, cfg: &ClaudeOAuthConfig| {
            let mut body = json!({"model": "claude-opus-5",
                                  "messages": [{"role": "user", "content": "hi"}]});
            if let Some(speed) = speed {
                body["speed"] = json!(speed);
            }
            let Ok((payload, _, _)) = build_payload(&mut body, cfg, "sess-1", PROMPT, false)
            else {
                panic!("a hand-built body must serialize");
            };
            serde_json::from_slice::<Value>(&payload).unwrap()
        };
        assert!(sent(Some("fast"), &cfg()).get("speed").is_none());

        // The check runs after `[claude_oauth.inject]`, so an injected `speed`
        // can't bring the client's back or opt in on its own.
        let mut injected = cfg();
        injected.inject.insert("speed".into(), json!("fast"));
        assert!(sent(Some("fast"), &injected).get("speed").is_none());
        assert!(sent(None, &injected).get("speed").is_none());

        let mut opted_in = cfg();
        opted_in.betas.push("fast-mode-2026-02-01".into());
        assert_eq!(sent(Some("fast"), &opted_in)["speed"], "fast");
    }

    /// The previous-request map is fed by a client-chosen header on a daemon
    /// that runs for months, so it must not grow without bound.
    #[test]
    fn remembered_sessions_are_capped_and_oversized_ids_are_ignored() {
        let mut map = HashMap::new();
        for i in 0..MAX_REMEMBERED_SESSIONS {
            remember(&mut map, &format!("s{i}"), "req");
        }
        assert_eq!(map.len(), MAX_REMEMBERED_SESSIONS);
        // Updating a known session at the cap doesn't evict anyone.
        remember(&mut map, "s0", "req-2");
        assert_eq!(map.len(), MAX_REMEMBERED_SESSIONS);
        assert_eq!(map["s0"], "req-2");
        // A new session at the cap resets the map and is itself remembered.
        remember(&mut map, "fresh", "req-3");
        assert_eq!(map.len(), 1);
        assert_eq!(map["fresh"], "req-3");
        // A header-stuffed id is not stored at all.
        remember(&mut map, &"x".repeat(129), "req-4");
        assert_eq!(map.len(), 1);
    }

    /// A response with no `request-id` must not leave the previous one in place:
    /// the next call would then chain an id that wasn't its predecessor.
    #[test]
    fn a_response_without_a_request_id_forgets_the_stale_one() {
        let mut map = HashMap::new();
        record(&mut map, "s", Some("req-1"));
        assert_eq!(map.get("s").map(String::as_str), Some("req-1"));
        record(&mut map, "s", None);
        assert!(!map.contains_key("s"), "the stale id is gone, not reused");
        // Other sessions are untouched.
        record(&mut map, "t", Some("req-2"));
        record(&mut map, "s", None);
        assert_eq!(map.get("t").map(String::as_str), Some("req-2"));
    }
}
