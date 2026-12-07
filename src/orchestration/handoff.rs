//! What one agent hands the next: the facts of a run, read from the ledger
//! and the workspace (never from an agent's memory), rendered as bounded text,
//! and the next candidate from the run's pools.
//!
//! The text is read by a model and carries what earlier agents wrote, so every
//! section is scrubbed of credentials before it is cut to size, and none of it
//! is ever logged.

use super::candidates::{earliest_reset, status_of, usable_in_order, CandidateStatus};
use super::kernel::types::{Choice, Item, ItemStatus, Requirement, Role, Tier, VerifyRun};
use super::{ReviewerSpec, Run};
use crate::tasks::domain::{TaskBinding, TaskId};
use crate::AppState;
use std::time::{Duration, Instant};

/// What a successor needs to know about a run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    pub goal: String,
    pub requirements: Vec<Requirement>,
    pub items: Vec<Item>,
    pub status: String,
    pub diff_stat: String,
    pub verify: Vec<VerifyRun>,
    pub last_text: Option<String>,
}

/// A run's two pools.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pools {
    /// `shepherd_pool`
    pub strong: Vec<ReviewerSpec>,
    /// `agent_pool`
    pub fast: Vec<ReviewerSpec>,
}

/// The sections of a handoff, in order, with their share of the budget in
/// percent. Unused budget of one section moves to the next.
pub(crate) const SECTIONS: [(&str, usize); 5] = [
    ("Goal and requirements", 15),
    ("Items", 25),
    ("Changes", 25),
    ("Verification", 15),
    ("Last state", 20),
];

/// Ends every section that was cut: where the rest can be read.
pub(crate) const MORE: &str = "more: `tasks.read` what=\"run\"";

/// The budget of a run summary read through `tasks.read`.
const SUMMARY_BUDGET: usize = 60_000;
/// Repositories read for the change summary.
const MAX_REPOS: usize = 8;
/// Lines kept of one git output before rendering cuts it to the budget.
const MAX_GIT_LINES: usize = 400;
/// Characters kept of the previous attempt's last text before rendering.
const MAX_LAST_TEXT: usize = 200_000;
/// This many environment-style lines in a row are an environment listing.
const ENV_LISTING_LINES: usize = 4;

/// Reads the facts of `run` for a successor on `task_id`: the goal and the
/// requirements, the items, the workspace changes against the run's base
/// commits, the verify runs, and the last assistant text of the task's latest
/// attempt.
pub(crate) async fn gather(state: &AppState, run: &Run, task_id: &str) -> Facts {
    let cwd = run.request.cwd.clone();
    let bases = run.state.base_commits.clone();
    let legacy_base = run.state.base_commit.clone();
    let (status, diff_stat) = tokio::task::spawn_blocking(move || {
        workspace_changes(&cwd, &bases, legacy_base.as_deref())
    })
    .await
    .unwrap_or_else(|_| {
        (
            String::new(),
            format!("{UNREADABLE} reading the workspace failed\n"),
        )
    });
    Facts {
        goal: run.request.goal.clone(),
        requirements: run.state.requirements.clone(),
        items: run.state.items.clone(),
        status,
        diff_stat,
        verify: run.state.gates.runs.clone(),
        last_text: last_text_of(state, task_id).await,
    }
}

/// Starts a line of `Facts::diff_stat` that says the changes of one place
/// could not be read, and why. `Facts` has no field for "unknown", so the
/// line travels in the text; an unread place is never shown as unchanged.
pub(crate) const UNREADABLE: &str = "changes could not be read:";

/// A stored base is used only when it is a commit id: 7 to 64 hex digits.
fn is_commit_id(base: &str) -> bool {
    (7..=64).contains(&base.len()) && base.bytes().all(|b| b.is_ascii_hexdigit())
}

/// How long one git call in `gather` may take.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long all git calls of one `gather` may take together.
const GATHER_BUDGET: Duration = Duration::from_secs(90);
/// Bytes kept of one git output.
const MAX_GIT_BYTES: usize = 256 * 1024;
/// How long the output reader may take after the deadline killed the group.
const READER_GRACE: Duration = Duration::from_millis(500);

/// Why a git call gave nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitFailure {
    /// git could not be started at all.
    NotRun,
    /// git ran and failed.
    Failed,
    /// git did not finish before its deadline; its process group was killed.
    TimedOut,
}

impl GitFailure {
    fn words(self) -> &'static str {
        match self {
            GitFailure::NotRun => "git could not be run",
            GitFailure::Failed => "git failed",
            GitFailure::TimedOut => "git did not answer in time",
        }
    }
}

/// What a command wrote, cut at a line boundary when it was too long.
#[derive(Debug, PartialEq, Eq)]
struct Output {
    text: String,
    /// The limit the output was cut at, when it was cut.
    cut_at: Option<String>,
}

/// Cuts `text` to `max_lines` lines; says so when it did.
fn cut_lines(output: Output, max_lines: usize) -> Output {
    if output.text.lines().count() <= max_lines {
        return output;
    }
    let mut text = output
        .text
        .lines()
        .take(max_lines)
        .collect::<Vec<_>>()
        .join("\n");
    text.push('\n');
    Output {
        text,
        cut_at: Some(format!("{max_lines} lines")),
    }
}

/// Runs git in `dir` with a clean git environment, prompts and pager off, and
/// the earlier of [`GIT_TIMEOUT`] and `budget` as its deadline.
fn git(dir: &std::path::Path, args: &[&str], budget: Instant) -> Result<Output, GitFailure> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("--no-pager")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args);
    // No inherited `GIT_*` setting may point git elsewhere; only ours count.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(name);
        }
    }
    cmd.env_remove("SSH_ASKPASS")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat");
    let deadline = (Instant::now() + GIT_TIMEOUT).min(budget);
    run_with_deadline(cmd, deadline).map(|out| cut_lines(out, MAX_GIT_LINES))
}

