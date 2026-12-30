use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use dorat_client::{
    ClientAction, ClientRuntime, ClipboardPayload, ContentAction,
    ContextMenuAction, Endpoint, FixedUrlResult, HitTarget, IconAtlasKind, KeyDownInput,
    KeyOutcome, LogicalLineCache, MinimumContrastPreset, ModalAction, PlatformChrome,
    PopoverAction, PopoverKind, PointerButtonEvent, RuntimeOp, SettingsCategory, SettingsFieldId,
    SettingsFields,
    TextFieldKeyResult, TextFieldState, ThemeFilter, TopBarMetrics, UiMetrics, ViewEffects,
    WindowCommand, WindowSessionView, build_scene_with_opts, build_search_url, match_at,
};
use dorat_core::config::{
    Config, ConfigPatch, DEFAULT_UI_FONT_SIZE, MAX_UI_FONT_SIZE, UrlClickMode,
    effective_scrollback_max_bytes,
};
use dorat_core::i18n::{Language, LanguagePreference, StrKey, t};
use dorat_core::icons::{UiIconId, WORKSPACE_ICONS, status_icon_frame_index};
use dorat_core::keybindings::{KeyActionId, KeyCode, KeyMods};
use dorat_core::protocol::{ClientControl, ClientKind, PROTOCOL_VERSION, ServerControl, WireFrame, encode_frame};
use dorat_core::remote_store::{load_or_create_fixed_url_identity, load_remembered_remote_url};
use dorat_core::theme::{derive_chrome_palette, resolve_theme_spec};
use dorat_core::workspace::{
    DEFAULT_WORKSPACE_NAME, TabAgentStatus, TabExitState, TabMeta, Workspace,
};
use dorat_vt::{
    KeyAction, KeyInput, Mods, MouseAction, MouseButton, MouseInput, Terminal, TerminalConfig,
    vt_build_id,
};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::protocol::Message;

fn click_rt_modal_action(rt: &ClientRuntime, win_w: f32, win_h: f32, target: ModalAction) {
    let prep = rt
        .prepare_scene(PlatformChrome::MacOs, win_w, win_h, 2.0, 8.0, 16.0, None, 0, None, true)
        .expect("scene for modal button click");
    let modal = prep.scene.chrome.modal.expect("modal must be open");
    let rect = modal
        .close_button
        .iter()
        .chain(modal.static_buttons.iter())
        .chain(modal.scroll_buttons.iter())
        .chain(
            modal
                .static_fields
                .iter()
                .chain(modal.scroll_fields.iter())
                .filter_map(|f| f.reveal_button.as_ref()),
        )
        .find(|b| b.target == target)
        .map(|b| b.rect)
        .unwrap_or_else(|| panic!("modal action {target:?} not found in scene"));
    let ev = PointerButtonEvent {
        x_pt: rect.x + rect.w * 0.5,
        y_pt: rect.y + rect.h * 0.5,
        button: MouseButton::Left,
        mods: Mods::default(),
        click_count: 1,
     clipboard_has_content: None };
    let _ = rt.pointer_down(ev);
    let _ = rt.pointer_up(ev);
}

fn make_tab(id: &str, ws_id: &str, title: &str) -> TabMeta {
    TabMeta {
        id: id.to_string(),
        workspace_id: ws_id.to_string(),
        title: title.to_string(),
        initial_title: None,
        custom_title: None,
        cwd: None,
        shell: None,
        exit_state: TabExitState::Running,
        attention: false,
        agent_status: TabAgentStatus::None,
        runtime_status: Default::default(),
        cols: 80,
        rows: 25,
    }
}

fn make_workspace(id: &str, name: Option<&str>, tabs: &[&str]) -> Workspace {
    Workspace {
        id: id.to_string(),
        name: name.map(str::to_string),
        color: "#89b4fa".to_string(),
        icon: "terminal".to_string(),
        tab_ids: tabs.iter().map(|s| (*s).to_string()).collect(),
        last_active_tab_id: tabs.first().map(|s| (*s).to_string()),
    }
}

fn make_view_with_state(
    initial_config: Config,
    workspaces: Vec<Workspace>,
    tabs: Vec<TabMeta>,
    initial_screen: &[u8],
) -> WindowSessionView {
    make_view_with_state_and_kind(
        ClientKind::LocalDesktop,
        initial_config,
        None,
        None,
        workspaces,
        tabs,
        initial_screen,
    )
}

fn make_view_with_state_and_kind(
    kind: ClientKind,
    mut initial_config: Config,
    remote_host: Option<String>,
    host_config: Option<dorat_core::protocol::RemoteHostConfig>,
    workspaces: Vec<Workspace>,
    tabs: Vec<TabMeta>,
    initial_screen: &[u8],
) -> WindowSessionView {
    // Pin English deterministically unless the caller explicitly picked a language
    // so existing English UI assertions pass reliably on non-English host locales.
    if initial_config.language == LanguagePreference::Auto {
        initial_config.language = LanguagePreference::Fixed(Language::En);
    }
    let mut view = WindowSessionView::new(kind, initial_config, true, remote_host);
    let first_tab_id = tabs.first().map(|t| t.id.clone());
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::Welcome {
                protocol_version: PROTOCOL_VERSION,
                vt_build_id: vt_build_id().to_string(),
                server_version: "0.2.0".to_string(),
                server_pid: 4242,
                server_instance_id: "inst-view".to_string(),
                resize_pull_scrollback: true,
                scrollback_max_bytes: 8 * 1024 * 1024,
                continuation_max_bytes: 65536,
                is_local: kind.is_local(),
                conpty_fallback: false,
                client_id: 1,
                search_url_template: None,
                auto_attached_tab_id: None,
                server_os: None,
                max_attachment_bytes: None,
                theme: None,
                host_config: host_config.map(Box::new),
            })
            .unwrap(),
        )
        .unwrap();
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces,
                tabs,
                tab_sizes: BTreeMap::new(),
                active_workspace_id: None,
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    if let Some(tid) = first_tab_id
        && !initial_screen.is_empty()
    {
        let _ = view
            .handle_server_frame(WireFrame::FormatterSync {
                tab_id: tid,
                sync_id: 1,
                seq: 1,
                cols: 80,
                rows: 25,
                data: Bytes::from(initial_screen.to_vec()),
            })
            .unwrap();
    }
    view
}

fn commit_config_ops(view: &mut WindowSessionView, eff: ViewEffects) -> ViewEffects {
    let mut merged = ViewEffects {
        outbound: eff.outbound,
        actions: eff.actions,
        runtime_ops: Vec::new(),
    };
    for op in eff.runtime_ops {
        if let RuntimeOp::CommitConfig(commit) = op {
            assert!(
                !merged
                    .actions
                    .iter()
                    .any(|a| matches!(a, ClientAction::ConfigChanged(_))),
                "settings save must not emit ConfigChanged before complete_config_commit"
            );
            merged.merge(view.complete_config_commit(*commit, Ok(())));
        } else {
            merged.runtime_ops.push(op);
        }
    }
    merged
}

fn press_key(
    view: &mut WindowSessionView,
    mods: KeyMods,
    key: KeyCode,
    is_macos: bool,
) -> (KeyOutcome, ViewEffects) {
    view.handle_key_down(KeyDownInput {
        mods,
        key: Some(key),
        is_macos,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: None,
     option_meta: None })
}

fn view_has_blocking_overlay(view: &mut WindowSessionView) -> bool {
    view.build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .is_ok_and(|s| {
            s.chrome.modal.is_some()
                || s.chrome.inline_tab_rename.is_some()
                || s.chrome.context_menu.is_some()
        })
}

fn runtime_has_open_modal(rt: &ClientRuntime) -> bool {
    rt.prepare_scene(
        PlatformChrome::MacOs,
        1024.0,
        680.0,
        2.0,
        8.0,
        16.0,
        None,
        0,
        None,
        true,
    )
    .is_some_and(|p| p.scene.chrome.modal.is_some())
}

fn key_consumed(view: &mut WindowSessionView, mods: KeyMods, key: KeyCode, is_macos: bool) -> (bool, ViewEffects) {
    let (outcome, eff) = press_key(view, mods, key, is_macos);
    (!matches!(outcome, KeyOutcome::PassThrough | KeyOutcome::TextInput), eff)
}

fn hit_commit(view: &mut WindowSessionView, target: HitTarget) -> ViewEffects {
    let eff = view.handle_hit_target(target);
    commit_config_ops(view, eff)
}

// ---------------------------------------------------------------------------
// (a) TextFieldState UTF-8 / selection / paste / password-mask / IME + ZERO PTY leak
// ---------------------------------------------------------------------------

#[test]
fn test_text_field_utf8_selection_masking_ime_and_zero_pty_leak() {
    // 1. Pure TextFieldState UTF-8 boundary, Shift selection, Cmd/Ctrl+A/C/V/X, scroll, mask, IME.
    let mut tf = TextFieldState::new("你好🦀ab");
    assert_eq!(tf.char_len(), 5);
    assert_eq!(tf.cursor, 5);

    tf.move_left(true);
    tf.move_left(true);
    assert_eq!(tf.selected_text().as_deref(), Some("ab"));
    assert_eq!(tf.copy().as_deref(), Some("ab"));
    assert_eq!(tf.cut().as_deref(), Some("ab"));
    assert_eq!(tf.text, "你好🦀");

    // Preedit -> cancel MUST leave committed text untouched.
    tf.set_preedit("ni");
    assert!(tf.has_preedit());
    assert_eq!(tf.text, "你好🦀");
    assert!(tf.clear_preedit());
    assert!(!tf.has_preedit());
    assert_eq!(tf.text, "你好🦀");

    // Preedit -> commit replaces preedit and inserts at cursor.
    tf.set_preedit("shi");
    tf.commit_text("世界");
    assert!(!tf.has_preedit());
    assert_eq!(tf.text, "你好🦀世界");

    // Horizontal scrolling when text exceeds narrow visible width.
    tf.ensure_cursor_visible(24.0, 7.0);
    assert!(tf.scroll_x > 0.0, "expected horizontal scroll offset > 0");

    // Password masking + reveal toggle + paste into masked field + copy blocked while masked.
    let mut pw = TextFieldState::new("secret123456").with_password(true);
    assert!(pw.is_masked());
    assert_eq!(pw.display_text(), "\u{2022}".repeat(12));
    pw.select_all();
    assert_eq!(pw.copy(), None, "copy must be blocked when password is masked");
    assert_eq!(pw.cut(), None, "cut must be blocked when password is masked");
    assert!(pw.paste("new-secret-9999\n"));
    assert_eq!(pw.text, "new-secret-9999");
    pw.toggle_reveal();
    assert!(!pw.is_masked());
    assert_eq!(pw.display_text(), "new-secret-9999");
    pw.select_all();
    assert_eq!(pw.copy().as_deref(), Some("new-secret-9999"));

    // Cmd+A via handle_key on macOS.
    let res = pw.handle_key(KeyMods::SUPER, KeyCode::Char('a'), true);
    assert_eq!(res, TextFieldKeyResult::Handled);
    assert_eq!(pw.selection_range(), Some((0, 15)));

    // 2. WindowSessionView seam: SettingsModal (remote.password) & InlineTabRename NEVER leak to PTY.
    let mut view = make_view_with_state(
        Config::default(),
        vec![make_workspace("ws-1", Some("Main"), &["tab-1"])],
        vec![make_tab("tab-1", "ws-1", "Shell")],
        b"PROMPT> ",
    );

    // Focus Settings -> Remote -> RemotePassword (masked password field!) and verify
    // preedit -> cancel, preedit -> commit, paste, and raw key/paste NEVER leak to PTY!
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Remote,
    )));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FocusSettingsField(
        SettingsFieldId::RemotePassword,
    )));
    assert!(view_has_blocking_overlay(&mut view));

    // Preedit -> cancel
    assert!(view.handle_text_preedit("mi"));
    assert!(view.clear_text_preedit());
    // Preedit -> commit
    assert!(view.handle_text_preedit("ma"));
    assert!(view.handle_text_commit("pass-"));
    // Paste secret into masked remote.password field
    let (att, paste_eff) = view.handle_clipboard_paste(
        ClipboardPayload::Text("super-secret-9999".to_string()),
        false,
    );
    assert!(att.is_none() && paste_eff.outbound.is_empty());
    // Copy while masked MUST return None (never expose secret)
    assert!(key_consumed(&mut view, KeyMods::SUPER, KeyCode::Char('a'), true).0);
    assert_eq!(view.handle_copy_request(), None);
    // Even key_down with raw KeyInput while modal is open MUST NOT emit PtyInput!
    let (modal_key_outcome, modal_key_eff) = view.handle_key_down(KeyDownInput {
        mods: KeyMods::NONE,
        key: Some(KeyCode::Char('a')),
        is_macos: true,
        is_key_equivalent: false,
        has_marked_text: false,
        physical_key: 0,
        key_input: Some(KeyInput {
            action: KeyAction::Press,
            key: 20,
            mods: Mods::default(),
            consumed_mods: Mods::default(),
            composing: false,
            utf8: "a".to_string(),
            unshifted_codepoint: 'a' as u32,
        }),
     option_meta: None });
    assert_eq!(modal_key_outcome, KeyOutcome::TextInput);
    assert!(modal_key_eff.outbound.is_empty());
    assert!(view_has_blocking_overlay(&mut view));

    // Save Settings emits CommitConfig with no premature ConfigChanged; completing applies in memory.
    let save_eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SaveSettings));
    assert!(
        save_eff
            .runtime_ops
            .iter()
            .any(|op| matches!(op, RuntimeOp::CommitConfig(_)))
    );
    let committed = commit_config_ops(&mut view, save_eff);
    assert!(committed.actions.iter().any(|a| matches!(
        a,
        ClientAction::ConfigChanged(cfg) if cfg.remote.password == "pass-super-secret-9999"
    )));
    assert_eq!(
        view.local_config.remote.password,
        "pass-super-secret-9999"
    );

    // Close Settings and test InlineTabRename preedit->cancel, preedit->commit, Enter -> RenameTab.
    assert!(key_consumed(&mut view, KeyMods::NONE, KeyCode::Escape, true).0);
    assert!(!view_has_blocking_overlay(&mut view));

    assert!(view.begin_inline_tab_rename("tab-1"));
    assert!(view_has_blocking_overlay(&mut view));
    // Preedit -> cancel
    assert!(view.handle_text_preedit("draft"));
    assert!(view.clear_text_preedit());
    // Preedit -> commit (replaces select-all initial title "Shell")
    assert!(view.handle_text_preedit("bu"));
    assert!(view.handle_text_commit("Build"));
    let (consumed, rename_eff) = key_consumed(&mut view, KeyMods::NONE, KeyCode::Enter, true);
    assert!(consumed);
    assert!(rename_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::RenameTab {
            ref tab_id,
            custom_title: Some(ref t),
        }) if tab_id == "tab-1" && t == "Build"
    )));
    assert!(
        !rename_eff
            .outbound
            .iter()
            .any(|f| matches!(f, WireFrame::PtyInput { .. })),
        "inline rename MUST NEVER leak bytes to PTY"
    );
}

// ---------------------------------------------------------------------------
// (b) 6pt 296x221pt modal clamping, sidebar collapse, modal scroll, & InlineTabRename ime_cursor_rect
// ---------------------------------------------------------------------------

#[test]
fn test_modals_clamp_6pt_window_scroll_routing_and_inline_tab_rename_ime_rect() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Dev"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "Shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: None,
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();

    // 1. SettingsModal at tiny 6pt minimum window (296 x 221 pt)
    let _ = view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Keybindings)));
    let scene_tiny = view
        .build_scene(PlatformChrome::MacOs, 296.0, 221.0, 3.6, 7.0, Some("背景不应显示"))
        .unwrap();
    let modal_tiny = scene_tiny.chrome.modal.as_ref().expect("settings modal");
    assert!(modal_tiny.modal_rect.w <= 296.0 - 24.0 + 0.01);
    assert!(modal_tiny.modal_rect.h <= 221.0 - 24.0 + 0.01);
    assert!(modal_tiny.modal_rect.x >= 0.0 && modal_tiny.modal_rect.right() <= 296.0);
    assert!(modal_tiny.modal_rect.y >= 0.0 && modal_tiny.modal_rect.bottom() <= 221.0);
    assert!(
        modal_tiny.sidebar_rect.is_none(),
        "Settings sidebar must collapse to top tabs below 560pt"
    );

    // ScrollPanel emits an OverlayLayer with explicit clip_rect strictly inside modal_rect.
    let scroll_layer = scene_tiny
        .overlay_layers
        .iter()
        .find(|l| l.clip_rect.is_some())
        .expect("scrollable modal must emit scissored OverlayLayer");
    let clip = scroll_layer.clip_rect.unwrap();
    assert!(clip.w > 0.0 && clip.h > 0.0);
    assert!(clip.x >= modal_tiny.modal_rect.x && clip.right() <= modal_tiny.modal_rect.right() + 0.01);
    assert!(clip.y >= modal_tiny.modal_rect.y && clip.bottom() <= modal_tiny.modal_rect.bottom() + 0.01);

    // Wheel scroll inside Settings modal updates scroll_y cleanly!
    let cx = modal_tiny.modal_rect.x + modal_tiny.modal_rect.w * 0.5;
    let cy = modal_tiny.modal_rect.y + modal_tiny.modal_rect.h * 0.5;
    assert!(view.handle_modal_scroll(cx, cy, 48.0));
    let scene_scrolled = view
        .build_scene(PlatformChrome::MacOs, 296.0, 221.0, 3.6, 7.0, None)
        .unwrap();
    assert!(
        scene_scrolled.chrome.modal.as_ref().unwrap().scroll_y > 0.0,
        "handle_modal_scroll must advance scroll_y"
    );

    // 2. SettingsModal at wide window (900 x 640 pt) displays sidebar with UI icons
    let scene_wide = view
        .build_scene(PlatformChrome::MacOs, 900.0, 640.0, 8.0, 16.0, None)
        .unwrap();
    assert!(scene_wide.chrome.modal.as_ref().unwrap().sidebar_rect.is_some());
    let ui_sidebar_icons = scene_wide
        .overlay_layers
        .iter()
        .flat_map(|l| l.icons.iter())
        .filter(|i| i.atlas == IconAtlasKind::Ui)
        .count();
    assert!(ui_sidebar_icons >= 6, "Settings sidebar must use IconAtlasKind::Ui icons");

    // 3. ThemeBrowserModal strictly clamps inside 296 x 221 pt, scrolls cleanly, AND still
    //    exposes all 3 target mode buttons (Single / Light / Dark) on a second compact row!
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenThemeBrowser));
    let theme_scene = view
        .build_scene(PlatformChrome::MacOs, 296.0, 221.0, 3.6, 7.0, None)
        .unwrap();
    let theme_modal = theme_scene.chrome.modal.as_ref().expect("theme browser modal");
    assert!(theme_modal.modal_rect.w <= 296.0 - 24.0 + 0.01);
    assert!(theme_modal.modal_rect.h <= 221.0 - 24.0 + 0.01);
    assert!(theme_modal.modal_rect.right() <= 296.0 && theme_modal.modal_rect.bottom() <= 221.0);
    assert!(theme_scene.overlay_layers.iter().any(|l| l.clip_rect.is_some()));
    for expected_filter in [ThemeFilter::All, ThemeFilter::Dark, ThemeFilter::Light] {
        let btn = theme_modal
            .static_buttons
            .iter()
            .find(|b| b.target == ModalAction::ThemeBrowserSetFilter(expected_filter))
            .unwrap_or_else(|| {
                panic!("compact ThemeBrowser must include filter button {expected_filter:?}")
            });
        assert!(btn.rect.w > 0.0 && btn.rect.h > 0.0);
        assert!(
            btn.rect.x >= theme_modal.modal_rect.x
                && btn.rect.right() <= theme_modal.modal_rect.right() + 0.01
                && btn.rect.y >= theme_modal.modal_rect.y
                && btn.rect.bottom() <= theme_modal.modal_rect.bottom() + 0.01,
            "filter button {expected_filter:?} must fit inside compact modal_rect"
        );
    }

    // 4. Topbar InlineTabRename emits valid ime_cursor_rect inside topbar pill (`y < 36pt`)
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::ThemeBrowserCancel));
    assert!(view.begin_inline_tab_rename("t1"));
    let rename_scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, Some("ignored-term-preedit"))
        .unwrap();
    let ime_rect = rename_scene
        .ime_cursor_rect
        .expect("InlineTabRename must populate SceneFrame.ime_cursor_rect");
    let tab_rect = rename_scene.chrome.tabs[0].rect;
    assert!(ime_rect.y < 36.0, "InlineTabRename ime_cursor_rect must be in topbar (< 36pt), got {ime_rect:?}");
    assert!(ime_rect.x >= tab_rect.x && ime_rect.x <= tab_rect.right());
    assert!(ime_rect.y >= tab_rect.y && ime_rect.bottom() <= tab_rect.bottom());
}

// ---------------------------------------------------------------------------
// (c) FontBrowser click-preview emits SetFontPreview WITHOUT ResizeTab, Cancel restores, Confirm saves
// ---------------------------------------------------------------------------

#[test]
fn test_font_browser_click_preview_no_resize_cancel_restores_and_confirm_saves() {
    let initial_cfg = Config {
        font_family: "Menlo".to_string(),
        ..Config::default()
    };
    let mut view = make_view_with_state(
        initial_cfg,
        vec![make_workspace("ws1", Some("Work"), &["t1"])],
        vec![make_tab("t1", "ws1", "Shell")],
        b"READY",
    );

    // Open Settings -> FontBrowser -> emits RequestFontList.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let open_eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenFontBrowser));
    assert!(open_eff.actions.contains(&ClientAction::RequestFontList));

    view.set_available_fonts(vec![
        "Menlo".to_string(),
        "JetBrains Mono".to_string(),
        "Fira Code".to_string(),
    ]);

    // Click-only preview: emits SetFontPreview(Some("JetBrains Mono")) with ZERO ResizeTab!
    let preview_eff = view.handle_hit_target(HitTarget::ModalItem(
        ModalAction::FontBrowserSelectPreview("JetBrains Mono".to_string()),
    ));
    assert!(preview_eff.actions.contains(&ClientAction::SetFontPreview(Some(
        "JetBrains Mono".to_string()
    ))));
    assert!(
        !preview_eff
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::ConfigChanged(_))),
        "preview must not commit ConfigChanged yet"
    );
    assert!(
        !preview_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::ResizeTab { .. })
        )),
        "FontBrowser click preview MUST NOT send ResizeTab"
    );

    // Cancel emits SetFontPreview(None) and preserves original font.
    let cancel_eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FontBrowserCancel));
    assert!(cancel_eff.actions.contains(&ClientAction::SetFontPreview(None)));
    assert_eq!(view.local_config.font_family, "Menlo");

    // Re-open, select "Fira Code", Confirm -> emits CommitConfig & ConfigChanged after commit!
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenFontBrowser));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FontBrowserSelectPreview(
        "Fira Code".to_string(),
    )));
    let confirm_eff = hit_commit(&mut view, HitTarget::ModalItem(ModalAction::FontBrowserConfirm));
    assert!(confirm_eff.actions.contains(&ClientAction::SetFontPreview(None)));
    assert!(confirm_eff.actions.iter().any(|a| matches!(
        a,
        ClientAction::ConfigChanged(cfg) if cfg.font_family == "Fira Code"
    )));
    assert_eq!(view.local_config.font_family, "Fira Code");

    // ThemeBrowser live preview -> direct single theme selection -> Confirm commits.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenThemeBrowser));
    let _ = view.handle_hit_target(HitTarget::ModalItem(
        ModalAction::ThemeBrowserSelectPreview("Dracula".to_string()),
    ));
    let _ = hit_commit(&mut view, HitTarget::ModalItem(ModalAction::ThemeBrowserConfirm));
    assert_eq!(view.local_config.theme, "Dracula");
}

// ---------------------------------------------------------------------------
// (d) Workspace delete guard: non-empty -> Notice, empty -> ConfirmDeleteWorkspace (Cancel vs Confirm)
// ---------------------------------------------------------------------------

#[test]
fn test_workspace_delete_guard_confirm_modal_and_empty_workspace_behavior() {
    let mut view = make_view_with_state(
        Config::default(),
        vec![
            make_workspace("ws-busy", Some("Busy"), &["t1"]),
            make_workspace("ws-empty", Some("Empty"), &[]),
        ],
        vec![make_tab("t1", "ws-busy", "Shell")],
        b"OK",
    );

    // 1. Delete on non-empty workspace -> opens Notice modal, sends NO DeleteWorkspace!
    let busy_eff = view.handle_hit_target(HitTarget::PopoverItem(
        PopoverAction::DeleteWorkspaceRequest("ws-busy".to_string()),
    ));
    let scene_notice = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let notice = scene_notice.chrome.modal.as_ref().expect("Notice modal");
    assert_eq!(notice.title, "Cannot Delete Workspace");
    assert!(!busy_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::DeleteWorkspace { .. })
    )));

    // Dismiss notice
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::DismissNotice));

    // 2. Delete on empty workspace -> opens ConfirmDeleteWorkspace modal; Cancel sends NO DeleteWorkspace!
    let _ = view.handle_hit_target(HitTarget::PopoverItem(
        PopoverAction::DeleteWorkspaceRequest("ws-empty".to_string()),
    ));
    let scene_confirm = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let confirm = scene_confirm
        .chrome
        .modal
        .as_ref()
        .expect("ConfirmDeleteWorkspace modal");
    assert_eq!(confirm.title, "Delete Workspace");
    let cancel_eff =
        view.handle_hit_target(HitTarget::ModalItem(ModalAction::DeleteWorkspaceCancel));
    assert!(
        !cancel_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::DeleteWorkspace { .. })
        )),
        "Cancel must preserve empty workspace"
    );

    // 3. Confirm sends ClientControl::DeleteWorkspace!
    let _ = view.handle_hit_target(HitTarget::PopoverItem(
        PopoverAction::DeleteWorkspaceRequest("ws-empty".to_string()),
    ));
    let del_eff = view.handle_hit_target(HitTarget::ModalItem(
        ModalAction::DeleteWorkspaceConfirm("ws-empty".to_string()),
    ));
    assert!(
        del_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::DeleteWorkspace { ref workspace_id }) if workspace_id == "ws-empty"
        )),
        "Confirm must emit ClientControl::DeleteWorkspace"
    );

    // 4. Empty workspaces snapshot must NEVER emit ClientAction::CloseWindow, and
    //    workspace_not_empty server error opens Notice modal.
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws-a", None, &[])],
                tabs: vec![],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: None,
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    let empty_eff = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![],
                tabs: vec![],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: None,
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    assert!(
        !empty_eff.actions.contains(&ClientAction::CloseWindow),
        "empty workspaces snapshot must never close window"
    );

    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::Error {
                code: "workspace_not_empty".to_string(),
                message: "Close all tabs first".to_string(),
            })
            .unwrap(),
        )
        .unwrap();
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    assert!(
        scene
            .chrome
            .modal
            .is_some_and(|m| m.static_labels.iter().any(|l| l.text.contains("Close all tabs first")))
    );
}

// ---------------------------------------------------------------------------
// (e) First StateSnapshot honors active_workspace_id without waking wrong tab; later snapshots keep local focus
// ---------------------------------------------------------------------------

#[test]
fn test_first_state_snapshot_honors_active_workspace_id_and_scrollback_sync() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);

    // First StateSnapshot persists active_workspace_id = "ws2".
    let first_eff = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![
                    make_workspace("ws1", Some("First"), &["tab1"]),
                    make_workspace("ws2", Some("Second"), &["tab2"]),
                ],
                tabs: vec![
                    make_tab("tab1", "ws1", "One"),
                    make_tab("tab2", "ws2", "Two"),
                ],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws2".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();

    assert_eq!(view.viewed_workspace_id.as_deref(), Some("ws2"));
    assert_eq!(view.viewed_tab_id.as_deref(), Some("tab2"));
    assert!(first_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::AttachTab { ref tab_id, .. }) if tab_id == "tab2"
    )));
    assert!(
        !first_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::AttachTab { ref tab_id, .. }) if tab_id == "tab1"
        )),
        "first snapshot must NOT wake/attach tab1 from non-active workspace ws1"
    );

    // Deliver FormatterSync for "tab2" so the attached tab has a live replica (normal steady state).
    let sync_eff = view
        .handle_server_frame(WireFrame::FormatterSync {
            tab_id: "tab2".to_string(),
            sync_id: 1,
            seq: 1,
            cols: 80,
            rows: 25,
            data: Bytes::from_static(b"TAB2\r\n"),
        })
        .unwrap();
    assert!(sync_eff.outbound.is_empty());

    // Subsequent snapshot with active_workspace_id = "ws1" MUST preserve local window's focus on "ws2"!
    let second_eff = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![
                    make_workspace("ws1", Some("First"), &["tab1"]),
                    make_workspace("ws2", Some("Second"), &["tab2"]),
                ],
                tabs: vec![
                    make_tab("tab1", "ws1", "One"),
                    make_tab("tab2", "ws2", "Two"),
                ],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    assert_eq!(view.viewed_workspace_id.as_deref(), Some("ws2"));
    assert_eq!(view.viewed_tab_id.as_deref(), Some("tab2"));
    assert!(second_eff.outbound.is_empty());

    // reload_local_config synchronizes scrollback_max_bytes via effective_scrollback_max_bytes!
    let mut big_cfg = Config {
        scrollback_max_bytes: 2 * 1024 * 1024,
        ..Config::default()
    };
    big_cfg.history.screen_max_lines = 20_000; // 20 MiB > 2 MiB
    assert!(view.reload_local_config(big_cfg.clone()));
    assert_eq!(
        view.scrollback_max_bytes,
        effective_scrollback_max_bytes(&big_cfg)
    );
    assert_eq!(view.scrollback_max_bytes, 20_000 * 1024);
}

// ---------------------------------------------------------------------------
// (f) ContextMenu Search RFC 3986 encoding + scheme allowlist + right-click trigger
// ---------------------------------------------------------------------------

