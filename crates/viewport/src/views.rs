// SPDX-License-Identifier: GPL-3.0-or-later
//
// The window registry. Ports the toplevel bookkeeping in src/xdg_shell.c and
// src/view.c.
//
// This is the source of truth for what windows exist, deliberately separate
// from Smithay's `Space`. A window lives here from the moment the client
// creates it, but it is only mapped into the Space once the shell has sent a
// `view.layout` for it — because in Viewport the compositor has no layout
// policy at all, and a window with no shell-assigned rectangle has nowhere it
// could legitimately be drawn.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::Hash;

use smithay::desktop::Window;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource as _;
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::xdg::{SurfaceCachedState, XdgToplevelSurfaceData};

use viewport_ipc::event::ViewAdded;
use viewport_ipc::Box;

/// Kernel process identity. `pid` alone is not identity because Linux reuses
/// it; `/proc/<pid>/stat`'s start time distinguishes incarnations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessIdentity {
    pid: u32,
    start_time: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcessStat {
    parent: u32,
    start_time: u64,
}

fn parse_process_stat(text: &str) -> Option<ProcessStat> {
    // comm is parenthesised and may itself contain spaces or ')'. Split after
    // the final ')' rather than treating the record as whitespace fields.
    let rest = text.rsplit_once(") ")?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    Some(ProcessStat {
        // `rest` starts at field 3 (state): ppid is its second field and
        // starttime (field 22) is its twentieth.
        parent: fields.get(1)?.parse().ok()?,
        start_time: fields.get(19)?.parse().ok()?,
    })
}

fn process_stat(pid: u32) -> Option<ProcessStat> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_process_stat(&text)
}

impl ProcessIdentity {
    pub fn for_pid(pid: u32) -> Option<Self> {
        let stat = process_stat(pid)?;
        Some(Self {
            pid,
            start_time: stat.start_time,
        })
    }

    /// The kernel-reported process id. `None` for an X11 window: there is no
    /// Wayland peer credential to read, and `_NET_WM_PID` is the client's own
    /// claim (the Xwayland server's pid is not the application's).
    pub fn pid(self) -> u32 {
        self.pid
    }
}

/// The id of no window. `view.focused` carries this when focus leaves every
/// client (`src/input.c:163`), so real ids start at 1.
pub const NO_VIEW: u32 = 0;

/// The rectangle a client was last configured with: size and position.
///
/// The size is in front, in numbered fields rather than named ones, because
/// one reader predates the position: `trace_size_mismatch` compares a painted
/// `(w, h)` against this and prints `.0`×`.1`, and it should — a window that
/// moved without resizing painted exactly what it was asked for. That is what
/// the `PartialEq<(i32, i32)>` below says in types.
///
/// The position is here for X. An X client is configured with its whole
/// rectangle, position included, while a toplevel is moved without ever being
/// told; the record has to carry the position for the one and be readable as
/// the size alone for the other, so one field serves both gates in
/// `view_layout` without the toplevel path paying for a move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Configured(pub i32, pub i32, pub i32, pub i32);

impl Configured {
    /// The width and height alone: a move is not a resize, and everything
    /// that predates the position asks only this.
    pub fn size(self) -> (i32, i32) {
        (self.0, self.1)
    }
}

/// A painted size equal to a whole rectangle when the size is equal: where
/// this is compared, a window that moved without resizing painted exactly
/// what it was asked for.
impl PartialEq<Configured> for (i32, i32) {
    fn eq(&self, other: &Configured) -> bool {
        *self == other.size()
    }
}

pub struct View {
    pub id: u32,
    pub window: Window,
    /// Verified native-client process identity, when Linux exposes it.
    pub process: Option<ProcessIdentity>,

    /// The client has mapped it: it committed a buffer and is ready to be
    /// shown. Until then the shell is not told about it at all.
    pub mapped: bool,

    /// The icon name the client set through `xdg-toplevel-icon`, if it set
    /// one. The shell looks it up in the theme; nothing here draws it.
    pub icon: Option<String>,

    /// The shell has given it a rectangle, so it is in the `Space`. A window
    /// can be mapped without being placed — that is the whole window between
    /// `view.added` going out and `view.layout` coming back.
    pub placed: bool,

    /// When that rectangle was last placed, and when a submitted frame last
    /// carried this window.
    ///
    /// The pair is the whole of [`crate::state::ViewportState::settle_undrawn_views`]:
    /// a placed window whose `drawn_at` is behind `placed_at` is one the
    /// compositor owes a frame and has not paid. That failure is otherwise
    /// completely silent — the shell has drawn the page and its window frame,
    /// the placement watchdog has stood down because the window *was* placed,
    /// and the hole shows the desktop through it until something unrelated
    /// forces a redraw. Reported as a new window that stays missing until
    /// Mod4 animates the bar in.
    pub placed_at: Option<std::time::Instant>,
    pub drawn_at: Option<std::time::Instant>,
    /// Redraws the watchdog has asked for since `placed_at`, so a window that
    /// cannot be drawn is reported once and then left alone rather than
    /// retried for ever.
    pub redraw_asks: u8,

    /// Whether the shell has already been told that this window's crop does
    /// not meet it.
    ///
    /// The warning is per window rather than per message because the shell
    /// sends `view.layout` on every animation frame: a crop that disagrees
    /// with the rectangle would otherwise fill the log at the refresh rate
    /// while the window is being dragged, which is the one time somebody is
    /// trying to read it.
    pub clip_mismatch_warned: bool,

    /// When this window was first seen drawn at zero opacity while it was
    /// visible and placed.
    ///
    /// The shell fades a new window in by sending `view.opacity 0` and raising
    /// it a frame at a time. If that raise never comes the window is drawn as
    /// a hole with its frame around it — the desktop showing through a window
    /// that is otherwise there. A fade that has not finished after a beat is
    /// therefore a fade that failed, and `settle_see_through_views` pays it
    /// out rather than leaving the window empty.
    pub zero_opacity_at: Option<std::time::Instant>,

    /// The last geometry the shell asked for. Absent fields in the next
    /// `view.layout` resolve against this (`src/ipc.c:833`).
    pub box_: Box,

    /// The fullscreen state last seen in a configure the client acknowledged.
    ///
    /// Remembered only so that a change can be noticed: an ack arrives with a
    /// commit rather than with a request, and [`Self::is_fullscreen`] is read
    /// by auto-HDR on the loop turn, which has to be told to look again. See
    /// `ViewportState::notice_fullscreen_commit`.
    pub acked_fullscreen: bool,

