use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use dorat_core::history_format::{compact_shell_history, is_safe_tab_id};
use dorat_core::workspace::TabId;
use dorat_pty::shell_hook::{ShellKind, detect_shell_kind, resolve_user_shell_history_path};

const HISTORY_WATERMARK_FILE: &str = ".history_watermark";
const MAX_USER_HISTORY_SEED_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) struct ShellHistorySync {
    history_dir: PathBuf,
    user_history_sync: bool,
    user_history_override: Option<PathBuf>,
    history_sync_lock: Mutex<()>,
    cleared_watermarks: Mutex<HashMap<TabId, (usize, Vec<u8>)>>,
}

impl ShellHistorySync {
    pub(crate) fn new(
        history_dir: PathBuf,
        user_history_sync: bool,
        user_history_override: Option<PathBuf>,
    ) -> Self {
        Self {
            history_dir,
            user_history_sync,
            user_history_override,
            history_sync_lock: Mutex::new(()),
            cleared_watermarks: Mutex::new(HashMap::new()),
        }
    }

    fn is_user_history_sync_active(&self) -> bool {
        self.user_history_sync || self.user_history_override.is_some()
    }

    fn resolve_target_user_history_path(
        &self,
        shell_override: Option<&str>,
        cfg_shell: Option<&str>,
    ) -> Option<PathBuf> {
        if let Some(ref override_path) = self.user_history_override {
            return Some(override_path.clone());
        }
        if !self.user_history_sync {
            return None;
        }
        let kind = resolve_effective_shell_kind(shell_override, cfg_shell);
        resolve_user_shell_history_path(kind, &self.history_dir)
    }

    pub(crate) fn prepare_for_spawn(
        &self,
        tab_id: &str,
        tab_dir: &Path,
        shell_override: Option<&str>,
        cfg_shell: Option<&str>,
        source_tab_id: Option<&str>,
        shell_max_entries: usize,
    ) -> PathBuf {
        let _guard = self
            .history_sync_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let hist_path = tab_dir.join("shell_history");
        let sync_active = self.is_user_history_sync_active();

        if hist_path.exists() {
            // Existing tab history (RestartTab / Dormant wake): flush post-watermark delta FIRST,
            // compact in place, preserve 0o600, then re-anchor watermark to compacted bytes.
            self.flush_tab_shell_history_to_user_locked(tab_id, shell_override, cfg_shell);
            if let Err(e) = compact_shell_history(&hist_path, shell_max_entries) {
                tracing::warn!(
                    tab_id = %tab_id,
                    path = %hist_path.display(),
                    error = %e,
                    "failed to compact shell_history before PTY spawn"
                );
            }
            set_private_file_permissions(&hist_path);
            if (sync_active || tab_dir.join(HISTORY_WATERMARK_FILE).exists())
                && let Ok(raw) = fs::read(&hist_path)
            {
                if let Err(e) = write_history_watermark(tab_dir, &raw) {
                    tracing::warn!(
                        tab_id = %tab_id,
                        error = %e,
                        "failed to re-anchor shell history watermark after compaction"
                    );
                } else {
                    self.cleared_watermarks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(tab_id);
                }
            }
            return hist_path;
        }

        // First-time seeding for a new tab's `shell_history`.
        let mut combined: Vec<u8> = Vec::new();
        let mut seeded_from_user = false;
        if let Some(user_hist_path) =
            self.resolve_target_user_history_path(shell_override, cfg_shell)
        {
            let user_tail = read_user_history_tail_raw(&user_hist_path, shell_max_entries);
            if !user_tail.is_empty() {
                combined.extend_from_slice(&user_tail);
                seeded_from_user = true;
            }
        }

        if let Some(src_id) = source_tab_id
            && src_id != tab_id
            && is_safe_tab_id(src_id)
        {
            let src_dir = self.history_dir.join(src_id);
            let src_hist = src_dir.join("shell_history");
            if fs::symlink_metadata(&src_hist).is_ok_and(|m| m.is_file())
                && let Ok(src_raw) = fs::read(&src_hist)
            {
                let src_extra: &[u8] = if seeded_from_user {
                    let src_wm = read_history_watermark(&src_dir).or_else(|| {
                        self.cleared_watermarks
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(src_id)
                            .cloned()
                    });
                    trim_empty_edge_lines(extract_post_watermark_delta(&src_raw, src_wm.as_ref()))
                } else {
                    &src_raw
                };
                if !src_extra.is_empty() {
                    if !combined.is_empty() && !combined.ends_with(b"\n") {
                        combined.push(b'\n');
                    }
                    combined.extend_from_slice(src_extra);
                    if !combined.ends_with(b"\n") {
                        combined.push(b'\n');
                    }
                }
            }
        }

        if !combined.is_empty() {
            if let Err(e) = atomic_write_private_bytes(&hist_path, &combined) {
                tracing::warn!(
                    tab_id = %tab_id,
                    path = %hist_path.display(),
                    error = %e,
                    "failed to seed per-tab shell_history"
                );
            } else {
                if let Err(e) = compact_shell_history(&hist_path, shell_max_entries) {
                    tracing::warn!(
                        tab_id = %tab_id,
                        path = %hist_path.display(),
                        error = %e,
                        "failed to compact seeded shell_history"
                    );
                }
                set_private_file_permissions(&hist_path);
                if sync_active {
                    let final_raw = fs::read(&hist_path).unwrap_or(combined);
                    if let Err(e) = write_history_watermark(tab_dir, &final_raw) {
                        tracing::warn!(
                            tab_id = %tab_id,
                            error = %e,
                            "failed to write initial shell history watermark"
                        );
                    }
                }
            }
        } else if sync_active && let Err(e) = write_history_watermark(tab_dir, b"") {
            tracing::warn!(
                tab_id = %tab_id,
                error = %e,
                "failed to write empty shell history watermark"
            );
        }

        hist_path
    }

