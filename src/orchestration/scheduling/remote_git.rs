//! Git checks of a run's work directory that run where the workspace is: on this
//! computer through [`LocalShell`], or on a paired computer through a host that runs
//! the same script there.
//!
//! Every script is fixed POSIX `sh` text. The work directory is only ever the
//! script's working directory; the variable values put in front of the fixed text
//! (a per-call nonce, a base commit id) are validated hex and single-quoted. Scripts
//! run from the top of the work tree, whatever subdirectory `cwd` names.
//!
//! A script prints `__begin__ <nonce>` as its first line and `__end__ <nonce>` as its
//! last, and reaches the end line only when every step succeeded; output missing
//! either line (cut off at the front by a peer's output tail, or at the end) answers
//! `None` or `Err`, and the caller fails closed. The nonce is random per call, so no
//! file name can forge a marker.
//!
//! The person's repository is not changed: the checks build their tree in a
//! temporary index (in a `muqun-git.*` temporary directory removed on exit by a
//! trap), never write the real index (`GIT_OPTIONAL_LOCKS=0`), and move no branch,
//! HEAD or stash. Every git call (in nested repositories too) runs through one
//! wrapper: inherited `GIT_*` cleared, no system or global config, no global
//! attributes file, hooks and fsmonitor off, no optional locks, no pager. The person's
//! clean filters (for example large-file filters) still run during `git add`, as for
//! any `git add`. The checks may add blob, tree and (for a snapshot) commit objects
//! to the object store, unreferenced.
#![allow(dead_code)]

#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use std::time::Duration;

use futures::future::BoxFuture;
#[cfg(unix)]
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
#[cfg(unix)]
const LOCAL_TAIL_BYTES: usize = 16 * 1024 * 1024;
/// How long [`LocalShell`] lets a script run before it is killed.
#[cfg(unix)]
const LOCAL_TIMEOUT: Duration = Duration::from_secs(120);

impl ShellHost for LocalShell {
    fn sh<'a>(&'a self, cwd: &'a str, script: &'a str) -> BoxFuture<'a, anyhow::Result<ShellOut>> {
        Box::pin(run_local(cwd, script, &[]))
    }
}

/// `sh -c <script>` in `cwd` with `env` added to the inherited environment.
#[cfg(unix)]
async fn run_local(cwd: &str, script: &str, env: &[(String, String)]) -> anyhow::Result<ShellOut> {
    let mut child = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (k, v)))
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
    // Stop the whole group gently so `git` ends and the script's trap removes its
    // temporary directory; `kill_on_drop` then ends anything left.
    if let Some(group) = group {
        // SAFETY: `process_group(0)` made the child the leader of this group, and the
        // child has not been reaped yet, so the id is still ours.
        unsafe { libc::killpg(group, libc::SIGTERM) };
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    }
    Err(anyhow::anyhow!("shell script timed out"))
}

/// Windows has no POSIX `sh` to run the fixed scripts with.
#[cfg(not(unix))]
async fn run_local(
    _cwd: &str,
    _script: &str,
    _env: &[(String, String)],
) -> anyhow::Result<ShellOut> {
    anyhow::bail!("local git change checks require a POSIX shell, which is unavailable here")
}

/// Fixed start of every script: stderr dropped (a host that merges it into stdout
/// cannot break the framing), every inherited `GIT_*` cleared, C locale, no system
/// or global config, no lazy fetch, no optional index writes, `g` = git with hooks,
/// fsmonitor, global attributes and global excludes off, run from the top of the
/// work tree, then the first line.
const PRELUDE: &str = r#"set -u
exec 2>/dev/null
for v in $(env | sed -n 's/^\(GIT_[A-Za-z0-9_]*\)=.*/\1/p'); do unset "$v"; done
LC_ALL=C; export LC_ALL
GIT_CONFIG_NOSYSTEM=1; GIT_CONFIG_GLOBAL=/dev/null; GIT_OPTIONAL_LOCKS=0
GIT_TERMINAL_PROMPT=0; GIT_PAGER=cat; GIT_NO_LAZY_FETCH=1
export GIT_CONFIG_NOSYSTEM GIT_CONFIG_GLOBAL GIT_OPTIONAL_LOCKS GIT_TERMINAL_PROMPT GIT_PAGER GIT_NO_LAZY_FETCH
g() { git --no-pager --no-optional-locks -c core.hooksPath=/dev/null -c core.fsmonitor=false -c core.attributesFile=/dev/null -c core.excludesFile=/dev/null "$@"; }
top=$(g rev-parse --show-toplevel) || exit 3
cd "$top" || exit 3
topr=$(pwd -P) || exit 3
printf '__begin__ %s\n' "$nonce"
"#;

