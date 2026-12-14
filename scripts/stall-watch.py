#!/usr/bin/env python3
"""Measure whether the compositor's event loop is actually responding.

The session freezes for tens of seconds while the process stays alive. The
first attempt at catching this watched the log for silence, which does not
work: an idle compositor logs nothing either, so "quiet" and "wedged" look
identical and every reading was suspect.

This asks the compositor a question instead. It sends output.query on the
control socket and waits for the output.layout that comes back. That round trip
goes through the same event loop that dispatches input and drives repaints, so
the time it takes is a direct measurement of how long the loop is unavailable —
independent of the log, of whether anyone is typing, and of what the screen is
doing.

When a probe takes longer than the threshold, every thread's backtrace is
captured while the stall is still happening. Several samples through one stall
are worth more than one: the frame they share is the answer.

    ./scripts/stall-watch.py                       # auto-detects the socket
    ./scripts/stall-watch.py --threshold 1.5

Attaching needs CAP_SYS_PTRACE while kernel.yama.ptrace_scope is non-zero, and
it is non-zero by default. It does not need root, and this script never takes
root: the capture runs as the socket's owner in
viewport-stall-capture@<user>.service, a template unit that adds that one
capability to the ambient set and confines everything else
(ProtectSystem=strict, PrivateTmp=yes, NoNewPrivileges=yes). This script starts
that unit and tails what it writes. kernel.yama.ptrace_scope is not touched:
zero would weaken ptrace protection for every process on the host, which is a
larger grant than the one backtrace needs.

    ./scripts/stall-watch.py                 # start the capture, tail it
    ./scripts/stall-watch.py --stop          # stop the capture
    ./scripts/stall-watch.py --direct        # no unit: capture in this process,
                                             # for a host whose ptrace_scope is 0

It writes /var/lib/viewport-stall-capture/<user>/stalls.txt — the unit's
StateDirectory=, owned by that user and nobody else — or --out.
"""
import argparse
import errno
import glob
import json
import os
import pwd
import re
import shutil
import socket
import stat
import subprocess
import sys
import time
from typing import NoReturn

# The one executable the capture is allowed to run. Never searched for: the old
# lookup tried `shutil.which` (which under run0 read root's PATH, found
# nothing, and produced empty captures) and then took the first executable of
# /home/*/.nix-profile/bin/gdb and every gdb in the store. A directory the
# captured user can write to is a gdb they can replace, and that lookup used to
# end in a root process exec'ing it. This path is the system profile, root
# owned, and it is what the module's own gdb resolves to.
GDB = "/run/current-system/sw/bin/gdb"

# Sockets are accepted from the per-user runtime directory and nowhere else.
# /tmp is world-writable, so "the newest /tmp/viewport-*.sock" is a socket any
# local user can create: whoever does it gets to answer the protocol probe, and
# in the old version also chose which home the root-owned capture file landed
# in.
SOCKET_PATH = re.compile(r"^/run/user/(?P<uid>[0-9]+)/viewport-[A-Za-z0-9._-]+\.sock$")

UNIT = "viewport-stall-capture@%s.service"

# The unit's StateDirectory=, minus the per-user leaf. The leaf name is the
# user's, so two people on one host never share a capture file.
STATE_DIR = "/var/lib/viewport-stall-capture"

# The request channel between this launcher and the unit: the launcher writes
# the socket, output path and threshold it validated, and the unit reads them
# back as the same user. It has to live outside /tmp, because the unit has a
# private /tmp, and outside the unit's read-only /home, because
# ProtectHome=read-only makes it a reader only.
REQUEST = "/run/user/%d/viewport-stall-capture.request.json"

CAP_SYS_PTRACE = 19


def die(msg) -> NoReturn:
    sys.stderr.write("stall-watch: %s\n" % msg)
    raise SystemExit(1)


