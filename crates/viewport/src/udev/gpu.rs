// SPDX-License-Identifier: GPL-3.0-or-later
//
// GPU selection, renderer construction (Vulkan / GLES), and per-device /
// per-output linux-dmabuf feedback helpers for the DRM/udev backend.

use anyhow::{anyhow, Context as _, Result};
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::allocator::Fourcc;
use smithay::backend::drm::{DrmDeviceFd, DrmNode, NodeType};
use viewport_vulkan::{Device as VulkanDevice, VulkanRenderer};

/// What `VIEWPORT_GPU` asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Nothing was asked for; rank the candidates as usual.
    Ranked,
    /// This one, by index into the candidates.
    Named(usize),
    /// Something was asked for and no GPU matches it.
    NotFound,
}

/// The node clients should allocate on for this card.
///
/// A card usually has a render node beside its primary one — `card1` and
/// `renderD128` — and that is the node the renderer draws with and the one
/// advertised over `linux-dmabuf` as the device to allocate on.
///
/// Some have none. A virtual DRM device has none, and neither does a
/// display controller on a machine where scanout and rendering are separate
/// chips. The primary node is not a substitute: the compositor can use it
/// because it holds DRM master, and a client cannot open it at all. Handing
/// its `dev_id` to `DmabufFeedbackBuilder` therefore tells every client to
/// allocate on a device it is not allowed to touch, and what comes back is
///
///     MESA-EGL: warning: failed to get driver name for fd -1
///
/// from the client, naming nothing about this compositor. Falling back
/// silently is what made that the visible symptom, so it is said out loud —
/// the fallback is kept, because the compositor's own use of the node does
/// work and refusing to start would be worse.
pub fn client_render_node(card: &DrmNode) -> DrmNode {
    match card
        .node_with_type(NodeType::Render)
        .and_then(|node| node.ok())
    {
        Some(render) => render,
        None => {
            tracing::warn!(
                "{card:?} has no render node, so clients are being told to \
                 allocate on its primary node — which they cannot open. \
                 Expect every GL and Vulkan client to fail at startup with a \
                 driver error of its own. A card that only scans out needs the \
                 rendering GPU's render node advertised instead, which this \
                 does not yet do."
            );
            *card
        }
    }
}

/// The items, in the order they first appear, with later repeats dropped.
///
/// Order is the point: the seat's primary is put in front of the full GPU list
/// so the ranking sees it first, and sorting or hashing to deduplicate would
/// throw that away. The lists here are two or three long, so the quadratic
/// comparison is cheaper than the set that would avoid it.
pub(super) fn first_occurrences<T: PartialEq>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut kept: Vec<T> = Vec::new();
    for item in items {
        if !kept.contains(&item) {
            kept.push(item);
        }
    }
    kept
}

/// Which candidate a `VIEWPORT_GPU` value names.
///
/// Matched as a substring of the device path, so `card1`, `renderD129` and a
/// whole `/dev/dri/by-path/...` all work — nobody remembers which form a
/// particular machine calls its GPUs, and the useful ones are not
/// interchangeable between reboots.
///
/// `NotFound` rather than silently ranking, because a value that matches
/// nothing is a mistake worth reporting: the alternative is a hybrid laptop
/// running on the wrong GPU while the variable that was supposed to fix it
/// sits in the environment doing nothing.
pub fn gpu_named(paths: &[Option<String>], wanted: Option<&str>) -> Choice {
    let Some(wanted) = wanted.map(str::trim).filter(|w| !w.is_empty()) else {
        return Choice::Ranked;
    };
    match paths
        .iter()
        .position(|path| path.as_deref().is_some_and(|p| p.contains(wanted)))
    {
        Some(at) => Choice::Named(at),
        None => Choice::NotFound,
    }
}

/// The formats a scanout buffer may use, in preference order.
///
/// Ten-bit first because it is strictly better where the display takes it, and
/// because HDR needs more than eight bits per channel. Eight-bit is the
/// fallback every display supports.
const SCANOUT_FORMATS: &[Fourcc] = &[
    Fourcc::Abgr2101010,
    Fourcc::Argb2101010,
    Fourcc::Argb8888,
    Fourcc::Xrgb8888,
];

