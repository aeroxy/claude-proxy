# Claude subscription passthrough (`[claude_oauth]`)

Serves `POST /v1/messages` (+ `/v1/messages/count_tokens`) against the **real**
Anthropic API using the Claude Code OAuth credential from the macOS Keychain, so
any Anthropic-API client can drive your Claude subscription without an
`sk-ant-api…` billing key.

Unlike the Gemini surfaces this does **no format translation** — Anthropic in,
Anthropic out, a near-pure pipe like [the OpenAI aggregator](../src/openai/mod.rs).
The work is entirely in the two layers beside it: reading/refreshing the
credential, and shaping the request so Anthropic accepts an OAuth credential for
inference.

| File | Responsibility |
| --- | --- |
| [src/claude_oauth/mod.rs](../src/claude_oauth/mod.rs) | Routing gate (`routes`), upstream POST, 401-retry, buffered + SSE passthrough, Anthropic error envelope |
| [src/claude_oauth/creds.rs](../src/claude_oauth/creds.rs) | Keychain/file read, expiry check, refresh, merged write-back |
| [src/claude_oauth/disguise.rs](../src/claude_oauth/disguise.rs) | All request shaping — pure functions, unit-tested |
| [src/claude_oauth/voice.rs](../src/claude_oauth/voice.rs) | The voice dictation WebSocket: path, query defaults, handshake headers, 401-retry |

## Credentials

A configured `[claude_oauth] oauth_token` (a long-lived token from
`claude setup-token`) replaces everything below: `creds::ensure_fresh` returns it
as-is, neither store is read, and nothing is refreshed or written back, since it
comes with no refresh token. A `401` on it is final. The retry path refuses it
with a `401 authentication_error` naming `oauth_token` instead of falling back to
the Keychain, which would quietly spend a different account than the one the
config names. Two side effects: the startup log can't name the subscription, and
`metadata.user_id` carries no `account_uuid`, which is only learned from a
refresh (omitted, never faked). A blank value is treated as unset; one that
can't be a header value (a stray control character) gets the same `401` naming
`oauth_token`, instead of the `502` a reqwest builder error would become.

Without it, read in this order:

1. **macOS Keychain** — generic password, service `Claude Code-credentials`,
   account `$USER`. Read through the `security` CLI (no new dependency, no
   code-signing entanglement). Because the Keychain ACL is attached to Apple's `security` binary
   rather than to ours, this does **not** raise an authorization prompt in
   practice.
2. **`~/.claude/.credentials.json`** — same JSON shape, for machines without a
   Keychain.

Each source is parsed on its own, so the second gets a turn whenever the first is
*unusable* and not merely absent — malformed JSON, no `claudeAiOauth`, or a token
pair that's empty on both sides. A stale Keychain item left by an older sign-in
would otherwise shadow a perfectly good file credential with no recourse but
deleting the item by hand.

```json
{ "claudeAiOauth": { "accessToken": "sk-ant-oat01-…", "refreshToken": "sk-ant-ort01-…",
                     "expiresAt": 1785855177569, "scopes": ["user:inference", …],
                     "subscriptionType": "team" } }
```

Refresh: `POST https://platform.claude.com/v1/oauth/token` with
`grant_type=refresh_token` and Claude Code's public `client_id`, 60s before the
stored expiry — or immediately, once, when the API answers 401 on a token we
believed was good (the real CLI refreshing can rotate ours out from under us).

Three invariants carried over from the rest of the codebase:

- **The refresh POST uses a `no_proxy()` client.** A configured `upstream_proxy`
  may be us; a proxied token exchange would loop. (The *upstream* `/v1/messages`
  POST deliberately reuses the shared proxy client, so `upstream_proxy` chaining
  through Proxyman keeps working — `api.anthropic.com` isn't us, so it can't loop.)
- **Refreshes are serialized process-wide** and re-read the source after taking
  the lock, so concurrent requests don't each fire a POST and race the write-back.
