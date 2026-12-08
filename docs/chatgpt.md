# ChatGPT plan access

Boid supports the documented [Sign in with ChatGPT flow for local and open-source
agents](https://developers.openai.com/siwc/token-sharing-open-source) in its own
agent loop. Eligible requests use the selected account's plan allowance or
credits. API-key requests use separate API billing. Boid never switches billing
routes after an error.

## Connect

Open the lock view to manage named API keys and ChatGPT subscriptions. Every
pane selects one saved credential for all its agent tabs, including hidden and
background tabs. The registry and pane assignments are shared across browser
windows. Adding a credential does not switch an existing pane.

Choose **API key** to enter a name and key. Keys are stored privately on the
server, never in model messages or browser storage. Boid makes no provider call
to validate a key during creation, editing, or assignment.

Choose **Subscription** and finish ChatGPT consent in the new tab. Return to the
lock view and select the saved credential for the pane. Reauthorizing retains
that credential's ID and pane assignments. `/model` chooses a model from the
connected account's catalog. Credential changes preserve each agent's model;
a provider rejection remains an explicit error rather than selecting another
model or billing route automatically.

`/fast` changes the processing tier for one agent, independently of the pane's
shared credential. Enabling it checks the selected subscription's model catalog
for an advertised Fast tier. Turning it off restores the route's normal serving
behavior. The model and reasoning effort stay unchanged. An existing request
finishes with its captured setting; the next request uses the new setting.
Provider rejection stays visible, with no silent billing fallback. API-key Fast
mode uses premium [priority processing](https://developers.openai.com/api/docs/guides/fast-mode).

Credential changes apply at the next model request. An already-started request
continues with its captured account or API key, including retries. Deletion
removes the local credential and leaves affected panes unassigned. It does not
cancel current requests or revoke the provider's authorization. Provider errors
or token expiry can still end an existing request.

An existing environment/configuration API key is imported once into the named
registry. Deleting it prevents an environment fallback on later requests and
restarts. Existing agents retain their original credential on migration.
`BOID_AUTH_ROUTE` can initialize a new state directory; saved selections win.

`/login` remains a compatibility chooser and applies its credential selection
to the whole pane. New-agent default selection never changes existing panes.
See [credential API and persistence](credentials.md) for authenticated agent CRUD.

Open Boid through `http://localhost:<port>` or `http://127.0.0.1:<port>`.
Sign-in always uses `http://127.0.0.1:<port>/auth/callback`, as OpenAI requires,
while the Boid page can stay on `localhost` for browser passkeys.

For a remote server, forward its loopback port before signing in. For example,
`ssh -N -L 7734:127.0.0.1:7734 mm-west-2` lets the browser use
`http://localhost:7734`. The same tunnel carries `/auth/callback` through
`127.0.0.1`; keep it open through sign-in. Use the existing browser passkey on its
registered origin, or the workspace's private token, to authenticate to Boid.
Neither the Boid token nor OAuth credentials belong in shared URLs or logs.

Pane membership, credential assignment, model selection, and active session
history survive restarts. Active-tab selection and outer geometry remain local
to each browser window.

## Limits and recovery

Usage diagnostics are [sunset and unmaintained](diagnostics.md). The Diagnostics
button is hidden; references below describe retained implementation only.

Limits and credits are available in [ChatGPT usage settings](https://chatgpt.com/settings/usage). Diagnostics retain
token counts but do not assign API dollar estimates to plan requests.

A usage-limit error pauses further requests for that account. Review usage,
choose **Resume requests** under `/login` → **ChatGPT subscription**, then send a message to resume the
agent. Boid does not infer a limit reset time. Network failures retain credentials;
terminal refresh failures require reconnecting the saved account. Provider errors
retain HTTP status, error details and request ID for diagnosis. Failed or
interrupted streams do not count as completed responses.

Before a response stream opens, Boid retries connection-establishment failures and
HTTP 500/502/503/504/520 responses up to three times. Explicit transient
`rate_limit_exceeded` 429 responses can also retry; subscription usage limits,
unknown 429s, permission errors and invalid requests do not. Delays use exponential
backoff with jitter and honor `Retry-After` seconds or dates, with at most 30
seconds of total waiting. A longer requested delay stops the turn rather than
retrying early. Escape, Stop and shutdown cancel the waiting request. Once a
stream opens, Boid does not replay it or its tools after an error.

Failed HTTP attempts and stream failures retain timestamps, status, error code,
request ID when supplied, and scheduled retry delay in the private session record.
`/api/diagnostics` exposes each agent's failure count and latest failure. These
records are separate from reported token usage; a failed request is not assigned
zero cost. Quota guidance appears only for actual subscription usage-limit errors.

The plan route sends explicit history with `store:false` and `stream:true` to the
public Responses API. Local tools use the `boid` namespace. API-key access-program
settings are omitted. `/clear` works on either route. `/oai-compact` and its model
tool are unavailable on the plan route because support for the separate
compaction endpoint is not established by this integration's documented route.
No API-key compaction request is made as a fallback.
`/auto-oai-compact` compacts above 900,000 reported context tokens.
`/auto-oai-compact-mini` uses the same compaction endpoint above 240,000 tokens.
Each command accepts `on` or `off`, and enabling one replaces the other mode.
Mini is on by default for agents without a prior setting. Explicit settings
survive server restarts. Neither command changes the model. Both are no-ops on subscription credentials,
with an explanation in the transcript; neither changes the pane's credential.

Credentials are stored under `$BOID_STATE_DIR/chatgpt` (by default
`~/.local/share/boid/chatgpt`), with a private directory and owner-only atomic
credential files. Refreshes are serialized, and a cancelled agent request does
not discard a rotated refresh token. Browser storage contains no API keys or OAuth tokens.
Treat the server account and its state directory as trusted, as with Boid's
existing API key and command execution.

## Isolated validation and activation

Use an isolated checkout, port, and state directory for validation. Do not run
`build.sh` from a candidate worktree: it updates the shared `boid` launcher link.
Build with `cargo build` and invoke that worktree's binary directly, for example:

```sh
BOID_AUTH_ROUTE=chatgpt BOID_LISTEN=127.0.0.1:17734 \
  BOID_STATE_DIR=/path/to/private-test-state ./target/debug/boid serve
```

Forward the test port if remote, and perform consent there. Automated tests use
an isolated mock OAuth issuer and Responses server, generated temporary signing
keys, and synthetic credentials. They establish local flow and failure handling;
actual account eligibility and provider interoperability still require consent
and a live inference check. Activating a candidate on the shared server is a
separate deployment step.

References: [sign-in](https://developers.openai.com/siwc/token-sharing-open-source/sign-in),
[profiles and sessions](https://developers.openai.com/siwc/token-sharing-open-source/profiles-and-sessions),
[models and inference](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference),
[preview limitations](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations),
[errors and recovery](https://developers.openai.com/siwc/token-sharing-open-source/errors-and-recovery).
