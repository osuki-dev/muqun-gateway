//! Persistent local edits and a shared baseline; stale reads and saves cannot
//! replace newer typing. Empty pending text is an intentional, versioned clear.
use muqun_gateway::agents::drafts::{DraftAttachment, DraftWrite, SessionDraft};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DraftMemory {
    pub base: Option<SessionDraft>,
    pub pending: Option<String>,
    pub pending_attachments: Option<Vec<DraftAttachment>>,
    pub conflict: Option<SessionDraft>,
}
impl DraftMemory {
    pub fn text(&self) -> &str {
        self.pending
            .as_deref()
            .or_else(|| self.base.as_ref().map(|d| d.text.as_str()))
            .unwrap_or("")
    }
    pub fn attachments(&self) -> &[DraftAttachment] {
        self.pending_attachments
            .as_deref()
            .or_else(|| self.base.as_ref().map(|d| d.attachments.as_slice()))
            .unwrap_or(&[])
    }
    pub fn edit(&mut self, text: String) {
        self.edit_content(text, self.attachments().to_vec());
    }
    pub fn edit_content(&mut self, text: String, attachments: Vec<DraftAttachment>) {
        let changed_without_base =
            self.base.is_none() && (self.text() != text || self.attachments() != attachments);
        let changed = changed_without_base
            || text != self.base.as_ref().map_or("", |d| d.text.as_str())
            || self
                .base
                .as_ref()
                .map_or(&[][..], |d| d.attachments.as_slice())
                != attachments;
        self.pending = changed.then_some(text);
        self.pending_attachments = changed.then_some(attachments);
    }
    pub fn receive(&mut self, remote: SessionDraft) {
        if self.base.as_ref().is_some_and(|b| b.rev > remote.rev) {
            return;
        }
        if (self.pending.is_none() && self.pending_attachments.is_none())
            || (self.text() == remote.text && self.attachments() == remote.attachments)
        {
            self.pending = None;
            self.pending_attachments = None;
            self.conflict = None;
            self.base = Some(remote);
        } else if remote.rev == self.base.as_ref().map_or(0, |b| b.rev)
            || self
                .base
                .as_ref()
                .is_some_and(|b| b.text == remote.text && b.attachments == remote.attachments)
        {
            self.base = Some(remote);
            self.conflict = None;
        } else {
            self.conflict = Some(remote);
        }
    }
    pub fn acknowledge(&mut self, remote: SessionDraft) {
        if self.base.as_ref().is_some_and(|b| b.rev > remote.rev)
            || self.conflict.as_ref().is_some_and(|b| b.rev > remote.rev)
        {
            return;
        }
        let local = self.text().to_string();
        let mut attachments = self.attachments().to_vec();
        for file in &mut attachments {
            if let Some(saved) = remote
                .attachments
                .iter()
                .find(|saved| saved.path == file.path)
            {
                file.mime = saved.mime.clone();
                file.size = saved.size;
            }
        }
        self.base = Some(remote);
        self.conflict = None;
        self.edit_content(local, attachments);
    }
    pub fn write(&self) -> Option<DraftWrite> {
        if self.conflict.is_some() || (self.pending.is_none() && self.pending_attachments.is_none())
        {
            return None;
        }
        Some(DraftWrite {
            base_rev: self.base.as_ref().map_or(0, |b| b.rev),
            text: self.text().to_owned(),
            attachments: Some(self.attachments().to_vec()),
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn attachment_edits_survive_late_ack_and_conflict() {
        let file = DraftAttachment {
            path: "/upload/image.png".into(),
            name: "image.png".into(),
            mime: "image/*".into(),
            size: 0,
        };
        let mut memory = DraftMemory::default();
        memory.edit_content("image".into(), vec![file.clone()]);
        let mut saved = remote(1, "image");
        saved.attachments = vec![DraftAttachment {
            mime: "image/png".into(),
            size: 128,
            ..file.clone()
        }];
        memory.acknowledge(saved.clone());
        assert!(memory.write().is_none());
        memory.edit_content("image".into(), vec![]);
        memory.receive(remote(2, "changed elsewhere"));
        assert!(memory.attachments().is_empty());
        assert_eq!(memory.conflict.as_ref().unwrap().text, "changed elsewhere");
        memory.acknowledge(saved);
        assert!(memory.write().is_none());
        assert!(memory.attachments().is_empty());
    }
    fn remote(rev: u64, text: &str) -> SessionDraft {
        SessionDraft {
            rev,
            text: text.into(),
            updated_ms: rev,
            attachments: Vec::new(),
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
