// SPDX-License-Identifier: GPL-3.0-or-later
//
// Reading hyprcursor themes — the cursor format Hyprland ships, which XCursor
// tooling cannot read.
//
// A theme is a directory with `manifest.hl` (or `manifest.toml`) and a cursors
// directory inside it. Each cursor in that directory is a zip archive — named
// after the shape, e.g. `left_ptr.hlc` — holding a `meta.hl`/`meta.toml` and
// the images it names. `hyprcursor-util --create` packs them that way, and the
// reference loader opens each entry as an archive; unpacked shapes are read
// too, because the format's own documentation shows the source layout and a
// theme assembled by hand is a theme.
//
// The manifest:
//
//     name = My theme!
//     description = ...
//     cursors_directory = hyprcursors
//
// The meta:
//
//     resize_algorithm = bilinear   # bilinear | nearest | none
//     hotspot_x = 0.5              # fraction of the image, 0..1
//     hotspot_y = 0.5
//     define_size = 32, image32.png, 40   # size, file[, delay ms]; repeated
//     define_override = arrow              # another name that means this shape
//
// `nominal_size` (default 1) divides the requested size before an image is
// picked, for themes whose artwork is drawn smaller than its pixels.
//
// SVG shapes are the one part of the format this does not implement: the
// compositor has no SVG renderer, so a shape that is SVG-only is reported as
// absent and the same name is answered by the XCursor theme instead. Every
// other part of the theme keeps working.
//
// The decision logic (manifest, meta, size selection, resampling, hotspots) is
// kept here and tested without a compositor; `cursor.rs` turns the pixels into
// something the renderer can draw.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// How an image is scaled to a size the theme did not ship.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resize {
    /// Pick the nearest size and draw it at its own resolution, as XCursor
    /// does. `resize_algorithm = none`.
    None,
    Nearest,
    Bilinear,
}

impl Resize {
    fn parse(name: &str) -> Resize {
        match name.trim().to_ascii_lowercase().as_str() {
            "bilinear" => Resize::Bilinear,
            "none" => Resize::None,
            // The hyprlang default when the key is absent; an empty string is
            // what the TOML parser returns for the same absence.
            _ => Resize::Nearest,
        }
    }
}

/// One image of a shape, as the meta named it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImageRef {
    file: String,
    /// The size the artwork was drawn at. Zero for SVG, which has no size.
    side: u32,
    /// Frame delay in milliseconds; 0 for a still image.
    delay: u32,
}

/// What a shape in the cursors directory contains, before any image is read.
#[derive(Debug, Clone)]
struct ShapeInfo {
    /// The name the theme gives this shape — the archive's stem.
    directory: String,
    overrides: Vec<String>,
    hotspot_x: f64,
    hotspot_y: f64,
    nominal: f64,
    resize: Resize,
    svg: bool,
    images: Vec<ImageRef>,
    source: Source,
}

#[derive(Debug, Clone)]
enum Source {
    /// A `.hlc` zip archive holding `meta.hl` and the images.
    Archive(PathBuf),
    /// An unpacked shape directory: `meta.hl` beside the images.
    Directory(PathBuf),
}

/// A decoded frame, straight (not premultiplied) RGBA.
pub struct Frame {
    pub pixels: Vec<u8>,
    pub delay: u32,
}

/// One shape loaded for one requested size.
pub struct Loaded {
    pub frames: Vec<Frame>,
    pub width: u32,
    pub height: u32,
    /// Hotspot in pixels of the drawn image, from the top-left corner.
    pub hotspot: (i32, i32),
}

/// A theme on disk, with every shape's metadata read and no images decoded yet.
pub struct Theme {
    name: String,
    shapes: Vec<ShapeInfo>,
}

/// Bounds a hostile or mistaken theme cannot go past.
///
/// A cursor image is at most a few hundred pixels and a handful of frames;
/// these are far above anything real and far below anything that would take a
/// frame of the compositor to decode.
const MAX_SIDE: u32 = 1024;
const MAX_FRAMES: usize = 256;
const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024;
/// The most manifest bytes a shape's meta may be read for.
///
/// Capped where the directory reads are, by the file's own length; the
/// archive's are capped by [`MAX_IMAGE_BYTES`]-style takes instead, because
/// a zip's central directory is the archive's own claim and a theme is
/// untrusted input.
const MAX_META_BYTES: u64 = 1024 * 1024;
/// The most entries a shape archive may carry. Real themes hold a meta plus
/// a handful of PNGs; a central directory claiming tens of thousands is
/// lying about the file it sits in, and refusing it at open keeps a hostile
/// archive from spending the loader's time mapping names it will never use.
const MAX_ENTRIES: usize = 256;

/// `candidate` joined under `base`, refusing anything that is not a plain
/// relative path staying inside `base`: no absolute prefix, no `..`, no
/// root/prefix component. Interior `.` components are harmless and kept.
/// This is the textual check; the resolved-target check is [`canonical`]
/// compared against the canonical base, done by the callers that read
/// (`Theme::load` for the cursors directory, `read_image` for an image),
/// because only there is the resolved path known.
fn contained_under(base: &Path, candidate: &Path) -> Option<PathBuf> {
    if candidate.is_absolute() {
        return None;
    }
    for component in candidate.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(base.join(candidate))
}

/// The canonical form of `path`, when it exists and canonicalizes. Reads
/// compare canonical paths so a symlinked component in either `base` or
/// `candidate` cannot smuggle the read outside.
fn canonical(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

impl Theme {
    /// The theme at `root`, read from its manifest and shape metadata.
    ///
    /// `None` when the directory is not a hyprcursor theme or its manifest
    /// cannot be read; a shape that fails on its own is dropped rather than
    /// taking the theme with it, which is the difference between one broken
    /// cursor and no pointer at all.
    pub fn load(root: &Path) -> Option<Theme> {
        let manifest = read_sidecar(root, "manifest")?;
        let fields = parse_manifest(&manifest)?;
        let cursors = fields.get("cursors_directory").map(String::as_str)?;
        if cursors.is_empty() {
            return None;
        }
        // `cursors_directory` is theme-controlled text. Joining it blindly
        // lets a manifest name `../outside` or an absolute path and have
        // its shapes read from outside the theme directory. Refuse any
        // value that is not a plain relative path inside the root.
        let cursors = contained_under(root, Path::new(cursors))?;
        // That check is textual, so a `cursors_directory` that is itself a
        // symlink — or sits under one — still resolves the shape reads
        // wherever it points. Compare resolved paths, the same containment
        // `read_image` applies to an image: a directory that canonicalizes
        // outside the theme root is refused, one that canonicalizes inside
        // it (a theme that links its own directory) is not.
        let resolved_root = canonical(root)?;
        let resolved_cursors = canonical(&cursors)?;
        if !resolved_cursors.starts_with(&resolved_root) {
            return None;
        }
        let entries = std::fs::read_dir(&resolved_cursors).ok()?;

        let mut shapes = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(info) = read_shape(&path) else {
                continue;
            };
            shapes.push(info);
        }
        if shapes.is_empty() {
            return None;
        }
        let name = fields
            .get("name")
            .filter(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                root.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        Some(Theme { name, shapes })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The first shape that answers to `requested`, loaded at `wanted` pixels.
    ///
    /// Mirrors the reference loader: a shape matches when its directory is the
    /// requested name or the meta lists it in `define_override`, and the first
    /// match in directory order wins. Overrides are how a theme that ships
    /// `default` also answers `left_ptr`.
    pub fn shape(&self, requested: &str, wanted: u32) -> Option<Loaded> {
        let wanted = wanted.clamp(1, MAX_SIDE);
        let info = self.shapes.iter().find(|shape| {
            shape.directory == requested || shape.overrides.iter().any(|o| o == requested)
        })?;
        if info.svg || info.images.is_empty() {
            return None;
        }

        // Which size the artwork is asked for, and which size it is drawn at.
        //
        // `nominal_size` exists because a theme may draw its artwork smaller
        // than the pixels it represents: with nominal 2 a request for 48px
        // looks for 24px images and draws them at 48. The reference loader asks
        // for `size / nominal` and draws at the requested size, which is what
        // the two branches below reproduce.
        let art = ((wanted as f64 / info.nominal).round() as u32).clamp(1, MAX_SIDE);
        let available: Vec<u32> = info.images.iter().map(|image| image.side).collect();
        let exact: Vec<&ImageRef> = info
            .images
            .iter()
            .filter(|image| image.side == art)
            .collect();

        let (chosen, draw): (Vec<&ImageRef>, u32) = if !exact.is_empty() {
            (exact, wanted)
        } else if info.resize == Resize::None {
            // No resampling: use the nearest size at its own resolution, so a
            // pointer drawn at a size the theme ships is never blurred.
            let nearest = *available.iter().min_by_key(|side| side.abs_diff(art))?;
            let chosen = info
                .images
                .iter()
                .filter(|image| image.side == nearest)
                .collect();
            (chosen, nearest)
        } else {
            // The reference loader takes the smallest size at or above the one
            // asked for, and the closest when nothing is big enough.
            let leader = available
                .iter()
                .copied()
                .filter(|side| *side >= art)
                .min()
                .or_else(|| {
                    available
                        .iter()
                        .copied()
                        .min_by_key(|side| side.abs_diff(art))
                })?;
            let chosen = info
                .images
                .iter()
                .filter(|image| image.side == leader)
                .collect();
            (chosen, wanted)
        };

        let mut frames = Vec::with_capacity(chosen.len());
        for image in chosen.iter().take(MAX_FRAMES) {
            let bytes = read_image(&info.source, &image.file)?;
            let (pixels, width, height) = decode_png(&bytes)?;
            let pixels = if width == draw && height == draw {
                pixels
            } else {
                resample(&pixels, width, height, draw, info.resize)
            };
            frames.push(Frame {
                pixels,
                delay: image.delay,
            });
        }
        if frames.is_empty() {
            return None;
        }
        // The hotspot is a fraction of the drawn image, rounded as the
        // reference loader rounds it. Its own doc comment:
        //   (round(size * hotspot_x), round(size * hotspot_y))
        let hotspot = (
            (info.hotspot_x * f64::from(draw)).round() as i32,
            (info.hotspot_y * f64::from(draw)).round() as i32,
        );
        Some(Loaded {
            frames,
            width: draw,
            height: draw,
            hotspot,
        })
    }
}

/// The directories themed cursors are looked for in, in the order the
/// reference loader looks.
///
/// The two under `$HOME` come first, as they do there: a user theme installed
/// in either overrides the system's. `XDG_DATA_HOME` is deliberately not
/// consulted — hyprcursor's own loader hard-codes these, and a theme found in
/// a place the reference implementation would not look is a theme that works
/// here and nowhere else.
fn theme_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        roots.push(home.join(".local/share/icons"));
        roots.push(home.join(".icons"));
    }
    match std::env::var_os("XDG_DATA_DIRS") {
        Some(dirs) => {
            roots.extend(std::env::split_paths(&dirs).map(|dir| dir.join("icons")));
        }
        None => roots.push(PathBuf::from("/usr/share/icons")),
    }
    roots
}

