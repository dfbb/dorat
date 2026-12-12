#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use dorat_core::config::{
    Config, default_config_path, load_config_lenient, update_config_in_place_batch,
};
use dorat_core::ipc_path::history_dir;
use dorat_core::protocol::{ClientControl, ServerControl};
use dorat_core::security::{SecurityError, normalize_remote_host};
use dorat_gui::{GuiEndpoint, GuiLaunchOpts};
use dorat_server::{
    ServerOpts, ensure_local_server_running_with_history_dir, is_local_server_running, run_server,
    send_server_admin_cmd,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug)]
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
                return Err(format!("unknown argument: {other}"));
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
           dorat server                                  Run headless background server\n\
           dorat server status|stop|restart              Manage local background server\n\
           dorat --version                               Print version and libghostty-vt build ID\n\
           dorat --help                                  Show this help\n\
         \n\
         ENVIRONMENT:\n\
           DORAT_CONFIG_DIR      Override config directory\n\
           DORAT_STATE_DIR       Override runtime/state directory\n\
           DORAT_HISTORY_DIR     Override persistent history/session directory\n\
           DORAT_REMOTE_PASSWORD Password for --remote-host (overrides config.toml)\n\
           DORAT_WEB_DIR         Serve Web terminal assets from disk (dev override)"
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
/// on first launch when no config file exists yet. Non-fatal if the directory is read-only.
fn ensure_initial_config_materialized(config_path: &Path) {
    let missing = matches!(
        std::fs::symlink_metadata(config_path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    if !missing {
        return;
    }
    let cfg = Config::default();
    if let Err(e) = update_config_in_place_batch(config_path, &cfg, &[]) {
        tracing::warn!(
            path = %config_path.display(),
            error = %e,
            "failed to materialize initial config.toml; continuing with in-memory defaults"
        );
    }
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
            let opts = ServerOpts {
                config_path,
                state_dir,
                history_dir: hist_dir,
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
                Ok(ServerControl::ServerStatusReport {
                    pid,
                    uptime_secs,
                    workspace_count,
                    tab_count,
                    local_clients,
                    remote_clients,
                    remote_enabled,
                    remote_listen_addr,
                    conpty_fallback,
                    ..
                }) => {
                    let remote_info = if remote_enabled {
                        remote_listen_addr.as_deref().unwrap_or("enabled")
                    } else {
                        "disabled"
                    };
                    println!(
                        "dorat server: running (pid={pid}, uptime={uptime_secs}s, \
                         workspaces={workspace_count}, tabs={tab_count}, \
                         clients={} local/{} remote, remote={remote_info}, \
                         conpty_fallback={conpty_fallback})",
                        local_clients, remote_clients
                    );
                    ExitCode::SUCCESS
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
            let hist_dir = history_dir(None);
            let config_path = default_config_path();
            ensure_initial_config_materialized(&config_path);
            let exe = match std::env::current_exe() {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("failed to locate dorat executable: {e}");
                    return ExitCode::FAILURE;
                }
            };

            // Single-process multi-window: if a local GUI is already connected, ask it to open a new window and exit.
            if is_local_server_running(&state_dir) {
                if let Ok(rt) = tokio::runtime::Runtime::new()
                    && let Ok(ServerControl::OpenNewWindow) = rt.block_on(send_server_admin_cmd(
                        &state_dir,
                        ClientControl::RequestNewLocalWindow,
                    ))
                {
                    return ExitCode::SUCCESS;
                }
            } else if let Err(e) =
                ensure_local_server_running_with_history_dir(&state_dir, &hist_dir, &exe)
            {
                eprintln!("failed to start local dorat server: {e}");
                return ExitCode::FAILURE;
            }

            let opts = GuiLaunchOpts {
                endpoint: GuiEndpoint::Local {
                    state_dir: state_dir.clone(),
                },
                config_path,
                state_dir,
                history_dir: hist_dir,
            };
            match dorat_gui::run_gui(opts) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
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
            let normalized = match normalize_remote_host(&host, allow_insecure_http) {
                Ok(url) => url,
                Err(SecurityError::InsecureNonLoopbackHttp { host: bad_host }) => {
                    eprintln!(
                        "SECURITY ERROR: refusing to send remote password over plaintext HTTP/WS \
                         to non-loopback host `{bad_host}`.\n\
                         Use `https://` or pass `--allow-insecure-http` explicitly."
                    );
                    return ExitCode::from(2);
                }
                Err(e) => {
                    eprintln!("invalid --remote-host `{host}`: {e}");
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
            let password = std::env::var("DORAT_REMOTE_PASSWORD")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| cfg.remote.password.clone());

            if password.is_empty() {
                eprintln!(
                    "error: no remote password configured. Set DORAT_REMOTE_PASSWORD or \
                     `remote.password` in {}",
                    config_path.display()
                );
                return ExitCode::from(2);
            }

            let opts = GuiLaunchOpts {
                endpoint: GuiEndpoint::Remote {
                    url: normalized,
                    password,
                },
                config_path,
                state_dir: dorat_core::state_dir(),
                history_dir: history_dir(None),
            };
            match dorat_gui::run_gui(opts) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("dorat remote GUI error: {e}");
                    ExitCode::FAILURE
                }
            }
        }
    }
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
