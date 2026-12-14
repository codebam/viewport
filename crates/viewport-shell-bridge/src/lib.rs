// SPDX-License-Identifier: MIT
//
// The half of an out-of-process shell that is not the engine.
//
// There are two of these now — WebKitGTK and Chromium — and there will be more.
// What differs between them is how a page is loaded and how a message gets into
// and out of it. What does not differ is everything on this side of that: the
// arguments, the control socket, the framing, and the rule about which
// direction may block which thread. So that lives here, once.
//
// Nothing in this crate knows what an engine is. It hands lines up and takes
// lines down. The second shared thing is the frame/origin bookkeeping that
// decides which document those lines may reach (`guard`): the DevTools
// messages that name the main frame and its execution contexts are the same
// CDP JSON whichever engine produced them, so the frame guard and the load
// gate live here once too, with the wiring between them.
//
// The startup every shell repeats is here too (`startup`): the log subscriber,
// the random hex a token or a private directory's name is made of, the
// directory itself, and the extra engine arguments the environment carries.
// The origin check on the page to load is `Options::parse_checked`.

pub mod cdp;
mod guard;
pub mod queue;
mod startup;

pub use guard::{DocumentGuard, FrameGuard, LoadGate};
pub use queue::{EventQueue, DEFAULT_QUEUE_BYTES, DEFAULT_QUEUE_LIMIT};
pub use startup::{
    env_flag, extra_args_env, flag_value, init_tracing, private_dir, random_hex, PrivateDir,
};

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read as _, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use anyhow::{anyhow, Context as _, Result};

/// Everything a shell process needs to be told, and where each of them comes
/// from.
#[derive(Clone, Debug)]
pub struct Options {
    /// The page to load.
    pub url: String,
    /// The compositor's control socket.
    pub socket: PathBuf,
    /// Whether to allow the engine's inspector. For a shell being edited live.
    pub inspector: bool,
}

impl Options {
    /// The command line first, then the environment.
    ///
    /// The compositor sets the environment when it starts the shell itself; the
    /// flags are for running one by hand against a session that is already up,
    /// which is the whole development loop for the shell's own JavaScript.
    pub fn parse(args: &[String]) -> Result<Self> {
        let flag = |name: &str| -> Option<String> {
            let mut it = args.iter();
            while let Some(arg) = it.next() {
                if let Some(rest) = arg.strip_prefix(&format!("{name}=")) {
                    return Some(rest.to_owned());
                }
                if arg == name {
                    return it.next().cloned();
                }
            }
            None
        };

        let url = flag("--url")
            .or_else(|| std::env::var("VIEWPORT_SHELL_URL").ok())
            .ok_or_else(|| {
                anyhow!(
                    "no page to load: pass --url or set VIEWPORT_SHELL_URL. \
                     The compositor sets it when it starts the shell itself"
                )
            })?;

        // The compositor passes the path outright, because a shell started with
        // `WAYLAND_SOCKET` has no `WAYLAND_DISPLAY` to derive it from.
        let socket = match flag("--socket").or_else(|| std::env::var("VIEWPORT_IPC_SOCKET").ok()) {
            Some(path) => PathBuf::from(path),
            None => {
                let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_owned());
                let display = std::env::var("WAYLAND_DISPLAY").map_err(|_| {
                    anyhow!(
                        "no control socket: pass --socket or set VIEWPORT_IPC_SOCKET, \
                         or run under a compositor so WAYLAND_DISPLAY names one"
                    )
                })?;
                PathBuf::from(format!("{dir}/viewport-{display}.sock"))
            }
        };

        Ok(Self {
            url,
            socket,
            inspector: args.iter().any(|arg| arg == "--inspector")
                || matches!(std::env::var("VIEWPORT_SHELL_INSPECTOR"), Ok(value) if value == "1"),
        })
    }

    /// [`Self::parse`], then the origin policy every shell enforces before it
    /// loads anything.
    ///
    /// The compositor refuses a remote shell before starting the shell
    /// process; this is the same policy for a shell started by hand.
    pub fn parse_checked(args: &[String]) -> Result<Self> {
        let options = Self::parse(args)?;
        anyhow::ensure!(
            viewport_ipc::js::shell_url_allowed(&options.url),
            "refusing to load a non-loopback shell from {}; set {}=1 to allow a remote origin",
            options.url,
            viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV
        );
        Ok(options)
    }
}