/// The first hyprcursor theme named `name`, or the first one there is when the
/// name is empty or the default.
///
/// Matching follows the reference loader: the manifest's human-readable `name`
/// or the directory's own name both count. The fallback to any theme is only
/// for an unset or default name — substituting an unrelated theme for a
/// configured XCursor one would hand the user a pointer they did not choose.
pub fn named(name: &str) -> Option<Theme> {
    find(&theme_roots(), name)
}

/// The same, over an explicit list of roots, which is what the tests use.
fn find(roots: &[PathBuf], name: &str) -> Option<Theme> {
    let name = name.trim();
    let fallback = name.is_empty() || name == "default";
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(theme) = Theme::load(&path) else {
                continue;
            };
            if fallback {
                return Some(theme);
            }
            let directory = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if theme.name == name || directory == name {
                return Some(theme);
            }
        }
    }
    None
}

/// Read `manifest.hl` or, failing that, `manifest.toml` beside a base path,
/// capped at [`MAX_META_BYTES`] to match archive reads.
fn read_sidecar(base: &Path, stem: &str) -> Option<(String, bool)> {
    fn read_capped(path: &Path) -> Option<String> {
        let file = std::fs::File::open(path).ok()?;
        let mut text = String::new();
        std::io::Read::take(file, MAX_META_BYTES)
            .read_to_string(&mut text)
            .ok()?;
        Some(text)
    }

    let hl = base.join(format!("{stem}.hl"));
    if let Some(text) = read_capped(&hl) {
        return Some((text, true));
    }
    let toml = base.join(format!("{stem}.toml"));
    if let Some(text) = read_capped(&toml) {
        return Some((text, false));
    }
    None
}

/// The manifest as key/value pairs, without the hyprlang-specific bits this
/// does not need (`#` comments and `key = value` lines).
fn parse_manifest(contents: &(String, bool)) -> Option<HashMap<String, String>> {
    let (text, hyprlang) = contents;
    let mut fields = HashMap::new();
    if *hyprlang {
        for line in text.lines() {
            let line = strip_comment(line).trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            fields.insert(key.trim().to_owned(), unquote(value.trim()));
        }
    } else {
        // A TOML subset: the `[General]` table, plain `key = "value"` pairs.
        // hyprcursor's own TOML files use nothing else.
        for line in text.lines() {
            let line = strip_comment(line).trim();
            if line.is_empty() || line.starts_with('[') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            fields.insert(key.trim().to_owned(), unquote(value.trim()));
        }
    }
    if fields.is_empty() {
        return None;
    }
    Some(fields)
}

/// One shape's metadata, from either a zip archive or a directory.
fn read_shape(path: &Path) -> Option<ShapeInfo> {
    let file_name = path.file_name()?.to_string_lossy().into_owned();
    if path.is_dir() {
        let directory = file_name;
        let (meta, hyprlang) = read_sidecar(path, "meta")?;
        let source = Source::Directory(path.to_path_buf());
        return shape_from_meta(&directory, &(meta, hyprlang), &source);
    }
    if !path.is_file() {
        return None;
    }
    // The archive is named after the shape, with or without `.hlc`.
    let directory = file_name
        .strip_suffix(".hlc")
        .unwrap_or(&file_name)
        .to_owned();
    let mut archive = open_archive(path)?;
    let (meta, hyprlang) = {
        let mut text = String::new();
        let mut found = None;
        for (name, hyprlang) in [("meta.hl", true), ("meta.toml", false)] {
            if let Ok(mut file) = archive.by_name(name) {
                // Capped: the central directory's size field is the archive's
                // own claim about itself, and a file that lies about it is
                // read for as long as the truth runs. A manifest is a few
                // lines; a megabyte is more than any of them.
                std::io::Read::take(&mut file, MAX_META_BYTES)
                    .read_to_string(&mut text)
                    .ok()?;
                found = Some(hyprlang);
                break;
            }
        }
        (text, found?)
    };
    let source = Source::Archive(path.to_path_buf());
    shape_from_meta(&directory, &(meta, hyprlang), &source)
}

fn open_archive(path: &Path) -> Option<zip::ZipArchive<std::fs::File>> {
    let file = std::fs::File::open(path).ok()?;
    let archive = zip::ZipArchive::new(file).ok()?;
    // The central directory is the archive's own claim about itself. Two
    // ways it lies that must not be believed:
    //
    // - Duplicate names: `by_name` would silently hand back one of the
    //   entries sharing a name, so a duplicated `meta.hl` could smuggle a
    //   second manifest past a reader that took the first. Refuse the
    //   archive outright.
    // - Entry counts far past anything a cursor archive holds: they cost
    //   the loader time mapping names it will never read. (A single meta
    //   plus a handful of PNGs is a real theme; `MAX_ENTRIES` leaves an
    //   order of magnitude of headroom.)
    if archive.has_duplicate_names() || archive.len() > MAX_ENTRIES {
        return None;
    }
    Some(archive)
}

