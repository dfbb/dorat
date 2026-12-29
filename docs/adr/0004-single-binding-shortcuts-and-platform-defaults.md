# Single-Binding Shortcuts, Platform Defaults, and Mode Boundaries

We retain a 1:1 `KeyActionId -> Option<KeyBinding>` model in `dorat-core` while expanding desktop **Shortcut Actions** to cover macOS and Windows terminal parity (including **Selection Mode**, terminal output search, and a Command Palette), keeping **Shell Pass-through** keys out of the binding registry and omitting a separate plain-text copy action because `Copy` already copies plain UTF-8 text. On Windows, explicit configured bindings (`Ctrl+V` for Paste and `Ctrl+Alt+1..9` for tab selection) take precedence over AltGr character dispatch while unmatched `Ctrl+Alt` chords continue to pass through as AltGr; `FindNext`/`FindPrevious` default to unbound on Windows so `Enter`/`Shift+Enter` stay scoped to the focused search bar; and macOS enables `macos_option_as_alt = left` by default so Meta word editing (`Opt+D`) works out of the box while preserving Right Option symbol entry. Existing `config.toml` files migrate legacy `reset_terminal` into **Terminal Soft Reset** / **Terminal Hard Reset** defaults when unmodified (avoiding `Cmd+Alt+R` collisions) without silently overwriting other non-colliding persisted bindings.

## Considered Options

- **Multi-binding registry (`Vec<KeyBinding>` per action)**: Allows keeping legacy defaults (`Shift+PageUp`, Windows `Ctrl+Shift+V`) alongside new defaults, but complicates conflict resolution, TOML schema, and the single-slot Settings recorder for little gain over a one-click reset.
- **Keeping Windows `Ctrl+Shift+V` / `Ctrl+1..9` defaults**: Avoids intercepting Vim Visual Block (`Ctrl+V`) and European AltGr digit chords, but diverges from Windows Terminal parity; users who prefer `Ctrl+Shift+V` can rebind it in Settings or `config.toml`.
- **Adding a `CopyPlainText` alias action**: Preserves 1:1 table symmetry with terminals that support HTML/RTF copy, but creates a no-op duplicate while **dorat** copies plain UTF-8 text only.

## Consequences

- `ClearScrollback`, **Terminal Soft Reset**, and **Terminal Hard Reset** route through server `ClientControl` frames so all attached desktop and web views stay synchronized, whereas **Selection Mode**, search, scrollback navigation, window cycling, and fullscreen remain client-local.
- `Settings` groups the expanded **Shortcut Action** list by functional category and shares the same action metadata with the Command Palette.
- Non-empty legacy `reset_terminal` entries matching the previous factory default are upgraded automatically without triggering duplicate-key warnings, while user-customized `reset_terminal` bindings transfer to `hard_reset_terminal`.
