/**
 * 64 Macintosh-style SVG preset workspace icons.
 * Exact 1:1 registry matching crates/dorat-core/src/icons.rs and web/icons-sprite.svg.
 */

export const DEFAULT_WORKSPACE_ICON_ID = "terminal";
export const WORKSPACE_ICON_COUNT = 64;
export const UI_ICON_COUNT = 16;
export const STATUS_STATES = Object.freeze(["working", "done", "error", "blocked", "idle"]);
export const STATUS_FRAMES_PER_STATE = 8;
export const STATUS_ICON_FRAME_COUNT = STATUS_STATES.length * STATUS_FRAMES_PER_STATE;

const SVG_NS = "http://www.w3.org/2000/svg";
const XLINK_NS = "http://www.w3.org/1999/xlink";
const SPRITE_CONTAINER_ID = "dorat-icon-sprite-container";
const UI_SPRITE_CONTAINER_ID = "dorat-ui-icon-sprite-container";
const STATUS_SPRITE_CONTAINER_ID = "dorat-status-icon-sprite-container";
const STATUS_STATE_SET = new Set(STATUS_STATES);

export const WORKSPACE_ICONS = Object.freeze([
    // Row 0 — Coding
    Object.freeze({ index: 0, id: "terminal", label: "Terminal", category: "Coding" }),
    Object.freeze({ index: 1, id: "code", label: "Code", category: "Coding" }),
    Object.freeze({ index: 2, id: "git-branch", label: "Git Branch", category: "Coding" }),
    Object.freeze({ index: 3, id: "bug", label: "Debugger", category: "Coding" }),
    Object.freeze({ index: 4, id: "wrench", label: "Tools", category: "Coding" }),
    Object.freeze({ index: 5, id: "cpu", label: "CPU / Systems", category: "Coding" }),
    Object.freeze({ index: 6, id: "package", label: "Packages", category: "Coding" }),
    Object.freeze({ index: 7, id: "rocket", label: "Deploy", category: "Coding" }),

    // Row 1 — Infra
    Object.freeze({ index: 8, id: "server", label: "Server", category: "Infra" }),
    Object.freeze({ index: 9, id: "cloud", label: "Cloud", category: "Infra" }),
    Object.freeze({ index: 10, id: "database", label: "Database", category: "Infra" }),
    Object.freeze({ index: 11, id: "globe", label: "Web / Net", category: "Infra" }),
    Object.freeze({ index: 12, id: "shield", label: "Security", category: "Infra" }),
    Object.freeze({ index: 13, id: "key", label: "Auth / Keys", category: "Infra" }),
    Object.freeze({ index: 14, id: "docker", label: "Containers", category: "Infra" }),
    Object.freeze({ index: 15, id: "radar", label: "Monitoring", category: "Infra" }),

    // Row 2 — AI & Data
    Object.freeze({ index: 16, id: "robot", label: "AI Agent", category: "AI & Data" }),
    Object.freeze({ index: 17, id: "sparkles", label: "LLM / Magic", category: "AI & Data" }),
    Object.freeze({ index: 18, id: "brain", label: "Neural / Lab", category: "AI & Data" }),
    Object.freeze({ index: 19, id: "chart-bar", label: "Analytics", category: "AI & Data" }),
    Object.freeze({ index: 20, id: "flask", label: "Experiments", category: "AI & Data" }),
    Object.freeze({ index: 21, id: "microscope", label: "Deep Dive", category: "AI & Data" }),
    Object.freeze({ index: 22, id: "magnet", label: "Index / Crawl", category: "AI & Data" }),
    Object.freeze({ index: 23, id: "satellite", label: "Telemetry", category: "AI & Data" }),

    // Row 3 — Docs
    Object.freeze({ index: 24, id: "folder", label: "Projects", category: "Docs" }),
    Object.freeze({ index: 25, id: "document", label: "Docs / Spec", category: "Docs" }),
    Object.freeze({ index: 26, id: "book", label: "Wiki / Manual", category: "Docs" }),
    Object.freeze({ index: 27, id: "notebook", label: "Notes", category: "Docs" }),
    Object.freeze({ index: 28, id: "clipboard", label: "Tasks", category: "Docs" }),
    Object.freeze({ index: 29, id: "archive", label: "Archive", category: "Docs" }),
    Object.freeze({ index: 30, id: "floppy", label: "Save / Disk", category: "Docs" }),
    Object.freeze({ index: 31, id: "search", label: "Search", category: "Docs" }),

    // Row 4 — Creative
    Object.freeze({ index: 32, id: "palette", label: "Design / UI", category: "Creative" }),
    Object.freeze({ index: 33, id: "brush", label: "Art / Style", category: "Creative" }),
    Object.freeze({ index: 34, id: "camera", label: "Media", category: "Creative" }),
    Object.freeze({ index: 35, id: "video", label: "Video", category: "Creative" }),
    Object.freeze({ index: 36, id: "music", label: "Audio", category: "Creative" }),
    Object.freeze({ index: 37, id: "layers", label: "Architecture", category: "Creative" }),
    Object.freeze({ index: 38, id: "ruler", label: "Layout", category: "Creative" }),
    Object.freeze({ index: 39, id: "wand", label: "Automation", category: "Creative" }),

    // Row 5 — Comms
    Object.freeze({ index: 40, id: "chat", label: "Chat", category: "Comms" }),
    Object.freeze({ index: 41, id: "mail", label: "Mail", category: "Comms" }),
    Object.freeze({ index: 42, id: "bell", label: "Alerts", category: "Comms" }),
    Object.freeze({ index: 43, id: "users", label: "Team", category: "Comms" }),
    Object.freeze({ index: 44, id: "megaphone", label: "Announce", category: "Comms" }),
    Object.freeze({ index: 45, id: "calendar", label: "Schedule", category: "Comms" }),
    Object.freeze({ index: 46, id: "clock", label: "Cron / Time", category: "Comms" }),
    Object.freeze({ index: 47, id: "inbox", label: "Queue", category: "Comms" }),

    // Row 6 — Business
    Object.freeze({ index: 48, id: "briefcase", label: "Work / Corp", category: "Business" }),
    Object.freeze({ index: 49, id: "building", label: "Office", category: "Business" }),
    Object.freeze({ index: 50, id: "cart", label: "Commerce", category: "Business" }),
    Object.freeze({ index: 51, id: "coin", label: "Finance", category: "Business" }),
    Object.freeze({ index: 52, id: "mobile", label: "Mobile", category: "Business" }),
    Object.freeze({ index: 53, id: "laptop", label: "Laptop", category: "Business" }),
    Object.freeze({ index: 54, id: "gamepad", label: "Game Dev", category: "Business" }),
    Object.freeze({ index: 55, id: "map", label: "Roadmap", category: "Business" }),

    // Row 7 — Focus
    Object.freeze({ index: 56, id: "home", label: "Home", category: "Focus" }),
    Object.freeze({ index: 57, id: "star", label: "Favorites", category: "Focus" }),
    Object.freeze({ index: 58, id: "heart", label: "Health", category: "Focus" }),
    Object.freeze({ index: 59, id: "bolt", label: "Fast / Perf", category: "Focus" }),
    Object.freeze({ index: 60, id: "flame", label: "Hotfix", category: "Focus" }),
    Object.freeze({ index: 61, id: "leaf", label: "Clean", category: "Focus" }),
    Object.freeze({ index: 62, id: "coffee", label: "Break", category: "Focus" }),
    Object.freeze({ index: 63, id: "compass", label: "Explore", category: "Focus" }),
]);

