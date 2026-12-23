use super::*;
use crate::model::compose::StagedFile;

fn uploaded() -> StagedFile {
    StagedFile {
        draft_token: None,
        path: "/uploads/photo.png".into(),
        name: "photo.png".into(),
        size: 16,
        image: true,
    }
}

fn state() -> UiState {
    let (tx, _) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.draft = fresh("");
    insert_image_pill(&mut s.draft, 42);
    s.pending_image_uploads.insert(42);
    s
}

#[test]
fn inline_preview_survives_cold_decode_without_an_attachment_strip() {
    let path = std::env::temp_dir().join(format!("muqun-inline-cold-{}.png", std::process::id()));
    image::RgbaImage::from_pixel(320, 160, image::Rgba([30, 120, 60, 255]))
        .save(&path)
        .unwrap();
    let mut s = state();
    s.images = Some(rune::ImageCache::new(std::sync::Arc::new(|| {})));
    s.pending_image_previews.insert(42, path.clone());
    let (visuals, paths) = draft_inline_images(&s, Slot::Session);
    let preview = visuals
        .get("image:42")
        .expect("cold images must retain a visual handle");
    assert_eq!(paths.get("image:42"), Some(&path));
    assert_eq!(preview.width, 96.0);
    assert_eq!(preview.ascent + preview.descent, 48.0);
    // No other view retains the image. Its first handle must survive decoding
    // so reopening the same cache entry does not restart from an empty label.
    let image = super::super::parts::images::picture_file(s.images.as_ref().unwrap(), &path);
    image.wait().unwrap();
    let (decoded, _) = draft_inline_images(&s, Slot::Session);
    assert_eq!(decoded["image:42"].width, preview.width);
    remove_image_pill(&mut s.draft, 42);
    assert!(draft_inline_images(&s, Slot::Session).0.is_empty());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn sends_an_image_only_after_its_upload_and_accepts_an_unlabelled_file_picker_image() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.selected = Some("images".into());
    s.mode = super::super::Mode::Session;
    let mut next_submit = || {
        std::iter::from_fn(|| rx.try_recv().ok()).find_map(|cmd| match cmd {
            Command::Compose(ComposeCommand::Submit {
                deliver,
                attachments,
                ..
            }) => Some((deliver, attachments)),
            _ => None,
        })
    };
    insert_image_pill(&mut s.draft, 42);
    s.pending_image_uploads.insert(42);
    submit_session(&mut s);
    assert!(next_submit().is_none());
    assert!(has_image_pill(&s.draft, 42));
    finish_staging(&mut s, 42, Ok(uploaded()));
    submit_session(&mut s);
    assert_eq!(next_submit().unwrap().1, [uploaded().path]);

    s.staged.push(uploaded());
    assert!(s.draft.text.is_empty());
    submit_session(&mut s);
    let (deliver, attachments) = next_submit().unwrap();
    assert!(matches!(deliver, Deliver::Prompt(text) if text.is_empty()));
    assert_eq!(attachments, [uploaded().path]);
    assert_eq!(s.echoes_of("images").len(), 2);
}

#[test]
fn deleting_inline_image_removes_only_its_attachment() {
    let mut s = state();
    finish_staging(&mut s, 42, Ok(uploaded()));
    let mut unrelated = uploaded();
    unrelated.path = "/uploads/other.png".into();
    s.staged.push(unrelated.clone());
    s.draft.set_selection(0, s.draft.text.len());
    s.draft.insert("");
    on_draft_change(&mut s, Slot::Session);
    assert_eq!(s.staged, vec![unrelated]);
}

#[test]
fn deleted_inline_image_does_not_reappear_after_upload() {
    let mut s = state();
    s.draft.set_selection(0, s.draft.text.len());
    s.draft.insert("");
    finish_staging(&mut s, 42, Ok(uploaded()));
    assert!(s.staged.is_empty());
    assert!(s.pending_image_uploads.is_empty());
}

#[test]
fn removing_image_pill_preserves_text_and_other_images() {
    let mut draft = fresh("before ");
    draft.set_caret(draft.text.len());
    insert_image_pill(&mut draft, 42);
    draft.insert("after ");
    insert_image_pill(&mut draft, 43);
    remove_image_pill(&mut draft, 42);
    assert!(!has_image_pill(&draft, 42));
    assert!(has_image_pill(&draft, 43));
    assert!(draft.text.contains("before "));
    assert!(draft.text.contains("after "));
}

#[test]
fn image_upload_finishes_in_its_original_split_pane() {
    let (tx, _) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    crate::ui::test_state::split(&mut s);
    let original = s.focus;
    insert_image_pill(&mut s.draft, 42);
    s.pending_image_uploads.insert(42);
    s.focus_tile(if original == 0 { 1 } else { 0 });
    finish_staging(&mut s, 42, Ok(uploaded()));
    assert!(!s.staged.iter().any(|file| file.draft_token == Some(42)));
    assert!(s.tiles[original]
        .slot
        .staged
        .iter()
        .any(|file| file.draft_token == Some(42)));
}

