use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use tracing::warn;

use crate::compress::CompressConfig;

#[derive(Debug, Deserialize, Default)]
pub struct ProxyConfig {
    /// Listening port. Overridden by the `--port` CLI flag; falls back to
    /// [`crate::proxy::DEFAULT_PORT`] (7777) when neither is set.
    pub port: Option<u16>,
    pub upstream_proxy: Option<String>,
    /// Hosts whose `CONNECT` is relayed as an opaque TCP tunnel instead of being
    /// MITM'd, so nothing in the proxy sees their traffic (not even Map Local).
    /// `*` wildcards as in Map Local. The tunnel dials the host directly, not
    /// through `upstream_proxy`.
    #[serde(default)]
    pub no_mitm_hosts: Vec<String>,
    /// WebSocket URLs (`wss://…`, wildcards as in Map Local, matched with their
    /// query string) whose handshake is dialed directly instead of through
    /// `upstream_proxy`. TLS is still terminated here: the socket shares its host
    /// with traffic we intercept, and its URL is only visible inside TLS. Its
    /// frames already pass untouched, so this only keeps it away from a chained
    /// MITM, not from this proxy.
    #[serde(default)]
    pub no_mitm_websockets: Vec<String>,
    /// PEM-encoded X.509 CA cert to use for MITM instead of the auto-generated one.
    /// Must be set together with ca_key_path.
    pub ca_cert_path: Option<PathBuf>,
    /// PEM-encoded private key matching ca_cert_path.
    pub ca_key_path: Option<PathBuf>,
    #[serde(default)]
    pub map_local: Vec<MapLocalRule>,
    /// General proxy settings (credential dirs, custom model catalog). All fields
    /// optional — zero config gives working defaults.
    #[serde(default)]
    pub settings: Settings,
    /// OpenAI Chat Completions aggregator backends. Each `[[openai]]` entry is an
    /// OpenAI-compatible upstream selected by a provider prefix on the model
    /// (first `/`-segment); empty disables the `/v1/chat/completions` surface.
    #[serde(default)]
    pub openai: Vec<OpenAIProvider>,
    /// Content compression settings per downstream provider.
    #[serde(default)]
    pub compress: CompressConfig,
    /// Redirects specific Anthropic model names to a provider-prefixed Gemini
    /// model when intercepting `api.anthropic.com`. Key = exact `model` string
    /// the client sends (e.g. a real `claude-*` model); value = a normal
    /// provider-prefixed model (`gemini-cli/...`, `antigravity/...`,
    /// `vertex/...`). Empty by default — no entries means no change in
    /// behavior, since this is an opt-in exception to the provider-prefix gate.
    #[serde(default)]
    pub anthropic_model_map: HashMap<String, String>,
    /// Claude subscription passthrough: serve `/v1/messages` against the *real*
    /// Anthropic API using the Claude Code OAuth credential from the macOS
    /// Keychain. Absent disables the surface entirely; an empty `[claude_oauth]`
    /// table enables it with the defaults below.
    #[serde(default)]
    pub claude_oauth: Option<ClaudeOAuthConfig>,
    /// Cline as a built-in provider: serve `/v1/chat/completions` against
    /// `api.cline.bot` with a Cline account credential. Always on, like the
    /// Gemini providers — the `cline/` prefix is the consent, and nothing that
    /// *spends* a credential (a refresh, a write-back) happens until a request
    /// carries it; startup only reads the store to log which account is in
    /// play. `[cline]` is for overrides only. See [`crate::cline`].
    #[serde(default)]
    pub cline: ClineConfig,
    /// Antigravity coding plan on a Gemini Enterprise licence, served over the
    /// `businessaicode` API (`aicode/<experience>`). Absent disables the
    /// provider; an empty `[aicode]` table enables it with everything
    /// discovered from `:fetchLicenses`. See [`crate::gemini::aicode`].
    #[serde(default)]
    pub aicode: Option<AicodeConfig>,
    /// `antigravity/*` account selection. See [`AntigravityConfig`].
    #[serde(default)]
    pub antigravity: AntigravityConfig,
    /// `gemini-cli/*` ordered account/project sequence for sticky 429 rotation.
    /// Empty `accounts` keeps the historical single-account `Choice::First` behavior.
    #[serde(default)]
    pub gemini_cli: GeminiCliConfig,
}

/// `[gemini_cli]` - ordered `(email, project)` sequence for `gemini-cli/*`.
/// Starts at slot 0, advances to the next slot on HTTP 429/401/403 (wrapping
/// around), and stays there until the next failure — or until
/// `max_requests_per_slot` generation requests have been sent on that slot.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct GeminiCliConfig {
    #[serde(default)]
    pub accounts: Vec<AccountSlot>,
    /// Rotate to the next slot after this many completed non-rotatable
    /// generation requests on the active slot. Omitted or `0` disables it.
    #[serde(default)]
    pub max_requests_per_slot: usize,
}

/// One slot in `[[gemini_cli.accounts]]` or `[[antigravity.accounts]]`.
/// `project` overrides the credential file's `project_id` in memory only,
/// leaving the file untouched on disk.
#[derive(Debug, Deserialize, Clone, Default, PartialEq, Eq)]
pub struct AccountSlot {
    pub email: String,
    #[serde(default)]
    pub project: Option<String>,
}

/// `[antigravity]` - which stored `antigravity` credential(s) serve `antigravity/*`.
/// When `accounts` is non-empty, rotates in order on HTTP 429/401/403 (ignoring
/// `account_email`). When `accounts` is empty, one credential needs no config,
/// and several are refused unless `account_email` names one.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct AntigravityConfig {
    #[serde(default)]
    pub account_email: Option<String>,
    #[serde(default)]
    pub accounts: Vec<AccountSlot>,
    /// Rotate to the next slot after this many completed non-rotatable
    /// generation requests on the active slot. Omitted or `0` disables it.
    #[serde(default)]
    pub max_requests_per_slot: usize,
}

