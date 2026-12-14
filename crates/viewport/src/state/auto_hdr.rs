// SPDX-License-Identifier: GPL-3.0-or-later
//
// Automatic HDR: Hyprland's `render:cm_auto_hdr`.
//
// A fullscreen client that says its content is HDR gets the screen it is on
// switched into HDR for as long as it is there, and the screen goes back to
// what it was when the window leaves. Only a switch this code made is undone:
// a display somebody put in HDR by hand stays in it after a game closes.
//
// The check runs from the loop, not from the commit handler that noticed a
// window change state: switching a screen to HDR is two atomic commits on the
// connector, and that is not something to do in the middle of a client's
// commit.

use super::*;

/// The facts about one view that decide whether automatic HDR may claim the
/// output it covers.
///
/// Measured by the caller, so the decision below is a pure function of them and
/// can be tested without a compositor, a card or a display.
struct AutoHdrView {
    id: u32,
    mapped: bool,
    minimized: bool,
    visible: bool,
    fullscreen: bool,
    /// The output whose whole geometry this view's rectangle covers, if any.
    output: Option<String>,
    /// Whether that output's display accepts HDR at all.
    capable: bool,
    /// Whether anything drawn for this view declares HDR content.
    content_hdr: bool,
}

impl AutoHdrView {
    /// Whether a window with these states covers a whole output.
    ///
    /// Only then does it fill the screen the switch is for: a window with a
    /// piece of the desktop beside it is not what somebody plays a game in, and
    /// a hidden or minimised one covers nothing at all. Shared with the scan in
    /// `sync_auto_hdr` so the gate it skips on is this one, not a second copy.
    ///
    /// The fullscreen bit this is given is the acknowledged one
    /// (`crate::views::View::is_fullscreen`), not the state a client has asked
    /// for, and it is paired with the output lookup in `sync_auto_hdr`: the
    /// gate says the window is fullscreen, the lookup says it is drawn over a
    /// whole screen, and a switch needs both.
    fn window_covers_output(
        mapped: bool,
        minimized: bool,
        visible: bool,
        fullscreen: bool,
    ) -> bool {
        mapped && !minimized && visible && fullscreen
    }

    /// Whether this window covers a whole output it could switch.
    fn covers_output(&self) -> bool {
        Self::window_covers_output(self.mapped, self.minimized, self.visible, self.fullscreen)
            && self.output.is_some()
    }

    /// Whether the switch would be made for this window if its content asked.
    fn eligible(&self) -> bool {
        self.covers_output() && self.capable
    }

    /// The output this view should hold in HDR, if it should hold one.
    fn claim(&self) -> Option<(&str, u32)> {
        if !self.eligible() || !self.content_hdr {
            return None;
        }
        self.output.as_deref().map(|name| (name, self.id))
    }
}

/// What one turn of `sync_auto_hdr` has to do, decided without touching a
/// connector.
#[derive(Debug, Default, PartialEq, Eq)]
struct AutoHdrPlan {
    /// Screens this code switched that nothing asks for any more.
    release: Vec<String>,
    /// `(output, view)` this code already switched for another view, which
    /// `view` now claims. The screen is already in HDR, so no switch is owed;
    /// only the record changes hands — see `auto_hdr_plan`.
    adopt: Vec<(String, u32)>,
    /// `(output, view)` to switch into HDR for the first time.
    engage: Vec<(String, u32)>,
}

/// Decide a turn: which screens to put into HDR, and which of this code's own
/// switches to undo.
///
/// `tracked` is the record of screens this code switched, keyed by output.
/// Anything in it that no window asks for goes back to SDR; anything else that
/// a fullscreen HDR window asks for is switched only if this code has not
/// switched it and nobody else has. A screen already in HDR was put there by a
/// person, so it is neither switched again nor recorded — which is why closing
/// the window afterwards leaves it in HDR, exactly as "only undo what we did"
/// means.
fn auto_hdr_plan(
    enabled: bool,
    views: impl IntoIterator<Item = AutoHdrView>,
    tracked: &std::collections::HashMap<String, u32>,
    mut output_hdr: impl FnMut(&str) -> bool,
) -> AutoHdrPlan {
    let mut wanted: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    if enabled {
        for view in views {
            if let Some((name, id)) = view.claim() {
                wanted.insert(name.to_owned(), id);
            }
        }
    }

    // Sorted so a turn's commits happen in the same order every time, which is
    // what keeps the log readable and the tests deterministic.
    let mut release: Vec<String> = tracked
        .keys()
        .filter(|name| !wanted.contains_key(*name))
        .cloned()
        .collect();
    release.sort();

    // A screen this code switched for one window that another fullscreen HDR
    // window now claims: already in HDR, so neither a release nor an engage —
    // but the record has to change hands. `scaled_output_of` finds a scaled
    // window's screen, in `sync_auto_hdr`, by the view id recorded here, so
    // leaving the replaced window's id in place hides the screen from the
    // new window scaled in the overview, and opening the overview put the
    // screen back into SDR for a window that never left it.
    let mut adopt: Vec<(String, u32)> = wanted
        .iter()
        .filter(|(name, id)| tracked.get(*name).is_some_and(|owner| owner != *id))
        .map(|(name, id)| (name.clone(), *id))
        .collect();
    adopt.sort();

    let mut engage: Vec<(String, u32)> = wanted
        .into_iter()
        .filter(|(name, _)| !tracked.contains_key(name) && !output_hdr(name))
        .collect();
    engage.sort();

    AutoHdrPlan {
        release,
        adopt,
        engage,
    }
}

/// What one turn did, so the caller can log it and a test can read it.
#[derive(Debug, Default, PartialEq, Eq)]
struct AutoHdrApplied {
    /// `(output, why)` for a screen this turn failed to give back.
    release_failed: Vec<(String, String)>,
    /// `(output, view)` switched into HDR for the first time this turn.
    engaged: Vec<(String, u32)>,
    /// `(output, view, why)` for a screen the switch refused.
    engage_failed: Vec<(String, u32, String)>,
}

