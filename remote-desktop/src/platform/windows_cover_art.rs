//! WIC decoding and opaque, screen-sized GDI surfaces for the layered panels.
use crate::platform::windows_cover_rules::fill_size;
use rd_protocol::stdio::CoverRequest;
use std::mem::size_of;
use std::ptr;
use windows::core::{w, Result, PCWSTR, PROPVARIANT};
use windows::Win32::Foundation::{COLORREF, GENERIC_READ, SIZE};
use windows::Win32::Graphics::{Gdi::*, Imaging::*};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

unsafe fn orientation(frame: &IWICBitmapFrameDecode) -> u16 {
    if let Ok(reader) = frame.GetMetadataQueryReader() {
        for query in [
            w!("/app1/ifd/{ushort=274}"),
            w!("/ifd/{ushort=274}"),
            w!("/eXIf/ifd/{ushort=274}"),
        ] {
            let mut value = PROPVARIANT::default();
            if reader.GetMetadataByName(query, &mut value).is_ok() {
                if let Ok(o) = u16::try_from(&value) {
                    return o;
                }
            }
        }
    }
    1
}

unsafe fn decode(path: &str, tw: u32, th: u32) -> Result<Vec<u8>> {
    let factory: IWICImagingFactory =
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
    let path: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let decoder = factory.CreateDecoderFromFilename(
        PCWSTR(path.as_ptr()),
        None,
        GENERIC_READ,
        WICDecodeMetadataCacheOnDemand,
    )?;
    let frame = decoder.GetFrame(0)?;
    let (mut width, mut height) = (0, 0);
    frame.GetSize(&mut width, &mut height)?;
    let o = orientation(&frame);
    let (w, h) = fill_size(width, height, o, tw, th).ok_or_else(windows::core::Error::empty)?;
    let (sw, sh) = if (5..=8).contains(&o) { (h, w) } else { (w, h) };
    let scaler = factory.CreateBitmapScaler()?;
    scaler.Initialize(&frame, sw, sh, WICBitmapInterpolationModeFant)?;
    let transform = match o {
        2 => WICBitmapTransformFlipHorizontal,
        3 => WICBitmapTransformRotate180,
        4 => WICBitmapTransformFlipVertical,
        // WIC performs rotation before reflection.
        5 => WICBitmapTransformOptions(
            WICBitmapTransformRotate90.0 | WICBitmapTransformFlipHorizontal.0,
        ),
        6 => WICBitmapTransformRotate90,
        7 => WICBitmapTransformOptions(
            WICBitmapTransformRotate90.0 | WICBitmapTransformFlipVertical.0,
        ),
        8 => WICBitmapTransformRotate270,
        _ => WICBitmapTransformRotate0,
    };
    let oriented = factory.CreateBitmapFlipRotator()?;
    oriented.Initialize(&scaler, transform)?;
    let convert = factory.CreateFormatConverter()?;
    convert.Initialize(
        &oriented,
        &GUID_WICPixelFormat32bppPBGRA,
        WICBitmapDitherTypeNone,
        None,
        0.,
        WICBitmapPaletteTypeCustom,
    )?;
    let crop = WICRect {
        X: ((w - tw) / 2) as i32,
        Y: ((h - th) / 2) as i32,
        Width: tw as i32,
        Height: th as i32,
    };
    let mut pixels = vec![0; tw as usize * th as usize * 4];
    convert.CopyPixels(&crop, tw * 4, &mut pixels)?;
    Ok(pixels)
}

#[derive(Default)]
pub(super) struct Artwork {
    path: Option<String>,
    size: (i32, i32),
    pixels: Option<Vec<u8>>,
}

pub(super) struct Canvas {
    pub dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    data: *mut u8,
    w: i32,
    h: i32,
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
        }
    }
}

