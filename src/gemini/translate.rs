//! Request/response translation between the native Gemini API (what
//! `@ai-sdk/google` speaks) and the Cloud Code Assist `v1internal` envelope used
//! by both the `gemini-cli` and `antigravity` providers.
//!
//! Ported from CLIProxyAPI's `internal/translator/{gemini-cli,antigravity}/gemini`
//! request/response converters. Both providers wrap the body as
//! `{"project","model","request":{…}}`; antigravity adds a few extra envelope
//! fields. Responses arrive wrapped as `{"response":{…}}` and are unwrapped.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tracing::debug;

const SKIP_SIG: &str = "skip_thought_signature_validator";

/// Deterministic per-conversation UUIDs sent on `businessaicode` requests:
/// `X-Aicode-Trajectory-Id` (and `<trajectory>-<seq>` for `X-Aicode-Request-Id`),
/// plus `X-Aicode-Conversation-Id` (also echoed in `labels.cascade_id` and
/// `labels.root_cascade_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AicodeIds {
    pub trajectory_id: String,
    pub conversation_id: String,
}

/// The only top-level fields sent to `businessaicode`. This is an allowlist
/// and not a filter-of-known-bad because the API rejects unknown names
/// outright — `project`, which both envelope translators inject, is a 400
/// there.
///
/// The first six come from captured client traffic. `continuationToken` does
/// not: it is Gemini 4 long decode's next-hop field, from Google's public docs
/// (<https://ai.google.dev/gemini-api/docs/long-decode?generate-content=true>;
/// without the query the page describes the Interactions API, whose names
/// differ). `businessaicode` doesn't take it yet: on 2026-12-20 both `v1beta`
/// and `v1alpha` answered a made-up token with `400 Unknown name
/// "continuationToken": Cannot find field`. It stays listed so continuation
/// works through the proxy once Google adds it there. Until then a client that
/// sends a token gets that 400 instead of having it silently dropped.
const AICODE_ALLOWED: [&str; 7] = [
    "contents",
    "systemInstruction",
    "tools",
    "toolConfig",
    "generationConfig",
    "labels",
    "continuationToken",
];

/// Build the gemini-cli payload for `action` (`generateContent` /
/// `streamGenerateContent` / `countTokens`).
pub fn gemini_to_gemini_cli(body: &[u8], model: &str, project: &str, action: &str) -> Value {
    let mut env = build_envelope(body);
    if action == "countTokens" {
        strip_for_count_tokens(&mut env);
    } else {
        env["project"] = json!(project);
        env["model"] = json!(model);
    }
    env
}

/// Code Assist `countTokens` takes the bare `{request:{…}}` with no
/// project/model and no safetySettings.
fn strip_for_count_tokens(env: &mut Value) {
    if let Value::Object(map) = env {
        map.remove("project");
        map.remove("model");
    }
    if let Some(req) = env.get_mut("request").and_then(|r| r.as_object_mut()) {
        req.remove("safetySettings");
    }
}

/// Build the `businessaicode` payload: **flat**, not an envelope.
///
/// Everything valuable still comes from [`build_envelope`] — role
/// normalization, `systemInstruction` renaming, tool-response grouping,
/// thought-signature injection, empty-part filtering — and then the envelope is
/// unwrapped and its `request` filtered down to [`AICODE_ALLOWED`]. So
/// `project`, `model` and `safetySettings` fall out by construction rather than
/// by being individually remembered.
///
/// Returns the payload plus deterministic conversation/trajectory UUIDs: the
/// API groups a conversation by `X-Aicode-Trajectory-Id` and
/// `X-Aicode-Conversation-Id` (`labels.cascade_id` / `root_cascade_id`), and
/// deriving them from the first user message means a multi-turn session reads
/// as one conversation instead of N unrelated ones.
pub fn gemini_to_aicode(
    body: &[u8],
    experience: &str,
    user_tier: &str,
    model_enum: Option<&str>,
    supported_thinking_levels: Option<&[String]>,
) -> (Value, AicodeIds) {
    let mut env = build_envelope(body);
    let ids = stable_aicode_ids(&env);

    // Same tool-schema shape as the antigravity upstream: captured requests
    // carry `functionDeclarations[].parameters`, never `parametersJsonSchema`.
    // Every experience here is a Gemini model, so the Gemini cleaner applies.
    sanitize_antigravity_schemas(&mut env, false);

    let mut out = serde_json::Map::new();
    let mut dropped: Vec<&str> = Vec::new();
    if let Some(req) = env["request"].as_object() {
        for (k, v) in req {
            if AICODE_ALLOWED.contains(&k.as_str()) {
                out.insert(k.clone(), v.clone());
            } else {
                dropped.push(k.as_str());
            }
        }
    }
    if !dropped.is_empty() {
        debug!("aicode: dropped non-allowlisted request fields: {}", dropped.join(", "));
    }

    let mut out = Value::Object(out);

    if let Some(si) = out.get_mut("systemInstruction").and_then(Value::as_object_mut) {
        si.entry("role".to_string()).or_insert_with(|| json!("user"));
    }

    let last_step_index = out
        .get("contents")
        .and_then(Value::as_array)
        .map(|cs| {
            cs.iter()
                .filter(|c| c.get("role").and_then(Value::as_str) == Some("model"))
                .count()
        })
        .unwrap_or(0);

    if !out.get("labels").is_some_and(Value::is_object) {
        out["labels"] = json!({});
    }
    if let Some(labels) = out.get_mut("labels").and_then(Value::as_object_mut) {
        labels
            .entry("cascade_id".to_string())
            .or_insert_with(|| json!(ids.conversation_id));
        labels
            .entry("last_step_index".to_string())
            .or_insert_with(|| json!(last_step_index.to_string()));
        if let Some(e) = model_enum.filter(|s| !s.is_empty()) {
            labels
                .entry("model_enum".to_string())
                .or_insert_with(|| json!(e.to_ascii_lowercase()));
        }
        labels
            .entry("root_cascade_id".to_string())
            .or_insert_with(|| json!(ids.conversation_id));
        labels
            .entry("trajectory_source".to_string())
            .or_insert_with(|| json!("cortex_trajectory_source_cli"));
        labels
            .entry("used_claude".to_string())
            .or_insert_with(|| json!("false"));
        labels
            .entry("used_claude_conservative".to_string())
            .or_insert_with(|| json!("false"));
        labels
            .entry("used_non_gemini_model".to_string())
            .or_insert_with(|| json!("false"));
    }

    normalize_aicode_thinking_level(&mut out, supported_thinking_levels);

    out["aicode"] = json!({ "experience": experience });
    out["entitlement"] = json!({ "userTier": user_tier });
    (out, ids)
}

