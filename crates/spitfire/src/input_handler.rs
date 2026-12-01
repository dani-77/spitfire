use std::{convert::TryInto, sync::atomic::Ordering};

use spitfire_config::Command as ConfigCommand;

use crate::{
    focus::{KeyboardFocusTarget, PointerFocusTarget},
    shell::FullscreenSurface,
    SpitfireState,
};

#[cfg(feature = "udev")]
use crate::udev::UdevData;
#[cfg(feature = "udev")]
use smithay::backend::renderer::DebugFlags;

#[cfg(feature = "udev")]
use smithay::input::tablet::{self, TabletDescriptor, TabletSeatTrait};
use smithay::{
    backend::input::{
        self, Axis, AxisSource, Event, InputBackend, InputEvent, InputTime, KeyState,
        KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent,
    },
    desktop::{layer_map_for_output, space::SpaceElement, WindowSurfaceType},
    input::{
        keyboard::{keysyms as xkb, FilterResult, Keysym, ModifiersState},
        pointer::{AxisFrame, ButtonEvent, MotionEvent},
    },
    output::Scale,
    reexports::{
        wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1,
        wayland_server::protocol::wl_pointer,
    },
    utils::{Logical, Point, Serial, Transform, SERIAL_COUNTER as SCOUNTER},
    wayland::{
        compositor::with_states,
        input_method::InputMethodSeat,
        keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitorSeat,
        shell::wlr_layer::{KeyboardInteractivity, Layer as WlrLayer, LayerSurfaceCachedState},
    },
};

#[cfg(any(feature = "winit", feature = "x11", feature = "udev"))]
use smithay::backend::input::AbsolutePositionEvent;

#[cfg(any(feature = "winit", feature = "x11"))]
use smithay::output::Output;
use tracing::{debug, error, info, warn};

use crate::state::Backend;
#[cfg(feature = "udev")]
use smithay::{
    backend::{
        input::{
            Device, DeviceCapability, GestureBeginEvent, GestureEndEvent,
            GesturePinchUpdateEvent as _, GestureSwipeUpdateEvent as _, PointerMotionEvent,
            ProximityState, TabletToolButtonEvent, TabletToolEvent, TabletToolProximityEvent,
            TabletToolTipEvent, TabletToolTipState, TouchEvent,
        },
        session::Session,
    },
    input::{
        pointer::{
            GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
            GestureSwipeEndEvent, GestureSwipeUpdateEvent, RelativeMotionEvent,
        },
        touch::{DownEvent, UpEvent},
    },
    reexports::wayland_server::DisplayHandle,
    wayland::{
        pointer_constraints::{with_pointer_constraint, PointerConstraint},
        seat::WaylandFocus,
    },
};

impl<BackendData: Backend> SpitfireState<BackendData> {
    fn process_common_key_action(&mut self, action: KeyAction) {
        match action {
            KeyAction::None => (),

            KeyAction::Quit => {
                info!("Quitting.");
                self.running.store(false, Ordering::SeqCst);
            }

            KeyAction::OverviewDismiss => self.close_overview(),
            KeyAction::OverviewActivate => self.activate_overview_selection(),
            KeyAction::OverviewStep(delta) => self.step_overview(delta),
            KeyAction::RegionSelectFinish(take) => self.region_select_finish(take),
            KeyAction::ConfirmQuit(confirmed) => self.finish_quit(confirmed),
            KeyAction::CloseHotkeys => self.hotkeys.shown = false,

            KeyAction::TogglePreview => {
                self.show_window_preview = !self.show_window_preview;
            }

            KeyAction::ToggleDecorations => {
                for element in self.space.elements() {
                    #[allow(irrefutable_let_patterns)]
                    if let Some(toplevel) = element.0.toplevel() {
                        let mode_changed = toplevel.with_pending_state(|state| {
                            if let Some(current_mode) = state.decoration_mode {
                                let new_mode = if current_mode
                                    == zxdg_toplevel_decoration_v1::Mode::ClientSide
                                {
                                    zxdg_toplevel_decoration_v1::Mode::ServerSide
                                } else {
                                    zxdg_toplevel_decoration_v1::Mode::ClientSide
                                };
                                state.decoration_mode = Some(new_mode);
                                true
                            } else {
                                false
                            }
                        });

                        if mode_changed && toplevel.is_initial_configure_sent() {
                            toplevel.send_pending_configure();
                        }
                    }
                }
            }

            KeyAction::LuaBind(idx) => match self.config.invoke_bind(idx) {
                Ok(commands) => {
                    for cmd in commands {
                        self.apply_config_command(cmd);
                    }
                }
                Err(err) => error!(%err, "Lua bind callback raised an error"),
            },

            _ => unreachable!(
                "Common key action handler encountered backend specific action {:?}",
                action
            ),
        }
    }

    /// `("DISPLAY", ":N")` once XWayland is up, for handing to spawned
    /// processes alongside `WAYLAND_DISPLAY`. `None` before XWayland is
    /// ready, or unconditionally when the `xwayland` feature is off.
    #[cfg(feature = "xwayland")]
    fn xdisplay_env(&self) -> Option<(&'static str, String)> {
        self.xdisplay.map(|n| ("DISPLAY", format!(":{n}")))
    }

    #[cfg(not(feature = "xwayland"))]
    fn xdisplay_env(&self) -> Option<(&'static str, String)> {
        None
    }

    /// Runs `cmd` through `sh -c`, same environment (`WAYLAND_DISPLAY`,
    /// `DISPLAY` once XWayland is up) `spitfire.spawn`/`spitfire.autostart`
    /// already get. Shared with `spitfire.scratchpad.toggle`'s `spawn_cmd`
    /// (see `SpitfireState::toggle_named_scratchpad` in workspace.rs) —
    /// there's no reason a scratchpad app should launch any differently
    /// than one spawned directly. Doesn't log on its own; callers log
    /// their own context (`"spitfire.spawn"`, `"spitfire.scratchpad.toggle"`,
    /// ...) before calling this.
    pub(crate) fn spawn(&mut self, cmd: &str) {
        if let Err(err) = std::process::Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .envs(self.socket_name.clone().map(|v| ("WAYLAND_DISPLAY", v)))
            .envs(self.xdisplay_env())
            .spawn()
        {
            error!(cmd, %err, "Failed to spawn command");
        }
    }

    /// Applies a single [`spitfire_config::Command`] pushed by a Lua bind
    /// callback (or by top-level code in the config script, drained right
    /// after [`spitfire_config::Config::load`]).
    fn apply_config_command(&mut self, cmd: ConfigCommand) {
        match cmd {
            ConfigCommand::Spawn(cmd) => {
                info!(cmd, "Spawning (spitfire.spawn)");
                self.spawn(&cmd);
            }

            ConfigCommand::LayoutSet(mode) => {
                info!(?mode, "spitfire.layout.set");
                self.workspaces.active_mut().tiling.params.set_mode(mode);
                self.arrange_tiling();
            }

            ConfigCommand::LayoutCycle => {
                self.workspaces.active_mut().tiling.params.cycle_mode();
                info!(mode = ?self.workspaces.active().tiling.params.mode, "spitfire.layout.cycle");
                self.arrange_tiling();
            }

            ConfigCommand::MfactInc(delta) => {
                self.workspaces.active_mut().tiling.params.inc_mfact(delta);
                info!(
                    mfact = self.workspaces.active().tiling.params.mfact,
                    "spitfire.mfact.inc"
                );
                self.arrange_tiling();
            }

            ConfigCommand::NmasterInc(delta) => {
                self.workspaces
                    .active_mut()
                    .tiling
                    .params
                    .inc_nmaster(delta);
                info!(
                    nmaster = self.workspaces.active().tiling.params.nmaster,
                    "spitfire.nmaster.inc"
                );
                self.arrange_tiling();
            }

            ConfigCommand::WorkspaceToggleOverview => self.toggle_overview(),

            ConfigCommand::WorkspaceFocus(n) => {
                self.switch_workspace(n.saturating_sub(1));
            }

            ConfigCommand::WorkspaceCycle(delta) => {
                let current = self.workspaces.active_index() as i32;
                // Clamp at workspace 1 (index 0) going backward — no
                // negative/zero index to clamp *to* the way `focus(n)`'s
                // own `saturating_sub(1)` clamps an out-of-range `n`.
                // Forward, `spitfire.workspace.max` (default 9) caps how
                // far repeated `next()` calls grow the list — unlike
                // `focus(n)`, which stays uncapped (an explicit, one-shot
                // target, not something a touchpad swipe can overshoot by
                // just not stopping). `max == 0` means unbounded, same
                // niri-style growth `focus(n)` always had.
                let next = if self.config.workspace.max == 0 {
                    (current + delta).max(0)
                } else {
                    let max_idx = self.config.workspace.max as i32 - 1;
                    (current + delta).clamp(0, max_idx)
                };
                self.switch_workspace(next as usize);
            }

            ConfigCommand::WorkspaceMoveWindow(n) => {
                self.move_focused_window_to_workspace(n.saturating_sub(1));
            }

            ConfigCommand::WindowClose => {
                self.close_focused_window();
            }

            ConfigCommand::ToggleHotkeys => {
                self.hotkeys.shown = !self.hotkeys.shown;
            }

            ConfigCommand::WindowToggleFullscreen => {
                self.toggle_fullscreen_focused();
            }

            ConfigCommand::WindowCycleWidth => {
                self.cycle_focused_column_width();
            }

            ConfigCommand::WindowSetWidth(width) => {
                self.set_focused_column_width(width);
            }

            ConfigCommand::WindowMaximizeColumn => {
                self.toggle_maximize_focused_column();
            }

            ConfigCommand::WindowFocusNext => {
                self.cycle_window_focus(true);
            }

            ConfigCommand::WindowFocusPrev => {
                self.cycle_window_focus(false);
            }

            ConfigCommand::WindowSwapNext => {
                self.swap_focused_window(true);
            }

            ConfigCommand::WindowSwapPrev => {
                self.swap_focused_window(false);
            }

            ConfigCommand::WindowToggleScratchpad => {
                self.toggle_scratchpad();
            }

            ConfigCommand::ScratchpadToggle {
                name,
                spawn_cmd,
                app_id,
                width_frac,
                height_frac,
            } => {
                self.toggle_named_scratchpad(&name, &spawn_cmd, &app_id, width_frac, height_frac);
            }

            ConfigCommand::Quit { skip_confirmation } => {
                info!("spitfire.quit");
                self.request_quit(skip_confirmation);
            }

            ConfigCommand::ReloadConfig => {
                self.reload_config();
            }
        }
    }

