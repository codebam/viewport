// SPDX-License-Identifier: GPL-3.0-or-later
//
// wp_color_representation_v1.
//
// Smithay has no handler for this either, so — like `color_management` — it is
// written here against the wire bindings in wayland-protocols.
//
// What it does: a client says what the code words in its Y′CbCr buffers
// *mean* — the matrix they were encoded with, whether they fill 0..=1 or the
// broadcast 16..=235 slice, where downsampled chroma sits relative to luma.
// None of that is carried by a DMA-BUF, which left every compositor guessing
// the same way: matrix from the picture's height, range narrow, siting the
// MPEG default. The guess is right almost always and wrong exactly where
// nobody notices immediately — a washed-out frame is easy to blame on the
// file.
//
// The state lands in the surface's data map as a
// [`viewport_vulkan::color::SurfaceRepresentation`], and the renderer reads
// it when it imports the buffer — the same arrangement `wp-color-management-v1`
// uses for `SurfaceColor`, and for the same reason: the import path is handed
// the surface's `SurfaceData` and nothing else, so a type defined over here
// could not be looked up from there.
//
// What this compositor does *not* advertise is what its Vulkan sampler
// cannot be told: identity coefficients, FCC, SMPTE 240, BT.2020 constant
// luminance, ICtCp, and H.273 chroma types 4 and 5, which place chroma a
// full row away from anything Vulkan can name. A client asking for one is
// refused at the request rather than accepted and quietly ignored.

use smithay::backend::renderer::utils::RendererSurfaceStateUserData;
use smithay::reexports::wayland_protocols::wp::color_representation::v1::server::{
    wp_color_representation_manager_v1::{self, WpColorRepresentationManagerV1},
    wp_color_representation_surface_v1::{
        self, AlphaMode as WireAlphaMode, ChromaLocation as WireChromaLocation,
        Coefficients as WireCoefficients, Range as WireRange, WpColorRepresentationSurfaceV1,
    },
};
use smithay::reexports::wayland_server::backend::{GlobalId, ObjectId};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::wayland::compositor::{
    with_states, BufferAssignment, Cacheable, SurfaceAttributes, SurfaceData,
};

pub use viewport_vulkan::color::{
    ChromaLocation, ChromaSiting, Coefficients, Range, Representation, SurfaceRepresentation,
};

/// The version of the protocol this implements.
pub(crate) const VERSION: u32 = 1;

/// Everything the compositor holds for colour representation.
#[derive(Debug)]
pub struct ColorRepresentationState {
    _global: GlobalId,
    /// The live per-surface objects, for the two things the protocol asks of
    /// the compositor and no one else can answer: at most one object per
    /// surface (`surface_exists`), and a commit-time format check that has to
    /// raise its error on the right object.
    surfaces: Vec<(WpColorRepresentationSurfaceV1, WlSurface)>,
}

impl ColorRepresentationState {
    pub fn new<D>(display: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<WpColorRepresentationManagerV1, ()> + 'static,
    {
        Self {
            _global: display.create_global::<D, WpColorRepresentationManagerV1, _>(VERSION, ()),
            surfaces: Vec::new(),
        }
    }

    /// Drop the objects whose client or surface has gone.
    fn reap(&mut self) {
        self.surfaces
            .retain(|(object, surface)| object.is_alive() && surface.is_alive());
    }

    /// The live object for a surface, if one exists.
    fn object_for(&self, surface: &WlSurface) -> Option<WpColorRepresentationSurfaceV1> {
        self.surfaces
            .iter()
            .find(|(_, held)| held == surface)
            .map(|(object, _)| object.clone())
    }

    /// The live object a declaration came from, if that object is still alive.
    ///
    /// By identity rather than by surface, because the two are not the same
    /// question: a client may destroy the object and make another one for the
    /// same surface while a commit is still blocked, and the pixel-format
    /// error a commit raises belongs to the object that made the declaration —
    /// not to whichever object answers for the surface by the time the
    /// transaction applies. Resolving by surface either dropped the error
    /// (the object was gone) or raised it on an object that never made the
    /// request (a new one had taken its place).
    fn object_for_author(
        &self,
        author: Option<&ObjectId>,
    ) -> Option<&WpColorRepresentationSurfaceV1> {
        let author = author?;
        self.surfaces
            .iter()
            .map(|(object, _)| object)
            .find(|object| object.id() == *author && object.is_alive())
    }
}

/// The alpha modes this compositor advertises.
///
/// Only the one every Wayland surface already gets composited as. Straight
/// alpha changes what the blending equation expects of the buffer's RGB
/// channels, and this compositor's paths — the web shell's DMA-BUF included
/// — all speak premultiplied.
pub fn supported_alpha_modes() -> &'static [WireAlphaMode] {
    &[WireAlphaMode::PremultipliedElectrical]
}

