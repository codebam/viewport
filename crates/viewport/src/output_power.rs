// SPDX-License-Identifier: GPL-3.0-or-later
//
// wlr-output-power-management-v1: turning a monitor off from a client.
//
// What `wlopm` speaks, and what a settings panel or a lid-close script uses.
// The compositor already turns screens off when the session goes idle; this is
// the same thing on request, which is why it is worth having rather than
// telling people to bind a key (`src/idle.c:199`).
//
// Off here means DPMS off — the planes are cleared and the panel sleeps — and
// not the output being removed from the layout. A monitor that is asleep is
// still where it was, and windows do not move off it, which is the difference
// between this and disabling an output through wlr-output-management.
//
// Smithay implements none of it, so the dispatch is here.

use std::collections::HashMap;

use smithay::output::Output;
use smithay::reexports::wayland_protocols_wlr::output_power_management::v1::server::{
    zwlr_output_power_manager_v1::{self, ZwlrOutputPowerManagerV1},
    zwlr_output_power_v1::{self, Mode, ZwlrOutputPowerV1},
};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New,
};

use crate::state::trusted_native;

/// The version of wlr-output-power-management-v1 this implements.
///
/// The pinned `wayland-protocols-wlr` XML declares one, and the global is
/// advertised at it. Pinned in `handlers::tests` so a bump has to be recorded.
pub(crate) const VERSION: u32 = 1;

/// The state a watcher should be told, given an output's own switch and the
/// session-wide blank that overrides it.
///
/// The DRM backend's last gate before a frame is queued is
/// `blanked || !powered`, so the answer given to a client has to combine the
/// two the same way. They used to be independent: `changed` ran only for a
/// client-requested mode, so an idle blank left a watcher reading On while
/// every panel was off.
pub fn effective_output_power(powered: bool, blanked: bool) -> bool {
    powered && !blanked
}

/// What a request for one latching power gate has to do.
///
/// The compositor has two of them and they are the same shape: one committed
/// bool a request wants moved — a head's own `powered`, and the session-wide
/// `blanked` — plus a watcher on the far side that has to be told where the
/// gate ended up. Both used to be an ad-hoc `if committed == wanted { return }`
/// in their own function, which is the spelling that lets a duplicate request
/// announce a second time, or a wake decide it has nothing to do. Naming the
/// three answers here keeps the two paths from drifting apart, and is what
/// makes the sequencing testable without a DRM device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerStep {
    /// Already in the requested state. There is nothing to queue and nothing
    /// to announce: a second Off is not a second transition.
    Coalesced,
    /// Off to on. Everything that was on the screen went with the blanking
    /// and the damage history does not know it, so the head has to be redrawn
    /// and a render asked for — nothing has been queued since it went dark, so
    /// no vblank is coming to do it.
    On,
    /// On to off. Planes cleared, and anything queued against the head failed
    /// rather than left waiting for a frame that will not come.
    Off,
}

impl PowerStep {
    /// Whether the gate's committed state has to be written.
    pub fn commits(self) -> bool {
        !matches!(self, Self::Coalesced)
    }

    /// Whether this step turns the gate on.
    pub fn turns_on(self) -> bool {
        matches!(self, Self::On)
    }
}

/// The step a request owes, given where the gate is and where it is wanted.
///
/// Each request is committed before the next is looked at, so a sequence can
/// only land in the order it arrived: `[off, on]` commits off and then on, and
/// announces the two in that order, whatever the panel does with them.
pub fn power_step(on_now: bool, on_wanted: bool) -> PowerStep {
    match (on_now, on_wanted) {
        (false, true) => PowerStep::On,
        (true, false) => PowerStep::Off,
        _ => PowerStep::Coalesced,
    }
}

/// The same answer for the session-wide blank, which is stored inverted: a
/// blanked session is one whose effective power is off, so a request to enable
/// is a request to turn the gate on.
///
/// Kept as its own constructor rather than folded into [`power_step`] so a
/// caller cannot get the polarity backwards: `set_outputs_enabled(true)` wakes,
/// it does not sleep.
pub fn blank_step(blanked: bool, enable: bool) -> PowerStep {
    power_step(!blanked, enable)
}