    /// Runs every `spitfire.autostart { ... }` entry once, right after the
    /// backend has finished initializing (so `WAYLAND_DISPLAY` is already
    /// set) and before the main loop starts. This is how the Utumno
    /// frontend gets launched — see `examples/config.lua`.
    ///
    /// `self.xdisplay` (and the process's own `DISPLAY`) is set synchronously
    /// in `start_xwayland`, as soon as `XWayland::spawn` returns a display
    /// number — well before this runs — even though the X server itself
    /// may still be finishing startup in the background at this point. A
    /// client connecting early just queues on the socket until Xwayland
    /// gets there, same as it would on any other lazily-starting X server.
    pub fn spawn_autostart(&mut self) {
        self.apply_environment();
        self.update_dbus_activation_environment();
        // config.lua failed to load: say so on screen and, should a
        // notification daemon be around, as a notification too. Before the
        // autostart below, which the failed config may well have lost.
        if let Some(err) = self.config_error.clone() {
            self.report_config_error(&err, "starting with defaults");
        } else {
            self.report_unknown_settings();
        }
        for cmd in &self.config.autostart {
            info!(cmd, "Autostart (spitfire.autostart)");
            if let Err(err) = std::process::Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .envs(self.socket_name.clone().map(|v| ("WAYLAND_DISPLAY", v)))
                .envs(self.xdisplay_env())
                .spawn()
            {
                error!(cmd, %err, "Failed to spawn autostart command");
            }
        }
    }

    /// Quits, after asking on screen first (Enter confirms, Escape
    /// cancels) unless `skip_confirmation`, as Niri does.
    pub fn request_quit(&mut self, skip_confirmation: bool) {
        if skip_confirmation {
            self.running.store(false, Ordering::SeqCst);
            return;
        }
        self.quit_pending = true;
        self.notice.show(
            "Quit spitfire? Enter to confirm, Escape to cancel",
            true,
            std::time::Duration::from_secs(3600),
        );
    }

    fn finish_quit(&mut self, confirmed: bool) {
        self.quit_pending = false;
        self.notice.hide();
        if confirmed {
            info!("Quitting.");
            self.running.store(false, Ordering::SeqCst);
        }
    }

    /// Warns about settings config.lua set that spitfire doesn't know (a
    /// typo such as `spitfire.anim.enabeld`): on screen, and the full list
    /// as a desktop notification. Returns whether there were any.
    fn report_unknown_settings(&mut self) -> bool {
        let unknown = self.config.unknown_settings.clone();
        let Some(first) = unknown.first() else {
            return false;
        };
        let more = match unknown.len() {
            1 => String::new(),
            n => format!(" (and {} more)", n - 1),
        };
        self.notice.warn(
            format!("config.lua: unknown setting {first}{more}"),
            std::time::Duration::from_secs(10),
        );
        let _ = std::process::Command::new("notify-send")
            .args(["-a", "spitfire", "spitfire: unknown settings in config.lua"])
            .arg(format!(
                "spitfire doesn't know these, so they do nothing (a typo?):\n{}",
                unknown.join("\n")
            ))
            .envs(self.socket_name.clone().map(|v| ("WAYLAND_DISPLAY", v)))
            .spawn();
        true
    }

    /// Shows a config.lua error (see `crate::bar::Notice`) and sends it as
    /// a desktop notification, which only reaches a notification daemon if
    /// one is running or D-Bus-activatable.
    fn report_config_error(&mut self, err: &str, consequence: &str) {
        let summary = crate::bar::summarize_config_error(err);
        self.notice.show(
            format!("{summary} - {consequence}"),
            true,
            std::time::Duration::from_secs(15),
        );
        let _ = std::process::Command::new("notify-send")
            .args([
                "-u",
                "critical",
                "-a",
                "spitfire",
                "spitfire: config.lua error",
            ])
            .arg(format!("{err}\n\nspitfire is {consequence}."))
            .envs(self.socket_name.clone().map(|v| ("WAYLAND_DISPLAY", v)))
            .spawn();
    }

    /// `spitfire.environment`: sets those variables on spitfire itself, so
    /// every client it starts from then on (autostart, `spitfire.spawn`,
    /// XWayland) inherits them. Run before autostart and again on reload;
    /// a variable removed from the config keeps its last value until
    /// spitfire restarts.
    pub fn apply_environment(&self) {
        for (name, value) in &self.config.environment {
            std::env::set_var(name, value);
        }
    }

    /// Pushes `WAYLAND_DISPLAY`/`DISPLAY`/`XDG_CURRENT_DESKTOP` into the
    /// D-Bus session daemon's *activation* environment, i.e. what
    /// D-Bus-activated services (xdg-desktop-portal and whatever backend
    /// it in turn activates, dunst if it's ever launched that way, ...)
    /// inherit — distinct from this process's own environment or from
    /// what [`Self::spawn_autostart`] hands its *direct* children.
    ///
    /// Needed because the dbus-daemon is up (via `dbus-run-session` in
    /// packaging/spitfire-session) *before* spitfire itself runs, so it
    /// starts with none of these — `std::env::set_var` calls in this
    /// process, and the explicit `.envs(...)` on spawned children, never
    /// reach a daemon that already existed beforehand. Symptom without
    /// this: xdg-desktop-portal-gtk exiting immediately with "cannot open
    /// display" the moment anything D-Bus-activates it, because GDK has no
    /// `WAYLAND_DISPLAY` to connect to.
    ///
    /// Run synchronously (blocks briefly on process exit, not spawn-and-
    /// forget) so it's guaranteed to land before any autostart entry gets
    /// a chance to trigger a portal call. Best-effort: `dbus-update-
    /// activation-environment` missing or failing (e.g. no session bus at
    /// all) just means the pre-existing behavior, not a new failure mode.
    fn update_dbus_activation_environment(&self) {
        let mut cmd = std::process::Command::new("dbus-update-activation-environment");
        cmd.arg("XDG_CURRENT_DESKTOP=spitfire");
        if let Some(name) = &self.socket_name {
            cmd.arg(format!("WAYLAND_DISPLAY={name}"));
        }
        if let Some((_, display)) = self.xdisplay_env() {
            cmd.arg(format!("DISPLAY={display}"));
        }
        // This instance's control socket, for D-Bus-activated apps too.
        if let Some(socket) = std::env::var_os("SPITFIRE_SOCKET") {
            cmd.arg(format!("SPITFIRE_SOCKET={}", socket.to_string_lossy()));
        }
        // spitfire.environment, so D-Bus-activated apps get it too.
        for (name, value) in &self.config.environment {
            cmd.arg(format!("{name}={value}"));
        }
        match cmd.status() {
            Ok(status) if !status.success() => {
                warn!(
                    ?status,
                    "dbus-update-activation-environment exited non-zero"
                );
            }
            Err(err) => {
                warn!(%err, "Failed to run dbus-update-activation-environment");
            }
            Ok(_) => {}
        }
    }

    /// `spitfire.reload()` / (Phase 3) `spitfirectl reload`: drops the
    /// current Lua state and re-runs the config file from scratch. Falls
    /// back to keeping the old config untouched if the new one fails to
    /// load, so a typo never leaves the compositor without any bindings.
    pub fn reload_config(&mut self) {
        let path = spitfire_config::Config::default_path();
        match spitfire_config::Config::load(&path) {
            Ok(new_config) => {
                // Gaps are a compositor-wide preference — apply the reload to
                // every existing workspace, and remember it for any workspace
                // created afterward too (see WorkspaceSet::apply_gaps).
                self.workspaces.apply_gaps(new_config.gaps);
                if new_config.default_layout != self.config.default_layout {
                    self.workspaces
                        .apply_default_layout(new_config.default_layout);
                }
                if let Some(keyboard) = self.seat.get_keyboard() {
                    if let Err(err) = keyboard
                        .set_xkb_config(self, crate::state::xkb_config_from(&new_config.keyboard))
                    {
                        error!(%err, "spitfire.keyboard: invalid XKB config, keeping the previous layout");
                    }
                    if new_config.keyboard.repeat_delay != self.config.keyboard.repeat_delay
                        || new_config.keyboard.repeat_rate != self.config.keyboard.repeat_rate
                    {
                        keyboard.change_repeat_info(
                            new_config.keyboard.repeat_rate,
                            new_config.keyboard.repeat_delay,
                        );
                    }
                }
                // Same live-rescale mechanism `Mod+Shift+P`/`M` already use,
                // just re-seeded from the reloaded config instead of a step
                // from the current value.
                if new_config.output.scale != self.config.output.scale {
                    let outputs: Vec<_> = self.space.outputs().cloned().collect();
                    for output in outputs {
                        output.change_current_state(
                            None,
                            None,
                            Some(Scale::Fractional(new_config.output.scale)),
                            None,
                        );
                        self.backend_data.reset_buffers(&output);
                    }
                    crate::shell::fixup_positions(&mut self.space, self.pointer.current_location());
                }
                let recovered = self.config_error.take().is_some();
                let environment_changed = new_config.environment != self.config.environment;
                let outputs_changed = new_config.outputs != self.config.outputs;
                self.config = new_config;
                if outputs_changed {
                    self.apply_outputs_config();
                }
                if environment_changed {
                    self.apply_environment();
                    self.update_dbus_activation_environment();
                }
                self.arrange_tiling();
                info!(path = %path.display(), "Config reloaded");
                // Unknown settings (typos) are worth a warning on every
                // reload; otherwise, after an error, say it's fine again.
                if !self.report_unknown_settings() && recovered {
                    self.notice.show(
                        "config.lua loaded",
                        false,
                        std::time::Duration::from_secs(3),
                    );
                }
            }
            Err(err) => {
                error!(path = %path.display(), %err, "Failed to reload config, keeping the previous one");
                let err = err.to_string();
                self.report_config_error(&err, "keeping the previous config");
                self.config_error = Some(err);
            }
        }
    }

