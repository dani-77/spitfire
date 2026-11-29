use std::{borrow::Cow, time::Duration};

use smithay::{
    backend::allocator::Fourcc,
    backend::input::InputTime,
    backend::renderer::{
        buffer_dimensions, buffer_y_inverted,
        element::{
            memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            solid::SolidColorRenderElement,
            surface::WaylandSurfaceRenderElement,
            AsRenderElements, Element as _, Id, Kind,
        },
        ImportAll, ImportMem, Renderer, Texture,
    },
    desktop::{
        space::SpaceElement, utils::OutputPresentationFeedback, Window, WindowSurface,
        WindowSurfaceType,
    },
    input::{
        pointer::{
            AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent, MotionEvent,
            PointerTarget, RelativeMotionEvent,
        },
        tablet::tool::TabletToolTarget,
        touch::{FrameMarker, TouchTarget},
        Seat,
    },
    output::Output,
    reexports::{
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    render_elements,
    utils::{
        user_data::UserDataMap, IsAlive, Logical, Physical, Point, Rectangle, Scale, Serial, Size,
        Transform,
    },
    wayland::{
        compositor::{
            with_states, with_surface_tree_downward, SurfaceData as WlSurfaceData, TraversalAction,
        },
        dmabuf::DmabufFeedback,
        seat::WaylandFocus,
        shell::xdg::{SurfaceCachedState, XdgToplevelSurfaceData},
    },
};

use super::ssd::{BG_COLOR, HEADER_BAR_HEIGHT};
use crate::{
    clip::{ClipRenderer, Clipped},
    focus::PointerFocusTarget,
    state::Backend,
    SpitfireState,
};

#[derive(Debug, Clone, PartialEq)]
pub struct WindowElement(pub Window);

impl WindowElement {
    pub fn surface_under(
        &self,
        location: Point<f64, Logical>,
        window_type: WindowSurfaceType,
    ) -> Option<(PointerFocusTarget, Point<i32, Logical>)> {
        let state = self.decoration_state();
        if state.is_ssd && location.y < HEADER_BAR_HEIGHT as f64 {
            return Some((PointerFocusTarget::SSD(SSD(self.clone())), Point::default()));
        }
        let offset = if state.is_ssd {
            Point::from((0, HEADER_BAR_HEIGHT))
        } else {
            Point::default()
        };

        let surface_under = self
            .0
            .surface_under(location - offset.to_f64(), window_type);
        let (under, loc) = match self.0.underlying_surface() {
            WindowSurface::Wayland(_) => {
                surface_under.map(|(surface, loc)| (PointerFocusTarget::WlSurface(surface), loc))
            }
            #[cfg(feature = "xwayland")]
            WindowSurface::X11(s) => {
                surface_under.map(|(_, loc)| (PointerFocusTarget::X11Surface(s.clone()), loc))
            }
        }?;
        Some((under, loc + offset))
    }

    pub fn with_surfaces<F>(&self, processor: F)
    where
        F: FnMut(&WlSurface, &WlSurfaceData),
    {
        self.0.with_surfaces(processor);
    }

    pub fn send_frame<T, F>(
        &self,
        output: &Output,
        time: T,
        throttle: Option<Duration>,
        primary_scan_out_output: F,
    ) where
        T: Into<Duration>,
        F: FnMut(&WlSurface, &WlSurfaceData) -> Option<Output> + Copy,
    {
        self.0
            .send_frame(output, time, throttle, primary_scan_out_output)
    }

    pub fn send_dmabuf_feedback<'a, P, F>(
        &self,
        output: &Output,
        primary_scan_out_output: P,
        select_dmabuf_feedback: F,
    ) where
        P: FnMut(&WlSurface, &WlSurfaceData) -> Option<Output> + Copy,
        F: Fn(&WlSurface, &WlSurfaceData) -> &'a DmabufFeedback + Copy,
    {
        self.0
            .send_dmabuf_feedback(output, primary_scan_out_output, select_dmabuf_feedback)
    }

    pub fn take_presentation_feedback<F1, F2>(
        &self,
        output_feedback: &mut OutputPresentationFeedback,
        primary_scan_out_output: F1,
        presentation_feedback_flags: F2,
    ) where
        F1: FnMut(&WlSurface, &WlSurfaceData) -> Option<Output> + Copy,
        F2: FnMut(&WlSurface, &WlSurfaceData) -> wp_presentation_feedback::Kind + Copy,
    {
        self.0.take_presentation_feedback(
            output_feedback,
            primary_scan_out_output,
            presentation_feedback_flags,
        )
    }

    #[cfg(feature = "xwayland")]
    #[inline]
    pub fn is_x11(&self) -> bool {
        self.0.is_x11()
    }

    #[inline]
    pub fn is_wayland(&self) -> bool {
        self.0.is_wayland()
    }

    /// The client's (min, max) size hints; 0 on an axis means no limit.
    pub fn size_hints(&self) -> (Size<i32, Logical>, Size<i32, Logical>) {
        #[cfg(feature = "xwayland")]
        if let Some(surface) = self.0.x11_surface() {
            return (
                surface.min_size().unwrap_or_default(),
                surface.max_size().unwrap_or_default(),
            );
        }
        let Some(surface) = self.wl_surface() else {
            return Default::default();
        };
        with_states(&surface, |states| {
            let mut guard = states.cached_state.get::<SurfaceCachedState>();
            let data = guard.current();
            (data.min_size, data.max_size)
        })
    }

    /// Whether a Wayland window should float instead of tiling no matter
    /// the rules: a dialog (it has a parent toplevel) or a window that
    /// can't be resized on at least one axis (min == max), as dwl's
    /// `client_is_float_type()` does. X11 windows have their own check in
    /// shell/x11.rs (`is_positioned_by_client`).
    pub fn is_float_type(&self) -> bool {
        let Some(toplevel) = self.0.toplevel() else {
            return false;
        };
        if toplevel.parent().is_some() {
            return true;
        }
        let (min, max) = self.size_hints();
        min.w > 0 && min.h > 0 && (min.w == max.w || min.h == max.h)
    }

    /// Whether this is an X11 override-redirect window (a menu, tooltip or
    /// dropdown placing itself) — always false without XWayland.
    #[inline]
    pub fn is_override_redirect(&self) -> bool {
        #[cfg(feature = "xwayland")]
        if let Some(surface) = self.0.x11_surface() {
            return surface.is_override_redirect();
        }
        false
    }

    #[inline]
    pub fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        self.0.wl_surface()
    }

    /// The app_id set by the client via `xdg_toplevel.set_app_id`, if any
    /// (may still be `None` right after mapping, before the client has had
    /// a chance to send it). Used by window rules (`spitfire.rule`) and
    /// `spitfirectl list-windows`.
    pub fn app_id(&self) -> Option<String> {
        #[cfg(feature = "xwayland")]
        if let Some(surface) = self.0.x11_surface() {
            return Some(surface.class()).filter(|class| !class.is_empty());
        }
        let surface = self.wl_surface()?;
        with_states(&surface, |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().ok())
                .and_then(|attrs| attrs.app_id.clone())
        })
    }

    /// The title set by the client via `xdg_toplevel.set_title`, if any.
    pub fn title(&self) -> Option<String> {
        #[cfg(feature = "xwayland")]
        if let Some(surface) = self.0.x11_surface() {
            return Some(surface.title()).filter(|title| !title.is_empty());
        }
        let surface = self.wl_surface()?;
        with_states(&surface, |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().ok())
                .and_then(|attrs| attrs.title.clone())
        })
    }

    #[inline]
    pub fn user_data(&self) -> &UserDataMap {
        self.0.user_data()
    }
}

