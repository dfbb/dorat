use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::PtySpawnOpts;

/// Coarse shell family used to select non-invasive history & CWD integration hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Zsh,
    PowerShell,
    Other,
}

fn split_normalized_path_segments(raw: &str, is_windows: bool) -> (bool, Vec<String>) {
    let normalized = if is_windows {
        raw.replace('\\', "/")
    } else {
        raw.to_string()
    };
    let is_abs = normalized.starts_with('/')
        || (is_windows
            && normalized.len() >= 2
            && normalized.as_bytes()[0].is_ascii_alphabetic()
            && normalized.as_bytes()[1] == b':');
    let mut segs: Vec<String> = Vec::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            let is_drive_root = is_windows && segs.len() == 1 && segs[0].ends_with(':');
            if !is_drive_root && !segs.is_empty() {
                segs.pop();
            }
            continue;
        }
        segs.push(if is_windows {
            part.to_ascii_lowercase()
        } else {
            part.to_string()
        });
    }
    (is_abs, segs)
}

fn canonicalize_existing_prefix(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = fs::canonicalize(path) {
        return Some(canon);
    }
    let mut missing_tail = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            missing_tail.push(name.to_os_string());
        }
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut canon) = fs::canonicalize(parent) {
            for seg in missing_tail.into_iter().rev() {
                canon.push(seg);
            }
            return Some(canon);
        }
        cur = parent;
    }
    None
}

fn is_path_inside_dir(candidate: &Path, dir: &Path, is_windows: bool) -> bool {
    if candidate.as_os_str().is_empty() || dir.as_os_str().is_empty() {
        return false;
    }
    if candidate.starts_with(dir) {
        return true;
    }
    let cand_str = candidate.to_string_lossy();
    let dir_str = dir.to_string_lossy();
    let (cand_abs, cand_segs) = split_normalized_path_segments(&cand_str, is_windows);
    let (dir_abs, dir_segs) = split_normalized_path_segments(&dir_str, is_windows);
    if cand_abs == dir_abs && !dir_segs.is_empty() && cand_segs.starts_with(&dir_segs) {
        return true;
    }
    if let Ok(canon_dir) = fs::canonicalize(dir)
        && let Some(canon_cand) = canonicalize_existing_prefix(candidate)
        && canon_cand.starts_with(&canon_dir)
    {
        return true;
    }
    false
}

/// Pure, testable helper for resolving the host user's native shell history file path
/// while rejecting any path inside `dorat_history_dir` (preventing feedback loops when
/// `HISTFILE` or `ZDOTDIR` is inherited from an existing Dorat shell).
pub fn resolve_user_shell_history_path_with_env(
    shell_kind: ShellKind,
    dorat_history_dir: &Path,
    histfile: Option<&str>,
    zdotdir: Option<&str>,
    home: Option<&str>,
    appdata: Option<&str>,
    is_windows: bool,
) -> Option<PathBuf> {
    fn clean_env(val: Option<&str>) -> Option<&str> {
        val.map(str::trim).filter(|s| !s.is_empty())
    }

    match shell_kind {
        ShellKind::Zsh => {
            if let Some(hf) = clean_env(histfile) {
                let candidate = PathBuf::from(hf);
                if !is_path_inside_dir(&candidate, dorat_history_dir, is_windows) {
                    return Some(candidate);
                }
            }
            let base = clean_env(zdotdir)
                .filter(|z| !is_path_inside_dir(Path::new(z), dorat_history_dir, is_windows))
                .or_else(|| clean_env(home))?;
            let path = PathBuf::from(base).join(".zsh_history");
            (!is_path_inside_dir(&path, dorat_history_dir, is_windows)).then_some(path)
        }
        ShellKind::Bash => {
            if let Some(hf) = clean_env(histfile) {
                let candidate = PathBuf::from(hf);
                if !is_path_inside_dir(&candidate, dorat_history_dir, is_windows) {
                    return Some(candidate);
                }
            }
            let base = clean_env(home)?;
            let path = PathBuf::from(base).join(".bash_history");
            (!is_path_inside_dir(&path, dorat_history_dir, is_windows)).then_some(path)
        }
        ShellKind::PowerShell => {
            let path = if is_windows {
                let base = clean_env(appdata)?;
                if cfg!(windows) {
                    PathBuf::from(base)
                        .join("Microsoft")
                        .join("Windows")
                        .join("PowerShell")
                        .join("PSReadLine")
                        .join("ConsoleHost_history.txt")
                } else {
                    let trimmed = base.trim_end_matches(['\\', '/']);
                    PathBuf::from(format!(
                        "{trimmed}\\Microsoft\\Windows\\PowerShell\\PSReadLine\\ConsoleHost_history.txt"
                    ))
                }
            } else {
                let base = clean_env(home)?;
                PathBuf::from(base)
                    .join(".local")
                    .join("share")
                    .join("powershell")
                    .join("PSReadLine")
                    .join("ConsoleHost_history.txt")
            };
            (!is_path_inside_dir(&path, dorat_history_dir, is_windows)).then_some(path)
        }
        ShellKind::Other => None,
    }
}

