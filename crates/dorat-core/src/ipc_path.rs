use std::path::{Path, PathBuf};

/// Returns config directory, honoring `DORAT_CONFIG_DIR` override.
pub fn config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DORAT_CONFIG_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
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
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("dorat");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".config").join("dorat");
        }
        PathBuf::from(".dorat")
    }
}

/// Returns state/runtime directory, honoring `DORAT_STATE_DIR` override.
pub fn state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DORAT_STATE_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("dorat");
        }
        PathBuf::from(".dorat-state")
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("dorat");
            }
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
        let uid = std::env::var("UID").unwrap_or_else(|_| "u".to_string());
        PathBuf::from(format!("/tmp/dorat-{}-{}", uid, &hex[..12])).join("ipc.sock")
    }
}
