// SPDX-License-Identifier: GPL-3.0-or-later
//
// A GPU that crashes and comes back.
//
// An overclocked card that pushes too far does not fail politely. The kernel
// notices a job that never finished, resets the engine — amdgpu calls it a mode1
// reset, i915 an engine reset — and brings the device back a second or two
// later. Sometimes the reset does not take and the driver falls back to a bus
// reset, which unregisters the DRM device and registers it again: from
// userspace that is the card being unplugged and plugged back in.
//
// Neither of those is a reason to lose the session, and until this existed both
// of them did. What broke was quieter than a crash:
//
//   * A page flip is queued and the reset eats it. The vblank that would have
//     said "that frame is on screen" never arrives, `Surface::pending` stays
//     true, and `render` returns early on it for ever. The screen freezes with
//     the compositor still running, still taking input, still answering the
//     control socket. Nothing in the log says anything is wrong.
//   * The commit fails outright. `queue_frame` logged a warning and gave up —
//     "a failure here stops the output for good rather than dropping one frame"
//     is what the comment in `render_pass` says, and it was accurate.
//   * The Vulkan device is lost. Every submission from that `VkDevice` fails
//     from then on, permanently, and the only cure is building a new one. The
//     renderer had no way to be rebuilt.
//   * The card is unregistered. The vblank source is watching a revoked fd,
//     which polls ready for ever — a compositor spinning on a core over a GPU
//     that is not there. `UdevEvent::Removed` was explicitly ignored.
//
// So a GPU is watched rather than trusted. A flip that does not come back
// within [`STALL`] starts a ladder of increasingly expensive recoveries, each
// tried once before the next: resume the chain, reset the device, rebuild the
// renderer, reopen the card. Every step short of the last is cheap enough to
// run on a false alarm, and the last one is what a hot-unplug needs anyway.
//
// The ladder resets the moment a vblank arrives, so a card that recovers at
// step one never reaches step two, and a card that keeps resetting is retried
// with a backoff rather than in a loop.

use std::path::Path;
use std::time::Duration;

use smithay::backend::drm::{DrmNode, NodeType};
use smithay::reexports::drm::control::crtc;

use crate::state::ViewportState;
use crate::udev::{Device, OutputId};

/// How long a queued flip may take before the output is presumed stalled.
///
/// Generously long. A 60Hz screen flips every 16ms and the slowest display this
/// compositor drives is nowhere near a second, so anything past this is not
/// slow, it is stopped. Erring long costs a frozen screen a little longer;
/// erring short means recovering a display that was about to flip anyway, and
/// the cheapest step of the ladder still resets its buffers.
pub const STALL: Duration = Duration::from_millis(1200);

/// How often the watchdog looks, while there is anything to look at.
///
/// Not a frame's worth. This tick is the fallback for the case where the frame
/// clock and the vblank chain have both stopped, and waking three times a
/// second to check a counter is not something a still desktop will notice.
pub const TICK: Duration = Duration::from_millis(400);

/// The longest wait between two attempts to reopen a card that will not come
/// back. A GPU that is genuinely gone should not be retried forever at speed;
/// one that is coming back after a bus reset takes seconds, not minutes.
pub const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Where a device is in the recovery ladder.
///
/// Each step is tried once. If the next watchdog tick still finds the device
/// stalled, the step after it is tried — so a transient lost vblank costs a
/// buffer reset, and a card that has genuinely gone works its way down to being
/// reopened without anyone having to decide in advance which it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Step {
    /// Nothing is wrong: this is where a device sits, and where a vblank puts
    /// it back.
    #[default]
    Healthy,
    /// Clear the stuck flip, throw away the damage history, draw again.
    ///
    /// The whole fix when the reset only ate the event: the device is fine, the
    /// compositor is merely waiting for something that is not coming.
    Resume,
    /// Take DRM master again and put the mode back.
    ///
    /// What a VT switch back does, for the same reason: after a reset nothing
    /// in the compositor's idea of the device's state is known to be true.
    Reactivate,
    /// Build a new renderer on the same card.
    ///
    /// For `VK_ERROR_DEVICE_LOST`, which is permanent for that `VkDevice`. The
    /// GBM device outlives it, which is why `Device::gbm` is kept.
    Rebuild,
    /// Close the card and open it again.
    ///
    /// The last resort, and the only thing that helps when the DRM device was
    /// unregistered and registered again. Repeats with a backoff rather than
    /// giving up: a card behind a bus reset comes back on its own schedule.
    Reopen,
}

impl Step {
    /// The next thing to try.
    pub fn next(self) -> Step {
        match self {
            Step::Healthy => Step::Resume,
            Step::Resume => Step::Reactivate,
            Step::Reactivate => Step::Rebuild,
            Step::Rebuild => Step::Reopen,
            // The bottom of the ladder repeats. See the variant.
            Step::Reopen => Step::Reopen,
        }
    }

    /// What to put in the log when this step is taken.
    pub fn describe(self) -> &'static str {
        match self {
            Step::Healthy => "nothing to do",
            Step::Resume => "resuming the flip chain",
            Step::Reactivate => "resetting the device",
            Step::Rebuild => "rebuilding the renderer",
            Step::Reopen => "reopening the card",
        }
    }
}

/// How long to wait before trying to reopen a card again.
///
/// The first few attempts are quick, because a bus reset takes a second or two
/// and being ready when it finishes is the difference between a screen that
/// blinks and one that stays dark. After that it doubles, up to [`BACKOFF_MAX`]
/// — a machine whose GPU has been pulled should not spend the rest of the
/// session opening `/dev/dri/card1` three times a second.
pub fn backoff(attempts: u32) -> Duration {
    let doubled = Duration::from_millis(500).saturating_mul(1u32 << attempts.min(6));
    doubled.min(BACKOFF_MAX)
}

/// The bus address behind a `/sys/dev/char/M:m/device` symlink.
///
/// The last component of what it points at: `../../../0000:03:00.0` is the PCI
/// address of the card, and it is the one name for a GPU that survives the card
/// being unregistered and registered again.
///
/// `/dev/dri/card1` does not survive it. A card that comes back while anything
/// still holds an fd on the old one takes the next free minor, so the device
/// that went as `card1` returns as `card2` — matching a re-added GPU by its node
/// path means never recognising the one that just came back.
pub fn bus_id_of(link: &Path) -> Option<String> {
    let name = link.file_name()?.to_string_lossy().into_owned();
    (!name.is_empty()).then_some(name)
}

/// The bus address of a card, read from sysfs.
pub fn bus_id(node: &DrmNode) -> Option<String> {
    let link = std::fs::read_link(format!(
        "/sys/dev/char/{}:{}/device",
        node.major(),
        node.minor()
    ))
    .ok()?;
    bus_id_of(&link)
}

/// The part of a GPU slot the hotplug decisions read.
///
/// A view of [`Device`] reduced to the decision inputs, so the slot and
/// lease rules can be tested without a DRM device. `dev_id` is the DRM
/// device id the slot last held, which is how removal finds the card that
/// went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotInfo<'a> {
    pub online: bool,
    pub bus: Option<&'a str>,
    pub dev_id: u64,
}

impl<'a> SlotInfo<'a> {
    fn of(device: &'a Device) -> Self {
        SlotInfo {
            online: device.online,
            bus: device.bus.as_deref(),
            dev_id: device.node.dev_id(),
        }
    }
}

