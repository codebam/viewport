// SPDX-License-Identifier: GPL-3.0-or-later
//
// ext-background-effect-v1, and the GLES framebuffer effect that makes its
// blur capability true. The global is deliberately created by the backend,
// after this renderer has proved it can compile and copy what the effect uses.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{Element, Id, RenderElement};
use smithay::backend::renderer::gles::{
    Capability as GlesCapability, GlesError, GlesFrame, GlesRenderer, GlesTexProgram, GlesTexture,
    Uniform, UniformName, UniformType,
};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet};
use smithay::backend::renderer::{
    Bind, BlitFrame, Frame as _, FrameContext, ImportAll, Offscreen, Renderer, Texture as _,
    TextureFilter,
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::user_data::UserDataMap;
use smithay::utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size};
use smithay::wayland::background_effect::{
    BackgroundEffectState, BackgroundEffectSurfaceCachedState, Capability,
    ExtBackgroundEffectHandler,
};
use smithay::wayland::compositor::{
    add_post_commit_hook, with_states, RectangleKind, RegionAttributes, SurfaceData,
};

use crate::state::ViewportState;

const BLUR_SHADER: &str = r#"#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;
#if defined(EXTERNAL)
uniform samplerExternalOES tex;
#else
uniform sampler2D tex;
#endif

uniform float alpha;
uniform vec2 texel_size;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

vec4 sample_at(vec2 offset) {
    vec2 edge = texel_size * 0.5;
    return texture2D(tex, clamp(v_coords + offset, edge, vec2(1.0) - edge));
}

void main() {
    vec2 radius = texel_size * 4.0;
    vec4 color = sample_at(vec2(0.0)) * 0.204164;
    color += sample_at(vec2( radius.x, 0.0)) * 0.123841;
    color += sample_at(vec2(-radius.x, 0.0)) * 0.123841;
    color += sample_at(vec2(0.0,  radius.y)) * 0.123841;
    color += sample_at(vec2(0.0, -radius.y)) * 0.123841;
    color += sample_at(vec2( radius.x,  radius.y)) * 0.075114;
    color += sample_at(vec2(-radius.x,  radius.y)) * 0.075114;
    color += sample_at(vec2( radius.x, -radius.y)) * 0.075114;
    color += sample_at(vec2(-radius.x, -radius.y)) * 0.075114;

#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0) * alpha;
#else
    color *= alpha;
#endif

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
"#;

const BLUR_DOWNSAMPLE: i32 = 4;
// BLUR_SHADER samples four downsampled texels from its centre sample.
const BLUR_SOURCE_PADDING: i32 = BLUR_DOWNSAMPLE * 4;
const MAX_REGION_OPERATIONS: usize = 256;
const MAX_RESOLVED_RECTS: usize = 1024;
/// Total rectangle subtractions one region may cost before it is abandoned.
///
/// [`MAX_RESOLVED_RECTS`] bounds how many fragments a region *ends* with, not
/// the work spent getting there: every `Add` subtracts all existing fragments
/// from the new rectangle one at a time, and a run of overlapping adds
/// re-fragments a near-limit result over and over. A commit inside both the
/// operation and fragment limits could still cost tens of millions of
/// subtractions and allocations on the main thread; this is the ceiling that
/// makes the cost of a commit predictable. A region that needs more is
/// dropped, which draws nothing, exactly as the other limits do.
const MAX_REGION_WORK: usize = 1 << 16;
const MAX_BLUR_TEXTURE_DIMENSION: i32 = 4096;
const MAX_BLUR_TEXTURE_PIXELS: i64 = 4 * 1024 * 1024;
const MAX_BACKGROUND_EFFECTS_PER_FRAME: usize = 64;

/// GPU work admitted into one independently composited image.
#[derive(Debug)]
pub(crate) struct BackgroundEffectBudget {
    remaining_effects: usize,
    remaining_texture_pixels: i64,
}

impl Default for BackgroundEffectBudget {
    fn default() -> Self {
        Self {
            remaining_effects: MAX_BACKGROUND_EFFECTS_PER_FRAME,
            remaining_texture_pixels: MAX_BLUR_TEXTURE_PIXELS,
        }
    }
}

impl BackgroundEffectBudget {
    fn take(&mut self, source_size: Size<i32, Physical>) -> bool {
        let Some((_, pixels)) = blur_texture_size(source_size.w, source_size.h) else {
            return false;
        };
        if self.remaining_effects == 0 || pixels > self.remaining_texture_pixels {
            return false;
        }
        self.remaining_effects -= 1;
        self.remaining_texture_pixels -= pixels;
        true
    }
}

#[derive(Debug, Clone)]
struct BlurProgram(GlesTexProgram);

#[derive(Debug)]
struct SurfaceEffectData(Mutex<SurfaceEffect>);

/// What one commit drew, kept for the last few commits: the commit and the
/// region list as it was then. `None` regions is a commit that requested
/// nothing.
type RegionHistory = Arc<Vec<(CommitCounter, Option<Arc<Vec<Rectangle<i32, Logical>>>>)>>;

/// How many committed region sets to keep. A damage tracker asks about the
/// commit it last drew, which is one step back on an output that is drawing;
/// past this many changes between two draws of one output the answer comes
/// from the geometry fallback instead.
const REGION_HISTORY: usize = 8;

#[derive(Debug)]
struct SurfaceEffect {
    id: Id,
    commit: CommitCounter,
    hook_registered: bool,
    forced: bool,
    raw_region: Option<Vec<(RectangleKind, Rectangle<i32, Logical>)>>,
    rects: Option<Arc<Vec<Rectangle<i32, Logical>>>>,
    /// The region list at the last few commits, oldest first.
    ///
    /// `damage_since` is asked "what changed since the commit the caller last
    /// drew", and the pixels a region change *removed* are named only by the
    /// regions of the earlier commits — the current list no longer contains
    /// them. The history lets the answer name them exactly; when the
    /// asked-for commit has aged out of it, damage falls back to the whole
    /// geometry, which is what it always did.
    ///
    /// Copy-on-write, so carrying it into a frame's element is one atomic
    /// increment and no copying — the element is rebuilt per output per frame.
    /// `forced` clears it: a forced effect draws the whole surface whatever
    /// the region list says, so no entry made around a force can name what
    /// was drawn.
    history: RegionHistory,
}

/// The parts of a surface effect a frame element is built from: the id, the
/// commit it was made at, the requested regions, and the history to diff.
type FrameState = (
    Id,
    CommitCounter,
    Option<Arc<Vec<Rectangle<i32, Logical>>>>,
    RegionHistory,
);

impl SurfaceEffect {
    /// Carry the effect's committed state into a frame element.
    ///
    /// `force_blur` is a change in what is drawn (the whole surface rather
    /// than the committed region), so toggling it advances the commit, and a
    /// forced effect carries no history: the whole surface cannot be named by
    /// what the region list drew.
    fn frame_state(&mut self, force_blur: bool) -> FrameState {
        self.set_forced(force_blur);
        let history = if force_blur {
            RegionHistory::default()
        } else {
            self.history.clone()
        };
        (self.id.clone(), self.commit, self.rects.clone(), history)
    }

    fn register_hook(&mut self) -> bool {
        if self.hook_registered {
            false
        } else {
            self.hook_registered = true;
            true
        }
    }

    fn raw_matches(&self, raw: Option<&[(RectangleKind, Rectangle<i32, Logical>)]>) -> bool {
        match (self.raw_region.as_deref(), raw) {
            (None, None) => true,
            (Some(left), Some(right)) => {
                left.len() == right.len()
                    && left.iter().zip(right.iter()).all(|((lk, lr), (rk, rr))| {
                        matches!(
                            (lk, rk),
                            (RectangleKind::Add, RectangleKind::Add)
                                | (RectangleKind::Subtract, RectangleKind::Subtract)
                        ) && lr == rr
                    })
            }
            _ => false,
        }
    }

    fn set_committed_with_raw(
        &mut self,
        raw: Option<Vec<(RectangleKind, Rectangle<i32, Logical>)>>,
        rects: Option<Arc<Vec<Rectangle<i32, Logical>>>>,
    ) -> bool {
        self.raw_region = raw;
        self.set_committed(rects)
    }

    fn set_committed(&mut self, rects: Option<Arc<Vec<Rectangle<i32, Logical>>>>) -> bool {
        if self.rects == rects {
            return false;
        }
        self.rects = rects.clone();
        self.commit.increment();
        let history = Arc::make_mut(&mut self.history);
        if self.forced {
            history.clear();
        } else {
            history.push((self.commit, rects));
            if history.len() > REGION_HISTORY {
                history.remove(0);
            }
        }
        true
    }

    fn set_forced(&mut self, forced: bool) {
        if self.forced != forced {
            self.forced = forced;
            self.commit.increment();
            // What the effect draws changes wholesale — see `history`.
            Arc::make_mut(&mut self.history).clear();
        }
    }
}

impl Default for SurfaceEffectData {
    fn default() -> Self {
        Self(Mutex::new(SurfaceEffect {
            id: Id::new(),
            commit: CommitCounter::default(),
            hook_registered: false,
            forced: false,
            raw_region: None,
            rects: None,
            history: RegionHistory::default(),
        }))
    }
}

/// One requested blur, already placed in this output's physical coordinates.
#[derive(Debug)]
pub struct BackgroundEffectRenderElement {
    id: Id,
    commit: CommitCounter,
    geometry: Rectangle<i32, Physical>,
    alpha: f32,
    /// Requested pixels, relative to `geometry` and numerically in pixels.
    regions: Vec<Rectangle<i32, Buffer>>,
    /// The region lists at and since the commit a caller may last have drawn,
    /// in the surface's own logical pixels — mapped through `surface_size`
    /// and `surface_geometry`, exactly as `regions` was, only when
    /// `damage_since` is asked. Empty when nothing can name the old regions
    /// (a shell overlay, a forced effect), which is when the whole geometry
    /// is damaged instead.
    history: RegionHistory,
    /// What the history's rectangles are measured against, as `render_element`
    /// mapped `regions`. Meaningless without a non-empty `history`.
    surface_size: Size<i32, Logical>,
    surface_geometry: Rectangle<i32, Physical>,
}

impl Element for BackgroundEffectRenderElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size((self.geometry.size.w as f64, self.geometry.size.h as f64).into())
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn damage_since(
        &self,
        _scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        if commit == Some(self.commit) {
            return DamageSet::default();
        }
        // What has to be repainted is every pixel drawn at or after the
        // caller's commit — including the ones a region change has since
        // *removed*, which only the older entries of the history name. The
        // regions are mapped through `src` exactly as the draw paths map the
        // ones they paint, and no more than those: `geometry` is the regions
        // padded by `BLUR_SOURCE_PADDING` for the kernel's source samples,
        // the padding is source-only and painted by nothing, and reporting it
        // as damage cost a repaint and a backdrop re-capture of a box up to
        // 32 px wider per axis than the effect ever puts pixels in.
        let from = commit.and_then(|commit| self.history.iter().position(|(at, _)| *at == commit));
        let Some(from) = from else {
            // Never drawn before, or the commit asked about has aged out of
            // the history — or was never in it, for an effect whose old
            // regions nothing keeps (a shell overlay). What was removed
            // cannot be named, so the whole geometry is damaged as it always
            // was: over-painting is wasteful, under-painting leaves the last
            // blur on screen.
            return DamageSet::from_slice(&[Rectangle::from_size(self.geometry.size)]);
        };
        let mut damage = Vec::new();
        for (_, rects) in &self.history[from..] {
            let Some(rects) = rects else {
                continue;
            };
            for region in rects.iter() {
                let Some(absolute) =
                    map_surface_region(*region, self.surface_size, self.surface_geometry)
                else {
                    continue;
                };
                let relative = Rectangle::<i32, Buffer>::new(
                    (
                        absolute.loc.x - self.geometry.loc.x,
                        absolute.loc.y - self.geometry.loc.y,
                    )
                        .into(),
                    (absolute.size.w, absolute.size.h).into(),
                );
                if let Some(mapped) = map_region(relative, self.src(), self.geometry.size) {
                    damage.push(mapped);
                }
            }
        }
        DamageSet::from_slice(&damage)
    }

    fn alpha(&self) -> f32 {
        self.alpha
    }

    fn is_framebuffer_effect(&self) -> bool {
        true
    }
}

