// SPDX-License-Identifier: GPL-3.0-or-later

use super::super::transform_tests::{curv_gamma, fixed, srgb_curve, xyz_tag, SRGB_D50};
use super::super::*;
use super::*;

/// A profile with exactly the tags given, laid out the way a real one is.
fn profile_with_tags(tags: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut tags = tags.to_vec();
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

const IDENTITY: Mat3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// The CLUT nodes of a grid, sampled from a function of the normalized
/// input, in ICC order: first channel slowest, three outputs per node.
fn clut_nodes(grid: usize, f: impl Fn([f64; 3]) -> [f64; 3]) -> Vec<f64> {
    let step = 1.0 / (grid - 1) as f64;
    let mut nodes = Vec::with_capacity(grid * grid * grid * 3);
    for i in 0..grid {
        for j in 0..grid {
            for k in 0..grid {
                let out = f([i as f64 * step, j as f64 * step, k as f64 * step]);
                nodes.extend_from_slice(&out);
            }
        }
    }
    nodes
}

fn words16(values: &[f64]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|v| ((v.clamp(0.0, 1.0) * 65535.0).round() as u16).to_be_bytes())
        .collect()
}

/// A gamma encoding table: linear light in, encoded out.
fn gamma_table(entries: usize, gamma: f64) -> Vec<f64> {
    (0..entries)
        .map(|i| (i as f64 / (entries - 1) as f64).powf(1.0 / gamma))
        .collect()
}

fn identity_table(entries: usize) -> Vec<f64> {
    (0..entries)
        .map(|i| i as f64 / (entries - 1) as f64)
        .collect()
}

/// `mft2`: matrix, input tables, CLUT, output tables.
fn lut16_tag(
    matrix: &Mat3,
    input: &[Vec<f64>; 3],
    grid: usize,
    clut: &[f64],
    output: &[Vec<f64>; 3],
) -> Vec<u8> {
    let mut tag = b"mft2\0\0\0\0".to_vec();
    tag.extend_from_slice(&[3, 3, grid as u8, 0]);
    for row in matrix {
        for value in row {
            tag.extend_from_slice(&fixed(*value));
        }
    }
    tag.extend_from_slice(&(input[0].len() as u16).to_be_bytes());
    tag.extend_from_slice(&(output[0].len() as u16).to_be_bytes());
    for channel in input {
        tag.extend_from_slice(&words16(channel));
    }
    tag.extend_from_slice(&words16(clut));
    for channel in output {
        tag.extend_from_slice(&words16(channel));
    }
    tag
}

/// Three `curv`/`para` tags back to back, four-byte aligned — the way
/// `mBA ` stores a curve set. The padding follows the last curve too:
/// LittleCMS aligns after every curve it reads, the last included, and a
/// set that ends unaligned is a read past the tag's end.
fn curves_blob(curves: &[Vec<u8>; 3]) -> Vec<u8> {
    let mut blob = Vec::new();
    for curve in curves {
        blob.extend_from_slice(curve);
        while !blob.len().is_multiple_of(4) {
            blob.push(0);
        }
    }
    blob
}

fn matrix_element_bytes(matrix: &Mat3, offset: &[f64; 3]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for row in matrix {
        for value in row {
            bytes.extend_from_slice(&fixed(*value));
        }
    }
    for value in offset {
        bytes.extend_from_slice(&fixed(*value));
    }
    bytes
}

fn mba_clut_bytes(grid: [u8; 3], nodes: &[f64]) -> Vec<u8> {
    let mut bytes = vec![0u8; 16];
    bytes[0..3].copy_from_slice(&grid);
    bytes.push(2);
    bytes.extend_from_slice(&[0, 0, 0]);
    bytes.extend_from_slice(&words16(nodes));
    bytes
}

/// `mBA `: the five optional elements at their offsets, zero for absent.
fn mba_tag(
    b: Option<Vec<u8>>,
    matrix: Option<Vec<u8>>,
    m: Option<Vec<u8>>,
    clut: Option<Vec<u8>>,
    a: Option<Vec<u8>>,
) -> Vec<u8> {
    let mut tag = b"mBA \0\0\0\0".to_vec();
    tag.extend_from_slice(&[3, 3]);
    tag.extend_from_slice(&0u16.to_be_bytes());
    let mut offsets = [0u32; 5];
    let mut body = Vec::new();
    let mut at: usize = 32;
    for (i, element) in [b, matrix, m, clut, a].into_iter().enumerate() {
        if let Some(bytes) = element {
            while !at.is_multiple_of(4) {
                body.push(0);
                at += 1;
            }
            offsets[i] = at as u32;
            body.extend_from_slice(&bytes);
            at += bytes.len();
        }
    }
    for offset in offsets {
        tag.extend_from_slice(&offset.to_be_bytes());
    }
    tag.extend_from_slice(&body);
    tag
}

/// A single-formula segmented curve over the whole domain.
fn curf_formula(kind: u16, params: &[f32]) -> Vec<u8> {
    let mut curve = b"curf\0\0\0\0".to_vec();
    curve.extend_from_slice(&1u16.to_be_bytes());
    curve.extend_from_slice(&0u16.to_be_bytes());
    curve.extend_from_slice(b"parf\0\0\0\0");
    curve.extend_from_slice(&kind.to_be_bytes());
    curve.extend_from_slice(&0u16.to_be_bytes());
    for param in params {
        curve.extend_from_slice(&param.to_be_bytes());
    }
    curve
}

/// A formula piece computing y = x (type 6, gamma 1), appended to a curve.
fn append_identity_piece(curve: &mut Vec<u8>) {
    curve.extend_from_slice(b"parf\0\0\0\0");
    curve.extend_from_slice(&0u16.to_be_bytes());
    curve.extend_from_slice(&0u16.to_be_bytes());
    for param in [1.0f32, 1.0, 0.0, 0.0] {
        curve.extend_from_slice(&param.to_be_bytes());
    }
}

/// A two-piece segmented curve: a formula below the breakpoint, a formula
/// above it.
fn curf_two_formulas(break_at: f32, low: (u16, Vec<f32>), high: (u16, Vec<f32>)) -> Vec<u8> {
    let mut curve = b"curf\0\0\0\0".to_vec();
    curve.extend_from_slice(&2u16.to_be_bytes());
    curve.extend_from_slice(&0u16.to_be_bytes());
    curve.extend_from_slice(&break_at.to_be_bytes());
    for (kind, params) in [low, high] {
        curve.extend_from_slice(b"parf\0\0\0\0");
        curve.extend_from_slice(&kind.to_be_bytes());
        curve.extend_from_slice(&0u16.to_be_bytes());
        for param in params {
            curve.extend_from_slice(&param.to_be_bytes());
        }
    }
    curve
}

fn cvst_element(curves: &[Vec<u8>; 3]) -> Vec<u8> {
    let mut element = b"cvst\0\0\0\0".to_vec();
    element.extend_from_slice(&3u16.to_be_bytes());
    element.extend_from_slice(&3u16.to_be_bytes());
    let mut body = Vec::new();
    let mut table = Vec::new();
    // Signature, reserved word, two channel counts, then three offsets.
    let mut at: usize = 12 + 24;
    for curve in curves {
        while !at.is_multiple_of(4) {
            body.push(0);
            at += 1;
        }
        table.extend_from_slice(&(at as u32).to_be_bytes());
        table.extend_from_slice(&(curve.len() as u32).to_be_bytes());
        body.extend_from_slice(curve);
        at += curve.len();
    }
    element.extend_from_slice(&table);
    element.extend_from_slice(&body);
    element
}

fn matf_element(matrix: &Mat3, offset: &[f64; 3]) -> Vec<u8> {
    let mut element = b"matf\0\0\0\0".to_vec();
    element.extend_from_slice(&3u16.to_be_bytes());
    element.extend_from_slice(&3u16.to_be_bytes());
    for row in matrix {
        for value in row {
            element.extend_from_slice(&(*value as f32).to_be_bytes());
        }
    }
    for value in offset {
        element.extend_from_slice(&(*value as f32).to_be_bytes());
    }
    element
}

fn clut_element(grid: [u8; 3], nodes: &[f64]) -> Vec<u8> {
    let mut element = b"clut\0\0\0\0".to_vec();
    element.extend_from_slice(&3u16.to_be_bytes());
    element.extend_from_slice(&3u16.to_be_bytes());
    let mut dims = [0u8; 16];
    dims[0..3].copy_from_slice(&grid);
    element.extend_from_slice(&dims);
    for value in nodes {
        element.extend_from_slice(&(*value as f32).to_be_bytes());
    }
    element
}

fn mpe_tag(elements: &[Vec<u8>]) -> Vec<u8> {
    let mut tag = b"mpet\0\0\0\0".to_vec();
    tag.extend_from_slice(&3u16.to_be_bytes());
    tag.extend_from_slice(&3u16.to_be_bytes());
    tag.extend_from_slice(&(elements.len() as u32).to_be_bytes());
    let mut body = Vec::new();
    let mut table = Vec::new();
    let mut at = 16 + elements.len() * 8;
    for element in elements {
        while !at.is_multiple_of(4) {
            body.push(0);
            at += 1;
        }
        table.extend_from_slice(&(at as u32).to_be_bytes());
        table.extend_from_slice(&(element.len() as u32).to_be_bytes());
        body.extend_from_slice(element);
        at += element.len();
    }
    tag.extend_from_slice(&table);
    tag.extend_from_slice(&body);
    tag
}

/// Linear display light from normalized PCS: undo the 1.15 scaling, then
/// the primaries matrix. For an sRGB-primary display this is sRGB's own
/// linear light, which is what makes the gamma profiles below comparable
/// to the matrix path's gamma test.
fn pcs_to_linear(xyz: [f64; 3]) -> [f64; 3] {
    let from_pcs = invert(&SRGB_D50).expect("sRGB primaries invert");
    mul_vec(
        &from_pcs,
        &[
            xyz[0] / XYZ_PCS_SCALE,
            xyz[1] / XYZ_PCS_SCALE,
            xyz[2] / XYZ_PCS_SCALE,
        ],
    )
}

/// A gamma-2.2 sRGB-primary display as a 16-bit LUT: identity input
/// tables, a CLUT that turns the PCS into linear display light, and gamma
/// output tables.
fn lut16_gamma_profile() -> Vec<u8> {
    let input = [identity_table(2), identity_table(2), identity_table(2)];
    let clut = clut_nodes(9, pcs_to_linear);
    let output = [
        gamma_table(256, 2.2),
        gamma_table(256, 2.2),
        gamma_table(256, 2.2),
    ];
    profile_with_tags(&[(b"B2A1", lut16_tag(&IDENTITY, &input, 9, &clut, &output))])
}

/// The same display as a v4 `mBA ` tag: identity B curves, a matrix that
/// undoes the PCS scaling, a small identity CLUT, gamma A curves.
fn mba_gamma_profile() -> Vec<u8> {
    let identity_curves = [
        b"curv\0\0\0\0\0\0\0\0".to_vec(),
        b"curv\0\0\0\0\0\0\0\0".to_vec(),
        b"curv\0\0\0\0\0\0\0\0".to_vec(),
    ];
    let scale = 1.0 / XYZ_PCS_SCALE;
    let from_pcs = invert(&SRGB_D50).expect("sRGB primaries invert");
    let matrix = multiply(
        &from_pcs,
        &[[scale, 0.0, 0.0], [0.0, scale, 0.0], [0.0, 0.0, scale]],
    );
    let clut = clut_nodes(3, |xyz| xyz);
    // The A curves run forwards, so they encode: the reciprocal gamma.
    let gamma = curv_gamma(1.0 / 2.2);
    // A small black lift, the way a real panel's flare shows up in a
    // profile: it keeps every channel away from zero, where a gamma
    // curve's slope is infinite and two engines' rounding disagree.
    let tag = mba_tag(
        Some(curves_blob(&identity_curves)),
        Some(matrix_element_bytes(&matrix, &[0.02; 3])),
        None,
        Some(mba_clut_bytes([3, 3, 3], &clut)),
        Some(curves_blob(&[gamma.clone(), gamma.clone(), gamma])),
    );
    profile_with_tags(&[(b"B2A1", tag)])
}

/// The same display as a v4 float MPE (`B2D1`): identity B curves, the
/// primaries matrix with the same black lift, an identity float CLUT, and
/// gamma A curves written as segmented formulas. The float tag meets the
/// PCS at full XYZ scale — LittleCMS normalizes it there — so unlike the
/// 16-bit tags there is no 1.15 scaling to undo.
fn mpe_gamma_profile() -> Vec<u8> {
    let identity = curf_formula(0, &[1.0, 1.0, 0.0, 0.0]);
    let b_curves = cvst_element(&[identity.clone(), identity.clone(), identity]);
    let matrix = invert(&SRGB_D50).expect("sRGB primaries invert");
    let clut = clut_nodes(3, |xyz| xyz);
    let gamma = curf_formula(0, &[1.0 / 2.2, 1.0, 0.0, 0.0]);
    let a_curves = cvst_element(&[gamma.clone(), gamma.clone(), gamma]);
    let tag = mpe_tag(&[
        b_curves,
        matf_element(&matrix, &[0.02; 3]),
        clut_element([3, 3, 3], &clut),
        a_curves,
    ]);
    profile_with_tags(&[(b"B2D1", tag)])
}

/// An MPE profile whose A curves are the sRGB encoding written as two
/// formula segments — linear below the knee, power above — so the whole
/// transform is the identity: sRGB in, sRGB out. The breakpoint and both
/// formula pieces are exercised end to end.
fn mpe_identity_profile() -> Vec<u8> {
    let identity = curf_formula(0, &[1.0, 1.0, 0.0, 0.0]);
    let b_curves = cvst_element(&[identity.clone(), identity.clone(), identity]);
    let matrix = invert(&SRGB_D50).expect("sRGB primaries invert");
    let clut = clut_nodes(3, |xyz| xyz);
    // sRGB's encode, 1.055·x^(1/2.4) − 0.055, as a type-6 piece:
    // (a·x)^g + c with a^g = 1.055, so a = 1.055^2.4.
    let srgb_encode = curf_two_formulas(
        0.003_130_8,
        (0, vec![1.0, 12.92, 0.0, 0.0]),
        (0, vec![1.0 / 2.4, 1.055f64.powf(2.4) as f32, 0.0, -0.055]),
    );
    let a_curves = cvst_element(&[srgb_encode.clone(), srgb_encode.clone(), srgb_encode]);
    let tag = mpe_tag(&[
        b_curves,
        matf_element(&matrix, &[0.0; 3]),
        clut_element([3, 3, 3], &clut),
        a_curves,
    ]);
    profile_with_tags(&[(b"B2D1", tag)])
}

