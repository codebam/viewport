// SPDX-License-Identifier: GPL-3.0-or-later
//
// The .desktop scan the launcher runs.
//
// The shell is a web page, and a web page cannot read `XDG_DATA_DIRS` any more
// than it can read `/proc` — which is why the list is built here and handed
// over as a message, rather than the page walking the directories itself.
// What this file owns is the scan and the parse: which entries are allowed to
// be shown, what each one runs, and what it calls itself. Drawing the list is
// the shell's; starting what is chosen is the state's, with an activation
// token minted for the process it spawns.
//
// The scan is also the one piece of this that runs on a thread of its own:
// answering a keystroke means walking directories and reading files, and
// neither belongs between two frames. See `Scanner`.
//
// The parse is the freedesktop Desktop Entry specification, as much of it as
// a launcher needs: the `[Desktop Entry]` section, the fields a row can show
// and a launch can use, and the field codes in `Exec` dropped the way the
// specification says a launcher with no files and no URLs must drop them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// One application the launcher can start.
#[derive(Debug, Clone)]
pub struct App {
    /// What the row draws.
    pub name: String,
    /// The command line, ready to hand to `/bin/sh`.
    pub exec: String,
    /// The freedesktop icon name, empty where the entry has none.
    pub icon: String,
    /// The row's second line: what the entry says it is for, when it says
    /// anything.
    pub detail: String,
    /// The app_id an activation token is minted under.
    pub app_id: String,
    /// Whether the entry wants a terminal around it.
    pub terminal: bool,
}

/// The size an icon is looked up at.
///
/// A row is a few pixels tall; the size only decides which of the sizes a
/// theme offers is the one worth sending. The tray's is 22 for the bar; the
/// launcher's rows are larger, and a 48 pixel icon scaled down reads better
/// than a 22 pixel one scaled up.
const ICON_SIZE: u32 = 48;

/// The largest icon a list message will carry.
///
/// A list is a hundred rows, and a megabyte of base64 per row is a frame
/// dropped per application. The row falls back to a letter for an icon that
/// large, which is what the tray does for an item with no icon at all.
const MAX_ICON_URL: usize = 32 * 1024;

/// Defensive limits for application trees. Package-managed trees are shallow
/// and contain hundreds of entries; these keep a malformed or user-controlled
/// tree from making one launcher refresh walk forever.
const MAX_SCAN_DEPTH: usize = 16;
const MAX_DESKTOP_FILES: usize = 8192;

/// The applications directories, most specific first.
///
/// The order is the specification's: a file the user wrote overrides one a
/// package installed, and one in `/usr/local` overrides one in `/usr`. A file
/// that exists in more than one of them is read from the first only.
pub fn directories() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    match std::env::var_os("XDG_CONFIG_HOME") {
        Some(config) => dirs.push(PathBuf::from(config).join("applications")),
        None => {
            if let Some(home) = std::env::var_os("HOME") {
                dirs.push(PathBuf::from(home).join(".config/applications"));
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".local/share/applications"));
    }
    let data =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".to_owned());
    for dir in data.split(':').filter(|d| !d.is_empty()) {
        dirs.push(PathBuf::from(dir).join("applications"));
    }
    dirs
}

/// What `NotShowIn` and `OnlyShowIn` are compared against.
///
/// `XDG_CURRENT_DESKTOP` is a colon-separated list, and an entry names one of
/// the parts: `NotShowIn=GNOME` on a `viewport:wlroots` session shows.
pub fn current_desktop() -> Vec<String> {
    std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The applications in `dirs`, in the order a menu draws them.
///
/// `desktop` is the list `NotShowIn` and `OnlyShowIn` are compared against.
/// A file that exists in more than one directory is read from the first one
/// only: the user's override is the whole point of the order.
pub fn scan(dirs: &[PathBuf], desktop: &[&str]) -> Vec<App> {
    let mut winners: HashMap<String, PathBuf> = HashMap::new();
    for root in dirs {
        let mut pending = vec![(root.clone(), PathBuf::new(), 0usize)];
        while let Some((dir, relative, depth)) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let name = entry.file_name();
                let child_relative = relative.join(&name);
                if kind.is_dir() {
                    if depth < MAX_SCAN_DEPTH {
                        pending.push((entry.path(), child_relative, depth + 1));
                    }
                    continue;
                }
                if entry.path().extension().and_then(|e| e.to_str()) != Some("desktop") {
                    continue;
                }
                // The desktop-file ID is its path below `applications`, with
                // separators changed to dashes. This is what lets an entry in
                // `kde/foo.desktop` override the same entry in another data
                // directory without colliding with a top-level `foo.desktop`.
                let Some(id) = child_relative.to_str().map(|p| p.replace('/', "-")) else {
                    continue;
                };
                winners.entry(id).or_insert_with(|| entry.path());
                if winners.len() >= MAX_DESKTOP_FILES {
                    break;
                }
            }
            if winners.len() >= MAX_DESKTOP_FILES {
                break;
            }
        }
        if winners.len() >= MAX_DESKTOP_FILES {
            break;
        }
    }

    let mut apps = Vec::new();
    for path in winners.values() {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        if let Some(app) = entry_at(&text, desktop, Some(path)) {
            apps.push(app);
        }
    }
    apps.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    apps
}

/// One `.desktop` file as an application, or nothing where it is not one to
/// show.
///
/// `desktop` is the list `NotShowIn` and `OnlyShowIn` are compared against.
#[cfg(test)]
fn entry(text: &str, desktop: &[&str]) -> Option<App> {
    entry_at(text, desktop, None)
}

