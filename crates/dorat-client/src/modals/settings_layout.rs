use dorat_core::config::{
    Config, ConfigPatch, MAX_HISTORY_SCREEN_MAX_LINES, MAX_HISTORY_SHELL_MAX_ENTRIES,
    MAX_SCROLLBACK_MAX_BYTES, is_valid_search_url_template,
};
use dorat_core::i18n::{Language, StrKey, t, tf};
use dorat_core::icons::UiIconId;
use dorat_core::keybindings::{KeyActionId, KeyBinding};
use dorat_core::security::MIN_REMOTE_PASSWORD_LEN;

use crate::chrome::{HitTarget, RectF, UiMetrics};
use crate::render_scene::UiFontMetrics;
use crate::text_field::TextFieldState;

use super::{
    ModalAction, ModalButtonVisual, ModalLabelVisual, ModalLayout, ModalLayoutInput,
    ModalProgressBarVisual, ModalSectionCard, ModalTextFieldVisual, clamp_modal_rect,
    is_feedback_danger, is_modal_hovered, measure_button_width_scaled,
};

/// Seven macOS System Settings sidebar categories covering every `config.toml` option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SettingsCategory {
    #[default]
    Appearance,
    Terminal,
    History,
    Keybindings,
    Remote,
    Ssh,
    Content,
}

impl SettingsCategory {
    pub const ALL: [SettingsCategory; 7] = [
        Self::Appearance,
        Self::Terminal,
        Self::History,
        Self::Keybindings,
        Self::Remote,
        Self::Ssh,
        Self::Content,
    ];

    pub const fn label(self) -> &'static str {
        self.label_localized(Language::En)
    }

    pub const fn label_localized(self, lang: Language) -> &'static str {
        match self {
            Self::Appearance => t(lang, StrKey::SettingsCatAppearance),
            Self::Terminal => t(lang, StrKey::SettingsCatTerminal),
            Self::History => t(lang, StrKey::SettingsCatHistory),
            Self::Keybindings => t(lang, StrKey::SettingsCatKeybindings),
            Self::Remote => t(lang, StrKey::SettingsCatRemote),
            Self::Ssh => t(lang, StrKey::SettingsCatSsh),
            Self::Content => t(lang, StrKey::SettingsCatContent),
        }
    }

    pub const fn short_label(self) -> &'static str {
        self.short_label_localized(Language::En)
    }

    pub const fn short_label_localized(self, lang: Language) -> &'static str {
        match self {
            Self::Appearance => t(lang, StrKey::SettingsCatAppearanceShort),
            Self::Terminal => t(lang, StrKey::SettingsCatTerminalShort),
            Self::History => t(lang, StrKey::SettingsCatHistoryShort),
            Self::Keybindings => t(lang, StrKey::SettingsCatKeybindingsShort),
            Self::Remote => t(lang, StrKey::SettingsCatRemoteShort),
            Self::Ssh => t(lang, StrKey::SettingsCatSshShort),
            Self::Content => t(lang, StrKey::SettingsCatContentShort),
        }
    }

    pub const fn icon(self) -> UiIconId {
        match self {
            Self::Appearance => UiIconId::Theme,
            Self::Terminal => UiIconId::Font,
            Self::History => UiIconId::History,
            Self::Keybindings => UiIconId::Keyboard,
            Self::Remote => UiIconId::Globe,
            Self::Ssh => UiIconId::ExternalLink,
            Self::Content => UiIconId::Spark,
        }
    }
}

/// Identifies each editable `TextFieldState` inside `ActiveModal::Settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsFieldId {
    Shell,
    ScrollbackMb,
    HistoryScreenMaxLines,
    HistoryShellMaxEntries,
    RemotePassword,
    RemotePort,
    SshHostTitle,
    SshHostCommand,
    ContentSearchUrlTemplate,
}

