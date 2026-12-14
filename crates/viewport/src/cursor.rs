// SPDX-License-Identifier: GPL-3.0-or-later
//
// The pointer image. Ports the cursor half of src/input.c.
//
// Two sources, and the compositor has to draw both. A client that has focus
// may set its own cursor surface — a text field asking for an I-beam — and
// everywhere else the compositor draws a theme cursor of its own. wlroots
// packaged both behind wlr_cursor; Smithay does not, so the theme half lives
// here.
//
// The shell is not involved. It cannot be: the pointer has to keep moving
// while the page is busy, and a cursor drawn in DOM would lag a slow frame.

use std::collections::HashMap;
use std::io::Read as _;
use std::time::{Duration, Instant};

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::memory::MemoryRenderBuffer;
use smithay::utils::{Logical, Physical, Point, Rectangle, Size, Transform};

/// One frame of a themed cursor, ready to draw.
#[derive(Clone)]
pub struct Image {
    pub buffer: MemoryRenderBuffer,
    /// The whole image, in the buffer's own coordinates. The buffer is built at
    /// scale 1, so this is its size in pixels.
    pub src: Rectangle<f64, Logical>,
    /// How big to draw it — the size that was asked for, not the size the theme
    /// happened to ship.
    pub size: Size<i32, Logical>,
    /// Where the pointer actually is within the image, at that drawn size.
    pub hotspot: Point<i32, Physical>,
}

/// When each frame of an animation is due.
///
/// A theme stores a delay per frame and the compositor has to answer two
/// questions from it: which frame a presentation time lands in, and when the
/// next one comes due. Both come out of one walk, so the image a render draws
/// and the deadline it arms cannot disagree about where a boundary is.
///
/// Kept apart from the images because this is arithmetic over a handful of
/// millisecond counts — the part worth testing without a renderer, and the
/// part an animated cursor on a quiet desktop is entirely made of.
#[derive(Default)]
pub(crate) struct Timeline {
    /// How long each frame lasts, in the theme's order.
    delays: Vec<u32>,
    /// The sum of `delays`, so the frame for a time is a modulo. Zero when the
    /// theme shipped no timing data at all.
    total: u32,
}

impl Timeline {
    fn new(delays: Vec<u32>) -> Self {
        let total = delays
            .iter()
            .fold(0u32, |sum, delay| sum.saturating_add(*delay));
        Self { delays, total }
    }

    /// Whether there is anything to advance: more than one frame, and some
    /// time to spend on them.
    ///
    /// One frame with a delay is a still cursor, not a slow one, and an
    /// animation whose every delay is zero has no timing data to go on. The
    /// first frame is the honest reading of both, and it is what keeps the
    /// render loop from scheduling frames for a cursor that never changes.
    fn animates(&self) -> bool {
        self.delays.len() > 1 && self.total > 0
    }

    /// The frame on screen `millis` after the compositor started, and how long
    /// until the next one replaces it.
    ///
    /// `None` for the second value is a still cursor: nothing is due, and the
    /// caller must not ask for a frame on its behalf.
    fn at(&self, millis: u64) -> (usize, Option<Duration>) {
        if !self.animates() {
            return (0, None);
        }
        let mut at = (millis % u64::from(self.total)) as u32;
        for (index, delay) in self.delays.iter().enumerate() {
            if at < *delay {
                // Inside this frame, with `delay - at` left of it.
                return (index, Some(Duration::from_millis(u64::from(delay - at))));
            }
            at -= *delay;
        }
        // Only reachable through a delay that sums past `u32` or a zero-length
        // frame at the very end: restart rather than show a frame no delay
        // named.
        (0, Some(Duration::from_millis(u64::from(self.total))))
    }
}

/// A loaded theme, one cursor at a time.
pub struct Cursor {
    /// Every image of one shape, in the order the theme animates them.
    frames: Vec<Image>,
    timeline: Timeline,
}

impl Cursor {
    /// The image to draw at `millis` since the compositor started, and how long
    /// until the next one is due.
    fn frame_at(&self, millis: u64) -> (&Image, Option<Duration>) {
        let (index, next) = self.timeline.at(millis);
        // A timeline is built from the same delay list as the frames, and the
        // clamp is only here so a subtraction that somehow disagreed with the
        // frame list cannot index past it.
        let index = index.min(self.frames.len().saturating_sub(1));
        (&self.frames[index], next)
    }
}

/// What a themed cursor shows at one moment, and when to ask for the next.
pub struct Step {
    /// The image to draw now.
    pub image: Image,
    /// How long until the frame on screen is replaced. `None` for a still
    /// cursor, and the render loop arms nothing for one.
    pub next: Option<Duration>,
}

/// Every cursor that has been asked for, loaded once.
///
/// Keyed by name and then by scale so a lookup can borrow the name it was
/// asked with. A single `(String, i32)` key meant `load` built a `String` on
/// every call — and it is called once per frame to draw the pointer, so a
/// still desktop allocated and hashed a name sixty times a second to find a
/// cursor that was already loaded.
pub struct Theme {
    name: String,
    size: u32,
    /// Whether hyprcursor themes are consulted first, `cursor:enable_hyprcursor`.
    ///
    /// Kept on the theme rather than read from the configuration at lookup
    /// time because lookup happens once per loaded cursor and the field is
    /// what decides where the images come from.
    hyprcursor: bool,
    /// The hyprcursor theme `name` resolves to, read once at construction.
    ///
    /// `None` is the ordinary case on a machine with only XCursor themes
    /// installed, and it is also what a theme that failed to parse leaves
    /// behind — both fall through to the XCursor loader below.
    hypr: Option<crate::hyprcursor::Theme>,
    loaded: HashMap<String, HashMap<i32, Option<Cursor>>>,
}

impl Theme {
    /// The theme asked for by name and size, the environment left alone.
    ///
    /// The honest constructor, and the one everything past start-up uses: a
    /// reload already knows the pair it wants, and the alternative used to be
    /// writing `XCURSOR_THEME` and `XCURSOR_SIZE` into environ for
    /// [`Theme::new`] to read straight back — a setenv on a live process,
    /// undefined against every thread that might be mid-getenv.
    ///
    /// `hyprcursor` is `cursor:enable_hyprcursor`: when false the theme is
    /// loaded from the XCursor files under the same name, which is what a user
    /// who turned the format off asked for.
    pub fn named(name: impl Into<String>, size: u32, hyprcursor: bool) -> Self {
        let name = name.into();
        let hypr = hyprcursor
            .then(|| crate::hyprcursor::named(&name))
            .flatten();
        Self {
            name,
            size,
            hyprcursor,
            hypr,
            loaded: HashMap::new(),
        }
    }

    /// The theme named by the environment, as every toolkit resolves it.
    ///
    /// For start-up only, where the environment *is* the configuration: the
    /// values are written once in `main`, before any thread exists to race
    /// the read, and never written again afterwards. A reload comes through
    /// [`Theme::named`] instead.
    ///
    /// Hyprland's pair comes first when it is set: `HYPRCURSOR_THEME` and
    /// `HYPRCURSOR_SIZE` name the hyprcursor theme, `XCURSOR_THEME` and
    /// `XCURSOR_SIZE` the XCursor one, and a session that exported both means
    /// the former for the format this compositor reads first. The same pair is
    /// what the two variables fall back to when only the XCursor ones are set.
    pub fn new() -> Self {
        let hyprcursor = true;
        let from_env = |hypr: &str, xcursor: &str| {
            std::env::var(hypr)
                .ok()
                .or_else(|| std::env::var(xcursor).ok())
        };
        let name =
            from_env("HYPRCURSOR_THEME", "XCURSOR_THEME").unwrap_or_else(|| "default".to_owned());
        let size = from_env("HYPRCURSOR_SIZE", "XCURSOR_SIZE")
            .and_then(|s| s.parse().ok())
            .unwrap_or(24);
        let hypr = hyprcursor
            .then(|| crate::hyprcursor::named(&name))
            .flatten();
        Self {
            name,
            size,
            hyprcursor,
            hypr,
            loaded: HashMap::new(),
        }
    }

    /// Whether this theme consults hyprcursor themes first.
    pub fn hyprcursor_enabled(&self) -> bool {
        self.hyprcursor
    }