fn entry_at(text: &str, desktop: &[&str], path: Option<&Path>) -> Option<App> {
    let mut e = Entry::default();
    let mut in_desktop_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_desktop_entry = section == "Desktop Entry";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        // A locale variant is the same key in another language. There is no
        // locale negotiation here; skip it rather than letting a later
        // localized line overwrite the base key the launcher actually shows.
        if key.contains('[') {
            continue;
        }
        let value = value.trim();
        match key {
            "Type" => e.r#type = unescape(value),
            "Name" => e.name = unescape(value),
            "Exec" => e.exec = unescape_exec(value),
            "Icon" => e.icon = unescape(value),
            "Categories" => e.categories = split_list(value),
            "Keywords" => e.keywords = split_list(value),
            "Terminal" => e.terminal = value.eq_ignore_ascii_case("true"),
            "Hidden" => e.hidden = value.eq_ignore_ascii_case("true"),
            "NoDisplay" => e.no_display = value.eq_ignore_ascii_case("true"),
            "NotShowIn" => e.not_show_in = split_list(value),
            "OnlyShowIn" => e.only_show_in = split_list(value),
            "TryExec" => e.try_exec = unescape(value),
            "StartupWMClass" => e.startup_wm_class = unescape(value),
            "URL" => e.url = Some(unescape(value)),
            _ => {}
        }
    }

    // Absent `Type` is `Application` where there is an `Exec`, and `Link`
    // where there is a `URL` instead — and a link is not something a launcher
    // starts.
    let r#type = if e.r#type.is_empty() {
        if e.exec.trim().is_empty() && e.url.is_some() {
            "Link"
        } else {
            "Application"
        }
    } else {
        e.r#type.as_str()
    };
    if !r#type.eq_ignore_ascii_case("application") {
        return None;
    }
    if e.hidden || e.no_display {
        return None;
    }
    if e.name.trim().is_empty() || e.exec.trim().is_empty() {
        return None;
    }
    // The entry says which desktops it is not for, and the session is one of
    // them.
    if e.not_show_in
        .iter()
        .any(|d| desktop.iter().any(|c| c.eq_ignore_ascii_case(d)))
    {
        return None;
    }
    // The entry says which desktops it is for, and the session is not one of
    // them. An empty list says every one, which is why the check needs the
    // list to be non-empty first.
    if !e.only_show_in.is_empty()
        && !e
            .only_show_in
            .iter()
            .any(|d| desktop.iter().any(|c| c.eq_ignore_ascii_case(d)))
    {
        return None;
    }
    // The entry names a binary it will not show without. The first token is
    // the binary; the rest are arguments it checks for the same reason.
    if let Some(binary) = e.try_exec.split_whitespace().next() {
        if !which(binary) {
            return None;
        }
    }

    let name = e.name.trim().to_owned();
    let mut tokens = exec_tokens(&e.exec)?;
    expand_field_codes(&mut tokens, &name, e.icon.trim(), path);
    // Empty *arguments* are carried through, but an empty command word is
    // still not a command: `Exec=""` would otherwise become a row whose whole
    // command line is `''`, which can only fail to start. A command that
    // expanded away entirely (`Exec=%U`) is no entry either.
    let command = tokens.first()?;
    if command.is_empty() {
        return None;
    }
    let exec = sh_line(&tokens);

    // The class the window will announce, or the name of the binary it runs:
    // what an activation token is minted under, and what a session file
    // matches the window back against.
    let app_id = if !e.startup_wm_class.trim().is_empty() {
        e.startup_wm_class.trim().to_owned()
    } else {
        tokens
            .first()
            .map(|t| {
                Path::new(t)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(t)
                    .to_owned()
            })
            .unwrap_or_default()
    };

    // The row's second line. Keywords are what the author wrote for exactly
    // this; the main category is what the file system says, with the
    // `X-` prefix a vendor namespace puts on it.
    let detail = if !e.keywords.is_empty() {
        e.keywords
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    } else if let Some(main) = e.categories.first() {
        main.strip_prefix("X-").unwrap_or(main).to_owned()
    } else {
        String::new()
    };

    Some(App {
        name,
        exec,
        icon: e.icon.trim().to_owned(),
        detail,
        app_id,
        terminal: e.terminal,
    })
}

/// One `[Desktop Entry]`, as far as the launcher reads it.
#[derive(Default)]
struct Entry {
    r#type: String,
    name: String,
    exec: String,
    icon: String,
    categories: Vec<String>,
    keywords: Vec<String>,
    terminal: bool,
    hidden: bool,
    no_display: bool,
    not_show_in: Vec<String>,
    only_show_in: Vec<String>,
    try_exec: String,
    startup_wm_class: String,
    url: Option<String>,
}

/// A `;`-separated list, trimmed and with the empties out.
///
/// `\\;` in the file is a literal semicolon inside one item, so the split
/// must not see it as a separator (the string escape rules say so); each
/// item is then [`unescape`]d, which turns that `\\;` into `;`.
fn split_list(value: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                // Keep both characters: `unescape` below resolves them, and
                // `\;` must not split while `\s` in a Category is a space.
                current.push('\\');
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ';' => {
                let item = current.trim().to_owned();
                if !item.is_empty() {
                    items.push(unescape(&item));
                }
                current.clear();
            }
            _ => current.push(c),
        }
    }
    let item = current.trim().to_owned();
    if !item.is_empty() {
        items.push(unescape(&item));
    }
    items
}

