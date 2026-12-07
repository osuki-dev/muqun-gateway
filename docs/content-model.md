# Unified Content Model (RFC, v2 draft)

The gateway normalizes every agent's output and every artifact it produces into
one versioned schema. The app couples to this schema only: **adding a new agent
must never change the app** — only the gateway's adapters. New display needs
(markdown, images, todos, artifacts, approvals) are new consumers of the same
model, not new protocols.

## Design contract (the three rules that guarantee app stability)

1. **Closed part set + mandatory fallback.** Every part carries `fallback_text`.
   A client that does not know a part's `type` renders `fallback_text`. New part
   types therefore degrade gracefully on old clients, and unknown agent output
   degrades to plain text on every client. Content is never lost, screens are
   never blank.
2. **Versioned envelope.** Every response and event stream declares
   `schema_version` (semver). Additive changes bump minor; clients render what
   they know and fall back for the rest. Breaking changes (avoid) bump major and
   require a capability handshake.
3. **Adapters live in the gateway.** Per-agent extraction (marker dictionaries,
   or native protocols later) is a gateway implementation detail. The wire
   format never names an agent-specific construct.

## Envelope

```json
{
  "schema_version": "1.4.0",
  "capabilities": { "parts": true, "assets": true, "image_upload": true,
                    "composer": true, "message_image_assets": true,
                    "session_descendants": true },
  "data": { }
}
```

One version covers the whole content model, assets and parts alike: a client
reads it once. 1.0.0 shipped assets with `parts: false`; 1.1.0 added the parts
endpoint and flipped that flag, and changed nothing about the 1.0.0 payloads.
1.2.0 adds the Codex and opencode dictionaries: more panes answer
`parts: "dictionary"` where they used to answer `parts: "text"`, and again no
payload changed shape. 1.3.0 adds the composer capabilities — a `composer`
object on the pane descriptor and the file search endpoint — and again changes
no existing payload: a 1.2.0 client reads a 1.3.0 response unchanged and simply
does not see the new field. 1.4.0 is the v2 slice: native protocol adapters, so
a pane may answer `parts: "native"` — a third value of an enum that already had
two — and the closed part set gains `approval`, which an older client renders
through `fallback_text` exactly as rule 1 promises. The gateway's own
`apiVersion` stays 1.4.0 — no route, and no field of any route, moved.

`capabilities` is also exposed per pane (agent kind detection may vary):

```json
{ "pane_id": "wM:p1", "agent": "claude-code", "parts": "dictionary",
  "native": null,
  "image_input": "file-path",
  "composer": {
    "version": 1, "table": "claude", "captured_from": "claude 2.1.220",
    "file_mentions": true,
    "slash_commands": [
      { "name": "/compact", "description": "Free up context by summarizing…",
        "args_hint": "[instructions]", "source": "builtin" },
      { "name": "/ship-release", "description": "Cut and publish a release",
        "args_hint": null, "source": "workspace" }
    ]
  } }
```

### Instance generation

Every answer a client merges terminal rows from carries the gateway's instance
generation: an opaque string minted once when the gateway process starts and
unchanged until it exits. The scrollback the gateway stitches into a pane read
lives in memory, so a restarted gateway starts every pane's buffer over; rows
held from a previous generation do not line up with rows read now and must be
dropped, not merged under the new read.

| Where | JSON path |
|---|---|
| `GET /api/sessions/{s}/panes/{p}/output` | `result.read.generation`, beside `revision` |
| `GET /api/sessions/{s}/panes/{p}/parts` | `data.generation`, beside `revision` |
| `GET /api/sessions/{s}/events?stream_pane=…` | `data.generation` on every `pane_updated` frame that carries `data.output` |
| `GET /health`, `/api/meta`, `/api/discovery`, `/api/capabilities` | top-level `generation` |
| `GET /api/ws` | `generation` in the `hello` frame |

It is the same value everywhere within one process. Compare it for equality
only; its format is not part of the contract. The field is additive: an older
client ignores it, and a newer client talking to an older gateway sees none
and keeps its old behaviour. Not a schema change, so `schema_version` is
unchanged.