    fn keyboard_key_to_action<B: InputBackend>(&mut self, evt: B::KeyboardKeyEvent) -> KeyAction {
        let keycode = evt.key_code();
        let state = evt.state();
        debug!(?keycode, ?state, "key");
        let serial = SCOUNTER.next_serial();
        let time = Event::time(&evt);
        let mut suppressed_keys = self.suppressed_keys.clone();
        let keyboard = self.seat.get_keyboard().unwrap();

        // While locked, nothing gets to steal focus away from the lock
        // surface — not even an exclusive-keyboard layer-shell surface
        // (a launcher/OSD left mapped from before the lock, say). Without
        // this, the loop right below would happily hand every keypress —
        // including whatever's being typed into the lock screen's password
        // field — to that layer surface instead.
        if !self.locked && !self.overview_open() {
            for layer in self.layer_shell_state.layer_surfaces().rev() {
                let data = with_states(layer.wl_surface(), |states| {
                    *states
                        .cached_state
                        .get::<LayerSurfaceCachedState>()
                        .current()
                });
                if data.keyboard_interactivity == KeyboardInteractivity::Exclusive
                    && (data.layer == WlrLayer::Top || data.layer == WlrLayer::Overlay)
                {
                    let surface = self.space.outputs().find_map(|o| {
                        let map = layer_map_for_output(o);
                        let cloned = map.layers().find(|l| l.layer_surface() == &layer).cloned();
                        cloned
                    });
                    if let Some(surface) = surface {
                        keyboard.set_focus(self, Some(surface.into()), serial);
                        keyboard.input::<(), _>(self, keycode, state, serial, time, |_, _, _| {
                            FilterResult::Forward
                        });
                        return KeyAction::None;
                    };
                }
            }
        }

        let inhibited = self
            .space
            .element_under(self.pointer.current_location())
            .and_then(|(window, _)| {
                let surface = window.wl_surface()?;
                self.seat.keyboard_shortcuts_inhibitor_for_surface(&surface)
            })
            .map(|inhibitor| inhibitor.is_active())
            .unwrap_or(false);

        let action = keyboard
            .input(
                self,
                keycode,
                state,
                serial,
                time,
                |cstate, modifiers, handle| {
                    let keysym = handle.modified_sym();

                    debug!(
                        ?state,
                        mods = ?modifiers,
                        keysym = ::xkbcommon::xkb::keysym_get_name(keysym),
                        "keysym"
                    );

                    // If the key is pressed and triggered a action
                    // we will not forward the key to the client.
                    // Additionally add the key to the suppressed keys
                    // so that we can decide on a release if the key
                    // should be forwarded to the client or not.
                    if let KeyState::Pressed = state {
                        // While locked, no `spitfire.bind()` or built-in
                        // shortcut gets to intercept a key — every keypress
                        // goes straight to the lock surface (password entry
                        // needs *every* key, digits and letters included,
                        // and those are exactly what layout/workspace/etc.
                        // binds are usually mapped to). VT-switch is the
                        // one exception: it's the escape hatch if the lock
                        // surface itself is stuck, and it doesn't share any
                        // keys with normal typing (XF86Switch_VT_*).
                        if cstate.locked {
                            let action = matches!(
                                keysym.raw(),
                                xkb::KEY_XF86Switch_VT_1..=xkb::KEY_XF86Switch_VT_12
                            )
                            .then(|| process_keyboard_shortcut(*modifiers, keysym))
                            .flatten();

                            if action.is_some() {
                                suppressed_keys.push(handle.raw_code());
                            }

                            return action
                                .map(FilterResult::Intercept)
                                .unwrap_or(FilterResult::Forward);
                        }

                        // spitfire screenshot's region selection owns the
                        // keyboard while it's up: Enter takes the
                        // rectangle, Escape cancels, nothing else passes.
                        // The hotkey overlay closes on any key, which
                        // goes nowhere else, as in Niri.
                        if cstate.hotkeys.shown {
                            suppressed_keys.push(handle.raw_code());
                            return FilterResult::Intercept(KeyAction::CloseHotkeys);
                        }
                        // The quit confirmation owns the keyboard the
                        // same way.
                        if cstate.quit_pending {
                            suppressed_keys.push(handle.raw_code());
                            return FilterResult::Intercept(match keysym.raw() {
                                xkb::KEY_Escape => KeyAction::ConfirmQuit(false),
                                xkb::KEY_Return | xkb::KEY_KP_Enter => KeyAction::ConfirmQuit(true),
                                _ => KeyAction::None,
                            });
                        }
                        if cstate.selecting_region() {
                            suppressed_keys.push(handle.raw_code());
                            return FilterResult::Intercept(match keysym.raw() {
                                xkb::KEY_Escape => KeyAction::RegionSelectFinish(false),
                                xkb::KEY_Return | xkb::KEY_KP_Enter => {
                                    KeyAction::RegionSelectFinish(true)
                                }
                                _ => KeyAction::None,
                            });
                        }
                        if !inhibited || cstate.overview_open() {
                            // A `spitfire.bind(...)` from the Lua config takes
                            // priority over the built-in fallbacks below, so a
                            // user config can freely redefine any of them.
                            let config_mods = spitfire_config::Modifiers {
                                logo: modifiers.logo,
                                ctrl: modifiers.ctrl,
                                alt: modifiers.alt,
                                shift: modifiers.shift,
                            };
                            // A bind matches the keysym the key produces
                            // right now first, then its layout-independent
                            // one (the unshifted symbol, from a Latin
                            // layout when the active one isn't): so
                            // `"Mod4+Shift", "2"` fires whatever Shift+2
                            // types on this layout ("at" on us, "quotedbl"
                            // on pt), and binds keep working on non-Latin
                            // layouts. Built-in shortcuts stay on the
                            // produced keysym only.
                            let action = cstate
                                .config
                                .find_bind(config_mods, keysym)
                                .or_else(|| {
                                    handle
                                        .raw_latin_sym_or_raw_current_sym()
                                        .filter(|raw| *raw != keysym)
                                        .and_then(|raw| cstate.config.find_bind(config_mods, raw))
                                })
                                .map(KeyAction::LuaBind)
                                .or_else(|| process_keyboard_shortcut(*modifiers, keysym))
                                .or_else(|| {
                                    cstate.overview_open().then(|| match keysym.raw() {
                                        xkb::KEY_Escape => KeyAction::OverviewDismiss,
                                        xkb::KEY_Return | xkb::KEY_KP_Enter => {
                                            KeyAction::OverviewActivate
                                        }
                                        xkb::KEY_Up => KeyAction::OverviewStep(-1),
                                        xkb::KEY_Down => KeyAction::OverviewStep(1),
                                        _ => KeyAction::None,
                                    })
                                });

                            if action.is_some() {
                                suppressed_keys.push(handle.raw_code());
                            }

                            action
                                .map(FilterResult::Intercept)
                                .unwrap_or(FilterResult::Forward)
                        } else {
                            FilterResult::Forward
                        }
                    } else {
                        let code = handle.raw_code();
                        let suppressed = suppressed_keys.contains(&code);
                        if suppressed {
                            suppressed_keys.retain(|k| *k != code);
                            FilterResult::Intercept(KeyAction::None)
                        } else {
                            FilterResult::Forward
                        }
                    }
                },
            )
            .unwrap_or(KeyAction::None);

        self.suppressed_keys = suppressed_keys;
        action
    }

    fn on_pointer_button<B: InputBackend>(&mut self, evt: B::PointerButtonEvent) {
        let serial = SCOUNTER.next_serial();
        let button = evt.button_code();

        let state = wl_pointer::ButtonState::from(evt.state());
        // spitfire screenshot's region selection takes the buttons: the left
        // one draws the rectangle, any other cancels.
        if self.selecting_region() {
            let pressed = state == wl_pointer::ButtonState::Pressed;
            if button == 0x110 {
                self.region_select_button(pressed);
            } else if pressed {
                self.region_select_finish(false);
            }
            return;
        }
        if self.overview_button(button, state == wl_pointer::ButtonState::Pressed) {
            return;
        }

        if wl_pointer::ButtonState::Pressed == state {
            self.update_keyboard_focus(self.pointer.current_location(), serial);
        };
        let pointer = self.pointer.clone();
        pointer.button(
            self,
            &ButtonEvent {
                button,
                state: state.try_into().unwrap(),
                serial,
                time: evt.time(),
            },
        );
        pointer.frame(self);
    }