/// Uppercase `generationConfig.thinkingConfig.thinkingLevel` to match
/// `businessaicode` captures (`"MEDIUM"`) and clamp against `:fetchConfig`'s
/// `supportedThinkingLevels` when known.
fn normalize_aicode_thinking_level(out: &mut Value, supported: Option<&[String]>) {
    let Some(level_val) = out.pointer_mut("/generationConfig/thinkingConfig/thinkingLevel") else {
        return;
    };
    let Some(raw) = level_val.as_str() else {
        return;
    };
    let mut level = raw.trim().to_ascii_uppercase();
    if let Some(levels) = supported.filter(|l| !l.is_empty()) {
        if !levels.iter().any(|l| l == &level) {
            // Nearest first, so a low request isn't raised to `HIGH` only
            // because `LOW` is missing.
            let nearest: &[&str] = match level.as_str() {
                "MAX" => &["XHIGH", "HIGH"],
                "MINIMAL" | "LOW" => &["LOW", "MEDIUM", "HIGH"],
                _ => &["HIGH"],
            };
            level = nearest
                .iter()
                .find(|want| levels.iter().any(|l| l == *want))
                .map(|want| want.to_string())
                .unwrap_or_else(|| levels[levels.len() - 1].clone());
        }
    }
    *level_val = json!(level);
}

/// Build the antigravity payload (same base envelope + antigravity extras).
pub fn gemini_to_antigravity(body: &[u8], model: &str, project: &str, action: &str) -> Value {
    let mut env = build_envelope(body);

    if action == "countTokens" {
        strip_for_count_tokens(&mut env);
        return env;
    }

    env["model"] = json!(model);
    env["userAgent"] = json!("antigravity");

    let is_image = model.contains("image");
    env["requestType"] = json!(if is_image { "image_gen" } else { "agent" });

    if project.is_empty() {
        if let Value::Object(map) = &mut env {
            map.remove("project");
        }
    } else {
        env["project"] = json!(project);
    }

    if is_image {
        env["requestId"] = json!(format!(
            "image_gen/{}/{}/12",
            chrono::Utc::now().timestamp_millis(),
            uuid::Uuid::new_v4()
        ));
    } else {
        env["requestId"] = json!(format!("agent-{}", uuid::Uuid::new_v4()));
        let sid = stable_session_id(&env);
        env["request"]["sessionId"] = json!(sid);
    }

    // antigravity does not take safetySettings.
    if let Some(req) = env.get_mut("request").and_then(|r| r.as_object_mut()) {
        req.remove("safetySettings");
    }

    if model.contains("claude") {
        env["request"]["toolConfig"]["functionCallingConfig"]["mode"] = json!("VALIDATED");
    } else if let Some(gc) = env
        .get_mut("request")
        .and_then(|r| r.get_mut("generationConfig"))
        .and_then(|g| g.as_object_mut())
    {
        gc.remove("maxOutputTokens");
    }

    // cloudcode-pa's antigravity endpoint reads tool schemas from
    // `functionDeclarations[].parameters` (not `parametersJsonSchema`) and rejects
    // unsupported JSON-Schema keywords — so rename the key and clean each schema.
    // Mirrors CLIProxyAPI's antigravity executor `buildRequest` (the part hidden
    // outside the translator). `claude` / `gemini-3-pro` / `gemini-3.1-pro` use
    // the stricter antigravity cleaner (with VALIDATED placeholders); the rest use
    // the Gemini cleaner.
    let use_antigravity_schema = model.contains("claude")
        || model.contains("gemini-3-pro")
        || model.contains("gemini-3.1-pro");
    sanitize_antigravity_schemas(&mut env, use_antigravity_schema);

    env
}

