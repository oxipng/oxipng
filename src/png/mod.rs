use log::warn;
use rustc_hash::FxHashMap;
use std::{fs, path::Path, sync::Arc};

use crate::{
    Options, PngResult,
    apng::*,
    colors::{BitDepth, ColorType},
    deflate,
    error::PngError,
    filters::*,
    headers::*,
};

pub(crate) mod scan_lines;

use self::scan_lines::ScanLines;

#[derive(Debug, Clone)]
pub struct PngImage {
    /// The headers stored in the IHDR chunk
    pub ihdr: IhdrData,
    /// The uncompressed, unfiltered data from the IDAT chunk
    pub data: Vec<u8>,
}

/// Contains all data relevant to a PNG image
#[derive(Debug, Clone)]
pub struct PngData {
    /// Uncompressed image data
    pub raw: Arc<PngImage>,
    /// The filtered and compressed data of the IDAT chunk
    pub idat_data: Vec<u8>,
    /// All non-critical chunks from the PNG are stored here
    pub aux_chunks: Vec<Chunk>,
    /// APNG frames
    pub frames: Vec<Frame>,
}

impl PngData {
    /// Create a new `PngData` struct by opening a file
    #[inline]
    pub fn new(filepath: &Path, opts: &Options) -> PngResult<Self> {
        let byte_data = Self::read_file(filepath)?;

        Self::from_slice(&byte_data, opts)
    }

    pub fn read_file(filepath: &Path) -> PngResult<Vec<u8>> {
        fs::read(filepath).map_err(|e| PngError::ReadFailed(filepath.display().to_string(), e))
    }

    /// Create a new `PngData` struct by reading a slice
    pub fn from_slice(byte_data: &[u8], opts: &Options) -> PngResult<Self> {
        let mut byte_offset: usize = 0;
        // Test that png header is valid
        let header = byte_data.get(0..8).ok_or(PngError::TruncatedData)?;
        if !file_header_is_valid(header) {
            return Err(PngError::NotPNG);
        }
        byte_offset += 8;

        // Read the data chunks
        let mut idat_data: Vec<u8> = Vec::new();
        let mut key_chunks: FxHashMap<[u8; 4], Vec<u8>> = FxHashMap::default();
        let mut aux_chunks: Vec<Chunk> = Vec::new();
        let mut frames: Vec<Frame> = Vec::new();
        let mut sequence_number = 0;
        while let Some(chunk) = parse_next_chunk(byte_data, &mut byte_offset, opts.fix_errors)? {
            match &chunk.name {
                b"IDAT" => {
                    if idat_data.is_empty() {
                        // Keep track of where the first IDAT sits relative to other chunks
                        aux_chunks.push(Chunk {
                            name: chunk.name,
                            data: Vec::new(),
                        });
                    }
                    idat_data.extend_from_slice(chunk.data);
                }
                b"IHDR" | b"PLTE" | b"tRNS" => {
                    key_chunks.insert(chunk.name, chunk.data.to_owned());
                }
                _ if opts.strip.keep(&chunk.name) => {
                    if chunk.name == *b"caBX" || chunk.name == *b"iDOT" {
                        // caBX (C2PA manifest) and iDOT (data offsets) are necessarily invalidated
                        // by changes to the file. If these chunks have been explicitly kept then
                        // return an error, otherwise strip them automatically.
                        if matches!(opts.strip, StripChunks::Keep(_)) {
                            return Err(PngError::ChunkPreventsChanges(chunk.name));
                        }
                        warn!(
                            "Stripping {} chunk which will be invalidated by file changes",
                            std::str::from_utf8(&chunk.name).unwrap()
                        );
                        continue;
                    }
                    if chunk.name == *b"fcTL" || chunk.name == *b"fdAT" {
                        // Validate the sequence number
                        if read_be_u32(&chunk.data[0..4]) != sequence_number {
                            return Err(PngError::APNGOutOfOrder);
                        }
                        sequence_number += 1;
                        if chunk.name == *b"fcTL" && !idat_data.is_empty() {
                            // Only create a Frame if it's after the IDAT (else store it as an aux chunk)
                            frames.push(Frame::from_fctl_data(chunk.data)?);
                            continue;
                        } else if chunk.name == *b"fdAT" {
                            // Append the data to the last frame
                            frames
                                .last_mut()
                                .ok_or(PngError::APNGOutOfOrder)?
                                .data
                                .extend_from_slice(&chunk.data[4..]);
                            continue;
                        }
                    }
                    // Regular ancillary chunk
                    aux_chunks.push(Chunk {
                        name: chunk.name,
                        data: chunk.data.to_owned(),
                    });
                }
                b"acTL" => {
                    warn!("Stripping animation data from APNG - image will become standard PNG");
                }
                _ => (),
            }
        }

        // Parse the chunks into our PngData
        if idat_data.is_empty() {
            return Err(PngError::ChunkMissing("IDAT"));
        }
        let Some(ihdr_chunk) = key_chunks.remove(b"IHDR") else {
            return Err(PngError::ChunkMissing("IHDR"));
        };
        let ihdr = parse_ihdr_chunk(
            &ihdr_chunk,
            key_chunks.remove(b"PLTE"),
            key_chunks.remove(b"tRNS"),
        )?;
        if let Some(max) = opts.max_decompressed_size
            && ihdr.raw_data_size() > max
        {
            return Err(PngError::InflatedDataTooLong(max));
        }

        let raw = PngImage::new(ihdr, &idat_data)?;

        // Return the PngData
        Ok(Self {
            idat_data,
            raw: Arc::new(raw),
            aux_chunks,
            frames,
        })
    }