- **Write-back merges.** The Keychain item also holds `mcpOAuth`,
  `pluginSecrets`, and `organizationUuid`, all owned by the real CLI, and
  unknown keys inside `claudeAiOauth` itself. Only the three token fields are
  replaced. `write_back = false` keeps refreshed tokens in memory, at the cost of
  eventually invalidating the real Claude Code login — Anthropic rotates the
  refresh token, and only one holder can win. That in-memory copy holds the
  **rotated refresh token** too, and is overlaid onto the stored credential
  whenever its expiry is the later of the two — without it, `write_back = false`
  would re-read the untouched store on every request and POST a refresh token
  already spent (`invalid_grant` on everything after the first refresh). Ordering
  by expiry is also what lets a refresh the real CLI landed *after* ours win,
  since that rotation spent the token we cached.

  Expiry is a proxy for recency, not a version number: it assumes a constant
  `expires_in`, so a same-millisecond race with the CLI, a backwards clock step,
  or a later refresh handed a shorter lifetime can order the pair wrong. Keying on
  the parent token instead doesn't work — with `write_back = false` the store stays
  frozen at the token our chain started from, so "overlay while the store still
  holds my parent" would stop applying after the second refresh and re-break the
  case the cache exists for. What makes the mis-order survivable is that it isn't
  sticky: an `invalid_grant` on the cached refresh token evicts the cache, so the
  next request re-reads the store clean. It costs one failed request rather than
  wedging the process until the CLI refreshes again. Eviction is deliberately
  narrow — only a 400 `invalid_grant`, and only the token that was actually
  refused, because under `write_back = false` the cache is the only copy of the
  live refresh token and a network blip must not discard it.

When there's no token for a request, the client gets a `401` only if the credential
is missing or was refused. If the token endpoint didn't answer, or answered 5xx, 408
or 429, it's a `502` (`oauth_util::token_failure`, shared with the Cline surface):
signing in again wouldn't help, and an SDK retries a 5xx.

## Routing

| Transport | Gate |
| --- | --- |
| **Origin** (`ANTHROPIC_BASE_URL=http://127.0.0.1:7777`) | `claude-oauth/<model>`, plus plain real model names when `serve_unprefixed = true` (default) — a client pointing at us wants us to serve it |
| **MITM** of `api.anthropic.com` | **Only** `claude-oauth/<model>` |

The MITM restriction is the safety crux, identical in spirit to
[the Gemini-Anthropic gate](gemini-providers.md): an unprefixed model over MITM is
the real `claude` CLI talking to its own API with its own credential, and must
never be rerouted. Verified by `unprefixed_model_never_routes_over_mitm` and by
sending a bogus `x-api-key` through the proxy — it comes back
`invalid x-api-key` from the real API, proving our credential was never
substituted.

`routes` also never claims a model the Gemini-Anthropic surface would serve
(prefixed *or* redirected via `[anthropic_model_map]`), so adding this surface
can't change where existing traffic goes.

**Pipeline placement.** In the origin branch this is checked *before*
`gemini::anthropic::try_handle`, because that handler serves every
`/v1/messages` POST — 404-ing an unroutable model rather than declining — and
would otherwise shadow this surface entirely.

**Dedup.** Both transports register in `REQUEST_PROMISES` themselves, exactly
like the routed Gemini-Anthropic path and for the same reason: the early return
jumps over the shared dedup block, and Claude Code fires byte-identical
concurrent `/v1/messages` requests. The key also carries a digest of the
client's `anthropic-beta` lines: this surface forwards them, so the same body
sent with other betas gets its own upstream call. See
[request-dedup.md](request-dedup.md).

The key is built from the **client's** body, before the disguise — consistent
with the rest of the proxy, which also keys on the pre-compression body. The
consequence is that duplicates which differ *only* in fields the disguise
overwrites (`system`, `metadata`, `model` aliasing) don't collapse, even though
they'd produce identical upstream requests. That's the intended trade: keying on
the client's bytes keeps the key cheap and keeps a routed request from ever
colliding with a forwarded one.

**Compression is deliberately skipped** on this path. It exists to shrink tool
results for weaker providers; here the upstream *is* Anthropic, so the body
should arrive exactly as the client wrote it.