/// What arrives from the compositor.
pub enum Line {
    /// One event, as JSON, exactly as it came off the socket.
    Event(String),
    /// The compositor closed the socket, which means the session is over.
    Closed,
}

/// The page-to-compositor direction.
///
/// Cloneable and `Send`, because the engine callback that produces messages is
/// not on any particular thread and should not have to care.
#[derive(Clone)]
pub struct Sender(Arc<Outbound>);

/// Page messages waiting for the socket writer.
///
/// This is byte-bounded rather than message-bounded: a layout is a few hundred
/// bytes, but the protocol permits a line close to a megabyte, so a queue of a
/// fixed number of messages is not a useful memory limit.
struct Outbound {
    queue: Mutex<Queued>,
    ready: Condvar,
    socket: UnixStream,
}

#[derive(Default)]
struct Queued {
    messages: VecDeque<String>,
    bytes: usize,
    closed: bool,
}

/// Enough for many frames of ordinary geometry without allowing a wedged
/// compositor to turn the shell process into an unbounded buffer.
const MAX_QUEUED: usize = 4 * 1024 * 1024;

impl Outbound {
    /// Close the write half of the socket for good, and let the writer go.
    ///
    /// Whatever is still queued is dropped rather than left for a socket that
    /// cannot take it, `send` becomes a no-op, and a writer parked on an empty
    /// queue is woken so the thread can exit. Idempotent, and callable from any
    /// thread: the decision is made under the queue lock, so a producer that is
    /// mid-`send` either sees `closed` or has its message dropped here.
    fn close(&self) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.closed {
            return;
        }
        queue.closed = true;
        queue.messages.clear();
        queue.bytes = 0;
        drop(queue);
        let _ = self.socket.shutdown(Shutdown::Write);
        self.ready.notify_all();
    }
}

impl Sender {
    /// Queue one already-serialised message without blocking the engine.
    ///
    /// Overflow closes the write half of the control socket. Dropping an
    /// arbitrary command would leave the page and compositor with different
    /// state; disconnecting instead lets the compositor restart the shell from
    /// a known snapshot.
    pub fn send(&self, json: String) {
        let size = json.len().saturating_add(1);
        let mut queue = self.0.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.closed {
            return;
        }
        if size > MAX_QUEUED || queue.bytes.saturating_add(size) > MAX_QUEUED {
            drop(queue);
            self.0.close();
            tracing::error!(
                "the compositor is not draining shell messages; closing the control socket"
            );
            return;
        }
        queue.bytes += size;
        queue.messages.push_back(json);
        drop(queue);
        self.0.ready.notify_one();
    }

    /// Close the write half of the control socket for good.
    ///
    /// Same end state as the overflow path above, and the writer calls it
    /// itself when a write fails. Exposed because a parked writer thread is
    /// otherwise unreachable from outside `connect`: nothing else can wake it,
    /// so a shell that has decided its session is over cannot make it exit.
    /// After this, `send` is a no-op and the reader is unaffected.
    pub fn close(&self) {
        self.0.close();
    }
}

/// How much message text one `write_all` may carry.
///
/// A bound rather than a target: the batch is whatever was already queued, so
/// this only decides when to stop gathering and let the syscall go. The queue
/// itself has the separate byte bound above.
///
/// 64 KiB is well past what a layout pump produces in a frame — the usual case
/// is eight `view.layout` messages, a few hundred bytes — while still giving
/// another producer a chance to enqueue between large writes.
const MAX_BATCH: usize = 64 * 1024;

