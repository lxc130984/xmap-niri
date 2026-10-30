//! nirimap core: a low-resource minimap overlay for the niri Wayland
//! compositor.
//!
//! The crate is split so the hot paths can be benchmarked and unit-tested
//! like a library (`benches/map_benchmark.rs` links against this target),
//! while `src/main.rs` stays a thin executable wrapper around [`app::App`].
//!
//! - [`app`] — the layer-shell surface, the Wayland state machine, and the
//!   commit-throttled redraw pump.
//! - [`config`] — user configuration plus the mtime-gated hot-reload
//!   watcher.
//! - [`icons`] — lazy .desktop icon resolution with a shared cache.
//! - [`ipc`] — the niri IPC thread that maintains the shared snapshot.
//! - [`layout`] — niri window/workspace state → minimap rows.
//! - [`render`] — tiny-skia rasterization and the frame diff.
//! - [`shm`] — the double-buffered shared-memory pool.
//! - [`signature`] — the content hash that skips redundant redraws.

pub mod app;
pub mod config;
pub mod icons;
pub mod ipc;
pub mod layout;
pub mod render;
pub mod shm;
pub mod signature;