/// `[aicode]` — every field is an override for something the proxy can
/// otherwise discover, except `account_email`, which nothing else can supply:
/// the seat is provisioned to one Google account and this provider borrows a
/// stored `gemini-cli` credential rather than having a login of its own.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct AicodeConfig {
    /// Which stored `gemini-cli` credential holds the seat. Required whenever
    /// more than one is on disk — see [`crate::gemini::aicode::resolve_account`].
    #[serde(default)]
    pub account_email: Option<String>,
    /// Licence project. Discovered from `:fetchLicenses`; set it to
    /// disambiguate an account holding several licences, or to skip discovery.
    #[serde(default)]
    pub project: Option<String>,
    /// Licence location (`global`, `us`, …). Part of the upstream *hostname*.
    #[serde(default)]
    pub region: Option<String>,
    /// `entitlement.userTier` (`gcp-ge-plus-tier` / `gcp-ge-standard-tier`).
    /// Mandatory on the wire; optional here only because it is discoverable.
    #[serde(default)]
    pub user_tier: Option<String>,
    /// `[aicode.models]`: where `GET /v1beta/models` fetches the catalogue
    /// from, when that should not be the seat holder.
    #[serde(default)]
    pub models: Option<AicodeModelsConfig>,
    /// Ordered seat sequence (`[[aicode.accounts]]`). When non-empty, starts at
    /// slot 0, advances to the next slot on HTTP 429/401/403 or a seat failure
    /// (wrapping around), and stays there until the next one. A slot inherits none
    /// of the flat fields above; those apply only when the list is empty.
    #[serde(default)]
    pub accounts: Vec<AicodeAccountSlot>,
    /// Rotate to the next seat after this many completed non-rotatable
    /// generation requests on the active seat (excludes borrowed `countTokens`
    /// and model listings). Omitted or `0` disables it.
    #[serde(default)]
    pub max_requests_per_slot: usize,
}

/// One seat in `[[aicode.accounts]]`.
#[derive(Debug, Deserialize, Clone, Default, PartialEq, Eq)]
pub struct AicodeAccountSlot {
    pub email: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub user_tier: Option<String>,
}

/// `[aicode.models]` - the account and licence the model listing is fetched
/// for, independent of the seat that generation borrows. Absent, the listing
/// follows the seat holder. The catalogue call authorizes on the caller's own
/// licence, so `project` (and `region` / `user_tier`, which skip discovery
/// when all three are set) must be one this account holds.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct AicodeModelsConfig {
    /// Which stored `antigravity` credential to fetch with (`claude-proxy
    /// login antigravity`). Not the `gemini-cli` one generation borrows.
    pub account_email: String,
    /// Licence project to list. Discovered when this account holds exactly one.
    #[serde(default)]
    pub project: Option<String>,
    /// Licence location. Discovered from `:fetchLicenses` when unset.
    #[serde(default)]
    pub region: Option<String>,
    /// `entitlement.userTier`. Discovered from `:fetchLicenses` when unset.
    #[serde(default)]
    pub user_tier: Option<String>,
}

/// `[cline]` — see [`crate::cline`]. Every field has a working default, so the
/// table is optional; the surface is on regardless.
#[derive(Debug, Deserialize, Clone)]
pub struct ClineConfig {
    /// Model prefix for explicit routing (`cline/anthropic/claude-haiku-4.5`).
    /// This is the *only* way the surface is reached over MITM of
    /// `api.cline.bot`, so the real `cline` CLI is never hijacked.
    #[serde(default = "default_cline_prefix")]
    pub prefix: String,
    /// Serve unprefixed `/v1/chat/completions` on the plain-HTTP origin branch,
    /// so a client pointing `OPENAI_BASE_URL` at us works with Cline's real
    /// model names. Models a configured `[[openai]]` provider would claim are
    /// still left to it. Never affects the MITM branch.
    ///
    /// **Off by default** — the one explicit opt-in this surface has. With the
    /// surface always on, a bare `anthropic/claude-haiku-4.5` would otherwise
    /// silently spend the user's Cline account where it used to be an
    /// aggregator 400. (`[claude_oauth]` defaults this to `true` because there
    /// the *table* is the opt-in.)
    #[serde(default)]
    pub serve_unprefixed: bool,
    /// Cline API origin. Override for the staging environment
    /// (`https://core-api.staging.int.cline.bot`) or a local server.
    #[serde(default = "default_cline_base_url")]
    pub base_url: String,
    /// `X-CLIENT-VERSION` / `X-PLATFORM-VERSION`, and the `Cline/<v>`
    /// user-agent — the `cline` CLI's own version.
    #[serde(default = "default_cline_client_version")]
    pub client_version: String,
    /// `X-CORE-VERSION` — the `@cline/core` version the CLI bundles.
    #[serde(default = "default_cline_core_version")]
    pub core_version: String,
    /// Write refreshed tokens back to the store they came from. On by default:
    /// Cline rotates the refresh token, so keeping ours private would
    /// eventually invalidate the real `cline` CLI's login.
    #[serde(default = "default_true")]
    pub write_back: bool,
    /// The real CLI's `providers.json`. Normally discovered from
    /// `CLINE_PROVIDER_SETTINGS_PATH` / `CLINE_DATA_DIR` / `~/.cline/data`;
    /// set it when the CLI keeps its config somewhere else.
    #[serde(default)]
    pub settings_path: Option<PathBuf>,
}

fn default_cline_prefix() -> String {
    "cline".to_string()
}
fn default_cline_base_url() -> String {
    "https://api.cline.bot".to_string()
}
/// Versions a real `cline` CLI reports (`apps/cli` and `sdk/packages/core`).
/// They drift; both are config fields precisely so a stale default here is a
/// one-line fix rather than a rebuild.
fn default_cline_client_version() -> String {
    "3.0.60".to_string()
}
fn default_cline_core_version() -> String {
    "0.0.81".to_string()
}

impl Default for ClineConfig {
    fn default() -> Self {
        Self {
            prefix: default_cline_prefix(),
            serve_unprefixed: false,
            base_url: default_cline_base_url(),
            client_version: default_cline_client_version(),
            core_version: default_cline_core_version(),
            write_back: true,
            settings_path: None,
        }
    }
}

