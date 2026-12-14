// SPDX-License-Identifier: GPL-3.0-or-later
//
// DRM leasing protocol handler: wp-drm-lease-v1.

use crate::state::ViewportState;

/// The nodes an empty drm-lease fallback state may be built from, in the
/// order they should be tried.
///
/// The registered cards come first, the ones still online ahead of the ones
/// that are not: an online card is one whose node the kernel still has, while
/// an offline entry is a GPU the kernel has already unregistered and whose
/// node `open` will fail on. The node the request itself names is last —
/// that is the node the request has just told us is gone.
///
/// Generic in the node so the order can be tested on labels: `DrmNode`
/// validates a device number against `/sys/dev` and cannot be made up in a
/// unit test.
fn lease_fallback_candidates<T>(requesting: T, devices: impl Iterator<Item = (T, bool)>) -> Vec<T> {
    let mut online = Vec::new();
    let mut offline = Vec::new();
    for (node, is_online) in devices {
        if is_online {
            online.push(node);
        } else {
            offline.push(node);
        }
    }
    online.append(&mut offline);
    online.push(requesting);
    online
}

impl ViewportState {
    /// Build, once, the empty [`smithay::wayland::drm_lease::DrmLeaseState`]
    /// that answers a request whose card is gone — and keep it.
    ///
    /// [`smithay::wayland::drm_lease::DrmLeaseState::new_with_filter`] can
    /// only make a state from a node that still opens, and the request that
    /// needs the answer is the one whose node has stopped opening, so the
    /// state has to exist *before* the request arrives. Every candidate is
    /// tried in turn until one opens (see [`lease_fallback_candidates`]); the
    /// filter matches no client, so the state built is hidden from binds and
    /// offers nothing to lease — it must not look like a second device.
    ///
    /// Kept for the life of the session once built. A lease global cannot be
    /// withdrawn (`DrmLeaseState::drop` never removes one), so requests for a
    /// dead node keep arriving for as long as the client that bound its
    /// global stays connected, and there may be no node left to build a
    /// second answer from when they do.
    fn ensure_lease_fallback(&mut self, node: smithay::backend::drm::DrmNode) {
        // Prefer the empty state that exists to building a new one — and
        // never from a node that has already failed to open.
        if self.lease_fallback.is_some() {
            return;
        }
        // Captured before the loop: the loop borrows `self` to store what it
        // builds.
        let candidates = lease_fallback_candidates(
            node,
            self.udev
                .as_ref()
                .into_iter()
                .flat_map(|udev| udev.devices.iter())
                .map(|device| (device.node, device.online)),
        );
        for card in candidates {
            if let Ok(state) = smithay::wayland::drm_lease::DrmLeaseState::new_with_filter::<
                ViewportState,
                _,
            >(&self.display_handle, &card, |_| false)
            {
                self.lease_fallback = Some(Box::new(state));
                return;
            }
        }
    }
}