    /// Appends any new post-watermark raw bytes from `tab_id`'s `shell_history` to the host
    /// user's resolved shell history file (or `user_history_override`) and atomically advances
    /// `<tab_dir>/.history_watermark` so repeated flushes are strictly idempotent.
    pub(crate) fn flush_tab(
        &self,
        tab_id: &str,
        shell_override: Option<&str>,
        cfg_shell: Option<&str>,
    ) {
        let _guard = self
            .history_sync_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.flush_tab_shell_history_to_user_locked(tab_id, shell_override, cfg_shell);
    }

    fn flush_tab_shell_history_to_user_locked(
        &self,
        tab_id: &str,
        shell_override: Option<&str>,
        cfg_shell: Option<&str>,
    ) {
        if !is_safe_tab_id(tab_id) {
            return;
        }
        let Some(target_path) = self.resolve_target_user_history_path(shell_override, cfg_shell)
        else {
            return;
        };
        let tab_dir = self.history_dir.join(tab_id);
        let hist_path = tab_dir.join("shell_history");
        let Ok(meta) = fs::symlink_metadata(&hist_path) else {
            return;
        };
        if !meta.is_file() {
            return;
        }
        let Ok(raw) = fs::read(&hist_path) else {
            return;
        };
        if raw.is_empty() {
            return;
        }

        let watermark = read_history_watermark(&tab_dir).or_else(|| {
            self.cleared_watermarks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(tab_id)
                .cloned()
        });
        let delta_slice = extract_post_watermark_delta(&raw, watermark.as_ref());
        let delta = trim_empty_edge_lines(delta_slice);
        if delta.is_empty() {
            return;
        }

        if let Err(e) = append_raw_history_delta(&target_path, delta) {
            tracing::warn!(
                tab_id = %tab_id,
                target = %target_path.display(),
                error = %e,
                "failed to append tab shell_history delta to user history"
            );
            return;
        }

        self.cleared_watermarks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                tab_id.to_string(),
                (raw.len(), extract_tail_anchor(&raw).to_vec()),
            );
        if let Err(e) = write_history_watermark(&tab_dir, &raw) {
            tracing::warn!(
                tab_id = %tab_id,
                error = %e,
                "failed to update shell history watermark after flush"
            );
        }
    }

    pub(crate) fn reanchor(&self, tab_ids: &[TabId]) {
        let _guard = self
            .history_sync_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let sync_active = self.is_user_history_sync_active();
        for tid in tab_ids {
            if !is_safe_tab_id(tid) {
                continue;
            }
            let tab_dir = self.history_dir.join(tid);
            let hist_path = tab_dir.join("shell_history");
            if !fs::symlink_metadata(&hist_path).is_ok_and(|m| m.is_file()) {
                continue;
            }
            set_private_file_permissions(&hist_path);
            if (sync_active || tab_dir.join(HISTORY_WATERMARK_FILE).exists())
                && let Ok(raw) = fs::read(&hist_path)
                && let Err(e) = write_history_watermark(&tab_dir, &raw)
            {
                tracing::warn!(
                    tab_id = %tid,
                    error = %e,
                    "failed to re-anchor shell history watermark after shutdown compaction"
                );
            }
        }
    }

    /// Snapshots each live tab's current history watermark in memory BEFORE deleting on-disk
    /// tab directories so any surviving shell that later re-flushes its in-memory seeded
    /// history (e.g. Bash 3.2 `history -w` or Zsh `SAVEHIST`) won't re-append seeded lines.
    pub(crate) fn snapshot_cleared(&self, tab_ids: &HashSet<TabId>) {
        let _sync_guard = self
            .history_sync_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cleared = self
            .cleared_watermarks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for tid in tab_ids {
            if !is_safe_tab_id(tid) {
                continue;
            }
            let tab_dir = self.history_dir.join(tid);
            let hist_path = tab_dir.join("shell_history");
            let snap = fs::read(&hist_path)
                .ok()
                .filter(|b| !b.is_empty())
                .map(|raw| (raw.len(), extract_tail_anchor(&raw).to_vec()))
                .or_else(|| read_history_watermark(&tab_dir));
            if let Some(wm) = snap {
                cleared.insert(tid.clone(), wm);
            }
        }
    }

    pub(crate) fn forget_tab(&self, tab_id: &str) {
        self.cleared_watermarks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tab_id);
    }
}

