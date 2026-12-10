// SPDX-License-Identifier: GPL-3.0-or-later
//
// tearing-control-v1: letting a client choose latency over a whole frame.
//
// Every frame this compositor puts on screen is flipped in at a vblank, so a
// frame is finished before any of it is visible. That costs up to one refresh
// of latency, which is invisible on a desktop and is exactly what a
// competitive game does not want: it would rather have the newest frame
// part-drawn than the previous one whole.
//
// The protocol is one hint per surface. A client says "presentation is async"
// and the compositor may flip that surface's frames in as soon as the hardware
// takes them — tearing across the screen where the old frame and the new one
// meet.
//
// Honoured only for a surface that is alone on its output. A torn frame tears
// the whole screen, not one window: a game asking for it while a terminal and
// a bar are on the same monitor would tear those too, and neither asked.
// Smithay implements neither the protocol nor, until the patch this build
// carries, the flip itself.

use smithay::reexports::wayland_protocols::wp::tearing_control::v1::server::{
    wp_tearing_control_manager_v1::{self, WpTearingControlManagerV1},
    wp_tearing_control_v1::{self, PresentationHint, WpTearingControlV1},
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::wayland::compositor::{add_post_commit_hook, with_states, Cacheable};

/// The global, and which surfaces have asked.
#[derive(Debug, Default)]
pub struct TearingControlState {
    /// The surfaces with a live control object, whatever its hint. The
    /// protocol allows one control per surface, and the check a second
    /// `get_tearing_control` must fail is "does one exist", not "does one
    /// exist with the async hint" — which is what this is for, distinct from
    /// the list below because a control that never set a hint still exists.
    bound: Vec<WlSurface>,
    /// The surfaces whose clients asked for asynchronous presentation. Kept
    /// here rather than in surface state because the question asked at flip
    /// time is "does the one surface on this output want it", which is a
    /// lookup and not a walk of the tree.
    wants_tearing: Vec<WlSurface>,
}

impl TearingControlState {
    pub fn new<D>(display: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<WpTearingControlManagerV1, ()> + 'static,
    {
        display.create_global::<D, WpTearingControlManagerV1, _>(1, ());
        Self::default()
    }

    /// Whether this surface asked to be presented as soon as possible.
    ///
    /// Dead entries are filtered out here rather than trusted: Wayland
    /// recycles object ids, so a `WlSurface` a control object outlived
    /// compares equal to the next surface its client made from the same id —
    /// without the filter that surface would inherit a tearing hint it never
    /// asked for.
    pub fn wants_tearing(&self, surface: &WlSurface) -> bool {
        self.wants_tearing
            .iter()
            .filter(|other| smithay::utils::IsAlive::alive(*other))
            .any(|other| other == surface)
    }

    /// Whether any surface has asked for asynchronous presentation.
    ///
    /// [`crate::state::ViewportState::output_wants_tearing`] runs once per
    /// output per frame, and the answer is almost always no. This lets it
    /// return before walking the space and locking the output's layer map.
    pub fn any_wants_tearing(&self) -> bool {
        // The same liveness filter as `wants_tearing`, and for the same
        // reason: one dead entry would otherwise pin this true, which buys
        // nothing but the walk this exists to skip — and asserts tearing is
        // wanted when no client is asking.
        self.wants_tearing
            .iter()
            .any(smithay::utils::IsAlive::alive)
    }

    /// Whether a control object for this surface is alive.
    ///
    /// Filtered on liveness as the lookups above: a record whose surface is
    /// gone must not shadow the control object a recycled object id is about
    /// to make legitimate.
    fn bound(&self, surface: &WlSurface) -> bool {
        self.bound
            .iter()
            .filter(|other| smithay::utils::IsAlive::alive(*other))
            .any(|other| other == surface)
    }

    fn set(&mut self, surface: &WlSurface, wants: bool) {
        self.wants_tearing.retain(smithay::utils::IsAlive::alive);
        if !smithay::utils::IsAlive::alive(surface) {
            return;
        }
        let held = self.wants_tearing(surface);
        if wants && !held {
            self.wants_tearing.push(surface.clone());
        } else if !wants && held {
            self.wants_tearing.retain(|other| other != surface);
        }
    }

    /// Record a control object for `surface`, at its creation.
    fn bind(&mut self, surface: &WlSurface) {
        self.bound.retain(smithay::utils::IsAlive::alive);
        if !self.bound(surface) {
            self.bound.push(surface.clone());
        }
    }

    /// Drop the record of one control object for `surface`. Whether the
    /// surface's hint goes with it is the caller's question: another control
    /// may still be alive, and destroying one must not clear the other's.
    ///
    /// Dead entries are pruned without matching against `surface` when
    /// `surface` itself is dead, so a control outliving its destroyed surface
    /// cannot remove a newer live surface that recycled the same object id.
    fn unbind(&mut self, surface: &WlSurface) {
        self.bound.retain(smithay::utils::IsAlive::alive);
        if !smithay::utils::IsAlive::alive(surface) {
            return;
        }
        self.bound.retain(|other| other != surface);
    }
}

/// What a control object knows: the surface it speaks for.
#[derive(Debug)]
pub struct ControlData {
    pub surface: WlSurface,
}

#[derive(Debug, Default)]
struct TearingHookRegistered;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TearingCachedState {
    wants: bool,
}

impl Cacheable for TearingCachedState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        *self
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

fn ensure_tearing_commit_hook<D>(surface: &WlSurface)
where
    D: TearingControlHandler + 'static,
{
    let register = with_states(surface, |states| {
        states
            .data_map
            .insert_if_missing_threadsafe(TearingHookRegistered::default)
    });
    if register {
        add_post_commit_hook::<D, _>(surface, |state, _, surface| {
            let wants = with_states(surface, |states| {
                states
                    .cached_state
                    .get::<TearingCachedState>()
                    .current()
                    .wants
            });
            state.tearing_control_state().set(surface, wants);
        });
    }
}

fn set_pending_tearing_hint(surface: &WlSurface, wants: bool) {
    with_states(surface, |states| {
        states
            .cached_state
            .get::<TearingCachedState>()
            .pending()
            .wants = wants;
    });
}

impl<D> GlobalDispatch<WpTearingControlManagerV1, (), D> for TearingControlState
where
    D: GlobalDispatch<WpTearingControlManagerV1, ()>
        + Dispatch<WpTearingControlManagerV1, ()>
        + Dispatch<WpTearingControlV1, ControlData>
        + TearingControlHandler
        + 'static,
{
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WpTearingControlManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }
}

/// What the compositor has to offer for the hint to reach anything.
pub trait TearingControlHandler {
    fn tearing_control_state(&mut self) -> &mut TearingControlState;
}

impl<D> Dispatch<WpTearingControlManagerV1, (), D> for TearingControlState
where
    D: Dispatch<WpTearingControlManagerV1, ()>
        + Dispatch<WpTearingControlV1, ControlData>
        + TearingControlHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        manager: &WpTearingControlManagerV1,
        request: wp_tearing_control_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        let wp_tearing_control_manager_v1::Request::GetTearingControl { id, surface } = request
        else {
            return;
        };

        // One per surface, whatever the hint on it. The protocol's own words
        // are "if the given wl_surface already has a wp_tearing_control_v1
        // object associated" — existence, not an async hint, which is why
        // this checks the bound set rather than `wants_tearing`: a surface
        // whose control never set a hint, or set a whole-frame one, used to
        // accept a second object without a word.
        if state.tearing_control_state().bound(&surface) {
            manager.post_error(
                wp_tearing_control_manager_v1::Error::TearingControlExists,
                "this surface already has a tearing control",
            );
            return;
        }
        state.tearing_control_state().bind(&surface);
        ensure_tearing_commit_hook::<D>(&surface);

        data_init.init(id, ControlData { surface });
    }
}