/// `[claude_oauth]` — see [`crate::claude_oauth`]. Every field has a working
/// default, so `[claude_oauth]` on its own is a valid, complete config.
#[derive(Debug, Deserialize, Clone)]
pub struct ClaudeOAuthConfig {
    /// Model prefix for explicit routing (`claude-oauth/claude-opus-5`). This is
    /// the *only* way the surface is reached over MITM of `api.anthropic.com`,
    /// so the real `claude` CLI is never hijacked.
    #[serde(default = "default_claude_prefix")]
    pub prefix: String,
    /// Serve unprefixed `/v1/messages` on the plain-HTTP origin branch, so a
    /// client pointing `ANTHROPIC_BASE_URL` at us works with real model names.
    /// Never affects the MITM branch.
    #[serde(default = "default_true")]
    pub serve_unprefixed: bool,
    /// `major.minor.patch` of the CLI we pose as: the `claude-cli/<v>`
    /// user-agent, and `cc_version` in the billing system block, where the
    /// three-hex suffix (`2.1.354.a24`) is computed per conversation. A suffix
    /// left over from an older config is ignored.
    #[serde(default = "default_cli_version")]
    pub cli_version: String,
    /// `cc_entrypoint` in the billing system block. `cli` pairs with the plain
    /// identity string and the bare user-agent; anything else (`claude-vscode`)
    /// pairs with the Agent SDK identity variant and the `agent-sdk/<v>`
    /// user-agent suffix.
    #[serde(default = "default_entrypoint")]
    pub entrypoint: String,
    /// The `agent-sdk/<v>` user-agent suffix sent alongside a non-`cli`
    /// entrypoint. Ignored when `entrypoint = "cli"`.
    #[serde(default = "default_agent_sdk_version")]
    pub agent_sdk_version: String,
    /// The start of the `anthropic-beta` header, sent in this order on every
    /// request and followed by the client's own betas (deduped). A value ending
    /// in `-YYYY-MM-DD` gives way, in its place, to the client's date of the same
    /// stem, since some dates exclude each other. A client's
    /// `fallback-credit-*` and `fast-mode-*` betas are the exception: both can
    /// spend beyond the subscription, so they are refused unless the exact value
    /// is listed here, and fast mode's `speed` body field is dropped unless some
    /// `fast-mode-*` value is. `oauth-2025-04-20` is mandatory for OAuth
    /// credentials and is re-added by validation even if removed here.
    #[serde(default = "default_betas")]
    pub betas: Vec<String>,
    /// Model aliases applied after the prefix is stripped: client model -> real
    /// Anthropic model.
    #[serde(default)]
    pub model_map: HashMap<String, String>,
    /// Write refreshed tokens back to the Keychain. On by default: Anthropic
    /// rotates the refresh token, so keeping ours private would eventually
    /// invalidate the real Claude Code login.
    #[serde(default = "default_true")]
    pub write_back: bool,
    /// A long-lived OAuth access token (`sk-ant-oat01-…`, from
    /// `claude setup-token`) to use instead of the Claude Code credential in the
    /// Keychain or `~/.claude/.credentials.json`. When set, that store is never
    /// read, and the token is never refreshed or written back (`write_back` is
    /// ignored): it has no refresh token, so an upstream `401` goes straight to
    /// the client. For hosts with no Claude Code sign-in, such as a headless
    /// server.
    #[serde(default)]
    pub oauth_token: Option<String>,
    /// Raw JSON object merged into the request body before forwarding. Escape
    /// hatch for CLI-fidelity fields we deliberately don't inject
    /// (`context_management`, `output_config`, …). Client-supplied values win.
    #[serde(default)]
    pub inject: HashMap<String, serde_json::Value>,
}

fn default_claude_prefix() -> String {
    "claude-oauth".to_string()
}
fn default_true() -> bool {
    true
}
fn default_cli_version() -> String {
    "2.1.354".to_string()
}
fn default_entrypoint() -> String {
    "cli".to_string()
}
fn default_agent_sdk_version() -> String {
    "0.3.354".to_string()
}

/// The `anthropic-beta` list a real `claude-cli` (2.1.354) sends on a main-loop
/// request, in its order (minus `fallback-credit-*`), plus two it adds only to
/// some requests: `context-1m-2025-08-07` and `server-side-fallback-2026-07-01`.
/// The list is the same on a thread's first request and on its continuations.
///
/// The CLI sends that beta only together with a `fallbacks` body field, which
/// asks the server to retry a refused request on another model. The API rejects
/// the field without the beta (`fallbacks: Extra inputs are not permitted`), so
/// leaving the beta out failed every request that asked for a fallback, while
/// the beta alone falls back to nothing. Fallback stays the calling client's
/// choice, made with that field.
///
/// `fallback-credit-*` stays out: that beta authorizes spending API credits once
/// the subscription quota runs out, and nothing in the body asks for it, so
/// sending it would make that choice for the client. Add it here explicitly if
/// you want it.
///
/// The CLI picks several of these per model; `context-1m-2025-08-07` matters
/// most, since without it a 1M-window model is capped at 200K.
fn default_betas() -> Vec<String> {
    [
        "claude-code-20250219",
        "oauth-2025-04-20",
        "context-1m-2025-08-07",
        "interleaved-thinking-2025-05-14",
        "context-management-2025-06-27",
        "prompt-caching-scope-2026-01-05",
        "per-turn-control-2026-07-01",
        "mid-conversation-tool-changes-2026-07-01",
        "inline-tools-2026-09-15",
        "advisor-tool-2026-03-01",
        "thinking-token-count-2026-05-13",
        "advanced-tool-use-2025-11-20",
        "mid-conversation-system-clear-at-2026-08-21",
        "effort-2025-11-24",
        "thinking-binding-controls-2026-08-01",
        "thinking-display-updates-2026-08-18",
        "server-side-fallback-2026-07-01",
        "extended-cache-ttl-2025-04-11",
        "cache-diagnosis-2026-04-07",
        "message-threads-2026-08-12",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

impl Default for ClaudeOAuthConfig {
    fn default() -> Self {
        Self {
            prefix: default_claude_prefix(),
            serve_unprefixed: true,
            cli_version: default_cli_version(),
            entrypoint: default_entrypoint(),
            agent_sdk_version: default_agent_sdk_version(),
            betas: default_betas(),
            model_map: HashMap::new(),
            write_back: true,
            oauth_token: None,
            inject: HashMap::new(),
        }
    }
}

/// One OpenAI-compatible upstream the aggregator can route to. The `[[openai]]`
/// entry's `name` is the provider prefix (`<name>/<upstream-model>`); the part
/// after the first `/` is forwarded verbatim as the upstream `model`.
#[derive(Debug, Deserialize, Default, Clone)]
pub struct OpenAIProvider {
    /// Provider prefix, e.g. `opengateway` in `opengateway/minimax/minimax-m3`.
    pub name: String,
    /// Upstream base URL, e.g. `https://opengateway.example/v1`. The request is
    /// POSTed to `{base_url}/chat/completions`.
    pub base_url: String,
    /// Bearer token sent upstream. When absent, the client's incoming
    /// `Authorization` header (if any) is forwarded instead.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Extra headers added to the upstream request.
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct Settings {
    /// Credential directories, in read order. Defaults to
    /// `["~/.config/claude-proxy/auths", "~/.cli-proxy-api"]`.
    #[serde(default)]
    pub auth_dirs: Option<Vec<PathBuf>>,
    /// Custom model catalog (`models.json` on disk) used for the `/v1beta/models`
    /// listing when a provider has no live-fetched models.
    #[serde(default)]
    pub models_file: Option<PathBuf>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct MapLocalRule {
    pub url: String,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub file: Option<PathBuf>,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

pub fn default_config_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".config/claude-proxy/config.toml"))
}

pub fn load_config(path_override: Option<PathBuf>) -> ProxyConfig {
    // `eprintln!`, not `error!`: `restart` loads config with no tracing up.
    try_load_config(path_override).unwrap_or_else(|e| {
        eprintln!("claude-proxy: {e}");
        std::process::exit(1);
    })
}

/// [`load_config`] for a caller that has to outlive a config that won't load.
pub fn try_load_config(path_override: Option<PathBuf>) -> Result<ProxyConfig, String> {
    // An explicit `--config` has to exist; the two default locations are optional.
    let required = path_override.is_some();
    let candidates: Vec<PathBuf> = match path_override {
        Some(p) => vec![p],
        None => [Some(PathBuf::from("config.toml")), default_config_path()]
            .into_iter()
            .flatten()
            .collect(),
    };

    for path in candidates {
        match read_config_file(&path, required) {
            Ok(None) => continue,
            Err(e) => return Err(e),
            Ok(Some(mut config)) => {
                config.ca_cert_path = config.ca_cert_path.map(expand_tilde);
                config.ca_key_path = config.ca_key_path.map(expand_tilde);

                match (&config.ca_cert_path, &config.ca_key_path) {
                    (Some(_), None) | (None, Some(_)) => {
                        return Err("ca_cert_path and ca_key_path must be set together".into());
                    }
                    _ => {}
                }

                for rule in &mut config.map_local {
                    if let Some(p) = rule.file.take() {
                        rule.file = Some(expand_tilde(p));
                    }
                }
                validate_map_local(&config.map_local);
                validate_no_mitm_websockets(&config.no_mitm_websockets);
                validate_openai(&config.openai);
                validate_compress(&config.compress);
                validate_anthropic_model_map(&config.anthropic_model_map);
                if let Some(claude) = &mut config.claude_oauth {
                    validate_claude_oauth(claude);
                }
                config
                    .aicode
                    .as_mut()
                    .map_or(Ok(()), validate_aicode)
                    .and_then(|()| validate_antigravity(&mut config.antigravity))
                    .and_then(|()| validate_gemini_cli(&mut config.gemini_cli))
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                // Collected first: `validate_cline` takes `&mut config.cline`,
                // which rules out borrowing `config.openai` alongside it.
                let openai_names: Vec<String> =
                    config.openai.iter().map(|p| p.name.clone()).collect();
                config.cline.settings_path = config.cline.settings_path.take().map(expand_tilde);
                validate_cline(&mut config.cline, &openai_names);

                config.settings.auth_dirs = config
                    .settings
                    .auth_dirs
                    .map(|dirs| dirs.into_iter().map(expand_tilde).collect());
                config.settings.models_file = config.settings.models_file.map(expand_tilde);

                return Ok(config);
            }
        }
    }

    Ok(ProxyConfig::default())
}

/// Read and parse one config candidate. `Ok(None)` means it isn't there, so the
/// next candidate gets a turn, unless `required` (an explicit `--config`). Any
/// other failure is an `Err`: a file that exists was written to be used, and
/// skipping it ran the proxy on the next candidate or the defaults with nothing
/// on screen to say so.
fn read_config_file(path: &Path, required: bool) -> Result<Option<ProxyConfig>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required => return Ok(None),
        Err(e) => return Err(format!("cannot read config {}: {e}", path.display())),
    };
    toml::from_str(&text)
        .map(Some)
        .map_err(|e| format!("invalid config {}:\n{e}", path.display()))
}

