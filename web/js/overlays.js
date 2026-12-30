import { t } from "./i18n.js";
import {
    WORKSPACE_ICONS,
    resolveWorkspaceIcon,
    pickRandomWorkspaceIconId,
    createWorkspaceIconSvg,
    createUiIconSvg,
} from "./icons.js";

export function createOverlayController({
    dom,
    state,
    windowView,
    executeEffects,
    getWsClient,
    getTerminalPane,
    getLocalTarget,
    getViewedWorkspace,
    isCoarsePointer,
    copyToClipboard,
    beginInlineTabRename,
}) {
    const cleanups = [];
    const listen = (el, type, fn) => {
        el.addEventListener(type, fn);
        cleanups.push(() => el.removeEventListener(type, fn));
    };

    function isAnyModalOpen() {
        return Boolean(
            !dom.workspaceModal.hidden ||
                !dom.pasteModal.hidden ||
                !dom.wsRenameModal.hidden ||
                (dom.wsIconModal && !dom.wsIconModal.hidden) ||
                !dom.confirmDeleteModal.hidden ||
                (dom.confirmCloseTabModal && !dom.confirmCloseTabModal.hidden) ||
                !dom.noticeModal.hidden ||
                !dom.settingsModal.hidden,
        );
    }

    function buildIconGridElement(selectedIconId, captionEl, onSelect) {
        const activeMeta = resolveWorkspaceIcon(selectedIconId);
        const formatCaption = (m) => `${m.label} · ${m.category}`;
        if (captionEl) {
            captionEl.textContent = formatCaption(activeMeta);
        }
        const grid = document.createElement("div");
        grid.className = "ws-icon-grid";
        grid.setAttribute("role", "grid");
        grid.setAttribute("aria-label", t("workspace.choose_icon_aria"));
        for (const icon of WORKSPACE_ICONS) {
            const btn = document.createElement("button");
            btn.type = "button";
            btn.className = "ws-icon-cell";
            const isSelected = icon.id === activeMeta.id;
            btn.classList.toggle("is-selected", isSelected);
            btn.title = `${icon.label} (${icon.category})`;
            btn.setAttribute("aria-label", icon.label);
            btn.setAttribute("aria-pressed", isSelected ? "true" : "false");
            btn.dataset.iconId = icon.id;
            btn.appendChild(createWorkspaceIconSvg(icon.id, 20));
            if (captionEl) {
                btn.addEventListener("mouseenter", () => {
                    captionEl.textContent = formatCaption(icon);
                });
                btn.addEventListener("focus", () => {
                    captionEl.textContent = formatCaption(icon);
                });
                btn.addEventListener("mouseleave", () => {
                    captionEl.textContent = formatCaption(activeMeta);
                });
                btn.addEventListener("blur", () => {
                    captionEl.textContent = formatCaption(activeMeta);
                });
            }
            btn.addEventListener("click", (e) => {
                e.stopPropagation();
                onSelect(icon.id);
            });
            grid.appendChild(btn);
        }
        return grid;
    }

    function positionWorkspacePopover() {
        if (!dom.wsPopover || !dom.wsPickerBtn) {
            return;
        }
        const rect = dom.wsPickerBtn.getBoundingClientRect?.();
        if (!rect || (rect.width === 0 && rect.height === 0)) {
            return;
        }
        const top = Math.max(8, Math.round(rect.bottom + 6));
        const maxLeft = Math.max(8, (globalThis.innerWidth || 360) - 324);
        dom.wsPopover.style.top = `${top}px`;
        dom.wsPopover.style.left = `${Math.min(maxLeft, Math.max(8, Math.round(rect.left)))}px`;
    }

    function renderWorkspaceButton() {
        if (!dom.wsPickerBtn) {
            return;
        }
        const currentWs = getViewedWorkspace();
        const iconMeta = resolveWorkspaceIcon(currentWs?.icon);
        dom.wsPickerBtn.replaceChildren(createWorkspaceIconSvg(iconMeta.id, 20));
        if (currentWs) {
            const wsLabel = currentWs.displayLabel || "Workspace";
            const tabCount = Array.isArray(currentWs.tab_ids) ? currentWs.tab_ids.length : 0;
            const tabCountLabel =
                tabCount === 1
                    ? t("workspace.tab_count_one")
                    : t("workspace.tab_count_other", { count: tabCount });
            dom.wsPickerBtn.title = t("workspace.button_title", { name: wsLabel });
            dom.wsPickerBtn.setAttribute(
                "aria-label",
                t("workspace.button_aria", { name: wsLabel, tabs: tabCountLabel }),
            );
        } else {
            const label = t("topbar.workspaces");
            dom.wsPickerBtn.title = label;
            dom.wsPickerBtn.setAttribute("aria-label", label);
        }
        dom.wsPickerBtn.setAttribute("aria-expanded", state.popoverOpen ? "true" : "false");
        dom.wsPickerBtn.classList.toggle("is-open", state.popoverOpen);
    }

    function openWorkspacePopover() {
        hideContextMenuDom();
        state.popoverOpen = true;
        renderWorkspaceButton();
        renderWorkspacePopover();
        positionWorkspacePopover();
    }

    function closeWorkspacePopover({ restoreFocus = false } = {}) {
        if (!state.popoverOpen && dom.wsPopover?.hidden) {
            return;
        }
        state.popoverOpen = false;
        state.iconPickerWsId = null;
        renderWorkspaceButton();
        if (dom.wsPopover) {
            dom.wsPopover.hidden = true;
        }
        if (restoreFocus) {
            dom.wsPickerBtn?.focus();
        }
    }

    function hideTabWorkspaceSubmenuDom() {
        if (dom.tabContextSubmenu) {
            dom.tabContextSubmenu.hidden = true;
            dom.tabContextSubmenu.replaceChildren();
        }
        if (dom.tabCtxMoveBtn) {
            dom.tabCtxMoveBtn.classList.remove("is-submenu-open");
            dom.tabCtxMoveBtn.setAttribute("aria-expanded", "false");
        }
    }

    function hideContextMenuDom() {
        hideTabWorkspaceSubmenuDom();
        if (dom.contextMenu) {
            dom.contextMenu.hidden = true;
        }
        if (dom.tabContextMenu) {
            dom.tabContextMenu.hidden = true;
        }
    }

    function renderTabSubmenuItems(items, { focusFirst = false } = {}) {
        if (!dom.tabContextSubmenu || !dom.tabCtxMoveBtn) {
            return;
        }
        dom.tabCtxMoveBtn.classList.add("is-submenu-open");
        dom.tabCtxMoveBtn.setAttribute("aria-expanded", "true");
        const fragment = document.createDocumentFragment();
        let firstEnabledBtn = null;
        const tabId = state.contextMenu?.kind === "tab" ? state.contextMenu.tabId : null;
        for (const item of items) {
            const btn = document.createElement("button");
            btn.type = "button";
            btn.className = "context-menu-item";
            btn.setAttribute("role", "menuitem");
            btn.disabled = item.isCurrent;
            const label = document.createElement("span");
            label.className = "context-menu-label";
            label.textContent = item.label;
            btn.append(createWorkspaceIconSvg(item.iconId, 16), label);
            if (item.isCurrent) {
                const check = document.createElement("span");
                check.className = "context-menu-trailing";
                check.textContent = "✓";
                btn.appendChild(check);
            } else {
                if (!firstEnabledBtn) {
                    firstEnabledBtn = btn;
                }
                btn.addEventListener("click", (e) => {
                    e.stopPropagation();
                    executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
                    executeEffects(
                        windowView.dispatch({
                            type: "move_tab_to_workspace",
                            tabId,
                            targetWorkspaceId: item.workspaceId,
                            connected: Boolean(getWsClient()?.isConnected()),
                        }).effects,
                    );
                });
            }
            fragment.appendChild(btn);
        }
        dom.tabContextSubmenu.replaceChildren(fragment);
        dom.tabContextSubmenu.hidden = false;
        if (focusFirst && firstEnabledBtn) {
            firstEnabledBtn.focus();
        }
    }

    function openTabWorkspaceSubmenu({ focusFirst = false } = {}) {
        if (state.contextMenu?.kind !== "tab" || !dom.tabContextMenu || !dom.tabCtxMoveBtn) {
            return;
        }
        const parentRect = dom.tabContextMenu.getBoundingClientRect?.() ?? {
            left: 8,
            right: 184,
            top: 8,
        };
        const moveBtnRect = dom.tabCtxMoveBtn.getBoundingClientRect?.() ?? { top: parentRect.top };
        const subRect = dom.tabContextSubmenu?.getBoundingClientRect?.() ?? { width: 176, height: 80 };
        executeEffects(
            windowView.dispatch({
                type: "open_tab_workspace_submenu",
                parentRect,
                anchorTop: (moveBtnRect.top || parentRect.top) - 5,
                subW: subRect.width || 176,
                subH: subRect.height || 80,
                viewW: globalThis.innerWidth || 360,
                viewH: globalThis.innerHeight || 360,
                focusFirst,
            }).effects,
        );
    }

    function openWorkspaceRenameModal(ws) {
        if (!ws) {
            return;
        }
        closeWorkspacePopover();
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        state.renameModalWsId = ws.id;
        dom.wsRenameInput.value = ws.name || "";
        dom.wsRenameModal.hidden = false;
        dom.wsRenameInput.focus();
        dom.wsRenameInput.select();
    }

    function closeWorkspaceRenameModal() {
        state.renameModalWsId = null;
        dom.wsRenameModal.hidden = true;
        dom.wsRenameInput.value = "";
    }

    function openWorkspaceIconModal(ws, index = 0) {
        if (!ws || !dom.wsIconModal || !dom.wsIconModalGrid) {
            return;
        }
        closeWorkspacePopover();
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        state.iconPickerWsId = ws.id;
        const iconMeta = resolveWorkspaceIcon(ws.icon);
        if (dom.wsIconModalTitle) {
            dom.wsIconModalTitle.textContent = t("workspace.choose_icon_for", {
                name: ws.displayLabel || "Workspace",
            });
        }
        const grid = buildIconGridElement(iconMeta.id, dom.wsIconModalCaption, (chosenId) => {
            executeEffects(
                windowView.dispatch({ type: "update_workspace_icon", workspaceId: ws.id, iconId: chosenId })
                    .effects,
            );
            closeWorkspaceIconModal();
        });
        dom.wsIconModalGrid.replaceChildren(grid);
        dom.wsIconModal.hidden = false;
        dom.wsIconModalCancelBtn?.focus();
    }

    function closeWorkspaceIconModal() {
        state.iconPickerWsId = null;
        if (dom.wsIconModal) {
            dom.wsIconModal.hidden = true;
        }
        dom.wsIconModalGrid?.replaceChildren();
    }

    function openNoticeModal(title, message) {
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        dom.noticeTitle.textContent = title || t("common.notice");
        dom.noticeMessage.textContent = message || "";
        dom.noticeModal.hidden = false;
        dom.noticeOkBtn.focus();
    }

    function closeNoticeModal() {
        state.noticeModal = null;
        dom.noticeModal.hidden = true;
    }

    function closeConfirmDeleteModal() {
        state.confirmDeleteModalWsId = null;
        dom.confirmDeleteModal.hidden = true;
    }

    function closeConfirmCloseTabModal({ restoreFocus = false } = {}) {
        state.confirmCloseTabId = null;
        if (dom.confirmCloseTabModal) {
            dom.confirmCloseTabModal.hidden = true;
        }
        dom.confirmCloseTabDetails?.replaceChildren();
        if (restoreFocus && !isCoarsePointer()) {
            getTerminalPane()?.focus();
        }
    }

    function openWorkspaceModal({ reopenPopover = false } = {}) {
        closeWorkspacePopover();
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        state.reopenPopoverAfterWorkspaceModal = Boolean(reopenPopover);
        dom.workspaceNameInput.value = "";
        state.modalSelectedIconId = pickRandomWorkspaceIconId(state.workspaces.map((w) => w.icon));
        state.modalIconPickerOpen = false;
        renderWorkspaceModalIconPicker();
        dom.workspaceModal.hidden = false;
        dom.workspaceNameInput.focus();
    }

    function closeWorkspaceModal() {
        dom.workspaceModal.hidden = true;
        dom.workspaceNameInput.value = "";
        state.modalIconPickerOpen = false;
        renderWorkspaceModalIconPicker();
    }

    function openPasteModal() {
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        dom.pasteTextarea.value = "";
        dom.pasteModal.hidden = false;
        dom.pasteTextarea.focus();
    }

    function closePasteModal() {
        dom.pasteModal.hidden = true;
        dom.pasteTextarea.value = "";
        getTerminalPane()?.focus();
    }

    function renderSettingsModalContent() {
        const fontSize = getTerminalPane()?.getFontSize?.() ?? state.fontSize;
        if (dom.settingsFontValue) {
            dom.settingsFontValue.textContent = `${fontSize}px`;
        }
        if (dom.settingsSearchTemplate) {
            dom.settingsSearchTemplate.textContent = state.searchUrlTemplate;
        }
        if (dom.settingsFitBtn) {
            dom.settingsFitBtn.disabled = !state.viewedTabId || !getWsClient()?.isConnected();
        }
        if (dom.settingsServerInfo) {
            if (state.serverInfo && getWsClient()?.isConnected()) {
                const ver = state.serverInfo.serverVersion || "dorat";
                const vt = state.serverInfo.vtBuildId ? ` · ${state.serverInfo.vtBuildId}` : "";
                dom.settingsServerInfo.textContent = t("settings.connected_info", {
                    info: `${ver}${vt}`,
                });
            } else {
                dom.settingsServerInfo.textContent = t("settings.disconnected");
            }
        }
    }

    function openSettingsModal() {
        closeWorkspacePopover();
        executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
        state.settingsModalOpen = true;
        renderSettingsModalContent();
        dom.settingsModal.hidden = false;
        dom.settingsDoneBtn?.focus();
    }

    function closeSettingsModal() {
        state.settingsModalOpen = false;
        dom.settingsModal.hidden = true;
    }

    function renderWorkspacePopover() {
        if (!dom.wsPopover || !dom.wsPopoverList) {
            return;
        }
        dom.wsPopover.hidden = !state.popoverOpen;
        if (dom.wsPopoverNewBtn) {
            dom.wsPopoverNewBtn.disabled = !getWsClient()?.isConnected();
        }
        if (!state.popoverOpen) {
            return;
        }
        if (state.workspaces.length === 0) {
            const empty = document.createElement("div");
            empty.className = "ws-popover-empty";
            empty.textContent = t("workspace.empty_list");
            dom.wsPopoverList.replaceChildren(empty);
            return;
        }

        const fragment = document.createDocumentFragment();
        const connected = Boolean(getWsClient()?.isConnected());
        for (let i = 0; i < state.workspaces.length; i++) {
            const ws = state.workspaces[i];
            const wsLabel = ws.displayLabel || "Workspace";
            const tabCount = Array.isArray(ws.tab_ids) ? ws.tab_ids.length : 0;
            const iconMeta = resolveWorkspaceIcon(ws.icon);

            const group = document.createElement("div");
            group.className = "ws-row-group";
            const row = document.createElement("div");
            row.className = "ws-row";
            row.classList.toggle("is-active", ws.id === state.viewedWorkspaceId);

            const iconBtn = document.createElement("button");
            iconBtn.type = "button";
            iconBtn.className = "ws-row-icon-btn";
            iconBtn.title = t("workspace.change_icon_title", { icon: iconMeta.label });
            iconBtn.setAttribute("aria-label", t("workspace.change_icon_aria", { name: wsLabel }));
            iconBtn.appendChild(createWorkspaceIconSvg(iconMeta.id, 20));
            iconBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                openWorkspaceIconModal(ws, i);
            });
            row.appendChild(iconBtn);

            const mainBtn = document.createElement("button");
            mainBtn.type = "button";
            mainBtn.className = "ws-row-main";
            mainBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                executeEffects(windowView.dispatch({ type: "select_workspace", workspaceId: ws.id }).effects);
                closeWorkspacePopover();
            });
            const nameSpan = document.createElement("span");
            nameSpan.className = "ws-row-name";
            nameSpan.textContent = wsLabel;
            mainBtn.append(nameSpan);
            row.appendChild(mainBtn);

            const actions = document.createElement("div");
            actions.className = "ws-row-actions";

            const renameBtn = document.createElement("button");
            renameBtn.type = "button";
            renameBtn.className = "ws-row-action-btn";
            renameBtn.title = t("workspace.rename_action");
            renameBtn.setAttribute("aria-label", t("workspace.rename_aria", { name: wsLabel }));
            renameBtn.appendChild(createUiIconSvg("rename", 15));
            renameBtn.disabled = !connected;
            renameBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                openWorkspaceRenameModal(ws);
            });

            const deleteBtn = document.createElement("button");
            deleteBtn.type = "button";
            deleteBtn.className = "ws-row-action-btn is-danger";
            deleteBtn.title =
                tabCount > 0 ? t("workspace.close_tabs_before_delete") : t("workspace.delete_action");
            deleteBtn.setAttribute("aria-label", t("workspace.delete_aria", { name: wsLabel }));
            deleteBtn.appendChild(createUiIconSvg("trash", 15));
            deleteBtn.disabled = !connected;
            deleteBtn.addEventListener("click", (e) => {
                e.stopPropagation();
                executeEffects(
                    windowView.dispatch({ type: "request_delete_workspace", workspaceId: ws.id, index: i })
                        .effects,
                );
            });

            actions.append(renameBtn, deleteBtn);
            row.appendChild(actions);
            group.appendChild(row);
            fragment.appendChild(group);
        }
        dom.wsPopoverList.replaceChildren(fragment);
    }

    function renderWorkspaceModalIconPicker() {
        if (!dom.workspaceModalIconBtn) {
            return;
        }
        const meta = resolveWorkspaceIcon(state.modalSelectedIconId);
        dom.workspaceModalIconPreview?.replaceChildren(createWorkspaceIconSvg(meta.id, 20));
        if (dom.workspaceModalIconLabel) {
            dom.workspaceModalIconLabel.textContent = meta.label;
        }
        dom.workspaceModalIconBtn.setAttribute(
            "aria-expanded",
            state.modalIconPickerOpen ? "true" : "false",
        );
        if (dom.workspaceModalIconGrid) {
            dom.workspaceModalIconGrid.hidden = !state.modalIconPickerOpen;
        }
        if (state.modalIconPickerOpen && dom.workspaceModalIconCells) {
            const grid = buildIconGridElement(meta.id, dom.workspaceModalIconCaption, (chosenId) => {
                state.modalSelectedIconId = chosenId;
                state.modalIconPickerOpen = false;
                renderWorkspaceModalIconPicker();
            });
            dom.workspaceModalIconCells.replaceChildren(...grid.childNodes);
        }
    }

    function execute(fx) {
        switch (fx.type) {
            case "render_workspace_button":
                renderWorkspaceButton();
                return true;
            case "render_workspace_popover":
                renderWorkspacePopover();
                return true;
            case "render_settings":
                renderSettingsModalContent();
                return true;
            case "show_context_menu":
                if (dom.contextMenu) {
                    closeWorkspacePopover();
                    hideContextMenuDom();
                    dom.contextMenu.hidden = false;
                    dom.contextMenu.style.left = `${fx.left}px`;
                    dom.contextMenu.style.top = `${fx.top}px`;
                    dom.ctxCopyBtn?.focus();
                }
                return true;
            case "show_tab_context_menu":
                if (dom.tabContextMenu) {
                    closeWorkspacePopover();
                    hideContextMenuDom();
                    dom.tabContextMenu.hidden = false;
                    dom.tabContextMenu.style.left = `${fx.left}px`;
                    dom.tabContextMenu.style.top = `${fx.top}px`;
                    dom.tabCtxNewBtn?.focus();
                }
                return true;
            case "show_tab_submenu":
                renderTabSubmenuItems(fx.items, { focusFirst: fx.focusFirst });
                if (dom.tabContextSubmenu) {
                    dom.tabContextSubmenu.style.left = `${fx.left}px`;
                    dom.tabContextSubmenu.style.top = `${fx.top}px`;
                }
                return true;
            case "refresh_tab_submenu":
                renderTabSubmenuItems(fx.items);
                return true;
            case "hide_tab_submenu":
                hideTabWorkspaceSubmenuDom();
                return true;
            case "hide_context_menu":
                hideContextMenuDom();
                return true;
            case "close_workspace_popover":
                closeWorkspacePopover();
                return true;
            case "open_notice_modal":
                openNoticeModal(fx.title, fx.message);
                return true;
            case "open_confirm_delete_modal":
                closeWorkspacePopover();
                hideContextMenuDom();
                dom.confirmDeleteTitle.textContent = fx.title;
                dom.confirmDeleteMessage.textContent = fx.message;
                dom.confirmDeleteModal.hidden = false;
                dom.confirmDeleteCancelBtn.focus();
                return true;
            case "close_delete_modal":
                closeConfirmDeleteModal();
                return true;
            case "close_rename_modal":
                closeWorkspaceRenameModal();
                return true;
            case "open_confirm_close_tab_modal":
                if (dom.confirmCloseTabModal) {
                    closeWorkspacePopover();
                    hideContextMenuDom();
                    if (dom.confirmCloseTabTitle) {
                        dom.confirmCloseTabTitle.textContent = fx.title;
                    }
                    if (dom.confirmCloseTabPrompt) {
                        dom.confirmCloseTabPrompt.textContent = fx.prompt;
                    }
                    if (dom.confirmCloseTabDetails) {
                        const detailItems = fx.detailRows.map((line) => {
                            const li = document.createElement("li");
                            li.className = "close-guard-detail-row";
                            li.textContent = line;
                            return li;
                        });
                        dom.confirmCloseTabDetails.replaceChildren(...detailItems);
                    }
                    dom.confirmCloseTabModal.hidden = false;
                    dom.confirmCloseTabConfirmBtn?.focus();
                }
                return true;
            case "close_confirm_close_tab_modal":
                closeConfirmCloseTabModal({ restoreFocus: Boolean(fx.restoreFocus) });
                return true;
            case "close_overlays":
                hideContextMenuDom();
                closeWorkspacePopover();
                closeWorkspaceModal();
                closeWorkspaceRenameModal();
                closeWorkspaceIconModal();
                closeConfirmDeleteModal();
                closeConfirmCloseTabModal();
                closeNoticeModal();
                closeSettingsModal();
                closePasteModal();
                dom.exitBanner.hidden = true;
                return true;
            default:
                return false;
        }
    }

    function closeTopmost() {
        if (state.contextMenu) {
            executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
            getTerminalPane()?.focus();
        } else if (!dom.noticeModal.hidden) {
            closeNoticeModal();
        } else if (dom.confirmCloseTabModal && !dom.confirmCloseTabModal.hidden) {
            executeEffects(
                windowView.dispatch({ type: "cancel_close_tab", restoreFocus: true }).effects,
            );
        } else if (!dom.confirmDeleteModal.hidden) {
            closeConfirmDeleteModal();
        } else if (!dom.wsRenameModal.hidden) {
            closeWorkspaceRenameModal();
        } else if (dom.wsIconModal && !dom.wsIconModal.hidden) {
            closeWorkspaceIconModal();
        } else if (!dom.settingsModal.hidden) {
            closeSettingsModal();
        } else if (!dom.workspaceModal.hidden) {
            closeWorkspaceModal();
        } else if (!dom.pasteModal.hidden) {
            closePasteModal();
        } else if (state.popoverOpen) {
            closeWorkspacePopover({ restoreFocus: true });
        }
    }

    listen(dom.wsPickerBtn, "click", (e) => {
        e.stopPropagation();
        if (state.popoverOpen) {
            closeWorkspacePopover();
        } else {
            openWorkspacePopover();
        }
    });

    listen(dom.wsPopoverNewBtn, "click", (e) => {
        e.stopPropagation();
        openWorkspaceModal({ reopenPopover: true });
    });

    listen(dom.workspaceModalIconBtn, "click", () => {
        state.modalIconPickerOpen = !state.modalIconPickerOpen;
        renderWorkspaceModalIconPicker();
    });

    if (dom.settingsBtn) {
        listen(dom.settingsBtn, "click", (e) => {
            e.stopPropagation();
            if (state.settingsModalOpen) {
                closeSettingsModal();
            } else {
                openSettingsModal();
            }
        });
    }

    if (dom.ctxCopyBtn) {
        listen(dom.ctxCopyBtn, "click", async (e) => {
            e.stopPropagation();
            const text = state.contextMenu?.selectedText || "";
            executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
            await copyToClipboard(text);
            getTerminalPane()?.focus();
        });
    }
    if (dom.ctxSearchBtn) {
        listen(dom.ctxSearchBtn, "click", (e) => {
            e.stopPropagation();
            const query = state.contextMenu?.selectedText || "";
            executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
            executeEffects(windowView.dispatch({ type: "open_search", query }).effects);
        });
    }
    if (dom.contextMenu) {
        listen(dom.contextMenu, "keydown", (e) => {
            if (e.key === "ArrowDown" || e.key === "ArrowUp") {
                e.preventDefault();
                const items = [dom.ctxCopyBtn, dom.ctxSearchBtn].filter(Boolean);
                const idx = items.indexOf(document.activeElement);
                const nextIdx =
                    e.key === "ArrowDown"
                        ? (idx + 1) % items.length
                        : (idx - 1 + items.length) % items.length;
                items[nextIdx]?.focus();
            } else if (e.key === "Escape") {
                e.preventDefault();
                executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
                getTerminalPane()?.focus();
            }
        });
    }

    if (dom.tabCtxNewBtn) {
        listen(dom.tabCtxNewBtn, "pointerenter", () => {
            if (state.contextMenu?.kind === "tab" && state.contextMenu.submenuOpen) {
                executeEffects(windowView.dispatch({ type: "close_tab_workspace_submenu" }).effects);
            }
        });
    }
    if (dom.tabCtxRenameBtn) {
        listen(dom.tabCtxRenameBtn, "pointerenter", () => {
            if (state.contextMenu?.kind === "tab" && state.contextMenu.submenuOpen) {
                executeEffects(windowView.dispatch({ type: "close_tab_workspace_submenu" }).effects);
            }
        });
    }
    if (dom.tabCtxMoveBtn) {
        listen(dom.tabCtxMoveBtn, "pointerenter", () => {
            if (state.contextMenu?.kind === "tab") {
                openTabWorkspaceSubmenu();
            }
        });
    }
    if (dom.tabCtxNewBtn) {
        listen(dom.tabCtxNewBtn, "click", (e) => {
            e.stopPropagation();
            const ctx = state.contextMenu?.kind === "tab" ? state.contextMenu : null;
            executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
            if (ctx?.sourceWorkspaceId) {
                executeEffects(
                    windowView.dispatch({
                        type: "create_tab",
                        workspaceId: ctx.sourceWorkspaceId,
                        sourceTabId: ctx.tabId,
                        target: getLocalTarget(),
                        connected: Boolean(getWsClient()?.isConnected()),
                    }).effects,
                );
            }
        });
    }
    if (dom.tabCtxRenameBtn) {
        listen(dom.tabCtxRenameBtn, "click", (e) => {
            e.stopPropagation();
            const ctx = state.contextMenu?.kind === "tab" ? state.contextMenu : null;
            executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
            if (ctx?.tabId) {
                beginInlineTabRename(ctx.tabId);
            }
        });
    }
    if (dom.tabCtxMoveBtn) {
        listen(dom.tabCtxMoveBtn, "click", (e) => {
            e.stopPropagation();
            if (state.contextMenu?.kind === "tab") {
                openTabWorkspaceSubmenu({ focusFirst: true });
            }
        });
    }
    if (dom.tabContextMenu) {
        listen(dom.tabContextMenu, "keydown", (e) => {
            if (state.contextMenu?.kind !== "tab") return;
            const inSubmenu = Boolean(dom.tabContextSubmenu?.contains(document.activeElement));
            if (e.key === "Escape") {
                e.preventDefault();
                executeEffects(windowView.dispatch({ type: "close_context_menu" }).effects);
                getTerminalPane()?.focus();
                return;
            }
            if (inSubmenu) {
                if (e.key === "ArrowLeft") {
                    e.preventDefault();
                    executeEffects(windowView.dispatch({ type: "close_tab_workspace_submenu" }).effects);
                    dom.tabCtxMoveBtn?.focus();
                } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
                    e.preventDefault();
                    const items = Array.from(
                        dom.tabContextSubmenu?.querySelectorAll("button:not(:disabled)") ?? [],
                    );
                    if (items.length > 0) {
                        const idx = items.indexOf(document.activeElement);
                        const nextIdx =
                            e.key === "ArrowDown"
                                ? (idx + 1) % items.length
                                : (idx - 1 + items.length) % items.length;
                        items[nextIdx]?.focus();
                    }
                }
                return;
            }
            const mainItems = [dom.tabCtxNewBtn, dom.tabCtxRenameBtn, dom.tabCtxMoveBtn].filter(Boolean);
            if (e.key === "ArrowDown" || e.key === "ArrowUp") {
                e.preventDefault();
                const idx = mainItems.indexOf(document.activeElement);
                const nextIdx =
                    e.key === "ArrowDown"
                        ? (idx + 1) % mainItems.length
                        : (idx - 1 + mainItems.length) % mainItems.length;
                const nextEl = mainItems[nextIdx];
                if (nextEl !== dom.tabCtxMoveBtn && state.contextMenu.submenuOpen) {
                    executeEffects(windowView.dispatch({ type: "close_tab_workspace_submenu" }).effects);
                }
                nextEl?.focus();
            } else if (e.key === "ArrowRight" && document.activeElement === dom.tabCtxMoveBtn) {
                e.preventDefault();
                openTabWorkspaceSubmenu({ focusFirst: true });
            }
        });
    }

    listen(dom.workspaceForm, "submit", (e) => {
        e.preventDefault();
        const name = dom.workspaceNameInput.value;
        const iconId = state.modalSelectedIconId;
        const shouldReopen = state.reopenPopoverAfterWorkspaceModal;
        state.reopenPopoverAfterWorkspaceModal = false;
        closeWorkspaceModal();
        executeEffects(
            windowView.dispatch({
                type: "create_workspace",
                name,
                iconId,
                target: getLocalTarget(),
                connected: Boolean(getWsClient()?.isConnected()),
            }).effects,
        );
        if (shouldReopen) {
            openWorkspacePopover();
        }
    });
    listen(dom.workspaceCancelBtn, "click", () => {
        state.reopenPopoverAfterWorkspaceModal = false;
        closeWorkspaceModal();
    });
    listen(dom.workspaceModal, "click", (e) => {
        if (e.target === dom.workspaceModal) {
            state.reopenPopoverAfterWorkspaceModal = false;
            closeWorkspaceModal();
        }
    });
    listen(dom.wsRenameForm, "submit", (e) => {
        e.preventDefault();
        const wsId = state.renameModalWsId;
        const nextName = dom.wsRenameInput.value;
        closeWorkspaceRenameModal();
        if (wsId) {
            executeEffects(
                windowView.dispatch({ type: "rename_workspace", workspaceId: wsId, name: nextName }).effects,
            );
        }
    });
    listen(dom.wsRenameCancelBtn, "click", closeWorkspaceRenameModal);
    listen(dom.wsRenameModal, "click", (e) => {
        if (e.target === dom.wsRenameModal) closeWorkspaceRenameModal();
    });
    listen(dom.confirmDeleteCancelBtn, "click", closeConfirmDeleteModal);
    listen(dom.confirmDeleteConfirmBtn, "click", () => {
        executeEffects(
            windowView.dispatch({
                type: "confirm_delete_workspace",
                connected: Boolean(getWsClient()?.isConnected()),
            }).effects,
        );
    });
    if (dom.confirmCloseTabCancelBtn) {
        listen(dom.confirmCloseTabCancelBtn, "click", () => {
            executeEffects(windowView.dispatch({ type: "cancel_close_tab", restoreFocus: true }).effects);
        });
    }
    if (dom.confirmCloseTabConfirmBtn) {
        listen(dom.confirmCloseTabConfirmBtn, "click", () => {
            executeEffects(
                windowView.dispatch({
                    type: "confirm_close_tab",
                    connected: Boolean(getWsClient()?.isConnected()),
                }).effects,
            );
        });
    }
    if (dom.confirmCloseTabModal) {
        listen(dom.confirmCloseTabModal, "click", (e) => {
            if (e.target === dom.confirmCloseTabModal) {
                executeEffects(windowView.dispatch({ type: "cancel_close_tab", restoreFocus: true }).effects);
            }
        });
    }
    listen(dom.noticeOkBtn, "click", closeNoticeModal);
    listen(dom.noticeModal, "click", (e) => {
        if (e.target === dom.noticeModal) closeNoticeModal();
    });
    if (dom.settingsCloseBtn) {
        listen(dom.settingsCloseBtn, "click", closeSettingsModal);
    }
    if (dom.settingsDoneBtn) {
        listen(dom.settingsDoneBtn, "click", closeSettingsModal);
    }
    if (dom.settingsFontDecBtn) {
        listen(dom.settingsFontDecBtn, "click", () => {
            if (!getTerminalPane()) return;
            executeEffects(windowView.dispatch({ type: "adjust_font_size", delta: -1 }).effects);
        });
    }
    if (dom.settingsFontIncBtn) {
        listen(dom.settingsFontIncBtn, "click", () => {
            if (!getTerminalPane()) return;
            executeEffects(windowView.dispatch({ type: "adjust_font_size", delta: 1 }).effects);
        });
    }
    if (dom.settingsFontResetBtn) {
        listen(dom.settingsFontResetBtn, "click", () => {
            if (!getTerminalPane()) return;
            executeEffects(windowView.dispatch({ type: "reset_font_size" }).effects);
        });
    }
    if (dom.settingsFitBtn) {
        listen(dom.settingsFitBtn, "click", () => {
            getTerminalPane()?.fitNow();
            closeSettingsModal();
        });
    }
    listen(dom.pasteForm, "submit", (e) => {
        e.preventDefault();
        const text = dom.pasteTextarea.value;
        closePasteModal();
        if (text) {
            getTerminalPane()?.paste(text);
        }
    });
    listen(dom.pasteCancelBtn, "click", closePasteModal);
    listen(dom.pasteModal, "click", (e) => {
        if (e.target === dom.pasteModal) closePasteModal();
    });
    if (dom.wsIconModalCancelBtn) {
        listen(dom.wsIconModalCancelBtn, "click", closeWorkspaceIconModal);
    }
    if (dom.wsIconModal) {
        listen(dom.wsIconModal, "click", (e) => {
            if (e.target === dom.wsIconModal) closeWorkspaceIconModal();
        });
    }

    function dispose() {
        for (const off of cleanups.splice(0)) {
            off();
        }
    }

    return {
        execute,
        isAnyModalOpen,
        closeTopmost,
        renderWorkspaceButton,
        renderWorkspacePopover,
        renderSettingsModalContent,
        openPasteModal,
        openWorkspaceModal,
        closeWorkspacePopover,
        positionWorkspacePopover,
        dispose,
    };
}
