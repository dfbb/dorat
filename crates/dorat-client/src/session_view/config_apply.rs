use std::sync::Arc;
use std::time::{Duration, Instant};

use dorat_core::config::{
    Config, ConfigPatch, ConfigWriteError, DEFAULT_MINIMUM_CONTRAST, DEFAULT_UI_FONT_SIZE,
    MAX_FONT_SIZE, MAX_MINIMUM_CONTRAST, MAX_OPACITY, MAX_UI_FONT_SIZE, MIN_FONT_SIZE,
    MIN_MINIMUM_CONTRAST, MIN_OPACITY, MIN_UI_FONT_SIZE, NotificationPolicy, SshHostConfig,
    SshHostValidationError, effective_scrollback_max_bytes, validate_and_normalize_ssh_host,
};
use dorat_core::i18n::{StrKey, t, tf};
use dorat_core::protocol::{
    ClientControl, RemoteHostConfig, RemoteHostConfigPatch, ValidatedHostConfigPatch, WireFrame,
};
use dorat_core::security::generate_remote_password;
use dorat_core::theme::{
    GhosttyTheme, derive_chrome_palette, list_available_themes, resolve_theme_spec,
};

use super::replica::sync_replica_cursor_and_overscan;
use super::{ReloadToast, ViewEffects, WindowSessionView};
use crate::chrome::{TopBarMetrics, UiMetrics};
use crate::modals::{ActiveModal, SettingsCategory, SettingsFields};
use crate::render_scene::UiFontMetrics;
use crate::runtime::ClientAction;
use crate::view_input::{ConfigCommit, ConfigCommitPostAction, FixedUrlResult, RuntimeOp};

impl WindowSessionView {
    /// Applies the result of an explicit local `ReloadConfig` action and displays the 2-second toast.
    pub fn apply_reload_config_result(
        &mut self,
        result: Result<Config, String>,
        now: Instant,
    ) -> ViewEffects {
        let resolved = result.and_then(|cfg| {
            let theme = dorat_core::theme::try_resolve_theme_spec(
                &cfg.theme,
                self.dark_appearance,
                &self.extra_theme_dirs,
            )?;
            let available = list_available_themes(&self.extra_theme_dirs);
            Ok((cfg, theme, available))
        });
        self.apply_reload_config_resolved(resolved, now)
    }

