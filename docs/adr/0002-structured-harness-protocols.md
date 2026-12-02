# Use structured Harness protocols in a dedicated scroll-harness crate

Scroll needs both live observability (status, tool activity, attention-needed) and interactive control (start, send/resume, cancel, approve/deny) across Claude Code, Antigravity, Codex, and OpenCode. We will drive all four **Harnesses** through their structured programmatic protocols (ACP stdio, NDJSON `stream-json`, JSON-RPC `app-server`, and local HTTP) inside a dedicated `crates/scroll-harness` crate rather than embedding a PTY terminal emulator, while keeping `scroll-core` pure and treating each **Harness** as the single source of truth for its **Sessions**.

## Considered Options

- **Embedded PTY / terminal multiplexer**: Works uniformly with any CLI, but forces Scroll to build a terminal emulator and loses structured tool calls, approval prompts, and status without fragile ANSI screen-scraping.
- **Scroll-owned session database**: Duplicating transcripts into a local SQLite store would drift from the underlying **Harnesses** whenever **Sessions** are run outside Scroll.

## Consequences

- `scroll-core` remains zero-I/O and deterministic (owning `HarnessKind`, `Session`, routing rules, commands, and events); all process spawning, filesystem scanning, and wire protocols live in `crates/scroll-harness`.
- Scroll persists only its own configuration (enabled **Harnesses**, binary/endpoint overrides, **Space** directory routing rules, and manual **Session**→**Space** overrides) in `~/.config/scroll/config.toml`.
- Scroll-launched **Sessions** always default to each **Harness**'s safe/interactive permission mode and never silently pass permission-bypass flags.
