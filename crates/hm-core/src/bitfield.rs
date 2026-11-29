//! Piece bitfields stored as u64 words; the wire form is big-endian bit order (BEP 3).

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Bitfield {
    words: Vec<u64>,
    len: usize,
    ones: usize,
}

impl Bitfield {
    pub fn new(len: usize) -> Self {
        Self { words: vec![0; len.div_ceil(64)], len, ones: 0 }
    }

    pub fn full(len: usize) -> Self {
        let mut b = Self::new(len);
        for w in &mut b.words {
            *w = u64::MAX;
        }
        b.clear_tail();
        b.ones = len;
        b
    }

    fn clear_tail(&mut self) {
        if self.len % 64 != 0 {
            if let Some(last) = self.words.last_mut() {
                *last &= (1u64 << (self.len % 64)) - 1;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn count(&self) -> usize {
        self.ones
    }
    pub fn all(&self) -> bool {
        self.ones == self.len
    }
    pub fn none(&self) -> bool {
        self.ones == 0
    }

    pub fn get(&self, i: usize) -> bool {
        i < self.len && self.words[i / 64] >> (i % 64) & 1 == 1
    }

    /// Sets bit `i`; returns whether it was newly set.
    pub fn set(&mut self, i: usize) -> bool {
        if i >= self.len {
            return false;
        }
        let w = &mut self.words[i / 64];
        let mask = 1u64 << (i % 64);
        let new = *w & mask == 0;
        *w |= mask;
        self.ones += usize::from(new);
        new
    }

    /// Clears bit `i`; returns whether it was set.
    pub fn clear(&mut self, i: usize) -> bool {
        if i >= self.len {
            return false;
        }
        let w = &mut self.words[i / 64];
        let mask = 1u64 << (i % 64);
        let was = *w & mask != 0;
        *w &= !mask;
        self.ones -= usize::from(was);
        was
    }

    /// Set bits in ascending order, a word at a time.
    pub fn ones(&self) -> impl Iterator<Item = usize> + '_ {
        self.words.iter().enumerate().flat_map(|(wi, &w)| {
            let mut w = w;
            std::iter::from_fn(move || {
                if w == 0 {
                    return None;
                }
                let bit = w.trailing_zeros() as usize;
                w &= w - 1;
                Some(wi * 64 + bit)
            })
        })
    }

    /// The first clear bit at or after `from`.
    pub fn next_zero(&self, from: usize) -> Option<usize> {
        if from >= self.len {
            return None;
        }
        let mut wi = from / 64;
        let mut w = !self.words[wi] & (u64::MAX << (from % 64));
        loop {
            if w != 0 {
                let i = wi * 64 + w.trailing_zeros() as usize;
                return (i < self.len).then_some(i);
            }
            wi += 1;
            if wi >= self.words.len() {
                return None;
            }
            w = !self.words[wi];
        }
    }

    /// True if `other` has any bit this one lacks.
    pub fn lacks_any_of(&self, other: &Bitfield) -> bool {
        self.words.iter().zip(&other.words).any(|(a, b)| b & !a != 0)
    }

    /// The BEP 3 wire form: bit 0 is the high bit of byte 0.
    pub fn to_wire(&self) -> Vec<u8> {
        let mut out = vec![0u8; self.len.div_ceil(8)];
        for i in self.ones() {
            out[i / 8] |= 0x80 >> (i % 8);
        }
        out
    }

    /// Parses a wire bitfield for `len` pieces; spare bits must be clear.
    pub fn from_wire(bytes: &[u8], len: usize) -> Option<Self> {
        if bytes.len() != len.div_ceil(8) {
            return None;
        }
        let mut b = Self::new(len);
        for (byte_i, &byte) in bytes.iter().enumerate() {
            let mut v = byte;
            while v != 0 {
                let bit = v.leading_zeros() as usize;
                let i = byte_i * 8 + bit;
                if i >= len {
                    return None;
                }
                b.set(i);
                v &= !(0x80 >> bit);
            }
        }
        Some(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_and_wire_agree() {
        let mut b = Bitfield::new(70);
        for i in [0, 7, 8, 63, 64, 69] {
            assert!(b.set(i));
        }
        assert!(!b.set(7));
        assert_eq!(b.count(), 6);
        assert_eq!(b.ones().collect::<Vec<_>>(), vec![0, 7, 8, 63, 64, 69]);
        let wire = b.to_wire();
        assert_eq!(wire[0], 0x81);
        assert_eq!(Bitfield::from_wire(&wire, 70), Some(b.clone()));
        assert_eq!(b.next_zero(63), Some(65));
        assert!(Bitfield::from_wire(&[0, 0, 0, 0, 0, 0, 0, 0, 0x01], 70).is_none());
        let full = Bitfield::full(70);
        assert!(full.all());
        assert_eq!(full.next_zero(0), None);
        assert!(b.lacks_any_of(&full));
        assert!(!full.lacks_any_of(&b));
    }
}
