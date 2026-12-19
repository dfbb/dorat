use std::sync::OnceLock;

use dorat_core::config::{TaskDetectionConfig, TaskFamily};
use regex_lite::Regex;
use serde::Deserialize;

use super::manifest::{
    Complexity, Gate, GateKind, ManifestError, PreprocessedScreen, RawGate, Region, compile_gate,
    normalize_regex_pattern, region_text,
};

/// Bundled 5-family, 16-tool task detection manifest (MIT, derived from Rootshell).
pub const TASKS_MANIFEST_TOML: &str = include_str!("manifests/tasks.toml");

const MAX_PROGRESS_TOTAL: u64 = 100_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskRuleState {
    Working,
    Blocked,
    Done,
    Failed,
}

#[derive(Debug)]
pub struct TaskProgressSpec {
    pub regex: Regex,
    pub region: Region,
}

#[derive(Debug)]
pub struct TaskRule {
    pub id: String,
    pub state: TaskRuleState,
    pub priority: i32,
    pub region: Region,
    pub visible_working: bool,
    pub visible_blocker: bool,
    pub gate: Gate,
}

#[derive(Debug)]
pub struct TaskEntry {
    pub id: String,
    pub family: TaskFamily,
    pub display_name: String,
    pub progress: Option<TaskProgressSpec>,
    pub rules: Vec<TaskRule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskClassification {
    pub state: TaskRuleState,
    pub rule_id: String,
    pub region: Region,
    pub visible_working: bool,
    pub visible_blocker: bool,
}

#[derive(Debug)]
pub struct TaskManifest {
    pub version: u32,
    pub tasks: Vec<TaskEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTaskManifest {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    tasks: Vec<RawTaskEntry>,
}

fn default_version() -> u32 {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTaskEntry {
    id: String,
    family: TaskFamily,
    display_name: String,
    #[serde(default)]
    progress: Option<RawTaskProgress>,
    #[serde(default)]
    rules: Vec<RawTaskRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTaskProgress {
    regex: String,
    region: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTaskRule {
    id: String,
    state: TaskRuleState,
    #[serde(default)]
    priority: i32,
    region: String,
    #[serde(default)]
    visible_working: bool,
    #[serde(default)]
    visible_blocker: bool,
    #[serde(default)]
    all: Vec<RawGate>,
    #[serde(default)]
    any: Vec<RawGate>,
    #[serde(default)]
    not: Vec<RawGate>,
    #[serde(default)]
    contains: Vec<String>,
    #[serde(default)]
    regex: Vec<String>,
    #[serde(default)]
    line_regex: Vec<String>,
}

fn is_allowed_task_region(region: Region) -> bool {
    region.is_live_anchored() || region == Region::OscProgress
}

/// Parses and validates a task detection TOML manifest.
///
/// Enforces at compile time that EVERY rule region and EVERY progress region is live-anchored
/// (or `osc_progress`), preventing stale scrollback output from falsely triggering task state.
pub fn parse_task_manifest(text: &str) -> Result<TaskManifest, ManifestError> {
    let raw: RawTaskManifest = toml::from_str(text)?;
    if raw.tasks.is_empty() {
        return Err(ManifestError::NoRules);
    }

    let mut tasks = Vec::with_capacity(raw.tasks.len());
    for rt in raw.tasks {
        if rt.id.trim().is_empty() {
            return Err(ManifestError::MissingField("tasks[].id"));
        }
        if rt.display_name.trim().is_empty() {
            return Err(ManifestError::MissingField("tasks[].display_name"));
        }
        if rt.rules.is_empty() {
            return Err(ManifestError::NoRules);
        }

        let progress = match rt.progress {
            Some(rp) => {
                let region = Region::parse(&rp.region).ok_or_else(|| {
                    ManifestError::InvalidRegion(rp.region.clone(), rt.id.clone())
                })?;
                if !is_allowed_task_region(region) {
                    return Err(ManifestError::InvalidRegion(rp.region, rt.id.clone()));
                }
                let normalized = normalize_regex_pattern(&rp.regex);
                let regex = Regex::new(&normalized).map_err(|source| {
                    ManifestError::InvalidRegex {
                        rule_id: format!("{}.progress", rt.id),
                        pattern: rp.regex,
                        source,
                    }
                })?;
                Some(TaskProgressSpec { regex, region })
            }
            None => None,
        };

        let mut complexity = Complexity::default();
        let mut rules = Vec::with_capacity(rt.rules.len());
        for rr in rt.rules {
            if rr.id.trim().is_empty() {
                return Err(ManifestError::MissingField("tasks[].rules[].id"));
            }
            let region = Region::parse(&rr.region)
                .ok_or_else(|| ManifestError::InvalidRegion(rr.region.clone(), rr.id.clone()))?;
            if !is_allowed_task_region(region) {
                return Err(ManifestError::InvalidRegion(rr.region, rr.id));
            }
            let raw_gate = RawGate {
                all: rr.all,
                any: rr.any,
                not: rr.not,
                contains: rr.contains,
                regex: rr.regex,
                line_regex: rr.line_regex,
            };
            let gate = compile_gate(raw_gate, 0, &mut complexity, GateKind::Positive, &rr.id)?;
            rules.push(TaskRule {
                id: rr.id,
                state: rr.state,
                priority: rr.priority,
                region,
                visible_working: rr.visible_working,
                visible_blocker: rr.visible_blocker,
                gate,
            });
        }

        tasks.push(TaskEntry {
            id: rt.id,
            family: rt.family,
            display_name: rt.display_name,
            progress,
            rules,
        });
    }

    Ok(TaskManifest {
        version: raw.version,
        tasks,
    })
}

static BUNDLED_TASK_MANIFEST: OnceLock<TaskManifest> = OnceLock::new();

/// Returns the cached compiled bundled task manifest (`manifests/tasks.toml`).
pub fn bundled_task_manifest() -> &'static TaskManifest {
    BUNDLED_TASK_MANIFEST
        .get_or_init(|| parse_task_manifest(TASKS_MANIFEST_TOML).expect("valid bundled tasks.toml"))
}

impl TaskManifest {
    pub fn task_by_id(&self, id: &str) -> Option<&TaskEntry> {
        self.tasks.iter().find(|t| t.id == id)
    }

    /// Evaluates the `prompts` family overlay (interactive passwords / `[y/N]` confirmations)
    /// against `screen`.
    pub fn prompt_overlay(
        &self,
        screen: &PreprocessedScreen,
    ) -> Option<(&TaskEntry, TaskClassification)> {
        let lines = screen.collect_lines();
        let mut best: Option<(&TaskEntry, &TaskRule)> = None;
        for entry in self.tasks.iter().filter(|t| t.family == TaskFamily::Prompts) {
            for rule in &entry.rules {
                if rule.state != TaskRuleState::Blocked {
                    continue;
                }
                let text = region_text("", "", &lines, rule.region);
                if !rule.gate.matches(text) {
                    continue;
                }
                if best.is_none_or(|(_, w)| w.priority < rule.priority) {
                    best = Some((entry, rule));
                }
            }
        }
        best.map(|(entry, rule)| (entry, classification_from_rule(rule)))
    }

    /// Evaluates all rules (including `Done`/`Failed`) for a held task entry.
    pub fn classify_task(
        &self,
        entry: &TaskEntry,
        screen: &PreprocessedScreen,
    ) -> Option<TaskClassification> {
        let lines = screen.collect_lines();
        let mut best: Option<&TaskRule> = None;
        for rule in &entry.rules {
            let text = region_text("", "", &lines, rule.region);
            if !rule.gate.matches(text) {
                continue;
            }
            if best.is_none_or(|w| w.priority < rule.priority) {
                best = Some(rule);
            }
        }
        best.map(classification_from_rule)
    }

    /// Identifies a newly started non-prompt task among enabled families.
    /// Only `Working` and `Blocked` rules may adopt an identity, preventing residual
    /// `Done`/`Failed` summaries in scrollback from inventing a fake task run.
    pub fn identify_task(
        &self,
        screen: &PreprocessedScreen,
        cfg: &TaskDetectionConfig,
    ) -> Option<(&TaskEntry, TaskClassification)> {
        if !cfg.enabled {
            return None;
        }
        let lines = screen.collect_lines();
        let mut best: Option<(&TaskEntry, &TaskRule)> = None;
        for entry in &self.tasks {
            if entry.family == TaskFamily::Prompts || !cfg.is_family_enabled(entry.family) {
                continue;
            }
            for rule in &entry.rules {
                if !matches!(rule.state, TaskRuleState::Working | TaskRuleState::Blocked) {
                    continue;
                }
                let text = region_text("", "", &lines, rule.region);
                if !rule.gate.matches(text) {
                    continue;
                }
                if best.is_none_or(|(_, w)| w.priority < rule.priority) {
                    best = Some((entry, rule));
                }
            }
        }
        best.map(|(entry, rule)| (entry, classification_from_rule(rule)))
    }

    /// Extracts 10%-bucketed progress (`"0%"`..`"100%"`) for `entry` from `screen`.
    /// Safely rejects overflow / nonsensical denominators (`total == 0`, `total > 100_000_000`,
    /// `cur > total`, or `pct > 100`).
    pub fn extract_progress(
        &self,
        entry: &TaskEntry,
        screen: &PreprocessedScreen,
    ) -> Option<String> {
        let spec = entry.progress.as_ref()?;
        let lines = screen.collect_lines();
        let text = region_text("", "", &lines, spec.region);

        // Scan lines bottom-up so the freshest matching progress row wins.
        for line in text.lines().rev() {
            let Some(caps) = spec.regex.captures(line) else {
                continue;
            };
            let pct = if let (Some(m1), Some(m2)) = (caps.get(1), caps.get(2)) {
                let cur: u64 = m1.as_str().parse().ok()?;
                let total: u64 = m2.as_str().parse().ok()?;
                if total == 0 || total > MAX_PROGRESS_TOTAL || cur > total {
                    return None;
                }
                (cur.checked_mul(100)?) / total
            } else if let Some(m1) = caps.get(1) {
                let pct: u64 = m1.as_str().parse().ok()?;
                if pct > 100 {
                    return None;
                }
                pct
            } else {
                continue;
            };
            if pct > 100 {
                return None;
            }
            let bucket = (pct / 10) * 10;
            return Some(format!("{bucket}%"));
        }
        None
    }
}

fn classification_from_rule(rule: &TaskRule) -> TaskClassification {
    TaskClassification {
        state: rule.state,
        rule_id: rule.id.clone(),
        region: rule.region,
        visible_working: rule.visible_working && rule.state == TaskRuleState::Working,
        visible_blocker: rule.visible_blocker && rule.state == TaskRuleState::Blocked,
    }
}