/// Rename `parametersJsonSchema`→`parameters` and clean every tool schema (and
/// any `responseJsonSchema`/`responseSchema`) for the antigravity upstream.
fn sanitize_antigravity_schemas(env: &mut Value, use_antigravity: bool) {
    let clean = |schema: Value| -> Value {
        if use_antigravity {
            super::schema_clean::clean_for_antigravity(schema)
        } else {
            super::schema_clean::clean_for_gemini(schema)
        }
    };

    if let Some(tools) = env
        .pointer_mut("/request/tools")
        .and_then(|t| t.as_array_mut())
    {
        for tool in tools.iter_mut() {
            if let Some(fds) = tool
                .get_mut("functionDeclarations")
                .and_then(|f| f.as_array_mut())
            {
                for fd in fds.iter_mut() {
                    if let Some(fdo) = fd.as_object_mut() {
                        // Prefer the raw-JSON-schema key, falling back to an
                        // already-`parameters` schema; either way emit `parameters`.
                        let schema = fdo
                            .remove("parametersJsonSchema")
                            .or_else(|| fdo.remove("parameters"));
                        if let Some(schema) = schema {
                            let mut cleaned = clean(schema);
                            // Protobuf `Schema` positions use uppercase types
                            // (`OBJECT`, `STRING`, ...), matching CLI 1.6.4.
                            if !use_antigravity {
                                super::schema_clean::uppercase_types(&mut cleaned);
                            }
                            fdo.insert("parameters".into(), cleaned);
                        }
                    }
                }
            }
        }
    }

    if let Some(gc) = env
        .pointer_mut("/request/generationConfig")
        .and_then(|g| g.as_object_mut())
    {
        for key in ["responseJsonSchema", "responseSchema"] {
            if let Some(schema) = gc.remove(key) {
                let mut cleaned = clean(schema);
                // Only `responseSchema` is protobuf `Schema`;
                // `responseJsonSchema` expects lowercase JSON-Schema types.
                if !use_antigravity && key == "responseSchema" {
                    super::schema_clean::uppercase_types(&mut cleaned);
                }
                gc.insert(key.into(), cleaned);
            }
        }
    }
}

/// Wrap the raw native-Gemini body as `{"project":"","model":"","request":{…}}`
/// and apply the shared normalizations.
fn build_envelope(body: &[u8]) -> Value {
    let request: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
    let mut env = json!({ "project": "", "request": request, "model": "" });

    // Lift any inline `request.model` to the top level (native bodies rarely
    // carry one; the real model comes from the URL path).
    if let Some(m) = env["request"].get("model").cloned() {
        env["model"] = m;
        if let Some(req) = env["request"].as_object_mut() {
            req.remove("model");
        }
    }

    fix_cli_tool_response(&mut env);
    rename_system_instruction(&mut env);
    normalize_roles(&mut env);
    inject_thought_signatures(&mut env);
    filter_empty_parts(&mut env);
    attach_default_safety(&mut env);

    env
}

fn rename_system_instruction(env: &mut Value) {
    if let Some(req) = env["request"].as_object_mut() {
        if let Some(si) = req.remove("system_instruction") {
            req.entry("systemInstruction").or_insert(si);
        }
    }
}

/// Normalize content roles to `user`/`model`, alternating when missing/invalid.
fn normalize_roles(env: &mut Value) {
    let contents = match env["request"]
        .get_mut("contents")
        .and_then(|c| c.as_array_mut())
    {
        Some(c) => c,
        None => return,
    };
    let mut prev_role = String::new();
    for content in contents.iter_mut() {
        let role = content
            .get("role")
            .and_then(|r| r.as_str())
            .unwrap_or("")
            .to_string();
        let valid = role == "user" || role == "model";
        let role = if role.is_empty() || !valid {
            let new_role = if prev_role.is_empty() || prev_role == "model" {
                "user"
            } else {
                "model"
            };
            content["role"] = json!(new_role);
            new_role.to_string()
        } else {
            role
        };
        prev_role = role;
    }
}

/// Give a `model`-role `functionCall` part that carries no thought signature
/// the validator-skip sentinel, so Code Assist accepts the replayed call, and
/// leave a signature the client sent alone.
///
/// The signature is how the model gets its own reasoning back on the next turn,
/// whether that follows a tool call or a plain reply. A native-Gemini client
/// that echoes one has to reach the upstream with it intact, or the model works
/// everything out again from the visible history, every turn. Clients that
/// cannot carry a signature still get the sentinel: the OpenAI translator emits
/// bare `functionCall`s, and the Anthropic translator sets the sentinel itself,
/// which is kept like any other value. An empty or non-string signature counts
/// as none and is replaced, as every signature used to be. A signature the
/// upstream refuses is retried as the sentinel, see [`skip_thought_signatures`].
fn inject_thought_signatures(env: &mut Value) {
    for part in model_parts_mut(&mut env["request"]) {
        let signed = part
            .get("thoughtSignature")
            .and_then(|s| s.as_str())
            .is_some_and(|s| !s.is_empty());
        let wants_one = part.get("functionCall").is_some() || part.get("thoughtSignature").is_some();
        if wants_one && !signed {
            part["thoughtSignature"] = json!(SKIP_SIG);
        }
    }
}

/// Whether the body of an upstream 400 refuses a thought signature. Code Assist
/// answers a value that is not base64 with a decoding error naming the
/// `thought_signature` field, and one that decodes but does not verify
/// (corrupted, truncated, or minted by another model or provider) with
/// "Invalid thought signature." or "Corrupted thought signature.".
pub fn is_signature_refusal(body: &[u8]) -> bool {
    let body = String::from_utf8_lossy(body).to_ascii_lowercase();
    body.contains("thought signature") || body.contains("thought_signature")
}

/// Put the sentinel in place of every signature a `model` part carries, for the
/// retry after [`is_signature_refusal`]. The result is the payload every request
/// carried before client signatures were kept. Takes the built payload (an
/// envelope, or the flat aicode body) and returns whether anything changed,
/// since a payload with no client signature would only be refused again.
pub fn skip_thought_signatures(payload: &mut Value) -> bool {
    let request = if payload.get("request").is_some() {
        &mut payload["request"]
    } else {
        payload
    };
    let mut changed = false;
    for part in model_parts_mut(request) {
        if part.get("thoughtSignature").is_some_and(|s| s != SKIP_SIG) {
            part["thoughtSignature"] = json!(SKIP_SIG);
            changed = true;
        }
    }
    changed
}

