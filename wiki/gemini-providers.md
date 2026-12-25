# Gemini providers (opencode `@ai-sdk/google` + Anthropic Messages API)

`claude-proxy` serves the **native Gemini API surface** (`/v1beta/models…`) and
the **Anthropic Messages API** (`/v1/messages` — see the section near the end),
and routes each request to an upstream "provider" picked by a prefix on the
model name: **`gemini-cli`** and **`antigravity`**, both of which call the Cloud
Code Assist endpoint `https://cloudcode-pa.googleapis.com/v1internal:*`, plus
**`aicode`**, an Antigravity coding plan on a Gemini Enterprise licence, on its
own `businessaicode` host (see its
section below). This lets opencode's
`@ai-sdk/google` provider (native Gemini) and any Anthropic-API client drive
Google/antigravity models through the proxy, the same way
[CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) does. The wire
formats and credential shapes are deliberately CLIProxyAPI-compatible.

## Endpoints served

| Method | Path | Action |
| --- | --- | --- |
| `GET` | `/v1beta/models` | List models fetched live from each provider's own API (filtered to providers with credentials) |
| `GET` | `/v1beta/models/{model}` | Single-model metadata |
| `POST` | `/v1beta/models/{model}:generateContent` | Non-streaming generation |
| `POST` | `/v1beta/models/{model}:streamGenerateContent` | SSE streaming |
| `POST` | `/v1beta/models/{model}:countTokens` | Token count |

The `models/` segment is **optional** on the generate/stream/count routes:
`@ai-sdk/google` emits `/v1beta/{model}:{action}` (no `models/`), which is
accepted identically to the canonical `/v1beta/models/{model}:{action}`.

The inbound API key (`x-goog-api-key` / `?key=`) is **ignored** — real auth is
the OAuth credential we hold for the routed provider. This is a local-trust
proxy; set any dummy key in opencode.

## Two transports (both work, same handler)

- **Origin (plain HTTP):** point `@ai-sdk/google` `baseURL` at
  `http://127.0.0.1:7777/v1beta`. Served from the plain-HTTP branch of
  `handle_request`. No CA/TLS needed.
- **MITM:** opencode keeps the default `generativelanguage.googleapis.com`
  endpoint with `HTTPS_PROXY=http://127.0.0.1:7777` + `NODE_EXTRA_CA_CERTS`.
  `handle_intercepted_request` routes the request when the SNI host is
  `generativelanguage.googleapis.com`.

## Routing: provider prefix on the model name

Routing is **prefix-based**, not a lookup table. The provider is encoded as the
first path segment of the model name; everything after it is the real model,
forwarded upstream verbatim (`src/gemini/models.rs::split_model`):

```text
gemini-cli/<model>        → gemini-cli provider, upstream model = <model>
antigravity/<model>       → antigravity provider, upstream model = <model>
aicode/<experience>       → GE-entitled Antigravity plan, upstream aicode.experience
```

e.g. `gemini-cli/gemini-2.5-pro` calls cloudcode-pa with model `gemini-2.5-pro`
via gemini-cli creds; `antigravity/claude-sonnet-4-6` calls it with
`claude-sonnet-4-6` via antigravity creds. The request URL is therefore
`/v1beta/models/gemini-cli/gemini-2.5-pro:generateContent`. A leading `models/`
and a percent-encoded slash (`%2F`) are tolerated. A model with no recognized
prefix returns `404`.

