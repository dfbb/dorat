use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::OnceLock;

use regex_lite::Regex;
use serde::Deserialize;
use thiserror::Error;

use super::AgentApp;

/// Highest `min_engine_version` supported by this manifest engine (herdr v3 + v4 prompt-box regions).
pub const ENGINE_VERSION: u32 = 4;
const TOP_NON_EMPTY_LINES_ENGINE_VERSION: u32 = 3;
const MAX_RULES_PER_MANIFEST: usize = 128;
const MAX_GATE_DEPTH: usize = 8;
const MAX_TOTAL_GATES: usize = 512;
const MAX_MATCHERS_PER_GATE: usize = 32;
const MAX_TOTAL_MATCHERS: usize = 1024;
const MAX_MATCHER_CHARS: usize = 512;
const MAX_TOP_REGION_LINE_COUNT: usize = u16::MAX as usize;

/// Maximum trailing screen lines considered per evaluation (aligned with `herdr`).
pub const MAX_SCREEN_LINES: usize = 1024;

/// Vertical rules drawn by multiplexers (`zellij` vertical `│`, `tmux` heavy `┃` / double `║`).
/// ASCII `'|'` is deliberately omitted so Markdown tables, `git log --graph`, and regexes stay intact.
const PANE_BORDERS: [char; 3] = ['│', '┃', '║'];
const PANE_BORDER_MINIMUM_ROWS: usize = 5;
const PANE_BORDER_CHROME_ALLOWANCE: usize = 4;

pub const CODEX_MANIFEST_TOML: &str = include_str!("manifests/codex.toml");
pub const CLAUDE_MANIFEST_TOML: &str = include_str!("manifests/claude.toml");
pub const ANTIGRAVITY_MANIFEST_TOML: &str = include_str!("manifests/antigravity.toml");
pub const OPENCODE_MANIFEST_TOML: &str = include_str!("manifests/opencode.toml");
pub const PIAGENT_MANIFEST_TOML: &str = include_str!("manifests/piagent.toml");
pub const DSH_MANIFEST_TOML: &str = include_str!("manifests/dsh.toml");
pub const CURSOR_MANIFEST_TOML: &str = include_str!("manifests/cursor.toml");
pub const COPILOT_MANIFEST_TOML: &str = include_str!("manifests/github-copilot.toml");
pub const OMP_MANIFEST_TOML: &str = include_str!("manifests/omp.toml");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestState {
    Idle,
    Working,
    Blocked,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    WholeRecent,
    AfterLastPromptMarker,
    BeforeCurrentPromptMarker,
    WholeRecentWithoutCurrentPromptMarker,
    CurrentPromptBlockMarker,
    AfterCurrentPromptBlockMarker,
    PromptBoxBody,
    AbovePromptBox,
    LastNonEmptyAbovePromptBox,
    LastBlockAbovePromptBox,
    AfterLastHorizontalRule,
    OscTitle,
    OscProgress,
    BottomLines(usize),
    BottomNonEmptyLines(usize),
    BottomNonEmptyLinesAbovePromptBox(usize),
    TopNonEmptyLines(usize),
}

impl Region {
    pub fn parse(spec_raw: &str) -> Option<Self> {
        let spec = spec_raw.trim();
        match spec {
            "whole_recent" => Some(Self::WholeRecent),
            "after_last_prompt_marker" => Some(Self::AfterLastPromptMarker),
            "before_current_prompt_marker" => Some(Self::BeforeCurrentPromptMarker),
            "whole_recent_without_current_prompt_marker" => {
                Some(Self::WholeRecentWithoutCurrentPromptMarker)
            }
            "current_prompt_block_marker" => Some(Self::CurrentPromptBlockMarker),
            "after_current_prompt_block_marker" => Some(Self::AfterCurrentPromptBlockMarker),
            "prompt_box_body" => Some(Self::PromptBoxBody),
            "above_prompt_box" => Some(Self::AbovePromptBox),
            "last_non_empty_above_prompt_box" => Some(Self::LastNonEmptyAbovePromptBox),
            "last_block_above_prompt_box" => Some(Self::LastBlockAbovePromptBox),
            "after_last_horizontal_rule" => Some(Self::AfterLastHorizontalRule),
            "osc_title" => Some(Self::OscTitle),
            "osc_progress" => Some(Self::OscProgress),
            _ => {
                if let Some(n) = parse_counted_region(spec, "bottom_lines") {
                    Some(Self::BottomLines(n))
                } else if let Some(n) = parse_counted_region(spec, "bottom_non_empty_lines") {
                    Some(Self::BottomNonEmptyLines(n))
                } else if let Some(n) = parse_positive_bounded_region(
                    spec,
                    "bottom_non_empty_lines_above_prompt_box",
                ) {
                    Some(Self::BottomNonEmptyLinesAbovePromptBox(n))
                } else {
                    parse_top_region_count(spec).map(Self::TopNonEmptyLines)
                }
            }
        }
    }

    pub const fn is_top(self) -> bool {
        matches!(self, Self::TopNonEmptyLines(_))
    }

    /// Returns `true` when this region only inspects the live tail of the screen
    /// (bottom-anchored or delimited by live prompt/box/rule chrome), so stale answered
    /// prompts higher in scrollback cannot falsely match it.
    pub const fn is_live_anchored(self) -> bool {
        matches!(
            self,
            Self::AfterLastPromptMarker
                | Self::CurrentPromptBlockMarker
                | Self::AfterCurrentPromptBlockMarker
                | Self::PromptBoxBody
                | Self::LastNonEmptyAbovePromptBox
                | Self::LastBlockAbovePromptBox
                | Self::AfterLastHorizontalRule
                | Self::BottomLines(_)
                | Self::BottomNonEmptyLines(_)
                | Self::BottomNonEmptyLinesAbovePromptBox(_)
        )
    }
}

