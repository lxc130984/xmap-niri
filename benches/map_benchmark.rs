//! Benchmarks for nirimap's hot paths, written with [divan].
//!
//! ```sh
//! cargo bench                 # everything
//! cargo bench -- diff         # substring filter for one group
//! cargo bench -- --help       # divan's own options (--sample-count, --min-time, ...)
//! ```
//!
//! The benches mirror the real costs of the render pipeline:
//!
//! - `render_*` — one full CPU rasterization of a frame ("current" and "all"
//!   modes, with and without icons). Paid at most `max_fps` times a second.
//! - `diff_*`   — the frame diff that decides whether (and where) to commit.
//! - `event_*`  — the per-niri-event costs: the content signature and the row
//!   layout. Paid for every event that passes the IPC thread's filter.
//! - `tile_*`   — per-tile costs: the icon blit and hex-color parsing.
//! - `config_*` — the hot-reload path: TOML parse and equality.
//!
//! Three divan idioms are demonstrated here:
//!
//! 1. **Setup stays out of the timed region.** Inputs are built once in
//!    lazily-initialized statics (`OnceLock`) or thread-local caches, and the
//!    mutable render scratch is a thread-local — so the measured call reuses
//!    memory exactly like `App::render_scratch` does in production, and
//!    benchmarks never touch the disk (icon lookups are pre-resolved).
//! 2. **`divan::black_box` on results** stops the optimizer from deleting
//!    work whose only observable effect is a value nobody reads.
//! 3. **`consts` parameterization** instantiates the bench once per value
//!    using real const generics, so e.g. `event_signature` shows how the
//!    per-event cost scales with window count.
//!
//! [divan]: https://github.com/nvzqz/divan

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use niri_ipc::{Window, WindowLayout, Workspace};
use tiny_skia::Pixmap;

use nirimap::config::{parse_hex, AppearanceConfig, Config};
use nirimap::icons::{draw_icon, IconCache, SharedIcons};
use nirimap::ipc::Snapshot;
use nirimap::layout::{self, Row};
use nirimap::render::{diff_bbox, render_into, RowView};
use nirimap::signature::content_signature;

/// Physical frame size of the benchmark scene: a 569x100 logical widget on a
/// scale-2 output, the size observed in a live session. The "all"-mode
/// benches reuse it too, so all 6 rows squeeze into ~12 logical px each —
/// a real all-mode widget is ~3x taller. Tile-count-driven costs (the
/// dominant term) are representative; per-pixel costs (fills, the BGRA
/// swap, the diff walk) of all-mode benches are therefore ~3x understated.
const W: u32 = 1138;
const H: u32 = 200;

/// Deterministic synthetic niri state: `ws_count` workspaces with `tiles`
/// tiled windows each, on a single output. Tile sizes cycle through four
/// shapes so rasterization sees a realistic mix of aspect ratios, and
/// `app_id`s cycle through eight values so icon benches exercise the cache.
/// The scene is tiled-only: floating-window placement and the viewport
/// anchor estimate are not covered here (they need a populated outputs map
/// and viewport positions, which niri only reports for floats).
fn make_snapshot(ws_count: usize, tiles: usize) -> Snapshot {
    let mut snap = Snapshot::default();
    for ws in 1..=ws_count as u64 {
        snap.state.workspaces.workspaces.insert(
            ws,
            Workspace {
                id: ws,
                idx: (ws - 1) as u8,
                name: Some(format!("ws{ws}")),
                output: Some("DP-1".into()),
                is_active: ws == 1,
                is_focused: ws == 1,
                is_urgent: false,
                // Points at column 1's window (ids are ws*100 + col, col
                // starts at 1), so every workspace has a real last-focused
                // tile and build_row's anchor-column lookup gets exercised.
                active_window_id: Some(ws * 100 + 1),
            },
        );
        for col in 1..=tiles {
            let i = col - 1;
            let id = ws * 100 + col as u64;
            let (w, h) = match i % 4 {
                0 => (800.0, 600.0),
                1 => (1200.0, 800.0),
                2 => (600.0, 500.0),
                _ => (1000.0, 700.0),
            };
            snap.state.windows.windows.insert(
                id,
                Window {
                    id,
                    title: None,
                    app_id: Some(format!("app{}", i % 8)),
                    pid: None,
                    workspace_id: Some(ws),
                    is_focused: ws == 1 && col == 1,
                    is_floating: false,
                    is_urgent: false,
                    layout: WindowLayout {
                        pos_in_scrolling_layout: Some((col, 1)),
                        tile_size: (w, h),
                        window_size: (w as i32, h as i32),
                        tile_pos_in_workspace_view: None,
                        window_offset_in_tile: (0.0, 0.0),
                    },
                    focus_timestamp: None,
                },
            );
        }
    }
    snap
}

