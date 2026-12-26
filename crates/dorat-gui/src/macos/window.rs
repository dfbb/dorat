//! Native macOS AppKit multi-window shell (`NSApplication` + `NSWindow` + `DoratView`
//! implementing `NSTextInputClient`, keyboard/mouse/scroll/drag/appearance routing,
//! and GCD main-queue event-driven rendering via `MetalRenderer`).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use dispatch2::{DispatchQueue, DispatchTime};
use dorat_client::{
    ChromeLayout, ClientAction, ClientRuntime, Endpoint, HitTarget,
    PlatformChrome, PopoverAction, RectF, RenderKey, SnappedGrid, TERMINAL_BOTTOM_PADDING_PT,
    TERMINAL_SIDE_PADDING_PT, TERMINAL_TOP_PADDING_PT, TopBarMetrics, WorkspaceMenuEntry,
    min_desktop_window_size,
};
use dorat_core::config::{Config, load_config_lenient};
use dorat_core::history_format::{WindowGeometry, load_window_geometry, save_window_geometry};
use dorat_core::i18n::{Language, StrKey, t, tf};
use dorat_core::keybindings::{KeyActionId, KeyCode, KeyMods, KeybindingsConfig};
use dorat_core::power::{PowerPolicyState, PowerPolicyUpdate};
use dorat_core::protocol::ClientKind;
use dorat_core::security::NormalizedRemoteUrl;
use dorat_core::workspace::{TabId, WorkspaceId};
use dorat_vt::{KeyAction, KeyInput, Mods, MouseAction, MouseButton, MouseInput};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAppearanceCustomization, NSApplication, NSApplicationActivationPolicy,
    NSApplicationDelegate, NSApplicationTerminateReply, NSBackingStoreType, NSBeep,
    NSBitmapImageFileType, NSBitmapImageRep, NSBitmapImageRepPropertyKey, NSColor, NSCursor,
    NSDragOperation, NSDraggingDestination, NSDraggingInfo, NSEvent, NSEventModifierFlags,
    NSEventType, NSImage, NSMenu, NSMenuItem, NSPasteboard, NSPasteboardTypeFileURL,
    NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF, NSScreen, NSTextInputClient,
    NSTrackingRectTag, NSView, NSWindow, NSWindowDelegate, NSWindowOcclusionState,
    NSWindowStyleMask, NSWindowTitleVisibility,
};
use objc2_foundation::{
    MainThreadMarker, NSArray, NSAttributedString, NSAttributedStringKey, NSData, NSDictionary,
    NSInteger, NSNotification, NSNotFound, NSNumber, NSObject, NSObjectProtocol, NSPoint, NSRange,
    NSRangePointer, NSRect, NSSize, NSString, NSUInteger, NSURL, NSUserDefaults,
};
use objc2_quartz_core::CALayer;

use crate::icons_atlas::{app_icon_png_for_workspace, resolve_workspace_app_icon_index};
use crate::macos::metal::MetalRenderer;
use crate::macos::notifications::MacNotificationCenter;
use crate::macos::power::{MacPowerMonitor, read_system_power_snapshot};
use crate::single_instance::{
    SingleInstanceBindError, SingleInstanceCmd, SingleInstanceServer, try_notify_existing_gui,
};
use crate::window_state::{
    MonitorWorkArea, clamp_geometry_to_monitors, open_external_url, open_local_path,
};
use crate::{GuiEndpoint, GuiError, GuiLaunchOpts};

const DEFAULT_WINDOW_W: f64 = 1040.0;
const DEFAULT_WINDOW_H: f64 = 680.0;
const DEFERRED_RETRY_NS: i64 = 8_000_000; // 8ms (~1 frame at 120Hz) one-shot vsync retry when all IOSurfaces are in use
const GEOMETRY_SAVE_DEBOUNCE_NS: i64 = 300_000_000; // 300ms debounce for window.json persistence
const MAX_MACOS_PASTEBOARD_IMAGE_BYTES: usize = 64 * 1024 * 1024; // 64 MiB defensive upper bound before runtime size checks

/// Snapshot signature used to rebuild the native macOS menu bar only when inputs change.
#[derive(Clone, PartialEq, Eq)]
struct MenuSignature {
    allow_stop_server: bool,
    can_reopen_closed_tab: bool,
    lang: Language,
    keybindings: KeybindingsConfig,
    workspaces: Vec<WorkspaceMenuEntry>,
}

// ---------------------------------------------------------------------------
// Global Main-Thread Application & Window State
// ---------------------------------------------------------------------------

struct WindowEntry {
    id: u64,
    window: Retained<NSWindow>,
    view: Retained<DoratView>,
    _delegate: Retained<DoratWindowDelegate>,
    layer: Retained<CALayer>,
    runtime: Arc<ClientRuntime>,
    renderer: MetalRenderer,
    wake_pending: Arc<AtomicBool>,
    submitted_gen: u64,
    submitted_key: Option<RenderKey>,
    needs_surface_repaint: bool,
    is_visible: bool,
    sync_hold_timer_scheduled: bool,
    status_anim_deadline: Option<Instant>,
    status_anim_seq: u64,
    last_present_at: Option<Instant>,
    frame_pace_deadline: Option<Instant>,
    frame_pace_seq: u64,
    bypass_next_frame_pace: bool,
    deferred_retry_scheduled: Arc<AtomicBool>,
    last_has_exit_banner: bool,
    config: Config,
    preview_font_family: Option<String>,
    preview_ui_font_family: Option<String>,
    committed_cell_pt: (f32, f32),
    preview_resized_dirty: bool,
    preedit: String,
    marked_selected: NSRange,
    ime_handled_keydown: bool,
    key_text_accumulator: Option<Vec<String>>,
    last_chrome: Option<ChromeLayout>,
    last_snapped_grid: Option<SnappedGrid>,
    last_ime_cursor_rect: Option<RectF>,
    hand_cursor_active: bool,
    scroll_accum_px: f64,
    drag_tab: Option<(WorkspaceId, TabId)>,
    last_reorder_target: Option<usize>,
    drag_window: Option<(NSPoint, NSPoint)>,
    mouse_in_terminal: bool,
    any_mouse_button_down: bool,
}

impl WindowEntry {
    fn effective_font_family(&self) -> &str {
        self.preview_font_family
            .as_deref()
            .unwrap_or(&self.config.font_family)
    }

    fn effective_ui_font_family(&self) -> &str {
        self.preview_ui_font_family
            .as_deref()
            .unwrap_or(&self.config.ui_font_family)
    }

    fn committed_cell_pt_for_min_size(&self) -> (f32, f32) {
        if self.preview_font_family.is_some() {
            self.committed_cell_pt
        } else {
            let m = self.renderer.font_metrics();
            (m.cell_w_pt(), m.cell_h_pt())
        }
    }

    fn terminal_origin_pt(&self, vp: RectF) -> (f32, f32) {
        self.last_snapped_grid
            .filter(|g| g.scale > 0.0)
            .map(|g| g.origin_pt())
            .unwrap_or((vp.x, vp.y))
    }
}

struct AppState {
    opts: GuiLaunchOpts,
    endpoint: Endpoint,
    client_kind: ClientKind,
    next_window_id: u64,
    cascade_point: NSPoint,
    windows: HashMap<u64, WindowEntry>,
    active_window_id: Option<u64>,
    applied_app_icon: Option<u8>,
    app_icon_cache: HashMap<u8, Retained<NSImage>>,
    menu_icon_cache: HashMap<u8, Retained<NSImage>>,
    menu_workspace_ids: Vec<WorkspaceId>,
    applied_menu_signature: Option<MenuSignature>,
    cached_monospace_fonts: Option<Vec<String>>,
    cached_all_fonts: Option<Vec<String>>,
    geometry_save_seq: u64,
    power_policy: PowerPolicyState,
    power_debounce_seq: u64,
    app_quitting_confirmed: bool,
    launch_error: Option<GuiError>,
    menu_handler: Option<Retained<DoratMenuHandler>>,
    notification_center: Option<MacNotificationCenter>,
    _power_monitor: Option<MacPowerMonitor>,
    _app_delegate: Option<Retained<DoratAppDelegate>>,
    _single_instance: Option<SingleInstanceServer>,
}

thread_local! {
    static APP_STATE: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

fn with_app_state<R>(f: impl FnOnce(&mut AppState) -> R) -> Option<R> {
    APP_STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        borrow.as_mut().map(f)
    })
}

// ---------------------------------------------------------------------------
// Entry Point
// ---------------------------------------------------------------------------

fn single_instance_cmd_for_endpoint(ep: &GuiEndpoint) -> SingleInstanceCmd {
    match ep {
        GuiEndpoint::Local { .. } => SingleInstanceCmd::Activate,
        GuiEndpoint::Remote { url, password } => SingleInstanceCmd::ConnectRemote {
            url: url.clone(),
            password: password.clone(),
        },
    }
}

pub fn run_gui(opts: GuiLaunchOpts) -> Result<(), GuiError> {
    let mtm = MainThreadMarker::new().ok_or_else(|| {
        GuiError::Platform("macOS AppKit GUI must run on the main thread".to_string())
    })?;

    // Strict single-instance foreground GUI: bind `<state_dir>/gui.sock` BEFORE opening a window.
    let on_cmd: Arc<dyn Fn(SingleInstanceCmd) + Send + Sync> = Arc::new(|cmd| {
        DispatchQueue::main().exec_async(move || {
            if let Some(mtm) = MainThreadMarker::new() {
                handle_single_instance_cmd(cmd, mtm);
            }
        });
    });
    let single_instance = match SingleInstanceServer::bind(&opts.state_dir, on_cmd) {
        Ok(server) => server,
        Err(SingleInstanceBindError::AlreadyRunning) => {
            let cmd = single_instance_cmd_for_endpoint(&opts.endpoint);
            match try_notify_existing_gui(&opts.state_dir, &cmd) {
                Ok(true) => {}
                Ok(false) => {
                    std::thread::sleep(Duration::from_millis(50));
                    let _ = try_notify_existing_gui(&opts.state_dir, &cmd);
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "failed to notify existing macOS GUI instance"
                    );
                }
            }
            return Ok(());
        }
        Err(SingleInstanceBindError::Io(e)) => {
            return Err(GuiError::Platform(format!(
                "failed to bind single-instance socket: {e}"
            )));
        }
    };

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let default_icon = install_application_icon(&app);
    let mut app_icon_cache = HashMap::new();
    let applied_app_icon = if let Some(img) = default_icon {
        app_icon_cache.insert(0, img);
        Some(0)
    } else {
        None
    };

    let (endpoint, client_kind) = convert_endpoint(&opts.endpoint);
    let is_remote = client_kind != ClientKind::LocalDesktop;
    let (initial_config, _) = load_config_lenient(&opts.config_path);

    let app_delegate = DoratAppDelegate::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*app_delegate)));

    let menu_handler = DoratMenuHandler::new(mtm);
    let initial_menu_sig = MenuSignature {
        allow_stop_server: !is_remote,
        can_reopen_closed_tab: false,
        lang: initial_config.resolved_language(),
        keybindings: initial_config.keybindings.clone(),
        workspaces: Vec::new(),
    };
    let empty_menu_icons: HashMap<u8, Retained<NSImage>> = HashMap::new();
    rebuild_native_menus(
        &app,
        &menu_handler,
        &initial_menu_sig.keybindings,
        initial_menu_sig.allow_stop_server,
        initial_menu_sig.can_reopen_closed_tab,
        initial_menu_sig.lang,
        &initial_menu_sig.workspaces,
        &empty_menu_icons,
        mtm,
    );

    let initial_power_policy = PowerPolicyState::new(
        initial_config.power_saving_mode,
        read_system_power_snapshot(),
    );
    let power_monitor = MacPowerMonitor::new(Arc::new(|| {
        handle_power_event(false);
    }));
    let notification_center = MacNotificationCenter::new(Arc::new(|tab_id| {
        focus_tab_from_notification(tab_id);
    }));

    APP_STATE.with(|cell| {
        *cell.borrow_mut() = Some(AppState {
            opts,
            endpoint,
            client_kind,
            next_window_id: 1,
            cascade_point: NSPoint::new(0.0, 0.0),
            windows: HashMap::new(),
            active_window_id: None,
            applied_app_icon,
            app_icon_cache,
            menu_icon_cache: HashMap::new(),
            menu_workspace_ids: Vec::new(),
            applied_menu_signature: Some(initial_menu_sig),
            cached_monospace_fonts: None,
            cached_all_fonts: None,
            geometry_save_seq: 0,
            power_policy: initial_power_policy,
            power_debounce_seq: 0,
            app_quitting_confirmed: false,
            launch_error: None,
            menu_handler: Some(menu_handler),
            notification_center: Some(notification_center),
            _power_monitor: Some(power_monitor),
            _app_delegate: Some(app_delegate),
            _single_instance: Some(single_instance),
        });
    });

    // Window creation, firstResponder assignment, and app activation occur inside
    // `DoratAppDelegate::applicationDidFinishLaunching:` after AppKit completes
    // `finishLaunching` and brings up the main CFRunLoop, preventing cold-start
    // InputMethodKit (`IMKCFRunLoopWakeUpReliable`) Mach port races.
    app.run();

    // Cleanly tear down remaining window runtimes and single-instance socket if AppKit returns.
    let launch_error = APP_STATE.with(|cell| {
        if let Some(mut state) = cell.borrow_mut().take() {
            state._power_monitor.take();
            state.notification_center.take();
            state._single_instance.take();
            for (_, entry) in state.windows.drain() {
                entry.runtime.close();
            }
            state.launch_error.take()
        } else {
            None
        }
    });

    if let Some(err) = launch_error {
        return Err(err);
    }

    Ok(())
}

fn register_app_defaults() {
    let defaults = NSUserDefaults::standardUserDefaults();
    let k_autofill = NSString::from_str("NSAutoFillHeuristicControllerEnabled");
    let k_fullscreen = NSString::from_str("NSFullScreenMenuItemEverywhere");
    let k_press_hold = NSString::from_str("ApplePressAndHoldEnabled");
    let false_num = NSNumber::new_bool(false);
    let false_obj: &AnyObject = &false_num;
    let dict = NSDictionary::<NSString, AnyObject>::from_slices(
        &[&*k_autofill, &*k_fullscreen, &*k_press_hold],
        &[false_obj, false_obj, false_obj],
    );
    unsafe {
        defaults.registerDefaults(&dict);
    }
}

fn install_application_icon(app: &NSApplication) -> Option<Retained<NSImage>> {
    let image = decode_workspace_app_icon_image(0)?;
    unsafe {
        app.setApplicationIconImage(Some(&image));
    }
    Some(image)
}

/// Resolves which preset workspace icon index (`0..63`, `0` = default dorat app icon) the macOS
/// Dock/application icon should display given the active key window's icon and an optional
/// fallback window icon.
pub fn resolve_active_macos_app_icon_index(
    active_window_icon: Option<u8>,
    fallback_window_icon: Option<u8>,
) -> u8 {
    resolve_workspace_app_icon_index(active_window_icon.or(fallback_window_icon))
}

/// Decodes the macOS `NSImage` for workspace icon index `icon_index` (`0` = default `dorat` icon,
/// `1..63` = upscaled `128x128` Macintosh workspace icon PNG from the embedded atlas).
pub fn decode_workspace_app_icon_image(icon_index: u8) -> Option<Retained<NSImage>> {
    let png = app_icon_png_for_workspace(Some(icon_index));
    let data = NSData::with_bytes(&png);
    NSImage::initWithData(NSImage::alloc(), &data)
}

/// Decodes a crisp `16x16 pt` macOS menu icon `NSImage` backed by the `128x128` workspace PNG.
pub fn decode_workspace_menu_icon_image(icon_index: u8) -> Option<Retained<NSImage>> {
    let img = decode_workspace_app_icon_image(icon_index)?;
    img.setSize(NSSize::new(16.0, 16.0));
    Some(img)
}

fn sync_application_icon_for_active_window(mtm: MainThreadMarker) {
    let next_image: Option<Retained<NSImage>> = with_app_state(|state| {
        let active_icon = state
            .active_window_id
            .and_then(|wid| state.windows.get(&wid))
            .and_then(|e| e.runtime.active_workspace_icon_index());
        let fallback_icon = if active_icon.is_some() {
            None
        } else {
            state
                .windows
                .values()
                .next()
                .and_then(|e| e.runtime.active_workspace_icon_index())
        };
        let target_idx = resolve_active_macos_app_icon_index(active_icon, fallback_icon);
        if state.applied_app_icon == Some(target_idx) {
            return None;
        }
        let image = if let Some(cached) = state.app_icon_cache.get(&target_idx) {
            cached.clone()
        } else {
            let img = decode_workspace_app_icon_image(target_idx)?;
            state.app_icon_cache.insert(target_idx, img.clone());
            img
        };
        state.applied_app_icon = Some(target_idx);
        Some(image)
    })
    .flatten();

    if let Some(image) = next_image {
        let app = NSApplication::sharedApplication(mtm);
        unsafe {
            app.setApplicationIconImage(Some(&image));
        }
    }

    sync_native_menus_for_active_window(mtm, false);
}

fn convert_endpoint(ep: &GuiEndpoint) -> (Endpoint, ClientKind) {
    match ep {
        GuiEndpoint::Local { state_dir } => (
            Endpoint::Local {
                state_dir: state_dir.clone(),
            },
            ClientKind::LocalDesktop,
        ),
        GuiEndpoint::Remote { url, password } => (
            Endpoint::Remote {
                url: url.clone(),
                password: password.clone(),
            },
            ClientKind::RemoteDesktop,
        ),
    }
}

