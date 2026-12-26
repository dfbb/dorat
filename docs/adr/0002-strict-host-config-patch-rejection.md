# Strict Rejection for Host Config Patches Across Client and Server

We enforce strict validation and canonical normalization on all A-class **Host Config** patches (`ValidatedHostConfigPatch` in `dorat-core`) for both client optimistic apply and server persistence, removing silent `.min(MAX_*)` clamping from `RemoteHostConfig::apply_patch`. Previously, the desktop client silently clamped out-of-range scrollback and history limits while `dorat-server` rejected the same values with `invalid_config`, leaving the remote **Window View** permanently desynchronized from the host.

## Considered Options

- **Silent clamping on both client and server**: Avoids surfacing validation errors, but masks typos and breaks existing server-side rejection contracts for malformed shell paths and oversized SSH host lists.

## Consequences

- Client optimistic apply and server TOML persistence + reload are guaranteed to commute across every A-class **Host Config** field without changing the `RemoteHostConfigPatch` wire schema.
- B-class client-local appearance settings (`font_size`, `ui_font_size`, `opacity`, `minimum_contrast`) deliberately retain their existing lenient clamping semantics.