/// The string escapes the specification defines for string and list values:
/// `\s` a space, `\n` a newline, `\t` a tab, `\r` a carriage return,
/// `\\` a backslash. A backslash before anything else keeps both
/// characters -- in particular `\;` in a list is *not* split on (see
/// [`split_list`]), and a `\"`, `\$` or `` \` `` in an `Exec` value is left
/// for the quoting rules in [`exec_tokens`] to read. The one exception is
/// `\s` in an `Exec` value, which must be a space *character* and yet must
/// not separate arguments: [`exec_tokens`] sees the placeholder
/// [`ESCAPED_SPACE`] the caller substituted, never a bare space to split on.
fn unescape(value: &str) -> String {
    if !value.contains('\\') {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            // `\;` is how a list value carries a semicolon inside an item;
            // it is data, not the separator [`split_list`] splits on.
            Some(';') => out.push(';'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Stands in for a space an `Exec` value spelled `\s` while [`exec_tokens`]
/// decides where the arguments end: a real space would separate arguments,
/// and `\s` is data inside one. NUL cannot occur in a `.desktop` file read
/// as text and is not a character a command line can carry, so nothing a
/// file says collides with it.
const ESCAPED_SPACE: char = '\0';

/// [`unescape`] for the one value that is then tokenised: `\s` becomes
/// [`ESCAPED_SPACE`] instead of a space, and [`exec_tokens`] turns it back
/// into a space once the arguments are known.
fn unescape_exec(value: &str) -> String {
    if !value.contains('\\') {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // A space the file spelled `\s` is data inside one argument,
            // never the separator between arguments.
            Some('s') => out.push(ESCAPED_SPACE),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// The tokens of an `Exec` value, quoted the way the specification quotes
/// them.
///
/// Inside a quote the escapes are `\"`, `\\`, `` \` `` and `\$`; any other
/// backslash there keeps both characters. Outside a quote a backslash
/// escapes the next character literally -- `\ ` is a space inside one
/// argument, `\\` one backslash -- except that a trailing backslash is no
/// token at all: the line simply ends there. A quote where an argument is
/// already under way (`a"b c"d`) joins that argument instead of starting
/// one. [`ESCAPED_SPACE`] is a space the string rules already resolved and
/// goes back to a space character here, inside its argument.
fn exec_tokens(exec: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut quoted = false;
    let mut chars = exec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                has_token = true;
            }
            '\\' if quoted => match chars.next() {
                Some('"') => {
                    current.push('"');
                    has_token = true;
                }
                Some('\\') => {
                    current.push('\\');
                    has_token = true;
                }
                Some('`') => {
                    current.push('`');
                    has_token = true;
                }
                Some('$') => {
                    current.push('$');
                    has_token = true;
                }
                Some(ESCAPED_SPACE) => {
                    current.push(' ');
                    has_token = true;
                }
                Some(other) => {
                    current.push('\\');
                    current.push(other);
                    has_token = true;
                }
                None => {}
            },
            '\\' => match chars.next() {
                Some(ESCAPED_SPACE) => {
                    current.push(' ');
                    has_token = true;
                }
                Some(other) => {
                    current.push(other);
                    has_token = true;
                }
                // A trailing backslash escapes nothing; the line ends.
                None => {}
            },
            ESCAPED_SPACE => {
                current.push(' ');
                has_token = true;
            }
            c if c.is_whitespace() && !quoted => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            _ => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if quoted {
        return None;
    }
    if has_token {
        tokens.push(current);
    }
    (!tokens.is_empty()).then_some(tokens)
}

/// Expand the field codes from the Desktop Entry specification.
///
/// No files or URLs were supplied to the launcher, so `%f`, `%F`, `%u` and
/// `%U` disappear. They are placeholders, not options taking the next token:
/// removing `%U` from `browser %U --new-window` must leave `--new-window`.
/// `%i` is the one code that expands to two arguments; `%k` is omitted only in
/// tests that parse text without a file behind it. Deprecated and unknown
/// codes are removed, while `%%` is a literal percent sign.
fn expand_field_codes(tokens: &mut Vec<String>, name: &str, icon: &str, path: Option<&Path>) {
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    for token in tokens.drain(..) {
        if token == "%i" {
            if !icon.is_empty() {
                out.push("--icon".to_owned());
                out.push(icon.to_owned());
            }
            continue;
        }

        let mut cleaned = String::new();
        let mut chars = token.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                cleaned.push(c);
                continue;
            }
            let Some(code) = chars.next() else {
                break;
            };
            match code {
                '%' => cleaned.push('%'),
                'c' => cleaned.push_str(name),
                'k' => {
                    if let Some(path) = path {
                        cleaned.push_str(&path.to_string_lossy());
                    }
                }
                // No file or URL was supplied. `%i` is only valid as its own
                // argument; embedded, it is invalid and contributes nothing.
                'f' | 'F' | 'u' | 'U' | 'i' => {}
                // Deprecated (`d`, `D`, `n`, `N`, `v`, `m`) and unknown.
                _ => {}
            }
        }
        // An explicitly empty argument (`Exec=run ""`) is a real, spec-legal
        // argument: programs that distinguish "no argument" from "empty
        // argument" (`--title ''`) need it carried, and `sh_quote` renders it
        // `''` so the re-joined line's word splitting cannot eat it. A token
        // that only *became* empty because its field codes expanded to nothing
        // (`%U` with no files) is not an argument at all and still goes.
        if !cleaned.is_empty() || token.is_empty() {
            out.push(cleaned);
        }
    }
    *tokens = out;
}

/// The tokens back into one line, quoted for `/bin/sh`.
///
/// A token that could not be read as anything but itself goes bare; the rest
/// are single-quoted, which is the one quoting a shell cannot misread. A
/// leading `~` is expanded first, because a quote is what stops the shell
/// from doing it.
fn sh_line(tokens: &[String]) -> String {
    tokens
        .iter()
        .map(|t| expand_tilde(t))
        .map(|t| sh_quote(&t))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A leading `~`, which the shell would expand if it were bare and will not
/// expand inside the quotes `sh_line` puts on it.
fn expand_tilde(token: &str) -> String {
    if let Some(rest) = token.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{home}/{rest}");
        }
    }
    token.to_owned()
}

/// One word, quoted for `/bin/sh`.
///
/// The same rule `sh_line` applies to its tokens: bare where it could not be
/// read as anything but itself, single-quoted otherwise. For one word only:
/// a command line that is more than one word is not a word, and a quote is
/// what makes the shell look for a binary of the whole line's literal name.
/// An empty word is quoted as `''` rather than emitted bare: bare, it joins
/// the line as nothing and the shell's word splitting drops the argument,
/// which is exactly the distinction an explicitly empty argument exists for.
pub fn sh_quote(word: &str) -> String {
    if !word.is_empty()
        && word.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '/' | '.' | ',' | '=' | ':' | '@' | '+' | '%')
        })
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// Whether a binary a `TryExec` names is anywhere on the `PATH`.
fn which(binary: &str) -> bool {
    let path = Path::new(binary);
    if path.is_absolute() {
        return path.is_file();
    }
    std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|dir| !dir.is_empty())
        .any(|dir| Path::new(dir).join(binary).is_file())
}