    pub visible: bool,
    /// Compositor-owned minimize state. The shell decides how omission looks,
    /// while protocol clients and Xwayland all observe this one value.
    pub minimized: bool,
    /// Whether capture paths may include this window. Window rules can turn it
    /// off after the view is announced; ordinary windows remain capturable.
    ///
    /// Re-derived conservatively when the window's identity changes, but only
    /// until the policy is resolved — see [`Self::capture_resolved`].
    pub capture_allowed: bool,
    /// Whether an explicit `view.capture` has resolved this window's policy:
    /// the shell's rule answer, or a `viewport msg -t view.capture`.
    ///
    /// Until it is set, every identity change re-derives `capture_allowed`
    /// conservatively — the fail-closed answer the compositor gives while the
    /// shell is starting or has not spoken for this window. Once it is set,
    /// that answer stands: a title that happens to match a `capture: false`
    /// rule must not silently undo a permission somebody granted, and the
    /// shell sends a new `view.capture` when the rules really change. Without
    /// this, `viewport msg -t view.capture --capture true` was reverted to
    /// false the next time the client changed its title, which Chromium does
    /// constantly.
    pub capture_resolved: bool,
    /// Stable renderer identity for the black rectangle substituted into a
    /// capture when `capture_allowed` is false.
    pub capture_redaction_id: smithay::backend::renderer::element::Id,
    pub scale: f64,
    pub clip: Option<Box>,
    /// Whether the last `view.layout` was applied while the overview was up.
    ///
    /// The overview draws every visible window as a scaled thumbnail, clipped
    /// to its cell and without its lifted frame. Leaving the overview has to
    /// undo that for the views it actually laid out; a window that was hidden
    /// through the overview (minimized, another tab, a scratchpad) kept its
    /// ordinary clip, frame and scale and must not have them stripped. Set by
    /// `view_layout`, consumed by `ShellOverview { active: false }`.
    pub overview_scaled: bool,
    /// What the client calls this window, from xdg-toplevel-tag.
    ///
    /// An application's own name for one of its windows — a scratchpad, a
    /// picture-in-picture — which survives a restart and is what a session
    /// restoring a layout would match on. Nothing does yet; it is kept because
    /// the client is entitled to be remembered by it.
    pub tag: Option<String>,
    /// The `wp_content_type_v1` value last announced to the shell, so a commit
    /// that did not change it costs nothing. See [`Self::content_type`] — this
    /// is the same answer, kept for the frame path, which asks once per output
    /// per frame and must not walk the tree to do it.
    pub content: String,
    /// The frame the shell drew, when it has to be drawn above the windows
    /// underneath this one — see `ViewLayout::frame`.
    pub frame: Option<Box>,
    /// Element ids for that frame, one per side, stable for the life of the
    /// view: the damage tracker keys on the id, and one that changed every
    /// frame would redraw the whole output for a border.
    ///
    /// Four, because what is drawn is the border and not the window. The
    /// middle of a frame is the desktop's own background in the shell's buffer
    /// — `.viewport` has no background, but the wallpaper behind it does — so
    /// drawing the whole rectangle paints the desktop over the client, which is
    /// a floating window that has become a solid block of wallpaper.
    pub overlay_ids: [smithay::backend::renderer::element::Id; 4],
    /// The element id for the corners of the same frame, on the same terms.
    ///
    /// One rather than four, because the four wedges are drawn as one element
    /// in several bands — the same shape a rounded window is drawn as, and for
    /// the same reason: one element the damage tracker can follow rather than
    /// a handful of slivers that come and go.
    ///
    /// Separate from the sides because it is drawn at a different depth: a
    /// side sits outside the client and goes in front of it, and the corners
    /// sit *inside* the client's own rectangle — the part of the hole the
    /// border's curve crosses — so they go behind it.
    pub corner_id: smithay::backend::renderer::element::Id,

    /// The shell is floating this window rather than tiling it, as its last
    /// `view.layout` said. Stacking reads it: a floating window belongs over
    /// the tiled ones whatever has focus, because it is a dialog or a palette
    /// that was put in front of them on purpose.
    pub floating: bool,

    /// The shell drew this window's frame with square corners, as its last
    /// `view.layout` said — smart radius, on the one window a workspace holds.
    /// The client is then not cropped to a corner, because there is none.
    pub square: bool,

    /// Driven a frame at a time by a tween in the shell, which cannot fade a
    /// window with CSS: the frame is DOM, the contents are a surface the
    /// compositor draws.
    pub opacity: f32,
    /// Stable multiplier resolved from the current first-matching window rule.
    /// Separate from `opacity`, which layout and fade tweens overwrite.
    pub rule_opacity: f32,

    /// The current first-matching rule asks for tearing, Hyprland's `tearing`
    /// effect. Consulted by `output_wants_tearing` alongside the client's own
    /// `wp-tearing-control-v1` request.
    pub rule_tearing: bool,
    /// The current first-matching rule asks for blur behind this window,
    /// Hyprland's `blur` effect: the same framebuffer effect a client gets
    /// from `ext-background-effect-v1`, forced onto a window that never
    /// asked for it. Read by `render_frame` and carried per window like
    /// `rule_opacity`, because only the compositor can draw it.
    pub rule_blur: bool,
    /// The current first-matching rule keeps the session awake, Hyprland's
    /// `idle_inhibit` effect. Consulted by `refresh_idle_inhibit` alongside the
    /// protocol and bus inhibitors.
    pub rule_idle_inhibit: bool,
    /// The current first-matching rule confines the pointer to this window
    /// while it is focused, Hyprland's `confine_pointer` effect. Read by
    /// `pointer_constraint`, which holds the cursor inside the window's box
    /// without the client having asked for a constraint of its own.
    pub rule_confine_pointer: bool,

    /// Whether a matching rule asks for server decorations on this window,
    /// Hyprland's `decorate` effect. `None` is the global policy; `Some`
    /// overrides it for this window either way.
    pub rule_decorate: Option<bool>,

    /// The last surface size that did not match the rectangle it was given,
    /// so the mismatch is said once rather than per frame.
    pub last_mismatch: Option<(i32, i32)>,

    /// This window's entry in the foreign toplevel list, so anything outside
    /// the compositor can see it. Absent until the window is announced: a
    /// window with no title and no app id is not worth listing.
    pub foreign: Option<smithay::wayland::foreign_toplevel_list::ForeignToplevelHandle>,

    /// The rectangle the last `view.layout` resolved for this window: the
    /// client's size, clamped, and where the shell put it.
    ///
    /// Kept so a move does not cost a resize. Every configure is a round
    /// trip, and the shell resends the whole rectangle on every frame of an
    /// animation — a window sliding across the screen changes position sixty
    /// times a second and its size not at all (`src/xdg_shell.c:877`). A
    /// toplevel is configured when the size half changes; an X client, which
    /// is told its whole rectangle, when the rectangle does — and then only
    /// when it does not already hold it. See the two gates in `view_layout`.
    pub configured: Option<Configured>,
    /// Coalesced X11 configure rectangle waiting for the end of an IPC batch.
    pub pending_x11_configure: Option<smithay::utils::Rectangle<i32, smithay::utils::Logical>>,
}

