use std::time::{Duration, Instant};

use dorat_client::{ClientAction, Endpoint, PlatformChrome, RenderKey};
use dorat_core::config::Config;
use dorat_core::i18n::Language;
use dorat_core::security::normalize_remote_host;
use dorat_gui::GuiEndpoint;
use dorat_gui::coordinator::{
    FontWorkOutcome, FrameInput, FramePlan, HostEffect, LocalEndpointPort, LocalSwitchOutcome,
    ManualLocalEndpointAdapter, PresentOutcome, SceneProbe, ThreadedLocalEndpointAdapter,
    TimerKind, WindowCoordinator, local_switch_failure_summary,
};

fn sample_key(win_w: f32, win_h: f32, anim_sig: u64) -> RenderKey {
    RenderKey::new(
        PlatformChrome::MacOs,
        win_w,
        win_h,
        2.0,
        8.0,
        16.0,
        8.0,
        16.0,
        1,
        None,
        1,
        anim_sig,
        0.0,
    )
}

fn sample_frame_input(dirty_gen: u64, key: RenderKey) -> FrameInput {
    FrameInput {
        win_size_pt: (1040.0, 680.0),
        cell_size_pt: (8.0, 16.0),
        dpi_scale: 2.0,
        dirty_gen,
        render_key: key,
        force: false,
        gpu_error_repaint: false,
        min_frame_interval_ms: 0,
        anim_delay_ms: None,
        modal_timer_delay_ms: None,
    }
}

#[test]
fn test_deferred_busy_and_occluded_commits_are_non_destructive() {
    let t0 = Instant::now();
    let mut coord = WindowCoordinator::new(PlatformChrome::MacOs, Config::default(), (8.0, 16.0));
    let key1 = sample_key(1040.0, 680.0, 0);
    let input1 = sample_frame_input(1, key1.clone());

    let FramePlan::Present { ticket, .. } = coord.plan_frame(input1.clone(), t0, |_, _| {
        SceneProbe::Ready {
            dirty_gen: 1,
            key: key1.clone(),
            has_exit_banner: false,
            scene: (),
        }
    }) else {
        panic!("expected FramePlan::Present for initial dirty frame");
    };

    let busy = coord.commit_frame(ticket.clone(), PresentOutcome::DeferredBusy, t0, None, None);
    assert!(busy.schedule_deferred_retry);
    assert_eq!(coord.submitted_gen(), 0);
    assert!(coord.submitted_key().is_none());
    assert!(coord.needs_surface_repaint());
    assert!(coord.bypass_next_frame_pace());
    assert!(coord.last_present_at().is_none());

    let occluded = coord.commit_frame(ticket, PresentOutcome::Occluded, t0, None, None);
    assert!(!occluded.schedule_deferred_retry);
    assert_eq!(occluded.timers.occlusion_poll, Some(true));
    assert_eq!(coord.submitted_gen(), 0);
    assert!(coord.submitted_key().is_none());
    assert!(coord.needs_surface_repaint());
    assert!(coord.bypass_next_frame_pace());
    assert!(coord.last_present_at().is_none());

    let t1 = t0 + Duration::from_millis(8);
    let FramePlan::Present {
        ticket: ticket2, ..
    } = coord.plan_frame(input1, t1, |force_prepare, _| {
        assert!(force_prepare);
        SceneProbe::Ready {
            dirty_gen: 1,
            key: key1.clone(),
            has_exit_banner: false,
            scene: (),
        }
    })
    else {
        panic!("expected retry Present after DeferredBusy/Occluded");
    };
    let done = coord.commit_frame(ticket2, PresentOutcome::Presented, t1, None, None);
    assert!(!done.schedule_deferred_retry);
    assert_eq!(coord.submitted_gen(), 1);
    assert_eq!(coord.submitted_key(), Some(&key1));
    assert!(!coord.needs_surface_repaint());
    assert!(!coord.bypass_next_frame_pace());
    assert_eq!(coord.last_present_at(), Some(t1));
}

