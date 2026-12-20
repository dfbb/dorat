#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dorat_core::config::{
    Config, default_config_path, load_config_lenient, update_config_in_place_batch,
};
use dorat_core::history_crypto::KeyStoreMode;
use dorat_core::ipc_path::history_dir;
use dorat_core::protocol::{ClientControl, RemoteTunnelState, ServerControl};
use dorat_core::security::{
    SecurityError, generate_remote_password, parse_remote_host_with_token, strip_url_fragment,
};
use dorat_gui::{
    Endpoint, GuiEndpoint, GuiLaunchOpts, LocalServerStarter, SingleInstanceCmd,
    try_notify_existing_gui,
};
use dorat_server::{
    ServerOpts, ensure_local_server_running_with_history_dir, is_local_server_running, run_server,
    send_server_admin_cmd,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

enum CliCommand {
    LocalGui,
    RemoteGui {
        host: String,
        allow_insecure_http: bool,
    },
    ServerRun,
    ServerStatus,
    ServerStop,
    ServerRestart,
    Version,
    Help,
}

impl fmt::Debug for CliCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalGui => f.write_str("LocalGui"),
            Self::RemoteGui {
                host,
                allow_insecure_http,
            } => f
                .debug_struct("RemoteGui")
                .field("host", &strip_url_fragment(host))
                .field("allow_insecure_http", allow_insecure_http)
                .finish(),
            Self::ServerRun => f.write_str("ServerRun"),
            Self::ServerStatus => f.write_str("ServerStatus"),
            Self::ServerStop => f.write_str("ServerStop"),
            Self::ServerRestart => f.write_str("ServerRestart"),
            Self::Version => f.write_str("Version"),
            Self::Help => f.write_str("Help"),
        }
    }
}

fn parse_args() -> Result<CliCommand, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return Ok(CliCommand::LocalGui);
    }

    let mut remote_host: Option<String> = None;
    let mut allow_insecure_http = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(CliCommand::Help),
            "-V" | "--version" => return Ok(CliCommand::Version),
            "server" if i == 0 => {
                if args.len() == 1 {
                    return Ok(CliCommand::ServerRun);
                }
                if args.len() == 2 {
                    return match args[1].as_str() {
                        "status" => Ok(CliCommand::ServerStatus),
                        "stop" => Ok(CliCommand::ServerStop),
                        "restart" => Ok(CliCommand::ServerRestart),
                        other => Err(format!("unknown `dorat server` subcommand: {other}")),
                    };
                }
                return Err("too many arguments for `dorat server`".to_string());
            }
            "--remote-host" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err("--remote-host requires a URL or host[:port] value".to_string());
                };
                remote_host = Some(val.clone());
            }
            arg if arg.starts_with("--remote-host=") => {
                let val = &arg["--remote-host=".len()..];
                if val.is_empty() {
                    return Err("--remote-host requires a non-empty value".to_string());
                }
                remote_host = Some(val.to_string());
            }
            "--allow-insecure-http" => {
                allow_insecure_http = true;
            }
            other => {
                return Err(format!("unknown argument: {}", strip_url_fragment(other)));
            }
        }
        i += 1;
    }

    if let Some(host) = remote_host {
        Ok(CliCommand::RemoteGui {
            host,
            allow_insecure_http,
        })
    } else if allow_insecure_http {
        Err("--allow-insecure-http can only be used together with --remote-host".to_string())
    } else {
        Ok(CliCommand::LocalGui)
    }
}

