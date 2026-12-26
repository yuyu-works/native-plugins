//! Platform-independent frame rotation and HDR-to-SDR color/tone-mapping transforms.
//!
//! Used by the Windows DXGI Desktop Duplication pipeline to:
//! 1. Rotate unrotated panel surfaces (`DXGI_MODE_ROTATION_ROTATE90`, `ROTATE180`, `ROTATE270`)
//!    into the logical upright desktop orientation before resizing and encoding (`#6026`).
//! 2. Convert and tone-map HDR desktop surfaces (`DXGI_FORMAT_R16G16B16A16_FLOAT` linear scRGB
//!    and `DXGI_FORMAT_R10G10B10A2_UNORM` ST.2084 PQ BT.2020) as well as 10-bit SDR and RGBA8
//!    surfaces into SDR sRGB BGRA8 without highlight clipping, black frames, or NaN artifacts
//!    (`#6072`, `#6025`), while keeping SDR `B8G8R8A8_UNORM` zero-overhead.

#![allow(dead_code)]

use std::sync::OnceLock;

/// Windows scRGB reference white luminance (1.0 in `R16G16B16A16_FLOAT` = 80 nits).
pub const SCRGB_REFERENCE_WHITE_NITS: f32 = 80.0;

/// Fallback SDR white multiplier (`200 nits / 80 nits`) used when Windows
/// `DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL` cannot be queried.
pub const DEFAULT_HDR_SDR_WHITE_SCALE: f32 = 2.5;

/// Linear SDR threshold below which SDR colors pass through 1:1 with zero distortion.
/// Above this knee (`0.80` linear ≈ `231/255` sRGB), a $C^1$-smooth shoulder compresses SDR white
/// (`1.0` -> `0.90` linear ≈ `243/255` sRGB) and bright HDR specular highlights (`> 1.0`) smoothly
/// into `[0.80, 1.0)` without clipping or hue shifts.
pub const TONE_MAP_KNEE: f32 = 0.80;

/// Logical rotation required to turn an unrotated DXGI surface into the upright desktop image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DisplayRotation {
    #[default]
    Identity,
    /// 90 degrees clockwise (`DXGI_MODE_ROTATION_ROTATE90`, portrait).
    Rotate90,
    /// 180 degrees (`DXGI_MODE_ROTATION_ROTATE180`, landscape flipped).
    Rotate180,
    /// 270 degrees clockwise / 90 degrees counter-clockwise (`DXGI_MODE_ROTATION_ROTATE270`,
    /// portrait flipped).
    Rotate270,
}

impl DisplayRotation {
    /// Returns `(dst_w, dst_h)` after rotating a `(src_w, src_h)` buffer.
    #[inline]
    pub const fn output_dimensions(self, src_w: u32, src_h: u32) -> (u32, u32) {
        match self {
            Self::Identity | Self::Rotate180 => (src_w, src_h),
            Self::Rotate90 | Self::Rotate270 => (src_h, src_w),
        }
    }

    /// Resolves the effective rotation for an acquired surface given the logical desktop size.
    /// Guards against virtual display drivers that report `ROTATE90`/`ROTATE270` in metadata while
    /// already pre-rotating the texture dimensions to match `DesktopCoordinates`.
    #[inline]
    pub const fn effective_for_surface(
        self,
        src_w: u32,
        src_h: u32,
        desktop_w: u32,
        desktop_h: u32,
    ) -> Self {
        match self {
            Self::Rotate90 | Self::Rotate270 => {
                if src_w != src_h && src_w == desktop_w && src_h == desktop_h {
                    Self::Identity
                } else {
                    self
                }
            }
            other => other,
        }
    }
}