/// A profile with exactly the tags given, laid out the way a real one is,
/// and the PCS its header declares. `profile_with_tags` is this with the
/// `XYZ ` PCS the matrix-shaper tests use.
fn profile_with_pcs_and_tags(pcs: &[u8; 4], tags: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut profile = profile_with_tags(tags);
    profile[20..24].copy_from_slice(pcs);
    profile
}

/// Eight-bit samples, the width an `mft1` table or CLUT node uses.
fn words8(values: &[f64]) -> Vec<u8> {
    values
        .iter()
        .map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
        .collect()
}

/// `mft1`: a matrix, 256-entry 8-bit input tables, an 8-bit CLUT and
/// 256-entry 8-bit output tables.
fn lut8_tag(
    matrix: &Mat3,
    input: &[Vec<f64>; 3],
    grid: usize,
    clut: &[f64],
    output: &[Vec<f64>; 3],
) -> Vec<u8> {
    let mut tag = b"mft1\0\0\0\0".to_vec();
    tag.extend_from_slice(&[3, 3, grid as u8, 0]);
    for row in matrix {
        for value in row {
            tag.extend_from_slice(&fixed(*value));
        }
    }
    for channel in input {
        tag.extend_from_slice(&words8(channel));
    }
    tag.extend_from_slice(&words8(clut));
    for channel in output {
        tag.extend_from_slice(&words8(channel));
    }
    tag
}

/// `mAB `: the same five optional elements at the same offsets as `mBA `,
/// in the device → PCS direction (evaluated A → CLUT → M → matrix → B).
fn mab_tag(
    b: Option<Vec<u8>>,
    matrix: Option<Vec<u8>>,
    m: Option<Vec<u8>>,
    clut: Option<Vec<u8>>,
    a: Option<Vec<u8>>,
) -> Vec<u8> {
    let mut tag = b"mAB \0\0\0\0".to_vec();
    tag.extend_from_slice(&[3, 3]);
    tag.extend_from_slice(&0u16.to_be_bytes());
    let mut offsets = [0u32; 5];
    let mut body = Vec::new();
    let mut at: usize = 32;
    for (i, element) in [b, matrix, m, clut, a].into_iter().enumerate() {
        if let Some(bytes) = element {
            while !at.is_multiple_of(4) {
                body.push(0);
                at += 1;
            }
            offsets[i] = at as u32;
            body.extend_from_slice(&bytes);
            at += bytes.len();
        }
    }
    for offset in offsets {
        tag.extend_from_slice(&offset.to_be_bytes());
    }
    tag.extend_from_slice(&body);
    tag
}

/// The inverse of [`lab_f`], for L*a*b* → XYZ under D50.
fn lab_f_inverse(t: f64) -> f64 {
    if t > 24.0 / 116.0 {
        t * t * t
    } else {
        (108.0 / 841.0) * (t - 16.0 / 116.0)
    }
}

/// CIE 1976 `[L*, a*, b*]` to PCS XYZ under D50.
fn lab_to_pcs_xyz(lab: [f64; 3]) -> [f64; 3] {
    let fy = (lab[0] + 16.0) / 116.0;
    let fx = fy + lab[1] / 500.0;
    let fz = fy - lab[2] / 200.0;
    [
        D50_XYZ[0] * lab_f_inverse(fx),
        D50_XYZ[1] * lab_f_inverse(fy),
        D50_XYZ[2] * lab_f_inverse(fz),
    ]
}

/// Normalized v2 16-bit Lab to CIE Lab.
fn lab_v2_from_normalized(normalized: [f64; 3]) -> [f64; 3] {
    let top = 1.0 / LAB_V2_SCALE;
    [
        normalized[0] * top * 100.0,
        normalized[1] * top * 255.0 - 128.0,
        normalized[2] * top * 255.0 - 128.0,
    ]
}

/// CIE Lab to the normalized v2 16-bit Lab an `mft2` tag carries.
fn lab_v2_normalized(lab: [f64; 3]) -> [f64; 3] {
    [
        (lab[0] / 100.0) * LAB_V2_SCALE,
        ((lab[1] + 128.0) / 255.0) * LAB_V2_SCALE,
        ((lab[2] + 128.0) / 255.0) * LAB_V2_SCALE,
    ]
}

/// Normalized v4 16-bit Lab (`mBA `/`mAB `) or v2 8-bit Lab (`mft1`) to
/// CIE Lab.
fn lab_v4_from_normalized(normalized: [f64; 3]) -> [f64; 3] {
    [
        normalized[0] * 100.0,
        normalized[1] * 255.0 - 128.0,
        normalized[2] * 255.0 - 128.0,
    ]
}

/// CIE Lab to the normalized v4 16-bit Lab an `mBA `/`mAB ` tag carries.
fn lab_v4_normalized(lab: [f64; 3]) -> [f64; 3] {
    [
        lab[0] / 100.0,
        (lab[1] + 128.0) / 255.0,
        (lab[2] + 128.0) / 255.0,
    ]
}

/// Linear display light from PCS XYZ for the sRGB-primary display.
fn linear_from_pcs(xyz: [f64; 3]) -> [f64; 3] {
    let from_pcs = invert(&SRGB_D50).expect("sRGB primaries invert");
    mul_vec(&from_pcs, &xyz)
}

/// PCS XYZ from linear display light.
fn pcs_from_linear(linear: [f64; 3]) -> [f64; 3] {
    mul_vec(&SRGB_D50, &linear)
}

fn gamma_encode_tables() -> [Vec<f64>; 3] {
    [
        gamma_table(256, 2.2),
        gamma_table(256, 2.2),
        gamma_table(256, 2.2),
    ]
}

fn gamma_decode_tables() -> [Vec<f64>; 3] {
    [
        gamma_table(256, 1.0 / 2.2),
        gamma_table(256, 1.0 / 2.2),
        gamma_table(256, 1.0 / 2.2),
    ]
}

fn identity_tables() -> [Vec<f64>; 3] {
    [
        identity_table(256),
        identity_table(256),
        identity_table(256),
    ]
}

fn identity_curve() -> Vec<u8> {
    b"curv\0\0\0\0\0\0\0\0".to_vec()
}

fn identity_curve_set() -> Vec<u8> {
    curves_blob(&[identity_curve(), identity_curve(), identity_curve()])
}

fn gamma_curve_set(gamma: f64) -> Vec<u8> {
    curves_blob(&[curv_gamma(gamma), curv_gamma(gamma), curv_gamma(gamma)])
}

fn cvst_formula_set(kind: u16, params: &[f32]) -> Vec<u8> {
    let curve = curf_formula(kind, params);
    cvst_element(&[curve.clone(), curve.clone(), curve])
}

/// The gamma-2.2 sRGB-primary display as a v2 16-bit Lab `B2A` table:
/// identity Lab input tables, a 17³ CLUT of v2-encoded Lab to linear
/// light, gamma-2.2 output tables.
fn lut16_lab_b2a_profile() -> Vec<u8> {
    let clut = clut_nodes(17, |normalized| {
        linear_from_pcs(lab_to_pcs_xyz(lab_v2_from_normalized(normalized)))
    });
    let tag = lut16_tag(
        &IDENTITY,
        &identity_tables(),
        17,
        &clut,
        &gamma_encode_tables(),
    );
    profile_with_pcs_and_tags(b"Lab ", &[(b"B2A1", tag)])
}

/// The same display as a v4 `mBA ` with a Lab PCS: identity B curves, a
/// 17³ CLUT of v4-encoded Lab to linear light, gamma-2.2 A curves.
fn mba_lab_b2a_profile() -> Vec<u8> {
    let clut = clut_nodes(17, |normalized| {
        linear_from_pcs(lab_to_pcs_xyz(lab_v4_from_normalized(normalized)))
    });
    let tag = mba_tag(
        Some(identity_curve_set()),
        None,
        None,
        Some(mba_clut_bytes([17, 17, 17], &clut)),
        Some(gamma_curve_set(1.0 / 2.2)),
    );
    profile_with_pcs_and_tags(b"Lab ", &[(b"B2A1", tag)])
}

/// The same display as a v4 float Lab `B2D` tag. LittleCMS hands an
/// `mpet` tag raw `[L*, a*, b*]`, so the first element inside the tag is
/// the matrix that normalizes them; the CLUT is then the same
/// v4-normalized Lab → linear light table, and gamma-2.2 A curves encode
/// the device values.
fn mpe_lab_b2d_profile() -> Vec<u8> {
    let clut = clut_nodes(17, |normalized| {
        linear_from_pcs(lab_to_pcs_xyz(lab_v4_from_normalized(normalized)))
    });
    let normalize = matf_element(
        &[
            [1.0 / 100.0, 0.0, 0.0],
            [0.0, 1.0 / 255.0, 0.0],
            [0.0, 0.0, 1.0 / 255.0],
        ],
        &[0.0, 128.0 / 255.0, 128.0 / 255.0],
    );
    let tag = mpe_tag(&[
        cvst_formula_set(0, &[1.0, 1.0, 0.0, 0.0]),
        normalize,
        clut_element([17, 17, 17], &clut),
        cvst_formula_set(0, &[1.0 / 2.2, 1.0, 0.0, 0.0]),
    ]);
    profile_with_pcs_and_tags(b"Lab ", &[(b"B2D1", tag)])
}

/// The display's device → PCS direction as a v2 8-bit XYZ table (`mft1`):
/// the inline 16.16 fixed-point matrix carries the primaries and 1.15 PCS
/// scale, while the 256-entry 8-bit input tables, 8-bit CLUT and 256-entry
/// 8-bit output tables are the identity, so all four `mft1` stages are
/// inverted without compounding two stages of 8-bit quantization.
fn lut8_xyz_a2b_profile() -> Vec<u8> {
    let mut matrix = SRGB_D50;
    for row in &mut matrix {
        for value in row {
            *value *= XYZ_PCS_SCALE;
        }
    }
    let clut = clut_nodes(16, |xyz| xyz);
    let tag = lut8_tag(&matrix, &identity_tables(), 16, &clut, &identity_tables());
    profile_with_pcs_and_tags(b"XYZ ", &[(b"A2B1", tag)])
}

/// The same table at 16 bits, with a 17³ CLUT.
fn lut16_xyz_a2b_profile() -> Vec<u8> {
    let clut = clut_nodes(17, |linear| {
        let xyz = pcs_from_linear(linear);
        [
            xyz[0] * XYZ_PCS_SCALE,
            xyz[1] * XYZ_PCS_SCALE,
            xyz[2] * XYZ_PCS_SCALE,
        ]
    });
    let tag = lut16_tag(
        &IDENTITY,
        &gamma_decode_tables(),
        17,
        &clut,
        &identity_tables(),
    );
    profile_with_pcs_and_tags(b"XYZ ", &[(b"A2B1", tag)])
}

/// The same display as a v4 `mAB ` with an XYZ PCS: gamma-2.2 A curves, a
/// 17³ CLUT of linear light to 1.15 fixed XYZ, identity B curves.
fn mab_xyz_a2b_profile() -> Vec<u8> {
    let clut = clut_nodes(17, |linear| {
        let xyz = pcs_from_linear(linear);
        [
            xyz[0] * XYZ_PCS_SCALE,
            xyz[1] * XYZ_PCS_SCALE,
            xyz[2] * XYZ_PCS_SCALE,
        ]
    });
    let tag = mab_tag(
        Some(identity_curve_set()),
        None,
        None,
        Some(mba_clut_bytes([17, 17, 17], &clut)),
        Some(gamma_curve_set(2.2)),
    );
    profile_with_pcs_and_tags(b"XYZ ", &[(b"A2B1", tag)])
}

/// The same display as a v2 16-bit Lab `A2B`: identity input tables, a 17³
/// CLUT of gamma-2.2 device RGB to v2-encoded Lab, identity output tables.
/// Sampling the CLUT in device space rather than linear light keeps the
/// `L* ∝ (x^2.2)^(1/3) = x^0.733` curve smooth near black, the way a
/// profiler's device-grid measurement table is laid out.
fn lut16_lab_a2b_profile() -> Vec<u8> {
    let clut = clut_nodes(17, |device| {
        let linear = [
            device[0].powf(2.2),
            device[1].powf(2.2),
            device[2].powf(2.2),
        ];
        lab_v2_normalized(xyz_to_lab(pcs_from_linear(linear)))
    });
    let tag = lut16_tag(&IDENTITY, &identity_tables(), 17, &clut, &identity_tables());
    profile_with_pcs_and_tags(b"Lab ", &[(b"A2B1", tag)])
}

/// The same as a v4 `mAB ` with a Lab PCS: identity A curves, a 17³ CLUT
/// of gamma-2.2 device RGB to v4-encoded Lab, identity B curves.
fn mab_lab_a2b_profile() -> Vec<u8> {
    let clut = clut_nodes(17, |device| {
        let linear = [
            device[0].powf(2.2),
            device[1].powf(2.2),
            device[2].powf(2.2),
        ];
        lab_v4_normalized(xyz_to_lab(pcs_from_linear(linear)))
    });
    let tag = mab_tag(
        Some(identity_curve_set()),
        None,
        None,
        Some(mba_clut_bytes([17, 17, 17], &clut)),
        Some(identity_curve_set()),
    );
    profile_with_pcs_and_tags(b"Lab ", &[(b"A2B1", tag)])
}

/// The same as a v4 float Lab `D2B` tag: identity A curves, a 17³ CLUT of
/// gamma-2.2 device RGB to v4-normalized Lab, then the matrix that turns
/// the normalized Lab back into the raw `[L*, a*, b*]` LittleCMS expects
/// at the tag boundary, and identity B curves.
fn mpe_lab_d2b_profile() -> Vec<u8> {
    let clut = clut_nodes(17, |device| {
        let linear = [
            device[0].powf(2.2),
            device[1].powf(2.2),
            device[2].powf(2.2),
        ];
        lab_v4_normalized(xyz_to_lab(pcs_from_linear(linear)))
    });
    let denormalize = matf_element(
        &[[100.0, 0.0, 0.0], [0.0, 255.0, 0.0], [0.0, 0.0, 255.0]],
        &[0.0, -128.0, -128.0],
    );
    let tag = mpe_tag(&[
        cvst_formula_set(0, &[1.0, 1.0, 0.0, 0.0]),
        clut_element([17, 17, 17], &clut),
        denormalize,
        cvst_formula_set(0, &[1.0, 1.0, 0.0, 0.0]),
    ]);
    profile_with_pcs_and_tags(b"Lab ", &[(b"D2B1", tag)])
}

