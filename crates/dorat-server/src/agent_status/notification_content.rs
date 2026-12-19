use std::collections::HashSet;
use std::time::Duration;

use dorat_core::i18n::{Language, StrKey, t, tf};
use dorat_core::workspace::TabAgentStatus;

use super::notifications::AttentionCategory;
use super::prompt_summary::collapse_whitespace;

/// Composed three-line desktop notification payload with repetition eliminated across lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationPayload {
    pub title: String,
    pub subtitle: Option<String>,
    pub body: String,
}

/// Inputs used to synthesize a localized, non-repetitive [`NotificationPayload`].
#[derive(Debug, Clone)]
pub struct NotificationContext<'a> {
    pub status: TabAgentStatus,
    pub category: AttentionCategory,
    pub name: &'a str,
    pub cwd_leaf: Option<&'a str>,
    pub tab_display_title: Option<&'a str>,
    pub raw_osc_title: Option<&'a str>,
    pub prompt_summary: Option<&'a str>,
    pub duration: Option<Duration>,
    pub exit_code: Option<i32>,
}

/// Reduces `text` to its distinguishing informational tokens by lowercasing, removing
/// occurrences of `name`, mapping non-alphanumeric characters to spaces, and collapsing runs.
pub fn informational_key(text: &str, name: &str) -> String {
    let mut stripped = text.to_lowercase();
    let norm_name = name.trim().to_lowercase();
    if !norm_name.is_empty() {
        stripped = stripped.replace(&norm_name, " ");
    }
    let cleaned: String = stripped
        .chars()
        .map(|ch| if ch.is_alphanumeric() { ch } else { ' ' })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Formats an elapsed duration concisely (`"<1s"`, `"12s"`, `"2m 15s"`, `"1h 4m"`).
pub fn format_elapsed(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    if total_secs == 0 {
        return "<1s".to_string();
    }
    if total_secs < 60 {
        return format!("{total_secs}s");
    }
    let total_mins = total_secs / 60;
    let secs = total_secs % 60;
    if total_mins < 60 {
        if secs == 0 {
            return format!("{total_mins}m");
        }
        return format!("{total_mins}m {secs}s");
    }
    let hours = total_mins / 60;
    let mins = total_mins % 60;
    if mins == 0 {
        format!("{hours}h")
    } else {
        format!("{hours}h {mins}m")
    }
}

/// Composes a localized notification (`title`, optional `subtitle`, non-empty `body`) where
/// neither `subtitle` nor `body` repeats information already carried by an earlier line or
/// merely echoes the agent/task name.
pub fn compose_notification(ctx: &NotificationContext<'_>, lang: Language) -> NotificationPayload {
    let title = match ctx.status {
        TabAgentStatus::Blocked => tf(lang, StrKey::NotifyNeedsInputTitle, &[("name", ctx.name)]),
        TabAgentStatus::Done => tf(lang, StrKey::NotifyFinishedTitle, &[("name", ctx.name)]),
        TabAgentStatus::Error => match ctx.exit_code {
            Some(code) if code != 0 => {
                let code_str = code.to_string();
                tf(
                    lang,
                    StrKey::NotifyFailedExitTitle,
                    &[("name", ctx.name), ("code", code_str.as_str())],
                )
            }
            _ => tf(lang, StrKey::NotifyFailedTitle, &[("name", ctx.name)]),
        },
        _ => ctx.name.to_string(),
    };

    let mut used: HashSet<String> = HashSet::new();
    let title_key = informational_key(&title, ctx.name);
    if !title_key.is_empty() {
        used.insert(title_key);
    }

    let subtitle_candidates = [ctx.cwd_leaf, ctx.tab_display_title];
    let subtitle = first_usable(&subtitle_candidates, ctx.name, &mut used);

    let duration_line = match ctx.status {
        TabAgentStatus::Done | TabAgentStatus::Error => ctx
            .duration
            .filter(|d| !d.is_zero())
            .map(|d| {
                let elapsed = format_elapsed(d);
                tf(lang, StrKey::NotifyDurationBody, &[("elapsed", elapsed.as_str())])
            }),
        _ => None,
    };

    let body_candidates: [Option<&str>; 3] = match ctx.status {
        TabAgentStatus::Blocked => [ctx.prompt_summary, ctx.tab_display_title, ctx.raw_osc_title],
        TabAgentStatus::Done | TabAgentStatus::Error => [
            duration_line.as_deref(),
            ctx.tab_display_title,
            ctx.raw_osc_title,
        ],
        _ => [ctx.tab_display_title, ctx.raw_osc_title, None],
    };

    let body = first_usable(&body_candidates, ctx.name, &mut used).unwrap_or_else(|| {
        match ctx.status {
            TabAgentStatus::Blocked => t(lang, StrKey::NotifyFallbackBlockedBody).to_string(),
            TabAgentStatus::Error => t(lang, StrKey::NotifyFallbackFailedBody).to_string(),
            _ => t(lang, StrKey::NotifyFallbackDoneBody).to_string(),
        }
    });

    NotificationPayload {
        title,
        subtitle,
        body,
    }
}

fn first_usable(
    candidates: &[Option<&str>],
    name: &str,
    used: &mut HashSet<String>,
) -> Option<String> {
    for candidate in candidates.iter().flatten() {
        let collapsed = collapse_whitespace(candidate);
        if collapsed.is_empty() {
            continue;
        }
        let key = informational_key(&collapsed, name);
        if key.is_empty() || used.contains(&key) {
            continue;
        }
        used.insert(key);
        return Some(collapsed);
    }
    None
}
