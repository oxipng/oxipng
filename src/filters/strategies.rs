use libdeflater::{CompressionLvl, Compressor};
use std::{fmt, fmt::Display};

use crate::RowFilter;

/// Filtering strategy for use in [`Options`][crate::Options]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone, Hash)]
pub enum FilterStrategy {
    /// Same filter for all rows
    Basic(RowFilter),
    /// Minimum sum of absolute differences
    MinSum,
    /// Shannon entropy
    Entropy,
    /// Count of distinct bigrams
    Bigrams,
    /// Shannon entropy of bigrams
    BigEnt,
    /// Deflate compression
    Brute {
        /// The number of lines to compress at once
        num_lines: usize,
        /// The compression level to use (1-12)
        level: u8,
    },
    /// Predefined filter for each row
    Predefined(Vec<RowFilter>),
}

impl FilterStrategy {
    pub const NONE: Self = Self::Basic(RowFilter::None);
    pub const SUB: Self = Self::Basic(RowFilter::Sub);
    pub const UP: Self = Self::Basic(RowFilter::Up);
    pub const AVERAGE: Self = Self::Basic(RowFilter::Average);
    pub const PAETH: Self = Self::Basic(RowFilter::Paeth);

    /// For heuristic strategies, get an evaluator to determine the best filter for each row.
    pub(crate) fn evaluator(&self) -> Option<Box<dyn StrategyEvaluator>> {
        match self {
            Self::MinSum => Some(Box::new(MinSumEvaluator::new())),
            Self::Entropy => Some(Box::new(EntropyEvaluator::new())),
            Self::Bigrams => Some(Box::new(BigramsEvaluator::new())),
            Self::BigEnt => Some(Box::new(BigEntEvaluator::new())),
            Self::Brute { num_lines, level } => {
                Some(Box::new(BruteEvaluator::new(*num_lines, *level)))
            }
            _ => None,
        }
    }
}

impl Display for FilterStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Basic(filter) => filter.fmt(f),
            Self::MinSum => "MinSum".fmt(f),
            Self::Entropy => "Entropy".fmt(f),
            Self::Bigrams => "Bigrams".fmt(f),
            Self::BigEnt => "BigEnt".fmt(f),
            Self::Brute { .. } => "Brute".fmt(f),
            Self::Predefined(_) => "Predefined".fmt(f),
        }
    }
}

pub(crate) trait StrategyEvaluator {
    /// Reset any state for a new line, if necessary.
    fn reset(&mut self, _line_len: usize) {}
    /// Whether this evaluator reads earlier lines from `output` before `offset`.
    fn needs_context(&self) -> bool {
        false
    }
    /// Evaluate the output of a filter attempt, returning true if it's the best so far.
    fn evaluate(&mut self, output: &[u8], offset: usize) -> bool;
}

// MSAD algorithm mentioned in libpng reference docs
// http://www.libpng.org/pub/png/book/chapter09.html
struct MinSumEvaluator {
    best_size: usize,
}
impl MinSumEvaluator {
    const fn new() -> Self {
        Self {
            best_size: usize::MAX,
        }
    }
}
impl StrategyEvaluator for MinSumEvaluator {
    fn reset(&mut self, _line_len: usize) {
        self.best_size = usize::MAX;
    }
    fn evaluate(&mut self, output: &[u8], offset: usize) -> bool {
        let size = minsum_abs_sum(&output[offset..]);
        if size < self.best_size {
            self.best_size = size;
            return true;
        }
        false
    }
}

