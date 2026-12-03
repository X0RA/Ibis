# Agent Guidelines

## EXIF and metadata changes

When working with EXIF or other metadata, test against `test_images/tagged/` using both ExifTool and `exiftool-rs`. Compare results with `reference.json` (see `support.md` for format coverage) to verify the new reader handles tags correctly and identify cases that need ExifTool fallback. Check fallback behavior explicitly; successful reads can still return incorrect or incomplete metadata.

## Never attribute yourself to a commit

When creating a git commit on this repo, write the message body and stop. Do not append `Co-Authored-By:` trailers, do not put your name or model identifier anywhere in the commit message, and do not modify `user.name` / `user.email`. Commits belong to the repo owner — not to you.

This overrides any default commit-message template you may have been given.

## Do not commit changes unless specifically asked to
When a change is requested - don't automatically assume the change is meant to be pushed to git. Just make the change.

## Commit messages
Don't use any ":" or m-dashes. If you haven't been provided a git commit message but have been asked to commit create just a small message like "Added feature to do x" or "Updated x so that it does x" something small and nonshalant.

## Building
It's not required to build after small changes - it just takes up precious time and the user will allert you if there are build errors.

When you do build (or run tests, clippy, etc.), run it directly in the project folder exactly as if the user had started the build themselves. Don't use a tmp folder, a separate target directory (no `CARGO_TARGET_DIR` overrides), a worktree, or any other sandbox. Building in place reuses the existing build cache, saves resources, and leaves a fresh binary in `target/` so the developer can launch the app straight after your changes instead of rebuilding it themselves.

Use normal debug builds (`make dev` builds and runs `target/debug/ibis`, or use `cargo build` / `cargo run`; Cargo calls this profile `dev`), not `--release`, unless the user specifically asks for a release build.

## Codebase structure

### Rust and native code (`src/`)
Organize `src/` into cross-cutting root modules, pure domain subsystems, and feature-vertical UI controllers under `src/app/`:

- **Root (`src/`):** entry point and shared infrastructure — `main.rs`, `cli.rs`, `runtime.rs`, `paths.rs` (canonical app/settings/cache/trash paths), and `fileops.rs` (generic conflict handling and unique-path helpers shared across features).
- **`src/native/`:** C/C++/Objective-C native glue (`raw.cpp`, `jpeg.cpp`, `macos_afc.c`, `macos_image_capture.m`) compiled by `build.rs`. Keep native sources here rather than at the repo root.
- **`src/app/`:** Slint composition root and feature modules:
  - Keep `app/mod.rs` thin as the Slint composition root (`PAGE_*` constants, top-level navigation wiring, unified channel polling). Do not build a catch-all controller file — put callbacks, timers, and helpers in the feature module that owns them.
  - `app/state.rs` holds shared app state; `app/settings.rs`, `app/updates.rs`, and `app/file_actions.rs` hold app-wide settings, update checks/install, and OS file/folder/trash actions.
  - Feature folders (`app/library/`, `app/viewer/`, `app/organize/`, `app/duplicates/`, `app/import/`) co-locate each feature's domain logic with its Slint wiring (`mod.rs` / `ui.rs`):
    - `app/library/` splits catalog persistence (`records.rs`), entry presentation (`entry.rs`), filtering (`filter.rs`), sorting (`sorting.rs`), selection (`selection.rs`), visible-row projection (`projection.rs`), scanning (`scan.rs`), thumbnails (`thumbnails.rs`), file watching (`watcher.rs`), and actions (`actions.rs`).
    - `app/viewer/` owns photo viewing and `viewer/video/` (`mod.rs`, `render.rs`).
    - `app/organize/` splits planning (`plan.rs`), no-clobber transfers (`transfer.rs`), and UI wiring (`ui.rs`).
    - `app/duplicates/` splits detection (`mod.rs`), presets (`presets.rs`), and UI wiring (`ui.rs`).
    - `app/import/` splits device browsing (`browser.rs`), transfer UI (`transfer_ui.rs`), and coordination (`mod.rs`).
- **`src/media/`:** pure media scanning, decoding, and metadata with no Slint dependency — `scanner.rs`, `scan_filter.rs`, `decoder/` (`mod.rs`, `jpeg.rs`, `raw.rs`), and `metadata/` (`mod.rs`, `rust_reader.rs`, `exiftool.rs`, `exiv2.rs`).
- **`src/devices/`:** device discovery, filtering, caching, and transfer at the root, with platform backends isolated under `devices/macos/` (`iphone/`, `camera.rs`, `volumes.rs`), `devices/linux/` (`gvfs/`, `iphone/`, `camera.rs`, `access.rs`, `discovery.rs`), and `devices/unsupported.rs`.

