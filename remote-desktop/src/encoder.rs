//! Cross-platform video encoding abstractions:
//! - `VideoEncoder` trait implemented by platform hardware encoders (VideoToolbox, Media Foundation)
//!   and software OpenH264
//! - SIMD-accelerated BGRA resize (`fast_image_resize`) and BGRA -> I420 / NV12 conversion (`yuvutils-rs`)
//! - OpenH264 software H.264 encoder with in-place dynamic bitrate updates (`ENCODER_OPTION_BITRATE`,
//!   zero encoder rebuilds / zero spurious IDR frames) and zero-copy `YUVSlices`
//! - Pure-Rust baseline JPEG encoder fallback

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use openh264::encoder::{Encoder, EncoderConfig, RateControlMode, UsageType};
use openh264::formats::YUVSlices;
use openh264_sys2::{
    SBitrateInfo, ENCODER_OPTION_BITRATE, ENCODER_OPTION_MAX_BITRATE, ENCODER_OPTION_TRACE_LEVEL,
    SPATIAL_LAYER_0, SPATIAL_LAYER_ALL, WELS_LOG_QUIET,
};
use rd_protocol::{annex_b_to_avcc_sample, build_avcc_config_multi};
use std::cell::RefCell;
use std::ffi::c_void;
use std::time::Instant;
use yuvutils_rs::{
    bgra_to_yuv420, bgra_to_yuv_nv12, BufferStoreMut, YuvBiPlanarImageMut, YuvConversionMode,
    YuvPlanarImageMut, YuvRange, YuvStandardMatrix,
};

const MIN_BITRATE_BPS: u32 = 200_000;
const MAX_BITRATE_BPS: u32 = 30_000_000;

/// Per-frame encoding options passed into `VideoEncoder::encode_bgra_with_options`.
#[derive(Debug, Clone, Copy, Default)]
pub struct EncodeOptions {
    /// Force an IDR keyframe on this frame.
    pub force_keyframe: bool,
    /// Emit a single higher-quality / lower-QP P-frame refinement after screen motion settles.
    pub quality_refine: bool,
}

/// Output of encoding a single captured frame.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    /// Updated `AVCDecoderConfigurationRecord` (`avcC`) when SPS/PPS are present or refreshed.
    pub avcc_config: Option<Vec<u8>>,
    /// 4-byte Big-Endian length-prefixed AVCC access unit payload.
    pub payload: Vec<u8>,
    /// True if this access unit is an IDR keyframe.
    pub is_keyframe: bool,
    /// True if compressed by a hardware encoder.
    pub hardware_encoded: bool,
}

/// Metadata attached to a frame entering the encoder so async callbacks preserve exact timing
/// and packet header attributes without blocking the submit path.
#[derive(Debug, Clone, Copy)]
pub struct FrameEncodeMeta {
    pub width: u32,
    pub height: u32,
    pub display_index: u8,
    pub timestamp_us: u64,
    pub cursor_included: bool,
    pub emit_config: bool,
    pub is_refinement: bool,
    pub captured_at: Instant,
    pub encode_started_at: Instant,
}

/// Completed encoded frame emitted by either a synchronous encoder worker or an async OS callback.
/// `frame == None` represents a benign encoder rate-control drop or failed async frame so the
/// pipeline can always release its in-flight encoder slot without deadlocking.
#[derive(Debug, Clone)]
pub struct AsyncEncodedOutput {
    pub frame: Option<EncodedFrame>,
    pub meta: FrameEncodeMeta,
    pub encoded_at: Instant,
}

/// Outcome of submitting a captured frame to a `VideoEncoder`.
#[derive(Debug)]
pub enum EncodeSubmitResult {
    /// Encoder finished synchronously and produced an optional access unit.
    Immediate(Option<EncodedFrame>),
    /// Encoder accepted the frame asynchronously and will deliver via its output channel.
    SubmittedAsync,
}