impl SettingsFieldId {
    pub fn fields_in_category(category: SettingsCategory, is_remote: bool) -> &'static [Self] {
        match category {
            SettingsCategory::Appearance | SettingsCategory::Keybindings => &[],
            SettingsCategory::Terminal => &[Self::Shell, Self::ScrollbackMb],
            SettingsCategory::History => {
                &[Self::HistoryScreenMaxLines, Self::HistoryShellMaxEntries]
            }
            SettingsCategory::Remote => {
                if is_remote {
                    &[]
                } else {
                    &[Self::RemotePort, Self::RemotePassword]
                }
            }
            SettingsCategory::Ssh => &[Self::SshHostTitle, Self::SshHostCommand],
            SettingsCategory::Content => &[Self::ContentSearchUrlTemplate],
        }
    }
}

/// All text input buffers inside `ActiveModal::Settings`.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsFields {
    pub shell: TextFieldState,
    pub scrollback_mb: TextFieldState,
    pub scrollback_mb_initial: String,
    pub history_screen_max_lines: TextFieldState,
    pub history_shell_max_entries: TextFieldState,
    pub remote_password: TextFieldState,
    pub remote_port: TextFieldState,
    pub ssh_host_title: TextFieldState,
    pub ssh_host_command: TextFieldState,
    pub editing_ssh_index: Option<usize>,
    pub content_search_url_template: TextFieldState,
    pub focused: Option<SettingsFieldId>,
}

impl SettingsFields {
    pub fn from_config(cfg: &Config) -> Self {
        Self::from_config_localized(cfg, cfg.resolved_language())
    }

    pub fn from_config_localized(cfg: &Config, lang: Language) -> Self {
        let mb = cfg.scrollback_max_bytes / (1024 * 1024);
        let scrollback_mb_initial = mb.to_string();
        let min_pw = MIN_REMOTE_PASSWORD_LEN.to_string();
        Self {
            shell: TextFieldState::new(cfg.shell.as_deref().unwrap_or(""))
                .with_placeholder(t(lang, StrKey::SettingsDefaultShellPlaceholder)),
            scrollback_mb: TextFieldState::new(&scrollback_mb_initial).with_placeholder("8"),
            scrollback_mb_initial,
            history_screen_max_lines: TextFieldState::new(cfg.history.screen_max_lines.to_string())
                .with_placeholder("5000"),
            history_shell_max_entries: TextFieldState::new(
                cfg.history.shell_max_entries.to_string(),
            )
            .with_placeholder("2000"),
            remote_password: TextFieldState::new(&cfg.remote.password)
                .with_password(true)
                .with_placeholder(tf(
                    lang,
                    StrKey::SettingsRemotePasswordPlaceholder,
                    &[("min", &min_pw)],
                )),
            remote_port: TextFieldState::new(cfg.remote.port.to_string()).with_placeholder("31577"),
            ssh_host_title: TextFieldState::new("")
                .with_placeholder(t(lang, StrKey::SettingsSshTitlePlaceholder)),
            ssh_host_command: TextFieldState::new("")
                .with_placeholder(t(lang, StrKey::SettingsSshCommandPlaceholder)),
            editing_ssh_index: None,
            content_search_url_template: TextFieldState::new(&cfg.content.search_url_template)
                .with_placeholder("https://www.google.com/search?q={query}"),
            focused: None,
        }
    }

    pub fn refresh_placeholders(&mut self, lang: Language) {
        let min_pw = MIN_REMOTE_PASSWORD_LEN.to_string();
        self.shell.placeholder = t(lang, StrKey::SettingsDefaultShellPlaceholder).to_string();
        self.remote_password.placeholder = tf(
            lang,
            StrKey::SettingsRemotePasswordPlaceholder,
            &[("min", &min_pw)],
        );
        self.ssh_host_title.placeholder =
            t(lang, StrKey::SettingsSshTitlePlaceholder).to_string();
        self.ssh_host_command.placeholder =
            t(lang, StrKey::SettingsSshCommandPlaceholder).to_string();
    }

    pub fn reset_ssh_form(&mut self, lang: Language) {
        self.ssh_host_title =
            TextFieldState::new("").with_placeholder(t(lang, StrKey::SettingsSshTitlePlaceholder));
        self.ssh_host_command = TextFieldState::new("")
            .with_placeholder(t(lang, StrKey::SettingsSshCommandPlaceholder));
        self.editing_ssh_index = None;
        if matches!(
            self.focused,
            Some(SettingsFieldId::SshHostTitle | SettingsFieldId::SshHostCommand)
        ) {
            self.focused = None;
        }
    }

