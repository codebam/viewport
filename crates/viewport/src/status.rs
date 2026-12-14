// SPDX-License-Identifier: GPL-3.0-or-later
//
// System statistics for the shell's status bar. Ports src/status.c.
//
// This is the one part of a status bar that cannot live in the shell. The page
// is loaded from file:// or http://, and neither origin can read /proc — so
// the numbers have to be sampled here and sent over, even though everything
// about how they are *displayed* is the shell's business.
//
// The parsing is separated from the reading so it can be tested against real
// /proc text rather than against whatever this machine happens to report.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// One sample, as the shell is told it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Sample {
    /// Percentage, or `None` before there are two samples to compare.
    pub cpu: Option<f64>,
    pub memory: Option<f64>,
    pub load: [f64; 3],
    /// Bytes per second since the last sample.
    pub net_rx: f64,
    pub net_tx: f64,
    /// Free and total bytes on the root filesystem, as the default bar shows.
    /// `-1.0` for both when `statvfs` failed; `0.0` free with a positive total
    /// is a full filesystem, which is drawn rather than hidden.
    pub disk_free: f64,
    pub disk_total: f64,
    /// Free and total bytes on each extra mount a bar widget asked for.
    pub mounts: Vec<MountUsage>,
    /// The default audio sink's volume in `0.0..=1.0`, or `None` when nothing
    /// said, e.g. no `wpctl` or no sink.
    pub volume: Option<f64>,
    /// Whether the default audio sink is muted. `None` alongside `volume`
    /// being `None`; a muted sink still reports a volume, so this is only
    /// meaningful when `volume` is `Some`.
    pub muted: Option<bool>,
    /// The default audio source's (microphone) volume in `0.0..=1.0`, or
    /// `None` when nothing said, e.g. no `wpctl` or no source.
    pub mic_volume: Option<f64>,
    /// Whether the default audio source is muted; meaningful only when
    /// `mic_volume` is `Some`.
    pub mic_muted: Option<bool>,
    /// Panel brightness, populated after a built-in brightness change.
    pub brightness: Option<f64>,
}

/// Free and total bytes on one mount a bar widget asked about.
#[derive(Debug, Clone, PartialEq)]
pub struct MountUsage {
    pub path: String,
    pub free: f64,
    pub total: f64,
}

/// A sample reduced to exactly what the shipped bar draws from it.
///
/// The sampler reads `/proc` and the worker runs `statvfs`/`wpctl` every two
/// seconds whether or not anything moved. Publishing that sample wakes every
/// shell engine for a JS evaluation, and an engine woken on an idle desktop is
/// a composited frame — so the periodic tick compares this against the last
/// sample it published and says nothing when the strings and percentages are
/// the same. Every rule below mirrors `data/shell/bar.js`; where the shell
/// rounds, this rounds, and where it hides a value this records that too.
#[derive(Debug, Clone, PartialEq)]
struct Displayed {
    cpu: Option<i64>,
    memory: Option<i64>,
    /// `toFixed(2)` of the load module, stored as the hundredths it writes.
    load: i64,
    /// `formatBytes` of the root filesystem's free space, or `None` when the
    /// disk module draws nothing.
    disk_free: Option<DisplayedBytes>,
    net_rx: DisplayedBytes,
    net_tx: DisplayedBytes,
    /// One entry per configured mount, in order, as the disk widget would find
    /// them.
    mounts: Vec<DisplayedMount>,
    /// Rounded percent and mute state; `None` where the widget draws nothing.
    volume: Option<(i64, bool)>,
    mic: Option<(i64, bool)>,
    // Brightness is deliberately absent: the only shipped drawing of it is the
    // OSD, and an OSD sample is always published by the caller rather than
    // compared here.
}

/// What `formatBytes` writes, as a comparable number rather than a string.
///
/// The shell uses `toFixed(1)` below ten and `Math.round` at or above it, so
/// those are the two cases kept apart: a value that draws `9.9K` and one that
/// draws `10K` must not compare equal merely because both have a `10` in them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisplayedBytes {
    /// `'0B'`. `formatBytes` also writes it for a non-finite figure, but an
    /// unmeasurable reading is reduced to `None` before it gets here; a
    /// genuinely full filesystem is the case that lands on this variant.
    Zero,
    /// `n.toFixed(1)` followed by the unit, stored as the tenths it writes.
    Tenths { unit: u8, tenths: i64 },
    /// `Math.round(n)` followed by the unit, stored as that integer.
    Rounded { unit: u8, rounded: i64 },
}

/// One configured mount as the disk widget writes it: the path it matched on
/// and what it draws, or `None` when the widget stays hidden.
#[derive(Debug, Clone, PartialEq)]
struct DisplayedMount {
    path: String,
    text: Option<DisplayedBytes>,
}

impl Displayed {
    fn of(sample: &Sample) -> Self {
        Self {
            cpu: display_percent(sample.cpu),
            memory: display_percent(sample.memory),
            // `toFixed(2)`: nearest hundredth, stored as the integer the
            // module's text is made of.
            load: (sample.load[0] * 100.0).round() as i64,
            // `s.disk_free >= 0 ? ... : ''` — `-1` is the unmeasurable sentinel,
            // while a genuinely full filesystem reports `0.0` and still draws
            // "0B". Hiding zero was the bug this mirrors.
            disk_free: (sample.disk_free >= 0.0).then(|| display_bytes(sample.disk_free)),
            net_rx: display_bytes(sample.net_rx),
            net_tx: display_bytes(sample.net_tx),
            mounts: sample.mounts.iter().map(displayed_mount).collect(),
            volume: display_audio(sample.volume, sample.muted),
            mic: display_audio(sample.mic_volume, sample.mic_muted),
        }
    }
}

fn displayed_mount(mount: &MountUsage) -> DisplayedMount {
    DisplayedMount {
        path: mount.path.clone(),
        // The widget writes nothing at all when the mount could not be
        // measured; `total > 0` is the shell's own test for that.
        text: (mount.total > 0.0).then(|| display_bytes(mount.free)),
    }
}

/// `formatBytes` from `data/shell/bar.js`, reduced to the number the widget
/// actually writes plus its unit.
///
/// The numbers, rather than the formatted strings, are compared because Rust
/// and JavaScript round exact halves differently when formatting (`toFixed`
/// ties upwards, Rust's formatter ties to even); reducing to the written
/// integer avoids a display difference hiding behind the two formatters.
fn display_bytes(n: f64) -> DisplayedBytes {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    if !n.is_finite() || n <= 0.0 {
        return DisplayedBytes::Zero;
    }
    let mut n = n;
    let mut unit = 0u8;
    while n >= 1024.0 && unit < (UNITS.len() - 1) as u8 {
        n /= 1024.0;
        unit += 1;
    }
    // `toFixed(1)` under ten, `Math.round` at and above it.
    if n < 10.0 {
        DisplayedBytes::Tenths {
            unit,
            tenths: (n * 10.0).round() as i64,
        }
    } else {
        DisplayedBytes::Rounded {
            unit,
            rounded: n.round() as i64,
        }
    }
}

/// The CPU and memory modules' `Math.round`, with the `-1.0` sentinel and
/// anything below it drawing nothing.
fn display_percent(value: Option<f64>) -> Option<i64> {
    let value = value?;
    if value < 0.0 {
        return None;
    }
    Some(value.round() as i64)
}

/// The volume and mic widgets: `Math.round(volume * 100)` plus the mute glyph,
/// hidden until the compositor can report a volume.
///
/// The widget's range is `0..=100` percent, and anything outside it is
/// hidden rather than clamped: `Sample.volume` is `None` until measured, the
/// wire spells that as `-1.0` (see `state::publish_status`), and `display_percent`
/// above already treats every negative as "draw nothing". A finite level past
/// unity — `wpctl` can report above `1.0` when amplification is allowed — is
/// clamped to 100 rather than drawn as 140%, and a non-finite level draws
/// nothing rather than saturating the `i64` cast (Rust's `NaN as i64` is 0 and
/// `inf as i64` is `i64::MAX`). Clamping a negative to `0.0` here would turn
/// "could not say" into a visible 0% with a mute glyph: the exactly-once
/// comparison in `should_publish_periodic` would then publish that phantom
/// whenever the wire sentinel showed up as a sample value.
fn display_audio(volume: Option<f64>, muted: Option<bool>) -> Option<(i64, bool)> {
    let volume = volume.filter(|volume| volume.is_finite() && *volume >= 0.0)?;
    Some((
        (volume.clamp(0.0, 1.0) * 100.0).round() as i64,
        muted.unwrap_or(false),
    ))
}

/// Totals from `/proc/stat`, which are cumulative and only useful as a delta.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CpuTimes {
    pub total: u64,
    pub idle: u64,
}

/// Parse the aggregate `cpu` line of `/proc/stat`.
pub fn parse_cpu(text: &str) -> Option<CpuTimes> {
    let line = text.lines().find(|line| line.starts_with("cpu "))?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|field| field.parse().ok())
        .collect();
    // user, nice, system, idle, iowait, irq, softirq, steal.
    if fields.len() < 8 {
        return None;
    }
    // iowait counts as idle: the processor was not doing work.
    let idle = fields[3] + fields[4];
    Some(CpuTimes {
        total: fields[..8].iter().sum(),
        idle,
    })
}

/// The fraction of time spent working between two samples.
pub fn cpu_percent(previous: CpuTimes, current: CpuTimes) -> Option<f64> {
    if previous.total == 0 || current.total <= previous.total {
        return None;
    }
    let total = (current.total - previous.total) as f64;
    let idle = current.idle.saturating_sub(previous.idle) as f64;
    Some(100.0 * (total - idle) / total)
}

/// Used memory as a percentage, matching what `free` calls "used".
pub fn parse_memory(text: &str) -> Option<f64> {
    let mut total = 0u64;
    let mut available = 0u64;
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let value: u64 = rest
            .split_whitespace()
            .next()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        match key {
            "MemTotal" => total = value,
            // Not MemFree: that excludes reclaimable cache, and a machine with
            // a warm page cache would read as almost full.
            "MemAvailable" => available = value,
            _ => {}
        }
    }
    if total == 0 {
        return None;
    }
    Some(100.0 * (total - available.min(total)) as f64 / total as f64)
}

/// Cumulative receive and transmit bytes across every real interface.
pub fn parse_network(text: &str) -> (u64, u64) {
    let (mut rx, mut tx) = (0u64, 0u64);
    // Two header lines.
    for line in text.lines().skip(2) {
        let Some((name, counters)) = line.split_once(':') else {
            continue;
        };
        // Loopback traffic is not "network activity" in any useful sense.
        if name.trim() == "lo" {
            continue;
        }
        let fields: Vec<u64> = counters
            .split_whitespace()
            .map(|field| field.parse().unwrap_or(0))
            .collect();
        if fields.len() < 9 {
            continue;
        }
        rx += fields[0];
        tx += fields[8];
    }
    (rx, tx)
}

/// A rate, or zero when the counters cannot be compared.
///
/// Both counters are checked, not just the one being asked about. They are
/// sums over the interfaces that exist right now, so an interface going away —
/// a VPN dropping, a dock unplugged — makes the total go backwards. Treating
/// that as a delta gave one sample of some exabytes per second
/// (`src/status.c:141`).
pub fn rate(previous: u64, current: u64, seconds: f64) -> f64 {
    if seconds <= 0.0 || current < previous {
        return 0.0;
    }
    (current - previous) as f64 / seconds
}

/// The half of a sample that is not a `/proc` read: filesystems, which a dead
/// NFS mount answers for never, and `wpctl`, which is two processes to fork,
/// exec and wait for.
///
/// Split out because the compositor must not be the thread that waits for any
/// of it. See [`Status::start`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Slow {
    /// Free and total bytes on the root filesystem, `-1.0` when unmeasurable.
    pub disk_free: f64,
    pub disk_total: f64,
    pub mounts: Vec<MountUsage>,
    pub volume: Option<f64>,
    pub muted: Option<bool>,
    pub mic_volume: Option<f64>,
    pub mic_muted: Option<bool>,
    pub brightness: Option<f64>,
    pub osd: Option<viewport_ipc::event::StatusOsd>,
    /// Whether this answers a sampling job rather than a change asked for by
    /// [`Status::set_audio`]. Only a sampling job's answer frees the slot the
    /// next tick asks in; a volume scroll must not be mistaken for one, or a
    /// tick queues a second sample while the first is still being taken.
    pub sampled: bool,
    /// The bar configuration this answer was priced for. Echoed from the job
    /// so an answer priced before a `configure` cannot overwrite a sample
    /// priced for the widgets that are on the bar now.
    epoch: u64,
}