/// Unified video encoder interface for H.264 hardware and software implementations.
pub trait VideoEncoder: Send {
    fn is_hardware(&self) -> bool;
    fn dimensions(&self) -> (u32, u32);
    fn update_bitrate(&mut self, bitrate_bps: u32);
    fn update_fps(&mut self, _fps: u32) {}

    #[allow(dead_code)]
    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        stride: usize,
        timestamp_us: u64,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>, String> {
        self.encode_bgra_with_options(
            bgra,
            width,
            height,
            stride,
            timestamp_us,
            EncodeOptions {
                force_keyframe,
                quality_refine: false,
            },
        )
    }

    fn encode_bgra_with_options(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        stride: usize,
        timestamp_us: u64,
        options: EncodeOptions,
    ) -> Result<Option<EncodedFrame>, String>;

    /// Submits a `CapturedFrame` for encoding. Hardware encoders can override this to bypass
    /// CPU pixel locking/copying and run truly asynchronous OS callbacks.
    fn submit_captured(
        &mut self,
        frame: &crate::platform::CapturedFrame,
        options: EncodeOptions,
        _meta: FrameEncodeMeta,
    ) -> Result<EncodeSubmitResult, String> {
        let (target_w, target_h) = self.dimensions();
        let encoded = frame
            .with_bgra(|bgra, stride| {
                if frame.width != target_w || frame.height != target_h {
                    let (resized, r_stride) = resize_bgra_if_needed(
                        bgra,
                        frame.width,
                        frame.height,
                        stride,
                        target_w,
                        target_h,
                    );
                    self.encode_bgra_with_options(
                        &resized,
                        target_w,
                        target_h,
                        r_stride,
                        frame.timestamp_us,
                        options,
                    )
                } else {
                    self.encode_bgra_with_options(
                        bgra,
                        frame.width,
                        frame.height,
                        stride,
                        frame.timestamp_us,
                        options,
                    )
                }
            })
            .ok_or_else(|| "Captured frame pixel buffer unavailable".to_string())??;
        Ok(EncodeSubmitResult::Immediate(encoded))
    }
}

/// Cross-platform software H.264 encoder backed by Cisco OpenH264 (BSD-2-Clause).
pub struct OpenH264Encoder {
    encoder: Encoder,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    yuv_buf: Vec<u8>,
    last_avcc: Option<Vec<u8>>,
    encoded_any: bool,
}

impl OpenH264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self, String> {
        let even_w = (width & !1).max(16);
        let even_h = (height & !1).max(16);
        let clamped_bps = bitrate_bps.clamp(MIN_BITRATE_BPS, MAX_BITRATE_BPS);
        let encoder = build_openh264_instance(fps, clamped_bps)?;
        let yuv_len = ((even_w as usize) * (even_h as usize) * 3) / 2;
        Ok(Self {
            encoder,
            width: even_w,
            height: even_h,
            fps: fps.max(1),
            bitrate_bps: clamped_bps,
            yuv_buf: vec![0u8; yuv_len],
            last_avcc: None,
            encoded_any: false,
        })
    }

    /// Updates OpenH264 target and peak bitrate dynamically in-place via `SetOption` without
    /// rebuilding the encoder or emitting a forced IDR frame.
    fn apply_bitrate_in_place(&mut self, target_bps: u32) -> bool {
        let clamped = target_bps.clamp(MIN_BITRATE_BPS, MAX_BITRATE_BPS);
        let max_bps = ((clamped as f64) * 1.25).round() as u32;
        let max_bps = max_bps.clamp(clamped, MAX_BITRATE_BPS);

        unsafe {
            let raw = self.encoder.raw_api();
            let mut max_all = SBitrateInfo {
                iLayer: SPATIAL_LAYER_ALL,
                iBitrate: max_bps as i32,
            };
            let _ = raw.set_option(
                ENCODER_OPTION_MAX_BITRATE,
                (&mut max_all as *mut SBitrateInfo).cast::<c_void>(),
            );

            let mut max_l0 = SBitrateInfo {
                iLayer: SPATIAL_LAYER_0,
                iBitrate: max_bps as i32,
            };
            let _ = raw.set_option(
                ENCODER_OPTION_MAX_BITRATE,
                (&mut max_l0 as *mut SBitrateInfo).cast::<c_void>(),
            );

            let mut br_all = SBitrateInfo {
                iLayer: SPATIAL_LAYER_ALL,
                iBitrate: clamped as i32,
            };
            let rc_all = raw.set_option(
                ENCODER_OPTION_BITRATE,
                (&mut br_all as *mut SBitrateInfo).cast::<c_void>(),
            );

            let mut br_l0 = SBitrateInfo {
                iLayer: SPATIAL_LAYER_0,
                iBitrate: clamped as i32,
            };
            let rc_l0 = raw.set_option(
                ENCODER_OPTION_BITRATE,
                (&mut br_l0 as *mut SBitrateInfo).cast::<c_void>(),
            );

            rc_all == 0 || rc_l0 == 0
        }
    }
}