The one exception is `heal_transcript`, which runs the same two scrubs as the
unrouted fall-through (`scrub_empty_text_blocks`, `scrub_unsigned_thinking_blocks`
— see [gemini-providers.md](gemini-providers.md)) before the disguise. This
surface's upstream is the real Anthropic API, so an assistant turn poisoned by an
earlier provider-backed turn — an empty `text` block or a signature-less
`thinking` block — is rejected here exactly as it is there, and Claude Code
resends it every turn once it's in the transcript. It lives inside `try_handle`,
not at the two call sites, so neither transport can forget it; both scrubbers
pre-check on a substring and return the body untouched unless a block was
actually removed. Removing blocks the API refuses outright is a different thing
from compression rewriting content the client meant to send.

## The disguise

Anthropic only honors an OAuth credential for inference when the request looks
like Claude Code. The shaping is sorted into three tiers, and keeping them apart
is the design rule — see [src/claude_oauth/disguise.rs](../src/claude_oauth/disguise.rs).

### 1. Auth-critical — always injected

- **`system[1]`: the identity block.** `You are Claude Code, Anthropic's official
  CLI for Claude.` (or the `", running within the Claude Agent SDK."` variant
  when `entrypoint != "cli"`, so the two stay coherent).
- **`anthropic-beta: oauth-2025-04-20`.** Re-added by config validation if
  removed — without it the credential is rejected outright.
- **`authorization: Bearer <oauth token>`**, and the client's `x-api-key` is
  dropped: if present it outranks the Bearer and yields a 401.

### 2. Cosmetic — always injected, zero effect on generation

- **`system[0]`: the billing block.**
  `x-anthropic-billing-header: cc_version=<cli_version>.<fp>; cc_entrypoint=<entrypoint>; cch=<hash>; cc_prev_req=<request-id>; cc_prompt_id=<uuid>; cc_turn_origin=human; cc_prompt_index=<n>; cc_turn_index=<n>; cc_exact_input=true;`
  — an HTTP-header-shaped string the CLI carries *in the prompt*, not in a header
  (it appears nowhere in the captured header list). `cch` is a stand-in: the CLI
  writes `cch=00000` and replaces it as the request goes out, escaping every
  other `cch=` in the body so only this one is hit, with a value we can't
  reproduce (no standard hash of the serialized body matches it). Ours is a hash
  of the client's own system text, so it at least tracks the prompt; the API has
  accepted it so far. `cc_prev_req` is the upstream `request-id` of the session's
  previous `/v1/messages` call, remembered in memory per session id; on a fresh
  session (or process) there is none and the field is **omitted**, not faked —
  the same rule as `account_uuid` below. `cc_prompt_id` is what the CLI mints
  once per user prompt and repeats on every call of that turn's tool loop, so
  it's derived from the session plus the last user message that carries no
  `tool_result` block: stable across the loop, new on the next prompt.
  `<fp>` is not a build suffix: the CLI computes it per conversation as the first
  three hex chars of SHA-256 over the salt `59cf53e54c78`, the UTF-16 units at
  indices 4, 7 and 20 of the first user message's text (its string content, or
  its first `text` block that isn't a `<system-reminder>`, `0` past the end) and
  the version. Claude Code puts its reminders in front of the typed prompt in
  that message, and the CLI fingerprints the prompt. We compute it the same way,
  because a pinned captured suffix would be wrong for every other conversation.
  `cc_turn_origin` is always `human`. The CLI also has `scheduled`, `peer`,
  `system` and others, but every caller of this surface is a typed prompt.
  `cc_turn_index` counts the user turns (a typed prompt or a round of tool
  results) from 1, and `cc_prompt_index` the typed prompts among them, using the
  same test as `cc_prompt_id`. The CLI drops both when it doesn't know them, as
  after compacting a conversation, which a transcript doesn't show, so here a
  compacted conversation counts from its new start. A thread continuation leaves
  both out: it carries only the newest turn, so its position is unknown here.
  `cc_exact_input=true;` is appended unconditionally to match the 2.1.354 capture; the compiled CLI binary does not expose when it is set.
- **Neither injected block carries `cache_control`** — a real CLI puts its
  breakpoints on later blocks, and spending one here would take it from the
  client's budget of four.
