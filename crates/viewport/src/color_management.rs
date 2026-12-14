// SPDX-License-Identifier: GPL-3.0-or-later
//
// wp_color_management_v1.
//
// Smithay has no handler for this, so it is written here against the wire
// bindings in wayland-protocols, which Smithay already depends on with the
// `staging` feature.
//
// What it does: a client describes what its buffers actually contain — the
// transfer function, the primaries, the luminance its white was authored
// against — and the compositor stores that per surface. The renderer then
// converts each surface into the output's space instead of assuming everything
// is sRGB. Assuming is the status quo, and it is why HDR content on most
// compositors looks either washed out or oversaturated.
//
// The parametric path is implemented, and so is the display side of an ICC
// profile: `icc.rs` reads a matrix-and-curve profile's transform backwards, a
// LUT profile's PCS-to-device table forwards, and inverts the pipeline at bake
// time when the profile carries only device-to-PCS tables: the 3D CLUT solved
// with Newton on the tetrahedral interpolant, bounded bisection as the
// fallback. `render_pass` hands the resulting cube to the renderer, which
// samples it after the parametric conversion. Either PCS is read, `XYZ ` or
// `Lab `; a profile that cannot be read whole or inverted is refused rather
// than half-read, and the log names the rule that refused it.
//
// What no image description can carry, and this file therefore does not do:
// automatic HDR switching (Hyprland's `render:cm_auto_hdr`) and tone mapping.
// Those are compositor policy, not a client's statement about its buffers.

use std::sync::Mutex;

use smithay::output::{Output, WeakOutput};
use smithay::reexports::wayland_protocols::wp::color_management::v1::server::{
    wp_color_management_output_v1::{self, WpColorManagementOutputV1},
    wp_color_management_surface_feedback_v1::{self, WpColorManagementSurfaceFeedbackV1},
    wp_color_management_surface_v1::{self, WpColorManagementSurfaceV1},
    wp_color_manager_v1::{
        self, Feature, Primaries as WirePrimaries, RenderIntent,
        TransferFunction as WireTransferFunction, WpColorManagerV1,
    },
    wp_image_description_creator_params_v1::{self, WpImageDescriptionCreatorParamsV1},
    wp_image_description_info_v1::WpImageDescriptionInfoV1,
    wp_image_description_v1::{self, WpImageDescriptionV1},
};
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::wayland::compositor::with_states;

pub use viewport_vulkan::color::SurfaceColor;
use viewport_vulkan::color::{Description, Primaries, TransferFunction};

/// The version of the protocol this implements.
///
/// Three, and the difference is not decoration. `create_windows_bt2100` is a
/// version 3 request, and it is the one Wine asks for to say "this surface
/// carries an HDR10 swapchain, hand it to the display unadjusted". A client
/// binds the global at the version it is offered, so a compositor that binds
/// at one gives every Wine client a manager that cannot be asked for it — and
/// Wine, not the compositor, is what decides whether a game is even offered an
/// HDR mode. See `supported_feature` in `bind` for the other half.
pub(crate) const VERSION: u32 = 3;

/// Everything the compositor holds for colour management.
#[derive(Debug)]
pub struct ColorManagementState {
    /// Absent when `render:cm_enabled` is off: the global is never advertised,
    /// so a client cannot describe its buffers and the parametric conversion
    /// is all there is. Hyprland needs a restart for the setting, and so does
    /// this — a global cannot be taken back from clients that already bound it.
    _global: Option<smithay::reexports::wayland_server::backend::GlobalId>,
    /// The per-output objects clients hold.
    ///
    /// Kept because the protocol gives a client no way to notice on its own:
    /// it fetches the output's image description once, when it connects, and
    /// only asks again if it is told the description changed. Without this
    /// list an output switched into HDR stays SDR to every client already
    /// running — and to every client started afterwards, since nothing else
    /// consulted the output's state either.
    outputs: Vec<OutputObject>,
    /// The live per-surface objects clients hold.
    ///
    /// The protocol allows at most one for a given `wl_surface`, and the
    /// second request is the `surface_exists` error; the list is also what
    /// stops an object whose surface has gone from claiming the surface
    /// again.
    surfaces: Vec<(WpColorManagementSurfaceV1, WlSurface)>,
    /// The per-surface feedback objects, for the same reason.
    feedback: Vec<Feedback>,
}

/// One client's output object, and the output global it describes.
///
/// The protocol ties the object to the output global, not to the `wl_output`
/// resource the client named it with: destroying that resource has no
/// impact. The description is therefore resolved from a `WeakOutput` taken
/// when the object was made, and the `WlOutput` is held only so
/// `image_description_changed` can still be followed by `wl_output.done`
/// while the client has the resource.
#[derive(Debug)]
struct OutputObject {
    object: WpColorManagementOutputV1,
    wl_output: WlOutput,
    /// `None` when the object was made for an output the compositor no
    /// longer had: the object is inert from birth, and a description asked
    /// of it must fail with `no_output`.
    output: Option<WeakOutput>,
}

/// The output an output object currently describes, if it still exists.
fn described_output(output: Option<&WeakOutput>) -> Option<Output> {
    output.and_then(WeakOutput::upgrade)
}

/// One client's feedback object, and the last answer it was given.
#[derive(Debug)]
struct Feedback {
    object: WpColorManagementSurfaceFeedbackV1,
    surface: WlSurface,
    /// The identity last announced, so an unchanged answer is not re-sent.
    /// A client is entitled to fetch a new description on every event, and
    /// this runs on every layout.
    last: Option<u64>,
    /// The version this object was made at, which picks between the
    /// single-number `preferred_changed` and version 2's `preferred_changed2`.
    /// Stored rather than read off the object at send time because the answer
    /// has to be the same one the client's listener is built for.
    version: u32,
}

impl ColorManagementState {
    pub fn new<D>(display: &DisplayHandle, enabled: bool) -> Self
    where
        D: GlobalDispatch<WpColorManagerV1, ()> + 'static,
    {
        Self {
            _global: enabled.then(|| display.create_global::<D, WpColorManagerV1, _>(VERSION, ())),
            outputs: Vec::new(),
            surfaces: Vec::new(),
            feedback: Vec::new(),
        }
    }

    /// Drop the objects whose client has gone.
    fn reap(&mut self) {
        self.outputs.retain(|entry| entry.object.is_alive());
        self.surfaces
            .retain(|(object, surface)| object.is_alive() && surface.is_alive());
        self.feedback
            .retain(|entry| feedback_usable(entry.object.is_alive(), entry.surface.is_alive()));
    }
}

/// Whether a feedback object can still be used.
///
/// The protocol makes the object inert — not destroyed — when its `wl_surface`
/// goes away, and Smithay removes that surface's private data at the same
/// time. Reaching back into it through `with_states`/`get_parent` then unwraps
/// `None`, so both the notification walk and the requests have to ignore an
/// entry whose surface is gone. Split out so the rule is testable without a
/// compositor.
fn feedback_usable(object_alive: bool, surface_alive: bool) -> bool {
    object_alive && surface_alive
}

/// Map the protocol's named transfer function onto ours.
///
/// Returns `None` for the ones this renderer has no curve for. Saying so is
/// the point: the alternative is silently substituting sRGB, which produces a
/// picture that looks fine and is wrong.
pub fn transfer_from_wire(wire: WireTransferFunction) -> Option<TransferFunction> {
    Some(match wire {
        WireTransferFunction::ExtLinear => TransferFunction::Linear,
        // Three names, one curve. `compound_power_2_4` is what the protocol
        // renamed sRGB's encoding to at version 2, when `srgb` and `ext_srgb`
        // were deprecated for being ambiguous; the curve IEC 61966-2-1 defines
        // is the one this renderer has always called sRGB, so the three decode
        // through it. Nothing else maps — a curve substituted here is a
        // picture that looks right and is not.
        WireTransferFunction::Srgb
        | WireTransferFunction::ExtSrgb
        | WireTransferFunction::CompoundPower24 => TransferFunction::Srgb,
        WireTransferFunction::Gamma22 => TransferFunction::Gamma22,
        WireTransferFunction::Gamma28 => TransferFunction::Gamma28,
        WireTransferFunction::St2084Pq => TransferFunction::Pq,
        WireTransferFunction::Hlg => TransferFunction::Hlg,
        // BT.1886 is a display curve rather than an encoding one; treating it
        // as gamma 2.4 is close but not right, so it waits until there is
        // something to check the difference against.
        _ => return None,
    })
}

/// Map the protocol's named primaries onto ours.
pub fn primaries_from_wire(wire: WirePrimaries) -> Option<Primaries> {
    Some(match wire {
        WirePrimaries::Srgb => Primaries::SRGB,
        WirePrimaries::Bt2020 => Primaries::BT2020,
        WirePrimaries::DisplayP3 => Primaries::DISPLAY_P3,
        WirePrimaries::AdobeRgb => Primaries::ADOBE_RGB,
        // PAL, NTSC, DCI-P3 with its own white point, CIE XYZ. Each needs
        // either different chromaticities or a chromatic adaptation this
        // renderer does not do yet.
        _ => return None,
    })
}

/// The named transfer functions this compositor advertises to a client bound
/// at `version`.
///
/// Version 2 deprecated `srgb` and `ext_srgb` — one name for a curve that is
/// not always the same one — and gave the sRGB encoding its own name,
/// `compound_power_2_4`. A client bound at two or later must not be offered the
/// deprecated pair, so it is offered the name that replaced them, and one
/// bound at one is offered the names that exist at one. The curve behind them
/// is the same either way.
pub fn supported_transfer_functions(version: u32) -> Vec<WireTransferFunction> {
    let mut functions = vec![
        WireTransferFunction::ExtLinear,
        WireTransferFunction::Gamma22,
        WireTransferFunction::Gamma28,
        WireTransferFunction::St2084Pq,
        WireTransferFunction::Hlg,
    ];
    if version >= 2 {
        functions.push(WireTransferFunction::CompoundPower24);
    } else {
        functions.push(WireTransferFunction::Srgb);
        functions.push(WireTransferFunction::ExtSrgb);
    }
    functions
}

/// The named primaries this compositor advertises.
pub fn supported_primaries() -> &'static [WirePrimaries] {
    &[
        WirePrimaries::Srgb,
        WirePrimaries::Bt2020,
        WirePrimaries::DisplayP3,
        WirePrimaries::AdobeRgb,
    ]
}