    pub fn get(&self, id: SettingsFieldId) -> &TextFieldState {
        match id {
            SettingsFieldId::Shell => &self.shell,
            SettingsFieldId::ScrollbackMb => &self.scrollback_mb,
            SettingsFieldId::HistoryScreenMaxLines => &self.history_screen_max_lines,
            SettingsFieldId::HistoryShellMaxEntries => &self.history_shell_max_entries,
            SettingsFieldId::RemotePassword => &self.remote_password,
            SettingsFieldId::RemotePort => &self.remote_port,
            SettingsFieldId::SshHostTitle => &self.ssh_host_title,
            SettingsFieldId::SshHostCommand => &self.ssh_host_command,
            SettingsFieldId::ContentSearchUrlTemplate => &self.content_search_url_template,
        }
    }

    pub fn get_mut(&mut self, id: SettingsFieldId) -> &mut TextFieldState {
        match id {
            SettingsFieldId::Shell => &mut self.shell,
            SettingsFieldId::ScrollbackMb => &mut self.scrollback_mb,
            SettingsFieldId::HistoryScreenMaxLines => &mut self.history_screen_max_lines,
            SettingsFieldId::HistoryShellMaxEntries => &mut self.history_shell_max_entries,
            SettingsFieldId::RemotePassword => &mut self.remote_password,
            SettingsFieldId::RemotePort => &mut self.remote_port,
            SettingsFieldId::SshHostTitle => &mut self.ssh_host_title,
            SettingsFieldId::SshHostCommand => &mut self.ssh_host_command,
            SettingsFieldId::ContentSearchUrlTemplate => &mut self.content_search_url_template,
        }
    }

    pub fn focused_field(&self) -> Option<&TextFieldState> {
        self.focused.map(|id| self.get(id))
    }

    pub fn focused_field_mut(&mut self) -> Option<&mut TextFieldState> {
        self.focused.map(|id| self.get_mut(id))
    }

    pub fn cycle_focus(&mut self, category: SettingsCategory, is_remote: bool) {
        let list = SettingsFieldId::fields_in_category(category, is_remote);
        if list.is_empty() {
            self.focused = None;
            return;
        }
        let next = match self.focused.and_then(|cur| list.iter().position(|f| *f == cur)) {
            Some(idx) => list[(idx + 1) % list.len()],
            None => list[0],
        };
        self.focused = Some(next);
    }

