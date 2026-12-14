// SPDX-License-Identifier: GPL-3.0-or-later
//
// Rounded corners, for an element that has no idea it has any.
//
// The shell draws a window's frame with a `border-radius`, and until this
// existed that radius was invisible: the client's surface is not part of the
// page, the compositor drew it as the rectangle it is, and a square corner
// over a rounded border is a border that was never there.
//
// The obvious way to round a corner is a shader — the fragment picks up an
// alpha from the distance to the corner and the edge comes out smooth. There is
// no such hook here: the DRM backend draws through the Vulkan renderer, which
// has no custom-shader path, and doing it for GLES alone would round the
// corners on the nested backend and leave the real screen square. So the corner
// is cut instead of shaded — the element is drawn as a run of horizontal bands,
// each inset by however much the circle is inset at that height, and the
// corner pixels are simply never painted.
//
// What that costs is antialiasing: the cut is a staircase and not a curve. It
// is a *short* staircase — the shell's border is drawn behind the client with
// the page's own antialiasing, so what steps is the boundary between the client
// and the border, not the outline of the window against the wallpaper — and it
// is one draw call per band rather than one element per band, which is what
// keeps the damage tracker seeing a single window rather than a dozen slivers
// of one.

use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, UnderlyingStorage};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::backend::renderer::Renderer;
use smithay::utils::user_data::UserDataMap;
use smithay::utils::{Buffer as BufferCoord, Physical, Rectangle, Scale, Transform};

/// The bands one rounded rectangle is drawn as, top to bottom.
///
/// Rows of equal inset are one band: a radius of 8 is 16 rows of corner and
/// five or six distinct insets, so merging them turns sixteen draw calls into
/// six. The middle — everything below the top corner and above the bottom one —
/// is a single band the full width of the rectangle.
///
/// Returns the whole rectangle as one band for a radius of zero or less, which
/// is what makes "no rounding" cost nothing but the wrapper.
pub fn bands(rect: Rectangle<i32, Physical>, radius: i32) -> Vec<Rectangle<i32, Physical>> {
    bands_by(rect, radius, inset)
}

/// The same shape, held strictly *inside* the curve.
///
/// [`bands`] rounds its staircase outward, so that what is drawn as a window
/// covers every pixel the circle touches — the right direction for a client,
/// whose edge pixels sit over the shell's border. It is exactly the wrong
/// direction for a piece of the shell's own buffer: the pixels just past the
/// page's antialiased arc are whatever is behind the frame there, which for a
/// floating window is the wallpaper, copied over the window underneath. A
/// shell piece is cut with these bands instead, and stops a hair short of the
/// arc rather than a hair past it.
pub fn bands_within(rect: Rectangle<i32, Physical>, radius: i32) -> Vec<Rectangle<i32, Physical>> {
    bands_by(rect, radius, inset_within)
}

/// Narrow a computed coordinate back to `i32`, holding at the edges of the
/// range rather than wrapping.
///
/// Every number that goes into a band is a shell- or client-controlled `i32`,
/// but their sums and differences are not, and the render loop must not abort
/// on the ones at the edge.
fn clamp_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn bands_by(
    rect: Rectangle<i32, Physical>,
    radius: i32,
    inset: fn(i32, i32) -> i32,
) -> Vec<Rectangle<i32, Physical>> {
    let radius = radius.min(rect.size.w / 2).min(rect.size.h / 2);
    if radius <= 0 || rect.is_empty() {
        return vec![rect];
    }

    // A corner that insets nothing is not a corner. `inset` rounds to whole
    // pixels, and for a radius of 1 the deepest it ever gets is 0.134 — so the
    // three bands below would be three full-width rectangles drawing exactly
    // what one does, at three times the draw calls.
    if (0..radius).all(|row| inset(radius, row) == 0) {
        return vec![rect];
    }

    // The rectangle is a client's viewport destination, which the shell can be
    // asked for at the far edge of `i32` on both axes. Every field is
    // representable and `loc + size` still is not, so the edges are laid out
    // in i64 and narrowed only at the end: a window too large to draw comes
    // back as a rectangle held at the edge of the coordinate space instead of
    // an arithmetic abort in the render loop.
    let left = i64::from(rect.loc.x);
    let top = i64::from(rect.loc.y);
    let width = i64::from(rect.size.w);
    let height = i64::from(rect.size.h);

    let mut bands: Vec<Rectangle<i32, Physical>> = Vec::new();
    let mut push = |y: i64, band_height: i64, inset: i64| {
        let band_width = width - inset * 2;
        if band_width > 0 && band_height > 0 {
            bands.push(Rectangle::new(
                (clamp_i32(left + inset), clamp_i32(y)).into(),
                (clamp_i32(band_width), clamp_i32(band_height)).into(),
            ));
        }
    };

    // The top corner, as runs of rows that share an inset.
    let mut run_start = 0i64;
    let mut run_inset = i64::from(inset(radius, 0));
    for row in 1..=radius {
        let row_at = i64::from(row);
        let this = if row == radius {
            -1
        } else {
            i64::from(inset(radius, row))
        };
        if this != run_inset {
            push(top + run_start, row_at - run_start, run_inset);
            run_start = row_at;
            run_inset = this;
        }
    }

    // The middle, full width.
    push(top + i64::from(radius), height - i64::from(radius) * 2, 0);

    // The bottom corner, the top one upside down.
    let bottom = top + height;
    let mut run_end = 0i64;
    let mut run_inset = i64::from(inset(radius, 0));
    for row in 1..=radius {
        let row_at = i64::from(row);
        let this = if row == radius {
            -1
        } else {
            i64::from(inset(radius, row))
        };
        if this != run_inset {
            push(bottom - row_at, row_at - run_end, run_inset);
            run_end = row_at;
            run_inset = this;
        }
    }

    bands
}

/// What a rounding of `radius` cuts *away* from `rect`: the four corner
/// wedges, and nothing else.
///
/// The complement of [`bands`] inside the same rectangle, derived from it
/// rather than computed again — the two have to agree to the pixel, because
/// one is what a client is drawn as and the other is what is drawn behind it.
///
/// This is what the shell's border curve occupies inside the hole it drew. It
/// matters that it is the wedge and not the whole corner square: the rest of
/// that square is the hole, which in the shell's buffer is the desktop's own
/// background, and drawing that over the window a floating one is lifted above
/// is four triangles of wallpaper punched through it.
pub fn cutaway(rect: Rectangle<i32, Physical>, radius: i32) -> Vec<Rectangle<i32, Physical>> {
    // The far edge is a sum of two fields, and the rectangle can be the one a
    // client asked for at the edge of `i32`; i64 for the same reason as
    // `bands_by`.
    let right_of = |r: Rectangle<i32, Physical>| i64::from(r.loc.x) + i64::from(r.size.w);
    let mut wedges = Vec::new();
    for band in bands(rect, radius) {
        // The rows of a band are inset by the same amount on both sides, so
        // what the rounding took is the strip left of the band and the strip
        // right of it. Derived from `bands` rather than computed again: the
        // two have to tile the rectangle exactly, and a pixel that belongs to
        // neither falls through to the shell's buffer — where, inside a
        // window's hole, the desktop's own background is what is waiting.
        let left = i64::from(band.loc.x) - i64::from(rect.loc.x);
        if left > 0 {
            wedges.push(Rectangle::new(
                (rect.loc.x, band.loc.y).into(),
                (clamp_i32(left), band.size.h).into(),
            ));
        }
        let right = right_of(rect) - right_of(band);
        if right > 0 {
            wedges.push(Rectangle::new(
                (clamp_i32(right_of(band)), band.loc.y).into(),
                (clamp_i32(right), band.size.h).into(),
            ));
        }
    }
    wedges
}

/// How far in from the edge the circle is at `row` rows from the top of the
/// corner.
///
/// Measured at the middle of the row, and rounded *down* — a step is only
/// taken where the circle has definitely passed it.
///
/// Which way this rounds decides two things at once, because the same numbers
/// cut the client and describe the wedge of the shell's border drawn behind it
/// ([`cutaway`]). Rounding to nearest puts the boundary on the curve, which
/// reads better on its own and means the outermost pixel of each wedge is one
/// the page antialiased — part border, part hole, and the hole in the shell's
/// buffer is the desktop's own background. Over a window a floating one is
/// lifted above, that is a few pixels of wallpaper in each corner: exactly
/// what a corner drawn "on" the curve costs when what is behind it is a
/// picture of the desktop.
///
/// Flooring puts the boundary a hair outside the curve, so every wedge pixel
/// is inside the border and the client covers the rest. The corner is a pixel
/// squarer than the page's own arc, and nothing shows through it.
fn inset(radius: i32, row: i32) -> i32 {
    let r = f64::from(radius);
    let dy = r - (f64::from(row) + 0.5);
    let chord = (r * r - dy * dy).max(0.0).sqrt();
    ((r - chord).floor() as i32).clamp(0, radius)
}

/// How far in from the edge the circle has *at least* reached, at `row` rows
/// from the top of the corner: [`inset`] rounded up instead of down.
fn inset_within(radius: i32, row: i32) -> i32 {
    let r = f64::from(radius);
    let dy = r - (f64::from(row) + 0.5);
    let chord = (r * r - dy * dy).max(0.0).sqrt();
    ((r - chord).ceil() as i32).clamp(0, radius)
}

/// Every part of `parts` that falls inside `shape`.
///
/// For holding one staircase to another: the corner wedges are cut against the
/// *client's* curve, and the piece of the shell they copy has an edge of its
/// own — the frame's outer arc, past which the buffer is not border but
/// whatever the page drew behind the frame. A wedge is small and a shape is a
/// few dozen bands, so this is a handful of rectangle intersections.
pub fn clip_to(
    parts: Vec<Rectangle<i32, Physical>>,
    shape: &[Rectangle<i32, Physical>],
) -> Vec<Rectangle<i32, Physical>> {
    let mut clipped = Vec::with_capacity(parts.len());
    for part in parts {
        for band in shape {
            if let Some(hit) = part.intersection(*band) {
                if !hit.is_empty() {
                    clipped.push(hit);
                }
            }
        }
    }
    clipped
}

/// An element with the corners of `rect` cut off it.
///
/// The rectangle is in the same space as the wrapped element's geometry, which
/// for a window is the box the shell drew for it rather than the surface: a
/// client with shadows draws outside its own window, and rounding the shadow
/// rounds nothing anyone can see. Everything outside the rectangle is dropped
/// along with the corners — a rounded window that keeps its square shadow is
/// the same square corner over the same border.
#[derive(Debug)]
pub struct RoundedRenderElement<E> {
    element: E,
    /// The wrapped element's own geometry, at the scale this was built with.
    ///
    /// Kept whole rather than narrowed to the rounded shape, because it is the
    /// rectangle the element's `src` covers: the renderer is handed the pair
    /// and stretches one onto the other, so a geometry that is not what `src`
    /// describes is a window drawn at the wrong magnification. What the corner
    /// takes away is expressed in the bands and nowhere else.
    geometry: Rectangle<i32, Physical>,
    /// Absolute, in the same space as `geometry`, and already clipped to it.
    ///
    /// Shared rather than owned: see [`shape`]. Every surface of every window
    /// is wrapped again on every output on every frame, and for a window that
    /// is not moving the answer is the same every time.
    bands: Shape,
    /// The largest rectangles wholly inside the rounded shape, for the opaque
    /// region. Three of them: the middle full-width band and the two
    /// corner bands inset by the radius.
    solid: Shape,
}

