// SPDX-License-Identifier: GPL-3.0-or-later
//
// One compositor harness for every integration test.
//
// Each of these suites needs the same thing: a real compositor, started
// headless so it needs no GPU, no display and no seat, with a control socket
// this process owns and a log it can read back. What they disagree about is
// only the edges — extra flags, extra environment, a directory of their own, a
// line to wait for before the test begins — so those are the parameters and
// everything else lives here.
//
// This file is `common/mod.rs` rather than `common.rs` because cargo compiles
// every top-level file in tests/ as its own test binary, and a harness with no
// #[test] in it would be an empty one. A subdirectory is not a target, so it is
// only ever a module of the suites that say `mod common;`.

// Every suite uses a different part of this, and the parts it does not use are
// still used by its neighbours.
#![allow(dead_code)]

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long a message that is expected to arrive is waited for.
///
/// Long enough that a sanitized build under a loaded CI runner still makes it,
/// short enough that a genuine "it never came" fails inside a test run rather
/// than at the suite timeout. Nothing waits this long when the message turns
/// up — the wait ends on the message, not on the clock.
const PATIENCE: Duration = Duration::from_secs(10);

/// `sockaddr_un.sun_path` is 108 bytes including its terminating NUL.
const SUN_PATH_LEN: usize = 107;

/// Room the compositor's private staging directory takes beside the final
/// control socket name.
///
/// `ipc.rs` binds the listener inside a fresh `.viewport-<pid>-<nanos hex>`
/// sibling and renames it onto the well-known name, so the *staged* path —
/// longer than the advertised one — is what has to fit `sun_path`. A pid is at
/// most 7 digits (2^22) and `subsec_nanos` at most 8 hex digits.
const STAGING_DIR_RESERVE: usize = ".viewport-".len() + 7 + 1 + 8;

/// Room for the longest socket file name anything puts in the runtime
/// directory beside the control socket: Smithay's `wayland-123.lock` is 16
/// bytes, the harness's own fallback stem `c123-123.sock` is 13.
const MAX_SOCKET_NAME_LEN: usize = 16;

/// How long a harness-owned runtime directory may be.
///
/// The compositor stages each socket in a private sibling directory before
/// renaming it, so the runtime directory, that staging directory and a socket
/// file name all have to fit `sun_path` together. Budgeting only for the final
/// name leaves a runtime directory that names its control socket fine and then
/// refuses to start — and the harness waits ten seconds for a socket that will
/// never appear. Smithay's Wayland socket and its `.lock` sit beside the control
/// socket in this directory, which the name budget above also covers.
const MAX_RUNTIME_DIR_LEN: usize = SUN_PATH_LEN - 1 - STAGING_DIR_RESERVE - 1 - MAX_SOCKET_NAME_LEN;

/// A shared, private runtime directory for this test process.
///
/// One per test binary rather than one per compositor: the environment is
/// process-wide, and several suites read `XDG_RUNTIME_DIR` (or spawn a client
/// that does) while other tests in the same binary are running. A single
/// private directory keeps `std::env::set_var` race-free and keeps every
/// Wayland socket inside a 0700 directory this harness owns and removes,
/// instead of leaking `wayland-N` into the user's real `/run/user/$UID`.
struct HarnessRuntime {
    path: PathBuf,
    live: Mutex<usize>,
}

static HARNESS_RUNTIME: OnceLock<HarnessRuntime> = OnceLock::new();
static NEXT_COMPOSITOR: AtomicU64 = AtomicU64::new(1);

/// A short random suffix, so a directory another local user cannot guess or
/// pre-create. Read from `/dev/urandom`; the fallback mixes time and pid and
/// still differs between runs.
fn random_suffix() -> String {
    use std::io::Read as _;
    let mut bytes = [0u8; 4];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if ok {
        return bytes.iter().map(|b| format!("{b:02x}")).collect();
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{:08x}", (nanos ^ u64::from(std::process::id())) as u32)
}

/// Create a private 0700 directory at `path`, or confirm an existing one is a
/// directory and still 0700.
fn create_private_dir(path: &Path) -> bool {
    let made = match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::symlink_metadata(path)
                .map(|meta| meta.file_type().is_dir())
                .unwrap_or(false)
        }
        Err(_) => false,
    };
    if made {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    made
}

