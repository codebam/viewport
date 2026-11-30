// SPDX-License-Identifier: GPL-3.0-or-later
//
// LUT-described ICC display transform pipelines (mft1, mft2, mBA , mAB , mpet)
// and stage-by-stage inversion for A2B/D2B profiles.

use super::binary::{be_f32, be_i32, be_u16, be_u32};
use super::{
    curve_tag_samples, determinant, finite_clamp, invert, mul_vec, Mat3, Pcs, PcsEncoding,
    CURVE_SAMPLES,
};

// ---------------------------------------------------------------------------
// LUT-described profiles
// ---------------------------------------------------------------------------
//
// A matrix-shaper profile is not the only way to say what a display does. A
// LUT profile stores the transform as tables: per-channel curves, a 3D CLUT
// that mixes the channels, and sometimes a matrix. When the profile carries a
// `B2A` (v2 and v4) or `B2D` (v4 float) tag, it already runs PCS to device and
// is read forwards; when it carries only an `A2B` or `D2B` (device to PCS)
// tag, the stages are inverted in reverse order at bake time. The five tag
// types this reads (`mft1`, `mft2`, `mBA `, `mAB `, `mpet`) all decompose into
// the same three stage kinds.
//
// The reference for every layout and every evaluation rule below is LittleCMS
// 2.19, the same engine the matrix path is cross-checked against: the stage
// order, tetrahedral CLUT interpolation (and trilinear when a 16-bit/8-bit
// `B2A` CLUT is indexed in Lab), the 1.15 fixed-point XYZ and v2/v4 Lab PCS
// encodings, and the segmented-curve formulas are its behaviour, read out of
// its source rather than guessed from the specification's prose.

/// The most entries one CLUT may hold. 255 points per dimension is legal ICC
/// and would be half a gigabyte of f64; real display LUTs are 17³ to 65³, and
/// this cap (about 87³ uniform) leaves every real profile room while a corrupt
/// grid cannot allocate without bound.
const CLUT_ENTRY_CAP: usize = 1 << 21;

/// The most segments one segmented curve may carry, and the most samples across
/// them — a real curve has one to three segments; these bound a corrupt count.
const SEGMENT_CAP: usize = 1024;
const SEGMENT_SAMPLE_CAP: usize = 1 << 16;

/// The most CLUT-bearing stages one MPE pipeline may carry. A real display
/// profile has one; the position-table format would allow a chain of 256,
/// and in an inverted (`D2B`) chain every stage multiplies the bake: a CLUT
/// whose output range the incoming PCS never reaches puts every vertex on
/// the bounded bisection fallback, and a few hundred such stages is minutes
/// of solving out of a file kilobytes long. Four is two to four times the
/// wildest pipeline a profiler writes.
const PIPELINE_CLUT_CAP: usize = 4;

/// The sentinels LittleCMS uses for the open ends of a segmented curve's
/// domain. They are finite float32 values, not infinities, and the sampled
/// interpolation below divides in float32 exactly as it does — a first
/// segment that is sampled rather than formula is degenerate there (its whole
/// domain reads as one sample), and matching that is matching the engine.
const SEG_MINUS_INF: f32 = -1e22;
const SEG_PLUS_INF: f32 = 1e22;

/// A forward curve: encoded in, encoded out, no inverse asked of it. Unlike
/// [`Curve`] it need not be monotone — a LUT's curves may bend backwards where
/// the gamut mapping needs them to.
enum Table {
    /// Samples evenly spaced over [0, 1].
    Uniform(Vec<f64>),
    /// A v4 segmented curve (`curf`): pieces over breakpoint-delimited ranges.
    Segmented(Vec<Segment>),
}

struct Segment {
    x0: f32,
    x1: f32,
    kind: SegmentKind,
}

enum SegmentKind {
    /// Samples evenly spaced over [x0, x1]; the first is the curve's value at
    /// x0, implicit in the file and filled from the preceding segment.
    Sampled(Vec<f64>),
    /// One of the three segmented formula types, evaluated exactly.
    Formula { kind: u16, params: Vec<f64> },
}

impl Table {
    fn uniform(samples: Vec<f64>) -> Option<Self> {
        if samples.len() < 2 || samples.iter().any(|value| !value.is_finite()) {
            return None;
        }
        Some(Self::Uniform(samples))
    }

    fn eval(&self, x: f64) -> f64 {
        match self {
            Self::Uniform(samples) => {
                let at = x.clamp(0.0, 1.0) * (samples.len() - 1) as f64;
                let index = (at.floor() as usize).min(samples.len() - 2);
                let fraction = at - index as f64;
                samples[index] * (1.0 - fraction) + samples[index + 1] * fraction
            }
            Self::Segmented(segments) => {
                // LittleCMS walks the segments backwards and takes the first
                // whose range is (x0, x1] — a breakpoint belongs to the piece
                // below it.
                for segment in segments.iter().rev() {
                    if x > f64::from(segment.x0) && x <= f64::from(segment.x1) {
                        return match &segment.kind {
                            SegmentKind::Sampled(samples) => {
                                let span = segment.x1 - segment.x0;
                                let at = ((x - f64::from(segment.x0)) as f32) / span;
                                let at = f64::from(at.clamp(0.0, 1.0)) * (samples.len() - 1) as f64;
                                let index = (at.floor() as usize).min(samples.len() - 2);
                                let fraction = at - index as f64;
                                samples[index] * (1.0 - fraction) + samples[index + 1] * fraction
                            }
                            SegmentKind::Formula { kind, params } => {
                                segment_formula(*kind, params, x)
                            }
                        };
                    }
                }
                f64::from(SEG_MINUS_INF)
            }
        }
    }
}

/// The three segmented-curve formula types, as LittleCMS evaluates them (its
/// internal types 6, 7 and 8; the file stores 0, 1 and 2).
fn segment_formula(kind: u16, p: &[f64], x: f64) -> f64 {
    match kind {
        // Y = (a·X + b)^g + c, with the gamma-1 and negative-base special cases.
        6 => {
            let e = p[1] * x + p[2];
            if p[0] == 1.0 {
                e + p[3]
            } else if e < 0.0 {
                p[3]
            } else {
                e.powf(p[0]) + p[3]
            }
        }
        // Y = a·log10(b·X^g + c) + d.
        7 => {
            let e = p[2] * x.powf(p[0]) + p[3];
            if e <= 0.0 {
                p[4]
            } else {
                p[1] * e.log10() + p[4]
            }
        }
        // Y = a·b^(c·X + d) + e.
        8 => p[0] * p[1].powf(p[2] * x + p[3]) + p[4],
        _ => 0.0,
    }
}

/// A 3-in 3-out CLUT. The table is laid out the way ICC lays it out — the first
/// input channel slowest, the last fastest, three output channels per node —
/// which is the opposite end of the cube from the renderer's texture order;
/// the bake reconciles them by sampling [`DisplayTransform::map`].
struct Clut {
    grid: [usize; 3],
    table: Vec<f64>,
}

impl Clut {
    fn new(grid: [usize; 3], table: Vec<f64>) -> Option<Self> {
        if grid.iter().any(|&points| points < 2) {
            return None;
        }
        let entries = grid[0]
            .checked_mul(grid[1])?
            .checked_mul(grid[2])?
            .checked_mul(3)?;
        if entries > CLUT_ENTRY_CAP || table.len() != entries {
            return None;
        }
        if table.iter().any(|value| !value.is_finite()) {
            return None;
        }
        Some(Self { grid, table })
    }

    /// Tetrahedral interpolation (Sakamoto), the default LittleCMS uses for a
    /// 3D CLUT. The six tetrahedra partition the cell by the ordering of the
    /// three fractional coordinates; within each, the answer is affine, so the
    /// four node differences below reproduce it exactly.
    pub(super) fn eval(&self, input: [f64; 3]) -> [f64; 3] {
        self.eval_with_jacobian(input).0
    }