impl IsAlive for WindowElement {
    #[inline]
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SSD(WindowElement);

impl IsAlive for SSD {
    #[inline]
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

impl WaylandFocus for SSD {
    #[inline]
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        self.0.wl_surface()
    }
}

impl<BackendData: Backend> PointerTarget<SpitfireState<BackendData>> for SSD {
    fn enter(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        event: &MotionEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.pointer_enter(event.location);
        }
    }
    fn motion(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        event: &MotionEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.pointer_enter(event.location);
        }
    }
    fn relative_motion(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _event: &RelativeMotionEvent,
    ) {
    }
    fn button(
        &self,
        seat: &Seat<SpitfireState<BackendData>>,
        data: &mut SpitfireState<BackendData>,
        event: &ButtonEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.clicked(seat, data, &self.0, event.serial);
        }
    }
    fn axis(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _frame: AxisFrame,
    ) {
    }
    fn frame(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
    ) {
    }
    fn leave(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _serial: Serial,
        _time: InputTime,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.pointer_leave();
        }
    }
    fn gesture_swipe_begin(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _event: &GestureSwipeBeginEvent,
    ) {
    }
    fn gesture_swipe_update(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _event: &GestureSwipeUpdateEvent,
    ) {
    }
    fn gesture_swipe_end(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _event: &GestureSwipeEndEvent,
    ) {
    }
    fn gesture_pinch_begin(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _event: &GesturePinchBeginEvent,
    ) {
    }
    fn gesture_pinch_update(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _event: &GesturePinchUpdateEvent,
    ) {
    }
    fn gesture_pinch_end(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _event: &GesturePinchEndEvent,
    ) {
    }
    fn gesture_hold_begin(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _event: &GestureHoldBeginEvent,
    ) {
    }
    fn gesture_hold_end(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _event: &GestureHoldEndEvent,
    ) {
    }
}