/// Every part of every `model`-role content under `request` (the envelope's
/// `request`, or the flat aicode body itself).
fn model_parts_mut(request: &mut Value) -> impl Iterator<Item = &mut Value> {
    request
        .get_mut("contents")
        .and_then(|c| c.as_array_mut())
        .into_iter()
        .flatten()
        .filter(|c| c.get("role").and_then(|r| r.as_str()) == Some("model"))
        .filter_map(|c| c.get_mut("parts").and_then(|p| p.as_array_mut()))
        .flatten()
}

/// Drop contents with no parts (Code Assist rejects empty `parts`).
fn filter_empty_parts(env: &mut Value) {
    if let Some(contents) = env["request"].get("contents").and_then(|c| c.as_array()) {
        let kept: Vec<Value> = contents
            .iter()
            .filter(|c| {
                c.get("parts")
                    .and_then(|p| p.as_array())
                    .map(|a| !a.is_empty())
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        if kept.len() != contents.len() {
            env["request"]["contents"] = json!(kept);
        }
    }
}

fn attach_default_safety(env: &mut Value) {
    if env["request"].get("safetySettings").is_some() {
        return;
    }
    env["request"]["safetySettings"] = json!([
        {"category": "HARM_CATEGORY_HARASSMENT", "threshold": "OFF"},
        {"category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "OFF"},
        {"category": "HARM_CATEGORY_SEXUALLY_EXPLICIT", "threshold": "OFF"},
        {"category": "HARM_CATEGORY_DANGEROUS_CONTENT", "threshold": "OFF"},
        {"category": "HARM_CATEGORY_CIVIC_INTEGRITY", "threshold": "BLOCK_NONE"},
    ]);
}

/// Group function calls with their responses, mirroring CLIProxyAPI's
/// `fixCLIToolResponse`: model turns that emit N `functionCall`s are followed by
/// a single `role:"function"` content collecting their N `functionResponse`s.
fn fix_cli_tool_response(env: &mut Value) {
    let contents = match env["request"].get("contents").and_then(|c| c.as_array()) {
        Some(c) => c.clone(),
        None => return,
    };

    struct Group {
        responses_needed: usize,
        call_names: Vec<String>,
    }

    let mut out: Vec<Value> = Vec::new();
    let mut pending: Vec<Group> = Vec::new();
    let mut collected: Vec<Value> = Vec::new();

    let flush = |out: &mut Vec<Value>, group: &Group, collected: &mut Vec<Value>| {
        let take: Vec<Value> = collected.drain(0..group.responses_needed).collect();
        let mut parts: Vec<Value> = Vec::new();
        for (ri, resp) in take.into_iter().enumerate() {
            let fallback = group.call_names.get(ri).map(|s| s.as_str()).unwrap_or("");
            parts.push(backfill_response_name(resp, fallback));
        }
        if !parts.is_empty() {
            out.push(json!({"parts": parts, "role": "function"}));
        }
    };

    for content in contents.iter() {
        let role = content.get("role").and_then(|r| r.as_str()).unwrap_or("");
        let parts = content.get("parts").and_then(|p| p.as_array());

        let response_parts: Vec<Value> = parts
            .map(|ps| {
                ps.iter()
                    .filter(|p| p.get("functionResponse").is_some())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        if !response_parts.is_empty() {
            collected.extend(response_parts);
            while !pending.is_empty() && collected.len() >= pending[0].responses_needed {
                let group = pending.remove(0);
                flush(&mut out, &group, &mut collected);
            }
            // Preserve any non-response parts that shared this turn (e.g. user text
            // or instructions sent alongside the tool result). Anthropic tool_result
            // blocks and native-Gemini parts may legally mix with text; CLIProxyAPI's
            // `fixCLIToolResponse` drops them, but that silently loses caller-supplied
            // context — so re-emit them as their own turn after the grouped responses.
            let other_parts: Vec<Value> = parts
                .map(|ps| {
                    ps.iter()
                        .filter(|p| p.get("functionResponse").is_none())
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if !other_parts.is_empty() {
                let role = if role.is_empty() { "user" } else { role };
                out.push(json!({ "role": role, "parts": other_parts }));
            }
            continue;
        }

        if role == "model" {
            let call_names: Vec<String> = parts
                .map(|ps| {
                    ps.iter()
                        .filter_map(|p| {
                            p.get("functionCall")
                                .and_then(|fc| fc.get("name"))
                                .and_then(|n| n.as_str())
                                .map(|s| s.to_string())
                        })
                        .collect()
                })
                .unwrap_or_default();
            out.push(content.clone());
            if !call_names.is_empty() {
                pending.push(Group {
                    responses_needed: call_names.len(),
                    call_names,
                });
            }
        } else {
            out.push(content.clone());
        }
    }

    for group in &pending {
        if collected.len() >= group.responses_needed {
            flush(&mut out, group, &mut collected);
        }
    }

    env["request"]["contents"] = json!(out);
}

fn backfill_response_name(mut resp: Value, fallback: &str) -> Value {
    let empty = resp
        .get("functionResponse")
        .and_then(|fr| fr.get("name"))
        .and_then(|n| n.as_str())
        .map(|s| s.trim().is_empty())
        .unwrap_or(true);
    if empty && !fallback.is_empty() {
        resp["functionResponse"]["name"] = json!(fallback);
    }
    resp
}

/// What tells one conversation from another: the first user turn's first text,
/// or all its parts when it has none (an image-only opener). Later turns don't
/// change it.
fn conversation_seed(env: &Value) -> Option<String> {
    let parts = env["request"]["contents"]
        .as_array()?
        .iter()
        .find(|c| c["role"] == "user")?["parts"]
        .as_array()
        .filter(|p| !p.is_empty())?;
    // Not just the first part: a turn can open with an image.
    let text = parts
        .iter()
        .filter_map(|p| p["text"].as_str())
        .find(|t| !t.is_empty());
    match text {
        Some(t) => Some(t.to_string()),
        // Empty text alone would give every such conversation the same id.
        None if parts.iter().all(|p| p.get("text").is_some()) => None,
        None => serde_json::to_string(parts).ok(),
    }
}

/// Deterministic RFC-4122 v4-shaped UUID derived from `(namespace, seed)`.
fn stable_uuid(seed: &str, namespace: &str) -> String {
    let mut h = Sha256::new();
    h.update(namespace.as_bytes());
    h.update([0u8]);
    h.update(seed.as_bytes());
    let digest = h.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

fn stable_aicode_ids(env: &Value) -> AicodeIds {
    if let Some(seed) = conversation_seed(env) {
        return AicodeIds {
            trajectory_id: stable_uuid(&seed, "aicode-trajectory"),
            conversation_id: stable_uuid(&seed, "aicode-conversation"),
        };
    }
    AicodeIds {
        trajectory_id: uuid::Uuid::new_v4().to_string(),
        conversation_id: uuid::Uuid::new_v4().to_string(),
    }
}

/// A conversation id derived from the first user message, so every turn of one
/// conversation hashes alike. `DefaultHasher::new()` is fixed-key (the
/// randomization lives in `RandomState`, not here), so this is stable across
/// process restarts as well as within one — but it is explicitly *not*
/// guaranteed stable across Rust versions, which is fine: grouping only has to
/// hold for the life of a conversation.
fn stable_session_id(env: &Value) -> String {
    if let Some(seed) = conversation_seed(env) {
        let mut h = DefaultHasher::new();
        seed.hash(&mut h);
        let n = (h.finish() & 0x7FFF_FFFF_FFFF_FFFF) as i64;
        return format!("-{}", n);
    }
    let n = (rand::random::<u64>() & 0x7FFF_FFFF_FFFF_FFFF) as i64;
    format!("-{}", n)
}

/// Unwrap a non-streaming Code Assist response `{"response":{…}}` to the bare
/// Gemini response. Returns the input unchanged if there's no `response` key.
pub fn unwrap_response_nonstream(bytes: &[u8]) -> Vec<u8> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(v) => match v.get("response") {
            Some(inner) => serde_json::to_vec(inner).unwrap_or_else(|_| bytes.to_vec()),
            None => bytes.to_vec(),
        },
        Err(_) => bytes.to_vec(),
    }
}

/// Given the JSON payload of one SSE `data:` line, return the unwrapped
/// `.response` JSON string to re-emit, or `None` if absent.
pub fn unwrap_sse_payload(data: &str) -> Option<String> {
    let v: Value = serde_json::from_str(data).ok()?;
    v.get("response").map(|r| r.to_string())
}

#[cfg(test)]
mod aicode_tests {
    use super::*;

    fn body() -> Vec<u8> {
        serde_json::to_vec(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "systemInstruction": {"parts": [{"text": "be brief"}]},
            "tools": [{"functionDeclarations": [{
                "name": "ls",
                "description": "list",
                "parametersJsonSchema": {"type": "object", "properties": {}}
            }]}],
            "toolConfig": {"functionCallingConfig": {}},
            "generationConfig": {"maxOutputTokens": 65536},
            "labels": {"last_step_index": "1"},
            "safetySettings": [{"category": "HARM_CATEGORY_HARASSMENT", "threshold": "OFF"}],
            "model": "should-not-survive"
        }))
        .unwrap()
    }

    /// The payload is flat and carries exactly the allowlist plus the two
    /// fields we inject. `project` / `model` / `safetySettings` fall out by
    /// construction rather than by being individually removed — which is the
    /// point of filtering rather than deleting, since the API 400s on any
    /// unknown name.
    #[test]
    fn payload_is_flat_and_allowlisted() {
        let (out, ids) = gemini_to_aicode(
            &body(),
            "gemini-3.7-flash-high",
            "gcp-ge-plus-tier",
            Some("MODEL_PLACEHOLDER_M298"),
            None,
        );
        let obj = out.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "aicode",
                "contents",
                "entitlement",
                "generationConfig",
                "labels",
                "systemInstruction",
                "toolConfig",
                "tools",
            ]
        );
        assert!(out.get("request").is_none(), "must not stay an envelope");
        assert_eq!(out["aicode"]["experience"], "gemini-3.7-flash-high");
        assert_eq!(out["entitlement"]["userTier"], "gcp-ge-plus-tier");
        assert_eq!(out["systemInstruction"]["role"], "user");
        assert_eq!(out["labels"]["cascade_id"], ids.conversation_id);
        assert_eq!(out["labels"]["root_cascade_id"], ids.conversation_id);
        assert_eq!(out["labels"]["last_step_index"], "1", "client label wins");
        assert_eq!(out["labels"]["model_enum"], "model_placeholder_m298");
        assert_eq!(
            out["labels"]["trajectory_source"],
            "cortex_trajectory_source_cli"
        );
        assert_eq!(out["labels"]["used_claude"], "false");
        assert_eq!(out["labels"]["used_claude_conservative"], "false");
        assert_eq!(out["labels"]["used_non_gemini_model"], "false");
    }

    /// A long-decode hop is the identical request plus a top-level
    /// `continuationToken`, so the token has to reach the flat body as sent,
    /// while a name the allowlist doesn't carry still falls out.
    #[test]
    fn continuation_token_survives_and_unknown_fields_do_not() {
        let mut raw: Value = serde_json::from_slice(&body()).unwrap();
        raw["continuationToken"] = json!("tok-abc_123==");
        raw["notARealField"] = json!(true);
        let (out, _) = gemini_to_aicode(&serde_json::to_vec(&raw).unwrap(), "e", "t", None, None);
        assert_eq!(out["continuationToken"], "tok-abc_123==");
        assert!(out.get("notARealField").is_none());
    }

    /// Captured requests carry `functionDeclarations[].parameters`; the native
    /// key our Anthropic translator emits would be rejected.
    #[test]
    fn tool_schemas_are_renamed_to_parameters_with_uppercase_types() {
        let (out, _) = gemini_to_aicode(&body(), "e", "t", None, None);
        let fd = &out["tools"][0]["functionDeclarations"][0];
        assert!(fd.get("parameters").is_some());
        assert!(fd.get("parametersJsonSchema").is_none());
        assert_eq!(fd["parameters"]["type"], "OBJECT");
    }

    /// The envelope's normalizations still apply — this is the whole reason
    /// the flat body is built by filtering `build_envelope` rather than by
    /// copying the client's JSON.
    #[test]
    fn envelope_normalizations_still_run() {
        let raw = serde_json::to_vec(&json!({
            "contents": [{"parts": [{"text": "hi"}]}],
            "system_instruction": {"parts": [{"text": "sys"}]}
        }))
        .unwrap();
        let (out, _) = gemini_to_aicode(&raw, "e", "t", None, None);
        assert_eq!(out["contents"][0]["role"], "user", "role normalized");
        assert!(
            out.get("systemInstruction").is_some(),
            "snake_case key renamed"
        );
        assert_eq!(out["systemInstruction"]["role"], "user");
        assert_eq!(out["labels"]["last_step_index"], "0");
    }

    #[test]
    fn thinking_level_is_uppercased_and_clamped_against_fetch_config() {
        let raw = serde_json::to_vec(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "generationConfig": {"thinkingConfig": {"thinkingLevel": "xhigh"}}
        }))
        .unwrap();
        let with_xhigh = vec!["LOW".into(), "MEDIUM".into(), "HIGH".into(), "XHIGH".into()];
        let (out, _) = gemini_to_aicode(&raw, "e", "t", None, Some(&with_xhigh));
        assert_eq!(out["generationConfig"]["thinkingConfig"]["thinkingLevel"], "XHIGH");

        let no_xhigh = vec!["LOW".into(), "MEDIUM".into(), "HIGH".into()];
        let (out, _) = gemini_to_aicode(&raw, "e", "t", None, Some(&no_xhigh));
        assert_eq!(out["generationConfig"]["thinkingConfig"]["thinkingLevel"], "HIGH");

        let raw_min = serde_json::to_vec(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "generationConfig": {"thinkingConfig": {"thinkingLevel": "minimal"}}
        }))
        .unwrap();
        let (out, _) = gemini_to_aicode(&raw_min, "e", "t", None, Some(&no_xhigh));
        assert_eq!(out["generationConfig"]["thinkingConfig"]["thinkingLevel"], "LOW");

        let no_low = vec!["MEDIUM".into(), "HIGH".into()];
        let (out, _) = gemini_to_aicode(&raw_min, "e", "t", None, Some(&no_low));
        assert_eq!(out["generationConfig"]["thinkingConfig"]["thinkingLevel"], "MEDIUM");

        let raw_max = serde_json::to_vec(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "generationConfig": {"thinkingConfig": {"thinkingLevel": "max"}}
        }))
        .unwrap();
        let (out, _) = gemini_to_aicode(&raw_max, "e", "t", None, Some(&with_xhigh));
        assert_eq!(out["generationConfig"]["thinkingConfig"]["thinkingLevel"], "XHIGH");
    }

    /// Only the Gemini cleaner keeps constraints and uppercases types, and only
    /// in protobuf `Schema` positions.
    #[test]
    fn antigravity_schema_casing_follows_the_cleaner_and_position() {
        let raw = serde_json::to_vec(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "tools": [{"functionDeclarations": [{"name": "f", "parametersJsonSchema": {
                "type": "object",
                "properties": {"a": {"type": "string", "maxLength": 4}}
            }}]}],
            "generationConfig": {
                "responseSchema": {"type": "object"},
                "responseJsonSchema": {"type": "object"}
            }
        }))
        .unwrap();

        let out = gemini_to_antigravity(&raw, "gemini-3.8-flash", "p", "generateContent");
        let params = &out["request"]["tools"][0]["functionDeclarations"][0]["parameters"];
        assert_eq!(params["type"], "OBJECT");
        assert_eq!(params["properties"]["a"]["maxLength"], 4);
        let gc = &out["request"]["generationConfig"];
        assert_eq!(gc["responseSchema"]["type"], "OBJECT");
        assert_eq!(gc["responseJsonSchema"]["type"], "object");

        let out = gemini_to_antigravity(&raw, "claude-sonnet-4-6", "p", "generateContent");
        let params = &out["request"]["tools"][0]["functionDeclarations"][0]["parameters"];
        assert_eq!(params["type"], "object");
        assert!(params["properties"]["a"].get("maxLength").is_none());
        assert_eq!(out["request"]["generationConfig"]["responseSchema"]["type"], "object");
    }

    /// One conversation is one trajectory/conversation UUID pair: derived from
    /// the first user message, so a follow-up turn groups with its predecessor
    /// instead of looking like an unrelated session from the same identity.
    #[test]
    fn trajectory_and_conversation_are_stable_uuids_across_turns() {
        let first = serde_json::to_vec(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hello there"}]}]
        }))
        .unwrap();
        let second = serde_json::to_vec(&json!({
            "contents": [
                {"role": "user", "parts": [{"text": "hello there"}]},
                {"role": "model", "parts": [{"text": "hi"}]},
                {"role": "user", "parts": [{"text": "and now?"}]}
            ]
        }))
        .unwrap();
        let (_, a) = gemini_to_aicode(&first, "e", "t", None, None);
        let (second_out, b) = gemini_to_aicode(&second, "e", "t", None, None);
        assert_eq!(a, b);
        assert_ne!(a.trajectory_id, a.conversation_id);
        assert!(uuid::Uuid::parse_str(&a.trajectory_id).is_ok(), "{a:?}");
        assert!(uuid::Uuid::parse_str(&a.conversation_id).is_ok(), "{a:?}");
        assert_eq!(second_out["labels"]["last_step_index"], "1");

        let other = serde_json::to_vec(&json!({
            "contents": [{"role": "user", "parts": [{"text": "different opener"}]}]
        }))
        .unwrap();
        let (_, c) = gemini_to_aicode(&other, "e", "t", None, None);
        assert_ne!(a, c);
    }

    #[test]
    fn ids_are_stable_when_the_opening_turn_starts_with_an_image() {
        let raw = serde_json::to_vec(&json!({
            "contents": [{"role": "user", "parts": [
                {"inlineData": {"mimeType": "image/png", "data": "aaaa"}},
                {"text": "describe this"}
            ]}]
        }))
        .unwrap();
        let (_, a) = gemini_to_aicode(&raw, "e", "t", None, None);
        let (_, b) = gemini_to_aicode(&raw, "e", "t", None, None);
        assert_eq!(a, b);
    }

    #[test]
    fn ids_are_stable_when_the_opening_turn_has_no_text() {
        let ids = |contents: Value| {
            let raw = serde_json::to_vec(&json!({ "contents": contents })).unwrap();
            gemini_to_aicode(&raw, "e", "t", None, None).1
        };
        let image = |data: &str| {
            json!({"role": "user", "parts": [{"inlineData": {"mimeType": "image/png", "data": data}}]})
        };
        let first = ids(json!([image("aaaa")]));
        let second = ids(json!([
            image("aaaa"),
            {"role": "model", "parts": [{"text": "a cat"}]},
            {"role": "user", "parts": [{"text": "what colour?"}]}
        ]));
        assert_eq!(first, second);
        assert_ne!(first, ids(json!([image("bbbb")])));

        let session = |data: &str| {
            let raw = serde_json::to_vec(&json!({ "contents": [image(data)] })).unwrap();
            let out = gemini_to_antigravity(&raw, "gemini-3.8-flash", "p", "generateContent");
            out["request"]["sessionId"].clone()
        };
        assert_eq!(session("aaaa"), session("aaaa"));
        assert_ne!(session("aaaa"), session("bbbb"));

        let empty = json!([{"role": "user", "parts": [{"text": ""}]}]);
        assert_ne!(ids(empty.clone()), ids(empty));
    }

    #[test]
    fn non_object_labels_are_replaced_with_defaults() {
        let raw = serde_json::to_vec(&json!({
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "labels": null
        }))
        .unwrap();
        let (out, ids) = gemini_to_aicode(&raw, "e", "t", Some("MODEL_PLACEHOLDER_M1"), None);
        assert_eq!(out["labels"]["cascade_id"], ids.conversation_id);
        assert_eq!(out["labels"]["model_enum"], "model_placeholder_m1");
        assert_eq!(out["labels"]["last_step_index"], "0");
    }
}