/// One message, plus everything already queued behind it, as one write.
///
/// The shell reports the geometry of every window it lays out on every frame
/// (`data/shell/geometry.js`), so a desk with eight windows on it posts eight
/// messages within the same tick. Writing them one at a time was eight syscalls
/// per frame per window-full — around 480 a second at 60fps — for what the
/// socket is perfectly happy to take in one.
///
/// Waiting happens only when the queue is empty. Once the first message is
/// present, the batch takes what is already there and never waits for a
/// straggler; doing so would trade syscalls for input latency.
///
/// The framing on the wire is unchanged — one JSON object per line — because
/// the compositor reads this socket with a line reader (`viewport/src/ipc.rs`)
/// and neither end has any notion of a batch.
fn take_batch(outbound: &Outbound) -> Option<Vec<u8>> {
    let mut queue = outbound.queue.lock().unwrap_or_else(|e| e.into_inner());
    while queue.messages.is_empty() && !queue.closed {
        queue = outbound
            .ready
            .wait(queue)
            .unwrap_or_else(|e| e.into_inner());
    }
    if queue.closed {
        return None;
    }

    let mut buf = Vec::new();
    while buf.len() < MAX_BATCH {
        let Some(line) = queue.messages.pop_front() else {
            break;
        };
        queue.bytes = queue.bytes.saturating_sub(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
    }
    Some(buf)
}

/// The most one compositor line may occupy before the peer is treated as
/// something other than the compositor.
///
/// The compositor drops a client whose unsent backlog passes 64 MiB
/// (`crates/viewport/src/ipc.rs`), so a line larger than that cannot be
/// delivered whole by a healthy one. Bounding the reader's own accumulator
/// here is what keeps a single line — from a compositor that is not healthy,
/// or from whatever else holds the socket — from growing this process without
/// limit. The outbound queue has had a bound since FIXES 50; this is the
/// inbound half.
const MAX_LINE: usize = 64 << 20;

/// What one bounded line read produced.
#[derive(Debug)]
enum ReadLine {
    /// One line, with its terminator removed the way `BufRead::lines` does.
    Line(String),
    /// The peer closed before another line.
    Eof,
    /// The line ran past the cap, or was not UTF-8: stop reading.
    Overrun,
}

/// Read one newline-delimited line without letting it outgrow `max`.
///
/// `max + 1` bytes are read at most, because a newline on the last allowed
/// byte is still a line of `max` bytes; a line longer than that is not one
/// this process is willing to hold. A final partial line at EOF is a line, as
/// it is for `BufRead::lines`.
fn read_compositor_line(reader: &mut impl BufRead, max: usize) -> std::io::Result<ReadLine> {
    let mut bytes = Vec::new();
    let read = reader
        .by_ref()
        .take(max as u64 + 1)
        .read_until(b'\n', &mut bytes)?;
    if read == 0 {
        return Ok(ReadLine::Eof);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    } else if read > max {
        return Ok(ReadLine::Overrun);
    }
    match String::from_utf8(bytes) {
        Ok(line) => Ok(ReadLine::Line(line)),
        // `BufRead::lines` refuses a line that is not UTF-8 the same way.
        Err(_) => Ok(ReadLine::Overrun),
    }
}

/// Connect to the compositor and start both directions.
///
/// `on_line` runs on the reader thread. It is expected to hand the line to
/// whatever loop the engine is running on rather than to act on it — every
/// engine here is single-threaded from the outside.
pub fn connect<F>(path: &Path, mut on_line: F) -> Result<Sender>
where
    F: FnMut(Line) + Send + 'static,
{
    let socket =
        UnixStream::connect(path).with_context(|| format!("connecting to {}", path.display()))?;
    let reader = socket.try_clone().context("duplicating the socket")?;
    let outbound = Arc::new(Outbound {
        queue: Mutex::new(Queued::default()),
        ready: Condvar::new(),
        socket: socket
            .try_clone()
            .context("duplicating the socket for overflow handling")?,
    });

    let writer = outbound.clone();
    std::thread::Builder::new()
        .name("ipc-write".into())
        .spawn(move || {
            let mut socket = socket;
            while let Some(batch) = take_batch(&writer) {
                if let Err(e) = socket.write_all(&batch) {
                    tracing::error!("writing to the compositor: {e}");
                    // Nothing this thread writes can be delivered now. Closing
                    // here is what tells the producers: without it `send` keeps
                    // queueing into a dead socket, and the only thing that
                    // notices is the 4 MiB overflow path — which then blames a
                    // compositor that is not draining rather than a socket that
                    // is gone.
                    writer.close();
                    return;
                }
            }
        })
        .context("starting the socket writer")?;

    // The reader shares the outbound queue with the writer below it, so that
    // it can close the queue when the read side ends — see the end of its
    // loop.
    let reader_outbound = outbound.clone();
    match std::thread::Builder::new()
        .name("ipc-read".into())
        .spawn(move || {
            let mut reader = BufReader::new(reader);
            // `on_line` is the engine's forwarding closure and can panic; a
            // panic that unwound this thread would skip the `Closed` below,
            // and a shell that never learns the session ended can be orphaned
            // — exactly what `stop_client_shells`'s shutdown ordering exists
            // to prevent. So the loop is fenced: `Closed` is delivered whether
            // it ends in EOF, in an error, or in a panic.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
                match read_compositor_line(&mut reader, MAX_LINE) {
                    Ok(ReadLine::Line(line)) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        on_line(Line::Event(line));
                    }
                    Ok(ReadLine::Eof) => break,
                    Ok(ReadLine::Overrun) => {
                        tracing::error!(
                            "a compositor line exceeded {MAX_LINE} bytes; \
                                 closing the control connection"
                        );
                        break;
                    }
                    Err(e) => {
                        tracing::error!("reading from the compositor: {e}");
                        break;
                    }
                }
            }));
            if result.is_err() {
                tracing::error!("the compositor line handler panicked");
            }
            // The read side ending is the session ending, whether it ended
            // in EOF, in an error, or in a panic above. Close the outbound
            // queue before telling the shell, so the writer is freed even if
            // the `Closed` delivery itself panics: a writer parked on an
            // empty queue has nothing else to wake it, and producers would
            // go on queueing into a socket that is gone until the 4 MiB
            // overflow path notices. Whatever is still queued is dropped —
            // the peer is gone, so a write of it could only fail.
            reader_outbound.close();
            on_line(Line::Closed);
        }) {
        Ok(_) => {}
        Err(e) => {
            // The writer is already running and parked on the queue. Without
            // this close nothing would ever wake it: `connect` is failing,
            // so no `Sender` escapes for a caller to `close` through, and
            // the writer's own clone keeps `Outbound` alive for good.
            outbound.close();
            return Err(anyhow::Error::new(e).context("starting the socket reader"));
        }
    }

    Ok(Sender(outbound))
}