    fn update_keyboard_focus(&mut self, location: Point<f64, Logical>, serial: Serial) {
        // While the session is locked, keyboard focus is pinned to the lock
        // surface (set once in the SessionLockHandler::new_surface — see
        // shell/mod.rs) and must never be stolen back by a click on
        // whatever's still mapped underneath it.
        if self.locked || self.overview_open() {
            return;
        }

        let keyboard = self.seat.get_keyboard().unwrap();
        let touch = self.seat.get_touch();
        let input_method = self.seat.input_method();
        // change the keyboard focus unless the pointer or keyboard is grabbed
        // We test for any matching surface type here but always use the root
        // (in case of a window the toplevel) surface for the focus.
        // So for example if a user clicks on a subsurface or popup the toplevel
        // will receive the keyboard focus. Directly assigning the focus to the
        // matching surface leads to issues with clients dismissing popups and
        // subsurface menus (for example firefox-wayland).
        // see here for a discussion about that issue:
        // https://gitlab.freedesktop.org/wayland/wayland/-/issues/294
        if !self.pointer.is_grabbed()
            && (!keyboard.is_grabbed() || input_method.keyboard_grabbed())
            && !touch.map(|touch| touch.is_grabbed()).unwrap_or(false)
        {
            let output = self.space.output_under(location).next().cloned();
            if let Some(output) = output.as_ref() {
                let output_geo = self.space.output_geometry(output).unwrap();
                // The overlay layer comes first, even over a fullscreen
                // window: it's drawn on top of it (see `output_elements`).
                let layers = layer_map_for_output(output);
                if let Some(layer) =
                    layers.layer_under(WlrLayer::Overlay, location - output_geo.loc.to_f64())
                {
                    if layer.can_receive_keyboard_focus() {
                        if let Some((_, _)) = layer.surface_under(
                            location
                                - output_geo.loc.to_f64()
                                - layers.layer_geometry(layer).unwrap().loc.to_f64(),
                            WindowSurfaceType::ALL,
                        ) {
                            let layer = layer.clone();
                            drop(layers);
                            keyboard.set_focus(self, Some(layer.into()), serial);
                            return;
                        }
                    }
                }
                drop(layers);

                if let Some(window) = output
                    .user_data()
                    .get::<FullscreenSurface>()
                    .and_then(|f| f.mapped_window(&self.space))
                {
                    if let Some((_, _)) = window
                        .surface_under(location - output_geo.loc.to_f64(), WindowSurfaceType::ALL)
                    {
                        #[cfg(feature = "xwayland")]
                        if let Some(surface) = window.0.x11_surface() {
                            self.xwm.as_mut().unwrap().raise_window(surface).unwrap();
                        }
                        keyboard.set_focus(self, Some(window.into()), serial);
                        return;
                    }
                }

                let layers = layer_map_for_output(output);
                if let Some(layer) =
                    layers.layer_under(WlrLayer::Top, location - output_geo.loc.to_f64())
                {
                    if layer.can_receive_keyboard_focus() {
                        if let Some((_, _)) = layer.surface_under(
                            location
                                - output_geo.loc.to_f64()
                                - layers.layer_geometry(layer).unwrap().loc.to_f64(),
                            WindowSurfaceType::ALL,
                        ) {
                            keyboard.set_focus(self, Some(layer.clone().into()), serial);
                            return;
                        }
                    }
                }
            }

            if let Some((window, _)) = self
                .space
                .element_under(location)
                .map(|(w, p)| (w.clone(), p))
            {
                self.space.raise_element(&window, true);
                #[cfg(feature = "xwayland")]
                if let Some(surface) = window.0.x11_surface() {
                    self.xwm.as_mut().unwrap().raise_window(surface).unwrap();
                }
                keyboard.set_focus(self, Some(window.into()), serial);
                return;
            }

            if let Some(output) = output.as_ref() {
                let output_geo = self.space.output_geometry(output).unwrap();
                let layers = layer_map_for_output(output);
                if let Some(layer) = layers
                    .layer_under(WlrLayer::Bottom, location - output_geo.loc.to_f64())
                    .or_else(|| {
                        layers.layer_under(WlrLayer::Background, location - output_geo.loc.to_f64())
                    })
                {
                    if layer.can_receive_keyboard_focus() {
                        if let Some((_, _)) = layer.surface_under(
                            location
                                - output_geo.loc.to_f64()
                                - layers.layer_geometry(layer).unwrap().loc.to_f64(),
                            WindowSurfaceType::ALL,
                        ) {
                            keyboard.set_focus(self, Some(layer.clone().into()), serial);
                        }
                    }
                }
            };
        }
    }

    /// Focus-follows-mouse: called on every pointer-motion event when
    /// `spitfire.focus_follows_mouse` is on. Unlike `update_keyboard_focus`
    /// (click/touch/tablet-tip), this never raises/restacks — sloppy focus
    /// only changes which window has keyboard focus; reordering stays
    /// click-only. Hovering empty space (gaps, wallpaper, a layer-surface
    /// like a bar) is a deliberate no-op — it leaves whatever was focused
    /// before untouched rather than focusing nothing.
    fn update_keyboard_focus_hover(&mut self, location: Point<f64, Logical>, serial: Serial) {
        if !self.config.focus_follows_mouse || self.locked || self.overview_open() {
            return;
        }

        let keyboard = self.seat.get_keyboard().unwrap();
        let touch = self.seat.get_touch();
        let input_method = self.seat.input_method();
        // Same grab guard as update_keyboard_focus above (inverted, since
        // this early-returns instead of gating one big block).
        if self.pointer.is_grabbed()
            || (keyboard.is_grabbed() && !input_method.keyboard_grabbed())
            || touch.map(|t| t.is_grabbed()).unwrap_or(false)
        {
            return;
        }

        let target = self
            .space
            .output_under(location)
            .next()
            .and_then(|output| {
                let output_geo = self.space.output_geometry(output)?;
                output
                    .user_data()
                    .get::<FullscreenSurface>()
                    .and_then(|f| f.mapped_window(&self.space))
                    .filter(|window| {
                        window
                            .surface_under(
                                location - output_geo.loc.to_f64(),
                                WindowSurfaceType::ALL,
                            )
                            .is_some()
                    })
            })
            .or_else(|| self.space.element_under(location).map(|(w, _)| w.clone()))
            .map(KeyboardFocusTarget::from);

        let Some(target) = target else {
            return;
        };
        if keyboard.current_focus().as_ref() != Some(&target) {
            keyboard.set_focus(self, Some(target), serial);
        }
    }

    pub fn surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(PointerFocusTarget, Point<f64, Logical>)> {
        // While the session is locked, the pointer can only ever land on
        // the lock surface — never on whatever's still mapped underneath
        // it. This is the single choke point every pointer handler
        // (motion, button, axis, gestures, ...) routes through, so this one
        // guard confines all of them at once. See also
        // `update_keyboard_focus`, which does the same for the keyboard.
        if self.locked {
            // The second element of the returned tuple is the surface's
            // *origin* in the same (global/output) coordinate space as
            // `pos` — every `PointerTarget` handler subtracts it from the
            // event location to get surface-local coordinates. Passing
            // `pos` itself here (as this used to) made that subtraction
            // always land on (0, 0), so every click/motion on the lock
            // surface was reported at its top-left corner regardless of
            // where the pointer actually was — enough to make a lock
            // screen impossible to unlock by clicking/typing into a field
            // that was never actually under the pointer. Use the output's
            // origin instead, matching where the fullscreen lock surface
            // is actually placed.
            let output = self
                .space
                .outputs()
                .find(|o| {
                    self.space
                        .output_geometry(o)
                        .is_some_and(|geo| geo.contains(pos.to_i32_floor()))
                })
                .or_else(|| self.space.outputs().next())
                .cloned()?;
            let output_loc = self
                .space
                .output_geometry(&output)
                .map(|geo| geo.loc)
                .unwrap_or_default();
            // The lock surface of the output under the pointer — each
            // output shows only its own.
            return crate::shell::lock_surface_for(&self.lock_surfaces, &output).map(
                |lock_surface| {
                    (
                        PointerFocusTarget::from(lock_surface.wl_surface().clone()),
                        output_loc.to_f64(),
                    )
                },
            );
        }

        if self.overview_open() {
            return None;
        }
        let output = self.space.outputs().find(|o| {
            let geometry = self.space.output_geometry(o).unwrap();
            geometry.contains(pos.to_i32_floor())
        })?;
        let output_geo = self.space.output_geometry(output).unwrap();
        let layers = layer_map_for_output(output);
        let fullscreen = output
            .user_data()
            .get::<FullscreenSurface>()
            .and_then(|f| f.mapped_window(&self.space));

        let mut under = None;
        // Over a fullscreen window, the overlay layer and X11
        // override-redirect windows are drawn on top of it (see
        // `output_elements`), so they get the pointer first.
        if fullscreen.is_some() {
            under = layers
                .layer_under(WlrLayer::Overlay, pos - output_geo.loc.to_f64())
                .and_then(|layer| {
                    let layer_loc = layers.layer_geometry(layer).unwrap().loc;
                    layer
                        .surface_under(
                            pos - output_geo.loc.to_f64() - layer_loc.to_f64(),
                            WindowSurfaceType::ALL,
                        )
                        .map(|(surface, loc)| {
                            (
                                PointerFocusTarget::from(surface),
                                loc + layer_loc + output_geo.loc,
                            )
                        })
                })
                .or_else(|| {
                    // Not `element_under`: the fullscreen window can sit
                    // above a menu in `Space`'s own stacking order (raised
                    // on focus after the menu mapped), and would win.
                    self.space
                        .elements()
                        .rev()
                        .filter(|window| window.is_override_redirect())
                        .find_map(|window| {
                            let loc = self.space.element_location(window)? - window.geometry().loc;
                            window
                                .surface_under(pos - loc.to_f64(), WindowSurfaceType::ALL)
                                .map(|(surface, surf_loc)| (surface, surf_loc + loc))
                        })
                });
        }
        if under.is_some() {
            // Found above, over the fullscreen window.
        } else if let Some((surface, loc)) = fullscreen
            .and_then(|w| w.surface_under(pos - output_geo.loc.to_f64(), WindowSurfaceType::ALL))
        {
            under = Some((surface, loc + output_geo.loc));
        } else if let Some(focus) = layers
            .layer_under(WlrLayer::Overlay, pos - output_geo.loc.to_f64())
            .or_else(|| layers.layer_under(WlrLayer::Top, pos - output_geo.loc.to_f64()))
            .and_then(|layer| {
                let layer_loc = layers.layer_geometry(layer).unwrap().loc;
                layer
                    .surface_under(
                        pos - output_geo.loc.to_f64() - layer_loc.to_f64(),
                        WindowSurfaceType::ALL,
                    )
                    .map(|(surface, loc)| {
                        (
                            PointerFocusTarget::from(surface),
                            loc + layer_loc + output_geo.loc,
                        )
                    })
            })
        {
            under = Some(focus)
        } else if let Some(focus) = self.space.element_under(pos).and_then(|(window, loc)| {
            window
                .surface_under(pos - loc.to_f64(), WindowSurfaceType::ALL)
                .map(|(surface, surf_loc)| (surface, surf_loc + loc))
        }) {
            under = Some(focus);
        } else if let Some(focus) = layers
            .layer_under(WlrLayer::Bottom, pos - output_geo.loc.to_f64())
            .or_else(|| layers.layer_under(WlrLayer::Background, pos - output_geo.loc.to_f64()))
            .and_then(|layer| {
                let layer_loc = layers.layer_geometry(layer).unwrap().loc;
                layer
                    .surface_under(
                        pos - output_geo.loc.to_f64() - layer_loc.to_f64(),
                        WindowSurfaceType::ALL,
                    )
                    .map(|(surface, loc)| {
                        (
                            PointerFocusTarget::from(surface),
                            loc + layer_loc + output_geo.loc,
                        )
                    })
            })
        {
            under = Some(focus)
        };
        under.map(|(s, l)| (s, l.to_f64()))
    }