def capabilities():
    """The effective capability set as a bit mask.

    /proc/self/status is the shortest way to it from python; CapEff is a hex
    mask and CAP_SYS_PTRACE is bit 19 of it.
    """
    try:
        with open("/proc/self/status") as fh:
            for line in fh:
                if line.startswith("CapEff:"):
                    return int(line.split()[1], 16)
    except (OSError, ValueError, IndexError):
        pass
    return 0


def can_attach():
    """Whether this process may ptrace a process it does not own."""
    return bool((capabilities() >> CAP_SYS_PTRACE) & 1)


def ptrace_scope():
    try:
        with open("/proc/sys/kernel/yama/ptrace_scope") as fh:
            return int(fh.read().strip())
    except (OSError, ValueError):
        return 0


def find_gdb():
    try:
        st = os.stat(GDB)
    except OSError:
        die("no gdb at %s - the capture only runs the system-wide one; "
            "install gdb in the system profile" % GDB)
    if not stat.S_ISREG(st.st_mode):
        die("%s is not a regular file" % GDB)
    if st.st_uid != 0:
        die("%s is owned by uid %d, not root" % (GDB, st.st_uid))
    real = os.path.realpath(GDB)
    if not real.startswith("/nix/store/"):
        die("%s resolves to %s, which is not a store path" % (GDB, real))
    if not os.access(GDB, os.X_OK):
        die("%s is not executable" % GDB)
    return GDB


def find_socket(uid):
    """The newest control socket in this user's runtime directory."""
    hits = [p for p in glob.glob("/run/user/%d/viewport-*.sock" % uid)
            if not os.path.islink(p)]
    if not hits:
        return None
    hits.sort(key=lambda p: os.path.getmtime(p) if os.path.exists(p) else 0)
    return hits[-1]


def check_socket(path):
    """Return (path, owner uid) for a socket worth talking to, or die.

    Four separate refusals, and each one is a hole that was open before:
    a path outside /run/user/<uid> (a /tmp socket is anybody's to create), a
    runtime directory that is not private, a symlink (which turns a path that
    looks like a socket into a path to anywhere), and a socket whose owner is
    not the user whose directory it is in.
    """
    path = os.path.normpath(os.path.abspath(path))
    match = SOCKET_PATH.match(path)
    if match is None:
        die("refusing %s: control sockets are only accepted from "
            "/run/user/<uid>/viewport-*.sock" % path)
    uid = int(match.group("uid"))
    runtime = "/run/user/%d" % uid
    try:
        rst = os.stat(runtime)
    except OSError as e:
        die("refusing %s: %s" % (path, e))
    if rst.st_uid != uid or rst.st_mode & 0o077:
        die("refusing %s: %s is not a private runtime directory" % (path, runtime))
    try:
        lst = os.lstat(path)
    except OSError as e:
        die("refusing %s: %s" % (path, e))
    if stat.S_ISLNK(lst.st_mode):
        die("refusing %s: it is a symlink" % path)
    st = os.stat(path)
    if not stat.S_ISSOCK(st.st_mode):
        die("refusing %s: not a socket" % path)
    if st.st_uid != uid:
        die("refusing %s: owned by uid %d, not by %s's owner" % (path, st.st_uid, runtime))
    return path, uid


def require_owner(uid):
    """The capture only ever runs as the socket's owner.

    This is where the old version's three bad choices met: a socket from /tmp,
    a gdb from ~/.nix-profile, and a root process writing ~<socket owner>/
    viewport-stalls.txt through a symlink-following open(). Fixing the open and
    keeping root would still leave root parsing gdb output and exec'ing a
    binary under a user's home; dropping root inside the script would clear
    CAP_SYS_PTRACE (setresuid from 0 does that) and the attach would fail. So
    there is no uid to drop from and no ownership to hand over: the unit's
    User=%i is the socket's owner, and a mismatch means somebody started this
    the wrong way.
    """
    if os.geteuid() != uid:
        die("refusing to run as uid %d: the capture runs as the socket's owner "
            "(uid %d), which is the uid the unit's User=%i names and the only "
            "one that can write its StateDirectory=" % (os.geteuid(), uid))


