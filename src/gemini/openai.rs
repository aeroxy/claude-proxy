//! OpenAI Chat Completions API surface (`POST /v1/chat/completions`) driven by
//! the `gemini-cli` / `antigravity` upstreams.
//!
//! Mirrors `anthropic.rs` (the `/v1/messages` surface) but translates the
//! OpenAI Chat Completions envelope instead of the Anthropic one. The provider
//! is selected by a prefix on the body's `model` (`gemini-cli/<model>` or
//! `antigravity/<model>`), parsed by [`super::models::split_model`]. Unprefixed
//! models are not ours — the caller (`openai` aggregator, or the plain-HTTP
//! dispatch in `proxy.rs`) must fall through.
//!
//! Origin mode only: served from the plain-HTTP branch of the proxy. There is
//! no MITM gate (we do not intercept `api.openai.com`).

use std::sync::Arc;

use hyper::body::Bytes;
use hyper::{Method, Response, StatusCode};
use serde_json::Value;
use tracing::{info, warn};

use crate::gemini::{creds, models, provider, translate, GeminiState};
use crate::proxy::{full_body, ProxyBody};

use super::openai_translate::{gemini_to_openai_nonstream, openai_to_gemini, OpenAIStream};

/// True if `path` is the Chat Completions route we serve.
pub fn is_chat_completions_path(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    path == "/v1/chat/completions"
}

/// True if the body's `model` carries one of our provider prefixes. Used to
/// decide whether to hijack the request from the `[[openai]]` aggregator.
pub fn model_has_provider_prefix(body: &[u8]) -> bool {
    let req: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let model = req.get("model").and_then(|m| m.as_str()).unwrap_or("");
    models::split_model(model).is_some()
}

/// Handle an OpenAI Chat Completions request. Returns `None` if the path isn't
/// ours.
pub async fn try_handle(
    method: &Method,
    path: &str,
    body: Bytes,
    client: &reqwest::Client,
    state: &Arc<GeminiState>,
) -> Option<Response<ProxyBody>> {
    let path_only = path.split('?').next().unwrap_or(path);
    if !is_chat_completions_path(path_only) {
        return None;
    }

    info!(
        "OpenAI Chat Completions (gemini) request: {} {}",
        method, path
    );

    if method != Method::POST {
        return Some(error_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "Only POST is supported",
            "invalid_request_error",
        ));
    }

    Some(handle_chat_completions(body, client, state).await)
}

fn account_error(provider: &str, err: creds::AccountError) -> Response<ProxyBody> {
    match err {
        creds::AccountError::NoCredential => error_response(
            StatusCode::UNAUTHORIZED,
            &format!(
                "No credential for provider '{provider}'. Run `claude-proxy login {}`.",
                login_name(provider)
            ),
            "authentication_error",
        ),
        creds::AccountError::Selection(msg) => {
            error_response(StatusCode::UNAUTHORIZED, &msg, "authentication_error")
        }
        creds::AccountError::RefreshFailed(msg) | creds::AccountError::OnboardFailed(msg) => {
            error_response(StatusCode::BAD_GATEWAY, &msg, "api_error")
        }
    }
}

/// Prepare a `vertex` request (the `gemini-cli` and `antigravity` paths go
/// through `super::send_provider_with_rotation` directly).
async fn prepare_vertex(req: &Value) -> Result<(Vec<u8>, String), Response<ProxyBody>> {
    let access_token = match creds::get_vertex_token().await {
        Ok(t) => t,
        Err(e) => {
            warn!("openai: Vertex token fetch failed: {}", e);
            return Err(error_response(
                StatusCode::BAD_GATEWAY,
                &format!("Auth refresh failed: {e}"),
                "api_error",
            ));
        }
    };
    let gemini_body = openai_to_gemini(req);
    let gemini_bytes = serde_json::to_vec(&gemini_body).unwrap_or_default();
    Ok((gemini_bytes, access_token))
}