#[test]
fn test_context_menu_search_rfc3986_and_scheme_allowlist() {
    // 1. RFC 3986 encoding, whitespace/newline collapsing, 2048B truncation, scheme validation.
    let url = build_search_url(
        "https://www.google.com/search?q={query}",
        "  rust\n\tasync & tokio=1  中文  ",
    )
    .expect("valid search URL");
    assert_eq!(
        url,
        "https://www.google.com/search?q=rust%20async%20%26%20tokio%3D1%20%E4%B8%AD%E6%96%87"
    );

    // Rejects non-http(s) templates and malformed templates.
    assert!(build_search_url("javascript:alert('{query}')", "hello").is_none());
    assert!(build_search_url("file:///etc/passwd?q={query}", "hello").is_none());
    assert!(build_search_url("https://example.com/search", "hello").is_none());
    assert!(build_search_url("https://example.com/search?q={query}", "   \n\t ").is_none());

    // Safe UTF-8 truncation at <= 2048 bytes.
    let long_cjk = "汉".repeat(1200); // 3600 UTF-8 bytes
    let long_url = build_search_url("https://example.com/?q={query}", &long_cjk).unwrap();
    assert!(long_url.starts_with("https://example.com/?q="));
    assert!(long_url.len() < 2048 * 3 + 64);

    // 2. Right-click on selected text opens context menu -> Search emits OpenExternalUrl.
    let mut view = make_view_with_state(
        Config::default(),
        vec![make_workspace("ws1", Some("Work"), &["t1"])],
        vec![make_tab("t1", "ws1", "Shell")],
        b"dorat v2 search",
    );
    // Drag select "dorat v2" (cols 0..7 on row 0) via encode_mouse_with_effects.
    let press = MouseInput {
        action: MouseAction::Press,
        button: Some(MouseButton::Left),
        mods: Mods::default(),
        x_px: 2.0,
        y_px: 4.0,
        screen_w_px: 640,
        screen_h_px: 400,
        cell_w_px: 8,
        cell_h_px: 16,
        any_button_pressed: true,
    };
    let drag = MouseInput {
        action: MouseAction::Motion,
        button: None,
        x_px: 60.0,
        ..press
    };
    let release = MouseInput {
        action: MouseAction::Release,
        button: Some(MouseButton::Left),
        x_px: 60.0,
        any_button_pressed: false,
        ..press
    };
    for ev in [press, drag, release] {
        let eff = view.encode_mouse_with_effects(ev, (640.0, 400.0), (8.0, 16.0));
        assert!(!eff.outbound.iter().any(|f| matches!(f, WireFrame::PtyInput { .. })));
    }

    // Right-click opens context menu via pointer_down_at.
    let pre_scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let vp = pre_scene.chrome.terminal_viewport;
    let (_, rclick_eff) = view.pointer_down_at(
        PointerButtonEvent {
            x_pt: vp.x + 24.0,
            y_pt: vp.y + 6.0,
            button: MouseButton::Right,
            mods: Mods::default(),
            click_count: 1,
            clipboard_has_content: None,
        },
        std::time::Instant::now(),
    );
    assert!(!rclick_eff.outbound.iter().any(|f| matches!(f, WireFrame::PtyInput { .. })));
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let menu = scene
        .chrome
        .context_menu
        .as_ref()
        .expect("selection right-click must open ContextMenu");
    assert_eq!(menu.items.len(), 3);
    assert_eq!(menu.items[0].action, ContextMenuAction::Copy);
    assert!(menu.items[0].enabled);
    assert_eq!(menu.items[1].action, ContextMenuAction::Paste);
    assert!(!menu.items[1].enabled, "default empty clipboard must gray out Paste");
    assert_eq!(menu.items[2].action, ContextMenuAction::Search);
    assert!(menu.items[2].enabled);

    // Click Search item -> emits OpenExternalUrl!
    let search_eff = view.handle_hit_target(HitTarget::ContextMenuItem(ContextMenuAction::Search));
    assert!(
        search_eff.actions.iter().any(|a| matches!(
            a,
            ClientAction::OpenExternalUrl(u) if u == "https://www.google.com/search?q=dorat%20v2"
        )),
        "expected RFC 3986 encoded search URL action, got: {:?}",
        search_eff.actions
    );
}

#[test]
fn test_terminal_right_click_paste_empty_vs_non_empty_and_keyboard_nav() {
    use dorat_client::{ClipboardPayload, KeyDownInput, PointerButtonEvent, PointerCapture};
    use dorat_core::keybindings::{KeyCode, KeyMods};

    let mut view = make_view_with_state(
        Config::default(),
        vec![make_workspace("ws1", Some("Work"), &["t1"])],
        vec![make_tab("t1", "ws1", "Shell")],
        b"dorat paste menu test",
    );
    let t0 = std::time::Instant::now();
    let scene0 = view
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let vp = scene0.chrome.terminal_viewport;
    let rx = vp.x + 24.0;
    let ry = vp.y + 20.0;
    let rclick_ev = PointerButtonEvent {
        x_pt: rx,
        y_pt: ry,
        button: MouseButton::Right,
        mods: Mods::default(),
        click_count: 1,
     clipboard_has_content: None };

    // 1. No selection + empty clipboard -> opens menu with single disabled (grayed out) Paste item.
    let (dir, _) = view.pointer_down_at(
        PointerButtonEvent {
            clipboard_has_content: Some(false),
            ..rclick_ev
        },
        t0,
    );
    assert_eq!(dir.capture, PointerCapture::None);
    let scene = view
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let menu = scene
        .chrome
        .context_menu
        .as_ref()
        .expect("idle right-click must open ContextMenu");
    assert_eq!(menu.items.len(), 1);
    assert_eq!(menu.items[0].action, ContextMenuAction::Paste);
    assert!(!menu.items[0].enabled);

    // Clicking disabled Paste hits ModalSurface and does NOT request paste or dismiss menu.
    let paste_rect = menu.items[0].rect;
    let (_, click_disabled_eff) = view.pointer_down_at(
        PointerButtonEvent {
            x_pt: paste_rect.x + 12.0,
            y_pt: paste_rect.y + 12.0,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    assert!(!click_disabled_eff
        .actions
        .iter()
        .any(|a| matches!(a, ClientAction::RequestPaste { .. })));

    // Pressing Enter when Paste is disabled must NOT request paste; Escape closes the menu.
    let (_, enter_eff) = view.handle_key_down_at(
        KeyDownInput {
            mods: KeyMods::NONE,
            key: Some(KeyCode::Enter),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None },
        t0,
    );
    assert!(!enter_eff
        .actions
        .iter()
        .any(|a| matches!(a, ClientAction::RequestPaste { .. })));
    let _ = view.handle_key_down_at(
        KeyDownInput {
            mods: KeyMods::NONE,
            key: Some(KeyCode::Escape),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None },
        t0,
    );
    assert!(
        view.build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
            .unwrap()
            .chrome
            .context_menu
            .is_none()
    );

    // 2. No selection + non-empty clipboard -> Paste is enabled; clicking emits RequestPaste and closes menu.
    let _ = view.pointer_down_at(
        PointerButtonEvent {
            clipboard_has_content: Some(true),
            ..rclick_ev
        },
        t0,
    );
    let scene = view
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let menu = scene
        .chrome
        .context_menu
        .as_ref()
        .expect("idle right-click with clipboard must open ContextMenu");
    assert_eq!(menu.items.len(), 1);
    assert_eq!(menu.items[0].action, ContextMenuAction::Paste);
    assert!(menu.items[0].enabled);

    let paste_rect = menu.items[0].rect;
    let (_, paste_click_eff) = view.pointer_down_at(
        PointerButtonEvent {
            x_pt: paste_rect.x + 12.0,
            y_pt: paste_rect.y + 12.0,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    assert!(paste_click_eff
        .actions
        .contains(&ClientAction::RequestPaste { escaped: false }));
    let (_, pasted_eff) = view.handle_clipboard_paste(ClipboardPayload::Text("hello".into()), false);
    assert!(pasted_eff
        .outbound
        .iter()
        .any(|f| matches!(f, WireFrame::PtyInput { data, .. } if data.as_ref() == b"hello")));

    // 3. Active selection + empty clipboard -> Copy (enabled), Paste (disabled), Search (enabled);
    //    ArrowDown skips disabled Paste and lands directly on Search.
    let _ = view.execute(WindowCommand::SelectAll);
    let _ = view.pointer_down_at(
        PointerButtonEvent {
            clipboard_has_content: Some(false),
            ..rclick_ev
        },
        t0,
    );
    let scene = view
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let menu = scene.chrome.context_menu.as_ref().unwrap();
    assert_eq!(menu.items.len(), 3);
    assert!(menu.items[0].enabled && menu.items[0].action == ContextMenuAction::Copy);
    assert!(!menu.items[1].enabled && menu.items[1].action == ContextMenuAction::Paste);
    assert!(menu.items[2].enabled && menu.items[2].action == ContextMenuAction::Search);

    // ArrowDown twice: None -> Copy (0) -> Search (2), skipping disabled Paste (1).
    for _ in 0..2 {
        let _ = view.handle_key_down_at(
            KeyDownInput {
                mods: KeyMods::NONE,
                key: Some(KeyCode::ArrowDown),
                is_macos: true,
                is_key_equivalent: false,
                has_marked_text: false,
                physical_key: 0,
                key_input: None,
             option_meta: None },
            t0,
        );
    }
    let (_, search_enter_eff) = view.handle_key_down_at(
        KeyDownInput {
            mods: KeyMods::NONE,
            key: Some(KeyCode::Enter),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None },
        t0,
    );
    assert!(search_enter_eff
        .actions
        .iter()
        .any(|a| matches!(a, ClientAction::OpenExternalUrl(_))));

    // 4. Active selection + non-empty clipboard -> all 3 enabled; clicking Paste works.
    let _ = view.pointer_down_at(
        PointerButtonEvent {
            clipboard_has_content: Some(true),
            ..rclick_ev
        },
        t0,
    );
    let scene = view
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let menu = scene.chrome.context_menu.as_ref().unwrap();
    assert_eq!(menu.items.len(), 3);
    assert!(menu.items[1].enabled && menu.items[1].action == ContextMenuAction::Paste);
    let paste_rect = menu.items[1].rect;
    let (_, sel_paste_eff) = view.pointer_down_at(
        PointerButtonEvent {
            x_pt: paste_rect.x + 12.0,
            y_pt: paste_rect.y + 12.0,
            button: MouseButton::Left,
            mods: Mods::default(),
            click_count: 1,
         clipboard_has_content: None },
        t0,
    );
    assert!(sel_paste_eff
        .actions
        .contains(&ClientAction::RequestPaste { escaped: false }));
}

#[test]
fn test_c1_enter_search_notice_key_and_mf1_mf2_regressions() {
    use dorat_client::{PointerButtonEvent, PointerCapture};
    use dorat_core::i18n::{Language, StrKey, t};
    use dorat_core::keybindings::{KeyCode, KeyMods};

    // 1. Enter on Search with invalid URL template emits RuntimeInvalidSearchUrlBody (not ShortBody).
    let mut cfg = Config::default();
    cfg.content.search_url_template = "https://invalid.example/no-placeholder".to_string();
    let mut view = make_view_with_state(
        cfg,
        vec![make_workspace("ws1", Some("Work"), &["t1"])],
        vec![make_tab("t1", "ws1", "Shell")],
        b"dorat search invalid",
    );
    let t0 = std::time::Instant::now();
    let scene0 = view
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let vp = scene0.chrome.terminal_viewport;
    let _ = view.execute(WindowCommand::SelectAll);
    let _ = view.pointer_down_at(
        PointerButtonEvent {
            x_pt: vp.x + 24.0,
            y_pt: vp.y + 20.0,
            button: MouseButton::Right,
            mods: Mods::default(),
            click_count: 1,
            clipboard_has_content: Some(false),
        },
        t0,
    );
    for _ in 0..2 {
        let _ = view.handle_key_down_at(
            KeyDownInput {
                mods: KeyMods::NONE,
                key: Some(KeyCode::ArrowDown),
                is_macos: true,
                is_key_equivalent: false,
                has_marked_text: false,
                physical_key: 0,
                key_input: None,
                option_meta: None,
            },
            t0,
        );
    }
    let _ = view.handle_key_down_at(
        KeyDownInput {
            mods: KeyMods::NONE,
            key: Some(KeyCode::Enter),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
            option_meta: None,
        },
        t0,
    );
    let scene_notice = view
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let modal = scene_notice
        .chrome
        .modal
        .as_ref()
        .expect("invalid search template Enter must open Notice modal");
    let rendered_text: String = modal
        .static_labels
        .iter()
        .chain(modal.scroll_labels.iter())
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let expected_body = t(Language::En, StrKey::RuntimeInvalidSearchUrlBody);
    assert!(
        rendered_text.contains(expected_body),
        "expected full RuntimeInvalidSearchUrlBody ({expected_body:?}) in Notice, got {rendered_text:?}"
    );

    // 2. MF-1: Middle-click on ContextMenuBackdrop only dismisses (no mouse encoding, no capture).
    let mut tui = make_view_with_state(
        Config::default(),
        vec![make_workspace("ws1", Some("Work"), &["t1"])],
        vec![make_tab("t1", "ws1", "Shell")],
        b"\x1b[?1000h\x1b[?1006h",
    );
    let s_tui = tui
        .build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
        .unwrap();
    let tvp = s_tui.chrome.terminal_viewport;
    let _ = tui.pointer_down_at(
        PointerButtonEvent {
            x_pt: tvp.x + 24.0,
            y_pt: tvp.y + 20.0,
            button: MouseButton::Right,
            mods: Mods(Mods::SHIFT),
            click_count: 1,
            clipboard_has_content: Some(true),
        },
        t0,
    );
    assert!(
        tui.build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
            .unwrap()
            .chrome
            .context_menu
            .is_some()
    );
    let (mid_dir, mid_eff) = tui.pointer_down_at(
        PointerButtonEvent {
            x_pt: tvp.x + 400.0,
            y_pt: tvp.y + 300.0,
            button: MouseButton::Middle,
            mods: Mods::default(),
            click_count: 1,
            clipboard_has_content: None,
        },
        t0,
    );
    assert_eq!(mid_dir.capture, PointerCapture::None);
    assert!(!mid_eff.outbound.iter().any(|f| matches!(f, WireFrame::PtyInput { .. })));
    assert!(
        tui.build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
            .unwrap()
            .chrome
            .context_menu
            .is_none()
    );

    // 3. MF-2: ArrowLeft/ArrowRight dismiss Selection menu; ArrowLeft in Tab menu with closed submenu keeps it open.
    for key in [KeyCode::ArrowLeft, KeyCode::ArrowRight] {
        let _ = tui.pointer_down_at(
            PointerButtonEvent {
                x_pt: tvp.x + 24.0,
                y_pt: tvp.y + 20.0,
                button: MouseButton::Right,
                mods: Mods(Mods::SHIFT),
                click_count: 1,
                clipboard_has_content: Some(true),
            },
            t0,
        );
        let _ = tui.handle_key_down_at(
            KeyDownInput {
                mods: KeyMods::NONE,
                key: Some(key),
                is_macos: true,
                is_key_equivalent: false,
                has_marked_text: false,
                physical_key: 0,
                key_input: None,
                option_meta: None,
            },
            t0,
        );
        assert!(
            tui.build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
                .unwrap()
                .chrome
                .context_menu
                .is_none(),
            "Selection menu must dismiss on {key:?}"
        );
    }

    let tab_rect = s_tui.chrome.tabs[0].rect;
    let _ = tui.pointer_down_at(
        PointerButtonEvent {
            x_pt: tab_rect.x + 12.0,
            y_pt: tab_rect.y + 8.0,
            button: MouseButton::Right,
            mods: Mods::default(),
            click_count: 1,
            clipboard_has_content: None,
        },
        t0,
    );
    let _ = tui.handle_key_down_at(
        KeyDownInput {
            mods: KeyMods::NONE,
            key: Some(KeyCode::ArrowLeft),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
            option_meta: None,
        },
        t0,
    );
    assert!(
        tui.build_scene_at_scaled(PlatformChrome::MacOs, 1024.0, 680.0, 1.0, 8.0, 16.0, None, t0)
            .unwrap()
            .chrome
            .context_menu
            .is_some(),
        "Tab menu with closed submenu must remain open on ArrowLeft"
    );
}

// ---------------------------------------------------------------------------
// (g) content_processor OSC 8, wrapped plain URL, cache, >64-row cap, click modes,
//     send_mouse action forwarding, & TUI mouse-reporting paired release swallowing
// ---------------------------------------------------------------------------

#[test]
fn test_content_processor_osc8_wrapped_urls_cache_cap_and_tui_paired_release() {
    // 1. Pure content_processor tests: OSC 8, wrapped plain URL, balanced parens, underline, cache.
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 20,
            rows: 10,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();

    // Row 0: OSC 8 hyperlink "Docs" + unsafe OSC 8 "Bad"
    term.vt_write(b"\x1b]8;;https://docs.rs/dorat\x1b\\Docs\x1b]8;;\x1b\\ \x1b]8;;javascript:alert(1)\x1b\\Bad\x1b]8;;\x1b\\\r\n");
    // Rows 1..=3 (44 chars across 20-col terminal): soft-wrapped plain URL with balanced parens & trailing period!
    term.vt_write(b"(https://en.wikipedia.org/wiki/Rust_(lang)).\r\n");
    // Row 4: SGR 4 explicitly underlined URL (15 chars, fits on row 4)
    term.vt_write(b"\x1b[4mhttps://ex.io/u\x1b[24m");

    let mut cache = LogicalLineCache::new();

    // OSC 8 O(1) resolution
    let osc8 = match_at(&term, &mut cache, "t1", 1, 1, 0).expect("OSC 8 match");
    assert_eq!(
        osc8.action,
        ContentAction::OpenUrl {
            url: "https://docs.rs/dorat".to_string(),
            is_explicit_underline: true,
        }
    );
    let reads_after_osc8 = cache.ffi_reads();
    // Moving horizontally inside same OSC 8 span performs 0 extra FFI reads!
    let osc8_2 = match_at(&term, &mut cache, "t1", 1, 3, 0).expect("cached OSC 8 match");
    assert_eq!(osc8_2, osc8);
    assert_eq!(cache.ffi_reads(), reads_after_osc8);

    // Unsafe javascript: OSC 8 is strictly rejected.
    assert!(match_at(&term, &mut cache, "t1", 1, 6, 0).is_none());

    // Multi-row soft-wrapped plain URL: balanced `)` preserved, outer `).` trimmed!
    let wrapped = match_at(&term, &mut cache, "t1", 1, 4, 1).expect("wrapped plain URL");
    assert_eq!(
        wrapped.action,
        ContentAction::OpenUrl {
            url: "https://en.wikipedia.org/wiki/Rust_(lang)".to_string(),
            is_explicit_underline: false,
        }
    );
    assert!(wrapped.segments.len() >= 2, "expected multi-row wrapped segments");
    let reads_after_wrap = cache.ffi_reads();
    // Repeated horizontal queries across BOTH rows of the cached logical line perform ZERO FFI reads!
    assert_eq!(match_at(&term, &mut cache, "t1", 1, 15, 1), Some(wrapped.clone()));
    assert_eq!(match_at(&term, &mut cache, "t1", 1, 5, 2), Some(wrapped));
    assert_eq!(
        cache.ffi_reads(),
        reads_after_wrap,
        "LogicalLineCache must avoid FFI on repeated horizontal queries along same logical line"
    );

    // SGR 4 underlined plain URL on row 4 sets is_explicit_underline == true.
    let ul = match_at(&term, &mut cache, "t1", 1, 2, 4).expect("underlined URL");
    assert_eq!(
        ul.action,
        ContentAction::OpenUrl {
            url: "https://ex.io/u".to_string(),
            is_explicit_underline: true,
        }
    );

    // 2. >64-row wrapped logical line MUST be rejected!
    let mut tall_term = Terminal::new(
        TerminalConfig {
            cols: 20,
            rows: 75,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let huge_url = format!("https://example.com/{}", "a".repeat(20 * 66));
    tall_term.vt_write(huge_url.as_bytes());
    let mut tall_cache = LogicalLineCache::new();
    assert!(
        match_at(&tall_term, &mut tall_cache, "tall", 1, 5, 0).is_none(),
        "logical line still wrapped past 64-row cap must be rejected"
    );

    // 3. Click modes (`Smart`, `Direct`, `Modifier`) & stationary modifier refresh on WindowSessionView.
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    view.is_macos = true;
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", None, &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "Shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: None,
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"https://plain.example.com\r\n\x1b[4mhttps://ul.example.com\x1b[24m"),
    })
    .unwrap();

    let mk_mouse = |action, button, mods, x_px, y_px, any_btn| MouseInput {
        action,
        button,
        mods,
        x_px,
        y_px,
        screen_w_px: 640,
        screen_h_px: 400,
        cell_w_px: 8,
        cell_h_px: 16,
        any_button_pressed: any_btn,
    };

    // Smart mode: plain URL needs Cmd; underlined URL opens directly.
    let _ = view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 20.0, 4.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    let rel_plain = view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 20.0, 4.0, false),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(
        !rel_plain
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::OpenExternalUrl(_))),
        "Smart mode must not open plain URL without Cmd/Ctrl"
    );

    // Pressing Cmd while stationary over plain URL turns on SetCursorHand(true)!
    let mod_on = view.on_modifiers_changed(KeyMods::SUPER);
    assert!(mod_on.contains(&ClientAction::SetCursorHand(true)));
    let mod_off = view.on_modifiers_changed(KeyMods::NONE);
    assert!(mod_off.contains(&ClientAction::SetCursorHand(false)));

    // Underlined URL on row 1 (y = 20.0) opens directly in Smart mode!
    let _ = view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 20.0, 20.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    let rel_ul = view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 20.0, 20.0, false),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(rel_ul.actions.contains(&ClientAction::OpenExternalUrl(
        "https://ul.example.com".to_string()
    )));

    // Direct mode: plain URL opens directly without modifier.
    view.local_config.content.url_click_mode = UrlClickMode::Direct;
    let _ = view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 20.0, 4.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    let rel_direct = view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 20.0, 4.0, false),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(rel_direct.actions.contains(&ClientAction::OpenExternalUrl(
        "https://plain.example.com".to_string()
    )));

    // Modifier mode: even underlined URL requires Cmd/Ctrl.
    view.local_config.content.url_click_mode = UrlClickMode::Modifier;
    let _ = view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 20.0, 20.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    let rel_mod_no = view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 20.0, 20.0, false),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(!rel_mod_no
        .actions
        .iter()
        .any(|a| matches!(a, ClientAction::OpenExternalUrl(_))));

    // 4. TUI mouse reporting (?1000h + ?1006h) + encode_mouse_with_effects action forwarding
    //    + paired Release suppression EVEN when Cmd/Ctrl is released BEFORE mouse-up!
    let mut tui_view = make_view_with_state(
        Config::default(),
        vec![make_workspace("ws1", Some("TUI"), &["t1"])],
        vec![make_tab("t1", "ws1", "Claude")],
        b"\x1b[?1000h\x1b[?1006h\x1b]8;;https://tui.example.com\x1b\\ClickMe\x1b]8;;\x1b\\",
    );

    // Plain click over OSC 8 URL under TUI mouse reporting MUST pass through to TUI!
    let p_eff = tui_view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 12.0, 4.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    let r_eff = tui_view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 12.0, 4.0, false),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(!p_eff.actions.iter().any(|a| matches!(a, ClientAction::OpenExternalUrl(_))));
    assert!(!r_eff.actions.iter().any(|a| matches!(a, ClientAction::OpenExternalUrl(_))));
    let flat: Vec<u8> = p_eff
        .outbound
        .iter()
        .chain(r_eff.outbound.iter())
        .filter_map(|f| match f {
            WireFrame::PtyInput { data, .. } => Some(data.as_ref()),
            _ => None,
        })
        .flatten()
        .copied()
        .collect();
    let text = String::from_utf8_lossy(&flat);
    assert!(
        text.contains("\x1b[<0;") && text.contains('M') && text.contains('m'),
        "expected SGR press + release mouse events, got: {text:?}"
    );

    // Primary modifier (Cmd on macOS, Ctrl on non-macOS) hover + Press -> Release with modifier ALREADY released!
    let primary_mod = if cfg!(target_os = "macos") {
        Mods(Mods::SUPER)
    } else {
        Mods(Mods::CTRL)
    };
    let hover_eff = tui_view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Motion, None, primary_mod, 12.0, 4.0, false),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(!hover_eff.outbound.iter().any(|f| matches!(f, WireFrame::PtyInput { .. })));
    assert!(
        hover_eff.actions.contains(&ClientAction::SetCursorHand(true)),
        "encode_mouse_with_effects must emit SetCursorHand(true), got: {:?}",
        hover_eff.actions
    );

    // Cmd/Ctrl + Left Press is SWALLOWED (no PtyInput).
    let mod_press = tui_view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Press, Some(MouseButton::Left), primary_mod, 12.0, 4.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(!mod_press.outbound.iter().any(|f| matches!(f, WireFrame::PtyInput { .. })));
    // Now user releases Cmd/Ctrl BEFORE releasing left mouse button (Mods::default())!
    let mod_rel = tui_view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 12.0, 4.0, false),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(
        mod_rel.actions.contains(&ClientAction::OpenExternalUrl(
            "https://tui.example.com".to_string()
        )),
        "encode_mouse_with_effects must emit OpenExternalUrl, got: {:?}",
        mod_rel.actions
    );
    assert!(
        mod_rel.actions.contains(&ClientAction::SetCursorHand(false)),
        "releasing Cmd/Ctrl before mouse-up under TUI mouse reporting must reset hand cursor, got: {:?}",
        mod_rel.actions
    );
    assert!(
        !mod_rel.outbound.iter().any(|f| matches!(f, WireFrame::PtyInput { .. })),
        "paired Release after releasing Cmd/Ctrl MUST still be swallowed and NEVER leak to TUI!"
    );

    // Re-hover with primary_mod so cursor hand is active, then verify clear_url_hover() (e.g. mouseExited) resets it.
    let hover2 = tui_view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Motion, None, primary_mod, 12.0, 4.0, false),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(hover2.actions.contains(&ClientAction::SetCursorHand(true)));

    assert!(tui_view.clear_url_hover().contains(&ClientAction::SetCursorHand(false)));
    // Second clear_url_hover() is an idempotent no-op.
    assert!(!tui_view.clear_url_hover().contains(&ClientAction::SetCursorHand(false)));
}

// ---------------------------------------------------------------------------
// Extra: Keybinding recording, conflict replacement, ClearHistoryCache & 0-tab CloseTab no-op
// ---------------------------------------------------------------------------

#[test]
fn test_keybindings_recording_conflict_clear_history_and_0tab_noop() {
    let mac_cfg = Config {
        keybindings: dorat_core::keybindings::KeybindingsConfig::platform_defaults(true),
        ..Config::default()
    };
    let mut view = make_view_with_state(
        mac_cfg,
        vec![make_workspace("ws-empty", Some("Empty"), &[])],
        vec![],
        b"",
    );

    // 1. CloseTab on 0-tab workspace is a safe no-op!
    let close_eff = view.execute(WindowCommand::CloseTab(None));
    let (consumed_w, w_eff) = key_consumed(&mut view, KeyMods::SUPER, KeyCode::Char('w'), true);
    assert!(consumed_w);
    assert!(!close_eff.actions.contains(&ClientAction::CloseWindow));
    assert!(!w_eff.actions.contains(&ClientAction::CloseWindow));
    assert!(!close_eff.outbound.iter().chain(w_eff.outbound.iter()).any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::CloseTab { .. })
    )));

    // 2. MinimizeWindow keybinding emits ClientAction::MinimizeWindow!
    let (consumed_m, m_eff) = key_consumed(&mut view, KeyMods::SUPER, KeyCode::Char('m'), true);
    assert!(consumed_m);
    assert!(m_eff.actions.contains(&ClientAction::MinimizeWindow));

    // 3. Keybinding recording + conflict detection + Replace!
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Keybindings,
    )));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::StartRecordKeybinding(
        KeyActionId::MinimizeWindow,
    )));
    // Press Cmd+T (conflicts with NewTab!) — captured by shortcut recorder instead of opening tab.
    let (rec_consumed, rec_eff) = key_consumed(&mut view, KeyMods::SUPER, KeyCode::Char('t'), true);
    assert!(rec_consumed && rec_eff.outbound.is_empty());
    // Confirm replace -> NewTab becomes unbound (None), MinimizeWindow becomes Cmd+T!
    let _ = hit_commit(
        &mut view,
        HitTarget::ModalItem(ModalAction::ConfirmConflictReplace),
    );
    let updated = view.local_config.clone();
    assert_eq!(updated.keybindings.get(KeyActionId::NewTab), None);
    assert_eq!(
        updated.keybindings.get(KeyActionId::MinimizeWindow),
        Some(dorat_core::keybindings::KeyBinding::new(
            KeyMods::SUPER,
            KeyCode::Char('t')
        ))
    );

    // 4. Settings -> History -> Clear History Cache inline confirm sends ClientControl::ClearHistoryCache!
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::History,
    )));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::RequestClearHistoryCache));
    let clear_eff =
        view.handle_hit_target(HitTarget::ModalItem(ModalAction::ConfirmClearHistoryCache));
    assert!(
        clear_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::ClearHistoryCache)
        )),
        "ConfirmClearHistoryCache must emit ClientControl::ClearHistoryCache"
    );
}

// ---------------------------------------------------------------------------
// Review Fix Slice 2 regression tests
// ---------------------------------------------------------------------------

#[test]
fn test_settings_preserves_sub_mib_scrollback_when_saving_unrelated_field() {
    let mut cfg = Config {
        scrollback_max_bytes: 512_000,
        ..Config::default()
    };
    cfg.remote.port = 31577;

    let mut fields = SettingsFields::from_config(&cfg);
    assert_eq!(fields.scrollback_mb.text, "0");
    assert_eq!(fields.scrollback_mb_initial, "0");

    // Edit an unrelated field (`remote_port`) without touching `scrollback_mb`.
    fields.remote_port.set_text("32000");
    let patches = fields
        .validate_and_collect_patches(&cfg, false)
        .expect("validation should succeed");
    assert_eq!(patches, vec![ConfigPatch::RemotePort(32000)]);
    assert!(
        !patches
            .iter()
            .any(|p| matches!(p, ConfigPatch::ScrollbackMaxBytes(_))),
        "untouched scrollback_mb must NOT overwrite sub-MiB scrollback_max_bytes=512_000"
    );

    // Explicitly editing `scrollback_mb` DOES emit ConfigPatch::ScrollbackMaxBytes.
    fields.scrollback_mb.set_text("4");
    let patches2 = fields
        .validate_and_collect_patches(&cfg, false)
        .expect("validation should succeed");
    assert!(patches2.contains(&ConfigPatch::ScrollbackMaxBytes(4 * 1024 * 1024)));
}

