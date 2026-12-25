//! Credential discovery, parsing, and refresh for the `gemini-cli` and
//! `antigravity` providers.
//!
//! Files are read from our own dir (`~/.config/claude-proxy/auths/`) and any
//! existing CLIProxyAPI dir (`~/.cli-proxy-api/`), so CLIProxyAPI users work
//! unchanged. Two on-disk shapes are supported, dispatched on the top-level
//! `type` field:
//!
//! - `type:"gemini"`     → `{token:{access_token,token_type,refresh_token,expiry},project_id,email,…}`
//! - `type:"antigravity"`→ `{access_token,refresh_token,expires_in,timestamp,expired,email,project_id,…}`
//!
//! Refresh follows the same invariant as [`crate::reauth`]: the token-exchange
//! POST uses a `no_proxy()` client so it never loops back through us.

use lazy_static::lazy_static;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, info, warn};

use super::models::{ANTIGRAVITY, GEMINI_CLI};

pub const TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";

// --- gemini (gemini-cli) OAuth client -------------------------------------
pub const GEMINI_CLIENT_ID: &str =
    "681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j.apps.googleusercontent.com";
pub const GEMINI_CLIENT_SECRET: &str = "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";
pub const GEMINI_SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
];

// --- antigravity OAuth client ---------------------------------------------
pub const ANTIGRAVITY_CLIENT_ID: &str =
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
pub const ANTIGRAVITY_CLIENT_SECRET: &str = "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";
pub const ANTIGRAVITY_SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
    "https://www.googleapis.com/auth/cclog",
    "https://www.googleapis.com/auth/experimentsandconfigs",
];

/// Refresh this many ms before the stored expiry.
const EXPIRY_BUFFER_MS: u64 = 60_000;

/// Ceiling on each request `REFRESH_CLIENT` sends. Refreshes run under
/// `REFRESH_LOCK` and lazy onboarding under `ONBOARD_LOCK`, so this is also the
/// longest a hung one stalls the requests waiting on either.
const REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

lazy_static! {
    /// Dedicated client for token refresh. `no_proxy()` so a configured
    /// `upstream_proxy` (possibly us) can't create a loop, mirroring reauth.rs.
    static ref REFRESH_CLIENT: reqwest::Client = reqwest::Client::builder()
        .no_proxy()
        .timeout(REFRESH_TIMEOUT)
        .build()
        .expect("build refresh client");

    /// Serializes credential refreshes process-wide (see [`ensure_fresh`]).
    static ref REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::new(());

    /// Serializes lazy onboarding process-wide (see [`lazy_onboard`]). Kept
    /// separate from `REFRESH_LOCK` because onboarding can poll upstream for
    /// tens of seconds (`ONBOARD_TIMEOUT_SECS` in login.rs) and must not stall
    /// unrelated token refreshes for that long.
    static ref ONBOARD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::new(());

    /// In-memory cache for Vertex tokens: Some((access_token, expires_at_ms))
    static ref VERTEX_TOKEN_CACHE: tokio::sync::Mutex<Option<(String, u64)>> = tokio::sync::Mutex::new(None);
}

/// Default credential directories, in read order: ours first, then CLIProxyAPI's.
pub fn default_auth_dirs() -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    vec![
        home.join(".config/claude-proxy/auths"),
        home.join(".cli-proxy-api"),
    ]
}

/// Our own credential dir (where `login` writes).
pub fn our_auth_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".config/claude-proxy/auths")
}

#[derive(Debug, Clone)]
pub struct Account {
    /// Resolved provider name: `gemini-cli` or `antigravity`.
    pub provider: String,
    pub email: String,
    pub project_id: String,
    pub access_token: String,
    pub refresh_token: String,
    /// Unix ms when the access token expires (0 if unknown).
    pub expires_at_ms: u64,
    pub file_path: PathBuf,
}

#[derive(Deserialize)]
struct GeminiTokenField {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expiry: Option<String>,
}

#[derive(Deserialize)]
struct GeminiCred {
    #[serde(default)]
    token: Option<GeminiTokenField>,
    #[serde(default)]
    project_id: String,
    #[serde(default)]
    email: String,
}

#[derive(Deserialize)]
struct AntigravityCred {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    timestamp: Option<u64>,
    #[serde(default)]
    email: String,
    #[serde(default)]
    project_id: String,
}

