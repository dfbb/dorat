# dorat

Core domain language for **dorat**, a native terminal emulator for coding-agent workflows with built-in remote browser and desktop access.

## Workspace & Terminal

**Workspace**:
A named collection of **Terminal Sessions** presented together in a window's tab strip.
_Avoid_: Group, project

**Terminal Session**:
A single live shell or coding-agent process together with its terminal screen, scrollback history, and detected **Agent Status**.
_Avoid_: Session (unqualified), tab state, PTY

**Agent Status**:
The classified runtime state of a coding agent inside a **Terminal Session** (such as working, waiting for input, idle, or errored), distinct from the underlying shell process exit code.
_Avoid_: Tab status, heuristics, tracker state

**Host Config**:
The authoritative settings owned by the machine hosting **Terminal Sessions**—including shell, scrollback limits, history, notifications, task detection, and SSH quick-connect entries—synchronized to connected desktop clients.
_Avoid_: Server config, remote config

**Client Hub**:
The host-side coordinator tracking connected desktop and browser clients, enforcing client identity, arbitrating **Terminal Session** focus and sizing, and broadcasting state updates.
_Avoid_: Client manager, connection registry

**Shell History Sync**:
The host-side synchronization of per-tab shell command history deltas with the user's host shell history file using watermarks.
_Avoid_: History flush helper, history merger

## Client & Native Window

**Window View**:
The in-process presentation and interaction state for one client window, owning its active **Workspace**, modals, popovers, context menus, and viewport geometry.
_Avoid_: Session (client-side), runtime, UI state

**Window Shell**:
The desktop window coordinator that manages frame pacing, user-triggered actions, live font previews, and switching a **Window View** between local and remote hosts.
_Avoid_: Window entry, window state

## Shortcuts & Interaction

**Shortcut Action**:
A configurable command intercepted and dispatched by **dorat** rather than forwarded to the foreground process.
_Avoid_: Hotkey, raw binding

**Shell Pass-through**:
A keystroke forwarded untouched to the active **Terminal Session** so the foreground shell or TUI handles editing, history, or screen control.
_Avoid_: Unbound key, passthrough shortcut

**Selection Mode**:
A keyboard-driven modal state inside a **Window View** for moving a virtual cursor across terminal output and expanding a text selection without a pointer.
_Avoid_: Copy Mode, Mark Mode, visual mode

**Terminal Search**:
A client-local search over a **Terminal Session**'s screen and scrollback output with pinned match navigation.
_Avoid_: Search cache, find bar state

**Terminal Soft Reset**:
A non-destructive reset of a **Terminal Session**'s input and display modes that preserves existing screen content and scrollback history.
_Avoid_: Reset, soft clear

**Terminal Hard Reset**:
A full reset of a **Terminal Session** that restores default terminal state and clears active screen content.
_Avoid_: Reset (unqualified), full clear

## Remote Access & Discovery

**Remote Access**:
The unified remote reachability lifecycle combining loopback HTTP/WebSocket serving, an active **Tunnel**, and **Endpoint Announcement** under a single user toggle.
_Avoid_: Proxy, remote mode

**Tunnel**:
A public reverse-forwarded transport carrying encrypted client traffic into **Remote Access**, fulfilled by Cloudflare Quick Tunnel or an SSH reverse-forwarding provider.
_Avoid_: Relay, proxy

**Endpoint Announcement**:
The signed publication of the active **Remote Access** endpoint so clients holding a **Fixed Access URL** can discover and verify the current address across redundant channels.
_Avoid_: ntfy sync, discovery ping

**Fixed Access URL**:
A permanent bookmark carrying verification keys that lets a browser or remote client locate and connect to the active **Remote Access** endpoint without manual link sharing.
_Avoid_: LiveCodes URL, static link
