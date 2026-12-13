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
    /// The output whose geometry covers this view's centre, if any.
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

    let mut engage: Vec<(String, u32)> = wanted
        .into_iter()
        .filter(|(name, _)| !tracked.contains_key(name) && !output_hdr(name))
        .collect();
    engage.sort();

    AutoHdrPlan { release, engage }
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

        // Asked once per output rather than once per window: it costs a DRM
        // connector read, and a desk full of windows on one screen would
        // otherwise ask the same question for each of them.
        let mut capable_by_output: std::collections::HashMap<String, bool> =
            std::collections::HashMap::new();
        let mut views = Vec::new();
        if enabled {
            for view in self.views.iter() {
                let fullscreen = view.wants_fullscreen();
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
                let Some(output) = self.output_covering(view.box_) else {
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

        // Put back the screens this code switched, now that nothing asks for
        // them any more.
        for name in plan.release {
            match self.set_hdr(&name, false) {
                Ok(()) => {
                    self.auto_hdr.remove(&name);
                }
                Err(e) => {
                    // Keep the tracking entry on failure so the next sync
                    // retries restoring SDR instead of leaving the panel stuck
                    // in HDR indefinitely.
                    tracing::warn!("{name}: could not leave HDR: {e:#}");
                }
            }
        }

        // And switch on the ones that do ask. A screen already in HDR was put
        // there by somebody else, so it is left alone and stays in HDR after
        // the window goes — which is what "only undo what we did" means.
        for (name, id) in plan.engage {
            match self.set_hdr(&name, true) {
                Ok(()) => {
                    tracing::info!(
                        "{name}: HDR for fullscreen view {id} (render.cm_auto_hdr {})",
                        self.cm_auto_hdr
                    );
                    if self.cm_auto_hdr == 2 {
                        tracing::info!(
                            "render.cm_auto_hdr 2 asks for the display's EDID primaries; HDR here is BT.2020"
                        );
                    }
                    self.auto_hdr.insert(name, id);
                }
                Err(e) => tracing::warn!("{name}: could not switch to HDR for view {id}: {e:#}"),
            }
        }
    }

    /// The output whose geometry covers the middle of this box.
    fn output_covering(&self, box_: viewport_ipc::geometry::Box) -> Option<String> {
        let centre: smithay::utils::Point<f64, smithay::utils::Logical> = (
            f64::from(box_.x) + f64::from(box_.width) / 2.0,
            f64::from(box_.y) + f64::from(box_.height) / 2.0,
        )
            .into();
        self.space.outputs().find_map(|output| {
            let geometry = self.space.output_geometry(output)?.to_f64();
            geometry.contains(centre).then(|| output.name())
        })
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
        crate::config::rule_flag(
            self.config.rules.as_ref(),
            "no_auto_hdr",
            &view.app_id(),
            &view.title(),
            view.tag.as_deref(),
        ) == Some(true)
    }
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

    /// The truth table above is only worth its lines if the loop runs it. The
    /// switch itself cannot be made here — it needs a card and a panel — so the
    /// shape of the one function that makes it is checked against the source,
    /// as the frame-barrier and output-power guards do.
    #[test]
    fn the_decision_tested_here_is_the_one_sync_auto_hdr_makes() {
        let source = include_str!("auto_hdr.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source
            .find("pub fn sync_auto_hdr")
            .expect("sync_auto_hdr in the source");
        let rest = &source[start..];
        let end = rest
            .find("\n    /// The output whose geometry")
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
}