#[test]
fn document_upload_waits_for_its_original_home_or_session() {
    for from_home in [false, true] {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.selected = Some("original-session".into());
        s.mode = if from_home {
            super::super::Mode::Home
        } else {
            super::super::Mode::Session
        };
        let id = s.next_token;
        stage_path(&mut s, "/tmp/report.pdf".into());
        s.go(if from_home {
            super::super::Mode::Session
        } else {
            super::super::Mode::Home
        });
        let file = StagedFile {
            image: false,
            name: "report.pdf".into(),
            path: "/uploads/report.pdf".into(),
            ..uploaded()
        };
        finish_staging(&mut s, id, Ok(file.clone()));
        assert!(
            s.staged.is_empty() && s.start_staged.is_empty(),
            "the other composer must not receive this file"
        );
        s.go(if from_home {
            super::super::Mode::Home
        } else {
            super::super::Mode::Session
        });
        if from_home {
            assert_eq!(s.start_staged, vec![file]);
            assert!(s.staged.is_empty());
        } else {
            assert_eq!(s.staged, vec![file]);
            assert!(s.start_staged.is_empty());
        }
        assert!(s.deferred_attachments.is_empty());
    }
}

#[test]
fn document_upload_never_targets_another_computer_even_with_same_session_id() {
    for home in [false, true] {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "local".into();
        s.selected = Some("same-session".into());
        s.mode = if home {
            super::super::Mode::Home
        } else {
            super::super::Mode::Session
        };
        let id = s.next_token;
        stage_path(&mut s, "/tmp/report.pdf".into());
        s.switch_computer("mini".into());
        s.selected = Some("same-session".into());
        s.mode = if home {
            super::super::Mode::Home
        } else {
            super::super::Mode::Session
        };
        let file = StagedFile {
            image: false,
            name: "report.pdf".into(),
            path: "/uploads/report.pdf".into(),
            ..uploaded()
        };
        finish_staging(&mut s, id, Ok(file.clone()));
        assert!(s.staged.is_empty() && s.start_staged.is_empty());
        s.switch_computer("local".into());
        if home {
            assert_eq!(s.start_staged, vec![file]);
            assert!(s.staged.is_empty());
        } else {
            assert_eq!(s.staged, vec![file]);
            assert!(s.start_staged.is_empty());
        }
        assert!(s.deferred_attachments.is_empty());
    }
}

#[test]
fn image_pills_renumber_after_existing_images_edits_deletions_and_reorderings() {
    let (tx, _) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.selected = Some("s1".into());
    s.mode = super::super::Mode::Session;

    // Reproduce Screenshot 4: line 1 already has `[Image #1] [Image #2]` (with 2 unpilled staged images),
    // then pasting 2 more images on line 2 must number them `[Image #3]` and `[Image #4]`!
    let mut first = uploaded();
    first.path = "/uploads/one.png".into();
    let mut second = uploaded();
    second.path = "/uploads/two.png".into();
    s.staged.push(first);
    s.staged.push(second);
    s.draft = fresh("[Image #1] [Image #2] Why is this off?\n");
    s.draft.set_caret(s.draft.text.len());

    let n3 = insert_staged_image_pill(&mut s, 101);
    s.draft.insert("Git click ");
    let n4 = insert_staged_image_pill(&mut s, 102);
    assert_eq!((n3, n4), (3, 4));
    assert!(s.draft.text.contains("[Image #3]"));
    assert!(s.draft.text.contains("[Image #4]"));

    let mut third = uploaded();
    third.path = "/uploads/three.png".into();
    let mut fourth = uploaded();
    fourth.path = "/uploads/four.png".into();
    finish_staging(&mut s, 101, Ok(third));
    finish_staging(&mut s, 102, Ok(fourth));

    // Removing `[Image #3]` immediately renumbers `[Image #4]` down to `[Image #3]`.
    remove_image_pill(&mut s.draft, 101);
    on_draft_change(&mut s, Slot::Session);
    assert!(!s.draft.text.contains("[Image #4]"));
    assert!(s.draft.text.contains("[Image #3]"));
    assert_eq!(s.staged.len(), 3);

    // Prepending a pilled image before an existing pilled image renumbers top-to-bottom
    // and keeps `s.staged` ordered identically to the document order of image pills.
    let mut s2 = UiState::new(crate::model::commands::channel().0);
    s2.mode = super::super::Mode::Session;
    s2.draft = fresh("tail");
    s2.draft.set_caret(s2.draft.text.len());
    insert_staged_image_pill(&mut s2, 201);
    let mut img_tail = uploaded();
    img_tail.path = "/uploads/tail.png".into();
    finish_staging(&mut s2, 201, Ok(img_tail));

    s2.draft.set_caret(0);
    let first_num = insert_staged_image_pill(&mut s2, 202);
    let mut img_head = uploaded();
    img_head.path = "/uploads/head.png".into();
    finish_staging(&mut s2, 202, Ok(img_head));
    assert_eq!(first_num, 1);
    assert!(s2.draft.text.starts_with("[Image #1] "));
    assert!(s2.draft.text.contains("tail[Image #2]"));
    let paths: Vec<_> = s2.staged.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["/uploads/head.png", "/uploads/tail.png"]);
}

