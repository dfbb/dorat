<div align="center">

<h1><img src="assets/icons/app/dorat-128.png" alt="Dorat" width="36" height="36" align="absmiddle" /> Dorat</h1>

[![License: MITNC-1.1](https://img.shields.io/badge/License-MITNC--1.1-red.svg)](https://github.com/the-shop/mitnc/blob/v1.1/LICENSE)

**专为 Coding Agent 与远程开发打造的极速原生 GPU 终端（Rust 从零编写）**

单文件不到 6 MB · 零 Electron · Metal & DirectX 11 · 内嵌 JetBrains Mono 与 Powerline 矢量绘制

[项目主页](https://dfbb.github.io/dorat/zh/) · [最新 Release 下载](https://github.com/dfbb/dorat/releases/latest) · [English](README.md)

<p align="center">
  <img src="docs/assets/dorat-hero.png" alt="Dorat 桌面端主界面截图" width="900" />
</p>

</div>

---

## 为什么选择 Dorat？

现代终端要么背负沉重的浏览器运行时，要么在同时跑多个 AI Agent 时完全不知道后台哪个标签页完成了、卡住了还是在等你授权。**Dorat** 基于 `libghostty-vt`（`vt-1.1.0`）、macOS Metal 与 Windows DirectX 11 用 Rust 原生打造，兼顾极速响应、锐利排版与实时的 Coding Agent 状态感知。

- **单 Rust 可执行文件（不到 6 MB）** — 无 Electron、无 Chromium、无内置 WebView，拒绝臃肿的 AI 聊天侧边栏和文件树。
- **开箱即用的编程字体与 Powerline** — 内嵌 `JetBrains Mono`（Regular & Bold），并以 Ghostty 风格的程序化矢量光栅化绘制 Powerline（`U+E0A0–E0D7`）、Box Drawing、Block Elements 与 Braille 微调/旋转符号，无需折腾外部字体。
- **原生 GPU 硬件加速** — macOS Metal 与 Windows DirectX 11 渲染管线，支持像素对齐网格与光标拆分连字。
- **开箱支持 9 大 Coding Agent** — 自动识别 **Codex**、**Claude Code**、**Antigravity (`agy`)**、**OpenCode**、**PiAgent**、**DSH (`dsh-tui`)**、**Cursor (`cursor-agent`)**、**Copilot (`copilot`)** 与 **Oh My Pi (`omp`)**，本地与 `ssh` / `limactl` 远程环境中同样有效。

---

## 1. Tab 图标动画与 Coding Agent 状态适配

每个标签页都会根据 `OSC 7501`、`OSC 9;4`、`OSC 133`、`tcgetpgrp` 与屏幕规则实时展示动画状态图标（`Working`、`Blocked`、`Done`、`Error`、`Idle`、`ShellPrompt`、`ShellRunning`、`HighOutput`），一眼看清 Codex、Claude Code 或 `agy` 正在思考、等待确认还是处于空闲。

<div align="center">
  <img src="docs/assets/tab-agent-status.webp" alt="Tab 图标动画与 Coding Agent 状态识别" width="880" />
</div>

---

## 2. 一键远程访问与自动重连

单个开关同时拉起 `127.0.0.1` 本地监听与 **Cloudflare Quick Tunnel**，实时显示进度条、随机访问密码与隧道地址，支持 Web 端与 Dorat 客户端随时随地自动重连。

<div align="center">
  <img src="docs/assets/remote-auto-connect.webp" alt="一键开启 Remote Access 与 Cloudflare Quick Tunnel" width="880" />
</div>

---

## 3. 多 Workspace 工作区与 64 个内置图标

用 64 个内置图标将不同项目拆分为独立工作区，每个工作区拥有独立的 tab 组、工作目录继承与命令历史。

<div align="center">
  <img src="docs/assets/workspaces.webp" alt="Workspace 多工作区管理与 64 图标选择器" width="880" />
</div>

---

## 4. 兼容 Ghostty 主题生态

内置海量 Ghostty 主题（支持 `All` / `Dark` / `Light` 过滤），一键切换即可让终端画布与原生窗口栏同步换肤。

<div align="center">
  <img src="docs/assets/themes.webp" alt="兼容 Ghostty 的主题浏览器" width="880" />
</div>

---

## 下载与安装

前往 [GitHub Latest Release](https://github.com/dfbb/dorat/releases/latest) 或 [项目中文主页](https://dfbb.github.io/dorat/zh/) 获取预编译版本：

- **macOS 15+ (Apple Silicon `aarch64`)**：[`dorat-macos-aarch64.zip`](https://github.com/dfbb/dorat/releases/latest/download/dorat-macos-aarch64.zip)
- **Windows 10+ (`x64`)**：[`dorat-windows-x64.zip`](https://github.com/dfbb/dorat/releases/latest/download/dorat-windows-x64.zip)
- **校验文件**：[`SHA256SUMS.txt`](https://github.com/dfbb/dorat/releases/latest/download/SHA256SUMS.txt)

## 从源码构建

```bash
git clone https://github.com/dfbb/dorat.git
cd dorat
cargo build --release
```

macOS 打包 `dorat.app`：

```bash
./scripts/package-macos.sh
```
