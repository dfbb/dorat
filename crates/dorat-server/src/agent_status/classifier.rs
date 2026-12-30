use dorat_core::workspace::TabAgentStatus;

use super::AgentApp;
use super::dorat_rules;
use super::manifest::{self, ManifestState, PreprocessedScreen, Region, contains_ascii_ci_bytes};

/// Stateless classification outcome for one preprocessed terminal screen sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenClassification {
    /// Matched a `skip_state_update = true` rule (e.g. transient modal/overlay).
    Skip,
    /// Active agent work signal (`ManifestState::Working`).
    Working,
    /// Agent waiting for user input/approval (`ManifestState::Blocked`).
    Blocked,
    /// Active bottom-anchored fatal error (`dorat_rules::detect_active_bottom_error_preprocessed`).
    BottomError,
    /// Explicit visible idle cue (manifest `visible_idle` or `dorat_rules::supplement_visible_idle_preprocessed`).
    VisibleIdle,
    /// `ManifestState::Idle | Unknown` with neither bottom error nor visible-idle cue.
    NoMatch,
}

fn title_starts_with_claude_glyph(title: &str) -> bool {
    title.starts_with("✳ ") || title.starts_with("✻ ")
}

fn title_starts_with_spinner_space(title: &str) -> bool {
    let mut chars = title.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let is_spinner = matches!(first, '\u{2800}'..='\u{28FF}' | '\u{25D0}'..='\u{25D3}');
    is_spinner && chars.next() == Some(' ')
}

fn title_has_codex_spinner(title: &str) -> bool {
    const CODEX_SPINNERS: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    for (idx, ch) in title.char_indices() {
        if CODEX_SPINNERS.contains(&ch) {
            let prev_ok = idx == 0 || title[..idx].ends_with(' ');
            let after = &title[idx + ch.len_utf8()..];
            let next_ok = after.is_empty() || after.starts_with(' ');
            if prev_ok && next_ok {
                return true;
            }
        }
    }
    false
}

fn title_has_any_braille_spinner(title: &str) -> bool {
    title.chars().any(|c| matches!(c, '\u{2800}'..='\u{28FF}'))
}

/// Disambiguates Oh My Pi (`π!`, `π>`, `π:`, `π⠋`, with optional whitespace after `π`)
/// from Pi Agent (`π - ...`).
fn title_is_omp(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('π') else {
        return false;
    };
    let rest = rest.trim_start();
    let Some(first) = rest.chars().next() else {
        return false;
    };
    matches!(first, '!' | '>' | ':' | '\u{2800}'..='\u{28FF}')
}

/// Returns `true` when `title` carries an unmistakable agent-owned signature
/// (`✳ ` / `✻ ` / Braille or half-circle spinner / `Action Required` / Oh My Pi `π!`/`π>`/`π:`/`π⠋`).
pub(super) fn title_has_agent_signature(title: &str) -> bool {
    title_starts_with_claude_glyph(title)
        || title_starts_with_spinner_space(title)
        || title_has_codex_spinner(title)
        || contains_ascii_ci_bytes(title, "action required")
        || title_is_omp(title.trim())
}