impl Canvas {
    pub fn new(w: i32, h: i32) -> Option<Self> {
        if w <= 0 || h <= 0 || i64::from(w) * i64::from(h) > 100_000_000 {
            return None;
        }
        unsafe {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut data = ptr::null_mut();
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut data, None, 0).ok()?;
            let dc = CreateCompatibleDC(None);
            let old = SelectObject(dc, bitmap);
            if old.0.is_null() || data.is_null() {
                let _ = DeleteDC(dc);
                let _ = DeleteObject(bitmap);
                return None;
            }
            Some(Self {
                dc,
                bitmap,
                old,
                data: data.cast(),
                w,
                h,
            })
        }
    }

    pub fn black(&self) {
        unsafe {
            ptr::write_bytes(self.data, 0, self.w as usize * self.h as usize * 4);
        }
    }

    pub fn blend(&self, base: &Canvas, over: &Canvas, alpha: u8) -> bool {
        unsafe {
            BitBlt(self.dc, 0, 0, self.w, self.h, base.dc, 0, 0, SRCCOPY).is_ok()
                && AlphaBlend(
                    self.dc,
                    0,
                    0,
                    self.w,
                    self.h,
                    over.dc,
                    0,
                    0,
                    self.w,
                    self.h,
                    BLENDFUNCTION {
                        SourceConstantAlpha: alpha,
                        ..Default::default()
                    },
                )
                .as_bool()
        }
    }

    pub fn paint(&self, art: &mut Artwork, req: &CoverRequest, offset: (f64, f64)) -> bool {
        if art.path != req.image || art.size != (self.w, self.h) {
            art.size = (self.w, self.h);
            art.path = req.image.clone();
            art.pixels = art
                .path
                .as_deref()
                .filter(|path| std::path::Path::new(path).is_absolute() && !path.contains('\0'))
                .and_then(|path| unsafe { decode(path, self.w as u32, self.h as u32) }.ok());
        }
        unsafe {
            let _ = GdiFlush();
            let bytes = self.w as usize * self.h as usize * 4;
            if let Some(pixels) = &art.pixels {
                ptr::copy_nonoverlapping(pixels.as_ptr(), self.data, bytes);
            } else {
                ptr::write_bytes(self.data, 0, bytes);
            }
            let s = (self.w as f64 / 1440.).min(self.h as f64 / 900.);
            if let Some(clock) = &req.clock {
                let x = self.w as f64 / 2. + offset.0 * s;
                let y = self.h as f64 * 0.46 + offset.1 * s;
                self.label(&clock.date, x, y - 184. * 1.08 * s / 2., 28., s, 158);
                self.label(&clock.time, x, y + 18. * s, 184., s, 235);
            }
            if let Some(hint) = req.hint.as_deref().filter(|s| !s.is_empty()) {
                self.label(
                    hint,
                    self.w as f64 / 2.,
                    self.h as f64 - 45. * s,
                    13.,
                    s,
                    255,
                );
            }
        }
        req.image.is_some() && art.pixels.is_none()
    }

    unsafe fn label(&self, text: &str, x: f64, y: f64, size: f64, scale: f64, opacity: u8) {
        let face = if text.chars().any(|c| c >= '\u{2e80}') {
            w!("Microsoft YaHei UI")
        } else {
            w!("Segoe UI")
        };
        let text: Vec<u16> = text.encode_utf16().take(4096).collect();
        let px = |n: f64| (n * scale).round() as i32;
        let time = size == 184.;
        let hint = size == 13.;
        let font = CreateFontW(
            -px(size).max(1),
            0,
            0,
            0,
            if time { 600 } else { 400 },
            0,
            0,
            0,
            DEFAULT_CHARSET.0.into(),
            0,
            0,
            ANTIALIASED_QUALITY.0.into(),
            0,
            face,
        );
        let old = SelectObject(self.dc, font);
        SetTextCharacterExtra(self.dc, if time { -px(3.) } else { 0 });
        let mut extent = SIZE::default();
        let _ = GetTextExtentPoint32W(self.dc, &text, &mut extent);
        let left = x.round() as i32 - extent.cx / 2;
        let top = y.round() as i32 - if hint { extent.cy } else { extent.cy / 2 };
        let width = extent.cx + 2 * px(12.);
        let height = extent.cy + 2 * px(5.);
        let l = left - px(12.);
        let t = top - px(5.);
        if let Some(layer) = Canvas::new(width, height) {
            let _ = BitBlt(layer.dc, 0, 0, width, height, self.dc, l, t, SRCCOPY);
            let blend = |alpha| {
                let _ = AlphaBlend(
                    self.dc,
                    l,
                    t,
                    width,
                    height,
                    layer.dc,
                    0,
                    0,
                    width,
                    height,
                    BLENDFUNCTION {
                        SourceConstantAlpha: alpha,
                        ..Default::default()
                    },
                );
            };
            if hint {
                SelectObject(layer.dc, GetStockObject(BLACK_BRUSH));
                SelectObject(layer.dc, GetStockObject(NULL_PEN));
                let _ = RoundRect(layer.dc, 0, 0, width, height, px(16.), px(16.));
                blend(117);
                let _ = BitBlt(layer.dc, 0, 0, width, height, self.dc, l, t, SRCCOPY);
            }
            SelectObject(layer.dc, font);
            SetBkMode(layer.dc, TRANSPARENT);
            SetTextColor(layer.dc, COLORREF(0xffffff));
            SetTextCharacterExtra(layer.dc, if time { -px(3.) } else { 0 });
            let _ = TextOutW(layer.dc, px(12.), px(5.), &text);
            blend(opacity);
        }
        SelectObject(self.dc, old);
        let _ = DeleteObject(font);
    }
}