fn parse_counted_region(spec: &str, name: &str) -> Option<usize> {
    let rest = spec.strip_prefix(name)?;
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    let digits = inner.strip_prefix('+').unwrap_or(inner);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<usize>().ok()
}

fn parse_positive_bounded_region(spec: &str, name: &str) -> Option<usize> {
    let rest = spec.strip_prefix(name)?;
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    if inner.is_empty() || inner.starts_with('0') || !inner.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = inner.parse::<usize>().ok()?;
    (n > 0 && n <= MAX_TOP_REGION_LINE_COUNT).then_some(n)
}

fn parse_top_region_count(spec: &str) -> Option<usize> {
    parse_positive_bounded_region(spec, "top_non_empty_lines")
}

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("invalid manifest TOML: {0}")]
    InvalidToml(#[from] toml::de::Error),
    #[error("missing required field `{0}`")]
    MissingField(&'static str),
    #[error("manifest min_engine_version {0} exceeds engine version {ENGINE_VERSION}")]
    EngineTooNew(u32),
    #[error("manifest contains no rules")]
    NoRules,
    #[error("manifest has too many rules ({0} > {MAX_RULES_PER_MANIFEST})")]
    TooManyRules(usize),
    #[error("invalid region `{0}` in rule `{1}`")]
    InvalidRegion(String, String),
    #[error("invalid regex `{pattern}` in rule `{rule_id}`: {source}")]
    InvalidRegex {
        rule_id: String,
        pattern: String,
        source: regex_lite::Error,
    },
    #[error("gate nesting depth exceeded in rule `{0}`")]
    GateTooDeep(String),
    #[error("too many gates across manifest")]
    TooManyGates,
    #[error("too many matchers in rule `{0}`")]
    TooManyMatchers(String),
    #[error("matcher exceeds {MAX_MATCHER_CHARS} characters in rule `{0}`")]
    MatcherTooLong(String),
    #[error("empty gate in rule `{0}`")]
    EmptyGate(String),
    #[error("skip_state_update rule `{0}` must have state = \"unknown\" and no visible_* flags")]
    SkipRuleNotNeutral(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    id: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    min_engine_version: Option<u32>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    rules: Vec<RawRule>,
}

fn default_region() -> String {
    "whole_recent".to_string()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRule {
    id: String,
    #[serde(default)]
    state: Option<ManifestState>,
    #[serde(default)]
    priority: i32,
    #[serde(default = "default_region")]
    region: String,
    #[serde(default)]
    visible_idle: bool,
    #[serde(default)]
    visible_blocker: bool,
    #[serde(default)]
    visible_working: bool,
    #[serde(default)]
    skip_state_update: bool,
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawGate {
    #[serde(default)]
    pub(crate) all: Vec<RawGate>,
    #[serde(default)]
    pub(crate) any: Vec<RawGate>,
    #[serde(default)]
    pub(crate) not: Vec<RawGate>,
    #[serde(default)]
    pub(crate) contains: Vec<String>,
    #[serde(default)]
    pub(crate) regex: Vec<String>,
    #[serde(default)]
    pub(crate) line_regex: Vec<String>,
}

#[derive(Debug)]
struct CompiledNeedle {
    lower: String,
    /// `true` when `lower` contains no non-ASCII cased letters, enabling zero-allocation
    /// ASCII case-folding substring search directly on UTF-8 bytes.
    ascii_case_only: bool,
}

impl CompiledNeedle {
    fn new(raw: &str) -> Self {
        let lower = raw.to_lowercase();
        let ascii_case_only = lower
            .chars()
            .all(|c| c.is_ascii() || (!c.is_lowercase() && !c.is_uppercase()));
        Self {
            lower,
            ascii_case_only,
        }
    }

    fn is_in(&self, haystack: &str) -> bool {
        if self.lower.is_empty() {
            return true;
        }
        if self.ascii_case_only {
            contains_ascii_ci_bytes(haystack, &self.lower)
        } else {
            haystack.to_lowercase().contains(&self.lower)
        }
    }
}

#[derive(Debug)]
pub struct Gate {
    all: Vec<Gate>,
    any: Vec<Gate>,
    not: Vec<Gate>,
    contains: Vec<CompiledNeedle>,
    regex: Vec<Regex>,
    line_regex: Vec<Regex>,
}

impl Gate {
    pub(crate) fn matches(&self, text: &str) -> bool {
        if !self.contains.iter().all(|n| n.is_in(text)) {
            return false;
        }
        if !self.regex.iter().all(|re| re.is_match(text)) {
            return false;
        }
        if !self
            .line_regex
            .iter()
            .all(|re| text.lines().any(|line| re.is_match(line)))
        {
            return false;
        }
        if !self.all.iter().all(|g| g.matches(text)) {
            return false;
        }
        if !self.any.is_empty() && !self.any.iter().any(|g| g.matches(text)) {
            return false;
        }
        if self.not.iter().any(|g| g.matches(text)) {
            return false;
        }
        true
    }

    fn has_positive_matcher(&self) -> bool {
        !self.contains.is_empty()
            || !self.regex.is_empty()
            || !self.line_regex.is_empty()
            || !self.all.is_empty()
            || !self.any.is_empty()
    }

    fn has_any_matcher(&self) -> bool {
        self.has_positive_matcher() || !self.not.is_empty()
    }
}

#[derive(Debug)]
pub struct Rule {
    pub id: String,
    pub state: Option<ManifestState>,
    pub priority: i32,
    pub region: Region,
    pub visible_idle: bool,
    pub visible_blocker: bool,
    pub visible_working: bool,
    pub skip_state_update: bool,
    pub gate: Gate,
}

#[derive(Debug, Clone, Copy)]
pub struct ManifestInput<'a> {
    pub screen: &'a str,
    pub osc_title: &'a str,
    pub osc_progress: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestResult {
    pub state: ManifestState,
    /// ID of the winning rule, or `None` when the default known-agent idle fallback applied.
    pub matched_rule: Option<String>,
    /// Region of the winning rule, or `None` when the default idle fallback applied.
    pub matched_region: Option<Region>,
    pub visible_idle: bool,
    pub visible_blocker: bool,
    pub visible_working: bool,
    pub skip_state_update: bool,
}

impl ManifestResult {
    pub fn is_fallback(&self) -> bool {
        self.matched_rule.is_none()
    }
}

#[derive(Debug)]
pub struct Manifest {
    pub id: String,
    pub version: Option<String>,
    pub min_engine_version: Option<u32>,
    pub updated_at: Option<String>,
    pub aliases: Vec<String>,
    pub rules: Vec<Rule>,
}

#[derive(Default)]
pub(crate) struct Complexity {
    pub(crate) total_gates: usize,
    pub(crate) total_matchers: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateKind {
    Positive,
    Negative,
}

/// Normalizes 4-digit unbraced `\uXXXX` regex escapes into `\u{XXXX}` and maps
/// `\p{Alphabetic}` to an explicit Latin letter class so every upstream `herdr`
/// manifest pattern compiles cleanly under `regex-lite`.
pub(crate) fn normalize_regex_pattern(pattern: &str) -> Cow<'_, str> {
    if !pattern.contains("\\u") && !pattern.contains("\\p{") {
        return Cow::Borrowed(pattern);
    }
    let bytes = pattern.as_bytes();
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut i = 0;
    let mut changed = false;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'\\' {
                out.push_str("\\\\");
                i += 2;
                continue;
            }
            if next == b'u'
                && i + 6 <= bytes.len()
                && bytes[i + 2] != b'{'
                && bytes[i + 2..i + 6].iter().all(u8::is_ascii_hexdigit)
            {
                out.push_str("\\u{");
                out.push_str(&pattern[i + 2..i + 6]);
                out.push('}');
                i += 6;
                changed = true;
                continue;
            }
            if next == b'p' && pattern[i..].starts_with("\\p{Alphabetic}") {
                out.push_str("[A-Za-z\\u{00C0}-\\u{024F}]");
                i += "\\p{Alphabetic}".len();
                changed = true;
                continue;
            }
        }
        let ch = pattern[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(pattern)
    }
}

fn is_unicode_horizontal_space(c: char) -> bool {
    matches!(
        c,
        '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
    )
}

/// Single-pass normalization applied before region slicing & regex matching:
/// - Converts CRLF (`\r\n`) to LF (`\n`).
/// - When non-ASCII bytes are present, maps non-newline Unicode horizontal whitespace
///   (`U+00A0` NBSP, `U+1680`, `U+2000..=U+200A`, `U+202F`, `U+205F`, `U+3000`) to ASCII `' '`,
///   ensuring `regex-lite`'s ASCII `\s` matches Ink/TUI prompts like `"❯\u{00a0}"`.
pub(crate) fn normalize_input_text(text: &str) -> Cow<'_, str> {
    let has_crlf = text.contains("\r\n");
    let has_unicode_hspace = !text.is_ascii() && text.chars().any(is_unicode_horizontal_space);
    if !has_crlf && !has_unicode_hspace {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' && chars.peek() == Some(&'\n') {
            continue;
        }
        if is_unicode_horizontal_space(c) {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

pub(crate) fn contains_ascii_ci_bytes(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| {
        w.iter()
            .zip(n.iter())
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
    })
}

pub fn parse_manifest(text: &str) -> Result<Manifest, ManifestError> {
    let raw: RawManifest = toml::from_str(text)?;
    if raw.id.trim().is_empty() {
        return Err(ManifestError::MissingField("id"));
    }
    if let Some(v) = raw.min_engine_version
        && v > ENGINE_VERSION
    {
        return Err(ManifestError::EngineTooNew(v));
    }
    if raw.rules.is_empty() {
        return Err(ManifestError::NoRules);
    }
    if raw.rules.len() > MAX_RULES_PER_MANIFEST {
        return Err(ManifestError::TooManyRules(raw.rules.len()));
    }

    let mut complexity = Complexity::default();
    let mut rules = Vec::with_capacity(raw.rules.len());
    for rr in raw.rules {
        if rr.id.trim().is_empty() {
            return Err(ManifestError::MissingField("rules[].id"));
        }
        if rr.skip_state_update
            && (rr.state != Some(ManifestState::Unknown)
                || rr.visible_idle
                || rr.visible_blocker
                || rr.visible_working)
        {
            return Err(ManifestError::SkipRuleNotNeutral(rr.id));
        }
        let region = Region::parse(&rr.region)
            .ok_or_else(|| ManifestError::InvalidRegion(rr.region.clone(), rr.id.clone()))?;
        if region.is_top()
            && let Some(v) = raw.min_engine_version
            && v < TOP_NON_EMPTY_LINES_ENGINE_VERSION
        {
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
        rules.push(Rule {
            id: rr.id,
            state: rr.state,
            priority: rr.priority,
            region,
            visible_idle: rr.visible_idle,
            visible_blocker: rr.visible_blocker,
            visible_working: rr.visible_working,
            skip_state_update: rr.skip_state_update,
            gate,
        });
    }

    Ok(Manifest {
        id: raw.id,
        version: raw.version,
        min_engine_version: raw.min_engine_version,
        updated_at: raw.updated_at,
        aliases: raw.aliases,
        rules,
    })
}

pub(crate) fn compile_gate(
    raw: RawGate,
    depth: usize,
    complexity: &mut Complexity,
    kind: GateKind,
    rule_id: &str,
) -> Result<Gate, ManifestError> {
    if depth > MAX_GATE_DEPTH {
        return Err(ManifestError::GateTooDeep(rule_id.to_string()));
    }
    complexity.total_gates += 1;
    if complexity.total_gates > MAX_TOTAL_GATES {
        return Err(ManifestError::TooManyGates);
    }

    let matcher_count = raw.contains.len() + raw.regex.len() + raw.line_regex.len();
    if matcher_count > MAX_MATCHERS_PER_GATE {
        return Err(ManifestError::TooManyMatchers(rule_id.to_string()));
    }
    complexity.total_matchers += matcher_count;
    if complexity.total_matchers > MAX_TOTAL_MATCHERS {
        return Err(ManifestError::TooManyMatchers(rule_id.to_string()));
    }
    for s in raw
        .contains
        .iter()
        .chain(raw.regex.iter())
        .chain(raw.line_regex.iter())
    {
        if s.chars().count() > MAX_MATCHER_CHARS {
            return Err(ManifestError::MatcherTooLong(rule_id.to_string()));
        }
    }

    let contains = raw
        .contains
        .iter()
        .map(|s| CompiledNeedle::new(s))
        .collect();
    let regex = compile_regex_list(&raw.regex, rule_id)?;
    let line_regex = compile_regex_list(&raw.line_regex, rule_id)?;

    let all = raw
        .all
        .into_iter()
        .map(|g| compile_gate(g, depth + 1, complexity, GateKind::Positive, rule_id))
        .collect::<Result<Vec<_>, _>>()?;
    let any = raw
        .any
        .into_iter()
        .map(|g| compile_gate(g, depth + 1, complexity, GateKind::Positive, rule_id))
        .collect::<Result<Vec<_>, _>>()?;
    let not = raw
        .not
        .into_iter()
        .map(|g| compile_gate(g, depth + 1, complexity, GateKind::Negative, rule_id))
        .collect::<Result<Vec<_>, _>>()?;

    let gate = Gate {
        all,
        any,
        not,
        contains,
        regex,
        line_regex,
    };

    match kind {
        GateKind::Positive => {
            if !gate.has_positive_matcher() {
                return Err(ManifestError::EmptyGate(rule_id.to_string()));
            }
        }
        GateKind::Negative => {
            if !gate.has_any_matcher() {
                return Err(ManifestError::EmptyGate(rule_id.to_string()));
            }
        }
    }

    Ok(gate)
}

fn compile_regex_list(patterns: &[String], rule_id: &str) -> Result<Vec<Regex>, ManifestError> {
    let mut out = Vec::with_capacity(patterns.len());
    for p in patterns {
        let normalized = normalize_regex_pattern(p);
        let re = Regex::new(&normalized).map_err(|source| ManifestError::InvalidRegex {
            rule_id: rule_id.to_string(),
            pattern: p.clone(),
            source,
        })?;
        out.push(re);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Line table & 15 Region slicers (aligned with screen_manifest.zig:570-758)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub(crate) struct Line<'a> {
    pub(crate) start: usize,
    pub(crate) text: &'a str,
}

pub(crate) struct Lines<'a> {
    pub(crate) content: &'a str,
    pub(crate) items: Vec<Line<'a>>,
}

impl<'a> Lines<'a> {
    pub(crate) fn collect(input: &'a str) -> Self {
        let count = input.lines().count();
        let content = if count > MAX_SCREEN_LINES {
            let mut skip = count - MAX_SCREEN_LINES;
            let mut pos = 0usize;
            let bytes = input.as_bytes();
            while skip > 0 && pos < bytes.len() {
                if let Some(rel) = bytes[pos..].iter().position(|&b| b == b'\n') {
                    pos += rel + 1;
                } else {
                    pos = bytes.len();
                }
                skip -= 1;
            }
            &input[pos.min(input.len())..]
        } else {
            input
        };

        let mut items = Vec::with_capacity(count.min(MAX_SCREEN_LINES));
        let mut pos = 0usize;
        let bytes = content.as_bytes();
        while pos < bytes.len() {
            let start = pos;
            match bytes[pos..].iter().position(|&b| b == b'\n') {
                Some(rel) => {
                    let nl = pos + rel;
                    let text_end = if nl > start && bytes[nl - 1] == b'\r' {
                        nl - 1
                    } else {
                        nl
                    };
                    items.push(Line {
                        start,
                        text: &content[start..text_end],
                    });
                    pos = nl + 1;
                }
                None => {
                    items.push(Line {
                        start,
                        text: &content[start..],
                    });
                    pos = bytes.len();
                }
            }
        }
        Self { content, items }
    }

    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    pub(crate) fn start_of(&self, index: usize) -> usize {
        if index >= self.items.len() {
            self.content.len()
        } else {
            self.items[index].start
        }
    }

    pub(crate) fn from(&self, index: usize) -> &'a str {
        &self.content[self.start_of(index)..]
    }

    pub(crate) fn up_to(&self, index: usize) -> &'a str {
        &self.content[..self.start_of(index)]
    }
}

pub(crate) fn is_blank(line: &str) -> bool {
    line.trim().is_empty()
}

fn tmux_status_bar_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*\[[^\]]{0,64}\]\s+\d+:.*\s\d{1,2}:\d{2}\s+\d{1,2}-[A-Za-z]{3}-\d{2}\s*$")
            .expect("valid tmux status bar regex")
    })
}

