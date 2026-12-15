//! Persistent local edits and a shared baseline; stale reads and saves cannot
//! replace newer typing. Empty pending text is an intentional, versioned clear.
use muqun_gateway::agents::drafts::{DraftWrite, SessionDraft};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DraftMemory {
    pub base: Option<SessionDraft>,
    pub pending: Option<String>,
    pub conflict: Option<SessionDraft>,
}
impl DraftMemory {
    pub fn text(&self) -> &str {
        self.pending
            .as_deref()
            .or_else(|| self.base.as_ref().map(|d| d.text.as_str()))
            .unwrap_or("")
    }
    pub fn edit(&mut self, text: String) {
        let changed_without_base = self.base.is_none() && self.text() != text;
        self.pending = (changed_without_base
            || text != self.base.as_ref().map_or("", |d| d.text.as_str()))
        .then_some(text);
    }
    pub fn receive(&mut self, remote: SessionDraft) {
        if self.base.as_ref().is_some_and(|b| b.rev > remote.rev) {
            return;
        }
        if self.pending.is_none() || self.text() == remote.text {
            self.pending = None;
            self.conflict = None;
            self.base = Some(remote);
        } else if remote.rev == self.base.as_ref().map_or(0, |b| b.rev)
            || self.base.as_ref().is_some_and(|b| b.text == remote.text)
        {
            self.base = Some(remote);
            self.conflict = None;
        } else {
            self.conflict = Some(remote);
        }
    }
    pub fn acknowledge(&mut self, remote: SessionDraft) {
        if self.base.as_ref().is_some_and(|b| b.rev > remote.rev) {
            return;
        }
        let local = self.text().to_string();
        self.base = Some(remote);
        self.conflict = None;
        self.edit(local);
    }
    pub fn write(&self) -> Option<DraftWrite> {
        if self.conflict.is_some() {
            return None;
        }
        Some(DraftWrite {
            base_rev: self.base.as_ref().map_or(0, |b| b.rev),
            text: self.pending.clone()?,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn remote(rev: u64, text: &str) -> SessionDraft {
        SessionDraft {
            rev,
            text: text.into(),
            updated_ms: rev,
        }
    }
    #[test]
    fn concurrent_edits_and_late_acknowledgements_keep_both_versions() {
        let mut d = DraftMemory::default();
        d.receive(remote(1, "phone"));
        d.edit("typed here".into());
        d.receive(remote(2, "typed elsewhere"));
        assert_eq!(d.text(), "typed here");
        assert_eq!(d.conflict.as_ref().unwrap().text, "typed elsewhere");
        assert!(d.write().is_none());
        d.base = d.conflict.take();
        d.edit("chosen here".into());
        d.acknowledge(remote(3, "typed here"));
        assert_eq!(d.text(), "chosen here");
        assert_eq!(d.write().unwrap().base_rev, 3);
        d.receive(remote(1, "stale read"));
        assert_eq!(d.text(), "chosen here");
    }
}
