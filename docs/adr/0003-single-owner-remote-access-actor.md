# Single-Owner FIFO Actor for Remote Access Coordination

We implement `RemoteAccessCoordinator` in `dorat-server` as a single-owner FIFO command actor paired with a lock-free `tokio::sync::watch` snapshot channel, replacing 12 scattered fields (11 mutexes and 1 atomic) previously held directly on `ServerManager`. Concurrent `reload_config`, retry, shutdown, and background **Tunnel** callbacks previously interleaved across `.await` points, permitting split-brain `AuthGuard`/tunnel states, torn status snapshots, and an **Endpoint Announcement** spawn race after `Disabled`.

## Considered Options

- **Shared `tokio::sync::Mutex` lifecycle lock + `std::sync::Mutex` projection**: Simpler to wire incrementally, but still requires careful manual lock-ordering discipline across async callbacks and outbound `ServerManager` notifications.

## Consequences

- Lock-order deadlocks and half-applied `reload_config` transitions become structurally impossible, and status reads (`snapshot()`) are wait-free and tear-free.
- Inbound `TunnelEvent` callbacks enqueue asynchronously onto the actor mailbox rather than mutating state inline on the transport thread; tests synchronize via `subscribe().changed().await` or a queued command barrier.
