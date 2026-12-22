//! Request shaping: everything that makes a forwarded request look like the one
//! a real `claude-cli` sends. All pure functions over the parsed body plus
//! config, so the whole disguise is unit-testable without a transport.
//!
//! Three tiers, deliberately kept apart (see `wiki/claude-oauth.md`):
//!
//! - **Auth-critical** — the identity system block and the `oauth-2025-04-20`
//!   beta. Without these the OAuth credential is rejected. One exemption: a
//!   `thread` continuation gets no identity block, since the thread keeps the
//!   system prompt it was created with, and the CLI's own continuations carry
//!   only the billing block.
//! - **Cosmetic** — the billing system block, user-agent, `x-app`, the
//!   `x-stainless-*` set, session/request ids, `metadata.user_id`,
//!   `diagnostics`. Zero effect on generation; injected unconditionally.
//! - **Semantic** — `context_management`, `output_config`, `thinking`,
//!   `temperature`, … Forwarded when the client sends them, **never invented**,
//!   because inventing them would silently change what the caller asked for.
//!   `[claude_oauth.inject]` is the escape hatch for doing it deliberately. The
//!   client's own `anthropic-beta` values are semantic too ([`merge_betas`]).
//!   Spend is the one exception: a client's billing betas are refused, and a
//!   fast-mode `speed` dropped, unless `[claude_oauth] betas` opts in.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::config::{ClaudeOAuthConfig, MANDATORY_BETA};

/// System block 0 of a real CLI request: HTTP-header-shaped client attribution,
/// carried in the prompt rather than in a header.
pub const BILLING_PREFIX: &str = "x-anthropic-billing-header:";

/// The identity string that unlocks an OAuth credential, `cc_entrypoint=cli` form.
pub const IDENTITY_CLI: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

/// Identity string for non-`cli` entrypoints (VS Code / Agent SDK surfaces).
pub const IDENTITY_SDK: &str =
    "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.";

/// Opening words of every identity block the real CLI sends: what the
/// idempotency check matches, so a client that already sent one isn't given a
/// second. The first covers both strings above. The second is the Agent SDK's
/// own wording, which Claude Code 2.1.337 lists beside them and which shares no
/// prefix with them.
const IDENTITY_PREFIXES: &[&str] = &[
    "You are Claude Code, Anthropic's official CLI for Claude",
    "You are a Claude agent, built on Anthropic's Claude Agent SDK",
];

/// Injected when the client omitted `max_tokens`, which the API requires.
const DEFAULT_MAX_TOKENS: u64 = 32_000;

/// Salt of the CLI's `cc_version` fingerprint (see [`version_fingerprint`]).
const FINGERPRINT_SALT: &str = "59cf53e54c78";

/// Lowercase hex of `seed`'s SHA-256, truncated to `len` chars.
pub(crate) fn hex_digest(seed: &str, len: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(seed.as_bytes());
    let mut out = String::with_capacity(len);
    // Two chars per byte, so only the first `len/2` (rounded up) matter.
    for byte in digest.iter().take(len.div_ceil(2)) {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out.truncate(len);
    out
}

/// A UUID derived deterministically from `seed`, so the same conversation keeps
/// the same id across turns without us having to track sessions.
///
/// Built through `from_random_bytes` rather than `from_bytes` so the version and
/// variant nibbles say v4, the shape the real CLI's session ids have — raw hash
/// bytes would leave whatever the digest happened to produce there.
fn stable_uuid(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

/// 64-hex device id, stable for this user on this machine. The real CLI persists
/// a random one; deriving it from the account avoids owning another state file
/// while still being stable across restarts.
pub fn device_id() -> String {
    let user = std::env::var("USER").unwrap_or_default();
    let home = dirs::home_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    hex_digest(&format!("claude-proxy-device:{user}:{home}"), 64)
}

/// The identity string matching the configured entrypoint, so the two stay
/// coherent — a `cli` entrypoint claiming the Agent SDK prompt (or the reverse)
/// is a sharper fingerprint than either choice on its own.
fn identity_text(cfg: &ClaudeOAuthConfig) -> &'static str {
    if cfg.entrypoint == "cli" {
        IDENTITY_CLI
    } else {
        IDENTITY_SDK
    }
}

/// `text` of a system block, or `""` for shapes without one.
fn block_text(block: &Value) -> &str {
    block.get("text").and_then(|t| t.as_str()).unwrap_or("")
}

/// `major.minor.patch` of a configured version, dropping anything after it (the
/// fingerprint suffix older configs carried).
fn short_version(version: &str) -> String {
    version.split('.').take(3).collect::<Vec<_>>().join(".")
}

/// The first user message's text as the CLI reads it for the fingerprint: string
/// content, or the first `text` block that isn't a `<system-reminder>`. Claude
/// Code puts its reminders in front of the typed prompt in that message, and the
/// CLI fingerprints the prompt.
fn opening_text(req: &Value) -> &str {
    let first = req
        .get("messages")
        .and_then(|m| m.as_array())
        .and_then(|m| m.iter().find(|m| m.get("role").and_then(|r| r.as_str()) == Some("user")));
    match first.and_then(|m| m.get("content")) {
        Some(Value::String(s)) => s,
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
            .map(block_text)
            .find(|t| !t.trim_start().starts_with("<system-reminder>"))
            .unwrap_or(""),
        _ => "",
    }
}

/// The three-hex suffix of `cc_version`: SHA-256 over the salt, the opening user
/// text's UTF-16 units 4, 7 and 20 (`0` past the end) and the version. It's per
/// conversation, not per build, so a pinned captured suffix would be wrong for
/// every other conversation.
fn version_fingerprint(req: &Value, version: &str) -> String {
    let units: Vec<u16> = opening_text(req).encode_utf16().take(21).collect();
    // A lone surrogate half hashes as U+FFFD, as it does in the CLI's UTF-8 encode.
    let picked: String = [4, 7, 20]
        .iter()
        .map(|&i| units.get(i).map_or('0', |&u| char::from_u32(u.into()).unwrap_or('\u{fffd}')))
        .collect();
    hex_digest(&format!("{FINGERPRINT_SALT}{picked}{version}"), 3)
}

/// Normalize the client's `system` into a block array carrying, in order:
/// billing block, identity block, then the client's own blocks untouched.
///
/// The billing block is
/// `x-anthropic-billing-header: cc_version=…; cc_entrypoint=…; cch=…; cc_prev_req=…; cc_prompt_id=…; cc_turn_origin=human; cc_prompt_index=…; cc_turn_index=…; cc_exact_input=true;`
/// — `cc_version` is `major.minor.patch` plus [`version_fingerprint`];
/// `cc_prev_req` is the upstream `request-id` of this session's previous call
/// and is **omitted when there is none** (a fresh session) rather than faked;
/// `cc_prompt_id` is [`prompt_id`]; `cc_turn_origin` is always `human`, the
/// origin of a typed prompt, since every caller here is one; the two indices are
/// [`turn_position`], left out of a `thread` continuation, whose position this
/// request alone can't tell; `cc_exact_input=true` matches the 2.1.354 capture.
///
/// Both injected blocks deliberately omit `cache_control`: a real CLI puts its
/// breakpoints on later blocks, and spending one here would take it from the
/// client's budget of four.
///
/// A `thread` continuation gets no identity block: the thread already holds the
/// system prompt it was created with, and the CLI's own continuations carry only
/// the billing block.
///
/// Idempotent — a client that already sent either block (Claude Code itself,
/// arriving over the MITM path) keeps its own, which is more accurate than ours.
/// The identity check is a **prefix** match against [`IDENTITY_PREFIXES`] (so
/// every wording the CLI uses counts) scanning only the **first three** blocks,
/// which is where a real CLI puts it. A client that
/// buries its identity block deeper than that gets a second copy prepended —
/// harmless (the gate passes either way) but worth knowing before chasing a
/// duplicated prompt.
pub fn normalize_system(
    req: &mut Value,
    cfg: &ClaudeOAuthConfig,
    prompt_id: &str,
    prev_req: Option<&str>,
) {
    let mut blocks: Vec<Value> = match req.get("system") {
        Some(Value::String(s)) if !s.trim().is_empty() => {
            vec![json!({"type": "text", "text": s})]
        }
        // An empty string would become an empty text block, which the API
        // rejects outright ("text content blocks must be non-empty").
        Some(Value::String(_)) | None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => a.clone(),
        // Anything else is malformed; drop it rather than forward a 400.
        Some(_) => vec![],
    };

    // A stand-in. The CLI writes `cch=00000` and replaces it as the request goes
    // out (escaping every other `cch=` in the body so only this one is hit),
    // with a value we can't reproduce. A hash of the client's own system text,
    // before injection, at least tracks the prompt; the API has accepted it.
    let joined: String = blocks
        .iter()
        .map(block_text)
        .collect::<Vec<_>>()
        .join("\u{1f}");
    let cch = hex_digest(&joined, 5);

    let has_identity = blocks.iter().take(3).any(|b| {
        let text = block_text(b);
        IDENTITY_PREFIXES.iter().any(|p| text.starts_with(p))
    });
    let has_billing = blocks
        .first()
        .is_some_and(|b| block_text(b).starts_with(BILLING_PREFIX));
    let continues_thread = continued_message(req).is_some();

    if !has_identity && !continues_thread {
        // Slot the identity *after* a billing block the client already sent —
        // inserting at 0 unconditionally would demote theirs out of position 0,
        // which is the one thing the billing block's placement requires.
        let at = usize::from(has_billing);
        blocks.insert(at, json!({"type": "text", "text": identity_text(cfg)}));
    }
    if !has_billing {
        let version = short_version(&cfg.cli_version);
        let fingerprint = version_fingerprint(req, &version);
        let mut billing = format!(
            "{} cc_version={version}.{fingerprint}; cc_entrypoint={}; cch={};",
            BILLING_PREFIX, cfg.entrypoint, cch
        );
        if let Some(prev) = prev_req.filter(|p| !p.is_empty()) {
            billing.push_str(&format!(" cc_prev_req={prev};"));
        }
        billing.push_str(&format!(" cc_prompt_id={prompt_id}; cc_turn_origin=human;"));
        // A continuation carries only its newest turn, so its place in the
        // conversation is unknown here. The CLI drops both fields when it doesn't
        // know them either, which beats a count restarted at 1.
        if !continues_thread {
            let (prompt_index, turn_index) = turn_position(req);
            billing.push_str(&format!(
                " cc_prompt_index={prompt_index}; cc_turn_index={turn_index};"
            ));
        }
        // Emitted unconditionally to match the 2.1.354 capture; the compiled
        // CLI binary does not expose when it is set.
        billing.push_str(" cc_exact_input=true;");
        blocks.insert(0, json!({"type": "text", "text": billing}));
    }

    req["system"] = Value::Array(blocks);
}

/// Text of the first user message, used to derive a session id that's stable for
/// the life of a conversation.
fn first_user_text(req: &Value) -> String {
    let Some(messages) = req.get("messages").and_then(|m| m.as_array()) else {
        return String::new();
    };
    let Some(first) = messages.first() else {
        return String::new();
    };
    match first.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(block_text)
            .collect::<Vec<_>>()
            .join("\u{1f}"),
        _ => String::new(),
    }
}

