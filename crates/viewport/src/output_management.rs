// SPDX-License-Identifier: GPL-3.0-or-later
//
// wlr-output-management-v1: monitor configuration by a client.
//
// This is what kanshi, wlr-randr, wdisplays and nwg-displays speak. Without it
// the only way to move a monitor is the config file and the shell's own IPC,
// which no existing tool knows about — so a laptop docking and undocking has
// nothing watching for it.
//
// Smithay implements none of it, so the dispatch is here; the bindings come
// from wayland-protocols-wlr, which Smithay re-exports.
//
// The protocol is a two-way conversation rather than a set of properties. The
// compositor advertises every head and every mode as its own object, stamped
// with a serial. A client builds a configuration against that serial and asks
// to test or apply it, and a configuration built against a serial that has
// since moved on is cancelled rather than applied — the client was configuring
// a layout that no longer exists, which is exactly what happens when a monitor
// is unplugged while its settings dialogue is open.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::state::trusted_native;

use smithay::output::{Mode as OutputMode, Output};
use smithay::reexports::wayland_protocols_wlr::output_management::v1::server::{
    zwlr_output_configuration_head_v1::{self, ZwlrOutputConfigurationHeadV1},
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, AdaptiveSyncState, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};
use smithay::reexports::wayland_server::protocol::wl_output;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::utils::{Logical, Physical, Point, Size, Transform};
use viewport_ipc::event::VrrMode;

/// The protocol version implemented.
///
/// 4 rather than 3 because that is where `adaptive_sync` arrived, and a client
/// that cannot see variable refresh will happily write a configuration that
/// turns it off without meaning to.
pub(crate) const VERSION: u32 = 4;

/// The furthest any edge of the logical layout may be from the origin.
///
/// Positions arrive as bare `i32`s. The layout's own arithmetic — most
/// sharply the pointer clamp's `origin.loc + origin.size` — adds them
/// together in `i32`, so a position allowed to sit at either end of the
/// range turns a later pointer move into an overflow. Keeping every accepted
/// layout inside this bound leaves an enormous virtual desktop while making
/// those sums safe; a million pixels is far past any real arrangement.
pub const MAX_LAYOUT_COORD: i32 = 1 << 20;

/// The largest edge a client may ask for in `set_custom_mode`.
///
/// The protocol's `int` is the only other limit. A custom mode becomes a
/// framebuffer size and a modeline downstream, where a value near `i32::MAX`
/// either overflows before it gets there or is refused far too late.
///
/// It is also the largest edge the whole layout may span: the shell paints
/// every output into one buffer, so a desk wider than this is no more
/// allocatable than a mode of the same width ([`layout_extent_ok`]).
pub const MAX_MODE_DIM: i32 = 16384;

/// The largest pixel count a client may ask for in `set_custom_mode`.
///
/// 64 Mi-pixels is well past 8K (about 33 Mi-pixels) and keeps
/// `width * height` in a range every downstream byte-count calculation can
/// hold.
pub const MAX_MODE_PIXELS: i64 = 1 << 26;

/// The largest refresh rate, in millihertz, a client may ask for in
/// `set_custom_mode`.
///
/// 1000 Hz is well past any panel made; without a bound `i32::MAX` is stored
/// and, where no known-mode check refuses it downstream (nested/headless),
/// propagated as a real mode.
pub const MAX_CUSTOM_REFRESH: i32 = 1_000_000;

/// The largest scale an output may carry, from either configuration path.
///
/// A scale divides the logical layout and multiplies every cursor, icon and
/// scaled buffer. `f64` itself is the only bound a finite positive value
/// leaves, and `1e300` is finite: it collapses the output's geometry to one
/// pixel and overflows the cursor load — `cursor.rs` sizes its buffers from
/// the scale — long after the client that asked has been told the
/// configuration applied.
///
/// 8.0 is the same ceiling `config::MAX_XWAYLAND_SCALE` puts on XWayland's
/// integer scale, and far past the 1.0–4.0 fractional scales real panels use.
pub const MAX_OUTPUT_SCALE: f64 = 8.0;

/// Whether `scale` is a scale an output can actually carry.
///
/// Finite as well as bounded: `NaN <= MAX_OUTPUT_SCALE` is false, but a
/// NaN scale poisons every `fractional_scale` computation for the output, so
/// the order of the checks here is deliberate rather than incidental.
pub(crate) fn output_scale_ok(scale: f64) -> bool {
    scale.is_finite() && scale > 0.0 && scale <= MAX_OUTPUT_SCALE
}

/// What an output looks like to a client, gathered before any resource is
/// touched so the advertising code has no reason to reach into the compositor.
#[derive(Debug, Clone)]
pub struct Head {
    pub output: Output,
    pub enabled: bool,
    pub position: Point<i32, Logical>,
    /// The head's own VRR policy, kept as a policy rather than a yes/no.
    ///
    /// The protocol's `adaptive_sync` is one bit and cannot say `fullscreen`,
    /// so the wire answer is derived from this. What made the bit insufficient
    /// is the revert: it snapshots these heads, and a snapshot that flattened
    /// `fullscreen` to `true` came back as `always`, replacing the user's
    /// policy permanently on a change that had nothing to do with VRR.
    pub vrr: VrrMode,
}

/// One head's worth of a configuration a client has built.
#[derive(Debug, Clone, Default)]
pub struct HeadChange {
    /// Which output. Named rather than held, because between building the
    /// configuration and applying it the output may be gone.
    pub name: String,
    /// `false` for `disable_head`.
    pub enabled: bool,
    pub mode: Option<OutputMode>,
    /// Whether the mode came from `set_custom_mode` rather than a mode object
    /// the compositor advertised. A custom mode may simply not work, and that
    /// is a different kind of failure from a mode that was offered.
    pub custom_mode: bool,
    pub position: Option<Point<i32, Logical>>,
    pub transform: Option<Transform>,
    pub scale: Option<f64>,
    /// The exact VRR policy asked for, for a change that knows one: the revert
    /// snapshots a head's own [`VrrMode`], which `adaptive_sync` cannot carry.
    /// A client configuration leaves this `None` and speaks the boolean below.
    pub vrr: Option<VrrMode>,
    pub adaptive_sync: Option<bool>,
}

impl HeadChange {
    /// The VRR policy this change asks for, whatever form it was written in.
    ///
    /// `vrr` is the policy itself and wins; `adaptive_sync` is the protocol's
    /// one bit, which is the best a client can say and only ever means
    /// `always`/`off`. Resolving the two here rather than at the apply site is
    /// what keeps a revert from rewriting `fullscreen` as `always`: the
    /// boolean is the fallback for a change that has no policy to state, not a
    /// translation of one.
    pub fn vrr_policy(&self) -> Option<VrrMode> {
        self.vrr.or(self.adaptive_sync.map(|enabled| {
            if enabled {
                VrrMode::Always
            } else {
                VrrMode::Off
            }
        }))
    }
}

impl Head {
    /// The configuration that puts this head back exactly as it is now.
    ///
    /// The undo snapshot: mode, position, transform, scale and — in `vrr`
    /// rather than in the protocol's boolean — the head's own VRR policy, so
    /// restoring it does not turn `fullscreen` into `always`.
    pub fn as_change(&self) -> HeadChange {
        let mode = self.output.current_mode();
        HeadChange {
            name: self.output.name(),
            enabled: self.enabled,
            mode,
            // Whether going back would mean programming a modeline the
            // connector never offered. It cannot, for a mode the connector is
            // driving right now — but the field is what
            // `apply_output_configuration` uses to tell a mode that may not
            // work from one that is known to, and answering it from the list
            // rather than assuming keeps the restore honest on a nested
            // backend, where custom modes are real.
            custom_mode: mode.is_some_and(|mode| !self.output.modes().contains(&mode)),
            position: Some(self.position),
            transform: Some(self.output.current_transform()),
            scale: Some(self.output.current_scale().fractional_scale()),
            vrr: Some(self.vrr),
            adaptive_sync: None,
        }
    }
}

/// What the compositor has to be able to do for a configuration to apply.
pub trait OutputManagementHandler {
    fn output_management_state(&mut self) -> &mut OutputManagementState;

    /// Whether the session is locked, so a configuration is refused rather
    /// than applied behind the lock screen.
    ///
    /// The IPC path refuses output changes while locked (`apply.rs`); the
    /// Wayland dispatch never passes through it, so it asks here instead.
    /// `Test` is gated as well as `Apply`: a test that reports success for a
    /// change the lock would refuse is a lie the client then acts on.
    fn session_locked(&mut self) -> bool {
        false
    }

    /// Carry out — or merely check — a configuration.
    ///
    /// Returning `false` fails the configuration, which is what a client shows
    /// as "could not apply". A test must not change anything.
    fn apply_output_configuration(&mut self, changes: &[HeadChange], test_only: bool) -> bool;

    /// The outputs as the protocol needs to see them.
    ///
    /// On the handler because a client that has just bound is told everything
    /// from inside the dispatch, where there is nowhere else to get it.
    fn current_heads(&mut self) -> Vec<Head>;
}

/// Per-manager bookkeeping: the objects handed to one client.
#[derive(Debug, Default)]
struct ManagerData {
    /// Every head and mode object created for this manager, so they can be
    /// finished before a fresh set is sent.
    heads: Vec<ZwlrOutputHeadV1>,
    modes: Vec<ZwlrOutputModeV1>,
    /// Whether the client has said `stop`.
    stopped: bool,
    /// Live configurations created through this manager.
    ///
    /// Bounded by `MAX_LIVE_CONFIGURATIONS`: a client that creates them in a
    /// loop without destroying or applying holds a `ConfigurationData` (a
    /// `Vec` and two mutexes) per object until it disconnects.
    configurations: usize,
}

/// The most live configurations one manager may hold at once.
const MAX_LIVE_CONFIGURATIONS: usize = 32;

/// The most live managers one client may hold.
///
/// The protocol gives a client one; a second bind is either a toolkit quirk or
/// a loop. Without this cap each bind added a manager entry, and with it a head
/// and a mode object for every output, to a `Vec` that was pruned only when an
/// output changed — something a client is not required to cause.
const MAX_MANAGERS_PER_CLIENT: usize = 8;

/// Whether a manager entry still deserves the head and mode objects recorded
/// against it.
///
/// Split out of the `retain` so the predicate can be tested without a Wayland
/// connection: a client that disconnects leaves its resource dead, and one
/// that says `stop` has said it will send no more configurations.
fn manager_entry_is_live(alive: bool, stopped: bool) -> bool {
    alive && !stopped
}

/// Whether a client already holds the cap and this bind has to evict.
fn manager_cap_reached(live_for_client: usize) -> bool {
    live_for_client >= MAX_MANAGERS_PER_CLIENT
}

/// The global, and everything advertised through it.
#[derive(Debug, Default)]
pub struct OutputManagementState {
    /// Bumped on every `done`. A configuration built against an older one is
    /// cancelled.
    serial: u32,
    managers: Vec<(ZwlrOutputManagerV1, Arc<Mutex<ManagerData>>)>,
}