    /// Evaluate the tetrahedral interpolant and its exact local Jacobian
    /// `∂output / ∂input` inside the active tetrahedron.
    fn eval_with_jacobian(&self, input: [f64; 3]) -> ([f64; 3], Mat3) {
        let domain = [
            (self.grid[0] - 1) as f64,
            (self.grid[1] - 1) as f64,
            (self.grid[2] - 1) as f64,
        ];
        let clamped = [
            input[0].clamp(0.0, 1.0),
            input[1].clamp(0.0, 1.0),
            input[2].clamp(0.0, 1.0),
        ];
        let scaled = [
            clamped[0] * domain[0],
            clamped[1] * domain[1],
            clamped[2] * domain[2],
        ];
        let base = [
            (scaled[0].floor() as usize).min(self.grid[0] - 2),
            (scaled[1].floor() as usize).min(self.grid[1] - 2),
            (scaled[2].floor() as usize).min(self.grid[2] - 2),
        ];
        let (rx, ry, rz) = (
            scaled[0] - base[0] as f64,
            scaled[1] - base[1] as f64,
            scaled[2] - base[2] as f64,
        );
        let stride = [self.grid[1] * self.grid[2] * 3, self.grid[2] * 3, 3];
        let lo = [
            base[0] * stride[0],
            base[1] * stride[1],
            base[2] * stride[2],
        ];
        let hi = [lo[0] + stride[0], lo[1] + stride[1], lo[2] + stride[2]];
        let node = |x: usize, y: usize, z: usize, channel: usize| self.table[x + y + z + channel];
        let mut out = [0.0; 3];
        let mut jacobian = [[0.0; 3]; 3];
        for channel in 0..3 {
            let c0 = node(lo[0], lo[1], lo[2], channel);
            let (c1, c2, c3) = if rx >= ry && ry >= rz {
                (
                    node(hi[0], lo[1], lo[2], channel) - c0,
                    node(hi[0], hi[1], lo[2], channel) - node(hi[0], lo[1], lo[2], channel),
                    node(hi[0], hi[1], hi[2], channel) - node(hi[0], hi[1], lo[2], channel),
                )
            } else if rx >= rz && rz >= ry {
                (
                    node(hi[0], lo[1], lo[2], channel) - c0,
                    node(hi[0], hi[1], hi[2], channel) - node(hi[0], lo[1], hi[2], channel),
                    node(hi[0], lo[1], hi[2], channel) - node(hi[0], lo[1], lo[2], channel),
                )
            } else if rz >= rx && rx >= ry {
                (
                    node(hi[0], lo[1], hi[2], channel) - node(lo[0], lo[1], hi[2], channel),
                    node(hi[0], hi[1], hi[2], channel) - node(hi[0], lo[1], hi[2], channel),
                    node(lo[0], lo[1], hi[2], channel) - c0,
                )
            } else if ry >= rx && rx >= rz {
                (
                    node(hi[0], hi[1], lo[2], channel) - node(lo[0], hi[1], lo[2], channel),
                    node(lo[0], hi[1], lo[2], channel) - c0,
                    node(hi[0], hi[1], hi[2], channel) - node(hi[0], hi[1], lo[2], channel),
                )
            } else if ry >= rz && rz >= rx {
                (
                    node(hi[0], hi[1], hi[2], channel) - node(lo[0], hi[1], hi[2], channel),
                    node(lo[0], hi[1], lo[2], channel) - c0,
                    node(lo[0], hi[1], hi[2], channel) - node(lo[0], hi[1], lo[2], channel),
                )
            } else {
                (
                    node(hi[0], hi[1], hi[2], channel) - node(lo[0], hi[1], hi[2], channel),
                    node(lo[0], hi[1], hi[2], channel) - node(lo[0], lo[1], hi[2], channel),
                    node(lo[0], lo[1], hi[2], channel) - c0,
                )
            };
            out[channel] = c0 + c1 * rx + c2 * ry + c3 * rz;
            jacobian[channel] = [c1 * domain[0], c2 * domain[1], c3 * domain[2]];
        }
        (out, jacobian)
    }

    /// Trilinear interpolation: LittleCMS switches to this (`cmsio1.c:623`)
    /// when a 16-bit or 8-bit `B2A` CLUT is indexed in Lab space.
    fn eval_trilinear(&self, input: [f64; 3]) -> [f64; 3] {
        let domain = [
            (self.grid[0] - 1) as f64,
            (self.grid[1] - 1) as f64,
            (self.grid[2] - 1) as f64,
        ];
        let clamped = [
            input[0].clamp(0.0, 1.0),
            input[1].clamp(0.0, 1.0),
            input[2].clamp(0.0, 1.0),
        ];
        let scaled = [
            clamped[0] * domain[0],
            clamped[1] * domain[1],
            clamped[2] * domain[2],
        ];
        let base = [
            (scaled[0].floor() as usize).min(self.grid[0] - 2),
            (scaled[1].floor() as usize).min(self.grid[1] - 2),
            (scaled[2].floor() as usize).min(self.grid[2] - 2),
        ];
        let (rx, ry, rz) = (
            scaled[0] - base[0] as f64,
            scaled[1] - base[1] as f64,
            scaled[2] - base[2] as f64,
        );
        let stride = [self.grid[1] * self.grid[2] * 3, self.grid[2] * 3, 3];
        let lo = [
            base[0] * stride[0],
            base[1] * stride[1],
            base[2] * stride[2],
        ];
        let hi = [lo[0] + stride[0], lo[1] + stride[1], lo[2] + stride[2]];
        let node = |x: usize, y: usize, z: usize, channel: usize| self.table[x + y + z + channel];
        let lerp = |t: f64, a: f64, b: f64| a + (b - a) * t;
        let mut out = [0.0; 3];
        for (channel, out_value) in out.iter_mut().enumerate() {
            let d000 = node(lo[0], lo[1], lo[2], channel);
            let d001 = node(lo[0], lo[1], hi[2], channel);
            let d010 = node(lo[0], hi[1], lo[2], channel);
            let d011 = node(lo[0], hi[1], hi[2], channel);
            let d100 = node(hi[0], lo[1], lo[2], channel);
            let d101 = node(hi[0], lo[1], hi[2], channel);
            let d110 = node(hi[0], hi[1], lo[2], channel);
            let d111 = node(hi[0], hi[1], hi[2], channel);
            let dx00 = lerp(rx, d000, d100);
            let dx01 = lerp(rx, d001, d101);
            let dx10 = lerp(rx, d010, d110);
            let dx11 = lerp(rx, d011, d111);
            let dxy0 = lerp(ry, dx00, dx10);
            let dxy1 = lerp(ry, dx01, dx11);
            *out_value = lerp(rz, dxy0, dxy1);
        }
        out
    }