fn now_ms() -> u64 {
    // `unwrap_or_default` (→ 0) on the impossible pre-1970 clock case just makes
    // a token look expired and triggers a harmless refresh — never a panic.
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn rfc3339_to_ms(s: &str) -> Option<u64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp_millis().max(0) as u64)
}

/// Scan all `auth_dirs` for `*.json` credential files and parse the ones we
/// understand. Unreadable/unknown files are skipped with a debug log.
pub fn discover_accounts(auth_dirs: &[PathBuf]) -> Vec<Account> {
    let mut accounts = Vec::new();
    for dir in auth_dirs {
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => continue, // dir absent — fine
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            match parse_account(&path) {
                Some(acc) => accounts.push(acc),
                None => debug!("gemini creds: skipped unrecognized file {}", path.display()),
            }
        }
    }
    accounts
}

fn parse_account(path: &Path) -> Option<Account> {
    let content = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&content).ok()?;
    let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");

    match kind {
        "gemini" => {
            let c: GeminiCred = serde_json::from_value(value).ok()?;
            let token = c.token?;
            let expires_at_ms = token.expiry.as_deref().and_then(rfc3339_to_ms).unwrap_or(0);
            Some(Account {
                provider: GEMINI_CLI.to_string(),
                email: c.email,
                project_id: c.project_id,
                access_token: token.access_token,
                refresh_token: token.refresh_token,
                expires_at_ms,
                file_path: path.to_path_buf(),
            })
        }
        "antigravity" => {
            let c: AntigravityCred = serde_json::from_value(value).ok()?;
            let expires_at_ms = match (c.timestamp, c.expires_in) {
                (Some(ts), Some(exp)) => ts + exp * 1000,
                _ => 0,
            };
            Some(Account {
                provider: ANTIGRAVITY.to_string(),
                email: c.email,
                project_id: c.project_id,
                access_token: c.access_token,
                refresh_token: c.refresh_token,
                expires_at_ms,
                file_path: path.to_path_buf(),
            })
        }
        _ => None,
    }
}

#[derive(Deserialize)]
struct RefreshResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

/// True if `account`'s access token is present and not within the refresh
/// buffer of its expiry.
fn is_fresh(account: &Account) -> bool {
    !account.access_token.is_empty() && account.expires_at_ms > now_ms() + EXPIRY_BUFFER_MS
}

/// Return a valid access token for `account`, refreshing and writing back to
/// the source file if the stored one is expired (or about to be).
pub async fn ensure_fresh(account: &Account) -> anyhow::Result<String> {
    if is_fresh(account) {
        return Ok(account.access_token.clone());
    }
    if account.refresh_token.is_empty() {
        anyhow::bail!(
            "credential {} has no refresh_token and the access token is expired",
            account.file_path.display()
        );
    }

    // Serialize refreshes process-wide: concurrent requests hitting an expired
    // token must not each fire a refresh POST and race the cred-file write
    // (which could corrupt it or needlessly churn the refresh token). Refreshes
    // are rare (~once/hour/account) and brief, and fresh tokens return above
    // without ever taking this lock, so contention is negligible.
    let _guard = REFRESH_LOCK.lock().await;
    // Another task may have refreshed while we waited on the lock — re-read from
    // disk and reuse its token instead of refreshing again.
    let path = account.file_path.clone();
    if let Some(reloaded) = tokio::task::spawn_blocking(move || parse_account(&path))
        .await
        .unwrap_or(None)
    {
        if is_fresh(&reloaded) {
            return Ok(reloaded.access_token);
        }
    }

    let (client_id, client_secret) = match account.provider.as_str() {
        GEMINI_CLI => (GEMINI_CLIENT_ID, GEMINI_CLIENT_SECRET),
        ANTIGRAVITY => (ANTIGRAVITY_CLIENT_ID, ANTIGRAVITY_CLIENT_SECRET),
        other => anyhow::bail!("unknown provider {other}"),
    };

    debug!(
        "gemini creds: refreshing {} token for {}",
        account.provider, account.email
    );
    let resp = REFRESH_CLIENT
        .post(TOKEN_ENDPOINT)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", account.refresh_token.as_str()),
            ("client_id", client_id),
            ("client_secret", client_secret),
        ])
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("token refresh failed ({status}): {body}");
    }

    let refreshed: RefreshResponse = resp.json().await?;
    let expires_in = refreshed.expires_in.unwrap_or(3600);
    let new_refresh = refreshed
        .refresh_token
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| account.refresh_token.clone());

    let account_clone = account.clone();
    let access_token_clone = refreshed.access_token.clone();
    let new_refresh_clone = new_refresh.clone();
    let _ = tokio::task::spawn_blocking(move || {
        write_back_token(
            &account_clone,
            &access_token_clone,
            &new_refresh_clone,
            expires_in,
        );
    })
    .await;
    Ok(refreshed.access_token)
}

