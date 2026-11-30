#![warn(rust_2018_idioms)]

pub mod anim;
pub mod bar;
pub mod blur;
// Loads the default XCursor pointer image — used by XWayland (the default
// cursor handed to X11 clients that don't set their own) and by the
// DRM/KMS backend (the only backends that ever have to draw the cursor
// themselves; a nested winit window gets it for free from the host).
pub mod clip;
#[cfg(any(feature = "xwayland", feature = "udev"))]
pub mod cursor;
pub mod drawing;
pub mod ext_background_effect;
pub mod ext_screencopy;
pub mod ext_workspace;
pub mod focus;
pub mod foreign_toplevel;
pub mod idle;
pub mod input_handler;
pub mod ipc;
pub mod layout;
pub mod outputs;
mod overview;
pub mod render;
pub mod screencopy;
pub mod screenshot;
pub mod shadow;
pub mod shell;
pub mod state;
#[cfg(feature = "udev")]
pub mod udev;
#[cfg(feature = "winit")]
pub mod winit;
pub mod wlr_foreign_toplevel;
pub mod wlr_gamma;
pub mod workspace;
pub mod xwayland_satellite;

pub use state::{ClientState, SpitfireState};