/// One of the two rectangle lists a rounded element is built from, shared
/// between every element built from the same inputs.
pub type Shape = std::rc::Rc<Vec<Rectangle<i32, Physical>>>;

thread_local! {
    /// The bands and the solid parts, by what they were computed from.
    ///
    /// Both lists depend on nothing but the rectangle, the radius and the
    /// element's geometry, and all three are constant for a window nobody is
    /// dragging — but `from_element` runs inside the render loop's `filter_map`
    /// once per surface per output per frame, so a still desktop was allocating
    /// two vectors per surface at the refresh rate for two answers it already
    /// had.
    ///
    /// Per thread and unsynchronised because rendering is: the compositor draws
    /// from one thread and the map never leaves it.
    ///
    /// Bounded by [`BoundedCache`], not by clearing whole: the key carries
    /// the absolute location, so a window being dragged mints a fresh key
    /// every frame and a whole-map clear at the limit threw away every
    /// still window's shape to make room for one frame of the drag — the
    /// thrash this bound exists to prevent. Eviction is by insertion age
    /// (oldest first, in batches), so a drag's keys age out while the
    /// shapes still on screen stay cached.
    static SHAPES: std::cell::RefCell<BoundedCache<ShapeKey, (Shape, Shape)>> =
        std::cell::RefCell::new(BoundedCache::new());
}

/// Everything the two lists are a function of, flattened into something
/// hashable — `Rectangle` is neither `Hash` nor `Ord`.
///
/// The rectangle, the radius, and the geometry the bands were clipped to.
type ShapeKey = [i32; 10];

/// How many shapes to keep. A desk with a window per column on four screens is
/// a few dozen live keys; past this the oldest batch is evicted rather than
/// the whole map, so a drag cannot flush the shapes still on screen.
const SHAPE_LIMIT: usize = 256;

/// Entries evicted at a time once the limit is passed: a batch, because
/// evicting one entry per insert is a queue operation on every miss, and
/// a batch is the whole of the cost a drag can impose — nothing, once
/// amortised over the batch.
const SHAPE_EVICT_BATCH: usize = 64;

/// A cache bounded by insertion age, oldest first.
///
/// Keys are the absolute geometry, so a moving window is a stream of
/// distinct keys that will never be asked for again. A plain
/// `HashMap` bounded by `clear()` keeps them all until the limit and
/// then keeps none — including the shapes of windows still on screen,
/// which the next frame recomputes. This keeps insertion order
/// alongside the map and evicts the oldest batch past the limit, which
/// is the drag's own keys: they were inserted last frame and nothing
/// still visible was inserted before the drag began.
struct BoundedCache<K: Eq + std::hash::Hash + Clone, V> {
    map: std::collections::HashMap<K, V>,
    order: std::collections::VecDeque<K>,
}

impl<K: Eq + std::hash::Hash + Clone, V> BoundedCache<K, V> {
    fn new() -> Self {
        Self {
            map: std::collections::HashMap::new(),
            order: std::collections::VecDeque::new(),
        }
    }

    fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key)
    }

    /// Insert, evicting the oldest batch first if the limit is reached.
    ///
    /// Re-inserting a key that is already present replaces its value
    /// without duplicating its place in the order, so a hit-then-store
    /// caller cannot grow the order past the map.
    #[allow(clippy::map_entry)]
    fn insert(&mut self, key: K, value: V) {
        if self.map.contains_key(&key) {
            self.map.insert(key, value);
            return;
        }
        if self.map.len() >= SHAPE_LIMIT {
            for _ in 0..SHAPE_EVICT_BATCH {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
    }
}

/// The bands and the solid parts for these inputs, computed once.
fn shape(
    rect: Rectangle<i32, Physical>,
    radius: i32,
    geometry: Rectangle<i32, Physical>,
    within: bool,
) -> (Shape, Shape) {
    let key: ShapeKey = [
        rect.loc.x,
        rect.loc.y,
        rect.size.w,
        rect.size.h,
        radius,
        geometry.loc.x,
        geometry.loc.y,
        geometry.size.w,
        geometry.size.h,
        i32::from(within),
    ];
    SHAPES.with(|shapes| {
        let mut shapes = shapes.borrow_mut();
        if let Some(found) = shapes.get(&key) {
            return found.clone();
        }

        // Cut from the rectangle and then clipped to the element, rather than
        // rounding whatever the two happen to share: a window scrolled half
        // off its output has a geometry that is not the box the shell drew,
        // and the corner belongs to the box.
        let cut: Vec<_> = if within {
            bands_within(rect, radius)
        } else {
            bands(rect, radius)
        }
        .into_iter()
        .filter_map(|band| band.intersection(geometry))
        .filter(|band| !band.is_empty())
        .collect();

        let radius = radius.min(rect.size.w / 2).min(rect.size.h / 2).max(0);
        // The same edge arithmetic as the bands: the far corner of a rectangle
        // at the edge of `i32` is a sum that leaves it.
        let bottom = i64::from(rect.loc.y) + i64::from(rect.size.h);
        let inset = i64::from(radius);
        let solid: Vec<_> = [
            Rectangle::new(
                (rect.loc.x, clamp_i32(i64::from(rect.loc.y) + inset)).into(),
                (rect.size.w, clamp_i32(i64::from(rect.size.h) - inset * 2)).into(),
            ),
            Rectangle::new(
                (clamp_i32(i64::from(rect.loc.x) + inset), rect.loc.y).into(),
                (clamp_i32(i64::from(rect.size.w) - inset * 2), radius).into(),
            ),
            Rectangle::new(
                (
                    clamp_i32(i64::from(rect.loc.x) + inset),
                    clamp_i32(bottom - inset),
                )
                    .into(),
                (clamp_i32(i64::from(rect.size.w) - inset * 2), radius).into(),
            ),
        ]
        .into_iter()
        .filter_map(|part| part.intersection(geometry))
        .filter(|part| !part.is_empty())
        .collect();

        let shape = (std::rc::Rc::new(cut), std::rc::Rc::new(solid));
        shapes.insert(key, shape.clone());
        shape
    })
}

thread_local! {
    /// The corner wedges of a border ring, by what they were computed from.
    /// See [`corner_wedges`]. Bounded like [`SHAPES`].
    static WEDGES: std::cell::RefCell<BoundedCache<ShapeKey, Shape>> =
        std::cell::RefCell::new(BoundedCache::new());
}

/// The wedges a border's curve cuts into its hole, held inside the frame's own
/// outer arc — computed once per distinct geometry.
///
/// The wedge is the part of the shell's buffer the border's curve occupies
/// inside the hole it drew, and not the corner square that holds it: the rest
/// of that square is the hole, which in the shell's buffer is the desktop's
/// own background, and drawing that over the window a floating one is lifted
/// above is four triangles of wallpaper punched through it — a client that
/// does not fill its hole to the pixel, which is every terminal, leaves room
/// for exactly that.
///
/// Held to the frame's own rounded shape ([`bands_within`]) because with a
/// radius much past the border's width the hole's square corner pokes
/// *outside* the rounded frame — where the buffer is not border but whatever
/// the page drew behind the frame, which over another window is the
/// wallpaper. That was three or four pixels of it at each corner.
///
/// Cached like [`shape`], for the same reason and on the same terms: this
/// runs per floating rounded window per output per frame, and a still desktop
/// was recomputing three rectangle lists and cloning the answer at the
/// refresh rate. The key *is* the invalidation — it holds every input the
/// wedges are a function of (the hole and its radius, the frame and its
/// radius), so a hit is the same answer by construction, and a window that
/// moved, resized, or was reconfigured by a border change misses and
/// recomputes. Stale entries are unreachable by the same argument and the
/// cache is bounded by insertion age like [`SHAPES`], so a drag cannot
/// flush the wedges still on screen.
pub fn corner_wedges(
    hole: Rectangle<i32, Physical>,
    hole_radius: i32,
    frame: Rectangle<i32, Physical>,
    frame_radius: i32,
) -> Shape {
    let key: ShapeKey = [
        hole.loc.x,
        hole.loc.y,
        hole.size.w,
        hole.size.h,
        hole_radius,
        frame.loc.x,
        frame.loc.y,
        frame.size.w,
        frame.size.h,
        frame_radius,
    ];
    WEDGES.with(|wedges| {
        let mut wedges = wedges.borrow_mut();
        if let Some(found) = wedges.get(&key) {
            return found.clone();
        }
        let computed = std::rc::Rc::new(clip_to(
            cutaway(hole, hole_radius),
            &bands_within(frame, frame_radius),
        ));
        wedges.insert(key, computed.clone());
        computed
    })
}

impl<E: Element> RoundedRenderElement<E> {
    /// Round `element` to `radius` inside `rect`.
    ///
    /// `None` when the element and the rectangle do not meet — the same answer
    /// `CropRenderElement` gives, and for the same reason: there is nothing to
    /// draw and the caller should not add an element for it.
    pub fn from_element(
        element: E,
        scale: impl Into<Scale<f64>>,
        rect: Rectangle<i32, Physical>,
        radius: i32,
    ) -> Option<Self> {
        Self::build(element, scale, rect, radius, false)
    }

    /// The same cut, held strictly inside the curve — for a piece of the
    /// shell's own buffer rather than a window. See [`bands_within`] for why
    /// the two round in opposite directions.
    pub fn from_element_within(
        element: E,
        scale: impl Into<Scale<f64>>,
        rect: Rectangle<i32, Physical>,
        radius: i32,
    ) -> Option<Self> {
        Self::build(element, scale, rect, radius, true)
    }

    fn build(
        element: E,
        scale: impl Into<Scale<f64>>,
        rect: Rectangle<i32, Physical>,
        radius: i32,
        within: bool,
    ) -> Option<Self> {
        let scale = scale.into();
        let geometry = element.geometry(scale);
        if geometry.is_empty() {
            return None;
        }

        let (bands, solid) = shape(rect, radius, geometry, within);
        if bands.is_empty() {
            return None;
        }

        Some(RoundedRenderElement {
            element,
            geometry,
            bands,
            solid,
        })
    }

    /// Draw `element`, but only the rectangles in `bands`.
    ///
    /// The other constructor is handed a shape and cuts corners out of it;
    /// this one is handed the pieces directly, for the caller that already
    /// knows exactly which slivers it wants — see [`cutaway`], which is the
    /// only one. Borrowed rather than taken: the pieces come from the shared
    /// [`corner_wedges`] cache and are only read here, and cloning them per
    /// frame per output is exactly the allocation that cache exists to avoid.
    ///
    /// Nothing is claimed as opaque. The pieces this is used for are the
    /// antialiased edge of the shell's own border, which is translucent at the
    /// curve; promising the renderer it is solid would let it skip drawing
    /// what is underneath.
    pub fn from_bands(
        element: E,
        scale: impl Into<Scale<f64>>,
        bands: &[Rectangle<i32, Physical>],
    ) -> Option<Self> {
        let geometry = element.geometry(scale.into());
        let bands: Vec<_> = bands
            .iter()
            .copied()
            .filter_map(|band| band.intersection(geometry))
            .filter(|band| !band.is_empty())
            .collect();
        if geometry.is_empty() || bands.is_empty() {
            return None;
        }
        Some(RoundedRenderElement {
            element,
            geometry,
            bands: std::rc::Rc::new(bands),
            solid: std::rc::Rc::new(Vec::new()),
        })
    }

    /// Whether this element still draws a plain rectangle.
    ///
    /// True for a radius that cut nothing — `bands` answers the whole
    /// rectangle for a radius of zero, and for one too small to inset a single
    /// pixel — and that is the case where everything a rounded element does is
    /// pass the wrapped one through.
    fn is_rectangular(&self) -> bool {
        matches!(self.bands.as_slice(), [only] if *only == self.geometry)
    }

    /// A rectangle of `self.geometry` moved into the `dst` the renderer handed
    /// us.
    ///
    /// The two are the same rectangle for an element drawn where it is, and
    /// differ when something outside has scaled it — the overview draws every
    /// window as a thumbnail, and it wraps this rather than the other way
    /// round, because the corner is a property of the window and not of how
    /// large it is being shown. Mapping through the ratio is what lets one set
    /// of bands serve both.
    fn to_dst(
        &self,
        part: Rectangle<i32, Physical>,
        dst: Rectangle<i32, Physical>,
    ) -> Rectangle<i32, Physical> {
        if dst == self.geometry {
            return part;
        }
        let sx = f64::from(dst.size.w) / f64::from(self.geometry.size.w.max(1));
        let sy = f64::from(dst.size.h) / f64::from(self.geometry.size.h.max(1));
        let left = (f64::from(part.loc.x) - f64::from(self.geometry.loc.x)) * sx;
        let top = (f64::from(part.loc.y) - f64::from(self.geometry.loc.y)) * sy;
        let right = left + f64::from(part.size.w) * sx;
        let bottom = top + f64::from(part.size.h) * sy;
        // Rounded as edges rather than as an origin and a size, so two bands
        // that touched before the scale still touch after it and no seam of
        // wallpaper opens up between them.
        let left = left.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i64;
        let top = top.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i64;
        let right = right
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i64;
        let bottom = bottom
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i64;
        Rectangle::new(
            (
                clamp_i32(i64::from(dst.loc.x) + left),
                clamp_i32(i64::from(dst.loc.y) + top),
            )
                .into(),
            (
                clamp_i32((right - left).max(0)),
                clamp_i32((bottom - top).max(0)),
            )
                .into(),
        )
    }
}

impl<E: Element> Element for RoundedRenderElement<E> {
    fn id(&self) -> &Id {
        self.element.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.element.current_commit()
    }

    fn src(&self) -> Rectangle<f64, BufferCoord> {
        self.element.src()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        // The element's own, corners included. See the note on the field: this
        // rectangle is one half of the pair the renderer stretches, and the
        // corner is not a change of shape but a set of pieces left unpainted.
        self.element.geometry(scale)
    }

    fn transform(&self) -> Transform {
        self.element.transform()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        // Unchanged: damage is relative to a geometry this element did not
        // narrow. A corner reported as damaged and then not painted is a
        // corner the tracker lets whatever is behind it repaint, which is
        // exactly what has to happen there.
        self.element.damage_since(scale, commit)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let origin = self.element.geometry(scale).loc;
        // Only what is both opaque in the element and inside the rounded
        // shape. Claiming a corner is opaque when it is never painted leaves
        // whatever is behind it culled and the corner full of the last frame.
        self.element
            .opaque_regions(scale)
            .into_iter()
            .flat_map(|rect| {
                self.solid.iter().filter_map(move |solid| {
                    let mut solid = *solid;
                    solid.loc.x = solid.loc.x.saturating_sub(origin.x);
                    solid.loc.y = solid.loc.y.saturating_sub(origin.y);
                    rect.intersection(solid)
                })
            })
            .filter(|rect| !rect.is_empty())
            .collect()
    }

    fn alpha(&self) -> f32 {
        self.element.alpha()
    }

    fn kind(&self) -> Kind {
        self.element.kind()
    }

    fn is_framebuffer_effect(&self) -> bool {
        self.element.is_framebuffer_effect()
    }
}

impl<R: Renderer, E: RenderElement<R>> RenderElement<R> for RoundedRenderElement<E> {
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        // The pieces go in a scratch list reused across draws, and it is
        // *taken out* of its slot while the wrapped element draws: `draw` is
        // a call into foreign code, and a rounded element drawing another one
        // during it would borrow the same scratch again — a `BorrowMutError`
        // panic on the render thread. The allocation goes back afterwards,
        // so the steady state is no allocation per band per frame at all.
        PIECES.with(|slot| {
            let mut pieces = std::mem::take(&mut *slot.borrow_mut());
            pieces.clear();
            self.pieces_into(&mut pieces, src, dst, damage, opaque_regions);
            let drawn: Result<(), R::Error> = (|| {
                for piece in &pieces {
                    self.element.draw(
                        frame,
                        piece.src,
                        piece.dst,
                        piece.damage.as_slice(),
                        piece.opaque.as_slice(),
                        cache,
                    )?;
                }
                Ok(())
            })();
            *slot.borrow_mut() = pieces;
            drawn
        })
    }

    /// The buffer behind this element — but only when this element is not
    /// actually rounding anything.
    ///
    /// This is what a compositor asks before putting an element on a hardware
    /// plane, and a plane draws a rectangle: the scanout hardware takes a
    /// buffer, a source rectangle and a destination rectangle, and there is
    /// nowhere in that to say "with the corners taken off". An element that
    /// offers its buffer here is one the DRM backend may hand straight to the
    /// display controller, and the band-splitting in `draw` — which is the
    /// whole of the rounding — never runs.
    ///
    /// That is why a rounded window came out square on a real screen and round
    /// everywhere else: on the headless and winit backends every element is
    /// composited, so the corners were always cut, and on DRM a window that
    /// was a candidate for a plane was scanned out whole. It is also why a
    /// second window on the workspace "fixed" it — two overlapping windows are
    /// a worse fit for the planes, so both got composited and both got their
    /// corners.
    ///
    /// Declining costs a rounded window its direct scanout. That is not a
    /// choice this can make differently: a window with round corners is not a
    /// rectangle, and the one case where scanout matters most — a fullscreen
    /// window — is drawn square anyway, so it still takes the plane.
    fn underlying_storage(&self, renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        if !self.is_rectangular() {
            return None;
        }
        self.element.underlying_storage(renderer)
    }

    /// The capture a framebuffer effect asks for, forwarded whole — and it has
    /// to stay whole.
    ///
    /// This is not another way of drawing this element. Only an element that
    /// reports itself a framebuffer effect is ever asked (see
    /// `is_framebuffer_effect`, which is forwarded too), and in this tree that
    /// is the blur behind a client's surface (`background_effect.rs`). The
    /// call blits the frame *under* the element into the effect's own
    /// offscreen target; the effect then draws its blur out of that target in
    /// `draw`, once, over the bands above — each band sampling the part of the
    /// capture underneath itself (`background_effect::captured_source`).
    ///
    /// So what the capture has to be is a rectangle that *contains* every
    /// band, and the tracker offers exactly one rectangle per element per
    /// frame: it calls `capture_framebuffer` with the element's `src()` and
    /// `geometry(scale)` and then `draw` once, the split living inside that
    /// draw. Capturing band by band would not split anything: an effect keeps
    /// a single captured rectangle and a single texture, so each band's
    /// capture would overwrite the previous one, and every band but the last
    /// would then find its rectangle outside the capture and draw no blur at
    /// all.
    fn capture_framebuffer(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        cache: &UserDataMap,
    ) -> Result<(), R::Error> {
        self.element.capture_framebuffer(frame, src, dst, cache)
    }
}

/// How many damage or opaque rectangles a band piece holds without the heap.
/// The inputs to a draw are almost always one damage rect and none opaque.
const PIECE_RECTS: usize = 4;

/// A few rectangles inline, more on the heap — and never both at once.
///
/// `draw` splits into one piece per band, and what a band carries is almost
/// always the one damage rectangle the draw was handed and no opaque ones: a
/// `Vec` per list was two heap allocations per band per rounded element per
/// frame, on the GPU-submission path. The inline slots hold the common band
/// without touching the allocator; past them the contents spill to a heap
/// `Vec` *wholesale*, so the rectangles stay contiguous and hand out the
/// plain slice `RenderElement::draw` takes.
#[derive(Debug)]
pub struct InlineRects<const N: usize> {
    inline: [Rectangle<i32, Physical>; N],
    len: usize,
    spilled: Vec<Rectangle<i32, Physical>>,
}

impl<const N: usize> Default for InlineRects<N> {
    fn default() -> Self {
        Self {
            inline: std::array::from_fn(|_| Rectangle::default()),
            len: 0,
            spilled: Vec::new(),
        }
    }
}

impl<const N: usize> InlineRects<N> {
    fn push(&mut self, rect: Rectangle<i32, Physical>) {
        if !self.spilled.is_empty() {
            self.spilled.push(rect);
        } else if self.len < N {
            self.inline[self.len] = rect;
            self.len += 1;
        } else {
            // Spilled whole rather than in part: one list, one slice.
            self.spilled = self.inline[..self.len].to_vec();
            self.spilled.push(rect);
        }
    }

    pub fn as_slice(&self) -> &[Rectangle<i32, Physical>] {
        if self.spilled.is_empty() {
            &self.inline[..self.len]
        } else {
            &self.spilled
        }
    }

    fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

impl<const N: usize> std::iter::FromIterator<Rectangle<i32, Physical>> for InlineRects<N> {
    fn from_iter<T: IntoIterator<Item = Rectangle<i32, Physical>>>(iter: T) -> Self {
        let mut rects = Self::default();
        for rect in iter {
            rects.push(rect);
        }
        rects
    }
}

impl<const N: usize> PartialEq for InlineRects<N> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

/// By contents, so a piece is asserted against the plain `Vec` of rectangles
/// it stands for.
impl<const N: usize> PartialEq<Vec<Rectangle<i32, Physical>>> for InlineRects<N> {
    fn eq(&self, other: &Vec<Rectangle<i32, Physical>>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

/// One band as the renderer is asked to draw it.
///
/// A band is handed to the wrapped element as though it were the whole of a
/// smaller element — its own piece of the source, its own destination, and
/// damage and opaque regions relative to it — because that is the only shape
/// `draw` takes.
#[derive(Debug, PartialEq)]
pub struct Piece {
    pub src: Rectangle<f64, BufferCoord>,
    pub dst: Rectangle<i32, Physical>,
    pub damage: InlineRects<PIECE_RECTS>,
    pub opaque: InlineRects<PIECE_RECTS>,
}

thread_local! {
    /// The pieces one draw is split into, reused across draws. See
    /// [`RoundedRenderElement::draw`] for why it is taken out of this slot
    /// rather than borrowed while the wrapped element draws.
    static PIECES: std::cell::RefCell<Vec<Piece>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

impl<E: Element> RoundedRenderElement<E> {
    /// Split a draw into one piece per band.
    ///
    /// Separate from `draw` so it can be tested without a renderer: the
    /// arithmetic is the whole of what can go wrong here, and getting it wrong
    /// shows up as a window drawn at the wrong magnification or a seam of
    /// wallpaper across it — neither of which a type checks. `draw` fills a
    /// reusable scratch list through [`Self::pieces_into`] instead, so this
    /// allocating answer is the tests' alone.
    ///
    /// A band with nothing damaged in it is left out: drawing it would repaint
    /// pixels nobody said had changed.
    #[cfg(test)]
    pub fn pieces(
        &self,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Vec<Piece> {
        let mut pieces = Vec::with_capacity(self.bands.len());
        self.pieces_into(&mut pieces, src, dst, damage, opaque_regions);
        pieces
    }

    /// The same split into a caller's list, cleared first — the allocating
    /// answer above is this with a fresh `Vec`, and `draw` fills a reusable
    /// scratch list through here instead.
    fn pieces_into(
        &self,
        pieces: &mut Vec<Piece>,
        src: Rectangle<f64, BufferCoord>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) {
        pieces.clear();
        if dst.is_empty() {
            return;
        }
        let transform = self.element.transform();
        // Damage and opaque regions arrive relative to `dst`; the bands are
        // absolute. One of the two has to move, and moving the two lists once
        // is cheaper than moving every band back.
        let relative_to = |rects: &[Rectangle<i32, Physical>], band: Rectangle<i32, Physical>| {
            rects
                .iter()
                .filter_map(|rect| {
                    let mut rect = *rect;
                    rect.loc.x = rect.loc.x.saturating_add(dst.loc.x);
                    rect.loc.y = rect.loc.y.saturating_add(dst.loc.y);
                    rect.intersection(band).map(|mut hit| {
                        hit.loc.x = hit.loc.x.saturating_sub(band.loc.x);
                        hit.loc.y = hit.loc.y.saturating_sub(band.loc.y);
                        hit
                    })
                })
                .collect::<InlineRects<PIECE_RECTS>>()
        };

        for band in self.bands.iter() {
            let Some(band) = self.to_dst(*band, dst).intersection(dst) else {
                continue;
            };
            if band.is_empty() {
                continue;
            }
            let damage = relative_to(damage, band);
            if damage.is_empty() {
                continue;
            }
            pieces.push(Piece {
                src: sub_src(src, dst, transform, band),
                dst: band,
                damage,
                opaque: relative_to(opaque_regions, band),
            });
        }
    }
}

/// The part of `src` that lands in `part`, where `src` as a whole lands in
/// `dst`.
///
/// The same arithmetic `CropRenderElement` does when it is built, done here
/// per band instead: the source rectangle is in buffer coordinates and the
/// destination in physical ones, and the transform between them is the
/// client's own — a rotated buffer maps its top edge somewhere other than the
/// top.
fn sub_src(
    src: Rectangle<f64, BufferCoord>,
    dst: Rectangle<i32, Physical>,
    transform: Transform,
    part: Rectangle<i32, Physical>,
) -> Rectangle<f64, BufferCoord> {
    let mut relative = part;
    relative.loc -= dst.loc;

    let transformed_dst = transform.invert().transform_size(dst.size);
    let safe_dst = smithay::utils::Size::<f64, Physical>::from((
        f64::from(transformed_dst.w.max(1)),
        f64::from(transformed_dst.h.max(1)),
    ));
    let physical_to_buffer = src.size / safe_dst;
    let mut sub = relative.to_f64().to_logical(1.0).to_buffer(
        physical_to_buffer,
        transform,
        &safe_dst.to_logical(1.0),
    );
    sub.loc += src.loc;
    sub
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// Enough of an element to be wrapped: a rectangle on screen and the piece
    /// of a buffer that fills it. Nothing here draws, and `pieces` is the part
    /// that has to be right whatever does.
    #[derive(Debug)]
    struct Fake {
        id: Id,
        geometry: Rectangle<i32, Physical>,
        opaque: Vec<Rectangle<i32, Physical>>,
    }

    impl Fake {
        fn new(geometry: Rectangle<i32, Physical>) -> Self {
            Self {
                id: Id::new(),
                geometry,
                opaque: vec![Rectangle::from_size(geometry.size)],
            }
        }
    }

    impl Element for Fake {
        fn id(&self) -> &Id {
            &self.id
        }
        fn current_commit(&self) -> CommitCounter {
            CommitCounter::default()
        }
        fn src(&self) -> Rectangle<f64, BufferCoord> {
            Rectangle::from_size(
                (
                    f64::from(self.geometry.size.w),
                    f64::from(self.geometry.size.h),
                )
                    .into(),
            )
        }
        fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
            self.geometry
        }
        fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
            self.opaque.iter().copied().collect()
        }
    }

    /// The same fake, but drawn at an output scale: its geometry is its
    /// logical size times the scale.
    ///
    /// That is the only way a scale above 1 reaches the rounding.
    /// `from_element` is handed the rectangle in physical pixels and asks the
    /// element for its geometry at the same scale, so the two only agree for
    /// an element that honours it — `Fake` deliberately does not.
    #[derive(Debug)]
    struct ScaledFake {
        id: Id,
        logical: Rectangle<i32, Physical>,
    }

    impl ScaledFake {
        fn new(logical: Rectangle<i32, Physical>) -> Self {
            Self {
                id: Id::new(),
                logical,
            }
        }
    }

    impl Element for ScaledFake {
        fn id(&self) -> &Id {
            &self.id
        }
        fn current_commit(&self) -> CommitCounter {
            CommitCounter::default()
        }
        fn src(&self) -> Rectangle<f64, BufferCoord> {
            Rectangle::from_size(
                (
                    f64::from(self.logical.size.w),
                    f64::from(self.logical.size.h),
                )
                    .into(),
            )
        }
        fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
            Rectangle::new(
                self.logical.loc,
                (
                    (f64::from(self.logical.size.w) * scale.x).round() as i32,
                    (f64::from(self.logical.size.h) * scale.y).round() as i32,
                )
                    .into(),
            )
        }
        fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
            std::iter::once(Rectangle::from_size(self.geometry(scale).size)).collect()
        }
    }

    /// A rounded element must not offer its buffer for direct scanout, and a
    /// square one must.
    ///
    /// This is the whole of the bug where a window came out square on a real
    /// screen and round everywhere else: a plane draws a rectangle, so a
    /// compositor that puts a rounded window on one gets the buffer as it is
    /// and none of the band splitting below. Headless and nested composite
    /// everything, which is why nothing here ever saw it.
    #[test]
    fn only_a_square_element_may_be_scanned_out() {
        let geometry = rect(0, 0, 200, 100);

        let square = RoundedRenderElement::from_element(Fake::new(geometry), 1.0, geometry, 0)
            .expect("a square element");
        assert!(square.is_rectangular(), "a radius of zero cuts nothing");

        let round = RoundedRenderElement::from_element(Fake::new(geometry), 1.0, geometry, 12)
            .expect("a rounded element");
        assert!(!round.is_rectangular(), "a corner is not a rectangle");

        // A radius too small to inset a pixel is square in fact, whatever it
        // says, and there is nothing to be gained by refusing the plane.
        let hair = RoundedRenderElement::from_element(Fake::new(geometry), 1.0, geometry, 1)
            .expect("an element rounded by nothing");
        assert!(hair.is_rectangular());

        // Cut to something smaller than the element is not a rectangle either:
        // a plane would draw the part that was meant to be dropped.
        let cropped =
            RoundedRenderElement::from_element(Fake::new(geometry), 1.0, rect(10, 10, 100, 50), 0)
                .expect("an element with its edges cut off");
        assert!(!cropped.is_rectangular());

        // And the wedges are never a rectangle.
        let wedges =
            RoundedRenderElement::from_bands(Fake::new(geometry), 1.0, &cutaway(geometry, 12))
                .expect("the corners of a border");
        assert!(!wedges.is_rectangular());
    }

    /// Every pixel of the cutaway is outside the circle the corner is drawn
    /// to — never on it, never inside it. Which is the same statement as: the
    /// client covers every pixel the circle touches.
    ///
    /// This is the three or four pixels of wallpaper in the corner of a
    /// window. What is drawn there comes out of the shell's buffer, where
    /// inside the curve is the hole and the hole is the desktop's own
    /// background; a staircase step that lands one pixel inside the curve is
    /// that background, drawn over whatever the window is lifted above.
    #[test]
    fn the_cutaway_never_crosses_the_curve() {
        for radius in [4, 8, 12, 16, 24, 40] {
            let rect = Rectangle::<i32, Physical>::new((0, 0).into(), (200, 120).into());
            for wedge in cutaway(rect, radius) {
                for y in wedge.loc.y..wedge.loc.y + wedge.size.h {
                    for x in wedge.loc.x..wedge.loc.x + wedge.size.w {
                        // Which corner this pixel belongs to, as a distance
                        // from that corner's centre of curvature.
                        let cx = if x < radius {
                            radius
                        } else {
                            rect.size.w - radius
                        };
                        let cy = if y < radius {
                            radius
                        } else {
                            rect.size.h - radius
                        };
                        let dx = f64::from(x) + 0.5 - f64::from(cx);
                        let dy = f64::from(y) + 0.5 - f64::from(cy);
                        assert!(
                            dx * dx + dy * dy >= f64::from(radius) * f64::from(radius),
                            "radius {radius}: ({x},{y}) is inside the curve"
                        );
                    }
                }
            }
        }
    }

