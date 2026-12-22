// SPDX-License-Identifier: GPL-3.0-or-later
use crate::dbus::sync::connection::BuildBlocking as _;
//
// Dark mode, via the desktop settings portal. Ports src/appearance.c.
//
// A compositor cannot make its clients dark by styling anything: Firefox, GTK
// and Qt apps each decide for themselves, and they all ask the same question —
// the `color-scheme` key in the `org.freedesktop.appearance` namespace, read
// over D-Bus through xdg-desktop-portal. With nothing answering, every
// application falls back to light however the shell looks.
//
// Normally that answer comes from a desktop environment. There is not one here,
// so the compositor answers directly by implementing
// org.freedesktop.impl.portal.Settings. Deliberately not by setting GSettings
// keys: that route needs dconf and GNOME's schemas installed, and silently does
// nothing when they are absent.
//
// It shares the D-Bus thread arrangement with `notification.rs` — zbus wants an
// async runtime and this loop is GLib with calloop inside it — but not its
// channel: everything here is answered from state the object already holds, so
// nothing has to reach the compositor to reply.

use crate::dbus::sync::EmitSignalExt as _;
use crate::dbus::sync::NameRequestExt as _;
use crate::dbus_util::Deadline;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use zbus::{OwnedVariant, Variant};

const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.viewport";
const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
const INTERFACE: &str = "org.freedesktop.impl.portal.Settings";
const APPEARANCE: &str = "org.freedesktop.appearance";
const GNOME: &str = "org.gnome.desktop.interface";

/// `color-scheme` as the specification numbers it.
///
/// The numbers are the interface: a client reads the integer, so 1 has to mean
/// dark whatever this compositor would rather call it.
pub const PREFER_DARK: u32 = 1;
pub const PREFER_LIGHT: u32 = 2;

/// What the portal answers with.
#[derive(Debug, Clone)]
pub struct Settings {
    pub color_scheme: u32,
    /// The cursor the compositor actually draws. A toolkit sizes its own
    /// cursors from these, and a disagreement here is a cursor that changes
    /// size as it crosses from a window into the desktop.
    pub cursor_theme: String,
    pub cursor_size: i32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            color_scheme: PREFER_DARK,
            cursor_theme: "default".to_owned(),
            cursor_size: 24,
        }
    }
}

/// A value the way D-Bus carries it.
///
/// Infallible for everything here: only file descriptors can fail to be owned,
/// and a setting is never one.
pub use crate::dbus_util::owned;

/// How long any single call on the portal connection may run.
///
/// zbus's default is no bound at all, so a bus daemon that stopped answering
/// left calling threads waiting forever. Matches `notification.rs`.
const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long startup waits for the bus before giving up on the portals.
///
/// Connecting, serving the interfaces and claiming the name are round trips to
/// the daemon on the compositor's main thread on the way into the event loop.
/// Matches `notification.rs`.
const START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether a wedged session bus may stall the compositor this long while
/// announcing a setting change. An emit that outlives it is abandoned on
/// its throwaway thread (collected by zbus's own method timeout) rather
/// than holding the event loop open.
const EMIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Emit one `SettingChanged` signal under [`EMIT_TIMEOUT`] rather than
/// blocking the compositor thread unboundedly. Runs on a throwaway thread
/// via `with_deadline`; a timeout is logged and the emit is abandoned.
fn emit_setting(
    connection: &crate::dbus::sync::Connection,
    namespace: &str,
    key: &str,
    value: &Variant<'static>,
) {
    let connection = connection.clone();
    let ns_owned = namespace.to_owned();
    let key_owned = key.to_owned();
    let value = value.clone();
    let timed_out = crate::dbus_util::with_deadline(EMIT_TIMEOUT, "appearance-signal", move || {
        connection.emit_blocking(
            None::<&str>,
            OBJECT_PATH,
            INTERFACE,
            "SettingChanged",
            &(ns_owned.as_str(), key_owned.as_str(), value),
        )
    });
    match timed_out {
        Deadline::Answered(Ok(())) => {}
        Deadline::Answered(Err(e)) => tracing::warn!("could not announce {namespace}/{key}: {e}"),
        Deadline::Expired => tracing::warn!(
            "announcing {namespace}/{key} timed out after {:?}",
            EMIT_TIMEOUT
        ),
        Deadline::Unspawned(error) => tracing::warn!(
            "announcing {namespace}/{key} could not be asked: no deadline thread: {error}"
        ),
    }
}

