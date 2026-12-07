//! Git checks that run where the workspace is (stub; the `remote-git` track fills
//! it in). Every script prints `__end__` as its last line.
#![allow(dead_code)]

use futures::future::BoxFuture;

use super::ChangedPath;

pub(crate) trait ShellHost: Send + Sync {
    fn sh<'a>(&'a self, cwd: &'a str, script: &'a str) -> BoxFuture<'a, anyhow::Result<ShellOut>>;
}

pub(crate) struct ShellOut {
    pub exit_code: Option<i32>,
    pub stdout_tail: String,
}

pub(crate) struct LocalShell;

impl ShellHost for LocalShell {
    fn sh<'a>(
        &'a self,
        _cwd: &'a str,
        _script: &'a str,
    ) -> BoxFuture<'a, anyhow::Result<ShellOut>> {
        Box::pin(async { Err(anyhow::anyhow!("local shell is not implemented yet")) })
    }
}

pub(crate) async fn fingerprint(_h: &dyn ShellHost, _cwd: &str) -> Option<String> {
    None
}

pub(crate) async fn changed_paths(
    _h: &dyn ShellHost,
    _cwd: &str,
    _base: &str,
) -> Option<Vec<ChangedPath>> {
    None
}

pub(crate) async fn status_and_stat(
    _h: &dyn ShellHost,
    _cwd: &str,
    _base: &str,
) -> Option<(String, String)> {
    None
}

pub(crate) async fn snapshot(_h: &dyn ShellHost, _cwd: &str) -> anyhow::Result<String> {
    Err(anyhow::anyhow!("snapshot is not implemented yet"))
}
