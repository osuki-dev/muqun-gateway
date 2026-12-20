use super::*;

#[test]
fn encodes_classic_shifted_utf8_and_extended_chords_to_xterm_bytes() {
    assert_eq!(encode_gateway_key(" ").unwrap(), b" ");
    assert_eq!(encode_gateway_key("space").unwrap(), b" ");
    assert_eq!(encode_gateway_key("ctrl+space").unwrap(), b"\x00");
    assert_eq!(encode_gateway_key("alt+space").unwrap(), b"\x1b ");
    assert_eq!(encode_gateway_key("shift+space").unwrap(), b"\x1b[32;2u");

    assert_eq!(encode_gateway_key("A").unwrap(), b"A");
    assert_eq!(encode_gateway_key("shift+a").unwrap(), b"A");
    assert_eq!(encode_gateway_key("!").unwrap(), b"!");
    assert_eq!(encode_gateway_key("_").unwrap(), b"_");
    assert_eq!(encode_gateway_key("+").unwrap(), b"+");
    assert_eq!(encode_gateway_key("~").unwrap(), b"~");
    assert_eq!(encode_gateway_key("\\").unwrap(), b"\\");
    assert_eq!(encode_gateway_key("中").unwrap(), "中".as_bytes());
    assert_eq!(
        encode_gateway_key("alt+中").unwrap(),
        [b"\x1b", "中".as_bytes()].concat()
    );

    assert_eq!(encode_gateway_key("ctrl+c").unwrap(), b"\x03");
    assert_eq!(encode_gateway_key("ctrl+C").unwrap(), b"\x03");
    assert_eq!(encode_gateway_key("ctrl+\\").unwrap(), b"\x1c");
    assert_eq!(encode_gateway_key("ctrl+_").unwrap(), b"\x1f");
    assert_eq!(encode_gateway_key("ctrl+shift+a").unwrap(), b"\x1b[97;6u");
    assert_eq!(encode_gateway_key("ctrl++").unwrap(), b"\x1b[43;5u");

    assert_eq!(encode_gateway_key("enter").unwrap(), b"\r");
    assert_eq!(encode_gateway_key("shift+enter").unwrap(), b"\x1b[13;2u");
    assert_eq!(encode_gateway_key("ctrl+enter").unwrap(), b"\x1b[13;5u");
    assert_eq!(encode_gateway_key("escape").unwrap(), b"\x1b");
    assert_eq!(encode_gateway_key("tab").unwrap(), b"\t");
    assert_eq!(encode_gateway_key("shift+tab").unwrap(), b"\x1b[Z");
    assert_eq!(encode_gateway_key("backspace").unwrap(), b"\x7f");
    assert_eq!(encode_gateway_key("ctrl+backspace").unwrap(), b"\x08");
    assert_eq!(encode_gateway_key("alt+backspace").unwrap(), b"\x1b\x7f");

    assert_eq!(encode_gateway_key("up").unwrap(), b"\x1b[A");
    assert_eq!(encode_gateway_key("ctrl+up").unwrap(), b"\x1b[1;5A");
    assert_eq!(encode_gateway_key("alt+left").unwrap(), b"\x1b[1;3D");
    assert_eq!(encode_gateway_key("pageup").unwrap(), b"\x1b[5~");
    assert_eq!(encode_gateway_key("ctrl+pageup").unwrap(), b"\x1b[5;5~");
    assert_eq!(encode_gateway_key("f1").unwrap(), b"\x1bOP");
    assert_eq!(encode_gateway_key("shift+f1").unwrap(), b"\x1b[1;2P");
    assert_eq!(encode_gateway_key("f5").unwrap(), b"\x1b[15~");
    assert_eq!(encode_gateway_key("ctrl+f5").unwrap(), b"\x1b[15;5~");

    assert!(matches!(
        encode_gateway_key("hyper+a"),
        Err(BackendError::KeyUnsupported(_))
    ));
}

#[test]
fn only_local_addresses_are_terminal_ids() {
    for ok in ["t1", "t42", "t1b"] {
        assert!(is_terminal_address(ok), "{ok}");
    }
    for bad in ["", "t", "tx", "rohan/t7", "my-shell", "t1/../x", "T1"] {
        assert!(!is_terminal_address(bad), "{bad}");
    }
}

#[cfg(herdr_core_embedded)]
mod real_core {
    use super::*;
    use crate::terminal::backend::herdr_core::test_core::TestCore;

    fn backend(core: &TestCore) -> HerdrCoreBackend {
        HerdrCoreBackend::new(Some(core.socket().to_path_buf()))
    }

