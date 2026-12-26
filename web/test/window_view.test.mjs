import test from "node:test";
import assert from "node:assert/strict";

import {
    MAX_DROP_BATCH_FILES,
    createWindowView,
    detectImageFormat,
    deriveThemeCssVars,
    extractHashToken,
    bootstrapRemoteAuth,
    resolveBootstrapRequest,
} from "../js/window_view.js";

test("window_view exports required helpers and detects image magic bytes strictly", () => {
    assert.equal(MAX_DROP_BATCH_FILES, 16);
    assert.equal(typeof createWindowView, "function");
    assert.equal(typeof extractHashToken, "function");
    assert.equal(typeof bootstrapRemoteAuth, "function");
    assert.equal(typeof resolveBootstrapRequest, "function");
    assert.equal(typeof deriveThemeCssVars, "function");

    const png = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00]);
    const jpg = new Uint8Array([0xff, 0xd8, 0xff, 0xe0, 0x00]);
    const gif87 = new TextEncoder().encode("GIF87a\x01\x00");
    const gif89 = new TextEncoder().encode("GIF89a\x01\x00");
    const webp = new Uint8Array([
        0x52, 0x49, 0x46, 0x46, 0x10, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56,
    ]);

    assert.deepEqual(detectImageFormat(png), { ext: "png", mime: "image/png" });
    assert.deepEqual(detectImageFormat(jpg), { ext: "jpg", mime: "image/jpeg" });
    assert.deepEqual(detectImageFormat(gif87), { ext: "gif", mime: "image/gif" });
    assert.deepEqual(detectImageFormat(gif89), { ext: "gif", mime: "image/gif" });
    assert.deepEqual(detectImageFormat(webp), { ext: "webp", mime: "image/webp" });

    assert.equal(detectImageFormat(new TextEncoder().encode("<svg></svg>")), null);
    assert.equal(detectImageFormat(new TextEncoder().encode("hello world")), null);
    assert.equal(detectImageFormat(new Uint8Array([0x42, 0x4d, 0x00, 0x00])), null);
    assert.equal(detectImageFormat(new Uint8Array(0)), null);
    assert.equal(detectImageFormat(new Uint8Array([0x89, 0x50, 0x4e, 0x47])), null);
    assert.equal(
        detectImageFormat(new Uint8Array([0x52, 0x49, 0x46, 0x46, 0, 0, 0, 0, 0x41, 0x56, 0x49, 0x20])),
        null,
    );
    assert.equal(detectImageFormat(null), null);
});

test("handleServerMessage handles welcome, theme_changed, and config_updated with derived theme effects", () => {
    const windowView = createWindowView();
    const darkTheme = {
        name: "Catppuccin Mocha",
        is_dark: true,
        background: "#1e1e2e",
        foreground: "#cdd6f4",
        palette: [
            "#45475a", "#f38ba8", "#a6e3a1", "#f9e2af",
            "#89b4fa", "#f5c2e7", "#94e2d5", "#bac2de",
        ],
    };
    const lightTheme = {
        name: "Solarized Light",
        is_dark: false,
        background: "#fdf6e3",
        foreground: "#657b83",
    };

    const welcomeRes = windowView.handleServerMessage(
        {
            type: "welcome",
            search_url_template: "https://github.com/search?q={query}",
            server_os: "macos",
            max_attachment_bytes: 10 * 1024 * 1024,
            server_version: "0.1.12",
            vt_build_id: "vt-1",
            server_pid: 42,
            theme: darkTheme,
        },
        { isReconnect: false },
    );

    assert.equal(welcomeRes.state.searchUrlTemplate, "https://github.com/search?q={query}");
    assert.equal(welcomeRes.state.serverOs, "macos");
    assert.equal(welcomeRes.state.maxAttachmentBytes, 10 * 1024 * 1024);
    assert.deepEqual(welcomeRes.state.serverInfo, {
        serverVersion: "0.1.12",
        vtBuildId: "vt-1",
        serverPid: 42,
    });
    assert.equal(welcomeRes.state.theme.isDark, true);
    assert.equal(welcomeRes.state.theme.background, "#1e1e2e");
    assert.equal(welcomeRes.effects.some((e) => e.type === "apply_theme" && e.derived.background === "#1e1e2e"), true);
    assert.equal(welcomeRes.effects.some((e) => e.type === "terminal_welcome"), true);

    const changedRes = windowView.handleServerMessage({ type: "theme_changed", theme: lightTheme });
    assert.equal(changedRes.state.theme.isDark, false);
    assert.equal(changedRes.state.theme.background, "#fdf6e3");
    assert.deepEqual(changedRes.effects, [
        {
            type: "apply_theme",
            themePayload: lightTheme,
            derived: deriveThemeCssVars(lightTheme),
        },
    ]);

    const configRes = windowView.handleServerMessage({ type: "config_updated", theme: darkTheme });
    assert.equal(configRes.state.theme.isDark, true);
    assert.equal(configRes.effects[0].type, "apply_theme");
    assert.equal(configRes.effects[0].derived.name, "Catppuccin Mocha");

    const dispatchedRes = windowView.dispatch({ type: "apply_theme", theme: lightTheme });
    assert.equal(dispatchedRes.state.theme.isDark, false);
    assert.deepEqual(dispatchedRes.effects, [
        {
            type: "apply_theme",
            themePayload: lightTheme,
            derived: deriveThemeCssVars(lightTheme),
        },
    ]);
});

