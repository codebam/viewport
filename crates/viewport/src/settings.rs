// SPDX-License-Identifier: GPL-3.0-or-later
//
// The runtime settings overlay: how a change made from the settings panel
// survives the next start.
//
// The two tiers docs/configuration.md opens with are a bootstrap file that is
// read before any web content loads and a set of runtime setters that
// deliberately do not touch the disk. That split is right and it leaves one
// question open, which the settings panel is the first thing to actually ask:
// where does a change go when somebody means it? A panel whose every setting
// is forgotten at the next restart is not a settings panel, it is a preview.
//
// There were three answers and this is the one taken.
//
// **Not writing back into the config file.** That file is hand-written JSONC:
// comments, blank lines, the order somebody chose, keys grouped the way they
// think about them. Nothing here can round-trip that — serde_json parses to a
// value and prints a value, so a save would hand back a machine's idea of the
// same settings with every comment gone. Losing a person's notes about their
// own desktop as a side effect of dragging a gap slider is not a trade a
// settings panel gets to make on their behalf. It is also the file the
// compositor needs in order to start on a broken display, which is the whole
// argument for the bootstrap tier existing, and the last file that should be
// rewritten by the part of the desktop most likely to be wrong.
//
// **Not saving on every change either.** The runtime setters are what a
// wallpaper cycler uses — a new picture every hour, one message and no config
// reload — and a setter that wrote the disk would turn that into a file
// rewritten twenty-four times a day. It would also mean a value tried out and
// disliked is already persisted by the time it is disliked.
//
// **So: an overlay file, written when asked.** `settings.json`, beside
// `config.json`, holding only the keys the panel has actually set, applied on
// top of the config file at startup and at every reload. `config.save` is what
// writes it, and nothing else does. The three properties that buys:
//
//   - the config file is never touched, so nobody's comments die;
//   - the layering is the one that already exists — the overlay's keys are
//     laid over the parsed config file by [`apply`] before the one
//     `apply_config`, so only the keys present take effect and there is no
//     second code path deciding what wins;
//   - a config file edited by hand still loses to the overlay, which is the
//     right way round for a panel: the last thing you did in the UI is what
//     you meant. Deleting `settings.json` puts the file back in charge, which
//     is the escape hatch, and is documented as one.
//
// What this file owns is the writing. The reading is `config::load` on a
// second path, because the overlay is a config file with fewer keys in it and
// giving it a parser of its own would be a second schema to keep in step.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use serde::{Deserialize, Serialize};

/// Which top-level keys of [`Overlay`] have been set at runtime or loaded from
/// an existing overlay file.
///
/// [`crate::apply::config`] records a key here only when a runtime request (or
/// keybinding) mutates it, and startup/reload seeds the set from whatever keys
/// were already in `settings.json`. `config.save` then writes only the keys in
/// this set (plus per-device `input` and per-monitor `outputs` touched sets),
/// so untouched keys in a hand-written or Nix/Home-Manager-managed
/// `config.json` — including resolved `/nix/store/...` asset paths — are never
/// frozen into `settings.json` or shadowed across reloads and restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingKey {
    DarkMode,
    Wallpaper,
    WallpaperMode,
    WallpaperOptions,
    GameMode,
    Gaps,
    Border,
    Cursor,
    Motion,
    Group,
    Clock,
    Bar,
    BarBlur,
    BarWidgets,
    BarItems,
    Logo,
    Tutorial,
    TilingMode,
    Layout,
    LayoutExtensions,
    FocusCrossesOutputs,
    Osk,
    Tray,
    ClipboardHistory,
    IconTheme,
    Theme,
    Rules,
    LayerRules,
    Decorations,
    Workspaces,
    Opacity,
    Idle,
    Lid,
    Keyboard,
    Notifications,
    Magnify,
    Extensions,
}

/// The overlay file that goes beside a config file.
///
/// Beside it rather than in a directory of its own so that `--config` moves
/// both together: a session started against a config file in a test's temp
/// directory must not write its settings into the developer's real one.
pub fn path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("settings.json")
}

/// What a save writes.
///
/// Serialize only, and every field skipped when it is absent: the file is
/// meant to hold what has been set and nothing else, so that reading it says
/// what the panel changed rather than restating the defaults. It is parsed
/// back as a [`crate::config::File`], which is a superset of this — see the
/// round-trip test at the bottom, which is what stops a key here from drifting
/// out of the shape the config file reader expects.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Overlay {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dark_mode: Option<bool>,

    /// The URL the compositor resolved, not the path somebody typed.
    ///
    /// `wallpaper_value` accepts a `file://` URL and checks the file is still
    /// there, so what it produced goes back in unchanged and comes back out
    /// the same — and a picture deleted between sessions is a line in the log
    /// rather than a desktop that silently lost its background.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallpaper: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallpaper_mode: Option<String>,

    /// The selected wallpaper extension's options, as `wallpaper_options` in
    /// the config file: the object the settings panel wrote back through
    /// `config.wallpaper_options`, carried whole. Absent means "leave what
    /// the file said", like every other key here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallpaper_options: Option<serde_json::Value>,

    /// Game mode, as `game_mode` in the config file. Carried so a save keeps
    /// the state the bind or the panel left the desk in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_mode: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub gaps: Option<viewport_ipc::event::Gaps>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub border: Option<viewport_ipc::event::Border>,

    /// Spelled the way the `cursor` block spells it, and parsed back the
    /// same way — see the round-trip test below.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<viewport_ipc::event::Cursor>,

    /// Spelled the way the `motion` block spells it, and parsed back the
    /// same way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub motion: Option<viewport_ipc::event::Motion>,

    /// Spelled the way the `group` block spells it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<viewport_ipc::event::Group>,

    /// Spelled the way the `clock` block spells it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock: Option<viewport_ipc::event::Clock>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub bar: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub bar_blur: Option<bool>,

    /// Spelled the way `bar_widgets` spells it — the same tagged objects
    /// the file takes. The `ai` widget's credential env names do not
    /// survive this trip: what was set lives in the compositor's copy of
    /// the list, and only the provider reaches the shell.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bar_widgets: Option<Vec<viewport_ipc::event::BarWidget>>,

    /// Spelled the way `bar_items` spells it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bar_items: Option<Vec<viewport_ipc::event::BarItem>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub tutorial: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub tiling_mode: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<String>,

    /// The file's map form — name to the URL already resolved — not the
    /// shell's list, so what is written is what the config reader reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout_extensions: Option<BTreeMap<String, String>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus_crosses_outputs: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub osk: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub tray: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub clipboard_history: Option<usize>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon_theme: Option<String>,

    /// The file's `theme` value, as parsed JSON.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<serde_json::Value>,

    /// The file's `rules` value, as parsed JSON.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules: Option<serde_json::Value>,

    /// The file's `layer_rules` value, as parsed JSON.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer_rules: Option<serde_json::Value>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub decorations: Option<String>,

    /// The file's `workspaces` value — number to rule — as parsed JSON, so
    /// it parses back as the file's own keys.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspaces: Option<serde_json::Value>,

    /// Spelled the way the `opacity` block spells it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opacity: Option<viewport_ipc::event::Opacity>,

    /// Spelled the way the `idle` block spells it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle: Option<viewport_ipc::event::Idle>,

    /// Spelled the way `lid` spells it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lid: Option<String>,

    /// Spelled the way the `keyboard` block spells it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<viewport_ipc::event::Keyboard>,

    /// The file's map form — device to the settings already merged — so
    /// what is written is what the config reader reads. A `BTreeMap` for
    /// the same order-every-time reason as `outputs`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<BTreeMap<String, viewport_ipc::event::Input>>,

    /// Spelled the way the `notifications` block spells it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notifications: Option<viewport_ipc::event::Notifications>,

    /// Spelled the way the `magnify` block spells it — the effective,
    /// already-clamped values, so what is written is what the magnifier does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub magnify: Option<viewport_ipc::event::Magnify>,

    /// Spelled the way the `extensions` block spells it, minus `dirs` (see
    /// `viewport_ipc::event::Extensions`): only the policy a runtime
    /// `config.extensions` changed, so a save keeps a runtime disable
    /// instead of letting the file's policy quietly take it back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extensions: Option<viewport_ipc::event::Extensions>,

    /// The monitors, by connector name.
    ///
    /// A `BTreeMap` rather than a `HashMap` so the file comes out in the same
    /// order every time. Nobody diffs this by hand often, but a file that
    /// reshuffles itself on every save is one that looks like it changed when
    /// it did not, and version control notices.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub outputs: BTreeMap<String, OutputOverlay>,
}

