// SPDX-License-Identifier: GPL-3.0-or-later
//
// Control socket discovery, permission checks, and peer authentication.

use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// Which compositor to talk to, when nobody said, and how much that answer
/// can be trusted.
pub(super) enum Discovered {
    /// Named by `$VIEWPORT_SOCKET` or by the Wayland display: the session
    /// itself vouches for the path, which is the same authority that
    /// exported the variable.
    Named(PathBuf),
    /// The newest socket in the runtime directory. "Newest" is only the
    /// mtime on the name, and any same-uid process can bind a
    /// `viewport-*.sock` with a fresh one — so the peer has to prove itself
    /// before the first byte of a message is written to it. See
    /// [`authenticate_peer`].
    Newest(PathBuf),
}

/// Which compositor to talk to, when nobody said.
///
/// `$VIEWPORT_SOCKET` first: a compositor exports it, so anything started from
/// a session is already pointed at that session. Then the name built from the
/// Wayland display, which is what a terminal in the session has. Then the
/// newest socket in the runtime directory, which is what a second TTY has —
/// the same last resort scripts/quit.sh takes, and for the same reason: the
/// session being escaped from is the one that was started last. That last
/// answer alone is chosen by a name anybody can bind, so it comes back as
/// [`Discovered::Newest`] and `run` authenticates the peer behind it before
/// sending anything.
pub(super) fn discover() -> Result<Discovered, String> {
    if let Some(path) = std::env::var_os("VIEWPORT_SOCKET") {
        let path = PathBuf::from(path);
        validate_socket(&path).map_err(|detail| {
            format!(
                "$VIEWPORT_SOCKET is set but unusable ({}): {detail}",
                path.display()
            )
        })?;
        return Ok(Discovered::Named(path));
    }

    // No `/tmp` fallback. `/tmp` is shared, world-writable and walkable, so a
    // name there proves nothing about who made it or what it names — and this
    // process is about to send a control message and read private answers.
    // Without a private runtime directory there is no compositor this can
    // safely reach; the caller can still name one with `--socket`.
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return Err(
            "no compositor found: $VIEWPORT_SOCKET and XDG_RUNTIME_DIR are both unset, \
             and there is no /tmp fallback. Name one with --socket"
                .into(),
        );
    };
    let runtime = PathBuf::from(runtime);

    // Wayland display: $XDG_RUNTIME_DIR/viewport-$WAYLAND_DISPLAY.sock.
    // A display socket that exists but does not validate is not silently
    // skipped for the newest-socket fallback: falling through named a
    // different compositor while the error said nothing valid was found,
    // which hid why the session's own socket was refused. Remember the
    // refusal and keep it for the final error; a merely absent display
    // socket is not a refusal and still falls through.
    let mut display_refusal: Option<String> = None;
    if let Ok(display) = std::env::var("WAYLAND_DISPLAY") {
        let path = runtime.join(format!("viewport-{display}.sock"));
        match validate_socket(&path) {
            Ok(()) => return Ok(Discovered::Named(path)),
            Err(detail)
                if std::fs::symlink_metadata(&path)
                    .is_ok_and(|meta| meta.file_type().is_socket()) =>
            {
                display_refusal = Some(format!("{} unusable: {detail}", path.display()));
            }
            Err(_) => {}
        }
    }

    if let Some(path) = newest_socket(&runtime) {
        return Ok(Discovered::Newest(path));
    }

    Err(match display_refusal {
        Some(refusal) => format!(
            "no compositor found: nothing valid set $VIEWPORT_SOCKET and \
             there is no private 0600 viewport-*.sock in {}; {}. \
             Name one with --socket",
            runtime.display(),
            refusal
        ),
        None => format!(
            "no compositor found: nothing valid set $VIEWPORT_SOCKET and there is no \
             private 0600 viewport-*.sock in {}. Name one with --socket",
            runtime.display()
        ),
    })
}

/// Whether `meta` is a socket owned by this user and closed to everyone else.
///
/// The check is deliberately on `symlink_metadata`, so a symlink is refused
/// whatever it points at — the mode on a link is never the mode a client would
/// actually connect to.
pub(super) fn socket_is_private(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    meta.file_type().is_socket()
        && meta.uid() == unsafe { libc::geteuid() }
        && meta.mode() & 0o777 == 0o600
}

/// Refuse a socket path that is not a private socket of this user.
///
/// The returned error names the failed property without the path; callers
/// compose it into the message their user saw and already have the path.
pub(super) fn validate_socket(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.file_type().is_socket() {
        return Err(if meta.file_type().is_symlink() {
            "not a socket (a symlink)".to_owned()
        } else {
            "not a socket".to_owned()
        });
    }
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(format!("owned by uid {}, not uid {euid}", meta.uid()));
    }
    let mode = meta.mode() & 0o777;
    if mode != 0o600 {
        return Err(format!("mode {mode:04o}, not 0600"));
    }
    Ok(())
}

