# Muqun Desktop v0.1.1

Muqun Desktop v0.1.1 is the native GPU-rendered desktop workspace for macOS (Apple silicon, signed and notarized) and Linux (`x86_64`), connecting all coding agents on your computer and linked machines in one window.

## Highlights

### Automatic local Gateway setup and updates

- **Zero-touch local Gateway management.** Opening Desktop on a new machine automatically downloads, verifies, installs, and starts the local Gateway from the matching release channel (`stable` or `preview`) with live download progress, and automatically starts an installed Gateway if it was stopped.
- **Automatic channel-aligned updates.** On launch (including right after Desktop updates itself) and during periodic idle checks, Desktop automatically keeps the local Gateway updated to the matching release channel without interrupting active agent turns.

### Persistent Named Bots (`@Bot`) and Shepherd orchestration

- **Mention `@Bot` anywhere without losing focus.** Mention one or multiple `@Bot` profiles in a single message from any session or from Home. Your current conversation stays focused while each Bot works in its own persistent session and delivers a compact update card back when finished. Unsent drafts and attachments are preserved until every dispatch is accepted.
- **Dedicated `Bots` and `Running` sidebar views.** Manage and open your named Bots directly from the collapsible **Bots** section above **Running** across single-computer and **All computers** views.
- **Clean Shepherd and handoff cards.** Inter-turn review feedback, verification checks, task updates, and cross-agent handoffs appear as compact collapsible cards so conversations stay clean and readable.

### Everyday workspace polish

- **Redesigned Context and quota inspector.** Inspect context window usage, token breakdowns, and per-model / per-provider account quotas in theme-aware cards.
- **In-place folder switching and split panes.** Move idle OpenCode and Pi conversations to a new working directory from the session menu, and keep consistent message bubble layout and plain-text fence wrapping across split-pane views.

## Compatibility and upgrade

- **Compatibility:** Pairs with Muqun Gateway `v0.14.1` (bundled `herdr-core` `0.1.23`) and the official Muqun mobile App on Google Play and iOS.
- **Upgrade:** Install with `curl -fsSL https://muqun.dev/desktop.sh | sh` or via the in-app update card, then reopen Desktop once. Existing settings, paired computers, themes, and drafts are preserved automatically.
