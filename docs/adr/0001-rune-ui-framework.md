# Use anomalyco/rune as the UI framework

Scroll needs a fast, native desktop UI that AI coding agents can inspect and verify deterministically without manual GUI clicking. We chose `anomalyco/rune` (Rust, GPU-rendered) because it provides a native layout/rendering stack with built-in headless execution for element-tree dumps and PNG verification.

## Considered Options

- **Tauri / Electron**: Mature web ecosystems, but carry a browser runtime and lack Rune's lightweight native headless rendering loop.
- **GPUI / Iced**: Native Rust alternatives, but without Rune's first-class headless agent verification workflow.

## Consequences

- `rune` is pulled from GitHub via a pinned git revision with explicit `[patch.crates-io]` overrides in the workspace root `Cargo.toml`.
- Domain state lives in `scroll-core` decoupled from `scroll-app` so framework churn stays isolated to the UI layer.