fn resolve_effective_shell_kind(shell_override: Option<&str>, cfg_shell: Option<&str>) -> ShellKind {
    let raw_shell = shell_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| cfg_shell.map(str::trim).filter(|s| !s.is_empty()))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            #[cfg(windows)]
            {
                dorat_pty::shell_hook::resolve_windows_default_shell()
            }
            #[cfg(not(windows))]
            {
                std::env::var("SHELL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "/bin/sh".to_string())
            }
        });

    #[cfg(windows)]
    let exe = dorat_pty::shell_hook::split_windows_command_line(&raw_shell).0;
    #[cfg(not(windows))]
    let exe = raw_shell;

    detect_shell_kind(&exe)
}

fn set_private_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn atomic_write_private_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dorat-history");

    let pid = std::process::id();
    let base_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);

    let mut created: Option<(PathBuf, fs::File)> = None;
    for attempt in 0u64..32 {
        let suffix = base_ns.wrapping_add(attempt.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let tmp_path = parent.join(format!(".{file_name}.tmp.{pid}.{suffix:016x}"));
        let mut oo = OpenOptions::new();
        oo.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            oo.mode(0o600);
        }
        match oo.open(&tmp_path) {
            Ok(file) => {
                created = Some((tmp_path, file));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }

    let (tmp_path, mut file) = created.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to create unique temporary history file",
        )
    })?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    set_private_file_permissions(&tmp_path);
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    set_private_file_permissions(path);
    Ok(())
}

fn strip_trailing_cr(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

fn extract_tail_anchor(raw: &[u8]) -> &[u8] {
    raw.split(|&b| b == b'\n')
        .rev()
        .map(strip_trailing_cr)
        .find(|line| !line.is_empty())
        .unwrap_or(b"")
}

fn write_history_watermark(tab_dir: &Path, raw_hist: &[u8]) -> io::Result<()> {
    let anchor = extract_tail_anchor(raw_hist);
    let len_str = raw_hist.len().to_string();
    let mut buf = Vec::with_capacity(len_str.len() + 1 + anchor.len());
    buf.extend_from_slice(len_str.as_bytes());
    buf.push(b'\n');
    buf.extend_from_slice(anchor);
    atomic_write_private_bytes(&tab_dir.join(HISTORY_WATERMARK_FILE), &buf)
}

fn read_history_watermark(tab_dir: &Path) -> Option<(usize, Vec<u8>)> {
    let bytes = fs::read(tab_dir.join(HISTORY_WATERMARK_FILE)).ok()?;
    let nl = bytes.iter().position(|&b| b == b'\n')?;
    let offset = std::str::from_utf8(&bytes[..nl])
        .ok()?
        .trim()
        .parse::<usize>()
        .ok()?;
    let anchor = strip_trailing_cr(&bytes[nl + 1..]).to_vec();
    Some((offset, anchor))
}

fn find_bytes_after_last_matching_line<'a>(raw: &'a [u8], anchor: &[u8]) -> Option<&'a [u8]> {
    if anchor.is_empty() {
        return None;
    }
    let mut end = raw.len();
    loop {
        let line_start = raw[..end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|pos| pos + 1)
            .unwrap_or(0);
        let line = strip_trailing_cr(&raw[line_start..end]);
        if line == anchor {
            let after = if end < raw.len() && raw[end] == b'\n' {
                end + 1
            } else {
                end
            };
            return Some(&raw[after..]);
        }
        if line_start == 0 {
            return None;
        }
        end = line_start - 1;
    }
}