/// An audio change held back while the sampler is busy: the steps and toggle
/// parity still to apply, re-priced against the current bar when flushed.
#[derive(Debug, Clone, PartialEq)]
struct PendingAudio {
    node: String,
    delta: i64,
    mute: bool,
}

/// What the worker is asked for, which is whatever the bar's widgets want.
#[derive(Debug, Clone, Default)]
struct Job {
    /// `wpctl` invocations to run before measuring, for a job that changes
    /// something rather than only reading it. Run first and waited for, so the
    /// measurement that follows describes the sink as the change left it —
    /// see [`Status::set_audio`].
    set: Vec<Vec<String>>,
    mounts: Vec<String>,
    want_volume: bool,
    want_mic: bool,
    brightness: Option<i32>,
    osd: Option<viewport_ipc::event::StatusOsd>,
    epoch: u64,
}

impl Job {
    /// Whether the answer to this job frees the slot the next sample asks in.
    fn sampled(&self) -> bool {
        self.set.is_empty() && self.brightness.is_none()
    }
}

/// How a status worker is started on a jobs channel and an answer channel:
/// spawn the loop that measures each job and answers it, or say why that
/// could not be done. A named type so the retry in [`Status::ensure_worker`]
/// and the tests hand the same shape around.
type SpawnWorker = fn(
    std::sync::mpsc::Receiver<Job>,
    smithay::reexports::calloop::channel::Sender<Slow>,
) -> std::io::Result<()>;

/// The production worker: [`run_worker`] measuring with [`measure`], its
/// wedged-mount memory starting empty.
fn spawn_status_worker(
    jobs: std::sync::mpsc::Receiver<Job>,
    sink: smithay::reexports::calloop::channel::Sender<Slow>,
) -> std::io::Result<()> {
    // Which mounts have stopped answering is the worker's own memory: the
    // knowledge belongs to the thread that loses the `statvfs` call, not to
    // the sampler reading the answer. See [`disk_usage`].
    let mut wedged = WedgedMounts::default();
    std::thread::Builder::new()
        .name("viewport-status".to_owned())
        .spawn(move || run_worker(jobs, sink, move |job: &Job| measure(job, &mut wedged)))?;
    Ok(())
}

/// Samples the machine, keeping what it needs to turn counters into rates.
pub struct Status {
    cpu: CpuTimes,
    rx: u64,
    tx: u64,
    at: Option<Instant>,
    /// Extra mounts to report, from the bar's disk widgets.
    mounts: Vec<String>,
    /// Mounts whose `statvfs` stopped answering, and when the answer was
    /// given up on, so a recovered filesystem is probed again after
    /// [`WEDGED_REPROBE_AFTER`] rather than hidden for the session. See
    /// [`disk_usage`].
    wedged: WedgedMounts,
    /// Whether a volume widget asked for the default sink's volume.
    want_volume: bool,
    /// Whether a mic widget asked for the default source's volume.
    want_mic: bool,
    /// The worker's mailbox, once there is a worker. Absent in a test and in
    /// anything that samples before the loop exists, where the slow half is
    /// simply read on the spot as it always was.
    jobs: Option<std::sync::mpsc::Sender<Job>>,
    /// Where the worker's answers go, kept from [`Status::start`] so a failed
    /// spawn can be retried from [`Status::ensure_worker`] instead of leaving
    /// `jobs` unset for the session.
    sink: Option<smithay::reexports::calloop::channel::Sender<Slow>>,
    /// How to start the worker, likewise: [`spawn_status_worker`] in
    /// production, a stand-in in tests.
    spawn: SpawnWorker,
    /// When starting the worker last failed, so the retry is paced by
    /// [`WORKER_RETRY_AFTER`] rather than attempted every tick.
    spawn_failed_at: Option<Instant>,
    /// Whether a sampling tick's job is with the worker. Only a sampled
    /// answer clears it — a change's answer must not be mistaken for the
    /// sample a tick is waiting on.
    asked: bool,
    /// Jobs handed to the worker and not yet answered. Every answer, sampled
    /// or not, comes back through [`Status::absorb`] and frees one; while any
    /// is outstanding a second ask coalesces instead of queueing behind it.
    in_flight: u32,
    /// The last answer the worker gave, which is what a sample reports. At most
    /// one tick old, and a bar showing a two-second-old volume is a bar; a
    /// compositor waiting two seconds for one is a freeze.
    slow: Slow,
    /// Whether the shell's bar draws anything this sampler produces. False
    /// lets the periodic tick return without reading `/proc` or queueing a
    /// `statvfs`/`wpctl` job at all; `configure` sets it from the bar
    /// configuration. True by default because an unconfigured sampler has
    /// always sampled — only an explicit no-status bar turns it off.
    wanted: bool,
    /// What the last published sample looked like on screen, so the next tick
    /// can tell whether there is anything to say.
    published: Option<Displayed>,
    /// When that was, for the heartbeat that keeps a freshly started or
    /// restarted shell from having to wait for a change to get state.
    published_at: Option<Instant>,
    /// Set when a sample must go out even if the displayed values have not
    /// moved: a shell has connected or restarted, or the bar configuration
    /// changed under it.
    force_publish: bool,
    /// Bumped by `configure` while a sample is in flight, so that sample's
    /// answer is recognised as priced for a bar that no longer exists.
    epoch: u64,
    /// Audio changes accumulated behind a busy sampler, one entry per node,
    /// flushed on its answer. Per node, not one slot: a sink change held
    /// behind the busy sampler must survive a source change arriving before
    /// the flush.
    pending_audio: HashMap<String, PendingAudio>,
    /// Brightness step accumulated behind a busy sampler, flushed likewise.
    pending_brightness: i64,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            cpu: CpuTimes::default(),
            rx: 0,
            tx: 0,
            at: None,
            mounts: Vec::new(),
            wedged: WedgedMounts::default(),
            want_volume: false,
            want_mic: false,
            jobs: None,
            sink: None,
            spawn: spawn_status_worker,
            spawn_failed_at: None,
            asked: false,
            in_flight: 0,
            slow: Slow::default(),
            // An unconfigured sampler is the pre-existing behaviour: sample.
            wanted: true,
            published: None,
            published_at: None,
            force_publish: false,
            epoch: 0,
            pending_audio: HashMap::new(),
            pending_brightness: 0,
        }
    }
}

/// Mounts whose `statvfs` stopped answering, with when the last answer was
/// given up on.
///
/// A lost `statvfs` thread is not recoverable — the kernel call is blocked —
/// so a wedged mount is not probed again on every tick. It is probed again
/// anyway after [`WEDGED_REPROBE_AFTER`]: a filesystem that recovered while
/// hidden should come back within a minute, and the probe costs one
/// possibly-lost thread per minute per wedged mount, which is the same
/// bound the worker's own deadline leaves. Until the reprobe comes due the
/// mount reports nothing, exactly as a mount that cannot be stat'd does.
#[derive(Debug, Default)]
struct WedgedMounts {
    since: HashMap<String, Instant>,
}

impl WedgedMounts {
    /// Whether `path` is inside its reprobe interval: wedged recently enough
    /// that asking again would only lose another thread over it.
    fn contains(&self, path: &str) -> bool {
        self.since
            .get(path)
            .is_some_and(|at| at.elapsed() < WEDGED_REPROBE_AFTER)
    }

    /// Forget a wedge that has answered: the path is healthy again.
    fn answered(&mut self, path: &str) {
        self.since.remove(path);
    }

    /// Record that `path` did not answer this time.
    fn wedged(&mut self, path: &str) {
        self.since.insert(path.to_owned(), Instant::now());
    }
}

/// How long a mount that stopped answering stays unprobed before it is
/// measured once more.
const WEDGED_REPROBE_AFTER: Duration = Duration::from_secs(60);

/// How long a failed status-worker spawn waits before a later tick tries
/// again. One spawn attempt per tick would be a thread spawn per tick on a
/// machine that cannot spawn threads at all; thirty seconds is long enough
/// to be nothing and short enough that a transient failure at startup is
/// retried while the session is still young.
const WORKER_RETRY_AFTER: Duration = Duration::from_secs(30);

impl Status {
    /// Which mounts, and which audio nodes' volumes, to sample on the next
    /// ticks, and whether the bar draws any of it.
    ///
    /// Called from config application; `Status::default()` wants no extra
    /// mounts and no `wpctl`, which is a bar with no such widgets and thus no
    /// reason to stat or spawn anything for them. `wanted` is the wider
    /// question: a `bar_items` override with no status module and no
    /// status-reading widget has nothing this sampler can change, and the
    /// periodic tick returns without sampling at all.
    pub fn configure(
        &mut self,
        mounts: Vec<String>,
        want_volume: bool,
        want_mic: bool,
        wanted: bool,
    ) {
        self.mounts = mounts;
        self.want_volume = want_volume;
        self.want_mic = want_mic;
        self.wanted = wanted;
        // A sample already with the sampler was priced for the old widget
        // set; its answer must not become the sample the new bar shows.
        // `asked` stays set: that job is still in flight, and the next tick
        // re-asks at the new price once it answers.
        if self.in_flight > 0 {
            self.epoch = self.epoch.wrapping_add(1);
        }
        // A new widget set has to be told to the shell even when every value
        // in it happens to match the last sample, and a shell that has just
        // restarted has no baseline at all.
        self.force_publish = true;
    }

    /// Whether the periodic tick has any reason to sample at all.
    pub fn wanted(&self) -> bool {
        self.wanted
    }

    /// Make the next periodic sample publish regardless of what changed.
    ///
    /// Used when a shell connects or restarts: its page starts with an empty
    /// status object, and the change-driven tick could otherwise stay quiet
    /// for the whole heartbeat.
    pub fn force_publish(&mut self) {
        self.force_publish = true;
    }

    /// Remember a sample that has just been sent, so a later change-driven
    /// tick compares against what the shell actually has rather than against
    /// the previous raw reading.
    pub fn record_published(&mut self, sample: &Sample) {
        self.published = Some(Displayed::of(sample));
        self.published_at = Some(Instant::now());
        self.force_publish = false;
    }

    /// Decide whether a freshly taken sample is worth publishing on the
    /// periodic tick, recording it when it is.
    ///
    /// `now` is passed in so the heartbeat can be tested without sleeping.
    pub fn should_publish_periodic(
        &mut self,
        sample: &Sample,
        heartbeat: Duration,
        now: Instant,
    ) -> bool {
        let displayed = Displayed::of(sample);
        let changed = self.published.as_ref() != Some(&displayed);
        let overdue = self
            .published_at
            .is_none_or(|at| now.saturating_duration_since(at) >= heartbeat);
        if !(self.force_publish || changed || overdue) {
            return false;
        }
        self.published = Some(displayed);
        self.published_at = Some(now);
        self.force_publish = false;
        true
    }

    /// Start the thread that does the waiting, and deliver its answers through
    /// `sink`.
    ///
    /// Everything here used to be sampled on the compositor's own loop, on a
    /// two-second timer: two `wpctl get-volume` processes forked, exec'd and
    /// waited for, and a `statvfs` per configured mount. A bar with a volume
    /// and a mic widget therefore stalled the compositor on a fixed cadence,
    /// and one dead NFS mount stalled it for good — `statvfs` on an
    /// unresponsive server does not return.
    ///
    /// So it happens on a thread, and the answer arrives through a calloop
    /// channel like the notification service's does. The compositor never
    /// waits: a tick reports the last answer and asks for the next.
    ///
    /// A failure to spawn is not fatal now — the sampler falls back to
    /// reading the slow half in line — and it is not fatal for the session
    /// either: the sink and the spawner are kept, and [`Self::ensure_worker`]
    /// retries the spawn from a later tick, so one failed spawn cannot leave
    /// every tick after it paying the inline multi-second deadlines.
    pub fn start(
        &mut self,
        sink: smithay::reexports::calloop::channel::Sender<Slow>,
    ) -> std::io::Result<()> {
        // So the first tick has a disk figure rather than a zero. Nothing is
        // configured yet at startup, so this is one `statvfs` on the root
        // filesystem and no subprocess at all.
        self.slow = measure(&Job::default(), &mut self.wedged);
        self.sink = Some(sink);
        self.spawn_worker()
    }

