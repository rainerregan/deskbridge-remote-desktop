//! Just enough of the H.264 byte stream format (Annex B) to move access
//! units between encoders that frame NAL units differently.

use anyhow::{Result, bail, ensure};

/// What separates NAL units in an Annex B stream.
pub const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// NAL unit types this crate cares about.
pub const NAL_IDR: u8 = 5;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;

/// The NAL units of an Annex B stream, without their start codes.
pub fn nal_units(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = skip_start_code(stream);
    std::iter::from_fn(move || {
        let current = rest?;
        match find_start_code(current) {
            Some((end, next)) => {
                rest = Some(&current[next..]);
                Some(&current[..end])
            }
            None => {
                rest = None;
                Some(current)
            }
        }
    })
    .filter(|nal| !nal.is_empty())
}

/// The stream after its first start code, if it has one.
fn skip_start_code(stream: &[u8]) -> Option<&[u8]> {
    let (_, next) = find_start_code(stream)?;
    Some(&stream[next..])
}

/// Where the next start code begins (trailing zeros included) and where the
/// NAL unit after it starts.
fn find_start_code(data: &[u8]) -> Option<(usize, usize)> {
    let at = data.windows(3).position(|w| w == [0, 0, 1])?;
    let mut begin = at;
    while begin > 0 && data[begin - 1] == 0 {
        begin -= 1;
    }
    Some((begin, at + 3))
}

pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| b & 0x1f)
}

/// Whether a decoder can start from this access unit.
pub fn is_keyframe(stream: &[u8]) -> bool {
    nal_units(stream).any(|nal| nal_type(nal) == NAL_IDR)
}

pub fn has_parameter_sets(stream: &[u8]) -> bool {
    nal_units(stream).any(|nal| nal_type(nal) == NAL_SPS)
}

/// Append NAL units given with big-endian length prefixes of `length_size`
/// bytes (the MP4 framing VideoToolbox uses) to `out` as Annex B.
pub fn length_prefixed_to_annexb(data: &[u8], length_size: usize, out: &mut Vec<u8>) -> Result<()> {
    ensure!((1..=4).contains(&length_size), "NAL length fields of {length_size} bytes");
    let mut rest = data;
    while !rest.is_empty() {
        if rest.len() < length_size {
            bail!("a NAL unit's length is cut off");
        }
        let (len, tail) = rest.split_at(length_size);
        let len = len.iter().fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
        ensure!(len <= tail.len(), "a NAL unit runs past the end of the frame");
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(&tail[..len]);
        rest = &tail[len..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_three_and_four_byte_start_codes() {
        let stream = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5, 0];
        let nals: Vec<&[u8]> = nal_units(&stream).collect();
        assert_eq!(nals, [&[0x67, 1, 2][..], &[0x68, 3], &[0x65, 4, 5, 0]]);
        assert!(is_keyframe(&stream));
        assert!(has_parameter_sets(&stream));
        assert!(!is_keyframe(&[0, 0, 1, 0x41, 9]));
        assert_eq!(nal_units(&[]).count(), 0);
    }

    #[test]
    fn converts_length_prefixed_units() {
        let mut out = Vec::new();
        length_prefixed_to_annexb(&[0, 0, 0, 2, 0x65, 7, 0, 0, 0, 1, 0x41], 4, &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x65, 7, 0, 0, 0, 1, 0x41]);
        assert!(length_prefixed_to_annexb(&[0, 0, 0, 9, 1], 4, &mut Vec::new()).is_err());
        assert!(length_prefixed_to_annexb(&[0, 0], 4, &mut Vec::new()).is_err());
    }
}
