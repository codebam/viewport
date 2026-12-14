// SPDX-License-Identifier: GPL-3.0-or-later
//
// The control socket. Ports the UNIX socket transport at src/ipc.c:1599.
//
// A newline-delimited JSON socket at $XDG_RUNTIME_DIR/viewport-<display>.sock,
// named after the Wayland display rather than the pid: both are unique per
// session, but only one is discoverable by a script that already has
// WAYLAND_DISPLAY.

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::rc::Rc;

use anyhow::{Context, Result};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction, RegistrationToken};

use viewport_ipc::{Event, ParseError, Request};

use crate::framing::{Framed, Framer};
use crate::state::ViewportState;

/// A `UnixStream` that can be both owned by a calloop source and written to
/// from the compositor state.
///
/// The source needs the fd to poll and the broadcast path needs the stream to
/// write to, and calloop's `Generic` takes ownership of what it polls.
struct Shared(Rc<UnixStream>);

impl AsFd for Shared {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// How much unsent event text one client may be owed before it is suspected of
/// not reading at all.
///
/// The mirror of `framing::MAX_PENDING`, which bounds what a client may send
/// us: a connection that reads nothing while `subscribe` pours events at it
/// otherwise grows the compositor's heap without limit, because a write that
/// comes back `WouldBlock` leaves everything behind and nothing ever takes it.
/// A megabyte is hundreds of events — far more than a reader that is merely
/// slow falls behind by.
const MAX_BACKLOG: usize = 1 << 20;

/// How long a client may sit above [`MAX_BACKLOG`] taking none of it.
///
/// Size alone was the test here, and it was the wrong one: a backlog says how
/// much a client has been sent, not whether it is reading. One event can be
/// over the line by itself — a tray item's 512-pixel icon was 1.4MB of data
/// URL — and the shell, which reads everything it is sent within a frame, was
/// dropped for a message it had not been given a chance to take yet. The
/// desktop went with it.
///
/// So what is measured is progress. A reader handed a burst it has to work
/// through drains some of it every pass through the loop and resets this; a
/// reader that has stopped moves nothing, and after five seconds of moving
/// nothing it is gone whatever its socket still says.
const STUCK: std::time::Duration = std::time::Duration::from_secs(5);

/// The backlog no client is given the benefit of the doubt over.
///
/// [`STUCK`] bounds how long the compositor waits, and this bounds what that
/// wait may cost it in the meantime: a client that has genuinely stopped while
/// something floods it with events would otherwise take the compositor's heap
/// with it before its five seconds were up.
const HARD_BACKLOG: usize = 64 << 20;

/// The most control-socket connections that may be registered at once.
///
/// Nothing bounded this before: `ipc_accept` took every connection the kernel
/// had queued, and each one costs a descriptor out of the same `RLIMIT_NOFILE`
/// budget the Wayland clients draw from, a 1 MiB framer the moment it speaks
/// (see [`crate::framing::MAX_PENDING`]) and up to [`HARD_BACKLOG`] of events it
/// has not read. A same-UID process opening the socket in a loop therefore
/// spent the compositor's descriptors — and the descriptor it ran out of was
/// the one `accept(2)` needs for the Wayland socket, so the session stopped
/// taking clients of any kind.
///
/// Sixty-four is far past what a session holds at once: the shell is one
/// connection for the life of the process, a subscribing script is one, and
/// `viewport msg` is one that exits with its reply. At the cap that is 64
/// descriptors and 64 MiB of framers — plus, per client, whatever a
/// connection that was flooded and is reading none of it holds, which
/// [`HARD_BACKLOG`] and [`STUCK`] already bound on their own. Sixty-four is a
/// number the rest of the compositor can work around; the unlimited case was
/// not.
const MAX_CLIENTS: usize = 64;

/// How many messages one read callback dispatches before giving the loop
/// back.
///
/// A client can pipeline megabytes of cheap `reads_only` requests — each one
/// fans a whole config-plus-views broadcast out to every subscriber — and
/// dispatching them back-to-back in one callback pinned the event loop for
/// the whole pipeline: no vblank, no input and no other client was reached,
/// and every innocent subscriber's backlog grew toward [`HARD_BACKLOG`] (at
/// which point they are the ones dropped) while they waited. The budget
/// trades one long turn for many short ones: whatever is framed but
/// undispatched stays in the client's queue, in arrival order, for the next
/// loop iteration.
const MAX_DISPATCH_PER_READ: usize = 32;

struct Client {
    stream: Rc<UnixStream>,
    /// The process on the other end, when the kernel will say.
    ///
    /// What makes a shell's connection recognisable on a socket every client
    /// may open. The shell is spawned by this compositor, so its pid is known
    /// here — and a pid read from `SO_PEERCRED` is the kernel's answer, not the
    /// client's, so nothing can claim to be the desktop by saying so.
    pid: Option<i32>,
    /// The executable on the other end, read from `/proc/<pid>/exe` at accept
    /// time while the pid is fresh.
    ///
    /// Stored rather than re-read on demand: a pid is only meaningful for as
    /// long as the process holds it, and by the time a broadcast asks, the
    /// peer may be gone and the pid recycled. A missing entry — a race, a
    /// process that exited between `SO_PEERCRED` and the read, a hardened
    /// `/proc` — is stored as `None`, which classifies as untrusted.
    exe: Option<PathBuf>,
    /// Whether this connection may receive [`Event::is_private`] events.
    ///
    /// Decided once, at accept, from the pid the kernel reported: a shell
    /// this compositor supervises, or the compositor binary itself. Both are
    /// checks on the process, not on anything the client says — but the
    /// binary half is forgeable by any same-user process that can execute
    /// that path, which is the deliberate convenience that keeps `viewport
    /// msg` working without a token. See docs/ipc.md § Control-socket trust.
    trusted: bool,
    framer: Framer,
    /// Messages already framed but not yet dispatched.
    ///
    /// A read can frame hundreds of messages in one chunk, and the budget in
    /// [`ViewportState::ipc_read`] leaves the rest here, in arrival order,
    /// for the next loop iteration. Never more than one 4 KiB read's worth of
    /// complete messages: the queue is emptied before the framer is fed
    /// again.
    deferred: VecDeque<Vec<u8>>,
    /// What a short write left behind. Nothing else will send it, so the
    /// writable half of the source has to.
    ///
    /// Bounded by [`MAX_BACKLOG`] and [`STUCK`] together: a subscriber that
    /// stops reading is not a reason for the compositor to grow.
    pending: Vec<u8>,
    /// When this client last had a backlog over [`MAX_BACKLOG`] and took none
    /// of it, or `None` while it is keeping up.
    ///
    /// Cleared by any successful write, so the clock measures a reader that is
    /// stuck rather than one that is busy.
    stalled_since: Option<std::time::Instant>,
    token: RegistrationToken,
    /// The write-readiness source, which exists only while `pending` does.
    ///
    /// A connected socket with an empty send buffer is writable at all times,
    /// so a level-triggered source that asks about writability is ready on
    /// every pass through the loop whether or not there is anything to write.
    /// Registering both halves for the life of the connection therefore meant
    /// the compositor never slept while anything was connected: an idle
    /// session went from 15% of a core to 101% the moment a client opened the
    /// socket, with no message sent — and Viewport's own tooling holds exactly
    /// that kind of connection.
    ///
    /// So writability is asked about only when there is something to write.
    /// This is inserted when a write comes up short and removes itself once
    /// the backlog is gone.
    write_token: Option<RegistrationToken>,
    dead: bool,
}

/// The executable behind a kernel-reported pid, if `/proc` will still say.
///
/// `read_link` on `/proc/<pid>/exe` is the kernel's answer about the process
/// that owns the pid, and the returned link is canonicalized so two spellings
/// of the same binary compare equal. Every failure — the process exited in
/// the window between `SO_PEERCRED` and this read, pid reuse is refused
/// permission, a system without procfs — is `None`, and `None` is untrusted.
fn peer_executable(pid: i32) -> Option<PathBuf> {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    std::fs::canonicalize(exe).ok()
}

/// This process's executable, canonicalized the same way a peer's is.
///
/// Read once at startup: every accepted connection is compared against it,
/// and a failure to resolve it just means no client is recognised this way.
fn own_executable() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| std::fs::canonicalize(exe).ok())
}

/// Resolve `VIEWPORT_IPC_TRUST_EXE` for the control socket.
///
/// The build profile is a parameter rather than a `cfg!` read here so the
/// refusal path is executable under `cargo test` (always a debug build)
/// instead of compiled out: "a release build ignores the variable" is a
/// security property, and a `cfg!` branch no test can reach is not evidence
/// of one. [`Ipc::new`] passes `cfg!(debug_assertions)`, so the shipped
/// behaviour is unchanged — a release binary still trusts nothing it was
/// named.
///
/// The refusal is logged when the variable is set, because from outside the
/// process silence is indistinguishable from a debug build that honoured it.
/// scripts/integration.sh's trust-dependent suites read that line and skip
/// (77) against a release build with the reason named, instead of failing at
/// their first privileged request as if the compositor were broken. See
/// docs/ipc.md § Control-socket trust.
fn configured_trust_exe(value: Option<std::ffi::OsString>, debug_build: bool) -> Option<PathBuf> {
    if !debug_build {
        if let Some(path) = value {
            tracing::warn!(
                "VIEWPORT_IPC_TRUST_EXE={}: refused — release builds never trust an \
                 extra executable on the control socket; build a debug binary to use it",
                std::path::Path::new(&path).display()
            );
        }
        return None;
    }
    let value = value?;
    if value.is_empty() {
        return None;
    }
    let path = PathBuf::from(value);
    match std::fs::canonicalize(&path) {
        Ok(path) => Some(path),
        Err(e) => {
            tracing::debug!(
                "VIEWPORT_IPC_TRUST_EXE={}: could not canonicalize: {e}",
                path.display()
            );
            None
        }
    }
}