impl OutputManagementState {
    pub fn new<D>(display: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwlrOutputManagerV1, ()> + 'static,
    {
        display.create_global::<D, ZwlrOutputManagerV1, _>(VERSION, ());
        Self::default()
    }

    /// Forget managers whose client has gone or which have said `stop`.
    ///
    /// A manager whose client has disconnected leaves its resource dead, and
    /// one that said `stop` is not written to again; either way the entry and
    /// everything recorded against it are stale. `advertise` used to be the
    /// only place this ran, and an output change is not something a client has
    /// to bring about, so the entry stayed until a monitor was replugged.
    fn prune_managers(&mut self) {
        self.managers.retain(|(manager, data)| {
            manager_entry_is_live(
                manager.is_alive(),
                crate::dbus_util::lock_unpoisoned(data).stopped,
            )
        });
    }

    /// Tell every client what the outputs are now.
    ///
    /// Everything is torn down and re-sent rather than diffed. A diff is what
    /// the protocol is shaped for, but it is also where this goes wrong
    /// quietly: a head whose mode list changed and whose object was reused
    /// leaves a client holding a mode that no longer exists, and it will
    /// happily configure it. Re-advertising is a handful of messages when a
    /// monitor is plugged in, and nothing at all when nothing changes, because
    /// nothing calls this then.
    pub fn advertise<D>(&mut self, dh: &DisplayHandle, heads: &[Head])
    where
        D: Dispatch<ZwlrOutputHeadV1, HeadData> + Dispatch<ZwlrOutputModeV1, ModeData> + 'static,
    {
        self.serial = self.serial.wrapping_add(1);
        // Zero is not a serial a client would ever be handed, so it stays free
        // to mean "never advertised" if this ever wraps.
        if self.serial == 0 {
            self.serial = 1;
        }

        // A manager whose client has gone, or which said stop, is not written
        // to again.
        self.prune_managers();

        let serial = self.serial;
        for (manager, data) in &self.managers {
            send_heads::<D>(dh, manager, data, heads, serial);
        }
    }

    /// Tell one manager the current state, and no other.
    ///
    /// For a client that has just bound: it knows nothing and has no
    /// configuration in flight, so it is given the state at the serial already
    /// current. Re-advertising to everyone here — which is what `advertise`
    /// does — finished and rebuilt every other client's head objects and
    /// cancelled the configuration one of them was holding, for a manager that
    /// had changed nothing.
    fn advertise_to<D>(
        &mut self,
        dh: &DisplayHandle,
        manager: &ZwlrOutputManagerV1,
        data: &Arc<Mutex<ManagerData>>,
        heads: &[Head],
    ) where
        D: Dispatch<ZwlrOutputHeadV1, HeadData> + Dispatch<ZwlrOutputModeV1, ModeData> + 'static,
    {
        if self.serial == 0 {
            self.serial = 1;
        }
        let serial = self.serial;
        send_heads::<D>(dh, manager, data, heads, serial);
    }

    /// Whether a configuration built against `serial` is still describing the
    /// world as it is.
    fn current(&self, serial: u32) -> bool {
        self.serial == serial
    }
}

/// Send one manager the whole head list, at `serial`.
fn send_heads<D>(
    dh: &DisplayHandle,
    manager: &ZwlrOutputManagerV1,
    data: &Arc<Mutex<ManagerData>>,
    heads: &[Head],
    serial: u32,
) where
    D: Dispatch<ZwlrOutputHeadV1, HeadData> + Dispatch<ZwlrOutputModeV1, ModeData> + 'static,
{
    let Some(client) = manager.client() else {
        return;
    };
    let mut data = crate::dbus_util::lock_unpoisoned(data);

    // Old objects first. A client is told they are gone before it is shown
    // their replacements, or it cannot tell which set it is looking at.
    for mode in data.modes.drain(..) {
        mode.finished();
    }
    for head in data.heads.drain(..) {
        head.finished();
    }

    for entry in heads {
        let Ok(head) = client.create_resource::<ZwlrOutputHeadV1, HeadData, D>(
            dh,
            manager.version(),
            HeadData {
                name: entry.output.name(),
            },
        ) else {
            continue;
        };
        manager.head(&head);
        let modes = advertise_head::<D>(dh, &client, manager, &head, entry);
        data.modes.extend(modes);
        data.heads.push(head);
    }

    manager.done(serial);
}

/// Forget one manager entry, telling its client its objects are gone first.
///
/// `finished` on the manager, its heads and its modes is the protocol's "this
/// is the last thing you hear through these", and is what `advertise` already
/// sends before re-sending a fresh set. Here it is what lets the cap retire a
/// manager without leaving the client holding resources that look alive while
/// the compositor keeps no bookkeeping for them.
fn retire_manager(manager: &ZwlrOutputManagerV1, data: &Arc<Mutex<ManagerData>>) {
    {
        let mut data = crate::dbus_util::lock_unpoisoned(data);
        for mode in data.modes.drain(..) {
            mode.finished();
        }
        for head in data.heads.drain(..) {
            head.finished();
        }
    }
    manager.finished();
}

/// Send one head's state, and the mode objects it needs.
fn advertise_head<D>(
    dh: &DisplayHandle,
    client: &Client,
    manager: &ZwlrOutputManagerV1,
    head: &ZwlrOutputHeadV1,
    entry: &Head,
) -> Vec<ZwlrOutputModeV1>
where
    D: Dispatch<ZwlrOutputModeV1, ModeData> + 'static,
{
    let output = &entry.output;
    let properties = output.physical_properties();

    head.name(output.name());
    head.description(output.description());
    // Millimetres, and zero means unknown — which is what a virtual output
    // has, and what a display that does not say gives us.
    head.physical_size(properties.size.w, properties.size.h);
    if manager.version() >= 2 {
        head.make(properties.make.clone());
        head.model(properties.model.clone());
        // Not carried by Smithay's Output, and an empty string is the
        // protocol's way of saying so. Inventing one would make two identical
        // monitors indistinguishable to a client that keys its profiles on it,
        // which is worse than telling it there is nothing to key on.
        head.serial_number(String::new());
    }

    // The current mode has to be among the advertised ones: `current_mode`
    // names an object, and a mode the compositor is scanning out but never
    // offered leaves a client unable to say "leave it as it is".
    let current = output.current_mode();
    let mut all = output.modes();
    if let Some(current) = current {
        if !all.contains(&current) {
            all.push(current);
        }
    }
    let preferred = output.preferred_mode();

    let mut objects = Vec::new();
    let mut current_object = None;
    for mode in all {
        let Ok(object) = client.create_resource::<ZwlrOutputModeV1, ModeData, D>(
            dh,
            manager.version(),
            ModeData { mode },
        ) else {
            continue;
        };
        head.mode(&object);
        object.size(mode.size.w, mode.size.h);
        // Millihertz, as the protocol and Smithay both count it.
        object.refresh(mode.refresh);
        if preferred == Some(mode) {
            object.preferred();
        }
        if current == Some(mode) {
            current_object = Some(object.clone());
        }
        objects.push(object);
    }

    head.enabled(entry.enabled as i32);
    // Everything below describes a head that is on. The protocol says a
    // disabled head sends none of it, and a client that is told the position
    // of a monitor that is off will draw it in its layout.
    if entry.enabled {
        if let Some(object) = current_object {
            head.current_mode(&object);
        }
        head.position(entry.position.x, entry.position.y);
        head.transform(output.current_transform().into());
        head.scale(output.current_scale().fractional_scale());
        if manager.version() >= 4 {
            // The wire has one bit, so this is the only place the policy is
            // legitimately reduced: `fullscreen` and `game_or_video` both mean
            // "adaptive sync may be on". Nothing reads the answer back — the
            // head itself keeps the mode it came from.
            head.adaptive_sync(if entry.vrr != VrrMode::Off {
                AdaptiveSyncState::Enabled
            } else {
                AdaptiveSyncState::Disabled
            });
        }
    }

    objects
}

/// What a head object knows: which output it is.
#[derive(Debug, Clone)]
pub struct HeadData {
    pub name: String,
}

/// What a mode object knows.
#[derive(Debug, Clone)]
pub struct ModeData {
    pub mode: OutputMode,
}

/// A configuration a client is building.
#[derive(Debug)]
pub struct ConfigurationData {
    /// The serial it was built against.
    serial: u32,
    /// The manager this configuration was created through, so destroying it
    /// can hand its live-configuration slot back.
    manager: ZwlrOutputManagerV1,
    /// Whether creation counted this configuration against its manager's
    /// live-configuration cap. A refused (sandboxed or over-cap) configuration
    /// is inited-and-failed without a slot, so its destroy must not take one
    /// from a counted sibling — and `used` cannot say so, because an applied
    /// configuration is counted *and* used.
    counted: bool,
    changes: Mutex<Vec<HeadChange>>,
    /// Set by `apply` or `test`, because either may only happen once.
    used: Mutex<bool>,
}

/// One head inside a configuration.
///
/// The changes live in the configuration rather than here, keyed by name, so
/// that applying does not have to walk a set of child objects that may have
/// been destroyed.
#[derive(Debug)]
pub struct ConfigurationHeadData {
    configuration: ZwlrOutputConfigurationV1,
    name: String,
}

impl<D> GlobalDispatch<ZwlrOutputManagerV1, (), D> for OutputManagementState
where
    D: GlobalDispatch<ZwlrOutputManagerV1, ()>
        + Dispatch<ZwlrOutputManagerV1, ()>
        + Dispatch<ZwlrOutputHeadV1, HeadData>
        + Dispatch<ZwlrOutputModeV1, ModeData>
        + Dispatch<ZwlrOutputConfigurationV1, ConfigurationData>
        + Dispatch<ZwlrOutputConfigurationHeadV1, ConfigurationHeadData>
        + OutputManagementHandler
        + 'static,
{
    fn can_view(client: Client, _global_data: &()) -> bool {
        // Output management can move monitors, change their modes and turn
        // them off. A sandboxed client has no business doing any of that,
        // exactly as it has no business reaching screencopy; the portal and
        // the desktop shell remain the ways to ask.
        client
            .get_data::<crate::state::ClientState>()
            .is_none_or(|data| data.security_context.is_none())
    }

    fn bind(
        state: &mut D,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<ZwlrOutputManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, ());
        let data = Arc::new(Mutex::new(ManagerData::default()));
        {
            let managed = state.output_management_state();
            // The cleanup `advertise` does, run here too: a client can bind
            // many managers without any output ever changing, and each entry
            // holds a head and a mode object for every output.
            managed.prune_managers();

            // One manager per client is the protocol's shape; the cap is for
            // the client that binds in a loop. Pruning above means this counts
            // live resources only, and the oldest entry this client owns is the
            // one retired, so the list cannot grow further.
            let client_id = client.id();
            let same_client = |other: &ZwlrOutputManagerV1| {
                other.client().is_some_and(|owner| owner.id() == client_id)
            };
            let live_for_client = managed
                .managers
                .iter()
                .filter(|(other, _)| same_client(other))
                .count();
            if manager_cap_reached(live_for_client) {
                if let Some(index) = managed
                    .managers
                    .iter()
                    .position(|(other, _)| same_client(other))
                {
                    let (retired, retired_data) = managed.managers.remove(index);
                    retire_manager(&retired, &retired_data);
                }
            }

            managed.managers.push((manager.clone(), data.clone()));
        }

        // A client that has just bound knows nothing, so it is told everything
        // — at the serial already current, and to itself alone: a client
        // binding must not cancel the configuration another one is holding.
        let heads = state.current_heads();
        state
            .output_management_state()
            .advertise_to::<D>(dh, &manager, &data, &heads);
    }
}