/// Carry out a decided turn.
///
/// The switch is handed in rather than called here so the loop that acts on a
/// plan runs in the tests against a recorder: the decision table says what a
/// turn decides, and this says that a decided release or engage reaches the
/// switch, in that order, and that only a switch that succeeded changes the
/// record of what this code switched. The one change to the record that is
/// not a switch is an adoption: a screen another window now claims was
/// switched once and stays switched, so the record simply names the new
/// window. A refusal is reported rather than returned, because the turn still
/// has to finish the other switches and then put itself back on the clock —
/// see `retry_auto_hdr`.
fn apply_auto_hdr_plan(
    plan: AutoHdrPlan,
    tracked: &mut std::collections::HashMap<String, u32>,
    mut switch: impl FnMut(&str, bool) -> anyhow::Result<()>,
) -> AutoHdrApplied {
    let mut applied = AutoHdrApplied::default();
    // Put back the screens this code switched, now that nothing asks for them
    // any more.
    for name in plan.release {
        match switch(&name, false) {
            Ok(()) => {
                tracked.remove(&name);
            }
            // The entry stays, so the next turn retries restoring SDR instead
            // of leaving the panel stuck in HDR with nothing tracking it.
            // `retry_auto_hdr` below is what makes "the next turn" happen for a
            // refusal: the flag was cleared at the top of this sync and nothing
            // else sets it for a failed commit.
            Err(e) => applied.release_failed.push((name, format!("{e:#}"))),
        }
    }
    // Hand the screens a new window now claims to that window. No switch and
    // nothing to refuse: this code switched the screen once and it stays in
    // HDR, so only whose name is on the record changes. Disjoint from the
    // release above, which holds the screens nothing claims.
    for (name, id) in plan.adopt {
        tracked.insert(name, id);
    }
    // And switch on the ones that do ask.
    for (name, id) in plan.engage {
        match switch(&name, true) {
            Ok(()) => {
                tracked.insert(name.clone(), id);
                applied.engaged.push((name, id));
            }
            // Nothing is recorded for a screen this code did not switch, so the
            // next turn asks again.
            Err(e) => applied.engage_failed.push((name, id, format!("{e:#}"))),
        }
    }
    applied
}

/// How many times a refused switch is tried again before it is left alone.
///
/// An atomic commit refused while the connector is in the middle of something
/// answers again within a second or two, which [`retry_delay`] covers with room
/// to spare. A refusal that outlives the whole run is one of the permanent
/// ones — a renderer with no colour pipeline, colour management switched off, a
/// panel that does not offer PQ — and asking again for the rest of the session
/// would be a warning and a connector read per attempt for ever.
const AUTO_HDR_RETRIES: u32 = 8;

/// The longest the retry run waits between two attempts.
const RETRY_DELAY_MAX: std::time::Duration = std::time::Duration::from_secs(4);

/// How long after the refusal the `attempt`-th retry is due.
///
/// Quick at first, because what a busy connector does is say no for a moment,
/// doubling up to [`RETRY_DELAY_MAX`] so a panel that keeps saying no is not
/// asked again four times a second. `None` once the run is spent: the attempts
/// that are left are the permanent refusals, and `retry_auto_hdr` says so
/// rather than waking the loop for another one.
///
/// The whole run lasts about twenty seconds — longer than a modeset takes to
/// finish, shorter than anyone would sit watching a screen stay in HDR.
fn retry_delay(attempt: u32) -> Option<std::time::Duration> {
    (attempt < AUTO_HDR_RETRIES).then(|| {
        std::time::Duration::from_millis(250)
            .saturating_mul(1u32 << attempt.min(4))
            .min(RETRY_DELAY_MAX)
    })
}

