//! Antigravity coding plan on a Gemini Enterprise licence, served over the
//! `businessaicode` API as the `aicode/<experience>` provider.
//!
//! A different upstream from the `antigravity` provider next door, despite the
//! shared client identity: `businessaicode.googleapis.com` (or
//! `businessaicode.<location>.rep.googleapis.com`), a
//! `/v1beta/projects/<p>/locations/<l>:streamGenerateContent` path, and a
//! **flat, field-allowlisted** native-Gemini body with no `model` field at all —
//! the model is `aicode.experience`.
//!
//! Three identities have to line up, and only the first comes from a credential:
//!
//! 1. **account** — which Google identity holds the seat. We borrow a stored
//!    `gemini-cli` credential (this provider has no login of its own), selected
//!    by `[aicode] account_email`. Nothing else can supply it: the licence is
//!    invisible from the credential file, and a credential's `project_id` is a
//!    Code Assist project that need not equal the licence project.
//! 2. **licence project + location + tier** — discovered together from
//!    `:fetchLicenses` ([`fetch_licences`]), with `[aicode]` overriding any
//!    field. They travel as a set because the location is a property of the
//!    project: it lands in the *hostname*, and a regional licence sent to the
//!    global host is a 403, not a redirect.
//! 3. **experience** — the part after `aicode/`.
//!
//! Load-bearing protocol details, each taken from a captured request:
//!
//! * The body is an allowlist, not a passthrough — unknown names are a 400,
//!   notably `project`, which both sibling translators inject. See
//!   [`super::translate::gemini_to_aicode`].
//! * `entitlement.userTier` is mandatory on the wire. Optional in config only
//!   because it is discoverable; if discovery fails and config is silent, this
//!   module errors rather than sending the request without it.
//! * `x-goog-user-project` is required **for us** even though the real client
//!   sends none: we authenticate with gemini-cli's *public* OAuth client, so
//!   without it Google bills the call to that client's own project and answers
//!   403 `SERVICE_DISABLED` — which reads like the API being switched off.
//! * Ordinary Google OAuth only. The real client's workforce/STS sign-in yields
//!   a refresh token that inherits the pool's session lifetime and dies within
//!   hours, so `login gemini`'s credential is the one to borrow.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::write::GzEncoder;
use flate2::Compression;
use lazy_static::lazy_static;
use serde::Deserialize;
use tracing::{debug, info, warn};

use super::creds::{self, Account};
use super::models::{ANTIGRAVITY, GEMINI_CLI};
use super::provider::ANTIGRAVITY_DISCOVERY_USER_AGENT;
use super::translate::AicodeIds;
use crate::config::AicodeConfig;

/// Client we impersonate. Sent verbatim on every `businessaicode` call (except
/// `:fetchLicenses`, which omits `auth_method=gcp` — see
/// [`ANTIGRAVITY_DISCOVERY_USER_AGENT`]); `auth_method=gcp` is part of the
/// identity, not decoration. Matches antigravity CLI 1.6.4 (`cl=1051926885`).
pub const USER_AGENT: &str =
    "antigravity/cli/1.6.4 (aidev_client; os_type=darwin; arch=arm64; cl=1051926885; auth_method=gcp; datacollection_opt_in=false; telemetry_force_disabled=true)";

/// Minimum JSON payload size before gzip-compressing request bodies, matching
/// `:fetchConfig`'s `gzip-request-min-bytes = 1024`.
pub(crate) const GZIP_MIN_BYTES: usize = 1024;

/// Bound on the best-effort `:fetchConfig` GET. The upstream client has no
/// timeout of its own, and the request being served waits on this one.
const FETCH_CONFIG_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(if cfg!(test) { 1 } else { 5 });

/// Per-experience metadata extracted from `:fetchConfig`.
#[derive(Debug, Clone, Default)]
pub struct ExperienceMeta {
    /// Lowercased `surfaceConfig.clientModelEnumName` (e.g. `model_placeholder_m564`).
    pub model_enum: Option<String>,
    /// Uppercase `model.supportedThinkingLevels` (e.g. `["LOW", "MEDIUM", "HIGH", "XHIGH"]`).
    pub supported_thinking_levels: Vec<String>,
}

type ExperienceConfigMap = HashMap<String, ExperienceMeta>;
type ConfigCacheKey = (String, String, String, String);

/// Where `:fetchLicenses` lives — always the global host, whatever the licence's
/// own location turns out to be.
const GLOBAL_BASE: &str = "https://businessaicode.googleapis.com/v1beta";

const DEFAULT_LOCATION: &str = "global";

lazy_static! {
    /// Discovered licences, keyed by account email and the configured project
    /// that selected them. The project is in the key because `[aicode]` and
    /// `[aicode.models]` can name the same account with different projects,
    /// and each must get its own licence's location and tier. Per-process
    /// only — one GET per account and project per proxy start. Deliberately
    /// not persisted: writing it to disk would reopen the "which file owns
    /// this" question that keeps this provider's state out of the shared
    /// credential file.
    static ref LICENCE_CACHE: tokio::sync::Mutex<HashMap<(String, Option<String>), Licence>> =
        tokio::sync::Mutex::new(HashMap::new());

    /// Serializes discovery so concurrent first requests don't each fetch.
    /// One lock per table (`Table::discovery_lock`), not one for both: a
    /// failed lookup isn't cached, so a listing account that holds no licence
    /// looks up again on every listing, and with one lock generation's first
    /// request would wait behind each attempt. Within a table there is one
    /// lookup to contend. When both tables name the same account and project,
    /// they can each fetch once, and both store the same licence.
    static ref SEAT_DISCOVERY: tokio::sync::Mutex<()> = tokio::sync::Mutex::new(());
    static ref LISTING_DISCOVERY: tokio::sync::Mutex<()> = tokio::sync::Mutex::new(());

    /// Cached `:fetchConfig` metadata keyed by `(email_lower, project, location, tier)`.
    /// Permanent refusals (`403`/`404`) cache an empty map so we don't retry a
    /// rejected GET on every request; `401` and transient failures are not cached.
    static ref CONFIG_CACHE: tokio::sync::Mutex<HashMap<ConfigCacheKey, ExperienceConfigMap>> =
        tokio::sync::Mutex::new(HashMap::new());
}

/// Counter for `X-Aicode-Request-Id`'s `<trajectory>-<n>`. **Process-wide, not
/// per-trajectory**: two concurrent conversations interleave (`A-0`, `B-1`,
/// `A-2`). The id needs to be unique, not monotonic within a trajectory, and a
/// per-trajectory counter would mean keeping state per conversation for no gain.
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// One Gemini Enterprise licence, as `:fetchLicenses` reports it.
#[derive(Debug, Clone, Deserialize)]
pub struct Licence {
    #[serde(rename = "projectId", default)]
    pub project: String,
    #[serde(default)]
    pub location: String,
    #[serde(rename = "userTier", default)]
    pub user_tier: String,
    #[serde(rename = "tierDisplayName", default)]
    pub tier_display_name: String,
}

#[derive(Deserialize)]
struct LicencesResponse {
    #[serde(default)]
    licenses: Vec<Licence>,
}

/// Everything one request needs, after account selection, discovery and config
/// overrides have all been applied.
#[derive(Debug, Clone)]
pub struct Target {
    pub project: String,
    pub location: String,
    pub user_tier: String,
    /// Which credential backs it — logged, never sent.
    pub email: String,
}

/// Why an `aicode` request can't proceed. Each surface formats these into its
/// own error envelope, so this carries the message and not the status.
#[derive(Debug)]
pub enum AicodeError {
    /// No `[aicode]` in config: the provider is off, not broken.
    Disabled,
    /// No usable `gemini-cli` credential, or an ambiguous choice between several.
    Credential(String),
    /// Token refresh failed.
    Refresh(String),
    /// Discovery ran but produced nothing usable, and config didn't fill the gap.
    Licence(String),
}

