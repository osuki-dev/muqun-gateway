//! The "Changes (git)" handler bodies shared by agent sessions and terminal
//! panes: the changed-file list, one file's patch, and discard.
//!
//! Both planes ask git directly in a checkout, so the answers are the same;
//! the route files only differ in how they find that checkout and in what
//! they answer when the thing that names it is gone. Each body takes the
//! checkout already resolved -- `None` meaning "not in a repository".

use std::path::Path;

use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::platform::{git, git_prs};
use crate::terminal::routes::git_error;
use crate::{api_error, content_envelope, ApiResult};

#[derive(Debug, Deserialize)]
pub struct VcsFilesQuery {
    /// `working` (default) or `branch`.
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct VcsFileQuery {
    /// `working` (default) or `branch`.
    pub mode: Option<String>,
    /// Repo-relative.
    pub path: Option<String>,
    /// Unified context lines, clamped to 0..=25; 3 when absent.
    pub context: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct VcsDiscardBody {
    /// Repo-relative.
    pub path: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct VcsStageBody {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct VcsCheckoutBody {
    pub branch: Option<String>,
    pub pr_number: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct VcsCommitBody {
    pub message: String,
    #[serde(default)]
    pub stage_all: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct VcsAiCommitBody {
    #[serde(default)]
    pub stage_all: bool,
    #[serde(default)]
    pub push: bool,
    #[serde(default)]
    pub locale: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VcsAiCommitOutcome {
    pub ok: bool,
    pub committed: bool,
    pub pushed: bool,
    pub message: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct VcsSyncBody {
    pub action: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct VcsCommitsQuery {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub struct VcsPrsQuery {
    pub state: Option<String>,
    pub author: Option<String>,
    pub page: Option<u32>,
    pub limit: Option<u32>,
    #[serde(default)]
    pub refresh: bool,
}

/// `mode` for the git routes: `working` when absent.
pub(crate) fn vcs_mode(mode: Option<&str>) -> ApiResult<git::VcsMode> {
    git::VcsMode::parse(mode.unwrap_or("working")).ok_or_else(|| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_mode",
            "mode must be 'working' or 'branch'",
        )
    })
}

pub(crate) fn not_a_repository() -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::NOT_FOUND,
        "not_a_repository",
        "This directory is not in a git repository",
    )
}

fn unknown_path() -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::NOT_FOUND,
        "unknown_path",
        "No changed or tracked file has this path",
    )
}

fn outside_repository() -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::FORBIDDEN,
        "path_outside_repository",
        "The path leads outside the repository",
    )
}

/// `vcs/files`: outside a checkout this is an ordinary, empty answer with a
/// reason, not an error -- a phone asks it to decide what to show.
pub(crate) async fn files(toplevel: Option<&Path>, mode: git::VcsMode) -> ApiResult<Json<Value>> {
    let Some(toplevel) = toplevel else {
        return Ok(Json(content_envelope(json!({
            "vcs": null,
            "reason": "not_a_repository",
            "mode": mode.as_str(),
            "truncated": false,
            "files": [],
        }))));
    };
    // Boxed, here and below: git's futures are large, and a debug build
    // polling them inline from a handler overflows a test thread's stack.
    let changes = Box::pin(git::changed_files(toplevel, mode))
        .await
        .map_err(git_error)?;
    Ok(Json(content_envelope(changes.to_json())))
}

/// `vcs/file`: one file's patch, or `404 unknown_path` when the path is not
/// a row of the list.
pub(crate) async fn file(
    toplevel: Option<&Path>,
    mode: git::VcsMode,
    query: &VcsFileQuery,
) -> ApiResult<Json<Value>> {
    let toplevel = toplevel.ok_or_else(not_a_repository)?;
    let path = query.path.as_deref().unwrap_or("");
    let context = query
        .context
        .unwrap_or(git::DEFAULT_CONTEXT_LINES)
        .min(git::MAX_CONTEXT_LINES);
    let patch = Box::pin(git::changed_file_patch(toplevel, mode, path, context))
        .await
        .map_err(git_error)?
        .ok_or_else(unknown_path)?;
    Ok(Json(content_envelope(patch.to_json())))
}

/// `vcs/discard`: throws one file's changes away and answers what was done.
/// The caller logs the success with its own scope.
pub(crate) async fn discard(
    toplevel: Option<&Path>,
    path: &str,
) -> ApiResult<(git::DiscardAction, Json<Value>)> {
    let toplevel = toplevel.ok_or_else(not_a_repository)?;
    let action = Box::pin(git::discard(toplevel, path))
        .await
        .map_err(|err| match err {
            git::DiscardError::UnknownPath => unknown_path(),
            git::DiscardError::OutsideRepository => outside_repository(),
            git::DiscardError::RepositoryIsHome => api_error(
                StatusCode::FORBIDDEN,
                "repository_is_home",
                "This repository is the home directory; discard is refused there",
            ),
            git::DiscardError::ListingTruncated => api_error(
                StatusCode::CONFLICT,
                "listing_truncated",
                "git's answer was cut short, so this file cannot be discarded safely",
            ),
            git::DiscardError::Git(err) => git_error(err),
            git::DiscardError::Io(err) if err.kind() == std::io::ErrorKind::NotFound => {
                unknown_path()
            }
            // A directory on the way became a symlink after it was checked.
            git::DiscardError::Io(err)
                if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) =>
            {
                outside_repository()
            }
            git::DiscardError::Io(err) => {
                tracing::warn!(?path, "discard failed: {err}");
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "discard_failed",
                    "The file could not be discarded",
                )
            }
        })?;
    Ok((
        action,
        Json(content_envelope(json!({
            "path": path,
            "action": action.as_str(),
        }))),
    ))
}

