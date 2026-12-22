use std::path::PathBuf;

use dorat_core::grid::{
    MIN_COLS, MIN_ROWS, ViewportTransform, compute_desktop_target_grid, compute_target_grid,
    compute_viewport_transform, inverse_map_point,
};
use dorat_core::workspace::{
    CloseTabOutcome, DEFAULT_WORKSPACE_NAME, StoreError, TabAgentStatus, TabExitState, TabMeta,
    WorkspaceStore, cwd_display_leaf, parse_osc7_uri_to_local_path,
};

#[test]
fn test_aspect_fit_inverse_hit_test_and_portrait_fill() {
    assert_eq!(MIN_COLS, 80);
    assert_eq!(MIN_ROWS, 25);

    // 1. Portrait mobile viewport 390x700 with 8x16 cells -> exact 80x71 and scale = 390/640.
    let portrait = compute_target_grid(390.0, 700.0, 8.0, 16.0);
    assert_eq!(portrait.cols, 80);
    assert_eq!(portrait.rows, 71);
    assert_eq!(portrait.scale, 390.0 / 640.0);

    // Verify rendering that portrait grid back into 390x700 preserves scale and maps cells accurately.
    let portrait_tf =
        compute_viewport_transform(portrait.cols, portrait.rows, 390.0, 700.0, 8.0, 16.0);
    assert!((portrait_tf.scale - 390.0 / 640.0).abs() < 1e-6);
    assert!((portrait_tf.scaled_w - 390.0).abs() < 1e-4);
    assert!(portrait_tf.scaled_h <= 700.0 + 1e-4);
    assert_eq!(portrait_tf.offset_x, 0.0);
    assert_eq!(
        inverse_map_point(0.0, portrait_tf.offset_y, &portrait_tf),
        Some((0, 0))
    );
    assert_eq!(
        inverse_map_point(
            portrait_tf.scaled_w - 0.1,
            portrait_tf.offset_y + portrait_tf.scaled_h - 0.1,
            &portrait_tf
        ),
        Some((79, 70))
    );

    // 2. Normal desktop 1200x800 with 8x16 cells -> exact 150x50 at 1.0 scale.
    let desktop = compute_target_grid(1200.0, 800.0, 8.0, 16.0);
    assert_eq!(desktop.cols, 150);
    assert_eq!(desktop.rows, 50);
    assert_eq!(desktop.scale, 1.0);

    // 3. Exact minimum 640x400 with 8x16 cells -> 80x25 at 1.0 scale.
    let exact_min = compute_target_grid(640.0, 400.0, 8.0, 16.0);
    assert_eq!(exact_min.cols, 80);
    assert_eq!(exact_min.rows, 25);
    assert_eq!(exact_min.scale, 1.0);

    // 4. Very short wide viewport 1200x300 with 8x16 cells -> rows clamped to 25 (scale 0.75), cols expanded to 200.
    let short_wide = compute_target_grid(1200.0, 300.0, 8.0, 16.0);
    assert_eq!(short_wide.cols, 200);
    assert_eq!(short_wide.rows, 25);
    assert_eq!(short_wide.scale, 0.75);

    // 5. Both axes below minimum: 400x300 with 8x16 cells -> scale = min(400/640, 300/400) = 0.625 -> 80x30.
    let tiny = compute_target_grid(400.0, 300.0, 8.0, 16.0);
    assert_eq!(tiny.cols, 80);
    assert_eq!(tiny.rows, 30);
    assert_eq!(tiny.scale, 0.625);

    // 6. Larger PTY 160x45 (1280x720 px) rendered inside 800x600 -> centered scale 0.625, offset (0, 75).
    let tf = compute_viewport_transform(160, 45, 800.0, 600.0, 8.0, 16.0);
    assert_eq!(tf.scale, 0.625);
    assert_eq!(tf.scaled_w, 800.0);
    assert_eq!(tf.scaled_h, 450.0);
    assert_eq!(tf.offset_x, 0.0);
    assert_eq!(tf.offset_y, 75.0);
    assert_eq!(tf.cols, 160);
    assert_eq!(tf.rows, 45);

    // Inverse hit-testing: letterbox margins return None.
    assert_eq!(inverse_map_point(100.0, 74.99, &tf), None);
    assert_eq!(inverse_map_point(100.0, 525.0, &tf), None);
    assert_eq!(inverse_map_point(-0.1, 100.0, &tf), None);
    assert_eq!(inverse_map_point(800.0, 100.0, &tf), None);

    // Scaled cell size is (8 * 0.625, 16 * 0.625) = (5.0, 10.0).
    assert_eq!(inverse_map_point(0.0, 75.0, &tf), Some((0, 0)));
    assert_eq!(inverse_map_point(4.99, 84.99, &tf), Some((0, 0)));
    assert_eq!(inverse_map_point(5.0, 75.0, &tf), Some((1, 0)));
    assert_eq!(inverse_map_point(0.0, 85.0, &tf), Some((0, 1)));
    assert_eq!(inverse_map_point(799.9, 524.9, &tf), Some((159, 44)));

    // Round-trip every sampled cell center.
    for &(col, row) in &[(0u16, 0u16), (42, 17), (79, 24), (159, 44)] {
        let cx = tf.offset_x + (col as f32 + 0.5) * tf.cell_w * tf.scale;
        let cy = tf.offset_y + (row as f32 + 0.5) * tf.cell_h * tf.scale;
        assert_eq!(inverse_map_point(cx, cy, &tf), Some((col, row)));
    }

    // 7. Tall portrait PTY 80x71 (640x1136 px) inside landscape 1200x800 -> horizontally pillarboxed.
    let pillar = compute_viewport_transform(80, 71, 1200.0, 800.0, 8.0, 16.0);
    let expected_pillar_scale = 800.0_f32 / (71.0 * 16.0);
    assert!((pillar.scale - expected_pillar_scale).abs() < 1e-6);
    assert_eq!(pillar.offset_y, 0.0);
    assert!(pillar.offset_x > 300.0);
    assert!((pillar.scaled_h - 800.0).abs() < 1e-3);
    assert_eq!(
        inverse_map_point(pillar.offset_x - 0.5, 400.0, &pillar),
        None
    );
    assert_eq!(
        inverse_map_point(pillar.offset_x + pillar.scaled_w + 0.5, 400.0, &pillar),
        None
    );
    assert_eq!(
        inverse_map_point(pillar.offset_x + 0.1, 0.1, &pillar),
        Some((0, 0))
    );
    assert_eq!(
        inverse_map_point(pillar.offset_x + pillar.scaled_w - 0.1, 799.9, &pillar),
        Some((79, 70))
    );

    // 8. Smaller PTY 80x25 (640x400 px) inside 1200x800 -> strict 1:1 top-left, no upscaling.
    let no_upscale = compute_viewport_transform(80, 25, 1200.0, 800.0, 8.0, 16.0);
    assert_eq!(no_upscale.scale, 1.0);
    assert_eq!(no_upscale.offset_x, 0.0);
    assert_eq!(no_upscale.offset_y, 0.0);
    assert_eq!(no_upscale.scaled_w, 640.0);
    assert_eq!(no_upscale.scaled_h, 400.0);
    assert_eq!(inverse_map_point(0.0, 0.0, &no_upscale), Some((0, 0)));
    assert_eq!(inverse_map_point(639.9, 399.9, &no_upscale), Some((79, 24)));
    assert_eq!(inverse_map_point(640.0, 100.0, &no_upscale), None);
    assert_eq!(inverse_map_point(100.0, 400.0, &no_upscale), None);

    // 8. Guard against invalid / zero / NaN inputs without panicking.
    let invalid = compute_target_grid(0.0, 500.0, 8.0, 16.0);
    assert_eq!(invalid.cols, MIN_COLS);
    assert_eq!(invalid.rows, MIN_ROWS);
    let invalid_nan = compute_target_grid(f32::NAN, 500.0, 8.0, 16.0);
    assert_eq!(invalid_nan.cols, MIN_COLS);
    assert_eq!(invalid_nan.rows, MIN_ROWS);
    assert_eq!(inverse_map_point(f32::NAN, 100.0, &tf), None);
}

