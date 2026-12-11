// SPDX-License-Identifier: GPL-3.0-or-later
//
// The shell: WebKit painting the desktop. Ports src/web.c.
//
// The compositor never touches these pixels. WebKit paints into a DMA-BUF on
// the same GPU the renderer uses, hands it over, and the buffer is imported as
// a Vulkan image — the path `viewport_vulkan::Image::import` already takes for
// client buffers, because a frame from WebKit is not special.
//
// WebKit runs on a thread of its own, with a GMainContext of its own, and the
// compositor never enters GLib at all. `WebView` and `Display` live there and
// are never touched from outside it; everything the compositor wants done to
// them is a [`Command`] posted to that thread.
//
// The other direction was already a queue and stays one. A frame callback runs
// inside WebKit underneath whatever WebKit is doing, and cannot reach into
// `&mut ViewportState` — so frames and messages land in the [`Mailbox`] and a
// calloop ping wakes the compositor to collect them.
//
// Two things follow from the split and are easy to get wrong:
//
// A `FrameToken` is an opaque `WPEBuffer` handle. It is produced on the web
// thread, travels to the compositor inside the mailbox, and comes back as
// `FrameDone` or `FrameRelease` — so it crosses threads twice. That is sound
// because nothing outside the web thread ever dereferences it: the compositor
// holds it and hands it back, and only the web thread passes it to the shim.
// It is stamped with the web process that minted it, so the way back can tell
// a token whose process has died — those are dropped rather than handed to the
// shim, exactly as `Crashes::terminated` drops the ones still in the mailbox.
//
// And a command is asynchronous where the call it replaced was not. Nothing
// here returns a value from WebKit, which is what makes that safe; `restart`
// used to read `view.uri()` and now the web thread reads it, because that is
// the only thread allowed to.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
use smithay::backend::allocator::{Fourcc, Modifier};

use viewport_ipc::Event;
use viewport_web::webkit::{CrashSink, MessageSink, Termination, WebView};
use viewport_web::wpe::{Display, FrameGeneration, FrameSink, FrameToken};
use viewport_web::Frame;

// The numbers live in `shell_client`, which is compiled whether or not this
// module is; they are re-exported here because `state` reads them through
// `crate::shell`.
pub use crate::shell_client::{RESTART_LIMIT, RESTART_WINDOW};

/// A painted frame, waiting to be drawn.
pub struct Pending {
    pub buffer: Dmabuf,
    /// Returned once the frame has been presented, which is what releases
    /// WebKit to paint the next one.
    pub token: FrameToken,
    /// The engine's rendering fence for this buffer, if it produced one.
    ///
    /// Signalled when the paint into `buffer` has finished, so nothing may
    /// read the buffer before then. Kept with the frame rather than waited on
    /// where it is collected: the wait belongs on the renderer that is about
    /// to copy the buffer, not on the compositor's own thread.
    pub fence: Option<OwnedFd>,
}

/// What the callbacks drop things into.
///
/// A queue rather than a direct call because the callbacks run inside WebKit,
/// underneath a calloop dispatch that already holds the compositor state
/// mutably. Reaching back in from there would alias it.
///
/// The message queue is capped: a page that emits without bound while the
/// compositor is blocked would otherwise grow the shell process without limit.
/// The oldest are dropped, because a shell that is this far behind has already
/// lost the frame they describe. See [`Mailbox::messages`].
const MAX_MAILBOX_MESSAGES: usize = 8192;

/// The most bytes a single page message handed to the compositor may hold.
///
/// The count cap above does not bound memory on its own: 8192 messages of a
/// few megabytes each would still grow the heap without a useful limit. A
/// message larger than this is dropped whole rather than allowed in — it is
/// far larger than any layout or event message the shell sends, and a page
/// asking for more is asking for a queue an OOM would look like.
const MAX_MAILBOX_MESSAGE_BYTES: usize = 1 << 20;

/// The most bytes the page's queued messages may hold in total.
///
/// The same reasoning as `MAX_QUEUE_BYTES` in the other direction: the count
/// and the per-message cap together still let 8192 large messages accumulate,
/// so the total is capped too, dropping the oldest until it fits again.
const MAX_MAILBOX_TOTAL_BYTES: usize = 16 << 20;

/// The most superseded frame tokens queued for release may hold.
///
/// Tokens are drained by the compositor only when it imports a frame, so a
/// compositor blocked during a render while the page keeps painting would
/// otherwise queue one token per painted — but undrawn — frame without
/// bound. Releasing one costs nothing beyond being on the web thread's queue,
/// and these buffers are already superseded, so the oldest are dropped and
/// released rather than held.
const MAX_STALE_TOKENS: usize = 1024;

/// The most serialised IPC text the command queue may hold for the web thread.
///
/// The compositor posts events into this queue from its own loop and the web
/// thread drains it between GLib iterations. WebKit can be inside a long
/// synchronous task or a slow frame for seconds; without a ceiling, a burst of
/// events — a huge tray icon, a whole clipboard history, a page that stopped
/// reading — accumulates in the compositor's heap for as long as the web
/// thread takes. Four megabytes is many ordinary events and still less than a
/// handful of the largest ones.
const MAX_QUEUE_BYTES: usize = 4 << 20;

/// The most droppable commands the queue may hold.
///
/// The byte budget covers posts; key and button events are fixed-size structs
/// and an unbounded run of them (a stuck web thread plus a key repeat, or an
/// IPC client pumping `input.*`) would otherwise grow the deque at a few dozen
/// bytes per event. This is several seconds of the most frantic input. The
/// ceiling governs only what the overflow valve may drop — see
/// [`Command::droppable`]; lifecycle and frame commands are queued past it.
const MAX_QUEUE_ENTRIES: usize = 4096;

/// How often a full queue logs. The drop count still accumulates; only the
/// line is rate-limited, so a flood cannot itself become the log flood.
const QUEUE_DROP_LOG: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Default)]
pub struct Mailbox {
    /// Wakes the event loop once something has been posted. Without it a
    /// message would sit in the queue until unrelated input arrived, which
    /// looks exactly like a shell that has stopped responding.
    pub ping: Option<smithay::reexports::calloop::ping::Ping>,
    /// The newest frame only. An older one that has not been drawn is already
    /// out of date, and holding a queue of them would mean holding WebKit's
    /// buffers hostage.
    pub frame: Option<Pending>,
    /// Messages from the page, in order. Order matters here — the shell's
    /// layout messages are a sequence, not a state.
    ///
    /// A `VecDeque` so that the overflow safety valve below is O(1). The
    /// compositor drains this every event-loop turn; the cap exists for a page
    /// that emits without bound while the compositor is blocked, not for
    /// anything normal.
    ///
    /// `message_bytes` is the sum of the lengths queued here, kept so the
    /// byte budget can be enforced without walking the queue. Every exit from
    /// the queue — overflow drops and the drain alike — subtracts what left.
    pub messages: VecDeque<String>,
    /// Bytes held in `messages`.
    message_bytes: usize,
    /// Messages dropped because the mailbox was at [`MAX_MAILBOX_MESSAGES`].
    /// Reported once per drain rather than once per message.
    dropped: u64,
    /// Frames superseded before anything drew them. Their buffers are not in
    /// use by anyone, so they go straight back to WebKit's pool — but the
    /// callback that dropped them cannot reach the display, which is why they
    /// are queued rather than released on the spot.
    ///
    /// Bounded by [`MAX_STALE_TOKENS`]: the compositor drains these only when
    /// it imports a frame, so a blocked compositor behind a painting page
    /// would otherwise queue without limit. Overflow drops the oldest, but a
    /// dropped token is a buffer lost to the pool for good, so [`Frames`]
    /// releases it on the spot instead of merely forgetting it — see
    /// `release_frame`.
    pub stale: Vec<FrameToken>,
    /// Frames the sink could not take, queued to be handed back instead of
    /// dropped. Same drain as `stale` on the compositor side — but released,
    /// never drawn: the frame was refused, so acknowledgement alone would
    /// advance the frame clock into a repaint of memory nothing shows.
    pub failed: Vec<FrameToken>,
    /// WebKit's web process died. Latest reason only: a second death before
    /// the first has been acted on says nothing new.
    pub terminated: Option<Termination>,
}

