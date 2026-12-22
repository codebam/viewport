// SPDX-License-Identifier: GPL-3.0-or-later
//
// What one output draws, independent of what draws it.
//
// There are two backends — DRM with the Vulkan renderer, and winit with GLES —
// and until this existed only the first drew the desktop. The second showed
// windows on a flat colour, because the element list was assembled inside the
// DRM path against one concrete renderer. Nested is where most development
// happens, so "it looks nothing like the real thing" is expensive.
//
// The split is: [`Frame`] describes what should appear and is worked out with
// no renderer at all, and [`build`] turns that into elements using whichever
// renderer the backend has. Everything that needs a texture — importing the
// shell's buffer, a client's surface, the cursor image — happens on the second
// side, and everything that needs the compositor's state happens on the first.

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::texture::TextureRenderElement;
use smithay::backend::renderer::element::utils::{CropRenderElement, RescaleRenderElement};
use smithay::backend::renderer::element::{
    AsRenderElements as _, Element, Id, Kind, RenderElement, UnderlyingStorage,
};
use smithay::backend::renderer::utils::{
    CommitCounter, DamageSet, DamageSnapshot, OpaqueRegions, RendererSurfaceStateUserData,
};
use smithay::backend::renderer::{ImportAll, ImportDma, ImportMem, Renderer, RendererSuper};
use smithay::desktop::{LayerSurface, Window};
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{
    Buffer as BufferCoord, Logical, Physical, Point, Rectangle, Scale, Size, Transform,
};
use smithay::wayland::compositor::TraversalAction;

use crate::background_effect::{
    BackgroundEffectBudget, BackgroundEffectRenderElement, BackgroundEffectRenderer,
};
use crate::rounded::RoundedRenderElement;

smithay::backend::renderer::element::render_elements! {
    /// One Wayland surface and the framebuffer effect immediately behind it.
    pub SurfaceElement<R> where R: ImportAll + ImportMem + BackgroundEffectRenderer;
    Surface=WaylandSurfaceRenderElement<R>,
    BackgroundEffect=BackgroundEffectRenderElement,
}

smithay::backend::renderer::element::render_elements! {
    /// Everything one output draws.
    ///
    /// Generic over the renderer so both backends share it. The shell is not a
    /// Wayland client — it is a texture imported straight from WebKit's
    /// DMA-BUF — and a window may be cropped to the hole the shell drew for
    /// it, so no single element type covers the list.
    pub OutputElement<R> where R: ImportAll + ImportMem + BackgroundEffectRenderer;
    Surface=SurfaceElement<R>,
    CroppedSurface=CropRenderElement<SurfaceElement<R>>,
    /// A window with the corners of the shell's border cut out of it. Always
    /// cropped first, because rounding a window is also a promise that nothing
    /// of it is drawn outside the box the shell measured.
    RoundedSurface=RoundedRenderElement<CropRenderElement<SurfaceElement<R>>>,
    /// A window drawn smaller than it is: the overview, where every window on
    /// every workspace is on screen at once and no client is asked to resize
    /// itself into a thumbnail.
    ScaledSurface=RescaleRenderElement<CropRenderElement<SurfaceElement<R>>>,
    ScaledRoundedSurface=RescaleRenderElement<RoundedRenderElement<CropRenderElement<SurfaceElement<R>>>>,
    ScaledWholeSurface=RescaleRenderElement<SurfaceElement<R>>,
    Shell=TextureRenderElement<<R as RendererSuper>::TextureId>,
    /// A piece of the shell drawn above the windows: the frame around a
    /// floating window, or a dialog the shell put up.
    CroppedShell=CropRenderElement<TextureRenderElement<<R as RendererSuper>::TextureId>>,
    /// A side of a floating window's border, with the outside of the corner
    /// taken off it. Without this the square end of a rounded border paints
    /// the desktop's own background over whatever the window is floating
    /// above.
    RoundedShell=RoundedRenderElement<CropRenderElement<TextureRenderElement<<R as RendererSuper>::TextureId>>>,
    /// A compositor-owned memory buffer: the pointer image, and the kept last
    /// frame of a closing window (windowsOut). One variant for both, since the
    /// element type is the same and `render_elements!` derives one `From` per
    /// type.
    Memory=MemoryRenderBufferRenderElement<R>,
    /// Opaque replacement for a window whose rule forbids capture.
    Redaction=SolidColorRenderElement,
    /// The blur behind a piece of shell that asked to be glass. A shell region
    /// is not a surface, so it cannot ride inside `SurfaceElement` the way a
    /// client's blur does.
    BackgroundEffect=BackgroundEffectRenderElement,
}

/// The magnifier's transform on one element: scaled about the output's
/// corner by `zoom`, then pushed back so the region starts at that corner.
///
/// Smithay's `RescaleRenderElement` and `RelocateRenderElement` both forward
/// `underlying_storage`, which is the wrong answer for a *magnified* element:
/// the DRM compositor takes that storage as the buffer to put on a plane and
/// pairs it with this element's `src()` and scaled `geometry()`, so the
/// plane's source rectangle is the unscaled buffer while its destination is
/// `zoom` times larger than the picture in it — the window drawn at the
/// wrong size, or, for the cursor, a pointer the cursor-plane copy refuses
/// (it only copies at scale 1, so the magnified cursor silently falls back
/// or vanishes). See the analysis halves of this fix: magnified elements
/// must be composited, never scanned out.
///
/// This wrapper is the one place that rule is enforced. It keeps
/// Smithay's geometry and `damage_since` scaling — both of which the
/// damage tracker depends on — but declines the storage, so every
/// magnified frame is drawn through the primary plane the way a
/// composited frame always has been. `kind` is forwarded, so a cursor
/// still reports itself a cursor; what changes is that the cursor plane
/// is never offered a buffer it cannot take. The `udev` backend
/// additionally drops the cursor/overlay scanout flags while magnified,
/// which is the coarse half of the same fix for the elements that
/// reach the compositor by other routes.
#[derive(Debug)]
pub struct MagnifiedElement<E> {
    element: E,
    zoom: f64,
    offset: Point<i32, Physical>,
}

impl<E> MagnifiedElement<E> {
    pub fn from_element(element: E, zoom: f64, offset: Point<i32, Physical>) -> Self {
        Self {
            element,
            zoom,
            offset,
        }
    }

    /// The element's geometry scaled about the output's corner and pushed
    /// back by `offset` — the magnified destination. Shared with
    /// `damage_since`, which scales the same rectangle's damage the same
    /// way, so the two cannot disagree about where a band lands.
    fn scaled_geometry(&self, geometry: Rectangle<i32, Physical>) -> Rectangle<i32, Physical> {
        if !(self.zoom.is_finite() && self.zoom > 0.0) {
            return geometry;
        }
        let mut scaled: Rectangle<i32, Physical> = geometry
            .to_f64()
            .upscale(Scale::from(self.zoom))
            .to_i32_round();
        scaled.loc.x = scaled.loc.x.saturating_add(self.offset.x);
        scaled.loc.y = scaled.loc.y.saturating_add(self.offset.y);
        scaled
    }

    fn scaled_location(&self, location: Point<i32, Physical>) -> Point<i32, Physical> {
        if !(self.zoom.is_finite() && self.zoom > 0.0) {
            return location;
        }
        let mut scaled: Point<i32, Physical> = location
            .to_f64()
            .upscale(Scale::from(self.zoom))
            .to_i32_round();
        scaled.x = scaled.x.saturating_add(self.offset.x);
        scaled.y = scaled.y.saturating_add(self.offset.y);
        scaled
    }
}

impl<E: Element> Element for MagnifiedElement<E> {
    fn id(&self) -> &Id {
        self.element.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.element.current_commit()
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.scaled_location(self.element.location(scale))
    }

    fn src(&self) -> Rectangle<f64, BufferCoord> {
        self.element.src()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.scaled_geometry(self.element.geometry(scale))
    }

    fn transform(&self) -> Transform {
        self.element.transform()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        // Scaled about the element's own origin and otherwise forwarded,
        // exactly as Smithay's `RescaleRenderElement` does it. The damage
        // tracker adds `location()` back on, and `location()` here is
        // already the scaled, pushed-back location, so no further shift
        // belongs in the set: shifting by the offset here as well would
        // count it twice and put a band's damage on the wrong band at
        // every zoom but 1. `RelocateRenderElement` gets away with
        // forwarding damage unchanged for the same reason — the tracker
        // adds the relocated location. `to_i32_up` (floor the near edge,
        // ceil the far one) is what keeps the rounding of
        // `origin * zoom + rel * zoom` from losing a pixel at the seam.
        let zoom = if self.zoom.is_finite() && self.zoom > 0.0 {
            self.zoom
        } else {
            1.0
        };
        self.element
            .damage_since(scale, commit)
            .into_iter()
            .map(|rect| rect.to_f64().upscale(Scale::from(zoom)).to_i32_up())
            .collect()
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let zoom = if self.zoom.is_finite() && self.zoom > 0.0 {
            self.zoom
        } else {
            1.0
        };
        self.element
            .opaque_regions(scale)
            .into_iter()
            .map(|rect| rect.to_f64().upscale(Scale::from(zoom)).to_i32_round())
            .collect()
    }

    fn alpha(&self) -> f32 {
        self.element.alpha()
    }

    fn kind(&self) -> Kind {
        self.element.kind()
    }

    fn is_framebuffer_effect(&self) -> bool {
        self.element.is_framebuffer_effect()
    }
}

impl<R: Renderer, E: RenderElement<R>> RenderElement<R> for MagnifiedElement<E> {
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), R::Error> {
        self.element
            .draw(frame, src, dst, damage, opaque_regions, cache)
    }

    /// Declined, always: a magnified element's buffer is not the picture
    /// the plane would draw. See the type's header.
    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        None
    }

    fn capture_framebuffer(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        cache: &smithay::utils::user_data::UserDataMap,
    ) -> Result<(), R::Error> {
        self.element.capture_framebuffer(frame, src, dst, cache)
    }
}

smithay::backend::renderer::element::render_elements! {
    /// What actually reaches the screen: an [`OutputElement`], possibly with
    /// the magnifier's transform on top of it.
    ///
    /// A second enum rather than another variant of the first, and it has to
    /// be: a variant holding `OutputElement<R>` transformed would
    /// make `OutputElement` contain itself, which is a type of infinite size.
    /// Wrapping the finished list once is also the only place the transform
    /// can honestly go — the magnifier magnifies *the screen*, which means
    /// every element of it, in the order they were already going to be drawn,
    /// including the pointer. A magnifier that left the pointer out would draw
    /// a cursor somewhere other than over the thing it is pointing at, which
    /// is the one thing this feature exists to get right.
    pub ScreenElement<R> where R: ImportAll + ImportMem + BackgroundEffectRenderer;
    Plain=OutputElement<R>,
    /// Scaled about the output's corner and then pushed back, which together
    /// are "show this region, filling the screen". One wrapper rather than
    /// Smithay's `Rescale`+`Relocate` pair because those forward
    /// `underlying_storage` and a magnified buffer must never be scanned
    /// out — see [`MagnifiedElement`].
    Magnified=MagnifiedElement<OutputElement<R>>,
}

/// The pointer image, resolved but not yet imported.
#[derive(Default)]
pub enum Cursor {
    /// Nothing to draw: a client asked for the pointer to be hidden, or it is
    /// on another output.
    #[default]
    Hidden,
    /// A client's own surface, and the hotspot it declared.
    Surface(WlSurface, Point<i32, Physical>),
    /// A themed image, already loaded, and where it goes.
    Image(crate::cursor::Image, Point<i32, Physical>),
}

/// The shell's frame: one buffer spanning the whole output layout.
pub struct Shell {
    /// The compositor's own copy — see `ViewportState::import_shell_frame`.
    pub buffer: Dmabuf,
    /// Minus this output's position, so an output at x=2560 shows the part of
    /// the buffer starting there.
    pub location: Point<f64, Physical>,
    /// What changed since the last frame. Without it a stable element id means
    /// the tracker is told nothing ever changes and the output goes quiet.
    pub damage: DamageSnapshot<i32, BufferCoord>,
    /// Stable for the life of the compositor, for the same reason.
    pub id: Id,
}

/// One layer surface and its renderer-independent policy.
pub struct LayerFrame {
    pub layer: LayerSurface,
    pub location: Point<i32, Physical>,
    /// Namespace rule policy resolved before renderer borrowing begins.
    pub policy: crate::layer::Policy,
    /// Stable identity and complete surface-tree bounds used when capture is
    /// denied. Bounds include subsurfaces and layer-shell popups.
    pub capture_redaction: (Id, Rectangle<i32, Physical>),
}