#[test]
fn test_dec_2026_hold_coalescing_and_expiry_retry() {
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(120);
    let mut coord = WindowCoordinator::new(PlatformChrome::MacOs, Config::default(), (8.0, 16.0));
    let key1 = sample_key(1040.0, 680.0, 0);
    let input1 = sample_frame_input(1, key1.clone());

    // First hold schedules a coalesced sync-hold timer.
    let FramePlan::<()>::Skip(timers1) = coord.plan_frame(input1.clone(), t0, |_, is_retry| {
        assert!(!is_retry);
        SceneProbe::HeldUntil(deadline)
    }) else {
        panic!("expected Skip while DEC 2026 hold is active");
    };
    assert_eq!(timers1.sync_hold_deadline, Some(deadline));

    // Second hold while already scheduled does not schedule a duplicate timer.
    let FramePlan::<()>::Skip(timers2) =
        coord.plan_frame(input1.clone(), t0 + Duration::from_millis(10), |_, _| {
            SceneProbe::HeldUntil(deadline)
        })
    else {
        panic!("expected Skip while DEC 2026 hold remains active");
    };
    assert_eq!(timers2.sync_hold_deadline, None);

    // Sync-hold timer fires and re-arms future holds.
    assert!(coord.on_timer(TimerKind::SyncHold, None, None));

    // Hold expires at the microsecond boundary between first probe and deadline query:
    // plan_frame retries immediately and returns Present.
    let mut attempts = Vec::new();
    let FramePlan::Present { ticket, .. } =
        coord.plan_frame(input1, deadline, |_, is_retry| {
            attempts.push(is_retry);
            if !is_retry {
                SceneProbe::Empty
            } else {
                SceneProbe::Ready {
                    dirty_gen: 1,
                    key: key1.clone(),
                    has_exit_banner: false,
                    scene: (),
                }
            }
        })
    else {
        panic!("expected immediate retry Present when DEC 2026 hold expired");
    };
    assert_eq!(attempts, vec![false, true]);
    assert_eq!(ticket.dirty_gen, 1);
}

#[test]
fn test_80x25_min_size_updates_on_banner_appearance_and_dismissal() {
    let t0 = Instant::now();
    let mut coord = WindowCoordinator::new(PlatformChrome::MacOs, Config::default(), (8.0, 16.0));
    let key1 = sample_key(1040.0, 680.0, 0);
    let key2 = sample_key(1040.0, 680.0, 1);

    let base_min = coord.min_window_size(false);

    let FramePlan::Present { ticket: t_show, .. } =
        coord.plan_frame(sample_frame_input(1, key1.clone()), t0, |_, _| {
            SceneProbe::Ready {
                dirty_gen: 1,
                key: key1.clone(),
                has_exit_banner: true,
                scene: (),
            }
        })
    else {
        panic!("expected Present with exit banner");
    };
    let show_commit = coord.commit_frame(t_show, PresentOutcome::Presented, t0, None, None);
    let Some(HostEffect::ApplyMinWindowSize(shown_min)) = show_commit
        .host_effects
        .iter()
        .find(|e| matches!(e, HostEffect::ApplyMinWindowSize(_)))
    else {
        panic!("expected ApplyMinWindowSize on banner appearance");
    };
    assert!(shown_min.has_exit_banner);
    assert!(shown_min.min_h_pt > base_min.min_h_pt);
    assert!(show_commit
        .host_effects
        .contains(&HostEffect::SyncViewportResize {
            has_exit_banner: true,
        }));

    let t1 = t0 + Duration::from_millis(16);
    let FramePlan::Present { ticket: t_hide, .. } =
        coord.plan_frame(sample_frame_input(2, key2.clone()), t1, |_, _| {
            SceneProbe::Ready {
                dirty_gen: 2,
                key: key2.clone(),
                has_exit_banner: false,
                scene: (),
            }
        })
    else {
        panic!("expected Present after banner dismissal");
    };
    let hide_commit = coord.commit_frame(t_hide, PresentOutcome::Presented, t1, None, None);
    let Some(HostEffect::ApplyMinWindowSize(hidden_min)) = hide_commit
        .host_effects
        .iter()
        .find(|e| matches!(e, HostEffect::ApplyMinWindowSize(_)))
    else {
        panic!("expected ApplyMinWindowSize to relax min height on banner dismissal");
    };
    assert!(!hidden_min.has_exit_banner);
    assert_eq!(hidden_min.min_h_pt, base_min.min_h_pt);
    assert!(hide_commit
        .host_effects
        .contains(&HostEffect::SyncViewportResize {
            has_exit_banner: false,
        }));
}