/// What the compositor asks the web thread to do.
///
/// Data only. Anything that would need a value back out of WebKit does not
/// belong here, because there is nowhere to return it to — the compositor is
/// not waiting.
enum Command {
    /// An IPC event, already serialised, for the page.
    Post(String),
    /// This frame reached the screen; WebKit may schedule the next paint.
    Done(FrameToken),
    /// Nothing samples this buffer any more; it goes back to WebKit's pool.
    Release(FrameToken),
    /// The web process died; load the page again.
    Restart,
    /// The desktop changed shape.
    Resize(u32, u32),
    /// Load a page, replacing whatever is there.
    Load(String),
    /// Reload the current page, for the keybinding that does it.
    Reload,
    /// Input, on its way to the page. All plain numbers, which is what makes
    /// the crossing free: nothing here borrows anything of WebKit's.
    PointerMotion {
        time: u32,
        x: f64,
        y: f64,
        modifiers: u32,
    },
    PointerButton {
        time: u32,
        x: f64,
        y: f64,
        button: u32,
        pressed: bool,
        modifiers: u32,
    },
    PointerAxis {
        time: u32,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        precise: bool,
        modifiers: u32,
    },
    KeyboardKey {
        time: u32,
        keycode: u32,
        keysym: u32,
        pressed: bool,
        modifiers: u32,
    },
    /// Stop the loop and let the thread end.
    Quit,
}

impl Command {
    /// Whether the overflow valve may drop this command.
    ///
    /// Only what the web thread can stand to lose: an input event from a path
    /// the user has already left, or a page event a queue this far behind has
    /// already made moot. Everything else is lifecycle or buffer accounting
    /// whose loss is permanent — a dropped `Restart` is a shell page that
    /// never comes back (`take_termination` has already consumed the crash it
    /// answers, and nothing retries), a dropped `Done` or `Release` is a
    /// buffer gone from WebKit's pool and a frame clock that never advances
    /// again (the engine paints no frame until `frame_done`), a dropped `Quit`
    /// is a web thread left detached with WebKit still running, and a dropped
    /// `Load`, `Reload` or `Resize` is a page never told what to show or how
    /// big it is. Those queue past the ceiling; the ceiling exists for these,
    /// not for them.
    fn droppable(&self) -> bool {
        matches!(
            self,
            Command::Post(_)
                | Command::PointerMotion { .. }
                | Command::PointerAxis { .. }
                | Command::PointerButton { .. }
                | Command::KeyboardKey { .. }
        )
    }
}

/// A `GMainContext` pointer, sendable because the two calls made on it from
/// another thread — `wakeup` and `unref` — are the two GLib documents as
/// thread-safe.
struct Context(*mut c_void);

impl Drop for Context {
    fn drop(&mut self) {
        // The same contract that makes the pointer sendable makes this safe
        // from wherever the last handle lands: `g_main_context_unref`, like
        // `g_main_context_wakeup`, is documented thread-safe. Null is checked
        // because `start` builds one before it knows it is good, and a failed
        // creation drops it where it stands.
        if !self.0.is_null() {
            unsafe { g_main_context_unref(self.0) };
        }
    }
}

// SAFETY: see above. Every other use of this pointer is on the web thread.
unsafe impl Send for Context {}
unsafe impl Sync for Context {}

/// The queue the compositor posts into and the web thread drains.
struct Commands {
    queue: Mutex<Queue>,
    context: Context,
}

/// What the web thread still has to do, with pointer motion coalesced.
///
/// The web thread drains only between GLib iterations, and WebKit can be inside
/// a long synchronous task or a slow frame while the pointer keeps moving. One
/// queue entry per motion event would then grow without bound and replay a
/// stale path once it caught up; only the latest position before the next
/// event matters, so motions and axes replace rather than append. They are
/// sealed — pushed in order — by any other command, so a motion that happened
/// before a button press is still delivered before it.
#[derive(Default)]
struct Queue {
    commands: VecDeque<Command>,
    pending_motion: Option<Command>,
    pending_axis: Option<Command>,
    /// Serialised JSON still held in `commands` for `Command::Post`.
    ///
    /// Counted separately because it is the only command whose size a page or
    /// event can choose; the rest are fixed enum values.
    post_bytes: usize,
    /// Commands dropped because a budget was full. Kept so a test can see
    /// that the overflow path ran, and so the rate-limited log can say how
    /// many were lost when it does speak.
    dropped: u64,
    /// When the overflow was last logged.
    last_drop_log: Option<std::time::Instant>,
}

impl Queue {
    /// The byte total the posts in a command list actually sum to.
    ///
    /// Checked in `drain` against `post_bytes`, which is reset there rather
    /// than recomputed: a future drop-oldest valve that forgot to subtract
    /// would leave the counter permanently high and drop every `Post` from
    /// then on. The recomputation is O(entries), and `drain` is the one place
    /// that already walks what is leaving.
    fn counted_post_bytes(commands: &VecDeque<Command>) -> usize {
        commands
            .iter()
            .filter_map(|command| match command {
                Command::Post(json) => Some(json.len()),
                _ => None,
            })
            .sum()
    }

    fn push(&mut self, command: Command) {
        match command {
            command @ Command::PointerMotion { .. } => self.coalesce(command, true),
            command @ Command::PointerAxis { .. } => self.coalesce(command, false),
            command => {
                self.seal();
                // Lifecycle and frame commands go in whatever the queue
                // holds; the budget below is for what can be lost. See
                // `Command::droppable`.
                if command.droppable() && !self.has_room(&command) {
                    self.note_drop();
                    return;
                }
                if let Command::Post(json) = &command {
                    self.post_bytes += json.len();
                }
                self.commands.push_back(command);
            }
        }
    }

    /// Keep the newest coalesced pointer event, budget allowing.
    ///
    /// Replacing one already waiting costs no entry. Adding one when the queue
    /// is full is a drop like any other: otherwise the event sits in `pending`
    /// until the next non-pointer command seals it, and `seal` is what has to
    /// push it past the ceiling.
    fn coalesce(&mut self, command: Command, motion: bool) {
        let replacing = if motion {
            self.pending_motion.is_some()
        } else {
            self.pending_axis.is_some()
        };
        if !replacing && self.entries() >= MAX_QUEUE_ENTRIES {
            self.note_drop();
            return;
        }
        if motion {
            self.pending_motion = Some(command);
        } else {
            self.pending_axis = Some(command);
        }
    }

    /// Whether `command` fits both budgets.
    ///
    /// Checked after sealing, so the pending pointer events it would join are
    /// part of the entry count. Only droppable commands ever ask (see
    /// [`Command::droppable`]), and for those dropping the newest is
    /// deliberate: the web thread is already behind, and the oldest queued
    /// work is the work most likely to be obsolete.
    fn has_room(&self, command: &Command) -> bool {
        if self.entries() >= MAX_QUEUE_ENTRIES {
            return false;
        }
        match command {
            Command::Post(json) => self.post_bytes.saturating_add(json.len()) <= MAX_QUEUE_BYTES,
            _ => true,
        }
    }

    /// Everything queued now, sealed or still coalesced.
    fn entries(&self) -> usize {
        self.commands.len()
            + (self.pending_motion.is_some() as usize)
            + (self.pending_axis.is_some() as usize)
    }

    /// Drop the newest command and, at most every [`QUEUE_DROP_LOG`], say so.
    fn note_drop(&mut self) {
        self.dropped += 1;
        let now = std::time::Instant::now();
        if self
            .last_drop_log
            .is_none_or(|last| now.duration_since(last) >= QUEUE_DROP_LOG)
        {
            self.last_drop_log = Some(now);
            tracing::warn!(
                "shell command queue over budget ({} post bytes, {} entries); dropped {}; \
                 dropping newest",
                self.post_bytes,
                self.entries(),
                self.dropped
            );
        }
    }