pub(super) fn newest_socket(runtime: &Path) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(runtime).ok()?.flatten() {
        let path = entry.path();
        // A name this process cannot read is not one of ours; skipping it is
        // not the same as giving up on the directory, which is what the `?`
        // here used to do.
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with("viewport-") || !name.ends_with(".sock") {
            continue;
        }
        // `symlink_metadata`, never `entry.metadata()`: that may follow a
        // symlink, and "newest" must not be a way around the checks in
        // [`validate_socket`].
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !socket_is_private(&meta) {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if best.as_ref().is_none_or(|(newest, _)| modified > *newest) {
            best = Some((modified, path));
        }
    }
    best.map(|(_, path)| path)
}

/// The advice every refusal ends with: the two ways to name the compositor
/// that do not depend on guessing which socket is newest.
const NAMED_ON_PURPOSE: &str =
    "set $VIEWPORT_SOCKET or pass --socket to name the compositor deliberately";

/// Prove the process on the other end of `stream` is this same executable,
/// before the first byte of a message is written to it.
///
/// Discovery's fallback picks the newest socket in the runtime directory, and
/// "newest" is only the mtime on a name any same-uid process can bind with a
/// fresh one — the checks in [`socket_is_private`] keep other users out but
/// say nothing about this one. An impostor sitting there would receive every
/// payload in plaintext, including the `session.unlock` password typed at a
/// prompt, which is why the fallback's answer alone gets this treatment and
/// `$VIEWPORT_SOCKET` — the session's own choice — does not.
///
/// The proof is the compositor's own sender rule run in the other direction:
/// `SO_PEERCRED` names the peer's pid (the kernel's answer, not the peer's
/// claim), and the kernel's `/proc/<pid>/exe` link for that pid must read
/// exactly what `/proc/self/exe` does. The compositor is this same binary by
/// construction — `viewport msg` is a subcommand of it rather than a separate
/// tool precisely so the two are one build — so a genuine peer and this
/// process resolve to the same link, and anything else is refused.
///
/// Every failure is a refusal: no `SO_PEERCRED`, a peer that exited, a
/// `/proc` that will not say. An unreadable peer is not a proved one.
pub(super) fn authenticate_peer(stream: &UnixStream) -> Result<(), String> {
    use std::os::fd::AsRawFd;

    // Through `getsockopt` rather than `UnixStream::peer_cred`, which is
    // still unstable — and this is the same `SO_PEERCRED` the compositor
    // reads its own clients' pids from.
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let known = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut length,
        )
    } == 0;
    if !known || cred.pid <= 0 {
        return Err(unidentified_peer());
    }
    // Defence in depth on top of the same-uid 0600 socket the caller already
    // validated: the peer's effective uid must be this process's. A socket
    // only the owner can connect to should never have another user's process
    // behind it, and a root-owned peer that borrowed the name must not be
    // handed the payload either. The exe proof below still decides.
    let euid = unsafe { libc::geteuid() };
    if cred.uid != euid {
        return Err(format!(
            "refusing to send to it: the process on the other end runs as \
             uid {}, not uid {euid}, so it cannot be proved to be this \
             compositor. {NAMED_ON_PURPOSE}",
            cred.uid
        ));
    }
    peer_is_this_executable(cred.pid)
}

/// The comparison itself: the kernel's `/proc/<pid>/exe` link for the peer
/// must read exactly what `/proc/self/exe` does.
///
/// Split out from [`authenticate_peer`] because a socket pair's `SO_PEERCRED`
/// is captured when the pair is created and can only ever name this process —
/// so the rule is tested against real pids of real helper processes, and the
/// socket round trip has its own test.
pub(super) fn peer_is_this_executable(pid: libc::pid_t) -> Result<(), String> {
    let theirs = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    let mine = std::fs::read_link("/proc/self/exe").ok();
    match (theirs, mine) {
        (Some(theirs), Some(mine)) if theirs == mine => Ok(()),
        // Same path, but the "(deleted)" suffix means the peer is still
        // running an inode this process replaced by upgrading: a different
        // build, not the same one. Fail closed, and say which it is rather
        // than leaving the user to guess why a path that reads identically
        // was refused.
        (Some(theirs), Some(mine))
            if theirs
                .to_string_lossy()
                .strip_suffix(" (deleted)")
                .is_some_and(|live| Path::new(live) == mine.as_path()) =>
        {
            Err(format!(
                "refusing to send to it: the process on the other end is {}, \
                 a deleted binary this process has since replaced, so it is \
                 not this build. {NAMED_ON_PURPOSE}",
                theirs.display()
            ))
        }
        (Some(theirs), _) => Err(format!(
            "refusing to send to it: the process on the other end is {}, not \
             this executable, and the newest socket is only newest by mtime. \
             {NAMED_ON_PURPOSE}",
            theirs.display()
        )),
        _ => Err(unidentified_peer()),
    }
}

/// The refusal for a peer that cannot be identified at all.
fn unidentified_peer() -> String {
    format!(
        "refusing to send to it: the process on the other end could not be \
         identified, so it cannot be proved to be the compositor. \
         {NAMED_ON_PURPOSE}"
    )
}