    /// Runs the `spitfire.wheel` bind matching this axis event, if any,
    /// and returns which axes (`[vertical, horizontal]`) were consumed by
    /// one and so must not reach the client; the other axis still does.
    /// Only a real wheel counts, once per notch: `amount_v120` is in 120ths
    /// of a notch, which high-resolution wheels split over several events
    /// and a fast spin can pack several notches into one (240, 360…), each
    /// firing the bind once; touchpad (finger) or continuous scrolling
    /// would otherwise fire a bind dozens of times per swipe. Never while
    /// locked.
    fn run_wheel_bind<B: InputBackend>(&mut self, evt: &B::PointerAxisEvent) -> [bool; 2] {
        let mut consumed = [false; 2];
        if self.locked || !matches!(evt.source(), AxisSource::Wheel | AxisSource::WheelTilt) {
            return consumed;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return consumed;
        };
        let modifiers = keyboard.modifier_state();
        let mods = spitfire_config::Modifiers {
            logo: modifiers.logo,
            ctrl: modifiers.ctrl,
            alt: modifiers.alt,
            shift: modifiers.shift,
        };

        for (i, axis) in [Axis::Vertical, Axis::Horizontal].into_iter().enumerate() {
            let v120 = evt.amount_v120(axis).unwrap_or(0.0) as i32;
            if v120 == 0 {
                continue;
            }
            let direction = match (axis, v120 > 0) {
                (Axis::Vertical, false) => spitfire_config::WheelDirection::Up,
                (Axis::Vertical, true) => spitfire_config::WheelDirection::Down,
                (_, false) => spitfire_config::WheelDirection::Left,
                (_, true) => spitfire_config::WheelDirection::Right,
            };
            let Some(idx) = self.config.find_wheel(mods, direction) else {
                continue;
            };
            consumed[i] = true;
            let notch = &mut self.wheel_notch[i];
            if (*notch > 0) != (v120 > 0) {
                *notch = 0; // direction changed mid-notch
            }
            *notch += v120;
            let notches = notch.abs() / 120;
            *notch %= 120;
            for _ in 0..notches {
                match self.config.invoke_wheel(idx) {
                    Ok(commands) => {
                        for cmd in commands {
                            self.apply_config_command(cmd);
                        }
                    }
                    Err(err) => {
                        error!(%err, "Lua wheel callback raised an error");
                        break;
                    }
                }
            }
        }
        consumed
    }

    fn on_pointer_axis<B: InputBackend>(&mut self, evt: B::PointerAxisEvent) {
        if self.overview_open() {
            if let Some(amount) = evt.amount_v120(Axis::Vertical) {
                self.scroll_overview(amount, 120.0);
            } else if let Some(amount) = evt.amount(Axis::Vertical) {
                self.scroll_overview(amount, 45.0);
            }
            return;
        }

        let [vertical_consumed, horizontal_consumed] = self.run_wheel_bind::<B>(&evt);

        let horizontal_amount = evt.amount(input::Axis::Horizontal).unwrap_or_else(|| {
            evt.amount_v120(input::Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.
        });
        let vertical_amount = evt
            .amount(input::Axis::Vertical)
            .unwrap_or_else(|| evt.amount_v120(input::Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.);
        let horizontal_amount_discrete = evt.amount_v120(input::Axis::Horizontal);
        let vertical_amount_discrete = evt.amount_v120(input::Axis::Vertical);

        // Nothing left for the client once the `spitfire.wheel` binds took
        // every axis that moved: no empty axis frame.
        if (horizontal_consumed || horizontal_amount == 0.0)
            && (vertical_consumed || vertical_amount == 0.0)
            && (vertical_consumed || horizontal_consumed)
        {
            return;
        }

        {
            let mut frame = AxisFrame::new(evt.time()).source(evt.source());
            if horizontal_amount != 0.0 && !horizontal_consumed {
                frame = frame
                    .relative_direction(Axis::Horizontal, evt.relative_direction(Axis::Horizontal));
                frame = frame.value(Axis::Horizontal, horizontal_amount);
                if let Some(discrete) = horizontal_amount_discrete {
                    frame = frame.v120(Axis::Horizontal, discrete as i32);
                }
            }
            if vertical_amount != 0.0 && !vertical_consumed {
                frame = frame
                    .relative_direction(Axis::Vertical, evt.relative_direction(Axis::Vertical));
                frame = frame.value(Axis::Vertical, vertical_amount);
                if let Some(discrete) = vertical_amount_discrete {
                    frame = frame.v120(Axis::Vertical, discrete as i32);
                }
            }
            if evt.source() == AxisSource::Finger {
                if evt.amount(Axis::Horizontal) == Some(0.0) {
                    frame = frame.stop(Axis::Horizontal);
                }
                if evt.amount(Axis::Vertical) == Some(0.0) {
                    frame = frame.stop(Axis::Vertical);
                }
            }
            let pointer = self.pointer.clone();
            pointer.axis(self, frame);
            pointer.frame(self);
        }
    }
}

#[cfg(any(feature = "winit", feature = "x11"))]
impl<BackendData: Backend> SpitfireState<BackendData> {
    pub fn process_input_event_windowed<B: InputBackend>(
        &mut self,
        event: InputEvent<B>,
        output_name: &str,
    ) {
        self.notify_idle_activity();
        match event {
            InputEvent::Keyboard { event } => match self.keyboard_key_to_action::<B>(event) {
                KeyAction::ScaleUp => {
                    let output = self
                        .space
                        .outputs()
                        .find(|o| o.name() == output_name)
                        .unwrap()
                        .clone();

                    let current_scale = output.current_scale().fractional_scale();
                    let new_scale = current_scale + 0.25;
                    output.change_current_state(
                        None,
                        None,
                        Some(Scale::Fractional(new_scale)),
                        None,
                    );

                    crate::shell::fixup_positions(&mut self.space, self.pointer.current_location());
                    self.backend_data.reset_buffers(&output);
                }

                KeyAction::ScaleDown => {
                    let output = self
                        .space
                        .outputs()
                        .find(|o| o.name() == output_name)
                        .unwrap()
                        .clone();

                    let current_scale = output.current_scale().fractional_scale();
                    let new_scale = f64::max(1.0, current_scale - 0.25);
                    output.change_current_state(
                        None,
                        None,
                        Some(Scale::Fractional(new_scale)),
                        None,
                    );

                    crate::shell::fixup_positions(&mut self.space, self.pointer.current_location());
                    self.backend_data.reset_buffers(&output);
                }

                KeyAction::RotateOutput => {
                    let output = self
                        .space
                        .outputs()
                        .find(|o| o.name() == output_name)
                        .unwrap()
                        .clone();

                    let current_transform = output.current_transform();
                    let new_transform = match current_transform {
                        Transform::Normal => Transform::_90,
                        Transform::_90 => Transform::_180,
                        Transform::_180 => Transform::_270,
                        Transform::_270 => Transform::Flipped,
                        Transform::Flipped => Transform::Flipped90,
                        Transform::Flipped90 => Transform::Flipped180,
                        Transform::Flipped180 => Transform::Flipped270,
                        Transform::Flipped270 => Transform::Normal,
                    };
                    tracing::info!(?current_transform, ?new_transform, output = ?output.name(), "changing output transform");
                    output.change_current_state(None, Some(new_transform), None, None);
                    crate::shell::fixup_positions(&mut self.space, self.pointer.current_location());
                    self.backend_data.reset_buffers(&output);
                }

                action => match action {
                    KeyAction::None
                    | KeyAction::Quit
                    | KeyAction::OverviewDismiss
                    | KeyAction::OverviewActivate
                    | KeyAction::OverviewStep(_)
                    | KeyAction::RegionSelectFinish(_)
                    | KeyAction::ConfirmQuit(_)
                    | KeyAction::CloseHotkeys
                    | KeyAction::TogglePreview
                    | KeyAction::ToggleDecorations
                    | KeyAction::LuaBind(_) => self.process_common_key_action(action),

                    _ => tracing::warn!(
                        ?action,
                        output_name,
                        "Key action unsupported on on output backend.",
                    ),
                },
            },

            InputEvent::PointerMotionAbsolute { event } => {
                let output = self
                    .space
                    .outputs()
                    .find(|o| o.name() == output_name)
                    .unwrap()
                    .clone();
                self.on_pointer_move_absolute_windowed::<B>(event, &output)
            }
            InputEvent::PointerButton { event } => self.on_pointer_button::<B>(event),
            InputEvent::PointerAxis { event } => self.on_pointer_axis::<B>(event),
            _ => (), // other events are not handled in spitfire (yet)
        }
    }

    fn on_pointer_move_absolute_windowed<B: InputBackend>(
        &mut self,
        evt: B::PointerMotionAbsoluteEvent,
        output: &Output,
    ) {
        let output_geo = self.space.output_geometry(output).unwrap();

        let pos = evt.position_transformed(output_geo.size) + output_geo.loc.to_f64();
        if self.selecting_region() {
            self.region_select_motion(pos);
        }
        let serial = SCOUNTER.next_serial();

        self.update_keyboard_focus_hover(pos, serial);
        let pointer = self.pointer.clone();
        let under = self.surface_under(pos);
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pos,
                serial,
                time: evt.time(),
            },
        );
        pointer.frame(self);
    }
}

// Not windowed-specific (VT-switch key release, called from udev.rs on
// session/VT loss) — kept out of the `winit`/`x11`-gated impl block above,
// which only actually needs its `winit`/`x11` cfg for the two windowed-only
// methods next to it.
impl<BackendData: Backend> SpitfireState<BackendData> {
    pub fn release_all_keys(&mut self) {
        let keyboard = self.seat.get_keyboard().unwrap();
        for keycode in keyboard.pressed_keys() {
            keyboard.input(
                self,
                keycode,
                KeyState::Released,
                SCOUNTER.next_serial(),
                InputTime::now(),
                |_, _, _| FilterResult::Forward::<bool>,
            );
        }
    }
}