    /// Push the coalesced pointer events, so whatever follows them keeps its
    /// order relative to them.
    ///
    /// Budgeted like `push`: a sealed event is a command, and the ceiling has
    /// to hold whether it was queued directly or through `pending`.
    fn seal(&mut self) {
        if let Some(motion) = self.pending_motion.take() {
            if self.commands.len() < MAX_QUEUE_ENTRIES {
                self.commands.push_back(motion);
            } else {
                self.note_drop();
            }
        }
        if let Some(axis) = self.pending_axis.take() {
            if self.commands.len() < MAX_QUEUE_ENTRIES {
                self.commands.push_back(axis);
            } else {
                self.note_drop();
            }
        }
    }

    fn drain(&mut self) -> Vec<Command> {
        self.seal();
        debug_assert_eq!(
            self.post_bytes,
            Self::counted_post_bytes(&self.commands),
            "post_bytes drifted from what the queue holds"
        );
        self.post_bytes = 0;
        self.commands.drain(..).collect()
    }
}

impl Commands {
    fn send(&self, command: Command) {
        // Recovered rather than refused: a poisoned lock would otherwise make
        // every later command vanish in silence — `Quit` and `Restart` along
        // with them — and the poison is only ever a panic inside `Queue::push`,
        // after which the queue's data is intact. Recovered the way the rest
        // of the codebase recovers a poisoned lock (see `shell_client` and
        // `background`: `unwrap_or_else(PoisonError::into_inner)`).
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(command);
        // Wakes a `g_main_context_iteration` that is blocked in poll. This is
        // the whole reason no GSource is needed for the command channel:
        // `g_main_context_wakeup` is thread-safe by contract.
        unsafe { g_main_context_wakeup(self.context.0) };
    }
}

extern "C" {
    fn g_main_context_new() -> *mut c_void;
    fn g_main_context_push_thread_default(context: *mut c_void);
    fn g_main_context_pop_thread_default(context: *mut c_void);
    fn g_main_context_iteration(context: *mut c_void, may_block: i32) -> i32;
    fn g_main_context_wakeup(context: *mut c_void);
    fn g_main_context_unref(context: *mut c_void);
}

/// The shell, once it is running.
///
/// A handle. The engine itself is on the other side of [`Commands`].
pub struct Shell {
    pub mailbox: Arc<Mutex<Mailbox>>,
    commands: Arc<Commands>,
    /// Joined on drop — bounded, and detached if the thread will not come.
    /// See `Drop for Shell`.
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Frames(Arc<Mutex<Mailbox>>, Arc<Commands>);

impl Frames {
    /// Hand a refused frame's buffer back, by queueing its release.
    ///
    /// `frame()` cannot just drop the token: nothing dereferences it, but
    /// dropping it without handing it back stalls the engine permanently
    /// (`FrameToken`'s docs) and takes the buffer out of WebKit's pool for
    /// good. A refused frame is never drawn, so it is released rather than
    /// acknowledged-then-released — `frame_done` would advance the frame
    /// clock into a repaint of memory nothing shows, which is what
    /// `import_page_frame`'s in-order pair does only because it has actually
    /// copied the pixels first.
    ///
    /// The fence goes with the frame: it exists to gate reading the buffer,
    /// and nothing will read a released one, so it is dropped here rather
    /// than carried anywhere.
    fn reject(&self, mut frame: Frame, token: FrameToken) -> bool {
        frame.fence = None;
        self.1.send(Command::Release(token));
        false
    }