const ICON_BY_ID = new Map(WORKSPACE_ICONS.map((entry) => [entry.id, entry]));

/**
 * 16 modern Macintosh-style SVG UI control icons.
 * Exact 1:1 registry matching crates/dorat-core/src/icons.rs (`UI_ICONS`) and web/ui-icons-sprite.svg.
 */
export const UI_ICONS = Object.freeze([
    Object.freeze({ index: 0, id: "settings", label: "Settings" }),
    Object.freeze({ index: 1, id: "plus", label: "New" }),
    Object.freeze({ index: 2, id: "close", label: "Close" }),
    Object.freeze({ index: 3, id: "rename", label: "Rename" }),
    Object.freeze({ index: 4, id: "palette", label: "Color" }),
    Object.freeze({ index: 5, id: "icon-grid", label: "Icon" }),
    Object.freeze({ index: 6, id: "trash", label: "Delete" }),
    Object.freeze({ index: 7, id: "copy", label: "Copy" }),
    Object.freeze({ index: 8, id: "search", label: "Search" }),
    Object.freeze({ index: 9, id: "external-link", label: "External Link" }),
    Object.freeze({ index: 10, id: "theme", label: "Theme" }),
    Object.freeze({ index: 11, id: "font", label: "Font" }),
    Object.freeze({ index: 12, id: "history", label: "History" }),
    Object.freeze({ index: 13, id: "keyboard", label: "Keybindings" }),
    Object.freeze({ index: 14, id: "globe", label: "Remote Access" }),
    Object.freeze({ index: 15, id: "spark", label: "Content" }),
]);

