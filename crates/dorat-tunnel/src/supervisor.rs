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
use crate::capnp_wire::TunnelAuth;
use crate::discovery::discover_edge_addrs;
use crate::error::TunnelError;
use crate::quic::{DEFAULT_HANDSHAKE_TIMEOUT, QuicBidiStream, QuicConnection};
use crate::rpc::{DEFAULT_RPC_TIMEOUT, TunnelRpcClient, default_connection_options};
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

async fn run_supervisor(ctx: SupervisorContext) {
    let timings = ctx.backend.timings();
    let ssh_providers = ctx.backend.ssh_providers();
    if ssh_providers.is_empty() {
        run_cloudflare_only_supervisor(ctx, timings).await;
    } else {
        run_multi_provider_supervisor(ctx, timings, ssh_providers).await;
    }
}

async fn run_cloudflare_only_supervisor(mut ctx: SupervisorContext, timings: SupervisorTimings) {
    let mut current_creds: Option<QuickTunnelCredentials> = None;
    let mut edge_addrs: Vec<SocketAddr> = Vec::new();
    let mut next_edge_idx: usize = 0;

    let mut consecutive_provision_failures: u32 = 0;
    let mut consecutive_failed_cycles: u32 = 0;
    let mut reconnect_attempts_with_creds: u32 = 0;
    let mut edupconn_rotations: u32 = 0;
    let mut last_error_msg = String::new();

    'supervisor: loop {
        if ctx.is_shutdown() {
            break 'supervisor;
        }

        // ====================================================================
        // Phase 1: Provision Quick Tunnel credentials (only when we have none)
        // ====================================================================
        if current_creds.is_none() {
            if consecutive_provision_failures == 0 {
                ctx.set_state(RemoteTunnelState::Connecting {
                    stage: TunnelStage::Provisioning,
                    progress_pct: 15,
                    detail: "Requesting tunnel from Cloudflare...".to_string(),
                });
            } else {
                ctx.set_state(RemoteTunnelState::Reconnecting {
                    provider: None,
                    public_url: None,
                    stage: TunnelStage::Provisioning,
                    progress_pct: 15,
                    attempt: consecutive_provision_failures,
                    last_error: last_error_msg.clone(),
                });
            }
            ctx.log(
                TunnelLogLevel::Info,
                "Requesting tunnel from api.trycloudflare.com...",
            );

            let provision_fut = ctx.backend.provision();
            let provision_res = tokio::select! {
                res = provision_fut => res,
                _ = wait_shutdown(&mut ctx.shutdown_rx) => break 'supervisor,
            };

            match provision_res {
                Ok(creds) => {
                    consecutive_provision_failures = 0;
                    reconnect_attempts_with_creds = 0;
                    edupconn_rotations = 0;
                    ctx.log(
                        TunnelLogLevel::Info,
                        format!("Assigned {}", creds.public_url()),
                    );
                    current_creds = Some(creds);
                }
                Err(err) if err.is_fatal() => {
                    let msg = sanitize_log_message(&err.to_string());
                    ctx.log(TunnelLogLevel::Error, format!("Fatal tunnel error: {msg}"));
                    ctx.set_state(RemoteTunnelState::Error {
                        message: msg,
                        retry_in_secs: None,
                    });
                    match ctx.wait_for_retry_or_shutdown().await {
                        WaitOutcome::Shutdown => break 'supervisor,
                        WaitOutcome::ManualRetry | WaitOutcome::Elapsed => {
                            ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                            consecutive_provision_failures = 0;
                            consecutive_failed_cycles = 0;
                            reconnect_attempts_with_creds = 0;
                            edge_addrs.clear();
                            next_edge_idx = 0;
                            continue 'supervisor;
                        }
                    }
                }
                Err(err) => {
                    consecutive_provision_failures =
                        consecutive_provision_failures.saturating_add(1);
                    last_error_msg = sanitize_log_message(&err.to_string());

                    if consecutive_provision_failures >= timings.max_provision_failures_before_error
                    {
                        let error_msg = sanitize_log_message(&format!(
                            "Unable to reach Cloudflare: {last_error_msg}"
                        ));
                        ctx.log(TunnelLogLevel::Error, &error_msg);
                        ctx.set_state(RemoteTunnelState::Error {
                            message: error_msg,
                            retry_in_secs: Some(timings.outage_retry_in_secs),
                        });
                        let delay = err
                            .retry_after()
                            .map(|d| d.max(timings.outage_probe_interval))
                            .unwrap_or(timings.outage_probe_interval);
                        match ctx.sleep_interruptible(delay).await {
                            WaitOutcome::Shutdown => break 'supervisor,
                            WaitOutcome::ManualRetry => {
                                ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                                consecutive_provision_failures = 0;
                                consecutive_failed_cycles = 0;
                            }
                            WaitOutcome::Elapsed => {}
                        }
                    } else {
                        ctx.log(
                            TunnelLogLevel::Warn,
                            format!(
                                "Provisioning failed (attempt {}): {last_error_msg}",
                                consecutive_provision_failures
                            ),
                        );
                        let exp_shift = consecutive_provision_failures.saturating_sub(1).min(4);
                        let exp_delay = timings
                            .provision_backoff_base
                            .saturating_mul(1u32 << exp_shift);
                        let delay = err.retry_after().map(|d| d.max(exp_delay)).unwrap_or(exp_delay);

                        ctx.set_state(RemoteTunnelState::Reconnecting {
                            provider: None,
                            public_url: None,
                            stage: TunnelStage::Backoff,
                            progress_pct: 15,
                            attempt: consecutive_provision_failures,
                            last_error: last_error_msg.clone(),
                        });
                        match ctx.sleep_interruptible(delay).await {
                            WaitOutcome::Shutdown => break 'supervisor,
                            WaitOutcome::ManualRetry => {
                                ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                                consecutive_provision_failures = 0;
                            }
                            WaitOutcome::Elapsed => {}
                        }
                    }
                    continue 'supervisor;
                }
            }
        }

        // ====================================================================
        // Phase 2: Discover edge -> QUIC handshake -> Cap'n Proto Register -> Serve
        // ====================================================================
        let creds = current_creds.as_ref().expect("creds populated in Phase 1");
        let public_url = creds.public_url();

        // Step 2a: Edge discovery (if cache empty or exhausted)
        if edge_addrs.is_empty() || next_edge_idx >= edge_addrs.len() {
            emit_phase2_state(
                &ctx,
                reconnect_attempts_with_creds,
                &public_url,
                TunnelStage::DiscoveringEdge,
                40,
                "Discovering Cloudflare edge nodes...",
                &last_error_msg,
            );

            let discover_fut = ctx.backend.discover_edge_addrs();
            let discover_res = tokio::select! {
                res = discover_fut => res,
                _ = wait_shutdown(&mut ctx.shutdown_rx) => break 'supervisor,
            };

            match discover_res {
                Ok(addrs) if !addrs.is_empty() => {
                    ctx.log(
                        TunnelLogLevel::Info,
                        format!("Discovered {} edge address(es)", addrs.len()),
                    );
                    edge_addrs = addrs;
                    next_edge_idx = 0;
                }
                Ok(_) => {
                    let err = TunnelError::Discovery("edge discovery returned zero addresses".into());
                    match handle_phase2_failure(
                        &mut ctx,
                        &timings,
                        err,
                        &mut current_creds,
                        &mut edge_addrs,
                        &mut next_edge_idx,
                        &mut reconnect_attempts_with_creds,
                        &mut consecutive_failed_cycles,
                        &mut last_error_msg,
                    )
                    .await
                    {
                        Phase2Action::Continue => continue 'supervisor,
                        Phase2Action::Shutdown => break 'supervisor,
                    }
                }
                Err(err) => {
                    match handle_phase2_failure(
                        &mut ctx,
                        &timings,
                        err,
                        &mut current_creds,
                        &mut edge_addrs,
                        &mut next_edge_idx,
                        &mut reconnect_attempts_with_creds,
                        &mut consecutive_failed_cycles,
                        &mut last_error_msg,
                    )
                    .await
                    {
                        Phase2Action::Continue => continue 'supervisor,
                        Phase2Action::Shutdown => break 'supervisor,
                    }
                }
            }
        }

        let race_concurrency = timings.edge_race_concurrency.max(1);
        let batch_end = next_edge_idx
            .saturating_add(race_concurrency)
            .min(edge_addrs.len());
        let race_batch: Vec<(usize, SocketAddr)> = edge_addrs[next_edge_idx..batch_end]
            .iter()
            .copied()
            .enumerate()
            .map(|(offset, addr)| (next_edge_idx + offset, addr))
            .collect();

        // Step 2b: Staggered Happy-Eyeballs QUIC + TLS 1.3 handshake race
        let connect_detail = if race_batch.len() == 1 {
            format!("Connecting QUIC to {}...", race_batch[0].1)
        } else {
            format!(
                "Racing QUIC across {} edge nodes (primary {})...",
                race_batch.len(),
                race_batch[0].1
            )
        };
        emit_phase2_state(
            &ctx,
            reconnect_attempts_with_creds,
            &public_url,
            TunnelStage::ConnectingQuic,
            65,
            &connect_detail,
            &last_error_msg,
        );

        let extra_ca = ctx.backend.extra_root_certs_pem();
        let (edge_addr, quic_conn) = match race_edge_batch(
            &race_batch,
            extra_ca,
            timings.quic_handshake_timeout,
            timings.edge_race_stagger,
            &mut ctx.shutdown_rx,
        )
        .await
        {
            EdgeRaceOutcome::Shutdown => break 'supervisor,
            EdgeRaceOutcome::Connected {
                edge_idx,
                edge_addr,
                conn,
            } => {
                // Consume ONLY the winning address so untested/losing candidates stay intact
                // for subsequent `EDUPCONN` rotations without re-provisioning.
                consume_winning_edge(&mut edge_addrs, &mut next_edge_idx, edge_idx);
                (edge_addr, conn)
            }
            EdgeRaceOutcome::Failed(err) if err.is_fatal() => {
                next_edge_idx = batch_end;
                let msg = sanitize_log_message(&err.to_string());
                ctx.log(TunnelLogLevel::Error, format!("Fatal QUIC setup error: {msg}"));
                ctx.set_state(RemoteTunnelState::Error {
                    message: msg,
                    retry_in_secs: None,
                });
                match ctx.wait_for_retry_or_shutdown().await {
                    WaitOutcome::Shutdown => break 'supervisor,
                    WaitOutcome::ManualRetry | WaitOutcome::Elapsed => {
                        ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                        consecutive_provision_failures = 0;
                        consecutive_failed_cycles = 0;
                        reconnect_attempts_with_creds = 0;
                        continue 'supervisor;
                    }
                }
            }
            EdgeRaceOutcome::Failed(err) => {
                // Advance past the entire raced batch ONLY when every probe in the batch failed.
                next_edge_idx = batch_end;
                match handle_phase2_failure(
                    &mut ctx,
                    &timings,
                    err,
                    &mut current_creds,
                    &mut edge_addrs,
                    &mut next_edge_idx,
                    &mut reconnect_attempts_with_creds,
                    &mut consecutive_failed_cycles,
                    &mut last_error_msg,
                )
                .await
                {
                    Phase2Action::Continue => continue 'supervisor,
                    Phase2Action::Shutdown => break 'supervisor,
                }
            }
        };

        // Step 2c: Open control stream (Stream 0) and run Bootstrap + RegisterConnection
        emit_phase2_state(
            &ctx,
            reconnect_attempts_with_creds,
            &public_url,
            TunnelStage::Registering,
            85,
            &format!("Registering tunnel with {edge_addr}..."),
            &last_error_msg,
        );

        let auth = TunnelAuth {
            account_tag: creds.account_tag.clone(),
            tunnel_secret: creds.tunnel_secret.clone(),
        };
        let tunnel_id = creds.tunnel_id;
        let opts = default_connection_options(
            quic_conn.local_ip_bytes(),
            u8::try_from(reconnect_attempts_with_creds).unwrap_or(u8::MAX),
        );

        let reg_fut = async {
            let control_stream = quic_conn.open_control_stream().await?;
            let mut rpc = TunnelRpcClient::new_with_timeout(control_stream, timings.rpc_timeout);
            if let Err(err) = rpc.bootstrap().await {
                let mut stream = rpc.into_inner();
                let _ = tokio::time::timeout(
                    Duration::from_millis(200),
                    stream.finish_and_wait_acked(),
                )
                .await;
                return Err(err);
            }
            match rpc.register_connection(&auth, &tunnel_id, 0, &opts).await {
                Ok(details) => Ok((details, rpc)),
                Err(err) => {
                    let mut stream = rpc.into_inner();
                    let _ = tokio::time::timeout(
                        Duration::from_millis(200),
                        stream.finish_and_wait_acked(),
                    )
                    .await;
                    Err(err)
                }
            }
        };

        let (details, mut rpc) = match tokio::select! {
            res = reg_fut => res,
            _ = wait_shutdown(&mut ctx.shutdown_rx) => {
                quic_conn.close();
                break 'supervisor;
            }
        } {
            Ok(pair) => pair,
            Err(err) if err.is_duplicate_connection() => {
                quic_conn.close();
                edupconn_rotations = edupconn_rotations.saturating_add(1);
                ctx.log(
                    TunnelLogLevel::Warn,
                    format!("Edge {edge_addr} returned EDUPCONN; rotating edge address"),
                );
                let max_immediate_rotations = (edge_addrs.len().max(2) as u32).saturating_mul(2);
                if edupconn_rotations <= max_immediate_rotations {
                    // Rotate immediately without backoff and WITHOUT re-provisioning.
                    continue 'supervisor;
                }
                edupconn_rotations = 0;
                match handle_phase2_failure(
                    &mut ctx,
                    &timings,
                    err,
                    &mut current_creds,
                    &mut edge_addrs,
                    &mut next_edge_idx,
                    &mut reconnect_attempts_with_creds,
                    &mut consecutive_failed_cycles,
                    &mut last_error_msg,
                )
                .await
                {
                    Phase2Action::Continue => continue 'supervisor,
                    Phase2Action::Shutdown => break 'supervisor,
                }
            }
            Err(err) if err.is_permanent_registration_error() => {
                quic_conn.close();
                last_error_msg = sanitize_log_message(&err.to_string());
                ctx.log(
                    TunnelLogLevel::Error,
                    format!("Registration rejected permanently ({last_error_msg}); re-provisioning"),
                );
                current_creds = None;
                edge_addrs.clear();
                next_edge_idx = 0;
                reconnect_attempts_with_creds = 0;
                edupconn_rotations = 0;
                consecutive_failed_cycles = consecutive_failed_cycles.saturating_add(1);

                if consecutive_failed_cycles >= timings.max_provision_failures_before_error {
                    let error_msg = sanitize_log_message(&format!(
                        "Unable to establish Cloudflare tunnel: {last_error_msg}"
                    ));
                    ctx.log(TunnelLogLevel::Error, &error_msg);
                    ctx.set_state(RemoteTunnelState::Error {
                        message: error_msg,
                        retry_in_secs: Some(timings.outage_retry_in_secs),
                    });
                    match ctx.sleep_interruptible(timings.outage_probe_interval).await {
                        WaitOutcome::Shutdown => break 'supervisor,
                        WaitOutcome::ManualRetry => {
                            ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                            consecutive_failed_cycles = 0;
                        }
                        WaitOutcome::Elapsed => {}
                    }
                } else {
                    ctx.set_state(RemoteTunnelState::Reconnecting {
                        provider: None,
                        public_url: None,
                        stage: TunnelStage::Backoff,
                        progress_pct: 15,
                        attempt: 1,
                        last_error: last_error_msg.clone(),
                    });
                    match ctx.sleep_interruptible(timings.reprovision_cooldown).await {
                        WaitOutcome::Shutdown => break 'supervisor,
                        WaitOutcome::ManualRetry => {
                            ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                        }
                        WaitOutcome::Elapsed => {}
                    }
                }
                continue 'supervisor;
            }
            Err(err) => {
                quic_conn.close();
                match handle_phase2_failure(
                    &mut ctx,
                    &timings,
                    err,
                    &mut current_creds,
                    &mut edge_addrs,
                    &mut next_edge_idx,
                    &mut reconnect_attempts_with_creds,
                    &mut consecutive_failed_cycles,
                    &mut last_error_msg,
                )
                .await
                {
                    Phase2Action::Continue => continue 'supervisor,
                    Phase2Action::Shutdown => break 'supervisor,
                }
            }
        };

        // Verify DNS propagation on newly provisioned Cloudflare Quick Tunnel hostnames before
        // advertising Connected (guards against Cloudflare trycloudflare.com NXDOMAIN outages).
        if reconnect_attempts_with_creds == 0 && ctx.backend.verify_public_dns_enabled() {
            let verify_detail = format!("Verifying DNS propagation for {}...", creds.hostname);
            ctx.set_state(RemoteTunnelState::Connecting {
                stage: TunnelStage::Registering,
                progress_pct: 92,
                detail: verify_detail,
            });
            let backend_ref = Arc::clone(&ctx.backend);
            match verify_cloudflare_public_dns(
                &backend_ref,
                &creds.hostname,
                &timings,
                &mut ctx.shutdown_rx,
            )
            .await
            {
                Ok(()) => {}
                Err(err) => {
                    graceful_close_cloudflare(quic_conn, rpc, timings.graceful_unregister_timeout)
                        .await;
                    if ctx.is_shutdown() {
                        break 'supervisor;
                    }
                    last_error_msg = sanitize_log_message(&err.to_string());
                    ctx.log(
                        TunnelLogLevel::Warn,
                        format!(
                            "Cloudflare hostname {} failed DNS readiness ({last_error_msg}); re-provisioning",
                            creds.hostname
                        ),
                    );
                    current_creds = None;
                    edge_addrs.clear();
                    next_edge_idx = 0;
                    reconnect_attempts_with_creds = 0;
                    edupconn_rotations = 0;
                    consecutive_failed_cycles = consecutive_failed_cycles.saturating_add(1);
                    if consecutive_failed_cycles >= timings.max_provision_failures_before_error {
                        let error_msg = sanitize_log_message(&format!(
                            "Unable to establish Cloudflare tunnel: {last_error_msg}"
                        ));
                        ctx.log(TunnelLogLevel::Error, &error_msg);
                        ctx.set_state(RemoteTunnelState::Error {
                            message: error_msg,
                            retry_in_secs: Some(timings.outage_retry_in_secs),
                        });
                        match ctx.sleep_interruptible(timings.outage_probe_interval).await {
                            WaitOutcome::Shutdown => break 'supervisor,
                            WaitOutcome::ManualRetry => {
                                ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                                consecutive_failed_cycles = 0;
                            }
                            WaitOutcome::Elapsed => {}
                        }
                    } else {
                        ctx.set_state(RemoteTunnelState::Reconnecting {
                            provider: None,
                            public_url: None,
                            stage: TunnelStage::Backoff,
                            progress_pct: 15,
                            attempt: consecutive_failed_cycles,
                            last_error: last_error_msg.clone(),
                        });
                        match ctx.sleep_interruptible(timings.reprovision_cooldown).await {
                            WaitOutcome::Shutdown => break 'supervisor,
                            WaitOutcome::ManualRetry => {
                                ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                            }
                            WaitOutcome::Elapsed => {}
                        }
                    }
                    continue 'supervisor;
                }
            }
        }

        // ====================================================================
        // Connected! Serve incoming QUIC DataStreams
        // ====================================================================
        reconnect_attempts_with_creds = 0;
        consecutive_provision_failures = 0;
        consecutive_failed_cycles = 0;
        edupconn_rotations = 0;
        last_error_msg.clear();
        ctx.sync_retry_marker();

        let edge_colo = if details.location_name.trim().is_empty() {
            None
        } else {
            Some(details.location_name.trim().to_string())
        };
        let initial_rtt_ms = quic_conn.rtt_ms();

        ctx.set_active_conn(Some(quic_conn.inner_connection()));
        ctx.log(
            TunnelLogLevel::Info,
            format!(
                "Connected via {edge_addr} (colo {}, RTT {initial_rtt_ms} ms)",
                edge_colo.as_deref().unwrap_or("unknown"),
            ),
        );
        ctx.set_state(RemoteTunnelState::Connected {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: public_url.clone(),
            edge_colo,
            rtt_ms: Some(initial_rtt_ms),
        });

        let serve_res = serve_data_streams(
            &quic_conn,
            creds.hostname.clone(),
            Arc::clone(&ctx.origin),
            ctx.shutdown_rx.clone(),
        )
        .await;

        ctx.set_active_conn(None);

        if ctx.is_shutdown() {
            // Bounded 2s graceful unregisterConnection + Release + Stream 0 ACK + QUIC close(0)
            let _ = tokio::time::timeout(timings.graceful_unregister_timeout, async {
                if let Err(err) = rpc.unregister_connection().await {
                    tracing::debug!(error = %err, "unregisterConnection failed during shutdown");
                }
                match rpc.close_into_inner().await {
                    Ok(mut ctrl_stream) => {
                        ctrl_stream.finish_and_wait_acked().await;
                    }
                    Err(err) => {
                        tracing::debug!(error = %err, "RPC close failed during shutdown");
                    }
                }
            })
            .await;
            quic_conn.close();
            break 'supervisor;
        }

        quic_conn.close();
        drop(rpc);

        let drop_err = match serve_res {
            Ok(()) => TunnelError::QuicConnection("QUIC data loop exited unexpectedly".into()),
            Err(err) => err,
        };

        match handle_phase2_failure(
            &mut ctx,
            &timings,
            drop_err,
            &mut current_creds,
            &mut edge_addrs,
            &mut next_edge_idx,
            &mut reconnect_attempts_with_creds,
            &mut consecutive_failed_cycles,
            &mut last_error_msg,
        )
        .await
        {
            Phase2Action::Continue => continue 'supervisor,
            Phase2Action::Shutdown => break 'supervisor,
        }
    }

    ctx.set_active_conn(None);
    ctx.log(TunnelLogLevel::Info, "Cloudflare Quick Tunnel stopped");
    ctx.set_state(RemoteTunnelState::Disabled);
}

