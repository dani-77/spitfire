//! spitfire's Lua config loader — a single declarative file, dwm
//! `config.h`-style, but in Lua and reloadable at runtime without a
//! recompile (`spitfire.reload()` / `spitfirectl reload` in Phase 3).
//!
//! Default path: [`Config::default_path`]
//! (`$XDG_CONFIG_HOME/spitfire/config.lua`, falling back to
//! `~/.config/spitfire/config.lua`).
//!
//! The functions exposed in Lua (`spitfire.bind`, `spitfire.spawn`, ...)
//! don't have access to compositor state — they only push [`Command`]s onto
//! a shared queue. Whoever loads the config is responsible for draining
//! that queue (via [`Config::invoke_bind`] or right after [`Config::load`])
//! and applying each `Command` to the compositor.

mod api;
mod bind;
mod check;
mod command;
mod gesture;
mod rule;
mod wheel;

pub use bind::{Bind, Modifiers};
pub use command::Command;
pub use gesture::{Gesture, GestureDirection};
pub use rule::WindowRule;
pub use wheel::{WheelBind, WheelDirection};
pub use xkbcommon::xkb::Keysym;

use mlua::Lua;
use std::{cell::RefCell, path::PathBuf, rc::Rc};
use tracing::warn;

/// `spitfire.border = { width = 2, active = "#7aa2f7", inactive = "#414868", radius = 8 }`.
///
/// `radius`: corner radius in logical pixels, `0` (the default) draws the
/// classic square-cornered border exactly as before — see
/// `render::border_elements`'s doc comment for how a nonzero radius changes
/// what gets drawn.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BorderConfig {
    pub width: i32,
    pub active: u32,
    pub inactive: u32,
    pub radius: i32,
}

impl Default for BorderConfig {
    fn default() -> Self {
        BorderConfig {
            width: 2,
            active: 0x7aa2f7,
            inactive: 0x414868,
            radius: 0,
        }
    }
}

/// `spitfire.anim = { enabled = true, duration = 150 }` — open/move-resize
/// window animations. `duration` is milliseconds. `enabled = false` or
/// `duration <= 0` disables both; purely visual, doesn't affect layout,
/// focus, or hit-testing (see `crate::anim` in the `spitfire` crate).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AnimConfig {
    pub enabled: bool,
    pub duration_ms: i32,
}

impl Default for AnimConfig {
    fn default() -> Self {
        AnimConfig {
            enabled: true,
            duration_ms: 150,
        }
    }
}

impl AnimConfig {
    pub fn duration(&self) -> std::time::Duration {
        if self.enabled && self.duration_ms > 0 {
            std::time::Duration::from_millis(self.duration_ms as u64)
        } else {
            std::time::Duration::ZERO
        }
    }
}

/// `spitfire.blur = { radius = 20 }` — strength of the `spitfire.rule({
/// blur = true })` blur-behind backdrop, shared by every window that opts
/// in (no per-window override yet). Roughly a pixel radius: the actual
/// shader is a two-pass separable Gaussian with a fixed tap count, this
/// scales how far apart those taps sample — `0` disables blur entirely
/// (skipped before any GL work happens, see `crate::blur` in the
/// `spitfire` crate) without needing to touch individual rules.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlurConfig {
    pub radius: i32,
}

impl Default for BlurConfig {
    fn default() -> Self {
        BlurConfig { radius: 20 }
    }
}

/// One drop shadow's look: how soft it is, how far it grows past the
/// window, where it's moved to, and its color (`0xTTRRGGBB`, see
/// `parse_hex_color`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShadowSpec {
    pub softness: i32,
    pub spread: i32,
    pub offset_x: i32,
    pub offset_y: i32,
    pub color: u32,
}

/// A shadow under the layer-shell surfaces whose namespace is `namespace`
/// (an exact match), with rounded corners of `radius`.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerShadow {
    pub namespace: String,
    pub radius: i32,
    pub spec: ShadowSpec,
}

/// `spitfire.shadow = { enable = true, softness = 30, spread = 5,
/// offset = { x = 0, y = 5 }, color = "#00000070", inactive = "#00000038",
/// floating = { softness = 55, offset = { x = 0, y = 20 }, color = "#00000080" },
/// layers = { { namespace = "...", radius = 28, softness = 30, ... } } }`.
///
/// Drop shadows behind windows (off unless `enable = true`), shaped by
/// `spitfire.border.radius`. `color` is the focused window's, `inactive`
/// the others'. `floating` overrides any of the fields for floating
/// windows. `layers` adds shadows under layer-shell surfaces (panels,
/// popups) by namespace, independently of `enable`.
#[derive(Debug, Clone, PartialEq)]
pub struct ShadowConfig {
    pub enabled: bool,
    pub tiled: ShadowSpec,
    pub inactive_color: u32,
    pub floating: ShadowSpec,
    pub layers: Vec<LayerShadow>,
}

impl Default for ShadowConfig {
    fn default() -> Self {
        let tiled = ShadowSpec {
            softness: 30,
            spread: 5,
            offset_x: 0,
            offset_y: 5,
            color: 0x8f000000,
        };
        ShadowConfig {
            enabled: false,
            tiled,
            inactive_color: 0xc7000000,
            floating: tiled,
            layers: Vec::new(),
        }
    }
}

/// `spitfire.bar = { enable = true, height = 24, bg = "#1e1e2e", fg = "#6c7086", fg_active = "#cdd6f4" }`.
///
/// Phase 8, off by default. Drawn by the compositor itself, not a client —
/// see `crate::bar` in the `spitfire` crate (there is no protocol/IPC
/// involved, so nothing to expose from this crate beyond these colors).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BarConfig {
    pub enabled: bool,
    pub height: i32,
    pub bg: u32,
    pub fg: u32,
    pub fg_active: u32,
}

