/**
 * Collapsible mobile/iPad virtual keypad bar (Esc, Tab, sticky Ctrl/Alt, arrows,
 * Home/End/PgUp/PgDn, Paste) that never steals focus from xterm.js's hidden textarea.
 */

import { t } from "./i18n.js";

const DOUBLE_TAP_MS = 350;
const STORAGE_KEY_KEYPAD_COLLAPSED = "dorat_web_keypad_collapsed";

const CTRL_EXACT_MAP = {
    " ": "\x00",
    "@": "\x00",
    "[": "\x1b",
    "\\": "\x1c",
    "]": "\x1d",
    "^": "\x1e",
    "_": "\x1f",
    "?": "\x7f",
};

const KEYPAD_BUTTONS = [
    { label: "Esc", seq: "\x1b", titleKey: "keypad.esc" },
    { label: "Tab", seq: "\t", titleKey: "keypad.tab" },
    { label: "Ctrl", mod: "ctrl", titleKey: "keypad.ctrl_title" },
    { label: "Alt", mod: "alt", titleKey: "keypad.alt_title" },
    { label: "←", seq: "\x1b[D", ctrlSeq: "\x1b[1;5D", titleKey: "keypad.left" },
    { label: "↓", seq: "\x1b[B", ctrlSeq: "\x1b[1;5B", titleKey: "keypad.down" },
    { label: "↑", seq: "\x1b[A", ctrlSeq: "\x1b[1;5A", titleKey: "keypad.up" },
    { label: "→", seq: "\x1b[C", ctrlSeq: "\x1b[1;5C", titleKey: "keypad.right" },
    { label: "Home", seq: "\x1b[H", ctrlSeq: "\x1b[1;5H", titleKey: "keypad.home" },
    { label: "End", seq: "\x1b[F", ctrlSeq: "\x1b[1;5F", titleKey: "keypad.end" },
    { label: "PgUp", seq: "\x1b[5~", titleKey: "keypad.pgup" },
    { label: "PgDn", seq: "\x1b[6~", titleKey: "keypad.pgdn" },
    { labelKey: "keypad.paste", action: "paste", titleKey: "keypad.paste_title" },
    { label: "▾", action: "collapse", titleKey: "keypad.collapse" },
];

function mapCtrlChar(ch) {
    if (ch in CTRL_EXACT_MAP) {
        return CTRL_EXACT_MAP[ch];
    }
    const code = ch.charCodeAt(0);
    if (code >= 0x61 && code <= 0x7a) {
        return String.fromCharCode(code - 96);
    }
    if (code >= 0x41 && code <= 0x5a) {
        return String.fromCharCode(code - 64);
    }
    return ch;
}

function releaseOnce(mode) {
    return mode === "once" ? "off" : mode;
}

/**
 * Apply sticky Ctrl/Alt modifiers to terminal input and return { output, nextState }.
 */
export function applyStickyModifiers(input, state = {}) {
    const ctrl = state?.ctrl ?? "off";
    const alt = state?.alt ?? "off";
    const str = typeof input === "string" ? input : "";

    if (ctrl === "off" && alt === "off") {
        return { output: str, nextState: { ctrl: "off", alt: "off" } };
    }
    if (str.length === 0) {
        return { output: "", nextState: { ctrl, alt } };
    }

    let output = str;
    if (str.length === 1) {
        const code = str.charCodeAt(0);
        if (code <= 0x7f) {
            if (ctrl !== "off") {
                output = mapCtrlChar(output);
            }
            if (alt !== "off" && code >= 0x20 && code <= 0x7e) {
                output = `\x1b${output}`;
            }
        }
    }

    return {
        output,
        nextState: {
            ctrl: releaseOnce(ctrl),
            alt: releaseOnce(alt),
        },
    };
}

/**
 * Compute next sticky modifier mode ("off" | "once" | "lock").
 */
export function nextModifierMode(cur, isDoubleTap = false) {
    if (cur === "lock") {
        return "off";
    }
    if (isDoubleTap) {
        return "lock";
    }
    return cur === "once" ? "off" : "once";
}

function bindNoFocusPress(el, handler) {
    const hasPointer = typeof globalThis.PointerEvent === "function";

    const onPointerDown = (e) => {
        if (e.pointerType === "mouse" && e.button !== 0) {
            return;
        }
        e.preventDefault();
        e.stopPropagation();
        handler(e);
    };

    const onTouchStart = (e) => {
        e.preventDefault();
        if (!hasPointer) {
            e.stopPropagation();
            handler(e);
        }
    };

    const onMouseDown = (e) => {
        e.preventDefault();
    };

    el.addEventListener("pointerdown", onPointerDown);
    el.addEventListener("touchstart", onTouchStart, { passive: false });
    el.addEventListener("mousedown", onMouseDown);

    return () => {
        el.removeEventListener("pointerdown", onPointerDown);
        el.removeEventListener("touchstart", onTouchStart);
        el.removeEventListener("mousedown", onMouseDown);
    };
}

