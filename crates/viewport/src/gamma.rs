// SPDX-License-Identifier: GPL-3.0-or-later
//
// wlr-gamma-control-v1: night light, and colour calibration.
//
// This is what wlsunset, gammastep and redshift speak. There is no other way
// for them to work: a colour temperature shift is a per-output gamma ramp
// programmed into the CRTC, and a client cannot touch DRM. Without the
// protocol they start, find nothing, and exit — which is what "the screen never
// warms up in the evening" looks like from the outside.
//
// Smithay implements none of it, so the dispatch is here.
//
// The ramp itself goes through the legacy gamma ioctl rather than the atomic
// GAMMA_LUT property. Both exist on a modern driver, and the legacy one is a
// single call that does not have to join the commit that is putting a frame on
// screen — a gamma change that had to wait for a page flip would be a colour
// shift that only lands when something moves.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use smithay::output::Output;
use smithay::reexports::wayland_protocols_wlr::gamma_control::v1::server::{
    zwlr_gamma_control_manager_v1::{self, ZwlrGammaControlManagerV1},
    zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};

use crate::state::trusted_native;

/// The version of wlr-gamma-control-v1 this implements.
///
/// The pinned `wayland-protocols-wlr` XML declares one, and the global is
/// advertised at it. Pinned in `handlers::tests` so a bump has to be recorded.
pub(crate) const VERSION: u32 = 1;

/// One output's ramp: red, green and blue, each `size` entries.
#[derive(Debug, Clone, PartialEq)]
pub struct Ramp {
    pub red: Vec<u16>,
    pub green: Vec<u16>,
    pub blue: Vec<u16>,
}

/// Split what a client wrote into three channels.
///
/// The client sends `3 * size` unsigned shorts in the machine's own byte order
/// — red, then green, then blue — through a file descriptor. Anything shorter
/// is refused rather than padded: a ramp that is half zeroes is a black screen,
/// and a client that miscounted would have no way to tell what happened.
pub fn split(bytes: &[u8], size: usize) -> Option<Ramp> {
    // `size` comes from the CRTC, but the multiplication is still checked: a
    // wrapped length could match a short buffer in a release build, after
    // which the slicing below reads past it.
    let wanted = size.checked_mul(3)?.checked_mul(2)?;
    if size == 0 || bytes.len() != wanted {
        return None;
    }
    let values: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_ne_bytes([pair[0], pair[1]]))
        .collect();
    Some(Ramp {
        red: values[..size].to_vec(),
        green: values[size..size * 2].to_vec(),
        blue: values[size * 2..].to_vec(),
    })
}

/// The ramp that changes nothing: each entry the fraction of full scale its
/// index is.
///
/// What an output should wear when no client is looking after it.
pub fn identity(size: usize) -> Ramp {
    let channel: Vec<u16> = (0..size)
        .map(|i| {
            if size <= 1 {
                u16::MAX
            } else {
                // Rounded through u128 rather than computed in u16, which
                // would overflow at the top of the ramp and wrap to black —
                // and through u32, which wraps the same way past ~65k
                // entries.
                let top = u128::from(u16::MAX);
                ((i as u128 * top) / (size as u128 - 1)) as u16
            }
        })
        .collect();
    Ramp {
        red: channel.clone(),
        green: channel.clone(),
        blue: channel,
    }
}

impl Ramp {
    /// Whether this ramp carries no curve at all: every entry zero, or no
    /// entries to begin with.
    ///
    /// Programming such a table literally is a black screen, and both a
    /// client sending an all-zero ramp to say "put it back" and a profile
    /// carrying an empty or all-zero calibration table mean exactly that:
    /// there is no curve here for anyone to wear.
    fn is_degenerate(&self) -> bool {
        [self.red.iter(), self.green.iter(), self.blue.iter()]
            .into_iter()
            .flatten()
            .all(|v| *v == 0)
    }

    /// Whether this ramp carries no curve: a flat non-zero table is just as
    /// degenerate as an empty one.
    ///
    /// A constant ramp — every entry of every channel the same value —
    /// programmes a solid colour, and it slips past [`Self::is_degenerate`]
    /// precisely because that test only asks whether the ramp is dark
    /// enough to be a reset signal. A ramp of a single entry has no pair
    /// of entries to differ in, and is flat by construction.
    ///
    /// Whole-ramp rather than per-channel, deliberately: a real calibration
    /// can hold one channel nearly still while the others move, and a
    /// client ramp that leaves a channel at one level while the others
    /// curve is a deliberate tint, not a solid colour. The stricter
    /// per-channel span lives in `icc::vcgt`, where the profile is being
    /// read; this is the same refusal for the case that matters here — a
    /// ramp with no curve in any channel at all. One that moves in at
    /// least one channel is a curve, however dark, and is kept.
    fn is_flat(&self) -> bool {
        [&self.red, &self.green, &self.blue]
            .iter()
            .all(|channel| channel.windows(2).all(|pair| pair[0] == pair[1]))
    }