#[cfg(test)]
mod signature_tests {
    use super::*;

    const REAL: &str = "CiQBjz1rX2Rlc2lnbmVkLWJ5LXRoZS1tb2RlbA==";

    /// A native body whose one `model` turn holds `parts`, then the answer to
    /// its function call.
    fn history(parts: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "contents": [
                {"role": "user", "parts": [{"text": "list it"}]},
                {"role": "model", "parts": parts},
                {"role": "user", "parts": [{"functionResponse": {"name": "ls", "response": {"ok": true}}}]}
            ]
        }))
        .unwrap()
    }

    fn call(sig: Option<&str>) -> Value {
        let mut part = json!({"functionCall": {"name": "ls", "args": {}}});
        if let Some(s) = sig {
            part["thoughtSignature"] = json!(s);
        }
        part
    }

    /// Every `model` part, from an envelope's `request.contents` or the flat
    /// aicode body's `contents`.
    fn model_parts(contents: &Value) -> Vec<Value> {
        contents
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["role"] == "model")
            .flat_map(|c| c["parts"].as_array().unwrap().clone())
            .collect()
    }

    /// The model parts each provider's payload carries for `body`.
    fn per_provider(body: &[u8]) -> Vec<Vec<Value>> {
        let cli = gemini_to_gemini_cli(body, "m", "p", "generateContent");
        let ag = gemini_to_antigravity(body, "m", "p", "generateContent");
        let (aicode, _) = gemini_to_aicode(body, "e", "t", None, None);
        vec![
            model_parts(&cli["request"]["contents"]),
            model_parts(&ag["request"]["contents"]),
            model_parts(&aicode["contents"]),
        ]
    }

    #[test]
    fn a_client_signature_reaches_every_upstream_unchanged() {
        for parts in per_provider(&history(json!([call(Some(REAL))]))) {
            assert_eq!(parts[0]["thoughtSignature"], REAL);
        }
    }

    #[test]
    fn an_unsigned_function_call_gets_the_sentinel() {
        for parts in per_provider(&history(json!([call(None)]))) {
            assert_eq!(parts[0]["thoughtSignature"], SKIP_SIG);
        }
    }

    #[test]
    fn a_client_sent_sentinel_stays_the_sentinel() {
        for parts in per_provider(&history(json!([call(Some(SKIP_SIG))]))) {
            assert_eq!(parts[0]["thoughtSignature"], SKIP_SIG);
        }
    }

    /// An empty value is not a signature the model minted, so it keeps the
    /// sentinel it always got.
    #[test]
    fn an_empty_signature_counts_as_none() {
        for parts in per_provider(&history(json!([call(Some(""))]))) {
            assert_eq!(parts[0]["thoughtSignature"], SKIP_SIG);
        }
    }

    /// A plain answer comes back as its text plus an empty text part carrying
    /// only the signature. Both survive, the signature untouched.
    #[test]
    fn a_text_part_keeps_its_signature_and_its_empty_carrier_survives() {
        let body = history(json!([{"text": "ready"}, {"text": "", "thoughtSignature": REAL}]));
        for parts in per_provider(&body) {
            assert_eq!(parts.len(), 2);
            assert!(parts[0].get("thoughtSignature").is_none());
            assert_eq!(parts[1], json!({"text": "", "thoughtSignature": REAL}));
        }
    }

    /// Claude's format has no slot for a Gemini signature, so the Anthropic
    /// translator sends the sentinel on every replayed call, as before.
    #[test]
    fn the_anthropic_surface_still_sends_the_sentinel() {
        let req = json!({"model": "m", "max_tokens": 64, "messages": [
            {"role": "user", "content": "list it"},
            {"role": "assistant", "content": [
                {"type": "text", "text": "checking"},
                {"type": "tool_use", "id": "toolu_1", "name": "ls", "input": {}}
            ]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"}]}
        ]});
        let body = serde_json::to_vec(&super::super::anthropic_translate::claude_to_gemini(&req, "")).unwrap();
        let env = gemini_to_gemini_cli(&body, "m", "p", "generateContent");
        let parts = model_parts(&env["request"]["contents"]);
        assert_eq!(parts[0], json!({"text": "checking"}));
        assert_eq!(parts[1]["thoughtSignature"], SKIP_SIG);
    }

    /// OpenAI `tool_calls` carry no signature at all, so each call gets the
    /// sentinel, as before.
    #[test]
    fn the_openai_surface_still_sends_the_sentinel() {
        let req = json!({"model": "m", "messages": [
            {"role": "user", "content": "list it"},
            {"role": "assistant", "content": "checking", "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "ls", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_1", "content": "ok"}
        ]});
        let body = serde_json::to_vec(&super::super::openai_translate::openai_to_gemini(&req)).unwrap();
        let env = gemini_to_gemini_cli(&body, "m", "p", "generateContent");
        let parts = model_parts(&env["request"]["contents"]);
        assert_eq!(parts[0], json!({"text": "checking"}));
        assert_eq!(parts[1]["thoughtSignature"], SKIP_SIG);
    }

    /// The retry turns every client signature, on calls and text parts alike,
    /// into the sentinel, in the envelope and in the flat aicode body.
    #[test]
    fn the_retry_replaces_client_signatures_in_both_payload_shapes() {
        let body = history(json!([
            {"text": "", "thoughtSignature": REAL},
            call(Some(REAL)),
            call(None)
        ]));
        let mut env = gemini_to_gemini_cli(&body, "m", "p", "generateContent");
        let (mut flat, _) = gemini_to_aicode(&body, "e", "t", None, None);
        assert!(skip_thought_signatures(&mut env));
        assert!(skip_thought_signatures(&mut flat));
        for parts in [model_parts(&env["request"]["contents"]), model_parts(&flat["contents"])] {
            for part in parts {
                assert_eq!(part["thoughtSignature"], SKIP_SIG, "{part}");
            }
        }
        assert!(!skip_thought_signatures(&mut env), "nothing left to replace");
    }

    /// Without a client signature the retry would resend the same payload, so
    /// it reports that there is nothing to retry.
    #[test]
    fn the_retry_has_nothing_to_do_without_a_client_signature() {
        let mut env = gemini_to_gemini_cli(&history(json!([call(None)])), "m", "p", "generateContent");
        assert!(!skip_thought_signatures(&mut env));
    }

    /// The three refusals the upstreams return, and a 400 that is not one.
    #[test]
    fn refusals_are_recognised_by_their_message() {
        for refusal in [
            r#"{"error":{"code":400,"message":"Invalid thought signature.","status":"INVALID_ARGUMENT"}}"#,
            r#"{"error":{"code":400,"message":"Corrupted thought signature.","status":"INVALID_ARGUMENT"}}"#,
            r#"[{"error":{"code":400,"message":"Invalid value at 'request.contents[1].parts[0].thought_signature' (TYPE_BYTES), Base64 decoding failed for \"bogus\"","status":"INVALID_ARGUMENT"}}]"#,
        ] {
            assert!(is_signature_refusal(refusal.as_bytes()), "{refusal}");
        }
        let unrelated = r#"{"error":{"code":400,"message":"Invalid value at 'request.generation_config.thinking_config.thinking_budget' (TYPE_INT32), \"lots\"","status":"INVALID_ARGUMENT"}}"#;
        assert!(!is_signature_refusal(unrelated.as_bytes()));
    }
}