/// Whether this card is already online in a slot.
pub fn already_driving(slots: &[SlotInfo<'_>], card_dev_id: u64) -> bool {
    slots
        .iter()
        .any(|slot| slot.online && slot.dev_id == card_dev_id)
}

/// The offline slot an arriving card belongs in, if any.
///
/// By bus address rather than node path: a card that comes back while an fd
/// still pins its old minor returns on a different one. See [`bus_id_of`].
/// With no bus address to match on, on either side, one card offline and
/// one arriving is the same card often enough to be worth taking; the
/// alternative is a screen that stays dark because sysfs did not answer.
/// `None` means a GPU this session has not seen.
pub fn select_gpu_slot(slots: &[SlotInfo<'_>], card_bus: Option<&str>) -> Option<usize> {
    slots
        .iter()
        .position(|slot| !slot.online && card_bus.is_some() && slot.bus == card_bus)
        .or_else(|| {
            let offline: Vec<usize> = slots
                .iter()
                .enumerate()
                .filter(|(_, slot)| !slot.online)
                .map(|(index, _)| index)
                .collect();
            (offline.len() == 1).then(|| offline[0])
        })
}

/// What an arriving card means for the slot table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuAddTarget {
    /// This device is already being driven by an online slot.
    AlreadyDriving,
    /// Reopen the card in this offline slot.
    Reopen(usize),
    /// Append a slot for a GPU this session has not seen.
    NewSlot,
}

/// Decide what `on_gpu_added` should do with an arriving card.
pub fn gpu_add_target(
    slots: &[SlotInfo<'_>],
    card_dev_id: u64,
    card_bus: Option<&str>,
) -> GpuAddTarget {
    if already_driving(slots, card_dev_id) {
        return GpuAddTarget::AlreadyDriving;
    }
    match select_gpu_slot(slots, card_bus) {
        Some(index) => GpuAddTarget::Reopen(index),
        None => GpuAddTarget::NewSlot,
    }
}

/// The online slot a removed device id belongs to.
pub fn removed_gpu_slot(slots: &[SlotInfo<'_>], device_id: u64) -> Option<usize> {
    slots
        .iter()
        .position(|slot| slot.online && slot.dev_id == device_id)
}

/// The index of the pending-add entry for a card that has not opened.
///
/// A card that failed its first open has no slot to hang its retry state on,
/// so `udev.pending_adds` keeps it. Lookup is by DRM device id because that
/// is the name the error path and the removal path both have.
pub fn pending_add_position<T>(
    pending: &[T],
    card_dev_id: u64,
    key: impl Fn(&T) -> u64,
) -> Option<usize> {
    pending.iter().position(|entry| key(entry) == card_dev_id)
}

/// Drop every pending-add entry for a card that has opened or gone away.
pub fn prune_pending_adds<T>(pending: &mut Vec<T>, card_dev_id: u64, key: impl Fn(&T) -> u64) {
    pending.retain(|entry| key(entry) != card_dev_id);
}

/// What a hotplug does to the slot's `wp-drm-lease-v1` state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseStateAction {
    /// Keep the removed card's state. The device built below owns the
    /// state; retaining it while the card is gone lets a request already
    /// in flight for that global still be answered, and dropping it (when
    /// a replacement lands) withdraws the global.
    Keep,
    /// Build a fresh global for the card that opened, whether it returns to
    /// its old slot or arrives in a new one.
    Replace,
}

/// Whether a card event keeps or replaces the slot's lease state.
pub fn lease_state_action(removed: bool) -> LeaseStateAction {
    if removed {
        LeaseStateAction::Keep
    } else {
        LeaseStateAction::Replace
    }
}

/// What a session pause/resume does to a card's `wp-drm-lease-v1` state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseSessionAction {
    /// The session is leaving the VT: withdraw the offered connectors until
    /// DRM master comes back.
    Suspend,
    /// The session came back: re-offer the card's connectors.
    Resume,
}

/// Decide whether a VT transition suspends or resumes leases.
pub fn lease_session_action(paused: bool) -> LeaseSessionAction {
    if paused {
        LeaseSessionAction::Suspend
    } else {
        LeaseSessionAction::Resume
    }
}

/// How many watchdog ticks a freshly installed (or rebuilt/reactivated) card
/// is re-scanned for before its connector list is assumed settled.
pub const SETTLE: u32 = 5;

/// Whether the watchdog must be armed to run the settle rescans for a slot.
///
/// A DRM device can announce itself before its connectors are readable, and an
/// empty scan repeats nothing: no surface means no flip, no flip means no
/// vblank, and the frame clock does not scan. The same applies after a renderer
/// rebuild and after a reset reactivation — one scan is not enough while the
/// driver is still settling.
pub fn settle_arm(settle: u32) -> bool {
    settle > 0
}

/// How a reopen of an existing GPU slot must be ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReopenPlan {
    /// The slot is offline (or new): no session fd is held, so open the new
    /// card before tearing anything down.
    OpenFirst,
    /// The slot is online and the card returned on the same node: logind
    /// still holds the device, so release it and mark the slot offline before
    /// `session.open` or the seat answers "already taken".
    ReleaseThenOpen,
    /// The slot is online but the card returned on a different node: mark the
    /// slot offline so a failed open is retried, while leaving the old card's
    /// outputs and fd in place until the new open succeeds.
    MarkOfflineThenOpen,
}

/// Decide how to order a slot's reopen around `session.open`.
pub fn reopen_plan(slot_online: bool, same_node: bool) -> ReopenPlan {
    if !slot_online {
        ReopenPlan::OpenFirst
    } else if same_node {
        ReopenPlan::ReleaseThenOpen
    } else {
        ReopenPlan::MarkOfflineThenOpen
    }
}

/// Whether a device with these flips outstanding has stopped.
///
/// Pure so it can be tested: the watchdog's whole job is deciding this, and
/// deciding it wrongly is either a frozen screen nobody rescues or a working
/// display being reset under a client.
pub fn stalled(oldest_queued: Option<Duration>, errors: u32) -> bool {
    // An error on the last commit is not waited out. Nothing was queued, so no
    // vblank is coming, and the age of a flip that was never made is not a
    // number that will ever grow.
    if errors > 0 {
        return true;
    }
    oldest_queued.is_some_and(|age| age >= STALL)
}

/// How long a recovery step is given to work before the next one is tried.
///
/// A GPU reset is not instant. amdgpu takes somewhere between one and five
/// seconds to bring an engine back, and during that window every commit fails —
/// so a ladder that escalated on every tick would be four steps deep and
/// reopening the card before the driver had finished resetting it. That still
/// recovers, eventually, but it reopens a card that was about to answer and
/// counts the failure against the retry backoff, which makes the next attempt
/// slower for no reason.
pub const DWELL: Duration = Duration::from_millis(1500);

/// Whether the step now in progress has had its chance.
///
/// `None` means no step is in progress, which is where a healthy device sits —
/// the first escalation off `Healthy` is immediate, because by then the flip has
/// already been outstanding for [`STALL`].
pub fn may_escalate(since: Option<Duration>, wait: Duration) -> bool {
    since.is_none_or(|elapsed| elapsed >= wait)
}

/// Whether a card that has never opened is due another attempt.
///
/// The same backoff an offline slot is retried on, counted from the last try
/// rather than from when the card went — there is no slot and nothing went.
pub fn add_due(attempts: u32, since: Duration) -> bool {
    since >= backoff(attempts)
}

/// How long until a card that has never opened is due another attempt.
///
/// What [`add_due`] judges, left as a wait: the watchdog arms its next look at
/// this rather than at [`TICK`], so a card in a long backoff sleeps its whole
/// backoff instead of being examined two and a half times a second.
pub fn add_wait(attempts: u32, since: Duration) -> Duration {
    backoff(attempts).saturating_sub(since)
}

/// The same wait, for a slot whose card is offline.
///
/// The `!device.online` branch of the watchdog tick used to say "look again
/// at the tick pace" without consulting the backoff its attempts had built
/// up, so an unplugged eGPU kept the compositor waking two and a half times
/// a second for the rest of the session while udev was never going to say
/// anything. What it waits is the same [`backoff`] the never-opened cards
/// wait, counted from when the card went.
pub fn offline_wait(attempts: u32, since: Duration) -> Duration {
    add_wait(attempts, since)
}

/// Watchdog pacing right after `reopen_device` finishes for a slot that was
/// offline. A failed reopen leaves the slot offline with bumped `attempts` and
/// a refreshed `offline_since`, so its new backoff must fold into
/// `offline_wait_out` rather than letting another slot's longer wait overwrite
/// `install_device`'s `TICK` arm (or waking needlessly at `TICK`). A reopen
/// that succeeded enters `settle > 0` and needs `again = true` so the settle
/// scan runs even if the card came up with no outputs yet.
fn post_reopen_pacing(
    online: bool,
    settle: u32,
    attempts: u32,
    elapsed: Duration,
) -> (bool, Option<Duration>) {
    if !online {
        (false, Some(offline_wait(attempts, elapsed)))
    } else if settle > 0 {
        (true, None)
    } else {
        (false, None)
    }
}

/// The shortest the watchdog will sleep between two looks.
///
/// The retry pacing [`next_tick`] works from can come out at zero — an entry
/// that is due but was not tried, because the session is switched away — and
/// a timerfd armed at zero is a spin. One look every fifty milliseconds is
/// nothing and bounds that case.
pub const TICK_FLOOR: Duration = Duration::from_millis(50);

/// When the watchdog should next look at the GPUs; `None` when it stands down.
///
/// `again` is its ordinary business — a flip in the air, a device offline, a
/// step being dwelt on — which wants the [`TICK`] pace. `retry_in` is a card
/// waiting out its reopen backoff, which needs nothing until it comes due.
/// The next look is the sooner of the two: never later than TICK while there
/// is real work, never earlier than the retry that is actually pending. The
/// unconditional TICK re-arm this replaces meant one card that had failed to
/// open — and, before `on_gpu_removed` pruned it, one card that had been
/// unplugged while waiting — kept the session waking two and a half times a
/// second for ever.
/// Combine an optional accumulated wait with a new candidate wait, keeping the
/// sooner of the two without collapsing an initial `None` to `Duration::ZERO`.
fn sooner_wait(current: Option<Duration>, candidate: Duration) -> Option<Duration> {
    Some(match current {
        Some(existing) => existing.min(candidate),
        None => candidate,
    })
}

pub fn next_tick(again: bool, retry_in: Option<Duration>) -> Option<Duration> {
    let retry = retry_in.map(|wait| wait.max(TICK_FLOOR));
    match (again, retry) {
        (true, Some(wait)) => Some(wait.min(TICK)),
        (true, None) => Some(TICK),
        (false, wait) => wait,
    }
}

/// How long to leave a step in place before acting again.
///
/// [`DWELL`] for the rungs that are tried once and move on. The bottom rung is
/// not tried once — it repeats, because a card behind a bus reset comes back on
/// its own schedule — so it takes the retry backoff instead, and a card that
/// will not open stops being asked several times a second.
pub fn step_wait(step: Step, attempts: u32) -> Duration {
    match step {
        Step::Reopen => backoff(attempts),
        _ => DWELL,
    }
}

impl ViewportState {
    /// Watch the GPUs until nothing is outstanding.
    ///
    /// Armed from wherever a flip is queued or an error is noticed, and re-armed
    /// by its own tick for as long as there is a reason. A timerfd rather than a
    /// calloop timer, for the reason `arm_frame_clock` gives: under the web
    /// engine GLib owns the blocking poll and calloop's own timer wheel is
    /// invisible to it, so a wheel entry would fire whenever something else
    /// happened to wake the loop — which on a frozen desktop is never, and a
    /// frozen desktop is precisely the case this exists for.
    pub fn watch_gpus(&mut self) {
        self.watch_gpus_in(TICK);
    }

