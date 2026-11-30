//! Per-monitor settings, as Niri's `output "eDP-1" { ... }`: mode, scale,
//! transform and position, by connector name, from `spitfire.outputs` in
//! config.lua (applied when a monitor appears and on every reload) or
//! changed at runtime with `spitfirectl output NAME ...` (until the next
//! reload). `spitfirectl list-outputs` shows each monitor's current
//! settings and the modes it offers.
//!
//! The mode needs the backend (a DRM modeset, `Backend::set_output_mode`);
//! a nested winit window can't change it. Scale, transform and position are
//! the output's own state, the same calls Mod+Shift+P/M already make.

use smithay::{
    desktop::layer_map_for_output,
    output::{Mode, Output, Scale},
    utils::{Logical, Point, Transform},
};
use spitfire_config::{ModeSpec, OutputSpec, OutputTransform};
use tracing::{info, warn};

use crate::state::{Backend, SpitfireState};

/// The mode among `modes` that best matches `spec`: the right size, and
/// the refresh rate closest to the one asked for (the highest if none was).
pub fn pick_mode(modes: &[Mode], spec: ModeSpec) -> Option<Mode> {
    let sized = modes
        .iter()
        .filter(|m| m.size.w == spec.width && m.size.h == spec.height);
    match spec.refresh_hz {
        Some(hz) => {
            let want = (hz * 1000.0) as i64;
            sized
                .min_by_key(|m| (m.refresh as i64 - want).abs())
                .copied()
        }
        None => sized.max_by_key(|m| m.refresh).copied(),
    }
}

fn transform(t: OutputTransform) -> Transform {
    match t {
        OutputTransform::Normal => Transform::Normal,
        OutputTransform::Rotate90 => Transform::_90,
        OutputTransform::Rotate180 => Transform::_180,
        OutputTransform::Rotate270 => Transform::_270,
        OutputTransform::Flipped => Transform::Flipped,
        OutputTransform::Flipped90 => Transform::Flipped90,
        OutputTransform::Flipped180 => Transform::Flipped180,
        OutputTransform::Flipped270 => Transform::Flipped270,
    }
}

fn transform_name(t: Transform) -> &'static str {
    match t {
        Transform::Normal => "normal",
        Transform::_90 => "90",
        Transform::_180 => "180",
        Transform::_270 => "270",
        Transform::Flipped => "flipped",
        Transform::Flipped90 => "flipped-90",
        Transform::Flipped180 => "flipped-180",
        Transform::Flipped270 => "flipped-270",
    }
}

fn mode_name(mode: &Mode) -> String {
    format!(
        "{}x{}@{:.3}",
        mode.size.w,
        mode.size.h,
        mode.refresh as f64 / 1000.0
    )
}

