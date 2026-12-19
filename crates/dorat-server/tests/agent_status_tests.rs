use std::time::{Duration, Instant};

use dorat_core::workspace::TabAgentStatus;
use dorat_pty::ForegroundProcessInfo;
use dorat_server::agent_status::manifest::{
    ManifestInput, ManifestState, bundled_manifest, detect, region_of,
};
use dorat_server::agent_status::osc7501::{MAX_PROGRAM_STATUS_RECORDS, ProgramStatusStore};
use dorat_server::agent_status::{
    AgentApp, EvalContext, TabAgentStatusTracker, TrackerTimerHint, is_real_user_pty_input,
};
use dorat_vt::{
    ProgramStatusKind, ProgramStatusReport, ProgramStatusState, ProgressReportState,
    SemanticPromptEvent, SemanticPromptKind, SemanticPromptPromptKind,
};

fn fg_proc(name: &str, script_hint: Option<&str>, is_shell: bool) -> ForegroundProcessInfo {
    ForegroundProcessInfo {
        name: name.to_string(),
        script_hint: script_hint.map(str::to_string),
        is_shell,
        pgid: None,
    }
}

fn osc_report(id: &str, state: ProgramStatusState) -> ProgramStatusReport {
    ProgramStatusReport {
        state,
        kind: ProgramStatusKind::None,
        progress: None,
        id: id.to_string(),
        app: "codex".to_string(),
        title: String::new(),
        message: String::new(),
    }
}

fn sem_prompt(kind: SemanticPromptKind, exit_code: Option<i32>) -> SemanticPromptEvent {
    SemanticPromptEvent {
        kind,
        prompt_kind: SemanticPromptPromptKind::Primary,
        exit_code,
    }
}

fn with_ctx<R>(
    now: Instant,
    is_focused: bool,
    fg: Option<ForegroundProcessInfo>,
    screen: &str,
    f: impl FnOnce(&EvalContext<'_>) -> R,
) -> R {
    let probe = |_: &dyn Fn(&str) -> bool| fg.clone();
    let read = || Some(screen.to_string());
    let ctx = EvalContext {
        now,
        is_focused,
        probe_foreground: &probe,
        read_screen: &read,
    };
    f(&ctx)
}

#[test]
fn test_all_three_bundled_manifests_compile_with_regex_lite() {
    for app in [
        AgentApp::Codex,
        AgentApp::ClaudeCode,
        AgentApp::Antigravity,
        AgentApp::OpenCode,
        AgentApp::PiAgent,
        AgentApp::Dsh,
        AgentApp::Cursor,
        AgentApp::Copilot,
        AgentApp::Omp,
    ] {
        let manifest = bundled_manifest(app)
            .unwrap_or_else(|e| panic!("bundled manifest for {app:?} failed to compile: {e}"));
        assert!(
            !manifest.rules.is_empty(),
            "manifest for {app:?} must contain rules"
        );
    }

    // Verify antigravity.toml's `\u2801-\u28FF` braille spinner regex matches cleanly.
    let res = detect(
        AgentApp::Antigravity,
        ManifestInput {
            screen: "⠋ Planning edits\n",
            osc_title: "",
            osc_progress: "",
        },
    )
    .expect("antigravity detect");
    assert_eq!(res.state, ManifestState::Working);
    assert_eq!(res.matched_rule.as_deref(), Some("spinner_working"));
    assert!(res.visible_working);

    // Spot-check region slicing on prompt boxes and horizontal rules.
    let sample = "above line\n──────\n❯ hello\n──────\nfooter line\n";
    let input = ManifestInput {
        screen: sample,
        osc_title: "",
        osc_progress: "",
    };
    assert_eq!(
        region_of(input, "prompt_box_body").as_deref(),
        Some("❯ hello\n")
    );
    assert_eq!(
        region_of(input, "last_non_empty_above_prompt_box").as_deref(),
        Some("above line")
    );
    assert_eq!(
        region_of(input, "after_last_horizontal_rule").as_deref(),
        Some("footer line\n")
    );
}

#[test]
fn test_silence_during_work_never_flips_to_done_even_with_stale_shell_title() {
    // Review Focus #1: stale non-empty pre-agent shell title "~/repo" must NEVER trigger
    // codex.toml's `osc_title_idle` (`regex = ['\S']`) when Codex is silent mid-turn.
    let mut tracker = TabAgentStatusTracker::new();
    let t0 = Instant::now();
    let shell_fg = Some(fg_proc("zsh", None, true));
    let codex_fg = Some(fg_proc("codex", None, false));

    // Pre-agent shell sets title "~/repo".
    with_ctx(t0, false, shell_fg, "$ ", |ctx| {
        assert_eq!(
            tracker.on_title_changed("~/repo", ctx),
            TabAgentStatus::None
        );
    });

    // Codex launches and renders a working status line; pre-agent title is snapshotted.
    let t1 = t0 + Duration::from_secs(2);
    let working_screen = "• Working (5s • esc to interrupt)\n";
    with_ctx(t1, false, codex_fg.clone(), working_screen, |ctx| {
        assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::Working);
    });
    assert_eq!(tracker.detected_agent(), Some(AgentApp::Codex));
    assert_eq!(
        tracker.effective_osc_title(),
        "",
        "stale pre-agent shell title must be masked until Codex updates the title itself"
    );

    // 10 seconds of silence with an unmatched partial screen (no visible_idle) and stale title.
    let silent_unmatched_screen = "Analyzing repository layout...\n";
    for secs in [1u64, 3, 5, 10] {
        let tn = t1 + Duration::from_secs(secs);
        with_ctx(tn, false, codex_fg.clone(), silent_unmatched_screen, |ctx| {
            assert_eq!(
                tracker.on_timer_tick(ctx),
                TabAgentStatus::Working,
                "must stay Working after {secs}s of silence without visible_idle"
            );
            assert_eq!(
                tracker.note_pty_output(ctx),
                TabAgentStatus::Working,
                "unmatched screen with stale shell title must stay Working at +{secs}s"
            );
        });
    }

    // Once Codex itself updates the title to a new value, ownership is granted.
    let t_new_title = t1 + Duration::from_secs(12);
    with_ctx(
        t_new_title,
        false,
        codex_fg,
        silent_unmatched_screen,
        |ctx| {
            tracker.on_title_changed("codex - repo", ctx);
        },
    );
    assert_eq!(tracker.effective_osc_title(), "codex - repo");
}