impl Default for BarConfig {
    fn default() -> Self {
        BarConfig {
            enabled: false,
            height: 24,
            bg: 0x1e1e2e,
            fg: 0x6c7086,
            fg_active: 0xcdd6f4,
        }
    }
}

/// `spitfire.workspace.max = 9` — caps how far `spitfire.workspace.next()`
/// dynamically grows the workspace list (see `Command::WorkspaceCycle`'s
/// own doc comment for why `next()`/`prev()` exist at all). `0` means
/// unbounded, matching `spitfire.workspace.focus(n)`'s own niri-style
/// "just creates it" behavior, which this never touches — `.focus(n)`/
/// `spitfire.rule({ workspace = n })` are explicit, deliberate targets,
/// only `.next()`'s *repeated, boundless* growth (a touchpad swipe has no
/// natural "you've gone far enough" signal the way typing a number does)
/// needed a cap. Defaults to `9` — not arbitrary: both `examples/
/// config.lua` and this project's own docs already bind `Mod+1`-`9` to
/// `spitfire.workspace.focus(1)`-`focus(9)`, so 9 is the number every
/// example config's own keybindings already assume exists.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorkspaceConfig {
    pub max: usize,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        WorkspaceConfig { max: 9 }
    }
}

/// `spitfire.output = { scale = 1.0 }`.
///
/// Niri-style output scale: a fractional multiplier applied to every output
/// at startup (`1.0` is the classic 1:1 behavior, unchanged from before this
/// existed). Purely a starting value — `Mod+Shift+P`/`M` already rescale
/// outputs live at runtime (see `KeyAction::ScaleUp`/`ScaleDown` in
/// `input_handler.rs`); this just seeds that same mechanism instead of
/// always starting at `1.0`, and re-applies on `spitfire.reload()` too.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutputConfig {
    pub scale: f64,
}

impl Default for OutputConfig {
    fn default() -> Self {
        OutputConfig { scale: 1.0 }
    }
}

/// `spitfire.scroller = { default_width = 0.5, widths = { 1/3, 1/2, 2/3 } }`
/// — the scrolling ("paper") layout: the width a new window's column gets
/// (a fraction of the usable width) and the widths
/// `spitfire.window.cycle_width()` steps through, as Niri's
/// default-column-width and preset-column-widths.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrollerConfig {
    pub default_width: f64,
    pub widths: Vec<f64>,
}

impl Default for ScrollerConfig {
    fn default() -> Self {
        ScrollerConfig {
            default_width: 0.5,
            widths: vec![1.0 / 3.0, 0.5, 2.0 / 3.0],
        }
    }
}

/// How a monitor's image is turned, as wl_output names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputTransform {
    Normal,
    Rotate90,
    Rotate180,
    Rotate270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

impl OutputTransform {
    /// `"normal"`, `"90"`, `"180"`, `"270"`, `"flipped"`, `"flipped-90"`,
    /// `"flipped-180"`, `"flipped-270"`.
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "normal" => OutputTransform::Normal,
            "90" => OutputTransform::Rotate90,
            "180" => OutputTransform::Rotate180,
            "270" => OutputTransform::Rotate270,
            "flipped" => OutputTransform::Flipped,
            "flipped-90" => OutputTransform::Flipped90,
            "flipped-180" => OutputTransform::Flipped180,
            "flipped-270" => OutputTransform::Flipped270,
            _ => return None,
        })
    }
}

/// A display mode asked for by `spitfire.outputs`: `"1920x1080"` or
/// `"1920x1080@60"` (refresh in Hz, matched to the nearest the monitor
/// offers).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModeSpec {
    pub width: i32,
    pub height: i32,
    pub refresh_hz: Option<f64>,
}

impl ModeSpec {
    pub fn parse(text: &str) -> Option<Self> {
        let (size, refresh) = match text.split_once('@') {
            Some((size, refresh)) => (size, Some(refresh.trim().parse::<f64>().ok()?)),
            None => (text, None),
        };
        let (w, h) = size.trim().split_once('x')?;
        Some(ModeSpec {
            width: w.trim().parse().ok()?,
            height: h.trim().parse().ok()?,
            refresh_hz: refresh,
        })
    }
}

/// One monitor's settings from `spitfire.outputs`, by connector name
/// (`eDP-1`, `HDMI-A-1`, ... as `spitfirectl list-outputs` shows them):
///
/// `spitfire.outputs = { ["eDP-1"] = { mode = "1920x1080@60", scale = 1.25,
/// position = { x = 0, y = 0 }, transform = "normal" } }`
///
/// Anything left out keeps spitfire's default: the preferred mode,
/// `spitfire.output.scale`, no transform, and the next place to the right
/// of the monitors already there.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputSpec {
    pub name: String,
    pub mode: Option<ModeSpec>,
    pub scale: Option<f64>,
    pub position: Option<(i32, i32)>,
    pub transform: Option<OutputTransform>,
}

/// `spitfire.keyboard = { layout = "pt", variant = "", model = "", options = "", rules = "" }`.
///
/// Same fields/meaning as `xkbcommon`'s `XkbConfig` (and `setxkbmap`'s
/// flags of the same names) — empty string means "let xkbcommon pick its
/// own default", which for `layout` in practice resolves to "us". Applied
/// once at startup and again on every `spitfire.reload()` (the keyboard
/// isn't recreated, just re-keymapped — see `KeyboardHandle::set_xkb_config`
/// in the `spitfire` crate).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardConfig {
    pub rules: String,
    pub model: String,
    pub layout: String,
    pub variant: String,
    pub options: Option<String>,
    /// `spitfire.keyboard.repeat_delay` (ms) and `.repeat_rate` (repeats
    /// per second) — sent to clients via `wl_keyboard.repeat_info`; the
    /// compositor itself never synthesizes repeat key events, each client
    /// runs its own repeat timer off these two numbers. Defaults (600ms /
    /// 25) match typical desktop norms (GNOME/KDE/X11 sit in the 450-660ms
    /// range). A too-tight `repeat_delay` isn't cosmetic: measured against
    /// a live session log, ~8% of ordinary keystrokes hold the key for
    /// 200ms or longer (median hold ~120ms, but the tail is long) — with a
    /// 200ms delay, every one of those spuriously starts the client's repeat
    /// timer, which reads as "keys repeating randomly" even though the
    /// compositor forwarded one clean press/release pair, every time.
    pub repeat_delay: i32,
    pub repeat_rate: i32,
}