/// The coefficient-and-range pairs this compositor advertises.
///
/// Exactly the matrices its Vulkan `VkSamplerYcbcrConversion` can be told,
/// each across both ranges. Identity is deliberately absent: it names no
/// conversion — an RGB buffer is already what the renderer draws — so
/// advertising it would promise a check this renderer never performs, and
/// refusing it costs no real client, because a client with RGB buffers has
/// nothing to declare.
pub fn supported_coefficients_and_ranges() -> &'static [(WireCoefficients, WireRange)] {
    &[
        (WireCoefficients::Bt709, WireRange::Full),
        (WireCoefficients::Bt709, WireRange::Limited),
        (WireCoefficients::Bt601, WireRange::Full),
        (WireCoefficients::Bt601, WireRange::Limited),
        (WireCoefficients::Bt2020, WireRange::Full),
        (WireCoefficients::Bt2020, WireRange::Limited),
    ]
}

/// Map the protocol's named coefficients onto the renderer's.
///
/// `None` for everything not advertised, and the request handler raises the
/// protocol's own error rather than substituting a nearby matrix: BT.601 and
/// BT.709 differ by a green cast on exactly the material a declaration is
/// most likely to arrive for.
pub fn coefficients_from_wire(wire: WireCoefficients) -> Option<Coefficients> {
    Some(match wire {
        WireCoefficients::Bt709 => Coefficients::Bt709,
        WireCoefficients::Bt601 => Coefficients::Bt601,
        WireCoefficients::Bt2020 => Coefficients::Bt2020,
        // Identity (no conversion), FCC, SMPTE 240, BT.2020 CL, ICtCp: none
        // of these is a thing a Vulkan sampler conversion can be asked to do.
        _ => return None,
    })
}

/// Map the protocol's range onto the renderer's.
pub fn range_from_wire(wire: WireRange) -> Option<Range> {
    Some(match wire {
        WireRange::Full => Range::Full,
        WireRange::Limited => Range::Limited,
        // 0 is invalid and never on the wire for a well-formed request; the
        // generated `into_result` catches it before this is reached.
        _ => return None,
    })
}

/// Map one H.273 chroma sample location onto its two Vulkan axes.
///
/// `None` for types 4 and 5, which site chroma a full row below (or between)
/// the luma rows: `VkChromaLocation` names only cosited-even and midpoint,
/// so there is nothing to ask the sampler for.
pub fn siting_from_wire(wire: WireChromaLocation) -> Option<ChromaSiting> {
    let (horizontal, vertical) = match wire {
        WireChromaLocation::Type0 => (ChromaLocation::CositedEven, ChromaLocation::Midpoint),
        WireChromaLocation::Type1 => (ChromaLocation::Midpoint, ChromaLocation::Midpoint),
        WireChromaLocation::Type2 => (ChromaLocation::CositedEven, ChromaLocation::CositedEven),
        WireChromaLocation::Type3 => (ChromaLocation::Midpoint, ChromaLocation::CositedEven),
        _ => return None,
    };
    Some(ChromaSiting {
        horizontal,
        vertical,
    })
}

/// The colour representation a client has set, stored inside Smithay's
/// per-surface `cached_state` so blocked/synchronized transactions keep their
/// own commit snapshot instead of reading newer uncommitted requests.
///
/// The object that parked the declaration travels with it. A commit can be
/// blocked on a buffer's fence for an arbitrary time, and the declaring object
/// can be destroyed — or destroyed and replaced — in the meantime, so the
/// object the commit-time pixel-format error belongs on is not something that
/// can be recovered from the surface when the transaction applies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CachedRepresentation {
    pub representation: Option<Representation>,
    /// The `wp_color_representation_surface_v1` that parked this value.
    pub author: Option<ObjectId>,
}