// ---------------------------------------------------------------------------
// Dynamic NSMenu Setup (Driven by All 24 Configurable Keybindings)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn rebuild_native_menus(
    app: &NSApplication,
    handler: &DoratMenuHandler,
    keybindings: &KeybindingsConfig,
    allow_stop_server: bool,
    can_reopen_closed_tab: bool,
    lang: Language,
    workspaces: &[WorkspaceMenuEntry],
    menu_icons: &HashMap<u8, Retained<NSImage>>,
    mtm: MainThreadMarker,
) {
    let main_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("MainMenu"));
    let target: &AnyObject = handler;

    // 1. App menu (dorat)
    let app_item = NSMenuItem::new(mtm);
    let app_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("dorat"));
    add_bound_menu_item(
        &app_menu,
        t(lang, StrKey::MenuSettings),
        sel!(openSettings:),
        KeyActionId::OpenSettings,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_bound_menu_item(
        &app_menu,
        t(lang, StrKey::MenuQuitDorat),
        sel!(quitGuiOnly:),
        KeyActionId::QuitGui,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_bound_menu_item(
        &app_menu,
        t(lang, StrKey::MenuQuitStopServer),
        sel!(quitAndStopServer:),
        KeyActionId::QuitStopServer,
        keybindings,
        Some(target),
        0,
        allow_stop_server,
        mtm,
    );
    app_item.setSubmenu(Some(&app_menu));
    main_menu.addItem(&app_item);

    // 2. Workspace menu: New Tab, Close Tab, dynamic icon-equipped workspace list, and New Workspace.
    //    (SelectTab1..9 and ToggleWorkspace keyboard shortcuts continue to work via `performKeyEquivalent:`.)
    let workspace_item = NSMenuItem::new(mtm);
    let workspace_menu = NSMenu::initWithTitle(
        mtm.alloc(),
        &NSString::from_str(t(lang, StrKey::MenuWorkspace)),
    );
    add_bound_menu_item(
        &workspace_menu,
        t(lang, KeyActionId::NewTab.str_key()),
        sel!(newTab:),
        KeyActionId::NewTab,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    add_bound_menu_item(
        &workspace_menu,
        t(lang, KeyActionId::CloseTab.str_key()),
        sel!(closeActiveTab:),
        KeyActionId::CloseTab,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    add_bound_menu_item(
        &workspace_menu,
        t(lang, KeyActionId::ReopenClosedTab.str_key()),
        sel!(reopenClosedTab:),
        KeyActionId::ReopenClosedTab,
        keybindings,
        Some(target),
        0,
        can_reopen_closed_tab,
        mtm,
    );
    if !workspaces.is_empty() {
        workspace_menu.addItem(&NSMenuItem::separatorItem(mtm));
        for (idx, ws) in workspaces.iter().enumerate() {
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(&ws.title),
                    Some(sel!(selectWorkspaceByTag:)),
                    &NSString::from_str(""),
                )
            };
            unsafe {
                item.setTarget(Some(target));
            }
            item.setTag(idx as NSInteger);
            item.setEnabled(true);
            item.setState(if ws.is_active { 1 } else { 0 });
            if let Some(icon_img) = menu_icons.get(&ws.icon_index) {
                item.setImage(Some(icon_img));
            }
            workspace_menu.addItem(&item);
        }
    }
    workspace_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_menu_item(
        &workspace_menu,
        t(lang, StrKey::ChromeNewWorkspace),
        sel!(createWorkspace:),
        "",
        NSEventModifierFlags::empty(),
        Some(target),
        0,
        true,
        mtm,
    );
    workspace_item.setSubmenu(Some(&workspace_menu));
    main_menu.addItem(&workspace_item);

    // 3. Edit menu
    let edit_item = NSMenuItem::new(mtm);
    let edit_menu =
        NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str(t(lang, StrKey::MenuEdit)));
    add_bound_menu_item(
        &edit_menu,
        t(lang, KeyActionId::Copy.str_key()),
        sel!(copySelection:),
        KeyActionId::Copy,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    add_bound_menu_item(
        &edit_menu,
        t(lang, KeyActionId::Paste.str_key()),
        sel!(pasteClipboard:),
        KeyActionId::Paste,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    edit_item.setSubmenu(Some(&edit_menu));
    main_menu.addItem(&edit_item);

    // 4. View menu (Font Size & Scrollback)
    let view_item = NSMenuItem::new(mtm);
    let view_menu =
        NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str(t(lang, StrKey::MenuView)));
    add_bound_menu_item(
        &view_menu,
        t(lang, KeyActionId::FontSizeIncrease.str_key()),
        sel!(increaseFontSize:),
        KeyActionId::FontSizeIncrease,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    add_bound_menu_item(
        &view_menu,
        t(lang, KeyActionId::FontSizeDecrease.str_key()),
        sel!(decreaseFontSize:),
        KeyActionId::FontSizeDecrease,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    add_bound_menu_item(
        &view_menu,
        t(lang, KeyActionId::FontSizeReset.str_key()),
        sel!(resetFontSize:),
        KeyActionId::FontSizeReset,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    view_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_bound_menu_item(
        &view_menu,
        t(lang, KeyActionId::ScrollPageUp.str_key()),
        sel!(scrollPageUp:),
        KeyActionId::ScrollPageUp,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    add_bound_menu_item(
        &view_menu,
        t(lang, KeyActionId::ScrollPageDown.str_key()),
        sel!(scrollPageDown:),
        KeyActionId::ScrollPageDown,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    view_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_bound_menu_item(
        &view_menu,
        t(lang, KeyActionId::ResetTerminal.str_key()),
        sel!(resetTerminal:),
        KeyActionId::ResetTerminal,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    view_item.setSubmenu(Some(&view_menu));
    main_menu.addItem(&view_item);

    // 5. Window menu
    let window_item = NSMenuItem::new(mtm);
    let window_menu = NSMenu::initWithTitle(
        mtm.alloc(),
        &NSString::from_str(t(lang, StrKey::MenuWindow)),
    );
    add_bound_menu_item(
        &window_menu,
        t(lang, StrKey::MenuMinimize),
        sel!(minimizeWindow:),
        KeyActionId::MinimizeWindow,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    add_menu_item(
        &window_menu,
        t(lang, StrKey::MenuZoom),
        sel!(performZoom:),
        "",
        NSEventModifierFlags::empty(),
        None,
        0,
        true,
        mtm,
    );
    window_item.setSubmenu(Some(&window_menu));
    main_menu.addItem(&window_item);

    app.setMainMenu(Some(&main_menu));
    app.setWindowsMenu(Some(&window_menu));
}

fn sync_native_menus_for_window_opt(
    target_window_id: Option<u64>,
    force: bool,
    mtm: MainThreadMarker,
) {
    let rebuild_args = with_app_state(|state| {
        let handler = state.menu_handler.clone()?;
        let wid = target_window_id
            .or(state.active_window_id)
            .or_else(|| state.windows.keys().next().copied())?;
        let entry = state.windows.get(&wid)?;
        let sig = MenuSignature {
            allow_stop_server: !entry.runtime.is_remote(),
            can_reopen_closed_tab: entry.runtime.closed_tab_count() > 0,
            lang: entry.runtime.resolved_language(),
            keybindings: entry.config.keybindings.clone(),
            workspaces: entry.runtime.workspace_menu_entries(),
        };
        if !force && state.applied_menu_signature.as_ref() == Some(&sig) {
            return None;
        }
        let mut menu_icons: HashMap<u8, Retained<NSImage>> = HashMap::new();
        for ws in &sig.workspaces {
            let idx = ws.icon_index;
            if let Some(cached) = state.menu_icon_cache.get(&idx) {
                menu_icons.insert(idx, cached.clone());
            } else if let Some(img) = decode_workspace_menu_icon_image(idx) {
                state.menu_icon_cache.insert(idx, img.clone());
                menu_icons.insert(idx, img);
            }
        }
        state.menu_workspace_ids = sig.workspaces.iter().map(|w| w.id.clone()).collect();
        state.applied_menu_signature = Some(sig.clone());
        Some((handler, sig, menu_icons))
    })
    .flatten();

    if let Some((handler, sig, menu_icons)) = rebuild_args {
        let app = NSApplication::sharedApplication(mtm);
        rebuild_native_menus(
            &app,
            &handler,
            &sig.keybindings,
            sig.allow_stop_server,
            sig.can_reopen_closed_tab,
            sig.lang,
            &sig.workspaces,
            &menu_icons,
            mtm,
        );
    }
}

fn sync_native_menus_for_active_window(mtm: MainThreadMarker, force: bool) {
    sync_native_menus_for_window_opt(None, force, mtm);
}

fn rebuild_menus_for_window(window_id: u64, mtm: MainThreadMarker) {
    sync_native_menus_for_window_opt(Some(window_id), true, mtm);
}

#[allow(clippy::too_many_arguments)]
fn add_bound_menu_item(
    menu: &NSMenu,
    title: &str,
    action: objc2::runtime::Sel,
    action_id: KeyActionId,
    keybindings: &KeybindingsConfig,
    target: Option<&AnyObject>,
    tag: NSInteger,
    enabled: bool,
    mtm: MainThreadMarker,
) {
    let (key_equiv, mods) = match keybindings.get(action_id) {
        Some(binding) => match binding.key.macos_key_equivalent() {
            Some(eq) => (eq, key_mods_to_nsevent_flags(binding.mods)),
            None => (String::new(), NSEventModifierFlags::empty()),
        },
        None => (String::new(), NSEventModifierFlags::empty()),
    };
    add_menu_item(
        menu,
        title,
        action,
        &key_equiv,
        mods,
        target,
        tag,
        enabled,
        mtm,
    );
}

#[allow(clippy::too_many_arguments)]
fn add_menu_item(
    menu: &NSMenu,
    title: &str,
    action: objc2::runtime::Sel,
    key_equiv: &str,
    modifiers: NSEventModifierFlags,
    target: Option<&AnyObject>,
    tag: NSInteger,
    enabled: bool,
    mtm: MainThreadMarker,
) {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            mtm.alloc(),
            &NSString::from_str(title),
            Some(action),
            &NSString::from_str(key_equiv),
        )
    };
    item.setKeyEquivalentModifierMask(modifiers);
    if let Some(t) = target {
        unsafe {
            item.setTarget(Some(t));
        }
    }
    item.setTag(tag);
    item.setEnabled(enabled);
    menu.addItem(&item);
}

// ---------------------------------------------------------------------------
// Window Geometry Persistence (`<history_dir>/window.json`)
// ---------------------------------------------------------------------------

fn collect_macos_monitors(mtm: MainThreadMarker) -> Vec<MonitorWorkArea> {
    let screens = NSScreen::screens(mtm);
    let count = screens.count();
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let screen = screens.objectAtIndex(i);
        let vf = screen.visibleFrame();
        let area = MonitorWorkArea::new(vf.origin.x, vf.origin.y, vf.size.width, vf.size.height);
        if area.is_valid() {
            out.push(area);
        }
    }
    out
}

fn capture_window_geometry(window: &NSWindow) -> WindowGeometry {
    let frame = window.frame();
    let screen_hint = window.screen().map(|s| s.localizedName().to_string());
    WindowGeometry {
        x: frame.origin.x,
        y: frame.origin.y,
        width: frame.size.width,
        height: frame.size.height,
        maximized: window.isZoomed(),
        screen_hint,
    }
}

fn save_window_geometry_now(window_id: u64) {
    let payload = with_app_state(|state| {
        let entry = state.windows.get(&window_id)?;
        if entry.window.isMiniaturized() {
            return None;
        }
        let geom = capture_window_geometry(&entry.window);
        if !geom.is_valid() {
            return None;
        }
        Some((state.opts.history_dir.join("window.json"), geom))
    })
    .flatten();

    if let Some((path, geom)) = payload
        && let Err(e) = save_window_geometry(&path, &geom)
    {
        tracing::warn!(error = %e, path = %path.display(), "failed to save window.json");
    }
}

fn save_all_window_geometries() {
    let payload = with_app_state(|state| {
        let target_id = state
            .active_window_id
            .filter(|id| state.windows.contains_key(id))
            .or_else(|| state.windows.keys().next().copied())?;
        let entry = state.windows.get(&target_id)?;
        if entry.window.isMiniaturized() {
            return None;
        }
        let geom = capture_window_geometry(&entry.window);
        if !geom.is_valid() {
            return None;
        }
        Some((state.opts.history_dir.join("window.json"), geom))
    })
    .flatten();

    if let Some((path, geom)) = payload
        && let Err(e) = save_window_geometry(&path, &geom)
    {
        tracing::warn!(error = %e, path = %path.display(), "failed to save window.json");
    }
}

fn schedule_debounced_geometry_save(window_id: u64) {
    let seq = with_app_state(|state| {
        state.geometry_save_seq = state.geometry_save_seq.wrapping_add(1);
        state.geometry_save_seq
    });
    let Some(seq) = seq else {
        return;
    };
    let when = DispatchTime::NOW.time(GEOMETRY_SAVE_DEBOUNCE_NS);
    let _ = DispatchQueue::main().after(when, move || {
        let should_save =
            with_app_state(|state| state.geometry_save_seq == seq).unwrap_or(false);
        if should_save {
            save_window_geometry_now(window_id);
        }
    });
}

fn apply_window_cursor(hand: bool) {
    if hand {
        NSCursor::pointingHandCursor().set();
    } else {
        NSCursor::arrowCursor().set();
    }
}

// ---------------------------------------------------------------------------
// Window Creation, Wake & Rendering
// ---------------------------------------------------------------------------

fn focus_existing_window(mtm: MainThreadMarker) -> Option<u64> {
    let existing = with_app_state(|state| {
        if state.windows.is_empty() {
            return None;
        }
        let id = state
            .active_window_id
            .filter(|wid| state.windows.contains_key(wid))
            .or_else(|| state.windows.keys().next().copied())?;
        let entry = state.windows.get_mut(&id)?;
        entry.is_visible = true;
        state.active_window_id = Some(id);
        Some((id, entry.window.clone()))
    })
    .flatten();

    if let Some((wid, win)) = existing {
        if win.isMiniaturized() {
            win.deminiaturize(None);
        }
        win.makeKeyAndOrderFront(None);
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        sync_application_icon_for_active_window(mtm);
        render_window(wid, true);
        return Some(wid);
    }
    None
}

fn handle_single_instance_cmd(cmd: SingleInstanceCmd, mtm: MainThreadMarker) {
    match cmd {
        SingleInstanceCmd::Activate => {
            let _ = focus_existing_window(mtm);
        }
        SingleInstanceCmd::ConnectRemote { url, password } => {
            if let Some(wid) = focus_existing_window(mtm) {
                apply_switch_to_remote(wid, url, password, mtm);
            } else {
                // Arrived during cold launch before `applicationDidFinishLaunching:` created the
                // single window: switch initial launch target directly to remote mode.
                let menu_rebuild = with_app_state(|state| {
                    state.endpoint = Endpoint::Remote {
                        url: url.clone(),
                        password: password.clone(),
                    };
                    state.client_kind = ClientKind::RemoteDesktop;
                    state.opts.endpoint = GuiEndpoint::Remote { url, password };
                    let (cfg, _) = load_config_lenient(&state.opts.config_path);
                    let lang = cfg.resolved_language();
                    state.menu_workspace_ids.clear();
                    state.applied_menu_signature = Some(MenuSignature {
                        allow_stop_server: false,
                        can_reopen_closed_tab: false,
                        lang,
                        keybindings: cfg.keybindings.clone(),
                        workspaces: Vec::new(),
                    });
                    state
                        .menu_handler
                        .clone()
                        .map(|h| (h, cfg.keybindings, lang))
                })
                .flatten();
                if let Some((handler, keybindings, lang)) = menu_rebuild {
                    let app = NSApplication::sharedApplication(mtm);
                    let empty_icons: HashMap<u8, Retained<NSImage>> = HashMap::new();
                    rebuild_native_menus(
                        &app,
                        &handler,
                        &keybindings,
                        false,
                        false,
                        lang,
                        &[],
                        &empty_icons,
                        mtm,
                    );
                }
            }
        }
    }
}

fn apply_switch_to_remote(
    window_id: u64,
    url: NormalizedRemoteUrl,
    password: String,
    mtm: MainThreadMarker,
) {
    let runtime = with_app_state(|state| {
        state.endpoint = Endpoint::Remote {
            url: url.clone(),
            password: password.clone(),
        };
        state.client_kind = ClientKind::RemoteDesktop;
        state.opts.endpoint = GuiEndpoint::Remote {
            url: url.clone(),
            password: password.clone(),
        };
        state
            .windows
            .get(&window_id)
            .map(|e| Arc::clone(&e.runtime))
    })
    .flatten();

    if let Some(rt) = runtime {
        rt.switch_to_remote(url, password);
        rebuild_menus_for_window(window_id, mtm);
        sync_application_icon_for_active_window(mtm);
        render_window(window_id, true);
    }
}

fn apply_switch_to_local(window_id: u64) {
    let info = with_app_state(|state| {
        let entry = state.windows.get(&window_id)?;
        Some((
            Arc::clone(&entry.runtime),
            state.opts.ensure_local_server.clone(),
            state.opts.state_dir.clone(),
        ))
    })
    .flatten();
    let Some((runtime, starter, state_dir)) = info else {
        return;
    };

    let rt_bg = Arc::clone(&runtime);
    let spawn_res = std::thread::Builder::new()
        .name("dorat-local-start".to_string())
        .spawn(move || {
            let result = match starter {
                Some(start_fn) => start_fn(),
                None => Ok(Endpoint::Local { state_dir }),
            };
            match result {
                Ok(ep) => {
                    rt_bg.switch_to_local(ep.clone());
                    DispatchQueue::main().exec_async(move || {
                        if let Some(mtm) = MainThreadMarker::new() {
                            with_app_state(|state| {
                                if let Endpoint::Local { state_dir: ref sd } = ep {
                                    state.opts.endpoint = GuiEndpoint::Local {
                                        state_dir: sd.clone(),
                                    };
                                }
                                state.endpoint = ep;
                                state.client_kind = ClientKind::LocalDesktop;
                            });
                            rebuild_menus_for_window(window_id, mtm);
                            sync_application_icon_for_active_window(mtm);
                            render_window(window_id, true);
                        }
                    });
                }
                Err(msg) => {
                    let lang = rt_bg.resolved_language();
                    let summary = tf(lang, StrKey::RemoteErrStartLocalFailed, &[("detail", &msg)]);
                    rt_bg.set_remote_connect_error(summary, String::new(), false);
                }
            }
        });

    if let Err(e) = spawn_res {
        let lang = runtime.resolved_language();
        let detail = e.to_string();
        let summary = tf(
            lang,
            StrKey::RemoteErrStartLocalFailed,
            &[("detail", &detail)],
        );
        runtime.set_remote_connect_error(summary, String::new(), false);
    }
}

fn open_new_window(mtm: MainThreadMarker) -> Result<u64, GuiError> {
    // Strict single-window foreground GUI: never open a 2nd window if one already exists;
    // deminiaturize and focus the existing window instead (handles OpenNewWindow, Dock reopen,
    // and single-instance Activate uniformly).
    if let Some(existing_id) = focus_existing_window(mtm) {
        return Ok(existing_id);
    }

    let (
        window_id,
        endpoint,
        client_kind,
        config_path,
        state_dir,
        history_dir,
        cascade_pt,
        cascade_index,
        initial_power_tier,
    ) = with_app_state(|state| {
        let id = state.next_window_id;
        state.next_window_id += 1;
        (
            id,
            state.endpoint.clone(),
            state.client_kind,
            state.opts.config_path.clone(),
            state.opts.state_dir.clone(),
            state.opts.history_dir.clone(),
            state.cascade_point,
            state.windows.len(),
            state.power_policy.tier(),
        )
    })
    .ok_or_else(|| GuiError::Platform("AppState not initialized".to_string()))?;

    let (local_config, _warnings) = load_config_lenient(&config_path);

    // Start connecting to the server and syncing StateSnapshot in parallel with Metal
    // shader compilation & font/icon atlas construction so Frame 1 already has all tabs loaded.
    let wake_pending = Arc::new(AtomicBool::new(false));
    let waker = make_window_waker(window_id, Arc::clone(&wake_pending));
    let runtime = Arc::new(
        ClientRuntime::spawn_with_state_dir(
            endpoint,
            client_kind,
            config_path,
            state_dir,
            local_config.clone(),
            waker,
        )
        .map_err(|e| GuiError::Client(e.to_string()))?,
    );

    let frame = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(DEFAULT_WINDOW_W, DEFAULT_WINDOW_H),
    );
    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::Resizable
        | NSWindowStyleMask::FullSizeContentView;

    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            frame,
            style,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    window.setTitle(&NSString::from_str("dorat"));
    window.setTitlebarAppearsTransparent(true);
    window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
    window.setMovableByWindowBackground(false);
    window.setAcceptsMouseMovedEvents(true);
    unsafe {
        window.setReleasedWhenClosed(false);
    }
    apply_window_opacity(&window, local_config.opacity);

    let mut scale_factor = (window.backingScaleFactor() as f32).max(1.0);
    let mut renderer = MetalRenderer::new_with_ui_font(
        &local_config.font_family,
        local_config.font_size,
        &local_config.ui_font_family,
        local_config.ui_font_size,
        scale_factor,
    )?;
    let mut metrics = renderer.font_metrics();
    let mut ui_metrics = renderer.ui_font_advance_metrics();

    let (min_w_pt, min_h_pt) = min_desktop_window_size(
        TopBarMetrics::for_ui_font_size(local_config.ui_font_size, true),
        metrics.cell_w_pt(),
        metrics.cell_h_pt(),
        false,
    );
    let min_w = f64::from(min_w_pt.ceil());
    let min_h = f64::from(min_h_pt.ceil());

    let geom_path = history_dir.join("window.json");
    let saved_geom = match load_window_geometry(&geom_path) {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!(error = %e, path = %geom_path.display(), "ignoring corrupt window.json");
            None
        }
    };

    if let Some(saved) = saved_geom {
        let monitors = collect_macos_monitors(mtm);
        let clamped = clamp_geometry_to_monitors(&saved, &monitors, min_w, min_h, cascade_index);
        let target_frame = NSRect::new(
            NSPoint::new(clamped.x, clamped.y),
            NSSize::new(clamped.width, clamped.height),
        );
        window.setFrame_display(target_frame, false);
        if clamped.maximized && cascade_index == 0 && !window.isZoomed() {
            window.zoom(None);
        }
        // Re-sync DPI if the restored monitor has a different backing scale factor.
        let post_scale = (window.backingScaleFactor() as f32).max(1.0);
        if (post_scale - scale_factor).abs() > 0.01 {
            scale_factor = post_scale;
            if let Err(e) = renderer.rebuild_font(
                &local_config.font_family,
                local_config.font_size,
                scale_factor,
            ) {
                tracing::warn!(error = %e, "failed to rebuild font atlas for restored screen DPI");
            } else {
                metrics = renderer.font_metrics();
            }
            if let Err(e) = renderer.rebuild_ui_font(
                &local_config.ui_font_family,
                local_config.ui_font_size,
                scale_factor,
            ) {
                tracing::warn!(error = %e, "failed to rebuild UI font atlas for restored screen DPI");
            } else {
                ui_metrics = renderer.ui_font_advance_metrics();
            }
        }
    } else if cascade_pt.x == 0.0 && cascade_pt.y == 0.0 {
        window.center();
        let next_pt = window.cascadeTopLeftFromPoint(NSPoint::new(20.0, 20.0));
        with_app_state(|s| s.cascade_point = next_pt);
    } else {
        let next_pt = window.cascadeTopLeftFromPoint(cascade_pt);
        with_app_state(|s| s.cascade_point = next_pt);
    }

    // Layer-hosting NSView flush to (0,0) covering full window including transparent titlebar.
    let layer = CALayer::layer();
    layer.setContentsScale(f64::from(scale_factor));
    layer.setOpaque(local_config.opacity >= 1.0);
    layer.setContentsGravity(&NSString::from_str("topLeft"));

    let content_frame = window.contentRectForFrameRect(window.frame());
    let view = DoratView::new(
        mtm,
        window_id,
        NSRect::new(NSPoint::new(0.0, 0.0), content_frame.size),
    );
    view.setLayer(Some(&layer));
    view.setWantsLayer(true);
    let dragged_types = unsafe {
        NSArray::from_slice(&[
            NSPasteboardTypeFileURL,
            NSPasteboardTypePNG,
            NSPasteboardTypeTIFF,
            NSPasteboardTypeString,
        ])
    };
    view.registerForDraggedTypes(&dragged_types);

    window.setContentView(Some(&view));
    apply_min_window_size(
        &window,
        metrics.cell_w_pt(),
        metrics.cell_h_pt(),
        local_config.ui_font_size,
        false,
    );

    let delegate = DoratWindowDelegate::new(mtm, window_id);
    window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    window.makeFirstResponder(Some(&view));

    let is_dark = detect_dark_appearance(&view);
    runtime.set_appearance(is_dark);
    runtime.set_power_tier(initial_power_tier);
    runtime.set_ui_font_metrics_table(ui_metrics);

    let bounds = view.bounds();
    let vp_pt = compute_terminal_viewport_pt(
        bounds.size.width as f32,
        bounds.size.height as f32,
        local_config.ui_font_size,
        false,
    );
    let cell_pt = (metrics.cell_w_pt(), metrics.cell_h_pt());
    runtime.on_focus_change(true, vp_pt, cell_pt);

    let entry = WindowEntry {
        id: window_id,
        window: window.clone(),
        view,
        _delegate: delegate,
        layer,
        runtime,
        renderer,
        wake_pending,
        submitted_gen: 0,
        submitted_key: None,
        needs_surface_repaint: true,
        is_visible: true,
        sync_hold_timer_scheduled: false,
        status_anim_deadline: None,
        status_anim_seq: 0,
        last_present_at: None,
        frame_pace_deadline: None,
        frame_pace_seq: 0,
        bypass_next_frame_pace: true,
        deferred_retry_scheduled: Arc::new(AtomicBool::new(false)),
        last_has_exit_banner: false,
        config: local_config,
        preview_font_family: None,
        preview_ui_font_family: None,
        committed_cell_pt: cell_pt,
        preview_resized_dirty: false,
        preedit: String::new(),
        marked_selected: NSRange::new(0, 0),
        ime_handled_keydown: false,
        key_text_accumulator: None,
        last_chrome: None,
        last_snapped_grid: None,
        last_ime_cursor_rect: None,
        hand_cursor_active: false,
        scroll_accum_px: 0.0,
        drag_tab: None,
        last_reorder_target: None,
        drag_window: None,
        mouse_in_terminal: false,
        any_mouse_button_down: false,
    };

    with_app_state(|state| {
        state.windows.insert(window_id, entry);
        state.active_window_id = Some(window_id);
    });

    window.makeKeyAndOrderFront(None);
    sync_application_icon_for_active_window(mtm);
    render_window(window_id, true);

    Ok(window_id)
}

fn make_window_waker(window_id: u64, wake_pending: Arc<AtomicBool>) -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(move || {
        if !wake_pending.swap(true, Ordering::SeqCst) {
            DispatchQueue::main().exec_async(move || {
                process_window_wake(window_id);
            });
        }
    })
}

/// Schedules a single coalesced one-shot main-queue wakeup after ~1 vsync (8ms) when all
/// `IOSurface` slots are currently held by Metal/WindowServer. Zero timers run while idle.
fn schedule_deferred_retry(
    window_id: u64,
    retry_scheduled: Arc<AtomicBool>,
    wake_pending: Arc<AtomicBool>,
) {
    if retry_scheduled.swap(true, Ordering::SeqCst) {
        return;
    }
    let retry_for_cb = Arc::clone(&retry_scheduled);
    let when = DispatchTime::NOW.time(DEFERRED_RETRY_NS);
    if DispatchQueue::main()
        .after(when, move || {
            retry_for_cb.store(false, Ordering::SeqCst);
            let is_visible = with_app_state(|state| {
                state.windows.get(&window_id).is_some_and(|e| e.is_visible)
            })
            .unwrap_or(false);
            if is_visible && !wake_pending.swap(true, Ordering::SeqCst) {
                process_window_wake(window_id);
            }
        })
        .is_err()
    {
        retry_scheduled.store(false, Ordering::SeqCst);
    }
}

/// Schedules a single coalesced one-shot main-queue wakeup for DEC Mode 2026 Synchronized Output
/// hold expiration (clamped to `1ms..=160ms`).
fn schedule_sync_hold_wake(entry: &mut WindowEntry, deadline: Instant) {
    if entry.sync_hold_timer_scheduled || !entry.is_visible {
        return;
    }
    entry.sync_hold_timer_scheduled = true;
    let window_id = entry.id;
    let wake_pending = Arc::clone(&entry.wake_pending);
    let delay_ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .clamp(1, 160) as i64;
    let when = DispatchTime::NOW.time(delay_ms * 1_000_000);
    if DispatchQueue::main()
        .after(when, move || {
            let should_wake = with_app_state(|state| {
                let Some(e) = state.windows.get_mut(&window_id) else {
                    return false;
                };
                e.sync_hold_timer_scheduled = false;
                e.is_visible
            })
            .unwrap_or(false);
            if should_wake && !wake_pending.swap(true, Ordering::SeqCst) {
                process_window_wake(window_id);
            }
        })
        .is_err()
    {
        entry.sync_hold_timer_scheduled = false;
    }
}

/// Schedules a coalesced one-shot main-queue wakeup for animated tab status icons or active
/// modal countdowns (`ConfirmQuit`). Zero timers run when idle; when a window is hidden/occluded,
/// tab animations pause while modal countdown timers still advance cleanly.
fn schedule_status_anim_wake(entry: &mut WindowEntry, now: Instant, delay_ms: u64) {
    let clamped_ms = delay_ms.clamp(1, 1000);
    let target_deadline = now + Duration::from_millis(clamped_ms);
    if let Some(existing) = entry.status_anim_deadline
        && existing <= target_deadline
    {
        return;
    }
    entry.status_anim_deadline = Some(target_deadline);
    entry.status_anim_seq = entry.status_anim_seq.wrapping_add(1);
    let seq = entry.status_anim_seq;
    let window_id = entry.id;
    let wake_pending = Arc::clone(&entry.wake_pending);
    let when = DispatchTime::NOW.time((clamped_ms as i64) * 1_000_000);
    if DispatchQueue::main()
        .after(when, move || {
            let should_wake = with_app_state(|state| {
                let Some(e) = state.windows.get_mut(&window_id) else {
                    return false;
                };
                if e.status_anim_seq != seq {
                    return false;
                }
                e.status_anim_deadline = None;
                if e.is_visible {
                    e.runtime.next_animation_delay_ms().is_some()
                } else {
                    e.runtime.next_modal_timer_delay_ms().is_some()
                }
            })
            .unwrap_or(false);
            if should_wake && !wake_pending.swap(true, Ordering::SeqCst) {
                process_window_wake(window_id);
            }
        })
        .is_err()
    {
        entry.status_anim_deadline = None;
    }
}

fn reconcile_status_anim_wake(entry: &mut WindowEntry, now: Instant) {
    let delay_ms = if entry.is_visible {
        entry.runtime.next_animation_delay_ms_at(now)
    } else {
        entry.runtime.next_modal_timer_delay_ms_at(now)
    };
    if let Some(delay_ms) = delay_ms {
        schedule_status_anim_wake(entry, now, delay_ms);
    }
}

/// Schedules a coalesced one-shot wakeup for continuous frame pacing in `Reduced`/`Saver` tiers.
fn schedule_frame_pace_wake(entry: &mut WindowEntry, now: Instant, remaining: Duration) {
    let delay_ns = (remaining.as_nanos() as i64).clamp(1_000_000, 100_000_000);
    let target_deadline = now + Duration::from_nanos(delay_ns as u64);
    if let Some(existing) = entry.frame_pace_deadline
        && existing <= target_deadline
    {
        return;
    }
    entry.frame_pace_deadline = Some(target_deadline);
    entry.frame_pace_seq = entry.frame_pace_seq.wrapping_add(1);
    let seq = entry.frame_pace_seq;
    let window_id = entry.id;
    let wake_pending = Arc::clone(&entry.wake_pending);
    let when = DispatchTime::NOW.time(delay_ns);
    if DispatchQueue::main()
        .after(when, move || {
            let should_wake = with_app_state(|state| {
                let Some(e) = state.windows.get_mut(&window_id) else {
                    return false;
                };
                if e.frame_pace_seq != seq {
                    return false;
                }
                e.frame_pace_deadline = None;
                e.is_visible
            })
            .unwrap_or(false);
            if should_wake && !wake_pending.swap(true, Ordering::SeqCst) {
                process_window_wake(window_id);
            }
        })
        .is_err()
    {
        entry.frame_pace_deadline = None;
    }
}

fn apply_power_policy_update_locked(state: &mut AppState, upd: PowerPolicyUpdate, now: Instant) {
    state.power_debounce_seq = state.power_debounce_seq.wrapping_add(1);
    if let Some(deadline) = upd.debounce_deadline {
        let seq = state.power_debounce_seq;
        let remaining = deadline.saturating_duration_since(now);
        let delay_ns = (remaining.as_nanos() as i64).clamp(1_000_000, 10_000_000_000);
        let when = DispatchTime::NOW.time(delay_ns);
        let _ = DispatchQueue::main().after(when, move || {
            let flush_now = Instant::now();
            with_app_state(|s| {
                if s.power_debounce_seq != seq {
                    return;
                }
                let flushed = s.power_policy.flush_debounce(flush_now);
                apply_power_policy_update_locked(s, flushed, flush_now);
            });
        });
    }

    if upd.tier_changed {
        for entry in state.windows.values_mut() {
            entry.runtime.set_power_tier(upd.tier);
            reconcile_status_anim_wake(entry, now);
        }
    }
}

fn handle_power_event(immediate: bool) {
    let now = Instant::now();
    let snap = read_system_power_snapshot();
    with_app_state(|state| {
        let upd = if immediate {
            state.power_policy.apply_immediate(snap)
        } else {
            state.power_policy.update_snapshot(snap, now)
        };
        apply_power_policy_update_locked(state, upd, now);
    });
}

fn focus_tab_from_notification(tab_id: TabId) {
    let target = with_app_state(|state| {
        let wid = state
            .active_window_id
            .filter(|id| state.windows.contains_key(id))
            .or_else(|| state.windows.keys().next().copied())?;
        let entry = state.windows.get_mut(&wid)?;
        entry.is_visible = true;
        entry.bypass_next_frame_pace = true;
        let has_banner = entry.runtime.tab_has_exit_banner(&tab_id);
        let (vp, cell) = entry_viewport_and_cell_for_banner(entry, has_banner);
        Some((entry.window.clone(), Arc::clone(&entry.runtime), vp, cell))
    })
    .flatten();

    if let Some((window, rt, vp, cell)) = target {
        if window.isMiniaturized() {
            window.deminiaturize(None);
        }
        window.makeKeyAndOrderFront(None);
        if let Some(mtm) = MainThreadMarker::new() {
            let app = NSApplication::sharedApplication(mtm);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
        }
        rt.handle_hit_target(HitTarget::Tab(tab_id), vp, cell);
    }
}

/// Schedules an asynchronous main-queue render wakeup for IMK callbacks (`insertText:`,
/// `setMarkedText:`, `unmarkText`) invoked outside `keyDown:` so Metal/IOSurface work
/// never blocks an active InputMethodKit Mach port reply.
fn schedule_async_window_render(window_id: u64) {
    let wake_pending = with_app_state(|state| {
        state
            .windows
            .get(&window_id)
            .map(|e| Arc::clone(&e.wake_pending))
    })
    .flatten();
    if let Some(wake_pending) = wake_pending
        && !wake_pending.swap(true, Ordering::SeqCst)
    {
        DispatchQueue::main().exec_async(move || {
            process_window_wake(window_id);
        });
    }
}

/// Clears any in-flight IME preedit state on `window_id` and notifies AppKit's
/// `NSTextInputContext` to discard marked text. MUST be called outside `with_app_state`.
fn discard_ime_marked_text(window_id: u64, view: &DoratView) {
    let (had_preedit, rt) = with_app_state(|state| {
        let Some(entry) = state.windows.get_mut(&window_id) else {
            return (false, None);
        };
        let had = !entry.preedit.is_empty();
        entry.preedit.clear();
        entry.marked_selected = NSRange::new(0, 0);
        (had, Some(Arc::clone(&entry.runtime)))
    })
    .unwrap_or((false, None));
    let cleared_modal = rt.is_some_and(|r| r.clear_text_preedit());
    if had_preedit
        && let Some(ctx) = view.inputContext()
    {
        ctx.discardMarkedText();
    }
    if had_preedit || cleared_modal {
        schedule_async_window_render(window_id);
    }
}

/// Enforces the desktop `80×25` unscaled minimum content size for the active font metrics
/// (plus topbar, terminal padding, and optional exit banner), enlarging the window smoothly
/// if its current content area is smaller (e.g., after Cmd+ font size increase).
///
/// MUST be invoked outside `with_app_state` because `NSWindow::setContentSize` can
/// synchronously trigger `windowDidResize:`.
fn apply_min_window_size(
    window: &NSWindow,
    cell_w: f32,
    cell_h: f32,
    ui_font_size: f32,
    has_exit_banner: bool,
) {
    let (min_w, min_h) = min_desktop_window_size(
        TopBarMetrics::for_ui_font_size(ui_font_size, true),
        cell_w,
        cell_h,
        has_exit_banner,
    );
    let min_w = f64::from(min_w.ceil());
    let min_h = f64::from(min_h.ceil());
    window.setContentMinSize(NSSize::new(min_w, min_h));

    let cur_size = window
        .contentView()
        .map(|v| v.bounds().size)
        .unwrap_or_else(|| window.contentRectForFrameRect(window.frame()).size);
    if cur_size.width + 0.01 < min_w || cur_size.height + 0.01 < min_h {
        window.setContentSize(NSSize::new(
            cur_size.width.max(min_w),
            cur_size.height.max(min_h),
        ));
    }
}

fn compute_terminal_viewport_pt(
    win_w: f32,
    win_h: f32,
    ui_font_size: f32,
    has_exit_banner: bool,
) -> (f32, f32) {
    let topbar = TopBarMetrics::for_ui_font_size(ui_font_size, true);
    let topbar_h = topbar.height_pt;
    let banner_h = if has_exit_banner {
        topbar.exit_banner_h_pt
    } else {
        0.0
    };
    let vp_w = (win_w - 2.0 * TERMINAL_SIDE_PADDING_PT).max(1.0);
    let vp_h = (win_h
        - topbar_h
        - banner_h
        - TERMINAL_TOP_PADDING_PT
        - TERMINAL_BOTTOM_PADDING_PT)
        .max(1.0);
    (vp_w, vp_h)
}

fn entry_has_exit_banner(entry: &WindowEntry) -> bool {
    entry.runtime.active_tab_has_exit_banner()
}

fn compute_window_visible(window: &NSWindow) -> bool {
    !window.isMiniaturized()
        && window
            .occlusionState()
            .contains(NSWindowOcclusionState::Visible)
}

fn handle_visibility_event(wid: u64, force_repaint: bool) {
    let (should_wake, became_visible) = with_app_state(|state| {
        let Some(entry) = state.windows.get_mut(&wid) else {
            return (false, false);
        };
        let visible = compute_window_visible(&entry.window);
        let became_visible = visible && !entry.is_visible;
        entry.is_visible = visible;
        if force_repaint || became_visible {
            entry.needs_surface_repaint = true;
            entry.bypass_next_frame_pace = true;
        }
        let wake = visible
            && (became_visible || force_repaint)
            && !entry.wake_pending.swap(true, Ordering::SeqCst);
        (wake, became_visible)
    })
    .unwrap_or((false, false));

    if became_visible {
        handle_power_event(true);
    }
    if should_wake {
        DispatchQueue::main().exec_async(move || {
            process_window_wake(wid);
        });
    }
}

fn sync_backing_scale_and_min_size(wid: u64) {
    let resize_info = with_app_state(|state| {
        let entry = state.windows.get_mut(&wid)?;
        let new_scale = (entry.window.backingScaleFactor() as f32).max(1.0);
        let old_scale = entry.renderer.font_metrics().scale_factor;
        if (new_scale - old_scale).abs() <= 0.01 {
            return None;
        }
        let family = entry.effective_font_family().to_string();
        if let Err(e) = entry
            .renderer
            .rebuild_font(&family, entry.config.font_size, new_scale)
        {
            tracing::warn!(error = %e, "failed to rebuild font atlas on DPI change");
            return None;
        }
        let ui_family = entry.effective_ui_font_family().to_string();
        let ui_metrics_update = match entry.renderer.rebuild_ui_font(
            &ui_family,
            entry.config.ui_font_size,
            new_scale,
        ) {
            Ok(()) => {
                let ui_m = entry.renderer.ui_font_advance_metrics();
                Some((Arc::clone(&entry.runtime), ui_m))
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to rebuild UI font atlas on DPI change");
                None
            }
        };
        entry.layer.setContentsScale(f64::from(new_scale));
        entry.needs_surface_repaint = true;
        let is_previewing = entry.preview_font_family.is_some();
        if is_previewing {
            entry.preview_resized_dirty = true;
        } else {
            let metrics = entry.renderer.font_metrics();
            entry.committed_cell_pt = (metrics.cell_w_pt(), metrics.cell_h_pt());
        }
        let (min_cell_w_pt, min_cell_h_pt) = entry.committed_cell_pt_for_min_size();
        Some((
            entry.window.clone(),
            min_cell_w_pt,
            min_cell_h_pt,
            entry.config.ui_font_size,
            entry_has_exit_banner(entry),
            is_previewing,
            ui_metrics_update,
        ))
    })
    .flatten();

    if let Some((
        window,
        cell_w_pt,
        cell_h_pt,
        ui_font_size,
        has_exit_banner,
        is_previewing,
        ui_metrics_update,
    )) = resize_info
    {
        if let Some((rt, ui_m)) = ui_metrics_update {
            rt.set_ui_font_metrics_table(ui_m);
        }
        apply_min_window_size(&window, cell_w_pt, cell_h_pt, ui_font_size, has_exit_banner);
        if !is_previewing {
            with_app_state(|state| {
                if let Some(entry) = state.windows.get(&wid) {
                    let (vp, cell) = entry_viewport_and_cell(entry);
                    entry.runtime.on_window_resize(vp, cell);
                }
            });
        }
    }
}

fn apply_window_opacity(window: &NSWindow, opacity: f32) {
    if opacity < 0.999 {
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
    } else {
        window.setOpaque(true);
    }
}

fn detect_dark_appearance(view: &NSView) -> bool {
    let appearance = view.effectiveAppearance();
    let name = appearance.name().to_string();
    name.contains("Dark")
}

fn process_window_wake(window_id: u64) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };

    // Dekker-safe SeqCst: clear `wake_pending` strictly BEFORE reading actions and `dirty_gen`.
    let actions = with_app_state(|state| {
        let entry = state.windows.get_mut(&window_id)?;
        entry.wake_pending.store(false, Ordering::SeqCst);
        Some(entry.runtime.poll_actions())
    })
    .flatten();

    let Some(actions) = actions else {
        return;
    };

    enum NotifyOp {
        Deliver {
            tab_id: TabId,
            title: String,
            subtitle: Option<String>,
            body: String,
            slot_id: Option<String>,
        },
        Withdraw(Vec<String>),
    }

    let mut open_windows = 0usize;
    let mut close_this = false;
    let mut minimize_this = false;
    let mut terminate_app = false;
    let mut open_config_paths: Vec<PathBuf> = Vec::new();
    let mut open_external_urls: Vec<String> = Vec::new();
    let mut open_local_paths: Vec<PathBuf> = Vec::new();
    let mut copy_texts: Vec<String> = Vec::new();
    let mut notify_ops: Vec<NotifyOp> = Vec::new();
    let mut request_font_list = false;
    let mut request_all_font_list = false;
    let mut font_preview_update: Option<Option<String>> = None;
    let mut ui_font_preview_update: Option<Option<String>> = None;
    let mut cursor_hand_update: Option<bool> = None;
    let mut ring_bell = false;
    let mut new_config: Option<Config> = None;
    let mut switch_to_local = false;
    let mut switch_to_remote: Option<(NormalizedRemoteUrl, String)> = None;
    let mut park_remote = false;
    let mut rebuild_menus = false;

    for action in actions {
        match action {
            // Abolished as a redraw gate: rendering is driven unconditionally by
            // `needs_surface_repaint || runtime.has_pending_render(...)`.
            ClientAction::Redraw => {}
            ClientAction::OpenNewWindow => open_windows += 1,
            ClientAction::CopyClipboard(text) => copy_texts.push(text),
            ClientAction::Notify {
                tab_id,
                title,
                subtitle,
                body,
                slot_id,
            } => {
                notify_ops.push(NotifyOp::Deliver {
                    tab_id,
                    title,
                    subtitle,
                    body,
                    slot_id,
                });
            }
            ClientAction::WithdrawNotifications(slot_ids) => {
                if !slot_ids.is_empty() {
                    notify_ops.push(NotifyOp::Withdraw(slot_ids));
                }
            }
            ClientAction::Bell => ring_bell = true,
            ClientAction::OpenConfigFile(path) => open_config_paths.push(path),
            ClientAction::OpenExternalUrl(url) => open_external_urls.push(url),
            ClientAction::OpenLocalPath(path) => open_local_paths.push(path),
            ClientAction::RequestFontList => request_font_list = true,
            ClientAction::RequestAllFontList => request_all_font_list = true,
            ClientAction::SetFontPreview(opt) => font_preview_update = Some(opt),
            ClientAction::SetUiFontPreview(opt) => ui_font_preview_update = Some(opt),
            ClientAction::SetCursorHand(hand) => cursor_hand_update = Some(hand),
            ClientAction::MinimizeWindow => minimize_this = true,
            ClientAction::CloseWindow => close_this = true,
            ClientAction::QuitGuiOnly | ClientAction::QuitAllDone => terminate_app = true,
            ClientAction::ConfigChanged(cfg) => {
                new_config = Some(cfg);
            }
            ClientAction::SwitchToLocalMode => switch_to_local = true,
            ClientAction::SwitchToRemoteMode { url, password } => {
                switch_to_remote = Some((url, password));
            }
            ClientAction::ParkRemoteTransport => park_remote = true,
            ClientAction::RebuildNativeMenus => rebuild_menus = true,
        }
    }

    for text in copy_texts {
        write_clipboard(&text);
    }
    if !notify_ops.is_empty() {
        with_app_state(|state| {
            if let Some(center) = state.notification_center.as_ref() {
                for op in notify_ops {
                    match op {
                        NotifyOp::Deliver {
                            tab_id,
                            title,
                            subtitle,
                            body,
                            slot_id,
                        } => {
                            center.deliver(
                                mtm,
                                &tab_id,
                                &title,
                                subtitle.as_deref(),
                                &body,
                                slot_id.as_deref(),
                            );
                        }
                        NotifyOp::Withdraw(slot_ids) => {
                            center.withdraw(&slot_ids);
                        }
                    }
                }
            }
        });
    }
    if ring_bell {
        NSBeep();
    }
    for path in open_config_paths {
        match Command::new("/usr/bin/open")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "failed to open config file");
            }
        }
    }
    for url in open_external_urls {
        if let Err(e) = open_external_url(&url) {
            tracing::warn!(error = %e, url = %url, "failed to open external URL");
        }
    }
    for path in open_local_paths {
        if let Err(err) = open_local_path(&path) {
            tracing::warn!(path = %path.display(), error = %err, "failed to open local path");
        }
    }
    if request_font_list {
        fulfill_font_list_request(window_id);
    }
    if request_all_font_list {
        fulfill_all_font_list_request(window_id);
    }
    if let Some(hand) = cursor_hand_update {
        let cursor_target = with_app_state(|state| {
            let entry = state.windows.get_mut(&window_id)?;
            let changed = entry.hand_cursor_active != hand;
            entry.hand_cursor_active = hand;
            Some((entry.window.clone(), entry.view.clone(), changed))
        })
        .flatten();
        if let Some((win, view, changed)) = cursor_target {
            if changed {
                win.invalidateCursorRectsForView(&view);
            }
            apply_window_cursor(hand);
        }
    }
    if let Some(cfg) = new_config {
        let clear_preview = matches!(font_preview_update, Some(None));
        if clear_preview {
            font_preview_update = None;
        }
        let clear_ui_preview = matches!(ui_font_preview_update, Some(None));
        if clear_ui_preview {
            ui_font_preview_update = None;
        }
        apply_config_change(window_id, cfg, clear_preview, clear_ui_preview, mtm);
    }
    if let Some(preview_opt) = font_preview_update {
        apply_font_preview_local(window_id, preview_opt);
    }
    if let Some(ui_preview_opt) = ui_font_preview_update {
        apply_ui_font_preview_local(window_id, ui_preview_opt);
    }
    if park_remote
        && let Some(rt) =
            with_app_state(|s| s.windows.get(&window_id).map(|e| Arc::clone(&e.runtime))).flatten()
    {
        rt.park_remote();
    }
    if let Some((url, password)) = switch_to_remote {
        apply_switch_to_remote(window_id, url, password, mtm);
    }
    if switch_to_local {
        apply_switch_to_local(window_id);
    }
    if rebuild_menus {
        rebuild_menus_for_window(window_id, mtm);
    }
    for _ in 0..open_windows {
        if let Err(e) = open_new_window(mtm) {
            tracing::error!(error = %e, "failed to open new window");
        }
    }
    if terminate_app {
        save_all_window_geometries();
        terminate_application(mtm);
        return;
    }
    if close_this {
        save_window_geometry_now(window_id);
        let win = with_app_state(|s| s.windows.get(&window_id).map(|e| e.window.clone())).flatten();
        if let Some(w) = win {
            w.performClose(None);
        }
        return;
    }
    if minimize_this {
        sync_application_icon_for_active_window(mtm);
        let win = with_app_state(|s| s.windows.get(&window_id).map(|e| e.window.clone())).flatten();
        if let Some(w) = win {
            w.miniaturize(None);
        }
        return;
    }

    sync_application_icon_for_active_window(mtm);
    render_window(window_id, false);
}

