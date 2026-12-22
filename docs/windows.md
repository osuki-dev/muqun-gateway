# Native Windows support

Status, checked 2026-12-21: **supported in CI, preview and release workflows
(Windows 10 1809 / Build 17763+ and Windows 11, 64-bit, matching Bun and Win32
ConPTY).** `install.ps1` (`powershell -c "irm https://muqun.dev/gateway.ps1 | iex"`)
and `install-desktop.ps1` (`powershell -c "irm https://muqun.dev/desktop.ps1 | iex"`)
install, update, and register Muqun Gateway and Muqun Desktop in user scope
without administrator privileges; `release.yml`, `preview.yml`, `desktop-ci.yml`,
`desktop-release.yml`, and `desktop-preview.yml` build and attach the Windows
x86_64 binaries (`muqun-gateway-x86_64-pc-windows-msvc.exe` and
`muqun-desktop-windows-x86_64.zip` with `.sha256` sidecars) and mirror them to R2.

Target: Windows 10 1809 (Build 17763) / Windows Server 2019 and Windows 11,
64-bit (`x64`, plus `ARM64` under Windows x64 emulation). Build 17763 is the
exact floor shared by Bun on Windows, Win32 ConPTY (`CreatePseudoConsole`), and
headless `conhost.exe --headless`. Native `aarch64-pc-windows-msvc` builds can
come later.

## Scope: agents and built-in ConPTY terminals

Most agents the gateway drives run as native processes or local services: the
Codex app-server, the OpenCode HTTP service, the T3 server, the DeepSeek
harness, and ACP agents over stdio. Interactive terminals for Muqun Desktop and
paired Apps run directly inside the gateway over `GET /api/pty/ws`
(`remote_pty_v1`) via built-in Win32 ConPTY (`CreatePseudoConsole`), requiring
no external terminal daemon.

**Kept (`herdr-core`) terminals remain Unix-only.** `main` removed the tmux and
Herdr socket backends; the built-in `herdr-core` persistent terminal server is
Unix-only, so on Windows the gateway opens ephemeral ConPTY shells (`pwsh.exe`,
`powershell.exe`, or `%COMSPEC%`) over `/api/pty/ws`. Agents with no Windows
build (fx) are left out of the plan.

## Upstream availability on Windows

Checked on 2026-10-31 against each project's release assets and docs.

