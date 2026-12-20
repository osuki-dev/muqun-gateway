//! Durable Gateway attachments and separately disposable image derivatives.
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StorageReport {
    pub originals_bytes: u64,
    pub uploads_bytes: u64,
    pub cache_bytes: u64,
}

fn directory_bytes(path: &Path) -> std::io::Result<u64> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if metadata.is_symlink() {
        return Ok(0);
    }
    if metadata.is_file() {
        return Ok(metadata.len());
    }
    let mut bytes = 0u64;
    for entry in std::fs::read_dir(path)? {
        bytes = bytes.saturating_add(directory_bytes(&entry?.path())?);
    }
    Ok(bytes)
}

/// `clear` never removes originals, uploads, session data or configuration.
pub(crate) fn inspect_in(root: &Path, clear: bool) -> std::io::Result<StorageReport> {
    let images = root.join("message-images");
    let previews = images.join("previews");
    for path in [&images, &previews] {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if !metadata.is_dir() => {
                return Err(std::io::Error::other("image storage is not a directory"))
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    let cache_bytes = crate::agents::message_images::maintain_cache(&previews, clear)?;
    Ok(StorageReport {
        originals_bytes: directory_bytes(&images.join("originals"))?,
        uploads_bytes: directory_bytes(&root.join("uploads"))?,
        cache_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_derivatives_preserves_originals_uploads_and_unknown_files() {
        let root = tempfile::tempdir().unwrap();
        let images = root.path().join("message-images");
        let previews = images.join("previews");
        std::fs::create_dir_all(&previews).unwrap();
        std::fs::create_dir_all(images.join("originals")).unwrap();
        std::fs::create_dir_all(root.path().join("uploads")).unwrap();
        let original = images.join("originals/image.png");
        let upload = root.path().join("uploads/document.docx");
        let unknown = previews.join("keep-me");
        std::fs::write(&original, b"original").unwrap();
        std::fs::write(&upload, b"document").unwrap();
        std::fs::write(&unknown, b"user data").unwrap();
        let cache = previews.join(format!("v1-{}-384.webp", "a".repeat(64)));
        std::fs::write(&cache, b"preview").unwrap();
        assert_eq!(inspect_in(root.path(), false).unwrap().cache_bytes, 7);
        let after = inspect_in(root.path(), true).unwrap();
        assert_eq!(after.cache_bytes, 0);
        assert_eq!(after.originals_bytes, 8);
        assert_eq!(after.uploads_bytes, 8);
        assert!(!cache.exists());
        assert_eq!(std::fs::read(original).unwrap(), b"original");
        assert_eq!(std::fs::read(upload).unwrap(), b"document");
        assert!(unknown.exists());
        #[cfg(unix)]
        {
            std::fs::remove_file(unknown).unwrap();
            std::fs::remove_dir(&previews).unwrap();
            std::os::unix::fs::symlink(images.join("originals"), &previews).unwrap();
            assert!(inspect_in(root.path(), true).is_err());
            assert!(images.join("originals/image.png").exists());
        }
    }
}