    /// Format the `PngData` struct into a valid PNG bytestream
    #[must_use]
    pub fn output(&self) -> Vec<u8> {
        // PNG header
        let mut output = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        // IHDR
        let mut ihdr_data = Vec::with_capacity(13);
        ihdr_data.extend_from_slice(&self.raw.ihdr.width.to_be_bytes());
        ihdr_data.extend_from_slice(&self.raw.ihdr.height.to_be_bytes());
        ihdr_data.extend_from_slice(&[self.raw.ihdr.bit_depth as u8]);
        ihdr_data.extend_from_slice(&[
            self.raw.ihdr.color_type.png_header_code(),
            0, // Compression -- deflate
            0, // Filter method -- 5-way adaptive filtering
            self.raw.ihdr.interlaced as u8,
        ]);
        write_png_block(b"IHDR", &ihdr_data, &mut output);
        // Ancillary chunks - split into those that come before IDAT and those that come after
        let mut aux_split = self.aux_chunks.split(|c| &c.name == b"IDAT");
        let aux_pre = aux_split.next().unwrap();
        // Many chunks need to be before PLTE, so write all except those that explicitly need to be after
        // Note: the PNG spec does not say that fcTL needs to be after PLTE, but some decoders expect
        //       that (see issue #625)
        for chunk in aux_pre
            .iter()
            .filter(|c| !matches!(&c.name, b"bKGD" | b"hIST" | b"tRNS" | b"fcTL"))
        {
            write_png_block(&chunk.name, &chunk.data, &mut output);
        }
        // Palette and transparency
        match &self.raw.ihdr.color_type {
            ColorType::Indexed { palette } => {
                let mut palette_data = Vec::with_capacity(palette.len() * 3);
                for px in palette {
                    palette_data.extend_from_slice(px.rgb().as_ref());
                }
                write_png_block(b"PLTE", &palette_data, &mut output);
                if let Some(last_trns) = palette.iter().rposition(|px| px.a != 255) {
                    let trns_data: Vec<_> = palette[0..=last_trns].iter().map(|px| px.a).collect();
                    write_png_block(b"tRNS", &trns_data, &mut output);
                }
            }
            ColorType::Grayscale {
                transparent_shade: Some(trns),
            } => {
                // Transparency pixel - 2 byte u16
                write_png_block(b"tRNS", &trns.to_be_bytes(), &mut output);
            }
            ColorType::RGB {
                transparent_color: Some(trns),
            } => {
                // Transparency pixel - 6 byte RGB16
                let trns_data: Vec<_> = trns.iter().flat_map(u16::to_be_bytes).collect();
                write_png_block(b"tRNS", &trns_data, &mut output);
            }
            _ => {}
        }
        // Special ancillary chunks that need to come after PLTE but before IDAT
        let mut sequence_number = 0;
        for chunk in aux_pre
            .iter()
            .filter(|c| matches!(&c.name, b"bKGD" | b"hIST" | b"tRNS" | b"fcTL"))
        {
            write_png_block(&chunk.name, &chunk.data, &mut output);
            if &chunk.name == b"fcTL" {
                sequence_number += 1;
            }
        }
        // IDAT data
        write_png_block(b"IDAT", &self.idat_data, &mut output);
        // APNG frames
        for frame in self.frames.iter() {
            write_png_block(b"fcTL", &frame.fctl_data(sequence_number), &mut output);
            write_png_block(b"fdAT", &frame.fdat_data(sequence_number + 1), &mut output);
            sequence_number += 2;
        }
        // Ancillary chunks that come after IDAT
        for aux_post in aux_split {
            for chunk in aux_post {
                write_png_block(&chunk.name, &chunk.data, &mut output);
            }
        }
        // Stream end
        write_png_block(b"IEND", &[], &mut output);

        output
    }
}

