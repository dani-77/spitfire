//! Registers the global `spitfire` table in the Lua interpreter: every
//! function (`bind`, `spawn`, `layout.set`, ...) only pushes data into
//! shared cells (`Rc<RefCell<Vec<_>>>>`) — none of them has access to
//! compositor state. Whoever loads the config (`Config::load`) and whoever
//! uses it afterward (the `spitfire` crate) is the one that reads those
//! cells and applies the effects.

use std::{cell::RefCell, rc::Rc};

use mlua::{Lua, Table};
use tracing::warn;
use xkbcommon::xkb;

use crate::{
    bind::{Bind, Modifiers},
    command::Command,
    gesture::{Gesture, GestureDirection},
    rule::WindowRule,
    wheel::{WheelBind, WheelDirection},
    AnimConfig, BarConfig, BlurConfig, BorderConfig, KeyboardConfig, LayerShadow, ModeSpec,
    OutputConfig, OutputSpec, OutputTransform, ScrollerConfig, ShadowConfig, ShadowSpec,
    WorkspaceConfig,
};

pub(crate) fn install(
    lua: &Lua,
    commands: Rc<RefCell<Vec<Command>>>,
    binds: Rc<RefCell<Vec<Bind>>>,
    autostart: Rc<RefCell<Vec<String>>>,
    rules: Rc<RefCell<Vec<WindowRule>>>,
    gestures: Rc<RefCell<Vec<Gesture>>>,
    wheel_binds: Rc<RefCell<Vec<WheelBind>>>,
) -> mlua::Result<()> {
    let spitfire = lua.create_table()?;

    // spitfire.bind(mods, key, function, title?) — `title` lists the
    // binding in the hotkey overlay (spitfire.hotkeys()).
    {
        let binds = binds.clone();
        let bind_fn = lua.create_function(
            move |lua,
                  (mods, key, callback, title): (
                String,
                String,
                mlua::Function,
                Option<String>,
            )| {
                let mods = Modifiers::parse(&mods);
                let keysym = parse_keysym(&key);
                let callback = lua.create_registry_value(callback)?;
                binds.borrow_mut().push(Bind {
                    mods,
                    keysym,
                    callback,
                    title: title.filter(|t| !t.is_empty()),
                });
                Ok(())
            },
        )?;
        spitfire.set("bind", bind_fn)?;
    }

    // spitfire.hotkeys() — shows (or hides) the hotkey overlay.
    {
        let commands = commands.clone();
        let hotkeys_fn = lua.create_function(move |_, ()| {
            commands.borrow_mut().push(Command::ToggleHotkeys);
            Ok(())
        })?;
        spitfire.set("hotkeys", hotkeys_fn)?;
    }

    // spitfire.unbind(mods, key) — drops every bind registered so far for
    // exactly these modifiers and key, and returns how many it dropped.
    // Binds are looked up first-match-wins, so this is how a file loaded
    // at the end of config.lua (Kantele's settings, say) replaces or
    // switches off a binding instead of being shadowed by it.
    {
        let binds = binds.clone();
        let unbind_fn = lua.create_function(move |_, (mods, key): (String, String)| {
            let mods = Modifiers::parse(&mods);
            let keysym = parse_keysym(&key);
            let mut binds = binds.borrow_mut();
            let before = binds.len();
            binds.retain(|b| !b.matches(mods, keysym));
            Ok(before - binds.len())
        })?;
        spitfire.set("unbind", unbind_fn)?;
    }

    // spitfire.gesture(fingers, direction, function) — fingers = 0 matches
    // any finger count. An unknown `direction` string is dropped with a
    // warning (see `GestureDirection::parse`), same "harmless, never fires"
    // treatment `bind`'s own unknown-modifier case gets.
    {
        let gestures = gestures.clone();
        let gesture_fn = lua.create_function(
            move |lua, (fingers, direction, callback): (u32, String, mlua::Function)| {
                let Some(direction) = GestureDirection::parse(&direction) else {
                    return Ok(());
                };
                let callback = lua.create_registry_value(callback)?;
                gestures.borrow_mut().push(Gesture {
                    fingers,
                    direction,
                    callback,
                });
                Ok(())
            },
        )?;
        spitfire.set("gesture", gesture_fn)?;
    }

    // spitfire.wheel(mods, direction, function) — mouse wheel binds, one
    // call per notch. Same mods syntax as `bind`, same unknown-direction
    // handling as `gesture`.
    {
        let wheel_binds = wheel_binds.clone();
        let wheel_fn = lua.create_function(
            move |lua, (mods, direction, callback): (String, String, mlua::Function)| {
                let Some(direction) = WheelDirection::parse(&direction) else {
                    return Ok(());
                };
                let mods = Modifiers::parse(&mods);
                let callback = lua.create_registry_value(callback)?;
                wheel_binds.borrow_mut().push(WheelBind {
                    mods,
                    direction,
                    callback,
                });
                Ok(())
            },
        )?;
        spitfire.set("wheel", wheel_fn)?;
    }

    // spitfire.spawn(cmd)
    {
        let commands = commands.clone();
        let spawn_fn = lua.create_function(move |_, cmd: String| {
            commands.borrow_mut().push(Command::Spawn(cmd));
            Ok(())
        })?;
        spitfire.set("spawn", spawn_fn)?;
    }

    // spitfire.autostart({ "cmd1", "cmd2" })
    {
        let autostart = autostart.clone();
        let autostart_fn = lua.create_function(move |_, cmds: Vec<String>| {
            autostart.borrow_mut().extend(cmds);
            Ok(())
        })?;
        spitfire.set("autostart", autostart_fn)?;
    }

    // spitfire.quit()
    {
        let commands = commands.clone();
        let quit_fn = lua.create_function(move |_, options: Option<Table>| {
            let skip_confirmation = options
                .and_then(|t| t.get::<Option<bool>>("skip_confirmation").ok().flatten())
                .unwrap_or(false);
            commands
                .borrow_mut()
                .push(Command::Quit { skip_confirmation });
            Ok(())
        })?;
        spitfire.set("quit", quit_fn)?;
    }

    // spitfire.reload()
    {
        let commands = commands.clone();
        let reload_fn = lua.create_function(move |_, ()| {
            commands.borrow_mut().push(Command::ReloadConfig);
            Ok(())
        })?;
        spitfire.set("reload", reload_fn)?;
    }

    // spitfire.layout.set(mode) / spitfire.layout.cycle()
    {
        let layout_table = lua.create_table()?;
        {
            let commands = commands.clone();
            let set_fn = lua.create_function(move |_, mode: String| {
                match parse_layout_mode(&mode) {
                    Some(mode) => commands.borrow_mut().push(Command::LayoutSet(mode)),
                    None => warn!(mode, "spitfire.layout.set: unknown layout mode"),
                }
                Ok(())
            })?;
            layout_table.set("set", set_fn)?;
        }
        {
            let commands = commands.clone();
            let cycle_fn = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::LayoutCycle);
                Ok(())
            })?;
            layout_table.set("cycle", cycle_fn)?;
        }
        spitfire.set("layout", layout_table)?;
    }

    // spitfire.mfact.inc(delta) — dwm: MODKEY+h/l
    {
        let mfact_table = lua.create_table()?;
        let commands = commands.clone();
        let inc_fn = lua.create_function(move |_, delta: f64| {
            commands.borrow_mut().push(Command::MfactInc(delta));
            Ok(())
        })?;
        mfact_table.set("inc", inc_fn)?;
        spitfire.set("mfact", mfact_table)?;
    }

    // spitfire.nmaster.inc(delta) — dwm: MODKEY+i/d
    {
        let nmaster_table = lua.create_table()?;
        let commands = commands.clone();
        let inc_fn = lua.create_function(move |_, delta: i32| {
            commands.borrow_mut().push(Command::NmasterInc(delta));
            Ok(())
        })?;
        nmaster_table.set("inc", inc_fn)?;
        spitfire.set("nmaster", nmaster_table)?;
    }

    // spitfire.workspace.focus(n) / spitfire.workspace.move_window(n) — 1-based
    {
        let workspace_table = lua.create_table()?;
        {
            let commands = commands.clone();
            let focus_fn = lua.create_function(move |_, n: usize| {
                if n == 0 {
                    warn!("spitfire.workspace.focus: workspaces are 1-based, 0 is not valid");
                } else {
                    commands.borrow_mut().push(Command::WorkspaceFocus(n));
                }
                Ok(())
            })?;
            workspace_table.set("focus", focus_fn)?;
        }
        {
            let commands = commands.clone();
            let move_window_fn = lua.create_function(move |_, n: usize| {
                if n == 0 {
                    warn!("spitfire.workspace.move_window: workspaces are 1-based, 0 is not valid");
                } else {
                    commands.borrow_mut().push(Command::WorkspaceMoveWindow(n));
                }
                Ok(())
            })?;
            workspace_table.set("move_window", move_window_fn)?;
        }
        // spitfire.workspace.next() / .prev() — relative to whichever
        // workspace is currently active, unlike .focus(n) above (a fixed
        // target). See Command::WorkspaceCycle's own doc comment for why
        // this needs a dedicated Command rather than being computable in
        // Lua.
        {
            let commands = commands.clone();
            let next_fn = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::WorkspaceCycle(1));
                Ok(())
            })?;
            workspace_table.set("next", next_fn)?;
        }
        {
            let commands = commands.clone();
            let prev_fn = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::WorkspaceCycle(-1));
                Ok(())
            })?;
            workspace_table.set("prev", prev_fn)?;
        }
        {
            let commands = Rc::clone(&commands);
            let toggle_overview = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::WorkspaceToggleOverview);
                Ok(())
            })?;
            workspace_table.set("toggle_overview", toggle_overview)?;
        }
        spitfire.set("workspace", workspace_table)?;
    }

    // spitfire.window.close() / .focus_next() / .focus_prev() /
    // .toggle_scratchpad()
    {
        let window_table = lua.create_table()?;
        {
            let commands = commands.clone();
            let close_fn = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::WindowClose);
                Ok(())
            })?;
            window_table.set("close", close_fn)?;
        }
        {
            let commands = commands.clone();
            let fullscreen_fn = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::WindowToggleFullscreen);
                Ok(())
            })?;
            window_table.set("toggle_fullscreen", fullscreen_fn)?;
        }
        {
            let commands = commands.clone();
            let cycle_width_fn = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::WindowCycleWidth);
                Ok(())
            })?;
            window_table.set("cycle_width", cycle_width_fn)?;
        }
        {
            let commands = commands.clone();
            let set_width_fn = lua.create_function(move |_, width: f64| {
                commands.borrow_mut().push(Command::WindowSetWidth(width));
                Ok(())
            })?;
            window_table.set("set_width", set_width_fn)?;
        }
        {
            let commands = commands.clone();
            let maximize_column_fn = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::WindowMaximizeColumn);
                Ok(())
            })?;
            window_table.set("maximize_column", maximize_column_fn)?;
        }
        {
            let commands = commands.clone();
            let focus_next_fn = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::WindowFocusNext);
                Ok(())
            })?;
            window_table.set("focus_next", focus_next_fn)?;
        }
        {
            let commands = commands.clone();
            let focus_prev_fn = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::WindowFocusPrev);
                Ok(())
            })?;
            window_table.set("focus_prev", focus_prev_fn)?;
        }
        {
            let commands = commands.clone();
            let swap_next_fn = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::WindowSwapNext);
                Ok(())
            })?;
            window_table.set("swap_next", swap_next_fn)?;
        }
        {
            let commands = commands.clone();
            let swap_prev_fn = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::WindowSwapPrev);
                Ok(())
            })?;
            window_table.set("swap_prev", swap_prev_fn)?;
        }
        {
            let commands = commands.clone();
            let toggle_scratchpad_fn = lua.create_function(move |_, ()| {
                commands.borrow_mut().push(Command::WindowToggleScratchpad);
                Ok(())
            })?;
            window_table.set("toggle_scratchpad", toggle_scratchpad_fn)?;
        }
        spitfire.set("window", window_table)?;
    }

    // spitfire.scratchpad.toggle(name, spawn_cmd, app_id, width_frac?,
    // height_frac?) — named, app-specific scratchpad (see
    // spitfire.window.toggle_scratchpad() right above for the simpler,
    // unnamed single-slot version). width_frac/height_frac are each
    // optional (0.0..=1.0, fraction of the output's usable area) —
    // omitted, the window just keeps whatever size it opened itself at.
    {
        let scratchpad_table = lua.create_table()?;
        let commands = commands.clone();
        let toggle_fn = lua.create_function(
            move |_,
                  (name, spawn_cmd, app_id, width_frac, height_frac): (
                String,
                String,
                String,
                Option<f64>,
                Option<f64>,
            )| {
                commands.borrow_mut().push(Command::ScratchpadToggle {
                    name,
                    spawn_cmd,
                    app_id,
                    width_frac,
                    height_frac,
                });
                Ok(())
            },
        )?;
        scratchpad_table.set("toggle", toggle_fn)?;
        spitfire.set("scratchpad", scratchpad_table)?;
    }

    // spitfire.rule({ app_id = "...", floating = true, centered = true,
    // hide_from_capture = true, workspace = n, blur = true, backdrop = false })
    {
        let rules = rules.clone();
        let rule_fn = lua.create_function(move |_, tbl: Table| {
            let app_id: Option<String> = tbl.get("app_id").unwrap_or(None);
            let floating: bool = tbl.get("floating").unwrap_or(false);
            let centered: bool = tbl.get("centered").unwrap_or(false);
            let hide_from_capture: bool = tbl.get("hide_from_capture").unwrap_or(false);
            let workspace: Option<usize> = tbl.get("workspace").unwrap_or(None);
            if workspace == Some(0) {
                warn!("spitfire.rule: workspace is 1-based, 0 is not valid — ignoring");
            }
            let workspace = workspace.filter(|&n| n != 0);
            let blur: bool = tbl.get("blur").unwrap_or(false);
            let no_backdrop = tbl.get::<Option<bool>>("backdrop").ok().flatten() == Some(false);
            rules.borrow_mut().push(WindowRule {
                app_id,
                floating,
                centered,
                hide_from_capture,
                workspace,
                blur,
                no_backdrop,
            });
            Ok(())
        })?;
        spitfire.set("rule", rule_fn)?;
    }

    // spitfire.gaps/border/bar/keyboard = {...} are plain Lua table
    // assignments — they don't need any function here, they're read back
    // in `read_globals` after the script runs.

    lua.globals().set("spitfire", spitfire)?;
    Ok(())
}