#[test]
fn test_password_field_masks_ime_preedit() {
    let mut field = TextFieldState::new("ab").with_password(true);
    field.cursor = 1;
    field.set_preedit("秘密x");

    // Masked password field must render IME preedit characters as '•' too!
    let (masked_disp, start, end) = field.display_with_preedit();
    assert_eq!(masked_disp, "•••••");
    assert_eq!((start, end), (1, 4));
    assert!(!masked_disp.contains('秘') && !masked_disp.contains('x'));

    // When revealed, both text and preedit display plaintext.
    field.toggle_reveal();
    let (revealed_disp, rstart, rend) = field.display_with_preedit();
    assert_eq!(revealed_disp, "a秘密xb");
    assert_eq!((rstart, rend), (1, 4));
}

#[test]
fn test_modal_override_rolls_back_theme_and_font_previews_and_isolates_resize() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws1", Some("Main"), &["t1"])],
                tabs: vec![make_tab("t1", "ws1", "Shell")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: None,
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();

    // 1. Overriding ThemeBrowser via OpenSettings restores original theme.
    let orig_theme = view.resolved_theme.name.clone();
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenThemeBrowser));
    let other_theme = view
        .available_themes
        .iter()
        .find(|t| **t != orig_theme)
        .cloned()
        .expect("multiple builtin themes");
    view.preview_theme_spec(&other_theme);
    assert_eq!(view.resolved_theme.name, other_theme);

    let _ = view.execute(WindowCommand::OpenSettings(None));
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .is_some()
    );
    assert_eq!(
        view.resolved_theme.name, orig_theme,
        "OpenSettings must roll back active ThemeBrowser preview"
    );

    // 2. Overriding FontBrowser via QuitStopServer emits SetFontPreview(None)
    //    and clears font_preview; overriding via ServerControl::Error also rolls back!
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenFontBrowser));
    view.font_preview = Some("Courier New".to_string());

    // During active font preview, on_window_resize emits ZERO frames and on_focus_change emits
    // ONLY SetFocus (ZERO ResizeTab)!
    let resize_frames = view.on_window_resize((1200.0, 800.0), (10.0, 20.0));
    assert!(
        resize_frames.is_empty(),
        "on_window_resize must suppress ResizeTab during font preview"
    );
    let focus_frames = view.on_focus_change(true, (1200.0, 800.0), (10.0, 20.0));
    assert!(
        !focus_frames.iter().any(|f| matches!(
            f.parse_client_control(),
            Ok(Some(ClientControl::ResizeTab { .. }))
        )),
        "on_focus_change must suppress ResizeTab during font preview"
    );
    assert!(
        focus_frames.iter().any(|f| matches!(
            f.parse_client_control(),
            Ok(Some(ClientControl::SetFocus { focused: true, .. }))
        )),
        "on_focus_change must still emit SetFocus during font preview"
    );

    let quit_eff = view.execute(WindowCommand::QuitStopServer);
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .is_some_and(|m| !m.backdrop_dismissible)
    );
    assert!(view.font_preview.is_none());
    assert!(
        quit_eff
            .actions
            .contains(&ClientAction::SetFontPreview(None)),
        "overriding FontBrowser with ConfirmQuitStopServer must emit SetFontPreview(None)"
    );

    // Also test ServerControl::Error { code: "workspace_not_empty" } overriding FontBrowser.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenFontBrowser));
    view.font_preview = Some("Menlo".to_string());
    let err_eff = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::Error {
                code: "workspace_not_empty".to_string(),
                message: "Workspace still has tabs".to_string(),
            })
            .unwrap(),
        )
        .unwrap();
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .modal
            .is_some_and(|m| m.static_labels.iter().any(|l| l.text.contains("Workspace still has tabs")))
    );
    assert!(view.font_preview.is_none());
    assert!(
        err_eff
            .actions
            .contains(&ClientAction::SetFontPreview(None)),
        "ServerControl::Error Notice override must roll back active FontBrowser preview"
    );
}

#[test]
fn test_active_tab_content_change_clears_stale_hovered_url_and_context_menu_consumes_scroll() {
    let mut cfg = Config::default();
    cfg.content.url_click_mode = UrlClickMode::Direct;
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws1", Some("Main"), &["t1"])],
                tabs: vec![make_tab("t1", "ws1", "Shell")],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: None,
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    let _ = view
        .handle_server_frame(WireFrame::FormatterSync {
            tab_id: "t1".to_string(),
            sync_id: 1,
            seq: 1,
            cols: 80,
            rows: 25,
            data: Bytes::from_static(b"https://example.com\r\n"),
        })
        .unwrap();

    let mk_motion = |x_px, y_px| MouseInput {
        action: MouseAction::Motion,
        button: None,
        mods: Mods::default(),
        x_px,
        y_px,
        screen_w_px: 640,
        screen_h_px: 400,
        cell_w_px: 8,
        cell_h_px: 16,
        any_button_pressed: false,
    };

    // Hover the URL on row 0 so hovered_url and cursor_hand_active become active.
    let hover_eff = view.encode_mouse_with_effects(mk_motion(16.0, 4.0), (640.0, 400.0), (8.0, 16.0));
    assert!(view.hovered_url().is_some());
    assert!(view.cursor_hand_active());
    assert!(hover_eff.actions.contains(&ClientAction::SetCursorHand(true)));

    // Active tab PTY output clears stale hovered_url and emits SetCursorHand(false).
    let out_eff = view
        .handle_server_frame(WireFrame::PtyOutput {
            tab_id: "t1".to_string(),
            seq: 2,
            data: Bytes::from_static(b"\x1b[2J\x1b[Hcleared\r\n"),
        })
        .unwrap();
    assert!(view.hovered_url().is_none());
    assert!(!view.cursor_hand_active());
    assert!(out_eff.actions.contains(&ClientAction::SetCursorHand(false)));

    // Subsequent PTY output when no hover is active does NOT emit spurious SetCursorHand(false).
    let out_eff2 = view
        .handle_server_frame(WireFrame::PtyOutput {
            tab_id: "t1".to_string(),
            seq: 3,
            data: Bytes::from_static(b"https://again.example.com\r\n"),
        })
        .unwrap();
    assert!(!out_eff2.actions.contains(&ClientAction::SetCursorHand(false)));

    // Re-hover on row 1 (`https://again.example.com`), then verify PtyResizeEvent clears hover.
    let _ = view.encode_mouse_with_effects(mk_motion(16.0, 20.0), (640.0, 400.0), (8.0, 16.0));
    assert!(view.hovered_url().is_some());
    let resize_eff = view
        .handle_server_frame(WireFrame::PtyResizeEvent {
            tab_id: "t1".to_string(),
            seq: 4,
            cols: 90,
            rows: 30,
            cell_w_px: 8,
            cell_h_px: 16,
        })
        .unwrap();
    assert!(view.hovered_url().is_none());
    assert!(!view.cursor_hand_active());
    assert!(resize_eff.actions.contains(&ClientAction::SetCursorHand(false)));

    // Re-hover on row 1, then verify FormatterSync clears hover too.
    let _ = view.encode_mouse_with_effects(mk_motion(16.0, 20.0), (640.0, 400.0), (8.0, 16.0));
    assert!(view.hovered_url().is_some());
    let sync_eff = view
        .handle_server_frame(WireFrame::FormatterSync {
            tab_id: "t1".to_string(),
            sync_id: 2,
            seq: 5,
            cols: 80,
            rows: 25,
            data: Bytes::from_static(b"plain text\r\n"),
        })
        .unwrap();
    assert!(view.hovered_url().is_none());
    assert!(!view.cursor_hand_active());
    assert!(sync_eff.actions.contains(&ClientAction::SetCursorHand(false)));

    // Open tab context menu -> handle_modal_scroll must dismiss it, mark dirty, and return true!
    assert!(view.open_tab_context_menu("t1", 100.0, 20.0));
    let before_gen = view.dirty_gen();
    assert!(
        view.handle_modal_scroll(100.0, 20.0, 24.0),
        "handle_modal_scroll must consume wheel events when context_menu is open"
    );
    assert!(
        view.build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
            .unwrap()
            .chrome
            .context_menu
            .is_none()
    );
    assert_ne!(view.dirty_gen(), before_gen);
    // Once dismissed (and no modal open), scroll returns false so terminal can scroll normally.
    assert!(!view.handle_modal_scroll(100.0, 20.0, 24.0));
}

#[test]
fn test_active_workspace_icon_index_tracks_switch_and_icon_picker() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    assert_eq!(view.active_workspace_icon_index(), None);

    let mut ws1 = make_workspace("ws1", Some("Main"), &["t1"]);
    ws1.icon = "terminal".to_string();
    let mut ws2 = make_workspace("ws2", Some("Deploy"), &["t2"]);
    ws2.icon = "rocket".to_string();

    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![ws1, ws2],
                tabs: vec![
                    make_tab("t1", "ws1", "One"),
                    make_tab("t2", "ws2", "Two"),
                ],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws1".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();

    assert_eq!(view.active_workspace_icon_index(), Some(0)); // "terminal"

    // Switch to ws2 -> active workspace icon index immediately switches to "rocket" (7).
    let _ = view.select_workspace("ws2".to_string());
    assert_eq!(view.active_workspace_icon_index(), Some(7));

    // Change ws2's icon in picker -> active workspace icon index updates immediately to "coffee" (62).
    let _ = view.select_workspace_icon("ws2".to_string(), "coffee");
    assert_eq!(view.active_workspace_icon_index(), Some(62));

    // Switch back to ws1 -> returns to default "terminal" (0).
    let _ = view.select_workspace("ws1".to_string());
    assert_eq!(view.active_workspace_icon_index(), Some(0));
}

#[test]
fn test_delete_workspace_modals_wrap_long_messages_without_truncation() {
    let long_cjk_name = "超长工作区名称-Workspace-With-Very-Long-Name-For-Wrap-Check";
    let mut view = make_view_with_state(
        Config::default(),
        vec![
            make_workspace("ws-busy", Some("(Unnamed)"), &["t1"]),
            make_workspace("ws-empty-long", Some(long_cjk_name), &[]),
        ],
        vec![make_tab("t1", "ws-busy", "Shell")],
        b"OK",
    );

    // 1. Non-empty workspace -> "Cannot Delete Workspace" Notice must auto-wrap across >=2 lines
    //    so "Close all tabs first." is never truncated off the right edge.
    let _ = view.handle_hit_target(HitTarget::PopoverItem(
        PopoverAction::DeleteWorkspaceRequest("ws-busy".to_string()),
    ));
    let scene_notice = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let notice = scene_notice.chrome.modal.as_ref().expect("Notice modal");
    assert_eq!(notice.title, "Cannot Delete Workspace");
    assert!(
        notice.static_labels.len() >= 2,
        "expected wrapped multi-line Notice labels, got: {:?}",
        notice
            .static_labels
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
    );
    let notice_joined = notice
        .static_labels
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        notice_joined.contains("Close all tabs first."),
        "wrapped Notice must preserve full message, got: {notice_joined}"
    );
    let ok_top = notice.static_buttons[0].rect.y;
    for lbl in &notice.static_labels {
        let advance = 7.5 * lbl.scale;
        let line_w: f32 = lbl
            .text
            .chars()
            .map(|c| advance * if (c as u32) >= 0x1100 { 2.0 } else { 1.0 })
            .sum();
        assert!(
            line_w <= lbl.max_w + 0.01,
            "wrapped Notice line '{}' width {line_w:.1} exceeds max_w {:.1}",
            lbl.text,
            lbl.max_w
        );
        assert!(
            lbl.y + 16.0 <= ok_top,
            "wrapped Notice line at y={} overlaps OK button at y={ok_top}",
            lbl.y
        );
    }

    // Dismiss Notice, then open ConfirmDeleteWorkspace for a long CJK/ASCII workspace name.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::DismissNotice));
    let _ = view.handle_hit_target(HitTarget::PopoverItem(
        PopoverAction::DeleteWorkspaceRequest("ws-empty-long".to_string()),
    ));
    let scene_confirm = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let confirm = scene_confirm
        .chrome
        .modal
        .as_ref()
        .expect("ConfirmDeleteWorkspace modal");
    assert_eq!(confirm.title, "Delete Workspace");
    assert!(
        confirm.static_labels.len() >= 2,
        "expected wrapped ConfirmDeleteWorkspace labels for long CJK/ASCII name, got: {:?}",
        confirm
            .static_labels
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
    );
    let confirm_btn_top = confirm.static_buttons[0].rect.y;
    for lbl in &confirm.static_labels {
        let advance = 7.5 * lbl.scale;
        let line_w: f32 = lbl
            .text
            .chars()
            .map(|c| advance * if (c as u32) >= 0x1100 { 2.0 } else { 1.0 })
            .sum();
        assert!(
            line_w <= lbl.max_w + 0.01,
            "wrapped ConfirmDeleteWorkspace line '{}' width {line_w:.1} exceeds max_w {:.1}",
            lbl.text,
            lbl.max_w
        );
        assert!(
            lbl.y + 16.0 <= confirm_btn_top,
            "wrapped ConfirmDeleteWorkspace line at y={} overlaps buttons at y={confirm_btn_top}",
            lbl.y
        );
    }
}

#[test]
fn test_workspace_popover_cleanup_keeps_open_on_create_and_assigns_random_icon() {
    let mut ws1 = make_workspace("ws-1", Some("Main"), &["t1"]);
    ws1.icon = "terminal".to_string();
    let mut view = make_view_with_state(
        Config::default(),
        vec![ws1],
        vec![make_tab("t1", "ws-1", "Shell")],
        b"OK",
    );

    // Open workspace dropdown popover.
    let _ = view.handle_hit_target(HitTarget::WorkspaceButton);
    let scene_open = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let pop = scene_open
        .chrome
        .popover
        .as_ref()
        .expect("workspace popover open");
    assert_eq!(pop.kind, PopoverKind::Workspace);

    // 1. No color indicator dot ("提示球"), no Palette button, no redundant IconGrid button.
    for btn in &pop.items {
        assert!(
            btn.color_dot.is_none(),
            "workspace popover item {:?} must not render color_dot",
            btn.target
        );
        if btn.icon_atlas == IconAtlasKind::Ui {
            assert_ne!(
                btn.icon_index,
                Some(UiIconId::Palette.index()),
                "workspace row must not render color-cycle Palette button"
            );
            assert_ne!(
                btn.icon_index,
                Some(UiIconId::IconGrid.index()),
                "workspace row must not render redundant IconGrid button"
            );
        }
    }
    // Direct click on the workspace preset icon STILL opens the icon picker.
    let icon_toggles: Vec<_> = pop
        .items
        .iter()
        .filter(|b| {
            b.target
                == HitTarget::PopoverItem(PopoverAction::ToggleWorkspaceIconPicker(
                    "ws-1".to_string(),
                ))
        })
        .collect();
    assert_eq!(
        icon_toggles.len(),
        1,
        "only the left workspace preset icon button should toggle the icon picker"
    );
    assert_eq!(icon_toggles[0].icon_atlas, IconAtlasKind::Workspace);

    // 2. Clicking "+ New Workspace" MUST keep the workspace dropdown open!
    let create_eff = view.handle_hit_target(HitTarget::PopoverItem(PopoverAction::CreateWorkspace));
    let scene_after_create = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let pop_after = scene_after_create
        .chrome
        .popover
        .as_ref()
        .expect("workspace popover MUST remain open after clicking New Workspace");
    assert_eq!(pop_after.kind, PopoverKind::Workspace);

    // 3. CreateWorkspace MUST assign a valid random preset icon avoiding the existing "terminal" icon.
    let created_icon = create_eff
        .outbound
        .iter()
        .find_map(|f| match f.parse_client_control().ok().flatten() {
            Some(ClientControl::CreateWorkspace { icon, .. }) => Some(icon),
            _ => None,
        })
        .expect("CreateWorkspace control frame emitted");
    assert!(
        dorat_core::icons::is_valid_workspace_icon(&created_icon),
        "created workspace icon must be a valid preset icon, got {created_icon:?}"
    );
    assert_ne!(
        created_icon, "terminal",
        "newly created workspace should pick a random unused preset icon instead of hardcoding terminal"
    );

    // 4. Clicking a workspace's preset icon opens the foreground WorkspaceIconPicker modal
    //    (NOT expanding inline inside the popover), and picking an icon sends UpdateWorkspace & closes it.
    let _ = view.handle_hit_target(HitTarget::PopoverItem(
        PopoverAction::ToggleWorkspaceIconPicker("ws-1".to_string()),
    ));
    let scene_modal = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    assert!(
        scene_modal.chrome.popover.is_none(),
        "popover closes when foreground icon picker modal opens"
    );
    let icon_modal = scene_modal
        .chrome
        .modal
        .as_ref()
        .expect("foreground WorkspaceIconPicker modal open");
    assert_eq!(icon_modal.scroll_icon_tiles.len(), dorat_core::icons::WORKSPACE_ICON_COUNT);

    let pick_eff = view.handle_hit_target(HitTarget::ModalItem(
        ModalAction::WorkspaceIconPickerSelect("ws-1".to_string(), "compass".to_string()),
    ));
    assert!(
        pick_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::UpdateWorkspace {
                ref workspace_id,
                icon: Some(ref icon),
                ..
            }) if workspace_id == "ws-1" && icon == "compass"
        )),
        "selecting icon in foreground modal must emit UpdateWorkspace"
    );
    let scene_closed = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    assert!(scene_closed.chrome.modal.is_none());
}

#[test]
fn test_tab_status_updates_scene_icon_and_replaces_attention_dot() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1", "t2"])],
            tabs: vec![make_tab("t1", "ws1", "codex"), make_tab("t2", "ws1", "shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();

    // 1. Default idle tab with TabAgentStatus::None renders the static ShellPrompt CRT status icon
    //    (replacing the legacy 6px dot) with zero animation timer.
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::TabAttention {
            tab_id: "t1".to_string(),
            attention: true,
        })
        .unwrap(),
    )
    .unwrap();

    let epoch = view.anim_epoch();
    let scene_dot = view
        .build_scene_at(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None, epoch)
        .unwrap();
    let t1_rect = scene_dot
        .chrome
        .tabs
        .iter()
        .find(|t| t.tab_id == "t1")
        .expect("t1 chrome item")
        .rect;
    let has_dot_in = |scene: &dorat_client::SceneFrame, rect: dorat_client::RectF| {
        scene.overlay_quads.iter().any(|q| {
            (q.w - 6.0).abs() < 0.01
                && (q.h - 6.0).abs() < 0.01
                && (q.radius - 3.0).abs() < 0.01
                && q.x >= rect.x
                && q.x + q.w <= rect.right()
                && q.y >= rect.y
                && q.y + q.h <= rect.bottom()
        })
    };
    let shell_prompt_idx = dorat_core::icons::tab_status_icon_frame_index(
        dorat_core::workspace::TabStatusIcon::ShellPrompt,
        0,
    )
    .unwrap();
    assert!(
        !has_dot_in(&scene_dot, t1_rect),
        "CRT ShellPrompt status icon replaces legacy 6px attention dot"
    );
    let t1_idle_icon = scene_dot
        .overlay_icons
        .iter()
        .find(|i| i.atlas == IconAtlasKind::Status && i.x >= t1_rect.x && i.x < t1_rect.right())
        .expect("t1 ShellPrompt status icon");
    assert_eq!(t1_idle_icon.icon_index, shell_prompt_idx);

    // 2. ServerControl::TabStatus(Working) bumps dirty_gen, emits Redraw, draws Working agent icon,
    //    and suppresses the 6px attention dot.
    let gen_before = view.dirty_gen();
    let effects = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::TabStatus {
                tab_id: "t1".to_string(),
                status: TabAgentStatus::Working,
                runtime_status: Default::default(),
            })
            .unwrap(),
        )
        .unwrap();
    assert_eq!(view.dirty_gen(), gen_before + 1);
    assert!(effects.actions.contains(&ClientAction::Redraw));

    // Duplicate TabStatus must be a strict no-op (no dirty_gen bump, no Redraw).
    let dup_effects = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::TabStatus {
                tab_id: "t1".to_string(),
                status: TabAgentStatus::Working,
                runtime_status: Default::default(),
            })
            .unwrap(),
        )
        .unwrap();
    assert_eq!(view.dirty_gen(), gen_before + 1);
    assert!(dup_effects.actions.is_empty());

    let scene_working = view
        .build_scene_at(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None, epoch)
        .unwrap();
    let t1_chrome = scene_working
        .chrome
        .tabs
        .iter()
        .find(|t| t.tab_id == "t1")
        .unwrap();
    assert_eq!(t1_chrome.agent_status, TabAgentStatus::Working);
    let t1_working_icon = scene_working
        .overlay_icons
        .iter()
        .find(|i| {
            i.atlas == IconAtlasKind::Status
                && i.x >= t1_chrome.rect.x
                && i.x < t1_chrome.rect.right()
        })
        .expect("t1 Working status icon");
    assert_eq!(
        t1_working_icon.icon_index,
        status_icon_frame_index(TabAgentStatus::Working, 0).unwrap()
    );
    assert!((t1_working_icon.w - 20.0).abs() < 0.01);
    assert!(
        !has_dot_in(&scene_working, t1_chrome.rect),
        "active status icon must replace the 6px attention dot"
    );

    // 3. Clearing status back to None restores the static ShellPrompt CRT icon on t1.
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::TabStatus {
            tab_id: "t1".to_string(),
            status: TabAgentStatus::None,
            runtime_status: Default::default(),
        })
        .unwrap(),
    )
    .unwrap();
    let scene_cleared = view
        .build_scene_at(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None, epoch)
        .unwrap();
    let t1_cleared_icon = scene_cleared
        .overlay_icons
        .iter()
        .find(|i| {
            i.atlas == IconAtlasKind::Status
                && i.x >= t1_chrome.rect.x
                && i.x < t1_chrome.rect.right()
        })
        .expect("t1 ShellPrompt icon after clearing Working");
    assert_eq!(t1_cleared_icon.icon_index, shell_prompt_idx);

    // 4. Narrow tab (< 44pt) compatibility: status icon shrinks & clamps without overlapping close_rect.
    let mut narrow_tab_ids = Vec::new();
    let mut narrow_tabs = Vec::new();
    for i in 0..16 {
        let id = format!("nt-{i}");
        narrow_tab_ids.push(id.clone());
        let mut tab = make_tab(&id, "ws-narrow", "agent");
        tab.agent_status = TabAgentStatus::Working;
        narrow_tabs.push(tab);
    }
    let narrow_ws = Workspace {
        id: "ws-narrow".to_string(),
        name: Some("Many".to_string()),
        color: "#89b4fa".to_string(),
        icon: "terminal".to_string(),
        tab_ids: narrow_tab_ids,
        last_active_tab_id: Some("nt-0".to_string()),
    };
    let mut narrow_view =
        WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = narrow_view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![narrow_ws],
                tabs: narrow_tabs,
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws-narrow".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    let narrow_scene = narrow_view
        .build_scene_at(
            PlatformChrome::MacOs,
            680.0,
            480.0,
            8.0,
            16.0,
            None,
            narrow_view.anim_epoch(),
        )
        .unwrap();
    assert!(!narrow_scene.chrome.tabs.is_empty());
    assert!(
        narrow_scene.chrome.tabs.iter().all(|t| t.rect.w < 44.0),
        "expected narrow tabs (< 44pt), got widths {:?}",
        narrow_scene
            .chrome
            .tabs
            .iter()
            .map(|t| t.rect.w)
            .collect::<Vec<_>>()
    );
    let narrow_status_icons: Vec<_> = narrow_scene
        .overlay_icons
        .iter()
        .filter(|i| i.atlas == IconAtlasKind::Status)
        .collect();
    assert_eq!(narrow_status_icons.len(), narrow_scene.chrome.tabs.len());
    for (tab, icon) in narrow_scene.chrome.tabs.iter().zip(narrow_status_icons.iter()) {
        assert!(icon.w > 0.0 && icon.w <= 20.0);
        assert!(
            icon.x >= tab.rect.x && icon.x + icon.w <= tab.close_rect.x - 1.0 + 1e-3,
            "narrow tab status icon ({}..{}) must not overlap close_rect.x ({})",
            icon.x,
            icon.x + icon.w,
            tab.close_rect.x
        );
    }
}