impl ViewportState {
    /// Recompute which outputs should be in HDR for a fullscreen window.
    ///
    /// Cheap when nothing changes — a map lookup per screen — because it runs
    /// on every turn that could have moved a window in or out of fullscreen,
    /// not only on the ones that did.
    pub fn sync_auto_hdr(&mut self) {
        self.auto_hdr_pending = false;

        // Both the pipeline and a backend that owns the connectors are needed
        // to switch anything. The decision still runs when either is missing,
        // because switching the setting off has to give back whatever this
        // code switched.
        let enabled = self.cm_enabled && self.cm_auto_hdr > 0 && self.udev.is_some();

        // Asked once per output rather than once per window: it is a walk of
        // the card's surface map plus a cached connector answer, and a desk
        // full of windows on one screen would otherwise repeat it for each of
        // them.
        let mut capable_by_output: std::collections::HashMap<String, bool> =
            std::collections::HashMap::new();
        let mut views = Vec::new();
        if enabled {
            for view in self.views.iter() {
                // The state the client has acknowledged, not the one it asked
                // for. A pending fullscreen bit is set the moment a client
                // requests fullscreen — before the shell has laid anything
                // out, while the window is still the one it was — so a screen
                // named from it is the one the window is about to leave. See
                // `View::is_fullscreen`.
                let fullscreen = view.is_fullscreen();
                // The gate the decision itself uses, so only windows that could
                // claim a screen pay for the output lookup and the connector
                // read below.
                if !AutoHdrView::window_covers_output(
                    view.mapped,
                    view.minimized,
                    view.visible,
                    fullscreen,
                ) {
                    continue;
                }
                // The screen this window's rectangle covers, not the one under
                // its centre: every window has a centre somewhere, so the old
                // lookup named a screen for a window with a piece of the
                // desktop beside it, and the switch is only ever for a window
                // that fills one.
                let mut output = self.output_filled_by(view.box_);
                if output.is_none() && view.scale != 1.0 {
                    // A window the shell draws at a scale — an overview
                    // thumbnail, a solar orbit — is not on the plane, and its
                    // rectangle is the cell it was shrunk into rather than a
                    // screen. What it covers is the screen this code already
                    // switched for it: without that, opening the overview put a
                    // running game's screen back into SDR and closing it
                    // switched it on again, two atomic commits each way for a
                    // window that never left its screen.
                    output = self.auto_hdr_screen_of(view.id);
                }
                let Some(output) = output else {
                    continue;
                };
                let capable = *capable_by_output
                    .entry(output.clone())
                    .or_insert_with(|| self.hdr_capable(&output));
                let content_hdr = capable && self.view_wants_hdr(view.id);
                if capable && !content_hdr {
                    // Says what the client does declare, which is the only way
                    // to tell "asked for HDR and was given an SDR window" from
                    // "never asked" without guessing from the buffer format.
                    let description = {
                        use smithay::wayland::seat::WaylandFocus as _;
                        view.window
                            .wl_surface()
                            .map(|surface| viewport_vulkan::color::description_for(&surface))
                    };
                    tracing::debug!(
                        "auto-hdr: view {} is fullscreen on {output} but no surface of it says HDR (toplevel {description:?})",
                        view.id
                    );
                }
                views.push(AutoHdrView {
                    id: view.id,
                    mapped: view.mapped,
                    minimized: view.minimized,
                    visible: view.visible,
                    fullscreen,
                    output: Some(output),
                    capable,
                    content_hdr,
                });
            }
        }

        let plan = auto_hdr_plan(enabled, views, &self.auto_hdr, |name| {
            // The cached flag, which `set_hdr` and `restore_hdr` keep in step
            // with the connector: a screen a VT switch handed back in SDR
            // answers false here once the session has come back, so the window
            // on it gets its screen again instead of being skipped as one this
            // code already switched.
            self.hdr_enabled(name)
        });

        // The turn itself — both switches and what the record keeps — is
        // `apply_auto_hdr_plan`, which the tests drive against a recorder; this
        // loop gathers the facts and says out loud what happened.
        let mut tracked = self.auto_hdr.clone();
        let applied = apply_auto_hdr_plan(plan, &mut tracked, |name, enabled| {
            self.set_hdr(name, enabled)
        });
        self.auto_hdr = tracked;

        // Whether this turn had a switch refused, either way round: a release
        // that could not give a panel back and an engage the connector turned
        // down both leave something owed. Read before the reports below, which
        // move the vectors out of `applied`.
        let refused = !applied.release_failed.is_empty() || !applied.engage_failed.is_empty();

        for (name, why) in applied.release_failed {
            tracing::warn!("{name}: could not leave HDR: {why}");
        }

        // A screen already in HDR was put there by somebody else, so it is left
        // alone and stays in HDR after the window goes — which is what "only
        // undo what we did" means.
        for (name, id) in applied.engaged {
            tracing::info!(
                "{name}: HDR for fullscreen view {id} (render.cm_auto_hdr {})",
                self.cm_auto_hdr
            );
            if self.cm_auto_hdr == 2 {
                tracing::info!(
                    "render.cm_auto_hdr 2 asks for the display's EDID primaries; HDR here is BT.2020"
                );
            }
        }

        for (name, id, why) in applied.engage_failed {
            tracing::warn!("{name}: could not switch to HDR for view {id}: {why}");
        }

        // A turn that refused something has to put itself back on the clock.
        // `auto_hdr_pending` was cleared at the top and the only things that
        // set it are window and configuration changes — a commit that failed is
        // not one, and a game that has just closed is not going to make one.
        // Without this a single refused release left the panel in BT.2020/PQ
        // until something unrelated moved.
        if refused {
            self.retry_auto_hdr();
        } else {
            // Nothing is owed any more, so whatever run of refusals there was is
            // over: stop the clock and let the next one start with a full set
            // of attempts.
            self.auto_hdr_timer.cancel();
            self.auto_hdr_watch = false;
            self.auto_hdr_retries = 0;
        }
    }

    /// The output this view's rectangle covers, if it covers one.
    ///
    /// The geometry of every output is fetched and compared against the whole
    /// of the window's rectangle, not against its centre: a window that covers
    /// part of a screen does not fill it, and switching that screen on for it
    /// is the switch the documentation says is only made for a window that
    /// fills one. See [`filled_output`], which is the same rule without a
    /// compositor attached.
    fn output_filled_by(&self, box_: viewport_ipc::geometry::Box) -> Option<String> {
        let rect: Rectangle<i32, Logical> =
            Rectangle::new((box_.x, box_.y).into(), (box_.width, box_.height).into());
        filled_output(
            rect,
            self.space.outputs().filter_map(|output| {
                self.space
                    .output_geometry(output)
                    .map(|geometry| (output.name(), geometry))
            }),
        )
    }

    /// The screen this code has switched for this view, if any.
    ///
    /// `auto_hdr` is keyed by output, because putting a screen back is a
    /// question about the output. This asks it the other way round, for a
    /// window whose own rectangle cannot answer — see the scaled case in
    /// `sync_auto_hdr`.
    fn auto_hdr_screen_of(&self, id: u32) -> Option<String> {
        scaled_output_of(&self.auto_hdr, id)
    }

    /// Notice a client acknowledging the fullscreen state.
    ///
    /// `crate::views::View::is_fullscreen` reads the state a client has
    /// acknowledged, and an ack arrives with a commit rather than with a
    /// request — so this is the only place that change is visible. The switch
    /// itself is decided on the loop turn like every other auto-HDR input;
    /// without the mark here, a client that acked after the shell had already
    /// laid it out would be fullscreen on a screen that was never examined,
    /// and stayed in SDR.
    ///
    /// On a change only: a fullscreen game commits every frame, and the turn
    /// behind this mark asks each display what it can do.
    pub(crate) fn notice_fullscreen_commit(&mut self, surface: &WlSurface) {
        let Some(view) = self.views.find_by_surface_mut(surface) else {
            return;
        };
        let fullscreen = view.is_fullscreen();
        if view.acked_fullscreen == fullscreen {
            return;
        }
        view.acked_fullscreen = fullscreen;
        self.auto_hdr_pending = true;
    }

    /// Whether this window's content asks for HDR.
    ///
    /// An absolute transfer function — PQ or HLG — is the declaration that a
    /// buffer is HDR. Wide primaries with an sRGB curve are wide-gamut SDR and
    /// do not need the screen switched.
    fn view_wants_hdr(&self, id: u32) -> bool {
        use smithay::wayland::seat::WaylandFocus as _;
        if self.view_denies_auto_hdr(id) {
            return false;
        }
        let Some(view) = self.views.get(id) else {
            return false;
        };
        let Some(surface) = view.window.wl_surface() else {
            return false;
        };
        shows_hdr(&surface)
    }

    /// Whether a `no_auto_hdr` rule claims this window.
    fn view_denies_auto_hdr(&self, id: u32) -> bool {
        let Some(view) = self.views.get(id) else {
            return false;
        };
        let rules = self.config.rules.as_ref();
        let app_id = view.app_id();
        let title = view.title();
        no_auto_hdr_denied(rules, &app_id, &title, view.tag.as_deref())
    }