/// Rotates a 32-bit BGRA image into `dst` (reusing allocation), returning
/// `(dst_w, dst_h, dst_stride)` with tightly packed rows (`dst_stride == dst_w * 4`).
pub fn rotate_bgra_into(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    rotation: DisplayRotation,
    dst: &mut Vec<u8>,
) -> (u32, u32, usize) {
    let sw = src_w as usize;
    let sh = src_h as usize;
    let (dst_w, dst_h) = rotation.output_dimensions(src_w, src_h);
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let dst_stride = dw * 4;
    let needed = dst_stride.saturating_mul(dh);
    if dst.len() != needed {
        dst.resize(needed, 0);
    }
    if sw == 0 || sh == 0 || src_stride < sw * 4 || src.len() < src_stride.saturating_mul(sh) {
        return (dst_w, dst_h, dst_stride);
    }

    match rotation {
        DisplayRotation::Identity => {
            let row_bytes = sw * 4;
            for y in 0..sh {
                let s = y * src_stride;
                let d = y * dst_stride;
                dst[d..d + row_bytes].copy_from_slice(&src[s..s + row_bytes]);
            }
        }
        DisplayRotation::Rotate180 => {
            for sy in 0..sh {
                let dy = sh - 1 - sy;
                let src_row = &src[sy * src_stride..sy * src_stride + sw * 4];
                let dst_row = &mut dst[dy * dst_stride..dy * dst_stride + dw * 4];
                for sx in 0..sw {
                    let s_off = sx * 4;
                    let d_off = (sw - 1 - sx) * 4;
                    dst_row[d_off..d_off + 4].copy_from_slice(&src_row[s_off..s_off + 4]);
                }
            }
        }
        DisplayRotation::Rotate90 => {
            // 90 deg clockwise: dst_x = sh - 1 - sy, dst_y = sx (cache-tiled 32x32).
            const TILE: usize = 32;
            for by in (0..sh).step_by(TILE) {
                let y_end = (by + TILE).min(sh);
                for bx in (0..sw).step_by(TILE) {
                    let x_end = (bx + TILE).min(sw);
                    for sy in by..y_end {
                        let dx = sh - 1 - sy;
                        let src_row_off = sy * src_stride;
                        for sx in bx..x_end {
                            let s_off = src_row_off + sx * 4;
                            let d_off = sx * dst_stride + dx * 4;
                            dst[d_off..d_off + 4].copy_from_slice(&src[s_off..s_off + 4]);
                        }
                    }
                }
            }
        }
        DisplayRotation::Rotate270 => {
            // 270 deg clockwise (90 deg CCW): dst_x = sy, dst_y = sw - 1 - sx (cache-tiled 32x32).
            const TILE: usize = 32;
            for by in (0..sh).step_by(TILE) {
                let y_end = (by + TILE).min(sh);
                for bx in (0..sw).step_by(TILE) {
                    let x_end = (bx + TILE).min(sw);
                    for sy in by..y_end {
                        let dx = sy;
                        let src_row_off = sy * src_stride;
                        for sx in bx..x_end {
                            let dy = sw - 1 - sx;
                            let s_off = src_row_off + sx * 4;
                            let d_off = dy * dst_stride + dx * 4;
                            dst[d_off..d_off + 4].copy_from_slice(&src[s_off..s_off + 4]);
                        }
                    }
                }
            }
        }
    }

    (dst_w, dst_h, dst_stride)
}

/// Convenience allocating wrapper around [`rotate_bgra_into`].
pub fn rotate_bgra(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    rotation: DisplayRotation,
) -> (Vec<u8>, u32, u32, usize) {
    let mut dst = Vec::new();
    let (w, h, stride) = rotate_bgra_into(src, src_w, src_h, src_stride, rotation, &mut dst);
    (dst, w, h, stride)
}

/// Converts Windows `DISPLAYCONFIG_SDR_WHITE_LEVEL.SDRWhiteLevel` (`1000` = 80 nits) into the
/// scRGB linear white multiplier (`nits / 80.0`).
#[inline]
pub fn sdr_white_scale_from_display_config(raw_sdr_white_level: u32) -> f32 {
    if raw_sdr_white_level == 0 {
        DEFAULT_HDR_SDR_WHITE_SCALE
    } else {
        (raw_sdr_white_level as f32 / 1000.0).clamp(1.0, 12.5)
    }
}

/// Converts an IEEE-754 binary16 half-precision float (`u16`) to `f32`.
#[inline]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = (bits >> 10) & 0x1F;
    let frac = (bits & 0x03FF) as u32;
    let f32_bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            let mut m = frac;
            let mut e: u32 = 127 - 14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 0x1F {
        sign | (0xFF << 23) | (frac << 13)
    } else {
        let e = (exp as u32) + (127 - 15);
        sign | (e << 23) | (frac << 13)
    };
    f32::from_bits(f32_bits)
}

/// SMPTE ST.2084 (ITU-R BT.2100 PQ) EOTF: maps normalized PQ code `e_prime` in `[0, 1]`
/// to absolute linear display luminance in nits (`[0, 10_000]`).
#[inline]
pub fn pq_to_nits(e_prime: f32) -> f32 {
    if !e_prime.is_finite() || e_prime <= 0.0 {
        return 0.0;
    }
    let e = e_prime.min(1.0);
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = (2523.0 / 4096.0) * 128.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = (2413.0 / 4096.0) * 32.0;
    const C3: f32 = (2392.0 / 4096.0) * 32.0;

    let p = e.powf(1.0 / M2);
    let num = (p - C1).max(0.0);
    let den = (C2 - C3 * p).max(1e-6);
    10_000.0 * (num / den).powf(1.0 / M1)
}

/// Exact ITU-R BT.2087 linear RGB gamut matrix from Rec.2020 to Rec.709 / sRGB primaries
/// (rows sum to 1.0, preserving D65 white with zero color cast).
#[inline]
pub fn bt2020_to_bt709_linear(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let r709 = 1.6604910 * r - 0.5876411 * g - 0.0728499 * b;
    let g709 = -0.1245505 * r + 1.1328999 * g - 0.0083494 * b;
    let b709 = -0.0181508 * r - 0.1005789 * g + 1.1187297 * b;
    (r709, g709, b709)
}