/// What the compositor has to be able to do for the request to mean anything.
pub trait OutputPowerHandler {
    fn output_power_state(&mut self) -> &mut OutputPowerState;

    /// Whether the session is locked, so a mode request is answered with the
    /// unchanged current mode rather than carried out behind the lock screen.
    ///
    /// The IPC path refuses output changes while locked (`apply.rs`); the
    /// Wayland dispatch never passes through it, so it asks here instead.
    fn session_locked(&mut self) -> bool {
        false
    }

    /// Turn one monitor's backlight off, or on again.
    fn set_output_power(&mut self, output: &Output, on: bool);

    /// Whether it is on now, so a client is told the truth when it binds.
    fn output_power(&mut self, output: &Output) -> bool;
}

/// The global, and who holds each output.
#[derive(Debug, Default)]
pub struct OutputPowerState {
    /// One client at a time per output, as the protocol requires: two clients
    /// disagreeing about whether a monitor is on has no answer.
    ///
    /// Keyed by [`Output`] identity rather than by name. A name outlives the
    /// monitor that wore it — unplug a DP-1, plug in another, and the new head
    /// is DP-1 again — and a name-keyed entry left behind by the old one kept
    /// the name: every new client for the new monitor was refused for ever,
    /// and `changed` matched by name so the stale control received mode events
    /// about a screen it did not own. Identity keys make a replugged head a
    /// new output, and [`Self::output_gone`] reaps the entry of the one that
    /// went.
    // Hashing `Output` hashes the `Arc` behind it, which never moves: the
    // interior mutability clippy sees in there cannot change a key.
    #[allow(clippy::mutable_key_type)]
    controls: HashMap<Output, ZwlrOutputPowerV1>,
}

impl OutputPowerState {
    pub fn new<D>(display: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwlrOutputPowerManagerV1, ()> + 'static,
    {
        display.create_global::<D, ZwlrOutputPowerManagerV1, _>(VERSION, ());
        Self::default()
    }

    /// Tell whoever is watching that a monitor changed.
    ///
    /// The idle timer turns screens off on its own, and a client holding a
    /// control is entitled to know without asking.
    pub fn changed(&self, output: &Output, on: bool) {
        let Some(control) = self.controls.get(output) else {
            return;
        };
        control.mode(if on { Mode::On } else { Mode::Off });
    }

    /// A head went away: drop the control still held for its name and tell
    /// whoever held it.
    ///
    /// Called from `output_removed`. Entries used to leave this map only when
    /// the client destroyed its control object, so a long-lived client — a
    /// settings panel keeps its control for the life of the session — held a
    /// name across unplug and replug. `failed` is what the protocol has for
    /// "this control is finished", and dropping the entry means its `set_mode`
    /// requests stop answering for hardware that is no longer there.
    ///
    /// By name, because `output_removed` is handed the name. That is safe
    /// here: it runs for the head that is going, names are unique among live
    /// heads, and the pass that creates a replacement names it after this one
    /// has been reaped — so no live control can be caught by it.
    pub fn output_gone(&mut self, name: &str) {
        self.forget(name, None);
    }

    /// Fail and drop every control of `name`'s except one held against `keep`.
    ///
    /// `keep` is the head taking the name over when a genuinely new `Output`
    /// reuses one a dead head left behind: the stale control is told and
    /// dropped rather than left failing every future client, which is the
    /// replace-and-fail-the-old answer `gamma` has always had to a second
    /// claimant. The same-Output case is not this — it is refused in the
    /// request handler, as the protocol says.
    fn forget(&mut self, name: &str, keep: Option<&Output>) {
        for held in stale_controls(self.controls.keys().cloned(), name, keep) {
            if let Some(control) = self.controls.remove(&held) {
                control.failed();
            }
        }
    }
}

/// Which held controls a removal or a takeover has to fail.
///
/// `keep` is the head taking the name over: everything else wearing the name
/// is a control for hardware that is no longer there. Kept as a free function
/// over real [`Output`]s — which are constructible without a display — so the
/// rule can be exercised in a unit test; the caller only carries it out.
fn stale_controls(
    held: impl Iterator<Item = Output>,
    name: &str,
    keep: Option<&Output>,
) -> Vec<Output> {
    held.filter(|held| Some(held) != keep && held.name() == name)
        .collect()
}

/// An `Output` with no screen behind it, for a control object that exists only
/// to be failed.
///
/// A `ZwlrOutputPowerV1` that is created has to be initialised before its
/// request handler returns — wayland-backend treats an unbound `New` id as a
/// fatal bug — and the protocol's `failed` event carries no payload, so the
/// name here is never seen by anyone.
fn unbacked_output() -> Output {
    Output::new(
        "gone".to_owned(),
        smithay::output::PhysicalProperties {
            size: (0, 0).into(),
            subpixel: smithay::output::Subpixel::Unknown,
            make: String::new(),
            model: String::new(),
            serial_number: String::new(),
        },
    )
}

/// What a control object knows.
#[derive(Debug)]
pub struct ControlData {
    pub output: Output,
}

impl<D> GlobalDispatch<ZwlrOutputPowerManagerV1, (), D> for OutputPowerState
where
    D: GlobalDispatch<ZwlrOutputPowerManagerV1, ()>
        + Dispatch<ZwlrOutputPowerManagerV1, ()>
        + Dispatch<ZwlrOutputPowerV1, ControlData>
        + OutputPowerHandler
        + 'static,
{
    /// Turning a monitor off is a whole-session action, not an application
    /// one: a sandboxed client is not told the global exists.
    fn can_view(client: Client, _global_data: &()) -> bool {
        trusted_native(&client)
    }

    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrOutputPowerManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }
}

