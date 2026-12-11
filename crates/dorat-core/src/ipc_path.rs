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

/// Returns state/runtime directory, honoring `DORAT_STATE_DIR` override.
pub fn state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DORAT_STATE_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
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