/// The same list with the ten-bit half removed.
const SCANOUT_FORMATS_8: &[Fourcc] = &[Fourcc::Argb8888, Fourcc::Xrgb8888];

/// And with the eight-bit fallback removed, so a display that cannot do ten
/// bits fails to come up rather than quietly giving eight.
const SCANOUT_FORMATS_10: &[Fourcc] = &[Fourcc::Abgr2101010, Fourcc::Argb2101010];

/// Which of those lists this session asked for.
///
/// `$VIEWPORT_PIXEL_FORMAT`, which `--pixel-format` and the config file's
/// `pixel_format` both write before a device is opened — the list is needed
/// while the DRM device is being built, before there is any state to read a
/// setting out of, and one variable is what `--renderer` already does.
///
/// An unparseable value is a warning and the default rather than a failure to
/// start: a compositor that refuses to bring the screens up over a typo in an
/// environment variable leaves a TTY as the only way to fix it.
pub(super) fn scanout_formats() -> &'static [Fourcc] {
    let asked = std::env::var("VIEWPORT_PIXEL_FORMAT").unwrap_or_default();
    match crate::config::parse_pixel_format(&asked) {
        Ok(crate::config::PixelFormat::Auto) => SCANOUT_FORMATS,
        Ok(crate::config::PixelFormat::Eight) => {
            tracing::info!("VIEWPORT_PIXEL_FORMAT={asked}: eight bits per channel");
            SCANOUT_FORMATS_8
        }
        Ok(crate::config::PixelFormat::Ten) => {
            tracing::info!(
                "VIEWPORT_PIXEL_FORMAT={asked}: ten bits per channel, with no \
                 eight-bit fallback — an output whose plane will not take it \
                 stays dark"
            );
            SCANOUT_FORMATS_10
        }
        Err(e) => {
            tracing::warn!("{e}; using the default order");
            SCANOUT_FORMATS
        }
    }
}

/// What clients are told to allocate against when there is more than one card.
///
/// `$VIEWPORT_CROSS_GPU`, which `--cross-gpu` and the config file's `cross_gpu`
/// both write before a device is opened — the same route `pixel_format` and
/// `--renderer` take, and for the same reason: the answer is needed while the
/// devices are being brought up, before there is any state to read a setting
/// out of.
///
/// An unparseable value is a warning and the default rather than a failure to
/// start. See `scanout_formats` for why: a compositor that refuses to bring the
/// screens up over a typo leaves a TTY as the only way to fix it.
pub(super) fn cross_gpu_policy() -> crate::multigpu::CrossGpu {
    let asked = std::env::var("VIEWPORT_CROSS_GPU").unwrap_or_default();
    match crate::multigpu::parse_cross_gpu(&asked) {
        Ok(policy) => policy,
        Err(e) => {
            tracing::warn!("{e}; advertising each card's own formats");
            crate::multigpu::CrossGpu::Native
        }
    }
}

/// The renderer the DRM path draws with.
///
/// Vulkan wherever it can: it is the one with colour management and explicit
/// sync. GLES exists for the machines Vulkan cannot serve — a virtual machine,
/// where software Vulkan lacks `VK_EXT_image_drm_format_modifier` and Venus
/// aborts inside its own driver, while virgl gives OpenGL ES on the GBM
/// platform and works. Without this a guest shows nothing at all.
// 352 bytes against a boxed 8 is the remaining spread, and clippy still asks.
// Boxing Vulkan too would put an indirection on every renderer access in the
// path that runs every frame, to save a memcpy that is already down from 6432
// bytes to 352.
#[allow(clippy::large_enum_variant)]
pub enum Gpu {
    Vulkan(VulkanRenderer),
    /// Boxed because `GlesRenderer` is 6432 bytes against Vulkan's 352, and an
    /// enum is as large as its largest variant. Every render pass moves this
    /// out and back — see `Placeholder` — so the difference is a memcpy per
    /// frame per output, not a one-off.
    Gles(Box<smithay::backend::renderer::gles::GlesRenderer>),
    /// Only ever here while the real renderer is on the stack: a call that
    /// borrows the rest of `Udev` cannot borrow the renderer out of it at the
    /// same time, so it is moved out and put back.
    Placeholder,
}