    /// Validates all fields in `category` (or all fields when saving) and produces atomic `ConfigPatch`es.
    /// Returns `Err(summary)` and sets inline `.error` on invalid fields if validation fails.
    pub fn validate_and_collect_patches(
        &mut self,
        current: &Config,
        is_remote: bool,
    ) -> Result<Vec<ConfigPatch>, String> {
        let lang = current.resolved_language();
        let mut patches = Vec::new();
        let mut first_error: Option<String> = None;
        let mut record_err = |field: &mut TextFieldState, msg: String| {
            if first_error.is_none() {
                first_error = Some(msg.clone());
            }
            field.set_error(Some(msg));
        };

        // 1. Shell
        self.shell.set_error(None);
        let shell_trimmed = self.shell.text.trim();
        let shell_opt = if shell_trimmed.is_empty() {
            None
        } else {
            Some(shell_trimmed.to_string())
        };
        if shell_opt != current.shell {
            patches.push(ConfigPatch::Shell(shell_opt));
        }

        // 2. Scrollback MB (only parse & patch when edited, preserving non-integer-MiB values)
        self.scrollback_mb.set_error(None);
        if self.scrollback_mb.text != self.scrollback_mb_initial {
            match self.scrollback_mb.text.trim().parse::<usize>() {
                Ok(mb) if mb.saturating_mul(1024 * 1024) <= MAX_SCROLLBACK_MAX_BYTES => {
                    let bytes = mb.saturating_mul(1024 * 1024);
                    if bytes != current.scrollback_max_bytes {
                        patches.push(ConfigPatch::ScrollbackMaxBytes(bytes));
                    }
                }
                _ => {
                    let max_mb = (MAX_SCROLLBACK_MAX_BYTES / (1024 * 1024)).to_string();
                    record_err(
                        &mut self.scrollback_mb,
                        tf(lang, StrKey::ValidationScrollbackRange, &[("max", &max_mb)]),
                    );
                }
            }
        }

        // 3. History screen max lines
        self.history_screen_max_lines.set_error(None);
        match self.history_screen_max_lines.text.trim().parse::<usize>() {
            Ok(lines) if lines <= MAX_HISTORY_SCREEN_MAX_LINES => {
                if lines != current.history.screen_max_lines {
                    patches.push(ConfigPatch::HistoryScreenMaxLines(lines));
                }
            }
            _ => {
                let max_str = MAX_HISTORY_SCREEN_MAX_LINES.to_string();
                record_err(
                    &mut self.history_screen_max_lines,
                    tf(lang, StrKey::ValidationRange, &[("max", &max_str)]),
                );
            }
        }

        // 4. History shell max entries
        self.history_shell_max_entries.set_error(None);
        match self.history_shell_max_entries.text.trim().parse::<usize>() {
            Ok(entries) if entries <= MAX_HISTORY_SHELL_MAX_ENTRIES => {
                if entries != current.history.shell_max_entries {
                    patches.push(ConfigPatch::HistoryShellMaxEntries(entries));
                }
            }
            _ => {
                let max_str = MAX_HISTORY_SHELL_MAX_ENTRIES.to_string();
                record_err(
                    &mut self.history_shell_max_entries,
                    tf(lang, StrKey::ValidationRange, &[("max", &max_str)]),
                );
            }
        }

        // 5. Remote settings (local client only: 127.0.0.1 port + password)
        if !is_remote {
            self.remote_password.set_error(None);
            let pw = &self.remote_password.text;
            if !pw.is_empty() && pw.chars().count() < MIN_REMOTE_PASSWORD_LEN {
                let min_str = MIN_REMOTE_PASSWORD_LEN.to_string();
                record_err(
                    &mut self.remote_password,
                    tf(lang, StrKey::ValidationPasswordLength, &[("min", &min_str)]),
                );
            } else if *pw != current.remote.password {
                patches.push(ConfigPatch::RemotePassword(pw.clone()));
            }

            self.remote_port.set_error(None);
            match self.remote_port.text.trim().parse::<u16>() {
                Ok(p) if p >= 1 => {
                    if p != current.remote.port {
                        patches.push(ConfigPatch::RemotePort(p));
                    }
                }
                _ => record_err(
                    &mut self.remote_port,
                    t(lang, StrKey::ValidationPortRange).to_string(),
                ),
            }
        }

        // 6. Content search URL template
        self.content_search_url_template.set_error(None);
        let tpl = self.content_search_url_template.text.trim();
        if is_valid_search_url_template(tpl) {
            if tpl != current.content.search_url_template {
                patches.push(ConfigPatch::SearchUrlTemplate(tpl.to_string()));
            }
        } else {
            record_err(
                &mut self.content_search_url_template,
                t(lang, StrKey::ValidationSearchUrlTemplate).to_string(),
            );
        }

        if let Some(err) = first_error {
            Err(err)
        } else {
            Ok(patches)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_settings_modal(
    input: &ModalLayoutInput<'_>,
    category: SettingsCategory,
    raw_scroll_y: f32,
    recording_action: Option<KeyActionId>,
    pending_conflict: Option<&(KeyActionId, KeyActionId, KeyBinding)>,
    fields: &SettingsFields,
    confirm_clear_history: bool,
    confirm_stop_server: bool,
    save_feedback: Option<&str>,
) -> ModalLayout {
    let lang = input.config.resolved_language();
    let ui = input.ui_metrics();
    let ui_font_holder = input.effective_ui_font_metrics();
    let ui_char_w: &UiFontMetrics = ui_font_holder.as_ref();
    let modal_scale = ui.scale.clamp(1.0, 1.55);
    let modal_rect = clamp_modal_rect(
        680.0 * modal_scale,
        480.0 * modal_scale,
        input.win_w,
        input.win_h,
    );
    let header_h = ui.header_h.min(modal_rect.h);
    let footer_h = ui.footer_h.min((modal_rect.h - header_h).max(0.0));
    let collapsed = modal_rect.w < 560.0;

    let close_sz = (header_h - 12.0).clamp(22.0, 32.0);
    let close_button = (modal_rect.w >= 40.0 && header_h >= 24.0).then(|| ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - close_sz - 8.0,
            modal_rect.y + (header_h - close_sz) * 0.5,
            close_sz,
            close_sz,
        ),
        label: String::new(),
        target: ModalAction::Close,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::Close),
        danger: false,
        ui_icon: Some(UiIconId::Close),
        checkbox: None,
    });