/// The features offered to a client bound at `version`.
///
/// Split out because the rule is a version rule, not a list: a feature is only
/// advertised when the request behind it exists in the client's version, or
/// the client is offered something it cannot ask for. `windows_bt2100` is the
/// case that matters — `create_windows_bt2100` is a version 3 request, and
/// Wine binds this global at whatever it is offered and calls exactly the
/// requests the features name.
///
/// The two Windows descriptions are not a convenience. Wine reads
/// `windows_scrgb` as the answer to "can this display do HDR at all", and
/// Proton runs on Wine: with the feature missing, every output reports no
/// HDR, `DXGI_OUTPUT_DESC1::ColorSpace` stays sRGB, and a game's HDR setting
/// is never offered — however capable the monitor, the driver and this
/// compositor are. `windows_bt2100` is the same answer for an HDR10
/// swapchain, which is what a Proton game actually presents.
///
/// Every entry has to pass `feature_is_honoured`: the advertisement is a
/// promise that the request behind the feature will be carried out, and the
/// creator-params handler refuses `set_primaries` and `set_tf_power` with
/// `UnsupportedFeature` — which kills the client's connection. A client picks
/// from what is advertised, so offering a request that would then be refused
/// is worse than not offering it.
fn supported_features(version: u32) -> Vec<Feature> {
    let mut features = vec![
        Feature::Parametric,
        Feature::SetLuminances,
        Feature::WindowsScrgb,
    ];
    if version >= 3 {
        features.push(Feature::WindowsBt2100);
    }
    debug_assert!(
        features.iter().all(|feature| feature_is_honoured(*feature)),
        "a feature is advertised that no handler honours: {features:?}"
    );
    features
}

/// Whether a request the feature names is actually carried out.
///
/// The other half of `supported_features`, and deliberately a separate
/// function: the advertisement is a list and the handlers are `match` arms, so
/// the two can only drift apart where someone edits one without the other.
/// This is the table that says which side is true, and the test
/// `nothing_is_advertised_that_would_be_refused` holds the list to it.
///
/// `SetPrimaries` is the case this exists for. `Request::SetPrimaries` — an
/// arbitrary set of chromaticities — posts `UnsupportedFeature` and is not
/// implemented; only the named primaries in `supported_primaries()` are.
///
/// Nothing that reads this global needs the bit. Upstream `winewayland.drv`
/// reaches HDR through `create_windows_scrgb` and `create_windows_bt2100`
/// alone, and its `color_manager_supported_feature` watches only those two
/// features; its `supported_primaries` and `supported_named_tf` handlers are
/// empty. The `proton_10.0` and `proton_11.0` branches carry no colour
/// management in that driver at all, and the GE-Proton 10-34 and
/// Proton-CachyOS binaries installed here hold no reference to the parametric
/// creator anywhere in their driver code — the descriptions they build are
/// the pre-defined Windows ones. Advertising only the primaries we accept is
/// not an option either: the protocol gives a client no way to discover a
/// subset, so it would still be told `set_primaries` works.
fn feature_is_honoured(feature: Feature) -> bool {
    match feature {
        Feature::Parametric | Feature::SetLuminances => true,
        Feature::WindowsScrgb | Feature::WindowsBt2100 => true,
        // No creator-params handler accepts these: `set_tf_power` and
        // `set_primaries` post `UnsupportedFeature`, and `create_icc_creator`
        // does too.
        Feature::IccV2V4 | Feature::SetPrimaries | Feature::SetTfPower => false,
        // Mastering metadata describes a target volume for tone mapping,
        // which this renderer does not do, so the features that would promise
        // it are not offered — and the requests behind them are refused with
        // `unsupported_feature` rather than accepted as no-ops.
        Feature::SetMasteringDisplayPrimaries | Feature::ExtendedTargetVolume => false,
        // A feature this version of the protocol does not name: nothing here
        // honours it, so it is not advertised.
        _ => false,
    }
}

/// The primary colour volume's luminance range, in cd/m².
///
/// `set_luminances` states all three numbers the protocol names, and this
/// keeps the two that describe the volume as well as the reference white:
/// reporting a description's maximum as its reference white is what told an
/// HLG client its stream had no headroom to aim at, because HLG's reference
/// white and its implied maximum are not the same number.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LuminanceRange {
    /// The minimum display emission, in cd/m².
    pub min: f32,
    /// The primary colour volume's maximum, in cd/m².
    pub max: f32,
}

/// Whether `set_luminances`' three arguments satisfy the protocol's own
/// constraint: "If 'max_lum' or 'reference_lum' are less than or equal to
/// 'min_lum', the protocol error invalid_luminance is raised."
///
/// The three arrive in different units — the minimum in ten-thousandths of a
/// cd/m², the other two in whole cd/m² — so they are compared in cd/m² as
/// f64. Scaling the whole numbers up to ten-thousandths instead overflows a
/// u32 above about 429,000 cd/m², which a client is free to send.
///
/// A reference white *above* the maximum is legal and is the one ordering the
/// check must not refuse: the protocol says reaching it "requires the
/// extended_target_volume feature support", not that the request is invalid.
fn luminances_are_valid(min_lum: u32, max_lum: u32, reference_lum: u32) -> bool {
    let min_cdm2 = min_lum as f64 / 10_000.0;
    max_lum as f64 > min_cdm2 && reference_lum as f64 > min_cdm2
}

/// Parameters accumulated by a parametric creator.
///
/// Every field starts unset because the protocol makes it an error to set one
/// twice, and an error to create a description without the mandatory ones.
#[derive(Debug, Default)]
pub struct CreatorParams {
    pub transfer: Option<TransferFunction>,
    pub primaries: Option<Primaries>,
    /// The luminance the client's white was authored against, in cd/m².
    pub reference_luminance: Option<f32>,
    /// The range around that reference white, when the client stated one.
    pub luminance_range: Option<LuminanceRange>,
}

// There is deliberately no "already used" flag on a parametric creator. The
// protocol's `create` request is its own destructor — it consumes the creator
// — and this version of color-management-v1 defines no `already_used` error
// for the object, so a client using one twice is a use-after-destroy that
// wayland-server rejects before this code is reached.

/// The colour state a client has set, tracked inside Smithay's per-surface
/// `cached_state` so blocked/synchronized surface transactions keep their own
/// commit snapshot instead of reading newer uncommitted requests.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CachedSurfaceColor {
    pub description: Option<Description>,
}

impl smithay::wayland::compositor::Cacheable for CachedSurfaceColor {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        *self
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

#[derive(Debug, Default)]
struct ColorHookRegistered;

/// Park "no image description" for the next commit.
///
/// The effect of both `unset_image_description` and `destroy`. Unsetting is
/// double-buffered like any other surface state, so the renderer keeps the
/// description it has until the client commits the state that drops it.
fn park_unset_colour(surface: &WlSurface) {
    with_states(surface, |states| {
        states
            .cached_state
            .get::<CachedSurfaceColor>()
            .pending()
            .description = None;
    });
}

/// Move a surface's committed cached colour into its live colour.
///
/// Runs from the post-commit hook when the surface's transaction lands, so
/// blocked or synchronized commits see the snapshot from their own commit
/// rather than later uncommitted requests.
fn apply_pending_colour(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        let committed = states
            .cached_state
            .get::<CachedSurfaceColor>()
            .current()
            .description;
        states
            .data_map
            .insert_if_missing_threadsafe(SurfaceColor::default);
        let Some(color) = states.data_map.get::<SurfaceColor>() else {
            return false;
        };
        let Ok(mut slot) = color.0.lock() else {
            return false;
        };
        let changed = *slot != committed;
        *slot = committed;
        if changed {
            tracing::debug!("surface colour description is now {committed:?}");
        }
        changed
    })
}

/// Whether a description says its content is HDR.
///
/// PQ is HDR by construction — absolute, with 1.0 worth 10,000 cd/m². HLG is
/// HDR too even though it is relative: it exists to carry more than SDR can
/// show, and it is what broadcast HDR is encoded with, so a fullscreen client
/// using it wants the same switch a PQ one does. Everything else here is an
/// SDR encoding, possibly wide-gamut — sRGB, a power curve, or the linear
/// extended light scRGB uses — and wide gamut is not a reason to relight a
/// screen.
///
/// `TransferFunction::is_absolute` is not this question: it is about whether a
/// curve's code words are an absolute luminance (used where the renderer has
/// to divide one description's light by another's), and HLG fails it while
/// still being HDR content.
pub(crate) fn is_hdr(description: Description) -> bool {
    matches!(
        description.transfer,
        TransferFunction::Pq | TransferFunction::Hlg
    )
}

/// Whether a description may be asked what it is made of.
///
/// The protocol allows `get_information` on the descriptions this compositor
/// builds, and on the one it answers for an output. The two well-known Windows
/// descriptions forbid it: their whole point is a signal handed over
/// unexamined, and their contents are defined by the protocol rather than
/// measured. Asking anyway is `no_information`, not a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Information {
    Allowed,
    Forbidden,
}

/// A created image description, or the reason it could not be created.
#[derive(Debug)]
pub struct ImageDescription {
    pub description: Mutex<Option<Description>>,
    /// Whether `get_information` is allowed on this object.
    pub information: Information,
    /// The primary colour volume's range the client stated, in cd/m².
    ///
    /// `None` for every description this compositor mints itself — the two
    /// Windows ones and an output's — because nothing stated a range for
    /// those and the curve's own implied values are the truth about them.
    pub luminances: Option<LuminanceRange>,
}

/// The identity assigned to a description, which clients use to tell whether
/// two descriptions are the same without comparing their contents.
///
/// Monotonic and never reused, because the protocol requires a given identity
/// to always mean the same description. 64-bit, because that is the width the
/// protocol gives it: `ready2` and `preferred_changed2` carry it as a high/low
/// pair, and identities only start over when the whole 64-bit space is spent.
/// A 32-bit counter has to saturate at `u32::MAX`, and every description
/// minted from then on shares the last identity — which is the same failure a
/// wrap has, one value at a time. Identity 0 is reserved by the protocol, so
/// the counter starts above it.
pub fn next_identity() -> u64 {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    next_identity_from(&NEXT)
}

/// The same, from an explicit counter, so the saturation is testable.
fn next_identity_from(counter: &std::sync::atomic::AtomicU64) -> u64 {
    use std::sync::atomic::Ordering;
    loop {
        let current = counter.load(Ordering::Relaxed);
        let Some(next) = current.checked_add(1) else {
            // At `u64::MAX` there is no unused value left; staying there
            // reuses one identity, where wrapping would reuse every one of
            // them and land on the reserved 0 first.
            return current;
        };
        if counter
            .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            // A version 1 client is sent the low half as the whole identity,
            // and 0 is invalid there. Spending a value whose low half is zero
            // costs one identity per four billion and keeps the deprecated
            // events from ever carrying the reserved number.
            if current as u32 == 0 {
                continue;
            }
            return current;
        }
    }
}

/// The two halves of an identity, in the order the 64-bit events take them.
fn identity_halves(identity: u64) -> (u32, u32) {
    ((identity >> 32) as u32, identity as u32)
}

/// The 32-bit form a version 1 client is sent.
///
/// Version 1's `ready` and `preferred_changed` carry the low half alone, and
/// only promise it is valid while the object is alive — which the allocator's
/// low-half rule above keeps true, since it never hands out a zero.
fn identity32(identity: u64) -> u32 {
    identity as u32
}

// ---------------------------------------------------------------------------
// Protocol plumbing
//
// Implemented directly on ViewportState rather than behind a generic delegate:
// this is the compositor's own code, and the delegate dance exists to make a
// handler reusable across compositors, which this one is not.
// ---------------------------------------------------------------------------

use crate::state::ViewportState;