#[test]
fn test_demand_only_animation_interval_and_render_key_invalidation() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![
                make_workspace("ws1", Some("Active"), &["t1", "t2"]),
                make_workspace("ws2", Some("Hidden"), &["t3"]),
            ],
            tabs: vec![
                make_tab("t1", "ws1", "one"),
                make_tab("t2", "ws1", "two"),
                make_tab("t3", "ws2", "bg"),
            ],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();

    let epoch = view.anim_epoch();

    // 1. All visible tabs None -> zero timer, zero signature.
    assert_eq!(view.active_animation_interval_ms(), None);
    assert_eq!(view.next_animation_delay_ms_at(epoch), None);
    assert_eq!(view.status_anim_signature_at(epoch), 0);

    // 2. Working tab in an INACTIVE workspace must NOT arm timers or change visible signature.
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::TabStatus {
            tab_id: "t3".to_string(),
            status: TabAgentStatus::Working,
            runtime_status: Default::default(),
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(view.active_animation_interval_ms(), None);
    assert_eq!(view.next_animation_delay_ms_at(epoch), None);
    assert_eq!(view.status_anim_signature_at(epoch), 0);
    assert_eq!(
        view.status_anim_signature_at(epoch + Duration::from_millis(125)),
        0
    );

    // 3. Only Idle visible -> 250ms cadence (4 FPS); frame does not advance at +125ms, advances at +250ms.
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::TabStatus {
            tab_id: "t1".to_string(),
            status: TabAgentStatus::Idle,
            runtime_status: Default::default(),
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(view.active_animation_interval_ms(), Some(250));
    assert_eq!(
        view.next_animation_delay_ms_at(epoch + Duration::from_millis(249)),
        Some(2)
    );
    assert_eq!(
        view.next_animation_delay_ms_at(epoch + Duration::from_millis(250)),
        Some(250)
    );
    let sig_idle_0 = view.status_anim_signature_at(epoch);
    assert_ne!(sig_idle_0, 0);
    assert_eq!(
        view.status_anim_signature_at(epoch + Duration::from_millis(125)),
        sig_idle_0,
        "Idle (4 FPS) must stay on frame 0 at +125ms"
    );
    assert_ne!(
        view.status_anim_signature_at(epoch + Duration::from_millis(250)),
        sig_idle_0,
        "Idle (4 FPS) must advance to frame 1 at +250ms"
    );

    // 4. Adding a fast-tier state (Working) alongside Idle upgrades interval to 125ms while
    //    keeping Idle on its own 250ms step cadence.
    for fast_status in [
        TabAgentStatus::Working,
        TabAgentStatus::Done,
        TabAgentStatus::Error,
        TabAgentStatus::Blocked,
    ] {
        let _ = view.handle_server_frame(
            WireFrame::server_control(&ServerControl::TabStatus {
                tab_id: "t2".to_string(),
                status: fast_status,
                runtime_status: Default::default(),
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(view.active_animation_interval_ms(), Some(125));
    }
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::TabStatus {
            tab_id: "t2".to_string(),
            status: TabAgentStatus::Working,
            runtime_status: Default::default(),
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        view.next_animation_delay_ms_at(epoch + Duration::from_millis(124)),
        Some(2)
    );
    assert_eq!(
        view.next_animation_delay_ms_at(epoch + Duration::from_millis(125)),
        Some(125)
    );

    let scene_125 = view
        .build_scene_at(
            PlatformChrome::MacOs,
            1024.0,
            720.0,
            8.0,
            16.0,
            None,
            epoch + Duration::from_millis(125),
        )
        .unwrap();
    let frame_indices_125: Vec<u8> = scene_125
        .overlay_icons
        .iter()
        .filter(|i| i.atlas == IconAtlasKind::Status)
        .map(|i| i.icon_index)
        .collect();
    assert_eq!(
        frame_indices_125,
        vec![
            status_icon_frame_index(TabAgentStatus::Idle, 0).unwrap(),
            status_icon_frame_index(TabAgentStatus::Working, 1).unwrap(),
        ]
    );
    let scene_250 = view
        .build_scene_at(
            PlatformChrome::MacOs,
            1024.0,
            720.0,
            8.0,
            16.0,
            None,
            epoch + Duration::from_millis(250),
        )
        .unwrap();
    let frame_indices_250: Vec<u8> = scene_250
        .overlay_icons
        .iter()
        .filter(|i| i.atlas == IconAtlasKind::Status)
        .map(|i| i.icon_index)
        .collect();
    assert_eq!(
        frame_indices_250,
        vec![
            status_icon_frame_index(TabAgentStatus::Idle, 1).unwrap(),
            status_icon_frame_index(TabAgentStatus::Working, 2).unwrap(),
        ]
    );

    // 5. WindowSessionView animation signature & scene frame consistency across 125ms step.
    let mut tab_working = make_tab("rt-1", "ws-1", "claude");
    tab_working.agent_status = TabAgentStatus::Working;
    let mut anim_view = make_view_with_state(
        Config::default(),
        vec![make_workspace("ws-1", Some("Anim"), &["rt-1"])],
        vec![tab_working],
        b"",
    );
    assert_eq!(anim_view.active_animation_interval_ms(), Some(125));
    let rt_epoch = anim_view.anim_epoch();
    let sig0 = anim_view.status_anim_signature_at(rt_epoch);
    assert_eq!(
        anim_view.status_anim_signature_at(rt_epoch + Duration::from_millis(100)),
        sig0,
        "same 125ms frame must produce identical status_anim_sig"
    );
    let t_next = rt_epoch + Duration::from_millis(125);
    let sig1 = anim_view.status_anim_signature_at(t_next);
    assert_ne!(sig1, sig0, "crossing 125ms boundary must change status_anim_sig");
    let scene_1 = anim_view
        .build_scene_at(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None, t_next)
        .expect("frame 1");
    let icon_1 = scene_1
        .overlay_icons
        .iter()
        .find(|i| i.atlas == IconAtlasKind::Status)
        .expect("status icon in frame 1");
    assert_eq!(
        icon_1.icon_index,
        status_icon_frame_index(TabAgentStatus::Working, 1).unwrap()
    );

    // 6. All visible tabs None (even with Working in inactive workspace):
    //    interval is None and status_anim_sig remains 0 across time.
    let mut tab_hidden_working = make_tab("rt-hidden", "ws-2", "bg-agent");
    tab_hidden_working.agent_status = TabAgentStatus::Working;
    let static_view = make_view_with_state(
        Config::default(),
        vec![
            make_workspace("ws-1", Some("Visible"), &["rt-vis"]),
            make_workspace("ws-2", Some("Hidden"), &["rt-hidden"]),
        ],
        vec![make_tab("rt-vis", "ws-1", "zsh"), tab_hidden_working],
        b"",
    );
    assert_eq!(static_view.active_animation_interval_ms(), None);
    let s_epoch = static_view.anim_epoch();
    assert_eq!(static_view.status_anim_signature_at(s_epoch), 0);
    assert_eq!(
        static_view.status_anim_signature_at(s_epoch + Duration::from_millis(500)),
        0
    );
}

#[test]
fn confirm_quit_5s_countdown_local_default_keep_server_and_remote_no_prompt() {
    let t0 = std::time::Instant::now();

    // 1. Local session: opens 5s countdown modal, defaults to Keep Server & Quit,
    //    ticks every second even with zero animating tabs, and auto-quits at 5s.
    let en_cfg = Config {
        language: LanguagePreference::Fixed(Language::En),
        ..Config::default()
    };
    let mut local_view = WindowSessionView::new(ClientKind::LocalDesktop, en_cfg, true, None);
    let open_eff = local_view.execute_at(WindowCommand::QuitGui, t0);
    assert!(open_eff.actions.is_empty());
    let scene_5 = local_view
        .build_scene_at(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None, t0)
        .unwrap();
    assert!(scene_5.chrome.modal.unwrap().static_buttons.iter().any(|b| {
        b.target == ModalAction::QuitKeepServerConfirm && b.label.contains("(5s)")
    }));

    // Repeated quit request must NOT reset the countdown deadline.
    let again_eff = local_view.execute_at(WindowCommand::QuitGui, t0 + Duration::from_secs(2));
    assert!(again_eff.actions.is_empty());
    assert!(local_view.tick_modal_timers_at(t0 + Duration::from_millis(4900)).actions.is_empty());

    // Animation scheduler wakes for the countdown even when no tabs are animating.
    assert!(local_view.next_animation_delay_ms_at(t0).is_some());
    let sig_5 = local_view.status_anim_signature_at(t0);
    let sig_4 = local_view.status_anim_signature_at(t0 + Duration::from_millis(1100));
    assert_ne!(sig_5, 0);
    assert_ne!(sig_5, sig_4);

    // Mid-countdown tick updates remaining_secs without quitting.
    let tick_mid = local_view.tick_modal_timers_at(t0 + Duration::from_millis(2100));
    assert!(tick_mid.actions.is_empty());

    // Verify rendered modal layout has Keep Server & Quit (3s) as active default + Stop Server & Quit (danger) + Cancel.
    let scene = local_view
        .build_scene_at(
            PlatformChrome::MacOs,
            1024.0,
            680.0,
            8.0,
            16.0,
            None,
            t0 + Duration::from_millis(2100),
        )
        .unwrap();
    let modal = scene.chrome.modal.expect("ConfirmQuit modal layout");
    assert!(!modal.backdrop_dismissible);
    assert_eq!(modal.title, "Quit Dorat");
    assert!(modal.static_buttons.iter().any(|b| {
        b.target == ModalAction::QuitKeepServerConfirm && b.active && b.label.contains("(3s)")
    }));
    assert!(modal.static_buttons.iter().any(|b| {
        b.target == ModalAction::QuitAndStopServerConfirm && b.danger
    }));
    assert!(modal.static_buttons.iter().any(|b| b.target == ModalAction::QuitCancel));

    // At t0 + 5s: expires automatically -> closes modal and emits QuitGuiOnly (keeps server alive).
    let tick_end = local_view.tick_modal_timers_at(t0 + Duration::from_secs(5));
    assert!(
        local_view
            .build_scene_at(
                PlatformChrome::MacOs,
                1024.0,
                680.0,
                8.0,
                16.0,
                None,
                t0 + Duration::from_secs(5),
            )
            .unwrap()
            .chrome
            .modal
            .is_none()
    );
    assert_eq!(tick_end.actions, vec![ClientAction::QuitGuiOnly]);

    // 2. Remote session: NEVER prompts and NEVER stops remote server — quits immediately!
    let mut remote_view = WindowSessionView::new(
        ClientKind::RemoteDesktop,
        Config::default(),
        true,
        Some("https://demo.trycloudflare.com".to_string()),
    );
    let remote_eff = remote_view.execute_at(WindowCommand::QuitGui, t0);
    assert!(
        remote_view
            .build_scene_at(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None, t0)
            .unwrap()
            .chrome
            .modal
            .is_none()
    );
    assert_eq!(remote_eff.actions, vec![ClientAction::QuitGuiOnly]);
}

#[test]
fn settings_modal_stays_in_front_on_terminal_backdrop_click_and_quit_keys_work() {
    let mac_cfg = Config {
        keybindings: dorat_core::keybindings::KeybindingsConfig::platform_defaults(true),
        ..Config::default()
    };
    let mut view = make_view_with_state(
        mac_cfg,
        vec![make_workspace("ws-1", Some("Main"), &["tab-1"])],
        vec![make_tab("tab-1", "ws-1", "Shell")],
        b"PROMPT> ",
    );

    // 1. Open Settings -> clicking terminal area (ModalBackdrop) MUST NOT close or hide Settings.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    assert!(view_has_blocking_overlay(&mut view));
    let _ = view.handle_hit_target(HitTarget::ModalBackdrop);
    assert!(
        view_has_blocking_overlay(&mut view),
        "Settings modal must stay always in front when clicking terminal backdrop"
    );

    // Opening ThemeBrowser from Settings also ignores backdrop clicks.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenThemeBrowser));
    let _ = view.handle_hit_target(HitTarget::ModalBackdrop);
    assert!(
        view_has_blocking_overlay(&mut view),
        "ThemeBrowser modal must stay always in front when clicking terminal backdrop"
    );

    // Explicit Escape closes the modal cleanly.
    assert!(key_consumed(&mut view, KeyMods::default(), KeyCode::Escape, true).0);
    assert!(!view_has_blocking_overlay(&mut view));

    // Clicking top-bar SettingsButton while Settings is open still toggles it closed.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    let sb = scene.chrome.settings_button.rect;
    assert_eq!(
        scene.chrome.hit_test(sb.x + sb.w * 0.5, sb.y + sb.h * 0.5),
        HitTarget::SettingsButton,
        "top-bar Settings gear button must remain clickable to toggle Settings closed"
    );
    assert_eq!(
        scene.chrome.hit_test(50.0, 400.0),
        HitTarget::ModalBackdrop,
        "clicking terminal area outside Settings hits ModalBackdrop (ignored)"
    );
    let _ = view.handle_hit_target(HitTarget::SettingsButton);
    assert!(!view_has_blocking_overlay(&mut view));

    // 2. Local Quit prompt via QuitGui: Esc cancels; Enter keeps server & emits QuitGuiOnly.
    let _ = view.execute(WindowCommand::QuitGui);
    assert!(view_has_blocking_overlay(&mut view));
    let _ = view.handle_hit_target(HitTarget::ModalBackdrop);
    assert!(view_has_blocking_overlay(&mut view), "ConfirmQuit must ignore backdrop click");
    let (esc_ok, esc_eff) = key_consumed(&mut view, KeyMods::default(), KeyCode::Escape, true);
    assert!(esc_ok);
    assert!(!view_has_blocking_overlay(&mut view));
    assert!(!esc_eff.actions.contains(&ClientAction::QuitGuiOnly));

    let _ = view.execute(WindowCommand::QuitGui);
    let (enter_ok, enter_eff) = key_consumed(&mut view, KeyMods::default(), KeyCode::Enter, true);
    assert!(enter_ok);
    assert!(!view_has_blocking_overlay(&mut view));
    assert!(
        enter_eff.actions.contains(&ClientAction::QuitGuiOnly),
        "Enter on ConfirmQuit must execute default Keep Server & Quit; got {:?}",
        enter_eff.actions
    );

    // 3. Pressing QuitGui (Cmd+Q) while Settings is open switches cleanly to ConfirmQuit.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    assert!(view_has_blocking_overlay(&mut view));
    assert!(key_consumed(&mut view, KeyMods::SUPER, KeyCode::Char('q'), true).0);
    assert!(
        view.next_modal_timer_delay_ms_at(std::time::Instant::now()).is_some(),
        "Cmd+Q while Settings is open must transition to ConfirmQuit with active countdown timer"
    );
    assert!(key_consumed(&mut view, KeyMods::default(), KeyCode::Escape, true).0);
    assert!(!view_has_blocking_overlay(&mut view));

    // 4. On Windows layout, clicking window caption [×] while Settings is open still hits CaptionClose.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let win_scene = view
        .build_scene(PlatformChrome::Windows, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    let cap_close = win_scene
        .chrome
        .caption_close
        .as_ref()
        .expect("Windows layout must have caption_close button");
    assert_eq!(
        win_scene.chrome.hit_test(
            cap_close.rect.x + cap_close.rect.w * 0.5,
            cap_close.rect.y + cap_close.rect.h * 0.5
        ),
        HitTarget::CaptionClose,
        "Windows caption [×] button must remain clickable while Settings modal is open"
    );
    assert!(key_consumed(&mut view, KeyMods::default(), KeyCode::Escape, true).0);
}

#[test]
fn test_initial_startup_suppresses_empty_new_tab_flash_before_first_snapshot() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let scene_before = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    assert!(
        scene_before.chrome.empty_state.is_none(),
        "before first StateSnapshot arrives, must not flash No open tabs / New Tab splash"
    );

    // Once an empty workspace StateSnapshot actually arrives, empty_state appears normally.
    let _ = view
        .handle_server_frame(
            WireFrame::server_control(&ServerControl::StateSnapshot {
                workspaces: vec![make_workspace("ws-empty", Some("Empty"), &[])],
                tabs: vec![],
                tab_sizes: BTreeMap::new(),
                active_workspace_id: Some("ws-empty".to_string()),
                closed_tab_count: 0,
            })
            .unwrap(),
        )
        .unwrap();
    let scene_after = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    assert!(
        scene_after.chrome.empty_state.is_some(),
        "after initial StateSnapshot confirms 0 tabs, empty_state must render"
    );
}

#[test]
fn test_settings_remote_login_logout_flip_and_save_on_success_remembered_url() {
    use tokio::io::AsyncWriteExt;

    let en_cfg = Config {
        language: LanguagePreference::Fixed(Language::En),
        ..Config::default()
    };

    // 1. Settings -> Remote top edge-to-edge full-width button flips Login <-> Logout!
    let mut local_view = WindowSessionView::new(ClientKind::LocalDesktop, en_cfg.clone(), true, None);
    let _ = local_view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Remote)));
    let local_scene = local_view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    let local_modal = local_scene.chrome.modal.expect("local settings modal");
    let login_btn = local_modal
        .scroll_buttons
        .iter()
        .find(|b| b.target == ModalAction::OpenRemoteLoginFromSettings)
        .expect("Settings -> Remote (local) must show Login to Remote Host button");
    assert_eq!(login_btn.label, t(Language::En, StrKey::SettingsRemoteLoginButton));
    let min_btn_y = local_modal
        .scroll_buttons
        .iter()
        .map(|b| b.rect.y)
        .fold(f32::INFINITY, f32::min);
    assert!(
        (login_btn.rect.y - min_btn_y).abs() < 0.01,
        "Login to Remote Host button must be at the very top of Remote settings"
    );
    let remote_card = local_modal
        .scroll_cards
        .iter()
        .find(|c| c.title.as_deref() == Some(t(Language::En, StrKey::SettingsRemoteAccessCardTitle)))
        .expect("Remote Access card");
    assert!(
        login_btn.rect.w >= remote_card.rect.w - 30.0,
        "Login button must be edge-to-edge full width (btn={}, card={})",
        login_btn.rect.w,
        remote_card.rect.w
    );

    let mut remote_view = WindowSessionView::new(
        ClientKind::RemoteDesktop,
        en_cfg.clone(),
        true,
        Some("https://demo.trycloudflare.com".to_string()),
    );
    let _ = remote_view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Remote)));
    let remote_scene = remote_view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    let remote_modal = remote_scene.chrome.modal.expect("remote settings modal");
    let logout_btn = remote_modal
        .scroll_buttons
        .iter()
        .find(|b| b.target == ModalAction::LogoutFromRemoteHost)
        .expect("Settings -> Remote (remote) must flip to Logout from Remote Host button");
    assert_eq!(logout_btn.label, t(Language::En, StrKey::SettingsRemoteLogoutButton));
    assert!(logout_btn.danger);

    // 2. End-to-end RemoteLogin validation, #token= masking, and save-on-success (`Detail B`)
    //    with isolated temp state_dir!
    let state_dir = std::env::temp_dir().join(format!(
        "dorat-v2-remote-store-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&state_dir);
    std::fs::create_dir_all(&state_dir).unwrap();
    let cfg_path = state_dir.join("config.toml");
    std::fs::write(&cfg_path, "language = \"en\"\n").unwrap();

    // Mock 401 server (always rejects) + mock OK WS server (accepts & delivers StateSnapshot twice).
    let srv_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (bad_listener, ok_listener) = srv_rt.block_on(async {
        (
            tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
            tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        )
    });
    let bad_port = bad_listener.local_addr().unwrap().port();
    let ok_port = ok_listener.local_addr().unwrap().port();
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let srv_thread = std::thread::spawn(move || {
        srv_rt.block_on(async move {
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    Ok((mut sock, _)) = bad_listener.accept() => {
                        let mut buf = [0u8; 1024];
                        let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                        let _ = sock.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        let _ = sock.shutdown().await;
                    }
                    Ok((tcp, _)) = ok_listener.accept() => {
                        if let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await {
                            let _ = ws.next().await;
                            let welcome = WireFrame::server_control(&ServerControl::Welcome {
                                protocol_version: PROTOCOL_VERSION,
                                vt_build_id: vt_build_id().to_string(),
                                server_version: dorat_core::DORAT_BUILD_VERSION.to_string(),
                                server_pid: 5501,
                                server_instance_id: "inst-ok-login".to_string(),
                                resize_pull_scrollback: true,
                                scrollback_max_bytes: 1024 * 1024,
                                continuation_max_bytes: 65536,
                                is_local: false,
                                conpty_fallback: false,
                                client_id: 1,
                                search_url_template: None,
                                auto_attached_tab_id: None,
                                server_os: None,
                                max_attachment_bytes: None,
                                theme: None,
                    host_config: None,
                            }).unwrap();
                            let snap = WireFrame::server_control(&ServerControl::StateSnapshot {
                                workspaces: vec![make_workspace("ws-ok", Some("RemoteOk"), &["t1"])],
                                tabs: vec![make_tab("t1", "ws-ok", "Shell")],
                                tab_sizes: BTreeMap::new(),
                                active_workspace_id: Some("ws-ok".to_string()),
                                closed_tab_count: 0,
                            }).unwrap();
                            let _ = ws.send(Message::Binary(encode_frame(&welcome))).await;
                            let _ = ws.send(Message::Binary(encode_frame(&snap))).await;
                            tokio::spawn(async move {
                                while let Some(Ok(m)) = ws.next().await {
                                    if matches!(m, Message::Close(_)) {
                                        break;
                                    }
                                }
                            });
                        }
                    }
                }
            }
        });
    });

    // Spawn runtime initially in local mode (parked/non-connecting local state_dir) with explicit state_dir.
    let runtime = ClientRuntime::spawn_with_state_dir(
        Endpoint::Local {
            state_dir: state_dir.clone(),
        },
        ClientKind::LocalDesktop,
        cfg_path,
        state_dir.clone(),
        en_cfg,
        Arc::new(|| {}),
    )
    .expect("spawn runtime with state_dir");

    // Open Settings -> Remote -> Login to Remote Host.
    runtime.execute(WindowCommand::OpenSettings(None));
    click_rt_modal_action(
        &runtime,
        1024.0,
        680.0,
        ModalAction::SelectSettingsCategory(SettingsCategory::Remote),
    );
    click_rt_modal_action(
        &runtime,
        1024.0,
        680.0,
        ModalAction::OpenRemoteLoginFromSettings,
    );
    let prep_login = runtime
        .prepare_scene(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .unwrap();
    let login_modal = prep_login.scene.chrome.modal.expect("RemoteLogin modal");
    assert_eq!(login_modal.title, t(Language::En, StrKey::RemoteLoginTitle));
    assert!(login_modal
        .static_buttons
        .iter()
        .any(|b| b.target == ModalAction::ToggleRememberRemoteLogin && b.checkbox == Some(true)));

    // Missing #token= shows inline error and does NOT emit SwitchToRemoteMode.
    assert!(runtime.handle_text_commit("https://example.trycloudflare.com"));
    let _ = runtime.poll_actions();
    click_rt_modal_action(&runtime, 1024.0, 680.0, ModalAction::SubmitRemoteLogin);
    assert!(
        !runtime
            .poll_actions()
            .iter()
            .any(|a| matches!(a, ClientAction::SwitchToRemoteMode { .. }))
    );
    let prep_err = runtime
        .prepare_scene(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .unwrap();
    assert!(prep_err
        .scene
        .chrome
        .modal
        .unwrap()
        .static_labels
        .iter()
        .any(|l| l.danger && l.text.contains("#token=")));

    // Replace URL with failing 401 host URL + remember=true -> must NOT write remote_login.enc!
    let bad_url = format!("http://127.0.0.1:{bad_port}/#token=bad-secret-12345");
    assert_eq!(
        runtime.handle_key_down(KeyDownInput {
            mods: KeyMods::SUPER,
            key: Some(KeyCode::Char('a')),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None }),
        KeyOutcome::Consumed
    );
    runtime.handle_clipboard_paste(ClipboardPayload::Text(bad_url.clone()), false);
    // Verify #token= masking & Show/Hide toggle on RemoteLogin url field.
    let prep_masked = runtime
        .prepare_scene(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .unwrap();
    let masked_disp = prep_masked.scene.chrome.modal.unwrap().static_fields[0]
        .field
        .display_text();
    assert!(!masked_disp.contains("bad-secret-12345"));
    assert!(masked_disp.contains("#token=\u{2022}"));
    click_rt_modal_action(&runtime, 1024.0, 680.0, ModalAction::ToggleRemoteLoginReveal);
    let prep_rev = runtime
        .prepare_scene(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .unwrap();
    assert_eq!(
        prep_rev.scene.chrome.modal.unwrap().static_fields[0]
            .field
            .display_text(),
        bad_url
    );

    let _ = runtime.poll_actions();
    click_rt_modal_action(&runtime, 1024.0, 680.0, ModalAction::SubmitRemoteLogin);
    let switch_bad = runtime
        .poll_actions()
        .into_iter()
        .find_map(|a| match a {
            ClientAction::SwitchToRemoteMode { url, password } => Some((url, password)),
            _ => None,
        })
        .expect("valid remote URL must emit SwitchToRemoteMode");
    runtime.switch_to_remote(switch_bad.0, switch_bad.1);

    let mut saw_fail = false;
    for _ in 0..150 {
        if let Some(prep) = runtime.prepare_scene(
            PlatformChrome::MacOs,
            1024.0,
            680.0,
            2.0,
            8.0,
            16.0,
            None,
            0,
            None,
            true,
        ) && let Some(m) = prep.scene.chrome.modal
            && m.title == t(Language::En, StrKey::RemoteConnectFailedTitle)
        {
            assert!(
                m.static_buttons
                    .iter()
                    .any(|b| b.target == ModalAction::EditRemoteLoginUrl),
                "in-app login failure must show [Edit URL]"
            );
            saw_fail = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_fail, "expected RemoteConnectFailed on 401 host");
    assert_eq!(
        load_remembered_remote_url(&state_dir).unwrap(),
        None,
        "Detail B: failed login MUST NOT create or mutate remote_login.enc"
    );

    // Click [Edit URL] -> restores draft; replace with succeeding host URL + remember=true -> saves on first StateSnapshot!
    click_rt_modal_action(&runtime, 1024.0, 680.0, ModalAction::EditRemoteLoginUrl);
    let prep_edit = runtime
        .prepare_scene(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .unwrap();
    assert_eq!(
        prep_edit.scene.chrome.modal.unwrap().static_fields[0].field.text,
        bad_url,
        "[Edit URL] must restore the previous draft URL"
    );

    let ok_url = format!("http://127.0.0.1:{ok_port}/#token=good-secret-98765");
    assert_eq!(
        runtime.handle_key_down(KeyDownInput {
            mods: KeyMods::SUPER,
            key: Some(KeyCode::Char('a')),
            is_macos: true,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None }),
        KeyOutcome::Consumed
    );
    runtime.handle_clipboard_paste(ClipboardPayload::Text(ok_url.clone()), false);
    let _ = runtime.poll_actions();
    click_rt_modal_action(&runtime, 1024.0, 680.0, ModalAction::SubmitRemoteLogin);
    let switch_ok = runtime
        .poll_actions()
        .into_iter()
        .find_map(|a| match a {
            ClientAction::SwitchToRemoteMode { url, password } => Some((url, password)),
            _ => None,
        })
        .expect("SwitchToRemoteMode for ok host");
    runtime.switch_to_remote(switch_ok.0, switch_ok.1);

    let mut connected_ok = false;
    for _ in 0..150 {
        if runtime.active_workspace_id().as_deref() == Some("ws-ok")
            && !runtime_has_open_modal(&runtime)
            && load_remembered_remote_url(&state_dir).unwrap().as_deref() == Some(ok_url.as_str())
        {
            connected_ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(connected_ok, "must connect and auto-dismiss connecting modal on StateSnapshot");
    assert_eq!(
        load_remembered_remote_url(&state_dir).unwrap().as_deref(),
        Some(ok_url.as_str()),
        "Detail B: confirmed first StateSnapshot with remember=true must persist remote_login.enc"
    );

    // Re-login with remember=false -> upon confirmed StateSnapshot, clears remote_login.enc!
    runtime.execute(WindowCommand::OpenSettings(None));
    click_rt_modal_action(
        &runtime,
        1024.0,
        680.0,
        ModalAction::SelectSettingsCategory(SettingsCategory::Remote),
    );
    let _ = runtime.poll_actions();
    click_rt_modal_action(&runtime, 1024.0, 680.0, ModalAction::LogoutFromRemoteHost);
    assert!(runtime.poll_actions().contains(&ClientAction::SwitchToLocalMode));
    runtime.switch_to_local(Endpoint::Local {
        state_dir: state_dir.clone(),
    });
    runtime.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Remote)));
    click_rt_modal_action(
        &runtime,
        1024.0,
        680.0,
        ModalAction::OpenRemoteLoginFromSettings,
    );
    // Pre-filled from remote_login.enc with remember=true!
    let prep_prefill = runtime
        .prepare_scene(PlatformChrome::MacOs, 1024.0, 680.0, 2.0, 8.0, 16.0, None, 0, None, true)
        .unwrap();
    assert_eq!(
        prep_prefill.scene.chrome.modal.unwrap().static_fields[0].field.text,
        ok_url
    );
    // Uncheck Remember last login and submit -> clears remote_login.enc upon StateSnapshot!
    click_rt_modal_action(
        &runtime,
        1024.0,
        680.0,
        ModalAction::ToggleRememberRemoteLogin,
    );
    let _ = runtime.poll_actions();
    click_rt_modal_action(&runtime, 1024.0, 680.0, ModalAction::SubmitRemoteLogin);
    let switch_clear = runtime
        .poll_actions()
        .into_iter()
        .find_map(|a| match a {
            ClientAction::SwitchToRemoteMode { url, password } => Some((url, password)),
            _ => None,
        })
        .expect("SwitchToRemoteMode with remember=false");
    runtime.switch_to_remote(switch_clear.0, switch_clear.1);

    let mut cleared_ok = false;
    for _ in 0..150 {
        if runtime.active_workspace_id().as_deref() == Some("ws-ok")
            && !runtime_has_open_modal(&runtime)
            && load_remembered_remote_url(&state_dir).unwrap().is_none()
        {
            cleared_ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        cleared_ok,
        "Detail B: confirmed first StateSnapshot with remember=false must clear remote_login.enc"
    );

    let _ = stop_tx.send(true);
    runtime.close();
    let _ = srv_thread.join();
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[test]
fn test_settings_appearance_language_selector_9_languages_and_english_icon_names() {
    let mut view = make_view_with_state(
        Config::default(),
        vec![make_workspace("ws-1", Some("Main"), &["tab-1"])],
        vec![make_tab("tab-1", "ws-1", "Shell")],
        b"PROMPT> ",
    );

    // 1. Open Settings -> Appearance and verify Auto + all 9 native autonym buttons exist.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let scene_en = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    let modal_en = scene_en.chrome.modal.expect("Settings modal");
    assert!(modal_en
        .scroll_buttons
        .iter()
        .any(|b| b.target == ModalAction::SetLanguage(LanguagePreference::Auto)));
    for &lang in &Language::ALL {
        assert!(
            modal_en.scroll_buttons.iter().any(|b| {
                b.target == ModalAction::SetLanguage(LanguagePreference::Fixed(lang))
                    && b.label == lang.native_name()
            }),
            "Language selector missing native autonym button for {:?}",
            lang
        );
    }

    // 2. Switch across ZhCn, Ja, De, Ru -> emits CommitConfig, RebuildNativeMenus after commit,
    //    updates resolved_language & rendered UI strings with zero horizontal button clipping!
    for &lang in &[Language::ZhCn, Language::Ja, Language::De, Language::Ru] {
        let eff = hit_commit(
            &mut view,
            HitTarget::ModalItem(ModalAction::SetLanguage(LanguagePreference::Fixed(lang))),
        );
        assert!(
            eff.actions.contains(&ClientAction::RebuildNativeMenus),
            "switching language to {:?} must emit ClientAction::RebuildNativeMenus",
            lang
        );
        assert_eq!(view.resolved_language(), lang);
        assert!(eff.actions.iter().any(|a| matches!(
            a,
            ClientAction::ConfigChanged(cfg) if cfg.language == LanguagePreference::Fixed(lang)
        )));

        let scene = view
            .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
            .unwrap();
        let modal = scene.chrome.modal.expect("localized Settings modal");
        assert_eq!(modal.title, t(lang, StrKey::ChromeSettings));
        for btn in &modal.static_buttons {
            assert!(
                btn.rect.right() <= modal.modal_rect.right() + 0.5,
                "static button '{}' clipped past modal right edge for {:?}",
                btn.label,
                lang
            );
        }
    }

    // 3. Decision 3B: WorkspaceIconPicker keeps ALL 64 preset icon names & 8 category labels English
    //    even while UI language is Russian (or Chinese)!
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::Close));
    let _ = view.handle_hit_target(HitTarget::PopoverItem(
        PopoverAction::ToggleWorkspaceIconPicker("ws-1".to_string()),
    ));
    let scene_icons = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    let icon_modal = scene_icons
        .chrome
        .modal
        .expect("WorkspaceIconPicker modal");
    assert_eq!(icon_modal.scroll_icon_tiles.len(), WORKSPACE_ICONS.len());
    for (tile, meta) in icon_modal.scroll_icon_tiles.iter().zip(WORKSPACE_ICONS.iter()) {
        assert_eq!(
            tile.label, meta.label,
            "Decision 3B: preset workspace icon name must remain untranslated English"
        );
        assert_eq!(
            tile.category, meta.category,
            "Decision 3B: preset workspace icon category must remain untranslated English"
        );
    }
}

#[test]
fn test_theme_browser_more_button_and_dark_light_classification() {
    let cfg = Config {
        language: LanguagePreference::Fixed(Language::En),
        ..Config::default()
    };
    let mut view = make_view_with_state(
        cfg,
        vec![make_workspace("ws-1", Some("Work"), &["t1"])],
        vec![make_tab("t1", "ws-1", "Shell")],
        b"READY",
    );

    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenThemeBrowser));
    let scene_initial = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    let modal_initial = scene_initial.chrome.modal.expect("ThemeBrowser modal");
    assert_eq!(
        modal_initial.scroll_swatches.len(),
        14,
        "ThemeBrowser must show only the 14 curated themes before clicking More"
    );
    let more_btn = modal_initial
        .static_buttons
        .iter()
        .find(|b| b.target == ModalAction::ThemeBrowserShowMore)
        .expect("ThemeBrowser must display More (+N) button before expansion");
    assert!(
        more_btn.label.contains("+12"),
        "More button should report remaining merged Ghostty theme count, got '{}'",
        more_btn.label
    );

    // Filter Dark before More: shows curated Dark themes + hidden dark count in More button.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::ThemeBrowserSetFilter(
        dorat_client::ThemeFilter::Dark,
    )));
    let scene_dark_pre = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    let modal_dark_pre = scene_dark_pre.chrome.modal.unwrap();
    assert!(modal_dark_pre.scroll_swatches.iter().all(|sw| sw.swatch.is_dark));
    assert!(modal_dark_pre.scroll_swatches.len() < 14);
    assert!(
        modal_dark_pre
            .static_buttons
            .iter()
            .any(|b| b.target == ModalAction::ThemeBrowserShowMore)
    );

    // Click More -> reveals ALL dark themes under Dark filter, removes More button, and viewport-culls quads.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::ThemeBrowserShowMore));
    let scene_dark_all = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    let modal_dark_all = scene_dark_all.chrome.modal.as_ref().unwrap();
    assert!(
        modal_dark_all.scroll_swatches.len() > 800,
        "Dark filter after More must include >800 dark themes, got {}",
        modal_dark_all.scroll_swatches.len()
    );
    assert!(modal_dark_all.scroll_swatches.iter().all(|sw| sw.swatch.is_dark));
    assert!(
        !modal_dark_all
            .static_buttons
            .iter()
            .any(|b| b.target == ModalAction::ThemeBrowserShowMore),
        "More button must disappear once expanded"
    );
    let scroll_quad_count: usize = scene_dark_all
        .overlay_layers
        .iter()
        .map(|l| l.quads.len())
        .sum();
    assert!(
        scroll_quad_count < 600,
        "viewport culling must keep emitted quads bounded even with 900+ swatches (got {scroll_quad_count})"
    );

    // Filter Light after More -> shows >300 light themes, all classified !is_dark.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::ThemeBrowserSetFilter(
        dorat_client::ThemeFilter::Light,
    )));
    let scene_light_all = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    let modal_light_all = scene_light_all.chrome.modal.unwrap();
    assert!(
        modal_light_all.scroll_swatches.len() > 300,
        "Light filter after More must include >300 light themes, got {}",
        modal_light_all.scroll_swatches.len()
    );
    assert!(modal_light_all.scroll_swatches.iter().all(|sw| !sw.swatch.is_dark));
}