impl View {
    /// The `view.added` payload for this window.
    ///
    /// `replay` distinguishes a window that just appeared from one being
    /// re-announced in answer to `view.query`, which is how a reloading shell
    /// rebuilds its tree without the windows looking new.
    ///
    /// No trusted-only fields: a live announcement has no placed rectangle
    /// yet and is broadcast to every listener. See [`Self::added_with`].
    pub fn added(
        &self,
        output: String,
        replay: bool,
        parent: Option<u32>,
        ancestors: Vec<u32>,
    ) -> ViewAdded {
        self.added_with(output, replay, parent, ancestors, false)
    }

    /// The same payload, optionally carrying the fields only a trusted
    /// `view.query` reply may expose: `rect` (the last `view.layout` resolved
    /// rectangle, in layout pixels) and `pid` (the kernel-reported Wayland
    /// client process).
    ///
    /// `detailed` is decided by the reply path from the control-socket trust
    /// classification; with it false the bytes are exactly what they were
    /// before those fields existed.
    pub fn added_with(
        &self,
        output: String,
        replay: bool,
        parent: Option<u32>,
        ancestors: Vec<u32>,
        detailed: bool,
    ) -> ViewAdded {
        let (min_width, min_height) = self.min_size();
        let (width, height) = self.natural_size();
        ViewAdded {
            id: self.id,
            title: self.title(),
            app_id: self.app_id(),
            tag: self.tag.clone(),
            output,
            min_width,
            min_height,
            replay,
            xwayland: self.window.x11_surface().is_some(),
            content: self.content_type().to_owned(),
            floating: self.wants_floating(),
            minimized: self.minimized,
            parent,
            ancestors,
            width,
            height,
            rect: (detailed && self.placed).then_some(self.box_),
            pid: if detailed {
                self.process.map(ProcessIdentity::pid)
            } else {
                None
            },
        }
    }

    /// The surface this window paints into.
    ///
    /// An X11 window has no xdg toplevel — its surface arrives later, when
    /// Xwayland associates the X11 window with a wl_surface — so reading only
    /// the toplevel means an X11 window is never found by surface. Everything
    /// that announces a window to the shell starts with that lookup, so Steam
    /// and every other X11 client mapped, painted, and were never placed:
    /// present in the window list, invisible on screen.
    pub fn surface(&self) -> Option<WlSurface> {
        if let Some(toplevel) = self.window.toplevel() {
            return Some(toplevel.wl_surface().clone());
        }
        self.window.x11_surface().and_then(|x11| x11.wl_surface())
    }

    /// What the client says it is showing, from `wp_content_type_v1`.
    ///
    /// `"game"`, `"video"`, `"photo"` or `"none"`, as the protocol spells
    /// them. Game wins over the rest, then video, then photo: a tree can carry
    /// more than one declaration and the most demanding one is the one the
    /// answer is for. The whole surface tree is walked because the type is set
    /// on the surface that paints, which is not always the toplevel.
    ///
    /// The walk belongs to a commit, not to a frame: `notify_content_change`
    /// calls this once for the commit that could change the answer and keeps it
    /// in [`Self::content`], which is what the per-frame readers use.
    pub fn content_type(&self) -> &'static str {
        use smithay::reexports::wayland_protocols::wp::content_type::v1::server::wp_content_type_v1::Type;
        use smithay::wayland::compositor::{with_surface_tree_downward, TraversalAction};
        use smithay::wayland::content_type::ContentTypeSurfaceCachedState;

