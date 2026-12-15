use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentSessionId(pub String);

impl std::fmt::Display for AgentSessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<String> for AgentSessionId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for AgentSessionId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSessionStatus {
    Idle,
    Busy,
    Retry,
    Failed,
    /// The run was aborted by the user (`session.execution.interrupted`).
    Interrupted,
    Unknown,
}

/// An error surfaced alongside a status change, from
/// `session.execution.failed`'s `Session.StructuredError`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentErrorInfo {
    pub name: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Provider-supplied retry timing; older Apps may ignore this hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider_id: String,
    pub model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TokensUsage {
    pub input: u64,
    pub output: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    /// The part of these totals the session's subagents spent, where the
    /// agent records it apart (Claude Code). Already included above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<Box<TokensUsage>>,
}

impl TokensUsage {
    /// These totals with what the session's subagents spent added, and
    /// that as the subagents' share.
    pub fn with_subagents(&self, subagents: &TokensUsage) -> TokensUsage {
        let mut total = self.moved_on(&TokensUsage::default(), subagents);
        total.subagents = Some(Box::new(subagents.clone()));
        total
    }

    /// These totals plus what was spent from `from` to `to`, counter by
    /// counter (a later sample of the same cumulative or per-call figure).
    pub fn moved_on(&self, from: &TokensUsage, to: &TokensUsage) -> TokensUsage {
        let part = |base: Option<u64>, from: Option<u64>, to: Option<u64>| {
            (base.is_some() || to.is_some()).then(|| {
                base.unwrap_or(0)
                    .saturating_add(to.unwrap_or(0).saturating_sub(from.unwrap_or(0)))
            })
        };
        TokensUsage {
            input: self
                .input
                .saturating_add(to.input.saturating_sub(from.input)),
            output: self
                .output
                .saturating_add(to.output.saturating_sub(from.output)),
            reasoning: part(self.reasoning, from.reasoning, to.reasoning),
            cache_read: part(self.cache_read, from.cache_read, to.cache_read),
            cache_write: part(self.cache_write, from.cache_write, to.cache_write),
            subagents: None,
        }
    }
}

/// Current context occupancy, separate from cumulative session token usage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContextUsage {
    pub tokens: Option<TokensUsage>,
    pub total_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<serde_json::Value>,
}

/// Standardized repository & worktree identity for an agent session's checkout.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGitInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_worktree: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_state: Option<String>,
}

