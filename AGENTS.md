# Contributing

Read `CONTEXT.md` for the architecture and existing development conventions.
Write repository documentation, release notes, and skill instructions in
English (UI localization catalogs are separate). Never write or commit
subagent report files or Chinese markdown documents into the repository.
Work on a branch. Complete local development and validation before opening a
pull request. Run `cargo fmt --all -- --check`, `cargo clippy --all-targets
-- -D warnings`, and `cargo test --locked`; report the actual results.
Do not open a ready PR with failed or missing checks.

Agent startup, prompt-delivery and terminal changes also require a real paired App
check, not just mocked protocol replies. For agent sessions (ACP and the native
adapters), use a throwaway session in a scratch directory: verify the agent is ready
before the first prompt is submitted, an actual response, and delivery of a follow-up.
For terminals, use kept terminals on a gateway running from an isolated config and state
directory, so its herdr-core server and socket are its own: verify a terminal opens and
answers input, survives a reconnect (and a gateway restart where the change touches
it), and that typing never moves focus or resizes another viewer's terminal. On the
development Mac, run `proxy_on` in a new terminal before starting AI agents. Ask before
answering trust/approval prompts; never experiment on the user's main gateway, its
herdr-core server or its sessions, and never automatically retry an ambiguous prompt
submission.

## Releases

- Preview publication also requires an explicit user release request. The manually
  dispatched `preview.yml` workflow stamps the next patch version as
  `X.Y.Z-preview.<run number>` in CI, checks and builds the complete matrix, then
  publishes a GitHub prerelease with `make_latest=false`. Its tag preserves the
  reviewed source commit; notes record the exact stamped version and source SHA.
  Keep human-written `release-notes/unreleased.md` current before dispatch. Never
  move an existing preview tag or silently downgrade an installed preview.

- Publish stable releases from reviewed, tested `main` commits by manually
  dispatching `.github/workflows/release.yml` (`product=both|gateway|desktop`,
  or `.github/workflows/desktop-release.yml`) via `workflow_dispatch`.
  Dispatching a release or creating a release tag requires an explicit user
  request to release; a feature request does not authorize publishing a version.
- Every GitHub Release must have human-written release notes covering changes,
  fixes, the bundled herdr-core version, App compatibility, and any required restart
  or migration steps. Commit the version bump and `release-notes/vX.Y.Z.md`
  (and/or `release-notes/desktop-vX.Y.Z.md`) to `main` before dispatching the
  release workflow. Binary attachments and generated commit lists do not replace
  release notes.
- `.github/workflows/release.yml` and `.github/workflows/desktop-release.yml`
  build and verify all expected platform packages before creating the Git tag,
  publishing the GitHub Release once, and mirroring to R2. Verify that the notes
  and every expected binary are present after publishing.
- Add new App-facing features behind explicit capability declarations. Older
  Apps must continue to use existing endpoints, and newer Apps must be able to
  explain when a Gateway upgrade is required for an optional feature.
