//! Cross-device composer drafts. UI state never performs network or disk I/O.
use super::UiState;
use crate::{
    config::ConfigEdit,
    model::{commands::Command, draft::DraftMemory},
};
use muqun_gateway::agents::drafts::DraftAttachment;
use rune::Tx;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct DraftSync {
    jobs: HashMap<String, Job>,
    submissions: HashMap<u64, (String, String, Vec<DraftAttachment>)>,
    optimistic_empty: HashMap<String, u64>,
}
struct Job {
    computer: String,
    agent: String,
    asid: String,
    next: Instant,
    reading: bool,
    in_flight: bool,
    sent_edit_ms: u64,
    supported: Option<bool>,
    offline: bool,
}
impl UiState {
    pub(crate) fn track_shared_draft(&mut self, computer: &str, asid: &str) {
        let Some(agent) = self.session_by_id(asid).map(|s| s.agent_id.clone()) else {
            return;
        };
        let key = self.session_draft_key_on(computer, asid);
        if !self.cfg.general.shared_drafts.contains_key(&key) {
            let mut memory = DraftMemory::default();
            memory.edit(
                self.cfg
                    .general
                    .drafts
                    .get(&key)
                    .cloned()
                    .unwrap_or_default(),
            );
            self.edit(ConfigEdit::SharedDraft {
                key: key.clone(),
                memory,
            });
        }
        self.draft_sync.jobs.entry(key).or_insert_with(|| Job {
            computer: computer.into(),
            agent,
            asid: asid.into(),
            next: Instant::now(),
            reading: true,
            in_flight: false,
            sent_edit_ms: 0,
            supported: None,
            offline: false,
        });
    }
    pub(crate) fn persist_shared_draft(&mut self, key: &str, text: &str) {
        let Some(asid) = self.selected.clone() else {
            return;
        };
        let computer = self
            .computer_of_session(&asid)
            .unwrap_or_else(|| self.current_computer().to_string());
        self.track_shared_draft(&computer, &asid);
        if text.is_empty() && self.draft_sync.optimistic_empty.contains_key(key) {
            return;
        }
        let mut memory = self
            .cfg
            .general
            .shared_drafts
            .get(key)
            .cloned()
            .unwrap_or_default();
        let mut attachments = staged_attachments(&self.staged);
        for file in &mut attachments {
            if let Some(saved) = memory
                .attachments()
                .iter()
                .find(|old| old.path == file.path)
            {
                file.mime = saved.mime.clone();
                file.size = saved.size;
            }
        }
        if memory.text() == text && memory.attachments() == attachments {
            return;
        }
        memory.edit_content(text.into(), attachments);
        self.edit(ConfigEdit::SharedDraft {
            key: key.into(),
            memory,
        });
        if let Some(job) = self.draft_sync.jobs.get_mut(key) {
            job.next = Instant::now() + Duration::from_millis(1500);
        }
    }
    pub(crate) fn shared_draft_edited(&mut self) {
        if let Some(asid) = self.selected.as_deref() {
            self.draft_sync
                .optimistic_empty
                .remove(&self.session_draft_key(asid));
        }
    }
    pub(crate) fn remember_shared_submission(&mut self, asid: &str, token: u64, text: String) {
        let computer = self
            .computer_of_session(asid)
            .unwrap_or_else(|| self.current_computer().to_owned());
        let key = self.session_draft_key_on(&computer, asid);
        self.draft_sync.optimistic_empty.insert(key.clone(), token);
        let attachments = self
            .cfg
            .general
            .shared_drafts
            .get(&key)
            .map(|d| d.attachments().to_vec())
            .unwrap_or_default();
        self.draft_sync
            .submissions
            .insert(token, (key, text, attachments));
    }
    pub(crate) fn finish_shared_submission(&mut self, token: u64, accepted: bool) {
        let Some((key, sent, attachments)) = self.draft_sync.submissions.remove(&token) else {
            return;
        };
        if !accepted {
            return;
        }
        if self.draft_sync.optimistic_empty.get(&key) != Some(&token) {
            return;
        }
        self.draft_sync.optimistic_empty.remove(&key);
        let Some(mut memory) = self.cfg.general.shared_drafts.get(&key).cloned() else {
            return;
        };
        // A late receipt belongs to its original session, and cannot clear new typing.
        if memory.text().trim() != sent.trim() || !same_files(memory.attachments(), &attachments) {
            return;
        }
        memory.edit_content(String::new(), Vec::new());
        self.apply_shared_draft(&key, memory);
        if let Some(job) = self.draft_sync.jobs.get_mut(&key) {
            job.next = Instant::now();
        }
    }
    pub(crate) fn poll_shared_drafts(&mut self, tx: &mut Tx) {
        // Uploads may finish in an unfocused tile without a text-change event.
        // `self.draft` and `self.staged` always own the focused session's slot
        // even while visiting `Mode::Home` (`start_draft` / `start_staged`).
        let mut snapshots = Vec::new();
        if let Some(asid) = &self.selected {
            snapshots.push((
                self.session_draft_key(asid),
                self.draft.text.clone(),
                self.staged.clone(),
            ));
        }
        for (idx, tile) in self.tiles.iter().enumerate() {
            if idx == self.focus && self.selected.is_some() {
                continue;
            }
            if let Some(asid) = &tile.asid {
                let computer = tile
                    .computer
                    .as_deref()
                    .unwrap_or_else(|| self.current_computer());
                let key = self.session_draft_key_on(computer, asid);
                if !snapshots.iter().any(|(id, _, _)| *id == key) {
                    snapshots.push((key, tile.slot.draft.text.clone(), tile.slot.staged.clone()));
                }
            }
        }
        for (key, text, files) in snapshots {
            if self.draft_sync.optimistic_empty.contains_key(&key) {
                continue;
            }
            let Some(mut memory) = self.cfg.general.shared_drafts.get(&key).cloned() else {
                continue;
            };
            let mut attachments = staged_attachments(&files);
            for file in &mut attachments {
                if let Some(saved) = memory
                    .attachments()
                    .iter()
                    .find(|old| old.path == file.path)
                {
                    file.mime = saved.mime.clone();
                    file.size = saved.size;
                }
            }
            if memory.text() != text || memory.attachments() != attachments {
                memory.edit_content(text, attachments);
                self.edit(ConfigEdit::SharedDraft {
                    key: key.clone(),
                    memory,
                });
                if let Some(job) = self.draft_sync.jobs.get_mut(&key) {
                    job.next = Instant::now() + Duration::from_millis(1500);
                }
            }
        }
        let now = Instant::now();
        let active = self.selected.as_ref().map(|id| self.session_draft_key(id));
        let mut commands = Vec::new();
        for (key, job) in &mut self.draft_sync.jobs {
            let Some(memory) = self.cfg.general.shared_drafts.get(key) else {
                continue;
            };
            let patch = memory.write();
            if job.in_flight || (patch.is_none() && active.as_ref() != Some(key)) {
                continue;
            }
            tx.wake_after(
                job.next
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(100)),
            );
            if now < job.next {
                continue;
            }
            job.in_flight = true;
            job.sent_edit_ms = memory.edited_ms;
            let write = if job.reading || job.supported != Some(true) {
                None
            } else {
                patch
            };
            commands.push(Command::SessionDraft {
                computer: job.computer.clone(),
                key: key.clone(),
                agent: job.agent.clone(),
                asid: job.asid.clone(),
                write,
            });
        }
        for command in commands {
            self.send(command);
        }
    }
    pub(crate) fn on_shared_draft(
        &mut self,
        key: String,
        written: Option<String>,
        result: Result<Option<crate::hub::DraftReply>, String>,
    ) {
        let Some(job) = self.draft_sync.jobs.get_mut(&key) else {
            return;
        };
        job.in_flight = false;
        job.next = Instant::now() + Duration::from_secs(15);
        let answer = match result {
            Ok(Some(answer)) => {
                job.supported = Some(true);
                job.offline = false;
                job.reading = false;
                answer
            }
            Ok(None) => {
                job.supported = Some(false);
                job.next += Duration::from_secs(25);
                return;
            }
            Err(_) => {
                job.offline = true;
                job.reading = true;
                return;
            }
        };
        let mut memory = self
            .cfg
            .general
            .shared_drafts
            .get(&key)
            .cloned()
            .unwrap_or_default();
        if written.is_some() && !answer.conflict {
            memory.acknowledge(answer.draft);
        } else {
            let editing = memory.edited_ms != job.sent_edit_ms;
            if editing {
                memory.receive_while_editing(answer.draft, true);
            } else {
                memory.receive(answer.draft);
            }
        }
        if memory.write().is_some() {
            job.next = Instant::now() + Duration::from_millis(1500);
        }
        self.apply_shared_draft(&key, memory);
    }
    fn apply_shared_draft(&mut self, key: &str, memory: DraftMemory) {
        if self.cfg.general.shared_drafts.get(key) == Some(&memory) {
            return;
        }
        let before = self
            .cfg
            .general
            .shared_drafts
            .get(key)
            .map(|d| d.text().to_owned())
            .unwrap_or_default();
        let next = memory.text().to_owned();
        let files = memory.attachments().to_vec();
        let previous_files = self
            .cfg
            .general
            .shared_drafts
            .get(key)
            .map(|d| d.attachments().to_vec())
            .unwrap_or_default();
        self.edit(ConfigEdit::SharedDraft {
            key: key.into(),
            memory,
        });
        if next == before && same_files(&files, &previous_files) {
            return;
        }
        self.edit(ConfigEdit::Draft {
            key: key.into(),
            text: next.clone(),
        });
        let active = self
            .selected
            .as_ref()
            .is_some_and(|id| self.session_draft_key(id) == key);
        if active && self.draft.text == before {
            let focused = self.draft.focused;
            (self.draft, self.staged) = restore_content(&next, &files, &mut self.next_token);
            self.draft.focused = focused;
        }
        let Some(job) = self.draft_sync.jobs.get(key) else {
            return;
        };
        let current_computer = self.current_computer().to_string();
        let focus = self.focus;
        for (idx, tile) in self.tiles.iter_mut().enumerate() {
            if active && idx == focus {
                continue;
            }
            if tile.asid.as_deref() == Some(&job.asid)
                && tile.computer.as_deref().unwrap_or(&current_computer) == job.computer
                && tile.slot.draft.text == before
            {
                (tile.slot.draft, tile.slot.staged) =
                    restore_content(&next, &files, &mut self.next_token);
            }
        }
    }
    pub(crate) fn restore_shared_draft(&mut self, key: &str) {
        let Some(mut memory) = self.cfg.general.shared_drafts.get(key).cloned() else {
            return;
        };
        memory.restore();
        self.apply_shared_draft(key, memory);
        if let Some(job) = self.draft_sync.jobs.get_mut(key) {
            job.next = Instant::now() + Duration::from_millis(1500);
        }
    }
}

