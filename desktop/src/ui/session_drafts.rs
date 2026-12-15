//! Cross-device composer drafts. UI state never performs network or disk I/O.
use super::{copy::tr_ref, UiState};
use crate::{
    config::ConfigEdit,
    model::{commands::Command, draft::DraftMemory},
};
use rune::{col, row, text, El, Tx};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct DraftSync {
    jobs: HashMap<String, Job>,
    submissions: HashMap<u64, (String, String)>,
    optimistic_empty: HashMap<String, u64>,
}
struct Job {
    computer: String,
    agent: String,
    asid: String,
    next: Instant,
    reading: bool,
    in_flight: bool,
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
        if memory.text() == text {
            return;
        }
        memory.edit(text.into());
        self.edit(ConfigEdit::SharedDraft {
            key: key.into(),
            memory,
        });
        if let Some(job) = self.draft_sync.jobs.get_mut(key) {
            job.next = Instant::now() + Duration::from_millis(500);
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
        self.draft_sync.submissions.insert(token, (key, text));
    }
    pub(crate) fn finish_shared_submission(&mut self, token: u64, accepted: bool) {
        let Some((key, sent)) = self.draft_sync.submissions.remove(&token) else {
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
        if memory.text().trim() != sent.trim() {
            return;
        }
        memory.edit(String::new());
        self.apply_shared_draft(&key, memory);
        if let Some(job) = self.draft_sync.jobs.get_mut(&key) {
            job.next = Instant::now();
        }
    }
    pub(crate) fn poll_shared_drafts(&mut self, tx: &mut Tx) {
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
        job.next = Instant::now() + Duration::from_secs(5);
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
            memory.receive(answer.draft);
        }
        if memory.write().is_some() {
            job.next = Instant::now() + Duration::from_millis(100);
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
        self.edit(ConfigEdit::SharedDraft {
            key: key.into(),
            memory,
        });
        if next == before {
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
            self.draft = super::composer::fresh(&next);
            self.draft.focused = focused;
        }
        let Some(job) = self.draft_sync.jobs.get(key) else {
            return;
        };
        let current_computer = self.current_computer().to_string();
        for tile in &mut self.tiles {
            if tile.asid.as_deref() == Some(&job.asid)
                && tile.computer.as_deref().unwrap_or(&current_computer) == job.computer
                && tile.slot.draft.text == before
            {
                tile.slot.draft = super::composer::fresh(&next);
            }
        }
    }
    fn choose_shared_draft(&mut self, key: &str, remote: bool) {
        let Some(mut memory) = self.cfg.general.shared_drafts.get(key).cloned() else {
            return;
        };
        let Some(other) = memory.conflict.take() else {
            return;
        };
        let local = memory.text().to_owned();
        memory.base = Some(other);
        memory.pending = None;
        if !remote {
            memory.edit(local);
        }
        self.apply_shared_draft(key, memory);
        if let Some(job) = self.draft_sync.jobs.get_mut(key) {
            job.next = Instant::now();
        }
    }
}

pub(crate) fn notice(s: &UiState, k: &Kit) -> Option<El> {
    let key = s.session_draft_key(s.selected.as_deref()?);
    let memory = s.cfg.general.shared_drafts.get(&key)?;
    let lang = s.cfg.general.language;
    if let Some(other) = &memory.conflict {
        let mine = key.clone();
        let theirs = key.clone();
        return Some(
            col()
                .w_full()
                .gap(4.0)
                .child(
                    text(tr_ref(
                        lang,
                        "Another device changed this draft. Choose which version to keep.",
                    ))
                    .font(k.ty.caption())
                    .color(k.c.warning.fg)
                    .wrap(),
                )
                .child(
                    text(other.text.chars().take(250).collect::<String>())
                        .font(k.ty.small)
                        .color(k.c.text_muted)
                        .wrap(),
                )
                .child(
                    row()
                        .gap(8.0)
                        .child(
                            Button::new(tr_ref(lang, "Keep my draft"))
                                .variant(ButtonVariant::Neutral)
                                .control_size(ControlSize::Small)
                                .on_press(move |s: &mut UiState| {
                                    s.choose_shared_draft(&mine, false)
                                })
                                .build(k),
                        )
                        .child(
                            Button::new(tr_ref(lang, "Use other draft"))
                                .variant(ButtonVariant::Neutral)
                                .control_size(ControlSize::Small)
                                .on_press(move |s: &mut UiState| {
                                    s.choose_shared_draft(&theirs, true)
                                })
                                .build(k),
                        ),
                ),
        );
    }
    let job = s.draft_sync.jobs.get(&key)?;
    if memory.text().is_empty() || (!job.offline && job.supported != Some(false)) {
        return None;
    }
    Some(
        text(tr_ref(
            lang,
            if job.supported == Some(false) {
                "Draft saved locally. Update Gateway to sync across devices."
            } else {
                "Draft saved locally. Waiting to reconnect."
            },
        ))
        .font(k.ty.caption())
        .color(k.c.text_muted),
    )
}