const UI_ICON_BY_ID = new Map(UI_ICONS.map((entry) => [entry.id, entry]));

/**
 * Resolve a UI control icon ID to its metadata entry, or `null` if unknown.
 */
export function resolveUiIcon(id) {
    if (typeof id === "string") {
        const trimmed = id.trim();
        const found = UI_ICON_BY_ID.get(trimmed);
        if (found) {
            return found;
        }
    }
    return null;
}

/**
 * Return true iff `id` is one of the 16 registered Macintosh UI icon slugs.
 */
export function isValidUiIcon(id) {
    return typeof id === "string" && UI_ICON_BY_ID.has(id.trim());
}

/**
 * Resolve a workspace icon ID to its metadata entry, falling back to `"terminal"`.
 */
export function resolveWorkspaceIcon(id) {
    if (typeof id === "string") {
        const trimmed = id.trim();
        const found = ICON_BY_ID.get(trimmed);
        if (found) {
            return found;
        }
    }
    return WORKSPACE_ICONS[0];
}

/**
 * Return the canonical icon ID (`"terminal"` if unknown or empty).
 */
export function normalizeWorkspaceIconId(id) {
    return resolveWorkspaceIcon(id).id;
}

/**
 * Return true iff `id` is one of the 64 registered preset icon slugs.
 */
export function isValidWorkspaceIcon(id) {
    return typeof id === "string" && ICON_BY_ID.has(id.trim());
}

/**
 * Pick a uniformly random preset workspace icon slug, preferring icons not already
 * present in `usedIds`. Falls back to all 64 preset icons once every icon is in use.
 */
export function pickRandomWorkspaceIconId(usedIds = []) {
    const used = new Set();
    if (Array.isArray(usedIds) || usedIds instanceof Set) {
        for (const id of usedIds) {
            if (typeof id === "string" && id.trim()) {
                used.add(id.trim());
            }
        }
    }
    const candidates = WORKSPACE_ICONS.filter((entry) => !used.has(entry.id));
    const pool = candidates.length > 0 ? candidates : WORKSPACE_ICONS;
    let idx = 0;
    if (globalThis.crypto && typeof globalThis.crypto.getRandomValues === "function") {
        const buf = new Uint32Array(1);
        const limit = 0x1_0000_0000 - (0x1_0000_0000 % pool.length);
        let r = 0;
        for (let attempt = 0; attempt < 16; attempt++) {
            globalThis.crypto.getRandomValues(buf);
            r = buf[0];
            if (r < limit) {
                break;
            }
        }
        idx = r % pool.length;
    } else {
        idx = Math.floor(Math.random() * pool.length);
    }
    return pool[idx].id;
}

/**
 * Normalize a raw `TabAgentStatus` wire string to one of the 5 animated states
 * (`working`, `done`, `error`, `blocked`, `idle`), or `"none"` otherwise.
 */
export function normalizeTabAgentStatus(raw) {
    if (typeof raw === "string") {
        const normalized = raw.trim().toLowerCase();
        if (STATUS_STATE_SET.has(normalized)) {
            return normalized;
        }
    }
    return "none";
}

/**
 * Return the SVG `<symbol>` ID (`status-icon-${status}-${frame % 8}`) for an active
 * tab agent status, or `null` when status is `"none"` or invalid.
 */