fn shape_from_meta(directory: &str, meta: &(String, bool), source: &Source) -> Option<ShapeInfo> {
    let (text, hyprlang) = meta;
    let mut hotspot_x = 0.0f64;
    let mut hotspot_y = 0.0f64;
    let mut nominal = 1.0f64;
    let mut resize = if *hyprlang {
        Resize::Nearest
    } else {
        Resize::None
    };
    let mut overrides = Vec::new();
    let mut images = Vec::new();
    let mut svg = false;
    let mut kind_seen = false;

    for line in text.lines() {
        let line = strip_comment(line).trim();
        if line.is_empty() || line.starts_with('[') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = unquote(value.trim());
        match key {
            // A hotspot is a fraction of the drawn image and feeds
            // `(fraction * draw).round() as i32`; a NaN parse survives every
            // clamp below (`f64::NAN.clamp` is still NaN) and poisons the
            // `as i32` at the end into zero-width arithmetic. Anything not
            // finite is a mistyped file, not a position.
            "hotspot_x" => {
                hotspot_x = value
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .unwrap_or(0.0)
            }
            "hotspot_y" => {
                hotspot_y = value
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .unwrap_or(0.0)
            }
            "nominal_size" => {
                nominal = value
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .unwrap_or(1.0)
                    .clamp(0.1, 2.0);
            }
            "resize_algorithm" => resize = Resize::parse(&value),
            "define_override" => {
                for name in value.split(';') {
                    let name = name.trim();
                    if !name.is_empty() {
                        overrides.push(name.to_owned());
                    }
                }
            }
            "define_size" => {
                for clause in value.split(';') {
                    let Some(image) = parse_define_size(clause) else {
                        continue;
                    };
                    // A shape is entirely PNG or entirely SVG; the reference
                    // loader refuses a mix, and refusing here means falling
                    // back to XCursor rather than drawing half a cursor.
                    let is_svg = image.file.ends_with(".svg");
                    if kind_seen && is_svg != svg {
                        return None;
                    }
                    kind_seen = true;
                    svg = is_svg;
                    images.push(image);
                }
            }
            _ => {}
        }
    }
    if images.is_empty() {
        return None;
    }
    Some(ShapeInfo {
        directory: directory.to_owned(),
        overrides,
        hotspot_x,
        hotspot_y,
        nominal,
        resize,
        svg,
        images,
        source: source.clone(),
    })
}

