//! Gemini API surface (`/v1beta/models…`) served by the proxy for opencode's
//! `@ai-sdk/google` provider. Routes each request to the `gemini-cli` or
//! `antigravity` upstream by model ID, translating the native Gemini body to
//! the Cloud Code Assist envelope and back.
//!
//! Entry point: [`try_handle`], called from both branches of the proxy (plain
//! HTTP origin and TLS MITM). Returns `None` when the path is not a Gemini
//! route, so the caller can fall through to normal proxying.

pub mod aicode;
pub mod anthropic;
mod anthropic_translate;
pub mod creds;
pub mod models;
pub mod openai;
mod openai_translate;
mod provider;
mod schema_clean;
mod translate;

// Canonical client User-Agents live in `provider`; re-export the ones the
// `login`/`creds` flows (outside this module) need so there's one source of truth.
pub(crate) use provider::{gemini_cli_user_agent, ANTIGRAVITY_USER_AGENT};

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use hyper::body::Bytes;
use hyper::{Method, Response, StatusCode};
use tracing::{info, warn};

use crate::config::AicodeConfig;
use crate::proxy::{full_body, ProxyBody};

/// Host the `@ai-sdk/google` default endpoint resolves to; the only host we
/// intercept for Gemini routing in the TLS-MITM branch.
pub const GEMINI_UPSTREAM_HOST: &str = "generativelanguage.googleapis.com";

/// Config-derived state shared across requests.
#[derive(Debug)]
pub struct GeminiState {
    pub auth_dirs: Vec<PathBuf>,
    pub catalog: models::Catalog,
    /// `[settings] models_file`, kept so a listing that falls back to it can name it.
    pub models_file: Option<PathBuf>,
    /// `[anthropic_model_map]` config: exact Anthropic `model` string ->
    /// provider-prefixed target. See [`anthropic::resolve_provider_model`].
    pub anthropic_model_map: HashMap<String, String>,
    /// `[aicode]` config. `None` disables the `aicode/` provider entirely —
    /// the model then 404s and every other route is unaffected.
    pub aicode: Option<AicodeConfig>,
    /// `[antigravity] account_email`: which stored credential serves `antigravity/*`.
    pub antigravity_email: Option<String>,
}

impl GeminiState {
    pub fn new(
        auth_dirs: Vec<PathBuf>,
        models_file: Option<PathBuf>,
        anthropic_model_map: HashMap<String, String>,
        aicode: Option<AicodeConfig>,
        antigravity_email: Option<String>,
    ) -> Self {
        let catalog = models::Catalog::load(models_file.as_deref());
        GeminiState {
            auth_dirs,
            catalog,
            models_file,
            anthropic_model_map,
            aicode,
            antigravity_email,
        }
    }

    /// How to choose among several stored credentials for `provider`. Only
    /// `antigravity` has a selector; `gemini-cli` keeps taking the first found.
    pub fn choice(&self, provider: &str) -> creds::Choice<'_> {
        if provider == models::ANTIGRAVITY {
            creds::Choice::Email(self.antigravity_email.as_deref())
        } else {
            creds::Choice::First
        }
    }
}

/// True if `path` looks like a Gemini API route we serve. Accepts both the
/// canonical `/v1beta/models/{model}…` shape and the `models/`-less form that
/// `@ai-sdk/google` emits (`/v1beta/{model}:{action}`, where `{model}` carries
/// the provider prefix).
pub fn is_gemini_path(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    path == "/v1beta/models"
        || path.starts_with("/v1beta/models/")
        || (path.starts_with("/v1beta/") && path.contains(':'))
}

/// Handle a Gemini API request. Returns `None` if the path isn't ours.
pub async fn try_handle(
    method: &Method,
    path: &str,
    body: Bytes,
    client: &reqwest::Client,
    state: &Arc<GeminiState>,
) -> Option<Response<ProxyBody>> {
    let path_only = path.split('?').next().unwrap_or(path);
    if !is_gemini_path(path_only) {
        return None;
    }

    info!("Gemini API request: {} {}", method, path);

    let rest = path_only.strip_prefix("/v1beta/")?;

    // GET /v1beta/models  → list catalog
    if method == Method::GET && rest == "models" {
        return Some(list_models(client, state).await);
    }

    // The `models/` segment is optional: canonical Gemini uses it, @ai-sdk/google
    // omits it. After stripping it, `spec` is `{model}:{action}` or `{model}`.
    let spec = rest.strip_prefix("models/").unwrap_or(rest);

    // POST .../{model}:{action}
    if let Some((model, action)) = spec.split_once(':') {
        return Some(handle_generate(model, action, body, client, state).await);
    }

    // GET .../{model} → single model metadata
    if method == Method::GET {
        return Some(get_model(spec, client, state).await);
    }

    Some(error_response(
        StatusCode::NOT_FOUND,
        &format!("Unsupported Gemini route: {path_only}"),
        "NOT_FOUND",
    ))
}

