use std::io::{self, Read, Write};

use anyhow::{Result, bail};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;

/// Default maximum decompressed size for PDF/CEBX streams when verifying or parsing (64 MiB).
pub(crate) const DEFAULT_MAX_STREAM_BYTES: usize = 64 * 1024 * 1024;
/// Maximum decompressed size when verifying Flate streams during PDF generation (256 MiB).
pub(crate) const DEFAULT_MAX_VERIFY_BYTES: usize = 256 * 1024 * 1024;

pub(crate) fn zlib_compress(data: &[u8]) -> Result<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data)?;
    Ok(enc.finish()?)
}

/// Decompress a zlib stream while enforcing an upper bound on decompressed byte count
/// to guard against zip-bomb / malformed-stream OOMs.
pub(crate) fn read_zlib_bounded(data: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let limit = (max_bytes as u64).saturating_add(1);
    let mut dec = ZlibDecoder::new(data).take(limit);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)?;
    if out.len() > max_bytes {
        bail!(
            "Decompressed zlib stream exceeds limit of {} bytes",
            max_bytes
        );
    }
    Ok(out)
}

/// Verify a zlib stream is valid and does not expand beyond `max_bytes`, without
/// retaining the decompressed payload in memory.
pub(crate) fn verify_flate_bounded(data: &[u8], max_bytes: usize) -> Result<()> {
    let limit = (max_bytes as u64).saturating_add(1);
    let mut dec = ZlibDecoder::new(data).take(limit);
    let copied = io::copy(&mut dec, &mut io::sink())?;
    if copied > max_bytes as u64 {
        bail!(
            "Flate stream exceeds verification limit of {} bytes",
            max_bytes
        );
    }
    Ok(())
}