/// Fast zero-subprocess filesystem inspection of `.git` for `directory` (with a
/// 2s bounded in-memory cache). Resolves linked worktrees via `gitdir:` +
/// `commondir` so each worktree reports its own checked-out branch rather than
/// the parent repository's `main` branch, and returns `None` outside a Git repo.
pub fn inspect_session_git_info(directory: &str) -> Option<SessionGitInfo> {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    const TTL: Duration = Duration::from_secs(2);
    const MAX_ENTRIES: usize = 512;
    type CacheMap = HashMap<String, (Instant, Option<SessionGitInfo>)>;
    static CACHE: OnceLock<Mutex<CacheMap>> = OnceLock::new();

    let trimmed = directory.trim();
    if trimmed.is_empty() {
        return None;
    }
    let now = Instant::now();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some((ts, cached)) = guard.get(trimmed) {
            if now.saturating_duration_since(*ts) < TTL {
                return cached.clone();
            }
        }
    }

    fn resolve_git_layout(start: &Path) -> Option<(PathBuf, PathBuf, PathBuf, bool)> {
        let mut cur = start;
        loop {
            let dot = cur.join(".git");
            if dot.is_dir() {
                return Some((cur.to_path_buf(), dot.clone(), dot, false));
            }
            if dot.is_file() {
                let raw = std::fs::read_to_string(&dot).ok()?;
                let rel = raw.trim().strip_prefix("gitdir:")?.trim();
                let git_dir = {
                    let p = PathBuf::from(rel);
                    if p.is_absolute() {
                        p
                    } else {
                        cur.join(p)
                    }
                };
                let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .map(|c| {
                        let p = PathBuf::from(c);
                        if p.is_absolute() {
                            p
                        } else {
                            git_dir.join(p)
                        }
                    })
                    .unwrap_or_else(|| git_dir.clone());
                let git_dir = std::fs::canonicalize(&git_dir).unwrap_or(git_dir);
                let common_dir = std::fs::canonicalize(&common_dir).unwrap_or(common_dir);
                let is_wt = git_dir != common_dir;
                return Some((cur.to_path_buf(), git_dir, common_dir, is_wt));
            }
            cur = cur.parent()?;
        }
    }

    fn read_ref_sha(git_dir: &Path, common_dir: &Path, ref_name: &str) -> Option<String> {
        for base in [git_dir, common_dir] {
            if let Ok(raw) = std::fs::read_to_string(base.join(ref_name)) {
                let sha = raw.trim();
                if !sha.is_empty() {
                    return Some(sha.to_owned());
                }
            }
        }
        if let Ok(packed) = std::fs::read_to_string(common_dir.join("packed-refs")) {
            for line in packed.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                let mut parts = line.split_whitespace();
                if let (Some(sha), Some(name)) = (parts.next(), parts.next()) {
                    if name == ref_name {
                        return Some(sha.to_owned());
                    }
                }
            }
        }
        None
    }

    fn read_origin_url(common_dir: &Path, git_dir: &Path) -> Option<String> {
        for dir in [common_dir, git_dir] {
            let Ok(cfg) = std::fs::read_to_string(dir.join("config")) else {
                continue;
            };
            let mut in_origin = false;
            for line in cfg.lines() {
                let line = line.trim();
                if line.starts_with('[') {
                    in_origin = line.eq_ignore_ascii_case(r#"[remote "origin"]"#);
                } else if in_origin && line.starts_with("url") {
                    if let Some((_, val)) = line.split_once('=') {
                        let v = val.trim();
                        if !v.is_empty() {
                            return Some(v.to_owned());
                        }
                    }
                }
            }
        }
        None
    }

    fn normalize_web_url(raw: &str) -> Option<(String, String)> {
        let url = raw.trim();
        let (scheme, host_and_path) = if let Some(rest) = url.strip_prefix("git@") {
            let (host, path) = rest.split_once(':')?;
            (
                "https://",
                format!("{host}/{}", path.trim_start_matches('/')),
            )
        } else if let Some(rest) = url.strip_prefix("ssh://") {
            let rest = rest.rsplit('@').next().unwrap_or(rest);
            let (host_port, path) = rest.split_once('/')?;
            let host = host_port.split(':').next().unwrap_or(host_port);
            ("https://", format!("{host}/{path}"))
        } else if let Some(rest) = url.strip_prefix("https://") {
            let clean = match rest.split_once('/') {
                Some((auth, path)) => format!("{}/{path}", auth.rsplit('@').next().unwrap_or(auth)),
                None => rest.to_owned(),
            };
            ("https://", clean)
        } else {
            let rest = url.strip_prefix("http://")?;
            let clean = match rest.split_once('/') {
                Some((auth, path)) => format!("{}/{path}", auth.rsplit('@').next().unwrap_or(auth)),
                None => rest.to_owned(),
            };
            ("http://", clean)
        };
        let clean = host_and_path.trim_end_matches('/').trim_end_matches(".git");
        let host_domain = clean.split('/').next().unwrap_or("").to_ascii_lowercase();
        if host_domain.is_empty() || !clean.contains('/') {
            return None;
        }
        let host_kind = if host_domain.contains("github") {
            "github"
        } else if host_domain.contains("gitlab") {
            "gitlab"
        } else if host_domain.contains("bitbucket") {
            "bitbucket"
        } else {
            "gitea"
        };
        Some((format!("{scheme}{clean}"), host_kind.to_owned()))
    }

    let computed = (|| -> Option<SessionGitInfo> {
        let start = Path::new(trimmed);
        let (toplevel, git_dir, common_dir, is_worktree) = resolve_git_layout(start)?;
        let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
        let head = head.trim();
        let (branch, detached, sha) = if let Some(ref_path) = head.strip_prefix("ref: ") {
            let ref_path = ref_path.trim();
            let branch_name = ref_path
                .strip_prefix("refs/heads/")
                .unwrap_or(ref_path)
                .to_owned();
            let resolved_sha = read_ref_sha(&git_dir, &common_dir, ref_path);
            (Some(branch_name), false, resolved_sha)
        } else if !head.is_empty() {
            (None, true, Some(head.to_owned()))
        } else {
            (None, false, None)
        };

        let main_repo_root = if common_dir.file_name().and_then(|n| n.to_str()) == Some(".git") {
            common_dir.parent().unwrap_or(&toplevel)
        } else {
            &toplevel
        };
        let repo_name = main_repo_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty());
        let worktree = is_worktree.then(|| {
            toplevel
                .file_name()
                .or_else(|| git_dir.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| toplevel.to_string_lossy().into_owned())
        });
        let raw_origin = read_origin_url(&common_dir, &git_dir);
        let web = raw_origin.as_deref().and_then(normalize_web_url);
        let origin_url = web.as_ref().map(|(u, _)| u.clone()).or(raw_origin);
        let host = web.as_ref().map(|(_, h)| h.clone());

        let (mut pr_number, mut pr_url, mut pr_state) = (None, None, None);
        if let Some(ref br) = branch {
            if let Some(pr) =
                crate::platform::git_prs::cached_pr_for_branch(&toplevel, origin_url.as_deref(), br)
            {
                pr_number = Some(pr.number);
                pr_url = Some(pr.url);
                pr_state = Some(if pr.draft { "draft".into() } else { pr.state });
            } else if let Some(num) = crate::platform::git_prs::pr_number_from_branch_name(br) {
                pr_number = Some(num);
                if let (Some(base), Some(h)) = (origin_url.as_deref(), host.as_deref()) {
                    pr_url = Some(match h {
                        "gitlab" => format!("{base}/-/merge_requests/{num}"),
                        "bitbucket" => format!("{base}/pull-requests/{num}"),
                        "gitea" => format!("{base}/pulls/{num}"),
                        _ => format!("{base}/pull/{num}"),
                    });
                }
            }
        }

        Some(SessionGitInfo {
            sha,
            branch,
            origin_url,
            repo_root: Some(toplevel.to_string_lossy().into_owned()),
            repo_name,
            worktree,
            is_worktree,
            detached,
            host,
            pr_number,
            pr_url,
            pr_state,
        })
    })();

    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= MAX_ENTRIES {
            guard.retain(|_, (ts, _)| now.saturating_duration_since(*ts) < TTL);
            if guard.len() >= MAX_ENTRIES {
                guard.clear();
            }
        }
        guard.insert(trimmed.to_owned(), (now, computed.clone()));
    }
    computed
}