fn srgb_lut() -> &'static [u8; 4097] {
    static LUT: OnceLock<[u8; 4097]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0u8; 4097];
        for (i, slot) in table.iter_mut().enumerate() {
            let linear = (i as f32) / 4096.0;
            let srgb = if linear <= 0.0031308 {
                12.92 * linear
            } else {
                1.055 * linear.powf(1.0 / 2.4) - 0.055
            };
            *slot = (srgb * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        }
        table
    })
}

fn pq_full_10bit_nits_lut() -> &'static [f32; 1024] {
    static LUT: OnceLock<[f32; 1024]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0f32; 1024];
        for (i, slot) in table.iter_mut().enumerate() {
            *slot = pq_to_nits((i as f32) / 1023.0);
        }
        table
    })
}

fn pq_studio_10bit_nits_lut() -> &'static [f32; 1024] {
    static LUT: OnceLock<[f32; 1024]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0f32; 1024];
        for (i, slot) in table.iter_mut().enumerate() {
            let e = (((i as f32) - 64.0) / 876.0).clamp(0.0, 1.0);
            *slot = pq_to_nits(e);
        }
        table
    })
}

/// Converts a linear sRGB channel value in `[0.0, 1.0]` to an 8-bit sRGB value via an L1 LUT.
#[inline]
pub fn linear_to_srgb_u8(linear: f32) -> u8 {
    if !linear.is_finite() || linear <= 0.0 {
        return 0;
    }
    if linear >= 1.0 {
        return 255;
    }
    let idx = (linear * 4096.0 + 0.5) as usize;
    srgb_lut()[idx.min(4096)]
}

#[inline]
fn sanitize_hdr_channel(v: f32) -> f32 {
    if v.is_nan() || v <= 0.0 {
        0.0
    } else if v.is_infinite() {
        125.0
    } else {
        v
    }
}

/// Applies hue-preserving soft-knee HDR-to-SDR tone mapping to SDR-white-normalized linear BT.709
/// RGB values (`1.0` = SDR paper white, `> 1.0` = HDR highlights) and encodes to opaque sRGB BGRA8.
#[inline]
pub fn tonemap_linear_rgb_to_srgb_bgra(r: f32, g: f32, b: f32) -> [u8; 4] {
    tonemap(r, g, b, srgb_lut())
}

#[inline]
fn tonemap(r: f32, g: f32, b: f32, lut: &[u8; 4097]) -> [u8; 4] {
    let mut r = sanitize_hdr_channel(r);
    let mut g = sanitize_hdr_channel(g);
    let mut b = sanitize_hdr_channel(b);

    let peak = r.max(g).max(b);
    if peak > TONE_MAP_KNEE {
        let excess = peak - TONE_MAP_KNEE;
        let headroom = 1.0 - TONE_MAP_KNEE;
        let mapped_peak = TONE_MAP_KNEE + headroom * (excess / (excess + headroom));
        let scale = mapped_peak / peak;
        r *= scale;
        g *= scale;
        b *= scale;
    }

    let to_u8 = |v: f32| -> u8 {
        if v <= 0.0 {
            0
        } else if v >= 1.0 {
            255
        } else {
            lut[((v * 4096.0 + 0.5) as usize).min(4096)]
        }
    };

    [to_u8(b), to_u8(g), to_u8(r), 255]
}

#[cfg(target_os = "windows")]
fn hdr_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let cpus = std::thread::available_parallelism().ok()?.get();
        let workers = (cpus - 1).min(4);
        if workers < 2 {
            return None;
        }
        rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .ok()
    })
    .as_ref()
}

#[cfg(target_os = "windows")]
fn hdr_chunks<'a>(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    pool: impl FnOnce() -> Option<&'a rayon::ThreadPool>,
    convert: impl Fn(&[u8], &mut [u8]) + Sync,
) {
    use rayon::prelude::*;

    if dst.len() / 4 >= 2_000_000 {
        if let Some(pool) = pool() {
            let rows = 32.min(dst.len() / dst_stride);
            // The caller can unmap the texture as soon as we return. Join all chunks here.
            pool.install(|| {
                src.par_chunks(rows * src_stride)
                    .zip(dst.par_chunks_mut(rows * dst_stride))
                    .for_each(|(input, output)| convert(input, output));
            });
            return;
        }
    }
    convert(src, dst);
}

fn convert_rows(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    row_bytes: usize,
    row: impl Fn(&[u8], &mut [u8]),
) {
    for (input, output) in src
        .chunks_exact(src_stride)
        .zip(dst.chunks_exact_mut(dst_stride))
    {
        row(&input[..row_bytes], output);
    }
}