/// Providers we currently hold a credential for (empty set falls back to all).
fn available_providers(state: &GeminiState) -> HashSet<String> {
    let mut set: HashSet<String> = creds::discover_accounts(&state.auth_dirs)
        .into_iter()
        .map(|a| a.provider)
        .collect();
    if set.is_empty() {
        set.insert(models::GEMINI_CLI.to_string());
        set.insert(models::ANTIGRAVITY.to_string());
    }
    // aicode has no credential of its own to discover — it borrows gemini-cli's
    // — so config presence is what makes it available. Added after the
    // empty-set fallback so it can't suppress that.
    if state.aicode.is_some() {
        set.insert(models::AICODE.to_string());
    }
    set
}

async fn list_models(client: &reqwest::Client, state: &Arc<GeminiState>) -> Response<ProxyBody> {
    let state_clone = state.clone();
    let providers =
        match tokio::task::spawn_blocking(move || available_providers(&state_clone)).await {
            Ok(providers) => providers,
            Err(e) => {
                tracing::warn!("gemini: provider discovery failed: {}", e);
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to discover available providers",
                    "INTERNAL",
                );
            }
        };

    let mut gemini_cli_json = None;
    if providers.contains("gemini-cli") {
        match creds::resolve_account("models", "gemini-cli", &state.auth_dirs, state.choice("gemini-cli")).await {
            Ok((account, token)) => {
                match models::fetch_real_gemini_models(client, &account.project_id, &token, &state.catalog).await {
                    Ok(json) => {
                        gemini_cli_json = Some(json);
                    }
                    Err(e) => {
                        tracing::warn!("gemini: failed to fetch real Gemini models from Google API: {}. Falling back to embedded.", e);
                    }
                }
            }
            Err(e) => {
                tracing::warn!("gemini: failed to resolve gemini-cli account: {:?}. Falling back to embedded.", e);
            }
        }
    }

    let mut antigravity_json = None;
    if providers.contains("antigravity") {
        match creds::resolve_account("models", "antigravity", &state.auth_dirs, state.choice("antigravity")).await {
            Ok((account, token)) => {
                match models::fetch_real_antigravity_models(client, &account.project_id, &token, &state.catalog).await {
                    Ok(json) => {
                        antigravity_json = Some(json);
                    }
                    Err(e) => {
                        tracing::warn!("gemini: failed to fetch real Antigravity models from Google API: {}. Falling back to embedded.", e);
                    }
                }
            }
            Err(e) => {
                tracing::warn!("gemini: failed to resolve antigravity account: {:?}. Falling back to embedded.", e);
            }
        }
    }

    // Presence of `[aicode]` is what makes the provider available, so the config check is the whole gate.
    let mut aicode_json = None;
    if let Some(aicode_cfg) = state.aicode.as_ref() {
        match aicode::fetch_models_json(client, aicode_cfg, &state.auth_dirs).await {
            Ok(json) => {
                aicode_json = Some(json);
            }
            Err(e) => {
                let fallback = match &state.models_file {
                    Some(path) => format!("falling back to models_file {}", path.display()),
                    None => "with no models_file to fall back to".to_string(),
                };
                // Generation does not need the antigravity login, so lacking it is a normal setup, not a failure. An `[aicode.models]` table names the account on purpose, so there it is one.
                if e.is::<aicode::NoAntigravityCredential>() && aicode_cfg.models.is_none() {
                    tracing::debug!("gemini: aicode catalogue not fetched, {}: {}", fallback, e);
                } else {
                    tracing::warn!(
                        "gemini: failed to fetch the aicode catalogue, {}: {}",
                        fallback,
                        e
                    );
                }
            }
        }
    }

    let mut out_models = Vec::new();
    let mut has_real_gemini = false;
    if let Some(json) = gemini_cli_json {
        if let Some(arr) = json.get("models").and_then(|m| m.as_array()) {
            out_models.extend(arr.clone());
            has_real_gemini = true;
        }
    }

    let mut has_real_antigravity = false;
    if let Some(json) = antigravity_json {
        if let Some(arr) = json.get("models").and_then(|m| m.as_array()) {
            out_models.extend(arr.clone());
            has_real_antigravity = true;
        }
    }

    let mut has_real_aicode = false;
    if let Some(json) = aicode_json {
        if let Some(arr) = json.get("models").and_then(|m| m.as_array()) {
            out_models.extend(arr.clone());
            has_real_aicode = true;
        }
    }

    let mut static_providers = providers.clone();
    if has_real_gemini {
        static_providers.remove("gemini-cli");
    }
    if has_real_antigravity {
        static_providers.remove("antigravity");
    }
    if has_real_aicode {
        static_providers.remove(models::AICODE);
    }

    let static_json = state.catalog.list_models_json(client, &static_providers).await;
    if let Some(arr) = static_json.get("models").and_then(|m| m.as_array()) {
        out_models.extend(arr.clone());
    }

    let merged_json = serde_json::json!({ "models": out_models });
    json_response(StatusCode::OK, merged_json.to_string().into_bytes())
}

