//! Persistent local edits and a shared baseline; stale reads and saves cannot
//! replace newer typing. Empty pending text is an intentional, versioned clear.
use muqun_gateway::agents::drafts::{DraftAttachment, DraftWrite, SessionDraft};
use serde::{Deserialize, Serialize};

fn same_attachments(left: &[DraftAttachment], right: &[DraftAttachment]) -> bool {
    left.iter()
        .map(|file| &file.path)
        .eq(right.iter().map(|file| &file.path))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DraftMemory {
    pub base: Option<SessionDraft>,
    pub pending: Option<String>,
    pub pending_attachments: Option<Vec<DraftAttachment>>,
    pub conflict: Option<SessionDraft>,
    pub edited_ms: u64,
    pub recovery: Option<SessionDraft>,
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
        let changed_without_base = self.base.is_none()
            && (self.text() != text || !same_attachments(self.attachments(), &attachments));
        let changed = changed_without_base
            || text != self.base.as_ref().map_or("", |d| d.text.as_str())
            || !same_attachments(
                self.base
                    .as_ref()
                    .map_or(&[][..], |d| d.attachments.as_slice()),
                &attachments,
            );
        if self.text() != text || !same_attachments(self.attachments(), &attachments) {
            self.edited_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .min(u64::MAX as u128) as u64;
        }
        self.pending = changed.then_some(text);
        self.pending_attachments = changed.then_some(attachments);
    }
    pub fn receive(&mut self, remote: SessionDraft) {
        self.receive_while_editing(remote, false);
    }
    pub fn receive_while_editing(&mut self, remote: SessionDraft, editing: bool) {
        if self.base.as_ref().is_some_and(|b| b.rev > remote.rev) {
            return;
        }
        if (self.pending.is_none() && self.pending_attachments.is_none())
            || (self.text() == remote.text
                && same_attachments(self.attachments(), &remote.attachments))
        {
            self.pending = None;
            self.pending_attachments = None;
            self.conflict = None;
            self.base = Some(remote);
        } else if remote.rev == self.base.as_ref().map_or(0, |b| b.rev)
            || self.base.as_ref().is_some_and(|b| {
                b.text == remote.text && same_attachments(&b.attachments, &remote.attachments)
            })
        {
            self.base = Some(remote);
            self.conflict = None;
        } else {
            let keep_local = editing || self.edited_ms > remote.updated_ms;
            self.recovery = Some(if keep_local {
                remote.clone()
            } else {
                SessionDraft {
                    rev: 0,
                    text: self.text().to_owned(),
                    attachments: self.attachments().to_vec(),
                    updated_ms: self.edited_ms,
                }
            });
            self.base = Some(remote);
            self.conflict = None;
            if !keep_local {
                self.pending = None;
                self.pending_attachments = None;
            }
        }
    }
    pub fn restore(&mut self) {
        let Some(previous) = self.recovery.take() else {
            return;
        };
        let current = SessionDraft {
            rev: 0,
            text: self.text().to_owned(),
            attachments: self.attachments().to_vec(),
            updated_ms: self.edited_ms,
        };
        self.edit_content(previous.text, previous.attachments);
        self.conflict = None;
        self.recovery = Some(current);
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
        let edited_ms = self.edited_ms;
        self.edit_content(local, attachments);
        self.edited_ms = edited_ms;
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
    fn delayed_metadata_update_does_not_restore_a_sent_attachment() {
        let mut saved = remote(1, "");
        saved.attachments.push(DraftAttachment {
            path: "/upload/photo.png".into(),
            name: "photo.png".into(),
            mime: "image/*".into(),
            size: 0,
        });
        let mut memory = DraftMemory::default();
        memory.receive(saved.clone());
        memory.edit_content(String::new(), vec![]);
        memory.edited_ms = 100;
        saved.rev = 2;
        saved.updated_ms = 200;
        saved.attachments[0].name = "Image 1".into();
        saved.attachments[0].mime = "image/png".into();
        saved.attachments[0].size = 128;
        memory.receive(saved);
        assert!(memory.attachments().is_empty());
        let clear = memory
            .write()
            .expect("the intentional clear still needs saving");
        assert_eq!(clear.base_rev, 2);
        assert_eq!(clear.attachments, Some(vec![]));
    }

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
        assert_eq!(memory.recovery.as_ref().unwrap().text, "changed elsewhere");
        memory.acknowledge(saved);
        assert_eq!(memory.write().unwrap().base_rev, 2);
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
        assert_eq!(d.recovery.as_ref().unwrap().text, "typed elsewhere");
        assert_eq!(d.write().unwrap().base_rev, 2);
        d.edit("chosen here".into());
        d.acknowledge(remote(3, "typed here"));
        assert_eq!(d.text(), "chosen here");
        assert_eq!(d.write().unwrap().base_rev, 3);
        d.receive(remote(1, "stale read"));
        assert_eq!(d.text(), "chosen here");
    }
    #[test]
    fn newer_remote_clear_preserves_offline_text_for_reversible_recovery() {
        let mut memory = DraftMemory::default();
        memory.receive(remote(1, "base"));
        memory.edit("offline".into());
        memory.edited_ms = 100;
        let mut cleared = remote(2, "");
        cleared.updated_ms = 200;
        memory.receive(cleared);
        assert_eq!(memory.text(), "");
        assert!(memory.write().is_none());
        memory.restore();
        assert_eq!(memory.text(), "offline");
        assert_eq!(memory.write().unwrap().base_rev, 2);
        memory.restore();
        assert_eq!(memory.text(), "");
    }
    #[test]
    fn typing_during_a_read_is_not_replaced_by_a_remote_clock_ahead() {
        let mut memory = DraftMemory::default();
        memory.receive(remote(1, "base"));
        memory.edit("typing".into());
        memory.edited_ms = 100;
        let mut ahead = remote(2, "elsewhere");
        ahead.updated_ms = 10000;
        memory.receive_while_editing(ahead, true);
        assert_eq!(memory.text(), "typing");
        assert_eq!(memory.recovery.as_ref().unwrap().text, "elsewhere");
        assert_eq!(memory.write().unwrap().base_rev, 2);
    }
}