/// Whether some `wss://` URL could match `pattern`, going by its text up to the
/// first wildcard.
fn can_match_wss(pattern: &str) -> bool {
    let literal = pattern.split(['*', '?']).next().unwrap_or_default();
    literal.starts_with("wss://") || "wss://".starts_with(literal)
}

/// Warn on a `no_mitm_websockets` pattern that can't match. Map Local takes the
/// same URLs as `https://`, so that's the likely slip.
fn validate_no_mitm_websockets(patterns: &[String]) {
    for pattern in patterns {
        if !can_match_wss(pattern) {
            warn!(
                "no_mitm_websockets pattern '{}' isn't a `wss://` URL, so it matches nothing",
                pattern
            );
        }
    }
}

fn validate_map_local(rules: &[MapLocalRule]) {
    const VALID_METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
    for rule in rules {
        if rule.url.trim().is_empty() {
            warn!("Map Local rule has empty url; it will never match");
            continue;
        }
        if let Some(m) = &rule.method {
            let upper = m.trim().to_ascii_uppercase();
            if !VALID_METHODS.contains(&upper.as_str()) {
                warn!(
                    "Map Local rule for {} has unrecognized method '{}'; it will only match this exact verb",
                    rule.url, m
                );
            }
        }
        if rule.body.is_some() && rule.file.is_some() {
            warn!(
                "Map Local rule for {} sets both `body` and `file`; `body` wins, `file` ignored",
                rule.url
            );
        }
        if rule.body.is_none() {
            if let Some(p) = &rule.file {
                if !p.exists() {
                    warn!(
                        "Map Local rule for {} points at {} which does not exist (will return 502 until the file appears)",
                        rule.url,
                        p.display()
                    );
                }
            }
        }
    }
}

/// Resolve the effective listening port with precedence: CLI `--port` > config
/// `port` > [`crate::proxy::DEFAULT_PORT`].
pub fn resolve_port(cli_port: Option<u16>, cfg: &ProxyConfig) -> u16 {
    cli_port.or(cfg.port).unwrap_or(crate::proxy::DEFAULT_PORT)
}

/// `region` lands in the upstream *authority*
/// (`businessaicode.<region>.rep.googleapis.com`), so a value that could
/// reshape the host is dropped rather than trusted. Same check runs on the
/// discovered location — see [`crate::gemini::aicode::valid_location`].
fn validate_aicode(cfg: &mut AicodeConfig) -> Result<(), String> {
    // Trimmed, and blank is unset, like the other two account selectors.
    cfg.account_email = cfg
        .account_email
        .take()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty());
    validate_licence_overrides("[aicode]", &mut cfg.region, &mut cfg.project);
    if let Some(models) = &mut cfg.models {
        // Trimmed like `[antigravity] account_email`, so the two selectors read alike.
        models.account_email = models.account_email.trim().to_string();
        if models.account_email.is_empty() {
            warn!(
                "[aicode.models] account_email is empty; ignoring the table and listing the seat holder's catalogue"
            );
            cfg.models = None;
        } else {
            validate_licence_overrides("[aicode.models]", &mut models.region, &mut models.project);
        }
    }
    let listed = cfg.accounts.len();
    let mut seen = std::collections::HashSet::new();
    let mut kept = Vec::with_capacity(listed);
    for mut slot in cfg.accounts.drain(..) {
        slot.email = slot.email.trim().to_string();
        if slot.email.is_empty() {
            warn!("[[aicode.accounts]] entry has empty `email`; ignoring it");
            continue;
        }
        slot.project = trim_non_empty(slot.project.take());
        slot.region = trim_non_empty(slot.region.take());
        slot.user_tier = trim_non_empty(slot.user_tier.take());
        if let Some(p) = slot.project.as_deref() {
            if !crate::gemini::aicode::valid_project(p) {
                warn!(
                    "[[aicode.accounts]] entry for '{}' has invalid project {:?}; dropping the slot",
                    slot.email, p
                );
                continue;
            }
        }
        if let Some(r) = slot.region.as_deref() {
            if !crate::gemini::aicode::valid_location(r) {
                warn!(
                    "[[aicode.accounts]] entry for '{}' has invalid region {:?}; ignoring it and falling back to discovery",
                    slot.email, r
                );
                slot.region = None;
            }
        }
        let key = (
            slot.email.to_ascii_lowercase(),
            slot.project.as_deref().map(str::to_ascii_lowercase),
        );
        if !seen.insert(key) {
            warn!(
                "[[aicode.accounts]] duplicate slot ({}, {:?}); keeping the first entry",
                slot.email, slot.project
            );
            continue;
        }
        kept.push(slot);
    }
    cfg.accounts = kept;
    refuse_emptied_pool("[[aicode.accounts]]", listed, cfg.accounts.len())
}