/// Strips strictly ONE layer of vertical multiplexer pane border (`│`, `┃`, `║`) from `lines`
/// when a consistent column spans the snapshot (`filled >= 5`, `count >= max(5, filled - 4)`).
/// Approximate terminal display column width for a single Unicode scalar (0 for combining/
/// zero-width/control scalars, 2 for East Asian Wide / Fullwidth CJK & emoji, 1 otherwise).
pub(crate) fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if cp == 0 || ch.is_control() {
        return 0;
    }
    if matches!(
        cp,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0x20D0..=0x20FF
            | 0x302A..=0x302F
            | 0x3099..=0x309A
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xFEFF
            | 0xE0100..=0xE01EF
    ) {
        return 0;
    }
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0x3247
            | 0x3250..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xA960..=0xA97C
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F680..=0x1F6FF
            | 0x1F900..=0x1FAFF
            | 0x20000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

/// Terminal display column width of `s`, summing [`char_display_width`] across scalars.
pub(crate) fn str_display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

///
/// ASCII `'|'` is intentionally never stripped so Markdown tables, `git log --graph`, and regex
/// alternations remain untouched. Ties pick the leftmost display column (supporting both Zellij's
/// left/right frames and herdr's sidebar divider, including rows containing wide CJK text).
pub fn strip_pane_border(lines: &[&str]) -> (Vec<String>, bool) {
    let filled: Vec<&str> = lines.iter().copied().filter(|l| !is_blank(l)).collect();
    if filled.len() < PANE_BORDER_MINIMUM_ROWS {
        return (lines.iter().map(|s| (*s).to_string()).collect(), false);
    }
    let threshold = PANE_BORDER_MINIMUM_ROWS
        .max(filled.len().saturating_sub(PANE_BORDER_CHROME_ALLOWANCE));

    for border in PANE_BORDERS {
        let candidates = filled.iter().filter(|l| l.contains(border)).count();
        if candidates < threshold {
            continue;
        }
        let mut columns: HashMap<usize, usize> = HashMap::new();
        for line in &filled {
            let mut display_col = 0usize;
            for ch in line.chars() {
                if ch == border {
                    *columns.entry(display_col).or_insert(0) += 1;
                }
                display_col += char_display_width(ch);
            }
        }
        let Some((column, count)) = columns
            .into_iter()
            .max_by_key(|&(col, cnt)| (cnt, Reverse(col)))
        else {
            continue;
        };
        if count < threshold {
            continue;
        }

        let stripped = lines
            .iter()
            .map(|line| strip_border_at_column(line, border, column))
            .collect();
        return (stripped, true);
    }

    (lines.iter().map(|s| (*s).to_string()).collect(), false)
}