#[test]
fn test_frame_pace_bypass_survives_skip_and_occlusion_until_presented() {
    let t0 = Instant::now();
    let mut coord = WindowCoordinator::new(PlatformChrome::MacOs, Config::default(), (8.0, 16.0));
    let key1 = sample_key(1040.0, 680.0, 0);
    let key2 = sample_key(1040.0, 680.0, 1);

    let mut input1 = sample_frame_input(1, key1.clone());
    input1.min_frame_interval_ms = 50;

    let FramePlan::Present { ticket, .. } = coord.plan_frame(input1.clone(), t0, |_, _| {
        SceneProbe::Ready {
            dirty_gen: 1,
            key: key1.clone(),
            has_exit_banner: false,
            scene: (),
        }
    }) else {
        panic!("expected initial Present");
    };
    let _ = coord.commit_frame(ticket, PresentOutcome::Presented, t0, None, None);
    assert!(!coord.bypass_next_frame_pace());

    // Without bypass, a dirty frame 10ms later is paced.
    let mut input2 = sample_frame_input(2, key2.clone());
    input2.min_frame_interval_ms = 50;
    let t1 = t0 + Duration::from_millis(10);
    let FramePlan::<()>::Skip(timers) = coord.plan_frame(input2.clone(), t1, |_, _| {
        panic!("paced frame must not probe scene")
    }) else {
        panic!("expected paced Skip");
    };
    let pace_timer = timers.frame_pace.expect("frame_pace timer scheduled");
    assert!(coord.on_timer(TimerKind::FramePace { seq: pace_timer.seq }, None, None));

    // Focus/visibility bypass survives a hidden Skip and an Occluded Present.
    let (should_wake, _) = coord.on_visibility_change(true, true);
    assert!(should_wake);
    assert!(coord.bypass_next_frame_pace());

    coord.set_visible(false);
    let FramePlan::<()>::Skip(_) = coord.plan_frame(input2.clone(), t1, |_, _| {
        panic!("hidden window must not probe scene")
    }) else {
        panic!("expected hidden Skip");
    };
    assert!(coord.bypass_next_frame_pace());

    coord.set_visible(true);
    let FramePlan::Present { ticket: occ, .. } = coord.plan_frame(input2.clone(), t1, |_, _| {
        SceneProbe::Ready {
            dirty_gen: 2,
            key: key2.clone(),
            has_exit_banner: false,
            scene: (),
        }
    }) else {
        panic!("expected bypassed Present");
    };
    let _ = coord.commit_frame(occ, PresentOutcome::Occluded, t1, None, None);
    assert!(coord.bypass_next_frame_pace());

    // Only a Presented commit clears bypass.
    let FramePlan::Present { ticket: ok, .. } = coord.plan_frame(input2, t1, |_, _| {
        SceneProbe::Ready {
            dirty_gen: 2,
            key: key2.clone(),
            has_exit_banner: false,
            scene: (),
        }
    }) else {
        panic!("expected retried bypassed Present");
    };
    let _ = coord.commit_frame(ok, PresentOutcome::Presented, t1, None, None);
    assert!(!coord.bypass_next_frame_pace());
}

#[test]
fn test_transitions_and_fold_actions_return_host_effects_without_executing() {
    let mut coord = WindowCoordinator::new(PlatformChrome::MacOs, Config::default(), (8.0, 16.0));
    let folded = coord.fold_actions(vec![
        ClientAction::Redraw,
        ClientAction::CopyClipboard("hi".to_string()),
        ClientAction::Bell,
        ClientAction::WithdrawNotifications(vec![]),
        ClientAction::WithdrawNotifications(vec!["slot-1".to_string()]),
        ClientAction::RequestFontList,
        ClientAction::RequestAllFontList,
        ClientAction::SetCursorHand(true),
        ClientAction::RebuildNativeMenus,
        ClientAction::MinimizeWindow,
        ClientAction::OpenNewWindow,
        ClientAction::CloseWindow,
        ClientAction::NextWindow,
        ClientAction::ToggleFullscreen,
        ClientAction::QuitAllDone,
    ]);
    assert_eq!(
        folded.effects,
        vec![
            HostEffect::CopyClipboard("hi".to_string()),
            HostEffect::Bell,
            HostEffect::WithdrawNotifications(vec!["slot-1".to_string()]),
            HostEffect::RequestFontList,
            HostEffect::RequestAllFontList,
            HostEffect::SetCursorHand(true),
            HostEffect::RebuildNativeMenus,
            HostEffect::MinimizeWindow,
            HostEffect::OpenNewWindow,
            HostEffect::CloseWindow,
            HostEffect::NextWindow,
            HostEffect::ToggleFullscreen,
            HostEffect::QuitApp,
        ]
    );

    assert!(coord.set_hand_cursor_active(true));
    let (sync_geom, blur_effects) = coord.on_focus_change(false);
    assert!(sync_geom);
    assert_eq!(blur_effects, vec![HostEffect::SetCursorHand(false)]);
    assert!(!coord.hand_cursor_active());

    let (_, focus_effects) = coord.on_focus_change(true);
    assert_eq!(focus_effects, vec![HostEffect::SyncAppIcon]);
    assert!(coord.bypass_next_frame_pace());
}