function defaultCollapsedState() {
    try {
        const stored = globalThis.localStorage?.getItem(STORAGE_KEY_KEYPAD_COLLAPSED);
        if (stored === "true") return true;
        if (stored === "false") return false;
    } catch {
        // Ignore storage errors.
    }
    if (typeof globalThis.matchMedia === "function") {
        const isCoarse = globalThis.matchMedia("(pointer: coarse)").matches;
        const isNarrow = globalThis.matchMedia("(max-width: 900px)").matches;
        return !(isCoarse || isNarrow);
    }
    return false;
}

/**
 * Mount the collapsible virtual keypad inside `container` without stealing xterm focus.
 */
export function mountKeypad(container, { onSend, onRequestPaste, onToggleCollapse } = {}) {
    if (!container) {
        throw new Error("mountKeypad requires a container element");
    }

    const modState = { ctrl: "off", alt: "off" };
    const lastTap = { ctrl: 0, alt: 0 };
    const cleanups = [];
    const modButtons = new Map();
    let collapsed = defaultCollapsedState();

    const barEl = document.createElement("div");
    barEl.className = "keypad-bar";
    barEl.setAttribute("role", "toolbar");
    barEl.setAttribute("aria-label", t("keypad.toolbar_aria"));

    function syncModifierButtons() {
        for (const [mod, btn] of modButtons) {
            const mode = modState[mod];
            btn.classList.toggle("is-once", mode === "once");
            btn.classList.toggle("is-lock", mode === "lock");
            btn.setAttribute("aria-pressed", mode === "off" ? "false" : "true");
            btn.dataset.mode = mode;
        }
    }

    function setCollapsed(nextCollapsed, persist = false) {
        collapsed = Boolean(nextCollapsed);
        container.classList.toggle("is-collapsed", collapsed);
        barEl.hidden = collapsed;
        restoreBtn.hidden = !collapsed;
        if (persist) {
            try {
                globalThis.localStorage?.setItem(STORAGE_KEY_KEYPAD_COLLAPSED, String(collapsed));
            } catch {
                // Ignore.
            }
        }
        onToggleCollapse?.(collapsed);
    }

    function toggleModifier(mod) {
        const now = Date.now();
        const isDoubleTap = modState[mod] !== "lock" && lastTap[mod] > 0 && now - lastTap[mod] <= DOUBLE_TAP_MS;
        const nextMode = nextModifierMode(modState[mod], isDoubleTap);
        modState[mod] = nextMode;
        lastTap[mod] = nextMode === "once" ? now : 0;
        syncModifierButtons();
    }

    for (const def of KEYPAD_BUTTONS) {
        const btn = document.createElement("button");
        btn.type = "button";
        btn.tabIndex = -1;
        btn.className = "keypad-btn";
        if (def.mod) {
            btn.classList.add("keypad-mod-btn");
            modButtons.set(def.mod, btn);
        }
        if (def.action === "collapse") {
            btn.classList.add("keypad-collapse-btn");
        } else if (def.action === "paste") {
            btn.classList.add("keypad-paste-btn");
        }
        const labelText = def.labelKey ? t(def.labelKey) : def.label;
        const titleText = def.titleKey ? t(def.titleKey) : labelText;
        btn.textContent = labelText;
        btn.title = titleText;
        btn.setAttribute("aria-label", titleText);

        const unbind = bindNoFocusPress(btn, () => {
            if (def.mod) {
                toggleModifier(def.mod);
                return;
            }
            if (def.action === "paste") {
                onRequestPaste?.();
                return;
            }
            if (def.action === "collapse") {
                setCollapsed(true, true);
                return;
            }
            if (def.seq) {
                if (modState.ctrl !== "off" && def.ctrlSeq) {
                    const seq = def.ctrlSeq;
                    modState.ctrl = releaseOnce(modState.ctrl);
                    lastTap.ctrl = 0;
                    syncModifierButtons();
                    onSend?.(seq);
                    return;
                }
                onSend?.(def.seq);
            }
        });
        cleanups.push(unbind);
        barEl.appendChild(btn);
    }

    const restoreBtn = document.createElement("button");
    restoreBtn.type = "button";
    restoreBtn.tabIndex = -1;
    restoreBtn.className = "keypad-restore-btn";
    restoreBtn.textContent = "⌨";
    const showLabel = t("keypad.show");
    restoreBtn.title = showLabel;
    restoreBtn.setAttribute("aria-label", showLabel);
    restoreBtn.hidden = true;
    cleanups.push(bindNoFocusPress(restoreBtn, () => setCollapsed(false, true)));

    container.replaceChildren(barEl, restoreBtn);
    syncModifierButtons();
    setCollapsed(collapsed, false);

    function consumeModifiers(input) {
        const { output, nextState } = applyStickyModifiers(input, modState);
        if (nextState.ctrl !== modState.ctrl || nextState.alt !== modState.alt) {
            if (nextState.ctrl !== modState.ctrl) {
                lastTap.ctrl = 0;
            }
            if (nextState.alt !== modState.alt) {
                lastTap.alt = 0;
            }
            modState.ctrl = nextState.ctrl;
            modState.alt = nextState.alt;
            syncModifierButtons();
        }
        return output;
    }

    function dispose() {
        for (const fn of cleanups) {
            fn();
        }
        cleanups.length = 0;
        container.replaceChildren();
    }

    return {
        consumeModifiers,
        setCollapsed,
        isCollapsed: () => collapsed,
        dispose,
    };
}