#[cfg(feature = "udev")]
impl SpitfireState<UdevData> {
    pub fn process_input_event<B: InputBackend>(
        &mut self,
        dh: &DisplayHandle,
        event: InputEvent<B>,
    ) {
        self.notify_idle_activity();
        match event {
            InputEvent::Keyboard { event, .. } => match self.keyboard_key_to_action::<B>(event) {
                #[cfg(feature = "udev")]
                KeyAction::VtSwitch(vt) => {
                    info!(to = vt, "Trying to switch vt");
                    if let Err(err) = self.backend_data.session.change_vt(vt) {
                        error!(vt, "Error switching vt: {}", err);
                    }
                }
                KeyAction::Screen(num) => {
                    let geometry = self
                        .space
                        .outputs()
                        .nth(num)
                        .map(|o| self.space.output_geometry(o).unwrap());

                    if let Some(geometry) = geometry {
                        let x = geometry.loc.x as f64 + geometry.size.w as f64 / 2.0;
                        let y = geometry.size.h as f64 / 2.0;
                        let location = (x, y).into();
                        let pointer = self.pointer.clone();
                        let under = self.surface_under(location);
                        pointer.motion(
                            self,
                            under,
                            &MotionEvent {
                                location,
                                serial: SCOUNTER.next_serial(),
                                time: InputTime::now(),
                            },
                        );
                        pointer.frame(self);
                    }
                }
                KeyAction::ScaleUp => {
                    let pos = self.pointer.current_location().to_i32_round();
                    let output = self
                        .space
                        .outputs()
                        .find(|o| self.space.output_geometry(o).unwrap().contains(pos))
                        .cloned();

                    if let Some(output) = output {
                        let (output_location, scale) = (
                            self.space.output_geometry(&output).unwrap().loc,
                            output.current_scale().fractional_scale(),
                        );
                        let new_scale = scale + 0.25;
                        output.change_current_state(
                            None,
                            None,
                            Some(Scale::Fractional(new_scale)),
                            None,
                        );

                        let rescale = scale / new_scale;
                        let output_location = output_location.to_f64();
                        let mut pointer_output_location =
                            self.pointer.current_location() - output_location;
                        pointer_output_location.x *= rescale;
                        pointer_output_location.y *= rescale;
                        let pointer_location = output_location + pointer_output_location;

                        crate::shell::fixup_positions(&mut self.space, pointer_location);
                        let pointer = self.pointer.clone();
                        let under = self.surface_under(pointer_location);
                        pointer.motion(
                            self,
                            under,
                            &MotionEvent {
                                location: pointer_location,
                                serial: SCOUNTER.next_serial(),
                                time: InputTime::now(),
                            },
                        );
                        pointer.frame(self);
                        self.backend_data.reset_buffers(&output);
                    }
                }
                KeyAction::ScaleDown => {
                    let pos = self.pointer.current_location().to_i32_round();
                    let output = self
                        .space
                        .outputs()
                        .find(|o| self.space.output_geometry(o).unwrap().contains(pos))
                        .cloned();

                    if let Some(output) = output {
                        let (output_location, scale) = (
                            self.space.output_geometry(&output).unwrap().loc,
                            output.current_scale().fractional_scale(),
                        );
                        let new_scale = f64::max(1.0, scale - 0.25);
                        output.change_current_state(
                            None,
                            None,
                            Some(Scale::Fractional(new_scale)),
                            None,
                        );

                        let rescale = scale / new_scale;
                        let output_location = output_location.to_f64();
                        let mut pointer_output_location =
                            self.pointer.current_location() - output_location;
                        pointer_output_location.x *= rescale;
                        pointer_output_location.y *= rescale;
                        let pointer_location = output_location + pointer_output_location;

                        crate::shell::fixup_positions(&mut self.space, pointer_location);
                        let pointer = self.pointer.clone();
                        let under = self.surface_under(pointer_location);
                        pointer.motion(
                            self,
                            under,
                            &MotionEvent {
                                location: pointer_location,
                                serial: SCOUNTER.next_serial(),
                                time: InputTime::now(),
                            },
                        );
                        pointer.frame(self);
                        self.backend_data.reset_buffers(&output);
                    }
                }
                KeyAction::RotateOutput => {
                    let pos = self.pointer.current_location().to_i32_round();
                    let output = self
                        .space
                        .outputs()
                        .find(|o| self.space.output_geometry(o).unwrap().contains(pos))
                        .cloned();

                    if let Some(output) = output {
                        let current_transform = output.current_transform();
                        let new_transform = match current_transform {
                            Transform::Normal => Transform::_90,
                            Transform::_90 => Transform::_180,
                            Transform::_180 => Transform::_270,
                            Transform::_270 => Transform::Flipped,
                            Transform::Flipped => Transform::Flipped90,
                            Transform::Flipped90 => Transform::Flipped180,
                            Transform::Flipped180 => Transform::Flipped270,
                            Transform::Flipped270 => Transform::Normal,
                        };
                        output.change_current_state(None, Some(new_transform), None, None);
                        crate::shell::fixup_positions(
                            &mut self.space,
                            self.pointer.current_location(),
                        );
                        self.backend_data.reset_buffers(&output);
                    }
                }
                KeyAction::ToggleTint => {
                    let mut debug_flags = self.backend_data.debug_flags();
                    debug_flags.toggle(DebugFlags::TINT);
                    self.backend_data.set_debug_flags(debug_flags);
                }

                action => match action {
                    KeyAction::None
                    | KeyAction::Quit
                    | KeyAction::OverviewDismiss
                    | KeyAction::OverviewActivate
                    | KeyAction::OverviewStep(_)
                    | KeyAction::RegionSelectFinish(_)
                    | KeyAction::ConfirmQuit(_)
                    | KeyAction::CloseHotkeys
                    | KeyAction::TogglePreview
                    | KeyAction::ToggleDecorations
                    | KeyAction::LuaBind(_) => self.process_common_key_action(action),

                    // Same non-fatal fallback as process_input_event_windowed
                    // for this arm: anything genuinely unhandled here is a
                    // missing feature, not a reason to crash the whole
                    // session — this is the real DRM/KMS backend, unlike
                    // the nested --winit one, so a `unreachable!()` here
                    // previously took the entire compositor down over a
                    // single stray keybind (spitfire.bind and its
                    // KeyAction::LuaBind didn't exist yet when this match
                    // was written, inherited from anvil).
                    _ => tracing::warn!(?action, "Key action unsupported on this backend."),
                },
            },
            InputEvent::PointerMotion { event, .. } => self.on_pointer_move::<B>(dh, event),
            InputEvent::PointerMotionAbsolute { event, .. } => {
                self.on_pointer_move_absolute::<B>(dh, event)
            }
            InputEvent::PointerButton { event, .. } => self.on_pointer_button::<B>(event),
            InputEvent::PointerAxis { event, .. } => self.on_pointer_axis::<B>(event),
            InputEvent::TabletToolAxis { event, .. } => self.on_tablet_tool_axis::<B>(event),
            InputEvent::TabletToolProximity { event, .. } => {
                self.on_tablet_tool_proximity::<B>(dh, event)
            }
            InputEvent::TabletToolTip { event, .. } => self.on_tablet_tool_tip::<B>(event),
            InputEvent::TabletToolButton { event, .. } => self.on_tablet_button::<B>(event),
            InputEvent::GestureSwipeBegin { event, .. } => self.on_gesture_swipe_begin::<B>(event),
            InputEvent::GestureSwipeUpdate { event, .. } => {
                self.on_gesture_swipe_update::<B>(event)
            }
            InputEvent::GestureSwipeEnd { event, .. } => self.on_gesture_swipe_end::<B>(event),
            InputEvent::GesturePinchBegin { event, .. } => self.on_gesture_pinch_begin::<B>(event),
            InputEvent::GesturePinchUpdate { event, .. } => {
                self.on_gesture_pinch_update::<B>(event)
            }
            InputEvent::GesturePinchEnd { event, .. } => self.on_gesture_pinch_end::<B>(event),
            InputEvent::GestureHoldBegin { event, .. } => self.on_gesture_hold_begin::<B>(event),
            InputEvent::GestureHoldEnd { event, .. } => self.on_gesture_hold_end::<B>(event),

            InputEvent::TouchDown { event } => self.on_touch_down::<B>(event),
            InputEvent::TouchUp { event } => self.on_touch_up::<B>(event),
            InputEvent::TouchMotion { event } => self.on_touch_motion::<B>(event),
            InputEvent::TouchFrame { event } => self.on_touch_frame::<B>(event),
            InputEvent::TouchCancel { event } => self.on_touch_cancel::<B>(event),

            InputEvent::DeviceAdded { device } => {
                if device.has_capability(DeviceCapability::TabletTool) {
                    self.seat
                        .tablet_seat()
                        .add_wp_tablet(dh, &TabletDescriptor::from(&device));
                }
                if device.has_capability(DeviceCapability::Touch) && self.seat.get_touch().is_none()
                {
                    self.seat.add_touch();
                }
            }
            InputEvent::DeviceRemoved { device }
                if device.has_capability(DeviceCapability::TabletTool) =>
            {
                let tablet_seat = self.seat.tablet_seat();

                tablet_seat.remove_tablet(&TabletDescriptor::from(&device));

                // If there are no tablets in seat we can remove all tools
                if tablet_seat.count_tablets() == 0 {
                    tablet_seat.clear_tools();
                }
            }
            _ => {
                // other events are not handled in spitfire (yet)
            }
        }
    }