impl AicodeError {
    /// The HTTP status, owned here so the two surfaces can't drift apart when a
    /// variant is added. Each surface still picks its own envelope *wording* —
    /// that is the part that legitimately differs between the Gemini and
    /// Anthropic error shapes.
    pub fn http_status(&self) -> hyper::StatusCode {
        match self {
            // Not configured is "no such model", not a failure.
            AicodeError::Disabled => hyper::StatusCode::NOT_FOUND,
            AicodeError::Credential(_) => hyper::StatusCode::UNAUTHORIZED,
            AicodeError::Refresh(_) | AicodeError::Licence(_) => {
                hyper::StatusCode::BAD_GATEWAY
            }
        }
    }
}

impl std::fmt::Display for AicodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AicodeError::Disabled => write!(
                f,
                "The `aicode` provider is not configured. Add an `[aicode]` table to config.toml."
            ),
            AicodeError::Credential(m)
            | AicodeError::Refresh(m)
            | AicodeError::Licence(m) => write!(f, "{m}"),
        }
    }
}

/// A config field that is present, non-empty and trimmed — an empty string in
/// TOML means "unset", not "the empty value".
fn configured(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Regional endpoint for `location`: the multi-region deployments live on their
/// own hosts and only `global` sits on the bare one. Sending a regional
/// licence's traffic to the global host is not a redirect — it's a different
/// deployment, and it answers 403.
pub fn api_base(location: &str) -> String {
    if location == DEFAULT_LOCATION {
        GLOBAL_BASE.to_string()
    } else {
        format!("https://businessaicode.{location}.rep.googleapis.com/v1beta")
    }
}

/// `{base}/projects/{project}/locations/{location}:{action}` (+ `?alt=sse`).
/// Note that project and location each appear twice — in the authority and
/// again in the path. That duplication is the API's, which is why they are
/// resolved as one set rather than two independent knobs.
pub fn build_url(project: &str, location: &str, action: &str, stream: bool) -> String {
    let mut url = format!(
        "{}/projects/{project}/locations/{location}:{action}",
        api_base(location)
    );
    if stream {
        url.push_str("?alt=sse");
    }
    url
}

/// Non-empty and free of anything that could restructure a URL or a header
/// value: no `/`, `?`, `#`, `@`, `:`, no whitespace, no control characters.
/// Deliberately a charset rule rather than an allowlist of known values, so a
/// new region or project naming scheme doesn't need a code change.
fn safe_component(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// `location` becomes part of the API *hostname*, so it is validated before use
/// — including when it arrives from the wire via `:fetchLicenses`, which is the
/// more important call site: config is operator-typed, a wire value is not.
pub fn valid_location(location: &str) -> bool {
    safe_component(location)
}

/// `project` is validated for the same reason and against the same charset, but
/// for a different exposure: it lands in **two URL path segments** and in the
/// `x-goog-user-project` **header value**. A `/` would restructure the path
/// (`projects/a/locations/b` addresses a different resource), a `?` or `#`
/// would truncate it, and a newline in a header is a request-splitting shape —
/// `reqwest` rejects that one at build time, but as an opaque error rather than
/// a diagnosis. Real GCP project ids are `[a-z0-9-]` and project *numbers* are
/// digits, so this charset accepts every legitimate value.
pub fn valid_project(project: &str) -> bool {
    safe_component(project)
}

/// Whether a `:fetchLicenses` failure means "this billing handle is wrong, try
/// another" rather than "the service is unhappy". Only 403 qualifies: it covers
/// both shapes we have observed — `SERVICE_DISABLED` when the API is not enabled
/// on the named project, and *"Caller does not have required permission to use
/// project"* when the account has no access to it. Anything else (5xx, 429, a
/// network-level failure) is about the call, not the handle, and must surface
/// as itself.
fn wrong_billing_handle(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::FORBIDDEN
}

/// Billing handles to try for the `:fetchLicenses` metadata GET, most specific
/// first. Neither is the licence project — that is what the call discovers.
/// The credential's own `project_id` earns second place because it is a project
/// this account demonstrably has, which is all the header needs.
///
/// Both are gated through [`valid_project`]: they become an `x-goog-user-project`
/// header value, and the credential's copy is read off disk without ever passing
/// through config validation, so it is the one nobody has checked.
fn candidate_projects<'a>(cfg_project: Option<&'a str>, account_project: &'a str) -> Vec<&'a str> {
    let mut out = Vec::new();
    if let Some(p) = cfg_project.filter(|p| valid_project(p)) {
        out.push(p);
    }
    if valid_project(account_project) && Some(account_project) != cfg_project {
        out.push(account_project);
    }
    out
}

/// Flatten a `reqwest` error chain. Its own `Display` stops at "error sending
/// request for url (…)", which can't distinguish a host that failed to resolve
/// (a wrong region) from one that refused a connection — precisely the
/// distinction worth having here.
pub fn cause_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut src = e.source();
    while let Some(cause) = src {
        out.push_str(": ");
        out.push_str(&cause.to_string());
        src = cause.source();
    }
    out
}

/// Pick the `gemini-cli` credential that holds the seat.
///
/// Deliberately not [`creds::resolve_account`]: that lazy-onboards a Code
/// Assist project when `project_id` is empty, which this path never needs and
/// which **writes to the credential file** — putting a licence project into the
/// field the `gemini-cli` provider reads would break plain `gemini-cli/*`
/// requests in a way that outlives the process.
///
/// And deliberately not [`creds::Choice::First`]: that takes the first match
/// from an unsorted `read_dir` walk across both auth dirs. With one credential
/// that's correct; with two it's whichever file the filesystem happens to
/// yield, which can differ between machines and between runs. Picking wrong is
/// usually a 403, but if both accounts hold seats it silently spends the wrong
/// org's — so an ambiguous choice is refused, not guessed. One login stored in
/// both auth dirs is one account, so it is not a choice at all
/// ([`creds::distinct_accounts`]).
pub async fn resolve_account(
    cfg: &AicodeConfig,
    auth_dirs: &[PathBuf],
) -> Result<Account, AicodeError> {
    let dirs = auth_dirs.to_vec();
    let accounts = tokio::task::spawn_blocking(move || creds::discover_accounts(&dirs))
        .await
        .unwrap_or_default();
    // One login in both auth dirs is one seat holder, not an ambiguous choice.
    let mut candidates = creds::distinct_accounts(GEMINI_CLI, accounts);

    if let Some(want) = cfg.account_email.as_deref().map(str::trim) {
        if !want.is_empty() {
            return candidates
                .into_iter()
                .find(|a| a.email.eq_ignore_ascii_case(want))
                .ok_or_else(|| {
                    AicodeError::Credential(format!(
                        "No gemini credential for `[aicode] account_email = \"{want}\"`. \
                         Run `claude-proxy login gemini` with that account."
                    ))
                });
        }
    }

    match candidates.len() {
        0 => Err(AicodeError::Credential(
            "No gemini credential found. Run `claude-proxy login gemini` with the account that \
             holds the Gemini Enterprise seat."
                .to_string(),
        )),
        1 => Ok(candidates.remove(0)),
        n => Err(AicodeError::Credential(format!(
            "{n} gemini credentials on disk ({}) and `[aicode] account_email` is not set. \
             Set it to the account holding the seat — picking one arbitrarily could spend \
             the wrong organisation's licence.",
            creds::email_list(&candidates)
        ))),
    }
}

/// `GET :fetchLicenses` on the global host.
///
/// The real client sends no `x-goog-user-project`, and that is load-bearing for
/// *it*: the `serviceusage.services.use` check this endpoint is known for is
/// enforced against whatever project that header names, so sending it invites a
/// failure that omitting it avoids. But we ride gemini-cli's **public** OAuth
/// client, so a bare call is billed to that client's own project and comes back
/// 403 `SERVICE_DISABLED` — verified, not theorised.
///
/// Hence `user_projects`: candidate handles to retry with, in order. Each is
/// only a billing/enablement handle for this one metadata GET — **never** the
/// licence project, which is what the call is trying to discover. The
/// credential's own `project_id` earns its place in that list precisely because
/// it is a project this account demonstrably has, which is all the header needs.
pub async fn fetch_licences(
    client: &reqwest::Client,
    access_token: &str,
    user_projects: &[&str],
) -> anyhow::Result<Vec<Licence>> {
    let url = format!("{GLOBAL_BASE}:fetchLicenses");
    let send = |user_project: Option<&str>| {
        let mut req = client
            .get(&url)
            .bearer_auth(access_token)
            .header("User-Agent", ANTIGRAVITY_DISCOVERY_USER_AGENT)
            .header("X-Aicode-Account-Track", "business");
        if let Some(p) = user_project {
            req = req.header("x-goog-user-project", p);
        }
        req.send()
    };

    // Candidates first. With our *public* OAuth client a header-less call is
    // billed to that client's own project (`681255809395`), where the Business
    // AI Code API is not enabled and never will be — so leading with it is a
    // guaranteed wasted round-trip, not a graceful default.
    let mut refused = None;
    for project in user_projects {
        let r = send(Some(project))
            .await
            .map_err(|e| anyhow::anyhow!("fetchLicenses failed: {}", cause_chain(&e)))?;
        if r.status().is_success() {
            return Ok(r.json::<LicencesResponse>().await?.licenses);
        }
        if !wrong_billing_handle(r.status()) {
            // Not a "try a different project" answer — a 500 or a 429 is about
            // the service, not the handle. Advancing would spend an unrelated
            // project's quota on the same outage and then report the *second*
            // failure, hiding the first.
            refused = Some(r);
            break;
        }
        warn!(
            "aicode: :fetchLicenses refused billed to {} ({}); trying the next candidate",
            project,
            r.status()
        );
        refused = Some(r);
    }

    // The header-less form is what the real client sends, and it is the only
    // option when nothing supplied a candidate project. Skipped entirely when
    // candidates existed, since it cannot do better than they did.
    let resp = match refused {
        Some(r) => r,
        None => send(None)
            .await
            .map_err(|e| anyhow::anyhow!("fetchLicenses failed: {}", cause_chain(&e)))?,
    };

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!("fetchLicenses returned {status}: {body}");
    }

    let parsed: LicencesResponse = resp.json().await?;
    Ok(parsed.licenses)
}