/// The short-path helper finding 5 asked for: `TMPDIR` when the resulting
/// path fits comfortably in `sockaddr_un.sun_path`, otherwise `/tmp` with a
/// random suffix. Always 0700.
fn short_private_dir() -> PathBuf {
    let name = format!("vp-rt-{}-{}", std::process::id(), random_suffix());
    if let Some(tmpdir) = std::env::var_os("TMPDIR") {
        let tmpdir = PathBuf::from(tmpdir);
        if !tmpdir.as_os_str().is_empty() {
            let candidate = tmpdir.join(&name);
            if candidate.as_os_str().as_bytes().len() <= MAX_RUNTIME_DIR_LEN
                && create_private_dir(&candidate)
            {
                return candidate;
            }
        }
    }
    let fallback = PathBuf::from("/tmp").join(&name);
    if create_private_dir(&fallback) {
        fallback
    } else {
        panic!(
            "could not create a private runtime directory at {}",
            fallback.display()
        );
    }
}

/// Acquire the process-wide private runtime directory, creating it on first
/// use and exporting it as `XDG_RUNTIME_DIR` for this test process.
///
/// Exported in the process environment rather than only on children so a
/// suite that reads `XDG_RUNTIME_DIR` directly — control_socket.rs, which is
/// outside this card's edit scope — sees the same directory the compositor
/// and its clients do.
fn acquire_harness_runtime() -> PathBuf {
    let runtime = HARNESS_RUNTIME.get_or_init(|| {
        let path = short_private_dir();
        std::env::set_var("XDG_RUNTIME_DIR", &path);
        HarnessRuntime {
            path,
            live: Mutex::new(0),
        }
    });
    let mut live = runtime.live.lock().unwrap_or_else(|e| e.into_inner());
    // A previous compositor may have been the last live one and removed the
    // directory; recreate it under the same path so every test in this
    // process agrees on XDG_RUNTIME_DIR.
    if !runtime.path.is_dir() && !create_private_dir(&runtime.path) {
        panic!(
            "could not recreate the harness runtime directory at {}",
            runtime.path.display()
        );
    }
    *live += 1;
    runtime.path.clone()
}

/// Release one compositor's hold on the process-wide runtime directory,
/// removing it once nothing in this process still needs it.
fn release_harness_runtime(path: &Path) {
    let Some(runtime) = HARNESS_RUNTIME.get() else {
        return;
    };
    if runtime.path != path {
        return;
    }
    let mut live = runtime.live.lock().unwrap_or_else(|e| e.into_inner());
    *live = live.saturating_sub(1);
    if *live == 0 {
        let _ = std::fs::remove_dir_all(&runtime.path);
    }
}

pub struct Compositor {
    pub child: Child,
    pub socket: PathBuf,
    /// Kept because the Wayland display name is only ever announced there.
    pub log: PathBuf,
    /// The private runtime directory this compositor was given.
    runtime: PathBuf,
    /// Whether dropping this compositor should release the harness runtime
    /// directory (it does not when the caller supplied its own).
    owns_runtime: bool,
    /// A directory the harness made for this test and takes away again.
    directory: Option<PathBuf>,
}

impl Drop for Compositor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_file(&self.log);
        if let Some(directory) = &self.directory {
            let _ = std::fs::remove_dir_all(directory);
        }
        if self.owns_runtime {
            release_harness_runtime(&self.runtime);
        }
    }
}

impl Compositor {
    /// A headless compositor with nothing but a socket.
    pub fn start(tag: &str) -> Self {
        Self::builder(tag).start()
    }

    /// The same, with whatever extra arguments the test is about.
    pub fn start_with_args(tag: &str, args: &[&str]) -> Self {
        Self::builder(tag).args(args).start()
    }

    /// For the tests that need more than a tag: extra environment, a
    /// directory of their own, a startup line to wait for.
    pub fn builder(tag: &str) -> Builder {
        Builder {
            prefix: "viewport-test",
            tag: tag.to_owned(),
            args: Vec::new(),
            env: Vec::new(),
            directory: None,
            awaited: None,
            trusted: true,
            no_shell: false,
        }
    }

    /// The directory this compositor was given, for the tests that write into
    /// what the compositor is watching.
    pub fn directory(&self) -> &Path {
        self.directory
            .as_deref()
            .expect("this compositor was not given a directory")
    }

    /// The private runtime directory this compositor was started with.
    ///
    /// Clients connect to `<runtime_dir>/<wayland_display>`; using this
    /// rather than reading the process environment keeps every test pointed
    /// at the directory the compositor actually owns.
    pub fn runtime_dir(&self) -> &Path {
        &self.runtime
    }