/// The `org.gnome.desktop.interface` keys.
///
/// Answering only color-scheme is worse than providing no portal at all: a
/// client that finds a working Settings implementation trusts it instead of
/// falling back to its own defaults, so a missing font or text-scaling value
/// becomes a measurement of zero rather than a sensible default. Toolkits size
/// menus from exactly these keys.
///
/// The values are conventional defaults rather than anything clever — the point
/// is that every key a toolkit asks for gets a usable answer.
pub fn gnome_settings(settings: &Settings) -> HashMap<String, OwnedVariant> {
    let dark = settings.color_scheme == PREFER_DARK;
    let mut keys = HashMap::new();
    keys.insert(
        "color-scheme".to_owned(),
        owned(if dark { "prefer-dark" } else { "prefer-light" }),
    );
    keys.insert(
        "gtk-theme".to_owned(),
        owned(if dark { "Adwaita-dark" } else { "Adwaita" }),
    );
    keys.insert("icon-theme".to_owned(), owned("Adwaita"));
    keys.insert("font-name".to_owned(), owned("Sans 10"));
    keys.insert("monospace-font-name".to_owned(), owned("Monospace 10"));
    keys.insert("document-font-name".to_owned(), owned("Sans 10"));
    keys.insert("text-scaling-factor".to_owned(), owned(1.0f64));
    keys.insert(
        "cursor-theme".to_owned(),
        owned(settings.cursor_theme.as_str()),
    );
    keys.insert("cursor-size".to_owned(), owned(settings.cursor_size));
    keys.insert("enable-animations".to_owned(), owned(true));
    keys
}

/// The `org.freedesktop.appearance` keys.
pub fn appearance_settings(settings: &Settings) -> HashMap<String, OwnedVariant> {
    let mut keys = HashMap::new();
    keys.insert("color-scheme".to_owned(), owned(settings.color_scheme));
    // Documented in the same namespace, and clients read both.
    keys.insert("contrast".to_owned(), owned(0u32));
    keys
}

/// One setting, or `None` when the key is genuinely unknown.
///
/// Unknown has to stay distinguishable from absent: the specification requires
/// an error for a key that does not exist, and clients fall back cleanly on it
/// where they would take a zero at face value.
pub fn lookup(settings: &Settings, namespace: &str, key: &str) -> Option<OwnedVariant> {
    match namespace {
        APPEARANCE => appearance_settings(settings).remove(key),
        GNOME => gnome_settings(settings).remove(key),
        _ => None,
    }
}

/// Every namespace, as `ReadAll` returns them.
///
/// The requested patterns are ignored, as in `src/appearance.c:151`: a client
/// asking for one namespace and being given two has what it asked for, and
/// matching the specification's glob syntax here would be a parser whose only
/// effect is to withhold answers.
pub fn read_all(settings: &Settings) -> HashMap<String, HashMap<String, OwnedVariant>> {
    HashMap::from([
        (APPEARANCE.to_owned(), appearance_settings(settings)),
        (GNOME.to_owned(), gnome_settings(settings)),
    ])
}

/// The half the compositor keeps.
#[derive(Default)]
pub struct Appearance {
    settings: Arc<Mutex<Settings>>,
    /// Kept to emit `SettingChanged`, and `None` when the name could not be
    /// claimed.
    connection: Option<crate::dbus::sync::Connection>,
}