        let Some(surface) = self.surface() else {
            return "none";
        };
        // Game wins over the rest, then video, then photo: a tree can carry
        // more than one declaration and the most demanding one is the one the
        // answer is for.
        let mut found = Type::None;
        with_surface_tree_downward(
            &surface,
            (),
            |_, _, _| TraversalAction::DoChildren(()),
            |_, states, _| {
                let mut state = states.cached_state.get::<ContentTypeSurfaceCachedState>();
                match state.current().content_type() {
                    Type::Game => found = Type::Game,
                    Type::Video if found != Type::Game => found = Type::Video,
                    Type::Photo if found == Type::None => found = Type::Photo,
                    _ => {}
                }
            },
            |_, _, _| true,
        );
        match found {
            Type::Game => "game",
            Type::Video => "video",
            Type::Photo => "photo",
            _ => "none",
        }
    }

    /// The identity of that surface, without handing out the surface itself.
    ///
    /// `surface()` clones — a toplevel only lends its `WlSurface` out by
    /// reference — and a lookup that asked every window in turn cloned one per
    /// candidate for an answer it threw away. This is what the index keys on,
    /// and it is read from the window every time rather than remembered on the
    /// view: an X11 window has no surface until Xwayland associates one, so a
    /// remembered id would be `None` for exactly as long as it took a window to
    /// appear and wrong forever after.
    pub fn surface_id(&self) -> Option<ObjectId> {
        if let Some(toplevel) = self.window.toplevel() {
            return Some(toplevel.wl_surface().id());
        }
        self.window
            .x11_surface()
            .and_then(|x11| x11.wl_surface())
            .map(|surface| surface.id())
    }

    pub fn title(&self) -> String {
        // An X11 window keeps its name in a property rather than in the xdg
        // role attributes, so a window with no title in the dock is what
        // reading only the latter gives.
        if let Some(x11) = self.window.x11_surface() {
            return x11.title();
        }
        // Two layers of Option: the surface may have no role attributes, and
        // the client may not have set a title.
        self.role_attribute(|attrs| attrs.title.clone())
            .flatten()
            .unwrap_or_default()
    }

    pub fn app_id(&self) -> String {
        // WM_CLASS is the X11 equivalent, and it is what a window rule and an
        // icon lookup both key on.
        if let Some(x11) = self.window.x11_surface() {
            return x11.class();
        }
        self.role_attribute(|attrs| attrs.app_id.clone())
            .flatten()
            .unwrap_or_default()
    }

    /// The client's minimum size, so the shell can refuse to shrink a window
    /// past what it accepts. Zero on an axis means unconstrained.
    ///
    /// The minimum half of [`Self::size_bounds`], and for the same reason it
    /// has to know both protocols: a shell told zero for a window that has a
    /// minimum will shrink it to nothing, and an X11 client with a
    /// `WM_NORMAL_HINTS` minimum was told exactly that.
    pub fn min_size(&self) -> (i32, i32) {
        self.size_bounds().0
    }

    /// What a floating window should open at.
    pub fn natural_size(&self) -> (i32, i32) {
        let size = self.window.geometry().size;
        (size.w, size.h)
    }

    /// Whether this window wants to open fullscreen.
    ///
    /// Asked at the moment a window is announced, because that is the first
    /// point the shell can act on the answer. Both spellings are read here
    /// rather than remembered from a request: an X11 client sets a property and
    /// never calls into the compositor at all, so there is no request to have
    /// remembered.
    pub fn wants_fullscreen(&self) -> bool {
        if let Some(toplevel) = self.window.toplevel() {
            use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State;
            // The pending state, which is what the compositor has decided and
            // configured for. The current state is only what the client has
            // acknowledged, and at announce time it usually has not yet.
            return toplevel
                .with_pending_state(|pending| pending.states.contains(State::Fullscreen));
        }
        if let Some(x11) = self.window.x11_surface() {
            return x11.is_fullscreen();
        }
        false
    }

    /// Whether this window is fullscreen as the client has acknowledged it.
    ///
    /// [`Self::wants_fullscreen`] is the answer to "may this window be
    /// fullscreen": it reads the pending state, which is right at the moment a
    /// window is announced, when the client has acknowledged nothing yet and
    /// waiting for it would open the window in a frame. It is the wrong answer
    /// to "is this window fullscreen on the screen": the bit is set from the
    /// moment a client asks — while the window is still the size it was, on
    /// the output it was on — and it stays set until a configure taking it
    /// away is acknowledged, when the window may already have left.
    ///
    /// Anything that acts on what is being drawn reads this one. The state
    /// that is being drawn in is the one in the last configure the client
    /// acknowledged: not a decision, and not a request.
    pub fn is_fullscreen(&self) -> bool {
        if let Some(toplevel) = self.window.toplevel() {
            use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State;
            // `None` until the first ack: a client that has acknowledged no
            // configure has never been fullscreen either.
            return toplevel.with_committed_state(|acked| {
                acked.is_some_and(|state| state.states.contains(State::Fullscreen))
            });
        }
        if let Some(x11) = self.window.x11_surface() {
            // An X11 window has no configure to acknowledge. The property is
            // the state both sides work from, and it is what the window is
            // drawing at — so it is already the real one.
            return x11.is_fullscreen();
        }
        false
    }

    pub fn wants_maximized(&self) -> bool {
        if let Some(toplevel) = self.window.toplevel() {
            use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State;
            return toplevel
                .with_pending_state(|pending| pending.states.contains(State::Maximized));
        }
        if let Some(x11) = self.window.x11_surface() {
            return x11.is_maximized();
        }
        false
    }

    /// Whether this window would rather float than be tiled.
    ///
    /// The compositor can see these signals and the shell cannot, which is why
    /// the answer is sent with the window rather than worked out there. A
    /// window rule in the config still overrides it: this is what the
    /// application asked for, not what the user settled on.
    pub fn wants_floating(&self) -> bool {
        // An X11 window says so outright, in the type it advertises. Reading
        // it is what the C build does, and without it every GIMP tool palette
        // and every splash screen is tiled into the layout as though it were a
        // main window.
        if let Some(x11) = self.window.x11_surface() {
            use smithay::xwayland::xwm::WmWindowType;
            if let Some(kind) = x11.window_type() {
                if matches!(
                    kind,
                    WmWindowType::Dialog
                        | WmWindowType::Utility
                        | WmWindowType::Toolbar
                        | WmWindowType::Splash
                        | WmWindowType::Menu
                        | WmWindowType::DropdownMenu
                        | WmWindowType::PopupMenu
                        | WmWindowType::Notification
                        | WmWindowType::Tooltip
                        | WmWindowType::Combo
                        | WmWindowType::Dnd
                ) {
                    return true;
                }
            }
            // A window opened on behalf of another one — the X11 spelling of a
            // parent, and what a dialog with no type set still has.
            if x11.is_transient_for().is_some() {
                return true;
            }
            // Never placed by the compositor at all, in the protocol's own
            // terms: tooltips and menus that position themselves.
            if x11.is_override_redirect() {
                return true;
            }
        } else if let Some(toplevel) = self.window.toplevel() {
            // A parent toplevel means a dialog.
            if toplevel.parent().is_some() {
                return true;
            }

            // xdg-dialog-v1, and only its modal reading. The dialog object is
            // not the declaration it reads as: GTK's GDK takes one for every
            // toplevel it commits and only toggles `modal` on it
            // (`maybe_set_xdg_dialog_modal`, gdktoplevel-wayland.c), so the
            // bare "this is a dialog" hint lands on every GTK window and says
            // nothing — ghostty, the terminal, was floated by it. What the
            // modal reading still says, and what nothing else here says, is
            // that the window came up to be dealt with and go away; a
            // non-modal dialog that is one still has its parent, checked just
            // above.
            use smithay::wayland::shell::xdg::dialog::ToplevelDialogHint;
            if self
                .role_attribute(|attrs| attrs.dialog_hint)
                .is_some_and(|hint| matches!(hint, ToplevelDialogHint::Modal))
            {
                return true;
            }
        }

        // A window that cannot be resized. Tiling it means either breaking the
        // layout or asking a client to do something it has said it will not,
        // and what a client means by a fixed size is almost always a dialog:
        // an about box, a preferences panel, a password prompt.
        //
        // This is the *only* signal some of them give. Steam's updater is the
        // one that made that concrete: SDL gives it `WM_CLASS`, a title and
        // `WM_NORMAL_HINTS`, and an `_NET_WM_WINDOW_TYPE` of `NORMAL` — the
        // type that means "an ordinary window", which says nothing about being
        // a dialog — and no `WM_TRANSIENT_FOR` at all, so type, transient and
        // override-redirect all leave the one size it will accept as the whole
        // of what it is asking for. It used to be tiled, because this check sat
        // below an xdg-only early return and an X11 window never reached it,
        // and because the bounds it read were xdg-only even when it did.
        let (min, max) = self.size_bounds();
        if min.0 > 0 && min.1 > 0 && min == max {
            return true;
        }

        false
    }

    /// What the client will accept, as (minimum, maximum). Zero for "no
    /// opinion", which is what the protocol uses.
    ///
    /// Two stores, because the two protocols keep this in different places. An
    /// xdg-toplevel writes it into the surface's cached state, which is where
    /// `set_min_size`/`set_max_size` land; an X11 client sets `WM_NORMAL_HINTS`
    /// and Xwayland keeps the parsed hints on the window. Reading only the
    /// cached state answered "no opinion" for *every* X11 window — so a
    /// fixed-size dialog was asked to resize, refused, and sat at its natural
    /// size inside a tile built for something else.
    fn size_bounds(&self) -> ((i32, i32), (i32, i32)) {
        // An X11 window's hints, already converted out of server pixels by the
        // window manager, so the arithmetic that follows is in the same logical
        // space as the shell's rectangles.
        if let Some(x11) = self.window.x11_surface() {
            let min = x11
                .min_size()
                .map(|size| (size.w, size.h))
                .unwrap_or((0, 0));
            let max = x11
                .max_size()
                .map(|size| (size.w, size.h))
                .unwrap_or((0, 0));
            return (min, max);
        }

        let Some(surface) = self.surface() else {
            return ((0, 0), (0, 0));
        };
        with_states(&surface, |states| {
            let mut guard = states.cached_state.get::<SurfaceCachedState>();
            let current = guard.current();
            (
                (current.min_size.w, current.min_size.h),
                (current.max_size.w, current.max_size.h),
            )
        })
    }

    fn role_attribute<F, T>(&self, f: F) -> Option<T>
    where
        F: FnOnce(&smithay::wayland::shell::xdg::XdgToplevelSurfaceRoleAttributes) -> T,
    {
        let surface = self.surface()?;
        with_states(&surface, |states| {
            let data = states.data_map.get::<XdgToplevelSurfaceData>()?;
            let guard = data.lock().ok()?;
            Some(f(&guard))
        })
    }

    /// Ask the client to close this window, handling both XDG toplevels and
    /// XWayland surfaces uniformly.
    pub fn request_close(&self) {
        if let Some(toplevel) = self.window.toplevel() {
            toplevel.send_close();
        } else if let Some(x11) = self.window.x11_surface() {
            if let Err(e) = x11.close() {
                tracing::warn!("could not close X11 view {}: {e}", self.id);
            }
        }
    }

    /// Clear live mapping/placement state after an XDG toplevel unmaps via a
    /// null-buffer commit, keeping its slot and root `Window` intact so a
    /// later buffer commit re-maps cleanly.
    pub fn reset_for_unmap(&mut self) {
        self.mapped = false;
        self.icon = None;
        self.placed = false;
        self.placed_at = None;
        self.drawn_at = None;
        self.redraw_asks = 0;
        self.clip_mismatch_warned = false;
        self.zero_opacity_at = None;
        self.box_ = Box::new(0, 0, 0, 0);
        // The role's acked state goes with the role, which Smithay resets on
        // the same commit: nothing is acknowledged any more, and the next
        // commit re-records whatever the fresh configure says.
        self.acked_fullscreen = false;
        self.visible = true;
        self.minimized = false;
        // Fail closed across a null-buffer unmap/remap. An explicit capture
        // policy survives: a window revoked via `view.capture false` cannot
        // leak into captures on remap before the shell re-asserts its rule.
        // An unresolved window (no rule has answered yet — the shell is still
        // starting, or has not spoken for this window) also goes to false:
        // remap re-derives the answer from the rules (`mapped_with_buffer`
        // runs `initially_allows_capture` for an unresolved view), and until
        // that runs an allowed capture here would include the window before
        // the derivation has had its say — exactly the window a
        // `capture: false` rule may be about to name. The derivation restores
        // an allowed capture on remap for a window no rule denies, so this
        // window is only ever darker until its own remap, never permanently
        // denied.
        if !self.capture_resolved {
            self.capture_allowed = false;
        }
        self.scale = 1.0;
        self.clip = None;
        self.overview_scaled = false;
        self.content.clear();
        self.frame = None;
        self.floating = false;
        self.square = false;
        self.opacity = 1.0;
        self.rule_opacity = 1.0;
        self.rule_tearing = false;
        self.rule_blur = false;
        self.rule_idle_inhibit = false;
        self.rule_confine_pointer = false;
        self.rule_decorate = None;
        self.last_mismatch = None;
        self.foreign = None;
        self.configured = None;
        self.pending_x11_configure = None;
    }
}