    /// Test all six affine tetrahedra inside `cell` for an exact preimage of
    /// `target`. Because the Sakamoto interpolant is linear on each
    /// tetrahedron, any in-cell root is given in closed form by a 3×3 solve.
    fn try_solve_cell(&self, cell: [usize; 3], target: [f64; 3]) -> Option<[f64; 3]> {
        let stride = [self.grid[1] * self.grid[2] * 3, self.grid[2] * 3, 3];
        let lo = [
            cell[0] * stride[0],
            cell[1] * stride[1],
            cell[2] * stride[2],
        ];
        let hi = [lo[0] + stride[0], lo[1] + stride[1], lo[2] + stride[2]];
        let node = |x: usize, y: usize, z: usize| -> [f64; 3] {
            let at = x + y + z;
            [self.table[at], self.table[at + 1], self.table[at + 2]]
        };
        let n000 = node(lo[0], lo[1], lo[2]);
        let n001 = node(lo[0], lo[1], hi[2]);
        let n010 = node(lo[0], hi[1], lo[2]);
        let n011 = node(lo[0], hi[1], hi[2]);
        let n100 = node(hi[0], lo[1], lo[2]);
        let n101 = node(hi[0], lo[1], hi[2]);
        let n110 = node(hi[0], hi[1], lo[2]);
        let n111 = node(hi[0], hi[1], hi[2]);
        let sub = |a: [f64; 3], b: [f64; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
        let rhs = sub(target, n000);
        struct Tetrahedron {
            c1: [f64; 3],
            c2: [f64; 3],
            c3: [f64; 3],
            order_ok: fn(f64, f64, f64) -> bool,
        }
        let tetrahedra = [
            Tetrahedron {
                c1: sub(n100, n000),
                c2: sub(n110, n100),
                c3: sub(n111, n110),
                order_ok: |rx, ry, rz| rx >= ry - 1e-7 && ry >= rz - 1e-7,
            },
            Tetrahedron {
                c1: sub(n100, n000),
                c2: sub(n111, n101),
                c3: sub(n101, n100),
                order_ok: |rx, ry, rz| rx >= rz - 1e-7 && rz >= ry - 1e-7,
            },
            Tetrahedron {
                c1: sub(n101, n001),
                c2: sub(n111, n101),
                c3: sub(n001, n000),
                order_ok: |rx, ry, rz| rz >= rx - 1e-7 && rx >= ry - 1e-7,
            },
            Tetrahedron {
                c1: sub(n110, n010),
                c2: sub(n010, n000),
                c3: sub(n111, n110),
                order_ok: |rx, ry, rz| ry >= rx - 1e-7 && rx >= rz - 1e-7,
            },
            Tetrahedron {
                c1: sub(n111, n011),
                c2: sub(n010, n000),
                c3: sub(n011, n010),
                order_ok: |rx, ry, rz| ry >= rz - 1e-7 && rz >= rx - 1e-7,
            },
            Tetrahedron {
                c1: sub(n111, n011),
                c2: sub(n011, n001),
                c3: sub(n001, n000),
                order_ok: |rx, ry, rz| rz >= ry - 1e-7 && ry >= rx - 1e-7,
            },
        ];
        let domain = [
            (self.grid[0] - 1) as f64,
            (self.grid[1] - 1) as f64,
            (self.grid[2] - 1) as f64,
        ];
        for tet in tetrahedra {
            let (c1, c2, c3, order_ok) = (tet.c1, tet.c2, tet.c3, tet.order_ok);
            let mat = [
                [c1[0], c2[0], c3[0]],
                [c1[1], c2[1], c3[1]],
                [c1[2], c2[2], c3[2]],
            ];
            let Some(inv) = invert(&mat) else {
                continue;
            };
            let r = mul_vec(&inv, &rhs);
            if r.iter().all(|&v| (-1e-7..=1.0 + 1e-7).contains(&v)) && order_ok(r[0], r[1], r[2]) {
                let candidate = [
                    (cell[0] as f64 + r[0].clamp(0.0, 1.0)) / domain[0],
                    (cell[1] as f64 + r[1].clamp(0.0, 1.0)) / domain[1],
                    (cell[2] as f64 + r[2].clamp(0.0, 1.0)) / domain[2],
                ];
                let fx = self.eval(candidate);
                let err = sq_dist(fx, target);
                if err <= 1e-14 {
                    return Some(candidate);
                }
            }
        }
        None
    }
}

fn sq_dist(a: [f64; 3], b: [f64; 3]) -> f64 {
    let (dx, dy, dz) = (a[0] - b[0], a[1] - b[1], a[2] - b[2]);
    dx * dx + dy * dy + dz * dz
}

/// One processing element of a LUT. Every stage is 3-in 3-out: the profile is
/// RGB and the PCS is XYZ or Lab, and anything else is refused at parse time.
enum Stage {
    Curves([Table; 3]),
    Matrix(Mat3, [f64; 3]),
    Clut(Clut),
}

/// A PCS → device transform as an ordered list of stages.
pub(super) struct LutPipeline {
    stages: Vec<Stage>,
    /// True for the v4 float (MPE) types, which carry full-precision values
    /// between stages; the 16-bit types quantize at every stage boundary, so
    /// their values are clamped there the way a u16 pipeline clamps them.
    float: bool,
    /// True when LittleCMS switches a 16-bit/8-bit `B2A` CLUT to trilinear
    /// interpolation because Lab is its indexer space.
    trilinear: bool,
    /// How the PCS triple is encoded before it meets the first stage.
    pub(super) pcs_encoding: PcsEncoding,
}

impl LutPipeline {
    pub(super) fn eval(&self, input: [f64; 3]) -> [f64; 3] {
        let mut value = input;
        for stage in &self.stages {
            value = match stage {
                Stage::Curves(curves) => [
                    curves[0].eval(value[0]),
                    curves[1].eval(value[1]),
                    curves[2].eval(value[2]),
                ],
                Stage::Matrix(matrix, offset) => {
                    let mixed = mul_vec(matrix, &value);
                    [
                        mixed[0] + offset[0],
                        mixed[1] + offset[1],
                        mixed[2] + offset[2],
                    ]
                }
                Stage::Clut(clut) => {
                    if self.trilinear {
                        clut.eval_trilinear(value)
                    } else {
                        clut.eval(value)
                    }
                }
            };
            if !self.float {
                value = [
                    finite_clamp(value[0]),
                    finite_clamp(value[1]),
                    finite_clamp(value[2]),
                ];
            }
        }
        value
    }
}

/// An inverted 1D curve from an `A2B`/`D2B` pipeline. Uniform tables invert on
/// their original knots without resampling; segmented curves bracket on a
/// monotone sample table over `[0, 1]` and refine on the underlying segments.
enum InvertedTable {
    Uniform(Vec<f64>),
    Segmented { table: Table, samples: Vec<f64> },
}

impl InvertedTable {
    fn from_table(table: Table) -> Result<Self, &'static str> {
        match table {
            Table::Uniform(samples) => {
                validate_monotone_samples(&samples)?;
                Ok(Self::Uniform(samples))
            }
            Table::Segmented(segments) => {
                let table = Table::Segmented(segments);
                let samples: Vec<f64> = (0..CURVE_SAMPLES)
                    .map(|i| table.eval(i as f64 / (CURVE_SAMPLES - 1) as f64))
                    .collect();
                validate_monotone_samples(&samples)?;
                Ok(Self::Segmented { table, samples })
            }
        }
    }

    fn invert(&self, y: f64) -> f64 {
        if !y.is_finite() {
            return 0.0;
        }
        match self {
            Self::Uniform(samples) => invert_sample_slice(samples, y),
            Self::Segmented { table, samples } => {
                let first = samples[0];
                let last = samples[CURVE_SAMPLES - 1];
                if y <= first {
                    if let Table::Segmented(segments) = table {
                        if let Some(x) = segments
                            .first()
                            .and_then(|seg| invert_open_formula(&seg.kind, y))
                        {
                            return x.min(0.0);
                        }
                    }
                    return 0.0;
                }
                if y >= last {
                    if let Table::Segmented(segments) = table {
                        if let Some(x) = segments
                            .last()
                            .and_then(|seg| invert_open_formula(&seg.kind, y))
                        {
                            return x.max(1.0);
                        }
                    }
                    return 1.0;
                }
                let mut low = 0usize;
                let mut high = CURVE_SAMPLES - 1;
                while high - low > 1 {
                    let mid = (low + high) / 2;
                    if samples[mid] <= y {
                        low = mid;
                    } else {
                        high = mid;
                    }
                }
                let scale = 1.0 / (CURVE_SAMPLES - 1) as f64;
                let mut x_lo = low as f64 * scale;
                let mut x_hi = high as f64 * scale;
                let mut f_lo = samples[low] - y;
                let mut f_hi = samples[high] - y;
                let mut x = if f_hi > f_lo {
                    (x_lo + (x_hi - x_lo) * (-f_lo / (f_hi - f_lo))).clamp(x_lo, x_hi)
                } else {
                    0.5 * (x_lo + x_hi)
                };
                for _ in 0..8 {
                    let fx = table.eval(x) - y;
                    if fx.abs() <= 1e-12 || (x_hi - x_lo) <= 1e-12 {
                        break;
                    }
                    if fx <= 0.0 {
                        x_lo = x;
                        f_lo = fx;
                    } else {
                        x_hi = x;
                        f_hi = fx;
                    }
                    x = if (f_hi - f_lo).abs() > 1e-15 {
                        let secant = x_lo - f_lo * (x_hi - x_lo) / (f_hi - f_lo);
                        if secant > x_lo + 0.1 * (x_hi - x_lo)
                            && secant < x_hi - 0.1 * (x_hi - x_lo)
                        {
                            secant
                        } else {
                            0.5 * (x_lo + x_hi)
                        }
                    } else {
                        0.5 * (x_lo + x_hi)
                    };
                }
                x.clamp(0.0, 1.0)
            }
        }
    }
}