#[test]
fn home_shepherd_new_session_attachment_never_leaks_into_existing_split_session() {
    for use_pending_tile in [false, true] {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        crate::ui::test_state::split(&mut s);
        assert_eq!(s.focus, 0);
        let existing_asid = s.tiles[0].asid.clone().expect("tile 0 session");

        if use_pending_tile {
            // Simulate opening an empty split pane and clicking "New session…" into it.
            s.tiles[1] = crate::ui::Tile::default();
            s.pending_tile = Some(1);
        }
        s.cfg.plugins_disabled.remove("mao");
        s.cfg.ui.mao.enabled = true;
        s.hub_label = "This computer".into();
        s.start_agent = "claude".into();
        s.start_cwd = rune::TextEdit::new("/tmp/repo");
        s.go(super::super::Mode::Home);

        // Stage a document on Home while tile 0 remains the previously focused session.
        let stage_id = s.next_token;
        stage_path(&mut s, "/tmp/third-verification.doc".into());
        let doc = StagedFile {
            draft_token: None,
            path: "/uploads/third-verification.doc".into(),
            name: "third-verification.doc".into(),
            size: 1024,
            image: false,
        };
        finish_staging(&mut s, stage_id, Ok(doc.clone()));
        assert_eq!(s.start_staged, vec![doc]);
        assert!(
            s.staged.is_empty(),
            "staging on Home must never touch the active session slot"
        );
        assert!(s.tiles[0].slot.staged.is_empty());

        s.start_draft = fresh("Please review the verification document");
        while rx.try_recv().is_ok() {}
        crate::ui::home::submit_start(&mut s);

        // Neither the newly focused session nor the parked tile 0 session may retain Home's file.
        assert!(s.start_staged.is_empty());
        assert!(s.staged.is_empty());
        for (idx, tile) in s.tiles.iter().enumerate() {
            assert!(
                tile.slot.staged.is_empty(),
                "tile {idx} ({:?}) leaked Home attachment: {:?}",
                tile.asid,
                tile.slot.staged
            );
        }
        assert!(
            s.echoes_of(&existing_asid).is_empty(),
            "existing session must not receive the new session's echo"
        );
        let new_asid = s.selected.clone().expect("new session focused");
        assert_ne!(new_asid, existing_asid);
        let echoes = s.echoes_of(&new_asid);
        assert_eq!(echoes.len(), 1);
        assert_eq!(
            echoes[0].files,
            vec!["/uploads/third-verification.doc".to_string()]
        );
    }
}

#[test]
fn pressing_enter_while_image_upload_is_in_flight_auto_sends_when_staged() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.sessions.push(
        serde_json::from_value(serde_json::json!({
            "asid": "sess-fast",
            "agent_id": "antigravity",
            "title": "Fast Paste",
            "directory": "/tmp/repo",
            "status": "idle",
            "updated_ms": 1_u64,
        }))
        .unwrap(),
    );
    s.selected = Some("sess-fast".into());
    s.mode = super::super::Mode::Session;

    // Paste an image (`Stage` in flight) and immediately press Enter before upload finishes.
    let token = s.next_token;
    stage_png(&mut s, vec![0x89, b'P', b'N', b'G']);
    insert_staged_image_pill(&mut s, token);
    while rx.try_recv().is_ok() {}

    submit_session(&mut s);
    assert_eq!(s.status, "Uploading…");
    assert!(
        rx.try_recv().is_err(),
        "submit must wait until the image upload completes"
    );

    finish_staging(
        &mut s,
        token,
        Ok(StagedFile {
            draft_token: None,
            path: "/uploads/fast-paste.png".into(),
            name: "pasted.png".into(),
            size: 2048,
            image: true,
        }),
    );

    let mut sent_attachments = None;
    while let Ok(cmd) = rx.try_recv() {
        if let crate::model::commands::Command::Compose(
            crate::model::compose::ComposeCommand::Submit { attachments, .. },
        ) = cmd
        {
            sent_attachments = Some(attachments);
        }
    }
    assert_eq!(
        sent_attachments,
        Some(vec!["/uploads/fast-paste.png".to_string()]),
        "deferred Enter must flush automatically as soon as staging finishes"
    );
}

#[test]
fn parse_copied_file_uris_decodes_gtk_file_manager_clipboard_entries() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("my screen 1.png");
    std::fs::write(&img, b"png").unwrap();
    let encoded = format!(
        "copy\nfile://{}\n",
        img.to_string_lossy().replace(' ', "%20")
    );
    let parsed = parse_copied_file_uris(encoded.as_bytes());
    assert_eq!(parsed, vec![img]);
}