fn convert_hdr(
    src: &[u8],
    width: u32,
    height: u32,
    src_stride: usize,
    bytes_per_pixel: usize,
    dst: &mut Vec<u8>,
    row: impl Fn(&[u8], &mut [u8]) + Sync,
) -> usize {
    let dst_stride = width as usize * 4;
    let row_bytes = width as usize * bytes_per_pixel;
    let h = height as usize;
    dst.resize(dst_stride.saturating_mul(h), 0);
    if width == 0 || h == 0 || src_stride < row_bytes || src.len() < src_stride.saturating_mul(h) {
        return dst_stride;
    }

    let convert = |input: &[u8], output: &mut [u8]| {
        convert_rows(input, src_stride, output, dst_stride, row_bytes, &row);
    };
    #[cfg(target_os = "windows")]
    hdr_chunks(src, src_stride, dst, dst_stride, hdr_pool, convert);
    #[cfg(not(target_os = "windows"))]
    convert(src, dst);
    dst_stride
}

/// Converts a `DXGI_FORMAT_R16G16B16A16_FLOAT` linear scRGB HDR buffer into tone-mapped SDR
/// sRGB BGRA8 inside `dst`, returning `dst_stride` (`width * 4`).
pub fn scrgb_f16_to_sdr_bgra(
    src: &[u8],
    width: u32,
    height: u32,
    src_stride: usize,
    sdr_white_scale: f32,
    dst: &mut Vec<u8>,
) -> usize {
    let row = scrgb_row(sdr_white_scale);
    convert_hdr(src, width, height, src_stride, 8, dst, row)
}

fn scrgb_row(sdr_white_scale: f32) -> impl Fn(&[u8], &mut [u8]) {
    let inv_white = 1.0 / sdr_white_scale.clamp(0.5, 20.0);
    let lut = srgb_lut();
    move |src_row, dst_row| {
        for (px_in, px_out) in src_row.chunks_exact(8).zip(dst_row.chunks_exact_mut(4)) {
            let r = f16_to_f32(u16::from_le_bytes([px_in[0], px_in[1]])) * inv_white;
            let g = f16_to_f32(u16::from_le_bytes([px_in[2], px_in[3]])) * inv_white;
            let b = f16_to_f32(u16::from_le_bytes([px_in[4], px_in[5]])) * inv_white;
            let bgra = tonemap(r, g, b, lut);
            px_out.copy_from_slice(&bgra);
        }
    }
}

/// Converts a `DXGI_FORMAT_R10G10B10A2_UNORM` ST.2084 PQ BT.2020 HDR10 buffer into tone-mapped
/// SDR sRGB BGRA8 inside `dst`, returning `dst_stride` (`width * 4`).
pub fn rgb10a2_pq_to_sdr_bgra(
    src: &[u8],
    width: u32,
    height: u32,
    src_stride: usize,
    sdr_white_nits: f32,
    studio_range: bool,
    dst: &mut Vec<u8>,
) -> usize {
    let row = pq_row(sdr_white_nits, studio_range);
    convert_hdr(src, width, height, src_stride, 4, dst, row)
}

fn pq_row(sdr_white_nits: f32, studio_range: bool) -> impl Fn(&[u8], &mut [u8]) {
    let lut = srgb_lut();
    let pq_lut = if studio_range {
        pq_studio_10bit_nits_lut()
    } else {
        pq_full_10bit_nits_lut()
    };
    let inv_white_nits = 1.0 / sdr_white_nits.clamp(40.0, 1600.0);
    move |src_row, dst_row| {
        for (px_in, px_out) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            let word = u32::from_le_bytes([px_in[0], px_in[1], px_in[2], px_in[3]]);
            let r10 = (word & 0x3FF) as usize;
            let g10 = ((word >> 10) & 0x3FF) as usize;
            let b10 = ((word >> 20) & 0x3FF) as usize;

            let r2020 = pq_lut[r10] * inv_white_nits;
            let g2020 = pq_lut[g10] * inv_white_nits;
            let b2020 = pq_lut[b10] * inv_white_nits;
            let (r709, g709, b709) = bt2020_to_bt709_linear(r2020, g2020, b2020);
            let bgra = tonemap(r709, g709, b709, lut);
            px_out.copy_from_slice(&bgra);
        }
    }
}