/// Read and parse a credential file as a JSON object, warning (and returning
/// `None`) on any failure. `context` tags the warning for the specific
/// write-back caller (e.g. `"write-back"`, `"project write-back"`).
fn read_credential_object(path: &Path, context: &str) -> Option<serde_json::Value> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            warn!(
                "gemini creds: cannot re-read {} for {}: {}",
                path.display(),
                context,
                e
            );
            return None;
        }
    };
    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            warn!(
                "gemini creds: cannot parse {} for {}: {}",
                path.display(),
                context,
                e
            );
            return None;
        }
    };

    if !value.is_object() {
        warn!(
            "gemini creds: credential file {} is not a JSON object",
            path.display()
        );
        return None;
    }
    Some(value)
}

/// Serialize `value` and atomically replace `path` (write to a `.tmp` sibling
/// then rename — same dir → same filesystem, so the rename is atomic and a
/// crash mid-write can't corrupt the credential). `what` tags the warning
/// (e.g. `"refreshed token"`, `"project"`).
fn write_credential_object(path: &Path, value: &serde_json::Value, what: &str) {
    let Ok(serialized) = serde_json::to_string_pretty(value) else {
        return;
    };
    let tmp_path = path.with_extension("tmp");
    if let Err(e) = std::fs::write(&tmp_path, serialized) {
        warn!(
            "gemini creds: failed to write {} to {}: {}",
            what,
            tmp_path.display(),
            e
        );
    } else if let Err(e) = std::fs::rename(&tmp_path, path) {
        warn!(
            "gemini creds: failed to rename {} to {}: {}",
            what,
            path.display(),
            e
        );
    }
}

/// Merge the refreshed token back into the credential file, preserving all
/// other fields. Best-effort: a write failure only costs an extra refresh next
/// time.
fn write_back_token(account: &Account, access_token: &str, refresh_token: &str, expires_in: u64) {
    let Some(mut value) = read_credential_object(&account.file_path, "write-back") else {
        return;
    };

    let now = now_ms();
    // Saturating arithmetic: a bogus huge `expires_in` must not overflow-panic
    // (debug) or wrap (release). `now` stays the single clock read shared with
    // the antigravity `timestamp` field below so the two remain consistent.
    let expiry_ms = now.saturating_add(expires_in.saturating_mul(1000));
    let expiry_rfc3339 = chrono::DateTime::<chrono::Utc>::from(
        UNIX_EPOCH + std::time::Duration::from_millis(expiry_ms),
    )
    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

    match account.provider.as_str() {
        GEMINI_CLI => {
            // `value` is confirmed an object above, so `value["token"] = ...`
            // can't panic on the outer level — but indexing a *second* level
            // into `token` panics if it already holds a non-object, non-null
            // value (serde_json only auto-vivifies null/missing), so that
            // case is guarded explicitly instead of indexing blind.
            if !value["token"].is_object() && !value["token"].is_null() {
                warn!(
                    "gemini creds: 'token' in {} is not an object",
                    account.file_path.display()
                );
                return;
            }
            value["token"]["access_token"] = serde_json::json!(access_token);
            value["token"]["refresh_token"] = serde_json::json!(refresh_token);
            value["token"]["expiry"] = serde_json::json!(expiry_rfc3339);
        }
        ANTIGRAVITY => {
            value["access_token"] = serde_json::json!(access_token);
            value["refresh_token"] = serde_json::json!(refresh_token);
            value["expires_in"] = serde_json::json!(expires_in);
            value["timestamp"] = serde_json::json!(now);
            value["expired"] = serde_json::json!(expiry_rfc3339);
        }
        _ => {}
    }

    // `.tmp` is ignored by the `*.json`-only discovery. Refreshes are
    // serialized by REFRESH_LOCK, so the temp path can't race a concurrent one.
    write_credential_object(&account.file_path, &value, "refreshed token");
}

/// Merge the resolved project_id back into the credential file, preserving all
/// other fields. Best-effort: a write failure only means we might try again next time.
pub fn write_back_project(account: &Account, project_id: &str) {
    let Some(mut value) = read_credential_object(&account.file_path, "project write-back") else {
        return;
    };
    value["project_id"] = serde_json::json!(project_id);
    write_credential_object(&account.file_path, &value, "project");
}

