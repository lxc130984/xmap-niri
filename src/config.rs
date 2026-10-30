use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use anyhow::Result;
use calloop::channel::Sender;
use log::{info, warn};
use notify::{EventKind, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

use crate::ipc::UiMsg;

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub display: DisplayConfig,
    pub appearance: AppearanceConfig,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct DisplayConfig {
    /// Per-workspace row height in logical pixels.
    pub height: u32,
    /// Maximum widget width as a fraction of the output width (0.0 - 1.0).
    pub max_width_percent: f64,
    /// Maximum widget height as a fraction of the output height (all mode).
    pub max_height_percent: f64,
    /// Widget anchor: top-left, top-center, top-right, bottom-left, bottom-center,
    /// bottom-right, center.
    pub anchor: String,
    /// Horizontal margin from the anchored edge, logical pixels.
    pub margin_x: i32,
    /// Vertical margin from the anchored edge, logical pixels.
    pub margin_y: i32,
    /// "current" shows only the focused workspace, "all" stacks every workspace.
    pub mode: String,
    /// Follow the focused output; if false, use the first output.
    pub follow_focus: bool,
    /// Maximum rate of surface commits (size changes and frames alike) in
    /// frames per second. Continuous event streams (window drags, layout
    /// animations) never make the compositor re-composite the minimap faster
    /// than this.
    pub max_fps: f64,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct AppearanceConfig {
    pub background: String,
    pub background_opacity: f64,
    pub window_color: String,
    pub focused_color: String,
    pub border_color: String,
    pub border_width: f64,
    pub border_radius: f64,
    pub gap: f64,
    pub window_opacity: f64,
    pub focused_opacity: f64,
    /// Draw the application's desktop icon in each window tile instead of a
    /// plain rectangle.
    #[serde(default = "default_true")]
    pub show_icons: bool,
    /// When true, windows whose app_id has no resolvable icon are hidden
    /// entirely; when false (default) they fall back to a plain rectangle so
    /// every window is always represented on the map.
    #[serde(default)]
    pub skip_windows_without_icons: bool,
    pub workspace_gap: f64,
    pub active_workspace_border_color: String,
    pub active_workspace_border_width: f64,
    /// Border colour of the workspace's last-focused window.
    #[serde(default = "default_active_window_border_color")]
    pub active_window_border_color: String,
    /// Border width of the workspace's last-focused window.
    #[serde(default = "default_active_window_border_width")]
    pub active_window_border_width: f64,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            background: "#1e1e2e".into(),
            background_opacity: 0.0,
            window_color: "#45475a".into(),
            focused_color: "#89b4fa".into(),
            border_color: "#6c7086".into(),
            border_width: 1.0,
            border_radius: 2.0,
            gap: 2.0,
            window_opacity: 0.7,
            focused_opacity: 1.0,
            show_icons: true,
            skip_windows_without_icons: false,
            workspace_gap: 4.0,
            active_workspace_border_color: "#89b4fa".into(),
            active_workspace_border_width: 2.0,
            active_window_border_color: "#f38ba8".into(),
            active_window_border_width: 2.0,
        }
    }
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            height: 100,
            max_width_percent: 0.5,
            max_height_percent: 0.8,
            anchor: "top-right".into(),
            margin_x: 10,
            margin_y: 10,
            mode: "current".into(),
            follow_focus: true,
            max_fps: 30.0,
        }
    }
}

impl Config {
    /// Path of the config file: $XDG_CONFIG_HOME/nirimap/config.toml
    pub fn path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("nirimap")
            .join("config.toml")
    }

    /// Load the config; writes the default config on first run.
    /// A parse failure falls back to defaults (and logs), so a broken edit
    /// never kills the process.
    pub fn load() -> Result<Config> {
        let path = Self::path();
        if !path.exists() {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(&path, DEFAULT_CONFIG)?;
            info!("wrote default config to {}", path.display());
        }
        let text = fs::read_to_string(&path)?;
        match toml::from_str(&text) {
            Ok(cfg) => Ok(cfg),
            Err(err) => {
                warn!("failed to parse {}: {err}; using defaults", path.display());
                Ok(Config::default())
            }
        }
    }
}