    /// The theme's name, as the settings portal reports it. A toolkit that is
    /// told a different one draws a different cursor from the compositor.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The size in the same units the portal and every toolkit use.
    pub fn size(&self) -> u32 {
        self.size
    }

    /// Load `name` at `scale`, or fall back through the names that mean the
    /// same thing.
    ///
    /// Themes disagree about which name is canonical — a theme with only
    /// `left_ptr` and one with only `default` are both common — so a miss on
    /// the requested name is not the same as having no cursor.
    fn load(&mut self, name: &str, scale: i32) -> Option<&Cursor> {
        if !self
            .loaded
            .get(name)
            .is_some_and(|by_scale| by_scale.contains_key(&scale))
        {
            let cursor = self.load_uncached(name, scale);
            self.loaded
                .entry(name.to_owned())
                .or_default()
                .insert(scale, cursor);
        }
        self.loaded
            .get(name)
            .and_then(|by_scale| by_scale.get(&scale))
            .and_then(|c| c.as_ref())
    }

    /// The themes to look in, in order.
    ///
    /// The configured name first, then the same name with spaces as hyphens,
    /// then the usual fallbacks. The hyphen form matters: a theme directory is
    /// `Bibata-Modern-Classic` while XCURSOR_THEME is often set to the
    /// display name `Bibata Modern Classic`, and looking only for the literal
    /// value finds nothing — which presents as a compositor with no pointer
    /// rather than as a misconfigured theme.
    fn theme_names(&self) -> Vec<String> {
        let mut names = vec![self.name.clone()];
        let hyphenated = self.name.replace(' ', "-");
        if hyphenated != self.name {
            names.push(hyphenated);
        }
        for fallback in ["default", "Adwaita", "Vanilla-DMZ"] {
            if !names.iter().any(|n| n == fallback) {
                names.push(fallback.to_owned());
            }
        }
        names
    }

    fn load_uncached(&self, name: &str, scale: i32) -> Option<Cursor> {
        let scale = scale.max(1);
        let wanted = wanted_size(self.size, scale);

        // The hyprcursor theme first, when there is one and the format is
        // enabled. A miss here — a shape the theme does not ship, or an SVG
        // shape this compositor cannot render — falls through to the XCursor
        // files under the same theme name rather than leaving no pointer.
        if let Some(loaded) = self.load_hyprcursor(name, wanted, scale) {
            return Some(loaded);
        }

        let mut names = vec![name];
        for alias in ALIASES {
            if alias.contains(&name) {
                names.extend(alias.iter().copied());
            }
        }

        let path = self.theme_names().into_iter().find_map(|theme_name| {
            let theme = xcursor::CursorTheme::load(&theme_name);
            names.iter().find_map(|n| theme.load_icon(n))
        })?;
        // Capped before the parser sees a byte. `fs::read` alone slurps the
        // whole file, so a hostile or corrupt theme file — one placed in a
        // corner of the theme search path by anything that can write there
        // — was read unbounded into memory on the render thread's first
        // miss for that shape. An XCursor file is a handful of PNGs; 16 MiB
        // is orders of magnitude past any theme that ships, and past the
        // cap the file is simply not a cursor this compositor will load.
        let bytes = read_xcursor_capped(&path)?;
        let images = xcursor::parser::parse_xcursor(&bytes)?;

        // The size closest to what was asked for. Themes ship a handful of
        // fixed sizes and rarely the exact one — the images are picked for
        // resolution, and the drawn size comes from the configuration below.
        let best = images
            .iter()
            .map(|image| image.size)
            .min_by_key(|size| (*size as i32 - wanted as i32).abs())?;

        // Images and their delays in one pass, so a frame list and the timing
        // that drives it cannot get out of step. A theme that ships one frame,
        // or several with no delays between them, is a still cursor rather than
        // a broken one — the timeline is what decides that.
        let loaded: Vec<(Image, u32)> = images
            .iter()
            .filter(|image| image.size == best)
            .map(|image| {
                // xcursor decodes to ARGB in native byte order, which on a
                // little-endian machine is B, G, R, A in memory — the same
                // order DRM's ARGB8888 names from the low byte up.
                //
                // At scale 1, because the drawn size is given explicitly: the
                // buffer's own scale would only ever say "as many pixels as the
                // theme shipped", which is the thing that ignored the setting.
                let buffer = MemoryRenderBuffer::from_slice(
                    &image.pixels_rgba,
                    Fourcc::Argb8888,
                    (image.width as i32, image.height as i32),
                    1,
                    Transform::Normal,
                    None,
                );
                let drawn = Image {
                    buffer,
                    src: Rectangle::from_size((image.width as f64, image.height as f64).into()),
                    size: (
                        logical(image.width, best, wanted, scale),
                        logical(image.height, best, wanted, scale),
                    )
                        .into(),
                    hotspot: (
                        rescale(image.xhot, best, wanted),
                        rescale(image.yhot, best, wanted),
                    )
                        .into(),
                };
                (drawn, image.delay)
            })
            .collect();

        if loaded.is_empty() {
            return None;
        }
        let (frames, delays): (Vec<Image>, Vec<u32>) = loaded.into_iter().unzip();
        Some(Cursor {
            frames,
            timeline: Timeline::new(delays),
        })
    }

    /// A cursor from the hyprcursor theme, at `wanted` physical pixels.
    ///
    /// The reference loader matches a shape by its directory name or its
    /// `define_override` list; the alias groups here are the same ones the
    /// XCursor path walks, on top of that, because a theme that ships only
    /// `left_ptr` should still answer `default` and a theme that ships only
    /// `default` should still answer `left_ptr`.
    fn load_hyprcursor(&self, name: &str, wanted: u32, scale: i32) -> Option<Cursor> {
        let theme = self.hypr.as_ref()?;
        let mut names = vec![name];
        for alias in ALIASES {
            if alias.contains(&name) {
                names.extend(alias.iter().copied());
            }
        }
        let mut loaded = None;
        for candidate in names {
            if let Some(shape) = theme.shape(candidate, wanted) {
                loaded = Some(shape);
                break;
            }
        }
        let loaded = loaded?;
        let drawn = loaded.width;
        let drawn_height = loaded.height;
        tracing::debug!(
            "cursor: hyprcursor theme {:?} answers {name} at {drawn}x{drawn_height}",
            theme.name()
        );
        // The logical size is what the pointer is asked for; the buffer holds
        // the pixels the theme (or the resampler) produced, drawn at that
        // physical size by the renderer.
        let logical = ((f64::from(drawn) / f64::from(scale.max(1))).round() as i32).max(1);
        let loaded: Vec<(Image, u32)> = loaded
            .frames
            .into_iter()
            .map(|frame| {
                let picture = Image {
                    buffer: MemoryRenderBuffer::from_slice(
                        &premultiplied_bgra(&frame.pixels),
                        Fourcc::Argb8888,
                        (drawn as i32, drawn_height as i32),
                        1,
                        Transform::Normal,
                        None,
                    ),
                    src: Rectangle::from_size((f64::from(drawn), f64::from(drawn_height)).into()),
                    size: (logical, logical).into(),
                    hotspot: loaded.hotspot.into(),
                };
                (picture, frame.delay)
            })
            .collect();
        if loaded.is_empty() {
            return None;
        }
        let (frames, delays): (Vec<Image>, Vec<u32>) = loaded.into_iter().unzip();
        Some(Cursor {
            frames,
            timeline: Timeline::new(delays),
        })
    }

    /// What to draw for `name` at `scale` and `millis`, and when that changes.
    ///
    /// The second half of the answer is what the render loop schedules its
    /// next frame from: a spinner the theme animated has nothing else to ask
    /// for a redraw on a desktop where nothing is moving. `None` there is a
    /// still cursor and schedules nothing.
    ///
    /// A cache miss here loads a shape — directory walks, a file read, a PNG
    /// decode — on whatever thread called it, which is the render thread. See
    /// [`Theme::preload`]: everything [`SHAPES`] names is loaded when the
    /// theme is applied, so the render path only ever hits the cache.
    pub fn image(&mut self, name: &str, scale: i32, millis: u64) -> Option<Step> {
        let cursor = self.load(name, scale)?;
        let (image, next) = cursor.frame_at(millis);
        Some(Step {
            image: image.clone(),
            next,
        })
    }

