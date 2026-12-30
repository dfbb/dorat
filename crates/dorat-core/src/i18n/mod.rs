use serde::{Deserialize, Deserializer, Serialize, Serializer};

mod de;
mod en;
mod es;
mod fr;
mod ja;
mod ko;
mod ru;
mod zh_cn;
mod zh_tw;

/// Supported built-in UI languages (zero external locale files).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    ZhCn,
    ZhTw,
    Ja,
    Ko,
    En,
    Fr,
    De,
    Es,
    Ru,
}

impl Language {
    /// All 9 supported languages in display order.
    pub const ALL: [Language; 9] = [
        Self::ZhCn,
        Self::ZhTw,
        Self::Ja,
        Self::Ko,
        Self::En,
        Self::Fr,
        Self::De,
        Self::Es,
        Self::Ru,
    ];

    /// Canonical BCP-47 code persisted in `config.toml`.
    pub const fn code(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::ZhTw => "zh-TW",
            Self::Ja => "ja",
            Self::Ko => "ko",
            Self::En => "en",
            Self::Fr => "fr",
            Self::De => "de",
            Self::Es => "es",
            Self::Ru => "ru",
        }
    }

    /// Fixed native autonym shown in the Language selector regardless of active UI language.
    pub const fn native_name(self) -> &'static str {
        match self {
            Self::ZhCn => "简体中文",
            Self::ZhTw => "繁體中文",
            Self::Ja => "日本語",
            Self::Ko => "한국어",
            Self::En => "English",
            Self::Fr => "Français",
            Self::De => "Deutsch",
            Self::Es => "Español",
            Self::Ru => "Русский",
        }
    }

    /// Parses a canonical language code (case-insensitive, tolerating `_` as `-`).
    pub fn from_code(code: &str) -> Option<Self> {
        let normalized = code.trim().replace('_', "-").to_ascii_lowercase();
        match normalized.as_str() {
            "zh-cn" => Some(Self::ZhCn),
            "zh-tw" => Some(Self::ZhTw),
            "ja" => Some(Self::Ja),
            "ko" => Some(Self::Ko),
            "en" => Some(Self::En),
            "fr" => Some(Self::Fr),
            "de" => Some(Self::De),
            "es" => Some(Self::Es),
            "ru" => Some(Self::Ru),
            _ => None,
        }
    }
}

/// Persisted language preference in `config.toml` (`"auto"` or one of the 9 language codes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LanguagePreference {
    #[default]
    Auto,
    Fixed(Language),
}

impl LanguagePreference {
    pub const fn as_config_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Fixed(lang) => lang.code(),
        }
    }

    pub fn from_config_str(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            return Some(Self::Auto);
        }
        Language::from_code(trimmed).map(Self::Fixed)
    }

    pub fn resolve(self) -> Language {
        match self {
            Self::Auto => detect_system_language(),
            Self::Fixed(lang) => lang,
        }
    }
}

impl Serialize for LanguagePreference {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_config_str())
    }
}

impl<'de> Deserialize<'de> for LanguagePreference {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from_config_str(&raw).unwrap_or(Self::Auto))
    }
}

/// Matches a BCP-47 / POSIX locale tag (e.g. `zh-Hans-US`, `zh_TW.UTF-8`, `de-AT@euro`)
/// to one of the 9 supported `Language` variants, or `None` if unsupported/unrecognized.
pub fn resolve_language_tag(tag: &str) -> Option<Language> {
    let trimmed = tag.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_encoding = trimmed.split('.').next().unwrap_or(trimmed);
    let clean = without_encoding.split('@').next().unwrap_or(without_encoding).trim();
    if clean.is_empty() || clean.eq_ignore_ascii_case("c") || clean.eq_ignore_ascii_case("posix") {
        return None;
    }

    let normalized = clean.replace('_', "-").to_ascii_lowercase();
    let mut parts = normalized.split('-').filter(|p| !p.is_empty());
    let primary = parts.next()?;

    match primary {
        "zh" => {
            if parts.any(|sub| matches!(sub, "hant" | "tw" | "hk" | "mo")) {
                Some(Language::ZhTw)
            } else {
                Some(Language::ZhCn)
            }
        }
        "ja" => Some(Language::Ja),
        "ko" => Some(Language::Ko),
        "en" => Some(Language::En),
        "fr" => Some(Language::Fr),
        "de" => Some(Language::De),
        "es" => Some(Language::Es),
        "ru" => Some(Language::Ru),
        _ => None,
    }
}

/// Resolves the first supported `Language` from an ordered list of preferred locale tags
/// (also splitting colon-separated `LANGUAGE` entries), falling back to `Language::En`.
pub fn resolve_system_language(candidates: &[&str]) -> Language {
    for candidate in candidates {
        for part in candidate.split(':') {
            if let Some(lang) = resolve_language_tag(part) {
                return lang;
            }
        }
    }
    Language::En
}

fn detect_env_language() -> Option<Language> {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"] {
        if let Ok(val) = std::env::var(key)
            && !val.trim().is_empty()
        {
            for part in val.split(':') {
                if let Some(lang) = resolve_language_tag(part) {
                    return Some(lang);
                }
            }
        }
    }
    None
}