/// The icon an entry names, as a `data:` URL the page can draw.
///
/// Nothing where the name is empty, the themes have no such icon, or the file
/// is too large to send: the row falls back to a letter, which is what the
/// tray does for an item with no icon at all.
pub fn icon_url(name: &str, theme: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    // In candidate order, not just the best one: a scalable SVG is the best
    // match at every size and can still be too large for the message cap,
    // where the 48-pixel PNG behind it is a few kilobytes and the icon the
    // row should have. Before this, a gap-sized app like GParted fell back to
    // a letter despite a perfectly good PNG in the theme.
    crate::icon::candidates(name, None, theme, ICON_SIZE)
        .into_iter()
        .find_map(|path| {
            let url = crate::icon::data_url(&path)?;
            (url.len() <= MAX_ICON_URL).then_some(url)
        })
}

/// One row of an answer: the application, and its icon as the page draws it.
///
/// The icon is a `data:` URL, or empty where the themes have nothing — the
/// row falls back to a letter for that, which is what the tray does too.
pub struct Row {
    pub app: App,
    pub icon: String,
}

/// One query, as the event loop asks it.
///
/// `generation` is the compositor's count of queries and travels back with
/// the answer, so a list that has been superseded while it was being built
/// can be recognised and dropped. `limit` is the compositor's cap on rows:
/// the shell scrolls, but a desktop with four hundred applications is a
/// filter box waiting to be typed into either way.
pub struct Query {
    pub generation: u64,
    pub filter: Option<String>,
    pub theme: String,
    pub limit: usize,
}

/// The answer to one query, sent back to the event loop.
pub struct Answer {
    pub generation: u64,
    pub rows: Vec<Row>,
}

/// What one query answers, scanning and all.
///
/// The scanner thread keeps the parsed applications briefly and resolves each
/// icon once, so ordinary keystrokes only filter that snapshot. The event loop
/// calls this full scan directly only where no worker thread could be started.
pub fn answer(
    query: &Query,
    dirs: &[PathBuf],
    desktop: &[&str],
    icons: &mut HashMap<String, Option<String>>,
) -> Answer {
    let apps = scan(dirs, desktop);
    answer_from_apps(query, &apps, icons)
}

fn answer_from_apps(
    query: &Query,
    apps: &[App],
    icons: &mut HashMap<String, Option<String>>,
) -> Answer {
    let filter = query.filter.as_deref().map(str::to_lowercase);
    let matched: Vec<&App> = apps
        .iter()
        .filter(|app| match filter.as_deref() {
            Some(filter) if !filter.is_empty() => {
                app.name.to_lowercase().contains(filter)
                    || app.detail.to_lowercase().contains(filter)
                    || app.exec.to_lowercase().contains(filter)
                    || app.app_id.to_lowercase().contains(filter)
            }
            _ => true,
        })
        .take(query.limit)
        .collect();

    let mut rows = Vec::with_capacity(matched.len());
    for app in matched {
        // The icon, resolved once and kept: the themes walk and the file read
        // are the ninety-eight milliseconds a query used to take on the event
        // loop's thread, and the names repeat across every keystroke. Keyed by
        // the theme too, because a reload that changes it must not serve the
        // old files' encodings under the new theme's name.
        let key = format!("{}\u{1}{}", query.theme, app.icon);
        let icon = match icons.get(&key) {
            Some(url) => url.clone().unwrap_or_default(),
            None => {
                let url = icon_url(&app.icon, &query.theme);
                icons.insert(key, url.clone());
                url.unwrap_or_default()
            }
        };
        rows.push(Row {
            app: app.clone(),
            icon,
        });
    }
    Answer {
        generation: query.generation,
        rows,
    }
}

