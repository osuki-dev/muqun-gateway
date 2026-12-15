# Grok Build ACP Adapter

The adapter drives Grok Build's native ACP stdio server (`grok agent stdio`)
through the Gateway's shared ACP client (protocol 1). Following the November 30,
2026 unification of Cursor and the Grok CLI under **Grok Build** (`grok 2.0+`),
this adapter replaces the former `cursor` ACP adapter while retaining config
and session-route compatibility for legacy `"cursor"` identifiers.

## Protocol Surface

Grok Build exposes `grok agent stdio` over newline-delimited JSON-RPC 2.0:

- `initialize`: returns `agentCapabilities` (`loadSession`, `promptCapabilities.image`,
  `mcpCapabilities.http/sse`, `sessionCapabilities.{list,resume,close}`),
  `authMethods` (`cached_token` from `~/.grok/auth.json`), and pre-session
  `_meta.modelState.availableModels` + `_meta.availableCommands`.
- `session/new`, `session/load`, `session/list`: manage sessions directly using
  the stored `cached_token` without an interactive `authenticate` RPC round-trip.
- `session/set_config_option`: selects `model` and `reasoning_effort` (`low`,
  `medium`, `high`, `xhigh`, `max`).
- `session/prompt`, `session/update`, `session/request_permission`,
  `session/cancel`: standard ACP turn execution and permission mediation.
- `--always-approve`: launch-scoped auto-approve flag (`grok --always-approve agent stdio`).

## Configuration and Process Ownership

The canonical provider id, kind, and discovery id are `grok`; the display name
is `Grok Build`. Legacy `"cursor"` config blocks in `config.json` deserialize as
an alias of `grok`:

```json
{ "grok": { "enabled": true, "binary": "/absolute/path/to/grok", "idle_timeout_secs": 300 } }
```

Discovery probes `grok` (or a Grok Build `agent` symlink) on `PATH` with a
bounded `--version` check and reads the pre-session model catalog from a cold
`grok agent stdio` `initialize` handshake without creating a session on disk.
Each active session owns a private `grok agent stdio` child that retires after
`idle_timeout_secs` (default 300 s) of verified idleness.

## Sign-in and Account Limits

- **Sign-in check**: Before launching a session child, Gateway runs
  `grok whoami` (`NO_OPEN_BROWSER=1`, 20 s bound) so an unauthenticated host
  never opens a browser flow. Unauthenticated hosts fail fast with:
  `Grok Build is not signed in on this computer; run 'grok login' in a terminal`.
- **Account limits**: `grok usage --json` (`NO_OPEN_BROWSER=1`, 15 s bound)
  reads the current subscription tier (`plan`), billing `period`, `usedPercent`,
  `resetsAt`, and `payAsYouGo` status directly.

## Offline Session Store

Offline listing and transcript recovery read `~/.grok/agent-host/sessions/<id>/`
(`meta.json` and `session.sqlite` `ItemTable`/`cursorDiskKV` Merkle blobs) in
read-only mode, with fallback to legacy `~/.cursor/acp-sessions/<id>/store.db`
stores for pre-migration transcripts.