impl Overlay {
    /// Every top-level [`SettingKey`] populated in this overlay.
    ///
    /// Destructures every field of [`Overlay`] exhaustively so adding a new
    /// persisted setting requires updating this mapping too.
    pub fn touched_keys(&self) -> HashSet<SettingKey> {
        let Self {
            dark_mode,
            wallpaper,
            wallpaper_mode,
            wallpaper_options,
            game_mode,
            gaps,
            border,
            cursor,
            motion,
            group,
            clock,
            bar,
            bar_blur,
            bar_widgets,
            bar_items,
            logo,
            tutorial,
            tiling_mode,
            layout,
            layout_extensions,
            focus_crosses_outputs,
            osk,
            tray,
            clipboard_history,
            icon_theme,
            theme,
            rules,
            layer_rules,
            decorations,
            workspaces,
            opacity,
            idle,
            lid,
            keyboard,
            input: _,
            notifications,
            magnify,
            extensions,
            outputs: _,
        } = self;

        let mut keys = HashSet::new();
        if dark_mode.is_some() {
            keys.insert(SettingKey::DarkMode);
        }
        if wallpaper.is_some() {
            keys.insert(SettingKey::Wallpaper);
        }
        if wallpaper_mode.is_some() {
            keys.insert(SettingKey::WallpaperMode);
        }
        if wallpaper_options.is_some() {
            keys.insert(SettingKey::WallpaperOptions);
        }
        if game_mode.is_some() {
            keys.insert(SettingKey::GameMode);
        }
        if gaps.is_some() {
            keys.insert(SettingKey::Gaps);
        }
        if border.is_some() {
            keys.insert(SettingKey::Border);
        }
        if cursor.is_some() {
            keys.insert(SettingKey::Cursor);
        }
        if motion.is_some() {
            keys.insert(SettingKey::Motion);
        }
        if group.is_some() {
            keys.insert(SettingKey::Group);
        }
        if clock.is_some() {
            keys.insert(SettingKey::Clock);
        }
        if bar.is_some() {
            keys.insert(SettingKey::Bar);
        }
        if bar_blur.is_some() {
            keys.insert(SettingKey::BarBlur);
        }
        if bar_widgets.is_some() {
            keys.insert(SettingKey::BarWidgets);
        }
        if bar_items.is_some() {
            keys.insert(SettingKey::BarItems);
        }
        if logo.is_some() {
            keys.insert(SettingKey::Logo);
        }
        if tutorial.is_some() {
            keys.insert(SettingKey::Tutorial);
        }
        if tiling_mode.is_some() {
            keys.insert(SettingKey::TilingMode);
        }
        if layout.is_some() {
            keys.insert(SettingKey::Layout);
        }
        if layout_extensions.is_some() {
            keys.insert(SettingKey::LayoutExtensions);
        }
        if focus_crosses_outputs.is_some() {
            keys.insert(SettingKey::FocusCrossesOutputs);
        }
        if osk.is_some() {
            keys.insert(SettingKey::Osk);
        }
        if tray.is_some() {
            keys.insert(SettingKey::Tray);
        }
        if clipboard_history.is_some() {
            keys.insert(SettingKey::ClipboardHistory);
        }
        if icon_theme.is_some() {
            keys.insert(SettingKey::IconTheme);
        }
        if theme.is_some() {
            keys.insert(SettingKey::Theme);
        }
        if rules.is_some() {
            keys.insert(SettingKey::Rules);
        }
        if layer_rules.is_some() {
            keys.insert(SettingKey::LayerRules);
        }
        if decorations.is_some() {
            keys.insert(SettingKey::Decorations);
        }
        if workspaces.is_some() {
            keys.insert(SettingKey::Workspaces);
        }
        if opacity.is_some() {
            keys.insert(SettingKey::Opacity);
        }
        if idle.is_some() {
            keys.insert(SettingKey::Idle);
        }
        if lid.is_some() {
            keys.insert(SettingKey::Lid);
        }
        if keyboard.is_some() {
            keys.insert(SettingKey::Keyboard);
        }
        if notifications.is_some() {
            keys.insert(SettingKey::Notifications);
        }
        if magnify.is_some() {
            keys.insert(SettingKey::Magnify);
        }
        if extensions.is_some() {
            keys.insert(SettingKey::Extensions);
        }
        keys
    }

    /// Input device names populated in this overlay.
    pub fn touched_inputs(&self) -> HashSet<String> {
        self.input
            .as_ref()
            .map(|devices| devices.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Output connector names populated in this overlay.
    pub fn touched_outputs(&self) -> HashSet<String> {
        self.outputs.keys().cloned().collect()
    }
}

/// One monitor's arrangement, spelled the way the `outputs` block spells it.
///
/// A mirror of the fields of [`crate::config::OutputConfig`] that a panel can
/// set, written out rather than reusing that type because that one is the
/// reader's and gains keys — `max_refresh`, `hdr` — that are questions rather
/// than states. Saving a resolved 2560x1440@240 as `max_refresh: true` would
/// be writing down the question instead of the answer, and the answer changes
/// when the monitor does.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputOverlay {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// `WIDTHxHEIGHT@RATE`, as `config::parse_mode` reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vrr: Option<viewport_ipc::event::VrrMode>,
}

/// Write the overlay, atomically.
///
/// Through a temporary file in the same directory and a rename, because the
/// alternative is a truncated `settings.json` on the one occasion it matters
/// most: the compositor being killed, or the machine losing power, in the
/// middle of the write. A half-written overlay is not a lost setting, it is a
/// session that refuses to start with the settings it was given — the reader
/// treats a parse error as fatal for `--config` and as "keep what we have" on
/// reload, and neither is a good thing to wake up to.
///
/// The parent directory is created if it is not there, which is the ordinary
/// case for a desktop nobody has configured: `~/.config/viewport` does not
/// exist until something puts a file in it, and refusing to save because the
/// user never hand-wrote a config file would be refusing the exact case the
/// panel exists for.
///
/// An overlay with nothing in it is written as `{}` rather than skipped: that
/// is how "the panel was used to put everything back to the config file's
/// values" is recorded, and an overlay that layers nothing is exactly what
/// that means.
///
/// Refuses to overwrite a symbolic link (or any non-regular file) at `path`:
/// `rename(2)` would silently replace a declarative symlink managed by
/// Home Manager, Nix, or a dotfile manager, and [`load`] already refuses to
/// follow a symlink at `path` via `O_NOFOLLOW`.
#[cfg(test)]
pub fn save(path: &Path, overlay: &Overlay) -> anyhow::Result<()> {
    let text = prepare(path, overlay)?;
    write_prepared(path, &text)
}

/// Validate and serialise the overlay without doing any of the slow disk
/// work, so a caller can report a refusal immediately.
fn prepare(path: &Path, overlay: &Overlay) -> anyhow::Result<String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(anyhow::anyhow!(
                "{}: refusing to overwrite a symbolic link",
                path.display()
            ));
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(anyhow::anyhow!(
                "{}: refusing to overwrite a non-regular file",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow::anyhow!("{}: {e}", path.display())),
    }

    // Pretty, with a trailing newline. This is a file a person will open to
    // find out what the panel decided, and to delete a line out of when they
    // want the config file to win again; one long line would make both of
    // those worse for no gain anybody can measure on a file this size.
    // Refuse to persist what the readers refuse to take back: the IPC
    // setters and `load` both bound the retained Values, and a save that
    // wrote one whole would only fail — or be ignored — at the next start.
    for (key, value) in [
        ("theme", overlay.theme.as_ref()),
        ("rules", overlay.rules.as_ref()),
        ("layer_rules", overlay.layer_rules.as_ref()),
        ("workspaces", overlay.workspaces.as_ref()),
        ("wallpaper_options", overlay.wallpaper_options.as_ref()),
    ] {
        if let Some(value) = value {
            if let Some(message) = viewport_ipc::request::config_value_error(value) {
                return Err(anyhow::anyhow!("{}: {key}: {message}", path.display()));
            }
        }
    }
    let mut text = serde_json::to_string_pretty(overlay)
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    text.push('\n');
    Ok(text)
}

/// Write already-prepared text atomically.
///
/// The checks and directory creation happen here rather than only in
/// [`prepare`] because a deferred save can sit behind an earlier write: the
/// path must still be a regular file when the bytes are actually published.
fn write_prepared(path: &Path, text: &str) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(anyhow::anyhow!(
                "{}: refusing to overwrite a symbolic link",
                path.display()
            ));
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(anyhow::anyhow!(
                "{}: refusing to overwrite a non-regular file",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow::anyhow!("{}: {e}", path.display())),
    }

    if let Some(dir) = path.parent() {
        // A single-component relative path has no parent to create.
        if !dir.as_os_str().is_empty() {
            create_overlay_dir(dir).map_err(|e| anyhow::anyhow!("{}: {e}", dir.display()))?;
        }
    }

    // Unique per save: the pid separates processes and the counter separates
    // two saves inside one, so a fixed name cannot be planted ahead of the
    // open or collide with another saver's half-written file.
    let unique = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let temporary = path.with_file_name(format!(
        ".{}.{}.{unique:x}-{nanos:x}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("settings"),
        std::process::id()
    ));
    // Written, flushed and synced before the rename, which is what announces
    // it: without the sync a crash can leave the rename durable and the bytes
    // it points at not, which is an empty `settings.json` — fatal for
    // `--config`, and the exact failure the temp file exists to prevent.
    let written = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let mut file = create_private_temp(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(anyhow::anyhow!("{}: {e}", temporary.display()));
    }
    if let Err(e) = std::fs::rename(&temporary, path) {
        // The temporary is cleaned up here rather than left behind: a rename
        // that failed is usually a read-only or full filesystem, and leaving a
        // temporary next to the config file is a puzzle for whoever finds it
        // later.
        let _ = std::fs::remove_file(&temporary);
        return Err(anyhow::anyhow!("{}: {e}", path.display()));
    }
    // The directory entry too, so the rename itself is durable.
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// A validated snapshot waiting for the background writer.
struct SaveJob {
    path: PathBuf,
    text: String,
}

/// More distinct settings files waiting than any session can meaningfully
/// have at once; a bound so the queue cannot grow without limit.
const MAX_PENDING_SETTINGS_FILES: usize = 64;

#[derive(Default)]
struct WriterState {
    /// Latest snapshot per path. A newer save for a path replaces one the
    /// writer has not picked up yet, so a burst writes only the latest.
    pending: BTreeMap<PathBuf, String>,
    writing: bool,
    stop: bool,
    #[cfg(test)]
    paused: bool,
    #[cfg(test)]
    writes: u64,
    #[cfg(test)]
    failures: Vec<(PathBuf, String)>,
}

