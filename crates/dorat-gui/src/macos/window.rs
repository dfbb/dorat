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
    ChromeLayout, ClientRuntime, Endpoint, HitTarget, KeyDownInput, KeyOutcome, PlatformChrome,
    PopoverAction, RectF, SnappedGrid, TopBarMetrics, ViewportGeometry, WindowCommand,
    WorkspaceMenuEntry,
    min_desktop_window_size,
};
use dorat_core::config::load_config_lenient;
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

use crate::coordinator::{
    FontWorkOutcome, FontWorkPlan, FrameInput, FramePlan, HostEffect, HostEffects,
    LocalEndpointPort, LocalSwitchOutcome, MinWindowSize, PresentOutcome, ScheduledTimer,
    SceneProbe, ThreadedLocalEndpointAdapter, TimerKind, TimerPlan, WindowCoordinator,
};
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
    coord: WindowCoordinator,
    preedit: String,
    marked_selected: NSRange,
    ime_handled_keydown: bool,
    key_text_accumulator: Option<Vec<String>>,
    last_chrome: Option<ChromeLayout>,
    last_snapped_grid: Option<SnappedGrid>,
    last_ime_cursor_rect: Option<RectF>,
    scroll_accum_px: f64,
    drag_tab: Option<(WorkspaceId, TabId)>,
    last_reorder_target: Option<usize>,
    drag_window: Option<(NSPoint, NSPoint)>,
    mouse_in_terminal: bool,
    any_mouse_button_down: bool,
}

impl WindowEntry {
    fn committed_cell_pt_for_min_size(&self) -> (f32, f32) {
        if self.coord.preview_font_family().is_some() {
            self.coord.committed_cell_pt()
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
            keybindings: entry.coord.config().keybindings.clone(),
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
        entry.coord.set_visible(true);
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
        let entry = state.windows.get_mut(&window_id)?;
        let _ = entry.coord.begin_remote_switch();
        Some(Arc::clone(&entry.runtime))
    })
    .flatten();

    if let Some(rt) = runtime {
        rt.switch_to_remote(url, password);
        rebuild_menus_for_window(window_id, mtm);
        sync_application_icon_for_active_window(mtm);
        render_window(window_id, true);
    }
}

fn apply_switch_to_local(window_id: u64, switch_seq: u64) {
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

    let adapter = ThreadedLocalEndpointAdapter::new(starter);
    let spawn_res = adapter.start_local(
        switch_seq,
        state_dir,
        Box::new(move |done_seq, result| {
            DispatchQueue::main().exec_async(move || {
                let mtm = MainThreadMarker::new();
                let outcome = with_app_state(|state| {
                    let entry = state.windows.get_mut(&window_id)?;
                    let outcome = entry.coord.complete_local_switch(done_seq, result);
                    match &outcome {
                        LocalSwitchOutcome::ApplyLocal { endpoint, .. } => {
                            if let Endpoint::Local { state_dir: sd } = endpoint {
                                state.opts.endpoint = GuiEndpoint::Local {
                                    state_dir: sd.clone(),
                                };
                            }
                            state.endpoint = endpoint.clone();
                            state.client_kind = ClientKind::LocalDesktop;
                            Some((Arc::clone(&entry.runtime), outcome))
                        }
                        LocalSwitchOutcome::Failed(_) => {
                            Some((Arc::clone(&entry.runtime), outcome))
                        }
                        LocalSwitchOutcome::Ignored => None,
                    }
                })
                .flatten();

                let Some((rt, outcome)) = outcome else {
                    return;
                };
                match outcome {
                    LocalSwitchOutcome::ApplyLocal { endpoint, effects } => {
                        rt.switch_to_local(endpoint);
                        apply_host_effects_at_depth_0(window_id, effects, mtm);
                        render_window(window_id, true);
                    }
                    LocalSwitchOutcome::Failed(msg) => {
                        let lang = rt.resolved_language();
                        let summary =
                            tf(lang, StrKey::RemoteErrStartLocalFailed, &[("detail", &msg)]);
                        rt.set_remote_connect_error(summary, String::new(), false);
                    }
                    LocalSwitchOutcome::Ignored => {}
                }
            });
        }),
    );

    if let Err(detail) = spawn_res {
        let failed = with_app_state(|state| {
            let entry = state.windows.get_mut(&window_id)?;
            Some(matches!(
                entry
                    .coord
                    .complete_local_switch(switch_seq, Err(detail.clone())),
                LocalSwitchOutcome::Failed(_)
            ))
        })
        .flatten()
        .unwrap_or(false);
        if failed {
            let lang = runtime.resolved_language();
            let summary = tf(
                lang,
                StrKey::RemoteErrStartLocalFailed,
                &[("detail", &detail)],
            );
            runtime.set_remote_connect_error(summary, String::new(), false);
        }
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
    let cell_pt = (metrics.cell_w_pt(), metrics.cell_h_pt());
    let coord = WindowCoordinator::new(PlatformChrome::MacOs, local_config, cell_pt);
    apply_min_window_size(&window, coord.min_window_size(false));

    let delegate = DoratWindowDelegate::new(mtm, window_id);
    window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    window.makeFirstResponder(Some(&view));

    let is_dark = detect_dark_appearance(&view);
    runtime.set_appearance(is_dark);
    runtime.set_power_tier(initial_power_tier);
    runtime.set_ui_font_metrics_table(ui_metrics);

    let bounds = view.bounds();
    let geom = coord.viewport_geometry(
        (bounds.size.width as f32, bounds.size.height as f32),
        cell_pt,
        1.0,
    );
    let vp_pt = geom.terminal_viewport_pt(
        TopBarMetrics::for_ui_font_size(coord.config().ui_font_size, true),
        false,
    );
    runtime.set_viewport_geometry(geom);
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
        coord,
        preedit: String::new(),
        marked_selected: NSRange::new(0, 0),
        ime_handled_keydown: false,
        key_text_accumulator: None,
        last_chrome: None,
        last_snapped_grid: None,
        last_ime_cursor_rect: None,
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
fn schedule_deferred_retry(window_id: u64, wake_pending: Arc<AtomicBool>) {
    let when = DispatchTime::NOW.time(DEFERRED_RETRY_NS);
    if DispatchQueue::main()
        .after(when, move || {
            let should_wake = with_app_state(|state| {
                let Some(e) = state.windows.get_mut(&window_id) else {
                    return false;
                };
                e.coord.on_timer(TimerKind::DeferredRetry, None, None)
            })
            .unwrap_or(false);
            if should_wake && !wake_pending.swap(true, Ordering::SeqCst) {
                process_window_wake(window_id);
            }
        })
        .is_err()
    {
        with_app_state(|state| {
            if let Some(e) = state.windows.get_mut(&window_id) {
                let _ = e.coord.on_timer(TimerKind::DeferredRetry, None, None);
            }
        });
    }
}

/// Schedules a single coalesced one-shot main-queue wakeup for DEC Mode 2026 Synchronized Output
/// hold expiration (clamped to `1ms..=160ms`).
fn schedule_sync_hold_wake(window_id: u64, wake_pending: Arc<AtomicBool>, deadline: Instant) {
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
                e.coord.on_timer(TimerKind::SyncHold, None, None)
            })
            .unwrap_or(false);
            if should_wake && !wake_pending.swap(true, Ordering::SeqCst) {
                process_window_wake(window_id);
            }
        })
        .is_err()
    {
        with_app_state(|state| {
            if let Some(e) = state.windows.get_mut(&window_id) {
                let _ = e.coord.on_timer(TimerKind::SyncHold, None, None);
            }
        });
    }
}