/// One window, and everything about drawing it that is not the window itself.
pub struct WindowFrame {
    pub window: Window,
    /// The window's live popups and their offsets from it, walked once for
    /// the presented round by `round_window_snapshot`. Drawn unclipped over
    /// the window's hole, in this order, before the border sides and the
    /// window's own surface.
    pub popups: Vec<(
        smithay::desktop::PopupKind,
        Point<i32, smithay::utils::Logical>,
    )>,
    pub location: Point<i32, Physical>,
    /// The hole the shell drew, which the surface is cropped to.
    pub clip: Option<Rectangle<i32, Physical>>,
    /// The window's own top-left corner, which is what a shrunken window is
    /// scaled about.
    ///
    /// Not `location`: that is where the *surface* starts, and a client drawing
    /// its own shadows starts its surface outside its window — 26 pixels out on
    /// every side, for the ones in this session's log. Scaling about the
    /// surface origin moves a thumbnail up and left by the shadow times one
    /// minus the scale, which is a strip of window hanging outside the box the
    /// shell drew for it.
    pub origin: Point<i32, Physical>,
    /// Drawn this much smaller than the client actually is, about the window's
    /// own top-left corner.
    ///
    /// The overview is the whole reason it exists: every window on every
    /// workspace at once, without asking a client to resize itself into a
    /// thumbnail — which many would refuse, having a minimum size larger than
    /// one. 1.0 for everything else.
    pub scale: f64,
    /// What the shell asked this window to be drawn at, 0.0 to 1.0.
    pub opacity: f32,
    /// The current rule asks this window's surfaces to be drawn with the
    /// framebuffer blur behind them, whether or not the client asked — the
    /// same effect a background-effect client gets. The shell resolves the
    /// rule and sends it per window, like `opacity`.
    pub blur: bool,
    /// `Some` only for a private window. The rectangle includes its surface
    /// tree, popups and frame, already transformed into output coordinates.
    pub redaction: Option<(Id, Rectangle<i32, Physical>)>,
    /// The shell's border around this window, drawn immediately above it: the
    /// four sides, and not the middle.
    ///
    /// Only for a window that is over another one — a floating window — where
    /// the border falls inside the window beneath and would otherwise be
    /// covered by that client's surface. Above *this* window rather than above
    /// everything, so two floating windows stack the way they are stacked: the
    /// lower one's border stays under the upper one's surface, which is where
    /// it belongs.
    pub overlay: Vec<(Id, Rectangle<i32, Physical>)>,
    /// The corners of the same border, drawn immediately *below* this window
    /// and above the ones it is stacked over.
    ///
    /// Below rather than above, which is the whole difference between these
    /// and `overlay`: a side is outside the client's rectangle and a corner is
    /// inside it — see [`crate::rounded::cutaway`] — so drawing one in front
    /// a square of desktop over the corner of the client it belongs to.
    /// One id and the wedges to draw with it — the parts of the hole the
    /// border's curve crosses into, and nothing else. Empty for a square
    /// window, or one with nothing lifted above anything. Shared rather than
    /// owned: the wedges are the cached [`crate::rounded::corner_wedges`]
    /// answer, and a window nobody is dragging hands out the same list every
    /// frame.
    pub corners: Option<(Id, crate::rounded::Shape)>,
    /// The box the shell drew for this window, and the corner radius to cut
    /// out of it — both in physical pixels on this output.
    ///
    /// `None` for a square window, which is a radius of zero, a fullscreen
    /// window, or a build talking to a shell that does not round anything.
    /// The rectangle is the window's own box rather than its surface: a
    /// client with shadows draws well outside the frame, and it is the frame
    /// that has corners.
    pub rounded: Option<(Rectangle<i32, Physical>, i32)>,
    /// The same for `overlay`: the frame the shell drew and the radius on the
    /// *outside* of its border. A border side is a straight band, so the end
    /// of one is the outside of a corner — the desktop's own background, sent
    /// over whatever this window is floating above unless it is cut off here.
    pub overlay_rounded: Option<(Rectangle<i32, Physical>, i32)>,
}

/// One closing window's kept frame, ready to draw on this output: the buffer
/// of its last pixels, where its box sat (physical, output-relative), the
/// logical size it is drawn at, and the fade's current alpha, zoom and slide.
/// Worked out by the frame builder from `crate::ghost::Ghost`, which holds the
/// same picture in global coordinates until its fade is spent.
pub struct GhostDraw {
    pub buffer: MemoryRenderBuffer,
    pub location: Point<f64, Physical>,
    pub size: Size<i32, Logical>,
    pub src: Rectangle<f64, Logical>,
    pub id: Id,
    pub alpha: f32,
    /// Multiplier on the drawn size, about the ghost's own centre (a zoom).
    pub scale: f64,
    /// Physical pixels to shift along x (a slide).
    pub dx: f64,
}

/// One piece of the shell drawn above the windows, and the blur under it.
///
/// The first id names the shell texture; the optional pair is the blur effect
/// under it — its own id, and the commit its damage is keyed on. The blur id is
/// never the overlay's: the damage tracker keys `needs_capture` by id, so
/// sharing one would ask the shell texture to capture the framebuffer.
pub type OverlayElement = (
    Id,
    Rectangle<i32, Physical>,
    Option<(Id, smithay::backend::renderer::utils::CommitCounter)>,
);

/// What one output should show.
///
/// Worked out without a renderer, so the compositor's state is read once and
/// the backend does not need access to it while its renderer is borrowed.
#[derive(Default)]
pub struct Frame {
    /// Front to back within each group.
    pub layers_above: Vec<LayerFrame>,
    /// The windows on this output, front to back.
    pub windows: Vec<WindowFrame>,
    /// Closing windows fading out over their last frame, drawn above the
    /// windows they were part of. See `crate::ghost`.
    pub ghosts: Vec<GhostDraw>,
    /// Per-popup fade-in alpha (fadePopups), by popup surface `ObjectId` — not
    /// `protocol_id()`, which every client numbers from 1. A popup not listed
    /// is fully drawn. See `crate::fade`.
    pub popup_alphas: std::sync::Arc<std::collections::HashMap<ObjectId, f32>>,
    pub layers_below: Vec<LayerFrame>,
    /// The page that runs the desktop. Windows are holes in it, and
    /// `overlay` is cropped out of it.
    pub shell: Option<Shell>,
    /// Other pages, drawn at the same depth as the desktop and each at its own
    /// corner.
    ///
    /// `--url` on a session with more than one monitor is the only thing that
    /// produces one: the page asked for takes the first screen while the
    /// desktop takes the rest. They do not overlap, so their order between
    /// themselves does not matter.
    pub pages: Vec<Shell>,
    /// A terminal drawn as the wallpaper, and where this output starts in it.
    ///
    /// Under the shell rather than over it, which is the only place it can go:
    /// the shell's buffer carries the bar, the taskbar and every window frame,
    /// so anything drawn on top of it hides the desktop. It shows through
    /// because the page stops painting its own background once the compositor
    /// tells it there is something behind — see `Config::background_terminal`.
    ///
    /// One surface across the whole layout, like the shell, which is why this
    /// carries a location: an output at x=2560 shows the part of the terminal
    /// starting there.
    pub background: Option<(WlSurface, Point<i32, Physical>)>,
    /// The part of the shell to draw *above* the windows, in this output's
    /// physical coordinates, and nothing if there is none.
    ///
    /// The shell is one buffer under everything, so this is how anything it
    /// draws can be in front: the same texture, once per rectangle, cropped to
    /// the piece that belongs on top. A notification and a chooser can be up
    /// at the same time, which is why it is a list.
    ///
    /// The third element is the blur to draw under this rectangle, when the
    /// shell asked for that; see [`OverlayElement`]. It rides beside the
    /// rectangle rather than in a list of its own so the two cannot come apart.
    pub overlay: Vec<OverlayElement>,
    pub cursor: Cursor,
    /// The wait before the frame that replaces the one drawn here, when that
    /// pointer image is animated: the delay the cursor theme asked for, already
    /// clamped to this output's own refresh (see `cursor_for`, which is the
    /// only place that knows which head is being drawn).
    ///
    /// Carried on the frame rather than applied while it is built: a frame is
    /// built for a screencopy or a portal capture as well as for a screen, and
    /// a capture must not start the desktop's animation. Only a backend that
    /// actually hands the frame to a display arms this.
    pub cursor_deadline: Option<std::time::Duration>,
    /// Whether this frame shows a ghost or `fadeDim`/`fadePopups` ease still
    /// in flight — a close fade mid-flight, a queued close not yet
    /// photographed, or a dim/popup fade not yet settled.
    ///
    /// Carried the way `cursor_deadline` is: resolved where the fades are
    /// sampled, applied only by a backend that actually hands the frame to a
    /// display, so a screencopy building the same frame cannot start the
    /// desktop's fade pacing. `true` asks that backend for one more frame in
    /// a refresh period; it is the whole of the contract, and the timer it
    /// arms stops itself the first frame nothing is in flight.
    pub fade_in_flight: bool,
    /// The magnified region, when the magnifier is on and the pointer is on
    /// this output. See [`crate::magnify`] — the short version is that this
    /// changes what is drawn and changes nothing about where the pointer is.
    pub magnify: Option<crate::magnify::View>,
    /// This output's own rectangle in the layout, in logical coordinates.
    ///
    /// The rest of this frame is output-local and physical, which is what the
    /// renderer wants. A text input's popup is not: the caret an input method
    /// is told about is a logical surface coordinate, and the screen it has to
    /// stay on is this rectangle. See `crate::text::text_input_popup_origin`.
    pub output_geometry: Rectangle<i32, Logical>,
    pub scale: f64,
    /// The lock screen for this output, if the session is locked.
    ///
    /// When present it is the only thing drawn apart from the pointer: the
    /// protocol's guarantee is that nothing else can be seen, and a lock
    /// screen the desktop shows through is not one.
    pub lock: Option<WlSurface>,
    /// Locked with no surface for this output yet — the locker has not drawn,
    /// or has died. Black, because showing the desktop instead would be a way
    /// past the lock.
    ///
    /// Also set while the outputs are blanked with no lock up — an idle
    /// blank, and the black phase of `idle.lock_delay`, which is a blank the
    /// lock lands after. The panel is off in that window on the DRM backend
    /// and never drawn there; on the backends with no panel to turn off the
    /// black frame is the blank, for captures most of all: a screencopy
    /// composited from a desktop frame during the delay would hand back
    /// pixels nobody can see.
    pub locked_blank: bool,
    /// The shell is drawing the lock screen, and it covers this output.
    ///
    /// The other way a locked screen has something on it, and the only one
    /// that uses `shell`: the page draws the lock screen into the same buffer
    /// it draws the desktop into, so this says "draw that buffer and nothing
    /// else" rather than naming a surface of its own.
    ///
    /// Per output, and false for an output the shell's rectangle does not
    /// cover — a monitor plugged in a moment ago, or the one a `--url` page
    /// took on a multi-monitor desk. That screen is black instead. There is no
    /// third option: the page cannot paint a lock screen where it is not
    /// drawing, and leaving the desktop on the monitor it does not cover would
    /// be the lock screen on one screen and the email client on the other.
    pub shell_lock: bool,
}

/// Turn a [`Frame`] into elements, front to back.
///
/// The order is the whole layering policy: pointer, then anything on an
/// overlay or top layer, then the windows, then bottom and background layers,
/// then the shell behind all of it. Hit-testing follows the same order, which
/// is what makes "the click went to what you can see" fall out rather than
/// being computed separately.
pub fn build<R>(frame: &Frame, renderer: &mut R) -> Vec<ScreenElement<R>>
where
    R: Renderer + ImportAll + ImportMem + ImportDma + BackgroundEffectRenderer,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    let mut effects = BackgroundEffectBudget::default();
    build_for(frame, renderer, false, &mut effects)
}

/// Turn a frame into capture elements, replacing private windows with black.
pub fn build_capture<R>(frame: &Frame, renderer: &mut R) -> Vec<ScreenElement<R>>
where
    R: Renderer + ImportAll + ImportMem + ImportDma + BackgroundEffectRenderer,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    let mut effects = BackgroundEffectBudget::default();
    build_capture_with_budget(frame, renderer, &mut effects)
}

pub(crate) fn build_capture_with_budget<R>(
    frame: &Frame,
    renderer: &mut R,
    effects: &mut BackgroundEffectBudget,
) -> Vec<ScreenElement<R>>
where
    R: Renderer + ImportAll + ImportMem + ImportDma + BackgroundEffectRenderer,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    build_for(frame, renderer, true, effects)
}