#[test]
fn test_font_browser_pins_bundled_fonts_above_system_fonts_and_workspace_menu_entries() {
    let cfg = Config {
        language: LanguagePreference::Fixed(Language::En),
        ..Config::default()
    };
    assert_eq!(cfg.font_family, "JetBrains Mono Regular");
    let mut view = make_view_with_state(
        cfg,
        vec![
            make_workspace("ws-1", Some("Code"), &["t1"]),
            make_workspace("ws-2", None, &[]),
        ],
        vec![make_tab("t1", "ws-1", "Shell")],
        b"READY",
    );

    view.set_available_fonts(vec![
        "Zed Mono".to_string(),
        "Alacritty Mono".to_string(),
        "Menlo".to_string(),
        "SF Mono".to_string(),
    ]);
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenFontBrowser));
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    let modal = scene.chrome.modal.expect("FontBrowser modal");
    let names: Vec<&str> = modal
        .scroll_font_rows
        .iter()
        .map(|r| r.font_name.as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "JetBrains Mono Regular",
            "JetBrains Mono Bold",
            "Alacritty Mono",
            "Menlo",
            "SF Mono",
            "Zed Mono",
        ]
    );
    let headers: Vec<&str> = modal.scroll_labels.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(headers, vec!["Built-in", "System"]);

    // Verify workspace list retains active workspace selection.
    assert!(!view.workspaces.is_empty());
    assert!(
        view.workspaces
            .iter()
            .any(|w| view.viewed_workspace_id.as_deref() == Some(w.id.as_str()))
    );
}

#[test]
fn test_settings_appearance_minimum_contrast_presets() {
    let mut view = make_view_with_state(
        Config::default(),
        vec![make_workspace("ws-1", Some("Main"), &["t1"])],
        vec![make_tab("t1", "ws-1", "Shell")],
        b"READY",
    );

    let now = std::time::Instant::now();
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let scene_initial = view
        .build_scene_at_scaled(
            PlatformChrome::Windows,
            1024.0,
            680.0,
            1.5,
            8.0,
            16.0,
            None,
            now,
        )
        .expect("initial Settings scene");
    assert!((scene_initial.terminal_snapped_grid.scale - 1.5).abs() < 1e-6);

    let modal_initial = scene_initial
        .chrome
        .modal
        .as_ref()
        .expect("Settings modal");
    assert!(
        modal_initial
            .scroll_labels
            .iter()
            .any(|l| l.text == "Minimum Contrast: 1.0"),
        "expected default minimum contrast label, got {:?}",
        modal_initial
            .scroll_labels
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
    );
    let btn_def = modal_initial
        .scroll_buttons
        .iter()
        .find(|b| b.target == ModalAction::SetMinimumContrast(MinimumContrastPreset::Default))
        .expect("1.0 preset button");
    let btn_sub = modal_initial
        .scroll_buttons
        .iter()
        .find(|b| b.target == ModalAction::SetMinimumContrast(MinimumContrastPreset::Subtle))
        .expect("1.1 preset button");
    let btn_read = modal_initial
        .scroll_buttons
        .iter()
        .find(|b| b.target == ModalAction::SetMinimumContrast(MinimumContrastPreset::Readable))
        .expect("3.0 preset button");
    assert_eq!(btn_def.label, "1.0");
    assert_eq!(btn_sub.label, "1.1");
    assert_eq!(btn_read.label, "3.0");
    assert!(btn_def.active && !btn_sub.active && !btn_read.active);
    assert!((btn_def.rect.w - btn_sub.rect.w).abs() < 0.01);
    assert!((btn_sub.rect.w - btn_read.rect.w).abs() < 0.01);

    // Clicking Readable (3.0) emits CommitConfig and updates local_config after complete_config_commit.
    let eff = hit_commit(
        &mut view,
        HitTarget::ModalItem(ModalAction::SetMinimumContrast(
            MinimumContrastPreset::Readable,
        )),
    );
    assert!(eff.actions.iter().any(|a| matches!(
        a,
        ClientAction::ConfigChanged(cfg) if (cfg.minimum_contrast - 3.0).abs() < 1e-5
    )));
    assert!((view.local_config.minimum_contrast - 3.0).abs() < 1e-5);

    let scene_readable = view
        .build_scene_at_scaled(
            PlatformChrome::Windows,
            1024.0,
            680.0,
            1.5,
            8.0,
            16.0,
            None,
            now,
        )
        .expect("updated Settings scene");
    let modal_readable = scene_readable
        .chrome
        .modal
        .as_ref()
        .expect("Settings modal");
    assert!(
        modal_readable
            .scroll_labels
            .iter()
            .any(|l| l.text == "Minimum Contrast: 3.0")
    );
    let btn_read_after = modal_readable
        .scroll_buttons
        .iter()
        .find(|b| b.target == ModalAction::SetMinimumContrast(MinimumContrastPreset::Readable))
        .expect("3.0 preset button");
    let btn_def_after = modal_readable
        .scroll_buttons
        .iter()
        .find(|b| b.target == ModalAction::SetMinimumContrast(MinimumContrastPreset::Default))
        .expect("1.0 preset button");
    assert!(btn_read_after.active && !btn_def_after.active);

    // Clicking Subtle (1.1) updates config & highlight cleanly.
    let _ = hit_commit(
        &mut view,
        HitTarget::ModalItem(ModalAction::SetMinimumContrast(
            MinimumContrastPreset::Subtle,
        )),
    );
    assert!((view.local_config.minimum_contrast - 1.1).abs() < 1e-5);
}

#[test]
fn test_theme_browser_has_only_three_filter_buttons_and_no_card_badges() {
    let cfg = Config {
        language: LanguagePreference::Fixed(Language::En),
        ..Config::default()
    };
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "Shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenThemeBrowser));

    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .expect("theme browser scene");
    let modal = scene.chrome.modal.as_ref().expect("theme browser modal");

    // Exactly 3 filter buttons ([All] [Dark] [Light]) spanning full inner_w on one row.
    let filter_btns: Vec<_> = modal
        .static_buttons
        .iter()
        .filter(|b| matches!(b.target, ModalAction::ThemeBrowserSetFilter(_)))
        .collect();
    assert_eq!(filter_btns.len(), 3);
    assert_eq!(
        filter_btns[0].target,
        ModalAction::ThemeBrowserSetFilter(ThemeFilter::All)
    );
    assert_eq!(
        filter_btns[1].target,
        ModalAction::ThemeBrowserSetFilter(ThemeFilter::Dark)
    );
    assert_eq!(
        filter_btns[2].target,
        ModalAction::ThemeBrowserSetFilter(ThemeFilter::Light)
    );
    let y0 = filter_btns[0].rect.y;
    for btn in &filter_btns {
        assert!((btn.rect.y - y0).abs() < 0.01, "all 3 filter buttons share one row");
    }
    assert!(
        (filter_btns[0].rect.x - (modal.modal_rect.x + 10.0)).abs() < 0.01,
        "first filter button starts at left inner edge"
    );
    assert!(
        (filter_btns[2].rect.right() - (modal.modal_rect.right() - 10.0)).abs() < 1.0,
        "third filter button spans full inner_w (right={}, modal_right={})",
        filter_btns[2].rect.right(),
        modal.modal_rect.right()
    );
    assert!(filter_btns[0].rect.right() < filter_btns[1].rect.x);
    assert!(filter_btns[1].rect.right() < filter_btns[2].rect.x);

    // No extra target-mode buttons exist in static_buttons (only 3 filters + optional More + Cancel + Apply).
    for btn in &modal.static_buttons {
        assert!(
            matches!(
                btn.target,
                ModalAction::ThemeBrowserSetFilter(_)
                    | ModalAction::ThemeBrowserShowMore
                    | ModalAction::ThemeBrowserCancel
                    | ModalAction::ThemeBrowserConfirm
            ),
            "unexpected button in ThemeBrowser: {:?}",
            btn.target
        );
    }

    // Swatch cards render only theme name UI text (no Dark/Light mode badge on the right).
    assert!(!modal.scroll_swatches.is_empty());
    let first_sw = &modal.scroll_swatches[0];
    let scroll_layer = scene
        .overlay_layers
        .iter()
        .find(|l| l.clip_rect == modal.scroll_viewport)
        .expect("theme browser scroll layer");
    let first_card_texts: Vec<_> = scroll_layer
        .ui_texts
        .iter()
        .filter(|t| {
            t.x >= first_sw.rect.x
                && t.x < first_sw.rect.right()
                && t.y >= first_sw.rect.y
                && t.y < first_sw.rect.bottom()
        })
        .collect();
    assert_eq!(
        first_card_texts.len(),
        1,
        "swatch card must render only the theme name with no trailing mode badge"
    );
    assert_eq!(
        first_card_texts[0].text, first_sw.swatch.name,
        "swatch card UI text run must carry the exact theme name"
    );
    assert!(
        scroll_layer.glyphs.is_empty(),
        "swatch card theme names must route to native UI text runs, not terminal glyphs"
    );
}

#[test]
fn test_workspace_popover_omits_tab_count_and_topbar_renders_far_right_workspace_title() {
    let cfg = Config {
        language: LanguagePreference::Fixed(Language::En),
        ..Config::default()
    };
    let ws1 = make_workspace("ws1", Some("Backend"), &["t1", "t2", "t3"]);
    let ws2 = make_workspace("ws2", None, &["t4", "t5"]);
    let tabs = vec![
        make_tab("t1", "ws1", "api"),
        make_tab("t2", "ws1", "worker"),
        make_tab("t3", "ws1", "db"),
    ];
    let mut view = make_view_with_state(cfg.clone(), vec![ws1.clone(), ws2.clone()], tabs.clone(), b"");

    // 1. Workspace popover displays workspace names directly (fallback DEFAULT_WORKSPACE_NAME) with NO tab count.
    let _ = view.execute(WindowCommand::ToggleWorkspacePopover);
    let mac = view
        .build_scene(PlatformChrome::MacOs, 1200.0, 800.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let pop = mac.popover.as_ref().expect("workspace popover");
    let ws1_btn = pop
        .items
        .iter()
        .find(|b| b.target == HitTarget::PopoverItem(PopoverAction::SelectWorkspace("ws1".into())))
        .expect("ws1 row");
    assert_eq!(ws1_btn.label, "Backend");
    assert!(!ws1_btn.label.contains("(3)"));

    let ws2_btn = pop
        .items
        .iter()
        .find(|b| b.target == HitTarget::PopoverItem(PopoverAction::SelectWorkspace("ws2".into())))
        .expect("ws2 row");
    assert_eq!(ws2_btn.label, DEFAULT_WORKSPACE_NAME);
    assert!(!ws2_btn.label.contains("(2)"));

    // 2. macOS right controls: `[+]` right-aligned to win_w - 8.0, and drag_gap_rect adjacent to `[+]`.
    assert!((mac.new_tab_button.rect.right() - (1200.0 - 8.0)).abs() < 0.01);
    assert!((mac.drag_gap_rect.right() - mac.new_tab_button.rect.x).abs() < 0.01);
    assert_eq!(mac.new_tab_button.rect.w, mac.settings_button.rect.w);
    assert_eq!(mac.new_tab_button.rect.h, mac.settings_button.rect.h);
    let _ = view.execute(WindowCommand::ToggleWorkspacePopover);
    let mac_no_pop = view
        .build_scene(PlatformChrome::MacOs, 1200.0, 800.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    assert_eq!(
        mac_no_pop.hit_test(
            mac_no_pop.new_tab_button.rect.x + mac_no_pop.new_tab_button.rect.w * 0.5,
            mac_no_pop.new_tab_button.rect.y + mac_no_pop.new_tab_button.rect.h * 0.5,
        ),
        HitTarget::NewTabButton
    );

    // 3. Windows right controls: `[+] [—][□][×]` with `[+]` right-aligned at cap_x0 - 8.0.
    let win = view
        .build_scene(PlatformChrome::Windows, 1200.0, 800.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let c_min = win.caption_min.as_ref().expect("Windows caption_min");
    assert!((win.new_tab_button.rect.right() - (c_min.rect.x - 8.0)).abs() < 0.01);
    assert!((win.drag_gap_rect.right() - win.new_tab_button.rect.x).abs() < 0.01);
    assert_eq!(
        win.hit_test(
            win.new_tab_button.rect.x + win.new_tab_button.rect.w * 0.5,
            win.new_tab_button.rect.y + win.new_tab_button.rect.h * 0.5,
        ),
        HitTarget::NewTabButton
    );

    // 3b. Many tabs never overlap new_tab_button.
    let many_tabs: Vec<_> = (0..12)
        .map(|i| make_tab(&format!("mt-{i}"), "ws1", &format!("tab-{i}")))
        .collect();
    let many_ids: Vec<&str> = Vec::new();
    let _ = many_ids;
    let many_ws = Workspace {
        tab_ids: many_tabs.iter().map(|t| t.id.clone()).collect(),
        ..ws1
    };
    let mut many_view = make_view_with_state(cfg.clone(), vec![many_ws, ws2], many_tabs, b"");
    let many_mac = many_view
        .build_scene(PlatformChrome::MacOs, 1000.0, 700.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    for tab in &many_mac.tabs {
        assert!(
            tab.rect.right() <= many_mac.new_tab_button.rect.x - 5.9,
            "tab right ({}) must stay clear of new_tab_button.x ({})",
            tab.rect.right(),
            many_mac.new_tab_button.rect.x
        );
    }

    // 4. Scene renders no workspace title glyphs in topbar, and icons render at expected size.
    let theme = resolve_theme_spec(&cfg.theme, true, &[]);
    let palette = derive_chrome_palette(&theme);
    let scene = build_scene_with_opts(
        None,
        mac_no_pop.clone(),
        &theme,
        &palette,
        8.0,
        16.0,
        1.0,
        true,
        None,
        0,
        dorat_client::SceneRenderOpts::default(),
    );
    let unexpected_target_h = (mac_no_pop.topbar_rect.h - 2.0).max(12.0);
    let ws_glyphs: Vec<_> = scene
        .overlay_glyphs
        .iter()
        .filter(|g| g.target_height_pt == Some(unexpected_target_h))
        .collect();
    assert!(ws_glyphs.is_empty(), "workspace title must not be rendered in tab bar");

    // 6. Topbar settings, tab close, and new-tab icons render at identical size (18x18pt).
    let settings_icon = scene
        .overlay_icons
        .iter()
        .find(|i| i.atlas == IconAtlasKind::Ui && i.icon_index == UiIconId::Settings.index())
        .expect("settings icon");
    let new_tab_icon = scene
        .overlay_icons
        .iter()
        .find(|i| i.atlas == IconAtlasKind::Ui && i.icon_index == UiIconId::Plus.index())
        .expect("new tab icon");
    let close_icons: Vec<_> = scene
        .overlay_icons
        .iter()
        .filter(|i| i.atlas == IconAtlasKind::Ui && i.icon_index == UiIconId::Close.index())
        .collect();
    assert!(!close_icons.is_empty(), "expected at least one tab close icon");
    assert_eq!(new_tab_icon.w, settings_icon.w);
    assert_eq!(new_tab_icon.h, settings_icon.h);
    for close_icon in &close_icons {
        assert_eq!(close_icon.w, settings_icon.w);
        assert_eq!(close_icon.h, settings_icon.h);
    }
}

#[test]
fn test_left_drag_release_auto_copies_and_preserves_selection() {
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "Shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 25,
        data: Bytes::from_static(b"hello dorat world\r\n"),
    })
    .unwrap();

    let mk = |action, button, mods, x_px, y_px, any_btn| MouseInput {
        action,
        button,
        mods,
        x_px,
        y_px,
        screen_w_px: 640,
        screen_h_px: 400,
        cell_w_px: 8,
        cell_h_px: 16,
        any_button_pressed: any_btn,
    };

    // A. Left-button drag releasing inside viewport auto-copies AND preserves selection.
    let _ = view.encode_mouse_with_effects(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 4.0, 4.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    let _ = view.encode_mouse_with_effects(
        mk(MouseAction::Motion, None, Mods::default(), 84.0, 4.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    let rel_inside = view.encode_mouse_with_effects(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 84.0, 4.0, false),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(
        rel_inside
            .actions
            .contains(&ClientAction::CopyClipboard("hello dorat".to_string())),
        "left drag release must auto-copy selected text, got {:?}",
        rel_inside.actions
    );
    assert_eq!(
        view.copy_selection().as_deref(),
        Some("hello dorat"),
        "selection must stay highlighted after auto-copy"
    );

    // B. Left-button drag releasing OUTSIDE viewport still finishes selection, auto-copies, and preserves selection (Carbon I5).
    let _ = view.encode_mouse_with_effects(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 52.0, 4.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    let _ = view.encode_mouse_with_effects(
        mk(MouseAction::Motion, None, Mods::default(), 132.0, 4.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    let rel_outside = view.encode_mouse_with_effects(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), -40.0, -20.0, false),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(
        rel_outside
            .actions
            .contains(&ClientAction::CopyClipboard("dorat world".to_string())),
        "left drag releasing outside viewport must still auto-copy, got {:?}",
        rel_outside.actions
    );
    assert_eq!(view.copy_selection().as_deref(), Some("dorat world"));

    // C. Plain click (start == end) clears selection and does NOT emit CopyClipboard.
    let _ = view.encode_mouse_with_effects(
        mk(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 4.0, 4.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    let rel_click = view.encode_mouse_with_effects(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 4.0, 4.0, false),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(
        !rel_click
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::CopyClipboard(_)))
    );
    assert!(view.copy_selection().is_none());

    // D. Shift-bypassed drag in TUI mouse reporting where Shift is released before mouse-up (Carbon I5).
    let _ = view.handle_server_frame(WireFrame::PtyOutput {
        tab_id: "t1".to_string(),
        seq: 2,
        data: Bytes::from_static(b"\x1b[?1000h\x1b[?1006h"),
    })
    .unwrap();
    let shift = Mods(Mods::SHIFT);
    let _ = view.encode_mouse_with_effects(
        mk(MouseAction::Press, Some(MouseButton::Left), shift, 4.0, 4.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    let _ = view.encode_mouse_with_effects(
        mk(MouseAction::Motion, None, shift, 36.0, 4.0, true),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    let rel_tui = view.encode_mouse_with_effects(
        mk(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 36.0, 4.0, false),
        (640.0, 400.0),
        (8.0, 16.0),
    );
    assert!(
        rel_tui.outbound.is_empty(),
        "finishing Shift-drag must not leak mouse release to TUI"
    );
    assert!(
        rel_tui
            .actions
            .contains(&ClientAction::CopyClipboard("hello".to_string()))
    );
    assert_eq!(view.copy_selection().as_deref(), Some("hello"));
}

#[test]
fn test_ui_font_settings_controls_and_32pt_adaptive_layout() {
    let initial_cfg = Config {
        language: LanguagePreference::Fixed(Language::En),
        ui_font_family: "Menlo".to_string(),
        ui_font_size: 31.0,
        ..Config::default()
    };

    let mut view = make_view_with_state(
        initial_cfg,
        vec![make_workspace("ws1", Some("Work"), &["t1"])],
        vec![make_tab("t1", "ws1", "Shell")],
        b"READY",
    );

    // 1. Open Settings -> Appearance and verify UI font controls exist & step up to 32.0 clamp.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let scene_31 = view
        .build_scene(PlatformChrome::MacOs, 1280.0, 860.0, 8.0, 16.0, None)
        .expect("settings 31pt scene");
    let modal_31 = scene_31.chrome.modal.as_ref().expect("settings modal");
    assert!(
        modal_31
            .scroll_labels
            .iter()
            .any(|l| l.text == "UI Font: Menlo (31pt)"),
        "expected SettingsUiFontSummary label, got {:?}",
        modal_31.scroll_labels
    );
    assert!(
        modal_31
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::OpenUiFontBrowser)
    );
    let inc_31 = modal_31
        .scroll_buttons
        .iter()
        .find(|b| b.target == ModalAction::UiFontSizeIncrease)
        .expect("UI A+ button");
    assert!(inc_31.enabled, "A+ must be enabled at 31pt");

    // Step 31 -> 32, then try stepping again -> strictly clamped at 32.0pt!
    let _ = hit_commit(
        &mut view,
        HitTarget::ModalItem(ModalAction::UiFontSizeIncrease),
    );
    assert_eq!(view.local_config.ui_font_size, MAX_UI_FONT_SIZE);
    let _ = hit_commit(
        &mut view,
        HitTarget::ModalItem(ModalAction::UiFontSizeIncrease),
    );
    assert_eq!(view.local_config.ui_font_size, 32.0);

    // At 32pt: A+ is disabled, topbar height adapts cleanly, and zero scrollable buttons overlap.
    let ui_32 = UiMetrics::from_font_size(32.0);
    let gen_before = view.dirty_gen();
    assert!(view.set_ui_font_metrics(ui_32.char_w + 0.5, ui_32.cell_h + 0.5));
    assert!(view.dirty_gen() > gen_before);

    let scene_32 = view
        .build_scene(PlatformChrome::MacOs, 1280.0, 860.0, 8.0, 16.0, None)
        .expect("settings 32pt scene");
    assert_eq!(
        scene_32.chrome.topbar_rect.h,
        TopBarMetrics::for_ui_font_size(32.0, true).height_pt
    );
    assert!(scene_32.chrome.topbar_rect.h >= 60.0);
    let modal_32 = scene_32.chrome.modal.as_ref().expect("settings modal 32pt");
    let inc_32 = modal_32
        .scroll_buttons
        .iter()
        .find(|b| b.target == ModalAction::UiFontSizeIncrease)
        .expect("UI A+ at 32pt");
    assert!(!inc_32.enabled, "UI A+ button must be disabled at 32.0pt");
    for i in 0..modal_32.scroll_buttons.len() {
        for j in (i + 1)..modal_32.scroll_buttons.len() {
            let a = modal_32.scroll_buttons[i].rect;
            let b = modal_32.scroll_buttons[j].rect;
            let overlaps = a.x < b.right() - 0.1
                && a.right() > b.x + 0.1
                && a.y < b.bottom() - 0.1
                && a.bottom() > b.y + 0.1;
            assert!(
                !overlaps,
                "32pt Settings buttons {i} ({:?}) and {j} ({:?}) overlapped: {a:?} vs {b:?}",
                modal_32.scroll_buttons[i].target,
                modal_32.scroll_buttons[j].target
            );
        }
    }

    // 2. Open UI FontBrowser -> emits RequestAllFontList, routes preview to UI atlas, zero ResizeTab!
    let open_ui_eff =
        view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenUiFontBrowser));
    assert!(open_ui_eff.actions.contains(&ClientAction::RequestAllFontList));

    view.set_available_all_fonts(vec![
        "SF Pro".to_string(),
        "Menlo".to_string(),
        "Helvetica Neue".to_string(),
    ]);
    let scene_ui_fb = view
        .build_scene(PlatformChrome::MacOs, 1280.0, 860.0, 8.0, 16.0, None)
        .expect("UI font browser scene");
    let ui_fb_modal = scene_ui_fb.chrome.modal.as_ref().expect("UI font browser");
    assert!(ui_fb_modal.font_preview_use_ui_font);
    let ui_preview_layer = scene_ui_fb
        .overlay_layers
        .iter()
        .find(|l| l.clip_rect == ui_fb_modal.font_preview_rect)
        .expect("UI font preview layer");
    assert!(!ui_preview_layer.ui_texts.is_empty());
    assert!(
        ui_preview_layer.glyphs.is_empty(),
        "UI FontBrowser preview panel must route sample text to native UI text runs"
    );

    // Click live preview emits SetUiFontPreview WITHOUT ResizeTab.
    let ui_preview_eff = view.handle_hit_target(HitTarget::ModalItem(
        ModalAction::FontBrowserSelectPreview("SF Pro".to_string()),
    ));
    assert!(
        ui_preview_eff
            .actions
            .contains(&ClientAction::SetUiFontPreview(Some("SF Pro".to_string())))
    );
    assert!(
        !ui_preview_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::ResizeTab { .. })
        )),
        "SetUiFontPreview MUST NOT send ResizeTab"
    );

    // Cancel rolls back SetUiFontPreview(None) and preserves original ui_font_family.
    let ui_cancel_eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FontBrowserCancel));
    assert!(ui_cancel_eff.actions.contains(&ClientAction::SetUiFontPreview(None)));
    assert_eq!(view.local_config.ui_font_family, "Menlo");

    // Re-open UI FontBrowser (cached list -> no redundant RequestAllFontList) and confirm "SF Pro".
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let reopen_eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenUiFontBrowser));
    assert!(!reopen_eff.actions.contains(&ClientAction::RequestAllFontList));
    let _ = view.handle_hit_target(HitTarget::ModalItem(
        ModalAction::FontBrowserSelectPreview("SF Pro".to_string()),
    ));
    let ui_confirm_eff =
        hit_commit(&mut view, HitTarget::ModalItem(ModalAction::FontBrowserConfirm));
    assert!(ui_confirm_eff.actions.contains(&ClientAction::SetUiFontPreview(None)));
    assert!(ui_confirm_eff.actions.iter().any(|a| matches!(
        a,
        ClientAction::ConfigChanged(cfg) if cfg.ui_font_family == "SF Pro" && cfg.ui_font_size == 32.0
    )));
    assert_eq!(view.local_config.ui_font_family, "SF Pro");
    assert_eq!(view.local_config.ui_font_size, 32.0);

    // 3. Terminal FontBrowser preview panel routes sample code lines to terminal atlas (`use_ui_font == false`, Carbon C3).
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::OpenFontBrowser));
    let scene_term_fb = view
        .build_scene(PlatformChrome::MacOs, 1280.0, 860.0, 8.0, 16.0, None)
        .expect("Terminal font browser scene");
    let term_fb_modal = scene_term_fb
        .chrome
        .modal
        .as_ref()
        .expect("Terminal font browser");
    assert!(!term_fb_modal.font_preview_use_ui_font);
    let term_preview_layer = scene_term_fb
        .overlay_layers
        .iter()
        .find(|l| l.clip_rect == term_fb_modal.font_preview_rect)
        .expect("Terminal font preview layer");
    assert!(
        term_preview_layer.glyphs.iter().any(|g| !g.use_ui_font),
        "Terminal FontBrowser preview sample lines must route to terminal font atlas"
    );

    // 4. UI font size reset restores DEFAULT_UI_FONT_SIZE (13.0).
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = hit_commit(
        &mut view,
        HitTarget::ModalItem(ModalAction::UiFontSizeReset),
    );
    assert_eq!(view.local_config.ui_font_size, DEFAULT_UI_FONT_SIZE);
}

#[test]
fn test_tab_crt_monitor_status_icons_and_agent_priority() {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use dorat_client::WindowSessionView;
    use dorat_core::icons::tab_status_icon_frame_index;
    use dorat_core::protocol::WireFrame;
    use dorat_core::workspace::{PaneRuntimeStatus, ShellState, TabStatusIcon};

    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let epoch = view.anim_epoch();

    let ws = make_workspace("ws1", Some("Work"), &["t1"]);
    let mut tab = make_tab("t1", "ws1", "zsh");
    tab.runtime_status = PaneRuntimeStatus {
        shell_state: ShellState::Prompt,
        foreground_process: Some("zsh".into()),
        foreground_pgid: Some(1234),
        output_bytes_per_sec: 0,
        high_output: false,
        last_exit_code: Some(0),
        ..PaneRuntimeStatus::default()
    };
    let snap = ServerControl::StateSnapshot {
        workspaces: vec![ws],
        tabs: vec![tab],
        tab_sizes: BTreeMap::new(),
        active_workspace_id: Some("ws1".to_string()),
        closed_tab_count: 0,
    };
    let _ = view.handle_server_frame(WireFrame::server_control(&snap).unwrap())
        .unwrap();

    // 0. Default / Unknown shell_state -> static green CRT monitor (ShellPrompt).
    assert_eq!(
        TabStatusIcon::resolve(TabAgentStatus::None, &PaneRuntimeStatus::default()),
        Some(TabStatusIcon::ShellPrompt)
    );

    // 1. ShellPrompt -> static green CRT monitor (row 5, frame 40), zero animation timer.
    assert_eq!(view.active_animation_interval_ms(), None);
    let scene_prompt = view
        .build_scene_at(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None, epoch)
        .unwrap();
    let prompt_icon = scene_prompt
        .overlay_icons
        .iter()
        .find(|i| i.atlas == IconAtlasKind::Status)
        .expect("CRT prompt icon");
    assert_eq!(
        prompt_icon.icon_index,
        tab_status_icon_frame_index(TabStatusIcon::ShellPrompt, 0).unwrap()
    );
    assert!((prompt_icon.h - 20.0).abs() < 0.01);

    // 2. ShellRunning -> light/dark yellow cycling CRT monitor (row 6, frames 48..55), 125ms step.
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::TabStatus {
            tab_id: "t1".to_string(),
            status: TabAgentStatus::None,
            runtime_status: PaneRuntimeStatus {
                shell_state: ShellState::Running,
                foreground_process: Some("cargo".into()),
                foreground_pgid: Some(2345),
                output_bytes_per_sec: 1024,
                high_output: false,
                last_exit_code: Some(0),
                ..PaneRuntimeStatus::default()
            },
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(view.active_animation_interval_ms(), Some(125));
    let scene_run = view
        .build_scene_at(
            PlatformChrome::MacOs,
            1024.0,
            720.0,
            8.0,
            16.0,
            None,
            epoch + Duration::from_millis(125),
        )
        .unwrap();
    let run_icon = scene_run
        .overlay_icons
        .iter()
        .find(|i| i.atlas == IconAtlasKind::Status)
        .expect("CRT running icon");
    assert_eq!(
        run_icon.icon_index,
        tab_status_icon_frame_index(TabStatusIcon::ShellRunning, 1).unwrap()
    );

    // 3. HighOutput -> red/purple alternating blink CRT monitor (row 7, frames 56..63), overrides ShellRunning.
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::TabStatus {
            tab_id: "t1".to_string(),
            status: TabAgentStatus::None,
            runtime_status: PaneRuntimeStatus {
                shell_state: ShellState::Running,
                foreground_process: Some("yes".into()),
                foreground_pgid: Some(3456),
                output_bytes_per_sec: 100 * 1024,
                high_output: true,
                last_exit_code: Some(0),
                ..PaneRuntimeStatus::default()
            },
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(view.active_animation_interval_ms(), Some(125));
    let scene_high = view
        .build_scene_at(
            PlatformChrome::MacOs,
            1024.0,
            720.0,
            8.0,
            16.0,
            None,
            epoch + Duration::from_millis(250),
        )
        .unwrap();
    let high_icon = scene_high
        .overlay_icons
        .iter()
        .find(|i| i.atlas == IconAtlasKind::Status)
        .expect("CRT high-output icon");
    assert_eq!(
        high_icon.icon_index,
        tab_status_icon_frame_index(TabStatusIcon::HighOutput, 2).unwrap()
    );

    // 4. Coding agent status has higher priority than HighOutput / ShellRunning / ShellPrompt.
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::TabStatus {
            tab_id: "t1".to_string(),
            status: TabAgentStatus::Working,
            runtime_status: PaneRuntimeStatus {
                shell_state: ShellState::Running,
                foreground_process: Some("codex".into()),
                foreground_pgid: Some(4567),
                output_bytes_per_sec: 100 * 1024,
                high_output: true,
                last_exit_code: Some(0),
                ..PaneRuntimeStatus::default()
            },
        })
        .unwrap(),
    )
    .unwrap();
    let scene_agent = view
        .build_scene_at(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None, epoch)
        .unwrap();
    let agent_icon = scene_agent
        .overlay_icons
        .iter()
        .find(|i| i.atlas == IconAtlasKind::Status)
        .expect("agent icon");
    assert_eq!(
        agent_icon.icon_index,
        tab_status_icon_frame_index(TabStatusIcon::Agent(TabAgentStatus::Working), 0).unwrap()
    );
    assert!((agent_icon.h - prompt_icon.h).abs() < 0.01);
}