impl<BackendData: Backend> TouchTarget<SpitfireState<BackendData>> for SSD {
    fn down(
        &self,
        seat: &Seat<SpitfireState<BackendData>>,
        data: &mut SpitfireState<BackendData>,
        event: &smithay::input::touch::DownEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.pointer_enter(event.location);
            state
                .header_bar
                .touch_down(seat, data, &self.0, event.serial);
        }
    }

    fn up(
        &self,
        seat: &Seat<SpitfireState<BackendData>>,
        data: &mut SpitfireState<BackendData>,
        _event: &smithay::input::touch::UpEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.touch_up(seat, data, &self.0);
        }
    }

    fn motion(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        event: &smithay::input::touch::MotionEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.pointer_enter(event.location);
        }
    }

    fn frame(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _marker: FrameMarker,
    ) {
    }

    fn cancel(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _marker: FrameMarker,
    ) {
    }

    fn shape(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _event: &smithay::input::touch::ShapeEvent,
    ) {
    }

    fn orientation(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _event: &smithay::input::touch::OrientationEvent,
    ) {
    }

    fn last_frame(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
    ) -> Option<FrameMarker> {
        // It would be more correct to store the marker on frame and cancel,
        // but since we're ignoring those anyway, no need for the added complexity.
        None
    }
}

impl<BackendData: Backend> TabletToolTarget<SpitfireState<BackendData>> for SSD {
    fn proximity_in(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        _tablet: &smithay::input::tablet::Tablet,
        _serial: Serial,
    ) {
    }

    fn proximity_out(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.pointer_leave();
        }
    }

    fn down(
        &self,
        seat: &Seat<SpitfireState<BackendData>>,
        data: &mut SpitfireState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::DownEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state
                .header_bar
                .touch_down(seat, data, &self.0, event.serial);
        }
    }

    fn up(
        &self,
        seat: &Seat<SpitfireState<BackendData>>,
        data: &mut SpitfireState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        _event: &smithay::input::tablet::tool::UpEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.touch_up(seat, data, &self.0);
        }
    }

    fn motion(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::MotionEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.pointer_enter(event.location);
        }
    }

    fn button(
        &self,
        seat: &Seat<SpitfireState<BackendData>>,
        data: &mut SpitfireState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        event: &smithay::input::tablet::tool::ButtonEvent,
    ) {
        let mut state = self.0.decoration_state();
        if state.is_ssd {
            state.header_bar.clicked(seat, data, &self.0, event.serial);
        }
    }

    fn axis(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        _frame: smithay::input::tablet::tool::AxisFrame,
    ) {
    }

    fn frame(
        &self,
        _seat: &Seat<SpitfireState<BackendData>>,
        _data: &mut SpitfireState<BackendData>,
        _tool_descriptor: &smithay::backend::input::TabletToolDescriptor,
        _time: InputTime,
    ) {
    }
}

impl SpaceElement for WindowElement {
    fn geometry(&self) -> Rectangle<i32, Logical> {
        let mut geo = SpaceElement::geometry(&self.0);
        if self.decoration_state().is_ssd {
            geo.size.h += HEADER_BAR_HEIGHT;
        }
        geo
    }
    fn bbox(&self) -> Rectangle<i32, Logical> {
        let mut bbox = SpaceElement::bbox(&self.0);
        if self.decoration_state().is_ssd {
            bbox.size.h += HEADER_BAR_HEIGHT;
        }
        bbox
    }
    fn is_in_input_region(&self, point: &Point<f64, Logical>) -> bool {
        if self.decoration_state().is_ssd {
            point.y < HEADER_BAR_HEIGHT as f64
                || SpaceElement::is_in_input_region(
                    &self.0,
                    &(*point - Point::from((0.0, HEADER_BAR_HEIGHT as f64))),
                )
        } else {
            SpaceElement::is_in_input_region(&self.0, point)
        }
    }
    fn z_index(&self) -> u8 {
        SpaceElement::z_index(&self.0)
    }

