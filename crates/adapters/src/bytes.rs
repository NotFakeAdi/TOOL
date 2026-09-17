//! Bounds-checked little-endian reading for account, instruction and event
//! bytes. Every read either returns a value or a [`DecodeError`]; nothing
//! here can panic on hostile input.

use tool_types::Pubkey;

use crate::DecodeError;

/// A cursor over untrusted bytes.
#[derive(Clone, Debug)]
pub struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    what: &'static str,
}

macro_rules! le_int {
    ($name:ident, $ty:ty, $len:expr) => {
        /// Read a little-endian integer.
        ///
        /// # Errors
        /// [`DecodeError::Truncated`] if the input is too short.
        pub fn $name(&mut self) -> Result<$ty, DecodeError> {
            let mut buf = [0u8; $len];
            buf.copy_from_slice(self.take($len)?);
            Ok(<$ty>::from_le_bytes(buf))
        }
    };
}

impl<'a> Reader<'a> {
    /// Start reading `bytes`, naming the structure for error messages.
    #[must_use]
    pub const fn new(bytes: &'a [u8], what: &'static str) -> Self {
        Self { bytes, at: 0, what }
    }

    /// Bytes not yet read.
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.bytes.len() - self.at
    }

    /// Current offset.
    #[must_use]
    pub const fn offset(&self) -> usize {
        self.at
    }

    /// Take `len` raw bytes.
    ///
    /// # Errors
    /// [`DecodeError::Truncated`] if fewer remain.
    pub fn take(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
        if len > self.remaining() {
            return Err(DecodeError::Truncated {
                what: self.what,
                needed: self.at.saturating_add(len),
                available: self.bytes.len(),
            });
        }
        let out = &self.bytes[self.at..self.at + len];
        self.at += len;
        Ok(out)
    }

    /// Skip `len` bytes.
    ///
    /// # Errors
    /// [`DecodeError::Truncated`] if fewer remain.
    pub fn skip(&mut self, len: usize) -> Result<(), DecodeError> {
        self.take(len).map(|_| ())
    }

    le_int!(u8, u8, 1);
    le_int!(u16, u16, 2);
    le_int!(u32, u32, 4);
    le_int!(u64, u64, 8);
    le_int!(i64, i64, 8);
    le_int!(u128, u128, 16);
    le_int!(i128, i128, 16);

    /// A borsh `bool`: exactly 0 or 1.
    ///
    /// # Errors
    /// [`DecodeError::Invalid`] for any other byte.
    pub fn bool(&mut self) -> Result<bool, DecodeError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(DecodeError::Invalid {
                what: self.what,
                reason: "bool byte is neither 0 nor 1",
            }),
        }
    }

    /// A 32-byte address.
    ///
    /// # Errors
    /// [`DecodeError::Truncated`] if the input is too short.
    pub fn pubkey(&mut self) -> Result<Pubkey, DecodeError> {
        let mut buf = [0u8; 32];
        buf.copy_from_slice(self.take(32)?);
        Ok(Pubkey::new(buf))
    }

    /// A borsh vector length, checked against remaining input assuming each
    /// element needs at least `min_element_len` bytes.
    ///
    /// # Errors
    /// [`DecodeError::Truncated`] if the declared length cannot fit.
    pub fn vec_len(&mut self, min_element_len: usize) -> Result<usize, DecodeError> {
        let len = usize::try_from(self.u32()?).map_err(|_| DecodeError::Invalid {
            what: self.what,
            reason: "vector length does not fit usize",
        })?;
        match len.checked_mul(min_element_len) {
            Some(bytes) if bytes <= self.remaining() => Ok(len),
            _ => Err(DecodeError::Truncated {
                what: self.what,
                needed: self.at.saturating_add(len.saturating_mul(min_element_len)),
                available: self.bytes.len(),
            }),
        }
    }

    /// A borsh string (u32 length, UTF-8).
    ///
    /// # Errors
    /// [`DecodeError`] if truncated or not UTF-8.
    pub fn string(&mut self) -> Result<String, DecodeError> {
        let len = self.vec_len(1)?;
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| DecodeError::Invalid {
            what: self.what,
            reason: "string is not UTF-8",
        })
    }

    /// Require that everything was consumed.
    ///
    /// # Errors
    /// [`DecodeError::UnsupportedLayout`] when bytes remain: a newer layout
    /// than this decoder knows, which must not be parsed on a best-effort
    /// basis.
    pub const fn finish(&self) -> Result<(), DecodeError> {
        if self.remaining() == 0 {
            Ok(())
        } else {
            Err(DecodeError::UnsupportedLayout {
                what: self.what,
                detail: "unexpected trailing bytes",
            })
        }
    }

    /// Require that all remaining bytes are zero (fixed-size accounts padded
    /// beyond their fields).
    ///
    /// # Errors
    /// [`DecodeError::UnsupportedLayout`] if any remaining byte is non-zero.
    pub fn finish_zero_padded(&self) -> Result<(), DecodeError> {
        if self.bytes[self.at..].iter().all(|b| *b == 0) {
            Ok(())
        } else {
            Err(DecodeError::UnsupportedLayout {
                what: self.what,
                detail: "non-zero bytes after the known fields",
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn reads_are_little_endian_and_bounded() {
        let bytes = [1, 0, 0, 0, 0, 0, 0, 0, 2];
        let mut r = Reader::new(&bytes, "test");
        assert_eq!(r.u64().unwrap(), 1);
        assert_eq!(r.u8().unwrap(), 2);
        assert!(matches!(r.u8(), Err(DecodeError::Truncated { .. })));
        assert!(r.finish().is_ok());
    }

    #[test]
    fn bool_rejects_non_canonical_bytes() {
        assert!(Reader::new(&[2], "t").bool().is_err());
        assert!(Reader::new(&[1], "t").bool().unwrap());
    }

    #[test]
    fn huge_vector_lengths_fail_before_allocation() {
        let mut r = Reader::new(&[0xff, 0xff, 0xff, 0xff, 1, 2], "t");
        assert!(matches!(r.vec_len(1), Err(DecodeError::Truncated { .. })));
    }

    #[test]
    fn trailing_bytes_are_an_unsupported_layout() {
        let r = Reader::new(&[0], "t");
        assert!(matches!(
            r.finish(),
            Err(DecodeError::UnsupportedLayout { .. })
        ));
        assert!(r.finish_zero_padded().is_ok());
        assert!(Reader::new(&[1], "t").finish_zero_padded().is_err());
    }

    proptest! {
        #[test]
        fn no_read_sequence_panics(bytes in proptest::collection::vec(any::<u8>(), 0..64), ops in proptest::collection::vec(0u8..8, 0..32)) {
            let mut r = Reader::new(&bytes, "fuzz");
            for op in ops {
                let _ = match op {
                    0 => r.u8().map(|_| ()),
                    1 => r.u16().map(|_| ()),
                    2 => r.u64().map(|_| ()),
                    3 => r.u128().map(|_| ()),
                    4 => r.bool().map(|_| ()),
                    5 => r.pubkey().map(|_| ()),
                    6 => r.string().map(|_| ()),
                    _ => r.vec_len(32).map(|_| ()),
                };
            }
        }
    }
}
