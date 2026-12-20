//! Git worktrees for parallel items: snapshot, add, diff, merge back and
//! remove. Stubs until the `parallel-core` track; every call fails.
#![allow(dead_code)]

use std::path::Path;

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

fn unavailable() -> anyhow::Error {
    anyhow::anyhow!("worktrees are not available yet")
}

pub(crate) async fn snapshot(_repo: &Path) -> anyhow::Result<String> {
    Err(unavailable())
}

pub(crate) async fn add_worktree(
    _repo: &Path,
    _base: &str,
    _dir: &Path,
    _branch: &str,
) -> anyhow::Result<WorktreeRef> {
    Err(unavailable())
}

pub(crate) async fn changes(_wt: &WorktreeRef) -> anyhow::Result<Vec<ChangedFile>> {
    Err(unavailable())
}

pub(crate) async fn merge_into(_main: &Path, _wt: &WorktreeRef) -> anyhow::Result<MergeOutcome> {
    Err(unavailable())
}

pub(crate) async fn remove(_wt: &WorktreeRef) -> anyhow::Result<()> {
    Err(unavailable())
}