| Agent / tool | Native Windows today? | How the gateway would reach it | Source |
|---|---|---|---|
| OpenCode 2.2.5 | **Yes**: x64, x64-baseline, arm64 zips; npm `@opencode/cli` has `cli-windows-x64`/`-arm64` | `opencode service start` serves localhost HTTP (default port 28894 on Windows) and writes `%USERPROFILE%\.local\state\opencode\service.json`, the path `discovery.rs` already reads. **Verified in a local VM** (see below). | [releases v2.2.5](https://github.com/anomalyco/opencode/releases/tag/v2.2.5) |
| Codex CLI 0.166 | **Yes**: `codex-x86_64-pc-windows-msvc.exe`, arm64, npm `@openai/codex` | `app-server` over stdio works anywhere. `--listen unix://` also works on Windows (AF_UNIX via `uds_windows`, both sides unelevated), so adopting the shared daemon could be ported later. | [releases rust-v0.166.0](https://github.com/openai/codex/releases/tag/rust-v0.166.0) |
| T3 Code 0.1.6 | **Yes**: `t3-0.1.6-win32-{x64,arm64}.zip`, desktop exe | Local HTTP/WebSocket server. What `t3 service install` does on Windows is unverified. | [releases v0.1.6](https://github.com/pingdotgg/t3code/releases/tag/v0.1.6) |
| DeepSeek harness `@deepseek-ai/dsh` 0.2.1-rc.5 | **Yes**, through Node (no native binary) | ACP over stdio. Its shell tool calls `pwsh`, so it probably needs PowerShell 7 (unverified). | [npm](https://www.npmjs.com/package/@deepseek-ai/dsh) |
| Qoder CLI 1.1.81 | **Yes**, x64 only (arm64 "temporarily not supported") | `qodercli --acp` over stdio. npm installs a `.cmd` shim. | [docs](https://docs.qoder.com/cli/acp) |
| Pi 1.4.0 | **Yes**: `pi-windows-{x64,arm64}.zip` | `--mode rpc` over stdio. **Its bash tool needs Git Bash.** | [Windows docs](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/windows.md) |
| Claude Code through `claude-agent-acp` 0.99.1 | **Yes**: Claude Code is native (Windows 10 1809+, x64/arm64); the adapter is a Node script (Node ≥ 22) | ACP over stdio, spawned through `node` or npm's `.cmd` shim | [npm](https://www.npmjs.com/package/@agentclientprotocol/claude-agent-acp), [setup](https://code.claude.com/docs/en/setup) |
| Antigravity `agy` 1.4.12 | Binary **yes** (`cli_windows_x64.exe`, arm64). Whether `agy acp` works there is **unverified**. | ACP over stdio | [install.ps1](https://antigravity.google/cli/install.ps1) |
| Herdr 0.9.5 (out of scope) | Yes, x86_64 only (`herdr-windows-x86_64.zip`) | Named-pipe IPC. Not used: `muqun-gateway` embeds Win32 ConPTY directly for `/api/pty/ws`. | [docs](https://herdr.dev/docs/windows-beta/) |
| Tailscale | **Yes** | `tailscale serve` of a port needs no elevation; serving a path or socket needs an elevated caller | [CLI docs](https://tailscale.com/kb/1080/cli) |

## Current state of this repository

- **Compiles on Windows: yes, as of this branch**, for both `muqun-gateway`
  and `muqun-desktop` (debug build, `cargo clippy --workspace --all-targets
  -- -D warnings` clean on Windows 11 x64; the gateway binary runs). This
  branch was rebased onto current `main` (desktop v2, tmux backends removed,
  herdr-core only), so the removed components (tmux/Herdr socket backends,
  `pane_agent`, the old git-worktree helpers) stay removed — their Windows
  hunks from the original phase-0 branch were dropped rather than carried
  over. On `main` before this branch, the first `windows-latest` run failed:
  clippy found **47 errors in the gateway binary and 113 in the test target**
  (117 distinct messages). The **CI evidence** section below has the results
  after this branch.
- What this branch changes, with Unix behavior unchanged:
  - `.github/workflows/ci.yml` runs workspace clippy (`--all-targets -D warnings`)
    on Windows for every code PR and automatically runs the Windows Desktop and
    Gateway test suites when platform, terminal, build, installer, dependency,
    or CI files change.
  - `.gitattributes` keeps LF endings, because fixtures are compared byte for
    byte.
  - `state_lock` and the `config.json` lock take a real `LockFileEx` lock on
    Windows (`File::try_lock`), with the same retry budget as `flock`.
    `acquire_strict` is ported too.
  - `validate_relative_path` refuses `\` and `:` on Windows (`..\x`, `C:x`).
    Paths sent to the App and to git are always joined with `/`
    (`git::slash_path`).
  - Untracked-file line counts open reparse points rather than following
    them. Discard refuses a symlinked parent before removing; this is weaker
    than the Unix `openat`/`unlinkat` walk, and the code says so.
  - Windows stubs: self-update, the Herdr socket transport, POSIX signals and
    launchd liveness return "not supported" or `false` instead of failing to
    compile. The same for Desktop's packaged installers (POSIX shell scripts)
    and its exec-in-place relaunch (spawns the replacement and exits).
  - `login_env::adopt` and `login_path` do nothing on Windows: there is no
    POSIX login shell to probe and no tmux whose locale would need repairing.
  - A missing `config.json` or pairing file says how to initialize the
    gateway (`run \`muqun-gateway setup\``) instead of a bare `os error 2`.
  - Tests that need symlinks, Unix sockets or `#!` scripts are `cfg(unix)`;
    portable test helpers are not gated.

## Blockers by area

Effort: **S** is under a day, **M** is a few days, **L** is a week or more.
Phase numbers refer to the plan below.

| Area | What blocks Windows today | Where | Effort | Phase |
|---|---|---|---|---|
| Compile + CI | Fixed on this branch: Unix-only APIs used without a `cfg` | see above | S (done) | 0 |
| Binary lookup | `find_on_path` and `resolve_binary` join the bare name and never try `PATHEXT` (`.exe`, `.cmd`), so `opencode`, `codex`, `qodercli` and `claude-agent-acp` are not found on `PATH` (the VM run logs the adopted OpenCode service with `binary=unknown`). | `src/agents/tasks.rs` `find_on_path`; `src/agents/runtime.rs` `resolve_binary_in` | S | 1 |
| Spawning npm shims | npm agents install as `.cmd` shims, which `std::process::Command` runs through `cmd.exe` with its own quoting rules. Prefer resolving to `node <script>` or the native `.exe` inside the package. | ACP launcher `src/agents/adapters/acp/client.rs`; Pi `src/agents/adapters/pi/rpc.rs` | S–M | 1 |
| Child process control | ACP, Pi, OpenCode shell-kill and the Codex private app-server use process groups (`process_group(0)`, `killpg`), `SIGSTOP` and `SIGKILL`, `/proc` and `proc_pidinfo`. On Windows they degrade to killing only the direct child, so a turn's grandchildren can outlive a stop. Needs Job Objects (`windows-sys`): one job per agent, closed on stop. | `src/agents/adapters/acp/client.rs`, `src/agents/adapters/codex/process_tree.rs`, `src/agents/adapters/opencode/shell_kill.rs`, `src/agents/runtime/deepseek.rs` | M | 1 |
| Process identity | `/proc/<pid>/stat`, `proc_pidinfo`, `lsof`/`ss` port-to-pid and boot-id checks prove a pid is the process it claims to be. Windows needs `OpenProcess` + `GetProcessTimes` (start time as the incarnation) or `GetExtendedTcpTable`. | `src/terminal/backend/process_identity.rs`, `src/platform/lifecycle.rs`, `src/platform/launchd.rs` `process_alive`, `src/terminal/supervision.rs` | M | 1–2 |
| Codex shared daemon | Adoption is `cfg(unix)` (`/tmp/codex-daemon-<uid>`, peer uid checks). On Windows the gateway falls back to a private stdio app-server. Upstream supports AF_UNIX on Windows, so adoption is portable later; the socket path and DACL checks differ. | `src/agents/adapters/codex/daemon.rs`, `src/agents/runtime/codex.rs` | M | later |
| OpenCode service | Works natively (verified below). **`opencode service start` launched from an SSH session dies when the session ends** (OpenSSH's job object), so the gateway has to start it from a process that outlives the login, or the user starts it from the desktop. | `src/agents/adapters/opencode/discovery.rs` | S | 1 |
| Terminal backends | **Built-in ConPTY (`remote_pty_v1`) done; kept (`herdr-core`) Unix-only.** `muqun-gateway` compiles native Win32 ConPTY (`CreatePseudoConsole`) directly into `GET /api/pty/ws` and advertises `remote_pty_v1` on Windows (`pwsh.exe`, `powershell.exe`, or `%COMSPEC%`, spawned suspended into a kill-on-close Job Object). Persistent kept terminals (`herdr-core`) remain Unix-only (`kept_terminals.supported = false`), and `persistent: true` opens are refused cleanly. | `src/terminal/pty_ws.rs`, `src/platform/metadata.rs` | S (done) | 0 |
| Kept-terminal absence | `setup` writes the default `herdr-core` session entry; on Windows `/api/meta` reports `kept_terminals.supported = false` while advertising `remote_pty_v1` for ephemeral ConPTY terminals, and Desktop opens ephemeral ConPTY tabs with a clear Windows non-kept notice. Paired mobile Apps opening legacy session routes still need graceful handling when no kept session runs. | `src/platform/server.rs`, `src/platform/setup.rs`, `desktop/src/term/gateway_pty.rs` | S–M | 1 |
| State / config dirs | Already portable: `dirs::config_dir()` and `dirs::data_dir()` resolve to `%APPDATA%` (Roaming). Consider `%LOCALAPPDATA%` for state (the SQLCipher store, uploads, image caches), which should not roam. The DB key file relies on 0600 permissions, so Windows needs a user-only DACL or DPAPI. | `src/platform/store.rs`, `src/platform/store/db_key.rs` | S–M | 1 |
| Service install / supervision | **Implemented via Windows Task Scheduler (`\dev.osuki.muqun-gateway`).** `muqun-gateway service install` registers a user-session logon task (`LogonTrigger`, `InteractiveToken`, `LeastPrivilege`, `RestartOnFailure`, `<Hidden>true</Hidden>`) running `conhost.exe --headless "<exe>" run --config "<config>"` so no administrator password is required, agents access the user's profile and credentials, and zero console window appears on the desktop. `Desktop → Settings → Computers → Start at login` also controls it directly. | `src/platform/service.rs`, `src/platform/gateway_control.rs`, `src/platform/setup.rs` | M (done) | 0–2 |
| Detach / `start` / `stop` | `start` detaches with `setsid`; `stop` signals the pid. Windows: `DETACHED_PROCESS \| CREATE_NEW_PROCESS_GROUP \| CREATE_NO_WINDOW`, and stop through a local control request or `TerminateProcess`. | `src/platform/lifecycle.rs` | S–M | 2 |
| Installer | **Implemented in `install.ps1` and `install-desktop.ps1` (modeled after `bun.com/install.ps1` and `install.sh` / `install-desktop.sh`).** Targets Windows 10 1809+ (`Build >= 17763`) 64-bit, verifies SHA-256 and PE64 `0x8664` headers, installs under `%LOCALAPPDATA%\Programs\muqun-gateway\bin` and `%LOCALAPPDATA%\Programs\muqun-desktop`, updates `HKCU:\Environment\Path` safely without expanding `REG_EXPAND_SZ`, registers `HKCU\...\Uninstall` entries and shortcuts, runs `setup` + headless `service install`, and lets packaged Desktop auto-provision/update Gateway via `install-desktop.ps1 --gateway-only` and `install.ps1 --channel <stable\|preview>`. | `install.ps1`, `install-desktop.ps1`, `desktop/scripts/package-windows.ps1`, `desktop/src/platform/{gateway_bootstrap,installer,update}.rs` | M (done) | 0–2 |
| Updater | In-app Desktop updates (`install.ps1` / `install-desktop.ps1`) rename any running `.exe` to `.old`, place the SHA-256-verified `.exe`, and restart cleanly. Native `muqun-gateway update` CLI self-replacement remains Unix-only until ported to rename-and-restart. | `src/platform/update.rs`, `install.ps1`, `install-desktop.ps1` | S–M | 2 |
| Release / preview assets | **Implemented.** `release.yml` and `preview.yml` build and attach `muqun-gateway-x86_64-pc-windows-msvc.exe` (`.sha256`), `desktop-ci.yml` / `desktop-release.yml` / `desktop-preview.yml` build and attach `muqun-desktop-windows-x86_64.zip` (`.sha256`), and `scripts/mirror_release.py` mirrors both to R2 while preserving Unix `manifest.json` backward compatibility. | `.github/workflows/{release,preview,desktop-ci,desktop-release,desktop-preview}.yml`, `scripts/mirror_release.py` | S (done) | 0–3 |
| `manage` TUI | crossterm works on Windows Terminal and conhost. The TUI's width locale (`WidthLocale`, `libc::locale_t`) is `cfg(unix)`. The update and service actions inherit the blockers above. The TUI needs no pty. | `src/platform/manage.rs` | S | 2 |
| Login-shell environment | Fixed on this branch: `login_env::adopt` and `login_path` do nothing on Windows (no POSIX login shell to probe, no tmux locale to repair). | `src/terminal/login_env.rs` | S (done) | 1 |
| Paths in the API | Relative paths are validated and spelled with `/` (this branch). Still to do: absolute workspace roots and cwd slugs that contain `C:\…` (asset roots, `cwd` display, task repo roots) need a pass, plus a test on a drive-letter path. Case-insensitive path comparison for the "inside the workspace" fences. | `src/platform/assets.rs`, `src/platform/git.rs` `stays_inside`, `src/terminal/composer.rs` | M | 1 |
| Symlink fences | Several fences rely on `O_NOFOLLOW`, `openat` or a dev/ino identity. On Windows, open with `FILE_FLAG_OPEN_REPARSE_POINT` and compare the file index (`GetFileInformationByHandle`). Partly done here; `message_images` and uploads still use path checks only. | `src/agents/message_images/originals.rs`, `src/platform/uploads.rs` | M | 1 |
| Console / encoding | Logs are UTF-8; Windows PowerShell 5 decodes child output in the OEM code page (seen in the VM: localized errors arrive as `?`). The gateway never parses console text, so this is cosmetic. Set the console to UTF-8 in the installer, or log to a file. | — | S | 2 |
| Codesigning / SmartScreen | Not required to run. An unsigned `.exe` downloaded in a browser gets the SmartScreen "unknown publisher" prompt. `irm \| iex` downloads carry no Mark of the Web, so no prompt. Signing (Azure Trusted Signing) is optional polish. | — | S–M | 3 |
| LAN pairing / firewall | Binding `0.0.0.0:23847` makes Windows Defender Firewall show an "allow access" prompt on first start (it needs admin to allow, or a user can decline). Tailscale `serve` of a port needs no elevation. The installer should explain this, or add a rule once with consent. | `src/platform/server.rs` | S | 2 |

## Plan

### Phase 0: CI builds (this branch), S

The Windows job compiles, lints and tests on every PR, and uploads an unsigned
`muqun-gateway.exe` as a run artifact.

**What a user gets:** nothing yet. Contributors get a gateway that stays
buildable on Windows.

### Phase 1: usable Windows gateway + ConPTY terminals, manual start, M (about 1–1.5 weeks)

- PATHEXT-aware binary lookup (`.exe`, `.cmd`), and spawning npm `.cmd` shims
  safely, or resolving them to `node <script>` (S).
- Job Objects for agent process trees, so a stop kills the whole turn (M).
- Windows process identity: `OpenProcess` plus process start time (S–M).
- Clean kept-terminal absence in `/health` and `/api/meta` when `herdr-core`
  is absent on Windows, while keeping `remote_pty_v1` enabled for built-in
  Win32 ConPTY terminals (S–M).
- State in `%LOCALAPPDATA%`, with the DB key and pairing files protected by
  a user-only DACL (S–M).
- Starting the OpenCode service so it outlives the shell or SSH session
  that started it (S).
- Smaller items: skip the login-shell probe; a drive-letter pass over
  workspace paths and fences.
- Smoke test on a real machine: pair the App and Desktop, open a ConPTY
  terminal tab, and run one low-effort turn each on OpenCode, Codex, Qoder
  and Claude Code (through `claude-agent-acp`).

**What a user gets:** they download the `.exe` from a CI run, then run
`muqun-gateway setup` and `muqun-gateway run` in a terminal. After pairing
Desktop or the App, they can open ephemeral ConPTY terminals and drive
OpenCode, Codex, T3, Qoder, Pi (with Git Bash), Claude Code and DeepSeek.
Not yet: persistent kept terminals (`herdr-core` is Unix-only), auto-start
and self-update.

### Phase 2: installer, updater, service, M (about 1 week)

- `install.ps1` (user scope, no admin).
- `service install`/`uninstall` as a logon scheduled task.
- `start`/`stop`/`restart` without signals.
- A rename-then-replace `update`.
- A first-start firewall explanation.
- The `manage` TUI on Windows.

**What a user gets:** a one-line install, a gateway that starts at login and
updates itself, and the same `manage` screen as on macOS and Linux.

### Phase 3: release and preview assets, S

- `x86_64-pc-windows-msvc` zip and checksum in `release.yml` and `preview.yml`.
- `TARGETS` in `update.rs`.
- README and website copy.
- Optional signing.

**What a user gets:** Windows on the stable and preview channels.

## CI evidence

| Run | Gateway binary | Test target |
|---|---|---|
| #36's pieces ported onto `main` as they were | 47 errors | 113 errors |
| Production code ported, Unix tests gated by line | 12 | 7 |
| Unix-only helpers allowed off Unix | **0** (clippy clean); release build and artifact OK | 14 dead-code errors (test-only helpers of gated tests) |
| Those helpers gated to Unix | 0 | 0; **tests run: 1576 passed, 61 failed, 36 ignored** |
| The 61 marked `#[cfg_attr(windows, ignore = …)]`, on main after #86–#89 | 0 | 0; 1586 passed, 1 failed (a new Claude session-listing test), 97 ignored |
| That one marked too (62 in all) | 0 | 0; see the latest `windows` check |
| Rebased onto main (desktop v2, tmux removed) and built in the VM | **0** (`clippy --workspace --all-targets -D warnings` clean; `muqun-gateway.exe` and `muqun-desktop.exe` build) | 0; **tests run: 2389 passed, 0 failed, 109 ignored** |

These counts come from `cargo clippy --all-targets -D warnings` on
`windows-latest`. The release `.exe` has built since the second run.

### The tests ignored on Windows (Phase 1 work)

They stay compiled and run on Unix. On Windows they are ignored with the
reason "not yet ported to Windows". Run them with `cargo test -- --ignored`.
They are grouped by cause, and most of them are real Windows bugs rather than
test artifacts:

- **File paths and `file://` URIs (about 30).** Image attachments, generated
  image paths, `@`-mentions and the asset roots compare or build paths with
  `/` and `file:///` plus a POSIX path. On Windows the path is `C:\…` and the
  URI is `file:///C:/…`, so the fences refuse files that are inside the
  workspace. Affected: `agents::message_images`, `codex::items`,
  `codex::input`, `acp::operations`, `pi::prompt`, `agents::routes`,
  `platform::assets`, `agents::directories`, `codex::rollout_tail`, `claude::native_sessions`,
  `qoder::native_sessions`.
- **Verbatim `\\?\C:\…` paths leaking into agent config (4).**
  `canonicalize` returns verbatim paths on Windows. The Claude Code and Codex
  folder-trust entries written for a task folder get the `\\?\` prefix,
  which those tools do not match. Strip it (as the `dunce` crate does) before
  a path leaves the gateway. Affected: `agents::tasks`.
- **POSIX shell assumptions (6).** `sh`, POSIX quoting for the MCP token-helper
  command, the exit-marker wrapper, and shell-word round trips. Affected:
  `agents::tasks`, `cli::mcp`, `terminal::exit_marker`,
  `terminal::shell_word`, `platform::git`.
- **PATH lookup (3).** Splitting `PATH` on `:` and relying on the exec bit
  (`login_env::lookup`, `find_on_path`). This is the PATHEXT item above.
- **Unix-only subsystems (8).** systemd identity, the herdr-core terminal
  tests (`test_core` is only built with an embedded herdr-core, which Windows
  has none of), and the state-lock refusal message: Windows locks are
  mandatory, so the holder's pid cannot be read. These stay Unix-only or get a
  Windows-specific expectation.
- **`manage` TUI cell width (4).** The width locale is `cfg(unix)`; combining
  marks and CJK widths differ without it.
- **Other (6).** Git worktree inventory and the patch path filter, the
  Codex MCP registration path, `mcp::hosts` absolute-path handling, the Codex
  history wait. Each needs a look on a real machine.
- **Newer tests from current `main` (39 more after the rebase).** They fail
  for the same reasons: `file://` URIs and `\\?\` verbatim paths in
  `agents::message_images`, `mcp::files`, `agents::ports`, `claude::native_sessions`;
  `cwd must be an existing absolute directory` on `/…` fixtures in
  `mcp::run_tokens`; the git bundle lock path `//?/C:/…` in `mcp::transfer`;
  `sh`/`python` spawned by `orchestration::tests::{wire,kernel}`,
  `terminal::exit_marker`, `terminal::routes`, `terminal::history_routes`;
  `platform::runtimes` (no official Bun archive for `windows/x86_64` and the
  `--version` probe); `grok` session listing; `tasks::routes` directory
  validation; and the manager TUI header width. All carry the same ignore
  attribute and are listed by cause in the test output.

After the rebase the gateway suite on Windows is **2389 passed, 0 failed,
109 ignored** (`cargo test --locked`).

## Local Windows VM (for maintainers)

A disposable-looking but **not disposable** Windows 11 VM can run on a Linux
workstation through [dockur/windows](https://github.com/dockur/windows). On
Omarchy, `omarchy-windows-vm` wraps it. Its disk image is someone's working
machine, so never recreate or reset the volume.

- Start: `docker compose -f ~/.config/windows/docker-compose.yml up -d`, then
  wait for `Windows started successfully` in `docker logs omarchy-windows`.
  The screen is at `http://127.0.0.1:8006`; RDP is on `127.0.0.1:3389`.
- `omarchy-windows-vm launch` needs that compose file. If the file is
  missing, the script prints "not configured" and starts nothing; restore the
  file rather than running `install` (install rewrites it).
- SSH (if OpenSSH Server was enabled in the guest): the guest sits behind
  QEMU's NAT inside the container. Reach it with
  `ProxyCommand docker exec -i omarchy-windows nc 172.30.0.2 22`, with your
  own key. The default shell is Windows PowerShell 5, so send multi-line
  scripts with `-EncodedCommand`.
- Toolchain installed in the VM (2026-12-21): Visual Studio 2022
  Community with the MSVC x64 C++ tools and Windows 11 SDK 10.0.26100,
  Rust 1.99.1 (`rustfmt`, `clippy`), Zig 0.15.2, Strawberry Perl 5.40.5.1,
  NASM and CMake (Strawberry's and `C:\Tools`), and Git for Windows 2.56.1.
  Perl + NMAKE build the vendored OpenSSL under SQLCipher, Zig builds
  libghostty-vt for `muqun-desktop`, and Git clones the pinned Ghostty source
  for it. `winget` hung updating its sources, so everything was installed from
  official direct downloads.
- Source sync: the branch is pushed to a bare repository on the shared folder
  (`\\host.lan\Data\muqun-gateway.git`, host path `/home/ryu/Windows/`) and
  pulled on Windows into `C:\Work\muqun-gateway` (local NTFS, never built on
  SMB). No GitHub account or remote is needed inside Windows.
- Build and test in the VM: `cargo build --workspace --locked` builds both
  `muqun-gateway.exe` and `muqun-desktop.exe`. With the VM at 8 GB RAM the
  MSVC link of `muqun-desktop.exe` with full debug info exhausted memory and
  froze the guest; 20 GB RAM and `CARGO_PROFILE_DEV_DEBUG=0` keep it well
  under the limit. `cargo clippy --workspace --all-targets --locked -- -D
  warnings` is clean on Windows. `cargo test --locked` on the gateway: 2389
  passed, 0 failed, 109 ignored (the tests that still need porting); see the
  CI evidence above.
- What works there today (2026-12-21):
  - OpenCode 2.2.5 via `npm i -g @opencode/cli`. `opencode service start`
    answers `GET /api/info` on `127.0.0.1:28894`, with basic auth (401
    without it), and writes `service.json` where the gateway looks. A service
    started from an SSH session stops when that session ends.
  - `run` with no config or pairing file now fails with the prompt to run
    `muqun-gateway setup` instead of a bare `os error 2`. `setup` writes
    `config.json` (with the built-in herdr-core session) and `pairing.json`;
    `run` listens on the configured port and enforces auth (401 without a
    token, 403 for the admin token on device routes). On Windows `herdr-core`
    kept terminals report `supported: false`, while built-in Win32 ConPTY
    (`remote_pty_v1`) serves interactive terminals over `GET /api/pty/ws`.
  - The gateway adopts the running OpenCode service (its event stream
    connects); `agent list` shows OpenCode reachable, and Codex, Qoder and Pi
    not installed (none were installed in the VM).
  - Not tried yet: a paired App and a real agent turn.
