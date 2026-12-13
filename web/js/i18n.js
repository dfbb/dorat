/**
 * Built-in 9-language i18n engine for the embedded dorat Web UI.
 *
 * ESM module imported directly by app.js and keypad.js.
 * Keeps `currentLang = "en"` at module load so Node unit tests on non-English
 * hosts stay deterministic; browser locale auto-detection runs inside initApp().
 */

export const SUPPORTED_LANGUAGES = Object.freeze([
    "zh-CN",
    "zh-TW",
    "ja",
    "ko",
    "en",
    "fr",
    "de",
    "es",
    "ru",
]);

const SUPPORTED_SET = new Set(SUPPORTED_LANGUAGES);

export const TRANSLATIONS = {
    en: {
        // Common actions & labels
        "common.cancel": "Cancel",
        "common.create": "Create",
        "common.send": "Send",
        "common.save": "Save",
        "common.delete": "Delete",
        "common.ok": "OK",
        "common.done": "Done",
        "common.notice": "Notice",

        // Login & authentication
        "login.card_aria": "dorat remote login",
        "login.subtitle": "Enter your remote password to attach to host sessions.",
        "login.password_label": "Remote Password",
        "login.password_placeholder": "Password",
        "login.connect": "Connect",
        "login.auth_failed": "Authentication failed",
        "login.failed": "Login failed",
        "login.failed_status": "Login failed ({status})",
        "login.status_check_failed": "Status check failed ({status})",
        "login.logout_failed": "Logout failed ({status})",
        "login.invalid_password": "Invalid password.",
        "login.too_many_attempts": "Too many attempts. Try again in {sec}s.",
        "login.rate_limited_suffix": "{message}. Try again in {sec}s.",
        "login.session_expired": "Session expired. Please log in again.",
        "login.unreachable": "Unable to reach host server.",

        // Remote host shutdown & credential revocation
        "remote.server_stopped":
            "The remote host stopped the dorat server. All remote tabs have been closed.",
        "remote.disabled":
            "The remote host turned off Remote Access. All remote tabs have been closed.",
        "remote.credentials_revoked":
            "Remote credentials are no longer valid (password changed). Please log in again.",

        // Topbar
        "topbar.workspaces": "Workspaces",
        "topbar.tabs_aria": "Tabs",
        "topbar.new_tab": "New Tab",
        "topbar.font_decrease": "Decrease font size",
        "topbar.font_increase": "Increase font size",
        "topbar.fit": "Fit",
        "topbar.fit_title": "Fit server PTY grid to current viewport",
        "topbar.fit_title_with_size": "Fit server PTY to viewport (current {cols}×{rows} @ {pct}%)",
        "topbar.settings": "Settings",
        "topbar.logout": "Log out",

        // Connection status
        "status.title_default": "Connection status (click to reconnect)",
        "status.aria_disconnected": "Status: disconnected",
        "status.connected": "Connected",
        "status.connecting": "Connecting...",
        "status.reconnecting": "Reconnecting (click to retry now)",
        "status.disconnected": "Disconnected (click to reconnect)",
        "status.aria": "Connection status: {label}",

        // Banners
        "banner.restart": "Restart",
        "banner.dismiss": "Dismiss",
        "banner.exited_signal": "Process exited with signal {signal} (code {code})",
        "banner.exited_code": "Process exited with code {code}",

        // Terminal & empty states
        "terminal.stage_aria": "Terminal",
        "empty.no_active_tabs": "No active tabs",
        "empty.default_desc": "Create a tab or workspace to start a terminal session.",
        "empty.no_workspaces_title": "No Workspaces",
        "empty.no_workspaces_desc": "Create a workspace to start a new terminal session.",
        "empty.no_tabs_title": "No Tabs Open",
        "empty.workspace_no_tabs_named": "\"{name}\" has no running tabs.",
        "empty.workspace_no_tabs_unnamed": "This workspace has no running tabs.",

        // Workspaces (64 icon names and 8 icon categories intentionally remain English)
        "workspace.default_name": "Workspace {index}",
        "workspace.rename_tab_hint": "Double-click tab to rename",
        "workspace.new": "New Workspace",
        "workspace.new_with_plus": "+ New Workspace",
        "workspace.new_desc": "Leave name empty for an unnamed workspace, or enter a custom name.",
        "workspace.name_placeholder": "Workspace name (optional)",
        "workspace.icon_optional": "Icon (optional)",
        "workspace.choose_icon_aria": "Choose workspace icon",
        "workspace.choose_icon_title": "Choose Workspace Icon",
        "workspace.choose_icon_for": "Choose Icon — {name}",
        "workspace.rename_title": "Rename Workspace",
        "workspace.rename_desc": "Enter a new name, or leave blank for an unnamed workspace.",
        "workspace.rename_action": "Rename workspace",
        "workspace.rename_aria": "Rename {name}",
        "workspace.delete_title": "Delete Workspace",
        "workspace.delete_action": "Delete workspace",
        "workspace.delete_aria": "Delete {name}",
        "workspace.delete_confirm_message": "Delete empty workspace \"{name}\"?",
        "workspace.cannot_delete_title": "Cannot Delete Workspace",
        "workspace.cannot_delete_single":
            "\"{name}\" still has 1 active tab. Close all tabs in this workspace before deleting it.",
        "workspace.cannot_delete_plural":
            "\"{name}\" still has {count} active tabs. Close all tabs in this workspace before deleting it.",
        "workspace.cannot_delete_fallback":
            "Close all active tabs in this workspace before deleting it.",
        "workspace.close_tabs_before_delete": "Close all tabs before deleting",
        "workspace.empty_list": "No workspaces yet.",
        "workspace.button_title": "Workspace: {name}",
        "workspace.button_aria": "Workspace: {name} ({tabs})",
        "workspace.tab_count_one": "1 tab",
        "workspace.tab_count_other": "{count} tabs",
        "workspace.change_icon_title": "Change icon ({icon})",
        "workspace.change_icon_aria": "Change icon for {name}",

        // Tabs
        "tab.default_name": "Tab {index}",
        "tab.rename_aria": "Rename tab",
        "tab.attention_aria": "Attention",
        "tab.title_with_cwd": "{title} — {cwd} (double-click to rename)",
        "tab.title_no_cwd": "{title} (double-click to rename)",
        "tab.close_title": "Close tab",
        "tab.close_aria": "Close {title}",

        // Selection context menu
        "context.menu_aria": "Selection actions",
        "context.copy": "Copy",
        "context.search": "Search",

        // Paste modal
        "paste.title": "Paste to Terminal",
        "paste.desc": "Clipboard access is unavailable here. Paste text below and send.",
        "paste.placeholder": "Paste text here...",

        // Settings modal
        "settings.title": "Web Client Settings",
        "settings.close": "Close settings",
        "settings.font_size_title": "Terminal Font Size",
        "settings.font_size_desc": "Saved locally in this browser",
        "settings.reset": "Reset",
        "settings.grid_size_title": "Remote Grid Size",
        "settings.grid_size_desc": "Match server PTY grid to this viewport",
        "settings.fit_pty": "Fit PTY",
        "settings.search_template_title": "Selection Search URL Template",
        "settings.search_template_desc":
            "Configured on host via config.toml [content].search_url_template",
        "settings.host_session_title": "Host Session",
        "settings.not_connected": "Not connected",
        "settings.connected_info": "Connected ({info})",
        "settings.disconnected": "Disconnected",

        // Search & errors
        "search.unavailable_title": "Search Unavailable",
        "search.unavailable_desc":
            "Unable to build a safe external search URL. Verify [content].search_url_template uses http:// or https:// with {query}.",
        "error.server_error": "Server error",

        // Virtual mobile keypad
        "keypad.toolbar_aria": "Virtual terminal keypad",
        "keypad.esc": "Escape",
        "keypad.tab": "Tab",
        "keypad.ctrl_title": "Ctrl (tap: once, double-tap: lock)",
        "keypad.alt_title": "Alt (tap: once, double-tap: lock)",
        "keypad.left": "Left Arrow",
        "keypad.down": "Down Arrow",
        "keypad.up": "Up Arrow",
        "keypad.right": "Right Arrow",
        "keypad.home": "Home",
        "keypad.end": "End",
        "keypad.pgup": "Page Up",
        "keypad.pgdn": "Page Down",
        "keypad.paste": "Paste",
        "keypad.paste_title": "Paste clipboard",
        "keypad.collapse": "Collapse keypad",
        "keypad.show": "Show virtual keypad",
    },
    "zh-CN": {},
    "zh-TW": {},
    ja: {},
    ko: {},
    fr: {},
    de: {},
    es: {},
    ru: {},
};