/// Schedules a coalesced one-shot main-queue wakeup for animated tab status icons or active
/// modal countdowns (`ConfirmQuit`).
fn schedule_status_anim_wake(
    window_id: u64,
    wake_pending: Arc<AtomicBool>,
    timer: ScheduledTimer,
) {
    let delay_ms = timer
        .deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .clamp(1, 1000) as i64;
    let seq = timer.seq;
    let when = DispatchTime::NOW.time(delay_ms * 1_000_000);
    let _ = DispatchQueue::main().after(when, move || {
        let should_wake = with_app_state(|state| {
            let Some(e) = state.windows.get_mut(&window_id) else {
                return false;
            };
            let anim = e.runtime.next_animation_delay_ms();
            let modal = e.runtime.next_modal_timer_delay_ms();
            e.coord.on_timer(TimerKind::StatusAnim { seq }, anim, modal)
        })
        .unwrap_or(false);
        if should_wake && !wake_pending.swap(true, Ordering::SeqCst) {
            process_window_wake(window_id);
        }
    });
}

fn reconcile_status_anim_wake(entry: &mut WindowEntry, now: Instant) {
    let mut timers = TimerPlan::default();
    let anim = entry.runtime.next_animation_delay_ms_at(now);
    let modal = entry.runtime.next_modal_timer_delay_ms_at(now);
    entry
        .coord
        .reconcile_status_anim_timer(now, anim, modal, &mut timers);
    if let Some(timer) = timers.status_anim {
        schedule_status_anim_wake(entry.id, Arc::clone(&entry.wake_pending), timer);
    }
}

/// Schedules a coalesced one-shot wakeup for continuous frame pacing in `Reduced`/`Saver` tiers.
fn schedule_frame_pace_wake(
    window_id: u64,
    wake_pending: Arc<AtomicBool>,
    timer: ScheduledTimer,
) {
    let delay_ns = timer
        .deadline
        .saturating_duration_since(Instant::now())
        .as_nanos()
        .clamp(1_000_000, 100_000_000) as i64;
    let seq = timer.seq;
    let when = DispatchTime::NOW.time(delay_ns);
    let _ = DispatchQueue::main().after(when, move || {
        let should_wake = with_app_state(|state| {
            let Some(e) = state.windows.get_mut(&window_id) else {
                return false;
            };
            e.coord.on_timer(TimerKind::FramePace { seq }, None, None)
        })
        .unwrap_or(false);
        if should_wake && !wake_pending.swap(true, Ordering::SeqCst) {
            process_window_wake(window_id);
        }
    });
}

