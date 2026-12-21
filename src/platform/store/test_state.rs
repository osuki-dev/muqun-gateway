//! The scratch directory one test process keeps its state in, and its end.
//!
//! Every test binary writes stores, message images and the unpacked terminal
//! helper under one directory in the temp directory. It is removed when the
//! process exits, whether its tests passed or failed (`exit` runs the
//! handler registered here in both cases). A process that is killed cannot
//! run it, so the next test process sweeps directories whose owner is gone:
//! the owner holds a lock on a mark inside its directory for as long as it
//! lives, and the kernel lets go of that lock however the process ends.
//! Directories without the mark are never swept.
//!
//! A second directory, [`files_dir`], holds fixture files a test hands the
//! gateway as the user's own: those must not lie under the state directory,
//! whose files the gateway refuses to serve. It ends the same way.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const PREFIX: &str = "muqun-gateway-test-state-";
const FILES_PREFIX: &str = "muqun-gateway-test-files-";
#[cfg(unix)]
const OWNER_MARK: &str = ".owner.lock";

static DIR: OnceLock<PathBuf> = OnceLock::new();
static FILES_DIR: OnceLock<PathBuf> = OnceLock::new();
static OWNER_PID: OnceLock<u32> = OnceLock::new();
static AT_EXIT: std::sync::Once = std::sync::Once::new();
#[cfg(unix)]
static OWNER_LOCKS: std::sync::Mutex<Vec<std::fs::File>> = std::sync::Mutex::new(Vec::new());

/// This process's state directory, created on first use.
pub(crate) fn dir() -> PathBuf {
    DIR.get_or_init(|| create(PREFIX)).clone()
}

/// This process's directory for fixture files outside the state directory,
/// created on first use.
pub(crate) fn files_dir() -> PathBuf {
    FILES_DIR.get_or_init(|| create(FILES_PREFIX)).clone()
}

fn create(prefix: &str) -> PathBuf {
    let base = std::env::temp_dir();
    sweep(&base);
    let pid = std::process::id();
    let dir = base.join(format!("{prefix}{pid}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("failed to create a test directory");
    let _ = OWNER_PID.set(pid);
    hold(&dir);
    AT_EXIT.call_once(|| {
        #[cfg(unix)]
        // SAFETY: registers a plain function with no captured state.
        unsafe {
            libc::atexit(remove_at_exit);
        }
    });
    dir
}

/// Mark `dir` as owned by this process for as long as it lives. The mark is
/// locked before it gets its name, so a sweeper never sees it unlocked.
#[cfg(unix)]
fn hold(dir: &Path) {
    use std::os::fd::AsRawFd as _;
    let staging = dir.join(format!("{OWNER_MARK}.new"));
    let Ok(file) = std::fs::File::create(&staging) else {
        return;
    };
    // SAFETY: `file` is an open descriptor owned by this function.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return;
    }
    if std::fs::rename(&staging, dir.join(OWNER_MARK)).is_ok() {
        OWNER_LOCKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(file);
    }
}

#[cfg(not(unix))]
fn hold(_dir: &Path) {}

/// Remove the marked state directories under `base` whose owner is gone.
#[cfg(unix)]
fn sweep(base: &Path) {
    use std::os::fd::AsRawFd as _;
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with(PREFIX) || name.starts_with(FILES_PREFIX))
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let dir = entry.path();
        let Ok(mark) = std::fs::File::open(dir.join(OWNER_MARK)) else {
            continue;
        };
        // SAFETY: `mark` is an open descriptor owned by this loop iteration.
        if unsafe { libc::flock(mark.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(not(unix))]
fn sweep(_base: &Path) {}

#[cfg(unix)]
extern "C" fn remove_at_exit() {
    let _ = std::panic::catch_unwind(|| {
        // A forked child that exits must not take its parent's state along.
        if OWNER_PID.get() != Some(&std::process::id()) {
            return;
        }
        for dir in [DIR.get(), FILES_DIR.get()].into_iter().flatten() {
            // A store thread may still be writing as the process ends.
            for _ in 0..2 {
                if std::fs::remove_dir_all(dir).is_ok() || !dir.exists() {
                    break;
                }
            }
        }
    });
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The sweep takes a directory whose owner is gone and leaves one whose
    /// owner lives and one that carries no mark.
    #[test]
    fn the_sweep_removes_only_marked_directories_whose_owner_is_gone() {
        let base = dir().join(format!("sweep-{}", uuid::Uuid::new_v4()));
        let gone = base.join(format!("{PREFIX}1-gone"));
        let living = base.join(format!("{PREFIX}2-living"));
        let unmarked = base.join(format!("{PREFIX}3-unmarked"));
        for dir in [&gone, &living, &unmarked] {
            std::fs::create_dir_all(dir.join("store")).unwrap();
        }
        std::fs::write(gone.join(OWNER_MARK), b"").unwrap();
        let held = std::fs::File::create(living.join(OWNER_MARK)).unwrap();
        {
            use std::os::fd::AsRawFd as _;
            // SAFETY: `held` is an open descriptor owned by this test.
            assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
        }

        sweep(&base);

        assert!(!gone.exists());
        assert!(living.join("store").exists());
        assert!(unmarked.join("store").exists());
        drop(held);
        sweep(&base);
        assert!(!living.exists());
        assert!(unmarked.exists());
    }
}