#[test]
fn test_codex_without_osc_title_and_antigravity_converge_to_done_after_debounce() {
    let t0 = Instant::now();

    // Part A: Codex with empty osc_title converges via dorat_rules `current_codex_prompt_index`.
    let mut codex = TabAgentStatusTracker::new();
    let codex_fg = Some(fg_proc("codex", None, false));
    with_ctx(
        t0,
        false,
        codex_fg.clone(),
        "• Working (4s • esc to interrupt)\n",
        |ctx| {
            assert_eq!(codex.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );

    let codex_idle_screen = "• Done implementing changes.\n› \n";
    let t_idle1 = t0 + Duration::from_millis(200);
    with_ctx(t_idle1, false, codex_fg.clone(), codex_idle_screen, |ctx| {
        assert_eq!(
            codex.note_pty_output(ctx),
            TabAgentStatus::Working,
            "first visible_idle starts debounce window, must still be Working"
        );
    });
    assert!(matches!(
        codex.timer_hint(t_idle1),
        TrackerTimerHint::After(d) if d <= Duration::from_millis(450)
    ));

    // +100ms: still within 450ms debounce window -> stays Working.
    let t_early = t_idle1 + Duration::from_millis(100);
    with_ctx(t_early, false, codex_fg.clone(), codex_idle_screen, |ctx| {
        assert_eq!(codex.on_timer_tick(ctx), TabAgentStatus::Working);
    });

    // +450ms: 2nd confirmation -> flips to Done.
    let t_confirm = t_idle1 + Duration::from_millis(450);
    with_ctx(t_confirm, false, codex_fg, codex_idle_screen, |ctx| {
        assert_eq!(codex.on_timer_tick(ctx), TabAgentStatus::Done);
    });

    // Part B: Antigravity CLI (via node script_hint) converges via `? for shortcuts`.
    let mut agy = TabAgentStatusTracker::new();
    let agy_fg = Some(fg_proc("node", Some("agy"), false));
    let agy_working = "⠋ Applying edits\n───────────\n─── esc to cancel\n";
    with_ctx(t0, false, agy_fg.clone(), agy_working, |ctx| {
        assert_eq!(agy.note_pty_output(ctx), TabAgentStatus::Working);
    });

    let agy_idle = "All checks passed.\n? for shortcuts\n";
    let t_agy_idle = t0 + Duration::from_millis(200);
    with_ctx(t_agy_idle, false, agy_fg.clone(), agy_idle, |ctx| {
        assert_eq!(agy.note_pty_output(ctx), TabAgentStatus::Working);
    });
    with_ctx(
        t_agy_idle + Duration::from_millis(100),
        false,
        agy_fg.clone(),
        agy_idle,
        |ctx| {
            assert_eq!(agy.on_timer_tick(ctx), TabAgentStatus::Working);
        },
    );
    with_ctx(
        t_agy_idle + Duration::from_millis(450),
        false,
        agy_fg,
        agy_idle,
        |ctx| {
            assert_eq!(agy.on_timer_tick(ctx), TabAgentStatus::Done);
        },
    );

    // Part C: Claude Code with OSC 9;4 `4;0` idle (`dorat_rules` supplement).
    let mut claude = TabAgentStatusTracker::new();
    let claude_fg = Some(fg_proc("claude", None, false));
    with_ctx(
        t0,
        false,
        claude_fg.clone(),
        "✻ Thinking… (8s · ↓ 1k tokens)\n",
        |ctx| {
            assert_eq!(claude.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
    let t_prog = t0 + Duration::from_millis(200);
    with_ctx(t_prog, false, claude_fg.clone(), "Finished.\n", |ctx| {
        assert_eq!(
            claude.on_progress_report(ProgressReportState::Remove, None, ctx),
            TabAgentStatus::Working
        );
    });
    with_ctx(
        t_prog + Duration::from_millis(450),
        false,
        claude_fg,
        "Finished.\n",
        |ctx| {
            assert_eq!(claude.on_timer_tick(ctx), TabAgentStatus::Done);
        },
    );
}

#[test]
fn test_fresh_idle_agent_never_reports_done() {
    let t0 = Instant::now();
    let cases = [
        (
            fg_proc("codex", None, false),
            "OpenAI Codex (v0.135.0)\n› \n",
            AgentApp::Codex,
        ),
        (
            fg_proc("claude", None, false),
            "Claude Code\n──────────\n❯ \n──────────\n",
            AgentApp::ClaudeCode,
        ),
        (
            fg_proc("antigravity", None, false),
            "Antigravity CLI\n? for shortcuts\n",
            AgentApp::Antigravity,
        ),
    ];

    for (fg, screen, expected_app) in cases {
        let mut tracker = TabAgentStatusTracker::new();
        with_ctx(t0, false, Some(fg.clone()), screen, |ctx| {
            assert_eq!(
                tracker.note_pty_output(ctx),
                TabAgentStatus::Idle,
                "fresh {expected_app:?} must report Idle, never Done"
            );
        });
        assert_eq!(tracker.detected_agent(), Some(expected_app));
        with_ctx(
            t0 + Duration::from_secs(1),
            false,
            Some(fg),
            screen,
            |ctx| {
                assert_eq!(
                    tracker.on_timer_tick(ctx),
                    TabAgentStatus::Idle,
                    "fresh {expected_app:?} must remain Idle across ticks"
                );
            },
        );
    }
}

#[test]
fn test_historical_error_and_working_in_upper_buffer_ignored() {
    let t0 = Instant::now();
    let codex_fg = Some(fg_proc("codex", None, false));
    let upper_noise_screen = "\
Error: failed
Fatal error: stale crash
• Working (12s • esc to interrupt)
Working (12s - esc to interrupt)
line 1
line 2
line 3
line 4
line 5
line 6
• Final clean summary
› 
";

    // Case 1: Fresh launch (no prior Working) -> Idle, NEVER Error or Working.
    let mut fresh = TabAgentStatusTracker::new();
    with_ctx(t0, false, codex_fg.clone(), upper_noise_screen, |ctx| {
        assert_eq!(fresh.note_pty_output(ctx), TabAgentStatus::Idle);
    });

    // Case 2: After observing genuine Working -> converges to Done, NEVER Error or Working.
    let mut worked = TabAgentStatusTracker::new();
    with_ctx(
        t0,
        false,
        codex_fg.clone(),
        "• Working (2s • esc to interrupt)\n",
        |ctx| {
            assert_eq!(worked.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
    let t1 = t0 + Duration::from_millis(200);
    with_ctx(t1, false, codex_fg.clone(), upper_noise_screen, |ctx| {
        assert_eq!(worked.note_pty_output(ctx), TabAgentStatus::Working);
    });
    with_ctx(
        t1 + Duration::from_millis(450),
        false,
        codex_fg,
        upper_noise_screen,
        |ctx| {
            assert_eq!(worked.on_timer_tick(ctx), TabAgentStatus::Done);
        },
    );
}

#[test]
fn test_transcript_viewer_skip_state_update_preserves_state() {
    let t0 = Instant::now();

    // Claude Code transcript viewer & model picker preserve Working.
    let mut claude = TabAgentStatusTracker::new();
    let claude_fg = Some(fg_proc("claude", None, false));
    with_ctx(
        t0,
        false,
        claude_fg.clone(),
        "⏵ Thinking… (esc to interrupt · 5s)\n",
        |ctx| {
            assert_eq!(claude.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
    let claude_transcript = "Detailed output...\nShowing detailed transcript\nctrl+o to toggle\n";
    with_ctx(
        t0 + Duration::from_millis(200),
        false,
        claude_fg.clone(),
        claude_transcript,
        |ctx| {
            assert_eq!(claude.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
    let claude_model_picker = "Select model\nEnter to set as default\nEsc to cancel\n";
    with_ctx(
        t0 + Duration::from_millis(400),
        false,
        claude_fg,
        claude_model_picker,
        |ctx| {
            assert_eq!(claude.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );

    // Codex transcript viewer preserves Working.
    let mut codex = TabAgentStatusTracker::new();
    let codex_fg = Some(fg_proc("codex", None, false));
    with_ctx(
        t0,
        false,
        codex_fg.clone(),
        "• Working (6s • esc to interrupt)\n",
        |ctx| {
            assert_eq!(codex.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
    let codex_transcript =
        "› prev\n↑/↓ to scroll · pgup/pgdn to page · home/end to jump · q to quit · esc to edit prev\n";
    with_ctx(
        t0 + Duration::from_millis(200),
        false,
        codex_fg,
        codex_transcript,
        |ctx| {
            assert_eq!(codex.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
}

#[test]
fn test_osc7501_precedence_root_only_clear_and_trailing_idle_latch() {
    // Part A: ProgramStatusStore LRU cap 256 & subtree clear invariants.
    let mut store = ProgramStatusStore::new();
    store.apply(osc_report("", ProgramStatusState::Working));
    for i in 0..300usize {
        store.apply(osc_report(&format!("task/{i}"), ProgramStatusState::Idle));
    }
    assert_eq!(store.len(), MAX_PROGRAM_STATUS_RECORDS);
    assert_eq!(store.root_state(), Some(ProgramStatusState::Working));
    assert!(store.get("task/299").is_some());

    // Part B: WispTerm multi-record priority (scoped :id=... such as Codex dialogs/turns),
    // subtree clear, and empty-id clear falling back to screen detection when agent still runs.
    let t0 = Instant::now();
    let codex_fg = Some(fg_proc("codex", None, false));
    let shell_fg = Some(fg_proc("zsh", None, true));
    let idle_screen = "› \n";

    let mut tracker = TabAgentStatusTracker::new();
    with_ctx(t0, false, codex_fg.clone(), idle_screen, |ctx| {
        assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::Idle);
        // OSC 7501 Working overrides screen Idle.
        assert_eq!(
            tracker.on_program_status(osc_report("", ProgramStatusState::Working), ctx),
            TabAgentStatus::Working
        );
        assert!(tracker.is_osc_active());

        // WispTerm Store.primary(): higher-priority child record (Error > Working) surfaces cleanly.
        assert_eq!(
            tracker.on_program_status(osc_report("sub/1", ProgramStatusState::Error), ctx),
            TabAgentStatus::Error
        );
        tracker.on_program_status(osc_report("sub/1/deep", ProgramStatusState::Blocked), ctx);
        tracker.on_program_status(osc_report("sub2", ProgramStatusState::Idle), ctx);

        // Subtree clear on "sub" deletes "sub/1" and "sub/1/deep", restoring root Working.
        assert_eq!(
            tracker.on_program_status(osc_report("sub", ProgramStatusState::Clear), ctx),
            TabAgentStatus::Working
        );
        assert!(tracker.osc_store().get("sub/1").is_none());
        assert!(tracker.osc_store().get("sub/1/deep").is_none());
        assert!(tracker.osc_store().get("sub2").is_some());
        assert!(tracker.is_osc_active());

        // Empty-id Clear releases osc_active and enforces OSC 7501 anti-resurrection:
        // because Codex already proved it speaks OSC 7501 on this pane, residual screen
        // frames cannot resurrect it via screen-manifest fallback after Clear.
        let t_clear = t0 + Duration::from_millis(200);
        with_ctx(t_clear, false, codex_fg.clone(), idle_screen, |ctx_after| {
            assert_eq!(
                tracker.on_program_status(osc_report("", ProgramStatusState::Clear), ctx_after),
                TabAgentStatus::None
            );
            assert!(!tracker.is_osc_active());
            assert!(tracker.osc_store().is_empty());
            assert!(tracker.osc_store().has_reported_agent(AgentApp::Codex));
        });

        // Empty-id Clear after returning to shell remains cleanly None.
        let t_shell = t0 + Duration::from_millis(400);
        with_ctx(t_shell, false, shell_fg.clone(), "$ ", |ctx_shell| {
            assert_eq!(
                tracker.on_program_status(osc_report("", ProgramStatusState::Clear), ctx_shell),
                TabAgentStatus::None
            );
        });
    });

    // Part B2: Codex scoped `:id=...` OSC 7501 reports (without root record) + inherited app + vendor binary name.
    assert_eq!(
        dorat_server::agent_status::AgentApp::from_process_name("codex-aarch64-apple-darwin"),
        Some(dorat_server::agent_status::AgentApp::Codex)
    );
    let mut scoped = TabAgentStatusTracker::new();
    with_ctx(t0, false, None, "", |ctx| {
        let mut parent = osc_report("turn-1", ProgramStatusState::Working);
        parent.app = "codex".to_string();
        assert_eq!(
            scoped.on_program_status(parent, ctx),
            TabAgentStatus::Working
        );
        let child = osc_report("turn-1/approval", ProgramStatusState::Blocked);
        assert_eq!(scoped.on_program_status(child, ctx), TabAgentStatus::Blocked);
        assert_eq!(scoped.osc_store().primary_app(), Some("codex"));
        assert_eq!(
            scoped.on_program_status(osc_report("turn-1/approval", ProgramStatusState::Clear), ctx),
            TabAgentStatus::Working
        );
    });

    // Part C (Review Focus #2): Background `working -> done -> idle` latches Done,
    // dismisses on focus while `!is_shell` to Idle (keeping osc_active), then drops to
    // None once `is_shell == true` or `PROMPT_START` arrives.
    let mut bg = TabAgentStatusTracker::new();
    with_ctx(t0, false, codex_fg.clone(), idle_screen, |ctx| {
        assert_eq!(
            bg.on_program_status(osc_report("", ProgramStatusState::Working), ctx),
            TabAgentStatus::Working
        );
        assert_eq!(
            bg.on_program_status(osc_report("", ProgramStatusState::Done), ctx),
            TabAgentStatus::Done
        );
        // Trailing state=idle MUST NOT overwrite latched unread Done.
        assert_eq!(
            bg.on_program_status(osc_report("", ProgramStatusState::Idle), ctx),
            TabAgentStatus::Done
        );
    });

    // User switches to tab while agent is still running (`!is_shell`):
    // dismisses Done -> Idle while keeping `osc_active = true`.
    let t1 = t0 + Duration::from_millis(300);
    with_ctx(t1, true, codex_fg.clone(), idle_screen, |ctx| {
        assert_eq!(bg.on_focus_changed(true, ctx), TabAgentStatus::Idle);
        assert!(bg.is_osc_active());
    });

    // Later, agent exits back to shell (`is_shell == true`): drops cleanly to None.
    let t2 = t1 + Duration::from_secs(1);
    with_ctx(t2, true, shell_fg.clone(), "$ ", |ctx| {
        assert_eq!(bg.on_timer_tick(ctx), TabAgentStatus::None);
        assert!(!bg.is_osc_active());
    });

    // Also verify variant where OSC 7501 sends `working -> done` (NO trailing idle),
    // focused while running -> Idle (osc_active retained), then OSC 133 PromptStart -> None.
    let mut bg2 = TabAgentStatusTracker::new();
    with_ctx(t0, false, codex_fg.clone(), "", |ctx| {
        bg2.on_program_status(osc_report("", ProgramStatusState::Working), ctx);
        assert_eq!(
            bg2.on_program_status(osc_report("", ProgramStatusState::Done), ctx),
            TabAgentStatus::Done
        );
    });
    with_ctx(t1, true, codex_fg, "", |ctx| {
        assert_eq!(bg2.on_focus_changed(true, ctx), TabAgentStatus::Idle);
        assert!(bg2.is_osc_active());
    });
    with_ctx(t2, true, shell_fg, "$ ", |ctx| {
        assert_eq!(
            bg2.on_semantic_prompt(sem_prompt(SemanticPromptKind::PromptStart, None), ctx),
            TabAgentStatus::None
        );
        assert!(!bg2.is_osc_active());
    });
}

#[test]
fn test_option_a_foreground_done_ignores_focus_escape_and_clears_on_key_input() {
    // Review Focus #3: active focused tab entering Done stays Done across empty packets
    // and `?1004` focus sequences (`\x1b[I` / `\x1b[O`), clearing only on real input.
    assert!(!is_real_user_pty_input(b""));
    assert!(!is_real_user_pty_input(b"\x1b[I"));
    assert!(!is_real_user_pty_input(b"\x1b[O"));
    assert!(!is_real_user_pty_input(b"\x1b[O\x1b[I"));
    assert!(is_real_user_pty_input(b"ls\r"));
    assert!(is_real_user_pty_input(b"\x1b[Ia"));

    let t0 = Instant::now();
    let codex_fg = Some(fg_proc("codex", None, false));
    let shell_fg = Some(fg_proc("zsh", None, true));

    // Subcase 1: Agent still running -> real PtyInput clears foreground Done -> Idle.
    let mut tracker = TabAgentStatusTracker::new();
    with_ctx(t0, true, codex_fg.clone(), "", |ctx| {
        tracker.on_focus_changed(true, ctx);
        tracker.on_program_status(osc_report("", ProgramStatusState::Working), ctx);
        assert_eq!(
            tracker.on_program_status(osc_report("", ProgramStatusState::Done), ctx),
            TabAgentStatus::Done
        );
        // Non-real inputs must NOT clear foreground Done.
        assert_eq!(tracker.on_pty_input(b"", ctx), TabAgentStatus::Done);
        assert_eq!(tracker.on_pty_input(b"\x1b[I", ctx), TabAgentStatus::Done);
        assert_eq!(tracker.on_pty_input(b"\x1b[O", ctx), TabAgentStatus::Done);
        assert_eq!(
            tracker.on_pty_input(b"\x1b[O\x1b[I", ctx),
            TabAgentStatus::Done
        );
        // Redundant focused=true while already focused must NOT clear foreground Done.
        assert_eq!(tracker.on_focus_changed(true, ctx), TabAgentStatus::Done);
        // Real user key input clears foreground Done -> Idle (agent still running).
        assert_eq!(tracker.on_pty_input(b"ls\r", ctx), TabAgentStatus::Idle);
        assert!(tracker.is_osc_active());
    });

    // Subcase 2: Program already back at shell -> real PtyInput clears foreground Done -> None.
    let mut tracker_shell = TabAgentStatusTracker::new();
    with_ctx(t0, true, codex_fg, "", |ctx| {
        tracker_shell.on_focus_changed(true, ctx);
        tracker_shell.on_program_status(osc_report("", ProgramStatusState::Working), ctx);
        assert_eq!(
            tracker_shell.on_program_status(osc_report("", ProgramStatusState::Done), ctx),
            TabAgentStatus::Done
        );
    });
    with_ctx(t0 + Duration::from_millis(200), true, shell_fg, "$ ", |ctx| {
        assert_eq!(
            tracker_shell.on_pty_input(b"ls\r", ctx),
            TabAgentStatus::None
        );
        assert!(!tracker_shell.is_osc_active());
    });

    // Subcase 3: Passive OSC 133 OutputStart clears foreground Done.
    let mut tracker_out = TabAgentStatusTracker::new();
    let codex_fg2 = Some(fg_proc("codex", None, false));
    with_ctx(t0, true, codex_fg2, "", |ctx| {
        tracker_out.on_focus_changed(true, ctx);
        tracker_out.on_program_status(osc_report("", ProgramStatusState::Done), ctx);
        assert_eq!(tracker_out.status(), TabAgentStatus::Done);
        assert_eq!(
            tracker_out.on_semantic_prompt(sem_prompt(SemanticPromptKind::OutputStart, None), ctx),
            TabAgentStatus::Idle
        );
    });
}

#[test]
fn test_option_a_tab_switch_preserves_working_and_blocked() {
    let t0 = Instant::now();
    let codex_fg = Some(fg_proc("codex", None, false));

    // Working preserved across blur/focus.
    let mut working = TabAgentStatusTracker::new();
    let working_screen = "• Working (7s • esc to interrupt)\n";
    with_ctx(t0, true, codex_fg.clone(), working_screen, |ctx| {
        working.on_focus_changed(true, ctx);
        assert_eq!(working.note_pty_output(ctx), TabAgentStatus::Working);
    });
    with_ctx(
        t0 + Duration::from_millis(200),
        false,
        codex_fg.clone(),
        working_screen,
        |ctx| {
            assert_eq!(working.on_focus_changed(false, ctx), TabAgentStatus::Working);
        },
    );
    with_ctx(
        t0 + Duration::from_millis(400),
        true,
        codex_fg.clone(),
        working_screen,
        |ctx| {
            assert_eq!(working.on_focus_changed(true, ctx), TabAgentStatus::Working);
        },
    );

    // Blocked preserved across blur/focus.
    let mut blocked = TabAgentStatusTracker::new();
    let blocked_screen = "› run cmd\nAllow command?\nPress enter to confirm or esc to cancel\n";
    with_ctx(t0, true, codex_fg.clone(), blocked_screen, |ctx| {
        blocked.on_focus_changed(true, ctx);
        assert_eq!(blocked.note_pty_output(ctx), TabAgentStatus::Blocked);
    });
    with_ctx(
        t0 + Duration::from_millis(200),
        false,
        codex_fg.clone(),
        blocked_screen,
        |ctx| {
            assert_eq!(blocked.on_focus_changed(false, ctx), TabAgentStatus::Blocked);
        },
    );
    with_ctx(
        t0 + Duration::from_millis(400),
        true,
        codex_fg,
        blocked_screen,
        |ctx| {
            assert_eq!(blocked.on_focus_changed(true, ctx), TabAgentStatus::Blocked);
        },
    );
}

#[test]
fn test_exit_codes_and_passive_osc133() {
    let t0 = Instant::now();
    let shell_fg = Some(fg_proc("zsh", None, true));
    let codex_fg = Some(fg_proc("codex", None, false));

    // 1. Root PTY ExitedAbnormal -> Error even on non-agent tab, stays Error until RestartTab.
    let mut root_err = TabAgentStatusTracker::new();
    with_ctx(t0, false, shell_fg.clone(), "", |ctx| {
        assert_eq!(root_err.on_root_pty_exit(false, ctx), TabAgentStatus::Error);
        assert_eq!(root_err.timer_hint(t0), TrackerTimerHint::None);
    });
    with_ctx(t0 + Duration::from_millis(100), true, None, "", |ctx| {
        assert_eq!(root_err.on_focus_changed(true, ctx), TabAgentStatus::Error);
        assert_eq!(root_err.on_pty_input(b"x", ctx), TabAgentStatus::Error);
    });
    assert_eq!(root_err.on_restart_tab(), TabAgentStatus::None);

    // 2. Plain shell `false` -> passive OSC 133 CommandEnd(1) must stay None!
    let mut plain_shell = TabAgentStatusTracker::new();
    with_ctx(t0, true, shell_fg.clone(), "$ false\n", |ctx| {
        assert_eq!(plain_shell.note_pty_output(ctx), TabAgentStatus::None);
        assert_eq!(
            plain_shell.on_semantic_prompt(
                sem_prompt(SemanticPromptKind::CommandEnd, Some(1)),
                ctx
            ),
            TabAgentStatus::None
        );
    });

    // 3. Active Agent exits with non-zero OSC 133 CommandEnd(1) -> Error (preserved across PromptStart).
    let mut agent_err = TabAgentStatusTracker::new();
    with_ctx(t0, false, codex_fg.clone(), "• Working (3s • esc to interrupt)\n", |ctx| {
        assert_eq!(agent_err.note_pty_output(ctx), TabAgentStatus::Working);
    });
    with_ctx(t0 + Duration::from_millis(200), false, shell_fg.clone(), "", |ctx| {
        assert_eq!(
            agent_err.on_semantic_prompt(
                sem_prompt(SemanticPromptKind::CommandEnd, Some(1)),
                ctx
            ),
            TabAgentStatus::Error
        );
        // Immediately following PromptStart must preserve unread Error.
        assert_eq!(
            agent_err.on_semantic_prompt(sem_prompt(SemanticPromptKind::PromptStart, None), ctx),
            TabAgentStatus::Error
        );
    });
    // Focusing the tab dismisses the non-root-PTY Error back to None (already at shell).
    with_ctx(t0 + Duration::from_millis(400), true, shell_fg.clone(), "$ ", |ctx| {
        assert_eq!(agent_err.on_focus_changed(true, ctx), TabAgentStatus::None);
    });

    // 4. Passive OSC 133 PromptStart clears stale Working/Blocked/Idle, preserves unread Done.
    for state in [
        ProgramStatusState::Working,
        ProgramStatusState::Blocked,
        ProgramStatusState::Idle,
    ] {
        let mut t = TabAgentStatusTracker::new();
        with_ctx(t0, false, codex_fg.clone(), "", |ctx| {
            t.on_program_status(osc_report("", state), ctx);
            assert_ne!(t.status(), TabAgentStatus::None);
            assert_eq!(
                t.on_semantic_prompt(sem_prompt(SemanticPromptKind::PromptStart, None), ctx),
                TabAgentStatus::None
            );
        });
    }
    let mut unread_done = TabAgentStatusTracker::new();
    with_ctx(t0, false, codex_fg, "", |ctx| {
        unread_done.on_program_status(osc_report("", ProgramStatusState::Done), ctx);
        assert_eq!(
            unread_done.on_semantic_prompt(sem_prompt(SemanticPromptKind::PromptStart, None), ctx),
            TabAgentStatus::Done
        );
    });
    with_ctx(t0 + Duration::from_millis(100), true, shell_fg, "$ ", |ctx| {
        assert_eq!(
            unread_done.on_focus_changed(true, ctx),
            TabAgentStatus::None
        );
    });
}

#[test]
fn test_dorat_rules_active_bottom_error_end_states() {
    let t0 = Instant::now();
    let codex_fg = Some(fg_proc("codex", None, false));

    // Codex Reconnect failed at active bottom -> Error immediately (0ms debounce).
    let bottom_err = "• Reconnect failed — check the endpoint, then relaunch (12s)\n";
    let mut t_err = TabAgentStatusTracker::new();
    with_ctx(t0, false, codex_fg.clone(), bottom_err, |ctx| {
        assert_eq!(t_err.note_pty_output(ctx), TabAgentStatus::Error);
    });

    // Dismissing on focus clears Error -> Idle, and static bottom error text does NOT re-latch.
    with_ctx(
        t0 + Duration::from_millis(200),
        true,
        codex_fg.clone(),
        bottom_err,
        |ctx| {
            assert_eq!(t_err.on_focus_changed(true, ctx), TabAgentStatus::Idle);
            assert_eq!(t_err.note_pty_output(ctx), TabAgentStatus::Idle);
        },
    );

    // Same string 15 lines up above an active idle prompt -> Idle (NEVER Error).
    let mut upper = String::from("• Reconnect failed — check the endpoint, then relaunch (12s)\n");
    for i in 1..=15 {
        upper.push_str(&format!("normal output line {i}\n"));
    }
    upper.push_str("› \n");
    let mut t_old = TabAgentStatusTracker::new();
    with_ctx(t0, false, codex_fg, &upper, |ctx| {
        assert_eq!(t_old.note_pty_output(ctx), TabAgentStatus::Idle);
    });

    // Claude Code API Error at bottom -> Error.
    let mut t_claude = TabAgentStatusTracker::new();
    let claude_fg = Some(fg_proc("claude", None, false));
    with_ctx(
        t0,
        false,
        claude_fg,
        "API Error: 529 Overloaded\n──────────\n❯ \n──────────\n",
        |ctx| {
            assert_eq!(t_claude.note_pty_output(ctx), TabAgentStatus::Error);
        },
    );

    // Antigravity CLI Fatal error at bottom -> Error.
    let mut t_agy = TabAgentStatusTracker::new();
    let agy_fg = Some(fg_proc("agy", None, false));
    with_ctx(
        t0,
        false,
        agy_fg,
        "Fatal error: Authentication required\n? for shortcuts\n",
        |ctx| {
            assert_eq!(t_agy.note_pty_output(ctx), TabAgentStatus::Error);
        },
    );
}

#[test]
fn test_claude_nbsp_prompt_does_not_false_trigger_blocked() {
    // Carbon Audit #3: Claude Code Ink renders prompt `"❯\u{00a0}"` (U+00A0 NBSP).
    // Without Unicode horizontal whitespace normalization, `regex-lite`'s ASCII `\s`
    // fails `not = [{ regex = ['(?m)^\s*❯\s*$'] }]` in claude.toml:226 and falsely
    // triggers `legacy_no_prompt_blocker` (Blocked)!
    for hsp in ['\u{00A0}', '\u{2002}', '\u{202F}', '\u{3000}'] {
        let screen = format!(
            "Do you want to proceed?\nYes\nFinished previous turn.\n❯{hsp}\n"
        );
        let res = detect(
            AgentApp::ClaudeCode,
            ManifestInput {
                screen: &screen,
                osc_title: "",
                osc_progress: "",
            },
        )
        .expect("claude detect");
        assert_eq!(
            res.state,
            ManifestState::Idle,
            "prompt with Unicode horizontal space U+{:04X} must NOT trigger Blocked (matched {:?})",
            hsp as u32,
            res.matched_rule
        );

        let mut tracker = TabAgentStatusTracker::new();
        let claude_fg = Some(fg_proc("claude", None, false));
        with_ctx(Instant::now(), false, claude_fg, &screen, |ctx| {
            assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::Idle);
        });
    }
}

#[test]
fn test_local_shell_cd_codex_title_never_triggers_agent_fallback() {
    // Carbon Audit #4c: when foreground process confirms `is_shell == true`, Priority-2
    // title fallback MUST stay suppressed so `cd ~/codex` never flashes Idle (`zzz`).
    let t0 = Instant::now();
    let shell_fg = Some(fg_proc("zsh", None, true));
    let mut tracker = TabAgentStatusTracker::new();

    for tricky_title in ["~/codex", "codex", "✳ fake-claude", "antigravity"] {
        with_ctx(t0, true, shell_fg.clone(), "$ cd ~/codex\n$ ", |ctx| {
            assert_eq!(
                tracker.on_title_changed(tricky_title, ctx),
                TabAgentStatus::None,
                "local shell title {tricky_title:?} must never trigger agent fallback"
            );
            assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::None);
        });
        assert_eq!(tracker.detected_agent(), None);
        assert_eq!(
            tracker.timer_hint(t0),
            TrackerTimerHint::None,
            "plain idle shell must require zero background watchdog timers"
        );
    }

    // Contrast: over SSH (`is_shell == false`), title fallback identifies Claude Code
    // and releases cleanly after 3 consecutive non-agent identity ticks.
    let mut ssh_tracker = TabAgentStatusTracker::new();
    let ssh_fg = Some(fg_proc("ssh", None, false));
    with_ctx(t0, false, ssh_fg.clone(), "──────────\n❯ \n──────────\n", |ctx| {
        assert_eq!(
            ssh_tracker.on_title_changed("✳ remote-repo", ctx),
            TabAgentStatus::Idle
        );
    });
    assert_eq!(ssh_tracker.detected_agent(), Some(AgentApp::ClaudeCode));

    // Title reverts to plain shell prompt over SSH; stays until 3rd ~1Hz miss tick.
    with_ctx(t0 + Duration::from_secs(1), false, ssh_fg.clone(), "$ ", |ctx| {
        ssh_tracker.on_title_changed("user@host: ~", ctx);
        assert_eq!(ssh_tracker.on_timer_tick(ctx), TabAgentStatus::Idle); // miss 1
    });
    with_ctx(t0 + Duration::from_secs(2), false, ssh_fg.clone(), "$ ", |ctx| {
        assert_eq!(ssh_tracker.on_timer_tick(ctx), TabAgentStatus::Idle); // miss 2
    });
    with_ctx(t0 + Duration::from_secs(3), false, ssh_fg, "$ ", |ctx| {
        assert_eq!(ssh_tracker.on_timer_tick(ctx), TabAgentStatus::None); // miss 3 -> released
    });
    assert_eq!(ssh_tracker.detected_agent(), None);
}

#[test]
fn test_stale_osc94_remove_cleared_on_new_turn_prevents_claude_silence_false_done() {
    // Review Important #1: Turn 1 finishes with OSC 9;4;0 ("4;0"); Turn 2 starts working
    // without emitting 9;4;3 and goes silent for 5s -> stale "4;0" must NOT trigger Done.
    let t0 = Instant::now();
    let claude_fg = Some(fg_proc("claude", None, false));
    let mut tracker = TabAgentStatusTracker::new();

    // Turn 1: working -> OSC 9;4;0 -> debounced Done -> user acknowledges.
    with_ctx(
        t0,
        true,
        claude_fg.clone(),
        "✳ Thinking… (2s · esc to interrupt)\n",
        |ctx| {
            tracker.on_focus_changed(true, ctx);
            assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
    with_ctx(t0 + Duration::from_millis(200), true, claude_fg.clone(), "Done.\n", |ctx| {
        assert_eq!(
            tracker.on_progress_report(ProgressReportState::Remove, None, ctx),
            TabAgentStatus::Working
        );
    });
    with_ctx(t0 + Duration::from_millis(700), true, claude_fg.clone(), "Done.\n", |ctx| {
        assert_eq!(tracker.on_timer_tick(ctx), TabAgentStatus::Done);
        assert_eq!(tracker.on_pty_input(b"next\r", ctx), TabAgentStatus::Idle);
    });

    // Turn 2: enters Working via spinner (NO 9;4;3 sent), then goes silent with plain text for 5s.
    with_ctx(
        t0 + Duration::from_millis(1000),
        true,
        claude_fg.clone(),
        "✳ Working… (1s · esc to interrupt)\n",
        |ctx| {
            assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
    with_ctx(
        t0 + Duration::from_millis(1500),
        true,
        claude_fg.clone(),
        "Running cargo test...\n",
        |ctx| {
            assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
    with_ctx(
        t0 + Duration::from_millis(6500),
        true,
        claude_fg.clone(),
        "Running cargo test...\n",
        |ctx| {
            assert_eq!(tracker.on_timer_tick(ctx), TabAgentStatus::Working);
        },
    );

    // Repeating OSC 9;4;0 at the end of Turn 2 must still trigger completion rescan & debounce.
    with_ctx(t0 + Duration::from_millis(7000), true, claude_fg.clone(), "All done.\n", |ctx| {
        assert_eq!(
            tracker.on_progress_report(ProgressReportState::Remove, None, ctx),
            TabAgentStatus::Working
        );
    });
    with_ctx(t0 + Duration::from_millis(7500), true, claude_fg, "All done.\n", |ctx| {
        assert_eq!(tracker.on_timer_tick(ctx), TabAgentStatus::Done);
    });
}

#[test]
fn test_interleaved_pty_output_before_focus_callback_still_dismisses_unread_done() {
    // Review Important #2: if `note_pty_output` sees `ctx.is_focused == true` before
    // `on_focus_changed(true)` runs, it must NOT swallow the false->true focus edge.
    let t0 = Instant::now();
    let codex_fg = Some(fg_proc("codex", None, false));
    let mut tracker = TabAgentStatusTracker::new();

    with_ctx(t0, false, codex_fg.clone(), "", |ctx| {
        tracker.on_program_status(osc_report("", ProgramStatusState::Working), ctx);
        assert_eq!(
            tracker.on_program_status(osc_report("", ProgramStatusState::Done), ctx),
            TabAgentStatus::Done
        );
    });

    // Interleaved output arrives while `ctx.is_focused` is already true, before `on_focus_changed(true)`.
    with_ctx(t0 + Duration::from_millis(200), true, codex_fg.clone(), "redraw\n", |ctx| {
        assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::Done);
    });

    // Now `on_focus_changed(true)` runs and MUST still see `became_focused == true` -> Idle.
    with_ctx(t0 + Duration::from_millis(205), true, codex_fg, "redraw\n", |ctx| {
        assert_eq!(tracker.on_focus_changed(true, ctx), TabAgentStatus::Idle);
    });
}

#[test]
fn test_blocked_after_working_transitions_to_working_on_silence_and_done_on_visible_idle() {
    // Review Important #3: approving a mid-turn Blocked prompt must stay Working during
    // silent execution and converge to Done (not Idle) if it settles straight to visible_idle.
    let t0 = Instant::now();
    let codex_fg = Some(fg_proc("codex", None, false));

    // Subcase A: Working -> Blocked -> silent execution (!visible_idle) -> stays Working.
    let mut t_silent = TabAgentStatusTracker::new();
    with_ctx(t0, false, codex_fg.clone(), "• Working (3s • esc to interrupt)\n", |ctx| {
        assert_eq!(t_silent.note_pty_output(ctx), TabAgentStatus::Working);
    });
    with_ctx(
        t0 + Duration::from_millis(200),
        false,
        codex_fg.clone(),
        "Allow command?\nPress enter to confirm or esc to cancel\n",
        |ctx| {
            assert_eq!(t_silent.note_pty_output(ctx), TabAgentStatus::Blocked);
        },
    );
    with_ctx(
        t0 + Duration::from_millis(400),
        false,
        codex_fg.clone(),
        "Compiling dorat...\n",
        |ctx| {
            assert_eq!(t_silent.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );

    // Subcase B: Working -> Blocked -> straight to visible_idle (`› `) -> debounces to Done.
    let mut t_fast = TabAgentStatusTracker::new();
    with_ctx(t0, false, codex_fg.clone(), "• Working (3s • esc to interrupt)\n", |ctx| {
        assert_eq!(t_fast.note_pty_output(ctx), TabAgentStatus::Working);
    });
    with_ctx(
        t0 + Duration::from_millis(200),
        false,
        codex_fg.clone(),
        "Allow command?\nPress enter to confirm or esc to cancel\n",
        |ctx| {
            assert_eq!(t_fast.note_pty_output(ctx), TabAgentStatus::Blocked);
        },
    );
    with_ctx(t0 + Duration::from_millis(400), false, codex_fg.clone(), "• Done\n› \n", |ctx| {
        assert_eq!(t_fast.note_pty_output(ctx), TabAgentStatus::Blocked);
    });
    with_ctx(t0 + Duration::from_millis(900), false, codex_fg, "• Done\n› \n", |ctx| {
        assert_eq!(t_fast.on_timer_tick(ctx), TabAgentStatus::Done);
    });
}

#[test]
fn test_buttonless_mouse_motion_and_unfocused_input_do_not_dismiss_done() {
    // Review Important #4: DEC ?1003 buttonless SGR/X10 hover moves must NOT clear Done,
    // while real clicks, wheel scrolls, and focused keystrokes DO clear Done.
    assert!(!is_real_user_pty_input(b"\x1b[<35;12;34M"));
    assert!(!is_real_user_pty_input(b"\x1b[<39;12;34M")); // Shift + hover
    assert!(!is_real_user_pty_input(b"\x1b[<35;1;1M\x1b[I\x1b[M\x43\x21\x22"));
    assert!(is_real_user_pty_input(b"\x1b[<0;12;34M")); // left click
    assert!(is_real_user_pty_input(b"\x1b[<32;12;34M")); // left drag
    assert!(is_real_user_pty_input(b"\x1b[<35;12;34m")); // release
    assert!(is_real_user_pty_input(b"\x1b[<64;12;34M")); // wheel up

    let t0 = Instant::now();
    let codex_fg = Some(fg_proc("codex", None, false));
    let mut tracker = TabAgentStatusTracker::new();
    with_ctx(t0, true, codex_fg.clone(), "", |ctx| {
        tracker.on_focus_changed(true, ctx);
        tracker.on_program_status(osc_report("", ProgramStatusState::Done), ctx);
        assert_eq!(
            tracker.on_pty_input(b"\x1b[<35;10;20M", ctx),
            TabAgentStatus::Done
        );
        assert_eq!(
            tracker.on_pty_input(b"\x1b[M\x43\x21\x22", ctx),
            TabAgentStatus::Done
        );
    });
    // Unfocused real input does not dismiss background unread Done.
    with_ctx(t0 + Duration::from_millis(50), false, codex_fg.clone(), "", |ctx| {
        assert_eq!(tracker.on_pty_input(b"a", ctx), TabAgentStatus::Done);
    });
    // Focused click / keystroke dismisses Done -> Idle.
    with_ctx(t0 + Duration::from_millis(100), true, codex_fg, "", |ctx| {
        assert_eq!(
            tracker.on_pty_input(b"\x1b[<0;10;20M", ctx),
            TabAgentStatus::Idle
        );
    });
}

#[test]
fn test_ssh_osc7501_idle_clear_stops_bubbling_even_with_stale_title() {
    let t0 = Instant::now();
    let ssh_fg = Some(fg_proc("limactl", None, false));

    for (app_name, osc_title, live_screen, expected_app) in [
        (
            "codex",
            "codex",
            "OpenAI Codex\n› \n? for shortcuts   100% context left\n",
            AgentApp::Codex,
        ),
        (
            "agy",
            "Antigravity",
            "Antigravity CLI\n? for shortcuts\n",
            AgentApp::Antigravity,
        ),
    ] {
        let mut tracker = TabAgentStatusTracker::new();
        let mut work = osc_report("", ProgramStatusState::Working);
        work.app = app_name.to_string();
        let mut idle = osc_report("", ProgramStatusState::Idle);
        idle.app = app_name.to_string();
        let mut clear = osc_report("", ProgramStatusState::Clear);
        clear.app = app_name.to_string();

        with_ctx(t0, true, ssh_fg.clone(), live_screen, |ctx| {
            tracker.on_title_changed(osc_title, ctx);
            assert_eq!(tracker.on_program_status(work, ctx), TabAgentStatus::Working);
            assert_eq!(tracker.on_program_status(idle, ctx), TabAgentStatus::Idle);
        });
        assert_eq!(tracker.detected_agent(), Some(expected_app));

        // Agent exits over SSH emitting root OSC 7501 Clear; remote shell does NOT reset OSC 0
        // title or emit OSC 133. Bubbling must stop immediately.
        let t1 = t0 + Duration::from_millis(500);
        with_ctx(t1, true, ssh_fg.clone(), "ai-vm:~/Sites/apps/dorat > ", |ctx| {
            assert_eq!(
                tracker.on_program_status(clear, ctx),
                TabAgentStatus::None,
                "{app_name} root OSC 7501 Clear over SSH must stop Idle bubbling immediately"
            );
            assert_eq!(tracker.detected_agent(), None);
            assert_eq!(tracker.timer_hint(t1), TrackerTimerHint::None);
        });

        // Subsequent remote shell output must NOT ghost-retrigger Idle from stale OSC 0 title.
        let t2 = t1 + Duration::from_secs(2);
        with_ctx(
            t2,
            true,
            ssh_fg.clone(),
            "Cargo.toml\ncrates/\nai-vm:~/Sites/apps/dorat > ",
            |ctx| {
                assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::None);
                assert_eq!(tracker.detected_agent(), None);
            },
        );

        // Under OSC 7501 anti-resurrection, a replayed/stale OSC 0 title alone must NOT
        // resurrect an agent that already reported via OSC 7501; a fresh OSC 7501 report
        // cleanly re-activates it instead.
        let t3 = t2 + Duration::from_secs(2);
        with_ctx(t3, true, ssh_fg.clone(), live_screen, |ctx| {
            assert_eq!(tracker.on_title_changed(osc_title, ctx), TabAgentStatus::None);
            assert_eq!(tracker.detected_agent(), None);
            let mut relaunch = osc_report("", ProgramStatusState::Idle);
            relaunch.app = app_name.to_string();
            assert_eq!(
                tracker.on_program_status(relaunch, ctx),
                TabAgentStatus::Idle
            );
            assert_eq!(tracker.detected_agent(), Some(expected_app));
        });
    }
}

#[test]
fn test_ssh_title_detected_idle_agent_exit_without_title_reset_stops_bubbling() {
    let t0 = Instant::now();
    let ssh_fg = Some(fg_proc("ssh", None, false));

    let cases = [
        (
            "✳ Claude Code",
            "Claude Code\n──────────\n❯ \n──────────\n? for shortcuts\n",
            "──────────\n❯ \n──────────\nResume this session with:\nclaude --resume abc123\nai-vm:~/Sites/apps/dorat > ",
            AgentApp::ClaudeCode,
        ),
        (
            "codex",
            "OpenAI Codex\n› \n? for shortcuts   100% context left\n",
            "OpenAI Codex\n› \nTo continue this session, run codex resume 019c\nai-vm:~/Sites/apps/dorat > ",
            AgentApp::Codex,
        ),
        (
            "Antigravity",
            "Antigravity CLI\n? for shortcuts\nmodel: gemini | 12% 5h\n",
            "ai-vm:~/Sites/apps/dorat > ",
            AgentApp::Antigravity,
        ),
    ];

    for (title, live_screen, exited_screen, expected_app) in cases {
        let mut tracker = TabAgentStatusTracker::new();
        with_ctx(t0, true, ssh_fg.clone(), live_screen, |ctx| {
            assert_eq!(tracker.on_title_changed(title, ctx), TabAgentStatus::Idle);
        });
        assert_eq!(tracker.detected_agent(), Some(expected_app));

        // While agent remains visibly on screen (even with statusLine), stay Idle across ticks.
        for s in 1..=4u64 {
            with_ctx(t0 + Duration::from_secs(s), true, ssh_fg.clone(), live_screen, |ctx| {
                assert_eq!(
                    tracker.on_timer_tick(ctx),
                    TabAgentStatus::Idle,
                    "{expected_app:?} must remain Idle while live UI is on screen at +{s}s"
                );
            });
        }

        // Agent exits back to remote shell WITHOUT resetting OSC 0 title or emitting OSC 133.
        let t_exit = t0 + Duration::from_secs(5);
        with_ctx(t_exit, true, ssh_fg.clone(), exited_screen, |ctx| {
            assert_eq!(tracker.on_timer_tick(ctx), TabAgentStatus::Idle); // miss 1
        });
        with_ctx(t_exit + Duration::from_secs(1), true, ssh_fg.clone(), exited_screen, |ctx| {
            assert_eq!(tracker.on_timer_tick(ctx), TabAgentStatus::Idle); // miss 2
        });
        with_ctx(t_exit + Duration::from_secs(2), true, ssh_fg.clone(), exited_screen, |ctx| {
            assert_eq!(
                tracker.on_timer_tick(ctx),
                TabAgentStatus::None,
                "{expected_app:?} must stop bubbling on 3rd tick after exiting over SSH"
            );
            assert_eq!(tracker.detected_agent(), None);
            assert_eq!(tracker.timer_hint(ctx.now), TrackerTimerHint::None);
        });

        // Subsequent remote shell commands with unchanged stale OSC 0 title stay None.
        with_ctx(
            t_exit + Duration::from_secs(4),
            true,
            ssh_fg.clone(),
            "README.md\nai-vm:~/Sites/apps/dorat > ",
            |ctx| {
                assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::None);
                assert_eq!(tracker.detected_agent(), None);
            },
        );
    }
}

#[test]
fn test_ssh_osc7501_idle_exit_without_clear_stops_bubbling() {
    let t0 = Instant::now();
    let ssh_fg = Some(fg_proc("ssh", None, false));
    let live_screen = "OpenAI Codex\n› \n? for shortcuts   100% context left\n";
    let shell_screen = "ai-vm:~/Sites/apps/dorat > ";

    // Variant A: OSC 7501 state=idle without Clear on exit, with ongoing shell output.
    let mut t_idle = TabAgentStatusTracker::new();
    with_ctx(t0, true, ssh_fg.clone(), live_screen, |ctx| {
        t_idle.on_title_changed("codex", ctx);
        assert_eq!(
            t_idle.on_program_status(osc_report("", ProgramStatusState::Idle), ctx),
            TabAgentStatus::Idle
        );
    });
    for s in 1..=2u64 {
        with_ctx(t0 + Duration::from_secs(s), true, ssh_fg.clone(), shell_screen, |ctx| {
            assert_eq!(t_idle.note_pty_output(ctx), TabAgentStatus::Idle);
        });
    }
    with_ctx(t0 + Duration::from_secs(3), true, ssh_fg.clone(), shell_screen, |ctx| {
        assert_eq!(
            t_idle.note_pty_output(ctx),
            TabAgentStatus::None,
            "un-cleared OSC 7501 Idle over SSH must release after 3 ticks once UI is gone"
        );
        assert!(!t_idle.is_osc_active());
        assert_eq!(t_idle.timer_hint(ctx.now), TrackerTimerHint::None);
    });

    // Variant B: OSC 7501 Working -> Done -> dismissed (projecting Idle), then exits without Clear.
    let mut t_done = TabAgentStatusTracker::new();
    with_ctx(t0, false, ssh_fg.clone(), live_screen, |ctx| {
        t_done.on_program_status(osc_report("", ProgramStatusState::Working), ctx);
        assert_eq!(
            t_done.on_program_status(osc_report("", ProgramStatusState::Done), ctx),
            TabAgentStatus::Done
        );
    });
    with_ctx(t0 + Duration::from_millis(200), true, ssh_fg.clone(), live_screen, |ctx| {
        assert_eq!(t_done.on_focus_changed(true, ctx), TabAgentStatus::Idle);
    });
    for s in 1..=2u64 {
        with_ctx(
            t0 + Duration::from_millis(200) + Duration::from_secs(s),
            true,
            ssh_fg.clone(),
            shell_screen,
            |ctx| {
                assert_eq!(t_done.on_timer_tick(ctx), TabAgentStatus::Idle);
            },
        );
    }
    with_ctx(
        t0 + Duration::from_millis(200) + Duration::from_secs(3),
        true,
        ssh_fg,
        shell_screen,
        |ctx| {
            assert_eq!(t_done.on_timer_tick(ctx), TabAgentStatus::None);
            assert!(!t_done.is_osc_active());
        },
    );
}

#[test]
fn test_local_subshell_agent_exit_from_idle_stops_bubbling() {
    let t0 = Instant::now();
    let claude_fg = Some(fg_proc("claude", None, false));
    let subshell_fg = Some(fg_proc("bash", None, false));
    let live_screen = "Claude Code\n──────────\n❯ \n──────────\n? for shortcuts\n";
    let subshell_screen = "bash-5.2$ ";

    let mut tracker = TabAgentStatusTracker::new();
    with_ctx(t0, true, claude_fg, live_screen, |ctx| {
        assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::Idle);
    });
    assert_eq!(tracker.detected_agent(), Some(AgentApp::ClaudeCode));

    for s in 1..=2u64 {
        with_ctx(
            t0 + Duration::from_secs(s),
            true,
            subshell_fg.clone(),
            subshell_screen,
            |ctx| {
                assert_eq!(tracker.on_timer_tick(ctx), TabAgentStatus::Idle);
            },
        );
    }
    with_ctx(t0 + Duration::from_secs(3), true, subshell_fg, subshell_screen, |ctx| {
        assert_eq!(
            tracker.on_timer_tick(ctx),
            TabAgentStatus::None,
            "exiting agent into local subshell must stop bubbling animation"
        );
        assert_eq!(tracker.detected_agent(), None);
        assert_eq!(tracker.timer_hint(ctx.now), TrackerTimerHint::None);
    });
}

#[test]
fn test_pane_runtime_osc133_state_machine_and_split_reads() {
    use dorat_core::workspace::ShellState;
    use dorat_vt::{Terminal, TerminalConfig, TerminalEvent};

    let t0 = Instant::now();
    let mut tracker = TabAgentStatusTracker::new();
    let rt0 = tracker.runtime_status(t0);
    assert_eq!(rt0.shell_state, ShellState::Unknown);
    assert_eq!(rt0.last_exit_code, None);

    // Feed OSC 133 A, B, C, D split across multiple PTY reads into dorat_vt::Terminal.
    let collected = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let collected_cb = collected.clone();
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 24,
            enable_write_pty: true,
            ..TerminalConfig::default()
        },
        Some(Box::new(move |ev| {
            if let TerminalEvent::SemanticPrompt(sem) = ev {
                collected_cb.lock().unwrap().push(sem);
            }
        })),
    )
    .expect("create terminal");

    let chunks: &[&[u8]] = &[
        b"\x1b]133;",
        b"A\x07$ ",
        b"\x1b]133;B\x07",
        b"ls -la\r\n",
        b"\x1b]133;",
        b"C\x07",
        b"file1\r\n",
        b"\x1b]133;D;",
        b"42\x07",
    ];

    let mut seen_states = Vec::new();
    for (idx, chunk) in chunks.iter().enumerate() {
        let now = t0 + Duration::from_millis((idx as u64 + 1) * 20);
        term.vt_write(chunk);
        let events: Vec<_> = collected.lock().unwrap().drain(..).collect();
        with_ctx(now, true, Some(fg_proc("", None, true)), "", |ctx| {
            for sem in events {
                tracker.on_semantic_prompt(sem, ctx);
                let rt = tracker.runtime_status(now);
                seen_states.push((rt.shell_state, rt.last_exit_code));
            }
        });
    }

    assert_eq!(
        seen_states,
        vec![
            (ShellState::Prompt, None),
            (ShellState::Prompt, None),
            (ShellState::Running, None),
            (ShellState::Unknown, Some(42)),
        ]
    );
}

#[test]
fn test_pane_runtime_output_rate_high_output_and_foreground_auxiliary() {
    use dorat_core::config::DEFAULT_HIGH_OUTPUT_THRESHOLD_BYTES_PER_SEC;
    use dorat_core::workspace::ShellState;

    let t0 = Instant::now();
    let mut tracker = TabAgentStatusTracker::new();
    assert_eq!(
        tracker.runtime().high_output_threshold(),
        DEFAULT_HIGH_OUTPUT_THRESHOLD_BYTES_PER_SEC
    );

    // 1. Enter shell prompt (OSC 133 A) and set foreground process (auxiliary).
    let mut fg_with_pgid = fg_proc("cargo", None, false);
    fg_with_pgid.pgid = Some(43210);
    with_ctx(t0, true, Some(fg_with_pgid.clone()), "", |ctx| {
        tracker.on_semantic_prompt(sem_prompt(SemanticPromptKind::PromptStart, None), ctx);
        // 30 KB/s < 50 KB/s default threshold -> high_output = false
        tracker.note_pty_output_bytes(30 * 1024, ctx);
    });
    let rt1 = tracker.runtime_status(t0);
    assert_eq!(rt1.shell_state, ShellState::Prompt);
    assert_eq!(rt1.foreground_process.as_deref(), Some("cargo"));
    assert_eq!(rt1.foreground_pgid, Some(43210));
    assert_eq!(rt1.output_bytes_per_sec, 30 * 1024);
    assert!(!rt1.high_output);
    assert_eq!(
        tracker.timer_hint(t0),
        TrackerTimerHint::After(Duration::from_millis(250))
    );

    // 2. Another 25 KB within 1s pushes total to 55 KB/s >= 50 KB/s -> high_output = true,
    //    coexisting independently with shell_state = Prompt.
    let t1 = t0 + Duration::from_millis(200);
    with_ctx(t1, true, Some(fg_with_pgid), "", |ctx| {
        tracker.note_pty_output_bytes(25 * 1024, ctx);
    });
    let rt2 = tracker.runtime_status(t1);
    assert_eq!(rt2.shell_state, ShellState::Prompt);
    assert_eq!(rt2.output_bytes_per_sec, 55 * 1024);
    assert!(rt2.high_output);

    // 3. Configurable threshold: raising threshold to 64 KB/s clears high_output without losing bytes.
    tracker.set_high_output_threshold(64 * 1024);
    assert!(!tracker.runtime_status(t1).high_output);

    // 4. After 1.05s from t1, all samples expire -> output_bytes_per_sec = 0, high_output = false.
    let t2 = t1 + Duration::from_millis(1050);
    let rt3 = tracker.runtime_status(t2);
    assert_eq!(rt3.output_bytes_per_sec, 0);
    assert!(!rt3.high_output);
}

#[test]
fn runtime_tracker_treats_lima_and_ssh_entry_as_prompt_unless_remote_osc133_runs() {
    use dorat_core::workspace::ShellState;
    let mut tracker = TabAgentStatusTracker::new();
    let t0 = Instant::now();

    // Local shell starts `limactl shell`: local preexec emits OSC 133;C -> Running.
    with_ctx(t0, true, Some(fg_proc("", None, true)), "", |ctx| {
        tracker.on_semantic_prompt(sem_prompt(SemanticPromptKind::PromptStart, None), ctx);
        tracker.on_semantic_prompt(sem_prompt(SemanticPromptKind::OutputStart, None), ctx);
    });
    assert_eq!(tracker.runtime_status(t0).shell_state, ShellState::Running);

    // Foreground process transitions to `limactl` -> enters remote shell prompt (green).
    let mut lima_fg = fg_proc("limactl", None, false);
    lima_fg.pgid = Some(9001);
    let t1 = t0 + Duration::from_secs(1);
    with_ctx(t1, true, Some(lima_fg.clone()), "", |ctx| {
        tracker.note_pty_output_bytes(128, ctx);
    });
    assert_eq!(tracker.runtime_status(t1).shell_state, ShellState::Prompt);

    // If the remote shell itself emits OSC 133;C, subsequent polls for the same `limactl` pgid
    // must preserve `Running` (yellow) rather than resetting back to `Prompt`.
    let t2 = t1 + Duration::from_secs(1);
    with_ctx(t2, true, Some(lima_fg.clone()), "", |ctx| {
        tracker.on_semantic_prompt(sem_prompt(SemanticPromptKind::OutputStart, None), ctx);
        tracker.note_pty_output_bytes(64, ctx);
    });
    assert_eq!(tracker.runtime_status(t2).shell_state, ShellState::Running);

    // Returning to local shell and then entering `ssh` also transitions Running -> Prompt.
    let t3 = t2 + Duration::from_secs(1);
    with_ctx(t3, true, Some(fg_proc("", None, true)), "", |ctx| {
        tracker.on_semantic_prompt(sem_prompt(SemanticPromptKind::PromptStart, None), ctx);
        tracker.on_semantic_prompt(sem_prompt(SemanticPromptKind::OutputStart, None), ctx);
    });
    assert_eq!(tracker.runtime_status(t3).shell_state, ShellState::Running);

    let mut ssh_fg = fg_proc("ssh", None, false);
    ssh_fg.pgid = Some(9002);
    let t4 = t3 + Duration::from_secs(1);
    with_ctx(t4, true, Some(ssh_fg), "", |ctx| {
        tracker.note_pty_output_bytes(128, ctx);
    });
    assert_eq!(tracker.runtime_status(t4).shell_state, ShellState::Prompt);
}

#[test]
fn agy_idle_in_lima_shell_keeps_idle_status_with_prompt_box_or_statusline() {
    let mut tracker = TabAgentStatusTracker::new();
    let t0 = Instant::now();
    let lima_fg = Some(fg_proc("limactl", None, false));
    let agy_idle_screen = "\
────────────────────────────────────────
> Type your message or @path/to/file
────────────────────────────────────────
  5h 12%  7d 34%  gemini-3.5-pro
";

    with_ctx(t0, true, lima_fg.clone(), agy_idle_screen, |ctx| {
        tracker.on_program_status(
            ProgramStatusReport {
                app: "agy".to_string(),
                ..osc_report("", ProgramStatusState::Idle)
            },
            ctx,
        );
    });
    assert_eq!(tracker.status(), TabAgentStatus::Idle);

    for step in 1..=5 {
        let tn = t0 + Duration::from_secs(step);
        with_ctx(tn, true, lima_fg.clone(), agy_idle_screen, |ctx| {
            tracker.on_timer_tick(ctx);
        });
        assert_eq!(
            tracker.status(),
            TabAgentStatus::Idle,
            "agy Idle must not be released to None/green monitor at tick {step}"
        );
    }
}

#[test]
fn opencode_piagent_and_dsh_detection_and_lima_idle_liveness() {
    assert_eq!(AgentApp::from_process_name("opencode"), Some(AgentApp::OpenCode));
    assert_eq!(AgentApp::from_process_name("pi"), Some(AgentApp::PiAgent));
    assert_eq!(
        AgentApp::from_process_name("pi-coding-agent"),
        Some(AgentApp::PiAgent)
    );
    assert_eq!(AgentApp::from_process_name("dsh-tui"), Some(AgentApp::Dsh));

    let t0 = Instant::now();

    // 1. OpenCode: working spinner -> idle "Ask anything" / "ctrl+p" in ssh/lima.
    let mut oc = TabAgentStatusTracker::new();
    let ssh_fg = Some(fg_proc("ssh", None, false));
    with_ctx(
        t0,
        true,
        Some(fg_proc("opencode", None, false)),
        "⠋ Thinking...\nesc to interrupt",
        |ctx| {
            assert_eq!(oc.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
    let oc_idle_screen = "┃ Ask anything...\n  ctrl+p commands  tab agents";
    let t1 = t0 + Duration::from_secs(1);
    with_ctx(t1, false, ssh_fg.clone(), oc_idle_screen, |ctx| {
        oc.note_pty_output(ctx);
    });
    with_ctx(
        t1 + Duration::from_millis(500),
        false,
        ssh_fg.clone(),
        oc_idle_screen,
        |ctx| {
            assert_eq!(oc.on_timer_tick(ctx), TabAgentStatus::Done);
        },
    );
    with_ctx(t1 + Duration::from_secs(1), true, ssh_fg.clone(), oc_idle_screen, |ctx| {
        assert_eq!(oc.on_focus_changed(true, ctx), TabAgentStatus::Idle);
    });
    for tick in 1..=4 {
        with_ctx(
            t1 + Duration::from_secs(1 + tick),
            true,
            ssh_fg.clone(),
            oc_idle_screen,
            |ctx| {
                assert_eq!(oc.on_timer_tick(ctx), TabAgentStatus::Idle);
            },
        );
    }

    // 2. PiAgent: blocked confirm prompt & idle footer in lima shell.
    let mut pi = TabAgentStatusTracker::new();
    with_ctx(
        t0,
        true,
        Some(fg_proc("pi", None, false)),
        "Confirm tool execution?\nenter confirm  esc cancel",
        |ctx| {
            assert_eq!(pi.note_pty_output(ctx), TabAgentStatus::Blocked);
        },
    );
    let pi_idle_screen = "────────────────────────────────────────\n> \n────────────────────────────────────────\nclaude-sonnet  $0.12  ctrl+l model";
    with_ctx(t1, true, ssh_fg.clone(), pi_idle_screen, |ctx| {
        pi.note_pty_output(ctx);
        assert_eq!(pi.status(), TabAgentStatus::Idle);
    });

    // 3. DSH (dsh-tui): OSC 7501 + whale/ctrl+q idle liveness in lima shell.
    let mut dsh = TabAgentStatusTracker::new();
    let dsh_idle_screen = "🐋 CodeWhale\n────────────────────────────────────────\n> \n────────────────────────────────────────\nctrl+q fold  tok/s 42.1  followup";
    with_ctx(t0, true, ssh_fg.clone(), dsh_idle_screen, |ctx| {
        dsh.on_program_status(
            ProgramStatusReport {
                app: "dsh-tui".to_string(),
                ..osc_report("", ProgramStatusState::Idle)
            },
            ctx,
        );
        assert_eq!(dsh.status(), TabAgentStatus::Idle);
    });
    for tick in 1..=4 {
        with_ctx(
            t0 + Duration::from_secs(tick),
            true,
            ssh_fg.clone(),
            dsh_idle_screen,
            |ctx| {
                assert_eq!(dsh.on_timer_tick(ctx), TabAgentStatus::Idle);
            },
        );
    }
}

#[test]
fn cursor_and_copilot_detection_and_remote_liveness() {
    assert_eq!(AgentApp::from_process_name("cursor"), Some(AgentApp::Cursor));
    assert_eq!(
        AgentApp::from_process_name("cursor-agent"),
        Some(AgentApp::Cursor)
    );
    assert_eq!(
        AgentApp::from_process_name("cursor-agent.cmd"),
        Some(AgentApp::Cursor)
    );
    assert_eq!(
        AgentApp::from_process_name("copilot"),
        Some(AgentApp::Copilot)
    );
    assert_eq!(
        AgentApp::from_process_name("github-copilot"),
        Some(AgentApp::Copilot)
    );
    assert_eq!(AgentApp::from_process_name("ghcs"), Some(AgentApp::Copilot));

    let t0 = Instant::now();
    let ssh_fg = Some(fg_proc("ssh", None, false));

    // 1. Cursor CLI: spinner/ctrl+c working -> write_file approval blocked -> idle debounce -> Done -> SSH Idle liveness -> error.
    let mut cursor = TabAgentStatusTracker::new();
    let cursor_fg = Some(fg_proc("node", Some("cursor-agent"), false));
    with_ctx(
        t0,
        true,
        cursor_fg.clone(),
        "⬡ Planning changes...\nctrl+c to stop",
        |ctx| {
            assert_eq!(cursor.note_pty_output(ctx), TabAgentStatus::Working);
            assert_eq!(cursor.detected_agent(), Some(AgentApp::Cursor));
        },
    );
    let t1 = t0 + Duration::from_millis(300);
    with_ctx(
        t1,
        true,
        cursor_fg.clone(),
        "Write to this file?\nProceed (y)  Reject & propose changes  Esc or n or p",
        |ctx| {
            assert_eq!(cursor.note_pty_output(ctx), TabAgentStatus::Blocked);
        },
    );
    let t2 = t1 + Duration::from_millis(300);
    with_ctx(
        t2,
        false,
        cursor_fg.clone(),
        "⠋ Applying edits\n2 background tasks",
        |ctx| {
            assert_eq!(cursor.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
    let cursor_idle = "────────────────────────────────────────\n> Add a follow-up\n────────────────────────────────────────\n/commands  Shift+Tab mode";
    let t3 = t2 + Duration::from_millis(300);
    with_ctx(t3, false, ssh_fg.clone(), cursor_idle, |ctx| {
        assert_eq!(cursor.note_pty_output(ctx), TabAgentStatus::Working);
    });
    with_ctx(
        t3 + Duration::from_millis(500),
        false,
        ssh_fg.clone(),
        cursor_idle,
        |ctx| {
            assert_eq!(cursor.on_timer_tick(ctx), TabAgentStatus::Done);
        },
    );
    with_ctx(
        t3 + Duration::from_secs(1),
        true,
        ssh_fg.clone(),
        cursor_idle,
        |ctx| {
            assert_eq!(cursor.on_focus_changed(true, ctx), TabAgentStatus::Idle);
        },
    );
    for tick in 1..=4 {
        with_ctx(
            t3 + Duration::from_secs(1 + tick),
            true,
            ssh_fg.clone(),
            cursor_idle,
            |ctx| {
                assert_eq!(cursor.on_timer_tick(ctx), TabAgentStatus::Idle);
            },
        );
    }
    with_ctx(
        t3 + Duration::from_secs(6),
        true,
        cursor_fg,
        "API Error: rate limit exceeded\n",
        |ctx| {
            assert_eq!(cursor.note_pty_output(ctx), TabAgentStatus::Error);
        },
    );

    // Cursor title detection inside SSH/remote shell.
    let mut cursor_remote = TabAgentStatusTracker::new();
    with_ctx(t0, true, ssh_fg.clone(), cursor_idle, |ctx| {
        assert_eq!(
            cursor_remote.on_title_changed("Cursor Agent — dorat", ctx),
            TabAgentStatus::Idle
        );
        assert_eq!(cursor_remote.detected_agent(), Some(AgentApp::Cursor));
    });

    // 2. GitHub Copilot CLI: working footer -> selection blocker -> idle debounce -> Done -> SSH Idle liveness -> error.
    let mut copilot = TabAgentStatusTracker::new();
    let copilot_fg = Some(fg_proc("copilot", None, false));
    with_ctx(
        t0,
        true,
        copilot_fg.clone(),
        "◎ Running tests (ctrl+c interrupt)\nEsc to cancel",
        |ctx| {
            assert_eq!(copilot.note_pty_output(ctx), TabAgentStatus::Working);
            assert_eq!(copilot.detected_agent(), Some(AgentApp::Copilot));
        },
    );
    with_ctx(
        t1,
        true,
        copilot_fg.clone(),
        "Allow running shell command?\nEnter to select · Esc to cancel",
        |ctx| {
            assert_eq!(copilot.note_pty_output(ctx), TabAgentStatus::Blocked);
        },
    );
    with_ctx(
        t2,
        false,
        copilot_fg.clone(),
        "◉ Waiting for background agents · 1 running",
        |ctx| {
            assert_eq!(copilot.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
    let copilot_idle = "────────────────────────────────────────\n❯ Type @ to mention files\n────────────────────────────────────────\nShift+Tab cycle mode  Enter to send";
    with_ctx(t3, false, ssh_fg.clone(), copilot_idle, |ctx| {
        assert_eq!(copilot.note_pty_output(ctx), TabAgentStatus::Working);
    });
    with_ctx(
        t3 + Duration::from_millis(500),
        false,
        ssh_fg.clone(),
        copilot_idle,
        |ctx| {
            assert_eq!(copilot.on_timer_tick(ctx), TabAgentStatus::Done);
        },
    );
    with_ctx(
        t3 + Duration::from_secs(1),
        true,
        ssh_fg.clone(),
        copilot_idle,
        |ctx| {
            assert_eq!(copilot.on_focus_changed(true, ctx), TabAgentStatus::Idle);
        },
    );
    for tick in 1..=4 {
        with_ctx(
            t3 + Duration::from_secs(1 + tick),
            true,
            ssh_fg.clone(),
            copilot_idle,
            |ctx| {
                assert_eq!(copilot.on_timer_tick(ctx), TabAgentStatus::Idle);
            },
        );
    }
    with_ctx(
        t3 + Duration::from_secs(6),
        true,
        copilot_fg,
        "Authentication failed: please run copilot login\n",
        |ctx| {
            assert_eq!(copilot.note_pty_output(ctx), TabAgentStatus::Error);
        },
    );

    // Copilot title detection inside SSH/remote shell.
    let mut copilot_remote = TabAgentStatusTracker::new();
    with_ctx(t0, true, ssh_fg, copilot_idle, |ctx| {
        assert_eq!(
            copilot_remote.on_title_changed("GitHub Copilot", ctx),
            TabAgentStatus::Idle
        );
        assert_eq!(copilot_remote.detected_agent(), Some(AgentApp::Copilot));
    });
}


// ============================================================================
// Track 2 & Track 4/#23 Wave 1 Tests:
// Multiplexer preprocessing, 9 manifests, prompt summary, notifications,
// task detection, OSC 7501 anti-resurrection, foreground_is_child, active_agent_name.
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn with_pctx<R>(
    now: Instant,
    is_focused: bool,
    fg: Option<ForegroundProcessInfo>,
    screen: &str,
    alt_screen: bool,
    cols: usize,
    f: impl FnOnce(&dorat_server::agent_status::PerceptionContext<'_>) -> R,
) -> R {
    let probe = |_: &dyn Fn(&str) -> bool| fg.clone();
    let read = || Some(screen.to_string());
    let is_alt = || alt_screen;
    let get_cols = || cols;
    let ctx = dorat_server::agent_status::PerceptionContext {
        now,
        is_focused,
        probe_foreground: &probe,
        read_screen: &read,
        is_alt_screen: &is_alt,
        screen_cols: &get_cols,
    };
    f(&ctx)
}

#[test]
fn test_strip_pane_border_skips_ascii_pipe_and_strips_single_layer() {
    use dorat_server::agent_status::manifest::{PreprocessedScreen, strip_pane_border};

    // 1. ASCII '|' Markdown table must NEVER be stripped.
    let markdown = [
        "| Col A | Col B |",
        "| ----- | ----- |",
        "| 1     | 2     |",
        "| 3     | 4     |",
        "| 5     | 6     |",
        "| 7     | 8     |",
    ];
    let (out_md, changed_md) = strip_pane_border(&markdown);
    assert!(!changed_md, "ASCII '|' must never be stripped");
    assert_eq!(out_md, markdown);

    // 2. Zellij left+right '│' frame strips strictly ONE outer layer, preserving inner box.
    let zellij = [
        "╭────────────────────────╮",
        "│  ╭──────────────────╮  │",
        "│  │ Inner dialog     │  │",
        "│  │ 1. Yes           │  │",
        "│  │ 2. No            │  │",
        "│  ╰──────────────────╯  │",
        "│ ❯                      │",
        "╰────────────────────────╯",
    ];
    let (out_z, changed_z) = strip_pane_border(&zellij);
    assert!(changed_z);
    assert!(
        out_z[2].contains("│ Inner dialog     │"),
        "nested inner box must survive single-layer peel: {:?}",
        out_z[2]
    );
    assert!(
        out_z[6].trim() == "❯",
        "outer left+right borders stripped cleanly: {:?}",
        out_z[6]
    );

    // 3. herdr sidebar layout: divider at column 10 strips sidebar text and exposes right pane.
    let herdr = [
        "1 claude  │ ──────────────────",
        "2 codex   │ ❯ hello",
        "3 shell   │ ──────────────────",
        "          │ ? for shortcuts",
        "          │ ready",
        "          │ idle",
    ];
    let (out_h, changed_h) = strip_pane_border(&herdr);
    assert!(changed_h);
    assert_eq!(out_h[1].trim(), "❯ hello");

    // 4. Heavy '┃' and double '║' tmux borders work identically and mark had_multiplexer_chrome.
    let heavy_raw = "┃ line 1 ┃\n┃ line 2 ┃\n┃ line 3 ┃\n┃ line 4 ┃\n┃ ❯      ┃\n";
    let pre = PreprocessedScreen::from_raw(heavy_raw, true);
    assert!(pre.had_multiplexer_chrome);
    assert!(
        !pre.alt_screen_is_agent_owned(),
        "multiplexer chrome means alt-screen is owned by mux, not agent"
    );
    assert!(pre.text.contains("❯"));
}

#[test]
fn test_blank_tmux_status_bar_preserves_line_indices() {
    use dorat_server::agent_status::manifest::{PreprocessedScreen, blank_tmux_status_bar};

    // Bottom tmux status bar.
    let mut bottom_lines = vec![
        "line 0".to_string(),
        "line 1".to_string(),
        "[0] 0:opencode* \"✳ Claude Code\" 14:32 19-Dec-26".to_string(),
    ];
    assert!(blank_tmux_status_bar(&mut bottom_lines));
    assert_eq!(bottom_lines.len(), 3, "line count must not shrink");
    assert_eq!(bottom_lines[0], "line 0");
    assert_eq!(bottom_lines[2], "");

    // Top tmux status bar (`status-position top`).
    let mut top_lines = vec![
        "[dev] 0:zsh- 1:codex* \"host\" 09:05 19-Dec-26".to_string(),
        "actual content".to_string(),
    ];
    assert!(blank_tmux_status_bar(&mut top_lines));
    assert_eq!(top_lines.len(), 2);
    assert_eq!(top_lines[0], "");
    assert_eq!(top_lines[1], "actual content");

    // PreprocessedScreen reports had_multiplexer_chrome and !alt_screen_is_agent_owned.
    let raw = "actual content\n[0] 0:opencode* \"host\" 14:32 19-Dec-26\n";
    let pre = PreprocessedScreen::from_raw(raw, true);
    assert!(pre.had_multiplexer_chrome);
    assert!(!pre.alt_screen_is_agent_owned());
    assert!(!pre.text.contains("opencode"));
    assert_eq!(pre.text.lines().count(), 2);
}

#[test]
fn test_new_prompt_box_regions_and_is_live_anchored() {
    use dorat_server::agent_status::manifest::Region;

    // 1. Exhaustive is_live_anchored truth table.
    for live in [
        Region::AfterLastPromptMarker,
        Region::CurrentPromptBlockMarker,
        Region::AfterCurrentPromptBlockMarker,
        Region::PromptBoxBody,
        Region::LastNonEmptyAbovePromptBox,
        Region::LastBlockAbovePromptBox,
        Region::AfterLastHorizontalRule,
        Region::BottomLines(5),
        Region::BottomNonEmptyLines(10),
        Region::BottomNonEmptyLinesAbovePromptBox(10),
    ] {
        assert!(live.is_live_anchored(), "{live:?} should be live-anchored");
    }
    for non_live in [
        Region::WholeRecent,
        Region::OscTitle,
        Region::OscProgress,
        Region::BeforeCurrentPromptMarker,
        Region::AbovePromptBox,
        Region::WholeRecentWithoutCurrentPromptMarker,
        Region::TopNonEmptyLines(20),
    ] {
        assert!(
            !non_live.is_live_anchored(),
            "{non_live:?} must NOT be live-anchored"
        );
    }

    // 2. last_block_above_prompt_box preserves hanging wrapped continuations.
    let wrapped = concat!(
        "  older entry line\n",
        "  ✻ Waiting for 2 background\n",
        "    agents to finish\n",
        "────────────────────\n",
        "❯ \n",
        "────────────────────\n",
        "? for shortcuts\n",
    );
    let input = ManifestInput {
        screen: wrapped,
        osc_title: "",
        osc_progress: "",
    };
    let last_block = region_of(input, "last_block_above_prompt_box").expect("last_block");
    assert!(last_block.contains("Waiting for 2 background"));
    assert!(last_block.contains("agents to finish"));
    assert!(!last_block.contains("older entry line"));

    // 3. bottom_non_empty_lines_above_prompt_box(2) counts from prompt box upward and degrades cleanly.
    let above2 =
        region_of(input, "bottom_non_empty_lines_above_prompt_box(2)").expect("above2");
    assert!(above2.contains("Waiting for 2 background"));
    assert!(above2.contains("agents to finish"));
    assert!(!above2.contains("? for shortcuts"));

    let no_box = ManifestInput {
        screen: "row 1\nrow 2\nrow 3\n",
        osc_title: "",
        osc_progress: "",
    };
    let degraded = region_of(no_box, "bottom_non_empty_lines_above_prompt_box(2)").expect("deg");
    assert!(degraded.contains("row 2"));
    assert!(degraded.contains("row 3"));
    assert!(!degraded.contains("row 1"));
}

#[test]
fn test_all_9_bundled_manifests_compile_and_rootshell_local_rules_match() {
    for app in [
        AgentApp::Codex,
        AgentApp::ClaudeCode,
        AgentApp::Antigravity,
        AgentApp::OpenCode,
        AgentApp::PiAgent,
        AgentApp::Dsh,
        AgentApp::Cursor,
        AgentApp::Copilot,
        AgentApp::Omp,
    ] {
        let m = bundled_manifest(app).unwrap_or_else(|e| panic!("{app:?} failed: {e}"));
        assert!(!m.rules.is_empty());
    }

    // Claude *_local rules: background_agents_working_local & spinner_tokens_working_local.
    let claude_bg = "\
✻ Waiting for 3 background
  agents to finish
────────────────────
❯ 
────────────────────
? for shortcuts
";
    let res = detect(
        AgentApp::ClaudeCode,
        ManifestInput {
            screen: claude_bg,
            osc_title: "",
            osc_progress: "",
        },
    )
    .unwrap();
    assert_eq!(res.state, ManifestState::Working);
    assert_eq!(
        res.matched_rule.as_deref(),
        Some("background_agents_working_local")
    );

    // Codex *_local rules: clipped_approval_blocker_local & live_composer_idle_local.
    let codex_clipped = "Would you like to run `rm -rf build`?\nPress enter to confirm\n";
    let res = detect(
        AgentApp::Codex,
        ManifestInput {
            screen: codex_clipped,
            osc_title: "",
            osc_progress: "",
        },
    )
    .unwrap();
    assert_eq!(res.state, ManifestState::Blocked);
    assert_eq!(
        res.matched_rule.as_deref(),
        Some("clipped_approval_blocker_local")
    );

    let codex_idle = "› \ngpt-5.4 high · context 42% used\n";
    let res = detect(
        AgentApp::Codex,
        ManifestInput {
            screen: codex_idle,
            osc_title: "",
            osc_progress: "",
        },
    )
    .unwrap();
    assert_eq!(res.state, ManifestState::Idle);
    assert!(res.visible_idle);

    // Antigravity *_local rule: approval_tray_blocked_local.
    let agy_tray = "Action Required\n  y/n approve/reject\n";
    let res = detect(
        AgentApp::Antigravity,
        ManifestInput {
            screen: agy_tray,
            osc_title: "",
            osc_progress: "",
        },
    )
    .unwrap();
    assert_eq!(res.state, ManifestState::Blocked);
    assert_eq!(
        res.matched_rule.as_deref(),
        Some("approval_tray_blocked_local")
    );

    // Cursor *_local rule: question_dialog_blocked_local.
    let cursor_q = "Choose target:\nSpace select · Enter next/submit\n";
    let res = detect(
        AgentApp::Cursor,
        ManifestInput {
            screen: cursor_q,
            osc_title: "",
            osc_progress: "",
        },
    )
    .unwrap();
    assert_eq!(res.state, ManifestState::Blocked);
    assert_eq!(
        res.matched_rule.as_deref(),
        Some("question_dialog_blocked_local")
    );

    // Copilot *_local rule: number_picker_blocked_local.
    let copilot_pick = "Select action:\nConfirm with number keys\n";
    let res = detect(
        AgentApp::Copilot,
        ManifestInput {
            screen: copilot_pick,
            osc_title: "",
            osc_progress: "",
        },
    )
    .unwrap();
    assert_eq!(res.state, ManifestState::Blocked);
    assert_eq!(
        res.matched_rule.as_deref(),
        Some("number_picker_blocked_local")
    );

    // OpenCode *_local rule: progress_bar_working & composer_idle_local.
    let oc_bar = "■■■■⬝⬝\n";
    let res = detect(
        AgentApp::OpenCode,
        ManifestInput {
            screen: oc_bar,
            osc_title: "",
            osc_progress: "",
        },
    )
    .unwrap();
    assert_eq!(res.state, ManifestState::Working);

    let oc_idle = "╹▀▀▀▀▀▀▀▀▀▀▀▀\n";
    let res = detect(
        AgentApp::OpenCode,
        ManifestInput {
            screen: oc_idle,
            osc_title: "",
            osc_progress: "",
        },
    )
    .unwrap();
    assert_eq!(res.state, ManifestState::Idle);
    assert!(res.visible_idle);

    // Oh My Pi (`omp.toml`): tool_approval_blocked, spinner_working, status_bar_idle.
    let omp_block = "Allow tool: bash\n❯ Approve\n  Deny\n";
    let res = detect(
        AgentApp::Omp,
        ManifestInput {
            screen: omp_block,
            osc_title: "",
            osc_progress: "",
        },
    )
    .unwrap();
    assert_eq!(res.state, ManifestState::Blocked);
    assert_eq!(res.matched_rule.as_deref(), Some("tool_approval_blocked"));

    let omp_work = "⠋ Running tests ⟦esc⟧\n";
    let res = detect(
        AgentApp::Omp,
        ManifestInput {
            screen: omp_work,
            osc_title: "",
            osc_progress: "",
        },
    )
    .unwrap();
    assert_eq!(res.state, ManifestState::Working);

    let omp_idle = "╭─────── 12.5%/200k ───────╮\n╰─ ready ─╯\n";
    let res = detect(
        AgentApp::Omp,
        ManifestInput {
            screen: omp_idle,
            osc_title: "",
            osc_progress: "",
        },
    )
    .unwrap();
    assert_eq!(res.state, ManifestState::Idle);
    assert!(res.visible_idle);
}

#[test]
fn test_copilot_stale_cancel_hint_in_scrollback_stays_idle() {
    // Historical "Esc to cancel" > 10 non-empty lines above the bottom must NOT trigger Working.
    let mut lines = vec!["Esc to cancel".to_string()];
    for i in 1..=12 {
        lines.push(format!("completed output line {i}"));
    }
    lines.push("❯ ".to_string());
    lines.push("Shift+Tab switch mode".to_string());
    let screen = lines.join("\n");

    let res = detect(
        AgentApp::Copilot,
        ManifestInput {
            screen: &screen,
            osc_title: "",
            osc_progress: "",
        },
    )
    .unwrap();
    assert_eq!(res.state, ManifestState::Idle);
    assert!(res.visible_idle);
    assert_eq!(res.matched_rule.as_deref(), Some("composer_idle_local"));
}

#[test]
fn test_prompt_summary_question_wrap_heading_chrome_and_truncation() {
    use dorat_server::agent_status::prompt_summary::{
        PROMPT_SUMMARY_MAX_CHARS, extract_prompt_summary, extract_task_prompt_summary,
    };

    // 1. Question-first + soft-wrap joining when cols > 0; no join when cols == 0.
    let wrapped = [
        "Some earlier output.",
        "Do you want to approve network access to",
        "api.example.com on port 443?",
        "❯ 1. Yes",
        "  2. No",
        "Enter to select · Esc to cancel",
        "4m 30s · ↓ 58.2k tokens",
    ];
    let joined = extract_prompt_summary(&wrapped, 60).expect("wrapped question");
    assert_eq!(
        joined,
        "Do you want to approve network access to api.example.com on port 443?"
    );
    let unjoined = extract_prompt_summary(&wrapped, 0).expect("tail only when cols=0");
    assert_eq!(unjoined, "api.example.com on port 443?");

    // 2. Option heading fallback stops at horizontal rule.
    let heading_lines = [
        "Transcript prose above the rule",
        "──────────────────────────────────",
        "Action required (1 left)",
        "❯ 1. Approve once",
        "  2. Deny",
        "Esc to cancel",
    ];
    let heading = extract_prompt_summary(&heading_lines, 80).expect("heading");
    assert_eq!(heading, "Action required (1 left)");

    // 3. Key-hint chrome does NOT falsely drop "Do you want to approve ...?".
    let approve_q = ["Do you want to approve network access?", "❯ 1. Yes"];
    assert_eq!(
        extract_prompt_summary(&approve_q, 80).as_deref(),
        Some("Do you want to approve network access?")
    );

    // 4. Truncates > 140 chars at word boundary with '…'.
    let long_q = format!("{}?", "word ".repeat(40).trim());
    let truncated = extract_prompt_summary(&[long_q.as_str()], 0).expect("truncated");
    assert!(truncated.ends_with('…'));
    assert!(truncated.chars().count() <= PROMPT_SUMMARY_MAX_CHARS + 1);

    // 5. Task prompt summary handles non-question CLI prompts.
    assert_eq!(
        extract_task_prompt_summary("│ [sudo] password for alice: │").as_deref(),
        Some("[sudo] password for alice:")
    );
}

#[test]
fn test_notification_content_no_repetition_across_title_subtitle_body() {
    use dorat_core::i18n::Language;
    use dorat_server::agent_status::notification_content::{
        NotificationContext, compose_notification, informational_key,
    };
    use dorat_server::agent_status::notifications::AttentionCategory;

    assert_eq!(informational_key("✳ Claude Code", "Claude Code"), "");

    // Blocked prioritizes prompt_summary and skips redundant tab/osc titles containing only the name.
    let ctx_blocked = NotificationContext {
        status: TabAgentStatus::Blocked,
        category: AttentionCategory::Agent,
        name: "Claude Code",
        cwd_leaf: Some("dorat"),
        tab_display_title: Some("✳ Claude Code"),
        raw_osc_title: Some("✳ Claude Code"),
        prompt_summary: Some("Do you want to proceed?"),
        duration: None,
        exit_code: None,
    };
    let payload = compose_notification(&ctx_blocked, Language::En);
    assert_eq!(payload.title, "Claude Code needs input");
    assert_eq!(payload.subtitle.as_deref(), Some("dorat"));
    assert_eq!(payload.body, "Do you want to proceed?");

    // Done prioritizes duration_line and supports localized templates (e.g. ZhCn).
    let ctx_done = NotificationContext {
        status: TabAgentStatus::Done,
        category: AttentionCategory::Agent,
        name: "Codex",
        cwd_leaf: Some("dorat"),
        tab_display_title: Some("Codex"),
        raw_osc_title: Some("Codex"),
        prompt_summary: None,
        duration: Some(Duration::from_secs(75)),
        exit_code: Some(0),
    };
    let done_en = compose_notification(&ctx_done, Language::En);
    assert_eq!(done_en.title, "Codex finished");
    assert_eq!(done_en.subtitle.as_deref(), Some("dorat"));
    assert!(done_en.body.contains("1m 15s"), "body={}", done_en.body);

    let done_zh = compose_notification(&ctx_done, Language::ZhCn);
    assert!(done_zh.title.contains("Codex"));
    assert!(done_zh.body.contains("1m 15s"));

    // Error with non-zero exit code includes exit code in title.
    let ctx_err = NotificationContext {
        status: TabAgentStatus::Error,
        category: AttentionCategory::Task,
        name: "Cargo",
        cwd_leaf: Some("dorat"),
        tab_display_title: None,
        raw_osc_title: None,
        prompt_summary: None,
        duration: None,
        exit_code: Some(101),
    };
    let err_en = compose_notification(&ctx_err, Language::En);
    assert!(err_en.title.contains("Cargo"));
    assert!(err_en.title.contains("101"));
    assert!(!err_en.body.is_empty());
}

#[test]
fn test_notification_router_policy_fifo32_discovery_guard_and_focus_suppress() {
    use dorat_core::config::{NotificationPolicy, NotificationsConfig};
    use dorat_core::i18n::Language;
    use dorat_server::agent_status::notification_content::NotificationContext;
    use dorat_server::agent_status::notifications::{
        AttentionCategory, EVENT_DEDUP_CAPACITY, NotificationRouter, SemanticAttentionEvent,
        slot_id,
    };

    assert_eq!(slot_id("t1", AttentionCategory::Agent), "dorat-agent-t1");
    assert_eq!(slot_id("t1", AttentionCategory::Task), "dorat-task-t1");

    let mut router = NotificationRouter::new();
    let cfg_blocked = NotificationsConfig {
        agent_policy: NotificationPolicy::BlockedOnly,
        task_policy: NotificationPolicy::BlockedOnly,
        include_prompt_summary: true,
    };
    let agent_ctx = NotificationContext {
        status: TabAgentStatus::Blocked,
        category: AttentionCategory::Agent,
        name: "Claude Code",
        cwd_leaf: Some("dorat"),
        tab_display_title: None,
        raw_osc_title: None,
        prompt_summary: Some("Run cargo test?"),
        duration: None,
        exit_code: None,
    };

    // 1. Discovery Guard suppresses first-sighting (Agent, Blocked).
    let ev1 = SemanticAttentionEvent {
        id: 1,
        category: AttentionCategory::Agent,
        status: TabAgentStatus::Blocked,
    };
    assert!(
        router
            .on_transition("t1", Some(ev1), false, &cfg_blocked, &agent_ctx, Language::En)
            .is_none(),
        "discovery guard must suppress initial (Agent, Blocked)"
    );

    // 2. Subsequent distinct Blocked events deliver with ZERO time cooldown.
    let ev2 = SemanticAttentionEvent {
        id: 2,
        category: AttentionCategory::Agent,
        status: TabAgentStatus::Blocked,
    };
    let d2 = router
        .on_transition("t1", Some(ev2), false, &cfg_blocked, &agent_ctx, Language::En)
        .expect("ev2 delivers");
    assert_eq!(d2.slot_id, "dorat-agent-t1");
    assert_eq!(d2.payload.body, "Run cargo test?");

    let ev3 = SemanticAttentionEvent {
        id: 3,
        category: AttentionCategory::Agent,
        status: TabAgentStatus::Blocked,
    };
    assert!(
        router
            .on_transition("t1", Some(ev3), false, &cfg_blocked, &agent_ctx, Language::En)
            .is_some(),
        "second immediate distinct event must NOT be hidden by a cooldown"
    );

    // 3. Replaying ev2 after ev3 is rejected by FIFO-32 dedup.
    assert!(
        router
            .on_transition("t1", Some(ev2), false, &cfg_blocked, &agent_ctx, Language::En)
            .is_none(),
        "duplicate event ID must be deduplicated"
    );

    // 4. Pushing > 32 distinct IDs evicts the oldest ID (ev2).
    for id in 4..(4 + EVENT_DEDUP_CAPACITY as u64 + 2) {
        let ev = SemanticAttentionEvent {
            id,
            category: AttentionCategory::Agent,
            status: TabAgentStatus::Blocked,
        };
        assert!(
            router
                .on_transition("t1", Some(ev), false, &cfg_blocked, &agent_ctx, Language::En)
                .is_some()
        );
    }
    assert!(
        router
            .on_transition("t1", Some(ev2), false, &cfg_blocked, &agent_ctx, Language::En)
            .is_some(),
        "ev2 evicted after > 32 newer IDs"
    );

    // 5. BlockedOnly suppresses Done; BlockedAndDone delivers Done; Off suppresses all.
    let done_ev = SemanticAttentionEvent {
        id: 200,
        category: AttentionCategory::Agent,
        status: TabAgentStatus::Done,
    };
    assert!(
        router
            .on_transition("t1", Some(done_ev), false, &cfg_blocked, &agent_ctx, Language::En)
            .is_none()
    );
    let cfg_all = NotificationsConfig {
        agent_policy: NotificationPolicy::BlockedAndDone,
        task_policy: NotificationPolicy::BlockedOnly,
        include_prompt_summary: false,
    };
    let done_ev2 = SemanticAttentionEvent {
        id: 201,
        category: AttentionCategory::Agent,
        status: TabAgentStatus::Done,
    };
    assert!(
        router
            .on_transition("t1", Some(done_ev2), false, &cfg_all, &agent_ctx, Language::En)
            .is_some()
    );

    // 6. Focus suppression swallows delivery and still marks event ID handled.
    let focused_ev = SemanticAttentionEvent {
        id: 202,
        category: AttentionCategory::Agent,
        status: TabAgentStatus::Blocked,
    };
    assert!(
        router
            .on_transition("t1", Some(focused_ev), true, &cfg_blocked, &agent_ctx, Language::En)
            .is_none()
    );
    // Unfocusing and re-presenting the same event ID still does NOT deliver.
    assert!(
        router
            .on_transition("t1", Some(focused_ev), false, &cfg_blocked, &agent_ctx, Language::En)
            .is_none()
    );

    // 7. Discovery Guard exception: FIRST (Task, Blocked) delivers immediately.
    let task_ctx = NotificationContext {
        status: TabAgentStatus::Blocked,
        category: AttentionCategory::Task,
        name: "Terminal",
        cwd_leaf: Some("dorat"),
        tab_display_title: None,
        raw_osc_title: None,
        prompt_summary: Some("[sudo] password for alice:"),
        duration: None,
        exit_code: None,
    };
    let task_ev = SemanticAttentionEvent {
        id: 300,
        category: AttentionCategory::Task,
        status: TabAgentStatus::Blocked,
    };
    let td = router
        .on_transition("t1", Some(task_ev), false, &cfg_blocked, &task_ctx, Language::En)
        .expect("first (Task, Blocked) bypasses discovery guard");
    assert_eq!(td.slot_id, "dorat-task-t1");
    assert_eq!(td.payload.body, "[sudo] password for alice:");
}

#[test]
fn test_task_manifest_compiles_and_rejects_non_live_anchored_region() {
    use dorat_server::agent_status::task_manifests::{bundled_task_manifest, parse_task_manifest};

    let manifest = bundled_task_manifest();
    assert_eq!(manifest.tasks.len(), 16, "expected 16 built-in tasks");
    for task in &manifest.tasks {
        for rule in &task.rules {
            assert!(
                rule.region.is_live_anchored(),
                "task `{}` rule `{}` must be live-anchored",
                task.id,
                rule.id
            );
        }
        if let Some(ref prog) = task.progress {
            assert!(
                prog.region.is_live_anchored(),
                "task `{}` progress must be live-anchored",
                task.id
            );
        }
    }

    // Invalid manifest with `whole_recent` MUST fail compile-time validation.
    let bad_toml = r#"
version = 1
[[tasks]]
id = "bad"
family = "builds"
display_name = "Bad"
[[tasks.rules]]
id = "bad_rule"
state = "working"
priority = 10
region = "whole_recent"
contains = ["building"]
"#;
    assert!(
        parse_task_manifest(bad_toml).is_err(),
        "non-live-anchored task rule must be rejected at parse time"
    );
}

#[test]
fn test_task_prompt_two_scan_confirm_schedules_trailing_watchdog_and_notifies_on_first_commit() {
    use dorat_core::config::{NotificationPolicy, NotificationsConfig};
    use dorat_core::i18n::Language;
    use dorat_core::workspace::TaskState;
    use dorat_server::agent_status::TASK_CONFIRM_WATCHDOG_DELAY;
    use dorat_server::agent_status::notification_content::NotificationContext;
    use dorat_server::agent_status::notifications::{AttentionCategory, NotificationRouter};

    let mut tracker = TabAgentStatusTracker::new();
    let mut router = NotificationRouter::new();
    let t0 = Instant::now();
    let sudo_fg = Some(fg_proc("sudo", None, false));
    let prompt_screen = "[sudo] password for alice:\n";

    // Scan 1: silent prompt appears -> does NOT commit yet, but schedules 300ms trailing watchdog.
    with_pctx(t0, false, sudo_fg.clone(), prompt_screen, false, 80, |ctx| {
        tracker.note_pty_output(ctx);
    });
    assert_eq!(tracker.runtime_status(t0).task_state, TaskState::None);
    assert!(tracker.task_semantic_event().is_none());
    assert_eq!(
        tracker.timer_hint(t0),
        TrackerTimerHint::After(TASK_CONFIRM_WATCHDOG_DELAY)
    );

    // Scan 2 at +300ms with identical bottom line -> commits TaskState::Blocked!
    let t1 = t0 + TASK_CONFIRM_WATCHDOG_DELAY;
    with_pctx(t1, false, sudo_fg, prompt_screen, false, 80, |ctx| {
        tracker.on_timer_tick(ctx);
    });
    let rt = tracker.runtime_status(t1);
    assert_eq!(rt.task_state, TaskState::Blocked);
    assert_eq!(rt.task_name.as_deref(), Some("Terminal"));
    assert_eq!(
        tracker.prompt_summary(),
        Some("[sudo] password for alice:")
    );

    // Discovery Guard lets first (Task, Blocked) notify immediately.
    let task_ev = tracker.task_semantic_event().expect("task blocked event");
    let cfg = NotificationsConfig {
        agent_policy: NotificationPolicy::BlockedOnly,
        task_policy: NotificationPolicy::BlockedOnly,
        include_prompt_summary: true,
    };
    let nctx = NotificationContext {
        status: TabAgentStatus::Blocked,
        category: AttentionCategory::Task,
        name: tracker.active_display_name().unwrap_or("Terminal"),
        cwd_leaf: Some("dorat"),
        tab_display_title: None,
        raw_osc_title: None,
        prompt_summary: tracker.prompt_summary(),
        duration: None,
        exit_code: None,
    };
    let decision = router
        .on_transition("tab-1", Some(task_ev), false, &cfg, &nctx, Language::En)
        .expect("first Task Blocked must deliver notification");
    assert_eq!(decision.slot_id, "dorat-task-tab-1");
    assert_eq!(decision.payload.body, "[sudo] password for alice:");

    // Scrolling log output that changes bottom line must NOT falsely commit Blocked.
    let mut scrolling = TabAgentStatusTracker::new();
    with_pctx(t0, false, None, "line 1 password:\n", false, 80, |ctx| {
        scrolling.note_pty_output(ctx);
    });
    with_pctx(
        t0 + Duration::from_millis(300),
        false,
        None,
        "line 2 password:\n",
        false,
        80,
        |ctx| {
            scrolling.note_pty_output(ctx);
        },
    );
    assert_eq!(
        scrolling.runtime_status(t0 + Duration::from_millis(300)).task_state,
        TaskState::None
    );
}

#[test]
fn test_task_prompt_overlay_preserves_held_build_name_and_10pct_progress_buckets() {
    use dorat_core::config::TaskDetectionConfig;
    use dorat_core::workspace::TaskState;
    use dorat_server::agent_status::manifest::PreprocessedScreen;
    use dorat_server::agent_status::task_manifests::bundled_task_manifest;
    use dorat_server::agent_status::task_tracker::TaskAttentionTracker;

    let manifest = bundled_task_manifest();
    let cargo = manifest.task_by_id("cargo").expect("cargo entry");

    // 10%-bucketed progress & overflow protection.
    let s1 = PreprocessedScreen::from_raw("   Building [===>     ] 12/45: dorat-core\n", false);
    assert_eq!(manifest.extract_progress(cargo, &s1).as_deref(), Some("20%"));

    let s2 = PreprocessedScreen::from_raw("   Building [=====>   ] 23/45: dorat-server\n", false);
    assert_eq!(manifest.extract_progress(cargo, &s2).as_deref(), Some("50%"));

    let overflow = PreprocessedScreen::from_raw(
        "   Building [========] 999999999999/999999999999: evil\n",
        false,
    );
    assert_eq!(manifest.extract_progress(cargo, &overflow), None);

    // Prompt overlay on active Cargo build keeps display name "Cargo".
    let mut tt = TaskAttentionTracker::new();
    let cfg = TaskDetectionConfig::default();
    let mut seq = 0u64;
    let t0 = Instant::now();

    tt.observe_screen(&s1, &cfg, false, t0, &mut seq);
    let snap = tt.snapshot();
    assert_eq!(snap.state, TaskState::Working);
    assert_eq!(snap.name.as_deref(), Some("Cargo"));
    assert_eq!(snap.progress.as_deref(), Some("20%"));

    let yn = PreprocessedScreen::from_raw("Proceed with installation? [y/N]\n", false);
    tt.observe_screen(&yn, &cfg, false, t0 + Duration::from_millis(150), &mut seq);
    assert_eq!(tt.snapshot().state, TaskState::Working);
    tt.observe_screen(&yn, &cfg, false, t0 + Duration::from_millis(450), &mut seq);
    let snap_blocked = tt.snapshot();
    assert_eq!(snap_blocked.state, TaskState::Blocked);
    assert_eq!(
        snap_blocked.name.as_deref(),
        Some("Cargo"),
        "prompt overlay must preserve held build task name"
    );
}

#[test]
fn test_task_osc133_fusion_and_alt_screen_gating_and_no_match_decay() {
    use dorat_core::config::TaskDetectionConfig;
    use dorat_core::workspace::TaskState;
    use dorat_server::agent_status::manifest::PreprocessedScreen;
    use dorat_server::agent_status::task_tracker::TaskAttentionTracker;

    let cfg = TaskDetectionConfig::default();
    let mut seq = 0u64;
    let t0 = Instant::now();

    // 1. Agent-owned alt-screen (e.g. vim) blocks new task adoption.
    let mut tt_alt = TaskAttentionTracker::new();
    let vim_screen = PreprocessedScreen::from_raw("   Compiling fake v0.1.0\n", true);
    assert!(vim_screen.alt_screen_is_agent_owned());
    tt_alt.observe_screen(&vim_screen, &cfg, false, t0, &mut seq);
    assert_eq!(tt_alt.snapshot().state, TaskState::None);

    // 2. Inside tmux (had_multiplexer_chrome == true), alt-screen does NOT block task detection.
    let tmux_cargo = "\
┃ line 1
┃ line 2
┃ line 3
┃ line 4
┃    Compiling dorat-server v0.1.0
";
    let tmux_pre = PreprocessedScreen::from_raw(tmux_cargo, true);
    assert!(tmux_pre.had_multiplexer_chrome);
    assert!(!tmux_pre.alt_screen_is_agent_owned());
    tt_alt.observe_screen(&tmux_pre, &cfg, false, t0, &mut seq);
    assert_eq!(tt_alt.snapshot().state, TaskState::Working);
    assert_eq!(tt_alt.snapshot().name.as_deref(), Some("Cargo"));

    // 3. OSC 133 CommandEnd(1) immediately finalizes to Error when unfocused.
    tt_alt.finalize_osc133(Some(1), false, t0 + Duration::from_secs(5), &mut seq);
    let snap_err = tt_alt.snapshot();
    assert_eq!(snap_err.state, TaskState::Error);
    assert_eq!(snap_err.name.as_deref(), Some("Cargo"));

    // Focused CommandEnd(0) does NOT hang an unseen Done.
    let mut tt_ok = TaskAttentionTracker::new();
    let cargo_plain = PreprocessedScreen::from_raw("   Compiling dorat-core v0.1.0\n", false);
    tt_ok.observe_screen(&cargo_plain, &cfg, true, t0, &mut seq);
    tt_ok.finalize_osc133(Some(0), true, t0 + Duration::from_secs(2), &mut seq);
    assert_eq!(tt_ok.snapshot().state, TaskState::None);

    // 4. 3 consecutive no-match scans clear live task silently.
    let mut tt_decay = TaskAttentionTracker::new();
    tt_decay.observe_screen(&cargo_plain, &cfg, false, t0, &mut seq);
    assert_eq!(tt_decay.snapshot().state, TaskState::Working);
    let shell = PreprocessedScreen::from_raw("$ \n", false);
    tt_decay.observe_screen(&shell, &cfg, false, t0 + Duration::from_millis(300), &mut seq);
    assert_eq!(tt_decay.snapshot().state, TaskState::Working);
    tt_decay.observe_screen(&shell, &cfg, false, t0 + Duration::from_millis(600), &mut seq);
    assert_eq!(tt_decay.snapshot().state, TaskState::Working);
    tt_decay.observe_screen(&shell, &cfg, false, t0 + Duration::from_millis(900), &mut seq);
    assert_eq!(tt_decay.snapshot().state, TaskState::None);
}

#[test]
fn test_live_anchored_blocker_overrides_spinning_osc_title_while_whole_recent_does_not() {
    let mut tracker = TabAgentStatusTracker::new();
    let t0 = Instant::now();
    let claude_fg = Some(fg_proc("claude", None, false));

    // Spinning OSC title + historical answered bash_permission_prompt (whole_recent, > 14 rows
    // above bottom so live-anchored bottom_non_empty_lines(14) rules do NOT match) -> Working!
    let mut stale_lines = vec![
        "Bash command".to_string(),
        "Do you want to proceed?".to_string(),
        "❯ 1. Yes".to_string(),
        "  2. No".to_string(),
    ];
    for i in 1..=16 {
        stale_lines.push(format!("Running build output line {i}"));
    }
    let stale_history_screen = stale_lines.join("\n");
    with_pctx(t0, false, claude_fg.clone(), &stale_history_screen, false, 80, |ctx| {
        tracker.on_title_changed("⠋ Working on task", ctx);
        assert_eq!(
            tracker.note_pty_output(ctx),
            TabAgentStatus::Working,
            "stale whole_recent approval prose must NOT override spinning osc_title_working"
        );
    });

    // Live-anchored dialog_blocked_local at bottom while OSC title is STILL spinning -> Blocked!
    let live_blocked_screen = "\
──────────────────────────────────
Do you want to run `cargo test`?
❯ 1. Yes
  2. No
Enter to select · Esc to cancel
";
    let t1 = t0 + Duration::from_millis(200);
    with_pctx(t1, false, claude_fg, live_blocked_screen, false, 80, |ctx| {
        assert_eq!(
            tracker.note_pty_output(ctx),
            TabAgentStatus::Blocked,
            "live-anchored visible blocker must defeat spinning osc_title_working"
        );
    });
    assert_eq!(
        tracker.prompt_summary(),
        Some("Do you want to run `cargo test`?")
    );
}

#[test]
fn test_osc7501_reported_agent_anti_resurrection_and_stale_idle_3scan_release() {
    let t0 = Instant::now();
    let ssh_fg = Some(fg_proc("ssh", None, false));
    let codex_screen = "OpenAI Codex\n› \ngpt-5.4 high · context 10% used\n";

    // Part A: Anti-resurrection across Clear, while a different agent still detects normally.
    let mut tracker = TabAgentStatusTracker::new();
    with_pctx(t0, false, ssh_fg.clone(), codex_screen, false, 80, |ctx| {
        tracker.on_title_changed("codex", ctx);
        assert_eq!(
            tracker.on_program_status(osc_report("", ProgramStatusState::Working), ctx),
            TabAgentStatus::Working
        );
        assert!(tracker.osc_store().has_reported_agent(AgentApp::Codex));
    });

    // Clear exits Codex; stale Codex screen + title must NOT resurrect Codex.
    let t1 = t0 + Duration::from_secs(2);
    with_pctx(t1, false, ssh_fg.clone(), codex_screen, false, 80, |ctx| {
        assert_eq!(
            tracker.on_program_status(osc_report("", ProgramStatusState::Clear), ctx),
            TabAgentStatus::None
        );
        assert!(tracker.osc_store().has_reported_agent(AgentApp::Codex));
    });
    let t2 = t1 + Duration::from_secs(2);
    with_pctx(t2, false, ssh_fg.clone(), codex_screen, false, 80, |ctx| {
        assert_eq!(tracker.on_title_changed("codex", ctx), TabAgentStatus::None);
        assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::None);
    });

    // Launching a DIFFERENT non-OSC-7501 agent (Claude Code) still detects normally!
    let t3 = t2 + Duration::from_secs(2);
    let claude_screen = "──────────\n❯ \n──────────\n? for shortcuts\n";
    with_pctx(t3, false, ssh_fg.clone(), claude_screen, false, 80, |ctx| {
        assert_eq!(
            tracker.on_title_changed("✳ Claude Code", ctx),
            TabAgentStatus::Idle
        );
        assert_eq!(tracker.detected_agent(), Some(AgentApp::ClaudeCode));
    });

    // Part B: 3-scan stale OSC 7501 Idle release preserves latched unread Done, never drops Working/Blocked.
    let mut stale = TabAgentStatusTracker::new();
    with_pctx(t0, false, ssh_fg.clone(), codex_screen, false, 80, |ctx| {
        stale.on_program_status(osc_report("", ProgramStatusState::Working), ctx);
        stale.on_program_status(osc_report("", ProgramStatusState::Done), ctx);
        assert_eq!(
            stale.on_program_status(osc_report("", ProgramStatusState::Idle), ctx),
            TabAgentStatus::Done
        );
    });
    for s in 1..=3u64 {
        with_pctx(
            t0 + Duration::from_secs(s),
            false,
            ssh_fg.clone(),
            "user@host:~$ \n",
            false,
            80,
            |ctx| {
                assert_eq!(
                    stale.on_timer_tick(ctx),
                    TabAgentStatus::Done,
                    "stale OSC Idle release must preserve latched unread Done"
                );
            },
        );
    }
    assert!(
        !stale.is_osc_active(),
        "transient OSC Idle record must be released after 3 absent scans"
    );

    // Working/Blocked OSC 7501 must NEVER be mistakenly released by 3-scan idle release.
    let mut working = TabAgentStatusTracker::new();
    with_pctx(t0, false, ssh_fg.clone(), "", false, 80, |ctx| {
        working.on_program_status(osc_report("", ProgramStatusState::Working), ctx);
    });
    for s in 1..=5u64 {
        with_pctx(
            t0 + Duration::from_secs(s),
            false,
            ssh_fg.clone(),
            "user@host:~$ \n",
            false,
            80,
            |ctx| {
                assert_eq!(working.on_timer_tick(ctx), TabAgentStatus::Working);
            },
        );
    }
    assert!(working.is_osc_active());
}

#[test]
fn test_omp_vs_piagent_title_disambiguation_and_agent_task_mutual_exclusion() {
    use dorat_core::workspace::TaskState;

    let t0 = Instant::now();
    let ssh_fg = Some(fg_proc("ssh", None, false));

    // Omp titles (`π!`, `π>`, `π:`, `π⠋`) resolve to AgentApp::Omp ("Oh My Pi").
    for omp_title in ["π! approval", "π> session", "π: repo", "π⠋ thinking"] {
        let mut t = TabAgentStatusTracker::new();
        with_pctx(t0, false, ssh_fg.clone(), "", false, 80, |ctx| {
            t.on_title_changed(omp_title, ctx);
        });
        assert_eq!(
            t.detected_agent(),
            Some(AgentApp::Omp),
            "{omp_title:?} must resolve to AgentApp::Omp"
        );
        assert_eq!(t.active_agent_display_name(), Some("Oh My Pi"));
    }

    // PiAgent titles (`π - repo`, `pi - repo`) resolve to AgentApp::PiAgent ("Pi Agent").
    for pi_title in ["π - repo", "pi - repo", "pi: repo"] {
        let mut t = TabAgentStatusTracker::new();
        with_pctx(t0, false, ssh_fg.clone(), "", false, 80, |ctx| {
            t.on_title_changed(pi_title, ctx);
        });
        assert_eq!(
            t.detected_agent(),
            Some(AgentApp::PiAgent),
            "{pi_title:?} must resolve to AgentApp::PiAgent"
        );
        assert_eq!(t.active_agent_display_name(), Some("Pi Agent"));
    }

    // Strict Agent > Task mutual exclusion: adopting an Agent immediately clears Task state.
    let mut tracker = TabAgentStatusTracker::new();
    with_pctx(
        t0,
        false,
        Some(fg_proc("cargo", None, false)),
        "   Compiling dorat-server v0.1.0\n",
        false,
        80,
        |ctx| {
            tracker.note_pty_output(ctx);
        },
    );
    assert_eq!(tracker.runtime_status(t0).task_state, TaskState::Working);

    let t1 = t0 + Duration::from_secs(2);
    with_pctx(
        t1,
        false,
        Some(fg_proc("omp", None, false)),
        "⠋ Thinking ⟦esc⟧\n",
        false,
        80,
        |ctx| {
            assert_eq!(tracker.note_pty_output(ctx), TabAgentStatus::Working);
        },
    );
    let rt = tracker.runtime_status(t1);
    assert_eq!(rt.active_agent_name.as_deref(), Some("Oh My Pi"));
    assert_eq!(
        rt.task_state,
        TaskState::None,
        "task state must be strictly cleared when a Coding Agent is active"
    );
    assert_eq!(rt.task_name, None);
}

#[test]
fn test_pane_runtime_foreground_is_child_distinguishes_shell_and_ssh() {
    use dorat_core::workspace::ShellState;

    let t0 = Instant::now();
    let mut tracker = TabAgentStatusTracker::new();

    // Idle root shell (`is_shell: true`) -> foreground_is_child == false.
    with_ctx(t0, true, Some(fg_proc("zsh", None, true)), "$ ", |ctx| {
        tracker.on_semantic_prompt(sem_prompt(SemanticPromptKind::PromptStart, None), ctx);
        tracker.note_pty_output(ctx);
    });
    let rt_shell = tracker.runtime_status(t0);
    assert_eq!(rt_shell.foreground_process.as_deref(), Some("zsh"));
    assert!(!rt_shell.foreground_is_child);
    assert_eq!(rt_shell.active_agent_name, None);

    // SSH child (`is_shell: false`) -> foreground_is_child == true AND shell_state == Prompt.
    let t1 = t0 + Duration::from_secs(2);
    with_ctx(t1, true, Some(fg_proc("ssh", None, false)), "", |ctx| {
        tracker.note_pty_output(ctx);
    });
    let rt_ssh = tracker.runtime_status(t1);
    assert_eq!(rt_ssh.foreground_process.as_deref(), Some("ssh"));
    assert!(rt_ssh.foreground_is_child);
    assert_eq!(rt_ssh.shell_state, ShellState::Prompt);

    // Root PTY exit clears foreground_is_child back to false.
    let t2 = t1 + Duration::from_secs(1);
    with_ctx(t2, true, None, "", |ctx| {
        tracker.on_root_pty_exit(true, ctx);
    });
    let rt_exit = tracker.runtime_status(t2);
    assert!(!rt_exit.foreground_is_child);
    assert_eq!(rt_exit.foreground_process, None);
}

#[test]
fn test_root_shell_to_child_prompt_within_1s_and_return_without_osc133d_and_provisional_finalize() {
    use dorat_core::workspace::TaskState;

    let t0 = Instant::now();
    let mut tracker = TabAgentStatusTracker::new();

    // 1. Interactive shell echoes characters while root shell is in foreground (confirmed_root_shell = true).
    with_pctx(t0, false, Some(fg_proc("zsh", None, true)), "$ sudo apt update", false, 80, |ctx| {
        tracker.note_pty_output(ctx);
    });
    assert_eq!(tracker.timer_hint(t0), TrackerTimerHint::None, "plain root shell must have zero timers");

    // 2. < 1s later, user presses Enter (without OSC 133): child `sudo` spawns and prints prompt once.
    let t_prompt = t0 + Duration::from_millis(200);
    with_pctx(
        t_prompt,
        false,
        Some(fg_proc("sudo", None, false)),
        "[sudo] password for alice:",
        false,
        80,
        |ctx| {
            tracker.note_pty_output(ctx);
        },
    );
    // Pending identity check fires at t0 + 1s; refresh_identity flips confirmed_root_shell -> false
    // and sets pending_task_rescan = true so the first task scan runs immediately on that tick!
    let t_id = t0 + Duration::from_millis(1050);
    with_pctx(
        t_id,
        false,
        Some(fg_proc("sudo", None, false)),
        "[sudo] password for alice:",
        false,
        80,
        |ctx| {
            tracker.on_timer_tick(ctx);
        },
    );
    // Provisional 1-scan prompt must arm the 300ms confirmation timer and must NOT be committed yet.
    assert_eq!(tracker.runtime_status(t_id).task_state, TaskState::None);
    assert_eq!(tracker.timer_hint(t_id), TrackerTimerHint::After(Duration::from_millis(300)));

    // 3. Before 2nd confirmation scan, an OSC 133;D (CommandEnd) must drop the uncommitted
    //    provisional prompt WITHOUT latching a false Done/Error badge!
    let mut prov_tracker = TabAgentStatusTracker::new();
    with_pctx(
        t0,
        false,
        Some(fg_proc("sudo", None, false)),
        "[sudo] password for alice:",
        false,
        80,
        |ctx| {
            prov_tracker.note_pty_output(ctx);
        },
    );
    assert_eq!(prov_tracker.runtime_status(t0).task_state, TaskState::None);
    with_pctx(
        t0 + Duration::from_millis(50),
        false,
        Some(fg_proc("zsh", None, true)),
        "$ ",
        false,
        80,
        |ctx| {
            prov_tracker.on_semantic_prompt(sem_prompt(SemanticPromptKind::CommandEnd, Some(1)), ctx);
        },
    );
    assert_eq!(
        prov_tracker.runtime_status(t0 + Duration::from_millis(50)).task_state,
        TaskState::None,
        "OSC 133;D must not latch false Done/Error for an uncommitted 1-scan provisional prompt"
    );

    // 4. On the original tracker, 300ms later the 2nd scan commits TaskState::Blocked.
    let t_confirm = t_id + Duration::from_millis(350);
    with_pctx(
        t_confirm,
        false,
        Some(fg_proc("sudo", None, false)),
        "[sudo] password for alice:",
        false,
        80,
        |ctx| {
            tracker.on_timer_tick(ctx);
        },
    );
    assert_eq!(tracker.runtime_status(t_confirm).task_state, TaskState::Blocked);

    // 5. User presses Ctrl+C returning directly to root shell WITHOUT OSC 133;D:
    //    handle_returned_to_shell must immediately clear TaskState::Blocked instead of freezing it!
    let t_ctrlc = t_confirm + Duration::from_secs(2);
    with_pctx(t_ctrlc, false, Some(fg_proc("zsh", None, true)), "$ ", false, 80, |ctx| {
        tracker.note_pty_output(ctx);
    });
    assert_eq!(
        tracker.runtime_status(t_ctrlc).task_state,
        TaskState::None,
        "returning to root shell without OSC 133;D must clear live TaskState::Blocked"
    );
}

#[test]
fn test_osc7501_multirecord_child_update_does_not_reemit_done_event() {
    let t0 = Instant::now();
    let mut tracker = TabAgentStatusTracker::new();

    // 1. Primary root record transitions Working -> Done (generates one terminal event ID).
    with_ctx(t0, false, None, "", |ctx| {
        tracker.on_program_status(osc_report("", ProgramStatusState::Working), ctx);
    });
    let t1 = t0 + Duration::from_secs(1);
    with_ctx(t1, false, None, "", |ctx| {
        tracker.on_program_status(osc_report("", ProgramStatusState::Done), ctx);
    });
    let ev1 = tracker
        .agent_semantic_event()
        .expect("Done must allocate a semantic attention event")
        .id;
    assert!(ev1 > 0);

    // 2. Low-priority child record reports Idle while root remains Done -> primary unchanged!
    let t2 = t1 + Duration::from_secs(1);
    with_ctx(t2, false, None, "", |ctx| {
        tracker.on_program_status(osc_report("sub/1", ProgramStatusState::Idle), ctx);
    });
    assert_eq!(
        tracker.agent_semantic_event().map(|e| e.id),
        Some(ev1),
        "P2-06: low-priority child Idle update must NOT allocate a duplicate Done event ID"
    );

    // 3. Clearing the low-priority child while root remains Done must also NOT re-emit Done!
    let t3 = t2 + Duration::from_secs(1);
    with_ctx(t3, false, None, "", |ctx| {
        tracker.on_program_status(osc_report("sub/1", ProgramStatusState::Clear), ctx);
    });
    assert_eq!(
        tracker.agent_semantic_event().map(|e| e.id),
        Some(ev1),
        "P2-06: clearing low-priority child while primary Done is untouched must NOT re-emit Done"
    );
}

#[test]
fn test_cjk_display_width_pane_border_strip_and_prompt_summary_wrap() {
    use dorat_server::agent_status::manifest::strip_pane_border;
    use dorat_server::agent_status::prompt_summary::extract_prompt_summary;

    // 1. Mixed CJK + ASCII left pane before `│` divider at display column 4:
    //    "中文" = 4 cols, "abcd" = 4 cols, "项目" = 4 cols, "1234" = 4 cols.
    let lines = [
        "中文│ Claude Code",
        "abcd│ Do you want to proceed?",
        "项目│ 1. Yes",
        "1234│ 2. No",
        "终端│ 3. Always allow",
    ];
    let (stripped, did_strip) = strip_pane_border(&lines);
    assert!(
        did_strip,
        "P3-01: strip_pane_border must align CJK and ASCII rows by terminal display column"
    );
    assert_eq!(stripped[0], " Claude Code");
    assert_eq!(stripped[1], " Do you want to proceed?");

    // 2. Wrapped Chinese prompt on an 80-col screen: 30 full-width CJK chars = 60 display cols
    //    (>= 60% of 80 = 48 cols), whereas chars().count() was only 30 (< 48)!
    let line1 = "请确认是否允许在当前生产工作目录执行以下数据库结构迁移并更新索引配置"; // 32 CJK chars = 64 cols
    let line2 = "并自动重启服务吗？";
    let prompt_lines = [line1, line2, "1. Yes", "2. No"];
    let summary = extract_prompt_summary(&prompt_lines, 80).expect("should extract CJK summary");
    assert!(
        summary.contains("数据库结构迁移") && summary.contains("自动重启服务"),
        "P3-01: wrapped Chinese prompt must join using display width; got: {summary:?}"
    );
}

#[test]
fn test_p2_2_dismissed_osc7501_child_error_does_not_shadow_root_working_or_blocked() {
    let mut tracker = TabAgentStatusTracker::new();
    let t0 = Instant::now();

    // 1. Sub-agent `a/b` reports Error (rank 5) while tab is unfocused -> latched Error.
    with_ctx(t0, false, None, "", |ctx| {
        tracker.on_program_status(
            ProgramStatusReport {
                app: "codex".to_string(),
                ..osc_report("a/b", ProgramStatusState::Error)
            },
            ctx,
        );
    });
    assert_eq!(tracker.status(), TabAgentStatus::Error);

    // 2. User focuses the tab -> dismisses latched Error, projects Idle.
    let t1 = t0 + Duration::from_secs(1);
    with_ctx(t1, true, None, "", |ctx| {
        tracker.on_focus_changed(true, ctx);
    });
    assert_eq!(tracker.status(), TabAgentStatus::Idle);

    // 3. User switches away; root `""` reports Working (rank 3) -> MUST NOT be shadowed by dismissed `a/b` Error!
    let t2 = t1 + Duration::from_secs(1);
    with_ctx(t2, false, None, "", |ctx| {
        tracker.on_focus_changed(false, ctx);
        tracker.on_program_status(
            ProgramStatusReport {
                app: "codex".to_string(),
                ..osc_report("", ProgramStatusState::Working)
            },
            ctx,
        );
    });
    assert_eq!(
        tracker.status(),
        TabAgentStatus::Working,
        "P2-2: root Working must not be shadowed by already-dismissed child Error"
    );

    // 4. Root `""` reports Blocked (rank 4) -> MUST transition to Blocked and emit a fresh Blocked event!
    let t3 = t2 + Duration::from_secs(1);
    with_ctx(t3, false, None, "", |ctx| {
        tracker.on_program_status(
            ProgramStatusReport {
                app: "codex".to_string(),
                message: "Approve running cargo test?".to_string(),
                ..osc_report("", ProgramStatusState::Blocked)
            },
            ctx,
        );
    });
    assert_eq!(
        tracker.status(),
        TabAgentStatus::Blocked,
        "P2-2: root Blocked must surface for approval notifications"
    );
    let blocked_ev = tracker
        .agent_semantic_event()
        .expect("Blocked transition must produce semantic event");
    assert_eq!(blocked_ev.status, TabAgentStatus::Blocked);

    // 5. Clearing an active non-root record while only dismissed `a/b` Error remains MUST NOT
    //    re-latch `a/b` Error! First clear all, establish dismissed `a/b` Error + active `a/c` Working,
    //    then clear `a/c` only.
    let t4 = t3 + Duration::from_secs(1);
    with_ctx(t4, false, None, "", |ctx| {
        tracker.on_program_status(osc_report("", ProgramStatusState::Clear), ctx);
    });
    assert_eq!(tracker.status(), TabAgentStatus::None);

    let t5 = t4 + Duration::from_secs(1);
    with_ctx(t5, false, None, "", |ctx| {
        tracker.on_program_status(
            ProgramStatusReport {
                app: "codex".to_string(),
                ..osc_report("a/b", ProgramStatusState::Error)
            },
            ctx,
        );
    });
    assert_eq!(tracker.status(), TabAgentStatus::Error);
    let t6 = t5 + Duration::from_secs(1);
    with_ctx(t6, true, None, "", |ctx| {
        tracker.on_focus_changed(true, ctx);
    });
    let t7 = t6 + Duration::from_secs(1);
    with_ctx(t7, false, None, "", |ctx| {
        tracker.on_focus_changed(false, ctx);
        tracker.on_program_status(
            ProgramStatusReport {
                app: "codex".to_string(),
                ..osc_report("a/c", ProgramStatusState::Working)
            },
            ctx,
        );
    });
    assert_eq!(tracker.status(), TabAgentStatus::Working);
    let t8 = t7 + Duration::from_secs(1);
    with_ctx(t8, false, None, "", |ctx| {
        tracker.on_program_status(osc_report("a/c", ProgramStatusState::Clear), ctx);
    });
    assert_eq!(
        tracker.status(),
        TabAgentStatus::Idle,
        "P2-2: clearing active sibling while only dismissed child Error remains must NOT re-latch Error"
    );

    // 6. A fresh Error revision on `a/b` clears `dismissed` and latches Error again.
    let t9 = t8 + Duration::from_secs(1);
    with_ctx(t9, false, None, "", |ctx| {
        tracker.on_program_status(
            ProgramStatusReport {
                app: "codex".to_string(),
                ..osc_report("a/b", ProgramStatusState::Error)
            },
            ctx,
        );
    });
    assert_eq!(
        tracker.status(),
        TabAgentStatus::Error,
        "P2-2: new Error revision on child record must clear dismissed flag and latch Error"
    );
}