export function statusSymbolId(status, frame = 0) {
    const normalized = normalizeTabAgentStatus(status);
    if (normalized === "none") {
        return null;
    }
    const rawFrame = Number.isFinite(Number(frame)) ? Math.trunc(Number(frame)) : 0;
    const frameIndex =
        ((rawFrame % STATUS_FRAMES_PER_STATE) + STATUS_FRAMES_PER_STATE) %
        STATUS_FRAMES_PER_STATE;
    return `status-icon-${normalized}-${frameIndex}`;
}

/**
 * Return the per-frame animation step in milliseconds (`250` for `"idle"`,
 * `125` for `"working" | "done" | "error" | "blocked"`, or `null` for `"none"`).
 */
export function statusStepMs(status) {
    const normalized = normalizeTabAgentStatus(status);
    if (normalized === "none") {
        return null;
    }
    return normalized === "idle" ? 250 : 125;
}

let spriteLoadPromise = null;
let uiSpriteLoadPromise = null;
let statusSpriteLoadPromise = null;

export function resolveSpriteRequest(spriteUrl, bootstrap = globalThis.__DORAT_BOOTSTRAP__) {
    const boot = bootstrap && typeof bootstrap === "object" ? bootstrap : null;
    const rawBase =
        typeof boot?.apiBase === "string" ? boot.apiBase.trim().replace(/\/+$/, "") : "";
    if (rawBase && typeof spriteUrl === "string" && spriteUrl.startsWith("./")) {
        return {
            url: `${rawBase}/${spriteUrl.slice(2)}`,
            credentials: "omit",
        };
    }
    return {
        url: spriteUrl,
        credentials: "same-origin",
    };
}

function loadSvgSpriteIntoDocument({
    containerId,
    spriteUrl,
    doc,
    fetchImpl,
    getCachedPromise,
    setCachedPromise,
}) {
    if (!doc || !doc.body) {
        return Promise.resolve(false);
    }
    if (doc.getElementById(containerId)) {
        return Promise.resolve(true);
    }
    const existing = doc === globalThis.document ? getCachedPromise() : null;
    if (existing) {
        return existing;
    }

    if (typeof fetchImpl !== "function") {
        return Promise.resolve(false);
    }

    const promise = (async () => {
        const spriteReq = resolveSpriteRequest(spriteUrl);
        const resp = await fetchImpl(spriteReq.url, {
            method: "GET",
            credentials: spriteReq.credentials,
            cache: "force-cache",
        });
        if (!resp.ok) {
            throw new Error(`Failed to load icon sprite ${spriteReq.url} (${resp.status})`);
        }
        const svgText = await resp.text();
        if (doc.getElementById(containerId)) {
            return true;
        }

        const container = doc.createElement("div");
        container.id = containerId;
        container.setAttribute("aria-hidden", "true");
        // Never use `display: none`: Safari/Firefox fail to resolve url(#gradient) inside display:none trees.
        container.style.position = "absolute";
        container.style.width = "0";
        container.style.height = "0";
        container.style.overflow = "hidden";
        container.style.pointerEvents = "none";

        let injected = false;
        if (typeof globalThis.DOMParser === "function" && typeof doc.importNode === "function") {
            const parsed = new globalThis.DOMParser().parseFromString(svgText, "image/svg+xml");
            const root = parsed?.documentElement;
            const hasParseError = Boolean(parsed?.querySelector?.("parsererror"));
            if (root && !hasParseError && root.localName === "svg") {
                container.appendChild(doc.importNode(root, true));
                injected = true;
            }
        }
        if (!injected) {
            container.innerHTML = svgText;
        }

        doc.body.insertBefore(container, doc.body.firstChild);
        return true;
    })().catch((err) => {
        if (doc === globalThis.document) {
            setCachedPromise(null);
        }
        throw err;
    });

    if (doc === globalThis.document) {
        setCachedPromise(promise);
    }
    return promise;
}

/**
 * Fetch `./icons-sprite.svg` once and inject it into a zero-sized (NOT `display: none`)
 * hidden DOM container so `<svg class="ws-icon"><use href="#ws-icon-${id}"></use></svg>`
 * resolves all `<linearGradient>` / `<radialGradient>` URLs reliably on iOS Safari,
 * macOS Safari, Chrome, and Firefox.
 */