/// A list the user wrote that nothing survived from. Left empty it would read as
/// no list at all, and requests would go to a credential they never named.
fn refuse_emptied_pool(table: &str, listed: usize, kept: usize) -> Result<(), String> {
    if listed > 0 && kept == 0 {
        return Err(format!(
            "{table} has no usable entry: each needs a non-empty `email`, \
             and a `project`, if set, must be a valid project id"
        ));
    }
    Ok(())
}

fn trim_non_empty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn validate_account_slots(table: &str, accounts: &mut Vec<AccountSlot>) -> Result<(), String> {
    let listed = accounts.len();
    let mut seen = std::collections::HashSet::new();
    let mut kept = Vec::with_capacity(listed);
    for mut slot in accounts.drain(..) {
        slot.email = slot.email.trim().to_string();
        if slot.email.is_empty() {
            warn!("{table} entry has empty `email`; ignoring it");
            continue;
        }
        slot.project = trim_non_empty(slot.project.take());
        if let Some(p) = slot.project.as_deref() {
            if !crate::gemini::aicode::valid_project(p) {
                warn!(
                    "{table} entry for '{}' has invalid project {:?}; dropping the slot",
                    slot.email, p
                );
                continue;
            }
        }
        let key = (
            slot.email.to_ascii_lowercase(),
            slot.project.as_deref().map(str::to_ascii_lowercase),
        );
        if !seen.insert(key) {
            warn!(
                "{table} duplicate slot ({}, {:?}); keeping the first entry",
                slot.email, slot.project
            );
            continue;
        }
        kept.push(slot);
    }
    *accounts = kept;
    refuse_emptied_pool(table, listed, accounts.len())
}

fn validate_gemini_cli(cfg: &mut GeminiCliConfig) -> Result<(), String> {
    validate_account_slots("[[gemini_cli.accounts]]", &mut cfg.accounts)
}

/// Blank counts as unset, like a blank `oauth_token`.
fn validate_antigravity(cfg: &mut AntigravityConfig) -> Result<(), String> {
    cfg.account_email = cfg
        .account_email
        .take()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty());
    validate_account_slots("[[antigravity.accounts]]", &mut cfg.accounts)
}

fn validate_licence_overrides(table: &str, region: &mut Option<String>, project: &mut Option<String>) {
    if let Some(r) = region.as_deref() {
        // Trimmed like `project` below: both are trimmed again where they are read.
        if !crate::gemini::aicode::valid_location(r.trim()) {
            warn!(
                "{table} region {:?} is not hostname-safe; ignoring it and falling back to discovery",
                r
            );
            *region = None;
        }
    }
    if let Some(p) = project.as_deref() {
        // Not just an emptiness check: `project` lands in two URL path segments
        // and in the `x-goog-user-project` header value, so it gets the same
        // treatment as `region` — see `aicode::valid_project`.
        if !crate::gemini::aicode::valid_project(p.trim()) {
            warn!(
                "{table} project {:?} is not a valid project id; ignoring it and falling back to discovery",
                p
            );
            *project = None;
        }
    }
}

fn validate_openai(providers: &[OpenAIProvider]) {
    let mut seen = std::collections::HashSet::new();
    for p in providers {
        if p.name.is_empty() {
            warn!("[[openai]] entry has empty `name`; it can never be selected by a model prefix");
        } else if !seen.insert(p.name.as_str()) {
            warn!(
                "[[openai]] duplicate provider name '{}'; only the first entry will be reachable",
                p.name
            );
        }
        if p.base_url.is_empty() {
            warn!(
                "[[openai]] entry '{}' has empty `base_url`; requests to it will fail",
                p.name
            );
        }
    }
}

fn validate_anthropic_model_map(map: &HashMap<String, String>) {
    use crate::gemini::models;

    for (from, to) in map {
        if from.trim().is_empty() {
            warn!("[anthropic_model_map] has an empty key; it will never match");
            continue;
        }
        match models::split_model(to) {
            None => {
                warn!(
                    "[anthropic_model_map] '{}' maps to '{}', which isn't routable (no recognized \
                     provider prefix); requests for '{}' will 404 (origin) or fall through to the \
                     real Anthropic API untouched (MITM), since this entry can never resolve",
                    from, to, from
                );
            }
            Some((provider, bare_model)) if provider == models::VERTEX => {
                if models::parse_vertex_model(bare_model).is_none() {
                    warn!(
                        "[anthropic_model_map] '{}' maps to '{}', which needs the form \
                         `vertex/<project>/<region>/<model>`; requests for '{}' will fail once forwarded",
                        from, to, from
                    );
                }
            }
            Some(_) => {}
        }
    }
}