/// Runs `cmd` in its own process group, with stdin and stderr closed, and
/// collects at most [`MAX_GIT_BYTES`] of its output (cut at a line break).
///
/// It never outlives `deadline` by more than [`READER_GRACE`]: at the deadline
/// the whole group is killed. When the command itself exits, whatever it
/// left running in its group is killed too, so a descendant holding the
/// output open cannot stall the read, and the reader thread always ends.
fn run_with_deadline(
    mut cmd: std::process::Command,
    deadline: Instant,
) -> Result<Output, GitFailure> {
    use std::io::Read;
    use std::process::Stdio;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().map_err(|_| GitFailure::NotRun)?;
    let Some(mut stdout) = child.stdout.take() else {
        kill_group(&mut child);
        let _ = child.wait();
        return Err(GitFailure::Failed);
    };
    let (sender, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut cut = false;
        let mut chunk = [0u8; 8192];
        // Keeps reading past the cap, so the command never blocks on a full
        // pipe; ends when every writer has closed the pipe.
        while let Ok(n) = stdout.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let room = MAX_GIT_BYTES.saturating_sub(kept.len());
            cut |= n > room;
            kept.extend_from_slice(&chunk[..n.min(room)]);
        }
        let _ = sender.send((kept, cut));
    });

    let exited = wait_until(&mut child, deadline);
    // Exited or not: nothing of the group may live on.
    kill_group(&mut child);
    // A process that does not die even from SIGKILL is not waited for.
    if !exited && !wait_until(&mut child, Instant::now() + READER_GRACE) {
        return Err(GitFailure::TimedOut);
    }
    let status = child.wait().ok();
    let read = received.recv_timeout(
        deadline
            .saturating_duration_since(Instant::now())
            .max(READER_GRACE),
    );
    if !exited {
        return Err(GitFailure::TimedOut);
    }
    let Ok((mut kept, cut)) = read else {
        return Err(GitFailure::TimedOut);
    };
    if !status.is_some_and(|s| s.success()) {
        return Err(GitFailure::Failed);
    }
    if cut {
        // Never a part of a line, nor of a character.
        kept.truncate(
            kept.iter()
                .rposition(|b| *b == b'\n')
                .map_or(0, |at| at + 1),
        );
    }
    Ok(Output {
        text: String::from_utf8_lossy(&kept).into_owned(),
        cut_at: cut.then(|| format!("{} KiB", MAX_GIT_BYTES / 1024)),
    })
}

/// Waits for `child` to exit, without reaping it, until `deadline`. True when
/// it exited.
fn wait_until(child: &mut std::process::Child, deadline: Instant) -> bool {
    loop {
        if has_exited(child) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn has_exited(child: &mut std::process::Child) -> bool {
    let pid: libc::id_t = child.id();
    // SAFETY: a zeroed siginfo_t is a valid out-parameter for waitid.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: waits on our own unreaped child; WNOWAIT leaves it unreaped,
    // so its id (and its group's id) cannot be reused before `kill_group`.
    let done = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // SAFETY: waitid filled `info`; si_pid is 0 while the child still runs.
    done != 0 || unsafe { info.si_pid() } != 0
}

#[cfg(not(unix))]
fn has_exited(child: &mut std::process::Child) -> bool {
    !matches!(child.try_wait(), Ok(None))
}

/// Kills the child's whole process group (the child alone where there are
/// no groups). Call it before the child is reaped.
fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(group) = i32::try_from(child.id()) {
        // SAFETY: process_group(0) made the child the leader of this group,
        // and it is not reaped yet, so the id still names our group.
        unsafe { libc::killpg(group, libc::SIGKILL) };
        return;
    }
    let _ = child.kill();
}

/// Why the root of a directory's repository could not be found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootFailure {
    Gone,
    NotRepository,
    Git(GitFailure),
}

impl RootFailure {
    fn words(self) -> &'static str {
        match self {
            RootFailure::Gone => "gone",
            RootFailure::NotRepository => "not a repository",
            RootFailure::Git(failure) => failure.words(),
        }
    }
}

/// The root of the repository `dir` is in.
fn repo_root(dir: &std::path::Path, budget: Instant) -> Result<std::path::PathBuf, RootFailure> {
    if !dir.is_dir() {
        return Err(RootFailure::Gone);
    }
    if dir.join(".git").exists() {
        return Ok(dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()));
    }
    match git(dir, &["rev-parse", "--show-toplevel"], budget) {
        Ok(root) => {
            let root = std::path::PathBuf::from(root.text.trim());
            Ok(root.canonicalize().unwrap_or(root))
        }
        Err(GitFailure::Failed) => Err(RootFailure::NotRepository),
        Err(other) => Err(RootFailure::Git(other)),
    }
}

/// The repositories directly under a work directory, as far as one listing
/// within `budget` finds them.
struct Listing {
    /// At most [`MAX_REPOS`], in name order.
    repos: Vec<std::path::PathBuf>,
    /// More repositories were there than are listed.
    more: bool,
    /// The budget ran out before the listing was done.
    out_of_time: bool,
}

/// The repositories directly under `dir`: children carrying their own
/// `.git` (hidden ones, `target` and `node_modules` skipped). It only lists;
/// no git runs, and it stops when `budget` is used up.
fn repositories_under(dir: &std::path::Path, budget: Instant) -> Listing {
    let mut listing = Listing {
        repos: Vec::new(),
        more: false,
        out_of_time: false,
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return listing;
    };
    let mut children: Vec<std::path::PathBuf> = Vec::new();
    for entry in entries.flatten() {
        if Instant::now() >= budget {
            listing.out_of_time = true;
            return listing;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') || matches!(name, "target" | "node_modules") {
            continue;
        }
        let path = entry.path();
        if path.is_dir() && path.join(".git").exists() {
            children.push(path);
        }
    }
    children.sort();
    for child in children {
        let root = child.canonicalize().unwrap_or(child);
        if listing.repos.contains(&root) {
            continue;
        }
        if listing.repos.len() == MAX_REPOS {
            listing.more = true;
            break;
        }
        listing.repos.push(root);
    }
    listing
}

