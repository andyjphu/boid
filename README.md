# Boid

Boid is an agent swarm harness. It aims to make collaboration useful, preserve
work across context changes, and help agents learn from mistakes.

The goal is useful work, done quickly and with good judgment. Boid should
improve with experience and make effective use of agents working together.
[Performance profiling and the speed mandate](docs/performance.md) guide work
on harness overhead.
[Context blocks](docs/context-blocks.md) separate stable guidance, current peer
status, and each agent's editable working note.
[Context and agent state](docs/context-and-agent-state.md) explains where to add
memory and identity edits without changing execution ownership.

[Usage diagnostics](docs/diagnostics.md) are sunset and hidden. Their accounting
is not currently reliable; the existing components remain for a later revisit,
with maintenance stopped.

Boid's code and intended agent guidance belong in [src/](src/).
[bootstrap/](bootstrap/) holds temporary context for agents developing Boid.

Build and run from the canonical checkout at `~/boid` (Rust 1.89 or newer):

```sh
cd ~/boid
./build.sh
./run.sh
```

`build.sh` builds the release binary and links `~/.local/bin/boid` to it.
Keep `~/.local/bin` on `PATH`. `run.sh` simply executes `boid`, forwarding any
arguments; `boid --help` lists the options. The lock button, also opened by
`/login`, manages named API keys and [ChatGPT subscriptions](docs/chatgpt.md).
An existing `OPENAI_API_KEY` is imported once into that registry.
`boid` starts one background server or
reuses the running server, opens its web workspace, and returns to the shell.
Use `boid --no-open` to print the URL without opening a browser; SSH sessions
also print the URL only. Closing the shell or browser leaves agents running.

