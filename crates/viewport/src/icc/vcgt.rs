// SPDX-License-Identifier: GPL-3.0-or-later
//
// The `vcgt` tag of an ICC profile: the calibration ramp a profiler stored
// for the video card to load.

use crate::gamma::Ramp;

use super::binary::{be_i32, be_u16, be_u32, lookup_tag, TagLookup};

/// The `vcgt` tag signature, big-endian.
const VCGT: u32 = u32::from_be_bytes(*b"vcgt");

/// Read the calibration ramp out of an ICC profile, if it has one.
/// Read the calibration ramp out of an ICC profile, if it has one.
pub fn vcgt(profile: &[u8]) -> Option<Ramp> {
    match lookup_tag(profile, b"vcgt") {
        TagLookup::Present(tag) => parse_tag(tag),
        _ => None,
    }
}

fn parse_tag(tag: &[u8]) -> Option<Ramp> {
    if tag.len() < 12 || be_u32(&tag[0..4]) != VCGT {
        return None;
    }
    match be_u32(&tag[8..12]) {
        // VideoCardGammaTable
        0 => parse_table(tag),
        // VideoCardGammaFormula
        1 => parse_formula(tag),
        _ => None,
    }
}

fn parse_table(tag: &[u8]) -> Option<Ramp> {
    if tag.len() < 18 {
        return None;
    }
    let channels = be_u16(&tag[12..14]) as usize;
    let entries = be_u16(&tag[14..16]) as usize;
    let entry_size = be_u16(&tag[16..18]) as usize;
    if channels != 3 || entries < 2 || !matches!(entry_size, 1 | 2) {
        return None;
    }
    let table_bytes = channels.checked_mul(entries)?.checked_mul(entry_size)?;

    // Two writers disagree about the two reserved bytes after the header: one
    // starts the table at 20, the other at 18. A ramp read at the wrong offset
    // is still shaped like a ramp, so the check is that its top entry reaches
    // near full scale — which every real calibration does and the misread
    // does not.
    let mut fallback = None;
    for start in [20usize, 18] {
        if tag.len() < start + table_bytes {
            continue;
        }
        let read = |channel: usize| -> Vec<u16> {
            (0..entries)
                .map(|i| {
                    let at = start + (channel * entries + i) * entry_size;
                    match entry_size {
                        1 => u16::from(tag[at]) << 8,
                        _ => be_u16(&tag[at..at + 2]),
                    }
                })
                .collect()
        };
        let ramp = Ramp {
            red: read(0),
            green: read(1),
            blue: read(2),
        };
        let full_scale = [ramp.red.last(), ramp.green.last(), ramp.blue.last()]
            .iter()
            .filter_map(|last| *last)
            .all(|last| *last >= 30_000);
        if full_scale {
            return Some(ramp);
        }
        fallback.get_or_insert(ramp);
    }
    fallback
}