fn strip_border_at_column(line: &str, border: char, column: usize) -> String {
    let mut cur_col = 0usize;
    let mut found_byte = None;
    for (byte_idx, ch) in line.char_indices() {
        if cur_col == column {
            if ch == border {
                found_byte = Some((byte_idx, ch));
            }
            break;
        }
        cur_col += char_display_width(ch);
        if cur_col > column {
            break;
        }
    }
    let Some((byte_idx, ch)) = found_byte else {
        return line.to_string();
    };
    let body = &line[byte_idx + ch.len_utf8()..];
    let tail = body.trim_end_matches([' ', '\t']);
    if let Some(without_right) = tail.strip_suffix(border) {
        without_right.to_string()
    } else {
        body.to_string()
    }
}

/// Blanks a default-format tmux status bar at the first or last non-empty row in place (`""`),
/// preserving row indices and `bottom_lines(N)` geometry.
pub fn blank_tmux_status_bar(lines: &mut [String]) -> bool {
    let first_idx = lines.iter().position(|l| !is_blank(l));
    let last_idx = lines.iter().rposition(|l| !is_blank(l));
    let re = tmux_status_bar_regex();
    let mut changed = false;

    if let Some(idx) = first_idx
        && re.is_match(&lines[idx])
    {
        lines[idx].clear();
        changed = true;
    }
    if let Some(idx) = last_idx
        && Some(idx) != first_idx
        && re.is_match(&lines[idx])
    {
        lines[idx].clear();
        changed = true;
    }

    changed
}

