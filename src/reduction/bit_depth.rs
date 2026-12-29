use rgb::RGB16;

use crate::{
    colors::{BitDepth, ColorType},
    headers::IhdrData,
    png::PngImage,
};

/// Attempt to reduce a 16-bit image to 8-bit, returning the reduced image if successful
#[must_use]
pub fn reduced_bit_depth_16_to_8(png: &PngImage, force_scale: bool) -> Option<PngImage> {
    if png.ihdr.bit_depth != BitDepth::Sixteen {
        return None;
    }

    if force_scale {
        return scaled_bit_depth_16_to_8(png);
    }

    // Reduce from 16 to 8 bits per channel per pixel
    if png
        .data
        .as_chunks::<2>()
        .0
        .iter()
        .any(|pair| pair[0] != pair[1])
    {
        // Can't reduce
        return None;
    }

    // Every sample has equal high and low bytes, so a transparency value that doesn't
    // is unused - set it to None
    let color_type = reduced_trns_16_to_8(&png.ihdr.color_type, |trns| {
        let [high, low] = trns.to_be_bytes();
        if high == low {
            Some(u16::from(low))
        } else {
            None
        }
    });

    Some(PngImage {
        data: png
            .data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| pair[0])
            .collect(),
        ihdr: IhdrData {
            color_type,
            bit_depth: BitDepth::Eight,
            ..png.ihdr
        },
    })
}

/// Forcibly reduce a 16-bit image to 8-bit by scaling, returning the reduced image if successful
#[must_use]
pub fn scaled_bit_depth_16_to_8(png: &PngImage) -> Option<PngImage> {
    if png.ihdr.bit_depth != BitDepth::Sixteen {
        return None;
    }

    // Scaling the tRNS value can make opaque pixels match it: distinct 16-bit
    // values may scale to the same 8-bit value as the transparency value.
    // If the image actually uses the transparency, that would turn opaque
    // pixels transparent, so the reduction cannot be done safely. If the
    // transparency is unused, it can simply be dropped instead.
    let (has_transparent, has_collision) = trns_scaling_collision(png);
    if has_transparent && has_collision {
        return None;
    }

    // Reduce from 16 to 8 bits per channel per pixel by scaling when necessary
    let data = png
        .data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| scaled_16_to_8(pair))
        .collect();

    // Scale the transparency the same way so every pixel that matched it still does,
    // unless it is unused and would collide with opaque pixels after scaling
    let color_type = if has_collision {
        reduced_trns_16_to_8(&png.ihdr.color_type, |_| None)
    } else {
        reduced_trns_16_to_8(&png.ihdr.color_type, |trns| {
            Some(u16::from(scaled_16_to_8(trns.to_be_bytes())))
        })
    };

    Some(PngImage {
        data,
        ihdr: IhdrData {
            color_type,
            bit_depth: BitDepth::Eight,
            ..png.ihdr
        },
    })
}

/// Scale a 16-bit sample to 8-bit
fn scaled_16_to_8([high, low]: [u8; 2]) -> u8 {
    if high == low {
        return high;
    }
    // See: http://www.libpng.org/pub/png/spec/1.2/PNG-Decoders.html#D.Sample-depth-rescaling
    // This allows values such as 0x00FF to be rounded to 0x01 rather than truncated to 0x00
    let val = f32::from(u16::from_be_bytes([high, low]));
    (val * (255.0 / 65535.0)).round() as u8
}

/// Check how scaling to 8-bit would affect the tRNS transparency of a 16-bit image,
/// returning `(has_transparent, has_collision)`: whether any pixel matches the
/// transparency value, and whether any opaque pixel would scale to the same
/// 8-bit value as the scaled transparency value
fn trns_scaling_collision(png: &PngImage) -> (bool, bool) {
    match &png.ihdr.color_type {
        ColorType::Grayscale {
            transparent_shade: Some(trns),
        } => {
            let scaled_trns = scaled_16_to_8(trns.to_be_bytes());
            let mut has_transparent = false;
            let mut has_collision = false;
            for &pair in png.data.as_chunks::<2>().0 {
                if u16::from_be_bytes(pair) == *trns {
                    has_transparent = true;
                } else if scaled_16_to_8(pair) == scaled_trns {
                    has_collision = true;
                }
            }
            (has_transparent, has_collision)
        }
        ColorType::RGB {
            transparent_color: Some(trns),
        } => {
            let scaled_trns = [
                scaled_16_to_8(trns.r.to_be_bytes()),
                scaled_16_to_8(trns.g.to_be_bytes()),
                scaled_16_to_8(trns.b.to_be_bytes()),
            ];
            let mut has_transparent = false;
            let mut has_collision = false;
            for pixel in png.data.as_chunks::<6>().0 {
                let channels = [
                    [pixel[0], pixel[1]],
                    [pixel[2], pixel[3]],
                    [pixel[4], pixel[5]],
                ];
                if channels.map(u16::from_be_bytes) == [trns.r, trns.g, trns.b] {
                    has_transparent = true;
                } else if channels.map(scaled_16_to_8) == scaled_trns {
                    has_collision = true;
                }
            }
            (has_transparent, has_collision)
        }
        _ => (false, false),
    }
}

