// SPDX-License-Identifier: GPL-3.0-or-later
//
// The `vcgt` tag of an ICC profile: the calibration ramp a profiler stored
// for the video card to load.
//
// Hyprland's `render:icc_vcgt_enabled`, and the one part of ICC support that
// is a table rather than a colour transform. A monitor profile made by a
// colorimeter carries both — a description of how the display responds, and
// the ramp that linearises it — and the ramp is what a compositor can apply
// without a colour-management engine.
//
// The tag is private to Apple (ColorSync 2.5) and every implementation reads
// it slightly differently, which is why the table offset below is tried both
// ways. `xcalib` is the reference that settled it.

mod binary;
mod lut;
mod vcgt;

pub use vcgt::vcgt;

use binary::{be_i32, be_u16, be_u32, header_ok, lookup_tag, TagLookup};
use lut::{parse_a2b_tag, parse_b2a_tag, InvertedLutPipeline, LutPipeline};

// ---------------------------------------------------------------------------
// The display transform
// ---------------------------------------------------------------------------

/// Samples per transfer curve. The curve tags are either a table or a formula
/// and both end up here, so one interpolation serves every profile.
pub(super) const CURVE_SAMPLES: usize = 1024;

/// The side of the cube the renderer samples. Three points over the 8-bit
/// value is about the point where a straight line between two neighbours stops
/// being visible, and 33³ floats is 143 KiB — small enough to upload once per
/// profile and keep.
pub const LUT_SIZE: usize = 33;

/// A 3×3 matrix, row-major.
pub(super) type Mat3 = [[f64; 3]; 3];

/// sRGB's primaries against D65, the space the shell and most clients draw in.
const SRGB_TO_XYZ_D65: Mat3 = [
    [0.412_456_4, 0.357_576_1, 0.180_437_5],
    [0.212_672_9, 0.715_152_2, 0.072_175_0],
    [0.019_333_9, 0.119_192_0, 0.950_304_1],
];

/// The ICC's PCS is D50, so sRGB has to be adapted before it meets a profile's
/// matrix. Bradford is the adaptation the specification names.
const BRADFORD_D65_TO_D50: Mat3 = [
    [1.047_882, 0.022_919, -0.050_201],
    [0.029_587, 0.990_479, -0.017_059],
    [-0.009_232, 0.015_076, 0.751_930],
];

/// XYZ in a LUT is 1.15 fixed point — 0xFFFF is just under 2.0, so a PCS
/// component meets the table at `value × 32768/65535`, not at full scale.
const XYZ_PCS_SCALE: f64 = 32768.0 / 65535.0;

/// Legacy v2 16-bit Lab (`mft2`) places `L* = 100` at `0xFF00` and neutral
/// `a* = b* = 0` at `0x8000`, so a v4-normalized `[0, 1]` Lab triple meets a
/// v2 16-bit table scaled by `0xFF00 / 0xFFFF` (`256 / 257`).
const LAB_V2_SCALE: f64 = 65280.0 / 65535.0;

/// The ICC PCS illuminant (CIE D50), matching LittleCMS's `cmsD50X/Y/Z`.
const D50_XYZ: [f64; 3] = [0.9642, 1.0, 0.8249];

/// CIE 15:2004 `f(t)` for XYZ → L*a*b*, with the `(24/116)³` continuity knee.
fn lab_f(t: f64) -> f64 {
    const DELTA: f64 = 24.0 / 116.0;
    const LIMIT: f64 = DELTA * DELTA * DELTA;
    if t <= LIMIT {
        (841.0 / 108.0) * t + (16.0 / 116.0)
    } else {
        t.cbrt()
    }
}

/// Convert CIE XYZ (relative to D50) to CIE 1976 `[L*, a*, b*]`.
fn xyz_to_lab(xyz: [f64; 3]) -> [f64; 3] {
    let fx = lab_f(xyz[0] / D50_XYZ[0]);
    let fy = lab_f(xyz[1] / D50_XYZ[1]);
    let fz = lab_f(xyz[2] / D50_XYZ[2]);
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

/// The Profile Connection Space declared in bytes 20..24 of the ICC header.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Pcs {
    Xyz,
    Lab,
}

/// How the PCS triple is encoded at the boundary of a specific LUT tag type.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PcsEncoding {
    /// 8-bit or 16-bit XYZ in 1.15 fixed point (`value × 32768 / 65535`).
    Xyz16,
    /// v4 float XYZ (`mpet`), unscaled (`Y = 1.0` at media white).
    XyzFloat,
    /// Legacy v2 16-bit Lab (`mft2`): `L* 0..100` on `0..0xFF00` and `a*/b*`
    /// `-128..+127.996` on `0..0xFFFF` (`0` at `0x8000`).
    LabV2,
    /// v4 16-bit Lab (`mBA `/`mAB `) and v2 8-bit Lab (`mft1`): `L* 0..100` on
    /// `0..0xFFFF` (`0..0xFF`) and `a*/b*` `-128..+127` (`0` at `0x8080`/`0x80`).
    LabV4,
    /// v4 float Lab (`mpet`): direct CIE `L*` (`0..100`) and `a*/b*`
    /// (`-128..+127`) numbers, as LittleCMS's `_cmsStageNormalizeToLabFloat`
    /// and `_cmsStageNormalizeFromLabFloat` hand to the tag.
    LabFloat,
}

impl PcsEncoding {
    fn encode(self, xyz: [f64; 3]) -> [f64; 3] {
        match self {
            Self::Xyz16 => [
                xyz[0] * XYZ_PCS_SCALE,
                xyz[1] * XYZ_PCS_SCALE,
                xyz[2] * XYZ_PCS_SCALE,
            ],
            Self::XyzFloat => xyz,
            Self::LabV2 => {
                let [l, a, b] = xyz_to_lab(xyz);
                [
                    (l / 100.0) * LAB_V2_SCALE,
                    ((a + 128.0) / 255.0) * LAB_V2_SCALE,
                    ((b + 128.0) / 255.0) * LAB_V2_SCALE,
                ]
            }
            Self::LabV4 => {
                let [l, a, b] = xyz_to_lab(xyz);
                [l / 100.0, (a + 128.0) / 255.0, (b + 128.0) / 255.0]
            }
            Self::LabFloat => xyz_to_lab(xyz),
        }
    }
}