    fn on_pointer_move<B: InputBackend>(
        &mut self,
        _dh: &DisplayHandle,
        evt: B::PointerMotionEvent,
    ) {
        let mut pointer_location = self.pointer.current_location();
        let serial = SCOUNTER.next_serial();

        let pointer = self.pointer.clone();
        let under = self.surface_under(pointer_location);

        let mut pointer_locked = false;
        let mut pointer_confined = false;
        let mut confine_region = None;
        if let Some((surface, surface_loc)) = under
            .as_ref()
            .and_then(|(target, l)| Some((target.wl_surface()?, l)))
        {
            with_pointer_constraint(&surface, &pointer, |constraint| match constraint {
                Some(constraint) if constraint.is_active() => {
                    // Constraint does not apply if not within region
                    if !constraint.region().is_none_or(|x| {
                        x.contains((pointer_location - *surface_loc).to_i32_floor())
                    }) {
                        return;
                    }
                    match &*constraint {
                        PointerConstraint::Locked(_locked) => {
                            pointer_locked = true;
                        }
                        PointerConstraint::Confined(confine) => {
                            pointer_confined = true;
                            confine_region = confine.region().cloned();
                        }
                    }
                }
                _ => {}
            });
        }

        pointer.relative_motion(
            self,
            under.clone(),
            &RelativeMotionEvent {
                delta: evt.delta(),
                delta_unaccel: evt.delta_unaccel(),
                time: evt.time(),
            },
        );

        // If pointer is locked, only emit relative motion
        if pointer_locked {
            pointer.frame(self);
            return;
        }

        pointer_location += evt.delta();

        // clamp to screen limits
        // this event is never generated by winit
        pointer_location = self.clamp_coords(pointer_location);
        if self.selecting_region() {
            self.region_select_motion(pointer_location);
        }

        let new_under = self.surface_under(pointer_location);

        // If confined, don't move pointer if it would go outside surface or region
        if pointer_confined {
            if let Some((surface, surface_loc)) = &under {
                if new_under.as_ref().and_then(|(under, _)| under.wl_surface())
                    != surface.wl_surface()
                {
                    pointer.frame(self);
                    return;
                }
                if let Some(region) = confine_region {
                    if !region.contains((pointer_location - *surface_loc).to_i32_floor()) {
                        pointer.frame(self);
                        return;
                    }
                }
            }
        }

        self.update_keyboard_focus_hover(pointer_location, serial);
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pointer_location,
                serial,
                time: evt.time(),
            },
        );
        pointer.frame(self);

        // If pointer is now in a constraint region, activate it
        // TODO Anywhere else pointer is moved needs to do this
        if let Some((under, surface_location)) =
            new_under.and_then(|(target, loc)| Some((target.wl_surface()?.into_owned(), loc)))
        {
            with_pointer_constraint(&under, &pointer, |constraint| match constraint {
                Some(constraint) if !constraint.is_active() => {
                    let point = (pointer_location - surface_location).to_i32_round();
                    if constraint
                        .region()
                        .is_none_or(|region| region.contains(point))
                    {
                        constraint.activate();
                    }
                }
                _ => {}
            });
        }
    }

    fn on_pointer_move_absolute<B: InputBackend>(
        &mut self,
        _dh: &DisplayHandle,
        evt: B::PointerMotionAbsoluteEvent,
    ) {
        let serial = SCOUNTER.next_serial();

        let max_x = self.space.outputs().fold(0, |acc, o| {
            acc + self.space.output_geometry(o).unwrap().size.w
        });

        let max_h_output = self
            .space
            .outputs()
            .max_by_key(|o| self.space.output_geometry(o).unwrap().size.h)
            .unwrap();

        let max_y = self.space.output_geometry(max_h_output).unwrap().size.h;

        let mut pointer_location = (evt.x_transformed(max_x), evt.y_transformed(max_y)).into();

        // clamp to screen limits
        pointer_location = self.clamp_coords(pointer_location);
        if self.selecting_region() {
            self.region_select_motion(pointer_location);
        }

        self.update_keyboard_focus_hover(pointer_location, serial);
        let pointer = self.pointer.clone();
        let under = self.surface_under(pointer_location);

        pointer.motion(
            self,
            under,
            &MotionEvent {
                location: pointer_location,
                serial,
                time: evt.time(),
            },
        );
        pointer.frame(self);
    }

    fn on_tablet_tool_axis<B: InputBackend>(&mut self, evt: B::TabletToolAxisEvent) {
        let tablet_seat = self.seat.tablet_seat();

        if let Some(pointer_location) = self.touch_location_transformed(&evt) {
            let pointer = self.pointer.clone();
            let under = self.surface_under(pointer_location);
            let tool = tablet_seat.get_tool(&evt.tool());
            let time = InputTime::now();

            pointer.motion(
                self,
                under.clone(),
                &MotionEvent {
                    location: pointer_location,
                    serial: SCOUNTER.next_serial(),
                    time,
                },
            );

            if let Some(tool) = tool {
                let frame = tablet::tool::AxisFrame {
                    pressure: evt.pressure_has_changed().then(|| evt.pressure()),
                    distance: evt.distance_has_changed().then(|| evt.distance()),
                    tilt: evt.tilt_has_changed().then(|| evt.tilt()),
                    rotation: evt.rotation_has_changed().then(|| evt.rotation()),
                    slider: evt.slider_has_changed().then(|| evt.slider_position()),
                    wheel: evt
                        .wheel_has_changed()
                        .then(|| (evt.wheel_delta(), evt.wheel_delta_discrete())),
                };

                tool.axis(self, frame);

                tool.motion(
                    self,
                    under,
                    &tablet::tool::MotionEvent {
                        location: pointer_location,
                        serial: SCOUNTER.next_serial(),
                        time,
                    },
                );

                tool.frame(self, time);
            }

            pointer.frame(self);
        }
    }

    fn on_tablet_tool_proximity<B: InputBackend>(
        &mut self,
        dh: &DisplayHandle,
        evt: B::TabletToolProximityEvent,
    ) {
        let tablet_seat = self.seat.tablet_seat();

        if let Some(pointer_location) = self.touch_location_transformed(&evt) {
            let tool = evt.tool();

            let pointer = self.pointer.clone();
            let under = self.surface_under(pointer_location);
            let tablet = tablet_seat.get_tablet(&TabletDescriptor::from(&evt.device()));
            let tool = tablet_seat
                .get_tool(&tool)
                .unwrap_or_else(|| tablet_seat.add_wp_tool(self, dh, &tool));

            pointer.motion(
                self,
                under.clone(),
                &MotionEvent {
                    location: pointer_location,
                    serial: SCOUNTER.next_serial(),
                    time: evt.time(),
                },
            );
            pointer.frame(self);

            if let Some(tablet) = tablet {
                let frame = tablet::tool::AxisFrame {
                    pressure: evt.pressure_has_changed().then(|| evt.pressure()),
                    distance: evt.distance_has_changed().then(|| evt.distance()),
                    tilt: evt.tilt_has_changed().then(|| evt.tilt()),
                    rotation: evt.rotation_has_changed().then(|| evt.rotation()),
                    slider: evt.slider_has_changed().then(|| evt.slider_position()),
                    wheel: evt
                        .wheel_has_changed()
                        .then(|| (evt.wheel_delta(), evt.wheel_delta_discrete())),
                };

                match evt.state() {
                    ProximityState::In => {
                        tool.proximity_in(
                            self,
                            under,
                            tablet,
                            &tablet::tool::ProximityInEvent {
                                location: pointer_location,
                                axis: Some(frame),
                                serial: SCOUNTER.next_serial(),
                                time: evt.time(),
                            },
                        );
                    }
                    ProximityState::Out => {
                        tool.proximity_out(
                            self,
                            &tablet::tool::ProximityOutEvent {
                                serial: SCOUNTER.next_serial(),
                                time: evt.time(),
                            },
                        );
                    }
                }

                // Doing this in an idle handler would allow other events (e.g. buttons) to be
                // sent as part of the same frame, which is closer to what the protocol
                // expect, and let well behaved clients accumulate events.
                tool.frame(self, evt.time());
            }
        }
    }

    fn on_tablet_tool_tip<B: InputBackend>(&mut self, evt: B::TabletToolTipEvent) {
        let tool = self.seat.tablet_seat().get_tool(&evt.tool());

        if let Some(tool) = tool {
            let serial = SCOUNTER.next_serial();

            match evt.tip_state() {
                TabletToolTipState::Down => {
                    tool.down(
                        self,
                        &tablet::tool::DownEvent {
                            serial,
                            time: evt.time(),
                        },
                    );

                    // change the keyboard focus
                    self.update_keyboard_focus(self.pointer.current_location(), serial);
                }
                TabletToolTipState::Up => {
                    tool.up(
                        self,
                        &tablet::tool::UpEvent {
                            serial,
                            time: evt.time(),
                        },
                    );
                }
            }

            tool.frame(self, evt.time());
        }
    }

    fn on_tablet_button<B: InputBackend>(&mut self, evt: B::TabletToolButtonEvent) {
        let tool = self.seat.tablet_seat().get_tool(&evt.tool());

        if let Some(tool) = tool {
            tool.button(
                self,
                &tablet::tool::ButtonEvent {
                    serial: SCOUNTER.next_serial(),
                    button: evt.button(),
                    state: evt.button_state(),
                    time: evt.time(),
                },
            );

            tool.frame(self, evt.time());
        }
    }

    /// Decides, once and for all for this whole swipe, whether it's a
    /// `spitfire.gesture` (never forwarded to the focused client) or an
    /// ordinary touchpad swipe (forwarded via `zwp_pointer_gestures`
    /// exactly as before `spitfire.gesture` existed) — see
    /// `PendingGesture`'s own doc comment for why that decision has to be
    /// made here, at `fingers`-only granularity, rather than waiting until
    /// a direction is known.
    fn on_gesture_swipe_begin<B: InputBackend>(&mut self, evt: B::GestureSwipeBeginEvent) {
        let fingers = evt.fingers();
        // While locked no `spitfire.gesture` may run (it could switch
        // workspaces, close windows or spawn things behind the lock
        // screen), so the swipe is forwarded like any other — to the lock
        // surface, the only thing `surface_under` returns then.
        let intercepted = !self.locked && self.config.has_gesture_for_fingers(fingers);
        self.pending_gesture = Some(crate::state::PendingGesture {
            fingers,
            dx: 0.0,
            dy: 0.0,
            intercepted,
        });
        if intercepted {
            return;
        }
        let serial = SCOUNTER.next_serial();
        let pointer = self.pointer.clone();
        pointer.gesture_swipe_begin(
            self,
            &GestureSwipeBeginEvent {
                serial,
                time: evt.time(),
                fingers,
            },
        );
    }

    fn on_gesture_swipe_update<B: InputBackend>(&mut self, evt: B::GestureSwipeUpdateEvent) {
        if let Some(pending) = self.pending_gesture.as_mut() {
            if pending.intercepted {
                // Accumulated silently — this sequence was never forwarded
                // to begin with, so there's no client-facing update to send
                // either. See `GestureDirection::classify`, used once this
                // total is known at `on_gesture_swipe_end`.
                pending.dx += evt.delta_x();
                pending.dy += evt.delta_y();
                return;
            }
        }
        let pointer = self.pointer.clone();
        pointer.gesture_swipe_update(
            self,
            &GestureSwipeUpdateEvent {
                time: evt.time(),
                delta: evt.delta(),
            },
        );
    }

    fn on_gesture_swipe_end<B: InputBackend>(&mut self, evt: B::GestureSwipeEndEvent) {
        if let Some(pending) = self.pending_gesture.take() {
            if pending.intercepted {
                // A cancelled swipe (e.g. a finger lifted mid-gesture)
                // fires nothing — same as a swipe whose finger count
                // matched some `spitfire.gesture` but whose eventual
                // direction matched none: a shrug, not an error. Nor
                // does one that began before the session locked.
                if !evt.cancelled() && !self.locked {
                    let direction =
                        spitfire_config::GestureDirection::classify(pending.dx, pending.dy);
                    if let Some(idx) = self.config.find_gesture(pending.fingers, direction) {
                        match self.config.invoke_gesture(idx) {
                            Ok(commands) => {
                                for cmd in commands {
                                    self.apply_config_command(cmd);
                                }
                            }
                            Err(err) => error!(%err, "Lua gesture callback raised an error"),
                        }
                    }
                }
                return;
            }
        }
        let serial = SCOUNTER.next_serial();
        let pointer = self.pointer.clone();
        pointer.gesture_swipe_end(
            self,
            &GestureSwipeEndEvent {
                serial,
                time: evt.time(),
                cancelled: evt.cancelled(),
            },
        );
    }

    fn on_gesture_pinch_begin<B: InputBackend>(&mut self, evt: B::GesturePinchBeginEvent) {
        let serial = SCOUNTER.next_serial();
        let pointer = self.pointer.clone();
        pointer.gesture_pinch_begin(
            self,
            &GesturePinchBeginEvent {
                serial,
                time: evt.time(),
                fingers: evt.fingers(),
            },
        );
    }

    fn on_gesture_pinch_update<B: InputBackend>(&mut self, evt: B::GesturePinchUpdateEvent) {
        let pointer = self.pointer.clone();
        pointer.gesture_pinch_update(
            self,
            &GesturePinchUpdateEvent {
                time: evt.time(),
                delta: evt.delta(),
                scale: evt.scale(),
                rotation: evt.rotation(),
            },
        );
    }

    fn on_gesture_pinch_end<B: InputBackend>(&mut self, evt: B::GesturePinchEndEvent) {
        let serial = SCOUNTER.next_serial();
        let pointer = self.pointer.clone();
        pointer.gesture_pinch_end(
            self,
            &GesturePinchEndEvent {
                serial,
                time: evt.time(),
                cancelled: evt.cancelled(),
            },
        );
    }

    fn on_gesture_hold_begin<B: InputBackend>(&mut self, evt: B::GestureHoldBeginEvent) {
        let serial = SCOUNTER.next_serial();
        let pointer = self.pointer.clone();
        pointer.gesture_hold_begin(
            self,
            &GestureHoldBeginEvent {
                serial,
                time: evt.time(),
                fingers: evt.fingers(),
            },
        );
    }

    fn on_gesture_hold_end<B: InputBackend>(&mut self, evt: B::GestureHoldEndEvent) {
        let serial = SCOUNTER.next_serial();
        let pointer = self.pointer.clone();
        pointer.gesture_hold_end(
            self,
            &GestureHoldEndEvent {
                serial,
                time: evt.time(),
                cancelled: evt.cancelled(),
            },
        );
    }

    fn touch_location_transformed<B: InputBackend, E: AbsolutePositionEvent<B>>(
        &self,
        evt: &E,
    ) -> Option<Point<f64, Logical>> {
        let output = self
            .space
            .outputs()
            .find(|output| output.name().starts_with("eDP"))
            .or_else(|| self.space.outputs().next());

        let output = output?;
        let output_geometry = self.space.output_geometry(output)?;

        let transform = output.current_transform();
        let size = transform.invert().transform_size(output_geometry.size);
        Some(
            transform.transform_point_in(evt.position_transformed(size), &size.to_f64())
                + output_geometry.loc.to_f64(),
        )
    }

    fn on_touch_down<B: InputBackend>(&mut self, evt: B::TouchDownEvent) {
        let Some(handle) = self.seat.get_touch() else {
            return;
        };

        let Some(touch_location) = self.touch_location_transformed(&evt) else {
            return;
        };

        let serial = SCOUNTER.next_serial();
        self.update_keyboard_focus(touch_location, serial);

        let under = self.surface_under(touch_location);
        handle.down(
            self,
            under,
            &DownEvent {
                slot: evt.slot(),
                location: touch_location,
                serial,
                time: evt.time(),
            },
        );
    }
    fn on_touch_up<B: InputBackend>(&mut self, evt: B::TouchUpEvent) {
        let Some(handle) = self.seat.get_touch() else {
            return;
        };
        let serial = SCOUNTER.next_serial();
        handle.up(
            self,
            &UpEvent {
                slot: evt.slot(),
                serial,
                time: evt.time(),
            },
        )
    }
    fn on_touch_motion<B: InputBackend>(&mut self, evt: B::TouchMotionEvent) {
        let Some(handle) = self.seat.get_touch() else {
            return;
        };
        let Some(touch_location) = self.touch_location_transformed(&evt) else {
            return;
        };

        let under = self.surface_under(touch_location);
        handle.motion(
            self,
            under,
            &smithay::input::touch::MotionEvent {
                slot: evt.slot(),
                location: touch_location,
                time: evt.time(),
            },
        );
    }
    fn on_touch_frame<B: InputBackend>(&mut self, _evt: B::TouchFrameEvent) {
        let Some(handle) = self.seat.get_touch() else {
            return;
        };
        handle.frame(self);
    }
    fn on_touch_cancel<B: InputBackend>(&mut self, _evt: B::TouchCancelEvent) {
        let Some(handle) = self.seat.get_touch() else {
            return;
        };
        handle.cancel(self);
    }

    /// Keeps the pointer on an output: onto the nearest one if it left
    /// them all, just short of the right and bottom edges (outputs are
    /// half-open rectangles), whatever the monitor layout. See
    /// `crate::outputs::clamp_to_outputs`.
    fn clamp_coords(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        self.clamp_to_outputs(pos)
    }
}