fn print_help() {
    println!(
        "dorat {VERSION} — minimal native GPU terminal emulator\n\
         \n\
         USAGE:\n\
           dorat                                         Launch local GUI (auto-starts server)\n\
           dorat --remote-host <url> [--allow-insecure-http]\n\
                                                         Connect GUI to a remote dorat server\n\
                                                         (supports https://<host>/#token=<secret>)\n\
           dorat server                                  Run headless background server\n\
           dorat server status|stop|restart              Manage local background server\n\
           dorat --version                               Print version and libghostty-vt build ID\n\
           dorat --help                                  Show this help\n\
         \n\
         ENVIRONMENT:\n\
           DORAT_CONFIG_DIR                 Override config directory\n\
           DORAT_STATE_DIR                  Override runtime/state directory\n\
           DORAT_HISTORY_DIR                Override persistent history/session directory\n\
           DORAT_REMOTE_PASSWORD            Password for --remote-host (overrides #token= / config.toml)\n\
           DORAT_DISABLE_CLOUDFLARE_TUNNEL  Set to 1 to disable Cloudflare Quick Tunnel in dorat server\n\
           DORAT_WEB_DIR                    Serve Web terminal assets from disk (dev override)"
    );
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

/// Best-effort materialization of a complete default `config.toml` (all keys & tables)
/// on first launch when no config file exists yet, pre-populated with a high-strength
/// 32-character `remote.password` (`0o600` on Unix) while keeping `remote.enabled = false`.
/// Non-fatal if the directory is read-only. Never overwrites an existing `config.toml`.
fn ensure_initial_config_materialized(config_path: &Path) {
    let missing = matches!(
        std::fs::symlink_metadata(config_path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    if !missing {
        return;
    }
    let mut cfg = Config::default();
    match generate_remote_password() {
        Ok(pw) => {
            cfg.remote.password = pw;
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "failed to generate initial remote password; continuing with empty password"
            );
        }
    }
    if let Err(e) = update_config_in_place_batch(config_path, &cfg, &[]) {
        tracing::warn!(
            path = %config_path.display(),
            error = %e,
            "failed to materialize initial config.toml; continuing with in-memory defaults"
        );
    }
}

fn format_tunnel_status(remote_enabled: bool, remote_tunnel: &RemoteTunnelState) -> Option<String> {
    match remote_tunnel {
        RemoteTunnelState::Disabled => {
            if remote_enabled {
                Some("public=disabled".to_string())
            } else {
                None
            }
        }
        RemoteTunnelState::Connecting { progress_pct, .. } => {
            Some(format!("public=connecting({progress_pct}%)"))
        }
        RemoteTunnelState::Connected {
            public_url, rtt_ms, ..
        } => {
            let safe_url = strip_url_fragment(public_url);
            match rtt_ms {
                Some(rtt) => Some(format!("public={safe_url} rtt={rtt}ms")),
                None => Some(format!("public={safe_url}")),
            }
        }
        RemoteTunnelState::Reconnecting { attempt, .. } => {
            Some(format!("public=reconnecting(#{attempt})"))
        }
        RemoteTunnelState::Error { .. } => Some("public=error".to_string()),
    }
}

fn format_server_status_report(report: &ServerControl) -> Option<String> {
    let ServerControl::ServerStatusReport {
        pid,
        uptime_secs,
        workspace_count,
        tab_count,
        local_clients,
        remote_clients,
        remote_enabled,
        remote_listen_addr,
        conpty_fallback,
        remote_tunnel,
        ..
    } = report
    else {
        return None;
    };

    let remote_info = if *remote_enabled {
        remote_listen_addr.as_deref().unwrap_or("enabled")
    } else {
        "disabled"
    };
    let tunnel_suffix = format_tunnel_status(*remote_enabled, remote_tunnel)
        .map(|s| format!(", {s}"))
        .unwrap_or_default();

    Some(format!(
        "dorat server: running (pid={pid}, uptime={uptime_secs}s, \
         workspaces={workspace_count}, tabs={tab_count}, \
         clients={local_clients} local/{remote_clients} remote, remote={remote_info}{tunnel_suffix}, \
         conpty_fallback={conpty_fallback})"
    ))
}

fn resolve_remote_password(
    env_password: Option<String>,
    url_token: Option<String>,
    local_config_password: &str,
    is_loopback: bool,
) -> Option<String> {
    if let Some(pw) = env_password.filter(|s| !s.is_empty()) {
        return Some(pw);
    }
    if let Some(tok) = url_token.filter(|s| !s.is_empty()) {
        return Some(tok);
    }
    if is_loopback && !local_config_password.is_empty() {
        return Some(local_config_password.to_string());
    }
    None
}

fn main() -> ExitCode {
    let cmd = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            dorat_gui::attach_parent_console_if_cli();
            eprintln!("error: {e}\nRun `dorat --help` for usage.");
            return ExitCode::from(2);
        }
    };

    // Attach parent console on Windows for CLI commands.
    if !matches!(cmd, CliCommand::LocalGui | CliCommand::RemoteGui { .. }) {
        dorat_gui::attach_parent_console_if_cli();
    }

    match cmd {
        CliCommand::Help => {
            print_help();
            ExitCode::SUCCESS
        }
        CliCommand::Version => {
            println!("dorat {VERSION} (libghostty-vt {})", dorat_vt::vt_build_id());
            ExitCode::SUCCESS
        }
        CliCommand::ServerRun => {
            init_tracing();
            let config_path = default_config_path();
            ensure_initial_config_materialized(&config_path);
            let state_dir = dorat_core::state_dir();
            let hist_dir = history_dir(None);
            let rt = match tokio::runtime::Runtime::new() {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!("failed to create tokio runtime: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let enable_cloudflare_tunnel =
                std::env::var("DORAT_DISABLE_CLOUDFLARE_TUNNEL").ok().as_deref() != Some("1");
            let default_state = dorat_core::ipc_path::default_state_dir();
            let is_default_state_dir = state_dir == default_state
                || std::fs::canonicalize(&state_dir)
                    .ok()
                    .zip(std::fs::canonicalize(&default_state).ok())
                    .is_some_and(|(a, b)| a == b);
            let enable_user_history_sync =
                std::env::var("DORAT_DISABLE_USER_HISTORY_SYNC").ok().as_deref() != Some("1");
            let opts = ServerOpts {
                config_path,
                state_dir,
                history_dir: hist_dir,
                enable_cloudflare_tunnel,
                replace_existing: true,
                replace_all_user_servers: is_default_state_dir,
                user_history_sync: enable_user_history_sync,
                history_key_store: KeyStoreMode::Platform,
                ..ServerOpts::default()
            };
            match rt.block_on(run_server(opts)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("dorat server error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        CliCommand::ServerStatus => {
            let state_dir = dorat_core::state_dir();
            if !is_local_server_running(&state_dir) {
                println!("dorat server: stopped");
                return ExitCode::from(1);
            }
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            match rt.block_on(send_server_admin_cmd(
                &state_dir,
                ClientControl::QueryServerStatus,
            )) {
                Ok(report @ ServerControl::ServerStatusReport { .. }) => {
                    if let Some(line) = format_server_status_report(&report) {
                        println!("{line}");
                        ExitCode::SUCCESS
                    } else {
                        eprintln!("unexpected server status response");
                        ExitCode::FAILURE
                    }
                }
                Ok(other) => {
                    eprintln!("unexpected server status response: {other:?}");
                    ExitCode::FAILURE
                }
                Err(e) => {
                    eprintln!("failed to query server status: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        CliCommand::ServerStop => {
            let state_dir = dorat_core::state_dir();
            if !is_local_server_running(&state_dir) {
                println!("dorat server: already stopped");
                return ExitCode::SUCCESS;
            }
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            match rt.block_on(send_server_admin_cmd(
                &state_dir,
                ClientControl::ShutdownServer,
            )) {
                Ok(_) => {
                    wait_until_stopped(&state_dir, Duration::from_secs(5));
                    println!("dorat server: stopped");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("failed to stop server: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        CliCommand::ServerRestart => {
            let state_dir = dorat_core::state_dir();
            let hist_dir = history_dir(None);
            let exe = match std::env::current_exe() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("failed to locate current executable: {e}");
                    return ExitCode::FAILURE;
                }
            };
            if is_local_server_running(&state_dir) {
                let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
                if let Err(e) = rt.block_on(send_server_admin_cmd(
                    &state_dir,
                    ClientControl::ShutdownServer,
                )) {
                    eprintln!("failed to stop running server: {e}");
                    return ExitCode::FAILURE;
                }
                if !wait_until_stopped(&state_dir, Duration::from_secs(5)) {
                    eprintln!("timed out waiting for previous server to exit");
                    return ExitCode::FAILURE;
                }
            }
            match ensure_local_server_running_with_history_dir(&state_dir, &hist_dir, &exe) {
                Ok(()) => {
                    println!("dorat server: restarted");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("failed to start server: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        CliCommand::LocalGui => {
            init_tracing();
            let state_dir = dorat_core::state_dir();

            // Strict single-instance foreground GUI: activate the running foreground GUI
            // (even if currently in remote mode) before starting any local server or window.
            match try_notify_existing_gui(&state_dir, &SingleInstanceCmd::Activate) {
                Ok(true) => return ExitCode::SUCCESS,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "single-instance activation check failed");
                }
            }

            let hist_dir = history_dir(None);
            let config_path = default_config_path();
            ensure_initial_config_materialized(&config_path);
            let exe = match std::env::current_exe() {
                Ok(p) => p,
                Err(e) => {
                    dorat_gui::attach_parent_console_if_cli();
                    eprintln!("failed to locate dorat executable: {e}");
                    return ExitCode::FAILURE;
                }
            };

            if !is_local_server_running(&state_dir)
                && let Err(e) =
                    ensure_local_server_running_with_history_dir(&state_dir, &hist_dir, &exe)
            {
                dorat_gui::attach_parent_console_if_cli();
                eprintln!("failed to start local dorat server: {e}");
                return ExitCode::FAILURE;
            }

            let ensure_local_server =
                make_local_server_starter(state_dir.clone(), hist_dir.clone(), exe);
            let opts = GuiLaunchOpts {
                endpoint: GuiEndpoint::Local {
                    state_dir: state_dir.clone(),
                },
                config_path,
                state_dir,
                history_dir: hist_dir,
                ensure_local_server: Some(ensure_local_server),
            };
            match dorat_gui::run_gui(opts) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    dorat_gui::attach_parent_console_if_cli();
                    eprintln!("dorat GUI error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        CliCommand::RemoteGui {
            host,
            allow_insecure_http,
        } => {
            init_tracing();
            let (normalized, url_token) =
                match parse_remote_host_with_token(&host, allow_insecure_http) {
                    Ok(parsed) => parsed,
                    Err(SecurityError::InsecureNonLoopbackHttp { host: bad_host }) => {
                        dorat_gui::attach_parent_console_if_cli();
                        eprintln!(
                            "SECURITY ERROR: refusing to send remote password over plaintext HTTP/WS \
                             to non-loopback host `{bad_host}`.\n\
                             Use `https://` or pass `--allow-insecure-http` explicitly."
                        );
                        return ExitCode::from(2);
                    }
                    Err(e) => {
                        dorat_gui::attach_parent_console_if_cli();
                        eprintln!(
                            "invalid --remote-host `{}`: {e}",
                            strip_url_fragment(&host)
                        );
                        return ExitCode::from(2);
                    }
                };

            if !normalized.is_tls && !normalized.is_loopback {
                tracing::warn!(
                    host = %normalized.http_base,
                    "SECURITY WARNING: connecting to non-loopback remote host over plaintext HTTP/WS (--allow-insecure-http)"
                );
            }

            let config_path = default_config_path();
            ensure_initial_config_materialized(&config_path);
            let (cfg, _warnings) = load_config_lenient(&config_path);
            let password = match resolve_remote_password(
                std::env::var("DORAT_REMOTE_PASSWORD").ok(),
                url_token,
                &cfg.remote.password,
                normalized.is_loopback,
            ) {
                Some(pw) => pw,
                None => {
                    dorat_gui::attach_parent_console_if_cli();
                    if normalized.is_loopback {
                        eprintln!(
                            "error: no remote password configured. Pass `https://<host>/#token=<secret>`, \
                             set DORAT_REMOTE_PASSWORD, or set `remote.password` in {}",
                            config_path.display()
                        );
                    } else {
                        eprintln!(
                            "error: remote password is required for non-loopback host `{}` \
                             (local config.toml remote.password is never sent to external hosts).\n\
                             Pass `https://<host>/#token=<secret>` or set DORAT_REMOTE_PASSWORD.",
                            normalized.http_base
                        );
                    }
                    return ExitCode::from(2);
                }
            };

            let state_dir = dorat_core::state_dir();
            let hist_dir = history_dir(None);

            // Strict single-instance foreground GUI: hand off validated remote target to the
            // already-running foreground GUI instance if present and exit 0.
            let handoff_cmd = SingleInstanceCmd::ConnectRemote {
                url: normalized.clone(),
                password: password.clone(),
            };
            match try_notify_existing_gui(&state_dir, &handoff_cmd) {
                Ok(true) => return ExitCode::SUCCESS,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "single-instance remote handoff check failed");
                }
            }

            let ensure_local_server = std::env::current_exe()
                .ok()
                .map(|exe| make_local_server_starter(state_dir.clone(), hist_dir.clone(), exe));
            let opts = GuiLaunchOpts {
                endpoint: GuiEndpoint::Remote {
                    url: normalized,
                    password,
                },
                config_path,
                state_dir,
                history_dir: hist_dir,
                ensure_local_server,
            };
            match dorat_gui::run_gui(opts) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    dorat_gui::attach_parent_console_if_cli();
                    eprintln!("dorat remote GUI error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

fn make_local_server_starter(
    state_dir: PathBuf,
    history_dir: PathBuf,
    exe: PathBuf,
) -> LocalServerStarter {
    Arc::new(move || {
        ensure_local_server_running_with_history_dir(&state_dir, &history_dir, &exe)
            .map_err(|e| e.to_string())?;
        Ok(Endpoint::Local {
            state_dir: state_dir.clone(),
        })
    })
}

fn wait_until_stopped(state_dir: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !is_local_server_running(state_dir) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    !is_local_server_running(state_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dorat_core::protocol::{TunnelProvider, TunnelStage};
    use dorat_core::security::{
        REMOTE_PASSWORD_GENERATED_LEN, normalize_remote_host, validate_password_strength,
    };

    fn make_status_report(
        remote_enabled: bool,
        remote_listen_addr: Option<&str>,
        remote_tunnel: RemoteTunnelState,
    ) -> ServerControl {
        ServerControl::ServerStatusReport {
            pid: 4242,
            version: "0.1.0".to_string(),
            vt_build_id: "vt-test".to_string(),
            workspace_count: 1,
            tab_count: 2,
            local_clients: 1,
            remote_clients: 0,
            remote_enabled,
            remote_listen_addr: remote_listen_addr.map(str::to_string),
            conpty_fallback: false,
            uptime_secs: 99,
            remote_tunnel,
            remote_tunnel_logs: Vec::new(),
        }
    }

    #[test]
    fn test_cli_command_and_gui_endpoint_redacted_debug() {
        let secret_token = "TOKEN_SECRET_SHOULD_NOT_APPEAR_999";
        let cmd = CliCommand::RemoteGui {
            host: format!("https://bright-otter.trycloudflare.com/#token={secret_token}"),
            allow_insecure_http: false,
        };
        let cmd_dbg = format!("{cmd:?}");
        assert!(
            cmd_dbg.contains("https://bright-otter.trycloudflare.com/"),
            "CliCommand Debug should preserve safe base URL: {cmd_dbg}"
        );
        assert!(
            !cmd_dbg.contains(secret_token) && !cmd_dbg.contains("#token="),
            "CliCommand Debug must strip #token fragment: {cmd_dbg}"
        );

        let url = normalize_remote_host("https://bright-otter.trycloudflare.com", false).unwrap();
        let secret_pw = "PASSWORD_SECRET_SHOULD_NOT_APPEAR_888";
        let ep = GuiEndpoint::Remote {
            url,
            password: secret_pw.to_string(),
        };
        let ep_dbg = format!("{ep:?}");
        assert!(
            ep_dbg.contains("[REDACTED]"),
            "GuiEndpoint::Remote Debug must show [REDACTED]: {ep_dbg}"
        );
        assert!(
            !ep_dbg.contains(secret_pw),
            "GuiEndpoint::Remote Debug must never leak password: {ep_dbg}"
        );
    }

    #[test]
    fn test_server_status_formatting_for_all_tunnel_states() {
        let disabled = make_status_report(false, None, RemoteTunnelState::Disabled);
        let disabled_line = format_server_status_report(&disabled).unwrap();
        assert!(disabled_line.contains("remote=disabled"));
        assert!(!disabled_line.contains("public="));

        let remote_on_tunnel_off = make_status_report(
            true,
            Some("127.0.0.1:31577"),
            RemoteTunnelState::Disabled,
        );
        let remote_on_tunnel_off_line = format_server_status_report(&remote_on_tunnel_off).unwrap();
        assert!(remote_on_tunnel_off_line.contains("remote=127.0.0.1:31577"));
        assert!(remote_on_tunnel_off_line.contains("public=disabled"));

        let connected_rtt = make_status_report(
            true,
            Some("127.0.0.1:31577"),
            RemoteTunnelState::Connected {
                provider: Some(TunnelProvider::Cloudflare),
                public_url: "https://bright-otter.trycloudflare.com".to_string(),
                edge_colo: Some("SJC".to_string()),
                rtt_ms: Some(38),
            },
        );
        let connected_rtt_line = format_server_status_report(&connected_rtt).unwrap();
        assert!(
            connected_rtt_line.contains("public=https://bright-otter.trycloudflare.com rtt=38ms"),
            "got: {connected_rtt_line}"
        );
        assert!(!connected_rtt_line.contains("#token="));

        let connected_no_rtt = make_status_report(
            true,
            Some("127.0.0.1:31577"),
            RemoteTunnelState::Connected {
                provider: None,
                public_url: "https://bright-otter.trycloudflare.com".to_string(),
                edge_colo: None,
                rtt_ms: None,
            },
        );
        let connected_no_rtt_line = format_server_status_report(&connected_no_rtt).unwrap();
        assert!(
            connected_no_rtt_line.contains("public=https://bright-otter.trycloudflare.com,"),
            "got: {connected_no_rtt_line}"
        );
        assert!(!connected_no_rtt_line.contains("rtt="));

        let connecting = make_status_report(
            true,
            Some("127.0.0.1:31577"),
            RemoteTunnelState::Connecting {
                stage: TunnelStage::ConnectingQuic,
                progress_pct: 65,
                detail: "Connecting QUIC...".to_string(),
            },
        );
        let connecting_line = format_server_status_report(&connecting).unwrap();
        assert!(
            connecting_line.contains("public=connecting(65%)"),
            "got: {connecting_line}"
        );

        let reconnecting = make_status_report(
            true,
            Some("127.0.0.1:31577"),
            RemoteTunnelState::Reconnecting {
                provider: Some(TunnelProvider::Cloudflare),
                public_url: Some("https://bright-otter.trycloudflare.com".to_string()),
                stage: TunnelStage::Backoff,
                progress_pct: 40,
                attempt: 2,
                last_error: "timed out".to_string(),
            },
        );
        let reconnecting_line = format_server_status_report(&reconnecting).unwrap();
        assert!(
            reconnecting_line.contains("public=reconnecting(#2)"),
            "got: {reconnecting_line}"
        );

        let errored = make_status_report(
            false,
            None,
            RemoteTunnelState::Error {
                message: "config.toml is read-only".to_string(),
                retry_in_secs: None,
            },
        );
        let errored_line = format_server_status_report(&errored).unwrap();
        assert!(
            errored_line.contains("public=error"),
            "got: {errored_line}"
        );
    }

    #[test]
    fn test_resolve_remote_password_precedence_and_non_loopback_isolation() {
        let local_pw = "LocalMachineAutoGeneratedPass123";

        // Non-loopback NEVER falls back to local config password.
        assert_eq!(
            resolve_remote_password(None, None, local_pw, false),
            None
        );
        assert_eq!(
            resolve_remote_password(Some(String::new()), None, local_pw, false),
            None
        );
        assert_eq!(
            resolve_remote_password(None, Some("url-token-secret".to_string()), local_pw, false)
                .as_deref(),
            Some("url-token-secret")
        );
        assert_eq!(
            resolve_remote_password(
                Some("env-override-secret".to_string()),
                Some("url-token-secret".to_string()),
                local_pw,
                false,
            )
            .as_deref(),
            Some("env-override-secret")
        );

        // Loopback allows fallback: env > url_token > local config.toml.
        assert_eq!(
            resolve_remote_password(None, None, local_pw, true).as_deref(),
            Some(local_pw)
        );
        assert_eq!(
            resolve_remote_password(None, Some("url-token-secret".to_string()), local_pw, true)
                .as_deref(),
            Some("url-token-secret")
        );
        assert_eq!(
            resolve_remote_password(
                Some("env-override-secret".to_string()),
                Some("url-token-secret".to_string()),
                local_pw,
                true,
            )
            .as_deref(),
            Some("env-override-secret")
        );
    }

    #[test]
    fn test_ensure_initial_config_materialized_populates_and_preserves_password() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "dorat-main-init-cfg-{}-{nanos}",
            std::process::id()
        ));
        let cfg_path = dir.join("config.toml");

        ensure_initial_config_materialized(&cfg_path);
        assert!(cfg_path.exists());
        let (cfg1, warnings1) = load_config_lenient(&cfg_path);
        assert!(warnings1.is_empty(), "unexpected warnings: {warnings1:?}");
        assert!(!cfg1.remote.enabled);
        assert_eq!(cfg1.remote.password.len(), REMOTE_PASSWORD_GENERATED_LEN);
        assert!(validate_password_strength(&cfg1.remote.password).is_ok());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Calling again must leave existing config & password untouched.
        ensure_initial_config_materialized(&cfg_path);
        let (cfg2, warnings2) = load_config_lenient(&cfg_path);
        assert!(warnings2.is_empty());
        assert_eq!(cfg2.remote.password, cfg1.remote.password);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