fn validate_monotone_samples(samples: &[f64]) -> Result<(), &'static str> {
    if samples.len() < 2 || samples.iter().any(|v| !v.is_finite()) {
        return Err("A2B curve has fewer than two finite samples");
    }
    for pair in samples.windows(2) {
        if pair[1] + 1e-6 < pair[0] {
            return Err("A2B curve is non-monotone and cannot be inverted");
        }
    }
    let first = samples[0];
    let last = *samples.last().unwrap();
    if last - first < 0.05 {
        return Err("A2B curve has insufficient span to invert");
    }
    Ok(())
}

fn invert_sample_slice(samples: &[f64], y: f64) -> f64 {
    let last_idx = samples.len() - 1;
    if y <= samples[0] {
        return 0.0;
    }
    if y >= samples[last_idx] {
        return 1.0;
    }
    let mut low = 0usize;
    let mut high = last_idx;
    while high - low > 1 {
        let mid = (low + high) / 2;
        if samples[mid] <= y {
            low = mid;
        } else {
            high = mid;
        }
    }
    let low_val = samples[low];
    let high_val = samples[high];
    if high_val <= low_val {
        return low as f64 / last_idx as f64;
    }
    let fraction = ((y - low_val) / (high_val - low_val)).clamp(0.0, 1.0);
    (low as f64 + fraction) / last_idx as f64
}

fn invert_open_formula(kind: &SegmentKind, y: f64) -> Option<f64> {
    if let SegmentKind::Formula { kind: 6, params } = kind {
        let (g, a, b, c) = (params[0], params[1], params[2], params[3]);
        if !a.is_finite() || a <= 1e-9 || !g.is_finite() || g <= 0.0 {
            return None;
        }
        if g == 1.0 {
            return Some((y - c - b) / a);
        }
        if y >= c {
            return Some(((y - c).powf(1.0 / g) - b) / a);
        }
    }
    None
}

/// A validated 3D CLUT ready for PCS → device inversion via Newton on the
/// tetrahedral interpolant with bounded bisection as fallback.
struct InvertedClut {
    clut: Clut,
    origin: [f64; 3],
    inv_global_jacobian: Mat3,
    coarse_seeds: Vec<([f64; 3], [f64; 3])>,
    /// The per-channel range the CLUT's nodes cover. A target outside it
    /// has no exact preimage anywhere in the grid — the closed-form cell
    /// solves cannot hit their tolerance — so their seven cells of matrix
    /// inversions are skipped on the out-of-gamut path, which is the path
    /// every narrow-gamut display takes for the colours it cannot show.
    output_min: [f64; 3],
    output_max: [f64; 3],
}

impl InvertedClut {
    fn from_clut(clut: Clut) -> Result<Self, &'static str> {
        let [gx, gy, gz] = clut.grid;
        let (nx, ny, nz) = (gx - 1, gy - 1, gz - 1);
        let stride = [gy * gz * 3, gz * 3, 3];
        let node = |ix: usize, iy: usize, iz: usize| -> [f64; 3] {
            let at = ix * stride[0] + iy * stride[1] + iz * stride[2];
            [clut.table[at], clut.table[at + 1], clut.table[at + 2]]
        };
        let total_cells = nx * ny * nz;
        let mut global_jac = [[0.0; 3]; 3];
        let mut cell_dets = Vec::with_capacity(total_cells);
        for ix in 0..nx {
            for iy in 0..ny {
                for iz in 0..nz {
                    let n000 = node(ix, iy, iz);
                    let n100 = node(ix + 1, iy, iz);
                    let n010 = node(ix, iy + 1, iz);
                    let n001 = node(ix, iy, iz + 1);
                    let n011 = node(ix, iy + 1, iz + 1);
                    let n101 = node(ix + 1, iy, iz + 1);
                    let n110 = node(ix + 1, iy + 1, iz);
                    let n111 = node(ix + 1, iy + 1, iz + 1);
                    let mut dx = [0.0; 3];
                    let mut dy = [0.0; 3];
                    let mut dz = [0.0; 3];
                    for c in 0..3 {
                        dx[c] = ((n100[c] - n000[c]) + (n111[c] - n011[c])) * 0.5 * nx as f64;
                        dy[c] = ((n010[c] - n000[c]) + (n111[c] - n101[c])) * 0.5 * ny as f64;
                        dz[c] = ((n001[c] - n000[c]) + (n111[c] - n110[c])) * 0.5 * nz as f64;
                    }
                    let cell_jac = [
                        [dx[0], dy[0], dz[0]],
                        [dx[1], dy[1], dz[1]],
                        [dx[2], dy[2], dz[2]],
                    ];
                    for r in 0..3 {
                        for c in 0..3 {
                            global_jac[r][c] += cell_jac[r][c] / total_cells as f64;
                        }
                    }
                    cell_dets.push(determinant(&cell_jac));
                }
            }
        }
        // Every input axis must move the output and the global Jacobian must
        // be well-conditioned.
        for col in [0usize, 1, 2] {
            let norm_sq = global_jac[0][col].powi(2)
                + global_jac[1][col].powi(2)
                + global_jac[2][col].powi(2);
            if norm_sq < 0.05 * 0.05 {
                return Err("A2B CLUT axis has negligible span and cannot be inverted");
            }
        }
        let global_det = determinant(&global_jac);
        if !global_det.is_finite() || global_det.abs() < 1e-4 {
            return Err("A2B CLUT global Jacobian is singular");
        }
        let inv_global_jacobian =
            invert(&global_jac).ok_or("A2B CLUT global Jacobian cannot be inverted")?;
        let sign = global_det.signum();
        let mut aligned_cells = 0usize;
        for det in cell_dets {
            if !det.is_finite() || det * sign < -1e-5 {
                return Err("A2B CLUT folds back on itself (orientation reversal)");
            }
            if det * sign > 1e-8 {
                aligned_cells += 1;
            }
        }
        if aligned_cells * 2 < total_cells {
            return Err("A2B CLUT has too many singular cells to invert");
        }