fn apply_timer_plan(window_id: u64, wake_pending: &Arc<AtomicBool>, timers: TimerPlan) {
    if let Some(timer) = timers.frame_pace {
        schedule_frame_pace_wake(window_id, Arc::clone(wake_pending), timer);
    }
    if let Some(deadline) = timers.sync_hold_deadline {
        schedule_sync_hold_wake(window_id, Arc::clone(wake_pending), deadline);
    }
    if let Some(timer) = timers.status_anim {
        schedule_status_anim_wake(window_id, Arc::clone(wake_pending), timer);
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
        entry.coord.set_visible(true);
        entry.coord.request_bypass_frame_pace();
        let geom = entry_viewport_geometry(entry);
        Some((entry.window.clone(), Arc::clone(&entry.runtime), geom))
    })
    .flatten();

    if let Some((window, rt, geom)) = target {
        if window.isMiniaturized() {
            window.deminiaturize(None);
        }
        window.makeKeyAndOrderFront(None);
        if let Some(mtm) = MainThreadMarker::new() {
            let app = NSApplication::sharedApplication(mtm);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
        }
        rt.set_viewport_geometry(geom);
        rt.handle_hit_target(HitTarget::Tab(tab_id));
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
fn apply_min_window_size(window: &NSWindow, min: MinWindowSize) {
    let min_w = f64::from(min.min_w_pt.ceil());
    let min_h = f64::from(min.min_h_pt.ceil());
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

fn apply_host_effects_at_depth_0(
    window_id: u64,
    effects: HostEffects,
    mtm: Option<MainThreadMarker>,
) {
    for effect in effects {
        match effect {
            HostEffect::ApplyMinWindowSize(min) => {
                let win = with_app_state(|state| {
                    state.windows.get(&window_id).map(|e| e.window.clone())
                })
                .flatten();
                if let Some(window) = win {
                    apply_min_window_size(&window, min);
                }
            }
            HostEffect::ApplyWindowOpacity(opacity) => {
                let target = with_app_state(|state| {
                    state
                        .windows
                        .get(&window_id)
                        .map(|e| (e.window.clone(), e.layer.clone()))
                })
                .flatten();
                if let Some((window, layer)) = target {
                    apply_window_opacity(&window, opacity);
                    layer.setOpaque(opacity >= 0.999);
                }
            }
            HostEffect::ApplyDwmDarkMode => {}
            HostEffect::SyncViewportResize { has_exit_banner } => {
                with_app_state(|state| {
                    if let Some(entry) = state.windows.get(&window_id)
                        && entry.coord.preview_font_family().is_none()
                    {
                        let geom = entry_viewport_geometry(entry);
                        let vp = geom.terminal_viewport_pt(
                            TopBarMetrics::for_ui_font_size(
                                entry.coord.config().ui_font_size,
                                true,
                            ),
                            has_exit_banner,
                        );
                        entry.runtime.set_viewport_geometry(geom);
                        entry.runtime.on_window_resize(vp, geom.cell_size_pt);
                    }
                });
            }
            HostEffect::CopyClipboard(text) => write_clipboard(&text),
            HostEffect::Notify {
                tab_id,
                title,
                subtitle,
                body,
                slot_id,
            } => {
                if let Some(mtm) = mtm {
                    with_app_state(|state| {
                        if let Some(center) = state.notification_center.as_ref() {
                            center.deliver(
                                mtm,
                                &tab_id,
                                &title,
                                subtitle.as_deref(),
                                &body,
                                slot_id.as_deref(),
                            );
                        }
                    });
                }
            }
            HostEffect::WithdrawNotifications(slot_ids) => {
                with_app_state(|state| {
                    if let Some(center) = state.notification_center.as_ref() {
                        center.withdraw(&slot_ids);
                    }
                });
            }
            HostEffect::Bell => NSBeep(),
            HostEffect::OpenConfigFile(path) => match Command::new("/usr/bin/open")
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
            },
            HostEffect::OpenExternalUrl(url) => {
                if let Err(e) = open_external_url(&url) {
                    tracing::warn!(error = %e, url = %url, "failed to open external URL");
                }
            }
            HostEffect::OpenLocalPath(path) => {
                if let Err(err) = open_local_path(&path) {
                    tracing::warn!(path = %path.display(), error = %err, "failed to open local path");
                }
            }
            HostEffect::RequestFontList => fulfill_font_list_request(window_id),
            HostEffect::RequestAllFontList => fulfill_all_font_list_request(window_id),
            HostEffect::SetCursorHand(hand) => {
                let cursor_target = with_app_state(|state| {
                    let entry = state.windows.get_mut(&window_id)?;
                    let changed = entry.coord.set_hand_cursor_active(hand);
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
            HostEffect::ParkRemoteTransport => {
                if let Some(rt) =
                    with_app_state(|s| s.windows.get(&window_id).map(|e| Arc::clone(&e.runtime)))
                        .flatten()
                {
                    rt.park_remote();
                }
            }
            HostEffect::SwitchToRemote { url, password } => {
                if let Some(mtm) = mtm {
                    apply_switch_to_remote(window_id, url, password, mtm);
                }
            }
            HostEffect::SwitchToLocal { switch_seq } => {
                apply_switch_to_local(window_id, switch_seq);
            }
            HostEffect::RebuildNativeMenus => {
                if let Some(mtm) = mtm {
                    rebuild_menus_for_window(window_id, mtm);
                }
            }
            HostEffect::OpenNewWindow => {
                if let Some(mtm) = mtm
                    && let Err(e) = open_new_window(mtm)
                {
                    tracing::error!(error = %e, "failed to open new window");
                }
            }
            HostEffect::MinimizeWindow => {
                if let Some(mtm) = mtm {
                    sync_application_icon_for_active_window(mtm);
                }
                let win =
                    with_app_state(|s| s.windows.get(&window_id).map(|e| e.window.clone()))
                        .flatten();
                if let Some(w) = win {
                    w.miniaturize(None);
                }
            }
            HostEffect::CloseWindow => {
                save_window_geometry_now(window_id);
                let win =
                    with_app_state(|s| s.windows.get(&window_id).map(|e| e.window.clone()))
                        .flatten();
                if let Some(w) = win {
                    w.performClose(None);
                }
            }
            HostEffect::QuitApp => {
                if let Some(mtm) = mtm {
                    save_all_window_geometries();
                    terminate_application(mtm);
                }
            }
            HostEffect::SyncAppIcon => {
                if let Some(mtm) = mtm {
                    sync_application_icon_for_active_window(mtm);
                }
            }
        }
    }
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
        let (wake_wanted, became_visible) =
            entry.coord.on_visibility_change(visible, force_repaint);
        let wake = wake_wanted && !entry.wake_pending.swap(true, Ordering::SeqCst);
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
        let family = entry.coord.effective_font_family().to_string();
        let font_size = entry.coord.config().font_size;
        let ui_font_size = entry.coord.config().ui_font_size;
        if let Err(e) = entry.renderer.rebuild_font(&family, font_size, new_scale) {
            tracing::warn!(error = %e, "failed to rebuild font atlas on DPI change");
            return None;
        }
        let ui_family = entry.coord.effective_ui_font_family().to_string();
        let ui_metrics_update =
            match entry.renderer.rebuild_ui_font(&ui_family, ui_font_size, new_scale) {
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
        entry.coord.mark_needs_surface_repaint();
        if entry.coord.preview_font_family().is_some() {
            entry.coord.set_preview_resized_dirty(true);
        } else {
            let metrics = entry.renderer.font_metrics();
            entry
                .coord
                .set_committed_cell_pt((metrics.cell_w_pt(), metrics.cell_h_pt()));
        }
        let has_exit_banner = entry_has_exit_banner(entry);
        let effects = entry.coord.reconcile_viewport(has_exit_banner);
        Some((effects, ui_metrics_update))
    })
    .flatten();

    if let Some((effects, ui_metrics_update)) = resize_info {
        if let Some((rt, ui_m)) = ui_metrics_update {
            rt.set_ui_font_metrics_table(ui_m);
        }
        apply_host_effects_at_depth_0(wid, effects, None);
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
    let plan = with_app_state(|state| {
        let entry = state.windows.get_mut(&window_id)?;
        entry.wake_pending.store(false, Ordering::SeqCst);
        let actions = entry.runtime.poll_actions();
        let m = entry.renderer.font_metrics();
        Some(entry.coord.plan_wake(actions, (m.cell_w_pt(), m.cell_h_pt())))
    })
    .flatten();

    let Some(plan) = plan else {
        return;
    };

    apply_host_effects_at_depth_0(window_id, plan.pre_effects, Some(mtm));

    if let Some(font_work) = plan.font_work {
        execute_font_work(window_id, font_work, mtm);
    }

    apply_host_effects_at_depth_0(window_id, plan.post_effects, Some(mtm));
    if plan.exits {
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
fn execute_font_work(window_id: u64, plan: FontWorkPlan, mtm: MainThreadMarker) {
    let commit_out = with_app_state(|state| {
        let entry = state.windows.get_mut(&window_id)?;
        let scale = (entry.window.backingScaleFactor() as f32).max(1.0);

        let mut outcome = FontWorkOutcome::default();
        let ui_metrics_update = if let Some(ref ui_req) = plan.ui_font {
            match entry
                .renderer
                .rebuild_ui_font(&ui_req.family, ui_req.size_pt, scale)
            {
                Ok(()) => {
                    let ui_m = entry.renderer.ui_font_advance_metrics();
                    Some((Arc::clone(&entry.runtime), ui_m))
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        font = %ui_req.family,
                        "failed to rebuild CoreText UI font atlas"
                    );
                    None
                }
            }
        } else {
            None
        };

        if let Some(ref term_req) = plan.terminal_font {
            match entry
                .renderer
                .rebuild_font(&term_req.family, term_req.size_pt, scale)
            {
                Ok(()) => {
                    let m = entry.renderer.font_metrics();
                    outcome.terminal_cell_pt = Some((m.cell_w_pt(), m.cell_h_pt()));
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        font = %term_req.family,
                        "failed to rebuild CoreText font atlas"
                    );
                }
            }
        } else if plan.had_preview_resize && entry.coord.preview_font_family().is_none() {
            let m = entry.renderer.font_metrics();
            outcome.terminal_cell_pt = Some((m.cell_w_pt(), m.cell_h_pt()));
        }

        let has_exit_banner = entry_has_exit_banner(entry);
        let mut effects = HostEffects::new();
        entry
            .coord
            .commit_font_work(&plan, outcome, has_exit_banner, &mut effects);

        if plan.power_mode_changed {
            let power_mode = entry.coord.config().power_saving_mode;
            if state.power_policy.mode() != power_mode {
                let now = Instant::now();
                let upd = state.power_policy.set_mode(power_mode);
                apply_power_policy_update_locked(state, upd, now);
            }
        }

        Some((ui_metrics_update, effects))
    })
    .flatten();

    if let Some((ui_metrics_update, effects)) = commit_out {
        if let Some((rt, ui_m)) = ui_metrics_update {
            rt.set_ui_font_metrics_table(ui_m);
        }
        apply_host_effects_at_depth_0(window_id, effects, Some(mtm));
    }
}

fn render_window(window_id: u64, force: bool) {
    let plan_out = with_app_state(|state| {
        let entry = state.windows.get_mut(&window_id)?;
        let gpu_error_repaint = entry.renderer.take_gpu_error_repaint();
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
        let render_key = entry.runtime.make_render_key_at(
            PlatformChrome::MacOs,
            win_w,
            win_h,
            dpi_scale,
            cell_w_pt,
            cell_h_pt,
            preedit,
            now,
        );
        let input = FrameInput {
            win_size_pt: (win_w, win_h),
            cell_size_pt: (cell_w_pt, cell_h_pt),
            dpi_scale,
            dirty_gen: entry.runtime.dirty_gen(),
            render_key,
            force,
            gpu_error_repaint,
            min_frame_interval_ms: entry.runtime.power_tier().targets().min_frame_interval_ms,
            anim_delay_ms: entry.runtime.next_animation_delay_ms_at(now),
            modal_timer_delay_ms: entry.runtime.next_modal_timer_delay_ms_at(now),
        };
        let submitted_gen = entry.coord.submitted_gen();
        let submitted_key = entry.coord.submitted_key().cloned();
        let runtime = Arc::clone(&entry.runtime);

        let frame_plan = entry.coord.plan_frame(input, now, |force_prepare, is_retry| {
            let probe_now = if is_retry { Instant::now() } else { now };
            match runtime.prepare_scene_at(
                PlatformChrome::MacOs,
                win_w,
                win_h,
                dpi_scale,
                cell_w_pt,
                cell_h_pt,
                preedit,
                submitted_gen,
                submitted_key.as_ref(),
                force_prepare,
                probe_now,
            ) {
                Some(p) => SceneProbe::Ready {
                    dirty_gen: p.dirty_gen,
                    key: p.key,
                    has_exit_banner: p.scene.chrome.exit_banner.is_some(),
                    scene: p.scene,
                },
                None => {
                    if !is_retry
                        && let Some(deadline) = runtime.sync_hold_deadline_at(probe_now)
                    {
                        SceneProbe::HeldUntil(deadline)
                    } else {
                        SceneProbe::Empty
                    }
                }
            }
        });

        match frame_plan {
            FramePlan::Skip(mut timers) => {
                if timers.tick_modal_timers {
                    entry.runtime.tick_modal_timers_at(now);
                    let anim = entry.runtime.next_animation_delay_ms_at(now);
                    let modal = entry.runtime.next_modal_timer_delay_ms_at(now);
                    entry
                        .coord
                        .reconcile_status_anim_timer(now, anim, modal, &mut timers);
                }
                Some((
                    Arc::clone(&entry.wake_pending),
                    timers,
                    false,
                    HostEffects::new(),
                    false,
                ))
            }
            FramePlan::Present { ticket, scene } => {
                // Read explicit logical-pt IME candidate rect directly from SceneFrame
                // (covers topbar InlineTabRename, modal fields, and terminal cursor).
                entry.last_ime_cursor_rect = scene.ime_cursor_rect;
                entry.last_chrome = Some(scene.chrome.clone());
                entry.last_snapped_grid = Some(scene.terminal_snapped_grid);

                let opaque = entry.coord.config().opacity >= 0.999;
                let deferred_wake = make_window_waker(entry.id, Arc::clone(&entry.wake_pending));
                let outcome = match entry
                    .renderer
                    .render_to_layer(&scene, &entry.layer, opaque, Some(deferred_wake))
                {
                    Ok(true) => PresentOutcome::Presented,
                    Ok(false) => PresentOutcome::DeferredBusy,
                    Err(e) => {
                        tracing::warn!(error = %e, "Metal render_to_layer failed");
                        PresentOutcome::DeferredBusy
                    }
                };
                let commit_now = Instant::now();
                let anim = entry.runtime.next_animation_delay_ms_at(commit_now);
                let modal = entry.runtime.next_modal_timer_delay_ms_at(commit_now);
                let committed = entry
                    .coord
                    .commit_frame(ticket, outcome, commit_now, anim, modal);
                Some((
                    Arc::clone(&entry.wake_pending),
                    committed.timers,
                    committed.schedule_deferred_retry,
                    committed.host_effects,
                    true,
                ))
            }
        }
    })
    .flatten();

    if let Some((wake_pending, timers, deferred_retry, host_effects, did_present_attempt)) =
        plan_out
    {
        apply_timer_plan(window_id, &wake_pending, timers);
        if deferred_retry {
            schedule_deferred_retry(window_id, wake_pending);
        }
        apply_host_effects_at_depth_0(window_id, host_effects, MainThreadMarker::new());
        if did_present_attempt && let Some(mtm) = MainThreadMarker::new() {
            sync_application_icon_for_active_window(mtm);
        }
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
                entry.coord.set_visible(true);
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
                rt.execute(WindowCommand::QuitGui);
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
                rt.execute(WindowCommand::OpenSettings(None));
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
                rt.execute(WindowCommand::QuitGui);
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
            rt.execute(WindowCommand::QuitStopServer);
        }

        #[unsafe(method(newWindow:))]
        fn new_window(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime() {
                if !rt.is_recording_shortcut() && !rt.has_open_modal() {
                    rt.execute(WindowCommand::NewWindow);
                }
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
                rt.execute(WindowCommand::NewTab {
                    source_tab_id: None,
                    custom_title: None,
                    initial_command: None,
                });
            }
        }

        #[unsafe(method(closeActiveTab:))]
        fn close_active_tab(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime()
                && !rt.is_recording_shortcut()
                && !rt.has_open_modal()
            {
                // Safe no-op on 0-tab empty workspace (never closes window).
                rt.execute(WindowCommand::CloseTab(None));
            }
        }

        #[unsafe(method(reopenClosedTab:))]
        fn reopen_closed_tab(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime()
                && !rt.is_recording_shortcut()
                && !rt.has_open_modal()
            {
                rt.execute(WindowCommand::ReopenClosedTab);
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
                let geom = entry_viewport_geometry(entry);
                Some((Arc::clone(&entry.runtime), ws_id, geom))
            })
            .flatten();
            if let Some((rt, ws_id, geom)) = target {
                rt.set_viewport_geometry(geom);
                rt.execute(WindowCommand::SelectWorkspace(ws_id));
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
                let geom = entry_viewport_geometry(entry);
                Some((Arc::clone(&entry.runtime), geom))
            })
            .flatten();
            if let Some((rt, geom)) = target {
                rt.set_viewport_geometry(geom);
                rt.execute(WindowCommand::CreateWorkspace);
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
            execute_active_menu_command(WindowCommand::FontSizeIncrease, true);
        }

        #[unsafe(method(decreaseFontSize:))]
        fn decrease_font_size(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::FontSizeDecrease, true);
        }

        #[unsafe(method(resetFontSize:))]
        fn reset_font_size(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::FontSizeReset, true);
        }

        #[unsafe(method(scrollPageUp:))]
        fn scroll_page_up(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::ScrollPageUp, false);
        }

        #[unsafe(method(scrollPageDown:))]
        fn scroll_page_down(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::ScrollPageDown, false);
        }

        #[unsafe(method(resetTerminal:))]
        fn reset_terminal(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::ResetTerminal, false);
        }

        #[unsafe(method(minimizeWindow:))]
        fn minimize_window(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::MinimizeWindow, false);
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

