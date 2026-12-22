// SPDX-License-Identifier: GPL-3.0-or-later
//
// The real backend: DRM/KMS out, libinput in, udev to find the devices,
// libseat so none of it needs to be root. Ports the DRM half of src/output.c
// and src/session.c.
//
// This is where the Vulkan renderer actually gets used. Under winit the output
// buffer belongs to winit's swapchain and there is no dmabuf to hand it; here
// the compositor allocates its own scanout buffers through GBM and binds them
// as dmabufs, which is the path `Bind<Dmabuf>` was written for.
//
// Every card on the seat is opened, not only the one the seat calls primary.
// Each gets its own renderer, its own output manager and its own lease global,
// and each drives the connectors wired to it — a monitor on the discrete card
// is a monitor, and a headset on it is leasable. `devices[0]` is the primary:
// where the shell allocates, what the default dmabuf advertisement names, and
// on the single-GPU machine every current user is on, the only one there is.
// An output is named by an [`OutputId`], which carries the device index,
// because a crtc handle is only unique within the card that issued it.
//
// Where the cards meet — a screen name two cards both want, a client buffer
// only one of them can read, what clients are told to allocate against — the
// reasoning is in [`crate::multigpu`], which is written so those rules can be
// checked without a graphics card in the machine. What happens to a buffer the
// scanout card cannot import, and why the copy through the primary that most
// compositors do is not implemented here, is written down there too.
//
// Hotplug is handled at both scales. A connector coming and going is ordinary
// and is a re-scan of the card it is on. A whole card coming and going is
// [`crate::recovery`]'s: it was built for a GPU that a bus reset unregistered,
// which from userspace is indistinguishable from one being unplugged, and it
// covers a card that leaves and comes back, a card that leaves and does not,
// and a card that arrives having never been here.

mod frame_log;
mod gpu;
mod libinput;

pub use frame_log::{thread_cpu_nanos, FrameLog};
pub use gpu::{
    build_renderer, client_render_node, device_feedback, gles_renderer, gpu_named, Captures,
    Choice, ColourSettings, Gpu,
};
// Called outside `udev::gpu` only under `#[cfg(feature = "wpe")]`; kept as a
// `udev` re-export so the module surface is unchanged across feature sets.
#[allow(unused_imports)]
pub use gpu::renderer_forced_gles;
#[allow(unused_imports)]
pub use libinput::input_device_identifier;
pub(crate) use libinput::merged_input_config;

use std::collections::HashMap;

use anyhow::{anyhow, Context as _, Result};
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags, GbmDevice};
use smithay::backend::drm::compositor::FrameFlags;
use smithay::backend::drm::exporter::gbm::GbmFramebufferExporter;
use smithay::backend::drm::output::{DrmOutput, DrmOutputManager};
use smithay::backend::drm::{DrmDevice, DrmDeviceFd, DrmEvent, DrmNode, NodeType};
use smithay::backend::input::{Event as _, InputEvent};
use smithay::backend::libinput::{LibinputInputBackend, LibinputSessionInterface};
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::session::libseat::LibSeatSession;
use smithay::backend::session::{Event as SessionEvent, Session};
use smithay::backend::udev::{all_gpus, primary_gpu, UdevBackend, UdevEvent};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::drm::control::{connector, crtc, Device as _, ModeTypeFlags};
use smithay::reexports::rustix::fs::OFlags;
use smithay::utils::DeviceFd;

use viewport_vulkan::Device as VulkanDevice;

use self::gpu::{cross_gpu_policy, first_occurrences, output_feedback, scanout_formats};
use crate::state::ViewportState;

// The element list is `crate::render::OutputElement`, generic over the
// renderer so the DRM path can use either.

type Exporter = GbmFramebufferExporter<DrmDeviceFd>;

/// What rides along with a queued frame: the clients waiting to be told when
/// it reached the screen.
type Feedback = Option<smithay::desktop::utils::OutputPresentationFeedback>;

/// An output that has gone since the last scan.
///
/// The `wl_output` global that was advertised under it is not carried: it lives
/// in the one registry both backends share, keyed by the head's name, and
/// `output_removed` withdraws it. A second copy here was how a global outlived
/// the screen it named.
type GoneOutput = Output;

type Manager = DrmOutputManager<GbmAllocator<DrmDeviceFd>, Exporter, Feedback, DrmDeviceFd>;

/// How long a refused `use_vrr` backs off before `update_output_vrr` asks
/// again.
///
/// `update_output_vrr` runs once per output per frame, and a panel that
/// cannot do VRR refuses every time, so without a backoff the failed DRM
/// call is paid at refresh rate for the whole session. Five seconds costs
/// nothing in healing — a mode change, an enable toggle, a new VRR policy
/// or an unplug each clear the backoff beside `output_vrr_wanted` — and
/// turns the per-frame tax into one failed call per backoff.
pub const VRR_REFUSAL_BACKOFF: std::time::Duration = std::time::Duration::from_secs(5);

/// One CRTC being driven.
pub struct Surface {
    pub output: Output,
    /// The connector this CRTC is driving, so a second pass can tell an
    /// output that is already up from one that still needs a CRTC.
    pub connector: connector::Handle,
    pub drm_output: DrmOutput<GbmAllocator<DrmDeviceFd>, Exporter, Feedback, DrmDeviceFd>,
    /// Whether anything has been put on this output yet. Logged once, because
    /// "did it draw at all" is the first question of any bring-up and the
    /// answer was not in the log the first time.
    drawn: bool,
    /// Whether a composite of this output has been written already.
    dumped: bool,
    /// Whether this output has been switched into HDR.
    pub hdr: bool,
    /// Whether this connector would accept HDR at all: a `Colorspace`
    /// property offering the BT.2020 variant, and an `HDR_OUTPUT_METADATA`.
    ///
    /// Read once, when the connector is brought up, rather than every time the
    /// shell is told the layout. The answer is two full connector property
    /// enumerations — eighteen properties on each of the outputs this was
    /// measured on, fifty-six ioctls — and the output snapshot that answers
    /// `notify_output_layout` asks per output on every call, a bar's exclusive
    /// zone moving included. Neither property changes while the cable is in: a
    /// monitor that goes takes its `Surface` with it, and the one built when it
    /// comes back reads the connector again, so this is cached for exactly as
    /// long as it is true.
    pub hdr_capable: bool,
    /// Whether this output's backlight is on. Off means DPMS off — the panel
    /// sleeps — while the output keeps its place in the layout.
    pub powered: bool,
    /// Whether this output's frames are currently allowed to tear, so the
    /// compositor is only told when it changes rather than once a frame.
    pub tearing: bool,
    /// How many tearing flips this display has refused. A frame or two around
    /// the change itself is ordinary; a display that keeps refusing cannot.
    pub tearing_failures: u32,
    /// Set when a tearing flip was refused by the display. The capability says
    /// the hardware can flip asynchronously, not that it can in whatever state
    /// this output is in — adaptive sync being the combination that goes wrong
    /// — and asking again every frame would be a screen that stops once per
    /// frame for the rest of the session.
    ///
    /// Not forever, though: adaptive sync and modesets are exactly the
    /// conditions a refusal was measured under, and either changing means the
    /// answer may have changed with it. See `refused_under`.
    pub refuses_tearing: bool,
    /// The display state a refusal was recorded under: whether adaptive sync
    /// was on, and the mode. Cleared — with the count above — the moment
    /// either differs, because turning VRR off or changing mode are the user's
    /// own answer to a display that tears badly, and a latch set before it
    /// would otherwise outlive them for the rest of the session.
    pub refused_under: Option<(bool, Option<smithay::output::Mode>)>,
    /// The adaptive-sync value this display has already refused.
    ///
    /// A refused `use_vrr` is not recorded as the applied request — the guard
    /// in `update_output_vrr` would read it as already in force and never ask
    /// again — so a panel that cannot do VRR is asked every frame. That is
    /// what makes a refusal heal the moment the state it was measured under
    /// changes, but it must not print a line per frame: this is the memory of
    /// which refusal has already been reported, cleared by the next attempt
    /// that gets through. It lives on the surface, so a replugged panel starts
    /// clean without a name-keyed map to reap.
    pub vrr_refused: Option<bool>,
    /// When a refused `use_vrr` may be asked again, or `None` when no refusal
    /// is backing off.
    ///
    /// The refusal is deliberately not recorded in `output_vrr_wanted` (that
    /// map means "already in force"), so without a backoff a panel that
    /// cannot do VRR pays a failed DRM call once per output per frame for
    /// the rest of the session. This is that clock: `update_output_vrr`
    /// asks, the refusal stamps `now + VRR_REFUSAL_BACKOFF` here, and the
    /// next frames skip the call until it passes. Any change to the state
    /// the refusal was measured under — a mode set, an enable toggle, a new
    /// VRR policy, an unplug — clears it beside `output_vrr_wanted`, so the
    /// heal is prompt exactly when the world changed. A replugged panel
    /// builds a fresh `Surface` with this `None`.
    pub vrr_retry_at: Option<std::time::Instant>,
    /// Whether this output is switched on.
    ///
    /// A client can turn a monitor off through wlr-output-management — kanshi
    /// does it to the laptop panel when a dock appears. A disabled output keeps
    /// its CRTC and its surface, so turning it back on is a commit rather than
    /// a re-scan of the device, but nothing is drawn on it and its planes are
    /// cleared so the panel actually sleeps.
    pub enabled: bool,
    /// What a client should allocate against for a surface on this output,
    /// including which formats could go straight to a display plane.
    ///
    /// Per output rather than per GPU, because the scanout half is per CRTC:
    /// the formats come from this output's primary plane, and a neighbouring
    /// monitor on the same card can have a different set.
    pub feedback: Option<smithay::wayland::dmabuf::DmabufFeedback>,
    /// A frame is queued and has not been scanned out yet.
    ///
    /// One frame in flight per output, which is what anvil arranges by
    /// scheduling the next repaint from the vblank rather than rendering
    /// straight away (`anvil/src/udev.rs:1328`). Rendering again before the
    /// flip draws into the next swapchain buffer with a damage age that no
    /// longer describes it, so the buffers end up holding different pictures —
    /// visible as flicker whenever a client repaints quickly, like a terminal
    /// being typed into.
    pub pending: bool,
    /// When that frame was queued.
    ///
    /// `pending` alone says a flip is out; this says how long it has been out,
    /// which is the difference between a screen that is about to update and one
    /// that has stopped. A GPU reset eats the queued flip and the vblank that
    /// would clear `pending` never arrives, so without a clock on it the output
    /// is frozen for the rest of the session with nothing in the log. See
    /// [`crate::recovery`].
    pub queued_at: Option<std::time::Instant>,
}

impl Surface {
    /// A tearing refusal no longer applies: the display state it was measured
    /// under has changed.
    ///
    /// The render pass clears the latch itself when it notices `refused_under`
    /// disagreeing with the world, but the change that matters — adaptive sync
    /// toggled, a mode set — is known the moment it happens, and clearing here
    /// means the next frame is asked rather than the one after. The count goes
    /// too: it exists to justify the latch, and a display that refused three
    /// times under one mode has said nothing about the next.
    pub fn clear_tearing_refusal(&mut self) {
        self.refuses_tearing = false;
        self.tearing_failures = 0;
        self.refused_under = None;
    }
}

/// Which output, across every GPU.
///
/// A `crtc::Handle` is only unique within the device that issued it, so two
/// GPUs routinely hand out the same value. Keyed on the handle alone — which
/// is what this was before there was more than one device — a vblank from the
/// second GPU redraws an output on the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OutputId {
    /// Index into `Udev::devices`.
    ///
    /// Stable for the life of the session. A GPU that goes away keeps its slot
    /// and comes back into it — see [`crate::recovery`] — because every vblank
    /// closure has captured the index it was inserted with, so the list may
    /// grow but must never shift.
    pub device: usize,
    pub crtc: crtc::Handle,
}

/// One GPU, and everything hanging off it.
///
/// Every GPU gets its own renderer rather than one renderer drawing for all of
/// them. A buffer is only cheap on the device that allocated it, so the
/// alternative is rendering on the primary and copying each frame across PCIe
/// to whatever is scanning it out.
pub struct Device {
    pub node: DrmNode,
    /// The render node, for the Vulkan device and for dmabuf feedback.
    pub render_node: DrmNode,
    pub renderer: Gpu,
    /// The GBM device this GPU's renderer was built on, kept so the renderer
    /// can be built again. A Vulkan device that turns out not to be able to
    /// drive this display is only discovered once an output is attempted, and
    /// by then the device that made it is inside the manager.
    pub gbm: GbmDevice<DrmDeviceFd>,
    pub manager: Manager,
    /// The session's fd for this device, kept so the session can release it.
    ///
    /// `Session::open` remembers the device by this number; only `Session::close`
    /// forgets it, and nothing else does — not even dropping the `DrmDeviceFd`,
    /// which closes a dup. Left unheld, every open leaked a logind reference.
    pub seat_fd: Option<std::os::unix::io::OwnedFd>,
    pub surfaces: HashMap<crtc::Handle, Surface>,
    /// What a client should allocate against for a surface being shown on this
    /// GPU.
    ///
    /// The global carries one default feedback naming the primary, which is
    /// the right answer while there is one GPU and the wrong one the moment
    /// there are two: a window on the second card would be told to allocate
    /// for the first, and the renderer that has to import it is the second's.
    /// Per surface, a client is told the device actually displaying it.
    ///
    /// `None` if the feedback could not be built, which costs the per-surface
    /// hint and nothing else — the default global still applies.
    pub feedback: Option<smithay::wayland::dmabuf::DmabufFeedback>,
    /// Whether this slot currently holds a card that answers.
    ///
    /// False between a GPU being unregistered and the same GPU coming back.
    /// The slot stays — `OutputId::device` is an index into this list — and the
    /// dead device stays in it until a working one replaces it, because there
    /// is no such thing as an empty `DrmOutputManager`. Nothing touches it
    /// meanwhile: the scan skips it, the session handler skips it, and it has
    /// no surfaces because they were dropped when the card went.
    pub online: bool,
    /// The bus address this card sits at, from sysfs.
    ///
    /// The one name for a GPU that survives it being unregistered and
    /// registered again. See [`crate::recovery::bus_id_of`].
    pub bus: Option<String>,
    /// The loop registration watching this device's vblanks.
    ///
    /// Kept so it can be taken out again. A `Generic` source on an fd the
    /// kernel has revoked polls ready for ever, which is a compositor burning a
    /// core over a GPU that is not there — so a card that goes stops being
    /// watched the moment we hear about it.
    pub vblank: Option<smithay::reexports::calloop::RegistrationToken>,
    /// Where this device is in the recovery ladder. See [`crate::recovery`].
    pub recovery: crate::recovery::Step,
    /// Commits or renders that have failed since the last vblank.
    pub errors: u32,
    /// When the current recovery step was taken, so the next one is not tried
    /// before the hardware has had a chance. See [`crate::recovery::DWELL`].
    pub stepped_at: Option<std::time::Instant>,
    /// Watchdog ticks left in which to re-scan a card that has just come back.
    ///
    /// A DRM device is announced before its connectors are necessarily
    /// readable, and a scan that came up empty is repeated by nothing — no
    /// surface means no flip, no flip means no vblank, and the frame clock does
    /// not scan. Counted down rather than waited on once, because how long the
    /// driver takes is not something to guess at.
    pub settle: u32,
    /// How many times this card has been reopened without coming back, which is
    /// what the retry backoff is measured in.
    pub attempts: u32,
    /// When it went, so the backoff has something to count from.
    pub offline_since: Option<std::time::Instant>,
    /// `wp-drm-lease-v1` for this card: handing one of its connectors to a
    /// client whole.
    ///
    /// A headset is not a monitor — the compositor cannot composite for it,
    /// because the client is the only thing that knows how to warp for the
    /// lenses and when to submit for the display's own timing. So the
    /// connector is leased out whole and the compositor stops touching it.
    ///
    /// Per card, because a lease *is* a card: the global carries the DRM node
    /// a client should open, the CRTC and plane handles in it only mean
    /// anything on the device that issued them, and the fd handed over is that
    /// device's. One state for the whole session meant a headset plugged into
    /// the discrete card was either not offered at all — the scan that offers
    /// connectors runs per device and had one place to put them — or offered
    /// under the primary's node, which is a client opening the wrong card and
    /// leasing a CRTC number that belongs to a monitor.
    ///
    /// `None` if the global could not be created, which is not fatal: it
    /// leaves a card nothing can lease, and everything else works.
    pub lease_state: Option<smithay::wayland::drm_lease::DrmLeaseState>,
    /// Connectors this card has offered for lease, by handle.
    ///
    /// `scan_device` runs on udev Changed, on install and reopen and after the
    /// driver settles, and every pass used to offer every non-desktop connector
    /// again. That was never a duplicate on the wire — smithay's `add_connector`
    /// returns early for a handle its lease state already holds — but with no
    /// record the compositor did not know what it had already said, nor that a
    /// connector under an active lease is hardware it must stop touching: the
    /// offer was retried over a headset a client was already driving. Recorded
    /// here, a handle is offered once and then left alone; `scan_device` asks
    /// this and the live leases before it offers anything.
    ///
    /// Per card, and dropped with the device: a connector handle is only
    /// unique within the card that issued it, and a rebuilt device comes with
    /// a fresh lease global that must make its own offers.
    pub lease_offered: std::collections::HashSet<connector::Handle>,
}

/// A lease handed to a client, with the card that issued it.
///
/// Kept with its node because the id alone does not name a lease: the kernel
/// numbers lease ids per device — `drmModeCreateLease` hands the number out
/// from the card that creates the lease — so two cards driving a headset each
/// have a lease called 1. Every callback the protocol gives us names the node
/// as well, and every question the connector scan asks is about one card, so
/// the node is what scopes a lease to the hardware it was carved out of.
pub struct ActiveLease {
    /// The card the lease was created on.
    pub node: DrmNode,
    /// The lease itself. Dropping it revokes it.
    pub lease: smithay::wayland::drm_lease::DrmLease,
}

/// Everything the DRM backend holds.
pub struct Udev {
    /// Leases handed out, each with the card that issued it. Dropping one
    /// revokes it, so they are kept here for as long as the client holds them.
    ///
    /// One list for the session, tagged per entry rather than kept per
    /// `Device`: a lease's lifetime is the client's, not the device slot's, and
    /// the slot a card leaves behind when it goes (`online = false`) is not
    /// dropped — so a lease must not be either. See [`Udev::leases_on`].
    pub leases: Vec<ActiveLease>,
    pub session: LibSeatSession,
    /// Every GPU being driven. `devices[0]` is the one the shell and the
    /// clients are told about — where buffers are allocated by default — and
    /// the rest drive their own outputs with their own renderers.
    pub devices: Vec<Device>,
    /// Concrete libinput devices, retained so config reload can update them.
    pub input_devices: Vec<smithay::reexports::input::Device>,
    /// True while the outputs are off because the session went idle.
    pub blanked: bool,
    /// False between a VT switch away and the switch back. Every device fd is
    /// revoked in that window, so committing a frame would fail.
    pub active: bool,
    /// A hotplug/scan event arrived while `active` was false and the resume
    /// still has to replay the connector scan and output config.
    pub pending_rescan: bool,
    /// The primary render node `ViewportState::syncobj_state` was built on,
    /// so a primary-GPU change can rebuild it.
    pub syncobj_node: Option<DrmNode>,
    /// Frame pacing counters. `None` unless `VIEWPORT_FRAME_LOG` is set.
    pub frame_log: Option<FrameLog>,
    /// The last vblank on each output, rather than the newest on any of them.
    ///
    /// A single timestamp for the whole device was what this replaced, and
    /// both things that defer to a vblank used to read it. Neither release it
    /// defers to is desk-wide: the barrier tick lets go of one screen's fifo
    /// and commit-timing blockers, and the frame clock invites one screen's
    /// clients. One screen flipping kept the device stamp fresh and so
    /// silenced both for every other screen, whose work that flip never
    /// touched. A desk-wide answer is now not even expressible: there is no
    /// stamp to read but a per-output one.
    ///
    /// Keyed by [`OutputId`] rather than by name. A name cost a `String` per
    /// vblank to build and a string hash per vblank to look up — and worse,
    /// it outlives the head that wore it: a replugged monitor would read the
    /// flip record of its predecessor. [`Udev::last_vblank_of`] is the lookup.
    pub last_vblank_by_output: HashMap<OutputId, std::time::Instant>,
    /// Whether a client commit has been applied since the last flip reached
    /// the screen. Measurement only, for `empty_after_commit`.
    pub committed_since_flip: bool,
    /// When the first client commit since the last flip arrived.
    ///
    /// Measurement only, for `commit_to_flip`. The first rather than the
    /// newest: a client that commits twice before either is drawn has waited
    /// since the first.
    pub first_commit_at: Option<std::time::Instant>,
    /// The `zwp_linux_dmabuf_v1` global registered by the DRM backend, kept so
    /// its default feedback can be updated in place if the primary GPU falls
    /// back from Vulkan to OpenGL ES.
    pub dmabuf_global: Option<smithay::wayland::dmabuf::DmabufGlobal>,
    /// Buffers already reported as unreadable by some card, so a client
    /// painting at the refresh rate says it once. See
    /// [`crate::multigpu::Reported`].
    pub cross_gpu_reported: crate::multigpu::Reported,
    /// Copies made for buffers the scanout card could not import, keyed by
    /// the buffer they copy. Moved out for each render pass and put back,
    /// the way the renderers are. See [`crate::cross_gpu`].
    pub cross_gpu_copies: crate::cross_gpu::CopyCache,
    /// Cards that have never opened, waiting to be tried again.
    ///
    /// A GPU this session has not seen has no slot in `devices` to hang the
    /// retry state on, so a first open that fails would otherwise leave nothing
    /// behind at all — and `UdevEvent::Added` fires once per devnum, so nothing
    /// asks again. An eGPU, or a card whose driver was still binding when udev
    /// announced it, was dropped for the rest of the session. The watchdog
    /// drains this on the same backoff it retries an offline card with.
    pub pending_adds: Vec<PendingAdd>,
}

