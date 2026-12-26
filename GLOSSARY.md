# dorat

Core domain language for **dorat**, a native terminal emulator for coding-agent workflows with built-in remote browser and desktop access.

## Workspace & Terminal

**Workspace**:
A named collection of **Terminal Sessions** presented together in a window's tab strip.
_Avoid_: Group, project

**Terminal Session**:
A single live shell or coding-agent process together with its terminal screen, scrollback history, and detected runtime status.
_Avoid_: Session (unqualified), tab state, PTY

**Host Config**:
The authoritative settings owned by the machine hosting **Terminal Sessions**—including shell, scrollback limits, history, notifications, task detection, and SSH quick-connect entries—synchronized to connected desktop clients.
_Avoid_: Server config, remote config

## Client & Native Window

**Window View**:
The in-process presentation and interaction state for one client window, owning its active **Workspace**, modals, popovers, context menus, and viewport geometry.
_Avoid_: Session (client-side), runtime, UI state

**Window Shell**:
The desktop window coordinator that manages frame pacing, user-triggered actions, live font previews, and switching a **Window View** between local and remote hosts.
_Avoid_: Window entry, window state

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