/// Priority-2 window-title identification (for SSH / remote containers / Windows `node.exe`).
/// Must NEVER be called when local foreground process is confirmed to be `is_shell == true`.
/// Oh My Pi is checked before Pi Agent.
pub fn detect_agent_from_title(title: &str) -> Option<AgentApp> {
    if title.is_empty() {
        return None;
    }
    if title_starts_with_claude_glyph(title) {
        return Some(AgentApp::ClaudeCode);
    }
    if contains_ascii_ci_bytes(title, "codex")
        || (title_has_any_braille_spinner(title)
            && contains_ascii_ci_bytes(title, "action required"))
    {
        return Some(AgentApp::Codex);
    }
    let trimmed = title.trim();
    if trimmed.eq_ignore_ascii_case("agy") || contains_ascii_ci_bytes(trimmed, "antigravity") {
        return Some(AgentApp::Antigravity);
    }
    if contains_ascii_ci_bytes(trimmed, "opencode") {
        return Some(AgentApp::OpenCode);
    }
    // Check Oh My Pi (`π!`, `π>`, `π:`, `π⠋`, `oh-my-pi`) BEFORE Pi Agent (`π - ...`).
    if title_is_omp(trimmed)
        || trimmed.eq_ignore_ascii_case("omp")
        || contains_ascii_ci_bytes(trimmed, "oh-my-pi")
    {
        return Some(AgentApp::Omp);
    }
    if trimmed.eq_ignore_ascii_case("pi")
        || trimmed.starts_with("π ")
        || trimmed.starts_with("π -")
        || trimmed.starts_with("pi - ")
        || trimmed.starts_with("pi: ")
        || contains_ascii_ci_bytes(trimmed, "pi-coding-agent")
        || contains_ascii_ci_bytes(trimmed, "piagent")
    {
        return Some(AgentApp::PiAgent);
    }
    if trimmed.eq_ignore_ascii_case("dsh")
        || contains_ascii_ci_bytes(trimmed, "dsh-tui")
        || contains_ascii_ci_bytes(trimmed, "deepseek-harness")
        || title.contains('🐋')
    {
        return Some(AgentApp::Dsh);
    }
    if trimmed.eq_ignore_ascii_case("cursor")
        || contains_ascii_ci_bytes(trimmed, "cursor-agent")
        || contains_ascii_ci_bytes(trimmed, "cursor agent")
        || contains_ascii_ci_bytes(trimmed, "cursor cli")
    {
        return Some(AgentApp::Cursor);
    }
    if contains_ascii_ci_bytes(trimmed, "copilot") || trimmed.eq_ignore_ascii_case("ghcs") {
        return Some(AgentApp::Copilot);
    }
    None
}

/// Returns whether `title` still identifies an active title-detected `app`.
pub fn title_keeps_agent(app: AgentApp, title: &str) -> bool {
    match app {
        AgentApp::ClaudeCode => {
            title_starts_with_claude_glyph(title) || title_starts_with_spinner_space(title)
        }
        AgentApp::Codex => {
            detect_agent_from_title(title) == Some(AgentApp::Codex)
                || title_has_codex_spinner(title)
                || contains_ascii_ci_bytes(title, "action required")
        }
        AgentApp::Antigravity
        | AgentApp::OpenCode
        | AgentApp::PiAgent
        | AgentApp::Dsh
        | AgentApp::Cursor
        | AgentApp::Copilot
        | AgentApp::Omp => detect_agent_from_title(title) == Some(app),
    }
}

/// Returns `true` when the active terminal screen still shows live TUI presence for `app`.
pub(super) fn screen_shows_live_agent_ui(app: AgentApp, preprocessed: &PreprocessedScreen) -> bool {
    dorat_rules::screen_shows_live_agent_ui_preprocessed(app, preprocessed)
}