impl PngImage {
    pub fn new(ihdr: IhdrData, compressed_data: &[u8]) -> PngResult<Self> {
        let raw_data = deflate::inflate(compressed_data, ihdr.raw_data_size())?;

        // Reject files with incorrect width/height or truncated data
        if raw_data.len() != ihdr.raw_data_size() {
            return Err(PngError::TruncatedData);
        }

        let mut image = Self {
            ihdr,
            data: raw_data,
        };
        image.data = image.unfilter_image()?;
        Ok(image)
    }

    /// Return the number of channels in the image, based on color type
    #[inline]
    #[must_use]
    pub const fn channels_per_pixel(&self) -> usize {
        self.ihdr.color_type.channels_per_pixel() as usize
    }

    /// Return the number of bytes per channel in the image
    #[inline]
    #[must_use]
    pub const fn bytes_per_channel(&self) -> usize {
        match self.ihdr.bit_depth {
            BitDepth::Sixteen => 2,
            // Depths lower than 8 will round up to 1 byte
            _ => 1,
        }
    }

    /// Calculate the size of the PLTE and tRNS chunks
    #[must_use]
    pub fn key_chunks_size(&self) -> usize {
        match &self.ihdr.color_type {
            ColorType::Indexed { palette } => {
                let plte = 12 + palette.len() * 3;
                palette
                    .iter()
                    .rposition(|p| p.a != 255)
                    .map_or(plte, |trns| plte + 12 + trns + 1)
            }
            ColorType::Grayscale { transparent_shade } if transparent_shade.is_some() => 12 + 2,
            ColorType::RGB { transparent_color } if transparent_color.is_some() => 12 + 6,
            _ => 0,
        }
    }

    /// Return an estimate of the output size which can help with evaluation of very small data
    #[must_use]
    pub fn estimated_output_size(&self, idat_data: &[u8]) -> usize {
        idat_data.len() + self.key_chunks_size()
    }