fn fulfill_font_list_request(window_id: u64) {
    let info = with_app_state(|state| {
        let rt = state.windows.get(&window_id).map(|e| Arc::clone(&e.runtime))?;
        Some((rt, state.cached_monospace_fonts.clone()))
    })
    .flatten();
    let Some((rt, cached)) = info else {
        return;
    };
    if let Some(fonts) = cached {
        rt.set_available_fonts(fonts);
        return;
    }
    std::thread::spawn(move || {
        let fonts = crate::macos::font::enumerate_monospace_fonts();
        rt.set_available_fonts(fonts.clone());
        DispatchQueue::main().exec_async(move || {
            with_app_state(|state| {
                state.cached_monospace_fonts = Some(fonts);
            });
        });
    });
}

fn fulfill_all_font_list_request(window_id: u64) {
    let info = with_app_state(|state| {
        let rt = state.windows.get(&window_id).map(|e| Arc::clone(&e.runtime))?;
        Some((rt, state.cached_all_fonts.clone()))
    })
    .flatten();
    let Some((rt, cached)) = info else {
        return;
    };
    if let Some(fonts) = cached {
        rt.set_available_all_fonts(fonts);
        return;
    }
    std::thread::spawn(move || {
        let fonts = crate::macos::font::enumerate_all_fonts();
        rt.set_available_all_fonts(fonts.clone());
        DispatchQueue::main().exec_async(move || {
            with_app_state(|state| {
                state.cached_all_fonts = Some(fonts);
            });
        });
    });
}

