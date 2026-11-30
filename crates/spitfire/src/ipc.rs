//! Wires spitfire-ipc's control socket into the compositor's calloop event
//! loop, and turns each `Request` into a real effect on `SpitfireState`.

use std::os::unix::net::UnixListener;

use smithay::reexports::calloop::{generic::Generic, Interest, LoopHandle, Mode, PostAction};
use spitfire_ipc::{Request, Response};
use tracing::{error, info, warn};

use smithay::utils::IsAlive;

use crate::{
    focus::KeyboardFocusTarget,
    shell::WindowElement,
    state::{Backend, SpitfireState},
};

/// Binds the control socket and registers it on `handle`. Each accepted
/// connection is handled to completion synchronously inside the callback —
/// one small JSON line in, one out — which is fine given how rarely this
/// fires compared to the render loop.
///
/// Binding failures (e.g. `$XDG_RUNTIME_DIR` unwritable) are logged and
/// otherwise ignored: `spitfirectl` just won't work, which shouldn't take
/// the whole compositor down with it.
pub fn start<BackendData: Backend + 'static>(
    handle: &LoopHandle<'static, SpitfireState<BackendData>>,
    wayland_display: Option<&str>,
    link_legacy: bool,
) {
    // One socket per instance, named after its Wayland display, so a
    // nested spitfire never takes the session's. Programs spitfire starts
    // find it through SPITFIRE_SOCKET; `spitfire.sock` points to the first
    // live instance's, for everything else.
    let path = match wayland_display {
        Some(display) => spitfire_ipc::instance_socket_path(display),
        None => spitfire_ipc::default_socket_path(),
    };
    let listener = match spitfire_ipc::bind_listener(&path) {
        Ok(listener) => listener,
        Err(err) => {
            error!(path = %path.display(), %err, "failed to bind the control socket, spitfirectl won't work");
            return;
        }
    };
    info!(path = %path.display(), "Listening on control socket");
    std::env::set_var("SPITFIRE_SOCKET", &path);
    // Only a real session (not a nested window) claims spitfire.sock.
    if link_legacy {
        if let Err(err) = spitfire_ipc::link_legacy_socket(&path) {
            warn!(%err, "could not point spitfire.sock at this instance's socket");
        }
    }

    let result = handle.insert_source(
        Generic::new(listener, Interest::READ, Mode::Level),
        |_, listener, state: &mut SpitfireState<BackendData>| {
            // Safety: we don't drop the listener.
            unsafe {
                accept_all(listener.get_mut(), state);
            }
            Ok(PostAction::Continue)
        },
    );
    if let Err(err) = result {
        error!(%err, "failed to register the control socket on the event loop");
    }
}

fn accept_all<BackendData: Backend + 'static>(
    listener: &mut UnixListener,
    state: &mut SpitfireState<BackendData>,
) {
    loop {
        let mut stream = match listener.accept() {
            Ok((stream, _addr)) => stream,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return,
            Err(err) => {
                warn!(%err, "control socket accept() failed");
                return;
            }
        };

        // The accepted connection is short-lived (one request, one
        // response, then the client closes it) — block on it directly
        // instead of also driving it through calloop.
        if let Err(err) = stream.set_nonblocking(false) {
            warn!(%err, "failed to set an accepted connection to blocking mode");
            continue;
        }

        let cloned = match stream.try_clone() {
            Ok(cloned) => cloned,
            Err(err) => {
                warn!(%err, "failed to clone an accepted connection");
                continue;
            }
        };
        let mut reader = std::io::BufReader::new(cloned);
        let request: Request = match spitfire_ipc::read_message(&mut reader) {
            Ok(req) => req,
            Err(err) => {
                warn!(%err, "failed to read a request from the control socket");
                continue;
            }
        };

        // Screenshots answer later, once the PNG is saved (and, for a
        // region, picked): the connection goes along with the request.
        if let Request::Screenshot {
            kind,
            pointer,
            path,
        } = request
        {
            match crate::screenshot::ShotKind::parse(&kind) {
                Some(kind) => state.request_screenshot(kind, pointer, path, Some(stream)),
                None => {
                    let response = Response::err(format!(
                        "unknown screenshot '{kind}' (expected screen, window or region)"
                    ));
                    let _ = spitfire_ipc::write_message(&mut stream, &response);
                }
            }
            continue;
        }

        let response = handle_request(state, request);
        if let Err(err) = spitfire_ipc::write_message(&mut stream, &response) {
            warn!(%err, "failed to write a response to the control socket");
        }
    }
}