    /// Return an iterator over the scanlines of the image
    #[inline]
    #[must_use]
    pub fn scan_lines(&self, has_filter: bool) -> ScanLines<'_> {
        ScanLines::new(self, has_filter)
    }

    /// Reverse all filters applied on the image, returning an unfiltered IDAT bytestream
    fn unfilter_image(&self) -> PngResult<Vec<u8>> {
        let mut unfiltered = Vec::with_capacity(self.data.len());
        let bpp = self.bytes_per_channel() * self.channels_per_pixel();
        let mut prev_line: Vec<u8> = Vec::new();
        let mut prev_pass = None;
        for line in self.scan_lines(true) {
            if prev_pass != line.pass || prev_line.is_empty() {
                prev_line = vec![0; line.data.len()];
                prev_pass = line.pass;
            }
            let offset = unfiltered.len();
            let filter = RowFilter::try_from(line.filter).map_err(|()| PngError::InvalidData)?;
            filter.unfilter_line(bpp, line.data, &prev_line, &mut unfiltered);
            prev_line.clone_from_slice(&unfiltered[offset..]);
        }
        Ok(unfiltered)
    }

    /// Apply the specified filter type to all rows in the image
    #[must_use]
    pub fn filter_image(
        &self,
        strategy: FilterStrategy,
        optimize_alpha: bool,
    ) -> (Vec<u8>, FilterStrategy) {
        let mut output = Vec::with_capacity(self.ihdr.raw_data_size());
        let bpp = self.bytes_per_channel() * self.channels_per_pixel();
        // If alpha optimization is enabled, determine how many bytes of alpha there are per pixel
        let alpha_bytes = if optimize_alpha && self.ihdr.color_type.has_alpha() {
            self.bytes_per_channel()
        } else {
            0
        };

        let mut prev_line_buf: Vec<u8> = Vec::new();
        let mut zero_line: Vec<u8> = Vec::new();
        let mut prev_raw: Option<&[u8]> = None;
        let mut prev_pass: Option<u8> = None;
        // Reusable per-scanline scratch buffers (hoisted outside row loop to avoid per-row heap churn)
        let mut line_data: Vec<u8> = Vec::new();
        let mut cand_line: Vec<u8> = Vec::new();
        let mut best_line: Vec<u8> = Vec::new();
        let mut best_line_raw: Vec<u8> = Vec::new();
        // For heuristic strategies, keep track of the actual filter used for each line
        let mut filters_used = Vec::new();
        let mut strategy_evaluator = strategy.evaluator();
        for (i, line) in self.scan_lines(false).enumerate() {
            if prev_pass != line.pass || prev_raw.is_none() && prev_line_buf.is_empty() {
                zero_line.resize(line.data.len(), 0);
                prev_raw = Some(&zero_line[..line.data.len()]);
                prev_line_buf.clear();
                prev_pass = line.pass;
            }
            let prev_line: &[u8] = prev_raw.unwrap_or(&prev_line_buf);
            let row_alpha_bytes = if RowFilter::has_transparent_pixel(bpp, line.data, alpha_bytes) {
                alpha_bytes
            } else {
                0
            };

            if let FilterStrategy::Basic(filter) = strategy {
                // Standard filters
                let line_len = line.data.len() + 1;
                if filter == RowFilter::None {
                    output.push(RowFilter::None as u8);
                    output.extend_from_slice(line.data);
                    prev_raw = Some(line.data);
                } else if row_alpha_bytes != 0 {
                    line_data.clear();
                    line_data.extend_from_slice(line.data);
                    cand_line.resize(line_len, 0);
                    filter.filter_line_into(
                        bpp,
                        &mut line_data,
                        prev_line,
                        &mut cand_line,
                        row_alpha_bytes,
                    );
                    output.extend_from_slice(&cand_line);
                    std::mem::swap(&mut prev_line_buf, &mut line_data);
                    prev_raw = None;
                } else {
                    cand_line.resize(line_len, 0);
                    filter.filter_line_readonly(bpp, line.data, prev_line, &mut cand_line);
                    output.extend_from_slice(&cand_line);
                    prev_raw = Some(line.data);
                }
                continue;
            } else if let FilterStrategy::Predefined(lines) = &strategy {
                // Predefined filter for each line
                let filter = *lines.get(i).unwrap_or(&RowFilter::None);
                let line_len = line.data.len() + 1;
                if filter == RowFilter::None {
                    output.push(RowFilter::None as u8);
                    output.extend_from_slice(line.data);
                    prev_raw = Some(line.data);
                } else if row_alpha_bytes != 0 {
                    line_data.clear();
                    line_data.extend_from_slice(line.data);
                    cand_line.resize(line_len, 0);
                    filter.filter_line_into(
                        bpp,
                        &mut line_data,
                        prev_line,
                        &mut cand_line,
                        row_alpha_bytes,
                    );
                    output.extend_from_slice(&cand_line);
                    std::mem::swap(&mut prev_line_buf, &mut line_data);
                    prev_raw = None;
                } else {
                    cand_line.resize(line_len, 0);
                    filter.filter_line_readonly(bpp, line.data, prev_line, &mut cand_line);
                    output.extend_from_slice(&cand_line);
                    prev_raw = Some(line.data);
                }
                continue;
            }

            // Heuristic filter selection strategies

            let mut best_filter = RowFilter::None;
            if line.data.iter().all(|&x| x == 0) {
                // Assume None if the line is all zeros
                output.push(RowFilter::None as u8);
                output.extend_from_slice(line.data);
                prev_raw = Some(line.data);
                filters_used.push(best_filter);
                continue;
            }

            let line_len = line.data.len() + 1;
            best_line.resize(line_len, 0);
            if row_alpha_bytes != 0 {
                line_data.clear();
                line_data.extend_from_slice(line.data);
            }
            let evaluator = strategy_evaluator.as_mut().unwrap();
            evaluator.reset(line_len);
            cand_line.resize(line_len, 0);
            if evaluator.needs_context() {
                let offset = output.len();
                for f in RowFilter::ALL {
                    if row_alpha_bytes != 0 {
                        f.filter_line_into(
                            bpp,
                            &mut line_data,
                            prev_line,
                            &mut cand_line,
                            row_alpha_bytes,
                        );
                    } else {
                        f.filter_line_readonly(bpp, line.data, prev_line, &mut cand_line);
                    }
                    output.extend_from_slice(&cand_line);
                    if evaluator.evaluate(&output, offset) {
                        std::mem::swap(&mut best_line, &mut cand_line);
                        if row_alpha_bytes != 0 {
                            best_line_raw.clear();
                            best_line_raw.extend_from_slice(&line_data);
                        }
                        best_filter = f;
                    }
                    output.truncate(offset);
                }
            } else {
                for f in RowFilter::ALL {
                    if row_alpha_bytes != 0 {
                        f.filter_line_into(
                            bpp,
                            &mut line_data,
                            prev_line,
                            &mut cand_line,
                            row_alpha_bytes,
                        );
                    } else {
                        f.filter_line_readonly(bpp, line.data, prev_line, &mut cand_line);
                    }
                    if evaluator.evaluate(&cand_line, 0) {
                        std::mem::swap(&mut best_line, &mut cand_line);
                        if row_alpha_bytes != 0 {
                            best_line_raw.clear();
                            best_line_raw.extend_from_slice(&line_data);
                        }
                        best_filter = f;
                    }
                }
            }
            output.extend_from_slice(&best_line);
            if row_alpha_bytes != 0 {
                std::mem::swap(&mut prev_line_buf, &mut best_line_raw);
                prev_raw = None;
            } else {
                prev_raw = Some(line.data);
            }
            filters_used.push(best_filter);
        }

        if filters_used.is_empty() {
            (output, strategy)
        } else {
            (output, FilterStrategy::Predefined(filters_used))
        }
    }
}