/// Applies live click-preview font changes locally in `MetalRenderer` WITHOUT calling
/// `apply_min_window_size` or sending `ResizeTab` to the server. When preview ends
/// (`preview_opt == None` without a coalesced `ConfigChanged`), restores the committed font
/// metrics and re-syncs `on_window_resize` once if the window was resized while previewing.
fn apply_font_preview_local(window_id: u64, preview_opt: Option<String>) {
    let restore_resize_info = with_app_state(|state| {
        let entry = state.windows.get_mut(&window_id)?;
        match preview_opt {
            Some(font_name) => {
                if entry.preview_font_family.is_none() {
                    let m = entry.renderer.font_metrics();
                    entry.committed_cell_pt = (m.cell_w_pt(), m.cell_h_pt());
                    entry.preview_resized_dirty = false;
                }
                if entry.preview_font_family.as_deref() == Some(font_name.as_str()) {
                    return None;
                }
                entry.preview_font_family = Some(font_name);
                let target_family = entry.effective_font_family().to_string();
                let scale = (entry.window.backingScaleFactor() as f32).max(1.0);
                if let Err(e) =
                    entry
                        .renderer
                        .rebuild_font(&target_family, entry.config.font_size, scale)
                {
                    tracing::warn!(
                        error = %e,
                        font = %target_family,
                        "failed to rebuild CoreText font atlas for live preview"
                    );
                    return None;
                }
                entry.needs_surface_repaint = true;
                None
            }
            None => {
                let was_previewing = entry.preview_font_family.take().is_some();
                let resized_during_preview = std::mem::take(&mut entry.preview_resized_dirty);
                if !was_previewing {
                    return None;
                }
                let target_family = entry.effective_font_family().to_string();
                let scale = (entry.window.backingScaleFactor() as f32).max(1.0);
                if let Err(e) =
                    entry
                        .renderer
                        .rebuild_font(&target_family, entry.config.font_size, scale)
                {
                    tracing::warn!(
                        error = %e,
                        font = %target_family,
                        "failed to restore CoreText font atlas after live preview"
                    );
                    return None;
                }
                let metrics = entry.renderer.font_metrics();
                entry.committed_cell_pt = (metrics.cell_w_pt(), metrics.cell_h_pt());
                entry.needs_surface_repaint = true;
                if resized_during_preview {
                    Some((
                        entry.window.clone(),
                        metrics.cell_w_pt(),
                        metrics.cell_h_pt(),
                        entry.config.ui_font_size,
                        entry_has_exit_banner(entry),
                    ))
                } else {
                    None
                }
            }
        }
    })
    .flatten();

    if let Some((window, cell_w_pt, cell_h_pt, ui_font_size, has_exit_banner)) =
        restore_resize_info
    {
        apply_min_window_size(&window, cell_w_pt, cell_h_pt, ui_font_size, has_exit_banner);
        with_app_state(|state| {
            if let Some(entry) = state.windows.get(&window_id) {
                let (vp, cell) = entry_viewport_and_cell(entry);
                entry.runtime.on_window_resize(vp, cell);
            }
        });
    }
}

/// Applies live click-preview UI font changes locally in `MetalRenderer` and updates
/// `ClientRuntime::set_ui_font_metrics` WITHOUT calling `apply_min_window_size` or sending
/// `ResizeTab` to the server.
fn apply_ui_font_preview_local(window_id: u64, preview_opt: Option<String>) {
    let ui_metrics_update = with_app_state(|state| {
        let entry = state.windows.get_mut(&window_id)?;
        match preview_opt {
            Some(font_name) => {
                if entry.preview_ui_font_family.as_deref() == Some(font_name.as_str()) {
                    return None;
                }
                entry.preview_ui_font_family = Some(font_name);
            }
            None => {
                entry.preview_ui_font_family.take()?;
            }
        }
        let target_ui_family = entry.effective_ui_font_family().to_string();
        let scale = (entry.window.backingScaleFactor() as f32).max(1.0);
        if let Err(e) = entry.renderer.rebuild_ui_font(
            &target_ui_family,
            entry.config.ui_font_size,
            scale,
        ) {
            tracing::warn!(
                error = %e,
                font = %target_ui_family,
                "failed to rebuild CoreText UI font atlas for live preview"
            );
            return None;
        }
        entry.needs_surface_repaint = true;
        let ui_m = entry.renderer.ui_font_advance_metrics();
        Some((Arc::clone(&entry.runtime), ui_m))
    })
    .flatten();

    if let Some((rt, ui_m)) = ui_metrics_update {
        rt.set_ui_font_metrics_table(ui_m);
    }
}

fn apply_config_change(
    window_id: u64,
    cfg: Config,
    clear_font_preview: bool,
    clear_ui_font_preview: bool,
    mtm: MainThreadMarker,
) {
    let outcome = with_app_state(|state| {
        let menu_handler = state.menu_handler.clone();
        let entry = state.windows.get_mut(&window_id)?;
        let allow_stop_server = !entry.runtime.is_remote();

        let family_changed = entry.config.font_family != cfg.font_family;
        let size_changed = (entry.config.font_size - cfg.font_size).abs() > 0.01;
        let clearing_preview = clear_font_preview || family_changed;
        let was_previewing = clearing_preview && entry.preview_font_family.is_some();
        let had_preview_resize =
            clearing_preview && std::mem::take(&mut entry.preview_resized_dirty);
        if clearing_preview {
            entry.preview_font_family = None;
        }
        let font_changed = was_previewing || family_changed || size_changed;

        let ui_family_changed = entry.config.ui_font_family != cfg.ui_font_family;
        let ui_size_changed = (entry.config.ui_font_size - cfg.ui_font_size).abs() > 0.01;
        let clearing_ui_preview = clear_ui_font_preview || ui_family_changed;
        let was_ui_previewing = clearing_ui_preview && entry.preview_ui_font_family.is_some();
        if clearing_ui_preview {
            entry.preview_ui_font_family = None;
        }
        let ui_font_changed = was_ui_previewing || ui_family_changed || ui_size_changed;

        let keybindings_changed = entry.config.keybindings != cfg.keybindings;
        let language_changed = entry.config.language != cfg.language;

        apply_window_opacity(&entry.window, cfg.opacity);
        entry.layer.setOpaque(cfg.opacity >= 0.999);
        entry.config = cfg.clone();
        entry.needs_surface_repaint = true;

        let scale = (entry.window.backingScaleFactor() as f32).max(1.0);

        let ui_metrics_update = if ui_font_changed {
            let target_ui_family = entry.effective_ui_font_family().to_string();
            match entry
                .renderer
                .rebuild_ui_font(&target_ui_family, cfg.ui_font_size, scale)
            {
                Ok(()) => {
                    let ui_m = entry.renderer.ui_font_advance_metrics();
                    Some((Arc::clone(&entry.runtime), ui_m))
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to rebuild CoreText UI font atlas");
                    None
                }
            }
        } else {
            None
        };

        let mut font_resize_info = if font_changed {
            let target_family = entry.effective_font_family().to_string();
            match entry
                .renderer
                .rebuild_font(&target_family, cfg.font_size, scale)
            {
                Ok(()) => {
                    if entry.preview_font_family.is_none() {
                        let metrics = entry.renderer.font_metrics();
                        entry.committed_cell_pt = (metrics.cell_w_pt(), metrics.cell_h_pt());
                        Some((
                            entry.window.clone(),
                            metrics.cell_w_pt(),
                            metrics.cell_h_pt(),
                            cfg.ui_font_size,
                            entry_has_exit_banner(entry),
                            true,
                        ))
                    } else {
                        entry.preview_resized_dirty = true;
                        None
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to rebuild CoreText font atlas");
                    None
                }
            }
        } else if had_preview_resize && entry.preview_font_family.is_none() {
            let metrics = entry.renderer.font_metrics();
            entry.committed_cell_pt = (metrics.cell_w_pt(), metrics.cell_h_pt());
            Some((
                entry.window.clone(),
                metrics.cell_w_pt(),
                metrics.cell_h_pt(),
                cfg.ui_font_size,
                entry_has_exit_banner(entry),
                true,
            ))
        } else {
            None
        };

        if ui_size_changed && font_resize_info.is_none() {
            let (min_cw, min_ch) = entry.committed_cell_pt_for_min_size();
            let notify_resize = entry.preview_font_family.is_none();
            if !notify_resize {
                entry.preview_resized_dirty = true;
            }
            font_resize_info = Some((
                entry.window.clone(),
                min_cw,
                min_ch,
                cfg.ui_font_size,
                entry_has_exit_banner(entry),
                notify_resize,
            ));
        }

        let should_rebuild_menu = keybindings_changed || language_changed;
        let _ = (menu_handler, allow_stop_server);
        let power_mode = cfg.power_saving_mode;

        if state.power_policy.mode() != power_mode {
            let now = Instant::now();
            let upd = state.power_policy.set_mode(power_mode);
            apply_power_policy_update_locked(state, upd, now);
        }

        Some((ui_metrics_update, font_resize_info, should_rebuild_menu))
    })
    .flatten();

    let Some((ui_metrics_update, font_resize_info, should_rebuild_menu)) = outcome else {
        return;
    };

    if let Some((rt, ui_m)) = ui_metrics_update {
        rt.set_ui_font_metrics_table(ui_m);
    }

    if should_rebuild_menu {
        rebuild_menus_for_window(window_id, mtm);
    }

    if let Some((window, cell_w_pt, cell_h_pt, ui_font_size, has_exit_banner, notify_resize)) =
        font_resize_info
    {
        apply_min_window_size(&window, cell_w_pt, cell_h_pt, ui_font_size, has_exit_banner);
        if notify_resize {
            with_app_state(|state| {
                if let Some(entry) = state.windows.get(&window_id) {
                    let (vp, cell) = entry_viewport_and_cell(entry);
                    entry.runtime.on_window_resize(vp, cell);
                }
            });
        }
    }
}

fn render_window(window_id: u64, force: bool) {
    let min_size_update = with_app_state(|state| {
        let entry = state.windows.get_mut(&window_id)?;
        if entry.renderer.take_gpu_error_repaint() || force {
            entry.needs_surface_repaint = true;
        }
        if !entry.is_visible {
            let now = Instant::now();
            if entry.runtime.next_modal_timer_delay_ms_at(now).is_some() {
                entry.runtime.tick_modal_timers_at(now);
                reconcile_status_anim_wake(entry, now);
            }
            return None;
        }

        let bounds = entry.view.bounds();
        let win_w = (bounds.size.width as f32).max(1.0);
        let win_h = (bounds.size.height as f32).max(1.0);
        let metrics = entry.renderer.font_metrics();
        let dpi_scale = metrics.scale_factor;
        let cell_w_pt = metrics.cell_w_pt();
        let cell_h_pt = metrics.cell_h_pt();
        let preedit = if entry.preedit.is_empty() {
            None
        } else {
            Some(entry.preedit.as_str())
        };

        let now = Instant::now();
        let key = entry.runtime.make_render_key_at(
            PlatformChrome::MacOs,
            win_w,
            win_h,
            dpi_scale,
            cell_w_pt,
            cell_h_pt,
            preedit,
            now,
        );

        let pending = entry.needs_surface_repaint
            || entry.runtime.has_pending_render(
                entry.submitted_gen,
                entry.submitted_key.as_ref(),
                &key,
            );
        if !pending {
            reconcile_status_anim_wake(entry, now);
            return None;
        }

        let min_interval_ms = entry.runtime.power_tier().targets().min_frame_interval_ms;
        if min_interval_ms > 0
            && !force
            && !entry.bypass_next_frame_pace
            && let Some(last_at) = entry.last_present_at
        {
            let min_interval = Duration::from_millis(min_interval_ms);
            let elapsed = now.saturating_duration_since(last_at);
            if elapsed < min_interval {
                schedule_frame_pace_wake(entry, now, min_interval - elapsed);
                reconcile_status_anim_wake(entry, now);
                return None;
            }
        }

        let force_prepare = entry.needs_surface_repaint;
        let prepared = match entry.runtime.prepare_scene_at(
            PlatformChrome::MacOs,
            win_w,
            win_h,
            dpi_scale,
            cell_w_pt,
            cell_h_pt,
            preedit,
            entry.submitted_gen,
            entry.submitted_key.as_ref(),
            force_prepare,
            now,
        ) {
            Some(p) => p,
            None => {
                if let Some(deadline) = entry.runtime.sync_hold_deadline_at(now) {
                    schedule_sync_hold_wake(entry, deadline);
                    reconcile_status_anim_wake(entry, now);
                    return None;
                }
                // Handle the microsecond boundary where a DEC 2026 hold expired right between
                // `prepare_scene_at` and `sync_hold_deadline_at`.
                let retry_now = Instant::now();
                match entry.runtime.prepare_scene_at(
                    PlatformChrome::MacOs,
                    win_w,
                    win_h,
                    dpi_scale,
                    cell_w_pt,
                    cell_h_pt,
                    preedit,
                    entry.submitted_gen,
                    entry.submitted_key.as_ref(),
                    force_prepare,
                    retry_now,
                ) {
                    Some(p) => p,
                    None => {
                        reconcile_status_anim_wake(entry, retry_now);
                        return None;
                    }
                }
            }
        };

        let scene = prepared.scene;
        let has_exit_banner = scene.chrome.exit_banner.is_some();
        let banner_min_update = if has_exit_banner != entry.last_has_exit_banner {
            entry.last_has_exit_banner = has_exit_banner;
            let (min_cw, min_ch) = entry.committed_cell_pt_for_min_size();
            Some((
                entry.window.clone(),
                min_cw,
                min_ch,
                entry.config.ui_font_size,
                has_exit_banner,
            ))
        } else {
            None
        };

        // Read explicit logical-pt IME candidate rect directly from SceneFrame
        // (covers topbar InlineTabRename, modal fields, and terminal cursor).
        entry.last_ime_cursor_rect = scene.ime_cursor_rect;
        entry.last_chrome = Some(scene.chrome.clone());
        entry.last_snapped_grid = Some(scene.terminal_snapped_grid);

        let opaque = entry.config.opacity >= 0.999;
        let deferred_wake = make_window_waker(entry.id, Arc::clone(&entry.wake_pending));
        match entry
            .renderer
            .render_to_layer(&scene, &entry.layer, opaque, Some(deferred_wake))
        {
            Ok(true) => {
                entry.submitted_gen = prepared.dirty_gen;
                entry.submitted_key = Some(prepared.key);
                entry.needs_surface_repaint = false;
                entry.last_present_at = Some(now);
                entry.bypass_next_frame_pace = false;
                entry.frame_pace_deadline = None;
            }
            Ok(false) => {
                // All IOSurface slots are currently in-flight or held by WindowServer.
                // Do NOT advance submitted_gen; keep needs_surface_repaint = true and
                // schedule an 8ms one-shot retry only while the window is visible.
                entry.needs_surface_repaint = true;
                if entry.is_visible {
                    schedule_deferred_retry(
                        entry.id,
                        Arc::clone(&entry.deferred_retry_scheduled),
                        Arc::clone(&entry.wake_pending),
                    );
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "Metal render_to_layer failed");
                entry.needs_surface_repaint = true;
                if entry.is_visible {
                    schedule_deferred_retry(
                        entry.id,
                        Arc::clone(&entry.deferred_retry_scheduled),
                        Arc::clone(&entry.wake_pending),
                    );
                }
            }
        }
        reconcile_status_anim_wake(entry, Instant::now());
        banner_min_update
    })
    .flatten();

    if let Some((window, cell_w_pt, cell_h_pt, ui_font_size, has_exit_banner)) = min_size_update {
        apply_min_window_size(&window, cell_w_pt, cell_h_pt, ui_font_size, has_exit_banner);
        with_app_state(|state| {
            if let Some(entry) = state.windows.get(&window_id)
                && entry.preview_font_family.is_none()
            {
                let (vp, cell) = entry_viewport_and_cell_for_banner(entry, has_exit_banner);
                entry.runtime.on_window_resize(vp, cell);
            }
        });
    }
    if let Some(mtm) = MainThreadMarker::new() {
        sync_application_icon_for_active_window(mtm);
    }
}

fn terminate_application(mtm: MainThreadMarker) {
    with_app_state(|state| {
        state.app_quitting_confirmed = true;
    });
    let app = NSApplication::sharedApplication(mtm);
    app.terminate(None);
}

fn write_clipboard(text: &str) {
    let pb = NSPasteboard::generalPasteboard();
    pb.clearContents();
    let ns = NSString::from_str(text);
    unsafe {
        let _ = pb.setString_forType(&ns, NSPasteboardTypeString);
    }
}

fn read_clipboard() -> Option<String> {
    let pb = NSPasteboard::generalPasteboard();
    let ns = unsafe { pb.stringForType(NSPasteboardTypeString) }?;
    Some(ns.to_string())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PasteboardReadMode {
    Drop,
    Paste,
}

enum MacPasteboardPayload {
    Files(Vec<PathBuf>),
    ImagePng(Vec<u8>),
    PlainText(String),
}

fn resolve_file_url_string(url_str: &NSString) -> Option<PathBuf> {
    let url = NSURL::URLWithString(url_str)?;
    let resolved = url.filePathURL().unwrap_or(url);
    let path_ns = resolved.path()?;
    let path_str = path_ns.to_string();
    if path_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(path_str))
    }
}