    /// Watch the GPUs, waking next in `delay`.
    ///
    /// `watch_gpus` arms at [`TICK`], the watchdog's own pace, which is right
    /// wherever something may just have been queued or broken. The tick
    /// re-arms through here at the pace its work actually needs — see
    /// [`next_tick`] — because a card waiting out its thirty-second reopen
    /// backoff is no reason to wake a still desktop two and a half times a
    /// second for the rest of the session.
    fn watch_gpus_in(&mut self, delay: Duration) {
        if self.gpu_watch {
            return;
        }
        self.gpu_watch = self.gpu_timer.arm(&self.loop_handle, delay);
    }

    /// A commit or a render on this device failed.
    ///
    /// Counted rather than acted on: one failed commit is a frame, and a driver
    /// that refuses a single atomic commit under load is not a driver that has
    /// crashed. The watchdog decides, and it has the count.
    pub fn note_gpu_error(&mut self, index: usize) {
        if let Some(device) = self
            .udev
            .as_mut()
            .and_then(|udev| udev.devices.get_mut(index))
        {
            device.errors = device.errors.saturating_add(1);
        }
        self.watch_gpus();
    }

    /// One turn of the watchdog: look at every GPU, and act on the stuck ones.
    pub(crate) fn gpu_tick(&mut self) {
        self.gpu_watch = false;

        let count = self
            .udev
            .as_ref()
            .map(|udev| udev.devices.len())
            .unwrap_or(0);
        // A device fd is revoked while the VT is switched away, so every flip is
        // outstanding and every commit would fail. That is not a crashed GPU,
        // and recovering it here would fight the session handler for the device.
        let switched_away = self.udev.as_ref().is_some_and(|udev| !udev.active);

        let mut again = false;
        // The soonest an offline slot's next reopen is due, collected while
        // the loop runs. See the `!device.online` branch for why it exists.
        let mut offline_wait_out: Option<Duration> = None;
        for index in 0..count {
            let Some(udev) = self.udev.as_ref() else {
                return;
            };
            let Some(device) = udev.devices.get(index) else {
                continue;
            };

            if !device.online {
                // Waiting for the card to come back. udev will normally say so
                // and `on_gpu_added` takes it from there; this is the path for
                // when it does not — a driver that rebinds without a fresh add
                // event, or one that arrived before the removal was processed.
                let since = device.offline_since.unwrap_or_else(std::time::Instant::now);
                let elapsed = since.elapsed();
                let attempts = device.attempts;
                let due = elapsed >= backoff(attempts);
                // Owed to the retry clock, not to the tick: an offline slot is
                // a card waiting out its backoff, and `again` alone paced it
                // at TICK — two and a half wakeups a second for an unplugged
                // card, for the rest of the session. The same arithmetic the
                // never-opened cards use puts the wait where it belongs.
                if due && !switched_away {
                    let card = device.node;
                    self.reopen_device(index, card);
                    // Read the slot again after the attempt, symmetric with
                    // the `pending_adds` loop below: a failed reopen bumped
                    // `attempts` and refreshed `offline_since`, so folding its
                    // new backoff into `offline_wait_out` keeps another slot's
                    // longer wait from overwriting `install_device`'s TICK arm
                    // (and avoids waking at TICK when nothing else is due). A
                    // reopen that succeeded enters `settle > 0` and keeps
                    // `again = true` until outputs are scanned.
                    if let Some(device) =
                        self.udev.as_ref().and_then(|udev| udev.devices.get(index))
                    {
                        let elapsed = device
                            .offline_since
                            .map_or(Duration::ZERO, |at| at.elapsed());
                        let (settle_again, next_wait) = post_reopen_pacing(
                            device.online,
                            device.settle,
                            device.attempts,
                            elapsed,
                        );
                        again |= settle_again;
                        if let Some(wait) = next_wait {
                            offline_wait_out = sooner_wait(offline_wait_out, wait);
                        }
                    }
                    continue;
                }
                let wait = offline_wait(attempts, elapsed);
                offline_wait_out = sooner_wait(offline_wait_out, wait);
                continue;
            }

            if switched_away {
                again = true;
                continue;
            }

            // A card that has just come back may announce itself before its
            // connectors are readable, and the scan that found nothing then is
            // not repeated by anything: no surface means no flip, no flip means
            // no vblank, and the frame clock does not scan. So the first couple
            // of seconds after a card returns are re-scanned until it has
            // outputs — which is a dark monitor otherwise.
            if device.settle > 0 {
                let empty = device.surfaces.is_empty();
                if let Some(device) = self
                    .udev
                    .as_mut()
                    .and_then(|udev| udev.devices.get_mut(index))
                {
                    device.settle -= 1;
                }
                if empty {
                    self.on_connectors_changed();
                    // The scan places whatever it just brought up, and a
                    // rebuilt output is placed by the backend's own guess
                    // unless this runs. Every other rescan in the tree —
                    // the hotplug handler, `on_gpu_added`, `rebuild_renderer`
                    // — puts the arrangement back before anything announces
                    // it; this one did not, so a desk rebuilt here came back
                    // in the scan's order rather than the arranged one.
                    self.restore_output_layout();
                    self.apply_output_config();
                }
                again = true;
                continue;
            }

            let oldest = device
                .surfaces
                .values()
                .filter(|surface| surface.pending)
                .filter_map(|surface| surface.queued_at)
                .map(|at| at.elapsed())
                .max();
            let outstanding = oldest.is_some();
            let errors = device.errors;
            let dwelt = device.stepped_at.map(|at| at.elapsed());

            if stalled(oldest, errors) {
                // Escalate no faster than the hardware can recover. Every tick
                // that finds it still stuck within the dwell keeps the current
                // step in place rather than moving down the ladder.
                let wait = step_wait(device.recovery, device.attempts);
                if may_escalate(dwelt, wait) {
                    self.recover_device(index);
                }
                again = true;
            } else if outstanding {
                // Still within its budget: look again.
                again = true;
            }
        }

        // And the cards that have never opened at all, which are in no slot for
        // the loop above to have looked at. See `Udev::pending_adds`.
        let pending: Vec<(DrmNode, bool)> = self
            .udev
            .as_ref()
            .map(|udev| {
                udev.pending_adds
                    .iter()
                    .map(|add| (add.card, add_due(add.attempts, add.tried_at.elapsed())))
                    .collect()
            })
            .unwrap_or_default();
        // When the next of them comes due, for the re-arm below. The watchdog
        // used to re-arm at TICK for as long as any entry was here — a card
        // refusing to open at the thirty-second end of the backoff still cost
        // two and a half wakeups a second until the session ended — so the
        // next look takes the sooner of this and TICK instead.
        let mut retry_in = offline_wait_out;
        if !pending.is_empty() {
            if switched_away {
                // Retries wait for the session to come back, like every other
                // recovery step; there is no date to wake for.
                again = true;
            } else {
                for (card, due) in pending {
                    if due && self.install_device(None, card) {
                        // A successful install enters `settle > 0`: keep the
                        // watchdog armed so the settle rescans actually run.
                        again = true;
                    }
                }
                // Read after the attempts above: an entry that was just tried
                // has been given a fresh backoff and is no longer due.
                let pending_wait = self.udev.as_ref().and_then(|udev| {
                    udev.pending_adds
                        .iter()
                        .map(|add| add_wait(add.attempts, add.tried_at.elapsed()))
                        .min()
                });
                retry_in = match (retry_in, pending_wait) {
                    (Some(left), Some(right)) => Some(left.min(right)),
                    (left, right) => left.or(right),
                };
            }
        }

        if let Some(delay) = next_tick(again, retry_in) {
            // Re-armed at the pace this turn's work justifies. Cleared first
            // because a retry that just failed has already armed the watchdog
            // at TICK through `install_device`, and the delay just computed is
            // the better answer — `arm_tick` moves the same timer rather than
            // making another.
            self.gpu_watch = false;
            self.watch_gpus_in(delay);
        }
    }

    /// Take the next step on the ladder for this GPU.
    fn recover_device(&mut self, index: usize) {
        let Some(device) = self
            .udev
            .as_mut()
            .and_then(|udev| udev.devices.get_mut(index))
        else {
            return;
        };
        let step = device.recovery.next();
        device.recovery = step;
        device.errors = 0;
        device.stepped_at = Some(std::time::Instant::now());
        let node = device.node;

        // Once per step, not once per tick: a card being reopened every 500ms
        // would otherwise write a line every time.
        tracing::warn!(
            "gpu {index} ({node:?}) stopped responding: {}",
            step.describe()
        );

        match step {
            Step::Healthy => {}
            Step::Resume => self.resume_device(index),
            Step::Reactivate => self.reactivate_device(index),
            Step::Rebuild => self.rebuild_renderer(index),
            Step::Reopen => self.reopen_device(index, node),
        }
    }

    /// A vblank arrived on this device, so whatever was wrong is not wrong now.
    pub fn note_gpu_alive(&mut self, index: usize) {
        if let Some(device) = self
            .udev
            .as_mut()
            .and_then(|udev| udev.devices.get_mut(index))
        {
            if device.recovery != Step::Healthy {
                tracing::info!("gpu {index} ({:?}) is answering again", device.node);
            }
            device.recovery = Step::Healthy;
            device.errors = 0;
            device.attempts = 0;
            device.stepped_at = None;
            device.settle = 0;
        }
    }

    /// Step one: the device is fine, the compositor is waiting for an event
    /// that is not coming.
    fn resume_device(&mut self, index: usize) {
        let ids = self.clear_pending(index);
        for id in ids {
            self.render(id);
        }
    }

