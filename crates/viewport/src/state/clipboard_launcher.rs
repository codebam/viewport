// SPDX-License-Identifier: GPL-3.0-or-later
//
// Clipboard history and launcher query/launch handling.

use super::*;

impl ViewportState {
    /// Read whatever is on the clipboard now, for the history.
    ///
    /// Called from an idle rather than from the selection handler, because
    /// smithay runs that handler before it stores the new selection: asking
    /// the seat inside it hands back the *previous* client's data. See
    /// `SelectionHandler::new_selection` in `handlers`.
    ///
    /// The `source` is the one `new_selection` was handed, not whatever the
    /// seat holds when this runs: asking the seat here loses the first of
    /// two rapid copies and fails against the compositor's own offer after a
    /// picker paste in between.
    pub fn capture_clipboard(
        &mut self,
        mime: String,
        source: smithay::wayland::selection::SelectionSource,
    ) {
        // Asked for on an idle, so the lock can have fallen between the
        // copy and this turn on the loop. The guard in `new_selection`
        // only covered the announcement; without this one the read still
        // asked the client for its text and put it in the history behind
        // the lock screen.
        if self.locked || !self.clipboard.enabled() {
            return;
        }
        // A pipe: the client fills the write end, a thread reads this one.
        // Both ends run on another process's schedule, which is why neither is
        // touched on the compositor's thread.
        let (read, write) = match smithay::reexports::rustix::pipe::pipe() {
            Ok(pair) => pair,
            Err(e) => {
                tracing::warn!("no pipe for the clipboard: {e}");
                return;
            }
        };
        if let Err(e) = source.send_on_source(mime, write) {
            // The client that owned it has gone in the meantime, or offered a
            // type it will not actually send. Neither is worth more than a
            // debug line: the next copy is another chance.
            tracing::debug!("could not ask for the selection: {e}");
            return;
        }
        self.clipboard.capture(read);
    }

    /// Read back a copy an X client just made, for the history.
    ///
    /// The bytes live in the X client's connection, so the read goes through
    /// the window manager's `send_selection` — the same path a Wayland paste
    /// of an X-owned selection takes — and the answer lands in `record` like
    /// any other copy, dedupe and paste-mark rules included. On the idle,
    /// like `capture_clipboard`, so the X side has finished taking the
    /// selection before it is asked for its data.
    pub fn capture_x11_clipboard(&mut self, mime: String) {
        // Nothing is read for a history that is off, or behind the lock
        // screen. The claim itself still
        // stands — the X client owns the selection and a Wayland paste reads
        // through it — but there is no reason to fetch the bytes into memory
        // nobody asked to keep.
        if self.locked || !self.clipboard.enabled() {
            return;
        }
        let (read, write) = match smithay::reexports::rustix::pipe::pipe() {
            Ok(pair) => pair,
            Err(e) => {
                tracing::warn!("no pipe for the clipboard: {e}");
                return;
            }
        };
        self.loop_handle.insert_idle(move |state| {
            // Asked again on the turn the read would run: the idle was posted
            // in the frame the copy arrived, and the history can be turned off
            // or the session locked before it gets here. A read then would put
            // the text in memory behind a lock screen, or after the person
            // emptied the history — and `send_selection` takes the one-shot X
            // selection as it reads, so the next paste of it would find
            // nothing there.
            if state.locked || !state.clipboard.enabled() {
                return;
            }
            let Some(xwm) = state.xwm.as_mut() else {
                return;
            };
            if let Err(e) = xwm.send_selection(
                smithay::wayland::selection::SelectionTarget::Clipboard,
                mime,
                write,
            ) {
                tracing::debug!("could not ask Xwayland for the selection: {e}");
                return;
            }
            state.clipboard.capture(read);
        });
    }

    /// Tell the shell what the clipboard history holds.
    ///
    /// Sent whole, whenever it changes and whenever a picker asks: it is a
    /// short list drawn in one pass, and a shell that reconciled adds against
    /// removes would be doing bookkeeping to save a message sent when somebody
    /// presses copy.
    ///
    /// Each entry is a preview rather than its whole text — see
    /// [`crate::clipboard::PREVIEW_BYTES`] for why a picker is not given the
    /// rest: the entries here are the ones `clipboard.paste` names, and the
    /// text behind them never leaves this side until it is pasted.
    pub fn notify_clipboard(&mut self) {
        let event = self.clipboard_history_event();
        self.notify(&event);
    }