/// Warn on `[cline]` settings that would silently misbehave: a prefix that can
/// never match, or one another surface claims first.
fn validate_cline(cfg: &mut ClineConfig, openai_names: &[String]) {
    // Normalize before every later comparison: routing matches on
    // `format!("{prefix}/")`, so stray whitespace would make it unmatchable.
    if cfg.prefix.trim().len() != cfg.prefix.len() {
        cfg.prefix = cfg.prefix.trim().to_string();
    }
    if cfg.prefix.is_empty() {
        warn!("[cline] `prefix` is empty; falling back to the default `cline`");
        cfg.prefix = default_cline_prefix();
    }
    // `cline::routes` strips the literal `<prefix>/`, so a multi-segment prefix
    // *does* match — but the surfaces checked before it read a model's first
    // `/`-segment as the provider, and Cline's own model names already carry
    // one (`anthropic/claude-haiku-4.5`). A second layer of `/` is a foot-gun.
    if cfg.prefix.contains('/') {
        warn!(
            "[cline] `prefix` '{}' contains a `/`; keep it to a single segment — other surfaces \
             read the first `/`-segment as the provider name",
            cfg.prefix
        );
    }
    if crate::gemini::models::split_model(&format!("{}/x", cfg.prefix)).is_some() {
        warn!(
            "[cline] `prefix` '{}' collides with a built-in Gemini provider name; the Gemini \
             surface is checked first, so this surface will never be reached",
            cfg.prefix
        );
    }
    if openai_names.iter().any(|n| n == &cfg.prefix) {
        warn!(
            "[cline] `prefix` '{}' is also an `[[openai]]` provider name; the Cline surface is \
             checked first, so that aggregator entry will never be reached",
            cfg.prefix
        );
    }
    if cfg.base_url.trim().is_empty() {
        warn!("[cline] `base_url` is empty; falling back to the default {}", default_cline_base_url());
        cfg.base_url = default_cline_base_url();
    }
    // Every request to `base_url` carries a bearer, and every refresh POST carries
    // the refresh token itself. Cleartext is fine to a local dev server; to
    // anything routable it's a credential on the wire, so it gets the default.
    if !cline_base_url_is_safe(&cfg.base_url) {
        warn!(
            "[cline] `base_url` '{}' is not https and not loopback; credentials would travel in \
             cleartext. Falling back to the default {}",
            cfg.base_url,
            default_cline_base_url()
        );
        cfg.base_url = default_cline_base_url();
    }
    if !cfg.write_back {
        warn!(
            "[cline] write_back = false: refreshed tokens stay in memory. Cline rotates the \
             refresh token, so the stored copy may eventually stop working and the `cline` CLI \
             will ask you to sign in again"
        );
    }
}

/// `https://` anywhere, or `http://` to a loopback host only.
fn cline_base_url_is_safe(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    match url.scheme() {
        "https" => true,
        "http" => url.host_str().is_some_and(|h| {
            h == "localhost"
                || h
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }),
        _ => false,
    }
}

/// Warn on `[claude_oauth]` settings that would silently misbehave, and re-add
/// `oauth-2025-04-20` if it was configured away — without it the OAuth
/// credential is rejected outright, so a missing entry is always a mistake.
fn validate_claude_oauth(cfg: &mut ClaudeOAuthConfig) {
    // Normalize before every later comparison: routing and `resolve_model` both
    // match on `format!("{prefix}/")`, so stray whitespace the checks below already
    // look past would otherwise make the prefix unmatchable.
    if cfg.prefix.trim().len() != cfg.prefix.len() {
        cfg.prefix = cfg.prefix.trim().to_string();
    }
    if cfg.prefix.is_empty() {
        warn!("[claude_oauth] `prefix` is empty; falling back to the default `claude-oauth`");
        cfg.prefix = default_claude_prefix();
    }
    if cfg.prefix.contains('/') {
        warn!(
            "[claude_oauth] `prefix` '{}' contains a `/`; routing splits the model on the first \
             `/`, so this prefix can never match",
            cfg.prefix
        );
    }
    if crate::gemini::models::split_model(&format!("{}/x", cfg.prefix)).is_some() {
        warn!(
            "[claude_oauth] `prefix` '{}' collides with a built-in Gemini provider name; \
             the Gemini surface is checked first, so this surface will never be reached",
            cfg.prefix
        );
    }
    if !cfg.betas.iter().any(|b| b == MANDATORY_BETA) {
        warn!(
            "[claude_oauth] `betas` is missing `{}`, which OAuth credentials require; re-adding it",
            MANDATORY_BETA
        );
        cfg.betas.insert(0, MANDATORY_BETA.to_string());
    }
    // A pasted token often carries a trailing newline, and a blank one is a
    // mistake, not a credential: send it and every request is a 401 instead of
    // falling back to the Keychain the user can see working.
    if let Some(token) = cfg.oauth_token.take() {
        let token = token.trim();
        if token.is_empty() {
            warn!("[claude_oauth] `oauth_token` is empty; using the Claude Code credential instead");
        } else {
            cfg.oauth_token = Some(token.to_string());
        }
    }
    if !cfg.write_back && cfg.oauth_token.is_none() {
        warn!(
            "[claude_oauth] write_back = false: refreshed tokens stay in memory. Anthropic rotates \
             the refresh token, so the Keychain copy may eventually stop working and Claude Code \
             will ask you to log in again"
        );
    }
    // Drop, don't just warn. These are built by the surface itself, so an
    // injected copy is at best dead weight — except `stream`, which is actively
    // dangerous: `apply_inject` fills only *absent* keys, and `build_payload`
    // reads `stream` into its local before injecting. Injecting it when the
    // client didn't send it makes the upstream stream while our side buffers,
    // handing the caller raw SSE labeled `application/json`. Removing them here
    // is also what makes the message below true.
    for key in RESERVED_INJECT_KEYS {
        if cfg.inject.remove(*key).is_some() {
            warn!(
                "[claude_oauth.inject] sets `{}`, which this surface builds itself; dropping it",
                key
            );
        }
    }
}

/// Body fields `claude_oauth::build_payload` owns. `[claude_oauth.inject]` may
/// not set them — see [`validate_claude_oauth`].
const RESERVED_INJECT_KEYS: &[&str] = &["model", "messages", "system", "metadata", "stream"];

/// The beta OAuth credentials can't be used without: validation re-adds it to
/// `[claude_oauth] betas`, and `merge_betas` never lets a client's other date of
/// it take its place.
pub const MANDATORY_BETA: &str = "oauth-2025-04-20";

fn validate_compress(config: &crate::compress::CompressConfig) {
    for (name, provider) in &config.providers {
        if let Some(max) = provider.max_tool_chars {
            if max > 0 && max < 400 {
                warn!(
                    "[compress.providers.{}] max_tool_chars={} is very low; \
                     tool results will be truncated to {} chars",
                    name, max, max
                );
            }
        }
        if let Some(bias) = provider.bias {
            if !bias.is_finite() || bias <= 0.0 {
                warn!(
                    "[compress.providers.{}] bias={} is invalid; \
                     bias must be a finite positive number. \
                     Non-finite or non-positive values cause unstable sizing behavior; \
                     invalid value will only be logged but not corrected.",
                    name, bias
                );
            }
        }
    }
}

