//! Git checks of a run's work directory that run where the workspace is: on this
//! computer through [`LocalShell`], or on a paired computer through a host that runs
//! the same script there.
//!
//! Every script is fixed POSIX `sh` text. The work directory is only ever the
//! script's working directory, and the one variable value (a base commit id) is
//! validated as hex and single-quoted before it is put in front of the fixed text.
//! A script prints `__begin__` as its first line and `__end__` as its last, and
//! reaches `__end__` only when every step succeeded; output missing either line
//! (cut off at the front by a peer's output tail, or at the end) answers `None` or
//! `Err`, and the caller fails closed.
//!
//! The person's repository is not changed: the checks build their tree in a
//! temporary index (removed on exit by a trap), never write the real index
//! (`GIT_OPTIONAL_LOCKS=0`), and move no branch, HEAD or stash. They may add blob,
//! tree and (for a snapshot) commit objects to the object store, unreferenced.
#![allow(dead_code)]

use std::process::Stdio;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::io::AsyncReadExt;

use super::{ChangedPath, CHANGE_SCAN_MAX_BYTES};

pub(crate) trait ShellHost: Send + Sync {
    fn sh<'a>(&'a self, cwd: &'a str, script: &'a str) -> BoxFuture<'a, anyhow::Result<ShellOut>>;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ShellOut {
    pub exit_code: Option<i32>,
    pub stdout_tail: String,
}

/// Runs a script with `sh -c` on this computer.
pub(crate) struct LocalShell;

/// The most stdout [`LocalShell`] keeps; it keeps the last bytes, like a peer's tail.
const LOCAL_TAIL_BYTES: usize = 16 * 1024 * 1024;
/// How long [`LocalShell`] lets a script run before it is killed.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(120);

impl ShellHost for LocalShell {
    fn sh<'a>(&'a self, cwd: &'a str, script: &'a str) -> BoxFuture<'a, anyhow::Result<ShellOut>> {
        Box::pin(async move {
            let mut child = tokio::process::Command::new("sh")
                .arg("-c")
                .arg(script)
                .current_dir(cwd)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .process_group(0)
                .spawn()?;
            let group = child.id().and_then(|pid| i32::try_from(pid).ok());
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| anyhow::anyhow!("no stdout"))?;
            let run = async {
                let mut kept: Vec<u8> = Vec::new();
                let mut chunk = vec![0u8; 64 * 1024];
                loop {
                    let n = stdout.read(&mut chunk).await?;
                    if n == 0 {
                        break;
                    }
                    kept.extend_from_slice(&chunk[..n]);
                    if kept.len() > 2 * LOCAL_TAIL_BYTES {
                        kept.drain(..kept.len() - LOCAL_TAIL_BYTES);
                    }
                }
                if kept.len() > LOCAL_TAIL_BYTES {
                    kept.drain(..kept.len() - LOCAL_TAIL_BYTES);
                }
                let status = child.wait().await?;
                anyhow::Ok(ShellOut {
                    exit_code: status.code(),
                    stdout_tail: String::from_utf8_lossy(&kept).into_owned(),
                })
            };
            if let Ok(out) = tokio::time::timeout(LOCAL_TIMEOUT, run).await {
                return out;
            }
            // Stop the whole group gently so `git` ends and the script's trap removes
            // its temporary directory; `kill_on_drop` then ends anything left.
            if let Some(group) = group {
                // SAFETY: `process_group(0)` made the child the leader of this group,
                // and the child has not been reaped yet, so the id is still ours.
                unsafe { libc::killpg(group, libc::SIGTERM) };
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            }
            Err(anyhow::anyhow!("shell script timed out"))
        })
    }
}

/// Fixed start of every script: no inherited repository override, C locale, no
/// optional index writes, run from the top of the work tree, then the first line.
const PRELUDE: &str = r#"set -u
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_COMMON_DIR GIT_NAMESPACE
LC_ALL=C; export LC_ALL
GIT_OPTIONAL_LOCKS=0; export GIT_OPTIONAL_LOCKS
GIT_TERMINAL_PROMPT=0; export GIT_TERMINAL_PROMPT
top=$(git rev-parse --show-toplevel) || exit 3
cd "$top" || exit 3
printf '__begin__\n'
"#;