/// Renderer half of the framebuffer effect.
///
/// Vulkan implements this as unavailable: its compositor never advertises the
/// protocol, so no element can be requested there. Keeping the no-op impl lets
/// the renderer-neutral element list stay one type for both DRM renderers.
pub trait BackgroundEffectRenderer: Renderer {
    fn background_effects_available(&self) -> bool {
        false
    }

    // The frame's lifetimes are named, with the GAT's own bounds stated:
    // an elided `Self::Frame<'_, '_>` leaves them late-bound, and a
    // renderer that borrows anything (the cross-GPU wrapper) cannot prove
    // `Self: 'frame` for a late-bound lifetime — the impl would be
    // rejected before a single frame was drawn.
    fn draw_background_effect<'frame, 'buffer>(
        _effect: &BackgroundEffectRenderElement,
        _frame: &mut Self::Frame<'frame, 'buffer>,
        _src: Rectangle<f64, Buffer>,
        _dst: Rectangle<i32, Physical>,
        _damage: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), Self::Error>
    where
        'buffer: 'frame,
        Self: 'frame,
    {
        Ok(())
    }

    fn capture_background_effect<'frame, 'buffer>(
        _effect: &BackgroundEffectRenderElement,
        _frame: &mut Self::Frame<'frame, 'buffer>,
        _src: Rectangle<f64, Buffer>,
        _dst: Rectangle<i32, Physical>,
        _cache: &UserDataMap,
    ) -> Result<(), Self::Error>
    where
        'buffer: 'frame,
        Self: 'frame,
    {
        Ok(())
    }
}

impl BackgroundEffectRenderer for viewport_vulkan::VulkanRenderer {
    fn background_effects_available(&self) -> bool {
        true
    }

    fn draw_background_effect<'frame, 'buffer>(
        effect: &BackgroundEffectRenderElement,
        frame: &mut viewport_vulkan::VulkanFrame<'frame, 'buffer>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), viewport_vulkan::Error>
    where
        'buffer: 'frame,
        Self: 'frame,
    {
        effect.draw_vulkan(frame, src, dst, damage, cache)
    }

    fn capture_background_effect<'frame, 'buffer>(
        effect: &BackgroundEffectRenderElement,
        frame: &mut viewport_vulkan::VulkanFrame<'frame, 'buffer>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        cache: &UserDataMap,
    ) -> Result<(), viewport_vulkan::Error>
    where
        'buffer: 'frame,
        Self: 'frame,
    {
        effect.capture_vulkan(frame, src, dst, cache)
    }
}

impl BackgroundEffectRenderer for GlesRenderer {
    fn background_effects_available(&self) -> bool {
        self.egl_context()
            .user_data()
            .get::<BlurProgram>()
            .is_some()
    }

    fn draw_background_effect<'frame, 'buffer>(
        effect: &BackgroundEffectRenderElement,
        frame: &mut GlesFrame<'frame, 'buffer>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError>
    where
        'buffer: 'frame,
        Self: 'frame,
    {
        effect.draw_gles(frame, src, dst, damage, cache)
    }

    fn capture_background_effect<'frame, 'buffer>(
        effect: &BackgroundEffectRenderElement,
        frame: &mut GlesFrame<'frame, 'buffer>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        cache: &UserDataMap,
    ) -> Result<(), GlesError>
    where
        'buffer: 'frame,
        Self: 'frame,
    {
        effect.capture_gles(frame, src, dst, cache)
    }
}

impl<R> RenderElement<R> for BackgroundEffectRenderElement
where
    R: BackgroundEffectRenderer,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        R::draw_background_effect(self, frame, src, dst, damage, cache)
    }

    fn capture_framebuffer(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        cache: &UserDataMap,
    ) -> Result<(), R::Error> {
        R::capture_background_effect(self, frame, src, dst, cache)
    }
}

#[derive(Debug, Default)]
struct GlesEffectCache {
    texture: Option<GlesTexture>,
    captured: Option<CapturedFramebuffer>,
    damage: Vec<Rectangle<i32, Physical>>,
}

#[derive(Debug, Clone, Copy)]
struct CapturedFramebuffer {
    dst: Rectangle<i32, Physical>,
    transform: smithay::utils::Transform,
}

/// The Vulkan capture, and the offscreen target it lives in.
///
/// The DMA-BUF is kept beside the texture because the imported image reads its
/// memory; the texture alone would be a view of a buffer nobody owns.
#[derive(Default)]
struct VulkanEffectCache {
    target: Option<Dmabuf>,
    /// The image the target was bound to, handed back by `capture_to`. Kept
    /// rather than imported again: a second import is a second `VkImage` over
    /// the same memory with its own layout, and the blur would sample one while
    /// the capture wrote the other.
    image: Option<std::sync::Arc<viewport_vulkan::Image>>,
    /// The downsampled size the target was allocated at.
    size: Option<Size<i32, Buffer>>,
    captured: Option<CapturedFramebuffer>,
    damage: Vec<Rectangle<i32, Physical>>,
}

impl GlesEffectCache {
    /// Prepare for a capture from `source_size`: returns the downsampled
    /// target size, dropping a texture of the wrong size and any picture the
    /// last draw sampled.
    ///
    /// Clearing `captured` up front is what makes a failed capture draw
    /// nothing: the GPU work that follows can fail (`create_buffer`, `bind`,
    /// `blit_to`, `wait`), and a picture the framebuffer no longer holds must
    /// not be left for the draw to sample. A later successful capture sets it
    /// again, so the failure is not sticky. `None` means the source cannot be
    /// captured at all, and the cache is left empty.
    fn prepare_capture(&mut self, source_size: Size<i32, Buffer>) -> Option<Size<i32, Buffer>> {
        let Some((size, _)) = blur_texture_size(source_size.w, source_size.h) else {
            self.texture = None;
            self.captured = None;
            return None;
        };
        if self
            .texture
            .as_ref()
            .is_some_and(|texture| texture.size() != size)
        {
            self.texture = None;
        }
        self.captured = None;
        Some(size)
    }
}

impl VulkanEffectCache {
    /// Drop everything the capture owns except the damage buffer, which is a
    /// per-frame scratch allocation the draws reuse. Called when the capture
    /// size changes and when it is refused outright, so a later capture cannot
    /// inherit an image of the wrong size.
    fn reset(&mut self) {
        self.target = None;
        self.image = None;
        self.size = None;
        self.captured = None;
    }

    /// Prepare for a capture from `source_size`: returns the downsampled
    /// target size, resetting the capture when the size changed or cannot be
    /// captured at all, and dropping the picture the last draw sampled.
    ///
    /// `captured` is cleared before the GPU work starts, exactly as in
    /// [`GlesEffectCache::prepare_capture`]: a `create_buffer` or `capture_to`
    /// failure must draw nothing rather than the backdrop another frame
    /// captured. The target and image survive a same-size recapture so their
    /// allocation and import are reused; the next successful capture sets
    /// `captured` again.
    fn prepare_capture(&mut self, source_size: Size<i32, Buffer>) -> Option<Size<i32, Buffer>> {
        let Some((size, _)) = blur_texture_size(source_size.w, source_size.h) else {
            self.reset();
            return None;
        };
        if self.size != Some(size) {
            self.reset();
        }
        self.captured = None;
        Some(size)
    }
}