/// Lazily resolve and finalize a project ID for the given account if it's missing,
/// writing it back to the credential file and updating the in-memory account struct.
pub async fn lazy_onboard(account: &mut Account, access_token: &str) -> anyhow::Result<()> {
    if !account.project_id.is_empty() {
        return Ok(());
    }

    let _guard = ONBOARD_LOCK.lock().await;
    // Re-read from disk to see if another thread already onboarded this account
    let path = account.file_path.clone();
    if let Some(reloaded) = tokio::task::spawn_blocking(move || parse_account(&path))
        .await
        .unwrap_or(None)
    {
        if !reloaded.project_id.is_empty() {
            account.project_id = reloaded.project_id;
            return Ok(());
        }
    }

    let (user_agent, metadata, load_base, onboard_base, account_track): (
        String,
        serde_json::Value,
        &str,
        &str,
        Option<&str>,
    ) = match account.provider.as_str() {
        GEMINI_CLI => (
            super::gemini_cli_user_agent(""),
            serde_json::json!({
                "ideType": "IDE_UNSPECIFIED",
                "platform": "PLATFORM_UNSPECIFIED",
                "pluginType": "GEMINI",
            }),
            crate::login::CODE_ASSIST,
            crate::login::CODE_ASSIST,
            None,
        ),
        ANTIGRAVITY => (
            super::ANTIGRAVITY_DISCOVERY_USER_AGENT.to_string(),
            serde_json::json!({ "ideType": "ANTIGRAVITY" }),
            crate::login::CODE_ASSIST_DAILY,
            crate::login::CODE_ASSIST_DAILY,
            Some("consumer"),
        ),
        other => anyhow::bail!("unknown provider {other} for lazy onboarding"),
    };

    // Use the dedicated REFRESH_CLIENT (no_proxy) to avoid any proxy loop
    let project_id = crate::login::fetch_project_id(
        &REFRESH_CLIENT,
        access_token,
        &user_agent,
        metadata,
        None,
        load_base,
        onboard_base,
        account_track,
        false,
    )
    .await?;

    if project_id.is_empty() {
        anyhow::bail!("lazy onboarding resolved an empty project ID");
    }

    // Write back to the file under REFRESH_LOCK to prevent races with token refreshes
    {
        let _refresh_guard = REFRESH_LOCK.lock().await;
        let account_clone = account.clone();
        let project_id_clone = project_id.clone();
        tokio::task::spawn_blocking(move || {
            write_back_project(&account_clone, &project_id_clone);
        })
        .await?;
    }

    account.project_id = project_id;
    Ok(())
}

/// Failure modes of [`resolve_account`]. Callers map each variant onto their
/// own (provider-specific) error envelope; the `String` payloads are already
/// formatted, user-facing messages.
#[derive(Debug)]
pub enum AccountError {
    NoCredential,
    /// Several credentials and no way to tell which is meant, or a configured
    /// email that none of them has.
    Selection(String),
    RefreshFailed(String),
    OnboardFailed(String),
}

/// How to choose among several stored credentials for one provider.
#[derive(Debug, Clone, Copy)]
pub enum Choice<'a> {
    /// The first one found. What `gemini-cli` has always done.
    First,
    /// The one with this email, or, with none named, the only one: several
    /// are refused rather than picked by directory order, which can differ
    /// between runs and machines and would spend a different account each time.
    Email(Option<&'a str>),
}

/// `provider`'s credentials among `accounts`, one per account.
///
/// One login stored in both auth dirs (ours and CLIProxyAPI's) is one account,
/// not a choice between two: the first found is kept, which is the earlier
/// dir's. Either file spends the same account. A credential with no email can't
/// be told apart from another, so it is never folded.
pub fn distinct_accounts(provider: &str, accounts: Vec<Account>) -> Vec<Account> {
    let mut mine: Vec<Account> = Vec::new();
    for a in accounts.into_iter().filter(|a| a.provider == provider) {
        let seen = !a.email.is_empty() && mine.iter().any(|m| m.email.eq_ignore_ascii_case(&a.email));
        if !seen {
            mine.push(a);
        }
    }
    mine
}

