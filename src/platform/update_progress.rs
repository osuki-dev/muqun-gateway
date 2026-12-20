//! Bounded, operation-scoped snapshots shared with the detached updater.
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

pub(crate) const ENV: &str = "MUQUN_UPDATE_OPERATION_ID";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Checking,
    Downloading,
    Verifying,
    Installing,
    Restarting,
    Complete,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub operation_id: uuid::Uuid,
    pub phase: Phase,
    pub received: u64,
    pub total: u64,
}

pub(crate) struct Reporter {
    id: uuid::Uuid,
    path: PathBuf,
}
impl Reporter {
    pub(crate) fn from_env() -> Option<Self> {
        Self::for_operation(std::env::var(ENV).ok()?.parse().ok()?)
    }
    pub(crate) fn for_operation(id: uuid::Uuid) -> Option<Self> {
        Some(Self {
            id,
            path: path().ok()?,
        })
    }
    pub(crate) fn report(&self, phase: Phase, received: u64, total: u64) {
        let progress = Progress {
            operation_id: self.id,
            phase,
            received,
            total,
        };
        if let Err(error) = write_at(&self.path, &progress) {
            tracing::debug!(%error, "could not persist update progress");
        }
    }
}
fn path() -> anyhow::Result<PathBuf> {
    Ok(crate::state_dir()?.join("update-progress.json"))
}
fn write_at(path: &Path, progress: &Progress) -> anyhow::Result<()> {
    super::store::write_secret_file(path, &serde_json::to_vec(progress)?)
}
pub(crate) fn read(id: uuid::Uuid) -> Option<Progress> {
    read_at(&path().ok()?, id)
}
fn read_at(path: &Path, id: uuid::Uuid) -> Option<Progress> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(4097)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 4096 {
        return None;
    }
    let value: Progress = serde_json::from_slice(&bytes).ok()?;
    (value.operation_id == id).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshots_survive_a_reader_restart_without_replaying_previous_operations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("progress.json");
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        let progress = Progress {
            operation_id: first,
            phase: Phase::Downloading,
            received: 1024,
            total: 2048,
        };
        write_at(&path, &progress).unwrap();
        assert_eq!(read_at(&path, first), Some(progress));
        assert_eq!(read_at(&path, second), None);
        let done = Progress {
            operation_id: second,
            phase: Phase::Complete,
            received: 0,
            total: 0,
        };
        write_at(&path, &done).unwrap();
        assert_eq!(read_at(&path, first), None);
        assert_eq!(read_at(&path, second), Some(done));
    }
}