    /// The inward staircase never crosses its curve outward: every pixel of
    /// [`bands_within`] is inside the circle.
    ///
    /// This is the shell-piece rule, and it is the [`cutaway`] rule mirrored.
    /// A window's bands round outward so the client covers the page's
    /// antialiased arc; a piece of the shell's own buffer must stop short of
    /// the arc instead, because past it the buffer is whatever the page drew
    /// behind the frame — over another window, the wallpaper.
    #[test]
    fn the_within_bands_never_cross_the_curve() {
        for radius in [4, 8, 12, 20, 40] {
            let rect = Rectangle::<i32, Physical>::new((0, 0).into(), (200, 120).into());
            for band in bands_within(rect, radius) {
                for y in [band.loc.y, band.loc.y + band.size.h - 1] {
                    for x in [band.loc.x, band.loc.x + band.size.w - 1] {
                        let cx = if x < radius {
                            radius
                        } else {
                            rect.size.w - radius
                        };
                        let cy = if y < radius {
                            radius
                        } else {
                            rect.size.h - radius
                        };
                        let dx = f64::from(x) + 0.5 - f64::from(cx);
                        let dy = f64::from(y) + 0.5 - f64::from(cy);
                        // Only corner pixels are constrained; the middle of an
                        // edge is outside both corner circles by construction.
                        let corner_row = y < radius || y >= rect.size.h - radius;
                        let corner_col = x < radius || x >= rect.size.w - radius;
                        if corner_row && corner_col {
                            assert!(
                                dx * dx + dy * dy <= f64::from(radius) * f64::from(radius),
                                "radius {radius}: ({x},{y}) is outside the curve"
                            );
                        }
                    }
                }
            }
        }
    }

    /// A corner wedge held to the frame's own rounded shape never paints past
    /// the frame's outer arc.
    ///
    /// With a radius much larger than the border's width, the hole's square
    /// corner pokes outside the rounded frame entirely — and the shell's
    /// buffer there is not border but whatever the page drew behind the
    /// frame. This is the three or four pixels of wallpaper at each corner of
    /// a floating window, the third time they were reported.
    #[test]
    fn a_clipped_wedge_stays_inside_the_frame() {
        let (radius, width) = (20, 4);
        let frame = Rectangle::<i32, Physical>::new((0, 0).into(), (300, 200).into());
        let hole = Rectangle::<i32, Physical>::new(
            (width, width).into(),
            (300 - 2 * width, 200 - 2 * width).into(),
        );
        let wedges = clip_to(cutaway(hole, radius - width), &bands_within(frame, radius));
        assert!(!wedges.is_empty(), "the ring's corner still gets drawn");
        for wedge in wedges {
            for y in wedge.loc.y..wedge.loc.y + wedge.size.h {
                for x in wedge.loc.x..wedge.loc.x + wedge.size.w {
                    let cx = if x < radius {
                        radius
                    } else {
                        frame.size.w - radius
                    };
                    let cy = if y < radius {
                        radius
                    } else {
                        frame.size.h - radius
                    };
                    let corner = (y < radius || y >= frame.size.h - radius)
                        && (x < radius || x >= frame.size.w - radius);
                    if corner {
                        let dx = f64::from(x) + 0.5 - f64::from(cx);
                        let dy = f64::from(y) + 0.5 - f64::from(cy);
                        assert!(
                            dx * dx + dy * dy <= f64::from(radius) * f64::from(radius),
                            "({x},{y}) is outside the frame's arc"
                        );
                    }
                }
            }
        }
    }

    /// What the rounding cuts away is exactly what it does not keep: every
    /// wedge is inside the rectangle, none of them overlaps a band, and
    /// together the two cover the whole of it.
    ///
    /// That is the property the bug turned on. The corners used to be drawn as
    /// whole squares, which is the wedge *plus* the part of the hole the
    /// client covers — and where the client fell short of its hole, as every
    /// terminal does by a few pixels of cell rounding, what showed through was
    /// the desktop's own background over the window underneath.
    #[test]
    fn the_cutaway_is_everything_the_rounding_does_not_keep() {
        let rect = Rectangle::<i32, Physical>::new((100, 100).into(), (60, 40).into());
        let radius = 10;
        let kept = bands(rect, radius);
        let cut = cutaway(rect, radius);
        assert!(!cut.is_empty());

        let area = |rects: &[Rectangle<i32, Physical>]| -> i32 {
            rects.iter().map(|r| r.size.w * r.size.h).sum()
        };
        assert_eq!(
            area(&kept) + area(&cut),
            rect.size.w * rect.size.h,
            "the two halves tile the rectangle exactly: a pixel belonging to \
             neither falls through to the desktop behind the window"
        );
        for wedge in &cut {
            assert_eq!(wedge.intersection(rect), Some(*wedge), "inside the rect");
            for band in &kept {
                assert!(
                    wedge.intersection(*band).is_none_or(|hit| hit.is_empty()),
                    "{wedge:?} overlaps {band:?}"
                );
            }
        }
    }

    /// Which corner of the box a cut-away wedge belongs to.
    ///
    /// Every wedge is one band's strip on one side of one corner group, so it
    /// is wholly inside exactly one of the four corner squares.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Corner {
        TopLeft,
        TopRight,
        BottomLeft,
        BottomRight,
    }

    /// The corner `wedge` was cut from, judged by which side of the rectangle
    /// its centre lies on.
    ///
    /// By the centre rather than by an edge: a wedge's outer edge is the
    /// rectangle's and says nothing about which end of the row it is at.
    fn corner_of(wedge: Rectangle<i32, Physical>, rect: Rectangle<i32, Physical>) -> Corner {
        let centre_x = 2 * i64::from(wedge.loc.x) + i64::from(wedge.size.w);
        let centre_y = 2 * i64::from(wedge.loc.y) + i64::from(wedge.size.h);
        let middle_x = 2 * i64::from(rect.loc.x) + i64::from(rect.size.w);
        let middle_y = 2 * i64::from(rect.loc.y) + i64::from(rect.size.h);
        match (centre_x < middle_x, centre_y < middle_y) {
            (true, true) => Corner::TopLeft,
            (false, true) => Corner::TopRight,
            (true, false) => Corner::BottomLeft,
            (false, false) => Corner::BottomRight,
        }
    }

    /// The square of `radius` by `radius` that holds one corner.
    fn corner_square(
        corner: Corner,
        rect: Rectangle<i32, Physical>,
        radius: i32,
    ) -> Rectangle<i32, Physical> {
        let x = match corner {
            Corner::TopLeft | Corner::BottomLeft => rect.loc.x,
            Corner::TopRight | Corner::BottomRight => rect.loc.x + rect.size.w - radius,
        };
        let y = match corner {
            Corner::TopLeft | Corner::TopRight => rect.loc.y,
            Corner::BottomLeft | Corner::BottomRight => rect.loc.y + rect.size.h - radius,
        };
        Rectangle::new((x, y).into(), (radius, radius).into())
    }

    /// Each corner's mask cuts its own corner and no other.
    ///
    /// The wedges are the part of the rectangle the rounding removes, and they
    /// have to come out as four disjoint groups — one per corner, each wholly
    /// inside that corner's square — with the same area in all four, because
    /// all four corners are drawn with the same radius. A wedge that landed in
    /// the neighbouring corner would be a bite out of an edge the page draws
    /// straight, and one that leaked into the middle would be a notch in the
    /// client.
    #[test]
    fn each_corner_mask_excludes_exactly_its_own_corner() {
        let rect = rect(20, 30, 120, 80);
        let radius = 12;
        let cut = cutaway(rect, radius);
        assert!(!cut.is_empty(), "a radius of 12 cuts something");

        let corners = [
            Corner::TopLeft,
            Corner::TopRight,
            Corner::BottomLeft,
            Corner::BottomRight,
        ];
        let mut areas = [0i64; 4];
        for wedge in &cut {
            let corner = corner_of(*wedge, rect);
            let index = corners
                .iter()
                .position(|known| *known == corner)
                .expect("every wedge is one of the four");
            let square = corner_square(corner, rect, radius);
            assert_eq!(
                wedge.intersection(square),
                Some(*wedge),
                "{wedge:?} is not wholly inside {corner:?}"
            );
            areas[index] += i64::from(wedge.size.w) * i64::from(wedge.size.h);
        }

        for (corner, area) in corners.iter().zip(areas) {
            assert!(area > 0, "{corner:?} cuts nothing");
        }
        assert!(
            areas.windows(2).all(|pair| pair[0] == pair[1]),
            "the four corners take the same number of pixels: {areas:?}"
        );

        // The pixel in the rectangle's own corner is cut, every one of the
        // four; the middle of it never is.
        let covers = |x: i32, y: i32| {
            cut.iter().any(|wedge| {
                x >= wedge.loc.x
                    && x < wedge.loc.x + wedge.size.w
                    && y >= wedge.loc.y
                    && y < wedge.loc.y + wedge.size.h
            })
        };
        assert!(covers(rect.loc.x, rect.loc.y));
        assert!(covers(rect.loc.x + rect.size.w - 1, rect.loc.y));
        assert!(covers(rect.loc.x, rect.loc.y + rect.size.h - 1));
        assert!(covers(
            rect.loc.x + rect.size.w - 1,
            rect.loc.y + rect.size.h - 1
        ));
        assert!(!covers(
            rect.loc.x + rect.size.w / 2,
            rect.loc.y + rect.size.h / 2
        ));
    }

    /// The wedges sit in the corners and nowhere else: nothing is cut from the
    /// middle of an edge, which would be a bite out of the border.
    #[test]
    fn the_cutaway_is_only_corners() {
        let rect = Rectangle::<i32, Physical>::new((0, 0).into(), (60, 40).into());
        let radius = 8;
        for wedge in cutaway(rect, radius) {
            let top = wedge.loc.y < radius;
            let bottom = wedge.loc.y + wedge.size.h > rect.size.h - radius;
            let left = wedge.loc.x < radius;
            let right = wedge.loc.x + wedge.size.w > rect.size.w - radius;
            assert!(top || bottom, "{wedge:?} is not in a corner row");
            assert!(left || right, "{wedge:?} is not in a corner column");
        }
    }

    /// A square window cuts nothing away, so there is nothing to draw behind
    /// it — and asking costs no rectangles at all.
    #[test]
    fn a_square_window_has_no_cutaway() {
        let rect = Rectangle::<i32, Physical>::new((0, 0).into(), (60, 40).into());
        assert!(cutaway(rect, 0).is_empty());
        assert!(cutaway(rect, -4).is_empty());
        assert!(cutaway(Rectangle::default(), 10).is_empty());
    }

    /// A radius larger than the window is clamped to half of it, exactly as
    /// the bands are — the two are the same shape read from opposite sides.
    #[test]
    fn a_cutaway_larger_than_the_window_is_clamped() {
        let rect = Rectangle::<i32, Physical>::new((0, 0).into(), (40, 24).into());
        let cut = cutaway(rect, 400);
        let kept = bands(rect, 400);
        let area = |rects: &[Rectangle<i32, Physical>]| -> i32 {
            rects.iter().map(|r| r.size.w * r.size.h).sum()
        };
        assert_eq!(area(&cut) + area(&kept), rect.size.w * rect.size.h);
        for wedge in cut {
            assert!(wedge.size.w <= rect.size.w / 2, "{wedge:?}");
            assert!(wedge.size.h <= rect.size.h / 2, "{wedge:?}");
        }
    }