- `user-agent: claude-cli/<major.minor.patch> (external, <entrypoint>)` — with
  `, agent-sdk/<agent_sdk_version>` appended before the `)` when
  `entrypoint != "cli"`, since those surfaces run the CLI through the Agent SDK —
  `x-app: cli`, `anthropic-dangerous-direct-browser-access`, the full
  `x-stainless-*` set, `x-claude-code-session-id`, `x-client-request-id`,
  `?beta=true`, and `accept: application/json` even for a stream (the SDK's
  fixed default; the API streams on the body's `stream`).
- `x-claude-code-prompt-id` — the billing block's `cc_prompt_id` again, so the
  two must match. When the client sent its own billing block (Claude Code over
  MITM), that block goes upstream as it is, so its id wins; then the client's
  own header; then the derived one.
- `x-claude-code-request-class: main` and `x-claude-1p-request-class: main` —
  the CLI's request-class hints against api.anthropic.com. Their sibling
  `x-claude-code-prev-tool-durations` (`Bash=102`) is **not** sent: it carries the
  real run times of the previous turn's tools, which we'd have to invent. Nor are
  `x-claude-code-sandy-plover` (the tools used so far, chosen by rules internal to
  the CLI) and `anthropic-dispatch-id` (sent only when an account-level
  experiment is on). `traceparent` isn't sent either — the CLI adds it only with
  `CLAUDE_CODE_ENHANCED_TELEMETRY_BETA` set.
- `metadata.user_id` — a JSON *string* holding `device_id` / `account_uuid` /
  `session_id`, matching the CLI. `account_uuid` is **omitted when unknown**
  rather than faked: a wrong uuid is a worse signal than a missing one. It is
  learned from a token-refresh response and cached in memory for the life of the
  process, so requests made before the first refresh of a run — typically the
  first few after startup, since a still-valid stored token needs no refresh —
  omit the field and look slightly different from later ones. Nothing depends on
  it; it isn't believed to be enforced.
- `diagnostics: {"previous_message_id": null}`. That is what the CLI sends on a
  conversation's first request; after that it sends the previous response's
  message id, which we would have to read out of every response, streams
  included, so ours stays `null`.

Headers are an **allowlist**, not a denylist: exactly the set above is sent, so a
calling SDK can't leak its own fingerprint (`x-stainless-lang: python` from a
Python client, say).

### 3. Semantic — forwarded, never invented

