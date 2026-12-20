# Rune dependency

Muqun Desktop pins the official `anomalyco/rune` dev commit
`c40a8870bebdf2c13d7ab08a0a1b2b86fae3ec33` (2026-12-20 sync).
All Rune crates use that exact URL and revision. The current upstream native
backends require no downstream crates.io patches.

The former `SplitView::sidebar_leading` fork extension is no longer required.
Desktop owns its Home brand affordance in the shell titlebar, using the public
layout interface. GPU integration uses Rune's exported GPU types so its renderer,
effects and WebView surface share the same backend implementation.

Previously carried paste, CJK fallback and Wayland file-drop fixes were already
included upstream before this sync. No local Rune checkout is required by CI.