/// Which config table a licence lookup answers to, so its errors name the keys
/// to set there: a hint pointing at `[aicode]` while fixing the listing would
/// change the licence generation spends.
#[derive(Debug, Clone, Copy)]
enum Table {
    /// `[aicode]`: the seat generation spends.
    Seat,
    /// `[aicode.models]`: the account the listing is fetched for.
    Listing,
}

impl Table {
    fn name(self) -> &'static str {
        match self {
            Table::Seat => "[aicode]",
            Table::Listing => "[aicode.models]",
        }
    }

    fn discovery_lock(self) -> &'static tokio::sync::Mutex<()> {
        match self {
            Table::Seat => &SEAT_DISCOVERY,
            Table::Listing => &LISTING_DISCOVERY,
        }
    }
}

/// Choose among the licences an account holds. One is unambiguous; several need
/// `project` to say which, because spending the wrong one is a billing
/// decision, not a routing detail.
fn select_licence(
    licences: Vec<Licence>,
    want_project: Option<&str>,
    table: Table,
) -> Result<Licence, String> {
    if let Some(want) = want_project {
        return licences
            .into_iter()
            .find(|l| l.project == want)
            .ok_or_else(|| format!("no Gemini Enterprise licence for project `{want}`"));
    }
    let mut it = licences.into_iter();
    let first = it
        .next()
        .ok_or_else(|| "account holds no Gemini Enterprise licence".to_string())?;
    let rest: Vec<Licence> = it.collect();
    if rest.is_empty() {
        return Ok(first);
    }
    let mut names: Vec<String> = vec![first.project.clone()];
    names.extend(rest.into_iter().map(|l| l.project));
    Err(format!(
        "account holds {} licences ({}); set `{} project` to pick one",
        names.len(),
        names.join(", "),
        table.name()
    ))
}

/// Expand `[aicode]` into the ordered seat configs to try. When
/// `[[aicode.accounts]]` is empty, returns the single flat `[aicode]` config
/// so existing setups behave identically.
pub fn seat_configs(cfg: &AicodeConfig) -> Vec<AicodeConfig> {
    if cfg.accounts.is_empty() {
        return vec![cfg.clone()];
    }
    cfg.accounts
        .iter()
        .map(|slot| AicodeConfig {
            account_email: Some(slot.email.clone()),
            project: slot.project.clone(),
            region: slot.region.clone(),
            user_tier: slot.user_tier.clone(),
            models: None,
            accounts: Vec::new(),
            max_requests_per_slot: 0,
        })
        .collect()
}

/// Resolve the account, its token, and the licence triple for one request.
/// Config wins over discovery on every field, so a stale or multi-licence
/// answer is always overridable; discovery is an optimisation, never the only
/// path.
pub async fn resolve(
    client: &reqwest::Client,
    cfg: &AicodeConfig,
    auth_dirs: &[PathBuf],
) -> Result<(Target, String), AicodeError> {
    let account = resolve_account(cfg, auth_dirs).await?;
    let token = fresh_token(&account).await?;
    let target = resolve_target(client, cfg, &account, Some(&token), Table::Seat).await?;
    Ok((target, token))
}

/// The seat holder's gemini-cli token, refreshed if it has expired.
async fn fresh_token(account: &Account) -> Result<String, AicodeError> {
    creds::ensure_fresh(account).await.map_err(|e| {
        warn!("aicode: token refresh failed for {}: {}", account.email, e);
        AicodeError::Refresh(format!("Auth refresh failed: {e}"))
    })
}

/// The licence triple for `account`. `token` is the caller's if it already
/// holds one; without it, `account`'s credential is refreshed only when
/// `:fetchLicenses` has to run, the one call here that sends with it. `table`
/// is where `cfg` came from, for the errors.
async fn resolve_target(
    client: &reqwest::Client,
    cfg: &AicodeConfig,
    account: &Account,
    token: Option<&str>,
    table: Table,
) -> Result<Target, AicodeError> {
    let t = table.name();
    // Config alone can fully specify the target — skip discovery entirely then,
    // which is also the escape hatch if our client can't call :fetchLicenses.
    let cfg_project = configured(&cfg.project);
    let cfg_region = configured(&cfg.region);
    let cfg_tier = configured(&cfg.user_tier);

    let licence = if cfg_project.is_some() && cfg_region.is_some() && cfg_tier.is_some() {
        None
    } else {
        let token = match token {
            Some(t) => t.to_string(),
            None => fresh_token(account).await?,
        };
        Some(discover_licence(client, cfg, account, &token, cfg_project, table).await?)
    };

    let project = cfg_project
        .map(str::to_string)
        .or_else(|| licence.as_ref().map(|l| l.project.clone()))
        .filter(|p| !p.is_empty())
        .ok_or_else(|| {
            AicodeError::Licence(format!(
                "no licence project: discovery returned none and `{t} project` is unset"
            ))
        })?;

    // Same check as the location's, one call site later, and for the same
    // reason: whichever of config or `:fetchLicenses` supplied it, this value
    // is about to become two URL path segments and a header value.
    if !valid_project(&project) {
        return Err(AicodeError::Licence(format!(
            "licence project {project:?} contains characters that cannot appear in a URL path \
             or a header value; set `{t} project` to override"
        )));
    }

    let location = cfg_region
        .map(str::to_string)
        .or_else(|| licence.as_ref().map(|l| l.location.clone()))
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| DEFAULT_LOCATION.to_string());

    // The wire value gets the same charset check as the config one — this is
    // the call site that matters, since nobody typed it.
    if !valid_location(&location) {
        return Err(AicodeError::Licence(format!(
            "licence location {location:?} is not hostname-safe; set `{t} region` to override"
        )));
    }

    let user_tier = cfg_tier
        .map(str::to_string)
        .or_else(|| licence.as_ref().map(|l| l.user_tier.clone()))
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            AicodeError::Licence(format!(
                "no `entitlement.userTier`: discovery returned none and `{t} user_tier` is \
                 unset. It is mandatory upstream, so the request is not sent without it."
            ))
        })?;

    Ok(Target {
        project,
        location,
        user_tier,
        email: account.email.clone(),
    })
}