/// A card that announced itself and would not open.
#[derive(Debug, Clone, Copy)]
pub struct PendingAdd {
    /// The primary node to open, as udev named it.
    pub card: DrmNode,
    /// How many times it has been tried, which is what the backoff counts in.
    pub attempts: u32,
    /// When it was last tried, for the backoff to measure from.
    pub tried_at: std::time::Instant,
}

/// Whether a udev connector event must wait for the session to come back
/// rather than programming modes on revoked fds.
fn changed_needs_rescan(active: bool) -> bool {
    !active
}

/// Which device index the default points at: the first card that is online,
/// or `0` when none is — the default still names a real slot.
fn primary_index<I>(online: I) -> usize
where
    I: IntoIterator,
    I::Item: std::borrow::Borrow<bool>,
{
    online
        .into_iter()
        .position(|online| *std::borrow::Borrow::borrow(&online))
        .unwrap_or(0)
}

/// Where a monitor is put when its connector comes up.
///
/// `remembered` is the position the connector was arranged at, and it wins
/// whenever there is one: a screen coming back does not get to move because the
/// kernel reported its connector in a different order this time. Without an
/// entry — a connector this session has never seen — the arrangement is the
/// right edge of everything already mapped, so two new panels sit side by side
/// rather than stacked at the origin.
pub(crate) fn appearing_position(
    remembered: Option<(i32, i32)>,
    right_of_everything: i32,
) -> (i32, i32) {
    remembered.unwrap_or((right_of_everything, 0))
}

impl Udev {
    /// The GPU everything defaults to: where the shell allocates, what clients
    /// are told about, and the one a single-GPU machine has.
    ///
    /// `devices[0]` is the one that answer is named after — the dmabuf feedback
    /// and the shell's copy path point at it by identity, for the feedback's
    /// default tranche and the copy renderer's formats — and a slot that is not
    /// online cannot be asked for either of those. The default a caller reads
    /// here therefore follows the first card that answers, falling back to
    /// `devices[0]` itself when none of them do, so a single-GPU machine that
    /// is down reads back what it was built for rather than nothing.
    pub fn primary(&self) -> &Device {
        &self.devices[primary_index(self.devices.iter().map(|device| device.online))]
    }

    pub fn primary_mut(&mut self) -> &mut Device {
        let index = primary_index(self.devices.iter().map(|device| device.online));
        &mut self.devices[index]
    }

    /// Every output on every GPU.
    pub fn outputs(&self) -> impl Iterator<Item = (OutputId, &Surface)> {
        self.devices.iter().enumerate().flat_map(|(device, gpu)| {
            gpu.surfaces.iter().map(move |(crtc, surface)| {
                (
                    OutputId {
                        device,
                        crtc: *crtc,
                    },
                    surface,
                )
            })
        })
    }

    pub fn surface(&self, id: OutputId) -> Option<&Surface> {
        self.devices.get(id.device)?.surfaces.get(&id.crtc)
    }

    pub fn surface_mut(&mut self, id: OutputId) -> Option<&mut Surface> {
        self.devices.get_mut(id.device)?.surfaces.get_mut(&id.crtc)
    }

    /// Just the surfaces, when which GPU they are on does not matter.
    pub fn surfaces(&self) -> impl Iterator<Item = &Surface> {
        self.devices.iter().flat_map(|gpu| gpu.surfaces.values())
    }

    pub fn surfaces_mut(&mut self) -> impl Iterator<Item = &mut Surface> {
        self.devices
            .iter_mut()
            .flat_map(|gpu| gpu.surfaces.values_mut())
    }

    /// Every output's id, for iterating without holding a borrow.
    pub fn ids(&self) -> Vec<OutputId> {
        self.outputs().map(|(id, _)| id).collect()
    }

    /// The leases the card at `node` issued.
    ///
    /// Scoped to the card because a lease *is* a card: the connector, CRTC and
    /// plane handles inside one only mean something on the device that issued
    /// them, and the kernel numbers lease ids per device, so two cards can each
    /// hand out a lease called 1. Every caller asks about one card — is this
    /// connector leased, which CRTCs are already handed out, did this card's
    /// lease just end — and none of them wants the other GPU's leases.
    pub fn leases_on(
        &self,
        node: DrmNode,
    ) -> impl Iterator<Item = &smithay::wayland::drm_lease::DrmLease> {
        let dev = node.dev_id();
        self.leases
            .iter()
            .filter(move |entry| entry.node.dev_id() == dev)
            .map(|entry| &entry.lease)
    }

    /// Find which output drives a given smithay `Output`.
    pub fn id_of(&self, output: &Output) -> Option<OutputId> {
        self.outputs()
            .find(|(_, surface)| surface.output == *output)
            .map(|(id, _)| id)
    }

    /// When this output last flipped, by identity.
    ///
    /// The lookup `last_vblank_by_output` is keyed for: matching on the
    /// `OutputId` costs no allocation and cannot read a dead head's record
    /// through a name a replugged monitor has taken over.
    pub fn last_vblank_of(&self, output: &Output) -> Option<std::time::Instant> {
        self.id_of(output)
            .and_then(|id| self.last_vblank_by_output.get(&id).copied())
    }
}

/// Bring up the backend.
pub fn init(
    event_loop: &mut EventLoop<'static, ViewportState>,
    state: &mut ViewportState,
) -> Result<()> {
    let (session, notifier) = LibSeatSession::new().context("opening a libseat session")?;
    let seat = session.seat();

    // The GPU the seat says is primary, or the first one there is.
    //
    // Two nodes matter and they are not interchangeable. Modesetting happens
    // on the primary (card) node; the render node has no CRTCs and opening it
    // for KMS gets as far as a permission error that looks like a session
    // problem. Vulkan wants the render node, because that is the one that
    // needs no DRM master.
    // The GPU the seat calls primary, unless nothing can render for it.
    //
    // A virtual machine commonly has two: the firmware's VGA, which has a
    // display and no Vulkan, and a virtio-gpu, which has both. The seat calls
    // the first one primary, and picking it means scanning out on one device
    // while drawing on another — which on this machine got as far as a black
    // screen and a driver abort. So the candidates are ranked by whether a
    // Vulkan device actually exposes them, and only then by what the seat
    // thinks.
    //
    // Deduplicated, because `all_gpus` includes the primary and this puts the
    // primary in front of it — so the seat's primary was in the list twice,
    // always. The ranking below did not care, but the loop that opens the
    // *other* GPUs skips only the one that was chosen, so whenever the choice
    // was not the seat's primary that primary was opened twice. The second
    // open fails, and the warning for it says its outputs stay dark — about a
    // device that had been opened successfully a moment earlier and was
    // driving its monitors. Had it instead succeeded, the result would have
    // been two `Device`s for one card: two output managers, two renderers, and
    // every connector on it published twice.
    let candidates: Vec<DrmNode> = first_occurrences(
        primary_gpu(&seat)
            .ok()
            .flatten()
            .into_iter()
            .chain(all_gpus(&seat).unwrap_or_default())
            .filter_map(|path| DrmNode::from_path(path).ok())
            .filter_map(|node| match node.ty() {
                NodeType::Primary => Some(node),
                _ => node.node_with_type(NodeType::Primary)?.ok(),
            }),
    );
    if candidates.is_empty() {
        return Err(anyhow!("no GPU with a primary node found for seat {seat}"));
    }

    let renders_for = |card: &DrmNode| -> bool {
        let Ok(instance) = smithay::backend::vulkan::Instance::new(
            smithay::backend::vulkan::version::Version::VERSION_1_3,
            None,
        ) else {
            return false;
        };
        let render = card
            .node_with_type(NodeType::Render)
            .and_then(|node| node.ok())
            .unwrap_or(*card);
        VulkanDevice::for_node_exactly(&instance, &render).is_ok()
    };

    // Which GPU, when there is more than one and the ranking picks wrong.
    //
    // A hybrid laptop is the case: an integrated GPU driving the panel and a
    // discrete one that is faster, and the answer depends on whether you want
    // battery or frames — which is a preference, not something the compositor
    // can read off the hardware. Both are ranked identically here, so the
    // choice fell to whichever the seat happened to list first, and there was
    // no way to say otherwise.
    //
    // Matched on the device path, by substring, so `card1`, `renderD129` and a
    // full `/dev/dri/by-path/...` all work.
    let wanted = std::env::var("VIEWPORT_GPU").ok().filter(|s| !s.is_empty());
    let paths: Vec<Option<String>> = candidates
        .iter()
        .map(|card| card.dev_path().map(|p| p.to_string_lossy().into_owned()))
        .collect();
    let chosen = match gpu_named(&paths, wanted.as_deref()) {
        Choice::Ranked => None,
        Choice::Named(at) => Some(candidates[at]),
        Choice::NotFound => {
            // Named and not found: say which, and what there was to choose
            // from. Falling through in silence is how someone ends up
            // convinced the variable does nothing.
            tracing::warn!(
                "VIEWPORT_GPU={} matches no GPU on this seat; there is {}. \
                 Choosing as though it were unset.",
                wanted.as_deref().unwrap_or(""),
                paths
                    .iter()
                    .flatten()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            None
        }
    };

    let card = chosen
        .or_else(|| candidates.iter().find(|card| renders_for(card)).copied())
        .unwrap_or_else(|| {
            // Nothing matched. The fallback in `for_node` will draw on
            // whatever Vulkan device there is, which is right for a machine
            // with one GPU and a software renderer and wrong for nothing.
            tracing::warn!(
                "no GPU has a Vulkan device of its own; going with what the seat calls primary"
            );
            candidates[0]
        });

    // Always when there is a choice to be had, not only in passing: on a
    // machine where the wrong one was picked this line is the whole diagnosis,
    // and it names the variable that changes it.
    if candidates.len() > 1 {
        let listed: Vec<String> = candidates
            .iter()
            .filter_map(|c| c.dev_path())
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        tracing::info!(
            "{} GPUs ({}); drawing and scanning out on {card:?}{}",
            candidates.len(),
            listed.join(", "),
            if chosen.is_some() {
                " as VIEWPORT_GPU asked"
            } else {
                ". Set VIEWPORT_GPU to a device path to choose another"
            }
        );
    }

    // Same card, the node Vulkan should use — and the one clients are told to
    // allocate on, which is why a card without one is worth a word.
    let render = client_render_node(&card);

    tracing::info!("primary GPU: card {card:?}, render {render:?}");
    // Said out loud because it changes what the screen does, and a run whose
    // settings are not in its log cannot be compared with another one.
    tracing::info!(
        "scanout {}",
        if frame_flags().is_empty() {
            "off"
        } else {
            "on"
        }
    );

    let mut session = session;
    let (manager, mut renderer, gbm, drm_notifier, seat_fd) =
        open_device(&mut session, &card, &render)?;

    // `ext-background-effect-v1` is deferred until after the initial connector
    // scan below so a Vulkan→GLES fallback does not leave the global advertised
    // against a discarded Vulkan renderer.

    // Input.
    let mut libinput = smithay::reexports::input::Libinput::new_with_udev::<
        LibinputSessionInterface<LibSeatSession>,
    >(session.clone().into());
    libinput
        .udev_assign_seat(&seat)
        .map_err(|_| anyhow!("could not assign seat {seat} to libinput"))?;
    let input_backend = LibinputInputBackend::new(libinput.clone());

    event_loop
        .handle()
        .insert_source(input_backend, move |event, _, state| {
            match &event {
                InputEvent::DeviceAdded { device } => state.libinput_device_added(device.clone()),
                InputEvent::DeviceRemoved { device } => state.libinput_device_removed(device),
                // The device a `device:` binding matches against. Recorded
                // here, where the event still carries its libinput device,
                // before the seat's keyboard filter — which has no device of
                // its own — runs the binding matchers.
                InputEvent::Keyboard { event, .. } => {
                    state.current_input_device = Some(event.device().name().into_owned());
                }
                InputEvent::PointerButton { event, .. } => {
                    state.current_input_device = Some(event.device().name().into_owned());
                }
                InputEvent::PointerAxis { event, .. } => {
                    state.current_input_device = Some(event.device().name().into_owned());
                }
                _ => {}
            }
            state.process_local_input_event(event);
            // Clear immediately after dispatch so subsequent virtual-keyboard,
            // libei, or IPC-injected input does not inherit the last physical
            // device name.
            state.current_input_device = None;
        })
        .map_err(|e| anyhow!("inserting the libinput source: {e}"))?;

    // VBlank: the frame is done, so the next one may start.
    let primary_vblank = event_loop
        .handle()
        .insert_source(drm_notifier, move |event, metadata, state| match event {
            DrmEvent::VBlank(crtc) => state.on_vblank(OutputId { device: 0, crtc }, metadata),
            DrmEvent::Error(error) => {
                tracing::error!("drm: {error}");
                // The driver telling us something went wrong on the device is
                // exactly what a GPU reset looks like from here, and the flip
                // that was outstanding when it happened is not coming back.
                state.note_gpu_error(0);
            }
        })
        .map_err(|e| anyhow!("inserting the drm source: {e}"))?;

    // Session: the VT was switched away from or back to.
    //
    // libinput has to be told, and not only DRM. logind revokes the evdev fds
    // along with the card's on a VT switch, and a context that was never
    // suspended does not reopen them when the session comes back: every device
    // stays dead, which is a desktop that draws but takes no key or click —
    // including the keybinds that would switch away again or quit.
    event_loop
        .handle()
        .insert_source(notifier, move |event, _, state| match event {
            SessionEvent::PauseSession => {
                libinput.suspend();
                state.on_session_paused();
            }
            SessionEvent::ActivateSession => {
                // A resume that fails is a session with no input at all, so it
                // is worth a line naming it; there is nothing to fall back to.
                if let Err(e) = libinput.resume() {
                    tracing::error!("resuming libinput: {e:?}");
                }
                state.on_session_resumed();
            }
        })
        .map_err(|e| anyhow!("inserting the session source: {e}"))?;

    // Connector hotplug, and whole-device hotplug.
    //
    // A GPU appearing and disappearing mid-session is not only someone pulling
    // a card out of an eGPU dock. It is what a driver does when a reset does not
    // take: amdgpu falls back to a bus reset, which unregisters the DRM device
    // and registers it again, and from here that is indistinguishable from an
    // unplug followed by a plug. Ignoring the pair, which is what this did, left
    // a compositor polling a revoked fd with every monitor on that card dark for
    // the rest of the session.
    let udev = UdevBackend::new(&seat).map_err(|e| anyhow!("udev: {e}"))?;
    event_loop
        .handle()
        .insert_source(udev, move |event, _, state| match event {
            UdevEvent::Changed { device_id } => {
                if DrmNode::from_dev_id(device_id).is_ok() {
                    let active = state.udev.as_ref().is_none_or(|udev| udev.active);
                    if changed_needs_rescan(active) {
                        // The fds are revoked while switched away; programming
                        // a mode on them fails. Remember to replay the scan
                        // and config when the session comes back.
                        if let Some(udev) = state.udev.as_mut() {
                            udev.pending_rescan = true;
                        }
                    } else {
                        state.on_connectors_changed();
                        // A monitor that comes back is a new output as far as
                        // the scan is concerned: mapped to the right of
                        // everything else, in connector-enumeration order,
                        // turned the way it left the factory. The arrangement
                        // it had, and then the config file, put it back.
                        state.restore_output_layout();
                        state.apply_output_config();
                    }
                }
            }
            UdevEvent::Added { device_id, path } => state.on_gpu_added(device_id, &path),
            UdevEvent::Removed { device_id } => state.on_gpu_removed(device_id),
        })
        .map_err(|e| anyhow!("inserting the udev source: {e}"))?;

    // The ping the shell uses to wake the loop, so a posted message is acted
    // on now rather than whenever unrelated input next arrives.
    #[cfg(feature = "wpe")]
    {
        let (ping, source) = smithay::reexports::calloop::ping::make_ping()
            .map_err(|e| anyhow!("creating the shell ping: {e}"))?;
        event_loop
            .handle()
            .insert_source(source, |_, _, state| {
                // Counted: this is the shell waking the compositor, and it is
                // one of the few sources that could plausibly fire thousands
                // of times a second.
                if let Some(log) = state.udev.as_mut().and_then(|u| u.frame_log.as_mut()) {
                    log.shell_pings += 1;
                }
                state.drain_shell()
            })
            .map_err(|e| anyhow!("inserting the shell ping: {e}"))?;
        state.shell_ping = Some(ping);
    }

    let lease_state = lease_state_for(&state.display_handle, &card);

    state.udev = Some(Udev {
        leases: Vec::new(),
        session,
        // The GPU chosen above is device 0: what the shell allocates on, what
        // clients are told about, and on a single-GPU machine the only one.
        // Secondary GPUs are opened below, once this exists to hang them off.
        devices: vec![Device {
            node: card,
            render_node: render,
            feedback: device_feedback(&render, &mut renderer),
            renderer,
            gbm,
            manager,
            seat_fd: Some(seat_fd),
            surfaces: HashMap::new(),
            online: true,
            bus: crate::recovery::bus_id(&card),
            vblank: Some(primary_vblank),
            recovery: crate::recovery::Step::Healthy,
            errors: 0,
            attempts: 0,
            offline_since: None,
            stepped_at: None,
            settle: 0,
            lease_state,
            lease_offered: std::collections::HashSet::new(),
        }],
        input_devices: Vec::new(),
        blanked: false,
        active: true,
        pending_rescan: false,
        syncobj_node: None,
        frame_log: FrameLog::from_env(),
        last_vblank_by_output: HashMap::new(),
        committed_since_flip: false,
        first_commit_at: None,
        dmabuf_global: None,
        cross_gpu_reported: Default::default(),
        cross_gpu_copies: Default::default(),
        pending_adds: Vec::new(),
    });
    if state
        .udev
        .as_ref()
        .is_some_and(|udev| udev.frame_log.is_some())
    {
        tracing::info!("VIEWPORT_FRAME_LOG is set: reporting frame pacing once a second");
    }

    // Every other GPU on the seat.
    //
    // Each gets its own renderer and its own output manager, and drives the
    // connectors wired to it. That is what makes a monitor on the second card
    // light up at all — before this the compositor opened one device and the
    // rest of the machine's outputs did not exist as far as it was concerned.
    //
    // Rendering happens on the GPU that scans out, rather than drawing
    // everything on the primary and copying across: a buffer is only cheap on
    // the device that allocated it. The cost is that a client buffer allocated
    // on the primary has to be importable by the secondary — see
    // [`crate::multigpu`] for what is done about that and what happens when it
    // cannot be: the surface does not appear on that screen rather than the
    // session failing.
    //
    // A GPU that cannot be opened is skipped with a warning. One card failing
    // is a monitor that stays dark; refusing to start is every monitor dark.
    // The failure is queued for the watchdog's backoff so a card whose driver
    // was still binding can come up later instead of staying dark for good.
    let mut retry_pending = false;
    for other in candidates.iter().filter(|c| **c != card) {
        let other_render = client_render_node(other);
        // Before the borrow below, which takes all of `state`: this card's
        // lease global needs the display handle, and its own node.
        let other_lease = lease_state_for(&state.display_handle, other);

        let Some(udev) = state.udev.as_mut() else {
            break;
        };
        match open_device(&mut udev.session, other, &other_render) {
            Ok((manager, mut renderer, gbm, notifier, seat_fd)) => {
                let index = udev.devices.len();
                udev.devices.push(Device {
                    node: *other,
                    render_node: other_render,
                    feedback: device_feedback(&other_render, &mut renderer),
                    renderer,
                    gbm,
                    manager,
                    seat_fd: Some(seat_fd),
                    surfaces: HashMap::new(),
                    online: true,
                    bus: crate::recovery::bus_id(other),
                    vblank: None,
                    recovery: crate::recovery::Step::Healthy,
                    errors: 0,
                    attempts: 0,
                    offline_since: None,
                    stepped_at: None,
                    settle: 0,
                    lease_state: other_lease,
                    lease_offered: std::collections::HashSet::new(),
                });
                tracing::info!("gpu {index}: {other:?} also driving outputs");

                // Its vblanks carry its own index, because a crtc handle only
                // means something on the device that issued it.
                match event_loop.handle().insert_source(
                    notifier,
                    move |event, metadata, state: &mut ViewportState| match event {
                        DrmEvent::VBlank(crtc) => state.on_vblank(
                            OutputId {
                                device: index,
                                crtc,
                            },
                            metadata,
                        ),
                        DrmEvent::Error(e) => {
                            tracing::error!("drm error on gpu {index}: {e}");
                            state.note_gpu_error(index);
                        }
                    },
                ) {
                    Ok(token) => udev.devices[index].vblank = Some(token),
                    Err(e) => tracing::warn!(
                        "gpu {index}: no vblank source ({e}); its outputs will not draw"
                    ),
                }
            }
            Err(e) => {
                tracing::warn!("{other:?} could not be opened ({e:#}); its outputs stay dark");
                let now = std::time::Instant::now();
                let position = crate::recovery::pending_add_position(
                    &udev.pending_adds,
                    other.dev_id(),
                    |pending: &PendingAdd| pending.card.dev_id(),
                );
                match position {
                    Some(position) => {
                        let pending = &mut udev.pending_adds[position];
                        pending.attempts = pending.attempts.saturating_add(1);
                        pending.tried_at = now;
                    }
                    None => udev.pending_adds.push(PendingAdd {
                        card: *other,
                        attempts: 1,
                        tried_at: now,
                    }),
                }
                retry_pending = true;
            }
        }
    }
    if retry_pending {
        // Drain this on the watchdog's backoff, the same as a card that
        // arrived mid-session and would not open yet.
        state.watch_gpus();
    }

    if let Some(udev) = state.udev.as_ref() {
        if udev.devices.len() > 1 {
            let summary: Vec<String> = udev
                .devices
                .iter()
                .enumerate()
                .map(|(i, gpu)| {
                    format!(
                        "{i}: {} (render {})",
                        gpu.node
                            .dev_path()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|| format!("{:?}", gpu.node)),
                        gpu.render_node
                            .dev_path()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_else(|| format!("{:?}", gpu.render_node)),
                    )
                })
                .collect();
            tracing::info!(
                "driving {} GPUs — {}",
                udev.devices.len(),
                summary.join(", ")
            );
        }
    }

    // Claim DRM master before anything is committed.
    //
    // The session is already active when the compositor starts on a TTY, so
    // no ActivateSession event ever arrives and nothing else would take it.
    // Without this the initial modeset appears to work and every page flip
    // afterwards fails with EPERM — which presents as a screen that stops
    // updating rather than as anything anyone would connect to permissions.
    //
    // Claimed on every GPU, not only the first. The reason above applies to
    // each of them — a secondary card is opened the same way and its session
    // is active the same way — so claiming it for one left every other card's
    // page flips failing with EPERM. That is the same "screen that stops
    // updating" this exists to prevent, on the monitors this compositor grew
    // multi-GPU support in order to light up at all.
    if let Some(udev) = state.udev.as_mut() {
        for index in 0..udev.devices.len() {
            if let Err(e) = udev.devices[index].manager.lock().activate(false) {
                tracing::error!("could not claim drm master on gpu {index}: {e}");
            } else {
                tracing::info!("gpu {index}: drm master claimed");
            }
        }
    }

    // Bring up outputs before advertising dmabuf formats, capture formats, or
    // `ext-background-effect-v1`: `scan_device` may fall back from Vulkan to
    // OpenGL ES if every connector fails to initialise on Vulkan.
    state.on_connectors_changed();

    // Now that each GPU's final renderer is known, clients can be told which
    // formats they may allocate — and on which GPU.
    //
    // The default tranche names one device, because that is all the protocol's
    // default is: a client with no surface yet has nowhere to be shown, so
    // there is no per-output answer to give it. The primary is that device.
    //
    // Which *formats* it carries is the choice `cross_gpu` makes. See
    // [`crate::multigpu::CrossGpu`]: by default the primary's own, so no
    // modifier is given up on the machine where windows stay where they were
    // opened; under `"portable"` only what every card can import, for the desk
    // where they do not and for the client that ignores the per-surface
    // feedback that would otherwise have told it to reallocate.
    state.sync_primary_background_effects();
    state.update_udev_dmabuf_feedback();

    // Now that the outputs exist, the config file can say what they should be.
    // The restore is what notes down where they started, so a later unplug has
    // something to come back to even on a system whose config names no
    // positions at all.
    state.restore_output_layout();
    state.apply_output_config();
    if state.adaptive_sync {
        state.set_adaptive_sync(true);
    }

    // What a capture client may allocate on: the render node, not the card.
    // Allocation happens there, and it is the node a client may open without
    // being the session's master.
    state.update_capture_gpu();

    // Explicit synchronisation, if this GPU can do it.
    //
    // Without it a client hands over a buffer and the compositor has to guess
    // when the GPU has finished writing it, which the kernel does through
    // implicit fences on the buffer itself. Vulkan clients have no implicit
    // fence to attach, and nvidia's driver has never had them at all — this is
    // the protocol that replaces the guess with the client saying so.
    //
    // Only advertised where the driver supports the eventfd form: the protocol
    // has no way to say "actually, no", so a global on a device that cannot do
    // it is a client waiting for a signal that never arrives.
    {
        let import = state.udev.as_ref().and_then(|udev| {
            if udev.devices.is_empty() {
                return None;
            }
            let primary = udev.primary();
            Some((
                primary.render_node,
                primary.manager.device().device_fd().clone(),
            ))
        });
        if let Some((node, import_device)) = import {
            let supported = smithay::wayland::drm_syncobj::supports_syncobj_eventfd(&import_device);
            if supported {
                state.syncobj_state = Some(smithay::wayland::drm_syncobj::DrmSyncobjState::new::<
                    ViewportState,
                >(&state.display_handle, import_device));
                tracing::info!("explicit sync is available on this gpu");
            } else {
                tracing::info!("this gpu has no syncobj eventfd; implicit sync only");
            }
            if let Some(udev) = state.udev.as_mut() {
                udev.syncobj_node = Some(node);
            }
        }
    }

    #[cfg(feature = "wpe")]
    // Sizes, maps and focuses the view itself — WebKit paints nothing into an
    // unmapped view of no size.
    if state.shell_backend == crate::shell_backend::ShellBackend::Wpe {
        state.start_shell(&card, &render)?;
    }
    // The out-of-process shell needs none of this device: it allocates against
    // whatever GPU it opens for itself and hands the buffer over as a client.
    state.start_shell_process();
    // And the wallpaper terminal, if one was asked for. Beside the shell
    // because it needs the same thing the shell does: outputs, so it can be
    // told how big the desktop is.
    state.start_background_process();

    Ok(())
}