    /// Load every shape the pointer can be given, at each of `scales`.
    ///
    /// [`Theme::image`] runs in the render path, once per frame, and a miss
    /// there is an XCursor directory walk, a file read and a PNG decode on the
    /// thread that owes the output a frame — a visible hitch the first time a
    /// window edge is grabbed, a link is hovered or a page sets a crosshair.
    /// The theme is a configuration value, so the cost belongs where it is
    /// applied: after this returns, every name in [`SHAPES`] is either loaded
    /// or recorded as missing at that scale, and a frame that asks for one
    /// only reads the cache.
    ///
    /// A shape the theme does not ship is cached as absent rather than
    /// retried, exactly as a miss from the render path would have been — the
    /// difference is that the walk happens once, here, and not inside a frame.
    pub fn preload(&mut self, scales: impl IntoIterator<Item = i32>) {
        for scale in scales {
            // The same clamp `load` applies, so a hostile scale cannot make
            // the preload and the frame cache under different keys.
            let scale = scale.max(1);
            for name in SHAPES {
                let _ = self.load(name, scale);
            }
        }
    }
}

/// The scale a themed cursor is loaded at, from an output's fractional scale.
///
/// [`Theme::image`] keys its cache by this integer, and the preload has to ask
/// for the same key or every cursor it loaded sits under a scale no frame ever
/// looks up — the miss would be back on the render thread and the preload
/// would be pure cost. One function so the two cannot drift: fractional scales
/// round up, which is what an output at 1.25 draws (2), and a non-finite or
/// non-positive scale is the 1 the frame's own geometry already falls back to.
pub(crate) fn render_scale(scale: f64) -> i32 {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    scale.ceil().clamp(1.0, f64::from(i32::MAX)) as i32
}

/// A measurement from an image the theme shipped at `have`, in the physical
/// pixels of one drawn at `wanted`.
///
/// Themes ship fixed sizes — 24, 32, 48 — and a size between them used to be
/// answered with the nearest image drawn at its own resolution, which is a
/// pointer that ignores the setting. Drawing the nearest image at the size that
/// was asked for is what every toolkit does with the same files.
fn rescale(value: u32, have: u32, wanted: u32) -> i32 {
    if have == 0 {
        return value as i32;
    }
    (value as f64 * wanted as f64 / have as f64).round() as i32
}

/// The same, in the logical pixels the render element wants: an output at
/// scale 2 draws a 24px cursor 48 pixels tall, and says so by asking for 24.
fn logical(value: u32, have: u32, wanted: u32, scale: i32) -> i32 {
    let physical = rescale(value, have, wanted) as f64;
    ((physical / scale.max(1) as f64).round() as i32).max(1)
}

/// The physical size an icon is loaded at: the configured size times the
/// output scale, with the scale clamped at 1.
///
/// Neither side is bounded — a config file may name any size, and an output
/// any scale — and the plain `i32` multiply this replaced panicked in a debug
/// build on a large pair before the theme was even read. Saturating turns the
/// hostile pair into the largest representable icon; every sane pair is
/// unchanged.
fn wanted_size(size: u32, scale: i32) -> u32 {
    let scale = scale.max(1);
    (size.min(i32::MAX as u32) as i32)
        .saturating_mul(scale)
        .max(1) as u32
}

/// Straight RGBA to the premultiplied BGRA byte order `Argb8888` names.
///
/// XCursor stores its pixels premultiplied already; hyprcursor's PNGs are
/// straight alpha, which is what `png` decodes them to. The renderer draws the
/// buffer through `Fourcc::Argb8888`, so the bytes are reordered to the order
/// that format names from the low byte up and the colours are premultiplied
/// here — the one conversion the format requires of a loader.
pub(crate) fn premultiplied_bgra(pixels: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; pixels.len()];
    for (dst, src) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(pixels.as_chunks::<4>().0)
    {
        let alpha = u32::from(src[3]);
        let scale = |channel: u8| ((u32::from(channel) * alpha + 127) / 255) as u8;
        dst[0] = scale(src[2]);
        dst[1] = scale(src[1]);
        dst[2] = scale(src[0]);
        dst[3] = src[3];
    }
    out
}

/// Read an XCursor file, refusing anything past [`MAX_XCURSOR_BYTES`].
///
/// The cap is enforced while reading — `take(cap + 1)`, then a length
/// check — rather than by stat first, because stat says what the file
/// claimed to be when it was asked and a file that grows between the
/// question and the read would still be slurped whole. One byte past
/// the cap is the refusal: a file of exactly the cap loads, and one
/// byte more does not, which is the boundary the test pins.
fn read_xcursor_capped(path: &std::path::Path) -> Option<Vec<u8>> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_XCURSOR_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_XCURSOR_BYTES {
        return None;
    }
    Some(bytes)
}

/// The most an XCursor file may weigh and still be parsed.
const MAX_XCURSOR_BYTES: u64 = 16 * 1024 * 1024;

/// Names that different themes use for the same cursor.
///
/// Aligned with the `cursor-icon` crate's `alt_names` — they are the
/// legacy X11 spellings for the same shapes, and a theme that ships
/// only those should answer every `CursorIcon` name the protocol can
/// send. Two deliberate differences from the crate's list, both forced
/// by the shape of this table:
///
/// - Groups are keyed by the canonical name a lookup asks for, and
///   `grab`/`grabbing` are kept apart from `move`/`all-scroll`. The
///   crate folds `fleur` into `grab` and `move` into `all-resize`;
///   this table answers `move` with `fleur` (the X11 name every theme
///   ships for it) and keeps `grab` on the open hand alone, so a
///   drag that asked for `grab` never draws the four-headed arrow.
/// - `bedlam`/size spellings that no theme ships (`sb_*`, `size_*`
///   beyond the double-arrows) are kept where the crate has them, so
///   an older theme still resolves.
///
/// Missing from the old table and now present: `left_arrow`,
/// `question_arrow` (help), `plus` (cell), `link` (alias), `circle`
/// (no-drop) and `right_side` (e-resize) — the crate's names for
/// shapes this compositor previously had no fallback for at all, which
/// presented as the default arrow in a help cursor or a link.
const ALIASES: &[&[&str]] = &[
    &[
        "default",
        "left_ptr",
        "arrow",
        "top_left_arrow",
        "left_arrow",
    ],
    &["help", "question_arrow", "whats_this"],
    &["text", "xterm", "ibeam"],
    &["pointer", "hand", "hand1", "hand2", "pointing_hand"],
    &["wait", "watch"],
    &["progress", "left_ptr_watch", "half-busy"],
    &["cell", "plus"],
    &["alias", "link"],
    &["crosshair", "cross"],
    &["move", "fleur", "size_all", "all-scroll"],
    &["no-drop", "circle", "dnd-none"],
    &["not-allowed", "crossed_circle", "forbidden"],
    &["grab", "openhand"],
    &["grabbing", "closedhand"],
    &[
        "ns-resize",
        "size_ver",
        "v_double_arrow",
        "sb_v_double_arrow",
        "split_v",
    ],
    &[
        "ew-resize",
        "size_hor",
        "h_double_arrow",
        "sb_h_double_arrow",
        "split_h",
    ],
    &["nesw-resize", "size_bdiag", "fd_double_arrow"],
    &["nwse-resize", "size_fdiag", "bd_double_arrow"],
    &["e-resize", "right_side"],
    &["w-resize", "left_side"],
    &["n-resize", "top_side"],
    &["s-resize", "bottom_side"],
    &["ne-resize", "top_right_corner"],
    &["nw-resize", "top_left_corner"],
    &["se-resize", "bottom_right_corner"],
    &["sw-resize", "bottom_left_corner"],
    &["col-resize", "split_h"],
    &["row-resize", "split_v"],
    &["dnd-ask", "copy"],
    &["all-resize", "move"],
];

