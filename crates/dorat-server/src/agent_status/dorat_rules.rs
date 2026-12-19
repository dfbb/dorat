use std::sync::OnceLock;

use regex_lite::Regex;

use super::AgentApp;
use super::manifest::{
    Lines, ManifestResult, ManifestState, PreprocessedScreen, after_last_horizontal_rule,
    bottom_non_empty_lines, contains_ascii_ci_bytes, current_codex_prompt_index,
    detect_preprocessed,
};

fn codex_reconnect_failed_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:[•◦][ \t]+)?Reconnect failed — check the endpoint, then relaunch \([0-9hms ]+\)$",
        )
        .expect("valid codex reconnect regex")
    })
}

fn agy_spinner_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*[\u{2801}-\u{28FF}]+\s+\S").expect("valid agy spinner regex"))
}

fn agy_esc_cancel_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?im)^\s*─{3,}\s*esc to cancel\b").expect("valid agy esc cancel regex")
    })
}

fn claude_spinner_regexes() -> &'static [Regex; 3] {
    static RES: OnceLock<[Regex; 3]> = OnceLock::new();
    RES.get_or_init(|| {
        [
            Regex::new(r"^\s*[⏸⏵].*esc to interrupt(?:\s|·|$)")
                .expect("valid claude interrupt regex"),
            Regex::new(
                r"^\s*[\x{002A}\x{00B7}\x{2722}\x{2733}\x{2736}\x{273B}\x{273D}]\s+\S.*…(?:\s+\(\d+[smh](?:\s|·)|\s*$)",
            )
            .expect("valid claude activity regex"),
            Regex::new(r"^\s*[\x{2800}-\x{28FF}\x{25D0}-\x{25D3}]\s+\S")
                .expect("valid claude braille spinner regex"),
        ]
    })
}

fn has_claude_active_spinner(lines: &Lines<'_>) -> bool {
    let bottom12 = bottom_non_empty_lines(lines, 12);
    let regexes = claude_spinner_regexes();
    bottom12
        .lines()
        .any(|line| regexes.iter().any(|re| re.is_match(line)))
}

fn has_agy_working_signal(lines: &Lines<'_>) -> bool {
    let bottom2 = bottom_non_empty_lines(lines, 2);
    if contains_ascii_ci_bytes(bottom2, "esc to cancel") || agy_esc_cancel_regex().is_match(bottom2)
    {
        return true;
    }
    let bottom12 = bottom_non_empty_lines(lines, 12);
    let spinner = agy_spinner_regex();
    bottom12.lines().any(|line| spinner.is_match(line))
}

fn has_generic_tui_working_signal(lines: &Lines<'_>) -> bool {
    let bottom4 = bottom_non_empty_lines(lines, 4);
    if contains_ascii_ci_bytes(bottom4, "esc to interrupt")
        || contains_ascii_ci_bytes(bottom4, "esc to abort")
        || contains_ascii_ci_bytes(bottom4, "esc to cancel")
        || contains_ascii_ci_bytes(bottom4, "ctrl+c to cancel")
        || contains_ascii_ci_bytes(bottom4, "working...")
    {
        return true;
    }
    let bottom12 = bottom_non_empty_lines(lines, 12);
    let spinner = agy_spinner_regex();
    bottom12.lines().any(|line| spinner.is_match(line))
}

fn cursor_working_regexes() -> &'static [Regex; 2] {
    static RES: OnceLock<[Regex; 2]> = OnceLock::new();
    RES.get_or_init(|| {
        [
            Regex::new(r"(?i)\b[1-9][0-9]*\s+background\s+tasks?\b")
                .expect("valid cursor background tasks regex"),
            Regex::new(r"^\s*(?:⬡|⬢|[\u{2800}-\u{28FF}]+)\s+[A-Za-z\u{00C0}-\u{024F}]+\w*ing\b")
                .expect("valid cursor spinner regex"),
        ]
    })
}