async fn get_model(
    model: &str,
    client: &reqwest::Client,
    state: &Arc<GeminiState>,
) -> Response<ProxyBody> {
    let state_clone = state.clone();
    let providers =
        match tokio::task::spawn_blocking(move || available_providers(&state_clone)).await {
            Ok(providers) => providers,
            Err(e) => {
                tracing::warn!("gemini: provider discovery failed: {}", e);
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to discover available providers",
                    "INTERNAL",
                );
            }
        };
    let list = state.catalog.list_models_json(client, &providers).await;
    if let Some(arr) = list.get("models").and_then(|m| m.as_array()) {
        // Tolerate a percent-encoded provider separator
        // (`gemini-cli%2Fgemini-2.5-pro`), matching `split_model`; catalog
        // names are emitted with a literal `/`.
        let decoded = model.replace("%2F", "/").replace("%2f", "/");
        let want = format!(
            "models/{}",
            decoded.strip_prefix("models/").unwrap_or(&decoded)
        );
        if let Some(found) = arr
            .iter()
            .find(|m| m.get("name").and_then(|n| n.as_str()) == Some(&want))
        {
            return json_response(StatusCode::OK, found.to_string().into_bytes());
        }
    }
    error_response(
        StatusCode::NOT_FOUND,
        &format!("Model not found: {model}"),
        "NOT_FOUND",
    )
}