    /// Apply this calibration after `client`'s ramp.
    ///
    /// Both are `size`-entry tables over the same input range. The client's
    /// table maps an index to a 16-bit level; the calibration maps that level
    /// to what the monitor needs. The result samples the calibration at each
    /// client level, interpolated between its entries — so a night-light
    /// client and a monitor profile both reach the screen, which applying
    /// either one alone would not.
    pub fn compose(&self, client: &Ramp) -> Ramp {
        let sample = |table: &[u16], value: u16| -> u16 {
            let last = table.len().saturating_sub(1);
            if last == 0 {
                return table.first().copied().unwrap_or(0);
            }
            let at = f64::from(value) / f64::from(u16::MAX) * last as f64;
            let lo = at.floor() as usize;
            let hi = (lo + 1).min(last);
            let frac = at - lo as f64;
            let blended = f64::from(table[lo]) * (1.0 - frac) + f64::from(table[hi]) * frac;
            blended.round().clamp(0.0, f64::from(u16::MAX)) as u16
        };
        Ramp {
            red: client.red.iter().map(|v| sample(&self.red, *v)).collect(),
            green: client
                .green
                .iter()
                .map(|v| sample(&self.green, *v))
                .collect(),
            blue: client.blue.iter().map(|v| sample(&self.blue, *v)).collect(),
        }
    }
}

/// The ramp an output should actually wear, at exactly `size` entries.
///
/// `calibration` is the `vcgt` table read from a monitor profile, `client`
/// is what a `wlr-gamma-control` client last set, and either may be absent.
/// The client's table is applied through the calibration when both exist, the
/// same composition [`Ramp::compose`] documents.
///
/// Always `size` entries, because the CRTC's LUT is a fixed size and the two
/// sides disagree about it. `drm`'s `set_gamma` refuses a table shorter than
/// the CRTC's `gamma_length` outright — the ramp is silently not applied —
/// and takes only the first `gamma_length` entries of a longer one, which
/// programmes the bottom slice of the curve instead of the curve. A profile
/// written by a colorimeter carries whatever entry count its author chose
/// (commonly 256) against LUTs of 1024 or 4096, so a table of the wrong
/// length is the ordinary case, not a corrupt one.
///
/// A table that already has one entry per slot is returned untouched: sampling
/// it again through the identity would move every value by a float rounding
/// step, and a client's ramp is the one thing here that should reach the
/// hardware exactly as it was sent.
///
/// A degenerate table — all zeroes, empty, or flat at one level — is
/// treated as absent rather than worn: programming it literally blacks the
/// screen (or paints it one solid colour), which is not what either a
/// client asking for a reset or a profile with no curve in it meant.
/// A ramp with a single live entry anywhere is a curve, however dark, and is
/// kept.
pub fn effective_ramp(calibration: Option<&Ramp>, client: Option<&Ramp>, size: usize) -> Ramp {
    // Degenerate tables are dropped before the match, so every arm below —
    // composition included — sees only curves that mean something. Left in,
    // an all-zero client ramp would compose to black over a calibration
    // instead of falling back to it.
    let calibration = calibration.filter(|ramp| !ramp.is_degenerate() && !ramp.is_flat());
    let client = client.filter(|ramp| !ramp.is_degenerate() && !ramp.is_flat());
    match (calibration, client) {
        // The client's table is what is being mapped, so the result has the
        // client's length; fitted below if that is not this CRTC's.
        (Some(calibration), Some(client)) => fitted(calibration.compose(client), size),
        // No client: the calibration is the curve, sampled at every slot.
        (Some(calibration), None) => calibration.compose(&identity(size)),
        (None, Some(client)) => fitted(client.clone(), size),
        (None, None) => identity(size),
    }
}

/// `ramp` at exactly `size` entries, sampling it only when it is not already
/// the right shape.
fn fitted(ramp: Ramp, size: usize) -> Ramp {
    if ramp.red.len() == size && ramp.green.len() == size && ramp.blue.len() == size {
        return ramp;
    }
    ramp.compose(&identity(size))
}

/// A brightness multiplier on a ramp: every entry scaled by `level` (0..1).
///
/// This is the idle dim — it scales whatever curve the output is already
/// wearing (calibration, night-light client) rather than replacing it, so a
/// dimmed desk keeps its colour profile. A level of 1 returns the ramp
/// untouched, so the common case costs nothing and moves no value by a
/// rounding step.
pub fn scaled(ramp: &Ramp, level: f64) -> Ramp {
    if !level.is_finite() || level >= 1.0 {
        return ramp.clone();
    }
    let level = level.clamp(0.0, 1.0);
    let scale = |table: &[u16]| -> Vec<u16> {
        table
            .iter()
            .map(|v| (f64::from(*v) * level).round() as u16)
            .collect()
    };
    Ramp {
        red: scale(&ramp.red),
        green: scale(&ramp.green),
        blue: scale(&ramp.blue),
    }
}

/// What the compositor has to be able to do for a ramp to reach a monitor.
pub trait GammaControlHandler {
    fn gamma_control_state(&mut self) -> &mut GammaControlState;

    /// How many entries this output's CRTC takes, or `None` if it cannot do
    /// gamma at all.
    fn gamma_size(&mut self, output: &Output) -> Option<u32>;

    /// Program a ramp, or restore the identity ramp when there is none.
    ///
    /// `None` means the client went away and the display should go back to
    /// what it was: a night-light client being killed must not leave the screen
    /// orange until the next reboot.
    fn set_gamma(&mut self, output: &Output, ramp: Option<&Ramp>) -> bool;

    /// Whether the session is locked, so a ramp is refused rather than
    /// programmed behind the lock screen.
    ///
    /// Every other display mutator refuses while locked (output power,
    /// output management, the IPC path in `apply.rs`); the Wayland dispatch
    /// never passes through those, so it asks here instead. A background
    /// daemon must not reprogram — or blacken — the lock screen.
    fn session_locked(&mut self) -> bool {
        false
    }
}