/// Bounded background writer for settings overlays.
///
/// Spawned lazily on the first deferred save. The worker writes the latest
/// queued snapshot for each path and flushes everything pending on drop.
#[derive(Default)]
struct Writer {
    shared: Arc<(Mutex<WriterState>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Writer {
    fn enqueue(&mut self, job: SaveJob) -> anyhow::Result<()> {
        if self.handle.is_none() {
            let shared = self.shared.clone();
            let handle = std::thread::Builder::new()
                .name("settings-save".to_owned())
                .spawn(move || {
                    let (lock, cv) = &*shared;
                    loop {
                        let job = {
                            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                #[cfg(test)]
                                if state.paused && !state.stop {
                                    state = cv.wait(state).unwrap_or_else(|e| e.into_inner());
                                    continue;
                                }
                                if !state.pending.is_empty() {
                                    let path = state
                                        .pending
                                        .keys()
                                        .next()
                                        .cloned()
                                        .expect("the pending map is not empty");
                                    let text = state
                                        .pending
                                        .remove(&path)
                                        .expect("the chosen path is pending");
                                    state.writing = true;
                                    break SaveJob { path, text };
                                }
                                if state.stop {
                                    return;
                                }
                                state = cv.wait(state).unwrap_or_else(|e| e.into_inner());
                            }
                        };
                        let result = write_prepared(&job.path, &job.text);
                        if let Err(e) = &result {
                            tracing::warn!(
                                "could not save the runtime settings to {}: {e:#}",
                                job.path.display()
                            );
                        }
                        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                        #[cfg(test)]
                        {
                            state.writes += 1;
                            if let Err(e) = &result {
                                state.failures.push((job.path.clone(), format!("{e:#}")));
                            }
                        }
                        state.writing = false;
                        cv.notify_all();
                    }
                })
                .map_err(|e| anyhow::anyhow!("could not start the settings writer: {e}"))?;
            self.handle = Some(handle);
        }

        let (lock, cv) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.stop {
            return Err(anyhow::anyhow!("the settings writer has stopped"));
        }
        if !state.pending.contains_key(&job.path)
            && state.pending.len() >= MAX_PENDING_SETTINGS_FILES
        {
            return Err(anyhow::anyhow!(
                "too many settings files are waiting to be saved"
            ));
        }
        state.pending.insert(job.path, job.text);
        cv.notify_all();
        Ok(())
    }

    fn wait_idle(&self) {
        if self.handle.is_none() {
            return;
        }
        let (lock, cv) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !state.pending.is_empty() || state.writing {
            state = cv.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    #[cfg(test)]
    fn pause(&self) {
        let (lock, _) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).paused = true;
    }

    #[cfg(test)]
    fn resume(&self) {
        let (lock, cv) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).paused = false;
        cv.notify_all();
    }

    #[cfg(test)]
    fn writes(&self) -> u64 {
        let (lock, _) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).writes
    }

    #[cfg(test)]
    fn take_failures(&self) -> Vec<(PathBuf, String)> {
        let (lock, _) = &*self.shared;
        std::mem::take(&mut lock.lock().unwrap_or_else(|e| e.into_inner()).failures)
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let (lock, cv) = &*self.shared;
            {
                let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                state.stop = true;
                cv.notify_all();
            }
            let _ = handle.join();
        }
    }
}

static SETTINGS_WRITER: OnceLock<Mutex<Writer>> = OnceLock::new();

fn settings_writer() -> &'static Mutex<Writer> {
    SETTINGS_WRITER.get_or_init(|| Mutex::new(Writer::default()))
}

/// Validate and serialise `overlay` now, then write it off the event loop.
///
/// Refusals that can be decided immediately — a symlink target, an
/// unrepresentable or oversized value — are returned here so a caller can
/// report them as before. The directory creation, unique temp file, `fsync`,
/// rename and parent-directory sync run on a bounded writer thread that
/// coalesces rapid saves to the latest overlay per path. A write failure on
/// the worker is logged and leaves the previous file untouched.
pub fn save_async(path: &Path, overlay: &Overlay) -> anyhow::Result<()> {
    let text = prepare(path, overlay)?;
    let job = SaveJob {
        path: path.to_path_buf(),
        text,
    };
    settings_writer()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .enqueue(job)
}

/// Wait for every deferred settings save to finish before process exit.
///
/// The compositor leaves via `_exit` (skipping static `Drop` handlers), so
/// shutdown calls this explicitly after stopping the event loop — the same
/// reason `session::flush()` exists.
pub fn flush_async_saves() {
    if let Some(writer) = SETTINGS_WRITER.get() {
        let writer = writer.lock().unwrap_or_else(|e| e.into_inner());
        writer.wait_idle();
    }
}

/// Wait for every deferred save to finish and return any worker failures.
#[cfg(test)]
pub(crate) fn flush() -> Vec<(PathBuf, String)> {
    let writer = settings_writer().lock().unwrap_or_else(|e| e.into_inner());
    writer.wait_idle();
    writer.take_failures()
}

/// Counter for temporary names, so two saves in the same nanosecond differ.
static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Create `dir` if it is missing, with no group or other access when this call
/// is the one that creates it. An existing directory is left as it is.
fn create_overlay_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::DirBuilderExt as _;

    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir)
}

/// Open a brand-new file only this user can read, refusing to follow a symlink
/// at the final path component.
fn create_private_temp(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// Read the overlay written by [`save`], if it is there.
pub fn load(path: &Path) -> anyhow::Result<Option<Overlay>> {
    match read_bounded(path) {
        Ok(text) => {
            let overlay: Overlay = serde_json::from_str(&text)
                .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
            // The whole-file cap in `read_bounded` still lets one retained
            // `Value` — theme, rules, layer_rules, workspaces or
            // wallpaper_options — run to ~1 MiB and
            // then be cloned, broadcast and re-saved whole. Hold each to the
            // same parse-time bound the IPC requests and the config file take
            // (`viewport_ipc::request::config_value_error`), so an overlay
            // written by an older or hostile writer cannot smuggle the cost
            // back in through the file that is read at every startup.
            for (key, value) in [
                ("theme", overlay.theme.as_ref()),
                ("rules", overlay.rules.as_ref()),
                ("layer_rules", overlay.layer_rules.as_ref()),
                ("workspaces", overlay.workspaces.as_ref()),
                ("wallpaper_options", overlay.wallpaper_options.as_ref()),
            ] {
                if let Some(value) = value {
                    if let Some(message) = viewport_ipc::request::config_value_error(value) {
                        return Err(anyhow::anyhow!("{}: {key}: {message}", path.display()));
                    }
                }
            }
            Ok(Some(overlay))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::anyhow!("{}: {e}", path.display())),
    }
}

/// The most overlay text this will read: a hand-written file is a few hundred
/// bytes, and a larger one is not a settings panel's output. The cap is what
/// keeps a FIFO or an enormous file in the config directory from blocking or
/// exhausting startup. `O_NOFOLLOW` refuses a final symlink for the same
/// reason.
const MAX_OVERLAY_BYTES: usize = 1 << 20;

fn read_bounded(path: &Path) -> std::io::Result<String> {
    use std::io::Read as _;

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_NONBLOCK so a FIFO at this path returns from open() instead of
        // blocking startup before the regular-file check can refuse it.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if metadata.len() > MAX_OVERLAY_BYTES as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "larger than the overlay cap",
        ));
    }
    let mut text = String::new();
    file.take(MAX_OVERLAY_BYTES as u64 + 1)
        .read_to_string(&mut text)?;
    if text.len() > MAX_OVERLAY_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "larger than the overlay cap",
        ));
    }
    Ok(text)
}

/// The shell's copy of a bar widget back in the file's shape, for the
/// overlay to carry.
///
/// The credential env names an `ai` widget names are not in it — the shell
/// never sees them — so a saved `ai` widget reads the provider's default
/// env name again. That is the compositor's own loss in `bar_widget_ipc`,
/// predating this trip, rather than one this function adds.
fn bar_widget_config(
    widget: &viewport_ipc::event::BarWidget,
) -> Option<crate::config::BarWidgetConfig> {
    use crate::config::BarWidgetConfig as Config;
    use viewport_ipc::event::BarWidget as Event;
    Some(match widget {
        Event::Disk { path } => Config::Disk { path: path.clone() },
        Event::Weather { location } => Config::Weather {
            location: location.clone(),
        },
        Event::Volume => Config::Volume,
        Event::Mic => Config::Mic,
        Event::Mpris => Config::Mpris,
        Event::Battery => Config::Battery,
        Event::Ai { provider } => {
            let provider = match provider.as_str() {
                "claude" => crate::config::AiProvider::Claude,
                "openai" => crate::config::AiProvider::Openai,
                "openrouter" => crate::config::AiProvider::Openrouter,
                _ => return None,
            };
            Config::Ai {
                provider,
                token_env: None,
                account_id_env: None,
            }
        }
        Event::Custom { name, options } => Config::Custom {
            name: name.clone(),
            options: options.clone(),
        },
    })
}

/// The shell's copy of one bar item back in the file's shape.
fn bar_item_config(item: &viewport_ipc::event::BarItem) -> Option<crate::config::BarItemConfig> {
    use crate::config::BarItemConfig as Config;
    use viewport_ipc::event::BarItem as Event;
    Some(match item {
        Event::Module(name) => Config::Module(name.clone()),
        Event::Widget(widget) => Config::Widget(bar_widget_config(widget)?),
    })
}