/// Every shape a client can ask the pointer for, by the name the protocol's
/// `CursorIcon` gives it.
///
/// `CursorImageStatus::Named` is built from `smithay::input::pointer::
/// CursorIcon` — `cursor-shape-v1`, and every toolkit that speaks it — so this
/// is the complete set of names the render path can look up, and what
/// [`Theme::preload`] loads when the theme is applied.
///
/// Written out rather than derived because the enum cannot be iterated. A
/// variant added to `cursor-icon` is a name that loads from the render path
/// again; the round-trip test below is what keeps these spellings honest, and
/// a new variant is a line to add here rather than a new failure.
pub(crate) const SHAPES: &[&str] = &[
    "default",
    "context-menu",
    "help",
    "pointer",
    "progress",
    "wait",
    "cell",
    "crosshair",
    "text",
    "vertical-text",
    "alias",
    "copy",
    "move",
    "no-drop",
    "not-allowed",
    "grab",
    "grabbing",
    "e-resize",
    "n-resize",
    "ne-resize",
    "nw-resize",
    "s-resize",
    "se-resize",
    "sw-resize",
    "w-resize",
    "ew-resize",
    "ns-resize",
    "nesw-resize",
    "nwse-resize",
    "col-resize",
    "row-resize",
    "all-scroll",
    "zoom-in",
    "zoom-out",
    "dnd-ask",
    "all-resize",
];

/// Where the pointer may go: the union of every mapped output.
///
/// A pointer is not clamped to a rectangle but to the outputs themselves, or
/// it can be moved into the gap between two monitors of different heights and
/// vanish. Clamping per output keeps it on a screen someone can see.
///
/// Takes an iterator rather than a slice because this runs on every pointer
/// motion — a thousand times a second on a gaming mouse — and collecting the
/// geometries into a `Vec` first was a heap allocation per event for an answer
/// that can be read in one pass.
pub fn clamp<I>(
    outputs: I,
    from: Point<f64, Logical>,
    to: Point<f64, Logical>,
) -> Point<f64, Logical>
where
    I: Iterator<Item = smithay::utils::Rectangle<i32, Logical>>,
{
    let mut first: Option<smithay::utils::Rectangle<i32, Logical>> = None;
    let mut origin: Option<smithay::utils::Rectangle<i32, Logical>> = None;
    for output in outputs {
        first.get_or_insert(output);
        let logical = output.to_f64();
        // Already on an output: nothing to do.
        if logical.contains(to) {
            return to;
        }
        if origin.is_none() && logical.contains(from) {
            origin = Some(output);
        }
    }

    let Some(fallback) = first else {
        // No outputs: there is nothing to clamp against.
        return to;
    };

    // Otherwise the nearest point on the output the pointer came from, so a
    // move that runs off an edge slides along it rather than jumping to
    // another monitor. The first output when the pointer started outside every
    // screen, which is where a fresh session begins.
    let origin = origin.unwrap_or(fallback);

    // i64 before the sum. `origin.loc.x + origin.size.w` is exactly the
    // unchecked add a layout at either end of the `i32` range turned into an
    // overflow, and a later pointer move is the only thing needed to reach
    // it. An output with no (or negative) extent also puts max below min,
    // which `f64::clamp` treats as a panic; pinning to the origin is the
    // harmless reading of a rectangle with no room in it.
    let min_x = f64::from(origin.loc.x);
    let min_y = f64::from(origin.loc.y);
    let max_x = i64::from(origin.loc.x).saturating_add(i64::from(origin.size.w)) as f64 - 1.0;
    let max_y = i64::from(origin.loc.y).saturating_add(i64::from(origin.size.h)) as f64 - 1.0;
    let x = if max_x >= min_x {
        if to.x.is_nan() {
            min_x
        } else {
            to.x.clamp(min_x, max_x)
        }
    } else {
        min_x
    };
    let y = if max_y >= min_y {
        if to.y.is_nan() {
            min_y
        } else {
            to.y.clamp(min_y, max_y)
        }
    } else {
        min_y
    };
    Point::from((x, y))
}

/// Which of the two cursor images is the one on screen.
///
/// A pen and a mouse are two devices sharing one cursor, and each may name its
/// own picture. The pen wins while it is in proximity, because it is the device
/// being used: an application asking for a crosshair means it for the hand that
/// is drawing, and it has said nothing about the mouse.
///
/// `tablet` is `None` once the pen leaves proximity, which is what hands the
/// cursor back rather than stranding a crosshair under a pointer that has moved
/// somewhere else.
pub fn active_image(
    tablet: Option<&smithay::input::pointer::CursorImageStatus>,
    pointer: &smithay::input::pointer::CursorImageStatus,
) -> smithay::input::pointer::CursorImageStatus {
    tablet.cloned().unwrap_or_else(|| pointer.clone())
}

/// What a deadline that has come around decided to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    /// Long enough: the pointer image comes off the screen.
    Hide,
    /// The pointer moved since the timer was armed, so this much is left.
    ///
    /// Re-armed for the remainder rather than on every motion event: a mouse
    /// reporting a thousand times a second would otherwise mean a thousand
    /// `timerfd_settime` calls a second, all of them to say the same thing.
    Wait(Duration),
    /// Nothing to do — already hidden, or never asked for.
    Nothing,
}

/// Take the pointer off the screen once it has been still for long enough.
///
/// Off unless the config file asks for it. A pointer that vanishes on its own
/// is a surprise on a desktop that never said it wanted one, and the image
/// sitting in the middle of a film is the only reason to want it at all.
///
/// Only the drawn image goes. Focus, motion and the client's own idea of where
/// the pointer is are all untouched, because nothing about a hidden cursor
/// means the pointer has moved — a client that redraws its hover state when
/// the image disappears would be reacting to something that did not happen.
#[derive(Debug)]
pub struct Hide {
    /// How long without pointer input before the image goes. `None` is off.
    after: Option<Duration>,
    /// Hide on the next key press rather than after a deadline. Hyprland's
    /// `cursor:hide_on_key_press`.
    on_key_press: bool,
    /// Hide on the next touch. Hyprland's `cursor:hide_on_touch`, and the
    /// same idea for a desk that is being touched rather than typed on.
    on_touch: bool,
    /// When the pointer was last used.
    since: Instant,
    hidden: bool,
}

impl Default for Hide {
    fn default() -> Self {
        Self {
            after: None,
            on_key_press: false,
            on_touch: false,
            since: Instant::now(),
            hidden: false,
        }
    }
}

impl Hide {
    /// What the config file asked for, in milliseconds. Zero and absent are
    /// both off, as they are for every other deadline here.
    ///
    /// Returns whether a cursor that was hidden has to be drawn again, which is
    /// what a reload turning this off has to undo — the deadline that hid it is
    /// gone, so nothing else would ever bring it back.
    pub fn set_after_ms(&mut self, ms: Option<i64>) -> bool {
        self.after = ms
            .filter(|ms| *ms > 0)
            .map(|ms| Duration::from_millis(ms as u64));
        // Only the deadline that hid it can bring it back here; a cursor hidden
        // by a key press or a touch is brought back by the next motion, which
        // is not this function's to undo.
        if self.after.is_none() && !self.on_key_press && !self.on_touch && self.hidden {
            self.hidden = false;
            return true;
        }
        self.since = Instant::now();
        false
    }

    /// Whether a key press should hide the image. Returns whether the setting
    /// changed, which is what a reload that turns it off has to redraw for.
    pub fn set_on_key_press(&mut self, on: bool) -> bool {
        if self.on_key_press == on {
            return false;
        }
        self.on_key_press = on;
        self.unhide_if_nothing_can()
    }

    /// The same for a touch. Hyprland's `cursor:hide_on_touch`.
    pub fn set_on_touch(&mut self, on: bool) -> bool {
        if self.on_touch == on {
            return false;
        }
        self.on_touch = on;
        self.unhide_if_nothing_can()
    }

    /// A key was pressed. Returns whether the image went away, which is damage
    /// nothing else would report.
    pub fn key_press(&mut self) -> bool {
        if !self.on_key_press {
            return false;
        }
        self.hide_now()
    }

    /// A finger touched the screen. The same contract as [`Self::key_press`].
    pub fn touch(&mut self) -> bool {
        if !self.on_touch {
            return false;
        }
        self.hide_now()
    }

    /// Whether anything here can hide the image at all — a deadline, a key
    /// press or a touch. `cursor_activity` uses this to decide whether a
    /// pointer move has anything to bring back.
    pub fn wanted(&self) -> bool {
        self.after.is_some() || self.on_key_press || self.on_touch
    }