def state_dir(uid):
    """The unit's StateDirectory=, which is the only place a capture may land.

    $STATE_DIRECTORY is what systemd sets inside the unit; the literal is the
    same path outside one. Either way the leaf is the user's own directory,
    0700, created by systemd while root — so a capture cannot be aimed at
    another user's home however the socket was chosen.
    """
    env = os.environ.get("STATE_DIRECTORY")
    if env:
        return env.split(":")[0]
    return os.path.join(STATE_DIR, pwd.getpwuid(uid).pw_name)


def contained(path, root):
    """Whether `path` is inside `root`, after resolving what exists."""
    path = os.path.realpath(path)
    root = os.path.realpath(root)
    return path == root or path.startswith(root + os.sep)


def open_out(path, uid):
    """Open the capture file once and keep the descriptor.

    O_NOFOLLOW|O_CREAT|O_EXCL on the first open, so a symlink planted at the
    path — by the user who owns it, or by anything sharing that home — is
    refused rather than followed, and a file somebody else already created is
    refused rather than adopted. The descriptor is held for the whole run:
    every later capture appends through it, so no path is resolved a second
    time and nothing that changes on disk afterwards matters.
    """
    flags = os.O_WRONLY | os.O_CLOEXEC | os.O_NOFOLLOW
    try:
        fd = os.open(path, flags | os.O_CREAT | os.O_EXCL, 0o600)
    except FileExistsError:
        try:
            fd = os.open(path, flags | os.O_APPEND)
        except OSError as e:
            if e.errno == errno.ELOOP:
                die("refusing output %s: it is a symlink" % path)
            die("cannot open %s: %s" % (path, e.strerror or e))
    except OSError as e:
        if e.errno == errno.ELOOP:
            die("refusing output %s: it is a symlink" % path)
        die("cannot open %s: %s" % (path, e.strerror or e))
    st = os.fstat(fd)
    problem = None
    if not stat.S_ISREG(st.st_mode):
        problem = "not a regular file"
    elif st.st_nlink != 1:
        problem = "it has %d links" % st.st_nlink
    elif st.st_uid != uid:
        problem = ("owned by uid %d, and the capture does not adopt another "
                   "user's file" % st.st_uid)
    elif st.st_mode & 0o077:
        problem = "mode %04o is not private (chmod 600 it)" % (st.st_mode & 0o777)
    if problem is not None:
        os.close(fd)
        die("refusing output %s: %s" % (path, problem))
    return os.fdopen(fd, "w", buffering=1, encoding="utf-8", errors="replace")


def viewport_pid():
    """The running compositor, by what it is rather than what it is called.

    `pgrep -x viewport` is the obvious lookup and it finds nothing on NixOS:
    the installed binary is reached through a wrapper, so the process `comm`
    is `.viewport-wrapp` — truncated to the kernel's 15 characters — and an
    exact-name match never hits. The failure is
    "no viewport process to attach to" at startup, which reads as "the
    compositor is not running" rather than "this script cannot see it", and
    it happens on the machine the stall actually occurs on.

    So: ask what each process is executing. /proc/<pid>/exe is the real
    binary whatever the wrapper is called, and the command line is the
    fallback for the case where the link cannot be read.
    """
    def named(name):
        """`.viewport-wrapped` is this compositor; `viewport-shell` is not."""
        if name.startswith("."):
            name = name[1:]
        if name.endswith("-wrapped"):
            name = name[: -len("-wrapped")]
        return name == "viewport"

    found = []
    for entry in glob.glob("/proc/[0-9]*"):
        pid = int(os.path.basename(entry))
        if pid == os.getpid():
            continue
        names = []
        # Both, not the first that works. On NixOS the exe link resolves to
        # the wrapper's real target and the command line holds the name
        # anyone would recognise, and either one alone misses a case.
        try:
            names.append(os.path.basename(os.readlink(os.path.join(entry, "exe"))))
        except OSError:
            pass
        try:
            with open(os.path.join(entry, "cmdline"), "rb") as fh:
                argv0 = fh.read().split(b"\0")[0].decode(errors="replace")
            if argv0:
                names.append(os.path.basename(argv0))
        except OSError:
            pass
        if any(named(name) for name in names):
            found.append(pid)
    return found[-1] if found else None


