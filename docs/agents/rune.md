# Rune UI Reference

Non-obvious conventions for working with `anomalyco/rune` in `crates/scroll-app`.

## Reading Rune's source

After the first `cargo fetch` or `cargo test`, read the exact pinned Rune source on disk under `~/.cargo/git/checkouts/rune-*/` instead of fetching files over `gh api`.

## API gotchas

- **Colors:** Use `rune::oklch(l, c, h)` / `rune::oklcha(l, c, h, a)` or `Color::p3`. There is no `Color::rgb`.
- **Tokens:** `tok::Theme` fields are `bg`, `card`, `card_border`, `text`, `text_secondary`, `separator`, `control_track`, `control_off`, `indicator`, `hover`, `press`. `tok::space` defines only `S1` (4), `S2` (8), `S3` (12), `S6` (24).
- **Headless tests:** `Runtime::hooks` is private. Build the production `App<AppState>` and call `app.headless_runtime(size, env)` so `on_key_capture`, `color_scheme`, and `scenes` are exercised directly.

## Visual verification

Render headless PNG snapshots or element trees for any registered scene:

```sh
cargo run -p scroll-app -- --snap out.png --scene home --settle
cargo run -p scroll-app -- --tree tree.json --scene work --settle
```

## Bumping Rune

Update `rune` and every `[patch.crates-io]` entry in the root `Cargo.toml` to the exact same `rev` and URL, matching upstream Rune's root `Cargo.toml` patch list. Verify zero `Patch ... was not used` Cargo warnings.