    fn wait_for_socket(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.socket.exists() && UnixStream::connect(&self.socket).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // The compositor's output went to a log file in its private runtime
        // directory, and that directory is removed when `Compositor` drops, so
        // a bare panic here discards the only evidence of why startup failed.
        let log = self.log();
        let lines: Vec<&str> = log.lines().collect();
        let tail = if lines.len() > 100 {
            lines[lines.len() - 100..].join("\n")
        } else {
            lines.join("\n")
        };
        panic!(
            "the compositor never created {} (log: {})\n--- compositor log tail ---\n{}\n--- end compositor log tail ---",
            self.socket.display(),
            self.log.display(),
            tail
        );
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Wait for a line in the log, and say whether it turned up.
    pub fn saw(&self, needle: &str, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Ok(log) = std::fs::read_to_string(&self.log) {
                if log.contains(needle) {
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// Wait for a line in the log, and say how long it took.
    ///
    /// The same watching as `saw`, polled more finely and answering with the
    /// delay: the shell-watch suite asserts on how prompt a reload was, and a
    /// 50ms poll cannot tell a debounce of 200ms from one of 400.
    pub fn wait_for(&self, needle: &str, patience: Duration) -> Option<Duration> {
        let started = Instant::now();
        while started.elapsed() < patience {
            if let Ok(log) = std::fs::read_to_string(&self.log) {
                if log.contains(needle) {
                    return Some(started.elapsed());
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    /// The Wayland display this compositor created, from its own log.
    ///
    /// Waits for it: the line is written during startup and a client pointed
    /// at a display that does not exist yet fails for a reason that has
    /// nothing to do with what is being tested.
    ///
    /// `WAYLAND_DISPLAY=<name>`, which is the same thing the shell scripts in
    /// tests/ grep for and the same shape the C build prints — one contract
    /// for both suites rather than two. Matching a bare word starting with
    /// `wayland-` would also hit Smithay's own `Created new socket
    /// name=Some("wayland-2")`, which is a different line that happens to
    /// agree.
    pub fn wayland_display(&self) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(log) = std::fs::read_to_string(&self.log) {
                if let Some(name) = log
                    .split_whitespace()
                    .find_map(|word| word.strip_prefix("WAYLAND_DISPLAY="))
                {
                    return Some(
                        name.trim_end_matches(|c: char| !c.is_alphanumeric())
                            .to_owned(),
                    );
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    pub fn connect(&self) -> Client {
        let stream = UnixStream::connect(&self.socket).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Client {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
        }
    }
}

pub struct Builder {
    prefix: &'static str,
    tag: String,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    directory: Option<PathBuf>,
    awaited: Option<(String, Duration)>,
    trusted: bool,
    no_shell: bool,
}

impl Builder {
    /// The leading part of the socket, log and directory names.
    ///
    /// Suites that run at the same time must not collide, and the pid alone
    /// does not separate them: cargo runs one process per test binary, so two
    /// suites using the same tag would be two compositors on one socket.
    pub fn prefix(mut self, prefix: &'static str) -> Self {
        self.prefix = prefix;
        self
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    pub fn args<S: AsRef<OsStr>>(mut self, args: impl IntoIterator<Item = S>) -> Self {
        self.args
            .extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        self
    }

    /// For the settings that only arrive as environment.
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env
            .push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    /// Start it without `VIEWPORT_IPC_TRUST_EXE`, so every connection this
    /// harness makes is an untrusted same-uid client.
    ///
    /// The compositor classifies by executable, and the harness is normally
    /// named the extra trusted one so a test can act for the shell's page. A
    /// test of the refusal and filtering paths needs the opposite — and the
    /// difference has to be the compositor's own decision at accept, not a
    /// message asking for different treatment.
    pub fn untrusted(mut self) -> Self {
        self.trusted = false;
        self
    }

    /// Start without a shell process, whatever this machine has lying around.
    ///
    /// The compositor starts its shell unasked (`headless::init` →
    /// `start_shell_process`), and the shell binary is another crate's: found
    /// beside the compositor in `target/`, or on `PATH`. Whether that binary
    /// exists is a fact about the machine and its build history, not about
    /// this crate — `cargo test -p viewport` does not build it — so a test
    /// whose premise is "nothing answers `view.added`" (the layout watchdog)
    /// passes on a clean tree and fails wherever a stale shell binary sits
    /// next to the test compositor, with the shell answering first and the
    /// watchdog correctly standing down. `VIEWPORT_SHELL_BIN` naming a path
    /// that does not exist makes the lookup fail, and the compositor runs
    /// windows-only, which is the premise stated rather than hoped for.
    pub fn no_shell(mut self) -> Self {
        self.no_shell = true;
        self
    }

    /// A directory this compositor is to be given, and that goes when it does.
    pub fn owning(mut self, directory: PathBuf) -> Self {
        self.directory = Some(directory);
        self
    }

    /// A line to wait for in the log before handing the compositor over.
    ///
    /// For the suites where startup is not finished when the socket appears —
    /// a test that writes to a directory before the watch on it has been taken
    /// is testing the race, not the watch.
    pub fn awaiting(mut self, needle: &str, patience: Duration) -> Self {
        self.awaited = Some((needle.to_owned(), patience));
        self
    }

    /// The socket path has to stay under `sockaddr_un.sun_path`, so the
    /// harness owns a short 0700 runtime directory (under `TMPDIR` when that
    /// path fits, otherwise `/tmp` with a random suffix) and puts the
    /// control socket and log inside it. The same directory is exported as
    /// `XDG_RUNTIME_DIR` in this process environment, so a test that reads
    /// the variable or spawns a client inheriting it sees where the
    /// compositor actually created its Wayland socket.
    pub fn start(self) -> Compositor {
        let Builder {
            prefix,
            tag,
            args,
            env,
            directory,
            awaited,
            trusted,
            no_shell,
        } = self;

        // A caller that named its own runtime directory keeps it; everything
        // else uses the harness's private one.
        let (runtime, owns_runtime) = match env
            .iter()
            .rev()
            .find(|(key, _)| key == "XDG_RUNTIME_DIR")
            .map(|(_, value)| PathBuf::from(value))
        {
            Some(runtime) => (runtime, false),
            None => (acquire_harness_runtime(), true),
        };
        let seq = NEXT_COMPOSITOR.fetch_add(1, Ordering::Relaxed);
        let label = format!("{prefix}-{tag}");
        // The compositor binds the listener inside a private staging directory
        // beside its final name and renames it onto `runtime/<stem>-<seq>.sock`,
        // so the staged path — not the advertised one — is what must fit
        // `sun_path`. A long tag (colour management's `viewport-color-
        // management-color-management-1`) fits the final path and still leaves
        // the staged path over the limit, which makes the compositor refuse to
        // start before the socket exists.
        let runtime_len = runtime.as_os_str().as_bytes().len();
        let fits = |stem: &str| {
            runtime_len + 1 + STAGING_DIR_RESERVE + 1 + format!("{stem}-{seq}.sock").len()
                <= SUN_PATH_LEN
        };
        let stem = if fits(&label) {
            label
        } else {
            let short = format!("c{seq}");
            assert!(
                fits(&short),
                "runtime directory {} ({runtime_len} bytes) leaves no room for a control \
                 socket inside sun_path's {SUN_PATH_LEN} bytes",
                runtime.display(),
            );
            short
        };
        let socket = runtime.join(format!("{stem}-{seq}.sock"));
        let _ = std::fs::remove_file(&socket);

        let log = runtime.join(format!("{stem}-{seq}.log"));
        let _ = std::fs::remove_file(&log);
        let stderr = std::fs::File::create(&log).expect("could not create the log");

        let mut command = Command::new(env!("CARGO_BIN_EXE_viewport"));
        command
            .args(["--headless", "--socket"])
            .arg(&socket)
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            // Before the caller's own environment, so an explicit
            // `Builder::env("XDG_RUNTIME_DIR", ...)` still wins.
            .env("XDG_RUNTIME_DIR", &runtime);
        for (key, value) in &env {
            command.env(key, value);
        }
        // After the caller's own environment, so `no_shell()` wins over a
        // `VIEWPORT_SHELL_BIN` it also set: the two cannot both be the point
        // of one compositor.
        if no_shell {
            command.env("VIEWPORT_SHELL_BIN", "/nonexistent");
        }
        // The security model treats every raw control-socket peer as an
        // untrusted same-UID process. This harness *is* the compositor's own
        // test build talking to it, so name the test binary explicitly; the
        // compositor honours this variable only in debug builds. See
        // VIEWPORT_IPC_TRUST_EXE in src/ipc.rs. A test of the refusal path
        // opts out through `Builder::untrusted`.
        if trusted {
            if let Ok(exe) = std::env::current_exe() {
                command.env("VIEWPORT_IPC_TRUST_EXE", exe);
            }
        }
        // Otherwise a config file in the developer's own home decides what
        // these tests see.
        if !env.iter().any(|(key, _)| key == "XDG_CONFIG_HOME") {
            command.env("XDG_CONFIG_HOME", "/nonexistent");
        }

        let child = command.spawn().expect("could not start the compositor");

        let compositor = Compositor {
            child,
            socket,
            log,
            runtime,
            owns_runtime,
            directory,
        };
        compositor.wait_for_socket();
        if let Some((needle, patience)) = awaited {
            compositor
                .wait_for(&needle, patience)
                .unwrap_or_else(|| panic!("the compositor never said {needle:?}"));
        }
        compositor
    }
}

pub struct Client {
    pub writer: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Client {
    pub fn send(&mut self, message: &str) {
        self.writer.write_all(message.as_bytes()).unwrap();
        self.writer.write_all(b"\n").unwrap();
        self.writer.flush().unwrap();
    }

    /// Read messages until one has this `type`.
    pub fn wait_for(&mut self, kind: &str) -> serde_json::Value {
        for _ in 0..64 {
            let mut line = String::new();
            let n = self.reader.read_line(&mut line).expect("read");
            assert_ne!(n, 0, "the compositor closed the connection");
            let value: serde_json::Value =
                serde_json::from_str(line.trim()).expect("compositor sent invalid JSON");
            if value["type"] == kind {
                return value;
            }
        }
        panic!("never saw a {kind} message");
    }

    /// Everything readable within a moment, as lines.
    ///
    /// Time-bounded rather than counted: the point of most of these
    /// assertions is that a particular message never arrives, and there is no
    /// count that says "and nothing else".
    pub fn drain_lines(&mut self, within: Duration) -> Vec<String> {
        self.read_lines(within, |_| false)
    }

    /// Read until `enough` accepts a line, or `within` passes.
    ///
    /// Everything read is handed back either way, including the line that
    /// stopped it.
    fn read_lines(
        &mut self,
        within: Duration,
        mut enough: impl FnMut(&str) -> bool,
    ) -> Vec<String> {
        let deadline = Instant::now() + within;
        let mut lines = Vec::new();
        self.writer
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        while Instant::now() < deadline {
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let line = line.trim_end().to_owned();
                    let stop = enough(&line);
                    lines.push(line);
                    if stop {
                        break;
                    }
                }
                Err(_) => continue,
            }
        }
        lines
    }

    /// Throw away everything readable right now.
    fn discard_pending(&mut self) {
        self.writer
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        loop {
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(n) if n > 0 => continue,
                _ => break,
            }
        }
    }

    /// The first message of this `type`, waiting as long as it takes up to
    /// [`PATIENCE`].
    ///
    /// A message that is expected to arrive is waited for rather than looked
    /// for in a fixed window: on a fast machine this returns the moment it
    /// lands, and under a sanitizer — where every reply costs ten times as
    /// much — it still returns. A fixed window has to be one or the other, and
    /// the wallpaper suite has flaked on exactly that.
    pub fn expect(&mut self, kind: &str) -> serde_json::Value {
        let lines = self.read_lines(PATIENCE, |line| {
            serde_json::from_str::<serde_json::Value>(line)
                .map(|value| value["type"] == kind)
                .unwrap_or(false)
        });
        lines
            .iter()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|message| message["type"] == kind)
            .unwrap_or_else(|| panic!("no {kind} message arrived within {PATIENCE:?}"))
    }

    /// Everything read along the way to the first message of this `type`,
    /// including that message — up to [`PATIENCE`].
    ///
    /// `expect` throws the road away to keep its assertions short; an
    /// ordering or a count needs it kept. Panics when the message that would
    /// have stopped it never came.
    pub fn until(&mut self, kind: &str) -> Vec<serde_json::Value> {
        let lines = self.read_lines(PATIENCE, |line| {
            serde_json::from_str::<serde_json::Value>(line)
                .map(|value| value["type"] == kind)
                .unwrap_or(false)
        });
        let messages: Vec<serde_json::Value> = lines
            .iter()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        assert!(
            messages.iter().any(|message| message["type"] == kind),
            "no {kind} message arrived within {PATIENCE:?}"
        );
        messages
    }

    /// The same, as parsed JSON, dropping anything that is not.
    pub fn drain(&mut self, within: Duration) -> Vec<serde_json::Value> {
        self.drain_lines(within)
            .iter()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// Ask for the config and hand back the one that comes past.
    ///
    /// `view.query` is the request a shell makes when it loads, and its reply
    /// starts with the config — so this is the same answer the desktop itself
    /// would be given.
    pub fn config(&mut self) -> serde_json::Value {
        // Anything already queued is a config from *before* this question —
        // the compositor pushes one whenever the config changes — and taking
        // that one would answer with the state the test just moved away from.
        self.discard_pending();
        self.send(r#"{"type":"view.query"}"#);
        self.expect("config")
    }
}