    fn rounded(geometry: Rectangle<i32, Physical>, radius: i32) -> RoundedRenderElement<Fake> {
        RoundedRenderElement::from_element(Fake::new(geometry), 1.0, geometry, radius)
            .expect("the element is its own rectangle")
    }

    /// The pieces of a whole-element draw put the buffer back together: each
    /// band takes the part of the source that lies under it, at the same
    /// magnification, and no two overlap.
    #[test]
    fn every_piece_samples_the_part_of_the_buffer_under_it() {
        let geometry = rect(40, 30, 120, 90);
        let element = rounded(geometry, 8);
        let damage = [Rectangle::from_size(geometry.size)];
        let pieces = element.pieces(element.element.src(), geometry, &damage, &[]);

        assert!(pieces.len() > 1, "a rounded element is drawn in pieces");
        for piece in &pieces {
            // The buffer is the same size as the element here, so the piece of
            // one is the piece of the other — offset by where the element is.
            assert_eq!(piece.src.loc.x, f64::from(piece.dst.loc.x - geometry.loc.x));
            assert_eq!(piece.src.loc.y, f64::from(piece.dst.loc.y - geometry.loc.y));
            assert_eq!(piece.src.size.w, f64::from(piece.dst.size.w));
            assert_eq!(piece.src.size.h, f64::from(piece.dst.size.h));
            // Damage covered everything, so each band is damaged in full.
            assert_eq!(
                piece.damage,
                vec![Rectangle::from_size(piece.dst.size)],
                "a band is damaged over the whole of itself"
            );
        }
    }

    /// The rectangle the tracker captures is one that contains every band, and
    /// the bands are a proper part of it — which is why the capture cannot be
    /// issued per band.
    ///
    /// Smithay asks a framebuffer effect for its capture once per element per
    /// frame, with `src()` and `geometry(scale)` (`DamageTracker::render_output`
    /// in `backend/renderer/damage/mod.rs`), and only then calls `draw`, where
    /// this element splits into the bands. An effect keeps a single captured
    /// rectangle and a single texture, so capturing per band would keep only
    /// the last one and the later draws would find their bands outside it and
    /// paint no blur at all. The one capture is the whole element, and every
    /// band falls inside it.
    #[test]
    fn the_capture_the_tracker_asks_for_contains_every_band() {
        let geometry = rect(40, 30, 120, 90);
        for radius in [0, 1, 2, 4, 8, 12, 16] {
            let element = rounded(geometry, radius);

            // Exactly what `capture_framebuffer` is handed, and then `draw`.
            let captured = element.geometry(1.0.into());
            assert_eq!(captured, geometry);

            let damage = [Rectangle::from_size(geometry.size)];
            let pieces = element.pieces(element.element.src(), captured, &damage, &[]);
            assert_eq!(
                pieces.len(),
                element.bands.len(),
                "radius {radius}: every band of a fully damaged window is a piece"
            );
            for (band, piece) in element.bands.iter().zip(&pieces) {
                assert_eq!(piece.dst, *band);
                assert_eq!(
                    band.intersection(captured),
                    Some(*band),
                    "radius {radius}: {band:?} falls outside the one capture"
                );
            }

            // Past a radius that insets a single pixel the bands are smaller
            // than the rectangle: a capture of the bands is not even the same
            // rectangle as the one the tracker hands over, and one capture
            // per band has nowhere to go.
            if radius >= 4 {
                let bands: i64 = element
                    .bands
                    .iter()
                    .map(|band| i64::from(band.size.w) * i64::from(band.size.h))
                    .sum();
                let whole = i64::from(geometry.size.w) * i64::from(geometry.size.h);
                assert!(
                    bands < whole,
                    "radius {radius}: the bands cover the whole rectangle, so nothing is cut"
                );
            }
        }
    }

    /// Under a thumbnail the destination is not the geometry, and the bands
    /// have to follow it without leaving a seam: the bottom of one piece is
    /// the top of the next.
    #[test]
    fn a_scaled_draw_leaves_no_seam_between_the_bands() {
        let geometry = rect(0, 0, 100, 100);
        let element = rounded(geometry, 10);
        let dst = rect(500, 200, 50, 50);
        let damage = [Rectangle::from_size(dst.size)];
        let pieces = element.pieces(element.element.src(), dst, &damage, &[]);

        let mut rows: Vec<_> = pieces.iter().map(|p| (p.dst.loc.y, p.dst.size.h)).collect();
        rows.sort();
        assert_eq!(rows.first().map(|r| r.0), Some(dst.loc.y));
        for pair in rows.windows(2) {
            assert_eq!(pair[0].0 + pair[0].1, pair[1].0, "the bands meet: {rows:?}");
        }
        let (last_y, last_h) = *rows.last().expect("there are bands");
        assert_eq!(last_y + last_h, dst.loc.y + dst.size.h);
        for piece in &pieces {
            assert!(piece.dst.size.w <= dst.size.w);
            assert!(piece.dst.loc.x >= dst.loc.x);
        }
    }

    /// The magnifier draws every element on the output at up to
    /// [`crate::magnify::ZOOM_CEILING`] times its own size, so its destination
    /// is much *larger* than the geometry — the opposite direction to the
    /// thumbnail above, which is the only other scaled draw in this file.
    ///
    /// Growing is where the two failures that no type checks show up: a band
    /// that rounds away on the way up is a stripe of wallpaper across a
    /// magnified window, and a piece that samples the wrong part of the buffer
    /// is a window drawn at the wrong magnification. At 0.5x both can hide —
    /// every band is a row and a row is half a pixel — so this pins the pieces
    /// of a magnified draw: every band survives, the pieces tile the
    /// destination's rows exactly once, each samples the part of the buffer
    /// under it at the magnification it is drawn at, and the corner is still
    /// cut (the top piece narrower than the middle by the radius, magnified
    /// with everything else).
    #[test]
    fn a_magnified_draw_tiles_the_destination_at_the_zoom_ceiling() {
        for (geometry, radius) in [
            (rect(0, 0, 100, 100), 10),
            // A full-HD window at the ceiling, which is the largest
            // destination the magnifier asks of a real surface.
            (rect(0, 0, 1920, 1080), 12),
        ] {
            let element = rounded(geometry, radius);
            let src = element.element.src();
            for zoom in [2.0, 7.5, crate::magnify::ZOOM_CEILING] {
                let dst = Rectangle::new(
                    (500, 200).into(),
                    (
                        (f64::from(geometry.size.w) * zoom).round() as i32,
                        (f64::from(geometry.size.h) * zoom).round() as i32,
                    )
                        .into(),
                );
                assert!(
                    dst.size.w > geometry.size.w && dst.size.h > geometry.size.h,
                    "{zoom}x: the magnifier draws it larger than it is"
                );

                let damage = [Rectangle::from_size(dst.size)];
                let pieces = element.pieces(src, dst, &damage, &[]);
                assert_eq!(
                    pieces.len(),
                    element.bands.len(),
                    "{zoom}x: every band of a fully damaged magnified window is drawn"
                );

                // The pieces tile the destination's rows: once each, with no
                // gap, from its top edge to its bottom one.
                let mut rows: Vec<_> = pieces.iter().map(|p| (p.dst.loc.y, p.dst.size.h)).collect();
                rows.sort();
                assert_eq!(
                    rows.first().map(|r| r.0),
                    Some(dst.loc.y),
                    "{zoom}x: the first band starts at the destination's top: {rows:?}"
                );
                for pair in rows.windows(2) {
                    assert_eq!(
                        pair[0].0 + pair[0].1,
                        pair[1].0,
                        "{zoom}x: the bands meet: {rows:?}"
                    );
                }
                let (last_y, last_h) = *rows.last().expect("there are bands");
                assert_eq!(
                    last_y + last_h,
                    dst.loc.y + dst.size.h,
                    "{zoom}x: the bands reach the destination's bottom: {rows:?}"
                );

                // The buffer is the geometry's size while the destination is
                // `zoom` times larger, so a piece of the destination takes a
                // piece of the buffer `1/zoom` as big.
                for piece in &pieces {
                    assert!(
                        piece.dst.size.w > 0 && piece.dst.size.h > 0,
                        "{zoom}x: {piece:?}"
                    );
                    assert_eq!(
                        piece.dst.intersection(dst),
                        Some(piece.dst),
                        "{zoom}x: {piece:?} left the destination"
                    );
                    assert!(
                        (piece.src.size.w - f64::from(piece.dst.size.w) / zoom).abs() < 1e-6
                            && (piece.src.size.h - f64::from(piece.dst.size.h) / zoom).abs() < 1e-6,
                        "{zoom}x: {piece:?} samples the wrong part of the buffer"
                    );
                }

                // The corner survived the magnification, and by the radius the
                // shell asked for: the top piece is the middle's width less the
                // radius on both sides, both scaled.
                let middle = pieces
                    .iter()
                    .find(|p| p.dst.size.w == dst.size.w)
                    .expect("the middle of a rounded window is full width");
                let top = pieces
                    .iter()
                    .find(|p| p.dst.loc.y == dst.loc.y)
                    .expect("the corner is the top of the destination");
                let inset = (f64::from(inset(radius, 0)) * zoom).round() as i32;
                assert!(inset > 0, "{zoom}x: the top row of the corner is inset");
                assert_eq!(
                    top.dst.loc.x - middle.dst.loc.x,
                    inset,
                    "{zoom}x: the corner is cut by the magnified radius"
                );
                assert_eq!(
                    middle.dst.size.w - top.dst.size.w,
                    inset * 2,
                    "{zoom}x: and by the same amount on both sides"
                );
            }
        }
    }