    async fn new_tab(backend: &HerdrCoreBackend) -> PaneId {
        backend
            .create_tab(&CreateTab {
                workspace_id: None,
                cwd: Some(PathBuf::from("/tmp")),
                label: Some("Tab".into()),
                focus: true,
                env: None,
            })
            .await
            .unwrap()
            .active_pane_id
            .unwrap()
    }

    #[tokio::test]
    async fn real_errors_map_to_backend_errors() {
        let core = TestCore::start();
        let backend = backend(&core);
        let missing = PaneId::new("t999");
        assert!(matches!(
            backend.get_pane(&missing).await,
            Err(BackendError::InvalidTarget(_))
        ));
        assert!(matches!(
            backend.send_keys(&missing, &["enter".to_owned()]).await,
            Err(BackendError::InvalidTarget(_))
        ));
        let pane = new_tab(&backend).await;
        assert!(matches!(
            backend.send_keys(&pane, &["hyper+a".to_owned()]).await,
            Err(BackendError::KeyUnsupported(_))
        ));
        backend.close_pane(&pane).await.unwrap();
        assert!(matches!(
            backend.send_text(&pane, "x", SendTextMode::Keys).await,
            Err(BackendError::InvalidTarget(_))
        ));
        assert!(matches!(
            backend.close_pane(&pane).await,
            Err(BackendError::InvalidTarget(_))
        ));
    }

