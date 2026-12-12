/* SPDX-License-Identifier: MIT
 *
 * Window matching rules and ReDoS guard.
 *
 * Matches opening and updated windows against configured rules (`ruleFor`) and
 * resolves Hyprland-compatible special workspace names (`specialName`).
 *
 * One of the ordered scripts that make up the shell; see index.html for the
 * load order and shell.md for what the whole is meant to do.
 */

/* How much of a window title a regex rule is matched against.
 *
 * The pattern is config and the title is client-controlled: a rule with a
 * catastrophic-backtracking pattern plus a crafted title is a way for any
 * client to hang the shell page — the whole desktop — on the main thread,
 * since ruleFor runs on every view.props and reapplyWindowRules runs all of
 * them per config. Capping the haystack bounds what the match can be made to
 * chew on. The lint below is the other half of that defence. */
const MAX_RULE_MATCH_TEXT = 4096;

/* Whether a rule's pattern is one this page is willing to run against a
 * client's text.
 *
 * A heuristic, and deliberately a narrow one: only the classic
 * catastrophic-backtracking shape is refused — a quantified group that itself
 * contains a quantifier, `(a+)+` and its cousins — because a false refusal
 * silently stops a user's rule from matching and is felt as a bug in the
 * compositor. Ambiguous alternation under a quantifier, `(a|a)*`, is not
 * caught; nothing short of a regex engine with a timeout can catch everything,
 * and JavaScript has none. */
function ruleRegexIsSafe(source) {
  let escaped = false;
  let inClass = false;
  /* Per open paren, whether that group's body has seen a quantifier yet. */
  const groupHasQuant = [];
  let hasQuant = false;
  for (let i = 0; i < source.length; i++) {
    const ch = source[i];
    if (escaped) {
      escaped = false;
      continue;
    }
    if (ch === '\\') {
      escaped = true;
      continue;
    }
    if (inClass) {
      if (ch === ']') inClass = false;
      continue;
    }
    if (ch === '[') {
      inClass = true;
      continue;
    }
    if (ch === '(') {
      groupHasQuant.push(hasQuant);
      hasQuant = false;
      continue;
    }
    if (ch === ')') {
      const bodyHasQuant = hasQuant;
      hasQuant = groupHasQuant.pop() ?? false;
      const next = source[i + 1];
      /* Unbounded repeats only: `(a+)?` runs its group at most once and
         cannot blow up, `(a+){2}` is polynomial, `(a+)*` and `(a+){2,}` are
         the exponential shapes. */
      if (bodyHasQuant && (next === '*' || next === '+' || next === '{')) {
        return false;
      }
      if (next === '*' || next === '+' || next === '{' || next === '?') {
        hasQuant = true;
      }
      continue;
    }
    if (ch === '*' || ch === '+' || ch === '{' || ch === '?') hasQuant = true;
  }
  return true;
}

/* One rule condition's regex, compiled once and remembered — in a small
 * bounded map, keyed by the pattern itself.
 *
 * Compiling per match is per title change per window for nothing, and a
 * cached regex makes the `g` and `y` flags a trap: `.test` advances `lastIndex`
 * on the shared object, so every other call would report no match for text
 * that does. Those flags mean nothing here — matching is a yes/no question,
 * never a scan for all matches — so they are stripped at compile time and the
 * cache is safe.
 *
 * Keyed by (stripped flags, source) rather than by the condition object, so
 * distinct condition objects carrying an identical pattern — every config
 * message rebuilds the rule objects — share the one compiled regex instead
 * of compiling a copy each. And bounded: a `Map` (insertion-ordered, so the
 * least recently used entry is first) hard-capped at
 * `MAX_RULE_REGEX_CACHE`, with a hit refreshing its entry's recency. A cache
 * with no cap is a memory leak waiting for a config that churns patterns:
 * every distinct pattern ever seen would be remembered for the life of the
 * page. Refused and invalid patterns are cached as null within the same
 * bound, so a bad pattern is neither recompiled nor re-logged on every title
 * change, and cannot grow the map past the cap either. */
const MAX_RULE_REGEX_CACHE = 128;
const ruleRegexCache = new Map();

function compiledRuleRegex(condition) {
  if (!condition || (typeof condition !== 'object'
      && typeof condition !== 'function')) return null;
  const source = String(condition.regex);
  const flags = String(condition.flags ?? '').replace(/[gy]/g, '');
  const key = JSON.stringify([flags, source]);
  if (ruleRegexCache.has(key)) {
    const compiled = ruleRegexCache.get(key);
    /* Refresh recency: reinserting moves the entry to the MRU end. */
    ruleRegexCache.delete(key);
    ruleRegexCache.set(key, compiled);
    return compiled;
  }
  let compiled = null;
  try {
    const regex = new RegExp(source, flags);
    if (ruleRegexIsSafe(source)) {
      compiled = regex;
    } else {
      console.error(`window rule regex refused (nested quantifiers): ${source}`);
    }
  } catch (_) {
    compiled = null;
  }
  ruleRegexCache.set(key, compiled);
  while (ruleRegexCache.size > MAX_RULE_REGEX_CACHE) {
    ruleRegexCache.delete(ruleRegexCache.keys().next().value);
  }
  return compiled;
}