/// Cached `:fetchLicenses`, one call per account and configured project per process.
async fn discover_licence(
    client: &reqwest::Client,
    cfg: &AicodeConfig,
    account: &Account,
    token: &str,
    cfg_project: Option<&str>,
    table: Table,
) -> Result<Licence, AicodeError> {
    // Folded like every account match here, so one account is one entry.
    let key = (account.email.to_ascii_lowercase(), cfg_project.map(str::to_string));
    if let Some(hit) = LICENCE_CACHE.lock().await.get(&key) {
        return Ok(hit.clone());
    }

    let _guard = table.discovery_lock().lock().await;
    // Another task may have discovered while we waited for the lock.
    if let Some(hit) = LICENCE_CACHE.lock().await.get(&key) {
        return Ok(hit.clone());
    }

    let user_projects = candidate_projects(cfg_project, &account.project_id);
    let licences = fetch_licences(client, token, &user_projects)
        .await
        .map_err(|e| {
            AicodeError::Licence(format!(
                "could not discover the licence for {}: {e}. Set `{} project`, `region` and \
                 `user_tier` in config to skip discovery.",
                account.email,
                table.name()
            ))
        })?;

    let licence = select_licence(licences, cfg_project, table).map_err(|msg| {
        AicodeError::Licence(format!(
            "{msg} (account {}). {}",
            account.email,
            match table {
                Table::Listing => "Check that this account holds a Gemini Enterprise licence.",
                Table::Seat if cfg.account_email.is_none() => {
                    "If the seat is on a different account, set `[aicode] account_email`."
                }
                Table::Seat => "Check that this account holds the seat.",
            }
        ))
    })?;

    info!(
        "aicode: licence {} → project={} location={} tier={}{}",
        account.email,
        licence.project,
        licence.location,
        licence.user_tier,
        if licence.tier_display_name.is_empty() {
            String::new()
        } else {
            format!(" ({})", licence.tier_display_name)
        }
    );

    LICENCE_CACHE.lock().await.insert(key, licence.clone());
    Ok(licence)
}

/// Gzip `payload` when it meets [`GZIP_MIN_BYTES`] and compression actually
/// shrinks it. Returns `(body, is_gzipped)`. Shared by `aicode` and
/// `antigravity` to match CLI 1.6.4's `gzip-request-min-bytes = 1024`.
pub(crate) fn maybe_gzip(payload: Vec<u8>) -> (Vec<u8>, bool) {
    if payload.len() < GZIP_MIN_BYTES {
        return (payload, false);
    }
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    if enc.write_all(&payload).is_err() {
        return (payload, false);
    }
    match enc.finish() {
        Ok(compressed) if compressed.len() < payload.len() => (compressed, true),
        _ => (payload, false),
    }
}

/// Extract per-experience `clientModelEnumName` (lowercased) and
/// `supportedThinkingLevels` from a `:fetchConfig` JSON response.
fn parse_fetch_config(raw: &serde_json::Value) -> ExperienceConfigMap {
    let mut out = HashMap::new();
    let Some(exps) = raw.get("availableExperiences").and_then(|a| a.as_array()) else {
        return out;
    };
    for exp in exps {
        let Some(name) = exp.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty())
        else {
            continue;
        };
        let model_enum = exp
            .pointer("/surfaceConfig/clientModelEnumName")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());
        let supported_thinking_levels = exp
            .pointer("/model/supportedThinkingLevels")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.to_ascii_uppercase())
                    .collect()
            })
            .unwrap_or_default();
        out.insert(
            name.to_string(),
            ExperienceMeta {
                model_enum,
                supported_thinking_levels,
            },
        );
    }
    out
}

/// Best-effort cached `GET :fetchConfig` for `target`. Never fails a request:
/// returns `None` when the experience is absent or the fetch was refused/failed.
/// Permanent refusals (`403`/`404`) cache an empty map so subsequent requests
/// skip the doomed GET; `401` (which may simply be a stale token) and transient
/// failures are not cached.
///
/// No discovery lock, unlike `:fetchLicenses`: a failure is not cached, so
/// queued requests would each wait out their own timeout in turn. Concurrent
/// cold requests may each fetch once.
pub async fn fetch_experience_meta(
    client: &reqwest::Client,
    target: &Target,
    access_token: &str,
    experience: &str,
) -> Option<ExperienceMeta> {
    let url = format!(
        "{}?entitlement.userTier={}",
        build_url(&target.project, &target.location, "fetchConfig", false),
        crate::oauth_util::percent_encode(&target.user_tier)
    );
    fetch_experience_meta_at(client, &url, target, access_token, experience).await
}

async fn fetch_experience_meta_at(
    client: &reqwest::Client,
    url: &str,
    target: &Target,
    access_token: &str,
    experience: &str,
) -> Option<ExperienceMeta> {
    let key = (
        target.email.to_ascii_lowercase(),
        target.project.clone(),
        target.location.clone(),
        target.user_tier.clone(),
    );
    if let Some(map) = CONFIG_CACHE.lock().await.get(&key) {
        return map.get(experience).cloned();
    }

    let resp = match client
        .get(url)
        .timeout(FETCH_CONFIG_TIMEOUT)
        .bearer_auth(access_token)
        .header("User-Agent", USER_AGENT)
        .header("x-goog-user-project", &target.project)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!(
                "aicode: :fetchConfig failed for {} ({}): {}",
                target.email,
                target.project,
                cause_chain(&e)
            );
            return None;
        }
    };

    let status = resp.status();
    if !status.is_success() {
        warn!(
            "aicode: :fetchConfig returned {} for {} ({})",
            status, target.email, target.project
        );
        // Only 403/404 are permanent for this licence triple; 401 can happen on
        // a stale token before refresh and must not poison the cache.
        if matches!(
            status,
            reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::NOT_FOUND
        ) {
            // Not `insert`: with no discovery lock a sibling's `200` can land
            // first, and a refusal mustn't erase it.
            CONFIG_CACHE.lock().await.entry(key).or_default();
        }
        return None;
    }

    let raw: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            warn!(
                "aicode: :fetchConfig parse failed for {} ({}): {}",
                target.email, target.project, e
            );
            return None;
        }
    };
    let map = parse_fetch_config(&raw);
    debug!(
        "aicode: cached {} experience configs from :fetchConfig for {} ({})",
        map.len(),
        target.email,
        target.project
    );
    let hit = map.get(experience).cloned();
    CONFIG_CACHE.lock().await.insert(key, map);
    hit
}

fn build_request(
    client: &reqwest::Client,
    target: &Target,
    access_token: &str,
    payload: Vec<u8>,
    action: &str,
    stream: bool,
    ids: &AicodeIds,
) -> reqwest::RequestBuilder {
    let url = build_url(&target.project, &target.location, action, stream);
    let seq = REQUEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let prompt_id = uuid::Uuid::new_v4().simple().to_string();
    let (body, gzipped) = maybe_gzip(payload);

    let mut req = client
        .post(&url)
        .bearer_auth(access_token)
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        // Required for us and not for the real client: we ride gemini-cli's
        // public OAuth client, whose own project we don't own.
        .header("x-goog-user-project", &target.project)
        .header("X-Aicode-Conversation-Id", &ids.conversation_id)
        .header("X-Aicode-Prompt-Id", prompt_id)
        .header("X-Aicode-Request-Id", format!("{}-{seq}", ids.trajectory_id))
        .header("X-Aicode-Trajectory-Id", &ids.trajectory_id);
    if gzipped {
        req = req.header("Content-Encoding", "gzip");
    }
    req.body(body)
}

/// Send an already-translated payload to the seat's regional endpoint.
///
/// Dedicated rather than an arm inside [`super::provider::send_request`]:
/// this provider needs a project header and the four `X-Aicode-*` headers,
/// which that signature has nowhere to put, and widening it would touch four
/// unrelated call sites.
///
/// `ids` carries the deterministic per-conversation trajectory/conversation
/// UUIDs (matching `labels.cascade_id` / `labels.root_cascade_id`);
/// `X-Aicode-Prompt-Id` is a fresh 32-char lowercase hex id per request. The
/// request id's counter is global, not per-trajectory; see [`REQUEST_SEQ`].
/// Bodies >= [`GZIP_MIN_BYTES`] are gzip-compressed (`Content-Encoding: gzip`).
/// We set no `Accept`, as CLI 1.6.4 sends none, though reqwest still adds its
/// default `*/*`, which means the same. `Accept-Encoding: gzip` stays off
/// because our reqwest client does not enable gzip response decoding.
pub async fn send_request(
    client: &reqwest::Client,
    target: &Target,
    access_token: &str,
    payload: Vec<u8>,
    action: &str,
    stream: bool,
    ids: &AicodeIds,
) -> reqwest::Result<reqwest::Response> {
    build_request(client, target, access_token, payload, action, stream, ids)
        .send()
        .await
}