/// `vcs/overview`: outside a checkout returns `is_repo: false` with empty
/// collections rather than 404.
pub(crate) async fn overview(toplevel: Option<&Path>) -> ApiResult<Json<Value>> {
    let Some(toplevel) = toplevel else {
        return Ok(Json(content_envelope(
            git::RepoOverview::not_a_repo().to_json(),
        )));
    };
    let overview = Box::pin(git::overview(toplevel)).await.map_err(git_error)?;
    Ok(Json(content_envelope(overview.to_json())))
}

/// `vcs/stage`: stage validated paths or all changes.
pub(crate) async fn stage(toplevel: Option<&Path>, body: &VcsStageBody) -> ApiResult<Json<Value>> {
    let toplevel = toplevel.ok_or_else(not_a_repository)?;
    Box::pin(git::stage(toplevel, &body.paths, body.all))
        .await
        .map_err(git_error)?;
    Ok(Json(content_envelope(json!({
        "ok": true,
        "all": body.all,
        "paths": body.paths,
    }))))
}

/// `vcs/unstage`: unstage validated paths or all staged changes.
pub(crate) async fn unstage(
    toplevel: Option<&Path>,
    body: &VcsStageBody,
) -> ApiResult<Json<Value>> {
    let toplevel = toplevel.ok_or_else(not_a_repository)?;
    Box::pin(git::unstage(toplevel, &body.paths, body.all))
        .await
        .map_err(git_error)?;
    Ok(Json(content_envelope(json!({
        "ok": true,
        "all": body.all,
        "paths": body.paths,
    }))))
}

/// `vcs/checkout`: switch to an existing branch or check out a PR by number.
pub(crate) async fn checkout(
    toplevel: Option<&Path>,
    body: &VcsCheckoutBody,
) -> ApiResult<Json<Value>> {
    let toplevel = toplevel.ok_or_else(not_a_repository)?;
    let branch = match (body.branch.as_deref(), body.pr_number) {
        (Some(branch), None) => Box::pin(git::checkout_branch(toplevel, branch))
            .await
            .map_err(git_error)?,
        (None, Some(pr_number)) => Box::pin(git_prs::checkout_pr(toplevel, pr_number))
            .await
            .map_err(git_error)?,
        _ => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Provide either 'branch' or 'pr_number'",
            ));
        }
    };
    Ok(Json(content_envelope(json!({
        "ok": true,
        "branch": branch,
    }))))
}

/// `vcs/commit`: create a git commit.
pub(crate) async fn commit(
    toplevel: Option<&Path>,
    body: &VcsCommitBody,
) -> ApiResult<Json<Value>> {
    let toplevel = toplevel.ok_or_else(not_a_repository)?;
    let summary = Box::pin(git::commit(toplevel, &body.message, body.stage_all))
        .await
        .map_err(git_error)?;
    Ok(Json(content_envelope(json!({
        "ok": true,
        "summary": summary,
    }))))
}

/// `vcs/sync`: fetch, pull, or push against the configured remote.
pub(crate) async fn sync(toplevel: Option<&Path>, body: &VcsSyncBody) -> ApiResult<Json<Value>> {
    let toplevel = toplevel.ok_or_else(not_a_repository)?;
    let summary = Box::pin(git::sync(toplevel, &body.action))
        .await
        .map_err(git_error)?;
    Ok(Json(content_envelope(json!({
        "ok": true,
        "action": body.action,
        "summary": summary,
    }))))
}