impl BackgroundEffectRenderElement {
    /// A blur region of the shell, which is a buffer and not a client.
    ///
    /// The same geometry and region arithmetic as a client's request, with the
    /// surface metadata replaced by what came over the socket. `commit` is the
    /// shell's overlay counter, so a moved rectangle repaints what was under
    /// the old one.
    ///
    /// The shell's blur obeys the frame's effect budget like every client's.
    ///
    /// `shell.overlay` may carry up to `MAX_SHELL_OVERLAYS` rectangles in one
    /// message and every one of them may ask to blur and cover a screen, so the
    /// unbudgeted path allocated an offscreen capture per rectangle: past the
    /// per-frame count or the total texture pixels the overlay is drawn flat
    /// rather than holding tens of gigabytes of unusable captures.
    pub(crate) fn for_shell(
        id: Id,
        requested: Rectangle<i32, Physical>,
        commit: CommitCounter,
        budget: &mut BackgroundEffectBudget,
    ) -> Option<Self> {
        // A rectangle with no area draws nothing. `expand_blur_geometry`
        // would pad it out to a 32x32 source box, so admitting it here would
        // spend the frame's budget, capture the framebuffer and emit damage
        // for an overlay that never puts a pixel on screen. Negative extents
        // are just as empty and must not be expanded either.
        if requested.size.w <= 0 || requested.size.h <= 0 {
            return None;
        }
        let geometry = expand_blur_geometry(requested);
        if !budget.take(geometry.size) {
            return None;
        }
        Some(Self {
            id,
            commit,
            geometry,
            alpha: 1.0,
            regions: vec![Rectangle::new(
                (
                    requested.loc.x - geometry.loc.x,
                    requested.loc.y - geometry.loc.y,
                )
                    .into(),
                (requested.size.w, requested.size.h).into(),
            )],
            // No history: the shell's overlay counter is shared across
            // overlays and nothing keeps what one of them drew at each of its
            // values, so a commit change falls back to the whole geometry.
            history: RegionHistory::default(),
            surface_size: Size::from((0, 0)),
            surface_geometry: Rectangle::default(),
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(requested: Rectangle<i32, Physical>) -> Self {
        let geometry = expand_blur_geometry(requested);
        Self {
            id: Id::new(),
            commit: CommitCounter::default(),
            geometry,
            alpha: 1.0,
            regions: vec![Rectangle::new(
                (
                    requested.loc.x - geometry.loc.x,
                    requested.loc.y - geometry.loc.y,
                )
                    .into(),
                (requested.size.w, requested.size.h).into(),
            )],
            history: RegionHistory::default(),
            surface_size: Size::from((0, 0)),
            surface_geometry: Rectangle::default(),
        }
    }

    /// Restrict pixels drawn by a layout crop without discarding backdrop
    /// source padding around them.
    pub(crate) fn clip_regions(&mut self, clip: Rectangle<i32, Physical>) -> bool {
        self.regions = self
            .regions
            .iter()
            .filter_map(|region| {
                let absolute = Rectangle::<i32, Physical>::new(
                    self.geometry.loc + Point::from((region.loc.x, region.loc.y)),
                    (region.size.w, region.size.h).into(),
                );
                let clipped = absolute.intersection(clip)?;
                Some(Rectangle::<i32, Buffer>::new(
                    (
                        clipped.loc.x - self.geometry.loc.x,
                        clipped.loc.y - self.geometry.loc.y,
                    )
                        .into(),
                    (clipped.size.w, clipped.size.h).into(),
                ))
            })
            .collect();
        !self.regions.is_empty()
    }

    fn capture_gles(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        cache: &UserDataMap,
    ) -> Result<(), GlesError> {
        let output = Rectangle::from_size(frame.output_size());
        let Some(clamped) = dst.intersection(output) else {
            return Ok(());
        };
        let transformed = frame
            .transformation()
            .transform_rect_in(clamped, &output.size);
        // Keep scratch storage at the pre-wrapper source resolution. Overview
        // animations then scale the blur instead of reallocating it every frame.
        let clamp_scale = clamped.size.to_f64() / dst.size.to_f64();
        let source_size = Size::<i32, Buffer>::from((
            (src.size.w * clamp_scale.x).round().max(1.0) as i32,
            (src.size.h * clamp_scale.y).round().max(1.0) as i32,
        ));
        let source_size = frame.transformation().transform_size(source_size);
        let cache = cache.get_or_insert::<RefCell<GlesEffectCache>, _>(Default::default);
        let size = {
            let mut cache = cache.borrow_mut();
            let Some(size) = cache.prepare_capture(source_size) else {
                return Ok(());
            };
            size
        };
        // A cloned handle and no borrow of the cache: `create_buffer`
        // allocates on the GL context, and `blit_to` and the wait below draw
        // through the frame. A re-entrant draw or capture of this element
        // while the cache is borrowed is a `BorrowMutError` panic on the
        // render thread. The Vulkan twin drops its borrow before the GPU work
        // for exactly this reason. (`frame.wait` can also block the CPU when
        // the fence fallback runs, which must not happen with anything
        // borrowed either.) `GlesTexture` is a shared handle, so the clone
        // below is the same texture, not a copy.
        //
        // The clone is taken in its own statement: a `match` on a `borrow()`
        // temporary keeps the guard alive through the arms, which is the
        // borrow this path exists to drop.
        let existing = { cache.borrow().texture.clone() };
        let mut texture = match existing {
            Some(texture) => texture,
            None => {
                let mut renderer = frame.renderer();
                let created: GlesTexture =
                    renderer.as_mut().create_buffer(Fourcc::Abgr8888, size)?;
                drop(renderer);
                cache.borrow_mut().texture = Some(created.clone());
                created
            }
        };
        let mut renderer = frame.renderer();
        let mut target = renderer.as_mut().bind(&mut texture)?;
        drop(renderer);
        let sync = frame.blit_to(
            &mut target,
            transformed,
            Rectangle::from_size((size.w, size.h).into()),
            TextureFilter::Linear,
        )?;
        frame.wait(&sync)?;
        drop(target);
        cache.borrow_mut().captured = Some(CapturedFramebuffer {
            dst: clamped,
            transform: frame.transformation(),
        });
        Ok(())
    }

    fn draw_gles(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        let Some(cell) = cache.and_then(|cache| cache.get::<RefCell<GlesEffectCache>>()) else {
            return Ok(());
        };
        let output = Rectangle::from_size(frame.output_size());

        // Before the cache is borrowed at all: the lookup draws nothing but
        // does take the renderer, and no borrow of the cache survives any
        // touch of the frame below.
        let program = {
            let renderer = frame.renderer();
            renderer
                .as_ref()
                .egl_context()
                .user_data()
                .get::<BlurProgram>()
                .cloned()
        };
        let Some(program) = program else {
            return Ok(());
        };

        let (texture, captured, clamped) = {
            let mut cache = cell.borrow_mut();
            let Some(texture) = cache.texture.clone() else {
                return Ok(());
            };
            let Some(captured) = cache.captured else {
                return Ok(());
            };
            let Some(clamped) = dst
                .intersection(output)
                .and_then(|draw| draw.intersection(captured.dst))
            else {
                return Ok(());
            };
            let clamp = Rectangle::new(clamped.loc - dst.loc, clamped.size);
            gather_damage(
                &self.regions,
                src,
                dst.size,
                damage,
                clamp,
                &mut cache.damage,
            );
            if cache.damage.is_empty() {
                return Ok(());
            }
            (texture, captured, clamped)
        };

        let size = texture.size();
        let uniforms = [Uniform::new(
            "texel_size",
            [1.0 / size.w.max(1) as f32, 1.0 / size.h.max(1) as f32],
        )];
        let texture_src = captured_source(captured, clamped, texture.size());
        with_damage_scratch(
            cell,
            |cache| &mut cache.damage,
            |damage| {
                frame.render_texture_from_to(
                    &texture,
                    texture_src,
                    clamped,
                    damage,
                    &[],
                    captured.transform.invert(),
                    self.alpha,
                    Some(&program.0),
                    &uniforms,
                )
            },
        )
    }

    /// Capture the framebuffer behind the surface into a quarter-resolution
    /// offscreen target. The Vulkan half of [`Self::capture_gles`].
    fn capture_vulkan(
        &self,
        frame: &mut viewport_vulkan::VulkanFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        cache: &UserDataMap,
    ) -> Result<(), viewport_vulkan::Error> {
        let output = Rectangle::from_size(frame.output_size());
        let Some(clamped) = dst.intersection(output) else {
            return Ok(());
        };
        let transformed = frame
            .transformation()
            .transform_rect_in(clamped, &output.size);
        let clamp_scale = clamped.size.to_f64() / dst.size.to_f64();
        let source_size = Size::<i32, Buffer>::from((
            (src.size.w * clamp_scale.x).round().max(1.0) as i32,
            (src.size.h * clamp_scale.y).round().max(1.0) as i32,
        ));
        let source_size = frame.transformation().transform_size(source_size);
        let cache = cache.get_or_insert::<RefCell<VulkanEffectCache>, _>(Default::default);
        let size = {
            let mut cache = cache.borrow_mut();
            let Some(size) = cache.prepare_capture(source_size) else {
                return Ok(());
            };
            size
        };

        // Neither `create_buffer` nor `capture_to` runs with the cache
        // borrowed: both need the frame's renderer mutably, and a re-entrant
        // capture or draw of this element while the borrow is alive is a
        // `BorrowMutError` panic on the render thread. A blocking
        // `capture_to` — it waits on the GPU — must not hold it either. The
        // target is taken out of the cache for the duration and handed back
        // below, so its allocation still survives between frames. Taken in its
        // own statement, because a `match` on a `borrow_mut()` temporary keeps
        // the guard alive through the arms.
        let existing = { cache.borrow_mut().target.take() };
        let mut target: Dmabuf = match existing {
            Some(target) => target,
            None => {
                // The renderer guard borrows the frame, and it is dropped at
                // the end of this arm — before `capture_to` borrows the frame
                // again for the copy.
                let mut renderer = frame.renderer();
                renderer.as_mut().create_buffer(Fourcc::Abgr8888, size)?
            }
        };
        let transform = frame.transformation();
        let image = match frame.capture_to(
            &mut target,
            transformed,
            Rectangle::from_size((size.w, size.h).into()),
            TextureFilter::Linear,
        ) {
            Ok(image) => image,
            Err(error) => {
                // The allocation is sound and worth keeping; the pixels are
                // not, and nothing may be drawn from a capture that did not
                // happen.
                let mut cache = cache.borrow_mut();
                cache.target = Some(target);
                cache.image = None;
                cache.captured = None;
                return Err(error);
            }
        };
        {
            let mut cache = cache.borrow_mut();
            cache.target = Some(target);
            cache.image = Some(image);
            cache.size = Some(size);
            cache.captured = Some(CapturedFramebuffer {
                dst: clamped,
                transform,
            });
        }
        Ok(())
    }

    /// Draw the captured target back through the nine-tap blur. The Vulkan
    /// half of [`Self::draw_gles`].
    fn draw_vulkan(
        &self,
        frame: &mut viewport_vulkan::VulkanFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), viewport_vulkan::Error> {
        let Some(cell) = cache.and_then(|cache| cache.get::<RefCell<VulkanEffectCache>>()) else {
            return Ok(());
        };
        let output = Rectangle::from_size(frame.output_size());

        let (image, captured, clamped) = {
            let mut cache = cell.borrow_mut();
            let Some(image) = cache.image.clone() else {
                return Ok(());
            };
            let Some(captured) = cache.captured else {
                return Ok(());
            };
            let Some(clamped) = dst
                .intersection(output)
                .and_then(|draw| draw.intersection(captured.dst))
            else {
                return Ok(());
            };
            let clamp = Rectangle::new(clamped.loc - dst.loc, clamped.size);
            gather_damage(
                &self.regions,
                src,
                dst.size,
                damage,
                clamp,
                &mut cache.damage,
            );
            if cache.damage.is_empty() {
                return Ok(());
            }
            (image, captured, clamped)
        };

        let texture_src = captured_source(
            captured,
            clamped,
            (image.width() as i32, image.height() as i32).into(),
        );
        // Taken rather than borrowed, and put back afterwards: the frame needs
        // the renderer mutably, so no borrow may be alive while it draws, and
        // returning the buffer to the cache lets the next frame reuse the
        // allocation instead of reallocating it — the same contract draw_gles
        // keeps.
        with_damage_scratch(
            cell,
            |cache| &mut cache.damage,
            |damage| frame.draw_background_blur(&image, texture_src, clamped, damage, self.alpha),
        )
    }
}

/// Restrict an effect's requested regions to the damage and clip of one draw,
/// relative to the clipped rectangle, in `scratch`.
fn gather_damage(
    regions: &[Rectangle<i32, Buffer>],
    src: Rectangle<f64, Buffer>,
    dst_size: Size<i32, Physical>,
    damage: &[Rectangle<i32, Physical>],
    clamp: Rectangle<i32, Physical>,
    scratch: &mut Vec<Rectangle<i32, Physical>>,
) {
    scratch.clear();
    if damage.is_empty() || regions.is_empty() {
        return;
    }
    for region in regions {
        let Some(mapped) = map_region(*region, src, dst_size) else {
            continue;
        };
        for damaged in damage {
            let Some(mut draw) = mapped
                .intersection(*damaged)
                .and_then(|draw| draw.intersection(clamp))
            else {
                continue;
            };
            draw.loc -= clamp.loc;
            scratch.push(draw);
        }
    }
}

/// Run a draw with a cache's damage scratch taken out, and put its allocation
/// back afterwards — whether the draw succeeded or failed.
///
/// Taking it out first means no borrow of the cache is alive while the frame
/// draws through itself, so a re-entrant draw or capture of this element cannot
/// panic with `BorrowMutError` on the render thread. The same `Vec` goes back
/// into the cache, so the next draw reuses the allocation instead of starting
/// empty.
fn with_damage_scratch<C, R>(
    cell: &RefCell<C>,
    mut scratch: impl FnMut(&mut C) -> &mut Vec<Rectangle<i32, Physical>>,
    draw: impl FnOnce(&[Rectangle<i32, Physical>]) -> R,
) -> R {
    let damage = {
        let mut cache = cell.borrow_mut();
        std::mem::take(scratch(&mut cache))
    };
    let result = draw(&damage);
    let mut cache = cell.borrow_mut();
    *scratch(&mut cache) = damage;
    result
}

/// The captured texture is laid out in framebuffer-transform coordinates.
/// Pick the matching part when a wrapper draws the effect as rounded bands.
fn captured_source(
    captured: CapturedFramebuffer,
    drawn: Rectangle<i32, Physical>,
    texture_size: Size<i32, Buffer>,
) -> Rectangle<f64, Buffer> {
    let relative = Rectangle::new(drawn.loc - captured.dst.loc, drawn.size);
    let source = captured
        .transform
        .transform_rect_in(relative, &captured.dst.size);
    let captured_size = captured.transform.transform_size(captured.dst.size);
    let scale_x = f64::from(texture_size.w) / f64::from(captured_size.w);
    let scale_y = f64::from(texture_size.h) / f64::from(captured_size.h);
    Rectangle::new(
        (
            f64::from(source.loc.x) * scale_x,
            f64::from(source.loc.y) * scale_y,
        )
            .into(),
        (
            f64::from(source.size.w) * scale_x,
            f64::from(source.size.h) * scale_y,
        )
            .into(),
    )
}

/// Map one region from the element's original source into draw-relative pixels.
fn map_region(
    region: Rectangle<i32, Buffer>,
    src: Rectangle<f64, Buffer>,
    dst_size: smithay::utils::Size<i32, Physical>,
) -> Option<Rectangle<i32, Physical>> {
    let region = region.to_f64().intersection(src)?;
    if src.size.w <= 0.0 || src.size.h <= 0.0 {
        return None;
    }
    let scale_x = f64::from(dst_size.w) / src.size.w;
    let scale_y = f64::from(dst_size.h) / src.size.h;
    let x1 = ((region.loc.x - src.loc.x) * scale_x).round() as i32;
    let y1 = ((region.loc.y - src.loc.y) * scale_y).round() as i32;
    let x2 = ((region.loc.x + region.size.w - src.loc.x) * scale_x).round() as i32;
    let y2 = ((region.loc.y + region.size.h - src.loc.y) * scale_y).round() as i32;
    let rect = Rectangle::new((x1, y1).into(), (x2 - x1, y2 - y1).into());
    (!rect.is_empty()).then_some(rect)
}

/// Build the effect paired with one imported Wayland surface element.
pub(crate) fn render_element<R>(
    states: &SurfaceData,
    surface: &WaylandSurfaceRenderElement<R>,
    scale: Scale<f64>,
    force_blur: bool,
    budget: &mut BackgroundEffectBudget,
) -> Option<BackgroundEffectRenderElement>
where
    R: Renderer + ImportAll,
{
    let data = if force_blur {
        states
            .data_map
            .get_or_insert_threadsafe(SurfaceEffectData::default)
    } else {
        states.data_map.get::<SurfaceEffectData>()?
    };
    let (id, commit, rects, history) = {
        let mut data = data.0.lock().unwrap_or_else(|e| e.into_inner());
        data.frame_state(force_blur)
    };

    let view = surface.view();
    let surface_geometry = surface.geometry(scale);
    let forced;
    let rects: &[Rectangle<i32, Logical>] = if force_blur {
        forced = [Rectangle::from_size(view.dst)];
        &forced
    } else {
        rects.as_deref()?
    };
    let mut requested_geometry: Option<Rectangle<i32, Physical>> = None;
    let mut count = 0usize;
    for rect in rects {
        let Some(mapped) = map_surface_region(*rect, view.dst, surface_geometry)
            .filter(|mapped| !mapped.is_empty())
        else {
            continue;
        };
        requested_geometry = Some(match requested_geometry {
            Some(acc) => acc.merge(mapped),
            None => mapped,
        });
        count += 1;
    }
    let geometry = expand_blur_geometry(requested_geometry?);
    if !budget.take(geometry.size) {
        return None;
    }
    let mut regions = Vec::with_capacity(count);
    for rect in rects {
        let Some(mapped) = map_surface_region(*rect, view.dst, surface_geometry)
            .filter(|mapped| !mapped.is_empty())
        else {
            continue;
        };
        regions.push(Rectangle::<i32, Buffer>::new(
            (mapped.loc.x - geometry.loc.x, mapped.loc.y - geometry.loc.y).into(),
            (mapped.size.w, mapped.size.h).into(),
        ));
    }

    Some(BackgroundEffectRenderElement {
        id,
        commit,
        geometry,
        alpha: surface.alpha(),
        regions,
        history,
        surface_size: view.dst,
        surface_geometry,
    })
}

pub(crate) fn expand_blur_geometry(geometry: Rectangle<i32, Physical>) -> Rectangle<i32, Physical> {
    let x1 = geometry.loc.x.saturating_sub(BLUR_SOURCE_PADDING);
    let y1 = geometry.loc.y.saturating_sub(BLUR_SOURCE_PADDING);
    let x2 = geometry
        .loc
        .x
        .saturating_add(geometry.size.w)
        .saturating_add(BLUR_SOURCE_PADDING);
    let y2 = geometry
        .loc
        .y
        .saturating_add(geometry.size.h)
        .saturating_add(BLUR_SOURCE_PADDING);
    Rectangle::new(
        (x1, y1).into(),
        (x2.saturating_sub(x1), y2.saturating_sub(y1)).into(),
    )
}

fn blur_texture_size(width: i32, height: i32) -> Option<(Size<i32, Buffer>, i64)> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let downsample = i64::from(BLUR_DOWNSAMPLE);
    let width = (i64::from(width) + downsample - 1) / downsample;
    let height = (i64::from(height) + downsample - 1) / downsample;
    if width > i64::from(MAX_BLUR_TEXTURE_DIMENSION)
        || height > i64::from(MAX_BLUR_TEXTURE_DIMENSION)
    {
        return None;
    }
    let pixels = width.checked_mul(height)?;
    if pixels > MAX_BLUR_TEXTURE_PIXELS {
        return None;
    }
    let size = Size::from((i32::try_from(width).ok()?, i32::try_from(height).ok()?));
    Some((size, pixels))
}

fn map_surface_region(
    region: Rectangle<i32, Logical>,
    surface_size: smithay::utils::Size<i32, Logical>,
    surface_geometry: Rectangle<i32, Physical>,
) -> Option<Rectangle<i32, Physical>> {
    if surface_size.w <= 0 || surface_size.h <= 0 {
        return None;
    }
    let region = region.intersection(Rectangle::from_size(surface_size))?;
    let scale_x = f64::from(surface_geometry.size.w) / f64::from(surface_size.w);
    let scale_y = f64::from(surface_geometry.size.h) / f64::from(surface_size.h);
    let x1 = (f64::from(region.loc.x) * scale_x).round() as i32;
    let y1 = (f64::from(region.loc.y) * scale_y).round() as i32;
    let x2 = (f64::from(region.loc.x + region.size.w) * scale_x).round() as i32;
    let y2 = (f64::from(region.loc.y + region.size.h) * scale_y).round() as i32;
    Rectangle::new(
        surface_geometry.loc + Point::<i32, Physical>::from((x1, y1)),
        (x2 - x1, y2 - y1).into(),
    )
    .intersection(surface_geometry)
}

#[cfg(test)]
fn committed_region(states: &SurfaceData) -> Option<RegionAttributes> {
    if !states
        .cached_state
        .has::<BackgroundEffectSurfaceCachedState>()
    {
        return None;
    }
    let mut cached = states
        .cached_state
        .get::<BackgroundEffectSurfaceCachedState>();
    let current = cached.current();
    if current
        .blur_region
        .as_ref()
        .is_some_and(|region| region.rects.len() > MAX_REGION_OPERATIONS)
    {
        current.blur_region = None;
    }
    current.blur_region.clone()
}

/// Resolve ordered region add/subtract operations into disjoint rectangles.
#[cfg(test)]
fn resolve_region(region: &RegionAttributes) -> Vec<Rectangle<i32, Logical>> {
    resolve_region_within(region, MAX_REGION_WORK)
}

/// [`resolve_region`] with an explicit work budget, so a test can prove the
/// budget — and not some other limit — is what refuses an expensive commit.
#[cfg(test)]
fn resolve_region_within(
    region: &RegionAttributes,
    work_budget: usize,
) -> Vec<Rectangle<i32, Logical>> {
    resolve_region_rects(&region.rects, work_budget)
}

fn resolve_region_rects(
    ops: &[(RectangleKind, Rectangle<i32, Logical>)],
    work_budget: usize,
) -> Vec<Rectangle<i32, Logical>> {
    if ops.len() > MAX_REGION_OPERATIONS {
        return Vec::new();
    }
    let mut resolved = Vec::new();
    let mut added = Vec::new();
    let mut next = Vec::new();
    let mut work = 0usize;
    for (kind, rect) in ops {
        if rect.is_empty() {
            continue;
        }
        match kind {
            RectangleKind::Add => {
                added.clear();
                added.push(*rect);
                for existing in &resolved {
                    // Charged per fragment the add still holds: that is the
                    // multiplication the old code did implicitly, one whole
                    // `Vec` per existing rectangle.
                    work = work.saturating_add(added.len());
                    if work > work_budget {
                        return Vec::new();
                    }
                    next.clear();
                    for &part in &added {
                        subtract_into(part, *existing, &mut next);
                    }
                    std::mem::swap(&mut added, &mut next);
                    if added.len() > MAX_RESOLVED_RECTS {
                        return Vec::new();
                    }
                    if added.is_empty() {
                        break;
                    }
                }
                resolved.append(&mut added);
            }
            RectangleKind::Subtract => {
                work = work.saturating_add(resolved.len());
                if work > work_budget {
                    return Vec::new();
                }
                next.clear();
                for &part in &resolved {
                    subtract_into(part, *rect, &mut next);
                }
                std::mem::swap(&mut resolved, &mut next);
            }
        }
        if resolved.len() > MAX_RESOLVED_RECTS {
            return Vec::new();
        }
    }
    resolved
}

/// Subtract `cut` from `from` into at most 4 disjoint rectangles on the stack,
/// using `i64` edge arithmetic so extreme `i32` coordinates cannot overflow.
fn subtract_inline(
    from: Rectangle<i32, Logical>,
    cut: Rectangle<i32, Logical>,
) -> ([Rectangle<i32, Logical>; 4], usize) {
    let empty = Rectangle::default();
    let mut out = [empty; 4];
    let fx1 = i64::from(from.loc.x);
    let fy1 = i64::from(from.loc.y);
    let fx2 = fx1 + i64::from(from.size.w.max(0));
    let fy2 = fy1 + i64::from(from.size.h.max(0));
    if fx2 <= fx1 || fy2 <= fy1 {
        return (out, 0);
    }
    let cx1 = i64::from(cut.loc.x);
    let cy1 = i64::from(cut.loc.y);
    let cx2 = cx1 + i64::from(cut.size.w.max(0));
    let cy2 = cy1 + i64::from(cut.size.h.max(0));
    let ix1 = fx1.max(cx1);
    let iy1 = fy1.max(cy1);
    let ix2 = fx2.min(cx2);
    let iy2 = fy2.min(cy2);
    if ix2 <= ix1 || iy2 <= iy1 {
        out[0] = from;
        return (out, 1);
    }
    let mut len = 0usize;
    let mut push = |x1: i64, y1: i64, x2: i64, y2: i64| {
        out[len] = Rectangle::new(
            (x1 as i32, y1 as i32).into(),
            ((x2 - x1) as i32, (y2 - y1) as i32).into(),
        );
        len += 1;
    };
    if fy1 < iy1 {
        push(fx1, fy1, fx2, iy1);
    }
    if iy2 < fy2 {
        push(fx1, iy2, fx2, fy2);
    }
    if fx1 < ix1 {
        push(fx1, iy1, ix1, iy2);
    }
    if ix2 < fx2 {
        push(ix2, iy1, fx2, iy2);
    }
    (out, len)
}

fn subtract_into(
    from: Rectangle<i32, Logical>,
    cut: Rectangle<i32, Logical>,
    out: &mut Vec<Rectangle<i32, Logical>>,
) {
    let (rects, len) = subtract_inline(from, cut);
    out.extend_from_slice(&rects[..len]);
}

#[cfg(test)]
fn subtract(
    from: Rectangle<i32, Logical>,
    cut: Rectangle<i32, Logical>,
) -> Vec<Rectangle<i32, Logical>> {
    let (rects, len) = subtract_inline(from, cut);
    rects[..len].to_vec()
}

fn sync_committed_region(states: &SurfaceData) -> bool {
    let Some(data) = states.data_map.get::<SurfaceEffectData>() else {
        return false;
    };
    let next_raw = if states
        .cached_state
        .has::<BackgroundEffectSurfaceCachedState>()
    {
        let mut cached = states
            .cached_state
            .get::<BackgroundEffectSurfaceCachedState>();
        let current = cached.current();
        if current
            .blur_region
            .as_ref()
            .is_some_and(|region| region.rects.len() > MAX_REGION_OPERATIONS)
        {
            current.blur_region = None;
        }
        let raw_slice = current
            .blur_region
            .as_ref()
            .map(|region| region.rects.as_slice());
        let effect = data.0.lock().unwrap_or_else(|e| e.into_inner());
        if effect.raw_matches(raw_slice) {
            return false;
        }
        current
            .blur_region
            .as_ref()
            .map(|region| region.rects.clone())
    } else {
        let effect = data.0.lock().unwrap_or_else(|e| e.into_inner());
        if effect.raw_matches(None) {
            return false;
        }
        None
    };
    let rects = next_raw
        .as_deref()
        .map(|ops| Arc::new(resolve_region_rects(ops, MAX_REGION_WORK)));
    let mut effect = data.0.lock().unwrap_or_else(|e| e.into_inner());
    effect.set_committed_with_raw(next_raw, rects)
}

fn ensure_commit_hook_for<D, F>(surface: &WlSurface, on_changed: F)
where
    D: 'static,
    F: Fn(&mut D, &WlSurface) + Send + Sync + 'static,
{
    let register_hook = with_states(surface, |states| {
        let data = states
            .data_map
            .get_or_insert_threadsafe(SurfaceEffectData::default);
        let mut data = data.0.lock().unwrap_or_else(|e| e.into_inner());
        data.register_hook()
    });

    if register_hook {
        add_post_commit_hook::<D, _>(surface, move |state, _, surface| {
            let changed = with_states(surface, sync_committed_region);
            if changed {
                on_changed(state, surface);
            }
        });
    }
}

fn ensure_commit_hook(surface: &WlSurface) {
    ensure_commit_hook_for::<ViewportState, _>(surface, |state, surface| {
        state.mark_dirty_for_surface(surface);
    });
}

fn reject_oversized_pending_region(surface: &WlSurface, region: &RegionAttributes) -> bool {
    if region.rects.len() <= MAX_REGION_OPERATIONS {
        return false;
    }
    with_states(surface, |states| {
        states
            .cached_state
            .get::<BackgroundEffectSurfaceCachedState>()
            .pending()
            .blur_region = None;
    });
    true
}

impl ExtBackgroundEffectHandler for ViewportState {
    fn capabilities(&self) -> Capability {
        Capability::Blur
    }

    fn set_blur_region(&mut self, surface: WlSurface, region: RegionAttributes) {
        ensure_commit_hook(&surface);
        if reject_oversized_pending_region(&surface, &region) {
            tracing::debug!(
                "ext-background-effect-v1: ignored a region with more than {MAX_REGION_OPERATIONS} operations"
            );
        }
    }

    fn unset_blur_region(&mut self, surface: WlSurface) {
        ensure_commit_hook(&surface);
    }
}

impl ViewportState {
    /// Publish the protocol only after this GLES context can execute its blur.
    ///
    /// The shader is per EGL context, so it is compiled for whichever renderer
    /// is passed even when the global is already published: a second GPU, a
    /// context rebuilt after a reset, or a surfaceless renderer brought up
    /// later would otherwise have no `BlurProgram`, and every effect drawn
    /// through it would silently do nothing while `capture` still blitted.
    pub fn advertise_background_effects(
        &mut self,
        renderer: &mut GlesRenderer,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            renderer.capabilities().contains(&GlesCapability::Blit),
            "OpenGL ES 3 framebuffer blits are unavailable"
        );
        if renderer
            .egl_context()
            .user_data()
            .get::<BlurProgram>()
            .is_none()
        {
            let program = renderer
                .compile_custom_texture_shader(
                    BLUR_SHADER,
                    &[UniformName::new("texel_size", UniformType::_2f)],
                )
                .map_err(|e| anyhow::anyhow!("compiling the blur shader: {e}"))?;
            renderer
                .egl_context()
                .user_data()
                .insert_if_missing_threadsafe(|| BlurProgram(program));
        }
        if self.background_effect_state.is_some() {
            return Ok(());
        }
        self.background_effect_state =
            Some(BackgroundEffectState::new::<Self>(&self.display_handle));
        tracing::info!("ext-background-effect-v1: blur available through GLES");
        Ok(())
    }

    /// Publish the protocol for a renderer whose blur is built in.
    ///
    /// Vulkan has no capability to probe and no shader to compile: the blur is
    /// a pipeline in the renderer, so a `VulkanRenderer` that exists can run
    /// it. This is what lets the DRM backend advertise the global at all — the
    /// GLES path there had no way to prove it could blit, and the Vulkan frame
    /// could not capture its own framebuffer until it grew one.
    pub fn advertise_background_effects_vulkan(&mut self) {
        if self.background_effect_state.is_some() {
            return;
        }
        self.background_effect_state =
            Some(BackgroundEffectState::new::<Self>(&self.display_handle));
        tracing::info!("ext-background-effect-v1: blur available through Vulkan");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (width, height).into())
    }

