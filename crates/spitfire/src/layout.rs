//! Bridges the pure layout engine (`spitfire_layout`) to real compositor
//! state: keeps the tiling order of a *single workspace's* windows and
//! applies the active layout via `Space`/`xdg_toplevel.configure`. See
//! `crate::workspace` for the list-of-workspaces model built on top of
//! this (Phase 5) — each `Workspace` owns one `TilingLayout`.

use smithay::{
    desktop::{layer_map_for_output, Space},
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Logical, Point, Rectangle, Size, SERIAL_COUNTER},
};
use spitfire_config::WindowRule;
use spitfire_layout::{arrange as layout_arrange, LayoutParams, Rect};
use tracing::debug;

use crate::{
    focus::KeyboardFocusTarget,
    shell::{FullscreenSurface, WindowElement},
    state::{Backend, SpitfireState},
};

/// Tiling order + layout parameters for a workspace.
///
/// The order in `order` is what the layout engine receives: the first
/// `nmaster` windows go into the master column in `tile` mode, determine
/// the spiral order in `fibonacci`, and `order[0]` is whichever ends up "on
/// top" in `monocle`. New windows are appended at the end (like dwm — they
/// join the stack, they don't steal the master slot); reordering (swap
/// master, promote/demote) is left for a later phase.
#[derive(Debug, Default)]
pub struct TilingLayout {
    pub params: LayoutParams,
    order: Vec<WindowElement>,
    /// How far the scrolling layout's strip is scrolled (see
    /// `spitfire_layout::scroller`), kept per workspace.
    scroll_view: i32,
}

/// A window's column width in the scrolling layout, as a fraction of the
/// usable width — set from `spitfire.scroller.default_width` when it first
/// gets a column, changed by `spitfire.window.cycle_width()`/`set_width()`.
#[derive(Debug)]
pub struct ColumnWidth(pub std::cell::Cell<f64>);

/// The column width `spitfire.window.maximize_column()` goes back to, set
/// while the column is maximized by it.
#[derive(Debug, Default)]
pub struct WidthBeforeMaximize(pub std::cell::Cell<Option<f64>>);

/// `window`'s column width, `default` if it never had one.
pub fn column_width(window: &WindowElement, default: f64) -> f64 {
    window
        .user_data()
        .get_or_insert(|| ColumnWidth(std::cell::Cell::new(default)))
        .0
        .get()
}

impl TilingLayout {
    /// Registers a new window at the end of the tiling order. Idempotent —
    /// does not duplicate an entry that's already there.
    pub fn push(&mut self, window: WindowElement) {
        self.order.retain(|w| w.alive());
        if !self.order.iter().any(|w| w == &window) {
            self.order.push(window);
        }
    }

    /// Like [`push`](Self::push), but in the scrolling layout the new
    /// window opens right after `focused` (as a new column does in Niri)
    /// rather than at the end of the strip.
    pub fn push_new(&mut self, window: WindowElement, focused: Option<&WindowElement>) {
        let after = focused
            .filter(|_| self.params.mode == spitfire_layout::LayoutMode::Scroller)
            .and_then(|f| self.order.iter().position(|w| w == f));
        match after {
            Some(i) if !self.order.contains(&window) => {
                self.order.retain(|w| w.alive());
                let i = i.min(self.order.len().saturating_sub(1));
                self.order.insert(i + 1, window);
            }
            _ => self.push(window),
        }
    }

    /// Removes a window from the tiling order — used when moving a window
    /// to a different workspace (`spitfire.workspace.move_window`).
    pub fn remove(&mut self, window: &WindowElement) {
        self.order.retain(|w| w != window);
    }

    /// The windows currently managed by this workspace, in tiling order.
    /// Used to hide/show a workspace's windows when switching away from or
    /// back to it (see `SpitfireState::switch_workspace`).
    pub fn windows(&self) -> &[WindowElement] {
        &self.order
    }