    /// Clear every outstanding flip on a device and throw away its damage
    /// history. Returns the outputs to draw again.
    fn clear_pending(&mut self, index: usize) -> Vec<OutputId> {
        let Some(udev) = self.udev.as_mut() else {
            return Vec::new();
        };
        let Some(device) = udev.devices.get_mut(index) else {
            return Vec::new();
        };
        let mut ids = Vec::new();
        for (crtc, surface) in device.surfaces.iter_mut() {
            surface.pending = false;
            surface.queued_at = None;
            // Nothing in the history describes what is on the screen: the frame
            // it was tracking may or may not have been scanned out, and after a
            // reset the answer is not knowable.
            surface.drm_output.reset_buffers();
            ids.push(OutputId {
                device: index,
                crtc: *crtc,
            });
        }
        ids
    }

    /// Step two: take the device back, exactly as a VT switch back does.
    fn reactivate_device(&mut self, index: usize) {
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        let Some(device) = udev.devices.get_mut(index) else {
            return;
        };
        // `true`: the connectors are disabled first, which forces a full modeset
        // rather than a commit against state the reset invalidated.
        if let Err(e) = device.manager.lock().activate(true) {
            tracing::warn!("gpu {index}: could not take the device back ({e})");
            // Said, not just logged: `recover_device` zeroed the error count
            // on the way in, and a failure nobody records leaves the device
            // looking healthy with every monitor still frozen — the watchdog
            // disarms on the next tick and the ladder never comes back. The
            // count is what the next tick reads.
            device.errors = device.errors.saturating_add(1);
            return;
        }
        // The images the renderer imported before the reset were acquired
        // against queue state the reset threw away. The buffers they were made
        // from are alive, so nothing else would ever drop them, and a frame
        // drawn from one is sampling an image the driver no longer agrees
        // about — which is the wrong pixels at best.
        device.renderer.invalidate_caches();
        // Taking the device back is a master gain after a reset; resync the
        // offered lease connectors through suspend/resume so a client's view
        // of them is rebuilt rather than left from before the reset.
        if let Some(lease) = device.lease_state.as_mut() {
            lease.suspend();
            lease.resume::<ViewportState>();
        }
        // Reactivation re-enumerates the connectors, so give the settle pass
        // the same chance a fresh install gets.
        device.settle = SETTLE;
        let ids = self.clear_pending(index);
        // The reset cleared every gamma ramp, and the client that set one has no
        // way to know.
        self.restore_gamma();
        // Reactivation re-enumerates the connectors, so the HDR capability
        // cached when each was brought up is pre-reset: re-read it for this
        // card's outputs before anything answers the shell or the auto-HDR
        // gate from it.
        {
            let names: Vec<String> = self
                .udev
                .as_ref()
                .map(|udev| {
                    udev.outputs()
                        .filter(|(id, _)| id.device == index)
                        .map(|(_, surface)| surface.output.name())
                        .collect()
                })
                .unwrap_or_default();
            for name in names {
                self.refresh_connector_hdr(&name);
            }
        }
        // And the same reset cleared the connectors' HDR properties. Taking the
        // device back here is the same pass a VT switch back makes, so the same
        // state has to be put back — a card that was driving an HDR panel comes
        // back in SDR otherwise, while the flag the render loop converts for
        // still says HDR.
        self.restore_hdr();
        for id in ids {
            self.render(id);
        }
        if settle_arm(SETTLE) {
            self.watch_gpus();
        }
    }

    /// Step three: the renderer is lost, the card is not.
    ///
    /// A Vulkan device that has taken `VK_ERROR_DEVICE_LOST` fails every
    /// submission from then on. Nothing short of a new `VkDevice` helps, and the
    /// GBM device it was built on is still good — which is why `Device::gbm` is
    /// kept past construction.
    fn rebuild_renderer(&mut self, index: usize) {
        let Some(udev) = self.udev.as_ref() else {
            return;
        };
        let Some(device) = udev.devices.get(index) else {
            return;
        };
        let render_node = device.render_node;

        let rebuilt = {
            let Some(udev) = self.udev.as_mut() else {
                return;
            };
            let device = &mut udev.devices[index];
            crate::udev::build_renderer(&device.gbm, &render_node)
        };
        let mut renderer = match rebuilt {
            Ok(renderer) => renderer,
            Err(e) => {
                tracing::warn!("gpu {index}: no new renderer ({e:#})");
                // The same reason `reactivate_device` says its failure: an
                // uncounted error is a disarmed watchdog, and a card whose
                // renderer could not be rebuilt is not a card that recovered.
                self.note_gpu_error(index);
                return;
            }
        };

        // Every surface was built against the old renderer's format list, so
        // they go and are made again by the scan below.
        self.drop_device_outputs(index);
        let Some(udev) = self.udev.as_mut() else {
            return;
        };
        let device = &mut udev.devices[index];
        device.feedback = crate::udev::device_feedback(&render_node, &mut renderer);
        device.renderer = renderer;
        device.settle = SETTLE;
        tracing::info!("gpu {index}: a new renderer; bringing its outputs back");
        self.on_connectors_changed();
        // Rebuilt outputs are placed by the scan, same as freshly plugged ones,
        // so the arrangement has to be put back before the file is applied.
        self.restore_output_layout();
        self.apply_output_config();
        // The reset cleared gamma ramps and HDR connector properties, same as
        // a VT switch or reactivation.
        self.restore_gamma();
        self.restore_hdr();
        if settle_arm(SETTLE) {
            self.watch_gpus();
        }
    }

    /// Step four: close the card and open it again.
    ///
    /// The only thing that helps when the DRM device was unregistered — a bus
    /// reset, or someone unbinding the driver — because every fd on the old one
    /// is answering `ENODEV` and always will.
    ///
    /// `card` is where to look: the node this device was opened on when the
    /// watchdog drives this, or the node udev just announced when a hotplug
    /// does. They differ whenever the card comes back on a new minor.
    fn reopen_device(&mut self, index: usize, card: DrmNode) {
        self.install_device(Some(index), card);
    }