impl Default for KeyboardConfig {
    fn default() -> Self {
        KeyboardConfig {
            rules: String::new(),
            model: String::new(),
            layout: String::new(),
            variant: String::new(),
            options: None,
            repeat_delay: 600,
            repeat_rate: 25,
        }
    }
}

/// A loaded Lua config: keeps the Lua interpreter alive (binds keep
/// closures in its registry) plus the data already extracted from the
/// global `spitfire` table after the script has run.
pub struct Config {
    lua: Lua,
    binds: Rc<RefCell<Vec<Bind>>>,
    rules: Rc<RefCell<Vec<WindowRule>>>,
    gestures: Rc<RefCell<Vec<Gesture>>>,
    wheel_binds: Rc<RefCell<Vec<WheelBind>>>,
    commands: Rc<RefCell<Vec<Command>>>,
    pub autostart: Vec<String>,
    pub gaps: spitfire_layout::Gaps,
    pub border: BorderConfig,
    pub bar: BarConfig,
    pub keyboard: KeyboardConfig,
    pub output: OutputConfig,
    pub anim: AnimConfig,
    pub blur: BlurConfig,
    pub shadow: ShadowConfig,
    /// `spitfire.scroller` — see `ScrollerConfig`.
    pub scroller: ScrollerConfig,
    /// `spitfire.layout.default = "paper"` — the layout every workspace
    /// starts with (tile when unset or unknown).
    pub default_layout: spitfire_layout::LayoutMode,
    /// Settings config.lua set that spitfire doesn't know (typos such as
    /// `spitfire.anim.enabeld`), as dotted names; spitfire warns about
    /// them. See `check`.
    pub unknown_settings: Vec<String>,
    /// `spitfire.outputs` — per-monitor settings. See `OutputSpec`.
    pub outputs: Vec<OutputSpec>,
    /// `spitfire.environment = { QT_QPA_PLATFORMTHEME = "gtk3", ... }` —
    /// variables spitfire sets on itself, so every client it starts
    /// inherits them (Niri's `environment {}`). Sorted by name.
    pub environment: Vec<(String, String)>,
    pub workspace: WorkspaceConfig,
    /// `spitfire.focus_follows_mouse = true` — sloppy focus: hovering a
    /// window gives it keyboard focus without raising/reordering it
    /// (raising stays click-only). Hovering empty space (gaps, wallpaper,
    /// a layer-surface like a bar) leaves focus wherever it was. Off by
    /// default — click-to-focus keeps working exactly as before unless
    /// this is turned on. See `SpitfireState::update_keyboard_focus_hover`
    /// in the `spitfire` crate.
    pub focus_follows_mouse: bool,
    /// `spitfire.snap = <px>` — a window being moved with the mouse snaps
    /// to the edges of the output's usable area once within this many
    /// pixels of one, as in dwm. Default 32; 0 turns it off. See
    /// `PointerMoveSurfaceGrab` in the `spitfire` crate.
    pub snap: u32,
}