fn has_cursor_working_signal(lines: &Lines<'_>) -> bool {
    let bottom6 = bottom_non_empty_lines(lines, 6);
    if contains_ascii_ci_bytes(bottom6, "ctrl+c to stop") {
        return true;
    }
    let bottom8 = bottom_non_empty_lines(lines, 8);
    let [bg_re, spinner_re] = cursor_working_regexes();
    let bottom5 = bottom_non_empty_lines(lines, 5);
    bottom5.lines().any(|line| bg_re.is_match(line))
        || bottom8.lines().any(|line| spinner_re.is_match(line))
}

fn copilot_working_regexes() -> &'static [Regex; 2] {
    static RES: OnceLock<[Regex; 2]> = OnceLock::new();
    RES.get_or_init(|| {
        [
            Regex::new(
                r"(?i)^\s*(?:[a-z][a-z0-9 -]{0,20}\s*·\s*)*[◎◉●○\u{2801}-\u{28FF}]\s+Waiting for background agents(?:\s|·|$)",
            )
            .expect("valid copilot background agents regex"),
            Regex::new(
                r"(?im)^[ \t]*(?:[a-z][a-z0-9 -]{0,20}[ \t]*·[ \t]*)*[◎◉●○\u{2801}-\u{28FF}][ \t]+\S[^\r\n]*?(?:[ \t(]+|\r?\n[ \t]*(?:·[ \t]*)?(?:\d+(?:\.\d+)? [KMG]?i?B[ \t]+)?\(?)(?:ctrl\+c|esc esc)[ \t]+interrupt\b",
            )
            .expect("valid copilot interrupt footer regex"),
        ]
    })
}

fn has_copilot_working_signal(lines: &Lines<'_>) -> bool {
    let bottom10 = bottom_non_empty_lines(lines, 10);
    if contains_ascii_ci_bytes(bottom10, "esc to cancel")
        || contains_ascii_ci_bytes(bottom10, "esc cancel")
        || contains_ascii_ci_bytes(bottom10, "esc again to cancel")
        || contains_ascii_ci_bytes(bottom10, "esc interrupt")
    {
        return true;
    }
    let bottom14 = bottom_non_empty_lines(lines, 14);
    let [bg_re, interrupt_re] = copilot_working_regexes();
    bottom14.lines().any(|line| bg_re.is_match(line)) || interrupt_re.is_match(bottom14)
}

fn has_omp_working_signal(lines: &Lines<'_>) -> bool {
    let bottom8 = bottom_non_empty_lines(lines, 8);
    contains_ascii_ci_bytes(bottom8, "⟦esc⟧")
        || contains_ascii_ci_bytes(bottom8, "⟨esc⟩")
        || contains_ascii_ci_bytes(bottom8, "[esc]")
        || contains_ascii_ci_bytes(bottom8, "(esc to cancel)")
}

fn has_prompt_box_near_bottom(lines: &Lines<'_>) -> bool {
    let after_rule = after_last_horizontal_rule(lines);
    if contains_ascii_ci_bytes(after_rule, "goodbye")
        || contains_ascii_ci_bytes(after_rule, "session ended")
        || after_rule.lines().filter(|l| !l.trim().is_empty()).count() > 4
    {
        return false;
    }
    let bottom10 = bottom_non_empty_lines(lines, 10);
    let has_rule = bottom10
        .lines()
        .any(|l| l.contains("───") || l.contains("╰─") || l.contains("╭─"));
    let has_prompt = bottom10.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with('>') || t.starts_with('❯') || t.starts_with("│ >") || t.starts_with("│ ❯")
    });
    has_rule && has_prompt
}

/// Pure Rust post-classifier extending the manifests with high-precision visible-idle cues.
pub fn supplement_visible_idle(
    app: AgentApp,
    screen: &str,
    osc_progress: &str,
    raw_res: &ManifestResult,
) -> bool {
    let preprocessed = PreprocessedScreen::from_raw(screen, false);
    supplement_visible_idle_preprocessed(app, &preprocessed, osc_progress, raw_res)
}