    /// Applies pre-resolved config/theme reload data (computed off the `view` mutex) and shows the 2-second toast.
    pub(crate) fn apply_reload_config_resolved(
        &mut self,
        result: Result<(Config, GhosttyTheme, Vec<String>), String>,
        now: Instant,
    ) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        match result {
            Ok((new_cfg, new_theme, new_available)) => {
                let old_lang = self.local_config.language;
                let old_kb = self.local_config.keybindings.clone();
                let did_change =
                    self.reload_local_config_with_resolved(new_cfg.clone(), new_theme, new_available);
                if did_change {
                    eff.actions.push(ClientAction::ConfigChanged(new_cfg.clone()));
                    if new_cfg.language != old_lang || new_cfg.keybindings != old_kb {
                        eff.actions.push(ClientAction::RebuildNativeMenus);
                    }
                }
                let updated_lang = self.resolved_language();
                self.reload_toast = Some(ReloadToast {
                    message: t(updated_lang, StrKey::ToastConfigReloaded).to_string(),
                    is_error: false,
                    deadline: now + Duration::from_secs(2),
                });
            }
            Err(detail) => {
                self.reload_toast = Some(ReloadToast {
                    message: tf(
                        lang,
                        StrKey::ToastConfigReloadFailed,
                        &[("detail", detail.as_str())],
                    ),
                    is_error: true,
                    deadline: now + Duration::from_secs(2),
                });
            }
        }
        self.mark_dirty();
        eff.actions.push(ClientAction::Redraw);
        eff
    }


    /// Updates local dark/light appearance, re-applies local theme defaults to all live replicas,
    /// and notifies local server via `SetAppearance` (remote appearance stays strictly local per 4A).
    pub fn set_appearance(&mut self, dark: bool) -> Vec<WireFrame> {
        self.dark_appearance = dark;
        self.reapply_local_theme();

        let mut outbound = Vec::new();
        if !self.is_remote
            && let Ok(frame) = WireFrame::client_control(&ClientControl::SetAppearance { dark })
        {
            outbound.push(frame);
        }
        outbound
    }

    pub(super) fn sync_ui_font_metrics_from_config(&mut self, old_ui_font_size: f32) {
        self.metrics =
            TopBarMetrics::for_ui_font_size(self.local_config.ui_font_size, self.is_macos);
        let size_changed = (self.local_config.ui_font_size - old_ui_font_size).abs() > 0.005;
        if size_changed
            || self.ui_metrics_measured_for_size != Some(self.local_config.ui_font_size)
        {
            let ui = UiMetrics::from_font_size(self.local_config.ui_font_size);
            if size_changed && old_ui_font_size > 0.0 {
                let ratio = self.local_config.ui_font_size / old_ui_font_size;
                self.ui_font_metrics = Arc::new(self.ui_font_metrics.scaled(ratio));
                self.ui_cell_w = self.ui_font_metrics.cell_w;
                self.ui_cell_h = self.ui_font_metrics.cell_h;
            } else {
                self.ui_cell_w = ui.char_w;
                self.ui_cell_h = ui.cell_h;
                self.ui_font_metrics = Arc::new(UiFontMetrics::fallback(ui.char_w, ui.cell_h));
            }
            if size_changed {
                self.ui_metrics_measured_for_size = None;
            }
        }
    }

    /// Returns the effective configuration for Settings UI and runtime inspection:
    /// in local mode this is `local_config`; in remote mode A-class host-authoritative
    /// fields come from `remote_host_config` (and local `ssh_hosts` are never leaked).
    pub fn effective_config(&self) -> Config {
        let mut cfg = self.local_config.clone();
        if self.is_remote {
            if let Some(ref remote) = self.remote_host_config {
                remote.apply_to_config(&mut cfg);
            } else {
                cfg.ssh_hosts.clear();
            }
        }
        cfg
    }

    /// Returns the SSH quick-connect list for the active server (never exposing local SSH
    /// entries while connected to a remote server).
    pub fn effective_ssh_hosts(&self) -> &[SshHostConfig] {
        if self.is_remote {
            self.remote_host_config
                .as_ref()
                .map(|r| r.ssh_hosts.as_slice())
                .unwrap_or(&[])
        } else {
            &self.local_config.ssh_hosts
        }
    }

    /// Returns the history directory path label for the active server.
    pub fn effective_history_dir_display(&self) -> &str {
        if self.is_remote {
            self.remote_host_config
                .as_ref()
                .and_then(|r| r.history_dir_display.as_deref())
                .unwrap_or("")
        } else {
            &self.history_dir_display
        }
    }

    /// Applies an authoritative host config snapshot received from a remote server.
    pub fn apply_remote_host_config(&mut self, cfg: RemoteHostConfig) {
        let prev_agent = self
            .remote_host_config
            .as_ref()
            .map(|r| r.notifications.agent_policy);
        let prev_task = self
            .remote_host_config
            .as_ref()
            .map(|r| r.notifications.task_policy);
        let next_agent = cfg.notifications.agent_policy;
        let next_task = cfg.notifications.task_policy;

        self.remote_host_config = Some(cfg);
        let effective = self.effective_config();
        let new_eff_sb = effective_scrollback_max_bytes(&effective);
        self.scrollback_max_bytes = new_eff_sb;
        for replica in self.replicas.values_mut() {
            let _ = replica
                .vt
                .terminal_mut()
                .set_scrollback_max_bytes(new_eff_sb);
        }

        let mut withdrawn = Vec::new();
        if next_agent == NotificationPolicy::Off && prev_agent != Some(NotificationPolicy::Off) {
            self.withdraw_all_notification_slots_prefix("dorat-agent-", &mut withdrawn);
        }
        if next_task == NotificationPolicy::Off && prev_task != Some(NotificationPolicy::Off) {
            self.withdraw_all_notification_slots_prefix("dorat-task-", &mut withdrawn);
        }
        self.pending_actions.extend(withdrawn);

        let lang = self.resolved_language();
        let ssh_len = effective.ssh_hosts.len();
        if let Some(ActiveModal::Settings { fields, .. }) = self.overlays.open_modal_mut() {
            if fields.focused.is_none() {
                let prev_edit = fields.editing_ssh_index;
                let prev_title = fields.ssh_host_title.clone();
                let prev_cmd = fields.ssh_host_command.clone();
                **fields = SettingsFields::from_config_localized(&effective, lang);
                if prev_edit.is_some_and(|idx| idx < ssh_len) {
                    fields.editing_ssh_index = prev_edit;
                    fields.ssh_host_title = prev_title;
                    fields.ssh_host_command = prev_cmd;
                }
            } else if fields.editing_ssh_index.is_some_and(|idx| idx >= ssh_len) {
                fields.reset_ssh_form(lang);
            }
        }

        self.clamp_ssh_popover_state();
        self.mark_dirty();
    }

    /// Optimistically applies validated A-class remote patches in memory before the server
    /// echoes `ServerControl::HostConfigChanged`.
    pub fn apply_remote_host_config_patches(&mut self, patches: &[ValidatedHostConfigPatch]) {
        if patches.is_empty() {
            return;
        }
        let mut next = self.remote_host_config.clone().unwrap_or_else(|| {
            RemoteHostConfig {
                shell: None,
                scrollback_max_bytes: self.scrollback_max_bytes,
                high_output_threshold_bytes_per_sec: self
                    .local_config
                    .high_output_threshold_bytes_per_sec,
                history: dorat_core::config::HistoryConfig::default(),
                notifications: dorat_core::config::NotificationsConfig::default(),
                tasks: dorat_core::config::TaskDetectionConfig::default(),
                ssh_hosts: Vec::new(),
                history_dir_display: None,
            }
        });
        for patch in patches {
            next.apply_patch(patch);
        }
        self.apply_remote_host_config(next);
    }

    /// Updates local configuration, synchronizes effective replica scrollback bytes,
    /// and re-applies resolved local theme to all live replicas.
    pub fn update_local_config(&mut self, config: Config) {
        let old_ui_font_size = self.local_config.ui_font_size;
        let old_blink = self.local_config.cursor_blink;
        self.local_config = config;
        self.sync_ui_font_metrics_from_config(old_ui_font_size);
        if !self.is_remote {
            self.scrollback_max_bytes = effective_scrollback_max_bytes(&self.local_config);
        }
        if self.local_config.cursor_blink != old_blink {
            self.cursor_blink_epoch = Instant::now();
        }
        if !self.is_remote {
            let mut withdrawn = Vec::new();
            if self.local_config.notifications.agent_policy == NotificationPolicy::Off {
                self.withdraw_all_notification_slots_prefix("dorat-agent-", &mut withdrawn);
            }
            if self.local_config.notifications.task_policy == NotificationPolicy::Off {
                self.withdraw_all_notification_slots_prefix("dorat-task-", &mut withdrawn);
            }
            self.pending_actions.extend(withdrawn);
        }
        let cfg_snapshot = self.local_config.clone();
        let sb_bytes = self.scrollback_max_bytes;
        let local_echo_enabled = cfg_snapshot.remote.local_echo;
        for replica in self.replicas.values_mut() {
            let _ = replica
                .vt
                .terminal_mut()
                .set_scrollback_max_bytes(sb_bytes);
            sync_replica_cursor_and_overscan(replica, &cfg_snapshot);
            if !local_echo_enabled {
                replica.local_echo.reset_to_probing();
            }
        }
        self.clamp_ssh_popover_state();
        self.reapply_local_theme();
    }

    /// Hot-reloads local configuration and external themes, updating replica
    /// `scrollback_max_bytes` via `effective_scrollback_max_bytes`, and returning `true`
    /// iff configuration, resolved theme, or available themes actually changed.
    pub fn reload_local_config(&mut self, config: Config) -> bool {
        let new_theme = resolve_theme_spec(
            &config.theme,
            self.dark_appearance,
            &self.extra_theme_dirs,
        );
        let new_available = list_available_themes(&self.extra_theme_dirs);
        self.reload_local_config_with_resolved(config, new_theme, new_available)
    }

    pub(super) fn reload_local_config_with_resolved(
        &mut self,
        config: Config,
        new_theme: GhosttyTheme,
        new_available: Vec<String>,
    ) -> bool {
        let old_cfg = self.local_config.clone();
        let old_ui_font_size = old_cfg.ui_font_size;
        let old_theme = self.resolved_theme.clone();
        let old_available = self.available_themes.clone();
        let old_lang = old_cfg.resolved_language();
        self.local_config = config;
        let new_eff_sb = effective_scrollback_max_bytes(&self.local_config);
        let changed = self.local_config != old_cfg
            || new_theme != old_theme
            || new_available != old_available;
        if changed {
            self.sync_ui_font_metrics_from_config(old_ui_font_size);
            if !self.is_remote {
                self.scrollback_max_bytes = new_eff_sb;
            }
            if self.local_config.cursor_blink != old_cfg.cursor_blink {
                self.cursor_blink_epoch = Instant::now();
            }
            if !self.is_remote {
                let mut withdrawn = Vec::new();
                if self.local_config.notifications.agent_policy == NotificationPolicy::Off {
                    self.withdraw_all_notification_slots_prefix("dorat-agent-", &mut withdrawn);
                }
                if self.local_config.notifications.task_policy == NotificationPolicy::Off {
                    self.withdraw_all_notification_slots_prefix("dorat-task-", &mut withdrawn);
                }
                self.pending_actions.extend(withdrawn);
            }
            self.resolved_theme = new_theme;
            self.chrome_palette = derive_chrome_palette(&self.resolved_theme);
            self.available_themes = new_available;
            let vt_colors = self.vt_theme_colors();
            let cfg_snapshot = self.local_config.clone();
            let sb_bytes = self.scrollback_max_bytes;
            let local_echo_enabled = cfg_snapshot.remote.local_echo;
            for replica in self.replicas.values_mut() {
                {
                    let term = replica.vt.terminal_mut();
                    let _ = term.set_scrollback_max_bytes(sb_bytes);
                    let _ = term.apply_default_theme(&vt_colors);
                }
                sync_replica_cursor_and_overscan(replica, &cfg_snapshot);
                if !local_echo_enabled {
                    replica.local_echo.reset_to_probing();
                }
            }
            let new_lang = self.local_config.resolved_language();
            let effective_cfg = self.effective_config();
            let ssh_len = effective_cfg.ssh_hosts.len();
            if let Some(ActiveModal::Settings { fields, .. }) = self.overlays.open_modal_mut() {
                if fields.focused.is_none() {
                    let prev_edit = fields.editing_ssh_index;
                    let prev_title = fields.ssh_host_title.clone();
                    let prev_cmd = fields.ssh_host_command.clone();
                    **fields = SettingsFields::from_config_localized(&effective_cfg, new_lang);
                    if prev_edit.is_some_and(|idx| idx < ssh_len) {
                        fields.editing_ssh_index = prev_edit;
                        fields.ssh_host_title = prev_title;
                        fields.ssh_host_command = prev_cmd;
                    }
                } else {
                    if new_lang != old_lang {
                        fields.refresh_placeholders(new_lang);
                    }
                    if fields.editing_ssh_index.is_some_and(|idx| idx >= ssh_len) {
                        fields.reset_ssh_form(new_lang);
                    }
                }
            }
            self.clamp_ssh_popover_state();
            self.mark_config_dirty();
        }
        changed
    }

    /// Temporarily previews a theme specification (used by `ThemeBrowser`) without mutating
    /// `local_config` or writing to disk.
    pub fn preview_theme_spec(&mut self, spec: &str) {
        self.resolved_theme =
            resolve_theme_spec(spec, self.dark_appearance, &self.extra_theme_dirs);
        self.chrome_palette = derive_chrome_palette(&self.resolved_theme);
        let vt_colors = self.vt_theme_colors();
        for replica in self.replicas.values_mut() {
            let _ = replica.vt.terminal_mut().apply_default_theme(&vt_colors);
            replica.render_dirty = true;
        }
        self.mark_dirty();
    }

    /// Restores `resolved_theme` & live replicas back to `self.local_config.theme`.
    pub fn restore_local_theme(&mut self) {
        self.reapply_local_theme();
    }


    pub(super) fn reapply_local_theme(&mut self) {
        self.resolved_theme = resolve_theme_spec(
            &self.local_config.theme,
            self.dark_appearance,
            &self.extra_theme_dirs,
        );
        self.chrome_palette = derive_chrome_palette(&self.resolved_theme);
        self.available_themes = list_available_themes(&self.extra_theme_dirs);
        let vt_colors = self.vt_theme_colors();
        for replica in self.replicas.values_mut() {
            let _ = replica.vt.terminal_mut().apply_default_theme(&vt_colors);
            replica.render_dirty = true;
        }
        self.mark_config_dirty();
    }


    /// Reconciles an off-lock [`RuntimeOp::CommitConfig`] write result.
    /// Never emits `ClientAction::ConfigChanged` or mutates config on failure.
    pub fn complete_config_commit(
        &mut self,
        commit: ConfigCommit,
        result: Result<(), ConfigWriteError>,
    ) -> ViewEffects {
        let mut eff = ViewEffects::default();
        if let Err(err) = result {
            let lang = self.resolved_language();
            let err_str = err.to_string();
            let msg = tf(
                lang,
                StrKey::RuntimeConfigSaveFailed,
                &[("detail", err_str.as_str())],
            );
            set_settings_notice(self, msg);
            return eff;
        }

        if !commit.local_patches.is_empty() {
            self.status_message = None;
            let mut cfg = self.local_config.clone();
            let updated_scrollback = commit
                .local_patches
                .iter()
                .any(|p| matches!(p, ConfigPatch::ScrollbackMaxBytes(_)));
            for patch in &commit.local_patches {
                apply_config_patch_in_memory(&mut cfg, patch.clone(), self.is_macos);
            }
            self.update_local_config(cfg.clone());
            if updated_scrollback
                && let Some(ActiveModal::Settings { fields, .. }) = self.overlays.open_modal_mut()
            {
                fields.scrollback_mb_initial = fields.scrollback_mb.text.clone();
            }
            eff.actions.push(ClientAction::ConfigChanged(cfg));
        }

        if !commit.remote_patches.is_empty() {
            self.apply_validated_remote_patches(&commit.remote_patches, &mut eff);
        }

        self.apply_commit_post_action(commit.post_action, &mut eff);
        self.mark_dirty();
        eff
    }

    /// Reconciles an off-lock [`RuntimeOp::CopyFixedUrl`] result.
    pub fn apply_fixed_url_result(&mut self, res: FixedUrlResult) -> ViewEffects {
        let mut eff = ViewEffects::default();
        let lang = self.resolved_language();
        match res {
            FixedUrlResult::Ok(url) => {
                eff.actions.push(ClientAction::CopyClipboard(url));
                set_settings_notice(self, t(lang, StrKey::RuntimeCopiedFixedUrl));
            }
            FixedUrlResult::Err(detail) => {
                set_settings_notice(
                    self,
                    tf(
                        lang,
                        StrKey::RuntimeFixedUrlError,
                        &[("detail", detail.as_str())],
                    ),
                );
            }
        }
        eff
    }

    /// Reconciles an off-lock [`RuntimeOp::LoadRememberedRemoteUrl`] result if the
    /// `RemoteLogin` modal is still open with an empty URL field.
    pub fn apply_remembered_remote_url(&mut self, url: Option<String>) -> ViewEffects {
        let eff = ViewEffects::default();
        if let Some(saved) = url
            && !saved.is_empty()
            && let Some(ActiveModal::RemoteLogin { url_field, .. }) = self.overlays.open_modal_mut()
            && url_field.text.is_empty()
        {
            url_field.set_text(&saved);
            self.mark_dirty();
        }
        eff
    }

    pub(super) fn apply_commit_post_action(
        &mut self,
        post_action: ConfigCommitPostAction,
        eff: &mut ViewEffects,
    ) {
        let lang = self.resolved_language();
        match post_action {
            ConfigCommitPostAction::None => {}
            ConfigCommitPostAction::LanguageChanged => {
                if let Some(ActiveModal::Settings { fields, .. }) = self.overlays.open_modal_mut() {
                    fields.refresh_placeholders(lang);
                }
                eff.actions.push(ClientAction::RebuildNativeMenus);
            }
            ConfigCommitPostAction::SetPasswordFieldAndNotice { password, notice } => {
                if let Some(ActiveModal::Settings { fields, .. }) = self.overlays.open_modal_mut() {
                    fields.remote_password.set_text(&password);
                }
                set_settings_notice(self, t(lang, notice));
            }
            ConfigCommitPostAction::Notice(msg) => {
                set_settings_notice(self, msg);
            }
            ConfigCommitPostAction::ResetSshForm { notice } => {
                if let Some(ActiveModal::Settings { fields, .. }) = self.overlays.open_modal_mut() {
                    fields.reset_ssh_form(lang);
                }
                if let Some(msg) = notice {
                    set_settings_notice(self, msg);
                }
            }
            ConfigCommitPostAction::AdjustSshEditIndexAfterDelete {
                deleted_idx,
                notice,
            } => {
                if let Some(ActiveModal::Settings { fields, .. }) = self.overlays.open_modal_mut()
                    && let Some(edit_idx) = fields.editing_ssh_index
                {
                    if edit_idx == deleted_idx {
                        fields.reset_ssh_form(lang);
                    } else if edit_idx > deleted_idx {
                        fields.editing_ssh_index = Some(edit_idx - 1);
                    }
                }
                set_settings_notice(self, t(lang, notice));
            }
        }
    }

    pub(super) fn apply_validated_remote_patches(
        &mut self,
        validated_remote: &[ValidatedHostConfigPatch],
        eff: &mut ViewEffects,
    ) {
        let wire_patches: Vec<RemoteHostConfigPatch> = validated_remote
            .iter()
            .cloned()
            .map(ValidatedHostConfigPatch::into_wire_patch)
            .collect();
        let updated_scrollback = wire_patches
            .iter()
            .any(|p| matches!(p, RemoteHostConfigPatch::ScrollbackMaxBytes(_)));
        self.apply_remote_host_config_patches(validated_remote);
        if updated_scrollback
            && let Some(ActiveModal::Settings { fields, .. }) = self.overlays.open_modal_mut()
        {
            fields.scrollback_mb_initial = fields.scrollback_mb.text.clone();
        }
        if let Ok(frame) = WireFrame::client_control(&ClientControl::UpdateHostConfig {
            patches: wire_patches,
        }) {
            eff.outbound.push(frame);
        }
    }

    pub(crate) fn prepare_config_commit(
        &mut self,
        patches: &[ConfigPatch],
        post_action: ConfigCommitPostAction,
        eff: &mut ViewEffects,
    ) -> bool {
        if !self.is_remote {
            let mut normalized = Vec::with_capacity(patches.len());
            for patch in patches {
                if let Some(rp) = RemoteHostConfigPatch::from_config_patch(patch) {
                    match rp.validate() {
                        Ok(valid) => normalized.push(valid.into_config_patch()),
                        Err(err) => {
                            let lang = self.resolved_language();
                            let err_str = err.to_string();
                            let msg = tf(
                                lang,
                                StrKey::RuntimeConfigSaveFailed,
                                &[("detail", err_str.as_str())],
                            );
                            set_settings_notice(self, msg);
                            return false;
                        }
                    }
                } else {
                    normalized.push(patch.clone());
                }
            }
            eff.runtime_ops.push(RuntimeOp::CommitConfig(Box::new(ConfigCommit {
                base_config: self.local_config.clone(),
                local_patches: normalized,
                remote_patches: Vec::new(),
                post_action,
            })));
            return true;
        }

        let mut local_patches = Vec::new();
        let mut remote_patches = Vec::new();
        for patch in patches {
            if let Some(rp) = RemoteHostConfigPatch::from_config_patch(patch) {
                remote_patches.push(rp);
            } else {
                local_patches.push(patch.clone());
            }
        }

        let validated_remote = match RemoteHostConfigPatch::validate_batch(remote_patches) {
            Ok(v) => v,
            Err(err) => {
                set_settings_notice(self, format!("invalid_config: {err}"));
                return false;
            }
        };

        if !local_patches.is_empty() {
            eff.runtime_ops.push(RuntimeOp::CommitConfig(Box::new(ConfigCommit {
                base_config: self.local_config.clone(),
                local_patches,
                remote_patches: validated_remote,
                post_action,
            })));
            return true;
        }

        if !validated_remote.is_empty() {
            self.apply_validated_remote_patches(&validated_remote, eff);
        }
        self.apply_commit_post_action(post_action, eff);
        self.mark_dirty();
        true
    }


    pub(crate) fn save_ssh_host_from_modal(&mut self, eff: &mut ViewEffects) {
        let lang = self.resolved_language();
        let (title_raw, cmd_raw, edit_idx) =
            if let ActiveModal::Settings { fields, .. } = self.overlays.modal() {
                (
                    fields.ssh_host_title.text.clone(),
                    fields.ssh_host_command.text.clone(),
                    fields.editing_ssh_index,
                )
            } else {
                return;
            };
        match validate_and_normalize_ssh_host(&title_raw, &cmd_raw) {
            Ok(host) => {
                let mut next_hosts = self.effective_ssh_hosts().to_vec();
                if let Some(idx) = edit_idx
                    && idx < next_hosts.len()
                {
                    next_hosts[idx] = host;
                } else {
                    next_hosts.push(host);
                }
                self.prepare_config_commit(
                    &[ConfigPatch::SshHosts(next_hosts)],
                    ConfigCommitPostAction::ResetSshForm {
                        notice: Some(t(lang, StrKey::SettingsSshSavedNotice).to_string()),
                    },
                    eff,
                );
            }
            Err(err) => {
                let msg = ssh_validation_error_msg(lang, err);
                if let Some(ActiveModal::Settings {
                    fields,
                    save_feedback,
                    ..
                }) = self.overlays.open_modal_mut()
                {
                    if title_raw.trim().is_empty() {
                        fields.ssh_host_title.set_error(Some(msg.to_string()));
                    } else {
                        fields.ssh_host_title.set_error(None);
                    }
                    if cmd_raw.trim().is_empty() {
                        fields.ssh_host_command.set_error(Some(msg.to_string()));
                    } else {
                        fields.ssh_host_command.set_error(None);
                    }
                    *save_feedback = Some(msg.to_string());
                }
                self.mark_dirty();
            }
        }
    }

    pub(super) fn commit_settings_fields(&mut self, eff: &mut ViewEffects) {
        let is_remote = self.is_remote;
        let lang = self.resolved_language();
        let current_cfg = self.effective_config();

        let mut ssh_patch: Option<ConfigPatch> = None;
        let mut reset_ssh_after = false;
        if let Some(ActiveModal::Settings {
            category: SettingsCategory::Ssh,
            fields,
            save_feedback,
            ..
        }) = self.overlays.open_modal_mut()
        {
            let title_non_empty = !fields.ssh_host_title.text.trim().is_empty();
            let cmd_non_empty = !fields.ssh_host_command.text.trim().is_empty();
            if title_non_empty || cmd_non_empty {
                match validate_and_normalize_ssh_host(
                    &fields.ssh_host_title.text,
                    &fields.ssh_host_command.text,
                ) {
                    Ok(host) => {
                        let mut next_hosts = current_cfg.ssh_hosts.clone();
                        if let Some(idx) = fields.editing_ssh_index
                            && idx < next_hosts.len()
                        {
                            next_hosts[idx] = host;
                        } else {
                            next_hosts.push(host);
                        }
                        fields.ssh_host_title.set_error(None);
                        fields.ssh_host_command.set_error(None);
                        ssh_patch = Some(ConfigPatch::SshHosts(next_hosts));
                        reset_ssh_after = true;
                    }
                    Err(err) => {
                        let msg = ssh_validation_error_msg(lang, err);
                        if !title_non_empty {
                            fields.ssh_host_title.set_error(Some(msg.to_string()));
                        } else {
                            fields.ssh_host_title.set_error(None);
                        }
                        if !cmd_non_empty {
                            fields.ssh_host_command.set_error(Some(msg.to_string()));
                        } else {
                            fields.ssh_host_command.set_error(None);
                        }
                        *save_feedback = Some(msg.to_string());
                        self.mark_dirty();
                        return;
                    }
                }
            } else {
                fields.ssh_host_title.set_error(None);
                fields.ssh_host_command.set_error(None);
            }
        }

        let validation = if let Some(ActiveModal::Settings {
            fields,
            save_feedback,
            ..
        }) = self.overlays.open_modal_mut()
        {
            let mut auto_pw_notice = false;
            if !is_remote && current_cfg.remote.enabled && fields.remote_password.text.is_empty() {
                match generate_remote_password() {
                    Ok(generated) => {
                        fields.remote_password.set_text(&generated);
                        auto_pw_notice = true;
                    }
                    Err(err) => {
                        let detail = err.to_string();
                        *save_feedback = Some(tf(
                            lang,
                            StrKey::RuntimeFailedGeneratePassword,
                            &[("detail", detail.as_str())],
                        ));
                        self.mark_dirty();
                        return;
                    }
                }
            }
            match fields.validate_and_collect_patches(&current_cfg, is_remote) {
                Ok(mut patches) => {
                    if let Some(sp) = ssh_patch {
                        patches.push(sp);
                    }
                    let notice = if auto_pw_notice {
                        t(lang, StrKey::RuntimeSavedGeneratedPw).to_string()
                    } else if reset_ssh_after {
                        t(lang, StrKey::SettingsSshSavedNotice).to_string()
                    } else {
                        t(lang, StrKey::CommonSaved).to_string()
                    };
                    Ok((patches, notice))
                }
                Err(err) => {
                    *save_feedback = Some(tf(
                        lang,
                        StrKey::CommonErrorWithDetail,
                        &[("detail", err.as_str())],
                    ));
                    Err(())
                }
            }
        } else {
            return;
        };

        match validation {
            Ok((patches, notice)) => {
                let post_action = if reset_ssh_after {
                    ConfigCommitPostAction::ResetSshForm {
                        notice: Some(notice),
                    }
                } else {
                    ConfigCommitPostAction::Notice(notice)
                };
                self.prepare_config_commit(&patches, post_action, eff);
            }
            Err(()) => {
                self.mark_dirty();
            }
        }
    }
}