/// Converts a 10-bit SDR `DXGI_FORMAT_R10G10B10A2_UNORM` buffer (non-PQ sRGB/gamma 2.2) into
/// 8-bit BGRA inside `dst`.
pub fn rgb10a2_sdr_to_bgra(
    src: &[u8],
    width: u32,
    height: u32,
    src_stride: usize,
    dst: &mut Vec<u8>,
) -> usize {
    let w = width as usize;
    let h = height as usize;
    let dst_stride = w * 4;
    let needed = dst_stride.saturating_mul(h);
    if dst.len() != needed {
        dst.resize(needed, 0);
    }
    if w == 0 || h == 0 || src_stride < w * 4 || src.len() < src_stride.saturating_mul(h) {
        return dst_stride;
    }

    for y in 0..h {
        let src_row = &src[y * src_stride..y * src_stride + w * 4];
        let dst_row = &mut dst[y * dst_stride..y * dst_stride + dst_stride];
        for (px_in, px_out) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            let word = u32::from_le_bytes([px_in[0], px_in[1], px_in[2], px_in[3]]);
            let r10 = word & 0x3FF;
            let g10 = (word >> 10) & 0x3FF;
            let b10 = (word >> 20) & 0x3FF;
            px_out[0] = ((b10 * 255 + 511) / 1023) as u8;
            px_out[1] = ((g10 * 255 + 511) / 1023) as u8;
            px_out[2] = ((r10 * 255 + 511) / 1023) as u8;
            px_out[3] = 255;
        }
    }

    dst_stride
}

