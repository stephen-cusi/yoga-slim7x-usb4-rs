// SPDX-License-Identifier: GPL-2.0-only
//! Qualcomm USB4 uC firmware parser. The segment header contains two LE u32
//! values: byte offset in uC RAM, then payload size in 32-bit words.
//! Validate the entire image before any hardware write.

use crate::error::{Error, Result};

/// Conservative offline policy limit, not a hardware specification.
const MAX_SEGMENTS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment<'a> {
    pub offset: usize,
    pub data: &'a [u8],
}

fn parse_one<'a>(rest: &'a [u8], ram_size: usize) -> Result<(Segment<'a>, &'a [u8])> {
    let header = rest.get(..8).ok_or(Error::Einval)?;
    let offset = u32::from_le_bytes(header[..4].try_into().map_err(|_| Error::Einval)?) as usize;
    let words = u32::from_le_bytes(header[4..].try_into().map_err(|_| Error::Einval)?) as usize;
    let bytes = words.checked_mul(4).ok_or(Error::Erange)?;
    let end = offset.checked_add(bytes).ok_or(Error::Erange)?;
    if bytes == 0 || offset % 4 != 0 || end > ram_size { return Err(Error::Einval); }
    let payload_end = 8usize.checked_add(bytes).ok_or(Error::Erange)?;
    let data = rest.get(8..payload_end).ok_or(Error::Einval)?;
    Ok((Segment { offset, data }, &rest[payload_end..]))
}

pub struct Firmware<'a> {
    image: &'a [u8],
    ram_size: usize,
}

impl<'a> Firmware<'a> {
    pub fn validate(image: &'a [u8], ram_size: usize) -> Result<Self> {
        if image.is_empty() { return Err(Error::Einval); }
        let mut rest = image;
        let mut ranges = [(0usize, 0usize); MAX_SEGMENTS];
        let mut count = 0;
        while !rest.is_empty() {
            if count == MAX_SEGMENTS { return Err(Error::Erange); }
            let (seg, next) = parse_one(rest, ram_size)?;
            let end = seg.offset.checked_add(seg.data.len()).ok_or(Error::Erange)?;
            if ranges[..count].iter().any(|&(lo, hi)| seg.offset < hi && lo < end) {
                return Err(Error::Einval);
            }
            ranges[count] = (seg.offset, end);
            count += 1;
            rest = next;
        }
        Ok(Self { image, ram_size })
    }

    /// Verify against a separately trusted digest (e.g. an audited firmware
    /// manifest). Never derive the expected digest from the candidate itself.
    /// The backend must use real SHA-256, not a test double.
    pub fn verify_sha256(self, expected: &[u8; 32],
                         sha256: impl FnOnce(&[u8]) -> Result<[u8; 32]>)
        -> Result<VerifiedFirmware<'a>> {
        if &sha256(self.image)? != expected { return Err(Error::Eperm); }
        Ok(VerifiedFirmware(self))
    }
}

/// Only a structurally validated and digest-checked image can be handed to an
/// uploader. This is a policy token, not a hardware or signature attestation.
pub struct VerifiedFirmware<'a>(Firmware<'a>);

impl VerifiedFirmware<'_> {
    /// Only accepts a validated immutable image. The closure must check actual
    /// MMIO mapping and power ownership before copying; failure halts loading.
    pub fn for_each_segment(&self, mut copy: impl FnMut(Segment<'_>) -> Result<()>) -> Result<()> {
        let mut rest = self.0.image;
        while !rest.is_empty() {
            let (seg, next) = parse_one(rest, self.0.ram_size)?;
            copy(seg)?;
            rest = next;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_multiple_segments() {
        let data = [4, 0, 0, 0, 1, 0, 0, 0, 42, 0, 0, 0,
                    8, 0, 0, 0, 1, 0, 0, 0, 43, 0, 0, 0];
        let fw = Firmware::validate(&data, 12).unwrap()
            .verify_sha256(&[7; 32], |_| Ok([7; 32])).unwrap();
        let mut offsets = std::vec::Vec::new();
        fw.for_each_segment(|seg| { offsets.push(seg.offset); Ok(()) }).unwrap();
        assert_eq!(offsets, [4, 8]);
    }
    #[test]
    fn rejects_truncated_and_out_of_bounds() {
        let data = [4, 0, 0, 0, 1, 0, 0, 0, 42, 0, 0, 0];
        assert!(Firmware::validate(&data[..11], 8).is_err());
        assert!(Firmware::validate(&data, 7).is_err());
        assert!(Firmware::validate(&[], 8).is_err());
    }
    #[test]
    fn rejects_misaligned_and_huge_segments() {
        assert!(Firmware::validate(&[1,0,0,0,0,0,0,0], 8).is_err());
        assert!(Firmware::validate(&[0,0,0,0,255,255,255,255], 8).is_err());
    }
    #[test]
    fn rejects_empty_and_overlapping_records() {
        assert!(Firmware::validate(&[0; 8], 16).is_err());
        let data = [0,0,0,0,2,0,0,0,1,0,0,0,2,0,0,0,
                    4,0,0,0,1,0,0,0,3,0,0,0];
        assert!(Firmware::validate(&data, 16).is_err());
    }
    #[test]
    fn rejects_digest_mismatch_and_crypto_failure() {
        let data = [0,0,0,0,1,0,0,0,1,0,0,0];
        assert!(matches!(Firmware::validate(&data, 4).unwrap()
            .verify_sha256(&[7; 32], |_| Ok([8; 32])), Err(Error::Eperm)));
        assert!(matches!(Firmware::validate(&data, 4).unwrap()
            .verify_sha256(&[7; 32], |_| Err(Error::Eio)), Err(Error::Eio)));
    }
    #[test]
    fn bounds_segment_count() {
        let mut image = std::vec::Vec::new();
        for n in 0..=MAX_SEGMENTS {
            image.extend_from_slice(&((n * 4) as u32).to_le_bytes());
            image.extend_from_slice(&1u32.to_le_bytes());
            image.extend_from_slice(&0u32.to_le_bytes());
        }
        assert!(matches!(Firmware::validate(&image, 1024), Err(Error::Erange)));
    }
    #[test]
    fn bad_tail_rejected_before_any_copy() {
        let data = [0,0,0,0,1,0,0,0,0,0,0,0,0];
        assert!(Firmware::validate(&data, 4).is_err());
    }
}
