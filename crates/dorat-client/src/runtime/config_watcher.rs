use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use dorat_core::config::load_config_lenient;
use dorat_core::i18n::{StrKey, t};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::{mpsc, watch};

use super::{CONFIG_RELOAD_DEBOUNCE, ClientAction, MAX_DIRECT_THEME_FILE_WATCHES, RuntimeShared};

pub(super) struct ConfigWatcherState {
    config_path: PathBuf,
    config_themes_dir: PathBuf,
    extra_theme_dirs: Vec<PathBuf>,
    abs_theme_paths: Arc<Mutex<Vec<PathBuf>>>,
    watcher: RecommendedWatcher,
    watched_dirs: HashSet<PathBuf>,
    watched_files: HashSet<PathBuf>,
    rx: mpsc::UnboundedReceiver<()>,
}

pub(super) fn start_config_watcher(config_path: &Path, initial_theme_spec: &str) -> Option<ConfigWatcherState> {
    let watch_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    if let Err(e) = std::fs::create_dir_all(&watch_dir) {
        tracing::debug!(
            error = %e,
            dir = %watch_dir.display(),
            "could not ensure client config dir for watcher"
        );
        return None;
    }

    let config_themes_dir = watch_dir.join("themes");
    let extra_theme_dirs = collect_theme_watch_dirs(&config_themes_dir);
    let target_file_name = config_path.file_name().map(|n| n.to_os_string());
    let watch_dir_match = watch_dir.clone();
    let watch_dir_canon = std::fs::canonicalize(&watch_dir).ok();

    let mut theme_dir_matches = Vec::new();
    for dir in &extra_theme_dirs {
        theme_dir_matches.push(dir.clone());
        if let Ok(canon) = std::fs::canonicalize(dir)
            && !theme_dir_matches.contains(&canon)
        {
            theme_dir_matches.push(canon);
        }
    }
    if let Some(ref canon_parent) = watch_dir_canon {
        let canon_themes = canon_parent.join("themes");
        if !theme_dir_matches.contains(&canon_themes) {
            theme_dir_matches.push(canon_themes);
        }
    }

    let initial_abs = extract_absolute_theme_paths(initial_theme_spec);
    let abs_theme_paths = Arc::new(Mutex::new(initial_abs.clone()));
    let abs_for_cb = Arc::clone(&abs_theme_paths);
    let (tx, rx) = mpsc::unbounded_channel::<()>();

    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<Event>| {
        let Ok(event) = res else {
            return;
        };
        let relevant = event.paths.is_empty()
            || event.paths.iter().any(|p| {
                p == &watch_dir_match
                    || watch_dir_canon.as_ref().is_some_and(|c| p == c)
                    || target_file_name
                        .as_ref()
                        .is_some_and(|fname| p.file_name().is_some_and(|n| n == fname))
                    || theme_dir_matches
                        .iter()
                        .any(|d| p == d || p.starts_with(d))
                    || abs_for_cb
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .any(|ap| {
                            p == ap
                                || p.file_name().is_some_and(|n| ap.file_name() == Some(n))
                                || ap.parent().is_some_and(|par| p == par)
                        })
            });
        if relevant {
            let _ = tx.send(());
        }
    }) {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!(error = %e, "failed to create client config/theme file watcher");
            return None;
        }
    };

    if let Err(e) = watcher.watch(&watch_dir, RecursiveMode::NonRecursive) {
        tracing::warn!(
            error = %e,
            dir = %watch_dir.display(),
            "failed to watch client config directory"
        );
        return None;
    }

    let mut watched_dirs = HashSet::new();
    watched_dirs.insert(watch_dir);
    let mut watched_files = HashSet::new();
    sync_watcher_targets(
        &mut watcher,
        config_path,
        &config_themes_dir,
        &extra_theme_dirs,
        &initial_abs,
        &mut watched_dirs,
        &mut watched_files,
    );

    Some(ConfigWatcherState {
        config_path: config_path.to_path_buf(),
        config_themes_dir,
        extra_theme_dirs,
        abs_theme_paths,
        watcher,
        watched_dirs,
        watched_files,
        rx,
    })
}

pub(super) async fn run_config_watcher_loop(
    mut cw: ConfigWatcherState,
    shared: Arc<RuntimeShared>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            maybe = cw.rx.recv() => {
                if maybe.is_none() {
                    break;
                }
                // 200ms trailing debounce to coalesce editor write+rename bursts.
                loop {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                    tokio::select! {
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(CONFIG_RELOAD_DEBOUNCE) => break,
                        more = cw.rx.recv() => {
                            if more.is_none() {
                                return;
                            }
                        }
                    }
                }

                let active_theme_spec = reload_client_config_and_themes(&cw.config_path, &shared);
                let abs_paths = active_theme_spec
                    .as_deref()
                    .map(extract_absolute_theme_paths)
                    .unwrap_or_else(|| {
                        cw.abs_theme_paths
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone()
                    });
                *cw.abs_theme_paths
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = abs_paths.clone();
                sync_watcher_targets(
                    &mut cw.watcher,
                    &cw.config_path,
                    &cw.config_themes_dir,
                    &cw.extra_theme_dirs,
                    &abs_paths,
                    &mut cw.watched_dirs,
                    &mut cw.watched_files,
                );
            }
        }
    }
}

