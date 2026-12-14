// SPDX-License-Identifier: GPL-3.0-or-later
//
// Shared plumbing for the D-Bus service threads.
//
// The tray, MPRIS, NetworkManager and BlueZ workers are four copies of one
// shape: a thread on a connection of its own, a channel of commands back to
// the compositor, and one more thread per match rule turning signals into
// commands. The pieces below are the parts that were written out more than
// once, gathered so the next service starts from one copy rather than a
// fifth.

use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};

use zbus::{OwnedVariant, Variant};

/// Lock a mutex shared across worker/portal threads, recovering the inner value
/// if another thread panicked while holding it so a worker failure does not
/// cascade into a compositor panic.
#[inline]
pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Shared connection slot written by the bus setup thread and read from the
/// compositor event loop to emit portal signals without blocking under a lock.
#[derive(Clone, Default)]
pub(crate) struct BusSignals(Arc<Mutex<Option<crate::dbus::sync::Connection>>>);

impl BusSignals {
    pub fn set_connection(&self, connection: crate::dbus::sync::Connection) {
        *lock_unpoisoned(&self.0) = Some(connection);
    }

    pub fn connection(&self) -> Option<crate::dbus::sync::Connection> {
        lock_unpoisoned(&self.0).clone()
    }
}

/// A value the way D-Bus carries it.
///
/// Infallible for everything here: only file descriptors can fail to be owned,
/// and a setting, a shortcut description, or a signal body is never one.
pub fn owned<'a, T: Into<Variant<'a>>>(value: T) -> OwnedVariant {
    value
        .into()
        .try_to_owned()
        .expect("a D-Bus value is never a file descriptor")
}

/// What became of one piece of I/O handed to a deadline thread.
///
/// Three outcomes rather than an `Option`, because the two ways of coming back
/// without an answer are not the same fact. [`Self::Expired`] is the work's own
/// failure — a peer that did not answer inside its `timeout` — and
/// [`Self::Unspawned`] is this process's: no thread could be made to ask at
/// all. Flattened into one `None`, the second read as the first, and a
/// thread-exhausted session reported every bus service as wedged: the tray
/// froze an item for the rest of the session over a thread it never got, and
/// MPRIS marked a player unresponsive that was never asked anything.
pub enum Deadline<T> {
    /// It finished inside the deadline.
    Answered(T),
    /// It outlasted the deadline. The thread it was handed to goes on trying
    /// in the background and is collected by the connection's own method
    /// timeout, while the caller gets on with the rest of its queue.
    Expired,
    /// No thread could be started, so nothing was asked.
    Unspawned(std::io::Error),
}

impl<T> Deadline<T> {
    /// The answer, if one came; `None` for both ways of not getting one.
    ///
    /// Only for callers whose behaviour is the same either way. One that names
    /// the missing answer out loud — a peer that stopped answering, an item to
    /// freeze — must match on the variants instead, or it is the conflation
    /// this type exists to stop.
    pub fn answered(self) -> Option<T> {
        match self {
            Self::Answered(value) => Some(value),
            Self::Expired | Self::Unspawned(_) => None,
        }
    }
}

/// Run one piece of I/O on a throwaway thread, and wait with a stopwatch.
///
/// zbus's blocking calls take no deadline, so the deadline is taken around
/// them. [`Deadline::Expired`] means the call outlasted `timeout`; the thread
/// it was handed to goes on trying in the background and is collected by the
/// connection's own method timeout, while this one gets on with the rest of
/// its queue. That makes the loser of the race a bounded leak rather than an
/// unbounded one, which is the best a blocking API offers.
///
/// [`Deadline::Unspawned`] is kept apart from that, because a thread that
/// could not be started says nothing at all about the peer.
pub fn with_deadline<T: Send + 'static>(
    timeout: std::time::Duration,
    name: &str,
    io: impl FnOnce() -> T + Send + 'static,
) -> Deadline<T> {
    let (done, answered) = std::sync::mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new()
        .name(format!("dbus-{name}"))
        .spawn(move || {
            let _ = done.send(io());
        });
    settle(spawned, answered, timeout)
}

/// The classification half of [`with_deadline`], split out so both ways of
/// coming back without an answer are tested without needing a real thread to
/// fail to start.
fn settle<T>(
    spawned: std::io::Result<std::thread::JoinHandle<()>>,
    answered: std::sync::mpsc::Receiver<T>,
    timeout: std::time::Duration,
) -> Deadline<T> {
    if let Err(error) = spawned {
        // The closure went with it, and so did the sender: nothing was asked.
        return Deadline::Unspawned(error);
    }
    // `Disconnected` here is the deadline thread dying without sending — the
    // io panicked — which is not a peer that refused to answer either, but it
    // has already printed its own panic and there is no value to report.
    match answered.recv_timeout(timeout) {
        Ok(value) => Deadline::Answered(value),
        Err(_) => Deadline::Expired,
    }
}