/// The `wp-drm-lease-v1` global for one card.
///
/// One per card, not one per session. The global carries the DRM node a client
/// should open in order to drive what it leases, and the connector, CRTC and
/// plane handles that travel through it only mean anything on the device that
/// issued them — so a second card needs a second global, with its own node, or
/// its non-desktop connectors cannot be offered at all.
///
/// Non-fatal if it cannot be made: that card leases nothing and everything
/// else about it works. Refusing to start over a headset nobody has plugged in
/// would be the wrong trade on every machine.
pub fn lease_state_for(
    display: &smithay::reexports::wayland_server::DisplayHandle,
    card: &DrmNode,
) -> Option<smithay::wayland::drm_lease::DrmLeaseState> {
    match smithay::wayland::drm_lease::DrmLeaseState::new::<ViewportState>(display, card) {
        Ok(state) => Some(state),
        Err(e) => {
            tracing::warn!("no drm-lease global on {card:?}: {e}");
            None
        }
    }
}

/// Open the DRM device and build everything that hangs off it.
///
/// The session's own fd is handed back with the rest: the session releases a
/// device by the number it was given, so something has to keep that number
/// alive until the device goes. Dropping the only copy left the session's map
/// entry behind, and logind's reference with it.
pub fn open_device(
    session: &mut LibSeatSession,
    card: &DrmNode,
    render: &DrmNode,
) -> Result<(
    Manager,
    Gpu,
    GbmDevice<DrmDeviceFd>,
    smithay::backend::drm::DrmDeviceNotifier,
    std::os::unix::io::OwnedFd,
)> {
    let path = card
        .dev_path()
        .ok_or_else(|| anyhow!("{card:?} has no device path"))?;

    // Through the session rather than open(2): that is what makes this work
    // without being root, and what lets the fd be revoked on VT switch.
    let seat_fd = session
        .open(
            &path,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
        )
        .map_err(|e| anyhow!("opening {}: {e}", path.display()))?;

    // The device holds a dup, so the session's fd stays ours to hand back and
    // to release. The dup is the same open file description, so every DRM
    // operation is unchanged.
    let dup = match seat_fd.try_clone() {
        Ok(dup) => dup,
        Err(e) => {
            let _ = session.close(seat_fd);
            return Err(anyhow!("duplicating {}: {e}", path.display()));
        }
    };
    let fd = DrmDeviceFd::new(DeviceFd::from(dup));

    let built = (|| -> Result<(
        Manager,
        Gpu,
        GbmDevice<DrmDeviceFd>,
        smithay::backend::drm::DrmDeviceNotifier,
    )> {
        // Atomic modesetting. The legacy path cannot express a commit that
        // changes several planes at once, which is the whole point of using
        // DrmCompositor.
        let (drm, notifier) = DrmDevice::new(fd.clone(), true).context("creating the drm device")?;
        let gbm = GbmDevice::new(fd).context("creating the gbm device")?;

        let renderer = build_renderer(&gbm, render)?;
        let render_formats = renderer.dmabuf_formats();

        // SCANOUT as well as RENDERING: these buffers go to the display
        // controller, and a buffer allocated without it may not be scannable.
        let allocator = GbmAllocator::new(
            gbm.clone(),
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
        );

        // The exporter turns a rendered buffer into a DRM framebuffer handle.
        // It takes the node so it can tell a buffer allocated here from one
        // imported from another GPU.
        let exporter = GbmFramebufferExporter::new(gbm.clone(), (*render).into());
        let gbm_kept = gbm.clone();

        let manager = DrmOutputManager::new(
            drm,
            allocator,
            exporter,
            Some(gbm),
            scanout_formats().iter().copied(),
            render_formats,
        );

        Ok((manager, renderer, gbm_kept, notifier))
    })();

    match built {
        Ok((manager, renderer, gbm_kept, notifier)) => {
            Ok((manager, renderer, gbm_kept, notifier, seat_fd))
        }
        Err(e) => {
            // The session still holds this device; release it before the fd
            // that names it goes away.
            if let Err(close) = session.close(seat_fd) {
                tracing::warn!("could not release the drm device after a failed open: {close}");
            }
            Err(e)
        }
    }
}

impl ViewportState {
    /// Walk the connectors and bring up anything newly connected.
    /// Re-scan every GPU's connectors.
    ///
    /// Each device is scanned on its own: a connector belongs to the card it is
    /// wired to, and so does the CRTC that will drive it. Nothing is shared
    /// between them except the layout the outputs end up in.
    pub fn on_connectors_changed(&mut self) {
        let count = self
            .udev
            .as_ref()
            .map(|udev| udev.devices.len())
            .unwrap_or(0);
        for index in 0..count {
            self.scan_device(index);
        }
    }

    /// Publish or withdraw `ext-background-effect-v1` to match device 0's
    /// current renderer.
    ///
    /// Vulkan has a blur pipeline built in; GLES has to compile the shader and
    /// support framebuffer blits. If a Vulkan→GLES fallback runs after the
    /// global was already published and the GLES renderer cannot blur, the
    /// global is removed rather than left falsely advertised.
    fn sync_primary_background_effects(&mut self) {
        let Some(mut udev) = self.udev.take() else {
            return;
        };
        if !udev.devices.is_empty() {
            let primary = udev.primary_mut();
            match &mut primary.renderer {
                Gpu::Vulkan(_) => self.advertise_background_effects_vulkan(),
                Gpu::Gles(gles) => {
                    if let Err(e) = self.advertise_background_effects(gles) {
                        tracing::warn!("{e:#}");
                        if let Some(bg) = self.background_effect_state.take() {
                            self.display_handle.remove_global::<Self>(bg.global());
                        }
                    }
                }
                Gpu::Placeholder => {}
            }
        }
        self.udev = Some(udev);
    }

    /// Publish the DRM backend's `zwp_linux_dmabuf_v1` global, or update its
    /// default feedback in place if it was already created.
    fn update_udev_dmabuf_feedback(&mut self) {
        let policy = cross_gpu_policy();
        let Some((render, per_device)) = self.udev.as_ref().and_then(|udev| {
            if udev.devices.is_empty() {
                return None;
            }
            let render = udev.primary().render_node;
            let per_device: Vec<Vec<smithay::backend::allocator::Format>> = udev
                .devices
                .iter()
                .filter(|device| device.online)
                .map(|device| device.renderer.dmabuf_formats().iter().copied().collect())
                .collect();
            Some((render, per_device))
        }) else {
            return;
        };
        let formats = crate::multigpu::default_formats(policy, &per_device);
        // Only when it changed anything, and only when there was a choice: on
        // a single-GPU machine the intersection is the primary's own list and
        // saying so would be noise in every log on the only path anyone runs.
        if per_device.len() > 1 {
            let primary = per_device.first().map(Vec::len).unwrap_or(0);
            tracing::info!(
                "cross_gpu={policy:?}: advertising {} of the primary's {primary} \
                 format/modifier pairs across {} cards",
                formats.len(),
                per_device.len(),
            );
            if policy == crate::multigpu::CrossGpu::Portable && formats.len() == primary {
                tracing::warn!(
                    "cross_gpu=\"portable\" narrowed nothing — either the cards share \
                     everything, or one of them imports nothing and the intersection was \
                     empty and fell back. Check the per-card format counts above this line."
                );
            }
        }
        if formats.is_empty() {
            tracing::warn!("the renderer imports no dmabuf format; not advertising linux-dmabuf");
            return;
        }
        let count = formats.len();
        let Some(table) = crate::handlers::dmabuf::Table::for_device(render.dev_id(), &formats)
        else {
            return;
        };
        let feedback = match table.build() {
            Ok(feedback) => feedback,
            Err(e) => {
                tracing::error!("could not build dmabuf feedback: {e}");
                return;
            }
        };
        let existing = self.udev.as_ref().and_then(|udev| udev.dmabuf_global);
        if let Some(global) = existing {
            self.dmabuf_state.set_default_feedback(&global, &feedback);
            tracing::info!(
                "linux-dmabuf: updated default feedback to {count} format/modifier pair(s)"
            );
        } else {
            let global = self
                .dmabuf_state
                .create_global_with_default_feedback::<Self>(&self.display_handle, &feedback);
            if let Some(udev) = self.udev.as_mut() {
                udev.dmabuf_global = Some(global);
            }
            tracing::info!("linux-dmabuf: {count} format/modifier pair(s)");
        }
    }

    /// Refresh the render node and colour-only format list capture clients may
    /// allocate against.
    fn update_capture_gpu(&mut self) {
        // Colour only. A capture buffer is copied *into*, and the importable
        // set now carries the YUV formats a video decoder produces — which can
        // be sampled and not written. Offering one would let a client allocate
        // a buffer every capture then fails against.
        let Some((render, formats)) = self.udev.as_ref().map(|udev| {
            let primary = udev.primary();
            let formats: Vec<_> = primary
                .renderer
                .dmabuf_formats()
                .iter()
                .copied()
                .filter(|format| !viewport_vulkan::format::is_yuv(format.code))
                .collect();
            (primary.render_node, formats)
        }) else {
            return;
        };
        self.capture_gpu = render
            .node_with_type(NodeType::Render)
            .and_then(|node| node.ok())
            .or(Some(render))
            .map(|node| (node, formats));
    }

    /// Recompute every global bound to the primary GPU after a slot is
    /// removed or replaced: dmabuf default feedback, capture targets,
    /// background effects and drm-syncobj all name one device's render node.
    pub(crate) fn refresh_device_globals(&mut self) {
        self.update_udev_dmabuf_feedback();
        self.update_capture_gpu();
        self.sync_primary_background_effects();
        self.refresh_syncobj_state();
    }

    /// Rebuild `syncobj_state` when the primary GPU's render node changed,
    /// or drop it if the new primary cannot do syncobj eventfds.
    fn refresh_syncobj_state(&mut self) {
        let Some((node, import_device, changed)) = self.udev.as_ref().and_then(|udev| {
            if udev.devices.is_empty() {
                return None;
            }
            let primary = udev.primary();
            let node = primary.render_node;
            let changed = udev.syncobj_node != Some(node);
            Some((node, primary.manager.device().device_fd().clone(), changed))
        }) else {
            return;
        };
        if !changed {
            return;
        }
        let supported = smithay::wayland::drm_syncobj::supports_syncobj_eventfd(&import_device);
        self.syncobj_state = if supported {
            Some(smithay::wayland::drm_syncobj::DrmSyncobjState::new::<
                ViewportState,
            >(&self.display_handle, import_device))
        } else {
            None
        };
        if let Some(udev) = self.udev.as_mut() {
            udev.syncobj_node = Some(node);
        }
        if supported {
            tracing::info!("explicit sync rebuilt for the new primary gpu");
        } else {
            tracing::info!("new primary gpu has no syncobj eventfd; implicit sync only");
        }
    }