/// `git status --porcelain` and `git diff --stat` against the base commit of
/// each repository the run recorded a base for. Everything else is said in
/// the [`UNREADABLE`] form, added to the diff stat: a place that could not be
/// read, an output that was cut, the work directory's repository when no base
/// was recorded for it, and a repository under the work directory that was not
/// recorded at start. "No changes" can only follow from a full read against a
/// recorded base.
fn workspace_changes(
    cwd: &str,
    bases: &std::collections::BTreeMap<String, String>,
    legacy_base: Option<&str>,
) -> (String, String) {
    let budget = Instant::now() + GATHER_BUDGET;
    let mut unreadable: Vec<String> = Vec::new();
    // Read against a recorded base.
    let mut repos: Vec<(std::path::PathBuf, String)> = Vec::new();
    for (path, base) in bases {
        match repo_root(std::path::Path::new(path), budget) {
            Ok(root) => {
                if repos.len() < MAX_REPOS && !repos.iter().any(|(r, _)| *r == root) {
                    repos.push((root, base.clone()));
                }
            }
            Err(why) => unreadable.push(format!("{path}: {}", why.words())),
        }
    }
    let cwd = cwd.trim();
    // Repositories with no recorded base: only their status is read.
    let mut unbased: Vec<std::path::PathBuf> = Vec::new();
    if cwd.is_empty() {
        if repos.is_empty() && unreadable.is_empty() {
            unreadable.push("no work directory".to_owned());
        }
    } else {
        let root = repo_root(std::path::Path::new(cwd), budget);
        // The directory exists and git answered for it: a repository, or a
        // workspace that holds repositories.
        let listable = matches!(root, Ok(_) | Err(RootFailure::NotRepository));
        match root {
            Ok(root) => {
                let recorded = repos.iter().any(|(r, _)| *r == root);
                if recorded {
                    // Read against its recorded base above.
                } else if let Some(base) = legacy_base.filter(|_| bases.is_empty()) {
                    repos.push((root, base.to_owned()));
                } else {
                    unreadable.push(format!("{}: no base was recorded at start", root.display()));
                    unbased.push(root);
                }
            }
            // The recorded repositories are what the run works in.
            Err(RootFailure::Gone | RootFailure::NotRepository) if !bases.is_empty() => {}
            Err(why) => unreadable.push(format!("{cwd}: {}", why.words())),
        }
        if listable {
            let listing = repositories_under(std::path::Path::new(cwd), budget);
            for found in listing.repos {
                let known = repos.iter().any(|(r, _)| *r == found) || unbased.contains(&found);
                if !known {
                    unreadable.push(format!("{}: not recorded at start", found.display()));
                }
            }
            if listing.out_of_time {
                unreadable.push(format!(
                    "{cwd}: time budget used up while listing its repositories"
                ));
            } else if listing.more {
                unreadable.push(format!(
                    "{cwd}: holds more repositories than were listed ({MAX_REPOS})"
                ));
            }
        }
    }
    let named = repos.len() + unbased.len() + unreadable.len() > 1;
    let mut status = String::new();
    let mut stat = String::new();
    let push = |out: &mut String,
                unreadable: &mut Vec<String>,
                place: &std::path::Path,
                what: &str,
                read: Option<Output>| {
        let Some(read) = read else { return };
        if let Some(limit) = &read.cut_at {
            unreadable.push(format!(
                "{}: {what}: changes were cut at {limit}",
                place.display()
            ));
        }
        if read.text.trim().is_empty() {
            return;
        }
        if named {
            out.push_str(&format!("{}:\n", place.display()));
        }
        out.push_str(read.text.trim_end());
        out.push('\n');
    };
    let based = repos.iter().map(|(r, b)| (r, Some(b)));
    let unbased_iter = unbased.iter().map(|r| (r, None));
    for (repo, base) in based.chain(unbased_iter) {
        let place = repo.display();
        if Instant::now() >= budget {
            unreadable.push(format!("{place}: time budget used up"));
            continue;
        }
        let porcelain = match git(repo, &["status", "--porcelain"], budget) {
            Ok(read) => Some(read),
            Err(failure) => {
                unreadable.push(format!("{place}: git status: {}", failure.words()));
                None
            }
        };
        let diff = match base.map(String::as_str) {
            // No recorded base: the index is not a base; said above.
            None => None,
            Some(base) if !is_commit_id(base) => {
                unreadable.push(format!("{place}: the stored base is not a commit id"));
                None
            }
            Some(base) => match git(repo, &["diff", "--stat", "--end-of-options", base], budget) {
                Ok(diff) => Some(diff),
                Err(GitFailure::Failed) => {
                    let commit = format!("{base}^{{commit}}");
                    let why = match git(
                        repo,
                        &["cat-file", "-e", "--end-of-options", &commit],
                        budget,
                    ) {
                        Ok(_) => "git diff failed".to_owned(),
                        Err(GitFailure::Failed) => {
                            format!("base commit {} not found", first_chars(base, 12))
                        }
                        Err(other) => other.words().to_owned(),
                    };
                    unreadable.push(format!("{place}: {why}"));
                    None
                }
                Err(other) => {
                    unreadable.push(format!("{place}: {}", other.words()));
                    None
                }
            },
        };
        push(&mut status, &mut unreadable, repo, "git status", porcelain);
        push(&mut stat, &mut unreadable, repo, "git diff", diff);
    }
    for why in unreadable {
        stat.push_str(&format!("{UNREADABLE} {why}\n"));
    }
    (status, stat)
}

/// The last assistant text of the task's latest attempt that had a session,
/// else of the session the task is bound to.
async fn last_text_of(state: &AppState, task_id: &str) -> Option<String> {
    if task_id.trim().is_empty() {
        return None;
    }
    let id = TaskId(task_id.to_owned());
    let from_attempt = state
        .tasks
        .attempts(&id)
        .await
        .unwrap_or_default()
        .into_iter()
        .rev()
        .find_map(|a| a.asid.map(|asid| (a.agent, asid)));
    let (agent, asid) = match from_attempt {
        Some(pair) => pair,
        None => match state.tasks.task(&id).await.ok().flatten()?.binding {
            TaskBinding::AgentSession { agent_id, asid } => (agent_id, asid),
            _ => return None,
        },
    };
    let text = super::routes::latest_assistant_text(state, &agent, &asid).await?;
    Some(last_chars(&text, MAX_LAST_TEXT).to_owned())
}