fn parse_keysym(name: &str) -> xkb::Keysym {
    let sym = xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS);
    if sym.raw() != 0 {
        return sym;
    }
    // Fallback: accepts "Return"/"return", "Space"/"space", etc.
    let sym = xkb::keysym_from_name(name, xkb::KEYSYM_CASE_INSENSITIVE);
    if sym.raw() == 0 {
        warn!(
            key = name,
            "spitfire.bind: unknown key, this bind will never fire"
        );
    }
    sym
}

fn parse_layout_mode(name: &str) -> Option<spitfire_layout::LayoutMode> {
    use spitfire_layout::LayoutMode;
    match name.to_ascii_lowercase().as_str() {
        "tile" => Some(LayoutMode::Tile),
        "floating" => Some(LayoutMode::Floating),
        "fibonacci" | "spiral" => Some(LayoutMode::Fibonacci),
        "monocle" => Some(LayoutMode::Monocle),
        "scroller" | "scrolling" | "paper" => Some(LayoutMode::Scroller),
        _ => None,
    }
}

/// Reads `spitfire.gaps`/`spitfire.border`/`spitfire.bar`/`spitfire.keyboard`
/// from the globals after the Lua script runs — they're plain table
/// assignments, not function calls, so they never go through the `Command`
/// queue.
#[allow(clippy::type_complexity)]
pub(crate) fn read_globals(
    lua: &Lua,
) -> mlua::Result<(
    spitfire_layout::Gaps,
    BorderConfig,
    BarConfig,
    KeyboardConfig,
    OutputConfig,
    AnimConfig,
    BlurConfig,
    WorkspaceConfig,
    bool,
    u32,
)> {
    let mut gaps = spitfire_layout::Gaps::default();
    let mut border = BorderConfig::default();
    let mut bar = BarConfig::default();
    let mut keyboard = KeyboardConfig::default();
    let mut output = OutputConfig::default();
    let mut anim = AnimConfig::default();
    let mut blur = BlurConfig::default();
    let mut workspace = WorkspaceConfig::default();
    let mut focus_follows_mouse = false;
    let mut snap = 32;

    let spitfire: Table = lua.globals().get("spitfire")?;

    if let Ok(g) = spitfire.get::<Table>("gaps") {
        if let Ok(v) = g.get::<i32>("inner") {
            gaps.inner = v;
        }
        if let Ok(v) = g.get::<i32>("outer") {
            gaps.outer = v;
        }
    }

    if let Ok(b) = spitfire.get::<Table>("border") {
        if let Ok(v) = b.get::<i32>("width") {
            border.width = v;
        }
        if let Ok(v) = b.get::<String>("active") {
            if let Some(c) = parse_hex_color(&v) {
                border.active = c;
            } else {
                warn!(
                    value = v,
                    "spitfire.border.active: invalid color, keeping the default"
                );
            }
        }
        if let Ok(v) = b.get::<String>("inactive") {
            if let Some(c) = parse_hex_color(&v) {
                border.inactive = c;
            } else {
                warn!(
                    value = v,
                    "spitfire.border.inactive: invalid color, keeping the default"
                );
            }
        }
        if let Ok(v) = b.get::<i32>("radius") {
            border.radius = v;
        }
    }

    if let Ok(t) = spitfire.get::<Table>("bar") {
        if let Ok(v) = t.get::<bool>("enable") {
            bar.enabled = v;
        }
        if let Ok(v) = t.get::<i32>("height") {
            bar.height = v;
        }
        if let Ok(v) = t.get::<String>("bg") {
            match parse_hex_color(&v) {
                Some(c) => bar.bg = c,
                None => warn!(
                    value = v,
                    "spitfire.bar.bg: invalid color, keeping the default"
                ),
            }
        }
        if let Ok(v) = t.get::<String>("fg") {
            match parse_hex_color(&v) {
                Some(c) => bar.fg = c,
                None => warn!(
                    value = v,
                    "spitfire.bar.fg: invalid color, keeping the default"
                ),
            }
        }
        if let Ok(v) = t.get::<String>("fg_active") {
            match parse_hex_color(&v) {
                Some(c) => bar.fg_active = c,
                None => warn!(
                    value = v,
                    "spitfire.bar.fg_active: invalid color, keeping the default"
                ),
            }
        }
    }

    if let Ok(k) = spitfire.get::<Table>("keyboard") {
        if let Ok(v) = k.get::<String>("layout") {
            keyboard.layout = v;
        }
        if let Ok(v) = k.get::<String>("variant") {
            keyboard.variant = v;
        }
        if let Ok(v) = k.get::<String>("model") {
            keyboard.model = v;
        }
        if let Ok(v) = k.get::<String>("options") {
            keyboard.options = Some(v);
        }
        if let Ok(v) = k.get::<String>("rules") {
            keyboard.rules = v;
        }
        if let Ok(v) = k.get::<i32>("repeat_delay") {
            if v > 0 {
                keyboard.repeat_delay = v;
            } else {
                warn!(
                    value = v,
                    "spitfire.keyboard.repeat_delay: must be > 0, keeping the default"
                );
            }
        }
        if let Ok(v) = k.get::<i32>("repeat_rate") {
            if v > 0 {
                keyboard.repeat_rate = v;
            } else {
                warn!(
                    value = v,
                    "spitfire.keyboard.repeat_rate: must be > 0, keeping the default"
                );
            }
        }
    }

    if let Ok(t) = spitfire.get::<Table>("output") {
        if let Ok(v) = t.get::<f64>("scale") {
            if v >= 1.0 && v.is_finite() {
                output.scale = v;
            } else {
                warn!(
                    value = v,
                    "spitfire.output.scale: must be >= 1.0, keeping the default"
                );
            }
        }
    }

    if let Ok(t) = spitfire.get::<Table>("anim") {
        if let Ok(v) = t.get::<bool>("enabled") {
            anim.enabled = v;
        }
        if let Ok(v) = t.get::<i32>("duration") {
            anim.duration_ms = v;
        }
    }

    if let Ok(t) = spitfire.get::<Table>("blur") {
        if let Ok(v) = t.get::<i32>("radius") {
            if v >= 0 {
                blur.radius = v;
            } else {
                warn!(
                    value = v,
                    "spitfire.blur.radius: must be >= 0, keeping the default"
                );
            }
        }
    }

    // `spitfire.workspace.max` — a plain field set directly on the same
    // table `spitfire.workspace.focus`/`.next`/etc already live on (see
    // `install`'s own `workspace_table`); mlua tables happily mix
    // function and data fields, same as every other `spitfire.*`
    // namespace in this file already does implicitly.
    if let Ok(t) = spitfire.get::<Table>("workspace") {
        if let Ok(v) = t.get::<i32>("max") {
            if v >= 0 {
                workspace.max = v as usize;
            } else {
                warn!(
                    value = v,
                    "spitfire.workspace.max: must be >= 0, keeping the default"
                );
            }
        }
    }

    // A bare boolean global, not a sub-table like the ones above — no
    // nested `spitfire.focus_follows_mouse.something` to speak of.
    if let Ok(v) = spitfire.get::<bool>("focus_follows_mouse") {
        focus_follows_mouse = v;
    }

    // Another bare global: pixels, 0 turns snapping off.
    if let Ok(v) = spitfire.get::<i64>("snap") {
        if v >= 0 {
            snap = v.min(u32::MAX as i64) as u32;
        } else {
            warn!(
                value = v,
                "spitfire.snap: must be >= 0, keeping the default"
            );
        }
    }

    Ok((
        gaps,
        border,
        bar,
        keyboard,
        output,
        anim,
        blur,
        workspace,
        focus_follows_mouse,
        snap,
    ))
}