/// A clamp that does not pass NaN through: `f64::clamp` returns NaN for NaN,
/// and a cube entry the renderer samples as NaN is a black pixel, not a colour.
pub(super) fn finite_clamp(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// A display transform parsed from a profile, before its cube is baked.
///
/// Split from [`DisplayTransform`] so the parse and the bake can happen on
/// different threads: parsing is cheap (tag tables, curve samples), and
/// baking the 33³ cube — above all the inverted-LUT solve — is the part
/// that can stall the event loop for seconds. `load_output_icc` parses on
/// the loop (so its warnings land with the reload that asked for them),
/// hands the parsed transform to a worker, and installs the finished cube
/// when the worker answers. See `state/outputs.rs`.
pub struct ParsedTransform {
    kind: Kind,
    /// sRGB encoded → PCS XYZ D50.
    srgb_to_pcs: Mat3,
}

impl ParsedTransform {
    /// Bake the 33³ cube. The expensive half: every voxel through
    /// [`Self::map`], and for an inverted LUT every voxel through a Newton
    /// solve with a bounded-bisection fallback.
    pub fn bake(self) -> DisplayTransform {
        let mut transform = DisplayTransform {
            kind: self.kind,
            srgb_to_pcs: self.srgb_to_pcs,
            lut: Vec::new(),
        };
        transform.lut = transform.bake();
        transform
    }

    /// The transform itself: an sRGB encoded colour in, the display's encoded
    /// colour out. Out-of-gamut colours are clipped, which is what a screen
    /// with no room for them can do.
    pub fn map(&self, srgb: [f64; 3]) -> [f64; 3] {
        map_kind(&self.kind, self.srgb_to_pcs, srgb)
    }
}

// ---------------------------------------------------------------------------
// The baked cube
// ---------------------------------------------------------------------------

/// The display transform with its cube baked: what the renderer samples.
///
/// Produced by [`ParsedTransform::bake`] (on a worker) or by
/// [`DisplayTransform::for_profile`] (which parses and bakes in one call,
/// for tests and any caller with no loop to protect).
pub struct DisplayTransform {
    kind: Kind,
    /// sRGB encoded → PCS XYZ D50.
    srgb_to_pcs: Mat3,
    /// `r + g*N + b*N²` entries, each `[r, g, b, 1.0]`, display encoded.
    lut: Vec<[f32; 4]>,
}

/// The ways a display profile can say what the panel does.
///
/// A matrix-shaper display profile is three primaries (rXYZ, gXYZ, bXYZ, as PCS
/// XYZ relative to D50) and three transfer curves (rTRC, gTRC, bTRC, device
/// value to linear light). Reading it backwards gives the transform the screen
/// needs: sRGB encoded → linear sRGB → PCS D50 → linear display → display
/// encoded. A LUT-described profile says the same thing as a table: when it
/// carries a `B2A`/`B2D` (PCS → device) tag, that table is read forwards; when
/// it carries only an `A2B`/`D2B` (device → PCS) tag, the pipeline is inverted
/// at bake time — output curves inverted, the 3D CLUT solved by Newton on the
/// tetrahedral interpolant with bounded bisection as the fallback, input curves
/// and matrices inverted, and out-of-gamut PCS clamped deterministically to the
/// device gamut boundary. Both `XYZ ` and `Lab ` PCS are read.
///
/// The matrix description is tried first, so a profile that carries both keeps
/// the transform it shipped with; the LUT is what a profile with no primaries
/// and curves is read through. What is still refused: a non-RGB device space,
/// any present tag this cannot read whole, and any curve, matrix or CLUT whose
/// inverse is not well-defined — a profile that cannot be understood is not a
/// reason to guess a transform, and the log names the rule that refused it.
enum Kind {
    /// Three primaries and three transfer curves, read backwards.
    Matrix {
        /// display encoded → linear light, per channel.
        decode: [Curve; 3],
        /// PCS XYZ D50 → linear display RGB.
        from_pcs: Mat3,
    },
    /// A PCS → device table (`B2D`/`B2A`), read forwards.
    Lut(LutPipeline),
    /// A device → PCS table (`D2B`/`A2B`), inverted stage-by-stage.
    InvertedLut(InvertedLutPipeline),
}

impl DisplayTransform {
    /// Read a display profile and bake its cube: matrix-shaper first, then a
    /// PCS → device LUT, then an inverted device → PCS LUT. Anything else
    /// logs the rule that refused it and returns `None`: a profile that
    /// cannot be understood is not a reason to guess a transform.
    ///
    /// For callers with no event loop to protect (tests, tools); the
    /// compositor's own load path parses with
    /// [`ParsedTransform::for_profile`] and bakes on a worker.
    #[allow(dead_code)]
    pub fn for_profile(profile: &[u8]) -> Option<Self> {
        match ParsedTransform::parse(profile) {
            Ok(parsed) => Some(parsed.bake()),
            Err(reason) => {
                tracing::debug!("ICC display transform refused: {reason}");
                None
            }
        }
    }

    /// The transform itself: an sRGB encoded colour in, the display's encoded
    /// colour out. Out-of-gamut colours are clipped, which is what a screen
    /// with no room for them can do.
    pub fn map(&self, srgb: [f64; 3]) -> [f64; 3] {
        map_kind(&self.kind, self.srgb_to_pcs, srgb)
    }

    /// The transform on a cube, in the form a 3D texture wants: r varies
    /// fastest, then g, then b, and alpha is full because the cube is colour.
    pub fn lut(&self) -> &[[f32; 4]] {
        &self.lut
    }

    fn bake(&self) -> Vec<[f32; 4]> {
        let n = LUT_SIZE;
        let step = 1.0 / (n - 1) as f64;
        let mut lut = Vec::with_capacity(n * n * n);
        for blue in 0..n {
            for green in 0..n {
                for red in 0..n {
                    let mapped =
                        self.map([red as f64 * step, green as f64 * step, blue as f64 * step]);
                    lut.push([mapped[0] as f32, mapped[1] as f32, mapped[2] as f32, 1.0]);
                }
            }
        }
        lut
    }
}

/// One sRGB colour through a parsed kind: the body both `ParsedTransform`
/// and `DisplayTransform` share, so the bake and a direct `map` cannot
/// drift apart.
fn map_kind(kind: &Kind, srgb_to_pcs: Mat3, srgb: [f64; 3]) -> [f64; 3] {
    let linear = [
        srgb_decode(srgb[0]),
        srgb_decode(srgb[1]),
        srgb_decode(srgb[2]),
    ];
    let pcs = mul_vec(&srgb_to_pcs, &linear);
    match kind {
        Kind::Matrix { decode, from_pcs } => {
            let device = mul_vec(from_pcs, &pcs);
            let mut out = [0.0; 3];
            for (channel, value) in out.iter_mut().enumerate() {
                // `finite_clamp`, not `clamp`: f64::clamp passes NaN
                // through — a NaN channel in is a NaN channel out,
                // which samples as a black pixel. The LUT paths below
                // already clamp this way at their stage boundaries.
                *value = finite_clamp(decode[channel].invert(finite_clamp(device[channel])));
            }
            out
        }
        Kind::Lut(pipeline) => {
            // The table itself does the gamut mapping its intent
            // describes; the screen clips what is left.
            let encoded_pcs = pipeline.pcs_encoding.encode(pcs);
            let device = pipeline.eval(encoded_pcs);
            [
                finite_clamp(device[0]),
                finite_clamp(device[1]),
                finite_clamp(device[2]),
            ]
        }
        Kind::InvertedLut(pipeline) => {
            let encoded_pcs = pipeline.pcs_encoding.encode(pcs);
            let device = pipeline.eval(encoded_pcs);
            [
                finite_clamp(device[0]),
                finite_clamp(device[1]),
                finite_clamp(device[2]),
            ]
        }
    }
}

impl ParsedTransform {
    /// Parse a display profile's transform, without baking its cube.
    pub fn for_profile(profile: &[u8]) -> Option<Self> {
        match Self::parse(profile) {
            Ok(parsed) => Some(parsed),
            Err(reason) => {
                tracing::debug!("ICC display transform refused: {reason}");
                None
            }
        }
    }

    fn parse(profile: &[u8]) -> Result<Self, &'static str> {
        // One header gate for the whole file (`binary::header_ok`): length,
        // the `acsp` signature, the `mntr` profile class at a known version,
        // an RGB device space, and a PCS this reader understands. The
        // tag-count check below is the per-file half of it.
        // `pcs` is read below only after this passes, so the slice is safe.
        if !header_ok(profile) {
            return Err(
                "header too short, missing 'acsp' signature, non-mntr profile class or \
                 unknown version, non-RGB device space, or unsupported PCS",
            );
        }
        let count = be_u32(&profile[128..132]) as usize;
        if count > (profile.len() - 132) / 12 {
            return Err("tag directory count exceeds profile length");
        }
        let pcs = match &profile[20..24] {
            b"XYZ " => Pcs::Xyz,
            b"Lab " => Pcs::Lab,
            _ => return Err("unsupported PCS in header (expected 'XYZ ' or 'Lab ')"),
        };
        let kind = match Self::matrix_kind(profile)? {
            Some(kind) => kind,
            None => Self::lut_kind(profile, pcs)?,
        };
        Ok(Self {
            kind,
            srgb_to_pcs: multiply(&BRADFORD_D65_TO_D50, &SRGB_TO_XYZ_D65),
        })
    }

    fn matrix_kind(profile: &[u8]) -> Result<Option<Kind>, &'static str> {
        const TAGS: [&[u8; 4]; 6] = [b"rXYZ", b"gXYZ", b"bXYZ", b"rTRC", b"gTRC", b"bTRC"];
        let mut slices = [&[][..]; 6];
        let mut present = 0usize;
        for (i, sig) in TAGS.iter().enumerate() {
            match lookup_tag(profile, sig) {
                TagLookup::Absent => {}
                TagLookup::InvalidSlice => {
                    return Err("matrix-shaper tag slice exceeds profile bounds");
                }
                TagLookup::Present(data) => {
                    slices[i] = data;
                    present += 1;
                }
            }
        }
        if present < 6 {
            // Validate any partial colorant or curve tags that are present so a
            // corrupt tag is still refused, then let a LUT profile without TRC
            // curves proceed to lut_kind.
            for &slice in &slices[0..3] {
                if !slice.is_empty() && xyz_tag(slice).is_none() {
                    return Err("rXYZ/gXYZ/bXYZ tag is present but cannot be read whole");
                }
            }
            for &slice in &slices[3..6] {
                if !slice.is_empty() && Curve::from_tag(slice).is_none() {
                    return Err("rTRC/gTRC/bTRC tag is present but cannot be read or inverted");
                }
            }
            return Ok(None);
        }
        let r = xyz_tag(slices[0]).ok_or("rXYZ tag cannot be read whole")?;
        let g = xyz_tag(slices[1]).ok_or("gXYZ tag cannot be read whole")?;
        let b = xyz_tag(slices[2]).ok_or("bXYZ tag cannot be read whole")?;
        // A primary is an XYZ triple a real phosphor could emit: every
        // component finite and within the PCS range the tag encodes (the
        // D50 media white is [0.9642, 1.0, 0.8249], REC2020's bluest primary
        // sits at Z 0.80, and Rec. 709's red has the most negative component
        // anyone ships, Z -0.00192). A negative Y or a component far above
        // media white is a corrupt tag, not a wide gamut: `xyz_tag` reads
        // S15Fixed16 happily, the singularity check below only asks for an
        // invertible determinant, and inverting -3000× white would bake a
        // garbage cube over the parametric path instead of refusing.
        const PRIMARY_MIN: f64 = -0.05;
        const PRIMARY_MAX: f64 = 2.0;
        for primary in [r, g, b] {
            if primary
                .iter()
                .any(|c| !c.is_finite() || !(PRIMARY_MIN..=PRIMARY_MAX).contains(c))
            {
                return Err("matrix-shaper primaries are outside the plausible PCS range");
            }
            if primary[1] <= 0.0 {
                return Err("matrix-shaper primaries have a non-positive Y (luminance)");
            }
        }
        let to_pcs = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
        let from_pcs = invert(&to_pcs).ok_or("matrix-shaper primaries matrix is singular")?;
        let decode = [
            Curve::from_tag(slices[3]).ok_or("rTRC curve cannot be read or is non-monotone")?,
            Curve::from_tag(slices[4]).ok_or("gTRC curve cannot be read or is non-monotone")?,
            Curve::from_tag(slices[5]).ok_or("bTRC curve cannot be read or is non-monotone")?,
        ];
        Ok(Some(Kind::Matrix { decode, from_pcs }))
    }

    fn lut_kind(profile: &[u8], pcs: Pcs) -> Result<Kind, &'static str> {
        // The order LittleCMS reads an output profile in for relative
        // colorimetric: the v4 float tag first, then the 16-bit
        // relative-colorimetric tag, then — only when that tag is absent —
        // the perceptual one. A tag that is present but cannot be read is a
        // refusal, not an invitation to try the next: half a transform is
        // worse than none.
        for sig in [b"B2D1", b"B2A1", b"B2A0"] {
            match lookup_tag(profile, sig) {
                TagLookup::Absent => continue,
                TagLookup::InvalidSlice => {
                    return Err("B2A/B2D tag offset or size exceeds profile bounds");
                }
                TagLookup::Present(data) => {
                    let pipeline = parse_b2a_tag(data, pcs)
                        .ok_or("B2A/B2D tag is present but cannot be read whole")?;
                    return Ok(Kind::Lut(pipeline));
                }
            }
        }
        // Only when no PCS → device tag is present, look for a device → PCS
        // tag to invert: v4 float D2B1 first, then A2B1 (relative
        // colorimetric), then A2B0 (perceptual), then A2B2 (saturation).
        for sig in [b"D2B1", b"A2B1", b"A2B0", b"A2B2"] {
            match lookup_tag(profile, sig) {
                TagLookup::Absent => continue,
                TagLookup::InvalidSlice => {
                    return Err("A2B/D2B tag offset or size exceeds profile bounds");
                }
                TagLookup::Present(data) => {
                    let forward = parse_a2b_tag(data, pcs)
                        .ok_or("A2B/D2B tag is present but cannot be read whole")?;
                    let inverted = InvertedLutPipeline::from_forward(forward)?;
                    return Ok(Kind::InvertedLut(inverted));
                }
            }
        }
        Err("profile carries no complete matrix-shaper, B2A/B2D, or A2B/D2B transform")
    }
}

