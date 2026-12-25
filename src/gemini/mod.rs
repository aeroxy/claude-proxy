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
pub(crate) use provider::{gemini_cli_user_agent, ANTIGRAVITY_DISCOVERY_USER_AGENT};

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use hyper::body::Bytes;
use hyper::{Method, Response, StatusCode};
use tracing::{info, warn};

use crate::config::{AccountSlot, AicodeConfig, AntigravityConfig, GeminiCliConfig};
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
    /// `[antigravity]`: email selector or ordered `(email, project)` sequence.
    pub antigravity: AntigravityConfig,
    /// `[gemini_cli]`: ordered `(email, project)` sequence for sticky 429/401/403 rotation.
    pub gemini_cli: GeminiCliConfig,
    /// Sticky ring cursor for `[[gemini_cli.accounts]]`.
    pub gemini_cli_cursor: creds::SeatCursor,
    /// Sticky ring cursor for `[[antigravity.accounts]]`.
    pub antigravity_cursor: creds::SeatCursor,
    /// Sticky ring cursor for `[[aicode.accounts]]`.
    pub aicode_cursor: creds::SeatCursor,
}

impl GeminiState {
    pub fn new(
        auth_dirs: Vec<PathBuf>,
        models_file: Option<PathBuf>,
        anthropic_model_map: HashMap<String, String>,
        aicode: Option<AicodeConfig>,
        antigravity: AntigravityConfig,
        gemini_cli: GeminiCliConfig,
    ) -> Self {
        let catalog = models::Catalog::load(models_file.as_deref());
        GeminiState {
            auth_dirs,
            catalog,
            models_file,
            anthropic_model_map,
            aicode,
            antigravity,
            gemini_cli,
            gemini_cli_cursor: creds::SeatCursor::default(),
            antigravity_cursor: creds::SeatCursor::default(),
            aicode_cursor: creds::SeatCursor::default(),
        }
    }

    /// How to choose among several stored credentials for `provider` when no
    /// explicit `[[<provider>.accounts]]` sequence is configured.
    pub fn choice(&self, provider: &str) -> creds::Choice<'_> {
        if provider == models::ANTIGRAVITY {
            creds::Choice::Email(self.antigravity.account_email.as_deref())
        } else {
            creds::Choice::First
        }
    }

    fn slots_for(&self, provider: &str) -> &[AccountSlot] {
        if provider == models::ANTIGRAVITY {
            &self.antigravity.accounts
        } else {
            &self.gemini_cli.accounts
        }
    }

    fn cursor_for(&self, provider: &str) -> &creds::SeatCursor {
        if provider == models::ANTIGRAVITY {
            &self.antigravity_cursor
        } else {
            &self.gemini_cli_cursor
        }
    }

    fn max_requests_for(&self, provider: &str) -> usize {
        if provider == models::ANTIGRAVITY {
            self.antigravity.max_requests_per_slot
        } else {
            self.gemini_cli.max_requests_per_slot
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
        match resolve_provider_for_models(state, models::GEMINI_CLI).await {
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
        match resolve_provider_for_models(state, models::ANTIGRAVITY).await {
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

    let payload = if provider == models::ANTIGRAVITY {
        translate::gemini_to_antigravity(&body, model, "", upstream_action)
    } else {
        translate::gemini_to_gemini_cli(&body, model, "", upstream_action)
    };
    let (resp, _account, meta) = match send_provider_with_rotation(
        "gemini",
        client,
        state,
        provider,
        model,
        payload,
        upstream_action,
        stream,
    )
    .await
    {
        Ok(v) => v,
        Err(GeminiSendError::Account(e)) => return account_error_response(provider, e),
        Err(GeminiSendError::Transport(e)) => {
            warn!("gemini: upstream request failed: {}", e);
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("Upstream error: {e}"),
                "UNAVAILABLE",
            );
        }
    };
    finish_gemini_response(resp, provider, model, Some(&meta), upstream_action, stream).await
}

fn account_error_response(provider: &str, err: creds::AccountError) -> Response<ProxyBody> {
    match err {
        creds::AccountError::NoCredential => error_response(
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
        ),
        creds::AccountError::Selection(msg) => {
            error_response(StatusCode::UNAUTHORIZED, &msg, "UNAUTHENTICATED")
        }
        creds::AccountError::RefreshFailed(msg) | creds::AccountError::OnboardFailed(msg) => {
            error_response(StatusCode::BAD_GATEWAY, &msg, "UNAVAILABLE")
        }
    }
}

async fn finish_gemini_response(
    resp: reqwest::Response,
    provider: &str,
    model: &str,
    meta: Option<&SlotMeta>,
    upstream_action: &str,
    stream: bool,
) -> Response<ProxyBody> {
    let status = resp.status();

    if !status.is_success() {
        let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let raw = resp.bytes().await.unwrap_or_default();
        log_upstream_failure("gemini", provider, model, status, meta, &raw);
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

/// Resolve the active `gemini-cli` or `antigravity` credential for
/// `GET /v1beta/models`. When `[[<provider>.accounts]]` is configured, tries
/// slots starting from that provider's sticky cursor without advancing it,
/// falling back to `state.choice(provider)` when empty.
async fn resolve_provider_for_models(
    state: &GeminiState,
    provider: &str,
) -> Result<(creds::Account, String), creds::AccountError> {
    let slots = state.slots_for(provider);
    if slots.is_empty() {
        return creds::resolve_account("models", provider, &state.auth_dirs, state.choice(provider))
            .await;
    }
    let dirs = state.auth_dirs.clone();
    let accounts = tokio::task::spawn_blocking(move || creds::discover_accounts(&dirs))
        .await
        .unwrap_or_default();
    let len = slots.len();
    let start = state.cursor_for(provider).current(len);
    let mut last_err = None;
    for attempt in 0..len {
        let idx = (start + attempt) % len;
        let slot = &slots[idx];
        match creds::resolve_account_from_snapshot(
            "models",
            provider,
            accounts.clone(),
            &slot.email,
            slot.project.as_deref(),
            true,
        )
        .await
        {
            Ok(v) => return Ok(v),
            Err(e) => {
                warn!("models: {provider} slot={idx} ({}) unavailable: {:?}", slot.email, e);
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or(creds::AccountError::NoCredential))
}

/// Which slot handled (or failed) a `gemini-cli`, `antigravity`, or `aicode` attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlotMeta {
    pub slot: usize,
    pub len: usize,
    pub email: String,
    pub project: String,
    /// True once a buffered rotatable failure has already emitted `slot-failure`.
    pub logged: bool,
}

impl SlotMeta {
    pub(crate) fn display_fields(&self) -> String {
        format!(
            "slot={}/{} account={} project={}",
            self.slot, self.len, self.email, self.project
        )
    }
}

pub(crate) fn upstream_error_message(meta: Option<&SlotMeta>, raw: &[u8]) -> String {
    match meta {
        Some(m) => format!(
            "Upstream error ({}): {}",
            m.display_fields(),
            String::from_utf8_lossy(raw)
        ),
        None => format!("Upstream error: {}", String::from_utf8_lossy(raw)),
    }
}

fn should_rotate_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    )
}

fn account_error_stage(err: &creds::AccountError) -> &'static str {
    match err {
        creds::AccountError::OnboardFailed(_) => "onboard",
        creds::AccountError::NoCredential
        | creds::AccountError::Selection(_)
        | creds::AccountError::RefreshFailed(_) => "auth",
    }
}

fn aicode_error_stage(err: &aicode::AicodeError) -> &'static str {
    match err {
        aicode::AicodeError::Disabled => "disabled",
        aicode::AicodeError::Credential(_) | aicode::AicodeError::Refresh(_) => "auth",
        aicode::AicodeError::Licence(_) => "licence",
    }
}

fn account_error_message(err: &creds::AccountError) -> String {
    match err {
        creds::AccountError::NoCredential => "no credential".to_string(),
        creds::AccountError::Selection(m)
        | creds::AccountError::RefreshFailed(m)
        | creds::AccountError::OnboardFailed(m) => m.clone(),
    }
}

fn log_slot_presend_failure(
    caller: &str,
    provider: &str,
    model: &str,
    meta: &SlotMeta,
    stage: &str,
    message: &str,
) {
    warn!(
        "{caller}: slot-failure provider={provider} {} stage={stage} model={model}: {message}",
        meta.display_fields()
    );
}

pub(crate) fn log_upstream_failure(
    caller: &str,
    provider: &str,
    model: &str,
    status: StatusCode,
    meta: Option<&SlotMeta>,
    raw: &[u8],
) {
    match meta {
        Some(m) if m.logged => {}
        Some(m) => warn!(
            "{caller}: slot-failure provider={provider} {} status={} model={model}: {}",
            m.display_fields(),
            status.as_u16(),
            String::from_utf8_lossy(raw)
        ),
        None => warn!(
            "{caller}: upstream {} for {model}: {}",
            status,
            String::from_utf8_lossy(raw)
        ),
    }
}

async fn buffer_response_for_retry(resp: reqwest::Response) -> (Bytes, reqwest::Response) {
    let status = resp.status();
    let headers = resp.headers().clone();
    let raw = resp.bytes().await.unwrap_or_else(|e| {
        warn!("rotation: could not read the body of a {status} response: {e}");
        Bytes::new()
    });
    let mut rebuilt = Response::new(raw.clone());
    *rebuilt.status_mut() = status;
    *rebuilt.headers_mut() = headers;
    (raw, reqwest::Response::from(rebuilt))
}

pub(crate) enum GeminiSendError {
    Account(creds::AccountError),
    Transport(reqwest::Error),
}

pub(crate) enum AicodeSendError {
    Aicode(aicode::AicodeError),
    Transport(reqwest::Error),
}

fn set_envelope_project(
    provider: &str,
    action: &str,
    payload: &mut serde_json::Value,
    project_id: &str,
) {
    if action == "countTokens" {
        return;
    }
    if provider == models::ANTIGRAVITY && project_id.is_empty() {
        if let Some(obj) = payload.as_object_mut() {
            obj.remove("project");
        }
    } else {
        payload["project"] = serde_json::json!(project_id);
    }
}

/// Send a `gemini-cli` or `antigravity` request, using the sticky ring cursor
/// over `[[<provider>.accounts]]` when configured (advancing on HTTP 429/401/403
/// or slot resolution/refresh failure when `len > 1`, staying on the new slot
/// until the next failure).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_provider_with_rotation(
    caller: &str,
    client: &reqwest::Client,
    state: &GeminiState,
    provider: &str,
    model: &str,
    payload: serde_json::Value,
    action: &str,
    stream: bool,
) -> Result<(reqwest::Response, creds::Account, SlotMeta), GeminiSendError> {
    send_provider_with_sender(caller, state, provider, model, payload, action, |access_token, bytes| {
        let client = client.clone();
        let provider = provider.to_string();
        let model = model.to_string();
        let action = action.to_string();
        async move {
            provider::send_request(
                &client,
                &provider,
                &model,
                &access_token,
                bytes,
                &action,
                stream,
            )
            .await
        }
    })
    .await
}