    /// Open a card and put it in the session, either back into the slot it left
    /// or into a new one at the end.
    ///
    /// `slot` is `None` for a GPU this session has not seen. It is appended
    /// rather than fitted into a gap, because `OutputId::device` is an index
    /// into this list and every vblank closure has captured one: the list may
    /// grow, never shift.
    fn install_device(&mut self, slot: Option<usize>, card: DrmNode) -> bool {
        let Some(udev) = self.udev.as_mut() else {
            return false;
        };
        let index = slot.unwrap_or(udev.devices.len());
        let attempts = match slot {
            Some(slot) => udev.devices.get(slot).map(|device| device.attempts),
            // A card with no slot keeps its count in `pending_adds` — see
            // there, and the error arm below.
            None => pending_add_position(&udev.pending_adds, card.dev_id(), |pending| {
                pending.card.dev_id()
            })
            .map(|index| udev.pending_adds[index].attempts),
        }
        .unwrap_or(0);

        // Decide how this slot's reopen is ordered before opening anything.
        //
        // A slot that is still online and coming back on the same node has a
        // session fd held by logind: opening it first is answered with
        // "already taken" for ever, so the fd has to go back and the slot be
        // marked offline before the open is attempted. A healthy card on a
        // new node (or an offline slot) keeps the open-before-teardown order,
        // so a failed open never takes down a display that was still working.
        let plan = match slot.and_then(|slot| udev.devices.get(slot)) {
            Some(device) => reopen_plan(device.online, device.node.dev_id() == card.dev_id()),
            None => ReopenPlan::OpenFirst,
        };
        match plan {
            ReopenPlan::OpenFirst => {}
            ReopenPlan::ReleaseThenOpen => {
                let old = slot.and_then(|slot| {
                    udev.devices.get_mut(slot).map(|device| {
                        device.online = false;
                        device.seat_fd.take()
                    })
                });
                if let Some(Some(old)) = old {
                    use smithay::backend::session::Session as _;
                    if let Err(e) = udev.session.close(old) {
                        tracing::warn!("could not release the replaced drm device: {e}");
                    }
                }
            }
            ReopenPlan::MarkOfflineThenOpen => {
                if let Some(device) = slot.and_then(|slot| udev.devices.get_mut(slot)) {
                    device.online = false;
                }
            }
        }

        // Opened before anything is torn down, and this order is the point.
        //
        // A card that was never unregistered still has an fd open on it here,
        // and a session can only take a device once — logind answers a second
        // `TakeDevice` on the same device with "already taken". So this open can
        // fail for a card that is perfectly fine, and if the outputs had already
        // been dropped and the vblank source already removed to make room for
        // it, that failure would turn a display that was merely stuck into one
        // that is dark with nothing left to drive it. Nothing is given up until
        // there is something to replace it with.
        //
        // The case this rung exists for does not hit that: a card that was
        // unregistered comes back on a fresh minor, which is a different device
        // as far as the seat is concerned, and takes cleanly.
        let render = crate::udev::client_render_node(&card);
        let opened = crate::udev::open_device(&mut udev.session, &card, &render);
        let (manager, mut renderer, gbm, notifier, seat_fd) = match opened {
            Ok(parts) => parts,
            Err(e) => {
                // Not an error: a card that is mid-reset is expected to refuse,
                // and this runs again on a backoff. Said once at warning level
                // when it first happens and at debug after, so a GPU that has
                // truly gone leaves one line rather than a wall of them.
                if attempts < 1 {
                    tracing::warn!("gpu {index}: {card:?} will not open ({e:#}); retrying");
                } else {
                    tracing::debug!("gpu {index}: {card:?} will not open ({e:#})");
                }
                match slot {
                    Some(slot) => {
                        if let Some(device) = udev.devices.get_mut(slot) {
                            device.attempts = device.attempts.saturating_add(1);
                            // Only a slot that was already empty starts the
                            // clock. One that still holds a live card keeps it,
                            // along with its outputs and its vblank source.
                            if !device.online {
                                device.offline_since = Some(std::time::Instant::now());
                            } else {
                                // A live slot whose reopen failed is a device
                                // that is still stuck: `Reopen` was escalated to
                                // because nothing below it worked, and leaving
                                // the error count at zero here is how the
                                // watchdog stood down with the screens frozen.
                                // The count is what the next tick reads, and
                                // `stalled` answers a nonzero count at once.
                                device.errors = device.errors.saturating_add(1);
                            }
                        }
                    }
                    // Nothing in `devices` to record this against — the card
                    // was never opened — so the retry is remembered on its own.
                    // Without it the watchdog finds nothing offline and stands
                    // down, and udev announces a card once: a GPU whose driver
                    // was still binding is lost for the session.
                    None => {
                        let now = std::time::Instant::now();
                        match pending_add_position(&udev.pending_adds, card.dev_id(), |pending| {
                            pending.card.dev_id()
                        }) {
                            Some(index) => {
                                let pending = &mut udev.pending_adds[index];
                                pending.attempts = pending.attempts.saturating_add(1);
                                pending.tried_at = now;
                            }
                            None => udev.pending_adds.push(crate::udev::PendingAdd {
                                card,
                                attempts: 1,
                                tried_at: now,
                            }),
                        }
                    }
                }
                self.watch_gpus();
                return false;
            }
        };
        // It opened, so it has stopped being a card waiting to be retried.
        prune_pending_adds(&mut udev.pending_adds, card.dev_id(), |pending| {
            pending.card.dev_id()
        });

        // Now that there is a replacement: the outputs, then the event source,
        // then the device itself. Each holds a piece of the old fd, and the old
        // fd is what has to go before the minor it occupies can be freed.
        if let Some(index) = slot {
            self.drop_device_outputs(index);
            self.unwatch_device(index);
        }
        // A lease global for the card that arrived, before the borrow below
        // takes all of `self`.
        //
        // A fresh one rather than the old device's, and not only because the
        // old device is about to be dropped: the global advertises a DRM node,
        // and a card that comes back while an fd still pins its old minor
        // comes back on a *different* node. Carrying the old global over would
        // leave a headset client opening a minor that no longer exists. The
        // old one goes with the old device a few lines below: its `Drop`
        // withdraws the stale `wp_drm_lease_device_v1` global and releases the
        // lease-device objects its clients held, so replacing the slot leaves
        // one global for the card rather than accumulating them. Installing a
        // card always replaces the lease state (`lease_state_action(false)`).
        let lease_action = lease_state_action(false);
        debug_assert!(matches!(lease_action, LeaseStateAction::Replace));
        let lease_state = crate::udev::lease_state_for(&self.display_handle, &card);
        let Some(udev) = self.udev.as_mut() else {
            return false;
        };

        let device = Device {
            node: card,
            render_node: render,
            feedback: crate::udev::device_feedback(&render, &mut renderer),
            renderer,
            gbm,
            manager,
            seat_fd: Some(seat_fd),
            surfaces: std::collections::HashMap::new(),
            online: true,
            bus: bus_id(&card),
            vblank: None,
            recovery: Step::Healthy,
            errors: 0,
            attempts: 0,
            offline_since: None,
            stepped_at: None,
            // Give the connectors a couple of seconds to become readable. See
            // the field.
            settle: SETTLE,
            lease_state,
            lease_offered: std::collections::HashSet::new(),
        };
        match slot {
            // Assigning over the slot is what drops the old device — its
            // manager, its renderer and its GBM device all go here, and with
            // them the fd that was pinning a card the kernel had already
            // unregistered. Its seat fd is released first: dropping it only
            // closes the dup, and the session remembers the device by the
            // number it names.
            Some(slot) => {
                use smithay::backend::session::Session as _;
                let old = udev
                    .devices
                    .get_mut(slot)
                    .and_then(|device| device.seat_fd.take());
                if let Some(old) = old {
                    if let Err(e) = udev.session.close(old) {
                        tracing::warn!("could not release the replaced drm device: {e}");
                    }
                }
                // The shadows cached for the old card at this index were
                // allocated on a device that is no longer here; forget them
                // before the replacement card can be handed one.
                udev.cross_gpu_copies.remove_device(slot);
                udev.devices[slot] = device;
            }
            None => udev.devices.push(device),
        }

        // Its vblanks carry its own index, for the reason `init` gives: a crtc
        // handle only means something on the device that issued it.
        match self.loop_handle.insert_source(
            notifier,
            move |event, metadata, state: &mut ViewportState| match event {
                smithay::backend::drm::DrmEvent::VBlank(crtc) => state.on_vblank(
                    OutputId {
                        device: index,
                        crtc,
                    },
                    metadata,
                ),
                smithay::backend::drm::DrmEvent::Error(e) => {
                    tracing::error!("drm error on gpu {index}: {e}");
                    state.note_gpu_error(index);
                }
            },
        ) {
            Ok(token) => {
                if let Some(udev) = self.udev.as_mut() {
                    udev.devices[index].vblank = Some(token);
                }
            }
            Err(e) => {
                tracing::warn!("gpu {index}: no vblank source ({e}); its outputs will not draw");
            }
        }

        // DRM master, for the reason `init` claims it: without it the first
        // modeset appears to work and every flip after it fails with EPERM.
        if let Some(udev) = self.udev.as_mut() {
            if let Err(e) = udev.devices[index].manager.lock().activate(false) {
                tracing::error!("gpu {index}: could not claim drm master ({e})");
            }
        }

        tracing::info!("gpu {index}: {card:?} is up; bringing its outputs back");
        // Every device rather than this one: `scan_device` is private to the
        // udev backend, the scan is idempotent for a card that has not changed,
        // and a monitor may well have been moved to another GPU while this one
        // was away.
        self.on_connectors_changed();
        self.restore_output_layout();
        self.apply_output_config();
        // The card that just opened may have become the default GPU (or the
        // old primary may have gone), so the device-bound globals have to
        // follow the new primary rather than the slot that happened to be 0.
        self.refresh_device_globals();
        self.restore_gamma();
        self.restore_hdr();
        // The connectors may still be coming up; keep the watchdog armed so
        // the settle rescans in `gpu_tick` actually happen.
        if settle_arm(SETTLE) {
            self.watch_gpus();
        }
        true
    }

    /// Stop watching a device's vblanks.
    ///
    /// Necessary before the fd goes, and necessary the moment the card is
    /// unregistered whether or not it is going to be reopened: a `Generic`
    /// source on a revoked fd polls ready for ever, which is a compositor
    /// burning a core over a GPU that is not there.
    fn unwatch_device(&mut self, index: usize) {
        let token = self
            .udev
            .as_mut()
            .and_then(|udev| udev.devices.get_mut(index))
            .and_then(|device| device.vblank.take());
        if let Some(token) = token {
            self.loop_handle.remove(token);
        }
    }

    /// Drop every output this GPU was driving.
    ///
    /// The same work `scan_device` does for a monitor that was unplugged, for
    /// every monitor on the card at once: the surface goes, which takes the
    /// `wl_output` global with it, and the output leaves the space so the shell
    /// stops laying windows out on a screen that is not there.
    fn drop_device_outputs(&mut self, index: usize) {
        let gone: Vec<(crtc::Handle, smithay::output::Output)> = self
            .udev
            .as_ref()
            .and_then(|udev| udev.devices.get(index))
            .map(|device| {
                device
                    .surfaces
                    .iter()
                    .map(|(crtc, surface)| (*crtc, surface.output.clone()))
                    .collect()
            })
            .unwrap_or_default();
        if gone.is_empty() {
            return;
        }

        let gone_names: std::collections::HashSet<String> =
            gone.iter().map(|(_, output)| output.name()).collect();
        self.output_mirrors
            .retain(|sink, source| !gone_names.contains(sink) && !gone_names.contains(source));
        for (crtc, output) in gone {
            if let Some(udev) = self.udev.as_mut() {
                if let Some(device) = udev.devices.get_mut(index) {
                    device.surfaces.remove(&crtc);
                }
            }
            self.space.unmap_output(&output);
            // The same answer as a monitor unplugged: a portal request for
            // this head's picture waits on a render pass that will not come,
            // so it is failed now rather than on the next housekeeping tick.
            // See `finish_unplugged` in `udev.rs`.
            self.drop_pending_screenshots_for(&output);
            self.drop_pending_copies_for(&output);
            self.drop_pending_capture_frames_for(&output);
            self.output_removed(&output.name());
            // Whatever named this screen has to stop naming it — see the same
            // handling for an unplugged monitor in `scan_device`.
            if self.active_output.as_deref() == Some(output.name().as_str()) {
                self.active_output = self.space.outputs().next().map(|o| o.name());
            }
            // The dirty set is keyed on an OutputId whose surface has just gone.
            // Left in, the next render pass looks it up, finds nothing and
            // returns — harmless, but it also keeps the frame clock awake.
            self.dirty_outputs.remove(&OutputId {
                device: index,
                crtc,
            });
        }
        self.notify_output_layout();
        self.advertise_outputs();
    }