## Part

A pane transcript normalizes to an ordered list of parts.

Common fields: `type`, `fallback_text`, optional `range` (source row span, so a
client can correlate with the raw terminal view).

| type | payload | notes |
|---|---|---|
| `text` | `markdown: string` | prose; markdown-ish, render best-effort |
| `tool-block` | `tool, input, result: string[], status: ok\|error\|running, truncated` | collapsible in UI |
| `diff` | `file?, hunks: string[]` | red/green view |
| `todo` | `items: [{text, done}]` | checklist |
| `table` | `rows: string[][]` | best-effort cells |
| `status` | `text, spinner: bool` | transient agent state line |
| `prompt` | `text, attachments?: string[]` | the input line content; optional verified image data URIs with `codex_transcript_images_v1` |
| `asset-ref` | `asset_id` | inline reference to an Asset (image, file) |
| `approval` | `approval_id, prompt, tool?, context: string[], options: [{index, label, decision}]` | v1.4: a request the agent is blocked on |

Example:

```json
{ "type": "tool-block", "tool": "Bash",
  "input": "cargo test",
  "result": ["test result: ok. 60 passed"],
  "status": "ok",
  "fallback_text": "⏺ Bash(cargo test)\n  ⎿ test result: ok. 60 passed" }
```

### Marker dictionaries (v1.1; Codex and opencode added in v1.2)

`src/parts.rs` is one block state machine plus a per-agent glyph table. Adding an
agent is a new table, never a new part type and never a change to this document's
wire format.

| | block | call | result | quote | prompt | status |
|---|---|---|---|---|---|---|
| Claude Code | `⏺` | — | `⎿` | — | `❯` | `✻ ✽ ✳ ✢ ∗ ·` |
| Qoder CLI | `▪ ●` | — | `└` | `│` | — | — |
| Codex CLI | `• ⚠` | — | `└` | `│` | `›` | `◦` |
| opencode | — | `→` | `↳` | `+` | `┃` | — |

A glyph only marks when it opens the line and is followed by a space, so a box
rule or a bullet inside somebody's output is not read as structure. What the
machine does with them:

- A **block** line whose remainder parses as `Tool(input)` is a `tool-block`;
  anything else on a block line ("Update Todos", a sentence) is `text`. The name
  must be one identifier immediately followed by `(`, which is what keeps
  `Background command "…" completed (exit code 0)` out of the tool set.
- Agents that write `Ran cargo test` instead of `Bash(cargo test)` list those
  head words in the dictionary (Codex: `Ran`, `Explored`). A verb head is only
  promoted to a tool when the block actually produced a result group, so a
  sentence that opens with the same word stays prose.
- A **call** glyph is a block opener that is a tool call by construction, for
  agents that give tool calls a glyph of their own (opencode's `→`): the first
  word is the tool and the rest is the input. Such an agent prints the outcome
  on the call line, so a call block with no result group is `ok` rather than
  `running`.
- A **prompt** is normally one marker line with its wrapping indented under it.
  opencode instead draws a gutter — the marker repeated on every row of the
  message — which the dictionary says so, and the run becomes one `prompt`.
- **Result** groups under a block are the tool's `result`. `status` is read off
  the first result line (`Error…`, `✗`) because the terminal never carried an
  exit code; a block with no result yet is `running`.
- A result group that is mostly **checkboxes** (`☐ ☑ ☒`) becomes a `todo`, and
  one that is mostly **climbing line numbers** becomes a `diff` beside its block.
  Requiring the numbers to climb, and to be followed by gutter padding rather
  than by a word, is what keeps `13 warnings` and `2026-07-21` out of diffs.
- An **ellipsis** anywhere in a block sets `truncated`: the agent said this is
  not all of it.
- A **quote** line is reasoning drawn as a tree; it degrades to `text` rather
  than inventing a type outside the closed set.
- Everything else merges into `text`.

Two invariants are tested rather than intended. Every part carries
`fallback_text`, the source lines verbatim; and every non-blank source line lands
in exactly one part's `fallback_text`, in order. A dictionary that drifts when an
agent upgrades therefore loses structure and cannot lose content. The fixture
snapshots in `tests/fixtures/` pin each dictionary's output so that drift shows
up as a reviewable diff; re-pin with `UPDATE_PART_SNAPSHOTS=1 cargo test`.

**Chat-view rule: frozen bottom areas are blanked.** Before `/parts` normalizes
a pane, every Claude Code prompt box but the last -- a rule, a `❯` line, a rule
-- is blanked together with what is drawn around it: a spinner row, a feedback
box and a right-aligned notice above it, the mode line and the agent roster
below. Working on the normal screen, Claude Code leaves one such frozen copy in
the terminal's real history each time it redraws a bottom area taller than it
can erase; the last box is the live one. Rows are blanked rather than removed,
so `range` still indexes the raw text, and the raw output routes are unchanged:
they serve the pane's text exactly. A sent prompt in the transcript (`❯` without
rules) and `✻ Waiting for N background agents` banners are never touched.