pub struct Ipc {
    path: PathBuf,
    /// This process's own executable, canonicalized once.
    ///
    /// What a peer's `/proc/<pid>/exe` is compared against to recognise the
    /// compositor's own command-line tooling, which has no token and is
    /// otherwise an ordinary same-user process. The comparison is an
    /// authorization, not an identity: any same-user process that runs this
    /// executable presents the same path. See docs/ipc.md § Control-socket
    /// trust.
    self_exe: Option<PathBuf>,
    /// A debug-build-only extra executable trusted on the control socket.
    ///
    /// `VIEWPORT_IPC_TRUST_EXE`, read once at startup and only honoured while
    /// `debug_assertions` is on. The integration harness starts a real
    /// compositor and talks to it from the test binary, which is a different
    /// executable; without this every test connection would be an untrusted
    /// same-user process and private-event tests could not work. A release
    /// build ignores the variable entirely.
    trust_exe: Option<PathBuf>,
    /// The device and inode the control socket was born with.
    ///
    /// `Drop` only unlinks the well-known name while it still names this
    /// inode. Without it, a compositor quitting after something else replaced
    /// the socket would delete the replacement's socket out from under it.
    socket_identity: Option<(u64, u64)>,
    clients: HashMap<u64, Client>,
    next_client: u64,
    /// For arming a client's write source from the send path, which is
    /// reached from ordinary compositor code and not only from a callback.
    loop_handle: LoopHandle<'static, ViewportState>,
}

/// A fresh 0700 directory beside the socket's final home, for it to be born in.
///
/// Named after the pid and the clock, mkdtemp style, and created
/// fail-if-exists so a directory somebody else planted at a guessed name is
/// an error to retry around rather than a place to bind. The name only has to
/// avoid collisions, not keep secrets — the mode is the boundary.
fn staging_dir(parent: &std::path::Path) -> Result<PathBuf> {
    let mut last = None;
    for _ in 0..8 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = parent.join(format!(".viewport-{}-{nanos:x}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) => last = Some((dir, e)),
        }
    }
    let (dir, e) = last.expect("the loop ran at least once");
    Err(e).with_context(|| format!("creating {}", dir.display()))
}