/// The half of the launcher the event loop talks to.
///
/// A keystroke posts a [`Query`] here; a thread scans, resolves the icons and
/// sends the list back through a calloop channel, exactly the arrangement the
/// status sampler uses. All of it used to run on the event loop's thread,
/// which made every keystroke in the picker cost a directory walk and up to a
/// hundred icon files read and encoded while frames waited behind them.
///
/// The icon cache lives here rather than in the state, because this thread is
/// now the only thing resolving icons: a reload that changes the theme says
/// so through [`Scanner::clear_icons`], and the cache empties then and there,
/// which is the property it had when it lived on the other side of the
/// channel.
#[derive(Default)]
pub struct Scanner {
    /// The worker's one-slot mailbox, once there is a worker. A new query
    /// replaces one the worker has not started: only the newest keystroke can
    /// still be useful to the launcher.
    mailbox: Option<std::sync::Arc<Mailbox>>,
}

#[derive(Default)]
struct PendingJobs {
    query: Option<Query>,
    icons_changed: bool,
    stopping: bool,
}

struct Mailbox {
    pending: std::sync::Mutex<PendingJobs>,
    ready: std::sync::Condvar,
}

/// Package installs should appear promptly without making every keystroke
/// reread the same directory tree.
const APP_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2);

impl Scanner {
    /// Start the thread, delivering its answers through `sink`.
    ///
    /// Failing to start is not fatal: [`Scanner::online`] then says so, and
    /// the query is answered in line, which is what the launcher did before
    /// there was a thread.
    pub fn start(
        &mut self,
        sink: smithay::reexports::calloop::channel::Sender<Answer>,
    ) -> std::io::Result<()> {
        let mailbox = std::sync::Arc::new(Mailbox {
            pending: std::sync::Mutex::new(PendingJobs::default()),
            ready: std::sync::Condvar::new(),
        });
        let jobs = mailbox.clone();
        std::thread::Builder::new()
            .name("viewport-launcher".to_owned())
            .spawn(move || {
                // Read once, at birth: the directories and the desktop are
                // session constants, and reading them here keeps the thread
                // off the environment for the rest of its life.
                let dirs = directories();
                let desktop = current_desktop();
                let desktop: Vec<&str> = desktop.iter().map(String::as_str).collect();
                let mut icons: HashMap<String, Option<String>> = HashMap::new();
                let mut apps = Vec::new();
                let mut scanned_at: Option<std::time::Instant> = None;
                loop {
                    let (query, icons_changed) = {
                        let mut pending = jobs.pending.lock().unwrap_or_else(|e| e.into_inner());
                        while pending.query.is_none() && !pending.icons_changed && !pending.stopping
                        {
                            pending = jobs.ready.wait(pending).unwrap_or_else(|e| e.into_inner());
                        }
                        if pending.stopping {
                            return;
                        }
                        (
                            pending.query.take(),
                            std::mem::take(&mut pending.icons_changed),
                        )
                    };
                    if icons_changed {
                        icons.clear();
                    }
                    let Some(query) = query else { continue };
                    if scanned_at.is_none_or(|at| at.elapsed() >= APP_CACHE_TTL) {
                        apps = scan(&dirs, &desktop);
                        scanned_at = Some(std::time::Instant::now());
                    }
                    if sink
                        .send(answer_from_apps(&query, &apps, &mut icons))
                        .is_err()
                    {
                        // A closed channel is the compositor going away.
                        return;
                    }
                }
            })?;
        self.mailbox = Some(mailbox);
        Ok(())
    }

    /// Whether a scanner thread is there to ask.
    ///
    /// False means the caller scans in line rather than posting, because a
    /// query handed to nobody is a picker that waits for ever.
    pub fn online(&self) -> bool {
        self.mailbox.is_some()
    }

    /// Hand a query to the thread.
    pub fn ask(&self, query: Query) {
        if let Some(mailbox) = self.mailbox.as_ref() {
            let mut pending = mailbox.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.query = Some(query);
            drop(pending);
            mailbox.ready.notify_one();
        }
    }

    /// Empty the icon cache, because the theme changed under it.
    pub fn clear_icons(&self) {
        if let Some(mailbox) = self.mailbox.as_ref() {
            let mut pending = mailbox.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.icons_changed = true;
            drop(pending);
            mailbox.ready.notify_one();
        }
    }
}