/// Detects the current OS user language natively:
/// - macOS: `NSLocale::preferredLanguages()` (with env fallback)
/// - Windows: `GetUserDefaultLocaleName` (with env fallback)
/// - Unix/Linux: `LC_ALL` / `LC_MESSAGES` / `LANG` / `LANGUAGE`
pub fn detect_system_language() -> Language {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::NSLocale;

        let langs = NSLocale::preferredLanguages();
        let count = langs.count();
        for idx in 0..count {
            let tag = langs.objectAtIndex(idx).to_string();
            if let Some(lang) = resolve_language_tag(&tag) {
                return lang;
            }
        }
        detect_env_language().unwrap_or(Language::En)
    }

    #[cfg(windows)]
    {
        use windows::Win32::Globalization::GetUserDefaultLocaleName;

        let mut buf = [0u16; 128];
        // SAFETY: `buf` is a valid writable UTF-16 buffer for `GetUserDefaultLocaleName`.
        let len = unsafe { GetUserDefaultLocaleName(&mut buf) };
        if len > 1 {
            let used = (len as usize).saturating_sub(1).min(buf.len());
            let tag = String::from_utf16_lossy(&buf[..used]);
            if let Some(lang) = resolve_language_tag(&tag) {
                return lang;
            }
        }
        detect_env_language().unwrap_or(Language::En)
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    {
        detect_env_language().unwrap_or(Language::En)
    }
}