#[test]
fn test_font_preview_isolates_resize_until_restore() {
    let mut coord = WindowCoordinator::new(PlatformChrome::MacOs, Config::default(), (8.0, 16.0));

    // Entering live font preview snapshots committed cell size and rebuilds terminal font only.
    let enter = coord.plan_wake(
        vec![ClientAction::SetFontPreview(Some("Fira Code".to_string()))],
        (8.0, 16.0),
    );
    let enter_work = enter.font_work.expect("preview should request font rebuild");
    assert_eq!(
        enter_work.terminal_font.as_ref().map(|r| r.family.as_str()),
        Some("Fira Code")
    );
    assert!(enter_work.ui_font.is_none());

    let mut enter_effects = Vec::new();
    let resized = coord.commit_font_work(&enter_work, FontWorkOutcome {
        terminal_cell_pt: Some((10.0, 20.0)),
        ..FontWorkOutcome::default()
    }, false, &mut enter_effects);
    assert!(!resized);
    assert!(enter_effects.is_empty());
    assert_eq!(coord.committed_cell_pt(), (8.0, 16.0));

    // Host resize during preview is deferred rather than synced immediately.
    assert!(!coord.on_host_resize());
    assert!(coord.preview_resized_dirty());

    // Duplicate preview request for the same font family emits no font work.
    let dup = coord.plan_wake(
        vec![ClientAction::SetFontPreview(Some("Fira Code".to_string()))],
        (10.0, 20.0),
    );
    assert!(dup.font_work.is_none());

    // Restoring from preview updates committed cell size and replays the deferred resize once.
    let restore = coord.plan_wake(vec![ClientAction::SetFontPreview(None)], (10.0, 20.0));
    let restore_work = restore.font_work.expect("restore should request font rebuild");
    assert_eq!(
        restore_work
            .terminal_font
            .as_ref()
            .map(|r| r.family.as_str()),
        Some(coord.config().font_family.as_str())
    );
    assert!(restore_work.had_preview_resize);

    let mut restore_effects = Vec::new();
    let resized = coord.commit_font_work(&restore_work, FontWorkOutcome {
        terminal_cell_pt: Some((8.5, 17.0)),
        ..FontWorkOutcome::default()
    }, false, &mut restore_effects);
    assert!(resized);
    assert_eq!(coord.committed_cell_pt(), (8.5, 17.0));
    assert!(restore_effects
        .iter()
        .any(|e| matches!(e, HostEffect::ApplyMinWindowSize(_))));
    assert!(restore_effects.contains(&HostEffect::SyncViewportResize {
        has_exit_banner: false,
    }));
}

#[test]
fn test_config_changed_coalesces_to_single_font_rebuild() {
    let base_cfg = Config::default();
    let mut coord = WindowCoordinator::new(PlatformChrome::MacOs, base_cfg.clone(), (8.0, 16.0));

    // Start previewing a terminal font and UI font.
    let p = coord.plan_wake(
        vec![
            ClientAction::SetFontPreview(Some("Fira Code".to_string())),
            ClientAction::SetUiFontPreview(Some("Inter".to_string())),
        ],
        (8.0, 16.0),
    );
    assert!(p.font_work.is_some());

    // Committing settings arrives with both ClearPreview (None) and ConfigChanged.
    let mut updated = base_cfg;
    updated.font_family = "Hack".to_string();
    updated.font_size = 15.0;
    updated.ui_font_family = "SF Pro".to_string();
    updated.ui_font_size = 14.0;
    updated.language = dorat_core::i18n::LanguagePreference::Fixed(dorat_core::i18n::Language::ZhCn);

    let wake = coord.plan_wake(
        vec![
            ClientAction::SetFontPreview(None),
            ClientAction::SetUiFontPreview(None),
            ClientAction::ConfigChanged(updated),
        ],
        (9.0, 18.0),
    );
    let work = wake.font_work.expect("coalesced ConfigChanged font work");
    assert_eq!(
        work.terminal_font
            .as_ref()
            .map(|r| (r.family.as_str(), r.size_pt)),
        Some(("Hack", 15.0))
    );
    assert_eq!(
        work.ui_font
            .as_ref()
            .map(|r| (r.family.as_str(), r.size_pt)),
        Some(("SF Pro", 14.0))
    );
    assert!(work.rebuild_menus);
    assert!(work.is_config_commit);
    assert!(coord.preview_font_family().is_none());
    assert!(coord.preview_ui_font_family().is_none());

    // Only one commit emits menus + min-size + viewport resize.
    let mut effects = Vec::new();
    let resized = coord.commit_font_work(&work, FontWorkOutcome {
        terminal_cell_pt: Some((9.5, 19.0)),
        ..FontWorkOutcome::default()
    }, false, &mut effects);
    assert!(resized);
    assert_eq!(coord.committed_cell_pt(), (9.5, 19.0));
    assert_eq!(
        effects
            .iter()
            .filter(|e| matches!(e, HostEffect::ApplyMinWindowSize(_)))
            .count(),
        1
    );
    assert_eq!(effects.first(), Some(&HostEffect::RebuildNativeMenus));

    // ConfigChanged without font changes performs zero font rebuilds.
    let mut opacity_only = coord.config().clone();
    opacity_only.opacity = 0.85;
    let wake_opacity = coord.plan_wake(vec![ClientAction::ConfigChanged(opacity_only)], (9.5, 19.0));
    let opacity_work = wake_opacity.font_work.expect("opacity work plan");
    assert!(opacity_work.terminal_font.is_none());
    assert!(opacity_work.ui_font.is_none());
    assert!(opacity_work.is_config_commit);
    assert_eq!(
        wake_opacity.pre_effects,
        vec![HostEffect::ApplyWindowOpacity(0.85)]
    );
}