def probe(path, timeout):
    """Round-trip one request. Returns seconds, or None if it never answered."""
    started = time.monotonic()
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(timeout)
            s.connect(path)
            # Drain the state the compositor pushes at every new client, so the
            # reply being waited for is the one this asked for.
            deadline = started + timeout
            s.sendall(b'{"type":"output.query"}\n')
            buf = b""
            while time.monotonic() < deadline:
                chunk = s.recv(1 << 16)
                if not chunk:
                    break
                buf += chunk
                if b'"output.layout"' in buf:
                    return time.monotonic() - started
            return None
    except (socket.timeout, TimeoutError):
        return None
    except OSError:
        return None


def say(out, msg):
    """Say something to the terminal and to the capture file.

    The file is what a caller tails, so the reason a capture is not running has
    to be in it: an empty file is indistinguishable from a stall that never
    happened, and that is the failure both earlier versions of this script
    reported as success.
    """
    print(msg, flush=True)
    if out is not None:
        out.write(msg + "\n")
        out.flush()


def fail(out, msg):
    say(out, "error: " + msg)
    die(msg)


def capture(gdb, pid, out, label):
    out.write("=" * 64 + "\n")
    out.write("%s — %s\n" % (label, time.strftime("%T")))
    try:
        with open("/proc/%d/wchan" % pid) as w:
            out.write("wchan: %s\n" % w.read().strip())
    except OSError:
        pass
    out.write("-" * 64 + "\n")
    out.flush()
    try:
        r = subprocess.run(
            [gdb, "-p", str(pid), "-batch",
             "-ex", "set pagination off",
             "-ex", "thread apply all bt 30"],
            capture_output=True, text=True, timeout=40)
        noise = ("[New LWP", "[Thread debugging", "Using host lib",
                 "Reading symbols", "warning: ")
        for line in (r.stdout + r.stderr).splitlines():
            if not line.startswith(noise):
                out.write(line + "\n")
    except subprocess.TimeoutExpired:
        out.write("gdb timed out\n")
    out.write("\n")
    out.flush()


def run_loop(path, out, gdb, threshold):
    """Probe until interrupted, capturing every stall into `out`."""
    pid = viewport_pid()
    if pid is None:
        fail(out, "no viewport process to attach to")
    say(out, "# pid %d" % pid)

    # Prove the attach works before waiting for a stall. Both previous attempts
    # at this looked like they were running and produced nothing: once because
    # ptrace was refused, once because run0 hands over root's PATH and gdb was
    # not on it. Finding that out after the stall has come and gone wastes the
    # only thing worth catching — so a failed attach is written into the file
    # and the exit status says so, rather than leaving an empty file behind.
    check = subprocess.run([gdb, "-p", str(pid), "-batch",
                            "-ex", "info threads"],
                           capture_output=True, text=True, timeout=60)
    if check.returncode != 0 or "Operation not permitted" in check.stderr:
        detail = (check.stderr or check.stdout).strip()[:400].replace("\n", " ")
        fail(out, "gdb cannot attach to pid %d: %s" % (pid, detail))
    say(out, "# attach verified with %s - probing every 0.5s, "
             "stalls >%.1fs" % (gdb, threshold))

    worst = 0.0
    stalls = 0
    n = 0
    while True:
        pid = viewport_pid()
        if pid is None:
            time.sleep(1)
            continue

        # The probe's own timeout has to exceed the threshold, or a long stall
        # is recorded as a failure rather than measured.
        took = probe(path, max(threshold * 4, 10.0))
        n += 1
        if took is None:
            stalls += 1
            print("  no answer within timeout - capturing", flush=True)
            for i in range(3):
                capture(gdb, pid, out, "unresponsive, sample %d" % (i + 1))
                time.sleep(1.5)
        elif took > threshold:
            stalls += 1
            worst = max(worst, took)
            print("  STALL %.2fs - capturing" % took, flush=True)
            capture(gdb, pid, out, "loop blocked %.2fs" % took)
        else:
            worst = max(worst, took)

        if n % 40 == 0:
            print("  %d probes, %d stalls, worst %.2fs" % (n, stalls, worst),
                  flush=True)
        time.sleep(0.5)