/// The global, and who holds each output.
#[derive(Debug, Default)]
pub struct GammaControlState {
    /// One client at a time per output. A second wlsunset started by mistake
    /// would otherwise fight the first, one ramp per second.
    ///
    /// Keyed by [`Output`] identity rather than by name. A name outlives the
    /// monitor that wore it — unplug a DP-1, plug in another, and the new head
    /// is DP-1 again — and a name-keyed entry left behind by the old one would
    /// either own the new monitor or fight whoever claimed it. Identity keys
    /// make a replugged head a new output, [`Self::output_gone`] reaps the
    /// entry of the one that went, and a new `Output` that reuses a name takes
    /// over with the replace-and-fail-the-old this protocol has always had.
    // Hashing `Output` hashes the `Arc` behind it, which never moves: the
    // interior mutability clippy sees in there cannot change a key.
    #[allow(clippy::mutable_key_type)]
    controls: HashMap<Output, ZwlrGammaControlV1>,
}

impl GammaControlState {
    pub fn new<D>(display: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<ZwlrGammaControlManagerV1, ()> + 'static,
    {
        display.create_global::<D, ZwlrGammaControlManagerV1, _>(VERSION, ());
        Self::default()
    }

    /// A head went away: fail and drop the control still held for its name.
    ///
    /// Called from `output_removed`. Left behind, a night-light client's
    /// control would keep writing ramps for a monitor it no longer owns and
    /// hold the name against the head that takes it over. `failed` is the
    /// protocol's answer to "this control is finished", and the `failed` flag
    /// keeps its later destroy from clearing a ramp that now belongs to
    /// someone else.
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
    /// `keep` is the head taking the name over: a genuinely new `Output`
    /// reusing a name a dead head left behind replaces the stale control and
    /// fails it — the same answer this protocol already gives a second client
    /// claiming a live output.
    fn forget(&mut self, name: &str, keep: Option<&Output>) {
        let stale: Vec<Output> = self
            .controls
            .keys()
            .filter(|held| Some(*held) != keep && held.name() == name)
            .cloned()
            .collect();
        for held in stale {
            if let Some(previous) = self.controls.remove(&held) {
                if let Some(data) = previous.data::<ControlData>() {
                    data.failed.store(true, Ordering::Relaxed);
                }
                previous.failed();
            }
        }
    }
}

/// What a control object knows.
#[derive(Debug)]
pub struct ControlData {
    pub output: Output,
    /// Whether this control has been failed already, so a destroy does not
    /// clear a ramp that belongs to whoever took over.
    ///
    /// An `AtomicBool` rather than a `Mutex` because there is nothing to
    /// protect — every touch happens on the event loop's own thread, between
    /// dispatches — and a poisoned lock here would turn one panic anywhere
    /// into every later SetGamma and destroy panicking in its place.
    failed: Arc<AtomicBool>,
}

/// The data for a control object that is created only to be failed: a request
/// from a sandboxed client, or an output that went between the client looking
/// it up and asking.
///
/// The object still has to be initialised — wayland-backend treats an unbound
/// `New` id as a fatal bug — so it gets a stand-in output and the `failed`
/// flag before anyone can touch its ramp. The `failed` event carries no
/// payload, so the stand-in is never shown to the client.
fn unavailable_control() -> ControlData {
    ControlData {
        output: Output::new(
            "gone".to_owned(),
            smithay::output::PhysicalProperties {
                size: (0, 0).into(),
                subpixel: smithay::output::Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        ),
        failed: Arc::new(AtomicBool::new(true)),
    }
}

impl<D> GlobalDispatch<ZwlrGammaControlManagerV1, (), D> for GammaControlState
where
    D: GlobalDispatch<ZwlrGammaControlManagerV1, ()>
        + Dispatch<ZwlrGammaControlManagerV1, ()>
        + Dispatch<ZwlrGammaControlV1, ControlData>
        + GammaControlHandler
        + 'static,
{
    /// A gamma ramp changes every pixel on a screen, and a sandboxed client is
    /// not told the global exists.
    fn can_view(client: Client, _global_data: &()) -> bool {
        trusted_native(&client)
    }

    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrGammaControlManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }
}

impl<D> Dispatch<ZwlrGammaControlManagerV1, (), D> for GammaControlState
where
    D: Dispatch<ZwlrGammaControlManagerV1, ()>
        + Dispatch<ZwlrGammaControlV1, ControlData>
        + GammaControlHandler
        + 'static,
{
    fn request(
        state: &mut D,
        client: &Client,
        _manager: &ZwlrGammaControlManagerV1,
        request: zwlr_gamma_control_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        let zwlr_gamma_control_manager_v1::Request::GetGammaControl { id, output } = request else {
            return;
        };

        // Every `New` id has to be initialised before this returns, refused
        // paths included: wayland-backend treats an id the handler left
        // unbound as a fatal bug. `can_view` already refuses the global to a
        // sandboxed client, but it does not run per request, so the trust
        // decision is repeated here — and its refusal binds the object and
        // fails it instead of returning early. No ramp is touched either way.
        if !trusted_native(client) {
            tracing::debug!("gamma: ignoring a request from a sandboxed client");
            let control = data_init.init(id, unavailable_control());
            control.failed();
            return;
        }

        if state.session_locked() {
            // A ramp changes every pixel on the screen, including the lock
            // screen's: refused like output power and output management are.
            tracing::debug!("gamma: refusing a control while the session is locked");
            let control = data_init.init(id, unavailable_control());
            control.failed();
            return;
        }

        let Some(output) = Output::from_resource(&output) else {
            // The output went between the client looking it up and asking.
            // Initialising and failing is the only way to say so: there is no
            // error on the manager for it.
            let control = data_init.init(id, unavailable_control());
            control.failed();
            return;
        };

        let name = output.name();
        let size = state.gamma_size(&output);
        let control = data_init.init(
            id,
            ControlData {
                output: output.clone(),
                failed: Arc::new(AtomicBool::new(size.is_none())),
            },
        );

        let Some(size) = size else {
            // No gamma on this CRTC — a virtual output, or a driver that does
            // not offer it. Saying so lets a night-light client skip this
            // monitor rather than wait for a ramp that will never take.
            control.failed();
            return;
        };

        // How many entries the client has to send. Everything it does next
        // depends on this number, so it goes out before anything else can.
        control.gamma_size(size);

        // A head that took this name over from one that went without being
        // reaped: its stale control is failed and dropped, exactly as the
        // takeover below fails the previous claimant.
        state.gamma_control_state().forget(&name, Some(&output));

        // The new client takes over, and the old one is told rather than left
        // writing ramps that go nowhere.
        if let Some(previous) = state
            .gamma_control_state()
            .controls
            .insert(output, control.clone())
        {
            if let Some(data) = previous.data::<ControlData>() {
                data.failed.store(true, Ordering::Relaxed);
            }
            previous.failed();
        }
    }
}

impl<D> Dispatch<ZwlrGammaControlV1, ControlData, D> for GammaControlState
where
    D: Dispatch<ZwlrGammaControlV1, ControlData> + GammaControlHandler + 'static,
{
    fn request(
        state: &mut D,
        client: &Client,
        control: &ZwlrGammaControlV1,
        request: zwlr_gamma_control_v1::Request,
        data: &ControlData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        if !trusted_native(client) {
            tracing::debug!("gamma: ignoring a ramp from a sandboxed client");
            return;
        }
        let zwlr_gamma_control_v1::Request::SetGamma { fd } = request else {
            return;
        };

        if data.failed.load(Ordering::Relaxed) {
            // Someone else owns this output now. Silently ignoring is right:
            // the client has already been told, and a second failed event on
            // an object it is about to destroy is noise.
            return;
        }

        if state.session_locked() {
            tracing::debug!("gamma: ignoring a ramp while the session is locked");
            return;
        }

        let fail_control = |state: &mut D, control: &ZwlrGammaControlV1, data: &ControlData| {
            data.failed.store(true, Ordering::Relaxed);
            let managed = state.gamma_control_state();
            if managed.controls.get(&data.output) == Some(control) {
                managed.controls.remove(&data.output);
            }
            control.failed();
        };

        let Some(size) = state.gamma_size(&data.output) else {
            fail_control(state, control, data);
            return;
        };

        // `size` comes from the CRTC, but it is still checked and bounded
        // before anything multiplies it: an unchecked `size * 3 * 2` here
        // wraps in a release build and the allocation below takes the
        // wrapped length, while `split`'s own checked length only guards
        // the slicing after the bytes are in. A real CRTC LUT is at most
        // a few thousand entries (1024 and 4096 are the sizes in the
        // wild); past the cap there is no ramp this output can programme,
        // so fail the control rather than allocate by a lie.
        const MAX_GAMMA_ENTRIES: u32 = 1 << 16;
        let Some(size) = size.checked_mul(3).and_then(|n| n.checked_mul(2)) else {
            fail_control(state, control, data);
            return;
        };
        if size > MAX_GAMMA_ENTRIES * 3 * 2 {
            fail_control(state, control, data);
            return;
        }
        let wanted = size as usize;
        let bytes = match read_exactly(&fd, wanted) {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::warn!("could not read a gamma ramp: {e}");
                fail_control(state, control, data);
                return;
            }
        };

        // The byte count is `entries * 3 * 2` (three channels of 16-bit
        // values), checked here rather than trusted to the multiplication
        // above: `split` refuses a wrapped length only after the bytes
        // behind it were allocated, so the check belongs before allocation.
        let Some(ramp) = split(&bytes, (size / 6) as usize) else {
            control.post_error(
                zwlr_gamma_control_v1::Error::InvalidGamma,
                "the ramp is not three channels of the size this output asked for",
            );
            return;
        };

        if !state.set_gamma(&data.output, Some(&ramp)) {
            fail_control(state, control, data);
        }
    }