test("state_snapshot honors active_workspace_id on first connect, preserves local focus, and supports 0-tab empty workspace", () => {
    const windowView = createWindowView();

    const first = windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [
            { id: "ws-1", name: null, tab_ids: ["tab-1"], last_active_tab_id: "tab-1" },
            { id: "ws-2", name: "  Work  ", tab_ids: ["tab-2"], last_active_tab_id: "tab-2" },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "◐ Claude Code", agent_status: "working" },
            { id: "tab-2", workspace_id: "ws-2", title: "bash", cwd: "/tmp/proj" },
        ],
        tab_sizes: {
            "tab-1": { cols: 80, rows: 25 },
            "tab-2": { cols: 110, rows: 34 },
        },
        active_workspace_id: "ws-2",
        closed_tab_count: 2,
    });

    assert.equal(first.state.viewedWorkspaceId, "ws-2");
    assert.equal(first.state.viewedTabId, "tab-2");
    assert.equal(first.state.closedTabCount, 2);
    assert.equal(first.state.workspaces[0].displayLabel, "Workspace");
    assert.equal(first.state.workspaces[1].displayLabel, "Work");
    assert.equal(first.state.tabsById.get("tab-1").displayTitle, "Claude Code");
    assert.equal(first.state.tabsById.get("tab-1").statusIcon, "working");
    assert.equal(first.state.statusAnimIntervalMs, null);
    assert.equal(first.effects.some((e) => e.type === "ensure_status_sprite"), true);
    assert.equal(first.effects.some((e) => e.type === "render_all_chrome"), true);
    assert.equal(first.effects.some((e) => e.type === "sync_terminal_attachment"), true);

    windowView.dispatch({ type: "select_workspace", workspaceId: "ws-1" });
    assert.equal(windowView.getState().viewedWorkspaceId, "ws-1");
    assert.equal(windowView.getState().statusAnimIntervalMs, 125);

    // Subsequent snapshot with desktop's active_workspace_id = ws-2 preserves local focus on ws-1.
    const second = windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [
            { id: "ws-1", name: null, tab_ids: ["tab-1"], last_active_tab_id: "tab-1" },
            { id: "ws-2", name: "Work", tab_ids: ["tab-2"], last_active_tab_id: "tab-2" },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "⠐ 🐋 Greeting", agent_status: "working" },
            { id: "tab-2", workspace_id: "ws-2", title: "   ", initial_title: "repo-1", cwd: "/tmp/other" },
        ],
        tab_sizes: {},
        active_workspace_id: "ws-2",
    });

    assert.equal(second.state.viewedWorkspaceId, "ws-1");
    assert.equal(second.state.viewedTabId, "tab-1");
    assert.equal(second.state.tabsById.get("tab-1").displayTitle, "Greeting");
    assert.equal(second.state.tabsById.get("tab-2").displayTitle, "repo-1");

    // 0-tab empty workspace stays selected with viewedTabId = null, and close_active_tab is a strict no-op.
    const emptyRes = windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [{ id: "ws-1", name: null, tab_ids: [], last_active_tab_id: null }],
        tabs: [],
        tab_sizes: {},
        active_workspace_id: "ws-1",
    });
    assert.equal(emptyRes.state.viewedWorkspaceId, "ws-1");
    assert.equal(emptyRes.state.viewedTabId, null);
    assert.equal(emptyRes.state.statusAnimIntervalMs, null);

    const closeNoop = windowView.dispatch({ type: "close_active_tab" });
    assert.deepEqual(closeNoop.effects, []);
});

test("tab display titles follow exact priority and spinner/emoji stripping rules", () => {
    const windowView = createWindowView();
    const { state } = windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [{ id: "ws-1", name: "Main", tab_ids: ["t1", "t2", "t3", "t4", "t5", "t6"] }],
        tabs: [
            { id: "t1", workspace_id: "ws-1", custom_title: "🐋 Custom", title: "⠐ 🐋 Greeting", agent_status: "working", initial_title: "repo", cwd: "/tmp/x" },
            { id: "t2", workspace_id: "ws-1", title: "✓ Build passed", agent_status: "done" },
            { id: "t3", workspace_id: "ws-1", title: "✦ 🐋 Greeting", agent_status: "none" },
            { id: "t4", workspace_id: "ws-1", title: "✳", agent_status: "working" },
            { id: "t5", workspace_id: "ws-1", title: "", initial_title: "", cwd: "/Users/dfbb/Sites/apps/dorat/" },
            { id: "t6", workspace_id: "ws-1", title: "   ", initial_title: null, cwd: null },
        ],
        active_workspace_id: "ws-1",
    });

    assert.equal(state.tabsById.get("t1").displayTitle, "🐋 Custom");
    assert.equal(state.tabsById.get("t2").displayTitle, "Build passed");
    assert.equal(state.tabsById.get("t3").displayTitle, "🐋 Greeting");
    assert.equal(state.tabsById.get("t4").displayTitle, "✳");
    assert.equal(state.tabsById.get("t5").displayTitle, "dorat");
    assert.equal(state.tabsById.get("t6").displayTitle, "Tab 6");
});