const END: &str = "printf '__end__ %s\\n' \"$nonce\"\n";

/// The working tree (tracked and untracked, ignored files excluded) as a tree in a
/// temporary index that HEAD is read into. Sets `head` (`none` when HEAD is unborn;
/// a HEAD that exists but cannot be read stops the script) and `tree`. A `TMPDIR`
/// that is relative or inside the work tree is not used (`/tmp` instead), so the
/// temporary index never lands in the tree it describes.
const TEMP_TREE: &str = r#"tbase=${TMPDIR:-/tmp}
case "$tbase" in /*) ;; *) tbase=/tmp ;; esac
case "$(cd "$tbase" && pwd -P)/" in "$topr"/*) tbase=/tmp ;; esac
tmpd=$(mktemp -d "$tbase/muqun-git.XXXXXX") || exit 3
trap 'rm -rf "$tmpd"' EXIT
trap 'exit 4' HUP INT TERM
GIT_INDEX_FILE="$tmpd/index"; export GIT_INDEX_FILE
if head=$(g rev-parse -q --verify --end-of-options 'HEAD^{commit}'); then
  g read-tree --end-of-options "$head" || exit 5
elif ref=$(g symbolic-ref -q HEAD) && ! g rev-parse -q --verify --end-of-options "$ref" >/dev/null; then
  head=none
else
  exit 5
fi
g add -A -- . || exit 5
tree=$(g write-tree) || exit 5
"#;

/// Resolves `base` to the full id of a commit whose id starts with it (so a branch
/// or tag named like the hex cannot stand in for it).
const VERIFY_BASE: &str = r#"full=$(g rev-parse -q --verify --end-of-options "${base}^{commit}") || exit 6
case "$full" in "$base"*) ;; *) exit 6 ;; esac
base=$full
"#;

/// For every gitlink in the temporary tree (a submodule or an embedded repository):
/// its HEAD and the tree of its real content (tracked and untracked files, its own
/// ignore rules applied), built like the top-level tree in a second temporary index;
/// one level deep: a nested tree that holds a gitlink of its own (a submodule or an
/// untracked embedded repository two levels down) stops the script, so deeper work
/// is never invisible. These lines are hashed together. A
/// gitlink whose directory has no `.git` (not checked out) counts as absent. More
/// than 32, a name git has to quote, one whose git directory (a `.git` directory, or
/// the target of a `gitdir:` file) lies outside the work tree, or one that cannot be
/// read stops the script. Nested calls use the same `g` wrapper and environment as
/// the top-level ones.
const FINGERPRINT: &str = r#"g -c core.quotePath=false ls-files -s > "$tmpd/ls" || exit 5
awk 'substr($0, 1, 7) == "160000 "' "$tmpd/ls" > "$tmpd/links" || exit 5
tab=$(printf '\t')
cr=$(printf '\r')
: > "$tmpd/nested" || exit 5
n=0
while IFS= read -r line; do
  p=${line#*"$tab"}
  case "$p" in \"*) exit 9 ;; esac
  n=$((n + 1))
  if [ "$n" -gt 32 ]; then exit 9; fi
  if [ ! -e "$p/.git" ]; then
    printf 'absent %s\n' "$p" >> "$tmpd/nested" || exit 9
    continue
  fi
  if [ -d "$p/.git" ] && [ ! -L "$p/.git" ]; then
    gd=./$p/.git
  else
    first=
    IFS= read -r first < "$p/.git" || [ -n "$first" ] || exit 9
    first=${first%"$cr"}
    case "$first" in 'gitdir: '?*) gd=${first#gitdir: } ;; *) exit 9 ;; esac
    case "$gd" in /*) ;; *) gd=./$p/$gd ;; esac
  fi
  gdr=$(cd "$gd" && pwd -P) || exit 9
  case "$gdr" in "$topr"/*) ;; *) exit 9 ;; esac
  nhead=$(unset GIT_INDEX_FILE; g -C "$p" rev-parse -q --verify --end-of-options 'HEAD^{commit}') || exit 9
  ntree=$(GIT_INDEX_FILE="$tmpd/nidx"; export GIT_INDEX_FILE
    rm -f "$GIT_INDEX_FILE" || exit 1
    g -C "$p" read-tree --end-of-options "$nhead" || exit 1
    g -C "$p" add -A -- . || exit 1
    g -C "$p" ls-files -s > "$tmpd/nls" || exit 1
    deep=$(awk 'substr($0, 1, 7) == "160000 " { c++ } END { print c + 0 }' "$tmpd/nls") || exit 1
    [ "$deep" = 0 ] || exit 1
    g -C "$p" write-tree) || exit 9
  printf '%s %s %s\n' "$nhead" "$ntree" "$p" >> "$tmpd/nested" || exit 9
done < "$tmpd/links"
if [ "$n" -eq 0 ]; then
  nested=none
else
  nested=$(g hash-object --no-filters --stdin < "$tmpd/nested") || exit 9
fi
printf 'fp:%s:%s:%s\n' "$head" "$tree" "$nested"
"#;

/// Numstat (NUL-terminated entries) and one more NUL, then the schema scan of the
/// added lines. The scan prints `s <ordinal>` once per file with a schema statement,
/// `t <ordinal>` when it stops at the byte bound (or `git` failed) while file
/// `<ordinal>` was being read, and `n <count>` with the number of files read. A type
/// change (file to symlink, say) is one numstat entry but two patch blocks with the
/// same `diff --git` line, so a repeated header keeps the ordinal.
///
/// The statement rule is a stopgap copy of `strength::has_schema_statement`: all
/// added lines of a file are joined with newlines and lowercased; a backslash at the
/// end of a line (before LF or CRLF) and literal `\n` / `\t` escapes count as space;
/// then a verb (`create|alter|drop`) followed by whitespace, up to two of the same
/// modifier words (`or replace`, `unique`, `temp`, ...), and `table` or `index` as a
/// whole word. The joined text is bounded by the scan bound: past it the file being
/// read and every later one count as schema changes (S3). Whitespace is built from
/// character codes so every awk reads the bracket the same way.
const CHANGED_PATHS: &str = r#"g diff-tree -r -M --numstat -z --end-of-options "$base" "$tree" -- || exit 7
printf '\000__scan__\n'
{ g diff-tree -r -M -p -U0 --no-color --end-of-options "$base" "$tree" -- || printf '\n__gitfail__\n'; } | awk -v max="$scan_max" '
function judge() { if (idx >= 0 && buf ~ re) print "s " idx; buf = ""; sep = "" }
BEGIN {
  idx = -1; inhead = 0; seen = 0; last = ""; buf = ""; sep = ""
  ws = "[ " sprintf("%c%c%c%c%c", 9, 10, 11, 12, 13) "]+"
  m = "(or" ws "replace|unique|temp|temporary|virtual|global|local|clustered|nonclustered|fulltext|spatial|unlogged|foreign|external|transient)"
  re = "(create|alter|drop)" ws "(" m ws ")?(" m ws ")?(table|index)([^a-z0-9_]|$)"
  bs = sprintf("%c", 92); cr = sprintf("%c", 13); nl = sprintf("%c", 10)
}
{
  seen += length($0) + 1
  if (seen > max) { print "t " idx; done = 1; exit }
  if ($0 == "__gitfail__") { print "t " idx; done = 1; exit }
  if (substr($0, 1, 11) == "diff --git ") {
    if ($0 != last) { judge(); idx++ }
    last = $0; inhead = 1; next
  }
  if (inhead) { if (substr($0, 1, 2) == "@@") inhead = 0; next }
  if (substr($0, 1, 1) == "+") {
    l = tolower(substr($0, 2))
    k = length(l)
    cont = 0
    if (k >= 2 && substr(l, k, 1) == cr && substr(l, k - 1, 1) == bs) { l = substr(l, 1, k - 2); cont = 1 }
    else if (k >= 1 && substr(l, k, 1) == bs) { l = substr(l, 1, k - 1); cont = 1 }
    gsub(/\\[nt]/, " ", l)
    buf = buf sep l
    sep = cont ? " " : nl
  }
}
END { if (!done) { judge(); print "n " (idx + 1) } }' || exit 8
"#;

const STATUS_AND_STAT: &str = r#"st=$(g status --porcelain) || exit 7
ds=$(g -c diff.autoRefreshIndex=false diff --no-color --no-ext-diff --stat --end-of-options "$base" --) || exit 7
if [ -n "$st" ]; then printf '%s\n' "$st"; fi
printf '__stat__\n'
if [ -n "$ds" ]; then printf '%s\n' "$ds"; fi
"#;

const SNAPSHOT: &str = r#"GIT_AUTHOR_NAME='Muqun Shepherd'; GIT_AUTHOR_EMAIL='shepherd@muqun.invalid'
GIT_COMMITTER_NAME='Muqun Shepherd'; GIT_COMMITTER_EMAIL='shepherd@muqun.invalid'
export GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL
if [ "$head" = none ]; then
  c=$(g commit-tree --no-gpg-sign -m 'workspace snapshot' --end-of-options "$tree") || exit 7
else
  c=$(g commit-tree --no-gpg-sign -p "$head" -m 'workspace snapshot' --end-of-options "$tree") || exit 7
fi
printf 'snap:%s\n' "$c"
"#;

/// A commit id as a caller may pass it: 7 to 64 hex characters, nothing else.
fn valid_base(base: &str) -> bool {
    (7..=64).contains(&base.len()) && base.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A full object id as git prints it (SHA-1 or SHA-256).
fn object_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The script text: the validated variable lines, the prelude, the body, the end
/// line. `vars` hold only hex or decimal values (checked by the callers).
fn script(nonce: &str, vars: &[(&str, &str)], body: &str) -> String {
    let mut text = format!("nonce='{nonce}'\n");
    for (name, value) in vars {
        text.push_str(&format!("{name}='{value}'\n"));
    }
    format!("{text}{PRELUDE}{body}{END}")
}

fn new_nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Runs a script and answers the text between the begin and end lines carrying
/// `nonce`, or `None` when the run failed or either line is missing. An unknown
/// exit code is accepted only together with both lines, which the scripts print
/// only after every step succeeded.
async fn run(h: &dyn ShellHost, cwd: &str, nonce: &str, script: &str) -> Option<String> {
    let out = h.sh(cwd, script).await.ok()?;
    if !matches!(out.exit_code, Some(0) | None) {
        return None;
    }
    let text = out.stdout_tail;
    let rest = text.strip_prefix(&format!("__begin__ {nonce}\n"))?;
    let end = format!("__end__ {nonce}");
    let body = rest
        .strip_suffix(&format!("{end}\n"))
        .or_else(|| rest.strip_suffix(&end))?;
    if !(body.is_empty() || body.ends_with('\n')) {
        return None;
    }
    Some(body.to_owned())
}

/// `"r:<head or none>:<tree>"` of the working tree including untracked files, with
/// `":<hash>"` added when the tree holds nested repositories or submodules (their
/// HEADs and uncommitted state). Compare it only with fingerprints from this
/// function.
pub(crate) async fn fingerprint(h: &dyn ShellHost, cwd: &str) -> Option<String> {
    let nonce = new_nonce();
    let script = script(&nonce, &[], &format!("{TEMP_TREE}{FINGERPRINT}"));
    let body = run(h, cwd, &nonce, &script).await?;
    let line = body.strip_suffix('\n')?.strip_prefix("fp:")?;
    let mut parts = line.split(':');
    let (head, tree, nested) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some()
        || !(head == "none" || object_id(head))
        || !object_id(tree)
        || !(nested == "none" || object_id(nested))
    {
        return None;
    }
    if nested == "none" {
        Some(format!("r:{head}:{tree}"))
    } else {
        Some(format!("r:{head}:{tree}:{nested}"))
    }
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
    let base = base.to_ascii_lowercase();
    let nonce = new_nonce();
    let scan_max = CHANGE_SCAN_MAX_BYTES.to_string();
    let script = script(
        &nonce,
        &[("base", &base), ("scan_max", &scan_max)],
        &format!("{TEMP_TREE}{VERIFY_BASE}{CHANGED_PATHS}"),
    );
    let out = run(h, cwd, &nonce, &script).await?;
    let cut = out.rfind('\0')?;
    let numstat = &out[..cut];
    let scan = out[cut + 1..].strip_prefix("__scan__\n")?;
    let mut paths = parse_numstat(numstat)?;
    apply_scan(&mut paths, scan)?;
    Some(paths)
}

/// Parses `git diff --numstat -z` output followed by one extra NUL (so every entry,
/// the last one too, ends in a NUL). A rename is `<a>\t<d>\t\0<old>\0<new>\0`; a
/// binary file has `-` counts.
// For the integration task: replace with `strength::parse_numstat_z` (one parser).
fn parse_numstat(numstat: &str) -> Option<Vec<ChangedPath>> {
    let mut paths = Vec::new();
    let Some(numstat) = numstat.strip_suffix('\0') else {
        return numstat.is_empty().then_some(paths);
    };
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
    let base = base.to_ascii_lowercase();
    let nonce = new_nonce();
    let script = script(
        &nonce,
        &[("base", &base)],
        &format!("{VERIFY_BASE}{STATUS_AND_STAT}"),
    );
    let out = run(h, cwd, &nonce, &script).await?;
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
    let nonce = new_nonce();
    let script = script(&nonce, &[], &format!("{TEMP_TREE}{SNAPSHOT}"));
    let body = run(h, cwd, &nonce, &script)
        .await
        .ok_or_else(|| anyhow::anyhow!("the snapshot script did not finish"))?;
    let id = body
        .strip_suffix('\n')
        .and_then(|l| l.strip_prefix("snap:"))
        .filter(|id| object_id(id))
        .ok_or_else(|| anyhow::anyhow!("the snapshot script printed no commit id"))?;
    Ok(id.to_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// The environment that keeps a git run away from this machine's configuration.
    fn isolated_env(home: &Path) -> Vec<(String, String)> {
        let home = home.to_str().unwrap().to_owned();
        vec![
            ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
            ("GIT_CONFIG_SYSTEM".into(), "/dev/null".into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("HOME".into(), home.clone()),
            ("XDG_CONFIG_HOME".into(), home),
        ]
    }

    /// [`LocalShell`] with the isolated environment.
    struct TestShell {
        env: Vec<(String, String)>,
    }

    impl ShellHost for TestShell {
        fn sh<'a>(
            &'a self,
            cwd: &'a str,
            script: &'a str,
        ) -> BoxFuture<'a, anyhow::Result<ShellOut>> {
            Box::pin(run_local(cwd, script, &self.env))
        }
    }

    /// A temporary repository with one commit; removed on drop.
    struct Repo {
        _dir: tempfile::TempDir,
        home: tempfile::TempDir,
        root: PathBuf,
        shell: TestShell,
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
            let home = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            assert!(!root.starts_with(env!("CARGO_MANIFEST_DIR")));
            // The scripts must clear inherited `GIT_*`: these would otherwise point
            // every call at a repository and index that do not exist.
            let mut env = isolated_env(home.path());
            env.push(("GIT_DIR".into(), "/nonexistent/git".into()));
            env.push(("GIT_INDEX_FILE".into(), "/nonexistent/index".into()));
            let shell = TestShell { env };
            let repo = Self {
                _dir: dir,
                home,
                root,
                shell,
            };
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
            self.git_at(&self.root, args)
        }

        fn git_at(&self, dir: &Path, args: &[&str]) -> String {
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
                .envs(isolated_env(self.home.path()))
                .env("GIT_OPTIONAL_LOCKS", "0")
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        }

        /// A repository with one commit at `rel`, untracked in this one.
        fn nested(&self, rel: &str) -> PathBuf {
            let dir = self.root.join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            self.git_at(&dir, &["init", "-q", "-b", "main"]);
            std::fs::write(dir.join("f"), "f\n").unwrap();
            self.git_at(&dir, &["add", "-A"]);
            self.git_at(&dir, &["commit", "-q", "-m", "nested"]);
            dir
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

    /// Runs the real script in the isolated shell, then hands back a damaged copy of
    /// the output.
    struct Damaged<'r, F: Fn(String) -> String + Send + Sync>(&'r TestShell, F);

    impl<F: Fn(String) -> String + Send + Sync> ShellHost for Damaged<'_, F> {
        fn sh<'a>(
            &'a self,
            cwd: &'a str,
            script: &'a str,
        ) -> BoxFuture<'a, anyhow::Result<ShellOut>> {
            Box::pin(async move {
                let mut out = self.0.sh(cwd, script).await?;
                out.stdout_tail = (self.1)(out.stdout_tail);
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
        let sh = &repo.shell;
        repo.make_index_stale();
        let before = repo.state();
        let f0 = fingerprint(sh, repo.cwd()).await.unwrap();
        let f1 = fingerprint(sh, repo.cwd()).await.unwrap();
        assert_eq!(f0, f1);
        assert_eq!(f0.split(':').nth(1), Some(repo.head().as_str()));
        assert_eq!(repo.state(), before);

        repo.write("notes.txt", "new\n");
        let before = repo.state();
        let f2 = fingerprint(sh, repo.cwd()).await.unwrap();
        assert_ne!(f1, f2);
        assert_eq!(repo.state(), before);
    }

    #[tokio::test]
    async fn uncommitted_work_in_a_nested_repository_changes_the_fingerprint() {
        let repo = Repo::new();
        let sh = &repo.shell;
        let nested = repo.nested("vendor/lib");
        let before = repo.state();
        let f1 = fingerprint(sh, repo.cwd()).await.unwrap();
        assert_eq!(fingerprint(sh, repo.cwd()).await.unwrap(), f1);
        std::fs::write(nested.join("f"), "edited\n").unwrap();
        let f2 = fingerprint(sh, repo.cwd()).await.unwrap();
        assert_ne!(f1, f2);
        assert_eq!(fingerprint(sh, repo.cwd()).await.unwrap(), f2);
        // A second edit of the already modified file is seen.
        std::fs::write(nested.join("f"), "edited again\n").unwrap();
        let f3 = fingerprint(sh, repo.cwd()).await.unwrap();
        assert_ne!(f2, f3);
        // So is a new file in a directory that is already untracked there.
        std::fs::create_dir(nested.join("ud")).unwrap();
        std::fs::write(nested.join("ud/one"), "1\n").unwrap();
        let f4 = fingerprint(sh, repo.cwd()).await.unwrap();
        std::fs::write(nested.join("ud/two"), "2\n").unwrap();
        let f5 = fingerprint(sh, repo.cwd()).await.unwrap();
        assert_ne!(f4, f5);
        assert_eq!(fingerprint(sh, repo.cwd()).await.unwrap(), f5);
        assert_eq!(repo.state(), before);
        // A nested path git has to quote is unreadable.
        let odd = repo.nested("we\"ird");
        assert_eq!(fingerprint(sh, repo.cwd()).await, None);
        std::fs::remove_dir_all(odd).unwrap();
        assert!(fingerprint(sh, repo.cwd()).await.is_some());
        // A repository two levels down, here with an uncommitted edit, is unreadable:
        // it is never invisible.
        let deep = repo.nested("vendor/lib/deep");
        std::fs::write(deep.join("f"), "uncommitted\n").unwrap();
        assert_eq!(fingerprint(sh, repo.cwd()).await, None);
        std::fs::remove_dir_all(deep).unwrap();
        assert!(fingerprint(sh, repo.cwd()).await.is_some());

        // Up to 32 nested repositories are read; one more makes the fingerprint unknown.
        for n in 1..32 {
            repo.nested(&format!("many/r{n:02}"));
        }
        assert!(fingerprint(sh, repo.cwd()).await.is_some());
        repo.nested("many/r32");
        assert_eq!(fingerprint(sh, repo.cwd()).await, None);
    }

    #[tokio::test]
    async fn a_nested_repository_whose_git_directory_lies_outside_is_unreadable() {
        // A `gitdir:` file pointing inside the work tree, as a submodule has, is read.
        let repo = Repo::new();
        let inner = repo.nested("inner");
        let modules = repo.root.join(".git/modules");
        std::fs::create_dir_all(&modules).unwrap();
        std::fs::rename(inner.join(".git"), modules.join("inner")).unwrap();
        std::fs::write(inner.join(".git"), "gitdir: ../.git/modules/inner\n").unwrap();
        assert!(fingerprint(&repo.shell, repo.cwd()).await.is_some());

        // One pointing outside it makes the whole fingerprint unknown.
        let outside = tempfile::tempdir().unwrap();
        let other = repo.nested("moved");
        std::fs::rename(other.join(".git"), outside.path().join("git")).unwrap();
        let target = outside.path().join("git");
        std::fs::write(
            other.join(".git"),
            format!("gitdir: {}\n", target.display()),
        )
        .unwrap();
        assert_eq!(fingerprint(&repo.shell, repo.cwd()).await, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_nested_repository_runs_no_command_from_its_own_config() {
        use std::os::unix::fs::PermissionsExt;

        let repo = Repo::new();
        let nested = repo.nested("lib");
        let marker = repo.home.path().join("fsmonitor-ran");
        let command = repo.home.path().join("fsmonitor.sh");
        std::fs::write(
            &command,
            format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o755)).unwrap();
        repo.git_at(
            &nested,
            &["config", "core.fsmonitor", command.to_str().unwrap()],
        );
        // The command is live: a plain status in the nested repository runs it.
        repo.git_at(&nested, &["status", "--porcelain"]);
        assert!(marker.exists());
        std::fs::remove_file(&marker).unwrap();

        assert!(fingerprint(&repo.shell, repo.cwd()).await.is_some());
        assert!(!marker.exists());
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

        let mut paths = changed_paths(&repo.shell, repo.cwd(), &base).await.unwrap();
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
    async fn schema_statements_are_flagged_exactly_like_the_strength_rule() {
        // The inputs of `strength::has_schema_statement`'s tests, one file each, plus
        // the modifiers and splits that rule accepts; the flags must match its answers.
        let cases: &[(&[&str], bool)] = &[
            (
                &["let x = 1;", "  alter table tasks add column run_id TEXT;"],
                true,
            ),
            (&["let table = create();"], false),
            (&["CREATE", "\tUNIQUE INDEX x ON t (a);"], true),
            (&["Drop\tIndex idx_a;"], true),
            (&["create", "  table t (id int);"], true),
            (&["    \"CREATE \\", "     TABLE t (id INT)\";"], true),
            (&["\"CREATE\\nTABLE t (id INT)\""], true),
            (&["CREATE GLOBAL TEMPORARY TABLE t (a int);"], true),
            (
                &[
                    "    \"CREATE OR REPLACE \\\r",
                    "     TEMP TABLE t (id INT)\";",
                ],
                true,
            ),
            (
                &["drop tables_cache();", "created table", "alter_table()"],
                false,
            ),
            (&["CREATE OR REPLACE TABLE t (a int);"], true),
            (&["create foreign table t (a int);"], true),
            (&["CREATE EXTERNAL TABLE t (a int);"], true),
            (&["create transient table t (a int);"], true),
            (&["CREATE UNIQUE UNLOGGED TEMP TABLE t;"], false),
            (&["we create tables daily; drop indexes too"], false),
            (&["CREATE", "", "UNIQUE", "", "INDEX i ON t (a);"], true),
        ];
        let repo = Repo::new();
        let base = repo.head();
        for (n, (lines, _)) in cases.iter().enumerate() {
            repo.write(
                &format!("case{n:02}.txt"),
                &format!("{}\n", lines.join("\n")),
            );
        }
        let paths = changed_paths(&repo.shell, repo.cwd(), &base).await.unwrap();
        assert_eq!(paths.len(), cases.len());
        for (n, (lines, flagged)) in cases.iter().enumerate() {
            let path = format!("case{n:02}.txt");
            let got = paths.iter().find(|c| c.path == path).unwrap().schema_sql;
            assert_eq!(got, *flagged, "{lines:?}");
        }
    }

    #[tokio::test]
    async fn output_without_the_end_line_is_unknown() {
        let repo = Repo::new();
        let base = repo.head();
        repo.write("src/new.rs", "fn new() {}\n");
        let no_end = Damaged(&repo.shell, |s: String| {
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
        let no_front = Damaged(&repo.shell, |s: String| s[1..].to_owned());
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

        let id = snapshot(&repo.shell, repo.cwd()).await.unwrap();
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

        let (status, stat) = status_and_stat(&repo.shell, repo.cwd(), &base)
            .await
            .unwrap();
        assert_eq!(repo.state(), before);
        assert!(status.lines().any(|l| l == " M docs/a.md"), "{status}");
        assert!(status.lines().any(|l| l == "?? extra.txt"), "{status}");
        assert!(stat.contains("docs/a.md"), "{stat}");
        assert!(stat.contains("1 file changed"), "{stat}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn no_hook_of_the_repository_runs() {
        use std::os::unix::fs::PermissionsExt;

        let repo = Repo::new();
        let base = repo.head();
        let marker = repo.home.path().join("hook-ran");
        let hook = repo.root.join(".git/hooks/post-index-change");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        repo.write("new.txt", "n\n");
        // The hook is live: a plain index write in this repository runs it.
        repo.git(&["update-index", "--refresh"]);
        repo.git(&["add", "-A"]);
        assert!(marker.exists());
        std::fs::remove_file(&marker).unwrap();
        repo.write("newer.txt", "n\n");

        let sh = &repo.shell;
        fingerprint(sh, repo.cwd()).await.unwrap();
        changed_paths(sh, repo.cwd(), &base).await.unwrap();
        status_and_stat(sh, repo.cwd(), &base).await.unwrap();
        snapshot(sh, repo.cwd()).await.unwrap();
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn a_file_named_like_the_base_does_not_change_the_answer() {
        let repo = Repo::new();
        let base = repo.head();
        repo.write(&base, "x\n");
        repo.write(&base[..12], "y\n");
        for b in [base.as_str(), &base[..12]] {
            let paths = changed_paths(&repo.shell, repo.cwd(), b).await.unwrap();
            assert_eq!(paths.len(), 2, "{paths:?}");
            let (status, _) = status_and_stat(&repo.shell, repo.cwd(), b).await.unwrap();
            assert!(status.contains(&format!("?? {base}")), "{status}");
        }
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
        }
        assert!(!repo.root.join("pwned").exists());
        // Valid hex that names no commit is unknown too, and so is a tag named like
        // hex that is not a prefix of the commit it points to.
        assert_eq!(
            changed_paths(&repo.shell, repo.cwd(), "deadbeef00").await,
            None
        );
        let tag = if repo.head().starts_with("cafe1234") {
            "beef1234"
        } else {
            "cafe1234"
        };
        repo.git(&["tag", tag]);
        assert_eq!(changed_paths(&repo.shell, repo.cwd(), tag).await, None);
        assert_eq!(status_and_stat(&repo.shell, repo.cwd(), tag).await, None);
    }

    #[tokio::test]
    async fn an_unborn_a_detached_and_a_broken_head_have_defined_answers() {
        let repo = Repo::empty();
        let sh = &repo.shell;
        repo.write("a.txt", "a\n");
        let before = repo.state();
        let fp = fingerprint(sh, repo.cwd()).await.unwrap();
        assert!(fp.starts_with("r:none:"), "{fp}");
        let id = snapshot(sh, repo.cwd()).await.unwrap();
        assert_eq!(repo.git(&["show", &format!("{id}:a.txt")]), "a\n");
        assert_eq!(repo.git(&["rev-list", "--parents", "-n1", &id]).trim(), id);
        assert_eq!(repo.state(), before);

        let repo = Repo::new();
        let sh = &repo.shell;
        let head = repo.head();
        repo.git(&["checkout", "-q", "--detach"]);
        repo.write("b.txt", "b\n");
        let before = repo.state();
        let fp = fingerprint(sh, repo.cwd()).await.unwrap();
        assert_eq!(fp.split(':').nth(1), Some(head.as_str()));
        let id = snapshot(sh, repo.cwd()).await.unwrap();
        assert_eq!(repo.git(&["rev-parse", &format!("{id}^")]).trim(), head);
        let paths = changed_paths(sh, repo.cwd(), &head[..12]).await.unwrap();
        assert_eq!(paths.len(), 1);
        assert_eq!(repo.state(), before);

        // A branch pointing at a commit that does not exist is unreadable, not unborn.
        let repo = Repo::new();
        let sh = &repo.shell;
        std::fs::write(
            repo.root.join(".git/refs/heads/main"),
            "0123456789012345678901234567890123456789\n",
        )
        .unwrap();
        assert_eq!(fingerprint(sh, repo.cwd()).await, None);
        assert!(snapshot(sh, repo.cwd()).await.is_err());
    }

    #[tokio::test]
    async fn odd_file_names_and_a_submodule_are_listed_exactly() {
        let repo = Repo::new();
        let base = repo.head();
        repo.write("with space.sql", "CREATE TABLE t(x int);\n");
        repo.write("line\nbreak.txt", "plain\n");
        repo.write("+++ b.txt", "plain\n");
        repo.nested("sub");
        let before = repo.state();

        let paths = changed_paths(&repo.shell, repo.cwd(), &base).await.unwrap();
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

        let paths = changed_paths(&repo.shell, repo.cwd(), &base).await.unwrap();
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

        let paths = changed_paths(&repo.shell, repo.cwd(), &base).await.unwrap();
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
