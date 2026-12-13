// SPDX-License-Identifier: GPL-3.0-or-later
//
// GPU buffer import and explicit synchronization handlers: linux-dmabuf and
// linux-drm-syncobj.
//
// What a client is allowed to allocate is a table, and the table is built here
// rather than at each call site: every input to it is a capability list — the
// renderer's importable format/modifier pairs, and one output's plane formats —
// and none of those needs a GPU, a DRM device or a client to answer with. See
// [`Table`].

use smithay::backend::allocator::Format;

use crate::state::ViewportState;

impl smithay::wayland::drm_syncobj::DrmSyncobjHandler for ViewportState {
    fn drm_syncobj_state(&mut self) -> Option<&mut smithay::wayland::drm_syncobj::DrmSyncobjState> {
        self.syncobj_state.as_mut()
    }
}

/// What one linux-dmabuf feedback advertisement says, before it becomes
/// protocol data.
///
/// Two questions a client asks of it, and the two that are pinned by the tests
/// at the bottom of this file: which device to allocate on and which formats
/// that device takes (the main tranche), and — where the display offered one —
/// which of those could also reach a plane directly (the `Scanout` tranche).
///
/// The format list is a list of pairs, not of fourccs. A renderer that samples
/// `Argb8888` says nothing about a tiled `Argb8888`; the pair is the unit the
/// protocol names and the unit the renderer answers in, so it is the unit the
/// table holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Table {
    /// The render node a client is told to allocate against.
    ///
    /// The render node and not the card: the compositor may open the card, a
    /// client cannot open it at all, and a client told to allocate on a device
    /// it is not allowed to touch fails with its own driver's error.
    main_device: u64,

    /// The main tranche: every pair the renderer can sample.
    formats: Vec<Format>,

    /// Preference tranches, at most one per device.
    scanout: Vec<Scanout>,
}

/// One `Scanout` preference tranche.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Scanout {
    /// The device whose plane accepts these formats — the card the output is
    /// wired to, which is not necessarily the one allocating the buffer.
    device: u64,

    /// The pairs, already filtered to what the renderer can also sample.
    formats: Vec<Format>,
}

impl Table {
    /// The table for a device with no per-output answer.
    ///
    /// This is the `linux-dmabuf` global's default feedback and the fallback
    /// for an output whose plane list could not be read: the render node, and
    /// everything its renderer can sample. No `Scanout` tranche, because a
    /// claim that a buffer could go straight to a plane belongs with one
    /// output's plane formats, and there are none here to make it from.
    ///
    /// `None` when the renderer samples nothing. A main tranche with no format
    /// in it tells the client about no device and no format, which is a global
    /// that says nothing — worse than no global, because a client binds it and
    /// then finds out at its first frame.
    pub(crate) fn for_device(main_device: u64, renderable: &[Format]) -> Option<Table> {
        let formats = unique(renderable.iter().copied());
        if formats.is_empty() {
            return None;
        }
        Some(Table {
            main_device,
            formats,
            scanout: Vec::new(),
        })
    }

    /// The table for one output: the device table, plus what its plane takes.
    ///
    /// `renderable` is the renderer's list and `plane` the display's, in the
    /// display's own preference order.
    pub(crate) fn for_output(
        main_device: u64,
        renderable: &[Format],
        plane_device: u64,
        plane: &[Format],
    ) -> Option<Table> {
        let mut table = Table::for_device(main_device, renderable)?;
        table.add_scanout(plane_device, renderable, plane);
        Some(table)
    }

    /// Offer this device's plane formats as a `Scanout` tranche, once.
    ///
    /// Pairs the renderer cannot sample are dropped. The protocol is allowed to
    /// name them — the plane takes them — but the compositor then has to
    /// composite anything that overlaps the surface, and a buffer it cannot
    /// sample has nowhere to go: a notification appearing over a fullscreen
    /// window would take the window away. Advertising it trades a rare
    /// zero-copy frame for exactly that.
    ///
    /// A second offer for a device that already has a tranche adds nothing.
    /// Two tranches with the same target device and flags are one tranche the
    /// protocol forbids splitting, and the duplicate pairs in them are a
    /// protocol error on top of that; the first offer is the one the display
    /// itself made, in its own order, so it is kept.
    fn add_scanout(&mut self, plane_device: u64, renderable: &[Format], plane: &[Format]) {
        if self
            .scanout
            .iter()
            .any(|tranche| tranche.device == plane_device)
        {
            return;
        }
        let formats = unique(
            plane
                .iter()
                .copied()
                .filter(|format| renderable.contains(format)),
        );
        if formats.is_empty() {
            return;
        }
        self.scanout.push(Scanout {
            device: plane_device,
            formats,
        });
    }