fn build_openh264_instance(fps: u32, bitrate_bps: u32) -> Result<Encoder, String> {
    let clamped_bps = bitrate_bps.clamp(MIN_BITRATE_BPS, MAX_BITRATE_BPS);
    let clamped_fps = fps.clamp(1, 60) as f32;
    let cfg = EncoderConfig::new()
        .debug(false)
        .usage_type(UsageType::CameraVideoRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .set_bitrate_bps(clamped_bps)
        .max_frame_rate(clamped_fps)
        .enable_skip_frame(true);
    let mut enc = Encoder::with_api_config(openh264::OpenH264API::from_source(), cfg)
        .map_err(|e| format!("failed to initialize OpenH264 encoder: {e}"))?;
    unsafe {
        let mut quiet = WELS_LOG_QUIET as i32;
        let _ = enc.raw_api().set_option(
            ENCODER_OPTION_TRACE_LEVEL,
            (&mut quiet as *mut i32).cast::<c_void>(),
        );
    }
    Ok(enc)
}

impl VideoEncoder for OpenH264Encoder {
    fn is_hardware(&self) -> bool {
        false
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn update_fps(&mut self, fps: u32) {
        if self.fps == fps {
            return;
        }
        if !self.encoded_any {
            if let Ok(fresh) = build_openh264_instance(fps, self.bitrate_bps) {
                self.encoder = fresh;
                self.fps = fps;
            }
            return;
        }
        let mut rate = fps as f32;
        let result = unsafe {
            self.encoder.raw_api().set_option(
                openh264_sys2::ENCODER_OPTION_FRAME_RATE,
                (&mut rate as *mut f32).cast::<c_void>(),
            )
        };
        if result == 0 {
            self.fps = fps;
        }
    }

    fn update_bitrate(&mut self, bitrate_bps: u32) {
        let clamped = bitrate_bps.clamp(MIN_BITRATE_BPS, MAX_BITRATE_BPS);
        if clamped == self.bitrate_bps {
            return;
        }
        if !self.encoded_any {
            // Encoder has not lazily initialized on its first frame yet; updating config now
            // incurs zero IDR cost because frame 0 has not been encoded.
            if let Ok(fresh) = build_openh264_instance(self.fps, clamped) {
                self.encoder = fresh;
                self.bitrate_bps = clamped;
            }
            return;
        }
        // In-place live bitrate update via `ENCODER_OPTION_BITRATE` — NEVER rebuilds encoder.
        if self.apply_bitrate_in_place(clamped) {
            self.bitrate_bps = clamped;
        }
    }

    fn encode_bgra_with_options(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        stride: usize,
        _timestamp_us: u64,
        options: EncodeOptions,
    ) -> Result<Option<EncodedFrame>, String> {
        if width != self.width || height != self.height {
            return Err(format!(
                "OpenH264 dimension mismatch: expected {}x{}, got {}x{}",
                self.width, self.height, width, height
            ));
        }

        // Frame 1 is always an IDR after initialization; only call force_intra_frame once initialized.
        if options.force_keyframe && self.encoded_any {
            self.encoder.force_intra_frame();
        }

        // For static-frame quality refinement, temporarily boost bitrate for this single P-frame
        // to drive lower QP so still text sharpens crisply without generating an IDR.
        let boosted_for_refine = options.quality_refine && !options.force_keyframe && self.encoded_any;
        if boosted_for_refine {
            let refine_bps = self
                .bitrate_bps
                .saturating_mul(2)
                .clamp(2_500_000, MAX_BITRATE_BPS);
            self.apply_bitrate_in_place(refine_bps);
        }

        let w = self.width as usize;
        let h = self.height as usize;
        bgra_to_i420(bgra, w, h, stride, &mut self.yuv_buf);

        let y_size = w * h;
        let uv_size = (w / 2) * (h / 2);
        let (y_plane, uv_rest) = self.yuv_buf.split_at(y_size);
        let (u_plane, v_plane) = uv_rest.split_at(uv_size);
        let yuv = YUVSlices::new((y_plane, u_plane, v_plane), (w, h), (w, w / 2, w / 2));

        let encode_res = self.encoder.encode(&yuv);

        let annex_b = match encode_res {
            Ok(bs) => bs.to_vec(),
            Err(e) => {
                if boosted_for_refine {
                    self.apply_bitrate_in_place(self.bitrate_bps);
                }
                return Err(format!("OpenH264 encode failed: {e}"));
            }
        };

        if boosted_for_refine {
            self.apply_bitrate_in_place(self.bitrate_bps);
        }
        self.encoded_any = true;

        if annex_b.is_empty() {
            return Ok(None);
        }

        let conv = annex_b_to_avcc_sample(&annex_b);
        if conv.avcc_sample.is_empty() {
            return Ok(None);
        }

        let avcc_config = if !conv.sps_list.is_empty() && !conv.pps_list.is_empty() {
            let cfg = build_avcc_config_multi(&conv.sps_list, &conv.pps_list)
                .map_err(|e| format!("failed to build avcC from OpenH264 SPS/PPS: {e}"))?;
            self.last_avcc = Some(cfg.clone());
            Some(cfg)
        } else if conv.is_keyframe {
            self.last_avcc.clone()
        } else {
            None
        };

        Ok(Some(EncodedFrame {
            avcc_config,
            payload: conv.avcc_sample,
            is_keyframe: conv.is_keyframe,
            hardware_encoded: false,
        }))
    }
}

struct ResizeScratch {
    resizer: Resizer,
    packed_src: Vec<u8>,
}

impl ResizeScratch {
    fn new() -> Self {
        Self {
            resizer: Resizer::new(),
            packed_src: Vec::new(),
        }
    }
}

thread_local! {
    static RESIZE_SCRATCH: RefCell<ResizeScratch> = RefCell::new(ResizeScratch::new());
}

/// Resizes a BGRA buffer to `(dst_w, dst_h)` using SIMD-accelerated bilinear sampling (`fast_image_resize`).
/// Returns a tightly packed BGRA buffer (`stride == dst_w * 4`).
pub fn resize_bgra_if_needed(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst_w: u32,
    dst_h: u32,
) -> (Vec<u8>, usize) {
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let dst_stride = dw * 4;
    if src_w == dst_w && src_h == dst_h {
        if src_stride == dst_stride && src.len() >= dst_stride * dh {
            return (src[..dst_stride * dh].to_vec(), dst_stride);
        }
        let mut out = vec![0u8; dst_stride * dh];
        for y in 0..dh {
            let s_off = y * src_stride;
            let d_off = y * dst_stride;
            out[d_off..d_off + dst_stride].copy_from_slice(&src[s_off..s_off + dst_stride]);
        }
        return (out, dst_stride);
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let tight_src_row = sw * 4;
    let tight_src_len = tight_src_row * sh;

    let mut dst_buf = vec![0u8; dst_stride * dh];
    let ok = RESIZE_SCRATCH.with(|cell| {
        let mut guard = cell.borrow_mut();
        let ResizeScratch {
            resizer,
            packed_src,
        } = &mut *guard;
        let src_slice: &[u8] = if src_stride == tight_src_row && src.len() >= tight_src_len {
            &src[..tight_src_len]
        } else {
            packed_src.resize(tight_src_len, 0);
            for y in 0..sh {
                let s_off = y * src_stride;
                let d_off = y * tight_src_row;
                packed_src[d_off..d_off + tight_src_row]
                    .copy_from_slice(&src[s_off..s_off + tight_src_row]);
            }
            &packed_src[..tight_src_len]
        };

        let Ok(src_img) = ImageRef::new(src_w, src_h, src_slice, PixelType::U8x4) else {
            return false;
        };
        let Ok(mut dst_img) = Image::from_slice_u8(dst_w, dst_h, &mut dst_buf, PixelType::U8x4)
        else {
            return false;
        };
        let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
        resizer.resize(&src_img, &mut dst_img, Some(&opts)).is_ok()
    });

    if !ok {
        // Defensive fallback (should never trigger for valid dimensions).
        let copy_h = sh.min(dh);
        let copy_row = tight_src_row.min(dst_stride);
        for y in 0..copy_h {
            dst_buf[y * dst_stride..y * dst_stride + copy_row]
                .copy_from_slice(&src[y * src_stride..y * src_stride + copy_row]);
        }
    }

    (dst_buf, dst_stride)
}

/// Converts BGRA (`B, G, R, A` byte order) into planar I420 (BT.601 limited/standard TV range)
/// using SIMD (`yuvutils-rs`). `width` and `height` MUST be even.
pub fn bgra_to_i420(bgra: &[u8], width: usize, height: usize, stride: usize, out: &mut [u8]) {
    let y_size = width * height;
    let uv_w = width / 2;
    let uv_size = uv_w * (height / 2);
    debug_assert!(out.len() >= y_size + uv_size * 2);

    let (y_plane, uv_planes) = out.split_at_mut(y_size);
    let (u_plane, v_plane) = uv_planes.split_at_mut(uv_size);

    let mut planar = YuvPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y_plane),
        y_stride: width as u32,
        u_plane: BufferStoreMut::Borrowed(u_plane),
        u_stride: uv_w as u32,
        v_plane: BufferStoreMut::Borrowed(&mut v_plane[..uv_size]),
        v_stride: uv_w as u32,
        width: width as u32,
        height: height as u32,
    };

    let _ = bgra_to_yuv420(
        &mut planar,
        bgra,
        stride as u32,
        YuvRange::Limited,
        YuvStandardMatrix::Bt601,
        YuvConversionMode::Balanced,
    );
}

/// Converts BGRA (`B, G, R, A` byte order) into bi-planar NV12 (BT.601 limited/standard TV range)
/// using SIMD (`yuvutils-rs`), suitable for hardware H.264 encoders (e.g., Windows Media Foundation).
/// `width` and `height` MUST be even and `out.len() >= width * height * 3 / 2`.
#[allow(dead_code)]
pub fn bgra_to_nv12(bgra: &[u8], width: usize, height: usize, stride: usize, out: &mut [u8]) {
    let y_size = width * height;
    let uv_size = width * (height / 2);
    debug_assert!(out.len() >= y_size + uv_size);

    let (y_plane, uv_plane) = out.split_at_mut(y_size);
    let mut bi_planar = YuvBiPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y_plane),
        y_stride: width as u32,
        uv_plane: BufferStoreMut::Borrowed(&mut uv_plane[..uv_size]),
        uv_stride: width as u32,
        width: width as u32,
        height: height as u32,
    };

    let _ = bgra_to_yuv_nv12(
        &mut bi_planar,
        bgra,
        stride as u32,
        YuvRange::Limited,
        YuvStandardMatrix::Bt601,
        YuvConversionMode::Balanced,
    );
}