fn extract_file_urls_from_pasteboard(pb: &NSPasteboard) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(items) = pb.pasteboardItems() {
        for item in items.iter() {
            if let Some(url_str) = unsafe { item.stringForType(NSPasteboardTypeFileURL) }
                && let Some(path) = resolve_file_url_string(&url_str)
            {
                paths.push(path);
            }
        }
    }
    if paths.is_empty()
        && let Some(url_str) = unsafe { pb.stringForType(NSPasteboardTypeFileURL) }
        && let Some(path) = resolve_file_url_string(&url_str)
    {
        paths.push(path);
    }
    paths
}

fn convert_tiff_to_png(tiff_data: &NSData) -> Option<Vec<u8>> {
    if tiff_data.is_empty() || tiff_data.len() > MAX_MACOS_PASTEBOARD_IMAGE_BYTES {
        return None;
    }
    let rep = NSBitmapImageRep::imageRepWithData(tiff_data)?;
    let props: Retained<NSDictionary<NSBitmapImageRepPropertyKey, AnyObject>> = NSDictionary::new();
    let png_data =
        unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props) }?;
    let bytes = png_data.to_vec();
    if bytes.is_empty() { None } else { Some(bytes) }
}

fn extract_image_png_from_pasteboard(pb: &NSPasteboard) -> Option<Vec<u8>> {
    if let Some(png_data) = unsafe { pb.dataForType(NSPasteboardTypePNG) }
        && !png_data.is_empty()
        && png_data.len() <= MAX_MACOS_PASTEBOARD_IMAGE_BYTES
    {
        return Some(png_data.to_vec());
    }
    if let Some(tiff_data) = unsafe { pb.dataForType(NSPasteboardTypeTIFF) } {
        return convert_tiff_to_png(&tiff_data);
    }
    None
}

fn extract_macos_pasteboard_payload(
    pb: &NSPasteboard,
    mode: PasteboardReadMode,
) -> Option<MacPasteboardPayload> {
    // Finder Cmd+C and file drags write `NSPasteboardTypeFileURL` alongside a bare filename
    // `NSPasteboardTypeString`; resolve FileURLs first so Finder file copy/drop stays intact.
    let files = extract_file_urls_from_pasteboard(pb);
    if !files.is_empty() {
        return Some(MacPasteboardPayload::Files(files));
    }

    match mode {
        PasteboardReadMode::Paste => {
            if let Some(ns_text) = unsafe { pb.stringForType(NSPasteboardTypeString) } {
                let text = ns_text.to_string();
                if !text.is_empty() {
                    return Some(MacPasteboardPayload::PlainText(text));
                }
            }
            if let Some(png) = extract_image_png_from_pasteboard(pb) {
                return Some(MacPasteboardPayload::ImagePng(png));
            }
            None
        }
        PasteboardReadMode::Drop => {
            if let Some(png) = extract_image_png_from_pasteboard(pb) {
                return Some(MacPasteboardPayload::ImagePng(png));
            }
            if let Some(ns_text) = unsafe { pb.stringForType(NSPasteboardTypeString) } {
                let text = ns_text.to_string();
                if !text.is_empty() {
                    return Some(MacPasteboardPayload::PlainText(text));
                }
            }
            None
        }
    }
}

fn handle_macos_paste(rt: &ClientRuntime) {
    if rt.is_recording_shortcut() {
        return;
    }
    if rt.is_capturing_text_input() {
        if let Some(text) = read_clipboard() {
            let _ = rt.handle_paste_text(&text);
        }
        return;
    }
    if rt.has_open_modal() {
        return;
    }
    let pb = NSPasteboard::generalPasteboard();
    let Some(payload) = extract_macos_pasteboard_payload(&pb, PasteboardReadMode::Paste) else {
        return;
    };
    match payload {
        MacPasteboardPayload::Files(paths) => {
            rt.handle_dropped_files(paths);
        }
        MacPasteboardPayload::ImagePng(bytes) => {
            rt.handle_pasted_image(bytes, "clipboard.png");
        }
        MacPasteboardPayload::PlainText(text) => {
            if !rt.handle_paste_text(&text) {
                rt.send_paste(&text);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// DoratAppDelegate (NSApplicationDelegate)
// ---------------------------------------------------------------------------

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DoratAppDelegate"]
    struct DoratAppDelegate;

    unsafe impl NSObjectProtocol for DoratAppDelegate {}

    unsafe impl NSApplicationDelegate for DoratAppDelegate {
        #[unsafe(method(applicationWillFinishLaunching:))]
        fn will_finish_launching(&self, _notification: &NSNotification) {
            register_app_defaults();
        }

        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _notification: &NSNotification) {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            if let Err(err) = open_new_window(mtm) {
                with_app_state(|state| {
                    state.launch_error = Some(err);
                });
                let app = NSApplication::sharedApplication(mtm);
                app.stop(None);
                // `-[NSApplication stop:]` only takes effect after the next event is dequeued.
                if let Some(wake_event) = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                    NSEventType::ApplicationDefined,
                    NSPoint::new(0.0, 0.0),
                    NSEventModifierFlags::empty(),
                    0.0,
                    0,
                    None,
                    0,
                    0,
                    0,
                ) {
                    app.postEvent_atStart(&wake_event, true);
                }
                return;
            }
            // Defer activation onto the running main queue (matches Ghostty AppDelegate)
            // so AppKit's finishLaunching & IMK Mach port setup finish cleanly first.
            DispatchQueue::main().exec_async(|| {
                if let Some(mtm) = MainThreadMarker::new() {
                    let app = NSApplication::sharedApplication(mtm);
                    #[allow(deprecated)]
                    app.activateIgnoringOtherApps(true);
                }
            });
        }

        #[unsafe(method(applicationDidBecomeActive:))]
        fn did_become_active(&self, _notification: &NSNotification) {
            handle_power_event(true);
        }

        #[unsafe(method(applicationSupportsSecureRestorableState:))]
        fn supports_secure_restorable_state(&self, _app: &NSApplication) -> bool {
            true
        }

        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _sender: &NSApplication) -> NSApplicationTerminateReply {
            let prompt_target = with_app_state(|state| {
                if state.app_quitting_confirmed || state.windows.is_empty() {
                    return None;
                }
                let target_id = state
                    .active_window_id
                    .filter(|id| state.windows.contains_key(id))
                    .or_else(|| state.windows.keys().next().copied())?;
                let entry = state.windows.get_mut(&target_id)?;
                if entry.runtime.is_remote() {
                    state.app_quitting_confirmed = true;
                    return None;
                }
                entry.is_visible = true;
                Some((entry.window.clone(), Arc::clone(&entry.runtime)))
            })
            .flatten();

            if let Some((window, rt)) = prompt_target {
                if window.isMiniaturized() {
                    window.deminiaturize(None);
                }
                window.makeKeyAndOrderFront(None);
                if let Some(mtm) = MainThreadMarker::new() {
                    let app = NSApplication::sharedApplication(mtm);
                    #[allow(deprecated)]
                    app.activateIgnoringOtherApps(true);
                }
                rt.request_quit_app();
                NSApplicationTerminateReply::TerminateCancel
            } else {
                NSApplicationTerminateReply::TerminateNow
            }
        }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn should_terminate_after_last_window_closed(&self, _sender: &NSApplication) -> bool {
            true
        }

        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_handle_reopen(&self, _sender: &NSApplication, has_visible: bool) -> bool {
            if !has_visible && let Some(mtm) = MainThreadMarker::new() {
                let _ = open_new_window(mtm);
            }
            true
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _notification: &NSNotification) {
            save_all_window_geometries();
            with_app_state(|state| {
                state._power_monitor.take();
                state.notification_center.take();
                state._single_instance.take();
                for (_, entry) in state.windows.drain() {
                    entry.runtime.close();
                }
            });
        }
    }
);

impl DoratAppDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

// ---------------------------------------------------------------------------
// DoratMenuHandler (App / Shell / Edit / View menu actions)
// ---------------------------------------------------------------------------

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DoratMenuHandler"]
    struct DoratMenuHandler;

    unsafe impl NSObjectProtocol for DoratMenuHandler {}

    impl DoratMenuHandler {
        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime()
                && !rt.is_recording_shortcut()
                && !rt.is_capturing_text_input()
            {
                rt.open_settings();
            }
        }

        /// Cmd+Q: for local sessions opens the 5-second countdown quit prompt (defaulting to
        /// keeping the background server running); for remote sessions quits immediately.
        #[unsafe(method(quitGuiOnly:))]
        fn quit_gui_only(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime() {
                if rt.is_recording_shortcut() {
                    return;
                }
                rt.request_quit_app();
                return;
            }
            if let Some(mtm) = MainThreadMarker::new() {
                save_all_window_geometries();
                terminate_application(mtm);
            }
        }

        /// Separate destructive menu item: opens self-drawn confirmation modal (zero system dialogs).
        #[unsafe(method(quitAndStopServer:))]
        fn quit_and_stop_server(&self, _sender: Option<&AnyObject>) {
            let Some(rt) = active_runtime() else {
                if let Some(mtm) = MainThreadMarker::new() {
                    terminate_application(mtm);
                }
                return;
            };
            if rt.is_remote() || rt.is_recording_shortcut() {
                return;
            }
            rt.open_quit_stop_server_confirm();
        }

        #[unsafe(method(newWindow:))]
        fn new_window(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime()
                && (rt.is_recording_shortcut() || rt.has_open_modal())
            {
                return;
            }
            if let Some(mtm) = MainThreadMarker::new()
                && let Err(e) = open_new_window(mtm)
            {
                tracing::error!(error = %e, "Cmd+N open_new_window failed");
            }
        }

        #[unsafe(method(newTab:))]
        fn new_tab(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime()
                && !rt.is_recording_shortcut()
                && !rt.has_open_modal()
            {
                rt.create_tab();
            }
        }

        #[unsafe(method(closeActiveTab:))]
        fn close_active_tab(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime()
                && !rt.is_recording_shortcut()
                && !rt.has_open_modal()
            {
                // Safe no-op on 0-tab empty workspace (never closes window).
                rt.close_active_tab();
            }
        }

        #[unsafe(method(reopenClosedTab:))]
        fn reopen_closed_tab(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime()
                && !rt.is_recording_shortcut()
                && !rt.has_open_modal()
            {
                rt.reopen_closed_tab();
            }
        }

        #[unsafe(method(selectWorkspaceByTag:))]
        fn select_workspace_by_tag(&self, sender: Option<&NSMenuItem>) {
            let Some(item) = sender else {
                return;
            };
            let idx = item.tag();
            if idx < 0 {
                return;
            }
            let target = with_app_state(|state| {
                let ws_id = state.menu_workspace_ids.get(idx as usize)?.clone();
                let id = state
                    .active_window_id
                    .or_else(|| state.windows.keys().next().copied())?;
                let entry = state.windows.get(&id)?;
                if entry.runtime.is_recording_shortcut() || entry.runtime.has_open_modal() {
                    return None;
                }
                let has_banner = entry.runtime.workspace_target_tab_has_exit_banner(&ws_id);
                let (vp, cell) = entry_viewport_and_cell_for_banner(entry, has_banner);
                Some((Arc::clone(&entry.runtime), ws_id, vp, cell))
            })
            .flatten();
            if let Some((rt, ws_id, vp, cell)) = target {
                rt.handle_hit_target(
                    HitTarget::PopoverItem(PopoverAction::SelectWorkspace(ws_id)),
                    vp,
                    cell,
                );
            }
        }

        #[unsafe(method(createWorkspace:))]
        fn create_workspace(&self, _sender: Option<&AnyObject>) {
            let target = with_app_state(|state| {
                let id = state
                    .active_window_id
                    .or_else(|| state.windows.keys().next().copied())?;
                let entry = state.windows.get(&id)?;
                if entry.runtime.is_recording_shortcut() || entry.runtime.has_open_modal() {
                    return None;
                }
                let (vp, cell) = entry_viewport_and_cell_for_banner(entry, false);
                Some((Arc::clone(&entry.runtime), vp, cell))
            })
            .flatten();
            if let Some((rt, vp, cell)) = target {
                rt.handle_hit_target(
                    HitTarget::PopoverItem(PopoverAction::CreateWorkspace),
                    vp,
                    cell,
                );
            }
        }

        #[unsafe(method(copySelection:))]
        fn copy_selection(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime()
                && let Some(text) = rt.handle_copy_request()
            {
                write_clipboard(&text);
            }
        }

        #[unsafe(method(pasteClipboard:))]
        fn paste_clipboard(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime() {
                handle_macos_paste(&rt);
            }
        }

        #[unsafe(method(increaseFontSize:))]
        fn increase_font_size(&self, _sender: Option<&AnyObject>) {
            trigger_active_popover_action(PopoverAction::FontSizeIncrease);
        }

        #[unsafe(method(decreaseFontSize:))]
        fn decrease_font_size(&self, _sender: Option<&AnyObject>) {
            trigger_active_popover_action(PopoverAction::FontSizeDecrease);
        }

        #[unsafe(method(resetFontSize:))]
        fn reset_font_size(&self, _sender: Option<&AnyObject>) {
            trigger_active_popover_action(PopoverAction::FontSizeReset);
        }

        #[unsafe(method(scrollPageUp:))]
        fn scroll_page_up(&self, _sender: Option<&AnyObject>) {
            scroll_active_terminal_page(-1);
        }

        #[unsafe(method(scrollPageDown:))]
        fn scroll_page_down(&self, _sender: Option<&AnyObject>) {
            scroll_active_terminal_page(1);
        }

        #[unsafe(method(resetTerminal:))]
        fn reset_terminal(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime()
                && !rt.is_recording_shortcut()
                && !rt.has_open_modal()
            {
                rt.reset_active_terminal();
            }
        }

        #[unsafe(method(minimizeWindow:))]
        fn minimize_window(&self, _sender: Option<&AnyObject>) {
            let win = with_app_state(|state| {
                let id = state
                    .active_window_id
                    .or_else(|| state.windows.keys().next().copied())?;
                let entry = state.windows.get(&id)?;
                if entry.runtime.is_recording_shortcut() || entry.runtime.has_open_modal() {
                    return None;
                }
                Some(entry.window.clone())
            })
            .flatten();
            if let Some(w) = win {
                w.miniaturize(None);
            }
        }
    }
);

