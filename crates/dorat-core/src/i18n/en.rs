use super::StrKey;

pub const fn lookup(key: StrKey) -> &'static str {
    match key {
        // Common buttons & labels
        StrKey::CommonCancel => "Cancel",
        StrKey::CommonClose => "Close",
        StrKey::CommonApply => "Apply",
        StrKey::CommonApplySave => "Apply / Save",
        StrKey::CommonSave => "Save",
        StrKey::CommonDelete => "Delete",
        StrKey::CommonRename => "Rename",
        StrKey::CommonReset => "Reset",
        StrKey::CommonRetry => "Retry",
        StrKey::CommonOk => "OK",
        StrKey::CommonShow => "Show",
        StrKey::CommonHide => "Hide",
        StrKey::CommonCopy => "Copy",
        StrKey::CommonSearch => "Search",
        StrKey::CommonQuit => "Quit",
        StrKey::CommonLogin => "Login",
        StrKey::CommonUnnamed => "(Unnamed)",
        StrKey::CommonRemoteServer => "remote server",
        StrKey::CommonLocalServer => "local server",
        StrKey::CommonSaved => "Saved",
        StrKey::CommonErrorWithDetail => "Error: {detail}",

        // Chrome, topbar, exit banner, empty state & popovers
        StrKey::ChromeSettings => "Settings",
        StrKey::ChromeSettingsRemote => "Settings (Remote)",
        StrKey::ChromeNewTab => "New Tab",
        StrKey::ChromeWorkspaces => "Workspaces",
        StrKey::ChromeNewWorkspace => "New Workspace",
        StrKey::ChromeChangeIcon => "Change Icon",
        StrKey::ChromeWorkspaceTabCount => "{name} ({count})",
        StrKey::ChromeNoOpenTabs => "No open tabs",
        StrKey::ChromeWorkspaceHasNoTabs => "Workspace \"{name}\" has no tabs",
        StrKey::ChromeExitBannerSignal => "Process terminated by signal {signal} (exit code {code})",
        StrKey::ChromeExitBannerCode => "Process exited with code {code}",
        StrKey::ChromeRestart => "Restart",
        StrKey::ChromeConnectedToRemoteAppearance => "Connected to {host} (local appearance)",
        StrKey::ChromeRemoteListeningClients => "Remote: {addr} ({count} client(s))",
        StrKey::ChromeLocalServerClients => "Local server ({count} client(s))",
        StrKey::ChromeTunnelProgress => "Tunnel: {stage} ({pct}%)",
        StrKey::ChromeTunnelPublicWithRtt => "Public: {url} ({ms} ms)",
        StrKey::ChromeTunnelPublic => "Public: {url}",
        StrKey::ChromeTunnelReconnecting => "Tunnel: Reconnecting (#{attempt})",
        StrKey::ChromeTunnelErrorSeeSettings => "Tunnel: Error (see Settings -> Remote)",
        StrKey::ChromeConptyFallback => "Using system kernel32 ConPTY fallback",
        StrKey::ChromeNewerVersionAvailable => "Newer dorat available — restart server when idle",
        StrKey::ChromeThemeLabel => "Theme: {name}",
        StrKey::ChromeOpacityLabel => "Opacity: {pct}%",
        StrKey::ChromeFitRemotePty => "Fit Remote PTY",
        StrKey::ChromeFitRemotePtySub => "Resize remote PTY to this window",
        StrKey::ChromeRemoteAccessOnToggle => "Remote Access: On (Click to disable)",
        StrKey::ChromeRemoteAccessOffToggle => "Remote Access: Off (Click to enable)",
        StrKey::ChromeRemoteAutoPasswordSub => "Auto-generates 32-char password on enable",
        StrKey::ChromeOpenConfigToml => "Open config.toml",
        StrKey::ChromeConfirmStopAll => "Confirm Stop All",
        StrKey::ChromeStopBackgroundServerQuit => "Stop Background Server & Quit",

        // Settings categories (desktop & compact)
        StrKey::SettingsCatAppearance => "Appearance",
        StrKey::SettingsCatTerminal => "Terminal",
        StrKey::SettingsCatHistory => "History",
        StrKey::SettingsCatKeybindings => "Keybindings",
        StrKey::SettingsCatRemote => "Remote",
        StrKey::SettingsCatContent => "Content",
        StrKey::SettingsCatAppearanceShort => "Theme",
        StrKey::SettingsCatTerminalShort => "Term",
        StrKey::SettingsCatHistoryShort => "Hist",
        StrKey::SettingsCatKeybindingsShort => "Keys",
        StrKey::SettingsCatRemoteShort => "Net",
        StrKey::SettingsCatContentShort => "URL",

        // Settings -> Appearance
        StrKey::SettingsLanguageCardTitle => "Language",
        StrKey::SettingsLanguageAuto => "Auto (System)",
        StrKey::SettingsLanguageHint => "Follows OS language by default",
        StrKey::SettingsThemeCardTitle => "Theme",
        StrKey::SettingsActiveTheme => "Active: {name} ({spec})",
        StrKey::SettingsBrowseThemes => "Browse Themes...",
        StrKey::SettingsFontWindowCardTitle => "Font & Window",
        StrKey::SettingsFontSummary => "Font: {family} ({size}pt)",
        StrKey::SettingsBrowseFonts => "Browse Fonts...",
        StrKey::SettingsFontSizeReset => "Size: {size}pt (Reset)",
        StrKey::SettingsUiFontSummary => "UI Font: {family} ({size}pt)",
        StrKey::SettingsBrowseUiFonts => "Browse UI Fonts...",
        StrKey::SettingsUiFontSizeReset => "UI Size: {size}pt (Reset)",
        StrKey::SettingsMinimumContrastLabel => "Minimum Contrast: {value}",

        // Settings -> Terminal
        StrKey::SettingsShellBufferCardTitle => "Shell & Buffer",
        StrKey::SettingsDefaultShellLabel => "Default Shell (empty = system default)",
        StrKey::SettingsDefaultShellPlaceholder => "Auto-detect system default shell",
        StrKey::SettingsScrollbackMbLabel => "Scrollback Memory Budget (MB)",
        StrKey::SettingsServerConfigCardTitle => "Server & Config",

        // Settings -> History
        StrKey::SettingsHistoryPersistenceOn => "Screen & Shell History Persistence: On",
        StrKey::SettingsHistoryPersistenceOff => "Screen & Shell History Persistence: Off",
        StrKey::SettingsHistoryScreenMaxLinesLabel => "Screen History Max Lines (0..={max})",
        StrKey::SettingsHistoryShellMaxEntriesLabel => "Per-Tab Shell History Max Entries (0..={max})",
        StrKey::SettingsHistoryDirectory => "Directory: {dir}",
        StrKey::SettingsHistoryConfirmClearPrompt => {
            "Clear all screen & shell history files? (Keeps layouts)"
        }
        StrKey::SettingsHistoryConfirmClear => "Confirm Clear",
        StrKey::SettingsHistoryClearCache => "Clear History Cache",
        StrKey::SettingsHistoryCardTitle => "Persistence & Cache",

        // Settings -> Keybindings
        StrKey::SettingsKeybindingConflict => "{shortcut} is already used by {action}",
        StrKey::SettingsKeybindingReplaceFor => "Replace for {action}",
        StrKey::SettingsKeybindingPressKeys => "Press keys... (Esc)",
        StrKey::SettingsKeybindingUnbound => "Unbound",
        StrKey::SettingsKeybindingResetAll => "Reset All Keybindings",
        StrKey::SettingsKeybindingsCardTitle => "Shortcuts (50 Actions)",

        // Settings -> Remote & Tunnel
        StrKey::SettingsRemoteLoginButton => "Login to Remote Host",
        StrKey::SettingsRemoteLogoutButton => "Logout from Remote Host",
        StrKey::SettingsRemoteServerCardTitle => "Remote Server",
        StrKey::SettingsRemoteAccessCardTitle => "Remote Access",
        StrKey::SettingsRemoteConnectedTo => "Connected to {host}",
        StrKey::SettingsRemoteLocalEchoOn => "Local Echo Prediction (Mosh): On",
        StrKey::SettingsRemoteLocalEchoOff => "Local Echo Prediction (Mosh): Off",
        StrKey::SettingsRemoteLocalEchoHint => {
            "Confirm-first echo for low-latency remote typing; never echoes passwords"
        }
        StrKey::SettingsRemoteLocalListenClients => "Local Listen: http://{addr} ({count} client(s))",
        StrKey::SettingsRemoteLocalListenStarting => "Local Listen: http://127.0.0.1:{port} (Starting...)",
        StrKey::SettingsRemoteLocalListenOff => "Local Listen: http://127.0.0.1:{port} (Off)",
        StrKey::SettingsRemoteLocalPortLabel => "Local Port (127.0.0.1, 1..=65535)",
        StrKey::SettingsRemoteCloudflareUrl => "{provider}: {url}",
        StrKey::SettingsRemoteCloudflareDetail => "Tunnel: {detail}",
        StrKey::SettingsRemoteCloudflareConnecting => "Tunnel: Connecting...",
        StrKey::SettingsRemoteCloudflareNone => "Tunnel: \u{2014}",
        StrKey::SettingsRemoteCopyUrl => "Copy URL",
        StrKey::SettingsRemoteCopyFixedUrl => "Copy Fixed Access URL",
        StrKey::SettingsRemoteCopyToken => "Copy Token",
        StrKey::SettingsRemotePasswordLabel => "Current Password (min {min} chars)",
        StrKey::SettingsRemotePasswordPlaceholder => "Minimum {min} characters",
        StrKey::SettingsRemoteRegenerate => "Regenerate",
        StrKey::SettingsRemoteAccessOn => "Remote Access: On",
        StrKey::SettingsRemoteAccessOff => "Remote Access: Off",
        StrKey::SettingsRemoteStatusStarting => "Status: Starting local & tunnel...",
        StrKey::SettingsRemoteStatusOff => "Status: Off",
        StrKey::SettingsRemoteStatusStage => "Status: {stage} ({pct}%)",
        StrKey::SettingsRemoteStatusConnectedColo => "Status: Connected ({colo})",
        StrKey::SettingsRemoteStatusConnected => "Status: Connected",
        StrKey::SettingsRemoteStatusReconnecting => {
            "Status: Reconnecting (#{attempt}) \u{00B7} {stage} ({pct}%)"
        }
        StrKey::SettingsRemoteStatusError => "Status: Error",
        StrKey::SettingsRemoteNextAutoRetry => "Next auto-retry in {secs}s",
        StrKey::SettingsRemoteTunnelLogTitle => "Tunnel Log (UTC)",
        StrKey::SettingsRemoteCopyLog => "Copy Log",
        StrKey::SettingsRemoteNoTunnelEvents => "No tunnel events yet.",
        StrKey::TunnelStageProvisioning => "Provisioning",
        StrKey::TunnelStageDiscoveringEdge => "Discovering Edge",
        StrKey::TunnelStageConnectingQuic => "Connecting QUIC",
        StrKey::TunnelStageRegistering => "Registering",
        StrKey::TunnelStageRetrying => "Retrying",

        // Settings -> Content
        StrKey::SettingsContentCardTitle => "URL & Selection Search",
        StrKey::SettingsContentSearchUrlLabel => "Search URL Template (must contain {query})",
        StrKey::SettingsContentUrlClickBehavior => "URL Click Behavior",
        StrKey::SettingsContentUrlClickSmart => "Smart",
        StrKey::SettingsContentUrlClickDirect => "Direct",
        StrKey::SettingsContentUrlClickModifier => "Modifier",

        // Settings validation messages
        StrKey::ValidationScrollbackRange => "Enter 0..={max} MB",
        StrKey::ValidationRange => "Enter 0..={max}",
        StrKey::ValidationPasswordLength => "Password must be empty or >= {min} chars",
        StrKey::ValidationPasswordMinOnly => "Password must be >= {min} chars",
        StrKey::ValidationPortRange => "Port must be 1..=65535",
        StrKey::ValidationSearchUrlTemplate => "Must be http(s):// URL containing {query}",

        // Theme Browser, Font Browser, Workspace & Tab Modals
        StrKey::ModalThemesTitle => "Themes",
        StrKey::ModalThemesSearchPlaceholder => "Search themes...",
        StrKey::ModalThemesFilterAll => "All",
        StrKey::ModalThemesFilterDark => "Dark",
        StrKey::ModalThemesFilterLight => "Light",
        StrKey::ModalThemesTargetSingle => "Single",
        StrKey::ModalThemesMore => "More (+{count})",
        StrKey::ModalFontsTitle => "Fonts",
        StrKey::ModalFontsSearchPlaceholder => "Search monospace fonts...",
        StrKey::ModalFontsSectionBuiltIn => "Built-in",
        StrKey::ModalFontsSectionSystem => "System",
        StrKey::ModalUiFontsTitle => "UI Font",
        StrKey::ModalUiFontsSearchPlaceholder => "Search fonts...",
        StrKey::ModalRenameWorkspaceTitle => "Rename Workspace",
        StrKey::ModalRenameWorkspacePrompt => "Leave blank for an unnamed workspace:",
        StrKey::ModalRenameWorkspacePlaceholder => "Workspace name",
        StrKey::ModalTabTitlePlaceholder => "Tab title",
        StrKey::ModalChooseIconTitle => "Choose Workspace Icon",
        StrKey::ModalChooseIconForWorkspace => "Choose Icon \u{2014} {name}",
        StrKey::ModalIconSummaryDefault => "Icon: {name} \u{00B7} {category} (Default)",
        StrKey::ModalIconSummary => "Icon: {name} \u{00B7} {category}",
        StrKey::ModalDeleteWorkspaceTitle => "Delete Workspace",
        StrKey::ModalDeleteWorkspacePrompt => "Delete empty workspace \"{name}\"?",
        StrKey::ModalCannotDeleteWorkspaceTitle => "Cannot Delete Workspace",
        StrKey::ModalCannotDeleteWorkspaceBody => {
            "Workspace \"{name}\" still has {count} active tab(s). Close all tabs first."
        }

        // Quit confirmation modals
        StrKey::ModalQuitTitle => "Quit Dorat",
        StrKey::ModalQuitPrompt => "Stop the background dorat server when quitting?",
        StrKey::ModalQuitCountdown => {
            "Default keeps the server & live tabs running. Continuing in {secs}s..."
        }
        StrKey::ModalQuitKeepServerBtn => "Keep Server & Quit ({secs}s)",
        StrKey::ModalQuitStopServerBtn => "Stop Server & Quit",
        StrKey::ModalQuitStopTitle => "Quit & Stop Server",
        StrKey::ModalQuitStopPrompt => "Stop the local dorat server and close all live tabs?",
        StrKey::ModalQuitStopDetail => "Running shell processes in all workspaces will terminate.",
        StrKey::ModalQuitStopConfirmBtn => "Stop & Quit",

        // Remote Connecting / Connect Failed / Server Stopped / Remote Login modals
        StrKey::RemoteConnectingTitle => "Connecting to Remote Server",
        StrKey::RemoteConnectingDialing => "Connecting to {host}...",
        StrKey::RemoteConnectingAuthenticating => "Authenticating WebSocket session...",
        StrKey::RemoteConnectingSyncing => "Syncing remote workspaces and tabs...",
        StrKey::RemoteConnectingStartingLocal => "Starting local dorat server...",
        StrKey::RemoteConnectingRetrying => "Retrying connection to {host}...",
        StrKey::RemoteConnectFailedTitle => "Remote Login Failed",
        StrKey::RemoteBtnSwitchToLocal => "Switch to Local",
        StrKey::RemoteBtnEditUrl => "Edit URL",
        StrKey::RemoteBtnLoginToRemote => "Login to Remote",
        StrKey::RemoteErrAuth401 => "Authentication failed (HTTP 401): invalid remote password.",
        StrKey::RemoteErrForbidden403 => {
            "Access denied (HTTP 403): origin or host rejected by server."
        }
        StrKey::RemoteErrNotFound404 => {
            "Endpoint not found (HTTP 404): verify the remote server URL."
        }
        StrKey::RemoteErrRateLimited429 => {
            "Rate limited (HTTP 429): too many failed login attempts. Try again later."
        }
        StrKey::RemoteErrHttpStatus => "Remote server returned HTTP {status}.",
        StrKey::RemoteErrTimeout => "Connection timed out after {secs}s.",
        StrKey::RemoteErrConnectionFailed => "Connection failed: {detail}",
        StrKey::RemoteErrProtocolMismatch => {
            "Protocol version mismatch (client v{client}, server v{server})."
        }
        StrKey::RemoteErrStartLocalFailed => "Failed to start local dorat server: {detail}",
        StrKey::RemoteStoppedHostTitle => "Remote Server Stopped",
        StrKey::RemoteStoppedHostBody => {
            "The remote host stopped the dorat server. All remote tabs have been closed."
        }
        StrKey::RemoteStoppedDisabledTitle => "Remote Access Disabled",
        StrKey::RemoteStoppedDisabledBody => {
            "The remote host turned off Remote Access. All remote tabs have been closed."
        }
        StrKey::RemoteStoppedRevokedTitle => "Remote Session Ended",
        StrKey::RemoteStoppedRevokedBody => {
            "Remote credentials are no longer valid (password changed). All remote tabs have been closed."
        }
        StrKey::RemoteLoginTitle => "Login to Remote Host",
        StrKey::RemoteLoginUrlLabel => "Remote URL (paste URL copied from host dorat)",
        StrKey::RemoteLoginUrlPlaceholder => "https://<host>/#token=<secret>",
        StrKey::RemoteLoginRememberCheckbox => "Remember last login",
        StrKey::RemoteLoginErrEmpty => "Enter a remote URL.",
        StrKey::RemoteLoginErrMissingToken => {
            "URL must include #token=<secret> copied from the host dorat."
        }
        StrKey::RemoteLoginErrInsecureHttp => {
            "Insecure plain HTTP is only allowed for loopback hosts; use HTTPS."
        }
        StrKey::RemoteLoginErrInvalidUrl => "Invalid remote URL: {detail}",

        // Runtime feedback & notices
        StrKey::RuntimeInvalidSearchUrlTitle => "Invalid Search URL Template",
        StrKey::RuntimeInvalidSearchUrlBody => {
            "Check content.search_url_template in Settings (must be http(s):// containing {query})."
        }
        StrKey::RuntimeInvalidSearchUrlShortBody => "Check content.search_url_template in Settings.",
        StrKey::RuntimeHistoryClearRequested => "History cache clear requested",
        StrKey::RuntimeRemoteEnabledGeneratedPw => {
            "Remote Access enabled (generated 32-char password)"
        }
        StrKey::RuntimeFailedGeneratePassword => "Error: failed to generate remote password: {detail}",
        StrKey::RuntimeRemotePasswordTooShort => {
            "Error: remote password must be at least {min} characters"
        }
        StrKey::RuntimeTunnelUrlNotReady => "Public tunnel URL is not ready yet",
        StrKey::RuntimeRemotePasswordEmpty => {
            "Error: remote password is empty; save or regenerate first"
        }
        StrKey::RuntimeCopiedPublicUrlUnsaved => {
            "Copied public URL with active saved password (unsaved password edits not applied — click Apply / Save first)"
        }
        StrKey::RuntimeCopiedPublicUrl => "Copied public URL (with token)",
        StrKey::RuntimeCopiedFixedUrl => "Copied fixed access URL to clipboard.",
        StrKey::RuntimeFixedUrlError => "Failed to generate fixed access URL: {detail}",
        StrKey::RuntimeCopiedTokenUnsaved => {
            "Copied active saved password (unsaved password edits not applied — click Apply / Save first)"
        }
        StrKey::RuntimeCopiedToken => "Copied remote token",
        StrKey::RuntimeRegeneratedPassword => {
            "Regenerated remote password (existing remote sessions revoked)"
        }
        StrKey::RuntimeRetryingTunnel => "Retrying remote tunnel...",
        StrKey::RuntimeNoTunnelLogs => "No tunnel logs to copy",
        StrKey::RuntimeCopiedTunnelLogs => "Copied {count} tunnel log line(s)",
        StrKey::RuntimeSavedGeneratedPw => "Saved (generated new remote password)",
        StrKey::RuntimeConfigSaveFailed => "Config save failed: {detail}",
        StrKey::RuntimeProtocolMismatchShort => {
            "Protocol mismatch (client v{client}, server v{server})"
        }

        // Keybinding action labels (50) and category titles (6)
        StrKey::SettingsKeybindingsCatWindow => "Window Management",
        StrKey::SettingsKeybindingsCatTabs => "Tab Management",
        StrKey::SettingsKeybindingsCatClipboard => "Clipboard & Selection",
        StrKey::SettingsKeybindingsCatSearch => "Search & Find",
        StrKey::SettingsKeybindingsCatScrollback => "Scrollback Navigation",
        StrKey::SettingsKeybindingsCatDisplay => "Display, Reset & Panels",
        StrKey::KeyActionQuitGui => "Quit dorat",
        StrKey::KeyActionQuitStopServer => "Quit & Stop Server",
        StrKey::KeyActionNewWindow => "New Window",
        StrKey::KeyActionCloseWindow => "Close Window",
        StrKey::KeyActionNextWindow => "Next Window",
        StrKey::KeyActionMinimizeWindow => "Minimize Window",
        StrKey::KeyActionToggleFullscreen => "Toggle Fullscreen",
        StrKey::KeyActionNewTab => "New Tab",
        StrKey::KeyActionCloseTab => "Close Tab",
        StrKey::KeyActionPrevTab => "Previous Tab",
        StrKey::KeyActionNextTab => "Next Tab",
        StrKey::KeyActionMoveTabLeft => "Move Tab Left",
        StrKey::KeyActionMoveTabRight => "Move Tab Right",
        StrKey::KeyActionCloseOtherTabs => "Close Other Tabs",
        StrKey::KeyActionOpenSettings => "Open Settings",
        StrKey::KeyActionToggleWorkspace => "Toggle Workspaces",
        StrKey::KeyActionCopy => "Copy",
        StrKey::KeyActionPaste => "Paste",
        StrKey::KeyActionPasteEscaped => "Paste Escaped",
        StrKey::KeyActionSelectAll => "Select All",
        StrKey::KeyActionToggleSelectionMode => "Toggle Selection Mode",
        StrKey::KeyActionFind => "Find",
        StrKey::KeyActionFindNext => "Find Next",
        StrKey::KeyActionFindPrevious => "Find Previous",
        StrKey::KeyActionFindSelection => "Find Selection",
        StrKey::KeyActionFontSizeIncrease => "Increase Font Size",
        StrKey::KeyActionFontSizeDecrease => "Decrease Font Size",
        StrKey::KeyActionFontSizeReset => "Reset Font Size",
        StrKey::KeyActionScrollLineUp => "Scroll Line Up",
        StrKey::KeyActionScrollLineDown => "Scroll Line Down",
        StrKey::KeyActionScrollPageUp => "Scroll Page Up",
        StrKey::KeyActionScrollPageDown => "Scroll Page Down",
        StrKey::KeyActionScrollToTop => "Scroll to Top",
        StrKey::KeyActionScrollToBottom => "Scroll to Bottom",
        StrKey::KeyActionClearScrollback => "Clear Scrollback",
        StrKey::KeyActionSoftResetTerminal => "Soft Reset Terminal",
        StrKey::KeyActionHardResetTerminal => "Hard Reset Terminal",
        StrKey::KeyActionReloadConfig => "Reload Config",
        StrKey::KeyActionCommandPalette => "Command Palette",
        StrKey::KeyActionSelectTab1 => "Select Tab 1",
        StrKey::KeyActionSelectTab2 => "Select Tab 2",
        StrKey::KeyActionSelectTab3 => "Select Tab 3",
        StrKey::KeyActionSelectTab4 => "Select Tab 4",
        StrKey::KeyActionSelectTab5 => "Select Tab 5",
        StrKey::KeyActionSelectTab6 => "Select Tab 6",
        StrKey::KeyActionSelectTab7 => "Select Tab 7",
        StrKey::KeyActionSelectTab8 => "Select Tab 8",
        StrKey::KeyActionSelectTab9 => "Select Tab 9",

        // macOS Native Menu Bar
        StrKey::MenuSettings => "Settings\u{2026}",
        StrKey::MenuQuitDorat => "Quit dorat\u{2026}",
        StrKey::MenuQuitStopServer => "Quit & Stop Server",
        StrKey::MenuWorkspace => "Workspace",
        StrKey::MenuEdit => "Edit",
        StrKey::MenuView => "View",
        StrKey::MenuWindow => "Window",
        StrKey::MenuMinimize => "Minimize",
        StrKey::MenuZoom => "Zoom",

        // Track 1: SSH Quick Connect
        StrKey::KeyActionOpenSshMenu => "SSH Quick Connect",
        StrKey::SettingsCatSsh => "SSH",
        StrKey::SettingsCatSshShort => "SSH",
        StrKey::ChromeSshQuickConnect => "SSH Quick Connect",
        StrKey::ChromeSshEmptyHint => "No SSH hosts configured yet",
        StrKey::ChromeSshManageHosts => "Manage SSH Hosts\u{2026}",
        StrKey::SettingsSshAddCardTitle => "Add SSH Host",
        StrKey::SettingsSshEditCardTitle => "Edit SSH Host",
        StrKey::SettingsSshListCardTitle => "Configured SSH Hosts",
        StrKey::SettingsSshTitleLabel => "Title",
        StrKey::SettingsSshTitlePlaceholder => "e.g. Production Server",
        StrKey::SettingsSshCommandLabel => "SSH Command",
        StrKey::SettingsSshCommandPlaceholder => "e.g. ssh prod-web",
        StrKey::SettingsSshAddButton => "Add",
        StrKey::SettingsSshSaveButton => "Save",
        StrKey::SettingsSshCancelButton => "Cancel",
        StrKey::SettingsSshEmptyListHint => {
            "No SSH hosts configured yet. Add one above to launch it from the top bar."
        }
        StrKey::SettingsSshSavedNotice => "SSH host saved",
        StrKey::SettingsSshDeletedNotice => "SSH host deleted",
        StrKey::SettingsSshValidationEmpty => "Title and SSH command cannot be empty.",
        StrKey::SettingsSshValidationInvalidChars => {
            "Title and SSH command cannot contain control characters."
        }
        StrKey::SettingsSshValidationTooLong => "Title or SSH command is too long.",

        // Track 2: Coding Agent Perception & Notifications
        StrKey::SettingsNotificationsCardTitle => "Desktop Notifications",
        StrKey::SettingsNotifyAgentPolicyLabel => "Coding Agents",
        StrKey::SettingsNotifyTaskPolicyLabel => "Long-Running Tasks",
        StrKey::SettingsNotifyPolicyOff => "Off",
        StrKey::SettingsNotifyPolicyBlockedOnly => "Blocked only",
        StrKey::SettingsNotifyPolicyBlockedAndDone => "Blocked & Done",
        StrKey::SettingsNotifyIncludePromptSummary => {
            "Include prompt / summary text in notifications"
        }
        StrKey::SettingsNotifyPolicyHint => {
            "Notifications are sent only when dorat is unfocused or the tab is inactive."
        }
        StrKey::SettingsTaskDetectionCardTitle => "Task Detection",
        StrKey::SettingsTaskDetectionEnabled => {
            "Detect long-running commands in non-agent tabs"
        }
        StrKey::SettingsTaskFamilyPrompts => "Interactive prompts",
        StrKey::SettingsTaskFamilyTests => "Tests",
        StrKey::SettingsTaskFamilyBuilds => "Builds",
        StrKey::SettingsTaskFamilyInfra => "Infra & containers",
        StrKey::SettingsTaskFamilyTransfers => "File transfers",
        StrKey::SettingsTaskDetectionHint => {
            "Detects interactive prompts, test runs, builds, and transfers in background tabs."
        }
        StrKey::NotifyNeedsInputTitle => "{name} needs input",
        StrKey::NotifyFinishedTitle => "{name} finished",
        StrKey::NotifyFailedTitle => "{name} failed",
        StrKey::NotifyFailedExitTitle => "{name} failed (exit {code})",
        StrKey::NotifyDurationBody => "Completed in {elapsed}",
        StrKey::NotifyFallbackBlockedBody => "Waiting for your response",
        StrKey::NotifyFallbackDoneBody => "Task completed",
        StrKey::NotifyFallbackFailedBody => "Task failed",

        // Track 3: File Drop & Image Paste
        StrKey::AttachmentErrorTitle => "Attachment Error",
        StrKey::AttachmentTooLarge => "File exceeds the {limit} MiB upload limit.",
        StrKey::AttachmentUnsupportedType => {
            "Only PNG, JPEG, WebP, and GIF images can be uploaded to a remote session."
        }
        StrKey::AttachmentServerUnsupported => {
            "The remote server does not support image uploads. Please upgrade dorat server."
        }
        StrKey::AttachmentUploadFailed => "Failed to upload image: {reason}",
        StrKey::AttachmentLocalSaveFailed => "Failed to save clipboard image locally: {reason}",
        StrKey::AttachmentClipboardDecodeFailed => "Failed to decode clipboard image.",
        StrKey::AttachmentUploadCancelled => {
            "Image upload was cancelled because the connection closed."
        }
        StrKey::AttachmentUnsafeShellPath => {
            "Cannot safely escape path for this shell (contains unsupported special characters like % or quotes)."
        }

        // Track 4 + #23: Closed Tab Restore & Rich Close Guard
        StrKey::KeyActionReopenClosedTab => "Reopen Closed Tab",
        StrKey::SettingsConfirmCloseTabLabel => "Confirm closing tabs",
        StrKey::SettingsConfirmCloseNever => "Never",
        StrKey::SettingsConfirmCloseRunning => "When running",
        StrKey::SettingsConfirmCloseAlways => "Always",
        StrKey::ModalCloseTabTitle => "Close Tab?",
        StrKey::ModalCloseTabPromptActive => {
            "Closing \"{title}\" will terminate active work in this tab:"
        }
        StrKey::ModalCloseTabPromptAlways => "Close tab \"{title}\"?",
        StrKey::ModalCloseTabRowAgent => "Coding Agent: {agent} ({status})",
        StrKey::ModalCloseTabAgentWorking => "Working",
        StrKey::ModalCloseTabAgentBlocked => "Waiting for input",
        StrKey::ModalCloseTabAgentIdle => "Active",
        StrKey::ModalCloseTabRowProgram => "Program: {program}",
        StrKey::ModalCloseTabProgramGeneric => "Running command",
        StrKey::ModalCloseTabRowDirectory => "Directory: {cwd}",
        StrKey::ModalCloseTabConfirmBtn => "Close Tab",

        // Track 5: Scrollback Encryption
        StrKey::SettingsHistoryEncryptOn => "Encrypt Scrollback at Rest: On",
        StrKey::SettingsHistoryEncryptOff => "Encrypt Scrollback at Rest: Off",
        StrKey::SettingsHistoryEncryptHint => {
            "Encrypts persisted screen scrollback (checkpoint & WAL) with AES-256-GCM. Shell command history is managed by your shell and not encrypted."
        }
        StrKey::SettingsHistoryEncryptPausedWarning => {
            "Scrollback encryption is paused because the system key store is unavailable. Existing encrypted history is preserved and writing will resume automatically once unlocked."
        }

        // Track 6: Power, Cursor & Smooth Scroll
        StrKey::SettingsCursorCardTitle => "Cursor",
        StrKey::SettingsCursorStyleLabel => "Default style",
        StrKey::SettingsCursorStyleBlock => "Block",
        StrKey::SettingsCursorStyleBar => "Bar",
        StrKey::SettingsCursorStyleUnderline => "Underline",
        StrKey::SettingsCursorStyleHollow => "Hollow",
        StrKey::SettingsCursorBlinkLabel => "Blink mode",
        StrKey::SettingsCursorBlinkOff => "Off",
        StrKey::SettingsCursorBlinkClassic => "Blink",
        StrKey::SettingsCursorBlinkBreathing => "Breathing",
        StrKey::SettingsPerformanceCardTitle => "Scrolling & Power",
        StrKey::SettingsSmoothScrollLabel => "Smooth sub-row scrolling",
        StrKey::SettingsPowerSavingLabel => "Power saving",
        StrKey::SettingsPowerSavingAuto => "Auto",
        StrKey::SettingsPowerSavingOff => "Off",
        StrKey::SettingsPowerSavingAlways => "Always",
        StrKey::SettingsPowerTierActive => "Active tier: {tier}",
        StrKey::PowerTierFull => "Full Performance",
        StrKey::PowerTierReduced => "Reduced (60 Hz)",
        StrKey::PowerTierSaver => "Battery Saver",

        // Tab Right-Click Context Menu
        StrKey::TabMenuNew => "New Tab",
        StrKey::TabMenuRename => "Rename",
        StrKey::TabMenuMoveTo => "Move to",
        StrKey::ModalCloseOtherTabsTitle => "Close Other Tabs?",
        StrKey::ModalCloseOtherTabsPrompt => "Close {count} other tabs in this workspace?",
        StrKey::ModalCloseOtherTabsConfirmBtn => "Close Tabs",
        StrKey::ToastConfigReloaded => "Config reloaded",
        StrKey::ToastConfigReloadFailed => "Config reload failed: {detail}",
    }
}