        const SEED_STEPS: usize = 3;
        let mut coarse_seeds = Vec::with_capacity(SEED_STEPS * SEED_STEPS * SEED_STEPS);
        for i in 0..SEED_STEPS {
            for j in 0..SEED_STEPS {
                for k in 0..SEED_STEPS {
                    let x = [
                        i as f64 / (SEED_STEPS - 1) as f64,
                        j as f64 / (SEED_STEPS - 1) as f64,
                        k as f64 / (SEED_STEPS - 1) as f64,
                    ];
                    coarse_seeds.push((x, clut.eval(x)));
                }
            }
        }
        let origin = clut.eval([0.0, 0.0, 0.0]);
        let mut output_min = [f64::INFINITY; 3];
        let mut output_max = [f64::NEG_INFINITY; 3];
        let (nodes, _) = clut.table.as_chunks::<3>();
        for node in nodes {
            for channel in 0..3 {
                output_min[channel] = output_min[channel].min(node[channel]);
                output_max[channel] = output_max[channel].max(node[channel]);
            }
        }
        Ok(Self {
            clut,
            origin,
            inv_global_jacobian,
            coarse_seeds,
            output_min,
            output_max,
        })
    }

    fn invert(&self, target: [f64; 3]) -> [f64; 3] {
        if !target.iter().all(|v| v.is_finite()) {
            return [0.0; 3];
        }
        let domain = [
            (self.clut.grid[0] - 1) as f64,
            (self.clut.grid[1] - 1) as f64,
            (self.clut.grid[2] - 1) as f64,
        ];
        let cell_of = |x: [f64; 3]| -> [usize; 3] {
            [
                ((x[0].clamp(0.0, 1.0) * domain[0]).floor() as usize).min(self.clut.grid[0] - 2),
                ((x[1].clamp(0.0, 1.0) * domain[1]).floor() as usize).min(self.clut.grid[1] - 2),
                ((x[2].clamp(0.0, 1.0) * domain[2]).floor() as usize).min(self.clut.grid[2] - 2),
            ]
        };

        // Seed from the global affine inverse and, when not already close,
        // the 3³ coarse grid.
        let delta0 = [
            target[0] - self.origin[0],
            target[1] - self.origin[1],
            target[2] - self.origin[2],
        ];
        let affine_guess = mul_vec(&self.inv_global_jacobian, &delta0);
        let mut x = [
            finite_clamp(affine_guess[0]),
            finite_clamp(affine_guess[1]),
            finite_clamp(affine_guess[2]),
        ];
        let mut best_err = sq_dist(self.clut.eval(x), target);
        if best_err > 1e-4 {
            for &(seed_x, seed_fx) in &self.coarse_seeds {
                let err = sq_dist(seed_fx, target);
                if err < best_err {
                    best_err = err;
                    x = seed_x;
                }
            }
        }

        // Newton iteration on the piecewise-affine tetrahedral interpolant.
        // Because the interpolant is exact affine inside each tetrahedron,
        // a step that stays inside the target tetrahedron lands on the exact
        // root in one solve.
        for _ in 0..10 {
            if best_err <= 1e-14 {
                return x;
            }
            let (fx, jac) = self.clut.eval_with_jacobian(x);
            let err = sq_dist(fx, target);
            if err < best_err {
                best_err = err;
            }
            if best_err <= 1e-14 {
                return x;
            }
            let residual = [fx[0] - target[0], fx[1] - target[1], fx[2] - target[2]];
            let inv_jac = invert(&jac).unwrap_or(self.inv_global_jacobian);
            let step = mul_vec(&inv_jac, &residual);
            let mut improved = false;
            for alpha in [1.0, 0.5, 0.25, 0.125] {
                let candidate = [
                    finite_clamp(x[0] - alpha * step[0]),
                    finite_clamp(x[1] - alpha * step[1]),
                    finite_clamp(x[2] - alpha * step[2]),
                ];
                let cand_err = sq_dist(self.clut.eval(candidate), target);
                if cand_err + 1e-16 < best_err {
                    x = candidate;
                    best_err = cand_err;
                    improved = true;
                    break;
                }
            }
            if !improved {
                break;
            }
        }

        if best_err <= 1e-9 {
            return x;
        }

        // If Newton stalled on a crease between tetrahedra, check the current
        // cell and its six face-adjacent neighbors in closed form — unless
        // the target is outside the range every node covers, where no cell
        // solve can hit its tolerance and the bisection below is the whole
        // answer.
        let target_in_range = (0..3).all(|channel| {
            target[channel] >= self.output_min[channel] - 1e-6
                && target[channel] <= self.output_max[channel] + 1e-6
        });
        if target_in_range {
            let center = cell_of(x);
            for (dx, dy, dz) in [
                (0, 0, 0),
                (-1, 0, 0),
                (1, 0, 0),
                (0, -1, 0),
                (0, 1, 0),
                (0, 0, -1),
                (0, 0, 1),
            ] {
                let (ix, iy, iz) = (
                    center[0] as isize + dx,
                    center[1] as isize + dy,
                    center[2] as isize + dz,
                );
                if ix >= 0
                    && (ix as usize) < self.clut.grid[0] - 1
                    && iy >= 0
                    && (iy as usize) < self.clut.grid[1] - 1
                    && iz >= 0
                    && (iz as usize) < self.clut.grid[2] - 1
                {
                    if let Some(exact) = self
                        .clut
                        .try_solve_cell([ix as usize, iy as usize, iz as usize], target)
                    {
                        return exact;
                    }
                }
            }
        }

        // Bounded bisection and boundary-projected Gauss-Newton fallback for
        // out-of-gamut PCS values, clamping deterministically to [0, 1]³.
        let mut step_size = 0.25;
        for round in 0..10 {
            if round < 4 {
                let (fx, jac) = self.clut.eval_with_jacobian(x);
                let residual = [fx[0] - target[0], fx[1] - target[1], fx[2] - target[2]];
                if let Some(proj_step) = boundary_projected_step(&jac, &residual, x) {
                    for alpha in [1.0, 0.5, 0.25] {
                        let candidate = [
                            finite_clamp(x[0] + alpha * proj_step[0]),
                            finite_clamp(x[1] + alpha * proj_step[1]),
                            finite_clamp(x[2] + alpha * proj_step[2]),
                        ];
                        let cand_err = sq_dist(self.clut.eval(candidate), target);
                        if cand_err < best_err {
                            x = candidate;
                            best_err = cand_err;
                            break;
                        }
                    }
                }
            }
            for axis in 0..3 {
                for dir in [-1.0, 1.0] {
                    let mut candidate = x;
                    candidate[axis] = finite_clamp(x[axis] + dir * step_size);
                    let cand_err = sq_dist(self.clut.eval(candidate), target);
                    if cand_err < best_err {
                        x = candidate;
                        best_err = cand_err;
                    }
                }
            }
            if best_err <= 1e-9 {
                break;
            }
            step_size *= 0.5;
        }
        [finite_clamp(x[0]), finite_clamp(x[1]), finite_clamp(x[2])]
    }
}

/// Solve a Gauss-Newton step `JᵀJ δ = -Jᵀr` with active-set pinning on any
/// coordinate already sitting on a face of `[0, 1]³` whose gradient pushes
/// outward, so out-of-gamut targets slide smoothly to the closest point on the
/// device gamut boundary.
fn boundary_projected_step(jac: &Mat3, residual: &[f64; 3], x: [f64; 3]) -> Option<[f64; 3]> {
    let mut grad = [0.0; 3];
    let mut jtj = [[0.0; 3]; 3];
    for i in 0..3 {
        grad[i] = jac[0][i] * residual[0] + jac[1][i] * residual[1] + jac[2][i] * residual[2];
        for j in 0..3 {
            jtj[i][j] = jac[0][i] * jac[0][j] + jac[1][i] * jac[1][j] + jac[2][i] * jac[2][j];
        }
        jtj[i][i] += 1e-9;
    }
    for c in 0..3 {
        let pinned_low = x[c] <= 1e-7 && grad[c] >= 0.0;
        let pinned_high = x[c] >= 1.0 - 1e-7 && grad[c] <= 0.0;
        if pinned_low || pinned_high {
            grad[c] = 0.0;
            jtj[c] = [0.0; 3];
            for row in &mut jtj {
                row[c] = 0.0;
            }
            jtj[c][c] = 1.0;
        }
    }
    let inv_jtj = invert(&jtj)?;
    Some(mul_vec(&inv_jtj, &[-grad[0], -grad[1], -grad[2]]))
}