/// Sum of signed-byte absolute values `|(x as i8)|`.
/// Accumulating 4096-byte chunks in `u32` (max chunk sum 524,288) avoids 64-bit widening
/// inside the inner loop on SSE2 / NEON / WASM targets.
#[inline]
fn minsum_abs_sum_inner(bytes: &[u8]) -> usize {
    let mut total: usize = 0;
    for chunk in bytes.chunks(4096) {
        let mut sum: u32 = 0;
        for &x in chunk {
            sum += u32::from((x as i8).unsigned_abs());
        }
        total += sum as usize;
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn minsum_abs_sum_avx2(bytes: &[u8]) -> usize {
    use std::arch::x86_64::{
        _mm256_abs_epi8, _mm256_add_epi64, _mm256_loadu_si256, _mm256_sad_epu8,
        _mm256_setzero_si256, _mm256_storeu_si256,
    };

    let (chunks, remainder) = bytes.as_chunks::<32>();
    let zero = _mm256_setzero_si256();
    let mut acc = zero;
    for chunk in chunks {
        // SAFETY: `chunk` is a valid `[u8; 32]`, so an unaligned 256-bit load is in-bounds.
        let v = unsafe { _mm256_loadu_si256(chunk.as_ptr().cast()) };
        let abs = _mm256_abs_epi8(v);
        let sad = _mm256_sad_epu8(abs, zero);
        acc = _mm256_add_epi64(acc, sad);
    }
    let mut lanes = [0_u64; 4];
    // SAFETY: `lanes` is 32 bytes (`[u64; 4]`), so an unaligned 256-bit store is in-bounds.
    unsafe { _mm256_storeu_si256(lanes.as_mut_ptr().cast(), acc) };
    let mut total = (lanes[0] + lanes[1] + lanes[2] + lanes[3]) as usize;
    for &x in remainder {
        total += (x as i8).unsigned_abs() as usize;
    }
    total
}

#[inline]
fn minsum_abs_sum(bytes: &[u8]) -> usize {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 availability was checked immediately above.
        return unsafe { minsum_abs_sum_avx2(bytes) };
    }
    minsum_abs_sum_inner(bytes)
}

// Shannon entropy algorithm, from LodePNG
// https://github.com/lvandeve/lodepng
struct EntropyEvaluator {
    best_size: i32,
}
impl EntropyEvaluator {
    const fn new() -> Self {
        Self {
            best_size: i32::MIN,
        }
    }
}
impl StrategyEvaluator for EntropyEvaluator {
    fn reset(&mut self, _line_len: usize) {
        self.best_size = i32::MIN;
    }
    fn evaluate(&mut self, output: &[u8], offset: usize) -> bool {
        // SIMD-friendly histogram construction
        let mut hist0 = [0_u32; 0x100];
        let mut hist1 = [0_u32; 0x100];
        let mut hist2 = [0_u32; 0x100];
        let mut hist3 = [0_u32; 0x100];
        let (chunks, remainder) = output[offset..].as_chunks::<4>();
        for chunk in chunks {
            hist0[chunk[0] as usize] += 1;
            hist1[chunk[1] as usize] += 1;
            hist2[chunk[2] as usize] += 1;
            hist3[chunk[3] as usize] += 1;
        }
        for &i in remainder {
            hist0[i as usize] += 1;
        }

        let size = (0..0x100).fold(0, |acc, i| {
            let x = hist0[i] + hist1[i] + hist2[i] + hist3[i];
            if x == 0 {
                return acc;
            }
            acc + ilog2i(x)
        }) as i32;
        if size > self.best_size {
            self.best_size = size;
            return true;
        }
        false
    }
}

// Count distinct bigrams, from pngwolf
// https://bjoern.hoehrmann.de/pngwolf/
struct BigramsEvaluator {
    seen: [bool; 0x10000],
    touched: Vec<u16>,
    best_size: usize,
}
impl BigramsEvaluator {
    const fn new() -> Self {
        Self {
            seen: [false; 0x10000],
            touched: Vec::new(),
            best_size: usize::MAX,
        }
    }
}
impl StrategyEvaluator for BigramsEvaluator {
    fn reset(&mut self, _line_len: usize) {
        self.best_size = usize::MAX;
    }
    fn evaluate(&mut self, output: &[u8], offset: usize) -> bool {
        // Clear only the entries that were touched
        for &idx in &self.touched {
            self.seen[idx as usize] = false;
        }
        self.touched.clear();
        let mut count = 0;
        for pair in output[offset..].windows(2) {
            let bigram = ((pair[0] as usize) << 8) | pair[1] as usize;
            if !self.seen[bigram] {
                count += 1;
                if count >= self.best_size {
                    return false;
                }
                self.seen[bigram] = true;
                self.touched.push(bigram as u16);
            }
        }
        self.best_size = count;
        true
    }
}

// Bigram entropy, combined from Entropy and Bigrams filters
struct BigEntEvaluator {
    seen: Box<[u32]>,
    touched: Vec<u16>,
    best_size: i32,
}
impl BigEntEvaluator {
    fn new() -> Self {
        Self {
            // Ensure the array is constructed directly on the heap
            seen: vec![0; 0x10000].into(),
            touched: Vec::new(),
            best_size: i32::MIN,
        }
    }
}
impl StrategyEvaluator for BigEntEvaluator {
    fn reset(&mut self, _line_len: usize) {
        self.best_size = i32::MIN;
    }
    fn evaluate(&mut self, output: &[u8], offset: usize) -> bool {
        for pair in output[offset..].windows(2) {
            let bigram = ((pair[0] as usize) << 8) | pair[1] as usize;
            if self.seen[bigram] == 0 {
                self.touched.push(bigram as u16);
            }
            self.seen[bigram] += 1;
        }
        let mut size = 0;
        for &idx in &self.touched {
            size += ilog2i(self.seen[idx as usize]) as i32;
            self.seen[idx as usize] = 0;
        }
        self.touched.clear();
        if size > self.best_size {
            self.best_size = size;
            return true;
        }
        false
    }
}

// Brute force by compressing each filter attempt
// Similar to that of LodePNG but includes some previous lines for context
struct BruteEvaluator {
    num_lines: usize,
    compressor: Compressor,
    limit: usize,
    buffer: Vec<u8>,
}
impl BruteEvaluator {
    fn new(num_lines: usize, level: u8) -> Self {
        let compressor = Compressor::new(CompressionLvl::new(level.into()).unwrap());
        Self {
            num_lines,
            compressor,
            limit: 0,
            buffer: Vec::new(),
        }
    }
}
impl StrategyEvaluator for BruteEvaluator {
    fn reset(&mut self, line_len: usize) {
        self.limit = line_len * self.num_lines;
        let capacity = self.compressor.deflate_compress_bound(self.limit);
        self.buffer.resize(capacity, 0);
    }
    fn needs_context(&self) -> bool {
        true
    }
    fn evaluate(&mut self, output: &[u8], _offset: usize) -> bool {
        let offset = output.len().saturating_sub(self.limit);
        // Rely on the compressor to fail if the output is larger than our best size (the buffer size)
        let Ok(size) = self
            .compressor
            .deflate_compress(&output[offset..], &mut self.buffer)
        else {
            return false;
        };
        self.buffer.truncate(size - 1);
        true
    }
}

// Integer approximation for i * log2(i) - much faster than float calculations
const fn ilog2i(i: u32) -> u32 {
    let log = 32 - i.leading_zeros() - 1;
    i * log + ((i - (1 << log)) << 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minsum_ref(bytes: &[u8]) -> usize {
        bytes
            .iter()
            .fold(0, |acc, &x| acc + (x as i8).unsigned_abs() as usize)
    }

    #[test]
    fn minsum_matches_reference_all_bytes_and_chunk_boundaries() {
        let all_bytes: Vec<u8> = (0..=255).collect();
        assert_eq!(minsum_abs_sum(&all_bytes), minsum_ref(&all_bytes));
        assert_eq!(minsum_abs_sum_inner(&all_bytes), minsum_ref(&all_bytes));

        // Explicit -128 (0x80) boundary across SIMD and remainder lanes
        let boundary = vec![0x80_u8; 65];
        assert_eq!(minsum_abs_sum(&boundary), 65 * 128);
        assert_eq!(minsum_abs_sum_inner(&boundary), 65 * 128);

        // Span empty, SIMD chunk edges (31/32/33/63/64/65), and 4096-byte fallback chunk edges
        let mut seed: u64 = 0x5555_aaaa_1234_5678;
        for len in [
            0_usize, 1, 15, 16, 31, 32, 33, 63, 64, 65, 4095, 4096, 4097, 8195,
        ] {
            let buf: Vec<u8> = (0..len)
                .map(|_| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    (seed >> 56) as u8
                })
                .collect();
            let expected = minsum_ref(&buf);
            assert_eq!(minsum_abs_sum(&buf), expected, "len={len}");
            assert_eq!(minsum_abs_sum_inner(&buf), expected, "inner len={len}");
        }
    }
}