Because routing never consults a table, **any** model under a provider prefix is
forwarded (even one the listing doesn't know about). The listing is used **only**
to render `GET /v1beta/models` and never gates routing.

### `GET /v1beta/models` listing (`src/gemini/models.rs`)

The listing is fetched **live from each provider's own API**, per credential held,
and each model is emitted provider-prefixed (`models/<provider>/<id>`) so clients
request it with the prefix the router expects:

- **gemini-cli** → `POST cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota`
  (`{"project": <project_id>}`). The quota `buckets[].modelId`s are the available
  model IDs. `retrieveUserQuota` returns IDs only, so each entry is emitted with
  just the id unless the optional `models_file` catalog has a richer entry to merge
  (display name / token limits).
- **antigravity** → `POST daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels`
  (`{"project": <project_id>}`). The response `models` map is keyed by model id, and
  each value carries `displayName` / `maxTokens` / `maxOutputTokens`, which are
  mapped straight through.
- **aicode** → `POST cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels` with the licence triple (`{"project", "entitlement": {"userTier"}, "location"}`), sent with the seat holder's **antigravity** credential and rendered as Antigravity's own picker. It needs more than the other two to get right, see [the aicode listing](#the-listing-is-the-seats-catalogue-fetched-with-the-antigravity-credential).

These calls send the same hardcoded client headers as the generate path (see
[Per-provider headers](#requestresponse-transform) below). If a provider's live
fetch fails (offline, auth, quota), that provider is served from the `models_file`
catalog instead (or omitted if none is configured).

`[settings] models_file` points at a local `models.json` (same shape as
CLIProxyAPI's `internal/registry/models/models.json`: a `{ "<provider>": [ {id,
display_name, description, inputTokenLimit, outputTokenLimit, …}, … ] }` map). It
is the **fallback / enrichment** source only — there is no remote catalog fetch and
no embedded catalog (both were removed). With no `models_file` and a working live
fetch, the listing is entirely provider-sourced.

## Request/response transform

Inbound native Gemini → Cloud Code Assist envelope (`src/gemini/translate.rs`):

```json
{ "project": "<project_id>", "model": "<model>", "request": { …gemini body… } }
```

Shared normalizations (ported from CLIProxyAPI's request translators):
`fixCLIToolResponse` (groups function calls with their responses under a
`role:"function"` content), `system_instruction`→`systemInstruction`, role
normalization, thought signatures (below), empty-`parts` filtering, and default
safety settings (all `OFF`). `countTokens` drops `project`/`model`/`safetySettings`.

**Thought signatures** (`inject_thought_signatures`): a `model` function-call
part with no `thoughtSignature`, or an empty one, gets
`skip_thought_signature_validator`, which every upstream accepts in place of a
real signature. A signature the client sent is forwarded unchanged, on a call or
on a text part (a plain answer carries its signature on a trailing empty text
part, which `filter_empty_parts` keeps). The signature is how the model gets its
own reasoning back on the next turn. Measured on `aicode/gemini-4-carbon-high`,
a tool round after a reasoning-heavy one took about 500 thought tokens and 9 s
with the real signature, against about 2,500 and 35 s with the sentinel, and a
signature on a plain reply's text part carried the same way (about 400 against
2,300). In exchange, a kept signature is billed as prompt tokens, as many as the
thinking it carries: the next turn's prompt grew by almost exactly the earlier
turn's thought count, and that part is cacheable. The OpenAI surface has no
signature to send and the Anthropic surface sends the sentinel itself, so both
behave as before.

All three upstreams accept a real signature from another conversation with the
same model, so a signature is not tied to the conversation, nor to the session
or trajectory id derived from it.
One they will not verify gets a 400 before any stream starts: `Invalid thought
signature.`, `Corrupted thought signature.`, or a base64 error naming the
`thought_signature` field. That covers corrupted and truncated values and other
providers' signatures (gemini-cli and antigravity refuse each other's; aicode
accepted gemini-cli's and other aicode experiences'). On that refusal the
`/v1beta` handlers send once more with every `model`-part signature replaced by
the sentinel (`send_with_signature_fallback`). That is exactly the payload sent
before client signatures were kept, so an unverifiable history still works, for
one extra round trip, and the client never sees the first 400. `countTokens`
neither validates nor counts signatures.

**antigravity** adds: `userAgent:"antigravity"`, `requestType:"agent"`
(`image_gen` for image models), `requestId`, a stable `request.sessionId`,
removes `request.safetySettings`, sets `functionCallingConfig.mode:"VALIDATED"`
for `claude-*` models.

**antigravity tool-schema sanitization** (`src/gemini/schema_clean.rs`, ported
from CLIProxyAPI's antigravity executor `buildRequest` — logic that lives outside
the translator and is easy to miss): cloudcode-pa reads tool schemas from
`functionDeclarations[].parameters`, **not** `parametersJsonSchema`, and rejects
unsupported JSON-Schema keywords. So for antigravity we rename
`parametersJsonSchema`→`parameters` and clean each schema —
`CleanJSONSchemaForAntigravity` for `claude`/`gemini-3-pro`/`gemini-3.1-pro`
(strips `$schema`/`$ref`/`additionalProperties`/`format`/`exclusiveMinimum`/… ,
flattens `anyOf`/`oneOf`/`allOf`/`type:[x,null]`, coerces `enum`→strings, and
injects a placeholder required prop into empty object schemas for VALIDATED
mode), `CleanJSONSchemaForGemini` otherwise. The Gemini cleaner keeps
`minLength`/`maxLength`/`pattern`/`minItems`/`maxItems`, and tool-parameter and
`responseSchema` types are then uppercased (`OBJECT`, `STRING`, …). Skipping the
cleaning yields
`tools.0.custom.input_schema: Field required` from the Vertex Anthropic backend.
The **gemini-cli** provider needs none of this — it accepts `parametersJsonSchema`
raw.

Responses arrive wrapped as `{"response":{…}}`; we unwrap `.response`
(non-stream) or rewrite each `data: {"response":{…}}` SSE line to `data: {…}`
(stream) before returning native Gemini to the client.

Per-provider headers (hardcoded to match the real clients, `src/gemini/provider.rs`):
gemini-cli sends `User-Agent: GeminiCLI-tui/0.47.0/<model> (<os>; <arch>; terminal)
google-api-nodejs-client/9.15.1` (the `<model>` segment is per-request; model-less
calls like the listing/login fall back to `gemini-2.5-pro`, gemini-cli's default) plus
`X-Goog-Api-Client: gl-node/25.8.2`. antigravity sends a fixed literal
`User-Agent: antigravity/cli/1.6.4 (aidev_client; os_type=darwin; arch=arm64; cl=1051926885; auth_method=consumer; datacollection_opt_in=false; telemetry_force_disabled=true)`
(plus `Content-Encoding: gzip` on bodies >= 1024 bytes and only reqwest's default `Accept: */*`;
`:loadCodeAssist` / `:onboardUser` omit `auth_method=consumer` and send
`X-Aicode-Account-Track: consumer`). These are plain constants/one small builder — there is no
version config knob (version and format change together, so a hand-assembled string
would only drift).

## Credentials

Discovered from (read order) `~/.config/claude-proxy/auths/` then
`~/.cli-proxy-api/` — so credential files written by CLIProxyAPI work
unchanged. Override/extend with `[settings] auth_dirs`. Files are dispatched on
their top-level `type`:

- `type:"gemini"` → `gemini-<email>-<project>.json`:
  `{token:{access_token,token_type,refresh_token,expiry,expires_in,scopes,token_uri,client_id,client_secret,universe_domain},project_id,email,auto,checked,type}`.
  `login gemini` writes the full OAuth client metadata (`client_id`/`client_secret`/`token_uri`/`scopes`) into `token` so CLIProxyAPI-compatible clients, which refresh via the standard google-auth flow, can refresh after expiry. claude-proxy itself only reads `token.{access_token,refresh_token,expiry}` and refreshes via its own constants, so it ignores the rest.
- `type:"antigravity"` → `antigravity-<email>.json`:
  `{type,access_token,refresh_token,expires_in,timestamp,expired,email,project_id}`

Access tokens are refreshed ~60s before expiry against
`https://oauth2.googleapis.com/token` (provider-specific client ID/secret) and
written back to the source file. Like `reauth.rs`, refresh uses a `no_proxy()`
client so it never loops back through the proxy.

## Login

```bash
claude-proxy login gemini [--project <id>] [--no-browser]  # Google / gemini-cli (callback :8085)
claude-proxy login antigravity [--no-browser]              # antigravity (callback :51121)
claude-proxy login vertex [--no-browser]                   # Google Cloud / vertex provider (callback :8085)
```

Each opens a browser consent flow (or prompts for manual code/URL pasting), exchanges the code, fetches the account email, and saves the credentials:
- **`gemini`** and **`antigravity`**: Resolves the Cloud project via `loadCodeAssist` (falling back to `onboardUser`), and writes the credential file into `~/.config/claude-proxy/auths/`.
- **`vertex`**: Generates Google Application Default Credentials (ADC) and writes them to the standard gcloud ADC path `~/.config/gcloud/application_default_credentials.json` as `authorized_user`. This proactively registers your local environment for the Vertex AI provider.

### `--no-browser` Mode

If you are running the proxy on a headless server or over SSH, use the `--no-browser` flag:
- **`gemini`**: Uses Google's out-of-band (OOB) auth flow with PKCE, directing you to `https://codeassist.google.com/authcode`. Copy the clean authorization code from that page and paste it into the terminal.
- **`antigravity`** / **`vertex`**: Google and Antigravity clients do not have an OOB page. The proxy will output the authorization URL using their registered localhost redirect URI, but will run **no server**. Open the URL in your local browser, authorize, and the browser will show a 'Connection Error' (since no local server is listening). Copy the full failed URL (containing `?code=...`) from your browser's address bar and paste it into the terminal; the proxy will parse and exchange the code.

The default (no flag) browser flow opens a browser consent flow and binds a temporary loopback callback listener on localhost. The callback ports/paths match the OAuth clients' registered redirect URIs; the redirect host is `localhost` on the preferred port. If the preferred port is already in use (e.g. CLIProxyAPI or a prior login is holding it), `bind_callback` falls back to an OS-assigned port **and** switches the redirect host to the `127.0.0.1` literal — Google's loopback flow only reliably accepts an arbitrary, unregistered port for an IP-literal host. (For `vertex`, it binds to an ephemeral port `0` and redirects to `http://127.0.0.1:{bound_port}`).

## Config

```toml
[settings]
# Defaults to ["~/.config/claude-proxy/auths", "~/.cli-proxy-api"] when omitted.
auth_dirs = ["~/.config/claude-proxy/auths", "~/.cli-proxy-api"]
# Custom model catalog for the /v1beta/models listing (per-provider fallback when a
# provider has no live-fetched models).
models_file = "~/.config/claude-proxy/models.json"
```

### More than one antigravity account

`login antigravity` writes `antigravity-<email>.json`, so a second login adds a file rather than replacing the first. Which one serves `antigravity/*` is chosen by `[antigravity] account_email`:

```toml
[antigravity]
account_email = "you@example.com"
```

With one credential on disk it is not needed. With several and no `account_email`, the request is refused with a 401 naming the accounts found, because the credential scan is an unsorted directory walk (`creds::select_account`, `Choice::Email`) and picking by position would spend a different account from one run to the next. A configured email that no credential has is refused the same way, never substituted. One login stored in both auth dirs counts as one account, not two, and the earlier dir's file is used. It applies to every surface that serves `antigravity/*` (`/v1beta`, `/v1/messages`, `/v1/chat/completions`) and to the antigravity half of `GET /v1beta/models`, where a refusal is logged as a warning and that half falls back like any failed fetch instead of failing the listing. To rotate across multiple `antigravity` accounts on `429`/`401`/`403` instead of pinning one, configure `[[antigravity.accounts]]` below (when non-empty, `account_email` is ignored). `gemini-cli` takes the first credential found (`Choice::First`) unless `[[gemini_cli.accounts]]` is configured below. `aicode` is separate: its seat is `[aicode] account_email` (or `[[aicode.accounts]]` for sticky rotation) and its listing `[aicode.models] account_email`.

### Sticky rotation for `gemini-cli`, `antigravity`, and `aicode`

Configure ordered `(email, project)` sequences under `[[gemini_cli.accounts]]`, `[[antigravity.accounts]]`, or `[[aicode.accounts]]`. Each provider keeps its own in-memory sticky ring cursor (`creds::SeatCursor`, `Mutex` pairing the monotonic ticket and per-slot request count): requests start at slot `0`, stay on the active slot across requests, and advance to `(idx + 1) % len` on HTTP `429`, `401`, or `403` (or a slot credential, refresh, or licence failure when `len > 1`). You can also set `max_requests_per_slot` under `[gemini_cli]`, `[antigravity]`, or `[aicode]` to rotate after that many completed non-rotatable generation requests on the active slot (omitted or `0` disables it; `GET /v1beta/models` and `countTokens` are excluded, transport failures are not charged, any advance resets the count atomically, counts are in-memory only, and `len <= 1` is a no-op). Concurrent failures on the same slot advance once instead of double-skipping, and one that arrives after the ring has come back round to that slot is ignored. A single request tries each slot at most once, and any response other than `429`/`401`/`403` ends the walk and is returned. When every slot has been tried without one, the last `429`/`401`/`403` response is returned, even if later slots failed before sending; with no such response, the last pre-send error is. A transport failure (no HTTP response) isn't charged to a slot: it returns at once as a `502`, with no rotation, no `slot-failure` line and no slot context. Every failing slot emits a `WARN` line containing `slot-failure provider=<p> slot=X/Y account=<email> project=<proj>` (with `stage=auth|licence|onboard|disabled` before send, or `status=<code> model=<m>` on upstream failure); `/v1/messages` and `/v1/chat/completions` include `(slot=X/Y account=... project=...)` in upstream error messages, while `/v1beta` keeps Google's raw error JSON untouched.

```toml
[gemini_cli]
# optional: max_requests_per_slot = 100

[[gemini_cli.accounts]]
email = "first@example.com"
project = "my-gcp-project-a"

[[gemini_cli.accounts]]
email = "first@example.com"
project = "my-gcp-project-b" # overrides project_id in memory only; disk file untouched

[[gemini_cli.accounts]]
email = "second@example.com" # project omitted -> uses stored project_id

[antigravity]
# optional: max_requests_per_slot = 100

[[antigravity.accounts]]
email = "ag-first@example.com"
# optional: project = "my-gcp-project"

[[antigravity.accounts]]
email = "ag-second@example.com"
```

When `[[gemini_cli.accounts]]` or `[[antigravity.accounts]]` is non-empty, only the listed slots are used across `/v1beta`, `/v1/messages`, `/v1/chat/completions`, and `GET /v1beta/models`; a list where no entry is usable (empty `email`, invalid `project`) stops startup rather than falling back to automatic selection; a `project` override applies in memory only and skips `lazy_onboard` without modifying the credential file. `[[aicode.accounts]]` accepts optional `project`, `region`, and `user_tier` per entry, keeps its own independent cursor, and rotates both generation and borrowed `countTokens` requests. When non-empty it replaces the flat `[aicode]` `account_email`/`project`/`region`/`user_tier`: a slot inherits none of them, and what it omits is discovered. (When `[aicode.models]` is unset, the listing uses the first configured seat.)

Client `User-Agent`s are hardcoded to match the real clients (gemini-cli embeds the
per-request model; antigravity is a fixed literal) — there is no version knob, since the
version and string format change together and a hand-assembled value would only drift.

There is no model→provider mapping to configure for `/v1beta` — routing there is
purely by the `<provider>/` prefix on the requested model. The Anthropic surface
below additionally supports an opt-in exact-string model map.

## `aicode/` — the Antigravity coding plan on a Gemini Enterprise licence

A fourth provider (`src/gemini/aicode.rs`) on a **different upstream** from the
`antigravity` one next door, despite sharing its client identity. Both *are*
Antigravity — what differs is the entitlement behind them: consumer OAuth quota
for one, a Gemini Enterprise licence for the other. There is no separate
"AntiGravity team" plan.

| | `antigravity` | `aicode` |
| --- | --- | --- |
| host | `daily-cloudcode-pa.googleapis.com` | `businessaicode.googleapis.com`, or `businessaicode.<location>.rep.googleapis.com` |
| path | `/v1internal:streamGenerateContent` | `/v1beta/projects/<p>/locations/<l>:streamGenerateContent` |
| body | `{project, model, request:{…}}` envelope | **flat, field-allowlisted** native Gemini |
| model selector | `model` | `aicode.experience` — there is no `model` field |
| licence | consumer OAuth quota | Gemini Enterprise seat; `entitlement.userTier` mandatory |
| UA | `antigravity/cli/1.6.4 (… cl=1051926885; auth_method=consumer; datacollection_opt_in=false; telemetry_force_disabled=true)` | `antigravity/cli/1.6.4 (… cl=1051926885; auth_method=gcp; datacollection_opt_in=false; telemetry_force_disabled=true)` |

### Three identities, only one of them a credential

1. **account** — a stored `gemini-cli` credential, borrowed (this provider has
   no login of its own) and selected by `account_email`. Nothing else can
   supply it: the licence is invisible from the credential file, and a
   credential's `project_id` is a Code Assist project that need not equal the
   licence project.
2. **licence project + location + tier** — discovered together from
   `GET businessaicode…/v1beta:fetchLicenses`, config overriding any field.
   They travel as a set because the location lands in the *hostname*: `global`
   uses the bare host, anything else `<loc>.rep`, and a regional licence sent
   to the global host is a 403, not a redirect. The location is charset-checked
   (`[A-Za-z0-9-]+`) before it can reshape an authority — the check that matters
   is on the *discovered* value, since nobody typed it.
3. **experience** — the part after `aicode/`, forwarded verbatim.

### Where the region comes from

From the licence record, never from a credential. `:fetchLicenses` returns one record per licence the account holds, each a (project, tier, location) triple, and `[aicode] project` selects the record (two licences and no `project` is an error, not a guess). The location then lands in the hostname for generation and in the body for the listing. A credential's `project_id` plays no part: it is read only as a candidate billing handle for the `:fetchLicenses` call itself, whichever credential sends that call: the seat's `gemini-cli` one, or, with `[aicode.models]`, that account's `antigravity` one. So editing `project_id` in a credential file cannot move the region.

To switch region, point `[aicode] project` at the other licence's project; the location follows from its record. Overriding `region` without its project sends a mismatched triple, which the server refuses (`The selected license is not valid`), because it validates the triple as a whole. Config is read at startup and the discovery result is cached per process, so a change takes a restart.

### The `x-goog-user-project` twist

The real client sends **no** such header, and that is load-bearing for it: the
`serviceusage.services.use` check `:fetchLicenses` is known for is enforced
against whatever project the header names, so sending it invites the failure
that omitting it avoids. We ride gemini-cli's **public** OAuth client, so a bare
call is billed to that client's own project and comes back
403 `SERVICE_DISABLED` (verified). `fetch_licences` therefore retries with
candidate projects in order — config `project`, then the credential's own
`project_id` — each being a billing handle *for that one metadata GET*, never
the licence, sending the `auth_method`-less UA and `X-Aicode-Account-Track: business`. Generate and `:fetchConfig` calls always send the header, set to the licence project.

### Body allowlist

`gemini_to_aicode` runs the shared `build_envelope` (role normalization,
`systemInstruction` rename, tool-response grouping, the
[thought-signature rule](#requestresponse-transform) that keeps a client's
signature and gives an unsigned call the sentinel, empty-part filtering) and
then keeps only `contents`, `systemInstruction`,
`tools`, `toolConfig`, `generationConfig`, `labels` and `continuationToken`,
adding `aicode.experience` and `entitlement.userTier`. `project`, `model` and
`safetySettings` fall out by construction — the API rejects unknown names
outright, so this is an allowlist rather than a list of things to delete. The
first six come from captured client traffic. `continuationToken` is Gemini 4
[long decode](https://ai.google.dev/gemini-api/docs/long-decode?generate-content=true)'s
next-hop field, taken from Google's docs. `businessaicode` doesn't take it yet:
on 2026-12-20 both `v1beta` and `v1alpha` answered a made-up token with
`400 Unknown name "continuationToken": Cannot find field` (`v1beta1` and `v1`
don't exist there). It stays listed so continuation works once Google adds it,
and until then a client that sends a token gets that 400 instead of a silent
drop. Tool schemas are renamed
`parametersJsonSchema` → `parameters`, cleaned (`minLength`/`maxLength`/`pattern`/`minItems`/`maxItems` kept for Gemini experiences), and given uppercase protobuf `type` names (`OBJECT`, `STRING`, ...; `responseJsonSchema` stays lowercase). `systemInstruction` defaults `role` to `"user"`. Request bodies >= 1024 bytes are sent with `Content-Encoding: gzip`, and no `Accept` is set, so only reqwest's default `*/*` goes out (`Accept-Encoding: gzip` stays off because reqwest response gzip isn't enabled).

`X-Aicode-Trajectory-Id` and `X-Aicode-Conversation-Id` are deterministic UUIDs derived from the first user message (its first text, or all its parts when it has none; SHA-256, namespaced separately), so a multi-turn conversation groups as one session; `X-Aicode-Request-Id` is `<trajectory>-<n>` and `X-Aicode-Prompt-Id` is a fresh 32-char lowercase hex UUID per request. `labels` defaults `cascade_id`, `root_cascade_id`, `last_step_index` (count of `model` turns), `trajectory_source` (`"cortex_trajectory_source_cli"`), `used_claude`/`used_claude_conservative`/`used_non_gemini_model` (`"false"`), and `model_enum` (lowercased `surfaceConfig.clientModelEnumName` from a best-effort cached `GET :fetchConfig?entitlement.userTier=<tier>`; `403`/`404` cache an empty map, while `401` and transient errors are retried; the GET gives up after 5 s and takes no discovery lock, so a hung one delays each seat tried by at most that much). `thinkingLevel` is uppercased and clamped against `:fetchConfig`'s `supportedThinkingLevels` when available (and `/v1/messages` allows `xhigh`/`max` -> `xhigh` on `helium`/`neon`/`hydrogen` and `minimal` on `helium`/`flash-lite`/`3.6-flash`).

### Thinking eats `max_tokens`

The experiences think by default, and thinking tokens count against the
client's `max_tokens`. A small budget therefore comes back `stop_reason:
max_tokens` with **empty** content (observed: `max_tokens: 32` → 32 output
tokens, none of them text). We forward the client's `generationConfig` /
`thinking` as sent and never invent one — same stance as the Claude-OAuth
surface's semantic fields — so the fix is a realistic `max_tokens`, or an
explicit `thinkingConfig` from the caller.

### countTokens

`businessaicode` has no such action. `aicode` countTokens is served by
**gemini-cli's** `v1internal:countTokens` on the same credential —
`strip_for_count_tokens` removes `model` and `project`, so the experience name
never reaches the wire and no licence is spent.

### The listing is the seat's catalogue, fetched with the antigravity credential

`GET /v1beta/models` fetches the experience list live, with the call the real Antigravity client makes: `POST cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels` with `{"project", "entitlement": {"userTier"}, "location"}`. The three values are the same licence triple generation uses, so the listing resolves its target the same way (`aicode::resolve_target`, which `aicode::resolve` also uses). It skips generation's gemini-cli token, though: that credential is refreshed only if `:fetchLicenses` has to run. An earlier version of this page concluded the catalogue was unreachable with any durable credential. It is reachable, and the trap is that the body, not the token, selects the catalogue: `{"project"}` alone gets the consumer one from any token, so the seat's list looks like it needs a different identity when it only needs a different body.

What decides the answer, each measured against the real account:

| request | answer |
| --- | --- |
| the seat holder's `antigravity` credential, full body, `auth_method=gcp` User-Agent | 200, the seat's catalogue (17 models) |
| the same, body `{"project"}` only, or an empty body | 200, the 33-model **consumer** catalogue |
| the same, antigravity's consumer User-Agent (`auth_method=consumer`) | 200, a different 11-model list |
| the same, no User-Agent | 403 `The caller does not have permission` |
| the same, a project the account holds no licence for | 403 `Permission denied on resource project` |
| the same, a tier the account does not hold, or a location that is not that project's (the `us` project with `global`) | 403 `The selected license is not valid` |
| the same, `location` missing | 500 `Unknown Error` |
| the same, `project` missing | 400 `Invalid resource field value in the request` |
| the borrowed `gemini-cli` credential, any body, either host, either client's User-Agent | 403 `The caller does not have permission` |
| the same, with `x-goog-user-project` set to the licence project | 403 `Cloud Code Private API has not been used in project … or it is disabled` |
| the borrowed `gemini-cli` credential on `:retrieveUserQuotaSummary` (which returns the same picker), body `{"project"}`, either User-Agent | 403 `The caller does not have permission` |
| the borrowed `gemini-cli` credential on `:retrieveUserQuota` | 200, but a different list: gemini-cli's own models (what `gemini-cli/` lists), not the seat's experiences |

So three things have to line up. The credential is the seat holder's **antigravity** one, not the `gemini-cli` one that aicode generates with (same account, found by email and never "the only one", because another account would be refused anyway). The User-Agent is the `auth_method=gcp` one aicode sends on generation. The body is the licence triple from `:fetchLicenses` and nothing else, with no `x-goog-user-project`. No workforce token is involved, but the OAuth client counts as well as the licence: with everything else equal, the same account's `gemini-cli` token is refused (the `gemini-cli` rows above). The server validates the triple against the caller's licence.

What is listed is what Antigravity's picker shows: the `agentModelSorts` groups (11 ids, "Recommended"), in Google's order, which `retrieveUserQuotaSummary` returns too. The other entries of `models` are helper roles (web search, commit messages, image generation) and legacy aliases that the client never lists. A response with no picker lists everything, sorted by id. Each entry's description is `Backend model: <vertexModelId>`, and its limits are `maxTokens` / `maxOutputTokens`.

The list is the entitlement, not regional availability. It is identical for the `global` and the `us` licence, and it includes `gemini-3.1-pro-low` and `-high`, which generation on a `us` licence refuses (`404 Model gemini-3.1-pro-preview is not available in us region`). Antigravity itself shows that model and fails on it the same way, so we list it too, to match Google's picker.

A failed fetch (a refused call, an empty answer) logs a warning with the reason and falls back to `[settings] models_file` under an `"aicode"` key; the warning names that file, or says none is set. A seat holder with no antigravity credential falls back the same way but is logged at debug, since that is the normal state for anyone who only ran `login gemini`. Either way this is cosmetic: routing is prefix-based, so an experience absent from the listing still works when named.

### Config

```toml
[aicode]
account_email = "<seat-holder>"     # which stored gemini cred; the only field nothing else supplies
# project     = "…"                 # override / disambiguate an account holding several licences
# region      = "us"                # override; else from :fetchLicenses
# user_tier   = "gcp-ge-plus-tier"  # override; else from :fetchLicenses
```

`account_email` is needed only when credentials for more than one account are on disk; with several and none named, the request is refused rather than guessed. One login stored in both auth dirs counts as one account, and the earlier dir's file is borrowed (`creds::distinct_accounts`, shared with the antigravity selector).

The `GET /v1beta/models` listing is fetched live (see above), and it needs an `antigravity` credential, which generation does not (`claude-proxy login antigravity`). By default that is the seat holder's, the same account as `account_email`. `[settings] models_file` with an `"aicode"` key is only the fallback for when that fetch fails, exactly like the other providers. `[aicode]` also makes the provider "available" for the listing, since it has no credential of its own to discover.

#### `[aicode.models]`: list from a different account or licence

```toml
[aicode.models]
account_email = "<whoever>"   # required: which stored antigravity cred fetches the list
# project     = "…"           # which of that account's licences; discovered when it holds exactly one
# region      = "us"          # with project and user_tier all set, :fetchLicenses is skipped
# user_tier   = "gcp-ge-plus-tier"
```

The listing needs nothing generation does, so it can be pointed at any account that holds a licence, which need not be the seat generation borrows. With the table set, the seat holder is never consulted (a machine with no `gemini-cli` credential can still list), the named account's antigravity credential sends the call, and the licence triple is resolved for *that* account, because the server validates the triple against the caller (the rows above). `:fetchLicenses` works with the antigravity token, so `project` alone is enough, and that one refreshed token serves both discovery and the catalogue call. The licence cache is keyed by account and configured project: a different selection never reuses the seat's licence, even on the same account, while an identical one shares the entry, which holds the same licence either way. A missing credential for that account is logged at warn rather than debug, since the table names it on purpose. The listing then shows that account's catalogue, which can differ from the seat's if their tiers differ; routing is by prefix, so generation is unaffected.

No `[aicode]` → the provider is off and `aicode/*` 404s; nothing else changes.
Errors distinguish what the upstream's own 403 never does — it returns the same
*"The selected license is not valid"* string for a wrong region, a wrong tier
**and** a wrong account — so failures log the whole resolved set, including the
credential email, which is the one value the operator did not type.

## Pipeline placement

Gemini routing sits **right after Map Local** and before OAuth/heat-up/dedup in
both request paths, so a `[[map_local]]` rule on a `/v1beta` URL still wins, but
otherwise Gemini requests bypass the OAuth-token cache and dedup machinery
(which are specific to the `claude` CLI's traffic). See
[architecture.md](architecture.md).

## Anthropic Messages API (`/v1/messages`)

The proxy also serves the **Anthropic Messages API** over the *same* upstreams,
so any Anthropic-API client (Claude Code via `ANTHROPIC_BASE_URL`, the Anthropic
SDK) can drive Gemini/antigravity/aicode models — including antigravity's
`claude-*` models.

**Endpoints:** `POST /v1/messages` (honors `"stream": true`) and
`POST /v1/messages/count_tokens` (→ `{"input_tokens": N}`).

**Routing:** the **body's `model`** carries the provider prefix
(`gemini-cli/<model>`, `antigravity/<model>`, `aicode/<experience>`) — same
`split_model` router as `/v1beta` — **or** is an exact match in the optional
`[anthropic_model_map]`
config, resolved by `anthropic::resolve_provider_model`. This applies uniformly
to both transports below. A model that's neither prefixed nor mapped returns a
`not_found_error` envelope in origin mode.

**Model map (`[anthropic_model_map]`, opt-in):** lets a real, unprefixed
Anthropic model name (e.g. `claude-sonnet-5` — exactly what the real `claude`
CLI sends) be redirected to a provider-prefixed target, for cost/quota reasons
— this is the feature's whole point: redirecting the real `claude` CLI's MITM'd
traffic for specific models without it ever knowing. Empty by default, so it
changes nothing unless configured:

```toml
[anthropic_model_map]
"claude-sonnet-5" = "gemini-cli/gemini-3.5-flash"
```

Key = exact `model` string as sent by the client; value = a normal
provider-prefixed model, same shape used everywhere else. A redirected request
logs `Anthropic model map: <from> -> <provider>/<model>` so it's visible which
traffic is being silently rerouted. The response's `model` field shows the real
upstream model (whatever Gemini reports back), same as ordinary provider-
prefixed routing — it does not echo the client's originally-requested string.

**Duplicate collapsing:** byte-identical concurrent `/v1/messages` requests
result in **one** provider generation, on both transports — the routed path
registers in the shared request-dedup map itself, since its early return in
`handle_intercepted_request` jumps over the generic dedup block. This matters
because Claude Code fires its session-title request twice, ~0.2–2 ms apart, on
the first message of every session; before this, enabling the model map doubled
the cost of that request (passthrough traffic had always been deduped, which is
what hid the double-fire). See
[request-dedup.md § Routed-path dedup](request-dedup.md#routed-path-dedup).

**Transports:**
- **Origin** — plain HTTP at `127.0.0.1:7777` (`ANTHROPIC_BASE_URL=http://127.0.0.1:7777`); no CA needed.
- **MITM** — intercept `api.anthropic.com`, **gated on the model being routable**
  (`anthropic::routed_provider`: a provider prefix, or a `[anthropic_model_map]`
  match). Everything else falls through to the real Anthropic API, so
  the normal `claude` CLI keeps working. This gate is the reason MITM of
  `api.anthropic.com` is safe (unlike Gemini, the `claude` CLI's real traffic
  uses this host) — the model map is a deliberate, narrow, exact-match exception
  to it, off by default, and this is the transport it's designed for.

  Two rewrites apply on the fall-through, both called in
  `proxy::handle_intercepted_request` and both healing session transcripts that
  the gemini→claude translation poisoned. Claude Code stores whatever content
  blocks it received in the transcript and resends them on every later turn, so
  once the session switches back to a real Claude model the real API rejects
  the whole request — permanently, for that session — until the poison is
  stripped.

  - `anthropic::scrub_empty_text_blocks`: empty `{"type":"text","text":""}`
    blocks are stripped from **assistant** messages. An earlier `ClaudeStream`
    bug turned Gemini's empty-`text` parts (emitted just before a
    `functionCall`, carrying only a `thoughtSignature`) into empty text content
    blocks; the real API rejects those with `messages: text content blocks must
    be non-empty`.
  - `anthropic::scrub_unsigned_thinking_blocks`: `thinking` blocks with an
    empty or missing `signature` are stripped from **assistant** messages. We
    emit Gemini's `thought` parts as Anthropic `thinking` blocks but have no
    signature to attach (Gemini's thought signatures aren't Anthropic's, and
    only Anthropic can mint one), so Claude Code stores `"signature": ""` and
    the real API rejects it with ``messages.N.content.M: Invalid `signature` in
    `thinking` block``. There is nothing to salvage — no value would validate —
    so dropping the block is the only shape the API accepts. Genuine Anthropic
    thinking blocks carry a non-empty signature and are kept, even when their
    `thinking` text is empty. Caveat: if the poisoned turn holds the *lastmost*
    `tool_use`, the API separately demands that turn start with a thinking
    block, so that one request fails either way — dropping just changes which
    400; continuing the session heals it.

  Both are deliberately inert for healthy traffic: a cheap substring pre-check
  (`has_string_value`, whitespace tolerant — `"text":""` for the text scrubber,
  `"type":"thinking"` for the thinking one, which has to catch the
  *missing*-signature shape we actually emit and so can't key on
  `"signature":""`) skips the JSON parse entirely, only assistant blocks are touched
  (never user turns), a message whose content is *only* such a block is left
  alone (an empty `content` array is a different 400), and the body is
  re-serialized only when a block was actually removed — otherwise the original
  bytes are forwarded byte-identical.

**Translation (`anthropic.rs` + `anthropic_translate.rs`):** rather than write
direct claude→provider translators, the Anthropic body is translated to a
**native-Gemini** body (`claude_to_gemini`) and fed through the *exact* Gemini
path above (envelope build → `provider::send_request` → `.response` unwrap); the
Gemini reply is translated back to Anthropic (`gemini_to_claude_nonstream`, or
the `ClaudeStream` SSE state machine for streaming). So the only Anthropic-
specific code is the Anthropic↔Gemini boundary. Ported from CLIProxyAPI
`internal/translator/gemini/claude/` + `internal/util`:

- **Request:** `system`/`messages` → `system_instruction`/`contents`;
  `tool_use`→`functionCall`, `tool_result`→`functionResponse` (the `tool_use.id`
  / `tool_use_id` is preserved on `functionCall.id`/`functionResponse.id` — the
  antigravity→Anthropic round-trip needs it to rebuild `tool_use.id`, which Vertex
  requires), `image`/`document`(base64)
  →`inline_data`; `tools[].input_schema`→`parametersJsonSchema`; `tool_choice`
  →`toolConfig.functionCallingConfig`;
  `thinking`/`temperature`/`top_p`/`top_k`/`max_tokens` →`generationConfig`
  (`max_tokens`→`maxOutputTokens` — required so the `-thinking` models satisfy the
  backend's `max_tokens > thinking.budget_tokens` rule; antigravity non-claude
  models drop it again). Tool names are sanitized to Gemini's charset; the
  existing `build_envelope` then runs role-normalization + `fix_cli_tool_response`
  grouping + thought-signature injection + default safety.
- **Media inside `tool_result`:** a `tool_result` whose `content` is an array of
  blocks splits two ways — text collapses into `functionResponse.response.result`
  (it stays the tool's bound output), and any block with a base64 `source`
  (`image`, `document`) becomes an `inlineData` entry in
  `functionResponse.parts`, preserving relative order. `base64_source_to_inline_data`
  is purely mime-driven, so it needs no per-type knowledge; `application/pdf` is
  live-probed as working in both positions (as a `functionResponse.parts` entry and
  as a plain content part), billed as `IMAGE`-modality prompt tokens, i.e. genuinely
  ingested rather than ignored.
- **Untranslatable blocks are kept, minus the payload.** A block that can't become
  an `inlineData` part — a `url`-source image, an unrecognized type — is stringified
  into `result` rather than dropped, so the tool's output never silently vanishes.
  `fallback_block_text` first replaces any base64 `source.data` with a
  `<N chars of base64 elided>` marker: as escaped text the payload is unreadable to
  the model anyway, while a multi-megabyte document would inflate the upstream
  request roughly 1:1 (base64 needs no JSON escaping). Everything usable — `type`,
  `media_type`, `url`, sibling fields — survives. A block with no base64 payload
  (the common case) is stringified unchanged.
- **Response:** Gemini `parts` → Anthropic `text`/`thinking`/`tool_use` blocks
  (streaming opens/continues/closes `content_block_*` events, ending with
  `message_delta` + `message_stop`); `finishReason`→`stop_reason`; usage mapped.
  Tool names are restored to the exact client-facing name and `tool_use.id`s are
  sanitized to `^[a-zA-Z0-9_-]+$`.

Streaming reuses the one disconnect-safe `provider::stream_sse` pump.

## Not implemented (deferred)

Daily/sandbox base-URL fallback, multi-account round-robin, thinking-suffix
parsing, and the OpenAI-compatible inbound endpoint. For the Anthropic surface
specifically: the dedicated `antigravity/claude` signature-validation path
(claude-on-antigravity rides the gemini envelope + `VALIDATED` toolConfig tweak +
the schema sanitization above), `stop_sequences` mapping,
prompt-cache fields, `ping` events, and mid-stream upstream-error → Anthropic
error event. For `aicode`: multi-licence support (one `[aicode]` table, one
seat), a persisted discovery cache (it is per-process, one GET per start), and
region probing — unlike the tier's two values the region space is unbounded, so
guessing would not be discovery. (JSON-schema sanitization for antigravity **is** implemented — see
the transform section.)