/// A transfer curve, sampled: encoded value to linear light. The inverse is a
/// binary search over the same samples, so there is one table to keep right.
struct Curve {
    samples: Vec<f64>,
}

impl Curve {
    fn from_samples(samples: Vec<f64>) -> Option<Self> {
        if samples.len() < 2 || samples.iter().any(|value| !value.is_finite()) {
            return None;
        }
        // A curve that goes backwards cannot be inverted, and one that barely
        // moves has no usable inverse either — both are profiles this refuses
        // rather than a screen made worse.
        for pair in samples.windows(2) {
            if pair[1] + 1e-6 < pair[0] {
                return None;
            }
        }
        let last = *samples.last()?;
        let first = samples[0];
        if last - first < 0.05 {
            return None;
        }
        Some(Self {
            samples: resample(&samples),
        })
    }

    fn from_tag(data: &[u8]) -> Option<Self> {
        Self::from_samples(curve_tag_samples(data)?.0)
    }

    /// The encoded value that produces `linear`.
    fn invert(&self, linear: f64) -> f64 {
        let linear = linear.clamp(0.0, 1.0);
        // Both tables are monotone, so a binary search is the inverse; the
        // interpolation keeps it smooth between samples.
        let mut low = 0usize;
        let mut high = CURVE_SAMPLES - 1;
        while high - low > 1 {
            let middle = (low + high) / 2;
            if self.samples[middle] <= linear {
                low = middle;
            } else {
                high = middle;
            }
        }
        let low_value = self.samples[low];
        let high_value = self.samples[high];
        if high_value <= low_value {
            return low as f64 / (CURVE_SAMPLES - 1) as f64;
        }
        let fraction = ((linear - low_value) / (high_value - low_value)).clamp(0.0, 1.0);
        (low as f64 + fraction) / (CURVE_SAMPLES - 1) as f64
    }
}