    fn area(rects: &[Rectangle<i32, Logical>]) -> i32 {
        rects.iter().map(|rect| rect.size.w * rect.size.h).sum()
    }

    #[test]
    fn ordered_region_subtracts_and_readds() {
        let region = RegionAttributes {
            rects: vec![
                (RectangleKind::Add, rect(0, 0, 10, 10)),
                (RectangleKind::Subtract, rect(2, 2, 6, 6)),
                (RectangleKind::Add, rect(4, 4, 2, 2)),
            ],
        };
        let resolved = resolve_region(&region);

        assert_eq!(area(&resolved), 68);
        assert!(resolved.iter().any(|part| part.contains((4, 4))));
        assert!(!resolved.iter().any(|part| part.contains((3, 3))));
        for (at, left) in resolved.iter().enumerate() {
            for right in &resolved[at + 1..] {
                assert!(!left.overlaps(*right), "{left:?} overlaps {right:?}");
            }
        }
    }

    #[test]
    fn overlapping_adds_remain_one_region() {
        let region = RegionAttributes {
            rects: vec![
                (RectangleKind::Add, rect(0, 0, 10, 10)),
                (RectangleKind::Add, rect(5, 0, 10, 10)),
            ],
        };
        assert_eq!(area(&resolve_region(&region)), 150);
    }

