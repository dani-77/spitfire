//! Server-side `wlr-gamma-control-unstable-v1` — lets a client such as
//! wlsunset, gammastep or wl-gammarelay set an output's gamma ramps, which
//! is how night light works on wlroots-style compositors (pmMac's Night
//! Light runs wlsunset).
//!
//! Smithay doesn't ship this protocol, so the dispatch lives here; the
//! ramps reach the hardware through `Backend::set_gamma` (the udev backend
//! sets the CRTC's gamma; a nested winit window can't, so there every
//! request gets `failed`). One client at a time per output, as the
//! protocol requires: a second one gets `failed`. When a client lets go
//! (destroys its control or disconnects), the output goes back to neutral
//! (linear) gamma — not to whatever it had before: the CRTC keeps its
//! gamma across sessions, so that may be a previous session's night light.
//! Each monitor also starts from neutral gamma when it appears.

use std::os::unix::fs::FileExt;

use smithay::{
    output::Output,
    reexports::{
        wayland_protocols_wlr::gamma_control::v1::server::{
            zwlr_gamma_control_manager_v1::{self, ZwlrGammaControlManagerV1},
            zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
        },
        wayland_server::{
            backend::{ClientId, GlobalId},
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        },
    },
};
use tracing::warn;

use crate::state::{Backend, SpitfireState};

/// State of the `zwlr_gamma_control_manager_v1` global: which control
/// currently owns each output's gamma.
#[derive(Debug)]
pub struct WlrGammaState {
    global: GlobalId,
    controls: Vec<(Output, ZwlrGammaControlV1)>,
}

impl WlrGammaState {
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwlrGammaControlManagerV1, ()>
            + Dispatch<ZwlrGammaControlManagerV1, ()>
            + Dispatch<ZwlrGammaControlV1, Option<Output>>
            + 'static,
    {
        let global = dh.create_global::<D, ZwlrGammaControlManagerV1, _>(1, ());
        WlrGammaState {
            global,
            controls: Vec::new(),
        }
    }

    pub fn global(&self) -> GlobalId {
        self.global.clone()
    }
}

impl<BackendData: Backend + 'static> SpitfireState<BackendData> {
    /// Drops `control`'s hold on its output, restoring the output's own
    /// gamma if it had it.
    fn release_gamma(&mut self, control: &ZwlrGammaControlV1) {
        let Some(pos) = self
            .wlr_gamma_state
            .controls
            .iter()
            .position(|(_, c)| c == control)
        else {
            return;
        };
        let (output, _) = self.wlr_gamma_state.controls.remove(pos);
        if let Err(err) = self.backend_data.set_gamma(&output, None) {
            warn!(output = output.name(), %err, "could not restore the output's gamma");
        }
    }
}

impl<BackendData: Backend + 'static>
    GlobalDispatch<ZwlrGammaControlManagerV1, (), SpitfireState<BackendData>> for WlrGammaState
{
    fn bind(
        _state: &mut SpitfireState<BackendData>,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrGammaControlManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, SpitfireState<BackendData>>,
    ) {
        data_init.init(resource, ());
    }
}

impl<BackendData: Backend + 'static>
    Dispatch<ZwlrGammaControlManagerV1, (), SpitfireState<BackendData>> for WlrGammaState
{
    fn request(
        state: &mut SpitfireState<BackendData>,
        _client: &Client,
        _manager: &ZwlrGammaControlManagerV1,
        request: zwlr_gamma_control_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, SpitfireState<BackendData>>,
    ) {
        match request {
            zwlr_gamma_control_manager_v1::Request::GetGammaControl { id, output } => {
                let output = Output::from_resource(&output);
                let control = data_init.init(id, output.clone());
                let Some(output) = output else {
                    control.failed();
                    return;
                };
                let taken = state
                    .wlr_gamma_state
                    .controls
                    .iter()
                    .any(|(o, _)| *o == output);
                match state.backend_data.gamma_size(&output) {
                    Some(size) if !taken => {
                        control.gamma_size(size);
                        state.wlr_gamma_state.controls.push((output, control));
                    }
                    _ => control.failed(),
                }
            }
            zwlr_gamma_control_manager_v1::Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

impl<BackendData: Backend + 'static>
    Dispatch<ZwlrGammaControlV1, Option<Output>, SpitfireState<BackendData>> for WlrGammaState
{
    fn request(
        state: &mut SpitfireState<BackendData>,
        _client: &Client,
        control: &ZwlrGammaControlV1,
        request: zwlr_gamma_control_v1::Request,
        _data: &Option<Output>,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, SpitfireState<BackendData>>,
    ) {
        match request {
            zwlr_gamma_control_v1::Request::SetGamma { fd } => {
                let Some(output) = state
                    .wlr_gamma_state
                    .controls
                    .iter()
                    .find(|(_, c)| c == control)
                    .map(|(o, _)| o.clone())
                else {
                    // Already failed or released: ignored, as the
                    // protocol allows.
                    return;
                };
                let Some(size) = state.backend_data.gamma_size(&output) else {
                    state.release_gamma(control);
                    control.failed();
                    return;
                };
                // Three ramps of `size` 16-bit entries, read from the
                // start of the file whatever its offset.
                let mut bytes = vec![0u8; size as usize * 3 * 2];
                let file = std::fs::File::from(fd);
                if let Err(err) = file.read_exact_at(&mut bytes, 0) {
                    control.post_error(
                        zwlr_gamma_control_v1::Error::InvalidGamma,
                        format!("could not read the gamma ramps: {err}"),
                    );
                    return;
                }
                let ramps: Vec<u16> = (0..bytes.len() / 2)
                    .map(|i| u16::from_ne_bytes([bytes[2 * i], bytes[2 * i + 1]]))
                    .collect();
                if let Err(err) = state.backend_data.set_gamma(&output, Some(&ramps)) {
                    warn!(output = output.name(), %err, "could not set gamma");
                    state.release_gamma(control);
                    control.failed();
                }
            }
            zwlr_gamma_control_v1::Request::Destroy => state.release_gamma(control),
            _ => unreachable!(),
        }
    }

    fn destroyed(
        state: &mut SpitfireState<BackendData>,
        _client: ClientId,
        control: &ZwlrGammaControlV1,
        _data: &Option<Output>,
    ) {
        state.release_gamma(control);
    }
}

smithay::reexports::wayland_server::delegate_global_dispatch!(@<BackendData: Backend + 'static> SpitfireState<BackendData>: [
    ZwlrGammaControlManagerV1: ()
] => WlrGammaState);
smithay::reexports::wayland_server::delegate_dispatch!(@<BackendData: Backend + 'static> SpitfireState<BackendData>: [
    ZwlrGammaControlManagerV1: ()
] => WlrGammaState);
smithay::reexports::wayland_server::delegate_dispatch!(@<BackendData: Backend + 'static> SpitfireState<BackendData>: [
    ZwlrGammaControlV1: Option<Output>
] => WlrGammaState);