enum InvertedStage {
    Curves([InvertedTable; 3]),
    Matrix(Mat3, [f64; 3]),
    Clut(InvertedClut),
}

pub(super) struct InvertedLutPipeline {
    /// Stages in reverse (PCS → device) evaluation order.
    stages: Vec<InvertedStage>,
    float: bool,
    pub(super) pcs_encoding: PcsEncoding,
}

impl InvertedLutPipeline {
    pub(super) fn from_forward(forward: LutPipeline) -> Result<Self, &'static str> {
        let mut stages = Vec::with_capacity(forward.stages.len());
        for stage in forward.stages.into_iter().rev() {
            let inverted = match stage {
                Stage::Curves([c0, c1, c2]) => InvertedStage::Curves([
                    InvertedTable::from_table(c0)?,
                    InvertedTable::from_table(c1)?,
                    InvertedTable::from_table(c2)?,
                ]),
                Stage::Matrix(matrix, offset) => {
                    let inv_matrix = invert(&matrix)
                        .ok_or("A2B matrix stage is singular and cannot be inverted")?;
                    let inv_offset = mul_vec(&inv_matrix, &[-offset[0], -offset[1], -offset[2]]);
                    InvertedStage::Matrix(inv_matrix, inv_offset)
                }
                Stage::Clut(clut) => InvertedStage::Clut(InvertedClut::from_clut(clut)?),
            };
            stages.push(inverted);
        }
        Ok(Self {
            stages,
            float: forward.float,
            pcs_encoding: forward.pcs_encoding,
        })
    }

    pub(super) fn eval(&self, input: [f64; 3]) -> [f64; 3] {
        let mut value = input;
        if !self.float {
            value = [
                finite_clamp(value[0]),
                finite_clamp(value[1]),
                finite_clamp(value[2]),
            ];
        }
        for stage in &self.stages {
            value = match stage {
                InvertedStage::Curves(curves) => [
                    curves[0].invert(value[0]),
                    curves[1].invert(value[1]),
                    curves[2].invert(value[2]),
                ],
                InvertedStage::Matrix(inv_matrix, inv_offset) => {
                    let mixed = mul_vec(inv_matrix, &value);
                    [
                        mixed[0] + inv_offset[0],
                        mixed[1] + inv_offset[1],
                        mixed[2] + inv_offset[2],
                    ]
                }
                InvertedStage::Clut(clut) => clut.invert(value),
            };
            if !self.float {
                value = [
                    finite_clamp(value[0]),
                    finite_clamp(value[1]),
                    finite_clamp(value[2]),
                ];
            }
        }
        value
    }
}

/// Read one PCS → device (`B2A`/`B2D`) tag, whichever of the four LUT types it is.
pub(super) fn parse_b2a_tag(data: &[u8], pcs: Pcs) -> Option<LutPipeline> {
    if data.len() < 8 {
        return None;
    }
    match &data[0..4] {
        b"mft1" => parse_lut_table(data, false, pcs, true),
        b"mft2" => parse_lut_table(data, true, pcs, true),
        b"mBA " => parse_mba(data, pcs),
        // The MPE type is direction-agnostic — the tag it sits in says which
        // way it runs, and the element order in its position table is the
        // order to evaluate.
        b"mpet" => parse_mpe(data, pcs),
        _ => None,
    }
}

/// Read one device → PCS (`A2B`/`D2B`) tag in its forward stage order, ready
/// for [`InvertedLutPipeline::from_forward`] to validate and invert.
pub(super) fn parse_a2b_tag(data: &[u8], pcs: Pcs) -> Option<LutPipeline> {
    if data.len() < 8 {
        return None;
    }
    match &data[0..4] {
        b"mft1" => parse_lut_table(data, false, pcs, false),
        b"mft2" => parse_lut_table(data, true, pcs, false),
        b"mAB " => parse_mab(data, pcs),
        b"mpet" => parse_mpe(data, pcs),
        _ => None,
    }
}

/// `mft1` (8-bit) and `mft2` (16-bit): an optional inline matrix, input tables,
/// an optional CLUT, output tables. The matrix comes first — LittleCMS inserts
/// it at the head of the pipeline, ahead of the input tables.
fn parse_lut_table(data: &[u8], wide: bool, pcs: Pcs, is_b2a: bool) -> Option<LutPipeline> {
    if data.len() < 12 {
        return None;
    }
    let (input, output, grid) = (
        usize::from(data[8]),
        usize::from(data[9]),
        usize::from(data[10]),
    );
    if input != 3 || output != 3 || grid == 1 {
        return None;
    }
    let mut at = 12;
    let matrix = read_fixed_matrix(data, at)?;
    at += 36;
    let mut stages = Vec::new();
    if !matrix_is_identity(&matrix) {
        stages.push(Stage::Matrix(matrix, [0.0; 3]));
    }
    let (in_entries, out_entries) = if wide {
        if data.len() < at + 4 {
            return None;
        }
        let in_entries = usize::from(be_u16(&data[at..at + 2]));
        let out_entries = usize::from(be_u16(&data[at + 2..at + 4]));
        at += 4;
        if in_entries > 0x7FFF || out_entries > 0x7FFF {
            return None;
        }
        (in_entries, out_entries)
    } else {
        (256, 256)
    };
    if let Some(curves) = read_raw_tables(data, &mut at, in_entries, wide)? {
        stages.push(Stage::Curves(curves));
    }
    if grid > 0 {
        let entries = grid.checked_mul(grid)?.checked_mul(grid)?.checked_mul(3)?;
        if entries > CLUT_ENTRY_CAP {
            return None;
        }
        let table = read_normalized_entries(data, &mut at, entries, wide)?;
        stages.push(Stage::Clut(Clut::new([grid; 3], table)?));
    }
    if let Some(curves) = read_raw_tables(data, &mut at, out_entries, wide)? {
        stages.push(Stage::Curves(curves));
    }
    if stages.is_empty() {
        return None;
    }
    let pcs_encoding = match (pcs, wide) {
        (Pcs::Xyz, _) => PcsEncoding::Xyz16,
        (Pcs::Lab, true) => PcsEncoding::LabV2,
        (Pcs::Lab, false) => PcsEncoding::LabV4,
    };
    Some(LutPipeline {
        stages,
        float: false,
        trilinear: is_b2a && pcs == Pcs::Lab,
        pcs_encoding,
    })
}

/// Three per-channel tables of `entries` samples each. Zero entries is an
/// absent table (a LittleCMS extension the spec's writers rely on); one entry
/// is a corrupt table, not a gamma — that spelling belongs to `curv`.
fn read_raw_tables(
    data: &[u8],
    at: &mut usize,
    entries: usize,
    wide: bool,
) -> Option<Option<[Table; 3]>> {
    if entries == 0 {
        return Some(None);
    }
    if entries < 2 {
        return None;
    }
    let mut curves = Vec::with_capacity(3);
    for _ in 0..3 {
        let samples = read_normalized_entries(data, at, entries, wide)?;
        curves.push(Table::uniform(samples)?);
    }
    Some(Some([curves.remove(0), curves.remove(0), curves.remove(0)]))
}

/// `entries` samples, u8 or u16 big-endian, normalized to [0, 1].
fn read_normalized_entries(
    data: &[u8],
    at: &mut usize,
    entries: usize,
    wide: bool,
) -> Option<Vec<f64>> {
    let size = if wide { 2 } else { 1 };
    let bytes = entries.checked_mul(size)?;
    let end = at.checked_add(bytes)?;
    if end > data.len() {
        return None;
    }
    let samples = (0..entries)
        .map(|i| {
            if wide {
                f64::from(be_u16(&data[*at + 2 * i..*at + 2 * i + 2])) / 65535.0
            } else {
                f64::from(data[*at + i]) / 255.0
            }
        })
        .collect();
    *at = end;
    Some(samples)
}