    #[tokio::test]
    async fn closed_and_exited_terminals_do_not_linger() {
        let core = TestCore::start();
        let backend = backend(&core);
        let closed = new_tab(&backend).await;
        let exited = new_tab(&backend).await;
        backend.close_pane(&closed).await.unwrap();
        backend
            .send_text(&exited, "exit\r", SendTextMode::Keys)
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let all = backend
                .call("terminal.list", json!({ "all": true }))
                .await
                .unwrap();
            if all["terminals"].as_array().unwrap().is_empty() && all["hidden_finished"] == 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "finished terminals left behind: {all}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[tokio::test]
    async fn typing_does_not_resize_a_terminal() {
        let core = TestCore::start();
        let backend = backend(&core);
        let pane = new_tab(&backend).await;
        let size = |t: HcTerminal| (t.cols, t.rows);
        let unwatched = size(backend.get_terminal(pane.as_str()).await.unwrap());
        backend
            .send_text(&pane, "echo a", SendTextMode::Keys)
            .await
            .unwrap();
        assert_eq!(
            size(backend.get_terminal(pane.as_str()).await.unwrap()),
            unwatched
        );

        // A viewer at its own size keeps it while input arrives from elsewhere.
        let mut viewer = HcAttach::connect(
            core.socket(),
            pane.as_str(),
            AttachOptions {
                cols: 90,
                rows: 30,
                ..AttachOptions::default()
            },
        )
        .await
        .unwrap();
        backend
            .send_text(&pane, "echo b", SendTextMode::Keys)
            .await
            .unwrap();
        backend
            .send_keys(&pane, &["enter".to_owned()])
            .await
            .unwrap();
        assert_eq!(
            size(backend.get_terminal(pane.as_str()).await.unwrap()),
            (90, 30)
        );
        viewer.detach().await.unwrap();
    }

    #[tokio::test]
    async fn a_key_right_after_typing_is_not_held_back() {
        let core = TestCore::start();
        let backend = backend(&core);
        let pane = new_tab(&backend).await;
        backend
            .send_text(&pane, "echo hi", SendTextMode::Keys)
            .await
            .unwrap();
        let started = std::time::Instant::now();
        backend
            .send_keys(&pane, &["enter".to_owned()])
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "send_keys waited {:?} for keyboard quiet",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn send_keys_delivers_space_punctuation_extended_chords_and_sequences_to_real_pty() {
        let core = TestCore::start();
        let backend = backend(&core);

        let meta = backend.metadata().await.unwrap();
        let vocab = backend.keyboard(&meta).await.unwrap().unwrap();
        assert!(vocab.extended, "herdr-core advertises extended keyboard");
        let pane = new_tab(&backend).await;
        assert_eq!(backend.pane_extended_keys(&pane).await.unwrap(), Some(true));

        let scratch = tempfile::tempdir().unwrap();
        let out_file = scratch.path().join("captured.hex");
        let ready_file = scratch.path().join("ready");

        let py_cmd = format!(
            "python3 -c 'import os,pathlib,sys,termios,tty; fd=sys.stdin.fileno(); old=termios.tcgetattr(fd); tty.setraw(fd); r=pathlib.Path({:?}); rt=r.with_suffix(\".tmp\"); rt.write_text(\"ok\"); os.replace(rt,r); buf=bytearray()\nwhile b\"DONE\" not in buf:\n  buf.extend(os.read(fd, 256))\ntermios.tcsetattr(fd, termios.TCSADRAIN, old); o=pathlib.Path({:?}); ot=o.with_suffix(\".tmp\"); ot.write_text(bytes(buf).hex()); os.replace(ot,o)'\r",
            ready_file.to_string_lossy(),
            out_file.to_string_lossy()
        );
        backend
            .send_text(&pane, &py_cmd, SendTextMode::Keys)
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !std::fs::read_to_string(&ready_file).is_ok_and(|s| s == "ok") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "raw reader in PTY did not start"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        let seq: Vec<String> = [
            " ",
            "space",
            "!",
            "_",
            "shift+tab",
            "ctrl+shift+a",
            "ctrl+enter",
            "shift+enter",
            "ctrl+up",
            "f1",
            "D",
            "O",
            "N",
            "E",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        backend.send_keys(&pane, &seq).await.unwrap();

        let got_hex = loop {
            if let Ok(hex) = std::fs::read_to_string(&out_file) {
                if !hex.is_empty() {
                    break hex;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "raw reader in PTY did not finish"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        };
        let expected: Vec<u8> = [
            &b" "[..],
            &b" "[..],
            &b"!"[..],
            &b"_"[..],
            &b"\x1b[Z"[..],
            &b"\x1b[97;6u"[..],
            &b"\x1b[13;5u"[..],
            &b"\x1b[13;2u"[..],
            &b"\x1b[1;5A"[..],
            &b"\x1bOP"[..],
            &b"DONE"[..],
        ]
        .concat();
        let expected_hex: String = expected.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got_hex, expected_hex);
        backend.close_pane(&pane).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs an older herdr-core executable in MUQUN_TEST_OLDER_HERDR_CORE"]
    async fn an_older_running_core_is_upgraded_and_its_terminals_survive() {
        let older = std::env::var_os("MUQUN_TEST_OLDER_HERDR_CORE")
            .expect("set MUQUN_TEST_OLDER_HERDR_CORE to an older herdr-core executable");
        let core = TestCore::start_from(Some(std::path::Path::new(&older)));
        let backend = backend(&core);
        let old_version = backend.hello().await.unwrap().version;
        assert_ne!(old_version, server::VERSION);
        let pane = new_tab(&backend).await;
        let before = backend.get_terminal(pane.as_str()).await.unwrap();

        // Blocking, as on the supervisor's worker; nothing else runs here.
        let running = core.ensure().unwrap();
        assert_eq!(running.version, server::VERSION);

        let after = backend.get_terminal(pane.as_str()).await.unwrap();
        assert!(after.is_live(), "the upgrade ended {pane:?}");
        assert_eq!(after.pid, before.pid, "the shell was replaced");
    }

    #[tokio::test]
    async fn a_server_not_run_from_the_gateways_copy_is_left_alone() {
        let elsewhere = tempfile::Builder::new()
            .prefix("mq-hcx-")
            .tempdir_in("/tmp")
            .unwrap();
        let foreign = server::materialise(elsewhere.path()).unwrap();
        let core = TestCore::start_with(Some(&foreign), true);
        let refused = core.ensure().unwrap_err().to_string();
        assert!(refused.contains("not this gateway's own copy"), "{refused}");
        assert!(backend(&core).hello().await.is_ok(), "it was left running");
    }

    /// Two sockets for one scratch herdr-core state, as on a machine whose
    /// earlier gateway ran its own server at a configured socket: herdr-core
    /// runs one core per session and state, wherever it listens.
    struct TwoSockets {
        dir: PathBuf,
        legacy: PathBuf,
        default: PathBuf,
    }

    impl TwoSockets {
        fn new() -> Self {
            let dir = PathBuf::from(format!(
                "/tmp/mq-mv-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..10]
            ));
            for sub in ["old", "new", "state", "config"] {
                std::fs::create_dir_all(dir.join(sub)).unwrap();
            }
            for sub in ["old", "new"] {
                server::private_dir(&dir.join(sub)).unwrap();
            }
            Self {
                legacy: dir.join("old/hc.sock"),
                default: dir.join("new/hc.sock"),
                dir,
            }
        }

        fn ensure(&self, socket: &Path) -> anyhow::Result<server::Running> {
            server::ensure_with(
                socket,
                &server::binary_root().unwrap(),
                &[
                    ("XDG_STATE_HOME", self.dir.join("state").as_path()),
                    ("XDG_CONFIG_HOME", self.dir.join("config").as_path()),
                ],
            )
        }

        fn state(&self) -> server::Retired {
            server::retired_state(&self.legacy, &server::binary_root().unwrap())
        }
    }

    impl Drop for TwoSockets {
        fn drop(&mut self) {
            for socket in [&self.legacy, &self.default] {
                let _ = server::stop_own_server(socket);
            }
            // A shell's login hooks can still write into the scratch state
            // just after the server stops; remove until it stays gone.
            for _ in 0..10 {
                let _ = std::fs::remove_dir_all(&self.dir);
                std::thread::sleep(Duration::from_millis(300));
                if !self.dir.exists() {
                    break;
                }
            }
        }
    }

    /// The upgrade that left terminals down: the gateway's own empty server
    /// on the old socket keeps a second core from starting on the new one.
    /// The start stops it and comes up on the new socket in the same pass.
    #[tokio::test]
    async fn an_empty_own_server_on_another_socket_is_stopped_and_replaced() {
        let sockets = TwoSockets::new();
        sockets.ensure(&sockets.legacy).unwrap();
        assert_eq!(sockets.state(), server::Retired::Empty);
        sockets.ensure(&sockets.default).unwrap();
        assert!(
            server::probe(&sockets.legacy).unwrap().is_none(),
            "the old one stopped"
        );
        assert!(server::probe(&sockets.default).unwrap().is_some());
        let backend = HerdrCoreBackend::new(Some(sockets.default.clone()));
        new_tab(&backend).await;
    }

    /// With a live terminal on the old socket the terminal stays there; once
    /// it ends, the move stops the old server and the new socket takes over.
    #[tokio::test]
    async fn a_live_terminal_keeps_the_old_socket_until_it_ends() {
        let sockets = TwoSockets::new();
        sockets.ensure(&sockets.legacy).unwrap();
        let old = HerdrCoreBackend::new(Some(sockets.legacy.clone()));
        let pane = new_tab(&old).await;
        let moved = std::sync::atomic::AtomicBool::new(false);
        let choose = || {
            server::retired_socket_choice(&sockets.legacy, sockets.default.clone(), &moved, |_| {
                sockets.state()
            })
        };
        assert_eq!(choose(), sockets.legacy);
        let refused = sockets.ensure(&sockets.default).unwrap_err().to_string();
        assert!(refused.contains("open terminals"), "{refused}");
        assert!(
            server::probe(&sockets.legacy).unwrap().is_some(),
            "nothing was stopped"
        );

        old.close_pane(&pane).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while sockets.state() != server::Retired::Empty {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the terminal did not end"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(choose(), sockets.default);
        assert!(
            server::probe(&sockets.legacy).unwrap().is_none(),
            "the old one stopped"
        );
        sockets.ensure(&sockets.default).unwrap();
        new_tab(&HerdrCoreBackend::new(Some(sockets.default.clone()))).await;
    }

    #[tokio::test]
    async fn read_pane_preserves_typed_trailing_spaces_ansi_and_never_resizes_another_viewer() {
        let core = TestCore::start();
        let backend = backend(&core);
        let pane = new_tab(&backend).await;

        let mut viewer = HcAttach::connect(
            core.socket(),
            pane.as_str(),
            AttachOptions {
                cols: 90,
                rows: 30,
                ..AttachOptions::default()
            },
        )
        .await
        .unwrap();

        // Print an explicit prompt marker without a trailing newline so trailing
        // space edits happen on a known active input line regardless of shell rc.
        backend
            .send_text(
                &pane,
                "python3 -c 'import sys,time; sys.stdout.write(\"\\033[36mMARK>\\033[0m\"); sys.stdout.flush(); time.sleep(30)'\r",
                SendTextMode::Keys,
            )
            .await
            .unwrap();

        let read_req = |format| ReadPane {
            pane_id: pane.clone(),
            source: OutputSource::RecentUnwrapped,
            format,
            lines: 80,
            start: None,
            end: None,
        };

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let out = backend
                .read_pane(&read_req(crate::terminal::backend::OutputFormat::Text))
                .await
                .unwrap();
            if out.text.ends_with("MARK>") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "prompt marker did not appear: {:?}",
                out.text
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        // Type 'j' followed by three spaces via send_text(Keys), matching the
        // mobile VirtualKeyboard space key path.
        backend
            .send_text(&pane, "j", SendTextMode::Keys)
            .await
            .unwrap();
        backend
            .send_text(&pane, " ", SendTextMode::Keys)
            .await
            .unwrap();
        backend
            .send_text(&pane, "  ", SendTextMode::Keys)
            .await
            .unwrap();

        let (ansi_out, text_out) = loop {
            let ansi = backend
                .read_pane(&read_req(crate::terminal::backend::OutputFormat::Ansi))
                .await
                .unwrap()
                .text;
            let plain = backend
                .read_pane(&read_req(crate::terminal::backend::OutputFormat::Text))
                .await
                .unwrap()
                .text;
            // Both reads must see every typed key: the ANSI read happens
            // first, so the echo may still be landing between the two.
            if plain.ends_with("MARK>j   ") && ansi.ends_with("j   ") {
                break (ansi, plain);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "typed trailing spaces were not visible in read_pane: plain={plain:?}, ansi={ansi:?}"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        };

        assert!(
            text_out.ends_with("MARK>j   "),
            "plain text preserved trailing spaces: {text_out:?}"
        );
        assert!(
            ansi_out.contains("\x1b[") && ansi_out.ends_with("j   "),
            "ANSI output preserved prompt SGR and trailing spaces: {ansi_out:?}"
        );
        let term = backend.get_terminal(pane.as_str()).await.unwrap();
        assert_eq!(
            (term.cols, term.rows),
            (90, 30),
            "observer read_pane must never resize another viewer's terminal"
        );

        viewer.detach().await.unwrap();
        backend.close_pane(&pane).await.unwrap();
    }
}

#[test]
fn snapshot_normalizer_preserves_trailing_spaces_scrollback_and_cursor_positions() {
    use crate::terminal::backend::OutputFormat;

    let raw_with_scrollback = concat!(
        "\x18\x1b[!p\x1b[?2004l\x1b[H\x1b[2J",
        "\x1b[0m\x1b[38;5;2mline-1\x1b[0m\r\n\r\n\x1b[0m\x1b[38;5;2mline-3\x1b[0m\r\n\n\n\n\n",
        "\x1b[H\x1b[2J\x1b[3g\x1b[9G\x1bH\x1b[H",
        "\x1b[0m\x1b[38;5;6mprompt>\x1b[0m j   \x1b[1;13H\x1b[0m\x1b]2;ryu@osk:/tmp\x1b\\\x1b[?9001l"
    );
    let ansi = snapshot::format_observed_paint(
        raw_with_scrollback.as_bytes(),
        OutputFormat::Ansi,
        OutputSource::RecentUnwrapped,
        Some(50),
    );
    assert_eq!(
        ansi,
        "\x1b[0m\x1b[38;5;2mline-1\x1b[0m\n\n\x1b[0m\x1b[38;5;2mline-3\x1b[0m\n\x1b[0m\x1b[38;5;6mprompt>\x1b[0m j   "
    );
    let plain = snapshot::format_observed_paint(
        raw_with_scrollback.as_bytes(),
        OutputFormat::Text,
        OutputSource::RecentUnwrapped,
        Some(50),
    );
    assert_eq!(plain, "line-1\n\nline-3\nprompt> j   ");

    // Cursor moved left inside trailing spaces and above a completion menu.
    let raw_completion = concat!(
        "\x18\x1b[H\x1b[2J\x1b[3g\x1b[H",
        "prompt> j   c\r\ncandidate-a   candidate-b\x1b[1;11H\x1b[0m\x1b[?9001l"
    );
    let completion_ansi = snapshot::format_observed_paint(
        raw_completion.as_bytes(),
        OutputFormat::Ansi,
        OutputSource::RecentUnwrapped,
        Some(50),
    );
    assert_eq!(
        completion_ansi,
        "prompt> j   c\ncandidate-a   candidate-b\x1b[1A\x1b[11G"
    );

    // Cursor moved right over unwritten blank cells pads spaces up to the cursor.
    let raw_cuf = "\x18\x1b[H\x1b[2J\x1b[Habc\x1b[1;7H\x1b[0m";
    let cuf_ansi = snapshot::format_observed_paint(
        raw_cuf.as_bytes(),
        OutputFormat::Ansi,
        OutputSource::Visible,
        None,
    );
    assert_eq!(cuf_ansi, "abc   ");

    // Alternate screen ignores main-screen scrollback and preserves hidden cursor.
    let raw_alt = concat!(
        "\x18\x1b[H\x1b[2Jold-scrollback\r\n\n\n\x1b[H\x1b[2J",
        "\x1b[H\x1b[1;1H\x1b[0m\x1b[?1049h\x1b[!p\x1b[H",
        "-- INSERT --   \x1b[1;16H\x1b[?25l\x1b[0m"
    );
    let alt_ansi = snapshot::format_observed_paint(
        raw_alt.as_bytes(),
        OutputFormat::Ansi,
        OutputSource::RecentUnwrapped,
        Some(50),
    );
    assert_eq!(alt_ansi, "-- INSERT --   \x1b[?25l");
}