    /// Start the worker on a fresh channel, recording the sink for a retry
    /// even when the spawn refused.
    ///
    /// `Err` says the thread would not start; `jobs` stays unset and the
    /// failure time is recorded, so [`Self::ensure_worker`] measures inline
    /// for [`WORKER_RETRY_AFTER`] and then tries again.
    fn spawn_worker(&mut self) -> std::io::Result<()> {
        let (sender, jobs) = std::sync::mpsc::channel::<Job>();
        let sink = self.sink.clone().expect("start records the sink first");
        match (self.spawn)(jobs, sink) {
            Ok(()) => {
                self.jobs = Some(sender);
                self.spawn_failed_at = None;
                Ok(())
            }
            Err(e) => {
                self.spawn_failed_at = Some(Instant::now());
                Err(e)
            }
        }
    }

    /// Whether there is a worker to ask, starting one when there is not and
    /// the last attempt is old enough to retry.
    ///
    /// Called from every place that would otherwise measure inline, so a
    /// spawn that failed at startup is retried on a later tick instead of
    /// paying the inline deadlines for the rest of the session. A status
    /// that was never started has no sink to answer through and stays
    /// unthreaded, as it always did.
    fn ensure_worker(&mut self) -> bool {
        if self.jobs.is_some() {
            return true;
        }
        if self.sink.is_none() {
            return false;
        }
        let due = self
            .spawn_failed_at
            .is_none_or(|at| at.elapsed() >= WORKER_RETRY_AFTER);
        if !due {
            return false;
        }
        match self.spawn_worker() {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("the status worker could not start: {e}");
                false
            }
        }
    }

    /// Hand one job to the worker; `true` when it was taken. A worker that
    /// has gone leaves `asked` unset, drops the mailbox, and asks for a
    /// respawn on the next tick, so the next tick asks again rather than
    /// measuring inline forever behind a dead thread.
    fn send(&mut self, job: Job) -> bool {
        let Some(jobs) = &self.jobs else {
            return false;
        };
        if jobs.send(job).is_err() {
            self.jobs = None;
            self.spawn_failed_at = None;
            return false;
        }
        self.in_flight = self.in_flight.saturating_add(1);
        true
    }

    /// Whether a change asked for now would have to wait behind the sampler.
    fn busy(&self) -> bool {
        self.jobs.is_some()
            && (self.in_flight > 0
                || !self.pending_audio.is_empty()
                || self.pending_brightness != 0)
    }

    /// Flush what accumulated behind a busy sampler as one job each, priced
    /// for the bar as it is now. Sent only on an answer, when the sampler is
    /// free — the queue never holds more than the one job in flight.
    fn flush_pending(&mut self) {
        if self.jobs.is_none() {
            return;
        }
        // One job per node, sink first. Coalescing is per node rather than
        // one shared slot, so a sink change held behind the busy sampler
        // survives a source change arriving before the flush instead of
        // being overwritten by it. A change that nets to nothing — steps
        // cancelling, toggles cancelling — runs nothing.
        let mut pending: Vec<PendingAudio> = std::mem::take(&mut self.pending_audio)
            .into_values()
            .filter(|pending| pending.delta != 0 || pending.mute)
            .collect();
        pending.sort_by_key(|pending| pending.node != SINK);
        for pending in pending {
            let delta = i32::try_from(pending.delta).unwrap_or(if pending.delta < 0 {
                i32::MIN
            } else {
                i32::MAX
            });
            let set = audio_args(&pending.node, Some(delta), pending.mute);
            if !set.is_empty() {
                let sink = pending.node == SINK;
                let _ = self.send(Job {
                    set,
                    mounts: self.mounts.clone(),
                    want_volume: self.want_volume || sink,
                    want_mic: self.want_mic || !sink,
                    brightness: None,
                    osd: Some(if sink {
                        viewport_ipc::event::StatusOsd::Volume
                    } else {
                        viewport_ipc::event::StatusOsd::Microphone
                    }),
                    epoch: self.epoch,
                });
            }
        }
        if self.pending_brightness != 0 {
            let delta =
                i32::try_from(self.pending_brightness).unwrap_or(if self.pending_brightness < 0 {
                    i32::MIN
                } else {
                    i32::MAX
                });
            self.pending_brightness = 0;
            let _ = self.send(Job {
                brightness: Some(delta),
                osd: Some(viewport_ipc::event::StatusOsd::Brightness),
                epoch: self.epoch,
                ..Job::default()
            });
        }
    }

    /// Take the worker's answer, and say whether the shell should hear about it
    /// before the next tick.
    ///
    /// Audio changes are reported before the next tick so their widgets and OSD
    /// update immediately. Brightness feedback is returned separately without
    /// replacing unrelated cached status fields. Disk figures drift by a block
    /// on any busy machine and are not worth a message of their own.
    pub fn absorb(&mut self, slow: Slow) -> (bool, Option<viewport_ipc::event::StatusOsd>) {
        // Any answer frees the job it answers — a sampled tick's or a
        // change's — so the slot the next ask waits for is accurate.
        self.in_flight = self.in_flight.saturating_sub(1);
        // An answer priced for an earlier bar config does not become the
        // sample. It still frees the slot a re-priced tick takes.
        if slow.epoch != self.epoch {
            if slow.sampled {
                self.asked = false;
            }
            self.flush_pending();
            return (false, None);
        }
        if slow.sampled {
            self.asked = false;
        }
        // A brightness job samples only the backlight. Replacing the complete
        // snapshot with that answer would briefly erase audio and mount widgets.
        if slow.osd == Some(viewport_ipc::event::StatusOsd::Brightness) {
            self.slow.brightness = slow.brightness;
            self.slow.osd = slow.osd;
            let osd = slow.osd;
            self.flush_pending();
            return (false, osd);
        }
        let audio_changed = (slow.volume, slow.muted, slow.mic_volume, slow.mic_muted)
            != (
                self.slow.volume,
                self.slow.muted,
                self.slow.mic_volume,
                self.slow.mic_muted,
            );
        let osd = slow.osd;
        self.slow = slow;
        self.flush_pending();
        (audio_changed, osd)
    }

    /// Change an audio node's volume or mute state, and sample it afterwards.
    ///
    /// The ordering is the whole point, and it is why this cannot be
    /// `input::spawn`: the shell used to spawn `wpctl` and ask for a refresh in
    /// the next message, which samples the sink before the child that changes
    /// it has run — a scroll that worked, drawing the number that was already
    /// there. So the change is waited for and the measurement follows it.
    ///
    /// The waiting is the worker's, not the compositor's. Two `wpctl` runs on
    /// the event loop are two forks and two execs a scroll wheel can ask for
    /// faster than they finish; the jobs are serial, so the sink ends where the
    /// last scroll put it either way.
    ///
    /// Returns whether the caller must sample on the spot, which is true only
    /// where there is no worker to answer: a test, or a message handled before
    /// the loop exists.
    pub fn set_audio(&mut self, node: &str, delta: Option<i32>, mute: bool) -> bool {
        if audio_args(node, delta, mute).is_empty() {
            return false;
        }

        // Behind a busy sampler a scroll coalesces instead of queueing a job
        // per wheel step; `absorb` flushes it as one job per node on the next
        // answer. A worker that is not there but could be — one whose spawn
        // failed at startup — is retried first, so this does not measure in
        // line forever behind it.
        if self.ensure_worker() && self.busy() {
            let pending = self
                .pending_audio
                .entry(node.to_owned())
                .or_insert(PendingAudio {
                    node: node.to_owned(),
                    delta: 0,
                    mute: false,
                });
            pending.delta = pending.delta.saturating_add(delta.unwrap_or(0) as i64);
            pending.mute ^= mute;
            return false;
        }

        // The node that was just changed is read back whether or not a widget
        // asked for it standingly: something asked about it by changing it, and
        // the answer is what tells the shell the scroll landed.
        let sink = node == SINK;
        let job = Job {
            set: audio_args(node, delta, mute),
            mounts: self.mounts.clone(),
            want_volume: self.want_volume || sink,
            want_mic: self.want_mic || !sink,
            osd: Some(if sink {
                viewport_ipc::event::StatusOsd::Volume
            } else {
                viewport_ipc::event::StatusOsd::Microphone
            }),
            epoch: self.epoch,
            ..Job::default()
        };
        if self.jobs.is_some() && self.send(job.clone()) {
            return false;
        }

        // No worker: do it here as it was always done, and let the caller
        // report the result.
        let measured = measure(&job, &mut self.wedged);
        self.absorb(measured);
        true
    }

    /// Change panel brightness and read back the result on the status worker.
    pub fn set_brightness(&mut self, delta: i32) -> bool {
        if delta == 0 {
            return false;
        }
        // Behind a busy sampler presses accumulate into one step. A failed
        // worker spawn is retried first, as in `set_audio`, so this does not
        // measure in line forever behind it.
        if self.ensure_worker() && self.busy() {
            self.pending_brightness = self.pending_brightness.saturating_add(delta as i64);
            return false;
        }
        let job = Job {
            brightness: Some(delta),
            osd: Some(viewport_ipc::event::StatusOsd::Brightness),
            epoch: self.epoch,
            ..Job::default()
        };
        if self.jobs.is_some() && self.send(job.clone()) {
            return false;
        }
        let measured = measure(&job, &mut self.wedged);
        self.absorb(measured);
        true
    }

    /// Read everything once.
    ///
    /// A file that cannot be read leaves its own figure absent rather than
    /// failing the sample: a container without /proc/net/dev should still
    /// report a CPU percentage.
    pub fn sample(&mut self) -> Sample {
        self.sample_with_slow(true)
    }

    /// Read everything once, asking the worker for the slow half only when
    /// `slow`.
    ///
    /// The `/proc` reads happen either way: they are a few small files, and
    /// they are what makes the CPU and network figures rates rather than
    /// averages over however long it has been since the last one. The slow
    /// half is not cheap — a `statvfs` per configured mount and two `wpctl`
    /// processes forked, exec'd and waited for — and a session with no shell
    /// attached has nobody to draw the answer, so the periodic tick passes
    /// `false` and the sampler keeps the last answer it was given. See
    /// `ViewportState::status_tick_periodic`.
    pub fn sample_with_slow(&mut self, slow: bool) -> Sample {
        let now = Instant::now();
        let mut sample = Sample::default();

        if let Some(times) = std::fs::read_to_string("/proc/stat")
            .ok()
            .as_deref()
            .and_then(parse_cpu)
        {
            sample.cpu = cpu_percent(self.cpu, times);
            self.cpu = times;
        }

        sample.memory = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .as_deref()
            .and_then(parse_memory);

        if let Ok(text) = std::fs::read_to_string("/proc/net/dev") {
            let (rx, tx) = parse_network(&text);
            let seconds = self
                .at
                .map(|at| now.duration_since(at).as_secs_f64())
                .unwrap_or(0.0);
            sample.net_rx = rate(self.rx, rx, seconds);
            sample.net_tx = rate(self.tx, tx, seconds);
            self.rx = rx;
            self.tx = tx;
        }

        sample.load = load_average();

        // The half that can wait: the last answer the worker gave, and a fresh
        // job asked for. Read in line only where there is no worker — a test,
        // or a sample taken before the loop exists.
        let job = Job {
            set: Vec::new(),
            mounts: self.mounts.clone(),
            want_volume: self.want_volume,
            want_mic: self.want_mic,
            epoch: self.epoch,
            ..Job::default()
        };
        // A worker whose spawn failed is retried here rather than measuring
        // inline on every tick for the session; once it exists the slow half
        // below goes through the channel as ever.
        self.ensure_worker();
        match &self.jobs {
            Some(_) => {
                if slow && !self.busy() {
                    // One in flight at a time; a send that fails is a worker
                    // that has gone, and the last answer stands.
                    self.asked = self.send(job);
                }
            }
            // Nobody asked and nobody is listening: the last answer stands
            // rather than this tick paying for a new one in line.
            None if !slow => {}
            None => {
                // A just-completed on-demand read stays available when this
                // unthreaded fallback samples unrelated fields. Production has
                // a worker; tests and very early startup do not.
                let previous = self.slow.clone();
                let measured = measure(&job, &mut self.wedged);
                self.slow = measured;
                if !job.want_volume {
                    self.slow.volume = previous.volume;
                    self.slow.muted = previous.muted;
                }
                if !job.want_mic {
                    self.slow.mic_volume = previous.mic_volume;
                    self.slow.mic_muted = previous.mic_muted;
                }
                self.slow.brightness = previous.brightness;
            }
        }

        sample.disk_free = self.slow.disk_free;
        sample.disk_total = self.slow.disk_total;
        // The extra mounts a bar widget asked about, one entry per configured
        // path. A widget that names `/` reports the root mount as its own
        // entry, which is that widget's business — the default disk module
        // next to it is a separate element.
        sample.mounts = self.slow.mounts.clone();
        sample.volume = self.slow.volume;
        sample.muted = self.slow.muted;
        sample.mic_volume = self.slow.mic_volume;
        sample.mic_muted = self.slow.mic_muted;
        sample.brightness = self.slow.brightness;

        self.at = Some(now);
        sample
    }
}