    /// Swaps the position of a window with the next or previous window in order.
    pub fn swap_window(&mut self, window: &WindowElement, forward: bool) {
        self.order.retain(|w| w.alive());
        let len = self.order.len();
        if len < 2 {
            return;
        }
        if let Some(idx) = self.order.iter().position(|w| w == window) {
            let target_idx = if forward {
                (idx + 1) % len
            } else {
                (idx + len - 1) % len
            };
            self.order.swap(idx, target_idx);
        }
    }

    /// Reapplies the active layout to every managed window in the usable
    /// area of `output` — that area already excludes the exclusive zone
    /// reserved by layer-surfaces (a client bar, for example), via
    /// `layer_map_for_output`, and `bar_height` (the optional built-in bar,
    /// Phase 8, `spitfire.bar.enable` — 0 when it's off) on top of that,
    /// since it isn't a layer-surface and so isn't in that exclusive zone
    /// at all.
    ///
    /// Windows matched by a `spitfire.rule({ floating = true, ... })` are
    /// left out of the arrangement entirely — their geometry is never
    /// touched, same as full `Floating` mode.
    ///
    /// This also prunes dead windows from the tiling order: there is no
    /// dedicated "window destroyed" hook, so this runs every frame,
    /// alongside the `space.refresh()` call that already existed in
    /// anvil's render loop.
    #[allow(clippy::too_many_arguments)]
    pub fn arrange(
        &mut self,
        space: &mut Space<WindowElement>,
        output: &Output,
        rules: &[WindowRule],
        pending_scratchpad_app_ids: &[String],
        bar_height: i32,
        bar_margin: i32,
        anims: &mut crate::anim::WindowAnimations,
        anim_duration: std::time::Duration,
        pending_initial_focus: &[WlSurface],
        focused: Option<&WindowElement>,
        scroller_width: f64,
    ) {
        self.order.retain(|w| w.alive());
        if self.order.is_empty() {
            return;
        }

        let tiled: Vec<WindowElement> = self
            .order
            .iter()
            .filter(|w| !matches_floating_rule(w, rules, pending_scratchpad_app_ids))
            .cloned()
            .collect();
        if tiled.is_empty() {
            return;
        }

        let Some(area) = usable_area(space, output, bar_height, bar_margin) else {
            return;
        };
        let area = Rect::new(area.loc.x, area.loc.y, area.size.w, area.size.h);

        let placements = if self.params.mode == spitfire_layout::LayoutMode::Scroller {
            // Each window's own column width, and the focused one to keep
            // in view (see `spitfire_layout::scroller`).
            let widths: Vec<f64> = tiled
                .iter()
                .map(|w| column_width(w, scroller_width))
                .collect();
            let focused = focused.and_then(|f| tiled.iter().position(|w| w == f));
            let rects = spitfire_layout::scroller::arrange(
                &widths,
                area,
                self.params.gaps.outer,
                self.params.gaps.inner,
                focused,
                &mut self.scroll_view,
            );
            Some(tiled.iter().cloned().zip(rects).collect())
        } else {
            layout_arrange(&tiled, area, &self.params)
        };
        let Some(placements) = placements else {
            // Floating layout mode: the engine deliberately doesn't touch
            // geometry — leave windows wherever the user put them (or
            // wherever place_new_window cascaded them initially).
            return;
        };

        // The output's fullscreen window keeps its slot in the layout (so the
        // others don't reflow under it) but is never configured or moved
        // here: `set_fullscreen` sized it to the whole output, and since
        // this runs every frame, resizing it to its tile slot would shrink it
        // back by every exclusive zone (a bar, a dock), leaving a black strip
        // where the render path (which hides the top layer) shows nothing.
        let fullscreen = output
            .user_data()
            .get::<FullscreenSurface>()
            .and_then(FullscreenSurface::get);
        for (window, rect) in placements {
            if fullscreen.as_ref() == Some(&window) {
                continue;
            }
            // A server-side-decorated window's on-screen footprint is its
            // content size *plus* HEADER_BAR_HEIGHT — see
            // shell/element.rs's AsRenderElements impl, which grows the
            // bbox by exactly that much and draws the header above the
            // content. `rect.h` here is the whole tile slot (content +
            // header), so the content itself has to be configured shorter
            // by that much, or the header sits on top of the full tile
            // height and the window ends up taller than its slot —
            // visibly overflowing past the next window/gap/screen edge.
            let ssd_height = if window.decoration_state().is_ssd {
                crate::shell::ssd::HEADER_BAR_HEIGHT
            } else {
                0
            };
            // Clamped to the client's own size hints: it would draw at its
            // minimum (or maximum) anyway, possibly past its slot (dwl
            // 4de32d2).
            let (min, max) = window.size_hints();
            let clamp = |v: i32, min: i32, max: i32| {
                let v = v.max(min).max(1);
                if max > 0 {
                    v.min(max)
                } else {
                    v
                }
            };
            let size = Size::from((
                clamp(rect.w, min.w, max.w),
                clamp(rect.h - ssd_height, min.h, max.h),
            ));
            if let Some(toplevel) = window.0.toplevel() {
                toplevel.with_pending_state(|state| {
                    state.size = Some(size);
                });
                if toplevel.is_initial_configure_sent() {
                    toplevel.send_pending_configure();
                }
            }
            // `Space::map_element` unconditionally moves the element to the
            // top of the z-order — that's true even when it's already
            // mapped and only its location is being updated (see its own
            // smithay doc comment: "move it to top of the stack ... can
            // safely be called on an already mapped window to update its
            // location"). This `arrange` runs every frame (see this fn's
            // doc comment above), so calling it unconditionally here would
            // re-raise every tiled window on every single frame forever —
            // which permanently buries any floating window behind them the
            // instant a tiled window's next `arrange` pass runs, typically
            // the very next frame after the floating window opened. Only
            // remap when the position actually changed, so a tiled window
            // that isn't moving doesn't keep stealing the top of the stack
            // from whatever's floating above it.
            // spitfire.anim: capture the pre-arrange rect (location *and*
            // size — a pure resize with unchanged location still deserves a
            // tween) before it's overwritten below, and register a Move
            // animation if it actually changed. Purely visual — doesn't
            // affect the map_element guard right below it, which stays
            // location-only for the reason explained in its own comment.
            //
            // Skipped for a window still awaiting its first buffer commit
            // (`pending_initial_focus`): a brand-new window joins the tiling
            // order (`new_toplevel`, shell/xdg.rs) well before it has any
            // content, so its very first `arrange` here already re-tiles it
            // from its cascade spot into its real slot — and everything
            // else in the tiling set right along with it. Animating *that*
            // would visibly grow/slide `spitfire.border`'s empty outline
            // into place before the window has anything to show, out of
            // sync with the open animation that starts moments later once
            // real content commits (`shell/mod.rs`'s `push_open`) — a border
            // popping in and animating on its own reads as a glitch, not an
            // animation. `space.map_element` below still places it exactly
            // as before, just without the animated detour.
            let target_loc = Point::from((rect.x, rect.y));
            let awaiting_first_buffer = window
                .wl_surface()
                .is_some_and(|s| pending_initial_focus.contains(s.as_ref()));
            if !anim_duration.is_zero() && !awaiting_first_buffer {
                let target_rect =
                    Rectangle::new(target_loc, Size::from((rect.w.max(1), rect.h.max(1))));
                if let Some(old_rect) = space.element_geometry(&window) {
                    if old_rect != target_rect {
                        anims.push_move(&window, old_rect, anim_duration);
                    }
                }
            }
            // An X11 client is its own coordinate system: XWayland places its
            // menus and popups from the geometry the window was last
            // configured with. Without this, a tiled X11 window kept the
            // position it was mapped at, before tiling moved it, and Steam's
            // menus opened at the screen's top-left instead of under their
            // button. Only sent when the geometry actually changes, since
            // `arrange` runs every frame.
            #[cfg(feature = "xwayland")]
            if let Some(xsurface) = window.0.x11_surface() {
                let geometry = Rectangle::new(target_loc, size);
                if xsurface.geometry() != geometry {
                    let _ = xsurface.configure(Some(geometry));
                }
            }
            if space.element_location(&window) != Some(target_loc) {
                debug!(?rect, "placing window");
                space.map_element(window, target_loc, false);
            }
        }
    }
}