fn build_for<R>(
    frame: &Frame,
    renderer: &mut R,
    capture: bool,
    effects: &mut BackgroundEffectBudget,
) -> Vec<ScreenElement<R>>
where
    R: Renderer + ImportAll + ImportMem + ImportDma + BackgroundEffectRenderer,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    let elements = layers(frame, renderer, capture, effects);
    // The magnifier, applied to the finished list rather than woven through
    // the assembly above. Two reasons: the transform is the same for every
    // element, including the ones the lock screen path returns early with —
    // somebody has to be able to read the password prompt — and doing it here
    // means nothing in the six hundred lines that build the desktop has to
    // know the feature exists. See `crate::magnify`.
    let Some(view) = frame.magnify.filter(|view| view.zoom > 1.0) else {
        return elements.into_iter().map(ScreenElement::from).collect();
    };
    let offset = view.offset_physical(frame.scale);
    elements
        .into_iter()
        .map(|element| {
            // Scaled about the output's own corner, so the arithmetic is a
            // multiplication and the pushback below is a constant. Scaling
            // about the region's origin instead would leave that origin
            // fixed, which is the one point that must *move* — to the corner.
            // [`MagnifiedElement`] declines `underlying_storage`, so no
            // magnified element — window or cursor — is ever handed to a
            // DRM plane with its unscaled buffer; it is composited.
            ScreenElement::from(MagnifiedElement::from_element(element, view.zoom, offset))
        })
        .collect()
}

/// The desktop, front to back, before the magnifier.
fn layers<R>(
    frame: &Frame,
    renderer: &mut R,
    capture: bool,
    effects: &mut BackgroundEffectBudget,
) -> Vec<OutputElement<R>>
where
    R: Renderer + ImportAll + ImportMem + ImportDma + BackgroundEffectRenderer,
    // MemoryRenderBufferRenderElement keeps per-renderer textures in a shared
    // map, so the cursor path needs the texture to cross threads even though
    // nothing here does.
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    let scale = frame.scale;
    let mut elements: Vec<OutputElement<R>> = Vec::new();

    // Locked: the lock screen and the pointer, and nothing else. Returning
    // early is the guarantee — there is no ordering of the desktop that would
    // also be safe.
    //
    // Two things can be the lock screen. `lock` is an external locker's
    // surface, one per output, drawn at the output's origin. `shell_lock` is
    // the page drawing one into its own buffer, which is the same buffer the
    // desktop is in — so it is drawn here through the same element the bottom
    // of this function would have used, and *only* here, with nothing else in
    // the list. Whether that flag may be set at all is
    // `lock_screen_is_drawing`, which is where the argument about failing
    // closed is written down.
    //
    // The pointer is drawn over both, which it was not before: an external
    // locker draws its own or hides it, and the shell's lock screen has a
    // password box that has to be clickable. Nothing else is, so a cursor
    // cannot point at anything it should not.
    if frame.locked_blank || frame.lock.is_some() {
        // A capture carries neither the lock screen nor the pointer.
        // `window_elements` answers an empty list while the session is locked,
        // and an output capture is the same picture at a wider angle: a
        // recorder that kept a share running across a lock would otherwise
        // stream the lock surface — and with it the password box being typed
        // into — and the cursor over it, which shows which keys are being
        // tapped. An empty list is what the caller composites as a black
        // frame, the same answer a window share gives.
        //
        // Inside this branch and not above it: above, an empty list would be
        // the answer for every capture of an *unlocked* desktop too, which is
        // a screenshot or a screen share of a black screen.
        if capture {
            return elements;
        }
        push_cursor(&mut elements, frame, renderer, scale, effects);
        if let Some(surface) = frame.lock.as_ref() {
            elements.extend(
                render_surface_tree(
                    renderer,
                    surface,
                    Point::from((0, 0)),
                    scale,
                    1.0,
                    Kind::Unspecified,
                    effects,
                )
                .into_iter()
                .map(OutputElement::from),
            );
        } else if frame.shell_lock {
            if let Some(shell) = frame.shell.as_ref() {
                if let Some(element) = shell_element(renderer, shell, shell.id.clone()) {
                    elements.push(OutputElement::from(element));
                }
            }
        }
        return elements;
    }

    push_cursor(&mut elements, frame, renderer, scale, effects);

    // Import the shell's DMA-BUF once for the unlocked pass and clone the
    // texture handle across overlay rects, border sides, corners, and the base
    // shell element instead of re-entering `renderer.import_dmabuf`.
    let shell_texture = frame
        .shell
        .as_ref()
        .and_then(|shell| import_shell_texture(renderer, shell));
    let mut surface_buf: Vec<SurfaceElement<R>> = Vec::new();

    for layer in &frame.layers_above {
        push_layer(
            &mut elements,
            layer,
            renderer,
            frame.output_geometry,
            scale,
            capture,
            effects,
        );
    }

    // A dialog the shell put up, above every window.
    //
    // The same buffer as the copy at the bottom — there is only one — drawn
    // again and cropped to the part that has to be in front. A chooser asking
    // which window to share cannot be behind the windows it is asking about,
    // and the shell has no way to be in front on its own.
    if let (Some(shell), Some(texture)) = (frame.shell.as_ref(), shell_texture.as_ref()) {
        // Asked once for the whole list rather than per rectangle: the answer
        // cannot change between them, and on the render path the call is a
        // user-data lookup.
        let effects_available = renderer.background_effects_available();
        for (id, crop, blur) in &frame.overlay {
            let element = shell_element_from_texture(renderer, shell, texture.clone(), id.clone());
            // Cropped away to nothing is a notification on another monitor,
            // not a fault.
            if let Some(cropped) = CropRenderElement::from_element(element, scale, *crop) {
                elements.push(OutputElement::from(cropped));
            }
            // The glass under the page: blur the windows behind this piece of
            // shell, then let its own pixels go over. The shell is not a client
            // and cannot ask for itself, so the region came over the socket.
            //
            // Pushed *after* the crop, not before: this list is front to back,
            // so the effect must come later to sit underneath. An effect pushed
            // first is drawn last, captures the texture above it, and blurs the
            // bar's own text. The client path in `render_surface_tree_with_effect`
            // orders a surface and its effect the same way round.
            if let Some((blur_id, commit)) = blur.as_ref().filter(|_| effects_available) {
                // The frame's effect budget is what keeps a shell.overlay full
                // of screen-sized blur rectangles from allocating an offscreen
                // capture for every one of them. No budget left: the overlay is
                // drawn without its glass, exactly as on a renderer whose
                // effects are unavailable.
                if let Some(effect) =
                    crate::background_effect::BackgroundEffectRenderElement::for_shell(
                        blur_id.clone(),
                        *crop,
                        *commit,
                        effects,
                    )
                {
                    elements.push(OutputElement::from(effect));
                }
            }
        }
    }

    // Closing windows over their last frame, above the windows they were part
    // of and below the shell's dialogs. A capture draws them too: a recording
    // of a desktop should show the close it showed the user.
    push_ghosts(&mut elements, frame, renderer, scale);

    for WindowFrame {
        window,
        popups,
        location,
        origin,
        clip,
        scale: window_scale,
        opacity: frame_opacity,
        blur,
        redaction,
        overlay,
        corners,
        rounded,
        overlay_rounded,
    } in &frame.windows
    {
        if capture {
            if let Some((id, geometry)) = redaction {
                if !geometry.is_empty() {
                    elements.push(OutputElement::from(SolidColorRenderElement::new(
                        id.clone(),
                        *geometry,
                        smithay::backend::renderer::utils::CommitCounter::default(),
                        smithay::backend::renderer::Color32F::from([0.0, 0.0, 0.0, 1.0]),
                        Kind::Unspecified,
                    )));
                }
                continue;
            }
        }
        // Popups first and unclipped, drawn over everything below.
        //
        // A menu overflows the window that opened it — that is what a menu is
        // — and the crop describes the hole the shell drew for the *window*.
        // Cropping the popup to it cuts a Firefox menu off at the window edge,
        // or removes it entirely when it opens past one.
        //
        // The list comes from the presented round's snapshot: one
        // `popups_for_surface` walk for the round, not one per output here and
        // another in the frame builder.
        use smithay::reexports::wayland_server::Resource as _;
        use smithay::wayland::seat::WaylandFocus as _;
        let geometry = window.geometry();
        for (popup, offset) in popups {
            // The same arithmetic Smithay uses inside
            // `Window::render_elements`, including the window's own
            // geometry offset — a client with shadows draws its window
            // inside a larger surface, and a menu is anchored to the
            // window.
            let asked = *location
                + (geometry.loc + *offset - popup.geometry().loc)
                    .to_f64()
                    .to_physical(scale)
                    .to_i32_round();
            // An input method's candidate list is the one popup with no
            // positioner: `popups_for_surface` reports the caret as its
            // offset and `PopupKind::geometry` reports the caret again, so
            // the arithmetic above cancels and the list lands at the
            // window's corner — off the screen when the window's corner is
            // near an edge. `crate::text` places it at the caret and holds
            // it inside this output instead — and only draws it here when
            // the caret is on this output, so a window straddling two
            // monitors gets one list rather than one clamped into each.
            let at = match input_method_popup_placement(
                popup,
                *location,
                geometry.size,
                frame.output_geometry,
                scale,
            ) {
                PopupPlacement::At(at) => at,
                PopupPlacement::Smithay => asked,
                PopupPlacement::Elsewhere => continue,
            };
            // fadePopups: a popup eases in over its leaf's duration. The
            // alpha was worked out by the frame builder, which is where
            // the state the fade reads lives.
            let popup_alpha = frame
                .popup_alphas
                .get(&popup.wl_surface().id())
                .copied()
                .unwrap_or(1.0);
            surface_buf.clear();
            render_surface_tree_with_effect(
                renderer,
                popup.wl_surface(),
                at,
                scale,
                popup_alpha,
                Kind::Unspecified,
                // A menu over a blurred window blurs too: the popup
                // inherits the rule the window was drawn under, so the
                // glass does not end at the window's own surface.
                *blur,
                effects,
                &mut surface_buf,
            );
            // Shrunk with the window it belongs to. Uncropped still — a
            // menu is entitled to overflow its window — but a full-size
            // menu over a thumbnail belongs to neither.
            if (*window_scale - 1.0).abs() > f64::EPSILON {
                elements.extend(surface_buf.drain(..).map(|element| {
                    OutputElement::from(RescaleRenderElement::from_element(
                        element,
                        *origin,
                        *window_scale,
                    ))
                }));
            } else {
                elements.extend(surface_buf.drain(..).map(OutputElement::from));
            }
        }

        // This window's border, above the windows it is stacked over and below
        // its own surface's popups. The sides only: the middle is the client,
        // and the shell's buffer has the desktop behind it rather than a hole.
        // Pushed after popups (front-to-back order) so menus opening across a
        // floating window's edge are never painted over by the border stripe.
        if let (Some(shell), Some(texture)) = (frame.shell.as_ref(), shell_texture.as_ref()) {
            for (id, side) in overlay {
                let element =
                    shell_element_from_texture(renderer, shell, texture.clone(), id.clone());
                let Some(cropped) = CropRenderElement::from_element(element, scale, *side) else {
                    continue;
                };
                match overlay_rounded {
                    Some((rect, radius)) => {
                        // `within`, not the window cut: a side is a piece of
                        // the shell's buffer, and past the frame's antialiased
                        // outer arc that buffer is whatever the page drew
                        // behind the frame — over another window, wallpaper.
                        // The staircase stays a hair inside the arc rather
                        // than a hair past it.
                        if let Some(rounded) = RoundedRenderElement::from_element_within(
                            cropped, scale, *rect, *radius,
                        ) {
                            elements.push(OutputElement::from(rounded));
                        }
                    }
                    None => elements.push(OutputElement::from(cropped)),
                }
            }
        }

        // The window's own surface tree, without its popups: Smithay's
        // `Window::render_elements` draws those as well, and the copy above is
        // the one that is not cropped — leaving both is a menu drawn twice.
        //
        // X11 windows keep the Smithay path, which has no popups of its own to
        // duplicate: an X11 menu is a separate override-redirect window. They
        // also keep it because it carries no per-surface effect metadata for
        // a forced blur to hang off — an X11 window asked for none.
        let alpha = frame_opacity.clamp(0.0, 1.0);
        let surfaces: Vec<SurfaceElement<R>> = {
            let mut out = std::mem::take(&mut surface_buf);
            out.clear();
            match window.wl_surface() {
                Some(surface) if window.toplevel().is_some() => render_surface_tree_with_effect(
                    renderer,
                    &surface,
                    *location,
                    scale,
                    alpha,
                    Kind::Unspecified,
                    // The rule's answer, the same effect a client's
                    // `ext-background-effect-v1` request gets, whether or not
                    // this one asked: `render_surface_tree_with_effect` drops it
                    // where the renderer cannot draw the effect.
                    *blur,
                    effects,
                    &mut out,
                ),
                _ => out.extend(
                    window
                        .render_elements::<WaylandSurfaceRenderElement<R>>(
                            renderer,
                            *location,
                            scale.into(),
                            alpha,
                        )
                        .into_iter()
                        .map(SurfaceElement::from),
                ),
            }
            out
        };
        let mut surfaces = surfaces;

        // Cropped first and scaled after, which is the order the shell's
        // arithmetic assumes: it sends the clip in the window's own unscaled
        // coordinates, because that is the only space the client's buffer
        // means anything in.
        //
        // Scaled about the window's own corner, so a thumbnail shrinks toward
        // where the shell put it rather than toward the origin of the screen.
        let shrink = (*window_scale - 1.0).abs() > f64::EPSILON;

        // Rounded windows take one path for both, because rounding already
        // implies cropping: the corner is cut out of the box the shell drew,
        // and anything of the client outside that box — a shadow, a client
        // half off its column — is not part of a window with corners.
        if let Some((rect, radius)) = rounded {
            let crop = clip.unwrap_or(*rect);
            elements.extend(surfaces.drain(..).filter_map(|surface| {
                let cropped = crop_surface_element(surface, scale, crop)?;
                let rounded = RoundedRenderElement::from_element(cropped, scale, *rect, *radius)?;
                Some(if shrink {
                    OutputElement::from(RescaleRenderElement::from_element(
                        rounded,
                        *origin,
                        *window_scale,
                    ))
                } else {
                    OutputElement::from(rounded)
                })
            }));
        } else {
            match (clip, shrink) {
                // Cropped to the hole the shell drew. Without this a window
                // mid-animation, or one scrolled half off its column, covers the
                // bar and the wallpaper with its own background.
                (Some(clip), false) => elements.extend(surfaces.drain(..).filter_map(|surface| {
                    crop_surface_element(surface, scale, *clip).map(OutputElement::from)
                })),
                (Some(clip), true) => elements.extend(surfaces.drain(..).filter_map(|surface| {
                    crop_surface_element(surface, scale, *clip).map(|cropped| {
                        OutputElement::from(RescaleRenderElement::from_element(
                            cropped,
                            *origin,
                            *window_scale,
                        ))
                    })
                })),
                (None, false) => elements.extend(surfaces.drain(..).map(OutputElement::from)),
                (None, true) => elements.extend(surfaces.drain(..).map(|surface| {
                    OutputElement::from(RescaleRenderElement::from_element(
                        surface,
                        *origin,
                        *window_scale,
                    ))
                })),
            }
        }
        surface_buf = surfaces;

        // The corners of this window's border, under its own surface and over
        // the windows it is stacked above.
        //
        // The sides above cannot carry these: they stop at the hole, and the
        // curve of the border crosses into it. Drawn behind the client so the
        // part of each square the client actually fills stays the client —
        // what shows is the sliver its rounded corner leaves, which is the
        // border, and which without this is the window underneath.
        if let (Some(shell), Some(texture), Some((id, wedges))) =
            (frame.shell.as_ref(), shell_texture.as_ref(), corners)
        {
            // Bounded first, so the texture is not carried around whole, and
            // then cut to the wedges: what is drawn is the curve of the
            // border and not the hole it curves into. The hole in the shell's
            // buffer is the desktop's own background, and this is drawn over
            // whatever the window is lifted above.
            if let Some(bounds) = bounding(wedges) {
                let element =
                    shell_element_from_texture(renderer, shell, texture.clone(), id.clone());
                if let Some(cropped) = CropRenderElement::from_element(element, scale, bounds) {
                    if let Some(rounded) =
                        crate::rounded::RoundedRenderElement::from_bands(cropped, scale, wedges)
                    {
                        elements.push(OutputElement::from(rounded));
                    }
                }
            }
        }
    }

    for layer in &frame.layers_below {
        push_layer(
            &mut elements,
            layer,
            renderer,
            frame.output_geometry,
            scale,
            capture,
            effects,
        );
    }

    // The shell itself, under everything. Every window is a hole in it.
    if let (Some(shell), Some(texture)) = (frame.shell.as_ref(), shell_texture) {
        let element = shell_element_from_texture(renderer, shell, texture, shell.id.clone());
        elements.push(OutputElement::from(element));
    }
    // And any page beside it — a `--url` page on the first monitor while the
    // desktop has the rest. At the same depth, because they cover different
    // screens; a window over one of them is still a hole in the desktop, which
    // is drawn above this and covers none of the page's screen.
    for page in &frame.pages {
        if let Some(element) = shell_element(renderer, page, page.id.clone()) {
            elements.push(OutputElement::from(element));
        }
    }

    // The wallpaper terminal, under even that.
    //
    // Last in the list is furthest back, so this is the only thing on the
    // screen the shell is in front of — and it is drawn at all only because
    // the shell has been told to leave its own background transparent.
    if let Some((surface, location)) = frame.background.as_ref() {
        surface_buf.clear();
        render_surface_tree_with_effect(
            renderer,
            surface,
            *location,
            scale,
            1.0,
            Kind::Unspecified,
            false,
            effects,
            &mut surface_buf,
        );
        elements.extend(surface_buf.drain(..).map(OutputElement::from));
    }

    elements
}