/// Where a key was last found in a list, remembered so the next lookup does
/// not walk it.
///
/// A cache and not a directory, and the difference is the whole point. Every
/// answer it gives is checked against the list before it is returned — the
/// entry says *where to look first*, never *what is there* — so an entry that
/// has gone stale costs one comparison and a walk, and cannot produce a wrong
/// answer. Nothing outside has to remember to keep it up to date, which
/// matters because the thing being indexed changes behind everyone's back: an
/// X11 window has no `wl_surface` until Xwayland gives it one, and there is no
/// call into the compositor at the moment it does.
///
/// The alternative — an index maintained at every mutation — is one missed
/// update away from a window that is drawn, raised and focused and silently
/// ignores the pointer, because every hit test in the compositor starts with
/// this lookup.
struct Index<K> {
    /// Interior mutability because the lookup is on a `&self` path: a hit test
    /// runs twice per pointer motion and has no business asking for a mutable
    /// borrow of the window list to read from it.
    slots: RefCell<HashMap<K, usize>>,
}

impl<K> Default for Index<K> {
    fn default() -> Self {
        Self {
            slots: RefCell::new(HashMap::new()),
        }
    }
}

impl<K: Eq + Hash + Clone> Index<K> {
    /// The position of the item `key_of` reports `key` for, cached.
    fn find<T>(&self, items: &[T], key: &K, key_of: impl Fn(&T) -> Option<K>) -> Option<usize> {
        let mut slots = self.slots.borrow_mut();
        if let Some(&at) = slots.get(key) {
            // The check that makes staleness harmless. A key belongs to one
            // item at a time, so an item that still reports it *is* the item
            // asked for, whatever has happened to the list since.
            if items.get(at).and_then(&key_of).as_ref() == Some(key) {
                return Some(at);
            }
        }
        let at = items
            .iter()
            .position(|item| key_of(item).as_ref() == Some(key))?;
        slots.insert(key.clone(), at);
        Some(at)
    }

    /// Forget everything, because the positions have moved.
    fn clear(&self) {
        self.slots.borrow_mut().clear();
    }
}

#[derive(Default)]
pub struct Views {
    next_id: u32,
    views: Vec<View>,
    /// Surface to position in `views`. See `Index`.
    by_surface: Index<ObjectId>,
    /// Id to position in `views` — the second key into the same list.
    ///
    /// Two indexes rather than a map keyed both ways: both name a position in
    /// the one `Vec`, so they stay in step through the same rules — `insert`
    /// only appends, so no cached position moves, and `remove` clears both. A
    /// slot that goes stale anyway is harmless: `Index::find` rechecks the item
    /// at the cached position before believing it, so a stale slot can cost a
    /// walk, never a wrong answer.
    by_id: Index<u32>,
    /// The next process-monotonic snapshot sequence for `view.query`.
    next_snapshot_seq: u64,
    /// The most recent `view.query` snapshots, oldest first, for `since`
    /// diffs. Bounded: a sequence older than [`MAX_SNAPSHOTS`] is expired and
    /// its use falls back to a full snapshot.
    snapshots: Vec<SnapshotRecord>,
}

/// How many `view.query` snapshots stay available to `since` diffs. Small on
/// purpose: an MCP bridge polls the latest one, and anything older falls back
/// to a full snapshot rather than growing state without limit.
const MAX_SNAPSHOTS: usize = 32;

/// One snapshot kept so a later `view.query since=<seq>` can send only the
/// windows that changed. Keyed by the trust scope that produced it: a
/// sequence handed to one scope is not a diff base for the other.
#[derive(Clone)]
struct SnapshotRecord {
    seq: u64,
    trusted: bool,
    windows: HashMap<u32, ViewAdded>,
}

