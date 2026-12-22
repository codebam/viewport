/* SPDX-License-Identifier: MIT
 *
 * The servoshell bridge pump, run in a Node vm against a fake window.
 *
 * The script is injected into the page by `viewport-shell-servoshell`
 * (`crates/viewport-shell-servoshell/src/script.rs`). Its long-poll `/events`
 * pump is the only place `shell.reload` reaches the page, so the batch it
 * receives has to stop at the reload item: the items after it belong to the
 * page the navigation is creating, and polling again from the old page would
 * race the new page for them. The test extracts the `tail` raw string straight
 * from `script.rs` so it executes the real generated pump rather than a copy.
 *
 *   node tests/servoshell-script.test.js
 *
 * Exits non-zero on failure.
 */
const fs = require('fs');
const path = require('path');
const vm = require('vm');

let failures = 0;
function check(label, ok, detail = '') {
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${label}${!ok && detail ? `: ${detail}` : ''}`);
  if (!ok) failures++;
}

const scriptRs = fs.readFileSync(
  path.join(__dirname, '..', 'crates', 'viewport-shell-servoshell', 'src', 'script.rs'),
  'utf8',
);
const tailMatch = scriptRs.match(/let tail = r#"([\s\S]*?)"#;/);
if (!tailMatch) {
  console.error('FAIL could not find `let tail = r#"..."#;` in script.rs');
  process.exit(1);
}
const tail = tailMatch[1];

/* Run the extracted pump with a fetch whose first response is `batch` and
   whose second request never settles (so a pump loop stops instead of
   spinning on resolved 204s). */
async function runPump(batch) {
  const calls = [];
  const events = [];
  let reloads = 0;
  const sandbox = {
    ORIGIN: 'http://127.0.0.1:4321',
    TOKEN: 'test-token',
    window: {
      location: {
        reload() { reloads += 1; },
      },
      dispatchEvent(event) { events.push(event); },
    },
    CustomEvent: class CustomEvent {
      constructor(type, init = {}) {
        this.type = type;
        this.detail = init.detail;
      }
    },
    fetch(url) {
      calls.push(url);
      if (calls.length === 1) {
        return Promise.resolve({
          status: 200,
          json: () => Promise.resolve(batch),
        });
      }
      return new Promise(() => {});
    },
    setTimeout,
    console,
  };
  vm.runInNewContext(tail, sandbox, { filename: 'servoshell-bridge-tail.js' });
  await new Promise((resolve) => setImmediate(resolve));
  await new Promise((resolve) => setImmediate(resolve));
  return { calls, events, reloads };
}

(async () => {
  /* The failure this fixes: a reload item followed in the same batch by an
     event. The old page must reload once, dispatch nothing after the reload
     (that event belongs to the new page), and issue no second /events poll
     from this page. */
  {
    const { calls, events, reloads } = await runPump({
      next: 2,
      items: [
        { kind: 'reload' },
        { kind: 'event', data: '{"type":"shell.command","command":"launcher"}' },
      ],
    });
    check('the reload item reloads the page once', reloads === 1, `reloads=${reloads}`);
    check('no event after the reload item is dispatched to the old page',
      events.length === 0, `dispatched ${events.length} event(s)`);
    check('the old page does not poll /events again after reloading',
      calls.length === 1, `fetches=${calls.length}`);
    check('the first poll asks as a fresh page from offset 0',
      calls[0] === 'http://127.0.0.1:4321/events?after=0&fresh=1',
      `url=${calls[0]}`);
  }

  /* An ordinary batch keeps its ordering and keeps polling: the fix must not
     turn every batch into a one-shot. */
  {
    const { calls, events, reloads } = await runPump({
      next: 2,
      items: [
        { kind: 'event', data: '{"type":"view.focused","id":1}' },
        { kind: 'event', data: '{"type":"output.layout","outputs":[]}' },
      ],
    });
    check('an ordinary batch does not reload', reloads === 0);
    check('an ordinary batch dispatches every item in order',
      events.length === 2
        && events[0].detail.type === 'view.focused'
        && events[1].detail.type === 'output.layout',
      `events=${JSON.stringify(events.map((e) => e.detail?.type))}`);
    check('an ordinary batch polls again from the returned offset',
      calls.length === 2
        && calls[1] === 'http://127.0.0.1:4321/events?after=2&fresh=0',
      `calls=${JSON.stringify(calls)}`);
  }

  if (failures > 0) {
    console.error(`${failures} check(s) failed`);
    process.exit(1);
  }
})();