fn write_png_block(key: &[u8], chunk: &[u8], output: &mut Vec<u8>) {
    let mut chunk_data = Vec::with_capacity(chunk.len() + 4);
    chunk_data.extend_from_slice(key);
    chunk_data.extend_from_slice(chunk);
    output.reserve(chunk_data.len() + 8);
    output.extend_from_slice(&(chunk_data.len() as u32 - 4).to_be_bytes());
    let crc = deflate::crc32(&chunk_data);
    output.append(&mut chunk_data);
    output.extend_from_slice(&crc.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        colors::{BitDepth, ColorType},
        reduction::interlace::changed_interlacing,
    };

    fn make_test_rgba_image(width: u32, height: u32, interlaced: bool) -> PngImage {
        let mut data = vec![0_u8; (width as usize) * (height as usize) * 4];
        let mut seed: u64 = 0x243f_6a88_85a3_08d3;
        for y in 0..height {
            if y == 2 {
                // Keep row 2 all-zero to exercise the all-zero fast path and prev_line handoff.
                continue;
            }
            for x in 0..width {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let off = ((y * width + x) * 4) as usize;
                // Row 1 is fully opaque; other non-zero rows mix transparent and opaque pixels.
                let transparent = y != 1 && (x + y) % 3 == 0;
                if transparent {
                    data[off] = 0;
                    data[off + 1] = 0;
                    data[off + 2] = 0;
                    data[off + 3] = 0;
                } else {
                    // Repeating per-row pattern so multi-line Brute context differs from 1-line Brute.
                    let base = ((x.wrapping_mul(7) ^ (y & 1).wrapping_mul(19)) & 0xFF) as u8;
                    data[off] = base.wrapping_add((seed >> 61) as u8);
                    data[off + 1] = base.wrapping_mul(3).wrapping_add((seed >> 58) as u8);
                    data[off + 2] = (x as u8).wrapping_add(y as u8);
                    data[off + 3] = 255;
                }
            }
        }
        let img = PngImage {
            ihdr: IhdrData {
                width,
                height,
                color_type: ColorType::RGBA,
                bit_depth: BitDepth::Eight,
                interlaced: false,
            },
            data,
        };
        if interlaced {
            changed_interlacing(&img, true).unwrap()
        } else {
            img
        }
    }

    #[test]
    fn filter_image_preserves_predefined_roundtrip_and_brute_context() {
        for interlaced in [false, true] {
            let img = make_test_rgba_image(37, 12, interlaced);
            for opt_alpha in [false, true] {
                for strat in [
                    FilterStrategy::MinSum,
                    FilterStrategy::Entropy,
                    FilterStrategy::Brute {
                        num_lines: 4,
                        level: 1,
                    },
                ] {
                    let (filtered, chosen) = img.filter_image(strat, opt_alpha);
                    let (replayed, _) = img.filter_image(chosen, opt_alpha);
                    assert_eq!(
                        filtered, replayed,
                        "Predefined replay mismatch for interlaced={interlaced} opt_alpha={opt_alpha}"
                    );
                }
            }
        }

        // Verify Brute multi-line context actually inspects prior lines (not just the current line).
        // Row 0 is pseudorandom R; Row 2 is a compressible pattern C; Row 1 is C - R (mod 256).
        // On Row 2, Up(C, Row 1) == R: without prior-line context (num_lines=1) R looks random so
        // Sub/None wins, whereas with multi-line context (num_lines=4) R matches Row 0 verbatim in LZ77.
        let width = 64_u32;
        let stride = (width as usize) * 4;
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let row0: Vec<u8> = (0..stride)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (seed >> 56) as u8
            })
            .collect();
        let row2: Vec<u8> = (0..stride)
            .map(|i| ((i.wrapping_mul(3) ^ (i / 5)) & 0xFF) as u8)
            .collect();
        let row1: Vec<u8> = row2
            .iter()
            .zip(&row0)
            .map(|(&c, &r)| c.wrapping_sub(r))
            .collect();
        let mut ctx_data = Vec::with_capacity(stride * 3);
        ctx_data.extend_from_slice(&row0);
        ctx_data.extend_from_slice(&row1);
        ctx_data.extend_from_slice(&row2);
        let ctx_img = PngImage {
            ihdr: IhdrData {
                width,
                height: 3,
                color_type: ColorType::RGBA,
                bit_depth: BitDepth::Eight,
                interlaced: false,
            },
            data: ctx_data,
        };
        let (out_1, chosen_1) = ctx_img.filter_image(
            FilterStrategy::Brute {
                num_lines: 1,
                level: 1,
            },
            false,
        );
        let (out_4, chosen_4) = ctx_img.filter_image(
            FilterStrategy::Brute {
                num_lines: 4,
                level: 1,
            },
            false,
        );
        assert!(
            out_1 != out_4 || chosen_1 != chosen_4,
            "Brute num_lines=4 should use prior-line context and differ from num_lines=1"
        );
    }
}