    /// udev says a DRM device has gone.
    pub fn on_gpu_removed(&mut self, device_id: u64) {
        // A card that failed its first open lives only in `pending_adds` — the
        // slot lookup below finds nothing for it — and its entry used to
        // survive this: unplugged while waiting to be retried, the watchdog
        // went on opening a device that was not there, at the backoff, for the
        // rest of the session. Dropped here, whatever waited on it stops.
        if let Some(udev) = self.udev.as_mut() {
            prune_pending_adds(&mut udev.pending_adds, device_id, |pending| {
                pending.card.dev_id()
            });
        }
        let found = self.udev.as_ref().and_then(|udev| {
            let slots: Vec<SlotInfo<'_>> = udev.devices.iter().map(SlotInfo::of).collect();
            removed_gpu_slot(&slots, device_id)
        });
        let Some(index) = found else {
            return;
        };

        tracing::warn!("gpu {index} (dev {device_id}) was removed; its outputs are gone");

        self.drop_device_outputs(index);
        self.unwatch_device(index);
        if let Some(udev) = self.udev.as_mut() {
            if let Some(device) = udev.devices.get_mut(index) {
                device.online = false;
                device.recovery = Step::Reopen;
                device.errors = 0;
                device.attempts = 0;
                device.stepped_at = None;
                device.settle = 0;
                device.offline_since = Some(std::time::Instant::now());
                // The fd goes back now, not when the replacement opens. A card
                // that comes back on the *same* minor — a driver rebind without a
                // fresh device — is taken again through `install_device`, which
                // opens before it releases (it must: the open has to succeed
                // before anything is torn down), and logind answers a second
                // `TakeDevice` on a still-held device with "already taken" for
                // ever. Releasing here is what makes the same-node retry possible.
                if let Some(seat_fd) = device.seat_fd.take() {
                    use smithay::backend::session::Session as _;
                    if let Err(e) = udev.session.close(seat_fd) {
                        tracing::warn!("gpu {index}: could not release the removed device: {e}");
                    }
                }
            }
            // The lease global stays with the card in the sense that nothing
            // new can be leased from it: the node the kernel unregistered is
            // not one a client should be handed. The state is kept rather
            // than dropped, because a request already in flight for that
            // global has to be answered — `drm_lease_state` in
            // `handlers/drm_lease.rs` finds this state by node and
            // `lease_request` refuses an offline card — and the lease-device
            // objects clients still hold stay owned by it. A replacement is
            // made when the card comes back, on whichever node it comes back
            // as, and dropping the old state then removes its global. See
            // `install_device`.
        }
        // The primary GPU may have just changed (or gone): recompute the
        // device-bound globals from the new primary so dmabuf feedback,
        // capture targets and drm-syncobj follow it instead of naming the
        // removed card.
        self.refresh_device_globals();
        // The card is expected straight back after a bus reset, so the first
        // retry is soon. If it never comes the backoff takes over.
        self.watch_gpus();
    }