/// Normalized, multiplexer-preprocessed screen snapshot shared across agent rules,
/// dorat heuristics, prompt summary extraction, and task detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreprocessedScreen {
    pub text: String,
    pub alt_screen_active: bool,
    pub had_multiplexer_chrome: bool,
}

impl PreprocessedScreen {
    pub fn from_raw(screen: &str, alt_screen_active: bool) -> Self {
        let norm = normalize_input_text(screen);
        let raw_lines = Lines::collect(&norm);
        let line_refs: Vec<&str> = raw_lines.items.iter().map(|l| l.text).collect();

        let (mut stripped, border_changed) = strip_pane_border(&line_refs);
        let status_changed = blank_tmux_status_bar(&mut stripped);
        let had_multiplexer_chrome = border_changed || status_changed;

        let text = if !had_multiplexer_chrome {
            raw_lines.content.to_string()
        } else {
            let mut joined = stripped.join("\n");
            if raw_lines.content.ends_with('\n')
                || stripped.last().is_some_and(String::is_empty)
            {
                joined.push('\n');
            }
            joined
        };

        Self {
            text,
            alt_screen_active,
            had_multiplexer_chrome,
        }
    }

    /// Returns `true` only when the alternate screen is active AND no outer multiplexer
    /// chrome (pane border or tmux status bar) was peeled off this snapshot.
    pub const fn alt_screen_is_agent_owned(&self) -> bool {
        self.alt_screen_active && !self.had_multiplexer_chrome
    }