/// Marks a window as floating regardless of whether any `spitfire.rule`
/// matches its `app_id` — for windows that need excluding from tiling at
/// runtime rather than by `app_id`, e.g. `SpitfireState::toggle_scratchpad`'s
/// window while it's shown: it can be *any* app the user happened to have
/// focused when they stashed it, so it won't reliably match a `floating =
/// true` rule, but still needs the exact same "leave its geometry alone"
/// treatment a rule-matched floating window gets — otherwise the very next
/// `arrange` pass below would fold it right back into the tiling grid,
/// undoing wherever it was just centered to.
pub(crate) struct ForceFloating;

/// Checks a window's current `app_id` (see `WindowElement::app_id`, may
/// still be `None` right after mapping) against the configured rules, a
/// `ForceFloating` marker (see its own doc comment), or
/// `pending_scratchpad_app_ids` — `app_id`s a
/// `spitfire.scratchpad.toggle(...)` call is currently waiting to claim
/// (see `SpitfireState::claim_pending_named_scratchpad`).
///
/// That last check matters for timing, not just correctness: a
/// newly-spawned scratchpad window's `app_id` becomes known (via
/// `set_app_id`) well before it commits its first buffer, and this
/// `arrange` runs every frame — so without it, a scratchpad window would
/// sit in the *tiled* set for however many frames pass in between, getting
/// a real tile-slot size `send_pending_configure`d to it before
/// `claim_pending_named_scratchpad` (which only runs at that first-buffer
/// commit) ever gets a chance to mark it `ForceFloating`. A terminal
/// generally honors whatever size it's told before it ever draws, so that
/// tile-slot size is exactly what it opens at — e.g. the full height of
/// the usable area, if it was briefly the tiling set's only window.
/// Checking here closes that window (no pun intended) instead of relying
/// on `ForceFloating` alone, which only ever prevents *future* passes from
/// re-tiling it, not the one that already sent a bad initial size.
///
/// Dialogs and fixed-size windows (`WindowElement::is_float_type`) float
/// too, checked live for the same timing reason; their first buffer commit
/// then pins them with `ForceFloating` (see `commit()` in shell/mod.rs).
fn matches_floating_rule(
    window: &WindowElement,
    rules: &[WindowRule],
    pending_scratchpad_app_ids: &[String],
) -> bool {
    if window.0.user_data().get::<ForceFloating>().is_some() || window.is_float_type() {
        return true;
    }
    let app_id = window.app_id();
    if let Some(app_id) = app_id.as_deref() {
        if pending_scratchpad_app_ids.iter().any(|id| id == app_id) {
            return true;
        }
    }
    rules
        .iter()
        .find(|rule| rule.matches(app_id.as_deref()))
        .is_some_and(|rule| rule.floating)
}

