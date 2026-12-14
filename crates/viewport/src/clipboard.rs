// SPDX-License-Identifier: GPL-3.0-or-later
//
// What was copied, kept.
//
// A Wayland selection is not a buffer anywhere: it is an offer from the client
// that owns it, and the data only exists while that client is running. Close
// the terminal you copied from and the clipboard is empty — which is why every
// desktop grows a clipboard manager, and why one is usually a second daemon
// holding a data-control connection open.
//
// The compositor is already that daemon. It brokers `wl_data_device`, the
// primary selection and `wlr-data-control`, so every selection on the session
// passes through it, and keeping the last few is a matter of reading what is
// already being offered rather than of standing up a client to do it.
//
// Text only, and only the clipboard. Recording the primary selection would
// mean an entry for every word dragged over with a mouse, and images are
// megabytes each with nowhere to draw them — a shell picker shows lines.
//
// Reading and writing both happen on threads, because both ends of a selection
// are a pipe to another process. A client that offers the clipboard and then
// stops reading its end would otherwise stall the compositor for as long as it
// felt like it.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use smithay::reexports::rustix::event::{poll, PollFd, PollFlags, Timespec};
use smithay::reexports::rustix::fs::{fcntl_setfl, OFlags};
use smithay::reexports::rustix::io::Errno;

use viewport_ipc::event::ClipboardEntry;

/// The largest entry kept.
///
/// A clipboard holds what a person copied, and what a person copied fits on a
/// screen. This is generous for that and small enough that a run of them costs
/// nothing; a client that offers a hundred megabytes of text is offering
/// something nobody is going to paste into a picker.
pub(crate) const MAX_BYTES: usize = 256 * 1024;

/// How much of an entry's text the shell is shown.
///
/// The picker draws one line per row and cuts each entry to four thousand
/// characters of its own (`data/shell/clipboard.js`), and `clipboard.paste`
/// names an `id` this compositor serves from the text it kept — so the rest
/// of a long entry was put on the wire for nobody. At [`MAX_BYTES`] an entry
/// that is a whole copy of a large file made one `clipboard.history` message
/// 6.25 MiB for the default history, six times the control socket's backlog
/// before the client has fallen behind at all; a preview this size keeps the
/// whole message around a hundred kilobytes.
pub(crate) const PREVIEW_BYTES: usize = 4096;

/// The start of an entry, as the shell is shown it.
///
/// [`PREVIEW_BYTES`] is a byte count and the text is UTF-8, so the cut is
/// backed up to the nearest character boundary: a preview that ended in half a
/// character would draw as a replacement mark at the end of every long row.
pub(crate) fn preview(text: &str) -> String {
    if text.len() <= PREVIEW_BYTES {
        return text.to_owned();
    }
    let mut end = PREVIEW_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// How many entries are kept unless the configuration says otherwise.
const DEFAULT_LIMIT: usize = 25;

/// The most entries the history keeps, whatever the configuration says.
///
/// `config.clipboard_history` refuses anything above this at the control
/// socket, but the configuration file and the `settings.json` overlay reach
/// [`Clipboard::set_limit`] without passing that check. The ceiling is applied
/// there as well rather than trusting the caller: a file saying `usize::MAX`
/// otherwise turned trimming off for the whole session.
pub(crate) const MAX_ENTRIES: usize = 10_000;

/// The most text the history keeps in total.
///
/// The entry limit alone does not bound memory: ten thousand entries of the
/// 256 KiB that [`MAX_BYTES`] allows is two and a half gigabytes of compositor
/// RSS. That is retained text — what a paste out of the history can serve —
/// and it is not what the shell is sent: [`preview_entries`] cuts each entry
/// to [`PREVIEW_BYTES`] before it crosses, so the wire cost is bounded
/// separately from what is kept. Two megabytes is far more than a picker a
/// person scrolls through, and it holds eight full-size entries — the same
/// ceiling, for the same reason, as the notification history keeps.
const MAX_HISTORY_BYTES: usize = 2 * 1024 * 1024;

/// The mime types this will take, in the order they are preferred.
///
/// UTF-8 first, then the untyped one — which is Latin-1 by the letter of the
/// specification and UTF-8 in practice everywhere — then the two X11 spellings
/// that come through XWayland.
const TEXT_MIMES: &[&str] = &[
    "text/plain;charset=utf-8",
    "text/plain;charset=UTF-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

/// What a reader thread sends back.
#[derive(Debug)]
pub enum Message {
    /// A selection, read to the end.
    Copied(String),
}

/// Who owns the selection the compositor has set.
///
/// The compositor sets one for two unrelated reasons, and what to do when a
/// client asks for the data is different in each: an X client's selection is
/// fetched back through the X connection, and the compositor's own is text it
/// is already holding. Before this there was one server-side selection and no
/// way to tell them apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// An X client owns it. The bytes come back through the XWM.
    Xwayland,
    /// The compositor owns it, because something was pasted out of the
    /// history.
    History,
}

/// Who the seat says is holding the selection the compositor set.
///
/// A third state, because the seat's user data cannot describe everything:
/// `Owner` is only installed for a selection the compositor set itself, so a
/// selection a Wayland client owns has no user data at all. Both sides of a
/// selection turn on telling those apart — an X client's news may replace, or
/// clear, its own offer and nothing else — and the classification is written
/// out here rather than at each call site because one of them has to answer
/// for a value the compositor cannot account for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holder {
    /// The compositor's own offer: the history, or a paste out of it through
    /// a data-control manager. The bytes are already in memory.
    History,
    /// An X client's, fetched back over the X connection.
    Xwayland,
    /// A Wayland client's own source, or nobody at all. There is no
    /// compositor-side offer to serve and none to drop.
    Client,
}

impl Holder {
    /// Which holder `user_data` describes.
    ///
    /// `None` is the ordinary case rather than an error: a client set the
    /// selection itself, so there is no owner of the compositor's to name.
    /// It is also what any selection this build cannot account for looks
    /// like, and that is deliberately the client's answer — a claim the
    /// compositor cannot name is one it must not serve from memory it does
    /// not hold, and must not retract on somebody else's behalf. Treating the
    /// two the same way is also what stops an unfamiliar value from being a
    /// panic in the middle of a paste.
    pub fn of(user_data: Option<&Owner>) -> Self {
        match user_data {
            Some(Owner::History) => Holder::History,
            Some(Owner::Xwayland) => Holder::Xwayland,
            None => Holder::Client,
        }
    }
}