/// The message a `thread` continuation picks up from (`""` when it names none),
/// or `None` when the request isn't one.
fn continued_message(req: &Value) -> Option<&str> {
    let thread = req.get("thread")?;
    if thread.get("type").and_then(|t| t.as_str()) != Some("continue") {
        return None;
    }
    Some(
        thread
            .get("previous_message_id")
            .and_then(|m| m.as_str())
            .unwrap_or_default(),
    )
}

/// Session id for this request: the client's own if it sent one, else derived
/// from the conversation's opening message so it stays put across turns.
///
/// A `thread` continuation carries only its newest turn, not the opening, so it
/// is keyed on the message it continues instead. Hashing the turn would hand
/// every tool-result-only continuation of every conversation the same session,
/// and with it another conversation's `cc_prev_req`. A session keyed this way has
/// no earlier call on record, so a continuation goes without `cc_prev_req`
/// rather than borrowing one. A continuation that names no message has nothing
/// stable to key on at all, so it gets a fresh session of its own.
pub fn session_id(req: &Value, client_session: Option<&str>) -> String {
    match client_session {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => match continued_message(req) {
            Some(prev) if !prev.is_empty() => stable_uuid(&format!("claude-proxy-thread:{prev}")),
            Some(_) => uuid::Uuid::new_v4().to_string(),
            None => stable_uuid(&format!("claude-proxy-session:{}", first_user_text(req))),
        },
    }
}

fn is_user(message: &Value) -> bool {
    message.get("role").and_then(|r| r.as_str()) == Some("user")
}

/// Whether a `user` message is a prompt someone typed rather than a tool-loop
/// turn: string content, or blocks with no `tool_result` among them. Tool-loop
/// turns carry tool results (plus, in Claude Code, system-reminder text beside
/// them).
fn is_typed_prompt(message: &Value) -> bool {
    match message.get("content") {
        Some(Value::String(_)) => true,
        Some(Value::Array(blocks)) => !blocks
            .iter()
            .any(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result")),
        _ => false,
    }
}

/// The last user message the *human* typed ([`is_typed_prompt`]) as its position
/// in `messages` plus its text. Skipping tool-loop turns is what makes the value
/// stable across one turn's tool calls. The position is what tells two identical
/// prompts apart: "hi" sent twice in one session is two prompts, and only the
/// index knows it.
fn last_human_turn(req: &Value) -> (usize, String) {
    let Some(messages) = req.get("messages").and_then(|m| m.as_array()) else {
        return (0, String::new());
    };
    messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, m)| is_user(m) && is_typed_prompt(m))
        .map(|(i, m)| {
            let text = match m.get("content") {
                Some(Value::Array(blocks)) => blocks
                    .iter()
                    .map(block_text)
                    .collect::<Vec<_>>()
                    .join("\u{1f}"),
                content => content
                    .and_then(|c| c.as_str())
                    .unwrap_or_default()
                    .to_string(),
            };
            (i, text)
        })
        .unwrap_or_default()
}

/// `cc_prompt_index` and `cc_turn_index`: where this call sits in the
/// conversation. The CLI counts both from 1, moving the turn index on every user
/// turn (a typed prompt or a round of tool results) and the prompt index only on
/// a typed prompt. From a transcript that's the user messages, and those of them
/// that are typed prompts, the same test [`prompt_id`] keys on, so the prompt
/// index moves exactly when the prompt id does. The CLI drops both fields after
/// compacting a conversation, which a transcript doesn't show, so here a
/// compacted conversation just counts from its new start.
fn turn_position(req: &Value) -> (usize, usize) {
    let users: Vec<&Value> = req
        .get("messages")
        .and_then(|m| m.as_array())
        .into_iter()
        .flatten()
        .filter(|m| is_user(m))
        .collect();
    let prompts = users.iter().filter(|m| is_typed_prompt(m)).count();
    (prompts, users.len().max(1))
}