impl<D> Dispatch<ZwlrOutputPowerManagerV1, (), D> for OutputPowerState
where
    D: Dispatch<ZwlrOutputPowerManagerV1, ()>
        + Dispatch<ZwlrOutputPowerV1, ControlData>
        + OutputPowerHandler
        + 'static,
{
    fn request(
        state: &mut D,
        client: &Client,
        _manager: &ZwlrOutputPowerManagerV1,
        request: zwlr_output_power_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        let zwlr_output_power_manager_v1::Request::GetOutputPower { id, output } = request else {
            return;
        };

        // Every `New` id has to be initialised before this returns, refused
        // paths included: wayland-backend treats an id the handler left
        // unbound as a fatal bug. `can_view` keeps a sandboxed client from
        // binding the manager in the first place, but it does not run per
        // request, so the trust decision is repeated here — and its refusal
        // binds the object and fails it instead of returning early. No control
        // is registered either way.
        if !trusted_native(client) {
            tracing::debug!("output-power: ignoring a request from a sandboxed client");
            let control = data_init.init(
                id,
                ControlData {
                    output: unbacked_output(),
                },
            );
            control.failed();
            return;
        }

        let Some(output) = Output::from_resource(&output) else {
            // The monitor went between the client looking it up and asking.
            // There is no error on the manager for it, so the control is
            // created and immediately failed.
            let control = data_init.init(
                id,
                ControlData {
                    output: unbacked_output(),
                },
            );
            control.failed();
            return;
        };

        let name = output.name();
        let on = state.output_power(&output);
        let control = data_init.init(
            id,
            ControlData {
                output: output.clone(),
            },
        );

        // A head that took this name over from one that went without being
        // reaped: the stale control is failed and dropped — gamma's
        // replace-and-fail-the-old — so its holder knows to ask again and the
        // name is free for the monitor that now wears it.
        state.output_power_state().forget(&name, Some(&output));

        // Someone already has this monitor. The newcomer is told rather than
        // left waiting for a mode event that will go to the other client. The
        // test is Output identity, so a control left over from a dead head of
        // the same name cannot reach across and refuse this one.
        if state.output_power_state().controls.contains_key(&output) {
            control.failed();
            return;
        }

        // The state it is in, before anything is asked of it.
        control.mode(if on { Mode::On } else { Mode::Off });
        state
            .output_power_state()
            .controls
            .insert(output, control.clone());
    }
}