    /// One GPU's connectors.
    fn scan_device(&mut self, index: usize) {
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        if !udev.active {
            // The fds are revoked while switched away; asking the device
            // anything here fails and the answer would be stale by the time we
            // came back anyway. Remember to rescan on resume.
            udev.pending_rescan = true;
            return;
        }
        if index >= udev.devices.len() {
            return;
        }
        if !udev.devices[index].online {
            // The card is gone. Every ioctl below would answer ENODEV, and the
            // slot exists only so the index stays put until it comes back.
            return;
        }

        // Outputs brought up by this pass, so the first frame can be kicked
        // once the borrow on `udev` is released.
        let mut started: Vec<OutputId> = Vec::new();

        let device = udev.devices[index].manager.device();
        let Ok(resources) = device.resource_handles() else {
            tracing::error!("could not read drm resources");
            return;
        };

        let mut connectors: Vec<connector::Info> = resources
            .connectors()
            .iter()
            .filter_map(|handle| device.get_connector(*handle, true).ok())
            .filter(|info| info.state() == connector::State::Connected)
            .collect();
        // Stable sort by interface name and id, so outputs are placed left to
        // right in a deterministic order regardless of the kernel's enumeration.
        // A DisplayPort monitor that blanked drops and reconnects, and the DRM
        // driver may report its connectors in a different order afterwards —
        // which puts the same monitors in swapped positions.
        connectors.sort_by(|a, b| {
            a.interface()
                .as_str()
                .cmp(b.interface().as_str())
                .then(a.interface_id().cmp(&b.interface_id()))
        });

        // Worked out here, while the device is borrowed for reading, because
        // offering one for lease needs the lease state — which is a mutable
        // borrow of the same `udev`.
        let leasable: std::collections::HashSet<connector::Handle> = connectors
            .iter()
            .filter(|info| non_desktop(device, info.handle()))
            .map(|info| info.handle())
            .collect();

        tracing::info!("{} connected connector(s)", connectors.len());

        // Monitors that have gone since the last scan.
        //
        // This pass only ever added. It collects the connected connectors,
        // skips the ones that already have a surface, and builds the rest —
        // so unplugging a screen left its `Surface` in place, its `Output` in
        // the space, and its `wl_output` still advertised to every client.
        //
        // What that costs: clients keep a screen in their output list that is
        // not there, the shell keeps laying windows out on it, and the render
        // loop keeps drawing frames for a connector that cannot show them. The
        // headless backend has removed outputs since it was written —
        // `output.test_remove` — and the hotplug test in control_socket.rs
        // exercises that path, which is why nothing caught this: the test is
        // headless and the bug is DRM's.
        //
        // Collected and removed here, before any CRTC is looked for: the
        // `DrmOutput` dropping is what frees the CRTC, and `ids()` reads the
        // surfaces map. Removing them later in the pass left a repurposed
        // connector unable to take the one its neighbour had just given up.
        // A surface for a connector that has since turned non-desktop is not a
        // drivable output either: drop it here so the lease offer below does
        // not coexist with a stale Surface still mapped in the desktop.
        let live: std::collections::HashSet<connector::Handle> = connectors
            .iter()
            .map(|info| info.handle())
            .filter(|handle| !leasable.contains(handle))
            .collect();
        let mut gone: Vec<GoneOutput> = Vec::new();
        {
            let surfaces = &mut udev.devices[index].surfaces;
            let dead: Vec<crtc::Handle> = surfaces
                .iter()
                .filter(|(_, surface)| !live.contains(&surface.connector))
                .map(|(crtc, _)| *crtc)
                .collect();
            for crtc in dead {
                if let Some(surface) = surfaces.remove(&crtc) {
                    gone.push(surface.output.clone());
                }
                // `surface` drops here, and with it the `DrmOutput` that was
                // holding the CRTC.
            }
        }

        // CRTCs already driving something *on this device*. Without this the
        // second monitor gets handed the first one's CRTC, and the "already in
        // use" check then drops it silently — which is exactly what happened
        // on the first two-monitor run.
        //
        // Scoped to the device, because a crtc handle is only meaningful on
        // the device that issued it — the same rule `on_vblank` is written
        // around. Taking the handles from every device and comparing them by
        // value alone means a CRTC busy on one GPU reserves whichever
        // unrelated CRTC happens to share its number on another, and a monitor
        // on the second card is refused with "no free crtc" while its own CRTCs
        // sit idle. The numbers collide readily: handles are small integers
        // handed out per device, so two cards almost always overlap.
        let mut taken: std::collections::HashSet<crtc::Handle> = udev
            .ids()
            .into_iter()
            .filter(|id| id.device == index)
            .map(|id| id.crtc)
            .collect();
        // A CRTC held by an active DRM lease has no Surface here, so it is
        // absent from `udev.ids()` above. Reserve it too: the kernel has
        // removed it from this fd's resources, so picking it for a new
        // monitor fails even when another CRTC is free.
        let card = udev.devices[index].node;
        taken.extend(
            udev.leases_on(card)
                .flat_map(|lease| lease.crtcs().copied()),
        );

        // Counted before the loop consumes them: the fallback below has to
        // tell "every connector failed" from "there were none".
        let attempted = connectors.len();
        for connector in connectors {
            // A headset says so with the `non-desktop` property, and the right
            // thing to do with one is nothing: no output, no mode set, no
            // compositing. It is offered for lease instead, and a client that
            // knows how to drive it takes the whole connector.
            if leasable.contains(&connector.handle()) {
                // Offered once per card, and never while a lease on this card
                // holds it.
                //
                // This function runs on udev Changed, on install and reopen and
                // after the driver settles, and the offer used to go out every
                // time. Not a client-visible duplicate — smithay's
                // `add_connector` returns early for a handle its lease state
                // already holds (see `drm_lease/mod.rs` in the pinned smithay)
                // — but the compositor kept no record of what it had offered
                // and so had no way to stand back from hardware somebody else
                // drives: a leased-out headset is reached past by every rescan.
                //
                // The record is per card — a connector handle is only unique
                // within the card that issued it — and lives as long as the
                // card's lease global. "Currently leased" is asked of this
                // card's live leases by handle, and of no other card's: a
                // handle is unique only on the device that issued it, so
                // walking every card's leases let a leased headset on the
                // second GPU suppress the offer of a monitor on the first that
                // merely wore the same handle number.
                let card = udev.devices[index].node;
                let leased = udev
                    .leases_on(card)
                    .flat_map(|lease| lease.connectors())
                    .any(|leased| *leased == connector.handle());
                let should_offer = {
                    let device = &udev.devices[index];
                    !device.lease_offered.contains(&connector.handle())
                        && !leased
                        && device.lease_state.is_some()
                };
                if should_offer {
                    let name = unique_connector_name(
                        &connector,
                        index,
                        self.space.outputs(),
                        udev.surfaces().map(|surface| &surface.output),
                    );
                    let device = &mut udev.devices[index];
                    // This card's lease global, not the session's: the handles
                    // being offered belong to this device and a client told to
                    // open the primary's node would find nothing behind them.
                    if let Some(lease) = device.lease_state.as_mut() {
                        tracing::info!("{name}: non-desktop, offered for lease");
                        lease.add_connector::<ViewportState>(
                            connector.handle(),
                            name.clone(),
                            format!("{name} (non-desktop)"),
                        );
                        device.lease_offered.insert(connector.handle());
                    }
                }
                continue;
            }

            // Already up, from an earlier pass — on this device. Checked
            // before computing `names_in_use` + `unique_output_name` so udev
            // `Changed` rescans on multi-GPU systems do not allocate a
            // HashSet<String> for every live connector. Scoped like the CRTC
            // set above, for the same reason: a connector handle answers for
            // one card only, and handles are small integers handed out per
            // device, so two cards almost always overlap. Comparing against
            // every GPU's surfaces made a handle collision look like "already
            // up", and the second card's monitor stayed dark with no word of
            // why.
            //
            // A multi-GPU unit test would need two DRM devices to open, which
            // no CI machine is promised; the reasoning lives here instead,
            // next to its CRTC twin.
            if has_connector(
                udev.devices[index].surfaces.values().map(|s| s.connector),
                connector.handle(),
            ) {
                continue;
            }

            // What the kernel calls this connector — and what the screen is
            // called, unless another card has already taken the name.
            //
            // Connector names are handed out per card, so an integrated
            // display controller and the discrete card beside it both have a
            // `DP-1`. Everything downstream keys on the name and assumes it
            // names one screen: the config file's per-output rules,
            // `active_output`, the saved layout, `wl_output`'s name, the
            // per-output vblank bookkeeping. See
            // [`crate::multigpu::unique_output_name`] for what the collision
            // costs and why the suffix is the card index.
            //
            // Read from every physical head, mapped or not — including the
            // ones this pass has already brought up, because the `Ok` arm
            // below maps each output before the next connector is looked at.
            //
            // Not from the space alone: a disabled output and a mirror sink
            // are unmapped from the space by design, but both keep their
            // Surface, their `wl_output` global and their name. A new output
            // that took one of those names would leave two screens answering
            // to it, and every name-keyed lookup downstream — HDR, gamma,
            // output power, output management, the shell's own map — would
            // resolve to whichever Surface it found first.
            let name = unique_connector_name(
                &connector,
                index,
                self.space.outputs(),
                udev.surfaces().map(|surface| &surface.output),
            );

            // What the configuration asks for, then what the display prefers.
            //
            // A panel's preferred mode is often not its fastest: a 240Hz
            // monitor advertises 120Hz as preferred and then runs at half its
            // rate for anyone who never says otherwise. `"mode": "2560x1440@240"`
            // or `"max_refresh": true` is how the C build was told, and this is
            // where it is honoured.
            // By name, then by `*`. A configuration that says "every screen
            // as fast as it goes" should not have to name monitors it has not
            // met, and the C build took the wildcard — so a config written for
            // it was silently doing nothing here.
            let wanted = self
                .output_config
                .get(&name)
                .or_else(|| self.output_config.get("*"));
            let chosen =
                wanted.and_then(|config| crate::config::pick_mode(connector.modes(), config));
            if let Some(mode) = chosen.as_ref() {
                tracing::info!(
                    "{name}: {}x{}@{} from the configuration",
                    mode.size().0,
                    mode.size().1,
                    mode.vrefresh()
                );
            }
            let Some(mode) = chosen
                .as_ref()
                .or_else(|| {
                    connector
                        .modes()
                        .iter()
                        .find(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
                        .or_else(|| connector.modes().first())
                })
                .copied()
            else {
                continue;
            };

            let Some(crtc) =
                free_crtc(&udev.devices[index].manager, &resources, &connector, &taken)
            else {
                // Every CRTC this connector can reach is driving something
                // else. Real on hardware with more outputs than CRTCs, and
                // worth saying rather than skipping in silence.
                tracing::warn!("{name}: no free crtc");
                continue;
            };
            taken.insert(crtc);
            let (width, height) = connector.size().unwrap_or((0, 0));
            let output = Output::new(
                name.clone(),
                PhysicalProperties {
                    size: (width as i32, height as i32).into(),
                    subpixel: Subpixel::Unknown,
                    make: "Unknown".into(),
                    model: "Unknown".into(),
                    serial_number: "Unknown".into(),
                },
            );
            // The head's `wl_output` comes from the one registry, recorded under
            // its connector name; a name that already holds one has it withdrawn
            // first, so a connector returning before its surface was dropped
            // cannot leave its old global advertised.
            crate::state::install_output_global(
                &self.display_handle,
                &mut self.output_globals,
                &output,
            );
            let output_mode = OutputMode::from(mode);
            output.change_current_state(Some(output_mode), None, None, Some((0, 0).into()));
            output.set_preferred(output_mode);
            // Every mode the connector offers, not only the one being used. A
            // client configuring monitors can only choose from what it was
            // shown, and with one mode advertised the answer is always "the
            // resolution it already had".
            for candidate in connector.modes() {
                let candidate = OutputMode::from(*candidate);
                if candidate != output_mode {
                    output.add_mode(candidate);
                }
            }

            // initialize_output lives on the locked manager: bringing a
            // connector up touches every surface on the device, because
            // adding one can force the others onto different modifiers.
            // The manager is borrowed for the whole call, so the renderer
            // cannot come out of `udev` at the same time — it is taken and put
            // back around the two arms.
            let mut renderer =
                std::mem::replace(&mut udev.devices[index].renderer, Gpu::Placeholder);
            let result = crate::with_gpu!(&mut renderer, |r| {
                udev.devices[index]
                    .manager
                    .lock()
                    .initialize_output::<_, WaylandSurfaceRenderElement<_>>(
                        crtc,
                        mode,
                        &[connector.handle()],
                        &output,
                        None,
                        r,
                        &Default::default(),
                    )
                    .map_err(|e| e.to_string())
            });
            udev.devices[index].renderer = renderer;

            match result {
                Ok(drm_output) => {
                    // Where this monitor goes.
                    //
                    // A connector that has been seen before goes back to the
                    // position it was arranged at, never to the backend's own
                    // guess. The guess is the right edge of whatever happens
                    // to be mapped at this instant, which makes a returning
                    // screen's place depend on which connector the kernel
                    // reported first — and after a DPMS wake that is the order
                    // the two links finish training in, not the order they
                    // were in. Two panels therefore came back swapped, and
                    // stayed swapped until something arranged them again.
                    // Asking the memory first removes the ordering entirely:
                    // whichever connector returns first lands in its own
                    // place.
                    //
                    // With no entry — a connector this session has never seen
                    // — the arrangement is still the right edge of everything
                    // mapped, side by side and left to right. Mapping them all
                    // at the origin instead stacks them, and the second
                    // monitor shows the first one's pixels.
                    let remembered = self
                        .output_memory
                        .get(&name)
                        .map(|saved| (saved.x, saved.y));
                    let right_edge = self
                        .space
                        .outputs()
                        .filter_map(|o| self.space.output_geometry(o))
                        .map(|geometry| geometry.loc.x.saturating_add(geometry.size.w))
                        .max()
                        .unwrap_or(0);
                    let (x, y) = appearing_position(remembered, right_edge);

                    // The format is logged because it is chosen by
                    // negotiation: the preference order says what was asked
                    // for and only the surface says what the display agreed
                    // to, and "did the ten-bit request take" has no other
                    // answer short of dumping the planes.
                    let format = drm_output.with_compositor(|c| c.format());
                    tracing::info!(
                        "{name}: {}x{} at {x},{y} ({}), {format:?}",
                        mode.size().0,
                        mode.size().1,
                        if remembered.is_some() {
                            "where it was"
                        } else {
                            "new"
                        }
                    );
                    // `map_output_at` inlined: `udev` is borrowed for the whole
                    // arm, so taking `&mut self` again here does not compile.
                    // Both halves still have to happen, or the second monitor
                    // tells clients it is at the origin like the first.
                    self.space.map_output(&output, (x, y));
                    output.change_current_state(None, None, None, Some((x, y).into()));
                    if self.active_output.is_none() {
                        self.active_output = Some(name);
                    }
                    // This output's own plane formats, for the scanout
                    // tranche. Read here because it is the only place the
                    // DrmOutput exists before it is handed over.
                    let plane_formats =
                        drm_output.with_compositor(|c| c.surface().plane_info().formats.clone());
                    let render_formats: Vec<_> =
                        crate::with_gpu!(&mut udev.devices[index].renderer, |r| {
                            smithay::backend::renderer::ImportDma::dmabuf_formats(r)
                                .iter()
                                .copied()
                                .collect()
                        });
                    let feedback = output_feedback(
                        &udev.devices[index].render_node,
                        &udev.devices[index].node,
                        &render_formats,
                        &plane_formats,
                    );

                    // Read here, where the connector is the thing being
                    // brought up, instead of in every layout snapshot: two
                    // full property enumerations per screen is affordable
                    // once per hotplug and not once per exclusive-zone
                    // change. See `Surface::hdr_capable`.
                    let hdr_capable = crate::hdr::capable(
                        udev.devices[index].manager.device(),
                        connector.handle(),
                    );
                    udev.devices[index].surfaces.insert(
                        crtc,
                        Surface {
                            output,
                            connector: connector.handle(),
                            drm_output,
                            feedback,
                            drawn: false,
                            dumped: false,
                            hdr: false,
                            hdr_capable,
                            powered: true,
                            tearing: false,
                            tearing_failures: 0,
                            refuses_tearing: false,
                            refused_under: None,
                            vrr_refused: None,
                            vrr_retry_at: None,
                            enabled: true,
                            pending: false,
                            queued_at: None,
                        },
                    );
                    if udev.blanked {
                        // The session's screens are off. A monitor arriving now
                        // — including a DisplayPort one that dropped when it
                        // went to sleep and came back as a hotplug — comes up
                        // asleep with them rather than lighting on its modeset
                        // and being the one bright panel in a dark room.
                        if let Some(surface) = udev.devices[index].surfaces.get_mut(&crtc) {
                            let name = surface.output.name();
                            if let Err(e) = surface.drm_output.with_compositor(|c| c.clear()) {
                                tracing::warn!("{name}: could not blank a new output: {e}");
                            }
                        }
                    } else {
                        // Device 0: this scan walks the primary GPU. When the
                        // other GPUs are scanned they push their own index.
                        started.push(OutputId {
                            device: index,
                            crtc,
                        });
                    }
                }
                Err(e) => {
                    // The head never came up, so the global made for it above
                    // goes with it: a connector this GPU cannot initialise —
                    // every connector on a Venus guest, and the reason the
                    // renderer swap below exists — used to leave its
                    // `wl_output` advertised for a screen that does not exist,
                    // and one more on each retry. The id is in the registry, so
                    // withdrawing it is one call.
                    crate::state::remove_output_global(
                        &self.display_handle,
                        &mut self.output_globals,
                        &name,
                    );
                    tracing::warn!("{name}: could not initialise: {e}");
                }
            }
        }

        // A Vulkan device that cannot drive this display.
        //
        // Whether it can is not knowable until an output is attempted: the
        // renderer opens, reports its formats, and only `DrmCompositor` compares
        // them against what the plane will actually take. In a guest with Venus
        // that comparison fails on every connector —
        //
        //   Virtual-1: could not initialise: Virtio-GPU Venus (...) does not
        //   support DrmFourcc(AR24) with modifier 0xffffffffffffff
        //
        // `0x00ffffffffffffff` being `DRM_FORMAT_MOD_INVALID`, the implicit
        // modifier a virtio plane advertises — and the session comes up with no
        // outputs at all, which is a black screen and a log full of warnings
        // that each name one connector.
        //
        // OpenGL on this same GPU draws that display without complaint, so it
        // is taken rather than kept. Only when every connector failed and none
        // is left: one output refusing a mode is not this, and a machine with a
        // working Vulkan renderer never reaches here.
        if udev.devices[index].surfaces.is_empty()
            && attempted > 0
            && matches!(udev.devices[index].renderer, Gpu::Vulkan(_))
        {
            match gles_renderer(&udev.devices[index].gbm) {
                Ok(gles) => {
                    tracing::warn!(
                        "no output could be initialised with Vulkan on gpu {index}; \
                         drawing with OpenGL instead"
                    );
                    let render_node = udev.devices[index].render_node;
                    let mut renderer = Gpu::Gles(Box::new(gles));
                    let feedback = device_feedback(&render_node, &mut renderer);
                    udev.devices[index].renderer = renderer;
                    udev.devices[index].feedback = feedback;
                    let dmabuf_published = udev.dmabuf_global.is_some();
                    // A fallback on a card that is now the primary must
                    // refresh the globals even when its slot is not 0.
                    let is_primary =
                        index == primary_index(udev.devices.iter().map(|d| d.online));
                    // The outputs that went away are finished here, before
                    // the restart: the recursive pass recomputes `gone` from
                    // a surface map this one has already emptied, so an
                    // output left for the normal tail would never be taken
                    // out of the space at all — a phantom monitor with a
                    // live `wl_output` global for the rest of the session.
                    self.finish_unplugged(std::mem::take(&mut gone));
                    if is_primary {
                        // On a later hotplug fallback these globals already
                        // exist, so refresh them in place. On initial startup
                        // `init` publishes them right after
                        // `on_connectors_changed()`.
                        if dmabuf_published {
                            self.update_udev_dmabuf_feedback();
                        }
                        if self.capture_gpu.is_some() {
                            self.update_capture_gpu();
                        }
                        if self.background_effect_state.is_some() {
                            self.sync_primary_background_effects();
                        }
                    }
                    // Once: the renderer is OpenGL now, so this cannot arrive
                    // back here and swap again.
                    self.scan_device(index);
                    return;
                }
                Err(e) => tracing::error!(
                    "no output works with Vulkan on gpu {index} and OpenGL                      would not start either ({e:#}); this GPU has no display"
                ),
            }
        }

        self.notify_output_layout();
        // A monitor appearing or going is exactly what an output-management
        // client is watching for.
        self.advertise_outputs();
        // A bare hotplug — a monitor plugged in with no `output.configure`
        // and no scale change anyone narrated — reaches the cursor theme
        // through no other path: `output_reshaped` preloads because a
        // reshape is what calls it, and this scan maps the output directly
        // in the space. Without this the first frame on the new head that
        // asks for a shape at its scale loads it on the render thread.
        self.preload_cursors();

        // Draw once per new output. Rendering is driven by vblank, and vblank
        // only arrives after a frame has been queued — so without this first
        // push nothing ever draws and the compositor sits on a modeset screen
        // doing nothing, which is exactly what the first run on real hardware
        // did.
        for crtc in started {
            self.render(crtc);
        }

        // And finish the ones that went away, now that `udev` is no longer
        // borrowed and the space can be reached. Their surfaces — and so their
        // CRTCs — were already dropped before the connector loop.
        //
        // Order matters against the loop above: a connector that vanished and
        // came back between two scans is not in `gone`, because `live` is read
        // from this same pass — so nothing here can remove an output the pass
        // just created.
        self.finish_unplugged(gone);

        // The shell decides layout from the output list, and one screen fewer
        // is a different layout. Without this the windows stay where they were
        // — including on the monitor that is no longer there.
        self.notify_output_layout();
        self.advertise_outputs();
    }

    /// Take a monitor that has gone out of the desktop.
    ///
    /// Its Surface — and so its CRTC — was already dropped before the
    /// connector loop, because the `DrmOutput` dropping is what frees the CRTC
    /// for a repurposed connector. What is left is everything keyed on the
    /// `Output` itself: the space the shell lays out from, the per-output
    /// state, and `active_output` if this was the screen new windows opened on.
    /// The `wl_output` global clients hold goes with it, withdrawn by
    /// `output_removed` from the one registry — this pass cannot leave a phantom
    /// monitor behind, because the id it would have to keep no longer exists to
    /// be kept in two places and forgotten in one.
    ///
    /// Called before the OpenGL renderer swap restarts a scan, too. That pass
    /// recomputes its own `gone` from the surface map this one has already
    /// emptied, so an output left to the normal tail would never be finished
    /// at all — a phantom monitor with a live `wl_output` global for the rest
    /// of the session.
    fn finish_unplugged(&mut self, gone: Vec<GoneOutput>) {
        for output in gone {
            self.space.unmap_output(&output);
            // A portal screenshot request names the head it wants, and the
            // render pass that would answer it runs only for a head that is
            // being drawn. Answered here rather than left to the housekeeping
            // tick: the tick closes them a second later, and until then the
            // application waits on a screen that is already gone. After the
            // unmap on purpose — a request that named no head is served by
            // whichever head is still first in the space.
            //
            // The other two capture queues get the same answer, for the
            // same reason: a screencopy or image-capture frame waiting on
            // this head has no render pass left to serve it, and leaving it
            // to the tick pinned the client's buffer a second longer for a
            // screen that is already gone. This is the power-off path's
            // three drops, at the moment the head leaves the space.
            self.drop_pending_screenshots_for(&output);
            self.drop_pending_copies_for(&output);
            self.drop_pending_capture_frames_for(&output);
            self.output_removed(&output.name());

            // Whatever named this screen has to stop naming it.
            //
            // `active_output` is where a new window opens and what
            // `output.layout` reports as the active one. Nothing cleared it
            // when its monitor went, and `output_for_new_view` reads it before
            // the fallback that would have picked a live output — so unplugging
            // the active screen left every later window aimed at a name with
            // nothing behind it, and every `output.layout` reporting no active
            // output at all, because the name matched none of them.
            //
            // Moved to a screen that is still here rather than cleared, so the
            // answer stays a real one. The shell overrides it the moment focus
            // moves, which is the usual case; this is only for the gap.
            if self.active_output.as_deref() == Some(output.name().as_str()) {
                self.active_output = self.space.outputs().next().map(|o| o.name());
                tracing::info!(
                    "the active output was unplugged; now {}",
                    self.active_output.as_deref().unwrap_or("(none)")
                );
            }

            tracing::info!("{}: unplugged", output.name());
        }
    }

    /// Everyone waiting to hear that this output's frame reached the screen.
    ///
    /// Walked from the elements that were actually drawn, so a surface handed
    /// straight to a plane is reported as scanned out rather than composited —
    /// which is the difference a client pacing itself by presentation cares
    /// about.
    fn presentation_feedback(
        &self,
        udev: &Udev,
        id: OutputId,
        output: &smithay::output::Output,
        states: &smithay::backend::renderer::element::RenderElementStates,
    ) -> smithay::desktop::utils::OutputPresentationFeedback {
        use smithay::desktop::utils::{
            surface_presentation_feedback_flags_from_states, surface_primary_scanout_output,
        };

        // Which screen each surface was actually drawn on, written down before
        // anything asks.
        //
        // `surface_primary_scanout_output` reads state that nothing else in
        // this compositor writes, so without this it answers `None` for every
        // surface — and a surface that is on no output is left out of the
        // feedback entirely. The result is a compositor that advertises
        // `wp_presentation` and never once says a frame was presented.
        //
        // For a client that waits on frame callbacks that is invisible. For one
        // pacing itself on presentation it is fatal, and that is every client
        // that presents through Mesa: rio committed nine frames here and was
        // told about none of them, then stopped. Measured 2026-07-30 with
        // WAYLAND_DEBUG on a frozen terminal — nine commits, zero `presented`.
        self.update_scanout_outputs(output, states);
        // The backend itself, not `self.udev`: `render` takes the latter out
        // while the renderer is borrowed, so from inside the render pass —
        // which is where every frame's feedback is taken — the field reads
        // `None` and per-output dmabuf feedback was silently never sent.
        self.send_dmabuf_feedback(udev, id, output);

        let mut feedback = smithay::desktop::utils::OutputPresentationFeedback::new(output);
        // One pass over the elements already tracked for this output, rather
        // than one `Vec<Output>` per element per presented frame just to test
        // membership.
        for window in self.space.elements_for_output(output) {
            window.take_presentation_feedback(
                &mut feedback,
                surface_primary_scanout_output,
                |surface, _| surface_presentation_feedback_flags_from_states(surface, None, states),
            );
        }
        for layer in smithay::desktop::layer_map_for_output(output).layers() {
            layer.take_presentation_feedback(
                &mut feedback,
                surface_primary_scanout_output,
                |surface, _| surface_presentation_feedback_flags_from_states(surface, None, states),
            );
        }
        for lock in self.live_lock_surfaces() {
            smithay::desktop::utils::take_presentation_feedback_surface_tree(
                lock.wl_surface(),
                &mut feedback,
                |_, _| Some(output.clone()),
                |surface, _| surface_presentation_feedback_flags_from_states(surface, None, states),
            );
        }
        // And the shell, which is in neither of those and had been getting no
        // feedback at all.
        //
        // The engines pace themselves differently and that is what made this
        // visible. WebKitGTK draws on frame callbacks, which the shell surface
        // has always been sent, and followed the panel at 120 and at 240Hz.
        // Chromium paces its compositor on presentation feedback, was told a
        // frame had been presented exactly never, and fell back to its own
        // 60Hz clock — which measured as Blink painting a fifth as often as
        // WebKit and read as the engine being slow. It was this.
        for surface in self.live_shell_pages() {
            smithay::desktop::utils::take_presentation_feedback_surface_tree(
                surface,
                &mut feedback,
                // The output outright, not `surface_primary_scanout_output`.
                //
                // That helper answers from `RenderElementStates`, which is
                // keyed by render element id — and the shell's buffer is drawn
                // as a texture element under an id of the compositor's own,
                // not as a surface element. So it looks up the shell's surface,
                // finds nothing, and concludes the surface was not scanned out;
                // every feedback the shell asked for came back `discarded`.
                // Measured with WAYLAND_DEBUG: 723 requests, 723 discarded,
                // zero presented.
                //
                // Saying the output plainly is not a shortcut around the
                // check. The shell spans the whole layout and its buffer is
                // drawn on every output, every frame, underneath everything —
                // if this output presented at all, the shell was in it.
                |_, _| Some(output.clone()),
                |surface, _| surface_presentation_feedback_flags_from_states(surface, None, states),
            );
        }
        // And the wallpaper. It is drawn as a surface tree, so unlike the shell
        // it has a real scan-out output recorded above and can be asked for it.
        for surface in self.live_wallpapers() {
            smithay::desktop::utils::take_presentation_feedback_surface_tree(
                surface,
                &mut feedback,
                surface_primary_scanout_output,
                |surface, _| surface_presentation_feedback_flags_from_states(surface, None, states),
            );
        }
        feedback
    }

    /// Tell each surface which GPU to allocate against.
    ///
    /// The `linux-dmabuf` global carries one default feedback naming the
    /// primary. That is the right answer while there is one GPU and the wrong
    /// one as soon as there are two: a window being displayed by the second
    /// card would be told to allocate for the first, and the renderer that has
    /// to import it belongs to the second. What follows is a surface that
    /// imports fine everywhere except the screen it is actually on.
    ///
    /// It matters for one GPU too. A client rendering on another device —
    /// anything under `prime-run`, or a discrete GPU on a hybrid machine —
    /// takes the main device from this feedback and allocates something that
    /// device can import. Getting it right is the difference between a
    /// zero-copy buffer and a rejected one the client has to allocate again.
    ///
    /// Sent per frame, from the same place the scan-out output is recorded,
    /// because `send_dmabuf_feedback` only tells a surface whose primary
    /// scan-out output is this one — which is state written immediately above.
    ///
    /// The `Udev` comes in as an argument rather than being read off `self`,
    /// because the only caller runs inside the render pass, where `render` has
    /// taken `self.udev` out to lend the renderer: reading the field there
    /// found `None` every time, and this never sent anything.
    fn send_dmabuf_feedback(&self, udev: &Udev, id: OutputId, output: &smithay::output::Output) {
        use smithay::desktop::utils::surface_primary_scanout_output;

        // This output's own feedback where there is one, because only that
        // carries the scanout tranche — which formats could reach this
        // monitor's plane rather than being composited. The device's is the
        // fallback: right about which GPU to allocate against, silent about
        // scanout.
        let Some(feedback) = udev
            .surface(id)
            .and_then(|surface| surface.feedback.as_ref())
            .or_else(|| {
                udev.devices
                    .get(id.device)
                    .and_then(|device| device.feedback.as_ref())
            })
        else {
            return;
        };

        // As in `presentation_feedback`: the elements on this output, in one
        // pass, with no per-window `Vec<Output>`.
        for window in self.space.elements_for_output(output) {
            window.send_dmabuf_feedback(output, surface_primary_scanout_output, |_, _| feedback);
        }
        for layer in smithay::desktop::layer_map_for_output(output).layers() {
            layer.send_dmabuf_feedback(output, surface_primary_scanout_output, |_, _| feedback);
        }
        // And the wallpaper, which allocates against a GPU like any other
        // client and was being told nothing about which one.
        for surface in self.live_wallpapers() {
            smithay::desktop::utils::send_dmabuf_feedback_surface_tree(
                surface,
                output,
                surface_primary_scanout_output,
                |_, _| feedback,
            );
        }
    }

    /// Record which output each surface was drawn on for this frame.
    ///
    /// Smithay keeps this per surface and offers it back through
    /// `surface_primary_scanout_output`, which presentation feedback, dmabuf
    /// feedback and frame-callback throttling all ask. Nothing wrote it, so all
    /// three were working from `None`.
    ///
    /// The comparison is Smithay's default: of the outputs a surface is on, the
    /// one showing the most of it wins, and a surface put straight on a plane
    /// beats a composited one. That is the answer a client pacing itself wants
    /// — "where is this actually being shown" — rather than "where might it be".
    fn update_scanout_outputs(
        &self,
        output: &smithay::output::Output,
        states: &smithay::backend::renderer::element::RenderElementStates,
    ) {
        use smithay::backend::renderer::element::default_primary_scanout_output_compare;
        use smithay::desktop::utils::update_surface_primary_scanout_output;

        // This output's own windows, not the whole desktop. `presentation_feedback`
        // made the same change for the same reason: walking `space.elements()`
        // touches every window on every screen — surface trees locked and all
        // — once per output per submitted frame, for surfaces that cannot be
        // in this frame's states at all. A window spanning both screens is in
        // both outputs' lists, so its scanout record is still kept from
        // whichever screen draws it.
        for window in self.space.elements_for_output(output) {
            window.with_surfaces(|surface, surface_states| {
                update_surface_primary_scanout_output(
                    surface,
                    output,
                    surface_states,
                    None,
                    states,
                    default_primary_scanout_output_compare,
                );
            });
        }
        for layer in smithay::desktop::layer_map_for_output(output).layers() {
            layer.with_surfaces(|surface, surface_states| {
                update_surface_primary_scanout_output(
                    surface,
                    output,
                    surface_states,
                    None,
                    states,
                    default_primary_scanout_output_compare,
                );
            });
        }
        // The shell, for the same reason its feedback is taken above: a
        // surface with no primary scanout output recorded is dropped from the
        // feedback entirely, so this has to happen or that does nothing.
        for shell in self.live_shell_pages() {
            smithay::wayland::compositor::with_surface_tree_downward(
                shell,
                (),
                |_, _, _| smithay::wayland::compositor::TraversalAction::DoChildren(()),
                |surface, surface_states, _| {
                    update_surface_primary_scanout_output(
                        surface,
                        output,
                        surface_states,
                        None,
                        states,
                        default_primary_scanout_output_compare,
                    );
                },
                |_, _, _| true,
            );
        }
        // And the wallpaper, which is drawn under all of it as a surface tree
        // of its own — in the space, in no layer map, so neither walk above
        // reaches it. A background terminal pacing on presentation was told
        // about no frame at all and stopped after the first.
        for surface in self.live_wallpapers() {
            smithay::desktop::utils::with_surfaces_surface_tree(
                surface,
                |surface, surface_states| {
                    update_surface_primary_scanout_output(
                        surface,
                        output,
                        surface_states,
                        None,
                        states,
                        default_primary_scanout_output_compare,
                    );
                },
            );
        }
        for lock in self.live_lock_surfaces() {
            smithay::desktop::utils::with_surfaces_surface_tree(
                lock.wl_surface(),
                |surface, surface_states| {
                    update_surface_primary_scanout_output(
                        surface,
                        output,
                        surface_states,
                        None,
                        states,
                        default_primary_scanout_output_compare,
                    );
                },
            );
        }
    }

    /// A frame finished scanning out, so the next one may be drawn.
    pub fn on_vblank(
        &mut self,
        id: OutputId,
        metadata: &mut Option<smithay::backend::drm::DrmEventMetadata>,
    ) {
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        // By device as well as crtc: a handle is only unique within the GPU
        // that issued it, so a vblank from the second would otherwise land on
        // an output of the first.
        let Some(surface) = udev.surface_mut(id) else {
            return;
        };
        // The flip happened, so this output may be drawn into again.
        surface.pending = false;
        // And the clock on it stops. A flip that reached the screen is the one
        // piece of evidence that this GPU is answering, which is what puts it
        // back at the top of the recovery ladder below.
        surface.queued_at = None;
        let vblank_refresh = surface
            .output
            .current_mode()
            .map(|mode| std::time::Duration::from_secs_f64(1_000.0 / mode.refresh.max(1) as f64))
            .unwrap_or_default();
        // The chain is alive; the things that defer to a vblank can stay out
        // of the way. One read of the clock, and the stamp keyed by
        // `OutputId`: a name here cost a `String` and a string hash per
        // vblank, and named a head rather than identifying one.
        let now = std::time::Instant::now();
        // This screen alone, which is what the barrier tick and the frame
        // clock both ask. See `last_vblank_by_output`.
        udev.last_vblank_by_output.insert(id, now);
        // Whatever had committed has now been shown. An empty pass after this
        // point is a still desk until a client paints again.
        udev.committed_since_flip = false;

        // Between the two `surface_mut` calls on purpose: that borrow holds
        // all of `udev`, and the counters live in `udev` too. The surface is
        // taken again below rather than held across this.
        if let Some(log) = udev.frame_log.as_mut() {
            let now = std::time::Instant::now();
            log.vblanks += 1;
            if let Some(previous) = log.last_vblank.replace(now) {
                let gap = now.duration_since(previous);
                if gap > log.worst_gap {
                    log.worst_gap = gap;
                }
                // A gap of more than one and a half periods means a whole
                // frame period went by with nothing on it.
                if !vblank_refresh.is_zero() && gap > vblank_refresh.mul_f64(1.5) {
                    log.stalls += 1;
                }
            }
            log.report_if_due(vblank_refresh);
        }
        let Some(surface) = udev.surface_mut(id) else {
            return;
        };
        // A held attempt cannot outlive a frame. If its timer were ever lost —
        // dropped loop source, torn-down output — the flag alone would stop
        // this screen from ever drawing again, so the vblank clears it. An
        // extra timer that finds nothing to do is the harmless failure.
        // A vblank is the start of a new frame period, so the render this
        // vblank drives is never a repeat of the last one and must not be
        // held back. Throttling it costs the whole refresh — the flip misses
        // its window and the screen runs at half rate, which is a video that
        // judders rather than a compositor that idles.
        let refresh = surface
            .output
            .current_mode()
            .map(|mode| {
                // `refresh` is millihertz, so the period in seconds is
                // 1000/refresh. Dividing by a further thousand told every
                // client the screen ran at 240,000Hz, and a browser pacing
                // video on presentation feedback answered that by giving up
                // and falling back to a slow timer — a video at five frames a
                // second on a 240Hz panel, whenever nothing else was waking
                // the compositor.
                std::time::Duration::from_secs_f64(1_000.0 / mode.refresh.max(1) as f64)
            })
            .unwrap_or_else(|| std::time::Duration::from_millis(16));
        match surface.drm_output.frame_submitted() {
            // The frame is on the screen, and this is the moment the clients
            // that asked were waiting for. A compositor that advertises
            // wp_presentation and never answers leaves anything pacing itself
            // by presentation — a browser, most visibly — with no idea when
            // its last frame landed.
            Ok(Some(Some(mut feedback))) => {
                // The DRM metadata's own clock, not a late software read, and
                // not an oversight this time either — but for the opposite
                // reason.
                //
                // A CLOCK_MONOTONIC read *here* runs late by a varying amount:
                // the event has been queued, delivered and dispatched before
                // this line runs. It was also sent with `HwClock` set, which
                // claims the number came from the display — a provenance it
                // does not have, and clients schedule from what that flag
                // promises.
                //
                // Feeding the metadata through was tried once and abandoned,
                // but the measurement carried the same lie inside it: the
                // hardware time went out flagged `Vsync | HwClock |
                // HwCompletion` on every frame, monotonic or not, and a 60Hz
                // run falling from 50.4 to 35.9fps is as consistent with
                // clients scheduling off a mislabelled clock as with the
                // timestamp itself. What is unambiguous is the provenance: the
                // kernel's vblank timestamp converted onto the monotonic clock
                // is exactly what `Monotonic` says it is, so it goes out as
                // `Vsync | HwCompletion` — synchronized to the display and
                // measured, without claiming a hardware *clock* reading this
                // side never took. Where the event carries no usable time —
                // realtime stamps, which are not on the base presentation is
                // measured against, or no metadata at all — the software read
                // stays, flagged `Vsync` alone.
                let fallback = {
                    let now = smithay::reexports::rustix::time::clock_gettime(
                        smithay::reexports::rustix::time::ClockId::Monotonic,
                    );
                    std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
                };
                use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind;
                let (clock, sequence, flags) = match metadata.as_ref() {
                    Some(metadata) => match metadata.time {
                        smithay::backend::drm::DrmEventTime::Monotonic(time) => {
                            (time, metadata.sequence, Kind::Vsync | Kind::HwCompletion)
                        }
                        smithay::backend::drm::DrmEventTime::Realtime(_) => {
                            (fallback, metadata.sequence, Kind::Vsync)
                        }
                    },
                    None => (fallback, 0, Kind::Vsync),
                };
                feedback.presented::<_, smithay::utils::Monotonic>(
                    clock,
                    smithay::wayland::presentation::Refresh::Fixed(refresh),
                    sequence as u64,
                    flags,
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("frame_submitted: {e}"),
        }

        // A frame reached the screen, which is the one piece of evidence that
        // this GPU is answering. Whatever the watchdog was part-way through
        // recovering, it is finished with. See [`crate::recovery`].
        self.note_gpu_alive(id.device);

        // Anything blocked waiting for this frame: a client pacing itself with
        // wp-fifo, or timing a commit with wp-commit-timing.
        //
        // Here rather than in `render`, because this is where the frame
        // actually reached the screen — which is what those protocols are
        // about — and because releasing on every render attempt is a loop:
        // the release applies the commit it was holding, the commit marks the
        // output dirty, the render releases again. With a terminal that paces
        // itself that was nine thousand renders a second on a screen where
        // nothing was moving.
        let output = self
            .udev
            .as_ref()
            .and_then(|udev| udev.surface(id))
            .map(|surface| surface.output.clone());
        if let Some(output) = output {
            let at = self.start_time.elapsed();
            // Once for this pass, before the borrows below: `output_mirrors`
            // is keyed by name, so each `contains_key(&output.name())` asks
            // allocates a String, and this is the per-vblank path.
            let mirrored = self.output_mirrors.contains_key(&output.name());
            // Nothing is waiting on a barrier on a desk that has never used
            // wp-fifo or wp-commit-timing: the committing surface notices its
            // own requests (`note_barrier_request`), so the per-vblank walk
            // over every window, layer, shell, lock and wallpaper is skipped
            // until one has asked.
            if self.barrier_activity() {
                // Counted by the change in the barrier tally rather than by what
                // the call returns: it returns true for a commit-timing deadline
                // as well, and with one of those signalled on most frames this
                // read zero while ten vblanks a second were finding no *fifo*
                // barrier at all. A counter that agrees with the bug is worse than
                // no counter.
                let before = self
                    .udev
                    .as_ref()
                    .and_then(|udev| udev.frame_log.as_ref())
                    .map(|log| log.barriers);
                self.release_frame_barriers(&output, at);
                if let Some(before) = before {
                    if let Some(log) = self.udev.as_mut().and_then(|udev| udev.frame_log.as_mut()) {
                        if log.barriers == before {
                            log.vblanks_without_barrier += 1;
                        }
                    }
                }
            }

            // And invite the clients on this output to draw the next one.
            //
            // This is the moment a frame reached the screen, so it is the
            // moment to ask for the frame after it: a client waiting on a
            // frame callback is paced by whatever sends it, and until this
            // existed the only thing that sent one was the frame clock.
            //
            // That clock is a timer re-armed after its own tick — callbacks,
            // render, flush, then `now + interval` — so its period is the
            // refresh interval plus however long that took. Always a little
            // slower than the screen, so a client that draws on every
            // invitation still misses a vblank now and then, and the shortfall
            // does not depend on the rate: 102.3fps of 120, and 204.1 of
            // 239.76, are both 85% of the vblanks on the floor. It was not a
            // capacity problem — the compositor was at 3.6% of a core and the
            // GPU at 3.8% while dropping them — it was asking late.
            //
            // The clock stays, because it is what restarts a desktop where
            // nothing is committing and so no vblank is coming. It is the
            // fallback now rather than the pacer.
            if !mirrored {
                self.send_frame_callbacks(&output, at);
            }
        }
        // And if anything is still waiting, keep a clock on it: a blocked
        // commit makes no damage, so without this nothing would draw again.
        self.arm_barrier_tick();

        self.render(id);
    }

    /// Draw one output as a standalone present.
    ///
    /// Direct callers — a vblank, recovery, session resume — take the
    /// round's fade snapshot here, once, before this output is built.
    /// `render_if_needed` already took one for every crtc in its round and
    /// draws through [`Self::render_presented`], so a two-monitor round
    /// advances the fades once rather than three times and every head in it
    /// samples the same instant.
    pub fn render(&mut self, id: OutputId) {
        self.render_output(id, true);
    }

    /// Draw one output whose fades the presented round has already advanced.
    ///
    /// The per-crtc half of `render_if_needed`: the round owns the single
    /// `advance_fades` and every output built from it reads the same
    /// `FadeSnapshot`. Never advances again.
    pub(crate) fn render_presented(&mut self, id: OutputId) {
        self.render_output(id, false);
    }

    /// Draw one output, advancing the fades first unless the presented
    /// round already did.
    fn render_output(&mut self, id: OutputId, advance_fades: bool) {
        let start = self.start_time.elapsed();

        // Nothing can come of this frame, so do not build it.
        //
        // These three are checked again in `render_pass`, which is where they
        // have always been — but everything between here and there ran first:
        // the shell's frame imported, and `frame_for` walking the layer map
        // and the space and cloning every element into a fresh list, all to be
        // dropped on the far side of the check.
        //
        // That is invisible while clients paint at the refresh rate and
        // ruinous when one does not. A client in IMMEDIATE or MAILBOX commits
        // as fast as buffers come back — thirteen thousand times a second —
        // and every one of those commits marks its output dirty, which drives
        // a full frame build that ended here. Against 120 flips a second that
        // is 13,600 frames built and thrown away, and it measured as four
        // times sway's CPU for the same client throughput.
        // `blanked` belongs here with them: the session-wide blank turns every
        // panel off through DRM and nothing else undoes it, so a frame queued
        // from any of the paths that call `render` directly — a vblank still in
        // flight when the screens went off, the watchdog resuming a chain that
        // has legitimately stopped, a connector rescan — turns them all back on
        // a moment later. `render_if_needed` checked it and those four did not,
        // which is `Mod4+Shift+b` appearing to do nothing.
        //
        // Deliberately before the `output` clone below: the pending path is
        // the common one under a client committing in IMMEDIATE or MAILBOX,
        // and it would otherwise clone an `Output` and look the surface up a
        // second time only to throw both away.
        let skip = self.udev.as_ref().and_then(|udev| {
            let inactive = !udev.active;
            let blanked = udev.blanked;
            udev.surface(id).map(|surface| {
                (
                    inactive || blanked || !surface.powered || !surface.enabled,
                    surface.pending,
                )
            })
        });
        if let Some((off, pending)) = skip {
            if off || pending {
                if let Some(log) = self.udev.as_mut().and_then(|udev| udev.frame_log.as_mut()) {
                    if off {
                        log.skipped_off += 1;
                    } else {
                        log.skipped_pending += 1;
                    }
                }
                return;
            }
        }

        let Some(output) = self
            .udev
            .as_ref()
            .and_then(|udev| udev.surface(id))
            .map(|surface| surface.output.clone())
        else {
            return;
        };

        // Everything the frame needs, worked out before the renderer is
        // borrowed — and shared with the nested backend, which is what keeps
        // the two showing the same desktop.
        #[cfg(feature = "wpe")]
        self.import_shell_frame();
        // One fade/ghost snapshot for this presented frame. `render_if_needed`
        // took the round's snapshot once for every crtc and draws through
        // `render_presented`; a direct caller (`on_vblank`, recovery, resume)
        // takes one here. Never inside `frame_for`, which also builds
        // screencopy frames.
        if advance_fades {
            self.advance_fades();
        }
        let source = self.mirror_source(&output);
        let wanted_vrr = self.desired_vrr(&output);
        self.update_output_vrr(&output, wanted_vrr);
        let frame = self.frame_for(&source);
        let wants_tearing = self.output_wants_tearing(&output);
        let settled_for = self.last_layout.map(|at| at.elapsed());
        let mut pending_dump = false;

        let Some(mut udev) = self.udev.take() else {
            return;
        };
        // Out of the struct and onto the stack: the call below borrows the rest
        // of `udev` and all of `self`, which it cannot do while the renderer is
        // still a field of one of them.
        //
        // The renderer belonging to the GPU this output is on, not the
        // primary's. `render` is handed an `OutputId`, which names a device
        // precisely because the output need not be on the first one — and this
        // took `devices[0]` regardless. Every screen on a second card was
        // therefore drawn with the first card's renderer and then committed to
        // a `DrmOutput` whose allocator belongs to the second, which is the
        // cross-device copy the secondary-GPU path was written to avoid: "a
        // buffer is only cheap on the device that allocated it". Each
        // secondary built a renderer at open time that nothing ever used.
        let Some(primary_device) = udev.devices.get_mut(id.device) else {
            // The device index came out of an OutputId this compositor made,
            // so this cannot happen — but a panic in the render path would
            // take the session down for one stale id.
            tracing::error!("render: no gpu {} for {id:?}", id.device);
            self.udev = Some(udev);
            return;
        };
        let mut gpu = std::mem::replace(&mut primary_device.renderer, Gpu::Placeholder);
        // Colour management belongs to the Vulkan renderer; GLES draws in the
        // output's own space, so an HDR screen driven by it gets the ordinary
        // one — the honest result of that renderer not having the transforms.
        if let Gpu::Vulkan(renderer) = &mut gpu {
            let description = if udev.surface(id).map(|surface| surface.hdr).unwrap_or(false) {
                crate::hdr::HDR_DESCRIPTION
            } else {
                viewport_vulkan::color::Description::default()
            };
            renderer.set_output_description(description);
        }
        // The other online cards' renderers, out for the pass exactly like
        // this one: a buffer the scanout card cannot import is copied
        // through one of theirs (`cross_gpu`), and the wrapper that does it
        // cannot borrow them out of `udev` while `render_pass` holds the
        // rest of it. Nothing else touches them meanwhile — recovery runs
        // on the event loop, not mid-pass — and each goes back to its slot
        // below, the same contract the scanout renderer keeps.
        let mut helpers: Vec<(usize, Gpu)> = Vec::new();
        if udev.devices.len() > 1 {
            for (index, device) in udev.devices.iter_mut().enumerate() {
                if index != id.device && device.online {
                    helpers.push((
                        index,
                        std::mem::replace(&mut device.renderer, Gpu::Placeholder),
                    ));
                }
            }
        }
        let cross_gbm = udev.devices[id.device].gbm.clone();
        let mut copies = std::mem::take(&mut udev.cross_gpu_copies);
        crate::with_gpu!(&mut gpu, |renderer| {
            if helpers.is_empty() {
                // One card: nothing to copy through, and no wrapper between
                // the pass and its renderer.
                self.render_pass(
                    &mut udev,
                    renderer,
                    id,
                    &output,
                    frame,
                    wants_tearing,
                    settled_for,
                    start,
                    &mut pending_dump,
                );
            } else {
                let mut fallback = crate::cross_gpu::FallbackRenderer {
                    scanout: renderer,
                    helpers: &mut helpers,
                    gbm: &cross_gbm,
                    cache: &mut copies,
                    device: id.device,
                };
                self.render_pass(
                    &mut udev,
                    &mut fallback,
                    id,
                    &output,
                    frame,
                    wants_tearing,
                    settled_for,
                    start,
                    &mut pending_dump,
                );
            }
        });
        // Back to the devices they came from, for the same reason.
        for (index, gpu) in helpers {
            if let Some(device) = udev.devices.get_mut(index) {
                device.renderer = gpu;
            }
        }
        if let Some(device) = udev.devices.get_mut(id.device) {
            device.renderer = gpu;
        }
        udev.cross_gpu_copies = copies;
        self.udev = Some(udev);
    }

    /// One frame, with whichever renderer the device chose.
    ///
    /// Split out so the body is written once and compiled for both: the
    /// element list is typed by the renderer, so everything from building it
    /// to handing it to KMS has to live on this side of the choice.
    #[allow(clippy::too_many_arguments)]
    fn render_pass<R>(
        &mut self,
        udev: &mut Udev,
        renderer: &mut R,
        id: OutputId,
        output: &smithay::output::Output,
        mut frame: crate::render::Frame,
        wants_tearing: bool,
        settled_for: Option<std::time::Duration>,
        start: std::time::Duration,
        pending_dump: &mut bool,
    ) where
        R: smithay::backend::renderer::Renderer
            + smithay::backend::renderer::ImportAll
            + smithay::backend::renderer::ImportMem
            + smithay::backend::renderer::Bind<smithay::backend::allocator::dmabuf::Dmabuf>
            + smithay::backend::renderer::ExportMem
            + smithay::backend::renderer::ImportDma
            + smithay::backend::renderer::Bind<<R as Captures>::Buffer>
            + smithay::backend::renderer::Offscreen<<R as Captures>::Buffer>
            + Captures
            + ColourSettings
            + crate::background_effect::BackgroundEffectRenderer,
        <R as smithay::backend::renderer::RendererSuper>::TextureId: Clone + Send + Sync + 'static,
        <R as smithay::backend::renderer::RendererSuper>::Error: Send + Sync + 'static,
    {
        if !udev.active {
            return;
        }
        // The screens are off for the session, not for this output. Checked
        // again here for the same reason `powered` is: this is the last gate
        // before a frame is queued, and a queued frame is what wakes a panel.
        if udev.blanked {
            return;
        }
        // Read before the surface takes a borrow of `udev` for the rest of
        // this. `Option<Instant>` is `Copy`, so this is the value and not a
        // handle on the device.
        let mut udev_commit_at = udev.first_commit_at;
        let mut flipped_at: Option<std::time::Instant> = None;
        let Some(surface) = udev.surface_mut(id) else {
            return;
        };
        if !surface.powered {
            // Asleep at a client's request. It keeps its place in the layout,
            // so there is a frame to draw when it wakes; there is just nowhere
            // to put it now.
            return;
        }
        if !surface.enabled {
            // Switched off by a client. Nothing to draw, and no vblank will
            // come to drive the next frame either.
            return;
        }
        // Already waiting on a flip. Drawing now would be overwritten before
        // it was ever scanned out; the request is remembered and the vblank
        // draws it.
        if surface.pending {
            // Nothing to remember. The flip in the air ends in a vblank, and
            // `on_vblank` draws this output again as its last act — so asking
            // for a frame here only means asking again immediately, and again,
            // for as long as the flip takes. That is a busy loop with a
            // compositor at one core and a log full of "nothing to draw"; it
            // was previously spread over every output by the global flag,
            // which made it look like the *other* monitor's problem.
            return;
        }

        // A refusal only stands while the display state it was measured under
        // does. Adaptive sync and the mode are the two things that plausibly
        // change whether an asynchronous flip is taken — turning VRR off being
        // precisely what a user does about a display that tears badly — so a
        // change in either clears the latch and the count and gives tearing
        // another chance. Checked here rather than at the change itself,
        // because `use_vrr` and `use_mode` are reached from several places and
        // this reads back what the hardware actually ended up on.
        if surface.refuses_tearing {
            let vrr = surface
                .drm_output
                .with_compositor(|compositor| compositor.vrr_enabled());
            if surface.refused_under != Some((vrr, surface.output.current_mode())) {
                surface.refuses_tearing = false;
                surface.tearing_failures = 0;
                tracing::info!(
                    "{}: the display's mode or adaptive sync changed, so \
                     tearing will be asked for again",
                    output.name()
                );
            }
        }

        // Tearing, if one window covers this output and asked for it. Set
        // before the frame is built, because it changes how the frame that is
        // about to be queued reaches the screen.
        let wants_tearing = wants_tearing && !surface.refuses_tearing;
        if surface.tearing != wants_tearing {
            let honoured = surface
                .drm_output
                .with_compositor(|compositor| compositor.set_allow_tearing(wants_tearing));
            // What the display accepted, not what was asked for:
            // `set_allow_tearing(true)` answers `false` on a panel that cannot
            // tear, and `surface.tearing` is what selects primary-plane-only
            // scanout — so recording the request rather than the answer took
            // the overlay and cursor planes away for a feature that would
            // never happen, and bypassed the composite-everything diagnostic.
            surface.tearing = wants_tearing && honoured;
            if wants_tearing && !honoured {
                let vrr = surface
                    .drm_output
                    .with_compositor(|compositor| compositor.vrr_enabled());
                surface.refuses_tearing = true;
                surface.refused_under = Some((vrr, surface.output.current_mode()));
            }
            tracing::info!(
                "{}: tearing {}{}",
                output.name(),
                if surface.tearing { "on" } else { "off" },
                if wants_tearing && !honoured {
                    " (this display cannot, so it will not)"
                } else {
                    ""
                }
            );
        }

        // The colour description this output expects is set in `render()`,
        // before the renderer is lent out. A second copy stood here and was
        // computed and dropped, which is worse than not having one: two
        // identical blocks where only one does anything is how the next colour
        // bug gets written.

        // windowsOut: photograph any view that closed since the last frame and
        // is owed a fade, now that a renderer is in hand, then update this
        // frame's ghost list so the ghost starts immediately with no blink.
        if self.snapshot_closing_views::<R, <R as Captures>::Buffer>(renderer) {
            let source = self.mirror_source(output);
            if let Some(geometry) = self.space.output_geometry(&source) {
                frame.ghosts = self.ghosts_for(geometry, frame.scale);
            }
        }
        let elements = crate::render::build(&frame, renderer);
        // The cursor theme's delay for the frame after this one. Carried by the
        // frame; armed below only when this pass actually queues it for the
        // screen, because presenting it is what makes the next frame due.
        let cursor_deadline = frame.cursor_deadline;
        // Whether this frame still shows a fade in flight, on the same
        // contract: carried so the builder never arms presentation timing,
        // applied below only once the flip is queued.
        let fade_in_flight = frame.fade_in_flight;

        // Which views this pass carries. A submitted frame is the only proof a
        // window reached the screen, and it is what `settle_undrawn_views` is
        // waiting for — so the ids are taken here, before the borrows below,
        // and stamped only if the flip is actually queued.
        let carried: Vec<u32> = {
            use smithay::wayland::seat::WaylandFocus as _;
            frame
                .windows
                .iter()
                .filter_map(|entry| entry.window.wl_surface())
                .filter_map(|surface| self.views.find_by_surface(&surface).map(|view| view.id))
                .collect()
        };

        // A composite of exactly this list, for when the screen and the log
        // disagree.
        if let Some(path) = output_dump_target() {
            let settled = settled_for
                .map(|d| d >= std::time::Duration::from_secs(2))
                .unwrap_or(false);
            // Keep drawing until it fires: the capture needs a frame after the
            // layout has settled, and settling is precisely when nothing is
            // asking for one.
            if !surface.dumped && !frame.windows.is_empty() {
                *pending_dump = true;
            }
            if !surface.dumped && !frame.windows.is_empty() && settled {
                surface.dumped = true;
                let size = output
                    .current_mode()
                    .map(|m| output.current_transform().transform_size(m.size))
                    .unwrap_or_else(|| (0, 0).into());
                let path = path.with_file_name(format!(
                    "{}-{}.ppm",
                    path.file_stem().unwrap_or_default().to_string_lossy(),
                    output.name()
                ));
                tracing::info!("dumping {}: {} element(s)", output.name(), elements.len());
                if let Err(e) = crate::dump::output_frame::<_, <R as Captures>::Buffer, _>(
                    renderer,
                    &elements,
                    size,
                    [0.1, 0.1, 0.1, 1.0],
                    &path,
                ) {
                    tracing::error!("could not dump {}: {e:#}", output.name());
                }
            }
        }

        // Whether this call put a frame in the air, which decides whether the
        // clients on this output are invited to draw another one.
        //
        // Read `output.name()` once for the pass: Smithay clones its internal
        // `String` on every call, so querying it separately for `output_mirrors`,
        // `icc_cubes`, `icc_cube_for`, and logs allocated multiple Strings per
        // frame.
        let output_name = output.name();
        let mirrored = self.output_mirrors.contains_key(&output_name);
        let mut submitted = false;
        // Whether the device refused it. See the error arms below.
        let mut failed = false;
        // What SDR content is assumed to be (`render:cm_sdr_eotf`). On an
        // output with an ICC profile the answer is always sRGB: the cube maps
        // sRGB into that panel, and feeding it a different curve would apply
        // the profile to the wrong input. Same rule Hyprland documents.
        //
        // The assumption rides on a texture's description, stamped at import,
        // so it applies from each surface's next commit rather than
        // retroactively.
        let sdr = if !self.cm_enabled || self.icc_cubes.contains_key(&output_name) {
            viewport_vulkan::color::SdrEotf::Srgb
        } else {
            self.cm_sdr_eotf
        };
        renderer.set_sdr_eotf(sdr);

        // The output's colour transform: the cube its ICC profile was baked
        // into. Stated before every frame because the renderer serves every
        // output; the token makes it free while the profile has not changed.
        // Beyond this point the frame is drawn in the panel's own space rather
        // than sRGB.
        let cube = self.icc_cube_for(&output_name);
        renderer.set_colour_cube(cube);

        let result = surface.drm_output.render_frame(
            renderer,
            &elements,
            // Behind everything, and behind the shell too — visible only where
            // nothing else covers it.
            [0.1, 0.1, 0.1, 1.0],
            // While tearing, only the primary plane may change: an
            // asynchronous flip is rejected outright if the commit touches
            // anything else, which is the EINVAL a game asking for tearing
            // produced. The cursor is composited into the frame instead of
            // riding its own plane, which is what it does on any frame where
            // the plane is unavailable anyway.
            //
            // While magnified the cursor and overlay planes are likewise
            // refused, whatever tearing says: a magnified element's
            // geometry is `zoom` times its buffer, so the cursor plane
            // (which copies at scale 1 and has a fixed size the magnified
            // pointer exceeds) and an overlay plane (which would pair the
            // unscaled buffer with the scaled destination) both misplace
            // or drop the picture. `MagnifiedElement` already declines
            // the storage that would let an element be scanned out at
            // all; this is the coarse half, for the cursor element the
            // compositor classifies by kind before it ever asks for
            // storage. The primary plane stays allowed: a composited
            // frame is drawn into it, which is correct at any zoom.
            if surface.tearing {
                FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT
            } else if frame.magnify.is_some_and(|view| view.zoom > 1.0) {
                frame_flags() & FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT
            } else {
                frame_flags()
            },
        );

        match result {
            Ok(rendered) if !rendered.is_empty => {
                // Who asked to be told when this frame is on screen. Taken
                // from the very elements that were drawn, so a surface that
                // was scanned out directly is reported as such.
                // From the `udev` handed in: the caller took it out of `self`
                // so the renderer could be borrowed, and reaching for
                // `self.udev` here finds nothing — which cost the flip once
                // already, and silenced per-output dmabuf feedback every
                // frame.
                let feedback = if mirrored {
                    smithay::desktop::utils::OutputPresentationFeedback::new(output)
                } else {
                    self.presentation_feedback(udev, id, output, &rendered.states)
                };
                let Some(surface) = udev.surface_mut(id) else {
                    return;
                };
                if let Err(e) = surface.drm_output.queue_frame(Some(feedback)) {
                    // The vblank that would have driven the next frame never
                    // arrives, so nothing else will ask this output to draw —
                    // which is why the failure is counted rather than only
                    // logged. A single refused commit is a frame; a run of them
                    // is a GPU that has stopped, and the watchdog is what tells
                    // the two apart. See [`crate::recovery`].
                    tracing::warn!("queue_frame: {e}");
                    failed = true;

                    // A tearing flip is the one thing here a driver may refuse
                    // for a frame it would otherwise have taken — the
                    // capability says the hardware can flip asynchronously,
                    // not that it can do so in whatever state this output is
                    // in, and adaptive sync is the combination that goes wrong
                    // in practice. Giving the frame up and going back to whole
                    // ones costs a game its latency; not doing so costs the
                    // user their screen, because nothing will ask for another
                    // frame.
                    if surface.tearing {
                        surface.tearing = false;
                        let _ = surface
                            .drm_output
                            .with_compositor(|compositor| compositor.set_allow_tearing(false));
                        surface.tearing_failures += 1;
                        // Not on the first refusal. Turning tearing on changes
                        // which planes a frame uses, and the commit that
                        // carries that change is the one most likely to be
                        // refused — giving up there would mean a display that
                        // can tear never does.
                        if surface.tearing_failures >= 3 {
                            surface.refuses_tearing = true;
                            // Recorded so the latch knows when to lift: the
                            // moment adaptive sync or the mode differs from
                            // what stood here when the display refused three
                            // times, the pass above clears it and asks again.
                            surface.refused_under = Some((
                                surface
                                    .drm_output
                                    .with_compositor(|compositor| compositor.vrr_enabled()),
                                surface.output.current_mode(),
                            ));
                            tracing::warn!(
                                "{output_name}: the display refused a tearing flip three times, so it \
                                 will not be asked again"
                            );
                        } else {
                            tracing::warn!(
                                "{output_name}: the display refused a tearing flip ({} of 3)",
                                surface.tearing_failures
                            );
                        }
                        self.dirty_outputs.insert(id);
                        // And not a GPU error. The refusal has been answered
                        // here — tearing is off and the frame is queued again
                        // as a whole one — but `stalled()` reads any error at
                        // all as a device worth resuming, so leaving the count
                        // up means the next watchdog tick takes `Step::Resume`:
                        // reset_buffers and a full repaint on a display that is
                        // working and has already stopped being asked to tear.
                        failed = false;
                    }
                } else {
                    submitted = true;
                    surface.pending = true;
                    // Started here and stopped by the vblank. A flip that never
                    // comes back is the quiet way a GPU reset freezes a screen.
                    surface.queued_at = Some(std::time::Instant::now());
                    // The flip is away. Whatever commit started the wait has
                    // been carried, so time it and start the next wait from
                    // the next commit.
                    flipped_at = udev_commit_at.take();
                    if !surface.drawn {
                        surface.drawn = true;
                        tracing::info!("{output_name}: first frame queued");
                    }
                    // The theme's delay for the frame that replaces the one
                    // just queued, now that there is one on its way to the
                    // screen. Armed here rather than where the cursor image was
                    // chosen: a screencopy builds the same frame and shows
                    // nothing, so arming there let a screenshot drive the
                    // desktop's animation.
                    self.arm_cursor_frame(cursor_deadline);
                    // A fading ghost or ease on this frame is sampled from
                    // the clock, and nothing else on a still desk will ask
                    // for the next step: no flip chain runs once this pass
                    // finds nothing to draw. Arm it here, where the frame
                    // this step was sampled for is actually on its way.
                    if fade_in_flight {
                        self.arm_fade_pacing();
                    }
                }
            }
            // Nothing changed, so nothing is submitted — and with no frame
            // queued there is no vblank, so rendering stops until something
            // asks for it again. Correct for a static screen, and worth saying
            // out loud because it looks identical to being stuck.
            //
            // This is also the only pass worth holding back. A pass
            // that submits does not need holding: the flip it queued ends in a
            // vblank, and the vblank draws the next one. Only the empty pass
            // repeats without limit, and only the empty pass is timed.
            Ok(_) => {
                // The chain ends here: no flip means no vblank, so nothing
                // will drive the next frame until something asks again.
                let after_commit = udev.committed_since_flip;
                if let Some(log) = udev.frame_log.as_mut() {
                    log.empty += 1;
                    if after_commit {
                        log.empty_after_commit += 1;
                    }
                }
                tracing::debug!("{output_name}: nothing to draw");
                // The animated-cursor chain ends here too, unless it is
                // re-armed: `arm_cursor_frame` only fired on a submitted
                // flip, so an empty pass — the common case on a quiet
                // desktop whose only pending picture is the next cursor
                // frame — wedged the animation until unrelated damage
                // forced a frame. The deadline rides on the frame this
                // pass built, which the damage tracker just found already
                // current; arming it here is what lets the tick ask for
                // the next frame when it comes due. The tick stops itself
                // when the pointer is hidden, so this cannot spin.
                self.arm_cursor_frame(cursor_deadline);
            }
            Err(e) => {
                // A renderer whose device has been lost fails here and goes on
                // failing: `VK_ERROR_DEVICE_LOST` is permanent for the
                // `VkDevice` that took it, and nothing but a new one helps. So
                // this is counted too, and the watchdog rebuilds the renderer
                // if the count keeps going up.
                tracing::warn!("render_frame: {e}");
                failed = true;
            }
        }

        // After the match, not inside it: the arm that queues the flip holds a
        // mutable borrow of the surface, and that borrow is of all of `udev`.
        if submitted {
            if let Some(log) = udev.frame_log.as_mut() {
                log.flips += 1;
            }
            // The frame is in the air and it carries these windows, which is
            // the moment one stops being owed a draw. See
            // `ViewportState::settle_undrawn_views`.
            let now = std::time::Instant::now();
            for id in carried {
                if let Some(view) = self.views.get_mut(id) {
                    view.drawn_at = Some(now);
                    view.redraw_asks = 0;
                }
            }
        }
        if failed {
            if let Some(device) = udev.devices.get_mut(id.device) {
                device.errors = device.errors.saturating_add(1);
            }
        }
        // Something is outstanding on this device: either a flip that has to
        // come back, or a failure that has to be answered. Either way there is
        // now a deadline, and the watchdog is what holds it. `self.udev` is out
        // on the caller's stack here, and none of this touches it.
        if submitted || failed {
            self.watch_gpus();
        }
        // The wait this flip ended, and the wait the next one inherits. Both
        // out here for the same reason the flip count is.
        udev.first_commit_at = udev_commit_at;
        if let Some(waited) = flipped_at.map(|at| at.elapsed()) {
            if let Some(log) = udev.frame_log.as_mut() {
                log.commit_to_flip_nanos += waited.as_nanos() as u64;
                log.commit_to_flip_count += 1;
                log.commit_to_flip_worst = log.commit_to_flip_worst.max(waited);
            }
        }

        if *pending_dump {
            self.dirty_outputs.insert(id);
        }

        // Screenshots, now that the frame this output shows has been drawn.
        // The renderer is moved out and put back because servicing needs the
        // whole compositor as well as the renderer, and the renderer lives
        // inside it — a copy composites the desktop, which is everything.
        // Anything sharing this screen, fed from the frame just drawn.
        //
        // A capture readback waits on the renderer's shared queue from this
        // thread, so it must not run while a carried client fence may be ahead
        // of it there: that wait would freeze input and every output until the
        // client caught up. `capture_service_ready` refuses for this pass (and
        // arms one retry) until the fence signals; the output's render above
        // has already happened, so only capture is skipped here.
        if self.capture_service_ready() {
            if !self.casts.is_empty() {
                {
                    // Before the frames: a source that has resized needs the
                    // format agreed again, and the buffers for it come from this
                    // renderer — which is why this is here and not inside
                    // `feed_casts`. The state does not hold the renderer while it
                    // is lent out, so anything reaching for `self.udev` in there
                    // finds nothing.
                    // Allocated through the renderer in hand, because the state
                    // does not hold it while it is lent out: reaching for
                    // `self.udev` in there finds nothing, and a resize answered
                    // with no buffers is the DMA-BUF offer withdrawn — a share
                    // dropped onto the readback path for the rest of the session
                    // by one resize. Only Vulkan can allocate them; GLES answers
                    // with none, which is the shared-memory path a nested session
                    // was on anyway.
                    self.resize_casts(|size| renderer.cast_targets(size));
                    self.feed_casts::<_, <R as Captures>::Buffer>(output, renderer);
                }
            }

            if !self.pending_copies.is_empty()
                || !self.pending_capture_frames.is_empty()
                || !self.pending_screenshots.is_empty()
            {
                {
                    self.service_screencopy::<_, <R as Captures>::Buffer>(output, renderer);
                    self.service_image_capture::<_, <R as Captures>::Buffer>(output, renderer);
                }
            }
        }

        // Frame callbacks, at most one per refresh per surface.
        //
        // A callback means "draw the next one", and sending one after a render
        // that found nothing to draw invites a frame that changes nothing,
        // whose commit marks the output dirty, whose render finds nothing to
        // draw, which sends another callback — a loop between compositor and
        // client that runs as fast as both can manage. With a browser and a
        // terminal open that was ten thousand renders a second and a core of
        // CPU, all of it logged as "nothing to draw".
        //
        // Withholding them entirely is worse, and was tried: a client that
        // paints only when invited never paints again, so the desktop takes
        // input and shows nothing — a freeze that looks like a hang and is
        // not. The throttle is the answer to both. Smithay skips a surface
        // that already had a callback within it, so a client that wants to
        // paint every frame still can, and one waiting on an invitation still
        // gets one.
        //
        // Half of this output's own period, not the whole period of the
        // fastest output: Smithay drops an invitation unless *more than*
        // `throttle` has passed since the last one, strictly, so a full
        // period laid on a jittering clock throws away the invitations that
        // arrive a hair early — the ~15% the frame-clock comment in
        // `send_frame_callbacks` documents. `frame_interval` is the fastest
        // output's period, so it would also pace a 60 Hz screen at 240 Hz.
        let throttle = Some(self.frame_interval_of(output) / 2);
        let _ = submitted;

        // A mirror is a second physical scanout of one logical desktop, not a
        // second clock for its clients. Its capture work above still runs, but
        // only the source vblank may consume frame callbacks.
        if mirrored {
            return;
        }
        // This output's own windows, in one pass — the same walk
        // `presentation_feedback` took above and for the same reason: a window
        // that cannot appear in this output's frame still got walked and its
        // surface tree locked, once per output per submitted frame. A window
        // spanning both screens is in both outputs' lists — the space keeps
        // each element against every output it intersects — so the straddler
        // is still invited by the vblank of whichever screen it is on.
        for window in self.space.elements_for_output(output) {
            window.send_frame(output, start, throttle, |_, _| Some(output.clone()));
        }
        for layer in smithay::desktop::layer_map_for_output(output).layers() {
            layer.send_frame(output, start, throttle, |_, _| Some(output.clone()));
        }
        // The lock screen too. It is not in the space and not a layer surface,
        // so nothing else reaches it — and a locker that never gets a frame
        // callback draws once and then stops, which is a lock screen whose
        // indicator never appears no matter what is typed.
        for lock in self.live_lock_surfaces() {
            smithay::desktop::utils::send_frames_surface_tree(
                lock.wl_surface(),
                output,
                start,
                throttle,
                |_, _| Some(output.clone()),
            );
        }
        // And the out-of-process shell, for exactly the same reason: it is not
        // in the space and not a layer surface. The frame clock also invites
        // it, but only while nothing is flipping — `frame_tick` stands down as
        // soon as a vblank has arrived recently — so on a running screen this
        // is the only invitation it ever gets. Without it the shell paints its
        // first frame and stops, and the desktop is a photograph.
        for surface in self.live_shell_pages() {
            smithay::desktop::utils::send_frames_surface_tree(
                surface,
                output,
                start,
                throttle,
                |_, _| Some(output.clone()),
            );
        }
        // The wallpaper terminal, which is in neither the space nor a layer
        // map for the same reason the shell is not: it is one surface across
        // the whole layout. Without this it paints its first frame and stops,
        // which is a clock on the desktop that never ticks.
        if let Some(surface) = self
            .background_surface_for(output)
            .filter(|surface| smithay::utils::IsAlive::alive(*surface))
            .cloned()
        {
            smithay::desktop::utils::send_frames_surface_tree(
                &surface,
                output,
                start,
                throttle,
                |_, _| Some(output.clone()),
            );
        }
        self.space.refresh();
        self.popups.cleanup();
        let _ = self.display_handle.flush_clients();
    }

    /// The VT was switched away from. Every device fd is about to be revoked.
    pub fn on_session_paused(&mut self) {
        self.cancel_gesture();
        // A VT switch is every input device going away at once, and libinput
        // was suspended before this ran: a key or button still held will
        // never report its release from here, so everything only a release
        // closes is let go now — the same sweep `on_device_removed` runs for
        // one device, for all of them. Left standing, the seat keeps the
        // key and its modifiers depressed for the rest of the session, the
        // `long_press+`/`repeating+` timers keep firing off-VT, and the
        // drag left open swallows the first presses after the VT comes back.
        self.release_held_keys();
        // The pointer half of the same sweep: a button held down across the
        // switch is left latched in the focused client, and a press over the
        // shell page never gets its release. Each release travels the normal
        // button path so drags and shell grabs close with it.
        self.release_held_buttons();
        if self.pointer_drag.is_some() {
            if self
                .pointer_drag
                .as_ref()
                .is_some_and(|drag| drag.client_requested)
            {
                if let Some(pointer) = self.seat.get_pointer() {
                    let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                    pointer.unset_grab(self, serial, smithay::backend::input::InputTime::now());
                }
            }
            // A client-requested grab's `unset` already ended its drag, so
            // this is a no-op there; a compositor drag, or one whose grab is
            // already gone, is ended here — and the shell told, either way.
            self.finish_pointer_drag();
        }
        self.pending_click.clear();
        self.shell_grabbed_buttons.clear();
        self.input_bookkeeping.clear_suppressed_buttons();
        self.suspend_input_capture();
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        udev.active = false;
        // Every device, not just the first. The line above this function says
        // every fd is about to be revoked, and it is: logind takes them all
        // back on a VT switch. Pausing only the primary left every secondary
        // GPU's `DrmDevice` believing it still held a live fd. Leases are
        // suspended too: offered connectors must not remain bindable while
        // another compositor owns the card.
        let action = crate::recovery::lease_session_action(true);
        for device in udev.devices.iter_mut().filter(|device| device.online) {
            device.manager.pause();
            if let Some(lease) = device.lease_state.as_mut() {
                match action {
                    crate::recovery::LeaseSessionAction::Suspend => lease.suspend(),
                    crate::recovery::LeaseSessionAction::Resume => lease.resume::<ViewportState>(),
                }
            }
        }
        tracing::info!("session paused");
    }

    /// The VT came back. Devices have to be reclaimed and every surface reset,
    /// because another compositor may have changed the mode while we were away.
    pub fn on_session_resumed(&mut self) {
        {
            let Some(udev) = self.udev.as_mut() else {
                return;
            };
            udev.active = true;
            // The rescan below replays anything that arrived while paused.
            udev.pending_rescan = false;
            // Every device, for the reason the pause is: they were all revoked.
            //
            // Reactivating only the primary is a monitor on a second GPU that goes
            // dark at the first VT switch and never comes back — while everything
            // downstream carries on as though it had. The buffer reset below walks
            // every surface on every device, and the render loop at the end walks
            // every crtc, so the frames were being drawn and committed to devices
            // that had not been told they were live again.
            //
            // Each is reported on its own. One card failing to come back is one
            // dark monitor, which is worth a line naming it; taking the session
            // down for it would make every monitor dark.
            let action = crate::recovery::lease_session_action(false);
            for (index, device) in udev.devices.iter_mut().enumerate() {
                // A slot whose card is gone has nothing to reclaim; the watchdog is
                // what brings that one back, and it stays out of the way until the
                // session is active again.
                if !device.online {
                    continue;
                }
                if let Err(e) = device.manager.lock().activate(true) {
                    tracing::error!("reactivating drm on gpu {index}: {e}");
                }
                // Whatever failed while the fds were revoked failed for that reason
                // and not because the card had crashed. Left standing, the count
                // would send the watchdog down the recovery ladder on the first tick
                // after every VT switch.
                device.errors = 0;
                device.recovery = crate::recovery::Step::Healthy;
                device.stepped_at = None;
                // DRM master is back, so re-offer connectors to lease clients.
                if let Some(lease) = device.lease_state.as_mut() {
                    match action {
                        crate::recovery::LeaseSessionAction::Suspend => lease.suspend(),
                        crate::recovery::LeaseSessionAction::Resume => {
                            lease.resume::<ViewportState>()
                        }
                    }
                }
            }
            tracing::info!("session resumed");

            // Another compositor had the screens while we were away, so nothing
            // in the damage history describes what is on them now.
            for surface in udev.surfaces_mut() {
                surface.drm_output.reset_buffers();
                surface.pending = false;
                surface.queued_at = None;
            }
        }

        // Pick up monitors that were plugged or unplugged while the session was
        // paused (or changed by the other compositor), then put the arrangement
        // and the configuration back before the first frame is drawn.
        self.on_connectors_changed();
        self.restore_output_layout();
        self.apply_output_config();

        let crtcs: Vec<OutputId> = self
            .udev
            .as_ref()
            .map(|udev| udev.ids())
            .unwrap_or_default();
        // The kernel reset every gamma ramp when the session was handed over,
        // and the client that set one has no way to know.
        self.restore_gamma();
        // The same handover reset the HDR connector properties, and the flag
        // that says which screens were in HDR survived it: put those back
        // before the first frame is drawn into a panel that is no longer in it,
        // and let the auto-HDR decision run again — a window that has gone
        // while the VT was away owes its screen back.
        self.restore_hdr();
        for id in crtcs {
            self.render(id);
        }
    }
}

/// Whether elements may be put on DRM planes instead of being composited.
///
/// On by default: it is what makes a fullscreen video cost nothing to display.
/// Whether a given element can stay on a plane is decided per frame, though —
/// a buffer whose format or modifier the plane will not take falls back to
/// composition — so an element that qualifies on one frame and not the next
/// alternates between two paths, which is visible as flicker.
///
/// VIEWPORT_SCANOUT=0 composites everything, which is slower and always
/// correct. It is a diagnostic: it tells "the planes are wrong" apart from
/// "the renderer is wrong" in one run, and those look identical on screen.
///
/// Read once. This ran per frame per output, and an environment lookup on
/// every render pass is a syscall-shaped tax on exactly the path that is
/// supposed to be cheapest; the environment is fixed before the loop starts.
fn frame_flags() -> FrameFlags {
    static FLAGS: std::sync::OnceLock<FrameFlags> = std::sync::OnceLock::new();
    *FLAGS.get_or_init(|| match std::env::var("VIEWPORT_SCANOUT").as_deref() {
        Ok("0") => FrameFlags::empty(),
        _ => FrameFlags::DEFAULT,
    })
}

/// The path `VIEWPORT_DUMP_OUTPUT` names, read once.
///
/// The environment is fixed before the loop starts, so asking it again for
/// every output on every pass could only ever repeat the first answer — and
/// did, at the refresh rate.
fn output_dump_target() -> Option<std::path::PathBuf> {
    static TARGET: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    TARGET.get_or_init(crate::dump::output_target).clone()
}

/// A CRTC this connector can drive that nothing else is using.
fn free_crtc(
    manager: &Manager,
    resources: &smithay::reexports::drm::control::ResourceHandles,
    connector: &connector::Info,
    taken: &std::collections::HashSet<crtc::Handle>,
) -> Option<crtc::Handle> {
    let device = manager.device();
    for encoder in connector.encoders() {
        let Ok(encoder) = device.get_encoder(*encoder) else {
            continue;
        };
        for crtc in resources.filter_crtcs(encoder.possible_crtcs()) {
            // A CRTC drives one connector at a time. Handing out one that is
            // already in use is how a second monitor ends up with no output.
            if !taken.contains(&crtc) {
                return Some(crtc);
            }
        }
    }
    None
}

/// Every name a new output must not take.
///
/// The space plus every physical head the backend holds. The second set is
/// the one that matters after a monitor has been disabled or made a mirror
/// sink: those are unmapped on purpose, and only their `Surface` — and so
/// their `wl_output` global and their name — is left saying the screen is
/// still there.
fn has_connector(
    mut existing: impl Iterator<Item = connector::Handle>,
    connector: connector::Handle,
) -> bool {
    existing.any(|handle| handle == connector)
}

fn unique_connector_name<'a>(
    connector: &connector::Info,
    index: usize,
    mapped: impl IntoIterator<Item = &'a Output>,
    physical: impl IntoIterator<Item = &'a Output>,
) -> String {
    let base = format!(
        "{}-{}",
        connector.interface().as_str(),
        connector.interface_id()
    );
    let taken_names = names_in_use(mapped, physical);
    let name = crate::multigpu::unique_output_name(&base, index, &taken_names);
    if name != base {
        tracing::info!(
            "gpu {index}: another card already has a screen called {base}; \
             this one is {name}"
        );
    }
    name
}

fn names_in_use<'a>(
    mapped: impl IntoIterator<Item = &'a Output>,
    physical: impl IntoIterator<Item = &'a Output>,
) -> std::collections::HashSet<String> {
    mapped
        .into_iter()
        .chain(physical)
        .map(|output| output.name())
        .collect()
}

/// Whether a connector is something the compositor should not drive.
///
/// The `non-desktop` property is how a head-mounted display says it is not a
/// monitor: driving it as one puts the desktop on a screen strapped to
/// somebody's face, at the wrong projection, and takes the connector away from
/// the client that could have used it properly. Absent property means an
/// ordinary display, which is every other connector on every other machine.
fn non_desktop(device: &DrmDevice, connector: connector::Handle) -> bool {
    use smithay::reexports::drm::control::Device as _;

    let Ok(properties) = device.get_properties(connector) else {
        return false;
    };
    for (handle, value) in properties {
        let Ok(info) = device.get_property(handle) else {
            continue;
        };
        if info.name().to_str() == Ok("non-desktop") {
            return value != 0;
        }
    }
    false
}

impl ViewportState {
    /// Put each card back the way it was found, now.
    ///
    /// The restore belongs to the DRM device, whose `Drop` still does it — but
    /// `Drop` is not guaranteed to run before this process exits. The device
    /// is behind an `Arc` that the teardown does not own alone: a detached
    /// thread or a handle another object kept can outlive the state and the
    /// event loop, and the process then leaves through `_exit` with no restore
    /// at all. Measured on a Steam Deck: both dropped, the device still
    /// active, the restore never logged. The session ending is exactly the
    /// moment it has to happen, so this runs it while the device is still
    /// ours; the device's own flag makes the eventual `Drop` a no-op.
    pub fn restore_drm_state(&mut self) {
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        for device in &mut udev.devices {
            device.manager.device_mut().restore_previous_state();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A monitor that has been seen before keeps the position it was arranged
    /// at, whatever is mapped when its connector comes back.
    ///
    /// The bug this pins is the one a DPMS wake produced: the two panels
    /// returned in the order their links finished training, the first one back
    /// was placed at the origin and the second to its right, and whether that
    /// matched the arrangement depended entirely on which connector won the
    /// race that morning. With two identical 2560-wide panels, DP-1 last
    /// arranged on the right and DP-3 on the left, a DP-1-first wake put DP-1
    /// at x=0 — the two desktops swapped — and the next wake could put them
    /// back.
    #[test]
    fn a_returning_monitor_appears_where_it_was_arranged() {
        // The arranged desk: DP-3 at the origin, DP-1 to its right.
        assert_eq!(appearing_position(Some((2560, 0)), 0), (2560, 0));
        assert_eq!(appearing_position(Some((0, 0)), 2560), (0, 0));
        // An entry wins even when the invented placement would agree: the
        // arithmetic must not depend on that coincidence.
        assert_eq!(appearing_position(Some((0, 0)), 0), (0, 0));
        // A vertical arrangement is kept as it was too, not flattened.
        assert_eq!(appearing_position(Some((0, 1440)), 0), (0, 1440));
    }

    /// A connector this session has never seen is still placed side by side
    /// rather than stacked at the origin, which is what the memory cannot
    /// answer for.
    #[test]
    fn a_new_monitor_appears_to_the_right_of_everything() {
        assert_eq!(appearing_position(None, 0), (0, 0));
        assert_eq!(appearing_position(None, 2560), (2560, 0));
        assert_eq!(appearing_position(None, 5120), (5120, 0));
    }

    /// The scan has to ask the memory before it invents a position; the two
    /// lines above pin the arithmetic, and this pins the wiring, which is what
    /// a later edit to `scan_device` would break silently. A `ViewportState`
    /// with a DRM backend cannot be built in a unit test, so the invariant is
    /// checked against the source the placement is written in, as the frame
    /// walks and the lock-surface walks are.
    #[test]
    fn the_scan_places_a_returning_monitor_from_the_memory() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn scan_device(&mut self, index: usize) {")
            .expect("scan_device");
        let rest = &source[start..];
        let end = rest
            .find("fn finish_unplugged(")
            .expect("the end of scan_device");
        let body = &rest[..end];

        let remembered = body
            .find("output_memory")
            .expect("the scan must ask the memory for this connector's position");
        let invented = body
            .find(".map(|geometry| geometry.loc.x.saturating_add(geometry.size.w))")
            .expect("the invented placement is the fallback");
        assert!(
            remembered < invented,
            "the arrangement has to be consulted before the backend invents one"
        );
        assert!(
            body.contains("appearing_position(remembered, right_edge)"),
            "the placement must go through the one helper the tests pin"
        );
        assert!(
            body.contains("self.space.map_output(&output, (x, y))"),
            "the remembered y must reach the space, not only the x"
        );
    }

    /// The connector's HDR answer is read where the connector is brought up,
    /// not where the layout is announced. `hdr_capable` answers the shell from
    /// this cached flag on every layout change, so a `Surface` built without
    /// it reports every display as unable to take HDR — the toggle quietly
    /// disappears. `scan_device` is also what runs when a monitor comes back,
    /// which is what re-reads the connector after the cable moves.
    #[test]
    fn the_scan_reads_the_connector_hdr_capability() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn scan_device(&mut self, index: usize) {")
            .expect("scan_device");
        let rest = &source[start..];
        let end = rest
            .find("fn finish_unplugged(")
            .expect("the end of scan_device");
        let body = &rest[..end];

        let read = body
            .find("crate::hdr::capable(")
            .expect("the scan has to read the connector's HDR properties");
        let built = body.find("Surface {").expect("the scan builds the Surface");
        assert!(
            read < built,
            "the capability is read before the Surface is built, so the cached answer is in it"
        );
        assert!(
            body.contains("hdr_capable,"),
            "the answer has to reach the Surface, not be thrown away"
        );
    }

    #[test]
    fn a_down_primary_is_not_the_default() {
        // The audit's most conspicuous single-card assumption: `primary()`
        // read `devices[0]` whether or not that card answered, so the
        // shell's copy formats and the capture targets were read from a
        // renderer whose GPU was mid-reset. The default is the first card
        // that is online.
        assert_eq!(primary_index([true]), 0);
        assert_eq!(primary_index([false, true]), 1);
        assert_eq!(primary_index([false, true, true]), 1);
        assert_eq!(primary_index([true, true]), 0);
        // None online: the default still names `devices[0]`, which a live
        // session always has — this keeps the answer a real slot.
        assert_eq!(primary_index([false, false]), 0);
        assert_eq!(primary_index([false; 0]), 0);
    }

    #[test]
    fn an_unmapped_head_still_reserves_its_name() {
        use smithay::output::{PhysicalProperties, Subpixel};

        let properties = || PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Viewport".into(),
            model: "Test".into(),
            serial_number: "Unknown".into(),
        };
        let mapped = Output::new("DP-1".to_owned(), properties());
        // The disabled head and the mirror sink: present to the backend,
        // absent from the space, and still advertised under their name.
        let disabled = Output::new("DP-2".to_owned(), properties());

        let names = names_in_use(std::iter::once(&mapped), std::iter::once(&disabled));
        assert!(names.contains("DP-1"));
        assert!(
            names.contains("DP-2"),
            "an unmapped head's name is still taken"
        );
        assert_eq!(names.len(), 2);
    }

    /// The DRM frame and vblank paths walk external locker surfaces every
    /// frame. `state/frame_barriers.rs` has the same guard for the state-side
    /// walks; the backend was missed, and a locker that exited without
    /// unlocking left a destroyed `LockSurface` in the map until the
    /// housekeeping sweep. A render or vblank in that window walked a dead
    /// surface tree and panicked in Smithay's `lock_user_data` unwrap.
    ///
    /// `LockSurface` cannot be built in a unit test — its constructor is
    /// `pub(crate)` in Smithay — so the invariant is checked against the
    /// source the walks are written in, as the frame-barrier guard does.
    #[test]
    fn every_udev_lock_walk_keeps_the_live_ones() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        for (at, line) in source.lines().enumerate() {
            assert!(
                !line.contains(".lock_surfaces"),
                "udev.rs:{} walks lock_surfaces directly; use live_lock_surfaces()",
                at + 1
            );
        }
        assert!(
            source.matches("live_lock_surfaces()").count() >= 2,
            "both udev lock-surface walks must go through live_lock_surfaces()"
        );
    }