/// `#RRGGBB` → `0x00RRGGBB`, and `#RRGGBBAA` → `0xTTRRGGBB` with
/// `TT = 255 - AA`: the high byte holds *transparency*, so every plain
/// `0xRRGGBB` color (and every existing default) stays fully opaque.
/// `spitfire.scroller` — see `ScrollerConfig`. Widths outside 0.05..=1
/// are dropped.
/// `spitfire.layout.default = "paper"`: a data field on the `layout`
/// namespace, next to its `set`/`cycle` functions. Tile when unset; an
/// unknown name is logged and ignored, as `layout.set` does.
pub(crate) fn read_default_layout(lua: &Lua) -> spitfire_layout::LayoutMode {
    let name = lua
        .globals()
        .get::<Table>("spitfire")
        .ok()
        .and_then(|s| s.get::<Table>("layout").ok())
        .and_then(|l| l.get::<Option<String>>("default").ok().flatten());
    match name {
        None => spitfire_layout::LayoutMode::Tile,
        Some(name) => parse_layout_mode(&name).unwrap_or_else(|| {
            warn!(name, "spitfire.layout.default: unknown layout mode");
            spitfire_layout::LayoutMode::Tile
        }),
    }
}

pub(crate) fn read_scroller(lua: &Lua) -> ScrollerConfig {
    let mut scroller = ScrollerConfig::default();
    let valid = |w: f64| (0.05..=1.0).contains(&w);
    let Some(t) = lua
        .globals()
        .get::<Table>("spitfire")
        .ok()
        .and_then(|s| s.get::<Table>("scroller").ok())
    else {
        return scroller;
    };
    if let Ok(Some(w)) = t.get::<Option<f64>>("default_width") {
        if valid(w) {
            scroller.default_width = w;
        } else {
            warn!(
                value = w,
                "spitfire.scroller.default_width: must be between 0.05 and 1"
            );
        }
    }
    if let Ok(widths) = t.get::<Table>("widths") {
        let list: Vec<f64> = widths
            .sequence_values::<f64>()
            .flatten()
            .filter(|w| valid(*w))
            .collect();
        if !list.is_empty() {
            scroller.widths = list;
        }
    }
    scroller
}

