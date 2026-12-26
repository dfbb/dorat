//! Private Cloudflare Quick Tunnel connection-attempt module.
//!
//! Absorbs edge-batch Happy-Eyeballs racing, `EDUPCONN` rotation, Cap'n Proto
//! registration, optional public DNS readiness verification, and graceful teardown
//! behind [`connect_fresh`], [`connect_with_cursor`], and [`graceful_close_cloudflare`].

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use dorat_core::protocol::{TunnelLogLevel, TunnelStage};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::api::QuickTunnelCredentials;
use crate::capnp_wire::TunnelAuth;
use crate::error::TunnelError;
use crate::quic::{QuicBidiStream, QuicConnection};
use crate::rpc::{TunnelRpcClient, default_connection_options};
use crate::supervisor::{SupervisorTimings, sanitize_log_message, wait_shutdown};
use crate::TunnelBackend;

pub(crate) struct CloudflareCursor {
    pub(crate) creds: QuickTunnelCredentials,
    pub(crate) edge_addrs: Vec<SocketAddr>,
    pub(crate) next_edge_idx: usize,
}

pub(crate) struct CloudflareReady {
    pub(crate) cursor: CloudflareCursor,
    pub(crate) quic_conn: QuicConnection,
    pub(crate) rpc: TunnelRpcClient<QuicBidiStream>,
    pub(crate) edge_addr: SocketAddr,
    pub(crate) edge_colo: Option<String>,
    pub(crate) initial_rtt_ms: u32,
}