/// Handing a connector to a client whole, with `wp-drm-lease-v1`.
///
/// The client is a VR runtime: it knows the headset's timing and its lens
/// distortion, and the compositor knows neither, so the honest thing is to
/// stop pretending it is a monitor and lease it the hardware. A lease is a
/// connector, a CRTC to drive it, and that CRTC's primary plane; dropping the
/// `DrmLease` revokes it, which is why they are held for as long as the client
/// keeps them.
///
/// Untested against a headset — there is not one here. The connectors offered
/// are those marked `non-desktop`, and on a machine with none of those this
/// advertises a global with nothing in it, which is the correct description of
/// a machine with nothing to lease.
impl smithay::wayland::drm_lease::DrmLeaseHandler for ViewportState {
    fn drm_lease_state(
        &mut self,
        node: smithay::backend::drm::DrmNode,
    ) -> &mut smithay::wayland::drm_lease::DrmLeaseState {
        // The empty answer, built before anything needs it and kept for the
        // rest of the session. `DrmLeaseState::new_with_filter` can only make
        // a state from a node that still opens, and the request that will
        // need the fallback is the one whose node has stopped opening — so
        // this runs on every call, the ones answered by a registered card
        // below included, and arms the fallback while a card is still there
        // to arm it from.
        self.ensure_lease_fallback(node);

        // Which kept state answers is decided before any borrow is taken,
        // because the borrow that answers has to be taken exactly once: a
        // request for a registered card's node is answered by that card's own
        // state — matched on the node rather than answered with the
        // primary's, since handing back the wrong card's state would offer a
        // client connectors that are not on the device it is about to open.
        // By `dev_id` rather than by equality, because the node the protocol
        // carries is the one the global was made with and the one stored is
        // the card as udev named it — the same device, and not necessarily
        // the same `DrmNode` value. A card that is gone keeps its own state
        // (`recovery::on_gpu_removed` keeps it on purpose), so a request that
        // outlives its card still resolves here; only a node whose slot was
        // replaced while a client held its global does not.
        //
        // Beyond that the empty fallback built above answers, and only with
        // no fallback at all does some other card's state stand in — a wrong
        // card is the last resort, not an answer of equal standing.
        let (by_node, any_card) = match self.udev.as_ref() {
            Some(udev) => (
                udev.devices.iter().position(|device| {
                    device.node.dev_id() == node.dev_id() && device.lease_state.is_some()
                }),
                udev.devices
                    .iter()
                    .position(|device| device.lease_state.is_some()),
            ),
            None => (None, None),
        };
        let any_card = if self.lease_fallback.is_some() {
            None
        } else {
            any_card
        };
        if let Some(index) = by_node.or(any_card) {
            if let Some(lease_state) = self
                .udev
                .as_mut()
                .and_then(|udev| udev.devices[index].lease_state.as_mut())
            {
                return lease_state;
            }
        }

        // The device that owned this node has gone (GPU unplugged, session
        // ending) while clients still hold objects of its global: dropping
        // the state did not withdraw the global, so requests for it keep
        // arriving. Aborting here would let one of them take down the whole
        // session. An empty state answers instead — nothing in it to lease,
        // and a submit falls through to `lease_request`, which refuses what
        // it cannot hand out. That empty state is the one built and kept
        // above: an existing one, returned rather than a fresh one built
        // from the node this request has just reported missing.
        //
        // The invariant that keeps the expect below from ever firing. A
        // `wp_drm_lease_device_v1` global only exists where a
        // `DrmLeaseState::new_with_filter` succeeded once — that call is what
        // makes one — and every state such a call returns is kept: one per
        // card in `Device::lease_state` (which `recovery::on_gpu_removed`
        // keeps on purpose, so a request that outlives its card still
        // resolves by `dev_id` above), and one for the whole session in
        // `lease_fallback`, which `ensure_lease_fallback` fills from the
        // first node that opens and nothing clears. A slot that is replaced
        // loses its state only to the one `install_device` builds for the
        // card that took its place, from the node it has just opened. So
        // every state that can answer is above; reaching here would take
        // every node on the machine failing to open and every card losing its
        // state at once, which no request can arrange. Smithay's handler
        // trait leaves no way to refuse a request — only to hand over a
        // state — so this documents the invariant rather than replacing it
        // with a fallible one.
        self.lease_fallback.as_mut().expect(
            "a lease state exists for every registered card, and a node with none has no global",
        )
    }

    fn lease_request(
        &mut self,
        node: smithay::backend::drm::DrmNode,
        request: smithay::wayland::drm_lease::DrmLeaseRequest,
    ) -> Result<
        smithay::wayland::drm_lease::DrmLeaseBuilder,
        smithay::wayland::drm_lease::LeaseRejected,
    > {
        use smithay::reexports::drm::control::Device as _;
        use smithay::wayland::drm_lease::{DrmLeaseBuilder, LeaseRejected};

        let Some(udev) = self.udev.as_mut() else {
            return Err(LeaseRejected::default());
        };
        // The card the request came in on, not the primary. Every handle below
        // — the connector, the CRTC it is given, that CRTC's plane — is issued
        // by one DRM device and means nothing on another, and the fd the lease
        // carries is that device's. Answering from the primary for a headset
        // wired to the discrete card builds a lease out of the wrong card's
        // resources, and the numbers collide readily enough that it would not
        // even fail cleanly: CRTC handles are small integers handed out per
        // device, so the "free" CRTC found on the primary is very likely a
        // real CRTC there, and it might be scanning out the desktop.
        let Some(index) = udev
            .devices
            .iter()
            .position(|device| device.online && device.node.dev_id() == node.dev_id())
        else {
            tracing::warn!("a lease was asked for on {node:?}, which is not a card we drive");
            return Err(LeaseRejected::default());
        };

        // A CRTC that is not already driving one of this compositor's outputs,
        // and is legal for the connector asking. Handing over a CRTC that is
        // scanning out the desktop would take the desktop with it.
        //
        // This card's CRTCs only, for the reason above: taking every device's
        // handles and comparing them by value reserves whichever unrelated
        // CRTC happens to share a number on this one. The same scoping
        // `scan_device` applies to its own CRTC search.
        //
        // The CRTCs a client already holds under a lease on this card are
        // excluded too. The kernel would refuse to hand one out twice —
        // `claim_plane` cannot take a plane the lease owns — but the request
        // would then be built and rejected at `build()` time with nothing said
        // about why, instead of a CRTC being chosen that actually is free. The
        // handles a lease holds are the card's own, the same numbers a fresh
        // request on this card is offered, so the exclusion is per handle on
        // this device like everything else here.
        let mut taken = unavailable_crtcs(
            udev.ids()
                .into_iter()
                .filter(|id| id.device == index)
                .map(|id| id.crtc),
            udev.leases_on(node)
                .flat_map(|lease| lease.crtcs().copied()),
        );
        let device = udev.devices[index].manager.device();
        let mut builder = DrmLeaseBuilder::new(device);
        let Ok(resources) = device.resource_handles() else {
            return Err(LeaseRejected::default());
        };

        for connector in request.connectors {
            let Ok(info) = device.get_connector(connector, false) else {
                return Err(LeaseRejected::default());
            };
            let candidates = info
                .encoders()
                .iter()
                .filter_map(|handle| device.get_encoder(*handle).ok())
                .flat_map(|encoder| resources.filter_crtcs(encoder.possible_crtcs()));
            // The claim is what stops the compositor's own allocator taking
            // the plane back while the client has it. Keep trying candidate
            // CRTCs (and primary planes) when an earlier CRTC's primary plane
            // is already held by another active lease, and mark the chosen CRTC
            // taken so multi-connector leases receive distinct CRTCs.
            let Some((crtc, plane, claim)) = claim_lease_crtc(candidates, &mut taken, |crtc| {
                let planes = device.planes(&crtc).ok()?;
                planes.primary.iter().find_map(|plane| {
                    device
                        .claim_plane(plane.handle, crtc)
                        .map(|claim| (plane.handle, claim))
                })
            }) else {
                tracing::warn!(
                    "a lease was asked for with no free crtc and primary plane to drive it"
                );
                return Err(LeaseRejected::default());
            };

            builder.add_connector(connector);
            builder.add_crtc(crtc);
            builder.add_plane(plane, claim);
        }

        Ok(builder)
    }