    pub(crate) fn collect_lines(&self) -> Lines<'_> {
        Lines::collect(&self.text)
    }
}

pub(crate) fn bottom_non_empty_lines<'a>(lines: &Lines<'a>, count: usize) -> &'a str {
    if count == 0 {
        return "";
    }
    let mut remaining = count;
    let mut start = None;
    for i in (0..lines.len()).rev() {
        if is_blank(lines.items[i].text) {
            continue;
        }
        start = Some(i);
        remaining -= 1;
        if remaining == 0 {
            break;
        }
    }
    start.map_or("", |s| lines.from(s))
}

fn top_non_empty_lines<'a>(lines: &Lines<'a>, count: usize) -> &'a str {
    if count == 0 {
        return "";
    }
    let mut remaining = count;
    let mut end = None;
    for (i, line) in lines.items.iter().enumerate() {
        if is_blank(line.text) {
            continue;
        }
        end = Some(i);
        remaining -= 1;
        if remaining == 0 {
            break;
        }
    }
    end.map_or("", |e| lines.up_to(e + 1))
}

fn codex_prompt_line(line: &str) -> bool {
    let content = line.trim_start_matches([' ', '\t']);
    content == "›" || content.starts_with("› ")
}

fn codex_block_marker_line(line: &str) -> bool {
    line.starts_with('•')
        || line.starts_with('■')
        || line.starts_with('✗')
        || line.starts_with('✓')
}

fn last_prompt_index(lines: &Lines<'_>) -> Option<usize> {
    (0..lines.len())
        .rev()
        .find(|&i| codex_prompt_line(lines.items[i].text))
}

fn after_last_prompt_marker<'a>(lines: &Lines<'a>) -> &'a str {
    match last_prompt_index(lines) {
        Some(idx) => lines.from(idx + 1),
        None => lines.content,
    }
}

/// The last `›` prompt line, unless a response block marker follows it.
pub(crate) fn current_codex_prompt_index(lines: &Lines<'_>) -> Option<usize> {
    let idx = last_prompt_index(lines)?;
    if lines.items[idx + 1..]
        .iter()
        .any(|line| codex_block_marker_line(line.text))
    {
        return None;
    }
    Some(idx)
}

fn before_current_prompt_marker<'a>(lines: &Lines<'a>) -> &'a str {
    match current_codex_prompt_index(lines) {
        Some(idx) => lines.up_to(idx),
        None => lines.content,
    }
}

fn current_prompt_block_marker<'a>(lines: &Lines<'a>) -> Option<&'a str> {
    let idx = current_codex_prompt_index(lines)?;
    (0..idx)
        .rev()
        .find(|&i| codex_block_marker_line(lines.items[i].text))
        .map(|i| lines.items[i].text)
}

fn after_current_prompt_block_marker<'a>(lines: &Lines<'a>) -> Option<&'a str> {
    let idx = current_codex_prompt_index(lines)?;
    (0..idx)
        .rev()
        .find(|&i| codex_block_marker_line(lines.items[i].text))
        .map(|i| lines.from(i))
}

pub(crate) fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut rule_chars = 0usize;
    let mut rest = trimmed;
    while let Some(after) = rest.strip_prefix('─') {
        rule_chars += 1;
        rest = after;
    }
    if rule_chars == 0 {
        return false;
    }
    rest.trim_start().is_empty() || rule_chars >= 3
}

/// Index of the second horizontal rule from the bottom (top border of a prompt box).
fn prompt_box_top_border_index(lines: &Lines<'_>) -> Option<usize> {
    let mut borders = 0usize;
    for i in (0..lines.len()).rev() {
        if is_horizontal_rule(lines.items[i].text) {
            borders += 1;
            if borders == 2 {
                return Some(i);
            }
        }
    }
    None
}

fn prompt_box_body<'a>(lines: &Lines<'a>) -> Option<&'a str> {
    let top = prompt_box_top_border_index(lines)?;
    let start = lines.start_of(top + 1);
    let mut end_index = lines.len();
    for (i, line) in lines.items.iter().enumerate().skip(top + 1) {
        if is_horizontal_rule(line.text) {
            end_index = i;
            break;
        }
    }
    let end = lines.start_of(end_index);
    let len = lines.content.len();
    Some(&lines.content[start.min(len)..end.min(len)])
}

fn above_prompt_box<'a>(lines: &Lines<'a>) -> &'a str {
    match prompt_box_top_border_index(lines) {
        Some(top) => lines.up_to(top),
        None => lines.content,
    }
}

fn line_indent(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).count()
}