/// Resolves the host user's native shell history file path for `shell_kind` using the
/// current process environment, ignoring any `HISTFILE`/`ZDOTDIR` located inside
/// `dorat_history_dir`.
pub fn resolve_user_shell_history_path(
    shell_kind: ShellKind,
    dorat_history_dir: &Path,
) -> Option<PathBuf> {
    let histfile = std::env::var("HISTFILE").ok();
    let zdotdir = std::env::var("ZDOTDIR").ok();
    let home = std::env::var("HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("USERPROFILE").ok());
    let appdata = std::env::var("APPDATA").ok();
    resolve_user_shell_history_path_with_env(
        shell_kind,
        dorat_history_dir,
        histfile.as_deref(),
        zdotdir.as_deref(),
        home.as_deref(),
        appdata.as_deref(),
        cfg!(windows),
    )
}

/// Detects the shell family from an executable path or `argv[0]` string.
///
/// Handles both POSIX (`/`) and Windows (`\`) path separators on any host OS,
/// strips a leading login-shell `-`, and strips an optional `.exe` suffix.
pub fn detect_shell_kind(shell: &str) -> ShellKind {
    let trimmed = shell.trim();
    if trimmed.is_empty() {
        return ShellKind::Other;
    }
    let basename = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let basename = basename.strip_prefix('-').unwrap_or(basename);
    let lower = basename.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    match stem {
        "bash" | "rbash" => ShellKind::Bash,
        "zsh" => ShellKind::Zsh,
        "pwsh" | "pwsh-preview" | "powershell" => ShellKind::PowerShell,
        _ => ShellKind::Other,
    }
}

/// Splits a Windows shell command-line specification into `(executable, args)`
/// without corrupting quoting.
///
/// Examples:
/// - `"pwsh.exe -NoLogo"` -> `("pwsh.exe", vec!["-NoLogo"])`
/// - `"\"C:\\Program Files\\PowerShell\\7\\pwsh.exe\" -NoLogo"`
///   -> `("C:\\Program Files\\PowerShell\\7\\pwsh.exe", vec!["-NoLogo"])`
/// - `"C:\\Program Files\\PowerShell\\7\\pwsh.exe"`
///   -> `("C:\\Program Files\\PowerShell\\7\\pwsh.exe", vec![])`
pub fn split_windows_command_line(spec: &str) -> (String, Vec<String>) {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return (String::new(), Vec::new());
    }

    // 1. Quoted executable (`argv[0]`): backslashes are literal per Win32 CommandLineToArgvW.
    if let Some(after_open) = trimmed.strip_prefix('"') {
        if let Some(close_idx) = after_open.find('"') {
            let exe = after_open[..close_idx].to_string();
            let rest = &after_open[close_idx + 1..];
            return (exe, parse_windows_args(rest));
        }
        return (after_open.to_string(), Vec::new());
    }

    // 2. Single token without spaces/tabs.
    let Some(first_ws) = trimmed.find([' ', '\t']) else {
        return (trimmed.to_string(), Vec::new());
    };

    // 3. Unquoted path with spaces that exists verbatim on disk (e.g. `C:\...\my shell.exe`).
    if Path::new(trimmed).is_file() {
        return (trimmed.to_string(), Vec::new());
    }

    // 4. Check if any whitespace-bounded prefix is an existing file on disk
    //    (matches Win32 CreateProcessW space-splitting behavior for unquoted paths).
    for boundary in whitespace_boundaries(trimmed) {
        let candidate = &trimmed[..boundary];
        if Path::new(candidate).is_file() {
            return (
                candidate.to_string(),
                parse_windows_args(&trimmed[boundary..]),
            );
        }
    }

    // 5. Fallback heuristic when the path does not exist on the current host (e.g. cross-host
    //    tests or configured Windows path): if the first token contains a path separator and
    //    does NOT yet end in a Windows executable extension, scan forward to the first
    //    whitespace/end boundary that ends with `.exe`/`.com`/`.bat`/`.cmd` (without quotes).
    let first_tok = &trimmed[..first_ws];
    if !has_windows_exe_ext(first_tok) && (first_tok.contains('\\') || first_tok.contains('/')) {
        for boundary in whitespace_boundaries(trimmed).chain(std::iter::once(trimmed.len())) {
            let candidate = &trimmed[..boundary];
            if candidate.contains('"') {
                break;
            }
            if has_windows_exe_ext(candidate) {
                return (
                    candidate.to_string(),
                    parse_windows_args(&trimmed[boundary..]),
                );
            }
        }
    }

    // 6. Standard whitespace split for `argv[0]` followed by MSVCRT argument parsing.
    (
        first_tok.to_string(),
        parse_windows_args(&trimmed[first_ws..]),
    )
}