    #[test]
    fn protocol_regions_stop_at_operation_and_fragment_limits() {
        let too_many_operations = RegionAttributes {
            rects: (0..=MAX_REGION_OPERATIONS)
                .map(|x| (RectangleKind::Add, rect(x as i32, 0, 1, 1)))
                .collect(),
        };
        assert!(resolve_region(&too_many_operations).is_empty());

        let mut fragmented = RegionAttributes {
            rects: vec![(RectangleKind::Add, rect(0, 0, 256, 256))],
        };
        for x in (1..128).step_by(2) {
            fragmented
                .rects
                .push((RectangleKind::Subtract, rect(x, 0, 1, 256)));
        }
        for y in (1..128).step_by(2) {
            fragmented
                .rects
                .push((RectangleKind::Subtract, rect(0, y, 256, 1)));
        }
        assert!(fragmented.rects.len() <= MAX_REGION_OPERATIONS);
        assert!(resolve_region(&fragmented).is_empty());
    }

    /// The fragment limit counts what a region ends with, not what it costs to
    /// get there. A staircase of overlapping adds grows a bounded number of
    /// pieces — this one ends with 765, inside `MAX_RESOLVED_RECTS` — but
    /// resolving it means subtracting the whole accumulated set once per add:
    /// ~99k subtractions, past the work budget. Without the budget a single
    /// valid commit could buy tens of millions of them on the main thread.
    #[test]
    fn region_work_is_bounded_separately_from_its_fragment_count() {
        let staircase = RegionAttributes {
            rects: (0..MAX_REGION_OPERATIONS)
                .map(|at| {
                    let at = at as i32;
                    (RectangleKind::Add, rect(at * 24, at * 24, 64, 64))
                })
                .collect(),
        };
        // Inside the operation and fragment limits: with an unbounded budget
        // it resolves to a staircase rather than being refused.
        let unbounded = resolve_region_within(&staircase, usize::MAX);
        assert!(!unbounded.is_empty());
        assert!(unbounded.len() <= MAX_RESOLVED_RECTS);

        // The shipped budget refuses it instead of doing the work.
        assert!(resolve_region(&staircase).is_empty());

        // And the budget itself is what refuses: the same two-add region
        // resolves under a realistic budget and not under a one-subtraction
        // one.
        let two_adds = RegionAttributes {
            rects: vec![
                (RectangleKind::Add, rect(0, 0, 10, 10)),
                (RectangleKind::Add, rect(5, 0, 10, 10)),
            ],
        };
        assert_eq!(
            area(&resolve_region_within(&two_adds, MAX_REGION_WORK)),
            150
        );
        assert!(resolve_region_within(&two_adds, 0).is_empty());
    }

