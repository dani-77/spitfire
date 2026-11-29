//! `ext-background-effect-v1` — lets a client ask for the background
//! behind part of its surface to be blurred. Quickshell uses it for
//! `BackgroundEffect.blurRegion`, which is how pmMac's panels get their
//! frosted glass.
//!
//! Smithay implements the protocol itself
//! (`smithay::wayland::background_effect`); the requested region ends up
//! in each surface's double-buffered `BackgroundEffectSurfaceCachedState`,
//! which `crate::blur` reads when it renders. Dispatch goes through the
//! `delegate_dispatch2!` already in state.rs; only the handler lives here.
//!
//! Only layer-shell surfaces are blurred (see `crate::blur`'s layer
//! section); a toplevel asking for it is accepted and ignored.

use smithay::wayland::background_effect::ExtBackgroundEffectHandler;

use crate::state::{Backend, SpitfireState};

impl<BackendData: Backend + 'static> ExtBackgroundEffectHandler for SpitfireState<BackendData> {}