impl Config {
    /// `$XDG_CONFIG_HOME/spitfire/config.lua`, falling back to
    /// `~/.config/spitfire/config.lua`.
    pub fn default_path() -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("spitfire/config.lua");
            }
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        PathBuf::from(home).join(".config/spitfire/config.lua")
    }

    /// Loads and runs the file at `path`.
    ///
    /// If it doesn't exist, that's not an error — returns a config with
    /// default values (no binds, default gaps/border) and a log warning:
    /// spitfire keeps starting with no Lua config at all, same as dwm
    /// starting with the sample `config.h` if you never touch it.
    pub fn load(path: &std::path::Path) -> mlua::Result<Config> {
        let lua = Lua::new();
        let commands = Rc::new(RefCell::new(Vec::new()));
        let binds = Rc::new(RefCell::new(Vec::new()));
        let autostart = Rc::new(RefCell::new(Vec::new()));
        let rules = Rc::new(RefCell::new(Vec::new()));
        let gestures = Rc::new(RefCell::new(Vec::new()));
        let wheel_binds = Rc::new(RefCell::new(Vec::new()));

        api::install(
            &lua,
            commands.clone(),
            binds.clone(),
            autostart.clone(),
            rules.clone(),
            gestures.clone(),
            wheel_binds.clone(),
        )?;

        match std::fs::read_to_string(path) {
            Ok(src) => {
                lua.load(&src).set_name(path.to_string_lossy()).exec()?;
            }
            Err(err) => {
                warn!(
                    path = %path.display(),
                    %err,
                    "no Lua config file found, starting with default values"
                );
            }
        }

        let (gaps, border, bar, keyboard, output, anim, blur, workspace, focus_follows_mouse, snap) =
            api::read_globals(&lua)?;
        let shadow = api::read_shadow(&lua);
        let environment = api::read_environment(&lua);
        let outputs = api::read_outputs(&lua);
        let scroller = api::read_scroller(&lua);
        let default_layout = api::read_default_layout(&lua);
        let unknown_settings = check::unknown_settings(&lua);
        // Can't `Rc::try_unwrap` here: the `spitfire.autostart` closure kept
        // inside `lua` holds a live reference to this Rc for as long as
        // `lua` exists. `autostart` only ever gets filled in the script's
        // top-level body (not from binds that fire later), so a plain
        // clone of its contents is enough.
        let autostart = autostart.borrow().clone();

        Ok(Config {
            lua,
            binds,
            rules,
            gestures,
            wheel_binds,
            commands,
            autostart,
            gaps,
            border,
            bar,
            keyboard,
            output,
            anim,
            blur,
            shadow,
            scroller,
            default_layout,
            unknown_settings,
            outputs,
            environment,
            workspace,
            focus_follows_mouse,
            snap,
        })
    }

    /// Every `Command` pushed since the last call — by the script's
    /// top-level body (calls outside of any bind) or by the last
    /// [`Config::invoke_bind`].
    pub fn drain_commands(&self) -> Vec<Command> {
        self.commands.borrow_mut().drain(..).collect()
    }

    /// Finds the first bind whose modifiers and key match the event
    /// exactly — returns an index, not the `Bind` itself, so callers never
    /// need to see `mlua::RegistryKey`.
    /// The bindings with a title, as (combo, title), for the hotkey
    /// overlay — the one that wins for each combo (the first), in the
    /// order config.lua made them.
    pub fn hotkeys(&self) -> Vec<(String, String)> {
        let binds = self.binds.borrow();
        let mut seen = Vec::new();
        let mut list = Vec::new();
        for bind in binds.iter() {
            let combo = bind.combo();
            if seen.contains(&combo) {
                continue;
            }
            seen.push(combo.clone());
            if let Some(title) = &bind.title {
                list.push((combo, title.clone()));
            }
        }
        list
    }

    pub fn find_bind(&self, mods: Modifiers, keysym: Keysym) -> Option<usize> {
        self.binds
            .borrow()
            .iter()
            .position(|b| b.matches(mods, keysym))
    }

    /// Invokes bind `idx` (calls the Lua closure) and returns the
    /// `Command`s it — and anything it called — pushed.
    pub fn invoke_bind(&self, idx: usize) -> mlua::Result<Vec<Command>> {
        {
            let binds = self.binds.borrow();
            let bind = binds
                .get(idx)
                .ok_or_else(|| mlua::Error::RuntimeError(format!("invalid bind: {idx}")))?;
            let func: mlua::Function = self.lua.registry_value(&bind.callback)?;
            func.call::<()>(())?;
        }
        Ok(self.drain_commands())
    }

    /// The registered `spitfire.rule({...})` rules.
    pub fn rules(&self) -> std::cell::Ref<'_, Vec<WindowRule>> {
        self.rules.borrow()
    }

    /// Whether any `spitfire.gesture` is registered for this many fingers
    /// (or for "any", `fingers == 0`) — checked at `GestureSwipeBegin`,
    /// before a direction is knowable, to decide whether this whole swipe
    /// sequence should be intercepted (never forwarded to the focused
    /// client) or passed through untouched. See
    /// `SpitfireState::on_gesture_swipe_begin` in the `spitfire` crate.
    pub fn has_gesture_for_fingers(&self, fingers: u32) -> bool {
        self.gestures
            .borrow()
            .iter()
            .any(|g| g.matches_fingers(fingers))
    }

    /// Finds the first `spitfire.gesture` matching `fingers`/`direction` —
    /// same "index, not the value" shape as `find_bind`.
    pub fn find_gesture(&self, fingers: u32, direction: GestureDirection) -> Option<usize> {
        self.gestures
            .borrow()
            .iter()
            .position(|g| g.matches(fingers, direction))
    }

    /// Invokes gesture `idx` — same mechanics as `invoke_bind`.
    pub fn invoke_gesture(&self, idx: usize) -> mlua::Result<Vec<Command>> {
        {
            let gestures = self.gestures.borrow();
            let gesture = gestures
                .get(idx)
                .ok_or_else(|| mlua::Error::RuntimeError(format!("invalid gesture: {idx}")))?;
            let func: mlua::Function = self.lua.registry_value(&gesture.callback)?;
            func.call::<()>(())?;
        }
        Ok(self.drain_commands())
    }

    /// Finds the first `spitfire.wheel` matching `mods`/`direction` — same
    /// "index, not the value" shape as `find_bind`.
    pub fn find_wheel(&self, mods: Modifiers, direction: WheelDirection) -> Option<usize> {
        self.wheel_binds
            .borrow()
            .iter()
            .position(|w| w.matches(mods, direction))
    }

    /// Invokes wheel bind `idx` — same mechanics as `invoke_bind`.
    pub fn invoke_wheel(&self, idx: usize) -> mlua::Result<Vec<Command>> {
        {
            let wheel_binds = self.wheel_binds.borrow();
            let wheel = wheel_binds
                .get(idx)
                .ok_or_else(|| mlua::Error::RuntimeError(format!("invalid wheel bind: {idx}")))?;
            let func: mlua::Function = self.lua.registry_value(&wheel.callback)?;
            func.call::<()>(())?;
        }
        Ok(self.drain_commands())
    }
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("binds", &self.binds.borrow().len())
            .field("rules", &self.rules.borrow().len())
            .field("autostart", &self.autostart)
            .field("gaps", &self.gaps)
            .field("border", &self.border)
            .field("bar", &self.bar)
            .field("keyboard", &self.keyboard)
            .field("output", &self.output)
            .field("anim", &self.anim)
            .field("blur", &self.blur)
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_str(src: &str) -> Config {
        let mut file = tempfile();
        file.write_all(src.as_bytes()).unwrap();
        Config::load(file.path()).unwrap()
    }

    // A tiny tempfile helper so we don't need the `tempfile` crate just
    // for tests: a file in the test process's own temp directory.
    struct TempFile {
        path: PathBuf,
        file: std::fs::File,
    }
    impl TempFile {
        fn path(&self) -> &std::path::Path {
            &self.path
        }
        fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
            use std::io::Write as _;
            self.file.write_all(buf)?;
            self.file.flush()
        }
    }
    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
    fn tempfile() -> TempFile {
        let path = std::env::temp_dir().join(format!(
            "spitfire-config-test-{}-{:?}.lua",
            std::process::id(),
            std::thread::current().id()
        ));
        let file = std::fs::File::create(&path).unwrap();
        TempFile { path, file }
    }

    #[test]
    fn missing_config_file_falls_back_to_defaults() {
        let config =
            Config::load(std::path::Path::new("/nonexistent/spitfire/config.lua")).unwrap();
        assert!(config.drain_commands().is_empty());
        assert_eq!(config.gaps, spitfire_layout::Gaps::default());
        assert_eq!(config.autostart, Vec::<String>::new());
    }

    #[test]
    fn reads_gaps_and_border_tables() {
        let config = load_str(
            r##"
            spitfire.gaps = { inner = 4, outer = 12 }
            spitfire.border = { width = 3, active = "#ff0000", inactive = "#00ff00" }
            "##,
        );
        assert_eq!(config.gaps.inner, 4);
        assert_eq!(config.gaps.outer, 12);
        assert_eq!(config.border.width, 3);
        assert_eq!(config.border.active, 0xff0000);
        assert_eq!(config.border.inactive, 0x00ff00);
        assert_eq!(config.border.radius, 0);
    }

    #[test]
    fn reads_border_radius() {
        let config = load_str(r#"spitfire.border = { radius = 10 }"#);
        assert_eq!(config.border.radius, 10);
    }

    #[test]
    fn blur_radius_defaults_and_reads() {
        assert_eq!(load_str("").blur.radius, 20);
        let config = load_str(r#"spitfire.blur = { radius = 8 }"#);
        assert_eq!(config.blur.radius, 8);
    }

    #[test]
    fn unknown_settings_are_listed_known_ones_are_not() {
        let config = load_str(
            r##"
            spitfire.ani = { enabled = true }
            spitfire.anim = { enabeld = false, duration = 100 }
            spitfire.gaps = { inner = 4 }
            spitfire.shadow = { enable = true, offset = { x = 1, z = 2 },
              layers = { { namespace = "x", colour = "#000000" } } }
            spitfire.outputs = { ["eDP-1"] = { scale = 1, rotate = "90" } }
            spitfire.environment = { ANYTHING = "goes" }
            spitfire.bind("Mod4", "t", function() end)
            "##,
        );
        assert_eq!(
            config.unknown_settings,
            vec![
                "spitfire.ani".to_string(),
                "spitfire.anim.enabeld".to_string(),
                "spitfire.outputs[\"eDP-1\"].rotate".to_string(),
                "spitfire.shadow.layers[1].colour".to_string(),
                "spitfire.shadow.offset.z".to_string(),
            ]
        );
        assert!(load_str("").unknown_settings.is_empty());
    }

    #[test]
    fn default_layout_reads_and_falls_back_to_tile() {
        use spitfire_layout::LayoutMode;
        assert_eq!(load_str("").default_layout, LayoutMode::Tile);
        assert_eq!(
            load_str(r#"spitfire.layout.default = "paper""#).default_layout,
            LayoutMode::Scroller
        );
        assert_eq!(
            load_str(r#"spitfire.layout.default = "nonsense""#).default_layout,
            LayoutMode::Tile
        );
    }

    #[test]
    fn scroller_defaults_and_reads() {
        assert_eq!(load_str("").scroller, ScrollerConfig::default());
        let config =
            load_str(r#"spitfire.scroller = { default_width = 0.6, widths = { 0.25, 0.75, 2 } }"#);
        assert_eq!(config.scroller.default_width, 0.6);
        // Out-of-range widths are dropped.
        assert_eq!(config.scroller.widths, vec![0.25, 0.75]);
    }

    #[test]
    fn outputs_read_by_name() {
        assert!(load_str("").outputs.is_empty());
        let config = load_str(
            r#"spitfire.outputs = {
              ["eDP-1"] = { mode = "1920x1080@60", scale = 1.25, position = { x = 0, y = 0 }, transform = "90" },
              ["HDMI-A-1"] = { mode = "2560x1440" },
              ["DP-1"] = { mode = "bad", transform = "sideways" },
            }"#,
        );
        let edp = config.outputs.iter().find(|o| o.name == "eDP-1").unwrap();
        assert_eq!(
            edp.mode,
            Some(ModeSpec {
                width: 1920,
                height: 1080,
                refresh_hz: Some(60.0)
            })
        );
        assert_eq!(edp.scale, Some(1.25));
        assert_eq!(edp.position, Some((0, 0)));
        assert_eq!(edp.transform, Some(OutputTransform::Rotate90));
        let hdmi = config
            .outputs
            .iter()
            .find(|o| o.name == "HDMI-A-1")
            .unwrap();
        assert_eq!(hdmi.mode.unwrap().refresh_hz, None);
        let dp = config.outputs.iter().find(|o| o.name == "DP-1").unwrap();
        assert_eq!((dp.mode, dp.transform), (None, None));
    }

    #[test]
    fn environment_reads_string_pairs_sorted() {
        assert!(load_str("").environment.is_empty());
        let config = load_str(
            r#"spitfire.environment = { TERMINAL = "alacritty", QT_QPA_PLATFORMTHEME = "gtk3", BAD = 3 }"#,
        );
        assert_eq!(
            config.environment,
            vec![
                ("QT_QPA_PLATFORMTHEME".to_string(), "gtk3".to_string()),
                ("TERMINAL".to_string(), "alacritty".to_string()),
            ]
        );
    }

    #[test]
    fn hotkeys_list_titled_bindings_once() {
        let config = load_str(
            r#"
            spitfire.bind("Mod4", "t", function() end, "Open terminal")
            spitfire.bind("Mod4+Shift", "q", function() end)
            spitfire.bind("Mod4", "t", function() end, "Shadowed")
            "#,
        );
        assert_eq!(
            config.hotkeys(),
            vec![("Super+t".to_string(), "Open terminal".to_string())]
        );
    }

    #[test]
    fn rule_backdrop_false_sets_no_backdrop() {
        let config = load_str(
            r#"
            spitfire.rule({ app_id = "Alacritty", backdrop = false })
            spitfire.rule({ app_id = "foot" })
            "#,
        );
        let rules = config.rules();
        assert!(rules[0].no_backdrop);
        assert!(!rules[1].no_backdrop);
    }

    #[test]
    fn shadow_defaults_off_and_reads_every_field() {
        assert!(!load_str("").shadow.enabled);
        let config = load_str(
            r##"
            spitfire.shadow = {
              enable = true, softness = 40, spread = 2, offset = { x = 1, y = 14 },
              color = "#0000006b", inactive = "#00000038",
              floating = { softness = 55, color = "#00000080" },
              layers = { { namespace = "pmmac-popup", radius = 28, offset = { y = 10 } } },
            }
            "##,
        );
        let shadow = config.shadow;
        assert!(shadow.enabled);
        assert_eq!(shadow.tiled.softness, 40);
        assert_eq!(shadow.tiled.spread, 2);
        assert_eq!((shadow.tiled.offset_x, shadow.tiled.offset_y), (1, 14));
        assert_eq!(shadow.tiled.color, 0x94000000);
        assert_eq!(shadow.inactive_color, 0xc7000000);
        // floating inherits what it doesn't set
        assert_eq!(shadow.floating.softness, 55);
        assert_eq!(shadow.floating.spread, 2);
        assert_eq!(shadow.floating.offset_y, 14);
        assert_eq!(shadow.floating.color, 0x7f000000);
        assert_eq!(shadow.layers.len(), 1);
        assert_eq!(shadow.layers[0].namespace, "pmmac-popup");
        assert_eq!(shadow.layers[0].radius, 28);
        assert_eq!(shadow.layers[0].spec.offset_y, 10);
        assert_eq!(shadow.layers[0].spec.softness, 40);
    }

    #[test]
    fn workspace_max_defaults_and_reads() {
        assert_eq!(load_str("").workspace.max, 9);
        // A plain field set on the *existing* `spitfire.workspace` table —
        // not `spitfire.workspace = { max = n }`, which would replace the
        // whole table and lose `.focus`/`.move_window`/`.next`/`.prev`.
        let config = load_str("spitfire.workspace.max = 4");
        assert_eq!(config.workspace.max, 4);
    }

    #[test]
    fn workspace_functions_still_work_after_setting_max() {
        // Guards against exactly the footgun `workspace_max_defaults_and_reads`
        // calls out: setting `.max` on the table must not disturb the
        // functions already living on it.
        let config = load_str(
            r#"
            spitfire.workspace.max = 4
            spitfire.bind("Mod4", "n", function() spitfire.workspace.next() end)
            "#,
        );
        let mods = Modifiers {
            logo: true,
            ..Default::default()
        };
        let keysym = xkbcommon::xkb::keysym_from_name("n", xkbcommon::xkb::KEYSYM_NO_FLAGS);
        let idx = config.find_bind(mods, keysym).expect("bind not found");
        assert_eq!(
            config.invoke_bind(idx).unwrap(),
            vec![Command::WorkspaceCycle(1)]
        );
    }

    #[test]
    fn negative_blur_radius_is_rejected_not_zeroed() {
        let config = load_str(r#"spitfire.blur = { radius = -5 }"#);
        assert_eq!(config.blur.radius, 20);
    }

    #[test]
    fn bar_is_disabled_by_default() {
        let config = load_str("");
        assert!(!config.bar.enabled);
    }

    #[test]
    fn reads_bar_table() {
        let config = load_str(
            r##"
            spitfire.bar = { enable = true, height = 30, bg = "#000000", fg = "#ffffff", fg_active = "#ff00ff" }
            "##,
        );
        assert!(config.bar.enabled);
        assert_eq!(config.bar.height, 30);
        assert_eq!(config.bar.bg, 0x000000);
        assert_eq!(config.bar.fg, 0xffffff);
        assert_eq!(config.bar.fg_active, 0xff00ff);
    }

    #[test]
    fn output_scale_defaults_to_one() {
        let config = load_str("");
        assert_eq!(config.output.scale, 1.0);
    }

    #[test]
    fn reads_output_scale() {
        let config = load_str(r#"spitfire.output = { scale = 1.25 }"#);
        assert_eq!(config.output.scale, 1.25);
    }

    #[test]
    fn rejects_sub_one_output_scale() {
        let config = load_str(r#"spitfire.output = { scale = 0.5 }"#);
        assert_eq!(config.output.scale, 1.0);
    }

    #[test]
    fn keyboard_repeat_defaults_are_not_too_tight() {
        let config = load_str("");
        assert_eq!(config.keyboard.repeat_delay, 600);
        assert_eq!(config.keyboard.repeat_rate, 25);
    }

    #[test]
    fn reads_keyboard_repeat_settings() {
        let config = load_str(r#"spitfire.keyboard = { repeat_delay = 450, repeat_rate = 30 }"#);
        assert_eq!(config.keyboard.repeat_delay, 450);
        assert_eq!(config.keyboard.repeat_rate, 30);
    }

    #[test]
    fn rejects_non_positive_keyboard_repeat_settings() {
        let config = load_str(r#"spitfire.keyboard = { repeat_delay = 0, repeat_rate = -1 }"#);
        assert_eq!(config.keyboard.repeat_delay, 600);
        assert_eq!(config.keyboard.repeat_rate, 25);
    }

    #[test]
    fn collects_autostart_commands() {
        let config = load_str(r#"spitfire.autostart({ "foo", "bar" })"#);
        assert_eq!(config.autostart, vec!["foo".to_string(), "bar".to_string()]);
    }

    #[test]
    fn collects_rules() {
        let config = load_str(r#"spitfire.rule({ app_id = "pavucontrol", floating = true })"#);
        let rules = config.rules();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].app_id.as_deref(), Some("pavucontrol"));
        assert!(rules[0].floating);
        assert!(!rules[0].centered);
    }

    #[test]
    fn collects_centered_rule() {
        let config = load_str(
            r#"spitfire.rule({ app_id = "pavucontrol", floating = true, centered = true })"#,
        );
        let rules = config.rules();
        assert_eq!(rules.len(), 1);
        assert!(rules[0].floating);
        assert!(rules[0].centered);
    }

    #[test]
    fn collects_hide_from_capture_rule() {
        let config = load_str(r#"spitfire.rule({ app_id = "signal", hide_from_capture = true })"#);
        let rules = config.rules();
        assert_eq!(rules.len(), 1);
        assert!(rules[0].hide_from_capture);
        // Defaults to false when unset, same as `floating`/`centered`.
        assert!(!rules[0].floating);
    }

    #[test]
    fn collects_workspace_rule() {
        let config = load_str(r#"spitfire.rule({ app_id = "discord", workspace = 3 })"#);
        let rules = config.rules();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].workspace, Some(3));
    }

    #[test]
    fn workspace_rule_zero_is_rejected_not_registered() {
        // 1-based, same convention as spitfire.workspace.move_window(n) —
        // 0 is invalid and gets dropped rather than stored as a bogus index.
        let config = load_str(r#"spitfire.rule({ app_id = "discord", workspace = 0 })"#);
        let rules = config.rules();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].workspace, None);
    }

    #[test]
    fn collects_blur_rule() {
        let config = load_str(r#"spitfire.rule({ app_id = "alacritty", blur = true })"#);
        let rules = config.rules();
        assert_eq!(rules.len(), 1);
        assert!(rules[0].blur);
        // Defaults to false when unset, same as `floating`/`hide_from_capture`.
        let config = load_str(r#"spitfire.rule({ app_id = "alacritty" })"#);
        assert!(!config.rules()[0].blur);
    }

    #[test]
    fn bind_fires_and_produces_commands() {
        let config = load_str(
            r#"
            spitfire.bind("Mod4", "t", function()
                spitfire.layout.set("tile")
                spitfire.spawn("echo hi")
            end)
            "#,
        );
        let mods = Modifiers {
            logo: true,
            ..Default::default()
        };
        let keysym = xkbcommon::xkb::keysym_from_name("t", xkbcommon::xkb::KEYSYM_NO_FLAGS);
        let idx = config.find_bind(mods, keysym).expect("bind not found");
        let commands = config.invoke_bind(idx).unwrap();
        assert_eq!(
            commands,
            vec![
                Command::LayoutSet(spitfire_layout::LayoutMode::Tile),
                Command::Spawn("echo hi".to_string()),
            ]
        );
    }

    #[test]
    fn workspace_next_and_prev_produce_cycle_commands() {
        let config = load_str(
            r#"
            spitfire.bind("Mod4", "n", function() spitfire.workspace.next() end)
            spitfire.bind("Mod4", "p", function() spitfire.workspace.prev() end)
            "#,
        );
        let mods = Modifiers {
            logo: true,
            ..Default::default()
        };
        let next_keysym = xkbcommon::xkb::keysym_from_name("n", xkbcommon::xkb::KEYSYM_NO_FLAGS);
        let next_idx = config
            .find_bind(mods, next_keysym)
            .expect("next bind not found");
        assert_eq!(
            config.invoke_bind(next_idx).unwrap(),
            vec![Command::WorkspaceCycle(1)]
        );

        let prev_keysym = xkbcommon::xkb::keysym_from_name("p", xkbcommon::xkb::KEYSYM_NO_FLAGS);
        let prev_idx = config
            .find_bind(mods, prev_keysym)
            .expect("prev bind not found");
        assert_eq!(
            config.invoke_bind(prev_idx).unwrap(),
            vec![Command::WorkspaceCycle(-1)]
        );
    }

    #[test]
    fn gesture_fires_and_produces_commands() {
        let config = load_str(
            r#"
            spitfire.gesture(3, "left", function()
                spitfire.workspace.focus(2)
            end)
            "#,
        );
        assert!(config.has_gesture_for_fingers(3));
        // "any fingers" (0) is a separate concept from a specific count —
        // an entry registered for exactly 3 fingers shouldn't answer yes
        // for 4.
        assert!(!config.has_gesture_for_fingers(4));
        let idx = config
            .find_gesture(3, GestureDirection::Left)
            .expect("gesture not found");
        let commands = config.invoke_gesture(idx).unwrap();
        assert_eq!(commands, vec![Command::WorkspaceFocus(2)]);
    }

    #[test]
    fn gesture_does_not_match_wrong_direction() {
        let config = load_str(r#"spitfire.gesture(3, "left", function() end)"#);
        assert!(config.find_gesture(3, GestureDirection::Right).is_none());
    }

    #[test]
    fn gesture_zero_fingers_matches_any_finger_count() {
        let config = load_str(r#"spitfire.gesture(0, "up", function() end)"#);
        assert!(config.has_gesture_for_fingers(2));
        assert!(config.has_gesture_for_fingers(3));
        assert!(config.has_gesture_for_fingers(4));
        assert!(config.find_gesture(3, GestureDirection::Up).is_some());
    }

    #[test]
    fn snap_defaults_to_32_and_reads_the_global() {
        assert_eq!(load_str("").snap, 32);
        assert_eq!(load_str("spitfire.snap = 0").snap, 0);
        assert_eq!(load_str("spitfire.snap = 16").snap, 16);
        // Negative is rejected, keeping the default.
        assert_eq!(load_str("spitfire.snap = -5").snap, 32);
    }

    #[test]
    fn wheel_fires_and_produces_commands() {
        let config = load_str(
            r#"
            spitfire.wheel("Mod4", "down", function()
                spitfire.workspace.next()
            end)
            "#,
        );
        let mod4 = Modifiers::parse("Mod4");
        let idx = config
            .find_wheel(mod4, WheelDirection::Down)
            .expect("wheel bind not found");
        let commands = config.invoke_wheel(idx).unwrap();
        assert_eq!(commands, vec![Command::WorkspaceCycle(1)]);
        // Exact modifiers and direction, same as `bind`.
        assert!(config.find_wheel(mod4, WheelDirection::Up).is_none());
        assert!(config
            .find_wheel(Modifiers::default(), WheelDirection::Down)
            .is_none());
    }

    #[test]
    fn wheel_unknown_direction_is_never_registered() {
        let config = load_str(r#"spitfire.wheel("Mod4", "sideways", function() end)"#);
        for direction in [
            WheelDirection::Up,
            WheelDirection::Down,
            WheelDirection::Left,
            WheelDirection::Right,
        ] {
            assert!(config
                .find_wheel(Modifiers::parse("Mod4"), direction)
                .is_none());
        }
    }

    #[test]
    fn gesture_unknown_direction_is_never_registered() {
        let config = load_str(r#"spitfire.gesture(3, "sideways", function() end)"#);
        assert!(!config.has_gesture_for_fingers(3));
    }

    #[test]
    fn bind_does_not_match_with_extra_modifiers_held() {
        let config = load_str(r#"spitfire.bind("Mod4", "t", function() end)"#);
        let mods = Modifiers {
            logo: true,
            shift: true,
            ..Default::default()
        };
        let keysym = xkbcommon::xkb::keysym_from_name("t", xkbcommon::xkb::KEYSYM_NO_FLAGS);
        assert!(config.find_bind(mods, keysym).is_none());
    }

    #[test]
    fn bind_with_shift_matches_the_shifted_uppercase_keysym() {
        // Real key events report the *shifted* keysym while Shift is held
        // (uppercase R, not lowercase r) — every config spells keys
        // lowercase, so this has to match anyway. Regression test for a
        // real-hardware bug: Mod4+Shift+r (spitfire.reload()) silently
        // never fired, only the nested --winit path had happened to be
        // tested before.
        let config =
            load_str(r#"spitfire.bind("Mod4+Shift", "r", function() spitfire.reload() end)"#);
        let mods = Modifiers {
            logo: true,
            shift: true,
            ..Default::default()
        };
        let shifted_keysym = xkbcommon::xkb::keysym_from_name("R", xkbcommon::xkb::KEYSYM_NO_FLAGS);
        let idx = config
            .find_bind(mods, shifted_keysym)
            .expect("bind not found");
        assert_eq!(
            config.invoke_bind(idx).unwrap(),
            vec![Command::ReloadConfig]
        );
    }

    #[test]
    fn top_level_calls_outside_any_bind_are_queued_too() {
        let config = load_str(r#"spitfire.spawn("qs -p frontend/utumno")"#);
        assert_eq!(
            config.drain_commands(),
            vec![Command::Spawn("qs -p frontend/utumno".to_string())]
        );
    }

    fn keysym(name: &str) -> xkbcommon::xkb::Keysym {
        xkbcommon::xkb::keysym_from_name(name, xkbcommon::xkb::KEYSYM_NO_FLAGS)
    }

    #[test]
    fn unbind_removes_the_binding() {
        let config = load_str(
            r#"
            spitfire.bind("Mod4", "t", function() spitfire.layout.set("tile") end)
            spitfire.bind("Mod4", "m", function() spitfire.layout.set("monocle") end)
            assert(spitfire.unbind("Mod4", "t") == 1)
            "#,
        );
        let logo = Modifiers::parse("Mod4");
        assert!(config.find_bind(logo, keysym("t")).is_none());
        assert!(config.find_bind(logo, keysym("m")).is_some());
    }

    #[test]
    fn unbind_then_bind_replaces_the_action() {
        let config = load_str(
            r#"
            spitfire.bind("Mod4", "Return", function() spitfire.spawn("foot") end)
            spitfire.unbind("Mod4", "Return")
            spitfire.bind("Mod4", "Return", function() spitfire.spawn("alacritty") end)
            "#,
        );
        let idx = config
            .find_bind(Modifiers::parse("Mod4"), keysym("Return"))
            .expect("bind not found");
        assert_eq!(
            config.invoke_bind(idx).unwrap(),
            vec![Command::Spawn("alacritty".to_string())]
        );
    }

    #[test]
    fn unbind_needs_the_exact_modifiers_and_ignores_letter_case() {
        let config = load_str(
            r#"
            spitfire.bind("Mod4", "q", function() end)
            spitfire.bind("Mod4+Shift", "q", function() end)
            spitfire.bind("Mod4", "q", function() end)
            assert(spitfire.unbind("Mod4", "Q") == 2)
            assert(spitfire.unbind("Mod4", "x") == 0)
            "#,
        );
        assert!(config
            .find_bind(Modifiers::parse("Mod4"), keysym("q"))
            .is_none());
        assert!(config
            .find_bind(Modifiers::parse("Mod4+Shift"), keysym("Q"))
            .is_some());
    }

    #[test]
    fn unbind_only_affects_binds_made_before_it() {
        let config = load_str(
            r#"
            spitfire.unbind("Mod4", "t")
            spitfire.bind("Mod4", "t", function() end)
            "#,
        );
        assert!(config
            .find_bind(Modifiers::parse("Mod4"), keysym("t"))
            .is_some());
    }
}