    /// Answer one `clipboard.query` asker with the history, on its own
    /// connection instead of broadcasting it to the shell and every
    /// subscriber.
    pub fn answer_clipboard(&mut self, client: u64) {
        let event = self.clipboard_history_event();
        self.answer(client, &event);
    }

    fn clipboard_history_event(&self) -> viewport_ipc::Event {
        let entries = self.clipboard.preview_entries();
        viewport_ipc::Event::ClipboardHistory { entries }
    }

    /// Offer the entry the history has just moved to the top, with the
    /// compositor as the selection's owner.
    ///
    /// This is the whole point of keeping a history: the application that
    /// copied something may have exited hours ago, and a Wayland selection
    /// lives only as long as the client offering it. Owning it here means the
    /// compositor answers when a client pastes — see `send_selection` in
    /// `handlers`. It also takes the selection back from a remote desktop
    /// session that was holding it, so a remote paste reads this entry rather
    /// than the selection that session copied.
    pub fn offer_clipboard(&mut self) {
        // Offering announces the entry to Xwayland and to a remote desktop
        // session as well as to the seat. Behind the lock screen none of
        // that may move: `ClipboardPaste` is refused there at the IPC gate,
        // and this is the same refusal at the point the announcement is
        // made, for the remote-desk path that reaches here another way.
        if self.locked {
            return;
        }
        use smithay::wayland::selection::data_device::set_data_device_selection;
        let dh = self.display_handle.clone();
        let mimes = crate::clipboard::offered_mimes();
        set_data_device_selection(
            &dh,
            &self.seat,
            mimes.clone(),
            crate::clipboard::Owner::History,
        );
        // The offer serves the entry a picker moved, and the mark that names it
        // now lives as long as this offer: a copy read back later no longer
        // retires it (see `Clipboard::record`), so an offer that carries a
        // different text — one a remote session copied — has to spend it here.
        self.clipboard.offer_made();
        // And the same news to Xwayland, which holds the X11 selection on this
        // end's behalf. A selection the compositor sets itself goes around
        // `SelectionHandler::new_selection`, so this is the only place that
        // can say so — and without it a paste out of the history reaches
        // Wayland clients and no X11 client at all, because as far as the X
        // side is concerned nobody ever took the clipboard.
        //
        // Recorded as well as announced, and recorded first: an entry picked
        // before Xwayland is ready has no window manager to hear it, and is
        // what `announce_selection_to_xwayland` says again once there is one.
        self.selection_offers.record(
            smithay::wayland::selection::SelectionTarget::Clipboard,
            Some(mimes.clone()),
        );
        if let Some(xwm) = self.xwm.as_mut() {
            if let Err(e) = xwm.new_selection(
                smithay::wayland::selection::SelectionTarget::Clipboard,
                Some(mimes.clone()),
            ) {
                tracing::warn!("could not hand the clipboard history to Xwayland: {e}");
            }
        }
        self.deliver_xwayland_selection();
        crate::screencast::remote::local_selection_changed(mimes);
    }

    /// Write the selection announcement just made straight to Xwayland.
    ///
    /// `X11Wm::new_selection` only queues a `SetSelectionOwner` request on
    /// the connection; otherwise it sits in Xwayland's write buffer, which
    /// its event thread flushes only when an X event wakes it, until
    /// unrelated X traffic flushes it — so an immediate X paste reads empty
    /// or stale. For an offer that is an X11 application that cannot see
    /// the selection yet; after a retraction it is a clipboard still owned
    /// by a claimant with nothing behind it — measured as the X selection
    /// naming this end's window 1s after a forget, and gone only once a new
    /// X window was mapped. Flushing is a write, not a wait: it never
    /// blocks on a reply (the property read that makes the server answer,
    /// `get_randr_primary_output`, changes nothing), so a wedged Xwayland
    /// cannot freeze input the way the synchronous randr round-trip this
    /// replaced could (three `reply()`s on the compositor thread).
    pub(crate) fn deliver_xwayland_selection(&mut self) {
        let Some(xwm) = self.xwm.as_mut() else { return };
        if let Err(e) = xwm.flush_selections() {
            tracing::debug!("flushing the selection to Xwayland failed: {e}");
        }
    }