    fn destroyed(
        state: &mut D,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        control: &ZwlrGammaControlV1,
        data: &ControlData,
    ) {
        if data.failed.load(Ordering::Relaxed) {
            // Superseded: the ramp on screen belongs to whoever took over, and
            // clearing it here would undo their work.
            return;
        }
        let managed = state.gamma_control_state();
        if managed.controls.get(&data.output) == Some(control) {
            managed.controls.remove(&data.output);
            // Back to the identity ramp. A night-light client that was killed
            // must not leave the screen orange until the next reboot.
            state.set_gamma(&data.output, None);
        }
    }
}

/// Read exactly `len` bytes, or say why not.
///
/// A client writes the ramp into a memfd and hands the descriptor over, so a
/// short read is a client that miscounted rather than a stream that will have
/// more later — but read(2) is still allowed to return less than asked for, so
/// this loops rather than trusting one call.
///
/// The duplicate is made nonblocking first. The descriptor arrives over the
/// wire from an untrusted client, and nothing on the wire enforces the memfd:
/// a hostile one may send a pipe with no writer, and a blocking read on that
/// would hold the single-threaded event loop still — every output frozen — for
/// as long as the silence lasted. Nonblocking turns the silence into an error
/// this side survives. For the memfd the protocol actually expects it changes
/// nothing: O_NONBLOCK has no effect on reads from a regular file.
fn read_exactly(fd: &OwnedFd, len: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    let mut file = std::fs::File::from(fd.as_fd().try_clone_to_owned()?);

    // The flag lives on the open file description, which a dup shares with the
    // client's own descriptor — so strictly speaking the client's copy turns
    // nonblocking too. That is harmless: a memfd ignores it, and a pipe the
    // client kept open was not going to be written again once the ramp was
    // sent. If the flags cannot even be read, carrying on as before is better
    // than failing a ramp that would have worked.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags != -1 {
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }

    // Loop only while progress is being made. On a regular file every read
    // returns everything left, so this runs once; on anything else, a read
    // that comes back empty or WouldBlock means the rest is not coming.
    let mut bytes = vec![0u8; len];
    let mut filled = 0;
    while filled < len {
        match file.read(&mut bytes[filled..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "the ramp did not arrive",
                ));
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "the ramp did not arrive",
                ));
            }
            Err(e) => return Err(e),
        }
    }

    // Nothing may follow. A descriptor holding more than the ramp is a client
    // that has miscounted, and taking the first part of it would program a
    // ramp made of the wrong numbers.
    let mut extra = [0u8; 1];
    loop {
        match file.read(&mut extra) {
            Ok(0) => return Ok(bytes),
            // A pipe whose writer is still open but has said everything it had to
            // say reports WouldBlock here rather than end of file. That is
            // "nothing more arrived", which for a ramp of exactly the right length
            // is success; refusing it would punish a client for holding its own
            // descriptor open.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "the ramp is longer than this output's gamma size",
                ));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Wire the dispatch into a compositor state.