`boid stop` shuts down the server and active work while preserving saved
conversations. `boid serve` runs in the foreground for debugging. New agents
start in the server home directory with a provisional bird name. Empty agents,
including renamed or configured ones, remain in memory until their first message
or actual work. They survive browser refresh but disappear on server restart;
closing them leaves no saved trace. Automatic names are reserved when work starts
and may change then if another agent has taken that name. Existing saved agents
keep their names and directories. Terminals retain the workspace directory selected
by the launcher or `BOID_CWD`. New terminals start a login zsh found on the server's
`PATH`, even when the inherited `SHELL` is bash. Set `BOID_TERMINAL_SHELL` to an
login-compatible shell name on `PATH` or its absolute executable path to choose
another shell. Boid passes `-l` to the selected shell. An invalid choice rejects
terminal creation. If zsh is unavailable, Boid logs the fallback and uses the
system default shell. `boid "task"` also starts its
agent at home.
State and background server logs live under `~/.local/share/boid` by default.
In a browser terminal, Claude Code or Codex can use the mouse for its own selection.
When one of them sends an OSC 52 clipboard copy, Boid writes that text to the
controlling browser's clipboard; a viewer and saved terminal replay cannot copy.
If Chrome blocks the write, a Copy button appears in that terminal. To select
visible terminal text yourself while a TUI has the mouse, Option-drag on a Mac,
then press Command-C. Command-V pastes into the focused terminal; Control-C
interrupts the terminal program. Clipboard-read requests from terminal programs
are ignored. Remote copy is limited to 1 MiB. Terminal history still records
PTY output, which can include encoded OSC 52 clipboard text.
In Chrome, paste a PNG, JPEG, or WebP from your Mac into a focused, controlled
terminal with Command-V (or Control-V when Chrome allows clipboard reads).
Boid saves it under the server's private `terminals/pastes/<terminal-id>/`
directory and inserts an editable absolute image path into the terminal prompt;
it never submits the prompt. [Claude Code documents image paths as an input
method](https://code.claude.com/docs/en/common-workflows#work-with-images).
This is a path reference, not Claude Code's native clipboard image chip. A
custom server state path containing spaces may need quoting or editing before
Claude can read it. Images stay on the server until manually removed, including
after the terminal closes; 10 MiB per image, eight images and 20 MiB per paste.
Viewers cannot upload.
For browser access without copying a server token, use
[SSH-authorized passkey enrollment](docs/passkeys.md).

After a clean restart, idle agents return ready for peer messages without a
greeting. Explicitly stopped agents remain paused until operator input. After
an unclean shutdown, unfinished actions and queued work are retained for review
instead of automatically replayed. Fresh operator input can continue the agent.
Browser reloads do not change agent availability.

Model responses, tool starts/results, peer delivery and streaming update accepted
server memory immediately. A background recorder saves them without making
execution wait for disk. When recording falls behind, queued updates coalesce
into the latest complete state, retaining transcript content while bounding the
recording queue. A crash can lose the unsaved tail, including recent tool results;
recovery treats unfinished actions as uncertain. End and graceful shutdown drain
the recorder. Previously saved transcripts remain preserved.

Rapid composer submissions retain their order across pane and screen changes.
A draft clears only when the server acknowledges that exact draft revision.
Unconfirmed submissions remain available for manual review and retry after a
failure or reload; recovery storage does not block sending.

Paste an image into the agent composer with Command-V (Ctrl-V on other systems).
Blue `[Image #1]` markers identify attachments; use their × to remove them.
Send images with text or on their own. Uploads run while typing continues, and
sending waits for the attachments. [Image formats and storage](docs/images.md).

Agent panes retain the complete transcript and load recent history first.
[Earlier history loads on demand](docs/history.md); rendering follows the viewport.
The main agent button creates an agent immediately. Each pane's trailing `+`
adds an agent tab to that pane. Selecting a tab expands it in place; inactive
tabs show only their names. Drag tabs to reorder or group agents and terminals,
and scroll overflowing tab strips horizontally. Tab membership, order and
credentials are shared across browser windows. Selected tabs and resized
positions survive refresh in that browser window. Right-click either agent
creation button to find active agents.
Drag a pane's empty header area to move the whole pane, or drag an individual
tab onto a screen number to move that session to another screen. Drag the top
screen tabs to reorder them. The order is shared and survives restarts; screen numbers remain stable. Tabs
are green when all agents work, yellow when some work, and red when none work. Screens
without agents remain gray. An empty window is removed when leaving it; hidden agent
tabs and running or starting terminals keep it open.
At least one window remains.

Each pane has one [credential](docs/credentials.md) for all its agent tabs,
including background tabs. Changing or removing it takes effect on the next
model request; an in-progress request keeps its current credential. Removal
leaves affected panes unassigned. Background agents continue working normally.

Boid saves a private, timestamped [conversation trace](docs/archives.md) for
retro analysis. Earlier entries without a saved clock retain unknown times.

Ending an agent removes it from Boid. Its [archived trace files](docs/archives.md)
remain on disk for manual reading or reconstructing a new agent. Archived agents
have no history picker or reopen action and do not remain loaded in the harness.

![Boid v0.5 with a terminal and two agent panes](docs/images/boid-v0.5.png)

v0.5 preview · [PR #5](https://github.com/andyjphu/boid/pull/5).

In an agent composer, type `/` to select a slash command with the arrow keys and
Enter. `/clear` starts fresh model context while keeping the transcript, agent
identity, and configuration. `/oai-compact` directly runs OpenAI compaction,
using the same operation as the `oai_compact` tool. Both wait for the current
response and tool batch. Clearing makes no model request; queued messages then
use the fresh context. Previous context is saved privately in `sessions/clears/`.

`/take-context` opens a peer picker. Selecting a peer replaces this agent's
conversation context with a copy of the peer's committed context when the
command is applied, after this agent's current response and tools finish.
The source keeps working unchanged. Both transcripts remain intact, and the
recipient's prior context is saved in `sessions/clears/`. Identity, role,
credentials, model, and settings remain the recipient's own. The copy does not
start inference or replay peer tools. Source calls without a result at capture
are explicitly marked unavailable; in-flight partial output and queued messages
are excluded. Referenced images are copied too. Scripts can submit
`/take-context AGENT_ID` or an unambiguous one-word name as an ordinary message.

`/reload` refreshes this agent's saved base instructions from the running Boid
version. Conversation, role, model, credentials, and the current skill catalog
stay intact. It waits for the current response/tool batch and does not start a
model request. It does not rebuild Boid or refresh plugins/MCP connections.
`/all-reload` queues that refresh for every open ordinary agent, including
stopped agents without resuming them. Each applies it at its next worker
boundary; restricted review subagents are skipped to preserve their assignments.
The issuing pane reports queued, skipped and failed counts. Each recipient
records a notice when its refresh actually applies.

`/auto-oai-compact` toggles automatic OpenAI compaction above 900,000
reported context tokens. `/auto-oai-compact-mini` toggles the same compaction
above 240,000 tokens; it does not change the model or endpoint. Each accepts
`on` or `off`. Enabling one mode replaces the other. Mini is on by default
until the agent's auto-compaction setting is changed. The selected setting
survives clears and server restarts. Older sessions retain a recorded choice;
if an old disabled setting has no recorded command or safety notice, Boid cannot
distinguish it from the former default and enables mini on migration. On the
API-key route, compaction
starts after the last reported input plus output usage exceeds the threshold
and pending tools finish. It preserves the transcript and archives the previous
context in `sessions/compactions/`. A finished turn stays finished. Failure or
interruption turns automatic compaction off so it cannot retry in a loop; enable
it again to retry. `/all-auto-oai-compact-mini` queues `on` for every open
ordinary agent without toggling a mode that is already on. It skips review subagents
and reports the skip count, leaves stopped agents stopped, and enabling it alone
does not start paid compaction. Eligible agents may compact on a later model
turn. Subscription credentials cannot use OpenAI compaction; each agent records
its own result when the queued command applies.

Enabling on subscription credentials makes no change and no API-key request.
If an enabled agent switches to subscription credentials, automatic compaction
turns off when next due. The 900K threshold leaves 150K tokens in the configured
GPT-6 Sol window; 240K is an earlier preference. Newly added messages and tool
results are not yet included in reported usage. Compaction itself still requires an input that fits the model
window. See the [OpenAI compaction guide](https://developers.openai.com/api/docs/guides/compaction).

Agents can call `prompt_user` for important questions. Blocking questions open
a reply panel and mark the agent pane in red. Other questions collect behind
the pane's Questions button, with a picker when several are open. Replies appear
in the conversation and reach the agent as user messages.

The agent sets `blocking` and `wait_seconds` (1–86400 seconds; null means five
minutes for a blocking question). Nonblocking questions use null and return
immediately. When a wait expires, the agent receives a timeout result and can
decide what authorized work to continue. The question remains answerable; silence
does not grant approval. Repeating the same open question reuses its ID and
original deadline. Stop and Escape end the wait, while retaining the question.
Questions survive reconnects and server restarts. Restarts preserve the usual
paused recovery behavior; they do not restart a question's timer or agent work.

`/login` opens the shared credential view. `/model` selects a model
from the connected account's catalog. `/fast` toggles Fast mode for that agent;
`/fast on` and `/fast off` set it explicitly. The setting applies to the next
model request and preserves model and reasoning effort. Subscription access is
checked against that account's model catalog; API keys use priority processing.
`/clear` remains available; `/oai-compact` currently requires the API-key route.

### Measuring message admission

Browser input diagnostics are off by default. Open the page with
`?input-timing=1`, or call `boidInputTiming.enable()` in the browser console.
Send a normal message, then inspect
`boidInputTiming.samples()`. Use `boidInputTiming.clear()` to remove retained
samples and `boidInputTiming.disable()` to stop recording. Diagnostics retain
at most 64 samples in memory and do not retain message contents or write disk
logs. Correlation uses the server's message ID and local monotonic durations;
it does not subtract clocks from different machines.

Message responses retain their existing JSON and include `Server-Timing`
durations in milliseconds:

- `boid_lock`: waiting to acquire the server's session-state mutex.
- `boid_mutate`: work while that mutex is held, including history copies,
  mutation, persistence enqueueing, event publication, and worker notification.
- `boid_admit`: runtime method entry through mutex release and the return from
  the synchronous admission wrapper. This does not wait for background saving.
- `boid_handler`: HTTP handler entry after Axum extraction through response-body
  construction. It excludes authentication, request-body extraction, final
  timing-header formatting, socket flush, and client receipt.

Browser `submitToDispatchMs` includes any local wait behind an earlier explicit
submission. Browser submit-to-headers and submit-to-acknowledgment timings
include that wait; server metrics do not. These intervals overlap;
do not add them together. Handler-level failures also
include timing for stages reached. Authentication and extraction failures do
not reach this handler and have no admission metrics. Browser rendering timings
report DOM work, not when pixels became visible. No latency figure in the test
fixtures establishes production speed: inspect samples from actual messages to
measure the current browser and server.

`/clear-first-half` removes approximately the older half of model context by
text size, keeping whole messages and valid tool-call/result boundaries. The
visible transcript and persistent working context remain intact. Like `/clear`,
it runs at the next safe tool boundary and makes no provider call.


Press **Tab** from an agent pane or its composer to focus the next visible
agent's composer, left to right and then down the rows, wrapping at the end.
**Shift+Tab** moves backward. Drafts stay in their original panes. Terminal
panes and inactive tabs are skipped; dialogs and other form fields keep their
normal keyboard behavior. Tab takes precedence over slash-command completion.

Knowledge-base viewer setup: [docs/wiki.md](docs/wiki.md).