/// Possible results of a keyboard action
#[allow(dead_code)] // some of these are only read if udev is enabled
#[derive(Debug)]
enum KeyAction {
    /// Quit the compositor
    Quit,
    /// Trigger a vt-switch
    VtSwitch(i32),
    /// Switch the current screen
    Screen(usize),
    ScaleUp,
    ScaleDown,
    TogglePreview,
    OverviewDismiss,
    OverviewActivate,
    OverviewStep(isize),
    /// spitfire screenshot's region selection: Enter takes it, Escape
    /// cancels.
    RegionSelectFinish(bool),
    /// The quit confirmation: Enter (`true`) or Escape (`false`).
    ConfirmQuit(bool),
    /// Any key while the hotkey overlay is up closes it.
    CloseHotkeys,
    RotateOutput,
    ToggleTint,
    ToggleDecorations,
    /// A `spitfire.bind(...)` from the Lua config matched — `usize` is its
    /// index in `Config`'s bind list (see `Config::find_bind`).
    LuaBind(usize),
    /// Do nothing more
    None,
}

fn process_keyboard_shortcut(modifiers: ModifiersState, keysym: Keysym) -> Option<KeyAction> {
    // No hardcoded quit shortcut here (anvil's own demo keybinds had
    // ctrl+alt+backspace and logo+q) — quit is entirely config-driven
    // (spitfire.quit(), see examples/config.lua's Mod4+Shift+q), same
    // "no built-in defaults" rule as the terminal bind. A silent, always-on
    // logo+q was a real surprise: it fired even though nothing in
    // config.lua bound that combo, ending the whole session.
    if (xkb::KEY_XF86Switch_VT_1..=xkb::KEY_XF86Switch_VT_12).contains(&keysym.raw()) {
        // VTSwitch
        Some(KeyAction::VtSwitch(
            (keysym.raw() - xkb::KEY_XF86Switch_VT_1 + 1) as i32,
        ))
    } else if modifiers.logo && (xkb::KEY_1..=xkb::KEY_9).contains(&keysym.raw()) {
        Some(KeyAction::Screen((keysym.raw() - xkb::KEY_1) as usize))
    } else if modifiers.logo && modifiers.shift && keysym == Keysym::M {
        Some(KeyAction::ScaleDown)
    } else if modifiers.logo && modifiers.shift && keysym == Keysym::P {
        Some(KeyAction::ScaleUp)
    } else if modifiers.logo && modifiers.shift && keysym == Keysym::W {
        Some(KeyAction::TogglePreview)
    } else if modifiers.logo && modifiers.shift && keysym == Keysym::R {
        Some(KeyAction::RotateOutput)
    } else if modifiers.logo && modifiers.shift && keysym == Keysym::T {
        Some(KeyAction::ToggleTint)
    } else if modifiers.logo && modifiers.shift && keysym == Keysym::D {
        Some(KeyAction::ToggleDecorations)
    } else {
        None
    }
}

/// zwp_virtual_keyboard_v1 (wtype and the like): smithay hands its events
/// over like a regular keyboard's, so they go through the same bindings.
/// Actions that only make sense for real hardware (VT switch, output scale
/// and rotation) are ignored.
impl<BackendData: Backend> smithay::wayland::virtual_keyboard::VirtualKeyboardHandler
    for SpitfireState<BackendData>
{
    fn process_virtual_keyboard_event(
        &mut self,
        event: InputEvent<smithay::wayland::virtual_keyboard::VirtualKeyboardBackend>,
    ) {
        use smithay::wayland::virtual_keyboard::{
            VirtualKeyboardBackend, VirtualKeyboardSpecialEvent,
        };

        let keyboard = self.seat.get_keyboard().unwrap();
        match event {
            // The device's keycodes only mean anything under its own keymap.
            InputEvent::DeviceAdded { device }
            | InputEvent::Special(VirtualKeyboardSpecialEvent::KeymapChanged { device }) => {
                let Some(keymap) = device.keymap() else {
                    return;
                };
                if let Err(err) = keyboard.set_keymap_from_keymap_file(self, keymap) {
                    warn!(?err, "Failed to apply virtual keyboard keymap");
                }
            }
            InputEvent::Keyboard { event } => {
                match self.keyboard_key_to_action::<VirtualKeyboardBackend>(event) {
                    action @ (KeyAction::None
                    | KeyAction::Quit
                    | KeyAction::OverviewDismiss
                    | KeyAction::OverviewActivate
                    | KeyAction::OverviewStep(_)
                    | KeyAction::RegionSelectFinish(_)
                    | KeyAction::ConfirmQuit(_)
                    | KeyAction::CloseHotkeys
                    | KeyAction::TogglePreview
                    | KeyAction::ToggleDecorations
                    | KeyAction::LuaBind(_)) => self.process_common_key_action(action),
                    action => debug!(?action, "ignoring key action from a virtual keyboard"),
                }
            }
            InputEvent::Special(VirtualKeyboardSpecialEvent::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            }) => {
                keyboard.with_xkb_state(self, |mut context| {
                    context.set_modifier_mask(mods_depressed, mods_latched, mods_locked, group)
                });
            }
            _ => (),
        }
    }
}