test("tab_status, task_state priority, desktop_notification slots, and withdrawal effects", () => {
    const windowView = createWindowView();
    windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [{ id: "ws-1", name: "Main", tab_ids: ["tab-1", "tab-2"], last_active_tab_id: "tab-1" }],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "cargo", agent_status: "none" },
            { id: "tab-2", workspace_id: "ws-1", title: "claude", agent_status: "none" },
        ],
        active_workspace_id: "ws-1",
    });

    // agent_status wins over task_state; idle yields 250ms cadence.
    const idleRes = windowView.handleServerMessage({
        type: "tab_status",
        tab_id: "tab-1",
        status: "idle",
        runtime_status: { task_state: "blocked" },
    });
    assert.equal(idleRes.state.tabsById.get("tab-1").statusIcon, "idle");
    assert.equal(idleRes.state.statusAnimIntervalMs, 250);
    assert.equal(idleRes.effects.some((e) => e.type === "ensure_status_sprite"), true);
    assert.equal(idleRes.effects.some((e) => e.type === "render_tab_strip"), true);

    // task_state applies when agent_status is none; blocked yields 125ms cadence.
    const taskRes = windowView.handleServerMessage({
        type: "tab_status",
        tab_id: "tab-2",
        status: "none",
        runtime_status: { task_state: "blocked", task_name: "sudo" },
    });
    assert.equal(taskRes.state.tabsById.get("tab-2").statusIcon, "blocked");
    assert.equal(taskRes.state.statusAnimIntervalMs, 125);

    // Unknown status normalizes safely to none.
    const bogusRes = windowView.handleServerMessage({
        type: "tab_status",
        tab_id: "tab-1",
        status: "bogus",
        runtime_status: { task_state: "none" },
    });
    assert.equal(bogusRes.state.tabsById.get("tab-1").statusIcon, "none");

    // Foreground active tab notification is suppressed.
    const suppressed = windowView.handleServerMessage(
        {
            type: "desktop_notification",
            tab_id: "tab-1",
            title: "Claude",
            subtitle: "Needs approval",
            body: "Run?",
            slot_id: "agent:tab-1",
        },
        { isForegroundWindow: true },
    );
    assert.equal(suppressed.effects.some((e) => e.type === "notify"), false);

    // Background tab delivers with slotKey and subtitle + body, overwriting same slot.
    const bg1 = windowView.handleServerMessage(
        {
            type: "desktop_notification",
            tab_id: "tab-2",
            title: "Claude",
            subtitle: "Needs input",
            body: "Approve?",
            slot_id: "agent:tab-2",
        },
        { isForegroundWindow: true },
    );
    assert.equal(bg1.state.tabsById.get("tab-2").attention, true);
    assert.deepEqual(
        bg1.effects.find((e) => e.type === "notify"),
        {
            type: "notify",
            slotKey: "agent:tab-2",
            tabId: "tab-2",
            title: "Claude",
            body: "Needs input\nApprove?",
        },
    );

    const bg2 = windowView.handleServerMessage(
        {
            type: "desktop_notification",
            tab_id: "tab-2",
            title: "Claude",
            body: "Finished",
            slot_id: "agent:tab-2",
        },
        { isForegroundWindow: true },
    );
    assert.equal(bg2.state.notificationSlots.size, 1);
    assert.equal(bg2.effects.find((e) => e.type === "notify").body, "Finished");

    // Visible unfocused window delivers even for active tab.
    const unfocused = windowView.handleServerMessage(
        {
            type: "desktop_notification",
            tab_id: "tab-1",
            title: "Codex",
            body: "Check output",
            slot_id: "agent:tab-1",
        },
        { isForegroundWindow: false },
    );
    assert.equal(unfocused.effects.some((e) => e.type === "notify" && e.slotKey === "agent:tab-1"), true);

    // tab_attention false withdraws notifications for that tab.
    const cleared = windowView.handleServerMessage({ type: "tab_attention", tab_id: "tab-2", attention: false });
    assert.deepEqual(
        cleared.effects.find((e) => e.type === "withdraw_notifications"),
        { type: "withdraw_notifications", tabId: "tab-2", slotKeys: ["agent:tab-2"] },
    );
    assert.equal(cleared.state.notificationSlots.has("agent:tab-2"), false);

    // Clearing tab_status withdraws remaining slot; active tab focus regain withdraws tab-1.
    const focused = windowView.dispatch({ type: "focus_active_tab" });
    assert.deepEqual(focused.effects, [
        { type: "withdraw_notifications", tabId: "tab-1", slotKeys: ["agent:tab-1"] },
    ]);
    assert.equal(focused.state.notificationSlots.size, 0);
});