async fn handle_generate(
    model: &str,
    action: &str,
    body: Bytes,
    client: &reqwest::Client,
    state: &Arc<GeminiState>,
) -> Response<ProxyBody> {
    let (upstream_action, stream) = match action {
        "generateContent" => ("generateContent", false),
        "streamGenerateContent" => ("streamGenerateContent", true),
        "countTokens" => ("countTokens", false),
        other => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &format!("Unsupported method: {other}"),
                "INVALID_ARGUMENT",
            )
        }
    };

    // Prefix-based routing: `gemini-cli/<model>` or `antigravity/<model>`.
    let (provider, model) = match models::split_model(model) {
        Some((p, m)) => (p, m),
        None => {
            return error_response(
                StatusCode::NOT_FOUND,
                &format!(
                    "Model must be prefixed with the provider, e.g. `gemini-cli/gemini-2.5-pro` or `antigravity/claude-sonnet-4-6` (got `{model}`)."
                ),
                "NOT_FOUND",
            )
        }
    };

    if provider == models::AICODE {
        return handle_aicode(model, upstream_action, stream, body, client, state).await;
    }

    // Vertex-specific path (completely verbatim native Gemini)
    if provider == models::VERTEX {
        let access_token = match creds::get_vertex_token().await {
            Ok(t) => t,
            Err(e) => {
                warn!("gemini: Vertex token fetch failed: {}", e);
                return error_response(
                    StatusCode::BAD_GATEWAY,
                    &format!("Auth refresh failed: {e}"),
                    "UNAVAILABLE",
                );
            }
        };

        let payload_bytes = body.to_vec();

        info!("Gemini {} (Vertex) -> model={}", action, model);

        let resp = match provider::send_request(
            client,
            provider,
            model,
            &access_token,
            payload_bytes,
            upstream_action,
            stream,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                warn!("gemini: Vertex upstream request failed: {}", e);
                return error_response(
                    StatusCode::BAD_GATEWAY,
                    &format!("Upstream error: {e}"),
                    "UNAVAILABLE",
                );
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let raw = resp.bytes().await.unwrap_or_default();
            warn!(
                "gemini: Vertex upstream {} for {}: {}",
                status,
                model,
                String::from_utf8_lossy(&raw)
            );
            return json_response(code, raw.to_vec());
        }

        if stream {
            let body = provider::stream_body_from_response(resp);
            return Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .header("cache-control", "no-cache")
                .body(body)
                .unwrap_or_else(|_| Response::new(full_body(Bytes::new())));
        }

        let raw = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                return error_response(
                    StatusCode::BAD_GATEWAY,
                    &format!("Failed to read upstream response body: {e}"),
                    "UNAVAILABLE",
                );
            }
        };

        let out = if upstream_action == "countTokens" {
            raw.to_vec()
        } else {
            translate::unwrap_response_nonstream(&raw)
        };
        return json_response(StatusCode::OK, out);
    }

    let (account, access_token) =
        match creds::resolve_account("gemini", provider, &state.auth_dirs, state.choice(provider)).await {
            Ok(v) => v,
            Err(creds::AccountError::NoCredential) => {
                return error_response(
                    StatusCode::UNAUTHORIZED,
                    &format!(
                        "No credential for provider '{provider}'. Run `claude-proxy login {}`.",
                        if provider == models::ANTIGRAVITY {
                            "antigravity"
                        } else {
                            "gemini"
                        }
                    ),
                    "UNAUTHENTICATED",
                )
            }
            Err(creds::AccountError::Selection(msg)) => {
                return error_response(StatusCode::UNAUTHORIZED, &msg, "UNAUTHENTICATED")
            }
            Err(creds::AccountError::RefreshFailed(msg)) => {
                return error_response(StatusCode::BAD_GATEWAY, &msg, "UNAVAILABLE")
            }
            Err(creds::AccountError::OnboardFailed(msg)) => {
                return error_response(StatusCode::BAD_GATEWAY, &msg, "UNAVAILABLE")
            }
        };

    let payload = if provider == models::ANTIGRAVITY {
        translate::gemini_to_antigravity(&body, model, &account.project_id, upstream_action)
    } else {
        translate::gemini_to_gemini_cli(&body, model, &account.project_id, upstream_action)
    };

    info!(
        "Gemini {} -> provider={} model={} (account {})",
        action, provider, model, account.email
    );

    let resp = match send_with_signature_fallback(payload, |bytes| {
        provider::send_request(
            client,
            provider,
            model,
            &access_token,
            bytes,
            upstream_action,
            stream,
        )
    })
    .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!("gemini: upstream request failed: {}", e);
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("Upstream error: {e}"),
                "UNAVAILABLE",
            );
        }
    };

    let status = resp.status();

    if !status.is_success() {
        let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let raw = resp.bytes().await.unwrap_or_default();
        warn!(
            "gemini: upstream {} for {}: {}",
            status,
            model,
            String::from_utf8_lossy(&raw)
        );
        return json_response(code, raw.to_vec());
    }

    if stream {
        let body = provider::stream_body_from_response(resp);
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-cache")
            .body(body)
            // The builder only errors on invalid header name/value, none of
            // which are dynamic here — but fall back rather than panic.
            .unwrap_or_else(|_| Response::new(full_body(Bytes::new())));
    }

    let raw = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("Failed to read upstream response body: {e}"),
                "UNAVAILABLE",
            );
        }
    };
    // `generateContent` is wrapped as `{"response": {…}}` and must be unwrapped.
    // `countTokens` is NOT wrapped — upstream returns `{"totalTokens": N}`
    // directly (CLIProxyAPI reads top-level `totalTokens`) — so pass it through.
    let out = if upstream_action == "countTokens" {
        raw.to_vec()
    } else {
        translate::unwrap_response_nonstream(&raw)
    };
    json_response(StatusCode::OK, out)
}

