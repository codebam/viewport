// SPDX-License-Identifier: GPL-3.0-or-later
//
// wlr-foreign-toplevel-management-v1: the window list, and acting on it.
//
// The compositor already publishes ext-foreign-toplevel-list, which is the
// newer, read-only protocol — a screen-share picker can see the windows. What
// that one cannot do is ask for anything, and asking is the point: `rofi -show
// window`, wofi, wlrctl and every taskbar with a click-to-focus list need to
// say "focus that one" or "close that one". An alt-tab replacement written as
// an ordinary client cannot work without it.
//
// Smithay implements the read-only half and not this one, so the dispatch is
// here. Both describe the same windows, because a client that binds only one
// of them must not see a different desktop from a client that binds the other.
//
// Activate and close act on the window here; fullscreen, maximize and minimize
// go through the same apply path as the shell's requests and tell the shell the
// new state, because it owns the layout. set_rectangle is deliberately ignored:
// it says where a taskbar drew the entry, which matters only for an animation.

use std::collections::HashMap;

use smithay::output::Output;
use smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::{
    zwlr_foreign_toplevel_handle_v1::{self, State as HandleState, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::{
    backend::ClientId, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};

use crate::state::trusted_native;

/// Version 3: `parent` arrived there, and a taskbar that cannot see which
/// window a dialogue belongs to lists it as though it were its own program.
///
/// That event is the only thing version 3 adds, so advertising it is a promise
/// to send one — which is what [`ForeignToplevelState::announce_parent`] does.
/// A manager that binds below it is told everything else and nothing about a
/// parent, because an event its protocol does not have is a protocol error.
pub(crate) const VERSION: u32 = 3;

/// One window, as the outside sees it.
#[derive(Debug, Clone, Default)]
pub struct Toplevel {
    pub title: String,
    pub app_id: String,
    pub activated: bool,
    pub maximized: bool,
    pub minimized: bool,
    pub fullscreen: bool,
    /// The outputs it is on, so a taskbar per monitor can show its own
    /// windows.
    pub outputs: Vec<Output>,
    /// The window this one belongs to, if it is a dialog, as a view id.
    ///
    /// This is what version 3 is for: a taskbar that is not told keeps
    /// listing a save dialogue, or a file chooser opened on behalf of a
    /// browser, as though the user had started it as its own program.
    pub parent: Option<u32>,
}

/// What the compositor has to be able to do for a request to mean anything.
pub trait ForeignToplevelHandler {
    fn foreign_toplevel_state(&mut self) -> &mut ForeignToplevelState;

    /// Focus a window. The request names a seat, but there is only one here,
    /// so any request is for ours.
    fn activate_toplevel(&mut self, id: u32);

    /// Ask it to close. Asking is all a compositor may do: a client is
    /// entitled to put up "save your work?" instead.
    fn close_toplevel(&mut self, id: u32);

    /// Fullscreen is the shell's decision — it owns the layout and the bar —
    /// so this forwards rather than applies, and the state comes back the
    /// ordinary way.
    fn fullscreen_toplevel(&mut self, id: u32, fullscreen: bool);

    fn maximize_toplevel(&mut self, id: u32, maximized: bool);

    fn minimize_toplevel(&mut self, id: u32, minimized: bool);
}

/// One handle a client holds for one window, and the manager that made it.
///
/// The manager is kept with the handle because a manager can go away before
/// its handles do: after `stop` the protocol says nothing else is sent on
/// them, and a client is only asked to destroy them at its leisure. Writing
/// to a finished manager is a protocol error, and keeping the handle would
/// leak one per window for every taskbar restart.
#[derive(Debug, Clone)]
struct Handle {
    manager: ZwlrForeignToplevelManagerV1,
    resource: ZwlrForeignToplevelHandleV1,
}

/// The global, the windows, and the handles each client holds for them.
#[derive(Debug, Default)]
pub struct ForeignToplevelState {
    managers: Vec<ZwlrForeignToplevelManagerV1>,
    /// Keyed by view id, which is what every request comes back as.
    toplevels: HashMap<u32, Toplevel>,
    /// One handle per manager per window.
    handles: HashMap<u32, Vec<Handle>>,
}

impl ForeignToplevelState {
    pub fn new<D>(display: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwlrForeignToplevelManagerV1, ()> + 'static,
    {
        display.create_global::<D, ZwlrForeignToplevelManagerV1, _>(VERSION, ());
        Self::default()
    }

    /// A window has appeared.
    ///
    /// `outputs` is what it is on at the moment of announcing — usually
    /// nothing, because a window is announced when its client first commits,
    /// and it is placed only once the shell has answered — and
    /// [`ForeignToplevelState::set_outputs`] keeps it true afterwards, as the
    /// shell moves it between screens. Without both halves a taskbar drawn
    /// per monitor cannot tell which of its lists a window belongs in.
    ///
    /// `parent` is the window a dialogue belongs to, if it belongs to one, and
    /// it goes out as the version 3 `parent` event once both handles exist —
    /// see [`ForeignToplevelState::announce_parent`]. It is not carried by the
    /// handle's own announcement because the event names another handle
    /// object, which may not have been made yet.
    // Every parameter is one fact the announcement carries: a title, an app
    // id, four state flags, the screens and the window it belongs to. The
    // handle's own events take them one at a time; this is the batch.
    #[allow(clippy::too_many_arguments)]
    pub fn add<D>(
        &mut self,
        dh: &DisplayHandle,
        id: u32,
        title: &str,
        app_id: &str,
        state: (bool, bool, bool, bool),
        outputs: Vec<Output>,
        parent: Option<u32>,
    ) where
        D: Dispatch<ZwlrForeignToplevelHandleV1, HandleData> + 'static,
    {
        self.prune();
        self.add_unpruned::<D>(dh, id, title, app_id, state, outputs, parent);
    }

    /// [`ForeignToplevelState::add`] without the [`ForeignToplevelState::prune`]
    /// at the front: the pass that prunes has just done so, and a second scan
    /// of every manager and handle per window is the same work the hoist
    /// exists to avoid.
    #[allow(clippy::too_many_arguments)]
    pub fn add_unpruned<D>(
        &mut self,
        dh: &DisplayHandle,
        id: u32,
        title: &str,
        app_id: &str,
        state: (bool, bool, bool, bool),
        outputs: Vec<Output>,
        parent: Option<u32>,
    ) where
        D: Dispatch<ZwlrForeignToplevelHandleV1, HandleData> + 'static,
    {
        let (activated, maximized, minimized, fullscreen) = state;
        let toplevel = Toplevel {
            title: title.to_owned(),
            app_id: app_id.to_owned(),
            activated,
            maximized,
            minimized,
            fullscreen,
            outputs,
            // A window named as its own parent — an X11 `transient_for`
            // pointing at itself — has no parent to name: the `parent` event
            // would carry the window's own handle, and a taskbar grouping
            // dialogs under their program draws the window under itself.
            parent: parent.filter(|&candidate| candidate != id),
        };
        let previous = self.toplevels.insert(id, toplevel.clone());
        self.handles.entry(id).or_default();

        if let Some(previous) = previous {
            // The same window, announced again. Publishing a handle per
            // manager would list one window twice in every taskbar, and the
            // vec would gain an entry that nothing reclaims; refresh what the
            // handles that already exist say instead.
            let (entered, left) = output_delta(&previous.outputs, &toplevel.outputs);
            let reparented = previous.parent != toplevel.parent;
            let handles = self.handles.get(&id).cloned().unwrap_or_default();
            for entry in &handles {
                let Some(client) = entry.resource.client() else {
                    continue;
                };
                entry.resource.title(toplevel.title.clone());
                entry.resource.app_id(toplevel.app_id.clone());
                announce_outputs(&entry.resource, &client, &entered, &left);
                entry.resource.state(state_bytes(
                    toplevel.activated,
                    toplevel.maximized,
                    toplevel.minimized,
                    toplevel.fullscreen,
                ));
                if reparented {
                    self.send_parent(entry, toplevel.parent);
                }
                entry.resource.done();
            }
            return;
        }

        let managers = self.managers.clone();
        for manager in managers {
            self.publish::<D>(dh, &manager, id, &toplevel);
        }
        // Its own batch, after the ones that announced the handle: a dialog
        // that is put in the list under the program it belongs to only once
        // both handles exist.
        self.announce_parent(id);
        // And the other way round, which a client can arrange: a dialogue may
        // map before the window it belongs to, in which case it was announced
        // with a parent no handle could name yet. This is that window.
        let children: Vec<u32> = self
            .toplevels
            .iter()
            .filter(|(other, toplevel)| **other != id && toplevel.parent == Some(id))
            .map(|(other, _)| *other)
            .collect();
        for child in children {
            self.announce_parent(child);
        }
    }

    /// Its title or app id changed.
    pub fn update(&mut self, id: u32, title: &str, app_id: &str) {
        self.prune();
        self.update_unpruned(id, title, app_id);
    }

    /// [`ForeignToplevelState::update`] without the prune: for a pass that
    /// prunes once for the lot. See [`ForeignToplevelState::add_unpruned`].
    pub fn update_unpruned(&mut self, id: u32, title: &str, app_id: &str) {
        let Some(toplevel) = self.toplevels.get_mut(&id) else {
            return;
        };
        if toplevel.title == title && toplevel.app_id == app_id {
            return;
        }
        toplevel.title = title.to_owned();
        toplevel.app_id = app_id.to_owned();

        for entry in self.handles.get(&id).into_iter().flatten() {
            entry.resource.title(title.to_owned());
            entry.resource.app_id(app_id.to_owned());
            entry.resource.done();
        }
    }

    /// Its externally visible state changed.
    pub fn set_state(
        &mut self,
        id: u32,
        activated: bool,
        maximized: bool,
        minimized: bool,
        fullscreen: bool,
    ) {
        self.prune();
        self.set_state_unpruned(id, activated, maximized, minimized, fullscreen);
    }

    /// [`ForeignToplevelState::set_state`] without the prune: for a pass that
    /// prunes once for the lot. See [`ForeignToplevelState::add_unpruned`].
    pub fn set_state_unpruned(
        &mut self,
        id: u32,
        activated: bool,
        maximized: bool,
        minimized: bool,
        fullscreen: bool,
    ) {
        let Some(toplevel) = self.toplevels.get_mut(&id) else {
            return;
        };
        if toplevel.activated == activated
            && toplevel.maximized == maximized
            && toplevel.minimized == minimized
            && toplevel.fullscreen == fullscreen
        {
            return;
        }
        toplevel.activated = activated;
        toplevel.maximized = maximized;
        toplevel.minimized = minimized;
        toplevel.fullscreen = fullscreen;
        // The whole state is one array, so an empty one is how a state goes
        // away: a client that is sent nothing keeps the last one for ever.
        let states = state_bytes(activated, maximized, minimized, fullscreen);

        for entry in self.handles.get(&id).into_iter().flatten() {
            entry.resource.state(states.clone());
            entry.resource.done();
        }
    }

    /// Whether a window is currently fullscreen, as last published.
    ///
    /// `None` when the id names no window in the list — one not announced
    /// yet, or already gone. Read-only: callers outside the protocol side
    /// (the X11 `_NET_WM_STATE` diff) need the shell's current state, not a
    /// way to change it.
    pub fn is_fullscreen(&self, id: u32) -> Option<bool> {
        self.toplevels.get(&id).map(|toplevel| toplevel.fullscreen)
    }

    /// Whether a window is currently maximized, as last published. See
    /// [`ForeignToplevelState::is_fullscreen`].
    pub fn is_maximized(&self, id: u32) -> Option<bool> {
        self.toplevels.get(&id).map(|toplevel| toplevel.maximized)
    }

    /// The window this one belongs to changed.
    ///
    /// A toplevel may be given a parent after it mapped — an xdg-foreign
    /// export and import is how a portal's file chooser is claimed by the
    /// program that asked for it — and a taskbar that is not told shows the
    /// dialog as a separate application until it closes.
    pub fn set_parent(&mut self, id: u32, parent: Option<u32>) {
        self.prune();
        self.set_parent_unpruned(id, parent);
    }

    /// [`ForeignToplevelState::set_parent`] without the prune: for a pass that
    /// prunes once for the lot. See [`ForeignToplevelState::add_unpruned`].
    pub fn set_parent_unpruned(&mut self, id: u32, parent: Option<u32>) {
        // A window named as its own parent has no parent to name: the
        // `parent` event would carry its own handle.
        let parent = parent.filter(|&candidate| candidate != id);
        let Some(toplevel) = self.toplevels.get_mut(&id) else {
            return;
        };
        if toplevel.parent == parent {
            return;
        }
        toplevel.parent = parent;

        for entry in self.handles.get(&id).into_iter().flatten() {
            if self.send_parent(entry, parent) {
                entry.resource.done();
            }
        }
    }

    /// It is gone.
    ///
    /// `closed` rather than a silent destroy: a client that is not told keeps
    /// the window in its list for ever, and clicking it does nothing.
    pub fn remove(&mut self, id: u32) {
        self.prune();
        self.remove_unpruned(id);
    }

    /// [`ForeignToplevelState::remove`] without the prune: for a pass that
    /// prunes once for the lot. See [`ForeignToplevelState::add_unpruned`].
    pub fn remove_unpruned(&mut self, id: u32) {
        self.toplevels.remove(&id);
        for entry in self.handles.remove(&id).into_iter().flatten() {
            entry.resource.closed();
        }

        // The dialogs that called it their parent have lost it. The protocol
        // has no way to name a window outside the list, so a child left
        // pointing at a handle that is gone is a child a taskbar draws under
        // nothing at all.
        let orphans: Vec<u32> = self
            .toplevels
            .iter()
            .filter(|(_, toplevel)| toplevel.parent == Some(id))
            .map(|(other, _)| *other)
            .collect();
        for child in orphans {
            if let Some(toplevel) = self.toplevels.get_mut(&child) {
                toplevel.parent = None;
            }
            for entry in self.handles.get(&child).into_iter().flatten() {
                if self.send_parent(entry, None) {
                    entry.resource.done();
                }
            }
        }
    }

    /// Which outputs the window is on now.
    ///
    /// The difference goes out per handle — `output_leave` for the screens it
    /// has left and `output_enter` for the ones it has arrived on, under one
    /// `done` so no client ever sees half a move. This is the update half of
    /// [`ForeignToplevelState::add`]: announce says where a window starts,
    /// this keeps that true as the shell re-layouts.
    pub fn set_outputs(&mut self, id: u32, outputs: Vec<Output>) {
        self.prune();
        self.set_outputs_unpruned(id, outputs);
    }

    /// [`ForeignToplevelState::set_outputs`] without the prune: for a pass that
    /// prunes once for the lot. See [`ForeignToplevelState::add_unpruned`].
    pub fn set_outputs_unpruned(&mut self, id: u32, outputs: Vec<Output>) {
        let Some(toplevel) = self.toplevels.get_mut(&id) else {
            return;
        };
        if toplevel.outputs == outputs {
            return;
        }
        let previous = std::mem::replace(&mut toplevel.outputs, outputs);
        let (entered, left) = output_delta(&previous, &toplevel.outputs);

        for entry in self.handles.get(&id).into_iter().flatten() {
            let Some(client) = entry.resource.client() else {
                continue;
            };
            announce_outputs(&entry.resource, &client, &entered, &left);
            entry.resource.done();
        }
    }

    /// Which outputs every window is on now, in one prune-priced pass.
    ///
    /// The full half of a layout change: every window re-asked. Pruning once
    /// here instead of inside each [`ForeignToplevelState::set_outputs`]
    /// turns a pass that is in windows-times-handles into one that is in
    /// handles, plus the windows that actually changed.
    pub fn sync_outputs(&mut self, outputs: Vec<(u32, Vec<Output>)>) {
        self.prune();
        for (id, outputs) in outputs {
            self.set_outputs_unpruned(id, outputs);
        }
    }

    /// One handle's outputs, re-told to a client that just bound the output.
    ///
    /// A client that binds its `wl_output` after the handle was published got
    /// no `output_enter` at publication — `client_outputs` was empty then —
    /// and is told `output_leave` later with no enter to balance it, which the
    /// protocol does not allow and a per-monitor taskbar reads as "not on
    /// this screen at all". Re-announcing the stored list to the new binding
    /// is the usual case: [`OutputHandler::output_bound`]
    /// (`ViewportState`'s) is what calls this, for the one client, one output.
    pub fn announce_outputs_for(&self, output: &Output, wl_output: &WlOutput) {
        let Some(client) = wl_output.client() else {
            return;
        };
        for (id, toplevel) in &self.toplevels {
            if !toplevel.outputs.contains(output) {
                continue;
            }
            for entry in self.handles.get(id).into_iter().flatten() {
                if entry.resource.client().as_ref() == Some(&client) {
                    entry.resource.output_enter(wl_output);
                    entry.resource.done();
                }
            }
        }
    }

    /// Drop an output nobody has any more from every stored list.
    ///
    /// `output_removed` runs while the unplugged monitor's global is already
    /// coming down, so notifying here would race that teardown; what a
    /// late-binding manager needs is for the dead monitor to be gone from
    /// the stored list it is announced with, and for the `Output` not to be
    /// retained past its unplug by this state alone. The wire-level
    /// `output_leave` for clients already watching is
    /// `ViewportState::sync_foreign_outputs` arriving from the
    /// `output.layout` notification that every unplug also sends. Views the
    /// shell has not placed (or has put away) are skipped by that sync, so
    /// this is the only thing that clears them.
    pub fn output_gone(&mut self, output: &Output) {
        for toplevel in self.toplevels.values_mut() {
            toplevel.outputs.retain(|kept| kept != output);
        }
    }

    /// The stored `Output` a head name stands for, if any window is on it.
    ///
    /// The foreign list is named by windows, not heads, so an output removal
    /// arrives by name and this is the lookup that joins the two. The
    /// `Output` is cloned out because the list is about to be edited.
    pub fn toplevel_outputs_by_name(&self, name: &str) -> Option<Output> {
        self.toplevels
            .values()
            .flat_map(|toplevel| toplevel.outputs.iter())
            .find(|output| output.name() == name)
            .cloned()
    }

    /// Whether this handle still takes requests.
    ///
    /// After `stop` the manager's handles are forgotten (`forget_manager`),
    /// and after a `destroy` the handle itself is removed (`destroyed`) —
    /// and both resources stay alive until the client lets go of them, so
    /// `is_alive` alone cannot tell this apart from a live handle. A request
    /// on either is not a request the protocol allows, and acting on it
    /// would let a manager that has been told `finished` still raise and
    /// close windows.
    fn accepts_requests(&self, id: u32, handle: &ZwlrForeignToplevelHandleV1) -> bool {
        self.handles
            .get(&id)
            .into_iter()
            .flatten()
            .any(|entry| entry.resource == *handle && entry.manager.is_alive())
    }

    /// Forget what no handle can be written to any more.
    ///
    /// A handle whose client destroyed it, and every handle of a manager that
    /// is gone: keeping those leaks a handle per window per taskbar restart,
    /// and writing to them after `finished` is a protocol error.
    ///
    /// Once per pass, not once per view: [`ForeignToplevelState::sync_outputs`]
    /// over every window, and the early-return checks in the per-view
    /// mutators (`update_unpruned` and friends) are what allow the pass to
    /// skip the windows nothing changed for. A full output sync is then one
    /// scan of the managers and handles, plus one scan of the handles of each
    /// window that actually changed — not the product of the two.
    pub fn prune(&mut self) {
        self.managers.retain(|manager| manager.is_alive());
        let managers = &self.managers;
        self.handles.retain(|_, entries| {
            entries.retain(|entry| entry.resource.is_alive() && managers.contains(&entry.manager));
            !entries.is_empty()
        });
    }

    /// A manager stopped or died: its handles are not ours to remember.
    ///
    /// The resources themselves stay alive until the client destroys them —
    /// the protocol asks for that after `finished` — so this only stops the
    /// events, which is what the client has been told to expect.
    fn forget_manager(&mut self, manager: &ZwlrForeignToplevelManagerV1) {
        self.managers.retain(|other| other != manager);
        self.handles.retain(|_, entries| {
            entries.retain(|entry| entry.manager != *manager);
            !entries.is_empty()
        });
    }

    fn publish<D>(
        &mut self,
        dh: &DisplayHandle,
        manager: &ZwlrForeignToplevelManagerV1,
        id: u32,
        toplevel: &Toplevel,
    ) where
        D: Dispatch<ZwlrForeignToplevelHandleV1, HandleData> + 'static,
    {
        let Some(client) = manager.client() else {
            return;
        };
        let handle = match client.create_resource::<ZwlrForeignToplevelHandleV1, HandleData, D>(
            dh,
            manager.version(),
            HandleData { id },
        ) {
            Ok(handle) => handle,
            Err(error) => {
                // The window exists and the client asked for the list, but no
                // handle can be made for it: a taskbar keeps a hole where that
                // window should be, and clicking the gap does nothing. A
                // compositor that says nothing here leaves a person to guess.
                tracing::warn!(
                    "foreign-toplevel: could not publish window {id} to a client: {error}"
                );
                return;
            }
        };
        manager.toplevel(&handle);
        handle.title(toplevel.title.clone());
        handle.app_id(toplevel.app_id.clone());
        announce_outputs(&handle, &client, &toplevel.outputs, &[]);
        handle.state(state_bytes(
            toplevel.activated,
            toplevel.maximized,
            toplevel.minimized,
            toplevel.fullscreen,
        ));
        // Nothing a client has been told is real until done: the protocol
        // batches, and a taskbar that acted on a half-described window would
        // show one with no title.
        handle.done();
        self.handles.entry(id).or_default().push(Handle {
            manager: manager.clone(),
            resource: handle,
        });
    }

    /// Tell this window's handles which handle is its parent's.
    ///
    /// A batch of its own, because it can only be said once the parent's own
    /// handles exist: in [`ForeignToplevelState::add`] that is true before
    /// this is called, and at bind time the windows arrive in no order at
    /// all.
    fn announce_parent(&self, id: u32) {
        let Some(parent) = self.toplevels.get(&id).and_then(|toplevel| toplevel.parent) else {
            return;
        };
        for entry in self.handles.get(&id).into_iter().flatten() {
            if self.send_parent(entry, Some(parent)) {
                entry.resource.done();
            }
        }
    }

    /// The `parent` of one handle, if this manager can name it.
    ///
    /// The event names another handle object rather than a window, and a
    /// client has one handle per window per manager, so the parent's is the
    /// one that manager made — a handle from a second manager is a different
    /// object and would be a protocol error to send here. Nothing is sent
    /// when this manager has no handle for the parent yet: it is not that the
    /// window has no parent, only that this list cannot name one, and a
    /// later [`ForeignToplevelState::announce_parent`] says it.
    fn send_parent(&self, entry: &Handle, parent: Option<u32>) -> bool {
        // Version 3 is where the event lives. A manager that bound below it
        // has no such event in its protocol and would see a protocol error.
        if entry.resource.version() < 3 {
            return false;
        }
        let Some(parent) = parent else {
            entry.resource.parent(None);
            return true;
        };
        let Some(handle) = self
            .handles
            .get(&parent)
            .into_iter()
            .flatten()
            .find(|other| other.manager == entry.manager)
            .map(|other| other.resource.clone())
        else {
            return false;
        };
        entry.resource.parent(Some(&handle));
        true
    }
}

/// What a handle has to be told about a move: the screens the window has left,
/// and the ones it has arrived on.
fn output_delta(previous: &[Output], now: &[Output]) -> (Vec<Output>, Vec<Output>) {
    let entered: Vec<Output> = now
        .iter()
        .filter(|output| !previous.contains(output))
        .cloned()
        .collect();
    let left: Vec<Output> = previous
        .iter()
        .filter(|output| !now.contains(output))
        .cloned()
        .collect();
    (entered, left)
}

fn announce_outputs(
    handle: &ZwlrForeignToplevelHandleV1,
    client: &Client,
    entered: &[Output],
    left: &[Output],
) {
    for output in left {
        for resource in output.client_outputs(client) {
            handle.output_leave(&resource);
        }
    }
    for output in entered {
        for resource in output.client_outputs(client) {
            handle.output_enter(&resource);
        }
    }
}

/// The state array, as the protocol carries it: native-endian u32s.
fn state_bytes(activated: bool, maximized: bool, minimized: bool, fullscreen: bool) -> Vec<u8> {
    let mut states = Vec::new();
    if activated {
        states.extend((HandleState::Activated as u32).to_ne_bytes());
    }
    if maximized {
        states.extend((HandleState::Maximized as u32).to_ne_bytes());
    }
    if minimized {
        states.extend((HandleState::Minimized as u32).to_ne_bytes());
    }
    if fullscreen {
        states.extend((HandleState::Fullscreen as u32).to_ne_bytes());
    }
    states
}

/// What a handle knows: which window it is.
#[derive(Debug, Clone)]
pub struct HandleData {
    pub id: u32,
}

impl<D> GlobalDispatch<ZwlrForeignToplevelManagerV1, (), D> for ForeignToplevelState
where
    D: GlobalDispatch<ZwlrForeignToplevelManagerV1, ()>
        + Dispatch<ZwlrForeignToplevelManagerV1, ()>
        + Dispatch<ZwlrForeignToplevelHandleV1, HandleData>
        + ForeignToplevelHandler
        + 'static,
{
    fn bind(
        state: &mut D,
        dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, ());
        let managed = state.foreign_toplevel_state();
        managed.managers.push(manager.clone());

        // Every window that already exists, because a taskbar started after
        // the session shows an empty list otherwise.
        let existing: Vec<(u32, Toplevel)> = managed
            .toplevels
            .iter()
            .map(|(id, toplevel)| (*id, toplevel.clone()))
            .collect();
        for (id, toplevel) in &existing {
            state
                .foreign_toplevel_state()
                .publish::<D>(dh, &manager, *id, toplevel);
        }
        // Then the parent links, in a pass of their own: the map above has no
        // order, so a dialogue can be published before the window it belongs
        // to and would have no handle to name.
        for (id, _) in &existing {
            state.foreign_toplevel_state().announce_parent(*id);
        }
    }

    /// A window list is a map of what is running on the desktop. A sandboxed
    /// client has no business reading one, let alone asking for the windows in
    /// it to be closed or raised.
    fn can_view(client: Client, _global_data: &()) -> bool {
        trusted_native(&client)
    }
}

impl<D> Dispatch<ZwlrForeignToplevelManagerV1, (), D> for ForeignToplevelState
where
    D: Dispatch<ZwlrForeignToplevelManagerV1, ()> + ForeignToplevelHandler + 'static,
{
    fn request(
        state: &mut D,
        client: &Client,
        manager: &ZwlrForeignToplevelManagerV1,
        request: zwlr_foreign_toplevel_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        if !trusted_native(client) {
            tracing::debug!("foreign-toplevel: ignoring a request from a sandboxed client");
            return;
        }
        if !matches!(request, zwlr_foreign_toplevel_manager_v1::Request::Stop) {
            return;
        }
        manager.finished();
        state.foreign_toplevel_state().forget_manager(manager);
    }

    /// A manager that went away without asking. Its handles are as finished as
    /// if it had: nothing may be written to them, and remembering them would
    /// keep a handle per window alive for the life of the compositor.
    fn destroyed(
        state: &mut D,
        _client: ClientId,
        manager: &ZwlrForeignToplevelManagerV1,
        _data: &(),
    ) {
        state.foreign_toplevel_state().forget_manager(manager);
    }
}

impl<D> Dispatch<ZwlrForeignToplevelHandleV1, HandleData, D> for ForeignToplevelState
where
    D: Dispatch<ZwlrForeignToplevelHandleV1, HandleData> + ForeignToplevelHandler + 'static,
{
    fn request(
        state: &mut D,
        client: &Client,
        _handle: &ZwlrForeignToplevelHandleV1,
        request: zwlr_foreign_toplevel_handle_v1::Request,
        data: &HandleData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        if !trusted_native(client) {
            tracing::debug!(
                "foreign-toplevel: ignoring a management request from a sandboxed client"
            );
            return;
        }
        // `stop` has finished the manager and a `destroy` has closed the
        // handle; both resources are still alive, and neither may act.
        let known = state
            .foreign_toplevel_state()
            .accepts_requests(data.id, _handle);
        if !known {
            return;
        }
        match request {
            zwlr_foreign_toplevel_handle_v1::Request::Activate { .. } => {
                state.activate_toplevel(data.id)
            }
            zwlr_foreign_toplevel_handle_v1::Request::Close => state.close_toplevel(data.id),
            zwlr_foreign_toplevel_handle_v1::Request::SetFullscreen { .. } => {
                state.fullscreen_toplevel(data.id, true)
            }
            zwlr_foreign_toplevel_handle_v1::Request::UnsetFullscreen => {
                state.fullscreen_toplevel(data.id, false)
            }
            zwlr_foreign_toplevel_handle_v1::Request::SetMaximized => {
                state.maximize_toplevel(data.id, true)
            }
            zwlr_foreign_toplevel_handle_v1::Request::UnsetMaximized => {
                state.maximize_toplevel(data.id, false)
            }
            zwlr_foreign_toplevel_handle_v1::Request::SetMinimized => {
                state.minimize_toplevel(data.id, true)
            }
            zwlr_foreign_toplevel_handle_v1::Request::UnsetMinimized => {
                state.minimize_toplevel(data.id, false)
            }
            // Where a taskbar drew the window's entry, for a minimise
            // animation there is nothing to animate.
            zwlr_foreign_toplevel_handle_v1::Request::SetRectangle { .. } => {}
            zwlr_foreign_toplevel_handle_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut D,
        _client: ClientId,
        handle: &ZwlrForeignToplevelHandleV1,
        _data: &HandleData,
    ) {
        let managed = state.foreign_toplevel_state();
        managed.handles.retain(|_, entries| {
            entries.retain(|entry| entry.resource != *handle);
            !entries.is_empty()
        });
    }
}

/// Wire the dispatch into a compositor state.
#[macro_export]
macro_rules! delegate_foreign_toplevel {
    ($ty:ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1: ()
        ] => $crate::foreign_toplevel::ForeignToplevelState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1: ()
        ] => $crate::foreign_toplevel::ForeignToplevelState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1: $crate::foreign_toplevel::HandleData
        ] => $crate::foreign_toplevel::ForeignToplevelState);
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    use smithay::output::{Mode, PhysicalProperties, Scale, Subpixel};
    use smithay::reexports::wayland_server::backend::ClientData;
    use smithay::reexports::wayland_server::protocol::wl_output::WlOutput as ServerWlOutput;
    use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
    use smithay::reexports::wayland_server::{Client, Display};
    use smithay::utils::Transform;
    use smithay::wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState};
    use smithay::wayland::output::OutputHandler;
    use wayland_client::backend::{ObjectId, WaylandError};
    use wayland_client::protocol::wl_output as client_output;
    use wayland_client::protocol::wl_registry;
    use wayland_client::{Connection, Dispatch as ClientDispatch, EventQueue, Proxy, QueueHandle};
    use wayland_protocols_wlr::foreign_toplevel::v1::client::{
        zwlr_foreign_toplevel_handle_v1::{
            self as handle_events, ZwlrForeignToplevelHandleV1 as ClientHandle,
        },
        zwlr_foreign_toplevel_manager_v1::{
            self as manager_events, ZwlrForeignToplevelManagerV1 as ClientManager,
        },
    };

    #[test]
    fn the_state_array_is_a_list_of_u32s() {
        // The protocol says an array of the enum's values, native-endian. A
        // client reads it four bytes at a time, so a byte-per-state array
        // would be read as one enormous state number.
        assert!(state_bytes(false, false, false, false).is_empty());
        assert_eq!(state_bytes(true, false, false, false).len(), 4);
        assert_eq!(state_bytes(true, true, true, true).len(), 16);
        assert_eq!(
            state_bytes(true, false, false, false),
            (HandleState::Activated as u32).to_ne_bytes().to_vec()
        );
    }

    #[test]
    fn fullscreen_comes_after_activated() {
        // Order is not significant to the protocol, but a client reading the
        // first entry only — and they exist — should see the state that
        // decides how it is drawn in a list.
        let bytes = state_bytes(true, false, false, true);
        assert_eq!(&bytes[..4], (HandleState::Activated as u32).to_ne_bytes());
        assert_eq!(&bytes[4..], (HandleState::Fullscreen as u32).to_ne_bytes());
    }

    #[test]
    fn maximized_is_published() {
        let bytes = state_bytes(false, true, false, false);
        assert_eq!(bytes, (HandleState::Maximized as u32).to_ne_bytes());
    }

    #[test]
    fn minimized_is_published() {
        let bytes = state_bytes(false, false, true, false);
        assert_eq!(bytes, (HandleState::Minimized as u32).to_ne_bytes());
    }

    /// Everything a taskbar would have to remember about one handle.
    #[derive(Debug, Default, Clone)]
    struct HandleLog {
        title: String,
        app_id: String,
        /// The last state array, as the protocol carries it.
        states: Vec<u32>,
        state_events: usize,
        done_events: usize,
        closed: bool,
        /// The `wl_output` objects each `output_enter`/`output_leave` named,
        /// in the order they arrived.
        entered: Vec<ObjectId>,
        left: Vec<ObjectId>,
        /// The handle it was last told is its parent's, and how many times it
        /// was told anything about a parent at all — which is what tells a
        /// `parent` of `None` from never having been told.
        parent: Option<ObjectId>,
        parent_events: usize,
    }

    /// The client half: one connection that binds the manager and records what
    /// arrives on the handles the compositor makes for it.
    #[derive(Debug)]
    struct TestClient {
        globals: HashMap<String, (u32, u32)>,
        /// Every `wl_output` global, in announcement order, so a test can
        /// bind a second one by name. `globals` above is keyed by interface
        /// and holds only the last.
        output_globals: Vec<(u32, u32)>,
        /// The manager that made each handle, with what that handle was told.
        toplevels: Vec<(ObjectId, ObjectId, HandleLog)>,
        proxies: HashMap<ObjectId, ClientHandle>,
        /// The `wl_output` instances this connection bound, so the compositor
        /// has somewhere to send `output_enter`/`output_leave` to.
        outputs: Vec<client_output::WlOutput>,
        /// The registry the globals arrive on, so binding one needs only the
        /// event that announced it.
        registry: Option<wl_registry::WlRegistry>,
        finished: usize,
        /// Whether a `wl_output` global is bound on sight. The late-bind
        /// test turns this off so publication happens with no output bound.
        bind_outputs: bool,
    }

    impl Default for TestClient {
        fn default() -> Self {
            Self {
                globals: HashMap::new(),
                output_globals: Vec::new(),
                toplevels: Vec::new(),
                proxies: HashMap::new(),
                outputs: Vec::new(),
                registry: None,
                finished: 0,
                bind_outputs: true,
            }
        }
    }

    impl TestClient {
        fn log_mut(&mut self, handle: ObjectId) -> &mut HandleLog {
            let index = self
                .toplevels
                .iter()
                .position(|(_, other, _)| *other == handle)
                .expect("an event for a handle that was never announced");
            &mut self.toplevels[index].2
        }
    }

    impl ClientDispatch<wl_registry::WlRegistry, ()> for TestClient {
        fn event(
            state: &mut Self,
            _registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _data: &(),
            _conn: &Connection,
            queue: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                if interface == "wl_output" {
                    // The outputs half of the handle is measured in `wl_output`
                    // objects: `client_outputs` is empty for a client that
                    // never bound one, and then a move sends nothing at all.
                    state.output_globals.push((name, version));
                    if state.bind_outputs {
                        let registry = state.registry.as_ref().expect("bound registry");
                        state
                            .outputs
                            .push(registry.bind(name, version.min(4), queue, ()));
                    }
                }
                state.globals.insert(interface, (name, version));
            }
        }
    }

    impl ClientDispatch<ClientManager, ()> for TestClient {
        fn event(
            state: &mut Self,
            manager: &ClientManager,
            event: manager_events::Event,
            _data: &(),
            _conn: &Connection,
            _queue: &QueueHandle<Self>,
        ) {
            match event {
                manager_events::Event::Toplevel { toplevel } => {
                    let handle = toplevel.id();
                    state.proxies.insert(handle.clone(), toplevel);
                    state
                        .toplevels
                        .push((manager.id(), handle, HandleLog::default()));
                }
                manager_events::Event::Finished => state.finished += 1,
                _ => {}
            }
        }

        wayland_client::event_created_child!(TestClient, ClientManager, [
            manager_events::EVT_TOPLEVEL_OPCODE => (ClientHandle, ()),
        ]);
    }

    impl ClientDispatch<ClientHandle, ()> for TestClient {
        fn event(
            state: &mut Self,
            handle: &ClientHandle,
            event: handle_events::Event,
            _data: &(),
            _conn: &Connection,
            _queue: &QueueHandle<Self>,
        ) {
            let id = handle.id();
            match event {
                handle_events::Event::Title { title } => state.log_mut(id).title = title,
                handle_events::Event::AppId { app_id } => state.log_mut(id).app_id = app_id,
                handle_events::Event::State { state: bytes } => {
                    let states = bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|word| u32::from_ne_bytes(*word))
                        .collect();
                    let log = state.log_mut(id);
                    log.states = states;
                    log.state_events += 1;
                }
                handle_events::Event::Done => state.log_mut(id).done_events += 1,
                handle_events::Event::Closed => state.log_mut(id).closed = true,
                handle_events::Event::Parent { parent } => {
                    let log = state.log_mut(id);
                    log.parent = parent.map(|handle| handle.id());
                    log.parent_events += 1;
                }
                handle_events::Event::OutputEnter { output } => {
                    state.log_mut(id).entered.push(output.id())
                }
                handle_events::Event::OutputLeave { output } => {
                    state.log_mut(id).left.push(output.id())
                }
                _ => {}
            }
        }
    }

    wayland_client::delegate_noop!(TestClient: ignore client_output::WlOutput);

    /// The compositor half: the state under test, and a record of what the
    /// handles asked it to do.
    struct TestCompositor {
        foreign: ForeignToplevelState,
        /// What `wl_output` — and so the outputs half of a handle — is
        /// advertised through.
        compositor: CompositorState,
        activated: Vec<u32>,
        closed: Vec<u32>,
        fullscreen: Vec<(u32, bool)>,
        maximized: Vec<(u32, bool)>,
        minimized: Vec<(u32, bool)>,
    }

    /// What the compositor knows about the test connection.
    #[derive(Default)]
    struct TestClientData {
        compositor_state: CompositorClientState,
    }

    impl ClientData for TestClientData {}

    impl CompositorHandler for TestCompositor {
        fn compositor_state(&mut self) -> &mut CompositorState {
            &mut self.compositor
        }

        fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
            &client
                .get_data::<TestClientData>()
                .expect("test client data")
                .compositor_state
        }

        fn commit(&mut self, _surface: &WlSurface) {}
    }

    impl OutputHandler for TestCompositor {
        fn output_bound(&mut self, output: Output, wl_output: ServerWlOutput) {
            self.foreign.announce_outputs_for(&output, &wl_output);
        }
    }

    impl ForeignToplevelHandler for TestCompositor {
        fn foreign_toplevel_state(&mut self) -> &mut ForeignToplevelState {
            &mut self.foreign
        }

        fn activate_toplevel(&mut self, id: u32) {
            self.activated.push(id);
        }

        fn close_toplevel(&mut self, id: u32) {
            self.closed.push(id);
        }

        fn fullscreen_toplevel(&mut self, id: u32, fullscreen: bool) {
            self.fullscreen.push((id, fullscreen));
        }

        fn maximize_toplevel(&mut self, id: u32, maximized: bool) {
            self.maximized.push((id, maximized));
        }

        fn minimize_toplevel(&mut self, id: u32, minimized: bool) {
            self.minimized.push((id, minimized));
        }
    }

    smithay::delegate_dispatch2!(TestCompositor);
    delegate_foreign_toplevel!(TestCompositor);

    struct Harness {
        display: Display<TestCompositor>,
        dh: DisplayHandle,
        state: TestCompositor,
        connection: Connection,
        /// The client end of the socket, kept so a test can close it: a
        /// taskbar that crashes leaves no `stop` behind, only an EOF.
        socket: UnixStream,
        queue: EventQueue<TestClient>,
        client: TestClient,
        registry: wl_registry::WlRegistry,
        /// Two screens, so a window can move between them.
        outputs: Vec<Output>,
    }

    fn test_output(name: &str) -> Output {
        let output = Output::new(
            name.to_owned(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Viewport".to_owned(),
                model: "Unit".to_owned(),
                serial_number: String::new(),
            },
        );
        let mode = Mode {
            size: (64, 48).into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        output
    }

    impl Harness {
        fn new() -> Self {
            Self::build(true)
        }

        /// A harness whose client has not bound any `wl_output`, so a
        /// publication sends no `output_enter` — the late-bind ordering.
        fn purge_outputs() -> Self {
            Self::build(false)
        }

        fn build(bind_outputs: bool) -> Self {
            let display = Display::<TestCompositor>::new().expect("display");
            let mut dh = display.handle();
            let compositor = CompositorState::new::<TestCompositor>(&dh);
            let foreign = ForeignToplevelState::new::<TestCompositor>(&dh);
            let outputs = vec![test_output("UNIT-1"), test_output("UNIT-2")];
            for output in &outputs {
                output.create_global::<TestCompositor>(&dh);
            }
            let state = TestCompositor {
                foreign,
                compositor,
                activated: Vec::new(),
                closed: Vec::new(),
                fullscreen: Vec::new(),
                maximized: Vec::new(),
                minimized: Vec::new(),
            };

            let (server, client) = UnixStream::pair().expect("unix stream pair");
            let socket = client.try_clone().expect("clone the client socket");
            // Not the compositor's own `ClientState`, which `trusted_native`
            // reads as a client from outside a sandbox — the only kind that
            // may bind this. Smithay still needs a per-client compositor
            // state to initialise a `wl_output` for it.
            dh.insert_client(server, Arc::new(TestClientData::default()))
                .expect("insert client");

            let connection = Connection::from_socket(client).expect("client connection");
            let queue = connection.new_event_queue::<TestClient>();
            let qh = queue.handle();
            let registry = connection.display().get_registry(&qh, ());

            let mut harness = Self {
                display,
                dh,
                state,
                connection,
                socket,
                queue,
                client: TestClient::default(),
                registry: registry.clone(),
                outputs,
            };
            harness.client.registry = Some(registry);
            if !bind_outputs {
                harness.client.bind_outputs = false;
            }
            harness.pump();
            harness
        }

        /// Drive both ends until neither has anything left to say.
        fn pump(&mut self) {
            for _ in 0..16 {
                let _ = self.connection.flush();
                let _ = self.display.dispatch_clients(&mut self.state);
                let _ = self.display.flush_clients();
                if let Some(guard) = self.connection.prepare_read() {
                    match guard.read() {
                        Ok(_) => {}
                        Err(WaylandError::Io(error))
                            if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(error) => panic!("client read failed: {error}"),
                    }
                }
                let _ = self.queue.dispatch_pending(&mut self.client);
            }
        }

        fn bind_manager(&mut self) -> ClientManager {
            self.bind_manager_up_to(3)
        }

        fn bind_manager_up_to(&mut self, highest: u32) -> ClientManager {
            let (name, version) = self.client.globals["zwlr_foreign_toplevel_manager_v1"];
            let qh = self.queue.handle();
            let manager = self.registry.bind::<ClientManager, (), TestClient>(
                name,
                version.min(highest),
                &qh,
                (),
            );
            self.pump();
            manager
        }

        /// The client is gone without saying goodbye: it closed its socket
        /// where a well-behaved taskbar would have sent `stop`. The server
        /// only learns that when it next reads, so drive its half until it
        /// has; the client half is dead and must not be touched again.
        fn client_died(&mut self) {
            self.socket
                .shutdown(std::net::Shutdown::Both)
                .expect("close the client socket");
            for _ in 0..16 {
                let _ = self.display.dispatch_clients(&mut self.state);
                let _ = self.display.flush_clients();
            }
        }

        fn add(&mut self, id: u32, title: &str, app_id: &str, state: (bool, bool, bool, bool)) {
            self.add_on(id, title, app_id, state, Vec::new());
        }

        /// A window that is already on some screens when it is announced.
        fn add_on(
            &mut self,
            id: u32,
            title: &str,
            app_id: &str,
            state: (bool, bool, bool, bool),
            outputs: Vec<Output>,
        ) {
            self.add_on_parented(id, title, app_id, state, outputs, None);
        }

        /// A window that belongs to another one, on no particular screen.
        fn add_parented(
            &mut self,
            id: u32,
            title: &str,
            app_id: &str,
            state: (bool, bool, bool, bool),
            parent: Option<u32>,
        ) {
            self.add_on_parented(id, title, app_id, state, Vec::new(), parent);
        }

        fn add_on_parented(
            &mut self,
            id: u32,
            title: &str,
            app_id: &str,
            state: (bool, bool, bool, bool),
            outputs: Vec<Output>,
            parent: Option<u32>,
        ) {
            let dh = self.dh.clone();
            self.state
                .foreign
                .add::<TestCompositor>(&dh, id, title, app_id, state, outputs, parent);
            self.pump();
        }

        fn logs(&self) -> impl Iterator<Item = &HandleLog> {
            self.client.toplevels.iter().map(|(_, _, log)| log)
        }

        fn log(&self) -> &HandleLog {
            &self.client.toplevels[0].2
        }

        /// The object a client holds for a window, which is what a `parent`
        /// event names.
        fn handle_for(&self, title: &str) -> ObjectId {
            self.client
                .toplevels
                .iter()
                .find(|(_, _, log)| log.title == title)
                .map(|(_, handle, _)| handle.clone())
                .expect("a handle with that title")
        }

        fn log_for(&self, title: &str) -> &HandleLog {
            self.client
                .toplevels
                .iter()
                .find(|(_, _, log)| log.title == title)
                .map(|(_, _, log)| log)
                .expect("a handle with that title")
        }

        /// A second `wl_output` for one of the harness outputs, bound
        /// through the real registry path — the client asks again after its
        /// foreign handles already exist, which is the late-bind ordering.
        /// Smithay's `output_bound` fires during the dispatch, exactly as
        /// in production. Returns the client-side object id the events
        /// will name. `at` is the index into the `wl_output` globals in
        /// announcement order; `HashMap` iteration is unordered, so the
        /// caller picks by the returned id's own identity instead.
        fn bind_output_late(&mut self, name: u32) -> ObjectId {
            let qh = self.queue.handle();
            let proxy = self
                .registry
                .bind::<client_output::WlOutput, (), TestClient>(name, 4, &qh, ());
            let id = proxy.id();
            self.pump();
            id
        }

        /// The registry name of the `n`th `wl_output` global the client
        /// saw, in the order they arrived (`globals` keeps every entry).
        fn output_global(&self, n: usize) -> u32 {
            self.client.output_globals[n].0
        }
    }

    #[test]
    fn minimize_and_fullscreen_transitions_reach_the_handle() {
        let mut h = Harness::new();
        h.bind_manager();
        h.add(1, "Terminal", "foot", (true, false, false, false));

        assert_eq!(h.client.toplevels.len(), 1);
        assert_eq!(h.log().title, "Terminal");
        assert_eq!(h.log().app_id, "foot");
        assert_eq!(h.log().states, vec![HandleState::Activated as u32]);
        assert_eq!(h.log().done_events, 1);

        h.state.foreign.set_state(1, false, false, true, false);
        h.pump();
        assert_eq!(h.log().states, vec![HandleState::Minimized as u32]);
        assert!(h.state.foreign.toplevels[&1].minimized);
        assert!(!h.state.foreign.toplevels[&1].activated);

        h.state.foreign.set_state(1, false, false, true, true);
        h.pump();
        assert_eq!(
            h.log().states,
            vec![
                HandleState::Minimized as u32,
                HandleState::Fullscreen as u32
            ]
        );
        assert!(h.state.foreign.toplevels[&1].fullscreen);

        // The state array is the whole state, so an empty one is how a state
        // goes away; a client sent nothing keeps the last one for ever.
        h.state.foreign.set_state(1, false, false, false, false);
        h.pump();
        assert!(h.log().states.is_empty());
        let toplevel = &h.state.foreign.toplevels[&1];
        assert!(!toplevel.minimized && !toplevel.fullscreen && !toplevel.activated);
    }

    #[test]
    fn state_getters_report_fullscreen_and_maximized_for_a_window() {
        let mut h = Harness::new();
        h.bind_manager();
        h.add(2, "Game", "wine", (true, true, false, false));
        assert_eq!(h.state.foreign.is_fullscreen(2), Some(false));
        assert_eq!(h.state.foreign.is_maximized(2), Some(true));

        // A shell-initiated transition publishes the new state; the getters
        // follow what was stored so the X11 diff can read it back.
        h.state.foreign.set_state(2, true, false, false, true);
        h.pump();
        assert_eq!(h.state.foreign.is_fullscreen(2), Some(true));
        assert_eq!(h.state.foreign.is_maximized(2), Some(false));

        // A window that is not (or no longer) listed has no state to report.
        assert_eq!(h.state.foreign.is_fullscreen(99), None);
        assert_eq!(h.state.foreign.is_maximized(99), None);
        h.state.foreign.remove(2);
        h.pump();
        assert_eq!(h.state.foreign.is_fullscreen(2), None);
        assert_eq!(h.state.foreign.is_maximized(2), None);
    }

    #[test]
    fn a_move_between_screens_is_one_enter_and_one_leave_under_a_done() {
        let mut h = Harness::new();
        h.bind_manager();
        let (first, second) = (h.outputs[0].clone(), h.outputs[1].clone());

        // Announced on a screen: the handle starts on the one list it is in.
        h.add_on(
            1,
            "One",
            "foot",
            (true, false, false, false),
            vec![first.clone()],
        );
        assert_eq!(h.log().entered.len(), 1, "the screen it starts on");
        assert!(h.log().left.is_empty(), "there was nowhere to leave");
        let first_id = h.log().entered[0].clone();

        // The same answer again is not a move. `sync_foreign_outputs` re-asks
        // every window continuously, so this pass is the common one: it must
        // say nothing and not even spend a `done` on saying it.
        let done = h.log().done_events;
        h.state.foreign.set_outputs(1, vec![first.clone()]);
        h.pump();
        assert_eq!(h.log().done_events, done, "an unchanged pass sends nothing");
        assert_eq!(h.log().entered, vec![first_id.clone()]);
        assert!(h.log().left.is_empty());

        // A second screen is entered without leaving the one it was on.
        h.state
            .foreign
            .set_outputs(1, vec![first.clone(), second.clone()]);
        h.pump();
        assert_eq!(h.log().entered.len(), 2);
        let second_id = h.log().entered[1].clone();
        assert_ne!(second_id, first_id, "a second screen, not the first again");
        assert!(h.log().left.is_empty());
        assert_eq!(h.log().done_events, done + 1);
        assert_eq!(
            h.state.foreign.toplevels[&1].outputs,
            vec![first.clone(), second.clone()]
        );

        // Between screens: leave the one it was on, enter nothing twice, all
        // under one `done` so no taskbar ever sees half a move.
        h.state.foreign.set_outputs(1, vec![second.clone()]);
        h.pump();
        assert_eq!(h.log().entered.len(), 2, "the second was not re-entered");
        assert_eq!(h.log().left, vec![first_id.clone()]);
        assert_eq!(h.log().done_events, done + 2);
        assert_eq!(h.state.foreign.toplevels[&1].outputs, vec![second.clone()]);

        // Off every screen: leave without entering.
        h.state.foreign.set_outputs(1, Vec::new());
        h.pump();
        assert_eq!(h.log().left, vec![first_id.clone(), second_id.clone()]);
        assert_eq!(h.log().entered.len(), 2);
        assert!(h.state.foreign.toplevels[&1].outputs.is_empty());

        // And back on the first: one enter, and the second stays left.
        h.state.foreign.set_outputs(1, vec![first.clone()]);
        h.pump();
        assert_eq!(
            h.log().entered,
            vec![first_id.clone(), second_id.clone(), first_id.clone()]
        );
        assert_eq!(h.log().left, vec![first_id, second_id]);
    }

    #[test]
    fn an_unchanged_state_is_not_sent_again() {
        let mut h = Harness::new();
        h.bind_manager();
        h.add(1, "Terminal", "foot", (true, false, false, false));
        let (done, states) = (h.log().done_events, h.log().state_events);

        h.state.foreign.set_state(1, true, false, false, false);
        h.pump();
        assert_eq!(h.log().state_events, states);
        assert_eq!(h.log().done_events, done);
    }

    #[test]
    fn activation_moves_from_one_window_to_the_other() {
        let mut h = Harness::new();
        h.bind_manager();
        h.add(1, "One", "a", (true, false, false, false));
        h.add(2, "Two", "b", (false, false, false, false));
        assert_eq!(h.client.toplevels.len(), 2);

        h.state.foreign.set_state(1, false, false, false, false);
        h.state.foreign.set_state(2, true, false, false, false);
        h.pump();

        assert!(h.log_for("One").states.is_empty());
        assert_eq!(h.log_for("Two").states, vec![HandleState::Activated as u32]);
        assert!(!h.state.foreign.toplevels[&1].activated);
        assert!(h.state.foreign.toplevels[&2].activated);
    }

    #[test]
    fn a_closed_window_is_told_and_forgotten() {
        let mut h = Harness::new();
        h.bind_manager();
        h.add(1, "One", "a", (true, false, false, false));
        h.add(2, "Two", "b", (false, false, false, false));

        h.state.foreign.remove(1);
        h.pump();

        assert!(
            h.log_for("One").closed,
            "a client that is not told lists a dead window for ever"
        );
        assert!(!h.log_for("Two").closed);
        assert!(!h.state.foreign.toplevels.contains_key(&1));
        assert!(!h.state.foreign.handles.contains_key(&1));

        // Everything that used to describe it is a no-op now.
        let done = h.log_for("Two").done_events;
        h.state.foreign.set_state(1, true, true, true, true);
        h.state.foreign.update(1, "Ghost", "ghost");
        h.state.foreign.set_outputs(1, Vec::new());
        h.state.foreign.remove(1);
        h.pump();
        assert_eq!(h.log_for("Two").done_events, done);
        assert!(!h.state.foreign.toplevels.contains_key(&1));

        // And the id may be given to a new window, which starts clean.
        h.add(1, "Again", "a", (false, false, false, false));
        assert_eq!(h.client.toplevels.len(), 3);
        assert!(!h.log_for("Again").closed);
        assert!(h.log_for("Again").states.is_empty());
    }

    #[test]
    fn a_title_change_replaces_what_the_handle_says() {
        let mut h = Harness::new();
        h.bind_manager();
        h.add(1, "Untitled", "foot", (false, false, false, false));
        let done = h.log().done_events;

        // The same title and app id are not a change.
        h.state.foreign.update(1, "Untitled", "foot");
        h.pump();
        assert_eq!(h.log().done_events, done);

        h.state.foreign.update(1, "~/src · vim", "foot");
        h.pump();
        assert_eq!(h.log().title, "~/src · vim");
        assert_eq!(
            h.log().app_id,
            "foot",
            "the app id is kept when only the title moved"
        );
        assert_eq!(h.log().done_events, done + 1);
        assert_eq!(h.state.foreign.toplevels[&1].title, "~/src · vim");

        h.state.foreign.update(1, "~/src · vim", "neovim");
        h.pump();
        assert_eq!(h.log().app_id, "neovim");
        assert_eq!(h.log().done_events, done + 2);

        // An update for a window nobody announced changes nothing.
        h.state.foreign.update(9, "x", "y");
        h.pump();
        assert_eq!(h.log().done_events, done + 2);
        assert!(!h.state.foreign.toplevels.contains_key(&9));
    }

    #[test]
    fn announcing_the_same_window_twice_does_not_duplicate_its_handle() {
        let mut h = Harness::new();
        h.bind_manager();
        h.add(1, "One", "a", (true, false, false, false));
        assert_eq!(h.client.toplevels.len(), 1);

        // The same view id announced again — which is what a remap looks like
        // if the removal was missed. A second handle would be a second row for
        // one window in every taskbar, and one nothing ever reclaims.
        h.add(1, "One (renamed)", "a", (false, false, false, true));

        assert_eq!(h.client.toplevels.len(), 1, "a window is listed once");
        assert_eq!(h.state.foreign.handles[&1].len(), 1);
        assert_eq!(h.log().title, "One (renamed)");
        assert_eq!(h.log().states, vec![HandleState::Fullscreen as u32]);
    }

    #[test]
    fn a_second_manager_from_the_same_client_gets_its_own_handle() {
        let mut h = Harness::new();
        let first = h.bind_manager();
        let second = h.bind_manager();
        h.add(1, "One", "a", (true, false, false, false));

        assert_eq!(h.client.toplevels.len(), 2, "one handle per manager");
        assert_eq!(h.client.toplevels[0].0, first.id());
        assert_eq!(h.client.toplevels[1].0, second.id());

        h.state.foreign.set_state(1, false, false, true, false);
        h.pump();
        for log in h.logs() {
            assert_eq!(log.states, vec![HandleState::Minimized as u32]);
        }

        // Destroying one of them leaves the other alone: one taskbar throwing
        // its own list away does not blank every other.
        let handle = h.client.toplevels[0].1.clone();
        h.client.proxies[&handle].clone().destroy();
        h.pump();
        assert_eq!(h.state.foreign.handles[&1].len(), 1);

        h.state.foreign.set_state(1, false, false, false, false);
        h.pump();
        assert_eq!(
            h.client.toplevels[0].2.states,
            vec![HandleState::Minimized as u32]
        );
        assert!(h.client.toplevels[1].2.states.is_empty());
    }

    #[test]
    fn a_manager_bound_after_windows_exist_lists_every_one_of_them() {
        let mut h = Harness::new();
        // Both windows are up before anyone is watching. The loop in bind() is
        // the only thing that tells a taskbar started later what is on the
        // desktop, and it has to reach every window exactly once.
        h.add(1, "One", "a", (true, false, false, false));
        h.add(2, "Two", "b", (false, false, false, false));
        assert_eq!(h.client.toplevels.len(), 0, "nobody to announce to yet");

        h.bind_manager();

        assert_eq!(
            h.client.toplevels.len(),
            2,
            "every window that already exists, not just the last one"
        );
        assert_eq!(h.log_for("One").app_id, "a");
        assert_eq!(h.log_for("One").states, vec![HandleState::Activated as u32]);
        assert_eq!(h.log_for("One").done_events, 1);
        assert!(h.log_for("Two").states.is_empty());
        assert_eq!(h.log_for("Two").done_events, 1);
        assert_eq!(
            h.state.foreign.handles[&1].len(),
            1,
            "one handle per window"
        );
        assert_eq!(
            h.state.foreign.handles[&2].len(),
            1,
            "one handle per window"
        );

        // What the loop published is the handle later changes are written to,
        // rather than a second one that shadows it.
        h.state.foreign.update(1, "One (renamed)", "a");
        h.state.foreign.set_state(2, true, false, false, false);
        h.pump();
        assert_eq!(h.log_for("One (renamed)").title, "One (renamed)");
        assert_eq!(h.log_for("Two").states, vec![HandleState::Activated as u32]);
        assert_eq!(h.state.foreign.handles[&1].len(), 1);

        // A second taskbar started later gets one handle per window too.
        h.bind_manager();
        assert_eq!(h.client.toplevels.len(), 4);
        assert!(h
            .state
            .foreign
            .handles
            .values()
            .all(|entries| entries.len() == 2));
    }

    #[test]
    fn a_dialog_is_told_which_window_it_belongs_to() {
        let mut h = Harness::new();
        h.bind_manager();
        h.add(1, "Editor", "editor", (true, false, false, false));
        h.add_parented(2, "Save", "editor", (false, false, false, false), Some(1));

        assert_eq!(h.client.toplevels.len(), 2);
        let editor = h.handle_for("Editor");
        assert_eq!(
            h.log_for("Save").parent,
            Some(editor),
            "the dialogue names the handle of the window it belongs to"
        );
        assert_eq!(h.log_for("Save").parent_events, 1);
        assert_eq!(
            h.log_for("Editor").parent_events,
            0,
            "an ordinary window has no parent to name"
        );
        assert_eq!(h.state.foreign.toplevels[&2].parent, Some(1));
    }

    #[test]
    fn a_taskbar_that_starts_later_is_told_the_same() {
        // Both windows are already open when the taskbar binds, so every
        // handle is made in one pass over a map with no order in it: the
        // dialogue can be published before the window it belongs to.
        let mut h = Harness::new();
        h.add(1, "Editor", "editor", (false, false, false, false));
        h.add_parented(2, "Save", "editor", (false, false, false, false), Some(1));
        h.bind_manager();

        assert_eq!(h.client.toplevels.len(), 2);
        assert_eq!(h.log_for("Save").parent, Some(h.handle_for("Editor")));
        assert_eq!(h.log_for("Save").parent_events, 1);
    }

    #[test]
    fn a_dialog_announced_before_its_parent_is_told_once_it_appears() {
        // A dialogue may map before the window it belongs to — its parent has
        // a view and a name but nothing painted yet — and its handle is made
        // at a time when there is no other handle to name.
        let mut h = Harness::new();
        h.bind_manager();
        h.add_parented(2, "Save", "editor", (false, false, false, false), Some(1));
        assert_eq!(h.log_for("Save").parent_events, 0);
        assert_eq!(h.log_for("Save").parent, None);

        h.add(1, "Editor", "editor", (false, false, false, false));
        assert_eq!(h.log_for("Save").parent, Some(h.handle_for("Editor")));
        assert_eq!(h.log_for("Save").parent_events, 1);
    }

    #[test]
    fn a_dialog_is_told_when_its_parent_is_gone() {
        let mut h = Harness::new();
        h.bind_manager();
        h.add(1, "Editor", "editor", (false, false, false, false));
        h.add_parented(2, "Save", "editor", (false, false, false, false), Some(1));
        assert_eq!(h.log_for("Save").parent_events, 1);

        h.state.foreign.remove(1);
        h.pump();
        assert_eq!(
            h.log_for("Save").parent,
            None,
            "a taskbar left pointing at a closed window draws the dialogue under nothing"
        );
        assert_eq!(h.log_for("Save").parent_events, 2);
        assert_eq!(h.state.foreign.toplevels[&2].parent, None);
    }

    #[test]
    fn a_dialog_reparented_after_it_mapped_is_told() {
        // What an xdg-foreign import does: the portal's chooser is mapped
        // first and only then claimed by the program that asked for it.
        let mut h = Harness::new();
        h.bind_manager();
        h.add(1, "Editor", "editor", (false, false, false, false));
        h.add(
            2,
            "Open File",
            "xdg-desktop-portal",
            (false, false, false, false),
        );
        assert_eq!(h.log_for("Open File").parent_events, 0);

        h.state.foreign.set_parent(2, Some(1));
        h.pump();
        assert_eq!(h.log_for("Open File").parent, Some(h.handle_for("Editor")));
        assert_eq!(h.state.foreign.toplevels[&2].parent, Some(1));

        // And the same parent again is not a change.
        h.state.foreign.set_parent(2, Some(1));
        h.pump();
        assert_eq!(h.log_for("Open File").parent_events, 1);
    }

    #[test]
    fn a_manager_below_version_3_is_not_sent_a_parent() {
        // `parent` is the whole of what version 3 added. A manager that bound
        // at 2 has no such event in its protocol, so sending it would be a
        // protocol error rather than a convenience.
        let mut h = Harness::new();
        h.bind_manager_up_to(2);
        h.add(1, "Editor", "editor", (false, false, false, false));
        h.add_parented(2, "Save", "editor", (false, false, false, false), Some(1));

        assert_eq!(h.client.toplevels.len(), 2);
        assert_eq!(h.log_for("Editor").title, "Editor");
        assert_eq!(h.log_for("Save").title, "Save");
        for log in h.logs() {
            assert_eq!(log.parent_events, 0);
        }
    }

    #[test]
    fn a_stopped_manager_is_not_written_to_again() {
        let mut h = Harness::new();
        let manager = h.bind_manager();
        h.add(1, "One", "a", (false, false, false, false));
        assert_eq!(h.state.foreign.handles[&1].len(), 1);

        manager.stop();
        h.pump();
        assert_eq!(h.client.finished, 1);
        assert!(h.state.foreign.managers.is_empty());
        assert!(
            h.state
                .foreign
                .handles
                .get(&1)
                .is_none_or(|handles| handles.is_empty()),
            "the handles of a stopped manager are forgotten"
        );

        // The client is still holding its handle — the protocol asks it to
        // destroy it in its own time — and must not be sent anything after
        // `finished`.
        let (done, states) = (
            h.client.toplevels[0].2.done_events,
            h.client.toplevels[0].2.state_events,
        );
        h.state.foreign.set_state(1, true, false, false, false);
        h.state.foreign.update(1, "Renamed", "a");
        h.pump();
        assert_eq!(h.client.toplevels[0].2.done_events, done);
        assert_eq!(h.client.toplevels[0].2.state_events, states);
        assert_eq!(h.client.toplevels[0].2.title, "One");
    }

    #[test]
    fn a_manager_that_dies_without_stopping_is_forgotten() {
        let mut h = Harness::new();
        h.bind_manager();
        h.add(1, "One", "a", (false, false, false, false));
        h.add(2, "Two", "b", (false, false, false, false));
        assert_eq!(h.state.foreign.managers.len(), 1);
        assert_eq!(h.state.foreign.handles.len(), 2);

        // A taskbar that crashes sends no `stop`; the only trace it leaves is
        // a closed socket. If the destroyed() path is missing, its manager
        // stays in the list and its handles stay in the map for the life of
        // the compositor — one per window — and every later update is written
        // to a resource that is already gone.
        h.client_died();

        assert!(
            h.state.foreign.managers.is_empty(),
            "a manager that died without stop is forgotten"
        );
        assert!(
            h.state.foreign.handles.is_empty(),
            "and so are the handles only it could be written to"
        );
        assert_eq!(
            h.state.foreign.toplevels.len(),
            2,
            "the windows are still there; there is just nobody to tell"
        );

        // The windows carry on without a manager: nothing panics, nothing is
        // announced to a dead resource, and the state stays consistent. A
        // window announced while nobody is watching still gets its (empty)
        // slot in the map, which `prune` reclaims on the next change — what
        // must not survive is a handle, which is what could be written to.
        h.state.foreign.set_state(1, true, false, false, false);
        h.state.foreign.update(1, "Renamed", "a");
        h.state.foreign.remove(2);
        let dh = h.dh.clone();
        h.state.foreign.add::<TestCompositor>(
            &dh,
            3,
            "Three",
            "c",
            (false, false, false, false),
            Vec::new(),
            None,
        );
        assert!(
            h.state.foreign.handles.values().all(Vec::is_empty),
            "no handle for a window with no manager to write it to"
        );
        assert!(h.state.foreign.managers.is_empty());
        assert_eq!(h.state.foreign.toplevels.len(), 2);
    }

    #[test]
    fn requests_from_the_client_reach_the_compositor() {
        let mut h = Harness::new();
        h.bind_manager();
        h.add(1, "One", "a", (false, false, false, false));
        let proxy = h.client.proxies[&h.client.toplevels[0].1].clone();

        proxy.set_fullscreen(None);
        proxy.set_maximized();
        proxy.set_minimized();
        proxy.unset_minimized();
        proxy.close();
        h.pump();

        assert_eq!(h.state.fullscreen, vec![(1, true)]);
        assert_eq!(h.state.maximized, vec![(1, true)]);
        assert_eq!(h.state.minimized, vec![(1, true), (1, false)]);
        assert_eq!(h.state.closed, vec![1]);
        // Activation names a seat, which this test does not have.
        assert!(h.state.activated.is_empty());
    }

    #[test]
    fn re_announcing_a_window_refreshes_outputs_and_parent() {
        // The same view id announced again — what a remap looks like — must
        // refresh the handle in place rather than publish a second one, and
        // it must carry the whole of what changed: outputs, parent and
        // state, or a taskbar keeps the old screen and the old grouping.
        let mut h = Harness::new();
        h.bind_manager();
        let (first, second) = (h.outputs[0].clone(), h.outputs[1].clone());
        h.add_on(
            1,
            "Editor",
            "editor",
            (true, false, false, false),
            vec![first.clone()],
        );
        h.add(2, "Save", "editor", (false, false, false, false));
        let entered = h.log_for("Editor").entered.clone();
        assert_eq!(entered.len(), 1);
        let first_id = entered[0].clone();
        assert_eq!(h.log_for("Save").parent_events, 0);
        let done = (
            h.log_for("Editor").done_events,
            h.log_for("Save").done_events,
        );

        // Second announcement of window 1, now on the second screen and
        // fullscreen; window 2 re-announced with its parent named.
        h.add_on(
            1,
            "Editor",
            "editor",
            (true, false, false, true),
            vec![second.clone()],
        );
        h.add_parented(2, "Save", "editor", (false, false, false, false), Some(1));

        assert_eq!(h.client.toplevels.len(), 2, "still one handle per window");
        let editor_log = h.log_for("Editor");
        assert_eq!(editor_log.left, vec![first_id.clone()]);
        assert_eq!(editor_log.entered.len(), 2);
        assert_eq!(
            editor_log.states,
            vec![
                HandleState::Activated as u32,
                HandleState::Fullscreen as u32
            ]
        );
        assert_eq!(editor_log.done_events, done.0 + 1);
        let save_log = h.log_for("Save");
        assert_eq!(save_log.parent, Some(h.handle_for("Editor")));
        assert_eq!(save_log.parent_events, 1);
        assert!(
            save_log.done_events > done.1,
            "the parent arrived under a done"
        );
        assert_eq!(h.state.foreign.toplevels[&1].outputs, vec![second]);
        assert!(h.state.foreign.toplevels[&1].fullscreen);
        assert_eq!(h.state.foreign.toplevels[&2].parent, Some(1));
    }

    #[test]
    fn two_managers_at_different_versions_each_get_their_own_desktop() {
        // v3 and v2 bound side by side: the v3 manager is told the parent,
        // the v2 manager is told everything else and nothing about a
        // parent, and a request on either still acts.
        let mut h = Harness::new();
        h.bind_manager_up_to(2);
        h.bind_manager();
        h.add(1, "Editor", "editor", (false, false, false, false));
        h.add_parented(2, "Save", "editor", (false, false, false, false), Some(1));

        assert_eq!(
            h.client.toplevels.len(),
            4,
            "one handle per manager per window"
        );
        let saves: Vec<&HandleLog> = h.logs().filter(|log| log.title == "Save").collect();
        assert_eq!(saves.len(), 2);
        let winners: Vec<&HandleLog> = saves
            .iter()
            .copied()
            .filter(|log| log.parent_events > 0)
            .collect();
        assert_eq!(
            winners.len(),
            1,
            "only the version 3 manager names a parent"
        );
        assert!(saves.iter().any(|log| log.parent_events == 0));
        // The parent is named by the handle that manager made for the
        // window — one of the two Editor handles on this connection.
        let editor_handles: Vec<ObjectId> = h
            .client
            .toplevels
            .iter()
            .filter(|(_, _, log)| log.title == "Editor")
            .map(|(_, handle, _)| handle.clone())
            .collect();
        assert!(
            winners[0]
                .parent
                .as_ref()
                .is_some_and(|parent| editor_handles.contains(parent)),
            "the v3 manager names its own Editor handle"
        );

        h.state.foreign.set_parent(2, None);
        h.pump();
        assert_eq!(
            h.client
                .toplevels
                .iter()
                .filter(|(_, _, log)| log.title == "Save" && log.parent_events > 1)
                .count(),
            1,
            "the cleared parent reaches the v3 manager only"
        );
    }

    #[test]
    fn a_late_wl_output_bind_gets_its_output_enter() {
        // Publication happened while the client had no `wl_output` for the
        // screen at all (`client_outputs` empty), so no `output_enter`
        // could be sent. Binding one afterwards must re-announce the stored
        // outputs for that binding — before the fix the window later got a
        // bare `output_leave` with no enter behind it.
        let mut h = Harness::purge_outputs();
        let (first, second) = (h.outputs[0].clone(), h.outputs[1].clone());
        h.bind_manager();
        h.add_on(
            1,
            "One",
            "a",
            (true, false, false, false),
            vec![first.clone()],
        );
        assert!(
            h.log().entered.is_empty(),
            "no wl_output bound yet, so no enter could be sent"
        );

        let late = h.bind_output_late(h.output_global(0));
        assert_eq!(
            h.log().entered,
            vec![late.clone()],
            "the late bind is announced"
        );

        h.state.foreign.set_outputs(1, vec![second.clone()]);
        h.pump();
        assert_eq!(h.log().left, vec![late], "and the leave matches an enter");
    }

    #[test]
    fn requests_after_the_manager_finished_are_ignored() {
        // `stop` sends `finished` and the handles are forgotten here, but
        // the resources stay alive until the client destroys them. A
        // request sent in that window must not act: the manager has been
        // told it is over.
        let mut h = Harness::new();
        let manager = h.bind_manager();
        h.add(1, "One", "a", (false, false, false, false));
        let proxy = h.client.proxies[&h.client.toplevels[0].1].clone();

        manager.stop();
        h.pump();
        assert_eq!(h.client.finished, 1);

        proxy.set_fullscreen(None);
        proxy.close();
        h.pump();
        assert!(
            h.state.fullscreen.is_empty(),
            "a finished manager cannot fullscreen"
        );
        assert!(h.state.closed.is_empty(), "nor close");
        assert!(h.state.maximized.is_empty() && h.state.minimized.is_empty());
    }

    #[test]
    fn requests_after_a_handle_is_destroyed_are_ignored() {
        let mut h = Harness::new();
        h.bind_manager();
        h.add(1, "One", "a", (false, false, false, false));
        let proxy = h.client.proxies[&h.client.toplevels[0].1].clone();

        proxy.destroy();
        h.pump();
        assert!(
            h.state
                .foreign
                .handles
                .get(&1)
                .is_none_or(|handles| handles.is_empty()),
            "the destroyed handle is forgotten"
        );
        proxy.set_maximized();
        h.pump();
        assert!(
            h.state.maximized.is_empty(),
            "a destroyed handle cannot act"
        );
    }

    #[test]
    fn a_window_named_as_its_own_parent_has_no_parent() {
        // An X11 `transient_for` naming itself (or a dialog re-announced
        // with its own id) must not publish `parent` equal to the window's
        // own handle.
        let mut h = Harness::new();
        h.bind_manager();
        h.add_parented(1, "One", "a", (false, false, false, false), Some(1));
        assert_eq!(h.log().parent_events, 0);
        assert_eq!(h.state.foreign.toplevels[&1].parent, None);

        h.add(2, "Two", "b", (false, false, false, false));
        h.state.foreign.set_parent(2, Some(2));
        h.pump();
        let log = h.log_for("Two");
        assert_ne!(log.parent, Some(h.handle_for("Two")));
        assert_eq!(h.state.foreign.toplevels[&2].parent, None);
    }

    #[test]
    fn a_removed_output_leaves_the_stored_outputs() {
        // A window the shell has not placed is skipped by the output sync,
        // so `output_gone` is the only thing that takes the dead monitor
        // out of its stored list — a late-binding manager would otherwise
        // be told the window sits on an unplugged screen.
        let mut h = Harness::new();
        let (first, second) = (h.outputs[0].clone(), h.outputs[1].clone());
        h.add_on(
            1,
            "One",
            "a",
            (false, false, false, false),
            vec![first.clone(), second.clone()],
        );
        let gone = h.state.foreign.toplevel_outputs_by_name("UNIT-1");
        assert_eq!(gone, Some(first.clone()));
        h.state.foreign.output_gone(&first);

        assert_eq!(h.state.foreign.toplevels[&1].outputs, vec![second.clone()]);
        assert_eq!(h.state.foreign.toplevel_outputs_by_name("UNIT-1"), None);

        // A manager binding now is announced only what survived.
        h.bind_manager();
        assert_eq!(h.log().entered.len(), 1, "one screen, not the dead one too");
    }

    #[test]
    fn sync_outputs_prunes_once_and_touches_every_window() {
        // The hoist: one prune for the pass, and the windows that did not
        // change send nothing, while the ones that did still move.
        let mut h = Harness::new();
        h.bind_manager();
        let (first, second) = (h.outputs[0].clone(), h.outputs[1].clone());
        h.add_on(
            1,
            "One",
            "a",
            (true, false, false, false),
            vec![first.clone()],
        );
        h.add_on(
            2,
            "Two",
            "b",
            (false, false, false, false),
            vec![second.clone()],
        );
        let (done_one, done_two) = (h.log_for("One").done_events, h.log_for("Two").done_events);
        let entered_two = h.log_for("Two").entered.len();

        h.state
            .foreign
            .sync_outputs(vec![(1, vec![first.clone()]), (2, vec![first.clone()])]);
        h.pump();

        assert_eq!(
            h.log_for("One").done_events,
            done_one,
            "unchanged windows send nothing"
        );
        assert_eq!(h.log_for("Two").done_events, done_two + 1);
        assert_eq!(h.log_for("Two").entered.len(), entered_two + 1);
        assert_eq!(h.state.foreign.toplevels[&2].outputs, vec![first]);
    }
}