/// Write the cross-check profiles where LittleCMS can read them, and print
/// this engine's answer beside the colours. Run with `--ignored`, then
/// `transicc -o <file> -t1 -n` over the same colours; the numbers it prints
/// are what the assertions below pin. Not a check itself — the generator
/// of the checks' ground truth.
#[test]
#[ignore]
fn dump_lut_cross_check_fixtures() {
    let dir = std::path::Path::new("/tmp/icc-lut-fixtures");
    std::fs::create_dir_all(dir).unwrap();
    let colours = [
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [0.501_960_8, 0.501_960_8, 0.501_960_8],
        [0.2, 0.4, 0.6],
    ];
    for (name, bytes) in [
        ("lut16_gamma.icc", lut16_gamma_profile()),
        ("mba_gamma.icc", mba_gamma_profile()),
        ("mpe_gamma.icc", mpe_gamma_profile()),
        ("mpe_identity.icc", mpe_identity_profile()),
        ("lut16_lab_b2a.icc", lut16_lab_b2a_profile()),
        ("mba_lab_b2a.icc", mba_lab_b2a_profile()),
        ("mpe_lab_b2d.icc", mpe_lab_b2d_profile()),
        ("lut8_xyz_a2b.icc", lut8_xyz_a2b_profile()),
        ("lut16_xyz_a2b.icc", lut16_xyz_a2b_profile()),
        ("mab_xyz_a2b.icc", mab_xyz_a2b_profile()),
        ("lut16_lab_a2b.icc", lut16_lab_a2b_profile()),
        ("mab_lab_a2b.icc", mab_lab_a2b_profile()),
        ("mpe_lab_d2b.icc", mpe_lab_d2b_profile()),
    ] {
        std::fs::write(dir.join(name), &bytes).unwrap();
        let transform = DisplayTransform::for_profile(&bytes).expect("a transform");
        for colour in colours {
            let mapped = transform.map(colour);
            println!("{name} {colour:?} -> {mapped:?}");
        }
    }
}

