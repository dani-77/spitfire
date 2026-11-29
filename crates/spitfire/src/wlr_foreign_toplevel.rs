//! Server-side `wlr-foreign-toplevel-management-unstable-v1` — the
//! protocol docks and taskbars use to list every open window and act on
//! it: activate (focus, switching workspace and restoring it if needed),
//! minimize/unminimize, and close. Quickshell's `ToplevelManager` is built
//! on it, which is how pmMac's dock drives spitfire.
//!
//! Smithay doesn't ship this protocol (only the read-only
//! `ext-foreign-toplevel-list-v1`, see `crate::foreign_toplevel`), so the
//! dispatch logic lives here, in the same broadcast-on-bind/full-resync
//! shape `crate::ext_workspace` uses: every bound manager keeps a list of
//! the handles it was sent, and `sync_wlr_foreign_toplevels`, called once
//! per frame next to `sync_foreign_toplevels`, reconciles them with the
//! live window list, sending only what changed.
//!
//! The window list is the same as `crate::foreign_toplevel`'s: every
//! workspace's windows, the scratchpad slots and minimized windows, so a
//! window on a workspace that isn't shown keeps its handle.
//!
//! Not implemented: `set_maximized`/`unset_maximized` and
//! `set_fullscreen`/`unset_fullscreen` (spitfire's tiling decides window
//! sizes; both states are still *reported*), `set_rectangle` (a
//! minimize-animation hint), and `parent` (spitfire doesn't track toplevel
//! parents).

use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_protocols_wlr::foreign_toplevel::v1::server::{
            zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
            zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
        },
        wayland_server::{
            backend::{ClientId, GlobalId},
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        },
    },
    utils::IsAlive,
};

use crate::{
    focus::KeyboardFocusTarget,
    shell::{FullscreenSurface, WindowElement},
    state::{Backend, SpitfireState},
};

const VERSION: u32 = 3;

/// What was last sent on one handle, so a sync only sends changes.
struct Handle {
    window: WindowElement,
    handle: ZwlrForeignToplevelHandleV1,
    title: Option<String>,
    app_id: Option<String>,
    states: Option<Vec<u32>>,
    outputs: Vec<Output>,
}

/// One bound `zwlr_foreign_toplevel_manager_v1` and its handles.
struct Manager {
    manager: ZwlrForeignToplevelManagerV1,
    handles: Vec<Handle>,
}

/// State of the `zwlr_foreign_toplevel_manager_v1` global.
pub struct WlrForeignToplevelState {
    global: GlobalId,
    managers: Vec<Manager>,
}

impl std::fmt::Debug for WlrForeignToplevelState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WlrForeignToplevelState")
            .field("managers", &self.managers.len())
            .finish_non_exhaustive()
    }
}

impl WlrForeignToplevelState {
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwlrForeignToplevelManagerV1, ()>
            + Dispatch<ZwlrForeignToplevelManagerV1, ()>
            + Dispatch<ZwlrForeignToplevelHandleV1, ()>
            + 'static,
    {
        let global = dh.create_global::<D, ZwlrForeignToplevelManagerV1, _>(VERSION, ());
        WlrForeignToplevelState {
            global,
            managers: Vec::new(),
        }
    }

    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }

    /// The window a client's handle stands for, if it's still tracked.
    fn window_for(&self, resource: &ZwlrForeignToplevelHandleV1) -> Option<WindowElement> {
        self.managers
            .iter()
            .flat_map(|m| m.handles.iter())
            .find(|h| &h.handle == resource)
            .map(|h| h.window.clone())
    }
}

/// One window's current state, as every manager should see it.
struct Snapshot {
    window: WindowElement,
    title: String,
    app_id: String,
    states: Vec<u32>,
    outputs: Vec<Output>,
}

fn encode_states(states: &[u32]) -> Vec<u8> {
    states.iter().flat_map(|s| s.to_ne_bytes()).collect()
}