#[macro_export]
macro_rules! delegate_gamma_control {
    ($ty:ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::gamma_control::v1::server::zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1: ()
        ] => $crate::gamma::GammaControlState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::gamma_control::v1::server::zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1: ()
        ] => $crate::gamma::GammaControlState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            smithay::reexports::wayland_protocols_wlr::gamma_control::v1::server::zwlr_gamma_control_v1::ZwlrGammaControlV1: $crate::gamma::ControlData
        ] => $crate::gamma::GammaControlState);
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes_of(values: &[u16]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_ne_bytes()).collect()
    }

    #[test]
    fn the_three_channels_come_out_in_order() {
        // Red, then green, then blue — not interleaved. Getting this wrong
        // produces a picture that is wrong in a way that looks deliberate.
        let ramp = split(&bytes_of(&[1, 2, 3, 4, 5, 6]), 2).expect("should split");
        assert_eq!(ramp.red, vec![1, 2]);
        assert_eq!(ramp.green, vec![3, 4]);
        assert_eq!(ramp.blue, vec![5, 6]);
    }

    #[test]
    fn a_short_ramp_is_refused_rather_than_padded() {
        // Padding with zeroes is a black screen, and the client would have no
        // way to tell what happened.
        assert!(split(&bytes_of(&[1, 2, 3, 4, 5]), 2).is_none());
        assert!(split(&[], 2).is_none());
    }

    #[test]
    fn a_long_ramp_is_refused_too() {
        // Taking the first part of it programs a ramp made of the wrong
        // numbers, which is worse than refusing.
        assert!(split(&bytes_of(&[1, 2, 3, 4, 5, 6, 7]), 2).is_none());
    }

    #[test]
    fn a_calibration_composes_with_a_client_ramp() {
        // The monitor profile's ramp applied to what the client asked for: an
        // identity client ramp leaves the calibration alone, a flat one lands
        // on its first entry, and one that reaches full scale lands on its
        // last.
        let calibration = Ramp {
            red: vec![0, 1000, 2000, 3000],
            green: vec![0, 1000, 2000, 3000],
            blue: vec![0, 1000, 2000, 3000],
        };
        assert_eq!(
            calibration.compose(&identity(4)).red,
            vec![0, 1000, 2000, 3000]
        );

        let flat = Ramp {
            red: vec![0, 0, 0, 0],
            green: vec![0, 0, 0, 0],
            blue: vec![0, 0, 0, 0],
        };
        assert_eq!(calibration.compose(&flat).red, vec![0, 0, 0, 0]);

        let full = Ramp {
            red: vec![u16::MAX; 4],
            green: vec![u16::MAX; 4],
            blue: vec![u16::MAX; 4],
        };
        assert_eq!(calibration.compose(&full).red, vec![3000, 3000, 3000, 3000]);
    }

    #[test]
    fn a_zero_size_is_not_a_ramp() {
        assert!(split(&[], 0).is_none());
    }

    #[test]
    fn the_identity_ramp_runs_from_nothing_to_everything() {
        // Computed in u16 this overflows at the top and wraps to black, which
        // is a screen that goes dark when a night-light client exits.
        let ramp = identity(256);
        assert_eq!(ramp.red[0], 0);
        assert_eq!(ramp.red[255], u16::MAX);
        assert_eq!(ramp.red[128], 32896);
        assert!(ramp.red.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(ramp.red, ramp.blue);
    }

    #[test]
    fn a_one_entry_ramp_does_not_divide_by_zero() {
        let ramp = identity(1);
        assert_eq!(ramp.red, vec![u16::MAX]);
    }

    #[test]
    fn a_full_size_ramp_splits() {
        // What wlsunset actually sends: 256 entries per channel.
        let values: Vec<u16> = (0..256 * 3).map(|i| i as u16).collect();
        let ramp = split(&bytes_of(&values), 256).expect("should split");
        assert_eq!(ramp.red.len(), 256);
        assert_eq!(ramp.green[0], 256);
        assert_eq!(ramp.blue[255], 767);
    }

    #[test]
    fn a_calibration_of_another_size_is_sampled_at_every_lut_slot() {
        // A colorimeter profile with four entries against a 256-entry CRTC:
        // the raw table is shorter than the LUT, which drm's set_gamma
        // refuses, so it has to arrive as one entry per slot.
        let calibration = Ramp {
            red: vec![0, 1000, 2000, 3000],
            green: vec![0, 1000, 2000, 3000],
            blue: vec![0, 1000, 2000, 3000],
        };
        let ramp = effective_ramp(Some(&calibration), None, 256);
        assert_eq!(ramp.red.len(), 256);
        assert_eq!(ramp.green.len(), 256);
        assert_eq!(ramp.blue.len(), 256);
        // The curve survives the sampling: the ends and the first quarter of
        // the table land where they should on a 0..255 index.
        assert_eq!(ramp.red[0], 0);
        assert_eq!(ramp.red[255], 3000);
        assert_eq!(ramp.red[85], 1000);
    }

    #[test]
    fn a_client_ramp_of_the_lut_size_is_untouched() {
        // The one table that must reach the hardware exactly as sent: the
        // client asked for it, entry for entry, and it already fits.
        let client = Ramp {
            red: (0..256).map(|i| i as u16 * 257).collect(),
            green: (0..256).map(|i| (255 - i) as u16 * 257).collect(),
            blue: vec![1234; 256],
        };
        assert_eq!(effective_ramp(None, Some(&client), 256), client);
    }

    #[test]
    fn a_client_ramp_from_another_lut_is_resampled_too() {
        // The client set 1024 entries and the output came back on a
        // 256-entry CRTC, or the entry was made for a different output: the
        // table has to be sampled rather than handed over truncated.
        let client = Ramp {
            red: (0..1024).map(|i| (i * 64) as u16).collect(),
            green: (0..1024).map(|i| (i * 64) as u16).collect(),
            blue: (0..1024).map(|i| (i * 64) as u16).collect(),
        };
        let ramp = effective_ramp(None, Some(&client), 256);
        assert_eq!(ramp.red.len(), 256);
        assert_eq!(ramp.red[0], 0);
        assert_eq!(ramp.red[255], client.red[1023]);
    }

    #[test]
    fn a_calibration_still_composes_with_a_client_ramp_of_lut_size() {
        let calibration = Ramp {
            red: vec![0, 1000, 2000, 3000],
            green: vec![0, 1000, 2000, 3000],
            blue: vec![0, 1000, 2000, 3000],
        };
        let client = identity(256);
        let ramp = effective_ramp(Some(&calibration), Some(&client), 256);
        assert_eq!(ramp.red.len(), 256);
        assert_eq!(ramp, calibration.compose(&client));
    }

    #[test]
    fn no_ramp_at_all_is_the_identity_at_the_lut_size() {
        assert_eq!(effective_ramp(None, None, 256), identity(256));
    }

    #[test]
    fn non_finite_scale_factor_leaves_the_ramp_untouched() {
        let ramp = identity(16);
        assert_eq!(scaled(&ramp, f64::NAN), ramp);
        assert_eq!(scaled(&ramp, f64::INFINITY), ramp);
        assert_eq!(scaled(&ramp, f64::NEG_INFINITY), ramp);
    }

    #[test]
    fn a_client_that_sends_an_all_zero_ramp_resets_the_output() {
        // An all-zero table is how a client says "put it back": programming
        // it literally is a black screen, so the effective ramp treats it
        // as no client at all and falls back to the identity. With a
        // calibration present, the calibration is what remains.
        let sent = split(&bytes_of(&[0, 0, 0, 0, 0, 0]), 2).expect("should split");
        assert_eq!(effective_ramp(None, Some(&sent), 2), identity(2));

        let calibration = Ramp {
            red: vec![0, 1000],
            green: vec![0, 1000],
            blue: vec![0, 1000],
        };
        assert_eq!(
            effective_ramp(Some(&calibration), Some(&sent), 2),
            calibration
        );
    }

    #[test]
    fn an_all_zero_calibration_is_not_a_calibration() {
        // A profile whose table is all zeroes carries no curve; wearing it
        // would black the output, so it is treated as absent — and it does
        // not flatten a real client ramp composed over it either.
        let calibration = Ramp {
            red: vec![0, 0],
            green: vec![0, 0],
            blue: vec![0, 0],
        };
        assert_eq!(effective_ramp(Some(&calibration), None, 2), identity(2));
        let client = identity(2);
        assert_eq!(effective_ramp(Some(&calibration), Some(&client), 2), client);
    }

    #[test]
    fn a_flat_non_zero_ramp_is_not_a_curve_and_is_not_worn() {
        // A constant ramp passes the all-zero reset check — it is not dark —
        // but programmes a solid colour. It carries no curve in any channel,
        // so it is treated as absent whether it arrives as a calibration or
        // as a client ramp: the output falls back to the identity, and to
        // the other ramp when there is one.
        let flat = Ramp {
            red: vec![40_000; 4],
            green: vec![40_000; 4],
            blue: vec![40_000; 4],
        };
        assert_eq!(effective_ramp(Some(&flat), None, 4), identity(4));
        assert_eq!(effective_ramp(None, Some(&flat), 4), identity(4));
        assert_eq!(effective_ramp(Some(&flat), Some(&flat), 4), identity(4));

        let calibration = Ramp {
            red: vec![0, 1000, 2000, 3000],
            green: vec![0, 1000, 2000, 3000],
            blue: vec![0, 1000, 2000, 3000],
        };
        // A flat client ramp does not flatten the calibration behind it,
        // and a flat calibration does not flatten the client in front.
        assert_eq!(
            effective_ramp(Some(&calibration), Some(&flat), 4),
            calibration
        );
        let client = identity(4);
        assert_eq!(effective_ramp(Some(&flat), Some(&client), 4), client);

        // A single-entry ramp has no pair to differ in: flat by construction.
        let one = Ramp {
            red: vec![777],
            green: vec![777],
            blue: vec![777],
        };
        assert_eq!(effective_ramp(None, Some(&one), 4), identity(4));
    }

    #[test]
    fn a_ramp_that_moves_in_one_channel_is_still_a_curve() {
        // Two channels held level while the third curves is a deliberate
        // tint, not a solid colour. The stricter per-channel span is the
        // vcgt reader's job (`icc::vcgt`); the effective ramp refuses only
        // a ramp with no curve in any channel.
        let tint = Ramp {
            red: vec![1000, 2000, 3000, 4000],
            green: vec![2000; 4],
            blue: vec![2000; 4],
        };
        assert_eq!(effective_ramp(None, Some(&tint), 4), tint);
    }

    #[test]
    fn an_empty_ramp_is_no_ramp_at_all() {
        // No entries in any channel: there is no curve to wear, and sampling
        // through an empty table yields zeroes — a black screen from an
        // empty table. Treated as absent, like the all-zero ramp.
        let empty = Ramp {
            red: vec![],
            green: vec![],
            blue: vec![],
        };
        assert_eq!(effective_ramp(Some(&empty), None, 4), identity(4));
        assert_eq!(effective_ramp(None, Some(&empty), 4), identity(4));
        assert_eq!(effective_ramp(Some(&empty), Some(&empty), 4), identity(4));
    }

    #[test]
    fn a_ramp_with_a_single_live_entry_is_not_a_reset() {
        // The reset check spans every channel: one non-zero entry anywhere
        // means this is a curve (a very dark one), not a reset signal, and
        // a right-sized ramp reaches the hardware untouched.
        let client = Ramp {
            red: vec![0, 0],
            green: vec![0, 0],
            blue: vec![0, 7],
        };
        assert_eq!(effective_ramp(None, Some(&client), 2), client);
    }

    #[test]
    fn a_huge_size_is_refused_rather_than_wrapping_the_length_check() {
        // `size * 3 * 2` overflows for a hostile size; in a release build
        // the wrapped length could match a short buffer, after which the
        // slicing in `split` would panic. The multiplication is checked,
        // and a size that does not fit is simply not a ramp.
        assert!(split(&[], usize::MAX).is_none());
        assert!(split(&bytes_of(&[0, 0, 0, 0, 0, 0]), usize::MAX / 2).is_none());
    }

    #[test]
    fn a_huge_identity_ramp_neither_overflows_nor_wraps() {
        // The top entry is `i * u16::MAX` in the numerator; in u32 that
        // overflows past ~65k entries and wraps the top of the ramp back
        // toward black. Computed in u64 the ramp still runs 0..=MAX.
        let ramp = identity(100_000);
        assert_eq!(ramp.red.len(), 100_000);
        assert_eq!(ramp.red[0], 0);
        assert_eq!(ramp.red[99_999], u16::MAX);
        assert!(ramp.red.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    #[test]
    fn a_one_entry_ramp_splits_into_three_single_entries() {
        let ramp = split(&bytes_of(&[10, 20, 30]), 1).expect("should split");
        assert_eq!(ramp.red, vec![10]);
        assert_eq!(ramp.green, vec![20]);
        assert_eq!(ramp.blue, vec![30]);
    }

    #[test]
    fn a_one_entry_calibration_and_client_compose_without_dividing_by_zero() {
        // `compose` itself — the raw sampling — repeats a one-entry table's
        // single entry rather than dividing by `size - 1`. But `effective`
        // treats a one-entry ramp as flat (no pair of entries to differ in)
        // and drops it as degenerate, below.
        let calibration = Ramp {
            red: vec![12345],
            green: vec![54321],
            blue: vec![999],
        };
        let composed = calibration.compose(&identity(4));
        assert_eq!(composed.red, vec![12345; 4]);
        assert_eq!(composed.green, vec![54321; 4]);

        // Through the effective ramp at a one-entry LUT size, the flat
        // calibration is dropped and the identity — itself one entry there —
        // is what the output wears.
        assert_eq!(
            effective_ramp(Some(&calibration), None, 1).red,
            vec![u16::MAX]
        );
    }

    #[test]
    fn a_zero_sized_output_has_no_ramp_entries() {
        // A zero-length LUT is not a real output (output_gamma_size refuses
        // it), but the ramp maths must not panic on it either: every path
        // yields empty channels.
        assert_eq!(identity(0).red.len(), 0);
        let calibration = identity(4);
        assert_eq!(effective_ramp(Some(&calibration), None, 0).red.len(), 0);
        assert_eq!(effective_ramp(None, Some(&calibration), 0).red.len(), 0);
        assert_eq!(effective_ramp(None, None, 0), identity(0));
    }

    #[test]
    fn channels_of_different_lengths_are_resampled_channel_by_channel() {
        // A ramp whose channels disagree about their length is hostile
        // shape, not a reason to read past any of them: each channel is
        // sampled on its own terms to the output's size, endpoints intact,
        // and a one-entry channel repeats flat.
        let client = Ramp {
            red: vec![0, u16::MAX],
            green: vec![0, 21845, 43690, u16::MAX],
            blue: vec![9999],
        };
        let ramp = effective_ramp(None, Some(&client), 4);
        assert_eq!(ramp.red, vec![0, 21845, 43690, u16::MAX]);
        assert_eq!(ramp.green, vec![0, 21845, 43690, u16::MAX]);
        assert_eq!(ramp.blue, vec![9999; 4]);
    }

    #[test]
    fn a_short_client_ramp_is_resampled_not_truncated_to_its_own_length() {
        // The mirror of the 1024-into-256 case: a two-entry client ramp on
        // a four-entry LUT arrives at one entry per slot with its curve
        // stretched, not handed over short (which the CRTC refuses) nor
        // padded with zeroes (which bends the curve to black).
        let client = Ramp {
            red: vec![1000, 2000],
            green: vec![1000, 2000],
            blue: vec![1000, 2000],
        };
        let ramp = effective_ramp(None, Some(&client), 4);
        assert_eq!(ramp.red, vec![1000, 1333, 1667, 2000]);
    }

    #[test]
    fn scale_factors_outside_zero_to_one_are_clamped() {
        // Brightening past full scale is a no-op rather than a wrap past
        // u16::MAX, and a negative level is darkness clamped at zero, not
        // a saturating cast of a negative product. Half scale rounds, it
        // does not truncate.
        let ramp = identity(2);
        assert_eq!(scaled(&ramp, 2.0), ramp);
        assert_eq!(scaled(&ramp, -1.0).red, vec![0, 0]);
        assert_eq!(scaled(&ramp, 0.5).red, vec![0, 32768]);
    }

    /// The bug this guards needs two plugs of the same connector to reach: a
    /// control keyed by name and reaped only on the client's own destroy held
    /// the name across unplug and replug. The wayland objects cannot be built
    /// in a unit test, so — as the frame-barrier guards do — the wiring is
    /// checked against this source.
    #[test]
    fn a_replugged_head_does_not_keep_a_stale_gamma_control() {
        let source = include_str!("gamma.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        assert!(
            source.contains("controls: HashMap<Output, ZwlrGammaControlV1>"),
            "controls must be keyed by Output identity, not by name"
        );
        assert!(
            source.contains("pub fn output_gone(&mut self, name: &str)"),
            "head removal has to fail and drop the control left behind for the name"
        );
        assert!(
            source.contains("controls.get(&data.output) == Some(control)"),
            "a destroy may only clear the entry it still owns, tested by Output identity"
        );
    }

    /// While the session is locked, gamma control is refused at both
    /// dispatch points, the way output power and output management already
    /// are: a background daemon must not reprogram — or blacken — the lock
    /// screen behind the password prompt. The Wayland objects cannot be
    /// built in a unit test, so — as above — the wiring is checked against
    /// this source, comments stripped so prose quoting the gate cannot
    /// satisfy it. The handler in `handlers/mod.rs` is pinned the same way:
    /// its `session_locked` must answer from the state's lock flag, or the
    /// trait default (`false`) would silently re-open the hole.
    #[test]
    fn a_locked_session_refuses_gamma_control() {
        let source = include_str!("gamma.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let strip = |text: &str| -> String {
            text.lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let body = strip(source);
        assert_eq!(
            body.matches("state.session_locked()").count(),
            2,
            "both gamma dispatch points (get_gamma_control and set_gamma) \
             must ask whether the session is locked"
        );
        assert!(
            body.contains("fn session_locked(&mut self) -> bool"),
            "the handler trait must carry the lock question, with a \
             not-locked default for handlers that cannot be locked"
        );

        let handlers = include_str!("handlers/mod.rs");
        let handlers = handlers.split("#[cfg(test)]").next().unwrap_or(handlers);
        let handlers = strip(handlers);
        let impl_at = handlers
            .find("impl crate::gamma::GammaControlHandler for ViewportState")
            .expect("the gamma handler impl in handlers/mod.rs");
        let impl_body = &handlers[impl_at..];
        assert!(
            impl_body
                .contains("fn session_locked(&mut self) -> bool {\n        self.locked\n    }"),
            "ViewportState's gamma handler must answer from its lock flag"
        );
        assert!(
            !impl_body[..impl_body.find("\n}\n").unwrap_or(impl_body.len())]
                .contains("trusted_native"),
            "the gamma handler's lock answer must not be the trust check \
             restated — a trusted daemon is still refused while locked"
        );
    }
}