/// Encodes a BGRA frame into a standard baseline JPEG image using pure-Rust `jpeg-encoder`.
pub fn encode_jpeg_software(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    quality: u8,
) -> Result<Vec<u8>, String> {
    let w = width as usize;
    let h = height as usize;
    let mut rgb = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        let row = &bgra[y * stride..y * stride + w * 4];
        for px in row.chunks_exact(4) {
            rgb.push(px[2]); // R
            rgb.push(px[1]); // G
            rgb.push(px[0]); // B
        }
    }
    let mut out = Vec::with_capacity((w * h) / 6);
    let encoder = jpeg_encoder::Encoder::new(&mut out, quality.clamp(10, 98));
    encoder
        .encode(&rgb, width as u16, height as u16, jpeg_encoder::ColorType::Rgb)
        .map_err(|e| format!("JPEG encode failed: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rd_protocol::parse_avcc_config;

    fn make_pattern_bgra(w: u32, h: u32, tick: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = (y * w as usize + x) * 4;
                buf[off] = (x % 256) as u8;
                buf[off + 1] = (y % 256) as u8;
                buf[off + 2] = ((x ^ y) % 256) as u8;
                buf[off + 3] = 255;
            }
        }
        let bx = ((tick as usize) * 16) % (w as usize - 32).max(1);
        let by = ((tick as usize) * 8) % (h as usize - 32).max(1);
        for y in by..(by + 24).min(h as usize) {
            for x in bx..(bx + 24).min(w as usize) {
                let off = (y * w as usize + x) * 4;
                buf[off] = 0x1B;
                buf[off + 1] = 0x58;
                buf[off + 2] = 0xF2;
                buf[off + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn openh264_emits_valid_avcc_keyframe_and_delta_frames() {
        let w = 320u32;
        let h = 180u32;
        let stride = (w as usize) * 4;
        let mut enc = OpenH264Encoder::new(w, h, 30, 800_000).expect("init openh264");

        let f1 = make_pattern_bgra(w, h, 1);
        let e1 = enc
            .encode_bgra(&f1, w, h, stride, 1000, true)
            .expect("encode keyframe")
            .expect("keyframe output");
        assert!(e1.is_keyframe);
        let avcc = e1.avcc_config.expect("avcC config on first keyframe");
        let parsed = parse_avcc_config(&avcc).expect("valid ISO 14496-15 avcC");
        assert_eq!(parsed.length_size_bytes, 4);
        assert!(!parsed.sps_list.is_empty());
        assert!(!parsed.pps_list.is_empty());
        assert!(!e1.payload.is_empty());

        let f2 = make_pattern_bgra(w, h, 2);
        let e2 = enc
            .encode_bgra(&f2, w, h, stride, 34_000, false)
            .expect("encode delta")
            .expect("delta output");
        assert!(!e2.is_keyframe, "second frame should be delta P-frame");
        assert!(!e2.payload.is_empty());
    }

    #[test]
    fn openh264_dynamic_bitrate_update_never_forces_idr() {
        let w = 320u32;
        let h = 180u32;
        let stride = (w as usize) * 4;
        let mut enc = OpenH264Encoder::new(w, h, 30, 2_000_000).expect("init openh264");

        let f1 = make_pattern_bgra(w, h, 1);
        let e1 = enc
            .encode_bgra(&f1, w, h, stride, 1_000, true)
            .expect("encode f1")
            .expect("f1 output");
        assert!(e1.is_keyframe);

        let f2 = make_pattern_bgra(w, h, 2);
        let e2 = enc
            .encode_bgra(&f2, w, h, stride, 34_000, false)
            .expect("encode f2")
            .expect("f2 output");
        assert!(!e2.is_keyframe);

        // Drop bitrate by 25% (> old 20% rebuild threshold) -> MUST update in-place without IDR!
        enc.update_bitrate(1_500_000);
        assert_eq!(enc.bitrate_bps, 1_500_000);

        let f3 = make_pattern_bgra(w, h, 3);
        let e3 = enc
            .encode_bgra(&f3, w, h, stride, 67_000, false)
            .expect("encode f3 after -25% bitrate")
            .expect("f3 output");
        assert!(
            !e3.is_keyframe,
            "OpenH264 update_bitrate(-25%) MUST NOT rebuild encoder or produce an IDR frame"
        );

        // Raise bitrate by +50% -> STILL must not produce an IDR frame!
        enc.update_bitrate(2_250_000);
        assert_eq!(enc.bitrate_bps, 2_250_000);

        let f4 = make_pattern_bgra(w, h, 4);
        let e4 = enc
            .encode_bgra(&f4, w, h, stride, 100_000, false)
            .expect("encode f4 after +50% bitrate")
            .expect("f4 output");
        assert!(
            !e4.is_keyframe,
            "OpenH264 update_bitrate(+50%) MUST NOT produce an IDR frame"
        );

        // Static-frame quality refinement MUST also emit a P-frame (not IDR).
        let e5 = enc
            .encode_bgra_with_options(
                &f4,
                w,
                h,
                stride,
                400_000,
                EncodeOptions {
                    force_keyframe: false,
                    quality_refine: true,
                },
            )
            .expect("encode static refinement")
            .expect("refine output");
        assert!(
            !e5.is_keyframe,
            "static quality refinement should emit a crisp P-frame, not IDR"
        );
    }

    #[test]
    fn simd_resize_and_yuv_conversions_produce_valid_buffers() {
        let src_w = 320u32;
        let src_h = 180u32;
        let padded_stride = (src_w as usize) * 4 + 32;
        let mut padded_src = vec![0u8; padded_stride * (src_h as usize)];
        // Fill pure white (BGRA = 255,255,255,255) in active pixels, 0xAA in padding.
        for y in 0..src_h as usize {
            let row_start = y * padded_stride;
            for x in 0..src_w as usize {
                let off = row_start + x * 4;
                padded_src[off] = 255;
                padded_src[off + 1] = 255;
                padded_src[off + 2] = 255;
                padded_src[off + 3] = 255;
            }
            for pad in &mut padded_src[row_start + (src_w as usize) * 4..row_start + padded_stride] {
                *pad = 0xAA;
            }
        }

        let (resized, dst_stride) =
            resize_bgra_if_needed(&padded_src, src_w, src_h, padded_stride, 160, 90);
        assert_eq!(dst_stride, 160 * 4);
        assert_eq!(resized.len(), 160 * 90 * 4);
        assert_eq!(resized[0], 255);
        assert_eq!(resized[1], 255);
        assert_eq!(resized[2], 255);

        let mut i420 = vec![0u8; 160 * 90 * 3 / 2];
        bgra_to_i420(&resized, 160, 90, dst_stride, &mut i420);
        // BT.601 limited-range white -> Y ≈ 235, U ≈ 128, V ≈ 128.
        assert!((i420[0] as i32 - 235).abs() <= 2, "Y={}", i420[0]);
        assert!((i420[160 * 90] as i32 - 128).abs() <= 2, "U={}", i420[160 * 90]);
        assert!(
            (i420[160 * 90 + 80 * 45] as i32 - 128).abs() <= 2,
            "V={}",
            i420[160 * 90 + 80 * 45]
        );

        let mut nv12 = vec![0u8; 160 * 90 * 3 / 2];
        bgra_to_nv12(&resized, 160, 90, dst_stride, &mut nv12);
        assert!((nv12[0] as i32 - 235).abs() <= 2, "NV12 Y={}", nv12[0]);
        assert!((nv12[160 * 90] as i32 - 128).abs() <= 2, "NV12 U={}", nv12[160 * 90]);
        assert!(
            (nv12[160 * 90 + 1] as i32 - 128).abs() <= 2,
            "NV12 V={}",
            nv12[160 * 90 + 1]
        );
    }

    #[test]
    fn software_jpeg_produces_valid_soi_eoi_markers() {
        let w = 160u32;
        let h = 90u32;
        let bgra = make_pattern_bgra(w, h, 5);
        let jpg = encode_jpeg_software(&bgra, w, h, (w as usize) * 4, 75).expect("jpeg");
        assert!(jpg.len() > 100);
        assert_eq!(&jpg[0..2], &[0xFF, 0xD8]); // SOI
        assert_eq!(&jpg[jpg.len() - 2..], &[0xFF, 0xD9]); // EOI
    }
}