fn reload_client_config_and_themes(
    config_path: &Path,
    shared: &Arc<RuntimeShared>,
) -> Option<String> {
    let (new_cfg, warnings) = load_config_lenient(config_path);
    let has_fatal_parse_error = warnings
        .iter()
        .any(|w| w.key == "<syntax>" || w.key == "<file>");
    for w in &warnings {
        if w.key == "<syntax>" {
            tracing::warn!("client config.toml has TOML syntax error");
        } else {
            tracing::warn!(key = %w.key, message = %w.message, "client config reload warning");
        }
    }
    if has_fatal_parse_error {
        tracing::warn!("skipping client hot-reload while config.toml has syntax/read errors");
        return None;
    }

    let theme_spec = new_cfg.theme.clone();
    let (changed, rebuild_menus) = shared.with_view_mut(|view| {
        let old_lang = view.local_config.language;
        let old_kb = view.local_config.keybindings.clone();
        let did_change = view.reload_local_config(new_cfg.clone());
        if did_change {
            let save_fail_prefix = t(view.resolved_language(), StrKey::RuntimeConfigSaveFailed)
                .split('{')
                .next()
                .unwrap_or("Config save failed:");
            if view.status_message.as_deref().is_some_and(|m| {
                m.starts_with(save_fail_prefix) || m.starts_with("Config save failed:")
            }) {
                view.status_message = None;
            }
        }
        let need_menus = did_change && (new_cfg.language != old_lang || new_cfg.keybindings != old_kb);
        (did_change, need_menus)
    });

    if changed {
        shared.push_action(ClientAction::ConfigChanged(new_cfg));
        if rebuild_menus {
            shared.push_action(ClientAction::RebuildNativeMenus);
        }
        shared.push_action(ClientAction::Redraw);
        shared.wake();
    }

    Some(theme_spec)
}

fn collect_theme_watch_dirs(config_themes_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |dir: PathBuf| {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };

    push_unique(config_themes_dir.to_path_buf());
    push_unique(dorat_core::config_dir().join("themes"));

    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            push_unique(PathBuf::from(trimmed).join("ghostty").join("themes"));
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            push_unique(
                PathBuf::from(trimmed)
                    .join(".config")
                    .join("ghostty")
                    .join("themes"),
            );
            #[cfg(target_os = "macos")]
            {
                push_unique(
                    PathBuf::from(trimmed)
                        .join("Library")
                        .join("Application Support")
                        .join("com.mitchellh.ghostty")
                        .join("themes"),
                );
            }
        }
    }

    #[cfg(target_os = "windows")]
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let trimmed = profile.trim();
        if !trimmed.is_empty() {
            push_unique(
                PathBuf::from(trimmed)
                    .join(".config")
                    .join("ghostty")
                    .join("themes"),
            );
        }
    }

    dirs
}

fn extract_absolute_theme_paths(spec: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let trimmed = part.trim();
        let candidate = if trimmed
            .as_bytes()
            .get(..6)
            .is_some_and(|h| h.eq_ignore_ascii_case(b"light:"))
        {
            trimmed[6..].trim()
        } else if trimmed
            .as_bytes()
            .get(..5)
            .is_some_and(|h| h.eq_ignore_ascii_case(b"dark:"))
        {
            trimmed[5..].trim()
        } else {
            trimmed
        };
        if !candidate.is_empty() {
            let p = PathBuf::from(candidate);
            if p.is_absolute() && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

fn sync_watcher_targets(
    watcher: &mut RecommendedWatcher,
    config_path: &Path,
    config_themes_dir: &Path,
    extra_theme_dirs: &[PathBuf],
    abs_theme_paths: &[PathBuf],
    watched_dirs: &mut HashSet<PathBuf>,
    watched_files: &mut HashSet<PathBuf>,
) {
    // Re-attach direct watch on config.toml (handles atomic rename to a new inode on kqueue).
    if config_path.exists() {
        let _ = watcher.unwatch(config_path);
        let _ = watcher.watch(config_path, RecursiveMode::NonRecursive);
    }

    for dir in extra_theme_dirs {
        if dir.is_dir() && !watched_dirs.contains(dir) && watcher.watch(dir, RecursiveMode::NonRecursive).is_ok() {
            watched_dirs.insert(dir.clone());
        }
    }

    let mut desired_files = HashSet::new();
    if let Ok(entries) = std::fs::read_dir(config_themes_dir) {
        for entry in entries.flatten().take(MAX_DIRECT_THEME_FILE_WATCHES) {
            let p = entry.path();
            if p.is_file() {
                desired_files.insert(p);
            }
        }
    }
    for abs_path in abs_theme_paths {
        if let Some(parent) = abs_path.parent()
            && parent.is_dir()
            && !watched_dirs.contains(parent)
            && watcher.watch(parent, RecursiveMode::NonRecursive).is_ok()
        {
            watched_dirs.insert(parent.to_path_buf());
        }
        if abs_path.is_file() {
            desired_files.insert(abs_path.clone());
        }
    }

    watched_files.retain(|old| {
        if !desired_files.contains(old) {
            let _ = watcher.unwatch(old);
            false
        } else {
            true
        }
    });
    for file in desired_files {
        let _ = watcher.unwatch(&file);
        if watcher.watch(&file, RecursiveMode::NonRecursive).is_ok() {
            watched_files.insert(file);
        }
    }
}

#[cfg(test)]
mod theme_path_tests {
    use super::extract_absolute_theme_paths;
    use std::path::PathBuf;

    #[test]
    fn extract_absolute_theme_paths_handles_multibyte_utf8_safely() {
        #[cfg(windows)]
        let (spec, expected) = (
            r"暗黑主题,light:C:\tmp\中文主题,dark:默认主题",
            PathBuf::from(r"C:\tmp\中文主题"),
        );
        #[cfg(not(windows))]
        let (spec, expected) = (
            "暗黑主题,light:/tmp/中文主题,dark:默认主题",
            PathBuf::from("/tmp/中文主题"),
        );
        let paths = extract_absolute_theme_paths(spec);
        assert_eq!(paths, vec![expected]);
    }
}