/// One of the ICC's parametric curve functions, evaluated at `x`.
fn para_value(kind: u16, p: &[f64], x: f64) -> f64 {
    let (g, a, b) = (p[0], *p.get(1).unwrap_or(&1.0), *p.get(2).unwrap_or(&0.0));
    match kind {
        1 => {
            let knee = if a != 0.0 { -b / a } else { 0.0 };
            if x >= knee {
                (a * x + b).max(0.0).powf(g)
            } else {
                0.0
            }
        }
        2 => {
            let knee = if a != 0.0 { -b / a } else { 0.0 };
            let offset = p.get(3).copied().unwrap_or(0.0);
            if x >= knee {
                (a * x + b).max(0.0).powf(g) + offset
            } else {
                offset
            }
        }
        3 => {
            let c = p[3];
            let d = p[4];
            if x >= d {
                (a * x + b).max(0.0).powf(g)
            } else {
                c * x
            }
        }
        4 => {
            let c = p[3];
            let d = p[4];
            let e = p[5];
            let f = p[6];
            if x >= d {
                (a * x + b).max(0.0).powf(g) + e
            } else {
                c * x + f
            }
        }
        _ => x.max(0.0).powf(g),
    }
}

/// A `curv` or `para` tag as forward samples, and the tag's byte length — the
/// length so a reader walking several embedded curves knows where the next one
/// starts. The matrix path's [`Curve`] adds the monotonicity an inverse needs;
/// a LUT's curves are only ever evaluated forwards, so they do not.
pub(super) fn curve_tag_samples(data: &[u8]) -> Option<(Vec<f64>, usize)> {
    if data.len() < 12 {
        return None;
    }
    match &data[0..4] {
        b"curv" => {
            let count = be_u32(&data[8..12]) as usize;
            let (samples, size) = match count {
                // An empty table is the identity, by the specification.
                0 => (
                    (0..CURVE_SAMPLES)
                        .map(|i| i as f64 / (CURVE_SAMPLES - 1) as f64)
                        .collect(),
                    12,
                ),
                // A single entry is a gamma in 8.8 fixed point.
                1 => {
                    if data.len() < 14 {
                        return None;
                    }
                    let gamma = f64::from(be_u16(&data[12..14])) / 256.0;
                    if !(gamma.is_finite() && gamma > 0.0) {
                        return None;
                    }
                    (
                        (0..CURVE_SAMPLES)
                            .map(|i| (i as f64 / (CURVE_SAMPLES - 1) as f64).powf(gamma))
                            .collect(),
                        14,
                    )
                }
                count => {
                    let bytes = count.checked_mul(2)?;
                    if data.len() < 12 + bytes {
                        return None;
                    }
                    let samples = (0..count)
                        .map(|i| f64::from(be_u16(&data[12 + 2 * i..14 + 2 * i])) / 65535.0)
                        .collect();
                    (samples, 12 + bytes)
                }
            };
            Some((samples, size))
        }
        b"para" => {
            // type (u16), reserved (u16), then up to seven S15Fixed16 parameters.
            let kind = be_u16(&data[8..10]);
            let count = match kind {
                0 => 1,
                1 => 3,
                2 => 4,
                3 => 5,
                4 => 7,
                _ => return None,
            };
            let size = 12 + count * 4;
            if data.len() < size {
                return None;
            }
            let parameter = |index: usize| -> f64 {
                f64::from(be_i32(&data[12 + index * 4..16 + index * 4])) / 65536.0
            };
            let p: Vec<f64> = (0..count).map(parameter).collect();
            if p.iter().any(|value| !value.is_finite()) {
                return None;
            }
            let samples: Vec<f64> = (0..CURVE_SAMPLES)
                .map(|i| {
                    let x = i as f64 / (CURVE_SAMPLES - 1) as f64;
                    para_value(kind, &p, x)
                })
                .collect();
            Some((samples, size))
        }
        _ => None,
    }
}

/// Spread an arbitrary sample count over everything [`Curve`] works in.
fn resample(samples: &[f64]) -> Vec<f64> {
    if samples.len() == CURVE_SAMPLES {
        return samples.to_vec();
    }
    (0..CURVE_SAMPLES)
        .map(|i| {
            let at = i as f64 / (CURVE_SAMPLES - 1) as f64 * (samples.len() - 1) as f64;
            let index = (at.floor() as usize).min(samples.len() - 2);
            let fraction = at - index as f64;
            samples[index] * (1.0 - fraction) + samples[index + 1] * fraction
        })
        .collect()
}

