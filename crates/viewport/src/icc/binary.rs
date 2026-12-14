// SPDX-License-Identifier: GPL-3.0-or-later
//
// Big-endian ICC primitive readers and tag directory lookup.

pub(super) fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

pub(super) fn be_i32(bytes: &[u8]) -> i32 {
    i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

pub(super) fn be_u16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

/// An ICC float32: big-endian IEEE 754, widened to f64 for the arithmetic.
pub(super) fn be_f32(bytes: &[u8]) -> f64 {
    f64::from(f32::from_bits(u32::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3],
    ])))
}

/// Whether the profile's 128-byte header is one this reader can act on.
///
/// Checked once, before any tag is looked up, so every consumer — the
/// display transform and the `vcgt` calibration ramp alike — refuses the
/// same files for the same reasons instead of one half of a profile being
/// applied while the other is quietly dropped. A file has to:
///
/// * be long enough to hold a header and a tag count (132 bytes),
/// * carry the `acsp` signature that identifies an ICC profile,
/// * be a monitor (`mntr`) profile at a version this reader knows (2.x or
///   4.x): an RGB *input* profile, though it passes every other check, is
///   not a description of this screen and must not be inverted into one,
/// * describe an `RGB ` device space (an XYZ/Lab/CMYK/GRAY device space is
///   not what a display pipeline on this compositor consumes), and
/// * declare a PCS (`XYZ ` or `Lab `) whose colour the reader understands.
///
/// The version is the high byte of the header's version field (bytes 8..12):
/// the ICC major version. 2 and 4 are real; 0, 1, 3, 5 and anything else is
/// a header this reader was never written against, and guessing at it is
/// what the gate exists to stop.
///
/// All slices below are gated on the length, so this never reads out of
/// bounds and a truncated file is refused rather than half-read.
pub(super) fn header_ok(profile: &[u8]) -> bool {
    if profile.len() < 132 {
        return false;
    }
    &profile[36..40] == b"acsp"
        && &profile[12..16] == b"mntr"
        && matches!(profile[8], 2 | 4)
        && &profile[16..20] == b"RGB "
        && matches!(&profile[20..24], b"XYZ " | b"Lab ")
}

/// Whether a tag is absent from the directory, points outside the file, or has
/// a slice ready to parse.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TagLookup<'a> {
    Absent,
    InvalidSlice,
    Present(&'a [u8]),
}