fn handle_request<BackendData: Backend + 'static>(
    state: &mut SpitfireState<BackendData>,
    request: Request,
) -> Response {
    match request {
        Request::ReloadConfig => {
            state.reload_config();
            Response::ok()
        }

        Request::Quit { skip_confirmation } => {
            info!("spitfirectl quit");
            state.request_quit(skip_confirmation);
            Response::ok()
        }

        Request::SetLayout { mode } => match parse_layout_mode(&mode) {
            Some(mode) => {
                info!(?mode, "spitfirectl layout");
                state.workspaces.active_mut().tiling.params.set_mode(mode);
                state.arrange_tiling();
                Response::ok()
            }
            None => Response::err(format!(
                "unknown layout mode '{mode}' (expected tile, floating, fibonacci, monocle or scroller)"
            )),
        },

        Request::FocusWorkspace { index } => {
            if index == 0 {
                return Response::err("workspace index is 1-based, 0 is not valid");
            }
            info!(index, "spitfirectl workspace focus");
            state.switch_workspace(index - 1);
            Response::ok()
        }

        Request::ListWorkspaces => {
            let active = state.workspaces.active_index();
            let workspaces: Vec<_> = state
                .workspaces
                .iter()
                .enumerate()
                .map(|(i, ws)| {
                    serde_json::json!({
                        "index": i + 1,
                        "name": ws.name,
                        "active": i == active,
                        "layout": format!("{:?}", ws.tiling.params.mode).to_lowercase(),
                        "windows": ws.tiling.windows().len(),
                    })
                })
                .collect();
            Response::ok_data(serde_json::Value::Array(workspaces))
        }

        Request::Screenshot { .. } => Response::err("screenshots are handled on accept"),

        Request::ToggleOverview => {
            state.toggle_overview();
            Response::ok()
        }

        Request::ListWindows => {
            let focused = match state.seat.get_keyboard().and_then(|kb| kb.current_focus()) {
                Some(KeyboardFocusTarget::Window(w)) => Some(WindowElement(w)),
                _ => None,
            };
            let workspace_of = |window: &WindowElement| {
                state
                    .workspaces
                    .iter()
                    .position(|ws| ws.tiling.windows().contains(window))
                    .or_else(|| {
                        let (_, id) = state.minimized.iter().find(|(w, _)| w == window)?;
                        state.workspaces.index_of(*id)
                    })
                    .map(|i| i + 1)
            };
            let windows: Vec<_> = state
                .all_windows()
                .into_iter()
                .filter(|window| window.alive())
                .map(|window| {
                    let geometry = state.space.element_geometry(&window);
                    serde_json::json!({
                        "app_id": window.app_id(),
                        "title": window.title(),
                        "workspace": workspace_of(&window),
                        "focused": focused.as_ref() == Some(&window),
                        "minimized": state.minimized.iter().any(|(w, _)| *w == window),
                        "geometry": geometry.map(|g| serde_json::json!({
                            "x": g.loc.x, "y": g.loc.y, "w": g.size.w, "h": g.size.h,
                        })),
                    })
                })
                .collect();
            Response::ok_data(serde_json::Value::Array(windows))
        }

        Request::ListOutputs => Response::ok_data(state.outputs_json()),

        Request::SetOutput {
            name,
            mode,
            scale,
            position,
            transform,
        } => {
            let Some(output) = state.space.outputs().find(|o| o.name() == name).cloned() else {
                return Response::err(format!("no output called '{name}' (see list-outputs)"));
            };
            let mode = match mode.map(|m| spitfire_config::ModeSpec::parse(&m).ok_or(m)) {
                Some(Err(m)) => {
                    return Response::err(format!(
                        "'{m}' isn't a mode like 1920x1080 or 1920x1080@60"
                    ))
                }
                Some(Ok(m)) => Some(m),
                None => None,
            };
            let transform =
                match transform.map(|t| spitfire_config::OutputTransform::parse(&t).ok_or(t)) {
                    Some(Err(t)) => return Response::err(format!("unknown transform '{t}'")),
                    Some(Ok(t)) => Some(t),
                    None => None,
                };
            if scale.is_some_and(|s| !(0.25..=8.0).contains(&s)) {
                return Response::err("scale must be between 0.25 and 8");
            }
            let spec = spitfire_config::OutputSpec {
                name,
                mode,
                scale,
                position,
                transform,
            };
            match state.apply_output_spec(&output, &spec) {
                Ok(()) => Response::ok(),
                Err(err) => Response::err(err),
            }
        }
    }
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