impl Appearance {
    /// Claim the name and start answering.
    ///
    /// A failure is not fatal: a session with no D-Bus, or one where a real
    /// desktop portal already owns the name, still has a working compositor —
    /// its applications simply keep their own defaults, which is what they had
    /// a moment ago.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        settings: Settings,
        screencast: crate::screencast::portal::ScreenCast,
        screenshot: crate::screenshot::Screenshot,
        inhibit: crate::inhibit::PortalInhibit,
        shortcuts: crate::shortcuts::GlobalShortcuts,
        input_capture_shared: crate::input_capture::Shared,
        session_compositor: bool,
    ) -> anyhow::Result<()> {
        let scheme = settings.color_scheme;
        *crate::dbus_util::lock_unpoisoned(&self.settings) = settings;

        let sessions = screencast.sessions();
        let portal = Portal {
            settings: self.settings.clone(),
            sessions: sessions.clone(),
        };
        // One connection for both interfaces, because they share a bus name.
        //
        // A second connection claiming org.freedesktop.impl.portal.desktop.
        // viewport does not get it — the first one holds it — so whichever
        // interface was built second was simply absent from the bus, and the
        // portal frontend fell through to another backend without saying
        // anything. Settings and ScreenCast live at the same object path, as
        // they do in every other portal implementation.
        //
        // The name is claimed if it is free and left alone if it is not,
        // rather than replacing whoever holds it: a real desktop portal
        // running alongside knows more about the session than this does.
        // Before it is handed over: the watcher needs the same sessions the
        // object on the bus is keeping.
        let closer = screencast.closer();

        // The fourth interface, built here rather than passed in, because
        // everything it needs is what the screencast object already holds: the
        // same session table — the frontend uses one session handle across
        // both interfaces, see `portal::Session` — and the same channel to the
        // compositor. Handing it in from `main` would mean threading both of
        // those out of the screencast object and back in, to arrive at the
        // same pair.
        let remote =
            crate::screencast::remote::RemoteDesktop::new(closer.clone(), sessions.clone());
        // The clipboard interface, on the same session table and channel for
        // the same reason: a remote-desktop session asks for it before Start
        // and the grant is a field on the row that call already reads.
        let clipboard = crate::screencast::remote::Clipboard::new(closer.clone(), sessions.clone());
        let input_capture = crate::input_capture::InputCapture::new(
            closer.clone(),
            sessions.clone(),
            input_capture_shared,
        );

        let portal_shortcuts = shortcuts.clone();
        let built = crate::dbus_util::with_deadline(
            START_TIMEOUT,
            "portal-bus",
            move || -> anyhow::Result<crate::dbus::sync::Connection> {
                let connection = crate::dbus::sync::connection::Builder::session()
                    .method_timeout(CALL_TIMEOUT)
                    .serve_at(OBJECT_PATH, portal)
                    .serve_at(OBJECT_PATH, screencast)
                    .serve_at(OBJECT_PATH, remote)
                    .serve_at(OBJECT_PATH, clipboard)
                    .serve_at(OBJECT_PATH, input_capture)
                    .serve_at(OBJECT_PATH, screenshot)
                    .serve_at(OBJECT_PATH, inhibit)
                    .serve_at(OBJECT_PATH, portal_shortcuts)
                    .build_blocking()?;

                // Asked for with `crate::dbus::name_flags` rather than the builder's
                // `.name()`, which is what made the paragraph above false: zbus's
                // default carries `ReplaceExisting`, so this did take the name from
                // whoever held it — including from the session a nested compositor was
                // started inside.
                // Asked for at all only by the session's own compositor — see
                // `crate::dbus::may_claim`, the rule this obeys like every other name.
                if crate::dbus::may_claim(session_compositor) {
                    let reply = connection.take_name(BUS_NAME, crate::dbus::name_flags());
                    crate::dbus::log_name_reply(BUS_NAME, reply);
                } else {
                    crate::dbus::log_name_skipped(BUS_NAME);
                }

                Ok(connection)
            },
        );
        let connection = match built {
            Deadline::Answered(Ok(connection)) => connection,
            Deadline::Answered(Err(e)) => return Err(e),
            Deadline::Expired => {
                return Err(anyhow::anyhow!(
                    "the session bus did not answer within {START_TIMEOUT:?}"
                ));
            }
            Deadline::Unspawned(error) => {
                return Err(anyhow::anyhow!(
                    "the session bus could not be asked: no deadline thread: {error}"
                ));
            }
        };

        crate::screencast::portal::watch_frontend(connection.clone(), sessions, closer);
        // And the shortcuts sessions a dead frontend created, which the
        // screencast watcher cannot see: it only knows the sessions in its
        // own table, and these live in the shortcuts table beside it.
        shortcuts.set_connection(connection.clone());
        crate::shortcuts::watch_frontend_departures(shortcuts);

        self.connection = Some(connection);
        tracing::info!(
            "settings, screencast, remote desktop, input capture, screenshot, inhibit and \
             global-shortcuts portals up, \
             color-scheme={scheme}"
        );
        Ok(())
    }

    /// The cursor a toolkit is told to use.
    ///
    /// Told once at startup and again on every reload that touches it: a
    /// running application sizes its own cursors from these keys, so a
    /// compositor that changed its pointer without saying so leaves every
    /// window drawing the old size for the rest of the session.
    pub fn set_cursor(&mut self, theme: &str, size: i32) {
        // Clamp so a wrapped/zero size from config or IPC can never be served
        // as `cursor-size` while the compositor clamps its own pointer.
        let size = size.clamp(1, i32::MAX);
        {
            let mut settings = crate::dbus_util::lock_unpoisoned(&self.settings);
            if settings.cursor_theme == theme && settings.cursor_size == size {
                return;
            }
            settings.cursor_theme = theme.to_owned();
            settings.cursor_size = size;
        }

        let Some(connection) = self.connection.as_ref() else {
            return;
        };
        // In the GNOME namespace, which is where both keys live — the
        // freedesktop one carries only the colour scheme and the contrast.
        for (key, value) in [
            ("cursor-theme", Variant::from(theme.to_owned())),
            ("cursor-size", Variant::from(size)),
        ] {
            emit_setting(connection, GNOME, key, &value);
        }
        tracing::info!("cursor now {theme} at {size}");
    }

    /// The connection the portal interfaces are served on.
    ///
    /// Handed out so the inhibit registry can remove a request object left
    /// behind by a frontend that crashed — the one piece of cleanup that needs
    /// the connection from outside this file. `None` when the name could not
    /// be claimed, in which case nothing was published on it either.
    pub fn connection(&self) -> Option<crate::dbus::sync::Connection> {
        self.connection.clone()
    }

    /// What the portal is currently telling clients the cursor size is.
    pub fn cursor_size(&self) -> i32 {
        crate::dbus_util::lock_unpoisoned(&self.settings).cursor_size
    }

    pub fn is_dark(&self) -> bool {
        crate::dbus_util::lock_unpoisoned(&self.settings).color_scheme == PREFER_DARK
    }

    /// Switch the session between dark and light.
    ///
    /// Running applications change on the signal rather than at next start,
    /// which is the whole reason the portal is a service and not a file.
    /// Asking for the scheme the session is already serving changes nothing
    /// and announces nothing — see `switch_scheme`.
    pub fn set_dark(&mut self, dark: bool) {
        let signals = {
            let mut settings = crate::dbus_util::lock_unpoisoned(&self.settings);
            switch_scheme(&mut settings, dark)
        };
        if signals.is_empty() {
            return;
        }

        let Some(connection) = self.connection.as_ref() else {
            return;
        };
        // Both namespaces, because clients read one or the other and not both:
        // `ReadAll` answers with all three of these keys, so announcing in one
        // namespace only reaches half of them — GTK3 reads the theme *name* in
        // the GNOME one, which is why `gtk-theme` is in there beside the
        // scheme. `announced` carries the full reasoning and the values, so
        // what goes out here is what the next `ReadAll` will answer with.
        for (namespace, key, value) in signals {
            emit_setting(connection, namespace, key, &value);
        }
        tracing::info!("color-scheme now {}", if dark { "dark" } else { "light" });
    }
}