impl DoratMenuHandler {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

fn active_runtime() -> Option<Arc<ClientRuntime>> {
    with_app_state(|state| {
        let id = state
            .active_window_id
            .or_else(|| state.windows.keys().next().copied())?;
        state.windows.get(&id).map(|e| Arc::clone(&e.runtime))
    })
    .flatten()
}

fn trigger_active_popover_action(action: PopoverAction) {
    with_app_state(|state| {
        let id = state
            .active_window_id
            .or_else(|| state.windows.keys().next().copied())?;
        let entry = state.windows.get(&id)?;
        if entry.runtime.is_recording_shortcut() || entry.runtime.is_capturing_text_input() {
            return Some(());
        }
        let (vp, cell) = entry_viewport_and_cell(entry);
        entry
            .runtime
            .handle_hit_target(HitTarget::PopoverItem(action), vp, cell);
        Some(())
    });
}

fn scroll_active_terminal_page(direction: isize) {
    with_app_state(|state| {
        let id = state
            .active_window_id
            .or_else(|| state.windows.keys().next().copied())?;
        let entry = state.windows.get(&id)?;
        if entry.runtime.is_recording_shortcut() || entry.runtime.has_open_modal() {
            return Some(());
        }
        let (vp, cell) = entry_viewport_and_cell(entry);
        let rows = ((vp.1 / cell.1.max(1.0)).floor() as isize)
            .saturating_sub(1)
            .max(1);
        entry.runtime.on_scroll(direction * rows);
        Some(())
    });
}

fn entry_viewport_and_cell_for_banner(
    entry: &WindowEntry,
    has_exit_banner: bool,
) -> ((f32, f32), (f32, f32)) {
    let bounds = entry.view.bounds();
    let vp = compute_terminal_viewport_pt(
        bounds.size.width as f32,
        bounds.size.height as f32,
        entry.config.ui_font_size,
        has_exit_banner,
    );
    let m = entry.renderer.font_metrics();
    (vp, (m.cell_w_pt(), m.cell_h_pt()))
}

fn entry_viewport_and_cell(entry: &WindowEntry) -> ((f32, f32), (f32, f32)) {
    entry_viewport_and_cell_for_banner(entry, entry_has_exit_banner(entry))
}

// ---------------------------------------------------------------------------
// DoratWindowDelegate (NSWindowDelegate)
// ---------------------------------------------------------------------------

struct WindowIdIvar {
    window_id: Cell<u64>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DoratWindowDelegate"]
    #[ivars = WindowIdIvar]
    struct DoratWindowDelegate;

    unsafe impl NSObjectProtocol for DoratWindowDelegate {}

    unsafe impl NSWindowDelegate for DoratWindowDelegate {
        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            with_app_state(|state| {
                state.active_window_id = Some(wid);
                if let Some(entry) = state.windows.get_mut(&wid) {
                    if compute_window_visible(&entry.window) {
                        entry.is_visible = true;
                    }
                    entry.bypass_next_frame_pace = true;
                    let (vp, _) = entry_viewport_and_cell(entry);
                    let cell = entry.committed_cell_pt_for_min_size();
                    entry.runtime.on_focus_change(true, vp, cell);
                }
            });
            if let Some(mtm) = MainThreadMarker::new() {
                sync_application_icon_for_active_window(mtm);
            }
            render_window(wid, false);
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            let resign_info = with_app_state(|state| {
                let entry = state.windows.get_mut(&wid)?;
                if entry.runtime.cancel_new_tab_press() {
                    reconcile_status_anim_wake(entry, Instant::now());
                }
                entry.runtime.set_hovered_target(None);
                entry.runtime.clear_url_hover();
                let was_hand = entry.hand_cursor_active;
                entry.hand_cursor_active = false;
                let (vp, _) = entry_viewport_and_cell(entry);
                let cell = entry.committed_cell_pt_for_min_size();
                entry.runtime.on_focus_change(false, vp, cell);
                Some((entry.window.clone(), entry.view.clone(), was_hand))
            })
            .flatten();
            if let Some((win, view, was_hand)) = resign_info {
                discard_ime_marked_text(wid, &view);
                if was_hand {
                    win.invalidateCursorRectsForView(&view);
                    apply_window_cursor(false);
                }
            }
            render_window(wid, false);
        }

        #[unsafe(method(windowDidMove:))]
        fn window_did_move(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            schedule_debounced_geometry_save(wid);
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            with_app_state(|state| {
                if let Some(entry) = state.windows.get_mut(&wid) {
                    entry.bypass_next_frame_pace = true;
                    if entry.preview_font_family.is_some() {
                        entry.preview_resized_dirty = true;
                    } else {
                        let (vp, cell) = entry_viewport_and_cell(entry);
                        entry.runtime.on_window_resize(vp, cell);
                    }
                }
            });
            schedule_debounced_geometry_save(wid);
            render_window(wid, true);
        }

        #[unsafe(method(windowDidChangeBackingProperties:))]
        fn window_did_change_backing_properties(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            sync_backing_scale_and_min_size(wid);
            render_window(wid, true);
        }

        #[unsafe(method(windowDidChangeOcclusionState:))]
        fn window_did_change_occlusion_state(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            handle_visibility_event(wid, false);
        }

        #[unsafe(method(windowDidMiniaturize:))]
        fn window_did_miniaturize(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            with_app_state(|state| {
                if let Some(entry) = state.windows.get_mut(&wid) {
                    entry.is_visible = false;
                }
            });
        }

        #[unsafe(method(windowDidDeminiaturize:))]
        fn window_did_deminiaturize(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            handle_visibility_event(wid, true);
        }

        #[unsafe(method(windowDidExpose:))]
        fn window_did_expose(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            handle_visibility_event(wid, true);
        }

        #[unsafe(method(windowDidChangeScreen:))]
        fn window_did_change_screen(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            sync_backing_scale_and_min_size(wid);
            handle_visibility_event(wid, true);
        }

        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> bool {
            let wid = self.ivars().window_id.get();
            let prompt_rt = with_app_state(|state| {
                if state.app_quitting_confirmed || state.windows.len() > 1 {
                    return None;
                }
                let entry = state.windows.get_mut(&wid)?;
                if entry.runtime.is_remote() {
                    return None;
                }
                entry.is_visible = true;
                Some(Arc::clone(&entry.runtime))
            })
            .flatten();
            if let Some(rt) = prompt_rt {
                rt.request_quit_app();
                false
            } else {
                true
            }
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            let wid = self.ivars().window_id.get();
            save_window_geometry_now(wid);
            // Detach IME / firstResponder BEFORE removing `wid` from `state.windows` so
            // AppKit/IMK callbacks never hit a torn-down view during window deallocation.
            let win_and_view = with_app_state(|state| {
                state
                    .windows
                    .get(&wid)
                    .map(|e| (e.window.clone(), e.view.clone()))
            })
            .flatten();
            if let Some((win, view)) = win_and_view {
                discard_ime_marked_text(wid, &view);
                win.makeFirstResponder(None);
            }
            let removed = with_app_state(|state| {
                if state.active_window_id == Some(wid) {
                    state.active_window_id = None;
                }
                let entry = state.windows.remove(&wid);
                if state.active_window_id.is_none() {
                    state.active_window_id = state.windows.keys().next().copied();
                }
                entry
            })
            .flatten();
            if let Some(entry) = removed {
                entry.runtime.close();
            }
            if let Some(mtm) = MainThreadMarker::new() {
                sync_application_icon_for_active_window(mtm);
            }
        }
    }
);

impl DoratWindowDelegate {
    fn new(mtm: MainThreadMarker, window_id: u64) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(WindowIdIvar {
            window_id: Cell::new(window_id),
        });
        unsafe { msg_send![super(this), init] }
    }
}

// ---------------------------------------------------------------------------
// DoratView (NSView + NSTextInputClient)
// ---------------------------------------------------------------------------