    let mut static_buttons = Vec::new();
    let mut static_labels = Vec::new();
    let mut sidebar_rect = None;

    let (vp_x, vp_y, vp_w, vp_h) = if collapsed {
        let tabs_h = ui.row_h.min((modal_rect.h - header_h - footer_h).max(0.0));
        let tab_count = SettingsCategory::ALL.len() as f32;
        let tab_gap = 3.0_f32;
        let avail_w = (modal_rect.w - 16.0).max(0.0);
        let tab_w = ((avail_w - tab_gap * (tab_count - 1.0)) / tab_count).max(0.0);
        for (idx, cat) in SettingsCategory::ALL.iter().enumerate() {
            let tx = modal_rect.x + 8.0 + (idx as f32) * (tab_w + tab_gap);
            let target = ModalAction::SelectSettingsCategory(*cat);
            static_buttons.push(ModalButtonVisual {
                rect: RectF::new(tx, modal_rect.y + header_h + 2.0, tab_w, (tabs_h - 4.0).max(0.0)),
                label: if tab_w >= 64.0 {
                    cat.short_label_localized(lang).to_string()
                } else {
                    String::new()
                },
                target: target.clone(),
                enabled: true,
                active: *cat == category,
                hovered: is_modal_hovered(input.hovered_target, &target),
                danger: false,
                ui_icon: Some(cat.icon()),
                checkbox: None,
            });
        }
        (
            modal_rect.x + 8.0,
            modal_rect.y + header_h + tabs_h + 4.0,
            (modal_rect.w - 16.0).max(0.0),
            (modal_rect.h - header_h - tabs_h - footer_h - 8.0).max(0.0),
        )
    } else {
        let max_cat_w = SettingsCategory::ALL
            .iter()
            .map(|c| ui_char_w.measure_text(c.label_localized(lang), false, 0.86))
            .fold(0.0_f32, f32::max);
        let base_sb_w = if modal_rect.w >= 620.0 {
            166.0_f32
        } else {
            156.0_f32
        };
        let sb_w = (max_cat_w + 46.0)
            .max(base_sb_w)
            .min(modal_rect.w * 0.36);
        let sb_h = (modal_rect.h - header_h - footer_h).max(0.0);
        sidebar_rect = Some(RectF::new(modal_rect.x, modal_rect.y + header_h, sb_w, sb_h));
        let mut sy = modal_rect.y + header_h + 10.0;
        let sb_row_h = ui.row_h;
        for cat in SettingsCategory::ALL {
            let target = ModalAction::SelectSettingsCategory(cat);
            static_buttons.push(ModalButtonVisual {
                rect: RectF::new(modal_rect.x + 8.0, sy, (sb_w - 16.0).max(0.0), sb_row_h),
                label: cat.label_localized(lang).to_string(),
                target: target.clone(),
                enabled: true,
                active: cat == category,
                hovered: is_modal_hovered(input.hovered_target, &target),
                danger: false,
                ui_icon: Some(cat.icon()),
                checkbox: None,
            });
            sy += sb_row_h + 4.0;
        }
        (
            modal_rect.x + sb_w + 10.0,
            modal_rect.y + header_h + 8.0,
            (modal_rect.w - sb_w - 20.0).max(0.0),
            (modal_rect.h - header_h - footer_h - 16.0).max(0.0),
        )
    };

