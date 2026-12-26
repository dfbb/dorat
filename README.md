<div align="center">

<h1><img src="assets/icons/app/dorat-128.png" alt="Dorat" width="36" height="36" align="absmiddle" /> Dorat</h1>

[![License: MITNC-1.1](https://img.shields.io/badge/License-MITNC--1.1-red.svg)](https://github.com/the-shop/mitnc/blob/v1.1/LICENSE)

**A blazing-fast, native GPU terminal built in Rust for coding agents and remote workflows.**

Single < 6 MB executable · Zero Electron · Metal & DirectX 11 · Embedded JetBrains Mono & Powerline

[Homepage](https://dfbb.github.io/dorat/) · [Latest Releases](https://github.com/dfbb/dorat/releases/latest) · [简体中文](README.zh.md)

<p align="center">
  <img src="docs/assets/dorat-hero.png" alt="Dorat desktop terminal with live coding agent and CRT tab icons" width="900" />
</p>

</div>

---

## Why Dorat?

Most modern terminals either ship a heavy browser runtime or leave you guessing which background tab finished, stalled, or is waiting for approval. **Dorat** is engineered from scratch in Rust on top of `libghostty-vt` (`vt-1.1.0`), Metal (macOS), and DirectX 11 (Windows) to deliver instant startup, razor-sharp typography, and real-time coding agent telemetry.

- **Single < 6 MB Rust Binary** — No Electron, no Chromium, no embedded WebView, no bloated AI chat sidebar or file tree.
- **Built-in Typography & Powerline** — Ships with embedded `JetBrains Mono` (Regular & Bold) plus Ghostty-style procedural sprite rasterization for Powerline (`U+E0A0–E0D7`), Box Drawing, Block Elements, and Braille spinners—zero external font setup required.
- **Native GPU Acceleration** — Dedicated Metal renderer on macOS and DirectX 11 on Windows with device-pixel grid snapping and cursor-split operator ligatures.
- **9 Coding Agents Supported Out of the Box** — Automatic state detection for **Codex**, **Claude Code**, **Antigravity (`agy`)**, **OpenCode**, **PiAgent**, **DSH (`dsh-tui`)**, **Cursor (`cursor-agent`)**, **Copilot (`copilot`)**, and **Oh My Pi (`omp`)**, both locally and inside `ssh` / `limactl` shells.

---

## 1. Animated Tab Icons & Coding Agent Status

Every tab displays an animated status icon (`Working`, `Blocked`, `Done`, `Error`, `Idle`, `ShellPrompt`, `ShellRunning`, `HighOutput`) powered by `OSC 7501`, `OSC 9;4`, `OSC 133`, `tcgetpgrp`, and screen-rule classification—so you know at a glance whether Codex, Claude Code, or `agy` is thinking, waiting for permission, or idle.

<div align="center">
  <img src="docs/assets/tab-agent-status.webp" alt="Animated tab icons and coding agent status detection" width="880" />
</div>

---

## 2. One-Click Remote Access & Auto-Reconnect

Flip a single toggle to launch the local `127.0.0.1` WebSocket server and a **Cloudflare Quick Tunnel** simultaneously, complete with live progress, auto-generated passcode, and zero-config Web or Dorat client reconnection from anywhere.

<div align="center">
  <img src="docs/assets/remote-auto-connect.webp" alt="One-click Remote Access with Cloudflare Quick Tunnel" width="880" />
</div>

---

## 3. Workspaces with 64 Built-In Icons

Organize projects into isolated workspaces with a 64-icon picker, per-workspace tab bars, independent working-directory inheritance, and persistent shell history.

<div align="center">
  <img src="docs/assets/workspaces.webp" alt="Multi-workspace management with 64 built-in icons" width="880" />
</div>

---

## 4. Ghostty-Compatible Themes

Browse and switch across the bundled Ghostty theme catalog (`All` / `Dark` / `Light`) with instant live re-theming of both the terminal grid and native window chrome.

<div align="center">
  <img src="docs/assets/themes.webp" alt="Ghostty-compatible Theme Browser" width="880" />
</div>

---

## Download & Install

Grab prebuilt binaries from the [Latest Release](https://github.com/dfbb/dorat/releases/latest) (or visit the [Project Homepage](https://dfbb.github.io/dorat/)):

- **macOS 15+ (Apple Silicon `aarch64`)**: [`dorat-macos-aarch64.zip`](https://github.com/dfbb/dorat/releases/latest/download/dorat-macos-aarch64.zip)
- **Windows 10+ (`x64`)**: [`dorat-windows-x64.zip`](https://github.com/dfbb/dorat/releases/latest/download/dorat-windows-x64.zip)
- **Checksums**: [`SHA256SUMS.txt`](https://github.com/dfbb/dorat/releases/latest/download/SHA256SUMS.txt)

## Build from Source

```bash
git clone https://github.com/dfbb/dorat.git
cd dorat
cargo build --release
```

On macOS, package `dorat.app` with:

```bash
./scripts/package-macos.sh
```