/// Transcript's last entry above the prompt box: from the last non-empty row at the shallowest
/// indent down to the prompt box border, preserving wrapped/hanging continuations.
fn last_block_above_prompt_box<'a>(lines: &Lines<'a>) -> &'a str {
    let end = prompt_box_top_border_index(lines).unwrap_or(lines.len());
    let slice = &lines.items[..end];
    let Some(margin) = slice
        .iter()
        .filter(|l| !is_blank(l.text))
        .map(|l| line_indent(l.text))
        .min()
    else {
        return "";
    };
    let Some(start) = (0..end)
        .rev()
        .find(|&i| !is_blank(lines.items[i].text) && line_indent(lines.items[i].text) == margin)
    else {
        return "";
    };
    &lines.content[lines.start_of(start)..lines.start_of(end)]
}

/// Last `count` non-empty lines above the prompt box (degrades to `bottom_non_empty_lines(count)`
/// when no prompt box is present).
fn bottom_non_empty_lines_above_prompt_box<'a>(lines: &Lines<'a>, count: usize) -> &'a str {
    if count == 0 {
        return "";
    }
    let end = prompt_box_top_border_index(lines).unwrap_or(lines.len());
    let mut remaining = count;
    let mut start = None;
    for i in (0..end).rev() {
        if is_blank(lines.items[i].text) {
            continue;
        }
        start = Some(i);
        remaining -= 1;
        if remaining == 0 {
            break;
        }
    }
    start.map_or("", |s| &lines.content[lines.start_of(s)..lines.start_of(end)])
}

pub(crate) fn after_last_horizontal_rule<'a>(lines: &Lines<'a>) -> &'a str {
    let mut last_rule_end = 0usize;
    for (i, line) in lines.items.iter().enumerate() {
        if is_horizontal_rule(line.text) {
            last_rule_end = lines.start_of(i + 1);
        }
    }
    &lines.content[last_rule_end..]
}

fn last_non_empty_line(content: &str) -> &str {
    content
        .lines()
        .rev()
        .find(|line| !is_blank(line))
        .unwrap_or("")
}

pub(crate) fn region_text<'a>(
    osc_title: &'a str,
    osc_progress: &'a str,
    lines: &Lines<'a>,
    region: Region,
) -> &'a str {
    match region {
        Region::OscTitle => osc_title,
        Region::OscProgress => osc_progress,
        Region::WholeRecent => lines.content,
        Region::AfterLastPromptMarker => after_last_prompt_marker(lines),
        Region::BeforeCurrentPromptMarker => before_current_prompt_marker(lines),
        Region::WholeRecentWithoutCurrentPromptMarker => {
            if current_codex_prompt_index(lines).is_some() {
                ""
            } else {
                lines.content
            }
        }
        Region::CurrentPromptBlockMarker => current_prompt_block_marker(lines).unwrap_or(""),
        Region::AfterCurrentPromptBlockMarker => {
            after_current_prompt_block_marker(lines).unwrap_or("")
        }
        Region::PromptBoxBody => prompt_box_body(lines).unwrap_or(""),
        Region::AbovePromptBox => above_prompt_box(lines),
        Region::LastNonEmptyAbovePromptBox => last_non_empty_line(above_prompt_box(lines)),
        Region::LastBlockAbovePromptBox => last_block_above_prompt_box(lines),
        Region::AfterLastHorizontalRule => after_last_horizontal_rule(lines),
        Region::BottomLines(n) => lines.from(lines.len().saturating_sub(n)),
        Region::BottomNonEmptyLines(n) => bottom_non_empty_lines(lines, n),
        Region::BottomNonEmptyLinesAbovePromptBox(n) => {
            bottom_non_empty_lines_above_prompt_box(lines, n)
        }
        Region::TopNonEmptyLines(n) => top_non_empty_lines(lines, n),
    }
}

fn result_from_rule(winner: Option<&Rule>) -> ManifestResult {
    let Some(rule) = winner else {
        return ManifestResult {
            state: ManifestState::Idle,
            matched_rule: None,
            matched_region: None,
            visible_idle: false,
            visible_blocker: false,
            visible_working: false,
            skip_state_update: false,
        };
    };

    let state = rule.state.unwrap_or(ManifestState::Unknown);
    ManifestResult {
        state,
        matched_rule: Some(rule.id.clone()),
        matched_region: Some(rule.region),
        visible_idle: rule.visible_idle && state == ManifestState::Idle,
        visible_blocker: rule.visible_blocker && state == ManifestState::Blocked,
        visible_working: rule.visible_working && state == ManifestState::Working,
        skip_state_update: rule.skip_state_update,
    }
}

impl Manifest {
    /// Evaluates every rule in file order against a pre-stripped [`PreprocessedScreen`],
    /// returning `(screen_only_result, full_result)` in a single pass.
    pub fn evaluate_preprocessed(
        &self,
        screen: &PreprocessedScreen,
        osc_title: &str,
        osc_progress: &str,
    ) -> (ManifestResult, ManifestResult) {
        let norm_title = normalize_input_text(osc_title);
        let norm_progress = normalize_input_text(osc_progress);
        let lines = screen.collect_lines();

        let mut best_screen: Option<&Rule> = None;
        let mut best_full: Option<&Rule> = None;

        for rule in &self.rules {
            let text = region_text(&norm_title, &norm_progress, &lines, rule.region);
            if !rule.gate.matches(text) {
                continue;
            }
            if best_full.is_none_or(|w| w.priority < rule.priority) {
                best_full = Some(rule);
            }
            if !matches!(rule.region, Region::OscTitle | Region::OscProgress)
                && best_screen.is_none_or(|w| w.priority < rule.priority)
            {
                best_screen = Some(rule);
            }
        }

        (result_from_rule(best_screen), result_from_rule(best_full))
    }