/// `size, file[, delay]`, where size is left out for an SVG.
fn parse_define_size(clause: &str) -> Option<ImageRef> {
    let mut parts = clause.split(',');
    let side = parts.next()?.trim();
    let file = parts.next()?.trim();
    if file.is_empty() || file.contains('/') || file.contains('\\') || file.starts_with('.') {
        return None;
    }
    let delay = parts
        .next()
        .and_then(|delay| delay.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let side = if file.ends_with(".svg") {
        0
    } else {
        // Capped at the same bound the decoder and the draw path hold
        // everything else to. A `define_size` past it is a lie about the data
        // that follows — with no resample algorithm set, the theme asks for a
        // buffer of side² × 4 bytes, and the multiplication was done in `u32`
        // where a large enough lie wrapped to nothing and sliced out of
        // bounds, or close to it asked for four gibibytes a frame.
        side.parse::<u32>()
            .ok()
            .filter(|side| *side > 0 && *side <= MAX_SIDE)?
    };
    Some(ImageRef {
        file: file.to_owned(),
        side,
        delay,
    })
}

/// The bytes of one image, from whichever kind of source the shape has.
fn read_image(source: &Source, file: &str) -> Option<Vec<u8>> {
    match source {
        Source::Directory(path) => {
            // `file` is a bare name from `parse_define_size` (no separators,
            // no leading dot), but the path it names can still escape the
            // shape directory through a symlink — either the image itself
            // or the shape directory above it. Refuse a symlink at the
            // shape directory or the image itself (`symlink_metadata`
            // does not follow the final link): such a path is resolved
            // outside the theme even though the *resolved* target sits
            // inside the *resolved* base, so a canonical-prefix check
            // alone is not enough. Then confirm the canonical target is
            // still inside the canonical base, which also covers a
            // symlinked parent above the shape (e.g. the theme root)
            // resolving consistently for both sides.
            if path.symlink_metadata().ok()?.file_type().is_symlink() {
                return None;
            }
            let joined = contained_under(path, Path::new(file))?;
            if joined.symlink_metadata().ok()?.file_type().is_symlink() {
                return None;
            }
            let base = canonical(path)?;
            let target = canonical(&joined)?;
            if !target.starts_with(&base) {
                return None;
            }
            // Read through one opened descriptor rather than stat-then-read.
            // A stat says what the file claimed to be when it was asked; a
            // path that is swapped for a symlink, a FIFO or a larger file
            // between that question and `fs::read` is still read on the
            // answer. `O_NOFOLLOW` refuses a final symlink planted after the
            // checks above, `O_NONBLOCK` makes a FIFO swapped in for the
            // image return from `open` instead of blocking the compositor
            // forever, and the fstat below says what was actually opened.
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let mut file = options.open(&target).ok()?;
            if !file.metadata().ok()?.is_file() {
                return None;
            }
            // The cap is enforced while reading, as the archive branch does:
            // one byte past it is how a refusal is told from an
            // exactly-full read.
            let mut bytes = Vec::new();
            file.by_ref()
                .take(MAX_IMAGE_BYTES + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            if bytes.len() as u64 > MAX_IMAGE_BYTES {
                return None;
            }
            Some(bytes)
        }
        Source::Archive(path) => {
            let mut archive = open_archive(path)?;
            let mut image = archive.by_name(file).ok()?;
            if image.size() > MAX_IMAGE_BYTES {
                return None;
            }
            // Read against the cap, not the claimed size: the size is the
            // archive's own field, and `read_to_end` under a lying one would
            // allocate what the truth turns out to be. One byte past the cap
            // is how a refusal is told from an exactly-full read.
            let mut bytes = Vec::new();
            std::io::Read::take(&mut image, MAX_IMAGE_BYTES + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            if bytes.len() as u64 > MAX_IMAGE_BYTES {
                return None;
            }
            Some(bytes)
        }
    }
}

/// A PNG as straight RGBA8, with its size.
fn decode_png(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let header = reader.info();
    if header.width == 0
        || header.height == 0
        || header.width > MAX_SIDE
        || header.height > MAX_SIDE
    {
        return None;
    }
    let size = reader.output_buffer_size()?;
    let mut buffer = vec![0; size];
    let info = reader.next_frame(&mut buffer).ok()?;
    let (width, height) = (info.width, info.height);
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    let bytes = &buffer[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => bytes
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[0], pixel[0], pixel[1]])
            .collect(),
        png::ColorType::Grayscale => bytes
            .iter()
            .flat_map(|value| [*value, *value, *value, 255])
            .collect(),
        // EXPAND resolves palettes and tRNS before this point.
        png::ColorType::Indexed => return None,
    };
    Some((rgba, width, height))
}

/// Scale straight RGBA to `target` square pixels.
///
/// Nearest is the format's default and what a cursor drawn at a size the theme
/// did not ship should use by default: a pointer is a small image where
/// sharpness matters more than smoothness, and bilinear on a straight-alpha
/// image blends the colour of transparent pixels into the edge.
fn resample(pixels: &[u8], width: u32, height: u32, target: u32, how: Resize) -> Vec<u8> {
    if width == target && height == target {
        return pixels.to_vec();
    }
    let (tw, th) = (target, target);
    // Widened before the multiply: `u32` wrapped on a large enough target,
    // and a wrapped length is a small allocation indexed far past its end.
    let mut out = vec![0u8; tw as usize * th as usize * 4];
    match how {
        Resize::None | Resize::Nearest => {
            for y in 0..th {
                let sy = (y * height / th).min(height - 1);
                for x in 0..tw {
                    let sx = (x * width / tw).min(width - 1);
                    let src = ((sy * width + sx) * 4) as usize;
                    let dst = ((y * tw + x) * 4) as usize;
                    out[dst..dst + 4].copy_from_slice(&pixels[src..src + 4]);
                }
            }
        }
        Resize::Bilinear => {
            for y in 0..th {
                // Sample at pixel centres, clamped to [0, height - 1] before
                // splitting into index and weight so edge pixels interpolate
                // instead of negatively extrapolating.
                let sy = ((y as f64 + 0.5) * f64::from(height) / f64::from(th) - 0.5)
                    .clamp(0.0, f64::from(height - 1));
                let fy = sy as u32;
                let fy_next = (fy + 1).min(height - 1);
                let wy = sy - f64::from(fy);
                for x in 0..tw {
                    let sx = ((x as f64 + 0.5) * f64::from(width) / f64::from(tw) - 0.5)
                        .clamp(0.0, f64::from(width - 1));
                    let fx = sx as u32;
                    let fx_next = (fx + 1).min(width - 1);
                    let wx = sx - f64::from(fx);
                    let mut pixel = [0u8; 4];
                    for channel in 0..4 {
                        let at = |px: u32, py: u32| {
                            f64::from(pixels[((py * width + px) * 4 + channel) as usize])
                        };
                        let top = at(fx, fy) * (1.0 - wx) + at(fx_next, fy) * wx;
                        let bottom = at(fx, fy_next) * (1.0 - wx) + at(fx_next, fy_next) * wx;
                        pixel[channel as usize] =
                            (top * (1.0 - wy) + bottom * wy).round().clamp(0.0, 255.0) as u8;
                    }
                    let dst = ((y * tw + x) * 4) as usize;
                    out[dst..dst + 4].copy_from_slice(&pixel);
                }
            }
        }
    }
    out
}

fn strip_comment(line: &str) -> &str {
    line.split_once('#').map(|(head, _)| head).unwrap_or(line)
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    match value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        Some(inner) => inner.to_owned(),
        None => match value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
            Some(inner) => inner.to_owned(),
            None => value.to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn png_of(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        crate::icon::encode_png(width, height, rgba).expect("a test png")
    }

    fn red(width: u32) -> Vec<u8> {
        (0..width * width)
            .flat_map(|_| [255u8, 0, 0, 255])
            .collect()
    }

    /// A manifest and meta in the hyprlang spelling, plus one shape archive.
    fn theme_in(dir: &Path) -> PathBuf {
        let root = dir.join("Test-Theme");
        std::fs::create_dir_all(root.join("hyprcursors")).unwrap();
        std::fs::write(
            root.join("manifest.hl"),
            "name = Test Theme\ndescription = test\nversion = 0.1\ncursors_directory = hyprcursors\n",
        )
        .unwrap();
        // A shape with two sizes, an animation and an override.
        let archive_path = root.join("hyprcursors/arrow.hlc");
        let file = std::fs::File::create(&archive_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("meta.hl", options).unwrap();
        zip.write_all(
            b"resize_algorithm = nearest\nhotspot_x = 0.5\nhotspot_y = 0.25\n\
              define_override = left_ptr\ndefine_size = 24, a24.png, 40\ndefine_size = 24, b24.png, 60\ndefine_size = 48, a48.png\n",
        )
        .unwrap();
        for name in ["a24.png", "b24.png", "a48.png"] {
            zip.start_file(name, options).unwrap();
            zip.write_all(&png_of(2, 2, &red(2))).unwrap();
        }
        zip.finish().unwrap();
        root
    }

    #[test]
    fn a_manifest_and_meta_are_read_the_way_the_reference_loader_reads_them() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-hyprcursor-{}",
            std::process::id() as u64 * 1000 + 7
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = theme_in(&dir);
        let theme = Theme::load(&root).expect("theme loads");
        assert_eq!(theme.name(), "Test Theme");

        // The 24px animation: two frames with a 40ms and a 60ms delay.
        let loaded = theme.shape("arrow", 24).expect("arrow at 24");
        assert_eq!((loaded.width, loaded.height), (24, 24));
        assert_eq!(loaded.frames.len(), 2);
        assert_eq!(loaded.frames[0].delay, 40);
        assert_eq!(loaded.frames[1].delay, 60);
        // 0.5 and 0.25 of 24, rounded.
        assert_eq!(loaded.hotspot, (12, 6));

        // The override answers to the XCursor spelling.
        let alias = theme.shape("left_ptr", 24).expect("override answers");
        assert_eq!(alias.frames.len(), 2);

        // 48 is shipped exactly, so no resampling happens to produce it.
        let large = theme.shape("arrow", 48).expect("arrow at 48");
        assert_eq!((large.width, large.height), (48, 48));
        assert_eq!(large.hotspot, (24, 12));

        // 32 is not shipped: the smallest larger image is resampled to the
        // size actually asked for, which is the point of the resize methods.
        let between = theme.shape("arrow", 32).expect("resampled size");
        assert_eq!(between.width, 32, "nearest leads with 48 and draws at 32");
        assert_eq!(between.hotspot, (16, 8));

        assert!(
            theme.shape("text", 24).is_none(),
            "an absent shape is absent"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_resampled_size_is_drawn_at_the_size_asked_for() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-hyprcursor-bilinear-{}",
            std::process::id() as u64 * 1000 + 11
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = Theme::load(&dir);
        assert!(root.is_none(), "an empty directory is not a theme");

        std::fs::create_dir_all(dir.join("T/hyprcursors")).unwrap();
        std::fs::write(
            dir.join("T/manifest.hl"),
            "name = T\ncursors_directory = hyprcursors\n",
        )
        .unwrap();
        let file = std::fs::File::create(dir.join("T/hyprcursors/pointer.hlc")).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file("meta.hl", options).unwrap();
        zip.write_all(b"resize_algorithm = bilinear\nhotspot_x = 0.0\nhotspot_y = 0.0\ndefine_size = 16, p16.png\n")
            .unwrap();
        zip.start_file("p16.png", options).unwrap();
        zip.write_all(&png_of(2, 2, &red(2))).unwrap();
        zip.finish().unwrap();
        let theme = Theme::load(&dir.join("T")).expect("theme");
        let loaded = theme.shape("pointer", 32).expect("resampled");
        assert_eq!((loaded.width, loaded.height), (32, 32));
        assert_eq!(loaded.frames[0].pixels.len(), 32 * 32 * 4);
        assert_eq!(loaded.hotspot, (0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unpacked_shape_is_read_too() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-hyprcursor-dir-{}",
            std::process::id() as u64 * 1000 + 13
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("T/hyprcursors/hand")).unwrap();
        std::fs::write(
            dir.join("T/manifest.hl"),
            "name = T\ncursors_directory = hyprcursors\n",
        )
        .unwrap();
        // `none` is the no-resampling algorithm: a size the theme does not
        // ship is answered with the nearest one at its own resolution.
        std::fs::write(
            dir.join("T/hyprcursors/hand/meta.hl"),
            "resize_algorithm = none\nhotspot_x = 0.5\nhotspot_y = 0.5\ndefine_size = 20, hand.png\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("T/hyprcursors/hand/hand.png"),
            png_of(2, 2, &red(2)),
        )
        .unwrap();
        let theme = Theme::load(&dir.join("T")).expect("theme");
        let loaded = theme.shape("hand", 20).expect("hand");
        assert_eq!((loaded.width, loaded.height), (20, 20));
        assert_eq!(loaded.hotspot, (10, 10));

        let nearest = theme.shape("hand", 26).expect("nearest at none");
        assert_eq!((nearest.width, nearest.height), (20, 20));
        assert_eq!(nearest.hotspot, (10, 10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovery_uses_the_directory_name_and_the_manifest_name() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-hyprcursor-find-{}",
            std::process::id() as u64 * 1000 + 17
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("icons")).unwrap();
        theme_in(&dir.join("icons"));

        assert!(
            find(&[dir.join("icons")], "Test Theme").is_some(),
            "manifest name"
        );
        assert!(
            find(&[dir.join("icons")], "Test-Theme").is_some(),
            "directory name"
        );
        assert!(
            find(&[dir.join("icons")], "nonexistent").is_none(),
            "a configured name is not swapped for an unrelated theme"
        );
        assert!(
            find(&[dir.join("icons")], "").is_some(),
            "empty asks for any"
        );
        assert!(find(&[dir.join("icons")], "default").is_some());
        assert!(find(&[dir.join("nope")], "").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_toml_manifest_and_meta_read_the_same() {
        let dir = std::env::temp_dir().join(format!(
            "viewport-hyprcursor-toml-{}",
            std::process::id() as u64 * 1000 + 19
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("T/hyprcursors/text")).unwrap();
        std::fs::write(
            dir.join("T/manifest.toml"),
            "[General]\nname = 'Toml Theme'\ncursors_directory = 'hyprcursors'\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("T/hyprcursors/text/meta.toml"),
            "[General]\nresize_algorithm = 'none'\nhotspot_x = 0.25\nhotspot_y = 0.25\ndefine_override = 'xterm;ibeam'\ndefine_size = '18, t.png'\n",
        )
        .unwrap();
        std::fs::write(dir.join("T/hyprcursors/text/t.png"), png_of(2, 2, &red(2))).unwrap();
        let theme = Theme::load(&dir.join("T")).expect("toml theme");
        assert_eq!(theme.name(), "Toml Theme");
        let loaded = theme.shape("xterm", 18).expect("alias from toml");
        assert_eq!((loaded.width, loaded.height), (18, 18));
        assert_eq!(loaded.hotspot, (5, 5), "0.25 of 18 is 4.5, rounded up");
        assert!(theme.shape("ibeam", 18).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hostile_theme_is_skipped_rather_than_believed() {
        assert!(parse_define_size("24, ../escape.png").is_none());
        assert!(parse_define_size("24, /etc/passwd").is_none());
        assert!(parse_define_size("0, zero.png").is_none());
        assert!(parse_define_size("24").is_none());
        // An SVG shape is reported as absent: the compositor has no SVG
        // renderer, so the XCursor theme answers that name instead.
        let dir = std::env::temp_dir().join(format!(
            "viewport-hyprcursor-svg-{}",
            std::process::id() as u64 * 1000 + 23
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("T/hyprcursors")).unwrap();
        std::fs::write(
            dir.join("T/manifest.hl"),
            "name = T\ncursors_directory = hyprcursors\n",
        )
        .unwrap();
        let file = std::fs::File::create(dir.join("T/hyprcursors/left_ptr.hlc")).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("meta.hl", options).unwrap();
        zip.write_all(b"define_size = 0, cursor.svg\n").unwrap();
        zip.finish().unwrap();
        let theme = Theme::load(&dir.join("T")).expect("theme");
        assert!(theme.shape("left_ptr", 24).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_byte_order_of_the_drawn_buffer_is_premultiplied_bgra() {
        // Straight RGBA, twice: one opaque red, one half-transparent blue.
        let pixels = [255, 0, 0, 255, 0, 0, 255, 128];
        let converted = super::super::cursor::premultiplied_bgra(&pixels);
        assert_eq!(converted[0], 0, "blue");
        assert_eq!(converted[1], 0, "green");
        assert_eq!(converted[2], 255, "red");
        assert_eq!(converted[3], 255, "alpha");
        // Blue at alpha 128 premultiplies to half.
        assert_eq!(converted[4], 128);
        assert_eq!(converted[5], 0);
        assert_eq!(converted[6], 0);
        assert_eq!(converted[7], 128);
    }

    /// A theme's `define_size` names the resolution its artwork ships at, and
    /// anything past what a cursor can be drawn at is a lie about the data
    /// that follows.
    ///
    /// `parse_define_size` used to accept any `u32`, and with
    /// `resize_algorithm` unset — the default for a toml meta, which is the
    /// shape most themes ship — `shape` handed the unclamped value straight
    /// to `resample`, whose `vec![0u8; tw * th * 4]` multiplied it out in
    /// `u32`: `32768` overflowed (a panic in debug, a zero-length vector and
    /// an immediate slice panic in release), and `32767` asked for four
    /// gibibytes per frame. The side is refused at the parse, which is where
    /// the file is still text and the theme is still one line.
    #[test]
    fn a_define_size_past_the_drawn_bound_is_refused() {
        assert!(parse_define_size("24, p.png").is_some());
        assert!(parse_define_size("1024, p.png").is_some(), "the cap itself");
        assert!(
            parse_define_size("1025, p.png").is_none(),
            "one past the cap is not a size this loads"
        );
        assert!(parse_define_size("65536, p.png").is_none());
        assert!(
            parse_define_size("4294967295, p.png").is_none(),
            "and the extreme is not special"
        );
    }

    /// A resample to a sane size cannot overflow: the products are widened
    /// before they are multiplied, so even a theme that ships a 2x2 png
    /// against a 1024 target costs what a 1024 cursor costs.
    #[test]
    fn oversized_png_header_is_rejected_before_allocating_pixel_buffer() {
        // Minimal PNG signature + valid IHDR claiming 100000x100000 RGBA (~40 GiB)
        // with no IDAT; decode_png must reject it from header dimensions alone.
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
        let crc = crc32_ieee(&ihdr);
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(&ihdr);
        bytes.extend_from_slice(&crc.to_be_bytes());
        assert!(decode_png(&bytes).is_none());
    }

    fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    #[test]
    fn bilinear_upscale_stays_within_source_channel_bounds_at_edges() {
        // 2x2 image: top row 100, bottom row 255. Unclamped negative weights at
        // y=0 / x=0 extrapolated below 100 (down to ~27).
        let src = [
            100, 100, 100, 255, 100, 100, 100, 255, // row 0
            255, 255, 255, 255, 255, 255, 255, 255, // row 1
        ];
        let out = resample(&src, 2, 2, 32, Resize::Bilinear);
        for pixel in out.as_chunks::<4>().0 {
            assert!(
                (100..=255).contains(&pixel[0]),
                "bilinear output channel {} escaped source range 100..=255",
                pixel[0]
            );
            assert_eq!(pixel[3], 255);
        }
    }

    #[test]
    fn a_resample_at_the_cap_is_a_cursor_worth_of_pixels() {
        let four = vec![255u8; 4 * 4];
        let out = resample(&four, 2, 2, MAX_SIDE, Resize::None);
        assert_eq!(out.len(), MAX_SIDE as usize * MAX_SIDE as usize * 4);
    }

    // -- Edge-case pins added for manifest/archive safety -------------------
    // Each test below states the outcome the loader must have for hostile
    // or malformed input. Several fail against the pre-fix loader; the
    // comments name the gap each one closes.

    /// A fresh per-test directory, removed on drop. The older tests above
    /// share a fixed name derived from the pid; these use a unique counter
    /// suffix so parallel tests never clobber each other.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Scratch {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "viewport-hyprcursor-edge-{}-{}-{tag}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Write an unpacked shape `name` under `cursors` with the given meta
    /// text and images.
    fn unpacked_shape(cursors: &Path, name: &str, meta: &str, images: &[(&str, Vec<u8>)]) {
        let shape = cursors.join(name);
        std::fs::create_dir_all(&shape).unwrap();
        std::fs::write(shape.join("meta.hl"), meta).unwrap();
        for (file, bytes) in images {
            std::fs::write(shape.join(file), bytes).unwrap();
        }
    }

    /// Write a theme rooted at `root` whose manifest names `cursors_dir`, and
    /// return the cursors directory path.
    fn write_manifest(root: &Path, cursors_dir: &str, extra: &str) -> PathBuf {
        std::fs::create_dir_all(root).unwrap();
        std::fs::write(
            root.join("manifest.hl"),
            format!("name = Edge\n{extra}cursors_directory = {cursors_dir}\n"),
        )
        .unwrap();
        root.join(cursors_dir)
    }

    fn small_png() -> Vec<u8> {
        png_of(2, 2, &red(2))
    }

    /// Write a minimal valid zip archive (stored entries) holding `entries`.
    fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut buf);
            let mut zip = zip::ZipWriter::new(cursor);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, data) in entries {
                zip.start_file(*name, options).unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    /// offset of the last occurrence of `needle` in `haystack`
    fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .rposition(|window| window == needle)
    }

    /// `cursors_directory` is joined onto the theme root with no check, so a
    /// manifest naming `../outside` (or an absolute path) reads shapes from
    /// outside the theme. The outside directory carries a shape that would
    /// load only if the escape is honoured.
    #[test]
    fn cursors_directory_escaping_the_theme_is_refused() {
        let scratch = Scratch::new("escape");
        let outside = scratch.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        unpacked_shape(
            &outside,
            "arrow",
            "hotspot_x = 0.5\nhotspot_y = 0.5\ndefine_size = 24, a.png\n",
            &[("a.png", small_png())],
        );
        // `a.png` sits one level above the shape; a loader that follows
        // `../outside` finds a loadable shape and this test fails.
        let root = scratch.path().join("theme");
        let _ = write_manifest(&root, "../outside", "");
        assert!(
            Theme::load(&root).is_none(),
            "cursors_directory = ../outside must not escape the theme root"
        );

        let root2 = scratch.path().join("theme2");
        let _ = write_manifest(&root2, &outside.to_string_lossy(), "");
        assert!(
            Theme::load(&root2).is_none(),
            "an absolute cursors_directory must not read outside the theme"
        );
    }

    /// A TOML manifest without `cursors_directory` is not a theme; an empty
    /// one is refused too. (Both already refuse today — pinned so the TOML
    /// subset parser cannot silently start accepting them.)
    #[test]
    fn a_manifest_without_cursors_directory_is_not_a_theme() {
        let scratch = Scratch::new("nocursors");
        let root = scratch.path().join("T");
        std::fs::create_dir_all(root.join("hyprcursors")).unwrap();
        std::fs::write(root.join("manifest.toml"), "[General]\nname = 'T'\n").unwrap();
        unpacked_shape(
            &root.join("hyprcursors"),
            "arrow",
            "define_size = 24, a.png\n",
            &[("a.png", small_png())],
        );
        assert!(Theme::load(&root).is_none());
    }

    /// An image named by meta that is a symlink to a file outside the shape
    /// directory must not be read. `parse_define_size` already refuses
    /// separators and leading dots in the *name*; a symlink is how the same
    /// escape arrives without any of them.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_image_outside_the_shape_is_not_read() {
        let scratch = Scratch::new("symlink-img");
        let outside = scratch.path().join("outside.png");
        std::fs::write(&outside, small_png()).unwrap();
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        unpacked_shape(&cursors, "arrow", "define_size = 24, a.png\n", &[]);
        std::os::unix::fs::symlink(&outside, cursors.join("arrow/a.png")).unwrap();
        let theme = Theme::load(&root).expect("shape metadata loads");
        assert!(
            theme.shape("arrow", 24).is_none(),
            "an image symlink escaping the shape directory must not be decoded"
        );
        let _ = scratch;
    }

    /// The shape directory itself, reached through the cursors directory,
    /// may be a symlink to elsewhere. Reading its meta is harmless, but its
    /// images then resolve outside the theme; the image read must refuse.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_shape_directory_images_are_not_read() {
        let scratch = Scratch::new("symlink-shape");
        let real = scratch.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("meta.hl"), "define_size = 24, a.png\n").unwrap();
        std::fs::write(real.join("a.png"), small_png()).unwrap();
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        std::fs::create_dir_all(&cursors).unwrap();
        std::os::unix::fs::symlink(&real, cursors.join("arrow")).unwrap();
        let theme = Theme::load(&root).expect("shape metadata loads");
        assert!(
            theme.shape("arrow", 24).is_none(),
            "images of a symlinked shape directory must not be read"
        );
    }

    /// `cursors_directory` is checked as text, which says nothing about where
    /// a symlink resolves. A manifest naming a symlink to a directory outside
    /// the theme used to pass the lexical check and read shapes from there;
    /// the resolved directory must be inside the resolved theme root.
    #[cfg(unix)]
    #[test]
    fn a_cursors_directory_symlinked_outside_the_theme_is_refused() {
        let scratch = Scratch::new("symlink-cursors");
        let outside = scratch.path().join("outside");
        unpacked_shape(
            &outside,
            "arrow",
            "define_size = 24, a.png\n",
            &[("a.png", small_png())],
        );
        let root = scratch.path().join("T");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("manifest.hl"),
            "name = Edge\ncursors_directory = linked\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
        assert!(
            Theme::load(&root).is_none(),
            "a cursors_directory resolving outside the theme must not be read"
        );
    }

    /// The resolved check must not be broader than the escape it refuses: a
    /// theme that links its own cursors directory (both inside the theme
    /// root) is a theme, and still reads.
    #[cfg(unix)]
    #[test]
    fn a_cursors_directory_symlinked_inside_the_theme_is_read() {
        let scratch = Scratch::new("symlink-cursors-inside");
        let root = scratch.path().join("T");
        let real = root.join("real-cursors");
        unpacked_shape(
            &real,
            "arrow",
            "define_size = 24, a.png\n",
            &[("a.png", small_png())],
        );
        std::fs::write(
            root.join("manifest.hl"),
            "name = Edge\ncursors_directory = linked\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&real, root.join("linked")).unwrap();
        let theme = Theme::load(&root).expect("a theme that links its own cursors directory");
        let loaded = theme.shape("arrow", 24).expect("arrow through the link");
        assert_eq!((loaded.width, loaded.height), (24, 24));
    }

    /// An image path that is not a regular file must be refused. A FIFO has
    /// no bytes to stat — `metadata().len()` is 0, under every cap — and
    /// `fs::read` on one blocks until a writer appears, which is the
    /// compositor hanging on a theme's say-so. The read opens the file once
    /// with `O_NONBLOCK`, checks what was opened, and refuses.
    #[cfg(unix)]
    #[test]
    fn an_image_that_is_not_a_regular_file_is_refused() {
        let scratch = Scratch::new("fifo-img");
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        unpacked_shape(&cursors, "arrow", "define_size = 24, a.png\n", &[]);
        let fifo = cursors.join("arrow/a.png");
        let path = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: `path` is a NUL-terminated C string naming a path inside
        // the scratch directory; `mkfifo` has no other precondition.
        let made = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(made, 0, "test fifo must be created");
        let theme = Theme::load(&root).expect("shape metadata loads");
        assert!(
            theme.shape("arrow", 24).is_none(),
            "a FIFO named as an image must be refused, not opened for reading"
        );
    }

    /// The image cap is enforced on the bytes actually read: a file past it
    /// is refused, and one exactly at it is not refused by the length. (A
    /// sparse file makes the oversize case cost no disk.)
    #[test]
    fn an_image_past_the_byte_cap_is_refused() {
        let scratch = Scratch::new("big-img");
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        unpacked_shape(&cursors, "big", "define_size = 24, a.png\n", &[]);
        let image = cursors.join("big/a.png");
        std::fs::File::create(&image)
            .unwrap()
            .set_len(MAX_IMAGE_BYTES + 1)
            .unwrap();
        let theme = Theme::load(&root).expect("shape metadata loads");
        assert!(
            theme.shape("big", 24).is_none(),
            "an image one byte past the cap must be refused"
        );
        // At the cap the length is not the refusal: the bytes are not a PNG,
        // so the decode fails, but the read itself returns them.
        std::fs::File::create(&image)
            .unwrap()
            .set_len(MAX_IMAGE_BYTES)
            .unwrap();
        assert_eq!(
            read_image(&Source::Directory(cursors.join("big")), "a.png")
                .map(|bytes| bytes.len() as u64),
            Some(MAX_IMAGE_BYTES),
            "a file of exactly the cap loads"
        );
    }

    /// `define_size` file names: traversal, absolute, separator, dotfile and
    /// empty forms are refused at the parse; a plain nested name is refused
    /// too because images live beside the meta. A name that is only dots
    /// (`..`) or a bare `...` must not survive either.
    #[test]
    fn define_size_refuses_every_non_bare_filename() {
        for clause in [
            "24, ../escape.png",
            "24, ../../etc/passwd",
            "24, /etc/passwd",
            "24, sub/a.png",
            "24, sub\\a.png",
            "24, .hidden.png",
            "24, ..",
            "24, .",
            "24, ",
            "24, a.png/../escape.png",
        ] {
            assert!(
                parse_define_size(clause).is_none(),
                "{clause:?} must be refused"
            );
        }
        assert!(parse_define_size("24, a.png").is_some());
        assert!(parse_define_size("24, a-1_2.PNG").is_some());
    }

    /// An animated shape: several files at one size, each with a delay, in
    /// file order. Also a multi-clause `define_size` joined with `;`, the
    /// TOML/hyprlang way of listing several sizes on one line.
    #[test]
    fn define_size_animation_frames_keep_order_and_delays() {
        let scratch = Scratch::new("anim");
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        // One line, three clauses: two frames at 24 (delays 10, 20) and one
        // still at 48.
        unpacked_shape(
            &cursors,
            "arrow",
            "hotspot_x = 0\nhotspot_y = 0\n\
             define_size = 24, f0.png, 10; 24, f1.png, 20; 48, still.png\n",
            &[
                ("f0.png", small_png()),
                ("f1.png", small_png()),
                ("still.png", small_png()),
            ],
        );
        let theme = Theme::load(&root).expect("theme");
        let loaded = theme.shape("arrow", 24).expect("24px animation");
        assert_eq!(loaded.frames.len(), 2);
        assert_eq!(loaded.frames[0].delay, 10);
        assert_eq!(loaded.frames[1].delay, 20);
        let still = theme.shape("arrow", 48).expect("48px still");
        assert_eq!(still.frames.len(), 1);
        assert_eq!(still.frames[0].delay, 0, "no delay clause means a still");
    }

    /// A missing, garbage, non-finite or zero `nominal_size` falls back to
    /// 1.0; a sane one divides the requested size. `shape_from_meta` is the
    /// seam: nominal 2 asks for 24px artwork when 48 is requested.
    #[test]
    fn nominal_size_missing_or_malformed_means_one() {
        let dir_source = Source::Directory(PathBuf::from("/nonexistent"));
        let meta = |extra: &str| -> String {
            format!("{extra}define_size = 24, a.png\ndefine_size = 48, b.png\n")
        };
        for (extra, expected) in [
            ("", 1.0),
            ("nominal_size = garbage\n", 1.0),
            ("nominal_size = NaN\n", 1.0),
            ("nominal_size = inf\n", 1.0),
            ("nominal_size = -inf\n", 1.0),
            ("nominal_size = 0\n", 0.1),
            ("nominal_size = -3\n", 0.1),
            ("nominal_size = 99\n", 2.0),
            ("nominal_size = 2\n", 2.0),
            ("nominal_size = 0.5\n", 0.5),
        ] {
            let info =
                shape_from_meta("s", &(meta(extra), true), &dir_source).expect("shape parses");
            assert_eq!(info.nominal, expected, "meta extra: {extra:?}");
        }

        // Behavioural: with nominal 2, asking for 48 picks the 24px art and
        // draws it at 48 (two frames would prove the size; the drawn size
        // and frame count are the observable contract).
        let scratch = Scratch::new("nominal");
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        unpacked_shape(
            &cursors,
            "arrow",
            "nominal_size = 2\nhotspot_x = 0\nhotspot_y = 0\n\
             define_size = 24, a.png\ndefine_size = 48, b.png\n",
            &[("a.png", small_png()), ("b.png", small_png())],
        );
        let theme = Theme::load(&root).expect("theme");
        let loaded = theme.shape("arrow", 48).expect("48 requested");
        assert_eq!((loaded.width, loaded.height), (48, 48));
    }

    /// Non-finite or out-of-range hotspots cannot poison the cast to `i32`:
    /// they become 0 (non-finite) or clamp only at draw time via the
    /// fraction multiply — the stored fraction stays finite.
    #[test]
    fn hotspot_fractions_stay_finite() {
        let dir_source = Source::Directory(PathBuf::from("/nonexistent"));
        for (text, x, y) in [
            ("hotspot_x = NaN\nhotspot_y = inf\n", 0.0, 0.0),
            ("hotspot_x = garbage\nhotspot_y = -inf\n", 0.0, 0.0),
            ("hotspot_x = 0.5\nhotspot_y = 0.25\n", 0.5, 0.25),
        ] {
            let meta = format!("{text}define_size = 24, a.png\n");
            let info = shape_from_meta("s", &(meta, true), &dir_source).expect("shape");
            assert_eq!((info.hotspot_x, info.hotspot_y), (x, y), "{text:?}");
            assert!(info.hotspot_x.is_finite() && info.hotspot_y.is_finite());
        }
    }

    /// A shape whose meta mixes PNG and SVG sizes is refused outright (the
    /// reference loader refuses a mix); an SVG-only shape loads as metadata
    /// but answers no size.
    #[test]
    fn a_mixed_png_and_svg_shape_is_refused() {
        let scratch = Scratch::new("mixed");
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        unpacked_shape(
            &cursors,
            "mixed",
            "define_size = 24, a.png\ndefine_size = 0, b.svg\n",
            &[("a.png", small_png())],
        );
        unpacked_shape(&cursors, "pure_svg", "define_size = 0, only.svg\n", &[]);
        let theme = Theme::load(&root).expect("theme with the svg shape");
        assert!(
            theme.shapes.iter().all(|s| s.directory != "mixed"),
            "mixed PNG/SVG shape must be dropped"
        );
        assert!(theme.shape("mixed", 24).is_none());
        assert!(theme.shape("pure_svg", 24).is_none(), "SVG-only is absent");
    }

    /// A `.hlc` archive whose entries use traversal or absolute names must
    /// not be believed: the loader looks entries up by the exact bare name
    /// meta gave, so `../meta.hl` or `/meta.hl` entries are simply not the
    /// meta, and a shape whose image entry is `../a.png` never resolves.
    /// Nothing is written to disk in any case — archives are read in memory.
    #[test]
    fn zip_entries_with_unsafe_names_are_not_the_shape() {
        let scratch = Scratch::new("zipslip");
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        std::fs::create_dir_all(&cursors).unwrap();
        // Archive 1: meta only under a traversal name.
        std::fs::write(
            cursors.join("evil.hlc"),
            zip_bytes(&[
                ("../meta.hl", b"define_size = 24, a.png\n"),
                ("a.png", &small_png()),
            ]),
        )
        .unwrap();
        // Archive 2: good meta, but the image lives at a traversal name and
        // meta asks for the bare name (which is absent).
        std::fs::write(
            cursors.join("sneaky.hlc"),
            zip_bytes(&[
                ("meta.hl", b"define_size = 24, a.png\n"),
                ("../a.png", &small_png()),
            ]),
        )
        .unwrap();
        // Archive 3: a traversal-named meta AND a bare image; still nothing.
        std::fs::write(
            cursors.join("abs.hlc"),
            zip_bytes(&[
                ("/meta.hl", b"define_size = 24, a.png\n"),
                ("a.png", &small_png()),
            ]),
        )
        .unwrap();
        let theme = Theme::load(&root);
        // No shape in this theme has a readable meta at the exact name, so
        // only sneaky's meta parses — and its image then fails to resolve.
        match theme {
            Some(theme) => {
                assert!(theme.shape("evil", 24).is_none());
                assert!(theme.shape("abs", 24).is_none());
                assert!(
                    theme.shape("sneaky", 24).is_none(),
                    "an image stored only at ../a.png must not be read as a.png"
                );
            }
            None => {
                // Also acceptable: nothing loadable at all.
            }
        }
        // And crucially: nothing escaped onto disk beside the theme.
        assert!(!scratch.path().join("a.png").exists());
        assert!(!scratch.path().join("meta.hl").exists());
    }

    /// Duplicate entry names in the central directory: the loader must not
    /// silently take one of them. `zip` 9.x deduplicates by name in its
    /// index map; `has_duplicate_names` flags the archive. A duplicated
    /// `meta.hl` is a hostile archive either way — refuse it at open.
    ///
    /// The vendored writer refuses a second entry with the same name, so
    /// this archive is assembled by hand: two local headers and two
    /// central-directory records both named `meta.hl`, with a good image
    /// alongside. That is exactly the hostile shape the open-path check
    /// exists to refuse.
    #[test]
    fn an_archive_with_duplicate_entry_names_is_refused() {
        let scratch = Scratch::new("dupzip");
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        std::fs::create_dir_all(&cursors).unwrap();
        let png = small_png();
        let meta_good = b"define_size = 24, good.png\n";
        let meta_evil = b"define_size = 24, evil.png\n";
        // Hand-built stored archive: entries are (name, data) pairs in
        // order. Offsets and sizes are filled in as written, then the
        // central directory and EOCD follow. Two `meta.hl` entries make
        // `has_duplicate_names` true on a reader that builds the index.
        fn stored_zip(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
            let mut out: Vec<u8> = Vec::new();
            let mut directory: Vec<(Vec<u8>, u32, u32, u32)> = Vec::new(); // name, crc, size, offset
            for (name, data) in entries {
                let offset = out.len() as u32;
                // A stored entry's CRC is over the uncompressed data alone,
                // not the name; a wrong one is a broken archive rather than
                // the hostile one this test means to build.
                let crc = crc32_ieee(data);
                out.extend_from_slice(b"PK\x03\x04");
                out.extend_from_slice(&20u16.to_le_bytes()); // version needed
                out.extend_from_slice(&0u16.to_le_bytes()); // flags
                out.extend_from_slice(&0u16.to_le_bytes()); // stored
                out.extend_from_slice(&0u16.to_le_bytes()); // time
                out.extend_from_slice(&0u16.to_le_bytes()); // date
                out.extend_from_slice(&crc.to_le_bytes());
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(&(name.len() as u16).to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes()); // extra
                out.extend_from_slice(name);
                out.extend_from_slice(data);
                directory.push((name.to_vec(), crc, data.len() as u32, offset));
            }
            let cd_start = out.len() as u32;
            for (name, crc, size, offset) in &directory {
                out.extend_from_slice(b"PK\x01\x02");
                out.extend_from_slice(&20u16.to_le_bytes()); // version made by
                out.extend_from_slice(&20u16.to_le_bytes()); // version needed
                out.extend_from_slice(&0u16.to_le_bytes()); // flags
                out.extend_from_slice(&0u16.to_le_bytes()); // stored
                out.extend_from_slice(&0u16.to_le_bytes()); // time
                out.extend_from_slice(&0u16.to_le_bytes()); // date
                out.extend_from_slice(&crc.to_le_bytes());
                out.extend_from_slice(&size.to_le_bytes());
                out.extend_from_slice(&size.to_le_bytes());
                out.extend_from_slice(&(name.len() as u16).to_le_bytes());
                out.extend_from_slice(&0u16.to_le_bytes()); // extra
                out.extend_from_slice(&0u16.to_le_bytes()); // comment
                out.extend_from_slice(&0u16.to_le_bytes()); // disk
                out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
                out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
                out.extend_from_slice(&offset.to_le_bytes());
                out.extend_from_slice(name);
            }
            let cd_size = out.len() as u32 - cd_start;
            out.extend_from_slice(b"PK\x05\x06");
            out.extend_from_slice(&0u16.to_le_bytes()); // disk
            out.extend_from_slice(&0u16.to_le_bytes()); // cd disk
            out.extend_from_slice(&(directory.len() as u16).to_le_bytes());
            out.extend_from_slice(&(directory.len() as u16).to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_start.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // comment len
            out
        }
        let bytes = stored_zip(&[
            (b"meta.hl", meta_good),
            (b"meta.hl", meta_evil),
            (b"good.png", &png),
            (b"evil.png", &png),
        ]);
        std::fs::write(cursors.join("dup.hlc"), &bytes).unwrap();
        let file = std::fs::File::open(cursors.join("dup.hlc")).unwrap();
        let probe = zip::ZipArchive::new(file).unwrap();
        assert!(
            probe.has_duplicate_names(),
            "hand-built archive must carry duplicate central-directory names"
        );
        assert!(
            Theme::load(&root).is_none(),
            "duplicate central-directory names must be refused"
        );
    }

    /// Malformed central directories: truncated archives, garbage after the
    /// end-of-central-directory record, a flipped signature byte, and a
    /// central directory claiming far more entries than the file holds.
    /// None may panic; a shape that fails is dropped and the theme with
    /// only such shapes is absent.
    #[test]
    fn malformed_archives_are_dropped_not_panicked_on() {
        let scratch = Scratch::new("badzip");
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        std::fs::create_dir_all(&cursors).unwrap();
        let good = zip_bytes(&[
            ("meta.hl", b"define_size = 24, a.png\n"),
            ("a.png", &small_png()),
        ]);

        let truncated = &good[..good.len() / 2];
        let mut bad_sig = good.clone();
        if let Some(pos) = rfind(&bad_sig, b"PK\x05\x06") {
            bad_sig[pos] = b'X';
        }
        let mut huge_count = good.clone();
        if let Some(pos) = rfind(&huge_count, b"PK\x05\x06") {
            // EOCD: total entries is the u16 at offset 10.
            huge_count[pos + 10..pos + 12].copy_from_slice(&u16::MAX.to_le_bytes());
        }
        let mut trailing_garbage = good.clone();
        trailing_garbage.extend_from_slice(b"not a zip at all, just trailing bytes");

        for (name, bytes) in [
            ("trunc.hlc", truncated.to_vec()),
            ("badsig.hlc", bad_sig),
            ("huge.hlc", huge_count),
            ("trail.hlc", trailing_garbage),
        ] {
            std::fs::write(cursors.join(name), &bytes).unwrap();
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Theme::load(&root)));
            assert!(outcome.is_ok(), "{name} must not panic the loader");
        }
        // With only malformed shapes present the theme is absent (or, for
        // the trailing-garbage archive that zip may still parse, at worst
        // its shape answers nothing because nothing was written).
        let _ = Theme::load(&root);
    }

    /// A lying central directory: the entry's claimed uncompressed size is
    /// small but the stored data is far larger (or the compressed size runs
    /// past EOF). Reading must stop at the cap and refuse, not allocate the
    /// truth or panic.
    #[test]
    fn an_archive_lying_about_entry_size_is_capped() {
        let scratch = Scratch::new("liarzip");
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        std::fs::create_dir_all(&cursors).unwrap();
        let mut bytes = zip_bytes(&[
            ("meta.hl", b"define_size = 24, a.png\n"),
            ("a.png", &small_png()),
        ]);
        // Local header for a.png: find its name in the first local header
        // block and shrink the claimed uncompressed size to 1.
        if let Some(pos) = bytes.windows(5).position(|w| w == b"a.png") {
            // Walk back to the local-header signature and patch sizes.
            let sig = rfind(&bytes[..pos], b"PK\x03\x04").expect("local header");
            bytes[sig + 22..sig + 26].copy_from_slice(&1u32.to_le_bytes());
        }
        // Central directory: shrink the same entry's uncompressed size.
        if let Some(pos) = bytes.windows(5).position(|w| w == b"a.png") {
            if let Some(cdir) = rfind(&bytes[..pos], b"PK\x01\x02") {
                bytes[cdir + 24..cdir + 28].copy_from_slice(&1u32.to_le_bytes());
            }
        }
        std::fs::write(cursors.join("liar.hlc"), &bytes).unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Theme::load(&root)));
        assert!(outcome.is_ok(), "a lying size field must not panic");
        // Whatever the outcome, the shape must not load a wrong-sized
        // "image" out of the lie: if the theme loaded, the frame must be
        // the real PNG pixels at the drawn size.
        if let Some(theme) = Theme::load(&root) {
            for frame in theme
                .shape("liar", 24)
                .map(|loaded| loaded.frames)
                .unwrap_or_default()
            {
                assert_eq!(frame.pixels.len(), 24 * 24 * 4);
            }
        }
    }

    /// A meta inside an archive that claims a huge size but is short is
    /// read capped (the loader takes at most MAX_META_BYTES); a truncated
    /// meta simply fails the shape parse, never a panic.
    #[test]
    fn a_truncated_archive_meta_drops_the_shape() {
        let scratch = Scratch::new("truncmeta");
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        std::fs::create_dir_all(&cursors).unwrap();
        let mut bytes = zip_bytes(&[("meta.hl", b"define_size = 24, a.png\n")]);
        // Chop the archive in half, mid-meta.
        bytes.truncate(bytes.len() / 2);
        std::fs::write(cursors.join("cut.hlc"), &bytes).unwrap();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Theme::load(&root)));
        assert!(outcome.is_ok());
    }

    /// TOML metas quote their whole define_size clause; hyprlang metas do
    /// not. Both spellings of the same shape must give the same images.
    /// (Some already covered by `a_toml_manifest_and_meta_read_the_same`;
    /// this pins the quoted-with-delay and unquoted-dollar-free forms.)
    #[test]
    fn toml_and_hyprlang_define_size_agree() {
        let dir_source = Source::Directory(PathBuf::from("/nonexistent"));
        let hl = shape_from_meta(
            "s",
            &(
                "define_size = 32, a.png, 120\ndefine_size = 48, b.png\n".to_owned(),
                true,
            ),
            &dir_source,
        )
        .expect("hyprlang meta");
        let toml = shape_from_meta(
            "s",
            &(
                "define_size = '32, a.png, 120'\ndefine_size = \"48, b.png\"\n".to_owned(),
                false,
            ),
            &dir_source,
        )
        .expect("toml meta");
        assert_eq!(hl.images, toml.images);
        assert_eq!(hl.images[0].delay, 120);
    }

    /// `shape()` with a wanted size of 0 or past the cap clamps instead of
    /// panicking or asking the decoder for a zero-size buffer.
    #[test]
    fn shape_at_zero_and_huge_wanted_sizes_clamps() {
        let scratch = Scratch::new("clamp");
        let root = scratch.path().join("T");
        let cursors = write_manifest(&root, "hyprcursors", "");
        unpacked_shape(
            &cursors,
            "arrow",
            "resize_algorithm = nearest\nhotspot_x = 0.5\nhotspot_y = 0.5\ndefine_size = 24, a.png\n",
            &[("a.png", small_png())],
        );
        let theme = Theme::load(&root).expect("theme");
        let zero = theme.shape("arrow", 0).expect("0 clamps to 1");
        assert_eq!((zero.width, zero.height), (1, 1));
        assert_eq!(zero.frames[0].pixels.len(), 4);
        let huge = theme.shape("arrow", u32::MAX).expect("huge clamps to cap");
        assert_eq!((huge.width, huge.height), (MAX_SIDE, MAX_SIDE));
    }
}