/// Where the real client lists a seat's experiences. Not `businessaicode`: the catalogue lives with Cloud Code, only generation lives with the licence.
const CATALOGUE_URL: &str = "https://cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels";

/// The catalogue request body, exactly as the real client sends it: the licence triple and nothing else.
///
/// The server checks it against the caller's licences: a project they do not hold is a 403, a tier or a location that is not that project's is a 403 "The selected license is not valid", a missing location is a 500. So it must come from [`resolve_target`], never be assembled from parts. Leave `entitlement` out and the call still answers 200, but with the *consumer* catalogue, which is how this listing was once judged unreachable.
fn catalogue_body(target: &Target) -> serde_json::Value {
    serde_json::json!({
        "project": target.project,
        "entitlement": { "userTier": target.user_tier },
        "location": target.location,
    })
}

/// The `antigravity` credential of the account that holds the seat.
///
/// Not the `gemini-cli` one that [`resolve`] borrows: that credential gets 403 "The caller does not have permission" on this call for every body shape, while the same account's antigravity credential gets the seat's list. Selected by email and never "the only one", because another account would be refused anyway and the miss names the fix.
fn antigravity_account_for(accounts: Vec<Account>, email: &str) -> Option<Account> {
    accounts
        .into_iter()
        .find(|a| a.provider == ANTIGRAVITY && a.email.eq_ignore_ascii_case(email))
}

/// [`fetch_models_json`]'s error when the seat holder has no antigravity credential.
///
/// A type of its own so the caller can tell it from a failed call: it is the normal state for anyone who only ran `login gemini`, which is all generation needs, so it is not worth a warning on every listing.
#[derive(Debug)]
pub struct NoAntigravityCredential(String);

impl std::fmt::Display for NoAntigravityCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "no antigravity credential for {}: run `claude-proxy login antigravity` with that account to list aicode models (generating with `aicode/<experience>` does not need it)",
            self.0
        )
    }
}

impl std::error::Error for NoAntigravityCredential {}

/// The licence triple the catalogue is fetched for, and the antigravity token it is fetched with.
///
/// With `[aicode.models]` that is the account and licence it names, and the seat holder is never consulted: the listing needs nothing generation does, so a machine with no `gemini-cli` credential at all can still list. Without it, the seat holder's antigravity credential and the triple generation resolves. Either way the credential and the triple belong to one account, because the server validates the triple against the caller.
async fn listing_source(
    client: &reqwest::Client,
    cfg: &AicodeConfig,
    auth_dirs: &[PathBuf],
) -> anyhow::Result<(Target, String)> {
    // Read where each path needs it, so a listing that fails before that
    // point never scans the auth dirs.
    let antigravity_accounts = || async {
        let dirs = auth_dirs.to_vec();
        tokio::task::spawn_blocking(move || creds::discover_accounts(&dirs))
            .await
            .unwrap_or_default()
    };

    if let Some(m) = &cfg.models {
        let email = m.account_email.trim();
        let account = antigravity_account_for(antigravity_accounts().await, email)
            .ok_or_else(|| NoAntigravityCredential(email.to_string()))?;
        // `resolve_target` reads only the licence overrides, which are this table's.
        let pick = AicodeConfig {
            account_email: Some(email.to_string()),
            project: m.project.clone(),
            region: m.region.clone(),
            user_tier: m.user_tier.clone(),
            models: None,
            accounts: Vec::new(),
            max_requests_per_slot: 0,
        };
        // Discovery and the catalogue send with this one credential, so one
        // refresh serves both: a token discovery refreshed and then dropped
        // would be refreshed again if its write-back had failed.
        let token = creds::ensure_fresh(&account).await?;
        let target = resolve_target(client, &pick, &account, Some(&token), Table::Listing)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok((target, token));
    }

    // Not `resolve`: this call sends with the seat holder's antigravity
    // credential, so the gemini-cli token is refreshed only if discovery runs.
    let first_seat = seat_configs(cfg);
    let seat_cfg = &first_seat[0];
    let seat = resolve_account(seat_cfg, auth_dirs)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let target = resolve_target(client, seat_cfg, &seat, None, Table::Seat)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let account = antigravity_account_for(antigravity_accounts().await, &target.email)
        .ok_or_else(|| NoAntigravityCredential(target.email.clone()))?;
    let token = creds::ensure_fresh(&account).await?;
    Ok((target, token))
}