// The Gateway normalizes MIME and size after saving. That acknowledgement
// does not replace an attachment or change the submission it belongs to.
fn same_files(left: &[DraftAttachment], right: &[DraftAttachment]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.path == b.path && a.name == b.name)
}

fn staged_attachments(files: &[crate::model::compose::StagedFile]) -> Vec<DraftAttachment> {
    files
        .iter()
        .map(|f| DraftAttachment {
            path: f.path.clone(),
            name: f.name.clone(),
            size: f.size as u64,
            mime: if f.image {
                "image/*"
            } else {
                "application/octet-stream"
            }
            .into(),
        })
        .collect()
}

pub(super) fn restore_content(
    text: &str,
    files: &[DraftAttachment],
    next_token: &mut u64,
) -> (rune::TextEdit, Vec<crate::model::compose::StagedFile>) {
    let mut draft = super::composer::fresh(text);
    let mut number = 0;
    let mut staged = Vec::new();
    for file in files {
        let image = file.mime.starts_with("image/");
        let draft_token = image.then(|| {
            number += 1;
            let token = *next_token;
            *next_token += 1;
            let label = format!("[Image #{number}]");
            if let Some(at) = draft.text.find(&label) {
                draft.set_selection(at, at + label.len());
            } else {
                draft.set_caret(draft.text.len());
                draft.insert(" ");
            }
            draft.insert_pill(format!("image:{token}"), &label);
            token
        });
        staged.push(crate::model::compose::StagedFile {
            draft_token,
            path: file.path.clone(),
            name: file.name.clone(),
            size: file.size as usize,
            image,
        });
    }
    (draft, staged)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opening_a_session_restores_attachment_pills_and_keeps_uploaded_files() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.sessions.push(
            serde_json::from_value(serde_json::json!({
                "asid": "draft-images", "agent_id": "codex", "title": "Draft images",
                "directory": "/tmp", "status": "idle", "updated_ms": 1
            }))
            .unwrap(),
        );
        let mut memory = DraftMemory::default();
        memory.edit_content(
            "[Image #1] inspect".into(),
            vec![DraftAttachment {
                path: "/uploads/photo.png".into(),
                name: "photo.png".into(),
                mime: "image/png".into(),
                size: 128,
            }],
        );
        s.cfg
            .general
            .shared_drafts
            .insert(s.session_draft_key("draft-images"), memory);
        s.open_session_current("draft-images");
        assert_eq!(s.staged.len(), 1);
        assert_eq!(s.draft.text, "[Image #1] inspect");
        let token = s.staged[0].draft_token.unwrap();
        assert!(s
            .draft
            .pills()
            .any(|(_, id)| id == format!("image:{token}")));
        s.persist_draft(super::super::Slot::Session);
        assert_eq!(
            s.cfg.general.shared_drafts[&s.session_draft_key("draft-images")]
                .attachments()
                .len(),
            1
        );

        s.remember_shared_submission("draft-images", 91, s.draft.text.clone());
        let key = s.session_draft_key("draft-images");
        let mut acknowledged = s.cfg.general.shared_drafts[&key].clone();
        let mut normalized = acknowledged.attachments().to_vec();
        normalized[0].size = 256;
        acknowledged.acknowledge(muqun_gateway::agents::drafts::SessionDraft {
            rev: 1,
            text: s.draft.text.clone(),
            attachments: normalized,
            updated_ms: 1,
        });
        s.apply_shared_draft(&key, acknowledged);
        s.finish_shared_submission(91, true);
        assert!(s.cfg.general.shared_drafts[&key].text().is_empty());
        assert!(s.staged.is_empty());
    }
}