/// Map an [`aicode::AicodeError`] onto the Gemini error envelope. The status
/// distinguishes "you have not configured this" from "your credential is
/// wrong" from "the licence lookup failed", which the upstream's own 403 text
/// never does — it returns the same string for a wrong region, a wrong tier and
/// a wrong account.
fn aicode_error_response(e: &aicode::AicodeError) -> Response<ProxyBody> {
    let status = e.http_status();
    let gstatus = match status {
        StatusCode::NOT_FOUND => "NOT_FOUND",
        StatusCode::UNAUTHORIZED => "UNAUTHENTICATED",
        _ => "UNAVAILABLE",
    };
    error_response(status, &e.to_string(), gstatus)
}

/// `aicode/<experience>` — the Gemini Enterprise seat. Separate from
/// [`handle_generate`]'s common path because the body is flat rather than an
/// envelope and the upstream URL is built from the licence, not the provider.
async fn handle_aicode(
    experience: &str,
    upstream_action: &str,
    stream: bool,
    body: Bytes,
    client: &reqwest::Client,
    state: &Arc<GeminiState>,
) -> Response<ProxyBody> {
    let cfg = match state.aicode.as_ref() {
        Some(c) => c,
        None => return aicode_error_response(&aicode::AicodeError::Disabled),
    };
    // `businessaicode` has no `countTokens`. Counting on gemini-cli's endpoint
    // with the same credential keeps `/v1beta/…:countTokens` working and spends
    // no licence: `strip_for_count_tokens` removes `model` and `project`, so the
    // experience name never reaches the wire. It therefore needs the *account*
    // only — resolving the licence first would make a token count pay for
    // discovery it never uses.
    if upstream_action == "countTokens" {
        let account = match aicode::resolve_account(cfg, &state.auth_dirs).await {
            Ok(a) => a,
            Err(e) => {
                warn!("aicode: {}", e);
                return aicode_error_response(&e);
            }
        };
        let access_token = match creds::ensure_fresh(&account).await {
            Ok(t) => t,
            Err(e) => {
                warn!("aicode: token refresh failed for {}: {}", account.email, e);
                return aicode_error_response(&aicode::AicodeError::Refresh(format!(
                    "Auth refresh failed: {e}"
                )));
            }
        };
        let payload = translate::gemini_to_gemini_cli(&body, "", "", "countTokens");
        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
        let resp = match provider::send_request(
            client,
            models::GEMINI_CLI,
            "",
            &access_token,
            bytes,
            "countTokens",
            false,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                warn!("aicode: countTokens upstream request failed: {}", e);
                return error_response(
                    StatusCode::BAD_GATEWAY,
                    &format!("Upstream error: {e}"),
                    "UNAVAILABLE",
                );
            }
        };
        let status = resp.status();
        let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        // Read explicitly rather than `unwrap_or_default()`: an empty body on a
        // 200 is a plausible-looking `{}` that a client would parse as a token
        // count of nothing, so a failed read has to surface as a failure.
        let raw = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                warn!(
                    "aicode: countTokens body read failed (upstream {}): {}",
                    status, e
                );
                return error_response(
                    StatusCode::BAD_GATEWAY,
                    &format!("Failed to read upstream response body: {e}"),
                    "UNAVAILABLE",
                );
            }
        };
        if !status.is_success() {
            // Worth its own line: this is the one aicode request that does *not*
            // go to `businessaicode`, so a failure here is a Code Assist problem
            // on the borrowed credential — nothing to do with the licence. The
            // account is what identifies it, and it is the value nobody typed.
            warn!(
                "aicode: countTokens upstream {} on gemini-cli (account {}): {}",
                status,
                account.email,
                String::from_utf8_lossy(&raw)
            );
        }
        return json_response(code, raw.to_vec());
    }

    let (target, access_token) = match aicode::resolve(client, cfg, &state.auth_dirs).await {
        Ok(v) => v,
        Err(e) => {
            warn!("aicode: {}", e);
            return aicode_error_response(&e);
        }
    };

    let (payload, trajectory) =
        translate::gemini_to_aicode(&body, experience, &target.user_tier);

    info!(
        "Gemini {} -> provider=aicode experience={} project={} location={} tier={} (account {})",
        upstream_action,
        experience,
        target.project,
        target.location,
        target.user_tier,
        target.email
    );

    let resp = match send_with_signature_fallback(payload, |bytes| {
        aicode::send_request(
            client,
            &target,
            &access_token,
            bytes,
            upstream_action,
            stream,
            &trajectory,
        )
    })
    .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!(
                "aicode: upstream request failed: {}",
                aicode::cause_chain(&e)
            );
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("Upstream error: {}", aicode::cause_chain(&e)),
                "UNAVAILABLE",
            );
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let raw = resp.bytes().await.unwrap_or_default();
        // A 403 here is ambiguous upstream — wrong region, wrong tier and wrong
        // account all return "The selected license is not valid" — so log the
        // whole resolved set. The account is the one value the operator did not
        // type, which is why it belongs in the line.
        warn!(
            "aicode: upstream {} for experience={} (project={} location={} tier={} account={}): {}",
            status,
            experience,
            target.project,
            target.location,
            target.user_tier,
            target.email,
            String::from_utf8_lossy(&raw)
        );
        return json_response(code, raw.to_vec());
    }

    if stream {
        let body = provider::stream_body_from_response(resp);
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-cache")
            .body(body)
            .unwrap_or_else(|_| Response::new(full_body(Bytes::new())));
    }

    let raw = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("Failed to read upstream response body: {e}"),
                "UNAVAILABLE",
            );
        }
    };
    json_response(StatusCode::OK, translate::unwrap_response_nonstream(&raw))
}