/// The filters `GET /api/session` accepts, in the gateway's own vocabulary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionQuery {
    pub directory: Option<String>,
    /// A session id to list the children of, or `Some("null")` for top-level
    /// sessions only. OpenCode takes the literal string `null` for that.
    pub parent_id: Option<String>,
    pub limit: Option<usize>,
    /// `asc` or `desc`.
    pub order: Option<String>,
    pub search: Option<String>,
    pub cursor: Option<String>,
}

impl SessionQuery {
    /// Whether a session whose own parent is `parent` passes the `parent_id`
    /// filter. For adapters that list everything they hold and filter locally.
    pub fn keeps_parent(&self, parent: Option<&str>) -> bool {
        match self.parent_id.as_deref() {
            None => true,
            Some("null") => parent.is_none(),
            Some(wanted) => parent == Some(wanted),
        }
    }
}

/// One provider page, retaining the provider's order and opaque cursors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionPage {
    pub data: Vec<AgentSessionInfo>,
    pub cursor: SessionCursor,
}

/// Missing directions serialize as explicit nulls, not omitted fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCursor {
    pub next: Option<String>,
    pub previous: Option<String>,
}

/// `Session.Info.revert`: a staged rollback the user can still cancel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRevertInfo {
    pub message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    /// `FileDiff.Info[]` verbatim, when the stage carried file changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<serde_json::Value>,
}