## Native protocol adapters (v1.4)

Some agents leave more behind than a screen. opencode runs an HTTP server beside
its TUI, and Codex speaks a JSON-RPC app-server. Where one of those answers,
reading it beats reading the terminal: a tool's **exit code**, the **patch** an
edit produced, the **checklist** a todo write submitted and any **pending
permission** arrive as data rather than as glyphs a table has to infer from.

`src/native.rs` is one adapter per protocol, keyed the same way the dictionaries
and the composer tables are. What it emits is the same closed part set through
the same `Part` type — an adapter has no way to invent a type, because it builds
parts through `parts::Assembler` and the assembler only knows the set in the
table above.

| adapter | protocol | read off |
|---|---|---|
| `opencode` | opencode server API (`GET /doc` OpenAPI 3.1) | opencode 1.18.0's own server, live |
| `codex` | app-server JSON-RPC (`codex app-server generate-json-schema`) | not wired yet |

The mapping, and where each piece comes from:

| opencode | part | source of truth |
|---|---|---|
| `text` on a user message | `prompt` | `Message.info.role` |
| `text`, `reasoning` | `text` | reasoning has no type in the closed set, so it degrades exactly as a drawn thinking tree does |
| `tool` | `tool-block` | `ToolPart.tool`, `ToolState.title` for the input, `ToolState.output` for the result |
| `tool` status | `ok` / `error` / `running` | `ToolState.status`, and `metadata.exit` where a shell tool reported one |
| `tool` with `metadata.todos` | `todo` | the payload's shape, not the tool's name |
| `tool` with `metadata.filediff` | `diff` beside its block | `filediff.file` and `filediff.patch` |
| `PermissionRequest` | `approval` | `GET /permission`, filtered to the pane's session |
| `step-start`, `step-finish`, `snapshot`, `agent`, `compaction`, `retry` | — | opencode's own renderer state; no text a user reads |

### The invariants on a path with no terminal

Both hard rules are stated in terms of source rows, and a protocol has none. The
adapter therefore **renders** each part into lines and makes that rendering the
source: `parts::Assembler` appends the lines to one transcript, pins the part's
span to the rows they landed on, and sets `fallback_text` to those rows verbatim.
Byte fidelity and per-line coverage then hold *by construction*, and the same
two tests check an adapter that check a dictionary. The rendering deliberately
imitates what the dictionaries read back — `Tool(input)` over indented results,
`☐`/`☑` for a checklist — so a client showing `fallback_text` cannot tell which
source answered.

`range` is the one thing that means something different: for a dictionary read
it is terminal rows, for a native read it is rows of that rendering, which a
client reconstructs by joining the parts' `fallback_text` with newlines.
`data.pane.parts` says which, and `data.source` says it again on the payload.

### Detection, and why it is configuration