def unit_for(uid):
    try:
        name = pwd.getpwuid(uid).pw_name
    except KeyError:
        die("uid %d has no passwd entry" % uid)
    if not re.match(r"^[A-Za-z0-9_][A-Za-z0-9_.-]*$", name):
        die("user name %r cannot name a unit instance" % name)
    return UNIT % name


def escalate(argv):
    """`argv`, prefixed by whatever starts a system unit on this host.

    `run0` is asked only to run `systemctl`; the process that ends up holding
    CAP_SYS_PTRACE is the unit's, started by systemd as the socket's owner, and
    nothing in this Python process ever runs as root. That is the whole point
    of the unit: root is used for one `start`, not for parsing a path.
    """
    if os.geteuid() == 0:
        return argv
    for path in ("/run/current-system/sw/bin/run0", "/run/wrappers/bin/sudo",
                 "/run/current-system/sw/bin/sudo"):
        if os.access(path, os.X_OK):
            return [path] + argv
    for tool in ("run0", "sudo"):
        found = shutil.which(tool)
        if found:
            return [found] + argv
    die("neither run0 nor sudo is available; run: %s" % " ".join(argv))


def run_escalated(argv):
    try:
        return subprocess.run(escalate(argv)).returncode
    except OSError as e:
        die("%s: %s" % (argv[0], e))


def unit_active(unit):
    r = subprocess.run(["systemctl", "is-active", "--quiet", unit],
                       capture_output=True)
    return r.returncode == 0


def write_request(uid, path, out, threshold):
    """Hand the unit the parameters this process just validated.

    Written to the user's runtime directory, which the unit can read (its
    ProtectHome=read-only covers /run/user) but not write, as the same uid —
    so nothing there is a trust boundary between them, and systemd never reads
    this file as root. Atomic replace, so a half-written request cannot be the
    one a starting unit sees.
    """
    req = REQUEST % uid
    tmp = "%s.%d.tmp" % (req, os.getpid())
    try:
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL
                     | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
    except OSError as e:
        die("cannot write %s: %s" % (tmp, e.strerror or e))
    with os.fdopen(fd, "w") as fh:
        json.dump({"socket": path, "out": out, "threshold": threshold}, fh)
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(tmp, req)


def read_request(uid):
    """The launcher's parameters, or {} when there are none."""
    req = REQUEST % uid
    try:
        fd = os.open(req, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
    except FileNotFoundError:
        return {}
    except OSError as e:
        die("refusing %s: %s" % (req, e.strerror or e))
    with os.fdopen(fd, "r") as fh:
        st = os.fstat(fh.fileno())
        if not stat.S_ISREG(st.st_mode) or st.st_uid != uid:
            die("refusing %s: not this user's regular file" % req)
        if st.st_mode & 0o077:
            die("refusing %s: mode %04o is not private"
                % (req, st.st_mode & 0o777))
        raw = fh.read(4096)
    try:
        data = json.loads(raw)
    except ValueError:
        die("refusing %s: not JSON" % req)
    if not isinstance(data, dict):
        die("refusing %s: not an object" % req)
    return data


def clear_request(uid):
    try:
        os.unlink(REQUEST % uid)
    except OSError:
        pass


def tail(path, unit, uid):
    """Print what the capture writes, until interrupted or the unit stops."""
    deadline = time.monotonic() + 15.0
    while not os.path.exists(path):
        if time.monotonic() > deadline:
            die("the capture never wrote %s; check: systemctl status %s"
                % (path, unit))
        if not unit_active(unit) and time.monotonic() > deadline - 12.0:
            die("the capture exited before writing %s; check: systemctl status %s"
                % (path, unit))
        time.sleep(0.2)
    try:
        fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW)
    except OSError as e:
        die("cannot read %s: %s" % (path, e.strerror or e))
    with os.fdopen(fd, "r", encoding="utf-8", errors="replace") as fh:
        quiet = 0
        while True:
            chunk = fh.read()
            if chunk:
                quiet = 0
                sys.stdout.write(chunk)
                sys.stdout.flush()
            else:
                quiet += 1
                if quiet % 4 == 0 and not unit_active(unit):
                    # Everything the capture had to say has been printed;
                    # the unit is gone.
                    return
                time.sleep(0.25)