    /// Withdraw the compositor's own offer once the history has nothing left
    /// to serve.
    ///
    /// Forgetting the entry a paste came from — or clearing the history, or
    /// turning it off — takes the text out of memory. The offer made from it
    /// stays where it was unless it is taken back here: the seat keeps
    /// advertising the six text mimes it was offered with, Xwayland keeps
    /// routing X11 pastes at this end, and every paste lands on an offer whose
    /// answer is silence. A client that asked to paste then waits for bytes
    /// nobody will write until its deadline, which is worse than an empty
    /// clipboard — an empty one it can detect.
    ///
    /// Only the compositor's own offer is this end's to withdraw; see
    /// `crate::clipboard::retract_needed`.
    pub fn retract_clipboard(&mut self) {
        use smithay::wayland::selection::data_device::{
            clear_data_device_selection, current_data_device_selection_userdata,
        };

        let holder = {
            let user = current_data_device_selection_userdata(&self.seat);
            crate::clipboard::Holder::of(user.as_deref())
        };
        if !crate::clipboard::retract_needed(holder, &self.clipboard) {
            return;
        }
        let dh = self.display_handle.clone();
        clear_data_device_selection(&dh, &self.seat);
        // And the same news to Xwayland, which holds the X11 selection on this
        // end's behalf: an owner that keeps answering with types it has
        // nothing behind is the other half of the same lie. `None` is how a
        // source giving the selection up arrives, and it clears the X11
        // selection owner only if that owner is still this end's window.
        if let Some(xwm) = self.xwm.as_mut() {
            if let Err(e) = xwm.new_selection(
                smithay::wayland::selection::SelectionTarget::Clipboard,
                None,
            ) {
                tracing::warn!("could not retract the clipboard from Xwayland: {e}");
            }
        }
        // The recorded offer goes with it, and before the round-trip below: a
        // selection given up is what `Offers` keeps `None` for, so an Xwayland
        // that starts after this does not say the withdrawn offer again
        // (`announce_selection_to_xwayland`) on behalf of a clipboard the
        // history no longer holds.
        self.selection_offers.record(
            smithay::wayland::selection::SelectionTarget::Clipboard,
            None,
        );
        self.deliver_xwayland_selection();
    }

    /// Forget one entry, or the whole history, and take the offer back with it.
    ///
    /// The two belong together: a forget that leaves the offer standing is a
    /// clipboard that advertises text it no longer has. Nothing here touches a
    /// selection somebody else owns — see `retract_clipboard`.
    pub fn forget_clipboard(&mut self, id: Option<u32>) {
        match id {
            Some(id) => {
                self.clipboard.remove(id);
            }
            // Everything, which is what somebody asks for after copying a
            // password.
            None => self.clipboard.clear(),
        }
        self.retract_clipboard();
    }

    /// How much the history keeps, applied now rather than at the next start.
    ///
    /// Lowering it drops the oldest entries and zero empties it, so the offer
    /// is re-checked here for the same reason forgetting one re-checks it.
    /// The shell is told the new history for the same reason a forget tells
    /// it: without the message the picker keeps drawing rows for entries that
    /// are gone, and each of those pastes to nothing. Telling it is also what
    /// a reload does — the config is applied on every load rather than only at
    /// the control socket — so writing this whole here is what keeps the two
    /// paths from disagreeing about what the shell was shown.
    pub fn set_clipboard_limit(&mut self, limit: usize) {
        self.clipboard.set_limit(limit);
        self.retract_clipboard();
        self.notify_clipboard();
    }

    /// The largest list the launcher answers with.
    ///
    /// A row is a name and an icon, and a desktop with four hundred
    /// applications is not a list somebody scrolls — it is a filter waiting to
    /// be typed.
    const LAUNCHER_LIMIT: usize = 96;

    /// The applications the launcher can start, filtered, as the shell draws
    /// them.
    ///
    /// Scanned off this thread and cached briefly: keystrokes filter one
    /// snapshot, while a package installed during the session appears on the
    /// next refresh after the short cache deadline. What happens here is the
    /// posting of the question; the answer comes back through the loop like
    /// any other message, to `launcher_apply`. The filter is the shell's text, matched
    /// case-insensitively against the name, what the entry says it is for,
    /// and the command it runs — a binary name typed into the field finds its
    /// entry — and against the app_id a token is minted under; absent is the
    /// whole list.
    ///
    /// The query answers with a generation, the number of queries the
    /// compositor has answered, and `launcher.launch` carries it back: a
    /// launch naming a generation the compositor has moved past is a row from
    /// a list the query that replaced it has not answered yet.
    pub fn launcher_query(&mut self, filter: Option<String>) {
        self.launcher_generation += 1;
        let query = crate::launcher::Query {
            generation: self.launcher_generation,
            filter,
            theme: self.icon_theme.clone(),
            limit: Self::LAUNCHER_LIMIT,
        };
        if self.launcher_scan.online() {
            self.launcher_scan.ask(query);
        } else {
            // No thread to ask. Answered here, then: the blocking path this
            // used to be always, kept for the session where the thread would
            // not start. Its icon resolutions are thrown away when the query
            // ends, which a working scanner never throws away — but a session
            // without the thread is already the degraded one.
            let dirs = crate::launcher::directories();
            let desktop = crate::launcher::current_desktop();
            let desktop: Vec<&str> = desktop.iter().map(String::as_str).collect();
            let mut icons = std::collections::HashMap::new();
            let answer = crate::launcher::answer(&query, &dirs, &desktop, &mut icons);
            self.launcher_apply(answer);
        }
    }