`data.pane.parts` is `"native"` only when a protocol actually answered.
Discovery is a configured endpoint (`HERDR_GATEWAY_OPENCODE_URL`) plus a probe
of `GET /global/health`, not a port scan: opencode binds an ephemeral port by
default and publishes it nowhere the gateway may read, and guessing at ports on
the host is exactly the kind of probing the rest of this gateway refuses to do.
Every step may fail — no endpoint, nothing listening, no session in this pane's
workspace — and every failure falls through to the dictionary. **A native
adapter can add structure to a pane and can never take one away**, which is what
makes it safe to ship before every agent has one.

## The `approval` part (v1.4)

Approvals shipped in v1.1 as their own endpoint precisely because the part set
was closed and spending a type on them was a v2 decision. v1.4 spends it, under
the same rules as every other addition: closed set, mandatory `fallback_text`,
minor bump.

```json
{ "type": "approval", "approval_id": "per_f9f2…",
  "prompt": "Allow bash?", "tool": "bash",
  "context": ["echo native-approval-probe"],
  "options": [ { "index": 1, "label": "Approve", "decision": "allow" },
               { "index": 2, "label": "Approve and don't ask again", "decision": "allow_always" },
               { "index": 3, "label": "Deny", "decision": "deny" } ],
  "fallback_text": "Allow bash?\n  echo native-approval-probe\n1. Approve\n2. Approve and don't ask again\n3. Deny" }
```

Three things are deliberate. The **decision vocabulary is the one the drawn-menu
detector already speaks**, so a client dispatches on one set of words whichever
source raised the request. The **labels are the gateway's own**, never the
agent's — an agent's wording for "always" routinely embeds the command it would
save (`don't ask again for: npm install *`), which is the same reason push
payloads carry no agent text. And the **`fallback_text` is the menu the agent
would have drawn**, so a client that has never heard of the type still shows the
user the question and the answers.

Because `label` and `prompt` are the gateway's own words rather than the agent's,
they are also the only fields here that have a **language**. The payload above is
the `en` rendering; a request carrying `X-Muqun-Locale: zh-TW` gets the same
shape with the prompt and labels in Traditional Chinese: the zh-TW renderings of
`Allow bash?`, `Approve`, `Approve and don't ask again` and `Deny`.
Nothing else moves: `decision`, `approval_id`, `tool` and `context` are wire
vocabulary or the agent's own text, and `fallback_text` is rendered from whatever
the labels resolved to, so it stays consistent with them. See `src/i18n.rs` for
the resolution order, for the other nine languages, and for why `zh-Hans` and
`zh-CN` land on their own Simplified table and never on `zh-TW`.

It is emitted **where an agent exposes approval state**, which today means the
native path. A pane read through a marker dictionary keeps its menu on
`GET/POST .../approval`: the menu is already transcript rows there, and the
approval endpoint carries the cursor position and the fingerprint that a drawn
menu needs and a protocol does not. The approval endpoints are native-aware too
— for a pane with a live adapter they answer from the protocol and reply by
request id, so answering sends **no keystrokes** and cannot land on the wrong
row because the menu moved between the read and the answer.

## Composer capabilities (v1.3)

The app's composer offers slash commands and `@` file mentions from the pane's
`composer` descriptor. `src/terminal/command_catalog.rs` reads a validated local
snapshot downloaded by `muqun-gateway commands update`; descriptor reads do not
contact the network. Each command has `source: "catalog"`. The snapshot's agent
and version determine `captured_from`, so changing the CLI binary does not
silently relabel an older command catalog as current.

`src/terminal/composer.rs` retains agent profiles for file-mention support and
legacy capture metadata. Its historical builtin command arrays are not the
source of slash-command suggestions. A known profile without a cached catalog
returns an empty `slash_commands` array; an agent with neither a profile nor a
catalog has no composer descriptor. Workspace skills and command files are not
merged into suggestions.

### Pane skills

In every composer `$` is the App's skills entry, the same for every agent; `/`
is the agent's own commands and `@` files or computers. The App never types an
agent's skill syntax: it lists the skills and names one, and how the agent
runs it is the gateway's job. Both halves are announced as `pane_skills`.