/// The worker loop: measure each job and answer through `sink`, in order.
///
/// A panic in one measurement must not kill the thread — the tick thread
/// would wait forever for an answer that never comes and `asked` would
/// never clear. The panic is logged, a placeholder answer frees the slot,
/// and the next job is measured normally.
fn run_worker<F>(
    jobs: std::sync::mpsc::Receiver<Job>,
    sink: smithay::reexports::calloop::channel::Sender<Slow>,
    measure: F,
) where
    F: FnMut(&Job) -> Slow,
{
    let mut measure = measure;
    for job in jobs {
        let slow = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| measure(&job))) {
            Ok(slow) => slow,
            Err(_) => {
                tracing::warn!("status sampler panicked; skipping this sample");
                Slow {
                    sampled: job.sampled(),
                    osd: job.osd,
                    epoch: job.epoch,
                    ..Slow::default()
                }
            }
        };
        // A closed channel is the compositor going away.
        if sink.send(slow).is_err() {
            return;
        }
    }
}

/// Everything that has to be waited for, in one pass. On the worker thread,
/// except where there is no worker.
///
/// Nothing in here may wait forever: `wedged` carries the mounts whose
/// `statvfs` has already refused to answer, and every command is given a
/// deadline and killed. What this returns is an answer, which is what frees
/// the slot the next tick asks in.
fn measure(job: &Job, wedged: &mut WedgedMounts) -> Slow {
    // Before anything is read: a job that changes the sink is measured as the
    // change left it, which is the reason it waits for `wpctl` at all.
    for args in &job.set {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        wpctl(&args);
    }
    let brightness = job.brightness.and_then(change_brightness);

    let (disk_free, disk_total) = disk_usage("/", wedged).unwrap_or((UNMEASURED, UNMEASURED));
    let mut slow = Slow {
        disk_free,
        disk_total,
        sampled: job.sampled(),
        brightness,
        osd: job.osd,
        epoch: job.epoch,
        ..Slow::default()
    };

    for path in &job.mounts {
        let (free, total) = disk_usage(path, wedged).unwrap_or((UNMEASURED, UNMEASURED));
        slow.mounts.push(MountUsage {
            path: path.clone(),
            free,
            total,
        });
    }

    if job.want_volume {
        let (volume, muted) = audio_state(SINK);
        slow.volume = volume;
        slow.muted = muted;
    }

    if job.want_mic {
        let (volume, muted) = audio_state(SOURCE);
        slow.mic_volume = volume;
        slow.mic_muted = muted;
    }

    slow
}

/// How long one figure the sampler waits for may take before it is given up
/// on.
///
/// Every one of them answers in milliseconds — a `statvfs` on a live mount, one
/// `wpctl get-volume`, one `brightnessctl set`. The deadline exists for the
/// ones that answer never: a mount whose server has gone away, a `wpctl`
/// waiting on a session bus that has, a `brightnessctl` blocked on a controller
/// that has stopped responding. Those used to be waited for forever, which
/// wedged `in_flight`; because `in_flight` is what says the sampler is busy,
/// the tick then stopped asking, the bar froze at its last sample, and every
/// volume and brightness key coalesced into a change waiting for an answer that
/// could not come.
const MEASURE_DEADLINE: Duration = Duration::from_secs(2);

/// Wait for `child` to exit, killing it once `deadline` has passed.
///
/// `Ok(true)` is a child that finished on its own, `Ok(false)` one that had to
/// be killed — which is the only thing to do with a `wpctl` stuck on a session
/// bus that is not answering, since leaving it behind would leak one process
/// per tick.
fn wait_until_exit(child: &mut std::process::Child, deadline: Duration) -> std::io::Result<bool> {
    let started = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            return Ok(true);
        }
        if started.elapsed() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
        // Five milliseconds is less than a tick of the sampler and more than
        // `wpctl` takes to answer; this is the wait between two checks, not a
        // deadline of its own.
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `Command::output`, but a child that overruns `deadline` is killed and
/// reported as no answer at all.
fn output_within(
    command: &mut std::process::Command,
    deadline: Duration,
) -> std::io::Result<Option<std::process::Output>> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    if !wait_until_exit(&mut child, deadline)? {
        return Ok(None);
    }
    child.wait_with_output().map(Some)
}

/// `Command::status`, but a child that overruns `deadline` is killed and
/// reported as no answer at all.
fn status_within(
    command: &mut std::process::Command,
    deadline: Duration,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let mut child = command.spawn()?;
    if !wait_until_exit(&mut child, deadline)? {
        return Ok(None);
    }
    child.wait().map(Some)
}

fn change_brightness(delta: i32) -> Option<f64> {
    let step = relative_percent(delta);
    let mut command = std::process::Command::new("brightnessctl");
    command.args(["-m", "set", &step]);
    let output = match output_within(&mut command, MEASURE_DEADLINE) {
        Ok(Some(output)) => output,
        Ok(None) => {
            tracing::warn!("brightnessctl set {step}: no answer in {MEASURE_DEADLINE:?}");
            return None;
        }
        // No `brightnessctl` at all is an ordinary machine: a panel with no
        // backlight, or a tool that is not installed.
        Err(_) => return None,
    };
    if !output.status.success() {
        tracing::warn!("brightnessctl set {step}: {}", output.status);
        return None;
    }
    parse_brightness(&String::from_utf8_lossy(&output.stdout))
}

fn parse_brightness(text: &str) -> Option<f64> {
    text.split(|c: char| c == ',' || c.is_whitespace() || c == '(' || c == ')')
        .filter_map(|part| part.strip_suffix('%'))
        .find_map(|part| part.parse::<f64>().ok())
        .map(|percent| (percent / 100.0).clamp(0.0, 1.0))
}

/// The one, five and fifteen minute load averages.
fn load_average() -> [f64; 3] {
    let Ok(text) = std::fs::read_to_string("/proc/loadavg") else {
        return [0.0; 3];
    };
    let mut values = text.split_whitespace();
    let mut out = [0.0; 3];
    for slot in out.iter_mut() {
        *slot = values.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    }
    out
}

/// The wire's "could not be measured" sentinel, matching the bar's other
/// numeric levels: an unavailable number is `-1` (see `state::publish_status`).
/// Zero is never an absence — a full filesystem reports exactly that.
const UNMEASURED: f64 = -1.0;

/// Free and total bytes on the filesystem holding `path`, or `None` when it
/// could not be measured.
///
/// The `statvfs` itself happens on a thread of its own, given
/// [`MEASURE_DEADLINE`] to answer in, because a filesystem whose server has
/// gone away answers never: `statvfs` on a dead NFS mount blocks in the kernel
/// and cannot be interrupted, so the thread that entered it is lost. Losing
/// one is survivable; losing one every tick is not, which is what asking again
/// would do, so `wedged` remembers a path that did not answer and reports
/// nothing for it — the same figures a mount that cannot be stat'd already
/// reports, and a widget with no figures is already how such a mount draws.
/// The entry carries when the answer was given up on, and after
/// [`WEDGED_REPROBE_AFTER`] the mount is measured once more: a filesystem
/// that recovered while hidden comes back within a minute, at the price of
/// one possibly-lost thread per minute per wedged mount, which is the bound
/// this deadline exists to keep. A reprobe that answers clears the entry; one
/// that does not restarts the interval.
///
/// An unreadable mount used to answer `(0.0, 0.0)`, which is exactly what a
/// completely full filesystem answers. The bar hid its disk module for both,
/// so the one reading that matters — a disk with no space left — was the one
/// it was least likely to show.
fn disk_usage(path: &str, wedged: &mut WedgedMounts) -> Option<(f64, f64)> {
    disk_usage_within(path, wedged, MEASURE_DEADLINE, disk_usage_now)
}

/// [`disk_usage`] with the deadline and the call passed in, so a mount that
/// hangs can be tested without a filesystem that hangs.
fn disk_usage_within<F>(
    path: &str,
    wedged: &mut WedgedMounts,
    deadline: Duration,
    stat: F,
) -> Option<(f64, f64)>
where
    F: Fn(&str) -> Option<(f64, f64)> + Send + Sync + 'static,
{
    if wedged.contains(path) {
        return None;
    }
    let stat = std::sync::Arc::new(stat);
    let (tx, rx) = std::sync::mpsc::channel();
    let owned = path.to_owned();
    let asked = std::sync::Arc::clone(&stat);
    let spawned = std::thread::Builder::new()
        .name("viewport-statvfs".to_owned())
        .spawn(move || {
            let _ = tx.send(asked(&owned));
        });
    if spawned.is_err() {
        // No thread to be had: ask where we stand, as before.
        return stat(path);
    }
    match rx.recv_timeout(deadline) {
        Ok(usage) => {
            // An answer forgets the wedge, whether it came back inside the
            // interval or on the reprobe that proved the mount healthy.
            wedged.answered(path);
            usage
        }
        Err(_) => {
            tracing::warn!("statvfs {path}: no answer in {deadline:?}; not asking for it again");
            wedged.wedged(path);
            None
        }
    }
}

/// The `statvfs` itself, with nobody waiting on it but the thread
/// [`disk_usage`] gave it.
fn disk_usage_now(path: &str) -> Option<(f64, f64)> {
    use smithay::reexports::rustix::fs::statvfs;

    let stat = statvfs(path).ok()?;
    // f_bavail, not f_bfree: the blocks a normal process may actually use,
    // which is what "free" means to someone reading a bar.
    let frsize = stat.f_frsize as f64;
    Some((stat.f_bavail as f64 * frsize, stat.f_blocks as f64 * frsize))
}

/// The `wpctl` invocations one `status.volume` asks for: a relative step, a
/// mute toggle, or both, in that order.
///
/// A delta of zero and no mute is a message that asks for nothing, and asking
/// `wpctl` for a zero step is still two processes; it comes back empty and
/// nothing is queued.
fn audio_args(node: &str, delta: Option<i32>, mute: bool) -> Vec<Vec<String>> {
    let mut set = Vec::new();
    if let Some(delta) = delta.filter(|delta| *delta != 0) {
        // `wpctl` spells a relative change with the sign after the unit, and
        // takes no negative number: 5%+ up, 5%- down.
        let step = relative_percent(delta);
        set.push(vec!["set-volume".to_owned(), node.to_owned(), step]);
    }
    if mute {
        set.push(vec![
            "set-mute".to_owned(),
            node.to_owned(),
            "toggle".to_owned(),
        ]);
    }
    set
}

/// The largest relative step one message may spell, in percentage points.
///
/// The delta arrives from a page, a key binding, or a scroll; nothing stops
/// a sender asking for a hundred thousand. `wpctl` takes the magnitude with
/// the sign after the unit and has no bound of its own, so the clamp belongs
/// here. One full-range step is the most any one message may ask for.
const MAX_RELATIVE_STEP: i32 = 100;