/// Bind the listener at `staged`, close it to the world there, and move it
/// onto `final_path`.
///
/// Everything between "a socket exists" and "the socket is announced" happens
/// inside the 0700 directory `staged` lives in, which is what makes the order
/// safe: while the node may still be world-accessible, nobody else can walk
/// to it. The rename is what announces it, already 0600 — rename(2) moves the
/// inode with its permissions and replaces whatever sits at the destination,
/// which also covers a stale socket that appeared after the cleanup above.
fn listen_at(staged: &std::path::Path, final_path: &std::path::Path) -> Result<UnixListener> {
    let listener =
        UnixListener::bind(staged).with_context(|| format!("bind {}", staged.display()))?;

    std::fs::set_permissions(staged, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod {}", staged.display()))?;

    std::fs::rename(staged, final_path)
        .with_context(|| format!("rename {} to {}", staged.display(), final_path.display()))?;
    Ok(listener)
}

impl Ipc {
    /// Where it is listening.
    ///
    /// The out-of-process shell is told this outright rather than deriving it:
    /// it is started with `WAYLAND_SOCKET` and so has no `WAYLAND_DISPLAY` to
    /// derive it from.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// `$XDG_RUNTIME_DIR/viewport-<display>.sock`, falling back to `/tmp` and
    /// then to the pid, exactly as `src/ipc.c:1660` does.
    pub fn default_path(display: Option<&str>) -> PathBuf {
        Self::default_path_from(
            std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
            display,
            std::process::id(),
        )
    }

    /// One explicit runtime directory, so empty-environment handling is
    /// testable without changing the process's environment.
    fn default_path_from(
        runtime: Option<&std::ffi::OsStr>,
        display: Option<&str>,
        pid: u32,
    ) -> PathBuf {
        let dir = PathBuf::from(
            runtime
                .filter(|dir| !dir.is_empty())
                .unwrap_or_else(|| std::ffi::OsStr::new("/tmp")),
        );
        match display {
            Some(display) => dir.join(format!("viewport-{display}.sock")),
            None => dir.join(format!("viewport-{pid}.sock")),
        }
    }

    pub fn new(path: PathBuf, loop_handle: &LoopHandle<'static, ViewportState>) -> Result<Self> {
        // sockaddr_un.sun_path is 108 bytes on Linux including the terminator.
        // Checking here rather than letting bind() fail turns "path must be
        // shorter than SUN_LEN" into something that names the path
        // (`src/ipc.c:1693`).
        const SUN_LEN: usize = 107;
        let len = path.as_os_str().as_encoded_bytes().len();
        anyhow::ensure!(
            len <= SUN_LEN,
            "control socket path too long ({len} > {SUN_LEN} bytes): {}",
            path.display()
        );

        // A stale socket from a compositor that did not exit cleanly would
        // otherwise make bind() fail with EADDRINUSE forever.
        let _ = std::fs::remove_file(&path);

        // bind() creates the node world-accessible and a chmod narrows it only
        // afterwards, so binding straight onto the final name leaves a window
        // — however short — in which anyone can connect, and what sits behind
        // this socket includes running `/bin/sh -c` on client text.
        // XDG_RUNTIME_DIR is 0700 and hides the window; the /tmp fallback this
        // keeps for parity with the C build (`src/ipc.c:1660`) is world-walkable
        // and does not.
        //
        // So the listener is born somewhere private instead. A fresh 0700
        // directory is made beside the final path, the socket binds inside it,
        // and it is chmod 0600 while it is still in there — unreachable by
        // anybody else whatever its mode, because nobody else can walk the
        // directory to reach it. Only then is it renamed onto the well-known
        // name. rename(2) moves the inode with its permissions, so the socket
        // clients look for appears already closed to the world: there is no
        // window left to narrow after the fact.
        //
        // The advertised path deliberately stays the well-known
        // `$XDG_RUNTIME_DIR/viewport-<display>.sock` rather than moving inside
        // the private directory. Every client derives that shape
        // independently — msg.rs's discovery, the scripts, the documentation,
        // and the C build this ports — and a per-session directory would have
        // to be taught to all of them for a property, predictability, they
        // depend on. Renaming within the same parent keeps the well-known name
        // exactly as it was and closes the race all the same; being under the
        // same parent also keeps the rename on one filesystem, which is the
        // only way it can work.
        let filename = path
            .file_name()
            .with_context(|| format!("control socket path has no file name: {}", path.display()))?
            .to_owned();
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let staged = staging_dir(&parent)?.join(&filename);
        // The staging path is longer than the final one and has to fit
        // sun_path too, or bind() fails where clients would have been fine.
        let staged_len = staged.as_os_str().as_encoded_bytes().len();
        anyhow::ensure!(
            staged_len <= SUN_LEN,
            "control socket path too long ({staged_len} > {SUN_LEN} bytes): {}",
            staged.display()
        );

        let listener = match listen_at(&staged, &path) {
            Ok(listener) => listener,
            Err(e) => {
                // Nothing at the well-known name was touched: whatever failed
                // failed inside the private directory, which is now litter.
                let _ = std::fs::remove_dir_all(staged.parent().expect("the staging dir"));
                return Err(e);
            }
        };
        // Emptied by the rename, so this takes the directory and nothing else.
        if let Some(dir) = staged.parent() {
            let _ = std::fs::remove_dir(dir);
        }
        listener.set_nonblocking(true)?;

        // Recorded while the inode is certainly ours. `Drop` compares it
        // before unlinking the well-known name, so a compositor that lost a
        // race with a replacement socket does not delete the replacement.
        let socket_identity = std::fs::symlink_metadata(&path)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()));

        loop_handle
            .insert_source(
                Generic::new(listener, Interest::READ, Mode::Level),
                |_, listener, state| {
                    loop {
                        match listener.accept() {
                            Ok((stream, _)) => state.ipc_accept(stream),
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(e) => {
                                tracing::warn!("control socket accept: {e}");
                                break;
                            }
                        }
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| anyhow::anyhow!("insert control socket source: {e}"))?;

        // The sweep that used to live here — retry an owed backlog and reap
        // the clients the write path has killed — now runs from the
        // compositor's own one-second housekeeping tick, which is already
        // there and was doing this at the same period. See `Ipc::housekeep`.

        // For anything that would rather not assemble the path itself.
        unsafe { std::env::set_var("VIEWPORT_SOCKET", &path) };
        tracing::info!("control socket at {}", path.display());

        // Read once, at startup: an executable the integration harness names
        // as trusted. Release builds refuse the variable outright — the
        // trust classification must not acquire an environment-variable
        // escape hatch when it ships.
        let trust_exe = configured_trust_exe(
            std::env::var_os("VIEWPORT_IPC_TRUST_EXE"),
            cfg!(debug_assertions),
        );
        if let Some(path) = &trust_exe {
            tracing::warn!(
                "VIEWPORT_IPC_TRUST_EXE={}: trusting that executable on the control \
                 socket (debug build only)",
                path.display()
            );
        }

        Ok(Self {
            path,
            self_exe: own_executable(),
            trust_exe,
            socket_identity,
            clients: HashMap::new(),
            next_client: 1,
            loop_handle: loop_handle.clone(),
        })
    }

    /// Send to every connected client.
    ///
    /// Public events go to everyone, as they always have: a Viewport client
    /// is not one of several peers, it is the shell drawing the desktop, and
    /// everything it needs to know it needs to know on the channel it already
    /// listens to. Private events ([`Event::is_private`]) are different. The
    /// 0600 socket keeps out other users but not their same-user processes,
    /// and copied text, notification bodies, a saved session and AI account
    /// data are not every process's to see — so those go only to clients this
    /// compositor classified at accept as its supervised shell or the
    /// compositor binary itself.
    ///
    /// The in-process shell does not pass through here at all; see
    /// `ViewportState::notify` for the WebKit delivery that must keep
    /// receiving private events regardless of the socket's clients.
    pub fn broadcast(&mut self, event: &Event) {
        // Nothing to send to. In a WPE session this is the normal state — the
        // shell is in-process, and the delivery that reaches it is
        // `ViewportState::notify`'s post, not this socket — so serialising
        // here would be work done once for nobody. The sweep and writer
        // arming below are both no-ops on an empty map; there is no side
        // effect to preserve ahead of the return.
        if self.clients.is_empty() {
            return;
        }
        let Ok(mut text) = viewport_ipc::to_string(event) else {
            tracing::error!("could not serialise {event:?}");
            return;
        };
        text.push('\n');
        let private = event.is_private();
        // The write path can kill a client — the backlog rules, or a write
        // error — and its own callback never reaps, so anything it killed
        // would sit here holding its fd and both calloop sources until it
        // happened to speak again. Every send is therefore also a sweep.
        self.reap_clients();
        for client in self.clients.values_mut() {
            if private && !client.trusted {
                continue;
            }
            client.send(text.as_bytes());
        }
        self.arm_writers();
    }

    /// The process on the other end of a connection, if the kernel said.
    pub fn client_pid(&self, client_id: u64) -> Option<i32> {
        self.clients.get(&client_id).and_then(|client| client.pid)
    }

    /// The connection a process holds, if it has one.
    pub fn client_for_pid(&self, pid: i32) -> Option<u64> {
        self.clients
            .iter()
            .find(|(_, client)| client.pid == Some(pid))
            .map(|(id, _)| *id)
    }

    /// Every live connection's id, for a trust refresh.
    pub fn client_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.clients.keys().copied()
    }

    /// How many connections the control socket is carrying.
    ///
    /// What [`Self::broadcast`] has to send to, and so what decides whether a
    /// broadcast is worth serialising at all. A connection that has died but
    /// has not been reaped is still one here; the next send or its own read
    /// end takes it away.
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// Mark a connection trusted.
    ///
    /// Only ever called to add a supervised shell that connected in a window
    /// where the shell list was momentarily not yet able to confirm it; it
    /// never removes trust, so a shell that dies cannot demote a connection
    /// whose fd is still in use by something else.
    pub fn mark_trusted(&mut self, client_id: u64) {
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.trusted = true;
        }
    }

    /// Whether a connection arriving now has to be closed instead of taken.
    ///
    /// [`MAX_CLIENTS`] bounds everyone but the shells this compositor spawned
    /// itself: those are the desktop, there are only ever as many as it
    /// started, and a session whose shell cannot get back onto the socket
    /// after a restart is a blank screen. Everyone else — a script, `viewport
    /// msg`, a process that opened the socket in a loop — is refused once the
    /// cap is full rather than allowed to push somebody else out; the clients
    /// already on the socket are the ones that have been doing work.
    fn refuses(&self, supervised: bool) -> bool {
        !supervised && self.clients.len() >= MAX_CLIENTS
    }

    /// Whether an executable read from `/proc` is one this compositor trusts
    /// by path.
    ///
    /// The compositor's own binary, plus — in debug builds only — the
    /// executable named by `VIEWPORT_IPC_TRUST_EXE` for the integration
    /// harness. Trusting by path is forgeable by any same-user process that
    /// can execute that path, which is deliberate for `viewport msg` and
    /// documented as a deferred boundary in docs/ipc.md § Control-socket
    /// trust.
    fn executable_is_trusted(&self, exe: Option<&std::path::Path>) -> bool {
        let Some(exe) = exe else {
            return false;
        };
        self.self_exe.as_deref() == Some(exe) || self.trust_exe.as_deref() == Some(exe)
    }

    /// Whether the peer behind a connection is this compositor binary itself
    /// (or the debug-build integration executable).
    ///
    /// Half of [`ViewportState::client_is_trusted`]; the other half, a shell
    /// this compositor supervises, needs the pid list that lives on
    /// `ViewportState` and so is resolved there. The executable path is an
    /// authorization for the compositor's own tooling, not an identity — any
    /// same-user process that runs the same binary passes it.
    pub fn client_is_same_executable(&self, client_id: u64) -> bool {
        let Some(client) = self.clients.get(&client_id) else {
            return false;
        };
        self.executable_is_trusted(client.exe.as_deref())
    }

    /// Send to everything except the processes named.
    ///
    /// For an event that has a different answer per shell: each of them is sent
    /// its own, and this is what carries the plain one to everyone else. A
    /// script watching the socket is told what the machine is; a page is told
    /// what it covers.
    ///
    /// Private events are skipped for untrusted clients for the same reason
    /// [`Self::broadcast`] does it, and additionally never sent to the named
    /// processes.
    pub fn broadcast_except(&mut self, pids: &[i32], event: &Event) {
        let Ok(mut text) = viewport_ipc::to_string(event) else {
            tracing::error!("could not serialise {event:?}");
            return;
        };
        text.push('\n');
        let private = event.is_private();
        self.reap_clients();
        for client in self.clients.values_mut() {
            if client.pid.is_some_and(|pid| pids.contains(&pid)) {
                continue;
            }
            if private && !client.trusted {
                continue;
            }
            client.send(text.as_bytes());
        }
        self.arm_writers();
    }

    /// Send to one client, for an error that belongs to its sender.
    pub fn send_to(&mut self, client_id: u64, event: &Event) {
        let Ok(mut text) = viewport_ipc::to_string(event) else {
            return;
        };
        text.push('\n');
        self.reap_clients();
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.send(text.as_bytes());
        }
        self.arm_writer(client_id);
    }

    /// Close every connection, before the process that owns them goes away.
    ///
    /// Shutting the sockets down rather than dropping the clients, because a
    /// stream is held by its calloop sources as well as by the map here and a
    /// drop only closes the last handle. `shutdown` acts on the connection
    /// itself, so the peer reads end-of-file whoever else is still holding it.
    ///
    /// What this buys is the order at quit. An out-of-process shell watches
    /// this socket and stops its engine when it closes, so closing it first
    /// and waiting means the engine exits while the Wayland display is still
    /// there. Exiting the other way round is what made a quit noisy: the
    /// display went first, servoshell took its broken-pipe path, and died in
    /// its own exit handlers on the way out.
    pub fn close_all(&mut self) {
        for client in self.clients.values_mut() {
            let _ = client.stream.shutdown(std::net::Shutdown::Both);
            client.dead = true;
        }
    }

    /// Ask about writability for any client a write came up short on.
    ///
    /// The `any` first so the ordinary case — every write completed, which is
    /// nearly all of them — costs a scan and no allocation. Only when one has
    /// a backlog are the ids collected, because [`Self::arm_writer`] mutates
    /// `self.clients` and so cannot run inside the iterator.
    fn arm_writers(&mut self) {
        if !self.clients.values().any(Client::wants_writable) {
            return;
        }
        let ids: Vec<u64> = self
            .clients
            .iter()
            .filter(|(_, client)| client.wants_writable())
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.arm_writer(id);
        }
    }

    fn arm_writer(&mut self, id: u64) {
        // A clone, so the borrow of `self.clients` below does not collide with
        // the loop handle this inserts through.
        let loop_handle = self.loop_handle.clone();
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        if !client.wants_writable() {
            return;
        }

        // A dup of the connection, not the connection itself. calloop registers
        // by raw fd and the read half already holds this one, so a second
        // source over the same fd is EEXIST from epoll every time — which used
        // to mark the client dead, and the client that most often has a
        // backlog is the shell. `try_clone` gives a separate fd onto the same
        // socket, which epoll accepts and which closes with the source.
        let dup = match client.stream.try_clone() {
            Ok(dup) => dup,
            Err(e) => {
                tracing::warn!("could not dup control client {id} for writability: {e}");
                return;
            }
        };
        let source = Generic::new(dup, Interest::WRITE, Mode::Level);
        let token = loop_handle.insert_source(source, move |_, _, state: &mut ViewportState| {
            // Drained, or gone: either way this source has no further job, and
            // leaving it registered would be the busy loop it exists to avoid.
            let mut finished = true;
            if let Some(client) = state.ipc.clients.get_mut(&id) {
                client.flush();
                finished = client.dead || client.pending.is_empty();
                if finished {
                    client.write_token = None;
                }
            }
            // Not reaping here: a dead client is removed by the read half,
            // which sees the same hangup, and removing this source twice —
            // once by returning `Remove` and once through `reap` — is not
            // something calloop forgives.
            Ok(if finished {
                PostAction::Remove
            } else {
                PostAction::Continue
            })
        });

        match token {
            Ok(token) => client.write_token = Some(token),
            Err(e) => {
                // Not fatal to the client. Failing to watch for writability
                // says nothing about the connection, and killing it here is
                // what restarted the desktop on every short write: the shell
                // sees its control socket close and stops its engine. The
                // backlog stays owed, and the housekeeping sweep retries it.
                tracing::warn!("could not watch control client {id} for writability: {e}");
            }
        }
    }

    /// Retry what a short write left behind, for the sweep.
    ///
    /// Every other path here flushes because it has something to send. This
    /// one runs when nothing is happening, so a client owed the tail of a
    /// burst drains within the second whether or not its write source exists.
    fn flush_all(&mut self) {
        if !self
            .clients
            .values()
            .any(|c| !c.dead && !c.pending.is_empty())
        {
            return;
        }
        for client in self.clients.values_mut() {
            if !client.dead {
                client.flush();
            }
        }
        self.arm_writers();
    }

    fn reap(&mut self, loop_handle: &LoopHandle<'static, ViewportState>) {
        let dead: Vec<u64> = self
            .clients
            .iter()
            .filter(|(_, c)| c.dead)
            .map(|(id, _)| *id)
            .collect();
        for id in dead {
            if let Some(client) = self.clients.remove(&id) {
                loop_handle.remove(client.token);
                if let Some(token) = client.write_token {
                    loop_handle.remove(token);
                }
            }
        }
    }

    /// [`Self::reap`] through this `Ipc`'s own handle, for the callers that
    /// are not inside a calloop callback and so have no other handle to name.
    fn reap_clients(&mut self) {
        let loop_handle = self.loop_handle.clone();
        self.reap(&loop_handle);
    }

    /// The slow sweep, run from the compositor's one-second housekeeping tick.
    ///
    /// This was a timer of its own on the same period. It is folded into the
    /// tick that was already running rather than removed, because the
    /// write-readiness fallback depends on it: a backlog with no writer
    /// source — one that could not be inserted — would otherwise sit until
    /// the next send. `flush_all` pushes it and re-arms, and `reap_clients`
    /// takes back a connection the write path killed and that, being silent,
    /// no read callback will ever notice.
    pub fn housekeep(&mut self) {
        self.flush_all();
        self.reap_clients();
    }
}