impl Manager {
    fn sync<BackendData: Backend + 'static>(&mut self, snapshots: &[Snapshot], dh: &DisplayHandle) {
        // Closed windows: tell the client (unless it already dropped the
        // handle) and stop tracking them. A handle the client destroyed
        // for a still-open window stays tracked, dead, so it isn't sent
        // again as if it were a new window.
        self.handles.retain(|h| {
            let open = snapshots.iter().any(|s| s.window == h.window);
            if !open && h.handle.is_alive() {
                h.handle.closed();
            }
            open
        });

        let Ok(client) = dh.get_client(self.manager.id()) else {
            return;
        };

        for snapshot in snapshots {
            let index = match self
                .handles
                .iter()
                .position(|h| h.window == snapshot.window)
            {
                Some(index) => index,
                None => {
                    let Ok(handle) = client
                        .create_resource::<ZwlrForeignToplevelHandleV1, (), SpitfireState<BackendData>>(
                            dh,
                            self.manager.version(),
                            (),
                        )
                    else {
                        continue;
                    };
                    self.manager.toplevel(&handle);
                    self.handles.push(Handle {
                        window: snapshot.window.clone(),
                        handle,
                        title: None,
                        app_id: None,
                        states: None,
                        outputs: Vec::new(),
                    });
                    self.handles.len() - 1
                }
            };
            let h = &mut self.handles[index];
            if !h.handle.is_alive() {
                continue;
            }

            let mut changed = false;
            if h.title.as_deref() != Some(snapshot.title.as_str()) {
                h.handle.title(snapshot.title.clone());
                h.title = Some(snapshot.title.clone());
                changed = true;
            }
            if h.app_id.as_deref() != Some(snapshot.app_id.as_str()) {
                h.handle.app_id(snapshot.app_id.clone());
                h.app_id = Some(snapshot.app_id.clone());
                changed = true;
            }
            for output in &snapshot.outputs {
                if !h.outputs.contains(output) {
                    for wl_output in output.client_outputs(&client) {
                        h.handle.output_enter(&wl_output);
                    }
                    changed = true;
                }
            }
            for output in &h.outputs {
                if !snapshot.outputs.contains(output) {
                    for wl_output in output.client_outputs(&client) {
                        h.handle.output_leave(&wl_output);
                    }
                    changed = true;
                }
            }
            h.outputs = snapshot.outputs.clone();
            if h.states.as_ref() != Some(&snapshot.states) {
                h.handle.state(encode_states(&snapshot.states));
                h.states = Some(snapshot.states.clone());
                changed = true;
            }
            if changed {
                h.handle.done();
            }
        }
    }
}

impl<BackendData: Backend + 'static> SpitfireState<BackendData> {
    fn wlr_toplevel_snapshots(&self) -> Vec<Snapshot> {
        use zwlr_foreign_toplevel_handle_v1::State;

        let focused = match self.seat.get_keyboard().and_then(|kb| kb.current_focus()) {
            Some(KeyboardFocusTarget::Window(w)) => Some(WindowElement(w)),
            _ => None,
        };
        let fullscreen: Vec<WindowElement> = self
            .space
            .outputs()
            .filter_map(|o| o.user_data().get::<FullscreenSurface>()?.get())
            .collect();

        self.all_windows()
            .into_iter()
            .filter(|w| w.alive())
            .map(|window| {
                let minimized = self.minimized.iter().any(|(w, _)| *w == window);
                let maximized = window.0.toplevel().is_some_and(|t| {
                    t.with_committed_state(|s| {
                        s.is_some_and(|s| s.states.contains(xdg_toplevel::State::Maximized))
                    })
                });
                let mut states = Vec::new();
                if maximized {
                    states.push(State::Maximized as u32);
                }
                if minimized {
                    states.push(State::Minimized as u32);
                }
                if !minimized && focused.as_ref() == Some(&window) {
                    states.push(State::Activated as u32);
                }
                if fullscreen.contains(&window) {
                    states.push(State::Fullscreen as u32);
                }
                Snapshot {
                    title: window.title().unwrap_or_default(),
                    app_id: window.app_id().unwrap_or_default(),
                    outputs: self.space.outputs_for_element(&window),
                    states,
                    window,
                }
            })
            .collect()
    }

    /// Reconciles every bound manager with the live window list. Call once
    /// per frame, next to `sync_foreign_toplevels`. Also drops minimized
    /// windows that have died, since nothing else would.
    pub fn sync_wlr_foreign_toplevels(&mut self) {
        self.minimized.retain(|(w, _)| w.alive());
        if self.wlr_foreign_toplevel_state.managers.is_empty() {
            return;
        }
        let snapshots = self.wlr_toplevel_snapshots();
        let dh = self.display_handle.clone();
        for manager in &mut self.wlr_foreign_toplevel_state.managers {
            manager.sync::<BackendData>(&snapshots, &dh);
        }
    }
}