/// Reduce the transparency of a 16-bit color type to 8-bit, removing it if any channel can't be reduced
fn reduced_trns_16_to_8(color_type: &ColorType, reduce: impl Fn(u16) -> Option<u16>) -> ColorType {
    match color_type {
        ColorType::Grayscale { transparent_shade } => ColorType::Grayscale {
            transparent_shade: transparent_shade.and_then(&reduce),
        },
        ColorType::RGB { transparent_color } => ColorType::RGB {
            transparent_color: transparent_color
                .and_then(|t| Some(RGB16::new(reduce(t.r)?, reduce(t.g)?, reduce(t.b)?))),
        },
        _ => color_type.clone(),
    }
}

/// Attempt to reduce an 8-bit image to a lower bit depth, returning the reduced image if successful
#[must_use]
pub fn reduced_bit_depth_8_or_less(png: &PngImage) -> Option<PngImage> {
    if png.ihdr.bit_depth != BitDepth::Eight || png.channels_per_pixel() != 1 {
        return None;
    }

    let bit_depth = if let ColorType::Indexed { palette } = &png.ihdr.color_type {
        // We can easily determine minimum depth by the palette size
        match palette.len() {
            0..=2 => BitDepth::One,
            3..=4 => BitDepth::Two,
            5..=16 => BitDepth::Four,
            _ => return None,
        }
    } else {
        let mut minimum_bits = 1;

        // Finding minimum depth for grayscale is much more complicated
        let mut mask = 1;
        let mut divisions = 1..8;
        for &b in &png.data {
            if b == 0 || b == 255 {
                continue;
            }
            'try_depth: loop {
                // Align the first pixel division with the mask
                let mut byte = b.rotate_left(minimum_bits as u32);
                // Each potential division of this pixel must be identical to successfully reduce
                let compare = byte & mask;
                for _ in divisions.clone() {
                    // Align the next division with the mask
                    byte = byte.rotate_left(minimum_bits as u32);
                    if byte & mask != compare {
                        // This depth is not possible, try the next one up
                        minimum_bits <<= 1;
                        if minimum_bits == 8 {
                            return None;
                        }
                        mask = (1 << minimum_bits) - 1;
                        divisions = 1..(8 / minimum_bits);
                        continue 'try_depth;
                    }
                }
                break;
            }
        }

        BitDepth::try_from(minimum_bits).unwrap()
    };

    Some(reduced_bit_depth_forced(png, bit_depth))
}

/// Reduce bit depth from 8 to the specified lower depth
/// Only use this if the image is known to be compatible with the new depth
#[must_use]
pub fn reduced_bit_depth_forced(png: &PngImage, bit_depth: BitDepth) -> PngImage {
    let mut reduced = Vec::with_capacity(png.data.len());
    let num_bits = bit_depth as usize;
    let mask = (1 << num_bits) - 1;
    for line in png.scan_lines(false) {
        // Loop over the data in chunks that will produce 1 byte of output
        for chunk in line.data.chunks(8 / num_bits) {
            let mut new_byte = 0;
            let mut shift = 8;
            for byte in chunk {
                shift -= num_bits;
                // Take the low bits of the pixel and shift them into the output byte
                new_byte |= (byte & mask) << shift;
            }
            reduced.push(new_byte);
        }
    }

    // If the image is grayscale we also need to reduce the transparency pixel
    let color_type = if let ColorType::Grayscale {
        transparent_shade: Some(trans),
    } = png.ihdr.color_type
    {
        let reduced_trans = (trans & 0xFF) >> (8 - num_bits);
        // Verify the reduction is valid by restoring back to original bit depth
        let mut check = reduced_trans;
        let mut bits = num_bits;
        while bits < 8 {
            check = (check << bits) | check;
            bits <<= 1;
        }
        // If the transparency doesn't fit the new bit depth it is therefore unused - set it to None
        ColorType::Grayscale {
            transparent_shade: if trans == check {
                Some(reduced_trans)
            } else {
                None
            },
        }
    } else {
        png.ihdr.color_type.clone()
    };

    PngImage {
        data: reduced,
        ihdr: IhdrData {
            color_type,
            bit_depth,
            ..png.ihdr
        },
    }
}

