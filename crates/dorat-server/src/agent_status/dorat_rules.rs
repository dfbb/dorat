use std::sync::OnceLock;

use regex_lite::Regex;

use super::AgentApp;
use super::manifest::{
    Lines, ManifestResult, ManifestState, bottom_non_empty_lines, contains_ascii_ci_bytes,
    current_codex_prompt_index, normalize_input_text,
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

/// Pure Rust post-classifier extending the verbatim `herdr` v3 manifests with
/// high-precision visible-idle cues (without editing any upstream TOML).
pub fn supplement_visible_idle(
    app: AgentApp,
    screen: &str,
    osc_progress: &str,
    raw_res: &ManifestResult,
) -> bool {
    if raw_res.skip_state_update || raw_res.state != ManifestState::Idle {
        return false;
    }
    if raw_res.visible_idle {
        return true;
    }

    let norm_screen = normalize_input_text(screen);
    let lines = Lines::collect(&norm_screen);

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
    }
}

/// High-precision active-bottom fatal error classifier (strictly inspects only the
/// last 4 non-empty lines of the live active screen — never upper history/scrollback).
///
/// Callers must only invoke this when the manifest did not match `Working`, `Blocked`,
/// or `skip_state_update`.
pub fn detect_active_bottom_error(app: AgentApp, screen: &str) -> bool {
    let norm_screen = normalize_input_text(screen);
    let lines = Lines::collect(&norm_screen);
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
    }
}