#[test]
fn test_workspace_lifecycle_1a_and_named_json_persistence() {
    // Initial workspace receives default name "Workspace" with 1 tab.
    let (mut store, unnamed_ws, tab1) = WorkspaceStore::new_with_initial_unnamed();
    assert_eq!(store.workspaces().len(), 1);
    assert_eq!(store.tabs().len(), 1);
    assert_eq!(
        store.workspace(&unnamed_ws).unwrap().name.as_deref(),
        Some(DEFAULT_WORKSPACE_NAME)
    );

    // Add a second tab to the unnamed workspace; closing one must keep the unnamed workspace alive.
    let tab2 = store
        .create_tab(&unnamed_ws, Some("/tmp/scratch".into()))
        .unwrap();
    assert_eq!(
        store.workspace(&unnamed_ws).unwrap().tab_ids,
        vec![tab1.clone(), tab2.clone()]
    );

    let close_first = store.close_tab(&tab1).unwrap();
    assert_eq!(
        close_first,
        CloseTabOutcome::KeptWorkspace {
            workspace_id: unnamed_ws.clone(),
            next_tab_id: Some(tab2.clone()),
        }
    );
    assert!(store.workspace(&unnamed_ws).is_some());

    // Create two named workspaces; touch work_ws last so it becomes the most recently active fallback.
    let (empty_named_ws, empty_named_tab) =
        store.create_workspace(Some("Docs".into()), "#a6e3a1".into(), "book".into());
    let (work_ws, work_tab1) =
        store.create_workspace(Some("Work".into()), "#89b4fa".into(), "code".into());

    // Non-zero exit and SIGKILL (137) keep tab with ExitedAbnormal banner state.
    let abnormal_nonzero = store.on_tab_process_exit(&work_tab1, 2, None).unwrap();
    assert_eq!(abnormal_nonzero, None);
    assert_eq!(
        store.tab(&work_tab1).unwrap().exit_state,
        TabExitState::ExitedAbnormal {
            code: 2,
            signal: None,
        }
    );

    let abnormal_sigkill = store
        .on_tab_process_exit(&work_tab1, 137, Some("SIGKILL".into()))
        .unwrap();
    assert_eq!(abnormal_sigkill, None);
    assert_eq!(
        store.tab(&work_tab1).unwrap().exit_state,
        TabExitState::ExitedAbnormal {
            code: 137,
            signal: Some("SIGKILL".into()),
        }
    );

    // Metadata updates and RestartTab preserve cwd/custom_title and reset exit_state to Running.
    store.set_tab_title(&work_tab1, "claude".into()).unwrap();
    store
        .set_tab_custom_title(&work_tab1, Some("Agent 1".into()))
        .unwrap();
    store
        .set_tab_cwd(&work_tab1, Some("/Users/dev/project".into()))
        .unwrap();
    store.set_tab_attention(&work_tab1, true).unwrap();
    assert!(store.tab(&work_tab1).unwrap().attention);

    store.mark_tab_restarted(&work_tab1).unwrap();
    let restarted = store.tab(&work_tab1).unwrap();
    assert_eq!(restarted.exit_state, TabExitState::Running);
    assert_eq!(restarted.cwd.as_deref(), Some("/Users/dev/project"));
    assert_eq!(restarted.custom_title.as_deref(), Some("Agent 1"));
    assert!(!restarted.attention);

    // Clean exit 0 on the last tab of a named workspace keeps it alive with empty tab_ids (Decision 1A).
    let named_exit = store
        .on_tab_process_exit(&empty_named_tab, 0, None)
        .unwrap();
    assert_eq!(
        named_exit,
        Some(CloseTabOutcome::KeptWorkspace {
            workspace_id: empty_named_ws.clone(),
            next_tab_id: None,
        })
    );
    let empty_ws_ref = store.workspace(&empty_named_ws).unwrap();
    assert!(empty_ws_ref.tab_ids.is_empty());
    assert_eq!(empty_ws_ref.last_active_tab_id, None);

    // Add a second tab to Work and reorder tabs.
    let work_tab2 = store
        .create_tab(&work_ws, Some("/Users/dev/api".into()))
        .unwrap();
    store
        .set_tab_custom_title(&work_tab2, Some("API".into()))
        .unwrap();
    store.reorder_tab(&work_ws, &work_tab2, 0).unwrap();
    assert_eq!(
        store.workspace(&work_ws).unwrap().tab_ids,
        vec![work_tab2.clone(), work_tab1.clone()]
    );
    assert_eq!(
        store.reorder_tab(&work_ws, &work_tab2, 5),
        Err(StoreError::InvalidIndex)
    );
    assert_eq!(
        store.reorder_tab(&work_ws, "missing-tab", 0),
        Err(StoreError::TabNotFound("missing-tab".into()))
    );
    assert_eq!(
        store.reorder_tab("missing-ws", &work_tab2, 0),
        Err(StoreError::WorkspaceNotFound("missing-ws".into()))
    );

    // Clean exit 0 on the last tab of the unnamed workspace keeps it alive in 0-tab empty state (v2).
    let unnamed_exit = store.on_tab_process_exit(&tab2, 0, None).unwrap();
    assert_eq!(
        unnamed_exit,
        Some(CloseTabOutcome::KeptWorkspace {
            workspace_id: unnamed_ws.clone(),
            next_tab_id: None,
        })
    );
    let unnamed_ref = store.workspace(&unnamed_ws).unwrap();
    assert!(unnamed_ref.tab_ids.is_empty());
    assert_eq!(unnamed_ref.last_active_tab_id, None);
    assert!(store.tab(&tab2).is_none());

    // Create another default-named workspace -> deduplicated as "Workspace-1".
    let (temp_unnamed_ws, _temp_tab) =
        store.create_workspace(None, "#6c7086".into(), "terminal".into());
    assert_eq!(
        store.workspace(&temp_unnamed_ws).unwrap().name.as_deref(),
        Some("Workspace-1")
    );
    assert_eq!(store.workspaces().len(), 4);

    // Update named workspace metadata.
    store
        .update_workspace(
            &empty_named_ws,
            Some(Some("Notes".into())),
            Some("#f9e2af".into()),
            Some("notebook".into()),
        )
        .unwrap();
    assert_eq!(
        store.workspace(&empty_named_ws).unwrap().name.as_deref(),
        Some("Notes")
    );

    // Persist to a unique temp JSON file and reload.
    let tmp_dir = std::env::temp_dir().join(format!("dorat-ws-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let json_path = tmp_dir.join("workspaces.json");

    store.save_named_workspaces(&json_path).unwrap();

    // Ensure atomic write left no temporary sibling files behind.
    let entries: Vec<_> = std::fs::read_dir(&tmp_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(entries, vec!["workspaces.json".to_string()]);

    let loaded = WorkspaceStore::load_named_workspaces(&json_path).unwrap();

    // All 4 workspaces are named ("Workspace", "Notes", "Work", "Workspace-1").
    assert_eq!(loaded.workspaces().len(), 4);
    assert_eq!(
        loaded.workspace(&unnamed_ws).unwrap().name.as_deref(),
        Some(DEFAULT_WORKSPACE_NAME)
    );
    assert_eq!(
        loaded.workspace(&temp_unnamed_ws).unwrap().name.as_deref(),
        Some("Workspace-1")
    );

    // Empty named workspace "Notes" persists empty (no zombie tab created).
    let loaded_notes = loaded.workspace(&empty_named_ws).unwrap();
    assert_eq!(loaded_notes.name.as_deref(), Some("Notes"));
    assert_eq!(loaded_notes.color, "#f9e2af");
    assert_eq!(loaded_notes.icon, "notebook");
    assert!(loaded_notes.tab_ids.is_empty());

    // "Work" preserves exact reordered tab order, custom titles, and cwds.
    let loaded_work = loaded.workspace(&work_ws).unwrap();
    assert_eq!(loaded_work.name.as_deref(), Some("Work"));
    assert_eq!(
        loaded_work.tab_ids,
        vec![work_tab2.clone(), work_tab1.clone()]
    );
    let lt2 = loaded.tab(&work_tab2).unwrap();
    assert_eq!(lt2.custom_title.as_deref(), Some("API"));
    assert_eq!(lt2.cwd.as_deref(), Some("/Users/dev/api"));
    assert_eq!(lt2.exit_state, TabExitState::Running);

    let lt1 = loaded.tab(&work_tab1).unwrap();
    assert_eq!(lt1.custom_title.as_deref(), Some("Agent 1"));
    assert_eq!(lt1.cwd.as_deref(), Some("/Users/dev/project"));
    assert_eq!(lt1.exit_state, TabExitState::Running);

    // Closing the last tab of a solo unnamed workspace keeps it in 0-tab empty state.
    let mut solo = WorkspaceStore::new_empty();
    let (solo_ws, solo_tab) = solo.create_workspace(None, "#89b4fa".into(), "terminal".into());
    let solo_close = solo.close_tab(&solo_tab).unwrap();
    assert_eq!(
        solo_close,
        CloseTabOutcome::KeptWorkspace {
            workspace_id: solo_ws.clone(),
            next_tab_id: None,
        }
    );
    assert_eq!(solo.workspaces().len(), 1);
    assert!(solo.workspace(&solo_ws).unwrap().tab_ids.is_empty());

    // delete_workspace rejects non-empty workspaces with WorkspaceNotEmpty and preserves tabs.
    assert_eq!(
        store.delete_workspace(&work_ws),
        Err(StoreError::WorkspaceNotEmpty {
            workspace_id: work_ws.clone(),
            active_tabs: 2,
        })
    );
    assert!(store.workspace(&work_ws).is_some());

    // Once all tabs are closed, delete_workspace succeeds and returns empty Vec.
    store.close_tab(&work_tab2).unwrap();
    store.close_tab(&work_tab1).unwrap();
    let removed_ids = store.delete_workspace(&work_ws).unwrap();
    assert!(removed_ids.is_empty());
    assert!(store.workspace(&work_ws).is_none());

    // Promote an unnamed workspace to named via update_workspace; closing its last tab keeps it.
    let (promoted_ws, promoted_tab) = store.create_workspace(None, "#cba6f7".into(), "star".into());
    store
        .update_workspace(&promoted_ws, Some(Some("Promoted".into())), None, None)
        .unwrap();
    assert_eq!(
        store.close_tab(&promoted_tab).unwrap(),
        CloseTabOutcome::KeptWorkspace {
            workspace_id: promoted_ws.clone(),
            next_tab_id: None,
        }
    );
    assert!(store.workspace(&promoted_ws).is_some());

    // Demote a named workspace to unnamed via update_workspace(Some(None)); closing its last tab also keeps it empty.
    let demoted_tab = store.create_tab(&promoted_ws, None).unwrap();
    store
        .update_workspace(&promoted_ws, Some(None), None, None)
        .unwrap();
    assert_eq!(
        store.close_tab(&demoted_tab).unwrap(),
        CloseTabOutcome::KeptWorkspace {
            workspace_id: promoted_ws.clone(),
            next_tab_id: None,
        }
    );
    assert!(store.workspace(&promoted_ws).is_some());
    assert!(store.workspace(&promoted_ws).unwrap().tab_ids.is_empty());
    // Legacy save_named_workspaces still excludes explicitly unnamed (name: None) workspaces.
    store.save_named_workspaces(&json_path).unwrap();
    let reloaded_with_demoted = WorkspaceStore::load_named_workspaces(&json_path).unwrap();
    assert!(reloaded_with_demoted.workspace(&promoted_ws).is_none());
    // Deleting the now-empty unnamed workspace explicitly succeeds.
    assert!(store.delete_workspace(&promoted_ws).unwrap().is_empty());
    assert!(store.workspace(&promoted_ws).is_none());

    // Overwriting an existing JSON persistence file succeeds atomically with no leftover temp files.
    store.save_named_workspaces(&json_path).unwrap();
    let entries_after_overwrite: Vec<_> = std::fs::read_dir(&tmp_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(entries_after_overwrite, vec!["workspaces.json".to_string()]);
    let reloaded_after_delete = WorkspaceStore::load_named_workspaces(&json_path).unwrap();
    assert_eq!(reloaded_after_delete.workspaces().len(), 3);
    assert!(reloaded_after_delete.workspace(&unnamed_ws).is_some());
    assert!(reloaded_after_delete.workspace(&empty_named_ws).is_some());
    assert!(reloaded_after_delete.workspace(&temp_unnamed_ws).is_some());

    // Loading non-existent file returns empty store; corrupt JSON returns Err.
    let missing_loaded =
        WorkspaceStore::load_named_workspaces(&tmp_dir.join("does-not-exist.json")).unwrap();
    assert!(missing_loaded.workspaces().is_empty());

    let corrupt_path = tmp_dir.join("corrupt.json");
    std::fs::write(&corrupt_path, b"{not valid json").unwrap();
    assert!(WorkspaceStore::load_named_workspaces(&corrupt_path).is_err());

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_osc7_uri_decoding() {
    // Standard localhost and empty host with percent-encoding.
    assert_eq!(
        parse_osc7_uri_to_local_path("file://localhost/Users/a/my%20dir", None),
        Some(PathBuf::from("/Users/a/my dir"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file:///Users/a/my%20dir", None),
        Some(PathBuf::from("/Users/a/my dir"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("FILE://LOCALHOST/", None),
        Some(PathBuf::from("/"))
    );

    // Local hostname matching (exact, case-insensitive, short <-> FQDN, percent-encoded host).
    assert_eq!(
        parse_osc7_uri_to_local_path("file://myhost/home/me", Some("myhost")),
        Some(PathBuf::from("/home/me"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://MyHost/home/me", Some("myhost")),
        Some(PathBuf::from("/home/me"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://mymac/home/me", Some("mymac.local")),
        Some(PathBuf::from("/home/me"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://mymac.local/home/me", Some("mymac")),
        Some(PathBuf::from("/home/me"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://my%68ost/home/me", Some("myhost")),
        Some(PathBuf::from("/home/me"))
    );

    // Remote hostname rejected (including unknown local hostname and different FQDN domains).
    assert_eq!(
        parse_osc7_uri_to_local_path("file://remote-box/home/me", Some("myhost")),
        None
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://myhost/home/me", None),
        None
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://mymac.remote.example/home/me", Some("mymac.local")),
        None
    );

    // Windows drive paths normalized /C:/... -> C:\...
    assert_eq!(
        parse_osc7_uri_to_local_path("file:///C:/Users/a", None),
        Some(PathBuf::from(r"C:\Users\a"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://localhost/D:/work/my%20dir", None),
        Some(PathBuf::from(r"D:\work\my dir"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file:///C:/", None),
        Some(PathBuf::from(r"C:\"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file:///C:", None),
        Some(PathBuf::from(r"C:\"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://localhost/C%3A/Users/a", None),
        Some(PathBuf::from(r"C:\Users\a"))
    );

    // Bare absolute paths (POSIX and Windows).
    assert_eq!(
        parse_osc7_uri_to_local_path("/Users/a/project", None),
        Some(PathBuf::from("/Users/a/project"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path(r"C:\Users\a\project", None),
        Some(PathBuf::from(r"C:\Users\a\project"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("C:/Users/a/project", None),
        Some(PathBuf::from(r"C:\Users\a\project"))
    );

    // Multi-byte UTF-8, literal broken percent, `?`/`#` preserved, leading slash squeeze.
    assert_eq!(
        parse_osc7_uri_to_local_path("file://myhost/home/me/%ED%95%9C%EA%B8%80", Some("myhost")),
        Some(PathBuf::from("/home/me/한글"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://myhost/home/me/50%zz", Some("myhost")),
        Some(PathBuf::from("/home/me/50%zz"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://myhost/home/me/a?b#c", Some("myhost")),
        Some(PathBuf::from("/home/me/a?b#c"))
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://myhost///home//me", Some("myhost")),
        Some(PathBuf::from("/home//me"))
    );

    // MAC-address hostname (macOS Private Wi-Fi address).
    assert_eq!(
        parse_osc7_uri_to_local_path(
            "file://12:34:56:78:90:aa/home/me",
            Some("12:34:56:78:90:aa")
        ),
        Some(PathBuf::from("/home/me"))
    );

    // kitty-shell-cwd scheme does not percent-decode.
    assert_eq!(
        parse_osc7_uri_to_local_path("kitty-shell-cwd://myhost/home/me/a%20b", Some("myhost")),
        Some(PathBuf::from("/home/me/a%20b"))
    );

    // Reject invalid / dangerous inputs.
    assert_eq!(parse_osc7_uri_to_local_path("", Some("myhost")), None);
    assert_eq!(
        parse_osc7_uri_to_local_path("relative/path", Some("myhost")),
        None
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("http://localhost/home/me", Some("localhost")),
        None
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://myhost", Some("myhost")),
        None
    );
    assert_eq!(
        parse_osc7_uri_to_local_path("file://myhost/home/%00me", Some("myhost")),
        None
    );
    assert_eq!(parse_osc7_uri_to_local_path("/home/\0me", None), None);
    assert_eq!(
        parse_osc7_uri_to_local_path("file:///Users/%FF/bad-utf8", None),
        None
    );
    assert_eq!(parse_osc7_uri_to_local_path("C:relative", None), None);
}

#[test]
fn test_desktop_unscaled_viewport_and_target_grid() {
    // Normal desktop viewport (>= 80x25): exact floor cells, scale 1.0.
    let normal = compute_desktop_target_grid(1200.0, 800.0, 8.0, 16.0);
    assert_eq!(normal.cols, 150);
    assert_eq!(normal.rows, 50);
    assert_eq!(normal.scale, 1.0);

    // Narrow tall viewport (< 80 cols): cols clamped to 80, rows fit naturally, scale stays 1.0.
    let narrow = compute_desktop_target_grid(390.0, 700.0, 8.0, 16.0);
    assert_eq!(narrow.cols, MIN_COLS);
    assert_eq!(narrow.rows, 43);
    assert_eq!(narrow.scale, 1.0);

    // Wide short viewport (< 25 rows): rows clamped to 25, cols fit naturally, scale stays 1.0.
    let short_wide = compute_desktop_target_grid(1200.0, 300.0, 8.0, 16.0);
    assert_eq!(short_wide.cols, 150);
    assert_eq!(short_wide.rows, MIN_ROWS);
    assert_eq!(short_wide.scale, 1.0);

    // Tiny viewport (both axes < 80x25): clamped to 80x25, scale strictly 1.0 (never shrinks font).
    let tiny = compute_desktop_target_grid(400.0, 300.0, 8.0, 16.0);
    assert_eq!(tiny.cols, MIN_COLS);
    assert_eq!(tiny.rows, MIN_ROWS);
    assert_eq!(tiny.scale, 1.0);

    // Invalid/non-finite inputs fall back to 80x25 @ scale 1.0.
    for (vw, vh, cw, ch) in [
        (0.0, 500.0, 8.0, 16.0),
        (500.0, -10.0, 8.0, 16.0),
        (f32::NAN, 500.0, 8.0, 16.0),
        (f32::INFINITY, 500.0, 8.0, 16.0),
        (800.0, 600.0, 0.0, 16.0),
    ] {
        let g = compute_desktop_target_grid(vw, vh, cw, ch);
        assert_eq!(g.cols, MIN_COLS);
        assert_eq!(g.rows, MIN_ROWS);
        assert_eq!(g.scale, 1.0);
    }

    // ViewportTransform::unscaled always keeps scale=1.0, offset=(0,0) regardless of grid size.
    let tf = ViewportTransform::unscaled(160, 45, 8.0, 16.0);
    assert_eq!(tf.scale, 1.0);
    assert_eq!(tf.offset_x, 0.0);
    assert_eq!(tf.offset_y, 0.0);
    assert_eq!(tf.scaled_w, 1280.0);
    assert_eq!(tf.scaled_h, 720.0);
    assert_eq!(tf.cell_w, 8.0);
    assert_eq!(tf.cell_h, 16.0);
    assert_eq!(tf.cols, 160);
    assert_eq!(tf.rows, 45);
    assert_eq!(inverse_map_point(0.0, 0.0, &tf), Some((0, 0)));
    assert_eq!(inverse_map_point(1279.9, 719.9, &tf), Some((159, 44)));
    assert_eq!(inverse_map_point(1280.0, 0.0, &tf), None);

    // Invalid inputs to ViewportTransform::unscaled do not panic and remain scale=1.0.
    let tf_zero = ViewportTransform::unscaled(0, 25, 8.0, 16.0);
    assert_eq!(tf_zero.scale, 1.0);
    assert_eq!(tf_zero.scaled_w, 0.0);
    assert_eq!(tf_zero.scaled_h, 0.0);
    assert_eq!(inverse_map_point(0.0, 0.0, &tf_zero), None);

    let tf_nan = ViewportTransform::unscaled(80, 25, f32::NAN, -1.0);
    assert_eq!(tf_nan.scale, 1.0);
    assert_eq!(tf_nan.cell_w, 0.0);
    assert_eq!(tf_nan.cell_h, 0.0);
    assert_eq!(tf_nan.scaled_w, 0.0);
    assert_eq!(tf_nan.scaled_h, 0.0);
}

#[test]
fn test_workspace_icon_normalization_on_create_update_and_load() {
    let mut store = WorkspaceStore::new_empty();

    // Empty and unknown icons fall back to "terminal" on create.
    let (ws_empty, _) = store.create_workspace(Some("Alpha".into()), "#89b4fa".into(), "".into());
    assert_eq!(store.workspace(&ws_empty).unwrap().icon, "terminal");

    let (ws_unknown, _) =
        store.create_workspace(Some("Beta".into()), "#a6e3a1".into(), "nonexistent-slug".into());
    assert_eq!(store.workspace(&ws_unknown).unwrap().icon, "terminal");

    // Valid icon preserved on update; unknown icon falls back to "terminal".
    store
        .update_workspace(&ws_empty, None, None, Some("rocket".into()))
        .unwrap();
    assert_eq!(store.workspace(&ws_empty).unwrap().icon, "rocket");

    store
        .update_workspace(&ws_empty, None, None, Some("bogus".into()))
        .unwrap();
    assert_eq!(store.workspace(&ws_empty).unwrap().icon, "terminal");

    // Persisted JSON with legacy/unknown/missing icon fields normalizes cleanly on load.
    let tmp_dir = std::env::temp_dir().join(format!(
        "dorat-ws-icon-norm-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let json_path = tmp_dir.join("workspaces.json");
    std::fs::write(
        &json_path,
        r##"{
            "version": 1,
            "workspaces": [
                {"id": "ws-1", "name": "Valid", "color": "#89b4fa", "icon": "compass", "tabs": []},
                {"id": "ws-2", "name": "Legacy", "color": "#a6e3a1", "icon": "note", "tabs": []},
                {"id": "ws-3", "name": "Missing", "color": "#f9e2af", "tabs": []}
            ]
        }"##,
    )
    .unwrap();

    let loaded = WorkspaceStore::load_named_workspaces(&json_path).unwrap();
    assert_eq!(loaded.workspace("ws-1").unwrap().icon, "compass");
    assert_eq!(loaded.workspace("ws-2").unwrap().icon, "terminal");
    assert_eq!(loaded.workspace("ws-3").unwrap().icon, "terminal");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_empty_tab_title_after_agent_exit_restores_fallback_title() {
    let mut store = WorkspaceStore::new_empty();
    let (_ws, tab_id) = store.create_workspace(Some("Dev".into()), "#89b4fa".into(), "code".into());
    assert_eq!(store.tab(&tab_id).unwrap().display_title(), "Terminal");

    // 1. Coding agent (e.g. codex) sets a title, then clears it with empty OSC 0; on exit.
    //    With no CWD set, title falls back to "Terminal" (never empty).
    store
        .set_tab_title(&tab_id, "codex — thinking".into())
        .unwrap();
    assert_eq!(
        store.tab(&tab_id).unwrap().display_title(),
        "codex — thinking"
    );
    store.set_tab_title(&tab_id, String::new()).unwrap();
    assert_eq!(store.tab(&tab_id).unwrap().title, "Terminal");
    assert_eq!(store.tab(&tab_id).unwrap().display_title(), "Terminal");

    // 2. Whitespace / control-only titles also restore fallback cleanly.
    store
        .set_tab_cwd(&tab_id, Some("/Users/dfbb/Sites/apps/dorat/".into()))
        .unwrap();
    store.set_tab_title(&tab_id, "codex".into()).unwrap();
    assert_eq!(store.tab(&tab_id).unwrap().display_title(), "codex");
    store.set_tab_title(&tab_id, "  \x07\t ".into()).unwrap();
    assert_eq!(store.tab(&tab_id).unwrap().title, "dorat");
    assert_eq!(store.tab(&tab_id).unwrap().display_title(), "dorat");

    // 3. Defense-in-depth: TabMeta::display_title never returns empty even if raw title is blank.
    let blank_with_cwd = TabMeta {
        id: "t-blank".into(),
        workspace_id: "ws-1".into(),
        title: "   ".into(),
        initial_title: None,
        custom_title: None,
        cwd: Some(r"C:\work\my-agent\".into()),
        shell: None,
        exit_state: TabExitState::Running,
        attention: false,
        agent_status: TabAgentStatus::None,
        runtime_status: Default::default(),
        cols: 80,
        rows: 25,
    };
    assert_eq!(blank_with_cwd.display_title(), "my-agent");

    let blank_no_cwd = TabMeta {
        cwd: None,
        ..blank_with_cwd
    };
    assert_eq!(blank_no_cwd.display_title(), "Terminal");
}

#[test]
fn test_tab_agent_status_defaults_none_and_not_persisted() {
    let mut store = WorkspaceStore::new_empty();
    let (ws_id, tid) = store.create_workspace(
        Some("Agents".into()),
        "#89b4fa".into(),
        "robot".into(),
    );
    assert_eq!(store.tab(&tid).unwrap().agent_status, TabAgentStatus::None);

    // Returns Ok(true) only on actual state transitions.
    assert!(
        store
            .set_tab_agent_status(&tid, TabAgentStatus::Working)
            .unwrap()
    );
    assert_eq!(
        store.tab(&tid).unwrap().agent_status,
        TabAgentStatus::Working
    );
    assert!(
        !store
            .set_tab_agent_status(&tid, TabAgentStatus::Working)
            .unwrap()
    );
    assert!(
        store
            .set_tab_agent_status(&tid, TabAgentStatus::Blocked)
            .unwrap()
    );
    assert_eq!(
        store.tab(&tid).unwrap().agent_status,
        TabAgentStatus::Blocked
    );
    assert!(matches!(
        store.set_tab_agent_status("missing-tab", TabAgentStatus::Idle),
        Err(StoreError::TabNotFound(_))
    ));

    // Persisted state.json never stores transient agent_status; loaded tabs default to None.
    let tmp_dir = std::env::temp_dir().join(format!(
        "dorat-agent-status-persist-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let state_path = tmp_dir.join("state.json");

    store.save_all_state(&state_path, Some(&ws_id)).unwrap();
    let raw_json = std::fs::read_to_string(&state_path).unwrap();
    assert!(
        !raw_json.contains("agent_status"),
        "transient agent_status must not be persisted in state.json"
    );

    let (loaded_store, loaded_active) = WorkspaceStore::load_all_state(&state_path).unwrap();
    assert_eq!(loaded_active.as_deref(), Some(ws_id.as_str()));
    assert_eq!(
        loaded_store.tab(&tid).unwrap().agent_status,
        TabAgentStatus::None
    );

    // Restarting a tab clears transient agent_status back to None.
    store.mark_tab_restarted(&tid).unwrap();
    assert_eq!(store.tab(&tid).unwrap().agent_status, TabAgentStatus::None);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_display_title_strips_duplicate_agent_spinner_and_emoji_prefixes() {
    use dorat_core::workspace::sanitize_tab_display_title;

    assert_eq!(sanitize_tab_display_title("◐ Claude Code", false), "Claude Code");
    assert_eq!(sanitize_tab_display_title("✳ Claude Code", true), "Claude Code");
    assert_eq!(sanitize_tab_display_title("⠋ Thinking", true), "Thinking");
    assert_eq!(sanitize_tab_display_title("⠐ 🐋 Greeting", true), "Greeting");
    assert_eq!(sanitize_tab_display_title("✦ 🐋 Greeting", true), "Greeting");
    assert_eq!(sanitize_tab_display_title("✦ 🐋 Greeting", false), "🐋 Greeting");
    // Never collapses to empty when title is only a symbol.
    assert_eq!(sanitize_tab_display_title("✳", true), "✳");

    let mut tab = TabMeta {
        id: "t-agent".into(),
        workspace_id: "ws-1".into(),
        title: "⠐ 🐋 Greeting".into(),
        initial_title: None,
        custom_title: None,
        cwd: Some("/Users/dfbb/dorat".into()),
        shell: None,
        exit_state: TabExitState::Running,
        attention: false,
        agent_status: TabAgentStatus::Working,
        runtime_status: Default::default(),
        cols: 80,
        rows: 25,
    };
    assert_eq!(tab.display_title(), "Greeting");

    // Manual custom_title is never altered.
    tab.custom_title = Some("🐋 My Tab".into());
    assert_eq!(tab.display_title(), "🐋 My Tab");

    // Non-agent tabs keep ordinary status glyphs like ✓, while active agent tabs strip them.
    assert_eq!(
        sanitize_tab_display_title("✓ Build passed", false),
        "✓ Build passed"
    );
    assert_eq!(
        sanitize_tab_display_title("✓ Build passed", true),
        "Build passed"
    );
}

#[test]
fn test_user_home_dir_reexport_matches_module_fn_and_is_dir() {
    let from_root = dorat_core::user_home_dir();
    let from_mod = dorat_core::ipc_path::user_home_dir();
    assert_eq!(from_root, from_mod);
    if let Some(path) = from_root {
        assert!(path.is_dir(), "user_home_dir must only return an existing directory");
    }
}

#[test]
fn test_create_tab_uses_cwd_leaf_and_deduplicates_within_workspace() {
    let mut store = WorkspaceStore::new_empty();
    let (ws1, t1) = store.create_workspace_with_cwd(
        Some("Dev".into()),
        "#89b4fa".into(),
        "code".into(),
        Some("/Users/dev/dorat".into()),
    );
    let tab1 = store.tab(&t1).unwrap();
    assert_eq!(tab1.title, "dorat");
    assert_eq!(tab1.initial_title.as_deref(), Some("dorat"));
    assert_eq!(tab1.display_title(), "dorat");
    assert_eq!(tab1.cwd.as_deref(), Some("/Users/dev/dorat"));

    let t2 = store
        .create_tab(&ws1, Some("/Users/dev/dorat/".into()))
        .unwrap();
    let tab2 = store.tab(&t2).unwrap();
    assert_eq!(tab2.title, "dorat-1");
    assert_eq!(tab2.initial_title.as_deref(), Some("dorat-1"));
    assert_eq!(tab2.display_title(), "dorat-1");

    let t3 = store
        .create_tab(&ws1, Some("/Users/dev/dorat".into()))
        .unwrap();
    let tab3 = store.tab(&t3).unwrap();
    assert_eq!(tab3.title, "dorat-2");
    assert_eq!(tab3.initial_title.as_deref(), Some("dorat-2"));

    // Closing t2 frees "dorat-1" for reuse.
    store.close_tab(&t2).unwrap();
    let t2_reused = store
        .create_tab(&ws1, Some("/Users/dev/dorat".into()))
        .unwrap();
    assert_eq!(store.tab(&t2_reused).unwrap().title, "dorat-1");
    assert_eq!(
        store.tab(&t2_reused).unwrap().initial_title.as_deref(),
        Some("dorat-1")
    );

    // Deduplication is scoped per workspace.
    let (_ws2, ws2_t1) = store.create_workspace_with_cwd(
        Some("Other".into()),
        "#a6e3a1".into(),
        "terminal".into(),
        Some("/Users/dev/dorat".into()),
    );
    assert_eq!(store.tab(&ws2_t1).unwrap().title, "dorat");
    assert_eq!(
        store.tab(&ws2_t1).unwrap().initial_title.as_deref(),
        Some("dorat")
    );

    // Review Focus #5: temporary OSC title preserves initial_title reservation and restores it on clear,
    // even if CWD later changed.
    store.set_tab_title(&t1, "vim".into()).unwrap();
    let t4 = store
        .create_tab(&ws1, Some("/Users/dev/dorat".into()))
        .unwrap();
    assert_eq!(store.tab(&t4).unwrap().title, "dorat-3");
    assert_eq!(
        store.tab(&t4).unwrap().initial_title.as_deref(),
        Some("dorat-3")
    );

    store.set_tab_title(&t1, String::new()).unwrap();
    assert_eq!(store.tab(&t1).unwrap().title, "dorat");
    assert_eq!(store.tab(&t1).unwrap().display_title(), "dorat");

    store.set_tab_title(&t2_reused, "codex".into()).unwrap();
    store
        .set_tab_cwd(&t2_reused, Some("/tmp/other".into()))
        .unwrap();
    store.set_tab_title(&t2_reused, String::new()).unwrap();
    assert_eq!(store.tab(&t2_reused).unwrap().title, "dorat-1");
    assert_eq!(store.tab(&t2_reused).unwrap().display_title(), "dorat-1");

    // Review Focus #5 (custom rename release): custom_title locks display_title and frees "dorat".
    store
        .set_tab_custom_title(&t1, Some("api".into()))
        .unwrap();
    store.set_tab_title(&t1, "codex".into()).unwrap();
    assert_eq!(store.tab(&t1).unwrap().display_title(), "api");

    let t5 = store
        .create_tab(&ws1, Some("/Users/dev/dorat".into()))
        .unwrap();
    assert_eq!(store.tab(&t5).unwrap().title, "dorat");
    assert_eq!(
        store.tab(&t5).unwrap().initial_title.as_deref(),
        Some("dorat")
    );

    store.set_tab_custom_title(&t1, None).unwrap();
    assert_eq!(store.tab(&t1).unwrap().display_title(), "codex");
}

#[test]
fn test_initial_title_persists_and_loads_legacy_state_without_field() {
    let mut store = WorkspaceStore::new_empty();
    let (ws_id, _t1) = store.create_workspace_with_cwd(
        Some("Dev".into()),
        "#89b4fa".into(),
        "code".into(),
        Some("/Users/dev/dorat".into()),
    );
    let t2 = store
        .create_tab(&ws_id, Some("/Users/dev/dorat".into()))
        .unwrap();
    assert_eq!(store.tab(&t2).unwrap().initial_title.as_deref(), Some("dorat-1"));
    store.set_tab_title(&t2, "vim".into()).unwrap();
    store.set_tab_cwd(&t2, Some("/tmp/other".into())).unwrap();

    let tmp_dir = std::env::temp_dir().join(format!(
        "dorat-initial-title-persist-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let state_path = tmp_dir.join("state.json");

    store.save_all_state(&state_path, Some(&ws_id)).unwrap();
    let (mut loaded, loaded_active) = WorkspaceStore::load_all_state(&state_path).unwrap();
    assert_eq!(loaded_active.as_deref(), Some(ws_id.as_str()));
    let loaded_t2 = loaded.tab(&t2).unwrap();
    assert_eq!(loaded_t2.initial_title.as_deref(), Some("dorat-1"));
    assert_eq!(loaded_t2.title, "vim");
    loaded.set_tab_title(&t2, String::new()).unwrap();
    assert_eq!(loaded.tab(&t2).unwrap().title, "dorat-1");

    // Legacy state.json omitting `initial_title` loads with `initial_title: None` and preserves CWD fallback.
    let legacy_path = tmp_dir.join("legacy-state.json");
    std::fs::write(
        &legacy_path,
        r##"{
            "version": 2,
            "active_workspace_id": "ws-legacy",
            "workspaces": [{
                "id": "ws-legacy",
                "name": "Legacy",
                "color": "#89b4fa",
                "icon": "terminal",
                "last_active_tab_id": "tab-legacy-1",
                "tabs": [{
                    "id": "tab-legacy-1",
                    "title": "zsh",
                    "custom_title": null,
                    "cwd": "/Users/dev/legacy-repo",
                    "cols": 80,
                    "rows": 25
                }]
            }]
        }"##,
    )
    .unwrap();
    let (mut legacy_store, _) = WorkspaceStore::load_all_state(&legacy_path).unwrap();
    let legacy_tab = legacy_store.tab("tab-legacy-1").unwrap();
    assert_eq!(legacy_tab.initial_title, None);
    assert_eq!(legacy_tab.title, "zsh");
    legacy_store
        .set_tab_title("tab-legacy-1", String::new())
        .unwrap();
    assert_eq!(
        legacy_store.tab("tab-legacy-1").unwrap().title,
        "legacy-repo"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_workspace_default_name_and_collision_suffixes() {
    // Public export sanity checks
    assert_eq!(DEFAULT_WORKSPACE_NAME, "Workspace");
    assert_eq!(cwd_display_leaf("/Users/dev/dorat/"), Some("dorat"));
    assert_eq!(cwd_display_leaf("C:\\Users\\dev\\proj\\"), Some("proj"));
    assert_eq!(cwd_display_leaf("   "), None);

    // 1. Sequential default workspace creation deduplicates: Workspace, Workspace-1, Workspace-2, Workspace-3
    let mut store = WorkspaceStore::new_empty();
    let (ws0, _t0) = store.create_workspace(None, "#89b4fa".into(), "terminal".into());
    let (ws1, t1) = store.create_workspace(None, "#89b4fa".into(), "terminal".into());
    let (ws2, _t2) =
        store.create_workspace(Some("   ".into()), "#89b4fa".into(), "terminal".into());
    let ws3 = store.create_empty_workspace(None, None, None);

    assert_eq!(store.workspace(&ws0).unwrap().name.as_deref(), Some("Workspace"));
    assert_eq!(store.workspace(&ws1).unwrap().name.as_deref(), Some("Workspace-1"));
    assert_eq!(store.workspace(&ws2).unwrap().name.as_deref(), Some("Workspace-2"));
    assert_eq!(ws3.name.as_deref(), Some("Workspace-3"));

    // Deleting Workspace-1 frees the smallest gap for reuse.
    store.close_tab(&t1).unwrap();
    store.delete_workspace(&ws1).unwrap();
    let ws_reused = store.create_empty_workspace(None, None, None);
    assert_eq!(ws_reused.name.as_deref(), Some("Workspace-1"));

    // 2. Explicit custom name collisions also append -1, -2
    let (dev0, _) = store.create_workspace(Some("Dev".into()), "#a6e3a1".into(), "code".into());
    let (dev1, _) = store.create_workspace(Some("Dev".into()), "#a6e3a1".into(), "code".into());
    let dev2 = store.create_empty_workspace(Some("  Dev  ".into()), None, None);
    assert_eq!(store.workspace(&dev0).unwrap().name.as_deref(), Some("Dev"));
    assert_eq!(store.workspace(&dev1).unwrap().name.as_deref(), Some("Dev-1"));
    assert_eq!(dev2.name.as_deref(), Some("Dev-2"));

    // 3. Legacy persisted state with `name: None` occupies DEFAULT_WORKSPACE_NAME ("Workspace")
    let tmp_dir = std::env::temp_dir().join(format!(
        "dorat-legacy-ws-dedup-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let legacy_path = tmp_dir.join("state.json");
    std::fs::write(
        &legacy_path,
        r##"{
            "version": 2,
            "active_workspace_id": "ws-legacy-none",
            "workspaces": [{
                "id": "ws-legacy-none",
                "name": null,
                "color": "#89b4fa",
                "icon": "terminal",
                "last_active_tab_id": null,
                "tabs": []
            }]
        }"##,
    )
    .unwrap();

    let (mut legacy_store, _) = WorkspaceStore::load_all_state(&legacy_path).unwrap();
    assert_eq!(legacy_store.workspace("ws-legacy-none").unwrap().name, None);
    assert_eq!(
        legacy_store.allocate_unique_workspace_name(DEFAULT_WORKSPACE_NAME),
        "Workspace-1"
    );

    let (new_ws, _) =
        legacy_store.create_workspace(None, "#89b4fa".into(), "terminal".into());
    assert_eq!(
        legacy_store.workspace(&new_ws).unwrap().name.as_deref(),
        Some("Workspace-1")
    );
    let new_empty = legacy_store.create_empty_workspace(None, None, None);
    assert_eq!(new_empty.name.as_deref(), Some("Workspace-2"));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn test_create_tab_after_inserts_adjacent_to_source_tab() {
    let mut store = WorkspaceStore::new_empty();
    let (ws_id, t1) = store.create_workspace_with_cwd(
        Some("Work".into()),
        "#89b4fa".into(),
        "code".into(),
        Some("/tmp/alpha".into()),
    );
    let t2 = store.create_tab(&ws_id, Some("/tmp/beta".into())).unwrap();
    let t3 = store.create_tab(&ws_id, Some("/tmp/gamma".into())).unwrap();
    assert_eq!(
        store.workspace(&ws_id).unwrap().tab_ids,
        vec![t1.clone(), t2.clone(), t3.clone()]
    );

    // Insert immediately after t1 (index 0 -> index 1).
    let t_after_1 = store
        .create_tab_after(&ws_id, Some("/tmp/alpha".into()), Some(&t1))
        .unwrap();
    assert_eq!(
        store.workspace(&ws_id).unwrap().tab_ids,
        vec![t1.clone(), t_after_1.clone(), t2.clone(), t3.clone()]
    );
    assert_eq!(
        store.workspace(&ws_id).unwrap().last_active_tab_id.as_deref(),
        Some(t_after_1.as_str())
    );
    assert_eq!(store.tab(&t_after_1).unwrap().title, "alpha-1");
    let ordered_ids: Vec<String> = store.tabs().into_iter().map(|t| t.id).collect();
    assert_eq!(
        ordered_ids,
        vec![t1.clone(), t_after_1.clone(), t2.clone(), t3.clone()]
    );

    // Insert immediately after the last tab (t3) -> appends at end.
    let t_after_last = store
        .create_tab_after(&ws_id, None, Some(&t3))
        .unwrap();
    assert_eq!(
        store.workspace(&ws_id).unwrap().tab_ids,
        vec![
            t1.clone(),
            t_after_1.clone(),
            t2.clone(),
            t3.clone(),
            t_after_last.clone()
        ]
    );

    // Missing after_tab_id or tab from another workspace falls back to pushing to end.
    let (_other_ws, other_tab) =
        store.create_workspace(Some("Other".into()), "#a6e3a1".into(), "terminal".into());
    let t_missing_ref = store
        .create_tab_after(&ws_id, None, Some("nonexistent-tab"))
        .unwrap();
    let t_other_ws_ref = store
        .create_tab_after(&ws_id, None, Some(&other_tab))
        .unwrap();
    assert_eq!(
        store.workspace(&ws_id).unwrap().tab_ids,
        vec![
            t1.clone(),
            t_after_1.clone(),
            t2.clone(),
            t3.clone(),
            t_after_last.clone(),
            t_missing_ref,
            t_other_ws_ref
        ]
    );

    // Unknown workspace returns WorkspaceNotFound.
    assert_eq!(
        store.create_tab_after("missing-ws", None, Some(&t1)),
        Err(StoreError::WorkspaceNotFound("missing-ws".into()))
    );
}

#[test]
fn test_pane_runtime_task_state_serde_backward_compat_and_icon_priority() {
    use dorat_core::workspace::{PaneRuntimeStatus, ShellState, TabAgentStatus, TabStatusIcon, TaskState};

    // Legacy JSON without new fields deserializes cleanly.
    let legacy_json = r#"{
        "shell_state": "prompt",
        "foreground_process": "zsh",
        "foreground_pgid": 123,
        "output_bytes_per_sec": 0,
        "high_output": false,
        "last_exit_code": 0
    }"#;
    let rt: PaneRuntimeStatus = serde_json::from_str(legacy_json).unwrap();
    assert!(!rt.foreground_is_child);
    assert_eq!(rt.active_agent_name, None);
    assert_eq!(rt.task_state, TaskState::None);
    assert_eq!(rt.task_name, None);
    assert_eq!(rt.task_progress, None);

    // Icon priority: Agent > Task(Blocked) > Task(Error) > Task(Done) > HighOutput > Task(Working)|ShellRunning > ShellPrompt.
    let mut r = PaneRuntimeStatus {
        shell_state: ShellState::Prompt,
        high_output: true,
        task_state: TaskState::Blocked,
        ..Default::default()
    };
    assert_eq!(
        TabStatusIcon::resolve(TabAgentStatus::Working, &r),
        Some(TabStatusIcon::Agent(TabAgentStatus::Working))
    );
    assert_eq!(
        TabStatusIcon::resolve(TabAgentStatus::None, &r),
        Some(TabStatusIcon::Agent(TabAgentStatus::Blocked))
    );

    r.task_state = TaskState::Error;
    assert_eq!(
        TabStatusIcon::resolve(TabAgentStatus::None, &r),
        Some(TabStatusIcon::Agent(TabAgentStatus::Error))
    );

    r.task_state = TaskState::Done;
    assert_eq!(
        TabStatusIcon::resolve(TabAgentStatus::None, &r),
        Some(TabStatusIcon::Agent(TabAgentStatus::Done))
    );

    r.task_state = TaskState::Working;
    assert_eq!(
        TabStatusIcon::resolve(TabAgentStatus::None, &r),
        Some(TabStatusIcon::HighOutput)
    );

    r.high_output = false;
    assert_eq!(
        TabStatusIcon::resolve(TabAgentStatus::None, &r),
        Some(TabStatusIcon::ShellRunning)
    );

    r.task_state = TaskState::None;
    assert_eq!(
        TabStatusIcon::resolve(TabAgentStatus::None, &r),
        Some(TabStatusIcon::ShellPrompt)
    );
}

#[test]
fn test_create_tab_at_mark_restarted_and_tab_close_guard_info() {
    use dorat_core::config::ConfirmCloseTabMode;
    use dorat_core::workspace::{
        CloseTabGuardInfo, PaneRuntimeStatus, ShellState, TabAgentStatus, TabExitState, TabMeta,
        TaskState, tab_close_guard_info,
    };

    let mut store = WorkspaceStore::new_empty();
    let (ws_id, t1) =
        store.create_workspace(Some("Main".into()), "#89b4fa".into(), "terminal".into());
    let t2 = store.create_tab_at(&ws_id, None, Some(0)).unwrap();
    let t3 = store.create_tab_at(&ws_id, None, Some(99)).unwrap();
    let t4 = store.create_tab_at(&ws_id, None, None).unwrap();
    assert_eq!(
        store.workspace(&ws_id).unwrap().tab_ids,
        vec![t2.clone(), t1.clone(), t3.clone(), t4.clone()]
    );

    // mark_tab_restarted resets runtime_status too.
    store
        .set_tab_status(
            &t1,
            TabAgentStatus::Working,
            PaneRuntimeStatus {
                shell_state: ShellState::Running,
                foreground_process: Some("cargo".into()),
                foreground_is_child: true,
                active_agent_name: Some("Claude Code".into()),
                task_state: TaskState::Working,
                task_name: Some("Cargo".into()),
                ..Default::default()
            },
        )
        .unwrap();
    store.mark_tab_restarted(&t1).unwrap();
    let restarted = store.tab(&t1).unwrap();
    assert_eq!(restarted.agent_status, TabAgentStatus::None);
    assert_eq!(restarted.runtime_status, PaneRuntimeStatus::default());

    let make_meta = |exit_state: TabExitState,
                     agent_status: TabAgentStatus,
                     runtime_status: PaneRuntimeStatus| TabMeta {
        id: "t1".into(),
        workspace_id: "ws1".into(),
        title: "zsh".into(),
        initial_title: None,
        custom_title: None,
        cwd: Some("  /Users/dev/project  ".into()),
        shell: None,
        exit_state,
        attention: false,
        agent_status,
        runtime_status,
        cols: 80,
        rows: 25,
    };

    // Idle root shell ("zsh", foreground_is_child = false): NOT guarded under RunningProcess,
    // guarded as always_only under Always, never guarded under Never.
    let idle_shell = make_meta(
        TabExitState::Running,
        TabAgentStatus::None,
        PaneRuntimeStatus {
            shell_state: ShellState::Prompt,
            foreground_process: Some("zsh".into()),
            foreground_is_child: false,
            ..Default::default()
        },
    );
    assert_eq!(
        tab_close_guard_info(&idle_shell, ConfirmCloseTabMode::Never),
        None
    );
    assert_eq!(
        tab_close_guard_info(&idle_shell, ConfirmCloseTabMode::RunningProcess),
        None
    );
    assert_eq!(
        tab_close_guard_info(&idle_shell, ConfirmCloseTabMode::Always),
        Some(CloseTabGuardInfo {
            active_agent: None,
            program_name: None,
            has_running_command: false,
            cwd: Some("/Users/dev/project".into()),
            always_only: true,
        })
    );

    // Exited tab: not guarded under RunningProcess.
    let exited = make_meta(
        TabExitState::ExitedAbnormal {
            code: 1,
            signal: None,
        },
        TabAgentStatus::Working,
        PaneRuntimeStatus {
            foreground_process: Some("cargo".into()),
            foreground_is_child: true,
            ..Default::default()
        },
    );
    assert_eq!(
        tab_close_guard_info(&exited, ConfirmCloseTabMode::RunningProcess),
        None
    );

    // Running shell command without child process: has_running_command = true, program_name = None (never "zsh").
    let running_no_child = make_meta(
        TabExitState::Running,
        TabAgentStatus::None,
        PaneRuntimeStatus {
            shell_state: ShellState::Running,
            foreground_process: Some("zsh".into()),
            foreground_is_child: false,
            ..Default::default()
        },
    );
    assert_eq!(
        tab_close_guard_info(&running_no_child, ConfirmCloseTabMode::RunningProcess),
        Some(CloseTabGuardInfo {
            active_agent: None,
            program_name: None,
            has_running_command: true,
            cwd: Some("/Users/dev/project".into()),
            always_only: false,
        })
    );

    // Running child process ("ssh") even when shell_state == Prompt.
    let ssh_child = make_meta(
        TabExitState::Running,
        TabAgentStatus::None,
        PaneRuntimeStatus {
            shell_state: ShellState::Prompt,
            foreground_process: Some("ssh".into()),
            foreground_is_child: true,
            ..Default::default()
        },
    );
    assert_eq!(
        tab_close_guard_info(&ssh_child, ConfirmCloseTabMode::RunningProcess),
        Some(CloseTabGuardInfo {
            active_agent: None,
            program_name: Some("ssh".into()),
            has_running_command: true,
            cwd: Some("/Users/dev/project".into()),
            always_only: false,
        })
    );

    // Active Coding Agent (Working / Blocked / Idle) + child program.
    let active_agent = make_meta(
        TabExitState::Running,
        TabAgentStatus::Blocked,
        PaneRuntimeStatus {
            shell_state: ShellState::Prompt,
            foreground_process: Some("claude".into()),
            foreground_is_child: true,
            active_agent_name: Some("Claude Code".into()),
            ..Default::default()
        },
    );
    let info = tab_close_guard_info(&active_agent, ConfirmCloseTabMode::RunningProcess).unwrap();
    assert_eq!(
        info.active_agent,
        Some(("Claude Code".into(), TabAgentStatus::Blocked))
    );
    assert_eq!(info.program_name, Some("claude".into()));
    assert!(info.has_running_command);
    assert!(!info.always_only);

    // Active Coding Agent with Idle status & no active_agent_name falls back to "Coding Agent".
    let idle_agent = make_meta(
        TabExitState::Running,
        TabAgentStatus::Idle,
        PaneRuntimeStatus::default(),
    );
    let idle_agent_info =
        tab_close_guard_info(&idle_agent, ConfirmCloseTabMode::Always).unwrap();
    assert_eq!(
        idle_agent_info.active_agent,
        Some(("Coding Agent".into(), TabAgentStatus::Idle))
    );
    assert!(!idle_agent_info.always_only);

    // Done / Error agent is NOT guarded when shell is idle.
    let done_agent = make_meta(
        TabExitState::Running,
        TabAgentStatus::Done,
        PaneRuntimeStatus::default(),
    );
    assert_eq!(
        tab_close_guard_info(&done_agent, ConfirmCloseTabMode::RunningProcess),
        None
    );

    // Task fallback for program_name when foreground_is_child == false.
    let active_task = make_meta(
        TabExitState::Running,
        TabAgentStatus::None,
        PaneRuntimeStatus {
            shell_state: ShellState::Prompt,
            foreground_process: Some("zsh".into()),
            foreground_is_child: false,
            task_state: TaskState::Working,
            task_name: Some("Cargo".into()),
            ..Default::default()
        },
    );
    let task_info =
        tab_close_guard_info(&active_task, ConfirmCloseTabMode::RunningProcess).unwrap();
    assert_eq!(task_info.program_name, Some("Cargo".into()));
    assert!(task_info.has_running_command);
}

#[test]
fn test_move_tab_to_workspace_updates_source_target_and_empty_workspace() {
    let mut store = WorkspaceStore::new_empty();
    let (ws1, t1) = store.create_workspace_with_cwd(
        Some("Frontend".into()),
        "#89b4fa".into(),
        "code".into(),
        Some("/tmp/fe".into()),
    );
    let t2 = store.create_tab(&ws1, Some("/tmp/fe/app".into())).unwrap();
    let (ws2, t3) = store.create_workspace_with_cwd(
        Some("Backend".into()),
        "#a6e3a1".into(),
        "server".into(),
        Some("/tmp/be".into()),
    );

    // Same-workspace move is an idempotent no-op.
    assert_eq!(store.move_tab_to_workspace(&t2, &ws1), Ok(false));
    assert_eq!(
        store.workspace(&ws1).unwrap().tab_ids,
        vec![t1.clone(), t2.clone()]
    );

    // Error cases leave store untouched.
    assert_eq!(
        store.move_tab_to_workspace("missing-tab", &ws2),
        Err(StoreError::TabNotFound("missing-tab".into()))
    );
    assert_eq!(
        store.move_tab_to_workspace(&t2, "missing-ws"),
        Err(StoreError::WorkspaceNotFound("missing-ws".into()))
    );

    // Move active tab t2 from ws1 -> ws2: ws1 falls back to t1, ws2 appends t2 and marks it last_active.
    assert_eq!(store.move_tab_to_workspace(&t2, &ws2), Ok(true));
    assert_eq!(store.tab(&t2).unwrap().workspace_id, ws2);
    assert_eq!(store.workspace(&ws1).unwrap().tab_ids, vec![t1.clone()]);
    assert_eq!(
        store.workspace(&ws1).unwrap().last_active_tab_id,
        Some(t1.clone())
    );
    assert_eq!(
        store.workspace(&ws2).unwrap().tab_ids,
        vec![t3.clone(), t2.clone()]
    );
    assert_eq!(
        store.workspace(&ws2).unwrap().last_active_tab_id,
        Some(t2.clone())
    );

    // Move the last remaining tab t1 out of ws1 -> ws1 stays alive as a 0-tab empty workspace.
    assert_eq!(store.move_tab_to_workspace(&t1, &ws2), Ok(true));
    assert!(store.workspace(&ws1).unwrap().tab_ids.is_empty());
    assert_eq!(store.workspace(&ws1).unwrap().last_active_tab_id, None);
    assert_eq!(
        store.workspace(&ws2).unwrap().tab_ids,
        vec![t3, t2, t1.clone()]
    );
    assert_eq!(
        store.workspace(&ws2).unwrap().last_active_tab_id,
        Some(t1)
    );
}