// The frame's own geometry joins the renderer and the frame's policy here;
// splitting the tail into a struct would only rename the argument list.
#[allow(clippy::too_many_arguments)]
fn push_layer<R>(
    elements: &mut Vec<OutputElement<R>>,
    frame: &LayerFrame,
    renderer: &mut R,
    output: Rectangle<i32, Logical>,
    scale: f64,
    capture: bool,
    effects: &mut BackgroundEffectBudget,
) where
    R: Renderer + ImportAll + ImportMem + ImportDma + BackgroundEffectRenderer,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    if capture && !frame.policy.capture {
        let (id, geometry) = &frame.capture_redaction;
        elements.push(OutputElement::from(SolidColorRenderElement::new(
            id.clone(),
            *geometry,
            smithay::backend::renderer::utils::CommitCounter::default(),
            smithay::backend::renderer::Color32F::from([0.0, 0.0, 0.0, 1.0]),
            Kind::Unspecified,
        )));
        return;
    }

    elements.extend(
        layer_elements(
            renderer,
            &frame.layer,
            frame.location,
            output,
            scale,
            frame.policy.opacity.clamp(0.0, 1.0),
            frame.policy.blur,
            effects,
        )
        .into_iter()
        .map(OutputElement::from),
    );
}

#[derive(Default)]
struct NodeLocationStack {
    depth: usize,
    root: Point<f64, Physical>,
    nested: Vec<Point<f64, Physical>>,
}

impl NodeLocationStack {
    fn push(&mut self, location: Point<f64, Physical>) {
        if self.depth == 0 {
            self.root = location;
        } else {
            self.nested.push(location);
        }
        self.depth += 1;
    }

    fn last(&self) -> Option<Point<f64, Physical>> {
        match self.depth {
            0 => None,
            1 => Some(self.root),
            _ => self.nested.last().copied(),
        }
    }

    fn pop(&mut self) {
        if self.depth == 0 {
            return;
        }
        self.depth -= 1;
        if self.depth >= 1 {
            self.nested.pop();
        }
    }
}

/// Render a Wayland surface tree and put each requested framebuffer effect
/// directly behind the surface that owns it.
///
/// Smithay's helper returns only imported surface elements, so it loses the
/// `WlSurface`/cached-state association needed to insert the second element.
/// This is the same traversal and placement, retaining that association for
/// one extra step.
pub(crate) fn render_surface_tree<R>(
    renderer: &mut R,
    surface: &WlSurface,
    location: Point<i32, Physical>,
    scale: f64,
    alpha: f32,
    kind: Kind,
    effects: &mut BackgroundEffectBudget,
) -> Vec<SurfaceElement<R>>
where
    R: Renderer + ImportAll + ImportMem + BackgroundEffectRenderer,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    let mut surfaces = Vec::new();
    render_surface_tree_with_effect(
        renderer,
        surface,
        location,
        scale,
        alpha,
        kind,
        false,
        effects,
        &mut surfaces,
    );
    surfaces
}

#[allow(clippy::too_many_arguments)] // Mirrors Smithay traversal inputs plus shared budget and sink.
fn render_surface_tree_with_effect<R>(
    renderer: &mut R,
    surface: &WlSurface,
    location: Point<i32, Physical>,
    scale: f64,
    alpha: f32,
    kind: Kind,
    force_blur: bool,
    effects: &mut BackgroundEffectBudget,
    out: &mut Vec<SurfaceElement<R>>,
) where
    R: Renderer + ImportAll + ImportMem + BackgroundEffectRenderer,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    let effects_available = renderer.background_effects_available();
    let force_blur = force_blur && effects_available;
    let location = location.to_f64();
    let scale = Scale::from(scale);
    // Avoid double-locking `RendererSurfaceStateUserData` per node: Smithay's
    // `map_tree` passes the parent's `initial` (not `DoChildren`'s value) to
    // `processor` for the node itself and still calls `processor` immediately
    // after `SkipChildren`. Push offset-adjusted locations in `filter`, pop in
    // `post_filter`, and skip `processor` via `pending_skip` when invalid.
    let active_locations = std::cell::RefCell::new(NodeLocationStack::default());
    let pending_skip = std::cell::Cell::new(false);

    smithay::wayland::compositor::with_surface_tree_downward(
        surface,
        location,
        |_, states, location| {
            let Some(data) = states.data_map.get::<RendererSurfaceStateUserData>() else {
                pending_skip.set(true);
                return TraversalAction::SkipChildren;
            };
            let guard = data.lock().unwrap_or_else(|e| e.into_inner());
            let Some(view) = guard
                .view()
                .filter(|view| crate::handlers::compositor::surface_view_is_valid(&guard, view))
            else {
                pending_skip.set(true);
                return TraversalAction::SkipChildren;
            };
            let node_location = *location + view.offset.to_f64().to_physical(scale);
            drop(guard);
            active_locations.borrow_mut().push(node_location);
            TraversalAction::DoChildren(node_location)
        },
        |surface, states, _location| {
            if pending_skip.replace(false) {
                return;
            }
            let Some(location) = active_locations.borrow().last() else {
                return;
            };

            match WaylandSurfaceRenderElement::from_surface(
                renderer, surface, states, location, alpha, kind,
            ) {
                Ok(Some(surface)) => {
                    let effect = effects_available
                        .then(|| {
                            crate::background_effect::render_element(
                                states, &surface, scale, force_blur, effects,
                            )
                        })
                        .flatten();
                    out.push(SurfaceElement::from(surface));
                    if let Some(effect) = effect {
                        out.push(SurfaceElement::from(effect));
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::warn!("failed to import surface: {error}"),
            }
        },
        |_, _, _| {
            active_locations.borrow_mut().pop();
            true
        },
    );
}

fn crop_surface_element<R>(
    mut element: SurfaceElement<R>,
    scale: f64,
    clip: Rectangle<i32, Physical>,
) -> Option<CropRenderElement<SurfaceElement<R>>>
where
    R: Renderer + ImportAll + ImportMem + BackgroundEffectRenderer,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    let crop = match &mut element {
        SurfaceElement::BackgroundEffect(effect) => {
            if !effect.clip_regions(clip) {
                return None;
            }
            crate::background_effect::expand_blur_geometry(clip)
        }
        _ => clip,
    };
    CropRenderElement::from_element(element, scale, crop)
}

/// What this output does with a popup, as far as an input method is concerned.
enum PopupPlacement {
    /// Not an input method popup. Smithay's arithmetic is right for a menu:
    /// it is a pure translation, so both outputs a straddling window is drawn
    /// on put the menu in the same place and only the one under it shows it.
    Smithay,
    /// An input method popup whose caret is on another output: this output
    /// draws nothing. See `crate::text::text_input_popup_origin_on_caret_output`.
    Elsewhere,
    /// An input method popup that belongs on this output, at this point.
    At(Point<i32, Physical>),
}