impl<D> Dispatch<ZwlrOutputPowerV1, ControlData, D> for OutputPowerState
where
    D: Dispatch<ZwlrOutputPowerV1, ControlData> + OutputPowerHandler + 'static,
{
    fn request(
        state: &mut D,
        client: &Client,
        control: &ZwlrOutputPowerV1,
        request: zwlr_output_power_v1::Request,
        data: &ControlData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        if !trusted_native(client) {
            tracing::debug!("output-power: ignoring a mode request from a sandboxed client");
            return;
        }
        let zwlr_output_power_v1::Request::SetMode { mode } = request else {
            return;
        };
        let Ok(mode) = mode.into_result() else {
            return;
        };

        // Not from a client that lost the output to someone else.
        if state.output_power_state().controls.get(&data.output) != Some(control) {
            return;
        }

        // A locked session answers with the mode it already has, unchanged:
        // carrying the request out would DPMS-toggle a head behind the lock
        // screen, which the IPC path refuses the same change for (`apply.rs`).
        // The client is told the truth (the current mode) rather than the mode
        // it asked for, so it does not believe the screen is off when it is not.
        if state.session_locked() {
            tracing::debug!("refusing an output-power change while the session is locked");
            let now = state.output_power(&data.output);
            control.mode(if now { Mode::On } else { Mode::Off });
            return;
        }

        let on = mode == Mode::On;
        state.set_output_power(&data.output, on);
        // Confirmed rather than assumed: the protocol says the compositor
        // reports the mode it ended up in, and a display that refused is a
        // display the client should not be told is off.
        let now = state.output_power(&data.output);
        control.mode(if now { Mode::On } else { Mode::Off });
    }

    fn destroyed(
        state: &mut D,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        control: &ZwlrOutputPowerV1,
        data: &ControlData,
    ) {
        let managed = state.output_power_state();
        if managed.controls.get(&data.output) == Some(control) {
            managed.controls.remove(&data.output);
        }
        // The monitor is left as it is. A client that turned a screen off and
        // exited meant it — this is not a lease, and turning it back on would
        // undo the one thing the client was asked to do.
    }
}

/// Wire the dispatch into a compositor state.
#[macro_export]
macro_rules! delegate_output_power {
    ($ty:ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::output_power_management::v1::server::zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1: ()
        ] => $crate::output_power::OutputPowerState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::output_power_management::v1::server::zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1: ()
        ] => $crate::output_power::OutputPowerState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::output_power_management::v1::server::zwlr_output_power_v1::ZwlrOutputPowerV1: $crate::output_power::ControlData
        ] => $crate::output_power::OutputPowerState);
    };
}

#[cfg(test)]
mod tests {
    use super::{
        blank_step, effective_output_power, power_step, stale_controls, Output, PowerStep,
    };

