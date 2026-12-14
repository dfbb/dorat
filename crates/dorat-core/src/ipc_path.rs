use std::path::{Path, PathBuf};

/// Returns config directory, honoring `DORAT_CONFIG_DIR` override.
pub fn config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DORAT_CONFIG_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("dorat");
        }
        PathBuf::from(".dorat")
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("dorat");
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".config").join("dorat");
        }
        PathBuf::from(".dorat")
    }
}

/// Returns the platform default state/runtime directory ignoring `DORAT_STATE_DIR`.
pub fn default_state_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("dorat");
        }
        PathBuf::from(".dorat-state")
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("dorat");
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("dorat");
        }
        PathBuf::from(".dorat-state")
    }
}

/// Returns state/runtime directory, honoring `DORAT_STATE_DIR` override.
pub fn state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DORAT_STATE_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    default_state_dir()
}

/// Returns persistent history & session state directory:
/// 1. Honors non-empty `DORAT_HISTORY_DIR` env var first.
/// 2. Else if `state_dir_override` is `Some(dir)`, returns `<dir>/history`.
/// 3. Else if non-empty `DORAT_STATE_DIR` env var is set, returns `<DORAT_STATE_DIR>/history`.
/// 4. Else returns `~/.dorat/history` (`%USERPROFILE%\.dorat\history` on Windows).
pub fn history_dir(state_dir_override: Option<&Path>) -> PathBuf {
    let env_history = std::env::var("DORAT_HISTORY_DIR").ok();
    let env_state = std::env::var("DORAT_STATE_DIR").ok();
    #[cfg(target_os = "windows")]
    let env_home = std::env::var("USERPROFILE").ok();
    #[cfg(not(target_os = "windows"))]
    let env_home = std::env::var("HOME").ok();

    resolve_history_dir(
        env_history.as_deref(),
        state_dir_override,
        env_state.as_deref(),
        env_home.as_deref(),
    )
}

pub(crate) fn resolve_history_dir(
    env_history_dir: Option<&str>,
    state_dir_override: Option<&Path>,
    env_state_dir: Option<&str>,
    env_home: Option<&str>,
) -> PathBuf {
    if let Some(dir) = env_history_dir
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(state_dir) = state_dir_override {
        return state_dir.join("history");
    }
    if let Some(dir) = env_state_dir
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir).join("history");
    }
    if let Some(home) = env_home
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".dorat").join("history");
    }
    PathBuf::from(".dorat").join("history")
}

/// Returns the current user's home directory (`USERPROFILE` on Windows, `HOME` elsewhere)
/// when non-empty and pointing to an existing directory.
pub fn user_home_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let raw = std::env::var("USERPROFILE").ok();
    #[cfg(not(target_os = "windows"))]
    let raw = std::env::var("HOME").ok();
    resolve_user_home_dir(raw.as_deref())
}

pub(crate) fn resolve_user_home_dir(raw: Option<&str>) -> Option<PathBuf> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    path.is_dir().then_some(path)
}

/// Computes local IPC endpoint path for the given `state_dir`.
///
/// - On Unix (macOS), guarantees `sun_path` fits safely under 104 bytes by
///   falling back to `/tmp/dorat-<uid>-<hash>/ipc.sock` when `state_dir` is long.
/// - On Windows, returns a deterministic per-state-dir named pipe `\\.\pipe\dorat-<hash>`.
pub fn local_ipc_endpoint(state_dir: &Path) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(state_dir.to_string_lossy().as_bytes());
        let hex = format!("{:x}", h.finalize());
        PathBuf::from(format!(r"\\.\pipe\dorat-{}", &hex[..16]))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let direct = state_dir.join("run").join("ipc.sock");
        // macOS sockaddr_un.sun_path is 104 bytes including NUL terminator.
        if direct.as_os_str().len() < 100 {
            return direct;
        }
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(state_dir.to_string_lossy().as_bytes());
        let hex = format!("{:x}", h.finalize());
        #[cfg(unix)]
        let uid = current_euid().to_string();
        #[cfg(not(unix))]
        let uid = "u".to_string();
        PathBuf::from(format!("/tmp/dorat-{}-{}", uid, &hex[..12])).join("ipc.sock")
    }
}

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: POSIX `geteuid(2)` is always safe to call and never fails.
    unsafe { geteuid() }
}

#[cfg(test)]
mod history_dir_tests {
    use super::*;

    #[test]
    fn history_dir_precedence() {
        let override_state = Path::new("/tmp/custom-state");
        assert_eq!(
            resolve_history_dir(
                Some("/tmp/explicit-history"),
                Some(override_state),
                Some("/tmp/env-state"),
                Some("/home/alice"),
            ),
            PathBuf::from("/tmp/explicit-history")
        );
        assert_eq!(
            resolve_history_dir(
                Some("   "),
                Some(override_state),
                Some("/tmp/env-state"),
                Some("/home/alice"),
            ),
            PathBuf::from("/tmp/custom-state/history")
        );
        assert_eq!(
            resolve_history_dir(None, None, Some("/tmp/env-state"), Some("/home/alice")),
            PathBuf::from("/tmp/env-state/history")
        );
        assert_eq!(
            resolve_history_dir(None, None, Some("  "), Some("/home/alice")),
            PathBuf::from("/home/alice/.dorat/history")
        );
        assert_eq!(
            resolve_history_dir(None, None, None, None),
            PathBuf::from(".dorat/history")
        );
    }
}

#[cfg(test)]
mod user_home_dir_tests {
    use super::*;

    #[test]
    fn resolves_only_non_empty_existing_directories() {
        assert_eq!(resolve_user_home_dir(None), None);
        assert_eq!(resolve_user_home_dir(Some("")), None);
        assert_eq!(resolve_user_home_dir(Some("   \t ")), None);

        let tmp_dir = std::env::temp_dir().join(format!(
            "dorat-user-home-dir-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        assert_eq!(
            resolve_user_home_dir(tmp_dir.to_str()),
            None,
            "missing directory must return None"
        );

        std::fs::create_dir_all(&tmp_dir).unwrap();
        let file_path = tmp_dir.join("not-a-dir");
        std::fs::write(&file_path, b"x").unwrap();
        assert_eq!(
            resolve_user_home_dir(file_path.to_str()),
            None,
            "regular file must return None"
        );

        let padded = format!("  {}  ", tmp_dir.display());
        assert_eq!(resolve_user_home_dir(Some(&padded)), Some(tmp_dir.clone()));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn long_state_dir_uses_numeric_euid_fallback() {
        let long_state_dir = PathBuf::from(format!("/tmp/{}/state", "a".repeat(120)));
        let endpoint = local_ipc_endpoint(&long_state_dir);
        let s = endpoint.to_string_lossy();
        let expected_prefix = format!("/tmp/dorat-{}-", current_euid());
        assert!(
            s.starts_with(&expected_prefix) && s.ends_with("/ipc.sock"),
            "expected fallback path starting with '{expected_prefix}', got '{s}'"
        );
        assert!(
            endpoint.as_os_str().len() < 100,
            "fallback sun_path must fit comfortably under 104 bytes, got {}",
            endpoint.as_os_str().len()
        );
    }
}