test("server_shutting_down, tab_exited, tab_resized, tab_reopened, clipboard_write, resync_required, and error effects", () => {
    const windowView = createWindowView();
    windowView.dispatch({ type: "start_session" });
    windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [{ id: "ws-1", name: "Work", tab_ids: ["t1"], last_active_tab_id: "t1" }],
        tabs: [{ id: "t1", workspace_id: "ws-1", title: "zsh" }],
        active_workspace_id: "ws-1",
        closed_tab_count: 1,
    });

    const resized = windowView.handleServerMessage({
        type: "tab_resized",
        tab_id: "t1",
        cols: 120,
        rows: 40,
        cell_w_px: 8,
        cell_h_px: 16,
    });
    assert.deepEqual(resized.state.tabSizes.get("t1"), { cols: 120, rows: 40, cell_w_px: 8, cell_h_px: 16 });
    assert.equal(resized.effects[0].type, "terminal_resized");

    const exitedAuto = windowView.handleServerMessage({ type: "tab_exited", tab_id: "t1", auto_closed: true });
    assert.deepEqual(exitedAuto.effects, [{ type: "send_control", msg: { type: "list_state" } }]);

    const exitedAbn = windowView.handleServerMessage({ type: "tab_exited", tab_id: "t1", code: 2, signal: "SIGTERM" });
    assert.deepEqual(exitedAbn.state.tabsById.get("t1").exit_state, {
        kind: "exited_abnormal",
        code: 2,
        signal: "SIGTERM",
    });
    assert.deepEqual(exitedAbn.effects, [{ type: "render_tab_strip" }, { type: "render_exit_banner" }]);

    const reopenedPending = windowView.handleServerMessage({
        type: "tab_reopened",
        tab_id: "t-new",
        workspace_id: "ws-2",
        closed_tab_count: 0,
    });
    assert.equal(reopenedPending.state.pendingReopenedTabId, "t-new");
    assert.equal(reopenedPending.state.closedTabCount, 0);
    assert.deepEqual(reopenedPending.effects, [{ type: "render_reopen_tab_btn" }]);

    const afterReopenSnap = windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [
            { id: "ws-1", name: "Work", tab_ids: ["t1"] },
            { id: "ws-2", name: "API", tab_ids: ["t-new"] },
        ],
        tabs: [
            { id: "t1", workspace_id: "ws-1", title: "zsh" },
            { id: "t-new", workspace_id: "ws-2", title: "api" },
        ],
        active_workspace_id: "ws-1",
    });
    assert.equal(afterReopenSnap.state.viewedWorkspaceId, "ws-2");
    assert.equal(afterReopenSnap.state.viewedTabId, "t-new");

    assert.deepEqual(windowView.handleServerMessage({ type: "clipboard_write", text: "copied" }).effects, [
        { type: "clipboard_write", text: "copied" },
    ]);
    assert.equal(
        windowView.handleServerMessage({ type: "resync_required", tab_id: "t1" }).effects[0].type,
        "terminal_resync_required",
    );
    assert.equal(
        windowView.handleServerMessage({ type: "error", code: "workspace_not_empty", message: "Busy" }).effects[0].type,
        "open_notice_modal",
    );
    assert.deepEqual(
        windowView.handleServerMessage({ type: "error", code: "boom", message: "Bad" }).effects,
        [{ type: "show_error_banner", message: "Bad" }],
    );

    const shutDisabled = windowView.handleServerMessage({ type: "server_shutting_down", reason: "remote_disabled" });
    assert.equal(shutDisabled.state.workspaces.length, 0);
    assert.equal(shutDisabled.state.tabsById.size, 0);
    assert.equal(shutDisabled.state.viewedTabId, null);
    assert.equal(shutDisabled.state.attachedTabId, null);
    assert.equal(shutDisabled.effects.some((e) => e.type === "withdraw_all_notifications"), true);
    assert.equal(shutDisabled.effects.some((e) => e.type === "clear_bootstrap_credentials"), true);
    assert.equal(shutDisabled.effects.some((e) => e.type === "disconnect_ws"), true);
    assert.equal(shutDisabled.effects.some((e) => e.type === "reset_terminal"), true);
    assert.equal(
        shutDisabled.effects.find((e) => e.type === "show_login").message,
        "The remote host turned off Remote Access. All remote tabs have been closed.",
    );

    const shutStopped = windowView.handleServerMessage({ type: "server_shutting_down", reason: "host_stopped" });
    assert.equal(
        shutStopped.effects.find((e) => e.type === "show_login").message,
        "The remote host stopped the dorat server. All remote tabs have been closed.",
    );
});