let currentLang = "en";

function matchLanguageTag(tag) {
    if (typeof tag !== "string") {
        return null;
    }
    const cleaned = tag.trim().toLowerCase().replace(/_/g, "-").split(/[.@]/)[0];
    if (!cleaned) {
        return null;
    }
    const parts = cleaned.split("-").filter(Boolean);
    if (parts.length === 0) {
        return null;
    }
    const primary = parts[0];
    const subtags = parts.slice(1);

    switch (primary) {
        case "zh":
            if (subtags.includes("hans")) {
                return "zh-CN";
            }
            if (
                subtags.some(
                    (s) => s === "hant" || s === "tw" || s === "hk" || s === "mo",
                )
            ) {
                return "zh-TW";
            }
            return "zh-CN";
        case "ja":
            return "ja";
        case "ko":
            return "ko";
        case "en":
            return "en";
        case "fr":
            return "fr";
        case "de":
            return "de";
        case "es":
            return "es";
        case "ru":
            return "ru";
        default:
            return null;
    }
}

/**
 * Resolve a BCP-47 language list (or single tag) to one of SUPPORTED_LANGUAGES.
 * Defaults to "en" if no candidate matches.
 */
export function resolveLanguage(languages) {
    if (typeof languages === "string") {
        return matchLanguageTag(languages) ?? "en";
    }
    if (languages && typeof languages[Symbol.iterator] === "function") {
        for (const candidate of languages) {
            const matched = matchLanguageTag(candidate);
            if (matched) {
                return matched;
            }
        }
    }
    return "en";
}