/// The keys a change of colour scheme has to be announced under.
///
/// Both namespaces, because clients read one or the other and not both. An
/// application that read `org.freedesktop.appearance` follows a toggle
/// announced there; one that read `org.gnome.desktop.interface` keeps the
/// scheme it started with for the rest of the session and looks like a portal
/// that does not work. GTK3 is in the second group — it reads the theme
/// *name* — which is why `gtk-theme` is in here beside the scheme.
///
/// Read out of `appearance_settings` and `gnome_settings` rather than written
/// again, so the value announced is the value the next `ReadAll` will answer
/// with.
fn announced(settings: &Settings) -> Vec<(&'static str, &'static str, Variant<'static>)> {
    let appearance = appearance_settings(settings);
    let gnome = gnome_settings(settings);
    [
        (APPEARANCE, "color-scheme"),
        (GNOME, "color-scheme"),
        (GNOME, "gtk-theme"),
    ]
    .into_iter()
    .filter_map(|(namespace, key)| {
        let value = if namespace == APPEARANCE {
            appearance.get(key)
        } else {
            gnome.get(key)
        }?;
        Some((namespace, key, Variant::from(value.clone())))
    })
    .collect()
}

/// Apply a colour-scheme request and say what has to be announced.
///
/// Empty when the value asked for is the one already being served. A switch
/// pressed twice, or a `config.dark_mode` that names the state the session is
/// already in, must not produce a second round of signals: every client on the
/// bus re-reads on each one, so the repeated signal is a wakeup over a value
/// that did not change — and the shell's own switch follows the signal it
/// hears, which makes a repeated emit a loop rather than a no-op.
///
/// The state is moved before the announcement is worked out, so what goes out
/// is the new value rather than the one being replaced.
fn switch_scheme(
    settings: &mut Settings,
    dark: bool,
) -> Vec<(&'static str, &'static str, Variant<'static>)> {
    let value = if dark { PREFER_DARK } else { PREFER_LIGHT };
    if settings.color_scheme == value {
        return Vec::new();
    }
    settings.color_scheme = value;
    announced(settings)
}