/// What a renderer composites a capture into.
///
/// Vulkan can allocate a DMA-BUF and hand it to a client; GLES draws into a
/// renderbuffer and the pixels are read back, which is what the nested backend
/// has always done. The difference is one associated type rather than two
/// copies of the capture paths.
pub trait Captures: smithay::backend::renderer::RendererSuper {
    type Buffer: Send + 'static;

    /// Buffers a screen share can be handed to draw into, at `size`.
    ///
    /// Empty from a renderer that cannot allocate them, which is what puts a
    /// share on the shared-memory path: a frame is composited into an
    /// offscreen, read back off the GPU and written into the consumer's
    /// memory instead of being drawn where the consumer is already looking.
    ///
    /// This is on the trait because a resize has to be answered from inside
    /// the render pass, where the renderer is generic. Answering it with
    /// nothing — which is what happened before, for both renderers — dropped
    /// every resized share onto that readback path for the rest of the
    /// session, and a full screen allocated and freed thirty times a second
    /// is the cost that arrives with it.
    fn cast_targets(
        &mut self,
        _size: smithay::utils::Size<i32, smithay::utils::Physical>,
    ) -> Vec<smithay::backend::allocator::dmabuf::Dmabuf> {
        Vec::new()
    }
}

impl Captures for VulkanRenderer {
    type Buffer = smithay::backend::allocator::dmabuf::Dmabuf;

    fn cast_targets(
        &mut self,
        size: smithay::utils::Size<i32, smithay::utils::Physical>,
    ) -> Vec<smithay::backend::allocator::dmabuf::Dmabuf> {
        crate::state::ViewportState::allocate_cast_targets(self, size)
    }
}

impl Captures for smithay::backend::renderer::gles::GlesRenderer {
    type Buffer = smithay::backend::renderer::gles::GlesRenderbuffer;
}

/// A renderer that can take this compositor's colour settings.
///
/// Vulkan applies them; GLES keeps the parametric conversion and says so by
/// doing nothing, so a display with a profile on GLES is drawn approximately
/// rather than wrongly — the one thing it must not do is refuse the frame.
pub trait ColourSettings {
    /// Make the next frame be drawn in the output's colour space. `cube`
    /// carries its token; a renderer already holding that cube does nothing.
    fn set_colour_cube(&mut self, cube: Option<(u64, &[[f32; 4]])>);

    /// What a surface's buffers are assumed to contain when the client
    /// declared no image description (`render:cm_sdr_eotf`).
    fn set_sdr_eotf(&mut self, eotf: viewport_vulkan::color::SdrEotf);
}

impl ColourSettings for VulkanRenderer {
    fn set_colour_cube(&mut self, cube: Option<(u64, &[[f32; 4]])>) {
        if let Err(e) = self.set_color_lut(cube) {
            tracing::warn!("an output's ICC transform was refused: {e:#}");
        }
    }

    fn set_sdr_eotf(&mut self, eotf: viewport_vulkan::color::SdrEotf) {
        self.set_sdr_eotf(eotf);
    }
}

impl ColourSettings for smithay::backend::renderer::gles::GlesRenderer {
    fn set_colour_cube(&mut self, _cube: Option<(u64, &[[f32; 4]])>) {}

    fn set_sdr_eotf(&mut self, _eotf: viewport_vulkan::color::SdrEotf) {}
}

/// Do the same thing with whichever renderer this is.
///
/// The body is written once and compiled twice, which is what keeps the two
/// paths honest: anything that works for one has to type-check for the other.
#[macro_export]
macro_rules! with_gpu {
    ($gpu:expr, |$renderer:ident| $body:expr) => {
        match $gpu {
            $crate::udev::Gpu::Vulkan($renderer) => $body,
            // Reborrowed through the `Box` so the body sees `&mut GlesRenderer`
            // and not `&mut Box<GlesRenderer>` — `Box` forwards inherent
            // methods but not trait impls, so without this the two arms would
            // stop type-checking against the same body.
            $crate::udev::Gpu::Gles(boxed) => {
                let $renderer = &mut **boxed;
                $body
            }
            $crate::udev::Gpu::Placeholder => {
                panic!("the renderer was used while it was moved out")
            }
        }
    };
}