/// `vcs/commits`: paginated recent commits.
pub(crate) async fn commits(
    toplevel: Option<&Path>,
    query: &VcsCommitsQuery,
) -> ApiResult<Json<Value>> {
    let offset = query.offset.unwrap_or(0);
    let limit = query.limit.unwrap_or(10);
    let Some(toplevel) = toplevel else {
        return Ok(Json(content_envelope(
            git::CommitsPage::empty(offset).to_json(),
        )));
    };
    let page = Box::pin(git::recent_commits(toplevel, offset, limit))
        .await
        .map_err(git_error)?;
    Ok(Json(content_envelope(page.to_json())))
}

/// `vcs/prs`: paginated pull requests for the checkout's origin remote.
pub(crate) async fn prs(toplevel: Option<&Path>, query: &VcsPrsQuery) -> ApiResult<Json<Value>> {
    let state = query.state.as_deref().unwrap_or("open");
    let author = query.author.as_deref().unwrap_or("all");
    let page = query.page.unwrap_or(1).max(1);
    let limit = query.limit.unwrap_or(10);
    let Some(toplevel) = toplevel else {
        return Ok(Json(content_envelope(
            git_prs::PullRequestsPage::unsupported("none", "Not a git repository", None, page)
                .to_json(),
        )));
    };
    let result = Box::pin(git_prs::list_pull_requests(
        toplevel,
        state,
        author,
        page,
        limit,
        query.refresh,
    ))
    .await;
    Ok(Json(content_envelope(result.to_json())))
}

const AI_COMMIT_MAX_PATCH_FILES: usize = 12;
const AI_COMMIT_MAX_DIFF_CHARS: usize = 14_000;

fn is_low_signal_diff_path(path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lock"
            | "bun.lockb"
            | "poetry.lock"
            | "uv.lock"
            | "go.sum"
            | "composer.lock"
            | "gemfile.lock"
    ) || name.ends_with(".min.js")
        || name.ends_with(".min.css")
        || name.ends_with(".map")
}

fn truncate_diff_chars(s: &str, max_chars: usize) -> String {
    if let Some((idx, _)) = s.char_indices().nth(max_chars) {
        let mut out = s[..idx].to_owned();
        out.push_str("\n\n...[diff truncated for commit message generation]");
        return out;
    }
    s.to_owned()
}

