//! Persistent Cloudflare Quick Tunnel supervisor state machine.
//!
//! Implements the exact 3-phase lifecycle from Spec §6.2.7:
//! - Progress stages: `Provisioning (15%) -> DiscoveringEdge (40%) -> ConnectingQuic (65%) -> Registering (85%) -> Connected (100%)`.
//! - `EDUPCONN`: rotates to next edge IP immediately without re-provisioning.
//! - Transient drop: preserves `public_url` (`Reconnecting { public_url: Some(..), attempt: 1..=3 }`)
//!   and retries with the same credentials up to 3 attempts (`1s -> 2s -> 4s`); re-provisions
//!   only after confirmed channel failure (3 failed attempts or `shouldRetry = false`).
//! - Fatal provision/setup error (HTTP 400/401/403, invalid TLS config, UDP bind failure):
//!   parks in `Error { message, retry_in_secs: None }` until `trigger_retry()`.
//! - Sustained outage (3 consecutive provision failures or 3 failed channel cycles without
//!   reaching `Connected`): enters `Error { message, retry_in_secs: Some(60) }` with a low-power
//!   60s probe woken immediately by `trigger_retry()`.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dorat_core::protocol::{
    RemoteTunnelState, TunnelLogEntry, TunnelLogLevel, TunnelProvider, TunnelStage,
};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::api::{QuickTunnelCredentials, provision_quick_tunnel};
use crate::cloudflare_attempt::{
    AttemptCtx, CfProgressEvent, CloudflareReady, connect_fresh, connect_with_cursor,
    graceful_close_cloudflare,
};
#[cfg(test)]
use crate::cloudflare_attempt::consume_winning_edge;
use crate::discovery::discover_edge_addrs;
use crate::error::TunnelError;
use crate::quic::DEFAULT_HANDSHAKE_TIMEOUT;
use crate::rpc::DEFAULT_RPC_TIMEOUT;
use crate::ssh::{
    SshClosedFuture, SshTunnelConfig, SshTunnelProvider, SshTunnelSession, default_ssh_providers,
};
use crate::stream::{TunnelOrigin, serve_data_streams};

const MAX_LOG_MESSAGE_CHARS: usize = 200;

/// Maximum number of candidate Cloudflare edge addresses raced concurrently per batch.
pub const EDGE_RACE_CONCURRENCY: usize = 4;
/// Happy-Eyeballs stagger interval between launching consecutive edge QUIC probes.
pub const EDGE_RACE_STAGGER: Duration = Duration::from_millis(25);

/// Discrete events emitted by the Quick Tunnel supervisor to its host (`ServerManager`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelEvent {
    StateChanged(RemoteTunnelState),
    Log(TunnelLogEntry),
}

/// Configurable supervisor timings (production defaults match Spec §6.2.7 verbatim;
/// hermetic tests can override sleep durations for fast deterministic execution).
#[derive(Debug, Clone)]
pub struct SupervisorTimings {
    pub provision_backoff_base: Duration,
    pub provision_429_min_backoff: Duration,
    pub outage_probe_interval: Duration,
    pub outage_retry_in_secs: u32,
    pub reconnect_backoff_base: Duration,
    pub reconnect_max_backoff: Duration,
    pub reprovision_cooldown: Duration,
    pub graceful_unregister_timeout: Duration,
    pub quic_handshake_timeout: Duration,
    pub edge_race_concurrency: usize,
    pub edge_race_stagger: Duration,
    pub rpc_timeout: Duration,
    pub max_reconnect_attempts: u32,
    pub max_provision_failures_before_error: u32,
    pub cloudflare_preference_window: Duration,
    pub ssh_attempt_timeout: Duration,
    pub ssh_keepalive_interval: Duration,
    pub ssh_keepalive_max: usize,
    pub public_dns_initial_delay: Duration,
    pub public_dns_poll_interval: Duration,
    pub public_dns_timeout: Duration,
}

impl Default for SupervisorTimings {
    fn default() -> Self {
        Self {
            provision_backoff_base: Duration::from_secs(2),
            provision_429_min_backoff: Duration::from_secs(15),
            outage_probe_interval: Duration::from_secs(60),
            outage_retry_in_secs: 60,
            reconnect_backoff_base: Duration::from_secs(1),
            reconnect_max_backoff: Duration::from_secs(60),
            reprovision_cooldown: Duration::from_secs(5),
            graceful_unregister_timeout: Duration::from_secs(2),
            quic_handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            edge_race_concurrency: EDGE_RACE_CONCURRENCY,
            edge_race_stagger: EDGE_RACE_STAGGER,
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            max_reconnect_attempts: 3,
            max_provision_failures_before_error: 3,
            cloudflare_preference_window: Duration::from_secs(7),
            ssh_attempt_timeout: Duration::from_secs(12),
            ssh_keepalive_interval: Duration::from_secs(25),
            ssh_keepalive_max: 3,
            public_dns_initial_delay: Duration::from_millis(1200),
            public_dns_poll_interval: Duration::from_millis(1500),
            public_dns_timeout: Duration::from_secs(10),
        }
    }
}