    fn set_activate(&self, activated: bool) {
        SpaceElement::set_activate(&self.0, activated);
    }
    fn output_enter(&self, output: &Output, overlap: Rectangle<i32, Logical>) {
        SpaceElement::output_enter(&self.0, output, overlap);
    }
    fn output_leave(&self, output: &Output) {
        SpaceElement::output_leave(&self.0, output);
    }
    #[profiling::function]
    fn refresh(&self) {
        SpaceElement::refresh(&self.0);
    }
}

render_elements!(
    pub WindowRenderElement<R> where R: ImportAll + ImportMem + ClipRenderer;
    Window=WaylandSurfaceRenderElement<R>,
    Decoration=SolidColorRenderElement,
    // spitfire.border.radius: the window's surfaces and backdrop, clipped
    // to its rounded corners. See `crate::clip`.
    Clipped=Clipped<WaylandSurfaceRenderElement<R>>,
    ClippedBackdrop=Clipped<MemoryRenderBufferRenderElement<R>>,
);

impl<R: Renderer> std::fmt::Debug for WindowRenderElement<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Window(arg0) => f.debug_tuple("Window").field(arg0).finish(),
            Self::Decoration(arg0) => f.debug_tuple("Decoration").field(arg0).finish(),
            Self::Clipped(arg0) => f.debug_tuple("Clipped").field(arg0).finish(),
            Self::ClippedBackdrop(arg0) => f.debug_tuple("ClippedBackdrop").field(arg0).finish(),
            Self::_GenericCatcher(arg0) => f.debug_tuple("_GenericCatcher").field(arg0).finish(),
        }
    }
}

impl<R> AsRenderElements<R> for WindowElement
where
    R: Renderer + ImportAll + ImportMem + ClipRenderer,
    R::TextureId: Send + Clone + Texture + 'static,
{
    type RenderElement = WindowRenderElement<R>;

    fn render_elements<C: From<Self::RenderElement>>(
        &self,
        renderer: &mut R,
        mut location: Point<i32, Physical>,
        scale: Scale<f64>,
        alpha: f32,
    ) -> Vec<C> {
        let window_bbox = SpaceElement::bbox(&self.0);

        // `spitfire.rule({ blur = true })` — skip the opaque backdrop
        // below entirely for this window: it exists specifically to
        // absorb a window's own translucency, which is exactly what a
        // `blur = true` window wants to let through to `crate::blur`'s own
        // backdrop instead. See `WindowState::blur`'s doc comment.
        // `spitfire.rule({ backdrop = false })` skips it too.
        let skip_backdrop = {
            let state = self.decoration_state();
            state.blur || state.no_backdrop
        };

        // Sized to exactly the content geometry, drawn *behind* the
        // client's own content — see `WindowState::backdrop`'s doc comment
        // (shell/ssd.rs) for the real bug this papers over (a client
        // attaching a real-alpha buffer and relying on compositor blur
        // spitfire doesn't have).
        let backdrop_element = |location: Point<i32, Physical>, size: Size<i32, Logical>| {
            let mut state = self.decoration_state();
            state
                .backdrop
                .update((size.w.max(1), size.h.max(1)), BG_COLOR);
            WindowRenderElement::<R>::from(SolidColorRenderElement::from_buffer(
                &state.backdrop,
                location,
                scale,
                alpha,
                Kind::Unspecified,
            ))
        };

        let geo = SpaceElement::geometry(&self.0);
        // The window's on-screen rectangle (physical), title bar included
        // when spitfire draws one: what `spitfire.border.radius` rounds.
        let mut rect: Rectangle<f64, Physical> = Rectangle::new(
            location.to_f64() + geo.loc.to_f64().to_physical(scale),
            geo.size.to_f64().to_physical(scale),
        );
        let vec: Vec<WindowRenderElement<R>> =
            if self.decoration_state().is_ssd && !window_bbox.is_empty() {
                let window_geo = geo;

                let mut vec = {
                    let mut state = self.decoration_state();
                    state.header_bar.redraw(window_geo.size.w as u32);
                    AsRenderElements::<R>::render_elements::<WindowRenderElement<R>>(
                        &state.header_bar,
                        renderer,
                        location,
                        scale,
                        alpha,
                    )
                };

                let header = (scale.y * HEADER_BAR_HEIGHT as f64) as i32;
                location.y += header;
                rect = Rectangle::new(
                    location.to_f64() - Point::from((0.0, header as f64)),
                    (
                        window_geo.size.w as f64 * scale.x,
                        window_geo.size.h as f64 * scale.y + header as f64,
                    )
                        .into(),
                );

                let window_elements: Vec<WindowRenderElement<R>> =
                    AsRenderElements::render_elements(&self.0, renderer, location, scale, alpha);
                vec.extend(window_elements);
                if !skip_backdrop {
                    vec.push(backdrop_element(location, window_geo.size));
                }
                vec
            } else {
                let content_size = geo.size;
                let mut vec: Vec<WindowRenderElement<R>> =
                    AsRenderElements::render_elements(&self.0, renderer, location, scale, alpha);
                if !skip_backdrop {
                    vec.push(backdrop_element(location, content_size));
                }
                vec
            };

        let radius = self.decoration_state().corner_radius;
        let program = (radius > 0)
            .then(|| crate::clip::clip_program(renderer))
            .flatten();
        let Some(program) = program else {
            return vec.into_iter().map(C::from).collect();
        };
        self.clip_elements(vec, renderer, program, scale, rect, radius as f64 * scale.x)
            .into_iter()
            .map(C::from)
            .collect()
    }
}