/// sRGB's transfer function: encoded → linear light.
fn srgb_decode(value: f64) -> f64 {
    let value = value.clamp(0.0, 1.0);
    if value <= 0.040_45 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

/// An `XYZ ` tag: three S15Fixed16 values, relative to the D50 PCS.
fn xyz_tag(data: &[u8]) -> Option<[f64; 3]> {
    if data.len() < 20 || &data[0..4] != b"XYZ " {
        return None;
    }
    let value = |at: usize| f64::from(be_i32(&data[at..at + 4])) / 65536.0;
    Some([value(8), value(12), value(16)])
}

pub(super) fn mul_vec(matrix: &Mat3, vector: &[f64; 3]) -> [f64; 3] {
    [
        matrix[0][0] * vector[0] + matrix[0][1] * vector[1] + matrix[0][2] * vector[2],
        matrix[1][0] * vector[0] + matrix[1][1] * vector[1] + matrix[1][2] * vector[2],
        matrix[2][0] * vector[0] + matrix[2][1] * vector[1] + matrix[2][2] * vector[2],
    ]
}

fn multiply(a: &Mat3, b: &Mat3) -> Mat3 {
    let mut out = [[0.0; 3]; 3];
    for (row, out_row) in out.iter_mut().enumerate() {
        for (column, out_value) in out_row.iter_mut().enumerate() {
            *out_value = (0..3).map(|k| a[row][k] * b[k][column]).sum();
        }
    }
    out
}

pub(super) fn determinant(m: &Mat3) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}

pub(super) fn invert(matrix: &Mat3) -> Option<Mat3> {
    let m = matrix;
    let det = determinant(m);
    // A singular matrix is a profile with no answer, not one with a zero
    // transform: refusing keeps the screen as it was instead of blacking it.
    if !det.is_finite() || det.abs() < 1e-9 {
        return None;
    }
    let scale = det.recip();
    Some([
        [
            (m[1][1] * m[2][2] - m[1][2] * m[2][1]) * scale,
            (m[0][2] * m[2][1] - m[0][1] * m[2][2]) * scale,
            (m[0][1] * m[1][2] - m[0][2] * m[1][1]) * scale,
        ],
        [
            (m[1][2] * m[2][0] - m[1][0] * m[2][2]) * scale,
            (m[0][0] * m[2][2] - m[0][2] * m[2][0]) * scale,
            (m[0][2] * m[1][0] - m[0][0] * m[1][2]) * scale,
        ],
        [
            (m[1][0] * m[2][1] - m[1][1] * m[2][0]) * scale,
            (m[0][1] * m[2][0] - m[0][0] * m[2][1]) * scale,
            (m[0][0] * m[1][1] - m[0][1] * m[1][0]) * scale,
        ],
    ])
}

/// A display transform, baked and ready for the renderer.
///
/// The token names this cube to the renderer, which skips uploading one it has
/// already been given: a profile does not change between frames, and a
/// compositor drawing two outputs with different profiles alternates between
/// their cubes every frame.
pub struct Cube {
    pub token: u64,
    pub samples: std::sync::Arc<Vec<[f32; 4]>>,
}

#[cfg(test)]
pub(super) mod transform_tests {
    use super::*;

    /// The sRGB primaries adapted to D50, the matrix a profile for an sRGB
    /// screen carries.
    pub(in crate::icc) const SRGB_D50: Mat3 = [
        [0.436_074_7, 0.385_064_9, 0.143_080_4],
        [0.222_504_5, 0.716_878_6, 0.060_616_9],
        [0.013_932_2, 0.097_104_5, 0.714_173_3],
    ];

    /// Rec. 2020's primaries adapted to D50.
    pub(in crate::icc) const REC2020_D50: Mat3 = [
        [0.673_478, 0.165_671, 0.125_064],
        [0.279_045, 0.675_343, 0.045_634],
        [-0.001_920, 0.029_995, 0.797_121],
    ];

    pub(in crate::icc) fn fixed(value: f64) -> [u8; 4] {
        ((value * 65536.0).round() as i32).to_be_bytes()
    }

    pub(in crate::icc) fn xyz_tag(value: [f64; 3]) -> Vec<u8> {
        let mut data = b"XYZ \0\0\0\0".to_vec();
        for component in value {
            data.extend_from_slice(&fixed(component));
        }
        data
    }

    pub(in crate::icc) fn curv_gamma(gamma: f64) -> Vec<u8> {
        let mut data = b"curv\0\0\0\0".to_vec();
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(&((gamma * 256.0).round() as u16).to_be_bytes());
        data
    }

    pub(in crate::icc) fn para_type3(g: f64, a: f64, b: f64, c: f64, d: f64) -> Vec<u8> {
        let mut data = b"para\0\0\0\0".to_vec();
        data.extend_from_slice(&3u16.to_be_bytes());
        data.extend_from_slice(&0u16.to_be_bytes());
        for parameter in [g, a, b, c, d] {
            data.extend_from_slice(&fixed(parameter));
        }
        data
    }

    /// The sRGB transfer function as an ICC parametric curve, type 3.
    pub(in crate::icc) fn srgb_curve() -> Vec<u8> {
        para_type3(2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.040_45)
    }

    /// A matrix-and-curve profile, laid out the way a real one is.
    fn profile(matrix: &Mat3, curve: &[u8]) -> Vec<u8> {
        profile_with_tags(matrix, curve, &[])
    }