async fn send_provider_with_sender<F, Fut>(
    caller: &str,
    state: &GeminiState,
    provider: &str,
    model: &str,
    mut payload: serde_json::Value,
    action: &str,
    mut send_one: F,
) -> Result<(reqwest::Response, creds::Account, SlotMeta), GeminiSendError>
where
    F: FnMut(String, Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
{
    let slots = state.slots_for(provider);
    if slots.is_empty() {
        let (account, access_token) =
            creds::resolve_account(caller, provider, &state.auth_dirs, state.choice(provider))
                .await
                .map_err(|e| {
                    let meta = SlotMeta {
                        slot: 0,
                        len: 1,
                        email: "<auto>".to_string(),
                        project: "<auto>".to_string(),
                        logged: false,
                    };
                    log_slot_presend_failure(
                        caller,
                        provider,
                        model,
                        &meta,
                        account_error_stage(&e),
                        &account_error_message(&e),
                    );
                    GeminiSendError::Account(e)
                })?;
        let meta = SlotMeta {
            slot: 0,
            len: 1,
            email: account.email.clone(),
            project: account.project_id.clone(),
            logged: false,
        };
        set_envelope_project(provider, action, &mut payload, &account.project_id);
        info!(
            "{caller}: {action} -> provider={provider} model={} project={} (account {})",
            model, account.project_id, account.email
        );
        let resp = send_with_signature_fallback(&mut payload, |bytes| {
            send_one(access_token.clone(), bytes)
        })
        .await
        .map_err(GeminiSendError::Transport)?;
        return Ok((resp, account, meta));
    }

    let dirs = state.auth_dirs.clone();
    let accounts = tokio::task::spawn_blocking(move || creds::discover_accounts(&dirs))
        .await
        .unwrap_or_default();
    let len = slots.len();
    let cursor = state.cursor_for(provider);
    let start = cursor.ticket();
    let mut last_rotatable: Option<(reqwest::Response, creds::Account, SlotMeta)> = None;
    let mut last_err: Option<GeminiSendError> = None;

    for attempt in 0..len {
        let ticket = start.wrapping_add(attempt);
        let idx = ticket % len;
        let slot = &slots[idx];
        let (account, access_token) = match creds::resolve_account_from_snapshot(
            caller,
            provider,
            accounts.clone(),
            &slot.email,
            slot.project.as_deref(),
            true,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                let fail_meta = SlotMeta {
                    slot: idx,
                    len,
                    email: slot.email.clone(),
                    project: slot.project.as_deref().unwrap_or("<auto>").to_string(),
                    logged: false,
                };
                log_slot_presend_failure(
                    caller,
                    provider,
                    model,
                    &fail_meta,
                    account_error_stage(&e),
                    &account_error_message(&e),
                );
                if len > 1 {
                    cursor.advance_from(ticket);
                    last_err = Some(GeminiSendError::Account(e));
                    continue;
                }
                return Err(GeminiSendError::Account(e));
            }
        };

        let mut meta = SlotMeta {
            slot: idx,
            len,
            email: account.email.clone(),
            project: account.project_id.clone(),
            logged: false,
        };
        set_envelope_project(provider, action, &mut payload, &account.project_id);
        info!(
            "{caller}: {action} -> provider={provider} {} model={model}",
            meta.display_fields()
        );

        let resp = match send_with_signature_fallback(&mut payload, |bytes| {
            send_one(access_token.clone(), bytes)
        })
        .await
        {
            Ok(r) => r,
            Err(e) => return Err(GeminiSendError::Transport(e)),
        };

        let status = resp.status();
        if len > 1 && should_rotate_status(status) {
            cursor.advance_from(ticket);
            if attempt + 1 < len {
                let (raw, rebuilt) = buffer_response_for_retry(resp).await;
                log_upstream_failure(caller, provider, model, status, Some(&meta), &raw);
                meta.logged = true;
                last_rotatable = Some((rebuilt, account, meta));
                continue;
            }
            return Ok((resp, account, meta));
        }

        let max_requests = state.max_requests_for(provider);
        if len > 1
            && max_requests > 0
            && action != "countTokens"
            && cursor.record_request(ticket, max_requests)
        {
            info!(
                "{caller}: rotating {provider} after {max_requests} requests on {}",
                meta.display_fields()
            );
        }

        return Ok((resp, account, meta));
    }

    if let Some(triple) = last_rotatable {
        return Ok(triple);
    }
    Err(last_err.unwrap_or(GeminiSendError::Account(creds::AccountError::NoCredential)))
}