    /// The magnified draw the test above does not cover: the destination is
    /// *relocated* by the magnifier's pushback (negative, i.e. part of the
    /// element is off the top-left of the output) and only *part* of it is
    /// damaged, in relative-to-`dst` coordinates as the tracker hands them
    /// over.
    ///
    /// A relocated destination is where `to_dst`'s edge arithmetic earns
    /// its keep: the bands are absolute, the destination is absolute, and
    /// the damage is relative — three frames that have to agree to the
    /// pixel or a band is drawn twice, dropped, or shifted by the offset.
    /// And partial damage is where a band that shares no row with the
    /// damage must be left out entirely rather than drawn whole, which
    /// the full-damage test above cannot see.
    #[test]
    fn a_magnified_relocated_partial_damage_tiles_exactly() {
        let geometry = rect(0, 0, 100, 100);
        let radius = 10;
        let element = rounded(geometry, radius);
        let src = element.element.src();

        // Zoom 2.5 about the output corner, pushed back by (-137, -42):
        // the destination starts off-screen at the top-left, as a
        // magnified window near the region's start does.
        let zoom = 2.5;
        let dst = Rectangle::new(
            (-137, -42).into(),
            (
                (f64::from(geometry.size.w) * zoom).round() as i32,
                (f64::from(geometry.size.h) * zoom).round() as i32,
            )
                .into(),
        );
        assert_eq!(dst.size, (250, 250).into());

        // Partial damage, relative to `dst` as the tracker supplies it:
        // a horizontal strip across the middle, and a strip only over
        // the top corner.
        for damage in [
            Rectangle::new((0, 30).into(), (250, 60).into()),
            Rectangle::new((0, 0).into(), (250, 25).into()),
            Rectangle::new((50, 200).into(), (100, 50).into()),
        ] {
            let pieces = element.pieces(src, dst, &[damage], &[]);
            assert!(!pieces.is_empty(), "damage {damage:?} drew nothing");

            // Every piece lies inside the destination, and its damage is
            // the piece clipped to the (absolute) damage rectangle,
            // rebased onto the piece.
            let absolute = Rectangle::new(
                (damage.loc.x + dst.loc.x, damage.loc.y + dst.loc.y).into(),
                damage.size,
            );
            for piece in &pieces {
                assert_eq!(
                    piece.dst.intersection(dst),
                    Some(piece.dst),
                    "damage {damage:?}: {piece:?} left the destination"
                );
                let mut want_damage = piece
                    .dst
                    .intersection(absolute)
                    .expect("a drawn piece overlaps the damage");
                want_damage.loc.x -= piece.dst.loc.x;
                want_damage.loc.y -= piece.dst.loc.y;
                assert_eq!(
                    piece.damage.as_slice(),
                    [want_damage],
                    "damage {damage:?}: {piece:?} carries the wrong damage"
                );
                // And the piece samples the buffer at 1/zoom of its size,
                // relocated with it: the source origin has not moved.
                assert!(
                    (piece.src.size.w - f64::from(piece.dst.size.w) / zoom).abs() < 1e-6
                        && (piece.src.size.h - f64::from(piece.dst.size.h) / zoom).abs() < 1e-6,
                    "damage {damage:?}: {piece:?} samples the wrong part of the buffer"
                );
            }

            // The pieces cover the damaged region's rows exactly once:
            // sorted by y, the bands the damage touches meet with no gap
            // and no overlap. A piece is the whole band — `pieces_into`
            // leaves undamaged rows of a band to the draw's damage
            // clipping — so the covered rows are the bands' intersection
            // with the damage, not the bands themselves.
            let mut rows: Vec<_> = pieces
                .iter()
                .filter_map(|p| p.dst.intersection(absolute))
                .map(|hit| (hit.loc.y, hit.size.h))
                .collect();
            rows.sort();
            for pair in rows.windows(2) {
                assert_eq!(
                    pair[0].0 + pair[0].1,
                    pair[1].0,
                    "damage {damage:?}: bands do not meet: {rows:?}"
                );
            }
            assert!(
                rows.first().map(|r| r.0) >= Some(absolute.loc.y)
                    && rows
                        .last()
                        .map(|r| r.0 + r.1)
                        .is_none_or(|bottom| bottom <= absolute.loc.y + absolute.size.h),
                "damage {damage:?}: pieces escaped the damage: {rows:?} vs {absolute:?}"
            );

            // No band the damage does not touch is drawn.
            for piece in &pieces {
                assert!(
                    piece.dst.intersection(absolute).is_some(),
                    "damage {damage:?}: {piece:?} was drawn outside the damage"
                );
            }
        }

        // The middle strip damages only the full-width band: one piece,
        // full width. The piece is the whole band, so its top is the
        // band's own — the damage clips it at draw time, and the piece's
        // carried damage is the strip rebased onto the band. A wrong
        // relocation shift breaks this first: the strip would land on a
        // corner band and draw the corner instead.
        let strip = Rectangle::new((0, 30).into(), (250, 60).into());
        let pieces = element.pieces(src, dst, &[strip], &[]);
        assert_eq!(pieces.len(), 1, "the middle strip: {pieces:?}");
        assert_eq!(
            pieces[0].dst.loc.x, dst.loc.x,
            "full width, at the destination"
        );
        assert_eq!(pieces[0].dst.size.w, dst.size.w);
        assert_eq!(
            pieces[0].dst.loc.y + pieces[0].damage.as_slice()[0].loc.y,
            dst.loc.y + strip.loc.y,
            "the strip lands where the damage says, relocation included"
        );
        assert_eq!(
            pieces[0].damage.as_slice()[0].size,
            strip.size,
            "and the whole strip is carried by the one band it touches"
        );
    }

    /// A scale above 1 must not leave a degenerate mask.
    ///
    /// The rectangle a window is rounded inside is in physical pixels — at 2x
    /// it is twice the logical size — while the radius the shell sends is in
    /// physical pixels too. A rounding done before the scale, or against the
    /// logical size, would come back one pixel wide or with no corner at all;
    /// so this pins that every band is a real rectangle inside the box, that
    /// the pieces tile the destination's rows exactly, and that the hostile
    /// radius still clamps to something rather than inverting.
    #[test]
    fn an_output_scale_above_one_still_rounds() {
        let logical = rect(0, 0, 80, 50);
        for scale in [1.25f64, 1.5, 2.0, 3.0] {
            let physical = ScaledFake::new(logical).geometry(scale.into());
            assert!(
                physical.size.w > logical.size.w && physical.size.h > logical.size.h,
                "scale {scale} is a larger physical box"
            );
            let element =
                RoundedRenderElement::from_element(ScaledFake::new(logical), scale, physical, 12)
                    .expect("a rounded window on a scaled output");

            assert!(
                !element.is_rectangular(),
                "scale {scale}: a radius of 12 still cuts corners"
            );
            assert!(
                element.bands.len() > 1,
                "scale {scale}: a corner is still a staircase"
            );
            for band in element.bands.iter() {
                assert!(
                    band.size.w > 0 && band.size.h > 0,
                    "scale {scale}: {band:?}"
                );
                assert_eq!(
                    band.intersection(physical),
                    Some(*band),
                    "scale {scale}: {band:?} left the box"
                );
            }
            for solid in element.solid.iter() {
                assert!(
                    solid.size.w > 0 && solid.size.h > 0,
                    "scale {scale}: {solid:?}"
                );
            }

            // Every band is damaged in full, so every band is a piece, and the
            // pieces cover the destination's rows exactly once.
            let damage = [Rectangle::from_size(physical.size)];
            let pieces = element.pieces(element.element.src(), physical, &damage, &[]);
            assert_eq!(
                pieces.len(),
                element.bands.len(),
                "scale {scale}: every band of a fully damaged window is drawn"
            );
            let rows: i32 = pieces.iter().map(|piece| piece.dst.size.h).sum();
            assert_eq!(
                rows, physical.size.h,
                "scale {scale}: the pieces tile the destination"
            );
            for piece in &pieces {
                assert!(
                    piece.dst.size.w > 0 && piece.dst.size.h > 0,
                    "scale {scale}: {piece:?}"
                );
            }
        }

        // The hostile radius at 2x: half of the short side is a circle, and it
        // is still drawn as whole pixels rather than as nothing.
        let physical = ScaledFake::new(logical).geometry(2.0.into());
        let hostile =
            RoundedRenderElement::from_element(ScaledFake::new(logical), 2.0, physical, 400)
                .expect("a window rounded past its own size");
        assert!(!hostile.bands.is_empty());
        for band in hostile.bands.iter() {
            assert!(band.size.w > 0 && band.size.h > 0, "{band:?}");
            assert_eq!(band.intersection(physical), Some(*band), "{band:?}");
        }
    }

    /// A band nothing has damaged is not drawn at all — the point of the
    /// tracker is that an unchanged corner costs nothing.
    #[test]
    fn an_undamaged_band_is_not_drawn() {
        let geometry = rect(0, 0, 100, 100);
        let element = rounded(geometry, 10);
        // One row in the middle of the element, relative to it.
        let damage = [rect(0, 50, 100, 1)];
        let pieces = element.pieces(element.element.src(), geometry, &damage, &[]);
        assert_eq!(pieces.len(), 1, "only the band holding the damage");
        assert_eq!(
            pieces[0].damage,
            vec![rect(0, 50 - pieces[0].dst.loc.y, 100, 1)]
        );
    }

    /// A band's rectangles live inside the piece itself until there are too
    /// many of them, and then they spill to one heap list — contiguous either
    /// way, because the contiguous slice is what the wrapped element's `draw`
    /// takes. The inline case is the common one: a draw is handed one damage
    /// rectangle and no opaque ones.
    #[test]
    fn piece_rects_stay_inline_until_they_cannot() {
        let mut rects = InlineRects::<2>::default();
        assert!(rects.is_empty());
        rects.push(rect(0, 0, 1, 1));
        rects.push(rect(1, 0, 1, 1));
        assert_eq!(
            rects.as_slice(),
            [rect(0, 0, 1, 1), rect(1, 0, 1, 1)].as_slice()
        );
        rects.push(rect(2, 0, 1, 1));
        assert_eq!(
            rects.as_slice(),
            [rect(0, 0, 1, 1), rect(1, 0, 1, 1), rect(2, 0, 1, 1)].as_slice(),
            "past the inline slots the whole list spills to the heap, contiguous"
        );
        assert_eq!(
            rects,
            vec![rect(0, 0, 1, 1), rect(1, 0, 1, 1), rect(2, 0, 1, 1)]
        );
    }

    /// The corners are never claimed as opaque. Whatever is behind them has to
    /// be drawn, and the tracker culls anything it is told is covered.
    #[test]
    fn the_corners_are_not_opaque() {
        let geometry = rect(0, 0, 100, 100);
        let element = rounded(geometry, 10);
        let opaque = element.opaque_regions(1.0.into());
        assert!(!opaque.is_empty(), "the middle of a window is still opaque");
        for region in opaque.iter() {
            // No opaque region reaches the very corner of the element.
            assert!(
                region.loc.x >= 10 || region.loc.y >= 10,
                "an opaque region covers the top-left corner: {region:?}"
            );
        }
    }

    /// The whole rectangle, once, and no arithmetic: square corners are the
    /// old behaviour and have to cost nothing.
    ///
    /// Nothing at all, at any size or position: the very same rectangle back,
    /// field for field, from both directions round the corner and with nothing
    /// to cut away. A zero radius is not a shape that happens to be empty —
    /// it is the absence of a shape.
    #[test]
    fn no_radius_is_one_band() {
        assert_eq!(bands(rect(0, 0, 100, 50), 0), vec![rect(0, 0, 100, 50)]);
        for boxed in [rect(0, 0, 100, 50), rect(-30, 17, 7, 3), rect(0, 0, 1, 1)] {
            assert_eq!(bands(boxed, 0), vec![boxed]);
            assert_eq!(bands_within(boxed, 0), vec![boxed]);
            assert!(cutaway(boxed, 0).is_empty());
            // A negative radius is the same statement, not a wrap-around.
            assert_eq!(bands(boxed, -12), vec![boxed]);
            assert_eq!(bands_within(boxed, -12), vec![boxed]);
            assert!(cutaway(boxed, -12).is_empty());
        }
    }