/// The billing block the client sent itself, if any: a `system` whose first block
/// (or whole string) is one, which [`normalize_system`] keeps as it is.
fn client_billing(req: &Value) -> Option<&str> {
    let first = match req.get("system")? {
        Value::String(s) => s.as_str(),
        Value::Array(blocks) => block_text(blocks.first()?),
        _ => return None,
    };
    first.starts_with(BILLING_PREFIX).then_some(first)
}

/// `cc_prompt_id`: a UUID the real CLI mints per user prompt and repeats on every
/// API call of that turn's tool loop, in the billing block and in the
/// `x-claude-code-prompt-id` header, so the two must match. The id in a billing
/// block the client sent itself (Claude Code over MITM) wins whatever its shape,
/// since that block goes upstream as it is; only a value that couldn't be a
/// header is passed over. Then the client's own header, which has to be a
/// hyphenated UUID. Otherwise it's derived from the session plus the last human
/// message's position and text, so it holds across the loop (tool turns only
/// append after it) and changes on the next prompt — even a repeated one.
pub fn prompt_id(req: &Value, session: &str, client_prompt: Option<&str>) -> String {
    let is_uuid = |p: &&str| p.len() == 36 && uuid::Uuid::parse_str(p).is_ok();
    let from_billing = client_billing(req)
        .and_then(|billing| {
            billing
                .split(';')
                .find_map(|field| field.trim().strip_prefix("cc_prompt_id="))
        })
        // What an HTTP header value may hold: visible ASCII, space and tab.
        .filter(|id| {
            !id.is_empty() && id.bytes().all(|b| b == b'\t' || (b' '..=b'~').contains(&b))
        });
    if let Some(id) = from_billing.or(client_prompt.filter(is_uuid)) {
        return id.to_string();
    }
    let (index, text) = last_human_turn(req);
    // A continuation's positions count within its newest turn only, so the same
    // words sent twice would hash alike; the message it continues tells them apart.
    let seed = match continued_message(req).filter(|m| !m.is_empty()) {
        Some(prev) => format!("claude-proxy-prompt:{session}:{prev}:{index}:{text}"),
        None => format!("claude-proxy-prompt:{session}:{index}:{text}"),
    };
    stable_uuid(&seed)
}

/// Set `metadata.user_id` to the CLI's shape: a JSON *string* holding
/// `device_id` / `account_uuid` / `session_id`. A client-supplied `user_id` is
/// left alone. `account_uuid` is omitted when unknown rather than faked — a
/// wrong uuid is a worse signal than a missing one.
pub fn apply_metadata(req: &mut Value, session_id: &str, account_uuid: Option<&str>) {
    if req
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(|u| u.as_str())
        .is_some_and(|u| !u.is_empty())
    {
        return;
    }
    let mut ids = Map::new();
    ids.insert("device_id".into(), json!(device_id()));
    if let Some(uuid) = account_uuid.filter(|u| !u.is_empty()) {
        ids.insert("account_uuid".into(), json!(uuid));
    }
    ids.insert("session_id".into(), json!(session_id));
    let user_id = Value::Object(ids).to_string();

    match req.get_mut("metadata") {
        Some(Value::Object(m)) => {
            m.insert("user_id".into(), json!(user_id));
        }
        _ => req["metadata"] = json!({"user_id": user_id}),
    }
}

/// Cosmetic body fields a real CLI always sends. Inert — `previous_message_id`
/// is null on a fresh turn anyway — but its absence is a fingerprint.
pub fn apply_cosmetic_fields(req: &mut Value) {
    if req.get("diagnostics").is_none() {
        req["diagnostics"] = json!({"previous_message_id": null});
    }
}

/// Ensure the API's required `max_tokens` is present. Returns true when injected,
/// so the caller can log that it substituted a value the client didn't choose.
pub fn ensure_max_tokens(req: &mut Value) -> bool {
    if req.get("max_tokens").and_then(|m| m.as_u64()).is_some() {
        return false;
    }
    req["max_tokens"] = json!(DEFAULT_MAX_TOKENS);
    true
}

/// Merge `[claude_oauth.inject]` into the body. Client-supplied values win, so
/// the escape hatch can't quietly override what the caller explicitly asked for.
pub fn apply_inject(req: &mut Value, cfg: &ClaudeOAuthConfig) {
    for (key, value) in &cfg.inject {
        if req.get(key).is_none() {
            req[key] = value.clone();
        }
    }
}

/// Strip our routing prefix and apply `[claude_oauth.model_map]`, yielding the
/// real Anthropic model name to send upstream.
pub fn resolve_model(model_full: &str, cfg: &ClaudeOAuthConfig) -> String {
    let bare = model_full
        .strip_prefix(&format!("{}/", cfg.prefix))
        .unwrap_or(model_full);
    cfg.model_map
        .get(bare)
        .cloned()
        .unwrap_or_else(|| bare.to_string())
}

/// Client betas refused unless `[claude_oauth] betas` lists that exact value,
/// because both can spend beyond the subscription: `fallback-credit-*`
/// authorizes API credits once the quota runs out, and `fast-mode-*` asks for
/// pricier fast output (its `speed` field is handled by [`strip_fast_mode`]).
/// This is a denylist, so a billing beta Anthropic adds later is forwarded until
/// it's added here.
const BLOCKED_CLIENT_BETA_PREFIXES: &[&str] = &["fallback-credit-", "fast-mode-"];

/// If `beta` ends with `-YYYY-MM-DD`, the stem before that date
/// (`server-side-fallback-2026-07-01` -> `server-side-fallback`). Sliced with
/// `str::get`: the betas come from TOML and from clients, and a byte offset
/// inside a multi-byte character would make `split_at` panic.
fn dated_beta_stem(beta: &str) -> Option<&str> {
    let split = beta.len().checked_sub(11)?;
    let stem = beta.get(..split).filter(|s| !s.is_empty())?;
    let date = beta.get(split..)?.as_bytes();
    let digits = |r: std::ops::Range<usize>| date[r].iter().all(u8::is_ascii_digit);
    let dated = date[0] == b'-'
        && digits(1..5)
        && date[5] == b'-'
        && digits(6..8)
        && date[8] == b'-'
        && digits(9..11);
    dated.then_some(stem)
}

