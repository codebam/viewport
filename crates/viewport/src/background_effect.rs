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

impl SurfaceEffect {
    fn register_hook(&mut self) -> bool {
        if self.hook_registered {
            false
        } else {
            self.hook_registered = true;
            true
        }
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
            let Some((size, _)) = blur_texture_size(source_size.w, source_size.h) else {
                cache.texture = None;
                cache.captured = None;
                return Ok(());
            };
            if cache
                .texture
                .as_ref()
                .is_some_and(|texture| texture.size() != size)
            {
                cache.texture = None;
            }
            // This capture replaces the picture the last draw sampled. Keeping
            // it when the blit below fails would draw a backdrop the
            // framebuffer no longer holds — stale pixels, and worse than the
            // flat surface the failed capture is entitled to leave behind.
            cache.captured = None;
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
        cache.damage.clear();
        for region in &self.regions {
            let Some(mapped) = map_region(*region, src, dst.size) else {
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
                cache.damage.push(draw);
            }
        }
        if cache.damage.is_empty() {
            return Ok(());
        }
        // Taken rather than borrowed, as the Vulkan twin does: the frame
        // draws through itself here, and a re-entrant draw or capture of this
        // element would borrow the cache again while this one is alive — a
        // `BorrowMutError` panic on the render thread. The buffer goes back
        // to the cache afterwards so the next draw reuses its allocation.
        let damage = std::mem::take(&mut cache.damage);
        drop(cache);

        let size = texture.size();
        let uniforms = [Uniform::new(
            "texel_size",
            [1.0 / size.w.max(1) as f32, 1.0 / size.h.max(1) as f32],
        )];
        let texture_src = captured_source(captured, clamped, texture.size());
        let drawn = frame.render_texture_from_to(
            &texture,
            texture_src,
            clamped,
            &damage,
            &[],
            captured.transform.invert(),
            self.alpha,
            Some(&program.0),
            &uniforms,
        );
        cell.borrow_mut().damage = damage;
        drawn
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
            let Some((size, _)) = blur_texture_size(source_size.w, source_size.h) else {
                cache.reset();
                return Ok(());
            };
            if cache.size != Some(size) {
                cache.reset();
            }
            // The capture below is about to replace the picture the last draw
            // sampled. Leaving it in place when the capture fails would draw
            // a backdrop this frame no longer holds.
            cache.captured = None;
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
        let Some(cache) = cache.and_then(|cache| cache.get::<RefCell<VulkanEffectCache>>()) else {
            return Ok(());
        };
        let output = Rectangle::from_size(frame.output_size());

        let mut cache = cache.borrow_mut();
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
        cache.damage.clear();
        for region in &self.regions {
            let Some(mapped) = map_region(*region, src, dst.size) else {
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
                cache.damage.push(draw);
            }
        }
        if cache.damage.is_empty() {
            return Ok(());
        }

        let texture_src = captured_source(
            captured,
            clamped,
            (image.width() as i32, image.height() as i32).into(),
        );
        // Taken rather than borrowed: the frame needs the renderer mutably and
        // the cache is still borrowed.
        let damage = std::mem::take(&mut cache.damage);
        drop(cache);
        frame.draw_background_blur(&image, texture_src, clamped, &damage, self.alpha)
    }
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
        data.set_forced(force_blur);
        // A forced effect draws the whole surface, which its region history
        // cannot name — carry no history and let the damage fall back.
        let history = if force_blur {
            RegionHistory::default()
        } else {
            data.history.clone()
        };
        (data.id.clone(), data.commit, data.rects.clone(), history)
    };

    let view = surface.view();
    let surface_geometry = surface.geometry(scale);
    let forced;
    let rects = if force_blur {
        forced = vec![Rectangle::from_size(view.dst)];
        &forced
    } else {
        rects.as_deref()?
    };
    let physical: Vec<_> = rects
        .iter()
        .filter_map(|rect| map_surface_region(*rect, view.dst, surface_geometry))
        .filter(|rect| !rect.is_empty())
        .collect();
    let requested_geometry = physical
        .iter()
        .copied()
        .reduce(|left, right| left.merge(right))?;
    let geometry = expand_blur_geometry(requested_geometry);
    if !budget.take(geometry.size) {
        return None;
    }
    let regions: Vec<Rectangle<i32, Buffer>> = physical
        .into_iter()
        .map(|rect| {
            Rectangle::<i32, Buffer>::new(
                (rect.loc.x - geometry.loc.x, rect.loc.y - geometry.loc.y).into(),
                (rect.size.w, rect.size.h).into(),
            )
        })
        .collect();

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
fn resolve_region(region: &RegionAttributes) -> Vec<Rectangle<i32, Logical>> {
    resolve_region_within(region, MAX_REGION_WORK)
}

/// [`resolve_region`] with an explicit work budget, so a test can prove the
/// budget — and not some other limit — is what refuses an expensive commit.
fn resolve_region_within(
    region: &RegionAttributes,
    work_budget: usize,
) -> Vec<Rectangle<i32, Logical>> {
    if region.rects.len() > MAX_REGION_OPERATIONS {
        return Vec::new();
    }
    let mut resolved = Vec::new();
    let mut work = 0usize;
    for (kind, rect) in &region.rects {
        if rect.is_empty() {
            continue;
        }
        match kind {
            RectangleKind::Add => {
                let mut added = vec![*rect];
                for existing in &resolved {
                    // Charged per fragment the add still holds: that is the
                    // multiplication the old code did implicitly, one whole
                    // `Vec` per existing rectangle.
                    work = work.saturating_add(added.len());
                    if work > work_budget {
                        return Vec::new();
                    }
                    let mut next = Vec::with_capacity(added.len());
                    for part in added.drain(..) {
                        next.extend(subtract(part, *existing));
                    }
                    added = next;
                    if added.len() > MAX_RESOLVED_RECTS {
                        return Vec::new();
                    }
                    if added.is_empty() {
                        break;
                    }
                }
                resolved.extend(added);
            }
            RectangleKind::Subtract => {
                work = work.saturating_add(resolved.len());
                if work > work_budget {
                    return Vec::new();
                }
                let mut next = Vec::with_capacity(resolved.len());
                for part in resolved.drain(..) {
                    next.extend(subtract(part, *rect));
                }
                resolved = next;
            }
        }
        if resolved.len() > MAX_RESOLVED_RECTS {
            return Vec::new();
        }
    }
    resolved
}

fn subtract(
    from: Rectangle<i32, Logical>,
    cut: Rectangle<i32, Logical>,
) -> Vec<Rectangle<i32, Logical>> {
    from.subtract_rect(cut)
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
            let changed = with_states(surface, |states| {
                let rects =
                    committed_region(states).map(|region| Arc::new(resolve_region(&region)));
                let Some(data) = states.data_map.get::<SurfaceEffectData>() else {
                    return false;
                };
                let mut data = data.0.lock().unwrap_or_else(|e| e.into_inner());
                data.set_committed(rects)
            });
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
}

#[cfg(test)]
#[path = "background_effect_transaction_tests.rs"]
mod transaction_tests;