impl<D> Dispatch<ZwlrOutputManagerV1, (), D> for OutputManagementState
where
    D: Dispatch<ZwlrOutputManagerV1, ()>
        + Dispatch<ZwlrOutputConfigurationV1, ConfigurationData>
        + Dispatch<ZwlrOutputConfigurationHeadV1, ConfigurationHeadData>
        + OutputManagementHandler
        + 'static,
{
    fn request(
        state: &mut D,
        client: &Client,
        manager: &ZwlrOutputManagerV1,
        request: zwlr_output_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_output_manager_v1::Request::CreateConfiguration { id, serial } => {
                // `can_view` refuses the global to a sandboxed client at bind
                // only, and it does not run per request — the same gap
                // `gamma` and `output_power` re-check for. Without this a
                // configuration object exists for such a client and its
                // `apply`/`test` must be refused below on the same ground.
                if !trusted_native(client) {
                    tracing::debug!(
                        "output-management: ignoring a configuration from a sandboxed client"
                    );
                    let configuration = data_init.init(
                        id,
                        ConfigurationData {
                            serial,
                            manager: manager.clone(),
                            counted: false,
                            changes: Mutex::new(Vec::new()),
                            used: Mutex::new(true),
                        },
                    );
                    configuration.failed();
                    return;
                }

                // Live configurations are capped per manager: without a
                // count a client could accumulate unbounded
                // `ConfigurationData` until it disconnects. The slot is
                // handed back in the configuration's `destroyed`, and this
                // refusal inits-and-fails the new object rather than leaving
                // the id unbound, which wayland-backend treats as fatal.
                {
                    let managed = state.output_management_state();
                    let entry = managed.managers.iter().find(|(other, _)| other == manager);
                    let at_cap = entry.is_some_and(|(_, data)| {
                        crate::dbus_util::lock_unpoisoned(data).configurations
                            >= MAX_LIVE_CONFIGURATIONS
                    });
                    if at_cap {
                        tracing::debug!(
                            "output-management: refusing a configuration past \
                             {MAX_LIVE_CONFIGURATIONS} live ones for a manager"
                        );
                        let configuration = data_init.init(
                            id,
                            ConfigurationData {
                                serial,
                                manager: manager.clone(),
                                counted: false,
                                changes: Mutex::new(Vec::new()),
                                used: Mutex::new(true),
                            },
                        );
                        configuration.failed();
                        return;
                    }
                    if let Some((_, data)) = entry {
                        crate::dbus_util::lock_unpoisoned(data).configurations += 1;
                    }
                }

                data_init.init(
                    id,
                    ConfigurationData {
                        serial,
                        manager: manager.clone(),
                        counted: true,
                        changes: Mutex::new(Vec::new()),
                        used: Mutex::new(false),
                    },
                );
            }
            zwlr_output_manager_v1::Request::Stop => {
                manager.finished();
                let managed = state.output_management_state();
                if let Some((_, data)) = managed.managers.iter().find(|(other, _)| other == manager)
                {
                    crate::dbus_util::lock_unpoisoned(data).stopped = true;
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut D,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        manager: &ZwlrOutputManagerV1,
        _data: &(),
    ) {
        // The manager object is gone — its client disconnected, or destroyed
        // it — and the entry that named it has no reason to stay. Head and
        // mode objects the client still held die with it, and the bookkeeping
        // for this manager goes here rather than waiting for `advertise`.
        state
            .output_management_state()
            .managers
            .retain(|(other, _)| other != manager);
    }
}

impl<D> Dispatch<ZwlrOutputHeadV1, HeadData, D> for OutputManagementState
where
    D: Dispatch<ZwlrOutputHeadV1, HeadData> + 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _head: &ZwlrOutputHeadV1,
        _request: zwlr_output_head_v1::Request,
        _data: &HeadData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        // Only `release`, which the destructor handles.
    }
}

impl<D> Dispatch<ZwlrOutputModeV1, ModeData, D> for OutputManagementState
where
    D: Dispatch<ZwlrOutputModeV1, ModeData> + 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _mode: &ZwlrOutputModeV1,
        _request: zwlr_output_mode_v1::Request,
        _data: &ModeData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
    }
}

impl<D> Dispatch<ZwlrOutputConfigurationV1, ConfigurationData, D> for OutputManagementState
where
    D: Dispatch<ZwlrOutputConfigurationV1, ConfigurationData>
        + Dispatch<ZwlrOutputConfigurationHeadV1, ConfigurationHeadData>
        + OutputManagementHandler
        + 'static,
{
    fn request(
        state: &mut D,
        client: &Client,
        configuration: &ZwlrOutputConfigurationV1,
        request: zwlr_output_configuration_v1::Request,
        data: &ConfigurationData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        // `can_view` does not run per request (see the manager's
        // `CreateConfiguration`): a sandboxed client's configuration is
        // inited-and-failed there and marked used, so reaching here with an
        // unused one from such a client means the check was bypassed. Refuse
        // an apply/test on the same terms rather than carrying it out.
        if !trusted_native(client) {
            tracing::debug!("output-management: ignoring a request from a sandboxed client");
            match request {
                // `enable_head`'s new id must be initialised before this
                // returns or wayland-backend treats it as fatal; the object
                // names no change, so nothing it does can reach a head.
                zwlr_output_configuration_v1::Request::EnableHead { id, head } => {
                    data_init.init(
                        id,
                        ConfigurationHeadData {
                            configuration: configuration.clone(),
                            name: head_name(&head),
                        },
                    );
                }
                zwlr_output_configuration_v1::Request::Apply
                | zwlr_output_configuration_v1::Request::Test => {
                    configuration.failed();
                }
                _ => {}
            }
            return;
        }
        match request {
            zwlr_output_configuration_v1::Request::EnableHead { id, head } => {
                let name = head_name(&head);
                let mut changes = crate::dbus_util::lock_unpoisoned(&data.changes);
                if changes.iter().any(|change| change.name == name) {
                    drop(changes);
                    // `enable_head`'s new id must be initialised before this
                    // returns or wayland-backend treats it as fatal.
                    data_init.init(
                        id,
                        ConfigurationHeadData {
                            configuration: configuration.clone(),
                            name,
                        },
                    );
                    configuration.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyConfiguredHead,
                        "this head is already in the configuration",
                    );
                    return;
                }
                changes.push(HeadChange {
                    name: name.clone(),
                    enabled: true,
                    ..Default::default()
                });
                data_init.init(
                    id,
                    ConfigurationHeadData {
                        configuration: configuration.clone(),
                        name,
                    },
                );
            }
            zwlr_output_configuration_v1::Request::DisableHead { head } => {
                let name = head_name(&head);
                let mut changes = crate::dbus_util::lock_unpoisoned(&data.changes);
                if changes.iter().any(|change| change.name == name) {
                    configuration.post_error(
                        zwlr_output_configuration_v1::Error::AlreadyConfiguredHead,
                        "this head is already in the configuration",
                    );
                    return;
                }
                changes.push(HeadChange {
                    name,
                    enabled: false,
                    ..Default::default()
                });
            }
            zwlr_output_configuration_v1::Request::Apply
            | zwlr_output_configuration_v1::Request::Test => {
                let test_only = matches!(request, zwlr_output_configuration_v1::Request::Test);
                {
                    let mut used = crate::dbus_util::lock_unpoisoned(&data.used);
                    if *used {
                        configuration.post_error(
                            zwlr_output_configuration_v1::Error::AlreadyUsed,
                            "this configuration has already been applied or tested",
                        );
                        return;
                    }
                    *used = true;
                }

                // Built against a layout that has since changed: the client
                // was configuring monitors that are no longer arranged that
                // way, and applying it would move something it never saw.
                if !state.output_management_state().current(data.serial) {
                    configuration.cancelled();
                    return;
                }

                // A locked session refuses a configuration the same way the
                // IPC path refuses `output.configure` (`apply.rs`): the
                // Wayland dispatch never passes through `apply()`, so without
                // this any client could move or disable heads — or DPMS them
                // off — behind the lock screen. `Test` is gated too: reporting
                // a refused change as testable would mislead the client.
                if state.session_locked() {
                    tracing::debug!("refusing an output configuration while the session is locked");
                    configuration.failed();
                    return;
                }

                let changes = crate::dbus_util::lock_unpoisoned(&data.changes).clone();
                if state.apply_output_configuration(&changes, test_only) {
                    configuration.succeeded();
                } else {
                    configuration.failed();
                }
            }
            zwlr_output_configuration_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut D,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _configuration: &ZwlrOutputConfigurationV1,
        data: &ConfigurationData,
    ) {
        // Hand the live-configuration slot back. A configuration refused at
        // creation was inited-and-failed without a slot (`counted: false`),
        // so its destroy must not take one from a counted sibling; saturating
        // covers a manager entry that was already pruned.
        if !data.counted {
            return;
        }
        let managed = state.output_management_state();
        if let Some((_, manager_data)) = managed
            .managers
            .iter()
            .find(|(other, _)| other == &data.manager)
        {
            let mut manager_data = crate::dbus_util::lock_unpoisoned(manager_data);
            manager_data.configurations = manager_data.configurations.saturating_sub(1);
        }
    }
}

impl<D> Dispatch<ZwlrOutputConfigurationHeadV1, ConfigurationHeadData, D> for OutputManagementState
where
    D: Dispatch<ZwlrOutputConfigurationHeadV1, ConfigurationHeadData> + 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        head: &ZwlrOutputConfigurationHeadV1,
        request: zwlr_output_configuration_head_v1::Request,
        data: &ConfigurationHeadData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        // The configuration owns the changes; this object only names one of
        // them.
        let Some(configuration) = data.configuration.data::<ConfigurationData>() else {
            return;
        };
        let mut changes = crate::dbus_util::lock_unpoisoned(&configuration.changes);
        let Some(change) = changes.iter_mut().find(|change| change.name == data.name) else {
            return;
        };

        // Each property may be set once. Setting it twice is a protocol error
        // rather than a last-one-wins, because a client that did it does not
        // know what it asked for.
        macro_rules! once {
            ($field:expr, $error:ident) => {
                if $field.is_some() {
                    head.post_error(
                        zwlr_output_configuration_head_v1::Error::$error,
                        "this property is already set on this head",
                    );
                    return;
                }
            };
        }

        match request {
            zwlr_output_configuration_head_v1::Request::SetMode { mode } => {
                once!(change.mode, AlreadySet);
                let Some(data) = mode.data::<ModeData>() else {
                    return;
                };
                change.mode = Some(data.mode);
                change.custom_mode = false;
            }
            zwlr_output_configuration_head_v1::Request::SetCustomMode {
                width,
                height,
                refresh,
            } => {
                once!(change.mode, AlreadySet);
                // Zero refresh is refused as well as negatives: a custom mode
                // carries its own rate (unlike `output.configure`, where zero
                // means "any rate at this size" and is resolved against the
                // advertised modes), and a stored 0 mHz mode is a modeline no
                // display can be driven at. Checked here so the protocol error
                // says "refresh", not the size message below.
                if width <= 0 || height <= 0 || !(1..=MAX_CUSTOM_REFRESH).contains(&refresh) {
                    head.post_error(
                        zwlr_output_configuration_head_v1::Error::InvalidCustomMode,
                        "a custom mode must have a positive size and a sane refresh",
                    );
                    return;
                }
                // What is left is the size (`custom_mode_ok` repeats the
                // refresh bound, so the two can never drift).
                if !custom_mode_ok(width, height, refresh) {
                    head.post_error(
                        zwlr_output_configuration_head_v1::Error::InvalidCustomMode,
                        "a custom mode is larger than the compositor will carry",
                    );
                    return;
                }
                change.mode = Some(OutputMode {
                    size: (width, height).into(),
                    refresh,
                });
                change.custom_mode = true;
            }
            zwlr_output_configuration_head_v1::Request::SetPosition { x, y } => {
                once!(change.position, AlreadySet);
                if !layout_coord_ok(x) || !layout_coord_ok(y) {
                    // wlr-output-management v4 has no `invalid_position`
                    // error to name this at set time. The raw value is kept,
                    // and `apply_output_configuration` refuses the whole
                    // configuration before anything is stored, so the client
                    // is told through the protocol's `failed` path and no
                    // layout arithmetic ever sees the value.
                    tracing::debug!(
                        "output {}: position ({x}, {y}) is outside the accepted layout; \
                         the configuration will fail validation",
                        change.name
                    );
                }
                change.position = Some((x, y).into());
            }
            zwlr_output_configuration_head_v1::Request::SetTransform { transform } => {
                once!(change.transform, AlreadySet);
                let Ok(transform) = transform.into_result() else {
                    head.post_error(
                        zwlr_output_configuration_head_v1::Error::InvalidTransform,
                        "not a transform",
                    );
                    return;
                };
                change.transform = Some(transform_from_wl(transform));
            }
            zwlr_output_configuration_head_v1::Request::SetScale { scale } => {
                once!(change.scale, AlreadySet);
                // Bounded as well as finite and positive: a huge scale is
                // finite, but collapses the logical geometry and overflows
                // every buffer sized from it. The same ceiling is enforced on
                // the shell's `output.configure` path.
                if !output_scale_ok(scale) {
                    head.post_error(
                        zwlr_output_configuration_head_v1::Error::InvalidScale,
                        "a scale must be greater than 0 and at most 8",
                    );
                    return;
                }
                change.scale = Some(scale);
            }
            zwlr_output_configuration_head_v1::Request::SetAdaptiveSync { state } => {
                once!(change.adaptive_sync, AlreadySet);
                let Ok(state) = state.into_result() else {
                    head.post_error(
                        zwlr_output_configuration_head_v1::Error::InvalidAdaptiveSyncState,
                        "not an adaptive sync state",
                    );
                    return;
                };
                change.adaptive_sync = Some(state == AdaptiveSyncState::Enabled);
            }
            _ => {}
        }
    }
}

fn head_name(head: &ZwlrOutputHeadV1) -> String {
    head.data::<HeadData>()
        .map(|data| data.name.clone())
        .unwrap_or_default()
}