def request_limit(uid, req):
    """The threshold out of a request file, checked to be a sane number."""
    raw = req.get("threshold", 2.0)
    try:
        value = float(raw)
    except (TypeError, ValueError):
        die("refusing %s: threshold %r is not a number" % (REQUEST % uid, raw))
    if not 0.05 <= value <= 600.0:
        die("refusing threshold %.2fs: it has to be between 0.05 and 600" % value)
    return value


def run_unit(args):
    """The mode the unit's ExecStart= uses: capture as the socket's owner."""
    uid = os.geteuid()
    req = read_request(uid)
    path = args.socket if args.socket is not None else req.get("socket")
    out = args.out if args.out is not None else req.get("out")
    threshold = args.threshold if args.threshold is not None \
        else request_limit(uid, req)
    for name, value in (("socket", path), ("out", out)):
        if value is not None and not isinstance(value, str):
            die("refusing %s in %s: not a string" % (name, REQUEST % uid))
    if not 0.05 <= threshold <= 600.0:
        die("refusing threshold %.2fs: it has to be between 0.05 and 600"
            % threshold)

    path = path or find_socket(uid)
    if path is None:
        die("no viewport control socket in /run/user/%d" % uid)
    path, owner = check_socket(path)
    require_owner(owner)

    root = state_dir(uid)
    out = out or os.path.join(root, "stalls.txt")
    if not contained(out, root):
        die("refusing output %s: the unit only writes inside %s"
            % (out, root))
    sink = open_out(out, owner)
    say(sink, "# viewport stall capture: %s"
              % time.strftime("%Y-%m-%dT%H:%M:%S%z"))
    say(sink, "# socket %s" % path)

    # The acceptance this unit exists for: either a backtrace, or a line that
    # says why not. Never an empty file.
    if not can_attach():
        fail(sink, "no CAP_SYS_PTRACE in the effective set - the unit's "
                   "AmbientCapabilities= did not apply, and this capture would "
                   "produce nothing")

    gdb = find_gdb()
    say(sink, "# gdb %s" % gdb)
    run_loop(path, sink, gdb, threshold)


def run_direct(args):
    """Capture in this process, for a host where no unit is installed.

    Refuses root even here: the capability is what the attach needs, and a
    root process that exec's gdb and writes a file is the thing this script was
    changed to stop being.
    """
    uid = os.geteuid()
    if uid == 0:
        die("refusing to run as root: the capture runs as the socket's owner, "
            "and the one capability it needs comes from "
            "viewport-stall-capture@<user>.service")
    path = args.socket or find_socket(uid)
    if path is None:
        die("no viewport control socket in /run/user/%d" % uid)
    path, owner = check_socket(path)
    require_owner(owner)

    threshold = 2.0 if args.threshold is None else args.threshold
    if not 0.05 <= threshold <= 600.0:
        die("refusing threshold %.2fs: it has to be between 0.05 and 600"
            % threshold)

    home = pwd.getpwuid(uid).pw_dir
    out = args.out or os.path.join(home, "viewport-stalls.txt")
    if not contained(out, home) and not contained(out, state_dir(uid)):
        die("refusing output %s: --direct writes inside %s" % (out, home))
    sink = open_out(out, owner)
    say(sink, "# viewport stall capture (direct): %s"
              % time.strftime("%Y-%m-%dT%H:%M:%S%z"))
    say(sink, "# socket %s" % path)

    if not can_attach() and ptrace_scope() != 0:
        fail(sink, "no CAP_SYS_PTRACE and kernel.yama.ptrace_scope is %d, so "
                   "the attach would be refused. Start the capture unit "
                   "instead: %s"
             % (ptrace_scope(), " ".join(escalate(["systemctl", "start",
                                                   unit_for(uid)]))))

    gdb = find_gdb()
    say(sink, "# gdb %s" % gdb)
    run_loop(path, sink, gdb, threshold)