/// Whether the offer the seat is making has to be withdrawn, because the
/// history behind it has nothing left to serve.
///
/// Only the compositor's own offer is this end's to take away: a selection an
/// X client or a Wayland client owns is theirs, and a history entry a person
/// picked keeps its offer as long as the history still holds a text. What is
/// left is the case this exists for — six text mimes advertised, Xwayland
/// routing X11 pastes at this end, and no bytes behind either of them, so
/// every paste succeeds against an offer that answers nothing.
pub fn retract_needed(holder: Holder, clipboard: &Clipboard) -> bool {
    holder == Holder::History && clipboard.paste_text().is_none()
}

/// The history, and the current entry.
pub struct Clipboard {
    /// Newest first, which is the order a picker shows them in.
    entries: Vec<ClipboardEntry>,
    /// The next id. Ids are never reused within a session, so a picker's
    /// answer cannot land on an entry that has since moved.
    next: u32,
    limit: usize,
    /// What the compositor put on the clipboard itself, so the selection it
    /// caused is not recorded as a new copy — without this, pasting from the
    /// picker moves that entry to the top and the history slowly becomes one
    /// entry repeated.
    ///
    /// This is the paste mark, and it lives exactly as long as the offer it
    /// belongs to: `offer_made` when the compositor makes one, `offer_ended`
    /// when the seat's selection becomes somebody else's. A capture landing in
    /// between is not the end of it — see `record`.
    ours: Option<String>,
    reader: Option<smithay::reexports::calloop::channel::Sender<Message>>,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            next: 1,
            limit: DEFAULT_LIMIT,
            ours: None,
            reader: None,
        }
    }
}

impl Clipboard {
    /// Where a reader thread's answer goes. Called once, from the event loop.
    pub fn attach(&mut self, reader: smithay::reexports::calloop::channel::Sender<Message>) {
        self.reader = Some(reader);
    }

    /// How many entries to keep. Zero turns the history off and empties it,
    /// which is what a configuration that does not want one asks for.
    pub fn set_limit(&mut self, limit: usize) {
        // The configuration file and the `settings.json` overlay reach this
        // without the control socket's ceiling, so it is applied here as well:
        // a file saying `usize::MAX` used to turn trimming off for the session.
        self.limit = limit.min(MAX_ENTRIES);
        if self.limit == 0 {
            // Nothing is kept, read back, or served while the history is off:
            // a paste mark left behind would keep serving a text the
            // configuration has asked to forget.
            self.ours = None;
        }
        self.trim();
    }

    pub fn enabled(&self) -> bool {
        self.limit > 0
    }

    /// The limit actually in force, clamps included.
    ///
    /// What `config.clipboard_history` reports back has to be this rather than
    /// what the file asked for: a clamped limit the panel drew as something
    /// else is a switch showing a position it does not hold.
    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn entries(&self) -> &[ClipboardEntry] {
        &self.entries
    }

    /// What the shell is told the history holds.
    ///
    /// A preview of each entry rather than the entry itself. A picker draws
    /// one line per row and would cut the rest off anyway, while a paste out
    /// of it names an `id` that this side answers with the text it kept — so
    /// sending the whole of every entry was up to [`MAX_BYTES`] each on the
    /// wire, 6.25 MiB for a default history, for a message the compositor
    /// sends every time somebody presses copy.
    pub fn preview_entries(&self) -> Vec<ClipboardEntry> {
        self.entries
            .iter()
            .map(|entry| ClipboardEntry {
                id: entry.id,
                text: preview(&entry.text),
            })
            .collect()
    }

    /// The mime type to ask for, out of what a source offers.
    ///
    /// `None` for a selection with no text in it at all — an image, a file
    /// list, an application's own private type — which is not an error and not
    /// worth a log line: a screenshot tool puts one on the clipboard every
    /// time it runs.
    pub fn text_mime(offered: &[String]) -> Option<String> {
        TEXT_MIMES.iter().find_map(|wanted| {
            offered
                .iter()
                .find(|mime| mime.eq_ignore_ascii_case(wanted))
                // MIME names are case-insensitive, but the Wayland receive
                // request carries a string the source offered. Return that
                // exact spelling rather than our canonical equivalent.
                .cloned()
        })
    }