#[test]
fn test_config_change_emits_deferred_opacity_and_theme_effects() {
    let base_cfg = Config::default();
    let mut coord = WindowCoordinator::new(PlatformChrome::Windows, base_cfg.clone(), (8.0, 16.0));

    // Unchanged opacity and theme emit neither deferred host mutation.
    let noop_wake = coord.plan_wake(vec![ClientAction::ConfigChanged(base_cfg.clone())], (8.0, 16.0));
    assert!(noop_wake.pre_effects.is_empty());
    assert!(noop_wake.font_work.expect("config commit").is_config_commit);

    // Changing only theme emits ApplyDwmDarkMode without spurious ApplyWindowOpacity.
    let mut theme_cfg = coord.config().clone();
    theme_cfg.theme = "catppuccin-latte".to_string();
    let theme_wake = coord.plan_wake(vec![ClientAction::ConfigChanged(theme_cfg)], (8.0, 16.0));
    assert_eq!(theme_wake.pre_effects, vec![HostEffect::ApplyDwmDarkMode]);
    assert!(theme_wake.font_work.expect("theme commit").is_config_commit);

    // Changing both opacity and theme emits both deferred Phase 3 effects.
    let mut both_cfg = coord.config().clone();
    both_cfg.opacity = 0.72;
    both_cfg.theme = "dracula".to_string();
    let both_wake = coord.plan_wake(vec![ClientAction::ConfigChanged(both_cfg)], (8.0, 16.0));
    assert_eq!(
        both_wake.pre_effects,
        vec![
            HostEffect::ApplyWindowOpacity(0.72),
            HostEffect::ApplyDwmDarkMode,
        ]
    );
    assert!(both_wake.font_work.expect("both commit").is_config_commit);
}

#[test]
fn regression_stale_local_start_switch_seq_is_ignored() {
    let mut coord = WindowCoordinator::new(PlatformChrome::MacOs, Config::default(), (8.0, 16.0));
    let port = ManualLocalEndpointAdapter::new();
    let state_dir = std::path::PathBuf::from("/tmp/dorat-test-state");

    // First switch-to-local starts slowly on seq 1.
    let w1 = coord.plan_wake(vec![ClientAction::SwitchToLocalMode], (8.0, 16.0));
    let Some(HostEffect::SwitchToLocal { switch_seq: seq1 }) = w1.post_effects.first() else {
        panic!("expected SwitchToLocal with switch_seq");
    };
    let seq1 = *seq1;
    let completions = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let c1 = std::sync::Arc::clone(&completions);
    port.start_local(
        seq1,
        state_dir.clone(),
        Box::new(move |seq, res| c1.lock().unwrap().push((seq, res))),
    )
    .expect("manual start_local");

    // User switches to remote before seq 1 returns; seq 1 becomes stale.
    let remote_url =
        normalize_remote_host("https://demo.trycloudflare.com", false).expect("valid url");
    let w2 = coord.plan_wake(
        vec![ClientAction::SwitchToRemoteMode {
            url: remote_url,
            password: "pw".to_string(),
        }],
        (8.0, 16.0),
    );
    assert!(matches!(
        w2.post_effects.first(),
        Some(HostEffect::SwitchToRemote { .. })
    ));

    // Late completion for seq 1 arrives and is ignored.
    assert!(port.complete_seq(
        seq1,
        Ok(Endpoint::Local {
            state_dir: state_dir.clone(),
        })
    ));
    let (done_seq, done_res) = completions.lock().unwrap().remove(0);
    assert_eq!(done_seq, seq1);
    assert_eq!(
        coord.complete_local_switch(done_seq, done_res),
        LocalSwitchOutcome::Ignored
    );

    // A stale error from seq 1 is also ignored.
    assert_eq!(
        coord.complete_local_switch(seq1, Err("boom".to_string())),
        LocalSwitchOutcome::Ignored
    );

    // A fresh switch-to-local (seq > seq1) completes and restores local endpoint + menus + icon.
    let w3 = coord.plan_wake(vec![ClientAction::SwitchToLocalMode], (8.0, 16.0));
    let Some(HostEffect::SwitchToLocal { switch_seq: seq2 }) = w3.post_effects.first() else {
        panic!("expected second SwitchToLocal");
    };
    let seq2 = *seq2;
    assert!(seq2 > seq1);
    let expected_ep = Endpoint::Local { state_dir };
    assert_eq!(
        coord.complete_local_switch(seq2, Ok(expected_ep.clone())),
        LocalSwitchOutcome::ApplyLocal {
            endpoint: expected_ep,
            effects: vec![HostEffect::RebuildNativeMenus, HostEffect::SyncAppIcon],
        }
    );
}