pub(super) fn ssh_validation_error_msg(lang: dorat_core::i18n::Language, err: SshHostValidationError) -> &'static str {
    match err {
        SshHostValidationError::Empty => t(lang, StrKey::SettingsSshValidationEmpty),
        SshHostValidationError::InvalidChars => t(lang, StrKey::SettingsSshValidationInvalidChars),
        SshHostValidationError::TooLong => t(lang, StrKey::SettingsSshValidationTooLong),
    }
}


pub(crate) fn set_settings_notice(view: &mut WindowSessionView, msg: impl Into<String>) {
    let text = msg.into();
    view.status_message = Some(text.clone());
    if let Some(ActiveModal::Settings { save_feedback, .. }) = view.overlays.open_modal_mut() {
        *save_feedback = Some(text);
    }
    view.mark_dirty();
}

pub(crate) fn apply_config_patch_in_memory(cfg: &mut Config, patch: ConfigPatch, is_macos: bool) {
    match patch {
        ConfigPatch::Language(pref) => cfg.language = pref,
        ConfigPatch::Theme(t) => cfg.theme = t,
        ConfigPatch::FontFamily(f) => cfg.font_family = f,
        ConfigPatch::FontSize(sz) => cfg.font_size = sz.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE),
        ConfigPatch::UiFontFamily(f) => cfg.ui_font_family = f,
        ConfigPatch::UiFontSize(sz) => {
            cfg.ui_font_size = if sz.is_finite() {
                sz.clamp(MIN_UI_FONT_SIZE, MAX_UI_FONT_SIZE)
            } else {
                DEFAULT_UI_FONT_SIZE
            };
        }
        ConfigPatch::Opacity(op) => cfg.opacity = op.clamp(MIN_OPACITY, MAX_OPACITY),
        ConfigPatch::MinimumContrast(v) => {
            cfg.minimum_contrast = if v.is_finite() {
                v.clamp(MIN_MINIMUM_CONTRAST, MAX_MINIMUM_CONTRAST)
            } else {
                DEFAULT_MINIMUM_CONTRAST
            };
        }
        ConfigPatch::ScrollbackMaxBytes(b) => {
            cfg.scrollback_max_bytes = b;
        }
        ConfigPatch::Shell(s) => cfg.shell = s,
        ConfigPatch::ConfirmCloseTab(m) => cfg.confirm_close_tab = m,
        ConfigPatch::PowerSavingMode(m) => cfg.power_saving_mode = m,
        ConfigPatch::CursorStyle(s) => cfg.cursor_style = s,
        ConfigPatch::CursorBlink(b) => cfg.cursor_blink = b,
        ConfigPatch::SmoothScroll(en) => cfg.smooth_scroll = en,
        ConfigPatch::HistoryEnabled(en) => cfg.history.enabled = en,
        ConfigPatch::HistoryEncryptScrollback(en) => cfg.history.encrypt_scrollback = en,
        ConfigPatch::HistoryScreenMaxLines(l) => {
            cfg.history.screen_max_lines = l;
        }
        ConfigPatch::HistoryShellMaxEntries(e) => {
            cfg.history.shell_max_entries = e;
        }
        ConfigPatch::AgentNotificationPolicy(p) => cfg.notifications.agent_policy = p,
        ConfigPatch::TaskNotificationPolicy(p) => cfg.notifications.task_policy = p,
        ConfigPatch::IncludePromptSummary(en) => cfg.notifications.include_prompt_summary = en,
        ConfigPatch::TaskDetectionEnabled(en) => cfg.tasks.enabled = en,
        ConfigPatch::TaskFamilyEnabled(fam, en) => cfg.tasks.set_family_enabled(fam, en),
        ConfigPatch::SearchUrlTemplate(t) => cfg.content.search_url_template = t,
        ConfigPatch::UrlClickMode(m) => cfg.content.url_click_mode = m,
        ConfigPatch::RemoteEnabled(en) => cfg.remote.enabled = en,
        ConfigPatch::RemotePassword(pw) => cfg.remote.password = pw,
        ConfigPatch::RemotePort(port) => cfg.remote.port = port.max(1),
        ConfigPatch::RemoteLocalEcho(en) => cfg.remote.local_echo = en,
        ConfigPatch::Keybinding(action, binding) => cfg.keybindings.set(action, binding),
        ConfigPatch::ResetAllKeybindings => cfg.keybindings.reset_all(is_macos),
        ConfigPatch::SshHosts(hosts) => cfg.ssh_hosts = hosts,
    }
}