    fn new_active_lease(
        &mut self,
        node: smithay::backend::drm::DrmNode,
        lease: smithay::wayland::drm_lease::DrmLease,
    ) {
        // Kept with the card that issued it: the id is only unique on that
        // card, and the client's lease has to outlive the request that made it,
        // so this is the one reference that keeps it alive (dropping it revokes
        // it). See [`crate::udev::ActiveLease`].
        tracing::info!("a drm lease is active on {node:?}: {}", lease.id());
        if let Some(udev) = self.udev.as_mut() {
            udev.leases.push(crate::udev::ActiveLease { node, lease });
        }
    }

    fn lease_destroyed(&mut self, node: smithay::backend::drm::DrmNode, lease_id: u32) {
        tracing::info!("a drm lease ended on {node:?}: {lease_id}");
        if let Some(udev) = self.udev.as_mut() {
            // Both halves of the identity, because the id is only unique on the
            // card that issued it: the kernel numbers lease ids per device, so
            // two cards driving a headset each have a lease called 1 and
            // matching on the id alone ended (and so revoked) the other card's
            // lease, leaving that client with a revoked fd and no hardware.
            let dev = node.dev_id();
            udev.leases.retain(|entry| {
                !lease_ended_by(dev, lease_id, entry.node.dev_id(), entry.lease.id())
            });
        }
    }
}

/// Whether a `lease_destroyed` callback — which names a lease by id and the
/// card that issued it — is about the lease a stored entry holds.
///
/// Both halves, because the kernel numbers lease ids per device: two cards
/// driving a headset each have a lease called 1, and matching on the id alone
/// ends the other card's lease instead of this one. The device numbers are
/// compared rather than the nodes because the node the protocol carries is the
/// one the global was made with, which is the same device and not necessarily
/// the same `DrmNode` value — see the `dev_id` match in `drm_lease_state`.
///
/// Scalar arguments so the rule can be tested: a `DrmLease` needs a real DRM
/// device to make one, and so does a `DrmNode`.
fn lease_ended_by(node: u64, lease_id: u32, issued_dev: u64, issued_id: u32) -> bool {
    node == issued_dev && lease_id == issued_id
}

/// The CRTCs a lease request may not be given: the ones this compositor is
/// already scanning out, and the ones a client already holds under a lease on
/// the same card.
///
/// Both are unavailable for the same reason — somebody else is driving that
/// CRTC — but only the first is visible to the scan that keeps `devices`
/// up to date. A leased CRTC has no surface here: it was handed over whole,
/// and the compositor stopped touching it. Left out of the set, a second
/// request on the same card would pick it and be refused at `create_lease`
/// time instead of from the free CRTCs that remained.
///
/// Generic in the handle so the rule can be tested: `crtc::Handle` needs a
/// DRM device to make one.
fn unavailable_crtcs<C: Copy + Eq + std::hash::Hash>(
    scanning: impl IntoIterator<Item = C>,
    leased: impl IntoIterator<Item = C>,
) -> std::collections::HashSet<C> {
    scanning.into_iter().chain(leased).collect()
}