    /// The same profile with further tags appended — a `vcgt` calibration
    /// table, when a test needs both halves of what a profiler writes.
    fn profile_with_tags(matrix: &Mat3, curve: &[u8], extra: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let column = |index: usize| [matrix[0][index], matrix[1][index], matrix[2][index]];
        let mut tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"wtpt", xyz_tag([0.9642, 1.0, 0.8249])),
            (b"rXYZ", xyz_tag(column(0))),
            (b"gXYZ", xyz_tag(column(1))),
            (b"bXYZ", xyz_tag(column(2))),
            (b"rTRC", curve.to_vec()),
            (b"gTRC", curve.to_vec()),
            (b"bTRC", curve.to_vec()),
        ];
        tags.extend(
            extra
                .iter()
                .map(|(signature, data)| (*signature, data.clone())),
        );
        tags.sort_by(|a, b| a.0.cmp(b.0));

        let mut header = vec![0u8; 128];
        header[4..8].copy_from_slice(b"test");
        header[8..12].copy_from_slice(&0x0430_0000u32.to_be_bytes());
        header[12..16].copy_from_slice(b"mntr");
        header[16..20].copy_from_slice(b"RGB ");
        header[20..24].copy_from_slice(b"XYZ ");
        header[36..40].copy_from_slice(b"acsp");
        header[68..72].copy_from_slice(&fixed(0.9642));
        header[72..76].copy_from_slice(&fixed(1.0));
        header[76..80].copy_from_slice(&fixed(0.8249));

        let mut body = Vec::new();
        let mut table = Vec::new();
        let mut offset = 132 + 12 * tags.len();
        for (signature, data) in &tags {
            while !offset.is_multiple_of(4) {
                body.push(0);
                offset += 1;
            }
            table.extend_from_slice(*signature);
            table.extend_from_slice(&(offset as u32).to_be_bytes());
            table.extend_from_slice(&(data.len() as u32).to_be_bytes());
            body.extend_from_slice(data);
            offset += data.len();
        }
        let total = (128 + 4 + table.len() + body.len()) as u32;
        header[0..4].copy_from_slice(&total.to_be_bytes());

        let mut out = header;
        out.extend_from_slice(&(tags.len() as u32).to_be_bytes());
        out.extend_from_slice(&table);
        out.extend_from_slice(&body);
        out
    }

    /// Every colour is left alone by a profile that describes sRGB itself.
    #[test]
    fn an_srgb_profile_is_the_identity() {
        let transform =
            DisplayTransform::for_profile(&profile(&SRGB_D50, &srgb_curve())).expect("a transform");
        for colour in [
            [0.0, 0.0, 0.0],
            [0.05, 0.5, 0.95],
            [0.501_960_8, 0.501_960_8, 0.501_960_8],
            [1.0, 1.0, 1.0],
        ] {
            let mapped = transform.map(colour);
            for channel in 0..3 {
                assert!(
                    (mapped[channel] - colour[channel]).abs() < 3e-3,
                    "{colour:?} became {mapped:?}"
                );
            }
        }
    }

    /// A gamma-2.2 display needs the encoding re-done, and the answer is the
    /// formula: decode sRGB, encode gamma 2.2.
    #[test]
    fn a_gamma_display_changes_the_encoding_curve() {
        let curve = curv_gamma(2.2);
        let transform =
            DisplayTransform::for_profile(&profile(&SRGB_D50, &curve)).expect("a transform");
        let mapped = transform.map([0.5, 0.5, 0.5]);
        let expected = srgb_decode(0.5).powf(1.0 / 2.2);
        for channel in 0..3 {
            assert!(
                (mapped[channel] - expected).abs() < 3e-3,
                "grey became {mapped:?}, expected {expected}"
            );
        }
    }

    /// A wide-gamut display: these numbers are LittleCMS 2.19's own answer for
    /// the same profile (sRGB in, relative colorimetric), converted from its
    /// 8-bit output. They are the check that this is a colour transform and
    /// not a plausible-looking one.
    #[test]
    fn a_wide_gamut_display_matches_lcms2() {
        let curve = curv_gamma(2.2);
        let transform =
            DisplayTransform::for_profile(&profile(&REC2020_D50, &curve)).expect("a transform");
        let expected = [
            // sRGB red, green, blue
            ([1.0, 0.0, 0.0], [0.809, 0.296_7, 0.154_2]),
            ([0.0, 1.0, 0.0], [0.603_5, 0.962_6, 0.331_1]),
            ([0.0, 0.0, 1.0], [0.240, 0.130_4, 0.951]),
            // a neutral and a mixed colour
            (
                [0.501_960_8, 0.501_960_8, 0.501_960_8],
                [0.498, 0.498, 0.498],
            ),
            ([0.2, 0.4, 0.6], [0.314_1, 0.392_8, 0.576_1]),
        ];
        for (input, wanted) in expected {
            let mapped = transform.map(input);
            for channel in 0..3 {
                assert!(
                    (mapped[channel] - wanted[channel]).abs() < 3e-3,
                    "{input:?} became {mapped:?}, LittleCMS says {wanted:?}"
                );
            }
        }
    }

    /// The same display with the Rec. 2020 transfer function, written as an
    /// ICC parametric curve — the form a real profile uses. Again LittleCMS's
    /// numbers.
    #[test]
    fn a_parametric_display_matches_lcms2() {
        let curve = para_type3(2.222_24, 0.909_9, 0.090_01, 0.222_22, 0.081_01);
        let transform =
            DisplayTransform::for_profile(&profile(&REC2020_D50, &curve)).expect("a transform");
        let expected = [
            ([1.0, 0.0, 0.0], [0.792_1, 0.231_3, 0.073_7]),
            ([0.0, 1.0, 0.0], [0.567_8, 0.959_4, 0.269_2]),
            ([0.0, 0.0, 1.0], [0.168_8, 0.051, 0.946_7]),
            (
                [0.501_960_8, 0.501_960_8, 0.501_960_8],
                [0.452_4, 0.452_4, 0.452_3],
            ),
            ([0.2, 0.4, 0.6], [0.250_4, 0.337, 0.537_9]),
        ];
        for (input, wanted) in expected {
            let mapped = transform.map(input);
            for channel in 0..3 {
                assert!(
                    (mapped[channel] - wanted[channel]).abs() < 3e-3,
                    "{input:?} became {mapped:?}, LittleCMS says {wanted:?}"
                );
            }
        }
    }

    /// The cube the renderer uploads: a corner at each end, alpha full, and the
    /// red channel varying fastest — the order the texture is sampled in.
    #[test]
    fn the_baked_cube_is_the_documented_shape() {
        let transform =
            DisplayTransform::for_profile(&profile(&SRGB_D50, &srgb_curve())).expect("a transform");
        let lut = transform.lut();
        assert_eq!(lut.len(), LUT_SIZE * LUT_SIZE * LUT_SIZE);
        assert!(lut[0][0] < 1e-3 && lut[0][1] < 1e-3 && lut[0][2] < 1e-3);
        assert!(lut.iter().all(|entry| entry[3] == 1.0));
        let last = lut[lut.len() - 1];
        assert!((last[0] - 1.0).abs() < 1e-3 && (last[1] - 1.0).abs() < 1e-3);
        // The second entry has red one step up and green and blue at zero.
        let step = 1.0 / (LUT_SIZE - 1) as f32;
        assert!((lut[1][0] - step).abs() < 1e-3, "{:?}", lut[1]);
        assert!(lut[1][1] < 1e-3 && lut[1][2] < 1e-3);
        // And the entry after a full row of red is green one step up.
        let green_step = lut[LUT_SIZE];
        assert!(green_step[0] < 1e-3 && (green_step[1] - step).abs() < 1e-3);
    }

    /// Profiles this cannot honestly transform are refused rather than guessed
    /// at: the screen then keeps whatever it had.
    #[test]
    fn a_profile_that_cannot_be_read_is_refused() {
        // No transfer curves at all — a matrix-only profile (the shape of the
        // Rec. 2020 test profiles in the grim tree).
        let mut tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"wtpt", xyz_tag([0.9642, 1.0, 0.8249])),
            (
                b"rXYZ",
                xyz_tag([SRGB_D50[0][0], SRGB_D50[1][0], SRGB_D50[2][0]]),
            ),
            (
                b"gXYZ",
                xyz_tag([SRGB_D50[0][1], SRGB_D50[1][1], SRGB_D50[2][1]]),
            ),
            (
                b"bXYZ",
                xyz_tag([SRGB_D50[0][2], SRGB_D50[1][2], SRGB_D50[2][2]]),
            ),
        ];
        tags.sort_by(|a, b| a.0.cmp(b.0));
        let mut header = vec![0u8; 128];
        header[20..24].copy_from_slice(b"XYZ ");
        header[16..20].copy_from_slice(b"RGB ");
        header[36..40].copy_from_slice(b"acsp");
        let mut body = Vec::new();
        let mut table = Vec::new();
        let mut offset = 132 + 12 * tags.len();
        for (signature, data) in &tags {
            while !offset.is_multiple_of(4) {
                body.push(0);
                offset += 1;
            }
            table.extend_from_slice(*signature);
            table.extend_from_slice(&(offset as u32).to_be_bytes());
            table.extend_from_slice(&(data.len() as u32).to_be_bytes());
            body.extend_from_slice(data);
            offset += data.len();
        }
        let total = (128 + 4 + table.len() + body.len()) as u32;
        header[0..4].copy_from_slice(&total.to_be_bytes());
        let mut no_curves = header;
        no_curves.extend_from_slice(&(tags.len() as u32).to_be_bytes());
        no_curves.extend_from_slice(&table);
        no_curves.extend_from_slice(&body);
        assert!(DisplayTransform::for_profile(&no_curves).is_none());

        // A truncated file, a file that is not a profile, and a curve that
        // runs backwards.
        assert!(DisplayTransform::for_profile(b"not a profile").is_none());
        let mut truncated = profile(&SRGB_D50, &srgb_curve());
        truncated.truncate(200);
        assert!(DisplayTransform::for_profile(&truncated).is_none());
        let mut backwards = b"curv\0\0\0\0".to_vec();
        backwards.extend_from_slice(&3u32.to_be_bytes());
        for value in [40_000u16, 30_000, 50_000] {
            backwards.extend_from_slice(&value.to_be_bytes());
        }
        assert!(DisplayTransform::for_profile(&profile(&SRGB_D50, &backwards)).is_none());

        // A profile whose primaries have no inverse.
        let singular = [[0.0, 0.0, 0.0], [0.0, 0.0, 0.0], [0.0, 0.0, 0.0]];
        assert!(DisplayTransform::for_profile(&profile(&singular, &srgb_curve())).is_none());

        // Primaries a phosphor cannot emit — a negative component, a
        // component far above media white, a zero-luminance primary —
        // however invertible the matrix they form: these used to pass the
        // singularity check and bake a garbage cube over the parametric
        // path. Written as full matrices so the determinant is non-zero
        // and only the sanity check can refuse them.
        let negative = [
            [-0.5, SRGB_D50[0][1], SRGB_D50[0][2]],
            [0.222_504_5, SRGB_D50[1][1], SRGB_D50[1][2]],
            [0.013_932_2, SRGB_D50[2][1], SRGB_D50[2][2]],
        ];
        assert!(
            DisplayTransform::for_profile(&profile(&negative, &srgb_curve())).is_none(),
            "a negative primary component must be refused"
        );
        let huge = [
            [3000.0, SRGB_D50[0][1], SRGB_D50[0][2]],
            [SRGB_D50[1][0], SRGB_D50[1][1], SRGB_D50[1][2]],
            [SRGB_D50[2][0], SRGB_D50[2][1], SRGB_D50[2][2]],
        ];
        assert!(
            DisplayTransform::for_profile(&profile(&huge, &srgb_curve())).is_none(),
            "an implausibly large primary must be refused"
        );
        let dark = [
            [SRGB_D50[0][0], 0.0, SRGB_D50[0][2]],
            [SRGB_D50[1][0], 0.0, SRGB_D50[1][2]],
            [SRGB_D50[2][0], 0.0, SRGB_D50[2][2]],
        ];
        assert!(
            DisplayTransform::for_profile(&profile(&dark, &srgb_curve())).is_none(),
            "a zero-luminance primary must be refused"
        );
    }

    /// The six corrupt-header shapes this reader must fail safe on, each
    /// refused whole by the public entry point (not just by the tag lookup
    /// below it): a truncated header, a tag count the file cannot hold, a tag
    /// pointing past the end of the file, an unreadable/invertible curve, a
    /// non-RGB device space, and — the fallback that makes refusal safe —
    /// `None`, which is what leaves the parametric path in place (no cube is
    /// installed, so the renderer keeps its parametric conversion).
    ///
    /// Named for the colour-management path because the ICC display reader is
    /// its other half, and because the documented gate for this work is
    /// `cargo test -p viewport color_management`: a test the gate does not
    /// select is a test that does not protect the gate.
    #[test]
    fn color_management_refuses_corrupt_profiles_and_keeps_the_parametric_path() {
        let good = profile(&SRGB_D50, &srgb_curve());
        assert!(
            DisplayTransform::for_profile(&good).is_some(),
            "the honest profile parses"
        );

        // Truncated header: shorter than 132 bytes, and at every length
        // below the header. No panic, no half-read.
        for len in [0usize, 1, 40, 128, 131] {
            assert!(
                DisplayTransform::for_profile(&good[..len]).is_none(),
                "a {len}-byte prefix must be refused"
            );
        }
        // Truncated tag directory (header whole, entries cut).
        assert!(DisplayTransform::for_profile(&good[..132 + 6]).is_none());

        // Bad tag count: one past the directory the file can hold, and the
        // unconstrained maximum. The fixture has room for `cap` 12-byte
        // entries after the header; claiming `cap + 1` (or u32::MAX) means
        // the count word lies about the file behind it.
        let cap = (good.len() - 132) / 12;
        for count in [cap as u32 + 1, 0xFFFF, u32::MAX] {
            let mut lying = good.clone();
            lying[128..132].copy_from_slice(&count.to_be_bytes());
            assert!(
                DisplayTransform::for_profile(&lying).is_none(),
                "a tag count of {count} must be refused"
            );
        }

        // A tag beyond the file: point rXYZ past the end, and give gTRC a
        // size that runs off the end. Either is a refusal, never a read
        // past the buffer.
        let find = |bytes: &[u8], sig: &[u8; 4]| -> usize {
            let count = be_u32(&bytes[128..132]) as usize;
            (132..132 + count * 12)
                .step_by(12)
                .find(|&at| &bytes[at..at + 4] == sig)
                .expect("the fixture carries the tag")
        };
        let mut beyond = good.clone();
        let past_eof = beyond.len() as u32 + 1024;
        let at = find(&beyond, b"rXYZ");
        beyond[at + 4..at + 8].copy_from_slice(&past_eof.to_be_bytes());
        assert!(DisplayTransform::for_profile(&beyond).is_none());
        let mut huge_size = good.clone();
        let at = find(&huge_size, b"gTRC");
        huge_size[at + 8..at + 12].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(DisplayTransform::for_profile(&huge_size).is_none());

        // An unreadable curve: a `curv` whose declared sample count runs
        // past the bytes behind it, and a `para` of an unknown function
        // type. Both are refused rather than inverted from garbage.
        let mut short_curv = b"curv\0\0\0\0".to_vec();
        short_curv.extend_from_slice(&256u32.to_be_bytes());
        short_curv.extend_from_slice(&[0u8; 4]); // 2 of the 256 entries
        assert!(DisplayTransform::for_profile(&profile(&SRGB_D50, &short_curv)).is_none());
        let mut bad_para = b"para\0\0\0\0".to_vec();
        bad_para.extend_from_slice(&99u16.to_be_bytes());
        bad_para.extend_from_slice(&0u16.to_be_bytes());
        bad_para.extend_from_slice(&[0u8; 28]);
        assert!(DisplayTransform::for_profile(&profile(&SRGB_D50, &bad_para)).is_none());

        // A device space this reader does not consume, a profile class
        // other than `mntr`, an unknown version, a missing `acsp`, and an
        // unsupported PCS — however honest the tags behind them.
        for device in [b"CMYK", b"GRAY", b"Lab ", b"XYZ "] {
            let mut lying = good.clone();
            lying[16..20].copy_from_slice(device);
            assert!(
                DisplayTransform::for_profile(&lying).is_none(),
                "a {device:?} device space must be refused"
            );
        }
        for class in [b"scnr", b"prtr", b"link", b"    "] {
            let mut lying = good.clone();
            lying[12..16].copy_from_slice(class);
            assert!(
                DisplayTransform::for_profile(&lying).is_none(),
                "a {class:?} profile class must be refused"
            );
        }
        for major in [0u8, 1, 3, 5, 0xFF] {
            let mut lying = good.clone();
            lying[8] = major;
            assert!(
                DisplayTransform::for_profile(&lying).is_none(),
                "version major {major} must be refused"
            );
        }
        // And a missing `acsp` signature, and an unsupported PCS.
        let mut lying = good.clone();
        lying[36..40].copy_from_slice(b"nope");
        assert!(DisplayTransform::for_profile(&lying).is_none());
        let mut lying = good.clone();
        lying[20..24].copy_from_slice(b"CMYK");
        assert!(DisplayTransform::for_profile(&lying).is_none());

        // The fallback this all exists for: refusal is `None`, and `None`
        // is the value `load_output_icc` turns into "remove the stale cube,
        // keep the parametric path" — never a partially baked cube. Assert
        // the shape here: every refused variant above is `None`, and the
        // honest control still bakes a full cube, so the two answers are
        // distinguishable by the caller.
        let honest = DisplayTransform::for_profile(&good).expect("the honest profile");
        assert_eq!(honest.lut().len(), LUT_SIZE * LUT_SIZE * LUT_SIZE);
        assert!(honest.lut().iter().all(|entry| entry
            .iter()
            .all(|v| v.is_finite() && (0.0..=1.0).contains(v))));
    }

    /// A well-formed `vcgt` calibration table: three channels, four 16-bit
    /// entries, at the offset-20 layout most writers use, every channel
    /// reaching full scale.
    fn vcgt_table() -> Vec<u8> {
        let mut tag = Vec::new();
        tag.extend_from_slice(b"vcgt");
        tag.extend_from_slice(&0u32.to_be_bytes());
        tag.extend_from_slice(&0u32.to_be_bytes());
        tag.extend_from_slice(&3u16.to_be_bytes());
        tag.extend_from_slice(&4u16.to_be_bytes());
        tag.extend_from_slice(&2u16.to_be_bytes());
        tag.extend_from_slice(&0u16.to_be_bytes());
        for channel in 0..3u16 {
            for entry in [0u16, 10_000, 20_000, 65_535] {
                tag.extend_from_slice(&entry.saturating_add(channel).to_be_bytes());
            }
        }
        tag
    }

    /// Both halves of a profile are refused together. A profile with a device
    /// space this reader does not consume is refused by the transform *and* by
    /// the calibration reader, even when the file behind it is otherwise
    /// sound: reading one half on its own would program a `vcgt` ramp for a
    /// display whose transform was dropped, leaving the screen in a state the
    /// user did not ask for and cannot see the reason for.
    #[test]
    fn color_management_refuses_both_halves_of_a_non_rgb_profile() {
        let honest = profile_with_tags(&SRGB_D50, &srgb_curve(), &[(b"vcgt", vcgt_table())]);
        assert!(DisplayTransform::for_profile(&honest).is_some());
        assert!(
            super::vcgt(&honest).is_some(),
            "the fixture carries a whole calibration table"
        );

        for device in [b"CMYK", b"GRAY", b"Lab ", b"XYZ "] {
            let mut lying = honest.clone();
            lying[16..20].copy_from_slice(device);
            assert!(
                DisplayTransform::for_profile(&lying).is_none(),
                "a {device:?} device space must not yield a cube"
            );
            assert!(
                super::vcgt(&lying).is_none(),
                "a {device:?} device space must not yield a calibration ramp either"
            );
        }
        // The other two header fields the gate checks, on the same file.
        for (range, value) in [(36..40, b"nope"), (20..24, b"CMYK")] {
            let mut lying = honest.clone();
            lying[range].copy_from_slice(value);
            assert!(DisplayTransform::for_profile(&lying).is_none());
            assert!(super::vcgt(&lying).is_none());
        }
    }

    /// Every prefix of a display profile is refused or read whole — never read
    /// past the end, never a panic. A panic here is a compositor crash caused
    /// by a file on disk, which no profile may do; the calibration reader gets
    /// the same prefixes because it reads the same header and the same
    /// directory.
    #[test]
    fn color_management_never_panics_on_a_truncated_profile() {
        let good = profile_with_tags(&SRGB_D50, &srgb_curve(), &[(b"vcgt", vcgt_table())]);
        assert!(DisplayTransform::for_profile(&good).is_some());
        for len in 0..good.len() {
            let prefix = &good[..len];
            let parsed = std::panic::catch_unwind(|| DisplayTransform::for_profile(prefix));
            assert!(
                parsed.is_ok(),
                "for_profile panicked on a {len}-byte prefix"
            );
            let ramp = std::panic::catch_unwind(|| super::vcgt(prefix));
            assert!(ramp.is_ok(), "vcgt panicked on a {len}-byte prefix");
        }
    }
}