/// The windows a `view.query` snapshot must send, and the new sequence that
/// names it.
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotDelta {
    /// Sequence of the snapshot just taken; the caller stamps it on the
    /// terminator and a later query passes it back as `since`.
    pub seq: u64,
    /// True when `views` is the complete mapped set; false when it is only
    /// the windows added or changed since the requested sequence.
    pub full: bool,
    /// Windows to announce as `view.added`: every mapped window for a full
    /// snapshot, or only the added/changed ones for a diff.
    pub views: Vec<ViewAdded>,
    /// Windows to announce as `view.removed` for a diff (always empty for a
    /// full snapshot).
    pub removed: Vec<u32>,
}

impl Views {
    pub fn new() -> Self {
        // src/server.c:114. Starting at 1 keeps 0 free as the "nothing focused"
        // sentinel.
        Self {
            next_id: 1,
            views: Vec::new(),
            by_surface: Index::default(),
            by_id: Index::default(),
            next_snapshot_seq: 0,
            snapshots: Vec::new(),
        }
    }

    /// Take a snapshot of the current mapped window list and work out what
    /// changed against `since`.
    ///
    /// `current` is the full mapped window list built for this asker's trust
    /// scope (`trusted`); its order is kept in the reply. A `since` that names
    /// a snapshot this scope never produced — unknown, evicted, or issued to
    /// the other trust scope — falls back to a full snapshot (`full: true`).
    /// Every call advances the process-monotonic sequence and records the new
    /// snapshot under its scope, so the returned `seq` is always the next
    /// `since` base.
    pub fn snapshot(
        &mut self,
        trusted: bool,
        since: Option<u64>,
        current: Vec<ViewAdded>,
    ) -> SnapshotDelta {
        let previous = since.and_then(|seq| {
            self.snapshots
                .iter()
                .find(|record| record.seq == seq && record.trusted == trusted)
                .map(|record| record.windows.clone())
        });
        let (full, views, removed) = match previous {
            None => (true, current.clone(), Vec::new()),
            Some(old) => {
                let now: HashMap<u32, &ViewAdded> =
                    current.iter().map(|view| (view.id, view)).collect();
                let views: Vec<ViewAdded> = current
                    .iter()
                    .filter(|view| old.get(&view.id) != Some(*view))
                    .cloned()
                    .collect();
                let mut removed: Vec<u32> = old
                    .keys()
                    .filter(|id| !now.contains_key(id))
                    .copied()
                    .collect();
                removed.sort_unstable();
                (false, views, removed)
            }
        };
        self.next_snapshot_seq = self.next_snapshot_seq.saturating_add(1);
        if self.next_snapshot_seq == 0 {
            self.next_snapshot_seq = 1;
        }
        let seq = self.next_snapshot_seq;
        let windows = current
            .into_iter()
            .map(|view| (view.id, view))
            .collect::<HashMap<_, _>>();
        self.snapshots.push(SnapshotRecord {
            seq,
            trusted,
            windows,
        });
        if self.snapshots.len() > MAX_SNAPSHOTS {
            let excess = self.snapshots.len() - MAX_SNAPSHOTS;
            self.snapshots.drain(..excess);
        }
        SnapshotDelta {
            seq,
            full,
            views,
            removed,
        }
    }

    /// Hand out the next id, stepping past `NO_VIEW` and saturating at the
    /// top rather than wrapping onto the sentinel.
    ///
    /// `insert` used to bump `next_id` with a bare `+= 1`, which in a debug
    /// build overflow-panics at `u32::MAX` and in a release build wraps to 0:
    /// after four billion windows the next one would be handed the no-focus
    /// sentinel and announced as a window the shell reads as "focus left every
    /// client", then collide with each subsequent wrap. Saturating at
    /// `u32::MAX` reuses the top id instead — the smaller failure by far, and
    /// the same answer the color-management identity counter gives. The
    /// counter is only ever handed out here, so this is the one place the
    /// wrap would happen; taking the id from &mut self keeps the borrow
    /// local to this function.
    fn take_id(&mut self) -> u32 {
        let id = self.next_id;
        // `saturating_add` alone would hand `u32::MAX` and then keep handing
        // it — one reuse, which is the accepted failure. `NO_VIEW` (0) is the
        // value that must never leave here: it is stepped past below, in case
        // this counter were ever seeded there, and the release-wrap case is
        // gone by construction once the increment saturates.
        self.next_id = self.next_id.saturating_add(1);
        if self.next_id == NO_VIEW {
            self.next_id = 1;
        }
        if id == NO_VIEW {
            1
        } else {
            id
        }
    }

    pub fn insert(&mut self, window: Window, process: Option<ProcessIdentity>) -> u32 {
        // Onto the end, so no position the surface index has cached moves.
        let id = self.take_id();
        self.views.push(View {
            last_mismatch: None,
            id,
            window,
            process,
            mapped: false,
            icon: None,
            placed: false,
            placed_at: None,
            drawn_at: None,
            redraw_asks: 0,
            zero_opacity_at: None,
            clip_mismatch_warned: false,
            box_: Box::new(0, 0, 0, 0),
            acked_fullscreen: false,
            visible: true,
            minimized: false,
            capture_allowed: true,
            capture_resolved: false,
            capture_redaction_id: smithay::backend::renderer::element::Id::new(),
            scale: 1.0,
            clip: None,
            overview_scaled: false,
            tag: None,
            content: "none".to_owned(),
            frame: None,
            floating: false,
            square: false,
            overlay_ids: std::array::from_fn(|_| smithay::backend::renderer::element::Id::new()),
            corner_id: smithay::backend::renderer::element::Id::new(),
            opacity: 1.0,
            rule_opacity: 1.0,
            rule_tearing: false,
            rule_blur: false,
            rule_idle_inhibit: false,
            rule_confine_pointer: false,
            rule_decorate: None,
            configured: None,
            pending_x11_configure: None,
            foreign: None,
        });
        id
    }

    pub fn remove(&mut self, id: u32) -> Option<View> {
        let index = self.by_id.find(&self.views, &id, |v| Some(v.id))?;
        // Everything after it slides down one. The cached positions would
        // still be checked before they were believed, so this is not what
        // keeps the lookups honest — it is what keeps them fast, and what stops
        // each map growing a dead entry per closed window.
        self.by_surface.clear();
        self.by_id.clear();
        Some(self.views.remove(index))
    }