    /// Turning the last trigger off while the image is hidden leaves nothing
    /// willing to bring it back until the pointer moves or the deadline fires,
    /// so it comes back now. Returns whether it did.
    fn unhide_if_nothing_can(&mut self) -> bool {
        if !self.wanted() && self.hidden {
            self.hidden = false;
            return true;
        }
        false
    }

    /// Put the image away once. Returns whether it changed anything; a second
    /// trigger while it is already gone is not damage.
    fn hide_now(&mut self) -> bool {
        if self.hidden {
            return false;
        }
        self.hidden = true;
        true
    }

    /// How long the deadline is, or `None` when there is none.
    pub fn after(&self) -> Option<Duration> {
        self.after
    }

    /// Whether the image is currently off the screen.
    pub fn hidden(&self) -> bool {
        self.hidden
    }

    /// How long since the pointer was last used.
    pub fn idle_for(&self) -> Duration {
        self.since.elapsed()
    }

    /// Pointer input arrived, so the deadline starts again.
    ///
    /// Returns whether the image was hidden and has to be drawn again. Nothing
    /// else would: the compositor draws on damage, and a pointer coming back is
    /// damage only this knows about.
    pub fn activity(&mut self) -> bool {
        self.since = Instant::now();
        let was_hidden = self.hidden;
        self.hidden = false;
        was_hidden
    }