def run_launcher(args):
    """Validate, start the unit, and tail the file it writes."""
    uid = os.getuid()
    if os.geteuid() == 0:
        die("refusing to run as root: start the unit for the socket's owner "
            "instead - systemctl start viewport-stall-capture@<user>.service")

    path = args.socket or find_socket(uid)
    if path is None:
        die("no viewport control socket in /run/user/%d" % uid)
    path, owner = check_socket(path)
    require_owner(owner)

    threshold = 2.0 if args.threshold is None else args.threshold
    if not 0.05 <= threshold <= 600.0:
        die("refusing threshold %.2fs: it has to be between 0.05 and 600"
            % threshold)

    root = state_dir(owner)
    out = args.out or os.path.join(root, "stalls.txt")
    if not contained(out, root):
        die("refusing output %s: the capture only writes inside %s"
            % (out, root))
    find_gdb()

    unit = unit_for(owner)
    if unit_active(unit):
        say(None, "%s is already capturing; tailing %s" % (unit, out))
    else:
        # A fresh file per run, so a stall from the last one is not read as
        # this one's. Only ever the user's own regular file.
        try:
            st = os.lstat(out)
            if stat.S_ISREG(st.st_mode) and st.st_uid == owner:
                os.unlink(out)
        except FileNotFoundError:
            pass
        except OSError as e:
            die("cannot clear %s: %s" % (out, e.strerror or e))
        write_request(owner, path, out, threshold)
        command = escalate(["systemctl", "start", unit])
        say(None, "starting %s as root for one start: %s"
            % (unit, " ".join(command)))
        code = run_escalated(["systemctl", "start", unit])
        if code != 0:
            clear_request(owner)
            die("could not start %s (exit %d); run systemctl start %s yourself "
                "to see why" % (unit, code, unit))

    say(None, "capture: %s\nstop it with: %s"
        % (out, " ".join(escalate(["systemctl", "stop", unit]))))
    try:
        tail(out, unit, owner)
    except KeyboardInterrupt:
        pass
    finally:
        clear_request(owner)


def main():
    ap = argparse.ArgumentParser(
        description="Capture backtraces from a stalled Viewport event loop.")
    ap.add_argument("--socket", default=None,
                    help="/run/user/<uid>/viewport-*.sock (default: newest)")
    ap.add_argument("--threshold", type=float, default=None,
                    help="seconds of unresponsiveness that counts as a stall")
    ap.add_argument("--out", default=None,
                    help="capture file (default: the unit's state directory)")
    ap.add_argument("--direct", action="store_true",
                    help="capture in this process instead of starting the unit; "
                         "only works where ptrace_scope is 0 or this process "
                         "already holds CAP_SYS_PTRACE")
    ap.add_argument("--stop", action="store_true",
                    help="stop a capture the unit is running")
    ap.add_argument("--inside-unit", action="store_true",
                    help=argparse.SUPPRESS)
    args = ap.parse_args()

    if args.stop:
        uid = os.getuid()
        if os.geteuid() == 0:
            die("refusing to run as root: stop the socket owner's capture "
                "with systemctl stop viewport-stall-capture@<user>.service")
        unit = unit_for(uid)
        if not unit_active(unit):
            die("%s is not running" % unit)
        raise SystemExit(run_escalated(["systemctl", "stop", unit]))
    if args.inside_unit:
        run_unit(args)
    elif args.direct:
        run_direct(args)
    else:
        run_launcher(args)


if __name__ == "__main__":
    main()