/// Find one tag's data in a profile, distinguishing an absent tag from a
/// directory entry whose offset or size points past the end of the file.
///
/// A profile whose header fails `header_ok` is reported as `InvalidSlice`
/// rather than `Absent`: the difference matters, because `Absent` means "this
/// file is a profile that does not carry the tag" while a bad header means
/// "this is not a profile this reader can use at all". Callers turn the
/// latter into a refusal.
pub(super) fn lookup_tag<'a>(profile: &'a [u8], signature: &[u8; 4]) -> TagLookup<'a> {
    if !header_ok(profile) {
        return TagLookup::InvalidSlice;
    }
    let count = be_u32(&profile[128..132]) as usize;
    if count > (profile.len() - 132) / 12 {
        return TagLookup::InvalidSlice;
    }
    let wanted = u32::from_be_bytes(*signature);
    for at in (132..132 + count * 12).step_by(12) {
        if be_u32(&profile[at..at + 4]) != wanted {
            continue;
        }
        let offset = be_u32(&profile[at + 4..at + 8]) as usize;
        let size = be_u32(&profile[at + 8..at + 12]) as usize;
        let Some(end) = offset.checked_add(size) else {
            return TagLookup::InvalidSlice;
        };
        if size == 0 || end > profile.len() {
            return TagLookup::InvalidSlice;
        }
        return TagLookup::Present(&profile[offset..end]);
    }
    TagLookup::Absent
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 132-byte header this reader accepts, followed by `count` zero
    /// tag-directory entries (so nothing is present).
    fn profile(device: &[u8; 4], pcs: &[u8; 4], signature: &[u8; 4], count: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; 132 + 12 * count as usize];
        bytes[8] = 4;
        bytes[12..16].copy_from_slice(b"mntr");
        bytes[16..20].copy_from_slice(device);
        bytes[20..24].copy_from_slice(pcs);
        bytes[36..40].copy_from_slice(signature);
        bytes[128..132].copy_from_slice(&count.to_be_bytes());
        bytes
    }

    #[test]
    fn header_ok_refuses_short_and_non_display_profiles() {
        assert!(!header_ok(&[]));
        assert!(!header_ok(&[0u8; 131]), "a truncated header is refused");
        assert!(header_ok(&profile(b"RGB ", b"XYZ ", b"acsp", 0)));

        // The `acsp` signature, an RGB device space and a supported PCS are
        // each required on their own.
        assert!(!header_ok(&profile(b"RGB ", b"XYZ ", b"nope", 0)));
        for device in [b"CMYK", b"GRAY", b"Lab ", b"XYZ "] {
            assert!(
                !header_ok(&profile(device, b"XYZ ", b"acsp", 0)),
                "a {device:?} device space is refused"
            );
        }
        for pcs in [b"CMYK", b"gray", b"    "] {
            assert!(
                !header_ok(&profile(b"RGB ", pcs, b"acsp", 0)),
                "a {pcs:?} PCS is refused"
            );
        }
        assert!(header_ok(&profile(b"RGB ", b"Lab ", b"acsp", 0)));

        // A profile class other than `mntr` — an input profile named as a
        // display wants one — and an unknown major version are each refused
        // on their own: everything else about the file can be honest.
        for class in [b"scnr", b"prtr", b"link", b"    "] {
            let mut bytes = profile(b"RGB ", b"XYZ ", b"acsp", 0);
            bytes[12..16].copy_from_slice(class);
            assert!(!header_ok(&bytes), "a {class:?} profile class is refused");
        }
        for version in [0u8, 1, 3, 5, 0xFF] {
            let mut bytes = profile(b"RGB ", b"XYZ ", b"acsp", 0);
            bytes[8] = version;
            assert!(!header_ok(&bytes), "version major {version} is refused");
        }
        // v2 is a real major version too.
        let mut bytes = profile(b"RGB ", b"XYZ ", b"acsp", 0);
        bytes[8] = 2;
        assert!(header_ok(&bytes), "a v2 profile is accepted");
    }

    #[test]
    fn a_bad_header_is_an_invalid_slice_not_an_absent_tag() {
        let mut bad = profile(b"RGB ", b"XYZ ", b"acsp", 0);
        bad[16..20].copy_from_slice(b"CMYK");
        assert_eq!(lookup_tag(&bad, b"vcgt"), TagLookup::InvalidSlice);
    }

    #[test]
    fn lookup_tag_rejects_short_profiles_and_out_of_bounds_slices() {
        assert_eq!(lookup_tag(&[0u8; 131], b"vcgt"), TagLookup::InvalidSlice);

        // An honest header with a zero tag count has no tags at all.
        assert_eq!(
            lookup_tag(&profile(b"RGB ", b"XYZ ", b"acsp", 0), b"vcgt"),
            TagLookup::Absent
        );

        // A count larger than the directory the file actually holds.
        let mut lying = profile(b"RGB ", b"XYZ ", b"acsp", 0);
        lying[128..132].copy_from_slice(&1u32.to_be_bytes());
        assert_eq!(lookup_tag(&lying, b"vcgt"), TagLookup::InvalidSlice);

        // 1-tag directory claiming an offset past EOF returns InvalidSlice.
        let mut bad_offset = profile(b"RGB ", b"XYZ ", b"acsp", 1);
        bad_offset[132..136].copy_from_slice(b"vcgt");
        bad_offset[136..140].copy_from_slice(&200u32.to_be_bytes());
        bad_offset[140..144].copy_from_slice(&16u32.to_be_bytes());
        assert_eq!(lookup_tag(&bad_offset, b"vcgt"), TagLookup::InvalidSlice);
    }

    #[test]
    fn a_present_tag_returns_its_whole_slice() {
        let mut bytes = profile(b"RGB ", b"XYZ ", b"acsp", 1);
        bytes[132..136].copy_from_slice(b"vcgt");
        bytes[136..140].copy_from_slice(&144u32.to_be_bytes());
        bytes[140..144].copy_from_slice(&4u32.to_be_bytes());
        bytes.extend_from_slice(b"data");
        assert_eq!(lookup_tag(&bytes, b"vcgt"), TagLookup::Present(b"data"));
    }
}
