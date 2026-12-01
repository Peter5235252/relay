# Vendored third-party patches

## gpui-pre-wgpu 0.3.12

Copied unmodified from crates.io (`gpui-pre-wgpu` 0.3.12, `Cargo.lock`-pinned)
except for `src/cosmic_text_system.rs`. The exact change is in
`gpui-pre-wgpu.patch` (apply from the crate directory with `patch -p1`; every
changed hunk is marked `// relay patch:`). `LICENSE-APACHE` is kept as shipped.
Wired in through `[patch.crates-io]` in the workspace `Cargo.toml`; the
directory is excluded from the workspace so `cargo fmt --all` leaves it alone.

**What:** `CosmicTextSystem::new` used to call `FontSystem::new()`, which parses
every installed font on the main thread before the window or GPU exists. The
patch runs that scan on a background thread. The first call that needs the
font database (`font_id`, `layout_line`, `all_font_names`, ...) joins it.
`add_fonts` only queues while the scan runs, and the queue is applied after the
join. A panicking scan thread falls back to a synchronous scan. Only the Linux
platform uses `CosmicTextSystem::new`; the web build uses
`new_without_system_fonts`, and macOS and Windows use their native text systems.

**Why:** with `RELAY_STARTUP_TRACE=1` on a release build (KDE Wayland, 980
system fonts), "platform created" came 1154.6 ms after the boot work, and the
first frame was drawn at 1964.0 ms. The font scan was almost all of that gap,
and it ran serially before window creation (630 ms) and Vulkan renderer init.

**Drop it** once upstream GPUI (Zed's `gpui_wgpu`) scans system fonts off the
startup path, then remove the `[patch.crates-io]` entry, the `exclude`, this
directory, and the `gpui-pre-wgpu` dev-dependency in `crates/relay-ui`.
