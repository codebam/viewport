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
pub(super) fn lookup_tag<'a>(profile: &'a [u8], signature: &[u8; 4]) -> TagLookup<'a> {
    if profile.len() < 132 {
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

    #[test]
    fn lookup_tag_rejects_short_profiles_and_out_of_bounds_slices() {
        assert_eq!(lookup_tag(&[0u8; 131], b"vcgt"), TagLookup::InvalidSlice);

        // Minimal 132-byte header + tag count 0 returns Absent.
        let header_only = vec![0u8; 132];
        assert_eq!(lookup_tag(&header_only, b"vcgt"), TagLookup::Absent);

        // 1-tag directory claiming an offset past EOF returns InvalidSlice.
        let mut bad_offset = vec![0u8; 144];
        bad_offset[128..132].copy_from_slice(&1u32.to_be_bytes());
        bad_offset[132..136].copy_from_slice(b"vcgt");
        bad_offset[136..140].copy_from_slice(&200u32.to_be_bytes());
        bad_offset[140..144].copy_from_slice(&16u32.to_be_bytes());
        assert_eq!(lookup_tag(&bad_offset, b"vcgt"), TagLookup::InvalidSlice);
    }
}