/// Gather recent commit subjects and bounded diff context directly from `toplevel`.
/// Returns `Ok(None)` when there are zero target changes to commit.
pub(crate) async fn prepare_ai_commit_prompt(
    toplevel: &Path,
    stage_all: bool,
    locale: Option<&str>,
) -> Result<Option<String>, (StatusCode, Json<Value>)> {
    let commits_page = Box::pin(git::recent_commits(toplevel, 0, 5))
        .await
        .unwrap_or_else(|_| git::CommitsPage::empty(0));
    let recent_subjects: Vec<String> = commits_page
        .items
        .into_iter()
        .map(|c| c.subject.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();

    let changed = Box::pin(git::changed_files(toplevel, git::VcsMode::Working))
        .await
        .map_err(git_error)?;
    let target_files: Vec<_> = changed
        .files
        .into_iter()
        .filter(|f| stage_all || f.staged)
        .collect();
    if target_files.is_empty() {
        return Ok(None);
    }

    let mut diff_context = String::new();
    diff_context.push_str("Changed files:\n");
    for f in &target_files {
        diff_context.push_str(&format!("- [{}] {}", f.status.as_str(), f.path));
        if let Some(a) = f.additions {
            diff_context.push_str(&format!(" (+{a}/-{})", f.deletions));
        }
        if f.binary {
            diff_context.push_str(" (binary)");
        }
        diff_context.push('\n');
    }

    diff_context.push_str("\nPatches:\n");
    let non_binary: Vec<_> = target_files.iter().filter(|f| !f.binary).collect();
    let has_high_signal = non_binary.iter().any(|f| !is_low_signal_diff_path(&f.path));
    for f in non_binary
        .into_iter()
        .filter(|f| !has_high_signal || !is_low_signal_diff_path(&f.path))
        .take(AI_COMMIT_MAX_PATCH_FILES)
    {
        if diff_context.chars().count() >= AI_COMMIT_MAX_DIFF_CHARS {
            break;
        }
        if let Ok(Some(item)) = Box::pin(git::changed_file_patch(
            toplevel,
            git::VcsMode::Working,
            &f.path,
            git::DEFAULT_CONTEXT_LINES,
        ))
        .await
        {
            if !item.patch.trim().is_empty() {
                diff_context.push_str(&format!("--- file: {} ---\n", f.path));
                diff_context.push_str(&item.patch);
                if !item.patch.ends_with('\n') {
                    diff_context.push('\n');
                }
            }
        }
    }
    let diff_context = truncate_diff_chars(&diff_context, AI_COMMIT_MAX_DIFF_CHARS);

    let mut prompt = String::new();
    prompt.push_str(
        "Generate a concise, accurate Git commit message for the changes below, matching the style and conventions of the recent commits in this repository.\n\n",
    );
    prompt.push_str(
        "IMPORTANT: Do NOT run any shell commands, do NOT call any tools, do NOT modify any files, and do NOT wrap your response in markdown code fences (```) or quotes. Output ONLY the raw commit message text (a single-line subject <= 72 chars, plus an optional blank line and short bullet body only if multiple distinct changes require it).\n\n",
    );
    if stage_all {
        prompt.push_str("Scope: all current working-tree changes.\n");
    } else {
        prompt.push_str("Scope: staged changes only.\n");
    }
    if !recent_subjects.is_empty() {
        prompt.push_str("\nRecent commits in this repository:\n");
        for subject in &recent_subjects {
            prompt.push_str("- ");
            prompt.push_str(subject);
            prompt.push('\n');
        }
    } else {
        let norm = locale.unwrap_or("").trim().to_ascii_lowercase();
        let fallback_lang = if norm == "zh-cn" || norm == "zh-hans" {
            "Chinese (Simplified) or English"
        } else if norm == "zh-tw" || norm == "zh-hant" {
            "Chinese (Traditional) or English"
        } else {
            "English"
        };
        prompt.push_str(&format!(
            "\nNo recent commits exist yet; write the message in concise {fallback_lang}.\n"
        ));
    }
    prompt.push_str("\nChanges:\n");
    prompt.push_str(&diff_context);
    Ok(Some(prompt))
}

pub(crate) fn sanitize_ai_commit_message(raw: &str) -> Result<String, String> {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut text = normalized.trim().to_owned();

    if text.starts_with("```") {
        let after_open = &text[3..];
        if let Some(first_nl) = after_open.find('\n') {
            let body = &after_open[first_nl + 1..];
            if let Some(stripped) = body.trim_end().strip_suffix("```") {
                text = stripped.trim().to_owned();
            }
        } else if let Some(stripped) = after_open.strip_suffix("```") {
            text = stripped.trim().to_owned();
        }
    }

    if !text.contains('\n') && text.len() >= 2 {
        for delim in ['"', '\'', '`'] {
            if text.starts_with(delim) && text.ends_with(delim) {
                text = text[1..text.len() - 1].trim().to_owned();
                break;
            }
        }
    }

    let cleaned = text.trim().to_owned();
    if cleaned.is_empty() {
        return Err("Agent returned an empty commit message".into());
    }
    Ok(cleaned)
}

#[cfg(test)]
mod tests {
    use crate::*;
    use axum::http::StatusCode;
    use serde_json::Value;
    use std::collections::HashMap;

    use super::{VcsDiscardBody, VcsFileQuery, VcsFilesQuery};

    /// A terminal whose panes report each one's cwd; any other id is not
    /// found. Registered for the life of the test process.
    fn fake_terminal(panes: HashMap<&str, Option<PathBuf>>) -> String {
        let fake = FakeHerdr::start(Vec::new());
        fake.set_panes(Value::Array(
            panes
                .into_iter()
                .map(|(id, cwd)| json!({ "pane_id": id, "cwd": cwd }))
                .collect(),
        ));
        let socket = fake.socket_path.to_string_lossy().into_owned();
        std::mem::forget(fake);
        socket
    }

    /// `w1:p1` sits in a subdirectory of a checkout, `w1:p2` in a plain
    /// directory, `w1:p3` reports no cwd and `w1:p4` a deleted one.
    fn pane_state(name: &str) -> (AppState, PathBuf, PathBuf) {
        let (root, repo) = git_test_repo(name);
        let plain = root.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let socket = fake_terminal(HashMap::from([
            ("w1:p1", Some(repo.join("src"))),
            ("w1:p2", Some(plain)),
            ("w1:p3", None),
            ("w1:p4", Some(root.join("gone"))),
        ]));
        let mut state = test_state("admin", vec![test_device("d1", "token")]);
        state.config.sessions[0].socket_path = socket;
        (state, root, repo)
    }

    fn pane(id: &str) -> Path<(String, String)> {
        Path(("default".into(), id.into()))
    }

    fn file_query(mode: Option<&str>, path: &str, context: Option<u32>) -> VcsFileQuery {
        VcsFileQuery {
            mode: mode.map(str::to_string),
            path: Some(path.to_string()),
            context,
        }
    }

    fn code(refusal: &(StatusCode, Json<Value>)) -> Value {
        error_body(refusal)["error"]["code"].clone()
    }

    #[tokio::test]
    async fn pane_vcs_files_and_file_answer_from_the_panes_cwd() {
        let (state, root, repo) = pane_state("pane-vcs-files");
        // Boxed: a debug build's test future holding every call inline
        // overflows the test thread's stack.
        let files = |id: &str, mode: Option<&str>| {
            Box::pin(pane_vcs_files(
                State(state.clone()),
                pane(id),
                Query(VcsFilesQuery {
                    mode: mode.map(str::to_string),
                }),
                bearer_headers("token"),
            ))
        };

        let Json(answer) = files("w1:p1", None).await.expect("lists");
        assert_eq!(answer["schema_version"], CONTENT_SCHEMA_VERSION);
        let data = &answer["data"];
        assert_eq!(data["vcs"], "git");
        assert!(data["reason"].is_null());
        assert_eq!(data["mode"], "working");
        assert_eq!(data["truncated"], false);
        assert_eq!(data["repo"]["branch"], "main");
        assert_eq!(data["repo"]["detached"], false);
        assert!(data["repo"]["upstream"].is_null());
        assert_eq!(data["repo"]["ahead"], 0);
        let list = data["files"].as_array().unwrap();
        assert_eq!(list.len(), 2, "{list:?}");
        let modified = list.iter().find(|f| f["path"] == "src/a.ts").unwrap();
        assert_eq!(modified["status"], "modified");
        assert_eq!(modified["additions"], 1);
        assert_eq!(modified["deletions"], 1);
        let untracked = list.iter().find(|f| f["path"] == "notes.md").unwrap();
        assert_eq!(untracked["status"], "untracked");

        // A commit on a side branch shows up against the default branch.
        for args in [
            vec!["checkout", "-q", "-b", "feat"],
            vec!["add", "src/a.ts"],
            vec!["commit", "-q", "-m", "change"],
        ] {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}");
        }
        let Json(branch) = files("w1:p1", Some("branch")).await.expect("lists");
        assert_eq!(branch["data"]["mode"], "branch");
        assert_eq!(branch["data"]["base"], "main");
        assert_eq!(branch["data"]["repo"]["branch"], "feat");
        assert!(branch["data"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "src/a.ts"));

        let refusal = files("w1:p1", Some("committed")).await.expect_err("mode");
        assert_eq!(refusal.0, StatusCode::BAD_REQUEST);
        assert_eq!(code(&refusal), "invalid_mode");

        // Outside a checkout, with no cwd, or with a deleted cwd: the same
        // empty answer the agent route gives, not an error.
        for id in ["w1:p2", "w1:p3", "w1:p4"] {
            let Json(none) = files(id, None).await.expect("answers");
            assert!(none["data"]["vcs"].is_null(), "{id}");
            assert_eq!(none["data"]["reason"], "not_a_repository", "{id}");
            assert_eq!(none["data"]["files"], json!([]), "{id}");
            assert!(none["data"].get("repo").is_none(), "{id}");
        }

        let refusal = files("w1:p9", None).await.expect_err("no such pane");
        assert_eq!(refusal.0, StatusCode::NOT_FOUND);
        assert_eq!(code(&refusal), "unknown_pane");

        let refusal = Box::pin(pane_vcs_files(
            State(state.clone()),
            pane("w1:p1"),
            Query(VcsFilesQuery { mode: None }),
            bearer_headers("not-a-token"),
        ))
        .await
        .expect_err("needs a device");
        assert_eq!(refusal.0, StatusCode::FORBIDDEN);

        let file = |id: &str, query: VcsFileQuery| {
            Box::pin(pane_vcs_file(
                State(state.clone()),
                pane(id),
                Query(query),
                bearer_headers("token"),
            ))
        };
        let Json(one) = file("w1:p1", file_query(None, "notes.md", None))
            .await
            .expect("patch");
        assert_eq!(one["data"]["path"], "notes.md");
        assert_eq!(one["data"]["status"], "untracked");
        assert!(one["data"]["patch"].as_str().unwrap().contains("+new"));

        let Json(wide) = file("w1:p1", file_query(Some("branch"), "src/a.ts", Some(0)))
            .await
            .expect("patch");
        let patch = wide["data"]["patch"].as_str().unwrap();
        assert!(patch.contains("-const b = 2;\n+const B = 2;"), "{patch}");
        // Zero context: the unchanged first line is not in the patch.
        assert!(
            !patch.lines().any(|line| line == " const a = 1;"),
            "{patch}"
        );

        for unknown in ["nope.txt", "../x", "/etc/passwd", "*", "src"] {
            let refusal = file("w1:p1", file_query(None, unknown, None))
                .await
                .expect_err("not a change");
            assert_eq!(refusal.0, StatusCode::NOT_FOUND, "{unknown:?}");
            assert_eq!(code(&refusal), "unknown_path", "{unknown:?}");
        }
        let refusal = file("w1:p1", file_query(Some("staged"), "src/a.ts", None))
            .await
            .expect_err("bad mode");
        assert_eq!(code(&refusal), "invalid_mode");
        for id in ["w1:p2", "w1:p3", "w1:p4"] {
            let refusal = file(id, file_query(None, "src/a.ts", None))
                .await
                .expect_err("no checkout");
            assert_eq!(refusal.0, StatusCode::NOT_FOUND, "{id}");
            assert_eq!(code(&refusal), "not_a_repository", "{id}");
        }
        let refusal = file("w1:p9", file_query(None, "src/a.ts", None))
            .await
            .expect_err("no such pane");
        assert_eq!(code(&refusal), "unknown_pane");

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn pane_vcs_discard_restores_deletes_and_refuses() {
        let (state, root, repo) = pane_state("pane-vcs-discard");
        let discard = |id: &str, path: &str, headers: HeaderMap| {
            Box::pin(discard_pane_vcs_file(
                State(state.clone()),
                pane(id),
                headers,
                Json(VcsDiscardBody {
                    path: path.to_string(),
                }),
            ))
        };

        let refusal = discard("w1:p1", "src/a.ts", bearer_headers("wrong"))
            .await
            .expect_err("needs a device");
        assert_eq!(refusal.0, StatusCode::FORBIDDEN);
        assert!(std::fs::read_to_string(repo.join("src/a.ts"))
            .unwrap()
            .contains("const B"));

        let Json(restored) = discard("w1:p1", "src/a.ts", bearer_headers("token"))
            .await
            .expect("restores");
        assert_eq!(restored["data"]["path"], "src/a.ts");
        assert_eq!(restored["data"]["action"], "restored");
        assert!(std::fs::read_to_string(repo.join("src/a.ts"))
            .unwrap()
            .contains("const b"));

        let Json(deleted) = discard("w1:p1", "notes.md", bearer_headers("token"))
            .await
            .expect("deletes");
        assert_eq!(deleted["data"]["action"], "deleted");
        assert!(!repo.join("notes.md").exists());

        // Already restored, a glob, a directory, an escape: none is a row.
        for unknown in ["nope.txt", "../x", "src/a.ts", "*", "src", "/etc/passwd"] {
            let refusal = discard("w1:p1", unknown, bearer_headers("token"))
                .await
                .expect_err("unknown");
            assert_eq!(refusal.0, StatusCode::NOT_FOUND, "{unknown:?}");
            assert_eq!(code(&refusal), "unknown_path", "{unknown:?}");
        }

        for id in ["w1:p2", "w1:p3", "w1:p4"] {
            let refusal = discard(id, "src/a.ts", bearer_headers("token"))
                .await
                .expect_err("no checkout");
            assert_eq!(refusal.0, StatusCode::NOT_FOUND, "{id}");
            assert_eq!(code(&refusal), "not_a_repository", "{id}");
        }
        let refusal = discard("w1:p9", "src/a.ts", bearer_headers("token"))
            .await
            .expect_err("no such pane");
        assert_eq!(refusal.0, StatusCode::NOT_FOUND);
        assert_eq!(code(&refusal), "unknown_pane");

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn discovery_announces_the_pane_changes_routes() {
        let state = test_state("admin", Vec::new());
        let body = discovery::build_discovery(&state, false, true).await;
        assert!(body["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "pane_vcs_files"));
        assert_eq!(body["planes"]["terminal"]["features"]["vcsFiles"], true);
    }
}
