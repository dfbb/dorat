//! Dynamic native macOS `NSMenu` construction, sync, and `DoratMenuHandler` actions.

use std::collections::HashMap;
use std::sync::Arc;
use dorat_client::{ClientRuntime, WindowCommand, WorkspaceMenuEntry};
use dorat_core::i18n::{Language, StrKey, t};
use dorat_core::keybindings::{KeyActionId, KeybindingsConfig};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSImage, NSMenu, NSMenuItem};
use objc2_foundation::{MainThreadMarker, NSInteger, NSObject, NSObjectProtocol, NSString};

use super::lifecycle::open_new_window;
use super::view_input::key_mods_to_nsevent_flags;
use super::{
    MenuSignature, decode_workspace_menu_icon_image, handle_macos_paste,
    save_all_window_geometries, terminate_application, with_app_state, write_clipboard,
};

// ---------------------------------------------------------------------------
// Dynamic NSMenu Setup (Driven by All 24 Configurable Keybindings)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(super) fn rebuild_native_menus(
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
        t(lang, KeyActionId::SoftResetTerminal.str_key()),
        sel!(softResetTerminal:),
        KeyActionId::SoftResetTerminal,
        keybindings,
        Some(target),
        0,
        true,
        mtm,
    );
    add_bound_menu_item(
        &view_menu,
        t(lang, KeyActionId::HardResetTerminal.str_key()),
        sel!(hardResetTerminal:),
        KeyActionId::HardResetTerminal,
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

pub(super) fn sync_native_menus_for_active_window(mtm: MainThreadMarker, force: bool) {
    sync_native_menus_for_window_opt(None, force, mtm);
}

pub(super) fn rebuild_menus_for_window(window_id: u64, mtm: MainThreadMarker) {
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
// DoratMenuHandler (App / Shell / Edit / View menu actions)
// ---------------------------------------------------------------------------

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "DoratMenuHandler"]
    pub(super) struct DoratMenuHandler;

    unsafe impl NSObjectProtocol for DoratMenuHandler {}

    impl DoratMenuHandler {
        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime() {
                rt.execute_menu_command(WindowCommand::OpenSettings(None));
            }
        }

        /// Cmd+Q: for local sessions opens the 5-second countdown quit prompt (defaulting to
        /// keeping the background server running); for remote sessions quits immediately.
        #[unsafe(method(quitGuiOnly:))]
        fn quit_gui_only(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime() {
                rt.execute_menu_command(WindowCommand::QuitGui);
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
            rt.execute_menu_command(WindowCommand::QuitStopServer);
        }

        #[unsafe(method(newWindow:))]
        fn new_window(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime() {
                rt.execute_menu_command(WindowCommand::NewWindow);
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
            if let Some(rt) = active_runtime() {
                rt.execute_menu_command(WindowCommand::NewTab {
                    source_tab_id: None,
                    custom_title: None,
                    initial_command: None,
                });
            }
        }

        #[unsafe(method(closeActiveTab:))]
        fn close_active_tab(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime() {
                // Safe no-op on 0-tab empty workspace (never closes window).
                rt.execute_menu_command(WindowCommand::CloseTab(None));
            }
        }

        #[unsafe(method(reopenClosedTab:))]
        fn reopen_closed_tab(&self, _sender: Option<&AnyObject>) {
            if let Some(rt) = active_runtime() {
                rt.execute_menu_command(WindowCommand::ReopenClosedTab);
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
                Some((Arc::clone(&entry.runtime), ws_id))
            })
            .flatten();
            if let Some((rt, ws_id)) = target {
                rt.execute_menu_command(WindowCommand::SelectWorkspace(ws_id));
            }
        }

        #[unsafe(method(createWorkspace:))]
        fn create_workspace(&self, _sender: Option<&AnyObject>) {
            let target = with_app_state(|state| {
                let id = state
                    .active_window_id
                    .or_else(|| state.windows.keys().next().copied())?;
                let entry = state.windows.get(&id)?;
                Some(Arc::clone(&entry.runtime))
            })
            .flatten();
            if let Some(rt) = target {
                rt.execute_menu_command(WindowCommand::CreateWorkspace);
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
                handle_macos_paste(&rt, false);
            }
        }

        #[unsafe(method(increaseFontSize:))]
        fn increase_font_size(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::FontSizeIncrease);
        }

        #[unsafe(method(decreaseFontSize:))]
        fn decrease_font_size(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::FontSizeDecrease);
        }

        #[unsafe(method(resetFontSize:))]
        fn reset_font_size(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::FontSizeReset);
        }

        #[unsafe(method(scrollPageUp:))]
        fn scroll_page_up(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::ScrollPageUp);
        }

        #[unsafe(method(scrollPageDown:))]
        fn scroll_page_down(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::ScrollPageDown);
        }

        #[unsafe(method(softResetTerminal:))]
        fn soft_reset_terminal(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::SoftResetTerminal);
        }

        #[unsafe(method(hardResetTerminal:))]
        fn hard_reset_terminal(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::ResetTerminal);
        }

        #[unsafe(method(minimizeWindow:))]
        fn minimize_window(&self, _sender: Option<&AnyObject>) {
            execute_active_menu_command(WindowCommand::MinimizeWindow);
        }
    }
);

impl DoratMenuHandler {
    pub(super) fn new(mtm: MainThreadMarker) -> Retained<Self> {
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

fn execute_active_menu_command(cmd: WindowCommand) {
    let target = with_app_state(|state| {
        let id = state
            .active_window_id
            .or_else(|| state.windows.keys().next().copied())?;
        let entry = state.windows.get(&id)?;
        Some(Arc::clone(&entry.runtime))
    })
    .flatten();
    if let Some(rt) = target {
        rt.execute_menu_command(cmd);
    }
}