/// Lay the overlay's keys over a loaded config file.
///
/// Only the keys the overlay holds: absence means "leave what the file said",
/// which is the whole reason this is a merge rather than a second
/// `apply_config`. Applying it as a `File` of its own reset every field the
/// overlay did not name — `tray`, `terminal` and the whole `binds` keymap
/// among them — so one trip through the settings panel silently discarded a
/// hand-written configuration.
pub fn apply(into: &mut crate::config::File, overlay: &Overlay) {
    if let Some(value) = overlay.dark_mode {
        into.dark_mode = Some(value);
    }
    if let Some(value) = overlay.wallpaper.as_ref() {
        into.wallpaper = Some(value.clone());
    }
    if let Some(value) = overlay.wallpaper_mode.as_ref() {
        into.wallpaper_mode = Some(value.clone());
    }
    if let Some(value) = overlay.wallpaper_options.as_ref() {
        into.wallpaper_options = Some(value.clone());
    }
    if let Some(value) = overlay.game_mode {
        into.game_mode = Some(value);
    }
    if let Some(gaps) = overlay.gaps.as_ref() {
        if let Some(value) = gaps.inner {
            into.gaps.inner = Some(value);
        }
        if let Some(value) = gaps.outer {
            into.gaps.outer = Some(value);
        }
        if let Some(value) = gaps.smart {
            into.gaps.smart = Some(value);
        }
    }
    if let Some(border) = overlay.border.as_ref() {
        if let Some(value) = border.radius {
            into.border.radius = Some(value);
        }
        if let Some(value) = border.width {
            into.border.width = Some(value);
        }
        if let Some(value) = border.smart {
            into.border.smart = Some(value);
        }
        if let Some(value) = border.animated {
            into.border.animated = Some(value);
        }
    }
    if let Some(cursor) = overlay.cursor.as_ref() {
        if let Some(value) = cursor.hide_after_ms {
            into.cursor.hide_after_ms = Some(value);
        }
        if let Some(value) = cursor.hide_on_key_press {
            into.cursor.hide_on_key_press = Some(value);
        }
        if let Some(value) = cursor.hide_on_touch {
            into.cursor.hide_on_touch = Some(value);
        }
        if let Some(value) = cursor.theme.as_ref() {
            into.cursor.theme = Some(value.clone());
        }
        if let Some(value) = cursor.size {
            into.cursor.size = Some(value);
        }
        if let Some(value) = cursor.follow_mouse {
            into.cursor.follow_mouse = Some(value);
        }
        if let Some(value) = cursor.follow_mouse_threshold {
            into.cursor.follow_mouse_threshold = Some(value);
        }
        if let Some(value) = cursor.follow_mouse_shrink {
            into.cursor.follow_mouse_shrink = Some(value);
        }
        if let Some(value) = cursor.no_warps {
            into.cursor.no_warps = Some(value);
        }
        if let Some(value) = cursor.warp_on_change_workspace {
            into.cursor.warp_on_change_workspace = Some(value);
        }
    }
    if let Some(motion) = overlay.motion.as_ref() {
        // Merge field-by-field like every other block so a partial saved
        // overlay (for instance `{"motion": {"duration": 120}}`) preserves the
        // rest of the motion tree from `config.json`.
        if let Some(value) = motion.enabled {
            into.motion.enabled = Some(value);
        }
        if let Some(value) = motion.duration {
            into.motion.duration = Some(value);
        }
        if let Some(value) = motion.slow {
            into.motion.slow = Some(value);
        }
        if let Some(value) = motion.ease.as_ref() {
            into.motion.ease = Some(value.clone());
        }
        if let Some(value) = motion.bezier {
            into.motion.bezier = Some(value);
        }
        if let Some(value) = motion.windows.as_ref() {
            into.motion.windows = Some(wire_category_to_config(value.clone()));
        }
        if let Some(value) = motion.windows_in.as_ref() {
            into.motion.windows_in = Some(wire_category_to_config(value.clone()));
        }
        if let Some(value) = motion.windows_out.as_ref() {
            into.motion.windows_out = Some(wire_category_to_config(value.clone()));
        }
        if let Some(value) = motion.windows_move.as_ref() {
            into.motion.windows_move = Some(wire_category_to_config(value.clone()));
        }
        if let Some(value) = motion.workspaces.as_ref() {
            into.motion.workspaces = Some(wire_category_to_config(value.clone()));
        }
        if let Some(value) = motion.layers.as_ref() {
            into.motion.layers = Some(wire_category_to_config(value.clone()));
        }
        if let Some(value) = motion.border.as_ref() {
            into.motion.border = Some(wire_category_to_config(value.clone()));
        }
        if let Some(value) = motion.fade_dim.as_ref() {
            into.motion.fade_dim = Some(wire_category_to_config(value.clone()));
        }
        if let Some(value) = motion.fade_popups.as_ref() {
            into.motion.fade_popups = Some(wire_category_to_config(value.clone()));
        }
    }
    if let Some(group) = overlay.group.as_ref() {
        if let Some(value) = group.auto_group {
            into.group.auto_group = Some(value);
        }
        if let Some(value) = group.drag_into_group {
            into.group.drag_into_group = Some(value);
        }
        if let Some(value) = group.merge_groups_on_drag {
            into.group.merge_groups_on_drag = Some(value);
        }
        if let Some(value) = group.group_on_movetoworkspace {
            into.group.group_on_movetoworkspace = Some(value);
        }
    }
    if let Some(clock) = overlay.clock.as_ref() {
        if let Some(value) = clock.locale.as_ref() {
            into.clock.locale = Some(value.clone());
        }
        if let Some(value) = clock.hour12 {
            into.clock.hour12 = Some(value);
        }
        if let Some(value) = clock.format.as_ref() {
            into.clock.format = Some(value.clone());
        }
    }
    if let Some(value) = overlay.bar.as_ref() {
        into.bar = Some(value.clone());
    }
    if let Some(value) = overlay.bar_blur {
        into.bar_blur = Some(value);
    }
    if let Some(widgets) = overlay.bar_widgets.as_ref() {
        into.bar_widgets = widgets.iter().filter_map(bar_widget_config).collect();
    }
    if let Some(items) = overlay.bar_items.as_ref() {
        into.bar_items = Some(items.iter().filter_map(bar_item_config).collect());
    }
    if let Some(value) = overlay.logo {
        into.logo = Some(value);
    }
    if let Some(value) = overlay.tutorial {
        into.tutorial = Some(value);
    }
    if let Some(value) = overlay.tiling_mode.as_ref() {
        into.tiling_mode = Some(value.clone());
    }
    if let Some(value) = overlay.layout.as_ref() {
        into.layout = Some(value.clone());
    }
    if let Some(extensions) = overlay.layout_extensions.as_ref() {
        into.layout_extensions = Some(
            extensions
                .iter()
                .map(|(name, url)| (name.clone(), url.clone()))
                .collect(),
        );
    }
    if let Some(value) = overlay.focus_crosses_outputs {
        into.focus_crosses_outputs = Some(value);
    }
    if let Some(value) = overlay.osk.as_ref() {
        into.osk = Some(value.clone());
    }
    if let Some(value) = overlay.tray {
        into.tray = Some(value);
    }
    if let Some(value) = overlay.clipboard_history {
        into.clipboard_history = Some(value);
    }
    if let Some(value) = overlay.icon_theme.as_ref() {
        into.icon_theme = Some(value.clone());
    }
    if let Some(value) = overlay.theme.as_ref() {
        into.theme = Some(value.clone());
    }
    if let Some(value) = overlay.rules.as_ref() {
        into.rules = Some(value.clone());
    }
    if let Some(value) = overlay.layer_rules.as_ref() {
        // Parsed back as the file's own rules; a value that no longer
        // parses leaves the file's standing, rather than refusing the
        // whole overlay.
        if let Ok(rules) = serde_json::from_value::<Vec<crate::layer::RuleConfig>>(value.clone()) {
            into.layer_rules = Some(rules);
        }
    }
    if let Some(value) = overlay.decorations.as_ref() {
        into.decorations = Some(value.clone());
    }
    if let Some(value) = overlay.workspaces.as_ref() {
        if let Ok(workspaces) = serde_json::from_value::<
            std::collections::HashMap<u32, crate::config::WorkspaceConfig>,
        >(value.clone())
        {
            into.workspaces = Some(workspaces);
        }
    }
    if let Some(opacity) = overlay.opacity.as_ref() {
        into.opacity.active = Some(opacity.active);
        into.opacity.inactive = Some(opacity.inactive);
        into.opacity.fullscreen = Some(opacity.fullscreen);
    }
    if let Some(idle) = overlay.idle.as_ref() {
        if let Some(value) = idle.lock_after {
            into.idle.lock_after = Some(value);
        }
        if let Some(value) = idle.blank_after {
            into.idle.blank_after = Some(value);
        }
        if let Some(value) = idle.lock_delay {
            into.idle.lock_delay = Some(value);
        }
        if let Some(value) = idle.lock_command.as_ref() {
            into.idle.lock_command = Some(value.clone());
        }
        if let Some(value) = idle.dim_after {
            into.idle.dim_after = Some(value);
        }
        if let Some(value) = idle.dim_floor {
            into.idle.dim_floor = Some(value);
        }
    }
    if let Some(value) = overlay.lid.as_ref() {
        into.lid = Some(value.clone());
    }
    if let Some(keyboard) = overlay.keyboard.as_ref() {
        if let Some(value) = keyboard.layout.as_ref() {
            into.keyboard.layout = Some(value.clone());
        }
        if let Some(value) = keyboard.variant.as_ref() {
            into.keyboard.variant = Some(value.clone());
        }
        if let Some(value) = keyboard.options.as_ref() {
            into.keyboard.options = Some(value.clone());
        }
        if let Some(value) = keyboard.rules.as_ref() {
            into.keyboard.rules = Some(value.clone());
        }
        if let Some(value) = keyboard.model.as_ref() {
            into.keyboard.model = Some(value.clone());
        }
        if let Some(value) = keyboard.repeat_rate {
            into.keyboard.repeat_rate = Some(value);
        }
        if let Some(value) = keyboard.repeat_delay {
            into.keyboard.repeat_delay = Some(value);
        }
    }
    // Per device, not the whole map: the overlay holds only the devices the
    // panel touched, and a config-file entry for an untouched one has to
    // survive — the same rule the monitors above follow.
    if let Some(input) = overlay.input.as_ref() {
        let map = into
            .input
            .get_or_insert_with(std::collections::HashMap::new);
        for (device, settings) in input {
            let entry = map.entry(device.clone()).or_default();
            if let Some(value) = settings.tap {
                entry.tap = Some(value);
            }
            if let Some(value) = settings.tap_drag {
                entry.tap_drag = Some(value);
            }
            if let Some(value) = settings.natural_scroll {
                entry.natural_scroll = Some(value);
            }
            if let Some(value) = settings.left_handed {
                entry.left_handed = Some(value);
            }
            if let Some(value) = settings.middle_emulation {
                entry.middle_emulation = Some(value);
            }
            if let Some(value) = settings.disable_while_typing {
                entry.disable_while_typing = Some(value);
            }
            if let Some(value) = settings.accel_speed {
                entry.accel_speed = Some(value);
            }
            if let Some(value) = settings.accel_profile.as_ref() {
                entry.accel_profile = Some(value.clone());
            }
            if let Some(value) = settings.click_method.as_ref() {
                entry.click_method = Some(value.clone());
            }
            if let Some(value) = settings.scroll_method.as_ref() {
                entry.scroll_method = Some(value.clone());
            }
            if let Some(value) = settings.scroll_factor {
                entry.scroll_factor = Some(value);
            }
            if let Some(value) = settings.emulate_discrete_scroll {
                entry.emulate_discrete_scroll = Some(value);
            }
            if let Some(value) = settings.scroll_button {
                entry.scroll_button = Some(value);
            }
            if let Some(value) = settings.scroll_button_lock {
                entry.scroll_button_lock = Some(value);
            }
            if let Some(value) = settings.drag_3fg {
                entry.drag_3fg = Some(value);
            }
        }
    }
    if let Some(notifications) = overlay.notifications.as_ref() {
        if let Some(value) = notifications.sound_file.as_ref() {
            into.notifications.sound_file = Some(value.clone());
        }
        if let Some(value) = notifications.sound_name.as_ref() {
            into.notifications.sound_name = Some(value.clone());
        }
        if let Some(value) = notifications.history {
            into.notifications.history = Some(value);
        }
        if let Some(value) = notifications.dnd {
            into.notifications.dnd = Some(value);
        }
    }
    if let Some(magnify) = overlay.magnify.as_ref() {
        into.magnify.step = Some(magnify.step);
        into.magnify.max = Some(magnify.max);
    }
    if let Some(extensions) = overlay.extensions.as_ref() {
        // Field-by-field like `apply_config`'s extensions block, so a
        // partial saved policy leaves the file's other fields standing.
        // `dirs` is never carried (see `viewport_ipc::event::Extensions`).
        if let Some(value) = extensions.enabled {
            into.extensions.enabled = Some(value);
        }
        if let Some(value) = extensions.hot_reload {
            into.extensions.hot_reload = Some(value);
        }
        if let Some(value) = extensions.enable.clone() {
            into.extensions.enable = Some(value);
        }
        if let Some(value) = extensions.disable.clone() {
            into.extensions.disable = Some(value);
        }
    }
    // Per monitor, not the whole map: the overlay holds only the monitors the
    // panel touched, and a config-file block for an untouched one has to
    // survive.
    for (name, monitor) in &overlay.outputs {
        let entry = into.outputs.entry(name.clone()).or_default();
        if let Some(value) = monitor.enabled {
            entry.enabled = Some(value);
        }
        if let Some(value) = monitor.mode.as_ref() {
            entry.mode = Some(value.clone());
        }
        if let Some(value) = monitor.scale {
            entry.scale = Some(value);
        }
        if let Some(value) = monitor.transform.as_ref() {
            entry.transform = Some(value.clone());
        }
        if let Some(value) = monitor.x {
            entry.x = Some(value);
        }
        if let Some(value) = monitor.y {
            entry.y = Some(value);
        }
        if let Some(value) = monitor.mirror.as_ref() {
            entry.mirror = Some(value.clone());
        }
        if let Some(value) = monitor.vrr {
            entry.vrr = Some(value);
        }
    }
}