pub(crate) fn supplement_visible_idle_preprocessed(
    app: AgentApp,
    screen: &PreprocessedScreen,
    osc_progress: &str,
    raw_res: &ManifestResult,
) -> bool {
    if raw_res.skip_state_update || raw_res.state != ManifestState::Idle {
        return false;
    }
    if raw_res.visible_idle {
        return true;
    }

    let lines = screen.collect_lines();

    match app {
        AgentApp::Codex => {
            // Active screen bottom has a current `›` prompt with no later response block
            // marker (and `raw_res.state == Idle` already guarantees `screen_working_fallback`
            // did not match).
            current_codex_prompt_index(&lines).is_some()
        }
        AgentApp::Antigravity => {
            if has_agy_working_signal(&lines) {
                return false;
            }
            let bottom2 = bottom_non_empty_lines(&lines, 2);
            contains_ascii_ci_bytes(bottom2, "? for shortcuts")
                || (contains_ascii_ci_bytes(bottom2, "navigate")
                    && contains_ascii_ci_bytes(bottom2, "tab complete"))
        }
        AgentApp::ClaudeCode => {
            let progress_idle = raw_res.matched_rule.as_deref() == Some("osc_progress_idle")
                || osc_progress.trim_start().starts_with("4;0");
            progress_idle && !has_claude_active_spinner(&lines)
        }
        AgentApp::OpenCode => {
            if has_generic_tui_working_signal(&lines) {
                return false;
            }
            let bottom6 = bottom_non_empty_lines(&lines, 6);
            contains_ascii_ci_bytes(bottom6, "ask anything")
                || contains_ascii_ci_bytes(bottom6, "ctrl+p")
        }
        AgentApp::PiAgent => {
            if has_generic_tui_working_signal(&lines) {
                return false;
            }
            let bottom4 = bottom_non_empty_lines(&lines, 4);
            contains_ascii_ci_bytes(bottom4, "ctrl+l")
                || contains_ascii_ci_bytes(bottom4, "ctrl+p")
                || osc_progress.trim_start().starts_with("4;0")
        }
        AgentApp::Dsh => {
            if has_generic_tui_working_signal(&lines) {
                return false;
            }
            let bottom4 = bottom_non_empty_lines(&lines, 4);
            contains_ascii_ci_bytes(bottom4, "ctrl+q")
                || contains_ascii_ci_bytes(bottom4, "followup")
                || contains_ascii_ci_bytes(bottom4, "tok/s")
        }
        AgentApp::Cursor => {
            if has_cursor_working_signal(&lines) {
                return false;
            }
            let bottom6 = bottom_non_empty_lines(&lines, 6);
            contains_ascii_ci_bytes(bottom6, "plan, search, build anything")
                || contains_ascii_ci_bytes(bottom6, "add a follow-up")
                || contains_ascii_ci_bytes(bottom6, "/commands")
                || contains_ascii_ci_bytes(bottom6, "/ commands")
                || contains_ascii_ci_bytes(bottom6, "shift+tab")
                || osc_progress.trim_start().starts_with("4;0")
                || has_prompt_box_near_bottom(&lines)
        }
        AgentApp::Copilot => {
            if has_copilot_working_signal(&lines) {
                return false;
            }
            let bottom6 = bottom_non_empty_lines(&lines, 6);
            contains_ascii_ci_bytes(bottom6, "type @ to mention")
                || contains_ascii_ci_bytes(bottom6, "describe a task")
                || contains_ascii_ci_bytes(bottom6, "enter to send")
                || contains_ascii_ci_bytes(bottom6, "shift+tab")
                || contains_ascii_ci_bytes(bottom6, "? for shortcuts")
                || contains_ascii_ci_bytes(bottom6, "/help")
                || osc_progress.trim_start().starts_with("4;0")
                || has_prompt_box_near_bottom(&lines)
        }
        AgentApp::Omp => {
            if has_omp_working_signal(&lines) {
                return false;
            }
            let bottom12 = bottom_non_empty_lines(&lines, 12);
            if contains_ascii_ci_bytes(bottom12, "resume this session with omp")
                || contains_ascii_ci_bytes(bottom12, "closing session")
            {
                return false;
            }
            osc_progress.trim_start().starts_with("4;0") || has_prompt_box_near_bottom(&lines)
        }
    }
}