/// The handoff text: every section of [`SECTIONS`] in order, each within its
/// share of `budget_chars` plus what the sections before it left unused. A
/// section that does not fit keeps its heading, drops detail, and ends with
/// [`MORE`]. The whole is at most `budget_chars` characters.
pub(crate) fn render(facts: &Facts, budget_chars: usize) -> String {
    let bodies = [
        (goal_body(facts), false),
        (items_body(&facts.items), false),
        (changes_body(facts), false),
        (verify_body(&facts.verify), false),
        // The end of a message says where the agent stopped.
        (last_state_body(facts.last_text.as_deref()), true),
    ];
    let mut out = String::new();
    let mut carry = 0usize;
    for ((title, share), (body, keep_tail)) in SECTIONS.iter().zip(bodies) {
        let allowed = budget_chars * share / 100 + carry;
        let section = fit_section(title, &scrub(&body), allowed, keep_tail);
        carry = allowed.saturating_sub(char_len(&section));
        out.push_str(&section);
    }
    // Only a budget smaller than five bare headings gets here.
    if char_len(&out) > budget_chars {
        out = first_chars(&out, budget_chars).to_owned();
    }
    out
}

fn fit_section(title: &str, body: &str, allowed: usize, keep_tail: bool) -> String {
    let heading = format!("## {title}\n");
    let body = body.trim_end();
    let body = if body.is_empty() { "(none)" } else { body };
    let full = format!("{heading}{body}\n\n");
    if char_len(&full) <= allowed {
        return full;
    }
    let fixed = char_len(&heading) + char_len(MORE) + 3;
    let room = allowed.saturating_sub(fixed);
    let kept = if keep_tail {
        tail_within(body, room)
    } else {
        head_within(body, room)
    };
    let mut out = heading;
    if !kept.is_empty() {
        out.push_str(kept);
        out.push('\n');
    }
    out.push_str(MORE);
    out.push_str("\n\n");
    out
}

/// The longest start of `text` within `room` characters, ending at a line
/// break when one fits.
fn head_within(text: &str, room: usize) -> &str {
    let cut = first_chars(text, room);
    if cut.len() == text.len() {
        return cut;
    }
    match cut.rfind('\n') {
        Some(at) => &cut[..at],
        None => cut,
    }
}