impl Cacheable for CachedRepresentation {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        self.clone()
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

#[derive(Debug, Default)]
struct RepresentationHookRegistered;

/// What the commit-time pixel-format check has to say about a declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Nothing contradicts it: publish it.
    Apply,
    /// The surface's contents are not Y′CbCr: raise `pixel_format` and do not
    /// publish a declaration the pixels contradict.
    Mismatch,
}

/// The protocol's commit-time pixel-format check, as a table.
///
/// `contents` is `None` when the surface has no committed buffer to
/// contradict — never attached, or attached and then removed — because the
/// protocol says the check happens "if contents exist". Otherwise it says
/// whether those contents are Y′CbCr.
fn format_verdict(declaration: Option<Representation>, contents: Option<bool>) -> Verdict {
    match (
        declaration.filter(|declaration| !declaration.is_empty()),
        contents,
    ) {
        (Some(_), Some(false)) => Verdict::Mismatch,
        _ => Verdict::Apply,
    }
}

/// Whether a buffer is Y′CbCr: an shm buffer is RGB by definition, and a
/// DMA-BUF is Y′CbCr exactly when its fourcc says so.
fn is_ycbcr(buffer: &WlBuffer) -> bool {
    smithay::wayland::dmabuf::get_dmabuf(buffer)
        .ok()
        .is_some_and(|dmabuf| {
            use smithay::backend::allocator::Buffer as _;
            viewport_vulkan::format::is_yuv(dmabuf.format().code)
        })
}

/// Whether the contents a surface has committed right now are Y′CbCr, or
/// `None` when it has no contents.
///
/// Two sources, because a commit need not attach a buffer. Smithay's
/// `SurfaceAttributes` carries the buffer *this* commit attached — its
/// post-commit hook runs before `on_commit_buffer_handler` consumes it — and
/// the renderer's own per-surface state holds the one still attached from an
/// earlier commit. Reading only the first was the bug: a client could attach
/// an RGB buffer, commit, then declare Y′CbCr and commit again, and the check
/// never saw a buffer at all, because `SurfaceAttributes` only holds the
/// buffer of the commit that carried one.
fn committed_contents(states: &SurfaceData) -> Option<bool> {
    {
        let mut attributes = states.cached_state.get::<SurfaceAttributes>();
        match attributes.current().buffer.as_ref() {
            Some(BufferAssignment::NewBuffer(buffer)) => return Some(is_ycbcr(buffer)),
            // Attached and then removed: there are no contents to contradict.
            Some(BufferAssignment::Removed) => return None,
            None => {}
        }
    }
    let held = states.data_map.get::<RendererSurfaceStateUserData>()?;
    let held = held.lock().ok()?;
    Some(is_ycbcr(held.buffer()?))
}

