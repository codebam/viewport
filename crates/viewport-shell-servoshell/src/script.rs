// SPDX-License-Identifier: MIT
//
// The injected userscript and the private directory it lives in.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use viewport_shell_bridge::private_dir;

/// The directory `--userscripts` is pointed at, and its removal.
///
/// The script has the token in it, so this is a secret on disk in a directory
/// every other user on the machine can read: whoever reads it can drive the
/// desktop through `/send`, which is the one thing the token exists to stop.
/// So the directory is made the way `mkdtemp` makes one — a random name, mode
/// 0700, `create_new` so an attacker-owned directory or symlink already sitting
/// at the path is an error rather than a place to write — and the script inside
/// it is 0600 and equally new.
pub(crate) struct ScriptDir(PathBuf);

impl ScriptDir {
    pub(crate) fn write(script: &str) -> Result<Self> {
        // Wrap the directory in the RAII handle as soon as it exists: a failed
        // `open` or `write_all` below drops `dir` on the way out, removing the
        // directory and any partial file instead of leaking it under /tmp.
        let dir = Self(private_dir("viewport-shell-servoshell")?);
        let path = dir.path().join("viewport-bridge.js");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("creating {}", path.display()))?;
        file.write_all(script.as_bytes())
            .with_context(|| format!("writing the bridge script into {}", dir.path().display()))?;
        Ok(dir)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScriptDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The script servoshell injects into the page before the page's own scripts.
///
/// Two halves and a shim, assembled by the shared
/// `viewport_ipc::js::bridge_script`. The sender is a `fetch` at this process;
/// `viewport_ipc::js::BRIDGE_SHIM` wraps it in the
/// `window.webkit.messageHandlers.viewport` name `data/shell/state.js` calls;
/// the pump is a long poll that dispatches the same `CustomEvent('viewport')`
/// every other backend delivers.
///
/// Both fetches carry the session token in an `X-Viewport-Token` request
/// header, never in the URL: a query string is part of the resource's URL in
/// the Resource Timing API and in any log line quoting the request, and this
/// token is the only access control on a loopback server that can drive the
/// desktop. The server answers the CORS preflight a custom header needs
/// (`http.rs` `respond` allows the header and caches the preflight).
pub(crate) fn bridge_script(port: u16, token: &str) -> String {
    let vars = format!("  var ORIGIN = 'http://127.0.0.1:{port}';\n");
    let post = r#"  function post(body, batched) {
    /* `keepalive` so that a message sent while the page is going away — a
       reload, a navigation — is still delivered. */
    fetch(ORIGIN + '/send' + (batched ? '?batch=1' : ''), {
      method: 'POST',
      headers: { 'X-Viewport-Token': TOKEN },
      body: body,
      cache: 'no-store',
      keepalive: true,
    }).catch(function (e) {
      console.error('viewport: the compositor bridge refused a message', e);
    });
  }
"#;
    let tail = r#"  var after = 0;
  /* Whether this page has been handed anything yet.
     A reload is delivered *through* this poll — there is no engine handle on
     the other side to call `reload` on — so it is in the log with everything
     else, and the page it creates starts again at 0. Saying "I am new" is what
     stops that page from reading the instruction that made it and reloading
     for ever, which leaves every window on screen and no desktop around them.
     Cleared once a batch actually arrives rather than after the first request,
     so a poll that dies in flight is retried as the new page it still is. */
  var fresh = 1;
  function pump() {
    fetch(ORIGIN + '/events?after=' + after + '&fresh=' + fresh, {
      cache: 'no-store',
      headers: { 'X-Viewport-Token': TOKEN },
    })
      .then(function (response) {
        return response.status === 204 ? null : response.json();
      })
      .then(function (batch) {
        if (batch) {
          after = batch.next;
          fresh = 0;
          for (var i = 0; i < batch.items.length; i++) {
            var item = batch.items[i];
            if (item.kind === 'reload') {
              /* Stop the batch here: the items after the reload belong to the
                 page this navigation is creating (the server starts a new
                 page after the reload mark, so they would also be delivered
                 there). Dispatching them now would run stateful commands such
                 as shell.command twice, and polling again would let this page
                 consume events ahead of the new one. */
              window.location.reload();
              return;
            }
            window.dispatchEvent(new CustomEvent('viewport', {
              detail: JSON.parse(item.data),
            }));
          }
        }
        pump();
      })
      /* The compositor going away closes this server with it, so a failed
         poll is retried rather than treated as the end: the shell process is
         restarted by the compositor, and the page should reconnect to it
         rather than sit there having given up. */
      .catch(function () {
        setTimeout(pump, 250);
      });
  }
  pump();
"#;
    viewport_ipc::js::bridge_script(token, &vars, post, tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The page sends one request per task, not per message.
    #[test]
    fn the_script_batches_what_a_frame_produced() {
        let script = bridge_script(4321, "deadbeef");
        assert!(script.contains("Promise.resolve().then(flush)"), "{script}");
        assert!(script.contains("?batch=1"), "{script}");
        assert!(script.contains("pagehide"), "{script}");
    }

    /// The token is what stands between this server and anything else on the
    /// machine that can open a loopback socket, so it has to be in the script
    /// and it has to be unpredictable.
    #[test]
    fn the_script_carries_the_token_and_the_port() {
        let script = bridge_script(4321, "deadbeef");
        assert!(script.contains("http://127.0.0.1:4321"), "{script}");
        // The shared template quotes the token with string_literal, so it is a
        // double-quoted literal now rather than a raw single-quoted one.
        assert!(script.contains(r#"var TOKEN = "deadbeef""#), "{script}");
    }

    /// The token travels in a request header, not the query string: a query
    /// string is part of the URL a Resource Timing entry records and a log
    /// line quotes, and the token is the server's only access control.
    #[test]
    fn the_token_is_sent_in_a_header_and_not_in_a_url() {
        let script = bridge_script(4321, "deadbeef");
        assert_eq!(
            script
                .matches("headers: { 'X-Viewport-Token': TOKEN }")
                .count(),
            2,
            "both fetches must carry the token header: {script}"
        );
        assert!(
            !script.contains("/send?t=") && !script.contains("/events?t="),
            "the token is back in a request URL: {script}"
        );
        assert!(
            !script.contains("'&t='") && !script.contains("'?t='"),
            "the token is back in a request URL: {script}"
        );
        // The query strings the server still reads are the routing ones.
        assert!(
            script.contains("/events?after=' + after + '&fresh=' + fresh"),
            "{script}"
        );
        assert!(
            script.contains("'/send' + (batched ? '?batch=1' : '')"),
            "{script}"
        );
    }

    /// The userscript is injected into every document, including one the page
    /// navigates to, so the script itself must refuse subframes and origins
    /// outside the policy before it defines the sender.
    #[test]
    fn the_script_refuses_subframes_and_remote_origins() {
        let script = bridge_script(4321, "secret");
        assert!(script.contains("window.top !== window"), "{script}");
        assert!(script.contains("bridgeOriginAllowed"), "{script}");
        assert!(script.contains("127.0.0.1"), "{script}");
        assert!(script.contains("ALLOW_REMOTE"), "{script}");
    }

    /// `file://host/path` with a real host is a UNC-style remote path on some
    /// platforms. The Rust classifier refuses it, so the injected script must
    /// refuse it too — the file: branch allows only an empty or loopback host.
    #[test]
    fn the_script_refuses_a_file_url_with_a_real_host() {
        let script = bridge_script(4321, "secret");
        assert!(script.contains("is_local_shell_url"), "{script}");
        let file_branch = script
            .split("if (protocol === 'file:')")
            .nth(1)
            .expect("the file branch");
        let file_branch = file_branch.split("if (protocol !==").next().unwrap();
        assert!(file_branch.contains("host === ''"), "{script}");
        assert!(file_branch.contains("host === 'localhost'"), "{script}");
        assert!(
            !file_branch.contains("return true;"),
            "any file: URL was the drift: {script}"
        );
    }

    /// The page is written against WebKit's name for the bridge, and this
    /// backend has no engine API to register it with — so the shim is the only
    /// thing that makes `postMessage` exist at all.
    #[test]
    fn the_script_installs_the_name_the_shell_calls() {
        let script = bridge_script(1, "t");
        assert!(script.contains("window.__viewport_send"));
        assert!(script.contains("window.webkit.messageHandlers.viewport"));
        assert!(script.contains("new CustomEvent('viewport'"));
    }

    /// The page has to ask, or none of the above happens.
    #[test]
    fn the_script_says_when_it_is_a_new_page() {
        let script = bridge_script(1, "t");
        assert!(script.contains("&fresh=") && script.contains("var fresh = 1"));
        assert!(
            script.contains("fresh = 0"),
            "a page that never stops calling itself new is never reloaded again"
        );
    }

    /// The directory is owned by the handle for its whole life, so it is
    /// removed on drop and would be removed on a failed write too.
    #[test]
    fn a_script_dir_owns_its_directory_until_dropped() {
        let dir = ScriptDir::write("// bridge").expect("a script directory");
        let path = dir.path().to_path_buf();
        assert!(path.is_dir(), "{path:?}");
        assert_eq!(
            std::fs::read_to_string(path.join("viewport-bridge.js")).expect("the script"),
            "// bridge"
        );
        drop(dir);
        assert!(
            !path.exists(),
            "the script directory was left behind: {path:?}"
        );
    }
}