    /// An `Output` with a name and nothing behind it — enough for the parts of
    /// this module that key by identity and by name, and constructible without
    /// a display.
    fn head(name: &str) -> Output {
        Output::new(
            name.to_owned(),
            smithay::output::PhysicalProperties {
                size: (0, 0).into(),
                subpixel: smithay::output::Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        )
    }

    /// The body of one method in another source file of this module, from its
    /// signature to the next item. Used for the wiring that needs a
    /// `ViewportState` or a DRM device to run.
    fn method_body<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("{signature} in the source"));
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        &rest[..end]
    }

    /// The four combinations the backend gate can see: a session blank has to
    /// win over a client's On, and a client's Off has to stay Off when the
    /// blank lifts.
    #[test]
    fn a_session_blank_overrides_a_client_requested_on() {
        assert!(effective_output_power(true, false));
        assert!(!effective_output_power(true, true));
        assert!(!effective_output_power(false, false));
        assert!(!effective_output_power(false, true));
    }

    /// A watcher asked for off and then for on: the two commit in the order
    /// they arrived, and each is announced where it happened. A sequence that
    /// coalesced across the turn, or applied the last request first, would
    /// leave the panel dark while the client had been told it was lit.
    #[test]
    fn an_off_then_on_sequence_commits_in_order() {
        let mut on = true;
        let mut steps = Vec::new();
        let mut announced = Vec::new();
        for request in [false, true] {
            let step = power_step(on, request);
            if step.commits() {
                on = request;
                announced.push(effective_output_power(on, false));
            }
            steps.push(step);
        }

        assert_eq!(
            steps,
            [PowerStep::Off, PowerStep::On],
            "off first, then on, in that order"
        );
        assert_eq!(
            announced,
            [false, true],
            "the watcher hears off before it hears on"
        );
        assert!(on, "the state that stands is the last request");
    }

    /// The same Off twice is one transition. The second request finds the gate
    /// where it asked for it, so it commits nothing — no buffer reset, no
    /// render — and announces nothing. Two clients agreeing, or a lid script
    /// repeating itself, must not read as a power cycle.
    #[test]
    fn a_duplicate_off_request_is_coalesced() {
        let mut on = true;
        let first = power_step(on, false);
        assert_eq!(first, PowerStep::Off);
        assert!(first.commits());
        on = false;

        let second = power_step(on, false);
        assert_eq!(second, PowerStep::Coalesced);
        assert!(!second.commits(), "a duplicate must not be carried out");
        assert!(!second.turns_on());

        // And the same rule from the other side: repeating a wake that has
        // already happened is not a second redraw.
        assert_eq!(power_step(true, true), PowerStep::Coalesced);
        assert_eq!(power_step(false, true), PowerStep::On);
    }

    /// Input during a standby: the blank gate is the one that moves, and it
    /// moves once however many events arrive in the burst. The head's own
    /// switch is untouched by the wake — a monitor a client turned off stays
    /// off, because the session blank lifting is not an excuse to undo a
    /// deliberate request.
    #[test]
    fn an_input_during_standby_restores_the_output_exactly_once() {
        let mut blanked = true;
        assert!(
            !effective_output_power(true, blanked),
            "a standby reads as off to a watcher"
        );

        let steps: Vec<PowerStep> = (0..3)
            .map(|_| {
                let step = blank_step(blanked, true);
                if step.commits() {
                    blanked = false;
                }
                step
            })
            .collect();
        assert_eq!(
            steps,
            [PowerStep::On, PowerStep::Coalesced, PowerStep::Coalesced],
            "three events in the burst, one wake"
        );
        assert!(effective_output_power(true, blanked));

        // The step and the gate the backend actually skips on have to agree,
        // or the wake is decided on one state and drawn against another.
        for blanked in [false, true] {
            let lit = effective_output_power(true, blanked);
            let wake = blank_step(blanked, true);
            assert_eq!(
                wake.turns_on(),
                !lit,
                "a wake is real exactly when the panel is dark"
            );
            assert_eq!(wake.commits(), !lit, "and it commits exactly then");
            assert_eq!(
                blank_step(blanked, false).commits(),
                lit,
                "the sleep is needed exactly when the panel is lit"
            );
        }

        // A head a client switched off under a live session is not woken by
        // input: `blanked` is false and `powered` is false, and the step is
        // taken against the blank gate alone.
        assert!(!effective_output_power(false, false));
        assert_eq!(blank_step(false, true), PowerStep::Coalesced);
    }

    /// A head is going away while a request for it is still in flight. Two
    /// things have to hold: the request cannot find a surface, so nothing is
    /// committed and no mode is announced for hardware that is gone; and the
    /// control left behind for the dead head is failed and dropped by
    /// identity, so the head that takes the name over is not caught by it.
    #[test]
    fn a_removed_head_is_reaped_without_touching_the_replacement() {
        let old = head("DP-1");
        let replacement = head("DP-1");
        let other = head("DP-2");
        assert_ne!(old, replacement, "a replugged head is a new Output");

        let mut held = vec![old.clone(), other.clone()];
        assert_eq!(
            stale_controls(held.clone().into_iter(), "DP-1", None),
            vec![old.clone()],
            "removal takes the dead head's control and nothing else"
        );

        held.push(replacement.clone());
        assert_eq!(
            stale_controls(held.clone().into_iter(), "DP-1", Some(&replacement)),
            vec![old.clone()],
            "a takeover fails the old control, never the head wearing the name"
        );
        assert!(
            stale_controls(held.into_iter(), "DP-3", None).is_empty(),
            "a removal for a name with no control fails nothing"
        );
    }

    /// The bug this guards is not reachable without two plugs of the same
    /// connector: controls keyed by name and reaped only when the client
    /// destroyed its object. A settings panel holds its control for the
    /// session, so after unplug plus replug the stale entry refused every new
    /// client for the new monitor and `changed` matched it by name, sending it
    /// events about a screen it did not own. The wayland objects cannot be
    /// built in a unit test, so — like the blank-path guard in
    /// `output_control_tests` — the wiring is checked against this source.
    #[test]
    fn a_replugged_head_is_not_held_again_by_the_old_control() {
        let source = include_str!("output_power.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        assert!(
            source.contains("controls: HashMap<Output, ZwlrOutputPowerV1>"),
            "controls must be keyed by Output identity, not by name"
        );
        assert!(
            source.contains("pub fn output_gone(&mut self, name: &str)"),
            "head removal has to drop the control left behind for the name"
        );
        assert!(
            source.contains("state.output_power_state().forget(&name, Some(&output))"),
            "a new Output reusing a name must fail the stale control, gamma-style"
        );
        assert!(
            source.contains("controls.get(&data.output) != Some(control)"),
            "ownership has to be tested by Output identity, not by name"
        );
    }

    /// The two paths that move a power gate cannot be run here — one needs a
    /// `ViewportState`, the other a DRM head — so their shape is checked
    /// against the sources: both decide through the shared step, both commit
    /// before they announce, and the head path looks its surface up by
    /// identity before anything is written.
    #[test]
    fn the_power_paths_commit_through_the_shared_step() {
        let state = include_str!("state.rs");
        let state = state.split("#[cfg(test)]").next().unwrap_or(state);
        let power = method_body(state, "pub fn set_output_power");
        let at = |needle: &str| {
            power
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} in set_output_power"))
        };

        assert!(
            power.contains("power_step(surface.powered, on)"),
            "a client's request has to be decided by the shared step"
        );
        assert!(
            power.contains("if !step.commits()"),
            "a duplicate request must return before it is carried out"
        );
        assert!(
            power.contains("if step.turns_on()"),
            "the wake branch has to be the On step, not a second copy of the test"
        );
        assert!(
            at("surface.output == *output") < at("power_step("),
            "the surface is found by identity before the request is decided"
        );
        assert!(
            at("power_step(") < at("surface.powered = on"),
            "the step is decided before the committed state is written"
        );
        assert!(
            at("surface.powered = on") < at("output_power_state.changed("),
            "a watcher is told after the change it is told about"
        );

        let controls = include_str!("state/output_controls.rs");
        let controls = controls.split("#[cfg(test)]").next().unwrap_or(controls);
        let blank = method_body(controls, "pub fn set_outputs_enabled");
        assert!(
            blank.contains("blank_step(udev.blanked, enabled)"),
            "the session blank has to be decided by the shared step, right way up"
        );
        assert!(
            blank.contains("if !step.commits()"),
            "a second wake in one burst must return before resetting buffers"
        );
        assert!(
            blank.contains("if step.turns_on()"),
            "the wake branch has to be the On step"
        );
        assert!(
            blank.contains("output_power_state.changed("),
            "a blank or a wake has to be announced"
        );
    }
}