test("dispatch handles tab/workspace lifecycle, P1-3 close guard, reopen, move, delete guard, and inline rename", () => {
    const windowView = createWindowView();
    windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [
            { id: "ws-1", name: "Frontend", icon: "code", tab_ids: ["tab-1", "tab-2"], last_active_tab_id: "tab-1" },
            { id: "ws-2", name: "Empty", icon: "terminal", tab_ids: [], last_active_tab_id: null },
        ],
        tabs: [
            {
                id: "tab-1",
                workspace_id: "ws-1",
                title: "zsh",
                cwd: "/tmp/fe1",
                exit_state: { kind: "running" },
                agent_status: "none",
                runtime_status: { shell_state: "prompt", foreground_process: "zsh", foreground_is_child: false },
            },
            {
                id: "tab-2",
                workspace_id: "ws-1",
                title: "claude",
                cwd: "/tmp/fe2",
                exit_state: { kind: "running" },
                agent_status: "blocked",
                runtime_status: {
                    active_agent_name: "Claude Code",
                    foreground_process: "cargo",
                    foreground_is_child: true,
                    shell_state: "running",
                },
            },
        ],
        active_workspace_id: "ws-1",
        closed_tab_count: 2,
    });

    const target = { cols: 100, rows: 30, cell_w_px: 9, cell_h_px: 18 };

    // create_tab prefers explicit sourceTabId in target workspace, otherwise falls back to null on empty ws.
    const createFromSource = windowView.dispatch({
        type: "create_tab",
        workspaceId: "ws-1",
        sourceTabId: "tab-2",
        target,
        connected: true,
    });
    assert.deepEqual(createFromSource.effects, [
        {
            type: "send_control",
            msg: {
                type: "create_tab",
                workspace_id: "ws-1",
                source_tab_id: "tab-2",
                cwd: "/tmp/fe2",
                cols: 100,
                rows: 30,
                cell_w_px: 9,
                cell_h_px: 18,
            },
        },
    ]);

    const createEmpty = windowView.dispatch({
        type: "create_tab",
        workspaceId: "ws-2",
        target,
        connected: true,
    });
    assert.equal(createEmpty.effects[0].msg.source_tab_id, null);
    assert.equal(createEmpty.effects[0].msg.cwd, null);

    // P1-3 close guard: idle shell closes directly; active agent + child opens confirm modal.
    const closeIdle = windowView.dispatch({ type: "request_close_tab", tabId: "tab-1", connected: true });
    assert.deepEqual(closeIdle.effects, [{ type: "send_control", msg: { type: "close_tab", tab_id: "tab-1" } }]);

    const closeGuarded = windowView.dispatch({ type: "request_close_tab", tabId: "tab-2", connected: true });
    assert.equal(closeGuarded.state.confirmCloseTabId, "tab-2");
    const confirmFx = closeGuarded.effects.find((e) => e.type === "open_confirm_close_tab_modal");
    assert.ok(confirmFx);
    assert.match(confirmFx.detailRows[0], /Claude Code/);
    assert.match(confirmFx.detailRows[1], /cargo/);
    assert.match(confirmFx.detailRows[2], /\/tmp\/fe2/);

    const confirmedClose = windowView.dispatch({ type: "confirm_close_tab", connected: true });
    assert.equal(confirmedClose.state.confirmCloseTabId, null);
    assert.deepEqual(confirmedClose.effects.find((e) => e.type === "send_control"), {
        type: "send_control",
        msg: { type: "close_tab", tab_id: "tab-2" },
    });

    // Running shell command without child never exposes "zsh".
    windowView.handleServerMessage({
        type: "tab_status",
        tab_id: "tab-1",
        status: "none",
        runtime_status: { foreground_process: "zsh", foreground_is_child: false, shell_state: "running" },
    });
    const shellCmdGuard = windowView.dispatch({ type: "request_close_tab", tabId: "tab-1", connected: true });
    const shellDetail = shellCmdGuard.effects.find((e) => e.type === "open_confirm_close_tab_modal").detailRows[0];
    assert.doesNotMatch(shellDetail, /zsh/i);
    assert.match(shellDetail, /Running command/);
    windowView.dispatch({ type: "cancel_close_tab" });

    // reopen_closed_tab emits control with viewed workspace and target geometry.
    const reopen = windowView.dispatch({ type: "reopen_closed_tab", target, connected: true });
    assert.deepEqual(reopen.effects, [
        {
            type: "send_control",
            msg: {
                type: "reopen_closed_tab",
                workspace_id: "ws-1",
                cols: 100,
                rows: 30,
                cell_w_px: 9,
                cell_h_px: 18,
            },
        },
    ]);

    // move_tab_to_workspace rejects same/missing workspace, allows valid target.
    assert.deepEqual(
        windowView.dispatch({ type: "move_tab_to_workspace", tabId: "tab-2", targetWorkspaceId: "ws-1", connected: true }).effects,
        [],
    );
    assert.deepEqual(
        windowView.dispatch({ type: "move_tab_to_workspace", tabId: "tab-2", targetWorkspaceId: "ws-missing", connected: true }).effects,
        [],
    );
    assert.deepEqual(
        windowView.dispatch({ type: "move_tab_to_workspace", tabId: "tab-2", targetWorkspaceId: "ws-2", connected: true }).effects,
        [
            {
                type: "send_control",
                msg: { type: "move_tab_to_workspace", tab_id: "tab-2", target_workspace_id: "ws-2" },
            },
        ],
    );

    // Workspace delete guard blocks non-empty and confirms empty.
    const blockedDel = windowView.dispatch({ type: "request_delete_workspace", workspaceId: "ws-1", index: 0 });
    assert.equal(blockedDel.effects[0].type, "open_notice_modal");
    assert.match(blockedDel.effects[0].message, /2 active tabs/i);

    const allowedDel = windowView.dispatch({ type: "request_delete_workspace", workspaceId: "ws-2", index: 1 });
    assert.equal(allowedDel.state.confirmDeleteModalWsId, "ws-2");
    assert.equal(allowedDel.effects[0].type, "open_confirm_delete_modal");
    const confirmedDel = windowView.dispatch({ type: "confirm_delete_workspace", connected: true });
    assert.equal(confirmedDel.state.confirmDeleteModalWsId, null);
    assert.deepEqual(confirmedDel.effects.find((e) => e.type === "send_control"), {
        type: "send_control",
        msg: { type: "delete_workspace", workspace_id: "ws-2" },
    });

    // Inline tab rename normalizes whitespace and updates displayTitle.
    windowView.dispatch({ type: "begin_tab_rename", tabId: "tab-1", connected: true });
    assert.equal(windowView.getState().renamingTabId, "tab-1");
    windowView.dispatch({ type: "update_tab_rename_draft", value: "  Build Logs  " });
    assert.equal(windowView.getState().renamingDraftValue, "  Build Logs  ");
    const committed = windowView.dispatch({ type: "commit_tab_rename", tabId: "tab-1", rawTitle: "  Build Logs  " });
    assert.equal(committed.state.renamingTabId, null);
    assert.equal(committed.state.renamingDraftValue, null);
    assert.equal(committed.state.tabsById.get("tab-1").displayTitle, "Build Logs");
    assert.deepEqual(committed.effects[0], {
        type: "send_control",
        msg: { type: "rename_tab", tab_id: "tab-1", custom_title: "Build Logs" },
    });

    // Workspace create / rename / icon update.
    const createdWs = windowView.dispatch({ type: "create_workspace", name: "  API  ", iconId: "server", target, connected: true });
    assert.equal(createdWs.effects[0].msg.type, "create_workspace");
    assert.equal(createdWs.effects[0].msg.name, "API");
    assert.equal(createdWs.effects[0].msg.icon, "server");

    const renamedWs = windowView.dispatch({ type: "rename_workspace", workspaceId: "ws-1", name: "  Web  " });
    assert.equal(renamedWs.state.workspaces[0].displayLabel, "Web");
    assert.deepEqual(renamedWs.effects[0], {
        type: "send_control",
        msg: { type: "update_workspace", workspace_id: "ws-1", name: "Web" },
    });

    const iconWs = windowView.dispatch({ type: "update_workspace_icon", workspaceId: "ws-1", iconId: "globe" });
    assert.equal(iconWs.state.workspaces[0].icon, "globe");
    assert.deepEqual(iconWs.effects[0], {
        type: "send_control",
        msg: { type: "update_workspace", workspace_id: "ws-1", icon: "globe" },
    });
});