    /// Start reading a selection somebody just made.
    ///
    /// The pipe's write end goes to the client, which fills it and closes it;
    /// this end is read to EOF on a thread. Nothing here waits: a client is
    /// under no obligation to write promptly, and several write nothing at all
    /// until they are asked twice.
    pub fn capture(&self, read: std::os::unix::io::OwnedFd) {
        let Some(reader) = self.reader.clone() else {
            return;
        };
        // A client can offer a selection as often as it likes, and each offer
        // is a pipe it may never write to. Past a handful in flight the new
        // one is dropped rather than allowed to pin another thread and fd.
        let Some(live) = LiveThread::acquire(LiveKind::Reader) else {
            tracing::warn!("too many clipboard reads in flight; dropping this copy");
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("clipboard".to_owned())
            .spawn(move || {
                let _live = live;
                let mut file = std::fs::File::from(read);
                let Some(text) = read_selection(&mut file, Instant::now() + TRANSFER_TIMEOUT)
                else {
                    tracing::warn!("could not read the clipboard; dropping this copy");
                    return;
                };
                let _ = reader.send(Message::Copied(text));
            });
        if let Err(e) = spawned {
            tracing::warn!("could not read the clipboard: {e}");
        }
    }

    /// Record what a reader thread came back with.
    ///
    /// Returns whether the history changed, so the caller knows whether the
    /// shell has anything new to be told.
    pub fn record(&mut self, text: String) -> bool {
        if self.limit == 0 {
            // The history is off, so nothing is kept — and a paste mark from
            // before it was turned off must not survive to be served.
            self.ours = None;
            return false;
        }
        // Whitespace alone is what a double-click on an empty line offers, and
        // an entry a picker draws as a blank row is one nobody can choose on
        // purpose.
        if text.trim().is_empty() {
            return false;
        }
        // The text the compositor's own offer is already serving. Smithay
        // never reads that selection back — it reports only a client-set one —
        // so this is a client that copied the text the offer carries: the
        // entry is already at the top of the history, where `take` put it, and
        // recording it again would report a change the shell already has.
        //
        // Nothing else here touches the mark. A capture is not the end of the
        // offer: it was requested from `new_selection` an idle earlier and
        // read back on a thread, so the selection it describes may be one a
        // client set *before* the paste. Retiring the mark on it left the
        // offer the seat was still advertising serving the newest entry
        // instead of the text the user chose. The offer ends where the
        // selection is replaced — `offer_ended`, from the selection handlers.
        if self.ours.as_deref() == Some(text.as_str()) {
            return false;
        }
        // Copying the same thing twice moves it to the top rather than filling
        // the history with it. Several applications set the selection more
        // than once for one copy — a browser does it as the page settles — and
        // without this a single ^C fills a quarter of the list. The entry keeps
        // its id: a picker still holding that id must land on the same entry,
        // now at the top, rather than on a fresh one it has never seen.
        if let Some(index) = self.entries.iter().position(|entry| entry.text == text) {
            if index == 0 {
                // Already the newest entry: nothing moved, so nothing to
                // announce. Returning `true` here sent the whole history to
                // the shell on every repeated identical copy.
                return false;
            }
            let entry = self.entries.remove(index);
            self.entries.insert(0, entry);
            return true;
        }

        let id = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        self.entries.insert(0, ClipboardEntry { id, text });
        self.trim();
        true
    }

    /// The text of one entry, moved to the top because it has just been used.
    ///
    /// A picker's answer is what somebody chose, so it becomes the newest
    /// thing copied — which is what the next paste will find and what every
    /// clipboard manager does.
    pub fn take(&mut self, id: u32) -> Option<String> {
        let index = self.entries.iter().position(|entry| entry.id == id)?;
        let entry = self.entries.remove(index);
        let text = entry.text.clone();
        self.entries.insert(0, entry);
        self.ours = Some(text.clone());
        Some(text)
    }

    /// The compositor is offering the history as the selection now.
    ///
    /// An offer serves the text `take` marked — a picker's answer, which is at
    /// the top of the history by then — and the newest entry otherwise,
    /// because a copy a remote session made fills the history without anybody
    /// picking it. A mark naming anything else is tied to an offer that is
    /// gone, and leaving it would answer a paste with text this offer does not
    /// carry.
    pub fn offer_made(&mut self) {
        let newest = self.entries.first().map(|entry| entry.text.as_str());
        if newest != self.ours.as_deref() {
            self.ours = None;
        }
    }

    /// The compositor is not the selection's owner any more: its offer is gone,
    /// and the mark that belongs to it goes with it.
    ///
    /// Called where the selection is replaced — a client's copy, an X client's,
    /// a client giving it up, a clipboard manager setting one — rather than
    /// where a capture of one lands. That capture arrives an idle and a reader
    /// thread later and may describe the selection from *before* the paste.
    pub fn offer_ended(&mut self) {
        self.ours = None;
    }

    /// What a client pasting from the compositor's own selection is handed.
    pub fn current(&self) -> Option<String> {
        self.ours.clone()
    }

    /// The text a paste out of the compositor's own selection is served.
    ///
    /// `ours` is the entry a picker handed over. A selection the compositor
    /// took because a remote session copied fills the history but not that
    /// field, so the newest entry is the fallback — otherwise a local paste
    /// after a remote copy had nothing to serve. A cleared history has
    /// neither, and that is a client that gets its pipe closed rather than a
    /// stall.
    pub fn paste_text(&self) -> Option<String> {
        self.current()
            .or_else(|| self.entries.first().map(|entry| entry.text.clone()))
    }

    /// Forget everything. What somebody asks for after copying a password.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.ours = None;
    }

    /// Forget one entry.
    pub fn remove(&mut self, id: u32) -> bool {
        let index = match self.entries.iter().position(|entry| entry.id == id) {
            Some(index) => index,
            None => return false,
        };
        let entry = self.entries.remove(index);
        // Forgetting the entry a paste came from retires its paste mark: the
        // text is no longer in the history, so a paste must not keep serving
        // it, and re-copying it afterwards is a fresh copy.
        if self.ours.as_deref() == Some(entry.text.as_str()) {
            self.ours = None;
        }
        true
    }

    fn trim(&mut self) {
        // Newest first, so truncating the end drops the oldest.
        self.entries.truncate(self.limit);
        // The count is not the whole bound: an entry may be `MAX_BYTES` long,
        // so a large limit alone would still let the history hold gigabytes.
        // The byte cap is on that retained text; what `clipboard.history`
        // sends is the previews `preview_entries` cuts, bounded separately.
        let mut bytes: usize = self.entries.iter().map(|entry| entry.text.len()).sum();
        while bytes > MAX_HISTORY_BYTES && self.entries.len() > 1 {
            // The entry just copied is always kept: it is the one a paste is
            // about to read, and `MAX_BYTES` keeps it well under the budget.
            let Some(oldest) = self.entries.pop() else {
                break;
            };
            bytes -= oldest.text.len();
        }
        // An entry the trim drops is forgotten like any other: if the paste
        // came from it, the paste mark goes with it.
        if let Some(ours) = &self.ours {
            if !self.entries.iter().any(|entry| &entry.text == ours) {
                self.ours = None;
            }
        }
    }
}

/// The mime types the compositor offers when it owns the clipboard.
///
/// Every spelling it can answer, because a client asks for one of them and
/// takes silence for an empty clipboard: GTK asks for
/// `text/plain;charset=utf-8`, a terminal often asks for `text/plain`, and
/// XWayland asks for `UTF8_STRING`.
pub fn offered_mimes() -> Vec<String> {
    TEXT_MIMES.iter().map(|mime| (*mime).to_owned()).collect()
}