impl Drop for Scanner {
    fn drop(&mut self) {
        if let Some(mailbox) = self.mailbox.take() {
            let mut pending = mailbox.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.stopping = true;
            drop(pending);
            mailbox.ready.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desktop() -> &'static [&'static str] {
        &["viewport", "wlroots"]
    }

    #[test]
    fn a_plain_entry_is_an_application() {
        let app = entry(
            "[Desktop Entry]\nType=Application\nName=Firefox\nExec=firefox\nIcon=firefox\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.name, "Firefox");
        assert_eq!(app.exec, "firefox");
        assert_eq!(app.icon, "firefox");
        assert_eq!(app.app_id, "firefox");
        assert!(!app.terminal);
    }

    #[test]
    fn file_and_url_field_codes_are_dropped() {
        let app = entry(
            "[Desktop Entry]\nName=Firefox\nExec=firefox --new-window %u\n",
            desktop(),
        )
        .expect("parses");
        // The code and the (absent) URL it would have named are both gone.
        assert_eq!(app.exec, "firefox --new-window");
    }

    #[test]
    fn a_field_code_does_not_consume_the_argument_after_it() {
        let app = entry(
            "[Desktop Entry]\nName=Link\nExec=x-www-browser %U https://example.com\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "x-www-browser https://example.com");
    }

    #[test]
    fn the_name_icon_and_percent_codes_expand() {
        let app = entry(
            "[Desktop Entry]\nName=Firefox\nIcon=firefox\nExec=termite -t %c %i 100%%\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "termite -t Firefox --icon firefox 100%");
    }

    #[test]
    fn an_unclosed_quote_is_not_an_application() {
        assert!(entry(
            "[Desktop Entry]\nName=Broken\nExec=run \"never closed\n",
            desktop(),
        )
        .is_none());
    }

    #[test]
    fn quotes_and_escapes_are_the_specifications_own() {
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run \"a \\\"b\\\" c\"\n",
            desktop(),
        )
        .expect("parses");
        // What the specification's quoting meant, re-quoted for the shell.
        assert_eq!(app.exec, "run 'a \"b\" c'");
    }

    #[test]
    fn an_argument_with_a_space_is_quoted_for_the_shell() {
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run --title \"two words\"\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run --title 'two words'");
    }

    #[test]
    fn an_explicitly_empty_argument_is_kept() {
        // `Exec=run ""` tokenizes to run plus an empty string — a spec-legal
        // argument, and the only way to say "empty argument" rather than "no
        // argument" for the `--title ''` style flags that distinguish them.
        // It used to be dropped here and word splitting would have eaten it
        // regardless; it survives as `''` now.
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run --title \"\"\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run --title ''");
        // A field code that expands to nothing is still not an argument:
        // only an explicitly empty one is.
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run %U --title \"\"\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run --title ''");
        // And a command that is empty is still no entry at all.
        assert!(entry("[Desktop Entry]\nName=Thing\nExec=\"\"\n", desktop()).is_none());
    }

    #[test]
    fn a_terminal_entry_says_so() {
        let app = entry(
            "[Desktop Entry]\nName=htop\nExec=htop\nTerminal=true\n",
            desktop(),
        )
        .expect("parses");
        assert!(app.terminal);
    }

    #[test]
    fn hidden_and_no_display_are_not_shown() {
        for key in ["Hidden=true", "NoDisplay=true"] {
            assert!(
                entry(
                    &format!("[Desktop Entry]\nName=X\nExec=x\n{key}\n"),
                    desktop()
                )
                .is_none(),
                "{key} is shown"
            );
        }
    }

    #[test]
    fn not_show_in_hides_on_the_named_desktop() {
        let text = "[Desktop Entry]\nName=X\nExec=x\nNotShowIn=GNOME;viewport\n";
        assert!(entry(text, desktop()).is_none());
        // A desktop that is not named shows.
        let text = "[Desktop Entry]\nName=X\nExec=x\nNotShowIn=GNOME\n";
        assert!(entry(text, desktop()).is_some());
    }

    #[test]
    fn only_show_in_shows_only_on_the_named_desktops() {
        let text = "[Desktop Entry]\nName=X\nExec=x\nOnlyShowIn=KDE\n";
        assert!(entry(text, desktop()).is_none());
        let text = "[Desktop Entry]\nName=X\nExec=x\nOnlyShowIn=KDE;Viewport\n";
        assert!(entry(text, desktop()).is_some());
        // No list at all is every desktop.
        let text = "[Desktop Entry]\nName=X\nExec=x\n";
        assert!(entry(text, desktop()).is_some());
    }

    #[test]
    fn a_link_is_not_an_application() {
        assert!(entry(
            "[Desktop Entry]\nName=Example\nURL=https://example.com\n",
            desktop()
        )
        .is_none());
        // An explicit Type wins over what the fields imply.
        assert!(entry(
            "[Desktop Entry]\nType=Application\nName=X\nExec=x\nURL=https://example.com\n",
            desktop(),
        )
        .is_some());
    }

    #[test]
    fn an_entry_without_a_name_or_a_command_is_nothing() {
        assert!(entry("[Desktop Entry]\nExec=x\n", desktop()).is_none());
        assert!(entry("[Desktop Entry]\nName=X\n", desktop()).is_none());
    }

    #[test]
    fn try_exec_checks_the_binary() {
        // /bin/sh exists on every machine this runs on.
        let shown = entry(
            "[Desktop Entry]\nName=X\nExec=x\nTryExec=/bin/sh\n",
            desktop(),
        );
        assert!(shown.is_some());
        let hidden = entry(
            "[Desktop Entry]\nName=X\nExec=x\nTryExec=/no/such/binary-viewport-test\n",
            desktop(),
        );
        assert!(hidden.is_none());
    }