/* The first rule matching a window, or null.
 *
 * app_id is the identity worth matching: it is what the application calls
 * itself rather than what it happens to be showing. Title is offered as well
 * because some applications — a browser, a terminal multiplexer — give every
 * window the same app_id and differ only in what they display. Both are
 * substring matches, since an exact one would need the user to know the
 * application's internal name exactly. */
function ruleValueMatches(value, condition) {
  const text = String(value || '');
  if (typeof condition === 'string') {
    return text.toLowerCase().includes(condition.toLowerCase());
  }
  if (!condition || typeof condition !== 'object') return false;
  if (condition.contains !== undefined) {
    return text.toLowerCase().includes(String(condition.contains).toLowerCase());
  }
  if (condition.equals !== undefined) {
    return text.toLowerCase() === String(condition.equals).toLowerCase();
  }
  if (condition.regex !== undefined) {
    const regex = compiledRuleRegex(condition);
    return regex !== null && regex.test(text.slice(0, MAX_RULE_MATCH_TEXT));
  }
  return false;
}

/* The special a rule's `workspace` names, or null for an ordinary workspace.
 *
 * Hyprland's `special:NAME`, plus the one name this has always had: the bare
 * `"scratchpad"`, which is `special:scratchpad` by another spelling and stays
 * the name the default chord toggles. `pinned` is not a workspace name here —
 * it is the `pinned` rule effect — so it is not in this function. */
function specialName(rule) {
  if (!rule || typeof rule.workspace !== 'string') return null;
  if (rule.workspace === 'scratchpad') return 'scratchpad';
  if (!rule.workspace.startsWith('special:')) return null;
  const name = rule.workspace.slice('special:'.length).trim();
  return name === '' ? null : name;
}

function ruleFor(appId, title, tag, openingWorkspace = null, extra = {}) {
  const haystackApp = (appId || '').toLowerCase();
  const haystackTitle = (title || '').toLowerCase();

  return windowRules.find((rule) => {
    if (!rule || typeof rule !== 'object') return false;
    /* Named rules may be disabled at runtime. */
    if (rule.name && disabledRuleNames.has(rule.name)) return false;
    if (rule.match && typeof rule.match === 'object') {
      /* `class` is Hyprland's name for what Wayland calls an app_id, and
         `initial_class` / `initial_title` are the values at map time — which
         is when this runs, so they are the same strings under a second name.
         A rule that changes a title and then matches `initial_title` is
         asking about the window before the change, and this is that moment. */
      const fields = [
        ['app_id', appId], ['class', appId], ['initial_class', appId],
        ['title', title], ['initial_title', title], ['tag', tag],
      ];
      let matched = false;
      for (const [field, value] of fields) {
        if (rule.match[field] === undefined) continue;
        matched = true;
        if (!ruleValueMatches(value, rule.match[field])) return false;
      }
      /* The two matchers whose value is a boolean rather than a string.
         `xwayland` comes from the compositor; `modal` is a dialog — a
         floating window with a parent, which is the same pair the compositor
         floats for. */
      if (rule.match.xwayland !== undefined) {
        matched = true;
        if (Boolean(rule.match.xwayland) !== Boolean(extra.xwayland)) return false;
      }
      if (rule.match.modal !== undefined) {
        matched = true;
        if (Boolean(rule.match.modal) !== Boolean(extra.modal)) return false;
      }
      /* `group` is Hyprland's grouped-window matcher: a window inside a
         tabbed or stacked container. At open time nothing is placed yet, so
         the caller passes false; re-evaluation happens on view.props, when
         the tree knows where the window sits. */
      if (rule.match.group !== undefined) {
        matched = true;
        if (Boolean(rule.match.group) !== Boolean(extra.group)) return false;
      }
      /* `content` is `wp_content_type_v1`: game, video, photo or none.
         Hyprland spells photo `image`, so both are accepted. */
      if (rule.match.content !== undefined) {
        matched = true;
        const wanted = String(rule.match.content).toLowerCase();
        const content = extra.content || 'none';
        if ((wanted === 'image' ? 'photo' : wanted) !== content) return false;
      }
      if (rule.match.workspace !== undefined) {
        matched = true;
        if (!Number.isInteger(rule.match.workspace)
            || !validWorkspaceId(rule.match.workspace)
            || rule.match.workspace !== openingWorkspace) return false;
      }
      return matched;
    }
    if (rule.app_id && !haystackApp.includes(String(rule.app_id).toLowerCase())) {
      return false;
    }
    if (rule.title && !haystackTitle.includes(String(rule.title).toLowerCase())) {
      return false;
    }
    /* A rule with neither would match everything, which is never what someone
       meant to write. */
    return Boolean(rule.app_id || rule.title);
  }) ?? null;
}