/// `spitfire.outputs` — see `OutputSpec`. Invalid fields are left out,
/// with a warning.
pub(crate) fn read_outputs(lua: &Lua) -> Vec<OutputSpec> {
    let Ok(spitfire) = lua.globals().get::<Table>("spitfire") else {
        return Vec::new();
    };
    let Ok(t) = spitfire.get::<Table>("outputs") else {
        return Vec::new();
    };
    let mut outputs = Vec::new();
    for pair in t.pairs::<String, Table>() {
        let Ok((name, o)) = pair else {
            warn!("spitfire.outputs: entries must be [\"NAME\"] = {{ ... }}, skipping one");
            continue;
        };
        let mode = o
            .get::<Option<String>>("mode")
            .ok()
            .flatten()
            .and_then(|m| {
                let parsed = ModeSpec::parse(&m);
                if parsed.is_none() {
                    warn!(
                        output = name,
                        mode = m,
                        "spitfire.outputs: mode must look like 1920x1080 or 1920x1080@60"
                    );
                }
                parsed
            });
        let scale = o
            .get::<Option<f64>>("scale")
            .ok()
            .flatten()
            .filter(|s| (0.25..=8.0).contains(s));
        let position = o
            .get::<Table>("position")
            .ok()
            .and_then(|p| Some((p.get::<i32>("x").ok()?, p.get::<i32>("y").ok()?)));
        let transform = o
            .get::<Option<String>>("transform")
            .ok()
            .flatten()
            .and_then(|t| {
                let parsed = OutputTransform::parse(&t);
                if parsed.is_none() {
                    warn!(
                        output = name,
                        transform = t,
                        "spitfire.outputs: unknown transform"
                    );
                }
                parsed
            });
        outputs.push(OutputSpec {
            name,
            mode,
            scale,
            position,
            transform,
        });
    }
    outputs.sort_by(|a, b| a.name.cmp(&b.name));
    outputs
}