/// Spell a relative step for `wpctl` and `brightnessctl`: the magnitude
/// first, then the unit, then the sign (`5%+` up, `5%-` down), clamped to
/// [`MAX_RELATIVE_STEP`] so an out-of-range delta cannot reach the command.
fn relative_percent(delta: i32) -> String {
    let clamped = delta.clamp(-MAX_RELATIVE_STEP, MAX_RELATIVE_STEP);
    if clamped > 0 {
        format!("{clamped}%+")
    } else {
        format!("{}%-", clamped.unsigned_abs())
    }
}

/// The names `wpctl` knows the default sink and source by. A page names a
/// target as `sink` or `source` and gets one of these; it cannot name a node
/// itself, `wpctl` taking an id wherever it does not recognise a name.
pub const SINK: &str = "@DEFAULT_AUDIO_SINK@";
pub const SOURCE: &str = "@DEFAULT_AUDIO_SOURCE@";

/// Run `wpctl` and wait for it, on the worker thread, for a change the bar
/// reports. See [`Status::set_audio`], which is the only thing that asks.
///
/// Returns whether it ran and said it succeeded. A machine with no `wpctl`,
/// no session bus or no sink says so by failing here, and nothing about that
/// should take the bar or the compositor down: the measurement that follows
/// reports whatever is true. A `wpctl` that hangs instead of failing is killed
/// at [`MEASURE_DEADLINE`], because the correction that follows it — and the
/// answer that frees the sampler — must not depend on it ever finishing.
fn wpctl(args: &[&str]) -> bool {
    let mut command = std::process::Command::new("wpctl");
    command.args(args);
    match status_within(&mut command, MEASURE_DEADLINE) {
        Ok(Some(status)) if status.success() => true,
        Ok(Some(status)) => {
            tracing::warn!("wpctl {}: {status}", args.join(" "));
            false
        }
        Ok(None) => {
            tracing::warn!(
                "wpctl {}: no answer in {MEASURE_DEADLINE:?}",
                args.join(" ")
            );
            false
        }
        Err(e) => {
            tracing::warn!("wpctl {}: {e}", args.join(" "));
            false
        }
    }
}

/// The default audio node's volume and mute state, from the session's
/// PipeWire.
///
/// `node` is `@DEFAULT_AUDIO_SINK@` for the speakers a `volume` widget reads,
/// or `@DEFAULT_AUDIO_SOURCE@` for the microphone a `mic` widget reads. The
/// page cannot ask for either, any more than it can read /proc, so the
/// compositor does, through `wpctl` — the WirePlumber command line, which is
/// what a person would use for the same question. One call answers both
/// halves of one node, so a sampled tick pays for a single subprocess per
/// widget kind and nothing else.
///
/// Every failure resolves to `None` rather than an error: no `wpctl`, no
/// session bus, no sink or source — all ordinary on a machine the widget is
/// not wanted on — and none of them should take the bar down. A `wpctl` that
/// does not answer is killed at [`MEASURE_DEADLINE`] and reports `None` the
/// same way, so one wedged session bus cannot hold the answer that frees the
/// sampler.
fn audio_state(node: &str) -> (Option<f64>, Option<bool>) {
    audio_state_within(node, MEASURE_DEADLINE)
}

/// [`audio_state`] with the deadline passed in, so a `wpctl` that never
/// answers can be tested without waiting the production deadline out.
fn audio_state_within(node: &str, deadline: Duration) -> (Option<f64>, Option<bool>) {
    let mut command = std::process::Command::new("wpctl");
    command.arg("get-volume").arg(node);
    let output = match output_within(&mut command, deadline) {
        Ok(Some(output)) => output,
        Ok(None) => {
            // Killed at the deadline. The difference from "not installed" is
            // worth a line, since a `wpctl` that never answers is a wedged
            // session bus rather than an absent one.
            tracing::debug!("wpctl get-volume {node}: no answer in {deadline:?}");
            return (None, None);
        }
        Err(_) => return (None, None),
    };
    if !output.status.success() {
        return (None, None);
    }
    parse_sink(&String::from_utf8_lossy(&output.stdout))
}

/// Parse `wpctl get-volume <node>` output.
///
/// The interesting lines are `Volume: 0.45` and `Muted: yes`. `Volume` may be
/// `0.00` for a muted node, which is still a volume; the two are independent.
/// Modern `wpctl` folds the mute state into the volume line itself as a `[...]`
/// marker (`Volume: 0.45 [MUTED]`) and prints no `Muted:` line at all, so both
/// forms are read.
fn parse_sink(text: &str) -> (Option<f64>, Option<bool>) {
    let mut volume = None;
    let mut muted = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Volume:") {
            // A bracketed marker is always the mute state, which on modern
            // wpctl rides on the volume line instead of a `Muted:` line.
            if rest.contains("[MUTED]") || rest.contains('[') {
                muted = Some(true);
            }
            // Take the leading number, discarding any trailing annotation so
            // `0.60 [MUTED]` still reads as a volume. Clamp it into the
            // `0.0..=1.0` contract with the shell and refuse a non-finite
            // parse (`NaN`/`inf` parse as `f64`): a level above unity from an
            // amplifying sink must not render as 140%, a negative bogus level
            // must not be handed on where `None` means "could not say" (the
            // wire spells `None` as `-1.0`, and a real `-0.20` reading would
            // otherwise survive into the bar as a level), and a word where a
            // number belongs is absent, not a level. Clamping a negative to
            // `0.0` is a deliberate choice, distinct from `display_audio`:
            // here the line was seen, so the sink exists and does have a
            // (bogus) level; `0` is the least-wrong reading of it, whereas a
            // sample that never measured is `None` and stays hidden.
            volume = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|level| level.is_finite())
                .map(|level| level.clamp(0.0, 1.0));
        } else if let Some(rest) = line.strip_prefix("Muted:") {
            muted = match rest.trim() {
                "yes" => Some(true),
                "no" => Some(false),
                _ => None,
            };
        }
    }
    (volume, muted)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROC_STAT: &str = "\
cpu  100 20 30 500 10 0 5 0 0 0
cpu0 50 10 15 250 5 0 2 0 0 0
intr 12345
";

    #[test]
    fn the_aggregate_cpu_line_is_the_one_that_counts() {
        let times = parse_cpu(PROC_STAT).expect("should parse");
        // 100+20+30+500+10+0+5+0
        assert_eq!(times.total, 665);
        // idle + iowait, because neither was doing work.
        assert_eq!(times.idle, 510);
    }

    #[test]
    fn the_first_sample_has_nothing_to_compare_against() {
        // A percentage needs two readings; reporting zero would be a lie that
        // looks like an idle machine.
        let times = parse_cpu(PROC_STAT).unwrap();
        assert_eq!(cpu_percent(CpuTimes::default(), times), None);
    }

    #[test]
    fn cpu_is_the_share_of_the_delta_that_was_not_idle() {
        let previous = CpuTimes {
            total: 1000,
            idle: 800,
        };
        let current = CpuTimes {
            total: 1100,
            idle: 850,
        };
        // 100 ticks passed, 50 of them idle.
        assert_eq!(cpu_percent(previous, current), Some(50.0));
    }

    #[test]
    fn counters_going_backwards_are_not_a_delta() {
        // /proc/stat should never go backwards, but a suspended machine and a
        // reset counter both look like this and neither is 4 billion percent.
        let previous = CpuTimes {
            total: 1000,
            idle: 500,
        };
        assert_eq!(
            cpu_percent(
                previous,
                CpuTimes {
                    total: 900,
                    idle: 400
                }
            ),
            None
        );
    }

    #[test]
    fn memory_used_is_total_minus_available() {
        let text = "\
MemTotal:       16000000 kB
MemFree:          500000 kB
MemAvailable:    4000000 kB
Buffers:          100000 kB
";
        // Not MemFree: a machine with a warm cache would read as almost full.
        let used = parse_memory(text).expect("should parse");
        assert!((used - 75.0).abs() < 0.001, "{used}");
    }

    #[test]
    fn a_meminfo_without_a_total_is_absent_rather_than_zero() {
        assert_eq!(parse_memory("MemAvailable: 100 kB\n"), None);
        assert_eq!(parse_memory(""), None);
    }

    const PROC_NET: &str = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 1000000    1000    0    0    0     0          0         0  1000000    1000    0    0    0     0       0          0
  eth0:  500000     500    0    0    0     0          0         0   250000     250    0    0    0     0       0          0
  wlan0: 300000     300    0    0    0     0          0         0   150000     150    0    0    0     0       0          0