impl<BackendData: Backend + 'static>
    GlobalDispatch<ZwlrForeignToplevelManagerV1, (), SpitfireState<BackendData>>
    for WlrForeignToplevelState
{
    fn bind(
        state: &mut SpitfireState<BackendData>,
        dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, SpitfireState<BackendData>>,
    ) {
        let manager = data_init.init(resource, ());
        let mut manager = Manager {
            manager,
            handles: Vec::new(),
        };
        let snapshots = state.wlr_toplevel_snapshots();
        manager.sync::<BackendData>(&snapshots, dh);
        state.wlr_foreign_toplevel_state.managers.push(manager);
    }
}

impl<BackendData: Backend + 'static>
    Dispatch<ZwlrForeignToplevelManagerV1, (), SpitfireState<BackendData>>
    for WlrForeignToplevelState
{
    fn request(
        state: &mut SpitfireState<BackendData>,
        _client: &Client,
        resource: &ZwlrForeignToplevelManagerV1,
        request: zwlr_foreign_toplevel_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, SpitfireState<BackendData>>,
    ) {
        match request {
            zwlr_foreign_toplevel_manager_v1::Request::Stop => {
                state
                    .wlr_foreign_toplevel_state
                    .managers
                    .retain(|m| &m.manager != resource);
                resource.finished();
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(
        state: &mut SpitfireState<BackendData>,
        _client: ClientId,
        resource: &ZwlrForeignToplevelManagerV1,
        _data: &(),
    ) {
        state
            .wlr_foreign_toplevel_state
            .managers
            .retain(|m| &m.manager != resource);
    }
}

impl<BackendData: Backend + 'static>
    Dispatch<ZwlrForeignToplevelHandleV1, (), SpitfireState<BackendData>>
    for WlrForeignToplevelState
{
    fn request(
        state: &mut SpitfireState<BackendData>,
        _client: &Client,
        resource: &ZwlrForeignToplevelHandleV1,
        request: zwlr_foreign_toplevel_handle_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, SpitfireState<BackendData>>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Request;

        let Some(window) = state.wlr_foreign_toplevel_state.window_for(resource) else {
            return;
        };
        match request {
            Request::Activate { .. } => state.activate_window(&window),
            Request::SetMinimized => state.minimize_window(&window),
            Request::UnsetMinimized => state.unminimize_window(&window, false),
            Request::Close => state.close_window(&window),
            Request::SetMaximized
            | Request::UnsetMaximized
            | Request::SetFullscreen { .. }
            | Request::UnsetFullscreen
            | Request::SetRectangle { .. }
            | Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

smithay::reexports::wayland_server::delegate_global_dispatch!(@<BackendData: Backend + 'static> SpitfireState<BackendData>: [
    ZwlrForeignToplevelManagerV1: ()
] => WlrForeignToplevelState);
smithay::reexports::wayland_server::delegate_dispatch!(@<BackendData: Backend + 'static> SpitfireState<BackendData>: [
    ZwlrForeignToplevelManagerV1: ()
] => WlrForeignToplevelState);
smithay::reexports::wayland_server::delegate_dispatch!(@<BackendData: Backend + 'static> SpitfireState<BackendData>: [
    ZwlrForeignToplevelHandleV1: ()
] => WlrForeignToplevelState);