    /// udev says a DRM device has appeared.
    ///
    /// Either the one that just went — a card coming back from a bus reset,
    /// which is what an overclocked GPU that could not be reset softly does — or
    /// a GPU that was not there when the session started.
    pub fn on_gpu_added(&mut self, device_id: u64, path: &Path) {
        let Ok(node) = DrmNode::from_dev_id(device_id) else {
            return;
        };
        // Modesetting happens on the primary node. A render node arriving is not
        // a card appearing, and opening one for KMS gets as far as a permission
        // error that looks like a session problem.
        let card = match node.ty() {
            NodeType::Primary => node,
            _ => match node.node_with_type(NodeType::Primary).and_then(|n| n.ok()) {
                Some(card) => card,
                None => return,
            },
        };

        let Some(udev) = self.udev.as_ref() else {
            return;
        };
        let slots: Vec<SlotInfo<'_>> = udev.devices.iter().map(SlotInfo::of).collect();
        // The slot this card belongs in, by bus address rather than by node
        // path: a card that comes back while an fd still pins its old minor
        // returns on a different one. See `bus_id_of`.
        let bus = bus_id(&card);
        let target = gpu_add_target(&slots, card.dev_id(), bus.as_deref());
        let devices = slots.len();
        drop(slots);
        match target {
            GpuAddTarget::AlreadyDriving => {}
            GpuAddTarget::Reopen(index) => {
                tracing::info!("{card:?} is back at {}; it is gpu {index}", path.display());
                self.reopen_device(index, card);
            }
            // A GPU this session has not seen.
            GpuAddTarget::NewSlot => {
                tracing::info!(
                    "{card:?} appeared at {}; taking it as gpu {}",
                    path.display(),
                    devices
                );
                self.install_device(None, card);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ladder_escalates_once_per_step() {
        let mut step = Step::Healthy;
        step = step.next();
        assert_eq!(step, Step::Resume);
        step = step.next();
        assert_eq!(step, Step::Reactivate);
        step = step.next();
        assert_eq!(step, Step::Rebuild);
        step = step.next();
        assert_eq!(step, Step::Reopen);
    }

    #[test]
    fn the_bottom_of_the_ladder_keeps_trying() {
        // A card behind a bus reset comes back on its own schedule, and giving
        // up on it would be a monitor that stays dark until the session is
        // restarted.
        assert_eq!(Step::Reopen.next(), Step::Reopen);
    }

    #[test]
    fn a_vblank_within_the_budget_is_not_a_stall() {
        assert!(!stalled(Some(Duration::from_millis(16)), 0));
        assert!(!stalled(None, 0));
    }

    #[test]
    fn a_flip_that_never_came_back_is() {
        assert!(stalled(Some(STALL + Duration::from_millis(1)), 0));
    }

    #[test]
    fn a_failed_commit_is_not_waited_out() {
        // Nothing was queued, so no vblank is coming and no age will ever grow
        // past the threshold. Waiting for one would be waiting forever.
        assert!(stalled(None, 1));
    }

    #[test]
    fn the_first_step_is_taken_at_once() {
        // By the time anything is escalating, the flip has already been
        // outstanding for STALL. Waiting a dwell on top of that would be
        // waiting twice.
        assert!(may_escalate(None, DWELL));
    }

    #[test]
    fn a_step_is_given_time_to_work() {
        // A GPU reset takes seconds. Escalating on every 400ms tick would have
        // the card reopened before the driver had finished resetting it.
        assert!(!may_escalate(Some(Duration::from_millis(400)), DWELL));
        assert!(may_escalate(Some(DWELL), DWELL));
    }

    #[test]
    fn the_repeating_rung_slows_down_and_the_others_do_not() {
        assert_eq!(step_wait(Step::Resume, 9), DWELL);
        assert_eq!(step_wait(Step::Rebuild, 9), DWELL);
        assert!(step_wait(Step::Reopen, 9) > step_wait(Step::Reopen, 0));
    }

    #[test]
    fn the_ladder_outlasts_a_reset() {
        // Four steps, each dwelling, has to cover the slow end of a GPU reset —
        // otherwise the ladder bottoms out on "reopen the card" every time.
        assert!(DWELL * 3 >= Duration::from_secs(4));
    }

    #[test]
    fn the_backoff_starts_quick_and_is_bounded() {
        assert!(backoff(0) < Duration::from_secs(1));
        assert!(backoff(1) > backoff(0));
        assert_eq!(backoff(100), BACKOFF_MAX);
    }

    #[test]
    fn a_card_that_never_opened_is_tried_again() {
        // udev announces a card once per devnum, so an eGPU whose driver was
        // still binding when it arrived is only ever retried from the
        // watchdog — and only if the first failure left something behind to
        // retry. Same backoff as an offline slot: quick at first, bounded.
        assert!(!add_due(0, Duration::ZERO));
        assert!(add_due(0, backoff(0)));
        assert!(!add_due(3, backoff(2)));
        assert!(add_due(3, BACKOFF_MAX));
    }

    #[test]
    fn a_card_is_named_by_its_bus_address() {
        assert_eq!(
            bus_id_of(Path::new("../../../0000:03:00.0")).as_deref(),
            Some("0000:03:00.0")
        );
        assert_eq!(
            bus_id_of(Path::new("/sys/devices/platform/soc/fe004000.v3d")).as_deref(),
            Some("fe004000.v3d")
        );
        assert_eq!(bus_id_of(Path::new("")), None);
    }

    fn slot(online: bool, bus: Option<&'static str>, dev_id: u64) -> SlotInfo<'static> {
        SlotInfo {
            online,
            bus,
            dev_id,
        }
    }

    #[test]
    fn an_arriving_card_matches_its_offline_slot_by_bus() {
        let slots = [
            slot(true, Some("0000:00:02.0"), 1),
            slot(false, Some("0000:03:00.0"), 2),
            slot(false, Some("0000:04:00.0"), 3),
        ];
        assert_eq!(select_gpu_slot(&slots, Some("0000:03:00.0")), Some(1));
        assert_eq!(
            gpu_add_target(&slots, 9, Some("0000:03:00.0")),
            GpuAddTarget::Reopen(1)
        );
        // An online slot's bus is not a match: only an offline one can be
        // reopened.
        assert_eq!(select_gpu_slot(&slots, Some("0000:00:02.0")), None);
    }

    #[test]
    fn a_sole_offline_slot_is_taken_when_no_bus_matches() {
        let one_offline = [
            slot(true, Some("0000:00:02.0"), 1),
            slot(false, Some("0000:03:00.0"), 2),
            slot(true, Some("0000:04:00.0"), 3),
        ];
        // A card whose bus sysfs did not answer for still takes the one
        // offline slot; so does one whose bus does not match the offline one.
        assert_eq!(select_gpu_slot(&one_offline, None), Some(1));
        assert_eq!(select_gpu_slot(&one_offline, Some("other")), Some(1));
        assert_eq!(
            gpu_add_target(&one_offline, 9, Some("other")),
            GpuAddTarget::Reopen(1)
        );
        // Two offline slots are not guessed between.
        let two_offline = [
            slot(false, Some("0000:03:00.0"), 2),
            slot(false, Some("0000:04:00.0"), 3),
        ];
        assert_eq!(select_gpu_slot(&two_offline, Some("other")), None);
    }

    #[test]
    fn a_card_with_no_offline_slot_is_a_new_gpu() {
        let slots = [slot(true, Some("0000:00:02.0"), 1)];
        assert_eq!(
            gpu_add_target(&slots, 2, Some("0000:03:00.0")),
            GpuAddTarget::NewSlot
        );
        // Already driving it: udev repeating an add must not install a
        // second slot for the same card.
        assert_eq!(
            gpu_add_target(&slots, 1, Some("0000:00:02.0")),
            GpuAddTarget::AlreadyDriving
        );
    }

    #[test]
    fn a_removed_device_finds_only_its_online_slot() {
        let slots = [
            slot(true, Some("0000:00:02.0"), 4),
            slot(false, Some("0000:03:00.0"), 5),
            slot(true, Some("0000:04:00.0"), 6),
        ];
        assert_eq!(removed_gpu_slot(&slots, 4), Some(0));
        assert_eq!(removed_gpu_slot(&slots, 6), Some(2));
        assert_eq!(removed_gpu_slot(&slots, 5), None);
        assert_eq!(removed_gpu_slot(&slots, 9), None);
    }

    #[test]
    fn pending_adds_are_matched_and_pruned_by_device_id() {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        struct Pending {
            dev_id: u64,
            attempts: u32,
        }
        let mut pending = vec![
            Pending {
                dev_id: 7,
                attempts: 1,
            },
            Pending {
                dev_id: 9,
                attempts: 2,
            },
            Pending {
                dev_id: 7,
                attempts: 3,
            },
        ];
        assert_eq!(pending_add_position(&pending, 7, |p| p.dev_id), Some(0));
        assert_eq!(pending_add_position(&pending, 8, |p| p.dev_id), None);
        prune_pending_adds(&mut pending, 7, |p| p.dev_id);
        assert_eq!(
            pending,
            vec![Pending {
                dev_id: 9,
                attempts: 2
            }]
        );
        // Removing the last entry leaves the list empty, not stale.
        prune_pending_adds(&mut pending, 9, |p| p.dev_id);
        assert!(pending.is_empty());
    }

    #[test]
    fn a_card_arriving_replaces_a_removed_cards_lease_state() {
        // A removed card keeps its state so an in-flight bind is answered;
        // the card that lands in the slot builds a fresh global for its node.
        assert_eq!(lease_state_action(true), LeaseStateAction::Keep);
        assert_eq!(lease_state_action(false), LeaseStateAction::Replace);
        assert_eq!(lease_session_action(true), LeaseSessionAction::Suspend);
        assert_eq!(lease_session_action(false), LeaseSessionAction::Resume);
    }

    #[test]
    fn a_settled_card_keeps_the_watchdog_armed() {
        // A card whose connectors are not readable yet produces no flips and
        // no vblanks, so only the settle ticks bring outputs up. Every path
        // that installs or reactivates/rebuilds a card must be able to arm it.
        assert!(!settle_arm(0));
        assert!(settle_arm(1));
        assert!(settle_arm(SETTLE));

        let source = include_str!("recovery.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        for (start_marker, end_marker) in [
            ("fn install_device(", "fn unwatch_device("),
            ("fn rebuild_renderer(", "fn reopen_device("),
            ("fn reactivate_device(", "fn rebuild_renderer("),
        ] {
            let start = source.find(start_marker).expect(start_marker);
            let end = start + source[start..].find(end_marker).expect(end_marker);
            let body = &source[start..end];
            assert!(
                body.contains("settle_arm(") && body.contains("self.watch_gpus()"),
                "{start_marker} must arm the settle rescan through watch_gpus"
            );
        }
        // A pending add that opens successfully enters settle > 0 and must
        // keep the tick armed too.
        let tick_start = source.find("pub(crate) fn gpu_tick(").expect("gpu_tick");
        let tick_end = tick_start
            + source[tick_start..]
                .find("fn recover_device(")
                .expect("end of gpu_tick");
        let tick = &source[tick_start..tick_end];
        assert!(
            tick.contains("self.install_device(None, card)") && tick.contains("again = true"),
            "a successful pending_add install must keep the watchdog ticking for settle"
        );
    }

    #[test]
    fn a_reopen_plan_releases_an_online_slot_before_opening() {
        // Offline slots hold no seat fd; open first and tear down only after
        // the replacement exists.
        assert_eq!(reopen_plan(false, true), ReopenPlan::OpenFirst);
        assert_eq!(reopen_plan(false, false), ReopenPlan::OpenFirst);
        // A live slot coming back on the same node must release the session
        // device first, or logind answers "already taken" for ever.
        assert_eq!(reopen_plan(true, true), ReopenPlan::ReleaseThenOpen);
        // A live slot on a new node keeps the old card until the new opens.
        assert_eq!(reopen_plan(true, false), ReopenPlan::MarkOfflineThenOpen);

        let source = include_str!("recovery.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let install_start = source.find("fn install_device(").expect("install_device");
        let install_end = install_start
            + source[install_start..]
                .find("fn unwatch_device(")
                .expect("end of install_device");
        let body = &source[install_start..install_end];
        assert!(
            body.contains("reopen_plan("),
            "install_device must order the reopen through the pure plan"
        );
        let release = body
            .find("ReopenPlan::ReleaseThenOpen")
            .expect("release arm");
        let open = body.find("open_device(").expect("session open");
        let release_arm = &body[release..open];
        assert!(
            release_arm.contains("device.online = false")
                && release_arm.contains("seat_fd.take()")
                && release_arm.contains(".close("),
            "an online same-node reopen must mark the slot offline and close \
             its session fd before session.open"
        );
        let outputs_drop = body.find("drop_device_outputs(index)").expect("teardown");
        assert!(
            open < outputs_drop,
            "a healthy card keeps open-before-teardown so a failed open leaves its outputs"
        );
    }

    #[test]
    fn reactivation_resyncs_drm_lease_connectors() {
        let source = include_str!("recovery.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("fn reactivate_device(")
            .expect("reactivate_device");
        let end = start
            + source[start..]
                .find("fn rebuild_renderer(")
                .expect("end of reactivate_device");
        let body = &source[start..end];
        assert!(
            body.contains("lease.suspend()") && body.contains("lease.resume::<ViewportState>()"),
            "reactivation must resync offered drm-lease connectors"
        );
    }

    #[test]
    fn hotplug_uses_the_decisions_and_keeps_the_lease_wiring() {
        let source = include_str!("recovery.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);

        let added_at = source.find("pub fn on_gpu_added").expect("on_gpu_added");
        let added = &source[added_at..];
        assert!(
            added.contains("gpu_add_target("),
            "on_gpu_added must use the pure slot decision"
        );
        assert!(added.contains("GpuAddTarget::Reopen("));
        assert!(
            !added.contains("device.online && device.node.dev_id()"),
            "the already-driving check belongs in already_driving"
        );

        let removed_at = source
            .find("pub fn on_gpu_removed")
            .expect("on_gpu_removed");
        let rest = &source[removed_at..];
        let removed = &rest[..rest
            .find("\n    /// udev says a DRM device has appeared")
            .unwrap_or(rest.len())];
        assert!(
            removed.contains("prune_pending_adds("),
            "on_gpu_removed must prune pending_adds through the helper"
        );
        assert!(removed.contains("removed_gpu_slot("));
        assert!(
            !removed.contains("lease_state =") && !removed.contains(".lease_state.take()"),
            "a removed card's lease state is kept until its replacement lands"
        );

        let install_at = source.find("fn install_device(").expect("install_device");
        let rest = &source[install_at..];
        let install = &rest[..rest
            .find("\n    /// udev says a DRM device has appeared")
            .expect("the end of install_device")];
        assert!(
            install.contains("lease_state_action(false)"),
            "the lease replacement decision must go through the helper"
        );
        assert!(
            install.contains("crate::udev::lease_state_for(")
                && install.contains("&self.display_handle")
                && install.contains("lease_state,"),
            "a replacement card must still be given a fresh lease global"
        );
        assert!(install.contains("pending_add_position("));
        assert!(install.contains("prune_pending_adds("));

        let udev = include_str!("udev.rs");
        assert!(
            udev.contains("pub fn lease_state_for(")
                && udev.contains("lease_state_for(&state.display_handle, &card)"),
            "udev must keep building the per-card lease global"
        );
    }

    #[test]
    fn the_watchdog_wakes_for_the_next_retry_not_for_ever() {
        // Nothing to look at at all: stand down rather than ticking the rest
        // of the session away.
        assert_eq!(next_tick(false, None), None);
        // Only a card waiting out its backoff: wake when it comes due — and
        // never sooner than the floor, so an overdue one cannot spin the loop.
        assert_eq!(
            next_tick(false, Some(Duration::from_secs(30))),
            Some(Duration::from_secs(30))
        );
        assert_eq!(next_tick(false, Some(Duration::ZERO)), Some(TICK_FLOOR));
        // Ordinary watchdog business at TICK, but never sleeping past a retry
        // that lands sooner, and never past TICK on behalf of one that lands
        // much later.
        assert_eq!(next_tick(true, None), Some(TICK));
        assert_eq!(
            next_tick(true, Some(Duration::from_millis(100))),
            Some(Duration::from_millis(100))
        );
        assert_eq!(next_tick(true, Some(Duration::from_secs(30))), Some(TICK));
    }

    #[test]
    fn a_retry_wait_counts_the_backoff_down_from_the_last_try() {
        assert_eq!(add_wait(0, Duration::ZERO), backoff(0));
        assert_eq!(add_wait(2, backoff(1)), backoff(2) - backoff(1));
        // Overdue is zero, not a negative panic and not a spin: the floor in
        // `next_tick` is what keeps a due-and-suppressed retry from re-arming
        // at zero.
        assert_eq!(add_wait(0, backoff(0)), Duration::ZERO);
        assert_eq!(
            add_wait(0, backoff(0) + Duration::from_secs(1)),
            Duration::ZERO
        );
    }

    /// The stateful path has no test harness here — a card that never opened
    /// has no slot for `on_gpu_removed` to find, so the prune has to happen
    /// against `pending_adds` itself — and is checked against the source, as
    /// the frame-barrier guards are.
    #[test]
    fn a_card_removed_while_waiting_to_open_is_not_retried() {
        let source = include_str!("recovery.rs");
        let start = source
            .find("pub fn on_gpu_removed")
            .expect("on_gpu_removed in recovery.rs");
        let rest = &source[start..];
        let end = rest
            .find("\n    /// udev says a DRM device has appeared")
            .unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("pending_adds"),
            "on_gpu_removed must drop the removed card's pending_adds entry"
        );
        assert!(
            body.contains("prune_pending_adds("),
            "the drop has to prune every entry for the device that went"
        );
    }

    /// A step that fails mid-ladder keeps the ladder on the air.
    ///
    /// `recover_device` zeroes `errors` when it escalates, and the three step
    /// bodies answered their own failures with a log line and a `return` — so
    /// a GPU reset that outlived one step (Reactivate failing at +1.5s into a
    /// 3–4s amdgpu reset window) left the device at `Healthy` with nothing
    /// pending and no error count, and the watchdog disarmed with every
    /// monitor still frozen. A step that could not do its work says so, and
    /// the error count is what the next tick reads.
    #[test]
    fn a_failing_step_keeps_the_ladder_armed() {
        let source = include_str!("recovery.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);

        for (fn_name, next) in [
            ("fn reactivate_device(", "fn rebuild_renderer("),
            ("fn rebuild_renderer(", "fn reopen_device("),
        ] {
            let start = source.find(fn_name).expect(fn_name);
            let body = &source[start
                ..start
                    + source[start..]
                        .find(next)
                        .expect("the next function after it")];
            assert!(
                body.contains("errors.saturating_add(1)") || body.contains("note_gpu_error"),
                "{fn_name}'s failure path must keep the error count up: the ladder \
                 disarms on the next tick otherwise"
            );
        }
    }

    /// And the reopen step's failure is remembered where the retry lives.
    ///
    /// `install_device`'s open failure path bumps `attempts` for a slotted
    /// card — that is the backoff — but a slot whose card is *online* keeps
    /// its outputs and its vblank source, and was left with the step still
    /// standing on `Reopen` and no way back down. Nothing re-armed the
    /// escalation except the error count, which this path does not touch
    /// without the fix.
    #[test]
    fn a_failed_reopen_of_a_live_slot_is_recorded_as_an_error() {
        let source = include_str!("recovery.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source.find("fn install_device(").expect("install_device");
        let body = &source[start
            ..start
                + source[start..]
                    .find("\n    /// udev says a DRM device has appeared")
                    .expect("the end of install_device")];
        assert!(
            body.contains("device.errors = device.errors.saturating_add(1);"),
            "an open failure on a live slot must count as an error, or the \
             watchdog stops looking at it"
        );
    }

    /// An unplugged card's seat fd goes back to logind.
    ///
    /// `on_gpu_removed` marked the device offline but left `seat_fd` open,
    /// and `install_device` opens the replacement *before* the replacement
    /// path releases the old one — so a retry of the same node forever hit
    /// logind's "already taken". The fd is released when the card goes.
    #[test]
    fn an_unplugged_cards_seat_fd_is_released() {
        let source = include_str!("recovery.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn on_gpu_removed")
            .expect("on_gpu_removed");
        let body = &source[start
            ..start
                + source[start..]
                    .find("\n    /// udev says a DRM device has appeared")
                    .expect("the end of on_gpu_removed")];
        assert!(
            body.contains("seat_fd.take()"),
            "the seat fd must go back when the card goes"
        );
        // Spelled without the call's punctuation, which rustfmt reflows: the
        // assertion is about the release happening, not about one line shape.
        assert!(
            body.contains(".session") && body.contains(".close(seat_fd)"),
            "closing, not just dropping: the session remembers the device by the fd"
        );
    }

    /// An offline slot waits its backoff, not the tick.
    ///
    /// The `!device.online` branch used to set `again = true` — the TICK pace
    /// — whatever its backoff had left, so an unplugged eGPU kept the
    /// compositor waking two and a half times a second for the rest of the
    /// session. The branch now contributes its remaining backoff to the same
    /// `retry_in` the never-opened cards use.
    /// A desk the watchdog rebuilds has its arrangement put back.
    ///
    /// `gpu_tick`'s settle rescan is the fourth place a scan is run from, and
    /// the only one that did not follow it with `restore_output_layout` — the
    /// hotplug handler, `on_gpu_added` and `rebuild_renderer` all do. Outputs
    /// it brought up therefore stayed at the backend's invented positions:
    /// side by side in connector-enumeration order, which is not the arranged
    /// one whenever the two disagree. A `ViewportState` with a DRM backend
    /// cannot be built in a unit test, so the ordering is checked against the
    /// source, as the other re-arm invariants here are.
    #[test]
    fn a_rebuilt_desk_restores_its_arrangement() {
        let source = include_str!("recovery.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("if device.settle > 0 {")
            .expect("the settle branch in gpu_tick");
        let end = start
            + source[start..]
                .find("let oldest = device")
                .expect("the end of the settle branch");
        let body = &source[start..end];
        let scan = body
            .find("self.on_connectors_changed()")
            .expect("the settle rescan");
        let restore = body
            .find("self.restore_output_layout()")
            .expect("the desk rebuilt here must have its positions put back");
        assert!(
            scan < restore,
            "the arrangement is restored after the scan, never before it"
        );
    }

    #[test]
    fn an_offline_slot_waits_out_its_backoff() {
        assert_eq!(offline_wait(0, Duration::ZERO), backoff(0));
        assert_eq!(offline_wait(2, backoff(1)), backoff(2) - backoff(1));
        assert_eq!(offline_wait(0, backoff(0)), Duration::ZERO);
        assert_eq!(
            offline_wait(0, backoff(0) + Duration::from_secs(1)),
            Duration::ZERO
        );
        // Combining into an initially empty accumulator must keep the slot's
        // backoff instead of clamping against Duration::ZERO.
        let mut combined = None;
        combined = sooner_wait(combined, Duration::from_secs(30));
        assert_eq!(combined, Some(Duration::from_secs(30)));
        combined = sooner_wait(combined, Duration::from_secs(8));
        assert_eq!(combined, Some(Duration::from_secs(8)));
        assert_eq!(next_tick(false, combined), Some(Duration::from_secs(8)));
    }

    #[test]
    fn post_reopen_pacing_folds_failed_offline_backoff_and_settle() {
        // Failed reopen leaves the slot offline: return its new backoff so
        // `gpu_tick` folds it into `offline_wait_out` instead of letting
        // another slot's longer wait overwrite `install_device`'s TICK arm.
        assert_eq!(
            post_reopen_pacing(false, 0, 1, Duration::ZERO),
            (false, Some(backoff(1)))
        );
        let other_slot = Some(Duration::from_secs(30));
        let (_, failed_wait) = post_reopen_pacing(false, 0, 1, Duration::ZERO);
        let combined = sooner_wait(other_slot, failed_wait.unwrap());
        assert_eq!(combined, Some(backoff(1)));
        assert_eq!(next_tick(false, combined), Some(backoff(1)));

        // High-attempt failed reopen wakes at backoff rather than TICK.
        let (_, high_wait) = post_reopen_pacing(false, 0, 20, Duration::ZERO);
        assert_eq!(next_tick(false, high_wait), Some(BACKOFF_MAX));

        // Successful reopen enters settle > 0: keep `again = true`.
        assert_eq!(post_reopen_pacing(true, 5, 0, Duration::ZERO), (true, None));
        assert_eq!(
            post_reopen_pacing(true, 0, 0, Duration::ZERO),
            (false, None)
        );
    }

    #[test]
    fn rebuild_and_install_restore_gamma_and_hdr() {
        let source = include_str!("recovery.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        for (start_marker, end_marker) in [
            ("fn rebuild_renderer(", "fn reopen_device("),
            ("fn install_device(", "fn unwatch_device("),
        ] {
            let start = source.find(start_marker).expect(start_marker);
            let end = start + source[start..].find(end_marker).expect(end_marker);
            let body = &source[start..end];
            let apply = body
                .find("self.apply_output_config();")
                .expect("apply_output_config in recovery path");
            let gamma = body
                .find("self.restore_gamma();")
                .expect("restore_gamma in recovery path");
            let hdr = body
                .find("self.restore_hdr();")
                .expect("restore_hdr in recovery path");
            assert!(
                apply < gamma && gamma < hdr,
                "{start_marker} must restore gamma and HDR after apply_output_config"
            );
        }
    }
}