/// Whether a line is the compositor asking for a reload.
///
/// Matched on the wire rather than deserialised into `viewport_ipc::Event`:
/// every other line is destined for the page unexamined, and parsing them all
/// to recognise one would mean a shell process rejecting messages the page
/// would have understood.
///
/// The line must be a JSON object before its `type` is even read: a struct
/// deserialises from a JSON sequence too, so `["shell.reload"]` would otherwise
/// match. Nothing legitimate sends that, but the reload check runs ahead of the
/// origin gate in the DevTools backends (`cdp::CdpSession`), where a line
/// mistaken for the reload is a line that never reaches the page — so the shape
/// is pinned rather than assumed.
pub fn is_reload(json: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct Typed<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
    }
    let object = json.trim_start().starts_with('{');
    object
        && matches!(
            serde_json::from_str::<Typed>(json),
            Ok(Typed {
                kind: "shell.reload"
            })
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_flag_can_be_written_either_way() {
        let both = [
            args(&["shell", "--url", "http://x/", "--socket", "/tmp/s"]),
            args(&["shell", "--url=http://x/", "--socket=/tmp/s"]),
        ];
        for argv in both {
            let options = Options::parse(&argv).expect("both spellings parse");
            assert_eq!(options.url, "http://x/");
            assert_eq!(options.socket, PathBuf::from("/tmp/s"));
        }
    }

    #[test]
    fn trailing_inspector_flag_enables_inspector() {
        let options = Options::parse(&args(&[
            "shell",
            "--url",
            "http://localhost:3000",
            "--socket",
            "/tmp/s",
            "--inspector",
        ]))
        .expect("trailing --inspector parses");
        assert!(options.inspector);
    }

    #[test]
    fn inspector_env_requires_exactly_1() {
        // The inspector opens DevTools (Chromium `--auto-open-devtools-for-tabs`,
        // WebKitGTK inspector, Servo devtools), so presence alone — including
        // "0" or empty — must not enable it. Exactly "1", like
        // VIEWPORT_ALLOW_REMOTE_SHELL, is the opt-in. One test owns this var
        // sequentially, under the same convention as startup.rs, since env
        // mutation races under parallel test threads.
        let var = "VIEWPORT_SHELL_INSPECTOR";
        let parse = |value: Option<&str>| {
            match value {
                Some(v) => std::env::set_var(var, v),
                None => std::env::remove_var(var),
            }
            Options::parse(&args(&[
                "shell",
                "--url",
                "http://localhost:3000",
                "--socket",
                "/tmp/s",
            ]))
            .expect("shell parses")
            .inspector
        };
        assert!(parse(Some("1")), "exactly 1 enables the inspector");
        assert!(!parse(Some("0")), "0 disables the inspector");
        assert!(!parse(Some("")), "empty disables the inspector");
        assert!(!parse(None), "unset disables the inspector");
    }

    #[test]
    fn a_page_is_required_and_says_where_it_comes_from() {
        let error = Options::parse(&args(&["shell", "--socket", "/tmp/s"]))
            .expect_err("no url is not a shell");
        let message = format!("{error}");
        assert!(message.contains("--url"), "{message}");
        assert!(message.contains("VIEWPORT_SHELL_URL"), "{message}");
    }

    #[test]
    fn parse_checked_accepts_a_local_shell_and_refuses_a_remote_one() {
        // No test sets the override, but clear it so this measures the policy
        // rather than whatever the ambient environment happens to carry.
        std::env::remove_var(viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV);

        let local = Options::parse_checked(&args(&[
            "shell",
            "--url",
            "file:///usr/share/viewport/shell/index.html",
            "--socket",
            "/tmp/s",
        ]))
        .expect("a file: shell is local");
        assert_eq!(local.url, "file:///usr/share/viewport/shell/index.html");

        let error = Options::parse_checked(&args(&[
            "shell",
            "--url",
            "https://example.com/",
            "--socket",
            "/tmp/s",
        ]))
        .expect_err("a remote shell is refused");
        assert_eq!(
            format!("{error}"),
            format!(
                "refusing to load a non-loopback shell from https://example.com/; set {}=1 to allow a remote origin",
                viewport_ipc::js::ALLOW_REMOTE_SHELL_ENV
            )
        );
    }

    fn sender() -> (Sender, Arc<Outbound>) {
        let (socket, _peer) = UnixStream::pair().expect("a socket pair");
        let outbound = Arc::new(Outbound {
            queue: Mutex::new(Queued::default()),
            ready: Condvar::new(),
            socket,
        });
        (Sender(outbound.clone()), outbound)
    }

    #[test]
    fn everything_already_queued_goes_out_as_one_write() {
        let (sender, outbound) = sender();
        for id in 0..8 {
            sender.send(format!(r#"{{"type":"view.layout","id":{id}}}"#));
        }

        let batch = take_batch(&outbound).expect("a batch");
        let text = String::from_utf8(batch).expect("json is utf-8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 8);
        assert!(text.ends_with('\n'), "every message is terminated");
        for (id, line) in lines.iter().enumerate() {
            assert_eq!(*line, format!(r#"{{"type":"view.layout","id":{id}}}"#));
        }
    }

    #[test]
    fn a_lone_message_is_not_waited_on() {
        let (sender, outbound) = sender();
        sender.send(r#"{"type":"view.layout","id":1}"#.to_owned());

        assert_eq!(
            take_batch(&outbound).expect("the one message"),
            b"{\"type\":\"view.layout\",\"id\":1}\n".to_vec()
        );
    }

    #[test]
    fn a_runaway_producer_closes_before_the_queue_can_grow_without_limit() {
        let (sender, outbound) = sender();
        sender.send("x".repeat(MAX_QUEUED));

        let queue = outbound.queue.lock().expect("the queue");
        assert!(queue.closed);
        assert_eq!(queue.bytes, 0);
        assert!(queue.messages.is_empty());
    }

    /// `close` has to be able to end the writer on its own: a writer with
    /// nothing queued is parked in `take_batch`, and no message will ever wake
    /// it once the socket is gone.
    #[test]
    fn closing_wakes_a_parked_writer_and_refuses_later_messages() {
        let (sender, outbound) = sender();
        let parked = {
            let outbound = outbound.clone();
            std::thread::spawn(move || take_batch(&outbound))
        };

        sender.close();

        assert!(
            parked.join().expect("the parked writer").is_none(),
            "a closed queue must not hand the writer another batch"
        );
        // A producer that arrives after the close is told nothing and adds
        // nothing, the same way the overflow path behaves.
        sender.send(r#"{"type":"view.layout","id":1}"#.to_owned());
        let queue = outbound.queue.lock().expect("the queue");
        assert!(queue.closed);
        assert!(queue.messages.is_empty());
        assert_eq!(queue.bytes, 0);
    }

    /// A write that fails must close the queue itself. Left open, the writer
    /// thread is gone while `send` keeps accepting messages, and the only
    /// thing that ever notices is the 4 MiB overflow path — which reports a
    /// compositor that is not draining rather than a socket that is gone.
    #[test]
    fn a_failed_write_closes_the_queue() {
        use std::os::unix::net::UnixListener;

        let path = std::env::temp_dir().join(format!("vbw{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("a control socket");

        let sender = connect(&path, |_| {}).expect("both halves of the connection");
        // The compositor goes away. Rust's runtime ignores `SIGPIPE`, so the
        // next write is an `EPIPE` the writer has to handle.
        let (peer, _) = listener.accept().expect("the shell to connect");
        drop(peer);
        sender.send(r#"{"type":"view.layout","id":1}"#.to_owned());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !sender.0.queue.lock().expect("the queue").closed {
            assert!(
                std::time::Instant::now() < deadline,
                "a failed write left the queue open"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let queue = sender.0.queue.lock().expect("the queue");
        assert!(queue.messages.is_empty(), "the dead socket kept a batch");
        assert_eq!(queue.bytes, 0);
        drop(queue);

        sender.send(r#"{"type":"view.layout","id":2}"#.to_owned());
        assert!(sender
            .0
            .queue
            .lock()
            .expect("the queue")
            .messages
            .is_empty());
        let _ = std::fs::remove_file(&path);
    }

    /// The read side ending is the session ending, so it has to close the
    /// outbound queue too. When the peer goes away with nothing queued the
    /// writer is parked on an empty queue: left open, it parks forever, and
    /// producers go on queueing into a socket that is gone until the 4 MiB
    /// overflow path notices and blames a compositor that is not draining.
    #[test]
    fn the_end_of_the_read_side_closes_the_outbound_queue() {
        use std::os::unix::net::UnixListener;

        let path = std::env::temp_dir().join(format!("vbc{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("a control socket");

        let sender = connect(&path, |_| {}).expect("both halves of the connection");
        // The compositor goes away without a word, and nothing was ever
        // queued for the writer to wake on.
        let (peer, _) = listener.accept().expect("the shell to connect");
        drop(peer);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !sender.0.queue.lock().expect("the queue").closed {
            assert!(
                std::time::Instant::now() < deadline,
                "the end of the read side left the outbound queue open"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        sender.send(r#"{"type":"view.layout","id":1}"#.to_owned());
        let queue = sender.0.queue.lock().expect("the queue");
        assert!(queue.messages.is_empty(), "a closed queue kept a batch");
        assert_eq!(queue.bytes, 0);
        drop(queue);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_batch_is_bounded_even_when_more_is_queued() {
        let (sender, outbound) = sender();
        let message = "x".repeat(4096);
        for _ in 0..64 {
            sender.send(message.clone());
        }

        let written = take_batch(&outbound).expect("a batch").len();
        assert!(written <= MAX_BATCH + message.len() + 1);
        assert!(!outbound
            .queue
            .lock()
            .expect("the queue")
            .messages
            .is_empty());
    }

    #[test]
    fn a_line_at_the_cap_is_read_and_one_past_it_is_refused() {
        let mut at_cap = vec![b'x'; 8];
        at_cap.push(b'\n');
        match read_compositor_line(&mut std::io::Cursor::new(at_cap), 8) {
            Ok(ReadLine::Line(line)) => assert_eq!(line.len(), 8),
            other => panic!("a line of exactly the cap was refused: {other:?}"),
        }

        // The old `lines()` reader grew until a newline arrived; this one
        // must stop at the cap and refuse the line instead.
        let mut runaway = std::io::Cursor::new(vec![b'x'; 64 * 1024]);
        match read_compositor_line(&mut runaway, 8) {
            Ok(ReadLine::Overrun) => {}
            other => panic!("a line past the cap was accepted: {other:?}"),
        }
        assert_eq!(
            runaway.position(),
            9,
            "the reader buffered more than cap + 1 bytes"
        );
    }

    #[test]
    fn empty_and_partial_lines_match_what_lines_used_to_yield() {
        let mut reader = std::io::Cursor::new(b"\nhello\r\nlast".to_vec());
        match read_compositor_line(&mut reader, 64) {
            Ok(ReadLine::Line(line)) => assert!(line.is_empty()),
            other => panic!("expected an empty first line: {other:?}"),
        }
        match read_compositor_line(&mut reader, 64) {
            Ok(ReadLine::Line(line)) => assert_eq!(line, "hello"),
            other => panic!("expected the CRLF line: {other:?}"),
        }
        // A final unterminated line is still a line, as `BufRead::lines`
        // yields it.
        match read_compositor_line(&mut reader, 64) {
            Ok(ReadLine::Line(line)) => assert_eq!(line, "last"),
            other => panic!("expected the final partial line: {other:?}"),
        }
        assert!(matches!(
            read_compositor_line(&mut reader, 64),
            Ok(ReadLine::Eof)
        ));
    }

    #[test]
    fn only_the_reload_event_is_recognised() {
        assert!(is_reload(r#"{"type":"shell.reload"}"#));
        assert!(!is_reload(r#"{"type":"view.added","id":1}"#));
        // Everything else goes to the page untouched, including what this
        // cannot parse at all.
        assert!(!is_reload("not json"));
    }

    /// The reload is recognised on its own top-level `type`, so the check can
    /// run ahead of the origin gate: no page data can wear its shape, and a
    /// compositor event that merely carries a nested reload is still page data.
    #[test]
    fn a_reload_is_matched_only_at_the_top_level() {
        // Unknown fields are fine — the compositor's own encoder may add them.
        assert!(is_reload(r#"{"type":"shell.reload","seq":7}"#));
        assert!(is_reload(r#"  {"type":"shell.reload"}  "#));

        // A nested key is not this event: only the top-level `type` counts.
        assert!(!is_reload(
            r#"{"type":"config","data":{"type":"shell.reload"}}"#
        ));
        assert!(!is_reload(r#"{"type":"view.added","kind":"shell.reload"}"#));
        // A struct also deserialises from a JSON sequence, which is why the
        // wire object is checked before the struct is: an array is not the
        // event, whatever its one element says.
        assert!(!is_reload(r#"["shell.reload"]"#));
        assert!(!is_reload(r#""shell.reload""#));
        assert!(!is_reload(r#"{"type":1}"#));
    }

    /// A panic in `on_line` — the engine's forwarding closure — must not cost
    /// the `Closed` that tells the shell the session is over. A shell that
    /// never learns it ended can be orphaned, which is exactly the outcome
    /// `stop_client_shells`'s shutdown ordering exists to prevent.
    #[test]
    fn a_panicking_handler_still_shares_the_end_of_the_session() {
        use std::os::unix::net::UnixListener;

        let path = std::env::temp_dir().join(format!("vb{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("a control socket");

        let (tx, rx) = std::sync::mpsc::channel();
        let _sender = connect(&path, move |line| match line {
            Line::Event(_) => {
                let _ = tx.send("event");
                panic!("the engine's forwarder blew up");
            }
            Line::Closed => {
                let _ = tx.send("closed");
            }
        })
        .expect("both halves of the connection");

        // The compositor sends one event and closes the socket. The handler
        // panics on the event; `Closed` is what the reader still owes.
        let (mut peer, _) = listener.accept().expect("the shell to connect");
        peer.write_all(b"{\"type\":\"view.added\"}\n")
            .expect("the event");
        drop(peer);

        let timeout = std::time::Duration::from_secs(5);
        assert_eq!(rx.recv_timeout(timeout).expect("the event"), "event");
        assert_eq!(
            rx.recv_timeout(timeout).expect("the close"),
            "closed",
            "a panicking handler must not cost the end of the session"
        );
        let _ = std::fs::remove_file(&path);
    }
}