/**
 * Set the active Web UI language (accepts canonical codes or BCP-47 tags).
 */
export function setLanguage(lang) {
    if (typeof lang === "string" && SUPPORTED_SET.has(lang)) {
        currentLang = lang;
    } else {
        currentLang = resolveLanguage(lang);
    }
    return currentLang;
}

/**
 * Return the active Web UI language code.
 */
export function getLanguage() {
    return currentLang;
}

/**
 * Look up a localized string by key with fallback to English and optional `{param}` interpolation.
 */
export function t(key, params) {
    const dict = TRANSLATIONS[currentLang];
    let template =
        dict &&
        Object.prototype.hasOwnProperty.call(dict, key) &&
        typeof dict[key] === "string" &&
        dict[key].length > 0
            ? dict[key]
            : TRANSLATIONS.en[key] ?? key;

    if (params && typeof params === "object") {
        template = template.replace(/\{([a-zA-Z0-9_]+)\}/g, (match, name) =>
            Object.prototype.hasOwnProperty.call(params, name) && params[name] != null
                ? String(params[name])
                : match,
        );
    }
    return template;
}

/**
 * Apply translations to static DOM elements carrying `data-i18n*` attributes
 * and synchronize `documentElement.lang`.
 */
export function applyDomTranslations(root = globalThis.document) {
    if (!root) {
        return;
    }
    if (root.documentElement) {
        root.documentElement.lang = currentLang;
    }
    if (typeof root.querySelectorAll !== "function") {
        return;
    }

    for (const el of root.querySelectorAll("[data-i18n]")) {
        const key = el.getAttribute("data-i18n");
        if (key) {
            el.textContent = t(key);
        }
    }
    for (const el of root.querySelectorAll("[data-i18n-placeholder]")) {
        const key = el.getAttribute("data-i18n-placeholder");
        if (key) {
            const val = t(key);
            el.setAttribute("placeholder", val);
            if ("placeholder" in el) {
                el.placeholder = val;
            }
        }
    }
    for (const el of root.querySelectorAll("[data-i18n-title]")) {
        const key = el.getAttribute("data-i18n-title");
        if (key) {
            const val = t(key);
            el.setAttribute("title", val);
            if ("title" in el) {
                el.title = val;
            }
        }
    }
    for (const el of root.querySelectorAll("[data-i18n-aria-label]")) {
        const key = el.getAttribute("data-i18n-aria-label");
        if (key) {
            el.setAttribute("aria-label", t(key));
        }
    }
    for (const el of root.querySelectorAll("[data-i18n-aria]")) {
        const key = el.getAttribute("data-i18n-aria");
        if (key) {
            el.setAttribute("aria-label", t(key));
        }
    }
}

if (typeof globalThis.window !== "undefined") {
    globalThis.window.DoratI18n = {
        SUPPORTED_LANGUAGES,
        TRANSLATIONS,
        resolveLanguage,
        setLanguage,
        getLanguage,
        t,
        applyDomTranslations,
    };
}