// ===========================================================================
// Wave 2 Unified UI & Track 7 Content Tests (Tracks 1, 2, 4/#23, 5, 6, 7)
// ===========================================================================

#[test]
fn ssh_popover_layout_keyboard_windowing_and_hot_reload_clamp() {
    use dorat_core::config::SshHostConfig;

    // 1. Empty SSH list renders hint notice + Manage button, right-aligned to `+` and clamped.
    let mut empty_view = WindowSessionView::new(
        ClientKind::LocalDesktop,
        Config {
            language: LanguagePreference::Fixed(Language::En),
            ..Config::default()
        },
        true,
        None,
    );
    let _ = empty_view.execute(WindowCommand::ToggleSshPopover);
    let layout = empty_view
        .build_scene(PlatformChrome::MacOs, 800.0, 600.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let pop = layout.popover.expect("SshHosts popover");
    assert_eq!(pop.kind, PopoverKind::SshHosts);
    assert_eq!(pop.notices.len(), 1);
    assert_eq!(pop.items.len(), 1);
    assert_eq!(
        pop.items[0].target,
        HitTarget::PopoverItem(PopoverAction::OpenSshSettings)
    );
    assert!(pop.rect.x >= 8.0 && pop.rect.right() <= 800.0 - 8.0 + 0.01);

    // 2. Long list (20 hosts) in compact 300pt window slices to max_visible_ssh_hosts + pinned Manage.
    let cfg = Config {
        language: LanguagePreference::Fixed(Language::En),
        ssh_hosts: (0..20)
            .map(|i| SshHostConfig {
                title: format!("Host-{i:02}"),
                command: format!("ssh host-{i:02}"),
            })
            .collect(),
        ..Config::default()
    };
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg.clone(), true, None);
    let _ = view.build_scene(PlatformChrome::MacOs, 800.0, 300.0, 8.0, 16.0, None);
    let _ = view.execute(WindowCommand::ToggleSshPopover);
    let compact = view
        .build_scene(PlatformChrome::MacOs, 800.0, 300.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let compact_pop = compact.popover.expect("compact SshHosts popover");
    let max_vis = dorat_client::max_visible_ssh_hosts(
        300.0,
        compact.topbar_rect.bottom() + 4.0,
        &UiMetrics::from_font_size(cfg.ui_font_size),
    );
    assert_eq!(compact_pop.items.len(), max_vis + 1);
    assert_eq!(
        compact_pop.items.last().unwrap().target,
        HitTarget::PopoverItem(PopoverAction::OpenSshSettings)
    );

    // 3. Keyboard wrap & scroll advance + hot-reload shrink clamps safely.
    for _ in 0..10 {
        view.move_ssh_popover_selection(1);
    }
    assert_eq!(view.ssh_popover_selected_index(), 10);
    assert!(view.ssh_popover_scroll_offset() > 0);
    let pop_rect = compact_pop.rect;
    assert!(view.handle_modal_scroll(
        pop_rect.x + 12.0,
        pop_rect.y + 40.0,
        20.0,
    ));

    let mut shrunk = cfg;
    shrunk.ssh_hosts.truncate(2);
    assert!(view.reload_local_config(shrunk));
    assert!(view.ssh_popover_selected_index() <= 2);
    assert_eq!(view.ssh_popover_scroll_offset(), 0);
}

#[test]
fn ssh_popover_keyboard_enter_connects_and_settings_ssh_crud_persists() {
    use dorat_core::config::SshHostConfig;

    let cfg = Config {
        ssh_hosts: vec![SshHostConfig {
            title: "Staging".to_string(),
            command: "ssh deploy@staging".to_string(),
        }],
        keybindings: dorat_core::keybindings::KeybindingsConfig::platform_defaults(true),
        ..Config::default()
    };
    let mut view = make_view_with_state(
        cfg,
        vec![make_workspace("ws1", Some("Work"), &["t1"])],
        vec![make_tab("t1", "ws1", "shell")],
        b"ready",
    );
    view.is_macos = true;

    // 1. Open SSH menu via OpenSshMenu shortcut (Cmd+Shift+S on macOS), Enter connects host 0.
    assert!(
        key_consumed(
            &mut view,
            KeyMods {
                super_key: true,
                shift: true,
                ..KeyMods::NONE
            },
            KeyCode::Char('s'),
            true,
        )
        .0
    );
    let (consumed, enter_eff) = key_consumed(&mut view, KeyMods::NONE, KeyCode::Enter, true);
    assert!(consumed);
    assert!(
        enter_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::CreateTab {
                custom_title: Some(ref t),
                initial_command: Some(ref cmd),
                ..
            }) if t == "Staging" && cmd == "ssh deploy@staging"
        )),
        "expected CreateTab with SSH custom_title and initial_command"
    );

    // 2. Open Settings -> SSH category, test validation, add, edit, delete + index shift, and SaveSettings.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Ssh,
    )));

    // Empty submission rejected (config stays unchanged at 1 host).
    let _ = hit_commit(&mut view, HitTarget::ModalItem(ModalAction::SaveSshHost));
    assert_eq!(view.local_config.ssh_hosts.len(), 1);

    // Bottom SaveSettings on empty SSH draft succeeds cleanly without error.
    let _ = hit_commit(&mut view, HitTarget::ModalItem(ModalAction::SaveSettings));
    assert_eq!(view.local_config.ssh_hosts.len(), 1);

    // Focus title, type "Prod", Tab to command, type "ssh prod", press Enter to save!
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FocusSettingsField(
        SettingsFieldId::SshHostTitle,
    )));
    assert!(view.handle_text_commit("Prod"));
    assert!(key_consumed(&mut view, KeyMods::NONE, KeyCode::Tab, true).0);
    assert!(view.handle_text_commit("ssh prod"));
    let (ok, save_eff) = key_consumed(&mut view, KeyMods::NONE, KeyCode::Enter, true);
    assert!(ok);
    let _ = commit_config_ops(&mut view, save_eff);

    assert_eq!(view.local_config.ssh_hosts.len(), 2);
    assert_eq!(view.local_config.ssh_hosts[1].title, "Prod");
    assert_eq!(view.local_config.ssh_hosts[1].command, "ssh prod");

    // Edit host 1, then delete host 0 -> editing_ssh_index shifts 1 -> 0; Save updates host 0!
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::EditSshHost(1)));
    let _ = hit_commit(
        &mut view,
        HitTarget::ModalItem(ModalAction::DeleteSshHost(0)),
    );
    assert_eq!(view.local_config.ssh_hosts.len(), 1);
    assert_eq!(view.local_config.ssh_hosts[0].title, "Prod");
    assert!(view.handle_text_commit("-2"));
    let _ = hit_commit(&mut view, HitTarget::ModalItem(ModalAction::SaveSshHost));
    assert_eq!(view.local_config.ssh_hosts.len(), 1);
    assert_eq!(view.local_config.ssh_hosts[0].title, "Prod-2");
}

#[test]
fn test_settings_terminal_six_card_order_and_history_encrypt_toggle_persist() {
    use dorat_core::config::{
        ConfirmCloseTabMode, CursorBlinkMode, CursorStyleConfig, NotificationPolicy,
        PowerSavingMode, TaskFamily,
    };

    let mut view = make_view_with_state(
        Config::default(),
        vec![make_workspace("ws1", Some("Work"), &["t1"])],
        vec![make_tab("t1", "ws1", "shell")],
        b"ready",
    );

    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Terminal,
    )));

    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .expect("Terminal settings scene");
    let modal = scene.chrome.modal.as_ref().expect("Settings modal");

    // Verify exact Blueprint P1-6 6-card order in SettingsCategory::Terminal!
    let titles: Vec<&str> = modal
        .scroll_cards
        .iter()
        .filter_map(|c| c.title.as_deref())
        .collect();
    assert_eq!(
        titles,
        vec![
            t(Language::En, StrKey::SettingsShellBufferCardTitle),
            t(Language::En, StrKey::SettingsCursorCardTitle),
            t(Language::En, StrKey::SettingsPerformanceCardTitle),
            t(Language::En, StrKey::SettingsNotificationsCardTitle),
            t(Language::En, StrKey::SettingsTaskDetectionCardTitle),
            t(Language::En, StrKey::SettingsServerConfigCardTitle),
        ],
        "SettingsCategory::Terminal must strictly follow the 6-card order"
    );

    // Click controls across Tracks 2, 4, 6 and verify commit updates local_config.
    for action in [
        ModalAction::SetConfirmCloseTabMode(ConfirmCloseTabMode::Always),
        ModalAction::SetCursorStyle(CursorStyleConfig::Bar),
        ModalAction::SetCursorBlink(CursorBlinkMode::Breathing),
        ModalAction::ToggleSmoothScroll,
        ModalAction::SetPowerSavingMode(PowerSavingMode::Always),
        ModalAction::SetAgentNotificationPolicy(NotificationPolicy::BlockedAndDone),
        ModalAction::SetTaskNotificationPolicy(NotificationPolicy::Off),
        ModalAction::ToggleIncludePromptSummary,
        ModalAction::ToggleTaskFamily(TaskFamily::Infra),
    ] {
        let _ = hit_commit(&mut view, HitTarget::ModalItem(action));
    }

    // Switch to Settings -> History and toggle encrypt_scrollback.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::History,
    )));
    let hist_scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .expect("History settings scene");
    let hist_modal = hist_scene.chrome.modal.as_ref().expect("History modal");
    assert!(
        hist_modal
            .scroll_buttons
            .iter()
            .any(|b| b.target == ModalAction::ToggleHistoryEncryptScrollback && !b.active),
        "encrypt_scrollback toggle should initially be off"
    );
    assert!(
        hist_modal
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("AES-256-GCM")),
        "History encrypt hint should mention AES-256-GCM"
    );
    let _ = hit_commit(
        &mut view,
        HitTarget::ModalItem(ModalAction::ToggleHistoryEncryptScrollback),
    );

    let cfg = &view.local_config;
    assert_eq!(cfg.confirm_close_tab, ConfirmCloseTabMode::Always);
    assert_eq!(cfg.cursor_style, CursorStyleConfig::Bar);
    assert_eq!(cfg.cursor_blink, CursorBlinkMode::Breathing);
    assert!(!cfg.smooth_scroll);
    assert_eq!(cfg.power_saving_mode, PowerSavingMode::Always);
    assert_eq!(cfg.notifications.agent_policy, NotificationPolicy::BlockedAndDone);
    assert_eq!(cfg.notifications.task_policy, NotificationPolicy::Off);
    assert!(!cfg.notifications.include_prompt_summary);
    assert!(!cfg.tasks.infra);
    assert!(cfg.history.encrypt_scrollback);
}

#[test]
fn test_confirm_close_tab_second_shortcut_and_esc_in_runtime() {
    use dorat_core::workspace::{PaneRuntimeStatus, ShellState};

    let mut busy_tab = make_tab("t1", "ws1", "codex");
    busy_tab.cwd = Some("/tmp/proj".to_string());
    busy_tab.agent_status = TabAgentStatus::Working;
    busy_tab.runtime_status = PaneRuntimeStatus {
        shell_state: ShellState::Running,
        foreground_process: Some("cargo".to_string()),
        foreground_is_child: true,
        active_agent_name: Some("Codex".to_string()),
        ..PaneRuntimeStatus::default()
    };

    let mut view = make_view_with_state(
        Config {
            keybindings: dorat_core::keybindings::KeybindingsConfig::platform_defaults(true),
            ..Config::default()
        },
        vec![make_workspace("ws1", Some("Work"), &["t1"])],
        vec![busy_tab],
        b"running...",
    );
    view.is_macos = true;

    // 1. First Cmd+W opens ConfirmCloseTab without sending CloseTab.
    let (c1, eff1) = key_consumed(&mut view, KeyMods::SUPER, KeyCode::Char('w'), true);
    assert!(c1);
    assert!(view_has_blocking_overlay(&mut view));
    assert!(
        !eff1.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::CloseTab { .. })
        )),
        "first CloseTab shortcut must guard, not immediately close"
    );

    // 2. Escape dismisses ConfirmCloseTab cleanly with zero CloseTab sent.
    let (esc_ok, esc_eff) = key_consumed(&mut view, KeyMods::NONE, KeyCode::Escape, true);
    assert!(esc_ok);
    assert!(!view_has_blocking_overlay(&mut view));
    assert!(!esc_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::CloseTab { .. })
    )));

    // 3. Re-open with Cmd+W, then press Cmd+W a SECOND time -> immediately sends CloseTab!
    assert!(key_consumed(&mut view, KeyMods::SUPER, KeyCode::Char('w'), true).0);
    assert!(view_has_blocking_overlay(&mut view));
    let (c2, eff2) = key_consumed(&mut view, KeyMods::SUPER, KeyCode::Char('w'), true);
    assert!(c2);
    assert!(!view_has_blocking_overlay(&mut view));
    assert!(eff2.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::CloseTab { ref tab_id }) if tab_id == "t1"
    )));
}

#[test]
fn test_underlined_relative_file_link_resolves_cwd_strips_line_and_opens_local_path() {
    use dorat_client::{LocalFileContext, match_at_with_context_and_exists};

    let tmp = std::env::temp_dir().join(format!("dorat-track7-files-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::create_dir_all(tmp.join("docs")).unwrap();
    let rs_file = tmp.join("src/my_module_test.rs");
    let md_file = tmp.join("docs/My Spec.md");
    std::fs::write(&rs_file, "fn main() {}\n").unwrap();
    std::fs::write(&md_file, "# spec\n").unwrap();
    let cwd_str = tmp.to_string_lossy().into_owned();

    // 1. Unit-level content_processor tests: SGR-underlined relative path with `_` & `:42:8`,
    //    underlined filename with spaces, whole-sentence underline tokenization fallback,
    //    non-existent path rejection, and zero FFI/stat on horizontal hover!
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 10,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    term.vt_write(b"\x1b[4msrc/my_module_test.rs:42:8\x1b[24m\r\n");
    term.vt_write(b"\x1b[4mdocs/My Spec.md#L10-L20\x1b[24m\r\n");
    term.vt_write(b"\x1b[4mEdited src/my_module_test.rs cleanly\x1b[24m\r\n");
    term.vt_write(b"\x1b[4msrc/does_not_exist.rs\x1b[24m\r\n");

    let mut cache = LogicalLineCache::new();
    let ctx = LocalFileContext {
        cwd: Some(&cwd_str),
        allow_local_files: true,
    };

    let m0 = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 5, 0, ctx, |p| {
        p.exists()
    })
    .expect("underlined relative .rs file with :42:8");
    assert_eq!(
        m0.action,
        ContentAction::OpenLocalFile {
            path: rs_file.clone(),
            line: Some(42),
            col: Some(8),
            is_explicit_underline: true,
        }
    );
    let ffi_after = cache.ffi_reads();
    let stats_after = cache.stat_checks();
    let m0_again = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 10, 0, ctx, |p| {
        p.exists()
    });
    assert_eq!(m0_again, Some(m0));
    assert_eq!(cache.ffi_reads(), ffi_after, "zero FFI reads on horizontal hover");
    assert_eq!(cache.stat_checks(), stats_after, "zero stat() checks on horizontal hover");

    let m1 = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 6, 1, ctx, |p| {
        p.exists()
    })
    .expect("underlined filename with space + #L10-L20");
    assert_eq!(
        m1.action,
        ContentAction::OpenLocalFile {
            path: md_file.clone(),
            line: Some(10),
            col: None,
            is_explicit_underline: true,
        }
    );

    // Whole underlined sentence fallback: "Edited " is not matched, "src/my_module_test.rs" IS matched!
    assert!(
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 1, 2, ctx, |p| p.exists())
            .is_none()
    );
    let m2 = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 10, 2, ctx, |p| {
        p.exists()
    })
    .expect("tokenized path inside underlined sentence");
    assert_eq!(
        m2.action,
        ContentAction::OpenLocalFile {
            path: rs_file.clone(),
            line: None,
            col: None,
            is_explicit_underline: true,
        }
    );

    // Non-existent path never matches.
    assert!(
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 5, 3, ctx, |p| p.exists())
            .is_none()
    );

    // 2. End-to-end WindowSessionView click in Smart mode emits ClientAction::OpenLocalPath!
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let mut tab = make_tab("t1", "ws1", "agent");
    tab.cwd = Some(cwd_str.clone());
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![tab],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 10,
        data: Bytes::from_static(b"\x1b[4msrc/my_module_test.rs:42\x1b[24m\r\nhttps://plain.example.com"),
    })
    .unwrap();

    let mk_mouse = |action, button, mods, x_px, y_px, any_btn| MouseInput {
        action,
        button,
        mods,
        x_px,
        y_px,
        screen_w_px: 640,
        screen_h_px: 160,
        cell_w_px: 8,
        cell_h_px: 16,
        any_button_pressed: any_btn,
    };

    // Clicking underlined relative file in Smart mode without Cmd opens local path directly!
    let _ = view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 20.0, 4.0, true),
        (640.0, 160.0),
        (8.0, 16.0),
    );
    let rel = view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 20.0, 4.0, false),
        (640.0, 160.0),
        (8.0, 16.0),
    );
    assert!(
        rel.actions.contains(&ClientAction::OpenLocalPath(rs_file.clone())),
        "expected OpenLocalPath for underlined relative file, got: {:?}",
        rel.actions
    );

    // 3. Hovering plain URL in Smart mode WITHOUT Cmd still populates hovered_url (visual highlight)
    //    while keeping cursor_hand_active == false until Cmd is held!
    let hover_plain = view.encode_mouse_with_effects(
        mk_mouse(MouseAction::Motion, None, Mods::default(), 20.0, 20.0, false),
        (640.0, 160.0),
        (8.0, 16.0),
    );
    assert!(
        view.hovered_url().is_some(),
        "plain URL must visually highlight on hover even in Smart mode without Cmd"
    );
    assert!(
        !view.cursor_hand_active(),
        "Smart mode must NOT set hand cursor on plain URL without Cmd"
    );
    assert!(!hover_plain.actions.contains(&ClientAction::SetCursorHand(true)));
    let open_mod = if cfg!(target_os = "macos") {
        KeyMods::SUPER
    } else {
        KeyMods::CTRL
    };
    let mod_on = view.on_modifiers_changed(open_mod);
    assert!(mod_on.contains(&ClientAction::SetCursorHand(true)));
    assert!(view.cursor_hand_active());

    let _ = std::fs::remove_dir_all(&tmp);
}

fn local_path_to_file_uri(path: &std::path::Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

#[test]
fn test_osc8_file_url_and_remote_session_disables_local_file_open() {
    use dorat_client::{LocalFileContext, match_at_with_context_and_exists};

    let tmp = std::env::temp_dir().join(format!("dorat-track7-osc8-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let fpath = tmp.join("hello_world.txt");
    std::fs::write(&fpath, "hi\n").unwrap();
    let cwd_str = tmp.to_string_lossy().into_owned();
    let file_uri = local_path_to_file_uri(&fpath);

    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 5,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    term.vt_write(format!("\x1b]8;;{file_uri}\x1b\\open_me\x1b]8;;\x1b\\\r\n\x1b[4mhello_world.txt\x1b[24m").as_bytes());

    // Local context matches OSC 8 file:// and underlined relative file.
    let mut cache = LogicalLineCache::new();
    let local_ctx = LocalFileContext {
        cwd: Some(&cwd_str),
        allow_local_files: true,
    };
    let hit = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 2, 0, local_ctx, |p| {
        p.exists()
    })
    .expect("OSC 8 file:// match in local mode");
    assert_eq!(
        hit.action,
        ContentAction::OpenLocalFile {
            path: fpath.clone(),
            line: None,
            col: None,
            is_explicit_underline: true,
        }
    );

    // Remote context (allow_local_files == false) strictly rejects BOTH OSC 8 file:// and local paths!
    let remote_ctx = LocalFileContext {
        cwd: Some(&cwd_str),
        allow_local_files: false,
    };
    assert!(
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 2, 0, remote_ctx, |p| {
            p.exists()
        })
        .is_none(),
        "remote session must never match OSC 8 file://"
    );
    assert!(
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 2, 1, remote_ctx, |p| {
            p.exists()
        })
        .is_none(),
        "remote session must never match local relative files"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn test_p1_4_unc_and_device_paths_rejected_with_zero_stat_calls() {
    use dorat_client::{LocalFileContext, match_at_with_context_and_exists};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut term = Terminal::new(
        TerminalConfig {
            cols: 120,
            rows: 12,
            ..TerminalConfig::default()
        },
        None,
    )
    .unwrap();
    let lines = [
        r"\\evil\share\secret.txt",
        "//evil/share/secret.txt",
        r"\\?\UNC\evil\share\secret.txt",
        r"\\.\pipe\malicious",
        r"/\evil\share\secret.txt",
        "\x1b[4m\\\\evil\\share\\underlined.rs\x1b[24m",
        "\x1b[4m//evil/share/underlined.rs\x1b[24m",
        "\x1b]8;;file:////evil/share/secret.txt\x1b\\osc8_unc1\x1b]8;;\x1b\\",
        "\x1b]8;;file://localhost//evil/share/secret.txt\x1b\\osc8_unc2\x1b]8;;\x1b\\",
        "\x1b]8;;file:///%5C%5Cevil%5Cshare%5Csecret.txt\x1b\\osc8_unc3\x1b]8;;\x1b\\",
    ];
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            term.vt_write(b"\r\n");
        }
        term.vt_write(line.as_bytes());
    }

    let stat_calls = AtomicUsize::new(0);
    let mut cache = LogicalLineCache::new();
    let ctx = LocalFileContext {
        cwd: Some("/tmp"),
        allow_local_files: true,
    };
    for row in 0..(lines.len() as u16) {
        for col in [0u16, 2, 5, 10] {
            let hit =
                match_at_with_context_and_exists(&term, &mut cache, "t-unc", 1, col, row, ctx, |_| {
                    stat_calls.fetch_add(1, Ordering::SeqCst);
                    true
                });
            assert!(
                hit.is_none(),
                "P1-4: UNC/device path on row {row} col {col} must never match; got {hit:?}"
            );
        }
    }
    assert_eq!(
        stat_calls.load(Ordering::SeqCst),
        0,
        "P1-4: hovering UNC/device/file://// paths must invoke stat() 0 times"
    );
    assert_eq!(cache.stat_checks(), 0);
}

#[test]
fn test_p2_5_history_encryption_paused_status_surfaces_in_settings_and_popover() {
    use dorat_client::{PlatformChrome, SettingsCategory, WindowSessionView};

    let cfg = Config {
        language: dorat_core::i18n::LanguagePreference::Fixed(dorat_core::i18n::Language::En),
        ..Config::default()
    };
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg.clone(), true, None);
    let paused_frame =
        WireFrame::server_control(&ServerControl::HistoryEncryptionStatus { paused: true }).unwrap();
    let _ = view.handle_server_frame(paused_frame).unwrap();
    assert!(view.history_encryption_paused);
    assert!(
        view.status_message
            .as_deref()
            .is_some_and(|m| m.contains("Scrollback encryption is paused")),
        "expected paused warning in status_message, got: {:?}",
        view.status_message
    );

    // Settings -> History renders the danger warning label beneath the encrypt toggle.
    let _ = view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::History)));
    let modal_chrome = view
        .build_scene(PlatformChrome::MacOs, 900.0, 700.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    let layout = modal_chrome.modal.expect("Settings layout");
    assert!(
        layout
            .scroll_labels
            .iter()
            .any(|l| l.danger && l.text.contains("paused")),
        "Settings modal must display danger warning when history_encryption_paused == true"
    );
    let _ = key_consumed(&mut view, KeyMods::NONE, KeyCode::Escape, true);

    // Settings -> Remote/General also remains open cleanly with History warning verified above.
    let _ = view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::History)));
    let modal_chrome2 = view
        .build_scene(PlatformChrome::MacOs, 900.0, 700.0, 8.0, 16.0, None)
        .unwrap()
        .chrome;
    assert!(
        modal_chrome2
            .modal
            .expect("settings modal")
            .scroll_labels
            .iter()
            .any(|l| l.danger && l.text.contains("paused"))
    );

    // Recovery clears paused state and warning status_message.
    let resumed_frame =
        WireFrame::server_control(&ServerControl::HistoryEncryptionStatus { paused: false })
            .unwrap();
    let _ = view.handle_server_frame(resumed_frame).unwrap();
    assert!(!view.history_encryption_paused);
    assert!(view.status_message.is_none());
}

#[test]
fn test_hover_multibyte_utf8_cjk_box_drawing_never_panics() {
    use dorat_client::content_processor::{
        ContentAction, LocalFileContext, LogicalLineCache, is_safe_external_url,
        match_at_with_context_and_exists, parse_file_url_to_local_path, resolve_local_file_path,
    };
    use dorat_vt::{Terminal, TerminalConfig};
    use std::path::Path;

    // 1. Direct regression for strip_ascii_prefix UTF-8 char-boundary panic (byte index 7/8 inside 3-byte char).
    for sample in [
        "────────────────────",
        "中文目录输出路径",
        "🚀🔥✅🎉✨",
        "a中文b测试",
        "file://中文路径/test.rs",
    ] {
        assert!(!is_safe_external_url(sample));
        let _ = parse_file_url_to_local_path(sample);
        let _ = resolve_local_file_path(sample, Some("/workspace"), |_| false);
    }

    // 2. Full-grid hover sweep over CJK text, box-drawing dividers, emoji, and mixed file/URL lines.
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 80,
            rows: 10,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let payload = concat!(
        "────────────────────────────────────────────────────────────────\r\n",
        "中文状态输出：正在运行编译任务 🚀🔥✅\r\n",
        "修改文件 \x1b[4msrc/main.rs:42\x1b[24m 与 https://example.com/docs 完成。\r\n",
        "句尾路径 src/lib.rs. 正常结束\r\n",
    );
    term.vt_write(payload.as_bytes());

    let mut cache = LogicalLineCache::new();
    let ctx = LocalFileContext {
        cwd: Some("/repo"),
        allow_local_files: true,
    };
    let mut found_file = false;
    let mut found_url = false;
    let mut found_trailing_dot_file = false;

    for row in 0..5u16 {
        for col in 0..80u16 {
            if let Some(m) = match_at_with_context_and_exists(
                &term,
                &mut cache,
                "utf8-tab",
                1,
                col,
                row,
                ctx,
                |p| p == Path::new("/repo/src/main.rs") || p == Path::new("/repo/src/lib.rs"),
            ) {
                match m.action {
                    ContentAction::OpenLocalFile {
                        ref path,
                        line: Some(42),
                        is_explicit_underline: true,
                        ..
                    } if path == Path::new("/repo/src/main.rs") => found_file = true,
                    ContentAction::OpenLocalFile {
                        ref path,
                        line: None,
                        ..
                    } if path == Path::new("/repo/src/lib.rs") => {
                        found_trailing_dot_file = true
                    }
                    ContentAction::OpenUrl { ref url, .. }
                        if url == "https://example.com/docs" =>
                    {
                        found_url = true
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(found_file, "expected underlined src/main.rs:42 match next to CJK text");
    assert!(found_url, "expected plain URL match next to CJK text");
    assert!(
        found_trailing_dot_file,
        "expected src/lib.rs. (trailing period trimmed) match next to CJK text"
    );

    // 3. End-to-end WindowSessionView mouse-move path (same call chain as macOS mouseMoved:).
    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    view.is_macos = true;
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", None, &["t1"])],
            tabs: vec![make_tab("t1", "ws1", "Shell")],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: None,
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 80,
        rows: 10,
        data: Bytes::from(payload.as_bytes().to_vec()),
    })
    .unwrap();

    for row in 0..4u16 {
        for col in (0..60u16).step_by(4) {
            let _ = view.encode_mouse_with_effects(
                MouseInput {
                    action: MouseAction::Motion,
                    button: None,
                    mods: Mods::default(),
                    x_px: f32::from(col) * 8.0 + 2.0,
                    y_px: f32::from(row) * 16.0 + 4.0,
                    screen_w_px: 640,
                    screen_h_px: 160,
                    cell_w_px: 8,
                    cell_h_px: 16,
                    any_button_pressed: false,
                },
                (640.0, 160.0),
                (8.0, 16.0),
            );
        }
    }
}

#[test]
fn test_settings_remote_renders_independent_copy_fixed_url_button_zh_and_en() {
    use dorat_core::protocol::{RemoteTunnelState, TunnelProvider, TunnelStage};

    let rects_overlap = |a: &dorat_client::RectF, b: &dorat_client::RectF| -> bool {
        a.x < b.x + b.w && a.x + a.w > b.x && a.y < b.y + b.h && a.y + a.h > b.y
    };
    let rect_inside = |inner: &dorat_client::RectF, outer: &dorat_client::RectF| -> bool {
        inner.x >= outer.x - 0.01
            && inner.y >= outer.y - 0.01
            && inner.x + inner.w <= outer.x + outer.w + 0.01
            && inner.y + inner.h <= outer.y + outer.h + 0.01
    };

    for (pref, lang, expected_label, card_title) in [
        (
            LanguagePreference::Fixed(Language::ZhCn),
            Language::ZhCn,
            "复制固定访问网址",
            t(Language::ZhCn, StrKey::SettingsRemoteAccessCardTitle),
        ),
        (
            LanguagePreference::Fixed(Language::En),
            Language::En,
            "Copy Fixed Access URL",
            t(Language::En, StrKey::SettingsRemoteAccessCardTitle),
        ),
    ] {
        let mut cfg = Config {
            language: pref,
            ..Default::default()
        };
        cfg.remote.enabled = true;
        cfg.remote.password = "valid-remote-password-123".to_string();

        let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None);
        let _ = view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Remote)));

        // Connected state: all 3 copy buttons enabled, non-overlapping, inside Remote Access card.
        view.remote_tunnel = RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: "https://demo.trycloudflare.com".to_string(),
            edge_colo: Some("SJC".to_string()),
            rtt_ms: Some(32),
        };
        let scene = view
            .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
            .expect("build scene");
        let modal = scene.chrome.modal.as_ref().expect("settings modal");
        let card = modal
            .scroll_cards
            .iter()
            .find(|c| c.title.as_deref() == Some(card_title))
            .expect("remote access card");

        let copy_url_btn = modal
            .scroll_buttons
            .iter()
            .find(|b| b.target == ModalAction::CopyPublicUrl)
            .expect("CopyPublicUrl button");
        let copy_tok_btn = modal
            .scroll_buttons
            .iter()
            .find(|b| b.target == ModalAction::CopyRemoteToken)
            .expect("CopyRemoteToken button");
        let copy_fixed_btn = modal
            .scroll_buttons
            .iter()
            .find(|b| b.target == ModalAction::CopyFixedUrl)
            .expect("CopyFixedUrl button");

        assert_eq!(copy_fixed_btn.label, expected_label);
        assert_eq!(copy_fixed_btn.label, t(lang, StrKey::SettingsRemoteCopyFixedUrl));
        assert_eq!(copy_fixed_btn.ui_icon, Some(UiIconId::Copy));
        assert!(copy_url_btn.enabled);
        assert!(copy_tok_btn.enabled);
        assert!(copy_fixed_btn.enabled);

        assert!(rect_inside(&copy_url_btn.rect, &card.rect));
        assert!(rect_inside(&copy_tok_btn.rect, &card.rect));
        assert!(rect_inside(&copy_fixed_btn.rect, &card.rect));
        assert!(!rects_overlap(&copy_url_btn.rect, &copy_tok_btn.rect));
        assert!(!rects_overlap(&copy_url_btn.rect, &copy_fixed_btn.rect));
        assert!(!rects_overlap(&copy_tok_btn.rect, &copy_fixed_btn.rect));
        assert!(
            copy_fixed_btn.rect.y >= copy_url_btn.rect.y + copy_url_btn.rect.h - 0.01,
            "CopyFixedUrl should sit below CopyPublicUrl row"
        );

        // Connecting / Reconnecting / Disabled with active password: CopyFixedUrl stays enabled.
        for tunnel_state in [
            RemoteTunnelState::Connecting {
                stage: TunnelStage::ConnectingQuic,
                progress_pct: 40,
                detail: "connecting".to_string(),
            },
            RemoteTunnelState::Reconnecting {
                provider: Some(TunnelProvider::TunnlGg),
                stage: TunnelStage::Backoff,
                progress_pct: 15,
                attempt: 2,
                public_url: None,
                last_error: "dropped".to_string(),
            },
            RemoteTunnelState::Disabled,
        ] {
            view.remote_tunnel = tunnel_state;
            view.mark_dirty();
            let s = view
                .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
                .expect("build scene");
            let m = s.chrome.modal.as_ref().expect("modal");
            let fixed = m
                .scroll_buttons
                .iter()
                .find(|b| b.target == ModalAction::CopyFixedUrl)
                .expect("CopyFixedUrl button");
            let pub_btn = m
                .scroll_buttons
                .iter()
                .find(|b| b.target == ModalAction::CopyPublicUrl)
                .expect("CopyPublicUrl button");
            assert!(fixed.enabled, "CopyFixedUrl must stay enabled regardless of tunnel state");
            assert!(!pub_btn.enabled, "CopyPublicUrl must stay disabled without public URL");
        }

        // Empty password disables CopyFixedUrl (and CopyRemoteToken).
        view.local_config.remote.password.clear();
        view.mark_dirty();
        let s_empty = view
            .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
            .expect("build scene");
        let m_empty = s_empty.chrome.modal.as_ref().expect("modal");
        assert!(
            m_empty
                .scroll_buttons
                .iter()
                .any(|b| b.target == ModalAction::CopyFixedUrl && !b.enabled)
        );
    }
}