fn expand_tilde(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_match_wss_goes_by_the_text_before_a_wildcard() {
        for ok in ["wss://h/*", "*voice*", "?ss://h/*", "w*s://h/*"] {
            assert!(can_match_wss(ok), "{ok}");
        }
        for bad in ["https://h/*", "ws://h/*", "h.test/ws*"] {
            assert!(!can_match_wss(bad), "{bad}");
        }
    }

    #[test]
    fn inject_cannot_smuggle_fields_the_surface_owns() {
        let mut cfg = ClaudeOAuthConfig::default();
        for key in RESERVED_INJECT_KEYS {
            cfg.inject.insert((*key).to_string(), serde_json::json!(true));
        }
        cfg.inject
            .insert("output_config".into(), serde_json::json!({"effort": "high"}));

        validate_claude_oauth(&mut cfg);

        for key in RESERVED_INJECT_KEYS {
            // `stream` above all: left in place it reaches Anthropic while our
            // side buffers, so the caller gets SSE bytes labeled as JSON.
            assert!(!cfg.inject.contains_key(*key), "`{key}` must be dropped");
        }
        assert!(
            cfg.inject.contains_key("output_config"),
            "keys the surface doesn't own must survive"
        );
    }

    /// Same normalization contract as the Claude-OAuth prefix, for the same
    /// reason: routing matches on `format!("{prefix}/")`.
    #[test]
    fn cline_prefix_is_normalized_and_falls_back_when_blank() {
        let mut cfg = ClineConfig { prefix: "  cline  ".into(), ..Default::default() };
        validate_cline(&mut cfg, &[]);
        assert_eq!(cfg.prefix, "cline");

        cfg.prefix = "   ".into();
        validate_cline(&mut cfg, &[]);
        assert_eq!(cfg.prefix, default_cline_prefix());
    }

    /// An empty `base_url` would POST to `/api/v1/chat/completions` with no
    /// host — a confusing failure per request rather than one at load.
    #[test]
    fn cline_blank_base_url_falls_back_to_the_default() {
        let mut cfg = ClineConfig { base_url: "  ".into(), ..Default::default() };
        validate_cline(&mut cfg, &[]);
        assert_eq!(cfg.base_url, default_cline_base_url());
    }

    /// Every Cline request carries a bearer and every refresh carries the
    /// refresh token, so `http://` is only acceptable when it can't leave the box.
    #[test]
    fn cline_cleartext_base_url_is_only_allowed_on_loopback() {
        for ok in [
            "https://api.cline.bot",
            "https://core-api.staging.int.cline.bot/",
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://127.1.2.3",
            "http://[::1]:8080",
        ] {
            assert!(cline_base_url_is_safe(ok), "{ok} should be accepted");
        }
        for bad in ["http://api.cline.bot", "http://10.0.0.5", "http://cline.local", "ftp://x", "nonsense"] {
            assert!(!cline_base_url_is_safe(bad), "{bad} should be refused");
        }
        let mut cfg = ClineConfig { base_url: "http://api.cline.bot".into(), ..Default::default() };
        validate_cline(&mut cfg, &[]);
        assert_eq!(cfg.base_url, default_cline_base_url());
    }

    /// Routing matches on `format!("{prefix}/")`, so a padded prefix that passed
    /// the blank check unnormalized could never match any model name.
    #[test]
    fn padded_prefix_is_normalized_rather_than_left_unmatchable() {
        let mut cfg = ClaudeOAuthConfig::default();
        cfg.prefix = "  claude-oauth  ".into();
        validate_claude_oauth(&mut cfg);
        assert_eq!(cfg.prefix, "claude-oauth");

        // Whitespace-only still counts as blank and falls back to the default.
        cfg.prefix = "   ".into();
        validate_claude_oauth(&mut cfg);
        assert_eq!(cfg.prefix, default_claude_prefix());
    }

    /// The token becomes a header value verbatim, so a pasted trailing newline
    /// must go; a blank one is treated as unset rather than sent.
    #[test]
    fn oauth_token_is_trimmed_and_a_blank_one_is_unset() {
        let mut cfg: ClaudeOAuthConfig =
            toml::from_str("oauth_token = \"  sk-ant-oat01-abc\\n\"").unwrap();
        validate_claude_oauth(&mut cfg);
        assert_eq!(cfg.oauth_token.as_deref(), Some("sk-ant-oat01-abc"));

        cfg.oauth_token = Some("   ".into());
        validate_claude_oauth(&mut cfg);
        assert_eq!(cfg.oauth_token, None);

        assert_eq!(ClaudeOAuthConfig::default().oauth_token, None);
    }

    #[test]
    fn aicode_models_table_parses_and_is_validated_like_the_seat_overrides() {
        let mut cfg: AicodeConfig = toml::from_str(
            "project = \"seat-proj\"\n[models]\naccount_email = \" me@example.com \"\nproject = \"my/proj\"\nregion = \"us.evil\"\nuser_tier = \"gcp-ge-plus-tier\"",
        )
        .unwrap();
        validate_aicode(&mut cfg).unwrap();
        assert_eq!(cfg.project.as_deref(), Some("seat-proj"));
        let m = cfg.models.expect("a named account keeps the table");
        assert_eq!(m.account_email, "me@example.com");
        assert_eq!(m.project, None, "a path-shaped project is dropped");
        assert_eq!(m.region, None, "a host-shaped region is dropped");
        assert_eq!(m.user_tier.as_deref(), Some("gcp-ge-plus-tier"));
    }

    /// A padded region is kept like a padded project: both are trimmed where they are read.
    #[test]
    fn a_padded_region_is_kept_like_a_padded_project() {
        let mut cfg: AicodeConfig = toml::from_str("region = \" us \"\nproject = \" p \"").unwrap();
        validate_aicode(&mut cfg).unwrap();
        assert_eq!(cfg.region.as_deref().map(str::trim), Some("us"));
        assert_eq!(cfg.project.as_deref().map(str::trim), Some("p"));
    }

    #[test]
    fn seat_email_is_trimmed_and_blank_is_unset() {
        let mut cfg: AicodeConfig = toml::from_str("account_email = \" seat@example.com \"").unwrap();
        validate_aicode(&mut cfg).unwrap();
        assert_eq!(cfg.account_email.as_deref(), Some("seat@example.com"));
        let mut cfg: AicodeConfig = toml::from_str("account_email = \"  \"").unwrap();
        validate_aicode(&mut cfg).unwrap();
        assert_eq!(cfg.account_email, None);
    }

    #[test]
    fn antigravity_email_is_trimmed_and_blank_is_unset() {
        let mut cfg: AntigravityConfig = toml::from_str("account_email = \" me@example.com \"").unwrap();
        validate_antigravity(&mut cfg).unwrap();
        assert_eq!(cfg.account_email.as_deref(), Some("me@example.com"));
        let mut cfg: AntigravityConfig = toml::from_str("account_email = \"  \"").unwrap();
        validate_antigravity(&mut cfg).unwrap();
        assert_eq!(cfg.account_email, None);
    }

    #[test]
    fn aicode_models_table_without_an_account_is_rejected_or_dropped() {
        assert!(toml::from_str::<AicodeConfig>("[models]\nproject = \"p\"").is_err());
        let mut cfg: AicodeConfig = toml::from_str("[models]\naccount_email = \"  \"").unwrap();
        validate_aicode(&mut cfg).unwrap();
        assert!(cfg.models.is_none());
        assert!(AicodeConfig::default().models.is_none());
    }

    #[test]
    fn gemini_cli_and_aicode_accounts_are_trimmed_validated_and_deduped() {
        let mut cli: GeminiCliConfig = toml::from_str(
            r#"
            [[accounts]]
            email = "  "
            [[accounts]]
            email = " Alice@Example.com "
            project = " proj-a "
            [[accounts]]
            email = "alice@example.com"
            project = "Proj-A"
            [[accounts]]
            email = "alice@example.com"
            project = "bad/proj"
            [[accounts]]
            email = "bob@example.com"
            project = "  "
            "#,
        )
        .unwrap();
        validate_gemini_cli(&mut cli).unwrap();
        assert_eq!(
            cli.accounts,
            vec![
                AccountSlot {
                    email: "Alice@Example.com".into(),
                    project: Some("proj-a".into()),
                },
                AccountSlot {
                    email: "bob@example.com".into(),
                    project: None,
                },
            ]
        );

        let mut ag: AntigravityConfig = toml::from_str(
            r#"
            account_email = " fallback@example.com "
            [[accounts]]
            email = " first@example.com "
            project = " proj-1 "
            [[accounts]]
            email = "FIRST@example.com"
            project = "Proj-1"
            [[accounts]]
            email = "second@example.com"
            project = "bad/proj"
            "#,
        )
        .unwrap();
        validate_antigravity(&mut ag).unwrap();
        assert_eq!(ag.account_email.as_deref(), Some("fallback@example.com"));
        assert_eq!(
            ag.accounts,
            vec![AccountSlot {
                email: "first@example.com".into(),
                project: Some("proj-1".into()),
            }]
        );

        let mut ai: AicodeConfig = toml::from_str(
            r#"
            [[accounts]]
            email = " seat1@example.com "
            project = " prod-proj "
            region = "us.evil"
            user_tier = " gcp-ge-plus-tier "
            [[accounts]]
            email = "SEAT1@example.com"
            project = "Prod-Proj"
            [[accounts]]
            email = "seat2@example.com"
            project = "dev-proj"
            "#,
        )
        .unwrap();
        validate_aicode(&mut ai).unwrap();
        assert_eq!(
            ai.accounts,
            vec![
                AicodeAccountSlot {
                    email: "seat1@example.com".into(),
                    project: Some("prod-proj".into()),
                    region: None,
                    user_tier: Some("gcp-ge-plus-tier".into()),
                },
                AicodeAccountSlot {
                    email: "seat2@example.com".into(),
                    project: Some("dev-proj".into()),
                    region: None,
                    user_tier: None,
                },
            ]
        );
        assert_eq!(cli.max_requests_per_slot, 0);
        assert_eq!(ag.max_requests_per_slot, 0);
        assert_eq!(ai.max_requests_per_slot, 0);

        let cli_set: GeminiCliConfig = toml::from_str("max_requests_per_slot = 100").unwrap();
        let ag_set: AntigravityConfig = toml::from_str("max_requests_per_slot = 0").unwrap();
        let ai_set: AicodeConfig = toml::from_str("max_requests_per_slot = 25").unwrap();
        assert_eq!(cli_set.max_requests_per_slot, 100);
        assert_eq!(ag_set.max_requests_per_slot, 0);
        assert_eq!(ai_set.max_requests_per_slot, 25);
        assert!(toml::from_str::<GeminiCliConfig>("max_requests_per_slot = -1").is_err());
    }

    #[test]
    fn an_account_list_with_nothing_usable_is_an_error() {
        let mut cli: GeminiCliConfig =
            toml::from_str("[[accounts]]\nemail = \"a@example.com\"\nproject = \"bad/proj\"")
                .unwrap();
        assert!(validate_gemini_cli(&mut cli).is_err());
        let mut ag: AntigravityConfig = toml::from_str("[[accounts]]\nemail = \" \"").unwrap();
        assert!(validate_antigravity(&mut ag).is_err());
        let mut ai: AicodeConfig =
            toml::from_str("[[accounts]]\nemail = \"a@example.com\"\nproject = \"bad/proj\"")
                .unwrap();
        assert!(validate_aicode(&mut ai).is_err());
        // An empty list is how automatic selection is asked for.
        let mut none: GeminiCliConfig = toml::from_str("accounts = []").unwrap();
        assert!(validate_gemini_cli(&mut none).is_ok());
    }

    #[test]
    fn mandatory_oauth_beta_is_restored_when_configured_away() {
        let mut cfg = ClaudeOAuthConfig::default();
        cfg.betas.retain(|b| b != "oauth-2025-04-20");
        validate_claude_oauth(&mut cfg);
        assert!(
            cfg.betas.iter().any(|b| b == "oauth-2025-04-20"),
            "OAuth credentials are rejected without it"
        );
    }

    /// A config that exists but can't be used must stop startup. Falling through
    /// to the next candidate or to the defaults ran the proxy on settings nobody
    /// wrote, with nothing on screen to say why yours were ignored.
    #[test]
    fn unusable_config_is_an_error_not_a_silent_fallthrough() {
        let dir = std::env::temp_dir().join(format!("claude-proxy-config-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();

        // A syntax error and a type error fail the same way, naming the file.
        for (name, text) in [
            ("syntax.toml", "port = 7000\n[unclosed\n"),
            ("type.toml", "port = \"7000\"\n"),
        ] {
            let path = dir.join(name);
            fs::write(&path, text).unwrap();
            let err = read_config_file(&path, false).unwrap_err();
            assert!(err.contains(name), "the error must name the file: {err}");
        }

        let good = dir.join("good.toml");
        fs::write(&good, "port = 7000\n").unwrap();
        let cfg = read_config_file(&good, false)
            .unwrap()
            .expect("a valid file parses");
        assert_eq!(cfg.port, Some(7000));

        // Absent: the default locations are optional, an explicit `--config` is not.
        let missing = dir.join("missing.toml");
        assert!(read_config_file(&missing, false).unwrap().is_none());
        assert!(read_config_file(&missing, true)
            .unwrap_err()
            .contains("missing.toml"));

        // The whole load reports the same way, without ending the process.
        let emptied = dir.join("emptied.toml");
        fs::write(&emptied, "[[gemini_cli.accounts]]\nemail = \" \"\n").unwrap();
        assert!(try_load_config(Some(emptied))
            .unwrap_err()
            .contains("emptied.toml"));

        fs::remove_dir_all(&dir).ok();
    }
}