pub(crate) enum CfProgressEvent {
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

fn emit_stage(
    tx: &mpsc::UnboundedSender<CfProgressEvent>,
    stage: TunnelStage,
    progress_pct: u8,
    detail: impl Into<String>,
) {
    let _ = tx.send(CfProgressEvent::Stage {
        stage,
        progress_pct,
        detail: detail.into(),
    });
}

fn emit_log(
    tx: &mpsc::UnboundedSender<CfProgressEvent>,
    level: TunnelLogLevel,
    message: impl Into<String>,
) {
    let _ = tx.send(CfProgressEvent::Log {
        level,
        message: message.into(),
    });
}

/// Provisions fresh credentials and connects to the first healthy Cloudflare edge node,
/// verifying public DNS readiness when enabled by `backend`.
pub(crate) async fn connect_fresh(
    backend: Arc<dyn TunnelBackend>,
    timings: SupervisorTimings,
    progress_tx: mpsc::UnboundedSender<CfProgressEvent>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<CloudflareReady, TunnelError> {
    emit_log(
        &progress_tx,
        TunnelLogLevel::Info,
        "Requesting tunnel from api.trycloudflare.com...",
    );
    let creds = tokio::select! {
        res = backend.provision() => res?,
        _ = wait_shutdown(&mut shutdown_rx) => {
            return Err(TunnelError::QuicConnection("shutdown requested".into()));
        }
    };
    emit_log(
        &progress_tx,
        TunnelLogLevel::Info,
        format!("Assigned {}", creds.public_url()),
    );

    let mut cursor = CloudflareCursor {
        creds,
        edge_addrs: Vec::new(),
        next_edge_idx: 0,
    };
    connect_with_cursor(
        &mut cursor,
        AttemptCtx {
            backend: &backend,
            timings: &timings,
            progress_tx: &progress_tx,
            shutdown_rx: &mut shutdown_rx,
        },
        true,
        true,
        0,
    )
    .await
    .map(|conn| CloudflareReady {
        cursor,
        quic_conn: conn.quic_conn,
        rpc: conn.rpc,
        edge_addr: conn.edge_addr,
        edge_colo: conn.edge_colo,
        initial_rtt_ms: conn.initial_rtt_ms,
    })
}

pub(crate) struct ConnectedEdge {
    pub(crate) quic_conn: QuicConnection,
    pub(crate) rpc: TunnelRpcClient<QuicBidiStream>,
    pub(crate) edge_addr: SocketAddr,
    pub(crate) edge_colo: Option<String>,
    pub(crate) initial_rtt_ms: u32,
}

pub(crate) struct AttemptCtx<'a> {
    pub(crate) backend: &'a Arc<dyn TunnelBackend>,
    pub(crate) timings: &'a SupervisorTimings,
    pub(crate) progress_tx: &'a mpsc::UnboundedSender<CfProgressEvent>,
    pub(crate) shutdown_rx: &'a mut watch::Receiver<bool>,
}

/// Connects using an existing [`CloudflareCursor`], discovering edges when empty/exhausted,
/// racing edge batches with staggered Happy-Eyeballs probing, rotating on `EDUPCONN`, and
/// optionally verifying public DNS propagation.
pub(crate) async fn connect_with_cursor(
    cursor: &mut CloudflareCursor,
    ctx: AttemptCtx<'_>,
    verify_dns: bool,
    advance_batches: bool,
    conn_index: u8,
) -> Result<ConnectedEdge, TunnelError> {
    let AttemptCtx {
        backend,
        timings,
        progress_tx,
        shutdown_rx,
    } = ctx;
    if cursor.edge_addrs.is_empty() || cursor.next_edge_idx >= cursor.edge_addrs.len() {
        emit_stage(
            progress_tx,
            TunnelStage::DiscoveringEdge,
            40,
            "Discovering Cloudflare edge nodes...",
        );
        let addrs = tokio::select! {
            res = backend.discover_edge_addrs() => res?,
            _ = wait_shutdown(shutdown_rx) => {
                return Err(TunnelError::QuicConnection("shutdown requested".into()));
            }
        };
        if addrs.is_empty() {
            return Err(TunnelError::Discovery(
                "edge discovery returned zero addresses".into(),
            ));
        }
        emit_log(
            progress_tx,
            TunnelLogLevel::Info,
            format!("Discovered {} edge address(es)", addrs.len()),
        );
        cursor.edge_addrs = addrs;
        cursor.next_edge_idx = 0;
    }

    let mut edupconn_rotations = 0u32;
    let max_rotations = (cursor.edge_addrs.len().max(2) as u32).saturating_mul(2);
    let extra_ca = backend.extra_root_certs_pem();

    loop {
        if cursor.next_edge_idx >= cursor.edge_addrs.len() {
            return Err(TunnelError::QuicConnect(
                "all discovered Cloudflare edge addresses exhausted".into(),
            ));
        }
        let race_concurrency = timings.edge_race_concurrency.max(1);
        let batch_end = cursor
            .next_edge_idx
            .saturating_add(race_concurrency)
            .min(cursor.edge_addrs.len());
        let race_batch: Vec<(usize, SocketAddr)> = cursor.edge_addrs
            [cursor.next_edge_idx..batch_end]
            .iter()
            .copied()
            .enumerate()
            .map(|(offset, addr)| (cursor.next_edge_idx + offset, addr))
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
        emit_stage(progress_tx, TunnelStage::ConnectingQuic, 65, connect_detail);

        let (edge_addr, quic_conn) = match race_edge_batch(
            &race_batch,
            extra_ca.clone(),
            timings.quic_handshake_timeout,
            timings.edge_race_stagger,
            shutdown_rx,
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
                consume_winning_edge(&mut cursor.edge_addrs, &mut cursor.next_edge_idx, edge_idx);
                (edge_addr, conn)
            }
            EdgeRaceOutcome::Failed(err) => {
                cursor.next_edge_idx = batch_end;
                if advance_batches && !err.is_fatal() && cursor.next_edge_idx < cursor.edge_addrs.len()
                {
                    continue;
                }
                return Err(err);
            }
        };

        emit_stage(
            progress_tx,
            TunnelStage::Registering,
            85,
            format!("Registering tunnel with {edge_addr}..."),
        );

        let reg_res = tokio::select! {
            res = register_cloudflare_connection(
                &quic_conn,
                &cursor.creds,
                conn_index,
                timings.rpc_timeout,
            ) => res,
            _ = wait_shutdown(shutdown_rx) => {
                quic_conn.close();
                return Err(TunnelError::QuicConnection("shutdown requested".into()));
            }
        };

        match reg_res {
            Ok((details, rpc)) => {
                if verify_dns && backend.verify_public_dns_enabled() {
                    emit_stage(
                        progress_tx,
                        TunnelStage::Registering,
                        92,
                        format!("Verifying DNS propagation for {}...", cursor.creds.hostname),
                    );
                    if let Err(err) = verify_cloudflare_public_dns(
                        backend,
                        &cursor.creds.hostname,
                        timings,
                        shutdown_rx,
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
                return Ok(ConnectedEdge {
                    quic_conn,
                    rpc,
                    edge_addr,
                    edge_colo,
                    initial_rtt_ms,
                });
            }
            Err(err) if err.is_duplicate_connection() => {
                quic_conn.close();
                edupconn_rotations = edupconn_rotations.saturating_add(1);
                emit_log(
                    progress_tx,
                    TunnelLogLevel::Warn,
                    format!("Edge {edge_addr} returned EDUPCONN; rotating edge address"),
                );
                if edupconn_rotations <= max_rotations && cursor.next_edge_idx < cursor.edge_addrs.len()
                {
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

/// Bounded graceful unregister + Stream 0 ACK + QUIC close.
pub(crate) async fn graceful_close_cloudflare(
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

async fn verify_cloudflare_public_dns(
    backend: &Arc<dyn TunnelBackend>,
    hostname: &str,
    timings: &SupervisorTimings,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<(), TunnelError> {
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
/// preserving untested/losing candidates in their original order for `EDUPCONN` rotation.
pub(crate) fn consume_winning_edge(
    edge_addrs: &mut [SocketAddr],
    next_edge_idx: &mut usize,
    winner_idx: usize,
) {
    debug_assert!(winner_idx >= *next_edge_idx && winner_idx < edge_addrs.len());
    edge_addrs[*next_edge_idx..=winner_idx].rotate_right(1);
    *next_edge_idx += 1;
}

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
    let launch_next = |probes: &mut JoinSet<ProbeResult>,
                       next_to_launch: &mut usize,
                       stagger_sleep: std::pin::Pin<&mut tokio::time::Sleep>| {
        let (idx, addr) = batch[*next_to_launch];
        spawn_probe(probes, idx, addr);
        *next_to_launch += 1;
        if *next_to_launch < batch.len() {
            stagger_sleep.reset(tokio::time::Instant::now() + stagger);
        }
    };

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
                                launch_next(&mut probes, &mut next_to_launch, stagger_sleep.as_mut());
                            }
                        }
                        Some(Err(join_err)) => {
                            record_err(TunnelError::QuicConnect(format!(
                                "QUIC probe task failed: {join_err}"
                            )));
                            if probes.is_empty() {
                                launch_next(&mut probes, &mut next_to_launch, stagger_sleep.as_mut());
                            }
                        }
                        None => {
                            launch_next(&mut probes, &mut next_to_launch, stagger_sleep.as_mut());
                        }
                    }
                }
                _ = &mut stagger_sleep => {
                    launch_next(&mut probes, &mut next_to_launch, stagger_sleep.as_mut());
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