    #[test]
    fn extreme_region_coordinates_do_not_overflow() {
        let pieces = subtract(rect(1, 1, i32::MAX, i32::MAX), rect(2, 2, 1, 1));
        assert!(!pieces.is_empty());
    }

    #[test]
    fn cropped_regions_follow_rescaled_elements() {
        let mapped = map_region(
            Rectangle::new((20, 10).into(), (40, 20).into()),
            Rectangle::new((10.0, 0.0).into(), (80.0, 40.0).into()),
            (40, 20).into(),
        )
        .unwrap();
        assert_eq!(mapped, Rectangle::new((5, 5).into(), (20, 10).into()));
    }

    #[test]
    fn a_subsurface_region_uses_its_own_rounded_geometry() {
        let geometry = Rectangle::new((201, 151).into(), (151, 121).into());
        let full = map_surface_region(rect(0, 0, 100, 80), (100, 80).into(), geometry).unwrap();
        let corner = map_surface_region(rect(0, 0, 20, 10), (100, 80).into(), geometry).unwrap();

        assert_eq!(full, geometry);
        assert_eq!(corner.loc, geometry.loc);
        assert_eq!(corner.size, (30, 15).into());
    }

    #[test]
    fn blur_geometry_keeps_kernel_source_outside_the_draw_mask() {
        let geometry = Rectangle::new((20, 30).into(), (100, 80).into());
        assert_eq!(
            expand_blur_geometry(geometry),
            Rectangle::new((4, 14).into(), (132, 112).into())
        );
    }

    #[test]
    fn layout_crop_keeps_blur_padding_but_clips_draw_regions() {
        let mut effect = BackgroundEffectRenderElement {
            id: Id::new(),
            commit: CommitCounter::default(),
            geometry: Rectangle::new((4, 14).into(), (132, 112).into()),
            alpha: 1.0,
            regions: vec![Rectangle::new((16, 16).into(), (100, 80).into())],
            history: RegionHistory::default(),
            surface_size: Size::from((0, 0)),
            surface_geometry: Rectangle::default(),
        };
        assert!(effect.clip_regions(Rectangle::new((20, 30).into(), (50, 80).into())));
        assert_eq!(
            effect.geometry,
            Rectangle::new((4, 14).into(), (132, 112).into())
        );
        assert_eq!(
            effect.regions,
            vec![Rectangle::new((16, 16).into(), (50, 80).into())]
        );

        assert!(!effect.clip_regions(Rectangle::new((200, 200).into(), (10, 10).into())));
    }

    #[test]
    fn blur_texture_dimensions_round_up_without_overflow() {
        assert_eq!(blur_texture_size(1, 1), Some(((1, 1).into(), 1)));
        assert_eq!(blur_texture_size(5, 9), Some(((2, 3).into(), 6)));
        assert!(blur_texture_size(0, 10).is_none());
        assert!(blur_texture_size(i32::MAX, i32::MAX).is_none());
    }

    #[test]
    fn frame_budget_bounds_effect_count_and_total_texture_storage() {
        let mut count = BackgroundEffectBudget::default();
        for _ in 0..MAX_BACKGROUND_EFFECTS_PER_FRAME {
            assert!(count.take((1, 1).into()));
        }
        assert!(!count.take((1, 1).into()));

        let mut pixels = BackgroundEffectBudget::default();
        for _ in 0..4 {
            assert!(pixels.take((4096, 4096).into()));
        }
        assert!(!pixels.take((1, 1).into()));

        let mut rejected = BackgroundEffectBudget::default();
        assert!(!rejected.take((i32::MAX, i32::MAX).into()));
        assert!(rejected.take((1, 1).into()));
    }

    /// A region change with nothing to name the old regions repaints the
    /// removed pixels anyway: the whole geometry is damaged, so the strip a
    /// subtraction took away is repainted from the backdrop. This is the
    /// fallback `damage_since` answers with when the commit asked about is
    /// not in the region history — see
    /// `damage_names_the_regions_of_every_commit_since_the_last_draw` for the
    /// case where it is.
    #[test]
    fn a_region_change_repaints_removed_pixels() {
        let old_commit = CommitCounter::default();
        let mut commit = old_commit;
        commit.increment();
        let effect = BackgroundEffectRenderElement {
            id: Id::new(),
            commit,
            geometry: Rectangle::new((20, 30).into(), (100, 80).into()),
            alpha: 1.0,
            regions: vec![Rectangle::new((0, 0).into(), (10, 10).into())],
            history: RegionHistory::default(),
            surface_size: Size::from((0, 0)),
            surface_geometry: Rectangle::default(),
        };

        let damage: Vec<_> = effect
            .damage_since(Scale::from(1.0), Some(old_commit))
            .into_iter()
            .collect();
        assert_eq!(damage, vec![Rectangle::from_size((100, 80).into())]);
    }