#[test]
fn test_copy_fixed_url_emits_livecodes_url_and_stays_stable_across_providers_and_restarts() {
    use dorat_core::fixed_url::build_livecodes_fixed_url;
    use dorat_core::protocol::{RemoteTunnelState, TunnelProvider, TunnelStage};

    let unique = format!(
        "dorat-fixed-url-btn-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let tmp_dir = std::env::temp_dir().join(&unique);
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("mkdir tmp");

    let mut cfg = Config {
        language: LanguagePreference::Fixed(Language::En),
        ..Default::default()
    };
    cfg.remote.enabled = true;
    cfg.remote.password = "valid-remote-password-123".to_string();

    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, cfg.clone(), true, None)
        .with_state_dir(tmp_dir.clone());
    let _ = view.handle_hit_target(HitTarget::SettingsButton);
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Remote,
    )));

    let run_copy_fixed_op = |v: &mut WindowSessionView| -> ViewEffects {
        let eff = v.handle_hit_target(HitTarget::ModalItem(ModalAction::CopyFixedUrl));
        let mut out = ViewEffects::default();
        for op in eff.runtime_ops {
            if let RuntimeOp::CopyFixedUrl { state_dir } = op {
                let res = match load_or_create_fixed_url_identity(&state_dir) {
                    Ok(identity) => FixedUrlResult::Ok(build_livecodes_fixed_url(&identity)),
                    Err(e) => FixedUrlResult::Err(e.to_string()),
                };
                out.merge(v.apply_fixed_url_result(res));
            }
        }
        out
    };

    let trigger_copy_fixed = |v: &mut WindowSessionView| -> String {
        run_copy_fixed_op(v)
            .actions
            .into_iter()
            .find_map(|a| match a {
                ClientAction::CopyClipboard(s) => Some(s),
                _ => None,
            })
            .expect("CopyFixedUrl must emit ClientAction::CopyClipboard")
    };

    // 1. Initial Cloudflare connection.
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::RemoteTunnelStatus {
            state: RemoteTunnelState::Connected {
                provider: Some(TunnelProvider::Cloudflare),
                public_url: "https://one.trycloudflare.com".to_string(),
                edge_colo: Some("SJC".to_string()),
                rtt_ms: Some(25),
            },
            logs: Vec::new(),
        })
        .unwrap(),
    );
    let scene_cf = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .expect("scene");
    assert!(
        scene_cf
            .chrome
            .modal
            .as_ref()
            .unwrap()
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("https://one.trycloudflare.com"))
    );

    let url_cf = trigger_copy_fixed(&mut view);
    assert!(
        url_cf.starts_with("https://livecodes.io/?mode=result#code/"),
        "expected LiveCodes result URL, got {url_cf}"
    );
    let scene_notice = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .expect("scene");
    let notice_modal = scene_notice.chrome.modal.as_ref().expect("modal");
    let expected_notice = t(Language::En, StrKey::RuntimeCopiedFixedUrl);
    assert!(
        notice_modal
            .static_labels
            .iter()
            .any(|l| l.text.contains(expected_notice)),
        "expected copied notice {expected_notice:?}, got {:?}",
        notice_modal.static_labels
    );

    // 2. Provider switches and disconnects must yield the exact same LiveCodes URL.
    let states = [
        (
            RemoteTunnelState::Connected {
                provider: Some(TunnelProvider::TunnlGg),
                public_url: "https://two.tunnl.gg".to_string(),
                edge_colo: None,
                rtt_ms: Some(30),
            },
            "https://two.tunnl.gg",
        ),
        (
            RemoteTunnelState::Connected {
                provider: Some(TunnelProvider::TunlOnline),
                public_url: "https://three.tunl.online".to_string(),
                edge_colo: None,
                rtt_ms: Some(40),
            },
            "https://three.tunl.online",
        ),
        (
            RemoteTunnelState::Connected {
                provider: Some(TunnelProvider::LocalhostRun),
                public_url: "https://four.lhr.life".to_string(),
                edge_colo: None,
                rtt_ms: Some(50),
            },
            "https://four.lhr.life",
        ),
        (
            RemoteTunnelState::Reconnecting {
                provider: Some(TunnelProvider::Cloudflare),
                stage: TunnelStage::Backoff,
                progress_pct: 10,
                attempt: 1,
                public_url: None,
                last_error: "network reset".to_string(),
            },
            "Reconnecting",
        ),
        (
            RemoteTunnelState::Disabled,
            t(Language::En, StrKey::SettingsRemoteStatusStarting),
        ),
    ];
    for (state, marker) in states {
        let _ = view.handle_server_frame(
            WireFrame::server_control(&ServerControl::RemoteTunnelStatus {
                state,
                logs: Vec::new(),
            })
            .unwrap(),
        );
        let scene = view
            .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
            .expect("scene");
        assert!(
            scene
                .chrome
                .modal
                .as_ref()
                .unwrap()
                .scroll_labels
                .iter()
                .any(|l| l.text.contains(marker)),
            "expected tunnel label containing {marker:?}"
        );
        let url_next = trigger_copy_fixed(&mut view);
        assert_eq!(url_next, url_cf, "fixed URL changed after state {marker}");
    }

    // 3. Simulated Dorat restart: fresh WindowSessionView with same state_dir yields identical URL.
    let mut restarted = WindowSessionView::new(ClientKind::LocalDesktop, cfg.clone(), true, None)
        .with_state_dir(tmp_dir.clone());
    let _ = restarted.handle_hit_target(HitTarget::SettingsButton);
    let _ = restarted.handle_hit_target(HitTarget::ModalItem(
        ModalAction::SelectSettingsCategory(SettingsCategory::Remote),
    ));
    let url_restarted = trigger_copy_fixed(&mut restarted);
    assert_eq!(url_restarted, url_cf, "fixed URL must persist across client restart");

    // 4. Empty password emits no CopyFixedUrl op / clipboard action.
    let mut cfg_empty_pw = cfg.clone();
    cfg_empty_pw.remote.password.clear();
    let mut empty_pw_view =
        WindowSessionView::new(ClientKind::LocalDesktop, cfg_empty_pw, true, None)
            .with_state_dir(tmp_dir.clone());
    let _ = empty_pw_view.handle_hit_target(HitTarget::SettingsButton);
    let _ = empty_pw_view.handle_hit_target(HitTarget::ModalItem(
        ModalAction::SelectSettingsCategory(SettingsCategory::Remote),
    ));
    let empty_eff = run_copy_fixed_op(&mut empty_pw_view);
    assert!(
        !empty_eff
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::CopyClipboard(_)))
    );

    // 5. Corrupt identity file shows RuntimeFixedUrlError without overwriting or copying.
    let corrupt_dir = std::env::temp_dir().join(format!("{unique}-corrupt"));
    let _ = std::fs::remove_dir_all(&corrupt_dir);
    std::fs::create_dir_all(&corrupt_dir).expect("mkdir corrupt");
    std::fs::write(corrupt_dir.join("fixed_url_identity.json"), b"{not valid json")
        .expect("write corrupt identity");
    let mut corrupt_view = WindowSessionView::new(ClientKind::LocalDesktop, cfg, true, None)
        .with_state_dir(corrupt_dir.clone());
    let _ = corrupt_view.handle_hit_target(HitTarget::SettingsButton);
    let _ = corrupt_view.handle_hit_target(HitTarget::ModalItem(
        ModalAction::SelectSettingsCategory(SettingsCategory::Remote),
    ));
    let corrupt_eff = run_copy_fixed_op(&mut corrupt_view);
    assert!(
        !corrupt_eff
            .actions
            .iter()
            .any(|a| matches!(a, ClientAction::CopyClipboard(_)))
    );
    let err_scene = corrupt_view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .expect("scene");
    let err_modal = err_scene.chrome.modal.as_ref().expect("modal");
    let err_prefix = t(Language::En, StrKey::RuntimeFixedUrlError)
        .split("{detail}")
        .next()
        .unwrap();
    assert!(
        err_modal
            .static_labels
            .iter()
            .any(|l| l.text.contains(err_prefix)),
        "expected error notice starting with {err_prefix:?}, got {:?}",
        err_modal.static_labels
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
    let _ = std::fs::remove_dir_all(&corrupt_dir);
}

#[test]
fn test_tab_right_click_menu_new_rename_and_hover_move_to_workspace_submenu() {
    let cfg = Config {
        language: LanguagePreference::Fixed(Language::ZhCn),
        ..Default::default()
    };

    let mut ws1 = make_workspace("ws1", Some("前端"), &["t1", "t2"]);
    ws1.icon = "code".to_string();
    let mut ws2 = make_workspace("ws2", Some("后端"), &["t3"]);
    ws2.icon = "server".to_string();
    let mut ws3 = make_workspace("ws3", Some("运维"), &[]);
    ws3.icon = "cloud".to_string();

    let mut t1 = make_tab("t1", "ws1", "zsh");
    t1.cwd = Some("/tmp/fe-1".to_string());
    let mut t2 = make_tab("t2", "ws1", "claude");
    t2.cwd = Some("/tmp/fe-2".to_string());
    let t3 = make_tab("t3", "ws2", "cargo");

    let mut view = make_view_with_state(cfg, vec![ws1, ws2, ws3], vec![t1, t2, t3], b"ready\r\n");

    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let tab2 = scene
        .chrome
        .tabs
        .iter()
        .find(|t| t.tab_id == "t2")
        .expect("tab t2 must render in topbar");
    let tx = tab2.rect.x + tab2.rect.w * 0.5;
    let ty = tab2.rect.y + tab2.rect.h * 0.5;
    assert_eq!(scene.chrome.tab_at(tx, ty).map(|t| t.tab_id.as_str()), Some("t2"));

    // 1. Right-click tab t2 -> opens 3-item menu ("新增", "改名", "移到") with submenu closed.
    assert!(view.open_tab_context_menu("t2", tx, ty));
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let menu = scene.chrome.context_menu.as_ref().expect("tab context menu");
    assert_eq!(menu.items.len(), 3);
    assert_eq!(menu.items[0].label, "新增");
    assert_eq!(menu.items[1].label, "改名");
    assert_eq!(menu.items[2].label, "移到");
    assert_eq!(menu.items[2].trailing_label.as_deref(), Some("›"));
    assert!(menu.submenu_rect.is_none(), "submenu starts closed before hover");

    // 2. Hover "移到" -> workspace submenu opens listing all 3 workspaces; ws1 is disabled ("✓").
    view.set_hovered_target(Some(HitTarget::ContextMenuItem(
        ContextMenuAction::TabMoveToSubmenu,
    )));
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let menu = scene.chrome.context_menu.as_ref().expect("tab context menu");
    assert!(menu.submenu_rect.is_some(), "hovering 移到 must open workspace submenu");
    assert_eq!(menu.submenu_items.len(), 3);
    assert_eq!(menu.submenu_items[0].label, "前端");
    assert!(!menu.submenu_items[0].enabled, "current workspace must be disabled");
    assert_eq!(menu.submenu_items[0].trailing_label.as_deref(), Some("✓"));
    assert_eq!(menu.submenu_items[1].label, "后端");
    assert!(menu.submenu_items[1].enabled);
    assert_eq!(menu.submenu_items[2].label, "运维");
    assert!(menu.submenu_items[2].enabled);

    // Bridge gap between main menu and submenu keeps TabMoveToSubmenu hit target active!
    let bridge = menu.submenu_bridge_rect.expect("bridge rect");
    assert_eq!(
        scene.chrome.hit_test(bridge.x + bridge.w * 0.5, menu.items[2].rect.y + 4.0),
        HitTarget::ContextMenuItem(ContextMenuAction::TabMoveToSubmenu)
    );

    // Hovering "改名" closes the workspace submenu cleanly.
    view.set_hovered_target(Some(HitTarget::ContextMenuItem(ContextMenuAction::TabRename)));
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    assert!(
        scene
            .chrome
            .context_menu
            .as_ref()
            .unwrap()
            .submenu_rect
            .is_none(),
        "hovering another top-level item must close workspace submenu"
    );

    // 3. Re-hover "移到" and select "后端" (ws2) -> emits MoveTabToWorkspace(t2 -> ws2) and closes menu.
    view.set_hovered_target(Some(HitTarget::ContextMenuItem(
        ContextMenuAction::TabMoveToSubmenu,
    )));
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let ws2_item = &scene.chrome.context_menu.as_ref().unwrap().submenu_items[1];
    let hit = scene
        .chrome
        .hit_test(ws2_item.rect.x + 12.0, ws2_item.rect.y + 10.0);
    assert_eq!(
        hit,
        HitTarget::ContextMenuItem(ContextMenuAction::TabMoveToWorkspace("ws2".to_string()))
    );
    let move_eff = view.handle_hit_target(hit);
    assert!(
        move_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::MoveTabToWorkspace {
                ref tab_id,
                ref target_workspace_id,
            }) if tab_id == "t2" && target_workspace_id == "ws2"
        )),
        "selecting workspace must emit MoveTabToWorkspace"
    );

    // 4. Right-click t2 -> click "新增" -> emits CreateTab with source_tab_id = Some("t2") & t2's cwd.
    assert!(view.open_tab_context_menu("t2", tx, ty));
    let create_eff =
        view.handle_hit_target(HitTarget::ContextMenuItem(ContextMenuAction::TabNew));
    assert!(
        create_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::CreateTab {
                ref workspace_id,
                ref source_tab_id,
                ref cwd,
                ..
            }) if workspace_id == "ws1"
                && source_tab_id.as_deref() == Some("t2")
                && cwd.as_deref() == Some("/tmp/fe-2")
        )),
        "clicking 新增 must emit CreateTab from t2"
    );

    // 5. Right-click t2 -> click "改名" -> opens inline_tab_rename on t2.
    assert!(view.open_tab_context_menu("t2", tx, ty));
    let _ = view.handle_hit_target(HitTarget::ContextMenuItem(ContextMenuAction::TabRename));
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    assert!(scene.chrome.context_menu.is_none());
    assert_eq!(
        scene
            .chrome
            .inline_tab_rename
            .as_ref()
            .map(|r| r.tab_id.as_str()),
        Some("t2")
    );
}

#[test]
fn test_remote_mode_uses_remote_host_config_and_isolates_local_ssh_and_config() {
    use dorat_core::config::{
        HistoryConfig, NotificationPolicy, NotificationsConfig, SshHostConfig, TaskDetectionConfig,
        TaskFamily,
    };
    use dorat_core::protocol::{RemoteHostConfig, RemoteHostConfigPatch};

    let mut local_cfg = Config {
        language: LanguagePreference::Fixed(Language::En),
        shell: Some("/bin/local-sh".to_string()),
        font_size: 14.0,
        ssh_hosts: vec![SshHostConfig {
            title: "Local Laptop SSH".to_string(),
            command: "ssh local@192.168.1.2".to_string(),
        }],
        ..Default::default()
    };
    local_cfg.history.enabled = true;
    local_cfg.tasks.tests = true;

    let remote_host_cfg = RemoteHostConfig {
        shell: Some("/bin/zsh".to_string()),
        scrollback_max_bytes: 16 * 1024 * 1024,
        high_output_threshold_bytes_per_sec: 128 * 1024,
        history: HistoryConfig {
            enabled: false,
            encrypt_scrollback: false,
            screen_max_lines: 4000,
            shell_max_entries: 1500,
        },
        notifications: NotificationsConfig {
            agent_policy: NotificationPolicy::BlockedOnly,
            task_policy: NotificationPolicy::BlockedAndDone,
            include_prompt_summary: true,
        },
        tasks: TaskDetectionConfig {
            enabled: true,
            prompts: true,
            tests: false,
            builds: true,
            infra: true,
            transfers: true,
        },
        ssh_hosts: vec![SshHostConfig {
            title: "Remote Bastion".to_string(),
            command: "ssh ops@bastion.internal".to_string(),
        }],
        history_dir_display: Some("/srv/dorat/history".to_string()),
    };

    let mut view = make_view_with_state_and_kind(
        ClientKind::RemoteDesktop,
        local_cfg,
        Some("127.0.0.1:9999".to_string()),
        Some(remote_host_cfg.clone()),
        vec![make_workspace("ws1", Some("Remote"), &["t1"])],
        vec![make_tab("t1", "ws1", "zsh")],
        b"",
    );

    let open_ssh_mods = if cfg!(target_os = "macos") {
        KeyMods {
            super_key: true,
            shift: true,
            ..KeyMods::NONE
        }
    } else {
        KeyMods {
            ctrl: true,
            shift: true,
            ..KeyMods::NONE
        }
    };

    // 1. Top-bar SSH popover shows ONLY remote SSH hosts ("Remote Bastion"), NEVER local ("Local Laptop SSH").
    assert!(key_consumed(&mut view, open_ssh_mods, KeyCode::Char('s'), true).0);
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let pop = scene.chrome.popover.as_ref().expect("SSH popover open");
    assert_eq!(pop.kind, PopoverKind::SshHosts);
    let ssh_labels: Vec<&str> = pop.items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        ssh_labels.contains(&"Remote Bastion"),
        "remote SSH host must be listed; got {ssh_labels:?}"
    );
    assert!(
        !ssh_labels.contains(&"Local Laptop SSH"),
        "local SSH host MUST NOT leak into remote mode; got {ssh_labels:?}"
    );

    // Clicking ConnectSshHost(0) creates a tab running the REMOTE SSH command.
    let conn_eff =
        view.handle_hit_target(HitTarget::PopoverItem(PopoverAction::ConnectSshHost(0)));
    assert!(
        conn_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::CreateTab {
                custom_title,
                initial_command,
                ..
            }) if custom_title.as_deref() == Some("Remote Bastion")
                && initial_command.as_deref() == Some("ssh ops@bastion.internal")
        )),
        "ConnectSshHost(0) must launch remote SSH command"
    );

    // 2. Open Settings -> History: ClearHistoryCache is enabled and remote history dir is shown.
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::History,
    )));
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let modal = scene.chrome.modal.as_ref().expect("Settings modal");
    assert!(
        modal
            .scroll_labels
            .iter()
            .any(|l| l.text.contains("/srv/dorat/history")),
        "Settings -> History must display remote history_dir_display"
    );
    let clear_btn = modal
        .scroll_buttons
        .iter()
        .find(|b| b.target == ModalAction::RequestClearHistoryCache)
        .expect("ClearHistoryCache button");
    assert!(clear_btn.enabled, "ClearHistoryCache must be enabled for RemoteDesktop");

    // 3. Mutating A-class settings emits ClientControl::UpdateHostConfig and emits NO local CommitConfig.
    let hist_eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::ToggleHistoryEnabled));
    assert!(hist_eff.runtime_ops.is_empty());
    assert!(hist_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::UpdateHostConfig { ref patches })
            if patches.contains(&RemoteHostConfigPatch::HistoryEnabled(true))
    )));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::ToggleTaskFamily(
        TaskFamily::Tests,
    )));
    let _ = view.handle_hit_target(HitTarget::ModalItem(
        ModalAction::SetAgentNotificationPolicy(NotificationPolicy::Off),
    ));

    // Also add a remote SSH host via Settings -> SSH.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Ssh,
    )));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FocusSettingsField(
        SettingsFieldId::SshHostTitle,
    )));
    let _ = view.handle_text_commit("Remote DB");
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FocusSettingsField(
        SettingsFieldId::SshHostCommand,
    )));
    let _ = view.handle_text_commit("ssh db@10.0.0.9");
    let ssh_eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SaveSshHost));
    assert!(ssh_eff.runtime_ops.is_empty());
    assert!(
        ssh_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::UpdateHostConfig { ref patches })
                if patches.iter().any(|p| matches!(
                    p,
                    RemoteHostConfigPatch::SshHosts(hosts)
                        if hosts.len() == 2 && hosts[1].title == "Remote DB"
                ))
        )),
        "SaveSshHost in remote mode must send UpdateHostConfig with remote list"
    );

    // 4. B-class local setting (FontSizeIncrease) still commits locally without sending UpdateHostConfig.
    let font_eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FontSizeIncrease));
    assert!(
        !font_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::UpdateHostConfig { .. })
        ))
    );
    let _ = commit_config_ops(&mut view, font_eff);
    assert_eq!(view.local_config.font_size, 15.0);
    assert_eq!(view.local_config.shell.as_deref(), Some("/bin/local-sh"));
    assert_eq!(view.local_config.ssh_hosts.len(), 1);
    assert_eq!(view.local_config.ssh_hosts[0].title, "Local Laptop SSH");

    // 5. Server pushing HostConfigChanged updates remote SSH popover live.
    let mut updated_remote = remote_host_cfg;
    updated_remote.ssh_hosts = vec![SshHostConfig {
        title: "Synced From Server".to_string(),
        command: "ssh sync@srv".to_string(),
    }];
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::HostConfigChanged {
            config: updated_remote,
        })
        .unwrap(),
    );
    assert!(key_consumed(&mut view, KeyMods::NONE, KeyCode::Escape, true).0);
    assert!(key_consumed(&mut view, open_ssh_mods, KeyCode::Char('s'), true).0);
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    assert!(
        scene
            .chrome
            .popover
            .as_ref()
            .is_some_and(|pop| pop.items.iter().any(|i| i.label == "Synced From Server")),
        "HostConfigChanged must update SSH popover live"
    );

    // 6. Strict rejection (Ticket 01 / ADR 0002): entering an oversized shell path in remote mode
    //    must neither mutate remote_host_config nor emit UpdateHostConfig, and must show
    //    `invalid_config: shell path exceeds maximum length (1024 bytes)`.
    let _ = key_consumed(&mut view, KeyMods::NONE, KeyCode::Escape, true);
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Terminal,
    )));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FocusSettingsField(
        SettingsFieldId::Shell,
    )));
    let oversized_suffix = "/a".repeat(600);
    let _ = view.handle_text_commit(&oversized_suffix);
    let bad_eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SaveSettings));
    let expected_err = format!(
        "invalid_config: shell path exceeds maximum length ({} bytes)",
        dorat_core::protocol::MAX_REMOTE_SHELL_PATH_BYTES
    );
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let modal = scene.chrome.modal.as_ref().expect("Settings modal open");
    assert!(
        modal.static_labels.iter().any(|l| l.text == expected_err),
        "expected {expected_err:?} in modal static_labels, got: {:?}",
        modal.static_labels.iter().map(|l| &l.text).collect::<Vec<_>>()
    );
    assert!(
        !bad_eff.outbound.iter().any(|f| matches!(
            f.parse_client_control().ok().flatten(),
            Some(ClientControl::UpdateHostConfig { ref patches })
                if patches.iter().any(|p| matches!(p, RemoteHostConfigPatch::Shell(_)))
        )),
        "invalid shell patch MUST NOT be sent over UpdateHostConfig"
    );

    // Re-opening Settings still shows the server's shell ("/bin/zsh") — no optimistic desync.
    let _ = key_consumed(&mut view, KeyMods::NONE, KeyCode::Escape, true);
    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Terminal,
    )));
    let reopened = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let reopened_modal = reopened.chrome.modal.as_ref().expect("Settings modal reopened");
    assert!(
        reopened_modal.scroll_fields.iter().any(|f| {
            f.target == ModalAction::FocusSettingsField(SettingsFieldId::Shell)
                && f.field.text == "/bin/zsh"
        }),
        "reopened shell field must stay '/bin/zsh', got: {:?}",
        reopened_modal
            .scroll_fields
            .iter()
            .filter(|f| f.target == ModalAction::FocusSettingsField(SettingsFieldId::Shell))
            .map(|f| &f.field.text)
            .collect::<Vec<_>>()
    );
}

#[test]
fn test_local_mode_rejects_invalid_host_config_patch_via_save_failed_path() {
    let local_cfg = Config {
        shell: Some("/bin/zsh".to_string()),
        ..Default::default()
    };
    let mut view = make_view_with_state(
        local_cfg,
        vec![make_workspace("ws-1", Some("Main"), &["tab-1"])],
        vec![make_tab("tab-1", "ws-1", "Shell")],
        b"",
    );

    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Terminal,
    )));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::FocusSettingsField(
        SettingsFieldId::Shell,
    )));
    let _ = view.handle_text_commit(&"/a".repeat(600));
    let bad_eff = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SaveSettings));

    assert!(
        !bad_eff
            .runtime_ops
            .iter()
            .any(|op| matches!(op, RuntimeOp::CommitConfig(_))),
        "rejected local A-class patch must emit zero RuntimeOp::CommitConfig"
    );
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 720.0, 8.0, 16.0, None)
        .unwrap();
    let modal = scene.chrome.modal.as_ref().expect("Settings modal open");
    let detail = format!(
        "shell path exceeds maximum length ({} bytes)",
        dorat_core::protocol::MAX_REMOTE_SHELL_PATH_BYTES
    );
    assert!(
        modal
            .static_labels
            .iter()
            .any(|l| l.text.contains(&detail) && l.danger),
        "expected save-failed feedback containing {detail:?}, got: {:?}",
        modal
            .static_labels
            .iter()
            .map(|l| (&l.text, l.danger))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        view.local_config.shell.as_deref(),
        Some("/bin/zsh"),
        "rejected local A-class patch must not mutate local_config"
    );
}