/// One thread reading one match rule, turning messages into commands.
///
/// Its own thread rather than a dispatch on the worker's, because the worker
/// spends its time blocked on method calls that can take seconds — pairing,
/// associating with an access point — and a signal that arrives during one of
/// those must not be dropped.
///
/// The feed's end is reported, not swallowed. The stream yields an error or
/// simply ends when the bus connection goes away, and a reader that flattened
/// the errors away and then fell off the end of its loop left no trace: the
/// worker it fed went on answering commands over a dead connection — every
/// read failing into the same unavailable snapshot — with nothing in the log
/// to say the signals had stopped. So an error stops the feed, the end of the
/// stream is said out loud, and `ended` is called either way. What a caller
/// does with that is its own to decide — the Bluetooth worker ends, so the
/// compositor's next command starts another on a fresh connection — and a
/// caller with nothing to decide passes a no-op and at least gets the log
/// lines.
pub fn pump<C: Send + 'static>(
    connection: crate::dbus::sync::Connection,
    commands: mpsc::Sender<C>,
    thread: &str,
    rule: String,
    handle: fn(&zbus::Message, &mpsc::Sender<C>),
    ended: fn(&mpsc::Sender<C>),
) -> anyhow::Result<()> {
    let rule = zbus::MatchRule::try_from(rule.as_str())?.to_owned();
    let messages = crate::dbus::sync::MessageIterator::for_match_rule(rule, &connection, None)?;
    let thread = thread.to_owned();
    std::thread::Builder::new()
        .name(thread.clone())
        .spawn(move || {
            drive(
                &thread,
                messages,
                |message| handle(message, &commands),
                || ended(&commands),
            )
        })?;
    Ok(())
}

/// Read one signal feed to its end, handing each message over and reporting
/// the end however it came.
///
/// Split from [`pump`] so the stopping rules are tested without a bus, and
/// shared with the tray's own pump — its handler is a closure rather than a
/// `fn`, so it cannot go through [`pump`], but the stopping rules must not be
/// a second copy. The messages are handed over in order, the
/// first error is logged and stops the feed — an error here is the connection
/// going away rather than one bad message to skip past, which is why they are
/// not flattened away — a clean end is logged too, and `ended` runs exactly
/// once, on error and on clean end alike. `feed` is only for the log lines,
/// which name the thread whose feed it was.
pub(crate) fn drive<T, E, I>(
    feed: &str,
    messages: I,
    mut handle: impl FnMut(&T),
    ended: impl FnOnce(),
) where
    I: IntoIterator<Item = Result<T, E>>,
    E: std::fmt::Display,
{
    let mut failed = false;
    for message in messages {
        match message {
            Ok(message) => handle(&message),
            Err(error) => {
                tracing::warn!("{feed}: the signal feed failed: {error}");
                failed = true;
                break;
            }
        }
    }
    // Said here rather than only at the error: a stream that ends cleanly —
    // the connection closed under it — is the common way a bus goes away,
    // and silence here is what made a dead feed look like a quiet one.
    if !failed {
        tracing::warn!("{feed}: the signal feed ended");
    }
    ended();
}