    /// Apply a finished scan: the list a launch will be naming into, and the
    /// rows the shell draws.
    ///
    /// Arrives on the loop from the scanner thread. An answer older than the
    /// newest query is dropped rather than drawn — the keystrokes kept coming
    /// while it was being built, and the shell wants the last word, not the
    /// first. They are answered in order, so this only ever passes over a
    /// list a later query has already superseded.
    pub fn launcher_apply(&mut self, answer: crate::launcher::Answer) {
        if answer.generation != self.launcher_generation {
            return;
        }
        // What `launcher.launch` will be naming an index into.
        self.launcher_list = answer.rows.iter().map(|row| row.app.clone()).collect();
        let apps = answer
            .rows
            .iter()
            .enumerate()
            .map(|(id, row)| viewport_ipc::event::LauncherApp {
                id: id as u32,
                name: row.app.name.clone(),
                icon: row.icon.clone(),
                detail: row.app.detail.clone(),
            })
            .collect();
        self.notify(&viewport_ipc::Event::LauncherList {
            generation: self.launcher_generation,
            apps,
        });
    }

    /// Start the application the picker's highlighted row named.
    ///
    /// The process is handed an xdg-activation token minted for it, so the
    /// window that appears opens focused rather than behind whatever the user
    /// moved on to — the launcher knows where the window is going, because it
    /// is the thing that asked for it, and the token is how it says so.
    ///
    /// `generation` is the list the row came from. The picker sends a query
    /// on every keystroke and does not wait for the answer before it lets the
    /// user press Enter, so the list a row is drawn from may already have
    /// been replaced by the time the launch lands: an `id` from the old list
    /// is almost always in range of the new one, and that is how the wrong
    /// application starts. A launch that names a generation the compositor
    /// has moved past is refused.
    pub fn launcher_launch(&mut self, id: u32, generation: u64) {
        if generation != self.launcher_generation {
            self.notify(&viewport_ipc::Event::Error {
                context: "launcher.launch".to_owned(),
                message: format!("the list {generation} is no longer the one on screen"),
            });
            return;
        }
        let Some(app) = self.launcher_list.get(id as usize).cloned() else {
            // An `id` from a list the next query replaced. The picker is
            // closing either way; the error is for the log and for a script.
            self.notify(&viewport_ipc::Event::Error {
                context: "launcher.launch".to_owned(),
                message: format!("no such application {id}"),
            });
            return;
        };

        // A token nobody presented in a minute is not one an application is
        // still coming back with. Pruned here, on the way out, rather than on
        // a timer the event loop would have to run.
        self.xdg_activation_state
            .retain_tokens(|_, data| data.timestamp.elapsed() < std::time::Duration::from_secs(60));
        let (token, _) = self.xdg_activation_state.create_external_token(Some(
            smithay::wayland::xdg_activation::XdgActivationTokenData {
                app_id: Some(app.app_id.clone()),
                ..Default::default()
            },
        ));
        let token = token.as_str().to_owned();

        // `Terminal=true` is run in the terminal `Mod4+Return` opens, the way
        // an external menu does it: the entry names the program, the session
        // names the window it runs in. The terminal is the session's command
        // line, bare — it may be more than one word, and a quote is what
        // makes the shell look for a binary of the whole line's literal name.
        let command = if app.terminal {
            format!("{} -e {}", self.terminal, app.exec)
        } else {
            app.exec
        };
        // The cursor pair goes with it, as this session draws it now rather
        // than as the environment said when the compositor started: a reload
        // that changed the theme no longer writes environ behind the worker
        // threads' backs, so the child is told here instead of inheriting.
        // DISPLAY with it, for the same reason: Xwayland reports ready long
        // after this process started, and environ is not written then either.
        let mut extra = vec![
            ("XDG_ACTIVATION_TOKEN".to_owned(), token),
            (
                "XCURSOR_THEME".to_owned(),
                self.cursor_theme.name().to_owned(),
            ),
            (
                "XCURSOR_SIZE".to_owned(),
                self.cursor_theme.size().to_string(),
            ),
        ];
        extra.extend(self.child_display_env());
        crate::input::spawn_with_env(&command, &extra);
    }
}