The pane shortcuts answer (`GET .../panes/{paneId}/shortcuts`) carries the list
and whether `@` file mentions mean anything to the pane's agent:

```json
{
  "skills": [
    { "name": "commit", "description": "Commit the current changes", "source": "user" },
    { "name": "release", "description": "", "source": "workspace" }
  ],
  "file_mentions": true
}
```

`file_mentions` is the pane agent's composer descriptor value, false for a
plain shell or an unknown program.

`POST /api/sessions/{sessionId}/agents/{target}/skill` runs one:

```json
{ "skill": "commit", "args": "only the docs" }
```

`skill` must be a name the list carries right now (one token,
`^[A-Za-z0-9][A-Za-z0-9._:-]*$`, at most 128 bytes); `args` is optional, one
line of at most 4096 bytes without control characters. The gateway types the
agent's own line, submits it through the same path as `.../send` once (an
ambiguous delivery is never retried), and answers as `.../send` does.
Refusals:

| Status | `error.code` | When |
| --- | --- | --- |
| 400 | `invalid_skill` | `skill` is not one plain token |
| 400 | `invalid_args` | `args` spans lines, has a control character or is too long |
| 409 | `skills_unsupported` | the agent takes no skill from the gateway (OpenCode, unknown agents, plain shells) |
| 404 | `skill_not_found` | the pane's list has no skill by that name |

A target that is not a live agent, and a failed delivery, answer as
`.../send` does.

Where each agent's skills are read from, and which side wins a name both
define:

| Agent | User directories | Workspace directories | A name both define |
| --- | --- | --- | --- |
| Claude Code | `$CLAUDE_CONFIG_DIR/skills`, default `~/.claude/skills` | `.claude/skills` | user wins |
| Codex | `~/.agents/skills`, `$CODEX_HOME/skills` (default `~/.codex/skills`) | `.codex/skills`, `.agents/skills` | workspace wins |
| Qoder | `~/.qoder/skills` | `.qoder/skills`, `.agents/skills` | user wins |

Claude Code's documented skill locations are `.claude/skills` directories
(personal, project and nested); `.agents/skills` is not one of them, so it is
not read for Claude Code.

Workspace directories are read in the pane's cwd and each parent up to its
checkout root (only the cwd outside a checkout, never the home directory),
nearest first. Each skill is a `<dir>/SKILL.md` whose front matter `name` and
`description` are used, the directory name standing in for a missing or
unusable `name`. Every manifest must canonicalize inside its fence: the home
directory for a user directory (so a skill linked between agents' directories
is read), the directory level it was found under for a workspace one. Entries
are deduplicated by name, sorted by name and capped at 500; a name the
gateway would not type is left out, and an unreadable directory or manifest
is skipped.

OpenCode always answers `skills: []`: its skills
reach the model through its `skill` tool, and its prompt's `@` skill reference
is a picker mark that text typed into the pane cannot make. Unknown agents and
plain shells answer the same way.

The catalog parser bounds download size, command count, names, descriptions and
argument hints. An invalid download is refused before replacing a cached file.
An installed CLI version, a downloaded command catalog and a verified protocol
baseline are separate compatibility facts.

## Pane context and git (v1.5)

Three read-only pane routes in the same envelope, behind two capabilities on
`/api/health`: `pane_context` and `git_diff`. They are facts about one pane,
read on demand; nothing about them is pushed over the stream.

`GET .../panes/{paneId}/context` is the join a client used to make for itself
out of the pane, `recent-cwds` and the shortcuts: the working directory, whether
it is inside the fence the asset and file routes use, the checkout it belongs to
— branch, upstream, ahead/behind, abbreviated head, changed-file count — or
`null`, and the agent running there — kind, status, foreground command, whether
this gateway has a profile for it — or `null` for a plain shell. A capability is
a static promise about the API and lives on `/api/health`; a fact is something
observed about one pane and lives here. A working directory is a fact, so there
is no per-directory capability, and whether a client shows a diff icon is its
own decision from `git_diff` being announced and `git` being non-null.