/// Where a rollback stands, as `agent.revert.changed` reports it.
///
/// `staged` is a boundary the user can still cancel, `cleared` is that
/// cancellation -- redo -- and `committed` is the rollback applied, after
/// which the session has no staged revert at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevertState {
    Staged,
    Committed,
    Cleared,
}

/// What happened to a project's worktrees, as `agent.worktree.changed`
/// reports it.
///
/// There is no `creating`: nothing in 2.0.1 announces a creation starting.
/// `POST /api/worktree` blocks until the worktree exists and then the
/// inventory changes, which is `updated`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeState {
    /// `worktree.updated`: the project's inventory changed -- something was
    /// created or removed. Re-list it.
    Updated,
    /// `worktree.resolved`: a location resolved to this worktree directory.
    Resolved,
    /// `worktree.ready` / `workspace.ready`.
    Ready,
    /// `worktree.failed` / `workspace.failed`; `error` carries the message.
    Failed,
}

/// `Session.Info.fork`: where a forked session was copied from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionForkInfo {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boundary_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

/// Observation and control ownership are independent of stored conversation history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRuntime {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<TranscriptSource>,
    pub source: RuntimeSource,
    pub interaction: RuntimeInteraction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<TerminalRuntimeStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<RuntimeTerminal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<RuntimeReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptSource {
    Live,
    Persisted,
    Snapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSource {
    Native,
    Terminal,
    Unobserved,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeInteraction {
    Native,
    Terminal,
    Unavailable,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeReason {
    NotLoaded,
    AmbiguousTerminal,
    TerminalUnavailable,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalRuntimeStatus {
    Idle,
    Working,
    Blocked,
    Starting,
    Completed,
    Unknown,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeTerminal {
    pub session_id: String,
    pub pane_id: String,
    /// Opaque observed terminal/conversation binding; compare only, never decode.
    /// It is not necessarily proof of a distinct process launch.
    pub instance_id: String,
}

impl SessionRuntime {
    pub fn apply(self, info: &mut AgentSessionInfo) {
        if self.source == RuntimeSource::Terminal {
            info.status = match self.status {
                Some(TerminalRuntimeStatus::Working | TerminalRuntimeStatus::Starting) => {
                    AgentSessionStatus::Busy
                }
                Some(TerminalRuntimeStatus::Idle) => AgentSessionStatus::Idle,
                _ => AgentSessionStatus::Unknown,
            };
        } else if self.source == RuntimeSource::Unobserved {
            info.status = AgentSessionStatus::Unknown;
        }
        info.runtime = Some(self);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSessionInfo {
    pub asid: AgentSessionId,
    /// The agent that owns this session: its `kind()`
    /// (`opencode`, `deepseek`). Stamped by the manager layer -- the session
    /// service and the mirror -- never by an adapter or a route. Empty only on
    /// a value that has not passed through one.
    #[serde(default)]
    pub agent_id: String,
    /// The agent's own id for this session.
    ///
    /// Omitted when it is the same string as `asid`, which on OpenCode it
    /// always is -- the gateway mints no ids of its own. It was 1.6 kB of
    /// every 21.5 kB list. A client that reads it should fall back to `asid`
    /// when it is absent, which is the rule that was already true in practice.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub backend_session_id: String,
    pub title: String,
    /// The mode (persona) the session runs in, such as OpenCode's `build`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    pub status: AgentSessionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<SessionRuntime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<SessionContextUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_info: Option<SessionGitInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokensUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// `Session.Info.outcome`: `succeeded`, `failed` or `interrupted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// The error behind a `failed` status, when one was reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentErrorInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert: Option<SessionRevertInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<SessionForkInfo>,
    /// `time.idle`: when the session last went idle. With `time_viewed`, this
    /// is the unread rule -- unread when `time_idle > time_viewed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_idle: Option<u64>,
    /// `time.viewed`: when the user last acknowledged the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_viewed: Option<u64>,
    /// Predicted next-step user prompt (`agent_prompt_suggestions_v1`), cleared
    /// when a prompt is submitted or when the agent withdraws its prediction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_suggestion: Option<String>,
    /// Set once OpenCode reports the session gone, so a client holding it open
    /// is told rather than left polling a 404.
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
    pub updated_ms: u64,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProject {
    pub id: String,
    pub canonical: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vcs: Option<String>,
    #[serde(default)]
    pub sandboxes: Vec<String>,
    /// The project's directory is not on this host any more.
    ///
    /// OpenCode keeps a project entry for ever -- there is no remove or
    /// archive in its API -- so a throwaway checkout that has been deleted
    /// stays in the list and the app drew it as a workspace the user could
    /// open. Omitted while the directory is there, so an ordinary list is
    /// unchanged.
    #[serde(default, skip_serializing_if = "is_not_missing")]
    pub missing: bool,
}

fn is_not_missing(missing: &bool) -> bool {
    !*missing
}

#[cfg(test)]
mod git_info_tests {
    use super::*;

    #[test]
    fn inspect_session_git_info_distinguishes_non_repos_main_repos_and_linked_worktrees() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().join("plain-folder");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(
            inspect_session_git_info(&plain.to_string_lossy()),
            None,
            "non-git folders must never report fake git metadata"
        );

        let main_repo = tmp.path().join("gateway-desktop");
        let git_dir = main_repo.join(".git");
        std::fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        std::fs::create_dir_all(git_dir.join("worktrees/feat-wt")).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            git_dir.join("refs/heads/main"),
            "1111111111111111111111111111111111111111\n",
        )
        .unwrap();
        std::fs::write(
            git_dir.join("refs/heads/pr-128"),
            "2222222222222222222222222222222222222222\n",
        )
        .unwrap();
        std::fs::write(
            git_dir.join("config"),
            "[remote \"origin\"]\n\turl = git@github.com:muqun/gateway-desktop.git\n",
        )
        .unwrap();

        let main_info = inspect_session_git_info(&main_repo.to_string_lossy()).expect("main repo");
        assert_eq!(main_info.repo_name.as_deref(), Some("gateway-desktop"));
        assert_eq!(main_info.branch.as_deref(), Some("main"));
        assert!(!main_info.is_worktree);
        assert_eq!(main_info.worktree, None);
        assert_eq!(
            main_info.origin_url.as_deref(),
            Some("https://github.com/muqun/gateway-desktop")
        );
        assert_eq!(main_info.host.as_deref(), Some("github"));

        // Linked worktree checked out on `pr-128` must report its OWN branch + worktree + #128 PR URL,
        // while keeping `repo_name == "gateway-desktop"` rather than the worktree directory name.
        let wt_dir = tmp.path().join("wt-checkout");
        std::fs::create_dir_all(&wt_dir).unwrap();
        let wt_git = git_dir.join("worktrees/feat-wt");
        std::fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(wt_git.join("HEAD"), "ref: refs/heads/pr-128\n").unwrap();

        let wt_info = inspect_session_git_info(&wt_dir.to_string_lossy()).expect("linked worktree");
        assert_eq!(wt_info.repo_name.as_deref(), Some("gateway-desktop"));
        assert_eq!(wt_info.branch.as_deref(), Some("pr-128"));
        assert!(wt_info.is_worktree);
        assert_eq!(wt_info.worktree.as_deref(), Some("wt-checkout"));
        assert_eq!(wt_info.pr_number, Some(128));
        assert_eq!(
            wt_info.pr_url.as_deref(),
            Some("https://github.com/muqun/gateway-desktop/pull/128")
        );
    }
}