impl<D> Dispatch<WpTearingControlV1, ControlData, D> for TearingControlState
where
    D: Dispatch<WpTearingControlV1, ControlData> + TearingControlHandler + 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _control: &WpTearingControlV1,
        request: wp_tearing_control_v1::Request,
        data: &ControlData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        let wp_tearing_control_v1::Request::SetPresentationHint { hint } = request else {
            return;
        };
        let Ok(hint) = hint.into_result() else {
            return;
        };

        // Double-buffered per wp-tearing-control-v1: stage the hint on the
        // surface until the client commits it. Skip dead surfaces so
        // `with_states` never reaches removed private surface state.
        if !smithay::utils::IsAlive::alive(&data.surface) {
            return;
        }
        let wants = hint == PresentationHint::Async;
        set_pending_tearing_hint(&data.surface, wants);
    }

    fn destroyed(
        state: &mut D,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _control: &WpTearingControlV1,
        data: &ControlData,
    ) {
        let tearing = state.tearing_control_state();
        tearing.unbind(&data.surface);
        // Back to whole frames — staged as double-buffered state if the surface
        // is still alive, or pruned right away once the surface is gone.
        if !tearing.bound(&data.surface) {
            if smithay::utils::IsAlive::alive(&data.surface) {
                set_pending_tearing_hint(&data.surface, false);
            } else {
                tearing.set(&data.surface, false);
            }
        }
        // Either way the record of this object is gone, and when the surface
        // itself dies its remaining controls are destroyed through here too,
        // which is what takes the hint with them.
    }
}

/// Wire the dispatch into a compositor state.
#[macro_export]
macro_rules! delegate_tearing_control {
    ($ty:ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            smithay::reexports::wayland_protocols::wp::tearing_control::v1::server::wp_tearing_control_manager_v1::WpTearingControlManagerV1: ()
        ] => $crate::tearing::TearingControlState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols::wp::tearing_control::v1::server::wp_tearing_control_manager_v1::WpTearingControlManagerV1: ()
        ] => $crate::tearing::TearingControlState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols::wp::tearing_control::v1::server::wp_tearing_control_v1::WpTearingControlV1: $crate::tearing::ControlData
        ] => $crate::tearing::TearingControlState);
    };
}

#[cfg(test)]
mod live_surface_lookups {
    /// Every lookup in `TearingControlState` must filter its entries on
    /// `IsAlive`.
    ///
    /// A control object outlives the surface it speaks for, and Wayland
    /// recycles object ids: the record of a destroyed surface compares equal
    /// to the next surface its client makes from the same id, so an unfiltered
    /// lookup hands that surface a tearing hint it never asked for, refuses it
    /// a legitimate control object, or pins `any_wants_tearing` true for the
    /// rest of the session. `WlSurface` cannot be built in a unit test — a
    /// live one needs a client connection — so the invariant is checked
    /// against the source the lookups are written in, as the lock-surface
    /// walks are in `state/frame_barriers.rs`.
    #[test]
    fn every_tearing_lookup_keeps_the_live_surfaces() {
        let source = include_str!("tearing.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        for needle in [
            "pub fn wants_tearing",
            "pub fn any_wants_tearing",
            "fn bound",
            "fn set",
            "fn bind",
            "fn unbind",
        ] {
            let start = source
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} is in the source"));
            let rest = &source[start..];
            let end = rest.find("\n    }").map(|at| at + 6).unwrap_or(rest.len());
            let body = &rest[..end];
            assert!(
                body.contains("IsAlive::alive"),
                "{needle} does not keep only the live surfaces"
            );
        }
    }
}