    #[test]
    fn only_the_desktop_entry_section_is_read() {
        let app = entry(
            "[Desktop Action copy]\nName=Copy\n[Desktop Entry]\nName=X\nExec=x\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.name, "X");
    }

    #[test]
    fn locale_variants_do_not_replace_the_base_keys() {
        let app = entry(
            "[Desktop Entry]\nName=Firefox\nName[de]=Feuerfuchs\nExec=firefox\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.name, "Firefox");
    }

    #[test]
    fn startup_wm_class_is_the_app_id() {
        let app = entry(
            "[Desktop Entry]\nName=Firefox\nExec=/usr/lib/firefox/firefox\nStartupWMClass=Navigator\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.app_id, "Navigator");
    }

    #[test]
    fn the_detail_is_keywords_or_the_main_category() {
        let app = entry(
            "[Desktop Entry]\nName=X\nExec=x\nKeywords=web;browser;www\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.detail, "web, browser, www");

        let app = entry(
            "[Desktop Entry]\nName=X\nExec=x\nCategories=Network;X-WebBrowser;\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.detail, "Network");
    }

    #[test]
    fn the_scanner_mailbox_keeps_only_the_newest_query() {
        let mailbox = std::sync::Arc::new(Mailbox {
            pending: std::sync::Mutex::new(PendingJobs::default()),
            ready: std::sync::Condvar::new(),
        });
        let scanner = Scanner {
            mailbox: Some(mailbox.clone()),
        };
        for generation in 1..=3 {
            scanner.ask(Query {
                generation,
                filter: Some(generation.to_string()),
                theme: "hicolor".to_owned(),
                limit: 10,
            });
        }

        let pending = mailbox.pending.lock().expect("the mailbox");
        let query = pending.query.as_ref().expect("the newest query");
        assert_eq!(query.generation, 3);
        assert_eq!(query.filter.as_deref(), Some("3"));
        drop(pending);
    }

    #[test]
    fn a_scan_reads_the_first_directory_that_has_the_file() {
        let dir = test_dir("scan");
        let user = dir.join("user");
        let system = dir.join("system");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        std::fs::write(
            user.join("thing.desktop"),
            "[Desktop Entry]\nName=User Thing\nExec=user-thing\n",
        )
        .unwrap();
        std::fs::write(
            system.join("thing.desktop"),
            "[Desktop Entry]\nName=System Thing\nExec=system-thing\n",
        )
        .unwrap();
        std::fs::write(
            system.join("other.desktop"),
            "[Desktop Entry]\nName=Other\nExec=other\n",
        )
        .unwrap();
        // A file that is not a .desktop is not an entry.
        std::fs::write(user.join("readme.txt"), "not an entry").unwrap();

        let apps = scan(&[user, system], desktop());
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].name, "Other");
        assert_eq!(apps[1].name, "User Thing");
        assert_eq!(apps[1].exec, "user-thing");
    }

    #[test]
    fn a_scan_reads_nested_desktop_ids_and_overrides_the_same_id() {
        let dir = test_dir("nested");
        let user = dir.join("user");
        let system = dir.join("system");
        std::fs::create_dir_all(user.join("kde")).unwrap();
        std::fs::create_dir_all(system.join("kde")).unwrap();
        std::fs::write(
            user.join("kde/thing.desktop"),
            "[Desktop Entry]\nName=Nested User Thing\nExec=user-thing %k\n",
        )
        .unwrap();
        std::fs::write(
            system.join("kde/thing.desktop"),
            "[Desktop Entry]\nName=Nested System Thing\nExec=system-thing\n",
        )
        .unwrap();
        std::fs::write(
            system.join("thing.desktop"),
            "[Desktop Entry]\nName=Top-level Thing\nExec=top-level\n",
        )
        .unwrap();

        let apps = scan(&[user.clone(), system], desktop());
        assert_eq!(apps.len(), 2);
        let nested = apps
            .iter()
            .find(|app| app.name == "Nested User Thing")
            .expect("the nested override");
        assert!(nested
            .exec
            .contains(user.join("kde/thing.desktop").to_string_lossy().as_ref()));
        assert!(apps.iter().any(|app| app.name == "Top-level Thing"));
    }

    // --- Hardening tests: quoted/escaped args, field codes, trimming ---

    #[test]
    fn a_quoted_executable_with_spaces_parses() {
        // Spec: quoting applies to the executable name/path too.
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=\"/usr/My Apps/run\" --flag\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "'/usr/My Apps/run' --flag");
        assert_eq!(app.app_id, "run");
    }

    #[test]
    fn a_backslash_escaped_space_outside_quotes_joins_one_argument() {
        // Outside quotes a backslash escapes the next character (the
        // string-value `\\s` rule turns this into a space before exec
        // tokenising; both spellings join one argument).
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run /usr/My\\ Apps/run\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run '/usr/My Apps/run'");
        let app =
            entry("[Desktop Entry]\nName=Thing\nExec=run a\\sb\n", desktop()).expect("parses");
        assert_eq!(app.exec, "run 'a b'");
    }

    #[test]
    fn all_file_and_url_field_codes_drop_without_files() {
        for code in ["%f", "%F", "%u", "%U"] {
            let app = entry(
                &format!("[Desktop Entry]\nName=Thing\nExec=run {code} --flag\n"),
                desktop(),
            )
            .unwrap_or_else(|| panic!("{code} parses"));
            assert_eq!(app.exec, "run --flag", "{code}");
        }
        // Embedded in a larger argument they contribute nothing.
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run --opt=%f --other=[%U]\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run --opt= '--other=[]'");
    }

    #[test]
    fn the_icon_code_expands_to_no_arguments_without_an_icon() {
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run %i --flag\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run --flag");
        // `%i` embedded in another argument is invalid and contributes
        // nothing (it is only valid as its own argument).
        let app = entry(
            "[Desktop Entry]\nName=Thing\nIcon=thing\nExec=run x%iy\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run xy");
    }

    #[test]
    fn the_desktop_file_code_is_dropped_without_a_path() {
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run %k --flag\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run --flag");
        // Embedded: contributes nothing, the rest of the token survives.
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run --file=%k\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run --file=");
    }

    #[test]
    fn the_name_code_expands_as_one_argument_even_with_spaces() {
        let app = entry("[Desktop Entry]\nName=My App\nExec=run %c\n", desktop()).expect("parses");
        assert_eq!(app.exec, "run 'My App'");
    }

    #[test]
    fn a_lone_percent_and_unknown_codes_drop_cleanly() {
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run 100% %x %d %v\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run 100");
    }

    #[test]
    fn missing_or_whitespace_name_and_exec_are_nothing() {
        // Whitespace-only values are as absent as absent ones.
        assert!(entry("[Desktop Entry]\nName=  \nExec=x\n", desktop()).is_none());
        assert!(entry("[Desktop Entry]\nName=X\nExec=  \n", desktop()).is_none());
        assert!(entry("[Desktop Entry]\nName=X\nExec=\n", desktop()).is_none());
        // A command that is only a dropped field code expands away: no entry.
        assert!(entry("[Desktop Entry]\nName=X\nExec=%U\n", desktop()).is_none());
        // A whitespace-only quoted command word is still a word: the
        // launcher does not judge what a program's name may be, and the
        // shell will report it missing when it is run.
        let app = entry("[Desktop Entry]\nName=X\nExec=\" \"\n", desktop()).expect("parses");
        assert_eq!(app.exec, "' '");
    }

    #[test]
    fn try_exec_absent_shows_and_present_missing_binary_hides() {
        // Absent TryExec: shown.
        assert!(entry("[Desktop Entry]\nName=X\nExec=x\n", desktop()).is_some());
        // Present and resolvable (bare name on PATH, absolute path):
        assert!(entry("[Desktop Entry]\nName=X\nExec=x\nTryExec=sh\n", desktop()).is_some());
        assert!(entry(
            "[Desktop Entry]\nName=X\nExec=x\nTryExec=/bin/sh\n",
            desktop()
        )
        .is_some());
        // Present but unresolvable: hidden, bare or absolute.
        assert!(entry(
            "[Desktop Entry]\nName=X\nExec=x\nTryExec=no-such-binary-viewport-test\n",
            desktop()
        )
        .is_none());
        assert!(entry(
            "[Desktop Entry]\nName=X\nExec=x\nTryExec=/no/such/binary-viewport-test\n",
            desktop()
        )
        .is_none());
    }

    #[test]
    fn a_localized_name_before_the_base_does_not_hide_the_entry() {
        // Some generators emit Name[xx] first; the base Name still counts.
        let app = entry(
            "[Desktop Entry]\nName[de]=Feuerfuchs\nName=Firefox\nExec=firefox\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.name, "Firefox");
        // And an entry with ONLY a localized name has no display name here:
        // there is no locale negotiation, so the base key is required.
        assert!(entry(
            "[Desktop Entry]\nName[de]=Feuerfuchs\nExec=firefox\n",
            desktop()
        )
        .is_none());
    }

    #[test]
    fn whitespace_and_comments_are_trimmed() {
        // Comments (`#` and, tolerated, `;`), blank lines, whitespace
        // around keys, `=`, values and section headers.
        let app = entry(
            "# leading comment\n; another comment\n\n  [Desktop Entry]  \n\n  # inside\n  Name  =  Spaced Name  \n\tExec\t=\trun --flag\t\nIcon = thing \n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.name, "Spaced Name");
        assert_eq!(app.exec, "run --flag");
        assert_eq!(app.icon, "thing");
        // A comment line after the fields does not resurrect anything.
        let app =
            entry("[Desktop Entry]\nName=X\nExec=x\n#Exec=evil\n", desktop()).expect("parses");
        assert_eq!(app.exec, "x");
    }

    #[test]
    fn string_escapes_in_values_are_unescaped() {
        // `\s` is a space, `\t` a tab, `\\` one backslash (string-value
        // escape rules, applied before Exec quoting).
        let app = entry(
            "[Desktop Entry]\nName=Back\\\\slash\\sAnd\\tTab\nExec=x\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.name, "Back\\slash And\tTab");
        // In a quoted Exec argument: the file's four backslashes are one
        // literal backslash after the string rule, then quoting's pair is
        // one backslash.
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run \"C:\\\\path\"\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run 'C:\\path'");
        // `\\$` is a literal dollar (string rule leaves `\$`, quoting
        // turns it into `$`); a bare `$` inside quotes stays literal too.
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run \"\\$HOME\"\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run '$HOME'");
        // `\;` inside a list value does not split it.
        let app = entry(
            "[Desktop Entry]\nName=X\nExec=x\nCategories=Foo\\;Bar;Baz\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.detail, "Foo;Bar");
    }

    #[test]
    fn quotes_inside_an_argument_join_it() {
        // `a"b c"d` is one argument, `ab cd` — quoting may appear anywhere.
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run a\"b c\"d e\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, "run 'ab cd' e");
        // A single quote is an ordinary character in Exec values (only a
        // double quote quotes); it is re-quoted for the shell.
        let app = entry(
            "[Desktop Entry]\nName=Thing\nExec=run --title 'two words'\n",
            desktop(),
        )
        .expect("parses");
        assert_eq!(app.exec, r"run --title ''\''two' 'words'\'''");
    }

    #[test]
    fn a_scan_sorts_by_name() {
        let dir = test_dir("sort");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("b.desktop"),
            "[Desktop Entry]\nName=Bravo\nExec=b\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("a.desktop"),
            "[Desktop Entry]\nName=alpha\nExec=a\n",
        )
        .unwrap();
        let apps = scan(&[dir], desktop());
        assert_eq!(
            apps.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            ["alpha", "Bravo"]
        );
    }

    /// A scratch directory that cannot collide with another test's: the tests
    /// run in threads of one process, and a shared name is a race.
    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "viewport-launcher-test-{}-{}-{name}",
            std::process::id(),
            std::thread::current()
                .name()
                .unwrap_or("test")
                .replace(' ', "_")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