    /// Preprocesses `input.screen` (border peel + tmux status bar blanking) and evaluates
    /// both screen-only and full rules in a single pass.
    pub fn evaluate_screen_and_full(
        &self,
        input: ManifestInput<'_>,
    ) -> (ManifestResult, ManifestResult, PreprocessedScreen) {
        let preprocessed = PreprocessedScreen::from_raw(input.screen, false);
        let (screen_only, full) =
            self.evaluate_preprocessed(&preprocessed, input.osc_title, input.osc_progress);
        (screen_only, full, preprocessed)
    }

    /// Evaluates every rule in file order; the first rule with the highest `priority` wins.
    /// If no rule matches, returns the known-agent idle fallback (`visible_idle = false`).
    pub fn evaluate(&self, input: ManifestInput<'_>) -> ManifestResult {
        self.evaluate_screen_and_full(input).1
    }
}

/// Extracts a region slice without a manifest (useful for diagnostics and tests).
pub fn region_of(input: ManifestInput<'_>, spec: &str) -> Option<String> {
    let region = Region::parse(spec)?;
    let preprocessed = PreprocessedScreen::from_raw(input.screen, false);
    let norm_title = normalize_input_text(input.osc_title);
    let norm_progress = normalize_input_text(input.osc_progress);
    let lines = preprocessed.collect_lines();
    Some(region_text(&norm_title, &norm_progress, &lines, region).to_string())
}

static CODEX_MANIFEST: OnceLock<Result<Manifest, ManifestError>> = OnceLock::new();
static CLAUDE_MANIFEST: OnceLock<Result<Manifest, ManifestError>> = OnceLock::new();
static ANTIGRAVITY_MANIFEST: OnceLock<Result<Manifest, ManifestError>> = OnceLock::new();
static OPENCODE_MANIFEST: OnceLock<Result<Manifest, ManifestError>> = OnceLock::new();
static PIAGENT_MANIFEST: OnceLock<Result<Manifest, ManifestError>> = OnceLock::new();
static DSH_MANIFEST: OnceLock<Result<Manifest, ManifestError>> = OnceLock::new();
static CURSOR_MANIFEST: OnceLock<Result<Manifest, ManifestError>> = OnceLock::new();
static COPILOT_MANIFEST: OnceLock<Result<Manifest, ManifestError>> = OnceLock::new();
static OMP_MANIFEST: OnceLock<Result<Manifest, ManifestError>> = OnceLock::new();

/// Returns the cached compiled bundled manifest for `app`.
pub fn bundled_manifest(app: AgentApp) -> Result<&'static Manifest, &'static ManifestError> {
    let cell = match app {
        AgentApp::Codex => CODEX_MANIFEST.get_or_init(|| parse_manifest(CODEX_MANIFEST_TOML)),
        AgentApp::ClaudeCode => CLAUDE_MANIFEST.get_or_init(|| parse_manifest(CLAUDE_MANIFEST_TOML)),
        AgentApp::Antigravity => {
            ANTIGRAVITY_MANIFEST.get_or_init(|| parse_manifest(ANTIGRAVITY_MANIFEST_TOML))
        }
        AgentApp::OpenCode => {
            OPENCODE_MANIFEST.get_or_init(|| parse_manifest(OPENCODE_MANIFEST_TOML))
        }
        AgentApp::PiAgent => {
            PIAGENT_MANIFEST.get_or_init(|| parse_manifest(PIAGENT_MANIFEST_TOML))
        }
        AgentApp::Dsh => DSH_MANIFEST.get_or_init(|| parse_manifest(DSH_MANIFEST_TOML)),
        AgentApp::Cursor => CURSOR_MANIFEST.get_or_init(|| parse_manifest(CURSOR_MANIFEST_TOML)),
        AgentApp::Copilot => {
            COPILOT_MANIFEST.get_or_init(|| parse_manifest(COPILOT_MANIFEST_TOML))
        }
        AgentApp::Omp => OMP_MANIFEST.get_or_init(|| parse_manifest(OMP_MANIFEST_TOML)),
    };
    cell.as_ref()
}

/// Classifies `input` for `app` using its cached bundled manifest.
pub fn detect(
    app: AgentApp,
    input: ManifestInput<'_>,
) -> Result<ManifestResult, &'static ManifestError> {
    Ok(bundled_manifest(app)?.evaluate(input))
}

/// Classifies `input` for `app` returning `(screen_only, full, preprocessed_screen)`.
pub fn detect_screen_and_full(
    app: AgentApp,
    input: ManifestInput<'_>,
) -> Result<(ManifestResult, ManifestResult, PreprocessedScreen), &'static ManifestError> {
    Ok(bundled_manifest(app)?.evaluate_screen_and_full(input))
}

/// Classifies a pre-stripped `PreprocessedScreen` for `app` returning `(screen_only, full)`.
pub fn detect_preprocessed(
    app: AgentApp,
    screen: &PreprocessedScreen,
    osc_title: &str,
    osc_progress: &str,
) -> Result<(ManifestResult, ManifestResult), &'static ManifestError> {
    Ok(bundled_manifest(app)?.evaluate_preprocessed(screen, osc_title, osc_progress))
}
