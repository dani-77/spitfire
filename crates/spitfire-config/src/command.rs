/// Effects a Lua call (a bind firing, or the script's own top-level body
/// running) can ask the compositor for. The functions exposed in
/// `spitfire.*` don't touch compositor state directly — they don't have
/// access to it — instead they push a `Command`, which whoever loaded the
/// config (the `spitfire` crate) drains and applies to `SpitfireState`
/// after each invocation.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// `spitfire.spawn(cmd)` — runs `cmd` through `sh -c`.
    Spawn(String),
    /// `spitfire.layout.set(mode)`.
    LayoutSet(spitfire_layout::LayoutMode),
    /// `spitfire.layout.cycle()`.
    LayoutCycle,
    /// `spitfire.mfact.inc(delta)` — dwm: MODKEY+h/l.
    MfactInc(f64),
    /// `spitfire.nmaster.inc(delta)` — dwm: MODKEY+i/d.
    NmasterInc(i32),
    /// `spitfire.workspace.focus(n)` — 1-based, switches the view;
    /// creates workspace `n` if it doesn't exist yet.
    WorkspaceFocus(usize),
    /// `spitfire.workspace.toggle_overview()`.
    WorkspaceToggleOverview,
    /// `spitfire.workspace.next()`/`.prev()` — relative to whichever
    /// workspace is *currently* active (`+1`/`-1`), not a fixed target —
    /// what `spitfire.workspace.focus(n)` can't express, since Lua has no
    /// access to compositor state to compute "current + 1" itself (see
    /// this module's own doc comment). Clamps at workspace 1 going
    /// backward; grows the list dynamically going forward, same
    /// niri-style behavior `focus(n)` already has past the end.
    WorkspaceCycle(i32),
    /// `spitfire.workspace.move_window(n)` — 1-based, moves the focused
    /// window to workspace `n` without switching the view there.
    WorkspaceMoveWindow(usize),
    /// `spitfire.window.close()` — closes whichever window has keyboard
    /// focus.
    WindowClose,
    /// `spitfire.window.toggle_fullscreen()` — the focused window in or out
    /// of fullscreen, as Niri's fullscreen-window.
    WindowToggleFullscreen,
    /// `spitfire.window.cycle_width()` — the focused window's column, in
    /// the scrolling layout, to the next of `spitfire.scroller.widths`
    /// (Niri's switch-preset-column-width).
    WindowCycleWidth,
    /// `spitfire.window.set_width(fraction)` — the focused window's column
    /// width in the scrolling layout.
    WindowSetWidth(f64),
    /// `spitfire.window.maximize_column()` — the focused window's column, in
    /// the scrolling layout, to the full usable width, or back to the width
    /// it had before (Niri's maximize-column).
    WindowMaximizeColumn,
    /// `spitfire.window.focus_next()` — dwm-style MODKEY+j: moves keyboard
    /// focus to the next window in the active workspace's tiling order.
    WindowFocusNext,
    /// `spitfire.window.focus_prev()` — dwm-style MODKEY+k: same as
    /// `WindowFocusNext`, other direction.
    WindowFocusPrev,
    /// `spitfire.window.swap_next()` — moves focused window next in tiling order.
    WindowSwapNext,
    /// `spitfire.window.swap_prev()` — moves focused window previous in tiling order.
    WindowSwapPrev,
    /// `spitfire.window.toggle_scratchpad()` — hides the focused window
    /// into the (single-slot) scratchpad if it's currently visible, or
    /// re-shows/refocuses whatever's already stashed there if nothing
    /// relevant is focused. See `SpitfireState::toggle_scratchpad`.
    WindowToggleScratchpad,
    /// `spitfire.scratchpad.toggle(name, spawn_cmd, app_id, width_frac?,
    /// height_frac?)` — a named, app-specific scratchpad slot
    /// (XMonad/LeftWM-style): spawns `spawn_cmd` if nothing's registered
    /// yet under `name`, claiming the next window that maps with the given
    /// `app_id` as that slot's window; otherwise shows or hides whichever
    /// window is already registered there. `width_frac`/`height_frac`
    /// (each `0.0..=1.0`, either or both omittable) size the window, as a
    /// fraction of the output's usable area, the moment it's claimed —
    /// omitted entirely, it just keeps whatever size it opened itself at.
    /// See `SpitfireState::toggle_named_scratchpad`.
    ScratchpadToggle {
        name: String,
        spawn_cmd: String,
        app_id: String,
        width_frac: Option<f64>,
        height_frac: Option<f64>,
    },
    /// `spitfire.hotkeys()` — toggles the hotkey overlay.
    ToggleHotkeys,
    /// `spitfire.quit()` — asks first (Enter confirms, Escape cancels),
    /// as Niri does, unless `spitfire.quit({ skip_confirmation = true })`.
    Quit { skip_confirmation: bool },
    /// `spitfire.reload()` — drops the current Lua state and re-runs the
    /// file from scratch, same as the Phase 3 `spitfirectl reload` IPC
    /// command.
    ReloadConfig,
}