/// Exhaustive key enum covering all user-facing desktop UI, modal, status, keybinding,
/// and macOS native menu strings (excluding the 64 preset workspace icon names and 8
/// icon categories, which remain untranslated English).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StrKey {
    // Common buttons & labels
    CommonCancel,
    CommonClose,
    CommonApply,
    CommonApplySave,
    CommonSave,
    CommonDelete,
    CommonRename,
    CommonReset,
    CommonRetry,
    CommonOk,
    CommonShow,
    CommonHide,
    CommonCopy,
    CommonSearch,
    CommonQuit,
    CommonLogin,
    CommonUnnamed,
    CommonRemoteServer,
    CommonLocalServer,
    CommonSaved,
    CommonErrorWithDetail,

    // Chrome, topbar, exit banner, empty state & popovers
    ChromeSettings,
    ChromeSettingsRemote,
    ChromeNewTab,
    ChromeWorkspaces,
    ChromeNewWorkspace,
    ChromeChangeIcon,
    ChromeWorkspaceTabCount,
    ChromeNoOpenTabs,
    ChromeWorkspaceHasNoTabs,
    ChromeExitBannerSignal,
    ChromeExitBannerCode,
    ChromeRestart,
    ChromeConnectedToRemoteAppearance,
    ChromeRemoteListeningClients,
    ChromeLocalServerClients,
    ChromeTunnelProgress,
    ChromeTunnelPublicWithRtt,
    ChromeTunnelPublic,
    ChromeTunnelReconnecting,
    ChromeTunnelErrorSeeSettings,
    ChromeConptyFallback,
    ChromeNewerVersionAvailable,
    ChromeThemeLabel,
    ChromeOpacityLabel,
    ChromeFitRemotePty,
    ChromeFitRemotePtySub,
    ChromeRemoteAccessOnToggle,
    ChromeRemoteAccessOffToggle,
    ChromeRemoteAutoPasswordSub,
    ChromeOpenConfigToml,
    ChromeConfirmStopAll,
    ChromeStopBackgroundServerQuit,

    // Settings categories (desktop & compact)
    SettingsCatAppearance,
    SettingsCatTerminal,
    SettingsCatHistory,
    SettingsCatKeybindings,
    SettingsCatRemote,
    SettingsCatContent,
    SettingsCatAppearanceShort,
    SettingsCatTerminalShort,
    SettingsCatHistoryShort,
    SettingsCatKeybindingsShort,
    SettingsCatRemoteShort,
    SettingsCatContentShort,

    // Settings -> Appearance
    SettingsLanguageCardTitle,
    SettingsLanguageAuto,
    SettingsLanguageHint,
    SettingsThemeCardTitle,
    SettingsActiveTheme,
    SettingsBrowseThemes,
    SettingsFontWindowCardTitle,
    SettingsFontSummary,
    SettingsBrowseFonts,
    SettingsFontSizeReset,
    SettingsUiFontSummary,
    SettingsBrowseUiFonts,
    SettingsUiFontSizeReset,
    SettingsMinimumContrastLabel,

    // Settings -> Terminal
    SettingsShellBufferCardTitle,
    SettingsDefaultShellLabel,
    SettingsDefaultShellPlaceholder,
    SettingsScrollbackMbLabel,
    SettingsServerConfigCardTitle,

    // Settings -> History
    SettingsHistoryPersistenceOn,
    SettingsHistoryPersistenceOff,
    SettingsHistoryScreenMaxLinesLabel,
    SettingsHistoryShellMaxEntriesLabel,
    SettingsHistoryDirectory,
    SettingsHistoryConfirmClearPrompt,
    SettingsHistoryConfirmClear,
    SettingsHistoryClearCache,
    SettingsHistoryCardTitle,

    // Settings -> Keybindings
    SettingsKeybindingConflict,
    SettingsKeybindingReplaceFor,
    SettingsKeybindingPressKeys,
    SettingsKeybindingUnbound,
    SettingsKeybindingResetAll,
    SettingsKeybindingsCardTitle,

    // Settings -> Remote & Tunnel
    SettingsRemoteLoginButton,
    SettingsRemoteLogoutButton,
    SettingsRemoteServerCardTitle,
    SettingsRemoteAccessCardTitle,
    SettingsRemoteConnectedTo,
    SettingsRemoteLocalEchoOn,
    SettingsRemoteLocalEchoOff,
    SettingsRemoteLocalEchoHint,
    SettingsRemoteLocalListenClients,
    SettingsRemoteLocalListenStarting,
    SettingsRemoteLocalListenOff,
    SettingsRemoteLocalPortLabel,
    SettingsRemoteCloudflareUrl,
    SettingsRemoteCloudflareDetail,
    SettingsRemoteCloudflareConnecting,
    SettingsRemoteCloudflareNone,
    SettingsRemoteCopyUrl,
    SettingsRemoteCopyFixedUrl,
    SettingsRemoteCopyToken,
    SettingsRemotePasswordLabel,
    SettingsRemotePasswordPlaceholder,
    SettingsRemoteRegenerate,
    SettingsRemoteAccessOn,
    SettingsRemoteAccessOff,
    SettingsRemoteStatusStarting,
    SettingsRemoteStatusOff,
    SettingsRemoteStatusStage,
    SettingsRemoteStatusConnectedColo,
    SettingsRemoteStatusConnected,
    SettingsRemoteStatusReconnecting,
    SettingsRemoteStatusError,
    SettingsRemoteNextAutoRetry,
    SettingsRemoteTunnelLogTitle,
    SettingsRemoteCopyLog,
    SettingsRemoteNoTunnelEvents,
    TunnelStageProvisioning,
    TunnelStageDiscoveringEdge,
    TunnelStageConnectingQuic,
    TunnelStageRegistering,
    TunnelStageRetrying,

    // Settings -> Content
    SettingsContentCardTitle,
    SettingsContentSearchUrlLabel,
    SettingsContentUrlClickBehavior,
    SettingsContentUrlClickSmart,
    SettingsContentUrlClickDirect,
    SettingsContentUrlClickModifier,

    // Settings validation messages
    ValidationScrollbackRange,
    ValidationRange,
    ValidationPasswordLength,
    ValidationPasswordMinOnly,
    ValidationPortRange,
    ValidationSearchUrlTemplate,

    // Theme Browser, Font Browser, Workspace & Tab Modals
    ModalThemesTitle,
    ModalThemesSearchPlaceholder,
    ModalThemesFilterAll,
    ModalThemesFilterDark,
    ModalThemesFilterLight,
    ModalThemesTargetSingle,
    ModalThemesMore,
    ModalFontsTitle,
    ModalFontsSearchPlaceholder,
    ModalFontsSectionBuiltIn,
    ModalFontsSectionSystem,
    ModalUiFontsTitle,
    ModalUiFontsSearchPlaceholder,
    ModalRenameWorkspaceTitle,
    ModalRenameWorkspacePrompt,
    ModalRenameWorkspacePlaceholder,
    ModalTabTitlePlaceholder,
    ModalChooseIconTitle,
    ModalChooseIconForWorkspace,
    ModalIconSummaryDefault,
    ModalIconSummary,
    ModalDeleteWorkspaceTitle,
    ModalDeleteWorkspacePrompt,
    ModalCannotDeleteWorkspaceTitle,
    ModalCannotDeleteWorkspaceBody,

    // Quit confirmation modals
    ModalQuitTitle,
    ModalQuitPrompt,
    ModalQuitCountdown,
    ModalQuitKeepServerBtn,
    ModalQuitStopServerBtn,
    ModalQuitStopTitle,
    ModalQuitStopPrompt,
    ModalQuitStopDetail,
    ModalQuitStopConfirmBtn,

    // Remote Connecting / Connect Failed / Server Stopped / Remote Login modals
    RemoteConnectingTitle,
    RemoteConnectingDialing,
    RemoteConnectingAuthenticating,
    RemoteConnectingSyncing,
    RemoteConnectingStartingLocal,
    RemoteConnectingRetrying,
    RemoteConnectFailedTitle,
    RemoteBtnSwitchToLocal,
    RemoteBtnEditUrl,
    RemoteBtnLoginToRemote,
    RemoteErrAuth401,
    RemoteErrForbidden403,
    RemoteErrNotFound404,
    RemoteErrRateLimited429,
    RemoteErrHttpStatus,
    RemoteErrTimeout,
    RemoteErrConnectionFailed,
    RemoteErrProtocolMismatch,
    RemoteErrStartLocalFailed,
    RemoteStoppedHostTitle,
    RemoteStoppedHostBody,
    RemoteStoppedDisabledTitle,
    RemoteStoppedDisabledBody,
    RemoteStoppedRevokedTitle,
    RemoteStoppedRevokedBody,
    RemoteLoginTitle,
    RemoteLoginUrlLabel,
    RemoteLoginUrlPlaceholder,
    RemoteLoginRememberCheckbox,
    RemoteLoginErrEmpty,
    RemoteLoginErrMissingToken,
    RemoteLoginErrInsecureHttp,
    RemoteLoginErrInvalidUrl,

    // Runtime feedback & notices
    RuntimeInvalidSearchUrlTitle,
    RuntimeInvalidSearchUrlBody,
    RuntimeInvalidSearchUrlShortBody,
    RuntimeHistoryClearRequested,
    RuntimeRemoteEnabledGeneratedPw,
    RuntimeFailedGeneratePassword,
    RuntimeRemotePasswordTooShort,
    RuntimeTunnelUrlNotReady,
    RuntimeRemotePasswordEmpty,
    RuntimeCopiedPublicUrlUnsaved,
    RuntimeCopiedPublicUrl,
    RuntimeCopiedFixedUrl,
    RuntimeFixedUrlError,
    RuntimeCopiedTokenUnsaved,
    RuntimeCopiedToken,
    RuntimeRegeneratedPassword,
    RuntimeRetryingTunnel,
    RuntimeNoTunnelLogs,
    RuntimeCopiedTunnelLogs,
    RuntimeSavedGeneratedPw,
    RuntimeConfigSaveFailed,
    RuntimeProtocolMismatchShort,

    // Keybinding action labels (50) and category titles (6)
    SettingsKeybindingsCatWindow,
    SettingsKeybindingsCatTabs,
    SettingsKeybindingsCatClipboard,
    SettingsKeybindingsCatSearch,
    SettingsKeybindingsCatScrollback,
    SettingsKeybindingsCatDisplay,
    KeyActionQuitGui,
    KeyActionQuitStopServer,
    KeyActionNewWindow,
    KeyActionCloseWindow,
    KeyActionNextWindow,
    KeyActionMinimizeWindow,
    KeyActionToggleFullscreen,
    KeyActionNewTab,
    KeyActionCloseTab,
    KeyActionPrevTab,
    KeyActionNextTab,
    KeyActionMoveTabLeft,
    KeyActionMoveTabRight,
    KeyActionCloseOtherTabs,
    KeyActionOpenSettings,
    KeyActionToggleWorkspace,
    KeyActionCopy,
    KeyActionPaste,
    KeyActionPasteEscaped,
    KeyActionSelectAll,
    KeyActionToggleSelectionMode,
    KeyActionFind,
    KeyActionFindNext,
    KeyActionFindPrevious,
    KeyActionFindSelection,
    KeyActionFontSizeIncrease,
    KeyActionFontSizeDecrease,
    KeyActionFontSizeReset,
    KeyActionScrollLineUp,
    KeyActionScrollLineDown,
    KeyActionScrollPageUp,
    KeyActionScrollPageDown,
    KeyActionScrollToTop,
    KeyActionScrollToBottom,
    KeyActionClearScrollback,
    KeyActionSoftResetTerminal,
    KeyActionHardResetTerminal,
    KeyActionReloadConfig,
    KeyActionCommandPalette,
    KeyActionSelectTab1,
    KeyActionSelectTab2,
    KeyActionSelectTab3,
    KeyActionSelectTab4,
    KeyActionSelectTab5,
    KeyActionSelectTab6,
    KeyActionSelectTab7,
    KeyActionSelectTab8,
    KeyActionSelectTab9,

    // macOS Native Menu Bar
    MenuSettings,
    MenuQuitDorat,
    MenuQuitStopServer,
    MenuWorkspace,
    MenuEdit,
    MenuView,
    MenuWindow,
    MenuMinimize,
    MenuZoom,

    // Track 1: SSH Quick Connect (22)
    KeyActionOpenSshMenu,
    SettingsCatSsh,
    SettingsCatSshShort,
    ChromeSshQuickConnect,
    ChromeSshEmptyHint,
    ChromeSshManageHosts,
    SettingsSshAddCardTitle,
    SettingsSshEditCardTitle,
    SettingsSshListCardTitle,
    SettingsSshTitleLabel,
    SettingsSshTitlePlaceholder,
    SettingsSshCommandLabel,
    SettingsSshCommandPlaceholder,
    SettingsSshAddButton,
    SettingsSshSaveButton,
    SettingsSshCancelButton,
    SettingsSshEmptyListHint,
    SettingsSshSavedNotice,
    SettingsSshDeletedNotice,
    SettingsSshValidationEmpty,
    SettingsSshValidationInvalidChars,
    SettingsSshValidationTooLong,

    // Track 2: Coding Agent Perception & Notifications (24)
    SettingsNotificationsCardTitle,
    SettingsNotifyAgentPolicyLabel,
    SettingsNotifyTaskPolicyLabel,
    SettingsNotifyPolicyOff,
    SettingsNotifyPolicyBlockedOnly,
    SettingsNotifyPolicyBlockedAndDone,
    SettingsNotifyIncludePromptSummary,
    SettingsNotifyPolicyHint,
    SettingsTaskDetectionCardTitle,
    SettingsTaskDetectionEnabled,
    SettingsTaskFamilyPrompts,
    SettingsTaskFamilyTests,
    SettingsTaskFamilyBuilds,
    SettingsTaskFamilyInfra,
    SettingsTaskFamilyTransfers,
    SettingsTaskDetectionHint,
    NotifyNeedsInputTitle,
    NotifyFinishedTitle,
    NotifyFailedTitle,
    NotifyFailedExitTitle,
    NotifyDurationBody,
    NotifyFallbackBlockedBody,
    NotifyFallbackDoneBody,
    NotifyFallbackFailedBody,

    // Track 3: File Drop & Image Paste (8)
    AttachmentErrorTitle,
    AttachmentTooLarge,
    AttachmentUnsupportedType,
    AttachmentServerUnsupported,
    AttachmentUploadFailed,
    AttachmentLocalSaveFailed,
    AttachmentClipboardDecodeFailed,
    AttachmentUploadCancelled,
    AttachmentUnsafeShellPath,

    // Track 4 + #23: Closed Tab Restore & Rich Close Guard (16)
    KeyActionReopenClosedTab,
    SettingsConfirmCloseTabLabel,
    SettingsConfirmCloseNever,
    SettingsConfirmCloseRunning,
    SettingsConfirmCloseAlways,
    ModalCloseTabTitle,
    ModalCloseTabPromptActive,
    ModalCloseTabPromptAlways,
    ModalCloseTabRowAgent,
    ModalCloseTabAgentWorking,
    ModalCloseTabAgentBlocked,
    ModalCloseTabAgentIdle,
    ModalCloseTabRowProgram,
    ModalCloseTabProgramGeneric,
    ModalCloseTabRowDirectory,
    ModalCloseTabConfirmBtn,

    // Track 5: Scrollback Encryption (3)
    SettingsHistoryEncryptOn,
    SettingsHistoryEncryptOff,
    SettingsHistoryEncryptHint,
    SettingsHistoryEncryptPausedWarning,

    // Track 6: Power, Cursor & Smooth Scroll (20)
    SettingsCursorCardTitle,
    SettingsCursorStyleLabel,
    SettingsCursorStyleBlock,
    SettingsCursorStyleBar,
    SettingsCursorStyleUnderline,
    SettingsCursorStyleHollow,
    SettingsCursorBlinkLabel,
    SettingsCursorBlinkOff,
    SettingsCursorBlinkClassic,
    SettingsCursorBlinkBreathing,
    SettingsPerformanceCardTitle,
    SettingsSmoothScrollLabel,
    SettingsPowerSavingLabel,
    SettingsPowerSavingAuto,
    SettingsPowerSavingOff,
    SettingsPowerSavingAlways,
    SettingsPowerTierActive,
    PowerTierFull,
    PowerTierReduced,
    PowerTierSaver,

    // Tab Right-Click Context Menu (3)
    TabMenuNew,
    TabMenuRename,
    TabMenuMoveTo,
    // Ticket 03: Close Other Tabs & ReloadConfig Toast
    ModalCloseOtherTabsTitle,
    ModalCloseOtherTabsPrompt,
    ModalCloseOtherTabsConfirmBtn,
    ToastConfigReloaded,
    ToastConfigReloadFailed,
}