/// The default scene: 6 workspaces × 8 tiled windows.
fn scene() -> &'static Snapshot {
    static SCENE: OnceLock<Snapshot> = OnceLock::new();
    SCENE.get_or_init(|| make_snapshot(6, 8))
}

fn bench_config() -> &'static Config {
    static C: OnceLock<Config> = OnceLock::new();
    C.get_or_init(Config::default)
}

/// A second, distinct-but-equal Config. Comparing `bench_config()` against
/// itself would let LLVM fold the derived PartialEq into nothing (same
/// static, self-comparison); two separate allocations force the real walk.
fn bench_config_clone() -> &'static Config {
    static C: OnceLock<Config> = OnceLock::new();
    C.get_or_init(|| bench_config().clone())
}

fn appearance() -> &'static AppearanceConfig {
    &bench_config().appearance
}

fn empty_icons() -> &'static SharedIcons {
    static I: OnceLock<SharedIcons> = OnceLock::new();
    I.get_or_init(|| Arc::new(Mutex::new(IconCache::default())))
}

/// Icon cache pre-populated with a 48x48 pixmap for every app_id in the
/// scene, so icon benches measure the drawing path, never disk I/O or
/// decoding.
fn populated_icons() -> &'static SharedIcons {
    static I: OnceLock<SharedIcons> = OnceLock::new();
    I.get_or_init(|| {
        let icons = IconCache::default();
        for i in 0..8 {
            let mut pm = Pixmap::new(48, 48).unwrap();
            pm.fill(tiny_skia::Color::from_rgba8(137, 180, 250, 255));
            icons.insert(format!("app{i}"), pm);
        }
        Arc::new(Mutex::new(icons))
    })
}

/// Rows for "all" mode over the default scene, laid out once.
fn all_rows() -> &'static Vec<RowView<'static>> {
    static ROWS: OnceLock<Vec<RowView<'static>>> = OnceLock::new();
    ROWS.get_or_init(|| {
        scene()
            .state
            .workspaces
            .workspaces
            .values()
            .map(|ws| RowView {
                is_active: ws.is_active,
                row: layout::build_row(ws, &scene().state.windows.windows, None, None, None),
            })
            .collect()
    })
}

fn focused_row() -> &'static Row<'static> {
    static ROW: OnceLock<Row<'static>> = OnceLock::new();
    ROW.get_or_init(|| {
        let ws = layout::focused_workspace(&scene().state).unwrap();
        layout::build_row(ws, &scene().state.windows.windows, None, None, None)
    })
}

thread_local! {
    /// Reused render scratch, mirroring `App::render_scratch`: steady-state
    /// rendering must not allocate, so neither may the benchmark.
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

// ---------------------------------------------------------------------------
// render_*: one full frame rasterization (the per-redraw cost)
// ---------------------------------------------------------------------------

#[divan::bench]
fn render_current() {
    SCRATCH.with_borrow_mut(|scratch| {
        render_into(
            scratch,
            W,
            H,
            2.0,
            appearance(),
            "current",
            Some(focused_row()),
            &[],
            empty_icons(),
            false,
        )
        .expect("render");
    });
}

#[divan::bench]
fn render_all() {
    SCRATCH.with_borrow_mut(|scratch| {
        render_into(
            scratch,
            W,
            H,
            2.0,
            appearance(),
            "all",
            None,
            all_rows(),
            empty_icons(),
            false,
        )
        .expect("render");
    });
}

#[divan::bench]
fn render_all_icons() {
    SCRATCH.with_borrow_mut(|scratch| {
        render_into(
            scratch,
            W,
            H,
            2.0,
            appearance(),
            "all",
            None,
            all_rows(),
            populated_icons(),
            true,
        )
        .expect("render");
    });
}

// ---------------------------------------------------------------------------
// diff_*: the frame diff that gates every commit
// ---------------------------------------------------------------------------

/// (`base`, `base` again in a second allocation, a 32x32-pixel change, and a
/// fully changed frame). The second allocation matters: the memcmp fast path
/// must walk two distinct buffers, like `last_committed` vs the scratch.
type FramePair = (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>);

fn frames() -> &'static FramePair {
    static F: OnceLock<FramePair> = OnceLock::new();
    F.get_or_init(|| {
        let mut base = Vec::new();
        render_into(
            &mut base,
            W,
            H,
            2.0,
            appearance(),
            "all",
            None,
            all_rows(),
            empty_icons(),
            false,
        )
        .expect("render");
        let identical = base.clone();
        let mut small = base.clone();
        // Scribble a 32x32 block the way a moving tile edge would.
        for y in 40u32..72 {
            for x in 100u32..132 {
                let i = (y * W + x) as usize * 4;
                small[i..i + 4].copy_from_slice(&[168, 139, 243, 255]);
            }
        }
        let full = base.iter().map(|b| !b).collect();
        (base, identical, small, full)
    })
}