/// Swap the committed representation from the surface transaction into
/// [`SurfaceRepresentation`], after holding the commit to the pixel format.
///
/// The protocol's own verification runs first: a Y′CbCr declaration against
/// an RGB buffer has no meaning, and the client that committed one has said
/// something contradictory — which is its error to raise, its connection to
/// lose, and the only way a wrong declaration stops being a quiet one. The
/// declaration is written only once the check has passed, so a rejected
/// commit never publishes the metadata it was rejected for.
fn apply_pending_representation(surface: &WlSurface, state: &ViewportState) {
    with_states(surface, |states| {
        let (representation, author) = {
            let mut cached = states.cached_state.get::<CachedRepresentation>();
            let current = cached.current();
            (current.representation, current.author.clone())
        };

        if format_verdict(representation, committed_contents(states)) == Verdict::Mismatch {
            match state
                .color_representation
                .object_for_author(author.as_ref())
            {
                Some(object) => object.post_error(
                    wp_color_representation_surface_v1::Error::PixelFormat,
                    "a Y'CbCr declaration was made for a buffer that is not Y'CbCr",
                ),
                // The declaring object was destroyed while the commit was
                // blocked, so there is no live object to raise the protocol
                // error on. Publishing the declaration anyway would hand the
                // renderer a Y′CbCr conversion for RGB pixels; dropping it
                // matches what the destroy meant — the metadata goes with the
                // object — and the alternative, posting on a recreated object,
                // would name a request that object never made.
                None => tracing::warn!(
                    "a Y'CbCr declaration for a buffer that is not Y'CbCr cannot be \
                     reported: the object that made it is gone"
                ),
            }
            return;
        }

        states
            .data_map
            .insert_if_missing_threadsafe(SurfaceRepresentation::default);
        if let Some(held) = states.data_map.get::<SurfaceRepresentation>() {
            if let Ok(mut slot) = held.0.lock() {
                *slot = representation;
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Protocol plumbing
//
// Implemented directly on ViewportState rather than behind a generic
// delegate, exactly as `color_management` is: this is the compositor's own
// code, and the delegate dance exists to make a handler reusable across
// compositors, which this one is not.
// ---------------------------------------------------------------------------

use crate::state::ViewportState;

impl GlobalDispatch<WpColorRepresentationManagerV1, ()> for ViewportState {
    fn bind(
        _state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<WpColorRepresentationManagerV1>,
        _global: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let manager = data_init.init(resource, ());

        // The protocol wants the advertisement sent whole at bind time, then
        // `done`. A client picks from it, so as everywhere else the list and
        // the mappings above have to stay in agreement — which is what the
        // test below enforces.
        for mode in supported_alpha_modes() {
            manager.supported_alpha_mode(*mode);
        }
        for (coefficients, range) in supported_coefficients_and_ranges() {
            manager.supported_coefficients_and_ranges(*coefficients, *range);
        }
        manager.done();
    }
}

impl Dispatch<WpColorRepresentationManagerV1, ()> for ViewportState {
    fn request(
        state: &mut Self,
        _client: &Client,
        manager: &WpColorRepresentationManagerV1,
        request: wp_color_representation_manager_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_color_representation_manager_v1::Request::GetSurface { id, surface } => {
                state.color_representation.reap();
                if state.color_representation.object_for(&surface).is_some() {
                    // One object per surface, for the surface's life — or
                    // rather its object's, since destroy ends the claim.
                    manager.post_error(
                        wp_color_representation_manager_v1::Error::SurfaceExists,
                        "a colour representation already exists for this surface",
                    );
                    let _ = id;
                    return;
                }
                let object = data_init.init(id, surface.clone());
                state
                    .color_representation
                    .surfaces
                    .push((object.clone(), surface.clone()));

                // The hook is registered once per surface ever: it reads the
                // parked value — and the object that parked it — out of the
                // commit's own snapshot rather than a captured object, so a
                // blocked commit is validated against the declaration it
                // carries and the error goes to the object that made it (see
                // `apply_pending_representation`).
                let first = with_states(&surface, |states| {
                    states
                        .data_map
                        .insert_if_missing_threadsafe(RepresentationHookRegistered::default)
                });
                if first {
                    smithay::wayland::compositor::add_post_commit_hook::<ViewportState, _>(
                        &surface,
                        |state, _, surface| apply_pending_representation(surface, state),
                    );
                }
            }
            wp_color_representation_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<WpColorRepresentationSurfaceV1, WlSurface> for ViewportState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        object: &WpColorRepresentationSurfaceV1,
        request: wp_color_representation_surface_v1::Request,
        surface: &WlSurface,
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use wp_color_representation_surface_v1::{Error, Request};

        match request {
            // "Destroying this object unsets all the colour representation
            // metadata from the surface" — and unsetting is double-buffered,
            // so it is parked rather than applied on the spot. A destructor
            // stays legal on an inert object: there is nothing left to reach
            // on a surface that is already gone.
            Request::Destroy => {
                if surface.is_alive() {
                    park(surface, None, None);
                }
            }

            request => {
                // The surface is gone: the object is inert, and every other
                // request on an inert object is the protocol error rather
                // than silence.
                if !surface.is_alive() {
                    object.post_error(Error::Inert, "the surface of this object is destroyed");
                    return;
                }

                match request {
                    Request::SetAlphaMode { alpha_mode } => {
                        let Ok(mode) = alpha_mode.into_result() else {
                            object.post_error(Error::AlphaMode, "unknown alpha mode");
                            return;
                        };
                        if !supported_alpha_modes().contains(&mode) {
                            // The request is only legal for advertised modes; say so
                            // rather than accepting a promise this compositor cannot
                            // keep — straight alpha changes the blending equation,
                            // and every path here already premultiplies.
                            object.post_error(Error::AlphaMode, "this alpha mode is not supported");
                        }
                        // `premultiplied_electrical` is what already happens to
                        // every surface; double-buffered or not, the declaration
                        // asks for the status quo and parking it changes nothing.
                    }

                    Request::SetCoefficientsAndRange {
                        coefficients,
                        range,
                    } => {
                        let Ok(coefficients) = coefficients.into_result() else {
                            object.post_error(Error::Coefficients, "unknown matrix coefficients");
                            return;
                        };
                        let Ok(range) = range.into_result() else {
                            object.post_error(Error::Coefficients, "unknown range");
                            return;
                        };
                        if !supported_coefficients_and_ranges().contains(&(coefficients, range)) {
                            object.post_error(
                                Error::Coefficients,
                                "this coefficients-and-range combination is not supported",
                            );
                            return;
                        }
                        // The conversions above cannot fail for an advertised
                        // combination — the test that they do not is what keeps that
                        // true rather than merely likely. A declaration already in
                        // flight keeps its chroma siting; these two fields arrive
                        // together and replace each other together.
                        let mut value = current_declaration(surface).unwrap_or_default();
                        value.coefficients = coefficients_from_wire(coefficients);
                        value.range = range_from_wire(range);
                        park(surface, Some(value), Some(object.id()));
                    }

                    Request::SetChromaLocation { chroma_location } => {
                        let Ok(location) = chroma_location.into_result() else {
                            object.post_error(Error::ChromaLocation, "unknown chroma location");
                            return;
                        };
                        let Some(siting) = siting_from_wire(location) else {
                            object.post_error(
                                Error::ChromaLocation,
                                "this chroma location has no Vulkan equivalent",
                            );
                            return;
                        };
                        // Siting is its own double-buffered field, so setting it
                        // before any coefficients parks a declaration whose matrix
                        // half is still the renderer's guess — and setting it after
                        // updates that declaration without disturbing the matrix.
                        let mut value = current_declaration(surface).unwrap_or_default();
                        value.chroma = Some(siting);
                        park(surface, Some(value), Some(object.id()));
                    }

                    _ => {}
                }
            }
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        object: &WpColorRepresentationSurfaceV1,
        _surface: &WlSurface,
    ) {
        // The protocol's destroy is a destructor, so this runs for a client
        // that destroys the object and for one that disconnects without it.
        // Waiting for the next `get_surface` to reap would keep the held
        // `WlSurface` alive in the meantime.
        state
            .color_representation
            .surfaces
            .retain(|(held, _)| held != object);
    }
}

/// The declaration a surface is currently heading towards in its pending
/// `CachedRepresentation`. Because `Destroy` sets pending directly to `None`
/// and `Cacheable::commit` preserves the last committed value in pending until
/// overwritten, reading `.pending()` never resurrects an unset declaration from
/// `SurfaceRepresentation`.
fn current_declaration(surface: &WlSurface) -> Option<Representation> {
    with_states(surface, |states| {
        states
            .cached_state
            .get::<CachedRepresentation>()
            .pending()
            .representation
    })
}

/// Park a declaration for the next commit, and the object that made it.
///
/// The author is part of the parked value rather than a lookup at commit time
/// on purpose: the commit's own snapshot is the only record of which object
/// the declaration came from, and it has to survive the object being destroyed
/// while the commit is blocked.
fn park(surface: &WlSurface, representation: Option<Representation>, author: Option<ObjectId>) {
    with_states(surface, |states| {
        let mut cache = states.cached_state.get::<CachedRepresentation>();
        let pending = cache.pending();
        pending.representation = representation;
        pending.author = author;
    });
}

// The hook keeps reading the *commit's* snapshot rather than the live object.
// A declaration parked after a destroy-and-recreate is validated against the
// object that made it and never against the surface's current one, and a
// declaration whose object is gone is dropped instead of being raised on a
// stranger: see `object_for_author` and `apply_pending_representation`.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_advertised_pair_maps_to_the_renderer() {
        // The request handler treats "advertised" as "mappable" and parks the
        // mapped value without a fallible path. If an advertised combination
        // ever mapped to None, a compliant client's declaration would vanish
        // silently — the exact quiet wrong this protocol exists to end.
        for (coefficients, range) in supported_coefficients_and_ranges() {
            assert!(
                coefficients_from_wire(*coefficients).is_some(),
                "advertised {coefficients:?} but cannot map it"
            );
            assert!(
                range_from_wire(*range).is_some(),
                "advertised {range:?} but cannot map it"
            );
        }
    }

    #[test]
    fn unadvertised_coefficients_are_refused_rather_than_substituted() {
        // BT.601 substituted for ICtCp, or any matrix for "identity", is a
        // wrong picture with a straight face on it.
        assert_eq!(coefficients_from_wire(WireCoefficients::Identity), None);
        assert_eq!(coefficients_from_wire(WireCoefficients::Fcc), None);
        assert_eq!(coefficients_from_wire(WireCoefficients::Smpte240), None);
        assert_eq!(coefficients_from_wire(WireCoefficients::Bt2020Cl), None);
        assert_eq!(coefficients_from_wire(WireCoefficients::Ictcp), None);
    }

    #[test]
    fn the_three_advertised_matrices_are_the_three_the_sampler_takes() {
        assert_eq!(
            coefficients_from_wire(WireCoefficients::Bt709),
            Some(Coefficients::Bt709)
        );
        assert_eq!(
            coefficients_from_wire(WireCoefficients::Bt601),
            Some(Coefficients::Bt601)
        );
        assert_eq!(
            coefficients_from_wire(WireCoefficients::Bt2020),
            Some(Coefficients::Bt2020)
        );
    }

    #[test]
    fn the_four_expressible_chroma_sitings_land_on_the_axes_vulkan_names() {
        // H.273 0 is what the MPEG family and hardware decoders use; getting
        // horizontal and vertical the wrong way round is a chroma shift
        // nobody can unsee once pointed out, so both axes are pinned.
        assert_eq!(
            siting_from_wire(WireChromaLocation::Type0),
            Some(ChromaSiting {
                horizontal: ChromaLocation::CositedEven,
                vertical: ChromaLocation::Midpoint,
            })
        );
        assert_eq!(
            siting_from_wire(WireChromaLocation::Type1),
            Some(ChromaSiting {
                horizontal: ChromaLocation::Midpoint,
                vertical: ChromaLocation::Midpoint,
            })
        );
        assert_eq!(
            siting_from_wire(WireChromaLocation::Type2),
            Some(ChromaSiting {
                horizontal: ChromaLocation::CositedEven,
                vertical: ChromaLocation::CositedEven,
            })
        );
        assert_eq!(
            siting_from_wire(WireChromaLocation::Type3),
            Some(ChromaSiting {
                horizontal: ChromaLocation::Midpoint,
                vertical: ChromaLocation::CositedEven,
            })
        );
    }

    #[test]
    fn chroma_sitings_vulkan_cannot_name_are_refused() {
        assert_eq!(siting_from_wire(WireChromaLocation::Type4), None);
        assert_eq!(siting_from_wire(WireChromaLocation::Type5), None);
    }

    #[test]
    fn only_the_alpha_mode_every_surface_already_gets_is_advertised() {
        // If a second mode were ever advertised, `set_alpha_mode` would have
        // to do more than accept it — this pins the assumption it rests on.
        assert_eq!(
            supported_alpha_modes(),
            &[WireAlphaMode::PremultipliedElectrical]
        );
    }

    #[test]
    fn a_declaration_is_only_published_when_the_contents_agree_with_it() {
        // A client may declare after the buffer it applies to is already
        // attached: attach, commit, then `set_coefficients_and_range` and
        // commit again. The commit that carries the declaration attaches
        // nothing, so a check that only looked at *this* commit's buffer found
        // none and let a Y′CbCr declaration onto RGB pixels.
        let declaration = Representation {
            coefficients: coefficients_from_wire(WireCoefficients::Bt709),
            range: range_from_wire(WireRange::Limited),
            chroma: None,
        };
        assert!(!declaration.is_empty());

        // Y′CbCr contents, or no contents at all: the declaration stands.
        assert_eq!(
            format_verdict(Some(declaration), Some(true)),
            Verdict::Apply
        );
        assert_eq!(format_verdict(Some(declaration), None), Verdict::Apply);

        // The same declaration over RGB contents: `pixel_format`, and not
        // published.
        assert_eq!(
            format_verdict(Some(declaration), Some(false)),
            Verdict::Mismatch
        );

        // Nothing declared, or an empty declaration: nothing to contradict.
        assert_eq!(format_verdict(None, Some(false)), Verdict::Apply);
        assert_eq!(format_verdict(None, None), Verdict::Apply);
        assert_eq!(
            format_verdict(Some(Representation::default()), Some(false)),
            Verdict::Apply
        );
    }
}