test("mobile A+/A- font zoom adjusts and clamps [10, 32] and persists across teardown", () => {
    const windowView = createWindowView({ fontSize: 14 });
    assert.equal(windowView.getState().fontSize, 14);

    const inc = windowView.dispatch({ type: "adjust_font_size", delta: 1 });
    assert.equal(inc.state.fontSize, 15);
    assert.deepEqual(inc.effects, [{ type: "set_terminal_font_size", fontSize: 15 }]);

    // Settings modal open emits render_settings on zoom change.
    windowView.getState().settingsModalOpen = true;
    const dec = windowView.dispatch({ type: "adjust_font_size", delta: -1 });
    assert.equal(dec.state.fontSize, 14);
    assert.deepEqual(dec.effects, [
        { type: "set_terminal_font_size", fontSize: 14 },
        { type: "render_settings" },
    ]);

    assert.equal(windowView.dispatch({ type: "set_font_size", size: 99 }).state.fontSize, 32);
    assert.equal(windowView.dispatch({ type: "set_font_size", size: 4 }).state.fontSize, 10);
    assert.equal(windowView.dispatch({ type: "set_font_size", size: 22 }).state.fontSize, 22);

    windowView.dispatch({ type: "teardown" });
    assert.equal(windowView.getState().fontSize, 22);

    const reset = windowView.dispatch({ type: "reset_font_size" });
    assert.equal(reset.state.fontSize, 14);
    assert.deepEqual(reset.effects, [{ type: "set_terminal_font_size", fontSize: 14 }]);
});

test("context menu and tab Workspace submenu position, flip, track current workspace, and sync across snapshots", () => {
    const windowView = createWindowView();
    windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [
            { id: "ws-1", name: "Frontend", icon: "code", tab_ids: ["tab-1", "tab-2"] },
            { id: "ws-2", name: "Backend", icon: "server", tab_ids: ["tab-3"] },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "zsh" },
            { id: "tab-2", workspace_id: "ws-1", title: "claude" },
            { id: "tab-3", workspace_id: "ws-2", title: "cargo" },
        ],
        active_workspace_id: "ws-1",
    });

    // Selection context menu clamps within viewport.
    const selMenu = windowView.dispatch({
        type: "open_context_menu",
        clientX: 990,
        clientY: 790,
        selectedText: "dorat",
        menuW: 180,
        menuH: 80,
        viewW: 1000,
        viewH: 800,
    });
    assert.deepEqual(selMenu.effects, [
        { type: "show_context_menu", left: 812, top: 712, selectedText: "dorat" },
    ]);

    // Tab context menu + submenu opening to the right.
    const tabMenu = windowView.dispatch({
        type: "open_tab_context_menu",
        tabId: "tab-2",
        clientX: 100,
        clientY: 36,
        menuW: 176,
        menuH: 110,
        viewW: 1024,
        viewH: 720,
        connected: true,
        isModalOpen: false,
    });
    assert.equal(tabMenu.state.contextMenu.kind, "tab");
    assert.equal(tabMenu.state.contextMenu.tabId, "tab-2");
    assert.equal(tabMenu.state.contextMenu.sourceWorkspaceId, "ws-1");

    const subRight = windowView.dispatch({
        type: "open_tab_workspace_submenu",
        parentRect: { left: 100, right: 276, top: 36 },
        anchorTop: 90,
        subW: 180,
        subH: 120,
        viewW: 1024,
        viewH: 720,
        focusFirst: true,
    });
    assert.deepEqual(subRight.effects, [
        {
            type: "show_tab_submenu",
            left: 280,
            top: 90,
            focusFirst: true,
            items: [
                { workspaceId: "ws-1", label: "Frontend", iconId: "code", isCurrent: true },
                { workspaceId: "ws-2", label: "Backend", iconId: "server", isCurrent: false },
            ],
        },
    ]);

    // Flips left near viewport edge.
    const subFlip = windowView.dispatch({
        type: "open_tab_workspace_submenu",
        parentRect: { left: 820, right: 996, top: 36 },
        anchorTop: 660,
        subW: 180,
        subH: 120,
        viewW: 1024,
        viewH: 720,
    });
    assert.equal(subFlip.effects[0].left, 636);
    assert.equal(subFlip.effects[0].top, 592);

    // Snapshot while submenu is open refreshes submenu; removing the tab closes the menu.
    const refreshed = windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [
            { id: "ws-1", name: "Frontend", icon: "code", tab_ids: ["tab-1", "tab-2"] },
            { id: "ws-2", name: "Backend", icon: "server", tab_ids: ["tab-3"] },
            { id: "ws-3", name: "Ops", icon: "terminal", tab_ids: [] },
        ],
        tabs: [
            { id: "tab-1", workspace_id: "ws-1", title: "zsh" },
            { id: "tab-2", workspace_id: "ws-1", title: "claude" },
            { id: "tab-3", workspace_id: "ws-2", title: "cargo" },
        ],
        active_workspace_id: "ws-1",
    });
    assert.equal(refreshed.effects.some((e) => e.type === "refresh_tab_submenu"), true);

    const closed = windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [{ id: "ws-1", name: "Frontend", icon: "code", tab_ids: ["tab-1"] }],
        tabs: [{ id: "tab-1", workspace_id: "ws-1", title: "zsh" }],
        active_workspace_id: "ws-1",
    });
    assert.equal(closed.state.contextMenu, null);
    assert.equal(closed.effects.some((e) => e.type === "hide_context_menu"), true);
});