/// The seat's experience catalogue as a `{"models":[...]}` Gemini listing, for `GET /v1beta/models`.
///
/// This is the call the real Antigravity client makes, with two things that decide which catalogue comes back. The `auth_method=gcp` User-Agent: under antigravity's consumer one the same call answers 200 with a different, smaller list, and with no User-Agent it is a 403. And the licence triple from [`resolve_target`] in the body, see [`catalogue_body`]. No `x-goog-user-project`: the call authorizes on the caller's licence, not on a billing project.
///
/// Needs an antigravity credential, for the seat holder or for `[aicode.models]`'s account, which generation does not; without one the `Err` is a [`NoAntigravityCredential`]. Any failure is an `Err` so the caller can fall back to `[settings] models_file`; an empty answer is one too, since it would otherwise hide that fallback.
pub async fn fetch_models_json(
    client: &reqwest::Client,
    cfg: &AicodeConfig,
    auth_dirs: &[PathBuf],
) -> anyhow::Result<serde_json::Value> {
    let (target, token) = listing_source(client, cfg, auth_dirs).await?;

    let resp = client
        .post(CATALOGUE_URL)
        .bearer_auth(&token)
        .header("Content-Type", "application/json")
        .header("User-Agent", USER_AGENT)
        .json(&catalogue_body(&target))
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        anyhow::bail!("fetchAvailableModels returned status {status}: {text}");
    }

    let raw: serde_json::Value = serde_json::from_str(&text)?;
    let models = super::models::aicode_models_json(&raw);
    if models.is_empty() {
        anyhow::bail!("fetchAvailableModels returned no models");
    }
    Ok(serde_json::json!({ "models": models }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> Target {
        Target {
            project: "example-ge-prod".to_string(),
            location: "us".to_string(),
            user_tier: "gcp-ge-plus-tier".to_string(),
            email: "seat@example.com".to_string(),
        }
    }

    fn account(provider: &str, email: &str) -> Account {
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

    /// Pinned as an exact value on purpose: an extra field is a 400 risk, and a missing one flips the answer to the consumer catalogue or a 500.
    #[test]
    fn catalogue_body_is_the_licence_triple_and_nothing_else() {
        assert_eq!(
            catalogue_body(&target()),
            serde_json::json!({
                "project": "example-ge-prod",
                "entitlement": { "userTier": "gcp-ge-plus-tier" },
                "location": "us",
            })
        );
    }

    #[test]
    fn the_catalogue_borrows_the_seat_holders_antigravity_credential() {
        let accounts = vec![
            account(GEMINI_CLI, "seat@example.com"),
            account(ANTIGRAVITY, "other@example.com"),
            account(ANTIGRAVITY, "Seat@Example.com"),
        ];
        let hit = antigravity_account_for(accounts, "seat@example.com").unwrap();
        assert_eq!(hit.provider, ANTIGRAVITY);
        assert_eq!(hit.email, "Seat@Example.com");
    }

    /// Another account's antigravity credential must never stand in: the licence is validated against the caller.
    #[test]
    fn no_antigravity_credential_for_the_seat_holder_is_none() {
        let accounts = vec![
            account(GEMINI_CLI, "seat@example.com"),
            account(ANTIGRAVITY, "other@example.com"),
        ];
        assert!(antigravity_account_for(accounts, "seat@example.com").is_none());
    }

    /// An expired gemini-cli credential with no refresh token, for the seat
    /// holder. `ensure_fresh` refuses it before sending anything, so whether a
    /// path tried to refresh shows in its error alone, with no network.
    fn expired_seat_credential(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aicode-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("gemini-seat.json"),
            r#"{"type":"gemini","email":"seat@example.com","token":{"access_token":"stale"}}"#,
        )
        .unwrap();
        dir
    }

    fn fully_configured() -> AicodeConfig {
        AicodeConfig {
            project: Some("example-ge-prod".to_string()),
            region: Some("us".to_string()),
            user_tier: Some("gcp-ge-plus-tier".to_string()),
            ..Default::default()
        }
    }

    /// The listing sends with the antigravity credential, so when config names
    /// the whole licence the gemini-cli token is left alone, and one that cannot
    /// refresh no longer sinks the listing. The seat holder's email is still
    /// resolved: it is what finds the antigravity credential.
    #[tokio::test]
    async fn a_fully_configured_listing_leaves_the_gemini_token_alone() {
        let dir = expired_seat_credential("configured");
        let err = fetch_models_json(
            &reqwest::Client::new(),
            &fully_configured(),
            std::slice::from_ref(&dir),
        )
        .await
        .unwrap_err();
        std::fs::remove_dir_all(&dir).ok();
        // The listing logs this type at debug instead of warning, so it must survive as itself.
        assert!(err.is::<NoAntigravityCredential>(), "{err}");
        assert!(
            err.to_string()
                .contains("no antigravity credential for seat@example.com"),
            "{err}"
        );
    }

    fn models_table(email: &str) -> AicodeConfig {
        AicodeConfig {
            models: Some(crate::config::AicodeModelsConfig {
                account_email: email.to_string(),
                project: Some("example-ge-prod".to_string()),
                region: Some("us".to_string()),
                user_tier: Some("gcp-ge-plus-tier".to_string()),
            }),
            ..Default::default()
        }
    }

    fn write_seat(dir: &std::path::Path, email: &str) {
        std::fs::write(
            dir.join("gemini-seat.json"),
            format!(r#"{{"type":"gemini","email":"{email}","token":{{"access_token":"stale"}}}}"#),
        )
        .unwrap();
    }

    /// One seat holder's login in both auth dirs is that seat, borrowed from the earlier dir, while two different seats stay a refused choice.
    #[tokio::test]
    async fn one_seat_login_in_both_dirs_is_one_seat() {
        let (ours, theirs) = (scratch_dir("seat-ours"), scratch_dir("seat-theirs"));
        write_seat(&ours, "seat@example.com");
        write_seat(&theirs, "Seat@Example.com");
        let dirs = [ours.clone(), theirs.clone()];
        let same = resolve_account(&AicodeConfig::default(), &dirs).await;
        write_seat(&theirs, "other@example.com");
        let two = resolve_account(&AicodeConfig::default(), &dirs).await;
        std::fs::remove_dir_all(&ours).ok();
        std::fs::remove_dir_all(&theirs).ok();

        assert_eq!(same.unwrap().file_path, ours.join("gemini-seat.json"));
        assert!(
            matches!(&two, Err(AicodeError::Credential(m)) if m.contains("(seat@example.com, other@example.com)")),
            "{two:?}"
        );
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aicode-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The listing can name an account that is not the seat: with no `gemini-cli` credential on disk at all, the seat holder cannot even be resolved, so the miss being the named account's proves it was never asked.
    #[tokio::test]
    async fn a_models_table_never_consults_the_seat_holder() {
        let dir = scratch_dir("models-no-seat");
        let err = fetch_models_json(
            &reqwest::Client::new(),
            &models_table("me@example.com"),
            std::slice::from_ref(&dir),
        )
        .await
        .unwrap_err();
        std::fs::remove_dir_all(&dir).ok();
        assert!(err.is::<NoAntigravityCredential>(), "{err}");
        assert!(
            err.to_string()
                .contains("no antigravity credential for me@example.com"),
            "{err}"
        );
    }

    /// The named account's own credential is the one that sends, picked by email among others, and a fully named licence needs no discovery. Expired with no refresh token, it fails before any request, naming its file.
    #[tokio::test]
    async fn a_models_table_sends_with_its_own_credential() {
        let dir = scratch_dir("models-own");
        for (file, email) in [
            ("antigravity-me.json", "me@example.com"),
            ("antigravity-other.json", "other@example.com"),
        ] {
            std::fs::write(
                dir.join(file),
                format!(r#"{{"type":"antigravity","email":"{email}","access_token":"stale"}}"#),
            )
            .unwrap();
        }
        let err = fetch_models_json(
            &reqwest::Client::new(),
            &models_table("me@example.com"),
            std::slice::from_ref(&dir),
        )
        .await
        .unwrap_err()
        .to_string();
        std::fs::remove_dir_all(&dir).ok();
        assert!(err.contains("antigravity-me.json"), "{err}");
    }

    /// With part of its licence left to discover, an `[aicode.models]` listing discovers it for its own account and answers to its own table. The credential is fresh, so nothing refreshes, and the client reaches nothing, so discovery fails with no network.
    #[tokio::test]
    async fn a_models_table_discovers_under_its_own_table() {
        let dir = scratch_dir("models-discover");
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        std::fs::write(
            dir.join("antigravity-lister.json"),
            format!(
                r#"{{"type":"antigravity","email":"lister@example.com","access_token":"fresh","timestamp":{now_ms},"expires_in":3600}}"#
            ),
        )
        .unwrap();
        let mut cfg = models_table("lister@example.com");
        cfg.models.as_mut().unwrap().user_tier = None;
        let offline = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:9").unwrap())
            .build()
            .unwrap();
        let err = fetch_models_json(&offline, &cfg, std::slice::from_ref(&dir))
            .await
            .unwrap_err()
            .to_string();
        std::fs::remove_dir_all(&dir).ok();
        assert!(err.contains("could not discover the licence for lister@example.com"), "{err}");
        assert!(err.contains("`[aicode.models] project`"), "{err}");
    }

    /// Discovery authenticates with the gemini-cli token, so a listing that has
    /// to discover still refreshes it.
    #[tokio::test]
    async fn a_listing_that_must_discover_still_refreshes() {
        let dir = expired_seat_credential("discovers");
        let cfg = AicodeConfig {
            user_tier: None,
            ..fully_configured()
        };
        let err = fetch_models_json(&reqwest::Client::new(), &cfg, std::slice::from_ref(&dir))
            .await
            .unwrap_err()
            .to_string();
        std::fs::remove_dir_all(&dir).ok();
        assert!(err.contains("Auth refresh failed"), "{err}");
    }

    /// The two hosts are different deployments, not aliases — the global host
    /// rejects a regional licence outright ("The selected license is not
    /// valid"), so getting this mapping wrong is a 403 per request rather than
    /// anything obviously URL-shaped.
    #[test]
    fn global_uses_the_bare_host() {
        assert_eq!(api_base("global"), "https://businessaicode.googleapis.com/v1beta");
    }

    #[test]
    fn a_region_uses_its_own_host() {
        assert_eq!(
            api_base("us"),
            "https://businessaicode.us.rep.googleapis.com/v1beta"
        );
    }

    /// Both host forms, end to end. Real captures of each shape exist (a
    /// `global` licence and a `us` one, from the same client); the project ids
    /// here are placeholders, since the URL construction is what's under test.
    #[test]
    fn generate_urls_match_the_captures() {
        assert_eq!(
            build_url("example-ge-dev", "global", "streamGenerateContent", true),
            "https://businessaicode.googleapis.com/v1beta/projects/example-ge-dev\
             /locations/global:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            build_url("example-ge-prod", "us", "streamGenerateContent", true),
            "https://businessaicode.us.rep.googleapis.com/v1beta/projects/\
             example-ge-prod/locations/us:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn non_stream_url_has_no_alt_sse() {
        assert!(!build_url("p", "us", "generateContent", false).contains("alt=sse"));
    }

    /// `location` lands in the hostname, so anything that could reshape the
    /// authority is refused — whether it came from config or from the wire.
    #[test]
    fn location_rejects_anything_not_hostname_safe() {
        assert!(valid_location("global"));
        assert!(valid_location("us"));
        assert!(valid_location("us-central1"));
        assert!(!valid_location(""));
        assert!(!valid_location("us/../evil"));
        assert!(!valid_location("us evil"));
        assert!(!valid_location("us.evil.com"));
        assert!(!valid_location("us\n"));
        assert!(!valid_location("us:8080"));
        assert!(!valid_location("us@evil"));
    }

    /// `project` lands in two URL path segments **and** in the
    /// `x-goog-user-project` header value, so it needs the same gate as the
    /// location — a `/` would address a different resource, and a newline is a
    /// request-splitting shape.
    #[test]
    fn project_rejects_path_and_header_metacharacters() {
        assert!(valid_project("example-ge-prod"));
        assert!(valid_project("681255809395")); // a project *number* is legal too
        assert!(!valid_project(""));
        assert!(!valid_project("foo/../bar"));
        assert!(!valid_project("foo/locations/evil"));
        assert!(!valid_project("foo?alt=sse"));
        assert!(!valid_project("foo#frag"));
        assert!(!valid_project("foo\nHeader-Injection: bar"));
        assert!(!valid_project("foo\r\nX: y"));
        assert!(!valid_project("foo bar"));
        assert!(!valid_project("foo@bar"));
    }

    /// The gate has to hold for a value that arrived from `:fetchLicenses`, not
    /// only for one an operator typed — that is the whole reason it exists,
    /// since a wire value is the one nobody reviewed.
    #[test]
    fn a_hostile_discovered_project_never_reaches_a_url() {
        let hostile = "p/locations/global:generateContent?x=";
        assert!(!valid_project(hostile));
        // Demonstrates what the gate prevents: the path would address a
        // different resource entirely.
        let url = build_url(hostile, "us", "generateContent", false);
        assert!(url.contains("locations/global:generateContent"), "{url}");
    }

    /// Only a 403 means "wrong billing handle, try the next project". An
    /// earlier version advanced on any non-2xx, which turned a transient 500 on
    /// the first candidate into a second call against an unrelated project —
    /// and then reported that second failure, hiding the outage.
    #[test]
    fn only_403_advances_to_the_next_billing_handle() {
        use reqwest::StatusCode;
        assert!(wrong_billing_handle(StatusCode::FORBIDDEN));
        for other in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::NOT_FOUND,
            StatusCode::UNAUTHORIZED,
        ] {
            assert!(!wrong_billing_handle(other), "{other} must not advance");
        }
    }

    /// Config first, then the credential's own project. Neither is the licence
    /// project; both are only billing handles for the metadata GET.
    #[test]
    fn candidates_are_config_first_then_the_credential() {
        assert_eq!(
            candidate_projects(Some("from-config"), "from-credential"),
            vec!["from-config", "from-credential"]
        );
        assert_eq!(candidate_projects(None, "from-credential"), vec!["from-credential"]);
        assert_eq!(candidate_projects(Some("only-config"), ""), vec!["only-config"]);
    }

    /// An empty list is what sends the header-less form, which is the only
    /// shape left when nothing supplied a handle — never a default we lead with.
    #[test]
    fn no_candidates_means_no_header_attempt_to_make() {
        assert!(candidate_projects(None, "").is_empty());
    }

    /// The same value from both sources is one attempt, not two.
    #[test]
    fn a_duplicate_candidate_is_not_tried_twice() {
        assert_eq!(candidate_projects(Some("same"), "same"), vec!["same"]);
    }

    /// A candidate becomes a header value, and the credential's `project_id` is
    /// read off disk without passing through config validation — so it is
    /// filtered here rather than trusted.
    #[test]
    fn a_malformed_candidate_is_dropped_not_sent_as_a_header() {
        assert_eq!(candidate_projects(Some("ok-project"), "bad\nX: y"), vec!["ok-project"]);
        assert!(candidate_projects(None, "bad\nX: y").is_empty());
        assert!(candidate_projects(Some("has space"), "").is_empty());
        assert_eq!(candidate_projects(Some("a/b"), "good"), vec!["good"]);
    }

    fn licence(project: &str, location: &str) -> Licence {
        Licence {
            project: project.into(),
            location: location.into(),
            user_tier: "gcp-ge-plus-tier".into(),
            tier_display_name: "Gemini Enterprise Plus".into(),
        }
    }

    #[test]
    fn one_licence_needs_no_config() {
        let got = select_licence(vec![licence("p", "us")], None, Table::Seat).unwrap();
        assert_eq!(got.project, "p");
        assert_eq!(got.location, "us");
    }

    /// An account with no seat is a diagnosable state, not a panic — and not
    /// the same as the 403 a wrong region gives.
    #[test]
    fn no_licence_is_an_error_naming_the_problem() {
        let err = select_licence(vec![], None, Table::Seat).unwrap_err();
        assert!(err.contains("no Gemini Enterprise licence"), "{err}");
    }

    #[test]
    fn several_licences_need_config_project() {
        let err = select_licence(vec![licence("a", "us"), licence("b", "global")], None, Table::Seat)
            .unwrap_err();
        assert!(err.contains('a') && err.contains('b'), "{err}");
        let got = select_licence(vec![licence("a", "us"), licence("b", "global")], Some("b"), Table::Seat)
            .unwrap();
        assert_eq!(got.location, "global");
    }

    /// Following the listing's hint must not change the seat: it names the listing's own table.
    #[test]
    fn the_listing_is_told_to_set_its_own_table() {
        let two = || vec![licence("a", "us"), licence("b", "global")];
        let err = select_licence(two(), None, Table::Listing).unwrap_err();
        assert!(err.contains("`[aicode.models] project`"), "{err}");
        let err = select_licence(two(), None, Table::Seat).unwrap_err();
        assert!(err.contains("`[aicode] project`"), "{err}");
    }

    #[test]
    fn config_project_with_no_matching_licence_is_an_error() {
        let err = select_licence(vec![licence("a", "us")], Some("zzz"), Table::Seat).unwrap_err();
        assert!(err.contains("zzz"), "{err}");
    }

    /// `[aicode]` and `[aicode.models]` can name one account with two projects. A licence cached for one must not answer for the other, or the listing would pair its own project with the seat's location and tier.
    #[tokio::test]
    async fn a_listing_lookup_never_holds_up_the_seats() {
        // The listing account's lookup is in flight, or stuck.
        let _listing = Table::Listing.discovery_lock().lock().await;
        let offline = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:9").unwrap())
            .build()
            .unwrap();
        let seat = account(GEMINI_CLI, "unqueued-seat@example.com");
        let cfg = AicodeConfig::default();
        let seat_lookup = discover_licence(&offline, &cfg, &seat, "t", None, Table::Seat);
        // It fails at the unreachable fetch, but it gets to run.
        let done = tokio::time::timeout(std::time::Duration::from_secs(10), seat_lookup).await;
        assert!(matches!(done, Ok(Err(AicodeError::Licence(_)))), "{done:?}");
    }

    #[tokio::test]
    async fn the_licence_cache_never_answers_for_another_project() {
        let lower = account(ANTIGRAVITY, "cache-key@example.com");
        LICENCE_CACHE.lock().await.insert(
            (lower.email.clone(), Some("seat-proj".to_string())),
            licence("seat-proj", "us"),
        );
        // Reaches nothing, so a cache miss fails at the fetch, with no network.
        let offline = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:9").unwrap())
            .build()
            .unwrap();
        let cfg = AicodeConfig::default();
        let hit = discover_licence(&offline, &cfg, &lower, "t", Some("seat-proj"), Table::Seat)
            .await
            .unwrap();
        assert_eq!(hit.location, "us");
        // The same account spelled in another case is the same entry.
        let shouty = account(ANTIGRAVITY, "Cache-Key@Example.com");
        let hit = discover_licence(&offline, &cfg, &shouty, "t", Some("seat-proj"), Table::Seat)
            .await
            .unwrap();
        assert_eq!(hit.project, "seat-proj");
        let miss = discover_licence(&offline, &cfg, &lower, "t", Some("other-proj"), Table::Listing).await;
        assert!(
            matches!(&miss, Err(AicodeError::Licence(m)) if m.contains("could not discover") && m.contains("`[aicode.models] project`")),
            "{miss:?}"
        );
    }

    /// Parses the captured `:fetchLicenses` body verbatim.
    #[test]
    fn licence_response_parses_the_capture() {
        let body = r#"{"licenses":[{"userTier":"gcp-ge-plus-tier",
            "tierDisplayName":"Gemini Enterprise Plus",
            "projectId":"example-ge-dev","location":"global"}]}"#;
        let parsed: LicencesResponse = serde_json::from_str(body).unwrap();
        assert_eq!(parsed.licenses.len(), 1);
        assert_eq!(parsed.licenses[0].project, "example-ge-dev");
        assert_eq!(parsed.licenses[0].location, "global");
        assert_eq!(parsed.licenses[0].user_tier, "gcp-ge-plus-tier");
    }

    #[test]
    fn maybe_gzip_respects_threshold_and_roundtrips() {
        let small = vec![b'a'; GZIP_MIN_BYTES - 1];
        let (out, gz) = maybe_gzip(small.clone());
        assert!(!gz);
        assert_eq!(out, small);

        let large = vec![b'a'; GZIP_MIN_BYTES + 200];
        let (out, gz) = maybe_gzip(large.clone());
        assert!(gz);
        assert!(out.len() < large.len());
        let mut decoded = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&out[..]), &mut decoded)
            .unwrap();
        assert_eq!(decoded, large);
    }

    #[test]
    fn parse_fetch_config_extracts_model_enum_and_thinking_levels() {
        let raw = serde_json::json!({
            "availableExperiences": [{
                "name": "gemini-helium-medium",
                "model": {
                    "supportedThinkingLevels": ["MINIMAL", "LOW", "MEDIUM", "HIGH", "XHIGH"]
                },
                "surfaceConfig": {
                    "clientModelEnumName": "MODEL_PLACEHOLDER_M564"
                }
            }]
        });
        let map = parse_fetch_config(&raw);
        let meta = map.get("gemini-helium-medium").unwrap();
        assert_eq!(meta.model_enum.as_deref(), Some("model_placeholder_m564"));
        assert_eq!(
            meta.supported_thinking_levels,
            vec!["MINIMAL", "LOW", "MEDIUM", "HIGH", "XHIGH"]
        );
    }

    async fn spawn_sequence_server(
        responses: Vec<(&'static str, &'static str)>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = hits.clone();
        tokio::spawn(async move {
            for (status, body) in responses {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                hits_clone.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}/fetchConfig"), hits)
    }

    /// A `:fetchConfig` that never answers must not hold up the request it
    /// decorates, nor make concurrent requests take turns waiting.
    #[tokio::test]
    async fn fetch_experience_meta_gives_up_on_a_hung_server_without_queueing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/fetchConfig", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let t = Target {
            email: "cfg-hung@example.com".into(),
            ..target()
        };
        let fetch = || fetch_experience_meta_at(&client, &url, &t, "tok", "gemini-helium-medium");

        let started = std::time::Instant::now();
        let (a, b) = tokio::join!(fetch(), fetch());
        assert!(a.is_none() && b.is_none());
        let took = started.elapsed();
        assert!(took < FETCH_CONFIG_TIMEOUT * 2, "queued: {took:?}");
    }

    #[tokio::test]
    async fn fetch_experience_meta_caches_403_but_retries_401_and_500() {
        let ok_body = r#"{"availableExperiences":[{"name":"gemini-helium-medium","model":{"supportedThinkingLevels":["LOW","MEDIUM","HIGH","XHIGH"]},"surfaceConfig":{"clientModelEnumName":"MODEL_PLACEHOLDER_M564"}}]}"#;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let (url_403, hits_403) = spawn_sequence_server(vec![
            ("403 Forbidden", "{}"),
            ("200 OK", ok_body),
        ])
        .await;
        let t_403 = Target {
            email: "cfg-403@example.com".into(),
            ..target()
        };
        assert!(fetch_experience_meta_at(&client, &url_403, &t_403, "tok", "gemini-helium-medium").await.is_none());
        assert!(fetch_experience_meta_at(&client, &url_403, &t_403, "tok", "gemini-helium-medium").await.is_none());
        assert_eq!(hits_403.load(Ordering::SeqCst), 1, "403 must be cached");

        let (url_401, hits_401) = spawn_sequence_server(vec![
            ("401 Unauthorized", "{}"),
            ("200 OK", ok_body),
        ])
        .await;
        let t_401 = Target {
            email: "cfg-401@example.com".into(),
            ..target()
        };
        assert!(fetch_experience_meta_at(&client, &url_401, &t_401, "stale", "gemini-helium-medium").await.is_none());
        let meta = fetch_experience_meta_at(&client, &url_401, &t_401, "fresh", "gemini-helium-medium").await.unwrap();
        assert_eq!(meta.model_enum.as_deref(), Some("model_placeholder_m564"));
        assert_eq!(hits_401.load(Ordering::SeqCst), 2, "401 must not poison cache");

        let (url_500, hits_500) = spawn_sequence_server(vec![
            ("500 Internal Server Error", "{}"),
            ("200 OK", ok_body),
        ])
        .await;
        let t_500 = Target {
            email: "cfg-500@example.com".into(),
            ..target()
        };
        assert!(fetch_experience_meta_at(&client, &url_500, &t_500, "tok", "gemini-helium-medium").await.is_none());
        let meta = fetch_experience_meta_at(&client, &url_500, &t_500, "tok", "gemini-helium-medium").await.unwrap();
        assert_eq!(meta.model_enum.as_deref(), Some("model_placeholder_m564"));
        assert_eq!(hits_500.load(Ordering::SeqCst), 2, "500 must not be cached");
    }

    #[tokio::test]
    async fn a_late_403_does_not_erase_a_cached_fetch_config() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/fetchConfig", listener.local_addr().unwrap());
        let (asked_tx, asked_rx) = tokio::sync::oneshot::channel();
        let (answer_tx, answer_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut [0u8; 4096]).await;
            asked_tx.send(()).unwrap();
            answer_rx.await.unwrap();
            let refusal = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = sock.write_all(refusal.as_bytes()).await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let t = Target {
            email: "cfg-race@example.com".into(),
            ..target()
        };
        let slow = {
            let (client, url, t) = (client.clone(), url.clone(), t.clone());
            tokio::spawn(async move { fetch_experience_meta_at(&client, &url, &t, "tok", "e").await })
        };

        // A sibling's `200` lands while this request is still waiting.
        asked_rx.await.unwrap();
        CONFIG_CACHE.lock().await.insert(
            (t.email.clone(), t.project.clone(), t.location.clone(), t.user_tier.clone()),
            HashMap::from([("e".to_string(), ExperienceMeta::default())]),
        );
        answer_tx.send(()).unwrap();

        assert!(slow.await.unwrap().is_none());
        let cached = fetch_experience_meta_at(&client, &url, &t, "tok", "e").await;
        assert!(cached.is_some(), "the 403 erased the cached config");
    }

    #[test]
    fn build_request_omits_accept_gzips_large_bodies_and_sets_aicode_headers() {
        let client = reqwest::Client::new();
        let ids = AicodeIds {
            trajectory_id: "11111111-1111-4111-8111-111111111111".into(),
            conversation_id: "22222222-2222-4222-8222-222222222222".into(),
        };

        let small = build_request(&client, &target(), "tok", b"{}".to_vec(), "streamGenerateContent", true, &ids)
            .build()
            .unwrap();
        assert!(small.headers().get("accept").is_none());
        assert!(small.headers().get("accept-encoding").is_none());
        assert!(small.headers().get("content-encoding").is_none());
        assert_eq!(small.headers().get("x-goog-user-project").unwrap(), "example-ge-prod");
        assert_eq!(small.headers().get("x-aicode-conversation-id").unwrap(), &ids.conversation_id);
        assert_eq!(small.headers().get("x-aicode-trajectory-id").unwrap(), &ids.trajectory_id);
        let req_id = small.headers().get("x-aicode-request-id").unwrap().to_str().unwrap();
        assert!(req_id.starts_with(&format!("{}-", ids.trajectory_id)), "{req_id}");
        let prompt_id = small.headers().get("x-aicode-prompt-id").unwrap().to_str().unwrap();
        assert_eq!(prompt_id.len(), 32);
        assert!(prompt_id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

        let large = build_request(&client, &target(), "tok", vec![b'a'; GZIP_MIN_BYTES + 128], "generateContent", false, &ids)
            .build()
            .unwrap();
        assert!(large.headers().get("accept").is_none());
        assert_eq!(large.headers().get("content-encoding").unwrap(), "gzip");
    }
}