struct DoratViewIvars {
    window_id: Cell<u64>,
    tracking_rect_tag: Cell<NSTrackingRectTag>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "DoratView"]
    #[ivars = DoratViewIvars]
    struct DoratView;

    unsafe impl NSObjectProtocol for DoratView {}

    impl DoratView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder(&self) -> bool {
            let wid = self.ivars().window_id.get();
            discard_ime_marked_text(wid, self);
            true
        }

        #[unsafe(method(mouseDownCanMoveWindow))]
        fn mouse_down_can_move_window(&self) -> bool {
            false
        }

        #[unsafe(method(viewDidMoveToWindow))]
        fn view_did_move_to_window(&self) {
            unsafe {
                let _: () = msg_send![super(self), viewDidMoveToWindow];
            }
            self.refresh_tracking_rect();
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            unsafe {
                let _: () = msg_send![super(self), updateTrackingAreas];
            }
            self.refresh_tracking_rect();
        }

        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            self.discardCursorRects();
            let wid = self.ivars().window_id.get();
            let hand = with_app_state(|s| s.windows.get(&wid).is_some_and(|e| e.hand_cursor_active))
                .unwrap_or(false);
            let cursor = if hand {
                NSCursor::pointingHandCursor()
            } else {
                NSCursor::arrowCursor()
            };
            self.addCursorRect_cursor(self.bounds(), &cursor);
        }

        #[unsafe(method(cursorUpdate:))]
        fn cursor_update(&self, _event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let hand = with_app_state(|s| s.windows.get(&wid).is_some_and(|e| e.hand_cursor_active))
                .unwrap_or(false);
            apply_window_cursor(hand);
        }

        #[unsafe(method(viewDidChangeEffectiveAppearance))]
        fn view_did_change_effective_appearance(&self) {
            let wid = self.ivars().window_id.get();
            let dark = detect_dark_appearance(self);
            with_app_state(|state| {
                if let Some(entry) = state.windows.get(&wid) {
                    entry.runtime.set_appearance(dark);
                }
            });
            render_window(wid, false);
        }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let key_mods = nsevent_mods_to_key_mods(event.modifierFlags());
            with_app_state(|state| {
                if let Some(entry) = state.windows.get(&wid)
                    && entry.preedit.is_empty()
                {
                    entry.runtime.on_modifiers_changed(key_mods);
                }
            });
        }

        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            (|| -> bool {
            if event.r#type() != NSEventType::KeyDown || event.timestamp() == 0.0 {
                return false;
            }
            let Some(window) = self.window() else {
                return false;
            };
            if !window.isKeyWindow() {
                return false;
            }
            let is_first_responder = window
                .firstResponder()
                .is_some_and(|fr| std::ptr::eq(Retained::as_ptr(&fr).cast::<u8>(), (self as *const Self).cast::<u8>()));
            if !is_first_responder {
                return false;
            }
            let wid = self.ivars().window_id.get();
            let flags = event.modifierFlags();
            let key_mods = nsevent_mods_to_key_mods(flags);
            let Some(key_code) = macos_event_to_key_code(event) else {
                return false;
            };
            let rt = with_app_state(|s| {
                let e = s.windows.get_mut(&wid)?;
                e.bypass_next_frame_pace = true;
                Some(Arc::clone(&e.runtime))
            })
            .flatten();
            let Some(rt) = rt else {
                return false;
            };

            // 1. Active shortcut recorder captures ALL chords before NSMenu.
            if rt.is_recording_shortcut() {
                discard_ime_marked_text(wid, self);
                return rt.handle_key_event(key_mods, key_code, true);
            }

            // Let bare / shift-only keys (e.g. Escape/Return during CJK IME composition) flow
            // through `keyDown:` -> `interpretKeyEvents:` instead of being intercepted early here.
            if !key_mods.super_key && !key_mods.ctrl && !key_mods.alt {
                return false;
            }

            let has_marked = with_app_state(|s| {
                s.windows
                    .get(&wid)
                    .is_some_and(|e| !e.preedit.is_empty())
            })
            .unwrap_or(false);

            // 2. Focused text field (Settings / masked password / InlineTabRename / Search)
            //    intercepts Cmd+V/C/X/A/Arrows before NSMenu and prevents PTY/menu leakage.
            //    When CJK IME has active marked text, let non-Cmd Ctrl/Alt chords flow to
            //    `keyDown:` -> `interpretKeyEvents:` instead of prematurely wiping preedit.
            if rt.is_capturing_text_input() {
                if has_marked && !key_mods.super_key {
                    return false;
                }
                let is_paste = (key_mods == KeyMods::SUPER && key_code == KeyCode::Char('v'))
                    || rt.match_keybinding(key_mods, key_code) == Some(KeyActionId::Paste);
                if is_paste {
                    discard_ime_marked_text(wid, self);
                    if let Some(text) = read_clipboard() {
                        let _ = rt.handle_paste_text(&text);
                    }
                    return true;
                }
                let is_copy = (key_mods == KeyMods::SUPER && key_code == KeyCode::Char('c'))
                    || rt.match_keybinding(key_mods, key_code) == Some(KeyActionId::Copy);
                if is_copy {
                    discard_ime_marked_text(wid, self);
                    if let Some(text) = rt.handle_copy_request() {
                        write_clipboard(&text);
                    }
                    return true;
                }
                let handled = rt.handle_key_event(key_mods, key_code, true);
                if handled {
                    discard_ime_marked_text(wid, self);
                }
                return handled;
            }

            // 3. Any open foreground modal or context menu captures chords before NSMenu.
            if rt.has_open_modal() {
                if has_marked && !key_mods.super_key {
                    return false;
                }
                let handled = rt.handle_key_event(key_mods, key_code, true);
                if handled {
                    discard_ime_marked_text(wid, self);
                }
                return handled;
            }

            // 4. Normal terminal mode: dispatch configured keybindings uniformly through
            //    ClientRuntime (handles Cmd++ / Cmd+Shift+= / numpad equivalents too).
            if let Some(action) = rt.match_keybinding(key_mods, key_code) {
                discard_ime_marked_text(wid, self);
                if action == KeyActionId::Paste {
                    handle_macos_paste(&rt);
                    return true;
                }
                let handled = rt.handle_key_event(key_mods, key_code, true);
                if handled {
                    return true;
                }
                // Bare Ctrl+C bound to Copy with no selection must send SIGINT to PTY rather
                // than falling through to NSMenu::performKeyEquivalent:.
                if action == KeyActionId::Copy {
                    let mods = nsevent_mods_to_ghostty(flags);
                    let ghostty_key = macos_keycode_to_ghostty_key(event.keyCode());
                    let key_input = build_key_input(event, KeyAction::Press, ghostty_key, mods);
                    rt.send_key(key_input);
                    return true;
                }
            }

            false
            })()
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let flags = event.modifierFlags();
            let mods = nsevent_mods_to_ghostty(flags);
            let key_mods = nsevent_mods_to_key_mods(flags);
            let key_code = event.keyCode();
            let ghostty_key = macos_keycode_to_ghostty_key(key_code);
            let mapped_key = macos_event_to_key_code(event);
            let action = if event.isARepeat() {
                KeyAction::Repeat
            } else {
                KeyAction::Press
            };

            let Some((rt, has_marked)) = with_app_state(|s| {
                let e = s.windows.get_mut(&wid)?;
                e.bypass_next_frame_pace = true;
                Some((Arc::clone(&e.runtime), !e.preedit.is_empty()))
            })
            .flatten() else {
                return;
            };

            // 1. Shortcut recorder captures ALL non-modifier keys immediately.
            if rt.is_recording_shortcut() {
                if let Some(kc) = mapped_key {
                    let _ = rt.handle_key_event(key_mods, kc, true);
                }
                return;
            }

            let has_ctrl_or_cmd = flags.contains(NSEventModifierFlags::Control)
                || flags.contains(NSEventModifierFlags::Command);
            let is_functional = is_non_ime_functional_key(ghostty_key);

            // 2. Focused UI text field (Settings / password / InlineTabRename / WorkspaceRename /
            //    Search): route typing & IME through interpretKeyEvents:, functional/Cmd chords
            //    through handle_key_event / clipboard, and NEVER fall through to PTY!
            if rt.is_capturing_text_input() {
                if !has_marked && (has_ctrl_or_cmd || is_functional) {
                    if let Some(kc) = mapped_key {
                        let is_paste = (key_mods == KeyMods::SUPER && kc == KeyCode::Char('v'))
                            || rt.match_keybinding(key_mods, kc) == Some(KeyActionId::Paste);
                        if is_paste {
                            if let Some(text) = read_clipboard() {
                                let _ = rt.handle_paste_text(&text);
                            }
                            return;
                        }
                        let is_copy = (key_mods == KeyMods::SUPER && kc == KeyCode::Char('c'))
                            || rt.match_keybinding(key_mods, kc) == Some(KeyActionId::Copy);
                        if is_copy {
                            if let Some(text) = rt.handle_copy_request() {
                                write_clipboard(&text);
                            }
                            return;
                        }
                        let _ = rt.handle_key_event(key_mods, kc, true);
                    }
                    return;
                }

                with_app_state(|s| {
                    if let Some(entry) = s.windows.get_mut(&wid) {
                        entry.ime_handled_keydown = false;
                        entry.key_text_accumulator = Some(Vec::new());
                    }
                });
                let events = NSArray::from_slice(&[event]);
                self.interpretKeyEvents(&events);

                let (accumulated, handled, marked_after) = with_app_state(|s| {
                    let Some(entry) = s.windows.get_mut(&wid) else {
                        return (Vec::new(), false, false);
                    };
                    let acc = entry.key_text_accumulator.take().unwrap_or_default();
                    (acc, entry.ime_handled_keydown, !entry.preedit.is_empty())
                })
                .unwrap_or((Vec::new(), false, false));

                if !accumulated.is_empty() {
                    for committed in accumulated {
                        if !committed.is_empty() {
                            let _ = rt.handle_text_commit(&committed);
                        } else {
                            let _ = rt.clear_text_preedit();
                        }
                    }
                } else if !handled
                    && !has_marked
                    && !marked_after
                    && let Some(kc) = mapped_key
                {
                    let _ = rt.handle_key_event(key_mods, kc, true);
                }
                render_window(wid, false);
                return;
            }

            // 3. Open modal or context menu without a focused text field: never leak to PTY.
            if rt.has_open_modal() {
                if let Some(kc) = mapped_key {
                    let _ = rt.handle_key_event(key_mods, kc, true);
                }
                return;
            }

            // 4. Normal terminal mode: check configured keybindings (e.g. Shift+PageUp/Down)
            //    and Escape popover dismissal when no IME composition is active.
            if !has_marked && let Some(kc) = mapped_key {
                if let Some(binding_action) = rt.match_keybinding(key_mods, kc) {
                    if binding_action == KeyActionId::Paste {
                        handle_macos_paste(&rt);
                        return;
                    }
                    if rt.handle_key_event(key_mods, kc, true) {
                        return;
                    }
                } else if kc == KeyCode::Escape && rt.handle_key_event(key_mods, kc, true) {
                    return;
                }
            }

            if !has_marked && (has_ctrl_or_cmd || is_functional) {
                let key_input = build_key_input(event, action, ghostty_key, mods);
                rt.send_key(key_input);
                return;
            }

            // Route through Cocoa NSTextInputClient for CJK IME composition & normal typing.
            // Accumulate committed text during `interpretKeyEvents:` so IMK callbacks return
            // immediately without blocking the Mach port IPC reply on Metal rendering.
            with_app_state(|s| {
                if let Some(entry) = s.windows.get_mut(&wid) {
                    entry.ime_handled_keydown = false;
                    entry.key_text_accumulator = Some(Vec::new());
                }
            });

            let events = NSArray::from_slice(&[event]);
            self.interpretKeyEvents(&events);

            let (accumulated, handled, marked_after) = with_app_state(|s| {
                let Some(entry) = s.windows.get_mut(&wid) else {
                    return (Vec::new(), false, false);
                };
                let acc = entry.key_text_accumulator.take().unwrap_or_default();
                (acc, entry.ime_handled_keydown, !entry.preedit.is_empty())
            })
            .unwrap_or((Vec::new(), false, false));

            if !accumulated.is_empty() {
                if accumulated.len() == 1 && !has_marked {
                    let committed = &accumulated[0];
                    if !committed.is_empty() {
                        if !rt.handle_text_commit(committed) {
                            let mut key_input = build_key_input(event, action, ghostty_key, mods);
                            key_input.utf8 = committed.clone();
                            key_input.composing = false;
                            rt.send_key(key_input);
                        }
                    } else {
                        let _ = rt.clear_text_preedit();
                    }
                } else {
                    for committed in accumulated {
                        if !committed.is_empty() {
                            if !rt.handle_text_commit(&committed) {
                                rt.send_key(KeyInput {
                                    action: KeyAction::Press,
                                    key: 0,
                                    mods: Mods(0),
                                    consumed_mods: Mods(0),
                                    composing: false,
                                    utf8: committed,
                                    unshifted_codepoint: 0,
                                });
                            }
                        } else {
                            let _ = rt.clear_text_preedit();
                        }
                    }
                }
            } else if !handled && !has_marked && !marked_after {
                let key_input = build_key_input(event, action, ghostty_key, mods);
                rt.send_key(key_input);
            }
            if has_marked || marked_after || handled {
                render_window(wid, false);
            }
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let rt = with_app_state(|s| {
                let e = s.windows.get(&wid)?;
                if !e.preedit.is_empty()
                    || e.runtime.is_recording_shortcut()
                    || e.runtime.has_open_modal()
                {
                    return None;
                }
                Some(Arc::clone(&e.runtime))
            })
            .flatten();
            let Some(rt) = rt else {
                return;
            };
            let mods = nsevent_mods_to_ghostty(event.modifierFlags());
            let ghostty_key = macos_keycode_to_ghostty_key(event.keyCode());
            let key_input = build_key_input(event, KeyAction::Release, ghostty_key, mods);
            rt.send_key(key_input);
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let (x, y) = self.event_point_top_left(event);
            let click_count = event.clickCount();
            let mods = nsevent_mods_to_ghostty(event.modifierFlags());

            struct MouseDownResult {
                zoom_window: Option<Retained<NSWindow>>,
                discard_marked_text: bool,
            }

            let res = with_app_state(|state| {
                let Some(entry) = state.windows.get_mut(&wid) else {
                    return MouseDownResult {
                        zoom_window: None,
                        discard_marked_text: false,
                    };
                };
                let had_marked = !entry.preedit.is_empty();
                entry.bypass_next_frame_pace = true;
                entry.any_mouse_button_down = true;
                entry.drag_tab = None;
                entry.drag_window = None;
                entry.mouse_in_terminal = false;

                let (vp_size, cell_pt) = entry_viewport_and_cell(entry);
                let Some(chrome) = entry.last_chrome.clone() else {
                    return MouseDownResult {
                        zoom_window: None,
                        discard_marked_text: false,
                    };
                };
                let hit = chrome.hit_test(x, y);

                let zoom_window = match hit {
                    HitTarget::TrafficLights => None,
                    HitTarget::WindowDrag => {
                        entry
                            .runtime
                            .handle_hit_target(HitTarget::WindowDrag, vp_size, cell_pt);
                        if click_count == 2 {
                            Some(entry.window.clone())
                        } else {
                            // Track manual drag origin instead of calling performWindowDragWithEvent:,
                            // which emits `Warning: Window move completed without beginning` on macOS
                            // 15+/26+/27+ with FullSizeContentView custom titlebars.
                            entry.drag_window =
                                Some((NSEvent::mouseLocation(), entry.window.frame().origin));
                            None
                        }
                    }
                    HitTarget::Terminal => {
                        entry.mouse_in_terminal = true;
                        if chrome.popover.is_some() || chrome.inline_tab_rename.is_some() {
                            entry
                                .runtime
                                .handle_hit_target(HitTarget::Terminal, vp_size, cell_pt);
                        }
                        let vp = chrome.terminal_viewport;
                        let (ox, oy) = entry.terminal_origin_pt(vp);
                        let input = make_mouse_input(
                            MouseAction::Press,
                            Some(MouseButton::Left),
                            mods,
                            x - ox,
                            y - oy,
                            vp,
                            cell_pt,
                            true,
                        );
                        entry.runtime.send_mouse(input, (vp.w, vp.h), cell_pt);
                        None
                    }
                    HitTarget::Tab(tab_id) => {
                        if (mods.0 & (Mods::CTRL | Mods::ALT | Mods::SUPER | Mods::SHIFT))
                            == Mods::CTRL
                        {
                            entry.runtime.open_tab_context_menu(&tab_id, x, y);
                        } else if click_count == 2 {
                            entry.runtime.begin_inline_tab_rename(&tab_id);
                        } else {
                            // Track tab drag reordering using authoritative runtime workspace id.
                            entry.last_reorder_target = None;
                            if let Some(ws_id) = entry.runtime.active_workspace_id() {
                                entry.drag_tab = Some((ws_id, tab_id.clone()));
                            }
                            let target_banner = entry.runtime.tab_has_exit_banner(&tab_id);
                            let (tab_vp, tab_cell) =
                                entry_viewport_and_cell_for_banner(entry, target_banner);
                            entry
                                .runtime
                                .handle_hit_target(HitTarget::Tab(tab_id), tab_vp, tab_cell);
                        }
                        None
                    }
                    HitTarget::NewTabButton => {
                        let (new_vp, new_cell) = entry_viewport_and_cell_for_banner(entry, false);
                        entry.runtime.begin_new_tab_press(new_vp, new_cell);
                        reconcile_status_anim_wake(entry, Instant::now());
                        None
                    }
                    HitTarget::EmptyStateNewTab => {
                        let (new_vp, new_cell) = entry_viewport_and_cell_for_banner(entry, false);
                        entry
                            .runtime
                            .handle_hit_target(HitTarget::EmptyStateNewTab, new_vp, new_cell);
                        None
                    }
                    HitTarget::PopoverItem(PopoverAction::SelectWorkspace(ws_id)) => {
                        let target_banner =
                            entry.runtime.workspace_target_tab_has_exit_banner(&ws_id);
                        let (ws_vp, ws_cell) =
                            entry_viewport_and_cell_for_banner(entry, target_banner);
                        entry.runtime.handle_hit_target(
                            HitTarget::PopoverItem(PopoverAction::SelectWorkspace(ws_id)),
                            ws_vp,
                            ws_cell,
                        );
                        None
                    }
                    HitTarget::PopoverItem(PopoverAction::CreateWorkspace) => {
                        let (ws_vp, ws_cell) = entry_viewport_and_cell_for_banner(entry, false);
                        entry.runtime.handle_hit_target(
                            HitTarget::PopoverItem(PopoverAction::CreateWorkspace),
                            ws_vp,
                            ws_cell,
                        );
                        None
                    }
                    other => {
                        entry.runtime.handle_hit_target(other, vp_size, cell_pt);
                        None
                    }
                };

                let discard_marked_text = had_marked;
                if discard_marked_text {
                    entry.preedit.clear();
                    entry.marked_selected = NSRange::new(0, 0);
                    let _ = entry.runtime.clear_text_preedit();
                }

                MouseDownResult {
                    zoom_window,
                    discard_marked_text,
                }
            })
            .unwrap_or(MouseDownResult {
                zoom_window: None,
                discard_marked_text: false,
            });

            if res.discard_marked_text
                && let Some(ctx) = self.inputContext()
            {
                ctx.discardMarkedText();
            }
            if let Some(win) = res.zoom_window {
                win.zoom(None);
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let (x, y) = self.event_point_top_left(event);
            let mods = nsevent_mods_to_ghostty(event.modifierFlags());

            let window_move = with_app_state(|state| {
                let entry = state.windows.get_mut(&wid)?;
                if let Some((start_mouse, start_origin)) = entry.drag_window {
                    let cur = NSEvent::mouseLocation();
                    let (nx, ny) = compute_window_drag_origin(
                        (start_mouse.x, start_mouse.y),
                        (cur.x, cur.y),
                        (start_origin.x, start_origin.y),
                    );
                    return Some((entry.window.clone(), NSPoint::new(nx, ny)));
                }
                if let Some((ref ws_id, ref tab_id)) = entry.drag_tab {
                    if let Some(chrome) = &entry.last_chrome
                        && let Some((new_idx, target_tab)) = chrome
                            .tabs
                            .iter()
                            .enumerate()
                            .find(|(_, t)| t.rect.contains(x, y))
                        && target_tab.tab_id != *tab_id
                        && entry.last_reorder_target != Some(new_idx)
                    {
                        entry.last_reorder_target = Some(new_idx);
                        entry
                            .runtime
                            .reorder_tab(ws_id.clone(), tab_id.clone(), new_idx);
                    }
                    return None;
                }
                if entry.runtime.has_active_new_tab_press() {
                    if let Some(chrome) = &entry.last_chrome {
                        let hit = chrome.hit_test(x, y);
                        entry.runtime.update_new_tab_press_hover(Some(hit));
                        reconcile_status_anim_wake(entry, Instant::now());
                    }
                    return None;
                }
                if entry.mouse_in_terminal {
                    let (_, cell_pt) = entry_viewport_and_cell(entry);
                    if let Some(chrome) = &entry.last_chrome {
                        let vp = chrome.terminal_viewport;
                        let (ox, oy) = entry.terminal_origin_pt(vp);
                        let input = make_mouse_input(
                            MouseAction::Motion,
                            Some(MouseButton::Left),
                            mods,
                            x - ox,
                            y - oy,
                            vp,
                            cell_pt,
                            true,
                        );
                        entry.runtime.send_mouse(input, (vp.w, vp.h), cell_pt);
                    }
                }
                None
            })
            .flatten();

            if let Some((win, new_origin)) = window_move {
                win.setFrameOrigin(new_origin);
            }
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.handle_mouse_event(event, MouseAction::Release, Some(MouseButton::Left), false);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.handle_mouse_event(event, MouseAction::Press, Some(MouseButton::Right), true);
        }

        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            self.handle_mouse_event(event, MouseAction::Motion, Some(MouseButton::Right), true);
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.handle_mouse_event(event, MouseAction::Release, Some(MouseButton::Right), false);
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            self.handle_mouse_event(event, MouseAction::Press, Some(MouseButton::Middle), true);
        }

        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            self.handle_mouse_event(event, MouseAction::Motion, Some(MouseButton::Middle), true);
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            self.handle_mouse_event(event, MouseAction::Release, Some(MouseButton::Middle), false);
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let (x, y) = self.event_point_top_left(event);
            let mods = nsevent_mods_to_ghostty(event.modifierFlags());

            let hand_cursor = with_app_state(|state| {
                let entry = state.windows.get(&wid)?;
                let (_, cell_pt) = entry_viewport_and_cell(entry);
                let chrome = entry.last_chrome.as_ref()?;
                let hit = chrome.hit_test(x, y);
                let hovered = match &hit {
                    HitTarget::None
                    | HitTarget::Terminal
                    | HitTarget::WindowDrag
                    | HitTarget::TrafficLights
                    | HitTarget::PopoverBackground
                    | HitTarget::ModalBackdrop
                    | HitTarget::ModalSurface
                    | HitTarget::ContextMenuBackdrop => None,
                    _ => Some(hit.clone()),
                };
                entry.runtime.set_hovered_target(hovered);

                if hit == HitTarget::Terminal {
                    let vp = chrome.terminal_viewport;
                    let (ox, oy) = entry.terminal_origin_pt(vp);
                    let input = make_mouse_input(
                        MouseAction::Motion,
                        None,
                        mods,
                        x - ox,
                        y - oy,
                        vp,
                        cell_pt,
                        entry.any_mouse_button_down,
                    );
                    entry.runtime.send_mouse(input, (vp.w, vp.h), cell_pt);
                } else {
                    entry.runtime.clear_url_hover();
                }
                Some(entry.hand_cursor_active)
            })
            .flatten();

            if let Some(hand) = hand_cursor {
                apply_window_cursor(hand);
            }
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let cursor_reset = with_app_state(|state| {
                let entry = state.windows.get_mut(&wid)?;
                entry.runtime.set_hovered_target(None);
                entry.runtime.clear_url_hover();
                let was_hand = entry.hand_cursor_active;
                entry.hand_cursor_active = false;
                Some((entry.window.clone(), entry.view.clone(), was_hand))
            })
            .flatten();
            apply_window_cursor(false);
            if let Some((win, view, true)) = cursor_reset {
                win.invalidateCursorRectsForView(&view);
            }
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let wid = self.ivars().window_id.get();
            let (x, y) = self.event_point_top_left(event);
            let mods = nsevent_mods_to_ghostty(event.modifierFlags());
            let mut dy = event.scrollingDeltaY();
            let precise = event.hasPreciseScrollingDeltas();
            // On macOS, holding Shift while turning a non-precise vertical mouse wheel
            // converts scrollingDeltaY into scrollingDeltaX. Terminal views have no
            // horizontal scroll, so recover the vertical delta for Shift+scroll selection.
            if !precise && dy.abs() <= 0.001 && (mods.0 & Mods::SHIFT) != 0 {
                dy = event.scrollingDeltaX();
            }

            with_app_state(|state| {
                let Some(entry) = state.windows.get_mut(&wid) else {
                    return;
                };
                let (_, cell_pt) = entry_viewport_and_cell(entry);

                // Route scroll wheel events to open modals BEFORE checking terminal hit-test
                // (macOS scrollingDeltaY > 0 scrolls up; handle_modal_scroll expects > 0 down).
                let modal_delta_y_pt = if precise {
                    -(dy as f32)
                } else {
                    -(dy as f32) * (cell_pt.1 * 2.0).max(24.0)
                };
                if entry.runtime.handle_modal_scroll(x, y, modal_delta_y_pt) {
                    return;
                }

                let Some(chrome) = &entry.last_chrome else {
                    return;
                };
                if chrome.hit_test(x, y) != HitTarget::Terminal {
                    return;
                }

                // Track 6: sub-row GPU smooth scrolling on normal scrollback viewports
                // (bypassing old line-accumulator truncation for precise trackpads and
                // routing coarse mouse wheels to smooth easing).
                if entry.config.smooth_scroll && !entry.runtime.is_active_mouse_or_alt_screen() {
                    let dpi_scale = entry.renderer.font_metrics().scale_factor;
                    let cell_h_px = (cell_pt.1 * dpi_scale).round().max(1.0);
                    if precise {
                        entry.scroll_accum_px = 0.0;
                        let delta_px = (dy as f32) * dpi_scale;
                        if delta_px.abs() > 0.0
                            && entry.runtime.on_scroll_px(delta_px, cell_h_px)
                        {
                            reconcile_status_anim_wake(entry, Instant::now());
                        }
                        return;
                    }
                    if dy.abs() > 0.001 {
                        let delta_px = (dy as f32) * 3.0 * cell_h_px;
                        if entry.runtime.on_scroll_wheel_smooth(delta_px, cell_h_px) {
                            reconcile_status_anim_wake(entry, Instant::now());
                        }
                    }
                    return;
                }

                let lines: isize = if precise {
                    entry.scroll_accum_px += dy;
                    let step = f64::from(cell_pt.1).max(8.0);
                    let whole = (entry.scroll_accum_px / step).trunc() as isize;
                    entry.scroll_accum_px -= (whole as f64) * step;
                    whole
                } else if dy.abs() > 0.001 {
                    let scaled = (dy * 3.0).round() as isize;
                    if scaled == 0 {
                        if dy > 0.0 { 1 } else { -1 }
                    } else {
                        scaled
                    }
                } else {
                    0
                };

                if lines == 0 {
                    return;
                }

                let vp = chrome.terminal_viewport;
                let (ox, oy) = entry.terminal_origin_pt(vp);
                let btn = if lines > 0 {
                    MouseButton::WheelUp
                } else {
                    MouseButton::WheelDown
                };
                let mut consumed_by_mouse = false;
                for _ in 0..lines.unsigned_abs().min(12) {
                    let input = make_mouse_input(
                        MouseAction::Press,
                        Some(btn),
                        mods,
                        x - ox,
                        y - oy,
                        vp,
                        cell_pt,
                        entry.any_mouse_button_down,
                    );
                    if entry.runtime.send_mouse(input, (vp.w, vp.h), cell_pt) {
                        consumed_by_mouse = true;
                    }
                }
                if !consumed_by_mouse {
                    // Positive macOS scrollingDeltaY scrolls up into scrollback (negative VT delta).
                    entry.runtime.on_scroll(-lines);
                }
            });
        }
    }

    unsafe impl NSDraggingDestination for DoratView {
        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            dragging_operation_for_view(self, sender)
        }

        #[unsafe(method(draggingUpdated:))]
        fn dragging_updated(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            dragging_operation_for_view(self, sender)
        }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag_operation(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            let wid = self.ivars().window_id.get();
            let rt = with_app_state(|state| {
                let entry = state.windows.get_mut(&wid)?;
                if entry.runtime.is_recording_shortcut() || entry.runtime.has_open_modal() {
                    return None;
                }
                entry.bypass_next_frame_pace = true;
                Some(Arc::clone(&entry.runtime))
            })
            .flatten();
            if let Some(rt) = rt {
                let pb = sender.draggingPasteboard();
                match extract_macos_pasteboard_payload(&pb, PasteboardReadMode::Drop) {
                    Some(MacPasteboardPayload::Files(paths)) => {
                        rt.handle_dropped_files(paths);
                        true
                    }
                    Some(MacPasteboardPayload::ImagePng(bytes)) => {
                        rt.handle_pasted_image(bytes, "drop.png");
                        true
                    }
                    Some(MacPasteboardPayload::PlainText(text)) => {
                        rt.send_paste(&text);
                        true
                    }
                    None => false,
                }
            } else {
                false
            }
        }
    }

    unsafe impl NSTextInputClient for DoratView {
        #[unsafe(method(insertText:replacementRange:))]
        unsafe fn insert_text_replacement_range(
            &self,
            string: &AnyObject,
            _replacement_range: NSRange,
        ) {
            let wid = self.ivars().window_id.get();
            let committed = extract_ime_string(string);

            let (accumulated_in_keydown, rt) = with_app_state(|state| {
                let Some(entry) = state.windows.get_mut(&wid) else {
                    return (false, None);
                };
                entry.bypass_next_frame_pace = true;
                entry.preedit.clear();
                entry.marked_selected = NSRange::new(0, 0);
                entry.ime_handled_keydown = true;
                if let Some(acc) = entry.key_text_accumulator.as_mut() {
                    acc.push(committed.clone());
                    return (true, None);
                }
                (false, Some(Arc::clone(&entry.runtime)))
            })
            .unwrap_or((false, None));

            if accumulated_in_keydown {
                return;
            }

            if let Some(rt) = rt {
                if !committed.is_empty() {
                    // Route to focused text field / open modal FIRST; NEVER leak to PTY!
                    if !rt.handle_text_commit(&committed) {
                        rt.send_key(KeyInput {
                            action: KeyAction::Press,
                            key: 0, // GHOSTTY_KEY_UNIDENTIFIED -> emits raw UTF-8 cleanly
                            mods: Mods(0),
                            consumed_mods: Mods(0),
                            composing: false,
                            utf8: committed,
                            unshifted_codepoint: 0,
                        });
                    }
                } else {
                    let _ = rt.clear_text_preedit();
                }
            }
            schedule_async_window_render(wid);
        }

        #[unsafe(method(doCommandBySelector:))]
        unsafe fn do_command_by_selector(&self, _selector: objc2::runtime::Sel) {
            // Leave `ime_handled_keydown` false so `keyDown:` falls back to modal or `KeyEncoder`.
        }

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        unsafe fn set_marked_text_selected_range_replacement_range(
            &self,
            string: &AnyObject,
            selected_range: NSRange,
            _replacement_range: NSRange,
        ) {
            let wid = self.ivars().window_id.get();
            let marked = extract_ime_string(string);
            let (in_keydown, rt) = with_app_state(|state| {
                let Some(entry) = state.windows.get_mut(&wid) else {
                    return (false, None);
                };
                entry.bypass_next_frame_pace = true;
                entry.preedit = marked.clone();
                entry.marked_selected = selected_range;
                entry.ime_handled_keydown = true;
                (
                    entry.key_text_accumulator.is_some(),
                    Some(Arc::clone(&entry.runtime)),
                )
            })
            .unwrap_or((false, None));

            if let Some(rt) = rt {
                if marked.is_empty() {
                    let _ = rt.clear_text_preedit();
                } else {
                    let _ = rt.handle_text_preedit(&marked);
                }
            }
            if !in_keydown {
                schedule_async_window_render(wid);
            }
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            let wid = self.ivars().window_id.get();
            let (had_preedit, in_keydown, rt) = with_app_state(|state| {
                let Some(entry) = state.windows.get_mut(&wid) else {
                    return (false, false, None);
                };
                let had = !entry.preedit.is_empty();
                entry.preedit.clear();
                entry.marked_selected = NSRange::new(0, 0);
                if had {
                    entry.ime_handled_keydown = true;
                }
                (
                    had,
                    entry.key_text_accumulator.is_some(),
                    Some(Arc::clone(&entry.runtime)),
                )
            })
            .unwrap_or((false, false, None));
            let cleared_modal = rt.is_some_and(|r| r.clear_text_preedit());
            if (had_preedit || cleared_modal) && !in_keydown {
                schedule_async_window_render(wid);
            }
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange {
            if self.window().is_none() {
                return NSRange::new(NSNotFound as usize, 0);
            }
            let wid = self.ivars().window_id.get();
            with_app_state(|state| {
                let Some(entry) = state.windows.get(&wid) else {
                    return NSRange::new(NSNotFound as usize, 0);
                };
                if entry.preedit.is_empty() {
                    // Return (0, 0) while active so macOS dictation/speech IME remains enabled.
                    NSRange::new(0, 0)
                } else {
                    let utf16_len = entry.preedit.encode_utf16().count();
                    let loc = entry.marked_selected.location.min(utf16_len);
                    let len = entry.marked_selected.length.min(utf16_len - loc);
                    NSRange::new(loc, len)
                }
            })
            .unwrap_or_else(|| NSRange::new(NSNotFound as usize, 0))
        }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            let wid = self.ivars().window_id.get();
            with_app_state(|state| {
                let Some(entry) = state.windows.get(&wid) else {
                    return NSRange::new(NSNotFound as usize, 0);
                };
                if entry.preedit.is_empty() {
                    NSRange::new(NSNotFound as usize, 0)
                } else {
                    NSRange::new(0, entry.preedit.encode_utf16().count())
                }
            })
            .unwrap_or_else(|| NSRange::new(NSNotFound as usize, 0))
        }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool {
            let wid = self.ivars().window_id.get();
            with_app_state(|state| {
                state
                    .windows
                    .get(&wid)
                    .is_some_and(|e| !e.preedit.is_empty())
            })
            .unwrap_or(false)
        }

        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        unsafe fn attributed_substring_for_proposed_range_actual_range(
            &self,
            range: NSRange,
            actual_range: NSRangePointer,
        ) -> Option<Retained<NSAttributedString>> {
            let wid = self.ivars().window_id.get();
            let preedit = with_app_state(|state| {
                state
                    .windows
                    .get(&wid)
                    .map(|e| e.preedit.clone())
                    .filter(|p| !p.is_empty())
            })
            .flatten();

            let matched = preedit.and_then(|text| {
                let utf16: Vec<u16> = text.encode_utf16().collect();
                let start = range.location.min(utf16.len());
                let end = start.saturating_add(range.length).min(utf16.len());
                if start < end {
                    Some((String::from_utf16_lossy(&utf16[start..end]), start, end - start))
                } else {
                    None
                }
            });

            if let Some((slice, loc, len)) = matched {
                if !actual_range.is_null() {
                    unsafe {
                        *actual_range = NSRange::new(loc, len);
                    }
                }
                let ns = NSString::from_str(&slice);
                Some(NSAttributedString::from_nsstring(&ns))
            } else {
                if !actual_range.is_null() {
                    unsafe {
                        *actual_range = NSRange::new(NSNotFound as usize, 0);
                    }
                }
                None
            }
        }

        #[unsafe(method_id(validAttributesForMarkedText))]
        fn valid_attributes_for_marked_text(&self) -> Retained<NSArray<NSAttributedStringKey>> {
            NSArray::new()
        }

        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        unsafe fn first_rect_for_character_range_actual_range(
            &self,
            range: NSRange,
            actual_range: NSRangePointer,
        ) -> NSRect {
            let Some(window) = self.window() else {
                if !actual_range.is_null() {
                    unsafe {
                        *actual_range = NSRange::new(NSNotFound as usize, 0);
                    }
                }
                return NSRect::ZERO;
            };

            let wid = self.ivars().window_id.get();
            let bounds = self.bounds();
            let (rect_top_left, clamped_range) = with_app_state(|state| {
                let entry = state.windows.get(&wid)?;
                let utf16_len = entry.preedit.encode_utf16().count();
                let loc = if range.location == NSNotFound as usize {
                    0
                } else {
                    range.location.min(utf16_len)
                };
                let len = range.length.min(utf16_len.saturating_sub(loc));
                let rect = if let Some(r) = entry.last_ime_cursor_rect {
                    r
                } else {
                    let topbar_h =
                        TopBarMetrics::for_ui_font_size(entry.config.ui_font_size, true).height_pt;
                    let vp = entry
                        .last_chrome
                        .as_ref()
                        .map(|c| c.terminal_viewport)
                        .unwrap_or(RectF::new(0.0, topbar_h, bounds.size.width as f32, 20.0));
                    let m = entry.renderer.font_metrics();
                    RectF::new(vp.x + 8.0, vp.y + 8.0, m.cell_w_pt(), m.cell_h_pt())
                };
                Some((rect, NSRange::new(loc, len)))
            })
            .flatten()
            .unwrap_or((RectF::new(8.0, 44.0, 10.0, 18.0), NSRange::new(0, 0)));

            if !actual_range.is_null() {
                unsafe {
                    *actual_range = clamped_range;
                }
            }

            let width = if clamped_range.length == 0 {
                0.0
            } else {
                f64::from(rect_top_left.w)
            };
            let view_y = (bounds.size.height - f64::from(rect_top_left.y + rect_top_left.h)).max(0.0);
            let view_rect = NSRect::new(
                NSPoint::new(f64::from(rect_top_left.x), view_y),
                NSSize::new(width, f64::from(rect_top_left.h)),
            );

            let win_rect = self.convertRect_toView(view_rect, None);
            window.convertRectToScreen(win_rect)
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index_for_point(&self, _point: NSPoint) -> NSUInteger {
            0
        }
    }
);