/// Send a translated payload, and if the upstream refuses a thought signature
/// the client sent, send it once more with the sentinel in every signature's
/// place ([`translate::skip_thought_signatures`]). The retry is the payload
/// every request carried before client signatures were kept, so a history the
/// upstream will not verify (a signature minted by another model or provider,
/// or a corrupted one) works as it did before, for one extra round trip. The
/// refusal is a 400 that arrives before any stream starts, so the client never
/// sees it. Any other response comes back as it arrived.
async fn send_with_signature_fallback<F, Fut>(
    mut payload: serde_json::Value,
    send: F,
) -> reqwest::Result<reqwest::Response>
where
    F: Fn(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
{
    let resp = send(serde_json::to_vec(&payload).unwrap_or_default()).await?;
    if resp.status() != StatusCode::BAD_REQUEST {
        return Ok(resp);
    }
    let headers = resp.headers().clone();
    let raw = resp.bytes().await.unwrap_or_default();
    if translate::is_signature_refusal(&raw) && translate::skip_thought_signatures(&mut payload) {
        warn!(
            "gemini: upstream refused a thought signature the client sent; retrying with the sentinel: {}",
            String::from_utf8_lossy(&raw)
        );
        return send(serde_json::to_vec(&payload).unwrap_or_default()).await;
    }
    let mut refused = Response::new(raw);
    *refused.status_mut() = StatusCode::BAD_REQUEST;
    *refused.headers_mut() = headers;
    Ok(reqwest::Response::from(refused))
}

fn json_response(status: StatusCode, body: Vec<u8>) -> Response<ProxyBody> {
    let bytes = Bytes::from(body);
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(full_body(bytes.clone()))
        // Header/status here are always valid; never panic in the request path.
        .unwrap_or_else(|_| Response::new(full_body(bytes)))
}

fn error_response(status: StatusCode, message: &str, gstatus: &str) -> Response<ProxyBody> {
    warn!(
        "Gemini request failed [{} {}]: {}",
        status.as_u16(),
        gstatus,
        message
    );
    let body = serde_json::json!({
        "error": {
            "code": status.as_u16(),
            "message": message,
            "status": gstatus,
        }
    });
    json_response(status, body.to_string().into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `choice` decides which provider gets the selector at all: `antigravity` only.
    #[test]
    fn only_antigravity_gets_the_email_selector() {
        let set = GeminiState::new(Vec::new(), None, HashMap::new(), None, Some("me@example.com".to_string()));
        assert!(matches!(set.choice(models::ANTIGRAVITY), creds::Choice::Email(Some("me@example.com"))));
        assert!(matches!(set.choice(models::GEMINI_CLI), creds::Choice::First));
        let unset = GeminiState::new(Vec::new(), None, HashMap::new(), None, None);
        assert!(matches!(unset.choice(models::ANTIGRAVITY), creds::Choice::Email(None)));
    }
}