impl WindowElement {
    /// `spitfire.border.radius`: clips the toplevel's own surfaces (not its
    /// popups) and spitfire's own solid fills for it (backdrop, title bar)
    /// to its rounded rectangle. Solid fills can't take a texture shader,
    /// so they become one-pixel textures of the same color, stretched.
    /// See `crate::clip`.
    fn clip_elements<R>(
        &self,
        elements: Vec<WindowRenderElement<R>>,
        renderer: &mut R,
        program: smithay::backend::renderer::gles::GlesTexProgram,
        scale: Scale<f64>,
        rect: Rectangle<f64, Physical>,
        radius: f64,
    ) -> Vec<WindowRenderElement<R>>
    where
        R: Renderer + ImportAll + ImportMem + ClipRenderer,
        R::TextureId: Send + Clone + Texture + 'static,
    {
        let mut tree = Vec::new();
        if let Some(surface) = self.wl_surface() {
            with_surface_tree_downward(
                &surface,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |surface, _, _| tree.push(Id::from_wayland_resource(surface)),
                |_, _, _| true,
            );
        }
        elements
            .into_iter()
            .map(|element| match element {
                WindowRenderElement::Window(surface) if tree.contains(surface.id()) => {
                    let dims = buffer_dimensions(surface.buffer());
                    let y_inverted = buffer_y_inverted(surface.buffer()).unwrap_or(false);
                    match dims {
                        Some(dims) => WindowRenderElement::Clipped(Clipped::new(
                            surface,
                            program.clone(),
                            scale,
                            rect,
                            radius,
                            dims,
                            y_inverted,
                        )),
                        None => WindowRenderElement::Window(surface),
                    }
                }
                WindowRenderElement::Decoration(solid) => {
                    let color = solid.color();
                    let px = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
                    let key = [px(color.b()), px(color.g()), px(color.r()), px(color.a())];
                    let buffer = {
                        let mut state = self.decoration_state();
                        match state.solid_textures.iter().find(|(k, _)| *k == key) {
                            Some((_, buffer)) => buffer.clone(),
                            None => {
                                let buffer = MemoryRenderBuffer::from_slice(
                                    &key,
                                    Fourcc::Argb8888,
                                    (1, 1),
                                    1,
                                    Transform::Normal,
                                    None,
                                );
                                if state.solid_textures.len() >= 8 {
                                    state.solid_textures.remove(0);
                                }
                                state.solid_textures.push((key, buffer.clone()));
                                buffer
                            }
                        }
                    };
                    let geometry = solid.geometry(scale);
                    let size = geometry.size.to_f64().to_logical(scale).to_i32_round();
                    match MemoryRenderBufferRenderElement::from_buffer(
                        renderer,
                        geometry.loc.to_f64(),
                        &buffer,
                        Some(solid.alpha()),
                        None,
                        Some(size),
                        Kind::Unspecified,
                    ) {
                        Ok(texture) => WindowRenderElement::ClippedBackdrop(Clipped::new(
                            texture,
                            program.clone(),
                            scale,
                            rect,
                            radius,
                            (1, 1).into(),
                            false,
                        )),
                        Err(_) => WindowRenderElement::Decoration(solid),
                    }
                }
                other => other,
            })
            .collect()
    }
}
