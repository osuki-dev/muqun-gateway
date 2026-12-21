//! Agent kinds a person may run in a terminal, and `PATH` lookups.
//!
//! The gateway no longer starts agents in terminal panes; agents run as agent
//! sessions (ACP and the native adapters). The kinds below are what older
//! gateways could start in a pane: a delegation naming one that no session
//! adapter serves is refused as unsupported rather than taken for an unknown
//! agent. `agent_commands` in `config.json` adds kinds of the owner's own:
//!
//! ```json
//! { "agent_commands": { "my-agent": "my-agent-cli" } }
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The terminal agent kinds older gateways could start in a pane, by their
/// canonical executable names.
pub const AGENT_KINDS: &[&str] = &[
    "agy",
    "amp",
    "claude",
    "cline",
    "codex",
    "copilot",
    "cursor",
    "devin",
    "droid",
    "gemini",
    "grok",
    "hermes",
    "kilo",
    "kimi",
    "kiro",
    "maki",
    "mastracode",
    "omp",
    "opencode",
    "pi",
    "qodercli",
];

/// How long an agent is given to start, as the catalog route still reports it.
pub const DEFAULT_AGENT_START_TIMEOUT_MS: u64 = 30_000;

/// Whether `kind` names a terminal agent: a built-in kind or one of the
/// owner's `agent_commands`.
pub fn is_known_agent_kind(kind: &str, overrides: &BTreeMap<String, String>) -> bool {
    AGENT_KINDS.contains(&kind) || overrides.contains_key(kind)
}

/// Look one executable up on `PATH`, the way a shell would, minus builtins and
/// aliases. A name carrying a separator is not a `PATH` lookup at all and is
/// refused rather than resolved relative to the gateway's own directory.
/// Every file name a bare `command` may resolve to on this platform. On
/// Windows an executable carries an extension from `PATHEXT` (`.exe`,
/// `.cmd`, `.bat`, …), and npm installs CLI tools as `tool.cmd` shims beside
/// an extensionless POSIX script that Windows cannot run; elsewhere only the
/// bare name counts.
pub(crate) fn path_candidates(command: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let exts: Vec<String> = pathext
            .split(';')
            .map(str::trim)
            .filter(|ext| !ext.is_empty())
            .map(|ext| ext.to_ascii_lowercase())
            .collect();
        let lower = command.to_ascii_lowercase();
        let mut out = Vec::new();
        if exts.iter().any(|ext| lower.ends_with(ext.as_str())) {
            out.push(command.to_owned());
        } else {
            for ext in exts {
                out.push(format!("{command}{ext}"));
            }
            // The literal name last: a file with another extension (or none)
            // is still tried the way the caller spelled it.
            out.push(command.to_owned());
        }
        out
    }
    #[cfg(not(windows))]
    {
        vec![command.to_owned()]
    }
}

pub fn find_on_path(command: &str) -> Option<PathBuf> {
    if command.is_empty() || command.contains('/') || command.contains('\\') {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    let candidates = path_candidates(command);
    for dir in std::env::split_paths(&path) {
        for name in &candidates {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// A directory is a git checkout when `.git` is there -- a directory in a normal
/// clone, a file holding a `gitdir:` pointer in a linked worktree.
pub fn is_git_checkout(path: &Path) -> bool {
    path.join(".git").exists()
}
