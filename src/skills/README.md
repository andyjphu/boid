# Local skills

New v0.8 sessions include Humanizer and discover local skill folders. The model
sees descriptions first and loads complete guidance with `read_skill`.
`list_skills` returns source identities, policies and discovery warnings.
Explicit `$name` mentions load matching guidance before the model request.
`/skills` opens a searchable browser picker, which inserts `$[source-id]` for an
unambiguous selection. Selection inserts text into the draft; sending it starts
work. Same-name packages stay separate. An ambiguous name reports an error and
does not load either package. Unknown plain `$variables` are left alone;
unknown bracketed selections report an error.

## Adding and configuring skills

Put a complete package containing `SKILL.md` under `KB_ADDR/skills` (default
configured KB: `~/boid-kb/skills`). This is Boid's runtime discovery folder
when the server has its normal site configuration. In-memory test hubs without
a site configuration retain their separate state-directory skill root. The
compiled-in Humanizer remains available. Shared `.agents/skills`, repository
skill roots, and `BOID_SKILL_PATHS` are not scanned. Other harnesses keep their
own installs.

The KB root's `.kbignore` prunes directory paths before skill discovery and
wiki rendering. Each non-comment line is a literal KB-relative directory ending
in `/`, such as `is-old/` or `skills/retired/`; blank lines and `#` comments are
allowed. Glob patterns and negation are not supported. Symlink targets inside
ignored directories or outside the KB cannot provide skills. An invalid ignore
file leaves KB skills undiscovered with a visible warning instead of scanning
unreviewed content. Ignore-file changes are included in the background skill
snapshot refresh.

Copy the entire package, including scripts, references, assets and licenses.
Repository `skills/` contains installable packages; copy the chosen package into
the runtime folder to enable it. Merely adding it to a checkout does not install
it. Symlinked packages explicitly placed in the runtime folder are followed;
canonical paths supply identities and aliases to the same file are deduplicated.
Moving a package changes its source id; use its unique name or refresh `/skills`
selections. Earlier snapshots and loaded guidance remain preserved in history.

Use ordinary YAML frontmatter with a name and description. An omitted name
falls back to the folder name. `agents/openai.yaml` may set
`policy.allow_implicit_invocation: false`. Such skills are omitted from the
implicit catalog but remain explicitly selectable. Dependencies are reported
as unprovisioned; product restrictions disable the package with a warning.
Display metadata, icons and dependency installation are not implemented.
Scripts, references and assets stay in their package directory. `read_skill`
returns that directory; ordinary read and command tools access relevant files.
Scripts never execute merely because a skill was discovered or loaded.

Optional `.boid/skills.json` in the session's working directory controls
availability. Rules match either the exact source id or name; later matches
win. A name rule applies to all packages of that name, including the bundle.
Invalid configuration leaves the skill catalog unavailable with a visible
warning rather than accidentally ignoring disable rules.

```json
{
  "catalog_characters": 8000,
  "rules": [
    {"name": "humanizer", "allow_implicit_invocation": true},
    {"id": "bundled:humanizer", "enabled": true}
  ]
}
```

The implicit catalog targets 8000 characters by default, configurable up to
40000. Every enabled, implicitly available skill retains a name and description.
Descriptions share the available space, capped at 500 characters each with an
80-character minimum allowance. This target can be exceeded to retain every
entry; it never hides skills. Unique names are usable `read_skill` selectors;
ambiguous names retain source ids. `list_skills` and the picker retain full
metadata, including disabled and explicit-only packages. Bundled skills appear
first. Fixed instructions and notices are additional.

Discovery limits are 8 directory levels, 1024 directories, 256 local packages
and 512 KiB per skill/config file; limits and parse/read failures produce
warnings. Full skill text is never silently truncated.

## Refresh and evidence

Boid preloads one skill snapshot per working directory at agent/server
initialization. Agents with that working directory share an immutable snapshot
and one background watcher. The watcher checks bounded filesystem metadata every
500 ms and rescans skill contents only when that metadata changes. Configuration,
SKILL.md bodies, and `agents/openai.yaml` policy changes are included.

Each operator-message boundary captures the latest completed snapshot from
memory. Message dispatch and the browser picker perform no filesystem scan and
do not wait for a refresh. A recently edited skill can therefore take one watcher
interval plus scan time to appear. Tool continuations and peer messages retain
the operator-message snapshot. Earlier loaded text stays unchanged in history;
missing or disabled explicit selections produce the existing visible error.