/// Send an `aicode` generate/stream request, rotating across `[[aicode.accounts]]`
/// with the sticky ring cursor on HTTP 429/401/403 or seat resolution/refresh/licence failure.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_aicode_with_rotation(
    caller: &str,
    client: &reqwest::Client,
    cfg: &AicodeConfig,
    state: &GeminiState,
    experience: &str,
    gemini_body: &[u8],
    action: &str,
    stream: bool,
) -> Result<(reqwest::Response, aicode::Target, SlotMeta), AicodeSendError> {
    let seats = aicode::seat_configs(cfg);
    let len = seats.len();
    let start = state.aicode_cursor.ticket();
    let mut force_skip_sig = false;
    let mut last_rotatable: Option<(reqwest::Response, aicode::Target, SlotMeta)> = None;
    let mut last_err: Option<AicodeSendError> = None;

    for attempt in 0..len {
        let ticket = start.wrapping_add(attempt);
        let idx = ticket % len;
        let seat_cfg = &seats[idx];
        let (target, access_token) = match aicode::resolve(client, seat_cfg, &state.auth_dirs).await
        {
            Ok(v) => v,
            Err(e) => {
                let fail_meta = SlotMeta {
                    slot: idx,
                    len,
                    email: seat_cfg
                        .account_email
                        .as_deref()
                        .unwrap_or("<auto>")
                        .to_string(),
                    project: seat_cfg.project.as_deref().unwrap_or("<auto>").to_string(),
                    logged: false,
                };
                log_slot_presend_failure(
                    caller,
                    models::AICODE,
                    experience,
                    &fail_meta,
                    aicode_error_stage(&e),
                    &e.to_string(),
                );
                if len > 1 {
                    state.aicode_cursor.advance_from(ticket);
                    last_err = Some(AicodeSendError::Aicode(e));
                    continue;
                }
                return Err(AicodeSendError::Aicode(e));
            }
        };

        let mut meta = SlotMeta {
            slot: idx,
            len,
            email: target.email.clone(),
            project: target.project.clone(),
            logged: false,
        };
        let exp_meta =
            aicode::fetch_experience_meta(client, &target, &access_token, experience).await;
        let (mut payload, ids) = translate::gemini_to_aicode(
            gemini_body,
            experience,
            &target.user_tier,
            exp_meta.as_ref().and_then(|m| m.model_enum.as_deref()),
            exp_meta
                .as_ref()
                .map(|m| m.supported_thinking_levels.as_slice()),
        );
        if force_skip_sig {
            translate::skip_thought_signatures(&mut payload);
        }

        info!(
            "{caller}: {action} -> provider=aicode {} experience={experience} location={} tier={}",
            meta.display_fields(),
            target.location,
            target.user_tier
        );

        let (resp, used_sentinel) = match send_with_signature_fallback_flag(&mut payload, |bytes| {
            aicode::send_request(
                client,
                &target,
                &access_token,
                bytes,
                action,
                stream,
                &ids,
            )
        })
        .await
        {
            Ok(v) => v,
            Err(e) => return Err(AicodeSendError::Transport(e)),
        };
        if used_sentinel {
            force_skip_sig = true;
        }

        let status = resp.status();
        if len > 1 && should_rotate_status(status) {
            state.aicode_cursor.advance_from(ticket);
            if attempt + 1 < len {
                let (raw, rebuilt) = buffer_response_for_retry(resp).await;
                log_upstream_failure(
                    caller,
                    models::AICODE,
                    experience,
                    status,
                    Some(&meta),
                    &raw,
                );
                meta.logged = true;
                last_rotatable = Some((rebuilt, target, meta));
                continue;
            }
            return Ok((resp, target, meta));
        }

        if len > 1
            && cfg.max_requests_per_slot > 0
            && action != "countTokens"
            && state
                .aicode_cursor
                .record_request(ticket, cfg.max_requests_per_slot)
        {
            info!(
                "{caller}: rotating aicode after {} requests on {}",
                cfg.max_requests_per_slot,
                meta.display_fields()
            );
        }

        return Ok((resp, target, meta));
    }

    if let Some(triple) = last_rotatable {
        return Ok(triple);
    }
    Err(last_err.unwrap_or(AicodeSendError::Aicode(aicode::AicodeError::Disabled)))
}