    let scroll_viewport = RectF::new(vp_x, vp_y, vp_w, vp_h);
    let content_w = (vp_w - 10.0).max(0.0); // Reserve space for thin scrollbar

    let pad = 10.0_f32;
    let inner_w = (content_w - pad * 2.0).max(0.0);
    let row_h = ui.btn_h;
    let field_h = ui.field_h;
    let card_header_h = ui.card_header_h;
    let label_h = ui.label_row_h;
    let sub_label_h = ui.sub_label_h;
    let small_line_h = (ui.cell_h * 0.80 + 4.0).round().max(16.0);
    let gap = 6.0_f32;

    let pane = crate::settings_panes::build_category_pane(
        category,
        &crate::settings_panes::PaneBuildContext {
            input,
            lang,
            ui,
            ui_char_w,
            content_w,
            pad,
            inner_w,
            row_h,
            field_h,
            card_header_h,
            label_h,
            sub_label_h,
            small_line_h,
            gap,
            recording_action,
            pending_conflict,
            fields,
            confirm_clear_history,
            confirm_stop_server,
        },
    );
    let cy = pane.content_h;
    let mut scroll_cards = pane.cards;
    let mut scroll_labels = pane.labels;
    let mut scroll_buttons = pane.buttons;
    let mut scroll_fields = pane.fields;
    let mut scroll_progress_bars = pane.progress_bars;

    let content_h = cy.max(0.0);
    let max_scroll = (content_h - scroll_viewport.h).max(0.0);
    let clamped_scroll = if raw_scroll_y.is_finite() {
        raw_scroll_y.clamp(0.0, max_scroll)
    } else {
        0.0
    };

    // Translate scrollable coordinates into window-space with clamped scroll_y applied.
    let ox = scroll_viewport.x;
    let oy = scroll_viewport.y - clamped_scroll;
    offset_scroll_elements(
        ox,
        oy,
        &mut scroll_cards,
        &mut scroll_labels,
        &mut scroll_buttons,
        &mut scroll_fields,
        &mut scroll_progress_bars,
    );

    // Footer bar: feedback notice + Save/Apply & Close buttons
    let foot_y = modal_rect.bottom() - footer_h;
    let btn_h = ui.btn_h.min((footer_h - 6.0).max(0.0));
    let btn_y = foot_y + (footer_h - btn_h) * 0.5;
    let save_lbl = t(lang, StrKey::CommonApplySave);
    let close_lbl = t(lang, StrKey::CommonClose);
    let save_w = measure_button_width_scaled(save_lbl, false, 96.0, modal_rect.w * 0.45, ui_char_w);
    let close_w =
        measure_button_width_scaled(close_lbl, false, 72.0, modal_rect.w * 0.32, ui_char_w);