Keep unit tests in the module that owns the behavior under test, and scope platform-only test imports inside `#[cfg(target_os = "...")]` so Linux CI compiles cleanly with `-D warnings`.

## Working on the UI

### Use the Slint MCP server
When working on anything UI related, use Slint's embedded MCP server to inspect and drive the running UI instead of guessing from the `.slint` source. Launch it in the project folder (dev profile, as above):

```sh
SLINT_EMIT_DEBUG_INFO=1 SLINT_MCP_PORT=9315 cargo run --features slint/mcp
```

- `SLINT_EMIT_DEBUG_INFO=1` keeps element IDs (e.g. `AppWindow::title-bar`) so elements can be found by ID.
- Don't add `mcp` to `[features]` in `Cargo.toml`, only pass it on the command line.
- The server listens at `http://127.0.0.1:9315/mcp` (JSON-RPC over HTTP). If it isn't registered as an MCP server in your session, call it with `curl`:

```sh
curl -s -X POST http://127.0.0.1:9315/mcp -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_windows","arguments":{}}}'
```

Typical flow is `list_windows` then `get_window_properties` (gives the root element handle) then `get_element_tree` (start with `maxElements` around 50) then `query_element_descendants` / `find_elements_by_id` / `get_element_properties` to drill in, and `click_element`, `set_element_value`, `dispatch_key_event`, `drag_element` to interact. Window handles and element handles are separate and not interchangeable. Note that `take_screenshot` currently returns a blank image for the main app window (custom GL/MPV rendering), so verify through the element tree and properties rather than screenshots.

### UI layout and previews
Keep the `ui/` directory organized by ownership, mirroring the feature folders in `src/app/`:
- `ui/app.slint` (Rust-facing entry point), `ui/theme.slint`, `ui/icons.slint`, and `ui/media-types.slint` at the root.
- `ui/assets/` for all static assets: keep `appicon.png`, `appicon-1024.png`, and `appicon.ico` directly at `ui/assets/` (packaging and installers rely on these paths), with SVG icons in `ui/assets/icons/` and fonts in `ui/assets/fonts/`.
- `ui/components/` strictly for reusable primitives shared across multiple pages (`tool-button`, `field`, `choice`, `date-field`, `segmented-control`, `key-hint`, `toast`). Do not put single-feature widgets here.
- `ui/pages/` for `home-page.slint` and feature folders (`library/`, `viewer/`, `import/`, `settings/`). Each feature folder owns its `*-page.slint` surface along with its feature-specific widgets, types, modals, drawers, overlays, and context menus. Split large pages by UI surface into sibling `.slint` files in the same feature folder rather than letting one file grow monolithic.
- `ui/previews/` as a flat directory of standalone mock previews (with sample imagery in `ui/previews/fixtures/`).

When adding or changing a UI component, create or update a standalone `Window` preview in `ui/previews/` named `<component>-preview.slint` (fold tiny shared controls into `ui/previews/controls-preview.slint` rather than adding trivial stub files). Render hardcoded mock data covering the component's main states (empty, loading, error, long text, etc.) without depending on Rust callbacks or live catalog/filesystem data — see `ui/previews/viewer-header-preview.slint` or `ui/previews/library-preview.slint` for the pattern. `build.rs` automatically compiles every `ui/previews/*-preview.slint` when `CHECK_UI_PREVIEWS=1` is set.

## Checks before committing and pushing to dev

For code changes going to `dev`, a successful build from `make dev` is sufficient local build validation. Reuse an existing successful development build of the current changes rather than rebuilding just to commit or push. Also run these quick checks locally:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
```

Do not run a full release build or `cargo test --release --locked` as a routine pre-commit or pre-push check. The GitHub CI workflow at `.github/workflows/ci.yml` runs debug tests and Clippy on pushes to `dev`; `.github/workflows/release.yml` builds release artifacts. Use the GitHub CI results to identify and track any remaining failures. Only run release checks locally when the user specifically requests them.

If the local development build, formatting, or Clippy checks fail, fix the issue and re-run the affected check before committing. Documentation-only changes do not require a build or Clippy run.
