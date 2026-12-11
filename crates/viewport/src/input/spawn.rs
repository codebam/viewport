// SPDX-License-Identifier: GPL-3.0-or-later
//
// Detached child process spawning for bindings, launcher actions, and shell
// exec commands, with bounded sanitized stderr logging.

/// How many characters of an untrusted line reach the log.
///
/// A command line comes from a page and a child's stderr from any process that
/// page started. The journal is line-oriented: an embedded newline or a
/// terminal escape would let either forge a log entry or redraw the terminal
/// reading it. Short enough that one chatty client cannot fill the log.
const LOG_TEXT_CHARS: usize = 512;

/// An untrusted string as one log field: truncated and `{:?}`-escaped.
///
/// `{:?}` is what turns control characters into visible escapes rather than
/// bytes the journal or a terminal will act on.
fn log_text(text: &str) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(LOG_TEXT_CHARS).collect();
    if chars.next().is_some() {
        format!("{head:?}…")
    } else {
        format!("{head:?}")
    }
}

/// Run a command, detached, with variables added to its environment.
///
/// Double-forked through a shell so the compositor does not accumulate
/// zombies and a launched application outlives the key that started it.
///
/// The launcher's use of `extra` is an xdg-activation token minted for the
/// process, which the application presents when its window appears and the
/// compositor honours as "focus this, a token says it was asked for"; the
/// binding and shell-exec paths pass the config file's `env` instead. There is
/// no bare form because every caller has at least one of the two, and a
/// wrapper nothing called was a function the compiler kept asking about.
pub fn spawn_with_env(command: &str, extra: &[(String, String)]) {
    use std::process::{Command, Stdio};

    let command_log = log_text(command);
    tracing::info!("exec: {command_log}");
    let mut child = Command::new("/bin/sh");
    // Which engine *this* compositor draws its shell with is not a preference
    // to hand down.
    //
    // An installed Viewport is wrapped with `VIEWPORT_SHELL_BACKEND` set to
    // the engine it ships, and every process the session starts inherits it —
    // so a second Viewport run from a terminal inside the first picks up the
    // first one's engine whatever package it came from, and says nothing about
    // why. That surfaced as `--background-terminal` refusing to start under a
    // compositor whose whole package exists to be the backend that supports
    // it: the cef session's variable had followed the terminal, the `nix run`
    // typed into it, and the webkitgtk build it started.
    //
    // The variable is how someone *asks* for an engine, and that ask belongs
    // to the shell they typed it in, not to a compositor three processes up.
    child.env_remove("VIEWPORT_SHELL_BACKEND");
    for (key, value) in extra {
        child.env(key, value);
    }
    let result = child
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        // Kept rather than discarded. A binding that failed used to leave the
        // log saying only that it had been started: a screenshot script that
        // died on a missing tool, a bad argument or a `set -e` was
        // indistinguishable from one that worked, from anywhere.
        .stderr(Stdio::piped())
        .spawn();
    match result {
        Ok(mut child) => {
            let stderr = child.stderr.take();
            let what = command_log;
            // Reaped on a thread of its own: sh execs the command, so this
            // waits for the application itself, which the compositor cannot.
            std::thread::spawn(move || {
                if let Some(stderr) = stderr {
                    log_stderr(&what, stderr);
                }
                match child.wait() {
                    // A command that failed says so, once, with its status.
                    // Nothing else in the session would ever mention it.
                    Ok(status) if !status.success() => {
                        tracing::warn!("{what} exited {status}");
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("could not wait for {what}: {e}"),
                }
            });
        }
        Err(e) => tracing::error!("could not run {command_log}: {e}"),
    }
}

/// How many lines of a child's stderr reach the log.
///
/// A failing script says what is wrong in its first few lines. A browser left
/// running for a day writes tens of thousands, and a compositor log that is
/// mostly one client's chatter is no more use than one that says nothing.
const STDERR_LINES: usize = 20;

/// Copy a child's stderr into the log, tagged with the command.
///
/// Reading continues past the cap even though logging stops: a pipe nobody
/// drains fills up, and the next write blocks the child in the middle of
/// whatever it was doing — which would turn a chatty application into a hung
/// one.
fn log_stderr(command: &str, stderr: std::process::ChildStderr) {
    use std::io::Read as _;

    // Raw bytes in fixed chunks with a capped line buffer, never
    // `BufReader::lines()`: that accumulated one whole `String` per line
    // before `log_text` truncated it, so newline-free output (a progress
    // bar overwriting itself with `\r`) grew compositor memory without
    // bound for the child's lifetime. Lossy-decode each chunk rather
    // than breaking on invalid UTF-8: `lines()` reported that as an
    // error, the drain loop broke, the pipe reader was dropped, and a
    // chatty child blocked or died on SIGPIPE — the opposite of the
    // reading-past-the-cap contract above.
    const CHUNK: usize = 8 * 1024;
    // One arrive's worth of bytes beyond the characters `log_text`
    // keeps; a longer run is discarded to the next newline instead of
    // being buffered.
    const LINE_CAP: usize = LOG_TEXT_CHARS * 4 + CHUNK;

    let mut reader = stderr;
    let mut buf = [0u8; CHUNK];
    let mut line: Vec<u8> = Vec::with_capacity(LINE_CAP);
    let mut discarding = false;
    let mut lines = 0usize;
    let mut suppressed = 0usize;

    let emit = |line: &[u8], lines: &mut usize, suppressed: &mut usize| {
        let text = String::from_utf8_lossy(line);
        if text.trim().is_empty() {
            return;
        }
        if *lines < STDERR_LINES {
            *lines += 1;
            tracing::warn!("{command}: {}", log_text(&text));
            if *lines == STDERR_LINES {
                tracing::warn!("{command}: further output is not logged");
            }
        } else {
            *suppressed += 1;
        }
    };

    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &byte in &buf[..n] {
                    if discarding {
                        if byte == b'\n' {
                            discarding = false;
                            emit(&line, &mut lines, &mut suppressed);
                            line.clear();
                        }
                        continue;
                    }
                    if byte == b'\n' {
                        emit(&line, &mut lines, &mut suppressed);
                        line.clear();
                    } else if line.len() >= LINE_CAP {
                        // The line is longer than anything `log_text`
                        // would keep: emit what is buffered and drop
                        // the rest of it, so the buffer stays bounded
                        // however long the child writes without `\n`.
                        emit(&line, &mut lines, &mut suppressed);
                        line.clear();
                        discarding = true;
                    } else {
                        line.push(byte);
                    }
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if !line.is_empty() || discarding {
        emit(&line, &mut lines, &mut suppressed);
    }
    if suppressed > 0 {
        tracing::debug!("{command}: {suppressed} more lines went unlogged");
    }
}
