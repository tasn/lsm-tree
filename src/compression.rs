// Copyright (c) 2024-present, fjall-rs
// This source code is licensed under both the Apache 2.0 and MIT License
// (found in the LICENSE-* files in the repository)

use crate::coding::{Decode, Encode};
use byteorder::{ReadBytesExt, WriteBytesExt};
use std::io::{Read, Write};

/// Compression algorithm to use
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CompressionType {
    /// No compression
    ///
    /// Not recommended.
    None,

    /// LZ4 compression
    ///
    /// Recommended for use cases with a focus
    /// on speed over compression ratio.
    #[cfg(feature = "lz4_flex_0")]
    Lz4,
}

impl std::fmt::Display for CompressionType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::None => "none",

                #[cfg(feature = "lz4_flex_0")]
                Self::Lz4 => "lz4",
            }
        )
    }
}

impl Encode for CompressionType {
    fn encode_into<W: Write>(&self, writer: &mut W) -> Result<(), crate::Error> {
        match self {
            Self::None => {
                writer.write_u8(0)?;
            }

            #[cfg(feature = "lz4_flex_0")]
            Self::Lz4 => {
                writer.write_u8(1)?;
            }
        }

        Ok(())
    }
}

impl Decode for CompressionType {
    fn decode_from<R: Read>(reader: &mut R) -> Result<Self, crate::Error> {
        let tag = reader.read_u8()?;

        match tag {
            0 => Ok(Self::None),

            #[cfg(feature = "lz4_flex_0")]
            1 => Ok(Self::Lz4),

            tag => Err(crate::Error::InvalidTag(("CompressionType", tag))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_log::test;

    #[test]
    fn compression_serialize_none() {
        let serialized = CompressionType::None.encode_into_vec();
        assert_eq!(1, serialized.len());
    }

    #[cfg(feature = "lz4_flex_0")]
    mod lz4 {
        use super::*;
        use test_log::test;

        #[test]
        fn compression_serialize_none() {
            let serialized = CompressionType::Lz4.encode_into_vec();
            assert_eq!(1, serialized.len());
        }
    }
}
/// Decompresses LZ4 data that must decompress to exactly `uncompressed_len` bytes.
///
/// The stored length is not always covered by a checksum (e.g. in blob headers),
/// so it must be validated: a wrong length must result in an error, never in a value
/// that ends in uninitialized memory, or in a huge allocation.
#[cfg(feature = "lz4_flex_0")]
pub fn lz4_decompress_exact(
    compressed: &[u8],
    uncompressed_len: usize,
) -> crate::Result<crate::Slice> {
    // LZ4 cannot expand data by more than ~255x (every additional length byte adds at
    // most 255 bytes), so anything above that is corrupt
    if uncompressed_len > compressed.len().saturating_mul(256) {
        return Err(crate::Error::Decompress(CompressionType::Lz4));
    }

    // SAFETY: The buffer is uninitialized, but it is only returned if the decompressor
    // wrote exactly `uncompressed_len` bytes into it, i.e. filled it completely
    #[expect(unsafe_code, reason = "see safety")]
    let mut builder = unsafe { crate::Slice::builder_unzeroed(uncompressed_len) };

    let bytes_written = lz4_flex::decompress_into(compressed, &mut builder)
        .map_err(|_| crate::Error::Decompress(CompressionType::Lz4))?;

    if bytes_written != uncompressed_len {
        return Err(crate::Error::Decompress(CompressionType::Lz4));
    }

    Ok(builder.freeze().into())
}

#[cfg(all(test, feature = "lz4_flex_0"))]
mod lz4_tests {
    use super::*;
    use test_log::test;

    #[test]
    fn lz4_decompress_exact_rejects_wrong_lengths() {
        let data = b"hello world hello world hello world".repeat(10);
        let compressed = lz4_flex::compress(&data);

        assert_eq!(
            &*lz4_decompress_exact(&compressed, data.len()).unwrap(),
            &*data
        );

        for len in [
            0,
            data.len() - 1,
            data.len() + 1,
            data.len() * 2,
            u32::MAX as usize,
        ] {
            assert!(
                matches!(
                    lz4_decompress_exact(&compressed, len),
                    Err(crate::Error::Decompress(CompressionType::Lz4))
                ),
                "{len}",
            );
        }
    }
}
