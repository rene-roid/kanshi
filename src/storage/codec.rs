//! The byte-level form of the two files the storage map keeps: numbers seven
//! bits at a time, so small ones are one byte, and text with its length in
//! front.

use flate2::Crc;

pub fn put_number(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

pub fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_number(out, b.len() as u64);
    out.extend_from_slice(b);
}

/// Reads what the functions above wrote. Everything is None past the end or
/// where the bytes make no sense, and stays None from then on.
pub trait Decode {
    /// The next `n` bytes.
    fn take(&mut self, n: usize) -> Option<&[u8]>;

    fn number(&mut self) -> Option<u64> {
        let (mut n, mut shift) = (0u64, 0);
        loop {
            let b = self.take(1)?[0];
            n |= u64::from(b & 0x7F) << shift;
            if b < 0x80 {
                return Some(n);
            }
            shift += 7;
            if shift > 63 {
                return None;
            }
        }
    }

    fn bytes(&mut self) -> Option<&[u8]> {
        let n = self.number()?;
        self.take(usize::try_from(n).ok()?)
    }

    fn string(&mut self) -> Option<String> {
        Some(String::from_utf8_lossy(self.bytes()?).into_owned())
    }
}

impl Decode for &[u8] {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let (head, rest) = self.split_at_checked(n)?;
        *self = rest;
        Some(head)
    }
}

pub fn checksum(b: &[u8]) -> u32 {
    let mut c = Crc::new();
    c.update(b);
    c.sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_text_read_back() {
        let numbers = [0, 1, 127, 128, 300, u32::MAX as u64, u64::MAX];
        let mut b = Vec::new();
        numbers.iter().for_each(|n| put_number(&mut b, *n));
        put_bytes(&mut b, "año".as_bytes());
        let mut r = &b[..];
        numbers.iter().for_each(|n| assert_eq!(r.number(), Some(*n)));
        assert_eq!(r.string().as_deref(), Some("año"));
        assert_eq!(r.number(), None);
        assert_eq!((&[0xFFu8; 11][..]).number(), None, "too long to be a number");
        assert_eq!((&[5u8, 1, 2][..]).bytes(), None, "cut short");
    }
}