    /// The feedback the protocol sends.
    pub(crate) fn build(self) -> Result<smithay::wayland::dmabuf::DmabufFeedback, std::io::Error> {
        use smithay::reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags;

        let builder =
            smithay::wayland::dmabuf::DmabufFeedbackBuilder::new(self.main_device, self.formats);
        let builder = self.scanout.into_iter().fold(builder, |builder, tranche| {
            builder.add_preference_tranche(
                tranche.device,
                TrancheFlags::Scanout,
                tranche.formats,
                // Every protocol version: a tranche is useful to anything that
                // understands feedback at all.
                0..=u32::MAX,
            )
        });
        builder.build()
    }
}

/// The items, in the order they first appear, with later repeats dropped.
///
/// Order is preference — a format list is consumed in the order it is given, and
/// the renderer's own order is the one that knows which pair its driver does
/// best — so this cannot be a set. The lists are hundreds of entries at most.
fn unique(formats: impl IntoIterator<Item = Format>) -> Vec<Format> {
    let mut kept: Vec<Format> = Vec::new();
    for format in formats {
        if !kept.contains(&format) {
            kept.push(format);
        }
    }
    kept
}

/// linux-dmabuf: how a client that renders on the GPU hands over its frames.
///
/// Without the global there is no way to present a GPU buffer at all. A Vulkan
/// client does not fall back to shared memory — its WSI has nothing to attach
/// to, and rio dies inside
/// vkGetPhysicalDeviceSurfaceCapabilitiesKHR with ERROR_SURFACE_LOST_KHR
/// rather than saying what is missing. Every hardware-accelerated client is in
/// the same position, so this is not one application's requirement.
impl smithay::wayland::dmabuf::DmabufHandler for ViewportState {
    fn dmabuf_state(&mut self) -> &mut smithay::wayland::dmabuf::DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &smithay::wayland::dmabuf::DmabufGlobal,
        dmabuf: smithay::backend::allocator::dmabuf::Dmabuf,
        notifier: smithay::wayland::dmabuf::ImportNotifier,
    ) {
        use smithay::backend::allocator::Buffer as _;
        use smithay::backend::renderer::ImportDma as _;

        // Every card on the seat, not only the primary.
        //
        // Imported now rather than at first use, because the answer the client
        // is waiting for is whether this buffer is usable at all — and a
        // failure discovered mid-frame has nowhere to go.
        //
        // Asking only the primary was right while there was one card and wrong
        // the moment there are two, in the direction that kills clients: a
        // window on the second card's monitor is told by its per-surface
        // feedback to allocate for the second card, and the buffer that comes
        // back is then handed to the *first* card's renderer to be judged. A
        // modifier the discrete card understands and the display controller
        // does not is ordinary, so the import fails, `notifier.failed()` posts
        // a protocol error, and the client is disconnected for having done
        // exactly what the compositor asked of it.
        //
        // Offline cards are skipped rather than counted as refusals. A card
        // being reopened after a reset would otherwise turn every buffer into
        // a "split" and fill the log describing a condition that lasts a
        // second — see [`crate::recovery`].
        let reach = self.udev.as_mut().map(|udev| {
            let mut asked: Vec<(usize, bool)> = Vec::new();
            for index in 0..udev.devices.len() {
                if !udev.devices[index].online {
                    continue;
                }
                let ok = crate::with_gpu!(&mut udev.devices[index].renderer, |renderer| {
                    renderer.import_dmabuf(&dmabuf, None).is_ok()
                });
                asked.push((index, ok));
            }
            crate::multigpu::Reach::of(asked)
        });

        // A buffer some cards take and others refuse is usable — the client
        // keeps it and every screen on a card that took it shows it. The
        // screens on the cards that refused it get a copy (`cross_gpu`),
        // which costs a blit per buffer and is worth a word in the log: it
        // is the symptom of a client ignoring its per-surface feedback, and
        // the copy is the mitigation, not the fix. Said once per format,
        // modifier and card; see `Reported` for why not once per frame.
        if let Some(reach) = reach.as_ref().filter(|reach| reach.split()) {
            let format = dmabuf.format();
            let code = format.code as u32;
            let modifier: u64 = format.modifier.into();
            let first = reach
                .refused_by
                .iter()
                .filter(|device| {
                    self.udev.as_mut().is_some_and(|udev| {
                        udev.cross_gpu_reported.first_time(code, modifier, **device)
                    })
                })
                .count()
                > 0;
            if first {
                tracing::warn!(
                    "a client buffer ({:?}, modifier {modifier:#x}) imports on gpu {:?} and \
                     not on gpu {:?}; the screens on the cards that refused it will show a \
                     copy, which costs a blit per buffer. Set cross_gpu = \"portable\" to \
                     advertise only what every card can read — see docs/configuration.md.",
                    format.code,
                    reach.taken_by,
                    reach.refused_by,
                );
            }
        }

        match reach {
            // No backend with cards at all: the nested and headless paths,
            // where there is nothing to judge the buffer against and refusing
            // it would be inventing a failure.
            None => {
                let _ = notifier.successful::<ViewportState>();
            }
            Some(reach) if reach.usable() => {
                let _ = notifier.successful::<ViewportState>();
            }
            // Nothing answered because nothing is online — every card is
            // mid-recovery. The client is not at fault and its buffer may well
            // be fine, so it is accepted; the import is tried again per frame
            // by the render pass, which is where a genuinely bad buffer then
            // shows up as a surface that does not draw.
            Some(reach) if reach.refused_by.is_empty() => {
                let _ = notifier.successful::<ViewportState>();
            }
            Some(_) => notifier.failed(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::allocator::{Fourcc, Modifier};

    /// A tiled modifier no renderer in these tests admits, and a different one
    /// from `Linear` — which is the whole point: the table compares pairs.
    fn tiled() -> Modifier {
        Modifier::from(0x0100_0000_0000_0002u64)
    }

    fn linear(code: Fourcc) -> Format {
        Format {
            code,
            modifier: Modifier::Linear,
        }
    }

    fn tiled_pair(code: Fourcc) -> Format {
        Format {
            code,
            modifier: tiled(),
        }
    }

    #[test]
    fn the_main_tranche_is_exactly_what_the_renderer_samples() {
        // The advertisement's whole job. A pair the renderer cannot sample is a
        // buffer that fails at import, after the client allocated it against
        // this very table and after `dmabuf_imported` posted a protocol error
        // at it.
        let renderable = [
            linear(Fourcc::Argb8888),
            linear(Fourcc::Xrgb8888),
            tiled_pair(Fourcc::Abgr2101010),
        ];
        let table = Table::for_device(7, &renderable).expect("three pairs");

        assert_eq!(table.main_device, 7);
        assert_eq!(table.formats, renderable);
        // Nothing claimed about scanout without a plane to claim it from.
        assert!(table.scanout.is_empty());
    }

    #[test]
    fn a_renderer_that_samples_nothing_gets_no_table() {
        // A global whose main tranche is empty names no device and no format:
        // a client binds it and finds out at its first frame. Better not to
        // advertise than to advertise nothing.
        assert!(Table::for_device(7, &[]).is_none());
        assert!(Table::for_output(7, &[], 3, &[linear(Fourcc::Argb8888)]).is_none());
    }

    #[test]
    fn a_modifier_the_renderer_cannot_sample_is_not_advertised() {
        // The plane takes a tiled ARGB8888 and a linear one. Both are
        // ARGB8888; only one is a pair this renderer can sample.
        let renderable = [linear(Fourcc::Argb8888)];
        let plane = [
            tiled_pair(Fourcc::Argb8888),
            linear(Fourcc::Argb8888),
            // A fourcc the renderer does not have at all, for the same reason.
            linear(Fourcc::Xrgb8888),
        ];

        let table = Table::for_output(7, &renderable, 3, &plane).expect("a table");

        assert_eq!(table.scanout.len(), 1);
        assert_eq!(table.scanout[0].device, 3);
        assert_eq!(table.scanout[0].formats, [linear(Fourcc::Argb8888)]);
    }

    #[test]
    fn an_output_that_shares_nothing_with_the_renderer_gets_no_scanout_tranche() {
        // The scanout tranche is a hint, and one with nothing in it is not
        // built at all rather than built empty.
        let table = Table::for_output(
            7,
            &[linear(Fourcc::Argb8888)],
            3,
            &[tiled_pair(Fourcc::Argb8888)],
        )
        .expect("the main tranche is still there");

        assert!(table.scanout.is_empty());
        assert_eq!(table.formats, [linear(Fourcc::Argb8888)]);
    }

    #[test]
    fn a_device_without_per_output_feedback_is_still_told_what_to_allocate() {
        // The global's default feedback, and the fallback for an output whose
        // plane list could not be read. It has to stand on its own.
        let renderable = [linear(Fourcc::Argb8888), linear(Fourcc::Xrgb8888)];
        let device = Table::for_device(7, &renderable).expect("a table");

        assert_eq!(device.main_device, 7);
        assert!(!device.formats.is_empty());
        assert!(device.scanout.is_empty());

        // An output that offers nothing is that same table, not a broken one —
        // which is what the per-output path falls back to.
        assert_eq!(Table::for_output(7, &renderable, 3, &[]), Some(device));
    }

    #[test]
    fn the_same_format_offered_twice_adds_one_tranche() {
        // Duplicate pairs are a protocol error, and a tranche that repeats one
        // is the same tranche twice over.
        let renderable = [linear(Fourcc::Argb8888), linear(Fourcc::Xrgb8888)];
        let plane = [
            linear(Fourcc::Argb8888),
            linear(Fourcc::Argb8888),
            linear(Fourcc::Xrgb8888),
        ];

        let table = Table::for_output(7, &renderable, 3, &plane).expect("a table");

        assert_eq!(table.scanout.len(), 1);
        // The display's order, without the repeat.
        assert_eq!(
            table.scanout[0].formats,
            [linear(Fourcc::Argb8888), linear(Fourcc::Xrgb8888)]
        );

        // And the main tranche deduplicates the same way.
        let doubled = Table::for_device(7, &[linear(Fourcc::Argb8888), linear(Fourcc::Argb8888)])
            .expect("a table");
        assert_eq!(doubled.formats, [linear(Fourcc::Argb8888)]);
    }

    #[test]
    fn a_second_offer_for_the_same_device_does_not_add_a_tranche() {
        let renderable = [linear(Fourcc::Argb8888), linear(Fourcc::Xrgb8888)];
        let mut table =
            Table::for_output(7, &renderable, 3, &[linear(Fourcc::Argb8888)]).expect("a table");

        // The same display offering again. One tranche either way, and the
        // first list kept: it is the order the display itself named.
        table.add_scanout(3, &renderable, &[linear(Fourcc::Xrgb8888)]);
        assert_eq!(table.scanout.len(), 1);
        assert_eq!(table.scanout[0].formats, [linear(Fourcc::Argb8888)]);

        // A second display does get its own — two cards' monitors reach two
        // different planes.
        table.add_scanout(5, &renderable, &[linear(Fourcc::Xrgb8888)]);
        assert_eq!(table.scanout.len(), 2);
        assert_eq!(table.scanout[1].device, 5);
        assert_eq!(table.scanout[1].formats, [linear(Fourcc::Xrgb8888)]);
    }

    #[test]
    fn the_built_feedback_is_the_table_and_nothing_else() {
        // The conversion is the part with no logic worth a name, which is
        // exactly why it is worth pinning: a tranche dropped, a version range
        // narrowed or a device swapped here would silently undo the table.
        use smithay::reexports::wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags;
        use smithay::wayland::dmabuf::DmabufFeedbackBuilder;

        let renderable = [linear(Fourcc::Argb8888), linear(Fourcc::Xrgb8888)];
        let built = Table::for_output(7, &renderable, 3, &[linear(Fourcc::Argb8888)])
            .expect("a table")
            .build()
            .expect("a format table");

        let expected = DmabufFeedbackBuilder::new(7, renderable.to_vec())
            .add_preference_tranche(
                3,
                TrancheFlags::Scanout,
                [linear(Fourcc::Argb8888)],
                0..=u32::MAX,
            )
            .build()
            .expect("a format table");

        assert_eq!(built, expected);
    }
}