async fn handle_chat_completions(
    body: Bytes,
    client: &reqwest::Client,
    state: &Arc<GeminiState>,
) -> Response<ProxyBody> {
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                &format!("Invalid JSON: {e}"),
                "invalid_request_error",
            )
        }
    };
    let model_full = req.get("model").and_then(|m| m.as_str()).unwrap_or("");
    let stream = req.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);

    let (provider_name, bare_model) = match models::split_model(model_full) {
        Some(p) => p,
        None => {
            return error_response(
                StatusCode::NOT_FOUND,
                &format!(
                    "Model must be prefixed with the provider, e.g. `gemini-cli/gemini-2.5-pro` or `antigravity/claude-sonnet-4-6` (got `{model_full}`)."
                ),
                "not_found_error",
            )
        }
    };
    let action = if stream {
        "streamGenerateContent"
    } else {
        "generateContent"
    };

    let (resp, slot_meta) = if matches!(provider_name, models::GEMINI_CLI | models::ANTIGRAVITY) {
        let gemini_body = openai_to_gemini(&req);
        let gemini_bytes = serde_json::to_vec(&gemini_body).unwrap_or_default();
        let payload = if provider_name == models::ANTIGRAVITY {
            translate::gemini_to_antigravity(&gemini_bytes, bare_model, "", action)
        } else {
            translate::gemini_to_gemini_cli(&gemini_bytes, bare_model, "", action)
        };
        match super::send_provider_with_rotation(
            "openai",
            client,
            state,
            provider_name,
            bare_model,
            payload,
            action,
            stream,
        )
        .await
        {
            Ok((r, _, meta)) => (r, Some(meta)),
            Err(super::GeminiSendError::Account(e)) => {
                return account_error(provider_name, e);
            }
            Err(super::GeminiSendError::Transport(e)) => {
                warn!("openai: upstream request failed: {}", e);
                return error_response(
                    StatusCode::BAD_GATEWAY,
                    &format!("Upstream error: {e}"),
                    "api_error",
                );
            }
        }
    } else if provider_name == models::VERTEX {
        let (payload_bytes, access_token) = match prepare_vertex(&req).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };

        match provider::send_request(
            client,
            models::VERTEX,
            bare_model,
            &access_token,
            payload_bytes,
            action,
            stream,
        )
        .await
        {
            Ok(r) => (r, None),
            Err(e) => {
                warn!("openai: upstream request failed: {}", e);
                return error_response(
                    StatusCode::BAD_GATEWAY,
                    &format!("Upstream error: {e}"),
                    "api_error",
                );
            }
        }
    } else {
        return error_response(
            StatusCode::BAD_REQUEST,
            &format!("Provider '{provider_name}' is not supported on /v1/chat/completions"),
            "invalid_request_error",
        );
    };

    let status = resp.status();
    if !status.is_success() {
        let raw = resp.bytes().await.unwrap_or_default();
        super::log_upstream_failure(
            "openai",
            provider_name,
            bare_model,
            status,
            slot_meta.as_ref(),
            &raw,
        );
        let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let msg = super::upstream_error_message(slot_meta.as_ref(), &raw);
        return error_response(code, &msg, upstream_error_type(code));
    }

    if stream {
        let model_echo = model_full.to_string();
        let mut cstate = OpenAIStream::new(model_echo);
        let body = provider::stream_sse(resp, move |line| match line {
            Some(l) => {
                let payload = match l.strip_prefix("data:") {
                    Some(r) => r.trim(),
                    None => return Vec::new(),
                };
                if payload.is_empty() || payload == "[DONE]" {
                    return Vec::new();
                }
                let inner =
                    translate::unwrap_sse_payload(payload).unwrap_or_else(|| payload.to_string());
                cstate.push(inner.as_bytes())
            }
            None => cstate.finish(),
        });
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
                "api_error",
            )
        }
    };

    let gemini_val: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(_) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                "Upstream returned invalid JSON",
                "api_error",
            );
        }
    };
    let gemini_resp = gemini_val.get("response").unwrap_or(&gemini_val);

    let openai = gemini_to_openai_nonstream(gemini_resp, model_full);
    json_response(StatusCode::OK, openai)
}

fn login_name(provider: &str) -> &'static str {
    match provider {
        models::ANTIGRAVITY => "antigravity",
        _ => "gemini",
    }
}

/// Map an upstream HTTP status to an OpenAI error `type`.
fn upstream_error_type(code: StatusCode) -> &'static str {
    if code.as_u16() >= 500 {
        "api_error"
    } else if code == StatusCode::UNAUTHORIZED {
        "authentication_error"
    } else if code == StatusCode::TOO_MANY_REQUESTS {
        "rate_limit_error"
    } else {
        "invalid_request_error"
    }
}

fn json_response(status: StatusCode, body: Vec<u8>) -> Response<ProxyBody> {
    let bytes = Bytes::from(body);
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(full_body(bytes.clone()))
        .unwrap_or_else(|_| Response::new(full_body(bytes)))
}

/// OpenAI error envelope: `{"error":{"message":…,"type":…,"code":null}}`.
fn error_response(status: StatusCode, message: &str, etype: &str) -> Response<ProxyBody> {
    warn!(
        "OpenAI (gemini) request failed [{} {}]: {}",
        status.as_u16(),
        etype,
        message
    );
    let body = serde_json::json!({
        "error": { "message": message, "type": etype, "code": null },
    });
    json_response(status, body.to_string().into_bytes())
}