impl Gpu {
    /// Throw away every cached import, whichever renderer this is.
    ///
    /// A renderer caches the images it made from client buffers, because
    /// re-importing one every frame is the cost of the import path doubled.
    /// The entries are keyed by the client's buffer and dropped when it goes,
    /// which is right until the images themselves stop describing anything:
    /// after a GPU reset the queue state the import baked in — the barrier
    /// that took the image from the foreign queue, the layout it was left in —
    /// is gone, while every client buffer is still alive and still keyed to
    /// the stale image. Waiting for the buffers to die would never clear them.
    ///
    /// Not a lost surface: the next commit imports again. It costs one import
    /// per mapped surface, once, on a path that has just finished resetting a
    /// graphics card.
    ///
    /// Reported rather than returned. Every caller is a recovery step, and a
    /// step that cannot flush a cache still wants to run the rest of itself.
    pub fn invalidate_caches(&mut self) {
        use smithay::backend::renderer::Renderer as _;
        // Stringified inside the macro because the two arms have different
        // error types, and the body is compiled once for each.
        let result = crate::with_gpu!(self, |renderer| renderer
            .invalidate_caches()
            .map_err(|e| e.to_string()));
        if let Err(e) = result {
            tracing::warn!("could not invalidate the renderer's caches: {e}");
        }
    }

    /// Whether this renderer has the colour pipeline an HDR output needs.
    ///
    /// Vulkan does; GLES's `ColourSettings` is deliberately two empty
    /// functions, so a display programmed into BT.2020/PQ there is lit with
    /// an SDR image reinterpreted as PQ — washed out — while every client is
    /// told the output is HDR. The connector can say it takes HDR and the
    /// renderer still cannot deliver it, so this is the answer the capability
    /// and the setter ask, not the connector's.
    pub fn colour_managed(&self) -> bool {
        matches!(self, Gpu::Vulkan(_))
    }

    /// The formats a client may hand over, whichever renderer this is.
    pub fn dmabuf_formats(&self) -> smithay::backend::allocator::format::FormatSet {
        use smithay::backend::renderer::ImportDma as _;
        match self {
            Gpu::Vulkan(renderer) => renderer.dmabuf_formats(),
            Gpu::Gles(renderer) => renderer.dmabuf_formats(),
            Gpu::Placeholder => Default::default(),
        }
    }
}