`context_management`, `output_config`, `thinking`, `temperature`,
`stop_sequences`, `top_p`, `tools`, `tool_choice`, `messages`. A proxy that
silently rewrites generation parameters is a debugging nightmare, so these move
only when the client sends them. The client's own `anthropic-beta` values are
semantic too, and spend is the one deliberate exception; see
[Two behaviors worth knowing](#two-behaviors-worth-knowing).

`[claude_oauth.inject]` is the deliberate escape hatch — raw JSON merged into the
body, with client-supplied values always winning. Use it to experiment with
CLI-fidelity fields we don't inject:

```toml
[claude_oauth.inject]
context_management = { edits = [{ type = "clear_thinking_20251015", keep = "all" }] }
```

### The client's own system prompt always survives

It is preserved verbatim, just no longer first:

```text
client sends:  system: "You are a pirate."
we send:       system: [ {billing}, {identity}, {"type":"text","text":"You are a pirate."} ]
```

Idempotent: a client that already sent either block (Claude Code itself, over
MITM) keeps its own — theirs is accurate, ours is synthesized. A client that sent
a billing block but *no* identity keeps its billing block at index 0, with the
identity slotted in at index 1. The identity check matches two prefixes:
`You are Claude Code, Anthropic's official CLI for Claude`, which covers both
variants above, and `You are a Claude agent, built on Anthropic's Claude Agent
SDK`, the Agent SDK's own wording, which Claude Code 2.1.337 lists beside them.
A client sending any of the three gets no second identity block, and the OAuth
gate accepts the Agent SDK wording on its own. An empty-string `system` never
becomes an empty text block (the API rejects those).

A thread continuation (`thread: {"type": "continue", …}`) gets the billing block
but **no identity block**. Claude Code 2.1.333 opens a server-side thread on a
conversation's first request (`thread: {"type": "create"}`) and from then on sends
only the newest turn with a `continue`; the thread keeps the system prompt it was
created with, and the CLI's own continuations carry only the billing block.
Without an `x-claude-code-session-id`, a continuation's session is keyed on the
message it continues, since its newest turn alone can't identify the
conversation; it then goes without `cc_prev_req` rather than borrowing another
conversation's.

## Two behaviors worth knowing

**`anthropic-beta` is the configured list plus the client's own.**
`[claude_oauth] betas` goes first, in its order, then every beta the client sent
(every `anthropic-beta` line, in the client's order), deduped by exact value.
With no client header that is exactly the configured list. Client betas are
semantic, like the body fields they pair with. Claude Code's Auto Mode sends a
`safeguards` field with `dangerous-tool-use-2026-09-03`; while this surface sent
a fixed list, every such turn failed with `safeguards: Extra inputs are not
permitted`, and Claude Code then turned its server-side classifier off for the
session. Dropping a beta never avoided a 400, it only moved it. A beta the API
doesn't recognize does 400 (`Unexpected value(s) … for the anthropic-beta
header`), exactly as it would for the same client talking to the API directly.

A configured beta ending in `-YYYY-MM-DD` gives way, in its own position, to the
client's beta of the same stem when the client named that stem but not that
value. Some stems are exclusive versions of one feature:
`message-threads-2026-08-12` with `message-threads-2026-12-01` is a 400 (`Cannot
use both … headers simultaneously`), although `-12-01` alone is `Unexpected
value(s)`: the API checks the stem before the value, so without the rule a
client on a real newer date would fail every request against the default. Others
are separate features, and the name can't tell which: Claude Code 2.1.337
registers `server-side-fallback-2026-06-01` and `-07-01` as two betas, and the
API takes both in one header (all measured 2026-12-08). So the client decides
for any stem it names, and its own betas are never replaced or collapsed.
`oauth-2025-04-20` never gives way: OAuth credentials are refused without it.

The one exception is spend. A client's `fallback-credit-*` beta (API credits
once the subscription quota runs out) or `fast-mode-*` beta (pricier fast
output) is refused unless that exact value is in `[claude_oauth] betas`, and a
warning names it. Fast mode needs its body field handled too: the API reads
`speed` without the beta (an organization without fast mode answers
`"speed": "fast"` with `Fast mode is not enabled for your organization`), so a
non-`standard` `speed` is dropped, with a warning, unless some `fast-mode-*`
beta is configured, and the request runs at standard speed. That check runs on
the final body, after `[claude_oauth.inject]`, so an injected `speed` can't opt
in on its own: the beta is the one switch. The prefixes are a
denylist (`BLOCKED_CLIENT_BETA_PREFIXES` in `disguise.rs`), so a billing beta
Anthropic adds later is forwarded until it's added there.

The default is the list 2.1.354 sends on a main-loop request (and 2.1.333 before it), in its order (the same on a thread's first request and on its continuations), **minus `fallback-credit-2026-06-01` and plus `context-1m-2025-08-07` and `server-side-fallback-2026-07-01`**. `message-threads-2026-08-12` is what makes
the CLI's `thread` field legal, so without it every 2.1.333 request through this
surface would fail. The CLI sends the fallback beta only together
with a `fallbacks` body field, which asks the server to retry a refused request on
another model, and the API rejects the field without the beta:
`fallbacks: Extra inputs are not permitted`. Leaving it out failed every request
that asked for a fallback, while the beta alone falls back to nothing, so
fallback stays the calling client's choice, made with that field.
`fallback-credit-*` stays out: it authorizes spending API credits once the
subscription quota is exhausted, with nothing in the body asking for it, so
sending it would make that choice for the client. Add it explicitly if you want
it; that also lets a client's identical value through. The CLI chooses several betas per model while we send one list for every
model; `context-1m-2025-08-07` is the one that matters most, since without it a
1M-window model is capped at 200K.

**`count_tokens` has a strict schema.** It rejects anything outside
`model` / `messages` / `system` / `tools` / `tool_choice` / `thinking` /
`mcp_servers` with `Extra inputs are not permitted` — including `metadata` and
`max_tokens`, whether we added them or the client did. On that route the body is
trimmed to the allowlist; the system-prompt disguise still applies, because the
OAuth gate applies to every route.

## Voice streaming

`ws://127.0.0.1:7777/claude_code/speech_to_text/voice_stream` serves the socket
behind Claude Code's voice dictation,
`wss://api.anthropic.com/api/ws/speech_to_text/voice_stream`. `voice::handle`
rebuilds the handshake, then `proxy::tunnel_websocket` joins the two connections
as it does for a MITM'd socket, so `upstream_proxy` and `no_mitm_websockets`
(matched on the `wss://api.anthropic.com/…` URL) apply here too. Frames are never
parsed.

**Origin mode only.** Over MITM the real CLI opens this socket itself, with its
own credential, and is left alone. In the plain-HTTP branch the route comes right
after Map Local, before anything reads a body.

**Query.** The client's parameters win, and the CLI's fill in the rest:
`encoding=linear16&sample_rate=16000&channels=1&endpointing_ms=300&utterance_end_ms=1000&language=en&use_conversation_engine=true`.
With no query at all the endpoint closes the socket (`query.encoding: Field
required`, close 1003). With only the format and the language it sends the final
text and no partial transcripts.

**Headers.** An allowlist, compared with a real handshake from Claude Code 2.1.347
in VS Code:

| Header | Source |
| --- | --- |
| `connection`, `upgrade`, `sec-websocket-*` | The client's |
| `authorization` | The stored credential, refreshed and retried once on a `401` |
| `user-agent` | The same as on `/v1/messages`, from `entrypoint` and the versions |
| `anthropic-client-platform` | From `entrypoint`: `cli` → `claude_code_cli`, `claude-vscode` → `claude_code_vscode`, anything else → `claude_code_sdk` |
| `x-app: cli`, `accept: */*` | Fixed |
| `x-config-keyterms` | The client's, else the CLI's fixed list of words to favor. The CLI also adds the project folder and branch name, which the proxy can't know for its client |

Everything else is dropped. For `origin` that's required: the endpoint answers a
web page's with `ws_origin_not_allowed`. So any page open in a browser can use the
socket through the proxy, as it already can `/v1/messages` through CORS.

**What the endpoint accepts.** Only a Claude Code login. An expired or made-up
OAuth token is a plain HTTP `401`, which is what makes the retry possible. An API
key gets a `101` like any other handshake, then `account_session_invalid` and close
1008, even with the CLI's headers. So a `101` alone doesn't prove the credential
was accepted; the first message does.

**Replies of our own.** `404` without a `[claude_oauth]` table, `426` for anything
but a WebSocket handshake, `401` when there's no usable credential, `502` when it
couldn't be refreshed just now.

**Messages.** Binary frames of audio go up, and `{"type":"CloseStream"}` ends the
stream. Down come `TranscriptText` (its `data` is the whole transcript so far, not
a delta), `TranscriptEndpoint`, then `TranscriptStreamEnd` and close 1000. Audio
can be sent faster than real time: 3.5 s of it was transcribed in 0.8 s.

## Config

Every field has a working default, so an empty `[claude_oauth]` table is a
complete config. Absent = surface disabled.

```toml
[claude_oauth]
prefix           = "claude-oauth"  # explicit routing prefix; the only MITM gate
serve_unprefixed = true            # serve plain model names on the origin branch
cli_version      = "2.1.354"       # the user-agent, and cc_version (suffix computed per conversation)
entrypoint       = "cli"           # cc_entrypoint; pairs with the identity variant + UA suffix
agent_sdk_version = "0.3.354"      # `agent-sdk/<v>` in the user-agent, non-cli entrypoints only
write_back       = true            # merge refreshed tokens back into the Keychain
# oauth_token    = "sk-ant-oat01-…" # `claude setup-token`; replaces the Keychain, never refreshed
betas            = [ … ]           # anthropic-beta base; client betas follow

[claude_oauth.model_map]           # aliases, applied after the prefix is stripped
"claude-3-5-sonnet-latest" = "claude-sonnet-5"

[claude_oauth.inject]              # raw body merge; client values win
```

## Verification

```bash
# 1. Non-stream. Expect 200 with a real completion.
curl -s localhost:7777/v1/messages -H 'content-type: application/json' \
  -d '{"model":"claude-opus-5","max_tokens":64,"messages":[{"role":"user","content":"Reply with exactly: PROXY OK"}]}'

# 2. Stream. Expect byte-exact SSE (message_start, content_block_delta, …).
curl -sN localhost:7777/v1/messages -H 'content-type: application/json' \
  -d '{"model":"claude-oauth/claude-opus-5","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"Count: 1 2 3"}]}'

# 3. The client's system prompt survived — the reply should be piratical.
curl -s localhost:7777/v1/messages -H 'content-type: application/json' \
  -d '{"model":"claude-opus-5","max_tokens":100,"system":"You are a pirate. Always answer in pirate speak.","messages":[{"role":"user","content":"How is the weather?"}]}'

# 4. count_tokens. Expect {"input_tokens":N}.
curl -s localhost:7777/v1/messages/count_tokens -H 'content-type: application/json' \
  -d '{"model":"claude-opus-5","messages":[{"role":"user","content":"hello there"}]}'

# 5. MITM safety: UNPREFIXED must fall through to the real API.
#    Expect {"type":"error",…,"invalid x-api-key"} — proving our credential
#    was never substituted — and zero `claude-oauth:` lines in the log.
curl -sk -x http://127.0.0.1:7777 https://api.anthropic.com/v1/messages \
  -H 'content-type: application/json' -H 'x-api-key: sk-ant-bogus' \
  -H 'anthropic-version: 2023-06-01' \
  -d '{"model":"claude-opus-5","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}'

# 6. MITM routing: the same request with `claude-oauth/claude-opus-5` is served
#    by us despite the bogus key.

# 7. Dedup: two byte-identical concurrent requests produce one
#    `primary fetcher for routed request` plus one
#    `Received response from primary in-flight routed request`.

# 8. Gemini traffic isn't stolen: `gemini-cli/gemini-3.5-flash` on
#    /v1/messages still answers from the Gemini upstream.

# 9. Client betas. An unknown one is forwarded, so it comes back as the API's
#    own 400: Unexpected value(s) `no-such-beta-2099-01-01` for the header.
curl -s localhost:7777/v1/messages -H 'content-type: application/json' \
  -H 'anthropic-beta: no-such-beta-2099-01-01' \
  -d '{"model":"claude-opus-5","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}'
#    A client's date of a configured beta takes the configured one's place:
#    this answers 200, the default's `-07-01` replaced by `-06-01`. (A made-up
#    `message-threads-2026-12-01` comes back `Unexpected value(s)` alone, where
#    sent beside the default it was `Cannot use both … headers simultaneously`.)
curl -s localhost:7777/v1/messages -H 'content-type: application/json' \
  -H 'anthropic-beta: server-side-fallback-2026-06-01' \
  -d '{"model":"claude-opus-5","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}'
#    A fast-mode request is answered at standard speed ("speed":"standard" in
#    usage), with the refused beta and the dropped `speed` both in the log.
curl -s localhost:7777/v1/messages -H 'content-type: application/json' \
  -H 'anthropic-beta: fast-mode-2026-02-01' \
  -d '{"model":"claude-opus-5","max_tokens":16,"speed":"fast","messages":[{"role":"user","content":"hi"}]}'

# 10. Voice. Run the README's client with a short recording: expect growing
#     `TranscriptText` messages, then `TranscriptStreamEnd` with "outcome":"ok".
#     A page's Origin must not matter. Without the upgrade headers, expect 426.
curl -si localhost:7777/claude_code/speech_to_text/voice_stream | head -1

# 11. A configured `oauth_token`. Startup logs `credential: [claude_oauth]
#     oauth_token`. With a bogus value, case 1 comes back 401
#     authentication_error naming `oauth_token`, the log shows the 401 retry
#     but no refresh, and the Keychain is never read.
```

## Deliberately not built

- **`login claude`.** The PKCE browser flow (authorize URL → loopback callback →
  code exchange at `platform.claude.com/v1/oauth/token` with Claude Code's public
  `client_id`) would reuse
  [oauth_util](../src/oauth_util.rs), but signing in with the `claude` CLI already
  produces the credential this reads, and a machine without Claude Code can use an
  `oauth_token` from `claude setup-token` run elsewhere.
- **A `/v1/models` listing.** Routing is prefix-based and never consults a catalog.
- **Any translation layer.** If a non-Anthropic-shaped client needs to reach this,
  it should go through the existing OpenAI or Gemini surfaces instead.