/// Pure stateless screen classification encapsulating dual-path (`screen_only` vs `full`)
/// live-blocker arbitration, `skip_state_update`, bottom-error override, and visible-idle supplement.
/// Returns `None` iff `manifest::detect_preprocessed` returns `Err(_)`.
pub fn classify_screen(
    app: AgentApp,
    preprocessed: &PreprocessedScreen,
    osc_title: &str,
    osc_progress: &str,
    current_screen_state: TabAgentStatus,
) -> Option<ScreenClassification> {
    let (screen_only, full) =
        manifest::detect_preprocessed(app, preprocessed, osc_title, osc_progress).ok()?;

    // Dual-path arbitration: a live-anchored visible blocker on screen defeats a still-spinning
    // `osc_title_working`, while stale `whole_recent` approval prose in scrollback cannot.
    let live_blocker = screen_only.visible_blocker
        && screen_only
            .matched_region
            .is_some_and(Region::is_live_anchored);
    let raw = if live_blocker || current_screen_state == TabAgentStatus::Blocked {
        screen_only
    } else {
        full
    };

    if raw.skip_state_update {
        return Some(ScreenClassification::Skip);
    }

    match raw.state {
        ManifestState::Working => Some(ScreenClassification::Working),
        ManifestState::Blocked => Some(ScreenClassification::Blocked),
        ManifestState::Idle | ManifestState::Unknown => {
            if dorat_rules::detect_active_bottom_error_preprocessed(app, preprocessed) {
                return Some(ScreenClassification::BottomError);
            }
            let visible_idle = raw.visible_idle
                || dorat_rules::supplement_visible_idle_preprocessed(
                    app,
                    preprocessed,
                    osc_progress,
                    &raw,
                );
            if visible_idle {
                Some(ScreenClassification::VisibleIdle)
            } else {
                Some(ScreenClassification::NoMatch)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use dorat_core::workspace::TabAgentStatus;

    use super::super::AgentApp;
    use super::super::manifest::PreprocessedScreen;
    use super::{
        ScreenClassification, classify_screen, detect_agent_from_title, title_keeps_agent,
    };

    #[test]
    fn detect_agent_from_title_table() {
        let cases: &[(&str, Option<AgentApp>)] = &[
            ("", None),
            ("bash", None),
            ("zsh - ~/code", None),
            ("✳ Claude Code", Some(AgentApp::ClaudeCode)),
            ("✻ Refactoring module", Some(AgentApp::ClaudeCode)),
            ("codex", Some(AgentApp::Codex)),
            ("⠋ Action Required", Some(AgentApp::Codex)),
            ("agy", Some(AgentApp::Antigravity)),
            ("Antigravity IDE", Some(AgentApp::Antigravity)),
            ("opencode - session", Some(AgentApp::OpenCode)),
            // Oh My Pi must take priority over Pi Agent
            ("π! building", Some(AgentApp::Omp)),
            ("π> prompt", Some(AgentApp::Omp)),
            ("π: status", Some(AgentApp::Omp)),
            ("π⠋ working", Some(AgentApp::Omp)),
            ("omp", Some(AgentApp::Omp)),
            ("oh-my-pi", Some(AgentApp::Omp)),
            // Pi Agent
            ("π - coding", Some(AgentApp::PiAgent)),
            ("pi", Some(AgentApp::PiAgent)),
            ("pi - repo", Some(AgentApp::PiAgent)),
            ("piagent", Some(AgentApp::PiAgent)),
            // Dsh, Cursor, Copilot
            ("dsh", Some(AgentApp::Dsh)),
            ("🐋 deepseek", Some(AgentApp::Dsh)),
            ("cursor-agent", Some(AgentApp::Cursor)),
            ("Cursor CLI", Some(AgentApp::Cursor)),
            ("GitHub Copilot", Some(AgentApp::Copilot)),
            ("ghcs", Some(AgentApp::Copilot)),
        ];
        for &(title, expected) in cases {
            assert_eq!(
                detect_agent_from_title(title),
                expected,
                "title={title:?}"
            );
        }
    }

    #[test]
    fn title_keeps_agent_table() {
        let cases: &[(AgentApp, &str, bool)] = &[
            (AgentApp::ClaudeCode, "✳ Ready", true),
            (AgentApp::ClaudeCode, "✻ Ready", true),
            (AgentApp::ClaudeCode, "⠋ Thinking", true),
            (AgentApp::ClaudeCode, "◐ Thinking", true),
            (AgentApp::ClaudeCode, "bash", false),
            (AgentApp::Codex, "codex", true),
            (AgentApp::Codex, "⠋ working", true),
            (AgentApp::Codex, "task ⠙", true),
            (AgentApp::Codex, "Action Required", true),
            (AgentApp::Codex, "foo⠋bar", false),
            (AgentApp::Codex, "zsh", false),
            (AgentApp::Antigravity, "Antigravity", true),
            (AgentApp::Antigravity, "codex", false),
            (AgentApp::OpenCode, "opencode", true),
            (AgentApp::OpenCode, "bash", false),
            (AgentApp::PiAgent, "π - session", true),
            (AgentApp::PiAgent, "π! session", false),
            (AgentApp::Dsh, "dsh-tui", true),
            (AgentApp::Cursor, "Cursor Agent", true),
            (AgentApp::Copilot, "ghcs", true),
            (AgentApp::Omp, "π> ready", true),
            (AgentApp::Omp, "π - session", false),
        ];
        for &(app, title, expected) in cases {
            assert_eq!(
                title_keeps_agent(app, title),
                expected,
                "app={app:?} title={title:?}"
            );
        }
    }

    #[test]
    fn classify_screen_dual_path_skip_error_idle_and_nomatch() {
        struct Case<'a> {
            name: &'a str,
            app: AgentApp,
            screen: &'a str,
            osc_title: &'a str,
            osc_progress: &'a str,
            cur_state: TabAgentStatus,
            expected: Option<ScreenClassification>,
        }
        let cases = [
            Case {
                name: "live-anchored visible_blocker beats spinning osc_title_working",
                app: AgentApp::ClaudeCode,
                screen: "output\n────────\nEnter to confirm · Esc to cancel\n",
                osc_title: "⠋ working",
                osc_progress: "",
                cur_state: TabAgentStatus::Working,
                expected: Some(ScreenClassification::Blocked),
            },
            Case {
                name: "stale whole_recent blocker loses to spinning osc_title_working",
                app: AgentApp::ClaudeCode,
                screen: "MCP server \"srv\" requests your input\n❯ Accept\nEsc to cancel\n",
                osc_title: "⠋ working",
                osc_progress: "",
                cur_state: TabAgentStatus::Working,
                expected: Some(ScreenClassification::Working),
            },
            Case {
                name: "already-Blocked stays on screen_only even with stale whole_recent blocker and spinning title",
                app: AgentApp::ClaudeCode,
                screen: "MCP server \"srv\" requests your input\n❯ Accept\nEsc to cancel\n",
                osc_title: "⠋ working",
                osc_progress: "",
                cur_state: TabAgentStatus::Blocked,
                expected: Some(ScreenClassification::Blocked),
            },
            Case {
                name: "skip_state_update transcript viewer returns Skip",
                app: AgentApp::ClaudeCode,
                screen: "Showing detailed transcript\nctrl+o to toggle\n",
                osc_title: "",
                osc_progress: "",
                cur_state: TabAgentStatus::Working,
                expected: Some(ScreenClassification::Skip),
            },
            Case {
                name: "bottom error overrides Idle/Unknown when no active spinner",
                app: AgentApp::ClaudeCode,
                screen: "Done\nAPI error: rate limit exceeded\n",
                osc_title: "",
                osc_progress: "",
                cur_state: TabAgentStatus::Idle,
                expected: Some(ScreenClassification::BottomError),
            },
            Case {
                name: "Claude active braille spinner suppresses bottom error",
                app: AgentApp::ClaudeCode,
                screen: "⠋ thinking\nAPI error: transient\n",
                osc_title: "",
                osc_progress: "",
                cur_state: TabAgentStatus::Working,
                expected: Some(ScreenClassification::NoMatch),
            },
            Case {
                name: "manifest visible_idle via osc_title_idle",
                app: AgentApp::ClaudeCode,
                screen: "All done.\n",
                osc_title: "✳ Claude Code",
                osc_progress: "",
                cur_state: TabAgentStatus::Working,
                expected: Some(ScreenClassification::VisibleIdle),
            },
            Case {
                name: "dorat_rules supplement_visible_idle via osc_progress 4;0",
                app: AgentApp::ClaudeCode,
                screen: "All done.\n",
                osc_title: "",
                osc_progress: "4;0",
                cur_state: TabAgentStatus::Working,
                expected: Some(ScreenClassification::VisibleIdle),
            },
            Case {
                name: "no manifest match and no idle/error cues returns NoMatch",
                app: AgentApp::ClaudeCode,
                screen: "plain output line\n",
                osc_title: "",
                osc_progress: "",
                cur_state: TabAgentStatus::None,
                expected: Some(ScreenClassification::NoMatch),
            },
        ];

        for case in cases {
            let preprocessed = PreprocessedScreen::from_raw(case.screen, false);
            assert_eq!(
                classify_screen(
                    case.app,
                    &preprocessed,
                    case.osc_title,
                    case.osc_progress,
                    case.cur_state,
                ),
                case.expected,
                "case={}",
                case.name
            );
        }
    }
}