impl StrKey {
    /// Complete slice of every `StrKey` variant for exhaustive test coverage.
    pub const ALL: &'static [StrKey] = &[
        // Common buttons & labels
        Self::CommonCancel,
        Self::CommonClose,
        Self::CommonApply,
        Self::CommonApplySave,
        Self::CommonSave,
        Self::CommonDelete,
        Self::CommonRename,
        Self::CommonReset,
        Self::CommonRetry,
        Self::CommonOk,
        Self::CommonShow,
        Self::CommonHide,
        Self::CommonCopy,
        Self::CommonSearch,
        Self::CommonQuit,
        Self::CommonLogin,
        Self::CommonUnnamed,
        Self::CommonRemoteServer,
        Self::CommonLocalServer,
        Self::CommonSaved,
        Self::CommonErrorWithDetail,
        // Chrome, topbar, exit banner, empty state & popovers
        Self::ChromeSettings,
        Self::ChromeSettingsRemote,
        Self::ChromeNewTab,
        Self::ChromeWorkspaces,
        Self::ChromeNewWorkspace,
        Self::ChromeChangeIcon,
        Self::ChromeWorkspaceTabCount,
        Self::ChromeNoOpenTabs,
        Self::ChromeWorkspaceHasNoTabs,
        Self::ChromeExitBannerSignal,
        Self::ChromeExitBannerCode,
        Self::ChromeRestart,
        Self::ChromeConnectedToRemoteAppearance,
        Self::ChromeRemoteListeningClients,
        Self::ChromeLocalServerClients,
        Self::ChromeTunnelProgress,
        Self::ChromeTunnelPublicWithRtt,
        Self::ChromeTunnelPublic,
        Self::ChromeTunnelReconnecting,
        Self::ChromeTunnelErrorSeeSettings,
        Self::ChromeConptyFallback,
        Self::ChromeNewerVersionAvailable,
        Self::ChromeThemeLabel,
        Self::ChromeOpacityLabel,
        Self::ChromeFitRemotePty,
        Self::ChromeFitRemotePtySub,
        Self::ChromeRemoteAccessOnToggle,
        Self::ChromeRemoteAccessOffToggle,
        Self::ChromeRemoteAutoPasswordSub,
        Self::ChromeOpenConfigToml,
        Self::ChromeConfirmStopAll,
        Self::ChromeStopBackgroundServerQuit,
        // Settings categories
        Self::SettingsCatAppearance,
        Self::SettingsCatTerminal,
        Self::SettingsCatHistory,
        Self::SettingsCatKeybindings,
        Self::SettingsCatRemote,
        Self::SettingsCatContent,
        Self::SettingsCatAppearanceShort,
        Self::SettingsCatTerminalShort,
        Self::SettingsCatHistoryShort,
        Self::SettingsCatKeybindingsShort,
        Self::SettingsCatRemoteShort,
        Self::SettingsCatContentShort,
        // Settings -> Appearance
        Self::SettingsLanguageCardTitle,
        Self::SettingsLanguageAuto,
        Self::SettingsLanguageHint,
        Self::SettingsThemeCardTitle,
        Self::SettingsActiveTheme,
        Self::SettingsBrowseThemes,
        Self::SettingsFontWindowCardTitle,
        Self::SettingsFontSummary,
        Self::SettingsBrowseFonts,
        Self::SettingsFontSizeReset,
        Self::SettingsUiFontSummary,
        Self::SettingsBrowseUiFonts,
        Self::SettingsUiFontSizeReset,
        Self::SettingsMinimumContrastLabel,
        // Settings -> Terminal
        Self::SettingsShellBufferCardTitle,
        Self::SettingsDefaultShellLabel,
        Self::SettingsDefaultShellPlaceholder,
        Self::SettingsScrollbackMbLabel,
        Self::SettingsServerConfigCardTitle,
        // Settings -> History
        Self::SettingsHistoryPersistenceOn,
        Self::SettingsHistoryPersistenceOff,
        Self::SettingsHistoryScreenMaxLinesLabel,
        Self::SettingsHistoryShellMaxEntriesLabel,
        Self::SettingsHistoryDirectory,
        Self::SettingsHistoryConfirmClearPrompt,
        Self::SettingsHistoryConfirmClear,
        Self::SettingsHistoryClearCache,
        Self::SettingsHistoryCardTitle,
        // Settings -> Keybindings
        Self::SettingsKeybindingConflict,
        Self::SettingsKeybindingReplaceFor,
        Self::SettingsKeybindingPressKeys,
        Self::SettingsKeybindingUnbound,
        Self::SettingsKeybindingResetAll,
        Self::SettingsKeybindingsCardTitle,
        // Settings -> Remote & Tunnel
        Self::SettingsRemoteLoginButton,
        Self::SettingsRemoteLogoutButton,
        Self::SettingsRemoteServerCardTitle,
        Self::SettingsRemoteAccessCardTitle,
        Self::SettingsRemoteConnectedTo,
        Self::SettingsRemoteLocalEchoOn,
        Self::SettingsRemoteLocalEchoOff,
        Self::SettingsRemoteLocalEchoHint,
        Self::SettingsRemoteLocalListenClients,
        Self::SettingsRemoteLocalListenStarting,
        Self::SettingsRemoteLocalListenOff,
        Self::SettingsRemoteLocalPortLabel,
        Self::SettingsRemoteCloudflareUrl,
        Self::SettingsRemoteCloudflareDetail,
        Self::SettingsRemoteCloudflareConnecting,
        Self::SettingsRemoteCloudflareNone,
        Self::SettingsRemoteCopyUrl,
        Self::SettingsRemoteCopyFixedUrl,
        Self::SettingsRemoteCopyToken,
        Self::SettingsRemotePasswordLabel,
        Self::SettingsRemotePasswordPlaceholder,
        Self::SettingsRemoteRegenerate,
        Self::SettingsRemoteAccessOn,
        Self::SettingsRemoteAccessOff,
        Self::SettingsRemoteStatusStarting,
        Self::SettingsRemoteStatusOff,
        Self::SettingsRemoteStatusStage,
        Self::SettingsRemoteStatusConnectedColo,
        Self::SettingsRemoteStatusConnected,
        Self::SettingsRemoteStatusReconnecting,
        Self::SettingsRemoteStatusError,
        Self::SettingsRemoteNextAutoRetry,
        Self::SettingsRemoteTunnelLogTitle,
        Self::SettingsRemoteCopyLog,
        Self::SettingsRemoteNoTunnelEvents,
        Self::TunnelStageProvisioning,
        Self::TunnelStageDiscoveringEdge,
        Self::TunnelStageConnectingQuic,
        Self::TunnelStageRegistering,
        Self::TunnelStageRetrying,
        // Settings -> Content
        Self::SettingsContentCardTitle,
        Self::SettingsContentSearchUrlLabel,
        Self::SettingsContentUrlClickBehavior,
        Self::SettingsContentUrlClickSmart,
        Self::SettingsContentUrlClickDirect,
        Self::SettingsContentUrlClickModifier,
        // Settings validation messages
        Self::ValidationScrollbackRange,
        Self::ValidationRange,
        Self::ValidationPasswordLength,
        Self::ValidationPasswordMinOnly,
        Self::ValidationPortRange,
        Self::ValidationSearchUrlTemplate,
        // Theme Browser, Font Browser, Workspace & Tab Modals
        Self::ModalThemesTitle,
        Self::ModalThemesSearchPlaceholder,
        Self::ModalThemesFilterAll,
        Self::ModalThemesFilterDark,
        Self::ModalThemesFilterLight,
        Self::ModalThemesTargetSingle,
        Self::ModalThemesMore,
        Self::ModalFontsTitle,
        Self::ModalFontsSearchPlaceholder,
        Self::ModalFontsSectionBuiltIn,
        Self::ModalFontsSectionSystem,
        Self::ModalUiFontsTitle,
        Self::ModalUiFontsSearchPlaceholder,
        Self::ModalRenameWorkspaceTitle,
        Self::ModalRenameWorkspacePrompt,
        Self::ModalRenameWorkspacePlaceholder,
        Self::ModalTabTitlePlaceholder,
        Self::ModalChooseIconTitle,
        Self::ModalChooseIconForWorkspace,
        Self::ModalIconSummaryDefault,
        Self::ModalIconSummary,
        Self::ModalDeleteWorkspaceTitle,
        Self::ModalDeleteWorkspacePrompt,
        Self::ModalCannotDeleteWorkspaceTitle,
        Self::ModalCannotDeleteWorkspaceBody,
        // Quit confirmation modals
        Self::ModalQuitTitle,
        Self::ModalQuitPrompt,
        Self::ModalQuitCountdown,
        Self::ModalQuitKeepServerBtn,
        Self::ModalQuitStopServerBtn,
        Self::ModalQuitStopTitle,
        Self::ModalQuitStopPrompt,
        Self::ModalQuitStopDetail,
        Self::ModalQuitStopConfirmBtn,
        // Remote Connecting / Failed / Stopped / Login modals
        Self::RemoteConnectingTitle,
        Self::RemoteConnectingDialing,
        Self::RemoteConnectingAuthenticating,
        Self::RemoteConnectingSyncing,
        Self::RemoteConnectingStartingLocal,
        Self::RemoteConnectingRetrying,
        Self::RemoteConnectFailedTitle,
        Self::RemoteBtnSwitchToLocal,
        Self::RemoteBtnEditUrl,
        Self::RemoteBtnLoginToRemote,
        Self::RemoteErrAuth401,
        Self::RemoteErrForbidden403,
        Self::RemoteErrNotFound404,
        Self::RemoteErrRateLimited429,
        Self::RemoteErrHttpStatus,
        Self::RemoteErrTimeout,
        Self::RemoteErrConnectionFailed,
        Self::RemoteErrProtocolMismatch,
        Self::RemoteErrStartLocalFailed,
        Self::RemoteStoppedHostTitle,
        Self::RemoteStoppedHostBody,
        Self::RemoteStoppedDisabledTitle,
        Self::RemoteStoppedDisabledBody,
        Self::RemoteStoppedRevokedTitle,
        Self::RemoteStoppedRevokedBody,
        Self::RemoteLoginTitle,
        Self::RemoteLoginUrlLabel,
        Self::RemoteLoginUrlPlaceholder,
        Self::RemoteLoginRememberCheckbox,
        Self::RemoteLoginErrEmpty,
        Self::RemoteLoginErrMissingToken,
        Self::RemoteLoginErrInsecureHttp,
        Self::RemoteLoginErrInvalidUrl,
        // Runtime feedback & notices
        Self::RuntimeInvalidSearchUrlTitle,
        Self::RuntimeInvalidSearchUrlBody,
        Self::RuntimeInvalidSearchUrlShortBody,
        Self::RuntimeHistoryClearRequested,
        Self::RuntimeRemoteEnabledGeneratedPw,
        Self::RuntimeFailedGeneratePassword,
        Self::RuntimeRemotePasswordTooShort,
        Self::RuntimeTunnelUrlNotReady,
        Self::RuntimeRemotePasswordEmpty,
        Self::RuntimeCopiedPublicUrlUnsaved,
        Self::RuntimeCopiedPublicUrl,
        Self::RuntimeCopiedFixedUrl,
        Self::RuntimeFixedUrlError,
        Self::RuntimeCopiedTokenUnsaved,
        Self::RuntimeCopiedToken,
        Self::RuntimeRegeneratedPassword,
        Self::RuntimeRetryingTunnel,
        Self::RuntimeNoTunnelLogs,
        Self::RuntimeCopiedTunnelLogs,
        Self::RuntimeSavedGeneratedPw,
        Self::RuntimeConfigSaveFailed,
        Self::RuntimeProtocolMismatchShort,
        // Keybinding action labels and category titles
        Self::SettingsKeybindingsCatWindow,
        Self::SettingsKeybindingsCatTabs,
        Self::SettingsKeybindingsCatClipboard,
        Self::SettingsKeybindingsCatSearch,
        Self::SettingsKeybindingsCatScrollback,
        Self::SettingsKeybindingsCatDisplay,
        Self::KeyActionQuitGui,
        Self::KeyActionQuitStopServer,
        Self::KeyActionNewWindow,
        Self::KeyActionCloseWindow,
        Self::KeyActionNextWindow,
        Self::KeyActionMinimizeWindow,
        Self::KeyActionToggleFullscreen,
        Self::KeyActionNewTab,
        Self::KeyActionCloseTab,
        Self::KeyActionPrevTab,
        Self::KeyActionNextTab,
        Self::KeyActionMoveTabLeft,
        Self::KeyActionMoveTabRight,
        Self::KeyActionCloseOtherTabs,
        Self::KeyActionOpenSettings,
        Self::KeyActionToggleWorkspace,
        Self::KeyActionCopy,
        Self::KeyActionPaste,
        Self::KeyActionPasteEscaped,
        Self::KeyActionSelectAll,
        Self::KeyActionToggleSelectionMode,
        Self::KeyActionFind,
        Self::KeyActionFindNext,
        Self::KeyActionFindPrevious,
        Self::KeyActionFindSelection,
        Self::KeyActionFontSizeIncrease,
        Self::KeyActionFontSizeDecrease,
        Self::KeyActionFontSizeReset,
        Self::KeyActionScrollLineUp,
        Self::KeyActionScrollLineDown,
        Self::KeyActionScrollPageUp,
        Self::KeyActionScrollPageDown,
        Self::KeyActionScrollToTop,
        Self::KeyActionScrollToBottom,
        Self::KeyActionClearScrollback,
        Self::KeyActionSoftResetTerminal,
        Self::KeyActionHardResetTerminal,
        Self::KeyActionReloadConfig,
        Self::KeyActionCommandPalette,
        Self::KeyActionSelectTab1,
        Self::KeyActionSelectTab2,
        Self::KeyActionSelectTab3,
        Self::KeyActionSelectTab4,
        Self::KeyActionSelectTab5,
        Self::KeyActionSelectTab6,
        Self::KeyActionSelectTab7,
        Self::KeyActionSelectTab8,
        Self::KeyActionSelectTab9,
        // macOS Native Menu Bar
        Self::MenuSettings,
        Self::MenuQuitDorat,
        Self::MenuQuitStopServer,
        Self::MenuWorkspace,
        Self::MenuEdit,
        Self::MenuView,
        Self::MenuWindow,
        Self::MenuMinimize,
        Self::MenuZoom,
        // Track 1: SSH Quick Connect
        Self::KeyActionOpenSshMenu,
        Self::SettingsCatSsh,
        Self::SettingsCatSshShort,
        Self::ChromeSshQuickConnect,
        Self::ChromeSshEmptyHint,
        Self::ChromeSshManageHosts,
        Self::SettingsSshAddCardTitle,
        Self::SettingsSshEditCardTitle,
        Self::SettingsSshListCardTitle,
        Self::SettingsSshTitleLabel,
        Self::SettingsSshTitlePlaceholder,
        Self::SettingsSshCommandLabel,
        Self::SettingsSshCommandPlaceholder,
        Self::SettingsSshAddButton,
        Self::SettingsSshSaveButton,
        Self::SettingsSshCancelButton,
        Self::SettingsSshEmptyListHint,
        Self::SettingsSshSavedNotice,
        Self::SettingsSshDeletedNotice,
        Self::SettingsSshValidationEmpty,
        Self::SettingsSshValidationInvalidChars,
        Self::SettingsSshValidationTooLong,
        // Track 2: Coding Agent Perception & Notifications
        Self::SettingsNotificationsCardTitle,
        Self::SettingsNotifyAgentPolicyLabel,
        Self::SettingsNotifyTaskPolicyLabel,
        Self::SettingsNotifyPolicyOff,
        Self::SettingsNotifyPolicyBlockedOnly,
        Self::SettingsNotifyPolicyBlockedAndDone,
        Self::SettingsNotifyIncludePromptSummary,
        Self::SettingsNotifyPolicyHint,
        Self::SettingsTaskDetectionCardTitle,
        Self::SettingsTaskDetectionEnabled,
        Self::SettingsTaskFamilyPrompts,
        Self::SettingsTaskFamilyTests,
        Self::SettingsTaskFamilyBuilds,
        Self::SettingsTaskFamilyInfra,
        Self::SettingsTaskFamilyTransfers,
        Self::SettingsTaskDetectionHint,
        Self::NotifyNeedsInputTitle,
        Self::NotifyFinishedTitle,
        Self::NotifyFailedTitle,
        Self::NotifyFailedExitTitle,
        Self::NotifyDurationBody,
        Self::NotifyFallbackBlockedBody,
        Self::NotifyFallbackDoneBody,
        Self::NotifyFallbackFailedBody,
        // Track 3: File Drop & Image Paste
        Self::AttachmentErrorTitle,
        Self::AttachmentTooLarge,
        Self::AttachmentUnsupportedType,
        Self::AttachmentServerUnsupported,
        Self::AttachmentUploadFailed,
        Self::AttachmentLocalSaveFailed,
        Self::AttachmentClipboardDecodeFailed,
        Self::AttachmentUploadCancelled,
        Self::AttachmentUnsafeShellPath,
        // Track 4 + #23: Closed Tab Restore & Rich Close Guard
        Self::KeyActionReopenClosedTab,
        Self::SettingsConfirmCloseTabLabel,
        Self::SettingsConfirmCloseNever,
        Self::SettingsConfirmCloseRunning,
        Self::SettingsConfirmCloseAlways,
        Self::ModalCloseTabTitle,
        Self::ModalCloseTabPromptActive,
        Self::ModalCloseTabPromptAlways,
        Self::ModalCloseTabRowAgent,
        Self::ModalCloseTabAgentWorking,
        Self::ModalCloseTabAgentBlocked,
        Self::ModalCloseTabAgentIdle,
        Self::ModalCloseTabRowProgram,
        Self::ModalCloseTabProgramGeneric,
        Self::ModalCloseTabRowDirectory,
        Self::ModalCloseTabConfirmBtn,
        // Track 5: Scrollback Encryption
        Self::SettingsHistoryEncryptOn,
        Self::SettingsHistoryEncryptOff,
        Self::SettingsHistoryEncryptHint,
        Self::SettingsHistoryEncryptPausedWarning,
        // Track 6: Power, Cursor & Smooth Scroll
        Self::SettingsCursorCardTitle,
        Self::SettingsCursorStyleLabel,
        Self::SettingsCursorStyleBlock,
        Self::SettingsCursorStyleBar,
        Self::SettingsCursorStyleUnderline,
        Self::SettingsCursorStyleHollow,
        Self::SettingsCursorBlinkLabel,
        Self::SettingsCursorBlinkOff,
        Self::SettingsCursorBlinkClassic,
        Self::SettingsCursorBlinkBreathing,
        Self::SettingsPerformanceCardTitle,
        Self::SettingsSmoothScrollLabel,
        Self::SettingsPowerSavingLabel,
        Self::SettingsPowerSavingAuto,
        Self::SettingsPowerSavingOff,
        Self::SettingsPowerSavingAlways,
        Self::SettingsPowerTierActive,
        Self::PowerTierFull,
        Self::PowerTierReduced,
        Self::PowerTierSaver,
        // Tab Right-Click Context Menu
        Self::TabMenuNew,
        Self::TabMenuRename,
        Self::TabMenuMoveTo,
        // Ticket 03: Close Other Tabs & ReloadConfig Toast
        Self::ModalCloseOtherTabsTitle,
        Self::ModalCloseOtherTabsPrompt,
        Self::ModalCloseOtherTabsConfirmBtn,
        Self::ToastConfigReloaded,
        Self::ToastConfigReloadFailed,
    ];
}

