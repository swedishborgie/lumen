//! RTP packetization helpers for H.264 (RFC 6184) and Opus (RFC 7587).

/// Split an Annex-B byte stream into its constituent NAL units.
///
/// Each returned slice starts at the first byte of a NAL unit (i.e. after any
/// start code) and runs until the next start code or end of input. Both the
/// 3-byte (`00 00 01`) and 4-byte (`00 00 00 01`) start codes are recognised;
/// trailing zero bytes before a start code are not included in the unit.
///
/// Returns an empty vector when no start code is present (the input is not a
/// valid Annex-B stream) or when the slice is empty.
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut units = Vec::new();
    let mut i = 0;
    // Index just past the most recent start code; NAL data starts here.
    let mut nal_start: Option<usize> = None;

    while i + 2 < data.len() {
        // Detect a 3- or 4-byte start code at position i.
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            // A 4-byte start code is `00 00 00 01`: the leading zero sits at
            // i-1. Both forms end with `01` at i+2, so NAL data begins at i+3.
            let four_byte = i > 0 && data[i - 1] == 0;
            if let Some(start) = nal_start {
                // Trailing zeros before the start code belong to the start
                // code, not the previous NAL. For a 4-byte code the extra zero
                // at i-1 is excluded; for a 3-byte code the unit ends at i.
                let end = if four_byte { i - 1 } else { i };
                units.push(&data[start..end]);
            }
            nal_start = Some(i + 3);
            i += 3;
            continue;
        }
        i += 1;
    }

    if let Some(start) = nal_start {
        units.push(&data[start..]);
    }

    units.retain(|u| !u.is_empty());
    units
}

/// Return true if any NAL unit in the slice is an IDR (type 5).
pub fn contains_idr(nal_units: &[&[u8]]) -> bool {
    nal_units
        .iter()
        .any(|nal| nal.first().map(|&b| (b & 0x1F) == 5).unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_yields_no_units() {
        assert!(split_annex_b(&[]).is_empty());
    }

    #[test]
    fn no_start_code_yields_no_units() {
        // Garbage without any 00 00 01 sequence.
        assert!(split_annex_b(&[0x01, 0x02, 0x03]).is_empty());
    }

    #[test]
    fn single_three_byte_start_code() {
        let data = [0x00, 0x00, 0x01, 0x65, 0xAA, 0xBB];
        let units = split_annex_b(&data);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0], &[0x65, 0xAA, 0xBB]);
    }

    #[test]
    fn single_four_byte_start_code() {
        let data = [0x00, 0x00, 0x00, 0x01, 0x65, 0xAA];
        let units = split_annex_b(&data);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0], &[0x65, 0xAA]);
    }

    #[test]
    fn two_units_mixed_start_codes() {
        // SPS (3-byte code) + IDR (4-byte code), the common encoder output.
        let data = [
            0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1E, // SPS
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, // IDR
        ];
        let units = split_annex_b(&data);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0], &[0x67, 0x42, 0x00, 0x1E]);
        assert_eq!(units[1], &[0x65, 0x88, 0x84]);
    }

    #[test]
    fn trailing_zero_bytes_are_not_included() {
        // A NAL followed by padding zeros before the next start code.
        let data = [0x00, 0x00, 0x01, 0x65, 0xAA, 0x00, 0x00, 0x00, 0x01, 0x67];
        let units = split_annex_b(&data);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0], &[0x65, 0xAA]);
        assert_eq!(units[1], &[0x67]);
    }

    #[test]
    fn contains_idr_detects_type_five() {
        // NAL header byte 0x65 = forbidden_zero(0) nal_ref(1) nal_unit_type(5).
        assert!(contains_idr(&[&[0x65, 0x00]]));
        // 0x25 also has type 5 in the low 5 bits.
        assert!(contains_idr(&[&[0x25]]));
    }

    #[test]
    fn contains_idr_rejects_non_idr() {
        // 0x67 = type 7 (SPS), 0x41 = type 1 (non-IDR slice).
        assert!(!contains_idr(&[&[0x67], &[0x41]]));
        assert!(!contains_idr(&[]));
    }

    #[test]
    fn split_then_detect_idr_round_trip() {
        let data = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, // SPS
            0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, // PPS
            0x00, 0x00, 0x01, 0x65, 0x88, // IDR
        ];
        let units = split_annex_b(&data);
        assert_eq!(units.len(), 3);
        assert!(contains_idr(&units));
    }
}
