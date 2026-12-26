//! Vertical per-category settings panes.
//!
//! Each category owns its layout builder and `ModalAction` handler in one module.
//! All saves flow through `WindowSessionView::prepare_config_commit` -> `RuntimeOp::CommitConfig`,
//! preserving write-then-apply and remote A-class/B-class routing with zero `ViewStore` trait.

mod appearance;
mod content;
mod history;
mod keybindings;
mod remote;
mod ssh;
mod terminal;

use std::time::Instant;

use dorat_core::i18n::Language;
use dorat_core::keybindings::{KeyActionId, KeyBinding};

use crate::chrome::UiMetrics;
use crate::modals::{
    ModalAction, ModalButtonVisual, ModalLabelVisual, ModalLayoutInput, ModalProgressBarVisual,
    ModalSectionCard, ModalTextFieldVisual, SettingsCategory, SettingsFields,
};
use crate::render_scene::UiFontMetrics;
use crate::session_view::{ViewEffects, WindowSessionView};

pub(crate) struct PaneBuildContext<'a> {
    pub(crate) input: &'a ModalLayoutInput<'a>,
    pub(crate) lang: Language,
    pub(crate) ui: UiMetrics,
    pub(crate) ui_char_w: &'a UiFontMetrics,
    pub(crate) content_w: f32,
    pub(crate) pad: f32,
    pub(crate) inner_w: f32,
    pub(crate) row_h: f32,
    pub(crate) field_h: f32,
    pub(crate) card_header_h: f32,
    pub(crate) label_h: f32,
    pub(crate) sub_label_h: f32,
    pub(crate) small_line_h: f32,
    pub(crate) gap: f32,
    pub(crate) recording_action: Option<KeyActionId>,
    pub(crate) pending_conflict: Option<&'a (KeyActionId, KeyActionId, KeyBinding)>,
    pub(crate) fields: &'a SettingsFields,
    pub(crate) confirm_clear_history: bool,
    pub(crate) confirm_stop_server: bool,
}

pub(crate) struct PaneBuildOutput {
    pub(crate) content_h: f32,
    pub(crate) cards: Vec<ModalSectionCard>,
    pub(crate) labels: Vec<ModalLabelVisual>,
    pub(crate) buttons: Vec<ModalButtonVisual>,
    pub(crate) fields: Vec<ModalTextFieldVisual>,
    pub(crate) progress_bars: Vec<ModalProgressBarVisual>,
}

trait SettingsCategoryPane {
    fn build(&self, ctx: &PaneBuildContext<'_>) -> PaneBuildOutput;
    fn handle_action(
        &self,
        view: &mut WindowSessionView,
        action: &ModalAction,
        now: Instant,
        eff: &mut ViewEffects,
    ) -> bool;
}

const PANES: [&dyn SettingsCategoryPane; 7] = [
    &appearance::AppearancePane,
    &terminal::TerminalPane,
    &history::HistoryPane,
    &keybindings::KeybindingsPane,
    &remote::RemotePane,
    &ssh::SshPane,
    &content::ContentPane,
];

fn pane_for(category: SettingsCategory) -> &'static dyn SettingsCategoryPane {
    match category {
        SettingsCategory::Appearance => &appearance::AppearancePane,
        SettingsCategory::Terminal => &terminal::TerminalPane,
        SettingsCategory::History => &history::HistoryPane,
        SettingsCategory::Keybindings => &keybindings::KeybindingsPane,
        SettingsCategory::Remote => &remote::RemotePane,
        SettingsCategory::Ssh => &ssh::SshPane,
        SettingsCategory::Content => &content::ContentPane,
    }
}

pub(crate) fn build_category_pane(
    category: SettingsCategory,
    ctx: &PaneBuildContext<'_>,
) -> PaneBuildOutput {
    pane_for(category).build(ctx)
}

pub(crate) fn dispatch_settings_action(
    view: &mut WindowSessionView,
    action: &ModalAction,
    now: Instant,
    eff: &mut ViewEffects,
) -> bool {
    for pane in PANES {
        if pane.handle_action(view, action, now, eff) {
            return true;
        }
    }
    false
}