/// High-precision active-bottom fatal error classifier (strictly inspects only the
/// last 4 non-empty lines of the live active screen — never upper history/scrollback).
///
/// Callers must only invoke this when the manifest did not match `Working`, `Blocked`,
/// or `skip_state_update`.
pub fn detect_active_bottom_error(app: AgentApp, screen: &str) -> bool {
    let preprocessed = PreprocessedScreen::from_raw(screen, false);
    detect_active_bottom_error_preprocessed(app, &preprocessed)
}

pub(crate) fn detect_active_bottom_error_preprocessed(
    app: AgentApp,
    screen: &PreprocessedScreen,
) -> bool {
    let lines = screen.collect_lines();
    let bottom4 = bottom_non_empty_lines(&lines, 4);
    if bottom4.is_empty() {
        return false;
    }

    match app {
        AgentApp::Codex => {
            let reconnect_re = codex_reconnect_failed_regex();
            bottom4.lines().any(|line| {
                let trimmed = line.trim_end();
                reconnect_re.is_match(trimmed)
                    || contains_ascii_ci_bytes(trimmed, "fatal error:")
                    || contains_ascii_ci_bytes(trimmed, "error: stream disconnected")
            })
        }
        AgentApp::ClaudeCode => {
            if has_claude_active_spinner(&lines) {
                return false;
            }
            bottom4.lines().any(|line| {
                contains_ascii_ci_bytes(line, "api error:")
                    || contains_ascii_ci_bytes(line, "authentication failed")
            })
        }
        AgentApp::Antigravity => {
            if has_agy_working_signal(&lines) {
                return false;
            }
            bottom4.lines().any(|line| {
                contains_ascii_ci_bytes(line, "fatal error:")
                    || contains_ascii_ci_bytes(line, "authentication required")
            })
        }
        AgentApp::OpenCode | AgentApp::PiAgent | AgentApp::Dsh => {
            if has_generic_tui_working_signal(&lines) {
                return false;
            }
            bottom4.lines().any(|line| {
                contains_ascii_ci_bytes(line, "fatal error:")
                    || contains_ascii_ci_bytes(line, "api error:")
                    || contains_ascii_ci_bytes(line, "provider error:")
                    || contains_ascii_ci_bytes(line, "authentication failed")
            })
        }
        AgentApp::Cursor => {
            if has_cursor_working_signal(&lines) {
                return false;
            }
            bottom4.lines().any(|line| {
                contains_ascii_ci_bytes(line, "fatal error:")
                    || contains_ascii_ci_bytes(line, "api error:")
                    || contains_ascii_ci_bytes(line, "authentication failed")
                    || contains_ascii_ci_bytes(line, "authentication required")
                    || contains_ascii_ci_bytes(line, "cursor agent error:")
            })
        }
        AgentApp::Copilot => {
            if has_copilot_working_signal(&lines) {
                return false;
            }
            bottom4.lines().any(|line| {
                contains_ascii_ci_bytes(line, "fatal error:")
                    || contains_ascii_ci_bytes(line, "api error:")
                    || contains_ascii_ci_bytes(line, "authentication failed")
                    || contains_ascii_ci_bytes(line, "authentication required")
                    || contains_ascii_ci_bytes(line, "not logged in")
                    || contains_ascii_ci_bytes(line, "copilot error:")
            })
        }
        AgentApp::Omp => {
            if has_omp_working_signal(&lines) {
                return false;
            }
            bottom4.lines().any(|line| {
                contains_ascii_ci_bytes(line, "fatal error:")
                    || contains_ascii_ci_bytes(line, "api error:")
                    || contains_ascii_ci_bytes(line, "provider error:")
                    || contains_ascii_ci_bytes(line, "authentication failed")
            })
        }
    }
}

/// Returns `true` when the active terminal screen itself (ignoring potentially stale
/// `osc_title` / `osc_progress` metadata) still shows live TUI presence for `app`.
///
/// Used when local OS process inspection cannot confirm `app` is still the foreground
/// process (e.g. inside `ssh`, `limactl`, `tmux`, or a local subshell) so exiting an
/// `Idle` coding agent without an `OSC 0` reset or `OSC 133` / `OSC 7501 state=clear`
/// cleanly stops the bubbling animation.
pub fn screen_shows_live_agent_ui(app: AgentApp, screen: &str) -> bool {
    let preprocessed = PreprocessedScreen::from_raw(screen, false);
    screen_shows_live_agent_ui_preprocessed(app, &preprocessed)
}