    /// The per-frame cost of the flip path, guarded against the source: the
    /// walks need a real space full of windows to measure, but their shape is
    /// checkable. `update_scanout_outputs` and the frame-callback walk used to
    /// iterate `space.elements()` — every window on the desktop, with surface
    /// tree locks, per output per submitted frame — and the vblank bookkeeping
    /// built a `String` name and hashed it into a name-keyed map every vblank.
    #[test]
    fn the_per_frame_walks_cover_only_their_own_output() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn update_scanout_outputs(")
            .expect("update_scanout_outputs in udev.rs");
        let rest = &source[start..];
        let end = rest
            .find("\n    /// A frame finished scanning out")
            .unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("self.space.elements_for_output(output)"),
            "update_scanout_outputs must walk only the output being drawn"
        );
        assert!(
            !body.contains("self.space.elements()"),
            "update_scanout_outputs must not walk the whole desktop"
        );
        // And the vblank record is keyed by id: a name here cost a String per
        // vblank and named a head rather than identifying one — a replugged
        // monitor would read its predecessor's flip record.
        assert!(
            source.contains("pub last_vblank_by_output: HashMap<OutputId, std::time::Instant>"),
            "the per-output vblank map must be keyed by OutputId, not by name"
        );
        assert!(
            source.contains("last_vblank_by_output.insert(id, now)"),
            "the vblank record must be written under the OutputId"
        );
    }