/// The `anthropic-beta` header: `[claude_oauth] betas` in order, then the
/// client's own values in the client's order, deduped exactly. Returns the
/// header and the client betas refused under [`BLOCKED_CLIENT_BETA_PREFIXES`],
/// from one pass, so the warning can't disagree with what was sent. Without a
/// client header the result is exactly the configured list.
///
/// The client's values are semantic, like its body fields: many pair with a body
/// field the API rejects without them. Claude Code's Auto Mode sends `safeguards`
/// with `dangerous-tool-use-2026-09-03`, and with the beta dropped every turn
/// failed on `safeguards: Extra inputs are not permitted`, so dropping never
/// avoided a 400, it only moved it. A beta the API doesn't recognize still 400s
/// (`Unexpected value(s) … for the anthropic-beta header`), as it would for the
/// same client talking to the API directly.
///
/// A configured beta ending in `-YYYY-MM-DD` gives way, in its own position, to
/// the client's beta of the same stem when the client named that stem but not
/// this value. Some stems are exclusive versions of one feature:
/// `message-threads-2026-08-12` with `message-threads-2026-12-01` is a 400
/// (`Cannot use both …`) although the API doesn't know `-12-01` (alone it's
/// `Unexpected value(s)`), so the check is on the stem, and a client on a real
/// newer date would fail every request. Others are separate features, and the
/// name can't tell which: Claude
/// Code 2.1.337 registers `server-side-fallback-2026-06-01` and `-07-01` as two
/// betas, and the API takes both in one header. So the client decides for any
/// stem it names, and its own betas are never replaced or collapsed.
/// [`MANDATORY_BETA`] never gives way.
pub fn merge_betas<'a>(
    cfg: &'a ClaudeOAuthConfig,
    client: impl Iterator<Item = &'a str>,
) -> (String, Vec<String>) {
    let configured: Vec<&str> = cfg
        .betas
        .iter()
        .map(|b| b.trim())
        .filter(|b| !b.is_empty())
        .collect();
    let mut requested: Vec<&str> = Vec::new();
    let mut refused: Vec<String> = Vec::new();
    for beta in client.flat_map(|v| v.split(',')).map(str::trim) {
        if beta.is_empty() || requested.contains(&beta) || refused.iter().any(|r| r == beta) {
            continue;
        }
        let billing = BLOCKED_CLIENT_BETA_PREFIXES
            .iter()
            .any(|p| beta.starts_with(p));
        if billing && !configured.contains(&beta) {
            refused.push(beta.to_string());
        } else {
            requested.push(beta);
        }
    }
    let mut out: Vec<&str> = Vec::new();
    for &beta in &configured {
        let theirs = match dated_beta_stem(beta) {
            Some(stem) if beta != MANDATORY_BETA && !requested.contains(&beta) => requested
                .iter()
                .copied()
                .find(|r| dated_beta_stem(r) == Some(stem)),
            _ => None,
        };
        let beta = theirs.unwrap_or(beta);
        if !out.contains(&beta) {
            out.push(beta);
        }
    }
    for beta in requested {
        if !out.contains(&beta) {
            out.push(beta);
        }
    }
    (out.join(","), refused)
}

/// Drop a non-`standard` `speed` from the body unless `[claude_oauth] betas`
/// lists a `fast-mode-*` beta, returning the dropped value for the log.
///
/// Refusing the client's `fast-mode-*` beta isn't enough on its own: the API
/// reads `speed` without it (an organization without fast mode answers
/// `"speed": "fast"` with `Fast mode is not enabled for your organization`, not
/// with `Extra inputs are not permitted`), so the field is what asks for the
/// faster, pricier output. Without it the request runs at standard speed rather
/// than failing or spending. The caller runs this after `[claude_oauth.inject]`,
/// so an injected `speed` is held to the same rule: the beta is the one opt-in.
pub fn strip_fast_mode(req: &mut Value, cfg: &ClaudeOAuthConfig) -> Option<Value> {
    if cfg.betas.iter().any(|b| b.trim().starts_with("fast-mode-")) {
        return None;
    }
    let body = req.as_object_mut()?;
    let fast = body
        .get("speed")
        .is_some_and(|s| s.as_str() != Some("standard"));
    if fast {
        body.remove("speed")
    } else {
        None
    }
}

/// `user-agent` value: `claude-cli/<major.minor.patch> (external, <entrypoint>)`,
/// with `, agent-sdk/<agent_sdk_version>` appended for a non-`cli` entrypoint —
/// those surfaces (VS Code, the SDK) run the CLI through the Agent SDK, which
/// stamps its own version there. `cli_version` is trimmed to three dotted
/// components, so an older config still carrying a suffix sends the same value.
pub fn user_agent(cfg: &ClaudeOAuthConfig) -> String {
    let mut ua = format!(
        "claude-cli/{} (external, {}",
        short_version(&cfg.cli_version),
        cfg.entrypoint
    );
    if cfg.entrypoint != "cli" {
        ua.push_str(&format!(", agent-sdk/{}", cfg.agent_sdk_version));
    }
    ua.push(')');
    ua
}