/// `mBA ` (v4): B curves, an optional matrix, optional M curves, an optional
/// CLUT, optional A curves — in that order, each at its own offset from the
/// tag's start, zero meaning absent. The allowed combinations are B alone,
/// B–matrix–M, B–CLUT–A and B–matrix–M–CLUT–A; reading the offsets in order
/// reproduces them without enumerating them.
fn parse_mba(data: &[u8], pcs: Pcs) -> Option<LutPipeline> {
    if data.len() < 32 {
        return None;
    }
    if data[8] != 3 || data[9] != 3 {
        return None;
    }
    let offset = |at: usize| usize::try_from(be_u32(&data[at..at + 4])).ok();
    let (off_b, off_mat, off_m, off_c, off_a) = (
        offset(12)?,
        offset(16)?,
        offset(20)?,
        offset(24)?,
        offset(28)?,
    );
    let mut stages = Vec::new();
    if off_b != 0 {
        stages.push(Stage::Curves(read_embedded_curves(data, off_b)?));
    }
    if off_mat != 0 {
        stages.push(read_matrix_element(data, off_mat)?);
    }
    if off_m != 0 {
        stages.push(Stage::Curves(read_embedded_curves(data, off_m)?));
    }
    if off_c != 0 {
        stages.push(Stage::Clut(read_mba_clut(data, off_c)?));
    }
    if off_a != 0 {
        stages.push(Stage::Curves(read_embedded_curves(data, off_a)?));
    }
    if stages.is_empty() {
        return None;
    }
    let pcs_encoding = match pcs {
        Pcs::Xyz => PcsEncoding::Xyz16,
        Pcs::Lab => PcsEncoding::LabV4,
    };
    Some(LutPipeline {
        stages,
        float: false,
        trilinear: pcs == Pcs::Lab,
        pcs_encoding,
    })
}

/// `mAB ` (v4): the same five element offsets in the header as `mBA `,
/// evaluated in the reverse (device → PCS) stage order: A curves, CLUT, M
/// curves, matrix, B curves.
fn parse_mab(data: &[u8], pcs: Pcs) -> Option<LutPipeline> {
    if data.len() < 32 {
        return None;
    }
    if data[8] != 3 || data[9] != 3 {
        return None;
    }
    let offset = |at: usize| usize::try_from(be_u32(&data[at..at + 4])).ok();
    let (off_b, off_mat, off_m, off_c, off_a) = (
        offset(12)?,
        offset(16)?,
        offset(20)?,
        offset(24)?,
        offset(28)?,
    );
    let mut stages = Vec::new();
    if off_a != 0 {
        stages.push(Stage::Curves(read_embedded_curves(data, off_a)?));
    }
    if off_c != 0 {
        stages.push(Stage::Clut(read_mba_clut(data, off_c)?));
    }
    if off_m != 0 {
        stages.push(Stage::Curves(read_embedded_curves(data, off_m)?));
    }
    if off_mat != 0 {
        stages.push(read_matrix_element(data, off_mat)?);
    }
    if off_b != 0 {
        stages.push(Stage::Curves(read_embedded_curves(data, off_b)?));
    }
    if stages.is_empty() {
        return None;
    }
    let pcs_encoding = match pcs {
        Pcs::Xyz => PcsEncoding::Xyz16,
        Pcs::Lab => PcsEncoding::LabV4,
    };
    Some(LutPipeline {
        stages,
        float: false,
        trilinear: false,
        pcs_encoding,
    })
}

/// Three `curv`/`para` curves laid out one after another, each aligned to four
/// bytes — the way `mBA ` stores its curve sets.
fn read_embedded_curves(data: &[u8], offset: usize) -> Option<[Table; 3]> {
    let mut at = offset;
    let mut curves = Vec::with_capacity(3);
    for _ in 0..3 {
        let (samples, size) = curve_tag_samples(data.get(at..)?)?;
        curves.push(Table::uniform(samples)?);
        at = at.checked_add(size)?;
        at = (at + 3) & !3;
    }
    Some([curves.remove(0), curves.remove(0), curves.remove(0)])
}

/// A matrix element: nine S15Fixed16 coefficients then three offsets.
fn read_matrix_element(data: &[u8], offset: usize) -> Option<Stage> {
    let end = offset.checked_add(48)?;
    if end > data.len() {
        return None;
    }
    let fixed = |at: usize| f64::from(be_i32(&data[at..at + 4])) / 65536.0;
    let matrix = [
        [fixed(offset), fixed(offset + 4), fixed(offset + 8)],
        [fixed(offset + 12), fixed(offset + 16), fixed(offset + 20)],
        [fixed(offset + 24), fixed(offset + 28), fixed(offset + 32)],
    ];
    let offset_vec = [fixed(offset + 36), fixed(offset + 40), fixed(offset + 44)];
    if !matrix.iter().flatten().all(|v| v.is_finite()) || !offset_vec.iter().all(|v| v.is_finite())
    {
        return None;
    }
    Some(Stage::Matrix(matrix, offset_vec))
}

/// The inline matrix of a `mft1`/`mft2` tag: nine S15Fixed16, no offsets.
fn read_fixed_matrix(data: &[u8], at: usize) -> Option<Mat3> {
    if at + 36 > data.len() {
        return None;
    }
    let fixed = |i: usize| f64::from(be_i32(&data[at + i..at + i + 4])) / 65536.0;
    let matrix = [
        [fixed(0), fixed(4), fixed(8)],
        [fixed(12), fixed(16), fixed(20)],
        [fixed(24), fixed(28), fixed(32)],
    ];
    if !matrix.iter().flatten().all(|v| v.is_finite()) {
        return None;
    }
    Some(matrix)
}

fn matrix_is_identity(matrix: &Mat3) -> bool {
    const IDENTITY: Mat3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    matrix == &IDENTITY
}

/// The CLUT of a `mBA ` tag: sixteen grid-point bytes (one per possible
/// dimension, three used), a precision byte, three padding bytes, then the
/// nodes. A grid point of 1 is impossible anywhere in the sixteen.
fn read_mba_clut(data: &[u8], offset: usize) -> Option<Clut> {
    let header_end = offset.checked_add(20)?;
    if header_end > data.len() {
        return None;
    }
    let grid = clut_grid(&data[offset..offset + 16])?;
    let precision = data[offset + 16];
    let wide = match precision {
        1 => false,
        2 => true,
        _ => return None,
    };
    let entries = grid[0]
        .checked_mul(grid[1])?
        .checked_mul(grid[2])?
        .checked_mul(3)?;
    if entries > CLUT_ENTRY_CAP {
        return None;
    }
    let mut at = header_end;
    let table = read_normalized_entries(data, &mut at, entries, wide)?;
    Clut::new(grid, table)
}

/// The first three of the sixteen grid-point bytes, validated: none of the
/// sixteen may be 1, and the three used must be at least 2.
fn clut_grid(bytes: &[u8]) -> Option<[usize; 3]> {
    if bytes.len() < 16 || bytes.contains(&1) {
        return None;
    }
    let grid = [
        usize::from(bytes[0]),
        usize::from(bytes[1]),
        usize::from(bytes[2]),
    ];
    if grid.iter().any(|&points| points < 2) {
        return None;
    }
    Some(grid)
}