#[test]
fn test_threaded_local_endpoint_adapter_completes_with_seq() {
    let expected = Endpoint::Local {
        state_dir: std::path::PathBuf::from("/tmp/dorat-threaded"),
    };
    let expected_clone = expected.clone();
    let adapter = ThreadedLocalEndpointAdapter::new(Some(std::sync::Arc::new(move || {
        Ok(expected_clone.clone())
    })));
    let (tx, rx) = std::sync::mpsc::channel();
    adapter
        .start_local(
            42,
            std::path::PathBuf::from("/tmp/unused"),
            Box::new(move |seq, res| {
                let _ = tx.send((seq, res));
            }),
        )
        .expect("spawn local start thread");
    let (seq, res) = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("thread completion");
    assert_eq!(seq, 42);
    assert_eq!(res, Ok(expected));
}

#[test]
fn regression_windows_dec_2026_hold_expiry_retry() {
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(80);
    let mut coord = WindowCoordinator::new(PlatformChrome::Windows, Config::default(), (8.0, 16.0));
    let key = RenderKey::new(
        PlatformChrome::Windows,
        1040.0,
        680.0,
        1.5,
        8.0,
        16.0,
        8.0,
        16.0,
        1,
        None,
        1,
        0,
        0.0,
    );
    let input = sample_frame_input(1, key.clone());

    let FramePlan::<()>::Skip(timers) = coord.plan_frame(input.clone(), t0, |_, is_retry| {
        assert!(!is_retry);
        SceneProbe::HeldUntil(deadline)
    }) else {
        panic!("expected Skip while hold is active");
    };
    assert_eq!(timers.sync_hold_deadline, Some(deadline));
    assert!(coord.on_timer(TimerKind::SyncHold, None, None));

    // v0.1.12 Windows skipped without retrying when hold cleared between prepare and deadline check.
    let mut retried = false;
    let FramePlan::Present { ticket, .. } = coord.plan_frame(input, deadline, |_, is_retry| {
        if is_retry {
            retried = true;
            SceneProbe::Ready {
                dirty_gen: 1,
                key: key.clone(),
                has_exit_banner: false,
                scene: (),
            }
        } else {
            SceneProbe::Empty
        }
    }) else {
        panic!("Windows coordinator must retry immediately on DEC 2026 hold expiry");
    };
    assert!(retried);
    assert_eq!(ticket.dirty_gen, 1);
}