/// The working tree (tracked and untracked, ignored files excluded) as a tree in a
/// temporary index that HEAD is read into. Sets `head` (or `none`) and `tree`.
const TEMP_TREE: &str = r#"tmpd=$(mktemp -d) || exit 3
trap 'rm -rf "$tmpd"' EXIT
trap 'exit 4' HUP INT TERM
GIT_INDEX_FILE="$tmpd/index"; export GIT_INDEX_FILE
if head=$(git rev-parse -q --verify 'HEAD^{commit}'); then
  git read-tree "$head" || exit 5
else
  head=none
fi
git add -A || exit 5
tree=$(git write-tree) || exit 5
"#;

const VERIFY_BASE: &str = r#"git rev-parse -q --verify "${base}^{commit}" >/dev/null || exit 6
"#;

const FINGERPRINT: &str = r#"printf 'fp:%s:%s\n' "$head" "$tree"
printf '__end__\n'
"#;

/// Numstat (NUL-terminated entries) and one more NUL, then the schema scan of the
/// added lines. The scan prints `s <ordinal>` once per file with a schema statement,
/// `t <ordinal>` when it stops at the byte bound (or `git` failed) while file
/// `<ordinal>` was being read, and `n <count>` with the number of files read. A type
/// change (file to symlink, say) is one numstat entry but two patch blocks with the
/// same `diff --git` line, so a repeated header keeps the ordinal.
const CHANGED_PATHS: &str = r#"git diff-tree -r -M --numstat -z "$base" "$tree" || exit 7
printf '\000__scan__\n'
{ git diff-tree -r -M -p -U0 --no-color "$base" "$tree" || printf '\n__gitfail__\n'; } | awk -v max="$scan_max" '
BEGIN { idx = -1; inhead = 0; seen = 0; hit = 0; last = "" }
{
  seen += length($0) + 1
  if (seen > max) { print "t " idx; done = 1; exit }
  if ($0 == "__gitfail__") { print "t " idx; done = 1; exit }
  if (substr($0, 1, 11) == "diff --git ") {
    if ($0 != last) { idx++; hit = 0 }
    last = $0; inhead = 1; next
  }
  if (inhead) { if (substr($0, 1, 2) == "@@") inhead = 0; next }
  if (!hit && substr($0, 1, 1) == "+") {
    l = tolower($0)
    if (l ~ /^\+.*(create|alter|drop)[ \t\r\f\v]+(table|index)/) { print "s " idx; hit = 1 }
  }
}
END { if (!done) print "n " (idx + 1) }' || exit 8
printf '__end__\n'
"#;

const STATUS_AND_STAT: &str = r#"st=$(git status --porcelain) || exit 7
ds=$(git -c diff.autoRefreshIndex=false diff --no-color --no-ext-diff --stat "$base") || exit 7
if [ -n "$st" ]; then printf '%s\n' "$st"; fi
printf '__stat__\n'
if [ -n "$ds" ]; then printf '%s\n' "$ds"; fi
printf '__end__\n'
"#;

const SNAPSHOT: &str = r#"GIT_AUTHOR_NAME='Muqun Shepherd'; GIT_AUTHOR_EMAIL='shepherd@muqun.invalid'
GIT_COMMITTER_NAME='Muqun Shepherd'; GIT_COMMITTER_EMAIL='shepherd@muqun.invalid'
export GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL
if [ "$head" = none ]; then
  c=$(git commit-tree --no-gpg-sign -m 'workspace snapshot' "$tree") || exit 7
else
  c=$(git commit-tree --no-gpg-sign -p "$head" -m 'workspace snapshot' "$tree") || exit 7
fi
printf 'snap:%s\n' "$c"
printf '__end__\n'
"#;