fn extract_post_watermark_delta<'a>(
    raw: &'a [u8],
    watermark: Option<&(usize, Vec<u8>)>,
) -> &'a [u8] {
    let Some((offset, tail_anchor)) = watermark else {
        return raw;
    };
    let offset = *offset;
    if raw.len() >= offset && extract_tail_anchor(&raw[..offset]) == tail_anchor.as_slice() {
        return &raw[offset..];
    }
    if tail_anchor.is_empty() {
        return if offset == 0 { raw } else { b"" };
    }
    find_bytes_after_last_matching_line(raw, tail_anchor).unwrap_or(b"")
}

fn trim_empty_edge_lines(mut bytes: &[u8]) -> &[u8] {
    while let Some(pos) = bytes.iter().position(|&b| b == b'\n') {
        let line = strip_trailing_cr(&bytes[..pos]);
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            bytes = &bytes[pos + 1..];
        } else {
            break;
        }
    }
    loop {
        let line_start = bytes
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|pos| pos + 1)
            .unwrap_or(0);
        let line = strip_trailing_cr(&bytes[line_start..]);
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            if line_start == 0 {
                return b"";
            }
            bytes = &bytes[..line_start - 1];
        } else {
            break;
        }
    }
    bytes
}

fn zsh_extended_command_slice(entry: &[u8]) -> Option<&[u8]> {
    let rest = entry.strip_prefix(b": ")?;
    let mut i = 0;
    while i < rest.len() && rest[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i >= rest.len() || rest[i] != b':' {
        return None;
    }
    i += 1;
    let dur_start = i;
    while i < rest.len() && rest[i].is_ascii_digit() {
        i += 1;
    }
    if i == dur_start || i >= rest.len() || rest[i] != b';' {
        return None;
    }
    Some(&rest[i + 1..])
}

fn extract_history_tail_raw(raw: &[u8], max_entries: usize) -> Vec<u8> {
    if raw.is_empty() || max_entries == 0 {
        return Vec::new();
    }
    let body = raw.strip_suffix(b"\n").unwrap_or(raw);
    let lines: Vec<&[u8]> = body.split(|&b| b == b'\n').collect();
    let mut entries: Vec<Vec<u8>> = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            i += 1;
            continue;
        }
        if zsh_extended_command_slice(line).is_some() {
            let mut entry = line.to_vec();
            let mut prev_ended_with_backslash = strip_trailing_cr(line).ends_with(b"\\");
            i += 1;
            while i < lines.len() {
                let next = lines[i];
                if !prev_ended_with_backslash && zsh_extended_command_slice(next).is_some() {
                    break;
                }
                if !prev_ended_with_backslash && next.iter().all(|b| b.is_ascii_whitespace()) {
                    i += 1;
                    continue;
                }
                entry.push(b'\n');
                entry.extend_from_slice(next);
                prev_ended_with_backslash = strip_trailing_cr(next).ends_with(b"\\");
                i += 1;
            }
            entries.push(entry);
        } else {
            entries.push(line.to_vec());
            i += 1;
        }
    }

    let start = entries.len().saturating_sub(max_entries);
    let kept = &entries[start..];
    let total_len: usize = kept.iter().map(|e| e.len() + 1).sum();
    let mut out = Vec::with_capacity(total_len);
    for entry in kept {
        out.extend_from_slice(entry);
        out.push(b'\n');
    }
    out
}