fn whitespace_boundaries(s: &str) -> impl Iterator<Item = usize> + '_ {
    s.char_indices()
        .filter(|&(_, ch)| ch == ' ' || ch == '\t')
        .map(|(idx, _)| idx)
}

fn has_windows_exe_ext(candidate: &str) -> bool {
    let lower = candidate.to_ascii_lowercase();
    lower.ends_with(".exe")
        || lower.ends_with(".com")
        || lower.ends_with(".bat")
        || lower.ends_with(".cmd")
}

/// Parses Win32 `argv[1..]` tokens using standard MSVCRT / `CommandLineToArgvW` quoting rules.
fn parse_windows_args(rest: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut chars = rest.chars().peekable();

    loop {
        while matches!(chars.peek(), Some(' ' | '\t')) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }

        let mut arg = String::new();
        let mut in_quotes = false;
        let mut backslashes = 0usize;

        while let Some(ch) = chars.next() {
            match ch {
                '\\' => {
                    backslashes += 1;
                }
                '"' => {
                    for _ in 0..(backslashes / 2) {
                        arg.push('\\');
                    }
                    if backslashes % 2 == 1 {
                        arg.push('"');
                    } else if in_quotes && chars.peek() == Some(&'"') {
                        arg.push('"');
                        chars.next();
                    } else {
                        in_quotes = !in_quotes;
                    }
                    backslashes = 0;
                }
                ' ' | '\t' if !in_quotes => {
                    for _ in 0..backslashes {
                        arg.push('\\');
                    }
                    backslashes = 0;
                    break;
                }
                other => {
                    for _ in 0..backslashes {
                        arg.push('\\');
                    }
                    backslashes = 0;
                    arg.push(other);
                }
            }
        }
        for _ in 0..backslashes {
            arg.push('\\');
        }
        args.push(arg);
    }

    args
}

/// Quotes a single argument for a Win32 `CreateProcessW` command line using
/// standard MSVCRT / `CommandLineToArgvW` rules.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"')) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            out.push(ch);
            backslashes = 0;
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Pure, testable helper for resolving the default Windows shell in priority order:
/// `pwsh.exe` -> `powershell.exe` -> `%COMSPEC%` -> `"cmd.exe"`.
pub fn resolve_windows_default_shell_with<F>(
    search_dirs: &[PathBuf],
    comspec: Option<&str>,
    mut is_file: F,
) -> String
where
    F: FnMut(&Path) -> bool,
{
    for exe_name in ["pwsh.exe", "powershell.exe"] {
        for dir in search_dirs {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(exe_name);
            if is_file(&candidate) {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }

    comspec
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("cmd.exe")
        .to_string()
}

/// Resolves the default Windows shell in order:
/// `pwsh.exe` -> `powershell.exe` -> `%COMSPEC%` / `"cmd.exe"`.
///
/// Prefers executables found on `PATH` and falls back to standard Windows install
/// directories (`%ProgramFiles%\PowerShell\7`, `%SystemRoot%\System32\WindowsPowerShell\v1.0`).
pub fn resolve_windows_default_shell() -> String {
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if !dir.as_os_str().is_empty() {
                search_dirs.push(dir);
            }
        }
    }
    for env_key in ["ProgramFiles", "ProgramW6432"] {
        if let Some(base) = std::env::var_os(env_key).filter(|v| !v.is_empty()) {
            search_dirs.push(PathBuf::from(base).join("PowerShell").join("7"));
        }
    }
    for env_key in ["SystemRoot", "WINDIR"] {
        if let Some(base) = std::env::var_os(env_key).filter(|v| !v.is_empty()) {
            search_dirs.push(
                PathBuf::from(base)
                    .join("System32")
                    .join("WindowsPowerShell")
                    .join("v1.0"),
            );
        }
    }
    let comspec = std::env::var("COMSPEC").ok();
    resolve_windows_default_shell_with(&search_dirs, comspec.as_deref(), |p| p.is_file())
}

/// Bash prompt hook that flushes history after every command when `$HISTFILE`'s parent
/// directory exists (avoiding errors after `ClearHistoryCache` removes per-tab directories).
///
/// Bash 4+ supports incremental `history -a` even when `$HISTFILE` does not yet
/// exist on disk. macOS ships Apple Bash 3.2, where `history -a` is a silent
/// no-op when `$HISTFILE` was missing or empty at startup, so Bash < 4 falls
/// back to `history -w` against the tab's isolated `HISTFILE`.
pub const BASH_HISTORY_FLUSH_CMD: &str = r#"__dorat_ec=$?; if [ -n "${HISTFILE:-}" ] && [ -d "${HISTFILE%/*}" ]; then if [ "${BASH_VERSINFO[0]:-4}" -ge 4 ]; then history -a; else history -w; fi; fi; if [ "${__dorat_osc133_init:-0}" = "1" ]; then printf '\033]133;D;%s\007' "$__dorat_ec"; fi; __dorat_osc133_init=1; printf '\033]133;A\007'; if [ "${BASH_VERSINFO[0]:-0}" -ge 5 ] || { [ "${BASH_VERSINFO[0]:-0}" -eq 4 ] && [ "${BASH_VERSINFO[1]:-0}" -ge 4 ]; }; then case "${PS0:-}" in *"]133;C"*) ;; *) PS0="${PS0:-}"'\[\033]133;C\007\]' ;; esac; fi"#;