    if let Some(fb) = save_feedback.or(input.status_message) {
        let danger = is_feedback_danger(fb, lang);
        static_labels.push(ModalLabelVisual {
            x: modal_rect.x + 12.0,
            y: btn_y + ((btn_h - ui.cell_h * 0.82) * 0.5).max(2.0),
            max_w: (modal_rect.w - save_w - close_w - 36.0).max(0.0),
            text: fb.to_string(),
            bold: false,
            muted: !danger,
            danger,
            scale: 0.82,
        });
    }

    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(
            modal_rect.right() - save_w - close_w - 16.0,
            btn_y,
            close_w,
            btn_h,
        ),
        label: close_lbl.to_string(),
        target: ModalAction::Close,
        enabled: true,
        active: false,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::Close),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });
    static_buttons.push(ModalButtonVisual {
        rect: RectF::new(modal_rect.right() - save_w - 10.0, btn_y, save_w, btn_h),
        label: save_lbl.to_string(),
        target: ModalAction::SaveSettings,
        enabled: true,
        active: true,
        hovered: is_modal_hovered(input.hovered_target, &ModalAction::SaveSettings),
        danger: false,
        ui_icon: None,
        checkbox: None,
    });

    ModalLayout {
        backdrop_dismissible: false,
        modal_rect,
        title: if input.is_remote {
            t(lang, StrKey::ChromeSettingsRemote).to_string()
        } else {
            t(lang, StrKey::ChromeSettings).to_string()
        },
        close_button,
        sidebar_rect,
        static_cards: Vec::new(),
        static_progress_bars: Vec::new(),
        static_labels,
        static_buttons,
        static_fields: Vec::new(),
        scroll_viewport: Some(scroll_viewport),
        scroll_content_h: content_h,
        scroll_y: clamped_scroll,
        scroll_cards,
        scroll_labels,
        scroll_buttons,
        scroll_fields,
        scroll_progress_bars,
        scroll_swatches: Vec::new(),
        scroll_font_rows: Vec::new(),
        scroll_icon_tiles: Vec::new(),
        font_preview_rect: None,
        font_preview_name: None,
        font_preview_size: input.config.font_size,
        font_preview_use_ui_font: false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn push_labeled_field(
    labels: &mut Vec<ModalLabelVisual>,
    fields_out: &mut Vec<ModalTextFieldVisual>,
    x: f32,
    mut y: f32,
    w: f32,
    label: &str,
    id: SettingsFieldId,
    fields: &SettingsFields,
    hovered_target: Option<&HitTarget>,
    has_reveal: bool,
    lang: Language,
    ui: UiMetrics,
    ui_char_w: &UiFontMetrics,
) -> f32 {
    labels.push(ModalLabelVisual {
        x,
        y,
        max_w: w,
        text: label.to_string(),
        bold: false,
        muted: false,
        danger: false,
        scale: 0.84,
    });
    y += ui.sub_label_h;

    let field_state = fields.get(id).clone();
    let rev_lbl = if field_state.reveal_password {
        t(lang, StrKey::CommonHide)
    } else {
        t(lang, StrKey::CommonShow)
    };
    let rev_w = if has_reveal {
        measure_button_width_scaled(rev_lbl, false, 54.0, (w * 0.3).max(54.0), ui_char_w)
    } else {
        0.0
    };
    let field_w = if has_reveal {
        (w - rev_w - 6.0).max(0.0)
    } else {
        w
    };
    let field_h = ui.field_h;
    let reveal_button = has_reveal.then(|| {
        let act = ModalAction::TogglePasswordReveal;
        ModalButtonVisual {
            rect: RectF::new(x + field_w + 6.0, y, rev_w, field_h),
            label: rev_lbl.to_string(),
            target: act.clone(),
            enabled: true,
            active: field_state.reveal_password,
            hovered: is_modal_hovered(hovered_target, &act),
            danger: false,
            ui_icon: None,
            checkbox: None,
        }
    });
    let err_opt = field_state.error.clone();
    fields_out.push(ModalTextFieldVisual {
        rect: RectF::new(x, y, field_w, field_h),
        field: field_state,
        focused: fields.focused == Some(id),
        target: ModalAction::FocusSettingsField(id),
        reveal_button,
    });
    y += field_h + 4.0;
    if let Some(err) = err_opt {
        labels.push(ModalLabelVisual {
            x,
            y,
            max_w: w,
            text: err,
            bold: false,
            muted: false,
            danger: true,
            scale: 0.8,
        });
        y += (ui.cell_h * 0.8 + 4.0).round().max(16.0);
    }
    y
}

fn offset_scroll_elements(
    ox: f32,
    oy: f32,
    cards: &mut [ModalSectionCard],
    labels: &mut [ModalLabelVisual],
    buttons: &mut [ModalButtonVisual],
    fields: &mut [ModalTextFieldVisual],
    progress_bars: &mut [ModalProgressBarVisual],
) {
    for c in cards {
        c.rect.x += ox;
        c.rect.y += oy;
    }
    for l in labels {
        l.x += ox;
        l.y += oy;
    }
    for b in buttons {
        b.rect.x += ox;
        b.rect.y += oy;
    }
    for f in fields {
        f.rect.x += ox;
        f.rect.y += oy;
        if let Some(rev) = &mut f.reveal_button {
            rev.rect.x += ox;
            rev.rect.y += oy;
        }
    }
    for p in progress_bars {
        p.rect.x += ox;
        p.rect.y += oy;
    }
}
