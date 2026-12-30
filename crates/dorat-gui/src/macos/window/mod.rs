//! Native macOS AppKit multi-window shell (`NSApplication` + `NSWindow` + `DoratView`
//! implementing `NSTextInputClient`, keyboard/mouse/scroll/drag/appearance routing,
//! and GCD main-queue event-driven rendering via `MetalRenderer`).

mod delegates;
mod lifecycle;
mod menus;
mod view_input;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use dispatch2::{DispatchQueue, DispatchTime};
use dorat_client::{
    ChromeLayout, ClientRuntime, ClipboardPayload, Endpoint, RectF, WorkspaceMenuEntry,
};
use dorat_core::config::load_config_lenient;
use dorat_core::history_format::{WindowGeometry, save_window_geometry};
use dorat_core::i18n::Language;
use dorat_core::keybindings::KeybindingsConfig;
use dorat_core::power::PowerPolicyState;
use dorat_core::protocol::ClientKind;
use dorat_core::workspace::WorkspaceId;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::AnyThread;
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBitmapImageFileType, NSBitmapImageRep,
    NSBitmapImageRepPropertyKey, NSCursor, NSImage, NSPasteboard, NSPasteboardTypeFileURL,
    NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF, NSScreen, NSWindow,
    NSWindowStyleMask,
};
use objc2_foundation::{
    MainThreadMarker, NSArray, NSData, NSDictionary, NSNumber, NSPoint, NSRange, NSSize, NSString,
    NSURL, NSUserDefaults,
};
use objc2_quartz_core::CALayer;
use crate::coordinator::WindowCoordinator;
use crate::icons_atlas::{app_icon_png_for_workspace, resolve_workspace_app_icon_index};
use crate::macos::metal::MetalRenderer;
use crate::macos::notifications::MacNotificationCenter;
use crate::macos::power::{MacPowerMonitor, read_system_power_snapshot};
use crate::single_instance::{
    SingleInstanceBindError, SingleInstanceCmd, SingleInstanceServer, try_notify_existing_gui,
};
use crate::window_state::MonitorWorkArea;
use crate::{GuiEndpoint, GuiError, GuiLaunchOpts};

use self::delegates::{DoratAppDelegate, DoratWindowDelegate};
use self::lifecycle::{focus_tab_from_notification, handle_power_event, handle_single_instance_cmd};
use self::menus::{DoratMenuHandler, rebuild_native_menus, sync_native_menus_for_active_window};
use self::view_input::DoratView;

pub use self::view_input::{
    MacosTitlebarDoubleClickAction, macos_keycode_to_ghostty_key,
    resolve_macos_titlebar_double_click_action,
};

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
    last_ime_cursor_rect: Option<RectF>,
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
        if entry.window.isMiniaturized()
            || entry
                .window
                .styleMask()
                .contains(NSWindowStyleMask::FullScreen)
        {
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
        if entry.window.isMiniaturized()
            || entry
                .window
                .styleMask()
                .contains(NSWindowStyleMask::FullScreen)
        {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum PasteboardReadMode {
    Drop,
    Paste,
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
) -> Option<ClipboardPayload> {
    // Finder Cmd+C and file drags write `NSPasteboardTypeFileURL` alongside a bare filename
    // `NSPasteboardTypeString`; resolve FileURLs first so Finder file copy/drop stays intact.
    let files = extract_file_urls_from_pasteboard(pb);
    if !files.is_empty() {
        return Some(ClipboardPayload::Files(files));
    }

    match mode {
        PasteboardReadMode::Paste => {
            if let Some(ns_text) = unsafe { pb.stringForType(NSPasteboardTypeString) } {
                let text = ns_text.to_string();
                if !text.is_empty() {
                    return Some(ClipboardPayload::Text(text));
                }
            }
            if let Some(png) = extract_image_png_from_pasteboard(pb) {
                return Some(ClipboardPayload::Png(png));
            }
            None
        }
        PasteboardReadMode::Drop => {
            if let Some(png) = extract_image_png_from_pasteboard(pb) {
                return Some(ClipboardPayload::Png(png));
            }
            if let Some(ns_text) = unsafe { pb.stringForType(NSPasteboardTypeString) } {
                let text = ns_text.to_string();
                if !text.is_empty() {
                    return Some(ClipboardPayload::Text(text));
                }
            }
            None
        }
    }
}

fn macos_pasteboard_has_content() -> bool {
    let pb = NSPasteboard::generalPasteboard();
    let accepted = unsafe {
        NSArray::from_slice(&[
            NSPasteboardTypeFileURL,
            NSPasteboardTypePNG,
            NSPasteboardTypeTIFF,
            NSPasteboardTypeString,
        ])
    };
    if pb.availableTypeFromArray(&accepted).is_none() {
        return false;
    }
    let image_types = unsafe { NSArray::from_slice(&[NSPasteboardTypePNG, NSPasteboardTypeTIFF]) };
    if pb.availableTypeFromArray(&image_types).is_some() {
        return true;
    }
    if !extract_file_urls_from_pasteboard(&pb).is_empty() {
        return true;
    }
    if let Some(ns_text) = unsafe { pb.stringForType(NSPasteboardTypeString) } {
        return ns_text.length() > 0;
    }
    false
}

fn handle_macos_paste(rt: &ClientRuntime, escaped: bool) {
    let pb = NSPasteboard::generalPasteboard();
    let Some(payload) = extract_macos_pasteboard_payload(&pb, PasteboardReadMode::Paste) else {
        return;
    };
    rt.handle_clipboard_paste(payload, escaped);
}