/// True when a watcher event can mean the config file's *content* changed.
///
/// `EventKind::Access` (open / read / close-nowrite) is "someone looked at
/// the file", never a change — and the reload path itself reads the file, so
/// honoring Access events creates a self-sustaining
/// read → inotify event → reload → read loop that pins a CPU core (see
/// CPU-SPIN-ANALYSIS.md). Everything else that names the file passes and is
/// then mtime-gated on the consumer side.
pub fn event_changes_config(ev: &notify::Event, path: &Path) -> bool {
    if matches!(ev.kind, EventKind::Access(_)) {
        return false;
    }
    ev.paths.iter().any(|p| p == path)
}

/// Watch the config file and send a reload message on change.
pub fn spawn_config_watcher(path: &Path, tx: Sender<UiMsg>) -> Result<()> {
    let path = path.to_path_buf();
    let parent = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    thread::Builder::new()
        .name("nirimap-config".into())
        .spawn(move || {
            let mut watcher =
                match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                    if let Ok(ev) = res {
                        if event_changes_config(&ev, &path) {
                            tx.send(UiMsg::ConfigReload).ok();
                        }
                    }
                }) {
                    Ok(w) => w,
                    Err(err) => {
                        warn!("failed to start config watcher: {err}");
                        return;
                    }
                };
            if let Err(err) = watcher.watch(&parent, RecursiveMode::NonRecursive) {
                warn!("failed to watch config directory: {err}");
                return;
            }
            loop {
                thread::park();
            }
        })?;
    Ok(())
}

/// Hex-digit lookup table: value 0-15, or 16 for non-hex bytes.
const HEX_DIGIT: [u8; 256] = {
    let mut t = [16u8; 256];
    let mut d = 0;
    while d < 10 {
        t[b'0' as usize + d] = d as u8;
        d += 1;
    }
    let mut c = 0;
    while c < 6 {
        t[b'a' as usize + c] = 10 + c as u8;
        t[b'A' as usize + c] = 10 + c as u8;
        c += 1;
    }
    t
};

/// Parse "#rrggbb" into (r, g, b) u8 triple. A direct table-driven scan —
/// this runs once per tile per frame, and `from_str_radix`'s generic
/// machinery costs several times more than the six lookups.
pub fn parse_hex_u8(s: &str) -> Option<(u8, u8, u8)> {
    let s = s.trim_start_matches('#');
    let b = s.as_bytes();
    if b.len() != 6 {
        return None;
    }
    let mut v = [0u8; 3];
    for (i, &c) in b.iter().enumerate() {
        let d = HEX_DIGIT[c as usize];
        if d == 16 {
            return None;
        }
        v[i / 2] = (v[i / 2] << 4) | d;
    }
    Some((v[0], v[1], v[2]))
}

/// Parse "#rrggbb" into (r, g, b) floats in 0.0 - 1.0.
pub fn parse_hex(s: &str) -> Option<(f32, f32, f32)> {
    let (r, g, b) = parse_hex_u8(s)?;
    Some((r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0))
}

fn default_true() -> bool {
    true
}

fn default_active_window_border_color() -> String {
    "#f38ba8".into()
}

fn default_active_window_border_width() -> f64 {
    2.0
}

const DEFAULT_CONFIG: &str = r##"# nirimap configuration

[display]
# Height of one workspace row (logical pixels).
height = 100
# Maximum widget width as a fraction of the output width.
max_width_percent = 0.5
# Maximum widget height as a fraction of the output height ("all" mode only).
max_height_percent = 0.8
# Widget position: top-left, top-center, top-right, bottom-left, bottom-center,
# bottom-right, center.
anchor = "top-right"
margin_x = 10
margin_y = 10
# "current" = show only the focused workspace; "all" = stack every workspace.
mode = "current"
# Follow the focused output. When false, the first output is used.
follow_focus = true
# Maximum commit rate of the minimap, in frames per second. Lower it (e.g. 15
# or 10) to save GPU/CPU at the cost of slightly choppier motion in the map.
max_fps = 30