`GET .../panes/{paneId}/git/status` and `GET .../panes/{paneId}/git/diff` are
`src/git.rs`: `git status --porcelain=v2 -z --branch` plus `git diff --numstat
HEAD` for the list, `git diff -M -U<n> HEAD -- <path>` for one file, an
untracked file rendered against `/dev/null`. Working tree against `HEAD`,
staged and unstaged together, because "what did the agent change" is one
question. The list is structured JSON; the patch is the raw unified text, on
purpose — measured in the app repository, a line-oriented parser on the phone is
cheaper than `JSON.parse` of the same rows pre-structured, on a payload half
the size. A patch is paged by `from`/`lines` (4000 at most). A page is cut back to
the nearest hunk or file boundary when one lies past the middle of the page, so
a page normally starts on `@@` and parses on its own; a single hunk longer than
a page (every third line of a file changed is one hunk) is cut raw, and the
reader carries the line counters from one page into the next rather than being
handed four header lines and a "more" button. A rename is diffed with both
paths named (`old_path`), because with the new path alone as the pathspec git
renders a brand-new file.

The rules that keep it safe are the ones the file search already has: the
directory is the pane's fenced root, never a client value; the checkout is
`rev-parse --show-toplevel` from there and must itself pass the fence, so a home
directory that is a dotfiles repository is not a checkout; `path` is the one
client value that reaches git — relative, no `.` or `..` components, not
starting with `-`, after a literal `--` — and an untracked path must be a
regular file (not a symlink, which `--no-index` would read through) canonicalizing
inside the checkout. Every process has a five-second timeout, an 8 MiB stdout
cap and `kill_on_drop`; `--no-optional-locks` keeps a status from taking
`index.lock` from the agent working in the same checkout; git's stderr goes to
the log and never to a client.

### Changes (git)

Capability `pane_vcs_files`, and `features.vcsFiles` in `planes.terminal` of
`/api/discovery`. The agent sessions' three Changes routes, on a pane:

- `GET /api/sessions/{sessionId}/panes/{paneId}/vcs/files?mode=working|branch`
- `GET /api/sessions/{sessionId}/panes/{paneId}/vcs/file?mode=&path=&context=`
- `POST /api/sessions/{sessionId}/panes/{paneId}/vcs/discard` `{ "path" }` —
  device token required, like every pane write; logged at info.

Payloads, limits, path rules, statuses and error codes are those of
`docs/agent-api.md`, "Changes (git)": the handler bodies are shared
(`src/platform/vcs_routes.rs`), so the two cannot drift. Only where the
checkout comes from, and what "gone" means, differ:

- The checkout is `git rev-parse --show-toplevel` from the cwd the terminal
  backend reports for the pane (`pane.get`, the cwd `shortcuts` scopes by).
  Like the agent routes and unlike `git/status`, there is no fence: a pane in a
  home directory that is a dotfiles repository lists it, and discard there is
  refused with `403 repository_is_home`.
- A pane the backend does not know is `404 unknown_pane`, where an agent
  session answers `404 workspace_missing`.
- A pane that reports no cwd, whose cwd has been deleted, or whose cwd is in no
  checkout is "not a repository": `vcs/files` answers `200` with
  `vcs: null, reason: "not_a_repository"`, and `vcs/file` and `vcs/discard`
  answer `404 not_a_repository`, exactly as an agent session outside a
  checkout does.

`git/status` and `git/diff` above are unchanged and stay for older apps.

## Asset

Anything the agent produced that exists as a file and the user may want to see.

```json
{ "id": "as_9f2c…", "path": "/Users/…/report.md", "name": "report.md",
  "kind": "markdown", "mime": "text/markdown", "size": 6180,
  "modified_unix_ms": 1785100000000,
  "origin": { "session_id": "default", "pane_id": "wM:p1", "workspace_id": "wM" },
  "previewable": true }
```