    /// A radius too small to inset anything is no radius at all. `inset` works
    /// in whole pixels and never reaches one for a radius of 1, so the three
    /// bands it used to produce were three full-width rectangles drawing what
    /// one draws.
    #[test]
    fn a_radius_that_cuts_nothing_is_one_band() {
        assert_eq!(inset(1, 0), 0);
        assert_eq!(bands(rect(0, 0, 100, 50), 1), vec![rect(0, 0, 100, 50)]);
    }

    /// The same inputs give the same lists, and the lists are shared rather
    /// than built again — which is the whole point of the cache, since this
    /// runs per surface per output per frame.
    #[test]
    fn the_same_shape_is_computed_once() {
        let geometry = rect(11, 22, 130, 70);
        let first = rounded(geometry, 8);
        let second = rounded(geometry, 8);
        assert!(std::rc::Rc::ptr_eq(&first.bands, &second.bands));
        assert!(std::rc::Rc::ptr_eq(&first.solid, &second.solid));
        // A different radius is a different shape, not a stale hit.
        let third = rounded(geometry, 12);
        assert_ne!(*third.bands, *first.bands);
    }

    /// The corner wedges are cached on the same terms, and the cached answer
    /// is the same list the direct computation gives.
    ///
    /// The wedges run per floating rounded window per output per frame; a
    /// still desktop was recomputing the cutaway, the frame's own bands and
    /// the clip between them — three lists — and cloning the result at the
    /// refresh rate. And because the key holds every input, a window that
    /// moved is a different key and never a stale hit.
    #[test]
    fn the_corner_wedges_are_computed_once() {
        let (hole, frame) = (rect(4, 4, 292, 192), rect(0, 0, 300, 200));
        let first = corner_wedges(hole, 16, frame, 20);
        let second = corner_wedges(hole, 16, frame, 20);
        assert!(std::rc::Rc::ptr_eq(&first, &second), "shared, not rebuilt");
        assert_eq!(
            *first,
            clip_to(cutaway(hole, 16), &bands_within(frame, 20)),
            "the cache holds exactly the direct answer"
        );
        let moved = corner_wedges(rect(5, 4, 292, 192), 16, frame, 20);
        assert_ne!(*moved, *first, "a moved window is a different key");
    }

    /// Every row of the rectangle is covered exactly once, whatever the
    /// radius: a row drawn twice is a translucent window drawn twice, and a
    /// row missed is a stripe of wallpaper through the middle of a client.
    #[test]
    fn the_bands_tile_the_rectangle() {
        for radius in 1..=16 {
            let bands = bands(rect(10, 20, 120, 80), radius);
            for row in 20..100 {
                let covering: Vec<_> = bands
                    .iter()
                    .filter(|b| b.loc.y <= row && row < b.loc.y + b.size.h)
                    .collect();
                assert_eq!(
                    covering.len(),
                    1,
                    "radius {radius}, row {row} covered {} times",
                    covering.len()
                );
            }
        }
    }

    /// The corner is cut, and cut symmetrically: the first row of an 8px
    /// radius is inset by most of it, the row at the radius by none.
    #[test]
    fn the_corner_narrows_toward_the_edge() {
        let bands = bands(rect(0, 0, 100, 100), 8);
        let width_at = |row: i32| {
            bands
                .iter()
                .find(|b| b.loc.y <= row && row < b.loc.y + b.size.h)
                .map(|b| (b.loc.x, b.size.w))
                .expect("every row is covered")
        };
        let (first_x, first_w) = width_at(0);
        let (mid_x, mid_w) = width_at(50);
        assert!(first_w < mid_w, "the top row is narrower than the middle");
        assert_eq!(first_x + first_w, 100 - first_x, "inset on both sides");
        assert_eq!((mid_x, mid_w), (0, 100), "the middle is the full width");
        // Top and bottom are mirror images.
        assert_eq!(width_at(99), (first_x, first_w));
        assert!(width_at(1).1 >= first_w);
    }

    /// A radius larger than the rectangle is clamped rather than turning the
    /// window inside out. The shell can be told any number; half the shorter
    /// side is a circle and there is nothing past it.
    #[test]
    fn a_radius_larger_than_the_box_is_clamped() {
        let clamped = bands(rect(0, 0, 20, 10), 400);
        assert!(!clamped.is_empty());
        for band in &clamped {
            assert!(band.size.w > 0 && band.size.h > 0);
            assert!(band.loc.x >= 0 && band.loc.x + band.size.w <= 20);
            assert!(band.loc.y >= 0 && band.loc.y + band.size.h <= 10);
        }

        // Clamped, and clamped to *that* radius and no other: a thin window
        // asked for 400 has to round exactly like one asked for half its own
        // short side, and like one asked for the largest `i32` there is. If
        // the clamp were missing, half of these would come back with negative
        // widths — a window turned inside out rather than a corner.
        for (w, h) in [(20, 10), (10, 20), (40, 40), (200, 3)] {
            let boxed = rect(7, 11, w, h);
            let limit = (w / 2).min(h / 2);
            assert_eq!(
                bands(boxed, 400),
                bands(boxed, limit),
                "{w}x{h}: the radius clamps to half the short side"
            );
            assert_eq!(
                bands(boxed, i32::MAX),
                bands(boxed, limit),
                "{w}x{h}: and so does the largest radius there is"
            );
            assert_eq!(
                cutaway(boxed, 400),
                cutaway(boxed, limit),
                "{w}x{h}: the cutaway is the same clamped shape"
            );
        }
    }

    /// A client can ask for a viewport destination at the far edge of `i32` on
    /// both axes through `wp_viewport.destination`. Every field is
    /// representable, `loc + size` is not, and the bands used to add it in
    /// i32 — an abort in the render loop on a message a client chose. The
    /// shape is held at the edge instead, and every band stays inside the
    /// rectangle it was cut from.
    #[test]
    fn bands_of_a_rectangle_at_the_edge_of_the_range_do_not_overflow() {
        let rect = rect(1, 1, i32::MAX, i32::MAX);
        let full = i64::from(rect.loc.x) + i64::from(rect.size.w);
        for bands in [bands(rect, 6), bands_within(rect, 6), cutaway(rect, 6)] {
            assert!(!bands.is_empty());
            for band in &bands {
                assert!(band.size.w >= 0 && band.size.h >= 0, "{band:?}");
                let left = i64::from(band.loc.x);
                let top = i64::from(band.loc.y);
                assert!(left >= i64::from(rect.loc.x), "{band:?} left the box");
                assert!(top >= i64::from(rect.loc.y), "{band:?} left the box");
                assert!(
                    left + i64::from(band.size.w) <= full,
                    "{band:?} left the box"
                );
                assert!(
                    top + i64::from(band.size.h) <= i64::from(rect.loc.y) + i64::from(rect.size.h),
                    "{band:?} left the box"
                );
            }
        }
    }

    #[test]
    fn bands_and_cutaway_partition_every_row_without_overlap() {
        let geometry = rect(10, 20, 100, 60);
        for radius in [0, 1, 4, 8, 16, 40] {
            let kept = bands(geometry, radius);
            let cut = cutaway(geometry, radius);
            for row in 20..80 {
                let kept_row: Vec<_> = kept
                    .iter()
                    .filter(|b| b.loc.y <= row && row < b.loc.y + b.size.h)
                    .collect();
                assert_eq!(kept_row.len(), 1);
                let b = kept_row[0];
                let cut_row: Vec<_> = cut
                    .iter()
                    .filter(|w| w.loc.y <= row && row < w.loc.y + w.size.h)
                    .collect();
                let total_w: i32 = b.size.w + cut_row.iter().map(|w| w.size.w).sum::<i32>();
                assert_eq!(
                    total_w, geometry.size.w,
                    "radius {radius}, row {row}: kept+cutaway must equal full width"
                );
                for w in &cut_row {
                    assert!(
                        w.loc.x + w.size.w <= b.loc.x || w.loc.x >= b.loc.x + b.size.w,
                        "radius {radius}, row {row}: cutaway {w:?} overlaps band {b:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn bands_within_is_never_wider_than_bands() {
        let geometry = rect(0, 0, 120, 80);
        for radius in [2, 6, 12, 24] {
            let outer = bands(geometry, radius);
            let inner = bands_within(geometry, radius);
            for row in 0..80 {
                let outer_b = outer
                    .iter()
                    .find(|b| b.loc.y <= row && row < b.loc.y + b.size.h)
                    .unwrap();
                let inner_b = inner
                    .iter()
                    .find(|b| b.loc.y <= row && row < b.loc.y + b.size.h)
                    .unwrap();
                assert!(
                    inner_b.size.w <= outer_b.size.w,
                    "radius {radius}, row {row}: bands_within ({}) exceeded bands ({})",
                    inner_b.size.w,
                    outer_b.size.w
                );
            }
        }
    }

    #[test]
    fn degenerate_dst_and_extreme_coords_stay_finite_and_in_bounds() {
        let geometry = rect(0, 0, 100, 80);
        let fake = Fake::new(geometry);
        let rounded = RoundedRenderElement::from_element(fake, 1.5, geometry, 12).expect("rounded");
        let full_src = Rectangle::<f64, BufferCoord>::from_size((100.0, 80.0).into());

        // Degenerate zero-sized dst must yield 0 pieces without panic/NaN.
        let zero_pieces = rounded.pieces(
            full_src,
            rect(0, 0, 0, 0),
            &[rect(0, 0, 100, 80)],
            &[rect(0, 0, 100, 80)],
        );
        assert!(zero_pieces.is_empty());

        // `sub_src` with degenerate dst stays finite.
        let sub = sub_src(
            full_src,
            rect(0, 0, 0, 0),
            Transform::Normal,
            rect(0, 0, 10, 10),
        );
        assert!(sub.loc.x.is_finite() && sub.loc.y.is_finite());
        assert!(sub.size.w.is_finite() && sub.size.h.is_finite());

        // Extreme dst location never wraps or panics in pieces_into / opaque_regions.
        let extreme_dst = rect(i32::MAX - 20, i32::MIN + 20, 50, 40);
        let pieces = rounded.pieces(
            full_src,
            extreme_dst,
            &[rect(0, 0, 50, 40)],
            &[rect(0, 0, 50, 40)],
        );
        for piece in pieces {
            assert!(piece.src.loc.x.is_finite() && piece.src.size.w.is_finite());
            assert!(piece.dst.size.w > 0 && piece.dst.size.h > 0);
        }
        let _ = rounded.opaque_regions(Scale::from(1.5));
    }
}