[appearance]
background = "#1e1e2e"
background_opacity = 0.0
window_color = "#45475a"
focused_color = "#89b4fa"
border_color = "#6c7086"
border_width = 1
border_radius = 2
# gap = 0 can show hairline seams between tiles (device-pixel snapping).
gap = 2
window_opacity = 0.7
focused_opacity = 1.0
show_icons = true
# Windows without a resolvable icon: false = draw them as plain rectangles
# (every window is always on the map), true = hide them entirely.
skip_windows_without_icons = false
workspace_gap = 4
active_workspace_border_color = "#89b4fa"
active_workspace_border_width = 2
# Border marking the workspace's last-focused window in the "all" preview.
active_window_border_color = "#f38ba8"
active_window_border_width = 2
"##;

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, AccessMode, CreateKind, DataChange, ModifyKind, RenameMode};

    #[test]
    fn defaults_and_parse_roundtrip() {
        let cfg = Config::default();
        assert_eq!(cfg.display.max_fps, 30.0);
        assert!(!cfg.appearance.skip_windows_without_icons);

        let text = toml::to_string(&cfg).unwrap();
        let re: Config = toml::from_str(&text).unwrap();
        assert_eq!(re.display.max_fps, 30.0);
        assert!(!re.appearance.skip_windows_without_icons);

        // Partial configs fall back to the defaults for the new fields.
        let partial = toml::from_str::<Config>("[display]\nmode = \"all\"\n").unwrap();
        assert_eq!(partial.display.max_fps, 30.0);
        assert!(!partial.appearance.skip_windows_without_icons);
    }

    fn ev(kind: EventKind, path: &Path) -> notify::Event {
        notify::Event {
            kind,
            paths: vec![path.to_path_buf()],
            attrs: Default::default(),
        }
    }

    #[test]
    fn access_events_never_trigger_a_reload() {
        // The hot-reload loop of CPU-SPIN-ANALYSIS.md was fed by exactly these
        // events: our own reload reads the file, inotify echoes open/read/
        // close-nowrite, and honoring them spins the loop forever.
        let path = PathBuf::from("/cfg/nirimap/config.toml");
        for kind in [
            EventKind::Access(AccessKind::Any),
            // The exact variant notify's inotify backend emits for IN_OPEN —
            // the event that fed the original spin loop.
            EventKind::Access(AccessKind::Open(AccessMode::Any)),
            EventKind::Access(AccessKind::Open(AccessMode::Read)),
            EventKind::Access(AccessKind::Read),
            EventKind::Access(AccessKind::Close(AccessMode::Read)),
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
        ] {
            assert!(
                !event_changes_config(&ev(kind, &path), &path),
                "Access event {kind:?} must not trigger a reload"
            );
        }
    }

    #[test]
    fn content_changes_trigger_a_reload() {
        let path = PathBuf::from("/cfg/nirimap/config.toml");
        for kind in [
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Create(CreateKind::File),
            // Atomic-replace editors land the rename on the config path.
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        ] {
            assert!(
                event_changes_config(&ev(kind, &path), &path),
                "{kind:?} on the config path should trigger a reload"
            );
        }
    }

    #[test]
    fn events_for_other_paths_are_ignored() {
        let path = PathBuf::from("/cfg/nirimap/config.toml");
        let other = Path::new("/cfg/nirimap/config.toml.tmp");
        assert!(!event_changes_config(
            &ev(
                EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                other
            ),
            &path
        ));
    }

    #[test]
    fn config_equality_detects_content_changes() {
        // The reload path skips work when the parsed config is unchanged.
        let a = Config::default();
        let mut b = a.clone();
        assert!(a == b);
        b.appearance.window_opacity = 0.9;
        assert!(a != b);
    }
}