/// Returns the static localized string for `(lang, key)`.
pub const fn t(lang: Language, key: StrKey) -> &'static str {
    match lang {
        Language::ZhCn => zh_cn::lookup(key),
        Language::ZhTw => zh_tw::lookup(key),
        Language::Ja => ja::lookup(key),
        Language::Ko => ko::lookup(key),
        Language::En => en::lookup(key),
        Language::Fr => fr::lookup(key),
        Language::De => de::lookup(key),
        Language::Es => es::lookup(key),
        Language::Ru => ru::lookup(key),
    }
}

/// Formats a template string in a single pass, replacing `{name}` placeholders matched
/// in `args` while leaving unmatched `{tokens}` (such as literal `{query}`) intact
/// and preventing substituted values from triggering chained replacements.
pub fn format_template(template: &str, args: &[(&str, &str)]) -> String {
    if args.is_empty() {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 1..];
        if let Some(end) = after_open.find('}') {
            let token = &after_open[..end];
            if let Some((_, val)) = args.iter().find(|(k, _)| *k == token) {
                out.push_str(val);
            } else {
                out.push('{');
                out.push_str(token);
                out.push('}');
            }
            rest = &after_open[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Formats a localized template string in a single pass via [`format_template`].
pub fn tf(lang: Language, key: StrKey, args: &[(&str, &str)]) -> String {
    format_template(t(lang, key), args)
}