    /// Put a refused switch back on the clock, a bounded number of times.
    ///
    /// `sync_auto_hdr` clears `auto_hdr_pending` as it starts, and every setter
    /// of it is a window or configuration change. So a release refused once — a
    /// commit rejected because the connector was mid-something — was never
    /// tried again: the game's window was already gone, and no window change
    /// was coming to re-arm the flag, so the panel stayed in BT.2020/PQ until
    /// something unrelated happened to move. The wait comes from [`retry_delay`],
    /// so the attempts are paced rather than made on every loop turn, and they
    /// stop: see [`AUTO_HDR_RETRIES`].
    ///
    /// [`DeadlineTimer`](crate::timer::DeadlineTimer) rather than a calloop
    /// timer, for the reason `arm_frame_clock` gives: under the web engine GLib
    /// owns the blocking poll, and a wheel entry it cannot see would fire only
    /// whenever something else woke the loop — which, with a game gone, is the
    /// very thing that is not coming.
    fn retry_auto_hdr(&mut self) {
        // One is already on the clock from an earlier refused turn, and it will
        // ask: arming a second would make two attempts where one is owed.
        if self.auto_hdr_watch {
            return;
        }
        let Some(delay) = retry_delay(self.auto_hdr_retries) else {
            // Said at debug, not as a warning: each attempt already reported its
            // own refusal, and a panel that will never accept the switch would
            // otherwise write this on every window change forever.
            tracing::debug!(
                "auto-hdr: {} retries spent; the switch waits for the next window change",
                self.auto_hdr_retries
            );
            return;
        };
        // `arm` warns by itself if the timer cannot be armed.
        if self.auto_hdr_timer.arm(&self.loop_handle, delay) {
            self.auto_hdr_retries += 1;
            self.auto_hdr_watch = true;
        }
    }

    /// The retry's deadline passed: ask the ordinary loop turn to look again.
    ///
    /// It only re-arms the flag, so the decision and the commits stay in
    /// `sync_auto_hdr` where the tests pin them, and the turn that follows
    /// either succeeds — ending the run — or refuses and arms the next one.
    pub(crate) fn auto_hdr_retry_tick(&mut self) {
        self.auto_hdr_watch = false;
        self.auto_hdr_pending = true;
    }
}

/// The `no_auto_hdr` deny, as a decision over a window's facts.
///
/// A `no_auto_hdr` rule claims a window by matching on its app id, title or tag,
/// so the decision is a pure function of those three plus the rules — which is
/// what lets the tests pin it without a compositor. `true` only when a rule
/// that matches states `true`.
fn no_auto_hdr_denied(
    rules: Option<&serde_json::Value>,
    app_id: &str,
    title: &str,
    tag: Option<&str>,
) -> bool {
    crate::config::rule_flag(rules, "no_auto_hdr", app_id, title, tag) == Some(true)
}

/// The output a rectangle covers, among the layout's outputs.
///
/// A window covers a screen when it contains the whole of it. Containing the
/// screen's *centre* — what this used to ask, one output at a time — is true of
/// every window on the desk, so a windowed one could switch the screen it
/// happened to sit on while the documentation promised the switch was for a
/// window filling the screen. Nothing here needs a compositor, which is why the
/// rule can be tested with rectangles.
///
/// A window drawn across two screens fills both. The one it is centred on is
/// the one a person would call its screen, so that one is named; the first
/// covered output is the answer otherwise, which for a window covering one
/// screen is the only candidate there is.
fn filled_output(
    rect: Rectangle<i32, Logical>,
    outputs: impl Iterator<Item = (String, Rectangle<i32, Logical>)>,
) -> Option<String> {
    let centre: Point<f64, Logical> = (
        f64::from(rect.loc.x) + f64::from(rect.size.w) / 2.0,
        f64::from(rect.loc.y) + f64::from(rect.size.h) / 2.0,
    )
        .into();
    let mut covered: Option<String> = None;
    for (name, geometry) in outputs {
        if !rect.contains_rect(geometry) {
            continue;
        }
        if geometry.to_f64().contains(centre) {
            return Some(name);
        }
        covered.get_or_insert(name);
    }
    covered
}

/// Whether anything drawn for this window says its content is HDR.
///
/// The description belongs to the surface whose buffer carries the content, and
/// that is not always the toplevel: Wine's Wayland driver puts a Vulkan
/// swapchain — DXVK's — on a subsurface of the window, so the toplevel goes on
/// saying sRGB while the HDR10 buffer that fills the screen is a child. Reading
/// only the toplevel therefore saw SDR for every game under Proton, which is
/// exactly what a fullscreen game asking for HDR looked like. Any surface in
/// the tree declaring an HDR transfer function is what the window shows.
fn shows_hdr(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
) -> bool {
    use smithay::wayland::compositor::{with_surface_tree_downward, TraversalAction};

    let mut hdr = false;
    with_surface_tree_downward(
        surface,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |_, states, _| {
            if !hdr
                && crate::color_management::is_hdr(viewport_vulkan::color::description_in(states))
            {
                hdr = true;
            }
        },
        |_, _, _| true,
    );
    hdr
}