#[test]
fn regression_windows_min_height_relaxes_on_banner_dismissal() {
    let t0 = Instant::now();
    let mut coord = WindowCoordinator::new(PlatformChrome::Windows, Config::default(), (8.0, 16.0));
    let key1 = RenderKey::new(
        PlatformChrome::Windows,
        1040.0,
        680.0,
        1.5,
        8.0,
        16.0,
        8.0,
        16.0,
        1,
        None,
        1,
        0,
        0.0,
    );
    let key2 = RenderKey::new(
        PlatformChrome::Windows,
        1040.0,
        680.0,
        1.5,
        8.0,
        16.0,
        8.0,
        16.0,
        1,
        None,
        1,
        1,
        0.0,
    );
    let base_px = coord.min_window_size(false).to_win32_min_track_px(1.5);

    let FramePlan::Present { ticket: show, .. } =
        coord.plan_frame(sample_frame_input(1, key1.clone()), t0, |_, _| {
            SceneProbe::Ready {
                dirty_gen: 1,
                key: key1.clone(),
                has_exit_banner: true,
                scene: (),
            }
        })
    else {
        panic!("expected Present with banner");
    };
    let show_commit = coord.commit_frame(show, PresentOutcome::Presented, t0, None, None);
    let shown_min = show_commit
        .host_effects
        .iter()
        .find_map(|e| match e {
            HostEffect::ApplyMinWindowSize(m) => Some(*m),
            _ => None,
        })
        .expect("min size update on banner appearance");
    assert!(shown_min.to_win32_min_track_px(1.5).1 > base_px.1);

    // v0.1.12 Windows returned banner_appeared=false when the exit banner disappeared.
    let t1 = t0 + Duration::from_millis(16);
    let FramePlan::Present { ticket: hide, .. } =
        coord.plan_frame(sample_frame_input(2, key2.clone()), t1, |_, _| {
            SceneProbe::Ready {
                dirty_gen: 2,
                key: key2.clone(),
                has_exit_banner: false,
                scene: (),
            }
        })
    else {
        panic!("expected Present after banner dismissal");
    };
    let hide_commit = coord.commit_frame(hide, PresentOutcome::Presented, t1, None, None);
    let relaxed_min = hide_commit
        .host_effects
        .iter()
        .find_map(|e| match e {
            HostEffect::ApplyMinWindowSize(m) => Some(*m),
            _ => None,
        })
        .expect("Windows coordinator must relax min height on banner dismissal");
    assert_eq!(relaxed_min.to_win32_min_track_px(1.5), base_px);
}

#[test]
fn regression_windows_frame_pace_bypass_survives_skip_and_occlusion() {
    let t0 = Instant::now();
    let mut coord = WindowCoordinator::new(PlatformChrome::Windows, Config::default(), (8.0, 16.0));
    let key1 = RenderKey::new(
        PlatformChrome::Windows,
        1040.0,
        680.0,
        1.25,
        8.0,
        16.0,
        8.0,
        16.0,
        1,
        None,
        1,
        0,
        0.0,
    );
    let key2 = RenderKey::new(
        PlatformChrome::Windows,
        1040.0,
        680.0,
        1.25,
        8.0,
        16.0,
        8.0,
        16.0,
        1,
        None,
        1,
        1,
        0.0,
    );

    let mut input1 = sample_frame_input(1, key1.clone());
    input1.min_frame_interval_ms = 50;
    let FramePlan::Present { ticket: t_init, .. } = coord.plan_frame(input1, t0, |_, _| {
        SceneProbe::Ready {
            dirty_gen: 1,
            key: key1.clone(),
            has_exit_banner: false,
            scene: (),
        }
    }) else {
        panic!("expected initial Present");
    };
    let _ = coord.commit_frame(t_init, PresentOutcome::Presented, t0, None, None);

    // User input sets bypass; v0.1.12 Windows cleared it eagerly via std::mem::take before checking skip/occlusion.
    coord.request_bypass_frame_pace();
    let mut input2 = sample_frame_input(2, key2.clone());
    input2.min_frame_interval_ms = 50;
    let t1 = t0 + Duration::from_millis(5);
    coord.set_visible(false);
    let FramePlan::<()>::Skip(_) = coord.plan_frame(input2.clone(), t1, |_, _| {
        panic!("hidden window must skip")
    }) else {
        panic!("expected hidden Skip");
    };
    assert!(coord.bypass_next_frame_pace());

    coord.set_visible(true);
    let FramePlan::Present { ticket: occ, .. } = coord.plan_frame(input2.clone(), t1, |_, _| {
        SceneProbe::Ready {
            dirty_gen: 2,
            key: key2.clone(),
            has_exit_banner: false,
            scene: (),
        }
    }) else {
        panic!("expected bypassed Present");
    };
    let _ = coord.commit_frame(occ, PresentOutcome::Occluded, t1, None, None);
    assert!(coord.bypass_next_frame_pace());

    let FramePlan::Present { ticket: ok, .. } = coord.plan_frame(input2, t1, |_, _| {
        SceneProbe::Ready {
            dirty_gen: 2,
            key: key2.clone(),
            has_exit_banner: false,
            scene: (),
        }
    }) else {
        panic!("expected bypassed Present after occlusion");
    };
    let _ = coord.commit_frame(ok, PresentOutcome::Presented, t1, None, None);
    assert!(!coord.bypass_next_frame_pace());
}