/// A 16-bit LUT display: these numbers are LittleCMS 2.19's own answer for
/// the same profile (sRGB in, relative colorimetric), converted from its
/// 8-bit output — the check that the LUT path is a colour transform and
/// not a plausible-looking one. Regenerate with the dump test above.
#[test]
fn a_lut16_display_matches_lcms2() {
    let transform = DisplayTransform::for_profile(&lut16_gamma_profile()).expect("a transform");
    let expected = [
        ([1.0, 0.0, 0.0], [0.9463, 0.2154, 0.1702]),
        ([0.0, 1.0, 0.0], [0.4142, 0.9709, 0.3238]),
        ([0.0, 0.0, 1.0], [0.4088, 0.3032, 0.9803]),
        (
            [0.501_960_8, 0.501_960_8, 0.501_960_8],
            [0.5111, 0.4981, 0.5048],
        ),
        ([0.2, 0.4, 0.6], [0.3728, 0.3995, 0.5944]),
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

/// The same cross-check for a v4 `mBA ` tag: B curves, a matrix with a
/// black lift, a CLUT and gamma A curves.
#[test]
fn an_mba_display_matches_lcms2() {
    let transform = DisplayTransform::for_profile(&mba_gamma_profile()).expect("a transform");
    let expected = [
        ([1.0, 0.0, 0.0], [1.0, 0.1699, 0.1698]),
        ([0.0, 1.0, 0.0], [0.1704, 1.0, 0.1697]),
        ([0.0, 0.0, 1.0], [0.1700, 0.1700, 1.0]),
        (
            [0.501_960_8, 0.501_960_8, 0.501_960_8],
            [0.5197, 0.5197, 0.5196],
        ),
        ([0.2, 0.4, 0.6], [0.2645, 0.4270, 0.6121]),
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

/// The same cross-check for a v4 float MPE (`B2D1`): segmented-curve sets,
/// a matrix with offset, and a float CLUT. The float tag meets the PCS at
/// full XYZ scale, which is the difference this pins against the 16-bit
/// tags above.
#[test]
fn an_mpe_display_matches_lcms2() {
    let transform = DisplayTransform::for_profile(&mpe_gamma_profile()).expect("a transform");
    let expected = [
        ([1.0, 0.0, 0.0], [1.0, 0.1689, 0.1689]),
        ([0.0, 1.0, 0.0], [0.1694, 1.0, 0.1687]),
        ([0.0, 0.0, 1.0], [0.1691, 0.1690, 1.0]),
        (
            [0.501_960_8, 0.501_960_8, 0.501_960_8],
            [0.5186, 0.5186, 0.5185],
        ),
        ([0.2, 0.4, 0.6], [0.2634, 0.4258, 0.6111]),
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

/// An MPE profile that describes sRGB itself leaves every colour alone —
/// the identity, end to end through segmented formula curves, checked
/// against both LittleCMS and the input it should return.
#[test]
fn an_mpe_identity_profile_leaves_colours_alone() {
    let transform = DisplayTransform::for_profile(&mpe_identity_profile()).expect("a transform");
    let expected = [
        ([1.0, 0.0, 0.0], [1.0, 0.0, 0.0]),
        ([0.0, 1.0, 0.0], [0.0016, 1.0, 0.0]),
        ([0.0, 0.0, 1.0], [0.0004, 0.0002, 0.9998]),
        (
            [0.501_960_8, 0.501_960_8, 0.501_960_8],
            [0.5020, 0.5020, 0.5019],
        ),
        ([0.2, 0.4, 0.6], [0.2001, 0.4000, 0.5999]),
    ];
    for (input, wanted) in expected {
        let mapped = transform.map(input);
        for channel in 0..3 {
            assert!(
                (mapped[channel] - wanted[channel]).abs() < 3e-3,
                "{input:?} became {mapped:?}, LittleCMS says {wanted:?}"
            );
            assert!(
                (mapped[channel] - input[channel]).abs() < 3e-3,
                "{input:?} became {mapped:?}, the identity should return it"
            );
        }
    }
}

/// The tetrahedral CLUT reproduces an affine function exactly — the
/// property the cross-check profiles lean on — and clamps its input.
#[test]
fn a_clut_interpolates_affine_exactly() {
    let grid = 5;
    let nodes = clut_nodes(grid, |xyz| {
        [
            0.2 + 0.5 * xyz[0] - 0.1 * xyz[1],
            0.1 + 0.3 * xyz[1] + 0.2 * xyz[2],
            0.4 - 0.2 * xyz[0] + 0.3 * xyz[2],
        ]
    });
    let clut = Clut::new([grid; 3], nodes).expect("a clut");
    for input in [
        [0.0, 0.0, 0.0],
        [1.0, 1.0, 1.0],
        [0.13, 0.71, 0.42],
        [0.5, 0.5, 0.5],
        [0.25, 0.25, 0.75],
    ] {
        let want = [
            0.2 + 0.5 * input[0] - 0.1 * input[1],
            0.1 + 0.3 * input[1] + 0.2 * input[2],
            0.4 - 0.2 * input[0] + 0.3 * input[2],
        ];
        let got = clut.eval(input);
        for channel in 0..3 {
            assert!(
                (got[channel] - want[channel]).abs() < 1e-9,
                "{input:?} became {got:?}, want {want:?}"
            );
        }
    }
    // Out-of-range input is clamped to the grid, not read past it.
    let edge = clut.eval([2.0, -1.0, 0.5]);
    let want = clut.eval([1.0, 0.0, 0.5]);
    assert_eq!(edge, want);
}

/// A sampled segmented piece takes its first value from the piece below
/// the breakpoint, and the breakpoint belongs to the lower piece. The
/// sampled piece has finite bounds on both sides, the way a real profile
/// writes it — the open ends of the domain are formula pieces.
#[test]
fn a_segmented_curve_is_continuous_at_its_breakpoint() {
    // y = x below 0.5 and above 0.9 (formula type 6, gamma 1); sampled
    // 0.5 → 0.7 → 0.9 between, first point implicit.
    let mut curve = b"curf\0\0\0\0".to_vec();
    curve.extend_from_slice(&3u16.to_be_bytes());
    curve.extend_from_slice(&0u16.to_be_bytes());
    for break_at in [0.5f32, 0.9] {
        curve.extend_from_slice(&break_at.to_be_bytes());
    }
    append_identity_piece(&mut curve);
    curve.extend_from_slice(b"samf\0\0\0\0");
    curve.extend_from_slice(&2u32.to_be_bytes());
    for value in [0.7f32, 0.9] {
        curve.extend_from_slice(&value.to_be_bytes());
    }
    append_identity_piece(&mut curve);
    let table = segmented_table(&curve).expect("a curve");
    // The implicit first point is the lower piece's value at 0.5.
    assert!((table.eval(0.5) - 0.5).abs() < 1e-6);
    assert!((table.eval(0.25) - 0.25).abs() < 1e-6);
    // Inside the sampled piece the samples run 0.5 → 0.7 → 0.9.
    assert!((table.eval(0.75) - 0.75).abs() < 1e-6);
    assert!((table.eval(0.625) - 0.625).abs() < 1e-6);
    // The upper formula piece takes over past 0.9.
    assert!((table.eval(1.0) - 1.0).abs() < 1e-6);
}

/// The three segmented formula types evaluate as LittleCMS evaluates them.
/// The tolerance is float32's: the parameters cross the wire as f32.
#[test]
fn segmented_formula_types_match_their_definitions() {
    // Type 6: (a·x + b)^g + c.
    let t6 = segmented_table(&curf_formula(0, &[2.0, 1.0, 0.0, 0.1])).unwrap();
    assert!((t6.eval(0.5) - (0.5f64.powf(2.0) + 0.1)).abs() < 1e-6);
    // Type 7: a·log10(b·x^g + c) + d.
    let t7 = segmented_table(&curf_formula(1, &[1.0, 2.0, 1.0, 0.0, 0.0])).unwrap();
    assert!((t7.eval(0.5) - 2.0 * 0.5f64.log10()).abs() < 1e-6);
    // Type 8: a·b^(c·x + d) + e.
    let t8 = segmented_table(&curf_formula(2, &[1.0, 2.0, 1.0, 0.0, 0.0])).unwrap();
    assert!((t8.eval(0.5) - 2.0f64.powf(0.5)).abs() < 1e-6);
}

/// A LUT profile bakes the same cube shape the matrix path does.
#[test]
fn a_lut_profile_bakes_the_documented_cube() {
    let transform = DisplayTransform::for_profile(&lut16_gamma_profile()).expect("a transform");
    let lut = transform.lut();
    assert_eq!(lut.len(), LUT_SIZE * LUT_SIZE * LUT_SIZE);
    assert!(lut.iter().all(|entry| entry[3] == 1.0));
    assert!(lut[0][0] < 1e-3 && lut[0][1] < 1e-3 && lut[0][2] < 1e-3);
    // White lands near full scale; a 16-bit CLUT is a sampled transform,
    // so its corners are approximate where the grid nodes clamp.
    let last = lut[lut.len() - 1];
    assert!(last.iter().take(3).all(|&v| v > 0.9), "{last:?}");
}

/// The matrix description wins when a profile carries both, so a profile
/// that worked before keeps the transform it shipped with.
#[test]
fn a_profile_with_both_descriptions_keeps_the_matrix() {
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
        (b"rTRC", srgb_curve()),
        (b"gTRC", srgb_curve()),
        (b"bTRC", srgb_curve()),
        (
            b"B2A1",
            lut16_tag(
                &IDENTITY,
                &[identity_table(2), identity_table(2), identity_table(2)],
                2,
                &clut_nodes(2, |_| [1.0, 0.0, 0.0]),
                &[identity_table(2), identity_table(2), identity_table(2)],
            ),
        ),
    ];
    tags.sort_by(|a, b| a.0.cmp(b.0));
    let transform = DisplayTransform::for_profile(&profile_with_tags(&tags)).unwrap();
    // The LUT would paint everything red; the matrix leaves grey alone.
    let grey = transform.map([0.5, 0.5, 0.5]);
    assert!((grey[0] - 0.5).abs() < 3e-3, "{grey:?}");
}

/// Profiles this cannot honestly transform stay refused: the screen keeps
/// whatever it had rather than guessing.
#[test]
fn lut_profiles_that_cannot_be_read_are_refused() {
    // A truncated tag, a grid of one, an unknown type, a non-RGB channel
    // count, and a CLUT precision that is neither byte width.
    let good = lut16_gamma_profile();
    let mut truncated = good.clone();
    truncated.truncate(truncated.len() - 10);
    assert!(DisplayTransform::for_profile(&truncated).is_none());

    let mut grid_one = lut16_tag(
        &IDENTITY,
        &[identity_table(2), identity_table(2), identity_table(2)],
        1,
        &[],
        &[identity_table(2), identity_table(2), identity_table(2)],
    );
    assert!(
        DisplayTransform::for_profile(&profile_with_tags(&[(b"B2A1", grid_one.clone())])).is_none()
    );
    grid_one[10] = 2; // a legal grid, but the CLUT nodes are missing
    assert!(DisplayTransform::for_profile(&profile_with_tags(&[(b"B2A1", grid_one)])).is_none());

    let mut unknown_tag = lut16_tag(
        &IDENTITY,
        &[identity_table(2), identity_table(2), identity_table(2)],
        2,
        &clut_nodes(2, |xyz| xyz),
        &[identity_table(2), identity_table(2), identity_table(2)],
    );
    unknown_tag[0..4].copy_from_slice(b"mft9");
    assert!(DisplayTransform::for_profile(&profile_with_tags(&[(b"B2A1", unknown_tag)])).is_none());

    let mut cmyk = lut16_tag(
        &IDENTITY,
        &[identity_table(2), identity_table(2), identity_table(2)],
        2,
        &clut_nodes(2, |xyz| xyz),
        &[identity_table(2), identity_table(2), identity_table(2)],
    );
    cmyk[8] = 4;
    assert!(DisplayTransform::for_profile(&profile_with_tags(&[(b"B2A1", cmyk)])).is_none());

    // Only a device → PCS table: the direction this would have to invert.
    let a2b_only = mba_tag(
        Some(curves_blob(&[
            b"curv\0\0\0\0\0\0\0\0".to_vec(),
            b"curv\0\0\0\0\0\0\0\0".to_vec(),
            b"curv\0\0\0\0\0\0\0\0".to_vec(),
        ])),
        None,
        None,
        None,
        None,
    );
    assert!(DisplayTransform::for_profile(&profile_with_tags(&[(b"A2B0", a2b_only)])).is_none());

    // Only the saturation intent: relative colorimetric does not fall
    // back to it, the same answer LittleCMS gives.
    let saturation = lut16_tag(
        &IDENTITY,
        &[identity_table(2), identity_table(2), identity_table(2)],
        2,
        &clut_nodes(2, |xyz| xyz),
        &[identity_table(2), identity_table(2), identity_table(2)],
    );
    assert!(DisplayTransform::for_profile(&profile_with_tags(&[(b"B2A2", saturation)])).is_none());

    // A grid past the entry cap is refused before its nodes are read:
    // 89³ × 3 is over the cap, and the header alone says so.
    let mut huge = mba_clut_bytes([89, 89, 89], &[]);
    huge.truncate(20);
    let huge_tag = mba_tag(None, None, None, Some(huge), None);
    assert!(DisplayTransform::for_profile(&profile_with_tags(&[(b"B2A1", huge_tag)])).is_none());
}

// -----------------------------------------------------------------------
// Lab PCS and inverted A2B/D2B cross-checks against LittleCMS 2.19
// -----------------------------------------------------------------------

/// The CIE 2000 colour difference (ΔE00), with parametric weights
/// kL = kC = kH = 1, following Sharma, Wu and Dalal (2005).
fn ciede2000(lab1: [f64; 3], lab2: [f64; 3]) -> f64 {
    let [l1, a1, b1] = lab1;
    let [l2, a2, b2] = lab2;
    let c1 = (a1 * a1 + b1 * b1).sqrt();
    let c2 = (a2 * a2 + b2 * b2).sqrt();
    let c_bar = 0.5 * (c1 + c2);
    const POW25_7: f64 = 6_103_515_625.0;
    let c_bar7 = c_bar.powi(7);
    let g = 0.5 * (1.0 - (c_bar7 / (c_bar7 + POW25_7)).sqrt());
    let a1p = (1.0 + g) * a1;
    let a2p = (1.0 + g) * a2;
    let c1p = (a1p * a1p + b1 * b1).sqrt();
    let c2p = (a2p * a2p + b2 * b2).sqrt();
    let h1p = b1.atan2(a1p).to_degrees().rem_euclid(360.0);
    let h2p = b2.atan2(a2p).to_degrees().rem_euclid(360.0);

    let delta_lp = l2 - l1;
    let delta_cp = c2p - c1p;
    let hue_delta = h2p - h1p;
    let delta_hp = if c1p * c2p == 0.0 {
        0.0
    } else if hue_delta.abs() <= 180.0 {
        hue_delta
    } else if hue_delta > 180.0 {
        hue_delta - 360.0
    } else {
        hue_delta + 360.0
    };
    let delta_hp_big = 2.0 * (c1p * c2p).sqrt() * (delta_hp / 2.0).to_radians().sin();

    let l_bar = 0.5 * (l1 + l2);
    let c_bar_p = 0.5 * (c1p + c2p);
    let h_bar_p = if c1p * c2p == 0.0 {
        h1p + h2p
    } else if (h1p - h2p).abs() <= 180.0 {
        0.5 * (h1p + h2p)
    } else if h1p + h2p < 360.0 {
        0.5 * (h1p + h2p + 360.0)
    } else {
        0.5 * (h1p + h2p - 360.0)
    };

    let t = 1.0 - 0.17 * (h_bar_p - 30.0).to_radians().cos()
        + 0.24 * (2.0 * h_bar_p).to_radians().cos()
        + 0.32 * (3.0 * h_bar_p + 6.0).to_radians().cos()
        - 0.20 * (4.0 * h_bar_p - 63.0).to_radians().cos();
    let delta_theta = 30.0 * (-((h_bar_p - 275.0) / 25.0).powi(2)).exp();
    let c_bar_p7 = c_bar_p.powi(7);
    let r_c = 2.0 * (c_bar_p7 / (c_bar_p7 + POW25_7)).sqrt();
    let l_offset = (l_bar - 50.0).powi(2);
    let s_l = 1.0 + 0.015 * l_offset / (20.0 + l_offset).sqrt();
    let s_c = 1.0 + 0.045 * c_bar_p;
    let s_h = 1.0 + 0.015 * c_bar_p * t;
    let r_t = -(2.0 * delta_theta).to_radians().sin() * r_c;

    let l_term = delta_lp / s_l;
    let c_term = delta_cp / s_c;
    let h_term = delta_hp_big / s_h;
    (l_term * l_term + c_term * c_term + h_term * h_term + r_t * c_term * h_term).sqrt()
}

fn gamma22_display_to_lab_d50(rgb: [f64; 3]) -> [f64; 3] {
    let linear = [
        finite_clamp(rgb[0]).powf(2.2),
        finite_clamp(rgb[1]).powf(2.2),
        finite_clamp(rgb[2]).powf(2.2),
    ];
    xyz_to_lab(pcs_from_linear(linear))
}

fn linear_display_to_lab_d50(rgb: [f64; 3]) -> [f64; 3] {
    let linear = [
        finite_clamp(rgb[0]),
        finite_clamp(rgb[1]),
        finite_clamp(rgb[2]),
    ];
    xyz_to_lab(pcs_from_linear(linear))
}

fn assert_matches_lcms_16bit(
    transform: &DisplayTransform,
    expected: &[([f64; 3], [u16; 3])],
    display_to_lab: fn([f64; 3]) -> [f64; 3],
) {
    for &(input, wanted_u16) in expected {
        let wanted = [
            f64::from(wanted_u16[0]) / 65535.0,
            f64::from(wanted_u16[1]) / 65535.0,
            f64::from(wanted_u16[2]) / 65535.0,
        ];
        let mapped = transform.map(input);
        for channel in 0..3 {
            let err = (mapped[channel] - wanted[channel]).abs();
            assert!(
                err <= 1.0 / 255.0,
                "{input:?} became {mapped:?}, LittleCMS says {wanted:?} (err {err})"
            );
        }
        let de = ciede2000(display_to_lab(mapped), display_to_lab(wanted));
        assert!(
            de <= 0.5,
            "{input:?} became {mapped:?}, LittleCMS says {wanted:?} (ΔE00 {de})"
        );
    }
}

/// v2 16-bit legacy Lab (`B2A1` `mft2`): generated with
/// ```sh
/// nix shell nixpkgs#lcms2 -c bash -c '
///   printf "255 0 0\n0 255 0\n0 0 255\n128 128 128\n51 102 153\n" |
///     transicc -i"*sRGB" -o/tmp/icc-lut-fixtures/lut16_lab_b2a.icc -t1 -w -e -n
/// '
/// ```
#[test]
fn a_lut16_lab_b2a_display_matches_lcms2() {
    let transform = DisplayTransform::for_profile(&lut16_lab_b2a_profile()).expect("a transform");
    let expected = [
        ([1.0, 0.0, 0.0], [64278, 6961, 5850]),
        ([0.0, 1.0, 0.0], [7220, 65454, 5294]),
        ([0.0, 0.0, 1.0], [10268, 5964, 64533]),
        (
            [0.501_960_8, 0.501_960_8, 0.501_960_8],
            [32736, 32735, 32729],
        ),
        ([0.2, 0.4, 0.6], [14872, 26255, 39106]),
    ];
    assert_matches_lcms_16bit(&transform, &expected, gamma22_display_to_lab_d50);
}

/// v4 16-bit Lab (`B2A1` `mBA `): generated with
/// ```sh
/// nix shell nixpkgs#lcms2 -c bash -c '
///   printf "255 0 0\n0 255 0\n0 0 255\n128 128 128\n51 102 153\n" |
///     transicc -i"*sRGB" -o/tmp/icc-lut-fixtures/mba_lab_b2a.icc -t1 -w -e -n
/// '
/// ```
#[test]
fn an_mba_lab_b2a_display_matches_lcms2() {
    let transform = DisplayTransform::for_profile(&mba_lab_b2a_profile()).expect("a transform");
    let expected = [
        ([1.0, 0.0, 0.0], [64354, 7518, 6097]),
        ([0.0, 1.0, 0.0], [8497, 65293, 6886]),
        ([0.0, 0.0, 1.0], [10789, 6307, 64574]),
        (
            [0.501_960_8, 0.501_960_8, 0.501_960_8],
            [32807, 32802, 32824],
        ),
        ([0.2, 0.4, 0.6], [14955, 26328, 39151]),
    ];
    assert_matches_lcms_16bit(&transform, &expected, gamma22_display_to_lab_d50);
}

/// v4 float Lab (`B2D1` `mpet`): generated with
/// ```sh
/// nix shell nixpkgs#lcms2 -c bash -c '
///   printf "255 0 0\n0 255 0\n0 0 255\n128 128 128\n51 102 153\n" |
///     transicc -i"*sRGB" -o/tmp/icc-lut-fixtures/mpe_lab_b2d.icc -t1 -w -e -n
/// '
/// ```
#[test]
fn an_mpe_lab_b2d_display_matches_lcms2() {
    let transform = DisplayTransform::for_profile(&mpe_lab_b2d_profile()).expect("a transform");
    let expected = [
        ([1.0, 0.0, 0.0], [65535, 1825, 2592]),
        ([0.0, 1.0, 0.0], [3683, 65534, 2160]),
        ([0.0, 0.0, 1.0], [4979, 0, 65535]),
        (
            [0.501_960_8, 0.501_960_8, 0.501_960_8],
            [32759, 32724, 32738],
        ),
        ([0.2, 0.4, 0.6], [14672, 26183, 39039]),
    ];
    assert_matches_lcms_16bit(&transform, &expected, gamma22_display_to_lab_d50);
}

/// v2 8-bit XYZ (`A2B1` `mft1`, inverted): LittleCMS reads the `A2B1` tag
/// in the forward direction (`device → *sRGB`) via
/// ```sh
/// nix shell nixpkgs#lcms2 -c bash -c '
///   printf "178.5 76.5 76.5\n76.5 178.5 76.5\n76.5 76.5 178.5\n128 128 128\n51 102 153\n" |
///     transicc -i/tmp/icc-lut-fixtures/lut8_xyz_a2b.icc -o"*sRGB" -t1 -w -e -n
/// '
/// ```
/// and the inverted transform recovers each device triple from LittleCMS's
/// 16-bit sRGB output within ≤ 1/255.
#[test]
fn a_lut8_xyz_a2b_display_matches_lcms2() {
    let transform = DisplayTransform::for_profile(&lut8_xyz_a2b_profile()).expect("a transform");
    let expected = [
        (
            [55989.0 / 65535.0, 38261.0 / 65535.0, 38270.0 / 65535.0],
            [45875, 19661, 19661],
        ),
        (
            [38257.0 / 65535.0, 55987.0 / 65535.0, 38270.0 / 65535.0],
            [19661, 45875, 19661],
        ),
        (
            [38264.0 / 65535.0, 38260.0 / 65535.0, 55997.0 / 65535.0],
            [19661, 19661, 45875],
        ),
        (
            [48276.0 / 65535.0, 48275.0 / 65535.0, 48285.0 / 65535.0],
            [32896, 32896, 32896],
        ),
        (
            [31750.0 / 65535.0, 43592.0 / 65535.0, 52289.0 / 65535.0],
            [13107, 26214, 39321],
        ),
    ];
    assert_matches_lcms_16bit(&transform, &expected, linear_display_to_lab_d50);
}

/// v2 16-bit XYZ (`A2B1` `mft2`, inverted): reference pairs generated with
/// ```sh
/// nix shell nixpkgs#lcms2 -c bash -c '
///   printf "178.5 76.5 76.5\n76.5 178.5 76.5\n76.5 76.5 178.5\n128 128 128\n51 102 153\n" |
///     transicc -i/tmp/icc-lut-fixtures/lut16_xyz_a2b.icc -o"*sRGB" -t1 -w -e -n
/// '
/// ```
#[test]
fn a_lut16_xyz_a2b_display_matches_lcms2() {
    let transform = DisplayTransform::for_profile(&lut16_xyz_a2b_profile()).expect("a transform");
    let expected = [
        (
            [46254.0 / 65535.0, 19327.0 / 65535.0, 19332.0 / 65535.0],
            [45875, 19661, 19661],
        ),
        (
            [19313.0 / 65535.0, 46253.0 / 65535.0, 19336.0 / 65535.0],
            [19661, 45875, 19661],
        ),
        (
            [19328.0 / 65535.0, 19326.0 / 65535.0, 46261.0 / 65535.0],
            [19661, 19661, 45875],
        ),
        (
            [33153.0 / 65535.0, 33151.0 / 65535.0, 33160.0 / 65535.0],
            [32896, 32896, 32896],
        ),
        (
            [12207.0 / 65535.0, 26244.0 / 65535.0, 39689.0 / 65535.0],
            [13107, 26214, 39321],
        ),
    ];
    assert_matches_lcms_16bit(&transform, &expected, gamma22_display_to_lab_d50);
}

/// v4 16-bit XYZ (`A2B1` `mAB `, inverted): reference pairs generated with
/// ```sh
/// nix shell nixpkgs#lcms2 -c bash -c '
///   printf "178.5 76.5 76.5\n76.5 178.5 76.5\n76.5 76.5 178.5\n128 128 128\n51 102 153\n" |
///     transicc -i/tmp/icc-lut-fixtures/mab_xyz_a2b.icc -o"*sRGB" -t1 -w -e -n
/// '
/// ```
#[test]
fn an_mab_xyz_a2b_display_matches_lcms2() {
    let transform = DisplayTransform::for_profile(&mab_xyz_a2b_profile()).expect("a transform");
    let expected = [
        (
            [46262.0 / 65535.0, 19331.0 / 65535.0, 19337.0 / 65535.0],
            [45875, 19661, 19661],
        ),
        (
            [19323.0 / 65535.0, 46260.0 / 65535.0, 19339.0 / 65535.0],
            [19661, 45875, 19661],
        ),
        (
            [19334.0 / 65535.0, 19334.0 / 65535.0, 46267.0 / 65535.0],
            [19661, 19661, 45875],
        ),
        (
            [33163.0 / 65535.0, 33159.0 / 65535.0, 33167.0 / 65535.0],
            [32896, 32896, 32896],
        ),
        (
            [12203.0 / 65535.0, 26256.0 / 65535.0, 39698.0 / 65535.0],
            [13107, 26214, 39321],
        ),
    ];
    assert_matches_lcms_16bit(&transform, &expected, gamma22_display_to_lab_d50);
}

/// v2 16-bit legacy Lab (`A2B1` `mft2`, inverted): reference pairs
/// generated with
/// ```sh
/// nix shell nixpkgs#lcms2 -c bash -c '
///   printf "255 0 0\n0 255 0\n0 0 255\n128 128 128\n51 102 153\n" |
///     transicc -i/tmp/icc-lut-fixtures/lut16_lab_a2b.icc -o"*sRGB" -t1 -w -e -n
/// '
/// ```
#[test]
fn a_lut16_lab_a2b_display_matches_lcms2() {
    let transform = DisplayTransform::for_profile(&lut16_lab_a2b_profile()).expect("a transform");
    let expected = [
        ([1.0, 0.0, 0.0], [65535, 0, 0]),
        ([0.0, 1.0, 0.0], [0, 65535, 0]),
        ([0.0, 0.0, 1.0], [0, 0, 65535]),
        (
            [33150.0 / 65535.0, 33151.0 / 65535.0, 33158.0 / 65535.0],
            [32896, 32896, 32896],
        ),
        (
            [12317.0 / 65535.0, 26228.0 / 65535.0, 39680.0 / 65535.0],
            [13107, 26214, 39321],
        ),
    ];
    assert_matches_lcms_16bit(&transform, &expected, gamma22_display_to_lab_d50);
}

/// v4 16-bit Lab (`A2B1` `mAB `, inverted): reference pairs generated with
/// ```sh
/// nix shell nixpkgs#lcms2 -c bash -c '
///   printf "255 0 0\n0 255 0\n0 0 255\n128 128 128\n51 102 153\n" |
///     transicc -i/tmp/icc-lut-fixtures/mab_lab_a2b.icc -o"*sRGB" -t1 -w -e -n
/// '
/// ```
#[test]
fn an_mab_lab_a2b_display_matches_lcms2() {
    let transform = DisplayTransform::for_profile(&mab_lab_a2b_profile()).expect("a transform");
    let expected = [
        ([1.0, 0.0, 0.0], [65535, 0, 0]),
        ([0.0, 1.0, 0.0], [0, 65535, 0]),
        ([0.0, 0.0, 1.0], [0, 0, 65535]),
        (
            [33150.0 / 65535.0, 33150.0 / 65535.0, 33157.0 / 65535.0],
            [32896, 32896, 32896],
        ),
        (
            [12315.0 / 65535.0, 26229.0 / 65535.0, 39682.0 / 65535.0],
            [13107, 26214, 39321],
        ),
    ];
    assert_matches_lcms_16bit(&transform, &expected, gamma22_display_to_lab_d50);
}

/// v4 float Lab (`D2B1` `mpet`, inverted): reference pairs generated with
/// ```sh
/// nix shell nixpkgs#lcms2 -c bash -c '
///   printf "255 0 0\n0 255 0\n0 0 255\n128 128 128\n51 102 153\n" |
///     transicc -i/tmp/icc-lut-fixtures/mpe_lab_d2b.icc -o"*sRGB" -t1 -w -e -n
/// '
/// ```
#[test]
fn an_mpe_lab_d2b_display_matches_lcms2() {
    let transform = DisplayTransform::for_profile(&mpe_lab_d2b_profile()).expect("a transform");
    let expected = [
        ([1.0, 0.0, 0.0], [65535, 0, 0]),
        ([0.0, 1.0, 0.0], [0, 65535, 0]),
        ([0.0, 0.0, 1.0], [0, 0, 65535]),
        (
            [33149.0 / 65535.0, 33150.0 / 65535.0, 33157.0 / 65535.0],
            [32896, 32896, 32896],
        ),
        (
            [12316.0 / 65535.0, 26228.0 / 65535.0, 39681.0 / 65535.0],
            [13107, 26214, 39321],
        ),
    ];
    assert_matches_lcms_16bit(&transform, &expected, gamma22_display_to_lab_d50);
}

/// Out-of-gamut clamping on a narrow-gamut `A2B1` display profile whose
/// primaries cover only an interior 30% slice of sRGB around the D50
/// neutral axis: saturated sRGB primaries and out-of-range inputs clamp
/// deterministically to `[0, 1]` on the device gamut boundary with no NaN
/// or panic.
#[test]
fn a_narrow_gamut_a2b_clamps_out_of_gamut_colours() {
    let mut narrow_primaries = [[0.0; 3]; 3];
    for row in 0..3 {
        for col in 0..3 {
            narrow_primaries[row][col] = 0.3 * SRGB_D50[row][col] + 0.7 * D50_XYZ[row] / 3.0;
        }
    }
    let clut = clut_nodes(9, |linear| {
        let xyz = mul_vec(&narrow_primaries, &linear);
        [
            xyz[0] * XYZ_PCS_SCALE,
            xyz[1] * XYZ_PCS_SCALE,
            xyz[2] * XYZ_PCS_SCALE,
        ]
    });
    let tag = mab_tag(
        Some(identity_curve_set()),
        None,
        None,
        Some(mba_clut_bytes([9, 9, 9], &clut)),
        Some(gamma_curve_set(2.2)),
    );
    let profile = profile_with_pcs_and_tags(b"XYZ ", &[(b"A2B1", tag)]);
    let transform = DisplayTransform::for_profile(&profile).expect("a transform");

    for input in [
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 1.0],
        [1.0, 0.0, 1.0],
        [1.5, -0.5, 0.5],
        [f64::NAN, 0.5, 0.5],
        [f64::INFINITY, 0.0, 0.0],
    ] {
        let mapped = transform.map(input);
        let again = transform.map(input);
        assert_eq!(mapped, again, "{input:?} was not deterministic");
        assert!(
            mapped
                .iter()
                .all(|v| v.is_finite() && (0.0..=1.0).contains(v)),
            "{input:?} became {mapped:?}"
        );
    }
    // Saturated sRGB red lands on the upper red/lower green-blue boundary
    // of the narrow display gamut.
    let red = transform.map([1.0, 0.0, 0.0]);
    assert!(red[0] > 0.8 && red[1] < 1e-4 && red[2] < 1e-4, "{red:?}");

    let lut = transform.lut();
    assert_eq!(lut.len(), LUT_SIZE * LUT_SIZE * LUT_SIZE);
    assert!(lut.iter().all(|e| e[3] == 1.0
        && e[0..3]
            .iter()
            .all(|v| v.is_finite() && (0.0..=1.0).contains(v))));
}

/// A present-but-unreadable `B2A1` tag refuses the profile rather than
/// falling back to a valid `A2B1` tag, and an unreadable `A2B1` refuses
/// rather than falling back to `A2B0`.
#[test]
fn an_unreadable_higher_priority_lut_tag_does_not_fall_back() {
    let valid_a2b = mab_xyz_a2b_profile();
    assert!(DisplayTransform::for_profile(&valid_a2b).is_some());

    let a2b_tag = lookup_tag(&valid_a2b, b"A2B1");
    let TagLookup::Present(a2b_bytes) = a2b_tag else {
        panic!("expected A2B1 tag");
    };
    let mut corrupt_b2a = a2b_bytes.to_vec();
    corrupt_b2a[0..4].copy_from_slice(b"mBA ");
    corrupt_b2a.truncate(20);

    let with_corrupt_b2a = profile_with_pcs_and_tags(
        b"XYZ ",
        &[(b"B2A1", corrupt_b2a), (b"A2B1", a2b_bytes.to_vec())],
    );
    assert!(DisplayTransform::for_profile(&with_corrupt_b2a).is_none());

    let mut corrupt_a2b1 = a2b_bytes.to_vec();
    corrupt_a2b1.truncate(20);
    let with_corrupt_a2b1 = profile_with_pcs_and_tags(
        b"XYZ ",
        &[(b"A2B1", corrupt_a2b1), (b"A2B0", a2b_bytes.to_vec())],
    );
    assert!(DisplayTransform::for_profile(&with_corrupt_a2b1).is_none());
}

/// Non-invertible `A2B` stages — a constant or folding CLUT, a backwards
/// or flat curve, a singular matrix — and non-RGB device spaces are
/// refused.
#[test]
fn non_invertible_a2b_stages_and_non_rgb_device_spaces_are_refused() {
    // Constant CLUT.
    let constant_clut = clut_nodes(3, |_| [0.5, 0.5, 0.5]);
    let constant_tag = mab_tag(
        Some(identity_curve_set()),
        None,
        None,
        Some(mba_clut_bytes([3, 3, 3], &constant_clut)),
        Some(gamma_curve_set(2.2)),
    );
    assert!(DisplayTransform::for_profile(&profile_with_pcs_and_tags(
        b"XYZ ",
        &[(b"A2B1", constant_tag)],
    ))
    .is_none());

    // Folding CLUT (first axis reverses direction past 0.5).
    let folding_clut = clut_nodes(5, |rgb| {
        [
            if rgb[0] <= 0.5 { rgb[0] } else { 1.0 - rgb[0] },
            rgb[1],
            rgb[2],
        ]
    });
    let folding_tag = mab_tag(
        Some(identity_curve_set()),
        None,
        None,
        Some(mba_clut_bytes([5, 5, 5], &folding_clut)),
        Some(gamma_curve_set(2.2)),
    );
    assert!(DisplayTransform::for_profile(&profile_with_pcs_and_tags(
        b"XYZ ",
        &[(b"A2B1", folding_tag)],
    ))
    .is_none());

    // Backwards curve in A2B.
    let mut backwards_curv = b"curv\0\0\0\0".to_vec();
    backwards_curv.extend_from_slice(&3u32.to_be_bytes());
    for v in [0u16, 50_000, 20_000] {
        backwards_curv.extend_from_slice(&v.to_be_bytes());
    }
    let backwards_tag = mab_tag(
        Some(curves_blob(&[
            backwards_curv,
            identity_curve(),
            identity_curve(),
        ])),
        None,
        None,
        None,
        None,
    );
    assert!(DisplayTransform::for_profile(&profile_with_pcs_and_tags(
        b"XYZ ",
        &[(b"A2B1", backwards_tag)],
    ))
    .is_none());

    // Singular matrix in A2B.
    let singular = [[1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]];
    let singular_tag = mab_tag(
        Some(identity_curve_set()),
        Some(matrix_element_bytes(&singular, &[0.0; 3])),
        None,
        None,
        None,
    );
    assert!(DisplayTransform::for_profile(&profile_with_pcs_and_tags(
        b"XYZ ",
        &[(b"A2B1", singular_tag)],
    ))
    .is_none());

    // Non-RGB device spaces (CMYK, GRAY, Lab).
    for device in [b"CMYK", b"GRAY", b"Lab "] {
        let mut profile = lut16_xyz_a2b_profile();
        profile[16..20].copy_from_slice(device);
        assert!(DisplayTransform::for_profile(&profile).is_none());
    }
}

// -----------------------------------------------------------------------
// The hostile-profile harness
// -----------------------------------------------------------------------
//
// Everything above checks well-formed profiles against reference values;
// nothing has tried to break one. The tests below do exactly that, from
// three directions: truncation at every boundary a reader could trip on,
// a tag directory that lies about what it points at, and bit-level
// mutations of the same fixtures the cross-checks build. The contract
// every case is held to is one sentence: `for_profile` either refuses —
// quickly, without panicking — or returns a transform whose cube, and
// whose answer for out-of-range and NaN inputs, is finite and in [0, 1].
// A profile that cannot be read is refused; a profile that can be read
// cannot poison the cube.
//
// The budget each case is held to is relative, not a fixed wall-clock
// number: a known-good 33³ bake is timed once per test binary and a case
// may cost up to two hundred of those, bounded by a floor and a ceiling.
// ASan and slow runners execute the same code several times slower, and
// a fixed budget measures that, not the hostile profile.

mod fuzz_tests {
    use super::*;
    use std::panic::catch_unwind;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    /// The per-case budget is a multiple of a reference bake measured
    /// at test time, because a build (ASan, debug on a slow runner) is
    /// slower, not because a worm is longer. The floor keeps a fast
    /// machine no tighter than the old fixed 5 s budget; the factor is
    /// how many reference bakes one case may cost — a healthy hostile
    /// bake runs at roughly 50x a normal bake in debug, and the legal
    /// hostile worst measured ~47x, so 200 leaves ~4x headroom — and the
    /// ceiling still fails one pathological case on an arbitrarily slow
    /// runner instead of hanging the job.
    const CASE_BUDGET_FLOOR: Duration = Duration::from_secs(5);
    const CASE_BUDGET_FACTOR: u32 = 200;
    const CASE_BUDGET_CEILING: Duration = Duration::from_secs(120);

    /// The budget for one hostile case: `CASE_BUDGET_FACTOR` reference
    /// bakes, clamped to `[CASE_BUDGET_FLOOR, CASE_BUDGET_CEILING]`.
    fn case_budget(baseline: Duration) -> Duration {
        baseline
            .saturating_mul(CASE_BUDGET_FACTOR)
            .clamp(CASE_BUDGET_FLOOR, CASE_BUDGET_CEILING)
    }

    /// The policy above, independent of machine speed: a tiny baseline
    /// hits the floor, a middling one scales, a huge one hits the
    /// ceiling, and the boundaries between the branches are inclusive.
    #[test]
    fn the_case_budget_tracks_the_reference_bake_between_floor_and_ceiling() {
        // 200 x 1 ms is only 200 ms, so the floor wins.
        assert_eq!(case_budget(Duration::from_millis(1)), CASE_BUDGET_FLOOR);
        // Exactly a two-hundredth of the floor: 200 x 25 ms is the floor.
        assert_eq!(
            case_budget(CASE_BUDGET_FLOOR / CASE_BUDGET_FACTOR),
            CASE_BUDGET_FLOOR
        );
        // A slow machine: the budget tracks the bake, not a constant.
        assert_eq!(
            case_budget(Duration::from_millis(100)),
            Duration::from_secs(20)
        );
        // One tick above that boundary scales with it.
        assert_eq!(
            case_budget(CASE_BUDGET_FLOOR / CASE_BUDGET_FACTOR + Duration::from_nanos(1)),
            CASE_BUDGET_FLOOR + Duration::from_nanos(1) * CASE_BUDGET_FACTOR
        );
        // A very slow machine: 200 x 600 ms is the ceiling.
        assert_eq!(
            case_budget(CASE_BUDGET_CEILING / CASE_BUDGET_FACTOR),
            CASE_BUDGET_CEILING
        );
        assert_eq!(case_budget(Duration::from_secs(60)), CASE_BUDGET_CEILING);
    }

    /// A known-good 33³ forward (`B2A`) display profile: identity input
    /// tables, a CLUT of PCS to linear light, gamma-2.2 output tables.
    /// This is the bake a real display pays and the yardstick the
    /// per-case budget is measured against.
    fn reference_profile() -> Vec<u8> {
        let encode = gamma_table(256, 2.2);
        let output = [encode.clone(), encode.clone(), encode];
        let tag = lut16_tag(
            &IDENTITY,
            &identity_tables(),
            33,
            &clut_nodes(33, pcs_to_linear),
            &output,
        );
        profile_with_tags(&[(b"B2A1", tag)])
    }

    /// The median of three reference bakes, measured once per test
    /// binary. The bakes happen here, never inside a case's timed
    /// region, so calibration is not charged to any case.
    fn baseline() -> Duration {
        static BASELINE: OnceLock<Duration> = OnceLock::new();
        *BASELINE.get_or_init(|| {
            let profile = reference_profile();
            let mut samples = [Duration::ZERO; 3];
            for sample in &mut samples {
                let started = Instant::now();
                let transform = DisplayTransform::for_profile(&profile)
                    .expect("the 33³ reference profile parses");
                *sample = started.elapsed();
                drop(transform);
            }
            samples.sort();
            samples[1]
        })
    }

    /// A deterministic xorshift64* sequence: no dependency to pull, and
    /// a failure replays from its seed.
    struct Rng(u64);

    impl Rng {
        fn new(seed: u64) -> Self {
            // Zero would repeat forever; any other seed does not.
            Self(seed.max(1))
        }

        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn byte(&mut self) -> u8 {
            self.next_u64() as u8
        }

        /// Uniform enough for flipping bytes: modulo bias is not a
        /// coverage problem at these sizes.
        fn below(&mut self, bound: usize) -> usize {
            (self.next_u64() % bound as u64) as usize
        }
    }

    /// The message inside a caught panic payload, for the failure line.
    fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
        if let Some(text) = panic.downcast_ref::<&str>() {
            (*text).to_owned()
        } else if let Some(text) = panic.downcast_ref::<String>() {
            text.clone()
        } else {
            "an unknown panic payload".to_owned()
        }
    }

    /// The contract on what `for_profile` hands back: the cube it baked
    /// and its answer for out-of-range and NaN inputs, all finite and
    /// in [0, 1]. Panics — failing the test — otherwise.
    fn assert_in_contract(
        parsed: Result<Option<DisplayTransform>, Box<dyn std::any::Any + Send>>,
    ) -> Option<DisplayTransform> {
        let transform = match parsed {
            Ok(transform) => transform,
            Err(panic) => panic!("for_profile panicked: {}", panic_text(&*panic)),
        };
        let transform = transform?;
        // The bake is the map over every vertex of the cube, so the
        // cube's entries carry the first half of the contract.
        for entry in transform.lut() {
            for channel in entry {
                let value = f64::from(*channel);
                assert!(
                    value.is_finite() && (0.0..=1.0).contains(&value),
                    "cube entry {entry:?} is out of contract"
                );
            }
        }
        // The second half: hostile inputs. Out-of-range, infinite and
        // NaN channels are what a half-written upload or a racing client
        // can hand `map`; the answer has to be a colour either way.
        for input in [
            [0.5, 0.5, 0.5],
            [-0.25, 1.75, 0.5],
            [f64::NEG_INFINITY, f64::INFINITY, 0.0],
            [f64::NAN, 0.5, 0.5],
            [f64::NAN; 3],
        ] {
            let out = transform.map(input);
            for channel in out {
                assert!(
                    channel.is_finite() && (0.0..=1.0).contains(&channel),
                    "map({input:?}) = {out:?} is out of contract"
                );
            }
        }
        Some(transform)
    }

    /// One hostile profile against the whole contract, budget included.
    fn assert_contract(bytes: &[u8]) -> Option<DisplayTransform> {
        let started = Instant::now();
        let parsed = catch_unwind(|| DisplayTransform::for_profile(bytes));
        let elapsed = started.elapsed();
        let reference = baseline();
        let budget = case_budget(reference);
        assert!(
            elapsed < budget,
            "one hostile profile took {elapsed:?}, past the {budget:?} budget \
             (reference bake {reference:?}, budget is {CASE_BUDGET_FACTOR}x that \
             clamped to {CASE_BUDGET_FLOOR:?}..={CASE_BUDGET_CEILING:?})"
        );
        assert_in_contract(parsed)
    }

    /// A matrix-shaper profile with the given curve, the smallest honest
    /// matrix fixture: it parses, and mutating it exercises the path a
    /// display profile actually arrives by.
    fn matrix_profile(curve: &[u8]) -> Vec<u8> {
        let column = |index: usize| [SRGB_D50[0][index], SRGB_D50[1][index], SRGB_D50[2][index]];
        profile_with_tags(&[
            (b"rXYZ", xyz_tag(column(0))),
            (b"gXYZ", xyz_tag(column(1))),
            (b"bXYZ", xyz_tag(column(2))),
            (b"rTRC", curve.to_vec()),
            (b"gTRC", curve.to_vec()),
            (b"bTRC", curve.to_vec()),
        ])
    }

    /// One small, honest profile of every flavour the reader takes: a
    /// matrix-shaper, the 8-bit and 16-bit tables and the `mBA `/MPE
    /// elements, each in both the forward (`B2A`) and the inverted
    /// (`A2B`) direction. Grid-2 CLUTs and two-entry tables keep one
    /// bake down to a few milliseconds, so the sweeps below can afford
    /// thousands of cases.
    fn honest_small_profiles() -> Vec<(&'static str, Vec<u8>)> {
        let two = [identity_table(2), identity_table(2), identity_table(2)];
        let clut = |grid: usize| clut_nodes(grid, |xyz| xyz);
        let lut16 = |grid: usize| lut16_tag(&IDENTITY, &two, grid, &clut(grid), &two);
        // `mft1` carries no entry counts: its tables are 256 entries
        // whether the writer meant them or not.
        let lut8 = |grid: usize| {
            lut8_tag(
                &IDENTITY,
                &identity_tables(),
                grid,
                &clut(grid),
                &identity_tables(),
            )
        };
        let b2a = |sig: &[u8; 4], tag: Vec<u8>| profile_with_tags(&[(sig, tag)]);
        let a2b = |sig: &[u8; 4], tag: Vec<u8>| profile_with_pcs_and_tags(b"XYZ ", &[(sig, tag)]);
        let lab_a2b =
            |sig: &[u8; 4], tag: Vec<u8>| profile_with_pcs_and_tags(b"Lab ", &[(sig, tag)]);
        vec![
            ("matrix-shaper", matrix_profile(&curv_gamma(2.2))),
            ("mft1 B2A", b2a(b"B2A1", lut8(2))),
            ("mft2 B2A", b2a(b"B2A1", lut16(2))),
            (
                "mBA B2A",
                profile_with_pcs_and_tags(
                    b"Lab ",
                    &[(
                        b"B2A1",
                        mba_tag(
                            Some(identity_curve_set()),
                            None,
                            None,
                            Some(mba_clut_bytes([2, 2, 2], &clut(2))),
                            Some(gamma_curve_set(1.0 / 2.2)),
                        ),
                    )],
                ),
            ),
            (
                "mpet B2D",
                profile_with_pcs_and_tags(
                    b"Lab ",
                    &[(
                        b"B2D1",
                        mpe_tag(&[
                            cvst_formula_set(0, &[1.0, 1.0, 0.0, 0.0]),
                            clut_element([2, 2, 2], &clut(2)),
                            cvst_formula_set(0, &[1.0 / 2.2, 1.0, 0.0, 0.0]),
                        ]),
                    )],
                ),
            ),
            ("mft1 A2B", a2b(b"A2B1", lut8(2))),
            ("mft2 A2B", a2b(b"A2B1", lut16(2))),
            (
                "mAB A2B",
                lab_a2b(
                    b"A2B1",
                    mab_tag(
                        Some(identity_curve_set()),
                        None,
                        None,
                        Some(mba_clut_bytes([2, 2, 2], &clut(2))),
                        Some(identity_curve_set()),
                    ),
                ),
            ),
            (
                "mpet D2B",
                profile_with_pcs_and_tags(
                    b"Lab ",
                    &[(
                        b"D2B1",
                        mpe_tag(&[
                            cvst_formula_set(0, &[1.0, 1.0, 0.0, 0.0]),
                            // The normalize matrix raw Lab meets first,
                            // the way a real D2B carries it — without it
                            // the CLUT is indexed at fifty times its
                            // range and every vertex takes the
                            // out-of-gamut fallback.
                            matf_element(
                                &[
                                    [1.0 / 100.0, 0.0, 0.0],
                                    [0.0, 1.0 / 255.0, 0.0],
                                    [0.0, 0.0, 1.0 / 255.0],
                                ],
                                &[0.0, 128.0 / 255.0, 128.0 / 255.0],
                            ),
                            clut_element([2, 2, 2], &clut(2)),
                            cvst_formula_set(0, &[1.0, 1.0, 0.0, 0.0]),
                        ]),
                    )],
                ),
            ),
        ]
    }

    /// Whether `profile` is long enough to hold the directory it claims,
    /// and how many entries that directory really has. `None` when the
    /// claimed count cannot fit the bytes behind it — the guard
    /// `lookup_tag` applies (`binary.rs`), so directory surgery on a lying
    /// or short profile refuses instead of slicing past the end.
    fn directory_count(profile: &[u8]) -> Option<usize> {
        if profile.len() < 132 {
            return None;
        }
        let count = be_u32(&profile[128..132]) as usize;
        if count > (profile.len() - 132) / 12 {
            return None;
        }
        Some(count)
    }

    /// Rewrite a directory entry of `signature` in a profile built by
    /// [`profile_with_tags`] — the `occurrence`th one, counting from
    /// zero — so its offset and size become the given pair, whatever
    /// the pair says about the file.
    fn point_tag_at(
        profile: &mut [u8],
        signature: &[u8; 4],
        occurrence: usize,
        offset: u32,
        size: u32,
    ) {
        let Some(count) = directory_count(profile) else {
            panic!("profile is too short or its tag count lies past its end");
        };
        let mut seen = 0usize;
        for at in (132..132 + count * 12).step_by(12) {
            if &profile[at..at + 4] == signature {
                if seen == occurrence {
                    profile[at + 4..at + 8].copy_from_slice(&offset.to_be_bytes());
                    profile[at + 8..at + 12].copy_from_slice(&size.to_be_bytes());
                    return;
                }
                seen += 1;
            }
        }
        panic!("no {occurrence}th {signature:?} in the directory to move");
    }

    /// Where a tag's data starts, for surgery that keeps a slice honest.
    fn find_tag_offset(profile: &[u8], signature: &[u8; 4]) -> u32 {
        let Some(count) = directory_count(profile) else {
            panic!("profile is too short or its tag count lies past its end");
        };
        for at in (132..132 + count * 12).step_by(12) {
            if &profile[at..at + 4] == signature {
                return u32::from_be_bytes([
                    profile[at + 4],
                    profile[at + 5],
                    profile[at + 6],
                    profile[at + 7],
                ]);
            }
        }
        panic!("no {signature:?} in the directory");
    }

    /// Whether the directory carries `signature` at all.
    fn has_tag(profile: &[u8], signature: &[u8; 4]) -> bool {
        let Some(count) = directory_count(profile) else {
            return false;
        };
        (132..132 + count * 12)
            .step_by(12)
            .any(|at| &profile[at..at + 4] == signature)
    }

    /// Truncation at every boundary a reader could trip on: the whole
    /// header and directory byte by byte, and — on the real fixtures,
    /// whose tags run to the end of the file — the middle of the CLUT
    /// nodes, where a short read is invisible unless the reader counts.
    #[test]
    fn truncated_profiles_are_refused_or_stay_in_contract() {
        let mut cuts = 0usize;
        for (name, bytes) in honest_small_profiles() {
            for len in 0..bytes.len() {
                assert_contract(&bytes[..len]);
                cuts += 1;
            }
            // The untruncated profile is the control: it must parse.
            assert!(
                assert_contract(&bytes).is_some(),
                "the honest {name} fixture must parse whole"
            );
        }
        // The cross-check fixtures are an order of magnitude bigger;
        // walk the last thirty kilobytes of each — the CLUT's nodes —
        // a node row at a time, where a hostile truncation hides: a
        // slice that no longer fits the file must be a refusal, not a
        // read past the end.
        for bytes in [
            lut16_lab_b2a_profile(),
            mba_lab_b2a_profile(),
            lut16_lab_a2b_profile(),
            mab_lab_a2b_profile(),
            mpe_lab_d2b_profile(),
        ] {
            let one_entry = bytes.len() - 132 - 12; // one tag, one entry
            let clut_start = bytes.len() - 17 * 17 * 17 * 3 * 2;
            for at in (clut_start..bytes.len()).step_by(17 * 3 * 2) {
                assert_contract(&bytes[..at]);
                assert_contract(&bytes[..at + 1]);
                cuts += 2;
            }
            assert!(
                assert_contract(&bytes[..one_entry]).is_none(),
                "a directory without its tag is not a transform"
            );
        }
        println!("truncation: {cuts} cuts");
    }

    /// A tag directory that lies: offsets past the end of the file, an
    /// offset and size whose sum overflows, a zero size, tags that
    /// overlap, duplicate entries, and a count the directory cannot
    /// hold. A lie is either named and refused, or — when the slice it
    /// describes happens to be honest — read like any other profile;
    /// what no lie may do is half-read a transform.
    #[test]
    fn a_lying_tag_directory_is_refused_or_stays_in_contract() {
        let two = [identity_table(2), identity_table(2), identity_table(2)];
        let clut = clut_nodes(2, |xyz| xyz);
        let mut lies = 0usize;
        for (name, bytes) in honest_small_profiles() {
            // Offsets and sizes that point outside the file, at the
            // header, into the directory, or nowhere at all.
            let len = bytes.len() as u32;
            for (offset, size) in [
                (u32::MAX, 1),
                (0xFFFF_FFF0, 0x20),
                (len - 5, 10),
                (len.saturating_sub(4), 4),
                (132, 20),
                (0, 132),
                (len / 2, len),
                (u32::MAX, u32::MAX),
                (16, 4),
            ] {
                for signature in [b"rXYZ", b"rTRC", b"B2A1", b"A2B1", b"D2B1"] {
                    let mut lying = bytes.clone();
                    if has_tag(&lying, signature) {
                        point_tag_at(&mut lying, signature, 0, offset, size);
                        assert_contract(&lying);
                        lies += 1;
                    }
                }
            }
            // A count the directory cannot hold is a corrupt profile,
            // not a large one; a count of zero is a profile without
            // tags, which is a refusal by another rule.
            let honest_count = be_u32(&bytes[128..132]);
            for count in [0u32, 1, 0xFFFF, 0x7FFF_FFFF, u32::MAX] {
                let mut lying = bytes.clone();
                lying[128..132].copy_from_slice(&count.to_be_bytes());
                let accepted = assert_contract(&lying);
                if count != honest_count {
                    assert!(
                        accepted.is_none(),
                        "{name} with a lying count of {count} must be refused"
                    );
                }
                lies += 1;
            }
            // A zero size is not a tag.
            for signature in [b"rXYZ", b"B2A1", b"A2B1"] {
                let mut lying = bytes.clone();
                if has_tag(&lying, signature) {
                    let offset = find_tag_offset(&lying, signature);
                    point_tag_at(&mut lying, signature, 0, offset, 0);
                    assert!(
                        assert_contract(&lying).is_none(),
                        "{name}: a zero-size tag must be refused"
                    );
                    lies += 1;
                }
            }
        }
        // Duplicates: the first entry wins. A valid tag first and a
        // lying one second still reads; a lying one first is a refusal
        // that must not fall back to the second.
        let honest = lut16_tag(&IDENTITY, &two, 2, &clut, &two);
        let honest_two = profile_with_tags(&[(b"B2A1", honest.clone()), (b"B2A1", honest.clone())]);
        let offset = find_tag_offset(&honest_two, b"B2A1");
        let with_two = |first: u32, second: u32| {
            let mut profile = honest_two.clone();
            point_tag_at(&mut profile, b"B2A1", 0, first, honest.len() as u32);
            point_tag_at(&mut profile, b"B2A1", 1, second, honest.len() as u32);
            profile
        };
        assert!(
            assert_contract(&with_two(offset, u32::MAX)).is_some(),
            "a valid tag before a lying duplicate still reads"
        );
        assert!(
            assert_contract(&with_two(u32::MAX, offset)).is_none(),
            "a lying first duplicate must not fall back to the second"
        );
        // Overlapping tags: two signatures describing the same slice.
        let mut overlapping =
            profile_with_tags(&[(b"B2A1", honest.clone()), (b"A2B1", honest.clone())]);
        point_tag_at(&mut overlapping, b"A2B1", 0, offset, honest.len() as u32);
        assert_contract(&overlapping);
        lies += 4;
        println!("lying directory: {lies} cases");
    }

    /// Consistent-looking headers with absurd payloads: CLUT grids too
    /// big to allocate, entry and element counts that disagree with the
    /// bytes behind them, curves at the one-entry and maximum sizes,
    /// and matrices a hair from singular. Each is a named refusal, or —
    /// when the payload is honest, just strange — an in-contract
    /// transform; none may panic or bake its way out of [0, 1].
    #[test]
    fn absurd_payloads_are_refused_or_stay_in_contract() {
        let two = [identity_table(2), identity_table(2), identity_table(2)];
        let clut = |grid: usize| clut_nodes(grid, |xyz| xyz);
        let mut cases = 0usize;

        // CLUT grids: a byte wider than the entry cap, the maximum a
        // grid byte can say, the impossible single point, and a grid
        // whose nodes are not there.
        for grid in [2u8, 88, 89, 255] {
            let tag = lut16_tag(&IDENTITY, &two, usize::from(grid), &clut(2), &two);
            let accepted = assert_contract(&profile_with_tags(&[(b"B2A1", tag)]));
            if grid > 88 {
                assert!(accepted.is_none(), "a grid of {grid} must be refused");
            }
            cases += 1;
        }
        // The largest grid the entry cap takes with its payload really
        // there: 88³ nodes is four megabytes of honest profile, and it
        // is a colour like any other.
        let full = lut16_tag(&IDENTITY, &two, 88, &clut(88), &two);
        assert!(
            assert_contract(&profile_with_tags(&[(b"B2A1", full)])).is_some(),
            "a complete 88^3 grid is the cap, not past it"
        );
        cases += 1;
        let mut grid_one = lut16_tag(&IDENTITY, &two, 1, &[], &two);
        grid_one[10] = 1;
        assert!(
            assert_contract(&profile_with_tags(&[(b"B2A1", grid_one)])).is_none(),
            "a grid of one point is not a CLUT"
        );
        cases += 1;
        // A grid of two with no nodes behind it is a refusal; a grid of
        // zero is the honest way to say "no CLUT", and the curves and
        // matrix it leaves are a transform like any other.
        let no_nodes = lut16_tag(&IDENTITY, &two, 2, &[], &two);
        assert!(
            assert_contract(&profile_with_tags(&[(b"B2A1", no_nodes.clone())])).is_none(),
            "a grid of two with no nodes must be refused"
        );
        let mut no_clut = no_nodes;
        no_clut[10] = 0;
        assert!(
            assert_contract(&profile_with_tags(&[(b"B2A1", no_clut)])).is_some(),
            "a table profile without a CLUT is still a transform"
        );
        cases += 2;

        // The same grids through the `mBA ` CLUT element, where the
        // precision byte is one more thing to lie about.
        for grid in [89u8, 255] {
            for precision in [0u8, 1, 2, 3] {
                let mut bytes = mba_clut_bytes([grid, grid, grid], &clut(2));
                bytes[16] = precision;
                bytes.truncate(20);
                let tag = mba_tag(None, None, None, Some(bytes), None);
                assert!(
                    assert_contract(&profile_with_tags(&[(b"B2A1", tag)])).is_none(),
                    "grid {grid}, precision {precision} must be refused"
                );
                cases += 1;
            }
        }

        // Entry counts: the one-entry table (a corrupt table, not a
        // gamma — that spelling belongs to `curv`), the zero table
        // (absent, by extension), the maximum `mft2` allows, one past
        // it, and the maximum with no payload behind it.
        let one = [identity_table(1), identity_table(1), identity_table(1)];
        let big = [
            identity_table(0x7FFF),
            identity_table(0x7FFF),
            identity_table(0x7FFF),
        ];
        for (input, output) in [
            (&one[..], &two[..]),
            (&two[..], &one[..]),
            (&big[..], &two[..]),
            (&two[..], &big[..]),
        ] {
            let input: &[Vec<f64>; 3] = (*input).try_into().unwrap();
            let output: &[Vec<f64>; 3] = (*output).try_into().unwrap();
            let mut tag = lut16_tag(&IDENTITY, input, 2, &clut(2), output);
            let accepted = assert_contract(&profile_with_tags(&[(b"B2A1", tag.clone())]));
            if input.len() == 1 || output.len() == 1 {
                assert!(accepted.is_none(), "one-entry tables must be refused");
            }
            cases += 1;
            // The maximum entry count with the payload missing behind
            // it — a count only the big variants can afford to lose.
            if input[0].len() == 0x7FFF {
                tag.truncate(tag.len() - 0x7FFF * 2);
                assert!(
                    assert_contract(&profile_with_tags(&[(b"B2A1", tag)])).is_none(),
                    "a 0x7FFF-entry table with no payload must be refused"
                );
                cases += 1;
            }
        }
        let over = [
            identity_table(0x8000),
            identity_table(0x8000),
            identity_table(0x8000),
        ];
        let over: &[Vec<f64>; 3] = &over;
        let tag = lut16_tag(&IDENTITY, over, 2, &clut(2), &two);
        assert!(
            assert_contract(&profile_with_tags(&[(b"B2A1", tag)])).is_none(),
            "an entry count past 0x7FFF must be refused"
        );
        cases += 1;

        // Curves at the extremes: the identity (a zero-count `curv`),
        // a one-entry gamma of zero, a negative and a huge gamma, a
        // `curv` count past anyone's payload, and every `para` kind
        // with parameters from the ends of the fixed-point range.
        // Each rides both the LUT path (as `mBA ` A curves) and the
        // matrix path (as TRCs), the two readers a curve can meet.
        let curv = |count: u32, entries: &[u16]| {
            let mut data = b"curv\0\0\0\0".to_vec();
            data.extend_from_slice(&count.to_be_bytes());
            for entry in entries {
                data.extend_from_slice(&entry.to_be_bytes());
            }
            data
        };
        let primaries = |curve: &[u8]| {
            profile_with_tags(&[
                (b"rXYZ", xyz_tag([0.436, 0.222, 0.014])),
                (b"gXYZ", xyz_tag([0.385, 0.717, 0.097])),
                (b"bXYZ", xyz_tag([0.143, 0.061, 0.714])),
                (b"rTRC", curve.to_vec()),
                (b"gTRC", curve.to_vec()),
                (b"bTRC", curve.to_vec()),
            ])
        };
        for data in [
            curv(0, &[]),
            curv(1, &[0]),
            curv(1, &[0x8000]),
            curv(1, &[0xFFFF]),
            curv(0xFFFF_FFFF, &[0, 0]),
            curv(0xFFFF, &[]),
            curv(2, &[0, 0xFFFF]),
            curv(3, &[0, 20_000, 10_000]),
        ] {
            let set = curves_blob(&[data.clone(), data.clone(), data.clone()]);
            let tag = mba_tag(
                Some(identity_curve_set()),
                None,
                None,
                Some(mba_clut_bytes([2, 2, 2], &clut(2))),
                Some(set),
            );
            assert_contract(&profile_with_pcs_and_tags(b"Lab ", &[(b"B2A1", tag)]));
            cases += 1;
            assert_contract(&primaries(&data));
            cases += 1;
        }
        for kind in 0u16..5 {
            for value in [i32::MIN, -65_536, 0, 65_536, i32::MAX] {
                let mut data = b"para\0\0\0\0".to_vec();
                data.extend_from_slice(&kind.to_be_bytes());
                data.extend_from_slice(&0u16.to_be_bytes());
                for _ in 0..7 {
                    data.extend_from_slice(&value.to_be_bytes());
                }
                assert_contract(&primaries(&data));
                cases += 1;
            }
        }

        // Matrix stages a hair from singular, exactly singular, and
        // scaled to the ends of the fixed-point range — through the
        // fixed-point `mAB ` element an inverted pipeline inverts, the
        // `mft` inline matrix the forward one reads, and the float
        // `matf`, where a hair from singular survives quantization.
        let near_fixed = [
            [1.0, 0.0, 0.0],
            [1.0 + 4.0 / 65_536.0, 0.0, 0.0],
            [0.0, 0.0, 1.0],
        ];
        let near_float = [[1.0, 0.0, 0.0], [1.0 + 1e-7, 0.0, 0.0], [0.0, 0.0, 1.0]];
        for matrix in [
            near_fixed,
            [[1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            [[32_768.0, -32_768.0, 32_768.0]; 3],
            [[1e-4, 0.0, 0.0], [0.0, 1e-4, 0.0], [0.0, 0.0, 1e-4]],
        ] {
            let tag = mab_tag(
                Some(identity_curve_set()),
                Some(matrix_element_bytes(&matrix, &[0.0; 3])),
                None,
                None,
                None,
            );
            assert_contract(&profile_with_pcs_and_tags(b"XYZ ", &[(b"A2B1", tag)]));
            cases += 1;
            let inline = lut16_tag(&matrix, &two, 2, &clut(2), &two);
            assert_contract(&profile_with_tags(&[(b"B2A1", inline)]));
            cases += 1;
        }
        let near = matf_element(&near_float, &[0.0; 3]);
        assert_contract(&profile_with_pcs_and_tags(
            b"Lab ",
            &[(b"D2B1", mpe_tag(&[near]))],
        ));
        cases += 1;

        // `mpet`: element counts the position table cannot hold,
        // offsets into the position table itself, elements with no
        // size, unknown signatures, and a count of zero.
        let identity_element = cvst_formula_set(0, &[1.0, 1.0, 0.0, 0.0]);
        let clut_element = clut_element([2, 2, 2], &clut(2));
        let honest = mpe_tag(&[identity_element.clone(), clut_element.clone()]);
        let mut lying = honest.clone();
        lying[12..16].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        assert!(
            assert_contract(&profile_with_tags(&[(b"B2D1", lying.clone())])).is_none(),
            "an element count past the payload must be refused"
        );
        cases += 1;
        for offset in [0u32, 4, 8, 12, 15] {
            let mut into_table = honest.clone();
            // The first element's offset, aimed back at the table.
            into_table[16..20].copy_from_slice(&offset.to_be_bytes());
            assert!(
                assert_contract(&profile_with_tags(&[(b"B2D1", into_table.clone())])).is_none(),
                "an element offset inside the position table must be refused"
            );
            cases += 1;
        }
        let mut zero_size = honest.clone();
        zero_size[16 + 4..16 + 8].copy_from_slice(&0u32.to_be_bytes());
        assert!(
            assert_contract(&profile_with_tags(&[(b"B2D1", zero_size)])).is_none(),
            "a zero-size element must be refused"
        );
        cases += 1;
        let mut unknown_element = identity_element.clone();
        unknown_element[0..4].copy_from_slice(b"xxxx");
        let unknown = mpe_tag(&[unknown_element, clut_element.clone()]);
        assert!(
            assert_contract(&profile_with_tags(&[(b"B2D1", unknown)])).is_none(),
            "an unknown element signature must be refused"
        );
        let mut zero = honest.clone();
        zero[12..16].copy_from_slice(&0u32.to_be_bytes());
        assert!(
            assert_contract(&profile_with_tags(&[(b"B2D1", zero)])).is_none(),
            "an empty position table is not a pipeline"
        );
        cases += 3;

        // A pipeline of many curve stages is legal by the letter and
        // its cost is a constant, not its size; a chain of CLUTs is
        // where an inverted bake multiplies, so five is a refusal.
        for count in [8usize, 64, 128] {
            let elements: Vec<Vec<u8>> = (0..count).map(|_| identity_element.clone()).collect();
            let tag = mpe_tag(&elements);
            let accepted = assert_contract(&profile_with_tags(&[(b"B2D1", tag)]));
            assert!(
                accepted.is_some(),
                "a pipeline of {count} small honest curve stages is still a profile"
            );
            cases += 1;
        }
        for (count, cluts) in [(8usize, 4usize), (64, 32), (256, 128)] {
            let elements: Vec<Vec<u8>> = (0..count)
                .map(|i| {
                    if i % 2 == 0 {
                        identity_element.clone()
                    } else {
                        clut_element.clone()
                    }
                })
                .collect();
            let tag = mpe_tag(&elements);
            let accepted = assert_contract(&profile_with_tags(&[(b"B2D1", tag)]));
            if cluts > PIPELINE_CLUT_CAP {
                assert!(
                    accepted.is_none(),
                    "a pipeline of {count} stages carries more CLUTs than the cap allows"
                );
            } else {
                assert!(
                    accepted.is_some(),
                    "a pipeline of {cluts} CLUTs is at the cap, not past it"
                );
            }
            cases += 1;
        }

        // A segmented curve at the segment cap, and one whose sampled
        // pieces overflow the sample cap: a small file either way, and
        // the reader must not trust either count.
        let mut many_breaks = b"curf\0\0\0\0".to_vec();
        many_breaks.extend_from_slice(&(SEGMENT_CAP as u16).to_be_bytes());
        many_breaks.extend_from_slice(&0u16.to_be_bytes());
        for i in 0..SEGMENT_CAP - 1 {
            many_breaks.extend_from_slice(&(i as f32).to_be_bytes());
        }
        for _ in 0..SEGMENT_CAP {
            many_breaks.extend_from_slice(b"parf\0\0\0\0");
            many_breaks.extend_from_slice(&0u16.to_be_bytes());
            many_breaks.extend_from_slice(&0u16.to_be_bytes());
            for param in [1.0f32, 1.0, 0.0, 0.0] {
                many_breaks.extend_from_slice(&param.to_be_bytes());
            }
        }
        assert_contract(&profile_with_tags(&[(
            b"B2D1",
            mpe_tag(&[
                cvst_element(&[many_breaks.clone(), many_breaks.clone(), many_breaks]),
                clut_element.clone(),
            ]),
        )]));
        cases += 1;
        let mut huge_samples = b"curf\0\0\0\0".to_vec();
        huge_samples.extend_from_slice(&1u16.to_be_bytes());
        huge_samples.extend_from_slice(&0u16.to_be_bytes());
        huge_samples.extend_from_slice(b"samf\0\0\0\0");
        huge_samples.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(
            assert_contract(&profile_with_tags(&[(
                b"B2D1",
                mpe_tag(&[cvst_element(&[
                    huge_samples.clone(),
                    huge_samples.clone(),
                    huge_samples,
                ])]),
            )]))
            .is_none(),
            "a sampled piece with no samples behind it must be refused"
        );
        cases += 1;

        println!("absurd payloads: {cases} cases");
    }

    /// One mutation of `bytes`: a bit flip, a set or cleared byte, a
    /// byte swap, a duplicated run, a reversed run, a zeroed run, or an
    /// endian swap at a word boundary — the ways a profile corrupts in
    /// the wild and the ways a hostile one is written.
    fn mutate(rng: &mut Rng, bytes: &[u8]) -> Vec<u8> {
        let mut out = bytes.to_vec();
        match rng.below(7) {
            0 => {
                let at = rng.below(out.len());
                out[at] ^= 1 << rng.below(8);
            }
            1 => {
                let at = rng.below(out.len());
                out[at] = rng.byte();
            }
            2 => {
                let at = rng.below(out.len());
                out[at] = if rng.below(2) == 0 { 0x00 } else { 0xFF };
            }
            3 => {
                let a = rng.below(out.len());
                let b = rng.below(out.len());
                out.swap(a, b);
            }
            4 => {
                // Duplicate a run, growing the file the way a writer
                // that repeats a node does.
                let start = rng.below(out.len());
                let len = (rng.below(16) + 1).min(out.len() - start);
                let run = out[start..start + len].to_vec();
                let at = rng.below(out.len());
                out.splice(at..at, run);
            }
            5 => {
                let start = rng.below(out.len());
                let len = (rng.below(16) + 1).min(out.len() - start);
                out[start..start + len].reverse();
            }
            _ => {
                let start = rng.below(out.len() - 3);
                let len = (rng.below(32) + 1).min(out.len() - start);
                for byte in &mut out[start..start + len] {
                    *byte = 0;
                }
            }
        }
        out
    }

    /// Mutations of the honest fixtures: whatever a flipped bit or a
    /// duplicated node does to a profile, the reader either refuses it
    /// or bakes a cube in contract. Forty mutants per forward fixture
    /// and fifteen per inverted one (260 over the nine fixtures, from a
    /// fixed seed): a failure replays.
    #[test]
    fn mutated_fixtures_are_refused_or_stay_in_contract() {
        let mut rng = Rng::new(0x1CC_F17F_2026);
        let mut cases = 0usize;
        let mut accepted = 0usize;
        for (name, bytes) in honest_small_profiles() {
            // The inverted flavours solve at bake time, so a mutant of
            // one costs an order of magnitude more than a mutant of a
            // forward flavour; the counts keep the sweep seconds-scale
            // while every flavour still meets its mutants.
            let mutants = if name.contains("A2B") || name.contains("D2B") {
                15
            } else {
                40
            };
            for index in 0..mutants {
                let mutant = mutate(&mut rng, &bytes);
                let started = Instant::now();
                let parsed = catch_unwind(|| DisplayTransform::for_profile(&mutant));
                let elapsed = started.elapsed();
                let reference = baseline();
                let budget = case_budget(reference);
                assert!(
                    elapsed < budget,
                    "{name} mutant #{index} baked for {elapsed:?}, past the \
                     {budget:?} budget (reference bake {reference:?}, budget is \
                     {CASE_BUDGET_FACTOR}x that clamped to \
                     {CASE_BUDGET_FLOOR:?}..={CASE_BUDGET_CEILING:?})"
                );
                if assert_in_contract(parsed).is_some() {
                    accepted += 1;
                }
                cases += 1;
            }
            // The unmutated control again: the mutations above must
            // have been measured against a profile that parses.
            assert!(
                assert_contract(&bytes).is_some(),
                "the honest {name} fixture must parse whole"
            );
        }
        println!("mutations: {cases} cases, {accepted} still parsed");
    }

    /// A CLUT degenerate in the middle, not the whole: one flat cell
    /// among valid ones, one folded cell among valid ones, and one
    /// flat cell in a real-sized 17³ grid where the solve has to work
    /// around it thousands of times over. The folded cell is a refusal
    /// — the pipeline must name it, not guess around it — and the flat
    /// one is underdetermined, so the answer just has to be in
    /// contract.
    #[test]
    fn a_clut_degenerate_in_the_middle_is_refused_or_bounded() {
        let two = [identity_table(2), identity_table(2), identity_table(2)];
        // Where one node of a grid lives in the f64 node array
        // `clut_nodes` builds: first channel slowest, three outputs.
        let node = |grid: usize, at: [usize; 3], channel: usize| {
            ((at[0] * grid + at[1]) * grid + at[2]) * 3 + channel
        };
        // One flat cell in a 9³ identity CLUT: every corner of the cell
        // at (3, 3, 3) says [0.4, 0.4, 0.4].
        let mut flat = clut_nodes(9, |xyz| xyz);
        for i in [3usize, 4] {
            for j in [3usize, 4] {
                for k in [3usize, 4] {
                    for channel in 0..3 {
                        flat[node(9, [i, j, k], channel)] = 0.4;
                    }
                }
            }
        }
        let tag = lut16_tag(&IDENTITY, &two, 9, &flat, &two);
        assert!(
            assert_contract(&profile_with_tags(&[(b"A2B1", tag)])).is_some(),
            "one flat cell among valid ones is invertible enough to take"
        );

        // One folded cell in the same grid: the whole x-face of the
        // cell is reversed, so the first axis runs backwards inside it
        // — a fold no honest profiler writes.
        let mut folded = clut_nodes(9, |xyz| xyz);
        for j in [3usize, 4] {
            for k in [3usize, 4] {
                for channel in 0..3 {
                    folded.swap(node(9, [3, j, k], channel), node(9, [4, j, k], channel));
                }
            }
        }
        let tag = lut16_tag(&IDENTITY, &two, 9, &folded, &two);
        assert!(
            assert_contract(&profile_with_tags(&[(b"A2B1", tag)])).is_none(),
            "a folded cell is a named refusal, not a guess"
        );

        // A flat slab at 17³, the size a real profiler ships, valued to
        // match the field around it — flat, not folded: a slab stuck in
        // at a value the field has already passed would fold the
        // boundary cells, and the orientation check refuses that the
        // same way it refused the folded cell above. The solve meets
        // this flat region thousands of times and has to stay bounded
        // every one of them.
        let mut flat17 = clut_nodes(17, |device| {
            [
                device[0].powf(2.2),
                device[1].powf(2.2),
                device[2].powf(2.2),
            ]
        });
        let slab = (8.0 / 16.0f64).powf(2.2);
        for i in 0..17 * 3 {
            flat17[node(17, [8, 8, 8], 0) + i] = slab;
        }
        let tag = lut16_tag(&IDENTITY, &two, 17, &flat17, &two);
        assert!(
            assert_contract(&profile_with_pcs_and_tags(b"XYZ ", &[(b"A2B1", tag)])).is_some(),
            "a flat slab in an honest 17³ is still a profile"
        );
        // The same slab at a value the field has passed — 0.4 where
        // the field says 0.2 — folds at its boundary, which is a
        // refusal.
        let mut folded17 = flat17;
        for i in 0..17 * 3 {
            folded17[node(17, [8, 8, 8], 0) + i] = 0.4;
        }
        let tag = lut16_tag(&IDENTITY, &two, 17, &folded17, &two);
        assert!(
            assert_contract(&profile_with_pcs_and_tags(b"XYZ ", &[(b"A2B1", tag)])).is_none(),
            "a slab that folds the boundary cells is a named refusal"
        );

        // A CLUT whose outputs no incoming PCS value ever reaches: the
        // parse-time checks all pass — the table is finite, oriented
        // and spans every axis — and every vertex of the bake takes
        // the bounded out-of-gamut fallback instead. That fallback is
        // the most expensive thing a single stage can do (about 0.9 s
        // for the whole cube in debug), it is also what an honest
        // narrow-gamut display does with the colours it cannot show,
        // and the cap on CLUT stages is what keeps a hostile chain of
        // such tables from multiplying it.
        let unreachable = clut_element(
            [2, 2, 2],
            &clut_nodes(2, |xyz| [xyz[0] + 1.5, xyz[1] + 1.5, xyz[2] + 1.5]),
        );
        let identity = cvst_formula_set(0, &[1.0, 1.0, 0.0, 0.0]);
        let tag = mpe_tag(&[identity.clone(), unreachable, identity]);
        assert!(
            assert_contract(&profile_with_pcs_and_tags(b"Lab ", &[(b"D2B1", tag)])).is_some(),
            "a CLUT out of the PCS's reach is a profile, clamped"
        );
        println!("degenerate cells: 6 cases");
    }

    /// `map` is the renderer's entry point, and the cube is not the
    /// only thing that goes through it: anything can arrive, and NaN
    /// channels out are black pixels, not colours. Every flavour of
    /// profile must agree.
    #[test]
    fn nan_and_extreme_inputs_map_to_finite_values_for_every_flavour() {
        for (name, bytes) in honest_small_profiles() {
            let transform = assert_contract(&bytes).expect("the honest fixture parses");
            for input in [
                [f64::NAN; 3],
                [f64::NAN, 0.0, 1.0],
                [0.0, f64::NAN, 0.5],
                [f64::INFINITY; 3],
                [f64::NEG_INFINITY, 0.5, f64::INFINITY],
                [-7.0, 8.0, 0.5],
            ] {
                let out = transform.map(input);
                for channel in out {
                    assert!(
                        channel.is_finite() && (0.0..=1.0).contains(&channel),
                        "{name}: map({input:?}) = {out:?}"
                    );
                }
            }
        }
    }

    /// believed: a 33³ forward (`B2A`) profile and a 33³ inverted
    /// (`A2B`) one, both the same displays the cross-check fixtures
    /// describe, then the hostile constants the harness states — the
    /// out-of-gamut fallback once and at the four-stage cap. Run with
    /// `cargo test --release -- --ignored --nocapture bake` and read
    /// the lines it prints; debug numbers come from the same test
    /// without `--release`.
    #[test]
    #[ignore]
    fn dump_bake_times() {
        let started = Instant::now();
        DisplayTransform::for_profile(&reference_profile()).expect("the forward profile parses");
        println!("33^3 forward bake: {:?}", started.elapsed());

        let inverted = mab_tag(
            Some(identity_curve_set()),
            None,
            None,
            Some(mba_clut_bytes(
                [33, 33, 33],
                &clut_nodes(33, |linear| {
                    let xyz = pcs_from_linear(linear);
                    [
                        xyz[0] * XYZ_PCS_SCALE,
                        xyz[1] * XYZ_PCS_SCALE,
                        xyz[2] * XYZ_PCS_SCALE,
                    ]
                }),
            )),
            Some(gamma_curve_set(2.2)),
        );
        let started = Instant::now();
        DisplayTransform::for_profile(&profile_with_pcs_and_tags(b"XYZ ", &[(b"A2B1", inverted)]))
            .expect("the inverted profile parses");
        println!("33^3 inverted bake: {:?}", started.elapsed());

        // The hostile constants the harness states: the out-of-gamut
        // fallback a narrow-gamut display or a lying CLUT puts every
        // vertex on, once and at the four-stage cap.
        let unreachable = |shift: f64| {
            clut_element(
                [2, 2, 2],
                &clut_nodes(2, move |xyz| {
                    [xyz[0] + shift, xyz[1] + shift, xyz[2] + shift]
                }),
            )
        };
        let identity = cvst_formula_set(0, &[1.0, 1.0, 0.0, 0.0]);
        let single = mpe_tag(&[identity.clone(), unreachable(1.5), identity.clone()]);
        let started = Instant::now();
        DisplayTransform::for_profile(&profile_with_pcs_and_tags(b"Lab ", &[(b"D2B1", single)]))
            .expect("the unreachable-CLUT profile parses");
        println!(
            "one unreachable CLUT (fallback constant): {:?}",
            started.elapsed()
        );
        let chain = mpe_tag(&[
            identity.clone(),
            unreachable(1.5),
            identity.clone(),
            unreachable(1.5),
            identity.clone(),
            unreachable(1.5),
            identity.clone(),
            unreachable(1.5),
        ]);
        let started = Instant::now();
        DisplayTransform::for_profile(&profile_with_pcs_and_tags(b"Lab ", &[(b"D2B1", chain)]))
            .expect("the four-stage chain parses");
        println!(
            "four unreachable CLUTs (legal hostile worst): {:?}",
            started.elapsed()
        );
    }
}

/// The ΔE00 helper matches published reference pairs from Sharma, Wu and
/// Dalal (2005).
#[test]
fn ciede2000_matches_the_sharma_reference_pairs() {
    let pairs = [
        ([50.0, 2.6772, -79.7751], [50.0, 0.0, -82.7485], 2.0425),
        ([50.0, 3.1571, -77.2803], [50.0, 0.0, -82.7485], 2.8615),
        ([50.0, 2.8361, -74.0200], [50.0, 0.0, -82.7485], 3.4412),
        ([50.0, -1.3802, -84.2814], [50.0, 0.0, -82.7485], 1.0000),
        ([50.0, 0.0, 0.0], [50.0, -1.0, 2.0], 2.3669),
        ([50.0, 2.5, 0.0], [73.0, 25.0, -18.0], 27.1492),
        ([50.0, 2.5, 0.0], [61.0, -5.0, 29.0], 22.8977),
        ([50.0, 2.5, 0.0], [50.0, 3.2972, 0.0], 1.0000),
        ([50.0, 2.5, 0.0], [50.0, 1.8634, 0.5757], 1.0000),
        ([50.0, 2.5, 0.0], [50.0, 2.5, 0.0], 0.0),
    ];
    for (lab1, lab2, wanted) in pairs {
        let got = ciede2000(lab1, lab2);
        assert!(
            (got - wanted).abs() < 1e-4,
            "ΔE00({lab1:?}, {lab2:?}) is {got}, reference says {wanted}"
        );
    }
}