/// Borrow `gemini-cli`'s `countTokens` endpoint for `aicode`, walking
/// `[[aicode.accounts]]` from the sticky cursor when multiple seats exist.
pub(crate) async fn send_aicode_count_tokens_with_rotation(
    caller: &str,
    client: &reqwest::Client,
    cfg: &AicodeConfig,
    state: &GeminiState,
    payload_bytes: Vec<u8>,
) -> Result<(reqwest::Response, creds::Account, SlotMeta), AicodeSendError> {
    let seats = aicode::seat_configs(cfg);
    let len = seats.len();
    let start = state.aicode_cursor.ticket();
    let mut last_rotatable: Option<(reqwest::Response, creds::Account, SlotMeta)> = None;
    let mut last_err: Option<AicodeSendError> = None;

    for attempt in 0..len {
        let ticket = start.wrapping_add(attempt);
        let idx = ticket % len;
        let seat_cfg = &seats[idx];
        let seat_project = seat_cfg.project.as_deref().unwrap_or("<auto>").to_string();
        let account = match aicode::resolve_account(seat_cfg, &state.auth_dirs).await {
            Ok(a) => a,
            Err(e) => {
                let fail_meta = SlotMeta {
                    slot: idx,
                    len,
                    email: seat_cfg
                        .account_email
                        .as_deref()
                        .unwrap_or("<auto>")
                        .to_string(),
                    project: seat_project,
                    logged: false,
                };
                log_slot_presend_failure(
                    caller,
                    models::AICODE,
                    "countTokens",
                    &fail_meta,
                    aicode_error_stage(&e),
                    &e.to_string(),
                );
                if len > 1 {
                    state.aicode_cursor.advance_from(ticket);
                    last_err = Some(AicodeSendError::Aicode(e));
                    continue;
                }
                return Err(AicodeSendError::Aicode(e));
            }
        };
        let mut meta = SlotMeta {
            slot: idx,
            len,
            email: account.email.clone(),
            project: seat_project,
            logged: false,
        };
        let access_token = match creds::ensure_fresh(&account).await {
            Ok(t) => t,
            Err(e) => {
                let err = aicode::AicodeError::Refresh(format!("Auth refresh failed: {e}"));
                log_slot_presend_failure(
                    caller,
                    models::AICODE,
                    "countTokens",
                    &meta,
                    aicode_error_stage(&err),
                    &err.to_string(),
                );
                if len > 1 {
                    state.aicode_cursor.advance_from(ticket);
                    last_err = Some(AicodeSendError::Aicode(err));
                    continue;
                }
                return Err(AicodeSendError::Aicode(err));
            }
        };
        let resp = match provider::send_request(
            client,
            models::GEMINI_CLI,
            "",
            &access_token,
            payload_bytes.clone(),
            "countTokens",
            false,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => return Err(AicodeSendError::Transport(e)),
        };
        let status = resp.status();
        if len > 1 && should_rotate_status(status) {
            state.aicode_cursor.advance_from(ticket);
            if attempt + 1 < len {
                let (raw, rebuilt) = buffer_response_for_retry(resp).await;
                log_upstream_failure(
                    caller,
                    models::AICODE,
                    "countTokens",
                    status,
                    Some(&meta),
                    &raw,
                );
                meta.logged = true;
                last_rotatable = Some((rebuilt, account, meta));
                continue;
            }
            return Ok((resp, account, meta));
        }
        return Ok((resp, account, meta));
    }

    if let Some(triple) = last_rotatable {
        return Ok(triple);
    }
    Err(last_err.unwrap_or(AicodeSendError::Aicode(aicode::AicodeError::Disabled)))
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
        let payload = translate::gemini_to_gemini_cli(&body, "", "", "countTokens");
        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
        let (resp, _account, meta) = match send_aicode_count_tokens_with_rotation(
            "aicode",
            client,
            cfg,
            state,
            bytes,
        )
        .await
        {
            Ok(v) => v,
            Err(AicodeSendError::Aicode(e)) => {
                return aicode_error_response(&e);
            }
            Err(AicodeSendError::Transport(e)) => {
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
            log_upstream_failure("aicode", models::AICODE, "countTokens", status, Some(&meta), &raw);
        }
        return json_response(code, raw.to_vec());
    }

    let (resp, _target, meta) = match send_aicode_with_rotation(
        "aicode",
        client,
        cfg,
        state,
        experience,
        &body,
        upstream_action,
        stream,
    )
    .await
    {
        Ok(v) => v,
        Err(AicodeSendError::Aicode(e)) => {
            return aicode_error_response(&e);
        }
        Err(AicodeSendError::Transport(e)) => {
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
        log_upstream_failure("aicode", models::AICODE, experience, status, Some(&meta), &raw);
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
    payload: &mut serde_json::Value,
    send: F,
) -> reqwest::Result<reqwest::Response>
where
    F: FnMut(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
{
    send_with_signature_fallback_flag(payload, send)
        .await
        .map(|(resp, _)| resp)
}

async fn send_with_signature_fallback_flag<F, Fut>(
    payload: &mut serde_json::Value,
    mut send: F,
) -> reqwest::Result<(reqwest::Response, bool)>
where
    F: FnMut(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
{
    let resp = send(serde_json::to_vec(payload).unwrap_or_default()).await?;
    if resp.status() != StatusCode::BAD_REQUEST {
        return Ok((resp, false));
    }
    let headers = resp.headers().clone();
    let raw = resp.bytes().await.unwrap_or_default();
    if translate::is_signature_refusal(&raw) && translate::skip_thought_signatures(payload) {
        warn!(
            "gemini: upstream refused a thought signature the client sent; retrying with the sentinel: {}",
            String::from_utf8_lossy(&raw)
        );
        let retry = send(serde_json::to_vec(payload).unwrap_or_default()).await?;
        return Ok((retry, true));
    }
    let mut refused = Response::new(raw);
    *refused.status_mut() = StatusCode::BAD_REQUEST;
    *refused.headers_mut() = headers;
    Ok((reqwest::Response::from(refused), false))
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
        let set = GeminiState::new(
            Vec::new(),
            None,
            HashMap::new(),
            None,
            AntigravityConfig {
                account_email: Some("me@example.com".to_string()),
                ..Default::default()
            },
            GeminiCliConfig::default(),
        );
        assert!(matches!(set.choice(models::ANTIGRAVITY), creds::Choice::Email(Some("me@example.com"))));
        assert!(matches!(set.choice(models::GEMINI_CLI), creds::Choice::First));
        let unset = GeminiState::new(
            Vec::new(),
            None,
            HashMap::new(),
            None,
            AntigravityConfig::default(),
            GeminiCliConfig::default(),
        );
        assert!(matches!(unset.choice(models::ANTIGRAVITY), creds::Choice::Email(None)));
    }

    fn fresh_gemini_cred(dir: &std::path::Path, file: &str, email: &str, project_id: &str, token: &str) {
        let expiry = (chrono::Utc::now() + chrono::Duration::hours(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        std::fs::write(
            dir.join(file),
            serde_json::json!({
                "type": "gemini",
                "email": email,
                "project_id": project_id,
                "token": {
                    "access_token": token,
                    "refresh_token": "rt",
                    "expiry": expiry,
                }
            })
            .to_string(),
        )
        .unwrap();
    }

    fn fresh_antigravity_cred(dir: &std::path::Path, file: &str, email: &str, project_id: &str, token: &str) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        std::fs::write(
            dir.join(file),
            serde_json::json!({
                "type": "antigravity",
                "email": email,
                "project_id": project_id,
                "access_token": token,
                "refresh_token": "rt",
                "timestamp": now_ms,
                "expires_in": 3600,
            })
            .to_string(),
        )
        .unwrap();
    }

    fn http_resp(status: u16, body: &str) -> reqwest::Response {
        let mut r = Response::new(Bytes::from(body.to_string()));
        *r.status_mut() = StatusCode::from_u16(status).unwrap();
        reqwest::Response::from(r)
    }

    fn state_with_slots(dir: std::path::PathBuf, accounts: Vec<AccountSlot>) -> GeminiState {
        GeminiState::new(
            vec![dir],
            None,
            HashMap::new(),
            None,
            AntigravityConfig::default(),
            GeminiCliConfig {
                accounts,
                max_requests_per_slot: 0,
            },
        )
    }

    #[tokio::test]
    async fn sticky_rotation_advances_on_429_stays_and_wraps() {
        let dir = std::env::temp_dir().join(format!("gemini-rot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        fresh_gemini_cred(&dir, "gemini-one.json", "one@example.com", "proj-file", "tok-1");
        fresh_gemini_cred(&dir, "gemini-two.json", "two@example.com", "proj-2", "tok-2");
        let original = std::fs::read_to_string(dir.join("gemini-one.json")).unwrap();

        let state = state_with_slots(
            dir.clone(),
            vec![
                crate::config::AccountSlot {
                    email: "one@example.com".into(),
                    project: Some("proj-override-a".into()),
                },
                crate::config::AccountSlot {
                    email: "one@example.com".into(),
                    project: Some("proj-override-b".into()),
                },
                crate::config::AccountSlot {
                    email: "two@example.com".into(),
                    project: None,
                },
            ],
        );

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let payload = serde_json::json!({ "project": "", "model": "m", "request": {} });

        // First call: slot 0 returns 429 -> rotates to slot 1 (same email, project override b) -> 200.
        let s = seen.clone();
        let (resp, acc, meta) = send_provider_with_sender("test", &state, models::GEMINI_CLI, "m", payload.clone(), "generateContent", move |tok, body| {
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let proj = v["project"].as_str().unwrap_or("").to_string();
            s.lock().unwrap().push((tok.clone(), proj.clone()));
            let out = if proj == "proj-override-a" {
                http_resp(429, "quota")
            } else {
                http_resp(200, "{}")
            };
            async move { Ok(out) }
        })
        .await
        .ok()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(acc.project_id, "proj-override-b");
        assert_eq!(
            meta,
            SlotMeta {
                slot: 1,
                len: 3,
                email: "one@example.com".into(),
                project: "proj-override-b".into(),
                logged: false,
            }
        );
        assert_eq!(state.gemini_cli_cursor.current(3), 1);

        // Second call starts directly at slot 1 and stays there.
        let s = seen.clone();
        let (resp, _, meta) = send_provider_with_sender("test", &state, models::GEMINI_CLI, "m", payload.clone(), "generateContent", move |tok, body| {
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            s.lock().unwrap().push((tok, v["project"].as_str().unwrap_or("").to_string()));
            async move { Ok(http_resp(200, "{}")) }
        })
        .await
        .ok()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(meta.slot, 1);
        assert_eq!(state.gemini_cli_cursor.current(3), 1);

        // Third call: slot 1 returns 429 -> moves to slot 2 (bob's file project).
        let s = seen.clone();
        let (resp, acc, meta) = send_provider_with_sender("test", &state, models::GEMINI_CLI, "m", payload.clone(), "generateContent", move |tok, body| {
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let proj = v["project"].as_str().unwrap_or("").to_string();
            s.lock().unwrap().push((tok.clone(), proj.clone()));
            let out = if proj == "proj-override-b" {
                http_resp(429, "quota")
            } else {
                http_resp(200, "{}")
            };
            async move { Ok(out) }
        })
        .await
        .ok()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(acc.email, "two@example.com");
        assert_eq!(acc.project_id, "proj-2");
        assert_eq!(
            meta,
            SlotMeta {
                slot: 2,
                len: 3,
                email: "two@example.com".into(),
                project: "proj-2".into(),
                logged: false,
            }
        );
        assert_eq!(state.gemini_cli_cursor.current(3), 2);

        // Fourth call: slot 2 returns 429 -> wraps to slot 0.
        let s = seen.clone();
        let (resp, acc, meta) = send_provider_with_sender("test", &state, models::GEMINI_CLI, "m", payload.clone(), "generateContent", move |tok, body| {
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let proj = v["project"].as_str().unwrap_or("").to_string();
            s.lock().unwrap().push((tok.clone(), proj.clone()));
            let out = if tok == "tok-2" {
                http_resp(429, "quota")
            } else {
                http_resp(200, "{}")
            };
            async move { Ok(out) }
        })
        .await
        .ok()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(acc.project_id, "proj-override-a");
        assert_eq!(
            meta,
            SlotMeta {
                slot: 0,
                len: 3,
                email: "one@example.com".into(),
                project: "proj-override-a".into(),
                logged: false,
            }
        );
        assert_eq!(state.gemini_cli_cursor.current(3), 0);

        // Verify the credential file on disk was never mutated by project overrides.
        assert_eq!(std::fs::read_to_string(dir.join("gemini-one.json")).unwrap(), original);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("tok-1".into(), "proj-override-a".into()),
                ("tok-1".into(), "proj-override-b".into()),
                ("tok-1".into(), "proj-override-b".into()),
                ("tok-1".into(), "proj-override-b".into()),
                ("tok-2".into(), "proj-2".into()),
                ("tok-2".into(), "proj-2".into()),
                ("tok-1".into(), "proj-override-a".into()),
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn non_429_does_not_rotate_and_signature_fallback_carries_across_429() {
        let dir = std::env::temp_dir().join(format!("gemini-rot-edge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        fresh_gemini_cred(&dir, "gemini-one.json", "one@example.com", "p1", "tok-1");
        fresh_gemini_cred(&dir, "gemini-two.json", "two@example.com", "p2", "tok-2");

        let state = state_with_slots(
            dir.clone(),
            vec![
                crate::config::AccountSlot { email: "missing@example.com".into(), project: None },
                crate::config::AccountSlot { email: "one@example.com".into(), project: None },
                crate::config::AccountSlot { email: "two@example.com".into(), project: None },
            ],
        );

        // Missing slot 0 is skipped -> slot 1 returns 400 non-signature -> stops on slot 1 without touching slot 2.
        let hits = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let h = hits.clone();
        let (resp, acc, meta) = send_provider_with_sender(
            "test",
            &state,
            models::GEMINI_CLI,
            "m",
            serde_json::json!({ "project": "", "model": "m", "request": {} }),
            "generateContent",
            move |tok, _| {
                h.lock().unwrap().push(tok);
                async move { Ok(http_resp(400, "bad request")) }
            },
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(acc.email, "one@example.com");
        assert_eq!(
            meta,
            SlotMeta {
                slot: 1,
                len: 3,
                email: "one@example.com".into(),
                project: "p1".into(),
                logged: false,
            }
        );
        assert_eq!(state.gemini_cli_cursor.current(3), 1);
        assert_eq!(*hits.lock().unwrap(), vec!["tok-1".to_string()]);

        // Signature refusal on slot 1 -> retries sentinel on slot 1 -> hits 429 -> slot 2 gets sentinel immediately.
        let sig_payload = serde_json::json!({
            "project": "",
            "model": "m",
            "request": {
                "contents": [{
                    "role": "model",
                    "parts": [{ "functionCall": { "name": "ls", "args": {} }, "thoughtSignature": "bad-sig" }]
                }]
            }
        });
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let s = seen.clone();
        let (resp, acc, meta) = send_provider_with_sender("test", &state, models::GEMINI_CLI, "m", sig_payload, "generateContent", move |tok, body| {
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let sig = v["request"]["contents"][0]["parts"][0]["thoughtSignature"].as_str().unwrap_or("").to_string();
            s.lock().unwrap().push((tok.clone(), sig.clone()));
            let out = if tok == "tok-1" && sig == "bad-sig" {
                http_resp(400, "Invalid thought signature.")
            } else if tok == "tok-1" {
                http_resp(429, "quota")
            } else {
                http_resp(200, "{}")
            };
            async move { Ok(out) }
        })
        .await
        .ok()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(acc.email, "two@example.com");
        assert_eq!(
            meta,
            SlotMeta {
                slot: 2,
                len: 3,
                email: "two@example.com".into(),
                project: "p2".into(),
                logged: false,
            }
        );
        assert_eq!(state.gemini_cli_cursor.current(3), 2);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("tok-1".into(), "bad-sig".into()),
                ("tok-1".into(), "skip_thought_signature_validator".into()),
                ("tok-2".into(), "skip_thought_signature_validator".into()),
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn all_slots_429_tries_each_once_and_returns_429() {
        let dir = std::env::temp_dir().join(format!("gemini-rot-all429-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        fresh_gemini_cred(&dir, "gemini-one.json", "one@example.com", "p1", "tok-1");
        fresh_gemini_cred(&dir, "gemini-two.json", "two@example.com", "p2", "tok-2");
        let state = state_with_slots(
            dir.clone(),
            vec![
                crate::config::AccountSlot { email: "one@example.com".into(), project: None },
                crate::config::AccountSlot { email: "two@example.com".into(), project: None },
            ],
        );
        let hits = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let h = hits.clone();
        let (resp, _, meta) = send_provider_with_sender(
            "test",
            &state,
            models::GEMINI_CLI,
            "m",
            serde_json::json!({ "project": "", "model": "m", "request": {} }),
            "generateContent",
            move |tok, _| {
                h.lock().unwrap().push(tok);
                async move { Ok(http_resp(429, "quota")) }
            },
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            meta,
            SlotMeta {
                slot: 1,
                len: 2,
                email: "two@example.com".into(),
                project: "p2".into(),
                logged: false,
            }
        );
        assert_eq!(*hits.lock().unwrap(), vec!["tok-1".to_string(), "tok-2".to_string()]);
        assert_eq!(state.gemini_cli_cursor.current(2), 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn should_rotate_status_matches_429_401_403() {
        for s in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
        ] {
            assert!(should_rotate_status(s), "{s} should rotate");
        }
        for s in [
            StatusCode::OK,
            StatusCode::BAD_REQUEST,
            StatusCode::NOT_FOUND,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(!should_rotate_status(s), "{s} should not rotate");
        }
    }

    #[tokio::test]
    async fn unauthorized_and_forbidden_advance_and_bound_attempts() {
        let dir = std::env::temp_dir().join(format!("gemini-rot-401-403-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        fresh_gemini_cred(&dir, "gemini-one.json", "one@example.com", "p1", "tok-1");
        fresh_gemini_cred(&dir, "gemini-two.json", "two@example.com", "p2", "tok-2");
        fresh_gemini_cred(&dir, "gemini-three.json", "three@example.com", "p3", "tok-3");
        let state = state_with_slots(
            dir.clone(),
            vec![
                crate::config::AccountSlot { email: "one@example.com".into(), project: None },
                crate::config::AccountSlot { email: "two@example.com".into(), project: None },
                crate::config::AccountSlot { email: "three@example.com".into(), project: None },
            ],
        );
        let payload = serde_json::json!({ "project": "", "model": "m", "request": {} });

        // Slot 0 returns 401 -> slot 1 returns 403 -> slot 2 returns 200; cursor stays on slot 2.
        let hits = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let h = hits.clone();
        let (resp, _, meta) = send_provider_with_sender(
            "test",
            &state,
            models::GEMINI_CLI,
            "m",
            payload.clone(),
            "generateContent",
            move |tok, _| {
                h.lock().unwrap().push(tok.clone());
                let out = match tok.as_str() {
                    "tok-1" => http_resp(401, "unauth"),
                    "tok-2" => http_resp(403, "no permission"),
                    _ => http_resp(200, "{}"),
                };
                async move { Ok(out) }
            },
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            meta,
            SlotMeta {
                slot: 2,
                len: 3,
                email: "three@example.com".into(),
                project: "p3".into(),
                logged: false,
            }
        );
        assert_eq!(state.gemini_cli_cursor.current(3), 2);
        assert_eq!(
            *hits.lock().unwrap(),
            vec!["tok-1".to_string(), "tok-2".to_string(), "tok-3".to_string()]
        );

        // When all slots return 403, tries each once from cursor (2, 0, 1) and returns the last 403 with body preserved.
        let hits = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let h = hits.clone();
        let (resp, _, meta) = send_provider_with_sender(
            "test",
            &state,
            models::GEMINI_CLI,
            "m",
            payload,
            "generateContent",
            move |tok, _| {
                h.lock().unwrap().push(tok.clone());
                let body = format!("denied:{tok}");
                async move { Ok(http_resp(403, &body)) }
            },
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(resp.text().await.unwrap(), "denied:tok-2");
        assert_eq!(
            meta,
            SlotMeta {
                slot: 1,
                len: 3,
                email: "two@example.com".into(),
                project: "p2".into(),
                logged: false,
            }
        );
        assert_eq!(
            *hits.lock().unwrap(),
            vec!["tok-3".to_string(), "tok-1".to_string(), "tok-2".to_string()]
        );
        assert_eq!(state.gemini_cli_cursor.current(3), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn last_rotatable_response_survives_trailing_presend_failure() {
        let dir = std::env::temp_dir().join(format!("gemini-rot-trailing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        fresh_gemini_cred(&dir, "gemini-one.json", "one@example.com", "p1", "tok-1");
        let state = state_with_slots(
            dir.clone(),
            vec![
                crate::config::AccountSlot { email: "one@example.com".into(), project: None },
                crate::config::AccountSlot { email: "missing@example.com".into(), project: None },
            ],
        );
        let (resp, _, meta) = send_provider_with_sender(
            "test",
            &state,
            models::GEMINI_CLI,
            "m",
            serde_json::json!({ "project": "", "model": "m", "request": {} }),
            "generateContent",
            |_, _| async move { Ok(http_resp(429, "quota-body")) },
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp.text().await.unwrap(), "quota-body");
        assert_eq!(
            meta,
            SlotMeta {
                slot: 0,
                len: 2,
                email: "one@example.com".into(),
                project: "p1".into(),
                logged: true,
            }
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn slot_meta_display_and_error_formatting() {
        let meta = SlotMeta {
            slot: 1,
            len: 3,
            email: "user@example.com".into(),
            project: "my-proj".into(),
            logged: false,
        };
        assert_eq!(
            meta.display_fields(),
            "slot=1/3 account=user@example.com project=my-proj"
        );
        assert_eq!(
            upstream_error_message(Some(&meta), b"denied"),
            "Upstream error (slot=1/3 account=user@example.com project=my-proj): denied"
        );
        assert_eq!(upstream_error_message(None, b"denied"), "Upstream error: denied");

        // `/v1beta` keeps Google's raw error JSON untouched.
        let raw_google = r#"{"error":{"code":403,"message":"denied","details":[]}}"#;
        let out = finish_gemini_response(
            http_resp(403, raw_google),
            models::GEMINI_CLI,
            "m",
            Some(&meta),
            "generateContent",
            false,
        )
        .await;
        assert_eq!(out.status(), StatusCode::FORBIDDEN);
        let body = http_body_util::BodyExt::collect(out.into_body())
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(body.as_ref(), raw_google.as_bytes());
    }

    #[tokio::test]
    async fn antigravity_rotation_uses_its_own_cursor_and_project_rules() {
        let dir = std::env::temp_dir().join(format!("ag-rot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        fresh_antigravity_cred(&dir, "antigravity-one.json", "one@example.com", "ag-p1", "ag-tok-1");
        fresh_antigravity_cred(&dir, "antigravity-two.json", "two@example.com", "ag-p2", "ag-tok-2");

        let state = GeminiState::new(
            vec![dir.clone()],
            None,
            HashMap::new(),
            None,
            AntigravityConfig {
                account_email: Some("unused@example.com".into()),
                accounts: vec![
                    AccountSlot {
                        email: "one@example.com".into(),
                        project: Some("ag-override".into()),
                    },
                    AccountSlot {
                        email: "two@example.com".into(),
                        project: None,
                    },
                ],
                max_requests_per_slot: 0,
            },
            GeminiCliConfig::default(),
        );
        // Set `gemini_cli_cursor` differently to prove cursors are independent.
        state.gemini_cli_cursor.advance_from(0);

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, Option<String>)>::new()));
        let s = seen.clone();
        let (resp, acc, meta) = send_provider_with_sender(
            "test",
            &state,
            models::ANTIGRAVITY,
            "claude-sonnet-4-6",
            serde_json::json!({ "project": "stale", "model": "claude-sonnet-4-6", "request": {} }),
            "generateContent",
            move |tok, body| {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                s.lock().unwrap().push((
                    tok.clone(),
                    v.get("project").and_then(|p| p.as_str()).map(str::to_string),
                ));
                let out = if tok == "ag-tok-1" {
                    http_resp(429, "quota")
                } else {
                    http_resp(200, "{}")
                };
                async move { Ok(out) }
            },
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(acc.email, "two@example.com");
        assert_eq!(
            meta,
            SlotMeta {
                slot: 1,
                len: 2,
                email: "two@example.com".into(),
                project: "ag-p2".into(),
                logged: false,
            }
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("ag-tok-1".into(), Some("ag-override".into())),
                ("ag-tok-2".into(), Some("ag-p2".into())),
            ]
        );
        assert_eq!(state.antigravity_cursor.current(2), 1);

        // Verify empty project_id removes top-level `project` for antigravity generate requests,
        // while keeping it for gemini-cli.
        let mut ag_payload = serde_json::json!({ "project": "stale", "model": "m", "request": {} });
        set_envelope_project(models::ANTIGRAVITY, "generateContent", &mut ag_payload, "");
        assert!(ag_payload.get("project").is_none());
        set_envelope_project(models::ANTIGRAVITY, "generateContent", &mut ag_payload, "ag-override");
        assert_eq!(ag_payload["project"], "ag-override");
        let mut cli_payload = serde_json::json!({ "project": "", "model": "m", "request": {} });
        set_envelope_project(models::GEMINI_CLI, "generateContent", &mut cli_payload, "");
        assert_eq!(cli_payload["project"], "");

        // When `[[antigravity.accounts]]` is empty and multiple creds exist with no `account_email`,
        // ambiguity refusal (`Choice::Email(None)`) is preserved.
        let ambiguous = GeminiState::new(
            vec![dir.clone()],
            None,
            HashMap::new(),
            None,
            AntigravityConfig::default(),
            GeminiCliConfig::default(),
        );
        let err = send_provider_with_sender(
            "test",
            &ambiguous,
            models::ANTIGRAVITY,
            "m",
            serde_json::json!({ "project": "", "model": "m", "request": {} }),
            "generateContent",
            |_, _| async move { Ok(http_resp(200, "{}")) },
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(err, GeminiSendError::Account(creds::AccountError::Selection(_))));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn resolve_provider_for_models_supports_antigravity_slots_and_fallback() {
        let dir = std::env::temp_dir().join(format!("ag-models-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        fresh_antigravity_cred(&dir, "antigravity-one.json", "one@example.com", "ag-p1", "ag-tok-1");
        fresh_antigravity_cred(&dir, "antigravity-two.json", "two@example.com", "ag-p2", "ag-tok-2");

        // Non-empty slots obey `antigravity_cursor`, skip missing slots without advancing cursor,
        // and apply in-memory `project` overrides.
        let with_slots = GeminiState::new(
            vec![dir.clone()],
            None,
            HashMap::new(),
            None,
            AntigravityConfig {
                account_email: None,
                accounts: vec![
                    AccountSlot { email: "one@example.com".into(), project: Some("ag-override".into()) },
                    AccountSlot { email: "missing@example.com".into(), project: None },
                    AccountSlot { email: "two@example.com".into(), project: None },
                ],
                max_requests_per_slot: 0,
            },
            GeminiCliConfig::default(),
        );
        let (acc, tok) = resolve_provider_for_models(&with_slots, models::ANTIGRAVITY)
            .await
            .ok()
            .unwrap();
        assert_eq!(acc.email, "one@example.com");
        assert_eq!(acc.project_id, "ag-override");
        assert_eq!(tok, "ag-tok-1");

        with_slots.antigravity_cursor.advance_from(0);
        let (acc, tok) = resolve_provider_for_models(&with_slots, models::ANTIGRAVITY)
            .await
            .ok()
            .unwrap();
        assert_eq!(acc.email, "two@example.com");
        assert_eq!(acc.project_id, "ag-p2");
        assert_eq!(tok, "ag-tok-2");
        assert_eq!(with_slots.antigravity_cursor.current(3), 1);

        // Empty slots fall back to `account_email` (`Choice::Email`).
        let by_email = GeminiState::new(
            vec![dir.clone()],
            None,
            HashMap::new(),
            None,
            AntigravityConfig {
                account_email: Some("one@example.com".into()),
                ..Default::default()
            },
            GeminiCliConfig::default(),
        );
        let (acc, tok) = resolve_provider_for_models(&by_email, models::ANTIGRAVITY)
            .await
            .ok()
            .unwrap();
        assert_eq!(acc.email, "one@example.com");
        assert_eq!(tok, "ag-tok-1");

        // Empty slots with no `account_email` refuse ambiguous credentials.
        let ambiguous = GeminiState::new(
            vec![dir.clone()],
            None,
            HashMap::new(),
            None,
            AntigravityConfig::default(),
            GeminiCliConfig::default(),
        );
        let err = resolve_provider_for_models(&ambiguous, models::ANTIGRAVITY)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, creds::AccountError::Selection(_)));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn max_requests_per_slot_rotates_generation_and_skips_count_tokens() {
        let dir = std::env::temp_dir().join(format!("gemini-max-req-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        fresh_gemini_cred(&dir, "gemini-one.json", "one@example.com", "p1", "tok-1");
        fresh_gemini_cred(&dir, "gemini-two.json", "two@example.com", "p2", "tok-2");
        let state = GeminiState::new(
            vec![dir.clone()],
            None,
            HashMap::new(),
            None,
            AntigravityConfig::default(),
            GeminiCliConfig {
                accounts: vec![
                    AccountSlot { email: "one@example.com".into(), project: None },
                    AccountSlot { email: "two@example.com".into(), project: None },
                ],
                max_requests_per_slot: 2,
            },
        );
        let payload = serde_json::json!({ "project": "", "model": "m", "request": {} });

        // First generation request stays on slot 0.
        let (_, _, meta) = send_provider_with_sender(
            "test",
            &state,
            models::GEMINI_CLI,
            "m",
            payload.clone(),
            "generateContent",
            |_, _| async { Ok(http_resp(200, "{}")) },
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(meta.slot, 0);
        assert_eq!(state.gemini_cli_cursor.ticket(), 0);

        // countTokens must not count toward max_requests_per_slot.
        let (_, _, meta) = send_provider_with_sender(
            "test",
            &state,
            models::GEMINI_CLI,
            "m",
            payload.clone(),
            "countTokens",
            |_, _| async { Ok(http_resp(200, "{}")) },
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(meta.slot, 0);
        assert_eq!(state.gemini_cli_cursor.ticket(), 0);

        // Second generation request completes on slot 0 and advances cursor to slot 1.
        let (_, _, meta) = send_provider_with_sender(
            "test",
            &state,
            models::GEMINI_CLI,
            "m",
            payload.clone(),
            "generateContent",
            |_, _| async { Ok(http_resp(200, "{}")) },
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(meta.slot, 0);
        assert_eq!(state.gemini_cli_cursor.current(2), 1);

        // Next request lands on slot 1 and advances count to 1/2.
        let (_, _, meta) = send_provider_with_sender(
            "test",
            &state,
            models::GEMINI_CLI,
            "m",
            payload.clone(),
            "generateContent",
            |_, _| async { Ok(http_resp(200, "{}")) },
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(meta.slot, 1);
        assert_eq!(state.gemini_cli_cursor.current(2), 1);

        // A 429 on slot 1 advances to slot 0 and resets the count (so slot 0 gets 2 fresh requests).
        let (_, _, meta) = send_provider_with_sender(
            "test",
            &state,
            models::GEMINI_CLI,
            "m",
            payload.clone(),
            "generateContent",
            |tok, _| {
                let out = if tok == "tok-2" {
                    http_resp(429, "quota")
                } else {
                    http_resp(200, "{}")
                };
                async move { Ok(out) }
            },
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(meta.slot, 0);
        assert_eq!(state.gemini_cli_cursor.current(2), 0);

        // One more request stays on slot 0 (count 2/2 triggers the rotation afterward).
        let (_, _, meta) = send_provider_with_sender(
            "test",
            &state,
            models::GEMINI_CLI,
            "m",
            payload,
            "generateContent",
            |_, _| async { Ok(http_resp(200, "{}")) },
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(meta.slot, 0);
        assert_eq!(state.gemini_cli_cursor.current(2), 1);

        std::fs::remove_dir_all(&dir).ok();
    }
}