/// Pick the first candidate CRTC not in `taken` that has a claimable primary
/// plane, recording the chosen CRTC in `taken` so subsequent connectors in the
/// same lease request receive distinct CRTCs.
fn claim_lease_crtc<C, P, L, F>(
    candidates: impl IntoIterator<Item = C>,
    taken: &mut std::collections::HashSet<C>,
    mut try_claim: F,
) -> Option<(C, P, L)>
where
    C: Copy + Eq + std::hash::Hash,
    F: FnMut(C) -> Option<(P, L)>,
{
    for crtc in candidates {
        if taken.contains(&crtc) {
            continue;
        }
        if let Some((plane, claim)) = try_claim(crtc) {
            taken.insert(crtc);
            return Some((crtc, plane, claim));
        }
    }
    None
}

#[cfg(test)]
mod lease_fallback_tests {
    use super::*;

    /// The cards that are still online are tried before the ones the kernel
    /// has already unregistered — those are the opens most likely to fail —
    /// and the node the request names is tried last: it is the one the request
    /// has just reported gone. Stands in for the nodes, which `DrmNode`
    /// refuses to make up; see the helper.
    #[test]
    fn the_fallback_prefers_the_cards_that_are_still_there() {
        assert_eq!(
            lease_fallback_candidates(
                "requesting",
                [("offline", false), ("online", true)].into_iter()
            ),
            vec!["online", "offline", "requesting"]
        );
    }

    /// Nothing registered still leaves the request's own node to try, and
    /// several dead cards are all tried rather than giving up after the first
    /// failure.
    #[test]
    fn every_candidate_is_tried_before_the_requests_own_node() {
        assert_eq!(
            lease_fallback_candidates("requesting", std::iter::empty()),
            vec!["requesting"]
        );
        assert_eq!(
            lease_fallback_candidates("requesting", [("one", false), ("two", false)].into_iter()),
            vec!["one", "two", "requesting"]
        );
    }

    #[test]
    fn lease_crtc_claiming_skips_busy_crtcs_and_separates_multi_connector_claims() {
        let mut taken = std::collections::HashSet::from([0u32]);
        // CRTC 0 is used by a desktop output, CRTC 1 has no claimable primary
        // plane (e.g. already leased or empty primary plane list), CRTC 2 and 3
        // are free.
        let try_claim = |crtc: u32| -> Option<(u32, &'static str)> {
            match crtc {
                1 => None,
                2 => Some((20, "claim-2")),
                3 => Some((30, "claim-3")),
                _ => None,
            }
        };

        let first = claim_lease_crtc([0, 1, 2, 3], &mut taken, try_claim);
        assert_eq!(first, Some((2, 20, "claim-2")));

        // A second connector in the same lease request must not re-pick CRTC 2.
        let second = claim_lease_crtc([0, 1, 2, 3], &mut taken, try_claim);
        assert_eq!(second, Some((3, 30, "claim-3")));

        // No free CRTCs remain.
        let third = claim_lease_crtc([0, 1, 2, 3], &mut taken, try_claim);
        assert_eq!(third, None);
    }

    /// A CRTC a client already drives under a lease has no surface here — the
    /// compositor stopped touching it when it was handed over — so the scan
    /// that collects the desktop's CRTCs does not see it. A second request on
    /// the same card has to be told to leave it alone anyway, or it picks the
    /// leased CRTC and the whole `create_lease` fails instead of using a free
    /// one.
    #[test]
    fn a_crtc_already_leased_is_not_offered_to_another_request() {
        let mut taken = unavailable_crtcs([0u32, 1], [2u32]);
        assert_eq!(
            taken,
            std::collections::HashSet::from([0, 1, 2]),
            "the leased CRTC must be in the unavailable set, not only the scanning ones"
        );

        let claim = |crtc: u32| Some((crtc, ()));
        assert_eq!(
            claim_lease_crtc([0u32, 1, 2, 3], &mut taken, claim),
            Some((3u32, 3u32, ())),
            "a leased CRTC must be skipped like one that is scanning out"
        );
    }

    /// A lease id is unique only on the card that issued it — the kernel
    /// numbers them per device — so a callback ending lease 1 on the second GPU
    /// must leave lease 1 on the first alone. Matching on the id alone dropped
    /// the other card's `DrmLease`, which revokes it: that client lost its
    /// hardware to a teardown on a GPU it never touched.
    #[test]
    fn a_lease_ends_only_on_the_card_that_issued_it() {
        assert!(lease_ended_by(1, 7, 1, 7), "the same lease on its own card");
        assert!(
            !lease_ended_by(2, 7, 1, 7),
            "the same id on another card is a different lease"
        );
        assert!(
            !lease_ended_by(1, 8, 1, 7),
            "another lease on the same card is a different lease"
        );
    }
}
