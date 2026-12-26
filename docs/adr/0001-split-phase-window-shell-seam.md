# Split-Phase Window Shell Seam Instead of Callback Trait

We split the shared desktop **Window Shell** (`WindowCoordinator` in `dorat-gui`) into a split-phase `plan` / `commit` interface returning deferred `HostEffects`, rather than invoking a `&mut dyn WindowHost` callback trait during state transitions. On both macOS (AppKit `thread_local! RefCell`) and Windows (Win32 `GWLP_USERDATA` `RefCell`), native window calls such as `NSWindow::setContentSize`, `SetWindowPos`, `ShowWindow`, and modal dialogs synchronously re-enter `windowDidResize:` or `WM_GETMINMAXINFO`/`WM_SIZE`, which causes `RefCell` borrow panics or silently dropped resize events if executed while coordinator state is mutably borrowed.

## Considered Options

- **Callback trait (`&mut dyn WindowHost`)**: Keeps orchestration inside one method call, but still forces every OS adapter to maintain a manual second-phase `Deferred` queue for re-entrant calls.
- **Pure 2-method command state machine (`step -> Vec<ShellCommand>`)**: Fully re-entrancy-safe, but adds an extra command-loop turn around synchronous GPU presentation and ~100 lines of command interpreter boilerplate per OS.

## Consequences

- `macos/metal.rs` and `windows/d3d11.rs` require zero signature changes; GPU/font work runs inline during Phase 1–2 while all re-entrant OS window mutations execute strictly after borrow drop in Phase 3.
- `WindowCoordinator` compiles and runs deterministic headless unit tests on Linux CI without Metal, D3D11, or OS message loops.
