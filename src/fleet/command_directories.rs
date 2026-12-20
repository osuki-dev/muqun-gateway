//! Admission of a linked computer's initial command directory. This is not
//! a shell sandbox: commands still run with the gateway user's OS permissions.

use std::path::{Path, PathBuf};

/// `cwd` is already canonicalized by the task directory validator. Additional
/// roots are stored as canonical paths by the owner's CLI. Recheck their identity
/// at admission: a missing mount or a root replaced by a symlink grants nothing.
pub(crate) fn allows(cwd: &Path, home: Option<&Path>, roots: &[PathBuf]) -> bool {
    if home
        .and_then(|path| path.canonicalize().ok())
        .is_some_and(|home| cwd.starts_with(home))
    {
        return true;
    }
    roots.iter().any(|root| {
        root.is_absolute()
            && root.parent().is_some()
            && root.is_dir()
            && root.canonicalize().is_ok_and(|actual| actual == *root)
            && cwd.starts_with(root)
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn external_roots_do_not_admit_siblings_escapes_or_retargeted_roots() {
        let scratch = tempfile::tempdir().unwrap();
        let base = scratch.path().canonicalize().unwrap();
        let home = base.join("home");
        let root = base.join("T7/Work");
        let project = root.join("project");
        let sibling = base.join("T7/Workspace");
        for dir in [&home, &project, &sibling] {
            std::fs::create_dir_all(dir).unwrap();
        }
        symlink(&root, home.join("Work")).unwrap();
        let linked_project = home.join("Work/project").canonicalize().unwrap();
        assert!(allows(&home, Some(&home), &[]));
        assert!(!allows(&linked_project, Some(&home), &[]));
        let roots = vec![root.clone()];
        assert!(allows(&linked_project, Some(&home), &roots));
        assert!(!allows(&sibling, Some(&home), &roots));
        symlink(&sibling, root.join("escape")).unwrap();
        assert!(!allows(
            &root.join("escape").canonicalize().unwrap(),
            Some(&home),
            &roots
        ));
        assert!(!allows(
            &root.join("../Workspace").canonicalize().unwrap(),
            Some(&home),
            &roots
        ));

        // An unplugged root and a root replaced with a different symlink
        // must not silently authorize the new target.
        std::fs::rename(&root, base.join("saved-work")).unwrap();
        assert!(!allows(&project, Some(&home), &roots));
        symlink(&sibling, &root).unwrap();
        assert!(!allows(&sibling, Some(&home), &roots));
        assert!(!allows(&sibling, Some(&home), &[PathBuf::from("/")]));
    }
}