#[cfg(test)]
mod tests {
    /// A deferred capture re-asks at the turn it runs, not only at the copy.
    ///
    /// Both capture entry points are reached on an idle after the
    /// announcement, and the lock can fall in between: `capture_clipboard`
    /// asked only whether the history was enabled, so the read still went
    /// out and the text landed in memory behind the lock screen. The
    /// completion side has the same shape on a longer fuse — the reader
    /// thread started before the lock, and what it came back with was
    /// recorded and broadcast to the shell by the handler in `main.rs`
    /// without asking either.
    ///
    /// A `ViewportState` cannot be built in a unit test, so the guards are
    /// read off the three places they live.
    #[test]
    fn a_capture_that_finishes_behind_the_lock_is_never_recorded() {
        let src = include_str!("clipboard_launcher.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        for entry in ["pub fn capture_clipboard(", "pub fn capture_x11_clipboard("] {
            let start = src.find(entry).expect("a capture entry point");
            let body = &src[start..start + 900];
            assert!(
                body.contains("self.locked || !self.clipboard.enabled()"),
                "{entry} must refuse a read that reaches it while locked"
            );
        }

        let main = include_str!("../main.rs");
        let start = main
            .find("Message::Copied(text)")
            .expect("the clipboard completion handler");
        let body = &main[start..start + 1200];
        let refused = body
            .find("if state.locked")
            .expect("the completion refusal");
        let recorded = body
            .find("state.clipboard.record(text)")
            .expect("the recording");
        assert!(
            refused < recorded,
            "a copy that completed behind the lock screen is dropped, not recorded"
        );
    }

    /// Delivering a selection to Xwayland never waits for a reply.
    ///
    /// The flush this replaced did up to three synchronous `reply()`
    /// round-trips on the compositor thread, so a wedged Xwayland froze all
    /// input on every clipboard paste/forget. Delivery is now a buffered
    /// write plus `flush_selections`, with no randr property read at all.
    #[test]
    fn delivering_a_selection_never_waits_for_a_reply() {
        let src = include_str!("clipboard_launcher.rs");
        let src = src.split("#[cfg(test)]").next().unwrap_or(src);
        let start = src
            .find("fn deliver_xwayland_selection")
            .expect("the delivery helper");
        let body = &src[start..start + 600];
        assert!(
            body.contains("flush_selections()"),
            "delivery flushes the buffered announcement"
        );
        assert!(
            !body.contains("get_randr_primary_output"),
            "no synchronous reply round-trip may block the event loop"
        );
    }

    /// The ready-replay flushes too: every announcement path delivers.
    #[test]
    fn the_ready_replay_delivers_its_announcements() {
        let state = include_str!("../state.rs");
        let start = state
            .find("fn announce_selection_to_xwayland")
            .expect("the ready replay");
        let end = state[start..]
            .find("fn input_config_for")
            .expect("the next method after it");
        let body = &state[start..start + end];
        assert!(
            body.contains("deliver_xwayland_selection()"),
            "the replayed offers reach the server now, not buffered"
        );
    }

    /// Every path that can empty the history withdraws the offer with it.
    ///
    /// The defect this guards is silence that looks like success: with the
    /// offer left standing, the seat advertises six text mimes and Xwayland
    /// routes X11 pastes at this end while the text behind them is gone, so a
    /// paste succeeds against an offer that never answers. [`super`]'s two
    /// wrappers are the only place that couples the two, so nothing may empty
    /// the history around them.
    #[test]
    fn emptying_the_history_goes_through_the_wrapper() {
        for (name, source) in [
            ("apply.rs", include_str!("../apply.rs")),
            ("apply/config.rs", include_str!("../apply/config.rs")),
            ("state/config_apply.rs", include_str!("config_apply.rs")),
        ] {
            // Whitespace collapsed, so a call split across lines is still seen
            // as the call it is.
            let flat = source.split_whitespace().collect::<Vec<_>>().join(" ");
            for direct in [
                ".clipboard.remove(",
                ".clipboard.clear(",
                ".clipboard.set_limit(",
            ] {
                assert!(
                    !flat.contains(direct),
                    "{name} empties the history with `{direct}` instead of `forget_clipboard` or \
                     `set_clipboard_limit`, which retract the offer with it"
                );
            }
        }
    }
}