fn read_user_history_tail_raw(path: &Path, max_entries: usize) -> Vec<u8> {
    if max_entries == 0 {
        return Vec::new();
    }
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() == 0 {
        return Vec::new();
    }

    let mut raw = Vec::new();
    let truncated_head = if meta.len() > MAX_USER_HISTORY_SEED_BYTES {
        let start = meta.len() - MAX_USER_HISTORY_SEED_BYTES;
        if file.seek(SeekFrom::Start(start)).is_err() {
            return Vec::new();
        }
        true
    } else {
        false
    };
    if file.read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    let slice: &[u8] = if truncated_head {
        match raw.iter().position(|&b| b == b'\n') {
            Some(pos) => &raw[pos + 1..],
            None => &raw,
        }
    } else {
        &raw
    };
    extract_history_tail_raw(slice, max_entries)
}

fn append_raw_history_delta(target_path: &Path, delta: &[u8]) -> io::Result<()> {
    if delta.is_empty() {
        return Ok(());
    }
    if let Some(parent) = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }

    let existed = target_path.exists();
    let mut oo = OpenOptions::new();
    oo.create(true).read(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        oo.mode(0o600);
    }
    let mut file = oo.open(target_path)?;

    let mut needs_leading_newline = false;
    let file_len = file.metadata()?.len();
    if file_len > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last_byte = [0u8; 1];
        if file.read_exact(&mut last_byte).is_ok() && last_byte[0] != b'\n' {
            needs_leading_newline = true;
        }
    }

    let mut payload = Vec::with_capacity(delta.len() + 2);
    if needs_leading_newline {
        payload.push(b'\n');
    }
    payload.extend_from_slice(delta);
    payload.push(b'\n');

    file.write_all(&payload)?;
    file.flush()?;

    if !existed {
        set_private_file_permissions(target_path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let mut rnd = [0u8; 6];
            let _ = fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut rnd));
            let name = format!(
                "dorat-shs-{label}-{}-{:02x}{:02x}{:02x}{:02x}",
                std::process::id(),
                rnd[0],
                rnd[1],
                rnd[2],
                rnd[3]
            );
            let path = std::env::temp_dir().join(name);
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn seeds_zsh_extended_tail_within_4mib_cap_and_writes_watermark() {
        let tmp = TempDirGuard::new("seed-cap");
        let history_dir = tmp.path.join("history");
        let tab_dir = history_dir.join("tab-1");
        fs::create_dir_all(&tab_dir).unwrap();
        let user_hist = tmp.path.join("user_zsh_history");

        // Pad past 4 MiB so the head line is sliced mid-entry and discarded.
        let filler_line = b": 1700000000:0;echo aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
        let mut raw_user = Vec::with_capacity(4 * 1024 * 1024 + 4096);
        while raw_user.len() <= 4 * 1024 * 1024 {
            raw_user.extend_from_slice(filler_line);
        }
        let multi: &[u8] = b": 1700000001:0;echo one \\\nline two\n";
        let metafied: &[u8] = b": 1700000002:0;echo \xe4\xb8\x83\x83\xa0\n";
        raw_user.extend_from_slice(multi);
        raw_user.extend_from_slice(metafied);
        fs::write(&user_hist, &raw_user).unwrap();

        let sync = ShellHistorySync::new(history_dir, true, Some(user_hist));
        let hist_path = sync.prepare_for_spawn("tab-1", &tab_dir, None, Some("/bin/zsh"), None, 2);

        let seeded = fs::read(&hist_path).expect("seeded shell_history must exist");
        let mut expected = Vec::new();
        expected.extend_from_slice(multi);
        expected.extend_from_slice(metafied);
        assert_eq!(seeded, expected);

        let wm = fs::read(tab_dir.join(".history_watermark")).expect("watermark must exist");
        assert!(wm.starts_with(format!("{}\n", seeded.len()).as_bytes()));
        assert!(wm.ends_with(b": 1700000002:0;echo \xe4\xb8\x83\x83\xa0"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&hist_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(tab_dir.join(".history_watermark"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        // Also assert the 4 MiB head truncation drops early entries even with a huge max_entries.
        let tab2_dir = tmp.path.join("history").join("tab-2");
        fs::create_dir_all(&tab2_dir).unwrap();
        let tab2_hist =
            sync.prepare_for_spawn("tab-2", &tab2_dir, None, Some("/bin/zsh"), None, 100_000);
        let tab2_raw = fs::read(&tab2_hist).unwrap();
        assert!(tab2_raw.len() < 4 * 1024 * 1024);
        assert!(tab2_raw.starts_with(b": 1700000000:0;echo "));
        assert!(tab2_raw.ends_with(&expected));
    }

    #[test]
    fn flushes_delta_once_across_rewrites_and_inherits_source_delta() {
        let tmp = TempDirGuard::new("flush-idempotent");
        let history_dir = tmp.path.join("history");
        let tab1_dir = history_dir.join("tab-1");
        let tab2_dir = history_dir.join("tab-2");
        fs::create_dir_all(&tab1_dir).unwrap();
        fs::create_dir_all(&tab2_dir).unwrap();
        let user_hist = tmp.path.join("user_history");
        let seed_1: &[u8] = b": 1700000001:0;ls\n";
        let seed_2: &[u8] = b": 1700000002:0;git status\n";
        // No trailing newline to verify append inserts a separator newline.
        let mut initial_user = Vec::new();
        initial_user.extend_from_slice(seed_1);
        initial_user.extend_from_slice(b": 1700000002:0;git status");
        fs::write(&user_hist, &initial_user).unwrap();

        let sync = ShellHistorySync::new(history_dir, true, Some(user_hist.clone()));
        let tab1_hist = sync.prepare_for_spawn("tab-1", &tab1_dir, None, Some("/bin/zsh"), None, 10);

        let cmd_3: &[u8] = b": 1700000003:0;echo \x83\x9f\n";
        let mut tab1_updated = fs::read(&tab1_hist).unwrap();
        tab1_updated.extend_from_slice(cmd_3);
        fs::write(&tab1_hist, &tab1_updated).unwrap();

        sync.flush_tab("tab-1", None, Some("/bin/zsh"));
        sync.flush_tab("tab-1", None, Some("/bin/zsh"));

        let mut expected_user = Vec::new();
        expected_user.extend_from_slice(seed_1);
        expected_user.extend_from_slice(seed_2);
        expected_user.extend_from_slice(cmd_3);
        assert_eq!(fs::read(&user_hist).unwrap(), expected_user);

        // Simulate rolling rewrite where oldest entry vanishes and a new command follows the anchor.
        let cmd_4: &[u8] = b": 1700000004:0;cargo test\n";
        let mut rewritten = Vec::new();
        rewritten.extend_from_slice(seed_2);
        rewritten.extend_from_slice(cmd_3);
        rewritten.extend_from_slice(cmd_4);
        fs::write(&tab1_hist, &rewritten).unwrap();

        // Spawning tab-2 from tab-1 inherits user tail + tab-1's post-watermark delta (`cmd_4`).
        let tab2_hist =
            sync.prepare_for_spawn("tab-2", &tab2_dir, None, Some("/bin/zsh"), Some("tab-1"), 10);
        let mut expected_tab2 = expected_user.clone();
        expected_tab2.extend_from_slice(cmd_4);
        assert_eq!(fs::read(&tab2_hist).unwrap(), expected_tab2);

        // Flushing tab-1 appends `cmd_4` once; flushing tab-2 afterwards is a no-op.
        sync.flush_tab("tab-1", None, Some("/bin/zsh"));
        sync.flush_tab("tab-2", None, Some("/bin/zsh"));
        assert_eq!(fs::read(&user_hist).unwrap(), expected_tab2);
    }

    #[test]
    fn reanchors_watermark_after_compaction_and_respawn_with_existing_history() {
        let tmp = TempDirGuard::new("reanchor");
        let history_dir = tmp.path.join("history");
        let tab_dir = history_dir.join("tab-1");
        fs::create_dir_all(&tab_dir).unwrap();
        let user_hist = tmp.path.join("user_history");
        let cmd_1: &[u8] = b": 1700000001:0;one\n";
        let cmd_2: &[u8] = b": 1700000002:0;two\n";
        let cmd_3: &[u8] = b": 1700000003:0;three\n";
        let mut initial = Vec::new();
        initial.extend_from_slice(cmd_1);
        initial.extend_from_slice(cmd_2);
        fs::write(&user_hist, &initial).unwrap();

        let sync = ShellHistorySync::new(history_dir, true, Some(user_hist.clone()));
        let hist_path = sync.prepare_for_spawn("tab-1", &tab_dir, None, Some("/bin/zsh"), None, 2);

        // Append cmd_3, then simulate respawn on existing history with max_entries=2:
        // cmd_3 must flush to user history BEFORE compaction trims cmd_1, and watermark re-anchors.
        let mut before_respawn = fs::read(&hist_path).unwrap();
        before_respawn.extend_from_slice(cmd_3);
        fs::write(&hist_path, &before_respawn).unwrap();

        sync.prepare_for_spawn("tab-1", &tab_dir, None, Some("/bin/zsh"), None, 2);
        let mut expected_user = initial;
        expected_user.extend_from_slice(cmd_3);
        assert_eq!(fs::read(&user_hist).unwrap(), expected_user);

        let compacted = fs::read(&hist_path).unwrap();
        let mut expected_compacted = Vec::new();
        expected_compacted.extend_from_slice(cmd_2);
        expected_compacted.extend_from_slice(cmd_3);
        assert_eq!(compacted, expected_compacted);

        let wm_after_respawn = fs::read(tab_dir.join(".history_watermark")).unwrap();
        assert!(wm_after_respawn.starts_with(format!("{}\n", compacted.len()).as_bytes()));
        assert!(wm_after_respawn.ends_with(b": 1700000003:0;three"));

        // External shutdown compaction trims cmd_2; reanchor updates watermark to match.
        fs::write(&hist_path, cmd_3).unwrap();
        sync.reanchor(&["tab-1".to_string()]);
        let wm_after_reanchor = fs::read(tab_dir.join(".history_watermark")).unwrap();
        assert!(wm_after_reanchor.starts_with(format!("{}\n", cmd_3.len()).as_bytes()));
        assert!(wm_after_reanchor.ends_with(b": 1700000003:0;three"));

        // Flushing afterwards is a strict no-op (no duplicate cmd_3).
        sync.flush_tab("tab-1", None, Some("/bin/zsh"));
        assert_eq!(fs::read(&user_hist).unwrap(), expected_user);
    }

    #[test]
    fn snapshot_cleared_suppresses_seeded_lines_until_forget_tab() {
        let tmp = TempDirGuard::new("cleared-wm");
        let history_dir = tmp.path.join("history");
        let tab1_dir = history_dir.join("tab-1");
        let tab2_dir = history_dir.join("tab-2");
        fs::create_dir_all(&tab1_dir).unwrap();
        fs::create_dir_all(&tab2_dir).unwrap();
        let user_hist = tmp.path.join("user_history");
        let seed: &[u8] = b": 1700000001:0;seeded\n";
        let cmd_new: &[u8] = b": 1700000002:0;fresh\n";
        fs::write(&user_hist, seed).unwrap();

        let sync = ShellHistorySync::new(history_dir.clone(), true, Some(user_hist.clone()));
        let tab1_hist = sync.prepare_for_spawn("tab-1", &tab1_dir, None, Some("/bin/zsh"), None, 10);
        let tab2_hist = sync.prepare_for_spawn("tab-2", &tab2_dir, None, Some("/bin/zsh"), None, 10);

        // Snapshot watermarks before deleting on-disk tab dirs (ClearHistoryCache).
        let live: HashSet<TabId> = ["tab-1".to_string(), "tab-2".to_string()]
            .into_iter()
            .collect();
        sync.snapshot_cleared(&live);
        fs::remove_dir_all(&tab1_dir).unwrap();
        fs::remove_dir_all(&tab2_dir).unwrap();
        fs::create_dir_all(&tab1_dir).unwrap();
        fs::create_dir_all(&tab2_dir).unwrap();

        // Surviving tab-1 rewrites seeded + fresh; only `fresh` may be appended.
        let mut rewritten = Vec::new();
        rewritten.extend_from_slice(seed);
        rewritten.extend_from_slice(cmd_new);
        fs::write(&tab1_hist, &rewritten).unwrap();
        sync.flush_tab("tab-1", None, Some("/bin/zsh"));

        let mut expected_user = Vec::new();
        expected_user.extend_from_slice(seed);
        expected_user.extend_from_slice(cmd_new);
        assert_eq!(fs::read(&user_hist).unwrap(), expected_user);

        // After `forget_tab`, the in-memory cleared watermark is gone, so flushing tab-2 appends raw.
        sync.forget_tab("tab-2");
        fs::write(&tab2_hist, seed).unwrap();
        sync.flush_tab("tab-2", None, Some("/bin/zsh"));
        expected_user.extend_from_slice(seed);
        assert_eq!(fs::read(&user_hist).unwrap(), expected_user);
    }
}