/// A renderer for one GPU, on a GBM device that is already open.
///
/// Split out from `open_device` because it is the one part of a device that has
/// to be replaceable on its own. A Vulkan device that takes
/// `VK_ERROR_DEVICE_LOST` — which is what a GPU reset does to it — fails every
/// submission from then on and cannot be revived, while the GBM device it was
/// built on is still perfectly good. Rebuilding just this is the difference
/// between a reset costing a frame and costing the session. See
/// [`crate::recovery::Step::Rebuild`].
pub fn build_renderer(gbm: &GbmDevice<DrmDeviceFd>, render: &DrmNode) -> Result<Gpu> {
    // Vulkan unless it cannot serve this display, or unless told otherwise.
    //
    // VIEWPORT_RENDERER=gles forces the OpenGL path and =vulkan refuses to fall
    // back, which is what a bug report needs: "it works with the other one" is
    // the first thing worth knowing and should not require a rebuild.
    let asked = std::env::var("VIEWPORT_RENDERER").unwrap_or_default();
    // Through `renderer_forced_gles` rather than matching the names here,
    // because the shell's copy renderer asks the same question and the two
    // answering differently is a bug in its own right — see there.
    // Checked before `vulkan::Instance::new` so a forced GLES session does not
    // require `libvulkan.so.1` to be loadable.
    if renderer_forced_gles() {
        tracing::info!("VIEWPORT_RENDERER={asked}: the OpenGL renderer");
        return Ok(Gpu::Gles(Box::new(gles_renderer(gbm)?)));
    }

    // The Vulkan device has to be the same GPU, or every imported buffer is a
    // copy over PCIe. Selecting by node is what viewport_vulkan::open does.
    let instance = smithay::backend::vulkan::Instance::new(
        smithay::backend::vulkan::version::Version::VERSION_1_3,
        None,
    )
    .map_err(|e| {
        // The bare message is "Failed to load the Vulkan library", which names
        // the symptom and not the cause. It is almost always the library path:
        // the binary dlopens libvulkan rather than linking it, so it needs the
        // dev shell at run time and not only at build time.
        anyhow!(
            "{e}\n\
             \n\
             libvulkan.so.1 could not be loaded. It is dlopened, not linked, so \n\
             it has to be on the library path when the compositor runs:\n\
             \n\
             \x20   ./scripts/run-drm.sh\n\
             \n\
             which re-enters the dev shell for you. Running the binary directly \n\
             from a plain shell, or under sudo (which strips LD_LIBRARY_PATH), \n\
             gets exactly this error."
        )
    })?;

    // SCANOUT as well as RENDERING: these buffers go to the display
    // controller, and a buffer allocated without it may not be scannable.
    let allocator = GbmAllocator::new(
        gbm.clone(),
        GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
    );

    let renderer = {
        // `for_node_exactly`, not `for_node`. The loose version falls back
        // to whatever Vulkan device exists when none of them owns this
        // display's node, and in a virtual machine that is lavapipe — which
        // opens, builds a renderer, reports success, and then cannot
        // allocate anything the display controller will scan out:
        //
        //   Virtual-1: could not initialise: llvmpipe does not support
        //   DrmFourcc(AR24) with modifier 0xff
        //
        // Every output fails that way, the compositor comes up with no
        // outputs, nothing is ever committed, and the screen stays black
        // while the log says the renderer was created. GLES on this GPU's
        // own GBM device draws that same display without complaint, so a
        // Vulkan device that is not this GPU is worth less than OpenGL that
        // is.
        let vulkan = VulkanDevice::for_node_exactly(&instance, render)
            .context("opening a vulkan device on the primary GPU")
            .and_then(|device| {
                VulkanRenderer::with_allocator(&device, allocator.clone())
                    .map_err(|e| anyhow!("creating the vulkan renderer: {e}"))
            });
        match vulkan {
            Ok(renderer) => Gpu::Vulkan(renderer),
            // Asked for Vulkan by name: any Vulkan device, including a
            // software one on another node, because that is what was asked
            // for and the alternative is refusing to start.
            Err(e) if asked == "vulkan" => {
                tracing::warn!(
                    "VIEWPORT_RENDERER=vulkan: no Vulkan on this GPU ({e:#}); \
                     taking whatever device there is"
                );
                let device = VulkanDevice::for_node(&instance, render)
                    .context("opening any vulkan device")?;
                Gpu::Vulkan(
                    VulkanRenderer::with_allocator(&device, allocator.clone())
                        .map_err(|e| anyhow!("creating the vulkan renderer: {e}"))?,
                )
            }
            Err(e) => {
                // A virtual machine is the usual reason, and OpenGL is the
                // answer there rather than the software Vulkan device that
                // is also on offer: virgl gives OpenGL ES on the GBM
                // platform and draws the display, while lavapipe owns no
                // DRM node and cannot allocate anything the display
                // controller will take.
                tracing::warn!("no usable Vulkan renderer ({e:#}); falling back to OpenGL");
                match gles_renderer(gbm) {
                    Ok(gles) => Gpu::Gles(Box::new(gles)),
                    // Neither this GPU's Vulkan nor its OpenGL. Software
                    // Vulkan last, because it is the only thing left and a
                    // session that draws slowly beats one that does not
                    // start — the order being what matters: OpenGL on the
                    // real device before Vulkan on a pretend one.
                    Err(gles_error) => {
                        tracing::warn!(
                            "OpenGL would not start either ({gles_error:#}); \
                             taking whatever Vulkan device there is, which \
                             is likely to be software"
                        );
                        let device = VulkanDevice::for_node(&instance, render)
                            .context("opening any vulkan device")?;
                        Gpu::Vulkan(
                            VulkanRenderer::with_allocator(&device, allocator.clone())
                                .map_err(|e| anyhow!("creating the vulkan renderer: {e}"))?,
                        )
                    }
                }
            }
        }
    };

    Ok(renderer)
}