/// Converts an 8-bit `DXGI_FORMAT_R8G8B8A8_UNORM` buffer into BGRA8 inside `dst`.
pub fn rgba8_to_bgra8(
    src: &[u8],
    width: u32,
    height: u32,
    src_stride: usize,
    dst: &mut Vec<u8>,
) -> usize {
    let w = width as usize;
    let h = height as usize;
    let dst_stride = w * 4;
    let needed = dst_stride.saturating_mul(h);
    if dst.len() != needed {
        dst.resize(needed, 0);
    }
    if w == 0 || h == 0 || src_stride < w * 4 || src.len() < src_stride.saturating_mul(h) {
        return dst_stride;
    }

    for y in 0..h {
        let src_row = &src[y * src_stride..y * src_stride + w * 4];
        let dst_row = &mut dst[y * dst_stride..y * dst_stride + dst_stride];
        for (px_in, px_out) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            px_out[0] = px_in[2];
            px_out[1] = px_in[1];
            px_out[2] = px_in[0];
            px_out[3] = 255;
        }
    }

    dst_stride
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f32_to_f16_bits(val: f32) -> u16 {
        if val.is_nan() {
            return 0x7E00;
        }
        let bits = val.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xFF) as i32;
        let frac = bits & 0x007F_FFFF;
        if exp == 0xFF {
            return sign | 0x7C00 | if frac != 0 { 0x0200 } else { 0 };
        }
        let new_exp = exp - 127 + 15;
        if new_exp >= 0x1F {
            return sign | 0x7C00;
        }
        if new_exp <= 0 {
            if new_exp < -10 {
                return sign;
            }
            let mant = (frac | 0x0080_0000) >> (14 - new_exp);
            return sign | (mant as u16);
        }
        sign | ((new_exp as u16) << 10) | ((frac >> 13) as u16)
    }

    fn nits_to_pq_10bit(nits: f32) -> u32 {
        const M1: f32 = 2610.0 / 16384.0;
        const M2: f32 = (2523.0 / 4096.0) * 128.0;
        const C1: f32 = 3424.0 / 4096.0;
        const C2: f32 = (2413.0 / 4096.0) * 32.0;
        const C3: f32 = (2392.0 / 4096.0) * 32.0;

        let y = (nits / 10_000.0).clamp(0.0, 1.0);
        let ym1 = y.powf(M1);
        let e = ((C1 + C2 * ym1) / (1.0 + C3 * ym1)).powf(M2);
        (e * 1023.0).round().clamp(0.0, 1023.0) as u32
    }

    fn make_tagged_bgra(w: u32, h: u32, extra_stride: usize) -> (Vec<u8>, usize) {
        let stride = (w as usize) * 4 + extra_stride;
        let mut buf = vec![0xEEu8; stride * (h as usize)];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                buf[off] = x as u8;
                buf[off + 1] = y as u8;
                buf[off + 2] = (x + y * 10) as u8;
                buf[off + 3] = 255;
            }
        }
        (buf, stride)
    }

    fn pixel_at(buf: &[u8], stride: usize, x: usize, y: usize) -> [u8; 4] {
        let off = y * stride + x * 4;
        [buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]
    }

    #[test]
    fn hdr_rejects_empty_short_and_narrow_surfaces() {
        fn check(bpp: usize, convert: impl Fn(&[u8], u32, u32, usize, &mut Vec<u8>) -> usize) {
            let mut dst = vec![0xaa; 24];
            let stride = 3 * bpp + 7;
            let short = vec![0; stride * 2 - 1];
            assert_eq!(convert(&short, 3, 2, stride, &mut dst), 12);
            assert_eq!(convert(&[0; 64], 3, 2, 3 * bpp - 1, &mut dst), 12);
            assert_eq!(dst, [0xaa; 24]);
            assert_eq!(convert(&[], 3, 0, stride, &mut dst), 12);
            assert!(dst.is_empty());
            assert_eq!(convert(&[], 0, 3, 0, &mut dst), 0);
            assert!(dst.is_empty());
        }

        check(8, |src, w, h, stride, dst| {
            scrgb_f16_to_sdr_bgra(src, w, h, stride, 2.5, dst)
        });
        check(4, |src, w, h, stride, dst| {
            rgb10a2_pq_to_sdr_bgra(src, w, h, stride, 200.0, true, dst)
        });
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn large_hdr_frames_use_multiple_chunks_and_match_serial_bytes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Force two workers even on a small runner. The last chunk has fewer rows.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let (w, h) = (2001, 1001);
        let check = |bpp: usize, row: &(dyn Fn(&[u8], &mut [u8]) + Sync)| {
            let pitch = w * bpp + 13;
            let mut src = vec![0xee; pitch * h];
            for (y, line) in src.chunks_exact_mut(pitch).enumerate() {
                for (x, p) in line[..w * bpp].chunks_exact_mut(bpp).enumerate() {
                    // Vary all three channels across rows, including FP16 NaNs and infinities.
                    let bits = (y * w + x) as u16;
                    p[..2].copy_from_slice(&bits.to_le_bytes());
                    p[2..4].copy_from_slice(&bits.rotate_left(5).to_le_bytes());
                    if bpp == 8 {
                        p[4..6].copy_from_slice(&bits.rotate_right(3).to_le_bytes());
                    }
                }
            }
            let run = |workers: Option<&rayon::ThreadPool>| {
                let mut dst = vec![0; w * h * 4];
                let chunks = AtomicUsize::new(0);
                hdr_chunks(
                    &src,
                    pitch,
                    &mut dst,
                    w * 4,
                    || workers,
                    |input, output| {
                        chunks.fetch_add(1, Ordering::Relaxed);
                        convert_rows(input, pitch, output, w * 4, w * bpp, row);
                    },
                );
                (dst, chunks.load(Ordering::Relaxed))
            };
            let (serial, single) = run(None);
            let (parallel, chunks) = run(Some(&pool));
            assert_eq!(single, 1);
            assert!(chunks > 1, "only {chunks} chunk on two workers");
            assert!(parallel == serial);
        };
        check(8, &scrgb_row(2.5));
        for studio in [false, true] {
            check(4, &pq_row(200.0, studio));
        }
    }

    #[test]
    fn rotates_0_90_180_270_with_exact_dimensions_and_corner_pixels() {
        // 4x2 source with padded stride (simulating DXGI RowPitch padding):
        // (0,0)=TL, (3,0)=TR, (0,1)=BL, (3,1)=BR
        let (src, src_stride) = make_tagged_bgra(4, 2, 12);
        let tl = pixel_at(&src, src_stride, 0, 0);
        let tr = pixel_at(&src, src_stride, 3, 0);
        let bl = pixel_at(&src, src_stride, 0, 1);
        let br = pixel_at(&src, src_stride, 3, 1);

        // Identity (0 deg)
        let (id, w0, h0, s0) = rotate_bgra(&src, 4, 2, src_stride, DisplayRotation::Identity);
        assert_eq!((w0, h0, s0), (4, 2, 16));
        assert_eq!(pixel_at(&id, s0, 0, 0), tl);
        assert_eq!(pixel_at(&id, s0, 3, 0), tr);
        assert_eq!(pixel_at(&id, s0, 0, 1), bl);
        assert_eq!(pixel_at(&id, s0, 3, 1), br);

        // Rotate180 (Landscape flipped — KettuAI/Kettu#6026)
        let (r180, w180, h180, s180) =
            rotate_bgra(&src, 4, 2, src_stride, DisplayRotation::Rotate180);
        assert_eq!((w180, h180, s180), (4, 2, 16));
        assert_eq!(pixel_at(&r180, s180, 0, 0), br);
        assert_eq!(pixel_at(&r180, s180, 3, 0), bl);
        assert_eq!(pixel_at(&r180, s180, 0, 1), tr);
        assert_eq!(pixel_at(&r180, s180, 3, 1), tl);
        // Applying 180 deg twice returns exact original pixels.
        let (back180, _, _, _) =
            rotate_bgra(&r180, w180, h180, s180, DisplayRotation::Rotate180);
        assert_eq!(back180, id);

        // Rotate90 (Portrait, 90 deg CW: 4x2 -> 2x4)
        // Bottom-left -> top-left; top-left -> top-right; bottom-right -> bottom-left; top-right -> bottom-right.
        let (r90, w90, h90, s90) = rotate_bgra(&src, 4, 2, src_stride, DisplayRotation::Rotate90);
        assert_eq!((w90, h90, s90), (2, 4, 8));
        assert_eq!(pixel_at(&r90, s90, 0, 0), bl);
        assert_eq!(pixel_at(&r90, s90, 1, 0), tl);
        assert_eq!(pixel_at(&r90, s90, 0, 3), br);
        assert_eq!(pixel_at(&r90, s90, 1, 3), tr);

        // Rotate270 (Portrait flipped, 270 deg CW / 90 deg CCW: 4x2 -> 2x4)
        // Top-right -> top-left; bottom-right -> top-right; top-left -> bottom-left; bottom-left -> bottom-right.
        let (r270, w270, h270, s270) =
            rotate_bgra(&src, 4, 2, src_stride, DisplayRotation::Rotate270);
        assert_eq!((w270, h270, s270), (2, 4, 8));
        assert_eq!(pixel_at(&r270, s270, 0, 0), tr);
        assert_eq!(pixel_at(&r270, s270, 1, 0), br);
        assert_eq!(pixel_at(&r270, s270, 0, 3), tl);
        assert_eq!(pixel_at(&r270, s270, 1, 3), bl);

        // Group property: Rotate90 followed by Rotate270 == Identity; Rotate90 twice == Rotate180.
        let (round_trip, rw, rh, _) =
            rotate_bgra(&r90, w90, h90, s90, DisplayRotation::Rotate270);
        assert_eq!((rw, rh), (4, 2));
        assert_eq!(round_trip, id);

        let (twice90, _, _, _) = rotate_bgra(&r90, w90, h90, s90, DisplayRotation::Rotate90);
        assert_eq!(twice90, r180);

        // Guard against pre-rotated virtual displays.
        assert_eq!(
            DisplayRotation::Rotate90.effective_for_surface(1920, 1080, 1080, 1920),
            DisplayRotation::Rotate90
        );
        assert_eq!(
            DisplayRotation::Rotate90.effective_for_surface(1080, 1920, 1080, 1920),
            DisplayRotation::Identity
        );
        assert_eq!(
            DisplayRotation::Rotate180.effective_for_surface(1920, 1080, 1920, 1080),
            DisplayRotation::Rotate180
        );
    }

    #[test]
    fn f16_decoder_handles_normals_subnormals_negatives_inf_and_nan() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0x8000), -0.0);
        assert!((f16_to_f32(0x3C00) - 1.0).abs() < 1e-6);
        assert!((f16_to_f32(0x3800) - 0.5).abs() < 1e-6);
        assert!((f16_to_f32(0x4200) - 3.0).abs() < 1e-6);
        assert!((f16_to_f32(0xBC00) + 1.0).abs() < 1e-6);
        // Smallest positive subnormal = 2^-24.
        assert!((f16_to_f32(0x0001) - 2.0f32.powi(-24)).abs() < 1e-10);
        assert!(f16_to_f32(0x7C00).is_infinite() && f16_to_f32(0x7C00).is_sign_positive());
        assert!(f16_to_f32(0xFC00).is_infinite() && f16_to_f32(0xFC00).is_sign_negative());
        assert!(f16_to_f32(0x7E00).is_nan());
    }

    #[test]
    fn scrgb_f16_tonemap_preserves_sdr_midtones_and_rolls_off_hdr_highlights_smoothly() {
        // Windows 11 HDR with 240-nit SDR white slider -> SDRWhiteLevel = 3000 -> scale = 3.0.
        let sdr_scale = sdr_white_scale_from_display_config(3000);
        assert!((sdr_scale - 3.0).abs() < 1e-5);
        assert!((sdr_white_scale_from_display_config(0) - DEFAULT_HDR_SDR_WHITE_SCALE).abs() < 1e-5);

        // Build a 1-row FP16 scRGB strip spanning:
        // [0] black (0.0), [1] SDR mid-gray (0.214 * 3.0 ≈ sRGB 128), [2] light skin/clothes (0.55 * 3.0),
        // [3] SDR white (1.0 * 3.0), [4] 2x HDR highlight (2.0 * 3.0), [5] 8x HDR highlight (8.0 * 3.0),
        // [6] negative wide-gamut & NaN (must clamp safely to 0, never panic/invert), [7] +Inf -> white.
        let samples: [(f32, f32, f32); 8] = [
            (0.0, 0.0, 0.0),
            (0.214 * sdr_scale, 0.214 * sdr_scale, 0.214 * sdr_scale),
            (0.65 * sdr_scale, 0.50 * sdr_scale, 0.40 * sdr_scale),
            (1.0 * sdr_scale, 1.0 * sdr_scale, 1.0 * sdr_scale),
            (2.0 * sdr_scale, 2.0 * sdr_scale, 2.0 * sdr_scale),
            (8.0 * sdr_scale, 8.0 * sdr_scale, 8.0 * sdr_scale),
            (f32::NAN, -0.25, f32::NEG_INFINITY),
            (f32::INFINITY, f32::INFINITY, f32::INFINITY),
        ];

        let mut src = Vec::with_capacity(samples.len() * 8);
        for (r, g, b) in samples {
            for c in [r, g, b, 1.0f32] {
                src.extend_from_slice(&f32_to_f16_bits(c).to_le_bytes());
            }
        }

        let mut dst = Vec::new();
        let stride = scrgb_f16_to_sdr_bgra(&src, 8, 1, src.len(), sdr_scale, &mut dst);
        assert_eq!(stride, 32);

        let px = |i: usize| [dst[i * 4], dst[i * 4 + 1], dst[i * 4 + 2], dst[i * 4 + 3]];
        // [0] pure black
        assert_eq!(px(0), [0, 0, 0, 255]);
        // [1] SDR mid-gray (linear 0.214 -> sRGB ~127..128): exact preservation, NOT dimmed or blown out!
        assert!((px(1)[2] as i32 - 128).abs() <= 2, "mid-gray R={}", px(1)[2]);
        assert_eq!(px(1)[0], px(1)[2]);
        // [2] Light skin/clothes stays well below clipped white (previously blown to 255 in #6072!)
        assert!(px(2)[2] > 200 && px(2)[2] < 225, "skin R={}", px(2)[2]);
        assert!(px(2)[2] > px(2)[1] && px(2)[1] > px(2)[0], "hue order preserved");
        // [3] SDR white (~243), [4] 2x HDR (~252), [5] 8x HDR (~255): strictly monotonic roll-off!
        assert!(px(3)[2] >= 240 && px(3)[2] <= 246, "SDR white R={}", px(3)[2]);
        assert!(px(4)[2] > px(3)[2], "2x HDR ({}) > SDR white ({})", px(4)[2], px(3)[2]);
        assert!(px(5)[2] >= px(4)[2], "8x HDR ({}) >= 2x HDR ({})", px(5)[2], px(4)[2]);
        // [6] NaN / negative / -Inf -> clean black (0)
        assert_eq!(px(6), [0, 0, 0, 255]);
        // [7] +Inf -> bright white without wrap/inversion
        assert!(px(7)[2] >= 254);
    }

    #[test]
    fn rgb10a2_pq_hdr10_tonemap_preserves_midtones_and_compresses_1000_nit_highlights() {
        // 200-nit SDR reference white on a 1000-nit HDR10 PQ BT.2020 surface.
        let sdr_white_nits = 200.0;
        let nits_samples = [0.0f32, 42.8, 130.0, 200.0, 600.0, 1000.0];
        let mut src = Vec::with_capacity(nits_samples.len() * 4);
        for nits in nits_samples {
            let c = nits_to_pq_10bit(nits);
            let word: u32 = c | (c << 10) | (c << 20) | (3 << 30);
            src.extend_from_slice(&word.to_le_bytes());
        }

        let mut dst = Vec::new();
        let stride = rgb10a2_pq_to_sdr_bgra(
            &src,
            nits_samples.len() as u32,
            1,
            src.len(),
            sdr_white_nits,
            false,
            &mut dst,
        );
        assert_eq!(stride, nits_samples.len() * 4);

        let luma = |i: usize| dst[i * 4 + 2];
        assert_eq!(luma(0), 0);
        // 42.8 nits / 200 nits = 0.214 linear -> sRGB ~128 mid-gray!
        assert!((luma(1) as i32 - 128).abs() <= 3, "PQ mid-gray={}", luma(1));
        // 130 nits / 200 nits = 0.65 linear -> sRGB ~210 (bright detail preserved!)
        assert!((luma(2) as i32 - 211).abs() <= 4, "PQ bright SDR={}", luma(2));
        // Strictly monotonic roll-off across 200 -> 600 -> 1000 nits without inversion or black output!
        assert!(luma(3) >= 240 && luma(3) <= 246, "PQ SDR white={}", luma(3));
        assert!(luma(4) > luma(3), "600 nits ({}) > 200 nits ({})", luma(4), luma(3));
        assert!(luma(5) >= luma(4), "1000 nits ({}) >= 600 nits ({})", luma(5), luma(4));
        // Neutral grays stay neutral after BT.2020 -> BT.709 matrix.
        for i in 0..nits_samples.len() {
            assert_eq!(dst[i * 4], dst[i * 4 + 1]);
            assert_eq!(dst[i * 4 + 1], dst[i * 4 + 2]);
            assert_eq!(dst[i * 4 + 3], 255);
        }

        // Verify 10-bit SDR and RGBA8 conversion paths preserve exact channel ordering.
        let word: u32 = 1023 | (512 << 10) | (0 << 20) | (3 << 30);
        let mut sdr10_out = Vec::new();
        assert_eq!(rgb10a2_sdr_to_bgra(&word.to_le_bytes(), 1, 1, 4, &mut sdr10_out), 4);
        assert_eq!(sdr10_out, vec![0, 128, 255, 255]);

        let mut rgba_out = Vec::new();
        assert_eq!(rgba8_to_bgra8(&[240, 120, 30, 200], 1, 1, 4, &mut rgba_out), 4);
        assert_eq!(rgba_out, vec![30, 120, 240, 255]);
    }
}