Stop, Escape and End never wait for skill discovery. The final agent lease or
server shutdown cancels the watcher. Cancellation is checked between reads; an
already-started filesystem read may finish before its background thread exits.
Session/checkpoint clones share skill bodies; saved snapshots retain their exact
plain-map JSON representation and content-addressed identity.

Supporting files remain live filesystem content. They are not captured or
versioned with SKILL.md; reads and commands retain their normal tool traces and
output limits. A loaded skill is evidence of loading, not of compliance or better
writing. A policy change cannot remove text the model already saw earlier.

Saved sessions from before this local loader retain their original instructions,
tools and bundle without automatic migration. Create a new session for local
selection and refresh. The original bundled-only draft pinned skill versions
for the entire session; boundary refresh supersedes that behavior for newly
created sessions.

## Durable snapshots

Available SKILL.md bodies are stored once under
`BOID_STATE_DIR/skill-snapshots/<sha256>.json`. Each session checkpoint references
its immutable snapshot instead of rewriting every available body. A new snapshot
is committed and synced before the session can refer to it. Changed snapshots
get different identities; earlier versions are retained without automatic cleanup.
Recovery verifies the content hash and reports missing or corrupt files, retaining
the original evidence. Loaded text still appears in saved conversation history.
Supporting files remain live package files, as described above.

Back up the whole state directory, including both sessions and skill-snapshots.
New skill-aware records use format version 2. This binary also reads version 1,
including the earlier inline skill snapshots, without installing new tools into
old sessions. Older binaries reject version 2 rather than silently opening a
conversation without its captured skills. Restore the corresponding pre-upgrade
state backup for a binary rollback; do not point an older binary at v2 records.

## Modules and future changes

- `parser.rs`: Codex frontmatter parsing, adapted from source at `a90c808`.
  Apache-2.0 attribution and license are in `NOTICE` and `codex-LICENSE`.
- `discovery.rs`: roots, package metadata, file limits and availability rules.
- `catalog.rs` and `instructions.md`: metadata presentation, context budget and
  model guidance. Guidance is compiled into the binary; rebuild to change it.
- `selection.rs`: operator mentions and source disambiguation.
- `cache.rs`: shared snapshots and cancellable background refresh; `session_store.rs`: immutable snapshot
  storage and integrity checks alongside durable session checkpoints.
- `skills.rs`: shared saved representation, bundle and complete-text loading.
- `Session::operator`, `Session::refresh_skills` and the runtime worker: selection,
  history and operator-message boundaries. The server owns these behaviors.
- `/skills` in `web/app.js`: browser selection using the server catalog.

Meta-review work can propose changes to any of these, including Rust, browser
code, skill content and guidance. The module boundaries support reviewable
changes; they do not create an automatic review loop or authorize self-deployment.
See [the meta-review proposal](../../bootstrap/meta-review.md) and
[case bank](../../bootstrap/cases/README.md).

## Scope decision, Andy, 2026-11-08

> oh yeah i dont think we'll ever need the full codex eco system, thats like super far backlog item, document that; but i agree that we should consider 1 adn 2, possibly just copying them over now, and then making improvements later; maybe implmenting them modularly that meta review agents can affect all natures of them, down to the code even, super well

The near-term scope is local package compatibility and useful selection/update
behavior. Full Codex ecosystem parity, including plugin/cloud distribution,
marketplaces, installers and cross-environment providers, is distant backlog
and may never be needed. There is no commitment to implement it. This local
implementation reuses Codex's self-contained parser; it does not import Codex's
extension runtime or require Codex App Server. Exact Codex picker syntax,
configuration format, filesystem watchers and token-based budgeting are not
parity goals of this draft.

## Humanizer provenance

Humanizer is bundled from the start of v0.8. It is copied without modification
from Andy's maintained v3.1.0 at
`project-marigold/guidance/skills/humanizer/SKILL.md`. Upstream:
https://github.com/blader/humanizer. The bundled MIT license credits Siqi Chen.
Preserve the license and source/version when updating it. SHA-256:
`0612f1dfb1672b0ea9b97e139bf1f06cabe98d8b27424fe8ff01e1fb4cc99cad`.
The bundle is self-contained and has no package directory or required supporting
files. Editing this compiled-in copy requires a rebuild; local packages can be
edited directly. `bundled:humanizer` distinguishes it from local copies.