/// Where an input method's popup goes, in this output's physical coordinates.
///
/// [`PopupPlacement::Smithay`] for every popup with a positioner of its own,
/// and for one whose output has no area — the caller then keeps Smithay's
/// arithmetic, which is right for a menu and is also what an input method popup
/// got before this existed.
///
/// An input method popup is positioned by the compositor: `text_input_rectangle`
/// is the caret, already in the parent surface's own coordinates — the protocol
/// says "surface local", so a client's geometry inset is not subtracted a second
/// time — and the placement decision is left here. `parent_at` is where that
/// surface is drawn, and the answer is held inside the output that holds the
/// caret by [`crate::text::text_input_popup_origin`]. A window drawn on two
/// outputs reaches this once per output with the same caret, so the one that
/// does not hold it is told so rather than clamping a second list into itself.
fn input_method_popup_placement(
    popup: &smithay::desktop::PopupKind,
    parent_at: Point<i32, Physical>,
    parent_size: Size<i32, Logical>,
    output: Rectangle<i32, Logical>,
    scale: f64,
) -> PopupPlacement {
    use smithay::backend::renderer::utils::with_renderer_surface_state;

    let smithay::desktop::PopupKind::InputMethod(text_input) = popup else {
        return PopupPlacement::Smithay;
    };
    if output.size.w <= 0 || output.size.h <= 0 {
        return PopupPlacement::Smithay;
    }
    // A popup with no buffer yet has no size to hold inside the screen; the
    // caret still does, so the list opens where the text is on the frame it
    // arrives rather than at the window's corner and then jumping.
    let size = with_renderer_surface_state(text_input.wl_surface(), |state| state.surface_size())
        .flatten()
        .unwrap_or_default();
    let caret = text_input.text_input_rectangle();
    let parent_origin = parent_at.to_f64().to_logical(scale).to_i32_round();
    // The caret is client input and the origin comes from the layout, so the
    // sum is taken where it cannot wrap.
    let caret = Rectangle::new(
        Point::from((
            clamp_i32(i64::from(parent_origin.x) + i64::from(caret.loc.x)),
            clamp_i32(i64::from(parent_origin.y) + i64::from(caret.loc.y)),
        )),
        caret.size,
    );
    // Everything below is stated relative to this output's own origin, which
    // is what the physical coordinates here mean; the output expressed that way
    // is its size at zero.
    let placed = crate::text::text_input_popup_origin_on_caret_output(
        Rectangle::from_size(output.size),
        Rectangle::new(parent_origin, parent_size),
        caret,
        size,
    );
    match placed {
        Some(at) => PopupPlacement::At(at.to_f64().to_physical(scale).to_i32_round()),
        None => PopupPlacement::Elsewhere,
    }
}

/// A layer surface uses the same tree as a window, plus its native popups in
/// front. Kept local so both pieces retain background-effect requests.
#[allow(clippy::too_many_arguments)] // Mirrors `push_layer`'s inputs plus the effect budget.
fn layer_elements<R>(
    renderer: &mut R,
    layer: &LayerSurface,
    location: Point<i32, Physical>,
    output: Rectangle<i32, Logical>,
    scale: f64,
    alpha: f32,
    force_blur: bool,
    effects: &mut BackgroundEffectBudget,
) -> Vec<SurfaceElement<R>>
where
    R: Renderer + ImportAll + ImportMem + BackgroundEffectRenderer,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    use smithay::backend::renderer::utils::with_renderer_surface_state;
    use smithay::desktop::PopupManager;
    let mut elements = Vec::new();
    // The layer's own box, which is what a caret the client stated outside it
    // is held inside. A layer surface belongs to one output, so this only says
    // where its own area is.
    let layer_size = with_renderer_surface_state(layer.wl_surface(), |state| state.surface_size())
        .flatten()
        .unwrap_or_default();
    for (popup, popup_offset) in PopupManager::popups_for_surface(layer.wl_surface()) {
        let offset = (popup_offset - popup.geometry().loc)
            .to_f64()
            .to_physical(scale)
            .to_i32_round();
        // A layer surface's input method popup is placed the same way a
        // toplevel's is: from the caret, inside the output that holds it.
        let at = match input_method_popup_placement(&popup, location, layer_size, output, scale) {
            PopupPlacement::At(at) => at,
            PopupPlacement::Smithay => location + offset,
            PopupPlacement::Elsewhere => continue,
        };
        render_surface_tree_with_effect(
            renderer,
            popup.wl_surface(),
            at,
            scale,
            alpha,
            Kind::Unspecified,
            force_blur,
            effects,
            &mut elements,
        );
    }
    render_surface_tree_with_effect(
        renderer,
        layer.wl_surface(),
        location,
        scale,
        alpha,
        Kind::Unspecified,
        force_blur,
        effects,
        &mut elements,
    );
    elements
}

/// Where a cursor surface is drawn, given the hotspot folded into the pointer
/// position by `cursor_for`.
///
/// The hotspot is the point in the cursor image the pointer aims with, so the
/// surface is drawn at its negation. Saturating rather than negating: the
/// hotspot is a client's `wl_pointer.set_cursor` argument and Smithay stores
/// whatever `i32` arrived, so `i32::MIN` is representable on the wire and
/// `-i32::MIN` is not. A cursor drawn one pixel off at that one value beats a
/// compositor that aborts on it.
fn cursor_offset(hotspot: Point<i32, Physical>) -> Point<i32, Physical> {
    Point::from((hotspot.x.saturating_neg(), hotspot.y.saturating_neg()))
}

/// The kept frames of closing windows, each fading under its windowsOut
/// motion. The zoom and slide are baked into the location and drawn size
/// rather than wrapped in a transform element: a memory buffer drawn into a
/// smaller box about its own centre *is* a zoom, and a shifted location *is* a
/// slide, so the one element type covers every style without a variant per
/// combination.
fn push_ghosts<R>(elements: &mut Vec<OutputElement<R>>, frame: &Frame, renderer: &mut R, scale: f64)
where
    R: Renderer + ImportAll + ImportMem + ImportDma + BackgroundEffectRenderer,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    for ghost in &frame.ghosts {
        let mut location = ghost.location;
        let mut size = ghost.size;
        if (ghost.scale - 1.0).abs() > f64::EPSILON
            && ghost.scale.is_finite()
            && ghost.scale > 0.0
            && scale.is_finite()
            && scale > 0.0
        {
            let cx = location.x + size.w as f64 * scale / 2.0;
            let cy = location.y + size.h as f64 * scale / 2.0;
            let w = clamp_f64_i32((size.w as f64 * ghost.scale).round()).max(1);
            let h = clamp_f64_i32((size.h as f64 * ghost.scale).round()).max(1);
            size = (w, h).into();
            location = Point::from((cx - w as f64 * scale / 2.0, cy - h as f64 * scale / 2.0));
        }
        if ghost.dx.is_finite() {
            location.x += ghost.dx;
        }
        if !location.x.is_finite() || !location.y.is_finite() {
            continue;
        }
        let alpha = if ghost.alpha.is_finite() {
            ghost.alpha.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            location,
            &ghost.buffer,
            Some(alpha),
            Some(ghost.src),
            Some(size),
            Kind::Unspecified,
        ) {
            elements.push(OutputElement::from(element));
        }
    }
}

/// The pointer, front of everything.
///
/// Its own function because there are two paths that draw it — the ordinary
/// one and the locked one — and a second copy of it is a second place for the
/// hotspot arithmetic to be wrong.
fn push_cursor<R>(
    elements: &mut Vec<OutputElement<R>>,
    frame: &Frame,
    renderer: &mut R,
    scale: f64,
    effects: &mut BackgroundEffectBudget,
) where
    R: Renderer + ImportAll + ImportMem + ImportDma + BackgroundEffectRenderer,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    match &frame.cursor {
        Cursor::Hidden => {}
        Cursor::Surface(surface, hotspot) => {
            // Drawn with the hotspot subtracted, so the point the user aims
            // with is where the pointer is.
            let at = cursor_offset(*hotspot);
            elements.extend(
                render_surface_tree(renderer, surface, at, scale, 1.0, Kind::Cursor, effects)
                    .into_iter()
                    .map(OutputElement::from),
            );
        }
        Cursor::Image(image, at) => {
            // The source rectangle and the drawn size are both given: the
            // theme's nearest image is whatever resolution it happens to be,
            // and the size the configuration asked for is the one on screen.
            if let Ok(element) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                at.to_f64(),
                &image.buffer,
                None,
                Some(image.src),
                Some(image.size),
                Kind::Cursor,
            ) {
                elements.push(OutputElement::from(element));
            }
        }
    }
}

/// Import the shell's DMA-BUF once per frame so overlay rects, border sides,
/// corners, and the base shell element clone the texture handle instead of
/// re-entering `renderer.import_dmabuf`.
fn import_shell_texture<R>(
    renderer: &mut R,
    shell: &Shell,
) -> Option<<R as RendererSuper>::TextureId>
where
    R: Renderer + ImportDma,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    match renderer.import_dmabuf(&shell.buffer, None) {
        Ok(texture) => Some(texture),
        Err(e) => {
            // Once in a while, not once a frame.
            //
            // This runs per output per frame, and a buffer that cannot be
            // imported cannot be imported the next time either — so the
            // failure repeats at the refresh rate for as long as it lasts. On
            // a 240Hz screen that is 240 formatted lines a second, and the
            // write to go with them, on the render path. views.rs keeps
            // `last_mismatch` for exactly this reason.
            //
            // Timed rather than a "have I said this" flag, because with more
            // than one GPU the answer differs per renderer: the primary
            // imports the shell fine while a second card cannot, so a plain
            // flag is set and cleared by alternating outputs and every frame
            // prints again.
            static COMPLAINED: std::sync::LazyLock<std::sync::Mutex<Option<std::time::Instant>>> =
                std::sync::LazyLock::new(|| std::sync::Mutex::new(None));
            const EVERY: std::time::Duration = std::time::Duration::from_secs(10);
            let mut last = COMPLAINED.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_none_or(|at| at.elapsed() >= EVERY) {
                *last = Some(std::time::Instant::now());
                // The cause, and what it usually is. Cross-device is the one
                // that happens on a working machine: the shell's buffer is
                // allocated on the GPU the clients are told about, and a
                // screen on another card imports it into that card's own
                // renderer. Vulkan hides it here — every device without a
                // Vulkan driver of its own falls back to the same one, so the
                // import never crosses anything — and the GLES renderer,
                // which binds one EGL context per card, does not.
                tracing::error!(
                    "could not import the shell's frame into this renderer: {e}. \
                     On more than one GPU this is the shell's buffer being \
                     allocated on one card and imported on another; that screen \
                     draws its windows and no desktop behind them."
                );
            }
            None
        }
    }
}

fn shell_element_from_texture<R>(
    renderer: &R,
    shell: &Shell,
    texture: <R as RendererSuper>::TextureId,
    id: Id,
) -> TextureRenderElement<<R as RendererSuper>::TextureId>
where
    R: Renderer,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    TextureRenderElement::from_texture_with_damage(
        id,
        renderer.context_id(),
        shell.location,
        texture,
        1,
        Transform::Normal,
        None,
        None,
        None,
        None,
        shell.damage.clone(),
        Kind::Unspecified,
    )
}

fn shell_element<R>(
    renderer: &mut R,
    shell: &Shell,
    id: Id,
) -> Option<TextureRenderElement<<R as RendererSuper>::TextureId>>
where
    R: Renderer + ImportAll + ImportMem + ImportDma,
    <R as RendererSuper>::TextureId: Clone + Send + Sync + 'static,
{
    let texture = import_shell_texture(renderer, shell)?;
    Some(shell_element_from_texture(renderer, shell, texture, id))
}

/// One side of a border, held to the output it is being drawn on.
///
/// Returns the rectangle in that output's own coordinates, or `None` when the
/// side has no thickness or falls outside the output entirely.
///
/// The holding is the point. What gets drawn here is the shell's own buffer,
/// drawn a second time and cropped to this rectangle — and that buffer spans
/// the whole layout, so a rectangle reaching past this output crops a piece of
/// the desktop belonging to the monitor next door and paints it on this one,
/// over whatever that monitor is showing. A window's *surface* is already held
/// to its output by the clip the shell sends; the frame around it was held to
/// nothing, so a window dragged toward the edge of one screen drew its border
/// across the windows on the next.
pub fn overlay_side(
    side: viewport_ipc::geometry::Box,
    output: Rectangle<i32, Logical>,
) -> Option<Rectangle<i32, Logical>> {
    if side.width <= 0 || side.height <= 0 {
        return None;
    }
    let side =
        Rectangle::<i32, Logical>::new((side.x, side.y).into(), (side.width, side.height).into())
            .intersection(output)?;
    // `intersection` holds the side inside `output` with saturating
    // arithmetic; subtracting the output origin in i32 can still wrap when the
    // two ends of the layout meet. i64 first, then back only if the result is
    // a real rectangle in this output's own coordinates.
    let x = i32::try_from(i64::from(side.loc.x).checked_sub(i64::from(output.loc.x))?).ok()?;
    let y = i32::try_from(i64::from(side.loc.y).checked_sub(i64::from(output.loc.y))?).ok()?;
    if x < 0 || y < 0 || side.size.w <= 0 || side.size.h <= 0 {
        return None;
    }
    Some(Rectangle::new((x, y).into(), side.size))
}