    /// What to do, given how long the pointer has been still.
    pub fn tick(&mut self, elapsed: Duration) -> Tick {
        let Some(after) = self.after else {
            return Tick::Nothing;
        };
        if self.hidden {
            return Tick::Nothing;
        }
        if elapsed < after {
            // Armed before the last flick of the mouse. What is left of the
            // deadline as measured from that flick, not a fresh full period.
            return Tick::Wait(after - elapsed);
        }
        self.hidden = true;
        Tick::Hide
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Rectangle;

    fn outputs() -> Vec<Rectangle<i32, Logical>> {
        vec![
            Rectangle::new((0, 0).into(), (2560, 1440).into()),
            Rectangle::new((2560, 0).into(), (2560, 1440).into()),
        ]
    }

    #[test]
    fn a_theme_can_be_asked_for_by_name_without_the_environment() {
        // The named constructor exists so a reload can rebuild the loader
        // without writing XCURSOR_* into environ for it to read straight back.
        // It records what it was given verbatim — no defaults, no env reads —
        // which is the whole of its contract and all that can be asserted
        // without depending on which themes this machine happens to have
        // installed.
        let theme = Theme::named("Bibata Modern Classic", 48, false);
        assert_eq!(theme.name(), "Bibata Modern Classic");
        assert_eq!(theme.size(), 48);
    }

    #[test]
    fn a_theme_named_with_spaces_is_also_looked_up_hyphenated() {
        // XCURSOR_THEME is commonly set to a display name while the directory
        // on disk uses hyphens. Looking only for the literal value finds
        // nothing and the compositor draws no pointer at all.
        let theme = Theme::named("Bibata Modern Classic", 24, false);
        let names = theme.theme_names();
        assert_eq!(names[0], "Bibata Modern Classic");
        assert_eq!(names[1], "Bibata-Modern-Classic");
        assert!(names.iter().any(|n| n == "default"), "must still fall back");
    }

    #[test]
    fn the_fallbacks_are_not_duplicated() {
        let theme = Theme::named("default", 24, false);
        let names = theme.theme_names();
        assert_eq!(names.iter().filter(|n| *n == "default").count(), 1);
    }

    #[test]
    fn a_size_the_theme_does_not_ship_is_still_the_size_drawn() {
        // Themes ship 24, 32, 48 and little else. Drawing the nearest image at
        // its own resolution is a cursor that ignores the setting entirely —
        // asking for 40 from a theme with 32 and 48 used to give 32.
        assert_eq!(rescale(32, 32, 40), 40);
        assert_eq!(logical(32, 32, 40, 1), 40);

        // And the hotspot moves with the image, or the point the user aims
        // with drifts off the tip of the arrow as the cursor grows.
        assert_eq!(rescale(4, 32, 64), 8);
    }

    #[test]
    fn an_exact_size_is_left_alone() {
        assert_eq!(rescale(24, 24, 24), 24);
        assert_eq!(logical(24, 24, 24, 1), 24);
    }

    #[test]
    fn a_hostile_cursor_size_saturates_instead_of_panicking() {
        // Every sane pair is what it always was.
        assert_eq!(wanted_size(24, 1), 24);
        assert_eq!(wanted_size(24, 2), 48);
        assert_eq!(wanted_size(0, 1), 1, "an empty cursor is still one pixel");
        assert_eq!(wanted_size(24, 0), 24, "scale zero clamps to one");
        assert_eq!(wanted_size(24, -3), 24);

        // The pair that used to overflow `i32` in a debug build: an unbounded
        // cursor size from the config file, on a scaled output.
        assert_eq!(wanted_size(i32::MAX as u32, 2), i32::MAX as u32);
        assert_eq!(wanted_size(u32::MAX, i32::MAX), i32::MAX as u32);
    }

    #[test]
    fn a_scaled_output_asks_for_the_logical_size() {
        // At scale 2 a 24px cursor is 48 physical pixels, and the element is
        // told 24: it multiplies by the output scale itself. Handing it the
        // physical size drew a cursor twice as big as the setting.
        assert_eq!(logical(48, 48, 48, 2), 24);
        // A theme with only a 24px image on the same output: still 24 logical,
        // from an image scaled up to 48.
        assert_eq!(logical(24, 24, 48, 2), 24);
    }

    #[test]
    fn a_theme_with_a_zero_size_is_not_a_division_by_zero() {
        // A malformed cursor file rather than anything a theme means to ship,
        // but the value comes off disk and a panic here is the whole session.
        assert_eq!(rescale(24, 0, 48), 24);
        assert_eq!(logical(24, 0, 48, 0), 24);
    }

    #[test]
    fn a_pointer_on_an_output_is_left_alone() {
        let to = Point::from((100.0, 100.0));
        assert_eq!(clamp(outputs().into_iter(), (50.0, 50.0).into(), to), to);
    }

    #[test]
    fn a_pointer_crosses_between_touching_outputs() {
        // The monitors are side by side, so this is inside the second one and
        // must not be pulled back.
        let to = Point::from((3000.0, 700.0));
        assert_eq!(clamp(outputs().into_iter(), (2000.0, 700.0).into(), to), to);
    }

    #[test]
    fn a_pointer_leaving_every_output_stays_on_the_one_it_left() {
        // Off the right edge of the layout.
        let clamped = clamp(
            outputs().into_iter(),
            (5000.0, 700.0).into(),
            (6000.0, 700.0).into(),
        );
        assert_eq!(clamped, Point::from((5119.0, 700.0)));

        // Off the top.
        let clamped = clamp(
            outputs().into_iter(),
            (100.0, 10.0).into(),
            (100.0, -50.0).into(),
        );
        assert_eq!(clamped, Point::from((100.0, 0.0)));
    }

    #[test]
    fn degenerate_outputs_do_not_panic_the_clamp() {
        // The layout bound keeps ordinary monitors far from this, but the
        // clamp is also the last line of defence: adding location and size in
        // i32 used to overflow, and an output with no extent made `clamp`
        // panic outright because its maximum sat below its minimum.
        let near_max = Rectangle::new((i32::MAX - 1, i32::MAX - 1).into(), (2, 2).into());
        let _ = clamp(
            std::iter::once(near_max),
            (0.0, 0.0).into(),
            (f64::from(i32::MAX), f64::from(i32::MAX)).into(),
        );

        let empty = Rectangle::new((10, 10).into(), (0, 0).into());
        let clamped = clamp(
            std::iter::once(empty),
            (0.0, 0.0).into(),
            (100.0, 100.0).into(),
        );
        assert_eq!(clamped, Point::from((10.0, 10.0)));
    }

    #[test]
    fn with_no_outputs_the_pointer_is_not_moved() {
        // Nothing to clamp to, and refusing to move would pin the pointer at
        // the origin for the whole session.
        let to = Point::from((10.0, 10.0));
        assert_eq!(clamp(std::iter::empty(), (0.0, 0.0).into(), to), to);
    }

    #[test]
    fn the_pen_wins_while_it_is_in_proximity() {
        use smithay::input::pointer::CursorImageStatus;
        // A drawing application asking for a crosshair means it for the hand
        // that is drawing. Before this the tool's image was dropped and the
        // ordinary arrow was drawn over the tablet.
        let pointer = CursorImageStatus::default_named();
        let pen = CursorImageStatus::Hidden;
        assert_eq!(
            active_image(Some(&pen), &pointer),
            CursorImageStatus::Hidden
        );
    }

    #[test]
    fn lifting_the_pen_hands_the_cursor_back() {
        use smithay::input::pointer::CursorImageStatus;
        // None is what proximity-out sets. Leaving the pen's choice up would
        // strand it under a pointer that has moved somewhere else entirely.
        let pointer = CursorImageStatus::default_named();
        assert_eq!(active_image(None, &pointer), pointer);
    }

    fn hiding_after(ms: i64) -> Hide {
        let mut hide = Hide::default();
        hide.set_after_ms(Some(ms));
        hide
    }

    #[test]
    fn nothing_hides_without_a_deadline() {
        // Off unless asked for. A pointer that vanishes on its own is a
        // surprise on a desktop that never said it wanted one.
        let mut hide = Hide::default();
        assert!(!hide.wanted());
        assert_eq!(hide.tick(Duration::from_secs(10_000)), Tick::Nothing);
        assert!(!hide.hidden());
    }

    #[test]
    fn a_zero_deadline_is_off_rather_than_immediate() {
        // As for every other deadline here. Otherwise `"hide_after_ms": 0`
        // reads as "hide it now and for ever", which nobody means by it.
        let mut hide = Hide::default();
        assert!(!hide.set_after_ms(Some(0)));
        assert!(!hide.wanted());
        assert_eq!(hide.tick(Duration::from_secs(60)), Tick::Nothing);
    }

    #[test]
    fn the_deadline_hides_the_pointer_once() {
        let mut hide = hiding_after(1000);
        assert_eq!(hide.tick(Duration::from_millis(1000)), Tick::Hide);
        assert!(hide.hidden());
        // And does not ask for a redraw every tick for as long as it stays
        // still, which is a compositor that never sleeps.
        assert_eq!(hide.tick(Duration::from_secs(30)), Tick::Nothing);
    }

    #[test]
    fn a_key_press_hides_the_pointer_when_asked() {
        // The other half of the deadline: hidden while typing rather than
        // while idle. Off until asked for, like everything here.
        let mut hide = Hide::default();
        assert!(!hide.wanted());
        assert!(!hide.key_press());

        assert!(!hide.set_on_key_press(true));
        assert!(hide.wanted(), "a key press is a way to hide it");
        assert!(hide.key_press());
        assert!(hide.hidden());
        // A second press is not damage; the image is already gone.
        assert!(!hide.key_press());
        // Motion brings it back, as it does for the deadline.
        assert!(hide.activity());
        assert!(!hide.hidden());
        // And turning the setting off while it is hidden brings it back too,
        // because nothing else would.
        assert!(hide.key_press());
        assert!(hide.set_on_key_press(false));
        assert!(!hide.hidden());
        assert!(!hide.wanted());
    }

    #[test]
    fn a_touch_hides_the_pointer_when_asked() {
        // The touch-screen half of the same setting, and it shares the
        // `wanted()` answer with the key-press one so a pointer move brings
        // the image back either way.
        let mut hide = Hide::default();
        assert!(!hide.touch());
        assert!(!hide.set_on_touch(true));
        assert!(hide.wanted());
        assert!(hide.touch());
        assert!(hide.hidden());
        assert!(!hide.touch(), "already gone is not damage again");
        assert!(hide.activity());
        assert!(!hide.hidden());
    }

    #[test]
    fn a_timer_armed_before_the_last_motion_waits_out_the_remainder() {
        // The timer is armed once and re-armed by its own expiry, so motion
        // half way through a deadline is answered by this rather than by a
        // `timerfd_settime` per event — a mouse reports a thousand times a
        // second and every one of them would be a syscall.
        let mut hide = hiding_after(1000);
        assert_eq!(
            hide.tick(Duration::from_millis(400)),
            Tick::Wait(Duration::from_millis(600))
        );
        assert!(
            !hide.hidden(),
            "not yet, and not until the remainder passes"
        );
    }

    #[test]
    fn motion_brings_a_hidden_pointer_back() {
        let mut hide = hiding_after(1000);
        hide.tick(Duration::from_secs(2));
        assert!(hide.hidden());

        // The one thing activity has to undo rather than merely reset: the
        // compositor draws on damage and this is damage nothing else knows of.
        assert!(hide.activity(), "the image was off and must come back");
        assert!(!hide.hidden());
        assert!(!hide.activity(), "already drawn");

        // And the deadline can fire again.
        assert_eq!(hide.tick(Duration::from_secs(2)), Tick::Hide);
    }

    #[test]
    fn turning_the_option_off_brings_a_hidden_pointer_back() {
        // A reload that removes the key takes the deadline with it, and the
        // deadline is the only thing that would ever undo what it did — so
        // without this the pointer stays gone for the rest of the session.
        let mut hide = hiding_after(1000);
        hide.tick(Duration::from_secs(2));
        assert!(hide.hidden());

        assert!(hide.set_after_ms(None), "and it must be drawn again");
        assert!(!hide.hidden());
        assert!(!hide.wanted());
    }

    #[test]
    fn a_pen_that_asked_for_nothing_does_not_hide_the_pointer() {
        use smithay::input::pointer::CursorImageStatus;
        // The two are separate statuses precisely so neither overwrites the
        // other: with no tool image the pointer's own choice is untouched,
        // whatever it happens to be.
        let pointer = CursorImageStatus::Hidden;
        assert_eq!(active_image(None, &pointer), CursorImageStatus::Hidden);
    }

    #[test]
    fn non_finite_pointer_clamp_never_propagates_nan() {
        let outputs = [Rectangle::new((100, 200).into(), (1920, 1080).into())];
        let clamped = clamp(
            outputs.into_iter(),
            Point::from((150.0, 250.0)),
            Point::from((f64::NAN, f64::INFINITY)),
        );
        assert!(clamped.x.is_finite() && clamped.y.is_finite());
        assert_eq!(clamped, Point::from((100.0, 1279.0)));
    }

    /// An animation of three frames of 100ms each, the shape a theme's
    /// `delay` list is read into.
    fn hundreds() -> Timeline {
        Timeline::new(vec![100, 100, 100])
    }

    #[test]
    fn the_frame_and_the_deadline_it_arms_agree() {
        // One walk answers both halves of the question, so a render cannot draw
        // the frame after the one it timed. The boundaries are the whole
        // contract: a millisecond before the switch is still this frame, and
        // the millisecond of it is the next.
        let timeline = hundreds();
        assert_eq!(
            timeline.at(0),
            (0, Some(Duration::from_millis(100))),
            "the first frame runs its whole delay"
        );
        assert_eq!(timeline.at(99), (0, Some(Duration::from_millis(1))));
        assert_eq!(timeline.at(100), (1, Some(Duration::from_millis(100))));
        assert_eq!(timeline.at(250), (2, Some(Duration::from_millis(50))));
        assert_eq!(timeline.at(299), (2, Some(Duration::from_millis(1))));
        // And around: an animation loops for as long as the cursor is up.
        assert_eq!(timeline.at(300), (0, Some(Duration::from_millis(100))));
        assert_eq!(timeline.at(360), (0, Some(Duration::from_millis(40))));
    }

    #[test]
    fn each_frame_keeps_its_own_delay() {
        // A spinner is not uniform: the theme spends longer on some frames than
        // others, and a fixed frame rate would run the slow ones past their
        // deadline and skip the fast ones entirely.
        let timeline = Timeline::new(vec![10, 250, 40]);
        assert_eq!(timeline.at(0), (0, Some(Duration::from_millis(10))));
        assert_eq!(timeline.at(10), (1, Some(Duration::from_millis(250))));
        assert_eq!(timeline.at(259), (1, Some(Duration::from_millis(1))));
        assert_eq!(timeline.at(260), (2, Some(Duration::from_millis(40))));
        // 300ms is the whole loop, so the next 10ms frame is the last one.
        assert_eq!(timeline.at(300), (0, Some(Duration::from_millis(10))));
    }

    #[test]
    fn a_still_cursor_schedules_nothing() {
        // Every ordinary arrow is one frame. A delay beside it — themes ship
        // these — is not an animation, and arming a deadline for it would have
        // the compositor redrawing the same picture at the theme's leisure for
        // the life of the session.
        let one = Timeline::new(vec![25]);
        assert_eq!(one.at(0), (0, None));
        assert_eq!(one.at(12_345), (0, None));
    }

    #[test]
    fn a_theme_with_no_timing_data_falls_back_to_a_static_frame() {
        // Several frames and no delays between them is a theme that shipped no
        // timing data: there is no rate to run at, so the first frame is drawn
        // and nothing is scheduled. The alternative — dividing by a zero
        // duration — is a panic in the render path.
        let undated = Timeline::new(vec![0, 0, 0, 0]);
        assert_eq!(undated.at(0), (0, None));
        assert_eq!(undated.at(90_000), (0, None));

        let empty = Timeline::default();
        assert_eq!(empty.at(0), (0, None), "and an empty one is not a panic");
    }

    #[test]
    fn a_zero_delay_frame_inside_an_animation_is_never_shown() {
        // Frames with no time are skipped rather than flashed: a frame that
        // lasts no time cannot appear in a picture that is sampled.
        let timeline = Timeline::new(vec![0, 100]);
        assert_eq!(timeline.at(0), (1, Some(Duration::from_millis(100))));
        assert_eq!(timeline.at(50), (1, Some(Duration::from_millis(50))));
    }

    #[test]
    fn a_delay_list_that_sums_past_u32_does_not_panic() {
        // The delays come off disk, so a hostile pair of enormous frames must
        // saturate rather than wrap. Every sane theme is nowhere near this.
        let huge = Timeline::new(vec![u32::MAX, u32::MAX]);
        let (index, next) = huge.at(u64::MAX);
        assert!(index < 2, "an index into the frames that exist");
        assert!(next.is_some(), "and something still to wait for");
    }

    #[test]
    fn a_presented_frame_asks_for_the_frame_after_the_one_it_drew() {
        // A themed cursor makes no damage of its own — nothing commits, nothing
        // moves — so without this the desktop stopped rendering and a spinner
        // froze until some unrelated input forced a frame. The delay is
        // resolved where the theme's timeline is read, but it rides on the
        // frame and is armed by the backend that presents it: a screencopy
        // builds that same frame and shows nothing, so arming it while the
        // frame was built had a screenshot driving the desktop's animation.
        let render = include_str!("state/render_frame.rs");
        assert!(
            render.contains("step.next"),
            "drawing an animated cursor must carry the delay for the frame that replaces it"
        );
        assert!(
            render.contains("self.frame_interval_of(output)"),
            "the deadline must be paced by the screen the cursor was resolved for, \
             not by the fastest output in the layout"
        );
        assert!(
            include_str!("render.rs").contains("pub cursor_deadline: Option<std::time::Duration>"),
            "the deadline must ride on the frame, not be applied while it is built"
        );
        assert!(
            !render.contains("arm_cursor_frame"),
            "building a frame must not arm presentation timing — a screencopy builds one too"
        );
        assert!(
            !include_str!("state/capture.rs").contains("arm_cursor_frame"),
            "a screencopy must not start the desktop's cursor animation"
        );

        // And the two backends that put a frame on a display are where it is
        // armed, from the deadline the frame carried.
        assert!(
            include_str!("udev.rs").contains("arm_cursor_frame(cursor_deadline)"),
            "the DRM backend presents frames, so it must arm the next cursor frame"
        );
        assert!(
            include_str!("winit.rs").contains("arm_cursor_frame(cursor_deadline)"),
            "the nested backend presents frames, so it must arm the next cursor frame"
        );

        // And the tick has to stop when the pointer is off the screen, or a
        // hidden cursor keeps the compositor drawing frames for nothing.
        let state = include_str!("state.rs");
        let start = state
            .find("fn cursor_frame_tick(")
            .expect("cursor_frame_tick");
        let body = &state[start..];
        let end = body
            .find("\n    }\n")
            .expect("the end of cursor_frame_tick");
        assert!(
            body[..end].contains("self.cursor_hide.hidden()"),
            "a hidden pointer must stop the animation rather than redraw nothing"
        );
    }

    /// The cursor animation is paced by, and dirties, the screen it is on.
    ///
    /// `frame_interval()` is defined as the *fastest* output's, so standing it
    /// in for the next frame's delay ran a 60 Hz screen's spinner at a 240 Hz
    /// panel's pace — three builds in four were thrown away before anyone saw
    /// them. And `needs_render` is every CRTC, so the tick recomposited the
    /// whole desk for a picture only one head shows (`cursor_for` returns
    /// `Hidden` for any output whose geometry does not contain the pointer).
    /// Both halves are one call site each, and both are the difference between
    /// an animation on one screen and a desk-wide redraw at its rate.
    ///
    /// The clamp sits where the output is known: `cursor_for` resolved the
    /// image for the head under the pointer, so it is the one place that can
    /// ask that head's own interval. A backend arming the deadline — which is
    /// where arming belongs, since presenting is what makes the next frame due
    /// — only ever sees the wait the frame carries, never a period.
    #[test]
    fn a_cursor_animation_is_paced_and_dirtied_by_its_own_screen() {
        let render = include_str!("state/render_frame.rs");
        let start = render.find("fn cursor_for(").expect("cursor_for");
        let rest = &render[start..];
        let end = rest.find("\n    }\n").expect("the end of cursor_for");
        let cursor_for = &rest[..end];
        assert!(
            cursor_for.contains("self.frame_interval_of(output)"),
            "the next cursor frame must wait on the refresh of the output it is drawn on"
        );
        assert!(
            !cursor_for.contains("self.frame_interval()"),
            "the fastest output's period must not pace a cursor on a slower screen"
        );

        let state = include_str!("state.rs");

        let start = state
            .find("fn arm_cursor_frame(")
            .expect("arm_cursor_frame");
        let rest = &state[start..];
        let end = rest.find("\n    }\n").expect("the end of arm_cursor_frame");
        let arm = &rest[..end];
        assert!(
            !arm.contains("self.frame_interval()"),
            "arming must not re-pace the deadline it was handed with the desk-wide period"
        );
        // The deadline the frame carries is the theme's, not this call's to
        // invent — but whether it was accepted is this timer's answer to
        // surface, not discard. `arm` false means neither the timerfd nor
        // its calloop fallback took the deadline, and a spinner frozen on
        // that should say so in the log rather than stop silently, the way
        // the frame-clock and barrier arms keep the answer in their flags.
        assert!(
            arm.contains("if !self.cursor_frame_timer.arm(&self.loop_handle, next)"),
            "a refused cursor-frame deadline must be surfaced, not discarded"
        );
        assert!(
            arm.contains("tracing::warn!"),
            "a refused cursor-frame deadline must be logged, not silently dropped"
        );

        let start = state
            .find("fn cursor_frame_tick(")
            .expect("cursor_frame_tick");
        let rest = &state[start..];
        let end = rest
            .find("\n    }\n")
            .expect("the end of cursor_frame_tick");
        let tick = &rest[..end];
        assert!(
            tick.contains("self.mark_output_dirty(&output)"),
            "a cursor frame must be asked for on the output under the pointer"
        );
        assert!(
            !tick.contains("self.needs_render = true;"),
            "an animated cursor must not recomposite every output"
        );
    }

    /// A theme name nothing will ever install, so the cache below is filled
    /// with whatever this machine happens to have under the fallback names.
    /// Which shapes resolve is not what these tests assert — that the *cache
    /// is consulted* is, and a miss is cached exactly like a hit.
    fn test_theme() -> Theme {
        Theme::named("viewport-unit-test-missing-theme", 24, false)
    }

    #[test]
    fn every_shape_name_is_the_name_the_icon_crate_uses() {
        use smithay::input::pointer::CursorIcon;
        // A typo here would cache an absent cursor under a name the render
        // path never asks for, and the shape it does ask for would load from
        // inside a frame — the preload would look done and be useless.
        //
        // `dnd-ask` and `all-resize` are named by the enum but not accepted by
        // its parser, so the rest are round-tripped and those two checked
        // against the enum directly.
        for name in SHAPES {
            match (*name).parse::<CursorIcon>() {
                Ok(icon) => assert_eq!(icon.name(), *name, "{name} round-trips"),
                Err(_) => assert!(
                    matches!(*name, "dnd-ask" | "all-resize"),
                    "{name} is neither parseable nor one of the two unparseable names"
                ),
            }
        }
        assert_eq!(CursorIcon::DndAsk.name(), "dnd-ask");
        assert_eq!(CursorIcon::AllResize.name(), "all-resize");

        // Duplicates would be a second load under the same key, and a missing
        // shape would be one the preload does not cover.
        let mut unique = SHAPES.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), SHAPES.len(), "no shape is listed twice");
    }

    #[test]
    fn preloading_caches_every_shape_at_each_scale() {
        // The point of the preload: once the theme is applied, a frame that
        // asks for any shape the protocol can name finds an answer in the
        // cache. "The theme has no such cursor" is an answer too — the render
        // path must not walk the theme directories again to hear it.
        let mut theme = test_theme();
        theme.preload([1, 2]);
        for name in SHAPES {
            let by_scale = theme
                .loaded
                .get(*name)
                .unwrap_or_else(|| panic!("{name} was not preloaded"));
            assert!(by_scale.contains_key(&1), "{name} at scale 1");
            assert!(by_scale.contains_key(&2), "{name} at scale 2");
        }
        assert_eq!(
            theme.loaded.len(),
            SHAPES.len(),
            "one entry per shape, not one per load"
        );
    }

    #[test]
    fn a_frame_that_asks_for_a_preloaded_shape_loads_nothing() {
        // The render path is the thing being kept out of the loader, so this
        // measures the cache rather than timing: a frame must not add a key.
        let mut theme = test_theme();
        theme.preload([1]);
        let names = theme.loaded.len();
        let scales: usize = theme.loaded.values().map(|by_scale| by_scale.len()).sum();

        let _ = theme.image("default", 1, 0);
        let _ = theme.image("n-resize", 1, 16);

        assert_eq!(theme.loaded.len(), names, "a frame added a shape");
        assert_eq!(
            theme
                .loaded
                .values()
                .map(|by_scale| by_scale.len())
                .sum::<usize>(),
            scales,
            "a frame added a scale"
        );

        // And the same measurement does see a load when the name was not
        // preloaded, so the assertions above are not vacuously true: an
        // unlisted name is still loaded — and cached — from the frame.
        let _ = theme.image("not-a-cursor-name", 1, 0);
        assert_eq!(
            theme.loaded.len(),
            names + 1,
            "a name outside the preload still loads from the render path"
        );
    }

    #[test]
    fn the_cursor_scale_is_the_key_the_render_path_asks_for() {
        // Fractional scales round up, which is what an output at 1.25 draws:
        // the 2x images.
        assert_eq!(render_scale(1.0), 1);
        assert_eq!(render_scale(1.25), 2);
        assert_eq!(render_scale(2.0), 2);
        // A scale that is not a number is the 1 the frame's own geometry falls
        // back to. Anything else here would cache under a key no frame
        // computes, and the preload would be pure cost.
        assert_eq!(render_scale(0.0), 1);
        assert_eq!(render_scale(-2.0), 1);
        assert_eq!(render_scale(f64::NAN), 1);
        assert_eq!(render_scale(f64::INFINITY), 1);
        // And a hostile scale saturates rather than wrapping into a negative
        // key that libxcursor would then be asked for.
        assert_eq!(render_scale(1e30), i32::MAX);
    }

    /// Every legacy spelling the `cursor-icon` crate falls back to is in
    /// the table, grouped with the canonical name it answers.
    ///
    /// A theme that ships only `left_arrow` and no `default` used to yield
    /// no pointer at all; a help cursor with only `question_arrow` drew
    /// the default arrow. The crate's list is the reference — the table
    /// here is checked against it name by name, with the two deliberate
    /// regroupings (grab/move) noted on [`ALIASES`].
    #[test]
    fn every_cursor_icon_fallback_name_is_in_the_alias_table() {
        use smithay::input::pointer::CursorIcon;
        let in_table = |name: &str| ALIASES.iter().any(|group| group.contains(&name));
        for icon in [
            CursorIcon::Default,
            CursorIcon::Help,
            CursorIcon::Pointer,
            CursorIcon::Progress,
            CursorIcon::Wait,
            CursorIcon::Cell,
            CursorIcon::Crosshair,
            CursorIcon::Text,
            CursorIcon::Alias,
            CursorIcon::Move,
            CursorIcon::NoDrop,
            CursorIcon::NotAllowed,
            CursorIcon::Grab,
            CursorIcon::Grabbing,
            CursorIcon::EResize,
            CursorIcon::NResize,
            CursorIcon::NeResize,
            CursorIcon::NwResize,
            CursorIcon::SResize,
            CursorIcon::SeResize,
            CursorIcon::SwResize,
            CursorIcon::WResize,
            CursorIcon::EwResize,
            CursorIcon::NsResize,
            CursorIcon::NeswResize,
            CursorIcon::NwseResize,
            CursorIcon::ColResize,
            CursorIcon::RowResize,
            CursorIcon::AllScroll,
            CursorIcon::DndAsk,
            CursorIcon::AllResize,
        ] {
            assert!(
                in_table(icon.name()),
                "{}: the canonical name itself is not in any group",
                icon.name()
            );
            for alt in icon.alt_names() {
                assert!(
                    in_table(alt),
                    "{}: legacy name {alt} missing from ALIASES",
                    icon.name()
                );
            }
        }
        // The spellings this fix adds, named so a regression is obvious.
        for name in [
            "left_arrow",
            "question_arrow",
            "plus",
            "link",
            "circle",
            "right_side",
        ] {
            assert!(in_table(name), "{name} missing from ALIASES");
        }
    }

    /// An XCursor file past the cap is refused before the parser sees it,
    /// and one at exactly the cap loads.
    ///
    /// `fs::read` alone slurped the whole file: a hostile or corrupt
    /// theme file in the search path was an unbounded read on the render
    /// thread. The cap is enforced while reading (`take(cap + 1)`), so
    /// this pins the boundary rather than the size on disk.
    #[test]
    fn an_xcursor_file_past_the_cap_is_refused() {
        let dir =
            std::env::temp_dir().join(format!("viewport-xcursor-cap-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let at_cap = dir.join("at-cap");
        let over_cap = dir.join("over-cap");
        std::fs::write(&at_cap, vec![0u8; MAX_XCURSOR_BYTES as usize]).expect("write at cap");
        let mut over = vec![0u8; MAX_XCURSOR_BYTES as usize];
        over.push(0);
        std::fs::write(&over_cap, over).expect("write over cap");

        assert_eq!(
            read_xcursor_capped(&at_cap).map(|b| b.len() as u64),
            Some(MAX_XCURSOR_BYTES),
            "a file at exactly the cap loads"
        );
        assert!(
            read_xcursor_capped(&over_cap).is_none(),
            "one byte past the cap is refused"
        );
        assert!(
            read_xcursor_capped(&dir.join("does-not-exist")).is_none(),
            "and a missing file is a miss, not a panic"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_render_path_and_the_preload_use_the_same_scale() {
        // The two halves of this fix agree on a cache key. Asking for the
        // shape at a differently rounded scale would leave every preloaded
        // cursor under a key no frame looks up: the loading cost paid in full
        // and the miss back on the render thread — the defect, plus waste.
        let render = include_str!("state/render_frame.rs");
        let start = render.find("fn cursor_for(").expect("cursor_for");
        let body = &render[start..];
        let end = body.find("\n    }\n").expect("the end of cursor_for");
        assert!(
            body[..end].contains("crate::cursor::render_scale(scale)"),
            "cursor_for must ask for the shape at the scale the preload loaded"
        );

        let state = include_str!("state.rs");
        let start = state
            .find("pub fn preload_cursors(")
            .expect("preload_cursors");
        let body = &state[start..];
        let end = body.find("\n    }\n").expect("the end of preload_cursors");
        assert!(
            body[..end].contains("crate::cursor::render_scale("),
            "the preload must use the same key the frame asks for"
        );
    }
}
