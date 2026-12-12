/* SPDX-License-Identifier: MIT
 *
 * Debug instrumentation for the geometry/animation path, off by default.
 *
 * Enabled by loading the shell with `?vpdebug=1` in the URL (see
 * ~/start-viewport.sh). Every line goes out through console.info, which the
 * CEF/WebKit backends forward to the compositor log, so a traced run leaves
 * the shell's side of the wire in /tmp/viewport.log next to the compositor's.
 *
 * What it answers, for a window that lands in the wrong place or not at all:
 * what the tree said (columns, widths, scroll), what the DOM measured, what
 * was actually sent over IPC, and when the geometry pump stopped sampling.
 * The heartbeat snapshots all three every two seconds so a bug caught on
 * screen can be read back out of the log without touching the session.
 *
 * One of the ordered scripts that make up the shell; loaded first so the
 * gate exists before any other script runs.
 */

/* The gate, and the only place it is decided: the page URL must carry
 * `vpdebug=1` exactly. A bare `?vpdebug`, `?vpdebug=0`, `?vpdebug=true` or
 * any other value means off — `.has('vpdebug')` used to enable tracing for
 * all of those, so a link that merely mentioned the flag turned a normal
 * run into a traced one. `location` is absent under the test harness, which
 * is why it is guarded rather than assumed. */
function vpdebugEnabled() {
  if (typeof location === 'undefined' || !location) return false;
  try {
    return new URLSearchParams(location.search).get('vpdebug') === '1';
  } catch {
    return false;
  }
}

/* On globalThis as well as window: in a browser they are the same object,
   and the test harness runs these scripts against a stub window that is
   not its global, where a bare vpdbg() call still has to resolve. */
globalThis.VPDBG = window.VPDBG = vpdebugEnabled();

/* Every value a traced line may carry, made safe for the wire. A heartbeat
   snapshots live shell state, and undefined, NaN, Infinity, functions and
   BigInts in that state used to reach the log as holes (dropped keys read
   as "missing", which is the opposite of the entry that was there), as
   `null` (so a measured NaN read as a measured zero), or -- in the
   catch-all String() fallback, and anywhere the payload is not an object --
   as the literal words `undefined` and `NaN`, which is the one rendering
   that looks exactly like the bug the trace exists to explain. So the
   replacer keeps undefined/function/symbol out, turns non-finite numbers
   and BigInts into strings naming the value, and breaks cycles, and every
   line comes out as JSON: structured, grep-able, and never containing a
   bare undefined/NaN/Infinity token. null stays null, which already means
   "not measured" everywhere this file and its callers use it. */
function vpdbgSafeReplacer() {
  const seen = new WeakSet();
  return (key, value) => {
    if (value === undefined) return '__missing__';
    if (typeof value === 'number' && !Number.isFinite(value)) return String(value);
    if (typeof value === 'bigint') return String(value) + 'n';
    if (typeof value === 'function' || typeof value === 'symbol') return '__missing__';
    if (value !== null && typeof value === 'object') {
      if (seen.has(value)) return '__cycle__';
      seen.add(value);
    }
    return value;
  };
}

/* A traced line, or nothing. The gate is re-read on every call rather than
   captured at load, so clearing VPDBG mid-run silences tracing at once --
   and the heartbeat, which is scheduled once at load, goes quiet with it
   instead of keep talking to a desktop that has turned debugging off. */
globalThis.vpdbg = window.vpdbg = (tag, data) => {
  if (globalThis.VPDBG !== true) return;
  let line;
  try {
    line = JSON.stringify(data, vpdbgSafeReplacer());
  } catch (e) {
    line = JSON.stringify({ unserialisable: String(data && data.tag !== undefined ? data.tag : typeof data) });
  }
  if (typeof line !== 'string') line = JSON.stringify(String(line));
  console.info('[vpdbg] ' + tag + ' ' + line);
};

/* A rounded rect, or null for a detached element: the difference between
   "measured zero" and "not in the document" is exactly what a placement bug
   turns on. A rect that measured to NaN/Infinity (a real element mid-teardown
   can) is not a measurement either, so it is null rather than a line full of
   the words the heartbeat exists to avoid. */
globalThis.vpdbgRect = window.vpdbgRect = (el) => {
  if (!el || !el.isConnected) return null;
  let r;
  try {
    r = el.getBoundingClientRect();
  } catch {
    return null;
  }
  if (!r) return null;
  const rect = [r.left, r.top, r.width, r.height].map((v) => {
    const n = Math.round(v);
    return Number.isFinite(n) ? n : null;
  });
  return rect.some((v) => v === null) ? null : rect;
};

/* One heartbeat snapshot. Factored out of the timer closure below so a test
   can call it directly — the timer itself only exists when the gate is on at
   load, and a test that flips the gate mid-run needs the snapshot it would
   have taken. The snapshot must never break the desktop it watches, so it
   is the try/catch that keeps it honest, and it says so in the log rather
   than vanishing when something it reads has gone away. */
globalThis.vpdbgBeat = window.vpdbgBeat = () => {
  try {
    vpdbg('beat', {
      t: Math.round(performance.now()),
      focused: focusedId,
      rendered: [...renderedIds],
      scrolls: [...scrollOffsets.entries()],
      outputs: [...outputs.values()].map((o) => ({
        name: o.name, ws: o.workspace, area: vpdbgRect(o.windowsEl),
      })),
      views: [...views.entries()].map(([id, v]) => ({
        id, ws: workspaceOf(id), hidden: v.el.hidden,
        float: v.floating ? [v.floating.x, v.floating.y,
          v.floating.width, v.floating.height] : null,
        /* What the compositor was last told, against where the hole is
           now: a divergence here is a pump that stopped too soon. */
        sent: v.box, clip: v.clip,
        rect: vpdbgRect(v.viewport),
        ent: v.entrance
          ? [Math.round(v.entrance.x), Math.round(v.entrance.y), v.entrance.scale]
          : null,
        tween: v.entranceTween === true,
      })),
    });
  } catch (e) {
    vpdbg('beat-error', { error: String(e) });
  }
};

if (globalThis.VPDBG === true && typeof setInterval === 'function') {
  /* Late enough that every ordered script has run; the try/catch because a
     snapshot must never be the thing that breaks the desktop it watches. */
  setTimeout(() => setInterval(vpdbgBeat, 2000), 1500);
}