";

    #[test]
    fn loopback_is_not_network_activity() {
        let (rx, tx) = parse_network(PROC_NET);
        // eth0 + wlan0, and none of lo's megabyte.
        assert_eq!(rx, 800_000);
        assert_eq!(tx, 400_000);
    }

    #[test]
    fn an_interface_going_away_does_not_report_exabytes() {
        // The totals are sums over the interfaces that exist now, so a VPN
        // dropping makes them go backwards. Unsigned subtraction wrapped and
        // the bar showed some exabytes per second for one sample.
        assert_eq!(rate(800_000, 400_000, 2.0), 0.0);
        // The ordinary case still works.
        assert_eq!(rate(400_000, 800_000, 2.0), 200_000.0);
        // And a zero interval is not a division.
        assert_eq!(rate(0, 800_000, 0.0), 0.0);
    }

    #[test]
    fn a_real_sample_reads_this_machine() {
        // Not asserting values — they are whatever the machine is doing — but
        // the shapes have to be right, and /proc is not going to be missing.
        let mut status = Status::default();
        let first = status.sample();
        assert!(first.cpu.is_none(), "the first sample cannot know");
        assert!(first.memory.is_some(), "meminfo should be readable");
        assert!(first.disk_total > 0.0, "the root filesystem has a size");

        // Long enough for the clock to advance. Back to back, /proc/stat has
        // not changed and there is genuinely nothing to compare — which is the
        // code being right rather than wrong.
        std::thread::sleep(std::time::Duration::from_millis(60));
        let second = status.sample();
        let cpu = second.cpu.expect("the second sample can compare");
        assert!((0.0..=100.0).contains(&cpu), "cpu out of range: {cpu}");
    }

    #[test]
    fn an_unconfigured_sample_wants_no_volume_or_mounts() {
        // The default `Status` is the no-widget bar: it must not stat extra
        // mounts or spawn wpctl when nobody asked, and the extra fields stay
        // empty rather than lying.
        let mut status = Status::default();
        let sample = status.sample();
        assert!(sample.mounts.is_empty());
        assert_eq!(sample.volume, None);
        assert_eq!(sample.muted, None);
        assert_eq!(sample.mic_volume, None);
        assert_eq!(sample.mic_muted, None);
    }

    #[test]
    fn configured_mounts_are_each_reported() {
        // Every path a widget asked for comes back as its own entry, in
        // order; the root mount is only omitted when nobody asked for it.
        let mut status = Status::default();
        status.configure(
            vec!["/home".to_owned(), "/mnt/data".to_owned()],
            false,
            false,
            true,
        );
        let sample = status.sample();
        let paths: Vec<&str> = sample.mounts.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(paths, ["/home", "/mnt/data"]);
        // Mounts that exist have a size; the default disk numbers still
        // describe the root mount regardless.
        assert!(sample.disk_total > 0.0);
    }

    #[test]
    fn the_displayed_reduction_rounds_where_the_shell_rounds() {
        // The signature has to be finer than the display in the same places
        // and no coarser; otherwise a change the bar shows would be compared
        // equal and never sent. These are the shell's own rules.
        assert_eq!(display_percent(Some(12.4)), Some(12));
        assert_eq!(display_percent(Some(-1.0)), None, "the absent sentinel");
        assert_eq!(display_bytes(0.0), DisplayedBytes::Zero);
        assert_eq!(
            display_bytes(1024.0),
            DisplayedBytes::Tenths {
                unit: 1,
                tenths: 10
            },
            "1.0K"
        );
        assert_eq!(
            display_bytes(10.0 * 1024.0),
            DisplayedBytes::Rounded {
                unit: 1,
                rounded: 10
            },
            "10K"
        );
        assert_eq!(
            display_bytes(1.5 * 1024.0),
            DisplayedBytes::Tenths {
                unit: 1,
                tenths: 15
            },
            "1.5K"
        );
        assert_ne!(
            display_bytes(9.9 * 1024.0),
            display_bytes(10.0 * 1024.0),
            "9.9K and 10K are different widget text"
        );
        assert_eq!(display_audio(Some(0.444), Some(false)), Some((44, false)));
        assert_eq!(display_audio(Some(-1.0), Some(true)), None);
        assert_eq!(display_audio(Some(0.66), None), Some((66, false)));
    }

    #[test]
    fn a_full_disk_still_draws_while_an_unmeasurable_one_hides() {
        // A filesystem with no blocks left is exactly the reading worth
        // showing; only a failed `statvfs` is hidden. Both used to reduce to
        // the same `0.0`, so the widget vanished when the disk filled up.
        let full = Sample {
            disk_free: 0.0,
            disk_total: 64.0 * 1024.0 * 1024.0 * 1024.0,
            ..Sample::default()
        };
        assert_eq!(
            Displayed::of(&full).disk_free,
            Some(DisplayedBytes::Zero),
            "a full filesystem draws 0B"
        );

        // `disk_usage` spells "could not measure" as the same `-1` sentinel the
        // audio and percentage readings use, and that alone hides the module.
        let unmeasurable = Sample {
            disk_free: -1.0,
            disk_total: -1.0,
            ..Sample::default()
        };
        assert_eq!(Displayed::of(&unmeasurable).disk_free, None);
    }

    #[test]
    fn a_periodic_sample_only_goes_out_when_the_bar_would_change() {
        let mut status = Status::default();
        status.configure(Vec::new(), true, false, true);
        let base = Sample {
            cpu: Some(12.4),
            memory: Some(33.2),
            load: [1.234, 0.5, 0.25],
            net_rx: 1024.4,
            net_tx: 0.0,
            disk_free: 1024.0 * 1024.0 * 1024.0,
            volume: Some(0.444),
            muted: Some(false),
            ..Sample::default()
        };
        let now = Instant::now();

        // Nothing published yet: the first sample always goes out.
        assert!(status.should_publish_periodic(&base, Duration::from_secs(30), now));

        // Every difference here is below what its widget draws.
        let below = Sample {
            cpu: Some(12.1),
            load: [1.2344, 0.5, 0.25],
            net_rx: 1024.1,
            volume: Some(0.4441),
            ..base.clone()
        };
        assert!(
            !status.should_publish_periodic(&below, Duration::from_secs(30), now),
            "rounding differences the bar cannot show are not an update"
        );

        // ... but a displayed percentage moving by one is.
        let changed = Sample {
            cpu: Some(12.6),
            ..below.clone()
        };
        assert!(status.should_publish_periodic(&changed, Duration::from_secs(30), now));

        // A mute glyph changing is a change even at the same percentage.
        let muted = Sample {
            muted: Some(true),
            ..changed.clone()
        };
        assert!(status.should_publish_periodic(&muted, Duration::from_secs(30), now));

        // Every published sample also refreshes the baseline, so repeating it
        // is not an update.
        assert!(!status.should_publish_periodic(&muted, Duration::from_secs(30), now));
    }

    #[test]
    fn a_heartbeat_publishes_an_unchanged_sample_for_a_fresh_shell() {
        let mut status = Status::default();
        status.configure(Vec::new(), false, false, true);
        let sample = Sample {
            cpu: Some(10.0),
            ..Sample::default()
        };
        let now = Instant::now();
        let heartbeat = Duration::from_secs(30);

        assert!(status.should_publish_periodic(&sample, heartbeat, now));
        assert!(!status.should_publish_periodic(&sample, heartbeat, now + Duration::from_secs(29)));
        assert!(status.should_publish_periodic(&sample, heartbeat, now + Duration::from_secs(30)));
    }

    #[test]
    fn a_forced_publish_ignores_an_unchanged_sample() {
        let mut status = Status::default();
        status.configure(Vec::new(), false, false, true);
        let sample = Sample {
            cpu: Some(10.0),
            ..Sample::default()
        };
        let now = Instant::now();
        assert!(status.should_publish_periodic(&sample, Duration::from_secs(30), now));
        status.force_publish();
        assert!(
            status.should_publish_periodic(&sample, Duration::from_secs(30), now),
            "a shell that just connected has no state, changed or not"
        );
    }

    #[test]
    fn a_bar_with_no_status_widget_does_not_sample() {
        // Only an explicit no-status bar turns this off; the default is the
        // sampler that has always run.
        assert!(Status::default().wanted());
        let mut status = Status::default();
        status.configure(Vec::new(), false, false, false);
        assert!(!status.wanted());
    }

    #[test]
    fn a_volume_change_is_a_step_then_a_toggle() {
        // What `status.volume` turns into, without running any of it: the sign
        // goes after the unit, a fall is spelled as a positive number down, and
        // a message that asks for both gets the change before the toggle so the
        // measurement that follows describes the end state.
        assert_eq!(
            audio_args(SINK, Some(5), false),
            [["set-volume", SINK, "5%+"]]
        );
        assert_eq!(
            audio_args(SINK, Some(-5), false),
            [["set-volume", SINK, "5%-"]]
        );
        assert_eq!(
            audio_args(SOURCE, Some(3), true),
            [
                vec!["set-volume", SOURCE, "3%+"],
                vec!["set-mute", SOURCE, "toggle"],
            ]
        );
        assert_eq!(audio_args(SINK, None, true), [["set-mute", SINK, "toggle"]]);
    }

    #[test]
    fn a_volume_message_that_asks_for_nothing_runs_nothing() {
        // A zero step with no toggle is still two forks if it is passed on.
        // Nothing is queued, and the caller is told it need not sample.
        assert!(audio_args(SINK, Some(0), false).is_empty());
        assert!(audio_args(SINK, None, false).is_empty());
        let mut status = Status::default();
        assert!(
            !status.set_audio(SINK, Some(0), false),
            "nothing to do, so nothing to report"
        );
    }

    #[test]
    fn only_a_sample_frees_the_slot_the_next_sample_asks_in() {
        // A change's answer arrives through the same channel as a sample's, and
        // must not be mistaken for one: the tick that queued a sample is still
        // waiting for it, and a second queued behind it would have the
        // compositor asking faster than the worker answers.
        let mut status = Status {
            asked: true,
            ..Status::default()
        };

        let changed = Slow {
            volume: Some(0.4),
            sampled: false,
            ..Slow::default()
        };
        assert!(
            status.absorb(changed).0,
            "the volume moved, so the bar hears"
        );
        assert!(
            status.asked,
            "the sample that was asked for is still coming"
        );

        let sampled = Slow {
            volume: Some(0.4),
            sampled: true,
            ..Slow::default()
        };
        assert!(
            !status.absorb(sampled).0,
            "nothing moved since the last answer"
        );
        assert!(!status.asked, "and now the next tick may ask again");
    }

    #[test]
    fn a_worker_answers_without_the_sampler_waiting() {
        // With a worker the slow half is asked for and not waited for: the
        // sample that asks reports the previous answer, and the one after the
        // answer arrives reports it. What the compositor must never do is block
        // on a `statvfs` or a `wpctl` on its own thread.
        let mut loop_ = smithay::reexports::calloop::EventLoop::<Option<Slow>>::try_new()
            .expect("an event loop");
        let (sender, source) = smithay::reexports::calloop::channel::channel::<Slow>();
        loop_
            .handle()
            .insert_source(source, |event, _, taken: &mut Option<Slow>| {
                if let smithay::reexports::calloop::channel::Event::Msg(slow) = event {
                    *taken = Some(slow);
                }
            })
            .expect("the channel source");

        let mut status = Status::default();
        status.start(sender).expect("the worker should start");
        status.configure(vec!["/".to_owned()], false, false, true);

        // Nothing has come back yet, so this reports the seed — the root
        // filesystem, and no mounts.
        let first = status.sample();
        assert!(first.disk_total > 0.0, "the seed has the root filesystem");
        assert!(first.mounts.is_empty(), "the worker has not answered yet");

        let mut taken = None;
        while taken.is_none() {
            loop_
                .dispatch(std::time::Duration::from_secs(2), &mut taken)
                .expect("the loop should run");
        }
        status.absorb(taken.expect("the worker should answer"));

        let second = status.sample();
        let paths: Vec<&str> = second.mounts.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(paths, ["/"]);
    }

    #[test]
    fn only_a_changed_volume_is_worth_a_message_of_its_own() {
        // A disk figure that drifted by a block is not; it goes out with the
        // next tick. A volume that changed is, because a scroll on the bar is
        // answered by re-sampling and has to show at once.
        let mut status = Status::default();
        assert!(!status.absorb(Slow::default()).0, "nothing changed");
        assert!(
            !status
                .absorb(Slow {
                    disk_free: 1.0,
                    ..Slow::default()
                })
                .0,
            "a disk figure waits for the tick"
        );
        assert!(
            status
                .absorb(Slow {
                    disk_free: 1.0,
                    volume: Some(0.5),
                    ..Slow::default()
                })
                .0,
            "a volume does not"
        );
    }

    #[test]
    fn the_sink_parses_volume_and_mute() {
        let (volume, muted) = parse_sink("Volume: 0.45\nMuted: no\n");
        assert_eq!(volume, Some(0.45));
        assert_eq!(muted, Some(false));
    }

    #[test]
    fn a_muted_sink_still_reports_a_volume() {
        // Muted and quiet are different facts; `0.00` is a volume like any
        // other.
        let (volume, muted) = parse_sink("Volume: 0.00\nMuted: yes\n");
        assert_eq!(volume, Some(0.0));
        assert_eq!(muted, Some(true));
    }

    #[test]
    fn a_modern_muted_sink_marks_mute_on_the_volume_line() {
        // Modern wpctl folds the mute state into the volume line as a `[...]`
        // marker and prints no `Muted:` line. The trailing marker must not
        // swallow the volume, or a right-clicked mute would blank the widget.
        let (volume, muted) = parse_sink("Volume: 0.60 [MUTED]\n");
        assert_eq!(volume, Some(0.6));
        assert_eq!(muted, Some(true));
        // Unmuted there is no marker at all.
        let (volume, muted) = parse_sink("Volume: 0.60\n");
        assert_eq!(volume, Some(0.6));
        assert_eq!(muted, None);
    }

    #[test]
    fn a_sink_that_says_nothing_is_absent() {
        // No default sink: wpctl prints an error instead of a Volume line.
        let (volume, muted) = parse_sink("No default audio sink found.\n");
        assert_eq!(volume, None);
        assert_eq!(muted, None);
    }

    #[test]
    fn brightnessctl_readback_becomes_a_bounded_fraction() {
        assert_eq!(
            parse_brightness("intel_backlight,backlight,48000,47%,102400\n"),
            Some(0.47)
        );
        assert_eq!(
            parse_brightness("Updated device 'panel':\nCurrent brightness: 1024 (100%)\n"),
            Some(1.0)
        );
        assert_eq!(parse_brightness("no percentage here"), None);
    }

    #[test]
    fn requested_feedback_survives_worker_delivery() {
        let mut status = Status {
            slow: Slow {
                volume: Some(0.4),
                muted: Some(false),
                mic_volume: Some(0.3),
                mic_muted: Some(true),
                mounts: vec![MountUsage {
                    path: "/home".to_owned(),
                    free: 10.0,
                    total: 20.0,
                }],
                ..Slow::default()
            },
            ..Status::default()
        };
        let (changed, osd) = status.absorb(Slow {
            brightness: Some(0.62),
            osd: Some(viewport_ipc::event::StatusOsd::Brightness),
            ..Slow::default()
        });
        assert!(!changed, "brightness is not an audio-widget update");
        assert_eq!(osd, Some(viewport_ipc::event::StatusOsd::Brightness));
        assert_eq!(status.slow.brightness, Some(0.62));
        assert_eq!(status.slow.volume, Some(0.4));
        assert_eq!(status.slow.mic_volume, Some(0.3));
        assert_eq!(status.slow.mounts[0].path, "/home");
    }

    #[test]
    fn relative_steps_handle_the_full_signed_range() {
        assert_eq!(relative_percent(5), "5%+");
        assert_eq!(relative_percent(-5), "5%-");
        // A step past one full range is clamped at the spelling (see
        // `an_out_of_range_delta_is_clamped_before_it_reaches_wpctl`);
        // `i32::MIN` must not overflow the magnitude.
        assert_eq!(relative_percent(i32::MIN), "100%-");
    }

    #[test]
    fn a_volume_above_one_is_clamped_to_one_and_below_zero_to_zero() {
        // `wpctl` can report above unity (every WirePlumber allows >100%
        // until `-l` clamps it) and a malformed reply can say anything at
        // all. The contract with the shell is `0.0..=1.0`, or absent: a
        // 1.40 must not render as 140%, and a negative bogus level must not
        // survive as one either — the line was seen, so clamping to 0 is the
        // least-wrong reading, distinct from a sample that never measured.
        assert_eq!(parse_sink("Volume: 1.40\n"), (Some(1.0), None));
        assert_eq!(
            parse_sink("Volume: 2.00\nMuted: no\n"),
            (Some(1.0), Some(false))
        );
        assert_eq!(parse_sink("Volume: -0.20\n"), (Some(0.0), None));
        assert_eq!(parse_sink("Volume: 0.00\n"), (Some(0.0), None));
        assert_eq!(parse_sink("Volume: 1.00\n"), (Some(1.0), None));
    }

    #[test]
    fn a_malformed_volume_reply_is_absent_rather_than_a_number() {
        // Every flavour of nonsense `wpctl` (or a future version) might
        // print in place of a level: no number, a word, NaN/infinity that
        // `f64::from_str` happily accepts, and an empty reply. All of
        // these must come back as "could not say", never as a level the
        // bar then rounds and draws.
        for reply in [
            "Volume: \n",
            "Volume: loud\n",
            "Volume: NaN\n",
            "Volume: inf\n",
            "Volume: -inf\n",
            "",
            "Volume:0.45x\n",
        ] {
            let (volume, _) = parse_sink(reply);
            assert_eq!(volume, None, "reply {reply:?} must have no volume");
        }
        // The mute half is independent: an unparseable volume beside a
        // readable mute still reports the mute.
        assert_eq!(parse_sink("Volume: loud\nMuted: yes\n"), (None, Some(true)));
    }

    #[test]
    fn a_muted_sink_restores_its_volume_when_unmuted() {
        // Mute and level are independent facts (`parse_sink` already says
        // so): the volume a muted sink reports is the one it comes back
        // at. Pin both directions so a future "0.00 when muted" reading
        // cannot silently zero the restore.
        assert_eq!(
            parse_sink("Volume: 0.45 [MUTED]\n"),
            (Some(0.45), Some(true))
        );
        assert_eq!(parse_sink("Volume: 0.45\n"), (Some(0.45), None));
        assert_eq!(
            parse_sink("Volume: 0.45\nMuted: yes\n"),
            (Some(0.45), Some(true))
        );
        assert_eq!(
            parse_sink("Volume: 0.45\nMuted: no\n"),
            (Some(0.45), Some(false))
        );
    }

    #[test]
    fn a_displayed_volume_is_clamped_to_the_hundred_percent_the_widget_draws() {
        // `display_audio` is the reduction the periodic tick publishes on;
        // it must not hand the shell a percent past the bar's own range,
        // and a non-finite level draws nothing rather than every percent.
        // A negative is the wire's absent sentinel (`-1.0`, see
        // `state::publish_status`), so it draws nothing too: clamping it to
        // 0 would publish a phantom 0% muted widget for "could not say".
        assert_eq!(display_audio(Some(1.40), Some(false)), Some((100, false)));
        assert_eq!(display_audio(Some(-0.20), Some(true)), None);
        assert_eq!(display_audio(Some(-1.0), Some(true)), None);
        assert_eq!(display_audio(Some(f64::NAN), None), None);
        assert_eq!(display_audio(Some(f64::INFINITY), None), None);
        assert_eq!(display_audio(Some(f64::NEG_INFINITY), None), None);
        // The boundary itself is a real reading and still draws.
        assert_eq!(display_audio(Some(0.0), Some(true)), Some((0, true)));
    }

    #[test]
    fn an_out_of_range_delta_is_clamped_before_it_reaches_wpctl() {
        // The delta is percentage points from a page, a binding, or a
        // scroll: nothing stops a sender asking for +-100000. `wpctl`
        // takes the sign after the unit and has no bound of its own on
        // what it accepts, so the clamp belongs here, at the spelling of
        // the command. One full-range step is the most a single message
        // may ask for.
        assert_eq!(
            audio_args(SINK, Some(150), false),
            vec![vec![
                "set-volume".to_owned(),
                SINK.to_owned(),
                "100%+".to_owned()
            ]]
        );
        assert_eq!(
            audio_args(SINK, Some(-150), false),
            vec![vec![
                "set-volume".to_owned(),
                SINK.to_owned(),
                "100%-".to_owned()
            ]]
        );
        assert_eq!(
            audio_args(SINK, Some(i32::MAX), false),
            vec![vec![
                "set-volume".to_owned(),
                SINK.to_owned(),
                "100%+".to_owned()
            ]]
        );
        assert_eq!(
            audio_args(SINK, Some(i32::MIN), false),
            vec![vec![
                "set-volume".to_owned(),
                SINK.to_owned(),
                "100%-".to_owned()
            ]]
        );
        // In-range steps pass through untouched.
        assert_eq!(
            audio_args(SINK, Some(5), false),
            vec![vec![
                "set-volume".to_owned(),
                SINK.to_owned(),
                "5%+".to_owned()
            ]]
        );
        assert_eq!(
            audio_args(SINK, Some(-5), false),
            vec![vec![
                "set-volume".to_owned(),
                SINK.to_owned(),
                "5%-".to_owned()
            ]]
        );
        // And `relative_percent` itself, which brightness shares, carries
        // the same bound so no caller can spell an unbounded step.
        assert_eq!(relative_percent(150), "100%+");
        assert_eq!(relative_percent(-150), "100%-");
        assert_eq!(relative_percent(i32::MAX), "100%+");
        assert_eq!(relative_percent(i32::MIN), "100%-");
    }

    #[test]
    fn a_missing_wpctl_is_absent_rather_than_an_error_or_a_level() {
        // The backend-fallback case, for the only backend this path uses:
        // `wpctl` not installed (or not on PATH). `audio_state` must say
        // `(None, None)` — the widget hides — and `wpctl` (the setter)
        // must report failure without panicking, so the measurement that
        // follows simply reports whatever is true. Point PATH at an empty
        // directory: neither `wpctl` nor a shell to fall back on can be
        // found there. (`paplay` was the PulseAudio-era spelling of this;
        // there is no paplay fallback in this tree — playback is in-process
        // PipeWire in `sound.rs` — so the missing-backend pin is on wpctl.)
        //
        // The restore is a guard, not a trailing statement, so a panic in
        // either call below cannot leave PATH empty for the rest of the
        // suite (the shape `ipc::tests` uses for its env var). PATH is
        // process-global while tests run on threads, so another test
        // spawning a process in the window would also see no backend —
        // which is why the window is kept to exactly the two calls pinned.
        struct RestorePath(Option<std::ffi::OsString>);
        impl Drop for RestorePath {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(previous) => unsafe { std::env::set_var("PATH", previous) },
                    None => unsafe { std::env::remove_var("PATH") },
                }
            }
        }

        let empty = std::env::temp_dir().join(format!(
            "viewport-no-wpctl-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&empty);
        std::fs::create_dir_all(&empty).expect("an empty PATH directory");
        // SAFETY: restored by the guard on drop, including panic; see above.
        let _restore = RestorePath(std::env::var_os("PATH"));
        unsafe { std::env::set_var("PATH", &empty) };
        let state = audio_state(SINK);
        let ran = wpctl(&["get-volume", SINK]);
        drop(_restore);
        let _ = std::fs::remove_dir_all(&empty);
        assert_eq!(state, (None, None), "no wpctl, no level to report");
        assert!(!ran, "no wpctl, nothing ran");
    }

    #[test]
    fn a_sample_nobody_is_listening_for_asks_the_worker_for_nothing() {
        // A tick with no shell attached would have its answer broadcast to an
        // empty map and posted to no page, so the half that forks `wpctl` for
        // the sink and the source, and `statvfs`es every configured mount, is
        // not asked for — every two seconds, forever, for nobody.
        let (mut status, rx) = held_worker();
        status.configure(vec!["/home".to_owned()], true, true, true);
        let heard = status.sample_with_slow(false);
        assert!(
            rx.try_recv().is_err(),
            "the worker was asked for a sample nobody can hear"
        );
        // The `/proc` half still ran: it is what the next CPU and network
        // figures are rates against, attached or not.
        assert!(heard.memory.is_some(), "memory is read either way");

        // ... and an attached bar is asked for its sample as before.
        status.sample_with_slow(true);
        let job = rx.try_recv().expect("an attached bar gets its sample");
        assert!(job.want_volume && job.want_mic, "two wpctl runs");
        assert_eq!(job.mounts, ["/home".to_owned()], "a statvfs each");
    }

    /// A `Status` whose worker is held: the receiver stays in the test, so
    /// jobs queue in the channel exactly until the test drains them, which
    /// is what a sampler stuck in a `statvfs` looks like from here.
    fn held_worker() -> (Status, std::sync::mpsc::Receiver<Job>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let status = Status {
            jobs: Some(tx),
            ..Status::default()
        };
        (status, rx)
    }

    #[test]
    fn a_slow_sampler_is_skipped_rather_than_queued() {
        // Ticks are two seconds apart and a `wpctl` answers in
        // milliseconds, but one dead NFS mount answers never. While the
        // sampler is busy the tick reports the last answer and asks for
        // nothing: a sampler that queued faster than it drained would pile
        // up a job per tick and then work through stale ones forever.
        let (mut status, rx) = held_worker();
        status.configure(vec!["/home".to_owned()], true, true, true);
        status.sample();
        status.sample();
        status.sample();
        assert!(status.asked, "one sample is in flight");
        let job = rx.try_recv().expect("the first tick asked once");
        assert_eq!(job.mounts, ["/home".to_owned()]);
        assert!(
            rx.try_recv().is_err(),
            "ticks while the sampler is busy ask for nothing more"
        );
    }

    #[test]
    fn rapid_audio_changes_coalesce_behind_a_busy_sampler() {
        // A scroll wheel asks faster than `wpctl` answers. Behind a busy
        // sampler those asks must not become a job each — the queue would
        // grow at wheel speed and the worker would spend its life applying
        // steps nobody is looking at any more. They coalesce into one job
        // carrying the accumulated step and the toggle parity, flushed when
        // the sampler next answers.
        let (mut status, rx) = held_worker();
        status.configure(Vec::new(), false, false, true);
        status.sample(); // the sampling job: the sampler is busy now
        assert!(!status.set_audio(SINK, Some(5), false));
        assert!(!status.set_audio(SINK, Some(5), true));
        assert!(!status.set_audio(SINK, Some(5), false));

        let first = rx.try_recv().expect("the sampling job");
        assert!(first.set.is_empty(), "it is the tick's, not a change");
        // The sampler finishes that job; its answer frees the way.
        status.absorb(Slow {
            sampled: true,
            ..Slow::default()
        });
        let coalesced = rx.try_recv().expect("one coalesced change job");
        assert_eq!(
            coalesced.set,
            audio_args(SINK, Some(15), true),
            "three steps and one toggle, as a single job"
        );
        assert!(
            rx.try_recv().is_err(),
            "nothing else piles up behind the busy sampler"
        );
    }

    #[test]
    fn rapid_brightness_changes_coalesce_behind_a_busy_sampler() {
        // Same story at the brightness key: repeated presses behind a busy
        // sampler are one accumulated step, not a job per press.
        let (mut status, rx) = held_worker();
        status.configure(Vec::new(), false, false, true);
        assert!(!status.set_brightness(10));
        assert!(!status.set_brightness(15));
        assert!(!status.set_brightness(-5));

        let first = rx.try_recv().expect("the first brightness job");
        assert_eq!(first.brightness, Some(10));
        status.absorb(Slow {
            brightness: Some(0.1),
            osd: Some(viewport_ipc::event::StatusOsd::Brightness),
            ..Slow::default()
        });
        let coalesced = rx.try_recv().expect("one coalesced brightness job");
        assert_eq!(coalesced.brightness, Some(10), "15 and -5, accumulated");
        assert!(rx.try_recv().is_err(), "no job per press");
    }

    #[test]
    fn a_config_change_reprices_the_next_sample() {
        // A job already with the sampler was priced for the old widget set
        // — old mounts, old `wpctl` wants — and cannot be re-priced in
        // flight. Its answer must not become the sample the bar shows, and
        // the tick after it must ask again at the new price.
        let (mut status, rx) = held_worker();
        status.configure(vec!["/a".to_owned()], false, false, true);
        status.sample();
        let job = rx.try_recv().expect("the first job");
        assert_eq!(job.mounts, ["/a".to_owned()]);

        status.configure(vec!["/b".to_owned()], true, false, true);
        status.sample();
        assert!(
            rx.try_recv().is_err(),
            "the in-flight job is superseded, not duplicated"
        );

        // The old-price answer lands after the config moved. It carries the
        // epoch the first job was priced at; the tick after the config change
        // has already advanced it.
        let old_epoch = status.epoch.wrapping_sub(1);
        status.absorb(Slow {
            sampled: true,
            epoch: old_epoch,
            mounts: vec![MountUsage {
                path: "/a".to_owned(),
                free: 1.0,
                total: 2.0,
            }],
            ..Slow::default()
        });
        assert!(
            status.slow.mounts.is_empty(),
            "an answer priced for the old bar does not become the sample"
        );

        status.sample();
        let repriced = rx.try_recv().expect("the repriced job");
        assert_eq!(repriced.mounts, ["/b".to_owned()]);
        assert!(repriced.want_volume, "priced for the new widget set");

        status.absorb(Slow {
            sampled: true,
            epoch: repriced.epoch,
            mounts: vec![MountUsage {
                path: "/b".to_owned(),
                free: 1.0,
                total: 2.0,
            }],
            ..Slow::default()
        });
        let sample = status.sample();
        assert_eq!(sample.mounts[0].path, "/b");
    }

    #[test]
    fn a_sampler_panic_does_not_kill_the_tick_thread() {
        // The worker loop runs on its own thread; a panic in one measurement
        // used to take it down, leaving `asked` set forever and the bar
        // frozen at its last sample. The loop logs, answers with a
        // placeholder that frees the slot, and measures the next job.
        let mut loop_ =
            smithay::reexports::calloop::EventLoop::<Vec<Slow>>::try_new().expect("an event loop");
        let (sender, source) = smithay::reexports::calloop::channel::channel::<Slow>();
        loop_
            .handle()
            .insert_source(source, |event, _, taken: &mut Vec<Slow>| {
                if let smithay::reexports::calloop::channel::Event::Msg(slow) = event {
                    taken.push(slow);
                }
            })
            .expect("the channel source");

        let (job_tx, job_rx) = std::sync::mpsc::channel::<Job>();
        let worker = std::thread::spawn(move || {
            let mut calls = 0;
            run_worker(job_rx, sender, move |job: &Job| {
                calls += 1;
                if calls == 1 {
                    panic!("sampler exploded");
                }
                Slow {
                    sampled: job.sampled(),
                    epoch: job.epoch,
                    ..Slow::default()
                }
            });
        });

        job_tx.send(Job::default()).expect("the first job");
        job_tx.send(Job::default()).expect("the second job");
        drop(job_tx);

        let mut taken: Vec<Slow> = Vec::new();
        while taken.len() < 2 {
            loop_
                .dispatch(std::time::Duration::from_secs(2), &mut taken)
                .expect("the loop should run");
        }
        worker.join().expect("the worker thread should survive");

        assert!(
            taken[0].sampled,
            "the panic still answers, freeing the slot"
        );
        assert_eq!(taken[0].epoch, 0);
        assert!(taken[1].sampled, "the next job is measured normally");
    }

    #[test]
    fn a_mount_that_never_answers_is_asked_once() {
        // `statvfs` on a mount whose server has gone away never returns and
        // cannot be interrupted, so the thread that entered it is lost. What
        // must not happen is a thread lost per tick: the path is remembered and
        // reports nothing, which is how a mount that cannot be stat'd already
        // draws.
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Condvar, Mutex};

        let calls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let stat = {
            let calls = Arc::clone(&calls);
            let release = Arc::clone(&release);
            move |_path: &str| {
                calls.fetch_add(1, Ordering::SeqCst);
                let (lock, cvar) = &*release;
                let mut released = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*released {
                    released = cvar.wait(released).unwrap_or_else(|e| e.into_inner());
                }
                Some((1.0, 2.0))
            }
        };

        let mut wedged = WedgedMounts::default();
        // A deadline no live mount needs, against a call that never answers.
        let deadline = Duration::from_millis(50);
        assert_eq!(
            disk_usage_within("/dead", &mut wedged, deadline, stat.clone()),
            None,
            "a mount that did not answer reports nothing"
        );
        assert!(wedged.contains("/dead"), "and is not asked again");
        // The abandoned measurement has been spawned; give the scheduler its
        // turn so the count below is about the second call, not about timing.
        for _ in 0..100 {
            if calls.load(Ordering::SeqCst) > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            disk_usage_within("/dead", &mut wedged, deadline, stat),
            None,
            "a wedged mount stays unmeasurable, not 'full'"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "one lost thread for the mount, not one per tick"
        );

        // Let the abandoned measurement go rather than leave it asleep in the
        // test process.
        let (lock, cvar) = &*release;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cvar.notify_all();
    }

    #[test]
    fn a_mount_that_answers_is_reported_through_the_deadline() {
        let mut wedged = WedgedMounts::default();
        let usage = disk_usage_within("/live", &mut wedged, MEASURE_DEADLINE, |_path| {
            Some((10.0, 20.0))
        });
        assert_eq!(usage, Some((10.0, 20.0)));
        assert!(wedged.since.is_empty(), "an answer is not a wedge");
    }

    #[test]
    fn a_mount_that_cannot_be_stat_d_is_unmeasurable_rather_than_empty() {
        // The whole point of the `Option`: a `statvfs` that fails must not be
        // reported as `0.0` free, which is what a completely full filesystem
        // says. `-1` on the wire is what hides the widget.
        let mut wedged = WedgedMounts::default();
        let usage = disk_usage_within("/gone", &mut wedged, MEASURE_DEADLINE, |_path| None);
        assert_eq!(usage, None, "a failed statvfs has no figures");
        assert!(
            wedged.since.is_empty(),
            "a refusal that came back is not a wedge — only silence is"
        );
    }

    #[test]
    fn a_child_that_never_answers_is_killed_at_the_deadline() {
        // A `wpctl` blocked on a session bus that is not answering must not
        // hold the job that frees the sampler. `/bin/sh` and a shell builtin
        // only, so nothing here depends on PATH — and killing the shell kills
        // the loop.
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "while :; do :; done"]);
        let started = Instant::now();
        let answer = status_within(&mut command, Duration::from_millis(100)).expect("spawned");
        assert!(
            answer.is_none(),
            "a child killed at the deadline has no answer"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait is bounded by the deadline, not by the child"
        );
    }

    #[test]
    fn a_child_that_answers_is_read_as_before() {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "printf 42"]);
        let output = output_within(&mut command, MEASURE_DEADLINE)
            .expect("spawned")
            .expect("answered");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "42");
    }

    #[test]
    fn a_wedged_mount_is_reprobed_after_the_interval_and_recovers() {
        // A mount that timed out once used to stay hidden for the whole
        // session. The wedge now carries when it happened: inside the
        // interval it is not asked again, after it the path is measured
        // once more, and an answer that comes back clears the entry.
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let stat = {
            let calls = std::sync::Arc::clone(&calls);
            move |_path: &str| {
                calls.fetch_add(1, Ordering::SeqCst);
                Some((10.0, 20.0))
            }
        };

        let mut wedged = WedgedMounts::default();
        wedged.since.insert(
            "/dead".to_owned(),
            Instant::now() - (WEDGED_REPROBE_AFTER + Duration::from_secs(1)),
        );
        assert!(!wedged.contains("/dead"), "the interval has passed");

        let usage = disk_usage_within("/dead", &mut wedged, Duration::from_secs(2), stat.clone());
        assert_eq!(usage, Some((10.0, 20.0)), "a recovered mount reports again");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "and was measured once");
        assert!(
            wedged.since.is_empty(),
            "an answering reprobe forgets the wedge"
        );

        // Wedged again just now: inside the interval, no thread is spent.
        let mut wedged = WedgedMounts::default();
        wedged.wedged("/dead");
        assert!(
            wedged.contains("/dead"),
            "a fresh wedge is inside the interval"
        );
        assert_eq!(
            disk_usage_within("/dead", &mut wedged, Duration::from_secs(2), stat),
            None
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "not probed again inside the interval"
        );
    }

    #[test]
    fn a_failed_worker_spawn_is_retried_on_a_later_tick() {
        // One spawn failure used to leave the sampler measuring inline on
        // the compositor thread for the whole session. The retry is paced
        // by the failure time: no attempt on the next tick, an attempt once
        // the interval has passed, and the successful retry takes jobs.
        use std::sync::atomic::{AtomicUsize, Ordering};

        static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

        fn refuse_then_hold(
            _jobs: std::sync::mpsc::Receiver<Job>,
            _sink: smithay::reexports::calloop::channel::Sender<Slow>,
        ) -> std::io::Result<()> {
            ATTEMPTS.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::other("refused"))
        }

        fn hold(
            jobs: std::sync::mpsc::Receiver<Job>,
            _sink: smithay::reexports::calloop::channel::Sender<Slow>,
        ) -> std::io::Result<()> {
            ATTEMPTS.fetch_add(1, Ordering::SeqCst);
            // Hold the receiver so the channel stays open; the test drains
            // the jobs through the sender it kept.
            std::thread::spawn(move || for _job in jobs {});
            Ok(())
        }

        let (sink, _source) = smithay::reexports::calloop::channel::channel::<Slow>();
        let mut status = Status {
            sink: Some(sink),
            spawn: refuse_then_hold,
            ..Status::default()
        };

        assert!(status.start(status.sink.clone().expect("a sink")).is_err());
        assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1, "the first attempt");
        assert!(
            status.jobs.is_none(),
            "no worker, so the tick still measures in line"
        );

        // Inside the retry interval the tick must not try again.
        assert!(!status.ensure_worker(), "not due yet");
        assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1, "no attempt was spent");

        // Backdate the failure past the interval and let the spawner win.
        status.spawn = hold;
        status.spawn_failed_at =
            Some(Instant::now() - (WORKER_RETRY_AFTER + Duration::from_secs(1)));
        assert!(status.ensure_worker(), "the retry starts the worker");
        assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 2, "and is spent once");
        assert!(status.jobs.is_some(), "jobs now go to the worker");
        assert!(status.ensure_worker(), "and a live worker is not respawned");
        assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 2, "no third attempt");
    }

    #[test]
    fn audio_changes_coalesce_per_node_behind_a_busy_sampler() {
        // A sink change coalesced behind a busy sampler used to be silently
        // overwritten when a source change arrived before the flush. Each
        // node keeps its own pending change now, so both flush — sink
        // first — as one job each.
        let (mut status, rx) = held_worker();
        status.configure(Vec::new(), false, false, true);
        status.sample(); // the sampling job: the sampler is busy now
        assert!(!status.set_audio(SINK, Some(5), true));
        assert!(!status.set_audio(SOURCE, Some(3), false));

        let first = rx.try_recv().expect("the sampling job");
        assert!(first.set.is_empty(), "it is the tick's, not a change");
        status.absorb(Slow {
            sampled: true,
            ..Slow::default()
        });

        let sink = rx.try_recv().expect("the sink's coalesced change");
        assert_eq!(
            sink.set,
            audio_args(SINK, Some(5), true),
            "the sink change survived the source change arriving"
        );
        assert_eq!(sink.osd, Some(viewport_ipc::event::StatusOsd::Volume));
        // The sink job frees the way for the source job behind it.
        status.absorb(Slow {
            sampled: false,
            ..Slow::default()
        });
        let source = rx.try_recv().expect("the source's coalesced change");
        assert_eq!(source.set, audio_args(SOURCE, Some(3), false));
        assert_eq!(source.osd, Some(viewport_ipc::event::StatusOsd::Microphone));
        assert!(rx.try_recv().is_err(), "nothing else piles up");
    }
}