    pub fn get(&self, id: u32) -> Option<&View> {
        let at = self.by_id.find(&self.views, &id, |v| Some(v.id))?;
        self.views.get(at)
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut View> {
        let at = self.by_id.find(&self.views, &id, |v| Some(v.id))?;
        self.views.get_mut(at)
    }

    /// The view a dialog belongs to, if it belongs to one.
    ///
    /// `wants_floating` already reads both spellings of this — an xdg parent
    /// and an X11 `transient_for` — to decide that a window is a dialog. This
    /// answers the question that follows: *whose*. The shell cannot work it out
    /// at all, having no view of surfaces or X11 ids, and a layout that places
    /// windows by hand needs it — a dialog put in the middle of the screen is
    /// in the middle of nothing in particular when its parent is somewhere else
    /// entirely.
    ///
    /// None when the parent is a window the shell does not know about, which is
    /// a real case: a client may parent a dialog to a surface that was never
    /// announced as a view.
    pub fn parent_id_of(&self, view: &View) -> Option<u32> {
        // X11 names its parent by window id rather than by surface, so the
        // match is on the id and not on `find_by_surface`.
        if let Some(x11) = view.window.x11_surface() {
            let parent = x11.is_transient_for()?;
            // An X11 client may name itself its own transient parent; that
            // is the absence of a parent, not a dialog of itself.
            if parent == x11.window_id() {
                return None;
            }
            return self
                .views
                .iter()
                .find(|other| {
                    other
                        .window
                        .x11_surface()
                        .is_some_and(|x| x.window_id() == parent)
                })
                .map(|other| other.id);
        }

        let parent = view.window.toplevel()?.parent()?;
        self.find_by_surface(&parent).map(|other| other.id)
    }

    /// Existing views in the new view's verified process ancestry, nearest
    /// first. Every hop is reread from procfs and every candidate includes its
    /// start time, so a reused pid cannot prove a relationship.
    pub fn ancestor_ids_of(&self, view: &View) -> Vec<u32> {
        let Some(mut identity) = view.process else {
            return Vec::new();
        };
        let Some(first) = process_stat(identity.pid) else {
            return Vec::new();
        };
        if first.start_time != identity.start_time {
            return Vec::new();
        }

        let mut current_stat = first;
        let mut ids = Vec::new();
        for _ in 0..128 {
            let parent = current_stat.parent;
            if parent == 0 || parent == identity.pid {
                break;
            }
            let Some(stat) = process_stat(parent) else {
                break;
            };
            // The child still names this parent after the parent identity was
            // read. This closes the exit/reparent/PID-reuse race between the
            // two procfs reads.
            if process_stat(identity.pid) != Some(current_stat) {
                break;
            }
            identity = ProcessIdentity {
                pid: parent,
                start_time: stat.start_time,
            };
            ids.extend(
                self.views
                    .iter()
                    .filter(|candidate| candidate.process == Some(identity))
                    .map(|candidate| candidate.id),
            );
            current_stat = stat;
        }
        ids
    }

    /// The view painting into a surface.
    ///
    /// The busiest lookup in the compositor: every commit, every hit test —
    /// twice per pointer motion, so two thousand times a second on a 1000Hz
    /// mouse — and every focus change starts here. It was a walk of the window
    /// list that cloned a `WlSurface` per window it passed, which is a cost
    /// that grows with the number of windows open on a path that runs whether
    /// or not anything changed.
    pub fn find_by_surface(&self, surface: &WlSurface) -> Option<&View> {
        let at = self.position_of_surface(surface)?;
        self.views.get(at)
    }

    pub fn find_by_surface_mut(&mut self, surface: &WlSurface) -> Option<&mut View> {
        let at = self.position_of_surface(surface)?;
        self.views.get_mut(at)
    }

    /// The view backing an X11 window, even before Xwayland associates its
    /// `wl_surface`.
    pub fn find_by_x11(&self, window: &smithay::xwayland::X11Surface) -> Option<&View> {
        if let Some(surface) = window.wl_surface() {
            if let Some(view) = self.find_by_surface(&surface) {
                return Some(view);
            }
        }
        self.views
            .iter()
            .find(|view| view.window.x11_surface() == Some(window))
    }

    fn position_of_surface(&self, surface: &WlSurface) -> Option<usize> {
        self.by_surface
            .find(&self.views, &surface.id(), View::surface_id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &View> {
        self.views.iter()
    }

    pub fn views_mut(&mut self) -> impl Iterator<Item = &mut View> {
        self.views.iter_mut()
    }
}

/// Whether a clip rectangle covers a point, in the layout's coordinates.
///
/// The clip is what the renderer crops a window to, and input goes by the same
/// rectangle: a column scrolled off one monitor still has a rectangle on the
/// monitor beside it, and a click there belongs to whatever is really drawn
/// under the pointer. See `ViewportState::clipped_out`.
pub fn clip_covers(clip: Box, x: f64, y: f64) -> bool {
    // The clip arrives from the shell unvalidated, so its far edge is added
    // wide: `clip.x + clip.width` overflows `i32` on values a `view.layout`
    // message is free to send.
    let right = clip.x as i64 + clip.width as i64;
    let bottom = clip.y as i64 + clip.height as i64;
    x >= clip.x as f64 && y >= clip.y as f64 && x < right as f64 && y < bottom as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_column_scrolled_onto_the_next_monitor_is_not_clicked() {
        // DP-1 is 0..1920, DP-3 starts at 1920. A column of DP-3's strip
        // scrolled left keeps a rectangle over DP-1 and is clipped to nothing
        // of it; the click at 960 belongs to DP-1's own window.
        let clip = Box {
            x: 1920,
            y: 0,
            width: 0,
            height: 1080,
        };
        assert!(!clip_covers(clip, 960.0, 540.0));

        // Half off the left edge of its own output: the half still drawn takes
        // the click, the half hanging onto DP-1 does not.
        let clip = Box {
            x: 1920,
            y: 0,
            width: 600,
            height: 1080,
        };
        assert!(clip_covers(clip, 2000.0, 540.0));
        assert!(!clip_covers(clip, 1900.0, 540.0));

        // The far edge is exclusive: a point on it is the first pixel outside.
        assert!(!clip_covers(clip, 2520.0, 540.0));
    }

    #[test]
    fn an_extreme_clip_does_not_overflow_its_far_edge() {
        // A `view.layout` message may send anything, and `clip.x + clip.width`
        // used to overflow `i32` on these — a panic in a debug build.
        let clip = Box {
            x: i32::MAX,
            y: i32::MAX,
            width: i32::MAX,
            height: i32::MAX,
        };
        assert!(!clip_covers(clip, 0.0, 0.0));
        assert!(clip_covers(clip, 3.0e9, 3.0e9));

        // A rectangle whose far edge wraps past the near one covers nothing.
        let clip = Box {
            x: i32::MIN,
            y: i32::MIN,
            width: i32::MAX,
            height: i32::MAX,
        };
        assert!(!clip_covers(clip, 0.0, 0.0));
    }

    // The surface index, exercised over stand-in keys.
    //
    // A `WlSurface` cannot be made without a display and a connected client,
    // and a `View` cannot be made without a `Window` which cannot be made
    // without a surface — so the thing under test here is the index itself,
    // over a list of optional keys standing in for "the surface each window is
    // painting into, if it has one yet". That is exactly the shape `Views`
    // hands it: `View::surface_id` is a function from a window to `Option`ally
    // a key, and nothing else about a view reaches this code.
    fn key_of(item: &Option<u32>) -> Option<u32> {
        *item
    }

    #[test]
    fn a_window_is_found_by_its_surface() {
        let index = Index::default();
        let windows = vec![Some(10), Some(11), Some(12)];
        assert_eq!(index.find(&windows, &11, key_of), Some(1));
        // Again, now from the cache rather than the walk. Same answer.
        assert_eq!(index.find(&windows, &11, key_of), Some(1));
        assert_eq!(index.find(&windows, &99, key_of), None);
    }

    #[test]
    fn a_closed_window_takes_its_surface_with_it() {
        let index = Index::default();
        let mut windows = vec![Some(10), Some(11), Some(12)];
        assert_eq!(index.find(&windows, &12, key_of), Some(2));

        // `Views::remove` clears the cache; the positions after the hole have
        // moved, and 12 is now where 11 was.
        windows.remove(0);
        index.clear();
        assert_eq!(index.find(&windows, &10, key_of), None);
        assert_eq!(index.find(&windows, &12, key_of), Some(1));

        // And without the clear, which is the case that must not be able to
        // go wrong: the cached position for 12 is 2, which is now off the end
        // of the list, and the walk finds it anyway.
        let stale = Index::default();
        assert_eq!(
            stale.find(&[Some(10), Some(11), Some(12)], &12, key_of),
            Some(2)
        );
        assert_eq!(stale.find(&windows, &12, key_of), Some(1));
    }

    #[test]
    fn an_x11_window_is_found_once_its_surface_arrives() {
        // An X11 window is in the list from the moment Xwayland asks for it to
        // be mapped, and has no wl_surface until some time later. Nothing
        // tells the compositor at the moment it gets one.
        let index = Index::default();
        let mut windows = vec![Some(10), None];
        assert_eq!(index.find(&windows, &11, key_of), None);

        windows[1] = Some(11);
        assert_eq!(index.find(&windows, &11, key_of), Some(1));
    }

    #[test]
    fn a_surface_that_moved_does_not_answer_for_the_window_it_left() {
        // The worst case the check exists for: a cached position that still
        // holds a window, but not the window that owns the surface asked
        // about. Believing the cache here focuses and clicks the wrong window.
        let index = Index::default();
        let mut windows = vec![Some(10), Some(11)];
        assert_eq!(index.find(&windows, &11, key_of), Some(1));

        // Position 1 is now a different window, and 11 belongs to no one.
        windows[1] = Some(12);
        assert_eq!(index.find(&windows, &11, key_of), None);
        assert_eq!(index.find(&windows, &12, key_of), Some(1));

        // And where it has moved to another window rather than vanishing.
        windows[0] = Some(11);
        assert_eq!(index.find(&windows, &11, key_of), Some(0));
    }

    #[test]
    fn ids_start_at_one_so_zero_stays_the_no_focus_sentinel() {
        // A window that got id 0 would be indistinguishable from "focus left
        // every client" on the view.focused message.
        let mut views = Views::new();
        assert_ne!(NO_VIEW, 1);
        assert_eq!(views.next_id, 1);
        // insert() needs a real Window, which needs a client, so the id
        // sequence is checked through take_id(), which is the whole of what
        // insert() does with the counter.
        assert_eq!(views.take_id(), 1);
        assert_eq!(views.take_id(), 2);
        assert_eq!(views.next_id, 3);
    }

    #[test]
    fn ids_never_wrap_onto_the_no_view_sentinel() {
        // The old counter did a bare `+= 1`: in a debug build that panics at
        // u32::MAX, and in a release build it wraps to 0 — handing the next
        // window the "focus left every client" sentinel as its id, and
        // reusing every value's meaning after that. Saturating reuses the top
        // id instead, which is the smaller failure and unreachable outside
        // four billion windows in one session.
        let mut views = Views::new();
        views.next_id = u32::MAX - 1;
        assert_eq!(views.take_id(), u32::MAX - 1);
        assert_eq!(views.next_id, u32::MAX);
        assert_eq!(views.take_id(), u32::MAX);
        assert_eq!(views.next_id, u32::MAX, "the counter saturates at the top");
        assert_eq!(views.take_id(), u32::MAX);
        assert_ne!(views.take_id(), NO_VIEW);

        // And a counter seeded on the sentinel hands out 1, never 0.
        let mut seeded = Views::new();
        seeded.next_id = NO_VIEW;
        assert_eq!(seeded.take_id(), 1);
        assert_eq!(seeded.next_id, 1);
    }

    #[test]
    fn proc_stat_parser_handles_spaces_and_closing_parens_in_comm() {
        let fields = (4..=20)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let text = format!("42 (odd name) here) S 7 {fields} 999 23 24");
        assert_eq!(
            parse_process_stat(&text),
            Some(ProcessStat {
                parent: 7,
                start_time: 999
            })
        );
    }

    #[test]
    fn current_process_identity_includes_proc_start_time() {
        let pid = std::process::id();
        let identity = ProcessIdentity::for_pid(pid).expect("this process is in procfs");
        assert_eq!(identity.pid, pid);
        assert_eq!(identity.start_time, process_stat(pid).unwrap().start_time);
    }

    /// A null-buffer unmap must fail closed on capture for a view whose
    /// policy nobody has resolved yet, and preserve an explicit one.
    ///
    /// `reset_for_unmap` used to reset an unresolved view to
    /// `capture_allowed = true`: the next map re-derives the answer from the
    /// rules, but between the unmap and that derivation a capture could
    /// include a window a `capture: false` rule is about to name. An
    /// explicitly resolved policy (the shell's, or a `view.capture`) is the
    /// other half: it survives the unmap untouched either way, because
    /// re-deriving on remap would undo a permission — or a denial — somebody
    /// already granted. A bare `View` cannot be built outside `Views::insert`
    /// (the unmap path reaches it through a live window), so the two arms are
    /// pinned on the source the way the other reset guards in this crate are:
    /// comments stripped, so prose quoting either arm cannot satisfy it.
    #[test]
    fn reset_for_unmap_fails_closed_for_unresolved_and_preserves_resolved_capture() {
        let source = include_str!("views.rs");
        let start = source
            .find("pub fn reset_for_unmap(")
            .expect("reset_for_unmap in views.rs");
        let rest = &source[start..];
        let end = rest
            .find("\n    /// Where a key was last found")
            .unwrap_or(rest.len());
        let body: String = rest[..end]
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            body.contains("if !self.capture_resolved"),
            "the capture reset has to be gated on whether a policy was resolved"
        );
        assert!(
            body.contains("self.capture_allowed = false;"),
            "an unresolved view must fail closed across the unmap"
        );
        assert!(
            !body.contains(&format!("self.capture_allowed = {}", "true;")),
            "no arm of the reset may open capture back up"
        );
    }
}