/// What a client should allocate against for a surface shown on this GPU.
///
/// The main device is this GPU's render node, and the formats are the ones its
/// renderer can actually import — which is the whole point on a machine with
/// more than one card. A client told the primary's node allocates something the
/// primary can import, and if the window is being displayed by another GPU it
/// is that one which has to import it.
///
/// No scanout tranche. That is the hint that lets a buffer go straight to a
/// plane, and claiming it for a format the display controller cannot actually
/// scan out is worse than not claiming it — it belongs with the plane formats,
/// which are per CRTC and not known here.
pub fn device_feedback(
    render_node: &DrmNode,
    renderer: &mut Gpu,
) -> Option<smithay::wayland::dmabuf::DmabufFeedback> {
    use smithay::backend::renderer::ImportDma as _;

    let formats: Vec<_> =
        crate::with_gpu!(renderer, |r| r.dmabuf_formats().iter().copied().collect());
    // The table is the renderer's own list, so `None` here is a renderer that
    // samples nothing — a global naming no format is worse than none.
    let table = crate::handlers::dmabuf::Table::for_device(render_node.dev_id(), &formats)?;
    match table.build() {
        Ok(feedback) => Some(feedback),
        Err(e) => {
            tracing::warn!("{render_node:?}: no per-surface dmabuf feedback ({e})");
            None
        }
    }
}

/// Feedback for one output: what to allocate, and what could reach a plane.
///
/// Two tranches. The main one names this GPU's render node and everything its
/// renderer can import, which is what makes a buffer usable at all. The
/// preferred one carries `Scanout` and the formats this output's primary plane
/// actually accepts, which is what lets a fullscreen buffer go straight to the
/// display controller instead of through a composite.
///
/// The scanout formats are intersected with what the renderer can import. A
/// format the plane takes and the compositor cannot read is no use: the moment
/// anything overlaps that surface it has to be composited, and a buffer that
/// cannot be sampled has nowhere to go. Advertising it would trade a rare
/// zero-copy frame for a window that vanishes when a notification appears over
/// it.
pub(super) fn output_feedback(
    render_node: &DrmNode,
    device_node: &DrmNode,
    render_formats: &[smithay::backend::allocator::Format],
    plane_formats: &smithay::backend::allocator::format::FormatSet,
) -> Option<smithay::wayland::dmabuf::DmabufFeedback> {
    use smithay::backend::allocator::Format;

    // The plane's own order is a preference order and is kept; the table drops
    // whatever the renderer cannot sample and collapses repeats.
    let plane: Vec<Format> = plane_formats.iter().copied().collect();
    let table = crate::handlers::dmabuf::Table::for_output(
        render_node.dev_id(),
        render_formats,
        device_node.dev_id(),
        &plane,
    )?;
    match table.build() {
        Ok(feedback) => Some(feedback),
        Err(e) => {
            tracing::warn!("{device_node:?}: no per-output dmabuf feedback ({e})");
            None
        }
    }
}

/// Whether the session was told to draw with OpenGL.
///
/// Every renderer this compositor builds asks, not only the one that draws the
/// outputs. A session forced onto OpenGL that still copied the shell's frames
/// with Vulkan was two renderers disagreeing about one buffer: the copy was
/// allocated for the renderer that was asked for and imported by the one that
/// was not, and "it works with the other one" then answered nothing, because
/// the other one was never entirely out of the picture.
pub fn renderer_forced_gles() -> bool {
    matches!(
        std::env::var("VIEWPORT_RENDERER")
            .unwrap_or_default()
            .as_str(),
        "gles" | "gl" | "opengl"
    )
}