    /// With the old regions in hand, damage is what the effect drew at and
    /// since the caller's commit — which names the pixels a change *removed*,
    /// known only from the older entries — and never the blur padding, which
    /// is source-only and painted by nothing.
    #[test]
    fn damage_names_the_regions_of_every_commit_since_the_last_draw() {
        let old_commit = CommitCounter::default();
        let mut commit = old_commit;
        commit.increment();
        // One surface of 100x80 landing at (20, 30), so its geometry is the
        // requested box padded by 16: ((4, 14), (132, 112)). It drew its
        // whole self at `old_commit` and only its top-left corner since.
        let history = Arc::new(vec![
            (old_commit, Some(Arc::new(vec![rect(0, 0, 100, 80)]))),
            (commit, Some(Arc::new(vec![rect(0, 0, 10, 10)]))),
        ]);
        let effect = BackgroundEffectRenderElement {
            id: Id::new(),
            commit,
            geometry: Rectangle::new((4, 14).into(), (132, 112).into()),
            alpha: 1.0,
            regions: vec![Rectangle::new((16, 16).into(), (10, 10).into())],
            history,
            surface_size: Size::from((100, 80)),
            surface_geometry: Rectangle::new((20, 30).into(), (100, 80).into()),
        };

        let damage: Vec<_> = effect
            .damage_since(Scale::from(1.0), Some(old_commit))
            .into_iter()
            .collect();
        assert_eq!(
            damage,
            vec![
                Rectangle::new((16, 16).into(), (100, 80).into()),
                Rectangle::new((16, 16).into(), (10, 10).into()),
            ],
            "the removed pixels are named by the older commit; the padding is not damage"
        );
        // Drawn again unchanged, nothing at all is damaged.
        assert!(effect
            .damage_since(Scale::from(1.0), Some(commit))
            .is_empty());
    }

    /// A surface that shrank since the commit being asked about still names
    /// only pixels the element covers now. The history rect is in the logical
    /// pixels of the commit that recorded it, but the mapping's scale comes
    /// from `surface_geometry.size / surface_size` — the output scale, not the
    /// surface's size — and both the clamp to the current surface size and the
    /// final intersection with the current geometry cut it to the same box. So
    /// the smaller surface is damaged whole, and nothing outside it is named.
    #[test]
    fn damage_from_a_larger_historical_region_stays_inside_the_current_geometry() {
        let old_commit = CommitCounter::default();
        let mut commit = old_commit;
        commit.increment();
        // The surface was 100x80 at the older commit and is 50x40 now; its
        // geometry is the current size padded by 16 at (4, 14).
        let history = Arc::new(vec![
            (old_commit, Some(Arc::new(vec![rect(0, 0, 100, 80)]))),
            (commit, Some(Arc::new(vec![rect(0, 0, 10, 10)]))),
        ]);
        let effect = BackgroundEffectRenderElement {
            id: Id::new(),
            commit,
            geometry: Rectangle::new((4, 14).into(), (82, 72).into()),
            alpha: 1.0,
            regions: vec![Rectangle::new((16, 16).into(), (10, 10).into())],
            history,
            surface_size: Size::from((50, 40)),
            surface_geometry: Rectangle::new((20, 30).into(), (50, 40).into()),
        };

        let damage: Vec<_> = effect
            .damage_since(Scale::from(1.0), Some(old_commit))
            .into_iter()
            .collect();
        assert_eq!(
            damage,
            vec![
                Rectangle::new((16, 16).into(), (50, 40).into()),
                Rectangle::new((16, 16).into(), (10, 10).into()),
            ],
            "the old, larger region is clipped to what the surface covers now"
        );
    }

    /// When the commit asked about is not in the history — too many changes
    /// since, or an effect that never kept one — the whole geometry is
    /// damaged, because it is the only superset of the removed pixels left.
    #[test]
    fn damage_falls_back_to_the_geometry_when_the_drawn_commit_is_gone() {
        let old_commit = CommitCounter::default();
        let mut commit = old_commit;
        commit.increment();
        let effect = BackgroundEffectRenderElement {
            id: Id::new(),
            commit,
            geometry: Rectangle::new((4, 14).into(), (132, 112).into()),
            alpha: 1.0,
            regions: vec![Rectangle::new((16, 16).into(), (10, 10).into())],
            history: Arc::new(vec![(commit, Some(Arc::new(vec![rect(0, 0, 10, 10)])))]),
            surface_size: Size::from((100, 80)),
            surface_geometry: Rectangle::new((20, 30).into(), (100, 80).into()),
        };

        let damage: Vec<_> = effect
            .damage_since(Scale::from(1.0), Some(old_commit))
            .into_iter()
            .collect();
        assert_eq!(damage, vec![Rectangle::from_size((132, 112).into())]);
    }

    #[test]
    fn committed_region_changes_advance_damage_once() {
        let state = SurfaceEffectData::default();
        let mut state = state.0.lock().unwrap();
        let before = state.commit;

        assert!(state.register_hook(), "first request installs the hook");
        assert!(!state.register_hook(), "the existing hook is reused");

        let first = Some(Arc::new(vec![rect(0, 0, 20, 10)]));
        assert!(state.set_committed(first.clone()));
        assert_ne!(state.commit, before);
        let first_commit = state.commit;
        assert!(
            !state.set_committed(first),
            "re-reading one commit does not create new damage"
        );
        assert_eq!(state.commit, first_commit);

        assert!(state.set_committed(Some(Arc::new(vec![rect(10, 0, 20, 10)]))));
        assert_ne!(state.commit, first_commit);
        assert!(state.set_committed(None));
        assert!(state.rects.is_none());
    }

    #[test]
    fn rounded_pieces_select_their_transformed_capture_pixels() {
        let captured = CapturedFramebuffer {
            dst: Rectangle::new((10, 20).into(), (100, 80).into()),
            transform: smithay::utils::Transform::Flipped180,
        };
        let source = captured_source(
            captured,
            Rectangle::new((30, 30).into(), (20, 10).into()),
            (25, 20).into(),
        );

        assert_eq!(
            source,
            Rectangle::new((5.0, 15.0).into(), (5.0, 2.5).into())
        );
    }
    /// The shell is a client of the frame budget too. A `shell.overlay` may
    /// carry `MAX_SHELL_OVERLAYS` full-screen rectangles, each with
    /// `blur: true`; without consulting the budget each one kept an offscreen
    /// capture of its own.
    #[test]
    fn shell_blurs_are_held_to_the_frame_budget() {
        let small = Rectangle::<i32, Physical>::from_size((1, 1).into());
        let full = Rectangle::<i32, Physical>::from_size((4064, 4064).into());

        // The count: the sixty-fourth is admitted, the sixty-fifth is not.
        let mut count = BackgroundEffectBudget::default();
        for _ in 0..MAX_BACKGROUND_EFFECTS_PER_FRAME {
            assert!(BackgroundEffectRenderElement::for_shell(
                Id::new(),
                small,
                CommitCounter::default(),
                &mut count,
            )
            .is_some());
        }
        assert!(
            BackgroundEffectRenderElement::for_shell(
                Id::new(),
                small,
                CommitCounter::default(),
                &mut count,
            )
            .is_none(),
            "the sixty-fifth effect is refused"
        );

        // The storage: 4064 plus the blur padding expands to 4096, which
        // downsamples to 1024x1024, so four of them are the whole 4M budget.
        let mut pixels = BackgroundEffectBudget::default();
        for _ in 0..4 {
            assert!(BackgroundEffectRenderElement::for_shell(
                Id::new(),
                full,
                CommitCounter::default(),
                &mut pixels,
            )
            .is_some());
        }
        assert!(
            BackgroundEffectRenderElement::for_shell(
                Id::new(),
                full,
                CommitCounter::default(),
                &mut pixels,
            )
            .is_none(),
            "the fifth full-size effect is refused"
        );
    }

    #[test]
    fn empty_shell_rectangles_are_refused_without_spending_budget() {
        let mut budget = BackgroundEffectBudget::default();
        for (w, h) in [(0, 0), (0, 10), (10, 0)] {
            let requested = Rectangle::<i32, Physical>::new((20, 30).into(), (w, h).into());
            assert!(
                BackgroundEffectRenderElement::for_shell(
                    Id::new(),
                    requested,
                    CommitCounter::default(),
                    &mut budget,
                )
                .is_none(),
                "a {w}x{h} request draws nothing and must be refused"
            );
        }
        assert_eq!(
            budget.remaining_effects, MAX_BACKGROUND_EFFECTS_PER_FRAME,
            "a refused empty rectangle spends no effect"
        );
        assert_eq!(
            budget.remaining_texture_pixels, MAX_BLUR_TEXTURE_PIXELS,
            "a refused empty rectangle spends no texture storage"
        );

        let admitted = Rectangle::<i32, Physical>::new((20, 30).into(), (10, 10).into());
        assert!(BackgroundEffectRenderElement::for_shell(
            Id::new(),
            admitted,
            CommitCounter::default(),
            &mut budget,
        )
        .is_some());
        assert_eq!(
            budget.remaining_effects,
            MAX_BACKGROUND_EFFECTS_PER_FRAME - 1
        );
    }

    #[test]
    fn forcing_blur_and_letting_go_advances_the_commit_and_forgets_the_history() {
        let data = SurfaceEffectData::default();
        let mut effect = data.0.lock().unwrap();
        let region = Some(Arc::new(vec![rect(0, 0, 20, 10)]));
        assert!(effect.set_committed(region.clone()));
        let committed = effect.commit;
        assert_eq!(effect.history.len(), 1);

        let (_, forced_commit, forced_rects, forced_history) = effect.frame_state(true);
        assert_ne!(forced_commit, committed, "forcing changes what is drawn");
        assert_eq!(forced_rects, region);
        assert!(effect.forced);
        assert!(
            forced_history.is_empty(),
            "a forced draw cannot be named by the region history"
        );

        let (_, same_commit, _, same_history) = effect.frame_state(true);
        assert_eq!(
            same_commit, forced_commit,
            "repeating the same force is not new damage"
        );
        assert!(same_history.is_empty());

        let (_, released_commit, released_rects, released_history) = effect.frame_state(false);
        assert_ne!(
            released_commit, forced_commit,
            "letting go changes what is drawn again"
        );
        assert_eq!(released_rects, region);
        assert!(!effect.forced);
        assert!(
            released_history.is_empty(),
            "the force cleared the history, so damage falls back to the geometry"
        );
        assert!(effect.set_committed(Some(Arc::new(vec![rect(0, 0, 5, 5)]))));
        assert_eq!(
            effect.history.len(),
            1,
            "new commits fill the history again"
        );
    }