/// Whether this output is one the shell drew this window's frame on.
///
/// `overlay_side` holds each side of a border to the output being drawn, which
/// stops a frame *overhanging* an output from being painted past its edge. It
/// does not stop the monitor next door from drawing the part that landed on
/// *it*, and that is the same bug from the other side: the shell paints each
/// window inside its own `.desktop`, which is `overflow: hidden`, so the pixels
/// of the frame that fell on the neighbour were never drawn there. Painting
/// them anyway crops the neighbour's own desktop — its wallpaper, its window
/// borders — and lays it over that monitor's clients. What it looks like is a
/// window dragged to the right of one screen putting a strip of the next
/// screen's window frames above its windows.
///
/// The clip the shell sends is the answer to "which output is this window
/// on": it is the part of the window inside the output the shell drew it in.
/// Absent — an unclipped window, from a shell that sends none — nothing is
/// known and the frame is drawn as before, because a border that is missing is
/// worse than one drawn twice.
pub fn frame_on_output(
    clip: Option<Rectangle<i32, Logical>>,
    output: Rectangle<i32, Logical>,
) -> bool {
    match clip {
        Some(clip) => output.overlaps(clip),
        None => true,
    }
}

/// Narrow a computed coordinate back to `i32`, holding at the edges of the
/// range rather than wrapping.
///
/// A rectangle from the shell is four `i32`s, but the sums and differences the
/// renderer builds from them are not, and a debug build must not abort on the
/// ones at the edge.
pub(crate) fn clamp_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

