# Third-Party Notices — Agent & Task Detection Manifests

This directory contains terminal agent and task detection rules derived from
the following open-source projects. Please also see `LICENSE` in this directory
(full Apache License 2.0 text) and the repository root `THIRD_PARTY_NOTICES.md`.

---

## 1. herdr (Apache License 2.0)

- **Upstream**: `herdr` v3 screen-detection manifests
- **License**: Apache License, Version 2.0 (see [`LICENSE`](./LICENSE))
- **Covered sections**:
  - `codex.toml` — upstream rules prior to `# --- Rootshell local rules (MIT) ---`
  - `claude.toml` — upstream rules prior to `# --- Rootshell local rules (MIT) ---`
  - `antigravity.toml` — upstream rules prior to `# --- Rootshell local rules (MIT) ---`
  - `cursor.toml` — upstream rules prior to `# --- Rootshell local rules (MIT) ---`
  - `github-copilot.toml` — upstream rules prior to `# --- Rootshell local rules (MIT) ---`
    (with `working_cancel_hint` region tightened to `bottom_non_empty_lines(10)`)

---

## 2. Rootshell (MIT License)

- **Copyright**: Copyright (c) 2026 Rootshell LLC, Kit Knox
- **License**: MIT License
- **Covered sections**:
  - `# --- Rootshell local rules (MIT) ---` rule sections appended to:
    - `codex.toml`
    - `claude.toml`
    - `antigravity.toml`
    - `cursor.toml`
    - `github-copilot.toml`
    - `opencode.toml`
    - `piagent.toml`
  - `omp.toml` (Oh My Pi agent detection rules)
  - `tasks.toml` (5-family, 16-tool long-running task & interactive prompt detection rules)

```text
MIT License

Copyright (c) 2026 Rootshell LLC, Kit Knox

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