    /// Hand a superseded frame's buffer back, bounding the mailbox queue.
    ///
    /// Tokens here are drained by the compositor only when it imports a
    /// frame, so a blocked compositor behind a painting page queues one per
    /// undrawn frame without bound. Past `MAX_STALE_TOKENS` the oldest goes
    /// straight to the web thread instead of waiting — it is superseded
    /// either way, and releasing a buffer of the current process is the safe
    /// direction; the generation check drops tokens of a dead one.
    fn release_frame(&self, mut tokens: Vec<FrameToken>) {
        for token in tokens.drain(..) {
            self.1.send(Command::Release(token));
        }
    }
}

impl FrameSink for Frames {
    fn frame(&mut self, mut frame: Frame, token: FrameToken) -> bool {
        // `try_lock`, not a blocking one, and left that way on purpose: a
        // refused frame is one WebKit repaints, while the messages and
        // termination below are state nobody else ever sends again.
        let Ok(mut mailbox) = self.0.try_lock() else {
            tracing::error!("the frame mailbox was already borrowed");
            return self.reject(frame, token);
        };

        let buffer = match to_dmabuf(&mut frame) {
            Ok(buffer) => buffer,
            Err(e) => {
                tracing::error!("could not describe the shell's frame: {e:#}");
                // The mailbox lock is still held here, so dropping it before
                // queueing the release keeps the web-thread send from
                // re-entering this sink. The queue is only ever pushed to
                // from here, and `Commands::send` wakes after the push.
                drop(mailbox);
                return self.reject(frame, token);
            }
        };

        // Replacing an undrawn frame hands its buffer back, which is what lets
        // WebKit carry on if the compositor is behind. Dropping the token
        // instead loses the buffer for good.
        if let Some(previous) = mailbox.frame.replace(Pending {
            buffer,
            token,
            fence: frame.fence,
        }) {
            tracing::trace!("dropped an undrawn shell frame");
            mailbox.stale.push(previous.token);
            // Past the bound, release the oldest superseded buffers on the
            // spot rather than growing the vec without limit behind a
            // blocked compositor. The mailbox lock is held here, so those
            // releases are collected and sent after it is dropped, below.
            let overflow: Vec<FrameToken> = if mailbox.stale.len() > MAX_STALE_TOKENS {
                let excess = mailbox.stale.len() - MAX_STALE_TOKENS;
                mailbox.stale.drain(..excess).collect()
            } else {
                Vec::new()
            };
            if let Some(ping) = mailbox.ping.as_ref() {
                ping.ping();
            }
            drop(mailbox);
            self.release_frame(overflow);
            return true;
        }
        if let Some(ping) = mailbox.ping.as_ref() {
            ping.ping();
        }
        true
    }
}

struct Messages(Arc<Mutex<Mailbox>>);

impl MessageSink for Messages {
    fn message(&mut self, json: &str) {
        // Blocking, where the frames sink above refuses. This runs on the web
        // thread, and the compositor holds the mailbox only for the
        // microseconds a drain takes — but a message dropped here is a
        // `view.layout` the desktop never applies, so it waits rather than
        // vanish.
        //
        // The size is checked before the lock is taken, so a runaway page
        // cannot make the web thread hold the mailbox while it copies a
        // message nobody will keep.
        if json.len() > MAX_MAILBOX_MESSAGE_BYTES {
            tracing::warn!(
                "the shell sent a {}-byte message, over the {}-byte limit; dropped",
                json.len(),
                MAX_MAILBOX_MESSAGE_BYTES
            );
            if let Ok(mut mailbox) = self.0.lock() {
                mailbox.dropped += 1;
            }
            return;
        }
        if let Ok(mut mailbox) = self.0.lock() {
            // Drop the oldest rather than the newest: a page this far behind
            // is describing a desktop that has moved on, and the newest
            // message is the one closest to where it is now.
            //
            // Both budgets are enforced by dropping the oldest: the count
            // first, as before, then the byte total, freeing what each
            // dropped message held.
            while mailbox.messages.len() >= MAX_MAILBOX_MESSAGES
                || mailbox.message_bytes.saturating_add(json.len()) > MAX_MAILBOX_TOTAL_BYTES
            {
                let Some(oldest) = mailbox.messages.pop_front() else {
                    break;
                };
                mailbox.message_bytes = mailbox.message_bytes.saturating_sub(oldest.len());
                mailbox.dropped += 1;
            }
            mailbox.message_bytes = mailbox.message_bytes.saturating_add(json.len());
            mailbox.messages.push_back(json.to_owned());
            if let Some(ping) = mailbox.ping.as_ref() {
                ping.ping();
            }
        }
    }
}

/// What the crash signal is dropped into, and the generation it retires.
///
/// The second field is the same counter the frame tokens are stamped with at
/// minting: `terminated` bumps it, which retires the frames the compositor had
/// already taken out of the mailbox and is about to hand back. See
/// [`FrameGeneration`].
struct Crashes(Arc<Mutex<Mailbox>>, FrameGeneration);

impl CrashSink for Crashes {
    fn terminated(&mut self, reason: Termination) {
        tracing::error!("the shell died: {reason}");
        // Every frame this process minted dies with it. The bump retires the
        // ones the compositor already took — `Done`/`Release` commands still
        // on their way here name buffers of a pool that no longer exists, and
        // the web thread drops them when they arrive (`token_is_live`). The
        // sweep below is the same verdict for the ones still in the mailbox.
        // Between them, no token outlives its process to be handed back into
        // freed memory.
        self.1.bump();
        // Blocking for the same reason as `Messages`: a termination dropped
        // here is a web process that is never recovered.
        if let Ok(mut mailbox) = self.0.lock() {
            // The frames in flight belonged to the process that just died.
            // Handing their tokens back would release buffers into a pool
            // that no longer exists, so they are dropped instead — a leak of
            // a handle whose owner is already gone rather than a call into
            // freed memory. Not a stalled engine: `FrameToken` is not `Drop`
            // because a *live* engine stalls without its token back, and this
            // one has no frame clock left to stall.
            mailbox.frame = None;
            mailbox.stale.clear();
            mailbox.terminated = Some(reason);
            if let Some(ping) = mailbox.ping.as_ref() {
                ping.ping();
            }
        }
    }
}

// No `unsafe impl Send` for the three sinks any more: each holds nothing but
// an `Arc<Mutex<Mailbox>>`, and every field of `Mailbox` is `Send` on its own,
// so the compiler grants it. That matters beyond tidiness — the reason they
// were sound before was that everything stayed on one thread, and the shell is
// on its way to a thread of its own.

/// One page the in-process engine is drawing, and where it goes.
///
/// The same shape as `shell_client::ClientShell`, because the two backends
/// answer the same question differently and the compositor above them should
/// not have to care which: a list of pages, each with a rectangle in the output
/// layout, one of which runs the desktop. See `shell_client::plan_shells` for
/// what decides the list.
pub struct Page {
    pub engine: Shell,
    /// The document it was started on, so a restart loads the same thing and
    /// `sync_shells` can tell one page from another.
    pub url: String,
    /// Where in the output layout it lives.
    pub region: smithay::utils::Rectangle<i32, smithay::utils::Logical>,
    /// Whether this is the page that runs the desktop.
    pub desktop: bool,
    /// The size it was last told it is, so a layout change that does not alter
    /// it costs no repaint.
    pub size: Option<(u32, u32)>,
    /// The compositor's own copy of its newest frame, and that copy's size.
    ///
    /// A copy, unlike the out-of-process backend: WebKit paints into its own
    /// pool and reuses a buffer the moment it is released, so the frame has to
    /// be somewhere else before it is given back. See
    /// `ViewportState::import_shell_frame`.
    pub owned: Option<(
        smithay::backend::allocator::dmabuf::Dmabuf,
        smithay::utils::Size<i32, smithay::utils::Physical>,
    )>,
    /// What changed in that copy since the last frame. Required rather than an
    /// optimisation: an element that reports no damage tells the tracker
    /// nothing ever changes, and the output goes quiet after one frame.
    pub damage: smithay::backend::renderer::utils::DamageBag<i32, smithay::utils::Buffer>,
    /// Its render element id, stable for the life of the page.
    pub element_id: smithay::backend::renderer::element::Id,
    /// How many times this page's web process has died, and when the run
    /// began. Per page, because one page crashing says nothing about the other.
    pub restarts: u32,
    pub restart_window: Option<std::time::Instant>,
    /// Whether the shell has been told the desktop exists yet.
    pub announced: bool,
}

impl Page {
    /// A page in the layout's own coordinates, turned into one of its own.
    ///
    /// WebKit knows nothing about where its view sits on the desk: a click at
    /// the top-left of the second monitor is (0, 0) to the page drawn there.
    pub fn local(
        &self,
        at: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> smithay::utils::Point<f64, smithay::utils::Logical> {
        (
            at.x - self.region.loc.x as f64,
            at.y - self.region.loc.y as f64,
        )
            .into()
    }

    /// Whether a point in layout coordinates is on this page.
    pub fn contains(&self, at: smithay::utils::Point<f64, smithay::utils::Logical>) -> bool {
        self.region.to_f64().contains(at)
    }
}

/// How long the compositor waits for the web thread to report itself up.
///
/// Long enough that a cold WebKit on a slow disk, compiling shaders for a GPU
/// it has never seen, is not cut off; short enough that a hang is a message in
/// the log rather than a hung machine.
const STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How long dropping the shell waits for the web thread to go.
///
/// Long enough that an engine tearing down cleanly is never cut off; short
/// enough that a thread wedged inside WebKit cannot hold up quitting. The
/// startup path refuses to join a wedged thread because waiting would inherit
/// the hang, and the same reasoning bounds this wait — with less at stake,
/// because the session is already on its way out.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// How often a dropping shell looks to see whether its thread has gone. Short,
/// because the common case is a thread that exits in a few milliseconds.
const SHUTDOWN_POLL: std::time::Duration = std::time::Duration::from_millis(10);

impl Shell {
    /// Start the shell on `render_node`, showing `url`.
    ///
    /// `formats` is what WebKit may allocate — the renderer's own importable
    /// set, because a format the compositor cannot import produces a shell
    /// that never appears rather than an error.
    pub fn start(
        primary_node: &std::path::Path,
        render_node: &std::path::Path,
        formats: &[(u32, u64)],
        size: (u32, u32),
        url: &str,
        console: bool,
    ) -> Result<Self> {
        let mailbox = Arc::new(Mutex::new(Mailbox::default()));

        // Made here and handed over, so the compositor has something to wake
        // before the thread has finished starting.
        let context = Context(unsafe { g_main_context_new() });
        anyhow::ensure!(!context.0.is_null(), "g_main_context_new returned NULL");
        let commands = Arc::new(Commands {
            queue: Mutex::new(Queue::default()),
            context,
        });

        // Owned by the thread, because every one of them is WebKit's.
        let primary_node = primary_node.to_owned();
        let render_node = render_node.to_owned();
        let formats = formats.to_vec();
        let url = url.to_owned();
        let (ready, started) = std::sync::mpsc::channel::<Result<(), String>>();

        let theirs = commands.clone();
        let post = mailbox.clone();
        let thread = std::thread::Builder::new()
            .name("viewport-shell".to_owned())
            .spawn(move || {
                web_thread(
                    theirs,
                    post,
                    primary_node,
                    render_node,
                    formats,
                    size,
                    url,
                    console,
                    ready,
                )
            })
            .map_err(|e| anyhow::anyhow!("spawning the shell thread: {e}"))?;

        // The engine has to be up before the compositor is told it is: a
        // failure here is "no shell", and it has to come back as an error
        // rather than as a desktop that never paints.
        //
        // Bounded, because this runs before the event loop does. A WebKit that
        // hangs here — a driver deadlock in the GPU process, an engine that
        // OOMs before it answers — is a compositor with no keyboard, no
        // control socket and no VT switch, on a machine whose only way out is
        // the power button. A slow start is worth waiting out; a start that
        // never finishes has to become an error while something can still be
        // done about it.
        match started.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                mailbox,
                commands,
                thread: Some(thread),
            }),
            Ok(Err(e)) => Err(anyhow::anyhow!(e)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // Queued rather than joined. The thread is wedged inside
                // WebKit by assumption, so waiting on it would inherit the
                // hang; the queue is drained as soon as its loop runs, so a
                // thread that does wake up later ends instead of painting into
                // a shell nobody is holding.
                commands.send(Command::Quit);
                Err(anyhow::anyhow!(
                    "the shell did not start within {}s",
                    STARTUP_TIMEOUT.as_secs()
                ))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(anyhow::anyhow!("the shell thread stopped before starting"))
            }
        }
    }

    /// Whether the web process has died since this was last asked.
    pub fn take_termination(&self) -> Option<Termination> {
        self.mailbox
            .try_lock()
            .map(|mut mailbox| mailbox.terminated.take())
            .unwrap_or(None)
    }

    /// Bring the shell back after its web process died.
    ///
    /// Loading rather than reloading: `reload` on a view whose process died
    /// during the initial load has nothing to reload, and this is exactly the
    /// case a shell that crashes on startup produces. WebKit spawns a fresh
    /// web process for the load, so the `WebKitWebView` itself — and every
    /// signal connected to it — survives.
    ///
    /// The URI is read on the web thread now. It has to be: asking a
    /// `WebKitWebView` anything from another thread is exactly the sort of
    /// call this split exists to prevent.
    pub fn restart(&self) -> Result<()> {
        self.commands.send(Command::Restart);
        Ok(())
    }

    /// Tell the shell how big the desktop is.
    pub fn resize(&self, width: u32, height: u32) {
        self.commands.send(Command::Resize(width, height));
    }

    /// Show a different page.
    pub fn load(&self, url: &str) {
        self.commands.send(Command::Load(url.to_owned()));
    }

    /// Reload what is showing.
    pub fn reload(&self) {
        self.commands.send(Command::Reload);
    }

    pub fn pointer_motion(&self, time: u32, x: f64, y: f64, modifiers: u32) {
        self.commands.send(Command::PointerMotion {
            time,
            x,
            y,
            modifiers,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pointer_button(
        &self,
        time: u32,
        x: f64,
        y: f64,
        button: u32,
        pressed: bool,
        modifiers: u32,
    ) {
        self.commands.send(Command::PointerButton {
            time,
            x,
            y,
            button,
            pressed,
            modifiers,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pointer_axis(
        &self,
        time: u32,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        precise: bool,
        modifiers: u32,
    ) {
        self.commands.send(Command::PointerAxis {
            time,
            x,
            y,
            dx,
            dy,
            precise,
            modifiers,
        });
    }

    pub fn keyboard_key(
        &self,
        time: u32,
        keycode: u32,
        keysym: u32,
        pressed: bool,
        modifiers: u32,
    ) {
        self.commands.send(Command::KeyboardKey {
            time,
            keycode,
            keysym,
            pressed,
            modifiers,
        });
    }

    /// Wake the event loop whenever the page posts something.
    ///
    /// A blocking lock, unlike the frame path: this is handed over once, from
    /// `start_shell`, and a `try_lock` that lost the race to a page already
    /// posting left the ping unset for the life of the page — every message it
    /// sent then sat in the mailbox, which is a desktop quietly running on the
    /// watchdog's fallback layout.
    pub fn wake_with(&self, ping: smithay::reexports::calloop::ping::Ping) {
        if let Ok(mut mailbox) = self.mailbox.lock() {
            mailbox.ping = Some(ping);
        }
    }

    /// Take everything the page has said since the last drain.
    pub fn take_messages(&self) -> Vec<String> {
        self.mailbox
            .try_lock()
            .map(|mut mailbox| {
                if mailbox.dropped > 0 {
                    tracing::warn!(
                        "the shell's message mailbox overflowed; {} message(s) were dropped",
                        mailbox.dropped
                    );
                    mailbox.dropped = 0;
                }
                std::mem::take(&mut mailbox.messages).into_iter().collect()
            })
            .unwrap_or_default()
    }

    /// Take the newest painted frame, if there is one.
    pub fn take_frame(&self) -> Option<Pending> {
        self.mailbox
            .try_lock()
            .map(|mut mailbox| mailbox.frame.take())
            .unwrap_or(None)
    }

    /// Acknowledge a frame: it reached the screen, so WebKit's frame clock
    /// may schedule the next paint. The buffer stays on loan.
    pub fn frame_done(&self, token: &FrameToken) {
        // SAFETY: a second handle to a buffer the caller still owns, for a
        // message that only acknowledges it. The caller's token is what gets
        // released later; this one is dropped by the web thread. The
        // generation is copied along, so both handles are retired together if
        // the web process dies before either comes back.
        let token = unsafe { FrameToken::from_ptr(token.as_ptr(), token.generation()) };
        self.commands.send(Command::Done(token));
    }

    /// Give a frame's buffer back to WebKit's pool, once nothing samples it.
    pub fn frame_release(&self, token: FrameToken) {
        self.commands.send(Command::Release(token));
    }

    /// Frames that were superseded before anything drew them.
    pub fn take_stale(&self) -> Vec<FrameToken> {
        self.mailbox
            .try_lock()
            .map(|mut mailbox| std::mem::take(&mut mailbox.stale))
            .unwrap_or_default()
    }

    /// Send an event to the page.
    pub fn post(&self, event: &Event) -> Result<()> {
        let json = viewport_ipc::to_string(event)?;
        self.commands.send(Command::Post(json));
        Ok(())
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        // Asked to stop first: the thread owns WebKit, and returning from here
        // while it is still running would leave a web process attached to a
        // compositor that has gone.
        self.commands.send(Command::Quit);
        if let Some(thread) = self.thread.take() {
            // Bounded, like `stop_client_shells`: the startup path refuses to
            // join a thread that is wedged inside WebKit because the wait
            // would inherit the hang, and a drop must not do exactly that.
            let deadline = std::time::Instant::now() + SHUTDOWN_GRACE;
            while std::time::Instant::now() < deadline && !thread.is_finished() {
                std::thread::sleep(SHUTDOWN_POLL);
            }
            if thread.is_finished() {
                let _ = thread.join();
            } else {
                // Detached rather than joined. It holds the other side of
                // `commands`, so the context and everything else it owns are
                // dropped when it does eventually wake — which for this
                // process may be never, and that is the price of quitting at
                // all behind an engine that will not stop.
                tracing::warn!(
                    "the shell's web thread did not stop within {}s; leaving it",
                    SHUTDOWN_GRACE.as_secs()
                );
            }
        }
    }
}

/// Whether a frame command still names a buffer of the web process now running.
///
/// A `FrameToken` names a buffer minted by one web process; when that process
/// dies the pool behind it is gone and passing the token to the shim would be
/// a call into freed memory. Tokens still in the mailbox are dropped by
/// [`Crashes::terminated`] itself — but a frame the compositor had already
/// taken (`take_frame`, `take_stale`) is invisible to that sweep, and its
/// `Done`/`Release` arrive afterwards. The stamp taken when the frame was
/// minted is what retires those here, on the web thread, at the last moment
/// before the shim could be called.
fn token_is_live(token: &FrameToken, generation: &FrameGeneration) -> bool {
    token.generation() == generation.current()
}

/// The web thread: WebKit, its context, and nothing else.
#[allow(clippy::too_many_arguments)]
fn web_thread(
    commands: Arc<Commands>,
    mailbox: Arc<Mutex<Mailbox>>,
    primary_node: std::path::PathBuf,
    render_node: std::path::PathBuf,
    formats: Vec<(u32, u64)>,
    size: (u32, u32),
    url: String,
    console: bool,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) {
    let context = commands.context.0;
    // Before anything is created: WebKit attaches what it makes to the
    // thread-default context, and this is the thread that will iterate it.
    unsafe { g_main_context_push_thread_default(context) };

    let engine = (|| -> Result<(std::rc::Rc<Display>, WebView)> {
        let display = std::rc::Rc::new(Display::new(
            &primary_node,
            &render_node,
            &formats,
            Box::new(Frames(mailbox.clone())),
        )?);
        let view = WebView::new(
            display.clone(),
            Box::new(Messages(mailbox.clone())),
            Box::new(Crashes(mailbox.clone(), display.generation())),
            console,
        )?;
        // Size, map, focus, then load — the order the C build settled on.
        // Loading into an unmapped view of no size means the page runs and
        // never produces a frame.
        display.resize(size.0, size.1);
        display.show();
        view.load(&url)?;
        Ok((display, view))
    })();

    let (display, view) = match engine {
        Ok(engine) => {
            let _ = ready.send(Ok(()));
            engine
        }
        Err(e) => {
            let _ = ready.send(Err(format!("{e:#}")));
            unsafe { g_main_context_pop_thread_default(context) };
            return;
        }
    };
    let generation = display.generation();

    loop {
        // Blocks until GLib has something, or until `Commands::send` wakes it.
        unsafe { g_main_context_iteration(context, 1) };

        // Poison-recovered like `Commands::send`, and for the same reason:
        // breaking the loop here would leave the commands being queued on the
        // other side of the recovery stranded forever. A panic in `Queue::push`
        // is not a reason for the web thread to quietly retire — the loop's
        // only exit is `Command::Quit`, which tears the context down itself.
        let drained: Vec<Command> = commands
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain();
        for command in drained {
            match command {
                Command::Post(json) => {
                    if let Err(e) = view.post(&json) {
                        tracing::warn!("could not post to the shell: {e:#}");
                    }
                }
                Command::Done(token) => {
                    if token_is_live(&token, &generation) {
                        display.frame_done(&token);
                    } else {
                        // Minted by a web process that has since died: its
                        // pool is gone, so the acknowledgement is dropped.
                        // Nothing is stalled by that — the engine it would
                        // have unparked no longer exists.
                        tracing::trace!(
                            "dropped a frame acknowledgement from before the shell died"
                        );
                    }
                }
                Command::Release(token) => {
                    if token_is_live(&token, &generation) {
                        view.frame_release(&token);
                    } else {
                        tracing::trace!("dropped a buffer release from before the shell died");
                    }
                }
                Command::Resize(width, height) => display.resize(width, height),
                Command::Load(url) => {
                    if let Err(e) = view.load(&url) {
                        tracing::error!("could not load {url} in the shell: {e:#}");
                    }
                }
                Command::Reload => view.reload(),
                Command::PointerMotion {
                    time,
                    x,
                    y,
                    modifiers,
                } => display.pointer_motion(time, x, y, modifiers),
                Command::PointerButton {
                    time,
                    x,
                    y,
                    button,
                    pressed,
                    modifiers,
                } => display.pointer_button(time, x, y, button, pressed, modifiers),
                Command::PointerAxis {
                    time,
                    x,
                    y,
                    dx,
                    dy,
                    precise,
                    modifiers,
                } => display.pointer_axis(time, x, y, dx, dy, precise, modifiers),
                Command::KeyboardKey {
                    time,
                    keycode,
                    keysym,
                    pressed,
                    modifiers,
                } => display.keyboard_key(time, keycode, keysym, pressed, modifiers),
                Command::Restart => {
                    let url = view.uri().unwrap_or_else(|| url.clone());
                    if let Err(e) = view.load(&url) {
                        tracing::error!("could not restart the shell: {e:#}");
                    }
                    // The new process starts with a view of no size, exactly
                    // as a fresh one does, and paints nothing until told.
                    display.show();
                }
                Command::Quit => {
                    unsafe { g_main_context_pop_thread_default(context) };
                    return;
                }
            }
        }
    }
}

/// What to do about a web process that has just died.
///
/// The numbers are [`crate::shell_client::RESTART_LIMIT`] and
/// [`crate::shell_client::RESTART_WINDOW`], shared so the two backends cannot
/// drift apart; what a run earns when it is spent is where the policies part,
/// and deliberately — see `crate::shell_client::restart_backoff`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// Restart, and this is which attempt of the current run it is.
    Restart(u32),
    /// The run has used up its budget. Retrying a page that cannot load is an
    /// infinite loop that spawns a process each time round.
    GiveUp(u32),
}

/// Decide whether a crash is worth restarting for, and update the run.
///
/// Split out from the compositor because the judgement is the whole point and
/// it is otherwise only reachable by crashing a real WebKit. A plain restart
/// limit is wrong in both directions: a desktop up for a week that has crashed
/// five times over that week is healthy, and one that crashes five times in
/// five seconds is a page that cannot load. The window is what tells them
/// apart — a crash far enough after the run began starts a new run.
pub fn budget(
    restarts: &mut u32,
    window: &mut Option<std::time::Instant>,
    now: std::time::Instant,
) -> Recovery {
    match *window {
        Some(began) if now.duration_since(began) < RESTART_WINDOW => {
            *restarts = restarts.saturating_add(1)
        }
        _ => {
            *window = Some(now);
            *restarts = 1;
        }
    }

    if *restarts > RESTART_LIMIT {
        Recovery::GiveUp(*restarts)
    } else {
        Recovery::Restart(*restarts)
    }
}

/// Describe a WebKit frame as a Smithay `Dmabuf`.
///
/// Consumes the frame's planes: the fds were already duplicated when the frame
/// crossed the FFI boundary (`render_frame` clones the borrowed ones), so they
/// are owned here and moved into the dmabuf rather than duplicated again. Only
/// the planes go — the fence stays with the frame, which the caller moves out
/// afterwards.
fn to_dmabuf(frame: &mut Frame) -> Result<Dmabuf> {
    let code = Fourcc::try_from(frame.format)
        .map_err(|_| anyhow::anyhow!("unknown fourcc {:#x}", frame.format))?;

    // A WebKit-chosen dimension of zero, or one past `i32::MAX`, describes no
    // buffer the compositor can hold: the cast below would wrap it negative
    // and the damage and geometry built from it would describe rectangles that
    // cannot exist. Refuse the frame — WebKit answers a failed frame by
    // painting again — rather than import a size that is not one. Same class
    // as the shell client's own guard in `shell_client_commit`.
    anyhow::ensure!(
        frame.width > 0 && frame.width <= i32::MAX as u32,
        "the frame's width {} is not a size the compositor can import",
        frame.width
    );
    anyhow::ensure!(
        frame.height > 0 && frame.height <= i32::MAX as u32,
        "the frame's height {} is not a size the compositor can import",
        frame.height
    );

    let mut builder = Dmabuf::builder(
        (frame.width as i32, frame.height as i32),
        code,
        Modifier::from(frame.modifier),
        DmabufFlags::empty(),
    );
    for plane in std::mem::take(&mut frame.planes) {
        if !builder.add_plane(plane.fd, plane.offset, plane.stride) {
            anyhow::bail!("too many planes for a dmabuf");
        }
    }
    builder
        .build()
        .ok_or_else(|| anyhow::anyhow!("the frame did not describe a complete buffer"))
}

/// Queue a renderer-side wait for a shell frame's rendering fence.
///
/// The fence is a `sync_file`: it becomes readable when WebKit's GPU work has
/// finished writing the buffer. Reading the buffer before then is the tear
/// explicit sync exists to prevent, and waiting on the compositor's own thread
/// would stall the whole desktop on one page's paint. So the fence is handed
/// to the renderer that is about to copy the buffer: Vulkan imports the fd
/// into a semaphore the copy's submission waits on, and GLES inserts the wait
/// before the copy's commands with `eglWaitSync`.
///
/// Returning `Err` is not a reason to copy anyway -- the caller keeps the
/// previous frame on screen and gives this WebKit buffer back unpresented.
pub(crate) fn wait_for_frame_fence<R>(renderer: &mut R, fence: OwnedFd) -> Result<(), String>
where
    R: smithay::backend::renderer::Renderer,
{
    let sync = smithay::backend::renderer::sync::SyncPoint::from(
        viewport_vulkan::sync::SyncFile::new(fence),
    );
    renderer.wait(&sync).map_err(|error| format!("{error:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Drive `budget` over a list of offsets from a fixed start.
    fn run(offsets: &[Duration]) -> Vec<Recovery> {
        let start = Instant::now();
        let mut restarts = 0;
        let mut window = None;
        offsets
            .iter()
            .map(|offset| budget(&mut restarts, &mut window, start + *offset))
            .collect()
    }

    #[test]
    fn a_first_crash_is_restarted() {
        assert_eq!(run(&[Duration::ZERO]), vec![Recovery::Restart(1)]);
    }

    #[test]
    fn a_page_that_cannot_load_is_given_up_on() {
        // A shell that throws during startup crashes as fast as it can be
        // spawned. Without the limit that is an infinite loop that forks.
        let burst: Vec<_> = (0..RESTART_LIMIT + 2)
            .map(|n| Duration::from_millis(u64::from(n) * 100))
            .collect();
        let outcome = run(&burst);
        assert_eq!(
            outcome[..RESTART_LIMIT as usize],
            (1..=RESTART_LIMIT)
                .map(Recovery::Restart)
                .collect::<Vec<_>>()
        );
        assert!(matches!(
            outcome[RESTART_LIMIT as usize],
            Recovery::GiveUp(_)
        ));
    }

    #[test]
    fn crashes_spread_out_never_use_up_the_budget() {
        // A desktop up for a week that has crashed once a day is healthy. A
        // plain counter would give up on it on the sixth day.
        let spread: Vec<_> = (0..20)
            .map(|n| RESTART_WINDOW * (n + 1) + Duration::from_secs(1))
            .collect();
        assert!(run(&spread)
            .iter()
            .all(|outcome| *outcome == Recovery::Restart(1)));
    }

    #[test]
    fn a_quiet_spell_starts_the_run_over() {
        // Four crashes, then quiet, then four more: eight in total, which a
        // plain counter would have given up on.
        let mut offsets: Vec<_> = (0..4).map(Duration::from_secs).collect();
        offsets.extend((0..4).map(|n| RESTART_WINDOW + Duration::from_secs(n + 10)));
        let outcome = run(&offsets);
        assert_eq!(
            outcome,
            vec![
                Recovery::Restart(1),
                Recovery::Restart(2),
                Recovery::Restart(3),
                Recovery::Restart(4),
                Recovery::Restart(1),
                Recovery::Restart(2),
                Recovery::Restart(3),
                Recovery::Restart(4),
            ]
        );
    }

    #[test]
    fn a_termination_asked_for_is_not_a_crash() {
        // Something wanted the process gone; restarting would fight it.
        assert!(!Termination::TerminatedByApi.is_recoverable());
        assert!(Termination::Crashed.is_recoverable());
        assert!(Termination::ExceededMemoryLimit.is_recoverable());
    }

    fn motion(x: f64) -> Command {
        Command::PointerMotion {
            time: 0,
            x,
            y: 0.0,
            modifiers: 0,
        }
    }

    /// A droppable fixed-size command, for filling the queue past its ceiling.
    fn key(keycode: u32) -> Command {
        Command::KeyboardKey {
            time: 0,
            keycode,
            keysym: 0,
            pressed: true,
            modifiers: 0,
        }
    }

    #[test]
    fn pointer_motion_coalesces_to_the_newest() {
        // A stalled web process must not accumulate one entry per motion
        // event: only the latest position before the next event matters.
        let mut queue = Queue::default();
        for i in 0..100 {
            queue.push(motion(i as f64));
        }
        let drained = queue.drain();
        assert_eq!(drained.len(), 1);
        assert!(matches!(drained[0], Command::PointerMotion { x: 99.0, .. }));
    }

    #[test]
    fn a_button_seals_the_motion_before_it() {
        // The motion happened before the press, so it must be delivered
        // before it even though it was coalesced.
        let mut queue = Queue::default();
        queue.push(motion(1.0));
        queue.push(Command::PointerButton {
            time: 0,
            x: 0.0,
            y: 0.0,
            button: 0x110,
            pressed: true,
            modifiers: 0,
        });
        queue.push(motion(2.0));
        let drained = queue.drain();
        assert_eq!(drained.len(), 3);
        assert!(matches!(drained[0], Command::PointerMotion { x: 1.0, .. }));
        assert!(matches!(drained[1], Command::PointerButton { .. }));
        assert!(matches!(drained[2], Command::PointerMotion { x: 2.0, .. }));
    }

    #[test]
    fn motion_and_axis_do_not_evict_each_other() {
        let mut queue = Queue::default();
        queue.push(motion(1.0));
        queue.push(Command::PointerAxis {
            time: 0,
            x: 0.0,
            y: 0.0,
            dx: 0.0,
            dy: 3.0,
            precise: false,
            modifiers: 0,
        });
        let drained = queue.drain();
        assert_eq!(drained.len(), 2);
        assert!(drained
            .iter()
            .any(|command| matches!(command, Command::PointerMotion { .. })));
        assert!(drained
            .iter()
            .any(|command| matches!(command, Command::PointerAxis { .. })));
    }

    #[test]
    fn the_message_mailbox_drops_the_oldest_rather_than_growing_without_bound() {
        let mailbox = Arc::new(Mutex::new(Mailbox::default()));
        let mut sink = Messages(mailbox.clone());
        for i in 0..MAX_MAILBOX_MESSAGES + 10 {
            sink.message(&format!("m{i}"));
        }
        let held = mailbox.lock().unwrap();
        assert_eq!(held.messages.len(), MAX_MAILBOX_MESSAGES);
        // The ten oldest went; the newest stayed.
        assert_eq!(held.messages.front().map(String::as_str), Some("m10"));
        assert_eq!(
            held.messages.back().map(String::as_str),
            Some(format!("m{}", MAX_MAILBOX_MESSAGES + 9).as_str())
        );
        assert_eq!(held.dropped, 10);
    }

    /// A post larger than the byte budget is dropped rather than queued, and
    /// what still fits is kept.
    #[test]
    fn a_runaway_post_queue_is_bounded_in_bytes() {
        let mut queue = Queue::default();
        let big = "x".repeat(MAX_QUEUE_BYTES * 3 / 4);
        queue.push(Command::Post(big.clone()));
        queue.push(Command::Post(big.clone())); // over the bytes: dropped
        queue.push(Command::Post("small".to_owned()));
        assert!(
            queue.post_bytes <= MAX_QUEUE_BYTES,
            "{} post bytes",
            queue.post_bytes
        );
        assert_eq!(queue.dropped, 1);
        assert_eq!(queue.drain().len(), 2);
        assert_eq!(queue.post_bytes, 0, "draining releases the budget");
    }

    /// The byte budget only knows about posts, so the droppable fixed-size
    /// commands have their own entry ceiling. A stuck web thread cannot be
    /// made to hold input without bound either; the lifecycle commands whose
    /// loss is permanent are exempt from the ceiling and have their own test.
    #[test]
    fn the_command_queue_has_an_entry_ceiling() {
        let mut queue = Queue::default();
        for _ in 0..MAX_QUEUE_ENTRIES + 10 {
            queue.push(key(0));
        }
        assert!(queue.entries() <= MAX_QUEUE_ENTRIES);
        assert_eq!(queue.dropped, 10);
        assert_eq!(queue.commands.len(), MAX_QUEUE_ENTRIES);
    }

    /// A coalesced pointer motion is sealed -- pushed in order -- by whatever
    /// command follows it. The seal is a push like any other and has to pay
    /// the same budget: without the check each motion/key pair grew the
    /// queue by one entry for as long as the web thread stayed behind.
    #[test]
    fn sealing_a_coalesced_motion_cannot_outgrow_the_entry_ceiling() {
        let mut queue = Queue::default();
        for _ in 0..MAX_QUEUE_ENTRIES {
            queue.push(key(0));
        }
        assert_eq!(queue.commands.len(), MAX_QUEUE_ENTRIES);

        for _ in 0..MAX_QUEUE_ENTRIES * 2 {
            queue.push(Command::PointerMotion {
                time: 0,
                x: 0.0,
                y: 0.0,
                modifiers: 0,
            });
            queue.push(key(1));
            assert!(
                queue.entries() <= MAX_QUEUE_ENTRIES,
                "{} entries",
                queue.entries()
            );
            assert!(
                queue.commands.len() <= MAX_QUEUE_ENTRIES,
                "{} commands",
                queue.commands.len()
            );
        }
    }

    /// The overflow valve covers input and page events only. The rest is
    /// lifecycle and buffer accounting whose loss is permanent: a dropped
    /// `Restart` is a shell page that never comes back, a dropped
    /// `Done`/`Release` is a buffer gone from WebKit's pool and a frame clock
    /// that never advances again, a dropped `Quit` is a web thread left
    /// detached. So a full queue still takes them — in order — and drops only
    /// what the web thread can stand to lose.
    #[test]
    fn a_full_queue_still_takes_lifecycle_and_frame_commands() {
        let token = || unsafe { FrameToken::from_ptr(std::ptr::null_mut(), 0) };
        let mut queue = Queue::default();
        for _ in 0..MAX_QUEUE_ENTRIES {
            queue.push(key(0));
        }
        queue.push(Command::Quit);
        queue.push(Command::Restart);
        queue.push(Command::Load("file:///new".to_owned()));
        queue.push(Command::Reload);
        queue.push(Command::Resize(800, 600));
        queue.push(Command::Done(token()));
        queue.push(Command::Release(token()));
        // …and one droppable command past the ceiling is still dropped.
        queue.push(key(2));
        assert_eq!(queue.dropped, 1);

        let drained = queue.drain();
        assert_eq!(drained.len(), MAX_QUEUE_ENTRIES + 7);
        let tail = &drained[MAX_QUEUE_ENTRIES..];
        assert!(matches!(tail[0], Command::Quit));
        assert!(matches!(tail[1], Command::Restart));
        assert!(matches!(tail[2], Command::Load(ref url) if url == "file:///new"));
        assert!(matches!(tail[3], Command::Reload));
        assert!(matches!(tail[4], Command::Resize(800, 600)));
        assert!(matches!(tail[5], Command::Done(_)));
        assert!(matches!(tail[6], Command::Release(_)));
    }

    /// The compositor cannot wait for a fence it never received. A frame's
    /// fence has to survive the callback and the mailbox, or the import path
    /// reads a buffer WebKit may still be painting into.
    #[test]
    fn a_frames_fence_is_carried_into_the_mailbox() {
        use viewport_web::Plane;

        let mailbox = Arc::new(Mutex::new(Mailbox::default()));
        let mut frames = Frames(mailbox.clone());
        let plane: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let fence: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();

        let frame = Frame {
            planes: vec![Plane {
                fd: plane,
                offset: 0,
                stride: 4,
            }],
            format: Fourcc::Argb8888 as u32,
            modifier: 0,
            width: 1,
            height: 1,
            fence: Some(fence),
        };

        assert!(frames.frame(frame, unsafe {
            FrameToken::from_ptr(std::ptr::null_mut(), 0)
        }));

        let mailbox = mailbox.lock().unwrap();
        assert!(
            mailbox
                .frame
                .as_ref()
                .and_then(|pending| pending.fence.as_ref())
                .is_some(),
            "the fence did not survive into the mailbox"
        );
    }

    /// The race the generation stamps: the compositor takes a frame out of the
    /// mailbox, the web process dies, and only then do the frame's `Done` and
    /// `Release` reach the web thread. `Crashes::terminated` has already run
    /// and found the mailbox empty of this frame, so without the stamp the web
    /// thread would hand the dead process's buffer back to the shim. With one,
    /// the generation the token was minted under no longer matches and the
    /// commands are dropped — the same verdict the crash handler gives the
    /// frames it can still see.
    #[test]
    fn a_frame_taken_before_the_crash_is_not_released_after_it() {
        let generation = FrameGeneration::default();
        let token = unsafe { FrameToken::from_ptr(std::ptr::null_mut(), generation.current()) };
        assert!(token_is_live(&token, &generation));

        generation.bump(); // what `Crashes::terminated` does
        assert!(
            !token_is_live(&token, &generation),
            "a pre-crash token must not be handed to the shim"
        );

        // A frame minted by the replacement process is fine — the stamp
        // retires the dead process's buffers, not every buffer ever.
        let fresh = unsafe { FrameToken::from_ptr(std::ptr::null_mut(), generation.current()) };
        assert!(token_is_live(&fresh, &generation));
    }

    /// The crash handler's own sweep: frames still in the mailbox go without
    /// being handed back, and the generation moves on so the ones already
    /// taken go with them.
    #[test]
    fn the_crash_retires_the_frames_it_cannot_hand_back() {
        use viewport_web::Plane;

        let mailbox = Arc::new(Mutex::new(Mailbox::default()));
        let generation = FrameGeneration::default();
        let minted = generation.current();
        let mut frames = Frames(mailbox.clone());

        let plane: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let frame = Frame {
            planes: vec![Plane {
                fd: plane,
                offset: 0,
                stride: 4,
            }],
            format: Fourcc::Argb8888 as u32,
            modifier: 0,
            width: 1,
            height: 1,
            fence: None,
        };
        // A second frame supersedes the first, so one token is current and one
        // is stale — both belong to the dying process.
        assert!(frames.frame(frame, unsafe {
            FrameToken::from_ptr(std::ptr::null_mut(), minted)
        }));
        let plane: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let frame = Frame {
            planes: vec![Plane {
                fd: plane,
                offset: 0,
                stride: 4,
            }],
            format: Fourcc::Argb8888 as u32,
            modifier: 0,
            width: 1,
            height: 1,
            fence: None,
        };
        assert!(frames.frame(frame, unsafe {
            FrameToken::from_ptr(std::ptr::null_mut(), minted)
        }));

        let mut crashes = Crashes(mailbox.clone(), generation.clone());
        crashes.terminated(Termination::Crashed);

        assert_ne!(
            generation.current(),
            minted,
            "the crash must retire the tokens already taken"
        );
        let held = mailbox.lock().unwrap();
        assert!(held.frame.is_none(), "the undrawn frame was dropped");
        assert!(held.stale.is_empty(), "the stale frames were dropped");
        assert!(held.terminated.is_some());
    }

    /// The frame's plane fds are moved into the dmabuf, not duplicated again —
    /// `render_frame` already owned them — and the fence stays with the frame
    /// for the caller to move out afterwards.
    #[test]
    fn the_frames_plane_fds_move_into_the_dmabuf() {
        use smithay::backend::allocator::Buffer as _;
        use viewport_web::Plane;

        let plane: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let fence: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let mut frame = Frame {
            planes: vec![Plane {
                fd: plane,
                offset: 0,
                stride: 4,
            }],
            format: Fourcc::Argb8888 as u32,
            modifier: 0,
            width: 1,
            height: 1,
            fence: Some(fence),
        };
        let dmabuf = to_dmabuf(&mut frame).expect("the frame describes a buffer");
        assert_eq!(dmabuf.width(), 1);
        assert!(frame.planes.is_empty(), "the planes were moved, not copied");
        assert!(
            frame.fence.is_some(),
            "the fence is still the frame's to move"
        );
    }

    /// A frame whose size cannot exist is refused instead of wrapped: the
    /// `u32 as i32` cast would go negative, and the damage and geometry built
    /// from it would describe rectangles that are not there. Same class as the
    /// shell-supplied dimensions FIXES 5/6 fixed, on the engine's own path.
    #[test]
    fn a_frame_of_impossible_size_is_refused() {
        use viewport_web::Plane;

        let build = |width: u32, height: u32| Frame {
            planes: vec![Plane {
                fd: std::fs::File::open("/dev/null").unwrap().into(),
                offset: 0,
                stride: 4,
            }],
            format: Fourcc::Argb8888 as u32,
            modifier: 0,
            width,
            height,
            fence: None,
        };
        assert!(to_dmabuf(&mut build(0, 1)).is_err());
        assert!(to_dmabuf(&mut build(1, 0)).is_err());
        assert!(to_dmabuf(&mut build(i32::MAX as u32 + 1, 1)).is_err());
        assert!(to_dmabuf(&mut build(1, i32::MAX as u32 + 1)).is_err());
        assert!(to_dmabuf(&mut build(1, 1)).is_ok());
    }
}