test("open_search enforces strict http/https allowlist, RFC 3986 encoding, UTF-8 2048-byte cap, and noopener", () => {
    const windowView = createWindowView();
    windowView.handleServerMessage({
        type: "welcome",
        search_url_template: "https://duckduckgo.com/?q={query}",
    });

    const ok = windowView.dispatch({ type: "open_search", query: "  rust\n\tasync (tokio)! 中文  " });
    assert.deepEqual(ok.effects, [
        {
            type: "open_url",
            url: "https://duckduckgo.com/?q=rust%20async%20%28tokio%29%21%20%E4%B8%AD%E6%96%87",
            target: "_blank",
            features: "noopener,noreferrer",
        },
        { type: "focus_terminal" },
    ]);

    const longOk = windowView.dispatch({ type: "open_search", query: "汉".repeat(1000) });
    const url = longOk.effects[0].url;
    const encodedQuery = url.slice("https://duckduckgo.com/?q=".length);
    const decodedQuery = decodeURIComponent(encodedQuery);
    const byteLen = new TextEncoder().encode(decodedQuery).byteLength;
    assert.ok(byteLen <= 2048);
    assert.equal(byteLen % 3, 0);

    for (const badTemplate of [
        "javascript:alert({query})",
        "JAVASCRIPT:alert({query})",
        "file:///etc/passwd?q={query}",
        "data:text/html,{query}",
        "ftp://example.com/{query}",
        "https://example.com/search",
        "https://example.com/search?q={query}\nnewline",
        "https://example.com/search?q={query} space",
    ]) {
        windowView.handleServerMessage({ type: "welcome", search_url_template: badTemplate });
        const bad = windowView.dispatch({ type: "open_search", query: "hello" });
        assert.equal(bad.effects[0].type, "open_notice_modal", `expected reject for ${badTemplate}`);
    }

    windowView.handleServerMessage({ type: "welcome", search_url_template: "" });
    assert.equal(windowView.getState().searchUrlTemplate, "https://www.google.com/search?q={query}");
    const emptyQuery = windowView.dispatch({ type: "open_search", query: "   \n\t  " });
    assert.equal(emptyQuery.effects[0].type, "open_notice_modal");
});

test("attachments enforce clipboard text priority, batch limits, connGen guard, out-of-order assembly, and cancel", () => {
    const pngBytes = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x01, 0x02]);
    const windowView = createWindowView();
    windowView.dispatch({ type: "start_session" });
    windowView.handleServerMessage({
        type: "welcome",
        max_attachment_bytes: 10 * 1024 * 1024,
    });
    windowView.handleServerMessage({
        type: "state_snapshot",
        workspaces: [{ id: "ws-1", name: "Main", tab_ids: ["tab-1"], last_active_tab_id: "tab-1" }],
        tabs: [{ id: "tab-1", workspace_id: "ws-1", title: "zsh" }],
        active_workspace_id: "ws-1",
    });

    // Clipboard text/plain takes priority over images.
    const imgFile = { name: "screen.png", type: "image/png", size: 128 };
    const txtFile = { name: "notes.txt", type: "text/plain", size: 32 };
    assert.deepEqual(
        windowView.dispatch({
            type: "extract_clipboard_images",
            clipboardData: {
                getData: (m) => (m === "text/plain" ? "ls -la" : ""),
                items: [{ kind: "file", type: "image/png", getAsFile: () => imgFile }],
                files: [imgFile],
            },
        }).effects,
        [],
    );
    assert.deepEqual(
        windowView.dispatch({
            type: "extract_clipboard_images",
            clipboardData: {
                getData: () => "",
                items: [
                    { kind: "file", type: "text/plain", getAsFile: () => txtFile },
                    { kind: "file", type: "image/png", getAsFile: () => imgFile },
                ],
            },
        }).effects,
        [{ type: "upload_attachments", files: [imgFile] }],
    );
    assert.deepEqual(
        windowView.dispatch({
            type: "extract_clipboard_images",
            clipboardData: {
                getData: () => "",
                files: [txtFile, imgFile],
            },
        }).effects,
        [{ type: "upload_attachments", files: [imgFile] }],
    );

    // Stage 2 valid images, complete out of order.
    const connGen = windowView.getState().connGen;
    const staged = windowView.dispatch({
        type: "stage_attachments",
        connGen,
        targetTabId: "tab-1",
        files: [
            { name: "a.png", size: pngBytes.byteLength, bytes: pngBytes },
            { name: "", size: pngBytes.byteLength, bytes: pngBytes },
        ],
        connected: true,
        isModalOpen: false,
    });
    const uploads = staged.effects.filter((e) => e.type === "send_attachment_upload");
    assert.equal(uploads.length, 2);
    assert.equal(uploads[0].filenameHint, "a.png");
    assert.equal(uploads[1].filenameHint, "clipboard.png");

    const up2 = windowView.handleServerMessage({
        type: "attachment_uploaded",
        request_id: uploads[1].requestId,
        tab_id: "tab-1",
        escaped_path: "'/tmp/dorat-paste/img 2.png'",
    });
    assert.deepEqual(up2.effects, []);

    const up1 = windowView.handleServerMessage({
        type: "attachment_uploaded",
        request_id: uploads[0].requestId,
        tab_id: "tab-1",
        escaped_path: "/tmp/dorat-paste/img1.png",
    });
    assert.deepEqual(up1.effects, [
        {
            type: "paste_terminal",
            text: "/tmp/dorat-paste/img1.png '/tmp/dorat-paste/img 2.png' ",
            focusIfDesktop: true,
        },
    ]);

    // Upload failure surfaces error banner without pasting.
    const stagedFail = windowView.dispatch({
        type: "stage_attachments",
        connGen,
        targetTabId: "tab-1",
        files: [{ name: "bad.png", size: pngBytes.byteLength, bytes: pngBytes }],
        connected: true,
        isModalOpen: false,
    });
    const failReqId = stagedFail.effects[0].requestId;
    const failedRes = windowView.handleServerMessage({
        type: "attachment_upload_failed",
        request_id: failReqId,
        tab_id: "tab-1",
        code: "too_large",
        message: "File too large",
    });
    assert.equal(failedRes.effects.some((e) => e.type === "paste_terminal"), false);
    assert.equal(failedRes.effects.some((e) => e.type === "show_error_banner"), true);

    // Stale connGen aborts staging cleanly.
    const stale = windowView.dispatch({
        type: "stage_attachments",
        connGen: connGen - 1,
        targetTabId: "tab-1",
        files: [{ name: "a.png", size: pngBytes.byteLength, bytes: pngBytes }],
        connected: true,
        isModalOpen: false,
    });
    assert.deepEqual(stale.effects, []);

    // Disconnect cancels in-flight batch and ignores late uploaded response.
    const inflight = windowView.dispatch({
        type: "stage_attachments",
        connGen,
        targetTabId: "tab-1",
        files: [{ name: "c.png", size: pngBytes.byteLength, bytes: pngBytes }],
        connected: true,
        isModalOpen: false,
    });
    const inflightReqId = inflight.effects[0].requestId;
    const disc = windowView.dispatch({ type: "connection_status", status: "disconnected" });
    assert.notEqual(disc.state.connGen, connGen);
    assert.equal(disc.effects.some((e) => e.type === "show_error_banner"), true);
    assert.deepEqual(
        windowView.handleServerMessage({
            type: "attachment_uploaded",
            request_id: inflightReqId,
            tab_id: "tab-1",
            escaped_path: "/tmp/stale.png",
        }).effects,
        [],
    );

    // Unsupported server (maxAttachmentBytes = 0) emits server_unsupported error banner.
    windowView.handleServerMessage({ type: "welcome", max_attachment_bytes: 0 });
    const unsup = windowView.dispatch({
        type: "stage_attachments",
        connGen: windowView.getState().connGen,
        targetTabId: "tab-1",
        files: [{ name: "c.png", size: pngBytes.byteLength, bytes: pngBytes }],
        connected: true,
        isModalOpen: false,
    });
    assert.match(unsup.effects[0].message, /does not support/i);
});