/// The portion of `output` windows should actually occupy: its full
/// geometry minus whatever `layer_map_for_output` reserves as an exclusive
/// zone (a layer-shell bar, typically) and minus the built-in bar's own
/// reserved strip — it isn't a layer-surface, so it isn't in that exclusive
/// zone at all (see `bar.rs`). `bar_height`/`bar_margin` are 0 whenever the
/// built-in bar itself is off, which makes that part a no-op.
///
/// Shared by the tiling `arrange` pass above and anything else that needs
/// "the usable screen area" to place a window relative to it — via
/// `shell::center_on_output`, that's a `spitfire.rule({ floating = true,
/// centered = true })` window's one-shot initial placement
/// (`shell::center_if_ruled`) and `SpitfireState::toggle_scratchpad`'s
/// window, re-centered every time it's shown.
pub(crate) fn usable_area(
    space: &Space<WindowElement>,
    output: &Output,
    bar_height: i32,
    bar_margin: i32,
) -> Option<Rectangle<i32, Logical>> {
    let output_geo = space.output_geometry(output)?;
    let zone = layer_map_for_output(output).non_exclusive_zone();
    let mut area = Rectangle::new(output_geo.loc + zone.loc, zone.size);
    // The bar floats now (spitfire.gaps.outer inset on top/left/right, see
    // bar.rs), so the reserved strip is bar_margin (above it) + bar_height +
    // bar_margin (below it, before windows start) — not just bar_height.
    let bar_reserved = if bar_height > 0 {
        bar_margin.max(0) + bar_height + bar_margin.max(0)
    } else {
        0
    }
    .min(area.size.h);
    area.loc.y += bar_reserved;
    area.size.h -= bar_reserved;
    Some(area)
}