#[test]
fn test_wrapped_underlined_file_links_soft_hard_formatter_and_osc8() {
    use dorat_client::{LocalFileContext, match_at_with_context_and_exists};

    let tmp = std::env::temp_dir().join(format!("dorat-wrapped-files-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("crates/dorat-client/src/settings_panes")).unwrap();
    std::fs::create_dir_all(tmp.join("docs")).unwrap();
    let long_rs = tmp.join("crates/dorat-client/src/settings_panes/keybindings.rs");
    let spaced_md = tmp.join("docs/My Long Spec.md");
    std::fs::write(&long_rs, "pub fn init() {}\n").unwrap();
    std::fs::write(&spaced_md, "# spec\n").unwrap();
    let cwd_str = tmp.to_string_lossy().into_owned();
    let ctx = LocalFileContext {
        cwd: Some(&cwd_str),
        allow_local_files: true,
    };

    // Case 1: Hard-wrapped SGR-underlined filename with TUI indentation across 2 rows (and 3 rows).
    let mut term = Terminal::new(
        TerminalConfig {
            cols: 40,
            rows: 12,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    // Rows 0..=1: indented bullet with hard \r\n + leading spaces (Ink / Agy / Claude Code pattern)
    term.vt_write(b"  Edited \x1b[4mcrates/dorat-client/src/\x1b[24m\r\n");
    term.vt_write(b"  \x1b[4msettings_panes/keybindings.rs:42:8\x1b[24m ok\r\n");
    // Rows 2..=3: TUI box borders (`│ ... │`) around hard-wrapped underlined filename
    term.vt_write("│ \x1b[4mcrates/dorat-client/src/set\x1b[24m │\r\n".as_bytes());
    term.vt_write("│ \x1b[4mtings_panes/keybindings.rs\x1b[24m  │\r\n".as_bytes());
    // Rows 4..=5: filename with space hard-wrapped at the space (space dropped at line break)
    term.vt_write(b"  \x1b[4mdocs/My Long\x1b[24m\r\n");
    term.vt_write(b"  \x1b[4mSpec.md#L12\x1b[24m\r\n");
    // Rows 6..=8: 3-line hard-wrapped underlined filename where SGR 4 stays on across \r\n + indent
    term.vt_write(b"  \x1b[4mcrates/dorat-client/\r\n  src/settings_panes/\r\n  keybindings.rs\x1b[24m\r\n");

    let mut cache = LogicalLineCache::new();

    // Row 0 and Row 1 must BOTH resolve to long_rs with line=42, col=8 and 2-row segments!
    let m_r0 = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 12, 0, ctx, |p| p.exists())
        .expect("hard-wrapped indented underlined file row 0");
    assert_eq!(
        m_r0.action,
        ContentAction::OpenLocalFile {
            path: long_rs.clone(),
            line: Some(42),
            col: Some(8),
            is_explicit_underline: true,
        }
    );
    assert_eq!(m_r0.segments.len(), 2, "expected 2 row segments for 2-row wrapped file");
    let m_r1 = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 5, 1, ctx, |p| p.exists())
        .expect("hard-wrapped indented underlined file row 1");
    assert_eq!(m_r1, m_r0);

    // Row 2 and Row 3 (boxed `│ ... │`) must BOTH resolve!
    let m_box0 = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 6, 2, ctx, |p| p.exists())
        .expect("boxed hard-wrapped underlined file row 2");
    assert_eq!(
        m_box0.action,
        ContentAction::OpenLocalFile {
            path: long_rs.clone(),
            line: None,
            col: None,
            is_explicit_underline: true,
        }
    );
    let m_box1 = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 6, 3, ctx, |p| p.exists())
        .expect("boxed hard-wrapped underlined file row 3");
    assert_eq!(m_box1, m_box0);

    // Row 4 and Row 5 (space-wrapped filename `docs/My Long` + `Spec.md#L12`) must BOTH resolve!
    let m_sp0 = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 4, 4, ctx, |p| p.exists())
        .expect("space-wrapped underlined file row 4");
    assert_eq!(
        m_sp0.action,
        ContentAction::OpenLocalFile {
            path: spaced_md.clone(),
            line: Some(12),
            col: None,
            is_explicit_underline: true,
        }
    );
    let m_sp1 = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 4, 5, ctx, |p| p.exists())
        .expect("space-wrapped underlined file row 5");
    assert_eq!(m_sp1, m_sp0);

    // Rows 6..=8 (3-line wrapped with SGR 4 staying ON across \r\n + indent) must all resolve!
    let m_3_0 = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 5, 6, ctx, |p| p.exists())
        .expect("3-line wrapped underlined file row 6");
    let m_3_1 = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 5, 7, ctx, |p| p.exists())
        .expect("3-line wrapped underlined file row 7");
    let m_3_2 = match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 5, 8, ctx, |p| p.exists())
        .expect("3-line wrapped underlined file row 8");
    assert_eq!(m_3_0.segments.len(), 3);
    assert_eq!(m_3_0, m_3_1);
    assert_eq!(m_3_1, m_3_2);

    // Cache hit across wrapped rows: zero extra FFI reads & zero extra stat() checks!
    let ffi_before = cache.ffi_reads();
    let stats_before = cache.stat_checks();
    let m_3_cached =
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 8, 7, ctx, |p| p.exists());
    assert_eq!(m_3_cached, Some(m_3_0));
    assert_eq!(cache.ffi_reads(), ffi_before);
    assert_eq!(cache.stat_checks(), stats_before);

    // Case 1b: Wrapped underlined filename sandwiched between unrelated underlined filenames,
    //          plus hard-wrapped OSC 8 file:// hyperlink and wrapped UNC path (zero stat).
    let readme = tmp.join("README.md");
    std::fs::write(&readme, "# hi\n").unwrap();
    let mut term2 = Terminal::new(
        TerminalConfig {
            cols: 40,
            rows: 10,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    let file_uri = local_path_to_file_uri(&long_rs);
    term2.vt_write(b"  \x1b[4mREADME.md\x1b[24m\r\n");
    term2.vt_write(b"  \x1b[4mcrates/dorat-client/src/set\x1b[24m\r\n");
    term2.vt_write(b"  \x1b[4mtings_panes/keybindings.rs\x1b[24m\r\n");
    term2.vt_write(b"  \x1b[4mREADME.md\x1b[24m\r\n");
    term2.vt_write(
        format!(
            "  \x1b]8;;{file_uri}\x1b\\crates/dorat-client/src/\x1b]8;;\x1b\\\r\n  \x1b]8;;{file_uri}\x1b\\settings_panes/keybindings.rs\x1b]8;;\x1b\\\r\n"
        )
        .as_bytes(),
    );
    term2.vt_write(b"  \x1b[4m\\\\evil\\sh\x1b[24m\r\n  \x1b[4mare\\secret.txt\x1b[24m\r\n");

    let mut cache2 = LogicalLineCache::new();
    let m_mid1 =
        match_at_with_context_and_exists(&term2, &mut cache2, "t2", 1, 5, 1, ctx, |p| p.exists())
            .expect("sandwiched wrapped underlined file row 1");
    let m_mid2 =
        match_at_with_context_and_exists(&term2, &mut cache2, "t2", 1, 5, 2, ctx, |p| p.exists())
            .expect("sandwiched wrapped underlined file row 2");
    assert_eq!(m_mid1, m_mid2);
    assert_eq!(m_mid1.segments.len(), 2);
    assert_eq!(
        m_mid1.action,
        ContentAction::OpenLocalFile {
            path: long_rs.clone(),
            line: None,
            col: None,
            is_explicit_underline: true,
        }
    );

    // Adjacent unrelated README.md on row 0 still matches only row 0.
    let m_top =
        match_at_with_context_and_exists(&term2, &mut cache2, "t2", 1, 4, 0, ctx, |p| p.exists())
            .expect("README.md on row 0");
    assert_eq!(m_top.segments.len(), 1);
    assert_eq!(
        m_top.action,
        ContentAction::OpenLocalFile {
            path: readme.clone(),
            line: None,
            col: None,
            is_explicit_underline: true,
        }
    );

    // Hard-wrapped OSC 8 file:// hyperlink spans BOTH rows 4 and 5!
    let m_osc8_r4 =
        match_at_with_context_and_exists(&term2, &mut cache2, "t2", 1, 6, 4, ctx, |p| p.exists())
            .expect("hard-wrapped OSC 8 row 4");
    assert_eq!(m_osc8_r4.segments.len(), 2);
    let m_osc8_r5 =
        match_at_with_context_and_exists(&term2, &mut cache2, "t2", 1, 6, 5, ctx, |p| p.exists())
            .expect("hard-wrapped OSC 8 row 5");
    assert_eq!(m_osc8_r5, m_osc8_r4);

    // Wrapped UNC path triggers ZERO stat() calls!
    let mut unc_stats = 0usize;
    let m_unc = match_at_with_context_and_exists(&term2, &mut cache2, "t2", 1, 5, 6, ctx, |_| {
        unc_stats += 1;
        true
    });
    assert!(m_unc.is_none(), "wrapped UNC path must never match");
    assert_eq!(unc_stats, 0, "wrapped UNC path must perform 0 stat() calls");

    // Remote session must never match wrapped local files and perform 0 stat() calls!
    let remote_ctx = LocalFileContext {
        cwd: Some(&cwd_str),
        allow_local_files: false,
    };
    let mut remote_stats = 0usize;
    let m_remote =
        match_at_with_context_and_exists(&term2, &mut cache2, "t2", 1, 5, 1, remote_ctx, |_| {
            remote_stats += 1;
            true
        });
    assert!(m_remote.is_none());
    assert_eq!(remote_stats, 0);

    // Case 2: Soft-wrapped SGR-underlined filename synced through FormatterSync (`format_vt_replay`)!
    let mut server_term = Terminal::new(
        TerminalConfig {
            cols: 30,
            rows: 6,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    server_term.vt_write(b"\x1b[4mcrates/dorat-client/src/settings_panes/keybindings.rs\x1b[24m\r\n");
    let replay = server_term.format_vt_replay(50, false, false).unwrap();

    let mut view = WindowSessionView::new(ClientKind::LocalDesktop, Config::default(), true, None);
    let mut tab = make_tab("t1", "ws1", "agent");
    tab.cwd = Some(cwd_str.clone());
    let _ = view.handle_server_frame(
        WireFrame::server_control(&ServerControl::StateSnapshot {
            workspaces: vec![make_workspace("ws1", Some("Work"), &["t1"])],
            tabs: vec![tab],
            tab_sizes: BTreeMap::new(),
            active_workspace_id: Some("ws1".to_string()),
            closed_tab_count: 0,
        })
        .unwrap(),
    )
    .unwrap();
    let _ = view.handle_server_frame(WireFrame::FormatterSync {
        tab_id: "t1".to_string(),
        sync_id: 1,
        seq: 1,
        cols: 30,
        rows: 6,
        data: Bytes::from(replay),
    })
    .unwrap();

    let mk_mouse = |action, button, mods, x_px, y_px, any_btn| MouseInput {
        action,
        button,
        mods,
        x_px,
        y_px,
        screen_w_px: 240,
        screen_h_px: 96,
        cell_w_px: 8,
        cell_h_px: 16,
        any_button_pressed: any_btn,
    };

    // Click on row 0 (y=4.0) AND row 1 (y=20.0) in Smart mode without Cmd!
    for &(label, y_px) in &[("row 0", 4.0f32), ("row 1", 20.0f32)] {
        let _ = view.encode_mouse_with_effects(
            mk_mouse(MouseAction::Press, Some(MouseButton::Left), Mods::default(), 20.0, y_px, true),
            (240.0, 96.0),
            (8.0, 16.0),
        );
        let rel = view.encode_mouse_with_effects(
            mk_mouse(MouseAction::Release, Some(MouseButton::Left), Mods::default(), 20.0, y_px, false),
            (240.0, 96.0),
            (8.0, 16.0),
        );
        assert!(
            rel.actions.contains(&ClientAction::OpenLocalPath(long_rs.clone())),
            "FormatterSync soft-wrapped underlined file click on {label} must emit OpenLocalPath; got {:?}",
            rel.actions
        );
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn test_reset_keybinding_conflict_check_cancel_and_replace() {
    use dorat_core::keybindings::KeyBinding;

    let mac_cfg = Config {
        keybindings: dorat_core::keybindings::KeybindingsConfig::platform_defaults(true),
        ..Config::default()
    };
    let mut view = make_view_with_state(
        mac_cfg,
        vec![make_workspace("ws-empty", Some("Empty"), &[])],
        vec![],
        b"",
    );
    view.is_macos = true;
    let default_new_tab = KeyBinding::new(KeyMods::SUPER, KeyCode::Char('t'));
    // Rebind NewTab away and assign Cmd+T to MinimizeWindow so resetting NewTab collides.
    view.local_config
        .keybindings
        .set(KeyActionId::NewTab, None);
    view.local_config
        .keybindings
        .set(KeyActionId::MinimizeWindow, Some(default_new_tab));

    let _ = view.execute(WindowCommand::OpenSettings(None));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::SelectSettingsCategory(
        SettingsCategory::Keybindings,
    )));

    // 1. Resetting NewTab hits conflict with MinimizeWindow; must NOT overwrite directly.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::ResetKeybinding(
        KeyActionId::NewTab,
    )));
    assert_eq!(view.local_config.keybindings.get(KeyActionId::NewTab), None);
    assert_eq!(
        view.local_config.keybindings.get(KeyActionId::MinimizeWindow),
        Some(default_new_tab)
    );

    // 2. Cancel preserves both current bindings.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::CancelConflict));
    assert_eq!(view.local_config.keybindings.get(KeyActionId::NewTab), None);
    assert_eq!(
        view.local_config.keybindings.get(KeyActionId::MinimizeWindow),
        Some(default_new_tab)
    );

    // 3. Resetting again and confirming replaces MinimizeWindow with NewTab's default.
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::ResetKeybinding(
        KeyActionId::NewTab,
    )));
    let _ = hit_commit(
        &mut view,
        HitTarget::ModalItem(ModalAction::ConfirmConflictReplace),
    );
    assert_eq!(
        view.local_config.keybindings.get(KeyActionId::NewTab),
        Some(default_new_tab)
    );
    assert_eq!(
        view.local_config.keybindings.get(KeyActionId::MinimizeWindow),
        None
    );

    // 4. Resetting an action with no conflict applies immediately.
    let default_min = KeyBinding::new(KeyMods::SUPER, KeyCode::Char('m'));
    let _ = hit_commit(
        &mut view,
        HitTarget::ModalItem(ModalAction::ResetKeybinding(KeyActionId::MinimizeWindow)),
    );
    assert_eq!(
        view.local_config.keybindings.get(KeyActionId::MinimizeWindow),
        Some(default_min)
    );
}

#[test]
fn test_ticket05_focused_textfield_option_altgr_and_ctrl_shift_rules() {
    use dorat_core::keybindings::KeybindingsConfig;

    // 1. macOS focused TextField: unmatched Option / Option+Shift printable keys -> TextInput.
    let mut mac_view = make_view_with_state(
        Config {
            keybindings: KeybindingsConfig::platform_defaults(true),
            ..Config::default()
        },
        vec![make_workspace("ws1", Some("One"), &["t1"])],
        vec![make_tab("t1", "ws1", "One")],
        b"ready",
    );
    mac_view.begin_inline_tab_rename("t1");
    assert!(view_has_blocking_overlay(&mut mac_view));
    for mods in [KeyMods::ALT, KeyMods::new(false, true, true, false)] {
        let (outcome, _) = mac_view.handle_key_down_at(
            KeyDownInput {
                mods,
                key: Some(KeyCode::Char('d')),
                is_macos: true,
                is_key_equivalent: false,
                has_marked_text: false,
                physical_key: 0,
                key_input: None,
             option_meta: None },
            std::time::Instant::now(),
        );
        assert_eq!(
            outcome,
            KeyOutcome::TextInput,
            "macOS focused TextField with {mods:?} + 'd' must return TextInput"
        );
    }

    // 2. Windows terminal focus: bound Ctrl+Alt+1 matches action; unbound Ctrl+Alt+Q passes through (AltGr).
    let mut win_view = make_view_with_state(
        Config {
            keybindings: KeybindingsConfig::platform_defaults(false),
            ..Config::default()
        },
        vec![make_workspace("ws1", Some("One"), &["t1", "t2"])],
        vec![make_tab("t1", "ws1", "One"), make_tab("t2", "ws1", "Two")],
        b"",
    );
    win_view.is_macos = false;
    let ctrl_alt = KeyMods::new(true, true, false, false);
    let (bound_out, _) = win_view.handle_key_down_at(
        KeyDownInput {
            mods: ctrl_alt,
            key: Some(KeyCode::Char('2')),
            is_macos: false,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None },
        std::time::Instant::now(),
    );
    assert_eq!(bound_out, KeyOutcome::Consumed);
    assert_eq!(win_view.viewed_tab_id.as_deref(), Some("t2"));

    let (unbound_out, _) = win_view.handle_key_down_at(
        KeyDownInput {
            mods: ctrl_alt,
            key: Some(KeyCode::Char('q')),
            is_macos: false,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None },
        std::time::Instant::now(),
    );
    assert_eq!(unbound_out, KeyOutcome::PassThrough);

    // 3. Windows focused TextField: non-Shift Ctrl+Alt printable key returns TextInput BEFORE global binding.
    win_view.begin_inline_tab_rename("t2");
    assert!(view_has_blocking_overlay(&mut win_view));
    let (altgr_out, _) = win_view.handle_key_down_at(
        KeyDownInput {
            mods: ctrl_alt,
            key: Some(KeyCode::Char('1')),
            is_macos: false,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None },
        std::time::Instant::now(),
    );
    assert_eq!(altgr_out, KeyOutcome::TextInput);
    assert_eq!(win_view.viewed_tab_id.as_deref(), Some("t2"));

    // Collapse initial select-all first so Ctrl+Shift+A can be distinguished from no-op.
    let _ = win_view.handle_key_down_at(
        KeyDownInput {
            mods: KeyMods::NONE,
            key: Some(KeyCode::ArrowRight),
            is_macos: false,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None },
        std::time::Instant::now(),
    );
    // 4. Windows focused TextField: Ctrl+Shift+A/C/X/V must NOT trigger text-field select/copy/cut/paste.
    let ctrl_shift = KeyMods::new(true, false, true, false);
    for ch in ['a', 'c', 'x', 'v'] {
        let (out, eff) = win_view.handle_key_down_at(
            KeyDownInput {
                mods: ctrl_shift,
                key: Some(KeyCode::Char(ch)),
                is_macos: false,
                is_key_equivalent: false,
                has_marked_text: false,
                physical_key: 0,
                key_input: None,
             option_meta: None },
            std::time::Instant::now(),
        );
        assert!(
            !matches!(out, KeyOutcome::RequestPaste { .. }),
            "Ctrl+Shift+{ch} must not paste into focused TextField"
        );
        assert!(
            !eff.actions.iter().any(|a| matches!(a, ClientAction::CopyClipboard(_))),
            "Ctrl+Shift+{ch} must not copy from focused TextField"
        );
    }
    // Verify Ctrl+Shift+A did NOT select all in inline rename ("Two" -> Backspace removes 'o' only, leaving "Tw").
    let _ = win_view.handle_key_down_at(
        KeyDownInput {
            mods: KeyMods::NONE,
            key: Some(KeyCode::Backspace),
            is_macos: false,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None },
        std::time::Instant::now(),
    );
    let (_, submit_eff) = win_view.handle_key_down_at(
        KeyDownInput {
            mods: KeyMods::NONE,
            key: Some(KeyCode::Enter),
            is_macos: false,
            is_key_equivalent: false,
            has_marked_text: false,
            physical_key: 0,
            key_input: None,
         option_meta: None },
        std::time::Instant::now(),
    );
    assert!(submit_eff.outbound.iter().any(|f| matches!(
        f.parse_client_control().ok().flatten(),
        Some(ClientControl::RenameTab { custom_title: Some(ref title), .. }) if title == "Tw"
    )));
}

#[test]
fn test_c1_clipboard_matrix_across_focus_layers() {
    use dorat_client::view_input::AttachmentPayload;
    use dorat_core::keybindings::KeybindingsConfig;
    use std::path::PathBuf;

    let mut view = make_view_with_state(
        Config {
            keybindings: KeybindingsConfig::platform_defaults(true),
            ..Config::default()
        },
        vec![make_workspace("ws1", Some("One"), &["t1"])],
        vec![make_tab("t1", "ws1", "One")],
        b"ready",
    );
    let finder_files = vec![PathBuf::from("/Users/test/my file.txt")];
    let png = vec![137u8, 80, 78, 71];
    let dib = vec![40u8, 0, 0, 0];

    // 1. Shortcut recorder ignores every payload (plain & escaped).
    let _ = view.execute(WindowCommand::OpenSettings(Some(SettingsCategory::Keybindings)));
    let _ = view.handle_hit_target(HitTarget::ModalItem(ModalAction::StartRecordKeybinding(
        KeyActionId::MinimizeWindow,
    )));
    for escaped in [false, true] {
        for payload in [
            ClipboardPayload::Text("abc".into()),
            ClipboardPayload::Files(finder_files.clone()),
            ClipboardPayload::Png(png.clone()),
            ClipboardPayload::Dib(dib.clone()),
        ] {
            let (att, eff) = view.handle_clipboard_paste(payload, escaped);
            assert!(att.is_none() && eff.outbound.is_empty());
        }
    }
    let _ = key_consumed(&mut view, KeyMods::NONE, KeyCode::Escape, true);
    let _ = key_consumed(&mut view, KeyMods::NONE, KeyCode::Escape, true);

    // 2. Non-text ActiveModal (ConfirmQuit) blocks all payloads.
    let _ = view.execute(WindowCommand::QuitGui);
    for escaped in [false, true] {
        for payload in [
            ClipboardPayload::Text("leak".into()),
            ClipboardPayload::Files(finder_files.clone()),
            ClipboardPayload::Png(png.clone()),
            ClipboardPayload::Dib(dib.clone()),
        ] {
            let (att, eff) = view.handle_clipboard_paste(payload, escaped);
            assert!(att.is_none() && eff.outbound.is_empty());
        }
    }
    let _ = key_consumed(&mut view, KeyMods::NONE, KeyCode::Escape, true);

    // 3. Search Bar: plain Files/Png/Dib blocked, escaped Files inserts escaped path!
    let _ = view.execute(WindowCommand::Find);
    for payload in [
        ClipboardPayload::Files(finder_files.clone()),
        ClipboardPayload::Png(png.clone()),
        ClipboardPayload::Dib(dib.clone()),
    ] {
        let (att, eff) = view.handle_clipboard_paste(payload, false);
        assert!(att.is_none() && eff.outbound.is_empty());
    }
    let (att, eff) = view.handle_clipboard_paste(ClipboardPayload::Files(finder_files.clone()), true);
    assert!(att.is_none() && eff.outbound.is_empty());
    let scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    assert_eq!(
        scene.chrome.search_bar.as_ref().unwrap().field.text,
        r"/Users/test/my\ file.txt"
    );

    // ActiveModal opened while SearchBar is focused beats SearchBar on paste & text commit!
    let _ = view.execute(WindowCommand::QuitGui);
    let _ = view.handle_clipboard_paste(ClipboardPayload::Text("blocked".into()), false);
    assert!(view.handle_text_commit("blocked-commit"));
    let scene2 = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    assert_eq!(
        scene2.chrome.search_bar.as_ref().unwrap().field.text,
        r"/Users/test/my\ file.txt"
    );
    let _ = key_consumed(&mut view, KeyMods::NONE, KeyCode::Escape, true);
    let _ = key_consumed(&mut view, KeyMods::NONE, KeyCode::Escape, true);

    // 4. Command Palette: escaped Files inserts escaped path and resets selection/scroll.
    let _ = view.execute(WindowCommand::CommandPalette);
    let (att, eff) = view.handle_clipboard_paste(ClipboardPayload::Files(finder_files.clone()), true);
    assert!(att.is_none() && eff.outbound.is_empty());
    let cp_scene = view
        .build_scene(PlatformChrome::MacOs, 1024.0, 680.0, 8.0, 16.0, None)
        .unwrap();
    assert_eq!(
        cp_scene.chrome.modal.unwrap().static_fields[0].field.text,
        r"/Users/test/my\ file.txt"
    );
    let _ = key_consumed(&mut view, KeyMods::NONE, KeyCode::Escape, true);

    // 5. Terminal state: exits Selection Mode, routes Text/escaped Files to PtyInput, plain Files/Png/Dib to AttachmentPayload.
    let _ = view.execute(WindowCommand::ToggleSelectionMode);
    let (att, eff) = view.handle_clipboard_paste(ClipboardPayload::Text("hi".into()), false);
    assert!(!view.is_selection_mode_active());
    assert!(att.is_none() && !eff.outbound.is_empty());

    let (att, eff) = view.handle_clipboard_paste(ClipboardPayload::Files(finder_files.clone()), true);
    assert!(att.is_none() && !eff.outbound.is_empty());

    let (att, _) = view.handle_clipboard_paste(ClipboardPayload::Files(finder_files), false);
    assert!(matches!(att, Some((_, _, AttachmentPayload::DroppedFiles { .. }))));

    let (att, _) = view.handle_clipboard_paste(ClipboardPayload::Png(png.clone()), false);
    assert!(matches!(
        att,
        Some((_, _, AttachmentPayload::PastedImage { ref filename_hint, .. })) if filename_hint == "clipboard.png"
    ));
    let (att, eff) = view.handle_clipboard_paste(ClipboardPayload::Png(png), true);
    assert!(att.is_none() && eff.outbound.is_empty());

    let (att, _) = view.handle_clipboard_paste(ClipboardPayload::Dib(dib.clone()), false);
    assert!(matches!(att, Some((_, _, AttachmentPayload::PastedDib { .. }))));
    let (att, eff) = view.handle_clipboard_paste(ClipboardPayload::Dib(dib), true);
    assert!(att.is_none() && eff.outbound.is_empty());
}

#[test]
fn test_c5_viewport_span_reader_boundaries() {
    use dorat_client::{LocalFileContext, match_at_with_context_and_exists};

    let tmp = std::env::temp_dir().join(format!("dorat-c5-span-reader-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("docs")).unwrap();
    let spec_file = tmp.join("docs/My Spec File.md");
    std::fs::write(&spec_file, "# c5\n").unwrap();
    let cwd = tmp.to_string_lossy().into_owned();
    let ctx = LocalFileContext {
        cwd: Some(&cwd),
        allow_local_files: true,
    };

    let mut term = Terminal::new(
        TerminalConfig {
            cols: 20,
            rows: 15,
            enable_write_pty: false,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    // Rows 0..=2: same-URI OSC 8 crossing a wide-char soft-wrap seam (col 19 spacer!) AND a `|` hard-wrap border.
    term.vt_write(
        "\x1b]8;;https://example.com/osc\x1b\\1234567890123456789界abc\x1b]8;;\x1b\\ |\r\n| \x1b]8;;https://example.com/osc\x1b\\def\x1b]8;;\x1b\\\r\n"
            .as_bytes(),
    );
    // Rows 3..=4: SGR-underlined URL crossing TUI `│` borders hard-wrap.
    term.vt_write("│ \x1b[4mhttps://ex.io/pa\x1b[24m │\r\n".as_bytes());
    term.vt_write("│ \x1b[4mth/wrapped-url\x1b[24m   │\r\n".as_bytes());
    // Rows 5..=6: SGR-underlined file with space + (line, col) crossing leading `>` hard-wrap border.
    term.vt_write(b"> \x1b[4mdocs/My Spec\x1b[24m\r\n");
    term.vt_write(b"> \x1b[4mFile.md(12, 4)\x1b[24m\r\n");
    // Rows 7..=8: plain unstyled URL crossing soft-wrap (25 chars on 20-col terminal).
    term.vt_write(b"https://plain.io/abcdefgh\r\n");
    // Rows 9..=10: plain unstyled URL crossing hard-wrap with `│` borders (must NOT stitch).
    term.vt_write("│ https://no.io/aa │\r\n".as_bytes());
    term.vt_write("│ bb/cc            │\r\n".as_bytes());
    // Rows 11..=12: plain unstyled local file crossing hard-wrap with leading `>` (must NOT stitch).
    term.vt_write(b"> docs/My Spec\r\n");
    term.vt_write(b"> File.md\r\n");

    let mut cache = LogicalLineCache::new();

    // 1. Same-URI OSC 8 spans rows 0, 1, and 2 across wide-char soft wrap + `|` border hard wrap.
    let osc8 =
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 2, 0, ctx, |p| p.exists())
            .expect("osc8 soft+border wrap");
    assert_eq!(
        osc8.action,
        ContentAction::OpenUrl {
            url: "https://example.com/osc".to_string(),
            is_explicit_underline: true,
        }
    );
    assert_eq!(osc8.segments.len(), 3, "got segments: {:?}", osc8.segments);
    assert_eq!(
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 3, 2, ctx, |p| p.exists()),
        Some(osc8.clone())
    );

    // 2. SGR-underlined URL crosses `│` borders hard wrap; hovering a plain cell on the
    //    same row first must NOT poison cache for the adjacent wrapped underlined link.
    let mut order_cache = LogicalLineCache::new();
    assert_eq!(
        match_at_with_context_and_exists(&term, &mut order_cache, "t1", 1, 0, 3, ctx, |p| p.exists()),
        None,
        "border cell at (0, 3) is not a link"
    );
    let ul_url_after_plain =
        match_at_with_context_and_exists(&term, &mut order_cache, "t1", 1, 4, 3, ctx, |p| p.exists())
            .expect("underlined url after plain hover must still stitch row 3 + row 4");
    assert_eq!(
        ul_url_after_plain.action,
        ContentAction::OpenUrl {
            url: "https://ex.io/path/wrapped-url".to_string(),
            is_explicit_underline: true,
        }
    );
    assert_eq!(ul_url_after_plain.segments.len(), 2);

    let ul_url =
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 4, 3, ctx, |p| p.exists())
            .expect("underlined url across box borders");
    assert_eq!(
        ul_url.action,
        ContentAction::OpenUrl {
            url: "https://ex.io/path/wrapped-url".to_string(),
            is_explicit_underline: true,
        }
    );
    assert_eq!(ul_url.segments.len(), 2);
    let ffi_url = cache.ffi_reads();
    let stats_url = cache.stat_checks();
    assert_eq!(
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 5, 4, ctx, |p| p.exists()),
        Some(ul_url)
    );
    assert_eq!(cache.ffi_reads(), ffi_url);
    assert_eq!(cache.stat_checks(), stats_url);

    // 3. SGR-underlined local file with space + (line, col) across leading `>` border.
    let ul_file =
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 4, 5, ctx, |p| p.exists())
            .expect("underlined spaced file with (line, col) across > border");
    assert_eq!(
        ul_file.action,
        ContentAction::OpenLocalFile {
            path: spec_file,
            line: Some(12),
            col: Some(4),
            is_explicit_underline: true,
        }
    );
    assert_eq!(ul_file.segments.len(), 2);
    let ffi_file = cache.ffi_reads();
    let stats_file = cache.stat_checks();
    assert_eq!(
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 5, 6, ctx, |p| p.exists()),
        Some(ul_file)
    );
    assert_eq!(cache.ffi_reads(), ffi_file);
    assert_eq!(cache.stat_checks(), stats_file);

    // 4. Plain unstyled URL stitches across soft wrap.
    let plain_soft =
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 2, 7, ctx, |p| p.exists())
            .expect("plain url soft wrap");
    assert_eq!(
        plain_soft.action,
        ContentAction::OpenUrl {
            url: "https://plain.io/abcdefgh".to_string(),
            is_explicit_underline: false,
        }
    );
    assert_eq!(plain_soft.segments.len(), 2);

    // 5. Plain unstyled URL NEVER stitches across hard wrap / `│` borders.
    let plain_hard =
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 4, 9, ctx, |p| p.exists())
            .expect("plain url row 9 only");
    assert_eq!(
        plain_hard.action,
        ContentAction::OpenUrl {
            url: "https://no.io/aa".to_string(),
            is_explicit_underline: false,
        }
    );
    assert_eq!(plain_hard.segments.len(), 1);
    assert!(
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 4, 10, ctx, |p| p.exists())
            .is_none()
    );

    // 6. Plain unstyled local file NEVER stitches across hard wrap / `>` border.
    assert!(
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 4, 11, ctx, |p| p.exists())
            .is_none()
    );
    assert!(
        match_at_with_context_and_exists(&term, &mut cache, "t1", 1, 4, 12, ctx, |p| p.exists())
            .is_none()
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