impl GlobalDispatch<WpColorManagerV1, ()> for ViewportState {
    fn bind(
        _state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<WpColorManagerV1>,
        _global: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let manager = data_init.init(resource, ());

        // A client picks from what is advertised, so advertising something
        // that would then be rejected at create time is worse than not
        // advertising it.
        manager.supported_intent(RenderIntent::Perceptual);
        for feature in supported_features(manager.version()) {
            manager.supported_feature(feature);
        }
        for transfer in supported_transfer_functions(manager.version()) {
            manager.supported_tf_named(transfer);
        }
        for primaries in supported_primaries() {
            manager.supported_primaries_named(*primaries);
        }
        manager.done();
    }
}

impl Dispatch<WpColorManagerV1, ()> for ViewportState {
    fn request(
        state: &mut Self,
        _client: &Client,
        manager: &WpColorManagerV1,
        request: wp_color_manager_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_color_manager_v1::Request::CreateParametricCreator { obj } => {
                data_init.init(obj, Mutex::new(CreatorParams::default()));
            }

            wp_color_manager_v1::Request::GetSurface { id, surface } => {
                state.color_management.reap();
                if state
                    .color_management
                    .surfaces
                    .iter()
                    .any(|(_, held)| held == &surface)
                {
                    // One object per surface is the protocol's rule, and the
                    // client that breaks it gets the error rather than a
                    // second object sharing the same pending state.
                    manager.post_error(
                        wp_color_manager_v1::Error::SurfaceExists,
                        "a colour management surface already exists for this surface",
                    );
                    let _ = id;
                    return;
                }
                let object = data_init.init(id, surface.clone());
                state
                    .color_management
                    .surfaces
                    .push((object, surface.clone()));
                // Colour state is double-buffered: the set/unset requests
                // below park into `PendingSurfaceColor`, and this hook —
                // once per surface, on its first colour-management object —
                // swaps the parked value in when the client commits.
                let first = with_states(&surface, |states| {
                    states
                        .data_map
                        .insert_if_missing_threadsafe(ColorHookRegistered::default)
                });
                if first {
                    smithay::wayland::compositor::add_post_commit_hook::<ViewportState, _>(
                        &surface,
                        |state, _, surface| {
                            if apply_pending_colour(surface) {
                                // What the surface contains just changed, and
                                // the window may already be fullscreen: ask
                                // the loop whether a screen should follow it
                                // into HDR, or out of it.
                                state.auto_hdr_pending = true;
                            }
                        },
                    );
                }
            }

            wp_color_manager_v1::Request::CreateIccCreator { obj } => {
                // Advertised nowhere, so a well-behaved client will not ask.
                // Refusing beats accepting a profile and ignoring it.
                manager.post_error(
                    wp_color_manager_v1::Error::UnsupportedFeature,
                    "ICC profiles are not supported",
                );
                let _ = obj;
            }

            // Both of these hand back the description the compositor renders
            // into. Answering with the truth costs nothing; posting an error
            // would kill the connection of any client that merely asks, which
            // is what `wayland-info` does on startup.
            //
            // Both are kept, with what they were asked about: the description
            // depends on which output is involved, and the client has to be
            // told when that output changes.
            wp_color_manager_v1::Request::GetSurfaceFeedback { id, surface } => {
                let object = data_init.init(id, surface.clone());
                state.color_management.reap();
                state.color_management.feedback.push(Feedback {
                    version: object.version(),
                    object,
                    surface,
                    last: None,
                });
            }

            wp_color_manager_v1::Request::GetOutput { id, output } => {
                let object = data_init.init(id, output.clone());
                // Resolve the global now, while the client's wl_output is
                // there to name it. Releasing that resource later must not
                // change the answer, per the protocol.
                let described = Output::from_resource(&output).map(|output| output.downgrade());
                state.color_management.reap();
                state.color_management.outputs.push(OutputObject {
                    object,
                    wl_output: output,
                    output: described,
                });
            }

            // The two well-known Windows descriptions. Pre-defined, so there
            // is nothing for a client to set and nothing to validate; both
            // map onto a description this renderer already converts.
            wp_color_manager_v1::Request::CreateWindowsScrgb { image_description } => {
                send_description(
                    image_description,
                    windows_scrgb_description(),
                    Information::Forbidden,
                    None,
                    data_init,
                );
            }

            wp_color_manager_v1::Request::CreateWindowsBt2100 {
                image_description, ..
            } => {
                send_description(
                    image_description,
                    windows_bt2100_description(),
                    Information::Forbidden,
                    None,
                    data_init,
                );
            }

            // Version 2's way of asking for the description behind a
            // reference another protocol made. Nothing this compositor
            // implements creates one, so there is nothing to hand back —
            // a failed description rather than a silently never-ready object
            // a client would wait on forever.
            wp_color_manager_v1::Request::GetImageDescription {
                image_description,
                reference,
            } => {
                let _ = reference;
                send_failed_description(
                    image_description,
                    wp_image_description_v1::Cause::Unsupported,
                    "this compositor creates no image description references",
                    data_init,
                );
            }

            wp_color_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionCreatorParamsV1, Mutex<CreatorParams>> for ViewportState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        creator: &WpImageDescriptionCreatorParamsV1,
        request: wp_image_description_creator_params_v1::Request,
        params: &Mutex<CreatorParams>,
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use wp_image_description_creator_params_v1::{Error, Request};

        let mut params = match params.lock() {
            Ok(params) => params,
            Err(_) => return,
        };

        match request {
            Request::SetTfNamed { tf } => {
                if params.transfer.is_some() {
                    creator.post_error(Error::AlreadySet, "the transfer function is already set");
                    return;
                }
                let Ok(tf) = tf.into_result() else {
                    creator.post_error(Error::InvalidTf, "unknown transfer function");
                    return;
                };
                // Only the names this client was actually offered. Version 2
                // renamed the sRGB curve to `compound_power_2_4` and stopped
                // advertising `srgb` and `ext_srgb`; a raw number is free to
                // carry any of the three whatever the client bound at, and
                // accepting one that was never advertised builds a
                // description out of a name its protocol version does not
                // define. The protocol makes that `invalid_tf`.
                if !supported_transfer_functions(creator.version()).contains(&tf) {
                    creator.post_error(
                        Error::InvalidTf,
                        "the transfer function was not advertised to this client",
                    );
                    return;
                }
                let Some(transfer) = transfer_from_wire(tf) else {
                    creator.post_error(Error::InvalidTf, "unsupported transfer function");
                    return;
                };
                params.transfer = Some(transfer);
            }

            Request::SetPrimariesNamed { primaries } => {
                if params.primaries.is_some() {
                    creator.post_error(Error::AlreadySet, "the primaries are already set");
                    return;
                }
                let Ok(primaries) = primaries.into_result() else {
                    creator.post_error(Error::InvalidPrimariesNamed, "unknown primaries");
                    return;
                };
                let Some(mapped) = primaries_from_wire(primaries) else {
                    creator.post_error(Error::InvalidPrimariesNamed, "unsupported primaries");
                    return;
                };
                params.primaries = Some(mapped);
            }

            Request::SetLuminances {
                min_lum,
                max_lum,
                reference_lum,
            } => {
                if params.luminance_range.is_some() {
                    creator.post_error(Error::AlreadySet, "the luminances are already set");
                    return;
                }
                // The protocol's own constraint, in its own words: "If
                // 'max_lum' or 'reference_lum' are less than or equal to
                // 'min_lum', the protocol error invalid_luminance is raised."
                //
                // What the old check compared was `reference_lum > max_lum`,
                // which is the one ordering the protocol allows: a reference
                // white above the volume's maximum is legal and is what the
                // `extended_target_volume` feature is for. It also never
                // looked at the minimum against the reference white, so
                // `reference_lum == 0` — a reference white of no light at
                // all — was accepted.
                if !luminances_are_valid(min_lum, max_lum, reference_lum) {
                    creator.post_error(
                        Error::InvalidLuminance,
                        "the maximum and the reference white must both exceed the minimum",
                    );
                    return;
                }
                params.reference_luminance = Some(reference_lum as f32);
                params.luminance_range = Some(LuminanceRange {
                    min: (min_lum as f64 / 10_000.0) as f32,
                    max: max_lum as f32,
                });
            }

            Request::SetTfPower { .. } => {
                creator.post_error(
                    Error::UnsupportedFeature,
                    "arbitrary power curves are not supported",
                );
            }
            Request::SetPrimaries { .. } => {
                creator.post_error(
                    Error::UnsupportedFeature,
                    "arbitrary primaries are not supported",
                );
            }
            Request::SetMasteringDisplayPrimaries { .. }
            | Request::SetMasteringLuminance { .. } => {
                // The protocol gates these two on
                // `feature.set_mastering_display_primaries`: "This request can
                // be used if the compositor advertises ... Otherwise this
                // request raises the protocol error unsupported_feature." The
                // feature is not advertised, because honouring it means tone
                // mapping a target volume this renderer does not tone map, and
                // a feature bit is a promise about what the other end of it
                // does. Accepting the request as a no-op while refusing to
                // advertise the feature is the mismatch a client cannot see:
                // it gets no error, so it believes the mastering volume is in
                // effect.
                creator.post_error(
                    Error::UnsupportedFeature,
                    "mastering display metadata is not supported",
                );
            }
            Request::SetMaxCll { .. } | Request::SetMaxFall { .. } => {
                // Unlike the pair above, these carry no feature gate in the
                // protocol — every compositor may be sent them — and they are
                // content light levels rather than a claim about the volume.
                // This compositor does not tone map, so there is nothing they
                // would change; they are accepted and left out of the
                // description rather than refused, which would take the
                // connection of a client that is allowed to send them.
            }

            Request::Create { image_description } => {
                // The two mandatory ones. The protocol says incomplete
                // parameters are an error rather than a set of defaults.
                let (Some(transfer), Some(primaries)) = (params.transfer, params.primaries) else {
                    creator.post_error(
                        Error::IncompleteSet,
                        "a transfer function and primaries are both required",
                    );
                    return;
                };

                let description = Description {
                    transfer,
                    primaries,
                    reference_luminance: params
                        .reference_luminance
                        .unwrap_or(Description::default().reference_luminance),
                };

                send_description(
                    image_description,
                    description,
                    Information::Allowed,
                    params.luminance_range,
                    data_init,
                );
            }

            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionV1, ImageDescription> for ViewportState {
    fn request(
        state: &mut Self,
        _client: &Client,
        description: &WpImageDescriptionV1,
        request: wp_image_description_v1::Request,
        data: &ImageDescription,
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_image_description_v1::Request::GetInformation { information } => {
                // Readiness first, because the protocol puts it first: an
                // object that is not ready may only be destroyed, and every
                // request on it is `not_ready` — a description that failed is
                // that, whatever it would have said about information.
                let Some(held) = data.description.lock().ok().and_then(|held| *held) else {
                    description.post_error(
                        wp_image_description_v1::Error::NotReady,
                        "this description failed and carries no information",
                    );
                    return;
                };
                // Then the descriptions that are ready but are not this
                // compositor's to explain: the protocol's two well-known
                // Windows encodings forbid `get_information`, and asking is
                // `no_information` rather than a description the client was
                // never promised.
                if data.information == Information::Forbidden {
                    description.post_error(
                        wp_image_description_v1::Error::NoInformation,
                        "this image description does not allow get_information",
                    );
                    return;
                }
                let info = data_init.init(information, ());
                // The info object is made at its parent's version, and that is
                // what decides between the transfer function names version 2
                // deprecated and the one that replaced them.
                let version = info.version();
                let stated = data.luminances;
                // The description is sent here, inside the request that asked
                // for it, and that matters: `wl_display.sync` has its own
                // `done` written as the backend reaches the sync request, so
                // events deferred to an idle arrive *after* the client's
                // roundtrip has already completed. A sync is a promise that
                // every request before it has been answered, and a client that
                // gets nothing back but an empty info object reads zeroes for
                // every field.
                describe(&info, &held, stated, version);
                // `done` is the one event that cannot be sent from here: it is
                // a destructor, and writing a destructor event removes the
                // object from wayland-backend's map immediately
                // (`Client::send_event` → `send_delete_id`), while the request
                // machinery attaches this object's user data to that same map
                // entry once the callback returns:
                //
                //     client.map.with(child_id.id, |obj| obj.data.user_data = child_data).unwrap()
                //
                // (wayland-backend 0.3, `rs/server_impl/common_poll.rs`.) That
                // unwrap panics, which takes the compositor with it, so the
                // terminator is deferred by one idle instead. The client gets
                // the whole description before its sync and the terminator
                // immediately after.
                state.loop_handle.insert_idle(move |_| info.done());
            }
            wp_image_description_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<WpColorManagementSurfaceV1, WlSurface> for ViewportState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        object: &WpColorManagementSurfaceV1,
        request: wp_color_management_surface_v1::Request,
        surface: &WlSurface,
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use wp_color_management_surface_v1::Error;

        match request {
            // Destroying the object does what `unset_image_description` does
            // (the protocol's own words), and a destructor stays legal on an
            // inert object: there is nothing left to unset on a surface that
            // is already gone.
            wp_color_management_surface_v1::Request::Destroy => {
                if surface.is_alive() {
                    park_unset_colour(surface);
                }
            }

            request => {
                // The surface is gone: the object is inert, and every other
                // request on an inert object is the protocol error rather
                // than silence. The render path guards with `alive()`; this
                // did not.
                if !smithay::utils::IsAlive::alive(&surface) {
                    object.post_error(Error::Inert, "the surface of this object is destroyed");
                    return;
                }

                match request {
                    wp_color_management_surface_v1::Request::SetImageDescription {
                        image_description,
                        render_intent,
                    } => {
                        if !matches!(render_intent.into_result(), Ok(RenderIntent::Perceptual)) {
                            object.post_error(
                                wp_color_management_surface_v1::Error::RenderIntent,
                                "only the perceptual render intent is supported",
                            );
                            return;
                        }

                        // A description that failed — or that is not ready
                        // yet — carries nothing to attach. Parking `None` for
                        // it would silently unset the surface's colour, which
                        // the protocol calls `image_description` rather than
                        // "use the default".
                        let held = image_description
                            .data::<ImageDescription>()
                            .and_then(|data| data.description.lock().ok().and_then(|held| *held));
                        let Some(held) = held else {
                            object.post_error(
                                Error::ImageDescription,
                                "the image description is not ready",
                            );
                            return;
                        };

                        // Parked, not applied: the description takes effect when the
                        // client commits, via the post-commit hook registered in
                        // `get_surface`. Applying at request time recoloured the
                        // surface one frame before the buffer carrying it arrived —
                        // a video switching its own colour space flashed with the
                        // previous frame's colours.
                        with_states(surface, |states| {
                            states
                                .cached_state
                                .get::<CachedSurfaceColor>()
                                .pending()
                                .description = Some(held);
                        });
                    }

                    wp_color_management_surface_v1::Request::UnsetImageDescription => {
                        // Parked for the same reason as the set above; "said nothing"
                        // still means the sRGB default once the commit lands.
                        park_unset_colour(surface);
                    }

                    _ => {}
                }
            }
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        object: &WpColorManagementSurfaceV1,
        _surface: &WlSurface,
    ) {
        // A destructor ends the surface's claim whether or not the request
        // was served, so a client may create the object again afterwards.
        state
            .color_management
            .surfaces
            .retain(|(held, _)| held != object);
    }
}

/// The darkest the compositor claims its output goes, in cd/m².
///
/// The sRGB reference viewing condition rather than a measured panel, which is
/// what this compositor actually knows.
pub const MIN_LUMINANCE: f32 = 0.2;

/// What PQ's encoded 1.0 means, in cd/m².
///
/// Fixed by ST 2084, so it is the maximum of the *encoding* whatever panel is
/// attached.
const PQ_PEAK: f32 = 10_000.0;

/// The primary volume maximum HLG's transfer characteristic implies, in cd/m².
///
/// The protocol's own `transfer_function` table states it: an `hlg`
/// description whose client set no luminances is a volume whose maximum is
/// 1000 cd/m². It happens to be the same number `HDR_PEAK_LUMINANCE` claims
/// for an output, for the same reason — 1000 is the level HDR10 is graded
/// against — but it is a fact about the curve rather than about a panel, so
/// the two are named separately.
const HLG_PEAK_LUMINANCE: f32 = 1000.0;

/// The peak this compositor claims an HDR output reaches, in cd/m².
///
/// Not measured. The connector's HDR metadata blob carries zeroes for the
/// mastering display — `hdr::hdr_metadata_bytes` sends what the C version sent
/// — so there is no panel figure to pass on. Some maximum above reference
/// white has to be sent regardless: a client compares the target maximum with
/// reference white, and equality means no headroom, which is the answer that
/// keeps it in SDR. 1000 is the level HDR10 content is graded against and the
/// figure a consumer HDR panel is at least asked to approximate, so it is the
/// least wrong number available without reading the EDID.
pub const HDR_PEAK_LUMINANCE: f32 = 1000.0;

/// Send everything known about a description.
///
/// Both the named form and the explicit chromaticities are sent: a client that
/// understands the name can use it, and one that does not still gets the
/// numbers. The protocol encodes chromaticities as parts per million and
/// luminance in thousandths, so nothing here is in the units it looks like.
///
/// The `target_*` half is not optional decoration. The protocol lists
/// `target_primaries` and `target_luminance` among the events a parametric
/// description *must* send, and they are the only place a client learns what
/// the display itself can do — `luminances` describes the encoding, not the
/// panel. Leaving them out does not read as "unknown", it reads as zero, and a
/// zero maximum is not a luminance any real display has. mpv takes that
/// literally: a target maximum that is not exactly SDR white means headroom
/// exists, so it re-encodes into PQ for what it believes is an HDR screen. It
/// then never sets an image description on its surface, so the compositor
/// decodes those PQ bytes as sRGB — lifted blacks and a white that stops at
/// about 58%, which is the washed-out picture every video looked like.
fn describe(
    info: &WpImageDescriptionInfoV1,
    description: &Description,
    stated: Option<LuminanceRange>,
    version: u32,
) {
    if let Some(named) = named_primaries(&description.primaries) {
        info.primaries_named(named);
    }
    let (rx, ry) = chromaticity(description.primaries.red);
    let (gx, gy) = chromaticity(description.primaries.green);
    let (bx, by) = chromaticity(description.primaries.blue);
    let (wx, wy) = chromaticity(description.primaries.white);
    info.primaries(rx, ry, gx, gy, bx, by, wx, wy);

    if let Some(named) = named_transfer(description.transfer, version) {
        info.tf_named(named);
    }

    let (min_lum, max_lum, reference_lum) = luminance_args(description, stated);
    info.luminances(min_lum, max_lum, reference_lum);

    // The displayable volume, as opposed to the encodable one above.
    //
    // Driven as SDR the two are the same: the primaries composited in, and a
    // maximum that is reference white rather than some multiple of it. Saying
    // so is what tells a client there is no headroom to aim at.
    //
    // Driven as HDR they are not, and saying they are is what kept every
    // client in SDR on a screen that was already in HDR. A client reads this
    // pair and nothing else to decide whether the display can show more than
    // reference white — Chrome will not offer a page HDR video without it, and
    // mpv will not re-encode into PQ — so an HDR output has to report the peak
    // it actually aims at.
    info.target_primaries(rx, ry, gx, gy, bx, by, wx, wy);
    let (target_min, target_max) = target_luminance_args(description, stated);
    info.target_luminance(target_min, target_max);
}

/// The three arguments of `luminances`, in the order the protocol takes them:
/// minimum, maximum, reference white.
///
/// Split out to be testable. The maximum and reference white were the same
/// number while every description this sent was SDR, so their order was
/// unobservable — and swapping them told a client its PQ reference white was
/// 10,000 cd/m², which is a display that does not exist.
fn luminance_args(description: &Description, stated: Option<LuminanceRange>) -> (u32, u32, u32) {
    (
        wire_minimum(stated),
        encodable_peak(description, stated) as u32,
        description.reference_luminance as u32,
    )
}

/// The two arguments of `target_luminance`: minimum, then maximum.
fn target_luminance_args(description: &Description, stated: Option<LuminanceRange>) -> (u32, u32) {
    (
        wire_minimum(stated),
        displayable_peak(description, stated) as u32,
    )
}

/// The minimum luminance in the wire's units: ten-thousandths of a cd/m².
///
/// Not thousandths, and not whole cd/m². Getting this wrong moves the black
/// point a client is told about by a factor of ten, and it is the divisor in
/// the rescale a client does to work out headroom.
fn wire_minimum(stated: Option<LuminanceRange>) -> u32 {
    let min = stated.map_or(MIN_LUMINANCE, |range| range.min);
    (min * 10_000.0) as u32
}

/// The brightest value the encoding itself can carry, in cd/m².
///
/// PQ is absolute and tops out at 10,000 whatever is attached; a stated
/// maximum does not change that, and the protocol says as much: with
/// `st2084_pq` the given `max_lum` is ignored and taken as the stated minimum
/// plus 10,000, which lands on the same number. Everything else is relative,
/// so its maximum is whatever the client said the volume reaches — and when
/// the client said nothing, what the curve implies.
fn encodable_peak(description: &Description, stated: Option<LuminanceRange>) -> f32 {
    if description.transfer.is_absolute() {
        return PQ_PEAK;
    }
    if let Some(range) = stated {
        return range.max;
    }
    implied_peak(description)
}

/// The brightest the display this describes is claimed to reach, in cd/m².
fn displayable_peak(description: &Description, stated: Option<LuminanceRange>) -> f32 {
    if description.transfer.is_absolute() {
        return HDR_PEAK_LUMINANCE;
    }
    if let Some(range) = stated {
        return range.max;
    }
    implied_peak(description)
}

/// The maximum a transfer characteristic implies when the client stated none.
///
/// HLG is the case this exists for. Its implied primary volume maximum is
/// 1000 cd/m² — the curve exists to carry more than SDR can show, and it is
/// what broadcast HDR is encoded with — so reporting reference white as its
/// maximum is a description of an SDR volume under an HDR curve. A client
/// reads the maximum against reference white to decide whether there is
/// headroom, so that made every HLG stream arrive on a screen that looked
/// incapable of showing it.
fn implied_peak(description: &Description) -> f32 {
    if description.transfer == TransferFunction::Hlg {
        return HLG_PEAK_LUMINANCE;
    }
    description.reference_luminance
}

/// One CIE xy coordinate pair in the protocol's units.
///
/// The protocol carries each coordinate multiplied by one million, and the
/// multiplication is done in `f64` and rounded: an `f32` product truncated by
/// `as i32` lands a coordinate up to one unit — the last digit the wire format
/// carries — below the value it names (0.64 is 639,999.98 as an `f32`).
fn chromaticity((x, y): (f32, f32)) -> (i32, i32) {
    const CHROMATICITY: f64 = 1_000_000.0;
    (
        (f64::from(x) * CHROMATICITY).round() as i32,
        (f64::from(y) * CHROMATICITY).round() as i32,
    )
}

/// The protocol name for a set of primaries, where there is one.
fn named_primaries(primaries: &Primaries) -> Option<WirePrimaries> {
    supported_primaries()
        .iter()
        .copied()
        .find(|wire| primaries_from_wire(*wire).as_ref() == Some(primaries))
}

/// The protocol name for a transfer function, as advertised at `version`.
fn named_transfer(transfer: TransferFunction, version: u32) -> Option<WireTransferFunction> {
    // Reversed rather than stored, because several names share a curve and
    // the first match is the canonical one.
    Some(match transfer {
        TransferFunction::Linear => WireTransferFunction::ExtLinear,
        // Version 2 deprecated `srgb` and `ext_srgb` as ambiguous names for
        // the same curve and gave it an unambiguous one; a v2+ client is told
        // the name its own protocol version was written against, and a v1
        // client — which has never been offered `compound_power_2_4` — is
        // told the one that exists there.
        TransferFunction::Srgb if version >= 2 => WireTransferFunction::CompoundPower24,
        TransferFunction::Srgb => WireTransferFunction::Srgb,
        TransferFunction::Gamma22 => WireTransferFunction::Gamma22,
        TransferFunction::Gamma28 => WireTransferFunction::Gamma28,
        TransferFunction::Pq => WireTransferFunction::St2084Pq,
        TransferFunction::Hlg => WireTransferFunction::Hlg,
    })
}

/// What the compositor renders into for a given output.
///
/// This is the answer both the output objects and the surface feedback objects
/// give, and it is the whole of what a client knows about the screen. It has
/// to follow the output's actual state: an output in HDR is being driven with
/// BT.2020 primaries and a PQ curve, and `udev::render` already sets exactly
/// this on the renderer before drawing that output's frame. Answering sRGB
/// while driving PQ is not a placeholder, it is a different picture from the
/// one the client is told to draw.
pub fn output_description(state: &ViewportState, output: Option<&Output>) -> Description {
    // With the pipeline off there is nothing to describe: every client is
    // told sRGB and drawn as sRGB. An output switched to HDR by an earlier
    // session is not honoured either — `set_hdr` refuses while this is off,
    // and this is the other half of that promise.
    if !state.cm_enabled {
        return Description::default();
    }
    let hdr = output
        .map(|output| state.hdr_enabled(&output.name()))
        .unwrap_or(false);
    if hdr {
        hdr_description()
    } else {
        Description::default()
    }
}

/// What an output in HDR is being driven as.
///
/// The same three values `udev::render` hands the renderer, so a client that
/// matches this description is handed straight through instead of converted.
pub fn hdr_description() -> Description {
    Description {
        primaries: Primaries::BT2020,
        transfer: TransferFunction::Pq,
        reference_luminance: Description::default().reference_luminance,
    }
}

/// The description `create_windows_scrgb` hands back, in this renderer's terms.
///
/// Windows-scRGB: sRGB (BT.709) primaries and white point with the extended
/// linear curve, an extended range on top of that. The protocol says the
/// reference white is unknown and 203 cd/m² of Report ITU-R BT.2408-7 is what
/// to assume for compositor processing — which is also this renderer's default
/// reference white, so the number is named rather than invented.
pub fn windows_scrgb_description() -> Description {
    Description {
        primaries: Primaries::SRGB,
        transfer: TransferFunction::Linear,
        reference_luminance: Description::default().reference_luminance,
    }
}

/// The description `create_windows_bt2100` hands back.
///
/// Windows-BT.2100 is BT.2020 primaries with PQ and a reference white the
/// protocol also puts at 203 cd/m² — exactly what this compositor drives an
/// HDR output with, which is why an HDR10 game surface and the screen it is
/// shown on end up describing the same encoding and no conversion runs.
pub fn windows_bt2100_description() -> Description {
    hdr_description()
}

/// How many distinct descriptions the identity table remembers.
///
/// The parametric creator lets a client mint a description around any
/// reference luminance it likes, so the table cannot be allowed to grow with
/// the requests: an unbounded one is a client-controlled allocation that never
/// shrinks. 1024 is far above what a real session produces — SDR, HDR, and a
/// handful of descriptions a video player pins — while making eviction
/// something a malicious client can do to itself and nobody else.
const KNOWN_DESCRIPTIONS: usize = 1024;

/// Whether a description is one the compositor itself hands out.
///
/// These are the identities that have to be stable: they are what
/// `output_description` answers with, so `notify_surface_colour` looks them up
/// on every layout. Any change to their identity reads as a change of the
/// preferred description, and is announced to every client holding feedback.
/// The rest of the table is whatever clients have minted.
fn compositor_description(description: &Description) -> bool {
    *description == Description::default()
        || *description == hdr_description()
        || *description == windows_scrgb_description()
}

/// The identity for a description, allocated once per distinct description.
///
/// The protocol requires a given identity to always mean the same description,
/// and clients compare identities to decide whether their surface already
/// matches the output — Chrome skips a conversion on a match. Handing out a
/// fresh number for every request would make two identical descriptions look
/// different, and would make the identity in `preferred_changed` disagree with
/// the one the client then gets back from `get_preferred`.
///
/// The table is capped at `KNOWN_DESCRIPTIONS`. Eviction is oldest-first over
/// the descriptions clients minted, never over the compositor's own: a FIFO
/// over everything let any client minting 1024 descriptions push SDR and HDR
/// out of the table, and the next lookup re-entered them under new identities
/// — which is `preferred_changed` broadcast to every client in the session,
/// triggered by a client that need not be one of them. The compositor's
/// descriptions are a fixed handful and never age out, so no amount of minting
/// can move them.
///
/// Evicting a *client's* description is still safe, and for the reason the
/// protocol gives: nothing on this side maps an identity back to a
/// description — `Feedback.last` holds one only to notice that the answer is
/// unchanged — and the requirement runs identity → description, not
/// description → identity. A description asked about again after eviction
/// simply gets a new number, and the worst its client sees is one unnecessary
/// `preferred_changed` telling it to look again: never a description that
/// changed meaning under it. The descriptions real sessions live on are asked
/// about constantly, so they re-enter the table immediately.
fn identity_for(description: &Description) -> u64 {
    // (description, identity, pinned)
    static KNOWN: Mutex<Vec<(Description, u64, bool)>> = Mutex::new(Vec::new());
    let Ok(mut known) = KNOWN.lock() else {
        return next_identity();
    };
    if let Some((_, identity, _)) = known.iter().find(|(held, _, _)| held == description) {
        return *identity;
    }
    let identity = next_identity();
    let pinned = compositor_description(description);
    if known.len() >= KNOWN_DESCRIPTIONS {
        // Oldest first, but never one of the compositor's. With every entry
        // pinned — impossible with three of them and a cap of 1024, but not
        // unreachable by construction — the oldest goes rather than the
        // table growing without bound.
        let oldest = known
            .iter()
            .position(|(_, _, pinned)| !*pinned)
            .unwrap_or(0);
        known.remove(oldest);
    }
    known.push((*description, identity, pinned));
    identity
}

/// Hand a client a ready image description carrying `description`.
///
/// Returns the 64-bit identity the object was given, so a caller that also
/// holds the surface's feedback entry can record it — the client has just been
/// told what the description is, and the next layout has nothing to announce.
fn send_description(
    object: New<WpImageDescriptionV1>,
    description: Description,
    information: Information,
    luminances: Option<LuminanceRange>,
    data_init: &mut DataInit<'_, ViewportState>,
) -> u64 {
    let object = data_init.init(
        object,
        ImageDescription {
            description: Mutex::new(Some(description)),
            information,
            luminances,
        },
    );
    // Version 2 replaced `ready` with `ready2`, and a client bound at two or
    // three is built for the pair: the deprecated single-number form is still
    // legal to send, but the identity it carries means something weaker, so
    // the version the object was made at is what picks between them. This is
    // read off the object rather than the manager because they are the same
    // number — a child is made at its parent's version — and this one is
    // already in hand.
    let identity = identity_for(&description);
    if object.version() >= 2 {
        let (high, low) = identity_halves(identity);
        object.ready2(high, low);
    } else {
        object.ready(identity32(identity));
    }
    identity
}

/// Hand a client an image description that fails as soon as it is made.
///
/// The protocol asks for this when the output object is inert: the new
/// description delivers `failed` with the cause and a human-readable reason
/// instead of `ready`, and using it is then the client's error to see.
fn send_failed_description(
    object: New<WpImageDescriptionV1>,
    cause: wp_image_description_v1::Cause,
    reason: &str,
    data_init: &mut DataInit<'_, ViewportState>,
) {
    let object = data_init.init(
        object,
        ImageDescription {
            description: Mutex::new(None),
            // A failed description is not ready, and every request on a
            // not-ready object is `not_ready` before this is ever consulted;
            // forbidding information here only keeps the two flags from
            // disagreeing about an object that has nothing to say.
            information: Information::Forbidden,
            luminances: None,
        },
    );
    object.failed(cause, reason.to_owned());
}

impl Dispatch<WpImageDescriptionInfoV1, ()> for ViewportState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _object: &WpImageDescriptionInfoV1,
        _request: smithay::reexports::wayland_protocols::wp::color_management::v1::server::wp_image_description_info_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        // The info object has no requests; it emits events and is destroyed.
    }
}

impl Dispatch<WpColorManagementOutputV1, WlOutput> for ViewportState {
    fn request(
        state: &mut Self,
        _client: &Client,
        object: &WpColorManagementOutputV1,
        request: wp_color_management_output_v1::Request,
        _wl_output: &WlOutput,
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_color_management_output_v1::Request::GetImageDescription { image_description } => {
                // The global, not the wl_output resource the client used to
                // name it: releasing that resource has no impact, while an
                // output the compositor has removed leaves this object inert
                // and its description has to say so.
                let described = state
                    .color_management
                    .outputs
                    .iter()
                    .find(|entry| &entry.object == object)
                    .and_then(|entry| described_output(entry.output.as_ref()));
                match described {
                    Some(output) => {
                        let description = output_description(state, Some(&output));
                        send_description(
                            image_description,
                            description,
                            Information::Allowed,
                            None,
                            data_init,
                        );
                    }
                    None => send_failed_description(
                        image_description,
                        wp_image_description_v1::Cause::NoOutput,
                        "the output no longer exists",
                        data_init,
                    ),
                }
            }
            wp_color_management_output_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        object: &WpColorManagementOutputV1,
        _output: &WlOutput,
    ) {
        // Destroy is a destructor in this protocol, so the object is dead by
        // the time this runs; drop it now rather than waiting for the next
        // `get_output` to reap the list.
        state
            .color_management
            .outputs
            .retain(|entry| &entry.object != object);
    }
}

impl Dispatch<WpColorManagementSurfaceFeedbackV1, WlSurface> for ViewportState {
    fn request(
        state: &mut Self,
        _client: &Client,
        object: &WpColorManagementSurfaceFeedbackV1,
        request: wp_color_management_surface_feedback_v1::Request,
        surface: &WlSurface,
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use wp_color_management_surface_feedback_v1::{Error, Request};
        match request {
            // What the compositor would prefer this surface were in, which is
            // what it renders the output the surface is on into.
            Request::GetPreferred { image_description }
            | Request::GetPreferredParametric { image_description } => {
                // The surface going away makes this object inert, not dead; the
                // protocol error is the answer. Looking the surface up would
                // reach into private data Smithay has already removed.
                if !surface.is_alive() {
                    object.post_error(Error::Inert, "the surface of this object is destroyed");
                    return;
                }
                let output = state.output_of_surface(surface);
                let description = output_description(state, output.as_ref());
                let identity = send_description(
                    image_description,
                    description,
                    Information::Allowed,
                    None,
                    data_init,
                );
                // The client now holds this description, so the next layout
                // has nothing to announce: without this, `Feedback.last`
                // stayed at whatever was last pushed and every `get_preferred`
                // was followed by a `preferred_changed` for the same identity
                // — a hint to fetch what the client had just fetched.
                if let Some(entry) = state
                    .color_management
                    .feedback
                    .iter_mut()
                    .find(|entry| &entry.object == object)
                {
                    entry.last = Some(identity);
                }
            }
            // A destructor is legal on an inert object; there is nothing to
            // unset here (feedback only reads).
            Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        object: &WpColorManagementSurfaceFeedbackV1,
        _surface: &WlSurface,
    ) {
        // Same as the output objects: the protocol's destroy is a destructor,
        // and the held `WlSurface` must not outlive it.
        state
            .color_management
            .feedback
            .retain(|entry| &entry.object != object);
    }
}

impl ViewportState {
    /// The output a surface is being shown on, if it is on one.
    ///
    /// Walks to the root the way `mark_dirty_for_surface` does: a client asks
    /// about the subsurface it puts video in, and only the toplevel above it
    /// has been placed on an output.
    ///
    /// A window wide enough to cross a monitor edge is on *both*, so "the"
    /// output is the one it is most on. Taking whichever came first instead
    /// answers with an SDR screen for a window that is nine tenths on the HDR
    /// one, and the answer flips depending on the order outputs happen to sit
    /// in — which is not something a client can be expected to work around.
    fn output_of_surface(&self, surface: &WlSurface) -> Option<Output> {
        // A feedback object outlives the surface the protocol tied it to.
        // Anything that does get here with a dead surface must not reach
        // `get_parent`, which unwraps the surface's now-removed private data.
        if !surface.is_alive() {
            return None;
        }
        let mut root = surface.clone();
        // The same holds for every surface on the way up, and the walk must
        // not depend on Smithay tidying the tree in the order that keeps a
        // live child pointing at a live parent: `get_parent` dereferences the
        // surface it is handed, so a destroyed — or destroying — ancestor
        // would take the compositor down instead of answering "not a window".
        // A dead ancestor is no window's root either, so the answer is `None`.
        loop {
            if !root.is_alive() {
                return None;
            }
            let Some(parent) = smithay::wayland::compositor::get_parent(&root) else {
                break;
            };
            root = parent;
        }
        let view = self.views.find_by_surface(&root)?;
        let geometry = self.space.element_geometry(&view.window)?;
        self.space
            .outputs_for_element(&view.window)
            .into_iter()
            .max_by_key(|output| {
                self.space
                    .output_geometry(output)
                    .and_then(|area| area.intersection(geometry))
                    // i64, because a 4K width times a 4K height overflows the
                    // i32 these are measured in.
                    .map(|shared| shared.size.w as i64 * shared.size.h as i64)
                    .unwrap_or(0)
            })
    }

    /// Tell each surface holding feedback whether the colour it should draw in
    /// has changed.
    ///
    /// Moving a window from an SDR screen to an HDR one changes the answer to
    /// `get_preferred` without any output itself changing, so
    /// `notify_output_colour` never fires and a client that asked once would
    /// go on drawing for the screen it started on. Cheap to run on every
    /// layout: the list holds one entry per surface that asked, which is the
    /// video players and nothing else.
    pub fn notify_surface_colour(&mut self) {
        self.color_management.reap();

        let current: Vec<(usize, u64)> = self
            .color_management
            .feedback
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let output = self.output_of_surface(&entry.surface);
                let description = output_description(self, output.as_ref());
                (index, identity_for(&description))
            })
            .collect();

        for (index, identity) in current {
            let Some(entry) = self.color_management.feedback.get_mut(index) else {
                continue;
            };
            if entry.last == Some(identity) {
                continue;
            }
            entry.last = Some(identity);
            // Version 2 replaced one event with the other for the same reason
            // `ready2` replaced `ready`: a 32-bit identity can be recycled, and
            // the pair is what says a description record is the same one.
            if entry.version >= 2 {
                let (high, low) = identity_halves(identity);
                entry.object.preferred_changed2(high, low);
            } else {
                entry.object.preferred_changed(identity32(identity));
            }
        }
    }

    /// Tell everyone holding a colour-management object that an output's
    /// colour changed.
    ///
    /// Image descriptions are immutable, so there is nothing to update: the
    /// event only says "ask again". Without it a client keeps the description
    /// it fetched at startup for as long as it runs, and `Mod4+Shift+p` moves
    /// the screen into a colour space no client is aware of.
    pub fn notify_output_colour(&mut self, name: &str) {
        self.color_management.reap();

        let outputs: Vec<_> = self
            .color_management
            .outputs
            .iter()
            .filter(|entry| {
                described_output(entry.output.as_ref()).is_some_and(|output| output.name() == name)
            })
            .map(|entry| (entry.object.clone(), entry.wl_output.clone()))
            .collect();
        for (object, wl_output) in outputs {
            object.image_description_changed();
            // The protocol asks for it, and a client that batches on
            // `wl_output.done` never applies the change without one. A
            // client that released its wl_output still gets the change on
            // the colour object; the done event has nowhere to go.
            if wl_output.is_alive() && wl_output.version() >= 2 {
                wl_output.done();
            }
        }

        // Feedback is per surface, and the surfaces that care are the ones on
        // this output — which is what re-evaluating them all works out, while
        // staying silent for the rest.
        self.notify_surface_colour();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_named_curves_this_renderer_has_all_map() {
        // Everything advertised must map, or a client would pick something
        // that is then rejected at create time. Both sides of the version 2
        // rename are walked, because which names a client is offered depends
        // on the version it bound at.
        for version in [1, 3] {
            for wire in supported_transfer_functions(version) {
                assert!(
                    transfer_from_wire(wire).is_some(),
                    "advertised {wire:?} at version {version} but cannot map it"
                );
            }
        }
        for wire in supported_primaries() {
            assert!(
                primaries_from_wire(*wire).is_some(),
                "advertised {wire:?} but cannot map it"
            );
        }
    }

    #[test]
    fn a_deprecated_name_is_not_advertised_to_the_version_that_deprecated_it() {
        // The protocol says a compositor must not advertise a transfer
        // function deprecated in the bound version, and version 2 deprecated
        // `srgb` and `ext_srgb` in favour of `compound_power_2_4`. A client
        // bound at one is the other way round: the replacement does not exist
        // there, and the pair is all it has.
        let old = supported_transfer_functions(1);
        assert!(old.contains(&WireTransferFunction::Srgb));
        assert!(old.contains(&WireTransferFunction::ExtSrgb));
        assert!(!old.contains(&WireTransferFunction::CompoundPower24));

        let new = supported_transfer_functions(3);
        assert!(!new.contains(&WireTransferFunction::Srgb));
        assert!(!new.contains(&WireTransferFunction::ExtSrgb));
        assert!(new.contains(&WireTransferFunction::CompoundPower24));
    }

    #[test]
    fn unsupported_curves_are_refused_rather_than_substituted() {
        // Silently treating an unknown curve as sRGB produces a picture that
        // looks right and is not.
        assert_eq!(transfer_from_wire(WireTransferFunction::St240), None);
        assert_eq!(transfer_from_wire(WireTransferFunction::Log100), None);
        assert_eq!(primaries_from_wire(WirePrimaries::Ntsc), None);
        assert_eq!(primaries_from_wire(WirePrimaries::Cie1931Xyz), None);
    }

    #[test]
    fn srgb_ext_srgb_and_compound_power_2_4_share_a_curve() {
        // ext-sRGB is sRGB's curve extended beyond 0..1, and
        // compound_power_2_4 is the name the protocol gave the same IEC
        // 61966-2-1 encoding at version 2. One decode covers all three.
        assert_eq!(
            transfer_from_wire(WireTransferFunction::Srgb),
            transfer_from_wire(WireTransferFunction::ExtSrgb)
        );
        assert_eq!(
            transfer_from_wire(WireTransferFunction::Srgb),
            transfer_from_wire(WireTransferFunction::CompoundPower24)
        );
    }

    #[test]
    fn identities_are_unique_and_never_reused() {
        let a = next_identity();
        let b = next_identity();
        assert_ne!(a, b);
        assert!(b > a);
    }

    #[test]
    fn identities_never_touch_the_reserved_zero() {
        // The protocol reserves identity 0; the counter starts above it and
        // must never hand it out.
        for _ in 0..64 {
            assert_ne!(next_identity(), 0);
        }
    }

    #[test]
    fn identities_saturate_at_the_top_rather_than_wrapping() {
        // The old counter did `fetch_add` and wrapped: at the top it came back
        // around onto the reserved 0, handing out an identity the protocol
        // says can never mean anything, and reusing every value's meaning
        // after it. Saturating reuses one identity instead — the smaller
        // failure by far, and unreachable now that the counter is 64-bit.
        use std::sync::atomic::{AtomicU64, Ordering};
        let counter = AtomicU64::new(u64::MAX - 1);
        assert_eq!(next_identity_from(&counter), u64::MAX - 1);
        assert_eq!(counter.load(Ordering::Relaxed), u64::MAX);
        assert_eq!(next_identity_from(&counter), u64::MAX);
        assert_eq!(next_identity_from(&counter), u64::MAX);
        assert_eq!(next_identity_from(&counter), u64::MAX);
        assert_ne!(next_identity(), 0);
    }

    #[test]
    fn an_identity_with_a_zero_low_half_is_never_handed_out() {
        // Version 1 clients are sent the low 32 bits as the whole identity,
        // and 0 is invalid there. A 32-bit counter could not reach the point
        // where the low half is zero without having already saturated; a
        // 64-bit one passes through it, so the value is spent rather than
        // sent.
        use std::sync::atomic::{AtomicU64, Ordering};
        let counter = AtomicU64::new(u64::from(u32::MAX));
        assert_eq!(next_identity_from(&counter), u64::from(u32::MAX));
        assert_eq!(counter.load(Ordering::Relaxed), 1 << 32);
        // 1 << 32 has a zero low half: skipped, and the next value returned.
        assert_eq!(next_identity_from(&counter), (1 << 32) + 1);
        assert_ne!(identity32(1 << 32 | 1), 0);
    }

    #[test]
    fn the_two_halves_of_an_identity_are_high_then_low() {
        // `ready2` and `preferred_changed2` take the high half first. Sending
        // the pair the other way round would still round-trip through this
        // side's own bookkeeping and confuse every client that compares them.
        assert_eq!(identity_halves(0x0000_0002_0000_0001), (2, 1));
        assert_eq!(identity_halves(1), (0, 1));
        assert_eq!(identity32(0x0000_0002_0000_0001), 1);
    }

    #[test]
    fn an_sdr_output_leaves_a_client_no_headroom_to_aim_at() {
        // mpv's arithmetic, from video/out/wayland_common.c, reproduced because
        // the numbers this compositor sends are only correct in terms of what a
        // client does with them.
        //
        // It rescales the target luminances onto libplacebo's fixed reference
        // white, then compares the maximum against it. Anything other than
        // equality means headroom, and headroom means it re-encodes into PQ for
        // an HDR display that is not there — while never telling the compositor,
        // which goes on decoding those buffers as sRGB. That is the washed-out
        // picture, and it is reachable from nothing but these three numbers.
        const SDR_WHITE: f32 = 203.0;
        const HDR_BLACK: f32 = 0.005;

        let description = Description::default();
        let min = MIN_LUMINANCE;
        let reference = description.reference_luminance;
        // What `target_luminance` carries: the same maximum, not a multiple.
        let target_max = reference;

        let scale = (SDR_WHITE - HDR_BLACK) / (reference - min);
        let rescaled = (target_max - min) * scale + HDR_BLACK;

        assert!(
            (rescaled - SDR_WHITE).abs() < 1e-2,
            "an SDR output rescaled to {rescaled}, which mpv reads as HDR headroom"
        );
    }

    #[test]
    fn the_luminances_go_out_in_the_order_the_protocol_takes_them() {
        // min, max, reference — not min, reference, max. The last two are the
        // same number for every SDR description, so the wrong order is
        // invisible until something is HDR and then says its reference white
        // is 10,000 cd/m².
        let (min, max, reference) = luminance_args(&hdr_description(), None);
        assert_eq!(min, (MIN_LUMINANCE * 10_000.0) as u32);
        assert_eq!(max, PQ_PEAK as u32);
        assert_eq!(reference, hdr_description().reference_luminance as u32);
        assert!(
            reference < max,
            "reference white above the encodable maximum"
        );

        // And the target pair: minimum then maximum, the panel rather than the
        // encoding.
        let (target_min, target_max) = target_luminance_args(&hdr_description(), None);
        assert_eq!(target_min, min);
        assert_eq!(target_max, HDR_PEAK_LUMINANCE as u32);
    }

    #[test]
    fn the_minimum_luminance_survives_the_wire_units() {
        // Ten-thousandths, not thousandths and not whole cd/m². Getting this
        // wrong moves the black point a client is told about by a factor of ten,
        // and it is the divisor in the rescale above.
        assert_eq!((MIN_LUMINANCE * 10_000.0) as u32, 2_000);
    }

    #[test]
    fn an_hdr_output_leaves_a_client_headroom_to_aim_at() {
        // The other half of the test above, and the bug this pair exists for:
        // an output already switched into HDR reported the SDR numbers, so
        // every client did this arithmetic and concluded there was no headroom
        // — Chrome then offered the page an SDR display and played the SDR
        // rendition of an HDR video on a screen that was in HDR.
        const SDR_WHITE: f32 = 203.0;
        const HDR_BLACK: f32 = 0.005;

        let description = hdr_description();
        let min = MIN_LUMINANCE;
        let reference = description.reference_luminance;
        let target_max = displayable_peak(&description, None);

        let scale = (SDR_WHITE - HDR_BLACK) / (reference - min);
        let rescaled = (target_max - min) * scale + HDR_BLACK;

        assert!(
            rescaled > SDR_WHITE,
            "an HDR output rescaled to {rescaled}, which a client reads as no headroom"
        );
    }

    #[test]
    fn an_hdr_output_is_described_as_what_it_is_driven_as() {
        // These three are what `udev::render` hands the renderer for an output
        // in HDR. A client told anything else is drawing for a screen that is
        // not the one in front of it.
        let description = hdr_description();
        assert_eq!(description.transfer, TransferFunction::Pq);
        assert_eq!(description.primaries, Primaries::BT2020);
        assert_eq!(
            named_transfer(description.transfer, 3),
            Some(WireTransferFunction::St2084Pq)
        );
        assert_eq!(
            named_primaries(&description.primaries),
            Some(WirePrimaries::Bt2020)
        );
    }

    #[test]
    fn the_srgb_curve_is_named_by_the_name_the_client_was_told() {
        // `describe` reports a named transfer function alongside the
        // chromaticities, and version 2 deprecated `srgb` in favour of
        // `compound_power_2_4` for the same curve. A v2+ client is sent the
        // name its version was written against; a v1 client has never been
        // offered the new name, so it gets the old one.
        assert_eq!(
            named_transfer(TransferFunction::Srgb, 1),
            Some(WireTransferFunction::Srgb)
        );
        assert_eq!(
            named_transfer(TransferFunction::Srgb, 2),
            Some(WireTransferFunction::CompoundPower24)
        );
        assert_eq!(
            named_transfer(TransferFunction::Srgb, 3),
            Some(WireTransferFunction::CompoundPower24)
        );

        // And the name sent is always one that version was offered.
        for version in 1..=3 {
            for transfer in [
                TransferFunction::Srgb,
                TransferFunction::Linear,
                TransferFunction::Gamma22,
                TransferFunction::Gamma28,
                TransferFunction::Pq,
                TransferFunction::Hlg,
            ] {
                let named = named_transfer(transfer, version).expect("every curve here is named");
                assert!(
                    supported_transfer_functions(version).contains(&named),
                    "{transfer:?} is described as {named:?} at version {version}, \
                     which that version is not offered"
                );
                assert_eq!(transfer_from_wire(named), Some(transfer));
            }
        }
    }

    #[test]
    fn a_chromaticity_keeps_the_precision_the_wire_format_was_given() {
        // The protocol carries each coordinate multiplied by one million, so
        // the last digit is one ppm. Truncating the f32 product loses it: 0.64
        // is 0.63999998 as an f32, and `as i32` on 639999.98 sends 639,999.
        // BT.709's red primary is exactly 0.64, so this was not a corner.
        assert_eq!(chromaticity((0.640, 0.330)), (640_000, 330_000));
        assert_eq!(chromaticity((0.300, 0.600)), (300_000, 600_000));
        assert_eq!(chromaticity((0.150, 0.060)), (150_000, 60_000));
        // D65, the white point every description here starts from.
        assert_eq!(chromaticity((0.3127, 0.3290)), (312_700, 329_000));

        // And every primary this compositor sends lands on the exact decimal
        // it was defined with, not one ppm below it.
        for primaries in [
            Primaries::SRGB,
            Primaries::BT2020,
            Primaries::DISPLAY_P3,
            Primaries::ADOBE_RGB,
        ] {
            for (x, y) in [
                primaries.red,
                primaries.green,
                primaries.blue,
                primaries.white,
            ] {
                let (wire_x, wire_y) = chromaticity((x, y));
                for (value, wire) in [(x, wire_x), (y, wire_y)] {
                    assert_eq!(
                        f64::from(wire),
                        (f64::from(value) * 1_000_000.0).round(),
                        "{value} went out as {wire}, one ppm off the value it names"
                    );
                }
            }
        }
    }

    #[test]
    fn nothing_is_advertised_that_would_be_refused() {
        // The advertisement is all a client has to pick from, and
        // `set_primaries` is answered with `UnsupportedFeature` — an error
        // that takes the connection with it. So every advertised feature has
        // to name a request the creator-params handler actually carries out,
        // and the requests it refuses must not be on the list. Advertising
        // `SetPrimaries` is exactly the mismatch this fails on: it was offered
        // to every client while the handler refused it unconditionally.
        for version in 1..=3 {
            for feature in supported_features(version) {
                assert!(
                    feature_is_honoured(feature),
                    "version {version} is offered {feature:?}, which no handler honours"
                );
            }
        }

        // The other half of the invariant: these are the requests the
        // handlers refuse. Implementing one of them means changing
        // `feature_is_honoured` and the advertisement together, and the
        // assertions below are what makes that a decision rather than a
        // slide.
        for refused in [
            Feature::SetPrimaries,
            Feature::SetTfPower,
            Feature::IccV2V4,
            Feature::SetMasteringDisplayPrimaries,
        ] {
            assert!(
                !feature_is_honoured(refused),
                "{refused:?} is listed as honoured, but the handler refuses it"
            );
            for version in 1..=3 {
                assert!(
                    !supported_features(version).contains(&refused),
                    "{refused:?} is advertised at version {version} and would be refused"
                );
            }
        }
    }

    #[test]
    fn a_client_is_never_offered_a_request_its_version_does_not_have() {
        // `create_windows_bt2100` is a version 3 request. A client bound at
        // one or two that is told the feature is supported would read it as
        // an offer, call the request, and have libwayland refuse it locally.
        assert!(supported_features(1).contains(&Feature::WindowsScrgb));
        assert!(!supported_features(1).contains(&Feature::WindowsBt2100));
        assert!(!supported_features(2).contains(&Feature::WindowsBt2100));
        assert!(supported_features(3).contains(&Feature::WindowsBt2100));
    }

    #[test]
    fn the_windows_scrgb_description_is_linear_srgb() {
        // Wine attaches this to a D3D scRGB surface and to
        // VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT. The curve is the part that
        // is silently wrong if it is: sRGB's piecewise curve here is a gamma
        // shift in every game that uses the colorspace, and the primaries are
        // a gamut shift.
        let description = windows_scrgb_description();
        assert_eq!(description.primaries, Primaries::SRGB);
        assert_eq!(description.transfer, TransferFunction::Linear);
        // The protocol says the reference white is unknown and 203 cd/m² is
        // what to assume; that is this renderer's default, named rather than
        // invented.
        assert_eq!(
            description.reference_luminance,
            Description::default().reference_luminance
        );
    }

    #[test]
    fn the_windows_bt2100_description_is_what_an_hdr_output_is_driven_as() {
        // Windows-BT.2100 is BT.2020 with PQ, and the protocol puts its
        // reference white at the same 203 cd/m² this compositor drives an HDR
        // output with. That equality is the point of supporting it: an HDR10
        // game surface and the screen it is shown on describe the same
        // encoding, so the renderer has nothing to convert and the signal is
        // the one the game authored.
        assert_eq!(windows_bt2100_description(), hdr_description());
        assert_eq!(windows_bt2100_description().primaries, Primaries::BT2020);
        assert_eq!(windows_bt2100_description().transfer, TransferFunction::Pq);
    }

    #[test]
    fn pq_encodes_to_ten_thousand_however_bright_the_panel_is() {
        // The encodable maximum is fixed by ST 2084; the displayable one is
        // the panel. Sending the panel's figure as the encoding maximum would
        // tell a client its PQ values are clipped at 1000, which they are not.
        let hdr = hdr_description();
        assert_eq!(encodable_peak(&hdr, None), 10_000.0);
        assert_eq!(displayable_peak(&hdr, None), HDR_PEAK_LUMINANCE);

        // SDR has no separate volume: reference white is both.
        let sdr = Description::default();
        assert_eq!(encodable_peak(&sdr, None), sdr.reference_luminance);
        assert_eq!(displayable_peak(&sdr, None), sdr.reference_luminance);
    }

    #[test]
    fn an_hlg_description_has_headroom_even_when_the_client_states_no_range() {
        // HLG's implied primary volume maximum is 1000 cd/m², not reference
        // white. Reporting reference white is what made an HLG stream arrive
        // on a screen that looked incapable of showing it: a client compares
        // the target maximum with reference white and equality means no
        // headroom, which keeps it in SDR.
        let hlg = Description {
            transfer: TransferFunction::Hlg,
            primaries: Primaries::BT2020,
            ..Description::default()
        };
        assert_eq!(encodable_peak(&hlg, None), HLG_PEAK_LUMINANCE);
        assert_eq!(displayable_peak(&hlg, None), HLG_PEAK_LUMINANCE);
        assert!(
            displayable_peak(&hlg, None) > hlg.reference_luminance,
            "an HLG description that reports no headroom is an SDR description"
        );

        // Every SDR curve keeps the volume it always had.
        for transfer in [
            TransferFunction::Srgb,
            TransferFunction::Gamma22,
            TransferFunction::Gamma28,
            TransferFunction::Linear,
        ] {
            let sdr = Description {
                transfer,
                ..Description::default()
            };
            assert_eq!(encodable_peak(&sdr, None), sdr.reference_luminance);
        }
    }

    #[test]
    fn a_stated_luminance_range_is_what_the_description_reports() {
        // `set_luminances` states the volume's minimum and maximum, and
        // discarding them was the other half of the HLG bug: a client that
        // says its content reaches 1000 cd/m² has to be told that, not the
        // compositor's default of reference white.
        let hlg = Description {
            transfer: TransferFunction::Hlg,
            primaries: Primaries::BT2020,
            reference_luminance: 203.0,
        };
        let stated = LuminanceRange {
            min: 0.005,
            max: 1000.0,
        };

        // The minimum travels in ten-thousandths of a cd/m².
        let (min, max, reference) = luminance_args(&hlg, Some(stated));
        assert_eq!(min, 50);
        assert_eq!(max, 1000);
        assert_eq!(reference, 203);

        // And the target pair reports the volume the client named, which is
        // what a client reads for headroom.
        let (target_min, target_max) = target_luminance_args(&hlg, Some(stated));
        assert_eq!(target_min, min);
        assert_eq!(target_max, 1000);
        assert!(target_max > reference, "the stated range has no headroom");

        // A stated minimum the client set survives to the wire untouched.
        let dim = LuminanceRange {
            min: 0.2,
            max: 600.0,
        };
        assert_eq!(luminance_args(&hlg, Some(dim)).0, 2000);
    }

    #[test]
    fn pq_ignores_a_stated_maximum_because_its_encoding_is_absolute() {
        // "With transfer_function.st2084_pq the given 'max_lum' value is
        // ignored, and 'max_lum' is taken as 'min_lum' + 10000 cd/m²." A
        // client that states 4000 for a PQ description has said nothing about
        // the encodable maximum.
        let pq = hdr_description();
        let stated = LuminanceRange {
            min: 0.005,
            max: 4000.0,
        };
        assert_eq!(encodable_peak(&pq, Some(stated)), PQ_PEAK);
        assert_eq!(displayable_peak(&pq, Some(stated)), HDR_PEAK_LUMINANCE);
        assert_eq!(luminance_args(&pq, Some(stated)).1, PQ_PEAK as u32);
    }

    #[test]
    fn luminances_are_validated_in_the_units_the_protocol_compares_them_in() {
        // "If 'max_lum' or 'reference_lum' are less than or equal to
        // 'min_lum', the protocol error invalid_luminance is raised." The
        // minimum arrives in ten-thousandths and the other two in whole
        // cd/m², and the old check compared the wrong pair: it refused a
        // reference white above the maximum (which is legal) and accepted a
        // reference white of zero.
        //
        // The defaults every client starts from.
        assert!(luminances_are_valid(2_000, 80, 80));
        // What this compositor's own descriptions state.
        assert!(luminances_are_valid(2_000, 10_000, 203));
        // A reference white of no light at all: 0 <= 0.2 cd/m².
        assert!(!luminances_are_valid(2_000, 1_000, 0));
        // The minimum above the reference white, which the old check missed.
        assert!(!luminances_are_valid(3_000, 1_000, 0));
        // Maximum equal to the minimum is not a range.
        assert!(!luminances_are_valid(1_000, 0, 80));
        assert!(!luminances_are_valid(10_000, 1, 80));
        // A reference white above the maximum is legal, not invalid.
        assert!(luminances_are_valid(2_000, 500, 203));
        // A maximum that would overflow a u32 in ten-thousandths is compared
        // in cd/m² instead.
        assert!(luminances_are_valid(2_000, u32::MAX, 203));
    }

    #[test]
    fn a_window_across_two_screens_belongs_to_the_one_it_is_most_on() {
        // The rule `output_of_surface` applies, on the geometry rather than
        // through the compositor: a window wide enough to cross a monitor edge
        // overlaps both, and the first one listed is not an answer — it flips
        // with output order and calls a window nine tenths on the HDR screen
        // an SDR one.
        use smithay::utils::{Physical, Rectangle};
        let dp1: Rectangle<i32, Physical> = Rectangle::new((0, 0).into(), (2560, 1440).into());
        let dp3: Rectangle<i32, Physical> = Rectangle::new((2560, 0).into(), (2560, 1440).into());

        let overlap = |window: Rectangle<i32, Physical>, screen: Rectangle<i32, Physical>| {
            screen
                .intersection(window)
                .map(|shared| shared.size.w as i64 * shared.size.h as i64)
                .unwrap_or(0)
        };

        // Mostly on the right-hand screen: 560 wide on one, 840 on the other.
        let straddling: Rectangle<i32, Physical> =
            Rectangle::new((2000, 100).into(), (1400, 800).into());
        assert!(overlap(straddling, dp3) > overlap(straddling, dp1));

        // Entirely on the left: the other screen must not be the answer at all.
        let left: Rectangle<i32, Physical> = Rectangle::new((100, 100).into(), (800, 600).into());
        assert!(overlap(left, dp1) > 0);
        assert_eq!(overlap(left, dp3), 0);
    }

    #[test]
    fn the_same_description_always_has_the_same_identity() {
        // A client compares identities to decide whether its surface already
        // matches the output. A fresh number per request makes every match
        // look like a mismatch, and makes the identity announced by
        // `preferred_changed` disagree with the one handed back afterwards.
        assert_eq!(
            identity_for(&Description::default()),
            identity_for(&Description::default())
        );
        assert_eq!(
            identity_for(&hdr_description()),
            identity_for(&hdr_description())
        );
        assert_ne!(
            identity_for(&Description::default()),
            identity_for(&hdr_description())
        );
    }

    #[test]
    fn a_client_minting_descriptions_cannot_evict_the_compositors_own() {
        // The table is capped, so a client can always fill it. What it must
        // not be able to do is push SDR or HDR out: those are the descriptions
        // `notify_surface_colour` looks up on every layout, and a new identity
        // for one of them is `preferred_changed` sent to every client in the
        // session — a broadcast from a client that need not be one of the
        // victims. They are pinned; the client's own mints are not.
        let sdr = identity_for(&Description::default());
        let hdr = identity_for(&hdr_description());
        assert!(compositor_description(&Description::default()));
        assert!(compositor_description(&hdr_description()));
        assert!(compositor_description(&windows_scrgb_description()));

        let client = Description {
            transfer: TransferFunction::Srgb,
            primaries: Primaries::BT2020,
            reference_luminance: 999.0,
        };
        assert!(!compositor_description(&client));
        let first = identity_for(&client);

        // More distinct descriptions than the table holds, which is what a
        // hostile client does with a parametric creator.
        for step in 0..(KNOWN_DESCRIPTIONS + 6) {
            let minted = Description {
                reference_luminance: 1_000.0 + step as f32,
                ..client
            };
            identity_for(&minted);
        }

        assert_eq!(
            identity_for(&Description::default()),
            sdr,
            "the SDR description changed identity under a client's mints"
        );
        assert_eq!(
            identity_for(&hdr_description()),
            hdr,
            "the HDR description changed identity under a client's mints"
        );

        // The client's own description *is* evictable — nothing depends on its
        // identity — and it comes back with a fresh number rather than a
        // recycled one.
        let second = identity_for(&client);
        assert_ne!(first, second);
    }

    #[test]
    fn a_surface_that_said_nothing_is_srgb() {
        // Not a guess: the protocol requires it.
        assert_eq!(Description::default().transfer, TransferFunction::Srgb);
        assert_eq!(Description::default().primaries, Primaries::SRGB);
    }

    #[test]
    fn an_output_object_describes_the_global_not_the_client_resource() {
        // The wl_output resource may be released at any time, and the object
        // still has to describe the global. Only the compositor dropping the
        // output takes the answer away, and then it has to say `no_output`
        // rather than make an SDR description up.
        let output = Output::new(
            "test-output".to_owned(),
            smithay::output::PhysicalProperties {
                size: (0, 0).into(),
                subpixel: smithay::output::Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        );
        let weak = output.downgrade();
        assert!(described_output(Some(&weak)).is_some());
        drop(output);
        assert!(described_output(Some(&weak)).is_none());
        assert!(described_output(None).is_none());
    }

    #[test]
    fn hdr_is_pq_and_hlg_and_not_the_rest() {
        use viewport_vulkan::color::{Description, Primaries, TransferFunction};

        let hdr = |transfer| Description {
            transfer,
            primaries: Primaries::BT2020,
            reference_luminance: 203.0,
        };
        assert!(super::is_hdr(hdr(TransferFunction::Pq)));
        assert!(super::is_hdr(hdr(TransferFunction::Hlg)));
        assert!(!super::is_hdr(hdr(TransferFunction::Srgb)));
        assert!(!super::is_hdr(hdr(TransferFunction::Gamma22)));
        assert!(!super::is_hdr(hdr(TransferFunction::Gamma28)));
        assert!(!super::is_hdr(hdr(TransferFunction::Linear)));
    }

    #[test]
    fn a_feedback_entry_for_a_dead_surface_is_not_usable() {
        // The object is only inert, and every walk over `feedback` (the
        // `notify_surface_colour` sweep included) has to leave a dead surface
        // out: `get_parent` would unwrap its removed private data.
        assert!(feedback_usable(true, true));
        assert!(!feedback_usable(true, false));
        assert!(!feedback_usable(false, true));
        assert!(!feedback_usable(false, false));
    }
}