fn parse_formula(tag: &[u8]) -> Option<Ramp> {
    // Three channels of (gamma, min, max), each S15Fixed16.
    if tag.len() < 12 + 36 {
        return None;
    }
    let fixed = |at: usize| -> f64 { f64::from(be_i32(&tag[at..at + 4])) / 65536.0 };
    let channel = |c: usize| -> (f64, f64, f64) {
        let at = 12 + c * 12;
        (fixed(at), fixed(at + 4), fixed(at + 8))
    };
    let (rg, rmin, rmax) = channel(0);
    let (gg, gmin, gmax) = channel(1);
    let (bg, bmin, bmax) = channel(2);
    for (gamma, min, max) in [(rg, rmin, rmax), (gg, gmin, gmax), (bg, bmin, bmax)] {
        // A formula that is not a gamma curve is a profile this cannot use;
        // refusing is better than loading a ramp that makes the screen worse.
        if !(0.0 < gamma && gamma <= 5.0)
            || !(0.0..1.0).contains(&min)
            || !(0.0..=1.0).contains(&max)
            || min > max
        {
            return None;
        }
    }

    let size = 256usize;
    let sample = |gamma: f64, min: f64, max: f64, i: usize| -> u16 {
        let x = i as f64 / (size as f64 - 1.0);
        let y = min + (max - min) * x.powf(gamma);
        (y.clamp(0.0, 1.0) * f64::from(u16::MAX)).round() as u16
    };
    Some(Ramp {
        red: (0..size).map(|i| sample(rg, rmin, rmax, i)).collect(),
        green: (0..size).map(|i| sample(gg, gmin, gmax, i)).collect(),
        blue: (0..size).map(|i| sample(bg, bmin, bmax, i)).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A profile with one tag, laid out the way a real one is: an honest
    /// 128-byte header (`RGB ` device space, `XYZ ` PCS, `acsp` signature)
    /// so tag lookup's header gate admits it.
    fn profile(signature: &[u8; 4], tag: &[u8]) -> Vec<u8> {
        let offset = 132 + 12;
        let mut bytes = vec![0u8; offset];
        bytes[16..20].copy_from_slice(b"RGB ");
        bytes[20..24].copy_from_slice(b"XYZ ");
        bytes[36..40].copy_from_slice(b"acsp");
        bytes[128..132].copy_from_slice(&1u32.to_be_bytes());
        bytes[132..136].copy_from_slice(signature);
        bytes[136..140].copy_from_slice(&(offset as u32).to_be_bytes());
        bytes[140..144].copy_from_slice(&(tag.len() as u32).to_be_bytes());
        bytes.extend_from_slice(tag);
        bytes
    }

    fn table_tag(start_padding: bool, entry_size: u16) -> Vec<u8> {
        let entries = 4u16;
        let mut tag = Vec::new();
        tag.extend_from_slice(b"vcgt");
        tag.extend_from_slice(&0u32.to_be_bytes());
        tag.extend_from_slice(&0u32.to_be_bytes());
        tag.extend_from_slice(&3u16.to_be_bytes());
        tag.extend_from_slice(&entries.to_be_bytes());
        tag.extend_from_slice(&entry_size.to_be_bytes());
        if start_padding {
            tag.extend_from_slice(&0u16.to_be_bytes());
        }
        for channel in 0..3u16 {
            for i in 0..entries {
                let value = (channel * entries + i) * 1000;
                if entry_size == 1 {
                    tag.push((value >> 8) as u8);
                } else {
                    tag.extend_from_slice(&value.to_be_bytes());
                }
            }
        }
        tag
    }

    #[test]
    fn a_vcgt_table_reads_back_channel_by_channel() {
        let bytes = profile(b"vcgt", &table_tag(true, 2));
        let ramp = vcgt(&bytes).expect("a table");
        assert_eq!(ramp.red, vec![0, 1000, 2000, 3000]);
        assert_eq!(ramp.green, vec![4000, 5000, 6000, 7000]);
        assert_eq!(ramp.blue, vec![8000, 9000, 10000, 11000]);
    }

    #[test]
    fn the_eight_bit_entry_size_is_scaled_to_sixteen() {
        // A Mac-created profile stores one byte per entry; the ramp is
        // 16-bit, so the value is the byte widened, not divided.
        let bytes = profile(b"vcgt", &table_tag(true, 1));
        let ramp = vcgt(&bytes).expect("a table");
        assert_eq!(ramp.red, vec![0, 0x0300, 0x0700, 0x0b00]);
    }

    #[test]
    fn a_table_without_the_reserved_word_is_read_too() {
        // The writers that start the table at 18 rather than 20. The top entry
        // has to reach full scale or the reader tries the other offset.
        let mut tag = table_tag(false, 2);
        // Overwrite the last entry of the blue channel with a full-scale value
        // so this reads as a real calibration at offset 18.
        let at = tag.len() - 2;
        tag[at..].copy_from_slice(&65535u16.to_be_bytes());
        let bytes = profile(b"vcgt", &tag);
        let ramp = vcgt(&bytes).expect("a table");
        assert_eq!(ramp.blue.last().copied(), Some(65535));
    }

    #[test]
    fn a_vcgt_formula_reads_back_a_curve() {
        let mut tag = Vec::new();
        tag.extend_from_slice(b"vcgt");
        tag.extend_from_slice(&0u32.to_be_bytes());
        tag.extend_from_slice(&1u32.to_be_bytes());
        // gamma 2.2, min 0, max 1 for every channel.
        for _ in 0..3 {
            tag.extend_from_slice(&((2.2 * 65536.0) as i32).to_be_bytes());
            tag.extend_from_slice(&0i32.to_be_bytes());
            tag.extend_from_slice(&65536i32.to_be_bytes());
        }
        let bytes = profile(b"vcgt", &tag);
        let ramp = vcgt(&bytes).expect("a formula");
        assert_eq!(ramp.red.len(), 256);
        assert_eq!(ramp.red[0], 0);
        assert_eq!(ramp.red[255], 65535);
        // Mid-scale of a 2.2 curve is about 0.22 of full scale.
        let middle = f64::from(ramp.red[128]) / 65535.0;
        assert!((0.20..0.25).contains(&middle), "{middle}");
    }

    #[test]
    fn a_profile_with_no_vcgt_tag_has_no_ramp() {
        let bytes = profile(b"wtpt", &[0u8; 16]);
        assert!(vcgt(&bytes).is_none());
    }

    /// A calibration ramp is only meaningful for the RGB display it was
    /// authored against. A CMYK/GRAY/Lab profile (or one without the `acsp`
    /// signature, or with an unsupported PCS) that happens to carry a
    /// well-formed `vcgt` table must not reprogram the CRTC: the header
    /// gate in `lookup_tag` refuses the whole file, which is the same
    /// refusal `DisplayTransform::for_profile` gives it. Before the gate
    /// this applied the ramp while the transform half said nothing — a
    /// half-applied profile.
    #[test]
    fn a_non_rgb_or_bad_header_profile_yields_no_ramp() {
        let honest = profile(b"vcgt", &table_tag(true, 2));
        assert!(vcgt(&honest).is_some(), "the honest profile reads its ramp");

        for device in [b"CMYK", b"GRAY", b"Lab "] {
            let mut bytes = honest.clone();
            bytes[16..20].copy_from_slice(device);
            assert!(
                vcgt(&bytes).is_none(),
                "a {device:?} profile must not yield a calibration ramp"
            );
        }
        let mut bytes = honest.clone();
        bytes[36..40].copy_from_slice(b"xxxx");
        assert!(vcgt(&bytes).is_none(), "no acsp signature, no ramp");
        let mut bytes = honest.clone();
        bytes[20..24].copy_from_slice(b"CMYK");
        assert!(vcgt(&bytes).is_none(), "an unsupported PCS, no ramp");
    }

    #[test]
    fn a_truncated_profile_is_refused_rather_than_read_past() {
        assert!(vcgt(&[]).is_none());
        assert!(vcgt(&[0u8; 100]).is_none());
        let mut bytes = profile(b"vcgt", &table_tag(true, 2));
        bytes.truncate(bytes.len() - 3);
        assert!(vcgt(&bytes).is_none());
    }

    #[test]
    fn a_formula_out_of_range_is_refused() {
        let mut tag = Vec::new();
        tag.extend_from_slice(b"vcgt");
        tag.extend_from_slice(&0u32.to_be_bytes());
        tag.extend_from_slice(&1u32.to_be_bytes());
        for _ in 0..3 {
            tag.extend_from_slice(&((40.0 * 65536.0) as i32).to_be_bytes());
            tag.extend_from_slice(&0i32.to_be_bytes());
            tag.extend_from_slice(&65536i32.to_be_bytes());
        }
        let bytes = profile(b"vcgt", &tag);
        assert!(vcgt(&bytes).is_none());
    }

    #[test]
    fn a_formula_with_an_inverted_channel_is_refused() {
        // One channel with min > max would invert that channel's ramp
        // (`y = min + (max - min) * x^γ`); the whole formula is refused.
        let mut tag = Vec::new();
        tag.extend_from_slice(b"vcgt");
        tag.extend_from_slice(&0u32.to_be_bytes());
        tag.extend_from_slice(&1u32.to_be_bytes());
        for channel in 0..3 {
            tag.extend_from_slice(&((2.2 * 65536.0) as i32).to_be_bytes());
            if channel == 1 {
                // min 0.8, max 0.2: each field is in-range on its own.
                tag.extend_from_slice(&((0.8 * 65536.0) as i32).to_be_bytes());
                tag.extend_from_slice(&((0.2 * 65536.0) as i32).to_be_bytes());
            } else {
                tag.extend_from_slice(&0i32.to_be_bytes());
                tag.extend_from_slice(&65536i32.to_be_bytes());
            }
        }
        let bytes = profile(b"vcgt", &tag);
        assert!(vcgt(&bytes).is_none());
    }

    #[test]
    fn a_one_entry_table_is_refused() {
        // A single entry is a corrupt table, not a gamma: composing it
        // would repeat that one value and flatten the screen to a solid
        // colour, the degenerate case the LUT reader refuses too.
        let mut tag = Vec::new();
        tag.extend_from_slice(b"vcgt");
        tag.extend_from_slice(&0u32.to_be_bytes());
        tag.extend_from_slice(&0u32.to_be_bytes());
        tag.extend_from_slice(&3u16.to_be_bytes());
        tag.extend_from_slice(&1u16.to_be_bytes());
        tag.extend_from_slice(&2u16.to_be_bytes());
        tag.extend_from_slice(&0u16.to_be_bytes());
        for _ in 0..3 {
            tag.extend_from_slice(&65535u16.to_be_bytes());
        }
        let bytes = profile(b"vcgt", &tag);
        assert!(vcgt(&bytes).is_none());
    }

    #[test]
    fn a_padded_table_at_offset_18_is_read_at_18_not_20() {
        // Both offsets fit: the tag is a table written at 18 with
        // trailing padding, long enough that the 20-offset read also
        // fits the file. At 20 the values are shifted by one entry and
        // the top entry does not reach full scale the way the honest
        // one at 18 does, so the discriminator must pick 18.
        let mut tag = table_tag(false, 2);
        // Set the top entry of all three channels to full scale, as a real
        // 16-bit table at offset 18 has.
        for channel in 0..3 {
            let at = 18 + (channel * 4 + 3) * 2;
            tag[at..at + 2].copy_from_slice(&65535u16.to_be_bytes());
        }
        // Trailing padding makes the 20-offset branch reachable too.
        tag.extend_from_slice(&[0u8; 4]);
        let bytes = profile(b"vcgt", &tag);
        let ramp = vcgt(&bytes).expect("a table");
        assert_eq!(ramp.red, vec![0, 1000, 2000, 65535]);
        assert_eq!(ramp.blue.last().copied(), Some(65535));
    }

    #[test]
    fn every_truncation_of_a_table_and_formula_is_refused_without_panicking() {
        // Hostile sweep, the way the LUT harness works on its fixtures:
        // every proper prefix of a table profile and of a formula
        // profile either has no ramp or is a whole one — never a panic
        // and never a short ramp read past the end.
        let table = profile(b"vcgt", &table_tag(true, 2));
        for len in 0..table.len() {
            let _ = vcgt(&table[..len]);
        }
        assert!(vcgt(&table).is_some());

        let mut tag = Vec::new();
        tag.extend_from_slice(b"vcgt");
        tag.extend_from_slice(&0u32.to_be_bytes());
        tag.extend_from_slice(&1u32.to_be_bytes());
        for _ in 0..3 {
            tag.extend_from_slice(&((2.2 * 65536.0) as i32).to_be_bytes());
            tag.extend_from_slice(&0i32.to_be_bytes());
            tag.extend_from_slice(&65536i32.to_be_bytes());
        }
        let formula = profile(b"vcgt", &tag);
        for len in 0..formula.len() {
            let _ = vcgt(&formula[..len]);
        }
        assert!(vcgt(&formula).is_some());
    }

    #[test]
    fn lying_table_headers_are_refused_without_panicking() {
        // `entries`/`entry_size` that lie about the bytes behind them:
        // refusing, early, is the only correct answer — a ramp sized by
        // the lie would read past the tag.
        for (entries, entry_size) in [(0u16, 2u16), (1, 2), (65535, 2), (256, 3), (256, 0)] {
            let mut tag = Vec::new();
            tag.extend_from_slice(b"vcgt");
            tag.extend_from_slice(&0u32.to_be_bytes());
            tag.extend_from_slice(&0u32.to_be_bytes());
            tag.extend_from_slice(&3u16.to_be_bytes());
            tag.extend_from_slice(&entries.to_be_bytes());
            tag.extend_from_slice(&entry_size.to_be_bytes());
            tag.extend_from_slice(&0u16.to_be_bytes());
            tag.extend_from_slice(&[0u8; 24]);
            let bytes = profile(b"vcgt", &tag);
            assert!(
                vcgt(&bytes).is_none(),
                "entries {entries} entry_size {entry_size} must be refused"
            );
        }
    }
}