impl DoratView {
    fn new(mtm: MainThreadMarker, window_id: u64, frame: NSRect) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(DoratViewIvars {
            window_id: Cell::new(window_id),
            tracking_rect_tag: Cell::new(0),
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn refresh_tracking_rect(&self) {
        let old_tag = self.ivars().tracking_rect_tag.replace(0);
        if old_tag != 0 {
            self.removeTrackingRect(old_tag);
        }
        if self.window().is_some() {
            let bounds = self.bounds();
            if bounds.size.width > 0.0 && bounds.size.height > 0.0 {
                let owner: &AnyObject = self;
                let tag = unsafe {
                    self.addTrackingRect_owner_userData_assumeInside(
                        bounds,
                        owner,
                        std::ptr::null_mut(),
                        false,
                    )
                };
                self.ivars().tracking_rect_tag.set(tag);
            }
        }
    }

    fn event_point_top_left(&self, event: &NSEvent) -> (f32, f32) {
        let pt = self.convertPoint_fromView(event.locationInWindow(), None);
        let bounds = self.bounds();
        (pt.x as f32, (bounds.size.height - pt.y) as f32)
    }

    fn handle_mouse_event(
        &self,
        event: &NSEvent,
        action: MouseAction,
        button: Option<MouseButton>,
        button_down_state: bool,
    ) {
        let wid = self.ivars().window_id.get();
        let (x, y) = self.event_point_top_left(event);
        let mods = nsevent_mods_to_ghostty(event.modifierFlags());

        with_app_state(|state| {
            let Some(entry) = state.windows.get_mut(&wid) else {
                return;
            };
            let was_in_terminal = entry.mouse_in_terminal;
            if action == MouseAction::Release {
                entry.bypass_next_frame_pace = true;
                entry.drag_tab = None;
                entry.last_reorder_target = None;
                entry.drag_window = None;
                entry.any_mouse_button_down = false;
                entry.mouse_in_terminal = false;
            } else if action == MouseAction::Press {
                entry.bypass_next_frame_pace = true;
                entry.any_mouse_button_down = button_down_state;
            }

            let (vp_size, cell_pt) = entry_viewport_and_cell(entry);
            let Some(chrome) = &entry.last_chrome else {
                return;
            };
            if action == MouseAction::Release
                && button == Some(MouseButton::Left)
                && entry.runtime.has_active_new_tab_press()
            {
                let release_hit = chrome.hit_test(x, y);
                let (new_vp, new_cell) = entry_viewport_and_cell_for_banner(entry, false);
                entry
                    .runtime
                    .end_new_tab_press(release_hit, new_vp, new_cell);
                reconcile_status_anim_wake(entry, Instant::now());
                return;
            }
            let vp = chrome.terminal_viewport;
            match action {
                MouseAction::Press => {
                    if button == Some(MouseButton::Right)
                        && let Some(tab) = chrome.tab_at(x, y)
                    {
                        let tab_id = tab.tab_id.clone();
                        entry.runtime.open_tab_context_menu(&tab_id, x, y);
                        return;
                    }
                    let hit = chrome.hit_test(x, y);
                    if hit == HitTarget::ContextMenuBackdrop {
                        entry.runtime.handle_hit_target(
                            HitTarget::ContextMenuBackdrop,
                            vp_size,
                            cell_pt,
                        );
                        if button != Some(MouseButton::Right) || !vp.contains(x, y) {
                            return;
                        }
                    } else if hit != HitTarget::Terminal {
                        return;
                    } else if chrome.popover.is_some() || chrome.inline_tab_rename.is_some() {
                        entry
                            .runtime
                            .handle_hit_target(HitTarget::Terminal, vp_size, cell_pt);
                    }
                    entry.mouse_in_terminal = true;
                }
                MouseAction::Motion | MouseAction::Release => {
                    if !was_in_terminal {
                        return;
                    }
                }
            }
            let (ox, oy) = entry.terminal_origin_pt(vp);
            let input = make_mouse_input(
                action,
                button,
                mods,
                x - ox,
                y - oy,
                vp,
                cell_pt,
                entry.any_mouse_button_down,
            );
            entry.runtime.send_mouse(input, (vp.w, vp.h), cell_pt);
        });
    }
}

fn dragging_operation_for_view(
    view: &DoratView,
    sender: &ProtocolObject<dyn NSDraggingInfo>,
) -> NSDragOperation {
    let wid = view.ivars().window_id.get();
    let allow = with_app_state(|state| {
        let entry = state.windows.get(&wid)?;
        Some(!entry.runtime.is_recording_shortcut() && !entry.runtime.has_open_modal())
    })
    .flatten()
    .unwrap_or(false);
    if !allow {
        return NSDragOperation::None;
    }
    let pb = sender.draggingPasteboard();
    let accepted = unsafe {
        NSArray::from_slice(&[
            NSPasteboardTypeFileURL,
            NSPasteboardTypePNG,
            NSPasteboardTypeTIFF,
            NSPasteboardTypeString,
        ])
    };
    if pb.availableTypeFromArray(&accepted).is_some() {
        NSDragOperation::Copy
    } else {
        NSDragOperation::None
    }
}

pub fn compute_window_drag_origin(
    start_mouse: (f64, f64),
    current_mouse: (f64, f64),
    start_origin: (f64, f64),
) -> (f64, f64) {
    (
        start_origin.0 + (current_mouse.0 - start_mouse.0),
        start_origin.1 + (current_mouse.1 - start_mouse.1),
    )
}

#[allow(clippy::too_many_arguments)]
fn make_mouse_input(
    action: MouseAction,
    button: Option<MouseButton>,
    mods: Mods,
    x_vp: f32,
    y_vp: f32,
    vp: RectF,
    cell_pt: (f32, f32),
    any_button_pressed: bool,
) -> MouseInput {
    MouseInput {
        action,
        button,
        mods,
        x_px: x_vp,
        y_px: y_vp,
        screen_w_px: vp.w.round().max(1.0) as u32,
        screen_h_px: vp.h.round().max(1.0) as u32,
        cell_w_px: cell_pt.0.round().max(1.0) as u32,
        cell_h_px: cell_pt.1.round().max(1.0) as u32,
        any_button_pressed,
    }
}

fn extract_ime_string(obj: &AnyObject) -> String {
    if let Some(ns_str) = obj.downcast_ref::<NSString>() {
        return ns_str.to_string();
    }
    if let Some(attr) = obj.downcast_ref::<NSAttributedString>() {
        return attr.string().to_string();
    }
    String::new()
}

// ---------------------------------------------------------------------------
// macOS KeyCode & Modifier -> Ghostty KeyInput Mapping
// ---------------------------------------------------------------------------

fn nsevent_mods_to_ghostty(flags: NSEventModifierFlags) -> Mods {
    let mut bits: u16 = 0;
    if flags.contains(NSEventModifierFlags::Shift) {
        bits |= Mods::SHIFT;
    }
    if flags.contains(NSEventModifierFlags::Control) {
        bits |= Mods::CTRL;
    }
    if flags.contains(NSEventModifierFlags::Option) {
        bits |= Mods::ALT;
    }
    if flags.contains(NSEventModifierFlags::Command) {
        bits |= Mods::SUPER;
    }
    if flags.contains(NSEventModifierFlags::CapsLock) {
        bits |= Mods::CAPS_LOCK;
    }
    Mods(bits)
}

fn nsevent_mods_to_key_mods(flags: NSEventModifierFlags) -> KeyMods {
    KeyMods {
        ctrl: flags.contains(NSEventModifierFlags::Control),
        alt: flags.contains(NSEventModifierFlags::Option),
        shift: flags.contains(NSEventModifierFlags::Shift),
        super_key: flags.contains(NSEventModifierFlags::Command),
    }
}

fn key_mods_to_nsevent_flags(mods: KeyMods) -> NSEventModifierFlags {
    let mut flags = NSEventModifierFlags::empty();
    if mods.ctrl {
        flags |= NSEventModifierFlags::Control;
    }
    if mods.alt {
        flags |= NSEventModifierFlags::Option;
    }
    if mods.shift {
        flags |= NSEventModifierFlags::Shift;
    }
    if mods.super_key {
        flags |= NSEventModifierFlags::Command;
    }
    flags
}

fn macos_event_to_key_code(event: &NSEvent) -> Option<KeyCode> {
    let ghostty_key = macos_keycode_to_ghostty_key(event.keyCode());
    if let Some(kc) = KeyCode::from_ghostty_key(ghostty_key) {
        return Some(kc);
    }
    let chars = event.charactersIgnoringModifiers()?.to_string();
    let ch = chars.chars().next()?;
    let lower = ch.to_ascii_lowercase();
    if lower.is_ascii_lowercase()
        || lower.is_ascii_digit()
        || matches!(
            lower,
            ',' | '.' | '/' | ';' | '\'' | '[' | ']' | '\\' | '-' | '=' | '`' | '+'
        )
    {
        Some(KeyCode::Char(lower))
    } else {
        None
    }
}

fn build_key_input(event: &NSEvent, action: KeyAction, key: i32, mods: Mods) -> KeyInput {
    let raw_chars = event
        .characters()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let utf8 = sanitize_ghostty_utf8(&raw_chars);

    let unshifted_str = event
        .charactersIgnoringModifiers()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let unshifted_codepoint = sanitize_ghostty_utf8(&unshifted_str)
        .chars()
        .next()
        .map(|c| c.to_lowercase().next().unwrap_or(c) as u32)
        .unwrap_or(0);

    let mut consumed = 0u16;
    if (mods.0 & Mods::SHIFT) != 0 && !utf8.is_empty() && unshifted_codepoint != 0 {
        consumed |= Mods::SHIFT;
    }

    KeyInput {
        action,
        key,
        mods,
        consumed_mods: Mods(consumed),
        composing: false,
        utf8,
        unshifted_codepoint,
    }
}

/// Strips C0 control chars (`U+0000..=U+001F`, `U+007F`) and macOS PUA function keys
/// (`U+F700..=U+F8FF`) per libghostty-vt `ghostty_key_event_set_utf8` contract.
fn sanitize_ghostty_utf8(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let cp = ch as u32;
        if cp < 0x20 || cp == 0x7F || (0xF700..=0xF8FF).contains(&cp) {
            continue;
        }
        out.push(ch);
    }
    out
}

fn is_non_ime_functional_key(ghostty_key: i32) -> bool {
    matches!(
        ghostty_key,
        53 // BACKSPACE
            | 58 // ENTER
            | 64 // TAB
            | 68..=78 // DELETE, END, HELP, HOME, INSERT, PAGE_DOWN, PAGE_UP, ARROWS
            | 97 // NUMPAD_ENTER
            | 120..=145 // ESCAPE, F1..F25
    )
}

/// Maps macOS Carbon hardware `keyCode` (`kVK_*`) to `GhosttyKey` W3C code values
/// (`3rd/ghostty/include/ghostty/vt/key/event.h`).
pub fn macos_keycode_to_ghostty_key(keycode: u16) -> i32 {
    match keycode {
        // Letters (A..Z = 20..45)
        0x00 => 20, // A
        0x0B => 21, // B
        0x08 => 22, // C
        0x02 => 23, // D
        0x0E => 24, // E
        0x03 => 25, // F
        0x05 => 26, // G
        0x04 => 27, // H
        0x22 => 28, // I
        0x26 => 29, // J
        0x28 => 30, // K
        0x25 => 31, // L
        0x2E => 32, // M
        0x2D => 33, // N
        0x1F => 34, // O
        0x23 => 35, // P
        0x0C => 36, // Q
        0x0F => 37, // R
        0x01 => 38, // S
        0x11 => 39, // T
        0x20 => 40, // U
        0x09 => 41, // V
        0x0D => 42, // W
        0x07 => 43, // X
        0x10 => 44, // Y
        0x06 => 45, // Z

        // Digits (0..9 = 6..15)
        0x1D => 6,  // Digit0
        0x12 => 7,  // Digit1
        0x13 => 8,  // Digit2
        0x14 => 9,  // Digit3
        0x15 => 10, // Digit4
        0x17 => 11, // Digit5
        0x16 => 12, // Digit6
        0x1A => 13, // Digit7
        0x1C => 14, // Digit8
        0x19 => 15, // Digit9

        // Punctuation & ISO/JIS
        0x32 => 1,  // Backquote
        0x2A => 2,  // Backslash
        0x21 => 3,  // BracketLeft
        0x1E => 4,  // BracketRight
        0x2B => 5,  // Comma
        0x18 => 16, // Equal
        0x0A => 17, // IntlBackslash
        0x5E => 18, // IntlRo
        0x5D => 19, // IntlYen
        0x1B => 46, // Minus
        0x2F => 47, // Period
        0x27 => 48, // Quote
        0x29 => 49, // Semicolon
        0x2C => 50, // Slash

        // Functional
        0x3A => 51, // AltLeft
        0x3D => 52, // AltRight
        0x33 => 53, // Backspace
        0x39 => 54, // CapsLock
        0x6E => 55, // ContextMenu
        0x3B => 56, // ControlLeft
        0x3E => 57, // ControlRight
        0x24 => 58, // Enter
        0x37 => 59, // MetaLeft
        0x36 => 60, // MetaRight
        0x38 => 61, // ShiftLeft
        0x3C => 62, // ShiftRight
        0x31 => 63, // Space
        0x30 => 64, // Tab

        // Control Pad
        0x75 => 68, // Delete
        0x77 => 69, // End
        0x73 => 71, // Home
        0x72 => 72, // Insert
        0x79 => 73, // PageDown
        0x74 => 74, // PageUp

        // Arrows
        0x7D => 75, // ArrowDown
        0x7B => 76, // ArrowLeft
        0x7C => 77, // ArrowRight
        0x7E => 78, // ArrowUp

        // Numpad
        0x47 => 79,  // NumLock / Clear
        0x52 => 80,  // Numpad0
        0x53 => 81,  // Numpad1
        0x54 => 82,  // Numpad2
        0x55 => 83,  // Numpad3
        0x56 => 84,  // Numpad4
        0x57 => 85,  // Numpad5
        0x58 => 86,  // Numpad6
        0x59 => 87,  // Numpad7
        0x5B => 88,  // Numpad8
        0x5C => 89,  // Numpad9
        0x45 => 90,  // NumpadAdd
        0x41 => 95,  // NumpadDecimal
        0x4B => 96,  // NumpadDivide
        0x4C => 97,  // NumpadEnter
        0x51 => 98,  // NumpadEqual
        0x43 => 104, // NumpadMultiply
        0x4E => 107, // NumpadSubtract

        // Escape & Function Keys
        0x35 => 120, // Escape
        0x7A => 121, // F1
        0x78 => 122, // F2
        0x63 => 123, // F3
        0x76 => 124, // F4
        0x60 => 125, // F5
        0x61 => 126, // F6
        0x62 => 127, // F7
        0x64 => 128, // F8
        0x65 => 129, // F9
        0x6D => 130, // F10
        0x67 => 131, // F11
        0x6F => 132, // F12
        0x69 => 133, // F13
        0x6B => 134, // F14
        0x71 => 135, // F15
        0x6A => 136, // F16
        0x40 => 137, // F17
        0x4F => 138, // F18
        0x50 => 139, // F19
        0x5A => 140, // F20

        _ => 0, // GHOSTTY_KEY_UNIDENTIFIED
    }
}
