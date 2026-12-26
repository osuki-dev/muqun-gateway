//! Git worktrees for parallel items (`tasks.delegate(isolation: "worktree")`):
//! creates an isolated git worktree + branch from `HEAD` of the caller's repo
//! checkout, preserves monorepo subdirectories, and cleans up failed starts.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context as _};
use tokio::process::Command;

use super::kernel::types::WorktreeRef;

/// One file a worktree changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChangedFile {
    pub path: String,
    pub additions: u32,
    pub deletions: u32,
}

/// What merging a worktree back did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MergeOutcome {
    Applied { files: Vec<String> },
    Conflict { files: Vec<ConflictFile> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConflictFile {
    pub path: String,
    pub ours: Option<String>,
    pub theirs: Option<String>,
}

fn slugify_hint(hint: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in hint.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 20 {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "task".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn worktrees_base_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("muqun-worktrees")
}

async fn git_stdout(cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .await
        .context("failed to invoke git")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("{}", stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Create an isolated Git worktree and branch from `base_cwd`'s `HEAD`.
/// Returns `(WorktreeRef, effective_task_cwd)` where `effective_task_cwd`
/// preserves any subdirectory offset of `base_cwd` inside the repository.
pub(crate) async fn prepare_delegation_worktree(
    base_cwd: &Path,
    goal_hint: &str,
) -> anyhow::Result<(WorktreeRef, PathBuf)> {
    if !base_cwd.is_dir() {
        bail!("cwd '{}' does not exist", base_cwd.display());
    }
    let toplevel = git_stdout(base_cwd, &["rev-parse", "--show-toplevel"])
        .await
        .map_err(|_| {
            anyhow!(
                "cwd '{}' is not inside a Git repository (required for isolation \"worktree\")",
                base_cwd.display()
            )
        })?;
    let base_sha = git_stdout(base_cwd, &["rev-parse", "HEAD"])
        .await
        .map_err(|_| {
            anyhow!(
                "Git repository at '{}' has no HEAD commit yet",
                base_cwd.display()
            )
        })?;
    let canon_repo = std::fs::canonicalize(&toplevel).unwrap_or_else(|_| PathBuf::from(&toplevel));
    let canon_cwd = std::fs::canonicalize(base_cwd).unwrap_or_else(|_| base_cwd.to_path_buf());
    let rel_sub = canon_cwd
        .strip_prefix(&canon_repo)
        .map(Path::to_path_buf)
        .unwrap_or_default();

    let repo_name = canon_repo
        .file_name()
        .map(|n| slugify_hint(&n.to_string_lossy()))
        .unwrap_or_else(|| "repo".into());
    let slug = slugify_hint(goal_hint);
    let short_id: String = uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(8)
        .collect();
    let leaf = format!("{slug}-{short_id}");
    let wt_dir = worktrees_base_dir().join(&repo_name).join(&leaf);
    if let Some(parent) = wt_dir.parent() {
        std::fs::create_dir_all(parent).context("create worktree parent directory")?;
    }
    let branch = format!("muqun/{leaf}");
    let wt_dir_str = wt_dir.to_string_lossy().into_owned();
    let added = Command::new("git")
        .arg("-C")
        .arg(&canon_repo)
        .args(["worktree", "add", "-b", &branch, &wt_dir_str, &base_sha])
        .output()
        .await
        .context("failed to run git worktree add")?;
    if !added.status.success() {
        let stderr = String::from_utf8_lossy(&added.stderr);
        bail!("git worktree add failed: {}", stderr.trim());
    }
    let effective_cwd = if rel_sub.as_os_str().is_empty() {
        wt_dir.clone()
    } else {
        wt_dir.join(rel_sub)
    };
    Ok((
        WorktreeRef {
            dir: wt_dir_str,
            branch,
            base: base_sha,
        },
        effective_cwd,
    ))
}

pub(crate) async fn snapshot(repo: &Path) -> anyhow::Result<String> {
    git_stdout(repo, &["rev-parse", "HEAD"]).await
}

pub(crate) async fn add_worktree(
    repo: &Path,
    base: &str,
    dir: &Path,
    branch: &str,
) -> anyhow::Result<WorktreeRef> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let dir_str = dir.to_string_lossy().into_owned();
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["worktree", "add", "-b", branch, &dir_str, base])
        .output()
        .await?;
    if !out.status.success() {
        bail!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(WorktreeRef {
        dir: dir_str,
        branch: branch.to_owned(),
        base: base.to_owned(),
    })
}

pub(crate) async fn remove(wt: &WorktreeRef) -> anyhow::Result<()> {
    let wt_path = Path::new(&wt.dir);
    if !wt_path.exists() {
        return Ok(());
    }
    let common = git_stdout(wt_path, &["rev-parse", "--git-common-dir"])
        .await
        .ok();
    let _ = Command::new("git")
        .args(["worktree", "remove", "--force", &wt.dir])
        .output()
        .await;
    if wt_path.exists() {
        let _ = std::fs::remove_dir_all(wt_path);
    }
    if let Some(common_dir) = common {
        let repo_parent = Path::new(&common_dir)
            .parent()
            .unwrap_or_else(|| Path::new(&common_dir));
        let _ = Command::new("git")
            .arg("-C")
            .arg(repo_parent)
            .args(["branch", "-D", &wt.branch])
            .output()
            .await;
    }
    Ok(())
}