/// `spitfire.environment` — see `Config::environment`. Entries whose name
/// or value isn't a string are skipped, with a warning, as are names that
/// can't be environment variables (empty, or containing `=` or NUL).
pub(crate) fn read_environment(lua: &Lua) -> Vec<(String, String)> {
    let Ok(spitfire) = lua.globals().get::<Table>("spitfire") else {
        return Vec::new();
    };
    let Ok(t) = spitfire.get::<Table>("environment") else {
        return Vec::new();
    };
    let mut vars = Vec::new();
    for pair in t.pairs::<mlua::Value, mlua::Value>().flatten() {
        match pair {
            (mlua::Value::String(name), mlua::Value::String(value)) => {
                let (Ok(name), Ok(value)) = (name.to_str(), value.to_str()) else {
                    continue;
                };
                let (name, value) = (name.to_string(), value.to_string());
                if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
                    warn!(
                        name,
                        "spitfire.environment: not a valid variable, skipping it"
                    );
                    continue;
                }
                vars.push((name, value));
            }
            _ => warn!("spitfire.environment: names and values must be strings, skipping one"),
        }
    }
    vars.sort();
    vars
}

/// `spitfire.shadow` — see `ShadowConfig`. Invalid fields keep their
/// defaults, with a warning.
pub(crate) fn read_shadow(lua: &Lua) -> ShadowConfig {
    let mut shadow = ShadowConfig::default();
    let Ok(spitfire) = lua.globals().get::<Table>("spitfire") else {
        return shadow;
    };
    let Ok(t) = spitfire.get::<Table>("shadow") else {
        return shadow;
    };
    if let Ok(v) = t.get::<bool>("enable") {
        shadow.enabled = v;
    }
    shadow.tiled = read_shadow_spec(&t, shadow.tiled, "spitfire.shadow");
    if let Ok(v) = t.get::<String>("inactive") {
        match parse_hex_color(&v) {
            Some(c) => shadow.inactive_color = c,
            None => warn!(
                value = v,
                "spitfire.shadow.inactive: invalid color, keeping the default"
            ),
        }
    }
    shadow.floating = match t.get::<Table>("floating") {
        Ok(f) => read_shadow_spec(&f, shadow.tiled, "spitfire.shadow.floating"),
        Err(_) => shadow.tiled,
    };
    if let Ok(layers) = t.get::<Table>("layers") {
        for layer in layers.sequence_values::<Table>().flatten() {
            let Ok(namespace) = layer.get::<String>("namespace") else {
                warn!("spitfire.shadow.layers: an entry has no namespace, ignoring it");
                continue;
            };
            shadow.layers.push(LayerShadow {
                namespace,
                radius: layer.get::<i32>("radius").unwrap_or(0).max(0),
                spec: read_shadow_spec(&layer, shadow.tiled, "spitfire.shadow.layers"),
            });
        }
    }
    shadow
}