/// The scaled-window fallback: which output a scaled window still claims.
///
/// A window the shell draws at a scale — an overview thumbnail, a solar orbit —
/// is not on the plane, and its rectangle is the cell it was shrunk into rather
/// than a screen. What it covers is the screen this code already switched for
/// it: without that, opening the overview put a running game's screen back into
/// SDR and closing it switched it on again, two atomic commits each way for a
/// window that never left its screen.
///
/// Cut out of `sync_auto_hdr` so the fallback can be pinned without a
/// compositor: the window's own view id and the record of what this code
/// switched are all the decision asks for.
fn scaled_output_of(tracked: &std::collections::HashMap<String, u32>, id: u32) -> Option<String> {
    tracked
        .iter()
        .find(|(_, owner)| **owner == id)
        .map(|(name, _)| name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mapped, visible, fullscreen window on a screen that can take HDR,
    /// whose content says HDR. Each test starts here and takes one fact away.
    fn claiming(id: u32, output: &str) -> AutoHdrView {
        AutoHdrView {
            id,
            mapped: true,
            minimized: false,
            visible: true,
            fullscreen: true,
            output: Some(output.to_owned()),
            capable: true,
            content_hdr: true,
        }
    }

    fn tracked(pairs: &[(&str, u32)]) -> std::collections::HashMap<String, u32> {
        pairs
            .iter()
            .map(|(name, id)| ((*name).to_owned(), *id))
            .collect()
    }

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (width, height).into())
    }

    /// Two 1920x1080 screens side by side, which is the shape a switch aimed at
    /// the wrong one is easiest to see in.
    fn screens() -> Vec<(String, Rectangle<i32, Logical>)> {
        vec![
            ("DP-1".to_owned(), rect(0, 0, 1920, 1080)),
            ("DP-2".to_owned(), rect(1920, 0, 1920, 1080)),
        ]
    }

    /// The finding this test was written for: a window with a piece of the
    /// desktop beside it claims no screen. Its centre is on DP-1, which is all
    /// the old lookup asked, so a tiled window switched the screen it sat on.
    #[test]
    fn a_window_that_does_not_fill_a_screen_claims_none_of_it() {
        assert_eq!(
            filled_output(rect(560, 240, 800, 600), screens().into_iter()),
            None,
            "800x600 in the middle of DP-1 covers neither screen"
        );
        // One pixel short is not covering it either: the switch is for a window
        // drawn over the whole screen, and a border or a bar is exactly the
        // case where the screen is not the window's to switch.
        assert_eq!(
            filled_output(rect(0, 0, 1920, 1079), screens().into_iter()),
            None
        );
        assert_eq!(
            filled_output(rect(0, 0, 1919, 1080), screens().into_iter()),
            None
        );
    }

    #[test]
    fn a_window_filling_a_screen_claims_that_one() {
        assert_eq!(
            filled_output(rect(0, 0, 1920, 1080), screens().into_iter()).as_deref(),
            Some("DP-1")
        );
        assert_eq!(
            filled_output(rect(1920, 0, 1920, 1080), screens().into_iter()).as_deref(),
            Some("DP-2")
        );
    }

    /// A fullscreen client that will not resize, or one whose decorations reach
    /// past the screen, still covers it: the question is whether the screen is
    /// filled, not whether the rectangle is exactly the screen's.
    #[test]
    fn a_window_larger_than_its_screen_still_claims_it() {
        assert_eq!(
            filled_output(rect(-8, -8, 1936, 1096), screens().into_iter()).as_deref(),
            Some("DP-1")
        );
        assert_eq!(
            filled_output(rect(0, 0, 3840, 1080), screens().into_iter()).as_deref(),
            Some("DP-2"),
            "across both screens, the one it is centred on is the one named"
        );
    }

    #[test]
    fn a_fullscreen_hdr_window_claims_the_output_it_covers() {
        assert_eq!(claiming(7, "DP-1").claim(), Some(("DP-1", 7)));
        let plan = auto_hdr_plan(true, [claiming(7, "DP-1")], &tracked(&[]), |_| false);
        assert_eq!(plan.engage, vec![("DP-1".to_owned(), 7)]);
        assert!(plan.release.is_empty());
    }

    #[test]
    fn a_window_that_declares_only_sdr_claims_nothing() {
        let mut view = claiming(7, "DP-1");
        view.content_hdr = false;
        assert_eq!(view.claim(), None);
        let plan = auto_hdr_plan(true, [view], &tracked(&[]), |_| false);
        assert!(plan.engage.is_empty(), "SDR content needs no switch");
        assert!(plan.release.is_empty());
    }

    #[test]
    fn a_windowed_hdr_client_claims_nothing() {
        let mut view = claiming(7, "DP-1");
        view.fullscreen = false;
        assert_eq!(view.claim(), None);
        assert!(
            auto_hdr_plan(true, [view], &tracked(&[]), |_| false)
                .engage
                .is_empty(),
            "only a window covering the whole output is what the switch is for"
        );
    }

    #[test]
    fn a_hidden_minimised_or_unmapped_window_claims_nothing() {
        let mut hidden = claiming(7, "DP-1");
        hidden.visible = false;
        let mut minimised = claiming(7, "DP-1");
        minimised.minimized = true;
        let mut unmapped = claiming(7, "DP-1");
        unmapped.mapped = false;
        for view in [hidden, minimised, unmapped] {
            assert_eq!(view.claim(), None);
            assert!(auto_hdr_plan(true, [view], &tracked(&[]), |_| false)
                .engage
                .is_empty());
        }
    }

    #[test]
    fn a_screen_that_cannot_do_hdr_is_not_claimed() {
        let mut sdr_screen = claiming(7, "DP-1");
        sdr_screen.capable = false;
        assert_eq!(sdr_screen.claim(), None);

        let mut nowhere = claiming(7, "DP-1");
        nowhere.output = None;
        assert_eq!(nowhere.claim(), None);

        for view in [sdr_screen, nowhere] {
            assert!(auto_hdr_plan(true, [view], &tracked(&[]), |_| false)
                .engage
                .is_empty());
        }
    }

    /// The whole point: a display somebody put in HDR by hand is left alone,
    /// and closing the window afterwards does not take it back out — it was
    /// never recorded, so there is nothing of ours to restore.
    #[test]
    fn an_output_already_in_hdr_by_hand_is_never_reverted() {
        let hand_hdr = |name: &str| name == "DP-1";

        let while_open = auto_hdr_plan(true, [claiming(7, "DP-1")], &tracked(&[]), hand_hdr);
        assert!(
            while_open.engage.is_empty(),
            "a screen already in HDR must not be switched again"
        );
        assert!(while_open.release.is_empty());

        let after_close = auto_hdr_plan(true, [], &tracked(&[]), hand_hdr);
        assert!(
            after_close.release.is_empty(),
            "a switch this code did not make is not undone when the window goes"
        );

        // Even the setting being turned off leaves it alone: the record is
        // empty, so there is nothing here to give back.
        let setting_off = auto_hdr_plan(false, [], &tracked(&[]), hand_hdr);
        assert!(setting_off.release.is_empty());
    }

    #[test]
    fn a_window_that_moves_switches_the_new_screen_and_gives_back_the_old() {
        // View 7 was fullscreen on DP-1 and this code switched it; it is now
        // fullscreen on DP-2.
        let plan = auto_hdr_plan(
            true,
            [claiming(7, "DP-2")],
            &tracked(&[("DP-1", 7)]),
            |name| name == "DP-1",
        );
        assert_eq!(plan.release, vec!["DP-1".to_owned()]);
        assert_eq!(plan.engage, vec![("DP-2".to_owned(), 7)]);
    }

    #[test]
    fn turning_auto_hdr_off_gives_back_what_it_switched() {
        let plan = auto_hdr_plan(
            false,
            [claiming(7, "DP-1")],
            &tracked(&[("DP-1", 7)]),
            |name| name == "DP-1",
        );
        assert_eq!(plan.release, vec!["DP-1".to_owned()]);
        assert!(
            plan.engage.is_empty(),
            "switching the setting off must not switch anything on"
        );
    }

    #[test]
    fn a_screen_this_code_already_switched_is_not_switched_again() {
        let plan = auto_hdr_plan(
            true,
            [claiming(9, "DP-1")],
            &tracked(&[("DP-1", 7)]),
            |name| name == "DP-1",
        );
        assert!(plan.engage.is_empty(), "already in HDR for this window");
        assert!(
            plan.release.is_empty(),
            "the window has not left its screen"
        );
    }

    /// A different fullscreen HDR window taking over a screen this code
    /// already switched needs no new switch — but the record has to name the
    /// new window, or the scaled fallback in `sync_auto_hdr` cannot find the
    /// screen when the new window is drawn scaled in the overview and HDR is
    /// dropped for a window that never left its screen.
    #[test]
    fn a_new_claiming_view_inherits_the_screen_already_switched() {
        let plan = auto_hdr_plan(
            true,
            [claiming(9, "DP-1")],
            &tracked(&[("DP-1", 7)]),
            |name| name == "DP-1",
        );
        assert!(plan.engage.is_empty(), "already in HDR, no switch owed");
        assert!(plan.release.is_empty(), "the screen is still claimed");
        assert_eq!(
            plan.adopt,
            vec![("DP-1".to_owned(), 9)],
            "the decision hands the record to the claiming view"
        );

        let mut recorded = tracked(&[("DP-1", 7)]);
        let mut calls = 0;
        apply_auto_hdr_plan(plan, &mut recorded, |_: &str, _: bool| {
            calls += 1;
            Ok(())
        });
        assert_eq!(calls, 0, "adopting the screen touches no connector");
        assert_eq!(
            recorded,
            tracked(&[("DP-1", 9)]),
            "the record names the claiming view, not the one it replaced"
        );
        assert_eq!(
            scaled_output_of(&recorded, 9),
            Some("DP-1".to_owned()),
            "the scaled fallback finds the screen for the new view"
        );
        assert_eq!(scaled_output_of(&recorded, 7), None);

        // The view already recorded hands nothing over.
        let same = auto_hdr_plan(
            true,
            [claiming(7, "DP-1")],
            &tracked(&[("DP-1", 7)]),
            |_| true,
        );
        assert!(
            same.adopt.is_empty() && same.engage.is_empty() && same.release.is_empty(),
            "the recorded owner reclaiming its screen has nothing to hand over"
        );
    }

    #[test]
    fn two_fullscreen_windows_on_one_screen_claim_it_once() {
        let plan = auto_hdr_plan(
            true,
            [claiming(7, "DP-1"), claiming(9, "DP-1")],
            &tracked(&[]),
            |_| false,
        );
        assert_eq!(plan.engage.len(), 1);
        assert_eq!(plan.engage[0].0, "DP-1");
        assert!(plan.release.is_empty());
    }

    /// The truth table above is only worth its lines if the loop runs it. What
    /// a turn does with a plan is pinned behaviourally below; `sync_auto_hdr`
    /// itself cannot be driven here — every switch needs a card and a panel,
    /// and the gather needs the drm backend's `udev` — so the loop is checked
    /// for the one thing no test can see: that it takes its decision from the
    /// helper and hands the plan to the function the tests pin, instead of
    /// holding a second copy of the loops.
    #[test]
    fn the_decision_tested_here_is_the_one_sync_auto_hdr_makes() {
        let source = include_str!("auto_hdr.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn sync_auto_hdr")
            .expect("sync_auto_hdr in the source");
        let rest = &source[start..];
        let end = rest
            .find("\n    /// The output this view's rectangle covers")
            .unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("auto_hdr_plan("),
            "the loop's turn has to take its decision from the helper the tests pin"
        );
        assert!(
            body.contains("window_covers_output("),
            "the loop must skip on the same fullscreen gate the tests pin, not a second copy"
        );
        assert!(
            !body.contains("wants_fullscreen() &&"),
            "the fullscreen test belongs to the helper, not to a second copy in the loop"
        );
        assert!(
            body.contains("apply_auto_hdr_plan(plan"),
            "the plan has to be carried out by the function the tests drive"
        );
        assert!(
            !body.contains("plan.engage") && !body.contains("plan.release"),
            "the switch loops belong to the helper, so there is one copy of them"
        );
        assert!(
            body.contains("view.is_fullscreen()"),
            "the loop reads the state the client has acknowledged, not the one it asked for"
        );
        assert!(
            !body.contains("wants_fullscreen"),
            "the pending state is true from the moment a client asks: the output named \
             from it is the one the window is about to leave"
        );
        assert!(
            body.contains("output_filled_by(view.box_)"),
            "the screen a view claims is the one its whole rectangle covers, and the loop \
             has to resolve it with the rule the tests above pin"
        );
        assert!(
            body.contains("self.retry_auto_hdr()"),
            "a refused switch has to put the turn back on the clock; clearing the \
             flag with nothing setting it again was the bug"
        );
        assert!(
            body.contains("self.auto_hdr_retries = 0"),
            "a turn that refuses nothing has to end the retry run"
        );
    }

    /// The wait has to be worth arming: quick enough to catch a connector that
    /// was busy for a moment, paced rather than per-turn so it does not hammer
    /// a display, and over — a permanent refusal (a renderer with no colour
    /// pipeline, colour management off) would otherwise be retried, with a
    /// warning each time, for the rest of the session.
    #[test]
    fn the_retry_run_is_quick_at_first_bounded_and_ends() {
        let first = retry_delay(0).expect("a first retry");
        assert!(
            first < std::time::Duration::from_secs(1),
            "a refusal that was a busy connector clears in a moment: {first:?}"
        );
        assert!(retry_delay(1).unwrap() > first, "the waits grow");
        assert!(
            retry_delay(2).unwrap() > retry_delay(1).unwrap(),
            "the waits grow"
        );
        for attempt in 5..AUTO_HDR_RETRIES {
            assert_eq!(
                retry_delay(attempt).unwrap(),
                RETRY_DELAY_MAX,
                "the last waits are capped, not minutes"
            );
        }
        assert_eq!(retry_delay(AUTO_HDR_RETRIES), None, "the run ends");
        assert_eq!(retry_delay(AUTO_HDR_RETRIES + 100), None, "and stays ended");

        // Long enough for a modeset to finish, short enough that a screen is
        // not left switching itself back and forth — or woken — for minutes.
        let total: std::time::Duration = (0..AUTO_HDR_RETRIES).filter_map(retry_delay).sum();
        assert!(total >= std::time::Duration::from_secs(10), "{total:?}");
        assert!(total <= std::time::Duration::from_secs(30), "{total:?}");
    }

    /// The attempts are counted, so a run cannot go on forever, and a turn that
    /// owes nothing ends it. The harness is the one the screencast tests use; a
    /// display is only there because the constructor wants one.
    #[test]
    fn a_refused_switch_puts_itself_back_on_the_clock() {
        let (mut event_loop, mut state) = dispatchable_state();

        // What `sync_auto_hdr` does for a release the connector refused.
        state.retry_auto_hdr();
        assert!(
            state.auto_hdr_watch,
            "a refused switch is owed another attempt, and a failed commit is \
             not a window change that would ask for one"
        );
        assert_eq!(state.auto_hdr_retries, 1);

        // A second refusal before the deadline must not book a second attempt
        // for the one that is owed.
        state.retry_auto_hdr();
        assert_eq!(state.auto_hdr_retries, 1, "the timer is not armed twice");

        // The deadline has to wake the loop: the bug is a panel that stays in
        // HDR because nothing runs again, so an arming that never fires is no
        // fix. A calloop timer wheel entry is skipped by GLib's poll.
        for _ in 0..40 {
            event_loop
                .dispatch(Some(std::time::Duration::from_millis(25)), &mut state)
                .expect("dispatch");
            if state.auto_hdr_pending {
                break;
            }
        }
        assert!(
            state.auto_hdr_pending,
            "the retry has to ask the ordinary loop turn to look again"
        );
        assert!(
            !state.auto_hdr_watch,
            "and the timer that fired is not still armed"
        );
    }

    #[test]
    fn a_decided_turn_switches_the_screens_it_decided_on() {
        // The plan the table above produces for a window that moved screens.
        let plan = auto_hdr_plan(
            true,
            [claiming(7, "DP-2")],
            &tracked(&[("DP-1", 7)]),
            |name| name == "DP-1",
        );
        let mut calls = Vec::new();
        let mut recorded = tracked(&[("DP-1", 7)]);
        let applied = apply_auto_hdr_plan(plan, &mut recorded, |name: &str, enabled: bool| {
            calls.push((name.to_owned(), enabled));
            Ok(())
        });

        assert_eq!(
            calls,
            vec![("DP-1".to_owned(), false), ("DP-2".to_owned(), true)],
            "the screen given back goes first, and both decisions reach the switch"
        );
        assert_eq!(
            recorded,
            tracked(&[("DP-2", 7)]),
            "the record follows what this code switched"
        );
        assert_eq!(applied.engaged, vec![("DP-2".to_owned(), 7)]);
        assert!(applied.release_failed.is_empty() && applied.engage_failed.is_empty());
    }

    #[test]
    fn a_switch_that_fails_keeps_the_record_and_is_reported() {
        // Giving a screen back failed: the entry has to stay, or the next turn
        // never retries and the panel stays in HDR.
        let plan = auto_hdr_plan(false, [], &tracked(&[("DP-1", 7)]), |_| false);
        let mut recorded = tracked(&[("DP-1", 7)]);
        let applied = apply_auto_hdr_plan(plan, &mut recorded, |_: &str, _: bool| {
            anyhow::bail!("the connector refused")
        });
        assert_eq!(
            recorded,
            tracked(&[("DP-1", 7)]),
            "a screen still to be given back stays ours"
        );
        assert_eq!(applied.release_failed.len(), 1);
        assert_eq!(applied.release_failed[0].0, "DP-1");
        assert!(
            applied.release_failed[0]
                .1
                .contains("the connector refused"),
            "the reason is carried for the log: {:?}",
            applied.release_failed[0].1
        );

        // And switching one on failed: nothing is recorded, so the next turn
        // tries again instead of believing the screen is already in HDR.
        let plan = auto_hdr_plan(true, [claiming(7, "DP-1")], &tracked(&[]), |_| false);
        let mut recorded = tracked(&[]);
        let applied = apply_auto_hdr_plan(plan, &mut recorded, |_: &str, _: bool| {
            anyhow::bail!("the connector refused")
        });
        assert!(
            recorded.is_empty(),
            "a screen this code did not switch is not ours to give back"
        );
        assert!(applied.engaged.is_empty());
        assert_eq!(applied.engage_failed.len(), 1);
        assert_eq!(applied.engage_failed[0].0, "DP-1");
        assert_eq!(applied.engage_failed[0].1, 7);
    }

    #[test]
    fn a_turn_with_nothing_to_do_switches_nothing() {
        let plan = auto_hdr_plan(true, [], &tracked(&[]), |_| false);
        let mut recorded = tracked(&[]);
        let mut calls = 0;
        let applied = apply_auto_hdr_plan(plan, &mut recorded, |_: &str, _: bool| {
            calls += 1;
            Ok(())
        });
        assert_eq!(
            calls, 0,
            "a plan that decided nothing must touch no connector"
        );
        assert_eq!(applied, AutoHdrApplied::default());
    }

    /// The switch belongs to the turn *before* the frame it changes.
    ///
    /// `set_hdr` records the new state in the output surface's `hdr` flag, and
    /// `udev::render` takes the description it converts into from that flag —
    /// so the frame composed in a turn is composed for whatever the flag said
    /// when the render ran. The sync used to run after `render_if_needed`,
    /// which left a frame composed for the old description queued while the
    /// connector had already been switched: one frame scanned out through a
    /// colour space it was not drawn for, at each transition. Checked against
    /// the loop's source because making the switch needs a card and a panel.
    #[test]
    fn the_switch_is_made_before_the_frame_that_scans_it_out() {
        let source = include_str!("../main.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let sync = source
            .find("state.sync_auto_hdr();")
            .expect("the loop's auto-HDR sync");
        let render = source
            .find("state.render_if_needed();")
            .expect("the loop's frame");
        assert!(
            sync < render,
            "the auto-HDR sync must run before render_if_needed: a switch made \
             after the frame leaves that frame composed for the old description \
             and scanned out through the new colour space"
        );
    }

    #[test]
    fn a_spent_retry_run_arms_nothing_and_a_clean_turn_ends_it() {
        let (_event_loop, mut state) = dispatchable_state();

        // Spent: no attempt left. A permanent refusal — a renderer with no
        // colour pipeline, colour management off — is not asked for for ever.
        state.auto_hdr_retries = AUTO_HDR_RETRIES;
        state.retry_auto_hdr();
        assert!(!state.auto_hdr_watch, "a spent run arms nothing");

        // A turn that owes nothing is the end of the run it belonged to, so the
        // next refusal gets the full set of attempts again.
        state.auto_hdr_retries = 0;
        state.retry_auto_hdr();
        assert!(state.auto_hdr_watch);
        state.sync_auto_hdr();
        assert!(
            !state.auto_hdr_watch,
            "a turn that refuses nothing stops it"
        );
        assert_eq!(state.auto_hdr_retries, 0, "and the next run starts fresh");
    }

    /// The subsurface walk: Wine's driver puts DXVK's swapchain on a subsurface,
    /// so the HDR declaration the claim depends on is on a child, not the
    /// toplevel the gate reads.
    ///
    /// The surfaces are the wayland-server protocol objects of a real client
    /// pair — the tree only exists once a client has made one.
    #[test]
    fn a_subsurface_declaring_hdr_makes_its_window_hdr() {
        use smithay::wayland::compositor::with_states;
        use viewport_vulkan::color::{
            Description as ColourDescription, Primaries, TransferFunction,
        };

        use crate::handlers::test_client::Harness;

        let mut h = Harness::new("auto-hdr-sub");
        let (_id, surface, _xdg_surface, _toplevel, _buffer) =
            h.create_and_map(64, 64, "auto-hdr-sub");
        let wl_toplevel = h
            .state
            .views
            .iter()
            .find(|v| v.mapped)
            .and_then(|v| v.surface())
            .expect("the toplevel surface");
        assert!(
            !shows_hdr(&wl_toplevel),
            "a window that declared nothing says nothing"
        );

        let qh = h.queue.handle();
        let compositor = h.client.compositor.as_ref().expect("compositor").clone();
        let subcompositor = h
            .client
            .subcompositor
            .as_ref()
            .expect("subcompositor")
            .clone();
        let child_surface = compositor.create_surface(&qh, ());
        subcompositor.get_subsurface(&child_surface, &surface, &qh, ());
        h.pump();

        // The child's description is the one the walk reads.
        let pq = ColourDescription {
            primaries: Primaries::BT2020,
            transfer: TransferFunction::Pq,
            ..ColourDescription::default()
        };
        let children = smithay::wayland::compositor::get_children(&wl_toplevel);
        let wl_child = children
            .into_iter()
            .find(|child| child.id() != wl_toplevel.id())
            .expect("the subsurface the client just made");
        with_states(&wl_child, |states| {
            states
                .data_map
                .insert_if_missing_threadsafe(crate::color_management::SurfaceColor::default);
            if let Some(slot) = states
                .data_map
                .get::<crate::color_management::SurfaceColor>()
            {
                if let Ok(mut held) = slot.0.lock() {
                    *held = Some(pq);
                }
            }
        });
        assert!(
            shows_hdr(&wl_toplevel),
            "the HDR declaration is on a child, and the claim has to see it"
        );
        child_surface.destroy();
        h.pump();
    }

    /// The point of the deny: a window matching a `no_auto_hdr` rule never claims
    /// a screen, whatever it declares — by app id, by tag, by title, and only
    /// when the rule actually says true.
    #[test]
    fn a_no_auto_hdr_rule_denies_only_when_it_says_so() {
        let by_app = serde_json::json!([
            {"match": {"app_id": {"equals": "foot"}}, "no_auto_hdr": true}
        ]);
        assert!(no_auto_hdr_denied(Some(&by_app), "foot", "", None));
        assert!(!no_auto_hdr_denied(Some(&by_app), "mpv", "", None));

        let by_tag = serde_json::json!([
            {"match": {"tag": {"equals": "scrubbed"}}, "no_auto_hdr": true}
        ]);
        assert!(no_auto_hdr_denied(
            Some(&by_tag),
            "foot",
            "",
            Some("scrubbed")
        ));
        assert!(!no_auto_hdr_denied(
            Some(&by_tag),
            "foot",
            "",
            Some("other")
        ));

        let by_title = serde_json::json!([
            {"match": {"title": {"equals": "Untitled"}}, "no_auto_hdr": true}
        ]);
        assert!(no_auto_hdr_denied(
            Some(&by_title),
            "foot",
            "Untitled",
            None
        ));
        assert!(!no_auto_hdr_denied(Some(&by_title), "foot", "Game", None));

        // `false` does not deny, and no rule at all does not either.
        let off = serde_json::json!([{"app_id": "foot", "no_auto_hdr": false}]);
        assert!(!no_auto_hdr_denied(Some(&off), "foot", "", None));
        assert!(!no_auto_hdr_denied(None, "foot", "", None));
    }

    /// The scaled fallback: a window drawn scaled claims the screen this code
    /// already switched for it, and only that screen — which is what stops the
    /// overview putting a running game back into SDR.
    #[test]
    fn a_scaled_window_claims_the_screen_already_switched_for_it() {
        let mine = tracked(&[("DP-1", 7)]);
        assert_eq!(scaled_output_of(&mine, 7), Some("DP-1".to_owned()));
        assert_eq!(scaled_output_of(&mine, 9), None);
        let none = tracked(&[]);
        assert_eq!(scaled_output_of(&none, 7), None);
    }

    fn dispatchable_state() -> (
        smithay::reexports::calloop::EventLoop<'static, ViewportState>,
        ViewportState,
    ) {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        // No control socket, for the reason the screencast harness gives: a
        // temp-dir socket path is rejected once it outgrows `sun_path`.
        let state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        (event_loop, state)
    }
}