/// The `x-stainless-*` fingerprint of the Node SDK the CLI ships with. Replaces
/// whatever the calling SDK sent, so a Python/Rust client doesn't leak its own.
pub const STAINLESS_HEADERS: &[(&str, &str)] = &[
    ("x-stainless-arch", "arm64"),
    ("x-stainless-lang", "js"),
    ("x-stainless-os", "MacOS"),
    ("x-stainless-package-version", "0.128.0"),
    ("x-stainless-retry-count", "0"),
    ("x-stainless-runtime", "node"),
    ("x-stainless-runtime-version", "v26.12.1"),
    ("x-stainless-timeout", "600"),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ClaudeOAuthConfig {
        ClaudeOAuthConfig::default()
    }

    const PROMPT: &str = "931ee6a5-aadc-40ca-830a-28b845e88e15";

    fn texts(req: &Value) -> Vec<String> {
        req["system"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| block_text(b).to_string())
            .collect()
    }

    #[test]
    fn string_system_becomes_blocks_with_client_prompt_last() {
        let mut req = json!({"system": "You are a pirate."});
        normalize_system(&mut req, &cfg(), PROMPT, None);
        let t = texts(&req);
        assert_eq!(t.len(), 3);
        assert!(t[0].starts_with(BILLING_PREFIX));
        assert_eq!(t[1], IDENTITY_CLI);
        assert_eq!(t[2], "You are a pirate.");
    }

    #[test]
    fn absent_system_gets_exactly_the_two_injected_blocks() {
        let mut req = json!({"messages": []});
        normalize_system(&mut req, &cfg(), PROMPT, None);
        let t = texts(&req);
        assert_eq!(t.len(), 2);
        assert!(t[0].starts_with(BILLING_PREFIX));
        assert_eq!(t[1], IDENTITY_CLI);
    }

    #[test]
    fn empty_string_system_never_yields_an_empty_text_block() {
        let mut req = json!({"system": "   "});
        normalize_system(&mut req, &cfg(), PROMPT, None);
        assert_eq!(texts(&req).len(), 2);
        assert!(texts(&req).iter().all(|t| !t.trim().is_empty()));
    }

    #[test]
    fn real_claude_code_body_is_left_alone() {
        // Every identity wording Claude Code 2.1.337 sends, the Agent SDK's own
        // included, which shares no prefix with the other two.
        let identities = [
            IDENTITY_CLI,
            IDENTITY_SDK,
            "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
        ];
        for identity in identities {
            let mut req = json!({"system": [
                {"type": "text", "text": "x-anthropic-billing-header: cc_version=9.9.9; cc_entrypoint=cli; cch=abcde;"},
                {"type": "text", "text": identity},
                {"type": "text", "text": "harness", "cache_control": {"type": "ephemeral"}},
            ]});
            let before = req.clone();
            normalize_system(&mut req, &cfg(), PROMPT, None);
            assert_eq!(req, before, "{identity}");
        }
    }

    #[test]
    fn billing_without_identity_keeps_billing_first() {
        let client_billing = "x-anthropic-billing-header: cc_version=9.9.9; cc_entrypoint=cli; cch=abcde;";
        let mut req = json!({"system": [
            {"type": "text", "text": client_billing},
            {"type": "text", "text": "harness"},
        ]});
        normalize_system(&mut req, &cfg(), PROMPT, None);
        let t = texts(&req);
        assert_eq!(t.len(), 3);
        // The client's own billing block must stay at index 0 — inserting the
        // identity at 0 would demote it.
        assert_eq!(t[0], client_billing);
        assert_eq!(t[1], IDENTITY_CLI);
        assert_eq!(t[2], "harness");
    }

    #[test]
    fn identity_without_billing_gains_only_billing() {
        let mut req = json!({"system": [{"type": "text", "text": IDENTITY_CLI}]});
        normalize_system(&mut req, &cfg(), PROMPT, None);
        let t = texts(&req);
        assert_eq!(t.len(), 2);
        assert!(t[0].starts_with(BILLING_PREFIX));
        assert_eq!(t[1], IDENTITY_CLI);
    }

    #[test]
    fn injected_blocks_carry_no_cache_control() {
        let mut req = json!({"system": "hi"});
        normalize_system(&mut req, &cfg(), PROMPT, None);
        let blocks = req["system"].as_array().unwrap();
        assert!(blocks[0].get("cache_control").is_none());
        assert!(blocks[1].get("cache_control").is_none());
    }

    #[test]
    fn billing_block_reports_configured_version_and_entrypoint() {
        let mut c = cfg();
        c.cli_version = "2.1.280".into();
        c.entrypoint = "cli".into();
        let mut req = json!({"system": "hi"});
        normalize_system(&mut req, &c, PROMPT, None);
        let billing = texts(&req)[0].clone();
        // No messages: all three sampled characters fall back to `0`.
        assert!(billing.contains("cc_version=2.1.280.d7b;"));
        assert!(billing.contains("cc_entrypoint=cli;"));
        assert!(billing.contains("cch="));
    }

    /// Expected suffixes come from running the CLI's own fingerprint function
    /// (from the 2.1.280 bundle) under node on the same inputs.
    #[test]
    fn version_fingerprint_matches_the_cli() {
        let text = "Fix the failing test in src/main.rs please";
        let as_string = json!({"messages": [{"role": "user", "content": text}]});
        let as_blocks = json!({"messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": ""}},
            {"type": "text", "text": text},
            {"type": "text", "text": "a later block is ignored"},
        ]}]});
        assert_eq!(version_fingerprint(&as_string, "2.1.280"), "c78");
        assert_eq!(version_fingerprint(&as_blocks, "2.1.280"), "c78");
        // Short text pads with `0`; indices count UTF-16 units, not chars.
        let short = json!({"messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(version_fingerprint(&short, "2.1.280"), "d7b");
        let emoji = json!({"messages": [{"role": "user", "content": "\u{1F600} abcdefghijklmnopqrstuvwxyz"}]});
        assert_eq!(version_fingerprint(&emoji, "2.1.280"), "9f0");
    }

    #[test]
    fn a_legacy_suffix_in_cli_version_is_replaced_by_the_fingerprint() {
        let mut c = cfg();
        c.cli_version = "2.1.280.dc2".into();
        let mut req = json!({"messages": [{"role": "user", "content": "hi"}]});
        normalize_system(&mut req, &c, PROMPT, None);
        assert!(texts(&req)[0].contains("cc_version=2.1.280.d7b;"));
    }

    #[test]
    fn billing_block_ends_with_prev_req_prompt_id_origin_position_and_exact_input() {
        let mut req = json!({"system": "hi"});
        normalize_system(&mut req, &cfg(), PROMPT, Some("req_011CedER1kNBruBQPL5MuyAv"));
        let billing = texts(&req)[0].clone();
        assert!(billing.ends_with(&format!(
            "; cc_prev_req=req_011CedER1kNBruBQPL5MuyAv; cc_prompt_id={PROMPT}; \
             cc_turn_origin=human; cc_prompt_index=0; cc_turn_index=1; cc_exact_input=true;"
        )));
        // Every field is `key=value;` separated by single spaces, like the CLI's.
        assert!(!billing.contains(";;") && !billing.contains("  "));
    }

    #[test]
    fn fresh_session_omits_prev_req_rather_than_faking_one() {
        let mut req = json!({"system": "hi"});
        normalize_system(&mut req, &cfg(), PROMPT, None);
        let billing = texts(&req)[0].clone();
        assert!(!billing.contains("cc_prev_req"));
        assert!(billing.ends_with(&format!(
            "; cc_prompt_id={PROMPT}; cc_turn_origin=human; cc_prompt_index=0; cc_turn_index=1; \
             cc_exact_input=true;"
        )));
    }

    #[test]
    fn billing_block_counts_prompts_and_turns_like_the_cli() {
        let position = |mut req: Value| {
            normalize_system(&mut req, &cfg(), PROMPT, None);
            let billing = texts(&req)[0].clone();
            billing
                .split("cc_turn_origin=human; ")
                .nth(1)
                .unwrap()
                .strip_suffix(" cc_exact_input=true;")
                .unwrap()
                .to_string()
        };
        let tool_round = vec![
            json!({"role": "user", "content": "do X"}),
            json!({"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "f", "input": {}}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]}),
        ];
        // A fresh conversation is the CLI's first prompt and first turn.
        assert_eq!(
            position(json!({"messages": [{"role": "user", "content": "do X"}]})),
            "cc_prompt_index=1; cc_turn_index=1;"
        );
        // A tool round is a new turn of the same prompt...
        assert_eq!(
            position(json!({"messages": tool_round})),
            "cc_prompt_index=1; cc_turn_index=2;"
        );
        // ...and the next typed prompt starts a new one. A mid-conversation
        // `system` message is neither.
        let mut next = tool_round.clone();
        next.push(json!({"role": "assistant", "content": "done"}));
        next.push(json!({"role": "system", "content": [{"type": "text", "text": "note"}]}));
        next.push(json!({"role": "user", "content": "now Y"}));
        assert_eq!(
            position(json!({"messages": next})),
            "cc_prompt_index=2; cc_turn_index=3;"
        );
    }

    /// Claude Code puts its `<system-reminder>` blocks in front of the typed
    /// prompt in the first user message, and the CLI fingerprints the prompt:
    /// on a captured 2.1.333 request, only the prompt's block reproduces the
    /// `cc_version` suffix the CLI sent.
    #[test]
    fn version_fingerprint_skips_the_reminders_claude_code_prepends() {
        let prompt = "Fix the failing test in src/main.rs please";
        let with_reminders = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "<system-reminder>\nCodebase instructions\n</system-reminder>"},
            {"type": "text", "text": "<system-reminder>\nmore context\n</system-reminder>"},
            {"type": "text", "text": prompt},
        ]}]});
        // Same suffix as the bare prompt in `version_fingerprint_matches_the_cli`.
        assert_eq!(version_fingerprint(&with_reminders, "2.1.280"), "c78");
        // Matches the captured 2.1.354 request ("hi!" after four reminders).
        let captured = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "<system-reminder>\ninstructions\n</system-reminder>"},
            {"type": "text", "text": "hi!"},
        ]}]});
        assert_eq!(version_fingerprint(&captured, "2.1.354"), "023");
    }

    #[test]
    fn thread_continuation_gets_billing_but_no_identity() {
        // The thread already holds the system prompt it was created with, and
        // the CLI's own continuations carry only the billing block.
        let thread = json!({"type": "continue", "previous_message_id": "msg_01"});
        let mut bare = json!({"thread": thread, "messages": [{"role": "user", "content": "next"}]});
        normalize_system(&mut bare, &cfg(), PROMPT, None);
        let t = texts(&bare);
        assert_eq!(t.len(), 1);
        assert!(t[0].starts_with(BILLING_PREFIX));
        // It carries only its newest turn, so where it sits in the conversation
        // is unknown: no indices, rather than a count restarted at 1.
        assert!(!t[0].contains("cc_prompt_index") && !t[0].contains("cc_turn_index"));
        assert!(t[0].ends_with("cc_turn_origin=human; cc_exact_input=true;"));

        let client_billing =
            "x-anthropic-billing-header: cc_version=9.9.9; cc_entrypoint=cli; cch=abcde;";
        let mut cli =
            json!({"thread": thread, "system": [{"type": "text", "text": client_billing}]});
        let before = cli.clone();
        normalize_system(&mut cli, &cfg(), PROMPT, None);
        assert_eq!(cli, before);

        // Creating a thread is an ordinary first request.
        let mut create = json!({"thread": {"type": "create"}, "system": "hi"});
        normalize_system(&mut create, &cfg(), PROMPT, None);
        assert_eq!(texts(&create)[1], IDENTITY_CLI);
    }

    #[test]
    fn default_versions_reproduce_the_cli_user_agent() {
        assert_eq!(user_agent(&cfg()), "claude-cli/2.1.354 (external, cli)");
        let mut c = cfg();
        c.entrypoint = "claude-vscode".into();
        assert_eq!(
            user_agent(&c),
            "claude-cli/2.1.354 (external, claude-vscode, agent-sdk/0.3.354)"
        );
    }

    #[test]
    fn prompt_id_holds_across_a_tool_loop_and_changes_on_the_next_prompt() {
        let turn1 = json!({"messages": [{"role": "user", "content": "do X"}]});
        let turn1_tool = json!({"messages": [
            {"role": "user", "content": "do X"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "f", "input": {}}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t", "content": "ok"},
                {"type": "text", "text": "<system-reminder>changes each call</system-reminder>"},
            ]},
        ]});
        let turn2 = json!({"messages": [
            {"role": "user", "content": "do X"},
            {"role": "assistant", "content": "done"},
            {"role": "user", "content": "now Y"},
        ]});
        // The same words again are a *new* prompt — the CLI mints a fresh id.
        let turn2_repeat = json!({"messages": [
            {"role": "user", "content": "do X"},
            {"role": "assistant", "content": "done"},
            {"role": "user", "content": "do X"},
        ]});
        let s = "sess";
        assert_eq!(prompt_id(&turn1, s, None), prompt_id(&turn1_tool, s, None));
        assert_ne!(prompt_id(&turn1, s, None), prompt_id(&turn2, s, None));
        assert_ne!(
            prompt_id(&turn1, s, None),
            prompt_id(&turn2_repeat, s, None)
        );
        assert_ne!(
            prompt_id(&turn1, s, None),
            prompt_id(&turn1, "other-session", None)
        );
        assert!(uuid::Uuid::parse_str(&prompt_id(&turn1, s, None)).is_ok());
    }

    #[test]
    fn a_client_prompt_id_wins_only_when_it_is_a_uuid() {
        let req = json!({"messages": [{"role": "user", "content": "do X"}]});
        let derived = prompt_id(&req, "sess", None);
        assert_eq!(prompt_id(&req, "sess", Some(PROMPT)), PROMPT);
        assert_eq!(prompt_id(&req, "sess", Some("not-a-uuid")), derived);
        assert_eq!(prompt_id(&req, "sess", Some("")), derived);
        // A UUID in another notation isn't what the CLI sends either.
        assert_eq!(
            prompt_id(&req, "sess", Some(&PROMPT.replace('-', ""))),
            derived
        );
    }

    #[test]
    fn a_billing_block_the_client_sent_decides_the_prompt_id() {
        // `normalize_system` keeps that block as it is, so its `cc_prompt_id` is
        // the one the body carries, and the header has to repeat it.
        let other = "5b1e4c6f-0c55-4b7a-9d31-2f0e8a6b7c10";
        let billing = |id: &str| {
            format!("x-anthropic-billing-header: cc_version=2.1.333.abc; cch=abcde; cc_prompt_id={id}; cc_turn_origin=human;")
        };
        let blocks = json!({"system": [{"type": "text", "text": billing(PROMPT)}]});
        assert_eq!(prompt_id(&blocks, "sess", Some(other)), PROMPT);
        assert_eq!(prompt_id(&blocks, "sess", None), PROMPT);
        let string = json!({"system": billing(PROMPT)});
        assert_eq!(prompt_id(&string, "sess", None), PROMPT);
        // Whatever id that block carries is what the body says, so the header
        // repeats it even when it isn't a UUID...
        let odd = json!({"system": [{"type": "text", "text": billing("not-a-uuid")}]});
        assert_eq!(prompt_id(&odd, "sess", Some(other)), "not-a-uuid");
        let spaced = json!({"system": [{"type": "text", "text": billing("a b")}]});
        assert_eq!(prompt_id(&spaced, "sess", Some(other)), "a b");
        // ...unless it couldn't be a header value at all.
        let broken = json!({"system": [{"type": "text", "text": billing("a\nb")}]});
        assert_eq!(prompt_id(&broken, "sess", Some(other)), other);
        // A billing block without a usable id leaves the header to decide.
        let no_id = json!({"system": [{"type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.333.abc; cch=abcde;"}]});
        assert_eq!(prompt_id(&no_id, "sess", Some(other)), other);
        // Only the block at index 0 is the client's billing block, as in
        // `normalize_system`; one further down gets ours in front of it.
        let buried = json!({"system": [
            {"type": "text", "text": "harness"},
            {"type": "text", "text": billing(PROMPT)},
        ]});
        assert_eq!(prompt_id(&buried, "sess", Some(other)), other);
    }

    #[test]
    fn non_cli_entrypoint_pairs_with_the_sdk_identity() {
        let mut c = cfg();
        c.entrypoint = "claude-vscode".into();
        let mut req = json!({"system": "hi"});
        normalize_system(&mut req, &c, PROMPT, None);
        assert_eq!(texts(&req)[1], IDENTITY_SDK);
    }

    #[test]
    fn cch_tracks_the_client_prompt() {
        let mut a = json!({"system": "one"});
        let mut b = json!({"system": "two"});
        normalize_system(&mut a, &cfg(), PROMPT, None);
        normalize_system(&mut b, &cfg(), PROMPT, None);
        assert_ne!(texts(&a)[0], texts(&b)[0]);
    }

    /// The outgoing `anthropic-beta` header and the refused client betas for one
    /// client header value (`None`: the client sent none).
    fn merged(cfg: &ClaudeOAuthConfig, client: Option<&str>) -> (String, Vec<String>) {
        merge_betas(cfg, client.into_iter())
    }

    #[test]
    fn beta_header_carries_the_mandatory_oauth_beta_once() {
        let (header, _) = merged(&cfg(), Some("oauth-2025-04-20"));
        assert!(header.contains("claude-code-20250219"));
        assert_eq!(header.matches("oauth-2025-04-20").count(), 1);
    }

    #[test]
    fn no_client_header_sends_exactly_the_configured_list() {
        let c = cfg();
        let (header, refused) = merged(&c, None);
        assert_eq!(header, c.betas.join(","));
        assert!(refused.is_empty());
    }

    #[test]
    fn client_betas_follow_the_configured_list_in_client_order() {
        // What Claude Code 2.1.337 sent beyond the configured list. Auto Mode's
        // `safeguards` field needs `dangerous-tool-use-2026-09-03`: with the
        // beta dropped, every turn failed on `safeguards: Extra inputs are not
        // permitted`.
        let c = cfg();
        let client = "oauth-2025-04-20, dangerous-tool-use-2026-09-03,afk-mode-2026-01-31,,\
                      redact-thinking-2026-02-12,structured-outputs-2025-12-15,afk-mode-2026-01-31";
        let (header, refused) = merged(&c, Some(client));
        let extra = "dangerous-tool-use-2026-09-03,afk-mode-2026-01-31,\
                     redact-thinking-2026-02-12,structured-outputs-2025-12-15";
        assert_eq!(header, format!("{},{extra}", c.betas.join(",")));
        assert!(refused.is_empty());
    }

    #[test]
    fn unknown_client_betas_are_forwarded_for_the_api_to_judge() {
        // This used to pin the opposite: a fixed list, so a stray beta couldn't
        // 400 the request. But dropping broke every beta that pairs with a body
        // field, and a value the API doesn't know 400s here exactly as it would
        // for the same client talking to the API directly.
        let (header, refused) = merged(&cfg(), Some("my-custom-beta"));
        assert!(header.ends_with(",my-custom-beta"));
        assert!(refused.is_empty());
    }

    #[test]
    fn client_billing_betas_are_refused_unless_configured() {
        let client = "fallback-credit-2026-06-01,fast-mode-2026-02-01,afk-mode-2026-01-31,\
                      fast-mode-2026-02-01";
        let (header, refused) = merged(&cfg(), Some(client));
        assert!(!header.contains("fallback-credit"));
        assert!(!header.contains("fast-mode"));
        assert!(header.ends_with(",afk-mode-2026-01-31"));
        assert_eq!(
            refused,
            ["fallback-credit-2026-06-01", "fast-mode-2026-02-01"]
        );

        // Listing the exact value opts in. A client's other date of it is still
        // not the operator's choice.
        let mut c = cfg();
        c.betas.push("fallback-credit-2026-06-01".into());
        let (header, refused) = merged(
            &c,
            Some("fallback-credit-2026-06-01,fallback-credit-2026-09-01"),
        );
        assert_eq!(header.matches("fallback-credit-").count(), 1);
        assert!(header.ends_with(",fallback-credit-2026-06-01"));
        assert_eq!(refused, ["fallback-credit-2026-09-01"]);
    }

    #[test]
    fn a_configured_beta_gives_way_to_the_clients_version_of_it() {
        // `message-threads-2026-08-12` with `-12-01` is the API's 400 `Cannot use
        // both …`, checked on the stem, so a client's other date takes the
        // configured one's place.
        let defaults = cfg().betas.join(",");
        let threads = defaults.replace("message-threads-2026-08-12", "message-threads-2026-12-01");
        assert_eq!(merged(&cfg(), Some("message-threads-2026-12-01")).0, threads);
        let fallback = defaults.replace(
            "server-side-fallback-2026-07-01",
            "server-side-fallback-2026-06-01",
        );
        assert_eq!(
            merged(&cfg(), Some("server-side-fallback-2026-06-01")).0,
            fallback
        );
        // OAuth credentials are refused without `oauth-2025-04-20`, so a client's
        // other date of it is only appended.
        assert_eq!(
            merged(&cfg(), Some("oauth-2026-01-01")).0,
            format!("{defaults},oauth-2026-01-01")
        );
    }

    #[test]
    fn the_clients_own_betas_are_never_collapsed() {
        let then = |extra: &str| format!("{},{extra}", cfg().betas.join(","));
        // Two features, not two versions of one: Claude Code 2.1.337 registers
        // `server-side-fallback-2026-06-01` and `-07-01` separately, and the API
        // takes both in one header.
        for client in [
            "server-side-fallback-2026-06-01,server-side-fallback-2026-07-01",
            "server-side-fallback-2026-07-01,server-side-fallback-2026-06-01",
        ] {
            assert_eq!(
                merged(&cfg(), Some(client)).0,
                then("server-side-fallback-2026-06-01")
            );
        }
        // The same shape, where `safeguards` needs the one a collapse could drop.
        let tool_use = "dangerous-tool-use-2026-10-15,dangerous-tool-use-2026-09-03";
        assert_eq!(merged(&cfg(), Some(tool_use)).0, then(tool_use));
        // An exclusive pair the client sent itself still reaches the API, whose
        // own 400 is what the client would get calling it directly.
        let threads = "message-threads-2026-08-12,message-threads-2026-12-01";
        assert_eq!(
            merged(&cfg(), Some(threads)).0,
            then("message-threads-2026-12-01")
        );
    }

    #[test]
    fn a_billing_beta_never_takes_a_configured_ones_place() {
        // A refused value isn't sent, so it can't push out the operator's choice.
        let mut c = cfg();
        c.betas.push("fallback-credit-2026-06-01".into());
        let (header, refused) = merged(&c, Some("fallback-credit-2026-09-01"));
        assert_eq!(header, c.betas.join(","));
        assert_eq!(refused, ["fallback-credit-2026-09-01"]);
    }

    #[test]
    fn a_stem_must_match_exactly() {
        // `mid-conversation-system` isn't `mid-conversation-system-clear-at`, and a
        // value with anything after its date has no stem.
        let client = "mid-conversation-system-2026-04-07,evaluate-safeguards-2026-11-21-grffcm";
        assert_eq!(
            merged(&cfg(), Some(client)).0,
            format!("{},{client}", cfg().betas.join(","))
        );
        assert_eq!(
            dated_beta_stem("server-side-fallback-2026-07-01"),
            Some("server-side-fallback")
        );
        assert_eq!(dated_beta_stem("claude-code-20250219"), None);
        assert_eq!(dated_beta_stem("-2026-07-01"), None);
        // The date's first byte would fall inside `é`, where `split_at` panics.
        assert_eq!(dated_beta_stem("é2026-07-01"), None);
    }

    #[test]
    fn fallback_credit_is_not_enabled_by_default() {
        assert!(!merged(&cfg(), None).0.contains("fallback-credit"));
    }

    #[test]
    fn fast_mode_speed_is_dropped_unless_configured() {
        // The API reads `speed` without the beta (an organization without fast
        // mode answers `Fast mode is not enabled for your organization`), so the
        // field, not just the beta, is what has to go.
        let mut req = json!({"speed": "fast", "max_tokens": 1});
        assert_eq!(strip_fast_mode(&mut req, &cfg()), Some(json!("fast")));
        assert_eq!(req, json!({"max_tokens": 1}));

        let mut standard = json!({"speed": "standard"});
        assert_eq!(strip_fast_mode(&mut standard, &cfg()), None);
        assert_eq!(standard, json!({"speed": "standard"}));

        let mut c = cfg();
        c.betas.push("fast-mode-2026-02-01".into());
        let mut opted_in = json!({"speed": "fast"});
        assert_eq!(strip_fast_mode(&mut opted_in, &c), None);
        assert_eq!(opted_in, json!({"speed": "fast"}));
    }

    #[test]
    fn model_prefix_is_stripped_and_aliases_apply() {
        let mut c = cfg();
        c.model_map
            .insert("claude-3-5-sonnet-latest".into(), "claude-sonnet-5".into());
        assert_eq!(resolve_model("claude-oauth/claude-opus-5", &c), "claude-opus-5");
        assert_eq!(resolve_model("claude-opus-5", &c), "claude-opus-5");
        assert_eq!(
            resolve_model("claude-oauth/claude-3-5-sonnet-latest", &c),
            "claude-sonnet-5"
        );
    }

    #[test]
    fn session_id_is_stable_across_turns_of_a_conversation() {
        let turn1 = json!({"messages": [{"role": "user", "content": "hello"}]});
        let turn2 = json!({"messages": [
            {"role": "user", "content": "hello"},
            {"role": "assistant", "content": "hi"},
            {"role": "user", "content": "more"},
        ]});
        assert_eq!(session_id(&turn1, None), session_id(&turn2, None));
        assert_ne!(
            session_id(&turn1, None),
            session_id(&json!({"messages": [{"role": "user", "content": "other"}]}), None)
        );
    }

    #[test]
    fn client_session_header_wins() {
        let req = json!({"messages": []});
        assert_eq!(session_id(&req, Some("abc")), "abc");
    }

    #[test]
    fn a_continuation_without_a_session_header_keys_on_the_message_it_continues() {
        let continuation = |prev: &str, content: Value| {
            json!({
                "thread": {"type": "continue", "previous_message_id": prev},
                "messages": [{"role": "user", "content": content}],
            })
        };
        // Hashing the newest turn gave every tool-result-only continuation of
        // every conversation one session, and with it another conversation's
        // `cc_prev_req`.
        let tool_result = json!([{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]);
        let a = continuation("msg_a", tool_result.clone());
        let b = continuation("msg_b", tool_result);
        assert_ne!(session_id(&a, None), session_id(&b, None));
        // The same words as the newest turn of two conversations are two
        // sessions, and two prompt ids.
        let a2 = continuation("msg_a", json!("go on"));
        let b2 = continuation("msg_b", json!("go on"));
        let (sa, sb) = (session_id(&a2, None), session_id(&b2, None));
        assert_ne!(sa, sb);
        assert_ne!(prompt_id(&a2, &sa, None), prompt_id(&b2, &sb, None));
        // One that names no message has nothing stable to key on, so it gets a
        // session of its own rather than one hashed from its newest turn.
        let unnamed = json!({
            "thread": {"type": "continue"},
            "messages": [{"role": "user", "content": "go on"}],
        });
        let plain = json!({"messages": [{"role": "user", "content": "go on"}]});
        assert_ne!(session_id(&unnamed, None), session_id(&plain, None));
        assert_ne!(session_id(&unnamed, None), session_id(&unnamed, None));
        // A session the client names still wins.
        assert_eq!(session_id(&a, Some("abc")), "abc");
    }

    #[test]
    fn repeated_prompts_on_a_continuation_get_their_own_prompt_ids() {
        // With a session the client names, the same words at the same position
        // of two continuations would hash alike; the message each continues
        // tells them apart.
        let continuation = |prev: &str| {
            json!({
                "thread": {"type": "continue", "previous_message_id": prev},
                "messages": [{"role": "user", "content": "run it again"}],
            })
        };
        assert_ne!(
            prompt_id(&continuation("msg_a"), "sess", None),
            prompt_id(&continuation("msg_b"), "sess", None)
        );
    }

    #[test]
    fn metadata_user_id_is_a_json_string_with_device_and_session() {
        let mut req = json!({"messages": []});
        apply_metadata(&mut req, "sess-1", Some("acct-1"));
        let raw = req["metadata"]["user_id"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed["session_id"], "sess-1");
        assert_eq!(parsed["account_uuid"], "acct-1");
        assert_eq!(parsed["device_id"].as_str().unwrap().len(), 64);
    }

    #[test]
    fn unknown_account_uuid_is_omitted_not_faked() {
        let mut req = json!({"messages": []});
        apply_metadata(&mut req, "sess-1", None);
        let raw = req["metadata"]["user_id"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(raw).unwrap();
        assert!(parsed.get("account_uuid").is_none());
    }

    #[test]
    fn client_metadata_is_preserved() {
        let mut req = json!({"metadata": {"user_id": "mine"}});
        apply_metadata(&mut req, "sess-1", None);
        assert_eq!(req["metadata"]["user_id"], "mine");
    }

    #[test]
    fn semantic_fields_are_never_invented() {
        let mut req = json!({"messages": [], "max_tokens": 10});
        normalize_system(&mut req, &cfg(), PROMPT, None);
        apply_cosmetic_fields(&mut req);
        apply_metadata(&mut req, "s", None);
        assert!(req.get("context_management").is_none());
        assert!(req.get("output_config").is_none());
        assert!(req.get("thinking").is_none());
    }

    #[test]
    fn inject_fills_gaps_but_never_overrides_the_client() {
        let mut c = cfg();
        c.inject.insert(
            "context_management".into(),
            json!({"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]}),
        );
        c.inject.insert("output_config".into(), json!({"effort": "high"}));
        let mut req = json!({"output_config": {"effort": "low"}});
        apply_inject(&mut req, &c);
        assert_eq!(req["context_management"]["edits"][0]["keep"], "all");
        assert_eq!(req["output_config"]["effort"], "low");
    }

    #[test]
    fn max_tokens_injected_only_when_missing() {
        let mut req = json!({"messages": []});
        assert!(ensure_max_tokens(&mut req));
        assert_eq!(req["max_tokens"], DEFAULT_MAX_TOKENS);
        let mut kept = json!({"max_tokens": 7});
        assert!(!ensure_max_tokens(&mut kept));
        assert_eq!(kept["max_tokens"], 7);
    }

    #[test]
    fn user_agent_drops_a_legacy_version_suffix() {
        let mut c = cfg();
        c.cli_version = "2.1.280.dc2".into();
        assert_eq!(user_agent(&c), "claude-cli/2.1.280 (external, cli)");
    }

    #[test]
    fn non_cli_entrypoint_carries_the_agent_sdk_suffix() {
        let mut c = cfg();
        c.cli_version = "2.1.280".into();
        c.entrypoint = "claude-vscode".into();
        c.agent_sdk_version = "0.3.280".into();
        assert_eq!(
            user_agent(&c),
            "claude-cli/2.1.280 (external, claude-vscode, agent-sdk/0.3.280)"
        );
    }

    #[test]
    fn default_betas_track_the_cli_and_keep_the_1m_window() {
        let (header, _) = merged(&cfg(), None);
        let betas: Vec<&str> = header.split(',').collect();
        assert!(betas.contains(&"thinking-display-updates-2026-08-18"));
        assert!(betas.contains(&"inline-tools-2026-09-15"));
        // Claude Code 2.1.333 sends `thread` on every request, and the API
        // rejects the field without this beta.
        assert!(betas.contains(&"message-threads-2026-08-12"));
        // 2.1.333 sends mid-conversation `role: "system"` messages under
        // `mid-conversation-system-clear-at-*` alone.
        assert!(!betas.contains(&"mid-conversation-system-2026-04-07"));
        // A client asks for a fallback with the `fallbacks` body field, which the
        // API rejects without this beta ("fallbacks: Extra inputs are not
        // permitted"). The beta alone falls back to nothing, so the choice stays
        // with the client.
        assert!(betas.contains(&"server-side-fallback-2026-07-01"));
        // The CLI adds it per model, but dropping it caps a 1M-window model at
        // 200K, so it stays for all.
        assert!(betas.contains(&"context-1m-2025-08-07"));
    }
}