fn execute_active_menu_command(cmd: WindowCommand, sync_geom: bool) {
    let target = with_app_state(|state| {
        let id = state
            .active_window_id
            .or_else(|| state.windows.keys().next().copied())?;
        let entry = state.windows.get(&id)?;
        if entry.runtime.is_recording_shortcut() || entry.runtime.has_open_modal() {
            return None;
        }
        let geom = sync_geom.then(|| entry_viewport_geometry(entry));
        Some((Arc::clone(&entry.runtime), geom))
    })
    .flatten();
    if let Some((rt, geom)) = target {
        if let Some(geom) = geom {
            rt.set_viewport_geometry(geom);
        }
        rt.execute(cmd);
    }
}

fn entry_viewport_geometry(entry: &WindowEntry) -> ViewportGeometry {
    let bounds = entry.view.bounds();
    let m = entry.renderer.font_metrics();
    ViewportGeometry {
        window_size_pt: (bounds.size.width as f32, bounds.size.height as f32),
        cell_size_pt: (m.cell_w_pt(), m.cell_h_pt()),
        dpi_scale: 1.0,
    }
}

fn entry_viewport_and_cell(entry: &WindowEntry) -> ((f32, f32), (f32, f32)) {
    let geom = entry_viewport_geometry(entry);
    let vp = geom.terminal_viewport_pt(
        TopBarMetrics::for_ui_font_size(entry.coord.config().ui_font_size, true),
        entry_has_exit_banner(entry),
    );
    (vp, geom.cell_size_pt)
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
            let effects = with_app_state(|state| {
                state.active_window_id = Some(wid);
                let entry = state.windows.get_mut(&wid)?;
                if compute_window_visible(&entry.window) {
                    entry.coord.set_visible(true);
                }
                let (sync_geom, effects) = entry.coord.on_focus_change(true);
                let mut geom = entry_viewport_geometry(entry);
                let cell = entry.committed_cell_pt_for_min_size();
                geom.cell_size_pt = cell;
                let vp = geom.terminal_viewport_pt(
                    TopBarMetrics::for_ui_font_size(entry.coord.config().ui_font_size, true),
                    entry_has_exit_banner(entry),
                );
                if sync_geom {
                    entry.runtime.set_viewport_geometry(geom);
                }
                entry.runtime.on_focus_change(true, vp, cell);
                Some(effects)
            })
            .flatten()
            .unwrap_or_default();
            apply_host_effects_at_depth_0(wid, effects, MainThreadMarker::new());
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
                let was_hand = entry.coord.hand_cursor_active();
                let (sync_geom, _effects) = entry.coord.on_focus_change(false);
                let mut geom = entry_viewport_geometry(entry);
                let cell = entry.committed_cell_pt_for_min_size();
                geom.cell_size_pt = cell;
                let vp = geom.terminal_viewport_pt(
                    TopBarMetrics::for_ui_font_size(entry.coord.config().ui_font_size, true),
                    entry_has_exit_banner(entry),
                );
                if sync_geom {
                    entry.runtime.set_viewport_geometry(geom);
                }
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
                if let Some(entry) = state.windows.get_mut(&wid)
                    && entry.coord.on_host_resize()
                {
                    let geom = entry_viewport_geometry(entry);
                    let vp = geom.terminal_viewport_pt(
                        TopBarMetrics::for_ui_font_size(entry.coord.config().ui_font_size, true),
                        entry_has_exit_banner(entry),
                    );
                    entry.runtime.set_viewport_geometry(geom);
                    entry.runtime.on_window_resize(vp, geom.cell_size_pt);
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
                    entry.coord.set_visible(false);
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
                entry.coord.set_visible(true);
                Some(Arc::clone(&entry.runtime))
            })
            .flatten();
            if let Some(rt) = prompt_rt {
                rt.execute(WindowCommand::QuitGui);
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
            let hand = with_app_state(|s| {
                s.windows
                    .get(&wid)
                    .is_some_and(|e| e.coord.hand_cursor_active())
            })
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
            let hand = with_app_state(|s| {
                s.windows
                    .get(&wid)
                    .is_some_and(|e| e.coord.hand_cursor_active())
            })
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
                e.coord.request_bypass_frame_pace();
                Some(Arc::clone(&e.runtime))
            })
            .flatten();
            let Some(rt) = rt else {
                return false;
            };

            // Let bare / shift-only keys (e.g. Escape/Return during CJK IME composition) flow
            // through `keyDown:` -> `interpretKeyEvents:` unless a shortcut recorder is active.
            if !key_mods.super_key && !key_mods.ctrl && !key_mods.alt {
                if rt.is_recording_shortcut() {
                    discard_ime_marked_text(wid, self);
                    let outcome = rt.handle_key_down(KeyDownInput {
                        mods: key_mods,
                        key: key_code,
                        is_macos: true,
                        has_marked_text: false,
                        key_input: None,
                    });
                    return outcome == KeyOutcome::Consumed;
                }
                return false;
            }

            let has_marked = with_app_state(|s| {
                s.windows
                    .get(&wid)
                    .is_some_and(|e| !e.preedit.is_empty())
            })
            .unwrap_or(false);

            let sigint_key_input = if key_mods == KeyMods::CTRL && key_code == KeyCode::Char('c') {
                let mods = nsevent_mods_to_ghostty(flags);
                let ghostty_key = macos_keycode_to_ghostty_key(event.keyCode());
                Some(build_key_input(event, KeyAction::Press, ghostty_key, mods))
            } else {
                None
            };

            // Single-lock dispatch collapsing shortcut recording, text-field capture, modal/menu
            // routing, keybinding matching, copy handling, and bare Ctrl+C SIGINT fallback.
            match rt.handle_key_down(KeyDownInput {
                mods: key_mods,
                key: key_code,
                is_macos: true,
                has_marked_text: has_marked,
                key_input: sigint_key_input,
            }) {
                KeyOutcome::RequestPaste { text_only } => {
                    discard_ime_marked_text(wid, self);
                    if text_only {
                        if let Some(text) = read_clipboard() {
                            let _ = rt.handle_paste_text(&text);
                        }
                    } else {
                        handle_macos_paste(&rt);
                    }
                    true
                }
                KeyOutcome::Consumed => {
                    discard_ime_marked_text(wid, self);
                    true
                }
                KeyOutcome::TextInput | KeyOutcome::PassThrough => false,
            }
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
                e.coord.request_bypass_frame_pace();
                Some((Arc::clone(&e.runtime), !e.preedit.is_empty()))
            })
            .flatten() else {
                return;
            };

            let has_ctrl_or_cmd = flags.contains(NSEventModifierFlags::Control)
                || flags.contains(NSEventModifierFlags::Command);
            let is_functional = is_non_ime_functional_key(ghostty_key);

            // Single-lock dispatch collapsing shortcut recording, text-field capture, modal/menu
            // routing, keybinding matching, copy handling, and direct PTY key encoding.
            if let Some(kc) = mapped_key {
                let key_input = if !has_marked && (has_ctrl_or_cmd || is_functional) {
                    Some(build_key_input(event, action, ghostty_key, mods))
                } else {
                    None
                };
                match rt.handle_key_down(KeyDownInput {
                    mods: key_mods,
                    key: kc,
                    is_macos: true,
                    has_marked_text: has_marked,
                    key_input,
                }) {
                    KeyOutcome::Consumed => return,
                    KeyOutcome::RequestPaste { text_only } => {
                        if text_only {
                            if let Some(text) = read_clipboard() {
                                let _ = rt.handle_paste_text(&text);
                            }
                        } else {
                            handle_macos_paste(&rt);
                        }
                        return;
                    }
                    KeyOutcome::TextInput => {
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
                        } else if !handled && !has_marked && !marked_after {
                            let _ = rt.handle_key_down(KeyDownInput {
                                mods: key_mods,
                                key: kc,
                                is_macos: true,
                                has_marked_text: false,
                                key_input: None,
                            });
                        }
                        render_window(wid, false);
                        return;
                    }
                    KeyOutcome::PassThrough => {}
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
                entry.coord.request_bypass_frame_pace();
                entry.any_mouse_button_down = true;
                entry.drag_tab = None;
                entry.drag_window = None;
                entry.mouse_in_terminal = false;

                let (_vp_size, cell_pt) = entry_viewport_and_cell(entry);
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
                            .set_viewport_geometry(entry_viewport_geometry(entry));
                        entry.runtime.handle_hit_target(HitTarget::WindowDrag);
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
                                .set_viewport_geometry(entry_viewport_geometry(entry));
                            entry.runtime.handle_hit_target(HitTarget::Terminal);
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
                            entry
                                .runtime
                                .set_viewport_geometry(entry_viewport_geometry(entry));
                            entry.runtime.handle_hit_target(HitTarget::Tab(tab_id));
                        }
                        None
                    }
                    HitTarget::NewTabButton => {
                        entry
                            .runtime
                            .set_viewport_geometry(entry_viewport_geometry(entry));
                        entry.runtime.begin_new_tab_press();
                        reconcile_status_anim_wake(entry, Instant::now());
                        None
                    }
                    HitTarget::EmptyStateNewTab => {
                        entry
                            .runtime
                            .set_viewport_geometry(entry_viewport_geometry(entry));
                        entry.runtime.handle_hit_target(HitTarget::EmptyStateNewTab);
                        None
                    }
                    HitTarget::PopoverItem(PopoverAction::SelectWorkspace(ws_id)) => {
                        entry
                            .runtime
                            .set_viewport_geometry(entry_viewport_geometry(entry));
                        entry.runtime.handle_hit_target(HitTarget::PopoverItem(
                            PopoverAction::SelectWorkspace(ws_id),
                        ));
                        None
                    }
                    HitTarget::PopoverItem(PopoverAction::CreateWorkspace) => {
                        entry
                            .runtime
                            .set_viewport_geometry(entry_viewport_geometry(entry));
                        entry
                            .runtime
                            .handle_hit_target(HitTarget::PopoverItem(PopoverAction::CreateWorkspace));
                        None
                    }
                    other => {
                        entry
                            .runtime
                            .set_viewport_geometry(entry_viewport_geometry(entry));
                        entry.runtime.handle_hit_target(other);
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
                Some(entry.coord.hand_cursor_active())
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
                let was_hand = entry.coord.set_hand_cursor_active(false);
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
                if entry.coord.config().smooth_scroll
                    && !entry.runtime.is_active_mouse_or_alt_screen()
                {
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
                entry.coord.request_bypass_frame_pace();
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
                entry.coord.request_bypass_frame_pace();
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
                entry.coord.request_bypass_frame_pace();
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
                        TopBarMetrics::for_ui_font_size(entry.coord.config().ui_font_size, true)
                            .height_pt;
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
                entry.coord.request_bypass_frame_pace();
                entry.drag_tab = None;
                entry.last_reorder_target = None;
                entry.drag_window = None;
                entry.any_mouse_button_down = false;
                entry.mouse_in_terminal = false;
            } else if action == MouseAction::Press {
                entry.coord.request_bypass_frame_pace();
                entry.any_mouse_button_down = button_down_state;
            }

            let (_vp_size, cell_pt) = entry_viewport_and_cell(entry);
            let Some(chrome) = &entry.last_chrome else {
                return;
            };
            if action == MouseAction::Release
                && button == Some(MouseButton::Left)
                && entry.runtime.has_active_new_tab_press()
            {
                let release_hit = chrome.hit_test(x, y);
                entry
                    .runtime
                    .set_viewport_geometry(entry_viewport_geometry(entry));
                entry.runtime.end_new_tab_press(release_hit);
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
                        entry
                            .runtime
                            .set_viewport_geometry(entry_viewport_geometry(entry));
                        entry
                            .runtime
                            .handle_hit_target(HitTarget::ContextMenuBackdrop);
                        if button != Some(MouseButton::Right) || !vp.contains(x, y) {
                            return;
                        }
                    } else if hit != HitTarget::Terminal {
                        return;
                    } else if chrome.popover.is_some() || chrome.inline_tab_rename.is_some() {
                        entry
                            .runtime
                            .set_viewport_geometry(entry_viewport_geometry(entry));
                        entry.runtime.handle_hit_target(HitTarget::Terminal);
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