pub(crate) fn screen_shows_live_agent_ui_preprocessed(
    app: AgentApp,
    screen: &PreprocessedScreen,
) -> bool {
    if screen.text.trim().is_empty() {
        return false;
    }
    let lines = screen.collect_lines();
    let bottom8 = bottom_non_empty_lines(&lines, 8);

    // Evaluate screen-only manifest rules (`osc_title` and `osc_progress` intentionally empty).
    let screen_only = detect_preprocessed(app, screen, "", "")
        .ok()
        .map(|(s, _)| s);

    match app {
        AgentApp::ClaudeCode => {
            // Inline Claude exit prints "Resume this session with: / claude --resume ..."
            // below the last horizontal rule while leaving the old prompt box above it.
            let after_rule = after_last_horizontal_rule(&lines);
            if contains_ascii_ci_bytes(after_rule, "resume this session")
                || contains_ascii_ci_bytes(after_rule, "claude --resume")
            {
                return false;
            }
            if let Some(ref res) = screen_only
                && let Some(rule_id) = res.matched_rule.as_deref()
            {
                if rule_id == "live_prompt_box" {
                    // Require the prompt box to stay anchored near the bottom (<= 4 non-empty
                    // footer/statusLine rows below the bottom border) so an abandoned inline
                    // box scrolled above shell commands does not keep Idle alive.
                    let non_empty_after = after_rule
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .count();
                    if non_empty_after <= 4 {
                        return true;
                    }
                } else {
                    return true;
                }
            }
            contains_ascii_ci_bytes(bottom8, "? for shortcuts")
                || contains_ascii_ci_bytes(bottom8, "shift+tab")
                || contains_ascii_ci_bytes(bottom8, "esc to interrupt")
                || contains_ascii_ci_bytes(bottom8, "esc to cancel")
                || contains_ascii_ci_bytes(bottom8, "ctrl+o to")
                || contains_ascii_ci_bytes(bottom8, "bypass permissions")
                || contains_ascii_ci_bytes(bottom8, "accept edits on")
                || contains_ascii_ci_bytes(bottom8, "plan mode on")
        }
        AgentApp::Codex => {
            if let Some(ref res) = screen_only
                && res.matched_rule.is_some()
            {
                return true;
            }
            if let Some(prompt_idx) = current_codex_prompt_index(&lines) {
                let after_prompt = lines.from(prompt_idx + 1);
                if !contains_ascii_ci_bytes(after_prompt, "to continue this session")
                    && !contains_ascii_ci_bytes(after_prompt, "token usage:")
                {
                    let non_empty_after = after_prompt
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .count();
                    if non_empty_after <= 6 {
                        return true;
                    }
                }
            }
            bottom8
                .lines()
                .rev()
                .take_while(|l| !contains_ascii_ci_bytes(l, "to continue this session"))
                .any(|l| {
                    contains_ascii_ci_bytes(l, "? for shortcuts")
                        || contains_ascii_ci_bytes(l, "context left")
                        || contains_ascii_ci_bytes(l, "% left")
                        || contains_ascii_ci_bytes(l, "esc to interrupt")
                        || contains_ascii_ci_bytes(l, "esc to cancel")
                })
        }
        AgentApp::Antigravity => {
            if let Some(ref res) = screen_only
                && res.matched_rule.is_some()
            {
                return true;
            }
            contains_ascii_ci_bytes(bottom8, "? for shortcuts")
                || (contains_ascii_ci_bytes(bottom8, "navigate")
                    && contains_ascii_ci_bytes(bottom8, "tab complete"))
                || contains_ascii_ci_bytes(bottom8, "esc to cancel")
                || contains_ascii_ci_bytes(bottom8, "shift+tab")
                || contains_ascii_ci_bytes(bottom8, "type your message")
                || contains_ascii_ci_bytes(bottom8, "/ for commands")
                || has_prompt_box_near_bottom(&lines)
        }
        AgentApp::OpenCode => {
            if let Some(ref res) = screen_only
                && res.matched_rule.is_some()
            {
                return true;
            }
            contains_ascii_ci_bytes(bottom8, "ask anything")
                || contains_ascii_ci_bytes(bottom8, "ctrl+p")
                || contains_ascii_ci_bytes(bottom8, "tab agents")
                || contains_ascii_ci_bytes(bottom8, "esc to interrupt")
                || contains_ascii_ci_bytes(bottom8, "allow once")
                || contains_ascii_ci_bytes(bottom8, "allow always")
                || has_prompt_box_near_bottom(&lines)
        }
        AgentApp::PiAgent => {
            if let Some(ref res) = screen_only
                && res.matched_rule.is_some()
            {
                return true;
            }
            contains_ascii_ci_bytes(bottom8, "ctrl+l")
                || contains_ascii_ci_bytes(bottom8, "ctrl+p")
                || contains_ascii_ci_bytes(bottom8, "esc to abort")
                || contains_ascii_ci_bytes(bottom8, "esc to cancel")
                || contains_ascii_ci_bytes(bottom8, "working...")
                || has_prompt_box_near_bottom(&lines)
        }
        AgentApp::Dsh => {
            if let Some(ref res) = screen_only
                && res.matched_rule.is_some()
            {
                return true;
            }
            contains_ascii_ci_bytes(bottom8, "ctrl+q")
                || contains_ascii_ci_bytes(bottom8, "followup")
                || contains_ascii_ci_bytes(bottom8, "tok/s")
                || contains_ascii_ci_bytes(bottom8, "ttft")
                || contains_ascii_ci_bytes(bottom8, "ctrl+c to cancel")
                || contains_ascii_ci_bytes(bottom8, "esc to cancel")
                || screen.text.contains('🐋')
                || has_prompt_box_near_bottom(&lines)
        }
        AgentApp::Cursor => {
            if let Some(ref res) = screen_only
                && res.matched_rule.is_some()
            {
                return true;
            }
            contains_ascii_ci_bytes(bottom8, "plan, search, build anything")
                || contains_ascii_ci_bytes(bottom8, "add a follow-up")
                || contains_ascii_ci_bytes(bottom8, "ctrl+c to stop")
                || contains_ascii_ci_bytes(bottom8, "waiting for approval")
                || contains_ascii_ci_bytes(bottom8, "proceed (y)")
                || contains_ascii_ci_bytes(bottom8, "/commands")
                || contains_ascii_ci_bytes(bottom8, "/ commands")
                || contains_ascii_ci_bytes(bottom8, "shift+tab")
                || has_prompt_box_near_bottom(&lines)
        }
        AgentApp::Copilot => {
            if let Some(ref res) = screen_only
                && res.matched_rule.is_some()
            {
                return true;
            }
            contains_ascii_ci_bytes(bottom8, "type @ to mention")
                || contains_ascii_ci_bytes(bottom8, "describe a task")
                || contains_ascii_ci_bytes(bottom8, "enter to send")
                || contains_ascii_ci_bytes(bottom8, "shift+tab")
                || contains_ascii_ci_bytes(bottom8, "? for shortcuts")
                || contains_ascii_ci_bytes(bottom8, "/help")
                || contains_ascii_ci_bytes(bottom8, "esc to cancel")
                || contains_ascii_ci_bytes(bottom8, "esc again to cancel")
                || has_prompt_box_near_bottom(&lines)
        }
        AgentApp::Omp => {
            let bottom12 = bottom_non_empty_lines(&lines, 12);
            if contains_ascii_ci_bytes(bottom12, "resume this session with omp")
                || contains_ascii_ci_bytes(bottom12, "closing session")
            {
                return false;
            }
            if let Some(ref res) = screen_only
                && res.matched_rule.is_some()
            {
                return true;
            }
            contains_ascii_ci_bytes(bottom12, "allow tool:")
                || contains_ascii_ci_bytes(bottom12, "plan mode - next step")
                || contains_ascii_ci_bytes(bottom8, "⟦esc⟧")
                || contains_ascii_ci_bytes(bottom8, "⟨esc⟩")
                || contains_ascii_ci_bytes(bottom8, "[esc]")
                || has_prompt_box_near_bottom(&lines)
        }
    }
}