`kind` is sniffed (same discipline as uploads): `image | audio | markdown | text |
pdf | binary`. `previewable` tells the client whether `GET /api/assets/{id}/content`
will stream something renderable. Audio signatures include WAV, MP3, AAC,
audio-branded M4A, FLAC and Ogg Vorbis/Opus; extensions alone never enable a
preview. Generic MP4, AVI and Ogg Theora remain binary without a preview. The
content endpoint retains device authentication, workspace fencing and its
32 MiB ceiling. Native playback format support is the client's responsibility.

### Endpoints (additive)

- `GET /api/sessions/{sid}/assets?since=&limit=&kind=` — recent artifacts,
  newest first. Fed by the herdr `worktree.*` events the gateway already
  subscribes to; falls back to an mtime scan of workspace roots. `kind=` is a
  comma-separated allow-list of the kinds above, applied while the listing is
  walked rather than to a page already cut, so `kind=image&limit=50` is the 50
  newest images and not the images among the 50 newest files. Absent or empty
  filters nothing; an unknown kind matches nothing; the applied list comes back
  as `data.kind`.
- `GET /api/assets/{id}/content` — streams the file. Read-only. Path must
  canonicalize inside a session workspace root (no symlink escape), size-capped,
  kind re-sniffed on read. 404 outside roots, 415 for kinds with no preview.
- `GET /api/sessions/{sid}/panes/{pid}/parts?lines=` — the normalized
  transcript, read from the pane's own `recent-unwrapped` text (the dictionaries
  key off line starts, so an unwrapped read is the only sensible source).
  `data.pane` carries the per-pane capability descriptor above, with
  `parts: "text"` when no dictionary covers the pane. The raw ANSI endpoints
  remain forever (fallback path).
- `GET /api/sessions/{sid}/panes/{pid}/files?query=&limit=` — fuzzy path search
  for `@` mentions. Paths only: a relative path, its name, and a `kind` guessed
  from the name, never contents and never an absolute path. The only directory
  searched is the pane's own cwd as Herdr reports it, canonicalized, which is
  the same fence the asset API is gated on; symlinks are not followed, and dot,
  dependency and build directories are skipped, so nothing outside the root can
  be named. Limit defaults to 20 and caps at 50. A pane with no workspace — the
  filesystem root, the home directory, a pane Herdr does not list — answers with
  an empty list and `root: null` rather than an error, so this cannot be used to
  probe the host.
- SSE additions: `asset.created`, `parts.updated` events on the existing stream.

### Images in agent text (`image_assets`)

An agent that renders a chart and answers `![flow](./out/flow.png)` -- or
`file:///home/me/work/out/flow.png`, or the bare absolute path -- has written a
reference only its own host can follow. The text is passed through exactly as
written (copy, export and "copy as markdown" keep the original paths). Instead,
every agent `text` part whose markdown embeds images by host path carries a
resolution map next to `attachments`:

```json
{ "id": "msg_…:t0", "role": "assistant",
  "part": { "type": "text", "text": "![flow](./out/flow.png \"Flow\")" },
  "image_assets": [
    { "src": "./out/flow.png", "asset_id": "as_3be1…",
      "url": "/api/assets/as_3be1…/content", "mime": "image/png",
      "width": 1280, "height": 720 } ] }
```

- Sources are the destination of `![alt](dest "title")` (without a `<…>`
  wrapper) and the `src` of an HTML `<img>`, outside fenced code blocks and
  inline code spans. `src` is the destination exactly as written, so a client
  finds it again verbatim and swaps in `url` when it renders.
- A relative source is resolved against the session's `directory`; an absolute
  path and a `file://` URL (percent-decoded, `localhost` host allowed) as they
  are; `~/` against the gateway account's home. Percent-encoded relative paths
  are tried raw first, then decoded.
- Listed only when the path canonicalizes to a regular file strictly inside the
  canonical session directory (never the filesystem root) and its bytes sniff
  as an image. Web URLs, data URIs, protocol-relative URLs, gateway URLs already
  in the text, traversal or symlinks out of the directory, missing files and
  non-images are simply absent; a client shows those as it always did (the alt
  text, for an image it cannot load).