/// A commit id as a caller may pass it: 7 to 64 hex characters, nothing else.
fn valid_base(base: &str) -> bool {
    (7..=64).contains(&base.len()) && base.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A full object id as git prints it (SHA-1 or SHA-256).
fn object_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn with_base(base: &str, body: &str) -> String {
    // `base` is hex only (checked by the caller), quoted all the same.
    format!("base='{base}'\n{PRELUDE}{body}")
}

/// Runs a script and answers the text between `__begin__` and `__end__`, or `None`
/// when the run failed or either marker is missing. An unknown exit code is
/// accepted only together with both markers, which the scripts print only after
/// every step succeeded.
async fn run(h: &dyn ShellHost, cwd: &str, script: &str) -> Option<String> {
    let out = h.sh(cwd, script).await.ok()?;
    if !matches!(out.exit_code, Some(0) | None) {
        return None;
    }
    let text = out.stdout_tail;
    let rest = text.strip_prefix("__begin__\n")?;
    let body = rest
        .strip_suffix("__end__\n")
        .or_else(|| rest.strip_suffix("__end__"))?;
    if !(body.is_empty() || body.ends_with('\n') || body.ends_with('\0')) {
        return None;
    }
    Some(body.to_owned())
}

/// `"r:<head or none>:<tree>"` of the working tree including untracked files.
/// Compare it only with fingerprints from this function.
pub(crate) async fn fingerprint(h: &dyn ShellHost, cwd: &str) -> Option<String> {
    let script = format!("{PRELUDE}{TEMP_TREE}{FINGERPRINT}");
    let body = run(h, cwd, &script).await?;
    let line = body.strip_suffix('\n')?;
    let (head, tree) = line.strip_prefix("fp:")?.split_once(':')?;
    if !(head == "none" || object_id(head)) || !object_id(tree) {
        return None;
    }
    Some(format!("r:{head}:{tree}"))
}

/// The paths changed from `base` to the working tree (untracked files as added),
/// with renames, line counts and whether added lines carry a schema statement.
/// Files past the scan bound count as having one (fail closed).
pub(crate) async fn changed_paths(
    h: &dyn ShellHost,
    cwd: &str,
    base: &str,
) -> Option<Vec<ChangedPath>> {
    if !valid_base(base) {
        return None;
    }
    let body = format!("scan_max={CHANGE_SCAN_MAX_BYTES}\n{TEMP_TREE}{VERIFY_BASE}{CHANGED_PATHS}");
    let out = run(h, cwd, &with_base(base, &body)).await?;
    let cut = out.rfind('\0')?;
    let numstat = out[..cut].strip_suffix('\0').unwrap_or(&out[..cut]);
    let scan = out[cut + 1..].strip_prefix("__scan__\n")?;
    let mut paths = parse_numstat(numstat)?;
    apply_scan(&mut paths, scan)?;
    Some(paths)
}

/// Parses `git diff --numstat -z` output without its final NUL. A rename is
/// `<a>\t<d>\t\0<old>\0<new>`; a binary file has `-` counts.
// For the integration task: replace with `strength::parse_numstat_z` (one parser).
fn parse_numstat(numstat: &str) -> Option<Vec<ChangedPath>> {
    let mut paths = Vec::new();
    if numstat.is_empty() {
        return Some(paths);
    }
    let mut fields = numstat.split('\0');
    while let Some(entry) = fields.next() {
        let mut parts = entry.splitn(3, '\t');
        let additions = count(parts.next()?)?;
        let deletions = count(parts.next()?)?;
        let path = parts.next()?;
        let (path, old_path) = if path.is_empty() {
            let old = fields.next()?;
            let new = fields.next()?;
            (new.to_owned(), Some(old.to_owned()))
        } else {
            (path.to_owned(), None)
        };
        paths.push(ChangedPath {
            path,
            old_path,
            additions,
            deletions,
            schema_sql: false,
        });
    }
    Some(paths)
}

/// `Some(None)` for a binary count (`-`), `None` for anything unreadable.
fn count(s: &str) -> Option<Option<u32>> {
    if s == "-" {
        Some(None)
    } else {
        s.parse().ok().map(Some)
    }
}

/// Sets `schema_sql` from the scan lines. When the scan stopped early, the file it
/// was reading and every later one are marked; when the scan saw a different
/// number of files than the numstat listed, every file is marked.
fn apply_scan(paths: &mut [ChangedPath], scan: &str) -> Option<()> {
    let mut stopped_at: Option<i64> = None;
    let mut files_read: Option<usize> = None;
    for line in scan.lines() {
        let (kind, n) = line.split_once(' ')?;
        let n: i64 = n.parse().ok()?;
        match kind {
            "s" => {
                if let Some(p) = usize::try_from(n).ok().and_then(|i| paths.get_mut(i)) {
                    p.schema_sql = true;
                }
            }
            "t" => stopped_at = Some(n),
            "n" => files_read = Some(usize::try_from(n).ok()?),
            _ => return None,
        }
    }
    let first_unscanned = match (stopped_at, files_read) {
        (Some(at), None) => usize::try_from(at.max(0)).ok()?,
        (None, Some(read)) if read == paths.len() => return Some(()),
        (None, Some(_)) => 0,
        _ => return None,
    };
    for p in paths.iter_mut().skip(first_unscanned) {
        p.schema_sql = true;
    }
    Some(())
}

/// `git status --porcelain` and `git diff --stat <base>` of the work directory.
pub(crate) async fn status_and_stat(
    h: &dyn ShellHost,
    cwd: &str,
    base: &str,
) -> Option<(String, String)> {
    if !valid_base(base) {
        return None;
    }
    let body = format!("{VERIFY_BASE}{STATUS_AND_STAT}");
    let out = run(h, cwd, &with_base(base, &body)).await?;
    let (status, stat) = if let Some(stat) = out.strip_prefix("__stat__\n") {
        ("", stat)
    } else {
        out.split_once("\n__stat__\n")?
    };
    Some((status.to_owned(), stat.trim_end_matches('\n').to_owned()))
}

/// A commit of the whole working tree (untracked files included) whose parent is
/// HEAD (none when HEAD is unborn). No branch, HEAD or index moves; the commit is
/// referenced by nothing, so keep its id where it is needed.
pub(crate) async fn snapshot(h: &dyn ShellHost, cwd: &str) -> anyhow::Result<String> {
    let script = format!("{PRELUDE}{TEMP_TREE}{SNAPSHOT}");
    let body = run(h, cwd, &script)
        .await
        .ok_or_else(|| anyhow::anyhow!("the snapshot script did not finish"))?;
    let id = body
        .strip_suffix('\n')
        .and_then(|l| l.strip_prefix("snap:"))
        .filter(|id| object_id(id))
        .ok_or_else(|| anyhow::anyhow!("the snapshot script printed no commit id"))?;
    Ok(id.to_owned())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A temporary repository with one commit; removed on drop.
    struct Repo {
        _dir: tempfile::TempDir,
        root: PathBuf,
    }

    impl Repo {
        fn new() -> Self {
            let repo = Self::empty();
            repo.write("README.md", "hello\n");
            repo.write("docs/a.md", "alpha\nbeta\ngamma\n");
            repo.write("src/store.rs", "fn store() {}\n");
            repo.git(&["add", "-A"]);
            repo.git(&["commit", "-q", "-m", "init"]);
            repo
        }

        fn empty() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            assert!(!root.starts_with("/home/ryu/Work/muqun"));
            let repo = Self { _dir: dir, root };
            repo.git(&["init", "-q", "-b", "main"]);
            repo
        }

        fn cwd(&self) -> &str {
            self.root.to_str().unwrap()
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn git(&self, args: &[&str]) -> String {
            git_in(&self.root, args)
        }

        fn head(&self) -> String {
            self.git(&["rev-parse", "HEAD"]).trim().to_owned()
        }

        /// Everything that must not change: status, HEAD, branch, stash list and
        /// the raw bytes of the real index (read before anything runs git).
        fn state(&self) -> (Vec<u8>, String, String, String, String) {
            let index = std::fs::read(self.root.join(".git/index")).unwrap_or_default();
            (
                index,
                self.git(&["status", "--porcelain"]),
                self.git(&["rev-parse", "-q", "--verify", "HEAD"]),
                self.git(&["symbolic-ref", "-q", "HEAD"]),
                self.git(&["stash", "list"]),
            )
        }

        /// Rewrites a tracked file with the same content so the real index is
        /// stat-dirty: any index refresh would rewrite it.
        fn make_index_stale(&self) {
            std::thread::sleep(Duration::from_millis(1100));
            let path = self.root.join("README.md");
            let text = std::fs::read(&path).unwrap();
            std::fs::write(&path, text).unwrap();
        }
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    /// Runs the real script locally, then hands back a damaged copy of the output.
    struct Damaged<F: Fn(String) -> String + Send + Sync>(F);

    impl<F: Fn(String) -> String + Send + Sync> ShellHost for Damaged<F> {
        fn sh<'a>(
            &'a self,
            cwd: &'a str,
            script: &'a str,
        ) -> BoxFuture<'a, anyhow::Result<ShellOut>> {
            Box::pin(async move {
                let mut out = LocalShell.sh(cwd, script).await?;
                out.stdout_tail = (self.0)(out.stdout_tail);
                Ok(out)
            })
        }
    }

    /// Counts calls and runs nothing.
    #[derive(Default)]
    struct Counting(AtomicUsize);

    impl ShellHost for Counting {
        fn sh<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, anyhow::Result<ShellOut>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(ShellOut::default()) })
        }
    }

    #[tokio::test]
    async fn the_fingerprint_changes_with_an_untracked_file_and_not_with_nothing() {
        let repo = Repo::new();
        repo.make_index_stale();
        let before = repo.state();
        let f0 = fingerprint(&LocalShell, repo.cwd()).await.unwrap();
        let f1 = fingerprint(&LocalShell, repo.cwd()).await.unwrap();
        assert_eq!(f0, f1);
        assert!(f0.starts_with(&format!("r:{}:", repo.head())));
        assert_eq!(repo.state(), before);

        repo.write("notes.txt", "new\n");
        let before = repo.state();
        let f2 = fingerprint(&LocalShell, repo.cwd()).await.unwrap();
        assert_ne!(f1, f2);
        assert_eq!(repo.state(), before);
    }

    #[tokio::test]
    async fn changed_paths_sees_renames_untracked_files_and_schema_statements() {
        let repo = Repo::new();
        let base = repo.head();
        repo.git(&["mv", "docs/a.md", "docs/b.md"]);
        repo.write("src/new.rs", "fn new() {}\n");
        repo.write(
            "src/store.rs",
            "fn store() {}\n// ALTER TABLE t ADD COLUMN c;\n",
        );
        let before = repo.state();

        let mut paths = changed_paths(&LocalShell, repo.cwd(), &base).await.unwrap();
        assert_eq!(repo.state(), before);
        paths.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(paths.len(), 3, "{paths:?}");
        assert_eq!(paths[0].path, "docs/b.md");
        assert_eq!(paths[0].old_path.as_deref(), Some("docs/a.md"));
        assert!(!paths[0].schema_sql);
        assert_eq!(paths[1].path, "src/new.rs");
        assert_eq!((paths[1].additions, paths[1].deletions), (Some(1), Some(0)));
        assert!(!paths[1].schema_sql);
        assert_eq!(paths[2].path, "src/store.rs");
        assert!(paths[2].schema_sql);
    }

    #[tokio::test]
    async fn output_without_the_end_line_is_unknown() {
        let repo = Repo::new();
        let base = repo.head();
        repo.write("src/new.rs", "fn new() {}\n");
        let no_end = Damaged(|s: String| {
            let body = s.strip_suffix('\n').unwrap_or(&s);
            body.rsplit_once('\n')
                .map(|(b, _)| format!("{b}\n"))
                .unwrap_or_default()
        });
        assert_eq!(fingerprint(&no_end, repo.cwd()).await, None);
        assert_eq!(changed_paths(&no_end, repo.cwd(), &base).await, None);
        assert!(snapshot(&no_end, repo.cwd()).await.is_err());
    }

    #[tokio::test]
    async fn output_cut_at_the_front_is_unknown_even_with_the_end_line() {
        let repo = Repo::new();
        let base = repo.head();
        repo.write("src/new.rs", "fn new() {}\n");
        let no_front = Damaged(|s: String| s[1..].to_owned());
        assert_eq!(fingerprint(&no_front, repo.cwd()).await, None);
        assert_eq!(changed_paths(&no_front, repo.cwd(), &base).await, None);
        assert_eq!(status_and_stat(&no_front, repo.cwd(), &base).await, None);
    }

    #[tokio::test]
    async fn the_snapshot_contains_uncommitted_work_and_moves_no_branch() {
        let repo = Repo::new();
        let head = repo.head();
        repo.write("README.md", "changed\n");
        repo.write("untracked.txt", "fresh\n");
        repo.make_index_stale();
        let before = repo.state();

        let id = snapshot(&LocalShell, repo.cwd()).await.unwrap();
        assert_eq!(repo.state(), before);
        assert_eq!(repo.git(&["rev-parse", &format!("{id}^")]).trim(), head);
        assert_eq!(repo.git(&["show", &format!("{id}:README.md")]), "changed\n");
        assert_eq!(
            repo.git(&["show", &format!("{id}:untracked.txt")]),
            "fresh\n"
        );
        assert_eq!(repo.git(&["for-each-ref", "--contains", &id]), "");
    }

    #[tokio::test]
    async fn status_and_stat_report_the_work_against_the_base_without_touching_the_index() {
        let repo = Repo::new();
        let base = repo.head();
        repo.write("docs/a.md", "alpha\nbeta\n");
        repo.write("extra.txt", "x\n");
        repo.make_index_stale();
        let before = repo.state();

        let (status, stat) = status_and_stat(&LocalShell, repo.cwd(), &base)
            .await
            .unwrap();
        assert_eq!(repo.state(), before);
        assert!(status.lines().any(|l| l == " M docs/a.md"), "{status}");
        assert!(status.lines().any(|l| l == "?? extra.txt"), "{status}");
        assert!(stat.contains("docs/a.md"), "{stat}");
        assert!(stat.contains("1 file changed"), "{stat}");
    }

    #[tokio::test]
    async fn a_base_that_is_not_a_hex_commit_id_is_refused_and_nothing_runs() {
        let repo = Repo::new();
        for base in [
            "$(touch pwned)",
            "; rm -rf x",
            "abc123'",
            "abc12",
            "HEAD",
            "",
        ] {
            let host = Counting::default();
            assert_eq!(changed_paths(&host, repo.cwd(), base).await, None);
            assert_eq!(status_and_stat(&host, repo.cwd(), base).await, None);
            assert_eq!(host.0.load(Ordering::SeqCst), 0, "{base}");
            assert_eq!(changed_paths(&LocalShell, repo.cwd(), base).await, None);
            assert_eq!(status_and_stat(&LocalShell, repo.cwd(), base).await, None);
        }
        assert!(!repo.root.join("pwned").exists());
        // Valid hex that names no commit is unknown too.
        assert_eq!(
            changed_paths(&LocalShell, repo.cwd(), "deadbeef00").await,
            None
        );
    }

    #[tokio::test]
    async fn an_unborn_and_a_detached_head_have_defined_answers() {
        let repo = Repo::empty();
        repo.write("a.txt", "a\n");
        let before = repo.state();
        let fp = fingerprint(&LocalShell, repo.cwd()).await.unwrap();
        assert!(fp.starts_with("r:none:"), "{fp}");
        let id = snapshot(&LocalShell, repo.cwd()).await.unwrap();
        assert_eq!(repo.git(&["show", &format!("{id}:a.txt")]), "a\n");
        assert_eq!(repo.git(&["rev-list", "--parents", "-n1", &id]).trim(), id);
        assert_eq!(repo.state(), before);

        let repo = Repo::new();
        let head = repo.head();
        repo.git(&["checkout", "-q", "--detach"]);
        repo.write("b.txt", "b\n");
        let before = repo.state();
        assert!(fingerprint(&LocalShell, repo.cwd())
            .await
            .unwrap()
            .starts_with(&format!("r:{head}:")));
        let id = snapshot(&LocalShell, repo.cwd()).await.unwrap();
        assert_eq!(repo.git(&["rev-parse", &format!("{id}^")]).trim(), head);
        let paths = changed_paths(&LocalShell, repo.cwd(), &head[..12])
            .await
            .unwrap();
        assert_eq!(paths.len(), 1);
        assert_eq!(repo.state(), before);
    }

    #[tokio::test]
    async fn odd_file_names_and_a_submodule_are_listed_exactly() {
        let repo = Repo::new();
        let base = repo.head();
        repo.write("with space.sql", "CREATE TABLE t(x int);\n");
        repo.write("line\nbreak.txt", "plain\n");
        repo.write("+++ b.txt", "plain\n");
        let sub = repo.root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        git_in(&sub, &["init", "-q", "-b", "main"]);
        std::fs::write(sub.join("f"), "f\n").unwrap();
        git_in(&sub, &["add", "-A"]);
        git_in(&sub, &["commit", "-q", "-m", "sub"]);
        let before = repo.state();

        let paths = changed_paths(&LocalShell, repo.cwd(), &base).await.unwrap();
        assert_eq!(repo.state(), before);
        let find = |p: &str| {
            paths
                .iter()
                .find(|c| c.path == p)
                .unwrap_or_else(|| panic!("{p}: {paths:?}"))
        };
        assert!(find("with space.sql").schema_sql);
        assert!(!find("line\nbreak.txt").schema_sql);
        assert!(!find("+++ b.txt").schema_sql);
        assert!(!find("sub").schema_sql);
        assert_eq!(paths.len(), 4, "{paths:?}");
    }

    #[tokio::test]
    async fn a_file_turned_into_a_symlink_keeps_the_schema_flags_on_the_right_files() {
        let repo = Repo::new();
        repo.write("z.sql", "-- empty\n");
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "sql"]);
        let base = repo.head();
        std::fs::remove_file(repo.root.join("README.md")).unwrap();
        std::os::unix::fs::symlink("docs/a.md", repo.root.join("README.md")).unwrap();
        repo.write("z.sql", "-- empty\nDROP INDEX i;\n");

        let paths = changed_paths(&LocalShell, repo.cwd(), &base).await.unwrap();
        let flagged: Vec<&str> = paths
            .iter()
            .filter(|c| c.schema_sql)
            .map(|c| c.path.as_str())
            .collect();
        assert_eq!(flagged, ["z.sql"], "{paths:?}");
    }

    #[tokio::test]
    async fn files_past_the_scan_bound_count_as_schema_changes() {
        let repo = Repo::new();
        let base = repo.head();
        repo.write("a_small.txt", "plain\n");
        let line = "x".repeat(99) + "\n";
        repo.write(
            "b_big.txt",
            &line.repeat(CHANGE_SCAN_MAX_BYTES / 100 + 1000),
        );
        repo.write("c_after.txt", "plain\n");

        let paths = changed_paths(&LocalShell, repo.cwd(), &base).await.unwrap();
        let schema = |p: &str| paths.iter().find(|c| c.path == p).unwrap().schema_sql;
        assert!(!schema("a_small.txt"));
        assert!(schema("b_big.txt"));
        assert!(schema("c_after.txt"));
    }

    #[tokio::test]
    async fn the_local_shell_keeps_the_tail_of_a_long_output() {
        let dir = tempfile::tempdir().unwrap();
        let script = format!(
            "i=0; while [ $i -lt {} ]; do printf '%01023d\\n' 0; i=$((i+1)); done; printf 'last\\n'",
            LOCAL_TAIL_BYTES / 1024 + 64
        );
        let out = LocalShell
            .sh(dir.path().to_str().unwrap(), &script)
            .await
            .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout_tail.len(), LOCAL_TAIL_BYTES);
        assert!(out.stdout_tail.ends_with("0\nlast\n"));
        assert!(LocalShell.sh("/nonexistent/dir", "true").await.is_err());
    }
}