impl<BackendData: Backend + 'static> SpitfireState<BackendData> {
    /// Reapplies the active workspace's layout on the first output — v1:
    /// a single output (matches the winit-only backend), so there's one
    /// `WorkspaceSet` rather than one per output. See `crate::workspace`.
    pub fn arrange_tiling(&mut self) {
        // Runs every frame, so it is also where the d77 window counts are
        // kept current (written only when they change).
        self.publish_window_counts();
        let Some(output) = self.space.outputs().next().cloned() else {
            return;
        };
        let rules = self.config.rules().clone();
        let pending_scratchpad_app_ids: Vec<String> = self
            .named_scratchpads
            .values()
            .filter_map(|slot| match slot {
                crate::workspace::NamedScratchpad::Pending { app_id, .. } => Some(app_id.clone()),
                _ => None,
            })
            .collect();
        let bar_height = if self.config.bar.enabled {
            self.config.bar.height
        } else {
            0
        };
        let bar_margin = self.config.gaps.outer;
        let anim_duration = self.config.anim.duration();
        let focused = match self.seat.get_keyboard().and_then(|kb| kb.current_focus()) {
            Some(crate::focus::KeyboardFocusTarget::Window(w)) => Some(WindowElement(w)),
            _ => None,
        };
        let scroller_width = self.config.scroller.default_width;
        self.workspaces.active_mut().tiling.arrange(
            &mut self.space,
            &output,
            &rules,
            &pending_scratchpad_app_ids,
            bar_height,
            bar_margin,
            &mut self.window_anims,
            anim_duration,
            &self.pending_initial_focus,
            focused.as_ref(),
            scroller_width,
        );
        self.raise_floating_windows();
        self.refocus_if_dangling();
        self.window_anims.prune();
        self.finalize_workspace_slide();
    }

    /// Re-raises all floating windows (scratchpads, rule-matched floating
    /// windows, ForceFloating windows) in `Space` so they stay in a distinct layer
    /// above all tiled windows.
    ///
    /// Smithay's `Space::map_element` unconditionally moves whatever element
    /// it's called on to the top of the z-order — including when a tiled window
    /// commits a buffer delta (`shell::commit`), is configured, or is placed by
    /// `TilingLayout::arrange`. Calling this re-raises floating elements in
    /// their existing relative z-order so they stay on top of all tiled windows.
    /// Whether `window` is laid out by the tiling layout (as opposed to
    /// floating), by the same rules `arrange` applies.
    pub(crate) fn is_tiled(&self, window: &WindowElement) -> bool {
        let pending_scratchpad_app_ids: Vec<String> = self
            .named_scratchpads
            .values()
            .filter_map(|slot| match slot {
                crate::workspace::NamedScratchpad::Pending { app_id, .. } => Some(app_id.clone()),
                _ => None,
            })
            .collect();
        !matches_floating_rule(window, &self.config.rules(), &pending_scratchpad_app_ids)
    }

    pub fn raise_floating_windows(&mut self) {
        let rules = self.config.rules().clone();
        let pending_scratchpad_app_ids: Vec<String> = self
            .named_scratchpads
            .values()
            .filter_map(|slot| match slot {
                crate::workspace::NamedScratchpad::Pending { app_id, .. } => Some(app_id.clone()),
                _ => None,
            })
            .collect();

        let floating_windows: Vec<WindowElement> = self
            .space
            .elements()
            .filter(|w| matches_floating_rule(w, &rules, &pending_scratchpad_app_ids))
            .cloned()
            .collect();

        for window in floating_windows {
            self.space.raise_element(&window, false);
            #[cfg(feature = "xwayland")]
            if let Some(surface) = window.0.x11_surface() {
                if let Some(xwm) = self.xwm.as_mut() {
                    let _ = xwm.raise_window(surface);
                }
            }
        }
    }

    /// If keyboard focus is on nothing, or on a window that's gone (closed)
    /// or no longer part of the active workspace, hands it to whichever of
    /// the active workspace's windows was focused most recently before
    /// that — so closing the focused window falls back to the previous
    /// one (dwm/i3-style) instead of leaving focus on nothing. Runs every
    /// frame, right after the tiling order's own dead-window pruning above
    /// — same reasoning: there is no dedicated "window closed" hook.
    ///
    /// A fullscreen window of the active workspace wins over the history:
    /// it covers everything else, so focusing a window behind it would
    /// send keys (and `spitfire.window.close()`) to something invisible.
    /// With no candidate at all (e.g. after switching to an empty
    /// workspace) a dangling focus is cleared rather than left on a
    /// window that's no longer shown.
    ///
    /// Never runs while locked: the lock screen owns the keyboard, and
    /// before its surface exists focus is deliberately on nothing (see
    /// `SessionLockHandler::lock`).
    fn refocus_if_dangling(&mut self) {
        if self.locked {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };

        let focus_ok = match keyboard.current_focus() {
            Some(KeyboardFocusTarget::Window(w)) => {
                let window = WindowElement(w);
                window.alive() && self.workspaces.active().tiling.windows().contains(&window)
            }
            // A layer-shell surface that no longer asks for the keyboard
            // (a panel kept mapped and hidden by resizing, like helium-d77's
            // launcher and session menu) gives it back: otherwise keys would
            // keep going to the hidden panel.
            Some(KeyboardFocusTarget::LayerSurface(layer))
                if layer.cached_state().keyboard_interactivity
                    == smithay::wayland::shell::wlr_layer::KeyboardInteractivity::None =>
            {
                false
            }
            // Other non-window focus (a layer-shell surface that wants the
            // keyboard, a popup, the lock screen, ...) is left alone.
            Some(_) => return,
            None => false,
        };
        if focus_ok {
            return;
        }

        self.focus_history.retain(|w| w.alive());
        let active_windows = self.workspaces.active().tiling.windows();
        let fullscreen = self
            .space
            .outputs()
            .next()
            .and_then(|o| {
                o.user_data()
                    .get::<FullscreenSurface>()
                    .and_then(|f| f.get())
            })
            .filter(|w| active_windows.contains(w));
        let window = fullscreen.or_else(|| {
            self.focus_history
                .iter()
                .rev()
                .find(|w| active_windows.contains(w))
                .cloned()
        });

        let serial = SERIAL_COUNTER.next_serial();
        match window {
            Some(window) => keyboard.set_focus(self, Some(window.into()), serial),
            None if keyboard.current_focus().is_some() => keyboard.set_focus(self, None, serial),
            None => {}
        }
    }
}