/// The object on the bus.
struct Portal {
    settings: Arc<Mutex<Settings>>,
    /// The shared frontend registry, so the Settings methods can insist the
    /// caller is the portal frontend like every other `impl.portal` method.
    sessions: crate::screencast::portal::Sessions,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Settings")]
impl Portal {
    /// Every setting, both namespaces.
    ///
    /// Only the portal frontend may call this. The session bus is reachable
    /// by every process in the session, and the values carry what the
    /// desktop is drawing; every other implementation interface already
    /// refuses a call from anyone else.
    fn read_all(
        &self,
        _namespaces: Vec<String>,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<HashMap<String, HashMap<String, OwnedVariant>>> {
        if !crate::screencast::portal::called_by_frontend(&self.sessions, "settings", &header) {
            return Err(zbus::fdo::Error::AccessDenied(
                "not the portal frontend".into(),
            ));
        }
        Ok(read_all(&crate::dbus_util::lock_unpoisoned(&self.settings)))
    }

    fn read(
        &self,
        namespace: &str,
        key: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<OwnedVariant> {
        if !crate::screencast::portal::called_by_frontend(&self.sessions, "settings", &header) {
            return Err(zbus::fdo::Error::AccessDenied(
                "not the portal frontend".into(),
            ));
        }
        lookup(
            &crate::dbus_util::lock_unpoisoned(&self.settings),
            namespace,
            key,
        )
        .ok_or_else(|| {
            // This specific error, because it is what a client checks for
            // before falling back to its own default.
            zbus::fdo::Error::UnknownProperty(format!("unknown setting {namespace}/{key}"))
        })
    }

    /// Announced when the scheme changes, so a running application switches
    /// rather than waiting to be restarted.
    ///
    /// Declared here only to put it in the introspection — it is emitted
    /// through the connection, from `set_dark`, where the compositor knows the
    /// scheme changed. A client subscribes by match rule either way.
    #[zbus(signal)]
    async fn setting_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        namespace: &str,
        key: &str,
        value: Variant<'_>,
    ) -> zbus::Result<()>;

    // Lower case, and named explicitly because zbus would otherwise publish it
    // as `Version` — the interface spells it `version`, and a client reading
    // the version to decide what it may ask for finds nothing at all.
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dark() -> Settings {
        Settings {
            color_scheme: PREFER_DARK,
            cursor_theme: "Bibata".to_owned(),
            cursor_size: 32,
        }
    }

    fn light() -> Settings {
        Settings {
            color_scheme: PREFER_LIGHT,
            ..dark()
        }
    }

    #[test]
    fn a_reload_moves_the_cursor_the_portal_reports() {
        // Set once at startup and never again meant a size changed in the
        // config file reached the compositor's own pointer and nothing else:
        // every toolkit kept the value it was told when it started.
        let mut appearance = Appearance::default();
        *appearance.settings.lock().unwrap() = dark();
        appearance.set_cursor("Adwaita", 48);
        assert_eq!(appearance.cursor_size(), 48);
        let keys = gnome_settings(&appearance.settings.lock().unwrap());
        assert_eq!(
            String::try_from(keys["cursor-theme"].clone()).unwrap(),
            "Adwaita"
        );
    }

    #[test]
    fn the_scheme_is_the_number_clients_read() {
        // The integer is the interface. Naming them the other way round makes
        // every application light while the shell is dark, and nothing in the
        // log says so.
        let keys = appearance_settings(&dark());
        assert_eq!(u32::try_from(&keys["color-scheme"]).unwrap(), 1);
        let light = Settings {
            color_scheme: PREFER_LIGHT,
            ..dark()
        };
        assert_eq!(
            u32::try_from(&appearance_settings(&light)["color-scheme"]).unwrap(),
            2
        );
    }

    /// A toggle has to be announced in both namespaces. GTK3 reads the theme
    /// name in the GNOME one and never looks at the freedesktop scheme, so a
    /// session that announced only the latter switched the compositor, the
    /// shell and libadwaita applications and left every GTK3 window light.
    #[test]
    fn a_toggle_is_announced_in_both_namespaces() {
        let keys = announced(&dark());
        let named: Vec<(&str, &str)> = keys
            .iter()
            .map(|(namespace, key, _)| (*namespace, *key))
            .collect();
        assert_eq!(
            named,
            [
                (APPEARANCE, "color-scheme"),
                (GNOME, "color-scheme"),
                (GNOME, "gtk-theme"),
            ]
        );
    }

    /// And what is announced is what the next read answers with. Announcing a
    /// value that `ReadAll` does not agree with is worse than announcing
    /// nothing: a client that re-reads on the signal — which is what a client
    /// is supposed to do — would be handed back the value it just replaced.
    #[test]
    fn what_is_announced_is_what_is_answered() {
        for settings in [
            dark(),
            Settings {
                color_scheme: PREFER_LIGHT,
                ..dark()
            },
        ] {
            for (namespace, key, value) in announced(&settings) {
                let answered =
                    lookup(&settings, namespace, key).expect("an announced key is a readable key");
                assert_eq!(
                    value,
                    Variant::from(answered),
                    "{namespace}/{key} is announced as something else"
                );
            }
        }
    }

    #[test]
    fn the_gnome_namespace_says_the_same_thing_in_its_own_words() {
        // GTK reads the string here rather than the integer above, so the two
        // have to agree — a client that got them from different sources would
        // draw a dark window with a light titlebar.
        let keys = gnome_settings(&dark());
        assert_eq!(
            String::try_from(keys["color-scheme"].clone()).unwrap(),
            "prefer-dark"
        );
        assert_eq!(
            String::try_from(keys["gtk-theme"].clone()).unwrap(),
            "Adwaita-dark"
        );
    }

    #[test]
    fn every_key_a_toolkit_asks_for_has_an_answer() {
        // A client that finds a working portal trusts it instead of falling
        // back, so a missing font becomes a measurement of zero rather than a
        // sensible default.
        let keys = gnome_settings(&dark());
        for key in [
            "font-name",
            "monospace-font-name",
            "document-font-name",
            "text-scaling-factor",
            "icon-theme",
            "cursor-theme",
            "cursor-size",
            "enable-animations",
        ] {
            assert!(keys.contains_key(key), "{key} has no answer");
        }
    }

    #[test]
    fn the_cursor_reported_is_the_cursor_drawn() {
        // A toolkit sizes its own cursors from these. Reporting a default while
        // the compositor draws something else is a pointer that changes size as
        // it crosses from a window onto the desktop.
        let keys = gnome_settings(&dark());
        assert_eq!(
            String::try_from(keys["cursor-theme"].clone()).unwrap(),
            "Bibata"
        );
        assert_eq!(i32::try_from(&keys["cursor-size"]).unwrap(), 32);
    }

    #[test]
    fn an_unknown_key_is_unknown_rather_than_zero() {
        // The specification requires an error, and clients fall back cleanly on
        // it where they would take a zero at face value.
        assert!(lookup(&dark(), APPEARANCE, "colour-scheme").is_none());
        assert!(lookup(&dark(), "com.example.whatever", "color-scheme").is_none());
        assert!(lookup(&dark(), APPEARANCE, "color-scheme").is_some());
        assert!(lookup(&dark(), GNOME, "font-name").is_some());
    }

    #[test]
    fn read_all_carries_both_namespaces() {
        let all = read_all(&dark());
        assert!(all.contains_key(APPEARANCE));
        assert!(all.contains_key(GNOME));
    }

    /// A session that never expressed a preference still has to answer, and
    /// the answer is the documented default: dark, which is what the shell is
    /// drawn for (`crates/viewport/src/state.rs` starts `dark_mode` on that).
    ///
    /// Not 0. The specification numbers 0 as "no preference", and a client
    /// handed it falls back to its own palette — a light one, in practice —
    /// while the desktop in front of it is dark. The default is a decision,
    /// not an absence.
    #[test]
    fn an_unset_preference_is_the_documented_default() {
        let unset = Settings::default();
        assert_eq!(unset.color_scheme, PREFER_DARK);
        assert_ne!(unset.color_scheme, 0, "0 is `no preference`, not a default");

        // Both spellings, because the default is answered to both toolkits.
        assert_eq!(
            u32::try_from(&appearance_settings(&unset)["color-scheme"]).unwrap(),
            1
        );
        assert_eq!(
            String::try_from(gnome_settings(&unset)["color-scheme"].clone()).unwrap(),
            "prefer-dark"
        );

        // And the compositor's own half starts out agreeing with the portal's,
        // before any config file or chord has said anything.
        assert!(Appearance::default().is_dark());
    }

    /// Asking again for the scheme already being served is a no-op: nothing
    /// moves and nothing is announced.
    ///
    /// A panel switch is drawn from the state it last heard, and a
    /// `config.dark_mode` names the state rather than flipping it, so the same
    /// request arrives twice routinely. Each signal wakes every client on the
    /// bus to re-read a value that did not change.
    #[test]
    fn asking_again_for_the_same_scheme_announces_nothing() {
        let mut already_dark = dark();
        assert!(switch_scheme(&mut already_dark, true).is_empty());
        assert_eq!(already_dark.color_scheme, PREFER_DARK);

        let mut already_light = light();
        assert!(switch_scheme(&mut already_light, false).is_empty());
        assert_eq!(already_light.color_scheme, PREFER_LIGHT);
    }

    /// A real change is announced once per key, in both namespaces, carrying
    /// the new value — and one signal per key means no key is announced twice,
    /// which a client re-reading on each would see as a value flickering.
    #[test]
    fn a_change_announces_each_key_exactly_once() {
        for (start, dark_to, scheme) in
            [(light(), true, PREFER_DARK), (dark(), false, PREFER_LIGHT)]
        {
            let mut settings = start;
            let announced = switch_scheme(&mut settings, dark_to);
            assert_eq!(
                settings.color_scheme, scheme,
                "the state did not move first"
            );

            let mut named: Vec<(&str, &str)> = announced
                .iter()
                .map(|(namespace, key, _)| (*namespace, *key))
                .collect();
            let sent = named.len();
            named.sort_unstable();
            named.dedup();
            assert_eq!(named.len(), sent, "a key was announced twice: {named:?}");
            let mut expected = vec![
                (APPEARANCE, "color-scheme"),
                (GNOME, "color-scheme"),
                (GNOME, "gtk-theme"),
            ];
            expected.sort_unstable();
            assert_eq!(
                named, expected,
                "a namespace reading the other is left behind"
            );

            // What went out is the new value, and the next read agrees with it.
            let mut saw_portal = false;
            for (namespace, key, value) in announced {
                let answered =
                    lookup(&settings, namespace, key).expect("an announced key is readable");
                if namespace == APPEARANCE && key == "color-scheme" {
                    saw_portal = true;
                    assert_eq!(u32::try_from(&answered).unwrap(), scheme);
                }
                assert_eq!(value, Variant::from(answered), "{namespace}/{key}");
            }
            assert!(saw_portal, "the integer clients read was not announced");
        }
    }

    /// The two namespaces are one answer in two spellings: the integer and the
    /// string, and the theme name GTK3 actually applies.
    ///
    /// GTK3 never looks at `color-scheme`; it applies `gtk-theme`. So a
    /// fallback that says `prefer-dark` while handing over `Adwaita` leaves a
    /// light window on a dark desktop, and vice versa — the one shape of this
    /// bug that a client cannot notice for itself.
    #[test]
    fn the_gnome_fallback_agrees_with_the_portal_namespace() {
        for (scheme, word, theme) in [
            (PREFER_DARK, "prefer-dark", "Adwaita-dark"),
            (PREFER_LIGHT, "prefer-light", "Adwaita"),
        ] {
            let settings = Settings {
                color_scheme: scheme,
                ..dark()
            };
            let portal = u32::try_from(
                &lookup(&settings, APPEARANCE, "color-scheme").expect("the portal answers"),
            )
            .unwrap();
            assert_eq!(portal, scheme);

            let gnome = String::try_from(
                lookup(&settings, GNOME, "color-scheme")
                    .expect("the fallback answers the same key")
                    .clone(),
            )
            .unwrap();
            assert_eq!(gnome, word, "the fallback contradicts the integer {portal}");

            let gtk = String::try_from(
                lookup(&settings, GNOME, "gtk-theme")
                    .expect("GTK3 reads the theme name")
                    .clone(),
            )
            .unwrap();
            assert_eq!(gtk, theme);
            assert_eq!(
                gtk.contains("dark"),
                portal == PREFER_DARK,
                "the theme GTK3 applies disagrees with the scheme"
            );
        }
    }

    /// `ReadAll` and `ReadOne` are the same answers. A client takes a snapshot
    /// at startup and re-reads a single key on a signal; if the two paths
    /// disagree it switches to a value its own snapshot contradicts.
    #[test]
    fn read_all_answers_what_a_single_read_answers() {
        for settings in [dark(), light()] {
            for (namespace, keys) in read_all(&settings) {
                assert!(!keys.is_empty(), "{namespace} answers nothing");
                for (key, value) in keys {
                    let single = lookup(&settings, &namespace, &key).unwrap_or_else(|| {
                        panic!("{namespace}/{key} is in ReadAll but not in ReadOne")
                    });
                    assert_eq!(value, single, "{namespace}/{key} differs between reads");
                }
            }
        }
    }

    /// A session with no bus still switches. The answer is kept even when
    /// there is nobody on the bus to announce it to, so a client that starts
    /// afterwards reads the state the switch left behind rather than the one
    /// the compositor started with.
    #[test]
    fn a_switch_on_a_session_with_no_bus_still_moves_the_state() {
        let mut appearance = Appearance::default();
        assert!(
            appearance.connection.is_none(),
            "this test is the no-bus path"
        );
        assert!(appearance.is_dark());

        appearance.set_dark(false);
        assert!(!appearance.is_dark());
        let answered = appearance_settings(&appearance.settings.lock().unwrap());
        assert_eq!(
            u32::try_from(&answered["color-scheme"]).unwrap(),
            PREFER_LIGHT
        );

        // Pressing the same switch again is still a no-op on that path.
        appearance.set_dark(false);
        assert!(!appearance.is_dark());
    }

    /// A header for a call to this interface, from `sender` if one is named.
    /// Mirrors `screenshot.rs`'s helper so the tests say who is calling
    /// without a bus.
    fn header(sender: Option<&str>) -> zbus::message::Header<'static> {
        let mut builder = zbus::Message::method_call("/org/freedesktop/portal/desktop", "ReadAll");
        if let Some(sender) = sender {
            builder = builder.sender(sender);
        }
        let message = builder.build(&()).expect("a message to hang a header off");
        Box::leak(Box::new(message)).header()
    }