/// Wire the dispatch into a compositor state.
#[macro_export]
macro_rules! delegate_output_management {
    ($ty:ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::output_management::v1::server::zwlr_output_manager_v1::ZwlrOutputManagerV1: ()
        ] => $crate::output_management::OutputManagementState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::output_management::v1::server::zwlr_output_manager_v1::ZwlrOutputManagerV1: ()
        ] => $crate::output_management::OutputManagementState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::output_management::v1::server::zwlr_output_head_v1::ZwlrOutputHeadV1: $crate::output_management::HeadData
        ] => $crate::output_management::OutputManagementState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::output_management::v1::server::zwlr_output_mode_v1::ZwlrOutputModeV1: $crate::output_management::ModeData
        ] => $crate::output_management::OutputManagementState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::output_management::v1::server::zwlr_output_configuration_v1::ZwlrOutputConfigurationV1: $crate::output_management::ConfigurationData
        ] => $crate::output_management::OutputManagementState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::output_management::v1::server::zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1: $crate::output_management::ConfigurationHeadData
        ] => $crate::output_management::OutputManagementState);
    };
}

/// The transform a client sent, as the compositor counts them.
///
/// Separate from the protocol dispatch so it can be tested: the two enums have
/// the same names and different orders is exactly the kind of thing that looks
/// right and rotates the wrong monitor.
pub fn transform_from_wl(transform: wl_output::Transform) -> Transform {
    transform.into()
}

/// Whether a coordinate a client sent is inside the accepted layout.
///
/// `i64::from` before `abs`, because `i32::MIN.abs()` is itself an overflow —
/// the same one this validation exists to keep out of the compositor.
pub(crate) fn layout_coord_ok(value: i32) -> bool {
    i64::from(value).abs() <= i64::from(MAX_LAYOUT_COORD)
}

/// Whether a whole output rectangle lies inside the accepted layout.
///
/// The far edge is checked as `|loc| + size <= bound`, so anything that later
/// adds the location to the size — the pointer clamp does, in `i32` — cannot
/// overflow, and neither can the arithmetic that unions the layout together.
pub(crate) fn layout_rect_ok(x: i32, y: i32, width: i32, height: i32) -> bool {
    if width <= 0 || height <= 0 {
        return false;
    }
    let bound = i64::from(MAX_LAYOUT_COORD);
    let x = i64::from(x);
    let y = i64::from(y);
    x.abs().saturating_add(i64::from(width)) <= bound
        && y.abs().saturating_add(i64::from(height)) <= bound
}

/// The logical size a mode has at a scale: the transformed physical size
/// divided by the scale, rounded up.
///
/// This is `Space::output_geometry`'s arithmetic (`transform_size`, then
/// `to_logical`, then `to_i32_ceil`), named once so validation cannot drift
/// from the rectangle the layout will actually use. Ceiling rather than
/// rounding is load-bearing: at 1.75, 1920 physical pixels are 1097.14…
/// logical, and the layout is given 1098 — a validator that rounded would
/// accept a far edge the layout then puts past the bound. Exact divisions
/// stay exact (1920 at 1.25 is 1536, not 1537).
///
/// `None` for a scale an output cannot carry ([`output_scale_ok`]): such a
/// scale is never stored, and a size divided out of it would validate a
/// layout that does not exist.
pub(crate) fn logical_size(
    mode_size: Size<i32, Physical>,
    transform: Transform,
    scale: f64,
) -> Option<Size<i32, Logical>> {
    if !output_scale_ok(scale) {
        return None;
    }
    Some(
        transform
            .transform_size(mode_size)
            .to_f64()
            .to_logical(scale)
            .to_i32_ceil(),
    )
}

/// Whether a mode at a transform and scale, placed at `(x, y)`, keeps the
/// layout inside the accepted bound — checked against the logical size the
/// layout will use ([`logical_size`]), so the shell's `output.configure`
/// and the output-management validation refuse exactly the rectangles
/// `Space` would later sum.
pub(crate) fn projected_rect_ok(
    x: i32,
    y: i32,
    mode_size: Size<i32, Physical>,
    transform: Transform,
    scale: f64,
) -> bool {
    logical_size(mode_size, transform, scale)
        .is_some_and(|size| layout_rect_ok(x, y, size.w, size.h))
}

/// The bounding box a set of output rectangles spans, in logical pixels.
///
/// The layout's far edge is the only thing that decides how big the shell's
/// buffer is, and it is not any one rectangle: a monitor to the left of the
/// first one and one to the right span their distance, not their positions.
///
/// `None` when there is no rectangle to span — a head with no mode has no
/// geometry yet, and a layout of nothing is not a frame to refuse. Every sum
/// is widened to `i64` first: the inputs are bounded by [`layout_rect_ok`],
/// but a caller that forgot the bound must produce an obviously huge extent,
/// not a small one wrapped back into the accepted range.
pub(crate) fn layout_extent(
    rects: impl IntoIterator<Item = (i32, i32, i32, i32)>,
) -> Option<(i64, i64)> {
    let (mut min_x, mut min_y) = (i64::MAX, i64::MAX);
    let (mut max_x, mut max_y) = (i64::MIN, i64::MIN);
    let mut any = false;
    for (x, y, width, height) in rects {
        let (x, y) = (i64::from(x), i64::from(y));
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x.saturating_add(i64::from(width)));
        max_y = max_y.max(y.saturating_add(i64::from(height)));
        any = true;
    }
    any.then(|| (max_x - min_x, max_y - min_y))
}

/// Whether a layout spanning `extent` fits in one frame the compositor can
/// carry.
///
/// The shell paints the whole layout into a single DMA-BUF, so the desk's
/// width and height are a framebuffer size, not merely a coordinate range:
/// they answer to the same ceiling a mode does ([`MAX_MODE_DIM`]).
/// [`MAX_LAYOUT_COORD`] bounds each position so the pointer arithmetic stays
/// in `i32`, and on its own it accepts a layout spanning
/// `2 * MAX_LAYOUT_COORD` — a buffer no GPU can allocate, which is how a
/// monitor placed at `x = 20000` turned the shell into a 21920-pixel-wide
/// surface.
pub(crate) fn layout_extent_ok(extent: (i64, i64)) -> bool {
    let cap = i64::from(MAX_MODE_DIM);
    extent.0 > 0 && extent.1 > 0 && extent.0 <= cap && extent.1 <= cap
}

/// Whether a custom mode's size is one the compositor is prepared to carry.
///
/// Both dimensions and their product are bounded: a mode is not just two ints
/// on the wire, it is a framebuffer and a modeline. `custom_mode_size_ok`
/// keeps that size-only question for the callers that have no refresh to ask
/// about (the shell's `output.configure`, `apply_output_configuration`'s
/// size check); the refresh bound lives in [`custom_mode_ok`], which the
/// `set_custom_mode` dispatch and any path that carries a whole mode use.
pub(crate) fn custom_mode_size_ok(width: i32, height: i32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_MODE_DIM
        && height <= MAX_MODE_DIM
        && i64::from(width)
            .checked_mul(i64::from(height))
            .is_some_and(|pixels| pixels <= MAX_MODE_PIXELS)
}

/// Whether a whole custom mode — size and refresh — is one to carry.
///
/// The refresh is bounded ([`MAX_CUSTOM_REFRESH`]) so `i32::MAX` millihertz
/// is refused here rather than stored and, where no known-mode check refuses
/// it downstream (nested/headless), propagated as a real mode. Zero is
/// refused too: a custom mode carries its own refresh, unlike the shell's
/// `output.configure` where zero means "any rate at this size" and is
/// resolved against the advertised modes before this question is asked.
pub(crate) fn custom_mode_ok(width: i32, height: i32, refresh: i32) -> bool {
    // Zero refresh is not a mode: `set_custom_mode` requires a refresh of its
    // own (the IPC path spells zero as "any rate" and resolves it before
    // this question is asked), so a stored custom mode never carries one.
    width > 0
        && height > 0
        && (1..=MAX_CUSTOM_REFRESH).contains(&refresh)
        && width <= MAX_MODE_DIM
        && height <= MAX_MODE_DIM
        && i64::from(width)
            .checked_mul(i64::from(height))
            .is_some_and(|pixels| pixels <= MAX_MODE_PIXELS)
}

/// What [`validate_output_configuration`] needs to know about one output.
///
/// The rule is about numbers — rectangles, scales, the modes a connector
/// offers — but every one of those lives behind a Smithay `Output` or a
/// `ViewportState`, so for as long as the checks sat in
/// `ViewportState::apply_output_configuration` they could only be checked by
/// matching the text of the function that contained them. Read once into these
/// facts, the rule takes data in and gives an answer out, which is a thing a
/// test can drive.
#[derive(Debug, Clone)]
pub(crate) struct HeadFacts {
    /// The name a configuration names the head by.
    pub name: String,
    /// Whether the head is switched on. A switched-off head keeps its CRTC and
    /// its modes but has no rectangle in the layout.
    pub enabled: bool,
    /// A mirror sink: it shows another head's mode, so it has no rectangle and
    /// no independent position. It is still a screen that is scanning out, so
    /// it counts towards the session staying lit.
    pub mirrored: bool,
    /// For a mirror sink, the head it mirrors. `None` for an ordinary head.
    ///
    /// Validation needs the pairing, not just that the head is a sink:
    /// `configure_mirror` requires the sink and its source to have matching
    /// transformed size and scale, so a configuration that moves one of them
    /// without the other has to be refused even though the sink itself has no
    /// rectangle to project.
    pub mirror_source: Option<String>,
    /// Where an enabled head sits in the logical layout, out of `Space`'s
    /// geometry. Unused for a disabled head, which has no rectangle.
    pub position: Point<i32, Logical>,
    /// The modes the display advertises, in `Output::modes()` order.
    pub modes: Vec<OutputMode>,
    pub current_mode: Option<OutputMode>,
    pub current_transform: Transform,
    pub current_scale: f64,
}

impl HeadFacts {
    /// Read the facts off a live output.
    pub(crate) fn read(
        output: &Output,
        enabled: bool,
        mirrored: bool,
        mirror_source: Option<String>,
        position: Point<i32, Logical>,
    ) -> Self {
        Self {
            name: output.name(),
            enabled,
            mirrored,
            mirror_source,
            position,
            modes: output.modes(),
            current_mode: output.current_mode(),
            current_transform: output.current_transform(),
            current_scale: output.current_scale().fractional_scale(),
        }
    }
}