test("LiveCodes bootstrap auth, endpoint rotation, logout, and auth_lost sync credentials and terminal state", () => {
    const windowView = createWindowView();
    windowView.dispatch({ type: "start_session" });

    const cap = windowView.dispatch({ type: "bootstrap_token_captured", token: "tok-1" });
    assert.equal(cap.state.bootstrapSessionToken, "tok-1");
    assert.deepEqual(cap.effects, [{ type: "sync_bootstrap_token", token: "tok-1" }]);

    windowView.dispatch({
        type: "bootstrap_endpoint_changed",
        apiBase: "https://tunnel-b.tunnl.gg///",
        sessionToken: "tok-2",
    });
    assert.equal(windowView.getState().bootstrapApiBase, "https://tunnel-b.tunnl.gg");
    assert.equal(windowView.getState().bootstrapSessionToken, "tok-2");

    const cleared = windowView.dispatch({ type: "bootstrap_credentials_cleared" });
    assert.equal(cleared.state.bootstrapSessionToken, null);
    assert.deepEqual(cleared.effects, [{ type: "clear_bootstrap_credentials" }]);

    // WS Close 1008 maps to revoked credentials, clears bootstrap creds, and withdraws notifications.
    windowView.dispatch({ type: "bootstrap_token_captured", token: "tok-3" });
    const revoked = windowView.dispatch({ type: "auth_lost", code: 1008 });
    assert.equal(revoked.state.bootstrapSessionToken, null);
    assert.equal(revoked.effects.some((e) => e.type === "clear_bootstrap_credentials"), true);
    assert.equal(revoked.effects.some((e) => e.type === "withdraw_all_notifications"), true);
    assert.equal(
        revoked.effects.find((e) => e.type === "show_login").message,
        "Remote credentials are no longer valid (password changed). Please log in again.",
    );

    // Non-1008 auth_lost maps to session expired.
    const expired = windowView.dispatch({ type: "auth_lost", code: 4401 });
    assert.equal(
        expired.effects.find((e) => e.type === "show_login").message,
        "Session expired. Please log in again.",
    );

    // logout resets session and clears bootstrap credentials.
    windowView.dispatch({ type: "start_session" });
    windowView.dispatch({ type: "bootstrap_token_captured", token: "tok-4" });
    const out = windowView.dispatch({ type: "logout" });
    assert.equal(out.state.sessionActive, false);
    assert.equal(out.state.bootstrapSessionToken, null);
    assert.equal(out.effects.some((e) => e.type === "clear_bootstrap_credentials"), true);
    assert.equal(out.effects.some((e) => e.type === "withdraw_all_notifications"), true);
    assert.equal(out.effects.find((e) => e.type === "show_login").message, "");
});
