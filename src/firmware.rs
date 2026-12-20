// SPDX-License-Identifier: GPL-2.0-only
//! Qualcomm USB4 uC firmware parser. The segment header contains two LE u32
//! values: byte offset in uC RAM, then payload size in 32-bit words.
//! Validate the entire image before any hardware write.

use crate::error::{Error, Result};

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
    if offset % 4 != 0 || end > ram_size { return Err(Error::Einval); }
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
        while !rest.is_empty() {
            let (_, next) = parse_one(rest, ram_size)?;
            rest = next;
        }
        Ok(Self { image, ram_size })
    }

    /// Only accepts a validated immutable image. The closure must check actual
    /// MMIO mapping and power ownership before copying; failure halts loading.
    pub fn for_each_segment(&self, mut copy: impl FnMut(Segment<'_>) -> Result<()>) -> Result<()> {
        let mut rest = self.image;
        while !rest.is_empty() {
            let (seg, next) = parse_one(rest, self.ram_size)?;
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
        let fw = Firmware::validate(&data, 12).unwrap();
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
    fn bad_tail_rejected_before_any_copy() {
        let data = [0,0,0,0,1,0,0,0,0,0,0,0,0];
        assert!(Firmware::validate(&data, 4).is_err());
    }
}