/// Expand a 1/2/4-bit image to 8-bit, returning the expanded image if successful
#[must_use]
pub fn expanded_bit_depth_to_8(png: &PngImage) -> Option<PngImage> {
    let bit_depth = png.ihdr.bit_depth as u32;
    if bit_depth >= 8 {
        return None;
    }
    // Calculate the current number of pixels per byte
    let ppb = 8 / bit_depth;
    let is_gray = matches!(png.ihdr.color_type, ColorType::Grayscale { .. });

    let mut reduced = Vec::with_capacity((png.ihdr.width * png.ihdr.height) as usize);
    let mut length = 0;
    let mask = (1 << bit_depth) - 1;
    for line in png.scan_lines(false) {
        for &(mut byte) in line.data {
            // Loop over each pixel in the byte
            for _ in 0..ppb {
                // Align the current pixel with the mask
                byte = byte.rotate_left(bit_depth);
                let mut val = byte & mask;
                if is_gray {
                    // Expand gray by repeating the bits
                    let mut bits = bit_depth;
                    while bits < 8 {
                        val = (val << bits) | val;
                        bits <<= 1;
                    }
                }
                reduced.push(val);
            }
        }
        // Trim any overflow
        length += line.num_pixels;
        reduced.truncate(length);
    }

    // If the image is grayscale we also need to expand the transparency pixel
    let color_type = if let ColorType::Grayscale {
        transparent_shade: Some(mut trans),
    } = png.ihdr.color_type
    {
        let mut bits = bit_depth;
        while bits < 8 {
            trans = (trans << bits) | trans;
            bits <<= 1;
        }
        ColorType::Grayscale {
            transparent_shade: Some(trans),
        }
    } else {
        png.ihdr.color_type.clone()
    };

    Some(PngImage {
        data: reduced,
        ihdr: IhdrData {
            color_type,
            bit_depth: BitDepth::Eight,
            ..png.ihdr
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grayscale_16(transparent_shade: Option<u16>, pixels: &[u16]) -> PngImage {
        PngImage {
            data: pixels.iter().flat_map(|p| p.to_be_bytes()).collect(),
            ihdr: IhdrData {
                width: pixels.len() as u32,
                height: 1,
                color_type: ColorType::Grayscale { transparent_shade },
                bit_depth: BitDepth::Sixteen,
                interlaced: false,
            },
        }
    }

    #[test]
    fn scaled_16_to_8_rejects_trns_collision() {
        // 0x1234 and 0x1200 both scale to 0x12, so scaling would make the
        // opaque 0x1200 pixel transparent
        let png = grayscale_16(Some(0x1234), &[0x1234, 0x1200]);
        assert!(scaled_bit_depth_16_to_8(&png).is_none());
    }

    #[test]
    fn scaled_16_to_8_drops_unused_trns_on_collision() {
        // No pixel matches the transparency value, so it can be dropped
        // instead of letting the opaque pixel become transparent
        let png = grayscale_16(Some(0x1234), &[0x1200]);
        let reduced = scaled_bit_depth_16_to_8(&png).unwrap();
        assert_eq!(reduced.data, [0x12]);
        assert_eq!(
            reduced.ihdr.color_type,
            ColorType::Grayscale {
                transparent_shade: None
            }
        );
    }

    #[test]
    fn scaled_16_to_8_keeps_trns_without_collision() {
        let png = grayscale_16(Some(0x1234), &[0x1234, 0xFFFF]);
        let reduced = scaled_bit_depth_16_to_8(&png).unwrap();
        assert_eq!(reduced.data, [0x12, 0xFF]);
        assert_eq!(
            reduced.ihdr.color_type,
            ColorType::Grayscale {
                transparent_shade: Some(0x12)
            }
        );
    }

    #[test]
    fn scaled_16_to_8_rejects_rgb_trns_collision() {
        let png = PngImage {
            data: [0x1234_u16, 0x5678, 0x9ABC, 0x1200, 0x5600, 0x9B00]
                .iter()
                .flat_map(|p| p.to_be_bytes())
                .collect(),
            ihdr: IhdrData {
                width: 2,
                height: 1,
                color_type: ColorType::RGB {
                    transparent_color: Some(RGB16::new(0x1234, 0x5678, 0x9ABC)),
                },
                bit_depth: BitDepth::Sixteen,
                interlaced: false,
            },
        };
        assert!(scaled_bit_depth_16_to_8(&png).is_none());
    }
}