/// An OpenGL ES renderer on the same GBM device.
///
/// EGL rather than Vulkan, which is what makes it work where Vulkan cannot:
/// virgl in a guest exposes GL through the GBM platform, and this is the path
/// the nested backend has always used.
/// Generic over what the GBM device was opened on, because the shell's copy
/// renderer opens the render node itself — it needs no DRM master, so it holds
/// a plain `File` where the display path holds a session-managed `DrmDeviceFd`.
pub fn gles_renderer<A>(
    gbm: &GbmDevice<A>,
) -> Result<smithay::backend::renderer::gles::GlesRenderer>
where
    A: std::os::fd::AsFd + Clone + Send + 'static,
{
    let display = unsafe { smithay::backend::egl::EGLDisplay::new(gbm.clone()) }
        .context("opening an EGL display on the GBM device")?;
    let context =
        smithay::backend::egl::EGLContext::new(&display).context("creating an EGL context")?;
    // SAFETY: the context is current on this thread for the renderer's life,
    // which is the compositor's — the DRM path is single-threaded.
    unsafe { smithay::backend::renderer::gles::GlesRenderer::new(context) }
        .context("creating the OpenGL renderer")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(list: &[&str]) -> Vec<Option<String>> {
        list.iter().map(|p| Some((*p).to_owned())).collect()
    }

    #[test]
    fn nothing_asked_for_leaves_the_ranking_alone() {
        // The single-GPU path, and the default everywhere: this must not
        // change what the compositor already did.
        let cards = paths(&["/dev/dri/card0", "/dev/dri/card1"]);
        assert_eq!(gpu_named(&cards, None), Choice::Ranked);
        assert_eq!(gpu_named(&cards, Some("")), Choice::Ranked);
        assert_eq!(gpu_named(&cards, Some("   ")), Choice::Ranked);
    }

    #[test]
    fn the_seat_primary_is_not_listed_twice() {
        // all_gpus() includes the primary, and the candidate list puts the
        // primary in front of it, so every seat's primary appeared twice.
        // Harmless to the ranking and not to what follows it: the loop that
        // opens the other GPUs skips only the card that was chosen, so a
        // choice that was not the seat's primary opened that primary twice —
        // once successfully, then again to a failure whose warning says the
        // outputs are dark while they are lit.
        assert_eq!(first_occurrences([1, 2, 1, 3]), vec![1, 2, 3]);
        // The primary in front is the whole reason this is not a sort: the
        // ranking reads the order.
        assert_eq!(first_occurrences([2, 1, 2, 3]), vec![2, 1, 3]);
        assert_eq!(first_occurrences([7, 7, 7]), vec![7]);
        assert!(first_occurrences(Vec::<u8>::new()).is_empty());
    }

    #[test]
    fn forced_gles_is_checked_before_vulkan_instance() {
        let source = include_str!("gpu.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn build_renderer(")
            .expect("build_renderer");
        let body = &source[start..];
        let gles = body
            .find("if renderer_forced_gles()")
            .expect("renderer_forced_gles guard");
        let instance = body
            .find("vulkan::Instance::new(")
            .expect("vulkan::Instance::new");
        assert!(
            gles < instance,
            "forced GLES must return before loading libvulkan.so.1"
        );
    }

    #[test]
    fn a_hybrid_laptop_can_name_the_gpu_it_wants() {
        // The case this exists for. Both GPUs rank identically, so which one
        // was used came down to the order the seat listed them.
        let cards = paths(&["/dev/dri/card0", "/dev/dri/card1"]);
        assert_eq!(gpu_named(&cards, Some("card1")), Choice::Named(1));
        assert_eq!(gpu_named(&cards, Some("card0")), Choice::Named(0));
    }

    #[test]
    fn any_form_of_the_path_matches() {
        // Nobody remembers whether a given machine calls it card1 or
        // renderD129, and the by-path names are the only stable ones.
        let cards = paths(&[
            "/dev/dri/by-path/pci-0000:00:02.0-card",
            "/dev/dri/by-path/pci-0000:01:00.0-card",
        ]);
        assert_eq!(gpu_named(&cards, Some("0000:01:00.0")), Choice::Named(1));
        assert_eq!(
            gpu_named(&cards, Some("pci-0000:00:02.0")),
            Choice::Named(0)
        );
    }

    #[test]
    fn a_name_that_matches_nothing_is_reported_not_ignored() {
        // Silently ranking would leave a hybrid laptop on the wrong GPU with
        // the variable meant to fix it sitting in the environment doing
        // nothing — which is indistinguishable from the feature not existing.
        let cards = paths(&["/dev/dri/card0"]);
        assert_eq!(gpu_named(&cards, Some("card9")), Choice::NotFound);
        assert_eq!(gpu_named(&[], Some("card0")), Choice::NotFound);
    }

    #[test]
    fn a_card_with_no_path_is_skipped_rather_than_matched() {
        // dev_path() is an Option, and a None must not be treated as a match
        // for everything — that would pick an unnameable device.
        let cards = vec![None, Some("/dev/dri/card1".to_owned())];
        assert_eq!(gpu_named(&cards, Some("card1")), Choice::Named(1));
        assert_eq!(gpu_named(&cards, Some("card0")), Choice::NotFound);
    }
}