/// The shell's motion category as the config file's own.
///
/// The overlay is written and read in the wire shape (`viewport_ipc`), and
/// the config file carries its own near-identical one; the fields map one to
/// one, and the spring's optional numbers stay optional here — the
/// validation that resolves them happens in the shared conversion
/// (`motion_event` in `state/config_apply.rs`) when the block reaches the
/// shell.
fn wire_category_to_config(
    category: viewport_ipc::event::MotionCategory,
) -> crate::config::MotionCategory {
    crate::config::MotionCategory {
        style: category.style,
        duration: category.duration,
        ease: category.ease,
        bezier: category.bezier,
        spring: category.spring.map(|spring| crate::config::MotionSpring {
            mass: Some(spring.mass),
            stiffness: Some(spring.stiffness),
            damping: Some(spring.damping),
        }),
        enabled: category.enabled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Overlay {
        let mut outputs = BTreeMap::new();
        outputs.insert(
            "DP-1".to_owned(),
            OutputOverlay {
                enabled: Some(true),
                mode: Some("2560x1440@144".to_owned()),
                scale: Some(1.25),
                transform: Some("90".to_owned()),
                x: Some(0),
                y: Some(0),
                mirror: Some("HDMI-A-1".to_owned()),
                vrr: Some(viewport_ipc::event::VrrMode::Fullscreen),
            },
        );
        Overlay {
            dark_mode: Some(false),
            wallpaper: Some("file:///pic/wall.png".to_owned()),
            wallpaper_mode: Some("tile".to_owned()),
            wallpaper_options: Some(serde_json::json!({"angle": 45})),
            game_mode: Some(true),
            gaps: Some(viewport_ipc::event::Gaps {
                inner: Some(12),
                outer: Some(4),
                smart: Some(true),
            }),
            border: Some(viewport_ipc::event::Border {
                radius: Some(10),
                width: Some(3),
                smart: Some(false),
                animated: Some(true),
            }),
            cursor: Some(viewport_ipc::event::Cursor {
                hide_after_ms: Some(0),
                hide_on_key_press: Some(true),
                hide_on_touch: None,
                theme: Some("Adwaita".to_owned()),
                size: Some(24),
                follow_mouse: Some(true),
                follow_mouse_threshold: Some(1.5),
                follow_mouse_shrink: Some(4.0),
                no_warps: Some(true),
                warp_on_change_workspace: Some(2),
            }),
            motion: Some(viewport_ipc::event::Motion {
                enabled: Some(false),
                duration: Some(120.0),
                slow: None,
                ease: Some("linear".to_owned()),
                bezier: None,
                windows: Some(viewport_ipc::event::MotionCategory {
                    style: Some("popin".to_owned()),
                    duration: Some(120.0),
                    ease: None,
                    bezier: None,
                    spring: Some(viewport_ipc::event::MotionSpring {
                        mass: 1.0,
                        stiffness: 400.0,
                        damping: 40.0,
                    }),
                    enabled: None,
                }),
                windows_in: None,
                windows_out: None,
                windows_move: None,
                workspaces: None,
                layers: None,
                border: None,
                fade_dim: None,
                fade_popups: None,
            }),
            group: Some(viewport_ipc::event::Group {
                auto_group: Some(true),
                drag_into_group: Some(false),
                merge_groups_on_drag: None,
                group_on_movetoworkspace: Some(true),
            }),
            clock: Some(viewport_ipc::event::Clock {
                locale: Some("de-DE".to_owned()),
                hour12: None,
                format: Some("%H:%M".to_owned()),
            }),
            bar: Some("docked".to_owned()),
            bar_blur: Some(false),
            bar_widgets: Some(vec![
                viewport_ipc::event::BarWidget::Disk {
                    path: Some("/home".to_owned()),
                },
                viewport_ipc::event::BarWidget::Volume,
            ]),
            bar_items: Some(vec![
                viewport_ipc::event::BarItem::Module("clock".to_owned()),
                viewport_ipc::event::BarItem::Widget(viewport_ipc::event::BarWidget::Mpris),
            ]),
            logo: Some(false),
            tutorial: Some(true),
            tiling_mode: Some("bsp".to_owned()),
            layout: Some("scrolling".to_owned()),
            layout_extensions: Some(
                [("mine".to_owned(), "file:///mine.js".to_owned())]
                    .into_iter()
                    .collect(),
            ),
            focus_crosses_outputs: Some(false),
            osk: Some("manual".to_owned()),
            tray: Some(false),
            clipboard_history: Some(10),
            icon_theme: Some("Papirus".to_owned()),
            theme: Some(serde_json::json!({"color": "red"})),
            rules: Some(serde_json::json!([{"app_id": "mpv", "capture": false}])),
            layer_rules: Some(serde_json::json!([{
                "match": {"namespace": "bar"},
                "opacity": 0.9,
                "capture": null,
                "blur": null,
                "z_index": null,
            }])),
            decorations: Some("client".to_owned()),
            workspaces: Some(serde_json::json!({
                "2": {"output": "DP-1", "layout": null, "tiling_mode": null,
                      "gaps": {"inner": 4, "outer": null, "smart": null},
                      "float_gaps": {"top": 1, "right": 2, "bottom": 3, "left": 4},
                      "persistent": true, "default_name": null, "on_created_empty": null},
            })),
            opacity: Some(viewport_ipc::event::Opacity {
                active: 0.95,
                inactive: 0.8,
                fullscreen: 1.0,
            }),
            idle: Some(viewport_ipc::event::Idle {
                lock_after: Some(600),
                blank_after: Some(300),
                lock_delay: Some(10),
                lock_command: Some("swaylock".to_owned()),
                dim_after: Some(120),
                dim_floor: Some(0.25),
            }),
            lid: Some("lock".to_owned()),
            keyboard: Some(viewport_ipc::event::Keyboard {
                layout: Some("de".to_owned()),
                variant: Some("neo".to_owned()),
                options: Some("caps:escape".to_owned()),
                rules: Some("evdev".to_owned()),
                model: Some("pc105".to_owned()),
                repeat_rate: Some(30),
                repeat_delay: Some(250),
            }),
            input: Some(
                [(
                    "*".to_owned(),
                    viewport_ipc::event::Input {
                        tap: Some(true),
                        tap_drag: None,
                        natural_scroll: Some(true),
                        left_handed: None,
                        middle_emulation: None,
                        disable_while_typing: None,
                        accel_speed: Some(0.5),
                        accel_profile: Some("adaptive".to_owned()),
                        click_method: None,
                        scroll_method: None,
                        scroll_factor: Some(1.5),
                        emulate_discrete_scroll: Some(true),
                        scroll_button: Some(274),
                        scroll_button_lock: Some(true),
                        drag_3fg: Some(true),
                    },
                )]
                .into_iter()
                .collect(),
            ),
            notifications: Some(viewport_ipc::event::Notifications {
                sound_file: Some("/sounds/notify.ogg".to_owned()),
                sound_name: Some("message-new-instant".to_owned()),
                history: Some(20),
                dnd: Some(true),
            }),
            magnify: Some(viewport_ipc::event::Magnify {
                step: 0.25,
                max: 6.0,
            }),
            extensions: Some(viewport_ipc::event::Extensions {
                enabled: Some(false),
                hot_reload: Some(false),
                enable: Some(vec!["clock-plus".to_owned()]),
                disable: Some(vec!["workspace-pill".to_owned()]),
            }),
            outputs,
        }
    }

    /// The whole reason this type is allowed to exist separately from
    /// `config::File`: what it writes has to be something that reader
    /// understands, key for key. A field renamed on one side and not the other
    /// would otherwise be a setting that saves, reloads as absent, and is
    /// reported by nothing at all.
    #[test]
    fn every_key_written_is_a_key_the_config_reader_reads() {
        let text = serde_json::to_string(&full()).expect("should serialise");
        let file: crate::config::File = serde_json::from_str(&text).expect("should parse");

        assert_eq!(file.dark_mode, Some(false));
        assert_eq!(file.wallpaper.as_deref(), Some("file:///pic/wall.png"));
        assert_eq!(file.wallpaper_mode.as_deref(), Some("tile"));
        assert_eq!(file.gaps.inner, Some(12));
        assert_eq!(file.gaps.outer, Some(4));
        assert_eq!(file.gaps.smart, Some(true));
        assert_eq!(file.border.radius, Some(10));
        assert_eq!(file.border.width, Some(3));
        assert_eq!(file.border.smart, Some(false));
        assert_eq!(file.cursor.hide_after_ms, Some(0));
        assert_eq!(file.cursor.hide_on_key_press, Some(true));
        assert_eq!(file.cursor.hide_on_touch, None);
        assert_eq!(file.cursor.theme.as_deref(), Some("Adwaita"));
        assert_eq!(file.cursor.size, Some(24));
        assert_eq!(file.cursor.follow_mouse, Some(true));
        assert_eq!(file.cursor.follow_mouse_threshold, Some(1.5));
        assert_eq!(file.cursor.follow_mouse_shrink, Some(4.0));
        assert_eq!(file.cursor.no_warps, Some(true));
        assert_eq!(file.cursor.warp_on_change_workspace, Some(2));
        assert_eq!(file.motion.enabled, Some(false));
        assert_eq!(file.motion.duration, Some(120.0));
        assert_eq!(file.motion.slow, None);
        assert_eq!(file.motion.ease.as_deref(), Some("linear"));
        assert_eq!(file.group.auto_group, Some(true));
        assert_eq!(file.clock.locale.as_deref(), Some("de-DE"));
        assert_eq!(file.clock.hour12, None);
        assert_eq!(file.clock.format.as_deref(), Some("%H:%M"));
        assert_eq!(file.bar.as_deref(), Some("docked"));
        assert_eq!(file.bar_blur, Some(false));
        assert_eq!(file.bar_widgets.len(), 2);
        assert!(matches!(
            file.bar_widgets[0],
            crate::config::BarWidgetConfig::Disk {
                ref path
            } if path.as_deref() == Some("/home")
        ));
        assert!(matches!(
            file.bar_widgets[1],
            crate::config::BarWidgetConfig::Volume
        ));
        assert_eq!(file.bar_items.as_ref().map(Vec::len), Some(2));
        assert!(matches!(
            file.bar_items.as_deref(),
            Some([
                crate::config::BarItemConfig::Module(ref name),
                crate::config::BarItemConfig::Widget(crate::config::BarWidgetConfig::Mpris),
            ]) if name == "clock"
        ));
        assert_eq!(file.logo, Some(false));
        assert_eq!(file.tutorial, Some(true));
        assert_eq!(file.tiling_mode.as_deref(), Some("bsp"));
        assert_eq!(file.layout.as_deref(), Some("scrolling"));
        assert_eq!(
            file.layout_extensions
                .as_ref()
                .map(|m| m.get("mine").map(String::as_str)),
            Some(Some("file:///mine.js"))
        );
        assert_eq!(file.focus_crosses_outputs, Some(false));
        assert_eq!(file.osk.as_deref(), Some("manual"));
        assert_eq!(file.tray, Some(false));
        assert_eq!(file.clipboard_history, Some(10));
        assert_eq!(file.icon_theme.as_deref(), Some("Papirus"));
        assert_eq!(file.theme, Some(serde_json::json!({"color": "red"})));
        assert!(file.rules.is_some());
        assert_eq!(file.layer_rules.as_ref().map(Vec::len), Some(1));
        assert_eq!(file.decorations.as_deref(), Some("client"));
        let workspace = file.workspaces.as_ref().expect("workspaces saved");
        let workspace = workspace.get(&2).expect("workspace 2 saved");
        assert_eq!(workspace.output.as_deref(), Some("DP-1"));
        assert_eq!(workspace.gaps.inner, Some(4));
        assert_eq!(file.opacity.active, Some(0.95));
        assert_eq!(file.opacity.inactive, Some(0.8));
        assert_eq!(file.opacity.fullscreen, Some(1.0));
        assert_eq!(file.idle.lock_after, Some(600));
        assert_eq!(file.idle.blank_after, Some(300));
        assert_eq!(file.idle.lock_delay, Some(10));
        assert_eq!(file.idle.lock_command.as_deref(), Some("swaylock"));
        assert_eq!(file.lid.as_deref(), Some("lock"));
        assert_eq!(file.keyboard.layout.as_deref(), Some("de"));
        assert_eq!(file.keyboard.variant.as_deref(), Some("neo"));
        assert_eq!(file.keyboard.options.as_deref(), Some("caps:escape"));
        assert_eq!(file.keyboard.rules.as_deref(), Some("evdev"));
        assert_eq!(file.keyboard.model.as_deref(), Some("pc105"));
        assert_eq!(file.keyboard.repeat_rate, Some(30));
        assert_eq!(file.keyboard.repeat_delay, Some(250));
        let device = &file.input.as_ref().expect("input saved")["*"];
        assert_eq!(device.tap, Some(true));
        assert_eq!(device.natural_scroll, Some(true));
        assert_eq!(device.accel_speed, Some(0.5));
        assert_eq!(device.accel_profile.as_deref(), Some("adaptive"));
        assert_eq!(device.scroll_factor, Some(1.5));
        assert_eq!(device.emulate_discrete_scroll, Some(true));
        assert_eq!(device.scroll_button, Some(274));
        assert_eq!(device.scroll_button_lock, Some(true));
        assert_eq!(device.drag_3fg, Some(true));
        assert_eq!(
            file.notifications.sound_file.as_deref(),
            Some("/sounds/notify.ogg")
        );
        assert_eq!(
            file.notifications.sound_name.as_deref(),
            Some("message-new-instant")
        );
        assert_eq!(file.notifications.history, Some(20));
        assert_eq!(file.notifications.dnd, Some(true));
        assert_eq!(file.magnify.step, Some(0.25));
        assert_eq!(file.magnify.max, Some(6.0));
        assert_eq!(file.extensions.enabled, Some(false));
        assert_eq!(file.extensions.hot_reload, Some(false));
        assert_eq!(
            file.extensions.enable.as_deref(),
            Some(["clock-plus".to_owned()].as_slice())
        );
        assert_eq!(
            file.extensions.disable.as_deref(),
            Some(["workspace-pill".to_owned()].as_slice())
        );
        assert_eq!(file.extensions.dirs, None);

        let output = file
            .outputs
            .get("DP-1")
            .expect("the monitor should be there");
        assert_eq!(output.enabled, Some(true));
        assert_eq!(output.mode.as_deref(), Some("2560x1440@144"));
        assert_eq!(output.scale, Some(1.25));
        assert_eq!(output.transform.as_deref(), Some("90"));
        assert_eq!(output.x, Some(0));
        assert_eq!(output.y, Some(0));
        assert_eq!(output.mirror.as_deref(), Some("HDMI-A-1"));
        assert_eq!(output.vrr, Some(viewport_ipc::event::VrrMode::Fullscreen));
    }

    /// A detached mirror and a cleared wallpaper are settings with an
    /// explicit "nothing" spelling, and the overlay has to carry that
    /// spelling rather than leaving the key out: absence means "the config
    /// file is still in charge", so a panel that removed the mirror or the
    /// picture would watch them come back on the next start.
    #[test]
    fn an_empty_mirror_or_wallpaper_clears_what_the_file_said() {
        let mut base: crate::config::File = serde_json::from_str(
            r#"{
                "wallpaper": "file:///pic/wall.png",
                "outputs": {"DP-1": {"mirror": "HDMI-A-1"}}
            }"#,
        )
        .expect("the config file");

        let mut outputs = BTreeMap::new();
        outputs.insert(
            "DP-1".to_owned(),
            OutputOverlay {
                mirror: Some(String::new()),
                ..OutputOverlay::default()
            },
        );
        let overlay = Overlay {
            wallpaper: Some(String::new()),
            outputs,
            ..Overlay::default()
        };

        apply(&mut base, &overlay);

        assert_eq!(base.wallpaper.as_deref(), Some(""));
        assert_eq!(
            base.outputs["DP-1"].mirror.as_deref(),
            Some(""),
            "a detached mirror is empty, not absent"
        );
    }

    /// An overlay is what the panel set, not a restatement of the defaults —
    /// otherwise every save would freeze the shipped defaults into the file
    /// and a later release could never change one.
    #[test]
    fn nothing_set_writes_nothing() {
        assert_eq!(
            serde_json::to_string(&Overlay::default()).expect("should serialise"),
            "{}"
        );
        assert_ne!(
            serde_json::to_string(&full()).expect("should serialise"),
            "{}"
        );
    }

    /// Beside the config file, whichever one that is — so `--config` in a
    /// test's temp directory cannot write into the developer's real settings.
    #[test]
    fn the_overlay_follows_the_config_file_it_belongs_to() {
        assert_eq!(
            path(Path::new("/tmp/x/viewport/config.json")),
            PathBuf::from("/tmp/x/viewport/settings.json")
        );
    }

    #[test]
    fn a_save_creates_the_directory_and_replaces_what_was_there() {
        let dir = std::env::temp_dir().join(format!("viewport-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("viewport/settings.json");

        save(&file, &full()).expect("should write");
        let first: crate::config::File =
            serde_json::from_str(&std::fs::read_to_string(&file).expect("should read"))
                .expect("should parse");
        assert_eq!(first.dark_mode, Some(false));

        // Replaced whole rather than merged: the overlay is the panel's
        // current answer, and a save that only ever added keys could never
        // take one back out.
        save(&file, &Overlay::default()).expect("should write again");
        assert_eq!(
            std::fs::read_to_string(&file).expect("should read").trim(),
            "{}"
        );
        // And nothing left behind from the atomic write.
        assert!(!file.with_extension("json.tmp").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A saved overlay names windows and monitor arrangements, so it is no
    /// more public than a saved layout: the newly created directory is 0700
    /// and the file 0600, whatever the umask was.
    #[cfg(unix)]
    #[test]
    fn a_save_creates_private_files_and_leaves_existing_directories_alone() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir =
            std::env::temp_dir().join(format!("viewport-settings-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let nested = dir.join("viewport");
        let file = nested.join("settings.json");

        save(&file, &full()).expect("should write");
        assert_eq!(
            std::fs::metadata(&nested)
                .expect("the created directory")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&file)
                .expect("the overlay")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        // The unique temporary was renamed, not left beside the file.
        assert_eq!(
            std::fs::read_dir(&nested)
                .expect("the directory")
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                .count(),
            0
        );

        // Only a directory this call created is chmodded; one that was already
        // there keeps the mode its owner chose.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&nested).expect("the existing directory");
        std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o755))
            .expect("setting the existing mode");
        save(&file, &Overlay::default()).expect("should write into it");
        assert_eq!(
            std::fs::metadata(&nested)
                .expect("the existing directory")
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "an existing directory must not be chmodded"
        );
        assert_eq!(
            std::fs::metadata(&file)
                .expect("the overlay")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What `save` writes is what `load` reads.
    ///
    /// The reader is a different derive from the writer, and `outputs` is a
    /// plain map rather than an `Option`, so a missing key is a parse error
    /// unless the struct has `#[serde(default)]` — which it did not, and the
    /// saved settings were then silently ignored at startup.
    #[test]
    fn a_saved_overlay_reads_back() {
        let dir =
            std::env::temp_dir().join(format!("viewport-overlay-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("viewport/settings.json");

        save(&file, &full()).expect("should write");
        let read = load(&file).expect("should load").expect("should be there");
        assert_eq!(read.dark_mode, Some(false));
        assert_eq!(read.gaps.as_ref().and_then(|gaps| gaps.inner), Some(12));
        assert_eq!(
            read.outputs.get("DP-1").and_then(|output| output.scale),
            Some(1.25)
        );
        // And a missing file is not an error.
        assert!(load(&dir.join("viewport/absent.json"))
            .expect("missing is fine")
            .is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The overlay is a patch, not a second config file.
    ///
    /// Applying it as one reset every field it did not name — `tray`, the
    /// terminal and the whole `binds` keymap — so a single save from the
    /// settings panel discarded a hand-written configuration.
    #[test]
    fn the_overlay_layers_over_the_file_without_resetting_it() {
        let mut base = crate::config::File {
            tray: Some(false),
            terminal: Some("kitty".to_owned()),
            binds: Some(std::collections::HashMap::new()),
            ..Default::default()
        };
        base.outputs.insert(
            "DP-2".to_owned(),
            crate::config::OutputConfig {
                scale: Some(2.0),
                ..Default::default()
            },
        );
        let mut outputs = BTreeMap::new();
        outputs.insert(
            "DP-1".to_owned(),
            OutputOverlay {
                scale: Some(1.5),
                ..Default::default()
            },
        );
        let overlay = Overlay {
            gaps: Some(viewport_ipc::event::Gaps {
                inner: Some(12),
                outer: None,
                smart: None,
            }),
            outputs,
            ..Default::default()
        };

        apply(&mut base, &overlay);

        // Keys the overlay did not name survive.
        assert_eq!(base.tray, Some(false));
        assert_eq!(base.terminal.as_deref(), Some("kitty"));
        assert!(base.binds.is_some());
        // The overlay's keys win.
        assert_eq!(base.gaps.inner, Some(12));
        // And a monitor it did not name keeps the file's block.
        assert_eq!(base.outputs.get("DP-2").and_then(|o| o.scale), Some(2.0));
        assert_eq!(base.outputs.get("DP-1").and_then(|o| o.scale), Some(1.5));
    }
    /// Every field the overlay carries reaches the config file.
    ///
    /// `settings::apply` used to copy four of `motion`'s eleven fields and
    /// one of `group`'s four, so a settings-panel save dropped the curve
    /// tree and the group drag flags on the next load — the panel wrote a
    /// complete document and the loader read half of it.
    #[test]
    fn every_motion_and_group_field_survives_the_overlay() {
        let mut into = crate::config::File::default();
        apply(&mut into, &full());

        let motion = into.motion;
        assert_eq!(
            motion.bezier, None,
            "the fixture leaves it unset; the point is it is carried when set"
        );
        let windows = motion.windows.as_ref().expect("the fixture sets windows");
        assert_eq!(windows.style.as_deref(), Some("popin"));
        assert_eq!(
            windows
                .spring
                .as_ref()
                .expect("the fixture sets a spring")
                .stiffness,
            Some(400.0)
        );

        assert_eq!(into.group.drag_into_group, Some(false));
        assert_eq!(into.group.group_on_movetoworkspace, Some(true));
    }

    #[test]
    fn partial_motion_and_group_overlays_preserve_base_fields() {
        let mut base = crate::config::File::default();
        base.motion.slow = Some(400.0);
        base.motion.bezier = Some([0.2, 0.0, 0.2, 1.0]);
        base.group.merge_groups_on_drag = Some(false);
        base.group.drag_into_group = Some(true);

        let overlay = Overlay {
            motion: Some(viewport_ipc::event::Motion {
                duration: Some(120.0),
                ..Default::default()
            }),
            group: Some(viewport_ipc::event::Group {
                auto_group: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };

        apply(&mut base, &overlay);

        assert_eq!(base.motion.duration, Some(120.0));
        assert_eq!(base.motion.slow, Some(400.0));
        assert_eq!(base.motion.bezier, Some([0.2, 0.0, 0.2, 1.0]));
        assert_eq!(base.group.auto_group, Some(true));
        assert_eq!(base.group.merge_groups_on_drag, Some(false));
        assert_eq!(base.group.drag_into_group, Some(true));
    }

    /// The fields that arrived after the overlay's shape was settled ride the
    /// same rule: a panel that set them and saved must not lose them to the
    /// loader on the way back. `border.animated`, the idle dim pair, game mode
    /// and the selected wallpaper extension's options were all written by
    /// `config.save` and then dropped by `apply` on the read-back — the same
    /// disease the motion test above pinned, found by the 2026-11-24 audit.
    #[test]
    fn every_late_arriving_field_survives_the_overlay() {
        let mut into = crate::config::File::default();
        apply(&mut into, &full());

        assert_eq!(into.border.animated, Some(true));
        assert_eq!(into.idle.dim_after, Some(120));
        assert_eq!(into.idle.dim_floor, Some(0.25));
        assert_eq!(into.game_mode, Some(true));
        assert_eq!(
            into.wallpaper_options.as_ref().and_then(|o| o.get("angle")),
            Some(&serde_json::json!(45))
        );
    }

    /// And the round trip the panel depends on: a full overlay written out
    /// and read back through `apply` keeps those fields too, which is where
    /// the dropped copy actually bit — `every_key_written_is_a_key_the_
    /// config_reader_reads` parsed the JSON directly and never ran `apply`.
    #[test]
    fn a_saved_overlay_reads_back_whole_through_apply() {
        let text = serde_json::to_string(&full()).expect("should serialise");
        let overlay: Overlay = serde_json::from_str(&text).expect("should parse");

        let mut into = crate::config::File::default();
        apply(&mut into, &overlay);

        let windows = into
            .motion
            .windows
            .as_ref()
            .expect("windows survive the save and the apply");
        assert_eq!(windows.style.as_deref(), Some("popin"));
        assert_eq!(into.group.drag_into_group, Some(false));

        // The late arrivals round-trip through the same save and read-back.
        assert_eq!(into.border.animated, Some(true));
        assert_eq!(into.idle.dim_after, Some(120));
        assert_eq!(into.idle.dim_floor, Some(0.25));
        assert_eq!(into.game_mode, Some(true));
        assert_eq!(
            into.wallpaper_options.as_ref().and_then(|o| o.get("angle")),
            Some(&serde_json::json!(45))
        );
        // The extension policy round-trips per field; `dirs` stays absent so
        // the file's own scan directories keep standing.
        assert_eq!(into.extensions.enabled, Some(false));
        assert_eq!(into.extensions.hot_reload, Some(false));
        assert_eq!(
            into.extensions.enable.as_deref(),
            Some(["clock-plus".to_owned()].as_slice())
        );
        assert_eq!(
            into.extensions.disable.as_deref(),
            Some(["workspace-pill".to_owned()].as_slice())
        );
        assert_eq!(into.extensions.dirs, None);
    }

    /// `docs/ipc.md`'s "What is written" is the one user-facing statement of
    /// what survives a restart, and the overlay's two newest keys —
    /// `wallpaper_options` and `game_mode`, both of which can be set and saved
    /// through the runtime setters — were not in it. A reader was told the
    /// newest settings were lost. This compares the list with the top-level
    /// keys a full save actually serialises, so the next key added to the
    /// overlay fails here rather than in the doc's silence.
    #[test]
    fn the_documented_saved_keys_are_the_ones_a_save_writes() {
        let doc = include_str!("../../../docs/ipc.md");
        let (list, _) = doc
            .split_once("What is written:")
            .and_then(|(_, rest)| rest.split_once("`outputs` entry"))
            .expect("the What is written list");
        let mut listed: Vec<&str> = list.split('`').skip(1).step_by(2).collect();
        // The list ends at the `outputs` entry; monitors are the one key whose
        // contents are not a fixed list, so it is named in prose and added
        // back here.
        listed.push("outputs");
        listed.sort_unstable();

        let written = serde_json::to_value(full()).expect("the overlay serialises");
        let mut keys: Vec<&str> = written
            .as_object()
            .expect("an overlay is an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();

        assert_eq!(keys, listed, "a save and the documented list differ");
    }

    #[cfg(unix)]
    #[test]
    fn a_save_refuses_to_overwrite_a_symlink_or_non_regular_file() {
        use std::os::unix::fs::symlink;

        let dir =
            std::env::temp_dir().join(format!("viewport-settings-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = dir.join("store");
        let cfg = dir.join("viewport");
        std::fs::create_dir_all(&store).expect("store dir");
        std::fs::create_dir_all(&cfg).expect("cfg dir");

        let target = store.join("settings.json");
        std::fs::write(&target, "{\"dark_mode\":true}\n").expect("store file");
        let link = cfg.join("settings.json");
        symlink(&target, &link).expect("symlink");

        let err = save(&link, &full()).expect_err("must refuse symlink target");
        assert!(
            err.to_string().contains("symbolic link"),
            "unexpected error: {err}"
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("link still exists")
                .file_type()
                .is_symlink(),
            "symlink must remain intact"
        );
        assert_eq!(
            std::fs::read_to_string(&target).expect("target intact"),
            "{\"dark_mode\":true}\n"
        );

        // Dangling symlink must also be refused, not replaced.
        let dangling = cfg.join("dangling-settings.json");
        symlink(store.join("missing.json"), &dangling).expect("dangling symlink");
        let err = save(&dangling, &full()).expect_err("must refuse dangling symlink");
        assert!(
            err.to_string().contains("symbolic link"),
            "unexpected error: {err}"
        );
        assert!(std::fs::symlink_metadata(&dangling)
            .expect("dangling link still exists")
            .file_type()
            .is_symlink());

        // Non-regular file (directory) must also be refused before writing a temp file.
        let as_dir = cfg.join("dir-settings.json");
        std::fs::create_dir(&as_dir).expect("dir");
        let err = save(&as_dir, &full()).expect_err("must refuse directory");
        assert!(
            err.to_string().contains("non-regular file"),
            "unexpected error: {err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_overlay_value_over_the_cap_is_refused_on_load_and_save() {
        // The overlay file is read at every startup and reload and feeds the
        // same retained Values the socket setters bound. Its whole-file cap
        // still let one value run to ~1 MiB; each retained value now takes
        // the IPC bound on the way in, and `save` refuses to write what
        // `load` would refuse to read back.
        let big = serde_json::Value::String(
            "x".repeat(viewport_ipc::request::MAX_CONFIG_VALUE_BYTES + 1),
        );
        for key in [
            "theme",
            "rules",
            "layer_rules",
            "workspaces",
            "wallpaper_options",
        ] {
            let mut overlay = Overlay::default();
            match key {
                "theme" => overlay.theme = Some(big.clone()),
                "rules" => overlay.rules = Some(big.clone()),
                "layer_rules" => overlay.layer_rules = Some(big.clone()),
                "workspaces" => overlay.workspaces = Some(big.clone()),
                _ => overlay.wallpaper_options = Some(big.clone()),
            }
            let dir = std::env::temp_dir()
                .join(format!("viewport-overlay-cap-{key}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let file = dir.join("viewport/settings.json");
            std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
            std::fs::write(&file, serde_json::to_string(&overlay).expect("serialise"))
                .expect("overlay file");
            let error = load(&file)
                .expect_err("must refuse oversized overlay")
                .to_string();
            assert!(error.contains(key), "{key}: {error}");
            let error = save(&file, &overlay)
                .expect_err("must refuse oversized save")
                .to_string();
            assert!(error.contains(key), "{key}: {error}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn touched_keys_tracks_every_populated_field() {
        let empty = Overlay::default();
        assert!(empty.touched_keys().is_empty());
        assert!(empty.touched_inputs().is_empty());
        assert!(empty.touched_outputs().is_empty());

        let all = full();
        // Every top-level field of Overlay except `input` and `outputs` is a SettingKey.
        let serialised = serde_json::to_value(&all).expect("serialise");
        let top_level_count = serialised.as_object().expect("object").len();
        assert_eq!(
            all.touched_keys().len() + 2,
            top_level_count,
            "touched_keys must cover every non-map field in Overlay"
        );
        assert!(!all.touched_inputs().is_empty());
        assert!(all.touched_outputs().contains("DP-1"));
    }

    fn async_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "viewport-settings-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn async_save_coalesces_to_the_latest_overlay_and_writes_atomically() {
        let dir = async_dir("async-coalesce");
        let file = dir.join("viewport/settings.json");

        let first = Overlay {
            dark_mode: Some(false),
            wallpaper: Some("file:///old/wallpaper.png".to_owned()),
            ..Default::default()
        };
        let middle = Overlay::default();
        let latest = Overlay {
            dark_mode: Some(true),
            gaps: Some(viewport_ipc::event::Gaps {
                inner: Some(9),
                outer: Some(2),
                smart: Some(true),
            }),
            ..Default::default()
        };

        let mut writer = Writer::default();
        // Hold the worker so a burst for the same path is guaranteed to pile
        // up in the single pending slot before any write starts.
        writer.pause();
        for overlay in [&first, &middle, &latest] {
            let text = prepare(&file, overlay).expect("prepare");
            writer
                .enqueue(SaveJob {
                    path: file.clone(),
                    text,
                })
                .expect("enqueue");
        }
        {
            let (lock, _) = &*writer.shared;
            assert_eq!(
                lock.lock().unwrap_or_else(|e| e.into_inner()).pending.len(),
                1,
                "rapid saves for one path coalesce into one pending snapshot"
            );
        }
        assert_eq!(writer.writes(), 0, "nothing is written while held");

        writer.resume();
        writer.wait_idle();

        assert_eq!(writer.writes(), 1, "only the latest snapshot was written");
        assert!(writer.take_failures().is_empty());
        let text = std::fs::read_to_string(&file).expect("settings.json");
        let read: Overlay = serde_json::from_str(&text).expect("valid overlay");
        assert_eq!(read, latest, "the last queued overlay won");
        assert_eq!(
            std::fs::read_dir(file.parent().expect("parent"))
                .expect("the directory")
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                .count(),
            0,
            "the unique temporary was renamed, not left behind"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_save_reports_invalid_overlay_immediately_and_never_enqueues() {
        let dir = async_dir("async-invalid");
        let file = dir.join("settings.json");
        let big = serde_json::Value::String(
            "x".repeat(viewport_ipc::request::MAX_CONFIG_VALUE_BYTES + 1),
        );
        let overlay = Overlay {
            theme: Some(big),
            ..Default::default()
        };
        let error = save_async(&file, &overlay)
            .expect_err("an over-cap value is refused before enqueue")
            .to_string();
        assert!(error.contains("theme"), "{error}");
        assert!(!file.exists(), "no file was written");

        #[cfg(unix)]
        {
            let target = dir.join("real.json");
            std::fs::write(&target, "{}\n").expect("target");
            let link = dir.join("linked.json");
            std::os::unix::fs::symlink(&target, &link).expect("symlink");
            let error = save_async(&link, &Overlay::default())
                .expect_err("a symlink target is refused immediately")
                .to_string();
            assert!(error.contains("symbolic link"), "{error}");
            assert_eq!(
                std::fs::read_to_string(&target).expect("target intact"),
                "{}\n"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn async_save_failure_is_recorded_and_the_writer_keeps_working() {
        use std::os::unix::fs::symlink;

        let dir = async_dir("async-failure");
        let victim = dir.join("victim.json");
        std::fs::write(&victim, "outside\n").expect("victim");
        let file = dir.join("settings.json");

        // Prepare against a regular file, then let the destination become a
        // symlink before the worker gets to it. The write-time check has to
        // re-refuse it and leave the link and its target alone.
        let overlay = Overlay {
            dark_mode: Some(true),
            ..Default::default()
        };
        let text = prepare(&file, &overlay).expect("prepare");
        symlink(&victim, &file).expect("symlink");

        let mut writer = Writer::default();
        writer.pause();
        writer
            .enqueue(SaveJob {
                path: file.clone(),
                text,
            })
            .expect("enqueue");
        writer.resume();
        writer.wait_idle();

        let failures = writer.take_failures();
        assert_eq!(failures.len(), 1, "the async failure was recorded");
        assert_eq!(failures[0].0, file);
        assert!(
            failures[0].1.contains("symbolic link"),
            "unexpected failure: {}",
            failures[0].1
        );
        assert!(std::fs::symlink_metadata(&file)
            .expect("the link still exists")
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(&victim).expect("victim intact"),
            "outside\n"
        );

        // The worker thread survives the failure and still writes later jobs.
        std::fs::remove_file(&file).expect("remove link");
        let recovered = dir.join("recovered.json");
        let text = prepare(&recovered, &overlay).expect("prepare recovery");
        writer
            .enqueue(SaveJob {
                path: recovered.clone(),
                text,
            })
            .expect("enqueue recovery");
        writer.wait_idle();
        assert_eq!(writer.writes(), 2);
        assert!(writer.take_failures().is_empty());
        let read: Overlay =
            serde_json::from_str(&std::fs::read_to_string(&recovered).expect("recovered settings"))
                .expect("valid overlay");
        assert_eq!(read, overlay);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_async_lands_on_disk_when_flushed() {
        let dir = async_dir("async-flush");
        let file = dir.join("viewport/settings.json");
        let overlay = full();

        save_async(&file, &overlay).expect("deferred save");
        let failures = flush();
        assert!(
            failures.is_empty(),
            "unexpected settings writer failures: {failures:?}"
        );
        let read = load(&file).expect("load").expect("written");
        assert_eq!(read, overlay);
        assert_eq!(
            std::fs::read_dir(file.parent().expect("parent"))
                .expect("the directory")
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                .count(),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
