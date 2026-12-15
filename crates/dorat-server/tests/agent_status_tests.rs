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
    for app in [AgentApp::Codex, AgentApp::ClaudeCode, AgentApp::Antigravity] {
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

        // Empty-id Clear releases osc_active and immediately falls back to screen detection
        // while Codex is still running (`› ` -> Idle), matching WispTerm `screen_detect.zig:117-122`.
        let t_clear = t0 + Duration::from_millis(200);
        with_ctx(t_clear, false, codex_fg.clone(), idle_screen, |ctx_after| {
            assert_eq!(
                tracker.on_program_status(osc_report("", ProgramStatusState::Clear), ctx_after),
                TabAgentStatus::Idle
            );
            assert!(!tracker.is_osc_active());
            assert!(tracker.osc_store().is_empty());
        });

        // Empty-id Clear after returning to shell drops cleanly to None.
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

        // Relaunching the agent with a fresh OSC 0 title (even identical text) re-detects it.
        let t3 = t2 + Duration::from_secs(2);
        with_ctx(t3, true, ssh_fg.clone(), live_screen, |ctx| {
            assert_eq!(tracker.on_title_changed(osc_title, ctx), TabAgentStatus::Idle);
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