/// Injectable backend seam for provisioning, edge discovery, SSH fallback providers,
/// extra root CA certificates (e.g. local self-signed mock edge cert), and test timings.
pub trait TunnelBackend: Send + Sync + 'static {
    fn provision(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<QuickTunnelCredentials, TunnelError>> + Send>>;

    fn discover_edge_addrs(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, TunnelError>> + Send>>;

    /// Optional SSH fallback providers raced alongside Cloudflare.
    /// Defaults to empty so offline Cloudflare-only test backends never touch external SSH hosts.
    fn ssh_providers(&self) -> Vec<Arc<dyn SshTunnelProvider>> {
        Vec::new()
    }

    /// Optional extra PEM-encoded root CA certificate(s) appended to `RootCertStore`
    /// for verifying test QUIC edge servers without bypassing TLS validation.
    fn extra_root_certs_pem(&self) -> Option<Vec<u8>> {
        None
    }

    /// Supervisor retry/timeout configuration.
    fn timings(&self) -> SupervisorTimings {
        SupervisorTimings::default()
    }

    /// Whether freshly provisioned Cloudflare `*.trycloudflare.com` hostnames should be verified
    /// for DNS propagation before declaring `Connected`. Defaults to `false` so hermetic offline
    /// mock-edge tests skip live DNS; [`DefaultTunnelBackend`] returns `true`.
    fn verify_public_dns_enabled(&self) -> bool {
        false
    }

    /// Single DNS readiness probe for a provisioned Cloudflare hostname (`attempt` is 0-based).
    /// Returns `Ok(true)` once at least one IP address resolves, `Ok(false)` on `NXDOMAIN`/empty.
    fn probe_public_hostname_dns(
        &self,
        _hostname: &str,
        _attempt: usize,
    ) -> Pin<Box<dyn Future<Output = Result<bool, TunnelError>> + Send>> {
        Box::pin(async { Ok(true) })
    }
}

/// Production `TunnelBackend` targeting live `api.trycloudflare.com`, Cloudflare Edge,
/// and the 3 live SSH fallback providers (`tunnl.gg`, `tunl.online`, `localhost.run`).
#[derive(Debug, Default)]
pub struct DefaultTunnelBackend;

impl TunnelBackend for DefaultTunnelBackend {
    fn provision(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<QuickTunnelCredentials, TunnelError>> + Send>> {
        Box::pin(provision_quick_tunnel())
    }

    fn discover_edge_addrs(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, TunnelError>> + Send>> {
        Box::pin(discover_edge_addrs())
    }

    fn ssh_providers(&self) -> Vec<Arc<dyn SshTunnelProvider>> {
        default_ssh_providers()
    }

    fn verify_public_dns_enabled(&self) -> bool {
        true
    }

    fn probe_public_hostname_dns(
        &self,
        hostname: &str,
        attempt: usize,
    ) -> Pin<Box<dyn Future<Output = Result<bool, TunnelError>> + Send>> {
        let hostname = hostname.to_string();
        Box::pin(async move {
            let ips = crate::discovery::probe_public_hostname_dns(&hostname, attempt).await?;
            Ok(!ips.is_empty())
        })
    }
}

/// Handle controlling a running persistent Quick Tunnel supervisor task.
pub struct QuickTunnelHandle {
    state: Arc<RwLock<RemoteTunnelState>>,
    active_conn: Arc<RwLock<Option<quinn::Connection>>>,
    shutdown_tx: watch::Sender<bool>,
    retry_tx: watch::Sender<u64>,
    task: Option<JoinHandle<()>>,
}

impl QuickTunnelHandle {
    /// Immediately wakes any backoff sleep, 60s outage probe, or parked fatal `Error` state.
    pub fn trigger_retry(&self) {
        self.retry_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    /// Reads the live QUIC RTT in milliseconds directly from the active `quinn::Connection`
    /// with zero extra network traffic. Returns `None` when not connected.
    pub fn current_rtt_ms(&self) -> Option<u32> {
        let guard = self.active_conn.read().ok()?;
        let conn = guard.as_ref()?;
        Some(u32::try_from(conn.rtt().as_millis()).unwrap_or(u32::MAX))
    }

    /// Returns a snapshot of the current `RemoteTunnelState` (with live RTT injected when connected).
    pub fn state(&self) -> RemoteTunnelState {
        let mut st = self
            .state
            .read()
            .map(|g| g.clone())
            .unwrap_or(RemoteTunnelState::Disabled);
        if let RemoteTunnelState::Connected { rtt_ms, .. } = &mut st
            && let Some(live) = self.current_rtt_ms()
        {
            *rtt_ms = Some(live);
        }
        st
    }

    /// Gracefully shuts down the Quick Tunnel supervisor (performing a bounded 2s
    /// `unregisterConnection` RPC + `connection.close(0u32.into(), b"")` and aborting
    /// active data streams).
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for QuickTunnelHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Spawns the persistent Cloudflare Quick Tunnel supervisor against live Cloudflare infrastructure.
pub fn spawn_quick_tunnel(
    origin: Arc<dyn TunnelOrigin>,
    on_event: Arc<dyn Fn(TunnelEvent) + Send + Sync>,
) -> QuickTunnelHandle {
    spawn_quick_tunnel_with_backend(origin, Arc::new(DefaultTunnelBackend), on_event)
}

/// Spawns the persistent Cloudflare Quick Tunnel supervisor with an injectable `TunnelBackend`
/// (usable by hermetic mock-edge tests and `dorat-server` manager tests).
pub fn spawn_quick_tunnel_with_backend(
    origin: Arc<dyn TunnelOrigin>,
    backend: Arc<dyn TunnelBackend>,
    on_event: Arc<dyn Fn(TunnelEvent) + Send + Sync>,
) -> QuickTunnelHandle {
    let state = Arc::new(RwLock::new(RemoteTunnelState::Disabled));
    let active_conn = Arc::new(RwLock::new(None));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (retry_tx, retry_rx) = watch::channel(0u64);

    let ctx = SupervisorContext {
        origin,
        backend,
        on_event,
        state: Arc::clone(&state),
        active_conn: Arc::clone(&active_conn),
        shutdown_rx,
        retry_rx,
    };

    let task = tokio::spawn(run_supervisor(ctx));

    QuickTunnelHandle {
        state,
        active_conn,
        shutdown_tx,
        retry_tx,
        task: Some(task),
    }
}

struct SupervisorContext {
    origin: Arc<dyn TunnelOrigin>,
    backend: Arc<dyn TunnelBackend>,
    on_event: Arc<dyn Fn(TunnelEvent) + Send + Sync>,
    state: Arc<RwLock<RemoteTunnelState>>,
    active_conn: Arc<RwLock<Option<quinn::Connection>>>,
    shutdown_rx: watch::Receiver<bool>,
    retry_rx: watch::Receiver<u64>,
}

impl SupervisorContext {
    fn set_state(&self, new_state: RemoteTunnelState) {
        let changed = match self.state.write() {
            Ok(mut guard) => {
                if *guard != new_state {
                    *guard = new_state.clone();
                    true
                } else {
                    false
                }
            }
            Err(_) => false,
        };
        if changed {
            (self.on_event)(TunnelEvent::StateChanged(new_state));
        }
    }

    fn log(&self, level: TunnelLogLevel, message: impl AsRef<str>) {
        let entry = TunnelLogEntry {
            timestamp_secs: unix_now_secs(),
            level,
            message: sanitize_log_message(message.as_ref()),
        };
        (self.on_event)(TunnelEvent::Log(entry));
    }

    fn set_active_conn(&self, conn: Option<quinn::Connection>) {
        if let Ok(mut guard) = self.active_conn.write() {
            *guard = conn;
        }
    }

    fn is_shutdown(&self) -> bool {
        *self.shutdown_rx.borrow()
    }

    /// Marks the current retry generation as observed BEFORE entering an error/backoff state
    /// so any subsequent `trigger_retry()` call is guaranteed not to be missed.
    fn sync_retry_marker(&mut self) {
        let _ = self.retry_rx.borrow_and_update();
    }

    /// Parks permanently until either shutdown or `trigger_retry()`.
    async fn wait_for_retry_or_shutdown(&mut self) -> WaitOutcome {
        loop {
            if self.is_shutdown() {
                return WaitOutcome::Shutdown;
            }
            tokio::select! {
                changed = self.shutdown_rx.changed() => {
                    if changed.is_err() || self.is_shutdown() {
                        return WaitOutcome::Shutdown;
                    }
                }
                changed = self.retry_rx.changed() => {
                    if changed.is_ok() {
                        return WaitOutcome::ManualRetry;
                    }
                    // Sender dropped — treat as shutdown.
                    return WaitOutcome::Shutdown;
                }
            }
        }
    }

    /// Sleeps for `delay`, waking early on shutdown or `trigger_retry()`.
    async fn sleep_interruptible(&mut self, delay: Duration) -> WaitOutcome {
        if self.is_shutdown() {
            return WaitOutcome::Shutdown;
        }
        if delay.is_zero() {
            return WaitOutcome::Elapsed;
        }
        let timer = tokio::time::sleep(delay);
        tokio::pin!(timer);
        loop {
            tokio::select! {
                _ = &mut timer => return WaitOutcome::Elapsed,
                changed = self.shutdown_rx.changed() => {
                    if changed.is_err() || self.is_shutdown() {
                        return WaitOutcome::Shutdown;
                    }
                }
                changed = self.retry_rx.changed() => {
                    if changed.is_ok() {
                        return WaitOutcome::ManualRetry;
                    }
                    return WaitOutcome::Shutdown;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitOutcome {
    Elapsed,
    ManualRetry,
    Shutdown,
}

enum RaceWinner {
    Cloudflare(Box<CloudflareReady>),
    Ssh(Box<dyn SshTunnelSession>),
    CycleFailed {
        cf_error: Option<TunnelError>,
        last_error: String,
    },
    Shutdown,
}

enum CfReconnectOutcome {
    Reconnected(Box<CloudflareReady>),
    FallbackToRace,
    Shutdown,
}

async fn run_supervisor(mut ctx: SupervisorContext) {
    let timings = ctx.backend.timings();
    let ssh_providers = ctx.backend.ssh_providers();
    let cf_only = ssh_providers.is_empty();
    let mut consecutive_failed_cycles: u32 = 0;
    let mut last_error_msg = String::new();

    'supervisor: loop {
        if ctx.is_shutdown() {
            break 'supervisor;
        }

        match race_providers(
            &mut ctx,
            &timings,
            &ssh_providers,
            consecutive_failed_cycles,
            &last_error_msg,
        )
        .await
        {
            RaceWinner::Shutdown => break 'supervisor,
            RaceWinner::CycleFailed {
                cf_error,
                last_error,
            } => {
                if cf_only && cf_error.as_ref().is_some_and(TunnelError::is_fatal) {
                    let msg = sanitize_log_message(&cf_error.unwrap().to_string());
                    ctx.log(TunnelLogLevel::Error, format!("Fatal tunnel error: {msg}"));
                    ctx.set_state(RemoteTunnelState::Error {
                        message: msg,
                        retry_in_secs: None,
                    });
                    match ctx.wait_for_retry_or_shutdown().await {
                        WaitOutcome::Shutdown => break 'supervisor,
                        WaitOutcome::ManualRetry | WaitOutcome::Elapsed => {
                            ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                            consecutive_failed_cycles = 0;
                            continue 'supervisor;
                        }
                    }
                }

                let cf_retry_after = cf_error.as_ref().and_then(TunnelError::retry_after);
                let is_perm_reg = cf_only
                    && cf_error
                        .as_ref()
                        .is_some_and(TunnelError::is_permanent_registration_error);
                consecutive_failed_cycles = consecutive_failed_cycles.saturating_add(1);
                last_error_msg = sanitize_log_message(&last_error);

                if consecutive_failed_cycles >= timings.max_provision_failures_before_error {
                    let is_provision_err = matches!(
                        cf_error,
                        Some(
                            TunnelError::ProvisionHttpStatus { .. }
                                | TunnelError::ProvisionApi { .. }
                                | TunnelError::ProvisionInvalidResponse(_)
                                | TunnelError::ProvisionNetwork(_)
                                | TunnelError::ProvisionTimeout
                        )
                    );
                    let prefix = if cf_only && is_provision_err {
                        "Unable to reach Cloudflare"
                    } else if cf_only {
                        "Unable to establish Cloudflare tunnel"
                    } else {
                        "Unable to establish remote tunnel"
                    };
                    let error_msg = sanitize_log_message(&format!("{prefix}: {last_error_msg}"));
                    ctx.log(TunnelLogLevel::Error, &error_msg);
                    ctx.set_state(RemoteTunnelState::Error {
                        message: error_msg,
                        retry_in_secs: Some(timings.outage_retry_in_secs),
                    });
                    let delay = cf_retry_after
                        .map(|d| d.max(timings.outage_probe_interval))
                        .unwrap_or(timings.outage_probe_interval);
                    match ctx.sleep_interruptible(delay).await {
                        WaitOutcome::Shutdown => break 'supervisor,
                        WaitOutcome::ManualRetry => {
                            ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                            consecutive_failed_cycles = 0;
                        }
                        WaitOutcome::Elapsed => {}
                    }
                } else {
                    let delay = if is_perm_reg {
                        ctx.log(
                            TunnelLogLevel::Error,
                            format!(
                                "Registration rejected permanently ({last_error_msg}); re-provisioning"
                            ),
                        );
                        timings.reprovision_cooldown
                    } else {
                        let label = if cf_only {
                            "Provisioning failed"
                        } else {
                            "All tunnel providers failed"
                        };
                        ctx.log(
                            TunnelLogLevel::Warn,
                            format!(
                                "{label} (attempt {consecutive_failed_cycles}): {last_error_msg}"
                            ),
                        );
                        let exp_shift = consecutive_failed_cycles.saturating_sub(1).min(4);
                        let exp_delay = timings
                            .provision_backoff_base
                            .saturating_mul(1u32 << exp_shift);
                        cf_retry_after
                            .map(|d| d.max(exp_delay))
                            .unwrap_or(exp_delay)
                    };

                    ctx.set_state(RemoteTunnelState::Reconnecting {
                        provider: None,
                        public_url: None,
                        stage: TunnelStage::Backoff,
                        progress_pct: 15,
                        attempt: consecutive_failed_cycles,
                        last_error: last_error_msg.clone(),
                    });
                    match ctx.sleep_interruptible(delay).await {
                        WaitOutcome::Shutdown => break 'supervisor,
                        WaitOutcome::ManualRetry => {
                            ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                            consecutive_failed_cycles = 0;
                        }
                        WaitOutcome::Elapsed => {}
                    }
                }
                continue 'supervisor;
            }
            RaceWinner::Ssh(session) => {
                consecutive_failed_cycles = 0;
                last_error_msg.clear();
                ctx.sync_retry_marker();

                let provider = session.provider();
                let public_url = session.public_url();
                let initial_rtt_ms = session.initial_rtt_ms();

                session.activate();
                ctx.set_active_conn(None);
                ctx.log(
                    TunnelLogLevel::Info,
                    format!(
                        "Connected via SSH fallback {} ({})",
                        provider.display_name(),
                        public_url
                    ),
                );
                ctx.set_state(RemoteTunnelState::Connected {
                    provider: Some(provider),
                    public_url,
                    edge_colo: None,
                    rtt_ms: initial_rtt_ms,
                });

                let wait_closed = session.wait_closed();
                let closed_res = tokio::select! {
                    biased;
                    _ = wait_shutdown(&mut ctx.shutdown_rx) => {
                        session.shutdown().await;
                        break 'supervisor;
                    }
                    res = wait_closed => res,
                };

                session.shutdown().await;

                last_error_msg = match closed_res {
                    Ok(()) => "SSH tunnel closed by remote".to_string(),
                    Err(err) => sanitize_log_message(&err.to_string()),
                };
                ctx.log(
                    TunnelLogLevel::Warn,
                    format!(
                        "Active SSH tunnel ({}) interrupted: {last_error_msg}",
                        provider.display_name()
                    ),
                );
                ctx.set_state(RemoteTunnelState::Reconnecting {
                    provider: Some(provider),
                    public_url: None,
                    stage: TunnelStage::Backoff,
                    progress_pct: 15,
                    attempt: 1,
                    last_error: last_error_msg.clone(),
                });

                match ctx.sleep_interruptible(timings.reconnect_backoff_base).await {
                    WaitOutcome::Shutdown => break 'supervisor,
                    WaitOutcome::ManualRetry => {
                        ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                    }
                    WaitOutcome::Elapsed => {}
                }
                continue 'supervisor;
            }
            RaceWinner::Cloudflare(mut cf_ready) => {
                consecutive_failed_cycles = 0;
                last_error_msg.clear();
                ctx.sync_retry_marker();

                'cf_active: loop {
                    let public_url = cf_ready.cursor.creds.public_url();
                    ctx.set_active_conn(Some(cf_ready.quic_conn.inner_connection()));
                    ctx.log(
                        TunnelLogLevel::Info,
                        format!(
                            "Connected via {} (colo {}, RTT {} ms)",
                            cf_ready.edge_addr,
                            cf_ready.edge_colo.as_deref().unwrap_or("unknown"),
                            cf_ready.initial_rtt_ms,
                        ),
                    );
                    ctx.set_state(RemoteTunnelState::Connected {
                        provider: Some(TunnelProvider::Cloudflare),
                        public_url: public_url.clone(),
                        edge_colo: cf_ready.edge_colo.clone(),
                        rtt_ms: Some(cf_ready.initial_rtt_ms),
                    });

                    let serve_res = serve_data_streams(
                        &cf_ready.quic_conn,
                        cf_ready.cursor.creds.hostname.clone(),
                        Arc::clone(&ctx.origin),
                        ctx.shutdown_rx.clone(),
                    )
                    .await;

                    ctx.set_active_conn(None);

                    if ctx.is_shutdown() {
                        graceful_close_cloudflare(
                            cf_ready.quic_conn,
                            cf_ready.rpc,
                            timings.graceful_unregister_timeout,
                        )
                        .await;
                        break 'supervisor;
                    }

                    cf_ready.quic_conn.close();
                    drop(cf_ready.rpc);

                    let drop_err = match serve_res {
                        Ok(()) => {
                            TunnelError::QuicConnection("QUIC data loop exited unexpectedly".into())
                        }
                        Err(err) => err,
                    };

                    match fast_reconnect_cloudflare(
                        &mut ctx,
                        &timings,
                        cf_ready.cursor,
                        drop_err,
                        &mut last_error_msg,
                    )
                    .await
                    {
                        CfReconnectOutcome::Reconnected(next_ready) => {
                            cf_ready = next_ready;
                            continue 'cf_active;
                        }
                        CfReconnectOutcome::FallbackToRace => {
                            continue 'supervisor;
                        }
                        CfReconnectOutcome::Shutdown => {
                            break 'supervisor;
                        }
                    }
                }
            }
        }
    }

    ctx.set_active_conn(None);
    ctx.log(
        TunnelLogLevel::Info,
        if cf_only {
            "Cloudflare Quick Tunnel stopped"
        } else {
            "Remote tunnel stopped"
        },
    );
    ctx.set_state(RemoteTunnelState::Disabled);
}

async fn fast_reconnect_cloudflare(
    ctx: &mut SupervisorContext,
    timings: &SupervisorTimings,
    mut cursor: crate::cloudflare_attempt::CloudflareCursor,
    initial_err: TunnelError,
    last_error_msg: &mut String,
) -> CfReconnectOutcome {
    let public_url = cursor.creds.public_url();
    let mut attempt: u32 = 0;
    let mut pending_err = initial_err;

    loop {
        *last_error_msg = sanitize_log_message(&pending_err.to_string());
        if pending_err.is_permanent_registration_error() {
            ctx.log(
                TunnelLogLevel::Warn,
                format!(
                    "Cloudflare registration permanently rejected ({last_error_msg}); re-racing"
                ),
            );
            return CfReconnectOutcome::FallbackToRace;
        }

        attempt = attempt.saturating_add(1);
        if attempt > timings.max_reconnect_attempts {
            ctx.log(
                TunnelLogLevel::Warn,
                format!(
                    "Cloudflare channel failed after {} retries ({last_error_msg}); re-racing",
                    timings.max_reconnect_attempts
                ),
            );
            return CfReconnectOutcome::FallbackToRace;
        }

        ctx.log(
            TunnelLogLevel::Warn,
            format!(
                "Cloudflare channel interrupted (retry {}/{}): {last_error_msg}",
                attempt, timings.max_reconnect_attempts
            ),
        );

        let exp_shift = attempt.saturating_sub(1).min(4);
        let mut delay = timings
            .reconnect_backoff_base
            .saturating_mul(1u32 << exp_shift)
            .min(timings.reconnect_max_backoff);
        if let Some(advised) = pending_err.retry_after() {
            let clamped = advised
                .max(timings.reconnect_backoff_base)
                .min(timings.reconnect_max_backoff);
            delay = delay.max(clamped);
        }

        ctx.set_state(RemoteTunnelState::Reconnecting {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: Some(public_url.clone()),
            stage: TunnelStage::Backoff,
            progress_pct: 40,
            attempt,
            last_error: last_error_msg.clone(),
        });

        match ctx.sleep_interruptible(delay).await {
            WaitOutcome::Shutdown => return CfReconnectOutcome::Shutdown,
            WaitOutcome::ManualRetry => {
                ctx.log(TunnelLogLevel::Info, "Manual retry requested");
            }
            WaitOutcome::Elapsed => {}
        }

        let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
        let backend_ref = Arc::clone(&ctx.backend);
        let mut shutdown_clone = ctx.shutdown_rx.clone();
        let connect_res = {
            let connect_fut = connect_with_cursor(
                &mut cursor,
                AttemptCtx {
                    backend: &backend_ref,
                    timings,
                    progress_tx: &progress_tx,
                    shutdown_rx: &mut shutdown_clone,
                },
                false, // skip DNS verification on fast same-credential reconnect
                true,
                u8::try_from(attempt).unwrap_or(u8::MAX),
            );
            tokio::pin!(connect_fut);
            let mut progress_closed = false;
            loop {
                tokio::select! {
                    res = &mut connect_fut => break res,
                    ev = progress_rx.recv(), if !progress_closed => match ev {
                        Some(CfProgressEvent::Stage {
                            stage,
                            progress_pct,
                            ..
                        }) => {
                            ctx.set_state(RemoteTunnelState::Reconnecting {
                                provider: Some(TunnelProvider::Cloudflare),
                                public_url: Some(public_url.clone()),
                                stage,
                                progress_pct,
                                attempt,
                                last_error: last_error_msg.clone(),
                            });
                        }
                        Some(CfProgressEvent::Log { level, message }) => ctx.log(level, message),
                        None => progress_closed = true,
                    },
                }
            }
        };
        drop(progress_tx);
        while let Ok(ev) = progress_rx.try_recv() {
            match ev {
                CfProgressEvent::Stage {
                    stage,
                    progress_pct,
                    ..
                } => {
                    ctx.set_state(RemoteTunnelState::Reconnecting {
                        provider: Some(TunnelProvider::Cloudflare),
                        public_url: Some(public_url.clone()),
                        stage,
                        progress_pct,
                        attempt,
                        last_error: last_error_msg.clone(),
                    });
                }
                CfProgressEvent::Log { level, message } => ctx.log(level, message),
            }
        }

        if ctx.is_shutdown() {
            if let Ok(conn) = connect_res {
                graceful_close_cloudflare(conn.quic_conn, conn.rpc, timings.graceful_unregister_timeout)
                    .await;
            }
            return CfReconnectOutcome::Shutdown;
        }

        match connect_res {
            Ok(conn) => {
                return CfReconnectOutcome::Reconnected(Box::new(CloudflareReady {
                    cursor,
                    quic_conn: conn.quic_conn,
                    rpc: conn.rpc,
                    edge_addr: conn.edge_addr,
                    edge_colo: conn.edge_colo,
                    initial_rtt_ms: conn.initial_rtt_ms,
                }));
            }
            Err(err) => pending_err = err,
        }
    }
}

async fn abort_cf_task(cf_task: &mut Option<JoinHandle<Result<CloudflareReady, TunnelError>>>) {
    if let Some(handle) = cf_task.take() {
        handle.abort();
        if let Ok(Ok(cf_ready)) = handle.await {
            cf_ready.quic_conn.close();
            drop(cf_ready.rpc);
        }
    }
}

type SshConnectAttempt = (
    TunnelProvider,
    Result<Box<dyn SshTunnelSession>, TunnelError>,
);

async fn abort_and_shutdown_ssh_tasks(ssh_tasks: &mut JoinSet<SshConnectAttempt>) {
    ssh_tasks.abort_all();
    while let Some(res) = ssh_tasks.join_next().await {
        if let Ok((_, Ok(session))) = res {
            session.shutdown().await;
        }
    }
}

/// Returns `true` for SSH tunnel providers that forward browser `fetch`/CORS and WebSocket
/// requests directly without injecting an anti-phishing browser warning redirect.
fn is_browser_direct_ssh_provider(provider: TunnelProvider) -> bool {
    !matches!(provider, TunnelProvider::TunnlGg)
}

async fn race_providers(
    ctx: &mut SupervisorContext,
    timings: &SupervisorTimings,
    ssh_providers: &[Arc<dyn SshTunnelProvider>],
    consecutive_failed_cycles: u32,
    last_error_msg: &str,
) -> RaceWinner {
    let cf_only = ssh_providers.is_empty();
    let initial_detail = if cf_only {
        "Requesting tunnel from Cloudflare..."
    } else {
        "Connecting (Cloudflare + SSH fallback)..."
    };
    if consecutive_failed_cycles == 0 {
        ctx.set_state(RemoteTunnelState::Connecting {
            stage: TunnelStage::Provisioning,
            progress_pct: 15,
            detail: initial_detail.to_string(),
        });
    } else {
        ctx.set_state(RemoteTunnelState::Reconnecting {
            provider: None,
            public_url: None,
            stage: TunnelStage::Provisioning,
            progress_pct: 15,
            attempt: consecutive_failed_cycles,
            last_error: last_error_msg.to_string(),
        });
    }
    if !cf_only {
        ctx.log(
            TunnelLogLevel::Info,
            format!(
                "Starting tunnel race (Cloudflare + {} SSH fallback provider(s))...",
                ssh_providers.len()
            ),
        );
    }

    let (cf_progress_tx, mut cf_progress_rx) = mpsc::unbounded_channel();
    let mut cf_progress_closed = false;

    let mut cf_task: Option<JoinHandle<Result<CloudflareReady, TunnelError>>> = Some(tokio::spawn(
        connect_fresh(
            Arc::clone(&ctx.backend),
            timings.clone(),
            cf_progress_tx,
            ctx.shutdown_rx.clone(),
        ),
    ));

    let ssh_cfg = SshTunnelConfig {
        attempt_timeout: timings.ssh_attempt_timeout,
        keepalive_interval: timings.ssh_keepalive_interval,
        keepalive_max: timings.ssh_keepalive_max,
    };
    let mut ssh_tasks: JoinSet<SshConnectAttempt> = JoinSet::new();
    let mut remaining_preferred_ssh: usize = 0;
    for provider in ssh_providers {
        let provider = Arc::clone(provider);
        let origin = Arc::clone(&ctx.origin);
        let cfg = ssh_cfg.clone();
        let kind = provider.provider();
        if is_browser_direct_ssh_provider(kind) {
            remaining_preferred_ssh += 1;
        }
        ssh_tasks.spawn(async move {
            let res = provider.connect(origin, cfg).await;
            (kind, res)
        });
    }

    let mut standby_ssh: Option<Box<dyn SshTunnelSession>> = None;
    let mut standby_is_preferred = false;
    let mut standby_closed_fut: Option<SshClosedFuture> = None;
    let mut standby_dropped = false;
    let mut cf_failed: Option<TunnelError> = None;
    let mut last_ssh_err: Option<String> = None;
    let mut preference_window_elapsed = false;

    let pref_timer = tokio::time::sleep(timings.cloudflare_preference_window);
    tokio::pin!(pref_timer);

    let build_cycle_failed = |cf_failed: Option<TunnelError>, last_ssh_err: &Option<String>| {
        let msg = match (&cf_failed, last_ssh_err) {
            (Some(cf), Some(ssh)) => format!("Cloudflare: {cf}; SSH: {ssh}"),
            (Some(cf), None) => {
                if cf_only {
                    cf.to_string()
                } else {
                    format!("Cloudflare: {cf}")
                }
            }
            (None, Some(ssh)) => format!("SSH: {ssh}"),
            (None, None) => "all tunnel candidates failed".to_string(),
        };
        RaceWinner::CycleFailed {
            cf_error: cf_failed,
            last_error: msg,
        }
    };

    loop {
        if ctx.is_shutdown() {
            abort_cf_task(&mut cf_task).await;
            abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
            drop(standby_closed_fut.take());
            if let Some(standby) = standby_ssh.take() {
                standby.shutdown().await;
            }
            return RaceWinner::Shutdown;
        }

        tokio::select! {
            biased;
            _ = wait_shutdown(&mut ctx.shutdown_rx) => {
                abort_cf_task(&mut cf_task).await;
                abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
                drop(standby_closed_fut.take());
                if let Some(standby) = standby_ssh.take() {
                    standby.shutdown().await;
                }
                return RaceWinner::Shutdown;
            }
            closed_res = async { standby_closed_fut.as_mut().expect("standby guarded").await }, if standby_closed_fut.is_some() => {
                standby_closed_fut = None;
                standby_is_preferred = false;
                let dropped_provider = standby_ssh
                    .as_ref()
                    .map(|s| s.provider().display_name())
                    .unwrap_or("SSH");
                if let Some(standby) = standby_ssh.take() {
                    standby.shutdown().await;
                }
                standby_dropped = true;
                let msg = match closed_res {
                    Ok(()) => "closed by remote".to_string(),
                    Err(err) => sanitize_log_message(&err.to_string()),
                };
                ctx.log(
                    TunnelLogLevel::Warn,
                    format!("Standby SSH ({dropped_provider}) dropped during wait window: {msg}"),
                );
                last_ssh_err = Some(format!("{dropped_provider}: {msg}"));
                if (cf_failed.is_some() || preference_window_elapsed) && ssh_tasks.is_empty() {
                    abort_cf_task(&mut cf_task).await;
                    abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
                    return build_cycle_failed(cf_failed.take(), &last_ssh_err);
                }
            }
            progress = cf_progress_rx.recv(), if !cf_progress_closed => {
                match progress {
                    Some(CfProgressEvent::Stage { stage, progress_pct, detail }) => {
                        if consecutive_failed_cycles == 0 {
                            ctx.set_state(RemoteTunnelState::Connecting {
                                stage,
                                progress_pct,
                                detail,
                            });
                        } else {
                            ctx.set_state(RemoteTunnelState::Reconnecting {
                                provider: None,
                                public_url: None,
                                stage,
                                progress_pct,
                                attempt: consecutive_failed_cycles,
                                last_error: last_error_msg.to_string(),
                            });
                        }
                    }
                    Some(CfProgressEvent::Log { level, message }) => {
                        ctx.log(level, message);
                    }
                    None => {
                        cf_progress_closed = true;
                    }
                }
            }
            cf_join = async { cf_task.as_mut().expect("cf_task guarded").await }, if cf_task.is_some() => {
                cf_task = None;
                match cf_join {
                    Ok(Ok(cf_ready)) => {
                        abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
                        drop(standby_closed_fut.take());
                        if let Some(standby) = standby_ssh.take() {
                            standby.shutdown().await;
                        }
                        return RaceWinner::Cloudflare(Box::new(cf_ready));
                    }
                    Ok(Err(err)) => {
                        if !cf_only {
                            ctx.log(
                                TunnelLogLevel::Warn,
                                format!(
                                    "Cloudflare attempt failed: {}",
                                    sanitize_log_message(&err.to_string())
                                ),
                            );
                        }
                        cf_failed = Some(err);
                        if standby_ssh.is_some()
                            && (standby_is_preferred
                                || remaining_preferred_ssh == 0
                                || ssh_tasks.is_empty()
                                || preference_window_elapsed)
                        {
                            let standby = standby_ssh.take().expect("standby checked");
                            drop(standby_closed_fut.take());
                            abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
                            return RaceWinner::Ssh(standby);
                        }
                        if ssh_tasks.is_empty() {
                            return build_cycle_failed(cf_failed.take(), &last_ssh_err);
                        }
                    }
                    Err(join_err) => {
                        let err = TunnelError::QuicConnect(format!(
                            "Cloudflare task failed: {join_err}"
                        ));
                        ctx.log(TunnelLogLevel::Warn, err.to_string());
                        cf_failed = Some(err);
                        if standby_ssh.is_some()
                            && (standby_is_preferred
                                || remaining_preferred_ssh == 0
                                || ssh_tasks.is_empty()
                                || preference_window_elapsed)
                        {
                            let standby = standby_ssh.take().expect("standby checked");
                            drop(standby_closed_fut.take());
                            abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
                            return RaceWinner::Ssh(standby);
                        }
                        if ssh_tasks.is_empty() {
                            return build_cycle_failed(cf_failed.take(), &last_ssh_err);
                        }
                    }
                }
            }
            joined = ssh_tasks.join_next(), if !ssh_tasks.is_empty() => {
                match joined {
                    Some(Ok((provider, Ok(session)))) => {
                        let preferred = is_browser_direct_ssh_provider(provider);
                        if preferred {
                            remaining_preferred_ssh = remaining_preferred_ssh.saturating_sub(1);
                        }
                        let can_promote_now = (cf_failed.is_some() || preference_window_elapsed)
                            && (preferred || remaining_preferred_ssh == 0 || ssh_tasks.is_empty());
                        if preferred {
                            if can_promote_now {
                                drop(standby_closed_fut.take());
                                if let Some(prev) = standby_ssh.take() {
                                    prev.shutdown().await;
                                }
                                abort_cf_task(&mut cf_task).await;
                                abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
                                return RaceWinner::Ssh(session);
                            } else if standby_is_preferred {
                                session.shutdown().await;
                            } else {
                                drop(standby_closed_fut.take());
                                if let Some(prev) = standby_ssh.take() {
                                    prev.shutdown().await;
                                }
                                ctx.log(
                                    TunnelLogLevel::Info,
                                    format!(
                                        "Standby SSH ready via {} ({}); waiting for Cloudflare...",
                                        provider.display_name(),
                                        session.public_url()
                                    ),
                                );
                                standby_closed_fut = Some(session.wait_closed());
                                standby_ssh = Some(session);
                                standby_is_preferred = true;
                                abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
                            }
                        } else if standby_ssh.is_some() {
                            session.shutdown().await;
                        } else if can_promote_now {
                            abort_cf_task(&mut cf_task).await;
                            abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
                            return RaceWinner::Ssh(session);
                        } else {
                            let wait_msg = if remaining_preferred_ssh > 0 {
                                "waiting for browser-compatible tunnel..."
                            } else {
                                "waiting for Cloudflare..."
                            };
                            ctx.log(
                                TunnelLogLevel::Info,
                                format!(
                                    "Standby SSH ready via {} ({}); {wait_msg}",
                                    provider.display_name(),
                                    session.public_url()
                                ),
                            );
                            standby_closed_fut = Some(session.wait_closed());
                            standby_ssh = Some(session);
                            standby_is_preferred = false;
                            if remaining_preferred_ssh == 0 {
                                abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
                            }
                        }
                    }
                    Some(Ok((provider, Err(err)))) => {
                        if is_browser_direct_ssh_provider(provider) {
                            remaining_preferred_ssh = remaining_preferred_ssh.saturating_sub(1);
                        }
                        let msg = sanitize_log_message(&err.to_string());
                        ctx.log(
                            TunnelLogLevel::Warn,
                            format!("SSH {} failed: {msg}", provider.display_name()),
                        );
                        last_ssh_err = Some(format!("{}: {msg}", provider.display_name()));
                        if (cf_failed.is_some() || preference_window_elapsed)
                            && (remaining_preferred_ssh == 0 || ssh_tasks.is_empty())
                        {
                            if let Some(standby) = standby_ssh.take() {
                                drop(standby_closed_fut.take());
                                abort_cf_task(&mut cf_task).await;
                                abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
                                return RaceWinner::Ssh(standby);
                            }
                            if ssh_tasks.is_empty() && cf_failed.is_some() {
                                return build_cycle_failed(cf_failed.take(), &last_ssh_err);
                            }
                        }
                    }
                    Some(Err(join_err)) => {
                        let msg = sanitize_log_message(&format!("SSH task failed: {join_err}"));
                        last_ssh_err = Some(msg);
                        if (cf_failed.is_some() || preference_window_elapsed) && ssh_tasks.is_empty()
                        {
                            if let Some(standby) = standby_ssh.take() {
                                drop(standby_closed_fut.take());
                                abort_cf_task(&mut cf_task).await;
                                return RaceWinner::Ssh(standby);
                            }
                            if cf_failed.is_some() {
                                return build_cycle_failed(cf_failed.take(), &last_ssh_err);
                            }
                        }
                    }
                    None => {}
                }
            }
            _ = &mut pref_timer, if !preference_window_elapsed && !cf_only => {
                preference_window_elapsed = true;
                if let Some(standby) = standby_ssh.take() {
                    drop(standby_closed_fut.take());
                    abort_cf_task(&mut cf_task).await;
                    abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
                    return RaceWinner::Ssh(standby);
                }
                if standby_dropped && ssh_tasks.is_empty() {
                    abort_cf_task(&mut cf_task).await;
                    return build_cycle_failed(cf_failed.take(), &last_ssh_err);
                }
                if cf_failed.is_some() && ssh_tasks.is_empty() {
                    return build_cycle_failed(cf_failed.take(), &last_ssh_err);
                }
            }
        }
    }
}

pub(crate) async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Strips newlines/control characters and caps tunnel log messages to `<= 200` chars.
pub fn sanitize_log_message(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_LOG_MESSAGE_CHARS));
    let mut prev_space = false;
    for ch in raw.chars() {
        let mapped = if ch == '\r' || ch == '\n' || ch == '\t' || ch.is_control() {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if cleaned.is_empty() || prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if cleaned.chars().count() >= MAX_LOG_MESSAGE_CHARS {
            break;
        }
        cleaned.push(mapped);
    }
    while cleaned.ends_with(' ') {
        cleaned.pop();
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_log_message_strips_newlines_and_caps_length() {
        let noisy = format!("line1\r\nline2\t{}", "a".repeat(250));
        let clean = sanitize_log_message(&noisy);
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\r'));
        assert!(clean.chars().count() <= MAX_LOG_MESSAGE_CHARS);
        assert!(clean.starts_with("line1 line2 "));
    }

    #[test]
    fn test_edge_race_defaults() {
        assert_eq!(EDGE_RACE_CONCURRENCY, 4);
        assert_eq!(EDGE_RACE_STAGGER, Duration::from_millis(25));
        let timings = SupervisorTimings::default();
        assert_eq!(timings.edge_race_concurrency, 4);
        assert_eq!(timings.edge_race_stagger, Duration::from_millis(25));
    }

    #[test]
    fn test_consume_winning_edge_preserves_untested_and_losing_order() {
        let addrs: Vec<SocketAddr> = (1..=6)
            .map(|p| format!("127.0.0.1:{}", 7840 + p).parse().unwrap())
            .collect();

        // Winner is index 2 within batch 0..4: only addrs[2] is consumed; others stay in order.
        let mut pool = addrs.clone();
        let mut next_idx = 0usize;
        consume_winning_edge(&mut pool, &mut next_idx, 2);
        assert_eq!(next_idx, 1);
        assert_eq!(pool[0], addrs[2]);
        assert_eq!(
            &pool[next_idx..],
            &[addrs[0], addrs[1], addrs[3], addrs[4], addrs[5]]
        );

        // Next winner is index 1 (original addrs[0]): remaining keeps exact order.
        consume_winning_edge(&mut pool, &mut next_idx, 1);
        assert_eq!(next_idx, 2);
        assert_eq!(pool[1], addrs[0]);
        assert_eq!(&pool[next_idx..], &[addrs[1], addrs[3], addrs[4], addrs[5]]);

        // Winner inside second batch (after first batch 0..4 failed and next_idx advanced to 4).
        let mut pool2 = addrs.clone();
        let mut next_idx2 = 4usize;
        consume_winning_edge(&mut pool2, &mut next_idx2, 5);
        assert_eq!(next_idx2, 5);
        assert_eq!(pool2[4], addrs[5]);
        assert_eq!(&pool2[next_idx2..], &[addrs[4]]);
    }
}