/// How many clipboard reader and writer threads may be live at once.
///
/// Both are started from a client's request and both block on a pipe the other
/// end controls: a client that offers a selection and never writes, or asks to
/// paste and never reads, would otherwise leave one thread and one fd per
/// request behind. They are separate budgets so a run of stalled offers cannot
/// starve the pastes the session is waiting on, and vice versa. Eight is far
/// more than a desktop does at once.
const MAX_READERS: usize = 8;
const MAX_WRITERS: usize = 8;

/// How long one transfer may stall before its thread gives its slot back.
///
/// Without this the budget was a permanent cap as well as a bound: eight
/// clients that each offered a selection and then kept the pipe open without
/// writing left every later copy dropped for the rest of the session. Ten
/// seconds is long enough for a slow but real source to finish and short
/// enough that a stuck one cannot hold the clipboard hostage.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(10);

static LIVE_READERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static LIVE_WRITERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[derive(Clone, Copy)]
enum LiveKind {
    Reader,
    Writer,
}

/// A slot in one of the [`LIVE_READERS`]/[`LIVE_WRITERS`] budgets, released
/// when the thread that holds it ends.
struct LiveThread {
    counter: &'static std::sync::atomic::AtomicUsize,
}

impl LiveThread {
    fn acquire(kind: LiveKind) -> Option<Self> {
        let (counter, limit) = match kind {
            LiveKind::Reader => (&LIVE_READERS, MAX_READERS),
            LiveKind::Writer => (&LIVE_WRITERS, MAX_WRITERS),
        };
        if counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1 > limit {
            counter.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        Some(Self { counter })
    }
}

impl Drop for LiveThread {
    fn drop(&mut self) {
        self.counter
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Put a transfer's fd in non-blocking mode, so the poll below is the only
/// place a thread ever waits. The Rustix call is the same one the shell's
/// spawn path uses; if it fails the transfer is dropped, because the deadline
/// below cannot bound a blocking read or write.
fn set_nonblocking(file: &std::fs::File) -> bool {
    fcntl_setfl(file, OFlags::NONBLOCK).is_ok()
}

/// Wait for `events` on `file`, or `false` at `deadline`.
fn wait_for(file: &std::fs::File, events: PollFlags, deadline: Instant) -> bool {
    let mut poll_fds = [PollFd::new(file, events)];
    loop {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        let timeout = Timespec {
            tv_sec: left.as_secs() as i64,
            tv_nsec: i64::from(left.subsec_nanos()),
        };
        match poll(&mut poll_fds, Some(&timeout)) {
            Ok(0) => return false,
            Ok(_) => {
                let ready = poll_fds[0].revents();
                if ready.intersects(PollFlags::ERR | PollFlags::NVAL) {
                    return false;
                }
                // HUP is readiness for both directions: the read below gets
                // EOF, and the write below gets the peer's error. Either is
                // the end of this transfer, not a reason to wait out the
                // whole deadline first.
                return ready.intersects(events | PollFlags::HUP);
            }
            Err(Errno::INTR) => poll_fds[0].clear_revents(),
            Err(_) => return false,
        }
    }
}

/// Read a selection to EOF, or `None` if the source stalls past `deadline`.
fn read_selection(file: &mut std::fs::File, deadline: Instant) -> Option<String> {
    if !set_nonblocking(file) {
        return None;
    }
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if buffer.len() >= MAX_BYTES {
                    buffer.truncate(MAX_BYTES);
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if !wait_for(file, PollFlags::IN, deadline) {
                    // The source stopped mid-transfer. A pipe has no length,
                    // so what it wrote before stalling is all there is; keep
                    // it rather than throwing away a usable copy because the
                    // client never closed its end.
                    break;
                }
            }
            Err(_) => return None,
        }
    }
    // Lossy, deliberately: a truncated read can cut a character in half, and
    // a picker showing one replacement mark is better than an entry
    // silently dropped.
    Some(String::from_utf8_lossy(&buffer).into_owned())
}

/// Write a paste to the client, or `false` if it stalls past `deadline`.
fn write_selection(file: &mut std::fs::File, bytes: &[u8], deadline: Instant) -> bool {
    if !set_nonblocking(file) {
        return false;
    }
    let mut at = 0;
    while at < bytes.len() {
        match file.write(&bytes[at..]) {
            Ok(0) => return false,
            Ok(n) => at += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if !wait_for(file, PollFlags::OUT, deadline) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

/// Hand text to a client that is pasting.
///
/// On a thread, because the other end of this pipe is a program that may not
/// be reading yet: a pipe's buffer is 64 KiB and an entry may be four times
/// that, so the write blocks until the client gets round to it. That is fine
/// on a thread and is a frozen desktop anywhere else.
pub fn serve(text: String, fd: std::os::unix::io::OwnedFd) {
    let Some(live) = LiveThread::acquire(LiveKind::Writer) else {
        tracing::warn!("too many clipboard writers in flight; dropping the paste");
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("clipboard-write".to_owned())
        .spawn(move || {
            let _live = live;
            let mut file = std::fs::File::from(fd);
            // Failure is dropped rather than logged as an error: a client that
            // asks for the selection and exits before reading it closes the
            // pipe, and EPIPE here is that and nothing else. A timeout is the
            // one case worth saying out loud, because it means a client left
            // the clipboard held.
            if !write_selection(
                &mut file,
                text.as_bytes(),
                Instant::now() + TRANSFER_TIMEOUT,
            ) {
                tracing::debug!("clipboard write stalled; dropping this paste");
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("could not hand over the clipboard: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clipboard() -> Clipboard {
        Clipboard::default()
    }

    /// The mime type asked for is the best of what was offered, and a
    /// selection with no text in it is not an error.
    #[test]
    fn the_text_type_is_chosen_out_of_what_was_offered() {
        let mimes =
            |list: &[&str]| -> Vec<String> { list.iter().map(|m| (*m).to_owned()).collect() };
        assert_eq!(
            Clipboard::text_mime(&mimes(&[
                "image/png",
                "text/plain",
                "text/plain;charset=utf-8"
            ])),
            Some("text/plain;charset=utf-8".to_owned())
        );
        assert_eq!(
            Clipboard::text_mime(&mimes(&["text/plain"])),
            Some("text/plain".to_owned())
        );
        // The X11 spellings, which arrive through XWayland.
        assert_eq!(
            Clipboard::text_mime(&mimes(&["UTF8_STRING"])),
            Some("UTF8_STRING".to_owned())
        );
        assert_eq!(
            Clipboard::text_mime(&mimes(&["TEXT/PLAIN;CHARSET=UTF-8"])),
            Some("TEXT/PLAIN;CHARSET=UTF-8".to_owned()),
            "the request must use the spelling the source offered"
        );
        assert_eq!(Clipboard::text_mime(&mimes(&["image/png"])), None);
        assert_eq!(Clipboard::text_mime(&[]), None);
    }

    /// Newest first, and copying the same thing twice moves it rather than
    /// listing it twice — several applications set the selection more than
    /// once for a single copy.
    #[test]
    fn the_newest_copy_is_first_and_duplicates_move() {
        let mut clipboard = clipboard();
        assert!(clipboard.record("one".to_owned()));
        assert!(clipboard.record("two".to_owned()));
        assert_eq!(clipboard.entries()[0].text, "two");

        assert!(clipboard.record("one".to_owned()));
        assert_eq!(clipboard.entries().len(), 2);
        assert_eq!(clipboard.entries()[0].text, "one");
    }

    /// Re-copying the text that is already newest reports no change: nothing
    /// moved, so the caller must not rebroadcast the whole history.
    #[test]
    fn a_duplicate_of_the_newest_entry_reports_no_change() {
        let mut clipboard = clipboard();
        assert!(clipboard.record("one".to_owned()));
        assert!(clipboard.record("two".to_owned()));
        assert!(
            !clipboard.record("two".to_owned()),
            "already newest: no change for the shell to hear about"
        );
        assert_eq!(clipboard.entries().len(), 2);
        assert_eq!(clipboard.entries()[0].text, "two");

        // Moving an older entry back to the top *is* a change.
        assert!(clipboard.record("one".to_owned()));
        assert_eq!(clipboard.entries()[0].text, "one");
    }

    /// Nothing worth showing is not recorded: a picker row that looks empty is
    /// one nobody can choose on purpose.
    #[test]
    fn blank_selections_are_not_history() {
        let mut clipboard = clipboard();
        assert!(!clipboard.record(String::new()));
        assert!(!clipboard.record("   \n\t".to_owned()));
        assert!(clipboard.entries().is_empty());
    }

    /// The limit is a limit, and zero means the feature is off.
    #[test]
    fn the_history_is_bounded_and_can_be_turned_off() {
        let mut clipboard = clipboard();
        clipboard.set_limit(2);
        for text in ["one", "two", "three"] {
            clipboard.record(text.to_owned());
        }
        assert_eq!(clipboard.entries().len(), 2);
        assert_eq!(clipboard.entries()[0].text, "three");

        clipboard.set_limit(0);
        assert!(clipboard.entries().is_empty());
        assert!(!clipboard.record("four".to_owned()));
        assert!(!clipboard.enabled());
    }

    /// An absurd limit is clamped to the same ceiling the control socket
    /// enforces, rather than honoured.
    ///
    /// The configuration file and the `settings.json` overlay reach
    /// `set_limit` without the runtime request's check, so `usize::MAX` there
    /// used to turn trimming off for the session — an entry limit that is no
    /// limit at all.
    #[test]
    fn an_absurd_limit_is_clamped_to_the_same_ceiling() {
        let mut clipboard = clipboard();
        clipboard.set_limit(usize::MAX);
        assert_eq!(clipboard.limit(), MAX_ENTRIES);
        clipboard.set_limit(MAX_ENTRIES + 1);
        assert_eq!(clipboard.limit(), MAX_ENTRIES);
        clipboard.set_limit(50);
        assert_eq!(clipboard.limit(), 50, "a limit under the ceiling is kept");
    }

    /// The history is bounded in bytes, not only in entries.
    ///
    /// An entry may be `MAX_BYTES` long, so ten thousand of them is gigabytes
    /// of compositor RSS. That bound is on the retained text a paste can
    /// serve: what is sent to the shell on every copy is only the previews,
    /// cut to `PREVIEW_BYTES` each (see
    /// `the_history_sent_to_the_shell_is_bounded_but_the_paste_is_not`).
    /// The oldest entries go first, and the one just copied is always kept.
    #[test]
    fn the_history_is_bounded_in_bytes_too() {
        let mut clipboard = clipboard();
        clipboard.set_limit(MAX_ENTRIES);
        let kept = MAX_HISTORY_BYTES / MAX_BYTES;
        let recorded = kept + 3;
        let entry = |n: usize| {
            let mut text = format!("{n:04}");
            text.push_str(&"x".repeat(MAX_BYTES - text.len()));
            text
        };
        for n in 0..recorded {
            assert!(clipboard.record(entry(n)));
        }

        assert_eq!(clipboard.entries().len(), kept);
        let bytes: usize = clipboard.entries().iter().map(|e| e.text.len()).sum();
        assert!(bytes <= MAX_HISTORY_BYTES, "{bytes} bytes kept");
        assert!(
            clipboard.entries()[0]
                .text
                .starts_with(&format!("{:04}", recorded - 1)),
            "the entry just copied is first"
        );
        assert!(
            clipboard.entries()[kept - 1]
                .text
                .starts_with(&format!("{:04}", recorded - kept)),
            "and the oldest over the budget is the one dropped"
        );
    }

    /// Pasting from the picker puts the entry on the clipboard, and the
    /// selection that causes is not recorded as a new copy — or the history
    /// would slowly become one entry repeated.
    #[test]
    fn a_paste_does_not_come_back_as_a_copy() {
        let mut clipboard = clipboard();
        clipboard.record("one".to_owned());
        clipboard.record("two".to_owned());
        let id = clipboard.entries()[1].id;

        assert_eq!(clipboard.take(id).as_deref(), Some("one"));
        assert_eq!(
            clipboard.entries()[0].text,
            "one",
            "and it moves to the top"
        );
        assert_eq!(clipboard.current().as_deref(), Some("one"));

        // While the offer is live the text it carries is the mark, so another
        // identical copy is that offer rather than a new entry — the entry is
        // already at the top, so nothing is lost. It becomes an ordinary copy
        // once the selection changes hands; see
        // `a_replaced_selection_ends_the_paste_mark`.
        assert!(!clipboard.record("one".to_owned()), "our own selection");
        assert_eq!(clipboard.entries().len(), 2);

        clipboard.offer_ended();
        assert!(
            !clipboard.record("one".to_owned()),
            "the same text copied again is already the newest entry, so \
             nothing changed and the shell is told nothing"
        );
        assert_eq!(clipboard.entries().len(), 2);
        // A different copy after the same hand-off is an ordinary copy again.
        assert!(clipboard.record("three".to_owned()));
    }

    /// Forgetting: one entry, or everything, which is what somebody asks for
    /// after copying a password.
    #[test]
    fn entries_can_be_forgotten() {
        let mut clipboard = clipboard();
        clipboard.record("one".to_owned());
        clipboard.record("two".to_owned());
        let id = clipboard.entries()[0].id;
        assert!(clipboard.remove(id));
        assert!(!clipboard.remove(id), "and only once");
        assert_eq!(clipboard.entries().len(), 1);

        clipboard.clear();
        assert!(clipboard.entries().is_empty());
        assert_eq!(clipboard.current(), None);
    }

    /// The mark lives exactly as long as the offer it belongs to, so a copy
    /// that comes back in does not spend it but the selection changing hands
    /// does.
    ///
    /// A capture is not the selection changing hands: it is read back from a
    /// selection a client set an idle earlier, on a thread, and may describe
    /// the selection from before the paste — retiring the mark on it left the
    /// offer the seat still advertises serving the newest entry (see
    /// `a_capture_that_lands_after_the_paste_leaves_the_offer_alone`). What
    /// does end it is somebody else owning the clipboard, which is what
    /// `offer_ended` is told.
    #[test]
    fn a_replaced_selection_ends_the_paste_mark() {
        let mut clipboard = clipboard();
        clipboard.record("one".to_owned());
        clipboard.record("two".to_owned());
        let id = clipboard.entries()[0].id;
        assert_eq!(clipboard.take(id).as_deref(), Some("two"));
        assert_eq!(clipboard.current().as_deref(), Some("two"));

        // A capture of some other copy leaves the mark where it is, and is
        // history like any other copy.
        assert!(clipboard.record("three".to_owned()));
        assert_eq!(clipboard.current().as_deref(), Some("two"));

        // The clipboard changing hands is what ends it — and the same text
        // copied afterwards is then a copy, not a swallowed echo of a paste
        // the compositor is no longer offering.
        clipboard.offer_ended();
        assert_eq!(clipboard.current(), None);
        assert!(clipboard.record("two".to_owned()));
        assert_eq!(clipboard.entries()[0].text, "two");
    }

    /// Forgetting the entry a paste came from retires its paste mark, so a
    /// paste does not keep serving a text the history has forgotten — and
    /// re-copying the same text afterwards is a fresh copy, not a swallowed
    /// echo of our own paste.
    #[test]
    fn forgetting_the_pasted_entry_retires_its_mark() {
        let mut clipboard = clipboard();
        clipboard.record("one".to_owned());
        clipboard.record("two".to_owned());
        let id = clipboard.entries()[0].id;
        assert_eq!(clipboard.take(id).as_deref(), Some("two"));

        assert!(clipboard.remove(id));
        assert_eq!(clipboard.current(), None);
        assert!(clipboard.record("two".to_owned()));
        assert_eq!(clipboard.entries()[0].text, "two");
    }

    /// A capture that lands after the picker's paste does not change what the
    /// live offer serves.
    ///
    /// The capture was read back from the selection a client had *before* the
    /// paste — a thread was already waiting on its pipe — and arrives after
    /// it. Retiring the paste mark on it left the offer the seat still
    /// advertises serving the newest entry rather than the text the user
    /// chose: the client that asks for the selection gets somebody else's
    /// text.
    #[test]
    fn a_capture_that_lands_after_the_paste_leaves_the_offer_alone() {
        let mut clipboard = clipboard();
        clipboard.record("older".to_owned());
        clipboard.record("newer".to_owned());
        let chosen = clipboard.entries()[1].id;
        assert_eq!(clipboard.take(chosen).as_deref(), Some("older"));

        // The copy from before the paste comes back now.
        assert!(clipboard.record("stale".to_owned()), "it is still history");
        assert_eq!(
            clipboard.current().as_deref(),
            Some("older"),
            "the offer serves the entry the picker moved, not what came back late"
        );
        assert_eq!(clipboard.entries()[0].text, "stale");
    }

    /// And a blank one does not either. A double-click on an empty line is a
    /// selection a client set before the paste as much as any other.
    #[test]
    fn a_blank_capture_that_lands_after_the_paste_leaves_the_offer_alone() {
        let mut clipboard = clipboard();
        clipboard.record("two".to_owned());
        let id = clipboard.entries()[0].id;
        assert_eq!(clipboard.take(id).as_deref(), Some("two"));

        assert!(!clipboard.record("   ".to_owned()), "not history");
        assert_eq!(clipboard.current().as_deref(), Some("two"));
    }

    /// An offer made while the mark names the text of an older offer serves the
    /// newest entry instead.
    ///
    /// A copy a remote session makes fills the history without anybody picking
    /// it, so there is no picked entry to serve; the offer carries that copy.
    /// The stale mark would otherwise answer a paste with text this offer does
    /// not carry.
    #[test]
    fn an_offer_serves_the_newest_entry_when_the_mark_names_an_older_one() {
        let mut clipboard = clipboard();
        clipboard.record("one".to_owned());
        clipboard.record("two".to_owned());
        let id = clipboard.entries()[1].id;
        assert_eq!(clipboard.take(id).as_deref(), Some("one"));
        clipboard.offer_made();
        assert_eq!(
            clipboard.current().as_deref(),
            Some("one"),
            "the offer carries the picker's answer"
        );

        // The remote session copies, and the compositor offers that.
        assert!(clipboard.record("remote".to_owned()));
        clipboard.offer_made();
        assert_eq!(
            clipboard.current(),
            None,
            "the mark named an offer that is gone"
        );
        assert_eq!(clipboard.entries()[0].text, "remote");
    }

    /// Turning the history off forgets what is on the clipboard too: with
    /// the limit at zero nothing is kept, read back, or served.
    #[test]
    fn turning_the_history_off_forgets_the_current_paste_too() {
        let mut clipboard = clipboard();
        clipboard.record("two".to_owned());
        let id = clipboard.entries()[0].id;
        assert_eq!(clipboard.take(id).as_deref(), Some("two"));

        clipboard.set_limit(0);
        assert_eq!(clipboard.current(), None);
        assert!(!clipboard.record("two".to_owned()));
        assert!(!clipboard.enabled());
    }

    /// Three distinct copies sit newest first as one list, and ids stay with
    /// their entry as others move around them.
    #[test]
    fn entries_are_listed_newest_first_by_recency() {
        let mut clipboard = clipboard();
        clipboard.record("one".to_owned());
        clipboard.record("two".to_owned());
        clipboard.record("three".to_owned());
        let texts: Vec<&str> = clipboard
            .entries()
            .iter()
            .map(|entry| entry.text.as_str())
            .collect();
        assert_eq!(texts, ["three", "two", "one"]);

        let oldest_id = clipboard.entries()[2].id;
        assert!(clipboard.record("one".to_owned()));
        assert_eq!(clipboard.entries().len(), 3);
        assert_eq!(clipboard.entries()[0].text, "one");
        assert_eq!(clipboard.entries()[0].id, oldest_id);
        assert_eq!(clipboard.entries()[1].text, "three");
        assert_eq!(clipboard.entries()[2].text, "two");
    }

    /// The default limit keeps the documented 25 entries, dropping the
    /// oldest as new copies arrive.
    #[test]
    fn the_default_history_keeps_twenty_five_entries() {
        let mut clipboard = clipboard();
        for n in 0..30 {
            clipboard.record(format!("copy-{n}"));
        }
        assert_eq!(clipboard.entries().len(), 25);
        assert_eq!(clipboard.entries()[0].text, "copy-29");
        assert_eq!(clipboard.entries()[24].text, "copy-5");
    }

    /// The shell is shown the start of an entry, cut on a character boundary
    /// rather than mid-byte, and nothing shorter is touched.
    #[test]
    fn an_entry_is_shown_as_a_preview_of_its_start() {
        assert_eq!(preview("short"), "short");
        assert_eq!(preview(""), "");

        let long = "a".repeat(MAX_BYTES);
        let shown = preview(&long);
        assert_eq!(shown.len(), PREVIEW_BYTES);

        // Two bytes a character, so a cut at `PREVIEW_BYTES` lands in the
        // middle of one: the preview backs up to the boundary instead of
        // leaving half a character to draw as a replacement mark.
        let wide = "é".repeat(PREVIEW_BYTES);
        let shown = preview(&wide);
        assert!(shown.len() <= PREVIEW_BYTES);
        assert_eq!(shown.chars().count(), PREVIEW_BYTES / 2);
        assert!(shown.chars().all(|c| c == 'é'));
    }

    /// What goes on the wire is bounded — the shell is shown a preview of each
    /// entry rather than its text, so a full history costs a hundred kilobytes
    /// instead of the two megabytes the whole texts come to — and the text a
    /// paste serves is still the whole of it.
    #[test]
    fn the_history_sent_to_the_shell_is_bounded_but_the_paste_is_not() {
        // An entry of 80 KiB is twenty previews' worth of text behind each id,
        // and the default twenty-five of them come to two megabytes — inside
        // the history's byte budget, unlike twenty-five `MAX_BYTES` entries,
        // which is six and a quarter megabytes and what `trim` now drops.
        const ENTRY_BYTES: usize = 80 * 1024;
        let mut clipboard = clipboard();
        for n in 0..30 {
            clipboard.record(format!("{n:02}{}", "a".repeat(ENTRY_BYTES - 2)));
        }
        assert_eq!(clipboard.entries().len(), 25);

        let message = viewport_ipc::to_string(&viewport_ipc::Event::ClipboardHistory {
            entries: clipboard.preview_entries(),
        })
        .unwrap();
        assert!(
            message.len() < 256 * 1024,
            "a history the shell draws must not cost the control socket's \
             backlog: {} bytes",
            message.len()
        );

        // The preview is the shell's to draw; the text behind the id is not
        // shortened by it.
        let id = clipboard.entries()[0].id;
        let pasted = clipboard.take(id).expect("the entry is still there");
        assert_eq!(
            pasted.len(),
            ENTRY_BYTES,
            "the whole entry, not the preview"
        );
    }

    /// Lowering the limit drops only the oldest entries.
    #[test]
    fn lowering_the_limit_drops_the_oldest_entries_first() {
        let mut clipboard = clipboard();
        for text in ["one", "two", "three", "four"] {
            clipboard.record(text.to_owned());
        }
        clipboard.set_limit(2);
        let texts: Vec<&str> = clipboard
            .entries()
            .iter()
            .map(|entry| entry.text.as_str())
            .collect();
        assert_eq!(texts, ["four", "three"]);
    }

    /// Forgetting by id takes exactly that entry, wherever it sits, and a
    /// missing id changes nothing.
    #[test]
    fn forgetting_by_id_takes_only_that_entry() {
        let mut clipboard = clipboard();
        clipboard.record("one".to_owned());
        clipboard.record("two".to_owned());
        clipboard.record("three".to_owned());
        let middle_id = clipboard.entries()[1].id;

        assert!(clipboard.remove(middle_id));
        let texts: Vec<&str> = clipboard
            .entries()
            .iter()
            .map(|entry| entry.text.as_str())
            .collect();
        assert_eq!(texts, ["three", "one"]);
        assert!(!clipboard.remove(9999));
        assert_eq!(clipboard.entries().len(), 2);
    }

    /// The mime preference walks the text spellings in order: a source
    /// offering only a late spelling gets that one, an unsupported one gets
    /// nothing, and the offered spelling is used verbatim even when its case
    /// differs from ours.
    #[test]
    fn a_missing_text_mime_falls_back_in_preference_order() {
        let mimes =
            |list: &[&str]| -> Vec<String> { list.iter().map(|m| (*m).to_owned()).collect() };
        assert_eq!(
            Clipboard::text_mime(&mimes(&["text/plain;charset=UTF-8"])).as_deref(),
            Some("text/plain;charset=UTF-8")
        );
        assert_eq!(
            Clipboard::text_mime(&mimes(&["image/png", "STRING"])).as_deref(),
            Some("STRING")
        );
        assert_eq!(
            Clipboard::text_mime(&mimes(&["image/png", "text/plain"])).as_deref(),
            Some("text/plain")
        );
        assert_eq!(
            Clipboard::text_mime(&mimes(&["TEXT"])).as_deref(),
            Some("TEXT")
        );
        assert_eq!(
            Clipboard::text_mime(&mimes(&["Utf8_String"])).as_deref(),
            Some("Utf8_String")
        );
        assert_eq!(
            Clipboard::text_mime(&mimes(&["image/png", "text/html"])),
            None
        );
        assert_eq!(Clipboard::text_mime(&[]), None);
    }

    /// What is offered when the compositor owns the clipboard is every
    /// spelling of plain text it can answer, because a client asks for one of
    /// them and reads silence as an empty clipboard.
    #[test]
    fn what_is_offered_covers_the_spellings_clients_ask_for() {
        let offered = offered_mimes();
        for wanted in [
            "text/plain;charset=utf-8",
            "text/plain",
            "UTF8_STRING",
            "STRING",
        ] {
            assert!(offered.iter().any(|mime| mime == wanted), "{wanted}");
        }
    }

    /// Ids are not positions: an entry keeps its own for as long as it is in
    /// the history, so a picker's answer cannot land on the wrong row when
    /// something is copied while it is open.
    #[test]
    fn an_id_names_the_entry_rather_than_where_it_sits() {
        let mut clipboard = clipboard();
        clipboard.record("one".to_owned());
        let id = clipboard.entries()[0].id;
        clipboard.record("two".to_owned());
        assert_eq!(clipboard.entries()[1].id, id);
        assert_eq!(clipboard.take(id).as_deref(), Some("one"));
    }

    /// A source that never writes gives its slot back at the deadline rather
    /// than pinning a reader for the session.
    #[test]
    fn a_stalled_read_gives_its_slot_back_at_its_deadline() {
        let (read, _write) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut file = std::fs::File::from(std::os::fd::OwnedFd::from(read));
        let began = Instant::now();
        assert_eq!(
            read_selection(&mut file, Instant::now() + Duration::from_millis(50)).as_deref(),
            Some("")
        );
        assert!(began.elapsed() < Duration::from_secs(2));
    }

    /// A paste the client never reads does not leave its writer holding the
    /// budget forever.
    #[test]
    fn a_stalled_write_is_dropped_at_its_deadline() {
        let (write, _read) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut file = std::fs::File::from(std::os::fd::OwnedFd::from(write));
        let began = Instant::now();
        assert!(!write_selection(
            &mut file,
            &vec![0u8; 8 * 1024 * 1024],
            Instant::now() + Duration::from_millis(50)
        ));
        assert!(began.elapsed() < Duration::from_secs(2));
    }

    /// The ordinary path still finishes.
    #[test]
    fn a_read_that_finishes_is_captured() {
        let (read, mut write) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut file = std::fs::File::from(std::os::fd::OwnedFd::from(read));
        let producer = std::thread::spawn(move || {
            let _ = write.write_all(b"hello");
        });
        assert_eq!(
            read_selection(&mut file, Instant::now() + Duration::from_secs(2)).as_deref(),
            Some("hello")
        );
        producer.join().unwrap();
    }

    /// Readers and writers draw on separate budgets, so a run of stalled
    /// offers cannot drop the pastes the session is waiting on.
    #[test]
    fn reader_and_writer_slots_are_separate() {
        let readers: Vec<_> = (0..MAX_READERS)
            .map(|_| LiveThread::acquire(LiveKind::Reader).expect("reader slot"))
            .collect();
        assert!(LiveThread::acquire(LiveKind::Reader).is_none());
        assert!(
            LiveThread::acquire(LiveKind::Writer).is_some(),
            "stalled reads must not starve a paste"
        );
        drop(readers);
    }

    /// The offer has to be withdrawn exactly when the history behind it has
    /// nothing left to serve: after a paste out of the picker, forgetting that
    /// entry or turning the history off leaves six text mimes advertised and
    /// no text behind them, and only the compositor's own offer is this end's
    /// to take back.
    #[test]
    fn an_offer_is_withdrawn_only_when_the_history_behind_it_is_empty() {
        let mut clipboard = clipboard();
        clipboard.record("one".to_owned());
        let id = clipboard.entries()[0].id;
        assert_eq!(clipboard.take(id).as_deref(), Some("one"));
        assert_eq!(clipboard.paste_text().as_deref(), Some("one"));
        assert!(
            !retract_needed(Holder::History, &clipboard),
            "there is a text behind the offer"
        );

        assert!(clipboard.remove(id));
        assert_eq!(clipboard.paste_text(), None);
        assert!(
            retract_needed(Holder::History, &clipboard),
            "the seat is still offering mimes with nothing behind them"
        );
        assert!(
            !retract_needed(Holder::Xwayland, &clipboard),
            "an X client's own selection is not this end's to withdraw"
        );
        assert!(
            !retract_needed(Holder::Client, &clipboard),
            "nor is a Wayland client's"
        );

        // The same through the limit: zero keeps nothing, so it serves nothing.
        clipboard.record("two".to_owned());
        assert!(!retract_needed(Holder::History, &clipboard));
        clipboard.set_limit(0);
        assert_eq!(clipboard.paste_text(), None);
        assert!(retract_needed(Holder::History, &clipboard));

        // And through a clear, which is what a password being copied asks for.
        let mut fresh = Clipboard::default();
        fresh.record("secret".to_owned());
        fresh.clear();
        assert!(retract_needed(Holder::History, &fresh));
    }
}