#[test]
fn regression_windows_switch_to_local_restores_endpoint_and_icon_ignoring_stale() {
    let mut coord = WindowCoordinator::new(PlatformChrome::Windows, Config::default(), (8.0, 16.0));
    let port = ManualLocalEndpointAdapter::new();
    let state_dir = std::path::PathBuf::from("C:\\dorat-state");

    let w1 = coord.plan_wake(vec![ClientAction::SwitchToLocalMode], (8.0, 16.0));
    let Some(HostEffect::SwitchToLocal { switch_seq: seq1 }) = w1.post_effects.first() else {
        panic!("expected SwitchToLocal");
    };
    let seq1 = *seq1;
    let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let out_c = std::sync::Arc::clone(&out);
    port.start_local(
        seq1,
        state_dir.clone(),
        Box::new(move |seq, res| out_c.lock().unwrap().push((seq, res))),
    )
    .expect("start_local");

    // Supersede with a newer local switch before seq1 completes.
    let w2 = coord.plan_wake(vec![ClientAction::SwitchToLocalMode], (8.0, 16.0));
    let Some(HostEffect::SwitchToLocal { switch_seq: seq2 }) = w2.post_effects.first() else {
        panic!("expected second SwitchToLocal");
    };
    let seq2 = *seq2;

    // Late seq1 is ignored; seq2 restores local endpoint and requests taskbar icon sync.
    assert!(port.complete_seq(
        seq1,
        Ok(Endpoint::Local {
            state_dir: state_dir.clone(),
        })
    ));
    let (done_seq, done_res) = out.lock().unwrap().remove(0);
    assert_eq!(
        coord.complete_local_switch(done_seq, done_res),
        LocalSwitchOutcome::Ignored
    );

    let expected_ep = Endpoint::Local { state_dir };
    assert_eq!(
        coord.complete_local_switch(seq2, Ok(expected_ep.clone())),
        LocalSwitchOutcome::ApplyLocal {
            endpoint: expected_ep,
            effects: vec![HostEffect::RebuildNativeMenus, HostEffect::SyncAppIcon],
        }
    );
}

#[test]
fn local_switch_spawn_failure_returns_failed_and_formats_summary() {
    let mut coord = WindowCoordinator::new(PlatformChrome::MacOs, Config::default(), (8.0, 16.0));
    let w1 = coord.plan_wake(vec![ClientAction::SwitchToLocalMode], (8.0, 16.0));
    let Some(HostEffect::SwitchToLocal { switch_seq: seq1 }) = w1.post_effects.first() else {
        panic!("expected SwitchToLocal");
    };
    let seq1 = *seq1;

    let remote_url =
        normalize_remote_host("https://demo.trycloudflare.com", false).expect("valid url");
    let w2 = coord.plan_wake(
        vec![ClientAction::SwitchToRemoteMode {
            url: remote_url,
            password: "pw".to_string(),
        }],
        (8.0, 16.0),
    );
    assert!(matches!(
        w2.post_effects.first(),
        Some(HostEffect::SwitchToRemote { .. })
    ));

    let w3 = coord.plan_wake(vec![ClientAction::SwitchToLocalMode], (8.0, 16.0));
    let Some(HostEffect::SwitchToLocal { switch_seq: seq2 }) = w3.post_effects.first() else {
        panic!("expected second SwitchToLocal");
    };
    assert!(*seq2 > seq1);
    assert_eq!(
        coord.complete_local_switch(*seq2, Err("boom".to_string())),
        LocalSwitchOutcome::Failed("boom".to_string())
    );
    let summary = local_switch_failure_summary(Language::En, "boom");
    assert!(summary.contains("boom"), "expected detail in summary: {summary}");
}

#[test]
fn gui_endpoint_from_endpoint_preserves_local_and_remote_variants() {
    let state_dir = std::path::PathBuf::from("/tmp/dorat-ep");
    match GuiEndpoint::from(Endpoint::Local {
        state_dir: state_dir.clone(),
    }) {
        GuiEndpoint::Local { state_dir: got } => assert_eq!(got, state_dir),
        GuiEndpoint::Remote { .. } => panic!("expected GuiEndpoint::Local"),
    }

    let url = normalize_remote_host("https://demo.trycloudflare.com", false).expect("valid url");
    match GuiEndpoint::from(Endpoint::Remote {
        url: url.clone(),
        password: "secret".to_string(),
    }) {
        GuiEndpoint::Remote {
            url: got_url,
            password,
        } => {
            assert_eq!(got_url, url);
            assert_eq!(password, "secret");
        }
        GuiEndpoint::Local { .. } => panic!("expected GuiEndpoint::Remote"),
    }
}