/// `mpet` (v4 float): a position table of elements, each a curve set, a
/// matrix or a float CLUT, evaluated in the order the table gives. The two
/// ACS element signatures are skipped, as the specification directs.
fn parse_mpe(data: &[u8], pcs: Pcs) -> Option<LutPipeline> {
    if data.len() < 16 {
        return None;
    }
    if be_u16(&data[8..10]) != 3 || be_u16(&data[10..12]) != 3 {
        return None;
    }
    let count = be_u32(&data[12..16]) as usize;
    if count == 0 || count > 256 {
        return None;
    }
    let table_at = 16;
    if data.len() < table_at + count * 8 {
        return None;
    }
    let mut stages = Vec::new();
    let mut clut_stages = 0usize;
    for i in 0..count {
        let entry = table_at + i * 8;
        let offset = be_u32(&data[entry..entry + 4]) as usize;
        let size = be_u32(&data[entry + 4..entry + 8]) as usize;
        let end = offset.checked_add(size)?;
        if offset < table_at || size < 8 || end > data.len() {
            return None;
        }
        let element = &data[offset..end];
        match &element[0..4] {
            b"cvst" => stages.push(Stage::Curves(parse_mpe_curves(element)?)),
            b"matf" => stages.push(parse_mpe_matrix(element)?),
            b"clut" => {
                clut_stages += 1;
                if clut_stages > PIPELINE_CLUT_CAP {
                    return None;
                }
                stages.push(Stage::Clut(parse_mpe_clut(element)?));
            }
            b"bACS" | b"eACS" => {}
            _ => return None,
        }
    }
    if stages.is_empty() {
        return None;
    }
    let pcs_encoding = match pcs {
        Pcs::Xyz => PcsEncoding::XyzFloat,
        Pcs::Lab => PcsEncoding::LabFloat,
    };
    Some(LutPipeline {
        stages,
        float: true,
        trilinear: false,
        pcs_encoding,
    })
}

/// A `cvst` element: three segmented curves at their own offsets. The element
/// opens with its signature and a reserved word, like every MPE element; the
/// channel counts follow, and the curve offsets are from the element's start.
fn parse_mpe_curves(element: &[u8]) -> Option<[Table; 3]> {
    if element.len() < 8 + 4 + 24 {
        return None;
    }
    if be_u16(&element[8..10]) != 3 || be_u16(&element[10..12]) != 3 {
        return None;
    }
    let mut curves = Vec::with_capacity(3);
    for i in 0..3 {
        let entry = 12 + i * 8;
        let offset = be_u32(&element[entry..entry + 4]) as usize;
        let size = be_u32(&element[entry + 4..entry + 8]) as usize;
        let end = offset.checked_add(size)?;
        if end > element.len() {
            return None;
        }
        curves.push(segmented_table(&element[offset..end])?);
    }
    Some([curves.remove(0), curves.remove(0), curves.remove(0)])
}

/// A `matf` element: nine float32 coefficients then three float32 offsets.
fn parse_mpe_matrix(element: &[u8]) -> Option<Stage> {
    if element.len() < 8 + 4 + 48 {
        return None;
    }
    if be_u16(&element[8..10]) != 3 || be_u16(&element[10..12]) != 3 {
        return None;
    }
    let matrix = [
        [
            be_f32(&element[12..16]),
            be_f32(&element[16..20]),
            be_f32(&element[20..24]),
        ],
        [
            be_f32(&element[24..28]),
            be_f32(&element[28..32]),
            be_f32(&element[32..36]),
        ],
        [
            be_f32(&element[36..40]),
            be_f32(&element[40..44]),
            be_f32(&element[44..48]),
        ],
    ];
    let offset = [
        be_f32(&element[48..52]),
        be_f32(&element[52..56]),
        be_f32(&element[56..60]),
    ];
    if !matrix.iter().flatten().all(|v| v.is_finite()) || !offset.iter().all(|v| v.is_finite()) {
        return None;
    }
    Some(Stage::Matrix(matrix, offset))
}

/// A `clut` element: sixteen grid-point bytes, then float32 nodes.
fn parse_mpe_clut(element: &[u8]) -> Option<Clut> {
    if element.len() < 8 + 4 + 16 {
        return None;
    }
    if be_u16(&element[8..10]) != 3 || be_u16(&element[10..12]) != 3 {
        return None;
    }
    let grid = clut_grid(&element[12..28])?;
    let entries = grid[0]
        .checked_mul(grid[1])?
        .checked_mul(grid[2])?
        .checked_mul(3)?;
    if entries > CLUT_ENTRY_CAP || element.len() < 28 + entries * 4 {
        return None;
    }
    let table = (0..entries)
        .map(|i| be_f32(&element[28 + i * 4..32 + i * 4]))
        .collect();
    Clut::new(grid, table)
}

/// A segmented curve (`curf`): breakpoints, then formula or sampled pieces.
/// The first piece's lower bound and the last's upper bound are the open-end
/// sentinels; a sampled piece's first value is implicit — the curve's value at
/// the piece's lower breakpoint, which is the preceding piece's value there.
fn segmented_table(data: &[u8]) -> Option<Table> {
    if data.len() < 12 || &data[0..4] != b"curf" {
        return None;
    }
    let count = usize::from(be_u16(&data[8..10]));
    if count == 0 || count > SEGMENT_CAP {
        return None;
    }
    let break_bytes = (count - 1).checked_mul(4)?;
    let mut at = 12 + break_bytes;
    if data.len() < at {
        return None;
    }
    let mut breaks = Vec::with_capacity(count - 1);
    for i in 0..count - 1 {
        let value = be_f32(&data[12 + i * 4..16 + i * 4]);
        if !value.is_finite() || breaks.last().is_some_and(|&prev| value <= prev) {
            return None;
        }
        breaks.push(value);
    }
    let mut segments = Vec::with_capacity(count);
    let mut total_samples = 0usize;
    let mut x0 = SEG_MINUS_INF;
    // One upper bound per piece: the breakpoints, then the open end.
    let bounds = breaks
        .iter()
        .map(|&b| b as f32)
        .chain(std::iter::once(SEG_PLUS_INF));
    for x1 in bounds {
        if data.len() < at + 8 {
            return None;
        }
        let signature = &data[at..at + 4];
        at += 8;
        let kind = match signature {
            b"parf" => {
                if data.len() < at + 4 {
                    return None;
                }
                let kind = be_u16(&data[at..at + 2]);
                at += 4;
                let params = match kind {
                    0 => 4,
                    1 | 2 => 5,
                    _ => return None,
                };
                if data.len() < at + params * 4 {
                    return None;
                }
                let values: Vec<f64> = (0..params)
                    .map(|j| be_f32(&data[at + j * 4..at + j * 4 + 4]))
                    .collect();
                at += params * 4;
                if !values.iter().all(|v| v.is_finite()) {
                    return None;
                }
                SegmentKind::Formula {
                    kind: kind + 6,
                    params: values,
                }
            }
            b"samf" => {
                if data.len() < at + 4 {
                    return None;
                }
                let samples = be_u32(&data[at..at + 4]) as usize;
                at += 4;
                if samples == 0 || data.len() < at + samples * 4 {
                    return None;
                }
                total_samples += samples + 1;
                if total_samples > SEGMENT_SAMPLE_CAP {
                    return None;
                }
                let mut values = Vec::with_capacity(samples + 1);
                // The implicit first point, filled once every piece is read.
                values.push(0.0);
                for j in 0..samples {
                    let value = be_f32(&data[at + j * 4..at + j * 4 + 4]);
                    if !value.is_finite() {
                        return None;
                    }
                    values.push(value);
                }
                at += samples * 4;
                SegmentKind::Sampled(values)
            }
            _ => return None,
        };
        segments.push(Segment { x0, x1, kind });
        x0 = x1;
    }
    let mut table = Table::Segmented(segments);
    // Fill each sampled piece's implicit first point from the curve as it
    // stands: the value at x0 comes from the piece below, already filled.
    let mut firsts = Vec::with_capacity(count);
    for i in 0..count {
        if let Table::Segmented(segments) = &table {
            firsts.push((i, table.eval(f64::from(segments[i].x0))));
        }
    }
    if let Table::Segmented(segments) = &mut table {
        for (i, first) in firsts {
            if let SegmentKind::Sampled(values) = &mut segments[i].kind {
                values[0] = first;
            }
        }
    }
    Some(table)
}

#[cfg(test)]
#[path = "lut_tests.rs"]
mod lut_tests;