/// The longest end of `text` within `room` characters, starting after a line
/// break when one fits.
fn tail_within(text: &str, room: usize) -> &str {
    let cut = last_chars(text, room);
    if cut.len() == text.len() {
        return cut;
    }
    match cut.find('\n') {
        Some(at) => &cut[at + 1..],
        None => cut,
    }
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn first_chars(text: &str, n: usize) -> &str {
    match text.char_indices().nth(n) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

fn last_chars(text: &str, n: usize) -> &str {
    let total = char_len(text);
    if total <= n {
        return text;
    }
    match text.char_indices().nth(total - n) {
        Some((at, _)) => &text[at..],
        None => "",
    }
}

fn goal_body(facts: &Facts) -> String {
    let mut out = format!("Goal:\n{}\n", facts.goal.trim());
    if !facts.requirements.is_empty() {
        out.push_str("\nRequirements added during the run:\n");
        for r in &facts.requirements {
            let state = if r.delivered {
                "delivered"
            } else {
                "not delivered yet"
            };
            out.push_str(&format!("- ({state}) {}\n", r.text.trim()));
        }
    }
    out
}

fn items_body(items: &[Item]) -> String {
    let mut out = String::new();
    for item in items {
        let role = match item.role {
            Role::Lead => "lead",
            Role::Bot => "bot",
            Role::Review => "review",
            Role::Verify => "verify",
        };
        let status = match &item.status {
            ItemStatus::Held => "held".to_owned(),
            ItemStatus::Running => "running".to_owned(),
            ItemStatus::Between => "between attempts".to_owned(),
            ItemStatus::Settled { state } => state.clone(),
            ItemStatus::Failed { reason } => format!("failed: {reason}"),
            ItemStatus::Skipped => "skipped".to_owned(),
        };
        out.push_str(&format!(
            "- {} [{status}] {role}, task {}",
            item.title.trim(),
            item.task_id
        ));
        if let Some(agent) = &item.agent {
            out.push_str(&format!(", by {}", spec_label(agent)));
        }
        out.push_str(&format!(", attempt {}", item.attempt));
        if item.takeovers > 0 {
            out.push_str(&format!(", taken over {} times", item.takeovers));
        }
        out.push('\n');
        if let Some(acceptance) = item.spec.acceptance.as_deref() {
            out.push_str(&format!("  acceptance: {}\n", acceptance.trim()));
        }
        if let Some(scope) = item.spec.scope.as_ref().filter(|s| !s.is_empty()) {
            out.push_str(&format!("  scope: {}\n", scope.join(", ")));
        }
    }
    out
}

fn spec_label(spec: &ReviewerSpec) -> String {
    let mut label = spec.agent.trim().to_owned();
    if let Some(model) = spec.model.as_deref().filter(|m| !m.trim().is_empty()) {
        label.push('/');
        label.push_str(model.trim());
    }
    if let Some(machine) = spec.machine.as_deref().filter(|m| !m.trim().is_empty()) {
        label.push_str(" on ");
        label.push_str(machine.trim());
    }
    label
}

fn changes_body(facts: &Facts) -> String {
    let (unread, stat): (Vec<&str>, Vec<&str>) = facts
        .diff_stat
        .lines()
        .partition(|line| line.starts_with(UNREADABLE));
    let (status, stat) = (facts.status.trim(), stat.join("\n"));
    let stat = stat.trim();
    if unread.is_empty() && status.is_empty() && stat.is_empty() {
        return "No changes against the run's base.".to_owned();
    }
    let mut out = String::new();
    for line in &unread {
        out.push_str(line);
        out.push('\n');
    }
    if !status.is_empty() {
        out.push_str(&format!("\ngit status --porcelain:\n{status}\n"));
    }
    if !stat.is_empty() {
        out.push_str(&format!(
            "\ngit diff --stat (against the run's base):\n{stat}\n"
        ));
    }
    out
}

fn verify_body(runs: &[VerifyRun]) -> String {
    let mut out = String::new();
    for run in runs {
        let outcome = match run.exit_code {
            Some(0) => "passed".to_owned(),
            Some(code) => format!("failed (exit {code})"),
            None => "not finished".to_owned(),
        };
        let scope = match run.item.as_deref() {
            Some(item) => format!("item {item}"),
            None => "final gate".to_owned(),
        };
        out.push_str(&format!("- `{}` {outcome}, {scope}", run.command.trim()));
        if let Some(fp) = run.fingerprint.as_deref() {
            out.push_str(&format!(", workspace {}", first_chars(fp, 12)));
        }
        out.push('\n');
    }
    out
}

fn last_state_body(text: Option<&str>) -> String {
    match text.map(str::trim).filter(|t| !t.is_empty()) {
        Some(text) => {
            let mut out = String::from("The previous attempt's last message:\n");
            for line in text.lines() {
                out.push_str("> ");
                out.push_str(line);
                out.push('\n');
            }
            out
        }
        None => "No message from the previous attempt.".to_owned(),
    }
}

/// Removes what must never reach a model: environment listings, bearer
/// tokens, provider keys, credential assignments, private keys, credentialed
/// URLs, and long opaque tokens such as a gateway credential.
fn scrub(text: &str) -> String {
    let text = drop_env_listings(text);
    let (text, _) = crate::mcp::reducer::redact_secrets(&text);
    redact_opaque_tokens(&text)
}

fn is_env_line(line: &str) -> bool {
    // Quoted lines (the last state) count too.
    let line = line.trim_start();
    let line = line.strip_prefix("> ").unwrap_or(line);
    let line = line.strip_prefix("export ").unwrap_or(line);
    let Some((name, _)) = line.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Replaces every run of [`ENV_LISTING_LINES`] or more `NAME=value` lines
/// with one marker.
fn drop_env_listings(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let run = lines[i..].iter().take_while(|l| is_env_line(l)).count();
        if run >= ENV_LISTING_LINES {
            out.push("[environment listing omitted]");
            i += run;
        } else {
            out.push(lines[i]);
            i += 1;
        }
    }
    out.join("\n")
}

/// Redacts words of 32 or more URL-safe characters that mix upper case,
/// lower case and digits: random tokens. Paths, hashes and prose stay.
fn redact_opaque_tokens(text: &str) -> String {
    let is_token_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(is_token_char) {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail.find(|c: char| !is_token_char(c)).unwrap_or(tail.len());
        let word = &tail[..end];
        let opaque = word.len() >= 32
            && word.chars().any(|c| c.is_ascii_uppercase())
            && word.chars().any(|c| c.is_ascii_lowercase())
            && word.chars().any(|c| c.is_ascii_digit());
        out.push_str(if opaque { "[REDACTED]" } else { word });
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// The facts of a run for any agent in it (`tasks.read` what="run"), with the
/// Lead's last message as the last state.
pub(crate) async fn run_summary(state: &AppState, run_id: &str) -> anyhow::Result<String> {
    let run = super::store::read(&state.db, run_id.to_owned())
        .await?
        .ok_or_else(|| anyhow::anyhow!("no run {run_id}"))?;
    let lead = run
        .state
        .lead_task_id
        .clone()
        .or_else(|| run.task_id.clone())
        .unwrap_or_default();
    let facts = gather(state, &run, &lead).await;
    Ok(render(&facts, SUMMARY_BUDGET))
}

/// Who takes the work over next.
///
/// - The same tier first: its next usable entry that is not excluded, healthy
///   before low on quota.
/// - A fast tier with nobody left escalates to the first usable strong entry.
///   A strong tier never falls back to a fast entry.
/// - Nobody left: wait for the earliest known quota reset of the pools the
///   tier may use, else a person has to decide.
#[allow(dead_code)] // Called once the kernel is wired (I2: PickCandidate, StartAttempt).
pub(crate) fn next_candidate(
    pools: &Pools,
    health: &[CandidateStatus],
    tier: Tier,
    exclude: &[String],
) -> Choice {
    let first = |pool: &[ReviewerSpec]| {
        usable_in_order(pool, health, exclude)
            .first()
            .map(|s| (*s).clone())
    };
    let resets = match tier {
        Tier::Fast => {
            if let Some(spec) = first(&pools.fast) {
                return Choice::Next(spec);
            }
            if let Some(spec) = first(&pools.strong) {
                return Choice::Escalate(spec);
            }
            [
                earliest_reset(&pools.fast, health),
                earliest_reset(&pools.strong, health),
            ]
            .into_iter()
            .flatten()
            .min()
        }
        Tier::Strong => {
            if let Some(spec) = first(&pools.strong) {
                return Choice::Next(spec);
            }
            earliest_reset(&pools.strong, health)
        }
    };
    match resets {
        Some(at) => Choice::WaitQuota {
            resets_at_ms: Some(at),
        },
        None => Choice::NeedsPerson,
    }
}

/// The entries of the pools `tier` may use that choice skipped because their
/// agent is not signed in on this computer. When [`next_candidate`] asks for a
/// person, this says what the person can do: sign in, then re-check. Pure.
#[allow(dead_code)] // Called once the kernel is wired (I2: PickCandidate, StartAttempt).
pub(crate) fn skipped_for_signin<'p>(
    pools: &'p Pools,
    health: &[CandidateStatus],
    tier: Tier,
) -> Vec<&'p ReviewerSpec> {
    let pools: &[&'p [ReviewerSpec]] = match tier {
        Tier::Fast => &[&pools.fast, &pools.strong],
        Tier::Strong => &[&pools.strong],
    };
    let mut seen: Vec<String> = Vec::new();
    pools
        .iter()
        .flat_map(|pool| pool.iter())
        .filter(|spec| status_of(spec, health).is_some_and(CandidateStatus::needs_signin))
        .filter(|spec| {
            let key = super::candidate_key(spec);
            let first = !seen.contains(&key);
            seen.push(key);
            first
        })
        .collect()
}

/// How many characters of handoff text fit an agent's context: 15% of the
/// window at four characters a token, within 8 000..=60 000; 24 000 when the
/// window is unknown.
#[allow(dead_code)] // Called once the kernel is wired (I2: PickCandidate, StartAttempt).
pub(crate) fn budget_for(context_tokens: Option<u64>) -> usize {
    match context_tokens {
        None => 24_000,
        Some(tokens) => {
            let chars = tokens.saturating_mul(4).saturating_mul(15) / 100;
            chars.clamp(8_000, 60_000) as usize
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestration::kernel::types::{VerifyRun, WorkSpec};
    use crate::test_support::test_state;

    fn spec(agent: &str) -> ReviewerSpec {
        ReviewerSpec {
            agent: agent.into(),
            model: None,
            variant: None,
            machine: None,
        }
    }

    fn status(agent: &str, health: &str) -> CandidateStatus {
        CandidateStatus {
            spec: spec(agent),
            health: health.into(),
            reason: None,
            remaining_pct: None,
            resets_at_ms: None,
        }
    }

    fn item(task_id: &str, title: String) -> Item {
        Item {
            task_id: task_id.into(),
            role: Role::Bot,
            title,
            spec: WorkSpec {
                acceptance: Some("the tests pass".into()),
                ..WorkSpec::default()
            },
            status: ItemStatus::Running,
            attempt: 1,
            takeovers: 0,
            fix_rounds: 0,
            agent: Some(spec("claude")),
            worktree: None,
            merge: None,
        }
    }

    /// `n` characters of plain lines.
    fn lines(word: &str, n: usize) -> String {
        let line = format!("{word} line of text\n");
        line.repeat(n / line.len() + 1)[..n].to_owned()
    }

    fn full_facts(n: usize) -> Facts {
        Facts {
            goal: lines("goal", n),
            requirements: vec![Requirement {
                text: lines("requirement", n),
                at_ms: 1,
                delivered: false,
                tries: 0,
                sending: None,
                carrier: 0,
                into_turn: false,
            }],
            items: vec![item("t1", lines("item", n))],
            status: lines("?? status", n),
            diff_stat: lines("stat", n),
            verify: vec![VerifyRun {
                command: lines("verify", n),
                task_id: None,
                exit_code: Some(1),
                fingerprint: None,
                at_ms: 1,
                item: None,
            }],
            last_text: Some(lines("last", n)),
        }
    }

    fn heading_positions(text: &str) -> Vec<Option<usize>> {
        SECTIONS
            .iter()
            .map(|(title, _)| text.find(&format!("## {title}\n")))
            .collect()
    }

    #[test]
    fn render_keeps_every_section_within_budget_and_points_to_the_rest() {
        let text = render(&full_facts(50_000), 10_000);
        assert!(char_len(&text) <= 10_000, "{}", char_len(&text));
        let at = heading_positions(&text);
        assert!(at.iter().all(Option::is_some), "{at:?}");
        assert!(at.windows(2).all(|w| w[0] < w[1]), "out of order: {at:?}");
        assert_eq!(text.matches(MORE).count(), SECTIONS.len());
        // Every section kept some of its detail, not just its heading.
        for word in ["goal", "item", "status", "verify", "last"] {
            assert!(text.contains(&format!("{word} line of text")), "{word}");
        }

        // What a short section leaves goes to the next: a last message of
        // 6 000 characters (three times its share) fits whole when everything
        // before it is short.
        let facts = Facts {
            goal: "Fix the delay".into(),
            last_text: Some(lines("last", 6_000)),
            ..Facts::default()
        };
        let text = render(&facts, 10_000);
        assert!(char_len(&text) <= 10_000);
        assert!(!text.contains(MORE), "nothing should be cut");
        assert!(text.contains(lines("last", 6_000).trim_end().lines().last().unwrap()));
    }

    #[test]
    fn a_small_budget_drops_detail_not_sections() {
        let text = render(&full_facts(50_000), 600);
        assert!(char_len(&text) <= 600, "{}", char_len(&text));
        assert!(
            heading_positions(&text).iter().all(Option::is_some),
            "{text}"
        );
        assert_eq!(text.matches(MORE).count(), SECTIONS.len(), "{text}");
    }

    #[test]
    fn render_never_carries_a_credential() {
        let gateway_token = crate::generate_token();
        let facts = Facts {
            goal: "Deploy with OPENAI_API_KEY=sk-proj-fakefakefakefakefake1234".into(),
            last_text: Some(format!(
                "I ran env:\nHOME=/home/someone\nPATH=/usr/bin\nSHELL=/bin/sh\n\
                 SERVICE_PASSPHRASE=plain-words-here\nLANG=C\n\
                 then curl -H 'Authorization: Bearer fakebearer0123456789'\n\
                 and the gateway answered with {gateway_token}\n\
                 commit 9f2c4e1a7b3d5f6081a2b3c4d5e6f708192a3b4c is pushed"
            )),
            ..Facts::default()
        };
        let text = render(&facts, budget_for(None));
        for secret in [
            "sk-proj-fakefakefakefakefake1234",
            "plain-words-here",
            "/home/someone",
            "fakebearer0123456789",
            gateway_token.as_str(),
        ] {
            assert!(!text.contains(secret), "{secret} leaked:\n{text}");
        }
        // A commit hash is not a credential.
        assert!(text.contains("9f2c4e1a7b3d5f6081a2b3c4d5e6f708192a3b4c"));
    }

    #[test]
    fn next_candidate_stays_in_tier_then_escalates_and_never_downgrades() {
        let pools = Pools {
            fast: vec![spec("a"), spec("b")],
            strong: vec![spec("c")],
        };
        let health = [
            status("a", "exhausted"),
            status("b", "healthy"),
            status("c", "healthy"),
        ];
        let none: &[String] = &[];
        // Without health read for an entry, the entry is never picked.
        assert_eq!(
            next_candidate(&pools, &[], Tier::Fast, none),
            Choice::NeedsPerson
        );
        assert_eq!(
            next_candidate(&pools, &health, Tier::Fast, none),
            Choice::Next(spec("b"))
        );
        assert_eq!(
            next_candidate(&pools, &health, Tier::Fast, &["b".into()]),
            Choice::Escalate(spec("c"))
        );
        let empty_fast = Pools {
            fast: vec![],
            ..pools.clone()
        };
        assert_eq!(
            next_candidate(&empty_fast, &health, Tier::Fast, none),
            Choice::Escalate(spec("c"))
        );
        assert_eq!(
            next_candidate(&pools, &health, Tier::Strong, none),
            Choice::Next(spec("c"))
        );
        assert_eq!(
            next_candidate(&pools, &health, Tier::Strong, &["c".into()]),
            Choice::NeedsPerson
        );

        // Low on quota is usable, but only after every healthy entry.
        let pools = Pools {
            fast: vec![spec("l"), spec("b")],
            strong: vec![],
        };
        let mut low = status("l", "healthy");
        low.remaining_pct = Some(2);
        let health = [low, status("b", "healthy")];
        assert_eq!(
            next_candidate(&pools, &health, Tier::Fast, none),
            Choice::Next(spec("b"))
        );
        assert_eq!(
            next_candidate(&pools, &health, Tier::Fast, &["b".into()]),
            Choice::Next(spec("l"))
        );
    }

    #[test]
    fn an_exhausted_strong_pool_waits_for_the_earliest_reset() {
        let pools = Pools {
            fast: vec![],
            strong: vec![spec("c"), spec("d"), spec("e")],
        };
        let mut c = status("c", "exhausted");
        c.resets_at_ms = Some(5_000);
        let mut d = status("d", "exhausted");
        d.resets_at_ms = Some(3_000);
        let mut e = status("e", "unavailable");
        e.resets_at_ms = Some(1_000);
        let health = [c.clone(), d, e];
        for tier in [Tier::Strong, Tier::Fast] {
            assert_eq!(
                next_candidate(&pools, &health, tier, &[]),
                Choice::WaitQuota {
                    resets_at_ms: Some(3_000)
                },
                "{tier:?}"
            );
        }
        c.resets_at_ms = None;
        let unknown = [c, status("d", "exhausted"), status("e", "unavailable")];
        assert_eq!(
            next_candidate(&pools, &unknown, Tier::Strong, &[]),
            Choice::NeedsPerson
        );
    }

    fn git(repo: &std::path::Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.email=t@example.invalid", "-c", "user.name=t"])
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    /// A repository with one commit; answers its root and that commit.
    fn repo_with_base(repo: &std::path::Path) -> (String, String) {
        git(repo, &["init", "-q"]);
        std::fs::write(repo.join("kept.txt"), "one\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-qm", "base"]);
        let later = Instant::now() + Duration::from_secs(60);
        let base = super::git(repo, &["rev-parse", "HEAD"], later)
            .unwrap()
            .text;
        let root = super::repo_root(repo, later).unwrap();
        (root.display().to_string(), base.trim().to_owned())
    }

    fn run_in(cwd: &std::path::Path, bases: &[(&str, &str)]) -> Run {
        let mut run: Run = serde_json::from_value(serde_json::json!({
            "id": "run-1", "owner": "owner", "created_ms": 1, "task_id": null,
            "request": {"client_ref": "r", "goal": "Add the files",
                        "cwd": cwd.to_string_lossy(), "coordinator": "claude",
                        "model": null, "variant": null},
        }))
        .unwrap();
        for (repo, base) in bases {
            run.state
                .base_commits
                .insert((*repo).to_owned(), (*base).to_owned());
        }
        run
    }

    async fn changes_text(run: &Run) -> (Facts, String) {
        let facts = gather(&test_state("admin", vec![]), run, "").await;
        let text = render(&facts, budget_for(None));
        (facts, text)
    }

    #[tokio::test]
    async fn gather_reads_the_workspace_against_the_runs_base() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let (root, base) = repo_with_base(repo);
        // Committed after the base: only a diff against the base shows it.
        std::fs::write(repo.join("committed.txt"), "two\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-qm", "work"]);
        std::fs::write(repo.join("new.txt"), "three\n").unwrap();
        let mut run = run_in(repo, &[(&root, &base)]);
        run.state.items = vec![item("t1", "Add files".into())];

        let facts = gather(&test_state("admin", vec![]), &run, "").await;
        assert_eq!(facts.goal, "Add the files");
        assert_eq!(facts.items, run.state.items);
        assert!(facts.status.contains("new.txt"), "{}", facts.status);
        assert!(
            facts.diff_stat.contains("committed.txt"),
            "{}",
            facts.diff_stat
        );
        assert!(!facts.diff_stat.contains("kept.txt"), "{}", facts.diff_stat);
        assert!(!facts.diff_stat.contains(UNREADABLE), "{}", facts.diff_stat);
        assert_eq!(facts.last_text, None);
    }

    #[tokio::test]
    async fn changes_that_cannot_be_read_are_never_shown_as_none() {
        // A clean repository at its base: no changes, and nothing unread.
        let dir = tempfile::tempdir().unwrap();
        let (root, base) = repo_with_base(dir.path());
        let (facts, text) = changes_text(&run_in(dir.path(), &[(&root, &base)])).await;
        assert!(
            facts.status.is_empty() && facts.diff_stat.is_empty(),
            "{facts:?}"
        );
        assert!(!text.contains(UNREADABLE), "{text}");

        // A base commit the repository does not have.
        let gone = "0123456789abcdef0123456789abcdef01234567";
        let (_, text) = changes_text(&run_in(dir.path(), &[(&root, gone)])).await;
        assert!(text.contains(UNREADABLE), "{text}");
        assert!(text.contains("not found"), "{text}");

        // A directory that is not a repository.
        let plain = tempfile::tempdir().unwrap();
        let (_, text) = changes_text(&run_in(plain.path(), &[])).await;
        assert!(text.contains(UNREADABLE), "{text}");

        // A recorded repository that is gone, next to one that reads fine.
        let missing = plain.path().join("deleted");
        let (_, text) = changes_text(&run_in(
            dir.path(),
            &[(&root, &base), (&missing.to_string_lossy(), &base)],
        ))
        .await;
        let unread: Vec<&str> = text.lines().filter(|l| l.starts_with(UNREADABLE)).collect();
        assert_eq!(unread.len(), 1, "{text}");
        assert!(unread[0].contains("deleted"), "{text}");
    }

    #[tokio::test]
    async fn a_base_that_is_not_a_commit_id_never_reaches_git() {
        let dir = tempfile::tempdir().unwrap();
        let (root, _) = repo_with_base(dir.path());
        let written = dir.path().join("written-by-git");
        let base = format!("--output={}", written.display());
        let (_, text) = changes_text(&run_in(dir.path(), &[(&root, &base)])).await;
        assert!(!written.exists(), "git ran with the stored base");
        assert!(text.contains(UNREADABLE), "{text}");
    }

    #[tokio::test]
    async fn a_repository_without_a_recorded_base_is_never_read_as_unchanged() {
        // Committed after start, and no base was recorded for it.
        let dir = tempfile::tempdir().unwrap();
        let (root, _) = repo_with_base(dir.path());
        std::fs::write(dir.path().join("later.txt"), "two\n").unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-qm", "work"]);
        let (_, text) = changes_text(&run_in(dir.path(), &[])).await;
        let unread: Vec<&str> = text.lines().filter(|l| l.starts_with(UNREADABLE)).collect();
        assert_eq!(unread.len(), 1, "{text}");
        assert!(unread[0].contains(&root), "{text}");
        assert!(
            unread[0].contains("no base was recorded at start"),
            "{text}"
        );

        // A repository under the work directory that was not recorded.
        let work = tempfile::tempdir().unwrap();
        let (work_root, base) = repo_with_base(work.path());
        let cloned = work.path().join("cloned");
        std::fs::create_dir(&cloned).unwrap();
        git(&cloned, &["init", "-q"]);
        let (_, text) = changes_text(&run_in(work.path(), &[(&work_root, &base)])).await;
        let unread: Vec<&str> = text.lines().filter(|l| l.starts_with(UNREADABLE)).collect();
        assert_eq!(unread.len(), 1, "{text}");
        assert!(unread[0].contains("cloned"), "{text}");
        assert!(unread[0].contains("not recorded at start"), "{text}");
    }

    #[tokio::test]
    async fn an_unrecorded_repository_in_a_workspace_of_repositories_is_named() {
        // The work directory holds repositories but is not one itself.
        let work = tempfile::tempdir().unwrap();
        let kept = work.path().join("kept");
        std::fs::create_dir(&kept).unwrap();
        let (kept_root, base) = repo_with_base(&kept);
        let created = work.path().join("created");
        std::fs::create_dir(&created).unwrap();
        git(&created, &["init", "-q"]);
        let (_, text) = changes_text(&run_in(work.path(), &[(&kept_root, &base)])).await;
        let unread: Vec<&str> = text.lines().filter(|l| l.starts_with(UNREADABLE)).collect();
        assert_eq!(unread.len(), 1, "{text}");
        assert!(unread[0].contains("created"), "{text}");
        assert!(unread[0].contains("not recorded at start"), "{text}");
    }

    /// A workspace with more repositories than are listed says so; the
    /// listing is never silently short.
    #[tokio::test]
    async fn a_workspace_with_more_repositories_than_listed_says_so() {
        let work = tempfile::tempdir().unwrap();
        for n in 0..(MAX_REPOS + 2) {
            std::fs::create_dir_all(work.path().join(format!("repo{n:02}/.git"))).unwrap();
        }
        let (_, text) = changes_text(&run_in(work.path(), &[])).await;
        let unread: Vec<&str> = text.lines().filter(|l| l.starts_with(UNREADABLE)).collect();
        let named = unread
            .iter()
            .filter(|l| l.contains("not recorded at start"))
            .count();
        assert_eq!(named, MAX_REPOS, "{text}");
        assert!(
            unread.iter().any(|l| l.contains("more repositories")),
            "{text}"
        );
    }

    /// The listing of a work directory stops at the gather budget.
    #[test]
    fn listing_repositories_stops_at_the_budget() {
        let work = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(work.path().join("repo/.git")).unwrap();
        let spent = repositories_under(work.path(), Instant::now());
        assert!(spent.out_of_time);
        assert!(spent.repos.is_empty());
        let listed = repositories_under(work.path(), Instant::now() + Duration::from_secs(30));
        assert!(!listed.out_of_time && !listed.more);
        assert_eq!(listed.repos.len(), 1);
    }

    #[tokio::test]
    async fn output_cut_at_a_limit_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let (root, base) = repo_with_base(dir.path());
        for n in 0..(MAX_GIT_LINES + 5) {
            std::fs::write(dir.path().join(format!("f{n}.txt")), "x\n").unwrap();
        }
        let (facts, text) = changes_text(&run_in(dir.path(), &[(&root, &base)])).await;
        assert_eq!(
            facts.status.lines().count(),
            MAX_GIT_LINES,
            "{}",
            facts.status
        );
        assert!(
            text.lines()
                .any(|l| l.starts_with(UNREADABLE) && l.contains("changes were cut at")),
            "{text}"
        );
    }

    #[cfg(unix)]
    fn sh(script: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[cfg(unix)]
    #[test]
    fn the_runner_cuts_at_a_line_and_says_so() {
        let later = Instant::now() + Duration::from_secs(20);
        let out = run_with_deadline(sh("yes abcdefgh | head -c 2000000"), later).unwrap();
        assert!(out.cut_at.is_some());
        assert!(out.text.len() <= MAX_GIT_BYTES);
        assert!(out.text.lines().all(|l| l == "abcdefgh"));
        assert!(out.text.ends_with('\n'));
    }

    #[cfg(unix)]
    #[test]
    fn the_runner_never_outlives_its_deadline() {
        let started = Instant::now();
        let hung = run_with_deadline(sh("sleep 30"), started + Duration::from_millis(200));
        assert_eq!(hung, Err(GitFailure::TimedOut));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );

        // The command is done, but what it left running holds the output.
        let started = Instant::now();
        let left = run_with_deadline(sh("sleep 30 & echo hi"), started + Duration::from_secs(4));
        // Long before the 30 s sleep would end.
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(left.map(|out| out.text), Ok("hi\n".to_owned()));
    }
}