impl<BackendData: Backend + 'static> SpitfireState<BackendData> {
    /// Applies `output`'s entry in `spitfire.outputs`, if it has one.
    pub fn apply_output_config(&mut self, output: &Output) {
        let spec = self
            .config
            .outputs
            .iter()
            .find(|spec| spec.name == output.name())
            .cloned();
        if let Some(spec) = spec {
            if let Err(err) = self.apply_output_spec(output, &spec) {
                warn!(output = output.name(), %err, "spitfire.outputs");
            }
        }
    }

    /// Applies `spitfire.outputs` to every monitor (config reload).
    pub fn apply_outputs_config(&mut self) {
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        for output in outputs {
            self.apply_output_config(&output);
        }
    }

    /// Applies what `spec` sets to `output`, leaving the rest as it is.
    pub fn apply_output_spec(&mut self, output: &Output, spec: &OutputSpec) -> Result<(), String> {
        let mut errors = Vec::new();
        if let Some(wanted) = spec.mode {
            match pick_mode(&output.modes(), wanted) {
                Some(mode) if Some(mode) != output.current_mode() => {
                    if let Err(err) = self.backend_data.set_output_mode(output, mode) {
                        errors.push(err);
                    } else {
                        info!(
                            output = output.name(),
                            mode = mode_name(&mode),
                            "Output mode set"
                        );
                    }
                }
                Some(_) => {}
                None => errors.push(format!(
                    "the monitor has no {}x{} mode (see spitfirectl list-outputs)",
                    wanted.width, wanted.height
                )),
            }
        }
        let scale = spec.scale.map(Scale::Fractional);
        let new_transform = spec.transform.map(transform);
        if scale.is_some() || new_transform.is_some() {
            output.change_current_state(None, new_transform, scale, None);
        }
        if let Some((x, y)) = spec.position {
            output.change_current_state(None, None, None, Some((x, y).into()));
            self.space.map_output(output, (x, y));
        }

        layer_map_for_output(output).arrange();
        crate::shell::fixup_positions(&mut self.space, self.pointer.current_location());
        self.backend_data.reset_buffers(output);
        // A pointer now off every output comes back with its next motion
        // (`clamp_coords`).
        self.arrange_tiling();

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// `location`, moved onto the nearest output if it's off all of them.
    /// Outputs are half-open rectangles, so it stops just short of their
    /// right and bottom edges.
    pub fn clamp_to_outputs(&self, location: Point<f64, Logical>) -> Point<f64, Logical> {
        let geometries: Vec<_> = self
            .space
            .outputs()
            .filter_map(|o| self.space.output_geometry(o))
            .collect();
        if geometries.iter().any(|g| g.to_f64().contains(location)) || geometries.is_empty() {
            return location;
        }
        geometries
            .iter()
            .map(|g| {
                let g = g.to_f64();
                let x = location
                    .x
                    .clamp(g.loc.x, (g.loc.x + g.size.w).next_down().max(g.loc.x));
                let y = location
                    .y
                    .clamp(g.loc.y, (g.loc.y + g.size.h).next_down().max(g.loc.y));
                Point::from((x, y))
            })
            .min_by(|a, b| {
                let da = (a.x - location.x).powi(2) + (a.y - location.y).powi(2);
                let db = (b.x - location.x).powi(2) + (b.y - location.y).powi(2);
                da.total_cmp(&db)
            })
            .unwrap_or(location)
    }

    /// `spitfirectl list-outputs`.
    pub fn outputs_json(&self) -> serde_json::Value {
        let outputs: Vec<_> = self
            .space
            .outputs()
            .map(|output| {
                let geometry = self.space.output_geometry(output);
                let properties = output.physical_properties();
                serde_json::json!({
                    "name": output.name(),
                    "make": properties.make,
                    "model": properties.model,
                    "mode": output.current_mode().map(|m| mode_name(&m)),
                    "preferred_mode": output.preferred_mode().map(|m| mode_name(&m)),
                    "modes": output.modes().iter().map(mode_name).collect::<Vec<_>>(),
                    "scale": output.current_scale().fractional_scale(),
                    "transform": transform_name(output.current_transform()),
                    "geometry": geometry.map(|g| serde_json::json!({
                        "x": g.loc.x, "y": g.loc.y, "w": g.size.w, "h": g.size.h,
                    })),
                })
            })
            .collect();
        serde_json::Value::Array(outputs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(w: i32, h: i32, refresh: i32) -> Mode {
        Mode {
            size: (w, h).into(),
            refresh,
        }
    }

    #[test]
    fn pick_mode_matches_size_and_nearest_refresh() {
        let modes = [
            mode(1920, 1080, 60000),
            mode(1920, 1080, 144000),
            mode(1280, 720, 60000),
        ];
        let spec = |hz| ModeSpec {
            width: 1920,
            height: 1080,
            refresh_hz: hz,
        };
        assert_eq!(pick_mode(&modes, spec(Some(60.0))), Some(modes[0]));
        assert_eq!(pick_mode(&modes, spec(Some(120.0))), Some(modes[1]));
        assert_eq!(pick_mode(&modes, spec(None)), Some(modes[1]));
        assert_eq!(
            pick_mode(
                &modes,
                ModeSpec {
                    width: 800,
                    height: 600,
                    refresh_hz: None
                }
            ),
            None
        );
    }
}