#[divan::bench]
fn diff_identical() {
    let f = frames();
    divan::black_box(diff_bbox(&f.0, &f.1, W, H));
}

#[divan::bench]
fn diff_small_region() {
    let f = frames();
    divan::black_box(diff_bbox(&f.0, &f.2, W, H));
}

#[divan::bench]
fn diff_full_frame() {
    let f = frames();
    divan::black_box(diff_bbox(&f.0, &f.3, W, H));
}

// ---------------------------------------------------------------------------
// event_*: costs paid per niri event
// ---------------------------------------------------------------------------

thread_local! {
    /// Per-window-count scenes for the `consts` benches. First use
    /// constructs the scene inside one timed iteration; divan's warm-up and
    /// the remaining samples amortize that to nothing.
    static SCENES: RefCell<HashMap<usize, Snapshot>> = RefCell::new(HashMap::new());
}

fn with_scene<R>(tiles: usize, f: impl FnOnce(&Snapshot) -> R) -> R {
    SCENES.with(|s| {
        let mut map = s.borrow_mut();
        f(map.entry(tiles).or_insert_with(|| make_snapshot(6, tiles)))
    })
}

#[divan::bench(consts = [4, 16, 64])]
fn event_signature<const TILES: usize>() {
    with_scene(TILES, |snap| {
        divan::black_box(content_signature(
            bench_config(),
            1,
            2,
            Some((W, H)),
            Some("DP-1"),
            2880.0,
            1800.0,
            &snap.state,
            &snap.outputs,
        ));
    });
}

#[divan::bench(consts = [4, 16, 64])]
fn event_build_row<const TILES: usize>() {
    with_scene(TILES, |snap| {
        let ws = layout::focused_workspace(&snap.state).unwrap();
        divan::black_box(layout::build_row(
            ws,
            &snap.state.windows.windows,
            None,
            None,
            None,
        ));
    });
}

#[divan::bench]
fn event_all_rows() {
    with_scene(8, |snap| {
        let rows = layout::all_rows(&snap.state);
        // The Vec borrows the RefCell guard, so it cannot escape the closure;
        // black-boxing a reference to the local still forces the full
        // sort-and-filter work.
        divan::black_box(&rows);
    });
}

// ---------------------------------------------------------------------------
// tile_*: per-tile costs
// ---------------------------------------------------------------------------

thread_local! {
    static TILE_TARGET: RefCell<Pixmap> = RefCell::new(Pixmap::new(96, 96).unwrap());
}

fn bench_icon() -> &'static Pixmap {
    static ICON: OnceLock<Pixmap> = OnceLock::new();
    ICON.get_or_init(|| {
        let mut pm = Pixmap::new(48, 48).unwrap();
        pm.fill(tiny_skia::Color::from_rgba8(137, 180, 250, 255));
        pm
    })
}

#[divan::bench]
fn tile_icon_blit() {
    TILE_TARGET.with_borrow_mut(|pix| {
        draw_icon(pix, bench_icon(), 2.0, 4.0, 4.0, 32.0, 32.0);
    });
}

#[divan::bench]
fn tile_parse_hex() {
    divan::black_box(parse_hex("#89b4fa"));
}

// ---------------------------------------------------------------------------
// config_*: the hot-reload path
// ---------------------------------------------------------------------------

const SAMPLE_TOML: &str = r##"[display]
height = 100
max_width_percent = 0.5
max_height_percent = 0.8
anchor = "top-right"
margin_x = 10
margin_y = 10
mode = "all"
follow_focus = true
max_fps = 30

[appearance]
background = "#1e1e2e"
background_opacity = 0.0
window_color = "#45475a"
focused_color = "#89b4fa"
border_color = "#6c7086"
border_width = 1
border_radius = 2
gap = 2
window_opacity = 0.7
focused_opacity = 1.0
show_icons = true
skip_windows_without_icons = false
workspace_gap = 4
active_workspace_border_color = "#89b4fa"
active_workspace_border_width = 2
active_window_border_color = "#f38ba8"
active_window_border_width = 2
"##;

#[divan::bench]
fn config_parse() {
    let parsed: Result<Config, _> = toml::from_str(SAMPLE_TOML);
    divan::black_box(parsed.expect("sample config must parse"));
}

#[divan::bench]
fn config_eq() {
    divan::black_box(*bench_config() == *bench_config_clone());
}

fn main() {
    divan::main();
}