/// The half of a bus error that was written for a person.
///
/// zbus's `Display` for a method error is the bus name of the error followed
/// by its message — `org.freedesktop.NetworkManager.Error.…: Secrets were
/// required…` — which is a sentence with a fully qualified Java class in the
/// middle of it. The message alone is the part written for a person.
pub fn complaint<E: Into<zbus::Error>>(error: E) -> String {
    use zbus::DBusError as _;

    // Generic over the two error types zbus hands back, which are the same
    // failure told twice: a method call fails with `zbus::Error` and a
    // property write with `zbus::fdo::Error`, because setting a property is a
    // call to `org.freedesktop.DBus.Properties.Set`. One conversion rather
    // than two spellings of this function.
    //
    // `Into<zbus::Error>` wraps `zbus::fdo::Error` in `zbus::Error::FDO(...)`,
    // not `MethodError`, so unwrap the `FDO` arm too (including nested
    // `fdo::Error::ZBus(MethodError)`).
    let error: zbus::Error = error.into();
    match &error {
        zbus::Error::MethodError(_, Some(message), _) => message.clone(),
        zbus::Error::FDO(fdo) => match fdo.as_ref() {
            zbus::fdo::Error::ZBus(inner) => match inner {
                zbus::Error::MethodError(_, Some(message), _) => message.clone(),
                _ => inner.to_string(),
            },
            other => other
                .description()
                .map(str::to_owned)
                .unwrap_or_else(|| other.to_string()),
        },
        _ => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    #[test]
    fn owned_converts_primitive_values() {
        let value = owned(42u32);
        assert_eq!(u32::try_from(value).expect("u32"), 42);
        let text = owned("viewport");
        assert_eq!(String::try_from(text).expect("string"), "viewport");
    }

    #[test]
    fn with_deadline_answers_before_the_deadline_and_expires_after_it() {
        let fast = with_deadline(Duration::from_secs(1), "fast", || 7usize);
        assert!(matches!(fast, Deadline::Answered(7)));

        let slow = with_deadline(Duration::from_millis(20), "slow", || {
            std::thread::sleep(Duration::from_millis(200));
            99usize
        });
        assert!(
            matches!(slow, Deadline::Expired),
            "a call that outlasted the stopwatch is an expiry, not an answer"
        );
    }

    /// A thread that could not be started is this process's failure, not the
    /// peer's, so it must not come back looking like an expired deadline.
    /// Flattened into the same `None`, it made a thread-exhausted session
    /// freeze every tray item for the rest of the session over a question that
    /// was never asked.
    #[test]
    fn a_deadline_that_could_not_be_taken_is_not_an_expiry() {
        let (_sender, answered) = std::sync::mpsc::sync_channel::<usize>(1);
        let unspawned = settle(
            Err(std::io::Error::from(std::io::ErrorKind::WouldBlock)),
            answered,
            Duration::from_millis(20),
        );
        match unspawned {
            Deadline::Unspawned(error) => {
                assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock)
            }
            Deadline::Expired => panic!("no thread is not the peer failing to answer"),
            Deadline::Answered(_) => panic!("nothing was asked"),
        }
    }

    /// The other half of the same split, on a thread that really was started
    /// and really did outlast the stopwatch.
    #[test]
    fn a_started_thread_that_outlasts_the_stopwatch_expires() {
        let (_sender, answered) = std::sync::mpsc::sync_channel::<usize>(1);
        let handle = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(200)));
        let expired = settle(Ok(handle), answered, Duration::from_millis(20));
        assert!(matches!(expired, Deadline::Expired));
    }

    #[test]
    fn complaint_extracts_method_error_message_and_falls_back_otherwise() {
        let fdo = zbus::fdo::Error::Failed("Secrets were required".to_owned());
        assert_eq!(complaint(fdo), "Secrets were required");

        let other = zbus::Error::Unsupported;
        assert_eq!(complaint(other), zbus::Error::Unsupported.to_string());
    }

    /// A feed hands its messages over in order and calls `ended` exactly
    /// once when it runs out, so a worker whose signals died is told, not
    /// left believing the bus is quiet.
    #[test]
    fn a_feed_reports_its_end_once() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let reported = feed_seen(&seen, [Ok(1), Ok(2)]);
        assert_eq!(*seen.lock().expect("seen"), [1, 2]);
        assert_eq!(reported.load(Ordering::SeqCst), true);
    }

    /// The first error stops the feed rather than being skipped past, and
    /// `ended` still runs once: an error here is the connection going away,
    /// and a message after it would be handed over by a stream that has
    /// already failed.
    #[test]
    fn a_feed_stops_at_its_first_error_and_still_reports() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let reported = feed_seen(&seen, [Ok(1), Err("the bus went away"), Ok(2)]);
        assert_eq!(*seen.lock().expect("seen"), [1]);
        assert_eq!(reported.load(Ordering::SeqCst), true);
    }

    /// An empty feed — the connection closing under the stream before
    /// anything arrives — hands over nothing and still reports its end,
    /// which is the dead-bus case a flattened loop used to end on in
    /// silence.
    #[test]
    fn an_empty_feed_still_reports() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let reported = feed_seen(&seen, []);
        assert!(seen.lock().expect("seen").is_empty());
        assert_eq!(reported.load(Ordering::SeqCst), true);
    }

    /// Drive one feed over `items`, collecting what was handed over and
    /// whether the end was reported. The error is a `&str`, which is
    /// `Display`, as a bus error is.
    fn feed_seen(
        seen: &std::sync::Arc<std::sync::Mutex<Vec<i32>>>,
        items: impl IntoIterator<Item = Result<i32, &'static str>>,
    ) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let reported = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ended_flag = reported.clone();
        let seen = seen.clone();
        drive(
            "test-signals",
            items,
            |message| seen.lock().expect("seen").push(*message),
            move || {
                ended_flag.store(true, Ordering::SeqCst);
            },
        );
        reported
    }
}