export function ensureIconSpriteLoaded({
    spriteUrl = "./icons-sprite.svg",
    doc = globalThis.document,
    fetchImpl = globalThis.fetch,
} = {}) {
    return loadSvgSpriteIntoDocument({
        containerId: SPRITE_CONTAINER_ID,
        spriteUrl,
        doc,
        fetchImpl,
        getCachedPromise: () => spriteLoadPromise,
        setCachedPromise: (p) => {
            spriteLoadPromise = p;
        },
    });
}

/**
 * Fetch `./ui-icons-sprite.svg` once and inject it into a zero-sized (NOT `display: none`)
 * hidden DOM container so `<svg class="ui-icon"><use href="#ui-icon-${id}"></use></svg>`
 * resolves all `<linearGradient>` / `<radialGradient>` URLs reliably across browsers.
 */
export function ensureUiIconSpriteLoaded({
    spriteUrl = "./ui-icons-sprite.svg",
    doc = globalThis.document,
    fetchImpl = globalThis.fetch,
} = {}) {
    return loadSvgSpriteIntoDocument({
        containerId: UI_SPRITE_CONTAINER_ID,
        spriteUrl,
        doc,
        fetchImpl,
        getCachedPromise: () => uiSpriteLoadPromise,
        setCachedPromise: (p) => {
            uiSpriteLoadPromise = p;
        },
    });
}

/**
 * Fetch `./status-icons-sprite.svg` once and inject it into a zero-sized (NOT `display: none`)
 * hidden DOM container (`#dorat-status-icon-sprite-container`) so `<svg class="tab-status-icon">`
 * resolves all `<linearGradient>` / `<radialGradient>` URLs reliably across browsers.
 * Accepts either an options object (`{ spriteUrl, doc, fetchImpl }`) or a `Document` directly.
 */
export function ensureStatusIconSpriteLoaded(optionsOrDoc = {}) {
    const isDocArg =
        Boolean(optionsOrDoc) &&
        typeof optionsOrDoc === "object" &&
        ("body" in optionsOrDoc || typeof optionsOrDoc.getElementById === "function") &&
        !("doc" in optionsOrDoc) &&
        !("spriteUrl" in optionsOrDoc) &&
        !("fetchImpl" in optionsOrDoc);
    const {
        spriteUrl = "./status-icons-sprite.svg",
        doc = globalThis.document,
        fetchImpl = globalThis.fetch,
    } = isDocArg ? { doc: optionsOrDoc } : (optionsOrDoc ?? {});

    return loadSvgSpriteIntoDocument({
        containerId: STATUS_SPRITE_CONTAINER_ID,
        spriteUrl,
        doc,
        fetchImpl,
        getCachedPromise: () => statusSpriteLoadPromise,
        setCachedPromise: (p) => {
            statusSpriteLoadPromise = p;
        },
    });
}

/**
 * Create an inline `<svg class="ws-icon"><use href="#ws-icon-${id}"></use></svg>` DOM node
 * sized to `sizePx × sizePx`.
 */
export function createWorkspaceIconSvg(iconId, sizePx = 20, doc = globalThis.document) {
    if (!doc || typeof doc.createElementNS !== "function") {
        throw new TypeError("createWorkspaceIconSvg requires a DOM Document with createElementNS");
    }
    const meta = resolveWorkspaceIcon(iconId);
    const size = Number.isFinite(Number(sizePx)) && Number(sizePx) > 0 ? Math.round(Number(sizePx)) : 20;

    const svg = doc.createElementNS(SVG_NS, "svg");
    svg.setAttribute("class", "ws-icon");
    svg.setAttribute("width", String(size));
    svg.setAttribute("height", String(size));
    svg.setAttribute("viewBox", "0 0 32 32");
    svg.setAttribute("aria-hidden", "true");
    svg.setAttribute("focusable", "false");
    svg.setAttribute("data-icon-id", meta.id);

    const use = doc.createElementNS(SVG_NS, "use");
    const ref = `#ws-icon-${meta.id}`;
    use.setAttribute("href", ref);
    if (typeof use.setAttributeNS === "function") {
        use.setAttributeNS(XLINK_NS, "xlink:href", ref);
    }

    svg.appendChild(use);
    return svg;
}

/**
 * Create an inline `<svg class="ui-icon"><use href="#ui-icon-${id}"></use></svg>` DOM node
 * sized to `sizePx × sizePx`.
 */