impl Drop for Ipc {
    fn drop(&mut self) {
        // Only unlink the socket this `Ipc` created. Another compositor may
        // have replaced the well-known name while this one was quitting, and
        // deleting its socket would be a worse goodbye than leaking our own.
        // The fallback when no identity was recorded is the old unconditional
        // unlink, because a missing `metadata` usually means there is nothing
        // there and this process is the only one that could have made one.
        let ours = match self.socket_identity {
            Some(identity) => std::fs::symlink_metadata(&self.path)
                .is_ok_and(|meta| (meta.dev(), meta.ino()) == identity),
            None => true,
        };
        if ours {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Client {
    /// Whether this client has a backlog and nothing watching for the chance
    /// to clear it.
    fn wants_writable(&self) -> bool {
        !self.dead && !self.pending.is_empty() && self.write_token.is_none()
    }

    fn send(&mut self, bytes: &[u8]) {
        if self.dead {
            return;
        }
        self.pending.extend_from_slice(bytes);
        self.flush();

        if self.pending.len() <= MAX_BACKLOG {
            self.stalled_since = None;
            return;
        }
        // Over the line. Same rule as `Framed::Overrun` on the read side — a
        // client that has stopped taking what it asked for is gone — but only
        // once it has had [`STUCK`] to take any of it, because being sent a lot
        // at once is not the same as reading none of it.
        let since = *self
            .stalled_since
            .get_or_insert_with(std::time::Instant::now);
        if self.pending.len() > HARD_BACKLOG || since.elapsed() > STUCK {
            tracing::warn!(
                "control client is {} bytes behind and has taken none of it for {:.1}s; \
                 dropping it",
                self.pending.len(),
                since.elapsed().as_secs_f32()
            );
            self.dead = true;
            self.pending.clear();
        }
    }

    fn flush(&mut self) {
        while !self.pending.is_empty() {
            match (&*self.stream).write(&self.pending) {
                Ok(0) => {
                    self.dead = true;
                    return;
                }
                Ok(n) => {
                    self.pending.drain(..n);
                    // It is reading. Whatever it is still owed, it is not the
                    // connection `STUCK` exists to reap.
                    self.stalled_since = None;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
    }
}

impl ViewportState {
    fn ipc_accept(&mut self, stream: UnixStream) {
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        // A slot is a connection that is still there, not the corpse of one
        // the write path killed and that, being silent, no read callback has
        // noticed yet. Reaping first keeps the cap a count of live clients.
        self.ipc.reap_clients();

        // What the kernel will say about the peer, asked before anything has
        // been decided about the connection: whether it is a shell this
        // compositor spawned is what [`Ipc::refuses`] exempts from the cap.
        //
        // It is also the one client allowed to see private events by pid; a
        // page cannot claim this because the pid comes from `SO_PEERCRED` and
        // the match is against our own children.
        //
        // Through rustix rather than `UnixStream::peer_cred`, which is still
        // unstable — and this is the same `SO_PEERCRED` either way.
        let pid = smithay::reexports::rustix::net::sockopt::socket_peercred(&stream)
            .ok()
            .map(|cred| cred.pid.as_raw_nonzero().get());
        let supervised = pid.is_some_and(|pid| {
            self.shell_clients
                .iter()
                .any(|shell| shell.pid() == Some(pid))
        });

        // Past the cap the connection is closed here, before a framer, a
        // source or a map entry exists to be held: those are exactly what the
        // cap bounds, so admitting it first would pay the cost it exists to
        // refuse.
        if self.ipc.refuses(supervised) {
            // A shell turned away is the desktop failing to come back after a
            // restart, which is worth a line. A stranger reaching a full
            // socket is the cap doing its job, and one line per attempt on a
            // socket anybody may open is itself a way to fill the log.
            if supervised {
                tracing::warn!(
                    "control socket is full ({} clients); refusing the shell",
                    self.ipc.clients.len()
                );
            } else {
                tracing::debug!(
                    "control socket is full ({} clients); refusing a connection",
                    self.ipc.clients.len()
                );
            }
            return;
        }

        let stream = Rc::new(stream);
        let id = self.ipc.next_client;
        self.ipc.next_client += 1;

        // READ only. Writability is asked about separately and only while
        // there is a backlog — see `Client::write_token` for what asking about
        // it unconditionally cost.
        let source = Generic::new(Shared(stream.clone()), Interest::READ, Mode::Level);
        let token = match self
            .loop_handle
            .insert_source(source, move |readiness, shared, state| {
                state.begin_configure_batch();
                if readiness.readable {
                    state.ipc_read(id, &shared.0);
                }
                // Everything that run of messages left owing, before this
                // callback returns.
                //
                // This is what makes the deferral in `view_layout` invisible
                // rather than merely quick. calloop runs its sources one after
                // another and this one has just finished, so no other source —
                // no libinput event, no Wayland client, no vblank — can be
                // reached until it returns. Paying up here means nothing
                // outside this callback can ever observe a stack that is owed a
                // restack, whatever order calloop happens to run the rest in.
                state.settle();
                state.end_configure_batch();
                state.ipc.reap(&state.loop_handle.clone());
                Ok(PostAction::Continue)
            }) {
            Ok(token) => token,
            Err(e) => {
                tracing::warn!("could not register control client: {e}");
                return;
            }
        };

        // The exe is read here and now, while the pid still means something:
        // a race with the peer exiting, a pid the kernel has already recycled,
        // or a `/proc` that cannot be read all leave it `None`, and `None` is
        // an ordinary untrusted client.
        let exe = pid.and_then(peer_executable);
        // The same-binary case is what keeps the documented `viewport msg`
        // tooling working without a token: the compositor's own CLI is a
        // second process of the same executable. It is a path check, so any
        // same-user process able to run that executable passes it too; the
        // supervised-pid half cannot be claimed that way. See docs/ipc.md
        // § Control-socket trust for why this is deferred rather than
        // replaced here.
        let trusted = supervised || self.ipc.executable_is_trusted(exe.as_deref());

        self.ipc.clients.insert(
            id,
            Client {
                stream,
                pid,
                exe,
                trusted,
                framer: Framer::new(),
                deferred: VecDeque::new(),
                pending: Vec::new(),
                stalled_since: None,
                token,
                write_token: None,
                dead: false,
            },
        );

        // A shell has just connected with none of this session's status. The
        // change-driven tick could stay quiet for a whole heartbeat, so send
        // one now; `force_publish` makes the periodic path send it even when
        // nothing the bar draws moved.
        if supervised {
            self.status.force_publish();
            self.status_tick_periodic();
        }
    }

    /// Read and dispatch from one client, up to [`MAX_DISPATCH_PER_READ`]
    /// messages.
    ///
    /// The budget is what keeps one pipelining client from owning the loop:
    /// see the constant. Messages are taken in arrival order — whatever a
    /// read framed and the budget did not reach waits in the client's
    /// `deferred` queue rather than being read past or dropped — and when the
    /// budget runs out with that queue still holding messages, the next loop
    /// iteration is asked for outright: the read source is level-triggered
    /// and would call back while the socket holds more, but the rest may
    /// already be off the socket and only a write would wake it again.
    fn ipc_read(&mut self, id: u64, stream: &UnixStream) {
        let mut chunk = [0u8; 4096];
        let mut dispatched = 0;
        while dispatched < MAX_DISPATCH_PER_READ {
            // What to dispatch next: the queue first, then a fresh read. The
            // borrow ends before dispatch, which needs `self` whole — and
            // handling a message can drop this very client.
            let queued = self
                .ipc
                .clients
                .get_mut(&id)
                .and_then(|client| client.deferred.pop_front());
            let message = match queued {
                Some(message) => message,
                None => {
                    let n = match (&*stream).read(&mut chunk) {
                        Ok(0) => {
                            self.ipc_kill(id);
                            return;
                        }
                        Ok(n) => n,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => {
                            self.ipc_kill(id);
                            return;
                        }
                    };
                    // Only ever fed while the queue is empty, so a big read
                    // defers rather than grows: one chunk's worth of complete
                    // messages is all this can ever hold.
                    let Some(client) = self.ipc.clients.get_mut(&id) else {
                        return;
                    };
                    match client.framer.push(&chunk[..n]) {
                        Framed::Messages(messages) => client.deferred.extend(messages),
                        Framed::Overrun => {
                            tracing::warn!("control client {id} overran the accumulator");
                            self.ipc_kill(id);
                            return;
                        }
                    }
                    continue;
                }
            };
            self.ipc_dispatch(id, &message);
            if !self.ipc.clients.contains_key(&id) {
                return;
            }
            dispatched += 1;
        }
        let owed = self
            .ipc
            .clients
            .get(&id)
            .is_some_and(|client| !client.deferred.is_empty());
        if owed {
            self.loop_handle
                .insert_idle(move |state| state.ipc_resume(id));
        }
    }

    /// Carry on with what a budgeted [`Self::ipc_read`] left queued.
    fn ipc_resume(&mut self, id: u64) {
        let Some(stream) = self
            .ipc
            .clients
            .get(&id)
            .map(|client| client.stream.clone())
        else {
            return;
        };
        self.begin_configure_batch();
        self.ipc_read(id, &stream);
        // The same promise the read source's own callback makes: nothing
        // outside this turn may observe a stack that is owed a restack,
        // whichever turn of the loop the messages were dispatched in.
        self.settle();
        self.end_configure_batch();
        self.ipc.reap(&self.loop_handle.clone());
    }

    fn ipc_kill(&mut self, id: u64) {
        if let Some(client) = self.ipc.clients.get_mut(&id) {
            client.dead = true;
        }
    }

    /// Drain everything the page has posted and act on it.
    ///
    /// Called from the event loop rather than from the callback, because the
    /// callback runs underneath a dispatch that already holds this state.
    #[cfg(feature = "wpe")]
    pub fn drain_shell(&mut self) {
        if self.shells.is_empty() {
            return;
        }

        self.begin_configure_batch();
        // By index, and every page: each engine has a mailbox of its own, so
        // which one a message came from is which one it was taken out of.
        for page in 0..self.shells.len() {
            // Before the messages: a page whose web process has died has
            // nothing further to say, and anything still queued was posted by
            // a document that no longer exists.
            if let Some(reason) = self.shells[page].engine.take_termination() {
                self.restart_shell(page, reason);
            }

            // Taken up front so nothing holds a borrow of `self` across the
            // dispatch, which needs it mutably.
            let messages = match self.shells.get(page) {
                Some(shell) => shell.engine.take_messages(),
                None => Vec::new(),
            };

            // Whose coordinates the page speaks in, said outright: an
            // in-process page has no connection and so no pid to find it by,
            // and deriving the origin from client id 0 found nothing at all —
            // every page's rectangles were taken as layout coordinates, which
            // is the very fault `dispatch_origin` exists to fix.
            let origin = match self.shells.get(page) {
                Some(shell) => shell.region.loc,
                None => continue,
            };

            for message in messages {
                // Client id 0: the shell is not one of the socket clients, and
                // an error it caused goes to the broadcast channel it already
                // listens to rather than to a connection that does not exist.
                self.ipc_dispatch_at(0, origin, message.as_bytes());
            }
        }
        self.settle();
        self.end_configure_batch();

        // A new frame is a reason to draw, and nothing else will ask: the
        // vblank loop stops when there is nothing left to submit, and the
        // nested backend draws only when it is asked to.
        self.needs_render = true;
        self.render_if_needed();
    }

    /// Parse one message and act on it.
    /// Which shell a control-socket client is, if it is one.
    ///
    /// By the pid the kernel reports for the connection, matched against the
    /// processes this compositor started. A client that merely says it is the
    /// desktop cannot be one: it does not choose its own pid.
    pub fn shell_for_client(&self, client_id: u64) -> Option<usize> {
        let pid = self.ipc.client_pid(client_id)?;
        self.shell_clients
            .iter()
            .position(|shell| shell.pid() == Some(pid))
    }

    /// Whether a control-socket client may be handed private data or trusted
    /// with privileged requests.
    ///
    /// The model is three classes, not two:
    ///
    /// * **Client 0** is the in-process page. It has no socket to spoof and
    ///   is as much the compositor as the compositor code that calls this.
    /// * **A supervised shell** is a process this compositor spawned and is
    ///   still tracking, matched by the pid `SO_PEERCRED` reported at accept
    ///   against the children in `shell_clients`. A client cannot choose its
    ///   own pid, so this cannot be claimed by saying so.
    /// * **The compositor binary itself** is the `viewport msg` CLI and any
    ///   other invocation of this executable. At accept, `/proc/<pid>/exe`
    ///   was read and canonicalized and compared to this process's
    ///   canonicalized `std::env::current_exe()`; equality is the check. A
    ///   debug build additionally trusts a path named by
    ///   `VIEWPORT_IPC_TRUST_EXE` at startup, for the integration harness
    ///   only; release builds ignore that variable.
    ///
    /// Anything else — every arbitrary same-UID process that can open the
    /// 0600 socket — is untrusted. Race, a missing `/proc` entry or an
    /// unreadable one leaves the executable unknown and is untrusted too.
    pub fn client_is_trusted(&self, client_id: u64) -> bool {
        client_id == 0
            || self.shell_for_client(client_id).is_some()
            || self.ipc.client_is_same_executable(client_id)
    }

    pub fn ipc_dispatch(&mut self, client_id: u64, bytes: &[u8]) {
        // Whose coordinates these are, for a connection: the shell that holds
        // it, if it is one. Left at zero for everything else — a script driving
        // the socket speaks layout coordinates, because it has no page to speak
        // in.
        let origin = self
            .shell_for_client(client_id)
            .and_then(|at| self.shell_clients.get(at))
            .map(|shell| shell.region.loc)
            .unwrap_or_default();
        self.ipc_dispatch_at(client_id, origin, bytes);
    }

    /// The same, for a sender whose origin is known outright rather than
    /// through its connection — which is every in-process page, none of which
    /// has one.
    fn ipc_dispatch_at(
        &mut self,
        client_id: u64,
        origin: smithay::utils::Point<i32, smithay::utils::Logical>,
        bytes: &[u8],
    ) {
        // The first message the shell sends, once.
        //
        // "The shell did not lay anything out" has two very different causes:
        // the page never ran, or it ran and its layout was wrong. Nothing else
        // in the log distinguishes them.
        if !self.shell_announced {
            self.shell_announced = true;
            tracing::info!("shell is talking to us");
        }

        // Whose coordinates these are.
        //
        // A page lays its windows out in its own document, which starts at
        // (0, 0) however far across the desk the page itself begins — the DOM
        // has no idea it is on the second monitor. So a rectangle from a shell
        // is in that page's coordinates and has to be moved into the layout's
        // before anything is placed by it.
        //
        // What that cost, before this: with a `--url` page on the first screen
        // and the desktop on the second, a terminal opened on the second
        // monitor was drawn a frame there — the shell's own drawing is offset
        // correctly, being part of the page — and the window itself was mapped
        // at the same numbers taken as layout coordinates, which put it on the
        // *first* screen, on top of the page. A border with no window in it,
        // and a window where nothing asked for one.
        //
        // Left at zero for everything else: a script driving the socket speaks
        // layout coordinates, because it has no page to speak in.
        self.dispatch_origin = origin;

        // And whose rejections are theirs: the handler path answers the
        // client that sent the message, exactly as the parse path below
        // does. Zero would broadcast, which is what a compositor-internal
        // apply (a config file, the watchdog) wants and no socket dispatch.
        self.dispatch_client = client_id;

        match viewport_ipc::parse(bytes) {
            Ok(request) => {
                // Parsed first, and printed through `Request`'s own `Debug`:
                // the raw bytes used to go to the log here, before parsing,
                // which wrote a `session.unlock` password or a
                // `network.connect` passphrase out in plaintext. The redacting
                // Debug cannot be bypassed by knowing the wire shape.
                tracing::debug!("from {client_id}: {request:?}");
                self.handle_request(request);
            }
            Err(error) => {
                tracing::debug!("rejected IPC message: {error}");
                self.ipc_reject(client_id, &error);
            }
        }

        // And back to zero, because it describes this dispatch and nothing
        // else. Left set, it was added a second time by anything that applies a
        // layout of its own afterwards: the recovery watchdog's rescue columns
        // are already in layout coordinates, and on a multi-monitor `--url`
        // session they landed a screen's width off the desk.
        self.dispatch_origin = (0, 0).into();
        self.dispatch_client = 0;
    }

    fn ipc_reject(&mut self, client_id: u64, error: &ParseError) {
        let event = error.to_event();
        // An error belongs to its sender. Broadcasting would tell every other
        // client about a mistake it did not make — except for the shell,
        // which has no connection of its own and must hear about its own
        // mistakes on the channel it does listen to.
        if client_id == 0 {
            self.notify(&event);
        } else {
            self.ipc.send_to(client_id, &event);
        }
    }

    /// Act on a parsed message. Split out so tests can drive the compositor
    /// without a socket.
    pub fn handle_request(&mut self, request: Request) {
        crate::apply::apply(self, request);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_runtime_directory_uses_the_tmp_socket_fallback() {
        let empty = std::ffi::OsStr::new("");
        assert_eq!(
            Ipc::default_path_from(Some(empty), None, 42),
            PathBuf::from("/tmp/viewport-42.sock")
        );
        assert_eq!(
            Ipc::default_path_from(None, Some("wayland-1"), 42),
            PathBuf::from("/tmp/viewport-wayland-1.sock")
        );
    }

    /// A scratch directory of this test's own, for the paths below to sit in.
    fn scratch() -> PathBuf {
        // Unix socket paths are capped at 107 bytes. `nix develop` sets TMPDIR
        // to a `nix-shell.*` directory, and the pre-commit hook invokes it from
        // another dev shell; inheriting that nested root leaves too little room
        // for the staging suffix and `viewport-trust.sock`. These tests exercise
        // socket behaviour, not temporary-directory selection, so use a fixed
        // short root rather than an environment variable that can lose the test.
        let dir = PathBuf::from("/tmp").join(format!(
            "v-ipc-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    /// The pre-commit hook runs `nix develop` inside another dev shell. A
    /// scratch path must still leave room for the private staging directory and
    /// the longest socket name under that nested `nix-shell.*` TMPDIR.
    #[test]
    fn a_scratch_socket_name_fits_in_nested_nix_develop_shells() {
        let dir = scratch();
        let staging = staging_dir(&dir).expect("a staging directory");
        let socket = staging.join("viewport-trust.sock");
        let listener = UnixListener::bind(&socket).expect("a scratch socket path fits");
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole point: from the instant the socket exists at the name
    /// clients use, it is already closed to the world. There is no moment at
    /// which a wider mode could be observed, which is what bind-then-chmod
    /// could not say.
    #[test]
    fn a_socket_arrives_at_its_name_already_private() {
        let dir = scratch();
        let staging = staging_dir(&dir).expect("a staging directory");
        let final_path = dir.join("viewport-test.sock");
        let listener =
            listen_at(&staging.join("viewport-test.sock"), &final_path).expect("a socket");

        let mode = std::fs::metadata(&final_path)
            .expect("the socket at its well-known name")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "the socket was ever connectable");

        drop(listener);
        let _ = std::fs::remove_file(&final_path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The staging directory is owner-only and is not reused: a name that is
    /// taken — by whoever got there first — is an error to retry around, not
    /// a place to bind.
    #[test]
    fn the_staging_directory_is_private_and_fresh() {
        let dir = scratch();
        let first = staging_dir(&dir).expect("a staging directory");
        let mode = std::fs::metadata(&first)
            .expect("the directory")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);

        let second = staging_dir(&dir).expect("another staging directory");
        assert_ne!(first, second);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Why `arm_writer` watches a dup rather than the connection.
    ///
    /// calloop registers by raw fd, so the write half cannot share the fd the
    /// read half is already registered with: epoll answers EEXIST and the
    /// desktop lost its control socket on every short write. A dup is a
    /// different fd onto the same socket, and that is what the loop accepts.
    #[test]
    fn a_second_source_needs_a_second_fd() {
        let event_loop =
            smithay::reexports::calloop::EventLoop::<()>::try_new().expect("an event loop");
        let handle = event_loop.handle();
        let (stream, _peer) = UnixStream::pair().expect("a socket pair");
        let stream = Rc::new(stream);

        handle
            .insert_source(
                Generic::new(Shared(stream.clone()), Interest::READ, Mode::Level),
                |_, _, _| Ok(PostAction::Continue),
            )
            .expect("the read half registers");

        let same_fd = handle.insert_source(
            Generic::new(Shared(stream.clone()), Interest::WRITE, Mode::Level),
            |_, _, _| Ok(PostAction::Continue),
        );
        assert!(same_fd.is_err(), "epoll took the same fd twice");

        let dup = stream.try_clone().expect("a dup of the connection");
        handle
            .insert_source(
                Generic::new(dup, Interest::WRITE, Mode::Level),
                |_, _, _| Ok(PostAction::Continue),
            )
            .expect("the write half registers on its own fd");
    }

    /// The same-executable recognition rests on `/proc/<pid>/exe` resolving
    /// to the path `current_exe` canonicalizes to. This is that contract on
    /// the one pid a test can know: its own.
    #[test]
    fn the_peer_executable_of_this_process_is_this_executable() {
        let me = i32::try_from(std::process::id()).expect("a test pid fits in i32");
        assert_eq!(peer_executable(me), own_executable());
    }

    /// A pid with no process behind it is an untrusted client, not an error:
    /// exit races and pid reuse end here.
    #[test]
    fn a_pid_that_does_not_exist_has_no_executable() {
        assert!(peer_executable(i32::MAX).is_none());
    }

    /// The cap framing refuses past. The tests' own name for it, so the
    /// boundary is stated once.
    const CAP: usize = crate::framing::MAX_PENDING;

    /// A compositor with a control socket and nothing else: no outputs, no
    /// windows, no backend.
    ///
    /// The socket's sources are on this event loop, so `pump` runs the real
    /// accept, read, frame and dispatch path — `ipc_accept`, `ipc_read`,
    /// `Framer::push`, `ipc_dispatch_at` — rather than a re-implementation of
    /// it. That is the point: these tests are about what a hostile client can
    /// do to the server that exists, not to a model of it.
    struct Server {
        event_loop: smithay::reexports::calloop::EventLoop<'static, ViewportState>,
        state: ViewportState,
        socket: PathBuf,
    }

    impl Server {
        fn new(tag: &str) -> Self {
            let mut event_loop = smithay::reexports::calloop::EventLoop::<ViewportState>::try_new()
                .expect("an event loop");
            let display = smithay::reexports::wayland_server::Display::<ViewportState>::new()
                .expect("a wayland display");
            let dir = scratch();
            let socket = dir.join(format!("viewport-{tag}.sock"));
            let state = ViewportState::new(&mut event_loop, display, Some(socket.clone()), false)
                .expect("a compositor state");
            Self {
                event_loop,
                state,
                socket,
            }
        }

        /// One turn of the loop, as the compositor would take it.
        fn pump(&mut self) {
            self.event_loop
                .dispatch(Some(std::time::Duration::from_millis(20)), &mut self.state)
                .expect("the event loop dispatches");
        }

        /// Pump until `done` holds, or fail loudly: a callback that never runs
        /// would otherwise leave the test waiting on a socket that will never
        /// answer it, and a hang says much less than a panic naming the step.
        fn pump_until(&mut self, what: &str, done: impl Fn(&ViewportState) -> bool) {
            for _ in 0..100 {
                if done(&self.state) {
                    return;
                }
                self.pump();
            }
            panic!("{what} did not happen");
        }

        /// Pump until the server has sent `stream` something, and return what.
        ///
        /// A message is dispatched from inside a loop callback, so the reply is
        /// only on the socket after a turn of the loop, never before.
        fn reply(&mut self, stream: &UnixStream) -> Option<serde_json::Value> {
            for _ in 0..20 {
                let replies = replies_of(stream);
                if !replies.is_empty() {
                    assert_eq!(replies.len(), 1, "one message is one reply: {replies:?}");
                    return Some(replies[0].clone());
                }
                self.pump();
            }
            None
        }

        /// The id the next accepted connection will be given.
        fn next_id(&self) -> u64 {
            self.state.ipc.next_client
        }

        /// Open a client connection to the control socket, as a script would.
        fn connect(&self) -> UnixStream {
            let stream =
                UnixStream::connect(&self.socket).expect("the control socket is listening");
            stream
                .set_read_timeout(Some(std::time::Duration::from_millis(500)))
                .expect("a read timeout");
            stream
        }

        /// Connect and wait for the accept to register it.
        fn accepted(&mut self) -> (u64, UnixStream) {
            let id = self.next_id();
            let stream = self.connect();
            self.pump_until("the connection is accepted", |state| {
                state.ipc.clients.contains_key(&id)
            });
            (id, stream)
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.socket);
            if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
                let wayland = PathBuf::from(runtime).join(&self.state.socket_name);
                let _ = std::fs::remove_file(&wayland);
                let _ = std::fs::remove_file(wayland.with_extension("lock"));
            }
            let _ = std::fs::remove_dir_all(scratch());
        }
    }

    /// Everything the server has sent this client, as JSON. A socket the
    /// server has said nothing on is the empty list.
    fn replies_of(stream: &UnixStream) -> Vec<serde_json::Value> {
        let mut text = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match (&*stream).read(&mut buf) {
                Ok(0) => break,
                Ok(n) => text.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                // A read timeout is a quiet socket too: the timeout is this
                // test's clock, not the server's.
                Err(e) if e.kind() == ErrorKind::TimedOut => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => panic!("reading from the control socket: {e}"),
            }
        }
        let text = String::from_utf8(text).expect("the control socket speaks UTF-8");
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{line}: {e}")))
            .collect()
    }

    /// The `(context, message)` of an error event, asserting it is one.
    fn error_event(value: &serde_json::Value) -> (String, String) {
        assert_eq!(value["type"], "error", "not an error event: {value}");
        (
            value["context"].as_str().expect("a context").to_owned(),
            value["message"].as_str().expect("a message").to_owned(),
        )
    }

    /// A frame past the cap is refused before its payload is accumulated.
    ///
    /// The accumulator is the only thing a client can grow the compositor's
    /// heap with, so the refusal has to be decided by the announced length
    /// before the bytes are copied — a check that runs after `extend_from_slice`
    /// would still have paid for the allocation it refuses.
    #[test]
    fn an_oversized_frame_is_refused_before_its_payload_is_taken() {
        // Exactly the cap is still a frame: the refusal starts past it, so a
        // message of the full size is not cut off by one.
        let mut framer = Framer::new();
        assert!(
            matches!(framer.push(&vec![b'x'; CAP]), Framed::Messages(ref m) if m.is_empty()),
            "the cap itself must be accepted"
        );
        assert_eq!(framer.pending(), CAP);

        // The byte past it is not taken, so nothing was allocated for a
        // payload that can never become a message.
        assert_eq!(framer.push(b"x"), Framed::Overrun);
        assert_eq!(framer.pending(), CAP, "the byte past the cap was taken");

        // And a client announcing the whole thing in one chunk never has any
        // of it held either.
        let mut framer = Framer::new();
        assert_eq!(framer.push(&vec![b'x'; CAP + 1]), Framed::Overrun);
        assert_eq!(framer.pending(), 0, "the oversized payload was buffered");
    }

    /// The same boundary through the socket: a client that never ends its
    /// frame is disconnected once it passes the cap, and the listener the
    /// desktop keeps is not the thing that goes away.
    #[test]
    fn a_client_that_never_ends_its_frame_is_disconnected_at_the_cap() {
        let mut server = Server::new("oversize");
        let (id, client) = server.accepted();
        client
            .set_nonblocking(true)
            .expect("the test's own end is nonblocking");

        // Fed in the sizes the server reads and pumped between, because the
        // kernel's buffer is smaller than the cap: writing it all at once
        // would block on a compositor that has not been given a turn yet.
        let chunk = vec![b'x'; 4096];
        let mut written = 0usize;
        let mut refused = false;
        while written <= 2 * CAP {
            if let Ok(n) = (&client).write(&chunk) {
                written += n;
            }
            server.pump();
            if !server.state.ipc.clients.contains_key(&id) {
                refused = true;
                break;
            }
        }

        assert!(
            refused,
            "the compositor kept taking a frame past the cap ({written} bytes)"
        );
        assert!(
            written > CAP,
            "the client was cut off before it reached the cap ({written} bytes)"
        );
        assert!(
            server.state.ipc.clients.is_empty(),
            "the overrunning client is still registered"
        );

        // Closed, not merely forgotten: the socket is gone from under it.
        server.pump();
        assert!(
            (&client).write(b"x").is_err(),
            "the disconnected client still writes to a live connection"
        );

        // And the socket is still listening: the next client is accepted and
        // can speak.
        let (_, replacement) = server.accepted();
        (&replacement)
            .write_all(b"{\"type\":\"view.teleport\"}\n")
            .expect("the replacement writes");
        let reply = server
            .reply(&replacement)
            .expect("the listener still answers");
        assert_eq!(error_event(&reply).0, "view.teleport");
    }

    /// Fill the socket to [`MAX_CLIENTS`], returning the client ends.
    ///
    /// The connections are kept alive by the returned streams: dropping one is
    /// how the tests below free a slot.
    fn fill_to_the_cap(server: &mut Server) -> Vec<UnixStream> {
        let mut held = Vec::with_capacity(MAX_CLIENTS);
        for _ in 0..MAX_CLIENTS {
            let (id, stream) = server.accepted();
            assert!(
                server.state.ipc.clients.contains_key(&id),
                "the socket refused a connection below the cap"
            );
            held.push(stream);
        }
        assert_eq!(server.state.ipc.clients.len(), MAX_CLIENTS);
        held
    }

    /// The socket takes `MAX_CLIENTS` connections and no more.
    ///
    /// Before this, `ipc_accept` took every connection the kernel had queued:
    /// each cost a descriptor out of the budget the Wayland clients need and a
    /// framer that grows to 1 MiB, so a same-UID process opening the socket in
    /// a loop exhausted the compositor's descriptors and the session stopped
    /// accepting anything at all. The connection past the cap is closed
    /// instead, before it has been given either.
    #[test]
    fn the_control_socket_stops_taking_clients_at_the_cap() {
        let mut server = Server::new("cap");
        let mut held = fill_to_the_cap(&mut server);

        // One past the cap: closed at once, not registered, and no id spent on
        // it — the refusal happens before anything is built for the client.
        let next_id = server.next_id();
        let extra = server.connect();
        // The refusal happens inside the accept callback, so the loop has to
        // turn before the close is visible on the peer.
        for _ in 0..4 {
            server.pump();
        }
        let mut buf = [0u8; 1];
        match (&extra).read(&mut buf) {
            Ok(0) => {}
            Ok(n) => panic!("the refused connection was sent {n} bytes"),
            Err(e) => assert!(
                !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
                "the connection past the cap is still open: {e}"
            ),
        }
        assert_eq!(
            server.state.ipc.clients.len(),
            MAX_CLIENTS,
            "the connection past the cap is registered"
        );
        assert_eq!(server.next_id(), next_id, "the refused client spent an id");

        // The clients already there are untouched: the cap costs the newcomer
        // its connection and nobody else anything.
        (&held[0])
            .write_all(b"{\"type\":\"view.teleport\"}\n")
            .expect("an admitted client still writes");
        let reply = server
            .reply(&held[0])
            .expect("an admitted client still gets an answer");
        assert_eq!(error_event(&reply).0, "view.teleport");

        // And a slot is the connection, not the attempt: when one goes the
        // next client is taken in its place. A cap that never released would
        // end the session's socket for good the first time it filled.
        drop(held.pop());
        server.pump_until("the closed client is reaped", |state| {
            state.ipc.clients.len() == MAX_CLIENTS - 1
        });
        let (_, replacement) = server.accepted();
        (&replacement)
            .write_all(b"{\"type\":\"view.teleport\"}\n")
            .expect("the replacement writes");
        let reply = server
            .reply(&replacement)
            .expect("the replacement is answered");
        assert_eq!(error_event(&reply).0, "view.teleport");
        assert_eq!(server.state.ipc.clients.len(), MAX_CLIENTS);
    }

    /// The cap is for strangers; the shell this compositor spawned is the
    /// desktop and is always admitted.
    ///
    /// Without the exemption a process that filled the socket turns every
    /// shell restart into a blank screen that never comes back — and the
    /// exemption cannot be claimed by a stranger, because the pid it rests on
    /// is the kernel's answer, matched against the compositor's own children.
    #[test]
    fn the_cap_refuses_strangers_but_not_a_shell_this_compositor_spawned() {
        let mut server = Server::new("cap-shell");
        let _held = fill_to_the_cap(&mut server);

        assert!(
            server.state.ipc.refuses(false),
            "a stranger was admitted past the cap"
        );
        assert!(
            !server.state.ipc.refuses(true),
            "the shell this compositor spawned was turned away"
        );
    }

    /// Malformed JSON costs the sender an error reply and nothing else: not
    /// its connection, and certainly not the listener every other client
    /// depends on.
    #[test]
    fn malformed_json_is_answered_on_its_own_connection_and_the_listener_survives() {
        let mut server = Server::new("malformed");
        let (id, client) = server.accepted();

        (&client).write_all(b"{ nope\n").expect("the client writes");
        let reply = server.reply(&client).expect("a rejection");
        let (context, message) = error_event(&reply);
        assert_eq!(context, "ipc");
        assert!(
            message.starts_with("malformed IPC message:"),
            "unexpected message: {message}"
        );

        // Rejected, not dropped.
        assert!(
            server.state.ipc.clients.contains_key(&id),
            "a malformed message cost the client its connection"
        );
        assert!(!server.state.ipc.clients[&id].dead);

        // And the connection still works: the next message on it is parsed and
        // answered normally, so the bad one left no state behind.
        (&client)
            .write_all(b"{\"type\":\"view.teleport\"}\n")
            .expect("the same client speaks again");
        let reply = server.reply(&client).expect("a second reply");
        assert_eq!(error_event(&reply).0, "view.teleport");

        // The listener never stopped either: a client that arrives after the
        // garbage is accepted and gets its own answers.
        let (_, second) = server.accepted();
        (&second)
            .write_all(b"{\"type\":\"view.teleport\"}\n")
            .expect("the second client writes");
        let reply = server.reply(&second).expect("the second client's reply");
        assert_eq!(error_event(&reply).0, "view.teleport");
        assert_eq!(server.state.ipc.clients.len(), 2);
    }

    /// Every hostile shape ends in an error event: an unknown variant, a
    /// non-object root, a non-string type, a known type with a bad body, and
    /// nesting deep enough that a recursive parser would run out of stack.
    #[test]
    fn hostile_messages_are_error_replies_rather_than_panics() {
        let mut server = Server::new("hostile");
        let (id, client) = server.accepted();

        let deep = format!(
            "{{\"type\":\"view.focus\",\"x\":{}{}}}",
            "[".repeat(2000),
            "]".repeat(2000)
        );
        let shapes: [(&[u8], &str, &str); 5] = [
            // A variant no build dispatches: an error reply, not a panic and
            // not a silent drop.
            (
                br#"{"type":"view.teleport"}"#,
                "view.teleport",
                "unknown IPC message type 'view.teleport'",
            ),
            (b"[]", "ipc", "JSON root is not an object"),
            (br#"{"type":5}"#, "ipc", "missing or non-string 'type'"),
            (
                br#"{"type":"view.focus","id":"seven"}"#,
                "view.focus",
                "invalid type",
            ),
            (deep.as_bytes(), "ipc", "malformed IPC message"),
        ];

        for (raw, context, message) in shapes {
            (&client)
                .write_all(raw)
                .and_then(|()| (&client).write_all(b"\n"))
                .unwrap_or_else(|e| panic!("writing {}: {e}", String::from_utf8_lossy(raw)));
            let reply = server
                .reply(&client)
                .unwrap_or_else(|| panic!("no reply to {}", String::from_utf8_lossy(raw)));
            let (got_context, got_message) = error_event(&reply);
            assert_eq!(
                got_context,
                context,
                "wrong context for {}: {got_message}",
                String::from_utf8_lossy(raw)
            );
            assert!(
                got_message.contains(message),
                "for {}: {got_message}",
                String::from_utf8_lossy(raw)
            );
        }

        // None of it ended the connection or the server.
        assert!(server.state.ipc.clients.contains_key(&id));
        assert!(!server.state.ipc.clients[&id].dead);
    }

    /// A frame that arrives in pieces is held, per connection, until the rest
    /// of it does — and another client's traffic in between neither completes
    /// it nor flushes it.
    #[test]
    fn a_partial_frame_is_held_until_the_rest_of_it_arrives() {
        let mut server = Server::new("partial");
        let (first_id, first) = server.accepted();
        let (second_id, second) = server.accepted();

        let head: &[u8] = br#"{"type":"view.teleport""#;
        (&first).write_all(head).expect("the head of a frame");
        server.pump();
        server.pump();

        assert!(
            replies_of(&first).is_empty(),
            "a frame was answered before its newline arrived"
        );
        assert_eq!(
            server.state.ipc.clients[&first_id].framer.pending(),
            head.len(),
            "the bytes of the partial frame were not held"
        );

        // A whole message on the other connection is dispatched while the
        // first one is still half-received: the buffer is the connection's,
        // not the server's.
        (&second)
            .write_all(b"{\"type\":\"view.teleport\"}\n")
            .expect("a whole message on the other connection");
        let reply = server.reply(&second).expect("the other client's reply");
        assert_eq!(error_event(&reply).0, "view.teleport");

        assert!(
            replies_of(&first).is_empty(),
            "the other connection's message completed this one's frame"
        );
        assert_eq!(
            server.state.ipc.clients[&first_id].framer.pending(),
            head.len(),
            "the partial frame was disturbed by the other connection"
        );

        // The rest of it, and the two halves are one message: the reply names
        // the type that only exists once both have arrived.
        (&first).write_all(b"}\n").expect("the tail of the frame");
        let reply = server.reply(&first).expect("the assembled frame's reply");
        assert_eq!(error_event(&reply).0, "view.teleport");
        assert_eq!(
            server.state.ipc.clients[&first_id].framer.pending(),
            0,
            "the assembled frame was not consumed"
        );

        // Both connections lived through it.
        assert_eq!(server.state.ipc.clients.len(), 2);
        assert!(server.state.ipc.clients.contains_key(&second_id));
        assert!(!server.state.ipc.clients[&first_id].dead);
    }

    /// The debug-only integration escape hatch: a path named by
    /// `VIEWPORT_IPC_TRUST_EXE` at startup is trusted exactly as the
    /// compositor's own executable is, and is visible to both the accept-time
    /// flag (through [`Ipc::executable_is_trusted`]) and the public
    /// classification path ([`Ipc::client_is_same_executable`]).
    #[test]
    fn a_debug_build_trusts_the_configured_extra_executable() {
        let Some(me) = own_executable() else {
            panic!("the test binary's executable must resolve");
        };

        /// Restores whatever the variable held before, even on a panic.
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(previous) => unsafe {
                        std::env::set_var("VIEWPORT_IPC_TRUST_EXE", previous)
                    },
                    None => unsafe { std::env::remove_var("VIEWPORT_IPC_TRUST_EXE") },
                }
            }
        }

        // SAFETY: the test harness may have other threads; this variable is
        // read by `Ipc::new` only, and no other test in this binary owns it.
        let _restore = Restore(std::env::var_os("VIEWPORT_IPC_TRUST_EXE"));
        unsafe { std::env::set_var("VIEWPORT_IPC_TRUST_EXE", &me) };

        let event_loop = smithay::reexports::calloop::EventLoop::<ViewportState>::try_new()
            .expect("an event loop");
        let dir = scratch();
        let ipc = Ipc::new(dir.join("viewport-trust.sock"), &event_loop.handle())
            .expect("a control socket");
        assert_eq!(ipc.trust_exe.as_deref(), Some(me.as_path()));
        assert!(ipc.executable_is_trusted(Some(me.as_path())));
        drop(ipc);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A release build refuses `VIEWPORT_IPC_TRUST_EXE` even when it names a
    /// real executable, and the same path is honoured by a debug build. This
    /// is the property the integration suites skip on (see
    /// scripts/integration.sh and tests/ipc-trust-release.test.sh), exercised
    /// here rather than only compiled out: a debug test binary would never
    /// reach the release branch otherwise.
    #[test]
    fn a_release_build_refuses_the_configured_extra_executable() {
        let Some(me) = own_executable() else {
            panic!("the test binary's executable must resolve");
        };
        assert_eq!(
            configured_trust_exe(Some(me.clone().into_os_string()), false),
            None,
            "a release build trusted an executable named by the variable"
        );
        assert_eq!(
            configured_trust_exe(Some(me.clone().into_os_string()), true),
            Some(me),
            "a debug build did not trust a real path the caller named"
        );
    }

    /// The variable is trusted only when it names a file that resolves: an
    /// empty value or a path that is not there leaves no client trusted.
    #[test]
    fn an_unresolvable_extra_executable_is_not_trusted() {
        assert_eq!(
            configured_trust_exe(Some(std::ffi::OsString::new()), true),
            None
        );
        assert_eq!(
            configured_trust_exe(Some("/nonexistent/ipc-trust".into()), true),
            None
        );
        assert_eq!(configured_trust_exe(None, true), None);
    }

    /// A read-only query answers the client that asked and nobody else.
    ///
    /// `view.query`, `clipboard.query` and `notification.list` are all
    /// permitted to an untrusted same-user client via `reads_only`; answering
    /// them with `state.notify` let that client broadcast the config, the
    /// window list and the private histories to the shell and every
    /// subscriber on every request. The asker's own connection gets the
    /// public answer; a bystander gets nothing; a private history never
    /// reaches an untrusted asker or a bystander.
    #[test]
    fn a_read_only_query_answers_the_asker_alone() {
        let mut server = Server::new("query-target");
        let (asker_id, asker) = server.accepted();
        let (_bystander_id, bystander) = server.accepted();
        // An ordinary same-user socket client: no trusted executable.
        if let Some(client) = server.state.ipc.clients.get_mut(&asker_id) {
            client.trusted = false;
            client.exe = None;
        }
        assert!(!server.state.client_is_trusted(asker_id));
        let _ = replies_of(&asker);
        let _ = replies_of(&bystander);

        (&asker)
            .write_all(b"{\"type\":\"view.query\"}\n")
            .expect("the asker writes");
        for _ in 0..4 {
            server.pump();
        }
        let answered = replies_of(&asker);
        assert!(
            answered.iter().any(|message| message["type"] == "config"),
            "the asker must be answered on its own connection: {answered:?}"
        );
        let heard = replies_of(&bystander);
        assert!(
            heard.is_empty(),
            "a read-only query broadcast to a bystander: {heard:?}"
        );

        // The private histories are filtered for the untrusted asker and are
        // not broadcast to the bystander either.
        (&asker)
            .write_all(b"{\"type\":\"clipboard.query\"}\n{\"type\":\"notification.list\"}\n")
            .expect("the asker writes private queries");
        for _ in 0..4 {
            server.pump();
        }
        let private = replies_of(&asker);
        assert!(
            private.iter().all(|message| {
                !matches!(
                    message["type"].as_str(),
                    Some("clipboard.history" | "notification.history")
                )
            }),
            "a private history reached an untrusted asker: {private:?}"
        );
        let heard = replies_of(&bystander);
        assert!(
            heard.is_empty(),
            "a private history query broadcast to a bystander: {heard:?}"
        );

        // A trusted connection's query is answered on its own connection and
        // not broadcast to the trusted bystander.
        let (_trusted_id, trusted) = server.accepted();
        assert!(server.state.client_is_trusted(_trusted_id));
        let _ = replies_of(&trusted);
        (&trusted)
            .write_all(b"{\"type\":\"clipboard.query\"}\n")
            .expect("the trusted client writes");
        for _ in 0..4 {
            server.pump();
        }
        let answered = replies_of(&trusted);
        assert!(
            answered
                .iter()
                .any(|message| message["type"] == "clipboard.history"),
            "a trusted asker gets its history: {answered:?}"
        );
        let heard = replies_of(&bystander);
        assert!(
            heard.is_empty(),
            "a trusted query still broadcast to a bystander: {heard:?}"
        );
    }
}