/// The emails of `accounts` for an error that names them, `<no email>` for one without.
pub fn email_list(accounts: &[Account]) -> String {
    accounts
        .iter()
        .map(|a| if a.email.is_empty() { "<no email>" } else { a.email.as_str() })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `provider`'s credential among `accounts`, by `choice`.
fn select_account(
    provider: &str,
    accounts: Vec<Account>,
    choice: Choice<'_>,
) -> Result<Account, AccountError> {
    let mut mine = distinct_accounts(provider, accounts);
    match choice {
        Choice::First => {
            if mine.is_empty() {
                Err(AccountError::NoCredential)
            } else {
                Ok(mine.remove(0))
            }
        }
        Choice::Email(Some(want)) => mine
            .into_iter()
            .find(|a| a.email.eq_ignore_ascii_case(want))
            .ok_or_else(|| {
                AccountError::Selection(format!(
                    "No {provider} credential for `[{provider}] account_email = \"{want}\"`. \
                     Run `claude-proxy login {provider}` with that account."
                ))
            }),
        Choice::Email(None) => match mine.len() {
            0 => Err(AccountError::NoCredential),
            1 => Ok(mine.remove(0)),
            n => Err(AccountError::Selection(format!(
                "{n} {provider} credentials on disk ({}) and `[{provider}] account_email` is \
                 not set. Set it to the account to use.",
                email_list(&mine)
            ))),
        },
    }
}

#[derive(Debug, Default)]
struct CursorState {
    ticket: usize,
    count: usize,
}

/// Sticky ring cursor for ordered account/project rotation. It counts advances
/// rather than holding a slot, so each attempt has a ticket (`ticket % len` is
/// its slot): concurrent failures on one slot advance once, and a failure that
/// arrives after the ring has come back round to that slot is ignored.
///
/// When `max_requests_per_slot > 0`, [`Self::record_request`] counts handled
/// requests on the active ticket and advances once it hits the limit. Any
/// advance resets the count atomically under the same mutex.
#[derive(Debug, Default)]
pub struct SeatCursor(Mutex<CursorState>);

impl SeatCursor {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, CursorState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn ticket(&self) -> usize {
        self.lock_state().ticket
    }

    pub fn current(&self, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        self.ticket() % len
    }

    /// Move past `ticket` and reset the per-slot request count, unless the
    /// cursor has already left `ticket`.
    pub fn advance_from(&self, ticket: usize) {
        let mut state = self.lock_state();
        if state.ticket == ticket {
            state.ticket = state.ticket.wrapping_add(1);
            state.count = 0;
        }
    }

    /// Record one handled request on `ticket`. When `max_requests_per_slot > 0`
    /// and the active ticket reaches that limit, advances to the next ticket,
    /// resets the count to `0`, and returns `true`.
    pub fn record_request(&self, ticket: usize, max_requests_per_slot: usize) -> bool {
        if max_requests_per_slot == 0 {
            return false;
        }
        let mut state = self.lock_state();
        if state.ticket != ticket {
            return false;
        }
        state.count = state.count.saturating_add(1);
        if state.count >= max_requests_per_slot {
            state.ticket = state.ticket.wrapping_add(1);
            state.count = 0;
            return true;
        }
        false
    }
}

/// Pick the credential for `provider` matching `email` (case-insensitive).
/// When `project_override` is `Some(want)`, prefers a file whose stored
/// `project_id` already equals `want` (otherwise takes the first match in
/// `auth_dirs` order) and overrides `account.project_id` in memory only, never
/// touching the credential file on disk.
pub fn select_for_slot(
    provider: &str,
    accounts: Vec<Account>,
    email: &str,
    project_override: Option<&str>,
) -> Result<Account, AccountError> {
    let mut matches: Vec<Account> = accounts
        .into_iter()
        .filter(|a| a.provider == provider && a.email.eq_ignore_ascii_case(email))
        .collect();
    if matches.is_empty() {
        let login = if provider == GEMINI_CLI {
            "gemini"
        } else {
            provider
        };
        return Err(AccountError::Selection(format!(
            "No {provider} credential for `{email}`. Run `claude-proxy login {login}` with that account."
        )));
    }
    let mut account = if let Some(want) = project_override {
        matches
            .iter()
            .position(|a| a.project_id == want)
            .map(|idx| matches.swap_remove(idx))
            .unwrap_or_else(|| matches.remove(0))
    } else {
        matches.remove(0)
    };
    if let Some(want) = project_override {
        account.project_id = want.to_string();
    }
    Ok(account)
}

/// Resolve one configured `(email, project)` slot from an already-discovered
/// account snapshot, refreshing its token and optionally lazy-onboarding only
/// when `onboard_if_empty` is true and `account.project_id` is empty.
pub async fn resolve_account_from_snapshot(
    caller: &str,
    provider: &str,
    accounts: Vec<Account>,
    email: &str,
    project_override: Option<&str>,
    onboard_if_empty: bool,
) -> Result<(Account, String), AccountError> {
    let mut account = select_for_slot(provider, accounts, email, project_override)?;
    let access_token = ensure_fresh(&account).await.map_err(|e| {
        warn!(
            "{caller}: token refresh failed for {}: {}",
            account.email, e
        );
        AccountError::RefreshFailed(format!("Auth refresh failed: {e}"))
    })?;
    if onboard_if_empty && account.project_id.is_empty() {
        info!(
            "Project ID not set for provider '{}' (account {}). Attempting lazy onboarding...",
            provider, account.email
        );
        if let Err(e) = lazy_onboard(&mut account, &access_token).await {
            warn!(
                "{caller}: lazy onboarding failed for {}: {}",
                account.email, e
            );
            return Err(AccountError::OnboardFailed(format!(
                "Lazy onboarding failed: {e}"
            )));
        }
    }
    Ok((account, access_token))
}

/// Pick the account for `provider`, refresh its token, and lazily onboard a
/// missing Code Assist project id. Shared by the Gemini, Anthropic, and
/// OpenAI request handlers — each surface has its own error envelope, so this
/// only returns the resolved account + token (or an [`AccountError`] for the
/// caller to format). `caller` tags log lines (e.g. `"gemini"`, `"anthropic"`).
pub async fn resolve_account(
    caller: &str,
    provider: &str,
    auth_dirs: &[PathBuf],
    choice: Choice<'_>,
) -> Result<(Account, String), AccountError> {
    let dirs = auth_dirs.to_vec();
    let accounts = tokio::task::spawn_blocking(move || discover_accounts(&dirs))
        .await
        .unwrap_or_default();
    let mut account = select_account(provider, accounts, choice)?;

    let access_token = ensure_fresh(&account).await.map_err(|e| {
        warn!(
            "{caller}: token refresh failed for {}: {}",
            account.email, e
        );
        AccountError::RefreshFailed(format!("Auth refresh failed: {e}"))
    })?;

    if account.project_id.is_empty() {
        info!(
            "Project ID not set for provider '{}' (account {}). Attempting lazy onboarding...",
            provider, account.email
        );
        if let Err(e) = lazy_onboard(&mut account, &access_token).await {
            warn!(
                "{caller}: lazy onboarding failed for {}: {}",
                account.email, e
            );
            // Onboarding failures are network/upstream issues (Code Assist
            // unreachable, provisioning timeout, etc.), not bad credentials —
            // a missing credential is already handled above as `NoCredential`.
            return Err(AccountError::OnboardFailed(format!(
                "Lazy onboarding failed: {e}"
            )));
        }
    }

    Ok((account, access_token))
}

/// Get a fresh access token for the Vertex AI provider.
/// Reads local Google Application Default Credentials (ADC), refreshes against Google's token endpoint
/// using in-memory caching and disk-based sync (updating standard application_default_credentials_access_token.json).
pub async fn get_vertex_token() -> anyhow::Result<String> {
    let now = now_ms();

    // 1. Check in-memory cache first
    {
        let cache = VERTEX_TOKEN_CACHE.lock().await;
        if let Some((access_token, expires_at_ms)) = &*cache {
            if *expires_at_ms > now.saturating_add(EXPIRY_BUFFER_MS) {
                return Ok(access_token.clone());
            }
        }
    }

    // 2. Lock refresh process-wide (reuses REFRESH_LOCK to avoid concurrent file system and OAuth races)
    let _guard = REFRESH_LOCK.lock().await;

    // Double check cache in case another thread did the work while we waited on the lock
    {
        let cache = VERTEX_TOKEN_CACHE.lock().await;
        if let Some((access_token, expires_at_ms)) = &*cache {
            if *expires_at_ms > now.saturating_add(EXPIRY_BUFFER_MS) {
                return Ok(access_token.clone());
            }
        }
    }

    // 3. Load standard Google ADC file
    let adc_path = crate::reauth::get_adc_path();
    let adc_raw = match tokio::fs::read_to_string(&adc_path).await {
        Ok(s) => s,
        Err(_) => {
            anyhow::bail!(
                "No Google Application Default Credentials found at {:?}. Run `claude-proxy login vertex` first.",
                adc_path
            );
        }
    };
    let adc: serde_json::Value = serde_json::from_str(&adc_raw)?;

    let refresh_token = adc["refresh_token"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("refresh_token missing from ADC file {:?}", adc_path))?;

    let client_id = adc["client_id"]
        .as_str()
        .unwrap_or(crate::reauth::GOOGLE_CLIENT_ID);
    let client_secret = adc["client_secret"]
        .as_str()
        .unwrap_or(crate::reauth::GOOGLE_CLIENT_SECRET);

    debug!("gemini creds: refreshing vertex token");
    let resp = REFRESH_CLIENT
        .post(TOKEN_ENDPOINT)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id),
            ("client_secret", client_secret),
        ])
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("Google OAuth refresh returned status {status}: {body}");
    }

    let token_json: serde_json::Value = resp.json().await?;
    let access_token = token_json["access_token"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("access_token missing in Google OAuth response"))?
        .to_string();
    let expires_in = token_json["expires_in"].as_u64().unwrap_or(3600);

    let expires_on_ms = now.saturating_add(expires_in.saturating_mul(1000));

    // 4. Update in-memory cache
    {
        let mut cache = VERTEX_TOKEN_CACHE.lock().await;
        *cache = Some((access_token.clone(), expires_on_ms));
    }

    // 5. Update disk-based CLI-compatible token cache so that `claude` CLI and our other interceptors
    // can reuse this fresh token without re-hitting Google.
    // Construct the request body string that matches what our interceptors would key on:
    let request_body = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}&client_secret={}",
        crate::oauth_util::percent_encode(refresh_token),
        crate::oauth_util::percent_encode(client_id),
        crate::oauth_util::percent_encode(client_secret)
    );
    let _ = crate::interceptors::save_token_cache(&request_body, &token_json).await;

    Ok(access_token)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(provider: &str, email: &str) -> Account {
        Account {
            provider: provider.to_string(),
            email: email.to_string(),
            project_id: String::new(),
            access_token: String::new(),
            refresh_token: String::new(),
            expires_at_ms: 0,
            file_path: PathBuf::new(),
        }
    }

    fn two_antigravity() -> Vec<Account> {
        vec![
            acct(GEMINI_CLI, "gem@example.com"),
            acct(ANTIGRAVITY, "a@example.com"),
            acct(ANTIGRAVITY, "B@example.com"),
        ]
    }

    #[test]
    fn a_named_email_picks_that_account_whatever_the_order() {
        let hit = select_account(ANTIGRAVITY, two_antigravity(), Choice::Email(Some("b@example.com")))
            .unwrap();
        assert_eq!(hit.email, "B@example.com");
        let mut reversed = two_antigravity();
        reversed.reverse();
        let hit = select_account(ANTIGRAVITY, reversed, Choice::Email(Some("a@example.com"))).unwrap();
        assert_eq!(hit.email, "a@example.com");
    }

    /// Another provider's account, or another email, must never stand in.
    #[test]
    fn a_named_email_nobody_has_is_refused_not_substituted() {
        let err = select_account(ANTIGRAVITY, two_antigravity(), Choice::Email(Some("gem@example.com")))
            .unwrap_err();
        assert!(matches!(&err, AccountError::Selection(m) if m.contains("gem@example.com")), "{err:?}");
    }

    #[test]
    fn several_with_no_email_are_refused_and_one_is_taken() {
        let err = select_account(ANTIGRAVITY, two_antigravity(), Choice::Email(None)).unwrap_err();
        assert!(
            matches!(&err, AccountError::Selection(m) if m.contains("a@example.com") && m.contains("B@example.com")),
            "{err:?}"
        );
        let hit = select_account(ANTIGRAVITY, vec![acct(ANTIGRAVITY, "a@example.com")], Choice::Email(None)).unwrap();
        assert_eq!(hit.email, "a@example.com");
        assert!(matches!(
            select_account(ANTIGRAVITY, vec![acct(GEMINI_CLI, "g@example.com")], Choice::Email(None)),
            Err(AccountError::NoCredential)
        ));
    }

    /// The same login in both auth dirs is one account, so it needs no `account_email`, and the earlier dir's file is the one used.
    #[test]
    fn one_login_in_both_dirs_is_one_account() {
        let mut ours = acct(ANTIGRAVITY, "me@example.com");
        ours.file_path = PathBuf::from("auths/antigravity-me@example.com.json");
        let mut theirs = acct(ANTIGRAVITY, "Me@Example.com");
        theirs.file_path = PathBuf::from("cli-proxy-api/antigravity-me@example.com.json");
        let hit = select_account(ANTIGRAVITY, vec![ours, theirs], Choice::Email(None)).unwrap();
        assert_eq!(hit.file_path, PathBuf::from("auths/antigravity-me@example.com.json"));

        // Two with no email may be two accounts, so they stay a refused choice.
        let err = select_account(ANTIGRAVITY, vec![acct(ANTIGRAVITY, ""), acct(ANTIGRAVITY, "")], Choice::Email(None))
            .unwrap_err();
        assert!(matches!(&err, AccountError::Selection(m) if m.contains("(<no email>, <no email>)")), "{err:?}");
    }

    /// `gemini-cli` keeps its historical first-found behaviour.
    #[test]
    fn first_still_takes_the_first_of_several() {
        let accounts = vec![acct(GEMINI_CLI, "one@example.com"), acct(GEMINI_CLI, "two@example.com")];
        assert_eq!(select_account(GEMINI_CLI, accounts, Choice::First).unwrap().email, "one@example.com");
    }

    #[test]
    fn slot_selection_prefers_matching_project_and_overrides_in_memory() {
        let mut a = acct(GEMINI_CLI, "One@Example.com");
        a.project_id = "proj-a".into();
        a.file_path = PathBuf::from("gemini-one-a.json");
        let mut b = acct(GEMINI_CLI, "one@example.com");
        b.project_id = "proj-b".into();
        b.file_path = PathBuf::from("gemini-one-b.json");

        let hit = select_for_slot(GEMINI_CLI, vec![a.clone(), b.clone()], "one@example.com", Some("proj-b")).unwrap();
        assert_eq!(hit.file_path, PathBuf::from("gemini-one-b.json"));
        assert_eq!(hit.project_id, "proj-b");

        let overridden = select_for_slot(GEMINI_CLI, vec![a], "one@example.com", Some("proj-dev")).unwrap();
        assert_eq!(overridden.project_id, "proj-dev");
        assert_eq!(overridden.file_path, PathBuf::from("gemini-one-a.json"));

        let err = select_for_slot(GEMINI_CLI, vec![b], "nobody@example.com", None).unwrap_err();
        assert!(matches!(&err, AccountError::Selection(m) if m.contains("login gemini")), "{err:?}");
    }

    #[test]
    fn seat_cursor_advances_once_per_failed_slot_and_wraps() {
        let cursor = SeatCursor::default();
        assert_eq!(cursor.current(3), 0);
        cursor.advance_from(0);
        // Second concurrent 429 on slot 0 must not skip slot 1.
        cursor.advance_from(0);
        assert_eq!(cursor.current(3), 1);
        cursor.advance_from(1);
        assert_eq!(cursor.current(3), 2);
        cursor.advance_from(2);
        assert_eq!(cursor.current(3), 0);
        // Back on slot 0, a late failure from the first time round changes nothing.
        cursor.advance_from(0);
        assert_eq!(cursor.current(3), 0);
    }

    #[test]
    fn seat_cursor_rotates_after_max_requests_and_resets_on_advance() {
        let cursor = SeatCursor::default();
        // 0 disables cap-based rotation.
        assert!(!cursor.record_request(0, 0));
        assert_eq!(cursor.ticket(), 0);

        // Rotate after 2 handled requests on ticket 0.
        assert!(!cursor.record_request(0, 2));
        assert_eq!(cursor.ticket(), 0);
        // Late request from an old ticket cannot bump ticket 1 once rotated.
        assert!(cursor.record_request(0, 2));
        assert_eq!(cursor.ticket(), 1);
        assert!(!cursor.record_request(0, 2));
        assert_eq!(cursor.ticket(), 1);

        // Failure advance resets the in-progress count for the next ticket.
        assert!(!cursor.record_request(1, 2));
        cursor.advance_from(1);
        assert_eq!(cursor.ticket(), 2);
        assert!(!cursor.record_request(2, 2));
        assert_eq!(cursor.ticket(), 2);
        assert!(cursor.record_request(2, 2));
        assert_eq!(cursor.ticket(), 3);
        // Late request from ticket 2 after ticket 3 is active is ignored.
        assert!(!cursor.record_request(2, 2));
        assert_eq!(cursor.ticket(), 3);

        // Cap of 1 rotates after every single handled request.
        assert!(cursor.record_request(3, 1));
        assert_eq!(cursor.ticket(), 4);
    }
}