/// Appends the Bash history flush hook to `PROMPT_COMMAND` while preserving any
/// existing commands and avoiding duplicate `history -a` entries.
pub fn merge_bash_prompt_command(existing: Option<&str>) -> String {
    let Some(raw) = existing else {
        return BASH_HISTORY_FLUSH_CMD.to_string();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return BASH_HISTORY_FLUSH_CMD.to_string();
    }
    if prompt_command_has_history_append(trimmed) {
        return raw.to_string();
    }

    let base = trimmed.trim_end_matches([';', ' ', '\t']);
    if base.is_empty() {
        return BASH_HISTORY_FLUSH_CMD.to_string();
    }

    // If the final line contains a `#` comment, use a newline separator so the
    // history flush hook is not swallowed by the comment.
    let last_line = base.rsplit('\n').next().unwrap_or(base);
    if last_line.contains('#') {
        format!("{base}\n{BASH_HISTORY_FLUSH_CMD}")
    } else {
        format!("{base}; {BASH_HISTORY_FLUSH_CMD}")
    }
}

fn prompt_command_has_history_append(cmd: &str) -> bool {
    if cmd.contains(BASH_HISTORY_FLUSH_CMD) {
        return true;
    }
    for line in cmd.lines() {
        for semi_part in line.split(';') {
            for and_part in semi_part.split("&&") {
                for seg in and_part.split("||") {
                    let mut toks = seg
                        .split_ascii_whitespace()
                        .skip_while(|t| matches!(*t, "then" | "else" | "do"));
                    if toks.next() == Some("history") && toks.next() == Some("-a") {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Escapes a string for embedding inside a PowerShell single-quoted literal `'...'`.
///
/// Doubles ASCII `'` as well as Unicode smart single-quote characters that the
/// PowerShell lexer also treats as single-quote delimiters.
pub fn escape_powershell_single_quoted(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => {
                out.push(ch);
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

/// Encodes a local Windows drive path (e.g. `C:\Users\me\literal%20dir\a b\c#d`)
/// into a canonical RFC 3986 percent-encoded `file:///C:/...` URI matching the
/// per-segment `[System.Uri]::EscapeDataString` logic emitted by the PowerShell
/// OSC 7 prompt wrapper.
pub fn encode_windows_path_to_osc7_uri(path: &str) -> Option<String> {
    let stripped = path.strip_prefix(r"\\?\").unwrap_or(path);
    let bytes = stripped.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    let drive = &stripped[..2];
    let rest = &stripped[2..];

    let mut uri = String::with_capacity(stripped.len() + 16);
    uri.push_str("file:///");
    uri.push_str(drive);
    uri.push('/');

    let mut first = true;
    for seg in rest.split(['\\', '/']).filter(|s| !s.is_empty()) {
        if !first {
            uri.push('/');
        }
        first = false;
        percent_encode_rfc3986_segment(seg, &mut uri);
    }
    Some(uri)
}

fn percent_encode_rfc3986_segment(seg: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in seg.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
}

/// Returns `true` when PowerShell arguments already include an explicit
/// command, script file, encoded command, or non-interactive query flag
/// (`-Command`/`-c`, `-File`/`-f`, `-EncodedCommand`/`-e`/`-ec`,
/// `-CommandWithArgs`/`-cwa`, `-Version`/`-v`, `-Help`/`-h`/`-?`, or `-`).
pub fn powershell_has_explicit_command_or_file(args: &[String]) -> bool {
    for arg in args {
        let trimmed = arg.trim();
        if trimmed == "-" {
            return true;
        }
        let Some(after_prefix) = trimmed
            .strip_prefix('-')
            .or_else(|| trimmed.strip_prefix('/'))
        else {
            continue;
        };
        let flag = after_prefix
            .split(':')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if flag.is_empty() {
            continue;
        }
        if flag == "?"
            || flag == "c"
            || flag == "cwa"
            || flag == "f"
            || flag == "e"
            || flag == "ec"
            || flag == "v"
            || flag == "h"
            || (flag.len() >= 3 && "command".starts_with(&flag))
            || (flag.len() >= 8 && "commandwithargs".starts_with(&flag))
            || "file".starts_with(&flag)
            || (flag.len() >= 3 && "encodedcommand".starts_with(&flag))
            || (flag.len() >= 3 && "version".starts_with(&flag))
            || (flag.len() >= 2 && "help".starts_with(&flag))
        {
            return true;
        }
    }
    false
}

fn powershell_has_noexit_flag(args: &[String]) -> bool {
    args.iter().any(|arg| {
        let trimmed = arg.trim();
        let Some(after_prefix) = trimmed
            .strip_prefix('-')
            .or_else(|| trimmed.strip_prefix('/'))
        else {
            return false;
        };
        let flag = after_prefix
            .split(':')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        flag.len() >= 3 && "noexit".starts_with(&flag)
    })
}

/// Builds the in-memory PowerShell initialization script passed to `-NoExit -Command`.
///
/// - Never touches `$PROFILE`.
/// - Uses zero double quotes (`"`) and zero PowerShell 7-only `` `e `` escapes so it
///   executes identically on both Windows PowerShell 5.1 and PowerShell 7+.
/// - When `history_file` is `Some` and `history_max_entries > 0`, configures PSReadLine
///   via `Get-Command Set-PSReadLineOption -ErrorAction Ignore`.
/// - Wraps `global:prompt` to invoke any existing `prompt` function first (preserving `$?`)
///   and emit a per-segment RFC 3986 URI-escaped OSC 7 sequence for filesystem paths.
pub fn build_powershell_init_script(
    history_file: Option<&Path>,
    history_max_entries: usize,
) -> String {
    let mut script = String::new();

    if let Some(path) = history_file
        && history_max_entries > 0
    {
        let raw_path = path.to_string_lossy();
        if !raw_path.is_empty() && !raw_path.chars().any(|c| matches!(c, '\0' | '\r' | '\n')) {
            let escaped = escape_powershell_single_quoted(&raw_path);
            script.push_str(
                "try { if (Get-Command Set-PSReadLineOption -ErrorAction Ignore) { Set-PSReadLineOption -HistorySavePath '",
            );
            script.push_str(&escaped);
            script.push_str("' -MaximumHistoryCount ");
            script.push_str(&history_max_entries.to_string());
            script.push_str(" } } catch {}; ");
        }
    }

    // Wrap global:prompt while preserving any existing user/$PROFILE prompt function.
    // Uses per-segment [System.Uri]::EscapeDataString so literal `%20`, spaces, `#`, `?`,
    // and non-ASCII directory names round-trip losslessly through OSC 7 percent-decoding.
    script.push_str(
        "$__dorat_c = Get-Command prompt -CommandType Function -ErrorAction Ignore; \
         $global:__dorat_orig_prompt = if ($__dorat_c) { $__dorat_c.ScriptBlock } else { $null }; \
         function global:prompt { \
           $__dorat_out = if ($global:__dorat_orig_prompt) { & $global:__dorat_orig_prompt } else { 'PS ' + $executionContext.SessionState.Path.CurrentLocation + '> ' }; \
           $__dorat_loc = $executionContext.SessionState.Path.CurrentLocation; \
           if ($__dorat_loc -and $__dorat_loc.Provider -and $__dorat_loc.Provider.Name -eq 'FileSystem') { \
             $__dorat_p = $__dorat_loc.ProviderPath; \
             if ($__dorat_p -and $__dorat_p.StartsWith('\\\\?\\')) { $__dorat_p = $__dorat_p.Substring(4) }; \
             if ($__dorat_p -and $__dorat_p.Length -ge 2 -and $__dorat_p[1] -eq ':') { \
               $__dorat_segs = @($__dorat_p.Substring(2) -split '[\\\\/]' | Where-Object { $_ -ne '' } | ForEach-Object { [System.Uri]::EscapeDataString($_) }); \
               $__dorat_uri = 'file:///' + $__dorat_p.Substring(0, 2) + '/' + ($__dorat_segs -join '/'); \
               [Console]::Write(('{0}]7;{1}{2}' -f [char]27, $__dorat_uri, [char]7)) \
             } \
           }; \
           [Console]::Write(('{0}]133;A{1}' -f [char]27, [char]7)); \
           $__dorat_out \
         }",
    );

    script
}

/// Applies PowerShell `-NoExit -Command` integration to `args` when `exe` is PowerShell
/// and no explicit command/file argument is already present.
///
/// Returns `true` if the PowerShell hook was appended.
pub fn apply_powershell_args_integration(
    exe: &str,
    args: &mut Vec<String>,
    history_file: Option<&Path>,
    history_max_entries: usize,
) -> bool {
    if detect_shell_kind(exe) != ShellKind::PowerShell {
        return false;
    }
    if powershell_has_explicit_command_or_file(args) {
        return false;
    }
    if !powershell_has_noexit_flag(args) {
        args.push("-NoExit".to_string());
    }
    args.push("-Command".to_string());
    args.push(build_powershell_init_script(
        history_file,
        history_max_entries,
    ));
    true
}

/// Applies POSIX shell environment integration (`DORAT_TAB_ID`, Bash/Zsh `HISTFILE`,
/// size limits, and Bash `PROMPT_COMMAND` `history -a` append) directly to `env`.
pub fn apply_posix_shell_integration(
    shell: &str,
    opts: &PtySpawnOpts,
    env: &mut BTreeMap<OsString, OsString>,
) {
    if let Some(tab_id) = opts.tab_id.as_deref().filter(|s| !s.is_empty()) {
        env.insert(OsString::from("DORAT_TAB_ID"), OsString::from(tab_id));
    }

    let Some(history_file) = opts.history_file.as_deref() else {
        return;
    };
    if opts.history_max_entries == 0 || history_file.as_os_str().is_empty() {
        return;
    }

    let max_entries = opts.history_max_entries.to_string();
    match detect_shell_kind(shell) {
        ShellKind::Bash => {
            env.insert(
                OsString::from("HISTFILE"),
                history_file.as_os_str().to_os_string(),
            );
            env.insert(
                OsString::from("DORAT_HISTFILE"),
                history_file.as_os_str().to_os_string(),
            );
            env.insert(OsString::from("HISTSIZE"), OsString::from(&max_entries));
            env.insert(
                OsString::from("HISTFILESIZE"),
                OsString::from(&max_entries),
            );
            env.insert(
                OsString::from("DORAT_HISTSIZE"),
                OsString::from(&max_entries),
            );
            let existing = env
                .get(OsStr::new("PROMPT_COMMAND"))
                .map(|v| v.to_string_lossy().into_owned());
            let merged = merge_bash_prompt_command(existing.as_deref());
            env.insert(OsString::from("PROMPT_COMMAND"), OsString::from(merged));
        }
        ShellKind::Zsh => {
            env.insert(
                OsString::from("HISTFILE"),
                history_file.as_os_str().to_os_string(),
            );
            env.insert(
                OsString::from("DORAT_HISTFILE"),
                history_file.as_os_str().to_os_string(),
            );
            env.insert(OsString::from("SAVEHIST"), OsString::from(&max_entries));
            env.insert(OsString::from("HISTSIZE"), OsString::from(&max_entries));
            env.insert(
                OsString::from("DORAT_HISTSIZE"),
                OsString::from(&max_entries),
            );
            env.insert(OsString::from("SHELL_SESSIONS_DISABLE"), OsString::from("1"));
        }
        ShellKind::PowerShell | ShellKind::Other => {}
    }
}

const ZSH_SHIM_ZSHENV: &str = r#"# dorat per-tab history bootstrap (.zshenv)
if [[ "${DORAT_HAD_ZDOTDIR:-0}" == "1" ]]; then
  export ZDOTDIR="$DORAT_ORIG_ZDOTDIR"
else
  unset ZDOTDIR
fi
if [[ -r "${ZDOTDIR:-$HOME}/.zshenv" ]]; then
  source "${ZDOTDIR:-$HOME}/.zshenv"
fi
if [[ -o interactive && -n "${DORAT_ZDOTDIR:-}" ]]; then
  if (( $+parameters[ZDOTDIR] )); then
    DORAT_ORIG_ZDOTDIR="$ZDOTDIR"
    DORAT_HAD_ZDOTDIR=1
  else
    unset DORAT_ORIG_ZDOTDIR
    DORAT_HAD_ZDOTDIR=0
  fi
  ZDOTDIR="$DORAT_ZDOTDIR"
else
  unset DORAT_ZDOTDIR DORAT_ORIG_ZDOTDIR DORAT_HAD_ZDOTDIR
fi
"#;

const ZSH_SHIM_ZPROFILE: &str = r#"# dorat per-tab history bootstrap (.zprofile)
if [[ "${DORAT_HAD_ZDOTDIR:-0}" == "1" ]]; then
  export ZDOTDIR="$DORAT_ORIG_ZDOTDIR"
else
  unset ZDOTDIR
fi
if [[ -r "${ZDOTDIR:-$HOME}/.zprofile" ]]; then
  source "${ZDOTDIR:-$HOME}/.zprofile"
fi
if [[ -o interactive && -n "${DORAT_ZDOTDIR:-}" ]]; then
  if (( $+parameters[ZDOTDIR] )); then
    DORAT_ORIG_ZDOTDIR="$ZDOTDIR"
    DORAT_HAD_ZDOTDIR=1
  else
    unset DORAT_ORIG_ZDOTDIR
    DORAT_HAD_ZDOTDIR=0
  fi
  ZDOTDIR="$DORAT_ZDOTDIR"
else
  unset DORAT_ZDOTDIR DORAT_ORIG_ZDOTDIR DORAT_HAD_ZDOTDIR
fi
"#;

const ZSH_SHIM_ZSHRC: &str = r#"# dorat per-tab history bootstrap (.zshrc)
if [[ "${DORAT_HAD_ZDOTDIR:-0}" == "1" ]]; then
  export ZDOTDIR="$DORAT_ORIG_ZDOTDIR"
else
  unset ZDOTDIR
fi
if [[ -n "${DORAT_HISTFILE:-}" && -d "${DORAT_HISTFILE:h}" ]]; then
  HISTFILE="$DORAT_HISTFILE"
  HISTSIZE="${DORAT_HISTSIZE:-2000}"
  SAVEHIST="${DORAT_HISTSIZE:-2000}"
fi
if [[ -r "${ZDOTDIR:-$HOME}/.zshrc" ]]; then
  source "${ZDOTDIR:-$HOME}/.zshrc"
fi
if [[ -n "${DORAT_HISTFILE:-}" && -d "${DORAT_HISTFILE:h}" ]]; then
  HISTFILE="$DORAT_HISTFILE"
  HISTSIZE="${DORAT_HISTSIZE:-2000}"
  SAVEHIST="${DORAT_HISTSIZE:-2000}"
  __dorat_had_ext_hist=0
  if [[ -o extended_history ]]; then
    __dorat_had_ext_hist=1
  fi
  unsetopt SHARE_HISTORY 2>/dev/null
  setopt APPEND_HISTORY INC_APPEND_HISTORY
  if [[ "$__dorat_had_ext_hist" == "1" ]]; then
    setopt EXTENDED_HISTORY
  fi
  unset __dorat_had_ext_hist
fi
if [[ -o login && -n "${DORAT_ZDOTDIR:-}" ]]; then
  if (( $+parameters[ZDOTDIR] )); then
    DORAT_ORIG_ZDOTDIR="$ZDOTDIR"
    DORAT_HAD_ZDOTDIR=1
  else
    unset DORAT_ORIG_ZDOTDIR
    DORAT_HAD_ZDOTDIR=0
  fi
  ZDOTDIR="$DORAT_ZDOTDIR"
else
  unset DORAT_ZDOTDIR DORAT_ORIG_ZDOTDIR DORAT_HAD_ZDOTDIR
fi
__dorat_osc133_cmd_running=0
__dorat_osc133_precmd() {
  local __dorat_ec=$?
  if [[ "$__dorat_osc133_cmd_running" == "1" ]]; then
    printf '\e]133;D;%s\a' "$__dorat_ec"
    __dorat_osc133_cmd_running=0
  fi
  printf '\e]133;A\a'
}
__dorat_osc133_preexec() {
  __dorat_osc133_cmd_running=1
  printf '\e]133;C\a'
}
if [[ -z "${precmd_functions[(r)__dorat_osc133_precmd]:-}" ]]; then
  precmd_functions+=(__dorat_osc133_precmd)
fi
if [[ -z "${preexec_functions[(r)__dorat_osc133_preexec]:-}" ]]; then
  preexec_functions+=(__dorat_osc133_preexec)
fi
"#;

const ZSH_SHIM_ZLOGIN: &str = r#"# dorat per-tab history bootstrap (.zlogin)
if [[ "${DORAT_HAD_ZDOTDIR:-0}" == "1" ]]; then
  export ZDOTDIR="$DORAT_ORIG_ZDOTDIR"
else
  unset ZDOTDIR
fi
if [[ -r "${ZDOTDIR:-$HOME}/.zlogin" ]]; then
  source "${ZDOTDIR:-$HOME}/.zlogin"
fi
if [[ -n "${DORAT_HISTFILE:-}" && -d "${DORAT_HISTFILE:h}" ]]; then
  HISTFILE="$DORAT_HISTFILE"
  HISTSIZE="${DORAT_HISTSIZE:-2000}"
  SAVEHIST="${DORAT_HISTSIZE:-2000}"
  __dorat_had_ext_hist=0
  if [[ -o extended_history ]]; then
    __dorat_had_ext_hist=1
  fi
  unsetopt SHARE_HISTORY 2>/dev/null
  setopt APPEND_HISTORY INC_APPEND_HISTORY
  if [[ "$__dorat_had_ext_hist" == "1" ]]; then
    setopt EXTENDED_HISTORY
  fi
  unset __dorat_had_ext_hist
fi
unset DORAT_ZDOTDIR DORAT_ORIG_ZDOTDIR DORAT_HAD_ZDOTDIR
"#;

/// Returns `true` when zsh arguments include `-c` (explicit command), `-f` / `--no-rcs`
/// (skip rc files), or `--version` / `--help`.
pub fn zsh_has_explicit_command_or_no_rcs(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--no-rcs" || arg == "--version" || arg == "--help" {
            return true;
        }
        if let Some(short) = arg.strip_prefix('-')
            && !short.starts_with('-')
            && !short.is_empty()
            && short.chars().any(|c| matches!(c, 'c' | 'f'))
        {
            return true;
        }
    }
    false
}

fn write_shim_file_if_changed(path: &Path, content: &str) -> io::Result<()> {
    let needs_write = match fs::read_to_string(path) {
        Ok(existing) => existing != content,
        Err(_) => true,
    };
    if needs_write {
        fs::write(path, content)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Writes the per-tab Zsh `ZDOTDIR` bootstrap shim next to `history_file` so that
/// macOS `/etc/zshrc` (which unconditionally overwrites `HISTFILE=${ZDOTDIR:-$HOME}/.zsh_history`)
/// and user `~/.zshrc` / Oh My Zsh `SHARE_HISTORY` settings cannot defeat per-tab history
/// isolation or crash-safe incremental persistence (`INC_APPEND_HISTORY`).
pub fn write_zsh_zdotdir_shim(history_file: &Path) -> io::Result<PathBuf> {
    let tab_dir = history_file.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "history_file has no parent directory for .zdotdir shim",
        )
    })?;
    let zdotdir = tab_dir.join(".zdotdir");
    fs::create_dir_all(&zdotdir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&zdotdir, fs::Permissions::from_mode(0o700));
    }
    write_shim_file_if_changed(&zdotdir.join(".zshenv"), ZSH_SHIM_ZSHENV)?;
    write_shim_file_if_changed(&zdotdir.join(".zprofile"), ZSH_SHIM_ZPROFILE)?;
    write_shim_file_if_changed(&zdotdir.join(".zshrc"), ZSH_SHIM_ZSHRC)?;
    write_shim_file_if_changed(&zdotdir.join(".zlogin"), ZSH_SHIM_ZLOGIN)?;
    Ok(zdotdir)
}

/// Applies the Zsh `ZDOTDIR` shim to `env` for interactive Zsh shells when per-tab history
/// is enabled. Silently falls back to plain env variables if creating `.zdotdir` fails.
pub fn apply_zsh_zdotdir_shim(
    shell: &str,
    opts: &PtySpawnOpts,
    env: &mut BTreeMap<OsString, OsString>,
) {
    if detect_shell_kind(shell) != ShellKind::Zsh {
        return;
    }
    if opts.history_max_entries == 0 || zsh_has_explicit_command_or_no_rcs(&opts.args) {
        return;
    }
    let Some(history_file) = opts.history_file.as_deref() else {
        return;
    };
    if history_file.as_os_str().is_empty() {
        return;
    }
    let Ok(zdotdir) = write_zsh_zdotdir_shim(history_file) else {
        return;
    };

    let existing_zdotdir = env.get(OsStr::new("ZDOTDIR")).cloned();
    if let Some(orig) = existing_zdotdir
        && !orig.is_empty()
        && orig != zdotdir.as_os_str()
    {
        env.insert(OsString::from("DORAT_ORIG_ZDOTDIR"), orig);
        env.insert(OsString::from("DORAT_HAD_ZDOTDIR"), OsString::from("1"));
    } else {
        env.remove(OsStr::new("DORAT_ORIG_ZDOTDIR"));
        env.insert(OsString::from("DORAT_HAD_ZDOTDIR"), OsString::from("0"));
    }
    env.insert(
        OsString::from("DORAT_ZDOTDIR"),
        zdotdir.as_os_str().to_os_string(),
    );
    env.insert(
        OsString::from("ZDOTDIR"),
        zdotdir.as_os_str().to_os_string(),
    );
}

/// Unified shell history & CWD integration entry point for both POSIX shells (env)
/// and Windows PowerShell (args + `DORAT_TAB_ID` env).
pub fn apply_shell_history_integration(
    shell: &str,
    opts: &PtySpawnOpts,
    args: &mut Vec<String>,
    env: &mut BTreeMap<OsString, OsString>,
) {
    apply_posix_shell_integration(shell, opts, env);
    apply_powershell_args_integration(
        shell,
        args,
        opts.history_file.as_deref(),
        opts.history_max_entries,
    );
}

/// Builds a full Windows `CreateProcessW` command line string (and returns the resolved
/// executable token) using `default_shell_fn` when `opts.shell` is empty or `None`.
pub fn build_windows_command_line_with<F>(opts: &PtySpawnOpts, default_shell_fn: F) -> (String, String)
where
    F: FnOnce() -> String,
{
    let shell_spec = opts
        .shell
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(default_shell_fn);

    let (exe, mut args) = split_windows_command_line(&shell_spec);
    args.extend(opts.args.iter().cloned());

    apply_powershell_args_integration(
        &exe,
        &mut args,
        opts.history_file.as_deref(),
        opts.history_max_entries,
    );

    let mut cmd = quote_windows_arg(&exe);
    for arg in &args {
        cmd.push(' ');
        cmd.push_str(&quote_windows_arg(arg));
    }
    (cmd, exe)
}

/// Builds a full Windows `CreateProcessW` command line string using
/// [`resolve_windows_default_shell`] when `opts.shell` is absent.
pub fn build_windows_command_line(opts: &PtySpawnOpts) -> String {
    build_windows_command_line_with(opts, resolve_windows_default_shell).0
}

/// Same as [`build_windows_command_line`], also returning the resolved executable path/name.
pub fn build_windows_command_line_with_exe(opts: &PtySpawnOpts) -> (String, String) {
    build_windows_command_line_with(opts, resolve_windows_default_shell)
}