pub(crate) fn clamp_f64_i32(value: f64) -> i32 {
    if !value.is_finite() {
        return 0;
    }
    value.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Convert a logical rectangle relative to `output_origin` into output-local
/// physical pixels by rounding all four edges in `i64`/`f64`, preventing 1px
/// seams between adjacent rectangles at fractional scales and `i32` overflow.
pub(crate) fn rect_to_physical_edges(
    rect: Rectangle<i32, Logical>,
    output_origin: Point<i32, Logical>,
    scale: f64,
) -> Rectangle<i32, Physical> {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let x1 = i64::from(rect.loc.x) - i64::from(output_origin.x);
    let y1 = i64::from(rect.loc.y) - i64::from(output_origin.y);
    let x2 = x1 + i64::from(rect.size.w.max(0));
    let y2 = y1 + i64::from(rect.size.h.max(0));
    let px1 = clamp_f64_i32((x1 as f64 * scale).round());
    let py1 = clamp_f64_i32((y1 as f64 * scale).round());
    let px2 = clamp_f64_i32((x2 as f64 * scale).round());
    let py2 = clamp_f64_i32((y2 as f64 * scale).round());
    Rectangle::new(
        (px1, py1).into(),
        (
            clamp_i32((i64::from(px2) - i64::from(px1)).max(0)),
            clamp_i32((i64::from(py2) - i64::from(py1)).max(0)),
        )
            .into(),
    )
}

/// Translate a logical point relative to `output_origin` into output-local
/// physical pixels using `i64` arithmetic so extreme coordinates never wrap.
pub(crate) fn point_to_physical_i64(
    point: Point<i32, Logical>,
    output_origin: Point<i32, Logical>,
    scale: f64,
) -> Point<i32, Physical> {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let dx = (i64::from(point.x) - i64::from(output_origin.x)) as f64;
    let dy = (i64::from(point.y) - i64::from(output_origin.y)) as f64;
    Point::from((
        clamp_f64_i32((dx * scale).round()),
        clamp_f64_i32((dy * scale).round()),
    ))
}

/// The four sides of a border, given the frame the shell drew and the hole
/// inside it.
///
/// The middle is left out on purpose. What the shell paints inside a window is
/// the desktop behind it — `.viewport` has no background of its own, but the
/// wallpaper it sits on does — so a copy of the whole frame drawn over the
/// window is the desktop drawn over the client, which is a floating window
/// turned into a solid rectangle of wallpaper.
///
/// Top and bottom run the full width, so the corners belong to them and the
/// border reads as continuous. A side with no thickness comes back empty and
/// the caller drops it.
///
/// `scale` is what the window is *drawn* at, and the two rectangles are not in
/// the same space without it. The frame is measured on screen, where the shell
/// painted it; the hole is the size the client is, which is what the shell has
/// to send — a window zoomed out on the canvas, or in the overview, is drawn
/// small and never asked to resize itself. Taking the hole as it comes puts the
/// bottom and right sides past the far corner of a shrunken frame, where they
/// clamp to nothing and are dropped, and leaves the left side as long as the
/// client is: one thin line hanging well below the window it belongs to, which
/// is what zooming out looked like.
pub fn border_sides(
    frame: viewport_ipc::geometry::Box,
    hole: viewport_ipc::geometry::Box,
    scale: f64,
) -> [viewport_ipc::geometry::Box; 4] {
    use viewport_ipc::geometry::Box;

    let hole = drawn_hole(hole, scale);

    // Every edge here is a sum or a difference of two `i32` fields, and both
    // rectangles are shell input: a `view.layout` can put the frame's far
    // corner at `i32::MAX` with a width to match, and `hole.y + hole.height`
    // is then one past the last representable coordinate. Do the arithmetic in
    // i64 and hold the result at the edge on the way back — the same treatment
    // `overlay_side` gives the output translation.
    let hole_x = i64::from(hole.x);
    let hole_y = i64::from(hole.y);
    let hole_w = i64::from(hole.width);
    let hole_h = i64::from(hole.height);
    let frame_x = i64::from(frame.x);
    let frame_y = i64::from(frame.y);
    let frame_w = i64::from(frame.width);
    let frame_h = i64::from(frame.height);

    let bottom_of_hole = hole_y + hole_h;
    let right_of_hole = hole_x + hole_w;

    [
        // Top.
        Box::new(
            frame.x,
            frame.y,
            frame.width,
            clamp_i32((hole_y - frame_y).max(0)),
        ),
        // Bottom.
        Box::new(
            frame.x,
            clamp_i32(bottom_of_hole),
            frame.width,
            clamp_i32((frame_y + frame_h - bottom_of_hole).max(0)),
        ),
        // Left, between the two, so the corners are not drawn twice.
        Box::new(
            frame.x,
            hole.y,
            clamp_i32((hole_x - frame_x).max(0)),
            hole.height,
        ),
        // Right.
        Box::new(
            clamp_i32(right_of_hole),
            hole.y,
            clamp_i32((frame_x + frame_w - right_of_hole).max(0)),
            hole.height,
        ),
    ]
}

/// The smallest rectangle holding all of them, or nothing where there are
/// none.
fn bounding(rects: &[Rectangle<i32, Physical>]) -> Option<Rectangle<i32, Physical>> {
    rects
        .iter()
        .copied()
        .reduce(|acc, rect| acc.merge(rect))
        .filter(|rect| !rect.is_empty())
}

/// The hole as it is drawn. Its corner is already on screen — only the size is
/// in the client's own pixels, so a window the shell is showing as a thumbnail
/// has a hole that has to be scaled and not moved.
fn drawn_hole(hole: viewport_ipc::geometry::Box, scale: f64) -> viewport_ipc::geometry::Box {
    use viewport_ipc::geometry::Box;
    if scale.is_finite() && scale > 0.0 && (scale - 1.0).abs() > f64::EPSILON {
        Box::new(
            hole.x,
            hole.y,
            clamp_f64_i32((f64::from(hole.width.max(0)) * scale).round()).max(0),
            clamp_f64_i32((f64::from(hole.height.max(0)) * scale).round()).max(0),
        )
    } else {
        hole
    }
}

/// The hole as it is drawn, in the shell's own coordinates.
///
/// The scale is the one a thumbnail is drawn at: the corner shrinks with the
/// window, and the origin does not move.
pub fn drawn_hole_of(hole: viewport_ipc::geometry::Box, scale: f64) -> viewport_ipc::geometry::Box {
    drawn_hole(hole, scale)
}

/// Where one monitor's picture goes when every monitor is captured at once,
/// and what it is held to.
///
/// The rectangle comes first and is in the monitor's own space, with the
/// monitor at the origin: the crop happens before the move, because a rescale
/// is about the element's origin and moving first would scale the offset. The
/// point is where that rectangle lands on the desk.
///
/// The crop is the whole reason this exists. A monitor drawing itself gets it
/// from its framebuffer for nothing — anything outside the screen is simply
/// not written — and a capture of the whole desk has a framebuffer the size of
/// every monitor together, so nothing falls off. An output's element list is
/// not bounded by that output: the shell is one buffer spanning the layout and
/// every frame carries the whole of it. Uncropped, the first monitor's copy is
/// drawn across all of them, over the clients of every monitor after it, and
/// the capture shows the desktop and its window frames with no windows inside
/// them.
pub fn desk_placement(
    geometry: Rectangle<i32, Logical>,
    union: Rectangle<i32, Logical>,
    scale: f64,
) -> (Rectangle<i32, Physical>, Point<i32, Physical>) {
    let bounds = Rectangle::from_size(geometry.size.to_f64().to_physical(scale).to_i32_round());
    // i64 before the subtraction: both points are layout coordinates the
    // renderer reads, and `i32::MIN - i32::MAX` is not a vector it should ever
    // have to form.
    let at = Point::<f64, Logical>::from((
        (i64::from(geometry.loc.x) - i64::from(union.loc.x)) as f64,
        (i64::from(geometry.loc.y) - i64::from(union.loc.y)) as f64,
    ))
    .to_physical(scale)
    .to_i32_round();
    (bounds, at)
}

/// Where a window sits relative to an output: the layout origin, less the
/// output's origin, less the window's own geometry origin.
///
/// Three layout coordinates whose ends can meet at the edges of `i32`, so the
/// subtraction is done in i64 before the physical conversion. `to_i32_round`
/// saturates, which holds a nonsense origin at the edge of the layout instead
/// of wrapping it onto the other monitor.
fn window_offset(
    layout: Point<i32, Logical>,
    output: Point<i32, Logical>,
    window_geometry: Point<i32, Logical>,
    scale: f64,
) -> Point<i32, Physical> {
    Point::<f64, Logical>::from((
        (i64::from(layout.x) - i64::from(output.x) - i64::from(window_geometry.x)) as f64,
        (i64::from(layout.y) - i64::from(output.y) - i64::from(window_geometry.y)) as f64,
    ))
    .to_physical(scale)
    .to_i32_round()
}

/// The shell's clip in the output's own coordinates.
///
/// The clip is shell input and its origin is subtracted from the output's, so
/// the difference can leave `i32` even when both are representable. Holding it
/// at the edge rather than wrapping keeps the crop on the same side of the
/// screen the input crop is; a clip that was never on this output intersects
/// the surface to nothing either way.
fn clip_in_output(
    clip: Rectangle<i32, Logical>,
    output: Rectangle<i32, Logical>,
    scale: f64,
) -> Rectangle<i32, Physical> {
    rect_to_physical_edges(clip, output.loc, scale)
}

/// Where a window sits relative to an output, and what it is cropped to.
///
/// Kept here so both backends agree: the geometry origin has to be subtracted,
/// because a client drawing its own decorations puts shadows outside its
/// logical window and `xdg_surface.geometry` marks the real one inside that
/// larger surface.
pub fn window_placement(
    window: &Window,
    layout: Rectangle<i32, Logical>,
    output_geometry: Rectangle<i32, Logical>,
    clip: Option<Rectangle<i32, Logical>>,
    scale: f64,
) -> (Point<i32, Physical>, Option<Rectangle<i32, Physical>>) {
    let location = window_offset(
        layout.loc,
        output_geometry.loc,
        window.geometry().loc,
        scale,
    );
    let clip = clip.map(|clip| clip_in_output(clip, output_geometry, scale));
    (location, clip)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use smithay::backend::renderer::element::Element as _;
    use smithay::backend::renderer::gles::GlesRenderer;
    use viewport_ipc::geometry::Box;

    #[test]
    fn a_window_crop_keeps_background_effect_source_padding() {
        let requested = Rectangle::<i32, Physical>::new((10, 20).into(), (100, 80).into());
        let clip = Rectangle::<i32, Physical>::new((30, 35).into(), (40, 30).into());
        let source = crate::background_effect::expand_blur_geometry(requested);
        let expected = source
            .intersection(crate::background_effect::expand_blur_geometry(clip))
            .expect("padded crop overlaps effect source");
        let element: SurfaceElement<GlesRenderer> =
            SurfaceElement::from(BackgroundEffectRenderElement::for_test(requested));

        let cropped = crop_surface_element(element, 1.0, clip).expect("effect intersects crop");

        assert_eq!(cropped.geometry(1.0.into()), expected);
        assert!(cropped.geometry(1.0.into()).contains_rect(clip));
        assert_ne!(cropped.geometry(1.0.into()), clip);
    }

    /// A magnified element must never offer its buffer for direct scanout.
    ///
    /// Smithay's `RescaleRenderElement`/`RelocateRenderElement` forward
    /// `underlying_storage`, and the DRM compositor pairs that storage
    /// with the element's scaled geometry — the plane's source is the
    /// unscaled buffer while its destination is `zoom` times larger.
    /// For the cursor the same forwarding also defeats the cursor-plane
    /// copy's scale-1 check, risking a missing or misplaced pointer.
    /// [`MagnifiedElement`] is the one place the storage is declined;
    /// this pins that `build_for` wraps magnified elements in it and
    /// that the wrapper's `underlying_storage` is `None` by source
    /// inspection, as the lock/frame walks are pinned.
    #[test]
    fn a_magnified_element_is_never_scanned_out() {
        let source = include_str!("render.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);

        let start = source
            .find("pub struct MagnifiedElement")
            .expect("MagnifiedElement");
        let rest = &source[start..];
        let impl_at = rest
            .find("fn underlying_storage")
            .expect("underlying_storage");
        let body = &rest[impl_at..];
        let end = body.find("\n    }").expect("the end of underlying_storage");
        assert!(
            body[..end].contains("None"),
            "a magnified element must decline its underlying storage"
        );
        assert!(
            !body[..end].contains("self.element.underlying_storage"),
            "forwarding the inner storage is the defect this wrapper exists to stop"
        );

        let build = source.find("fn build_for<R>").expect("build_for");
        let build_rest = &source[build..];
        let build_end = build_rest
            .find("\nfn layers<R>")
            .expect("the end of build_for");
        let build_body = &build_rest[..build_end];
        assert!(
            build_body.contains("MagnifiedElement::from_element"),
            "magnified elements must go through MagnifiedElement, not Smithay's Rescale/Relocate"
        );
        assert!(
            !build_body.contains("RescaleRenderElement::from_element(element"),
            "build_for must not wrap a magnified element in RescaleRenderElement"
        );

        // The cursor element keeps its kind through the wrapper (so the
        // compositor still classifies it), but the storage refusal above
        // is what keeps it off the cursor plane while magnified — and
        // the udev flags drop the cursor plane entirely. Smithay's flat
        // elements forward `kind`; this one does too.
        let kind_at = rest.find("fn kind").expect("kind forwarding");
        assert!(
            rest[kind_at..].contains("self.element.kind()"),
            "kind must be forwarded so a magnified cursor is still a cursor element"
        );

        // And the geometry is the scaled one: a magnified element drawn
        // at its unscaled geometry would be the wrong picture even
        // composited.
        assert!(
            source.contains("fn scaled_geometry"),
            "the magnified geometry must be computed in one place"
        );
    }

    /// The magnifier's relocation is folded into the location the damage
    /// tracker adds back, and the damage set itself is only scaled —
    /// never shifted a second time. A double shift puts a band's damage
    /// on the wrong band at every zoom but 1, and the relocated
    /// partial-damage tiling test in `rounded` is the geometry half;
    /// this pins the wrapper half by source.
    #[test]
    fn magnified_damage_is_scaled_not_shifted_twice() {
        let source = include_str!("render.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let wrapper = source
            .find("impl<E: Element> Element for MagnifiedElement")
            .expect("wrapper");
        let rest = &source[wrapper..];
        let at = rest.find("fn damage_since").expect("wrapper damage_since");
        let body = &rest[at..];
        let end = body.find("\n    }").expect("the end of damage_since");
        let damage = &body[..end];
        assert!(
            damage.contains("upscale") && damage.contains("to_i32_up"),
            "magnified damage is the inner damage scaled about the element origin"
        );
        assert!(
            !damage.contains("saturating_add(shift"),
            "the offset must not be added to damage a second time"
        );
    }

    /// A frame drawn over the window instead of around it is the desktop drawn
    /// over the client: `.viewport` has no background, but the wallpaper it
    /// sits on does, so the middle of the frame is opaque in the shell's
    /// buffer. That is a floating window turned into a solid rectangle.
    #[test]
    fn the_middle_of_a_border_is_not_drawn() {
        let frame = Box::new(100, 100, 400, 300);
        let hole = Box::new(102, 102, 396, 296);
        let sides = border_sides(frame, hole, 1.0);

        for side in sides {
            let overlaps_middle = side.x < hole.x + hole.width
                && side.x + side.width > hole.x
                && side.y < hole.y + hole.height
                && side.y + side.height > hole.y;
            assert!(!overlaps_middle, "{side:?} covers the client");
        }
    }

    /// A border belongs to the monitor its window is on, and to no other.
    ///
    /// The shell's buffer spans the whole layout, so an overlay rectangle that
    /// reaches past this output crops a piece of the desktop next door and
    /// paints it here. What that looks like is a window dragged toward the
    /// right of one screen drawing its border over the windows on the screen
    /// to its right.
    #[test]
    fn a_border_is_held_to_its_own_output() {
        let left = Rectangle::<i32, Logical>::new((0, 0).into(), (1920, 1080).into());
        let right = Rectangle::<i32, Logical>::new((1920, 0).into(), (1920, 1080).into());

        // A side wholly on the second monitor is nothing to do with the first.
        let over_there = Box::new(2000, 100, 2, 400);
        assert!(overlay_side(over_there, left).is_none());
        assert_eq!(
            overlay_side(over_there, right).map(|r| r.loc),
            Some((80, 100).into()),
            "and lands in the second monitor's own coordinates"
        );

        // One straddling the join is trimmed at it, on both sides.
        let straddling = Box::new(1900, 100, 60, 400);
        let on_left = overlay_side(straddling, left).expect("part of it is here");
        assert_eq!(on_left.loc, (1900, 100).into());
        assert_eq!(on_left.size, (20, 400).into(), "trimmed at the edge");
        let on_right = overlay_side(straddling, right).expect("and part of it there");
        assert_eq!(on_right.loc, (0, 100).into());
        assert_eq!(on_right.size, (40, 400).into());

        // A side of no thickness is a border the shell did not draw.
        assert!(overlay_side(Box::new(10, 10, 0, 400), left).is_none());
        assert!(overlay_side(Box::new(10, 10, 4, 0), left).is_none());
    }

    /// The other half of the same rule: the monitor next door does not draw
    /// the part that landed on it either.
    ///
    /// `overlay_side` trims a straddling border at the join, which is right
    /// for the monitor the window is on and wrong for the other one — the
    /// shell paints each window inside its own `.desktop`, so the pixels there
    /// were never drawn. Cropping them anyway lifts that monitor's own
    /// wallpaper and window borders over its clients, which is the bug: a
    /// window dragged off the right of DP-1 put a strip of DP-3's frames above
    /// DP-3's windows.
    #[test]
    fn a_border_is_drawn_only_where_the_shell_drew_the_window() {
        let left = Rectangle::<i32, Logical>::new((0, 0).into(), (1920, 1080).into());
        let right = Rectangle::<i32, Logical>::new((1920, 0).into(), (1920, 1080).into());

        // The shell clipped this window to the first monitor, which is where
        // it drew it. The frame straddles the join; only the first monitor
        // may draw any of it.
        let clip = Rectangle::<i32, Logical>::new((1500, 100).into(), (420, 400).into());
        assert!(frame_on_output(Some(clip), left));
        assert!(!frame_on_output(Some(clip), right));

        // A window the shell drew on the second monitor is the mirror image.
        let over_there = Rectangle::<i32, Logical>::new((2000, 100).into(), (400, 400).into());
        assert!(!frame_on_output(Some(over_there), left));
        assert!(frame_on_output(Some(over_there), right));

        // A window that touches the join without crossing it is on one screen.
        let touching = Rectangle::<i32, Logical>::new((1420, 0).into(), (500, 1080).into());
        assert!(frame_on_output(Some(touching), left));
        assert!(
            !frame_on_output(Some(touching), right),
            "sharing an edge is not being on it"
        );

        // No clip at all: an older shell, or one that sends none. Nothing is
        // known, so the frame is drawn as it always was — a border that is
        // missing is worse than one drawn twice.
        assert!(frame_on_output(None, left));
        assert!(frame_on_output(None, right));
    }

    /// Two monitors side by side are captured as two pictures, each held to
    /// its own half.
    ///
    /// The crop is what a monitor drawing itself gets from its framebuffer for
    /// nothing, and what a capture of the whole desk has to be given: every
    /// monitor's frame carries the whole shell buffer, so uncropped, the first
    /// monitor's copy covers the second monitor's clients and the capture
    /// shows window frames with no windows in them.
    #[test]
    fn each_monitor_is_captured_inside_its_own_rectangle() {
        // The layout this went wrong on: 2560x1440 at 0, and another at 2560.
        let left = Rectangle::<i32, Logical>::new((0, 0).into(), (2560, 1440).into());
        let right = Rectangle::<i32, Logical>::new((2560, 0).into(), (2560, 1440).into());
        let union = left.merge(right);

        let (bounds, at) = desk_placement(left, union, 1.0);
        assert_eq!(at, (0, 0).into());
        assert_eq!(bounds.size, (2560, 1440).into());
        assert_eq!(
            bounds.loc,
            (0, 0).into(),
            "the crop is in the monitor's own space: it happens before the move"
        );

        let (bounds, at) = desk_placement(right, union, 1.0);
        assert_eq!(
            at,
            (2560, 0).into(),
            "the second monitor's half of the desk"
        );
        assert_eq!(bounds.loc, (0, 0).into());
        assert_eq!(bounds.size, (2560, 1440).into());

        // A layout that does not start at the origin — a monitor above or to
        // the left of the one at (0, 0) — is measured from the union, not from
        // nothing.
        let above = Rectangle::<i32, Logical>::new((0, -1440).into(), (2560, 1440).into());
        let union = above.merge(left);
        assert_eq!(desk_placement(above, union, 1.0).1, (0, 0).into());
        assert_eq!(desk_placement(left, union, 1.0).1, (0, 1440).into());
    }

    /// And the desk's scale is what both are expressed in, not each monitor's.
    #[test]
    fn a_scaled_desk_is_captured_in_the_desks_pixels() {
        // The desk is captured at the largest scale any monitor runs at, so a
        // 2x monitor beside a 1x one gives a picture with twice the pixels of
        // the logical layout — and both halves have to be measured in those.
        let left = Rectangle::<i32, Logical>::new((0, 0).into(), (1920, 1080).into());
        let right = Rectangle::<i32, Logical>::new((1920, 0).into(), (1280, 1080).into());
        let union = left.merge(right);

        let (bounds, at) = desk_placement(right, union, 2.0);
        assert_eq!(at, (3840, 0).into());
        assert_eq!(bounds.size, (2560, 2160).into());
    }

    /// And all four of them are there, each as thick as the border.
    #[test]
    fn every_side_of_a_border_is_drawn() {
        let frame = Box::new(100, 100, 400, 300);
        let hole = Box::new(102, 102, 396, 296);
        let [top, bottom, left, right] = border_sides(frame, hole, 1.0);

        assert_eq!(top, Box::new(100, 100, 400, 2));
        assert_eq!(bottom, Box::new(100, 398, 400, 2));
        // Between the two, so the corners are drawn once rather than twice.
        assert_eq!(left, Box::new(100, 102, 2, 296));
        assert_eq!(right, Box::new(498, 102, 2, 296));
    }

    /// A window drawn smaller than it is has a border around what is drawn.
    ///
    /// The hole arrives in the client's own pixels — that is the point of the
    /// canvas and of the overview, where a window is drawn small and never
    /// asked to resize itself — while the frame is measured on screen. Mixing
    /// the two put the bottom and the right sides past the far corner of the
    /// frame, where they came back empty and were dropped, and left the left
    /// side as tall as the *client*: a line hanging far below the window,
    /// which is what a zoomed-out plane looked like.
    #[test]
    fn a_shrunken_window_is_bordered_at_the_size_it_is_drawn() {
        // A 800x600 client drawn at half size inside a 2px frame.
        let frame = Box::new(100, 100, 404, 304);
        let hole = Box::new(102, 102, 800, 600);
        let [top, bottom, left, right] = border_sides(frame, hole, 0.5);

        assert_eq!(top, Box::new(100, 100, 404, 2));
        assert_eq!(bottom, Box::new(100, 402, 404, 2), "not clamped away");
        assert_eq!(
            left,
            Box::new(100, 102, 2, 300),
            "as tall as the window is drawn, not as tall as the client is"
        );
        assert_eq!(right, Box::new(502, 102, 2, 300), "and not clamped away");
    }

    /// A window whose frame is its hole has no border, and asking for one
    /// gives four rectangles of nothing rather than four of something.
    #[test]
    fn a_window_with_no_border_gets_no_sides() {
        let box_ = Box::new(0, 0, 800, 600);
        for side in border_sides(box_, box_, 1.0) {
            assert!(side.width == 0 || side.height == 0, "{side:?} is not empty");
        }
    }

    /// A client is free to send a hotspot of `i32::MIN`, and the cursor is
    /// drawn at its negation. That value has no positive counterpart in
    /// `i32`, so the arithmetic saturates instead of aborting the render loop.
    #[test]
    fn a_cursor_hotspot_at_the_edge_of_the_range_does_not_abort() {
        assert_eq!(
            cursor_offset(Point::from((i32::MIN, i32::MIN))),
            Point::from((i32::MAX, i32::MAX))
        );
        assert_eq!(
            cursor_offset(Point::from((i32::MAX, 5))),
            Point::from((-i32::MAX, -5))
        );
        assert_eq!(
            cursor_offset(Point::from((10, -20))),
            Point::from((-10, 20))
        );
    }

    /// `view.layout` is shell input, and a frame whose far corner is a width
    /// away from the edge of `i32` still has to produce four sides: `hole.y +
    /// hole.height` was an abort in a debug build before any border was
    /// compared against the hole.
    #[test]
    fn a_frame_at_the_edge_of_the_range_does_not_overflow_its_sides() {
        let frame = Box::new(5, 5, i32::MAX, i32::MAX);
        let hole = Box::new(10, 10, i32::MAX, i32::MAX);
        let [top, bottom, left, right] = border_sides(frame, hole, 1.0);

        assert_eq!(top, Box::new(5, 5, i32::MAX, 5));
        assert_eq!(bottom, Box::new(5, i32::MAX, i32::MAX, 0));
        assert_eq!(left, Box::new(5, 10, 5, i32::MAX));
        assert_eq!(right, Box::new(i32::MAX, 10, 0, i32::MAX));
    }

    /// A clip at the edge of the coordinate space is shell input like any
    /// other; subtracting the output origin used to wrap it across the screen
    /// (or abort a debug build) before the crop was formed.
    #[test]
    fn a_clip_at_the_edge_of_the_range_is_held_in_range() {
        let output = Rectangle::<i32, Logical>::new((1, 0).into(), (1920, 1080).into());
        let clip = Rectangle::<i32, Logical>::new((i32::MIN, 0).into(), (10, 10).into());
        let placed = clip_in_output(clip, output, 1.0);
        assert_eq!(placed.loc.x, i32::MIN);
        assert_eq!(placed.loc.y, 0);

        let output = Rectangle::<i32, Logical>::new((-1, -1).into(), (1920, 1080).into());
        let clip = Rectangle::<i32, Logical>::new((i32::MAX, i32::MAX).into(), (10, 10).into());
        let placed = clip_in_output(clip, output, 1.0);
        assert_eq!(placed.loc, (i32::MAX, i32::MAX).into());
    }

    /// The three-term origin subtraction is the same shape: `layout.loc` can
    /// be `i32::MIN` while the output's own origin is positive.
    #[test]
    fn a_window_origin_at_the_edge_of_the_range_does_not_wrap() {
        let offset = window_offset(
            Point::from((i32::MIN, i32::MAX)),
            Point::from((1, -1)),
            Point::from((0, 0)),
            1.0,
        );
        assert_eq!(offset, Point::from((i32::MIN, i32::MAX)));
    }

    /// A capture of a locked output carries nothing.
    ///
    /// The locked branch of `layers` draws the lock screen and the pointer and
    /// nothing else — which is right for the screen and wrong for a capture:
    /// `window_elements` answers an empty list when the session is locked,
    /// and an output capture is supposed to be the same picture. Streaming the
    /// lock surface streamed the password box being typed into, and streaming
    /// the cursor showed which keys were tapped.
    ///
    /// The guard belongs *inside* that branch. At the top of the function it
    /// answers an empty list for every capture of an unlocked desktop too, so
    /// a screenshot or a screen share comes back black while the window
    /// captures beside it still work — which is exactly what happened.
    ///
    /// Building a real frame needs a renderer, so — like the lock-surface
    /// walks in `state/frame_barriers.rs` — the invariant is checked against
    /// the source the branch is written in.
    #[test]
    fn a_capture_of_a_locked_output_carries_nothing() {
        let source = include_str!("render.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source.find("fn layers<R>(").expect("the layers function");
        // Searched inside the function only: `push_cursor` is called from
        // elsewhere too, and a whole-source find would land before `layers`
        // even begins.
        let rest = &source[start..];
        let branch_at = rest
            .find("if frame.locked_blank || frame.lock.is_some() {")
            .expect("the locked branch");
        let branch = &rest[branch_at..];
        let end = branch
            .find("push_cursor(&mut elements, frame, renderer, scale, effects);")
            .expect("the cursor the locked branch draws");
        let drawn = &branch[..end];
        let guard = drawn
            .find("if capture {")
            .expect("the locked branch must answer nothing when capture is asked for");
        assert!(
            drawn[guard..].contains("return elements;"),
            "the capture guard must answer nothing, not merely skip a draw"
        );
        // And only there: an early return before the branch is a black
        // screenshot of a desktop that is not locked at all.
        assert!(
            !rest[..branch_at].contains("if capture {"),
            "an unlocked capture must still carry the desktop"
        );
    }

    #[test]
    fn fractional_scale_edge_rounding_prevents_1px_seams_and_i32_overflow() {
        for scale in [1.25, 1.3333333, 1.5, 1.75, 2.25] {
            for x in [0, 1, 7, 13, 639, 641] {
                for (w1, w2) in [(1, 1), (13, 17), (640, 640), (319, 321)] {
                    let left_tile = Rectangle::<i32, Logical>::new((x, 0).into(), (w1, 100).into());
                    let right_tile =
                        Rectangle::<i32, Logical>::new((x + w1, 0).into(), (w2, 100).into());
                    let p_left = rect_to_physical_edges(left_tile, (0, 0).into(), scale);
                    let p_right = rect_to_physical_edges(right_tile, (0, 0).into(), scale);
                    assert_eq!(
                        p_left.loc.x + p_left.size.w,
                        p_right.loc.x,
                        "scale={scale} x={x} w1={w1}: adjacent edge seam {p_left:?} vs {p_right:?}"
                    );
                }
            }
        }

        // Border sides around a floating hole at fractional scale share edges cleanly.
        let hole = Box::new(101, 51, 301, 201);
        let frame = Box::new(97, 47, 309, 209);
        let p_hole = rect_to_physical_edges(
            Rectangle::new((hole.x, hole.y).into(), (hole.width, hole.height).into()),
            (0, 0).into(),
            1.5,
        );
        let [top, bottom, left, right] = border_sides(frame, hole, 1.0);
        let p_top = rect_to_physical_edges(
            Rectangle::new((top.x, top.y).into(), (top.width, top.height).into()),
            (0, 0).into(),
            1.5,
        );
        let p_bottom = rect_to_physical_edges(
            Rectangle::new(
                (bottom.x, bottom.y).into(),
                (bottom.width, bottom.height).into(),
            ),
            (0, 0).into(),
            1.5,
        );
        let p_left = rect_to_physical_edges(
            Rectangle::new((left.x, left.y).into(), (left.width, left.height).into()),
            (0, 0).into(),
            1.5,
        );
        let p_right = rect_to_physical_edges(
            Rectangle::new(
                (right.x, right.y).into(),
                (right.width, right.height).into(),
            ),
            (0, 0).into(),
            1.5,
        );
        assert_eq!(p_top.loc.y + p_top.size.h, p_hole.loc.y);
        assert_eq!(p_hole.loc.y + p_hole.size.h, p_bottom.loc.y);
        assert_eq!(p_left.loc.x + p_left.size.w, p_hole.loc.x);
        assert_eq!(p_hole.loc.x + p_hole.size.w, p_right.loc.x);

        // Extreme coordinates saturate without i32 panic/wrap.
        let extreme = rect_to_physical_edges(
            Rectangle::new((i32::MAX - 10, i32::MIN + 10).into(), (100, 100).into()),
            (-1000, 1000).into(),
            1.5,
        );
        assert!(extreme.size.w >= 0 && extreme.size.h >= 0);
        let pt = point_to_physical_i64((i32::MIN, i32::MAX).into(), (500, -500).into(), 2.0);
        assert_eq!(pt, Point::from((i32::MIN, i32::MAX)));
    }

    /// `layers()` builds elements front-to-back (cursor first, shell last).
    /// A floating window's border `overlay` sides must be pushed after the
    /// window's own popups and before the window's own surface elements, so a
    /// menu opening across the window's edge is never covered by the border.
    #[test]
    fn floating_border_overlay_is_pushed_after_popups_and_before_window_surface() {
        let source = include_str!("render.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let layers_at = source.find("fn layers<R>(").expect("the layers function");
        let window_loop = source[layers_at..]
            .find("for WindowFrame {")
            .expect("the window loop in layers");
        let body = &source[layers_at + window_loop..];
        let popups_at = body
            .find("for (popup, offset) in popups {")
            .expect("the popup push block");
        let overlay_at = body
            .find("for (id, side) in overlay {")
            .expect("the floating border overlay push block");
        let surface_at = body
            .find("let surfaces: Vec<SurfaceElement<R>> =")
            .expect("the window surface push block");
        assert!(
            popups_at < overlay_at,
            "popups must be pushed before floating border overlay sides in front-to-back order"
        );
        assert!(
            overlay_at < surface_at,
            "floating border overlay sides must be pushed before the window's own surface"
        );
        let window_body = &body[..body.find("\nfn push_layer<R>").expect("the end of layers")];
        assert!(
            !window_body.contains("PopupManager::popups_for_surface"),
            "the window's popups come from the round's snapshot, not a per-output walk"
        );
    }

    #[test]
    fn node_location_stack_tracks_depth_without_heap_for_root() {
        let mut stack = NodeLocationStack::default();
        assert_eq!(stack.last(), None);
        stack.pop(); // underflow is a no-op
        assert_eq!(stack.last(), None);

        let root = Point::from((10.0, 20.0));
        stack.push(root);
        assert_eq!(stack.last(), Some(root));
        assert_eq!(stack.nested.capacity(), 0);

        let child = Point::from((30.0, 40.0));
        let grandchild = Point::from((50.0, 60.0));
        stack.push(child);
        assert_eq!(stack.last(), Some(child));
        stack.push(grandchild);
        assert_eq!(stack.last(), Some(grandchild));

        stack.pop();
        assert_eq!(stack.last(), Some(child));
        stack.pop();
        assert_eq!(stack.last(), Some(root));
        stack.pop();
        assert_eq!(stack.last(), None);
    }

    #[test]
    fn layers_imports_shell_buffer_once_and_reuses_texture_handle() {
        let source = include_str!("render.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let layers_at = source.find("fn layers<R>(").expect("layers");
        let push_layer_at = source[layers_at..]
            .find("\nfn push_layer<R>(")
            .expect("push_layer");
        let layers_body = &source[layers_at..layers_at + push_layer_at];

        assert_eq!(
            layers_body.matches("import_shell_texture(").count(),
            1,
            "layers() must import frame.shell DMA-BUF at most once"
        );
        assert!(
            layers_body.matches("shell_element_from_texture(").count() >= 4,
            "overlay, border sides, corners, and base shell must reuse the imported texture"
        );
        // Only the early-return shell_lock branch and separate frame.pages may call shell_element.
        let unlocked_start = layers_body
            .find("let shell_texture =")
            .expect("shell_texture import");
        let pages_start = layers_body
            .find("for page in &frame.pages")
            .expect("frame.pages loop");
        assert!(
            !layers_body[unlocked_start..pages_start].contains("shell_element("),
            "unlocked frame.shell paths must not re-enter shell_element/import_dmabuf"
        );
    }

    #[test]
    fn render_surface_tree_locks_user_data_once_and_writes_to_sink() {
        let source = include_str!("render.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn render_surface_tree_with_effect<R>(")
            .expect("render_surface_tree_with_effect");
        let end = source[start..]
            .find("\nfn crop_surface_element<R>(")
            .expect("crop_surface_element");
        let body = &source[start..start + end];

        assert!(
            body.contains("out: &mut Vec<SurfaceElement<R>>"),
            "render_surface_tree_with_effect must emit into a caller-supplied sink"
        );
        assert_eq!(
            body.matches("data_map.get::<RendererSurfaceStateUserData>()")
                .count(),
            1,
            "render_surface_tree_with_effect must lock RendererSurfaceStateUserData once per node"
        );
        assert!(
            !body.contains("let mut surfaces = Vec::new();"),
            "render_surface_tree_with_effect must not allocate a temporary Vec per call"
        );
    }

    #[test]
    fn frame_popup_alphas_is_arc_shared() {
        let mut frame = Frame::default();
        let clone = std::sync::Arc::clone(&frame.popup_alphas);
        assert!(std::sync::Arc::ptr_eq(&frame.popup_alphas, &clone));
        let mut map = std::collections::HashMap::new();
        map.insert(ObjectId::null(), 0.25_f32);
        frame.popup_alphas = std::sync::Arc::new(map);
        let shared = std::sync::Arc::clone(&frame.popup_alphas);
        assert!(std::sync::Arc::ptr_eq(&frame.popup_alphas, &shared));
        assert_eq!(shared.get(&ObjectId::null()), Some(&0.25_f32));
    }
}