export function createUiIconSvg(iconId, sizePx = 16, doc = globalThis.document) {
    if (!doc || typeof doc.createElementNS !== "function") {
        throw new TypeError("createUiIconSvg requires a DOM Document with createElementNS");
    }
    const meta = resolveUiIcon(iconId) ?? UI_ICONS[0];
    const size = Number.isFinite(Number(sizePx)) && Number(sizePx) > 0 ? Math.round(Number(sizePx)) : 16;

    const svg = doc.createElementNS(SVG_NS, "svg");
    svg.setAttribute("class", "ui-icon");
    svg.setAttribute("width", String(size));
    svg.setAttribute("height", String(size));
    svg.setAttribute("viewBox", "0 0 32 32");
    svg.setAttribute("aria-hidden", "true");
    svg.setAttribute("focusable", "false");
    svg.setAttribute("data-ui-icon-id", meta.id);

    const use = doc.createElementNS(SVG_NS, "use");
    const ref = `#ui-icon-${meta.id}`;
    use.setAttribute("href", ref);
    if (typeof use.setAttributeNS === "function") {
        use.setAttributeNS(XLINK_NS, "xlink:href", ref);
    }

    svg.appendChild(use);
    return svg;
}

/**
 * Create an inline `<svg class="tab-status-icon" viewBox="0 0 32 32" aria-hidden="true">`
 * DOM node referencing `#status-icon-${status}-${frame % 8}`, or `null` when status is `"none"`.
 */
export function createStatusIconSvg(doc, status, frame = 0) {
    let resolvedDoc = doc;
    let resolvedStatus = status;
    let resolvedFrame = frame;
    if (typeof doc === "string") {
        resolvedStatus = doc;
        resolvedFrame = status ?? 0;
        resolvedDoc = frame && typeof frame === "object" ? frame : globalThis.document;
    } else if (resolvedDoc == null) {
        resolvedDoc = globalThis.document;
    }

    if (!resolvedDoc || typeof resolvedDoc.createElementNS !== "function") {
        throw new TypeError("createStatusIconSvg requires a DOM Document with createElementNS");
    }

    const normalized = normalizeTabAgentStatus(resolvedStatus);
    const symbolId = statusSymbolId(normalized, resolvedFrame);
    if (!symbolId) {
        return null;
    }

    const svg = resolvedDoc.createElementNS(SVG_NS, "svg");
    svg.setAttribute("class", "tab-status-icon");
    svg.setAttribute("width", "20");
    svg.setAttribute("height", "20");
    svg.setAttribute("viewBox", "0 0 32 32");
    svg.setAttribute("aria-hidden", "true");
    svg.setAttribute("focusable", "false");
    svg.setAttribute("data-status-state", normalized);

    const use = resolvedDoc.createElementNS(SVG_NS, "use");
    const ref = `#${symbolId}`;
    use.setAttribute("href", ref);
    if (typeof use.setAttributeNS === "function") {
        use.setAttributeNS(XLINK_NS, "xlink:href", ref);
    }

    svg.appendChild(use);
    return svg;
}

/**
 * Update an existing `.tab-status-icon` `<svg>` node's `<use>` `href` and `xlink:href`
 * in-place without rebuilding any DOM nodes. Returns `true` iff the attribute changed.
 */
export function updateStatusIconSvgFrame(svgEl, status, frame = 0) {
    if (!svgEl) {
        return false;
    }
    const symbolId = statusSymbolId(status, frame);
    if (!symbolId) {
        return false;
    }
    const useEl =
        (typeof svgEl.querySelector === "function" ? svgEl.querySelector("use") : null) ??
        svgEl.firstElementChild ??
        svgEl.children?.[0] ??
        null;
    if (!useEl) {
        return false;
    }
    const nextRef = `#${symbolId}`;
    const prevRef =
        typeof useEl.getAttribute === "function"
            ? useEl.getAttribute("href")
            : useEl.attrs?.get?.("href");
    if (prevRef === nextRef) {
        return false;
    }
    useEl.setAttribute("href", nextRef);
    if (typeof useEl.setAttributeNS === "function") {
        useEl.setAttributeNS(XLINK_NS, "xlink:href", nextRef);
    }
    return true;
}
