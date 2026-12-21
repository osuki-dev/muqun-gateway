# Muqun Desktop v0.1.1

Muqun Desktop v0.1.1 is the stable desktop client for macOS (Apple silicon, signed and notarized) and Linux (`x86_64`), pairing automatically with the local Muqun Gateway and linked computers. This release introduces channel-aligned automatic local Gateway installation and updates, persistent `@Bot` multi-Bot resident sessions, a redesigned Context and quota inspector, dynamic session directory moves, and cleaner timeline cards.

## Highlights and fixes

### Channel-aligned automatic local Gateway setup and updates

- **Automatic first-launch provisioning.** When a packaged Desktop starts on a computer without a local Gateway, it automatically downloads, verifies, installs and starts the Gateway from the matching release channel (`stable` for stable Desktop, `preview` for preview Desktop) with live byte-level progress. If an installed local Gateway is stopped, Desktop starts it automatically on launch.
- **Automatic channel-aligned Gateway updates.** On startup (including immediately after Desktop updates itself and restarts) and during periodic background checks, Desktop checks the local Gateway against its matching release channel (`stable` or `preview`) without ever downgrading a newer build. When idle, Desktop updates the local Gateway automatically via `/api/system/update` (`gateway_update_progress_v1`, falling back to the packaged installer for older Gateways); if an agent turn is running, the update waits peacefully until the Gateway is idle.

### Persistent Named Bots (`@Bot`) and sidebar management

- **Multi-Bot `@` mentions without focus jumps.** Mention one or several `@Bot` profiles in a single message from any conversation or from Home (`Bots` tab in the `@` picker). Sending from an active session keeps focus in the current conversation, records a navigable trail link to each Bot's resident session, and delivers completion cards back into the calling conversation.
- **Draft and attachment safety.** Unsent composer text, mention pills and staged attachments are retained until every `@Bot` dispatch in the turn is accepted, and restored automatically if a dispatch fails. Gateways without `agent_orchestration_bot_sessions_v1` display a localized upgrade notice without clearing the composer. When starting from Home without an explicit folder, each mentioned Bot resolves its own agent's default working directory.
- **Sidebar `Bots` and `Running` views.** Named Bot backing sessions stay out of ordinary project trees and live in a dedicated collapsible **Bots** section above **Running** (across single-computer and **All computers** views), while active or waiting Bot turns also appear in **Running** under the Bot's name.

### Timeline, Context panel, quotas and working directories

- **Compact inter-turn orchestration and handoff cards.** Shepherd review-feedback, verification-retry and Bot-reminder prompts injected between turns render as compact, folded-by-default inter-turn cards rather than full-width user bubbles. Plain-text code fences (`text`) wrap cleanly inside narrow panes, and user message bubbles preserve their trailing-side maximum width and indent in split-tile layouts.
- **Redesigned Context and quota inspector.** Theme-aware cards display context window usage, token breakdowns, and bucket-aware account quotas. Antigravity model catalogs and quotas match per model/bucket (excluding image-only buckets from chat availability), and Pi quotas match per provider without masking exhausted single-account buckets.
- **Dynamic working directory changes.** Sessions running on OpenCode or Pi offer **Change working directory…** in the session menu, refreshing Git state, file search and inspector panels in place. Stale timeline group lookups during live Pi row re-keying trigger a clean timeline resync instead of flashing an error toast.

## Compatibility, bundled `herdr-core` and restart

- **Gateway and App compatibility:** Works best with Muqun Gateway `v0.14.1` (bundled `herdr-core` `0.1.23`, protocol generation `1`) and the stable Muqun mobile App on Google Play and iOS. Older Gateways continue to work for existing session and terminal features and display an upgrade notice when optional capabilities (`agent_orchestration_bot_sessions_v1`, `gateway_storage_v1`, `agent_orchestration_scoped_pools_v1`) are unavailable.
- **Upgrade and restart:** Install via `curl -fsSL https://muqun.dev/desktop.sh | sh` or the in-app updater. Restart Desktop once after updating; Desktop will automatically check and update the local Gateway to `v0.14.1` on the `stable` channel when idle. Existing configuration, paired computers, themes and session drafts are preserved without migration steps.