    #[test]
    fn gathered_damage_is_clipped_to_the_draw_damage_and_keeps_its_buffer() {
        let regions = [Rectangle::<i32, Buffer>::new(
            (20, 20).into(),
            (40, 40).into(),
        )];
        let src = Rectangle::<f64, Buffer>::new((0.0, 0.0).into(), (100.0, 100.0).into());
        let clamp = Rectangle::<i32, Physical>::new((10, 10).into(), (50, 50).into());
        let damage = [
            Rectangle::<i32, Physical>::new((0, 0).into(), (30, 30).into()),
            Rectangle::<i32, Physical>::new((60, 60).into(), (10, 10).into()),
        ];
        let mut scratch = Vec::new();
        gather_damage(
            &regions,
            src,
            (100, 100).into(),
            &damage,
            clamp,
            &mut scratch,
        );
        assert_eq!(
            scratch,
            vec![Rectangle::new((10, 10).into(), (10, 10).into())]
        );
        let capacity = scratch.capacity();
        gather_damage(&[], src, (100, 100).into(), &damage, clamp, &mut scratch);
        assert!(scratch.is_empty());
        assert_eq!(scratch.capacity(), capacity);
    }

    #[test]
    fn damage_scratch_is_returned_to_the_cache_whether_the_draw_succeeds_or_fails() {
        let sample = Rectangle::<i32, Physical>::new((1, 2).into(), (3, 4).into());
        let gles = RefCell::new(GlesEffectCache::default());
        gles.borrow_mut().damage.push(sample);
        let original = gles.borrow().damage.as_ptr();
        let drawn = with_damage_scratch(
            &gles,
            |cache| &mut cache.damage,
            |damage| {
                assert_eq!(damage.len(), 1);
                assert_eq!(damage[0], sample);
                assert!(
                    gles.try_borrow_mut().is_ok(),
                    "the cache is not borrowed while the frame draws"
                );
                Ok::<_, &'static str>(7)
            },
        );
        assert_eq!(drawn, Ok(7));
        let cache = gles.borrow();
        assert_eq!(cache.damage, vec![sample]);
        assert_eq!(cache.damage.as_ptr(), original, "the allocation is reused");
        drop(cache);

        let vulkan = RefCell::new(VulkanEffectCache::default());
        vulkan.borrow_mut().damage.push(sample);
        let original = vulkan.borrow().damage.as_ptr();
        let failed = with_damage_scratch(
            &vulkan,
            |cache| &mut cache.damage,
            |damage| {
                assert_eq!(damage.len(), 1);
                assert_eq!(damage[0], sample);
                assert!(
                    vulkan.try_borrow_mut().is_ok(),
                    "the cache is not borrowed while the frame draws"
                );
                Err::<(), &'static str>("draw failed")
            },
        );
        assert_eq!(failed, Err("draw failed"));
        let cache = vulkan.borrow();
        assert_eq!(cache.damage, vec![sample]);
        assert_eq!(
            cache.damage.as_ptr(),
            original,
            "the buffer survives a failed draw, and the next draw reuses it"
        );
    }

    #[test]
    fn gles_capture_failure_drops_the_stale_picture_and_recovers() {
        let mut cache = GlesEffectCache::default();
        let dst = Rectangle::<i32, Physical>::new((0, 0).into(), (32, 32).into());
        let picture = CapturedFramebuffer {
            dst,
            transform: smithay::utils::Transform::Normal,
        };
        cache.captured = Some(picture);
        cache.damage.reserve(8);
        let capacity = cache.damage.capacity();

        assert_eq!(
            cache.prepare_capture(Size::from((i32::MAX, i32::MAX))),
            None
        );
        assert!(
            cache.captured.is_none(),
            "an uncapturable source leaves nothing to draw"
        );
        assert_eq!(cache.damage.capacity(), capacity);

        assert_eq!(
            cache.prepare_capture(Size::from((1, 1))),
            Some(Size::from((1, 1)))
        );
        assert!(
            cache.captured.is_none(),
            "a new capture invalidates the previous picture before it starts"
        );

        cache.captured = Some(picture);
        assert_eq!(
            cache.prepare_capture(Size::from((1, 1))),
            Some(Size::from((1, 1)))
        );
        assert!(
            cache.captured.is_none(),
            "even a same-size recapture drops the old picture until the new one completes"
        );
    }

    #[test]
    fn vulkan_capture_failure_drops_the_stale_picture_but_reuses_the_target() {
        let mut cache = VulkanEffectCache::default();
        let dst = Rectangle::<i32, Physical>::new((0, 0).into(), (32, 32).into());
        let picture = CapturedFramebuffer {
            dst,
            transform: smithay::utils::Transform::Normal,
        };
        cache.size = Some((16, 16).into());
        cache.captured = Some(picture);
        cache.damage.reserve(8);
        let capacity = cache.damage.capacity();

        assert_eq!(
            cache.prepare_capture(Size::from((64, 64))),
            Some((16, 16).into())
        );
        assert!(cache.captured.is_none());
        assert_eq!(cache.size, Some((16, 16).into()), "same-size target stays");
        assert_eq!(cache.damage.capacity(), capacity);

        assert_eq!(
            cache.prepare_capture(Size::from((128, 128))),
            Some((32, 32).into())
        );
        assert!(cache.captured.is_none());
        assert!(cache.size.is_none(), "a new size drops the old target");
        assert!(cache.target.is_none());
        assert!(cache.image.is_none());
        assert_eq!(cache.damage.capacity(), capacity);

        cache.size = Some((32, 32).into());
        cache.captured = Some(picture);
        assert_eq!(
            cache.prepare_capture(Size::from((128, 128))),
            Some((32, 32).into())
        );
        assert!(
            cache.captured.is_none(),
            "a same-size recapture still drops the stale picture"
        );
        assert_eq!(cache.size, Some((32, 32).into()));

        cache.size = Some((16, 16).into());
        assert_eq!(
            cache.prepare_capture(Size::from((i32::MAX, i32::MAX))),
            None
        );
        assert!(cache.size.is_none());
        assert!(cache.captured.is_none());
        assert_eq!(cache.damage.capacity(), capacity);
    }

    #[test]
    fn unchanged_raw_blur_region_skips_resolution() {
        let data = SurfaceEffectData::default();
        let mut effect = data.0.lock().unwrap();
        let before = effect.commit;
        let resolve_calls = std::cell::Cell::new(0usize);

        let apply = |effect: &mut SurfaceEffect,
                     raw: Option<&[(RectangleKind, Rectangle<i32, Logical>)]>|
         -> bool {
            if effect.raw_matches(raw) {
                return false;
            }
            let next_raw = raw.map(|ops| ops.to_vec());
            let rects = next_raw.as_deref().map(|ops| {
                resolve_calls.set(resolve_calls.get() + 1);
                Arc::new(resolve_region_rects(ops, MAX_REGION_WORK))
            });
            effect.set_committed_with_raw(next_raw, rects)
        };

        // Initially None -> committing None does not resolve or bump commit.
        assert!(!apply(&mut effect, None));
        assert_eq!(resolve_calls.get(), 0);
        assert_eq!(effect.commit, before);

        // First non-empty region resolves once and advances commit.
        let first = [(RectangleKind::Add, rect(0, 0, 20, 10))];
        assert!(apply(&mut effect, Some(&first)));
        assert_eq!(resolve_calls.get(), 1);
        let first_commit = effect.commit;
        assert_ne!(first_commit, before);

        // Identical raw region on subsequent commit skips resolution entirely.
        assert!(!apply(&mut effect, Some(&first)));
        assert_eq!(resolve_calls.get(), 1);
        assert_eq!(effect.commit, first_commit);

        // Different raw ops with the same resolved result resolve once,
        // update the cached raw ops, and do not advance commit/damage.
        let with_empty = [
            (RectangleKind::Add, rect(0, 0, 20, 10)),
            (RectangleKind::Add, rect(0, 0, 0, 0)),
        ];
        assert!(!apply(&mut effect, Some(&with_empty)));
        assert_eq!(resolve_calls.get(), 2);
        assert_eq!(effect.commit, first_commit);

        // Repeating that raw list skips resolution again.
        assert!(!apply(&mut effect, Some(&with_empty)));
        assert_eq!(resolve_calls.get(), 2);

        // Clearing back to None does not invoke resolve and advances commit.
        assert!(apply(&mut effect, None));
        assert_eq!(resolve_calls.get(), 2);
        assert_ne!(effect.commit, first_commit);
        assert!(!apply(&mut effect, None));
        assert_eq!(resolve_calls.get(), 2);
    }

    #[test]
    fn inline_subtract_produces_disjoint_difference_without_overflow() {
        // Hole in the middle -> 4 disjoint strips summing to 100 - 16 = 84.
        let (rects, len) = subtract_inline(rect(0, 0, 10, 10), rect(3, 3, 4, 4));
        assert_eq!(len, 4);
        assert_eq!(area(&rects[..len]), 84);
        for (i, left) in rects[..len].iter().enumerate() {
            for right in &rects[i + 1..len] {
                assert!(!left.overlaps(*right), "{left:?} overlaps {right:?}");
            }
        }

        // Disjoint cut returns the original rectangle unchanged.
        let (rects, len) = subtract_inline(rect(0, 0, 10, 10), rect(20, 20, 5, 5));
        assert_eq!(len, 1);
        assert_eq!(rects[0], rect(0, 0, 10, 10));

        // Complete cover returns 0 rectangles.
        let (_, len) = subtract_inline(rect(2, 2, 4, 4), rect(0, 0, 10, 10));
        assert_eq!(len, 0);

        // Empty damage returns immediately and keeps scratch capacity.
        let regions = [Rectangle::<i32, Buffer>::new(
            (0, 0).into(),
            (10, 10).into(),
        )];
        let src = Rectangle::<f64, Buffer>::new((0.0, 0.0).into(), (10.0, 10.0).into());
        let clamp = Rectangle::<i32, Physical>::new((0, 0).into(), (10, 10).into());
        let mut scratch = Vec::with_capacity(4);
        let cap = scratch.capacity();
        gather_damage(&regions, src, (10, 10).into(), &[], clamp, &mut scratch);
        assert!(scratch.is_empty());
        assert_eq!(scratch.capacity(), cap);
    }
}

#[cfg(test)]
#[path = "background_effect_transaction_tests.rs"]
mod transaction_tests;