struct CloudflareReady {
    creds: QuickTunnelCredentials,
    quic_conn: QuicConnection,
    rpc: TunnelRpcClient<QuicBidiStream>,
    edge_addr: SocketAddr,
    edge_colo: Option<String>,
    initial_rtt_ms: u32,
    edge_addrs: Vec<SocketAddr>,
    next_edge_idx: usize,
}

enum CfProgressEvent {
    Stage {
        stage: TunnelStage,
        progress_pct: u8,
        detail: String,
    },
    Log {
        level: TunnelLogLevel,
        message: String,
    },
}

enum RaceWinner {
    Cloudflare(Box<CloudflareReady>),
    Ssh(Box<dyn SshTunnelSession>),
    CycleFailed {
        last_error: String,
        cf_retry_after: Option<Duration>,
    },
    Shutdown,
}

async fn run_multi_provider_supervisor(
    mut ctx: SupervisorContext,
    timings: SupervisorTimings,
    ssh_providers: Vec<Arc<dyn SshTunnelProvider>>,
) {
    let mut consecutive_failed_cycles: u32 = 0;
    let mut last_error_msg = String::new();

    'supervisor: loop {
        if ctx.is_shutdown() {
            break 'supervisor;
        }

        match race_four_way(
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
                last_error,
                cf_retry_after,
            } => {
                consecutive_failed_cycles = consecutive_failed_cycles.saturating_add(1);
                last_error_msg = sanitize_log_message(&last_error);

                if consecutive_failed_cycles >= timings.max_provision_failures_before_error {
                    let error_msg = sanitize_log_message(&format!(
                        "Unable to establish remote tunnel: {last_error_msg}"
                    ));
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
                    ctx.log(
                        TunnelLogLevel::Warn,
                        format!(
                            "All tunnel providers failed (attempt {}): {last_error_msg}",
                            consecutive_failed_cycles
                        ),
                    );
                    let exp_shift = consecutive_failed_cycles.saturating_sub(1).min(4);
                    let exp_delay = timings
                        .provision_backoff_base
                        .saturating_mul(1u32 << exp_shift);
                    let delay = cf_retry_after.map(|d| d.max(exp_delay)).unwrap_or(exp_delay);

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

                // Activate inbound forwarding BEFORE advertising Connected.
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
                    let public_url = cf_ready.creds.public_url();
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
                        cf_ready.creds.hostname.clone(),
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
                        cf_ready.creds,
                        cf_ready.edge_addrs,
                        cf_ready.next_edge_idx,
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
    ctx.log(TunnelLogLevel::Info, "Remote tunnel stopped");
    ctx.set_state(RemoteTunnelState::Disabled);
}

async fn graceful_close_cloudflare(
    quic_conn: QuicConnection,
    mut rpc: TunnelRpcClient<QuicBidiStream>,
    timeout: Duration,
) {
    let _ = tokio::time::timeout(timeout, async {
        if let Err(err) = rpc.unregister_connection().await {
            tracing::debug!(error = %err, "unregisterConnection failed during shutdown");
        }
        match rpc.close_into_inner().await {
            Ok(mut ctrl_stream) => {
                ctrl_stream.finish_and_wait_acked().await;
            }
            Err(err) => {
                tracing::debug!(error = %err, "RPC close failed during shutdown");
            }
        }
    })
    .await;
    quic_conn.close();
}

enum CfReconnectOutcome {
    Reconnected(Box<CloudflareReady>),
    FallbackToRace,
    Shutdown,
}

async fn fast_reconnect_cloudflare(
    ctx: &mut SupervisorContext,
    timings: &SupervisorTimings,
    creds: QuickTunnelCredentials,
    mut edge_addrs: Vec<SocketAddr>,
    mut next_edge_idx: usize,
    initial_err: TunnelError,
    last_error_msg: &mut String,
) -> CfReconnectOutcome {
    let public_url = creds.public_url();
    let mut attempt: u32 = 0;
    let mut pending_err = initial_err;

    loop {
        *last_error_msg = sanitize_log_message(&pending_err.to_string());
        if pending_err.is_permanent_registration_error() {
            ctx.log(
                TunnelLogLevel::Warn,
                format!(
                    "Cloudflare registration permanently rejected ({last_error_msg}); falling back to 4-way race"
                ),
            );
            return CfReconnectOutcome::FallbackToRace;
        }

        attempt = attempt.saturating_add(1);
        if attempt > timings.max_reconnect_attempts {
            ctx.log(
                TunnelLogLevel::Warn,
                format!(
                    "Cloudflare channel failed after {} retries ({last_error_msg}); falling back to 4-way race",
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

        // Re-discover edges if pool exhausted.
        if edge_addrs.is_empty() || next_edge_idx >= edge_addrs.len() {
            emit_phase2_state(
                ctx,
                attempt,
                &public_url,
                TunnelStage::DiscoveringEdge,
                40,
                "Discovering Cloudflare edge nodes...",
                last_error_msg,
            );
            let discover_fut = ctx.backend.discover_edge_addrs();
            let discover_res = tokio::select! {
                res = discover_fut => res,
                _ = wait_shutdown(&mut ctx.shutdown_rx) => return CfReconnectOutcome::Shutdown,
            };
            match discover_res {
                Ok(addrs) if !addrs.is_empty() => {
                    edge_addrs = addrs;
                    next_edge_idx = 0;
                }
                Ok(_) => {
                    pending_err =
                        TunnelError::Discovery("edge discovery returned zero addresses".into());
                    continue;
                }
                Err(err) => {
                    pending_err = err;
                    continue;
                }
            }
        }

        let mut edupconn_rotations = 0u32;
        let max_rotations = (edge_addrs.len().max(2) as u32).saturating_mul(2);
        let extra_ca = ctx.backend.extra_root_certs_pem();

        let connect_res = loop {
            if next_edge_idx >= edge_addrs.len() {
                break Err(TunnelError::QuicConnect(
                    "all discovered Cloudflare edge addresses exhausted".into(),
                ));
            }
            let race_concurrency = timings.edge_race_concurrency.max(1);
            let batch_end = next_edge_idx
                .saturating_add(race_concurrency)
                .min(edge_addrs.len());
            let race_batch: Vec<(usize, SocketAddr)> = edge_addrs[next_edge_idx..batch_end]
                .iter()
                .copied()
                .enumerate()
                .map(|(offset, addr)| (next_edge_idx + offset, addr))
                .collect();

            emit_phase2_state(
                ctx,
                attempt,
                &public_url,
                TunnelStage::ConnectingQuic,
                65,
                &format!("Connecting QUIC to {}...", race_batch[0].1),
                last_error_msg,
            );

            let (edge_addr, quic_conn) = match race_edge_batch(
                &race_batch,
                extra_ca.clone(),
                timings.quic_handshake_timeout,
                timings.edge_race_stagger,
                &mut ctx.shutdown_rx,
            )
            .await
            {
                EdgeRaceOutcome::Shutdown => return CfReconnectOutcome::Shutdown,
                EdgeRaceOutcome::Connected {
                    edge_idx,
                    edge_addr,
                    conn,
                } => {
                    consume_winning_edge(&mut edge_addrs, &mut next_edge_idx, edge_idx);
                    (edge_addr, conn)
                }
                EdgeRaceOutcome::Failed(err) => {
                    next_edge_idx = batch_end;
                    break Err(err);
                }
            };

            emit_phase2_state(
                ctx,
                attempt,
                &public_url,
                TunnelStage::Registering,
                85,
                &format!("Registering tunnel with {edge_addr}..."),
                last_error_msg,
            );

            let reg_fut = register_cloudflare_connection(
                &quic_conn,
                &creds,
                u8::try_from(attempt).unwrap_or(u8::MAX),
                timings.rpc_timeout,
            );
            let reg_res = tokio::select! {
                res = reg_fut => res,
                _ = wait_shutdown(&mut ctx.shutdown_rx) => {
                    quic_conn.close();
                    return CfReconnectOutcome::Shutdown;
                }
            };

            match reg_res {
                Ok((details, rpc)) => {
                    let edge_colo = if details.location_name.trim().is_empty() {
                        None
                    } else {
                        Some(details.location_name.trim().to_string())
                    };
                    let initial_rtt_ms = quic_conn.rtt_ms();
                    break Ok(CloudflareReady {
                        creds: creds.clone(),
                        quic_conn,
                        rpc,
                        edge_addr,
                        edge_colo,
                        initial_rtt_ms,
                        edge_addrs: edge_addrs.clone(),
                        next_edge_idx,
                    });
                }
                Err(err) if err.is_duplicate_connection() => {
                    quic_conn.close();
                    edupconn_rotations = edupconn_rotations.saturating_add(1);
                    ctx.log(
                        TunnelLogLevel::Warn,
                        format!("Edge {edge_addr} returned EDUPCONN; rotating edge address"),
                    );
                    if edupconn_rotations <= max_rotations && next_edge_idx < edge_addrs.len() {
                        continue;
                    }
                    break Err(err);
                }
                Err(err) => {
                    quic_conn.close();
                    break Err(err);
                }
            }
        };

        match connect_res {
            Ok(ready) => return CfReconnectOutcome::Reconnected(Box::new(ready)),
            Err(err) => {
                pending_err = err;
            }
        }
    }
}

async fn register_cloudflare_connection(
    quic_conn: &QuicConnection,
    creds: &QuickTunnelCredentials,
    conn_index: u8,
    rpc_timeout: Duration,
) -> Result<
    (
        crate::capnp_wire::ConnectionDetails,
        TunnelRpcClient<QuicBidiStream>,
    ),
    TunnelError,
> {
    let auth = TunnelAuth {
        account_tag: creds.account_tag.clone(),
        tunnel_secret: creds.tunnel_secret.clone(),
    };
    let opts = default_connection_options(quic_conn.local_ip_bytes(), conn_index);
    let control_stream = quic_conn.open_control_stream().await?;
    let mut rpc = TunnelRpcClient::new_with_timeout(control_stream, rpc_timeout);
    if let Err(err) = rpc.bootstrap().await {
        let mut stream = rpc.into_inner();
        let _ =
            tokio::time::timeout(Duration::from_millis(200), stream.finish_and_wait_acked()).await;
        return Err(err);
    }
    match rpc
        .register_connection(&auth, &creds.tunnel_id, 0, &opts)
        .await
    {
        Ok(details) => Ok((details, rpc)),
        Err(err) => {
            let mut stream = rpc.into_inner();
            let _ = tokio::time::timeout(Duration::from_millis(200), stream.finish_and_wait_acked())
                .await;
            Err(err)
        }
    }
}

async fn run_cloudflare_single_pass(
    backend: Arc<dyn TunnelBackend>,
    timings: SupervisorTimings,
    progress_tx: mpsc::UnboundedSender<CfProgressEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<CloudflareReady, TunnelError> {
    let _ = progress_tx.send(CfProgressEvent::Log {
        level: TunnelLogLevel::Info,
        message: "Requesting tunnel from api.trycloudflare.com...".to_string(),
    });
    let creds = backend.provision().await?;
    let _ = progress_tx.send(CfProgressEvent::Log {
        level: TunnelLogLevel::Info,
        message: format!("Assigned {}", creds.public_url()),
    });

    let _ = progress_tx.send(CfProgressEvent::Stage {
        stage: TunnelStage::DiscoveringEdge,
        progress_pct: 40,
        detail: "Discovering Cloudflare edge nodes...".to_string(),
    });
    let mut edge_addrs = backend.discover_edge_addrs().await?;
    if edge_addrs.is_empty() {
        return Err(TunnelError::Discovery(
            "edge discovery returned zero addresses".into(),
        ));
    }
    let _ = progress_tx.send(CfProgressEvent::Log {
        level: TunnelLogLevel::Info,
        message: format!("Discovered {} edge address(es)", edge_addrs.len()),
    });

    let mut next_edge_idx = 0usize;
    let mut edupconn_rotations = 0u32;
    let max_rotations = (edge_addrs.len().max(2) as u32).saturating_mul(2);
    let extra_ca = backend.extra_root_certs_pem();

    loop {
        if next_edge_idx >= edge_addrs.len() {
            return Err(TunnelError::QuicConnect(
                "all discovered Cloudflare edge addresses exhausted".into(),
            ));
        }
        let race_concurrency = timings.edge_race_concurrency.max(1);
        let batch_end = next_edge_idx
            .saturating_add(race_concurrency)
            .min(edge_addrs.len());
        let race_batch: Vec<(usize, SocketAddr)> = edge_addrs[next_edge_idx..batch_end]
            .iter()
            .copied()
            .enumerate()
            .map(|(offset, addr)| (next_edge_idx + offset, addr))
            .collect();

        let connect_detail = if race_batch.len() == 1 {
            format!("Connecting QUIC to {}...", race_batch[0].1)
        } else {
            format!(
                "Racing QUIC across {} edge nodes (primary {})...",
                race_batch.len(),
                race_batch[0].1
            )
        };
        let _ = progress_tx.send(CfProgressEvent::Stage {
            stage: TunnelStage::ConnectingQuic,
            progress_pct: 65,
            detail: connect_detail,
        });

        let (edge_addr, quic_conn) = match race_edge_batch(
            &race_batch,
            extra_ca.clone(),
            timings.quic_handshake_timeout,
            timings.edge_race_stagger,
            &mut shutdown_rx,
        )
        .await
        {
            EdgeRaceOutcome::Shutdown => {
                return Err(TunnelError::QuicConnection("shutdown requested".into()));
            }
            EdgeRaceOutcome::Connected {
                edge_idx,
                edge_addr,
                conn,
            } => {
                consume_winning_edge(&mut edge_addrs, &mut next_edge_idx, edge_idx);
                (edge_addr, conn)
            }
            EdgeRaceOutcome::Failed(err) => return Err(err),
        };

        let _ = progress_tx.send(CfProgressEvent::Stage {
            stage: TunnelStage::Registering,
            progress_pct: 85,
            detail: format!("Registering tunnel with {edge_addr}..."),
        });

        match register_cloudflare_connection(&quic_conn, &creds, 0, timings.rpc_timeout).await {
            Ok((details, rpc)) => {
                if backend.verify_public_dns_enabled() {
                    let _ = progress_tx.send(CfProgressEvent::Stage {
                        stage: TunnelStage::Registering,
                        progress_pct: 92,
                        detail: format!("Verifying DNS propagation for {}...", creds.hostname),
                    });
                    if let Err(err) = verify_cloudflare_public_dns(
                        &backend,
                        &creds.hostname,
                        &timings,
                        &mut shutdown_rx,
                    )
                    .await
                    {
                        graceful_close_cloudflare(
                            quic_conn,
                            rpc,
                            timings.graceful_unregister_timeout,
                        )
                        .await;
                        return Err(err);
                    }
                }
                let edge_colo = if details.location_name.trim().is_empty() {
                    None
                } else {
                    Some(details.location_name.trim().to_string())
                };
                let initial_rtt_ms = quic_conn.rtt_ms();
                return Ok(CloudflareReady {
                    creds,
                    quic_conn,
                    rpc,
                    edge_addr,
                    edge_colo,
                    initial_rtt_ms,
                    edge_addrs,
                    next_edge_idx,
                });
            }
            Err(err) if err.is_duplicate_connection() => {
                quic_conn.close();
                edupconn_rotations = edupconn_rotations.saturating_add(1);
                let _ = progress_tx.send(CfProgressEvent::Log {
                    level: TunnelLogLevel::Warn,
                    message: format!("Edge {edge_addr} returned EDUPCONN; rotating edge address"),
                });
                if edupconn_rotations <= max_rotations && next_edge_idx < edge_addrs.len() {
                    continue;
                }
                return Err(err);
            }
            Err(err) => {
                quic_conn.close();
                return Err(err);
            }
        }
    }
}

async fn verify_cloudflare_public_dns(
    backend: &Arc<dyn TunnelBackend>,
    hostname: &str,
    timings: &SupervisorTimings,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(), TunnelError> {
    if !backend.verify_public_dns_enabled() {
        return Ok(());
    }

    let deadline = tokio::time::Instant::now() + timings.public_dns_timeout;
    if !timings.public_dns_initial_delay.is_zero() {
        let initial_wait = timings
            .public_dns_initial_delay
            .min(deadline.saturating_duration_since(tokio::time::Instant::now()));
        if !initial_wait.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(initial_wait) => {}
                _ = wait_shutdown(shutdown_rx) => {
                    return Err(TunnelError::QuicConnection("shutdown requested".into()));
                }
            }
        }
    }

    let mut attempt = 0usize;
    let mut last_detail = "NXDOMAIN (no DNS A/AAAA records)".to_string();

    loop {
        if *shutdown_rx.borrow() {
            return Err(TunnelError::QuicConnection("shutdown requested".into()));
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() && attempt > 0 {
            return Err(TunnelError::PublicDnsNotReady {
                hostname: hostname.to_string(),
                detail: last_detail,
            });
        }

        let probe_budget = remaining.max(Duration::from_millis(1));
        let probe_res = tokio::select! {
            res = tokio::time::timeout(probe_budget, backend.probe_public_hostname_dns(hostname, attempt)) => res,
            _ = wait_shutdown(shutdown_rx) => {
                return Err(TunnelError::QuicConnection("shutdown requested".into()));
            }
        };

        match probe_res {
            Ok(Ok(true)) => return Ok(()),
            Ok(Ok(false)) => {
                last_detail = "NXDOMAIN (no DNS A/AAAA records)".to_string();
            }
            Ok(Err(err)) => {
                last_detail = sanitize_log_message(&err.to_string());
            }
            Err(_) => {
                return Err(TunnelError::PublicDnsNotReady {
                    hostname: hostname.to_string(),
                    detail: last_detail,
                });
            }
        }

        attempt = attempt.saturating_add(1);
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(TunnelError::PublicDnsNotReady {
                hostname: hostname.to_string(),
                detail: last_detail,
            });
        }

        let sleep_dur = timings.public_dns_poll_interval.min(remaining);
        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {}
            _ = wait_shutdown(shutdown_rx) => {
                return Err(TunnelError::QuicConnection("shutdown requested".into()));
            }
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
///
/// `tunnl.gg` free tier responds with HTTP 307/303 -> `https://tunnl.gg/#/warning?...` without
/// `Access-Control-Allow-Origin` whenever `User-Agent` looks like a browser, breaking cross-origin
/// LiveCodes bootstrap access even though native Dorat clients still connect. Keep `tunnl.gg` as a
/// last-resort fallback behind `tunl.online` and `localhost.run`.
fn is_browser_direct_ssh_provider(provider: TunnelProvider) -> bool {
    !matches!(provider, TunnelProvider::TunnlGg)
}

async fn race_four_way(
    ctx: &mut SupervisorContext,
    timings: &SupervisorTimings,
    ssh_providers: &[Arc<dyn SshTunnelProvider>],
    consecutive_failed_cycles: u32,
    last_error_msg: &str,
) -> RaceWinner {
    if consecutive_failed_cycles == 0 {
        ctx.set_state(RemoteTunnelState::Connecting {
            stage: TunnelStage::Provisioning,
            progress_pct: 15,
            detail: "Connecting (Cloudflare + SSH fallback)...".to_string(),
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
    ctx.log(
        TunnelLogLevel::Info,
        format!(
            "Starting tunnel race (Cloudflare + {} SSH fallback provider(s))...",
            ssh_providers.len()
        ),
    );

    let (cf_progress_tx, mut cf_progress_rx) = mpsc::unbounded_channel();
    let mut cf_progress_closed = false;

    let mut cf_task: Option<JoinHandle<Result<CloudflareReady, TunnelError>>> = Some(tokio::spawn(
        run_cloudflare_single_pass(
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

    let build_cycle_failed = |cf_failed: &Option<TunnelError>, last_ssh_err: &Option<String>| {
        let cf_retry_after = cf_failed.as_ref().and_then(TunnelError::retry_after);
        let msg = match (cf_failed, last_ssh_err) {
            (Some(cf), Some(ssh)) => format!("Cloudflare: {cf}; SSH: {ssh}"),
            (Some(cf), None) => format!("Cloudflare: {cf}"),
            (None, Some(ssh)) => format!("SSH: {ssh}"),
            (None, None) => "all tunnel candidates failed".to_string(),
        };
        RaceWinner::CycleFailed {
            last_error: msg,
            cf_retry_after,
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
                    return build_cycle_failed(&cf_failed, &last_ssh_err);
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
                        ctx.log(
                            TunnelLogLevel::Warn,
                            format!(
                                "Cloudflare attempt failed: {}",
                                sanitize_log_message(&err.to_string())
                            ),
                        );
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
                            return build_cycle_failed(&cf_failed, &last_ssh_err);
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
                            return build_cycle_failed(&cf_failed, &last_ssh_err);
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
                                return build_cycle_failed(&cf_failed, &last_ssh_err);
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
                                return build_cycle_failed(&cf_failed, &last_ssh_err);
                            }
                        }
                    }
                    None => {}
                }
            }
            _ = &mut pref_timer, if !preference_window_elapsed => {
                preference_window_elapsed = true;
                if let Some(standby) = standby_ssh.take() {
                    drop(standby_closed_fut.take());
                    abort_cf_task(&mut cf_task).await;
                    abort_and_shutdown_ssh_tasks(&mut ssh_tasks).await;
                    return RaceWinner::Ssh(standby);
                }
                if standby_dropped && ssh_tasks.is_empty() {
                    abort_cf_task(&mut cf_task).await;
                    return build_cycle_failed(&cf_failed, &last_ssh_err);
                }
                if cf_failed.is_some() && ssh_tasks.is_empty() {
                    return build_cycle_failed(&cf_failed, &last_ssh_err);
                }
            }
        }
    }
}

enum EdgeRaceOutcome {
    Connected {
        edge_idx: usize,
        edge_addr: SocketAddr,
        conn: QuicConnection,
    },
    Failed(TunnelError),
    Shutdown,
}

type ProbeResult = (usize, SocketAddr, Result<QuicConnection, TunnelError>);

/// Marks ONLY `winner_idx` as consumed within `&mut edge_addrs[*next_edge_idx..]`,
/// preserving all untested/losing candidates in their original order for subsequent
/// `EDUPCONN` rotations while keeping `edge_addrs.len()` equal to the discovered pool size.
fn consume_winning_edge(
    edge_addrs: &mut [SocketAddr],
    next_edge_idx: &mut usize,
    winner_idx: usize,
) {
    debug_assert!(winner_idx >= *next_edge_idx && winner_idx < edge_addrs.len());
    edge_addrs[*next_edge_idx..=winner_idx].rotate_right(1);
    *next_edge_idx += 1;
}

/// Races QUIC + TLS 1.3 handshakes across `batch` using staggered Happy-Eyeballs probing.
///
/// Launches `batch[0]` immediately and staggers each subsequent candidate by `stagger`
/// (or launches immediately if all in-flight probes have already failed). As soon as the
/// first probe succeeds, all remaining probe tasks are aborted and any already-established
/// runner-up connection is cleanly closed.
async fn race_edge_batch(
    batch: &[(usize, SocketAddr)],
    extra_ca: Option<Vec<u8>>,
    handshake_timeout: Duration,
    stagger: Duration,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> EdgeRaceOutcome {
    debug_assert!(!batch.is_empty());

    let extra_ca = Arc::new(extra_ca);
    let mut probes: JoinSet<ProbeResult> = JoinSet::new();

    let spawn_probe = |probes: &mut JoinSet<ProbeResult>, edge_idx: usize, addr: SocketAddr| {
        let ca = Arc::clone(&extra_ca);
        probes.spawn(async move {
            let res = QuicConnection::connect(addr, ca.as_deref(), handshake_timeout).await;
            (edge_idx, addr, res)
        });
    };

    let mut next_to_launch = 0usize;
    let (first_idx, first_addr) = batch[next_to_launch];
    spawn_probe(&mut probes, first_idx, first_addr);
    next_to_launch += 1;

    let mut tls_fatal_err: Option<TunnelError> = None;
    let mut non_fatal_err: Option<TunnelError> = None;
    let mut other_fatal_err: Option<TunnelError> = None;

    let mut record_err = |err: TunnelError| match &err {
        TunnelError::TlsConfig(_) => {
            if tls_fatal_err.is_none() {
                tls_fatal_err = Some(err);
            }
        }
        e if e.is_fatal() => {
            if other_fatal_err.is_none() {
                other_fatal_err = Some(err);
            }
        }
        _ => {
            non_fatal_err = Some(err);
        }
    };

    let stagger_sleep = tokio::time::sleep(stagger);
    tokio::pin!(stagger_sleep);

    let winner: Option<(usize, SocketAddr, QuicConnection)> = loop {
        if *shutdown_rx.borrow() {
            abort_and_close_probes(&mut probes).await;
            return EdgeRaceOutcome::Shutdown;
        }

        if next_to_launch < batch.len() {
            tokio::select! {
                biased;
                _ = wait_shutdown(shutdown_rx) => {
                    abort_and_close_probes(&mut probes).await;
                    return EdgeRaceOutcome::Shutdown;
                }
                joined = probes.join_next() => {
                    match joined {
                        Some(Ok((edge_idx, edge_addr, Ok(conn)))) => {
                            break Some((edge_idx, edge_addr, conn));
                        }
                        Some(Ok((_edge_idx, _edge_addr, Err(err)))) => {
                            record_err(err);
                            if probes.is_empty() {
                                let (idx, addr) = batch[next_to_launch];
                                spawn_probe(&mut probes, idx, addr);
                                next_to_launch += 1;
                                if next_to_launch < batch.len() {
                                    stagger_sleep
                                        .as_mut()
                                        .reset(tokio::time::Instant::now() + stagger);
                                }
                            }
                        }
                        Some(Err(join_err)) => {
                            record_err(TunnelError::QuicConnect(format!(
                                "QUIC probe task failed: {join_err}"
                            )));
                            if probes.is_empty() {
                                let (idx, addr) = batch[next_to_launch];
                                spawn_probe(&mut probes, idx, addr);
                                next_to_launch += 1;
                                if next_to_launch < batch.len() {
                                    stagger_sleep
                                        .as_mut()
                                        .reset(tokio::time::Instant::now() + stagger);
                                }
                            }
                        }
                        None => {
                            let (idx, addr) = batch[next_to_launch];
                            spawn_probe(&mut probes, idx, addr);
                            next_to_launch += 1;
                            if next_to_launch < batch.len() {
                                stagger_sleep
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + stagger);
                            }
                        }
                    }
                }
                _ = &mut stagger_sleep => {
                    let (idx, addr) = batch[next_to_launch];
                    spawn_probe(&mut probes, idx, addr);
                    next_to_launch += 1;
                    if next_to_launch < batch.len() {
                        stagger_sleep
                            .as_mut()
                            .reset(tokio::time::Instant::now() + stagger);
                    }
                }
            }
        } else {
            tokio::select! {
                biased;
                _ = wait_shutdown(shutdown_rx) => {
                    abort_and_close_probes(&mut probes).await;
                    return EdgeRaceOutcome::Shutdown;
                }
                joined = probes.join_next() => {
                    match joined {
                        Some(Ok((edge_idx, edge_addr, Ok(conn)))) => {
                            break Some((edge_idx, edge_addr, conn));
                        }
                        Some(Ok((_edge_idx, _edge_addr, Err(err)))) => {
                            record_err(err);
                        }
                        Some(Err(join_err)) => {
                            record_err(TunnelError::QuicConnect(format!(
                                "QUIC probe task failed: {join_err}"
                            )));
                        }
                        None => break None,
                    }
                }
            }
        }
    };

    if let Some((edge_idx, edge_addr, conn)) = winner {
        abort_and_close_probes(&mut probes).await;
        return EdgeRaceOutcome::Connected {
            edge_idx,
            edge_addr,
            conn,
        };
    }

    let err = tls_fatal_err
        .or(non_fatal_err)
        .or(other_fatal_err)
        .unwrap_or_else(|| TunnelError::QuicConnect("all edge QUIC probes failed".to_string()));
    EdgeRaceOutcome::Failed(err)
}

async fn abort_and_close_probes(probes: &mut JoinSet<ProbeResult>) {
    probes.abort_all();
    while let Some(res) = probes.join_next().await {
        if let Ok((_, _, Ok(loser_conn))) = res {
            loser_conn.close();
            drop(loser_conn);
        }
    }
}

enum Phase2Action {
    Continue,
    Shutdown,
}

#[allow(clippy::too_many_arguments)]
async fn handle_phase2_failure(
    ctx: &mut SupervisorContext,
    timings: &SupervisorTimings,
    err: TunnelError,
    current_creds: &mut Option<QuickTunnelCredentials>,
    edge_addrs: &mut Vec<SocketAddr>,
    next_edge_idx: &mut usize,
    reconnect_attempts_with_creds: &mut u32,
    consecutive_failed_cycles: &mut u32,
    last_error_msg: &mut String,
) -> Phase2Action {
    *last_error_msg = sanitize_log_message(&err.to_string());
    *reconnect_attempts_with_creds = reconnect_attempts_with_creds.saturating_add(1);

    let prev_url = current_creds.as_ref().map(QuickTunnelCredentials::public_url);

    if *reconnect_attempts_with_creds <= timings.max_reconnect_attempts {
        ctx.log(
            TunnelLogLevel::Warn,
            format!(
                "Tunnel channel interrupted (retry {}/{}): {}",
                *reconnect_attempts_with_creds, timings.max_reconnect_attempts, *last_error_msg
            ),
        );

        let exp_shift = reconnect_attempts_with_creds.saturating_sub(1).min(4);
        let mut delay = timings
            .reconnect_backoff_base
            .saturating_mul(1u32 << exp_shift)
            .min(timings.reconnect_max_backoff);
        if let Some(advised) = err.retry_after() {
            let clamped = advised
                .max(timings.reconnect_backoff_base)
                .min(timings.reconnect_max_backoff);
            delay = delay.max(clamped);
        }

        ctx.set_state(RemoteTunnelState::Reconnecting {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: prev_url,
            stage: TunnelStage::Backoff,
            progress_pct: 40,
            attempt: *reconnect_attempts_with_creds,
            last_error: last_error_msg.clone(),
        });

        match ctx.sleep_interruptible(delay).await {
            WaitOutcome::Shutdown => return Phase2Action::Shutdown,
            WaitOutcome::ManualRetry => {
                ctx.log(TunnelLogLevel::Info, "Manual retry requested");
            }
            WaitOutcome::Elapsed => {}
        }
        return Phase2Action::Continue;
    }

    // Confirmed channel failure after exhausting same-credential retries: discard creds & re-provision.
    ctx.log(
        TunnelLogLevel::Error,
        format!(
            "Tunnel channel failed after {} retries ({}); re-provisioning",
            timings.max_reconnect_attempts, *last_error_msg
        ),
    );
    *current_creds = None;
    edge_addrs.clear();
    *next_edge_idx = 0;
    *reconnect_attempts_with_creds = 0;
    *consecutive_failed_cycles = consecutive_failed_cycles.saturating_add(1);

    if *consecutive_failed_cycles >= timings.max_provision_failures_before_error {
        let error_msg = sanitize_log_message(&format!(
            "Unable to establish Cloudflare tunnel: {}",
            *last_error_msg
        ));
        ctx.log(TunnelLogLevel::Error, &error_msg);
        ctx.set_state(RemoteTunnelState::Error {
            message: error_msg,
            retry_in_secs: Some(timings.outage_retry_in_secs),
        });
        match ctx.sleep_interruptible(timings.outage_probe_interval).await {
            WaitOutcome::Shutdown => return Phase2Action::Shutdown,
            WaitOutcome::ManualRetry => {
                ctx.log(TunnelLogLevel::Info, "Manual retry requested");
                *consecutive_failed_cycles = 0;
            }
            WaitOutcome::Elapsed => {}
        }
    } else {
        ctx.set_state(RemoteTunnelState::Reconnecting {
            provider: None,
            public_url: None,
            stage: TunnelStage::Backoff,
            progress_pct: 15,
            attempt: 1,
            last_error: last_error_msg.clone(),
        });
        match ctx.sleep_interruptible(timings.reprovision_cooldown).await {
            WaitOutcome::Shutdown => return Phase2Action::Shutdown,
            WaitOutcome::ManualRetry => {
                ctx.log(TunnelLogLevel::Info, "Manual retry requested");
            }
            WaitOutcome::Elapsed => {}
        }
    }

    Phase2Action::Continue
}

fn emit_phase2_state(
    ctx: &SupervisorContext,
    reconnect_attempt: u32,
    public_url: &str,
    stage: TunnelStage,
    progress_pct: u8,
    detail: &str,
    last_error: &str,
) {
    if reconnect_attempt == 0 {
        ctx.set_state(RemoteTunnelState::Connecting {
            stage,
            progress_pct,
            detail: detail.to_string(),
        });
    } else {
        ctx.set_state(RemoteTunnelState::Reconnecting {
            provider: Some(TunnelProvider::Cloudflare),
            public_url: Some(public_url.to_string()),
            stage,
            progress_pct,
            attempt: reconnect_attempt,
            last_error: last_error.to_string(),
        });
    }
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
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
pub(crate) fn sanitize_log_message(raw: &str) -> String {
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
