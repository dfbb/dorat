use std::collections::HashSet;

use dorat_core::icons::{
    DEFAULT_WORKSPACE_ICON_ID, STATUS_FRAMES_PER_STATE, STATUS_ICON_FRAME_COUNT,
    STATUS_STATE_COUNT, WORKSPACE_ICON_COUNT, WORKSPACE_ICONS, is_valid_workspace_icon,
    normalize_workspace_icon_id, pick_random_workspace_icon_id, random_workspace_icon_id,
    resolve_workspace_icon, status_icon_frame_index, workspace_icon_index,
};
use dorat_core::workspace::TabAgentStatus;

#[test]
fn test_workspace_icons_registry_integrity_and_fallbacks() {
    assert_eq!(WORKSPACE_ICON_COUNT, 64);
    assert_eq!(WORKSPACE_ICONS.len(), WORKSPACE_ICON_COUNT);
    assert_eq!(DEFAULT_WORKSPACE_ICON_ID, "terminal");
    assert_eq!(WORKSPACE_ICONS[0].id, DEFAULT_WORKSPACE_ICON_ID);
    assert_eq!(WORKSPACE_ICONS[63].id, "compass");

    let mut seen_ids = HashSet::with_capacity(WORKSPACE_ICON_COUNT);
    for (pos, icon) in WORKSPACE_ICONS.iter().enumerate() {
        assert_eq!(icon.index as usize, pos, "icon index must match array position");
        assert!(!icon.id.is_empty(), "icon id must be non-empty");
        assert!(!icon.label.is_empty(), "icon label must be non-empty");
        assert!(!icon.category.is_empty(), "icon category must be non-empty");
        assert!(
            seen_ids.insert(icon.id),
            "duplicate workspace icon id: {}",
            icon.id
        );

        assert!(is_valid_workspace_icon(icon.id));
        assert_eq!(resolve_workspace_icon(icon.id), icon);
        assert_eq!(normalize_workspace_icon_id(icon.id), icon.id);
        assert_eq!(workspace_icon_index(icon.id), icon.index);
    }
    assert_eq!(seen_ids.len(), 64);

    // Spot-check category boundaries.
    assert_eq!(resolve_workspace_icon("terminal").category, "Coding");
    assert_eq!(resolve_workspace_icon("server").index, 8);
    assert_eq!(resolve_workspace_icon("server").category, "Infra");
    assert_eq!(resolve_workspace_icon("robot").index, 16);
    assert_eq!(resolve_workspace_icon("robot").category, "AI & Data");
    assert_eq!(resolve_workspace_icon("folder").index, 24);
    assert_eq!(resolve_workspace_icon("folder").category, "Docs");
    assert_eq!(resolve_workspace_icon("palette").index, 32);
    assert_eq!(resolve_workspace_icon("palette").category, "Creative");
    assert_eq!(resolve_workspace_icon("chat").index, 40);
    assert_eq!(resolve_workspace_icon("chat").category, "Comms");
    assert_eq!(resolve_workspace_icon("briefcase").index, 48);
    assert_eq!(resolve_workspace_icon("briefcase").category, "Business");
    assert_eq!(resolve_workspace_icon("home").index, 56);
    assert_eq!(resolve_workspace_icon("home").category, "Focus");

    // Empty, whitespace, and unknown IDs fall back to index 0 ("terminal").
    for invalid in ["", "   ", "unknown", "Terminal", "note", "00-terminal"] {
        assert!(!is_valid_workspace_icon(invalid));
        assert_eq!(resolve_workspace_icon(invalid), &WORKSPACE_ICONS[0]);
        assert_eq!(normalize_workspace_icon_id(invalid), "terminal");
        assert_eq!(workspace_icon_index(invalid), 0);
    }

    // Trimmed valid slug still resolves cleanly via resolve/normalize helpers.
    assert_eq!(normalize_workspace_icon_id("  git-branch  "), "git-branch");
    assert_eq!(workspace_icon_index("  git-branch  "), 2);
}

#[test]
fn test_random_workspace_icon_selection_avoids_excluded_and_handles_full_set() {
    // Unconstrained draws always return valid preset icons and produce variety.
    let mut drawn = HashSet::new();
    for _ in 0..32 {
        let id = random_workspace_icon_id();
        assert!(is_valid_workspace_icon(id));
        drawn.insert(id);
    }
    assert!(
        drawn.len() >= 2,
        "random_workspace_icon_id should not always return a single constant icon"
    );

    // Excluding 63 of 64 icons deterministically yields the sole remaining unused icon.
    let exclude_63: Vec<&str> = WORKSPACE_ICONS.iter().skip(1).map(|m| m.id).collect();
    for _ in 0..8 {
        assert_eq!(pick_random_workspace_icon_id(&exclude_63), WORKSPACE_ICONS[0].id);
    }

    // Excluding "terminal" never picks "terminal".
    for _ in 0..16 {
        let picked = pick_random_workspace_icon_id(&["terminal"]);
        assert!(is_valid_workspace_icon(picked));
        assert_ne!(picked, "terminal");
    }

    // Excluding all 64 icons gracefully falls back to a valid preset icon.
    let all_64: Vec<&str> = WORKSPACE_ICONS.iter().map(|m| m.id).collect();
    assert!(is_valid_workspace_icon(pick_random_workspace_icon_id(&all_64)));
}

#[test]
fn test_status_icon_frame_index_mapping() {
    assert_eq!(STATUS_STATE_COUNT, 8);
    assert_eq!(STATUS_FRAMES_PER_STATE, 8);
    assert_eq!(STATUS_ICON_FRAME_COUNT, 64);

    for frame in 0..16u8 {
        assert_eq!(status_icon_frame_index(TabAgentStatus::None, frame), None);
    }

    let rows = [
        (TabAgentStatus::Working, 0u8),
        (TabAgentStatus::Done, 1u8),
        (TabAgentStatus::Error, 2u8),
        (TabAgentStatus::Blocked, 3u8),
        (TabAgentStatus::Idle, 4u8),
    ];
    for (status, row) in rows {
        for frame in 0..8u8 {
            assert_eq!(
                status_icon_frame_index(status, frame),
                Some(row * 8 + frame),
                "unexpected frame index for {status:?} frame {frame}"
            );
        }
        // Modulo 8 wrap check including u8::MAX.
        assert_eq!(status_icon_frame_index(status, 11), Some(row * 8 + 3));
        assert_eq!(status_icon_frame_index(status, u8::MAX), Some(row * 8 + 7));
    }
}