fn read_shadow_spec(t: &Table, base: ShadowSpec, name: &str) -> ShadowSpec {
    let mut spec = base;
    if let Ok(v) = t.get::<i32>("softness") {
        spec.softness = v.clamp(0, 200);
    }
    if let Ok(v) = t.get::<i32>("spread") {
        spec.spread = v.clamp(-100, 100);
    }
    if let Ok(offset) = t.get::<Table>("offset") {
        if let Ok(v) = offset.get::<i32>("x") {
            spec.offset_x = v;
        }
        if let Ok(v) = offset.get::<i32>("y") {
            spec.offset_y = v;
        }
    }
    if let Ok(v) = t.get::<String>("color") {
        match parse_hex_color(&v) {
            Some(c) => spec.color = c,
            None => warn!(
                value = v,
                "{name}.color: invalid color, keeping the default"
            ),
        }
    }
    spec
}

fn parse_hex_color(s: &str) -> Option<u32> {
    let hex = s.trim_start_matches('#');
    if hex.len() == 8 {
        let rgba = u32::from_str_radix(hex, 16).ok()?;
        let alpha = rgba & 0xff;
        return Some(((255 - alpha) << 24) | (rgba >> 8));
    }
    u32::from_str_radix(hex, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_color_accepts_with_and_without_hash() {
        assert_eq!(parse_hex_color("#7aa2f7"), Some(0x7aa2f7));
        assert_eq!(parse_hex_color("7aa2f7"), Some(0x7aa2f7));
        assert_eq!(parse_hex_color("not-a-color"), None);
    }

    #[test]
    fn parse_hex_color_keeps_alpha_as_transparency() {
        assert_eq!(parse_hex_color("#ffffffff"), Some(0x00ffffff));
        assert_eq!(parse_hex_color("#ffffff40"), Some(0xbfffffff));
        assert_eq!(parse_hex_color("#12345600"), Some(0xff123456));
    }
}