- `asset_id` is the same path-derived id the workspace index uses, and
  `GET /api/assets/{asset_id}/content` serves it: the gateway remembers each
  image it listed with the directory that fenced it and re-checks containment
  at read time, so a file moved out or replaced by a symlink is a 404. That
  memory is a bounded window refilled by every read of the timeline, so after a
  gateway restart an id is served again once the session has been read.
- `width`/`height` come from the image header when it is cheap to read (PNG,
  GIF, WebP, JPEG within the first 8 KiB) and are omitted otherwise.
- Attached on the way out -- `GET /api/agent-sessions/{asid}` (the snapshot's
  timeline), `/timeline`, `/events` replay, the per-session SSE stream and
  `/api/ws` -- and never stored, so it applies to every agent backend
  (OpenCode, T3 Code, DeepSeek) alike. Absent when a part has nothing to list;
  an older gateway never sends it, and `capabilities.message_image_assets` says
  this one does.

## Agent audio outputs

`capabilities.agent_audio_assets` announces authenticated audio resolution for
tool file outputs. `GET /api/agent-sessions/{asid}/audio-asset?uri=...` resolves
the file inside the session's server-owned directory and returns `data.asset`
using the ordinary asset metadata shape. Relative paths, absolute paths and
`file://` URIs are accepted only within that directory; remote URLs, non-audio
bytes and paths outside it return 404. No client-supplied directory is trusted.

The opaque asset id uses the existing authenticated content endpoint. Containment
is checked again when content is read, including symlink replacements, and the
32 MiB content limit applies. This capability does not include video playback.

## Rollout slices

1. **v1.0 — assets first** (no dictionaries needed): asset listing + content
   endpoints + `asset-ref` inline detection for paths printed in output. App
   ships the Artifacts entry + markdown/image/text viewers.
2. **v1.1 — parts for Claude + Qoder** via marker dictionaries. Gateway side
   shipped: dictionaries, the parts endpoint, and fixture snapshots pinned per
   agent version. App side renders the parts with the fallback path one tap away.
3. **v1.2 — mainstream dictionaries.** Codex and opencode shipped, each pinned
   to a fixture captured from a live pane. Herdr's agent-detection manifests
   (`~/.local/state/herdr/agent-detection/`) are the ecosystem-maintained agent
   list this tracks, and a test fails if a dictionary is keyed on a name no
   manifest reports; it also prints the manifests with no dictionary yet.
   Gemini CLI, Copilot CLI and Cursor Agent are the remaining ones, and are
   waiting on captured output — the manifests carry state-detection patterns,
   not transcript glyphs, so a table cannot be written from them alone.
4. **v1.3 — composer capabilities.** A slash-command table per agent kind, the
   workspace's own skills and commands discovered under the asset fence, and
   the `@` file search endpoint. Additive: the pane descriptor gains a field and
   one endpoint appears, and no existing payload changed shape.
5. **v1.4 / v2 — native protocol adapters.** The opencode server adapter ships,
   pinned to a session captured off opencode 1.18.0's own server, and the
   `approval` part type lands with it. Codex's app-server is the next one: its
   protocol is generated locally (`codex app-server generate-json-schema`, codex
   0.145.0), so the table above can be written from the schema rather than from
   captured output — but it is stdio JSON-RPC per process rather than one HTTP
   server per host, so attaching to the app-server a pane is already talking to
   is an open question the opencode adapter did not have to answer.
6. **v1.5 — pane context and git.** One route that says where a pane is and
   what runs in it, and two that read the checkout it is in: the changed-file
   list and one file's patch a page at a time. Additive: two capability strings
   and three routes, no existing payload changed shape.

## Non-goals (v1)

- No write operations through the asset API.
- No agent-specific types on the wire, ever.
- No attempt to normalize full-screen TUI apps (nvim etc.) — those stay raw
  terminal, which the model's fallback already handles.