    /// A non-desktop connector was re-offered for lease on every rescan — udev
    /// Changed, install, reopen, settle. smithay's `add_connector` dedupes by
    /// handle, so nothing doubled on the wire, but the compositor kept no
    /// record of what it had offered and so reached past connectors a client
    /// was already driving under lease. Checked against the source: the path
    /// needs a `DrmLeaseState` and a non-desktop head, neither of which a unit
    /// test has.
    #[test]
    fn a_connector_is_offered_for_lease_once_and_never_while_leased() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("if leasable.contains(&connector.handle())")
            .expect("the lease offer site in udev.rs");
        let rest = &source[start..];
        let end = rest.find("continue;").unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("lease_offered"),
            "the offer must consult the record of what this card already offered"
        );
        assert!(
            body.contains("lease.connectors()"),
            "the offer must stand back from connectors an active lease holds"
        );
        assert!(
            body.contains("lease_offered.insert(connector.handle())"),
            "a successful offer has to be recorded per card"
        );
    }

    /// An empty DRM pass must re-arm the animated-cursor deadline.
    ///
    /// `arm_cursor_frame` only fired on a submitted flip. On a quiet
    /// desktop the only pending picture is the next cursor frame, so
    /// the pass that would have carried it comes back empty — no flip,
    /// no vblank, nothing to drive the next frame — and the spinner
    /// wedged until unrelated damage forced one. The empty arm of
    /// `render_frame`'s result now arms the deadline the frame it
    /// built carried, which is what lets `cursor_frame_tick` ask for
    /// the next frame when it comes due. Checked against the source:
    /// a DRM backend cannot be built in a unit test.
    #[test]
    fn an_empty_drm_pass_rearms_the_cursor_deadline() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source.find("fn render_pass").expect("render_pass");
        let rest = &source[start..];
        let empty_at = rest.find("nothing to draw").expect("the empty-pass arm");
        let body = &rest[empty_at..];
        let end = body
            .find("\n            Err(e)")
            .expect("the end of the empty arm");
        assert!(
            body[..end].contains("arm_cursor_frame(cursor_deadline)"),
            "an empty pass must re-arm the cursor deadline or the animation wedges"
        );

        // And the submitted arm still arms it — presented is what makes
        // the next frame due, so both arms must.
        assert!(
            rest.contains("self.arm_cursor_frame(cursor_deadline)"),
            "the submitted flip must still arm the next cursor frame"
        );
    }

    /// A bare hotplug preloads the cursor shapes for the new head's scale.
    ///
    /// `scan_device` maps outputs directly in the space, so neither
    /// `output_reshaped` nor a config replay — the two paths that call
    /// `preload_cursors` — ever runs for a monitor plugged in without a
    /// narrated reshape. Without the preload here the first frame on
    /// the new head that asks for a shape at its scale loads it on the
    /// render thread.
    #[test]
    fn a_bare_hotplug_preloads_cursors() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn scan_device(&mut self, index: usize) {")
            .expect("scan_device");
        let rest = &source[start..];
        let end = rest
            .find("fn finish_unplugged(")
            .expect("the end of scan_device");
        assert!(
            rest[..end].contains("self.preload_cursors()"),
            "a hotplug that maps an output directly must preload its cursor shapes"
        );
    }

    #[test]
    fn vulkan_to_gles_fallback_refreshes_feedback_and_globals() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let run_start = source.find("pub fn init(").expect("udev::init");
        let scan_start = source
            .find("fn scan_device(&mut self, index: usize) {")
            .expect("scan_device");
        let run_body = &source[run_start..scan_start];
        let connectors = run_body
            .find("state.on_connectors_changed();")
            .expect("on_connectors_changed in run");
        let bg = run_body
            .find("state.sync_primary_background_effects();")
            .expect("sync_primary_background_effects in run");
        let dmabuf = run_body
            .find("state.update_udev_dmabuf_feedback();")
            .expect("update_udev_dmabuf_feedback in run");
        let capture = run_body
            .find("state.update_capture_gpu();")
            .expect("update_capture_gpu in run");
        assert!(
            connectors < bg && connectors < dmabuf && connectors < capture,
            "globals must be published after the initial connector scan"
        );

        let end = source[scan_start..]
            .find("fn finish_unplugged(")
            .expect("end of scan_device");
        let scan_body = &source[scan_start..scan_start + end];
        assert!(
            scan_body.contains("device_feedback(&render_node, &mut renderer)"),
            "fallback must recompute device.feedback for the GLES renderer"
        );
        assert!(
            scan_body.contains("self.update_udev_dmabuf_feedback();")
                && scan_body.contains("self.update_capture_gpu();")
                && scan_body.contains("self.sync_primary_background_effects();"),
            "fallback on device 0 must refresh dmabuf, capture_gpu, and background effects"
        );
    }

    #[test]
    fn render_skips_early_when_session_is_inactive() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn render_output(&mut self, id: OutputId, advance_fades: bool)")
            .expect("render_output");
        let end = start
            + source[start..]
                .find("let frame = self.frame_for(")
                .expect("frame_for inside render");
        let body = &source[start..end];
        assert!(
            body.contains("!udev.active"),
            "render() must bail out early while the session is inactive"
        );
    }

    #[test]
    fn render_pass_reuses_output_name_and_known_id() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source.find("fn render_pass<R>").expect("render_pass");
        let end = start
            + source[start..]
                .find("fn render_frame_log")
                .unwrap_or(source.len() - start);
        let body = &source[start..end];
        assert!(
            body.contains("self.output_mirrors.contains_key(&output_name)")
                && body.contains("self.icc_cubes.contains_key(&output_name)")
                && body.contains("self.icc_cube_for(&output_name)"),
            "render_pass must reuse the single output_name binding for mirror/ICC lookups"
        );
        assert!(
            body.contains("self.presentation_feedback(udev, id, output, &rendered.states)"),
            "render_pass must forward its known OutputId into presentation_feedback"
        );
        let dmabuf_start = source
            .find("fn send_dmabuf_feedback(")
            .expect("send_dmabuf_feedback");
        let dmabuf_end = dmabuf_start
            + source[dmabuf_start..]
                .find("fn update_scanout_outputs(")
                .expect("end of send_dmabuf_feedback");
        assert!(
            !source[dmabuf_start..dmabuf_end].contains("udev.id_of(output)"),
            "send_dmabuf_feedback must use the passed OutputId rather than scanning with id_of"
        );
    }

    #[test]
    fn has_connector_skips_name_allocation_when_up() {
        let a = connector::Handle::from(std::num::NonZeroU32::new(1).unwrap());
        let b = connector::Handle::from(std::num::NonZeroU32::new(2).unwrap());
        let c = connector::Handle::from(std::num::NonZeroU32::new(3).unwrap());
        assert!(has_connector([a, b].into_iter(), b));
        assert!(!has_connector([a, b].into_iter(), c));
        assert!(!has_connector(std::iter::empty(), a));

        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn scan_device(&mut self, index: usize) {")
            .expect("scan_device");
        let end = start
            + source[start..]
                .find("fn finish_unplugged(")
                .expect("end of scan_device");
        let body = &source[start..end];
        let up_check = body
            .find("if has_connector(")
            .expect("has_connector early continue in scan_device");
        let name_after = body[up_check..]
            .find("let name = unique_connector_name(")
            .expect("unique_connector_name after has_connector");
        assert!(name_after > 0);
    }

    #[test]
    fn a_changed_event_while_paused_is_deferred_not_applied() {
        assert!(!changed_needs_rescan(true));
        assert!(changed_needs_rescan(false));
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("UdevEvent::Changed")
            .expect("Changed handler in udev.rs");
        let end = start
            + source[start..]
                .find("UdevEvent::Added")
                .expect("Added handler after Changed");
        let body = &source[start..end];
        assert!(
            body.contains("changed_needs_rescan(active)"),
            "the Changed handler must defer to the session-active check"
        );
        assert!(
            body.contains("pending_rescan = true"),
            "an event while paused must set the replay flag"
        );
        let active = &body[body.find("} else {").expect("active branch")..];
        let scan = active
            .find("on_connectors_changed()")
            .expect("active rescan");
        let restore = active
            .find("restore_output_layout()")
            .expect("active layout restore");
        let apply = active
            .find("apply_output_config()")
            .expect("active config apply");
        assert!(
            scan < restore && restore < apply,
            "an active Changed event scans, restores, then applies config"
        );
    }

    #[test]
    fn a_session_resume_replays_hotplug_before_drawing() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);

        let pause_start = source
            .find("pub fn on_session_paused")
            .expect("on_session_paused");
        let resume_start = source
            .find("pub fn on_session_resumed")
            .expect("on_session_resumed");
        let resume_end = resume_start
            + source[resume_start..]
                .find("/// Whether elements may be put on DRM planes")
                .expect("end of on_session_resumed");
        let pause = &source[pause_start..resume_start];
        let resume = &source[resume_start..resume_end];

        assert!(
            pause.contains("lease_session_action(true)")
                && pause.contains("lease.suspend()")
                && pause.contains("lease.resume::<ViewportState>()"),
            "pausing the session must suspend the card's drm-lease state"
        );
        assert!(
            resume.contains("lease_session_action(false)")
                && resume.contains("lease.resume::<ViewportState>()"),
            "resuming the session must resume the card's drm-lease state"
        );
        let scan = resume
            .find("self.on_connectors_changed()")
            .expect("resume rescan");
        let restore = resume
            .find("self.restore_output_layout()")
            .expect("resume layout restore");
        let apply = resume
            .find("self.apply_output_config()")
            .expect("resume config apply");
        let gamma = resume
            .find("self.restore_gamma()")
            .expect("resume gamma restore");
        let hdr = resume
            .find("self.restore_hdr()")
            .expect("resume hdr restore");
        let render = resume.find("self.render(id)").expect("resume render loop");
        assert!(
            scan < restore && restore < apply && apply < gamma && gamma < hdr && hdr < render,
            "resume must rescan, restore layout/config, then gamma/hdr, then draw"
        );

        let scan_start = source
            .find("fn scan_device(&mut self, index: usize) {")
            .expect("scan_device");
        let inactive_at = source[scan_start..]
            .find("if !udev.active {")
            .expect("inactive guard in scan_device");
        let inactive = &source[scan_start + inactive_at..];
        let inactive_end = inactive.find("return;").expect("inactive return");
        assert!(
            inactive[..inactive_end].contains("pending_rescan = true"),
            "a scan during pause must set pending_rescan"
        );
    }

    #[test]
    fn a_primary_gpu_change_refreshes_device_bound_globals() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let dmabuf_start = source
            .find("fn update_udev_dmabuf_feedback(")
            .expect("update_udev_dmabuf_feedback");
        let dmabuf_end = source[dmabuf_start..]
            .find("fn update_capture_gpu(")
            .expect("end of dmabuf feedback")
            + dmabuf_start;
        let dmabuf = &source[dmabuf_start..dmabuf_end];
        assert!(
            dmabuf.contains("udev.primary().render_node"),
            "dmabuf default feedback must name the online primary, not devices[0]"
        );
        assert!(
            !dmabuf.contains("udev.devices.first()"),
            "devices.first() names an offline slot after a primary removal"
        );

        let refresh_start = source
            .find("pub(crate) fn refresh_device_globals(")
            .expect("refresh_device_globals");
        let refresh_end = refresh_start
            + source[refresh_start..]
                .find("fn refresh_syncobj_state(")
                .expect("end of refresh_device_globals");
        let refresh = &source[refresh_start..refresh_end];
        assert!(
            refresh.contains("self.update_udev_dmabuf_feedback()")
                && refresh.contains("self.update_capture_gpu()")
                && refresh.contains("self.sync_primary_background_effects()")
                && refresh.contains("self.refresh_syncobj_state()"),
            "a primary change must refresh dmabuf, capture, background effects and syncobj"
        );

        let sync_start = source
            .find("fn refresh_syncobj_state(")
            .expect("refresh_syncobj_state");
        let sync_end = sync_start
            + source[sync_start..]
                .find("fn scan_device(")
                .expect("end of refresh_syncobj_state");
        let sync = &source[sync_start..sync_end];
        assert!(
            sync.contains("udev.syncobj_node != Some(node)")
                && sync.contains("DrmSyncobjState::new::<"),
            "syncobj state must be rebuilt when the primary render node changes"
        );

        let recovery = include_str!("recovery.rs");
        let recovery = recovery.split("#[cfg(test)]").next().unwrap_or(recovery);
        let removed_at = recovery.find("pub fn on_gpu_removed(").expect("removed");
        let removed_end = removed_at
            + recovery[removed_at..]
                .find("pub fn on_gpu_added(")
                .expect("end of on_gpu_removed");
        let removed = &recovery[removed_at..removed_end];
        let offline = removed.find("device.online = false").expect("offline");
        let refresh = removed
            .find("self.refresh_device_globals()")
            .expect("refresh on removal");
        assert!(
            offline < refresh,
            "globals are recomputed after the removed slot is marked offline"
        );

        let install_at = recovery.find("fn install_device(").expect("install_device");
        let install_end = install_at
            + recovery[install_at..]
                .find("fn unwatch_device(")
                .expect("end of install_device");
        let install = &recovery[install_at..install_end];
        assert!(
            install.contains("self.refresh_device_globals()"),
            "installing/replacing a GPU must refresh the primary-bound globals"
        );
        assert!(
            install.contains("cross_gpu_copies.remove_device(slot)"),
            "replacing a slot must purge cached shadows for the old card"
        );
    }

    #[test]
    fn scan_reserves_crtcs_held_by_drm_leases() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn scan_device(&mut self, index: usize) {")
            .expect("scan_device");
        let end = start
            + source[start..]
                .find("fn finish_unplugged(")
                .expect("end of scan_device");
        let body = &source[start..end];
        let taken = body.find("let mut taken").expect("taken set");
        let leased = body
            .find("leases_on(card)")
            .expect("scan must reserve CRTCs held by leases");
        assert!(
            body[leased..].contains(".crtcs()") && taken < leased,
            "leased CRTCs must extend the taken set used by free_crtc"
        );

        // A connector that turned non-desktop is dropped from the drivable
        // live set before the lease offer, so its Surface goes away.
        let live = body.find("let live:").expect("live connector set");
        let lease_offer = body
            .find("if leasable.contains(&connector.handle())")
            .expect("lease offer site");
        assert!(
            live < lease_offer && body[live..lease_offer].contains("!leasable.contains(handle)"),
            "a non-desktop connector with a live Surface must be unplugged"
        );
    }

    #[test]
    fn a_secondary_gpu_that_cannot_open_is_retried() {
        let source = include_str!("udev.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let init_start = source.find("pub fn init(").expect("udev::init");
        let scan_start = source
            .find("fn scan_device(&mut self, index: usize) {")
            .expect("scan_device");
        let init = &source[init_start..scan_start];
        assert!(
            init.contains("pending_adds.push(PendingAdd")
                && init.contains("pending_add_position(")
                && init.contains("state.watch_gpus()"),
            "a secondary GPU whose first open fails must be queued for the watchdog"
        );
    }
}
