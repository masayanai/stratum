//! Reads compressed logs in memory and up to a limit. Nothing is written anywhere.
use crate::hf_dataset::MAX_DECODED_BYTES;
use anyhow::Result;
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read},
};
use stratum_types::TooLarge;

/// Real logs decode to at most 15 times their size.
const MAX_RATIO: u64 = 100;
/// Short logs can repeat themselves more, and cost little.
const ALWAYS_ALLOWED: u64 = 1 << 20;

/// The most bytes that a compressed log of this size may decode to.
fn limit(compressed: u64) -> u64 {
    compressed
        .saturating_mul(MAX_RATIO)
        .clamp(ALWAYS_ALLOWED, MAX_DECODED_BYTES as u64)
}

pub(crate) fn open(file: File) -> Result<impl BufRead> {
    let limit = limit(file.metadata()?.len());
    let mut decoder = zstd::stream::read::Decoder::new(file)?;
    // A frame can ask for a window of any size, whatever it decodes to.
    decoder.window_log_max(MAX_DECODED_BYTES.ilog2())?;
    Ok(BufReader::with_capacity(
        64 * 1024,
        Bounded {
            input: decoder,
            left: limit,
            limit,
        },
    ))
}

/// Fails instead of ending early, so that nobody takes a part for the whole log.
struct Bounded<R> {
    input: R,
    left: u64,
    limit: u64,
}

impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // One byte more tells a log that ends at the limit from a longer one.
        let most = self.left.saturating_add(1).min(buf.len() as u64) as usize;
        let read = self.input.read(&mut buf[..most])?;
        match self.left.checked_sub(read as u64) {
            Some(left) => self.left = left,
            None => return Err(io::Error::other(TooLarge { limit: self.limit })),
        }
        Ok(read)
    }
}

/// Lets the index tell a log over the limit from a damaged one.
pub(crate) fn name_limit(error: anyhow::Error) -> anyhow::Error {
    let found = error
        .downcast_ref::<io::Error>()
        .and_then(|error| error.get_ref()?.downcast_ref::<TooLarge>())
        .copied();
    found.map_or(error, anyhow::Error::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reader_stops_right_after_its_limit() {
        let read = |left: u64| {
            let mut out = Vec::new();
            let mut input = Bounded {
                input: &[7_u8; 10][..],
                left,
                limit: left,
            };
            (input.read_to_end(&mut out).is_ok(), out.len())
        };
        assert_eq!(read(11), (true, 10));
        assert_eq!(read(10), (true, 10));
        assert!(!read(9).0);
        assert!(read(9).1 <= 9);
        assert!(!read(0).0);
    }

    #[test]
    fn the_limit_follows_the_compressed_size_up_to_a_cap() {
        assert_eq!(limit(0), 1 << 20);
        assert_eq!(limit(20_000), 2_000_000);
        assert_eq!(limit(100 << 20), 128 << 20);
        assert_eq!(limit(u64::MAX), 128 << 20);
    }
}
