//! Declarative profiles for public zero-account SSH reverse tunnel providers.

use std::borrow::Cow;
use std::sync::Arc;

use dorat_core::protocol::TunnelProvider;

use super::{RusshTunnelProvider, SshTunnelProvider};

/// SSH authentication flow used by a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshAuthKind {
    /// RFC 4252 `"none"` authentication.
    None,
    /// RFC 4256 `"keyboard-interactive"` replying with empty strings for every prompt.
    KeyboardInteractiveEmpty,
}

/// Control session channel request issued after `tcpip-forward`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshControlCommand {
    /// Request an `"exec"` channel with the given command (no PTY).
    Exec(Cow<'static, str>),
    /// Request a `"shell"` channel (no PTY).
    Shell,
}

/// Static or test-configured connection profile for an SSH tunnel provider.
#[derive(Debug, Clone)]
pub struct SshProviderProfile {
    pub provider: TunnelProvider,
    pub host: Cow<'static, str>,
    pub port: u16,
    pub username: Cow<'static, str>,
    pub auth: SshAuthKind,
    pub control_command: SshControlCommand,
    /// Accepted pinned host-key SHA-256 fingerprints (`SHA256:...`).
    pub pinned_host_key_sha256: Vec<Cow<'static, str>>,
    /// Strict subdomain suffixes accepted for public HTTPS URLs (e.g. `".tunnl.gg"`).
    pub allowed_suffixes: Vec<Cow<'static, str>>,
    /// Exact hostnames explicitly denied even if matching an allowed suffix.
    pub denied_hosts: Vec<Cow<'static, str>>,
}

impl SshProviderProfile {
    pub fn tunnl_gg() -> Self {
        Self {
            provider: TunnelProvider::TunnlGg,
            host: Cow::Borrowed("proxy.tunnl.gg"),
            port: 22,
            username: Cow::Borrowed("dorat"),
            auth: SshAuthKind::None,
            control_command: SshControlCommand::Exec(Cow::Borrowed("output=json")),
            pinned_host_key_sha256: vec![Cow::Borrowed(
                "SHA256:5uQ6VobmUpY4wyMmm5jnAwFtt3aX06WYDDM4ER+2WUw",
            )],
            allowed_suffixes: vec![Cow::Borrowed(".tunnl.gg")],
            denied_hosts: Vec::new(),
        }
    }

    pub fn tunl_online() -> Self {
        Self {
            provider: TunnelProvider::TunlOnline,
            host: Cow::Borrowed("tunl.online"),
            port: 2222,
            username: Cow::Borrowed("dorat"),
            auth: SshAuthKind::KeyboardInteractiveEmpty,
            control_command: SshControlCommand::Shell,
            pinned_host_key_sha256: vec![Cow::Borrowed(
                "SHA256:t1UQYA1IZ+/kHD7kN0iqSdxEZS1FV8y1lBct5wbAXSQ",
            )],
            allowed_suffixes: vec![Cow::Borrowed(".tunl.online")],
            denied_hosts: Vec::new(),
        }
    }

    pub fn localhost_run() -> Self {
        Self {
            provider: TunnelProvider::LocalhostRun,
            host: Cow::Borrowed("localhost.run"),
            port: 22,
            username: Cow::Borrowed("nokey"),
            auth: SshAuthKind::None,
            control_command: SshControlCommand::Exec(Cow::Borrowed("--output json")),
            pinned_host_key_sha256: vec![Cow::Borrowed(
                "SHA256:pG6qrBxubYfWa1Zadu/V0NUgjEDiBds/7e2xzte/QNM",
            )],
            allowed_suffixes: vec![
                Cow::Borrowed(".lhr.life"),
                Cow::Borrowed(".localhost.run"),
            ],
            denied_hosts: vec![Cow::Borrowed("admin.localhost.run")],
        }
    }
}

/// Returns the 3 live production SSH fallback providers ordered with browser-direct
/// (interstitial-free) providers first (`tunl.online`, `localhost.run`), keeping `tunnl.gg`
/// (whose free tier injects a browser anti-phishing redirect that breaks cross-origin Web
/// fetches/WSS) as the last-resort fallback.
pub fn default_ssh_providers() -> Vec<Arc<dyn SshTunnelProvider>> {
    vec![
        Arc::new(RusshTunnelProvider::from_profile(
            SshProviderProfile::tunl_online(),
        )),
        Arc::new(RusshTunnelProvider::from_profile(
            SshProviderProfile::localhost_run(),
        )),
        Arc::new(RusshTunnelProvider::from_profile(
            SshProviderProfile::tunnl_gg(),
        )),
    ]
}