/// Whether a client's configuration may be carried out, decided from the
/// heads' current facts alone.
///
/// Everything is validated before anything is changed: a configuration is one
/// operation to the client that sent it, and half of it applied is a layout
/// nobody asked for — the monitor moved and the resolution refused.
///
/// `heads` is every output the compositor knows
/// (`ViewportState::physical_outputs`), of which only the enabled, non-mirror
/// ones are rectangles in the layout. A change may name any of them, including
/// one that is switched off: that is how a head comes back. `remembered` is
/// where a head that is off will be put back when it comes on without naming a
/// position. `hardware` is whether the head is programmed through DRM/KMS,
/// where only a mode the connector advertises can be set — nested and headless
/// can invent one.
///
/// What is judged is both each rectangle and the desk they make together: the
/// shell paints the whole layout into one buffer, so the span the projected
/// rectangles cover has to fit a frame the compositor can carry
/// ([`layout_extent_ok`]) even when every coordinate in it is legal on its own.
pub(crate) fn validate_output_configuration(
    heads: &[HeadFacts],
    changes: &[HeadChange],
    remembered: &HashMap<String, crate::state::RememberedOutput>,
    hardware: bool,
) -> bool {
    // Which screens are lit now, and which a configuration leaves lit. Not the
    // advertised heads: a mirror sink is lit without being a head of its own,
    // and turning off the source of a mirroring pair promotes the sink rather
    // than darkening the desk — which is exactly the disable `output.configure`
    // accepts (`has_surviving_mirror`). Counting only non-mirror heads left
    // the one surviving screen out and the protocol refused a disable the
    // control socket allowed.
    let mut still_on: HashSet<String> = heads
        .iter()
        .filter(|head| head.enabled)
        .map(|head| head.name.clone())
        .collect();

    // The logical size a head has, or would have, under a change. Mirrors
    // `Space::output_geometry`: the transformed mode size divided by the
    // scale, rounded up. The pointer clamp sums exactly this rectangle later,
    // so these are the numbers that have to be safe.
    let projected_size = |head: &HeadFacts, change: Option<&HeadChange>| -> Option<(i32, i32)> {
        let mode = change
            .and_then(|change| change.mode)
            .or(head.current_mode)?;
        let transform = change
            .and_then(|change| change.transform)
            .unwrap_or(head.current_transform);
        let scale = change
            .and_then(|change| change.scale)
            .unwrap_or(head.current_scale);
        if !output_scale_ok(scale) {
            return None;
        }
        // `logical_size` is `Space::output_geometry`'s arithmetic named once,
        // so the rectangle validated here is the one the layout will use —
        // ceiling at a fractional scale, not rounding.
        let size = logical_size(mode.size, transform, scale)?;
        Some((size.w, size.h))
    };

    // Every enabled rectangle as the configuration would leave it. The
    // combined extent is what matters: one output inside the bound can still
    // be pushed past it by a change to another, and the pointer clamp is only
    // safe when every rectangle is.
    let mut projected: Vec<(String, i32, i32, i32, i32)> = Vec::new();
    // Current rectangles outside the bound, remembered rather than refused
    // at once: a configuration that disables or repairs the head carrying
    // the bad rectangle has to be allowed to pass, or a desk with one stale
    // entry can be fixed only through the shell IPC path that never runs
    // this check. The verdict is taken at the end, against the projected
    // layout the configuration would leave behind.
    let mut bad_current: Vec<String> = Vec::new();
    for head in heads.iter().filter(|head| head.enabled && !head.mirrored) {
        // No mode, no `Space::output_geometry` and so nothing the pointer
        // clamp can be given; there is no extent to validate yet.
        let Some((width, height)) = projected_size(head, None) else {
            continue;
        };
        if !layout_rect_ok(head.position.x, head.position.y, width, height) {
            tracing::warn!(
                "{}: the current layout is outside the accepted bound",
                head.name
            );
            bad_current.push(head.name.clone());
            continue;
        }
        projected.push((
            head.name.clone(),
            head.position.x,
            head.position.y,
            width,
            height,
        ));
    }

    for change in changes {
        let Some(head) = heads.iter().find(|head| head.name == change.name) else {
            tracing::warn!("output configuration names {}, which is gone", change.name);
            return false;
        };
        if change.enabled {
            still_on.insert(change.name.clone());
        } else {
            still_on.remove(&change.name);
            projected.retain(|entry| entry.0 != change.name);
        }

        // A mirror sink has no rectangle of its own: it follows its source,
        // so a position or a mode naming the sink is not a layout anybody can
        // honour — `apply_output_configuration` would union the sink into
        // `Space` as an independent head at the named position, breaking the
        // no-rectangle invariant `output.configure` already enforces for the
        // same request (`a mirror sink has no independent logical position`).
        // Detaching the mirror is the way to give the head a position or a
        // mode of its own. Turning the sink off is not refused here: a
        // disabled sink is lit dark, and re-enabling it returns to mirroring
        // (`set_output_enabled` maps nothing for a head still in
        // `output_mirrors`), so neither breaks the invariant.
        if head.mirrored && change.enabled && (change.position.is_some() || change.mode.is_some()) {
            tracing::warn!(
                "{}: a mirror sink has no independent position or mode; detach the mirror first",
                change.name
            );
            return false;
        }

        if let Some(position) = change.position {
            if !layout_coord_ok(position.x) || !layout_coord_ok(position.y) {
                tracing::warn!(
                    "{}: position ({}, {}) is outside the accepted layout",
                    change.name,
                    position.x,
                    position.y
                );
                return false;
            }
        }

        if let Some(mode) = change.mode {
            if mode.size.w <= 0 || mode.size.h <= 0 {
                return false;
            }
            if change.custom_mode && !custom_mode_size_ok(mode.size.w, mode.size.h) {
                tracing::warn!(
                    "{}: refusing custom mode {}x{}",
                    change.name,
                    mode.size.w,
                    mode.size.h
                );
                return false;
            }
            // A mode the display never offered cannot be programmed on real
            // hardware: the kernel takes a modeline from the connector's own
            // list. Nested has no such constraint, so a custom mode is only
            // refused where it would actually fail.
            let known = head.modes.contains(&mode);
            if !known && hardware {
                tracing::warn!(
                    "{}: {}x{}@{} is not a mode this display offers",
                    change.name,
                    mode.size.w,
                    mode.size.h,
                    mode.refresh
                );
                return false;
            }
        }
        if change.scale.is_some_and(|scale| !output_scale_ok(scale)) {
            return false;
        }

        if !change.enabled {
            // Disabling takes the head out of the projected layout, bad
            // rectangle and all — the repair the current-layout check exists
            // to allow.
            bad_current.retain(|name| name != &change.name);
            continue;
        }

        // A mirror sink and its source have to stay an exact match, which is
        // the invariant `configure_mirror` enforces when a mirror is created
        // (matching transformed size and scale). The sink has no rectangle to
        // project, and mirroring it is what the guard above was built to
        // refuse on the shell path (`output.configure` refuses a mode, scale
        // or transform change naming either member of a mirror group); on the
        // output-management path anything that breaks the match is refused
        // here instead, before the CRTC is touched.
        let affects_mirror =
            (change.mode.is_some() || change.scale.is_some() || change.transform.is_some())
                && (head.mirrored
                    || head.mirror_source.is_some()
                    || heads
                        .iter()
                        .any(|other| other.mirror_source.as_deref() == Some(change.name.as_str())));
        if affects_mirror {
            // A head's transformed size and scale under the pending changes,
            // or `None` when the scale it would take is not allowed.
            type Projected = Option<(i32, i32, f64)>;
            let projected_pair = |fact: &HeadFacts| -> Projected {
                let change_for = changes.iter().find(|c| c.enabled && c.name == fact.name);
                let mode = change_for.and_then(|c| c.mode).or(fact.current_mode)?;
                let transform = change_for
                    .and_then(|c| c.transform)
                    .unwrap_or(fact.current_transform);
                let scale = change_for
                    .and_then(|c| c.scale)
                    .unwrap_or(fact.current_scale);
                if !output_scale_ok(scale) {
                    return None;
                }
                let transformed = transform.transform_size(mode.size);
                Some((transformed.w, transformed.h, scale))
            };
            let pairs: Vec<(&HeadFacts, Projected)> = heads
                .iter()
                .filter(|fact| {
                    fact.name == change.name
                        || fact.mirror_source.as_deref() == Some(change.name.as_str())
                        || (head.mirrored
                            && head.mirror_source.as_deref() == Some(fact.name.as_str()))
                })
                .map(|fact| (fact, projected_pair(fact)))
                .collect();
            if pairs.iter().any(|(_, projected)| projected.is_none()) {
                tracing::warn!(
                    "{}: cannot check the mirror match for a configuration naming it",
                    change.name
                );
                return false;
            }
            let first = pairs.first().map(|(_, projected)| *projected);
            if pairs
                .iter()
                .any(|(_, projected)| *projected != first.flatten())
            {
                tracing::warn!(
                    "{}: a mirror configuration must keep the sink and its source \
                     at matching transformed mode and scale",
                    change.name
                );
                return false;
            }
        }

        // A head that is on without a mode has no geometry for the layout to
        // validate; setting one later validates it then.
        let Some((width, height)) = projected_size(head, Some(change)) else {
            continue;
        };
        // This change leaves a rectangle for the head: inside the bound
        // (checked just below) it repairs a currently out-of-bound head,
        // outside it refuses the configuration whole. Naming the head
        // without moving it reuses its current position, which for a bad
        // head is the bad rectangle itself — so it refuses below, and is
        // only taken out of `bad_current` after that check passes.
        let repairs = bad_current.contains(&change.name);
        let (x, y) = if let Some(position) = change.position {
            (position.x, position.y)
        } else if let Some(existing) = projected.iter().find(|entry| entry.0 == change.name) {
            (existing.1, existing.2)
        } else if head.enabled {
            // Already mapped, so it stays where it is: the current position
            // is the rectangle the change leaves, not the place a returning
            // head would be put. (A currently out-of-bound head reaches here
            // because it never entered `projected`; reusing its position is
            // what makes a no-repair change to it refuse below rather than
            // validate against a different, legal rectangle while apply
            // leaves the bad one standing.)
            (head.position.x, head.position.y)
        } else if let Some(remembered) = remembered.get(&change.name) {
            // `set_output_enabled` puts a returning output back where it was
            // remembered first; validate the position it will store.
            (remembered.x, remembered.y)
        } else {
            // Otherwise it goes to the right of everything, as
            // `set_output_enabled` does. This is i64 so a layout already at
            // the bound is rejected rather than wrapped.
            let x = projected
                .iter()
                .map(|(_, x, _, width, _)| i64::from(*x).saturating_add(i64::from(*width)))
                .max()
                .unwrap_or(0);
            (i32::try_from(x).unwrap_or(i32::MAX), 0)
        };
        if !layout_rect_ok(x, y, width, height) {
            tracing::warn!(
                "{}: refusing {}x{} at ({x}, {y}), outside the accepted layout",
                change.name,
                width,
                height
            );
            return false;
        }
        if let Some(existing) = projected.iter_mut().find(|entry| entry.0 == change.name) {
            *existing = (change.name.clone(), x, y, width, height);
        } else {
            projected.push((change.name.clone(), x, y, width, height));
        }
        // The rectangle this change leaves for a currently out-of-bound head
        // is inside the bound (checked just above), so the head is repaired
        // — whether it named a new position or simply kept the one it had,
        // which could not have passed the check above from its old place.
        if repairs {
            bad_current.retain(|name| name != &change.name);
        }
    }

    // The rectangles are each inside the pointer bound; the desk they make
    // together is the shell's buffer, and that is one allocation. A layout
    // spanning more than a mode's own largest edge is not a desk any GPU
    // can paint, so it is refused here rather than left for the shell to
    // fail to allocate — `x = 20000` beside a screen at zero asked for a
    // 21920-pixel-wide surface while every coordinate was legal.
    //
    // No extent at all is not a refusal: a head that is on without a mode
    // has no rectangle yet, and it is validated when it gets one.
    // A configuration that disables or repairs every currently out-of-bound
    // head may pass; one that leaves a bad rectangle standing has not fixed
    // the layout it was judged against, and is refused the same way it was
    // before the repairs were allowed through. (Every head left in
    // `bad_current` still stands there: disabling and repairing above both
    // take the name out, so what remains was never touched by a change.)
    if !bad_current.is_empty() {
        return false;
    }

    if let Some(extent) = layout_extent(
        projected
            .iter()
            .map(|(_, x, y, width, height)| (*x, *y, *width, *height)),
    ) {
        if !layout_extent_ok(extent) {
            tracing::warn!(
                "refusing a layout spanning {}x{}: larger than the largest frame the \
                 compositor can carry",
                extent.0,
                extent.1
            );
            return false;
        }
    }

    // A session with every screen off cannot be turned back on from inside it.
    // Refusing is the only thing that leaves the user a way back.
    if still_on.is_empty() {
        tracing::warn!("refusing a configuration that would turn every output off");
        return false;
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A revert snapshots each head and replays it through
    /// `apply_output_configuration`. The snapshot used to carry the protocol's
    /// boolean, and the apply path turned that back into `always` — so any
    /// unrelated output change (a mode, a scale, a position) that went
    /// unconfirmed silently replaced a `fullscreen` policy with `always`, and
    /// the countdown made the loss permanent.
    #[test]
    fn a_revert_snapshot_keeps_the_per_head_vrr_policy() {
        use smithay::output::{PhysicalProperties, Subpixel};

        let output = Output::new(
            "DP-1".to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Viewport".into(),
                model: "Test".into(),
                serial_number: "Unknown".into(),
            },
        );
        for policy in [
            VrrMode::Off,
            VrrMode::Always,
            VrrMode::Fullscreen,
            VrrMode::GameOrVideo,
        ] {
            let head = Head {
                output: output.clone(),
                enabled: true,
                position: (1920, 0).into(),
                vrr: policy,
            };
            let change = head.as_change();
            assert_eq!(
                change.vrr_policy(),
                Some(policy),
                "the revert must restore {policy:?} itself, not a boolean standing in for it"
            );
            assert_eq!(
                change.adaptive_sync, None,
                "a snapshot states the policy; the protocol's one bit cannot carry it"
            );
        }

        // The protocol's own path is unchanged: one bit is all a client can
        // send, and it still means `always`/`off`.
        assert_eq!(
            HeadChange {
                adaptive_sync: Some(true),
                ..Default::default()
            }
            .vrr_policy(),
            Some(VrrMode::Always)
        );
        assert_eq!(
            HeadChange {
                adaptive_sync: Some(false),
                ..Default::default()
            }
            .vrr_policy(),
            Some(VrrMode::Off)
        );
        assert_eq!(HeadChange::default().vrr_policy(), None);

        // And the apply path asks the change, rather than reading the boolean
        // itself — a second flattening site would restore `always` again.
        let source = include_str!("state/outputs.rs");
        let start = source
            .find("pub fn apply_output_configuration(")
            .expect("apply_output_configuration in state/outputs.rs");
        let rest = &source[start..];
        let end = rest.find("\n    pub fn ").unwrap_or(rest.len());
        assert!(
            rest[..end].contains("change.vrr_policy()"),
            "apply_output_configuration must take the policy from `vrr_policy`"
        );
        assert!(
            !rest[..end].contains("change.adaptive_sync"),
            "reading the boolean at the apply site is what flattened the policy"
        );
    }

    /// The same defect end to end, through the real countdown: a head whose
    /// policy is `fullscreen` is left alone by a revert of a change that had
    /// nothing to do with VRR.
    ///
    /// `arm_output_revert` snapshots the heads before a mode, scale, rotation
    /// or power change and `apply_output_configuration` replays the snapshot
    /// when the change is not confirmed. The snapshot used to carry the
    /// protocol's one bit, so `fullscreen` came back as `always`.
    #[test]
    fn a_revert_of_an_unrelated_change_keeps_the_fullscreen_policy() {
        use crate::state::ViewportState;
        use smithay::output::{Mode, PhysicalProperties, Scale, Subpixel};
        use smithay::reexports::calloop::EventLoop;
        use smithay::reexports::wayland_server::Display;

        let mut event_loop = EventLoop::<ViewportState>::try_new().expect("event loop");
        let display = Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");

        let output = Output::new(
            "DP-1".to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Viewport".into(),
                model: "Test".into(),
                serial_number: "Unknown".into(),
            },
        );
        output.change_current_state(
            Some(Mode {
                size: (1920, 1080).into(),
                refresh: 60_000,
            }),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            None,
        );
        state.map_output_at(&output, (0, 0));
        state.output_vrr.insert(output.name(), VrrMode::Fullscreen);

        // A scale change nobody confirms: the twelve seconds run out and the
        // revert replays the snapshot it took before the change.
        state.arm_output_revert();
        let snapshot = state.output_revert.clone().expect("a revert was armed");
        assert!(
            state.apply_output_configuration(&snapshot, false),
            "the snapshot is the configuration the desk was already in"
        );

        assert_eq!(
            state.configured_vrr(&output.name()),
            VrrMode::Fullscreen,
            "the revert restores the policy it snapshotted, not `always` from the bit"
        );
    }

    // The configurations below are what `ViewportState::apply_output_configuration`
    // used to validate inline, in a function that needs a compositor to call.
    // The rule is now `validate_output_configuration`, which is given the heads'
    // facts, so these exercise it directly.

    /// The mode the helper heads advertise, and are driven at.
    fn hd() -> OutputMode {
        OutputMode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        }
    }

    /// One head's facts, as `apply_output_configuration` reads them off a live
    /// output: a 1920x1080 panel at its layout position.
    fn head(name: &str, enabled: bool, x: i32, y: i32) -> HeadFacts {
        HeadFacts {
            name: name.to_owned(),
            enabled,
            mirrored: false,
            mirror_source: None,
            position: Point::from((x, y)),
            modes: vec![hd()],
            current_mode: Some(hd()),
            current_transform: Transform::Normal,
            current_scale: 1.0,
        }
    }

    /// A change that turns a head on and leaves its size alone.
    fn wanting(name: &str) -> HeadChange {
        HeadChange {
            name: name.to_owned(),
            enabled: true,
            ..Default::default()
        }
    }

    /// A remembered placement for a head that is switched off.
    fn remembered(x: i32, y: i32) -> crate::state::RememberedOutput {
        crate::state::RememberedOutput {
            x,
            y,
            transform: Transform::Normal,
            scale: 1.0,
            mode: None,
        }
    }

    /// Validate against heads and no memory, as the nested backend does: a mode
    /// the display never advertised is allowed there.
    fn validate(heads: &[HeadFacts], changes: &[HeadChange]) -> bool {
        validate_output_configuration(heads, changes, &HashMap::new(), false)
    }

    /// The bound the pointer clamp depends on is the rectangle's far edge, not
    /// its origin. A head placed at a coordinate inside `MAX_LAYOUT_COORD`
    /// whose width carries it past the bound is refused; one whose rectangle
    /// exactly reaches the bound is not.
    #[test]
    fn a_configuration_that_pushes_a_far_edge_past_the_bound_is_refused() {
        let heads = [head("DP-1", true, 0, 0)];
        assert!(
            validate(&heads, &[wanting("DP-1")]),
            "a head left where it already is must be accepted"
        );

        let mut at_bound = wanting("DP-1");
        at_bound.position = Some(Point::from((MAX_LAYOUT_COORD - 1920, 0)));
        assert!(
            validate(&heads, &[at_bound]),
            "the rectangle that exactly reaches the bound is inside it"
        );

        let mut past = wanting("DP-1");
        past.position = Some(Point::from((MAX_LAYOUT_COORD - 100, 0)));
        assert!(
            !validate(&heads, &[past]),
            "a position inside the coordinate bound whose far edge is past it must be refused"
        );

        // Same for the negative edge, which the bound is symmetric about.
        let mut past_negative = wanting("DP-1");
        past_negative.position = Some(Point::from((-(MAX_LAYOUT_COORD - 100), 0)));
        assert!(!validate(&heads, &[past_negative]));
    }

    /// The rules do not each stand alone: every head's current rectangle and
    /// every change are bounded together, and a configuration is refused whole
    /// if any part of it would land outside the layout. Turning the second
    /// screen off is fine on its own; moving the remaining one past the bound
    /// is refused on its own; both together are refused.
    #[test]
    fn a_configuration_is_judged_as_a_whole() {
        let heads = [head("eDP-1", true, 0, 0), head("DP-1", true, 1920, 0)];

        let mut off = wanting("DP-1");
        off.enabled = false;
        assert!(
            validate(&heads, &[off.clone()]),
            "one of two screens going off leaves the other on"
        );

        let mut past = wanting("eDP-1");
        past.position = Some(Point::from((MAX_LAYOUT_COORD - 100, 0)));
        assert!(
            !validate(&heads, &[past.clone()]),
            "the moved head's rectangle has to fit"
        );

        assert!(
            !validate(&heads, &[off, past]),
            "a configuration whose other half is outside the layout is refused whole"
        );
    }

    /// A head already outside the bound is refused before any change is
    /// read, so a client cannot move a broken layout into place one head at a
    /// time.
    #[test]
    fn a_head_already_outside_the_bound_refuses_the_configuration() {
        let heads = [
            head("eDP-1", true, 0, 0),
            head("DP-1", true, MAX_LAYOUT_COORD - 100, 0),
        ];
        assert!(
            !validate(&heads, &[wanting("eDP-1")]),
            "the layout as it stands has to be inside the bound before a change is judged"
        );
    }

    /// The exception the trap above used to forbid: a configuration that
    /// disables the out-of-bound head, or repairs it by naming a position
    /// inside the bound, passes — the desk it leaves behind is the one that
    /// is judged. One that leaves the bad rectangle standing is still
    /// refused, whether it names the bad head innocuously or not at all.
    #[test]
    fn a_configuration_that_disables_or_repairs_the_out_of_bound_head_passes() {
        let heads = [
            head("eDP-1", true, 0, 0),
            head("DP-1", true, MAX_LAYOUT_COORD - 100, 0),
        ];

        let mut off = wanting("DP-1");
        off.enabled = false;
        assert!(
            validate(&heads, &[off.clone()]),
            "disabling the head carrying the bad rectangle leaves a legal desk"
        );

        let mut repair = wanting("DP-1");
        repair.position = Some(Point::from((1920, 0)));
        assert!(
            validate(&heads, &[repair]),
            "naming a legal position for the bad head repairs it"
        );

        // Leaving it standing is refused both ways: named without a repair,
        // and not named at all.
        assert!(
            !validate(&heads, &[wanting("DP-1")]),
            "naming the bad head without repairing it still leaves a bad rectangle"
        );
        assert!(
            !validate(&heads, &[wanting("eDP-1")]),
            "a configuration that does not touch the bad head leaves the bad layout standing"
        );

        // And disabling it while leaving nothing on is the turn-everything-off
        // refusal, not the repair: the still-on guard still applies.
        let solo = [head("DP-1", true, MAX_LAYOUT_COORD - 100, 0)];
        let mut solo_off = wanting("DP-1");
        solo_off.enabled = false;
        assert!(
            !validate(&solo, &[solo_off]),
            "disabling the only head is refused for leaving nothing on, repairs or not"
        );
    }

    /// A position or a mode naming a mirror sink is not a layout anybody can
    /// honour: the sink follows its source, and honouring it would map the
    /// sink into `Space` as an independent rectangle — the invariant
    /// `output.configure` already enforces (`a mirror sink has no independent
    /// logical position`). Power is the sink's own in the management path: a
    /// disabled sink is lit dark and re-enabling returns to mirroring, so
    /// neither breaks the invariant and neither is refused.
    #[test]
    fn a_position_or_mode_naming_a_mirror_sink_is_refused() {
        let mut sink = head("DP-2", true, 0, 0);
        sink.mirrored = true;
        let heads = [head("eDP-1", true, 0, 0), sink];

        let mut positioned = wanting("DP-2");
        positioned.position = Some(Point::from((1920, 0)));
        assert!(
            !validate(&heads, &[positioned]),
            "a mirror sink has no independent position to name"
        );

        let mut moded = wanting("DP-2");
        moded.mode = Some(hd());
        assert!(
            !validate(&heads, &[moded]),
            "a mirror sink follows its source's mode, so naming one is refused"
        );

        let mut off = wanting("DP-2");
        off.enabled = false;
        assert!(
            validate(&heads, &[off]),
            "turning a sink off is its own power and leaves the source lit"
        );
        assert!(
            validate(&heads, &[wanting("DP-2")]),
            "naming the sink with no geometry to change is a no-op, not a rectangle"
        );
    }

    /// The last screen on is the one thing a session cannot undo from inside
    /// itself, so a configuration that would leave none is refused even though
    /// each change in it is acceptable on its own.
    #[test]
    fn a_configuration_that_turns_every_output_off_is_refused() {
        let heads = [head("eDP-1", true, 0, 0), head("DP-1", true, 1920, 0)];
        let mut e_dp = wanting("eDP-1");
        e_dp.enabled = false;
        let mut dp = wanting("DP-1");
        dp.enabled = false;
        assert!(validate(&heads, &[e_dp.clone()]), "one of two may go");
        assert!(
            !validate(&heads, &[e_dp.clone(), dp]),
            "turning off every output leaves nothing to turn one back on from"
        );

        // And a head that is off cannot come on in the same configuration that
        // turns the only live one off, unless it really is named as coming on.
        let heads = [head("eDP-1", true, 0, 0), head("DP-1", false, 1920, 0)];
        assert!(!validate(&heads, &[e_dp]), "the disabled head is not live");
        let heads = [head("eDP-1", true, 0, 0), head("DP-1", false, 0, 0)];
        let mut e_dp = wanting("eDP-1");
        e_dp.enabled = false;
        assert!(
            validate(&heads, &[e_dp.clone(), wanting("DP-1")]),
            "a configuration that swaps which screen is on leaves one on"
        );
    }

    /// A mirror sink has no rectangle of its own: it follows its source's mode
    /// and position, so a stale placement cannot refuse a configuration. It is
    /// still a screen that is scanning out, though — turning off its source
    /// promotes it, which is why `output.configure` accepts that disable — so
    /// it keeps the session lit.
    #[test]
    fn a_mirror_sink_has_no_rectangle_but_still_counts_as_a_screen() {
        let mut sink = head("DP-2", true, MAX_LAYOUT_COORD, MAX_LAYOUT_COORD);
        sink.mirrored = true;
        sink.mirror_source = Some("eDP-1".to_owned());
        let heads = [head("eDP-1", true, 0, 0), sink];

        assert!(
            validate(&heads, &[wanting("eDP-1")]),
            "a sink's stale position is not in the layout, so it cannot refuse a configuration"
        );

        let mut off = wanting("eDP-1");
        off.enabled = false;
        assert!(
            validate(&heads, &[off.clone()]),
            "a sink still scanning out keeps the desk lit when its source goes off"
        );

        // Turning both off really does leave nothing lit.
        let mut sink_off = wanting("DP-2");
        sink_off.enabled = false;
        assert!(
            !validate(&heads, &[off, sink_off]),
            "a sink that is also turned off is not a screen left on"
        );
    }

    /// `configure_mirror` requires the sink and its source to match exactly
    /// in transformed size and scale. Validation used to skip the sink when
    /// projecting, so a change to the *source's* mode, scale or transform was
    /// accepted while the pair no longer matched — the invariant was only
    /// re-checked if somebody later re-ran `configure_mirror`. A change that
    /// breaks the match on either member is refused whole here, and one that
    /// leaves the pair matching is accepted.
    ///
    /// The sink cannot be given a mode of its own (`a_position_or_mode_naming_
    /// a_mirror_sink_is_refused` pins the earlier guard that refuses it), so
    /// "both members moved together" is not reachable as a pair of mode
    /// changes: the match-preserving case here is the one the guard does let
    /// through — a scale naming the sink that already agrees with its source.
    #[test]
    fn a_configuration_that_breaks_the_mirror_match_is_refused() {
        let mut sink = head("DP-2", true, 1920, 0);
        sink.mirrored = true;
        sink.mirror_source = Some("eDP-1".to_owned());
        let heads = [head("eDP-1", true, 0, 0), sink];

        // A mode change naming only the source: the sink keeps the old mode.
        let mut source_mode = wanting("eDP-1");
        source_mode.mode = Some(OutputMode {
            size: (1280, 720).into(),
            refresh: 60_000,
        });
        assert!(
            !validate(&heads, &[source_mode]),
            "changing only the source's mode breaks the exact match the sink needs"
        );

        // The same, naming only the sink. (Refused before the match is even
        // judged: a sink may not be given a mode of its own at all — see the
        // no-independent-mode rule in `validate_output_configuration` — so a
        // sink-only mode change is refused even though it would also break
        // the match.)
        let mut sink_mode = wanting("DP-2");
        sink_mode.mode = Some(OutputMode {
            size: (1280, 720).into(),
            refresh: 60_000,
        });
        assert!(
            !validate(&heads, &[sink_mode]),
            "a sink may not name a mode of its own"
        );

        // A scale change naming only the source.
        let mut source_scale = wanting("eDP-1");
        source_scale.scale = Some(2.0);
        assert!(
            !validate(&heads, &[source_scale]),
            "changing only the source's scale breaks the match"
        );

        // A change that keeps the match is accepted. A mode naming the sink
        // is refused by the no-rectangle guard above, so the reachable
        // match-preserving change is a scale that already agrees with the
        // source.
        let mut sink_same_scale = wanting("DP-2");
        sink_same_scale.scale = Some(1.0);
        assert!(
            validate(&heads, &[sink_same_scale]),
            "a change that leaves the sink and source matching is accepted"
        );

        // Both members to the same new shape: the match is kept. A sink may
        // not be handed a mode of its own (the no-independent-mode rule in
        // `validate_output_configuration`), so "both moved together" is
        // expressed the way the pair lawfully moves: a scale naming both,
        // which is what the match check reads.
        let mut both_source = wanting("eDP-1");
        both_source.scale = Some(2.0);
        let mut both_sink = wanting("DP-2");
        both_sink.scale = Some(2.0);
        assert!(
            validate(&heads, &[both_source, both_sink]),
            "moving both members of the pair together keeps the match"
        );

        // The same move expressed through `mode` cannot take the sink along:
        // a sink has no mode of its own, so naming one is refused before the
        // match is judged. A pair is moved by detaching the mirror, not by
        // configuring the sink.
        let mut both_source = wanting("eDP-1");
        both_source.mode = Some(OutputMode {
            size: (1280, 720).into(),
            refresh: 60_000,
        });
        let mut both_sink = wanting("DP-2");
        both_sink.mode = Some(OutputMode {
            size: (1280, 720).into(),
            refresh: 60_000,
        });
        assert!(
            !validate(&heads, &[both_source, both_sink]),
            "a matched pair cannot be moved by naming the sink's mode: a sink has none of its own"
        );

        // And a configuration that touches neither member's shape is still
        // accepted — the match is only judged when it is at stake.
        assert!(
            validate(&heads, &[wanting("eDP-1")]),
            "leaving the pair alone must not refuse a configuration"
        );
    }

    /// A configuration names heads by name, and a name that is not a head any
    /// more is refused rather than skipped: the client configured a layout that
    /// no longer exists.
    #[test]
    fn a_configuration_naming_an_output_that_is_gone_is_refused() {
        let heads = [head("eDP-1", true, 0, 0)];
        assert!(!validate(&heads, &[wanting("HDMI-A-1")]));
    }

    /// A mode the connector never advertised cannot be programmed on real
    /// hardware; nested and headless invent modes, so the same change is
    /// accepted there. This is the one answer that depends on the backend,
    /// which is why the backend is an argument of the rule.
    #[test]
    fn a_mode_the_display_never_offered_is_refused_only_on_hardware() {
        let heads = [head("DP-1", true, 0, 0)];
        let mut change = wanting("DP-1");
        change.mode = Some(OutputMode {
            size: (2560, 1440).into(),
            refresh: 59_000,
        });
        assert!(!validate_output_configuration(
            &heads,
            &[change.clone()],
            &HashMap::new(),
            true
        ));
        assert!(validate_output_configuration(
            &heads,
            &[change],
            &HashMap::new(),
            false
        ));

        // A mode with no area is not a mode on either backend.
        let mut empty = wanting("DP-1");
        empty.mode = Some(OutputMode {
            size: (0, 1080).into(),
            refresh: 60_000,
        });
        assert!(!validate(&heads, &[empty]));
    }

    /// A custom mode is a framebuffer and a modeline, so its size is bounded
    /// whatever the backend: a size-only check belongs to the request, not to
    /// whether a display might have offered it.
    #[test]
    fn a_custom_mode_larger_than_the_compositor_carries_is_refused() {
        let heads = [head("DP-1", true, 0, 0)];
        let mut change = wanting("DP-1");
        change.custom_mode = true;
        change.mode = Some(OutputMode {
            size: (MAX_MODE_DIM + 1, 1080).into(),
            refresh: 60_000,
        });
        assert!(!validate(&heads, &[change]));
    }

    /// A scale is refused before it reaches the renderer, and the projected
    /// size refuses it as well rather than validating a rectangle that does not
    /// exist.
    #[test]
    fn an_unusable_scale_in_a_change_is_refused() {
        let heads = [head("DP-1", true, 0, 0)];
        for bad in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            MAX_OUTPUT_SCALE + 0.5,
        ] {
            let mut change = wanting("DP-1");
            change.scale = Some(bad);
            assert!(!validate(&heads, &[change]), "scale {bad} must be refused");
        }
    }

    /// A head coming back on without naming a position lands where it is
    /// remembered, so that is the rectangle that has to be inside the bound —
    /// not the placeholder the head was read with while it was off.
    #[test]
    fn a_returning_head_is_bounded_where_it_will_be_put_back() {
        let heads = [head("DP-1", false, 0, 0)];
        let mut memory = HashMap::new();
        memory.insert("DP-1".to_owned(), remembered(MAX_LAYOUT_COORD - 100, 0));
        assert!(
            !validate_output_configuration(&heads, &[wanting("DP-1")], &memory, false),
            "the remembered placement is the rectangle the layout will use"
        );

        memory.insert("DP-1".to_owned(), remembered(0, 0));
        assert!(validate_output_configuration(
            &heads,
            &[wanting("DP-1")],
            &memory,
            false
        ));
    }

    /// A head with no memory and no named position is appended to the right of
    /// everything, as `set_output_enabled` places it, and that rectangle is
    /// validated too — so the last head a full layout can no longer accept is
    /// refused instead of being wrapped or placed off the edge.
    #[test]
    fn a_new_head_is_bounded_where_it_will_be_placed() {
        let heads = [
            head("eDP-1", true, MAX_LAYOUT_COORD - 1920, 0),
            head("DP-1", false, 0, 0),
        ];
        assert!(
            !validate(&heads, &[wanting("DP-1")]),
            "a head appended past the bound must be refused"
        );
    }

    #[test]
    fn every_transform_survives_the_round_trip() {
        // A client sends the wl_output number and the compositor stores its
        // own enum. Both have eight variants with the same names, which is why
        // a mismatch here would be invisible until a monitor rotated the wrong
        // way.
        for (wl, ours) in [
            (wl_output::Transform::Normal, Transform::Normal),
            (wl_output::Transform::_90, Transform::_90),
            (wl_output::Transform::_180, Transform::_180),
            (wl_output::Transform::_270, Transform::_270),
            (wl_output::Transform::Flipped, Transform::Flipped),
            (wl_output::Transform::Flipped90, Transform::Flipped90),
            (wl_output::Transform::Flipped180, Transform::Flipped180),
            (wl_output::Transform::Flipped270, Transform::Flipped270),
        ] {
            assert_eq!(transform_from_wl(wl), ours);
            let back: wl_output::Transform = ours.into();
            assert_eq!(back, wl);
        }
    }

    #[test]
    fn layout_coordinates_are_bounded() {
        assert!(layout_coord_ok(0));
        assert!(layout_coord_ok(MAX_LAYOUT_COORD));
        assert!(layout_coord_ok(-MAX_LAYOUT_COORD));
        assert!(!layout_coord_ok(MAX_LAYOUT_COORD + 1));
        assert!(!layout_coord_ok(-(MAX_LAYOUT_COORD + 1)));
        assert!(!layout_coord_ok(i32::MIN));
        assert!(!layout_coord_ok(i32::MAX));
    }

    #[test]
    fn layout_rectangles_keep_their_far_edge_in_bounds() {
        assert!(layout_rect_ok(0, 0, 1920, 1080));
        assert!(layout_rect_ok(
            MAX_LAYOUT_COORD - MAX_MODE_DIM,
            0,
            MAX_MODE_DIM,
            10
        ));
        assert!(layout_rect_ok(
            -(MAX_LAYOUT_COORD - MAX_MODE_DIM),
            0,
            MAX_MODE_DIM,
            10
        ));

        // The origin is inside the bound but the far edge would not be.
        assert!(!layout_rect_ok(MAX_LAYOUT_COORD, 0, 1, 1));
        assert!(!layout_rect_ok(0, 0, 0, 1));
        assert!(!layout_rect_ok(
            i32::MIN,
            i32::MIN,
            MAX_MODE_DIM,
            MAX_MODE_DIM
        ));
    }

    #[test]
    fn negative_origins_keep_their_far_edge_in_bounds() {
        // A monitor to the left of, or above, the first one: the rectangle
        // is measured from the origin, so `|loc| + size` is the far edge
        // whichever side of zero the monitor sits on.
        let at_bound = MAX_LAYOUT_COORD - 1920;
        assert!(layout_rect_ok(-at_bound, 0, 1920, 1080));
        assert!(layout_rect_ok(0, -at_bound, 10, 1920));
        assert!(layout_rect_ok(-at_bound, -at_bound, 1920, 1920));
        // One pixel further left and the far edge is one past the bound,
        // even though the origin itself is still inside it.
        assert!(layout_coord_ok(-at_bound - 1));
        assert!(!layout_rect_ok(-at_bound - 1, 0, 1920, 1080));
        assert!(!layout_rect_ok(0, -at_bound - 1, 10, 1920));
        // The coordinate check alone passes both of these; the rectangle
        // check is what refuses them.
        assert!(layout_coord_ok(MAX_LAYOUT_COORD));
        assert!(!layout_rect_ok(MAX_LAYOUT_COORD, 0, 1920, 1080));
        assert!(!layout_rect_ok(-MAX_LAYOUT_COORD, 0, 1920, 1080));
    }

    #[test]
    fn extreme_coordinates_do_not_overflow_the_checks() {
        // `i32::MIN.abs()` would overflow; the checks widen to i64 first, so
        // the extremes are refused rather than panicking (debug) or wrapping
        // into the accepted range (release).
        for extreme in [i32::MIN, i32::MAX] {
            assert!(!layout_coord_ok(extreme));
            assert!(!layout_rect_ok(extreme, 0, 1, 1));
            assert!(!layout_rect_ok(0, extreme, 1, 1));
            assert!(!layout_rect_ok(
                extreme,
                extreme,
                MAX_MODE_DIM,
                MAX_MODE_DIM
            ));
            assert!(!projected_rect_ok(
                extreme,
                0,
                (1920, 1080).into(),
                Transform::Normal,
                1.0
            ));
            assert!(!projected_rect_ok(
                0,
                extreme,
                (1920, 1080).into(),
                Transform::Normal,
                1.0
            ));
        }
        // Negative and zero sizes are not rectangles, whatever the origin.
        for (width, height) in [(0, 1080), (1920, 0), (-1, 1080), (1920, -1), (i32::MIN, 1)] {
            assert!(!layout_rect_ok(0, 0, width, height));
        }
        assert!(!custom_mode_size_ok(0, 0));
        assert!(!custom_mode_size_ok(i32::MIN, 1080));
        assert!(!custom_mode_size_ok(1920, i32::MIN));
        assert!(!custom_mode_ok(0, 1080, 60_000));
        assert!(!custom_mode_ok(-1920, 1080, 60_000));
        assert!(!custom_mode_ok(1920, -1080, 60_000));
    }

    #[test]
    fn the_shell_buffer_is_bounded_by_the_layout_it_spans() {
        // One monitor far from the origin is a small frame: the shell's
        // buffer is the span of the rectangles, not the position of the
        // first one.
        let alone = layout_extent([(20_000, 0, 1920, 1080)]).expect("one rectangle spans");
        assert_eq!(alone, (1920, 1080));
        assert!(layout_extent_ok(alone));

        // Beside a screen at zero it is a 21920-pixel-wide desk. Every
        // coordinate passes `layout_coord_ok` and both rectangles pass
        // `layout_rect_ok` — which is exactly what let this through.
        assert!(layout_rect_ok(20_000, 0, 1920, 1080));
        let pair = layout_extent([(0, 0, 1920, 1080), (20_000, 0, 1920, 1080)])
            .expect("two rectangles span");
        assert_eq!(pair, (21920, 1080));
        assert!(!layout_extent_ok(pair));

        // The ceiling is a mode's own largest edge, exactly, on both axes.
        let at_cap = layout_extent([(0, 0, MAX_MODE_DIM, 1080)]).expect("one rectangle spans");
        assert!(layout_extent_ok(at_cap));
        let over = layout_extent([(0, 0, MAX_MODE_DIM, 1080), (MAX_MODE_DIM, 0, 1, 1)])
            .expect("two rectangles span");
        assert_eq!(over, (i64::from(MAX_MODE_DIM) + 1, 1080));
        assert!(!layout_extent_ok(over));

        // A monitor above the first one spans the same distance as one below
        // it: the extent is measured between the far edges, not from zero.
        let stacked = layout_extent([(0, -8192, 1920, 8192), (0, 0, 1920, 8192)])
            .expect("two rectangles span");
        assert_eq!(stacked, (1920, 16384));
        assert!(layout_extent_ok(stacked));
        let taller = layout_extent([(0, -8193, 1920, 8193), (0, 0, 1920, 8192)])
            .expect("two rectangles span");
        assert_eq!(taller, (1920, 16385));
        assert!(!layout_extent_ok(taller));

        // No geometry at all is not a frame to refuse: a head that is on
        // without a mode has no rectangle yet and is validated when it gets
        // one.
        assert_eq!(layout_extent(Vec::new()), None);
    }

    #[test]
    fn an_extent_from_extreme_coordinates_is_refused_rather_than_wrapped() {
        // `layout_rect_ok` keeps these out of a real layout; the extent
        // arithmetic must not turn two refused rectangles into a plausible
        // small frame if a caller ever skips that check.
        let extreme = layout_extent([
            (i32::MIN, i32::MIN, i32::MAX, i32::MAX),
            (i32::MAX, i32::MAX, i32::MAX, i32::MAX),
        ])
        .expect("two rectangles span");
        assert!(extreme.0 > i64::from(MAX_MODE_DIM));
        assert!(extreme.1 > i64::from(MAX_MODE_DIM));
        assert!(!layout_extent_ok(extreme));
    }

    #[test]
    fn fractional_scales_round_up_to_the_logical_size_the_layout_uses() {
        // `Space::output_geometry` divides by the scale and ceilings. These
        // are the sizes it produces at the fractional scales real panels
        // use; pinning them is what stops a validator from rounding
        // (1097 for 1920 at 1.75) and accepting a far edge the layout then
        // puts past the bound.
        let cases: &[(i32, i32, f64, i32, i32)] = &[
            // (mode w, mode h, scale, logical w, logical h)
            (1920, 1080, 1.25, 1536, 864),
            (2560, 1440, 1.25, 2048, 1152),
            (3840, 2160, 1.25, 3072, 1728),
            (1366, 768, 1.25, 1093, 615),
            (1920, 1080, 1.5, 1280, 720),
            (2560, 1440, 1.5, 1707, 960),
            (1366, 768, 1.5, 911, 512),
            (1920, 1080, 1.75, 1098, 618),
            (2560, 1440, 1.75, 1463, 823),
            (1366, 768, 1.75, 781, 439),
            (3440, 1440, 1.75, 1966, 823),
        ];
        for &(mode_w, mode_h, scale, logical_w, logical_h) in cases {
            let size = logical_size((mode_w, mode_h).into(), Transform::Normal, scale)
                .unwrap_or_else(|| panic!("scale {scale} must be accepted"));
            assert_eq!(
                (size.w, size.h),
                (logical_w, logical_h),
                "{mode_w}x{mode_h} at {scale}"
            );
        }
        // Exact divisions stay exact: ceiling an exact quotient must not
        // add the pixel a rounding validator would.
        assert_eq!(
            logical_size((1920, 1080).into(), Transform::Normal, 1.25).map(|s| (s.w, s.h)),
            Some((1536, 864))
        );
        // A rotated output swaps the axes before the division.
        let rotated = logical_size((1920, 1080).into(), Transform::_90, 1.5)
            .expect("scale 1.5 must be accepted");
        assert_eq!((rotated.w, rotated.h), (720, 1280));
        // A scale an output cannot carry has no logical size to validate.
        for bad in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            1e300,
            MAX_OUTPUT_SCALE + 0.5,
        ] {
            assert!(
                logical_size((1920, 1080).into(), Transform::Normal, bad).is_none(),
                "scale {bad} must have no logical size"
            );
        }
    }

    #[test]
    fn projected_rectangles_are_checked_at_the_bound() {
        let mode: Size<i32, Physical> = (1920, 1080).into();
        // At 1.75 the logical width is 1098 (ceiling), so the origin that
        // exactly reaches 2^20 is `MAX_LAYOUT_COORD - 1098`; a rounding
        // validator (1097) would accept one pixel more.
        let exact = MAX_LAYOUT_COORD - 1098;
        assert!(projected_rect_ok(exact, 0, mode, Transform::Normal, 1.75));
        assert!(!projected_rect_ok(
            exact + 1,
            0,
            mode,
            Transform::Normal,
            1.75
        ));
        assert!(projected_rect_ok(-exact, 0, mode, Transform::Normal, 1.75));
        assert!(!projected_rect_ok(
            -exact - 1,
            0,
            mode,
            Transform::Normal,
            1.75
        ));
        // The same mode at scale 1.0 is wider, and reaches the bound sooner.
        let wide = MAX_LAYOUT_COORD - 1920;
        assert!(projected_rect_ok(wide, 0, mode, Transform::Normal, 1.0));
        assert!(!projected_rect_ok(
            wide + 1,
            0,
            mode,
            Transform::Normal,
            1.0
        ));
        // A tiny scale is inside `output_scale_ok` but makes the logical
        // rectangle enormous: 16384 physical pixels at 1/64 are exactly
        // 2^20 logical, which fits only at the origin; one pixel more of
        // mode, or any offset, is past the bound.
        let huge: Size<i32, Physical> = (MAX_MODE_DIM, 1080).into();
        assert!(projected_rect_ok(0, 0, huge, Transform::Normal, 0.015625));
        assert!(!projected_rect_ok(1, 0, huge, Transform::Normal, 0.015625));
        assert!(!projected_rect_ok(
            0,
            0,
            (MAX_MODE_DIM, 1080).into(),
            Transform::Normal,
            0.001
        ));
        // An unusable scale never validates, wherever the origin is.
        for bad in [0.0, f64::NAN, f64::INFINITY, 1e300] {
            assert!(!projected_rect_ok(0, 0, mode, Transform::Normal, bad));
        }
    }

    #[test]
    fn custom_mode_refresh_is_bounded_and_never_zero() {
        assert!(custom_mode_ok(1920, 1080, 60_000));
        assert!(custom_mode_ok(1920, 1080, MAX_CUSTOM_REFRESH));
        // Zero is "no refresh" on the wire, not a mode: a custom mode
        // carries its own, so zero is refused here where the whole mode is
        // judged.
        assert!(!custom_mode_ok(1920, 1080, 0));
        assert!(!custom_mode_ok(1920, 1080, -1));
        assert!(!custom_mode_ok(1920, 1080, MAX_CUSTOM_REFRESH + 1));
        assert!(!custom_mode_ok(1920, 1080, i32::MAX));
        assert!(!custom_mode_ok(1920, 1080, i32::MIN));
    }

    #[test]
    fn dead_stopped_and_over_cap_managers_are_dropped() {
        // What the retain in `prune_managers` keeps: alive and still in use.
        assert!(manager_entry_is_live(true, false));
        assert!(!manager_entry_is_live(false, false));
        assert!(!manager_entry_is_live(true, true));
        assert!(!manager_entry_is_live(false, true));

        // One under the cap leaves room for the binding being made; at the cap
        // the oldest entry is retired first, so a client's count stays at
        // MAX_MANAGERS_PER_CLIENT rather than growing with every bind.
        assert!(!manager_cap_reached(MAX_MANAGERS_PER_CLIENT - 1));
        assert!(manager_cap_reached(MAX_MANAGERS_PER_CLIENT));
        assert!(manager_cap_reached(MAX_MANAGERS_PER_CLIENT + 1));
    }

    #[test]
    fn custom_modes_have_dimension_and_pixel_bounds() {
        assert!(custom_mode_size_ok(1920, 1080));
        assert!(custom_mode_size_ok(1, MAX_MODE_DIM));
        assert!(!custom_mode_size_ok(0, 1080));
        assert!(!custom_mode_size_ok(-1, 1080));
        assert!(!custom_mode_size_ok(MAX_MODE_DIM + 1, 1));
        assert!(!custom_mode_size_ok(1, MAX_MODE_DIM + 1));

        // Both dimensions fit, but the product is past MAX_MODE_PIXELS.
        assert!(!custom_mode_size_ok(MAX_MODE_DIM, MAX_MODE_DIM));
    }

    #[test]
    fn output_scales_are_bounded() {
        // What real outputs ask for.
        for good in [1.0, 1.25, 1.5, 1.75, 2.0, 3.0, MAX_OUTPUT_SCALE] {
            assert!(output_scale_ok(good), "{good} must be accepted");
        }
        // Zero and negatives never were allowed; NaN and an infinity are not
        // finite; and 1e300 is the one this test exists for — finite, positive
        // and large enough to collapse geometry and overflow the cursor.
        for bad in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1e300,
            MAX_OUTPUT_SCALE + 0.5,
        ] {
            assert!(!output_scale_ok(bad), "{bad} must be refused");
        }
    }
}