    fn portal(frontend: Option<&str>) -> Portal {
        let sessions: crate::screencast::portal::Sessions = Default::default();
        if let Some(frontend) = frontend {
            sessions
                .lock()
                .expect("the frontend table is not poisoned")
                .frontend_is(frontend);
        }
        Portal {
            settings: Arc::new(Mutex::new(dark())),
            sessions,
        }
    }

    /// Only the portal frontend may call the Settings implementation. The
    /// session bus is reachable by every process in the session, and every
    /// other `impl.portal` interface already refuses a non-frontend caller;
    /// without the check any peer could read the desktop's settings straight
    /// from the backend. Mirrors `screenshot.rs`'s refusal test.
    #[test]
    fn settings_calls_are_refused_unless_they_come_from_the_frontend() {
        for frontend in [Some(":1.42"), None] {
            for sender in [Some(":1.9"), None] {
                if frontend == sender {
                    continue;
                }
                let portal = portal(frontend);
                assert!(
                    matches!(
                        portal.read_all(Vec::new(), header(sender)),
                        Err(zbus::fdo::Error::AccessDenied(_))
                    ),
                    "ReadAll from {sender:?} with the frontend at {frontend:?} must be refused"
                );
                assert!(
                    matches!(
                        portal.read(APPEARANCE, "color-scheme", header(sender)),
                        Err(zbus::fdo::Error::AccessDenied(_))
                    ),
                    "Read from {sender:?} with the frontend at {frontend:?} must be refused"
                );
            }
        }

        // The frontend itself is served both ways.
        let portal = portal(Some(":1.42"));
        let all = portal
            .read_all(Vec::new(), header(Some(":1.42")))
            .expect("the frontend's ReadAll");
        assert!(all.contains_key(APPEARANCE));
        assert!(all.contains_key(GNOME));
        let scheme = portal
            .read(APPEARANCE, "color-scheme", header(Some(":1.42")))
            .expect("the frontend's Read");
        assert_eq!(u32::try_from(&scheme).unwrap(), PREFER_DARK);
    }
}
